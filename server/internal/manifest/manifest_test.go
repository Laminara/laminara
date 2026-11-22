package manifest_test

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	corev1 "github.com/laminara/laminara/gen/go/laminara/core/v1"
	"github.com/laminara/laminara/server/internal/manifest"
	"github.com/laminara/laminara/server/internal/progress"
	"github.com/laminara/laminara/server/internal/storage"
)

func newCAS(t *testing.T) (*storage.CAS, storage.Backend) {
	t.Helper()
	config, _ := json.Marshal(map[string]string{"root": t.TempDir()})
	backend, err := storage.BuildBackend("fs", config)
	if err != nil {
		t.Fatal(err)
	}
	return storage.NewCAS(backend, corev1.HashAlgo_HASH_ALGO_BLAKE3), backend
}

func writeTree(t *testing.T, files map[string]string) string {
	t.Helper()
	root := t.TempDir()
	for name, content := range files {
		full := filepath.Join(root, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return root
}

func hashRef(value byte) *corev1.ManifestFile {
	return &corev1.ManifestFile{
		Object: &corev1.ObjectRef{Hash: &corev1.Hash{Algo: corev1.HashAlgo_HASH_ALGO_BLAKE3, Value: []byte{value}}},
	}
}

func TestBuildSignVerify(t *testing.T) {
	ctx := context.Background()
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"mods/a.jar":   "alpha",
		"config/b.txt": "bravo",
	})
	built, err := manifest.NewBuilder(cas).Build(ctx, root, "test-pack", "1.0.0")
	if err != nil {
		t.Fatalf("build: %v", err)
	}
	if len(built.Files) != 2 {
		t.Fatalf("files = %d", len(built.Files))
	}
	if built.TotalSize != uint64(len("alpha")+len("bravo")) {
		t.Fatalf("total = %d", built.TotalSize)
	}

	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	canonical, signature, err := manifest.NewSigner(priv).Sign(built)
	if err != nil {
		t.Fatal(err)
	}
	if !manifest.Verify(pub, canonical, signature) {
		t.Fatal("valid signature rejected")
	}
	tampered := bytes.Clone(canonical)
	tampered[len(tampered)-1] ^= 0xff
	if manifest.Verify(pub, tampered, signature) {
		t.Fatal("tampered manifest verified")
	}
}

func TestCanonicalOrderIndependent(t *testing.T) {
	a := &corev1.Manifest{Files: []*corev1.ManifestFile{
		func() *corev1.ManifestFile { f := hashRef(2); f.Path = "b"; return f }(),
		func() *corev1.ManifestFile { f := hashRef(1); f.Path = "a"; return f }(),
	}}
	b := &corev1.Manifest{Files: []*corev1.ManifestFile{
		func() *corev1.ManifestFile { f := hashRef(1); f.Path = "a"; return f }(),
		func() *corev1.ManifestFile { f := hashRef(2); f.Path = "b"; return f }(),
	}}
	ca, err := manifest.Canonical(a)
	if err != nil {
		t.Fatal(err)
	}
	cb, err := manifest.Canonical(b)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(ca, cb) {
		t.Fatal("canonical form depends on file order")
	}
}

type recorder struct {
	events []progress.Event
}

func (r *recorder) Report(event progress.Event) {
	r.events = append(r.events, event)
}

func TestBuildReportsIndexedFiles(t *testing.T) {
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"mods/a.jar":           "alpha",
		"config/b.txt":         "bravo",
		".laminara/hidden.txt": "charlie",
	})
	reporter := &recorder{}
	ctx := progress.With(context.Background(), reporter)
	built, err := manifest.NewBuilder(cas).Build(ctx, root, "p", "1")
	if err != nil {
		t.Fatal(err)
	}
	if len(reporter.events) != len(built.Files) {
		t.Fatalf("events = %d, files = %d", len(reporter.events), len(built.Files))
	}
	for i, event := range reporter.events {
		if event.Phase != "Индексация файлов" {
			t.Fatalf("event %d phase = %q", i, event.Phase)
		}
		if event.Total != 0 || event.Current != 0 {
			t.Fatalf("event %d reports a total it cannot know", i)
		}
		if event.Message == "" {
			t.Fatalf("event %d carries no count", i)
		}
	}
	if reporter.events[0].Message != "1 файл" || reporter.events[1].Message != "2 файла" {
		t.Fatalf("counts = %q, %q", reporter.events[0].Message, reporter.events[1].Message)
	}
}

func TestBuildRefusesUnreadableTree(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root reads through the removed permissions")
	}
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"mods/a.jar":   "alpha",
		"locked/b.txt": "bravo",
	})
	locked := filepath.Join(root, "locked")
	if err := os.Chmod(locked, 0o000); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(locked, 0o700) })
	if _, err := manifest.NewBuilder(cas).Build(context.Background(), root, "p", "1"); err == nil {
		t.Fatal("a tree with an unreadable directory must fail the build")
	}
}

