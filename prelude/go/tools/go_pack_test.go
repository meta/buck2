/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package main

import (
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"testing"
)

const emptyArchive = "!<arch>\n"

func writeFile(t *testing.T, path, data string, mode fs.FileMode) {
	t.Helper()
	if err := os.WriteFile(path, []byte(data), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(path, mode); err != nil {
		t.Fatal(err)
	}
}

func TestPackAppendsMembersInOrder(t *testing.T) {
	dir := t.TempDir()
	archive := filepath.Join(dir, "pkg.a")
	odd := filepath.Join(dir, "b.o")
	long := filepath.Join(dir, "abcdefghijklmnopq.o")
	out := filepath.Join(dir, "out.a")
	writeFile(t, archive, emptyArchive, 0o644)
	writeFile(t, odd, "abc", 0o644)
	writeFile(t, long, "ab", 0o644)

	if err := pack(out, archive, []string{odd, long}); err != nil {
		t.Fatal(err)
	}

	// A member of odd size is padded to an even one, and a name is cut at 16 bytes.
	want := emptyArchive +
		"b.o             0           0     0     644     3         `\nabc\x00" +
		"abcdefghijklmnop0           0     0     644     2         `\nab"
	if got, err := os.ReadFile(out); err != nil || string(got) != want {
		t.Errorf("archive = %q, %v; want %q", got, err, want)
	}
}

func TestPackIgnoresTheFileMode(t *testing.T) {
	var want string
	for _, mode := range []fs.FileMode{0o444, 0o644, 0o755} {
		dir := t.TempDir()
		archive := filepath.Join(dir, "pkg.a")
		object := filepath.Join(dir, "a.o")
		out := filepath.Join(dir, "out.a")
		writeFile(t, archive, emptyArchive, 0o644)
		writeFile(t, object, "object", mode)
		if err := pack(out, archive, []string{object}); err != nil {
			t.Fatal(err)
		}
		got, err := os.ReadFile(out)
		if err != nil {
			t.Fatal(err)
		}
		if want == "" {
			want = string(got)
		}
		if string(got) != want {
			t.Errorf("archive of an object with mode %o = %q, want %q", mode, got, want)
		}
	}
}

func TestPackReportsAMissingObject(t *testing.T) {
	dir := t.TempDir()
	archive := filepath.Join(dir, "pkg.a")
	missing := filepath.Join(dir, "missing.o")
	out := filepath.Join(dir, "out.a")
	writeFile(t, archive, emptyArchive, 0o644)

	err := pack(out, archive, []string{missing})

	var pathErr *fs.PathError
	if !errors.As(err, &pathErr) || pathErr.Path != missing {
		t.Errorf("pack = %v, want an *fs.PathError for %q", err, missing)
	}
	if _, err := os.Stat(out); !errors.Is(err, fs.ErrNotExist) {
		t.Errorf("stat %q = %v, want fs.ErrNotExist", out, err)
	}
}
