package manifest_test

import (
	"bytes"
	"context"
	"image"
	"image/png"
	"strings"
	"testing"

	corev1 "github.com/laminara/laminara/gen/go/laminara/core/v1"
	"github.com/laminara/laminara/server/internal/manifest"
	"github.com/laminara/laminara/server/internal/storage"
)

func pngBytes(t *testing.T) string {
	t.Helper()
	var out bytes.Buffer
	if err := png.Encode(&out, image.NewRGBA(image.Rect(0, 0, 4, 4))); err != nil {
		t.Fatal(err)
	}
	return out.String()
}

func checkPublishedPicture(t *testing.T, name string, getPicture func(*corev1.Manifest) *corev1.ObjectRef) {
	t.Helper()
	cas, backend := newCAS(t)
	picture := pngBytes(t)
	path := ".laminara/" + name + ".png"
	root := writeTree(t, map[string]string{
		"mods/a.jar":              "jar",
		path:                      picture,
		manifest.SettingsFileName: `{"userWritable":[],"enforced":[],"` + name + `":"` + path + `"}`,
	})

	built, err := manifest.NewBuilder(cas).Build(context.Background(), root, "p", "1")
	if err != nil {
		t.Fatal(err)
	}
	ref := getPicture(built)
	if ref == nil || ref.Size != uint64(len(picture)) {
		t.Fatalf("%s = %v, ожидался объект размером %d байт", name, ref, len(picture))
	}
	for _, file := range built.Files {
		if strings.Contains(file.Path, name) {
			t.Fatalf("картинка попала в файлы игры: %s", file.Path)
		}
	}
	key := storage.ObjectKey(ref.Hash.Algo, ref.Hash.Value)
	stored, exists, err := backend.Stat(context.Background(), key)
	if err != nil || !exists || stored != int64(len(picture)) {
		t.Fatalf("%s в хранилище %q: размер %d, найден %v, ошибка %v", name, key, stored, exists, err)
	}
}

func TestBannerIsPublishedAsAnObjectAndNotAsAGameFile(t *testing.T) {
	checkPublishedPicture(t, "banner", (*corev1.Manifest).GetBanner)
}

func TestCoverIsPublishedAsAnObjectAndNotAsAGameFile(t *testing.T) {
	checkPublishedPicture(t, "cover", (*corev1.Manifest).GetCover)
}

func TestBannerThatIsNotAPictureIsRefused(t *testing.T) {
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"banner.txt":              "not a picture",
		manifest.SettingsFileName: `{"userWritable":[],"enforced":[],"banner":"banner.txt"}`,
	})

	_, err := manifest.NewBuilder(cas).Build(context.Background(), root, "p", "1")
	if err == nil || !strings.Contains(err.Error(), "картинка сборки") {
		t.Fatalf("ожидалась ошибка о картинке сборки, получено %v", err)
	}
}

func TestCoverThatIsNotAPictureIsRefused(t *testing.T) {
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		".laminara/banner.png":    pngBytes(t),
		".laminara/cover.txt":     "текст",
		manifest.SettingsFileName: `{"banner":".laminara/banner.png","cover":".laminara/cover.txt"}`,
	})

	_, err := manifest.NewBuilder(cas).Build(context.Background(), root, "p", "1")
	if err == nil || !strings.Contains(err.Error(), "широкая картинка сборки") {
		t.Fatalf("ожидалась ошибка о широкой картинке сборки, получено %v", err)
	}
}

func TestBuildWithoutBannerHasNone(t *testing.T) {
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{"mods/a.jar": "jar"})

	built, err := manifest.NewBuilder(cas).Build(context.Background(), root, "p", "1")
	if err != nil {
		t.Fatal(err)
	}
	if built.Banner != nil {
		t.Fatalf("banner = %v, want none", built.Banner)
	}
	if built.Cover != nil {
		t.Fatalf("сборка без широкой картинки получила cover = %v", built.Cover)
	}
}