func TestALibraryTheLoaderOpensByPathIsPublishedToo(t *testing.T) {
	ctx := context.Background()
	cas, _ := newCAS(t)

	shared := writeTree(t, map[string]string{
		"libraries/net/minecraftforge/fmlloader/1/fmlloader-1.jar":           "на classpath",
		"libraries/net/minecraftforge/fmlcore/1/fmlcore-1.jar":               "грузится по пути",
		"libraries/net/minecraftforge/installertools/1/installertools-1.jar": "инструмент установщика",
		"versions/1.20.1/1.20.1.jar":                                         "клиент",
		"mods/a.jar":                                                         "мод",
	})
	platformDir := filepath.Join(shared, "platforms", "linux")
	if err := os.MkdirAll(platformDir, 0o755); err != nil {
		t.Fatal(err)
	}
	profile := manifest.LaunchProfile{
		MainClass:   "cpw.mods.bootstraplauncher.BootstrapLauncher",
		PlatformKey: "linux",
		ClientJar:   "versions/1.20.1/1.20.1.jar",
		Classpath: []string{
			"libraries/net/minecraftforge/fmlloader/1/fmlloader-1.jar",
			"versions/1.20.1/1.20.1.jar",
		},
		ExtraLibraries: []string{"libraries/net/minecraftforge/fmlcore/1/fmlcore-1.jar"},
	}
	data, err := json.Marshal(profile)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(platformDir, manifest.LaunchProfileName), data, 0o644); err != nil {
		t.Fatal(err)
	}

	built, err := manifest.NewBuilder(cas).BuildPlatform(ctx,
		manifest.Sources{Shared: shared, Platform: platformDir},
		shared, "test-pack", "1.0.0", corev1.Platform_PLATFORM_LINUX)
	if err != nil {
		t.Fatal(err)
	}

	shipped := map[string]bool{}
	for _, file := range built.Files {
		shipped[file.Path] = true
	}
	if !shipped["libraries/net/minecraftforge/fmlcore/1/fmlcore-1.jar"] {
		t.Fatal("fmlcore не уехал игроку: FML открывает его по пути мимо classpath, и без него игра падает на старте")
	}
	if !shipped["libraries/net/minecraftforge/fmlloader/1/fmlloader-1.jar"] {
		t.Fatal("библиотека с classpath обязана публиковаться")
	}
	if shipped["libraries/net/minecraftforge/installertools/1/installertools-1.jar"] {
		t.Fatal("инструмент установщика игроку не нужен")
	}
}

func writeSettings(t *testing.T, root string, settings manifest.Settings) {
	t.Helper()
	data, err := json.MarshalIndent(settings, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, manifest.SettingsFileName), data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestVerifyExclusionSkipsIndexing(t *testing.T) {
	ctx := context.Background()
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"mods/a.jar":            "alpha",
		"mods/.index/cache.bin": "cache",
		"tech/notes.txt":        "local-only",
		"config/b.txt":          "bravo",
	})
	writeSettings(t, root, manifest.Settings{
		UserWritable:    []string{"config/"},
		Enforced:        []string{},
		VerifyExclusion: []string{"mods/.index/", "tech/"},
		LiveVerify:    []string{},
	})
	built, err := manifest.NewBuilder(cas).Build(ctx, root, "test-pack", "1.0.0")
	if err != nil {
		t.Fatalf("build: %v", err)
	}
	paths := map[string]bool{}
	for _, file := range built.Files {
		paths[file.Path] = true
	}
	if paths["mods/.index/cache.bin"] || paths["tech/notes.txt"] {
		t.Fatalf("excluded files must not be indexed: %v", paths)
	}
	if !paths["mods/a.jar"] || !paths["config/b.txt"] {
		t.Fatalf("regular files must survive: %v", paths)
	}
	if built.TotalSize != uint64(len("alpha")+len("bravo")) {
		t.Fatalf("excluded bytes leaked into total: %d", built.TotalSize)
	}
	if len(built.VerifyExclusion) != 2 {
		t.Fatalf("verifyExclusion must be carried to the manifest: %v", built.VerifyExclusion)
	}
}

func TestLiveVerifyBehavesLikeEnforced(t *testing.T) {
	ctx := context.Background()
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"mods/a.jar":   "alpha",
		"options.txt":  "options",
		"config/b.txt": "bravo",
	})
	writeSettings(t, root, manifest.Settings{
		UserWritable: []string{"options.txt", "config/"},
		LiveVerify: []string{"mods/"},
	})
	built, err := manifest.NewBuilder(cas).Build(ctx, root, "test-pack", "1.0.0")
	if err != nil {
		t.Fatalf("build: %v", err)
	}
	policy := map[string]corev1.FilePolicy{}
	for _, file := range built.Files {
		policy[file.Path] = file.Policy
	}
	if policy["mods/a.jar"] != corev1.FilePolicy_FILE_POLICY_ENFORCED {
		t.Fatalf("verify file must behave like enforced at startup, got %v", policy["mods/a.jar"])
	}
	if policy["options.txt"] != corev1.FilePolicy_FILE_POLICY_USER_WRITABLE {
		t.Fatalf("writable file must stay writable, got %v", policy["options.txt"])
	}
	if len(built.LiveVerify) != 1 || built.LiveVerify[0] != "mods/" {
		t.Fatalf("liveVerify must be carried to the manifest: %v", built.LiveVerify)
	}
}

