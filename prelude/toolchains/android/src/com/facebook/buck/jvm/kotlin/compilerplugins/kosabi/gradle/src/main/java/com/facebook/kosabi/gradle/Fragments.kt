/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle

import java.io.File
import org.gradle.api.GradleException

/**
 * The `-Xfragment-sources` of a multiplatform compilation's Kosabi passes. Each pass reads the
 * module's sources under other paths than its compile does (star-import rewrites, generated aliases
 * and stubs), so the fragment of each path is looked up through the source it stands for. Sources
 * that no fragment names go to the default fragment, as the Kotlin Gradle plugin does.
 */
internal class Fragments
private constructor(
    private val fragmentOf: Map<String, String>,
    private val defaultFragment: String?,
) {
  /** The `-Xfragment-sources` argument for [files]; nothing for a Kotlin JVM module. */
  fun args(files: List<String>): List<String> {
    if (defaultFragment == null) return emptyList()
    val entries = files.map { f -> (fragmentOf[f] ?: defaultFragment) + ":" + f }
    return listOf("-Xfragment-sources=" + entries.joinToString(","))
  }

  companion object {
    /**
     * [originals] are the module's sources in task order, [sources] the paths the passes read for
     * them, one for one.
     */
    fun of(
        p: KosabiWorkAction.Params,
        originals: Collection<File>,
        sources: List<String>,
    ): Fragments {
      val entries = p.fragmentSources.getOrElse(emptyList())
      if (entries.isEmpty()) return Fragments(emptyMap(), null)
      if (!p.completeClasspath.get()) {
        throw GradleException(
            "kosabi: a multiplatform ABI cannot stub its siblings: stubs and typealias summaries " +
                "would join the platform fragment, out of sight of common code. Give the stubbed " +
                "siblings mode abidep, or this module mode chained or class.",
        )
      }
      val byOriginal = HashMap<String, String>()
      for (e in entries) {
        val mark = e.indexOf(':')
        byOriginal[e.substring(mark + 1)] = e.substring(0, mark)
      }
      if (originals.size != sources.size) {
        throw GradleException(
            "kosabi: ${sources.size} source paths for ${originals.size} multiplatform sources",
        )
      }
      // The ABI must read every source of the compile: one it lacks would leave its declarations
      // out of the ABI, or (as a default-fragment source) put them in the wrong fragment.
      val own = originals.mapTo(HashSet()) { it.absolutePath }
      val missing = byOriginal.keys.filter { it !in own }.sorted()
      if (missing.isNotEmpty()) {
        throw GradleException(
            "kosabi: the compile's fragments hold ${missing.size} Kotlin sources this ABI does not " +
                "read: " +
                missing.take(5).joinToString() +
                if (missing.size > 5) ", ..." else "",
        )
      }
      val fragmentOf = HashMap<String, String>()
      originals.zip(sources) { o, s ->
        val fragment = byOriginal[o.absolutePath]
        if (fragment != null) fragmentOf[s] = fragment
      }
      return Fragments(fragmentOf, p.defaultFragment.get())
    }
  }
}
