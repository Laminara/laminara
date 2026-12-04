package manifest_test

import (
	"bytes"
	"context"
	"image"
	"image/png"
	"strings"
	"testing"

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

func TestBannerIsPublishedAsAnObjectAndNotAsAGameFile(t *testing.T) {
	cas, backend := newCAS(t)
	picture := pngBytes(t)
	root := writeTree(t, map[string]string{
		"mods/a.jar":              "jar",
		".laminara/banner.png":    picture,
		manifest.SettingsFileName: `{"userWritable":[],"enforced":[],"banner":".laminara/banner.png"}`,
	})

	built, err := manifest.NewBuilder(cas).Build(context.Background(), root, "p", "1")
	if err != nil {
		t.Fatal(err)
	}
	if built.Banner == nil || built.Banner.Size != uint64(len(picture)) {
		t.Fatalf("banner = %v, want an object of %d bytes", built.Banner, len(picture))
	}
	for _, file := range built.Files {
		if strings.Contains(file.Path, "banner") {
			t.Fatalf("banner shipped as a game file: %s", file.Path)
		}
	}
	key := storage.ObjectKey(built.Banner.Hash.Algo, built.Banner.Hash.Value)
	stored, exists, err := backend.Stat(context.Background(), key)
	if err != nil || !exists || stored != int64(len(picture)) {
		t.Fatalf("stored banner %q: size %d, exists %v, err %v", key, stored, exists, err)
	}
}

func TestBannerThatIsNotAPictureIsRefused(t *testing.T) {
	cas, _ := newCAS(t)
	root := writeTree(t, map[string]string{
		"banner.txt":              "not a picture",
		manifest.SettingsFileName: `{"userWritable":[],"enforced":[],"banner":"banner.txt"}`,
	})

	_, err := manifest.NewBuilder(cas).Build(context.Background(), root, "p", "1")
	if err == nil || !strings.Contains(err.Error(), "картинк") {
		t.Fatalf("err = %v, want a refusal that names the picture", err)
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
}
