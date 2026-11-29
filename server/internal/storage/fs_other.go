//go:build !windows

package storage

import "os"

func openObject(path string) (*os.File, error) {
	return os.Open(path)
}

func replaceObject(staged, destination string) error {
	return os.Rename(staged, destination)
}
