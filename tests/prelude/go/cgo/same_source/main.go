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
	a "buck2/tests/prelude/go/cgo/same_source/a"
	b "buck2/tests/prelude/go/cgo/same_source/b"
	"fmt"
)

func main() {
	fmt.Printf("a = %d, b = %d\n", a.One(), b.One())
}
