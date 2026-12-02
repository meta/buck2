/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.kotlin.cd.analytics

import java.io.Closeable

/**
 * An utility class designed for logging operations in KotlinCD.
 *
 * @see KotlinCDLoggingContext for details on parameter handling.
 */
abstract class KotlinCDAnalytics {

  /**
   * Records that the action this instance logs for starts on the calling thread. Close the result
   * when the action ends, whether or not it succeeds.
   */
  open fun startAction(): Closeable = Closeable {}

  /**
   * Writes the accumulated data in the provided [KotlinCDLoggingContext] to the underlying logging
   * system. This method must be implemented by concrete subclasses to handle the actual logging
   * process.
   */
  abstract fun log(context: KotlinCDLoggingContext)
}
