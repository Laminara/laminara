package api_test

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"connectrpc.com/connect"

	apiv1 "github.com/laminara/laminara/gen/go/laminara/api/v1"
	corev1 "github.com/laminara/laminara/gen/go/laminara/core/v1"
	"github.com/laminara/laminara/server/internal/api"
	"github.com/laminara/laminara/server/internal/auth"
	"github.com/laminara/laminara/server/internal/catalog"
	"github.com/laminara/laminara/server/internal/manifest"
	"github.com/laminara/laminara/server/internal/ratelimit"
	"github.com/laminara/laminara/server/internal/roles"
	"github.com/laminara/laminara/server/internal/storage"
)

type secondFactorProvider struct{}

func (secondFactorProvider) Authenticate(_ context.Context, creds auth.Credentials) (auth.Identity, error) {
	if creds.Username == "neo" && creds.Password == "matrix" {
		switch creds.TwoFactorCode {
		case "":
			return auth.Identity{}, auth.ErrTwoFactorRequired
		case "654321":
			return auth.Identity{Subject: "neo", Username: "neo", UUID: auth.OfflineUUID("neo")}, nil
		}
	}
	return auth.Identity{}, auth.ErrInvalidCredentials
}

func TestLoginTwoFactor(t *testing.T) {
	limits, err := ratelimit.New(nil)
	if err != nil {
		t.Fatal(err)
	}
	svc := api.NewService(api.Options{
		Auth:   auth.NewService(secondFactorProvider{}, auth.NewMemorySessionStore(), auth.DefaultConfig()),
		Limits: limits,
	})
	ctx := context.Background()

	_, err = svc.Login(ctx, connect.NewRequest(&apiv1.LoginRequest{Username: "neo", Password: "matrix"}))
	if connect.CodeOf(err) != connect.CodeFailedPrecondition {
		t.Fatalf("a missing code must come back as FailedPrecondition, got %v", err)
	}
	_, err = svc.Login(ctx, connect.NewRequest(&apiv1.LoginRequest{Username: "neo", Password: "nope"}))
	if connect.CodeOf(err) != connect.CodeUnauthenticated {
		t.Fatalf("a wrong password must come back as Unauthenticated, got %v", err)
	}
	ok, err := svc.Login(ctx, connect.NewRequest(&apiv1.LoginRequest{Username: "neo", Password: "matrix", TwoFactorCode: "654321"}))
	if err != nil {
		t.Fatalf("the right code must pass: %v", err)
	}
	if ok.Msg.Tokens == nil || ok.Msg.Tokens.Access == "" {
		t.Fatalf("tokens = %+v", ok.Msg.Tokens)
	}
}

