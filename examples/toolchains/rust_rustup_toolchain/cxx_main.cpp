/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#include <cstddef>
#include <cstdio>

extern "C" size_t greeting_len(const char* name);

int main() {
  std::printf("C++ got %zu bytes\n", greeting_len("C++"));
  return 0;
}
