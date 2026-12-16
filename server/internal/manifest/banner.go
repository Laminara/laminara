package manifest

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"

	corev1 "github.com/laminara/laminara/gen/go/laminara/core/v1"
)

const maxBannerBytes = 4 << 20

var bannerKinds = []string{"image/png", "image/jpeg", "image/gif", "image/webp"}

func (b *Builder) picture(ctx context.Context, settingsRoot, source, label string) (*corev1.ObjectRef, error) {
	source = strings.TrimSpace(source)
	if source == "" {
		return nil, nil
	}
	path := source
	if !filepath.IsAbs(path) {
		path = filepath.Join(settingsRoot, filepath.FromSlash(source))
	}
	file, err := os.Open(path)
	if err != nil {
		return nil, fmt.Errorf("%s %s не открывается: %w", label, source, err)
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return nil, fmt.Errorf("%s %s не читается: %w", label, source, err)
	}
	if info.Size() > maxBannerBytes {
		return nil, fmt.Errorf("%s %s весит больше %d МБ — уменьшите её", label, source, maxBannerBytes>>20)
	}
	head := make([]byte, 512)
	read, err := io.ReadFull(file, head)
	if err != nil && !errors.Is(err, io.ErrUnexpectedEOF) && !errors.Is(err, io.EOF) {
		return nil, fmt.Errorf("%s %s не читается: %w", label, source, err)
	}
	if !slices.Contains(bannerKinds, http.DetectContentType(head[:read])) {
		return nil, fmt.Errorf("%s %s должна быть в формате PNG, JPEG, GIF или WebP", label, source)
	}
	ref, err := b.cas.PutFile(ctx, path)
	if err != nil {
		return nil, fmt.Errorf("%s %s не сохранилась: %w", label, source, err)
	}
	return ref, nil
}
