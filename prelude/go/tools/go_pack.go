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
	"bytes"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// memberNameWidth is the byte width of an archive member's name field.
const memberNameWidth = 16

// appendMember appends data to buf as an archive member named after path's
// base name. It writes the header that packInternal in cmd/go writes:
// https://go.googlesource.com/go/+/refs/tags/go1.27.3/src/cmd/go/internal/work/gc.go
// The header's time, owner, group, and mode are fixed, so the bytes depend
// only on path's base name and data.
func appendMember(buf *bytes.Buffer, path string, data []byte) {
	name := filepath.Base(path)
	if len(name) > memberNameWidth {
		name = name[:memberNameWidth]
	} else {
		name += strings.Repeat(" ", memberNameWidth-len(name))
	}
	fmt.Fprintf(buf, "%s%-12d%-6d%-6d%-8o%-10d`\n", name, 0, 0, 0, 0o644, len(data))
	buf.Write(data)
	if len(data)%2 == 1 {
		buf.WriteByte(0)
	}
}

// pack writes archive's bytes to output, followed by one archive member
// per entry of files, in order. It reads every input before it writes
// output, and a missing or unreadable input leaves output unwritten.
func pack(output, archive string, files []string) error {
	data, err := os.ReadFile(archive)
	if err != nil {
		return fmt.Errorf("reading archive %q: %w", archive, err)
	}
	var buf bytes.Buffer
	buf.Write(data)
	for _, file := range files {
		member, err := os.ReadFile(file)
		if err != nil {
			return fmt.Errorf("reading object %q: %w", file, err)
		}
		appendMember(&buf, file, member)
	}
	if err := os.WriteFile(output, buf.Bytes(), 0o644); err != nil {
		return fmt.Errorf("writing archive %q: %w", output, err)
	}
	return nil
}

func main() {
	if len(os.Args) < 4 {
		fmt.Fprintf(os.Stderr, "error: go_pack takes at least 3 arguments, and received %d\n", len(os.Args)-1)
		fmt.Fprintln(os.Stderr, "Usage: go_pack OUT ARCHIVE FILE...")
		os.Exit(2)
	}
	out, archive, files := os.Args[1], os.Args[2], os.Args[3:]
	if err := pack(out, archive, files); err != nil {
		fmt.Fprintf(os.Stderr, "error: Packing %q: %v\n", out, err)
		os.Exit(1)
	}
}
