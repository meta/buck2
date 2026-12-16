/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package driver

import (
	"slices"
	"testing"

	"golang.org/x/tools/go/packages"
)

func packageID(pkg *packages.Package) string { return pkg.ID }

func packageIDs(pkgs []*packages.Package) []string {
	ids := make([]string, 0, len(pkgs))
	for _, pkg := range pkgs {
		ids = append(ids, pkg.ID)
	}
	return ids
}

// A std package that a Buck package imports is added once as a dependency and once
// for the "std" pattern. The response must name it only once and keep the first copy.
func TestDropRepeatedIDsDropsRepeatedStdPackages(t *testing.T) {
	asDependency := &packages.Package{ID: "internal/goarch", PkgPath: "internal/goarch"}
	forPattern := &packages.Package{ID: "internal/goarch", PkgPath: "internal/goarch"}
	pkgs := []*packages.Package{
		{ID: "fbcode//foo:foo", PkgPath: "foo"},
		asDependency,
		{ID: "fmt", PkgPath: "fmt"},
		forPattern,
		{ID: "fmt", PkgPath: "fmt"},
		{ID: "bufio", PkgPath: "bufio"},
	}

	got := dropRepeatedIDs(pkgs, packageID)

	want := []string{"fbcode//foo:foo", "internal/goarch", "fmt", "bufio"}
	if ids := packageIDs(got); !slices.Equal(ids, want) {
		t.Fatalf("dropRepeatedIDs IDs = %v, want %v", ids, want)
	}
	if got[1] != asDependency {
		t.Fatalf("dropRepeatedIDs kept the later copy of internal/goarch")
	}
}

// Test variants of one Go package have different IDs and must all stay.
func TestDropRepeatedIDsKeepsPackagesWithDistinctIDs(t *testing.T) {
	pkgs := []*packages.Package{
		{ID: "fbcode//foo:foo", PkgPath: "foo"},
		{ID: "fbcode//foo:foo_test", PkgPath: "foo"},
		{ID: "fmt [fmt.test]", PkgPath: "fmt"},
		{ID: "fmt", PkgPath: "fmt"},
	}

	want := packageIDs(pkgs)

	got := dropRepeatedIDs(pkgs, packageID)

	if ids := packageIDs(got); !slices.Equal(ids, want) {
		t.Fatalf("dropRepeatedIDs IDs = %v, want %v", ids, want)
	}
}

func TestDropRepeatedIDsDropsRepeatedRoots(t *testing.T) {
	got := dropRepeatedIDs([]string{"fbcode//foo:foo", "fmt", "fbcode//foo:foo", "os", "fmt"}, func(id string) string { return id })

	want := []string{"fbcode//foo:foo", "fmt", "os"}
	if !slices.Equal(got, want) {
		t.Fatalf("dropRepeatedIDs = %v, want %v", got, want)
	}
}
