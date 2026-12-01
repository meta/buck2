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
import kotlin.metadata.KmFunction
import kotlin.metadata.KmProperty
import kotlin.metadata.isInline
import kotlin.metadata.jvm.KotlinClassMetadata
import kotlin.metadata.jvm.Metadata as makeMetadata
import kotlin.metadata.jvm.getterSignature
import kotlin.metadata.jvm.setterSignature
import kotlin.metadata.jvm.signature
import org.objectweb.asm.AnnotationVisitor
import org.objectweb.asm.ClassReader
import org.objectweb.asm.ClassVisitor
import org.objectweb.asm.Opcodes

/**
 * The local and anonymous classes of a module that are not part of its ABI: those declared in the
 * body of a function that is not inline (or in an initializer), and the classes nested in them. No
 * consumer can name them, and no consumer inlines the body that creates them. The classes of an
 * inline function's body are ABI: callers copy them, so the source-only ABI must carry them.
 */
internal object NonAbiLocalClasses {
  private class Info {
    var outerClass: String? = null
    var outerMethod: String? = null
    var outerMethodDesc: String? = null

    /** InnerClasses entries naming this class's nested classes: nested name to outer name. */
    val nested = HashMap<String, String>()

    val meta = HashMap<String, Any?>()
  }

  /** Internal names (a/b/C$d$1) of the non-ABI local classes among [classes] (name to bytes). */
  fun of(classes: Map<String, ByteArray>): Set<String> {
    val infos = HashMap<String, Info>()
    for ((key, value) in classes) infos[key] = read(value)
    val outers = HashMap<String, String>()
    for (i in infos.values) outers.putAll(i.nested)
    val inlineCache = HashMap<String, Set<String>?>()
    val verdict = HashMap<String, Boolean>()
    val out = HashSet<String>()
    for (name in infos.keys) {
      if (isNonAbiLocal(name, infos, outers, inlineCache, verdict, HashSet())) out.add(name)
    }
    return out
  }

  private fun isNonAbiLocal(
      name: String,
      infos: Map<String, Info>,
      outers: Map<String, String>,
      inlineCache: MutableMap<String, Set<String>?>,
      verdict: MutableMap<String, Boolean>,
      visiting: MutableSet<String>,
  ): Boolean {
    val known = verdict[name]
    if (known != null) return known
    if (!visiting.add(name)) return false
    val info = infos[name]
    val result: Boolean
    if (info == null) {
      result = false
    } else {
      val outerClass = info.outerClass
      if (outerClass != null) {
        // A local or anonymous class (EnclosingMethod): ABI only inside an inline body, which a
        // class of that body also is when its enclosing class is itself kept.
        val inline = inlineMethods(outerClass, infos, inlineCache)
        // Unreadable metadata (null): compare the class rather than guess.
        val outerMethod = info.outerMethod
        val outerDesc = info.outerMethodDesc
        val inInlineBody =
            inline == null || (outerMethod != null && inline.contains(outerMethod + outerDesc))
        val enclosingIsLocal = infos[outerClass]?.outerClass != null
        result =
            if (inInlineBody) {
              false
            } else if (enclosingIsLocal) {
              isNonAbiLocal(outerClass, infos, outers, inlineCache, verdict, visiting)
            } else {
              true
            }
      } else {
        // A member class nested in a non-ABI local class.
        val outer = outers[name]
        result =
            outer != null && isNonAbiLocal(outer, infos, outers, inlineCache, verdict, visiting)
      }
    }
    verdict[name] = result
    return result
  }

  /**
   * name+descriptor of the inline functions and inline accessors declared in [owner]; null when its
   * metadata cannot be read.
   */
  private fun inlineMethods(
      owner: String,
      infos: Map<String, Info>,
      cache: MutableMap<String, Set<String>?>,
  ): Set<String>? {
    if (cache.containsKey(owner)) return cache[owner]
    val result = computeInlineMethods(owner, infos)
    if (result != null) cache[owner] = result
    return result
  }

