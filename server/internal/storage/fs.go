package storage

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path"
	"path/filepath"
	"time"
)

func init() {
	RegisterBackend("fs", newFS)
}

var _ Backend = (*fsBackend)(nil)

var _ FileSource = (*fsBackend)(nil)

type fsConfig struct {
	Root         string `json:"root"`
	XAccelPrefix string `json:"xaccelPrefix"`
}

type fsBackend struct {
	root         string
	xaccelPrefix string
}

func newFS(raw json.RawMessage) (Backend, error) {
	var cfg fsConfig
	if err := json.Unmarshal(raw, &cfg); err != nil {
		return nil, err
	}
	if cfg.Root == "" {
		return nil, errors.New("файловому хранилищу нужен каталог: storage.config.root")
	}
	if err := os.MkdirAll(cfg.Root, 0o755); err != nil {
		return nil, err
	}
	prefix := cfg.XAccelPrefix
	if prefix == "" {
		prefix = "/_objects"
	}
	return &fsBackend{root: cfg.Root, xaccelPrefix: prefix}, nil
}

func (b *fsBackend) resolve(key string) string {
	return filepath.Join(b.root, filepath.FromSlash(key))
}

func (b *fsBackend) Readiness(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	file, err := os.Open(b.root)
	if err != nil {
		return err
	}
	defer file.Close()
	_, err = file.Readdirnames(1)
	if errors.Is(err, io.EOF) {
		return nil
	}
	return err
}

const objectMode = 0o644

func (b *fsBackend) Put(_ context.Context, key string, r io.Reader, _ int64) error {
	return b.stage(key, func(tmp *os.File) error {
		_, err := io.Copy(tmp, r)
		return err
	})
}

func (b *fsBackend) PutFromFile(_ context.Context, key, src string, verify func(io.Reader) error) error {
	return b.stage(key, func(tmp *os.File) error {
		if err := cloneFile(tmp, src); err != nil {
			if !cloneUnsupported(err) {
				return err
			}
			if err := copyInto(tmp, src); err != nil {
				return err
			}
		}
		if verify == nil {
			return nil
		}
		if _, err := tmp.Seek(0, io.SeekStart); err != nil {
			return err
		}
		return verify(tmp)
	})
}

func (b *fsBackend) stage(key string, write func(*os.File) error) error {
	full := b.resolve(key)
	parent := filepath.Dir(full)
	if err := os.MkdirAll(parent, 0o755); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(parent, ".tmp-*")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())

	if err := write(tmp); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Chmod(objectMode); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := replaceObject(tmp.Name(), full); err != nil {
		return err
	}
	if dir, err := os.Open(parent); err == nil {
		_ = dir.Sync()
		dir.Close()
	}
	return nil
}

func copyInto(dst *os.File, srcPath string) error {
	if _, err := dst.Seek(0, io.SeekStart); err != nil {
		return err
	}
	if err := dst.Truncate(0); err != nil {
		return err
	}
	src, err := os.Open(srcPath)
	if err != nil {
		return err
	}
	defer src.Close()
	_, err = io.Copy(dst, src)
	return err
}

func (b *fsBackend) Get(_ context.Context, key string) (io.ReadCloser, error) {
	return openObject(b.resolve(key))
}

func (b *fsBackend) Stat(_ context.Context, key string) (int64, bool, error) {
	info, err := os.Stat(b.resolve(key))
	if errors.Is(err, os.ErrNotExist) {
		return 0, false, nil
	}
	if err != nil {
		return 0, false, err
	}
	return info.Size(), true, nil
}

func (b *fsBackend) Delete(_ context.Context, key string) error {
	if err := os.Remove(b.resolve(key)); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

func (b *fsBackend) Locate(_ context.Context, key string, _ time.Duration) (Location, error) {
	return Location{Kind: LocationInternal, InternalPath: path.Join(b.xaccelPrefix, key)}, nil
}
