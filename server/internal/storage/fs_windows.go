package storage

import (
	"os"
	"path/filepath"
)

func openObject(path string) (*os.File, error) {
	dir, err := os.OpenRoot(filepath.Dir(path))
	if err != nil {
		return nil, err
	}
	defer dir.Close()
	return dir.Open(filepath.Base(path))
}

func replaceObject(staged, destination string) error {
	dir, err := os.OpenRoot(filepath.Dir(destination))
	if err != nil {
		return err
	}
	defer dir.Close()
	return dir.Rename(filepath.Base(staged), filepath.Base(destination))
}
