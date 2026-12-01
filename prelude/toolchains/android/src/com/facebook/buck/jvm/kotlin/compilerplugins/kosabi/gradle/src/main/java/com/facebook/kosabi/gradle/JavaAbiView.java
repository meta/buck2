/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle;

import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.FieldVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

/**
 * A Java class as its consumers compile against it: no code, no private or synthetic members except
 * bridge methods (a subclass's compiler writes its own when they are missing), no static
 * initializer, no entries for local or anonymous classes, no source attributes. Parameter names
 * (MethodParameters) stay: Kotlin consumers read them. CompareABI views the Java classes of both
 * sides this way, so a header-class Java ABI compares with the full javac classes on what consumers
 * can see.
 */
final class JavaAbiView {
  private JavaAbiView() {}

  static byte[] of(byte[] bytes) {
    ClassReader r = new ClassReader(bytes);
    ClassWriter w = new ClassWriter(0);
    r.accept(
        new ClassVisitor(Opcodes.ASM9, w) {
          @Override
          public void visitSource(String source, String debug) {}

          @Override
          public void visitOuterClass(String owner, String name, String descriptor) {}

          @Override
          public void visitInnerClass(String name, String outerName, String innerName, int access) {
            if (outerName != null && innerName != null && (access & Opcodes.ACC_SYNTHETIC) == 0) {
              super.visitInnerClass(name, outerName, innerName, access);
            }
          }

          @Override
          public void visitNestHost(String nestHost) {}

          @Override
          public void visitNestMember(String nestMember) {}

          @Override
          public FieldVisitor visitField(
              int access, String name, String descriptor, String signature, Object value) {
            if ((access & (Opcodes.ACC_PRIVATE | Opcodes.ACC_SYNTHETIC)) != 0) return null;
            return super.visitField(access, name, descriptor, signature, value);
          }

          @Override
          public MethodVisitor visitMethod(
              int access, String name, String descriptor, String signature, String[] exceptions) {
            boolean bridge = (access & Opcodes.ACC_BRIDGE) != 0;
            if (!bridge && (access & (Opcodes.ACC_PRIVATE | Opcodes.ACC_SYNTHETIC)) != 0
                || name.equals("<clinit>")) {
              return null;
            }
            return super.visitMethod(access, name, descriptor, signature, exceptions);
          }
        },
        // Not SKIP_DEBUG: it also drops MethodParameters, which Kotlin reads for parameter names.
        ClassReader.SKIP_CODE | ClassReader.SKIP_FRAMES);
    return w.toByteArray();
  }
}