  private fun computeInlineMethods(owner: String, infos: Map<String, Info>): Set<String>? {
    val out = HashSet<String>()
    val info = infos[owner]
    if (info == null || info.meta.isEmpty()) return out
    try {
      val md = KotlinClassMetadata.Companion.readLenient(metadata(info.meta))
      val functions: List<KmFunction>
      val properties: List<KmProperty>
      if (md is KotlinClassMetadata.Class) {
        val k = md.kmClass
        functions = k.functions
        properties = k.properties
      } else if (md is KotlinClassMetadata.FileFacade) {
        val p = md.kmPackage
        functions = p.functions
        properties = p.properties
      } else if (md is KotlinClassMetadata.MultiFileClassPart) {
        val p = md.kmPackage
        functions = p.functions
        properties = p.properties
      } else {
        return out
      }
      val member = md is KotlinClassMetadata.Class
      for (f in functions) {
        val s = f.signature
        if (f.isInline && s != null) {
          out.add(s.name + s.descriptor)
          // Classes of a defaulted lambda live in the `$default` bridge.
          out.add(
              s.name + "\$default" + defaultDescriptor(s.descriptor, if (member) owner else null),
          )
        }
      }
      for (p in properties) {
        val getter = p.getter
        if (getter != null && getter.isInline) {
          val g = p.getterSignature
          if (g != null) out.add(g.name + g.descriptor)
        }
        val setter = p.setter
        if (setter != null && setter.isInline) {
          val s = p.setterSignature
          if (s != null) out.add(s.name + s.descriptor)
        }
      }
    } catch (e: RuntimeException) {
      return null
    } catch (e: LinkageError) {
      return null
    }
    return out
  }

  /** The static `$default` bridge: the dispatch receiver first, then an int mask and a marker. */
  private fun defaultDescriptor(desc: String, owner: String?): String {
    val close = desc.indexOf(')')
    val params = desc.substring(1, close)
    return "(" +
        (if (owner == null) "" else "L$owner;") +
        params +
        "ILjava/lang/Object;" +
        desc.substring(close)
  }

  @Suppress("UNCHECKED_CAST")
  private fun metadata(m: Map<String, Any?>): Metadata {
    val d1 = m.getOrDefault("d1", emptyList<String>()) as List<String>
    val d2 = m.getOrDefault("d2", emptyList<String>()) as List<String>
    return makeMetadata(
        m.getOrDefault("k", 1) as Int?,
        m["mv"] as IntArray?,
        d1.toTypedArray(),
        d2.toTypedArray(),
        m.getOrDefault("xs", "") as String?,
        m.getOrDefault("pn", "") as String?,
        m.getOrDefault("xi", 0) as Int?,
    )
  }

  private fun read(bytes: ByteArray): Info {
    val info = Info()
    ClassReader(bytes)
        .accept(
            object : ClassVisitor(Opcodes.ASM9) {
              private var self: String? = null

              override fun visit(
                  version: Int,
                  access: Int,
                  name: String?,
                  sig: String?,
                  superName: String?,
                  ifs: Array<String>?,
              ) {
                self = name
              }

              override fun visitOuterClass(owner: String?, name: String?, descriptor: String?) {
                info.outerClass = owner
                info.outerMethod = name
                info.outerMethodDesc = descriptor
              }

              override fun visitInnerClass(
                  name: String?,
                  outerName: String?,
                  innerName: String?,
                  access: Int,
              ) {
                if (outerName != null && outerName == self) info.nested[name!!] = outerName
              }

              override fun visitAnnotation(
                  descriptor: String?,
                  visible: Boolean,
              ): AnnotationVisitor? {
                if (descriptor != "Lkotlin/Metadata;") return null
                return object : AnnotationVisitor(Opcodes.ASM9) {
                  override fun visit(name: String?, value: Any?) {
                    info.meta[name!!] = value
                  }

                  override fun visitArray(name: String?): AnnotationVisitor {
                    val values = ArrayList<String>()
                    info.meta[name!!] = values
                    return object : AnnotationVisitor(Opcodes.ASM9) {
                      override fun visit(n: String?, v: Any?) {
                        values.add(v as String)
                      }
                    }
                  }
                }
              }
            },
            ClassReader.SKIP_CODE or ClassReader.SKIP_FRAMES or ClassReader.SKIP_DEBUG,
        )
    return info
  }
}
