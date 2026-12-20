/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin;

import com.facebook.infer.annotation.Nullsafe;
import org.jspecify.annotations.Nullable;

/**
 * JNI entry for in-worker rokoko stubgen (prototype). The worker loads the cdylib once per process,
 * so the jar-index cache persists across actions. Returns null on success, else the failure
 * message.
 *
 * <p>The cdylib ({@code rokoko-stubgen-jni}) exports {@code generate} only under its long JNI name,
 * which encodes the parameter types but not the return type, so a declaration whose parameter types
 * do not match the Rust export fails with {@link UnsatisfiedLinkError} instead of binding.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public final class RokokoStubgenNative {
  private RokokoStubgenNative() {}

  /**
   * @param skipJavaImports when true, {@code .java} sources contribute their declarations only:
   *     their imports and qualified names create no stubs
   */
  public static native @Nullable String generate(
      String[] sources,
      String[] classpath,
      String classesOut,
      String stubsOut,
      String logPath,
      boolean skipJavaImports);
}
