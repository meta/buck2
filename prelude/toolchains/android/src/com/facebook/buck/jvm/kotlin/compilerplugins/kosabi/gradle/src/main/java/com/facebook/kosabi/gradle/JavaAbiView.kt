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

import org.objectweb.asm.ClassReader
import org.objectweb.asm.ClassVisitor
import org.objectweb.asm.ClassWriter
import org.objectweb.asm.FieldVisitor
import org.objectweb.asm.MethodVisitor
import org.objectweb.asm.Opcodes

/**
 * A Java class as its consumers compile against it: no code, no private or synthetic members except
 * bridge methods (a subclass's compiler writes its own when they are missing), no static
 * initializer, no entries for local or anonymous classes, no source attributes. Parameter names
 * (MethodParameters) stay: Kotlin consumers read them. CompareABI views the Java classes of both
 * sides this way, so a header-class Java ABI compares with the full javac classes on what consumers
 * can see.
 */
internal object JavaAbiView {
  fun of(bytes: ByteArray): ByteArray {
    val r = ClassReader(bytes)
    val w = ClassWriter(0)
    r.accept(
        object : ClassVisitor(Opcodes.ASM9, w) {
          override fun visitSource(source: String?, debug: String?) {}

          override fun visitOuterClass(owner: String?, name: String?, descriptor: String?) {}

          override fun visitInnerClass(
              name: String?,
              outerName: String?,
              innerName: String?,
              access: Int,
          ) {
            if (outerName != null && innerName != null && (access and Opcodes.ACC_SYNTHETIC) == 0) {
              super.visitInnerClass(name, outerName, innerName, access)
            }
          }

          override fun visitNestHost(nestHost: String?) {}

          override fun visitNestMember(nestMember: String?) {}

          override fun visitField(
              access: Int,
              name: String?,
              descriptor: String?,
              signature: String?,
              value: Any?,
          ): FieldVisitor? {
            if ((access and (Opcodes.ACC_PRIVATE or Opcodes.ACC_SYNTHETIC)) != 0) return null
            return super.visitField(access, name, descriptor, signature, value)
          }

          override fun visitMethod(
              access: Int,
              name: String?,
              descriptor: String?,
              signature: String?,
              exceptions: Array<out String>?,
          ): MethodVisitor? {
            val bridge = (access and Opcodes.ACC_BRIDGE) != 0
            if (
                !bridge && (access and (Opcodes.ACC_PRIVATE or Opcodes.ACC_SYNTHETIC)) != 0 ||
                    name == "<clinit>"
            ) {
              return null
            }
            return super.visitMethod(access, name, descriptor, signature, exceptions)
          }
        },
        // Not SKIP_DEBUG: it also drops MethodParameters, which Kotlin reads for parameter names.
        ClassReader.SKIP_CODE or ClassReader.SKIP_FRAMES,
    )
    return w.toByteArray()
  }
}
