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

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Test

class JavaBodiesTest {

  @Test
  fun stripsBodiesAndKeepsConstructorCalls() {
    val src =
        "package p;\n" +
            "class A extends B {\n" +
            "  A(int x) { super(x); foo(); }\n" +
            "  int m() { return 1; }\n" +
            "  static { init(); }\n" +
            "}\n"
    assertEquals(
        "package p;\n" +
            "class A extends B {\n" +
            "  A(int x) { super(x); if (true) throw null; }\n" +
            "  int m() { throw null; }\n" +
            "  static { if (true) throw null; }\n" +
            "}\n",
        strip(src),
    )
  }

  @Test
  fun keepsInitializersThatCanBeConstants() {
    val src =
        "class A {\n" +
            "  public static final int C = 1 + 2;\n" +
            "  static final String S = \"x\" + C;\n" +
            "  final char c = 'a';\n" +
            "  int a = 1, b = 2;\n" +
            "  interface I { int K = 3; }\n" +
            "}\n"
    assertEquals(src, strip(src))
  }

  @Test
  fun replacesOtherInitializersWithNull() {
    val src =
        "import java.util.Map;\n" +
            "import java.util.HashMap;\n" +
            "import q.Helper;\n" +
            "class A {\n" +
            "  static final Map<String, Integer> M = new HashMap<String, Integer>();\n" +
            "  public static final Runnable R = new Runnable() {\n" +
            "    public void run() { Helper.go(); }\n" +
            "  };\n" +
            "  private Object o = Helper.make(1, 2);\n" +
            "  final int[] arr = {1, 2};\n" +
            "  int notFinal = Helper.count();\n" +
            "  interface I { Object X = new Object(); }\n" +
            "}\n"
    assertEquals(
        "import java.util.Map;\n" +
            "\n" +
            "\n" +
            "class A {\n" +
            "  static final Map<String, Integer> M = null;\n" +
            "  public static final Runnable R = null;\n" +
            "  private Object o = null;\n" +
            "  final int[] arr = null;\n" +
            "  int notFinal;\n" +
            "  interface I { Object X = null; }\n" +
            "}\n",
        strip(src),
    )
  }

  @Test
  fun keepsEnumConstantBodies() {
    val src =
        "enum E {\n" + "  A { void f() {} },\n" + "  B;\n" + "  static final E D = A;\n" + "}\n"
    assertEquals(
        "enum E {\n" + "  A { void f() {} },\n" + "  B;\n" + "  static final E D = null;\n" + "}\n",
        strip(src),
    )
  }

  @Test
  fun keepsExplicitCallAfterQualifiedAnnotationWithArguments() {
    val src =
        "class B extends A {\n" +
            "  @kotlin.Deprecated(message = \"m\") public B(String s) { this(s, 0); }\n" +
            "  public B(String s, int i) { super(s); }\n" +
            "}\n"
    assertEquals(
        "class B extends A {\n" +
            "  @kotlin.Deprecated(message = \"m\") public B(String s) { this(s, 0); if (true) throw null; }\n" +
            "  public B(String s, int i) { super(s); if (true) throw null; }\n" +
            "}\n",
        strip(src),
    )
  }

  @Test
  fun skipsNestedParenthesesInAnnotationArguments() {
    val src =
        "class B extends A {\n" +
            "  @com.example.Ann(value = f(g(1)), other = 2) B() { this(1); }\n" +
            "  B(int i) { super(); }\n" +
            "}\n"
    assertEquals(
        "class B extends A {\n" +
            "  @com.example.Ann(value = f(g(1)), other = 2) B() { this(1); if (true) throw null; }\n" +
            "  B(int i) { super(); if (true) throw null; }\n" +
            "}\n",
        strip(src),
    )
  }

  @Test
  fun keepsExplicitCallAfterQualifiedAnnotationWithoutArguments() {
    val src =
        "class B extends A {\n" +
            "  @com.example.Marker B() { this(\"x\"); }\n" +
            "  B(String s) { super(); }\n" +
            "}\n"
    assertEquals(
        "class B extends A {\n" +
            "  @com.example.Marker B() { this(\"x\"); if (true) throw null; }\n" +
            "  B(String s) { super(); if (true) throw null; }\n" +
            "}\n",
        strip(src),
    )
  }

  @Test
  fun namesInterfaceParametersByPosition() {
    val src =
        "public interface V<R, D> {\n" +
            "  R visit(Foo<R, D> visitor, D data);\n" +
            "  default void all(java.util.Map<String, Integer> m, int... rest) { throw null; }\n" +
            "  static int f(String[] arr, @NotNull Object o) { throw null; }\n" +
            "  int K = 3;\n" +
            "  @interface A { int x() default 1; }\n" +
            "  class Impl { void m(int keep) { throw null; } }\n" +
            "}\n"
    assertEquals(
        "public interface V<R, D> {\n" +
            "  R visit(Foo<R, D> p0, D p1);\n" +
            "  default void all(java.util.Map<String, Integer> p0, int... p1) { throw null; }\n" +
            "  static int f(String[] p0, @NotNull Object p1) { throw null; }\n" +
            "  int K = 3;\n" +
            "  @interface A { int x() default 1; }\n" +
            "  class Impl { void m(int keep) { throw null; } }\n" +
            "}\n",
        positionalInterfaceParameters(src),
    )
  }
}
