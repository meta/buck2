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
	"go/parser"
	"go/token"
	"slices"
	"testing"
)

func TestListExamplesInSourceOrder(t *testing.T) {
	const src = `package p
import "fmt"
func Example_zulu() {
	fmt.Println("z")
	// Output: z
}
func Example_unlisted() {}
func Example_alpha() {
	// Output:
}
func Example_middle() {
	// Output:
}
`
	const mode = parser.ParseComments | parser.SkipObjectResolution
	f, err := parser.ParseFile(token.NewFileSet(), "order_test.go", src, mode)
	if err != nil {
		t.Fatal(err)
	}
	want := []string{"Example_zulu", "Example_alpha", "Example_middle"}
	if got := collectNames(f); !slices.Equal(got, want) {
		t.Fatalf("collectNames() = %v, want %v", got, want)
	}
}
