/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.javaprocessors;

import com.google.auto.value.AutoValue;

@AutoValue
public abstract class Point {
  public abstract int x();

  public abstract int y();

  public static Point create(int x, int y) {
    return new AutoValue_Point(x, y);
  }
}
