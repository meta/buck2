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

import kotlin.Metadata
import kotlin.metadata.KmClass
import kotlin.metadata.KmFunction
import kotlin.metadata.KmPackage
import kotlin.metadata.KmProperty
import kotlin.metadata.KmTypeAlias
import kotlin.metadata.jvm.JvmMetadataVersion
import kotlin.metadata.jvm.KotlinClassMetadata
import kotlin.metadata.jvm.Metadata as makeMetadata
import kotlin.metadata.jvm.getterSignature
import kotlin.metadata.jvm.signature

/**
 * The Kotlin declarations of one class file's metadata, each with a fingerprint: the metadata of
 * that declaration alone, written with a fresh string table. Two versions of a declaration have the
 * same fingerprint exactly when everything the metadata says about it is the same (flags such as
 * `operator` or `internal`, types, contracts, typealias expansions, version requirements), however
 * the rest of the file changed.
 *
 * Keys are `header` (the class or package without its members, so class flags, supertypes, type
 * parameters, nested classes, enum entries), `fun <name> <jvm signature>`, `prop <name> <getter>`,
 * `ctor <jvm signature>` and `alias <name>`; the declaration name is the second word.
 */
internal object KotlinDecls {
  /** The metadata annotation's elements, as the class file holds them. */
  data class Raw(
      val k: Int?,
      val mv: IntArray,
      val d1: Array<String>,
      val d2: Array<String>,
      val xs: String?,
      val pn: String?,
      val xi: Int?,
  )

  /** Key to fingerprint; null when the metadata cannot be read or written. */
  fun of(raw: Raw): Map<String, String>? {
    try {
      val md = makeMetadata(raw.k, raw.mv, raw.d1, raw.d2, raw.xs, raw.pn, raw.xi)
      val m = KotlinClassMetadata.Companion.readStrict(md)
      val out = HashMap<String, String>()
      if (m is KotlinClassMetadata.Class) {
        val cls = m.kmClass
        members(cls.functions, cls.properties, cls.typeAliases, out)
        for (ctor in ArrayList(cls.constructors)) {
          val one = KmClass()
          one.name = "x/X"
          one.constructors.add(ctor)
          out["ctor " + ctor.signature] =
              fingerprint(KotlinClassMetadata.Class(one, version(), 0).write())
        }
        cls.functions.clear()
        cls.properties.clear()
        cls.typeAliases.clear()
        cls.constructors.clear()
        out["header"] = fingerprint(KotlinClassMetadata.Class(cls, m.version, m.flags).write())
      } else if (m is KotlinClassMetadata.FileFacade) {
        pkg(m.kmPackage, out)
        out["header"] =
            fingerprint(
                KotlinClassMetadata.FileFacade(m.kmPackage, m.version, m.flags).write(),
            )
      } else if (m is KotlinClassMetadata.MultiFileClassPart) {
        pkg(m.kmPackage, out)
        out["header"] =
            fingerprint(
                KotlinClassMetadata.MultiFileClassPart(
                        m.kmPackage,
                        m.facadeClassName,
                        m.version,
                        m.flags,
                    )
                    .write(),
            )
      } else {
        // Facades of multi-file classes, lambdas and other synthetic classes declare nothing.
        out["header"] = raw.d1.joinToString("\u0000") + "\u0001" + raw.d2.joinToString("\u0000")
      }
      return out
    } catch (e: RuntimeException) {
      return null
    } catch (e: LinkageError) {
      return null
    }
  }

  private fun pkg(p: KmPackage, out: MutableMap<String, String>) {
    members(p.functions, p.properties, p.typeAliases, out)
    p.functions.clear()
    p.properties.clear()
    p.typeAliases.clear()
  }

  private fun members(
      functions: List<KmFunction>,
      properties: List<KmProperty>,
      aliases: List<KmTypeAlias>,
      out: MutableMap<String, String>,
  ) {
    for (f in functions) {
      val one = KmPackage()
      one.functions.add(f)
      out["fun " + f.name + " " + f.signature] = write(one)
    }
    for (p in properties) {
      val one = KmPackage()
      one.properties.add(p)
      out["prop " + p.name + " " + p.getterSignature] = write(one)
    }
    for (a in aliases) {
      val one = KmPackage()
      one.typeAliases.add(a)
      out["alias " + a.name] = write(one)
    }
  }

  private fun write(p: KmPackage): String {
    return fingerprint(KotlinClassMetadata.FileFacade(p, version(), 0).write())
  }

  private fun version(): JvmMetadataVersion {
    return JvmMetadataVersion.LATEST_STABLE_SUPPORTED
  }

  private fun fingerprint(md: Metadata): String {
    return md.data1.joinToString("\u0000") + "\u0001" + md.data2.joinToString("\u0000")
  }
}
