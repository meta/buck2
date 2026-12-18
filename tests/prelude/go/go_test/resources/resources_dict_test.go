/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package resources

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestDictResource(t *testing.T) {
	out, err := os.ReadFile("renamed/input")
	if err != nil {
		t.Error("Could not read file 'renamed/input':", err)
	}

	if string(out) != "hello\n" {
		t.Errorf("Bad data read - expected 'hello\\n', got %v", string(out))
	}
}

func TestDictResourceManifest(t *testing.T) {
	exe, err := os.Executable()
	if err != nil {
		t.Fatal("Could not find the test executable:", err)
	}
	data, err := os.ReadFile(exe + ".resources.json")
	if err != nil {
		t.Fatal("Could not read the resources manifest:", err)
	}
	var manifest map[string]string
	if err := json.Unmarshal(data, &manifest); err != nil {
		t.Fatal("Could not parse the resources manifest:", err)
	}
	entry, ok := manifest["renamed/input"]
	if !ok {
		t.Fatalf("No 'renamed/input' entry in the resources manifest: %v", manifest)
	}
	out, err := os.ReadFile(filepath.Join(filepath.Dir(exe), entry))
	if err != nil {
		t.Fatal("Could not read the manifest entry for 'renamed/input':", err)
	}
	if string(out) != "hello\n" {
		t.Errorf("Bad data read - expected 'hello\\n', got %v", string(out))
	}
}
