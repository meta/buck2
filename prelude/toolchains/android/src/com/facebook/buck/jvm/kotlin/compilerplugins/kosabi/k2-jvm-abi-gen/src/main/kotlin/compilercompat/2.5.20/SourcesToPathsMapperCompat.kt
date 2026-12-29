/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:Suppress("PackageLocationMismatch")

package com.facebook

import org.jetbrains.kotlin.KtSourceElement
import org.jetbrains.kotlin.KtSourceFileLinesMapping
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.session.sourcesToPathsMapper
import org.jetbrains.kotlin.syntax.NonPsiSourcesToPathsMapper

/**
 * Records [path] as the file of the FIR file whose source is [source]. A PSI session's mapper reads
 * paths from the PSI and takes no registrations.
 */
fun FirSession.registerFileSourceCompat(
    source: KtSourceElement,
    path: String,
    linesMapping: KtSourceFileLinesMapping,
) {
  (sourcesToPathsMapper as? NonPsiSourcesToPathsMapper<*>)?.registerFileSource(
      source,
      path,
      linesMapping,
  )
}