func TestListAndGetManifest(t *testing.T) {
	dir := t.TempDir()
	canonical, _ := manifest.Canonical(&corev1.Manifest{Modpack: "pack", Version: "1"})
	if err := os.WriteFile(filepath.Join(dir, "pack.manifest"), canonical, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pack.manifest.sig"), []byte{1, 2, 3}, 0o644); err != nil {
		t.Fatal(err)
	}

	svc := api.NewService(api.Options{Catalog: catalog.New(dir)})
	ctx := context.Background()

	list, err := svc.ListProfiles(ctx, connect.NewRequest(&apiv1.ListProfilesRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	if len(list.Msg.Profiles) != 1 || list.Msg.Profiles[0].Name != "pack" || list.Msg.Profiles[0].Version != "1" {
		t.Fatalf("profiles = %+v", list.Msg.Profiles)
	}

	got, err := svc.GetManifest(ctx, connect.NewRequest(&apiv1.GetManifestRequest{Profile: "pack"}))
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(got.Msg.Manifest, canonical) || !bytes.Equal(got.Msg.Signature, []byte{1, 2, 3}) {
		t.Fatal("manifest bytes mismatch")
	}

	if _, err := svc.GetManifest(ctx, connect.NewRequest(&apiv1.GetManifestRequest{Profile: "missing"})); connect.CodeOf(err) != connect.CodeNotFound {
		t.Fatalf("expected NotFound, got %v", err)
	}
	if _, err := svc.Login(ctx, connect.NewRequest(&apiv1.LoginRequest{})); connect.CodeOf(err) != connect.CodeUnimplemented {
		t.Fatalf("expected Unimplemented for nil auth, got %v", err)
	}

	t.Run("роль видит только вошедший игрок", func(t *testing.T) {
		source, err := roles.New(&roles.Config{Source: roles.SourceConfig{
			Type:   "sql",
			Config: json.RawMessage(`{"driver":"sqlite","dsn":":memory:","query":"SELECT ? || '/' || ? || '/' || ?, '#f50000'"}`),
		}})
		if err != nil {
			t.Fatal(err)
		}
		accounts := auth.NewService(secondFactorProvider{}, auth.NewMemorySessionStore(), auth.DefaultConfig())
		tokens, err := accounts.Login(ctx, "neo", "matrix", "654321")
		if err != nil {
			t.Fatal(err)
		}
		service := api.NewService(api.Options{Catalog: catalog.New(dir), Auth: accounts, Roles: source})
		req := connect.NewRequest(&apiv1.ListProfilesRequest{})
		req.Header().Set("Authorization", "Bearer "+tokens.Access)
		player, err := service.ListProfiles(ctx, req)
		if err != nil {
			t.Fatal(err)
		}
		want := auth.OfflineUUID("neo").String() + "/neo/pack"
		if len(player.Msg.Profiles) != 1 || player.Msg.Profiles[0].Role != want || player.Msg.Profiles[0].RoleColor != "#f50000" {
			t.Fatalf("сборки игрока: %v", player.Msg.Profiles)
		}
		guest, err := service.ListProfiles(ctx, connect.NewRequest(&apiv1.ListProfilesRequest{}))
		if err != nil {
			t.Fatal(err)
		}
		if len(guest.Msg.Profiles) != 1 || guest.Msg.Profiles[0].Role != "" || guest.Msg.Profiles[0].RoleColor != "" {
			t.Fatalf("сборки гостя: %v", guest.Msg.Profiles)
		}
	})
}

func TestObjectHandler(t *testing.T) {
	config, _ := json.Marshal(map[string]string{"root": t.TempDir()})
	backend, err := storage.BuildBackend("fs", config)
	if err != nil {
		t.Fatal(err)
	}
	if err := backend.Put(context.Background(), "objects/blake3/ab/cd/abcd", bytes.NewReader([]byte("HELLO")), 5); err != nil {
		t.Fatal(err)
	}
	server := httptest.NewServer(api.ObjectHandler(backend, false, "public, immutable, max-age=31536000"))
	defer server.Close()

	resp, err := http.Get(server.URL + "/objects/objects/blake3/ab/cd/abcd")
	if err != nil {
		t.Fatal(err)
	}
	body, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if string(body) != "HELLO" {
		t.Fatalf("body = %q", body)
	}

	missing, err := http.Get(server.URL + "/objects/nope")
	if err != nil {
		t.Fatal(err)
	}
	missing.Body.Close()
	if missing.StatusCode != http.StatusNotFound {
		t.Fatalf("missing status = %d", missing.StatusCode)
	}
}

func TestObjectHandlerResumesFromAnOffset(t *testing.T) {
	config, _ := json.Marshal(map[string]string{"root": t.TempDir()})
	backend, err := storage.BuildBackend("fs", config)
	if err != nil {
		t.Fatal(err)
	}
	if err := backend.Put(context.Background(), "objects/blake3/ab/cd/abcd", bytes.NewReader([]byte("HELLO")), 5); err != nil {
		t.Fatal(err)
	}
	server := httptest.NewServer(api.ObjectHandler(backend, false, "public, immutable, max-age=31536000"))
	defer server.Close()

	request, _ := http.NewRequest(http.MethodGet, server.URL+"/objects/objects/blake3/ab/cd/abcd", nil)
	request.Header.Set("Range", "bytes=2-")
	resp, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatal(err)
	}
	body, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusPartialContent {
		t.Fatalf("status = %d, want 206", resp.StatusCode)
	}
	if string(body) != "LLO" {
		t.Fatalf("body = %q, want the tail after the offset", body)
	}
	if got := resp.Header.Get("Content-Range"); got != "bytes 2-4/5" {
		t.Fatalf("Content-Range = %q", got)
	}
	if got := resp.Header.Get("ETag"); got != `"objects/blake3/ab/cd/abcd"` {
		t.Fatalf("ETag = %q", got)
	}

	whole, err := http.Get(server.URL + "/objects/objects/blake3/ab/cd/abcd")
	if err != nil {
		t.Fatal(err)
	}
	whole.Body.Close()
	if whole.ContentLength != 5 {
		t.Fatalf("Content-Length = %d, want 5", whole.ContentLength)
	}
}

func TestObjectHandlerXAccel(t *testing.T) {
	config, _ := json.Marshal(map[string]string{"root": t.TempDir(), "xaccelPrefix": "/internal-objects/"})
	backend, err := storage.BuildBackend("fs", config)
	if err != nil {
		t.Fatal(err)
	}
	if err := backend.Put(context.Background(), "objects/blake3/ab/cd/abcd", bytes.NewReader([]byte("HELLO")), 5); err != nil {
		t.Fatal(err)
	}
	server := httptest.NewServer(api.ObjectHandler(backend, true, "public, immutable, max-age=31536000"))
	defer server.Close()

	resp, err := http.Get(server.URL + "/objects/objects/blake3/ab/cd/abcd")
	if err != nil {
		t.Fatal(err)
	}
	body, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if got := resp.Header.Get("X-Accel-Redirect"); got != "/internal-objects/objects/blake3/ab/cd/abcd" {
		t.Fatalf("X-Accel-Redirect = %q", got)
	}
	if len(body) != 0 {
		t.Fatalf("expected empty body under x-accel, got %d bytes", len(body))
	}
}
