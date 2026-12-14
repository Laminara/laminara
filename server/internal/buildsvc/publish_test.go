package buildsvc_test

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"google.golang.org/protobuf/proto"

	corev1 "github.com/laminara/laminara/gen/go/laminara/core/v1"
	"github.com/laminara/laminara/server/internal/buildsvc"
	"github.com/laminara/laminara/server/internal/catalog"
	"github.com/laminara/laminara/server/internal/manifest"
	"github.com/laminara/laminara/server/internal/storage"
)

func TestPublishChecksSharedObjectsOnceAndRepairsOnNextPublish(t *testing.T) {
	ctx := t.Context()
	dir := t.TempDir()
	build := filepath.Join(dir, "pack")
	for _, key := range []string{"linux", "windows-x64"} {
		writeProfile(t, filepath.Join(build, "platforms", key), key)
	}
	payload := []byte("shared content")
	if err := os.WriteFile(filepath.Join(build, "shared.txt"), payload, 0o644); err != nil {
		t.Fatal(err)
	}
	config, err := json.Marshal(map[string]string{"root": t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	backend, err := storage.BuildBackend("fs", config)
	if err != nil {
		t.Fatal(err)
	}
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	const algo = corev1.HashAlgo_HASH_ALGO_BLAKE3
	cas := storage.NewCAS(backend, algo)
	ref, err := cas.Put(ctx, bytes.NewReader(payload))
	if err != nil {
		t.Fatal(err)
	}
	key := storage.ObjectKey(algo, ref.Hash.Value)
	tracked := &trackedPublishBackend{Backend: backend, key: key}
	service := buildsvc.NewService(storage.NewCAS(tracked, algo), manifest.NewSigner(priv), dir)
	run(t, service, "publish", "pack")
	if tracked.stats != 1 || tracked.reads != 1 {
		t.Errorf("one publication checked the shared object %d times by size and %d times by hash, want 1 each", tracked.stats, tracked.reads)
	}
	corrupt := bytes.Repeat([]byte{'x'}, len(payload))
	if err := backend.Put(ctx, key, bytes.NewReader(corrupt), int64(len(corrupt))); err != nil {
		t.Fatal(err)
	}
	run(t, service, "publish", "pack")
	if tracked.stats != 2 || tracked.reads != 2 {
		t.Errorf("each publication must check the shared object once, got %d size checks and %d hash checks", tracked.stats, tracked.reads)
	}
	reader, err := cas.Get(ctx, ref)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	got, err := io.ReadAll(reader)
	if err != nil || !bytes.Equal(got, payload) {
		t.Fatalf("second publication did not restore the object: %q, %v", got, err)
	}
}

type trackedPublishBackend struct {
	storage.Backend
	key          string
	stats, reads int
}

func (b *trackedPublishBackend) Stat(ctx context.Context, key string) (int64, bool, error) {
	if key == b.key {
		b.stats++
	}
	return b.Backend.Stat(ctx, key)
}

func (b *trackedPublishBackend) Get(ctx context.Context, key string) (io.ReadCloser, error) {
	if key == b.key {
		b.reads++
	}
	return b.Backend.Get(ctx, key)
}

func TestPublishIsServedByCatalog(t *testing.T) {
	dir := t.TempDir()
	writeProfile(t, filepath.Join(dir, "pack"), "")
	writeProfile(t, filepath.Join(dir, "boxed", "linux"), "linux")

	config, err := json.Marshal(map[string]string{"root": t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	backend, err := storage.BuildBackend("fs", config)
	if err != nil {
		t.Fatal(err)
	}
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}

	service := buildsvc.NewService(storage.NewCAS(backend, corev1.HashAlgo_HASH_ALGO_BLAKE3), manifest.NewSigner(priv), dir)
	published := catalog.New(dir)
	service.SetCatalog(published)

	run(t, service, "publish", "pack")
	run(t, service, "publish", "boxed")

	flat := catalog.ManifestPath(dir, "pack", corev1.Platform_PLATFORM_UNSPECIFIED)
	perPlatform := catalog.ManifestPath(dir, "boxed", corev1.Platform_PLATFORM_LINUX)
	for _, path := range []string{flat, catalog.SignaturePath(flat), perPlatform, catalog.SignaturePath(perPlatform)} {
		if _, err := os.Stat(path); err != nil {
			t.Fatalf("publish must leave %s behind: %v", path, err)
		}
	}

	names, err := published.List()
	if err != nil || len(names) != 2 {
		t.Fatalf("catalog must see both published builds: %v, err = %v", names, err)
	}

	canonical, signature, err := published.Get("pack", corev1.Platform_PLATFORM_UNSPECIFIED)
	if err != nil {
		t.Fatal(err)
	}
	stored, err := os.ReadFile(flat)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(canonical, stored) || len(signature) == 0 {
		t.Fatal("get must return the published manifest with its signature")
	}
	if !manifest.Verify(pub, canonical, signature) {
		t.Fatal("served manifest must verify against the publishing key")
	}
	var m corev1.Manifest
	if err := proto.Unmarshal(canonical, &m); err != nil {
		t.Fatal(err)
	}
	if m.Modpack != "pack" {
		t.Fatalf("catalog must keep the build name: %s", m.Modpack)
	}

	variant, variantSignature, err := published.Get("boxed", corev1.Platform_PLATFORM_LINUX)
	if err != nil {
		t.Fatal(err)
	}
	if !manifest.Verify(pub, variant, variantSignature) {
		t.Fatal("served platform variant must verify against the publishing key")
	}
	if _, _, err := published.Get("boxed", corev1.Platform_PLATFORM_UNSPECIFIED); !errors.Is(err, catalog.ErrPlatformUnavailable) {
		t.Fatalf("unpublished platform must be reported, got %v", err)
	}

	run(t, service, "delete", "pack")
	for _, path := range []string{flat, catalog.SignaturePath(flat)} {
		if _, err := os.Stat(path); !os.IsNotExist(err) {
			t.Fatalf("delete must remove %s: %v", path, err)
		}
	}
	published.Refresh()
	if names, err := published.List(); err != nil || len(names) != 1 || names[0] != "boxed" {
		t.Fatalf("deleted build must leave the catalog: %v, err = %v", names, err)
	}
}

func writeProfile(t *testing.T, dir, platformKey string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Join(dir, "mods"), 0o755); err != nil {
		t.Fatal(err)
	}
	launch, err := json.Marshal(manifest.LaunchProfile{VersionID: "1.21.1", PlatformKey: platformKey})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, manifest.LaunchProfileName), launch, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "mods", "a.jar"), []byte("mod-bytes"), 0o644); err != nil {
		t.Fatal(err)
	}
	guardName := "laminara-guard.so"
	if strings.Contains(platformKey, "windows") {
		guardName = "laminara-guard.dll"
	} else if strings.Contains(platformKey, "mac") {
		guardName = "liblaminara_guard.dylib"
	}
	if err := os.MkdirAll(filepath.Join(dir, "libraries", "laminara", "guard"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "libraries", "laminara", "guard", guardName), []byte("guard"), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestPublishAutoPlacesGuardFromServerPack(t *testing.T) {
	dir := t.TempDir()
	build := filepath.Join(dir, "pack")
	// профиль платформы без сторожа: publish должен взять бинарь из пакета сервера
	if err := os.MkdirAll(filepath.Join(build, "platforms", "linux", "mods"), 0o755); err != nil {
		t.Fatal(err)
	}
	launch, err := json.Marshal(manifest.LaunchProfile{VersionID: "1.21.1", PlatformKey: "linux"})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(build, "platforms", "linux", manifest.LaunchProfileName), launch, 0o644); err != nil {
		t.Fatal(err)
	}
	source := filepath.Join(dir, "server-pack")
	if err := os.MkdirAll(filepath.Join(source, "linux"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(source, "linux", "laminara-guard.so"), []byte("guard"), 0o644); err != nil {
		t.Fatal(err)
	}
	config, err := json.Marshal(map[string]string{"root": t.TempDir()})
	if err != nil {
		t.Fatal(err)
	}
	backend, err := storage.BuildBackend("fs", config)
	if err != nil {
		t.Fatal(err)
	}
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	service := buildsvc.NewService(storage.NewCAS(backend, corev1.HashAlgo_HASH_ALGO_BLAKE3), manifest.NewSigner(priv), dir)
	service.SetGuardSource(source)

	run(t, service, "publish", "pack")

	got, err := os.ReadFile(filepath.Join(build, "platforms", "linux", "libraries", "laminara", "guard", "laminara-guard.so"))
	if err != nil {
		t.Fatalf("publish must auto-place the guard from the server pack: %v", err)
	}
	if !bytes.Equal(got, []byte("guard")) {
		t.Fatal("auto-placed guard must be copied verbatim")
	}
}

func run(t *testing.T, service *buildsvc.Service, name string, args ...string) {
	t.Helper()
	for _, cmd := range service.Commands() {
		if cmd.Name != name {
			continue
		}
		var out bytes.Buffer
		if err := cmd.Run(context.Background(), args, &out); err != nil {
			t.Fatalf("%s %s: %v", name, strings.Join(args, " "), err)
		}
		return
	}
	t.Fatalf("команда %s не зарегистрирована", name)
}