func TestBuildRejectsCriticalExclusions(t *testing.T) {
	ctx := context.Background()
	cases := []struct {
		name       string
		exclusions []string
		tree       map[string]string
	}{
		{"mods целиком", []string{"mods/"}, map[string]string{"mods/a.jar": "alpha"}},
		{"корневой jar", []string{"launcher.jar"}, map[string]string{"launcher.jar": "boot"}},
		{"версии", []string{"versions/**"}, map[string]string{"versions/1.0/1.0.jar": "game"}},
	}
	for _, c := range cases {
		cas, _ := newCAS(t)
		root := writeTree(t, c.tree)
		writeSettings(t, root, manifest.Settings{VerifyExclusion: c.exclusions})
		_, err := manifest.NewBuilder(cas).Build(ctx, root, "test-pack", "1.0.0")
		if err == nil {
			t.Fatalf("%s: build must fail", c.name)
		}
		if !bytes.Contains([]byte(err.Error()), []byte("verifyExclusion")) {
			t.Fatalf("%s: unexpected error: %v", c.name, err)
		}
	}
}

func TestBuildRejectsBrokenGroupPatterns(t *testing.T) {
	ctx := context.Background()
	cases := []struct {
		name       string
		exclusions []string
		verifies   []string
	}{
		{"дубликат", []string{"mods/.index/", "mods/.index/"}, nil},
		{"подъём", []string{"a/../b/"}, nil},
		{"абсолютный", []string{"/mods/"}, nil},
		{"клиентское состояние", []string{".laminara/"}, nil},
		{"пустой verify", nil, []string{""}},
	}
	for _, c := range cases {
		cas, _ := newCAS(t)
		root := writeTree(t, map[string]string{"mods/a.jar": "alpha"})
		writeSettings(t, root, manifest.Settings{VerifyExclusion: c.exclusions, LiveVerify: c.verifies})
		_, err := manifest.NewBuilder(cas).Build(ctx, root, "test-pack", "1.0.0")
		if err == nil {
			t.Fatalf("%s: build must fail", c.name)
		}
	}
}

func TestDirectoryHintsMirrorEmptyVerifyFolders(t *testing.T) {
	ctx := context.Background()
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"mods/a.jar":             "alpha",
		"mods/nested/deep/t.txt": "deep",
	})
	for _, dir := range []string{
		"mods/пустая",
		"mods/nested/пустая",
		"mods/nested/deep/пустая",
		"tech/пустая",
		"свободная",
	} {
		if err := os.MkdirAll(filepath.Join(root, filepath.FromSlash(dir)), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	writeSettings(t, root, manifest.Settings{
		VerifyExclusion: []string{"tech/"},
		LiveVerify:    []string{"mods/"},
	})
	built, err := manifest.NewBuilder(cas).Build(ctx, root, "test-pack", "1.0.0")
	if err != nil {
		t.Fatalf("build: %v", err)
	}
	hints := map[string]bool{}
	for _, hint := range built.DirectoryHints {
		hints[hint] = true
	}
	for _, want := range []string{"mods/пустая", "mods/nested/пустая", "mods/nested/deep/пустая"} {
		if !hints[want] {
			t.Fatalf("пустая папка внутри verify-группы должна попасть в подсказки: %q, есть %v", want, built.DirectoryHints)
		}
	}
	for _, foreign := range []string{"tech/пустая", "свободная", "mods", "mods/nested", "mods/nested/deep"} {
		if hints[foreign] {
			t.Fatalf("лишняя подсказка %q: папка вне verify-группы либо непустая: %v", foreign, built.DirectoryHints)
		}
	}
}

func TestDirectoryHintsEmptyWithoutVerifyGroups(t *testing.T) {
	ctx := context.Background()
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{"mods/a.jar": "alpha"})
	if err := os.MkdirAll(filepath.Join(root, "mods", "пустая"), 0o755); err != nil {
		t.Fatal(err)
	}
	writeSettings(t, root, manifest.Settings{})
	built, err := manifest.NewBuilder(cas).Build(ctx, root, "test-pack", "1.0.0")
	if err != nil {
		t.Fatalf("build: %v", err)
	}
	if len(built.DirectoryHints) != 0 {
		t.Fatalf("без verify-групп подсказок быть не должно: %v", built.DirectoryHints)
	}
}
