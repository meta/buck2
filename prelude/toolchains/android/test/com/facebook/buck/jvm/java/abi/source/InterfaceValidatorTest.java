/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.abi.source;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import com.facebook.buck.jvm.java.testutil.compiler.CompilerTreeApiTest;
import com.google.common.base.Joiner;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableMap;
import com.google.common.collect.ImmutableSet;
import com.sun.source.tree.CompilationUnitTree;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.io.Writer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import java.util.stream.Collectors;
import javax.annotation.processing.AbstractProcessor;
import javax.annotation.processing.RoundEnvironment;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.TypeElement;
import javax.lang.model.type.TypeMirror;
import javax.tools.Diagnostic;
import javax.tools.ToolProvider;
import org.junit.Before;
import org.junit.Test;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

public class InterfaceValidatorTest extends CompilerTreeApiTest {
  final ImmutableMap<String, String> CLASSPATH_WITH_COMPLEX_MEMBER_TYPES =
      ImmutableMap.of(
          "com/facebook/bar/Bar.java",
          Joiner.on('\n')
              .join(
                  "package com.facebook.bar;",
                  "import com.facebook.baz.Baz;",
                  "public class Bar extends Baz {",
                  "  public static class StaticMember extends SuperStaticMember{",
                  "    public static class StaticMemberer extends SuperStaticMemberer {",
                  "    }",
                  "  }",
                  "  public class Inner extends Baz.Inner { }",
                  "}"),
          "com/facebook/baz/Baz.java",
          Joiner.on('\n')
              .join(
                  "package com.facebook.baz;",
                  "public class Baz {",
                  "  public static class SuperStaticMember {",
                  "    public static class SuperStaticMemberer {",
                  "      public static class StaticMemberest {",
                  "      }",
                  "    }",
                  "  }",
                  "  public class Inner {",
                  "    public class Innerer { }",
                  "  }",
                  "}"));

  private static final String PROPS_SETTER_WITH_BRIDGE =
      Joiner.on('\n')
          .join(
              "package com.facebook.foo;",
              "public class Foo$$PropsSetter extends com.facebook.bar.Bar<String> {",
              "  @Override public String get() { return null; }",
              "}");

  private ValidatingTaskListenerFactory taskListenerFactory;

  @Before
  public void setUp() {
    taskListenerFactory =
        new ValidatingTaskListenerFactory("//:rule", testCompiler.getTypesFromNonAbiProcessors());
  }

  @Test
  public void testSimpleClassPasses() throws IOException {
    compileWithValidation("public class Foo { }");

    assertNoErrors();
  }

  @Test
  public void testImplicitAnnotationSuperclassSucceeds() throws IOException {
    taskListenerFactory.setRuleIsRequiredForSourceAbi(true);
    compileWithValidation("@interface Foo { };");

    assertNoErrors();
  }

  @Test
  public void testAnnotationInRuleWithoutMarkHasNoDiagnostic() throws IOException {
    compileWithValidation(ImmutableMap.of("Foo.java", "@interface Foo { @interface Inner { } };"));

    assertNoErrors();
  }

  @Test
  public void testMissingGrandSuperFailsButMissingSuperDoesNot() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "import com.facebook.baz.Baz;",
                    "import com.facebook.iface2.Interface2;",
                    "public class Bar extends Baz implements Interface2 { }"),
            "com/facebook/baz/Baz.java",
            Joiner.on('\n').join("package com.facebook.baz;", "public class Baz { }"),
            "com/facebook/iface/Interface.java",
            Joiner.on('\n').join("package com.facebook.iface;", "public interface Interface { }"),
            "com/facebook/iface2/Interface2.java",
            Joiner.on('\n')
                .join("package com.facebook.iface2;", "public interface Interface2 { }")));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "com/facebook/foo/Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.Bar;",
                    "import com.facebook.iface.Interface;",
                    "public class Foo extends Bar implements Interface { }")));

    assertErrors(
        "Foo.java:4: error: Source-only ABI generation requires that this type be unavailable, or"
            + " that all of its superclasses/interfaces be available.\n"
            + "public class Foo extends Bar implements Interface { }\n"
            + "                         ^\n"
            + "  To fix, add the following rules to source_only_abi_deps in //:rule:"
            + " //com/facebook/baz:baz, //com/facebook/iface2:iface2");
  }

  @Test
  public void testMissingSuperSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "import com.facebook.baz.Baz;",
                    "public class Bar extends Baz { }"),
            "com/facebook/baz/Baz.java",
            Joiner.on('\n').join("package com.facebook.baz;", "public class Baz { }"),
            "com/facebook/iface/Interface.java",
            Joiner.on('\n').join("package com.facebook.iface;", "public interface Interface { }")));
    compileWithValidation(
        ImmutableMap.of(
            "com/facebook/foo/Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.Bar;",
                    "import com.facebook.iface.Interface;",
                    "public class Foo extends Bar implements Interface { }")));

    assertNoErrors();
  }

  @Test
  public void testFullyQualifiedNameFromBootClasspathSucceeds() throws IOException {
    compileWithValidation("abstract class Foo implements java.util.List { }");

    assertNoErrors();
  }

  @Test
  public void testFullyQualifiedNameFromClasspathSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n').join("package com.facebook.bar;", "public class Bar { }")));
    compileWithValidation("class Foo extends com.facebook.bar.Bar { }");

    assertNoErrors();
  }

  @Test
  public void testSelfSucceeds() throws IOException {
    compileWithValidation(Joiner.on('\n').join("class Foo {", "  Foo f;", "}"));

    assertNoErrors();
  }

  @Test
  public void testSiblingTypeSucceeds() throws IOException {
    compileWithValidation(
        Joiner.on('\n')
            .join("class Foo {", "  class Bar {", "    Baz b;", "  }", "  class Baz { }", "}"));

    assertNoErrors();
  }

  @Test
  public void testSiblingOfParentTypeSucceeds() throws IOException {
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "class Foo {",
                "  class Bar {",
                "    class Baz {",
                "      Waz w;",
                "    }",
                "  }",
                "  class Waz { }",
                "}"));

    assertNoErrors();
  }

  @Test
  public void testPackageReferenceFromInnerTypeSucceeds() throws IOException {
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "class Foo {",
                    "  class Inner {",
                    "    Bar b;",
                    "  }",
                    "}"),
            "Bar.java",
            Joiner.on('\n').join("package com.facebook.foo;", "class Bar { }")));

    assertNoErrors();
  }

  @Test
  public void testImportedPackageAnnotationSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/anno/Anno.java",
            Joiner.on('\n').join("package com.facebook.anno;", "public @interface Anno { }")));

    compileWithValidation(
        ImmutableMap.of(
            "com/facebook/foo/package-info.java",
            Joiner.on('\n')
                .join("@Anno", "package com.facebook.foo;", "import com.facebook.anno.Anno;")));

    assertNoErrors();
  }

  @Test
  public void testBadCaseImportFromClasspathSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/someclass.java",
            Joiner.on('\n').join("package com.facebook.bar;", "public class someclass { }")));

    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        Joiner.on('\n').join("import com.facebook.bar.someclass;", "public class Foo { }"));

    assertNoErrors();
  }

  @Test
  public void testBadCaseImportFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/someclass.java",
            Joiner.on('\n').join("package com.facebook.bar;", "public class someclass { }")));

    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n').join("import com.facebook.bar.someclass;", "public class Foo { }"));

    assertErrors(
        Joiner.on('\n')
            .join(
                "Foo.java:1: error: Source-only ABI generation requires top-level class names to"
                    + " start with a capital letter.",
                "import com.facebook.bar.someclass;",
                "                       ^",
                "  To fix: ",
                "  Rename \"someclass\" to \"Someclass\"."));
  }

  @Test
  public void testStarImportedTypeFromClasspathFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n').join("package com.facebook.bar;", "public class Bar { }")));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join("import com.facebook.bar.*;", "public abstract class Foo extends Bar { }"));

    assertErrors(
        Joiner.on('\n')
            .join(
                "Foo.java:2: error: Source-only ABI generation requires that this type be"
                    + " explicitly imported (star imports are not accepted).",
                "public abstract class Foo extends Bar { }",
                "                                  ^",
                "  To fix: ",
                "  Add an import for \"com.facebook.bar.Bar\""));
  }

  @Test
  public void testStarImportedTypeCompiledTogetherSucceeds() throws IOException {
    compileWithValidation(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n').join("package com.facebook.bar;", "public class Bar { }"),
            "Foo.java",
            Joiner.on('\n')
                .join("import com.facebook.bar.*;", "public abstract class Foo extends Bar { }")));

    assertNoErrors();
  }

  @Test
  public void testStarImportedTypeFromBootClasspathSucceeds() throws IOException {
    this.compileWithValidation(
        Joiner.on('\n')
            .join("import java.util.*;", "public abstract class Foo implements List<String> { }"));

    assertNoErrors();
  }

  @Test
  public void testStaticImportedMemberWithMissingSuperclassFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/base/Base.java",
            Joiner.on('\n').join("package com.facebook.base;", "public class Base {", "}")));

    testCompiler.setAllowCompilationErrors(true);
    this.compileWithValidation(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "public class Bar extends com.facebook.base.Base {",
                    "  public static void foo() { }",
                    "}"),
            "com/facebook/foo/Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import static com.facebook.bar.Bar.foo;",
                    "public class Foo {",
                    "}")));

    assertError(
        "Foo.java:2: error: Source-only ABI generation requires that this type be unavailable, or"
            + " that all of its superclasses/interfaces be available.\n"
            + "import static com.facebook.bar.Bar.foo;\n"
            + "                              ^\n"
            + "  To fix, add the following rules to source_only_abi_deps in //:rule:"
            + " //com/facebook/base:base");
  }

  @Test
  public void testCanonicallyStaticImportedTypeFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "import com.facebook.baz.Baz;",
                    "public class Bar extends Baz { }"),
            "com/facebook/baz/Baz.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.baz;",
                    "public class Baz { public static class Inner { } }")));

    testCompiler.setAllowCompilationErrors(true);
    this.compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import static com.facebook.baz.Baz.Inner;",
                "public class Foo {",
                "  Inner i;",
                "}"));

    assertErrors(
        "Foo.java:4: error: Source-only ABI generation requires that this type be unavailable, or"
            + " that all of its superclasses/interfaces be available.\n"
            + "  Inner i;\n"
            + "  ^\n"
            + "  To fix, add the following rules to source_only_abi_deps in //:rule:"
            + " //com/facebook/baz:baz");
  }

  @Test
  public void testNonCanonicallyStaticImportedTypeFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "import com.facebook.baz.Baz;",
                    "public class Bar extends Baz { }"),
            "com/facebook/baz/Baz.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.baz;",
                    "public class Baz { public static class Inner { } }")));
    testCompiler.setAllowCompilationErrors(true);
    this.compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import static com.facebook.bar.Bar.Inner;",
                "public class Foo {",
                "  Inner i;",
                "}"));

    assertErrors(
        "Foo.java:4: error: Source-only ABI generation requires that this type be unavailable, or"
            + " that all of its superclasses/interfaces be available.\n"
            + "  Inner i;\n"
            + "  ^\n"
            + "  To fix, add the following rules to source_only_abi_deps in //:rule:"
            + " //com/facebook/baz:baz");
  }

  @Test
  public void testOwnMemberTypeSucceeds() throws IOException {
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo {",
                "  Inner i;",
                "  class Inner { }",
                "}"));

    assertNoErrors();
  }

  @Test
  public void testSuperclassMemberTypeFromClasspathFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "import com.facebook.foo.Baz;",
                    "public class Bar implements Baz { }"),
            "com/facebook/foo/Baz.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;", "public interface Baz { interface Inner { } }")));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.Bar;",
                    "class Foo extends Bar {",
                    "  Inner i;",
                    "}")));

    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Source-only ABI generation requires that this member type"
                    + " reference be more explicit.",
                "  Inner i;",
                "  ^",
                "  To fix: ",
                "  Add an import for \"com.facebook.foo.Baz\"",
                "  Use \"Baz.Inner\" here instead of \"Inner\"."));
  }

  @Test
  public void testBootClasspathMemberThroughMissingInterfaceFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "public interface Bar extends java.util.Map<String, String> { }")));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.Bar;",
                    "abstract class Foo implements Bar {",
                    "  Entry<String, String> entry;",
                    "}")));

    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Source-only ABI generation requires that this member type"
                    + " reference be more explicit.",
                "  Entry<String, String> entry;",
                "  ^",
                "  To fix: ",
                "  Add an import for \"java.util.Map\"",
                "  Use \"Map.Entry\" here instead of \"Entry\"."));
  }

  @Test
  public void testStaticImportThroughMissingSuperclassReportsProvider() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import static com.facebook.bar.Bar.*;",
                "class Foo extends com.facebook.bar.Bar {",
                "  State state;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Inherited member type java.lang.Thread.State requires missing"
                    + " supertypes during source-only ABI generation.",
                "  State state;",
                "  ^",
                "  Refer to it without those supertypes: write Thread.State or"
                    + " java.lang.Thread.State, or add import java.lang.Thread.State; and write"
                    + " State.",
                "  To write Thread.State automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types"
                    + " java.lang.Thread.State",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testStaticImportCannotSupplyHiddenMember() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread { }",
            "com/facebook/shadow/Shadow.java",
            "package com.facebook.shadow; public class Shadow extends java.lang.Thread { public"
                + " static class State {} }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import static com.facebook.shadow.Shadow.*;",
                "class Foo extends com.facebook.bar.Bar {",
                "  State state;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Inherited member type java.lang.Thread.State requires missing"
                    + " supertypes during source-only ABI generation.",
                "  State state;",
                "  ^",
                "  Refer to it without those supertypes: write Thread.State or"
                    + " java.lang.Thread.State, or add import java.lang.Thread.State; and write"
                    + " State.",
                "  To write Thread.State automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types"
                    + " java.lang.Thread.State",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testStaticImportCannotSupplyInaccessibleMember() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/base/Base.java",
            "package com.facebook.base; public class Base { protected static class Inner {} }",
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends com.facebook.base.Base {}",
            "com/facebook/visible/Visible.java",
            "package com.facebook.visible; public class Visible extends com.facebook.base.Base"
                + " {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/base:base");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/visible:visible");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import static com.facebook.visible.Visible.*;",
                "class Foo extends com.facebook.bar.Bar {",
                "  Inner inner;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Inherited member type com.facebook.base.Base.Inner requires"
                    + " missing supertypes during source-only ABI generation.",
                "  Inner inner;",
                "  ^",
                "  Refer to it without those supertypes: write Base.Inner (with import"
                    + " com.facebook.base.Base;) or com.facebook.base.Base.Inner.",
                "  To write Base.Inner automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types"
                    + " com.facebook.base.Base.Inner",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testLexicalOuterCannotSupplyHiddenMember() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Outer.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "class Outer extends Thread {",
                    "  static class State {}",
                    "  class Child extends com.facebook.bar.Bar {",
                    "    State state;",
                    "  }",
                    "}")));
    assertSameType(
        elements.getTypeElement("java.lang.Thread.State").asType(),
        findField("state", elements.getTypeElement("com.facebook.foo.Outer.Child")).asType());
    assertError(
        Joiner.on('\n')
            .join(
                "Outer.java:5: error: Inherited member type java.lang.Thread.State requires missing"
                    + " supertypes during source-only ABI generation.",
                "    State state;",
                "    ^",
                "  Refer to it without those supertypes: write Thread.State or"
                    + " java.lang.Thread.State.",
                "  To write Thread.State automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types"
                    + " java.lang.Thread.State",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testLexicalOuterCanSupplySameInheritedMember() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}"));
    compileWithValidation(
        ImmutableMap.of(
            "Outer.java",
            "package com.facebook.foo; class Outer extends Thread { class Child extends"
                + " com.facebook.bar.Bar { State state; } }"));
    assertSameType(
        elements.getTypeElement("java.lang.Thread.State").asType(),
        findField("state", elements.getTypeElement("com.facebook.foo.Outer.Child")).asType());
    assertNoErrors();
  }

  @Test
  public void testLexicalOuterCanSupplyPrivateMember() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    compileWithValidation(
        "class Foo { private static class Value {} class Child { public Value value; } }");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberQualifiedRootRequiresProvider() throws IOException {
    withQualifiedMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileQualifiedMember("Outer.Inner");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberQualifiedRootWithProviderSucceeds() throws IOException {
    withQualifiedMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileQualifiedMember("Outer.Inner");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberQualifiedCanonicalOwnerSucceeds() throws IOException {
    withQualifiedMemberHierarchy();
    compileQualifiedMember("com.facebook.base.Base.Outer.Inner");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberQualifiedImportedRootSucceeds() throws IOException {
    withQualifiedMemberHierarchy();
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.base.Base.Outer;"
            + " public class Foo { public Outer.Inner field; }");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberQualifiedContainerRequiresProvider() throws IOException {
    withQualifiedMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileQualifiedMember("com.facebook.bar.Bar.Outer.Inner");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberQualifiedContainerWithProviderSucceeds() throws IOException {
    withQualifiedMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileQualifiedMember("com.facebook.bar.Bar.Outer.Inner");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberQualifiedUnavailableDeclaringOwnerSucceeds() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar { public static class Inner {} }"));
    compileWithValidation(
        "package com.facebook.foo; public class Foo { public com.facebook.bar.Bar.Inner field; }");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberShadowedLexicalFallbackRequiresProvider() throws IOException {
    withLexicalMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileShadowedLexicalMember("State");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberShadowedLexicalFallbackWithProviderSucceeds() throws IOException {
    withLexicalMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileShadowedLexicalMember("State");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberShadowedLexicalFallbackExplicitTypeSucceeds() throws IOException {
    withLexicalMemberHierarchy();
    compileShadowedLexicalMember("java.lang.Thread.State");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberUnavailableShadowPreservesOuterFallback() throws IOException {
    withLexicalMemberHierarchy();
    compileInheritedShadowMember();
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberAvailableShadowBlocksOuterFallback() throws IOException {
    withLexicalMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    testCompiler.setAllowCompilationErrors(true);
    compileInheritedShadowMember();
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberTypeParameterBlocksOuterFallback() throws IOException {
    withLexicalMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileTypeParameterShadowMember("", "State");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberTypeParameterWithProviderSucceeds() throws IOException {
    withLexicalMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileTypeParameterShadowMember("", "State");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberTypeParameterExplicitTypeSucceeds() throws IOException {
    withLexicalMemberHierarchy();
    compileTypeParameterShadowMember("", "java.lang.Thread.State");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberTypeParameterBlocksSameScopeCanonicalPath() throws IOException {
    withLexicalMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileTypeParameterShadowMember("extends Thread", "State");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberSingleTypeImportDoesNotBypassLexicalShadow() throws IOException {
    withLexicalMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileImportedShadowedMember("import java.lang.Thread.State;");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberOnDemandImportDoesNotBypassLexicalShadow() throws IOException {
    withLexicalMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileImportedShadowedMember("import java.lang.Thread.*;");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberImportedLexicalShadowWithProviderSucceeds() throws IOException {
    withLexicalMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileImportedShadowedMember("import java.lang.Thread.State;");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberShadowBehindMissingCanonicalPathRequiresProvider()
      throws IOException {
    withCompetingMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    testCompiler.setAllowCompilationErrors(true);
    compileCompetingInheritedMember("State");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberUnavailableCompetingShadowPreservesOuterFallback()
      throws IOException {
    withCompetingMemberHierarchy();
    compileCompetingInheritedMember("State");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCompetingShadowWithProviderSucceeds() throws IOException {
    withCompetingMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileCompetingInheritedMember("State");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCompetingShadowExplicitTypeSucceeds() throws IOException {
    withCompetingMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    compileCompetingInheritedMember("java.lang.Thread.State");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberSamePackageTypeBlocksStaticOnDemandFallback() throws IOException {
    withImportedMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileSamePackageShadowMember("");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberSamePackageShadowWithProviderSucceeds() throws IOException {
    withImportedMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileSamePackageShadowMember("");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberSingleTypeImportBlocksStaticOnDemandFallback() throws IOException {
    withImportedMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileImportedMember("import com.facebook.other.State;");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberSingleStaticImportBlocksStaticOnDemandFallback()
      throws IOException {
    withImportedMemberHierarchy();
    testCompiler.setAllowCompilationErrors(true);
    compileImportedMember("import static com.facebook.shadow.Shadow.State;");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberSingleStaticShadowWithProviderSucceeds() throws IOException {
    withImportedMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileImportedMember("import static com.facebook.shadow.Shadow.State;");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCanonicalImportPrecedesSamePackageShadow() throws IOException {
    withImportedMemberHierarchy();
    compileSamePackageShadowMember("import java.lang.Thread.State;");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCanonicalStaticImportPrecedesSamePackageShadow()
      throws IOException {
    withImportedMemberHierarchy();
    compileSamePackageShadowMember("import static com.facebook.visible.Visible.State;");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberUnavailablePackageShadowPreservesStaticFallback()
      throws IOException {
    withImportedMemberHierarchy();
    compileImportedMember("");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberAvailablePackageShadowBlocksStaticFallback() throws IOException {
    withImportedMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/foo:foo");
    testCompiler.setAllowCompilationErrors(true);
    compileImportedMember("");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberSingleStaticFieldDoesNotBlockTypeFallback() throws IOException {
    withImportedMemberHierarchy();
    compileImportedMember("import static com.facebook.visible.Visible.StateField.State;");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberNamedTypeImportSurvivesLaterFieldImport() throws IOException {
    withImportedMemberHierarchy();
    compileSamePackageShadowMember(
        "import static com.facebook.visible.Visible.State;"
            + " import static com.facebook.visible.Visible.StateField.State;");
    assertNoErrors();
  }

  private void compileTypeParameterShadowMember(String middleSuperclass, String fieldType)
      throws IOException {
    compileWithValidation(
        "package com.facebook.foo; class Outer extends Thread { static class Middle<State> "
            + middleSuperclass
            + " { class Child extends com.facebook.bar.Bar { public "
            + fieldType
            + " state; } } }");
    assertThreadStateField();
  }

  private void compileImportedShadowedMember(String typeImport) throws IOException {
    compileWithValidation(
        "package com.facebook.foo; "
            + typeImport
            + " class Outer extends Thread { static class Middle { static class State {}"
            + " class Child extends com.facebook.bar.Bar { public State state; } } }");
    assertThreadStateField();
  }

  private void withCompetingMemberHierarchy() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}",
            "com/facebook/shadow/ShadowIface.java",
            "package com.facebook.shadow; public interface ShadowIface { class State {} }"));
  }

  private void compileCompetingInheritedMember(String fieldType) throws IOException {
    compileWithValidation(
        "package com.facebook.foo; class Outer extends Thread {"
            + " static class Middle extends com.facebook.bar.Bar"
            + " implements com.facebook.shadow.ShadowIface {"
            + " class Child extends com.facebook.bar.Bar { public "
            + fieldType
            + " state; } } }");
    assertThreadStateField();
  }

  private void withImportedMemberHierarchy() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}",
            "com/facebook/visible/Visible.java",
            "package com.facebook.visible; public class Visible<State> extends java.lang.Thread {"
                + " public static class StateField { public static int State; } }",
            "com/facebook/other/State.java",
            "package com.facebook.other; public class State {}",
            "com/facebook/shadow/Shadow.java",
            "package com.facebook.shadow; public class Shadow { public static class State {} }",
            "com/facebook/foo/State.java",
            "package com.facebook.foo; public class State {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/visible:visible");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/other:other");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
  }

  private void compileImportedMember(String typeImport) throws IOException {
    compileWithValidation(importedMemberSource(typeImport));
    assertImportedThreadStateField();
  }

  private void compileSamePackageShadowMember(String typeImport) throws IOException {
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            importedMemberSource(typeImport),
            "State.java",
            "package com.facebook.foo; public class State {}"));
    assertImportedThreadStateField();
  }

  private String importedMemberSource(String typeImport) {
    return "package com.facebook.foo; import static com.facebook.visible.Visible.*; "
        + typeImport
        + " public class Foo extends com.facebook.bar.Bar { public State state; }";
  }

  private void assertImportedThreadStateField() {
    assertSameType(
        elements.getTypeElement("java.lang.Thread.State").asType(),
        findField("state", elements.getTypeElement("com.facebook.foo.Foo")).asType());
  }

  @Test
  public void testIntactLexicalPathMustNotBypassAvailableCompetingType() throws IOException {
    withIntactMatchingBranchHierarchy(true, false);
    testCompiler.setAllowCompilationErrors(true);
    compileIntactLexicalMatchingBranch();
    assertMissingInheritedBar();
  }

  @Test
  public void testIntactLexicalPathWithoutCompetingProviderSucceeds() throws IOException {
    withIntactMatchingBranchHierarchy(false, false);
    compileIntactLexicalMatchingBranch();
    assertNoErrors();
  }

  @Test
  public void testInnerProviderPrecedesAmbiguousLexicalFallback() throws IOException {
    withIntactMatchingBranchHierarchy(true, true);
    compileIntactLexicalMatchingBranch();
    assertNoErrors();
  }

  @Test
  public void testStaticStarFallbackMustNotIgnoreAvailableCompetingType() throws IOException {
    withIntactMatchingBranchHierarchy(true, false);
    testCompiler.setAllowCompilationErrors(true);
    compileIntactStarMatchingBranch(false, false);
    assertMissingInheritedBar();
  }

  @Test
  public void testStaticStarFallbackWithoutCompetingProviderSucceeds() throws IOException {
    withIntactMatchingBranchHierarchy(false, false);
    compileIntactStarMatchingBranch(false, false);
    assertNoErrors();
  }

  @Test
  public void testInnerProviderPrecedesAmbiguousStaticStarFallback() throws IOException {
    withIntactMatchingBranchHierarchy(true, true);
    compileIntactStarMatchingBranch(false, false);
    assertNoErrors();
  }

  @Test
  public void testMixedStarFallbackMustNotIgnoreAvailableCompetingType() throws IOException {
    withIntactMatchingBranchHierarchy(true, false);
    testCompiler.setAllowCompilationErrors(true);
    compileIntactStarMatchingBranch(true, false);
    assertMissingInheritedBar();
  }

  @Test
  public void testMixedStarFallbackWithoutCompetingProviderSucceeds() throws IOException {
    withIntactMatchingBranchHierarchy(false, false);
    compileIntactStarMatchingBranch(true, false);
    assertNoErrors();
  }

  @Test
  public void testInnerProviderPrecedesAmbiguousMixedStarFallback() throws IOException {
    withIntactMatchingBranchHierarchy(true, true);
    compileIntactStarMatchingBranch(true, false);
    assertNoErrors();
  }

  @Test
  public void testOrdinaryStarFallbackMustNotIgnoreAvailableCompetingType() throws IOException {
    withIntactMatchingBranchHierarchy(true, false);
    testCompiler.setAllowCompilationErrors(true);
    compileIntactStarMatchingBranch(true, true);
    assertMissingInheritedBar();
  }

  @Test
  public void testOrdinaryStarFallbackWithoutCompetingProviderSucceeds() throws IOException {
    withIntactMatchingBranchHierarchy(false, false);
    compileIntactStarMatchingBranch(true, true);
    assertNoErrors();
  }

  @Test
  public void testInnerProviderPrecedesAmbiguousOrdinaryStarFallback() throws IOException {
    withIntactMatchingBranchHierarchy(true, true);
    compileIntactStarMatchingBranch(true, true);
    assertNoErrors();
  }

  @Test
  public void testPackageStarFallbackMustNotIgnoreAvailableCompetingType() throws IOException {
    withIntactMatchingBranchHierarchy(true, false);
    testCompiler.setAllowCompilationErrors(true);
    compilePackageStarMatchingBranch();
    assertMissingInheritedBar();
  }

  @Test
  public void testPackageStarFallbackWithoutCompetingProviderSucceeds() throws IOException {
    withIntactMatchingBranchHierarchy(false, false);
    compilePackageStarMatchingBranch();
    assertNoErrors();
  }

  @Test
  public void testInnerProviderPrecedesAmbiguousPackageStarFallback() throws IOException {
    withIntactMatchingBranchHierarchy(true, true);
    compilePackageStarMatchingBranch();
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberHeaderReferenceUsesEnclosingScopePath() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}",
            "com/facebook/baz/Baz.java",
            "package com.facebook.baz; public class Baz extends java.lang.Thread {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "package com.facebook.foo; class Outer extends com.facebook.baz.Baz {"
            + " static abstract class Child extends com.facebook.bar.Bar"
            + " implements Comparable<State> {} }");
    javax.lang.model.element.TypeElement child =
        elements.getTypeElement("com.facebook.foo.Outer.Child");
    assertSameType(
        elements.getTypeElement("java.lang.Thread.State").asType(),
        ((javax.lang.model.type.DeclaredType) child.getInterfaces().get(0))
            .getTypeArguments()
            .get(0));
    assertMissingInheritedProviders("com.facebook.baz.Baz");
  }

  @Test
  public void testInheritedMemberHeaderReferenceIgnoresOwnCompetingMember() throws IOException {
    withCompetingMemberHierarchy();
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    compileWithValidation(
        "package com.facebook.foo; class Outer extends Thread {"
            + " static abstract class Child extends com.facebook.bar.Bar"
            + " implements com.facebook.shadow.ShadowIface, Comparable<State> {} }");
    javax.lang.model.element.TypeElement child =
        elements.getTypeElement("com.facebook.foo.Outer.Child");
    assertSameType(
        elements.getTypeElement("java.lang.Thread.State").asType(),
        ((javax.lang.model.type.DeclaredType) child.getInterfaces().get(1))
            .getTypeArguments()
            .get(0));
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCompetingScopeDoesNotOfferItsOwnRepair() throws IOException {
    assertCompetingScopeRepair(true);
  }

  @Test
  public void testInheritedMemberCompetingScopeDoesNotOfferShorterMissingRepair()
      throws IOException {
    assertCompetingScopeRepair(false);
  }

  private void assertCompetingScopeRepair(boolean middleProviderAvailable) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}",
            "com/facebook/bar2/Bar2.java",
            "package com.facebook.bar2; public class Bar2 extends java.lang.Thread {}",
            "com/facebook/bar3/Bar3.java",
            "package com.facebook.bar3; public class Bar3 extends com.facebook.bar2.Bar2 {}",
            "com/facebook/shadow/ShadowIface.java",
            "package com.facebook.shadow; public interface ShadowIface { class State {} }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    if (middleProviderAvailable) {
      taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    }
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "package com.facebook.foo; class Outer extends Thread {"
            + " static class Middle extends com.facebook.bar.Bar"
            + " implements com.facebook.shadow.ShadowIface {"
            + " class Child extends com.facebook.bar3.Bar3 { public State state; } } }");
    assertThreadStateField();
    assertMissingInheritedProviders("com.facebook.bar2.Bar2, com.facebook.bar3.Bar3");
  }

  @Test
  public void testNamedStaticFallbackIgnoresUnavailableCompetingType() throws IOException {
    withIntactMatchingBranchHierarchy(false, false);
    compileNamedStaticMatchingBranch();
    assertNoErrors();
  }

  @Test
  public void testNamedStaticFallbackRejectsAvailableCompetingType() throws IOException {
    withIntactMatchingBranchHierarchy(true, false);
    testCompiler.setAllowCompilationErrors(true);
    compileNamedStaticMatchingBranch();
    assertMissingInheritedBar();
  }

  @Test
  public void testInnerProviderPrecedesAmbiguousNamedStaticFallback() throws IOException {
    withIntactMatchingBranchHierarchy(true, true);
    compileNamedStaticMatchingBranch();
    assertNoErrors();
  }

  private void withIntactMatchingBranchHierarchy(boolean shadowAvailable, boolean barAvailable)
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}",
            "com/facebook/visible/Visible.java",
            "package com.facebook.visible; public class Visible extends java.lang.Thread {}",
            "com/facebook/visible/Mixed.java",
            "package com.facebook.visible; public class Mixed extends java.lang.Thread"
                + " implements com.facebook.shadow.ShadowIface {}",
            "com/facebook/shadow/ShadowIface.java",
            "package com.facebook.shadow; public interface ShadowIface { class State {} }",
            "com/facebook/shadow/State.java",
            "package com.facebook.shadow; public class State {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/visible:visible");
    if (shadowAvailable) {
      taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/shadow:shadow");
    }
    if (barAvailable) {
      taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    }
  }

  private void compileIntactLexicalMatchingBranch() throws IOException {
    compileWithValidation(
        "package com.facebook.foo; class Outer extends Thread {"
            + " static class Middle extends com.facebook.visible.Visible"
            + " implements com.facebook.shadow.ShadowIface {"
            + " class Child extends com.facebook.bar.Bar { public State state; } } }");
    assertThreadStateField();
  }

  private void compileIntactStarMatchingBranch(
      boolean ordinaryMatchingImport, boolean ordinaryShadowImport) throws IOException {
    String matchingImport =
        ordinaryMatchingImport ? "import java.lang.Thread.*;" : "import static java.lang.Thread.*;";
    String shadowImport =
        ordinaryShadowImport
            ? "import com.facebook.shadow.ShadowIface.*;"
            : "import static com.facebook.shadow.ShadowIface.*;";
    compileWithValidation(
        "package com.facebook.foo; "
            + matchingImport
            + shadowImport
            + " public class Foo extends com.facebook.bar.Bar { public State state; }");
    assertImportedThreadStateField();
  }

  private void compilePackageStarMatchingBranch() throws IOException {
    compileWithValidation(
        "package com.facebook.foo; import static java.lang.Thread.*;"
            + " import com.facebook.shadow.*;"
            + " public class Foo extends com.facebook.bar.Bar { public State state; }");
    assertImportedThreadStateField();
  }

  private void compileNamedStaticMatchingBranch() throws IOException {
    compileWithValidation(
        "package com.facebook.foo; import static com.facebook.visible.Mixed.State;"
            + " public class Foo extends com.facebook.bar.Bar { public State state; }");
    assertImportedThreadStateField();
  }

  private void withQualifiedMemberHierarchy() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/base/Base.java",
            "package com.facebook.base; public interface Base {"
                + " interface Outer { interface Inner {} } }",
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends com.facebook.base.Base {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/base:base");
  }

  private void compileQualifiedMember(String fieldType) throws IOException {
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.bar.Bar;"
            + " public class Foo implements Bar { public "
            + fieldType
            + " field; }");
    assertSameType(
        elements.getTypeElement("com.facebook.base.Base.Outer.Inner").asType(),
        findField("field", elements.getTypeElement("com.facebook.foo.Foo")).asType());
  }

  private void withLexicalMemberHierarchy() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends java.lang.Thread {}",
            "com/facebook/shadow/Shadow.java",
            "package com.facebook.shadow; public class Shadow { public static class State {} }"));
  }

  private void compileShadowedLexicalMember(String fieldType) throws IOException {
    compileWithValidation(
        "package com.facebook.foo; class Outer extends Thread { static class Middle {"
            + " static class State {} class Child extends com.facebook.bar.Bar { public "
            + fieldType
            + " state; } } }");
    assertThreadStateField();
  }

  private void compileInheritedShadowMember() throws IOException {
    compileWithValidation(
        "package com.facebook.foo; class Outer extends Thread {"
            + " static class Middle extends com.facebook.shadow.Shadow {"
            + " class Child extends com.facebook.bar.Bar { public State state; } } }");
    assertThreadStateField();
  }

  private void assertThreadStateField() {
    assertSameType(
        elements.getTypeElement("java.lang.Thread.State").asType(),
        findField("state", elements.getTypeElement("com.facebook.foo.Outer.Middle.Child"))
            .asType());
  }

  private void assertMissingInheritedBar() {
    assertMissingInheritedProviders("com.facebook.bar.Bar");
  }

  private void assertMissingInheritedProviders(String expected) {
    assertEquals(1, testCompiler.getErrorMessages().size());
    String error = testCompiler.getErrorMessages().get(0);
    String marker = "KOSABI_JASABI_MISSING_SUPERTYPES: ";
    assertTrue(error, error.contains(marker));
    assertEquals(expected, error.substring(error.indexOf(marker) + marker.length()).trim());
  }

  @Test
  public void testInheritedMemberCheckNamesMissingProvider() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.bar.Bar;",
                "abstract class Foo implements Bar {",
                "  Entry<String, String> entry;",
                "}"));

    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Inherited member type java.util.Map.Entry requires missing"
                    + " supertypes during source-only ABI generation.",
                "  Entry<String, String> entry;",
                "  ^",
                "  Refer to it without those supertypes: write Map.Entry (with import"
                    + " java.util.Map;) or java.util.Map.Entry, or add import java.util.Map.Entry;"
                    + " and write Entry.",
                "  To write Map.Entry automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types java.util.Map.Entry",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  private void withSamePackageDeclaringType() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/foo/Base.java",
            "package com.facebook.foo; public class Base { public interface Inner {} }",
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends com.facebook.foo.Base {}"));
  }

  @Test
  public void testInheritedMemberMessageForSamePackageDeclaringType() throws IOException {
    withSamePackageDeclaringType();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "class Foo extends com.facebook.bar.Bar {",
                "  public Inner inner;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: Inherited member type com.facebook.foo.Base.Inner requires"
                    + " missing supertypes during source-only ABI generation.",
                "  public Inner inner;",
                "         ^",
                "  Refer to it without those supertypes: write Base.Inner or"
                    + " com.facebook.foo.Base.Inner, or add import com.facebook.foo.Base.Inner; and"
                    + " write Inner.",
                "  To write Base.Inner automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types"
                    + " com.facebook.foo.Base.Inner",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar, com.facebook.foo.Base"));
  }

  @Test
  public void testSamePackageDeclaringTypeSpellingSucceeds() throws IOException {
    withSamePackageDeclaringType();
    compileWithValidation(
        "package com.facebook.foo; class Foo extends com.facebook.bar.Bar { public Base.Inner"
            + " inner; }");
    assertNoErrors();
  }

  private void withNestedDeclaringType() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/base/Top.java",
            "package com.facebook.base; public class Top { public static class Base { public"
                + " interface Inner {} } }",
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends com.facebook.base.Top.Base {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/base:base");
  }

  @Test
  public void testInheritedMemberMessageForNestedDeclaringType() throws IOException {
    withNestedDeclaringType();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "class Foo extends com.facebook.bar.Bar {",
                "  public Inner inner;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: Inherited member type com.facebook.base.Top.Base.Inner requires"
                    + " missing supertypes during source-only ABI generation.",
                "  public Inner inner;",
                "         ^",
                "  Refer to it without those supertypes: write Top.Base.Inner (with import"
                    + " com.facebook.base.Top;) or com.facebook.base.Top.Base.Inner, or add import"
                    + " com.facebook.base.Top.Base.Inner; and write Inner.",
                "  To write Top.Base.Inner automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types"
                    + " com.facebook.base.Top.Base.Inner",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testNestedDeclaringTypeSpellingSucceeds() throws IOException {
    withNestedDeclaringType();
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.base.Top; class Foo extends"
            + " com.facebook.bar.Bar { public Top.Base.Inner inner; }");
    assertNoErrors();
  }

  @Test
  public void testFullyQualifiedMemberTypeSpellingSucceeds() throws IOException {
    withNestedDeclaringType();
    compileWithValidation(
        "package com.facebook.foo; class Foo extends com.facebook.bar.Bar { public"
            + " com.facebook.base.Top.Base.Inner inner; }");
    assertNoErrors();
  }

  @Test
  public void testImportedMemberTypeSpellingSucceeds() throws IOException {
    withNestedDeclaringType();
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.base.Top.Base.Inner; class Foo extends"
            + " com.facebook.bar.Bar { public Inner inner; }");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberMessageLeavesOutShadowedDeclaringType() throws IOException {
    withNestedDeclaringType();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "class Foo extends com.facebook.bar.Bar {",
                "  static class Top {}",
                "  public Inner inner;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Inherited member type com.facebook.base.Top.Base.Inner requires"
                    + " missing supertypes during source-only ABI generation.",
                "  public Inner inner;",
                "         ^",
                "  Refer to it without those supertypes: write com.facebook.base.Top.Base.Inner, or"
                    + " add import com.facebook.base.Top.Base.Inner; and write Inner.",
                "  To write com.facebook.base.Top.Base.Inner automatically, run: arc aast codemod"
                    + " --jast qualifyinheritedmembertypes //:rule -- -member-types"
                    + " com.facebook.base.Top.Base.Inner",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  private void withGenericMemberType() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/base/Base.java",
            "package com.facebook.base; public class Base { public interface Node<T> {} }",
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends com.facebook.base.Base {}"));
  }

  @Test
  public void testInheritedMemberMessageForGenericMemberType() throws IOException {
    withGenericMemberType();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "class Foo extends com.facebook.bar.Bar {",
                "  public Node<String> node;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: Inherited member type com.facebook.base.Base.Node requires"
                    + " missing supertypes during source-only ABI generation.",
                "  public Node<String> node;",
                "         ^",
                "  Refer to it without those supertypes: write Base.Node (with import"
                    + " com.facebook.base.Base;) or com.facebook.base.Base.Node, or add import"
                    + " com.facebook.base.Base.Node; and write Node.",
                "  To write Base.Node automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes //:rule -- -member-types"
                    + " com.facebook.base.Base.Node",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar,"
                    + " com.facebook.base.Base"));
  }

  @Test
  public void testQualifiedGenericMemberTypeOfUnavailableDeclaringTypeSucceeds()
      throws IOException {
    withGenericMemberType();
    compileWithValidation(
        "package com.facebook.foo; class Foo extends com.facebook.bar.Bar { public"
            + " com.facebook.base.Base.Node<String> node; }");
    assertNoErrors();
  }

  @Test
  public void testInaccessibleDeclaringTypeRequiresProviders() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/hidden/HiddenBase.java",
            "package com.facebook.hidden; class HiddenBase { public interface State {} }",
            "com/facebook/hidden/Visible.java",
            "package com.facebook.hidden; public class Visible extends HiddenBase {}"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "class Foo extends com.facebook.hidden.Visible {",
                "  public State state;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: Inherited member type com.facebook.hidden.HiddenBase.State"
                    + " requires missing supertypes during source-only ABI generation.",
                "  public State state;",
                "         ^",
                "  No spelling names it here without those supertypes:"
                    + " com.facebook.hidden.HiddenBase is not accessible from com.facebook.foo.Foo."
                    + " Add the providers of the following classes to source_only_abi_deps in"
                    + " //:rule.",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.hidden.HiddenBase,"
                    + " com.facebook.hidden.Visible"));
  }

  @Test
  public void testInnerClassOfParameterizedSupertypeRequiresProviders() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/base/Tree.java",
            "package com.facebook.base; public class Tree<T> { public class Node {} }",
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar extends com.facebook.base.Tree<String>"
                + " {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/base:base");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "class Foo extends com.facebook.bar.Bar {",
                "  public Node node;",
                "}"));
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: Inherited member type com.facebook.base.Tree.Node requires"
                    + " missing supertypes during source-only ABI generation.",
                "  public Node node;",
                "         ^",
                "  No spelling names it here without those supertypes: it is an inner class of"
                    + " com.facebook.base.Tree<java.lang.String>, and a qualified name would drop"
                    + " the type arguments. Add the providers of the following classes to"
                    + " source_only_abi_deps in //:rule.",
                "  KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testBridgeMethodsBehindMissingSupertypeAreReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends com.facebook.bar.Bar<String> {",
                "  @Override public String get() { return null; }",
                "}"));

    String note = assertBridgeFinding("com.facebook.bar.Bar");
    assertTrue(
        note,
        note.contains(
            "Source-only ABI generation cannot compute bridge methods of com.facebook.foo.Foo,"
                + " because types that decide them are missing from the reduced classpath."));
    assertTrue(note, note.contains("Bridge methods: get()java.lang.Object"));
  }

  @Test
  public void testBridgeMethodsBehindMissingTransitiveSupertypeNameOnlyTheMissingOne()
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> extends com.facebook.baz.Baz<T>"
                + " { }",
            "com/facebook/baz/Baz.java",
            "package com.facebook.baz; public abstract class Baz<T> { public abstract T get(); }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends com.facebook.bar.Bar<String> {",
                "  @Override public String get() { return null; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Baz");
  }

  @Test
  public void testMissingSupertypeWithoutBridgeMethodsIsNotReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public abstract class Foo extends com.facebook.bar.Bar<String> {",
                "  public void run() {}",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsWithAvailableSupertypesAreNotReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends com.facebook.bar.Bar<String> {",
                "  @Override public String get() { return null; }",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsOfNestedClassBehindMissingInterfaceAreReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Source.java",
            "package com.facebook.bar; public interface Source<T> { T next(); }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo {",
                "  public static class Names implements com.facebook.bar.Source<String> {",
                "    @Override public String next() { return null; }",
                "  }",
                "}"));
    assertBridgeFinding("com.facebook.bar.Source");
  }

  @Test
  public void
      testBridgeMethodsBehindMissingTypeArgumentAreNotReportedWithoutAnotherSameShapeMethod()
          throws IOException {
    // The bridge `post(Object)` has the descriptor of `Task.post`, which resolves, and the only
    // `post` with one parameter is the implementation, so source-only ABI generation emits the
    // bridge although `Result` is missing.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Task.java",
            "package com.facebook.bar; public abstract class Task<R> { protected void post(R r) {}"
                + " }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Result;",
                "public abstract class Foo extends com.facebook.bar.Task<Result> {",
                "  @Override protected void post(Result r) {}",
                "  protected void post(Result r, int attempt) {}",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsBehindMissingTypeArgumentAreReportedWithAnotherSameShapeMethod()
      throws IOException {
    // `post(String)` and `post(Result)` match each other while `Result` is missing, which hides the
    // implementation of `Task.post` from source-only ABI generation.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Task.java",
            "package com.facebook.bar; public abstract class Task<R> { protected void post(R r) {}"
                + " }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Result;",
                "public abstract class Foo extends com.facebook.bar.Task<Result> {",
                "  protected void post(String s) {}",
                "  @Override protected void post(Result r) {}",
                "}"));
    String note = assertBridgeFinding("com.facebook.baz.Result");
    assertTrue(note, note.contains("Bridge methods: post(java.lang.Object)void"));
  }

  @Test
  public void testABridgeLostToAnOverloadOfASourceSupertypeIsLeftToTheSameNameCheck()
      throws IOException {
    // `Writer.put(Ctx, boolean)` names a missing class, so javac does not enter the later
    // `put(T, boolean)` in `Writer` and `Foo` loses the bridge `put(Object, boolean)`. `Ctx`'s
    // provider restores it and `Result`'s alone does not, so the check of same-name methods
    // reports it, naming `Ctx`; the type argument `Result` decides nothing here.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Writer.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public interface Writer<T> {",
                    "  default void put(com.facebook.baz.Ctx c, boolean b) {}",
                    "  void put(T t, boolean b);",
                    "}"),
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.baz.Result;",
                    "public class Foo implements Writer<Result> {",
                    "  @Override public void put(Result r, boolean b) {}",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.Ctx");
    assertTrue(note, note.contains("Bridge methods: put(java.lang.Object,boolean)void"));
  }

  @Test
  public void testABridgeLostToAnOverloadOfASourceInterfaceAboveAClassFileIsLeftToTheSameNameCheck()
      throws IOException {
    // In a mixed module, javac reads the module's Kotlin classes as class files: `Mid` comes from a
    // class file, and its supertype `Writer` is a source of this compilation. As without `Mid`,
    // `Writer`'s own overload naming `Ctx` drops `put(T, boolean)`: the check of same-name methods
    // reports it.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    String writer =
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public interface Writer<T> {",
                "  default void put(com.facebook.baz.Ctx c, boolean b) {}",
                "  void put(T t, boolean b);",
                "}");
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }",
            "com/facebook/foo/Writer.java",
            writer,
            "com/facebook/bar/Mid.java",
            "package com.facebook.bar; public interface Mid<T> extends com.facebook.foo.Writer<T> {"
                + " }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Writer.java",
            writer,
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.baz.Result;",
                    "public class Foo implements com.facebook.bar.Mid<Result> {",
                    "  @Override public void put(Result r, boolean b) {}",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.Ctx");
    assertTrue(note, note.contains("Bridge methods: put(java.lang.Object,boolean)void"));
  }

  @Test
  public void testABridgeLostToAnOverloadOfASourceClassAboveAClassFileIsLeftToTheSameNameCheck()
      throws IOException {
    // `Writer`'s own overload naming `Ctx` drops `put(T, boolean)`: the check of same-name methods
    // reports it.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    String writer =
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public abstract class Writer<T> {",
                "  public void put(com.facebook.baz.Ctx c, boolean b) {}",
                "  public abstract void put(T t, boolean b);",
                "}");
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }",
            "com/facebook/foo/Writer.java",
            writer,
            "com/facebook/bar/Mid.java",
            "package com.facebook.bar; public abstract class Mid<T> extends"
                + " com.facebook.foo.Writer<T> { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Writer.java",
            writer,
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.baz.Result;",
                    "public class Foo extends com.facebook.bar.Mid<Result> {",
                    "  @Override public void put(Result r, boolean b) {}",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.Ctx");
    assertTrue(note, note.contains("Bridge methods: put(java.lang.Object,boolean)void"));
  }

  @Test
  public void testABridgeLostToAStaticMethodOfASourceClassAboveAClassFileIsLeftToTheSameNameCheck()
      throws IOException {
    // While `Ctx` is missing, the static `Base.post(Ctx)` hides `Task.post` in the source-only
    // ABI's view of `Foo`: the check of same-name methods reports it, naming `Ctx`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    String base =
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public abstract class Base<R> extends com.facebook.bar.Task<R> {",
                "  public static void post(com.facebook.baz.Ctx c) {}",
                "}");
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Task.java",
            "package com.facebook.bar; public abstract class Task<R> { public void post(R r) {} }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }",
            "com/facebook/foo/Base.java",
            base,
            "com/facebook/bar/Mid.java",
            "package com.facebook.bar; public abstract class Mid<R> extends"
                + " com.facebook.foo.Base<R> { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Base.java",
            base,
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.baz.Result;",
                    "public abstract class Foo extends com.facebook.bar.Mid<Result> {",
                    "  @Override public void post(Result r) {}",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.Ctx");
    assertTrue(note, note.contains("Bridge methods: post(java.lang.Object)void"));
  }

  @Test
  public void testConfusableMethodsOfOneBridgeDoNotReportTheTypeArgumentOfAnother()
      throws IOException {
    // While `Ctx` is missing, `setContext(Ctx)` and `setContext(Object)` match each other, and the
    // source-only ABI loses the bridge `setContext(Object)Builder`; `Ctx` comes from no type
    // argument, so this check leaves that loss to the check of same-name methods. `post(Object)`
    // keeps its bridge: no method can be confused with its implementation, and `Result`, which
    // only `post` takes from the type argument, decides nothing (its provider alone does not
    // restore `setContext(Object)Builder`).
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Builder.java",
            "package com.facebook.bar; public abstract class Builder<T> { public abstract void"
                + " post(T t); public Builder<T> setContext(Object o) { return this; } }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Ctx;",
                "import com.facebook.baz.Result;",
                "public class Foo extends com.facebook.bar.Builder<Result> {",
                "  @Override public void post(Result r) {}",
                "  @Override public Foo setContext(Object o) { return this; }",
                "  public Foo setContext(Ctx c) { return this; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testBridgeMethodsWithMissingThrownTypeOfClassFileMethodAreNotReported()
      throws IOException {
    // The class file names the thrown class, so source-only ABI generation computes the bridge.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Deriver.java",
            "package com.facebook.bar; public interface Deriver {"
                + " Object update(byte[] input) throws com.facebook.baz.CryptoException; }",
            "com/facebook/baz/CryptoException.java",
            "package com.facebook.baz; public class CryptoException extends Exception { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.CryptoException;",
                "public class Foo implements com.facebook.bar.Deriver {",
                "  @Override public Foo update(byte[] input) throws CryptoException { return this;"
                    + " }",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsWithMissingThrownTypeOfSourceMethodAreReported() throws IOException {
    // The shape of `FeO2NoiseSymmetricState.update`: a covariant-return bridge of a method of a
    // source type in the same target that throws an exception off the reduced classpath.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/CryptoException.java",
            "package com.facebook.baz; public class CryptoException extends Exception { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Deriver.java",
            "package com.facebook.foo; public interface Deriver {"
                + " Object update(byte[] input) throws com.facebook.baz.CryptoException; }",
            "Foo.java",
            "package com.facebook.foo; public class Foo implements Deriver {"
                + " @Override public Foo update(byte[] input)"
                + " throws com.facebook.baz.CryptoException { return this; } }"));
    assertBridgeFinding("com.facebook.baz.CryptoException");
  }

  @Test
  public void testBridgesThatAClassFileSuperclassLacksAreReportedOnceAgainstTheSuperclass()
      throws IOException {
    // `Base` comes from its target's source-only ABI, which lost the bridge `get()Object` because
    // `Missing` is off that target's reduced classpath, while this target has it. javac re-emits
    // the bridge in each subclass; the remedy is an edge in `Base`'s target, so it is reported
    // once, there.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public interface Missing { Object get(); }"));
    testCompiler.addClasspath(ImmutableList.of(writeBaseWithoutBridge(false)));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/baz:baz");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            "package com.facebook.foo; public class Foo extends com.facebook.bar.Base { }",
            "Qux.java",
            "package com.facebook.foo; public class Qux extends com.facebook.bar.Base { }"));
    assertNoBridgeFindings();
    List<String> findings = superclassFindings();
    assertEquals(testCompiler.getErrorMessages(), findings);
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 1, findings.size());
    assertTrue(
        findings.get(0),
        findings
            .get(0)
            .contains(
                "KOSABI_JASABI_SUPERCLASS_LOST_BRIDGES: com.facebook.bar.Base:"
                    + " com.facebook.baz.Missing"));
    assertTrue(
        findings.get(0),
        findings
            .get(0)
            .contains(
                "Bridge methods: get()java.lang.Object, declared by"
                    + " com.facebook.baz.Missing\n"));
    assertTrue(
        findings.get(0),
        findings
            .get(0)
            .contains(
                "The target that provides com.facebook.bar.Base reports the types its reduced"
                    + " classpath lacks in its own compile"));
  }

  @Test
  public void testOwnAndSuperclassLostBridgesOfOneClassAreBothReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public interface Missing { Object get(); }",
            "com/facebook/qux/Maker.java",
            "package com.facebook.qux; public interface Maker<T> { void make(T t); }",
            "com/facebook/quux/Res.java",
            "package com.facebook.quux; public class Res { }"));
    testCompiler.addClasspath(ImmutableList.of(writeBaseWithoutBridge(false)));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/baz:baz");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/qux:qux");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends com.facebook.bar.Base",
                "    implements com.facebook.qux.Maker<com.facebook.quux.Res> {",
                "  public void make(String s) {}",
                "  @Override public void make(com.facebook.quux.Res r) {}",
                "}"));
    String note = assertBridgeFinding("com.facebook.quux.Res");
    assertTrue(note, note.contains("make(java.lang.Object)void"));
    assertFalse(note, note.contains("get()"));
    assertSuperclassFinding("com.facebook.bar.Base: com.facebook.baz.Missing");
  }

  @Test
  public void testBridgesOfASubclassWithAMissingSupertypeStayItsOwn() throws IOException {
    // `Missing` is off this target's reduced classpath too, so this target's own source-only ABI
    // cannot compute the bridge either: the finding and its edge belong here.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public interface Missing { Object get(); }"));
    testCompiler.addClasspath(ImmutableList.of(writeBaseWithoutBridge(false)));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "package com.facebook.foo; public class Foo extends com.facebook.bar.Base { }");
    String note = assertBridgeFinding("com.facebook.baz.Missing");
    assertTrue(note, note.contains("get()java.lang.Object"));
    assertNoSuperclassFindings();
  }

  @Test
  public void testBridgesThatAKotlinSuperclassLacksAreNotAttributedToIt() throws IOException {
    // kotlinc never writes the bridge javac re-emits in a Java subclass, so no edge in the Kotlin
    // superclass's target changes either of its ABIs.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public interface Missing { Object get(); }",
            "kotlin/Metadata.java",
            "package kotlin; @java.lang.annotation.Retention("
                + "java.lang.annotation.RetentionPolicy.RUNTIME) public @interface Metadata { }"));
    testCompiler.addClasspath(ImmutableList.of(writeBaseWithoutBridge(true)));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/baz:baz");
    compileWithValidation(
        "package com.facebook.foo; public class Foo extends com.facebook.bar.Base { }");
    assertNoErrors();
    assertNoSuperclassFindings();
  }

  @Test
  public void
      testBridgesSubclassesReEmitForOneSuperclassAreNamedInOneFindingWhenTheOverriderComesFirst()
          throws IOException {
    // Sub1 overrides m, so only Sub2 re-emits m: the one finding for S names it whichever subclass
    // the check visits first.
    assertOneSuperclassFindingForBothSubclasses(true);
  }

  @Test
  public void
      testBridgesSubclassesReEmitForOneSuperclassAreNamedInOneFindingWhenTheOverriderComesLast()
          throws IOException {
    assertOneSuperclassFindingForBothSubclasses(false);
  }

  private void assertOneSuperclassFindingForBothSubclasses(boolean overriderFirst)
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/A.java",
            "package com.facebook.baz; public interface A { Object m(); }",
            "com/facebook/baz/B.java",
            "package com.facebook.baz; public interface B { Object n(); }"));
    testCompiler.addClasspath(ImmutableList.of(writeSuperclassWithoutTwoBridges()));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/baz:baz");
    String overrider =
        "package com.facebook.foo; public class Sub1 extends com.facebook.bar.S {"
            + " @Override public String m() { return \"\"; } }";
    String inheritor = "package com.facebook.foo; public class Sub2 extends com.facebook.bar.S { }";
    compileWithValidation(
        overriderFirst
            ? ImmutableMap.of("Sub1.java", overrider, "Sub2.java", inheritor)
            : ImmutableMap.of("Sub2.java", inheritor, "Sub1.java", overrider));
    assertNoBridgeFindings();
    List<String> findings = superclassFindings();
    assertEquals(testCompiler.getErrorMessages(), findings);
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 1, findings.size());
    String note = findings.get(0);
    assertTrue(note, note.contains("Sub1.java"));
    assertTrue(note, note.contains("subclasses com.facebook.foo.Sub1, com.facebook.foo.Sub2."));
    assertTrue(note, note.contains("Bridge methods: m()java.lang.Object, n()java.lang.Object"));
    assertTrue(
        note,
        note.contains(
            "KOSABI_JASABI_SUPERCLASS_LOST_BRIDGES: com.facebook.bar.S:"
                + " com.facebook.baz.A, com.facebook.baz.B"));
  }

  /** {@code com.facebook.bar.S implements A, B}, with no bridges for its covariant m and n. */
  private Path writeSuperclassWithoutTwoBridges() throws IOException {
    ClassWriter writer = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
    writer.visit(
        Opcodes.V1_8,
        Opcodes.ACC_PUBLIC | Opcodes.ACC_ABSTRACT | Opcodes.ACC_SUPER,
        "com/facebook/bar/S",
        null,
        "java/lang/Object",
        new String[] {"com/facebook/baz/A", "com/facebook/baz/B"});
    MethodVisitor init = writer.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
    init.visitCode();
    init.visitVarInsn(Opcodes.ALOAD, 0);
    init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
    init.visitInsn(Opcodes.RETURN);
    init.visitMaxs(0, 0);
    init.visitEnd();
    for (String name : List.of("m", "n")) {
      MethodVisitor method =
          writer.visitMethod(Opcodes.ACC_PUBLIC, name, "()Ljava/lang/String;", null, null);
      method.visitCode();
      method.visitLdcInsn("");
      method.visitInsn(Opcodes.ARETURN);
      method.visitMaxs(0, 0);
      method.visitEnd();
    }
    writer.visitEnd();
    Path directory = Files.createTempDirectory("superclass-without-bridges");
    Path classFile = directory.resolve("com/facebook/bar/S.class");
    Files.createDirectories(classFile.getParent());
    Files.write(classFile, writer.toByteArray());
    return directory;
  }

  @Test
  public void testAJavacErrorInABridgeCheckSkipsTheClassAndTheCompilePasses() throws Exception {
    // javac's Abort extends Error: escaping the listener at the end of the compilation, it would
    // fail a compile javac passes.
    Error abort =
        (Error) Class.forName("com.sun.tools.javac.util.Abort").getConstructor().newInstance();
    assertEquals("[]", compileThroughJavacWithBridgeCheckFault(abort));
    assertEquals(1, taskListenerFactory.getBridgeCheckSkips());
    assertTrue(
        testCompiler.getNoteMessages().toString(),
        testCompiler.getNoteMessages().stream()
            .anyMatch(
                m ->
                    m.contains(
                        "Bridge method check skipped 1 classes: com.facebook.foo.Foo:"
                            + " com.sun.tools.javac.util.Abort")));
  }

  @Test
  public void testRunningOutOfMemoryInABridgeCheckStaysFatal() throws IOException {
    OutOfMemoryError outOfMemory = new OutOfMemoryError("simulated");
    try {
      compileThroughJavacWithBridgeCheckFault(outOfMemory);
    } catch (RuntimeException e) {
      assertTrue(String.valueOf(e), e.getCause() == outOfMemory);
      return;
    }
    throw new AssertionError("the compile passed");
  }

  /** Runs every javac phase with the check's listener; the check throws {@code fault}. */
  private String compileThroughJavacWithBridgeCheckFault(Throwable fault) throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.setAllowCompilationErrors(true);
    initCompiler(
        ImmutableMap.of(
            "Foo.java",
            "package com.facebook.foo; public class Foo extends com.facebook.bar.Bar<String> {"
                + " @Override public String get() { return null; } }"));
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testCompiler.setTaskListener(taskListenerFactory.newTaskListener(testCompiler.getJavacTask()));
    InterfaceValidator.bridgeCheckFaultForTesting = type -> throwUnchecked(fault);
    try {
      testCompiler.compile();
    } finally {
      InterfaceValidator.bridgeCheckFaultForTesting = null;
    }
    return testCompiler.getErrorMessages().toString();
  }

  @SuppressWarnings("unchecked")
  private static <T extends Throwable> void throwUnchecked(Throwable throwable) throws T {
    throw (T) throwable;
  }

  // A class file referenced from a classpath supertype but deleted: javac completes such classes
  // lazily, and the check must leave the compile result as javac has it without the check.
  @Test
  public void testAClassFileMissingFromASupertypeThrowsClauseCompilesWithoutTheCheck()
      throws IOException {
    assertEquals("[]", compileAgainstDeletedClassFile(false, THROWS_GONE));
  }

  @Test
  public void testAClassFileMissingFromASupertypeThrowsClauseCompilesWithTheCheck()
      throws IOException {
    // The check reads the bridged method's thrown types, which the compile never completes.
    assertEquals("[]", compileAgainstDeletedClassFile(true, THROWS_GONE));
    assertEquals(1, taskListenerFactory.getBridgeCheckSkips());
    assertTrue(
        testCompiler.getNoteMessages().toString(),
        testCompiler.getNoteMessages().stream()
            .anyMatch(
                m ->
                    m.contains(
                        "Bridge method check skipped 1 classes: com.facebook.foo.Foo:"
                            + " com.sun.tools.javac.code.Symbol$CompletionFailure")));
  }

  @Test
  public void testAClassFileMissingFromADeepSupertypeFailsWithoutTheCheck() throws IOException {
    String errors = compileAgainstDeletedClassFile(false, DEEP_SUPERTYPE_GONE);
    assertTrue(errors, errors.contains("cannot access com.facebook.gone.Gone"));
  }

  @Test
  public void testAClassFileMissingFromADeepSupertypeFailsOnlyAsJavacDoesWithTheCheck()
      throws IOException {
    String errors = compileAgainstDeletedClassFile(true, DEEP_SUPERTYPE_GONE);
    assertTrue(errors, errors.contains("cannot access com.facebook.gone.Gone"));
    assertEquals(errors, 1, testCompiler.getErrorMessages().size());
    assertEquals(0, taskListenerFactory.getBridgeCheckSkips());
  }

  private static final ImmutableMap<String, String> THROWS_GONE =
      ImmutableMap.of(
          "com/facebook/bar/Base.java",
          "package com.facebook.bar; public abstract class Base<T> {"
              + " public abstract T get() throws com.facebook.gone.Gone; }",
          "com/facebook/gone/Gone.java",
          "package com.facebook.gone; public class Gone extends Exception { }");

  private static final ImmutableMap<String, String> DEEP_SUPERTYPE_GONE =
      ImmutableMap.of(
          "com/facebook/bar/Base.java",
          "package com.facebook.bar; public abstract class Base<T> implements I1 {"
              + " public abstract T get(); }",
          "com/facebook/bar/I1.java",
          "package com.facebook.bar; public interface I1 extends com.facebook.gone.Gone { }",
          "com/facebook/gone/Gone.java",
          "package com.facebook.gone; public interface Gone { }");

  /**
   * Compiles {@code Foo extends Base<String>}, which needs the bridge {@code get()Object}, against
   * {@code files} compiled with {@code com.facebook.gone.Gone}'s class file then deleted, and
   * returns the errors.
   */
  /**
   * A classpath class whose class file makes javac warn when read: its annotation's class file is
   * gone. Only the bridge computation reads it, through a method of the superclass the bridge does
   * not involve.
   */
  private static final Map<String, String> WARNS_WHEN_READ =
      ImmutableMap.of(
          "com/facebook/gone/Gone.java",
          "package com.facebook.gone; import java.lang.annotation.*;"
              + " @Retention(RetentionPolicy.RUNTIME) public @interface Gone { int mv(); }",
          "com/facebook/odd/Odd.java",
          "package com.facebook.odd; @com.facebook.gone.Gone(mv = 1) public class Odd {}",
          "com/facebook/bar/Runner.java",
          "package com.facebook.bar; public interface Runner<T> {"
              + " void run(T value, com.facebook.odd.Odd odd); }",
          "com/facebook/bar/Base.java",
          "package com.facebook.bar; public abstract class Base<T> implements Runner<T> { public"
              + " abstract T get(); public void run(T value, com.facebook.odd.Odd odd) {} }");

  @Test
  public void testAClassFileThatWarnsWhenReadKeepsAWerrorCompilePassingWithoutTheCheck()
      throws IOException {
    assertEquals("[]", compileWerrorAgainstWarningClassFile(false));
  }

  @Test
  public void testAClassFileThatWarnsWhenReadAddsNoWerrorErrorWithTheCheck() throws IOException {
    // The only error is the class's own finding: javac's warning about the class file only the
    // check reads is dropped.
    compileWerrorAgainstWarningClassFile(true);
    assertEquals(0, taskListenerFactory.getBridgeCheckSkips());
    assertBridgeFinding("com.facebook.bar.Base, com.facebook.bar.Runner");
  }

  @Test
  public void testAClassFileThatWarnsWhenReadKeepsAWerrorCompileWithoutFindingsPassingWithTheCheck()
      throws IOException {
    // With `Base`'s target on the reduced classpath there is no finding, so only javac's warning
    // about the class file the check reads could fail this compile: the check drops it.
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    assertEquals("[]", compileWerrorAgainstWarningClassFile(true));
    assertEquals(0, taskListenerFactory.getBridgeCheckSkips());
    assertNoBridgeFindings();
  }

  private static final String FOO_BRIDGING_BASE =
      "package com.facebook.foo; public abstract class Foo extends"
          + " com.facebook.bar.Base<String> { @Override public String get() { return \"\"; } }";

  private static final Map<String, String> FOO_THEN_BAR_READING_ODD =
      ImmutableMap.of(
          "Foo.java",
          FOO_BRIDGING_BASE,
          "Bar.java",
          "package com.facebook.foo; public class Bar { Object odd = new com.facebook.odd.Odd();"
              + " }");

  @Test
  public void testAWarningJavacNeedsLaterFailsAWerrorCompileWithoutTheCheck() throws IOException {
    assertEquals(
        "[error: warnings found and -Werror specified]",
        compileWerrorAgainstWarningClassFile(false, FOO_THEN_BAR_READING_ODD));
  }

  @Test
  public void testAWarningJavacNeedsLaterFailsAWerrorCompileWithTheCheck() throws IOException {
    // Foo's bridge computation reads Odd; javac attributes Bar, which needs Odd itself, after Foo.
    assertEquals(
        "[error: warnings found and -Werror specified]",
        compileWerrorAgainstWarningClassFile(true, FOO_THEN_BAR_READING_ODD));
  }

  @Test
  public void testABridgeCheckWhoseJavacLogCannotBeReadSaysSoAndTheCompilePasses()
      throws IOException {
    InterfaceValidator.javacLogFailureForTesting = true;
    String errors;
    try {
      errors =
          compileWerrorAgainstWarningClassFile(
              true, ImmutableMap.of("Foo.java", FOO_BRIDGING_BASE));
    } finally {
      InterfaceValidator.javacLogFailureForTesting = false;
    }
    assertEquals("[]", errors);
    assertNoBridgeFindings();
    List<String> checkNotes =
        testCompiler.getNoteMessages().stream()
            .filter(message -> message.contains("Bridge method check"))
            .collect(ImmutableList.toImmutableList());
    assertEquals(checkNotes.toString(), 1, checkNotes.size());
    assertTrue(
        checkNotes.get(0),
        checkNotes.get(0).contains("Bridge method check did not run: java.lang.LinkageError"));
  }

  @Test
  public void testTheSuperclassTargetReportsTheBridgeItsSubclassesInheritAsItsOwnFinding()
      throws IOException {
    // `Base`'s own target, where `Missing` is off the reduced classpath: the bridge its
    // subclasses see lost (`com.facebook.bar.Base: get()java.lang.Object`) is `Base`'s own finding,
    // with the marker kosabi_sodeps routes to an edge in this target.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public interface Missing { Object get(); }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Base.java",
            "package com.facebook.bar; public abstract class Base implements"
                + " com.facebook.baz.Missing { public String get() { return \"\"; } }"));
    String note = assertBridgeFinding("com.facebook.baz.Missing");
    assertTrue(note, note.contains("cannot compute bridge methods of com.facebook.bar.Base"));
    assertTrue(note, note.contains("Bridge methods: get()java.lang.Object"));
  }

  @Test
  public void testBridgeChecksReadClassFilesUntracked() throws IOException {
    // The class files only the checks read must not count as used by the compile.
    InterfaceValidator.bridgeCheckFaultForTesting =
        type -> assertTrue(type.toString(), taskListenerFactory.untracked);
    try {
      compileWerrorAgainstWarningClassFile(true);
    } finally {
      InterfaceValidator.bridgeCheckFaultForTesting = null;
    }
    assertBridgeFinding("com.facebook.bar.Base, com.facebook.bar.Runner");
    assertEquals(1, taskListenerFactory.untrackedRuns);
    assertEquals(0, taskListenerFactory.getBridgeCheckSkips());
  }

  @Test
  public void testABridgeCheckThatCannotRunSaysSo() throws IOException {
    InterfaceValidator.discardUnavailableForTesting = true;
    try {
      compileWerrorAgainstWarningClassFile(true, ImmutableMap.of("Foo.java", FOO_BRIDGING_BASE));
    } finally {
      InterfaceValidator.discardUnavailableForTesting = false;
    }
    assertNoBridgeFindings();
    List<String> checkNotes =
        testCompiler.getNoteMessages().stream()
            .filter(message -> message.contains("Bridge method check"))
            .collect(ImmutableList.toImmutableList());
    assertEquals(checkNotes.toString(), 1, checkNotes.size());
    assertTrue(
        checkNotes.get(0),
        checkNotes
            .get(0)
            .contains("Bridge method check did not run: no javac log to drop diagnostics into"));
  }

  @Test
  public void testAFullCompileStillKnowsWhichSupertypesItCompiled() throws IOException {
    // The check runs after javac has finished: Base is still a source type of this compilation,
    // so its bridged method's signature is compared, and Base itself is not missing.
    Path classes =
        compileToDeletedClassFile(
            ImmutableMap.of(
                "com/facebook/gone/Gone.java",
                "package com.facebook.gone; public class Gone {}",
                "com/facebook/baz/Res.java",
                "package com.facebook.baz; public class Res {}"));
    testCompiler.addClasspath(ImmutableList.of(classes));
    initCompiler(
        ImmutableMap.of(
            "Base.java",
            "package com.facebook.foo; public abstract class Base<T> {"
                + " public void take(T value, com.facebook.baz.Res extra) {} }",
            "Foo.java",
            "package com.facebook.foo; public class Foo extends Base<String> {"
                + " @Override public void take(String value, com.facebook.baz.Res extra) {} }"));
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testCompiler.setTaskListener(taskListenerFactory.newTaskListener(testCompiler.getJavacTask()));
    testCompiler.setAllowCompilationErrors(true);
    testCompiler.compile();
    assertBridgeFinding("com.facebook.baz.Res");
  }

  /** Compiles Foo with {@code -Werror}, running every phase, and returns the errors. */
  private String compileWerrorAgainstWarningClassFile(boolean validate) throws IOException {
    return compileWerrorAgainstWarningClassFile(
        validate, ImmutableMap.of("Foo.java", FOO_BRIDGING_BASE));
  }

  private String compileWerrorAgainstWarningClassFile(boolean validate, Map<String, String> sources)
      throws IOException {
    Path classes = compileToDeletedClassFile(WARNS_WHEN_READ);
    testCompiler.addClasspath(ImmutableList.of(classes));
    testCompiler.addCompilerOptions(ImmutableList.of("-Werror", "-Xlint:all"));
    testCompiler.setAllowCompilationErrors(true);
    initCompiler(sources);
    if (validate) {
      taskListenerFactory.setInheritedMemberTypesOnly(true);
      testCompiler.setTaskListener(
          taskListenerFactory.newTaskListener(testCompiler.getJavacTask()));
    }
    testCompiler.compile();
    return testCompiler.getErrorMessages().toString();
  }

  private static Path compileToDeletedClassFile(Map<String, String> files) throws IOException {
    Path sources = Files.createTempDirectory("gone-src");
    Path classes = Files.createTempDirectory("gone-classes");
    List<String> args = new ArrayList<>(List.of("-d", classes.toString()));
    for (Map.Entry<String, String> file : files.entrySet()) {
      Path path = sources.resolve(file.getKey());
      Files.createDirectories(path.getParent());
      Files.writeString(path, file.getValue());
      args.add(path.toString());
    }
    assertEquals(
        0, ToolProvider.getSystemJavaCompiler().run(null, null, null, args.toArray(new String[0])));
    Files.delete(classes.resolve("com/facebook/gone/Gone.class"));
    return classes;
  }

  private String compileAgainstDeletedClassFile(boolean validate, Map<String, String> files)
      throws IOException {
    testCompiler.addClasspath(ImmutableList.of(compileToDeletedClassFile(files)));
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testCompiler.setAllowCompilationErrors(true);
    String source =
        "package com.facebook.foo; public class Foo extends com.facebook.bar.Base<String> {"
            + " @Override public String get() { return \"\"; } }";
    if (validate) {
      compileWithValidation(source);
    } else {
      compile(ImmutableMap.of("Foo.java", source));
    }
    return testCompiler.getErrorMessages().toString();
  }

  private void assertSuperclassFinding(String expected) {
    List<String> findings = superclassFindings();
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 1, findings.size());
    assertTrue(
        findings.get(0),
        findings.get(0).contains("KOSABI_JASABI_SUPERCLASS_LOST_BRIDGES: " + expected));
  }

  private void assertNoSuperclassFindings() {
    assertEquals(
        testCompiler.getDiagnosticMessages().toString(),
        0,
        testCompiler.getDiagnosticMessages().stream()
            .filter(m -> m.contains("KOSABI_JASABI_SUPERCLASS_LOST_BRIDGES"))
            .count());
  }

  private List<String> superclassFindings() {
    return testCompiler.getErrorMessages().stream()
        .filter(m -> m.contains("KOSABI_JASABI_SUPERCLASS_LOST_BRIDGES"))
        .collect(Collectors.toList());
  }

  /**
   * {@code com.facebook.bar.Base implements Missing}, with no bridge for its covariant {@code get};
   * {@code kotlin} marks it as compiled by kotlinc.
   */
  private Path writeBaseWithoutBridge(boolean kotlin) throws IOException {
    ClassWriter writer = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
    writer.visit(
        Opcodes.V1_8,
        Opcodes.ACC_PUBLIC | Opcodes.ACC_ABSTRACT | Opcodes.ACC_SUPER,
        "com/facebook/bar/Base",
        null,
        "java/lang/Object",
        new String[] {"com/facebook/baz/Missing"});
    if (kotlin) {
      writer.visitAnnotation("Lkotlin/Metadata;", true).visitEnd();
    }
    MethodVisitor init = writer.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
    init.visitCode();
    init.visitVarInsn(Opcodes.ALOAD, 0);
    init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
    init.visitInsn(Opcodes.RETURN);
    init.visitMaxs(0, 0);
    init.visitEnd();
    MethodVisitor get =
        writer.visitMethod(Opcodes.ACC_PUBLIC, "get", "()Ljava/lang/String;", null, null);
    get.visitCode();
    get.visitLdcInsn("");
    get.visitInsn(Opcodes.ARETURN);
    get.visitMaxs(0, 0);
    get.visitEnd();
    writer.visitEnd();
    Path directory = Files.createTempDirectory("base-without-bridge");
    Path classFile = directory.resolve("com/facebook/bar/Base.class");
    Files.createDirectories(classFile.getParent());
    Files.write(classFile, writer.toByteArray());
    return directory;
  }

  private void compileFinalSubclassOfBaseWithoutBridge(Map<String, String> sources)
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public interface Missing { Object get(); }",
            "com/facebook/qux/MBase.java",
            "package com.facebook.qux; public class MBase { }",
            "com/facebook/qux/MSub.java",
            "package com.facebook.qux; public class MSub extends MBase { }",
            "com/facebook/qux/Narrow.java",
            "package com.facebook.qux; public interface Narrow { Object foo(); }"));
    testCompiler.addClasspath(ImmutableList.of(writeBaseWithoutBridge(false)));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/baz:baz");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(sources);
  }

  @Test
  public void testASuperclassLostBridgeOfAFinalClassIsReportedNextToItsExemptBridge()
      throws IOException {
    // `Foo`'s own bridge `foo()MBase` calls `Foo.foo()MSub` and is exempt; the bridge `get()Object`
    // that the class file of `Base` lacks is reported against `Base`.
    compileFinalSubclassOfBaseWithoutBridge(
        ImmutableMap.of(
            "Named.java",
            "package com.facebook.foo; public interface Named { com.facebook.qux.MBase foo(); }",
            "Foo.java",
            "package com.facebook.foo; public final class Foo extends com.facebook.bar.Base"
                + " implements Named { @Override public com.facebook.qux.MSub foo() { return null;"
                + " } }"));
    assertNoBridgeFindings();
    assertSuperclassFinding("com.facebook.bar.Base: com.facebook.baz.Missing");
  }

  @Test
  public void testASuperclassLostBridgeOfAFinalClassWithAMissingSupertypeIsReportedAsItsOwn()
      throws IOException {
    // With `Narrow` off the reduced classpath, the bridge `get()Object` that the class file of
    // `Base` lacks is part of `Foo`'s own finding.
    compileFinalSubclassOfBaseWithoutBridge(
        ImmutableMap.of(
            "Foo.java",
            "package com.facebook.foo; public final class Foo extends com.facebook.bar.Base"
                + " implements com.facebook.qux.Narrow { @Override public String foo() { return"
                + " \"\"; } }"));
    String finding = assertBridgeFinding("com.facebook.qux.Narrow");
    assertTrue(
        finding,
        finding.contains("Bridge methods: foo()java.lang.Object, get()java.lang.Object\n"));
  }

  @Test
  public void testAccessBridgesWithMissingSignatureTypeAreReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Session.java", "package com.facebook.baz; public class Session { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Base.java",
            "package com.facebook.foo; abstract class Base {"
                + " public void start(com.facebook.baz.Session session) {} }",
            "Foo.java",
            "package com.facebook.foo; public class Foo extends Base { }"));
    assertBridgeFinding("com.facebook.baz.Session");
  }

  @Test
  public void testUnrelatedMethodTypeOffReducedClasspathIsNotReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Result;",
                "public class Foo extends com.facebook.bar.Bar<String> {",
                "  @Override public String get() { return null; }",
                "  public void accept(Result r) {}",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsOfPrivateNestedClassAreNotReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Source.java",
            "package com.facebook.bar; public interface Source<T> { T next(); }"));
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo {",
                "  private static class Names implements com.facebook.bar.Source<String> {",
                "    @Override public String next() { return null; }",
                "  }",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  /** Compiles Foo, whose nested classes {@code lines} declare, with `Source` off the classpath. */
  private void compilePrivateNestedClassCase(String... lines) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Source.java",
            "package com.facebook.bar; public interface Source<T> { T next(); }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                ImmutableList.<String>builder()
                    .add("package com.facebook.foo;", "public class Foo {")
                    .add(lines)
                    .add("}")
                    .build()));
  }

  @Test
  public void testBridgeMethodsOfPrivateNestedClassAnAccessibleClassExtendsAreReported()
      throws IOException {
    // `Sub` inherits `next()Object` from `Names`, so a subclass of `Sub` compiled against a
    // source-only ABI whose `Names` lacks the bridge adds it itself.
    compilePrivateNestedClassCase(
        "  private static class Names implements com.facebook.bar.Source<String> {",
        "    @Override public String next() { return null; }",
        "  }",
        "  static class Sub extends Names {}");
    String note = assertBridgeFinding("com.facebook.bar.Source");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo.Names,"));
  }

  @Test
  public void testBridgeMethodsOfAClassAnAccessibleClassInheritsAsAMemberAreReported()
      throws IOException {
    // `Acc` inherits the member class `Names` from the private `Outer`, so code outside `Foo`
    // can extend `Foo.Acc.Names`.
    compilePrivateNestedClassCase(
        "  private static class Outer {",
        "    static class Names implements com.facebook.bar.Source<String> {",
        "      @Override public String next() { return null; }",
        "    }",
        "  }",
        "  static class Acc extends Outer {}");
    String note = assertBridgeFinding("com.facebook.bar.Source");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo.Outer.Names,"));
  }

  @Test
  public void testBridgeMethodsOfAPrivateMemberOfAnInheritedPrivateClassAreNotReported()
      throws IOException {
    // A private member class is not inherited, so `Acc` gives code outside `Foo` no way to reach
    // `Names`.
    compilePrivateNestedClassCase(
        "  private static class Outer {",
        "    private static class Names implements com.facebook.bar.Source<String> {",
        "      @Override public String next() { return null; }",
        "    }",
        "  }",
        "  static class Acc extends Outer {}");
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsOfAPrivateClassAnInheritedMemberClassExtendsAreReported()
      throws IOException {
    // `Exposed` inherits the member class `Member` from the private `Library`, so code outside
    // `Foo` can extend `Foo.Exposed.Member`, which inherits the bridge of the private `Bridge`.
    compilePrivateNestedClassCase(
        "  private static class Bridge implements com.facebook.bar.Source<String> {",
        "    @Override public String next() { return null; }",
        "  }",
        "  private static class Library {",
        "    static class Member extends Bridge {}",
        "  }",
        "  public static class Exposed extends Library {}");
    String note = assertBridgeFinding("com.facebook.bar.Source");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo.Bridge,"));
  }

  @Test
  public void testBridgeMethodsOfAMemberClassAPrivateMemberClassHidesAreNotReported()
      throws IOException {
    // `Exposed.Member` hides `Library.Member`, so `Foo.Exposed.Member` names the private class.
    compilePrivateNestedClassCase(
        "  private static class Library {",
        "    static class Member implements com.facebook.bar.Source<String> {",
        "      @Override public String next() { return null; }",
        "    }",
        "  }",
        "  public static class Exposed extends Library {",
        "    private static class Member {}",
        "  }");
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsOfAPrivateClassOnlyAFinalClassExtendsAreNotReported()
      throws IOException {
    // No class can extend the final `Sub`, so none copies the bridge it inherits from `Names`.
    compilePrivateNestedClassCase(
        "  private static class Names implements com.facebook.bar.Source<String> {",
        "    @Override public String next() { return null; }",
        "  }",
        "  static final class Sub extends Names {}");
    assertNoBridgeFindings();
  }

  @Test
  public void testAVisibilityBridgeOverAMissingPackagePrivateSuperclassIsReported()
      throws IOException {
    // javac gives the public `Foo` a bridge `stopTimeout()` for the public method it inherits from
    // the package-private `Sup`; source-only ABI generation, without `Sup`, does not.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/foo/Sup.java",
            "package com.facebook.foo; abstract class Sup { public void stopTimeout() {} }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation("package com.facebook.foo; public class Foo extends Sup { }");
    String note = assertBridgeFinding("com.facebook.foo.Sup");
    assertTrue(note, note.contains("Bridge methods: stopTimeout()void\n"));
  }

  @Test
  public void testAVisibilityBridgeOfAClassInAPrivateClassIsNotReported() throws IOException {
    // `Impl` is public, but code outside `Foo` cannot name the private `Holder`, nor subclass a
    // class that inherits from `Impl`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/foo/Sup.java",
            "package com.facebook.foo; abstract class Sup { public void stopTimeout() {} }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo {",
                "  private static class Holder {",
                "    public class Impl extends Sup {}",
                "  }",
                "}"));
    assertNoBridgeFindings();
  }

  @Test
  public void testAVisibilityBridgeOfAFinalClassOverAPrivateClassIsReported() throws IOException {
    // The public `Sub` gets the bridge `next()Object` for the method it inherits from the private
    // `Names` and loses it with `Source`; `Names` itself is not reported, since no class can
    // extend the final `Sub`.
    compilePrivateNestedClassCase(
        "  private static class Names implements com.facebook.bar.Source<String> {",
        "    @Override public String next() { return null; }",
        "  }",
        "  public static final class Sub extends Names {}");
    String note = assertBridgeFinding("com.facebook.bar.Source");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo.Sub,"));
  }

  /**
   * Supertypes, in libraries off the reduced classpath, of the classes in the tests of bridges no
   * consumer calls. The two package-private classes are in the package of the compiled class.
   */
  private static final ImmutableMap<String, String> NARROWED_SUPERTYPES =
      ImmutableMap.<String, String>builder()
          .put("com/facebook/bar/Base.java", "package com.facebook.bar; public class Base {}")
          .put(
              "com/facebook/bar/Sub.java",
              "package com.facebook.bar; public class Sub extends Base {}")
          .put(
              "com/facebook/bar/Iface.java",
              "package com.facebook.bar; public interface Iface { Base foo(); }")
          .put(
              "com/facebook/bar/AbstractBase.java",
              "package com.facebook.bar; public abstract class AbstractBase { public abstract Base"
                  + " make(); }")
          .put(
              "com/facebook/bar/Box.java",
              "package com.facebook.bar; public interface Box<T> { T get(); }")
          .put(
              "com/facebook/bar/Cmp.java",
              "package com.facebook.bar; public interface Cmp<T> { int cmp(T other); }")
          .put(
              "com/facebook/bar/A.java",
              "package com.facebook.bar; public interface A { Object name(); }")
          .put(
              "com/facebook/bar/B.java",
              "package com.facebook.bar; public interface B { CharSequence name(); }")
          .put(
              "com/facebook/bar/WithDefault.java",
              "package com.facebook.bar; public interface WithDefault { default Base value() {"
                  + " return null; } }")
          .put(
              "com/facebook/bar/Conv.java",
              "package com.facebook.bar; public interface Conv<T> { Object convert(T t); }")
          .put(
              "com/facebook/bar/Labeled.java",
              "package com.facebook.bar; public interface Labeled { Base label(); }")
          .put(
              "com/facebook/bar/TreeModel.java",
              "package com.facebook.bar; public interface TreeModel { int getTypeTag(); }")
          .put(
              "com/facebook/bar/TreeBase.java",
              "package com.facebook.bar; public abstract class TreeBase implements TreeModel {"
                  + " public final int getTypeTag() { return 0; } }")
          .put(
              "com/facebook/bar/BarTree.java",
              "package com.facebook.bar; public interface BarTree extends TreeModel { String"
                  + " getName(); }")
          .put(
              "com/facebook/bar/FooTree.java",
              "package com.facebook.bar; public interface FooTree extends TreeModel { BarTree"
                  + " getBar(); }")
          .put(
              "com/facebook/bar/PublicBase.java",
              "package com.facebook.bar; public class PublicBase { public Sub foo() { return null;"
                  + " } }")
          .put(
              "com/facebook/avail/PublicBaseOnPath.java",
              "package com.facebook.avail; public class PublicBaseOnPath { public"
                  + " com.facebook.bar.Sub foo() { return null; } }")
          .put(
              "com/facebook/avail/PubGen.java",
              "package com.facebook.avail; public class PubGen<T> { public T get() { return null; }"
                  + " }")
          .put(
              "com/facebook/foo/PackageBase.java",
              "package com.facebook.foo; abstract class PackageBase implements"
                  + " com.facebook.bar.Iface { public com.facebook.bar.Sub foo() { return null; }"
                  + " }")
          .put(
              "com/facebook/foo/PackageBase2.java",
              "package com.facebook.foo; abstract class PackageBase2 { public com.facebook.bar.Sub"
                  + " foo() { return null; } }")
          .build();

  private void compileNarrowingCase(String... lines) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(NARROWED_SUPERTYPES);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(Joiner.on('\n').join(lines));
  }

  /**
   * Compiles {@code Foo.java} beside a source interface {@code Named} whose method names {@code
   * com.facebook.bar.Base}, off the reduced classpath, with every supertype of {@code Foo} on it.
   */
  private void compileNamedCase(String namedMethod, String... fooLines) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(NARROWED_SUPERTYPES);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/avail:avail");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Named.java",
            "package com.facebook.foo; public interface Named { " + namedMethod + " }",
            "Foo.java",
            Joiner.on('\n').join(fooLines)));
  }

  /** Asserts that the only bridge finding is the own finding of {@code type}, and returns it. */
  private String assertOwnBridgeFinding(String type) {
    List<String> findings = bridgeFindings();
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 1, findings.size());
    String finding = findings.get(0);
    assertTrue(finding, finding.contains("bridge methods of " + type + ","));
    return finding;
  }

  @Test
  public void testAFinalClassThatOnlyNarrowsTheReturnOfAnInterfaceMethodIsNotReported()
      throws IOException {
    // Its only bridge, `foo()Base`, calls `Foo.foo()Sub`. No class extends `Foo`, and its
    // consumers call `foo()Sub` or `Iface.foo()Base`, never the bridge.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "import com.facebook.bar.Sub;",
        "public final class Foo implements com.facebook.bar.Iface {",
        "  @Override public Sub foo() { return null; }",
        "}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalClassThatOnlyNarrowsTheReturnOfAnAbstractMethodIsNotReported()
      throws IOException {
    compileNarrowingCase(
        "package com.facebook.foo;",
        "import com.facebook.bar.Sub;",
        "public final class Foo extends com.facebook.bar.AbstractBase {",
        "  @Override public Sub make() { return null; }",
        "}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalClassThatOnlyNarrowsATypeVariableReturnIsNotReported() throws IOException {
    // The bridge `get()Object` has the parameters of `Foo.get()String`.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public final class Foo implements com.facebook.bar.Box<String> {",
        "  @Override public String get() { return null; }",
        "}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalClassThatNarrowsTheReturnsOfTwoSupertypesIsNotReported()
      throws IOException {
    // Two bridges, `name()Object` and `name()CharSequence`, both call `Foo.name()String`.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public final class Foo implements com.facebook.bar.A, com.facebook.bar.B {",
        "  @Override public String name() { return null; }",
        "}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalClassThatNarrowsTheReturnOfADefaultMethodIsNotReported()
      throws IOException {
    compileNarrowingCase(
        "package com.facebook.foo;",
        "import com.facebook.bar.Sub;",
        "public final class Foo implements com.facebook.bar.WithDefault {",
        "  @Override public Sub value() { return null; }",
        "}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalTreeModelIsNotReported() throws IOException {
    // The shape of a generated GraphQL tree model: a getter returns the concrete tree model of a
    // field whose interface declares the field's interface type.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public final class Foo extends com.facebook.bar.TreeBase",
        "    implements com.facebook.bar.FooTree {",
        "  @Override public final Bar getBar() { return null; }",
        "}",
        "final class Bar extends com.facebook.bar.TreeBase implements com.facebook.bar.BarTree {",
        "  @Override public final String getName() { return null; }",
        "}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalClassWhoseBridgeCallsAMethodOfAPublicSuperclassIsNotReported()
      throws IOException {
    // The bridge `foo()Base` calls `foo()Sub`, which the public `PublicBaseOnPath` declares; the
    // bridged `Named.foo()` names `Base`, off the reduced classpath.
    compileNamedCase(
        "com.facebook.bar.Base foo();",
        "package com.facebook.foo;",
        "public final class Foo extends com.facebook.avail.PublicBaseOnPath implements Named {}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalClassThatNarrowsTheReturnOfAGenericSuperclassMethodIsNotReported()
      throws IOException {
    // The bridge `get()Base` calls `PubGen.get()Object`, so it returns a narrower type than the
    // method it calls.
    compileNamedCase(
        "com.facebook.bar.Base get();",
        "package com.facebook.foo;",
        "public final class Foo extends com.facebook.avail.PubGen<com.facebook.bar.Sub>",
        "    implements Named {}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAFinalClassWithAMissingSupertypeAndABridgeToAnInheritedMethodIsReported()
      throws IOException {
    // With `Iface` and `PublicBase` off the reduced classpath, the bridge to the inherited
    // `foo()Sub` could be one a superclass's class file lacks.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public final class Foo extends com.facebook.bar.PublicBase",
        "    implements com.facebook.bar.Iface {}");
    String finding = assertOwnBridgeFinding("com.facebook.foo.Foo");
    assertTrue(finding, finding.contains("Bridge methods: foo()com.facebook.bar.Base\n"));
  }

  @Test
  public void testAClassThatOnlyNarrowsReturnsButIsNotFinalIsReported() throws IOException {
    // A subclass compiled against a source-only ABI without `foo()Base` writes its own copy.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "import com.facebook.bar.Sub;",
        "public class Foo implements com.facebook.bar.Iface {",
        "  @Override public Sub foo() { return null; }",
        "}");
    String finding = assertBridgeFinding("com.facebook.bar.Iface");
    assertTrue(finding, finding.contains("Bridge methods: foo()com.facebook.bar.Base\n"));
  }

  @Test
  public void testARecordThatOnlyNarrowsAReturnIsReported() throws IOException {
    // javac reads a record pattern's component through the first method with the component's
    // name and no parameters, the bridge `label()Base` included.
    assertTrue(
        "the record test needs a test JVM with records (16 or later): " + Runtime.version(),
        Runtime.version().feature() >= 16);
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public record Foo(com.facebook.bar.Sub label) implements com.facebook.bar.Labeled {}");
    assertOwnBridgeFinding("com.facebook.foo.Foo");
  }

  @Test
  public void testAnInterfaceThatOnlyNarrowsAReturnIsReported() throws IOException {
    compileNarrowingCase(
        "package com.facebook.foo;",
        "import com.facebook.bar.Sub;",
        "public interface Foo extends com.facebook.bar.Iface {",
        "  @Override default Sub foo() { return null; }",
        "}");
    assertOwnBridgeFinding("com.facebook.foo.Foo");
  }

  @Test
  public void testAFinalClassWithAnAccessBridgeIsReported() throws IOException {
    // The public `Foo` gets the access bridge `foo()Sub` for the public method it inherits from the
    // package-private `PackageBase`, and its consumers call it.
    compileNarrowingCase(
        "package com.facebook.foo;", "public final class Foo extends PackageBase {}");
    String finding = assertOwnBridgeFinding("com.facebook.foo.Foo");
    assertTrue(finding, finding.contains("Bridge methods: foo()com.facebook.bar.Sub\n"));
  }

  @Test
  public void testAFinalClassWithAnAccessBridgeNextToANarrowingBridgeIsReported()
      throws IOException {
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public final class Foo extends PackageBase2 implements com.facebook.bar.Iface {}");
    String finding = assertOwnBridgeFinding("com.facebook.foo.Foo");
    assertTrue(
        finding,
        finding.contains(
            "Bridge methods: foo()com.facebook.bar.Base, foo()com.facebook.bar.Sub\n"));
  }

  @Test
  public void testAFinalClassWhoseBridgeCallsAMethodOfAPackagePrivateClassIsReported()
      throws IOException {
    // The package-private `Foo` gets no access bridge, so its only bridge, `foo()Base`, narrows a
    // return; but the method it calls is declared in the package-private `PackageBase2`.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "final class Foo extends PackageBase2 implements com.facebook.bar.Iface {}");
    String finding = assertOwnBridgeFinding("com.facebook.foo.Foo");
    assertTrue(finding, finding.contains("Bridge methods: foo()com.facebook.bar.Base\n"));
  }

  @Test
  public void testAFinalClassWithABridgeThatChangesParametersIsReported() throws IOException {
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public final class Foo implements com.facebook.bar.Cmp<Foo> {",
        "  @Override public int cmp(Foo other) { return 0; }",
        "}");
    String finding = assertBridgeFinding("com.facebook.bar.Cmp");
    assertTrue(finding, finding.contains("Bridge methods: cmp(java.lang.Object)int\n"));
  }

  @Test
  public void testAFinalClassWithABridgeThatChangesAParameterAndNarrowsTheReturnIsReported()
      throws IOException {
    // The bridge `convert(Object)Object` calls `Foo.convert(String)String`.
    compileNarrowingCase(
        "package com.facebook.foo;",
        "public final class Foo implements com.facebook.bar.Conv<String> {",
        "  @Override public String convert(String s) { return s; }",
        "}");
    String finding = assertBridgeFinding("com.facebook.bar.Conv");
    assertTrue(
        finding, finding.contains("Bridge methods: convert(java.lang.Object)java.lang.Object\n"));
  }

  @Test
  public void testAFinalClassWithANarrowingAndAParameterChangingBridgeIsReported()
      throws IOException {
    compileNarrowingCase(
        "package com.facebook.foo;",
        "import com.facebook.bar.Sub;",
        "public final class Foo implements com.facebook.bar.Iface, com.facebook.bar.Cmp<Foo> {",
        "  @Override public Sub foo() { return null; }",
        "  @Override public int cmp(Foo other) { return 0; }",
        "}");
    String finding = assertOwnBridgeFinding("com.facebook.foo.Foo");
    assertTrue(
        finding,
        finding.contains("Bridge methods: cmp(java.lang.Object)int, foo()com.facebook.bar.Base\n"));
  }

  @Test
  public void testBridgeMethodFindingIsAnErrorForSourceOnlyAbi() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends com.facebook.bar.Bar<String> {",
                "  @Override public String get() { return null; }",
                "}"));
    assertTrue(
        testCompiler.getDiagnosticMessages().toString(),
        testCompiler.getDiagnosticMessages().stream().noneMatch(m -> m.contains("warning:")));
    String finding = assertBridgeFinding("com.facebook.bar.Bar");
    assertTrue(
        finding,
        finding.contains("error: Source-only ABI generation cannot compute bridge methods"));
  }

  @Test
  public void testBridgeMethodFindingIsAWarningWhenMigratingToSourceOnlyAbi() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    taskListenerFactory.setMessageKind(Diagnostic.Kind.WARNING);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    compileWithValidation(
        "package com.facebook.foo; public class Foo extends com.facebook.bar.Bar<String> {"
            + " @Override public String get() { return null; } }");
    assertNoErrors();
    List<String> warnings =
        testCompiler.getDiagnosticMessages().stream()
            .filter(
                m ->
                    m.contains("warning: Source-only ABI generation cannot compute bridge methods"))
            .collect(Collectors.toList());
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 1, warnings.size());
    assertTrue(
        warnings.get(0),
        warnings.get(0).contains("KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testBridgeMethodsOfClassFromNonAbiProcessorAreNotReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.addProcessor(
        new SourceGenerator("com.facebook.foo.Foo$$PropsSetter", PROPS_SETTER_WITH_BRIDGE), true);
    compileWithValidation("package com.facebook.foo; public class Foo { }");

    assertEquals(
        ImmutableSet.of("com.facebook.foo.Foo$$PropsSetter"),
        testCompiler.getTypesFromNonAbiProcessors());
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsOfClassFromAbiAffectingProcessorAreReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.addProcessor(
        new SourceGenerator("com.facebook.foo.Foo$$PropsSetter", PROPS_SETTER_WITH_BRIDGE), false);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation("package com.facebook.foo; public class Foo { }");

    assertEquals(ImmutableSet.of(), testCompiler.getTypesFromNonAbiProcessors());
    String note = assertBridgeFinding("com.facebook.bar.Bar");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo$$PropsSetter,"));
    assertTrue(note, note.contains("Bridge methods: get()java.lang.Object"));
  }

  @Test
  public void testBridgeMethodsOfClassNestedInClassFromNonAbiProcessorAreNotReported()
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.addProcessor(
        new SourceGenerator(
            "com.facebook.foo.Foo$$PropsSetter",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Foo$$PropsSetter {",
                    "  public static class Holder extends com.facebook.bar.Bar<String> {",
                    "    @Override public String get() { return null; }",
                    "  }",
                    "}")),
        true);
    compileWithValidation("package com.facebook.foo; public class Foo { }");

    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsOfClassFromNonAbiKspOutputAreNotReported() throws IOException {
    // KSP output when every KSP processor of the target does not affect the ABI: source-only ABI
    // generation does not run those processors, so no source-only ABI contains the class.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.recordTypesFromNonAbiGeneratedSources(
        ImmutableSet.of("com.facebook.foo.Foo$$PropsSetter"));
    compileWithValidation(ImmutableMap.of("Foo$$PropsSetter.java", PROPS_SETTER_WITH_BRIDGE));

    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testBridgeMethodsOfClassFromAbiAffectingKspOutputAreReported() throws IOException {
    // The React Native props processor affects the ABI: source-only ABI generation runs it, so its
    // `$$PropsSetter` classes are in the source-only ABI and lose bridges there. Its KSP output,
    // alone or beside processors that do not affect the ABI, is not recorded.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(ImmutableMap.of("Foo$$PropsSetter.java", PROPS_SETTER_WITH_BRIDGE));

    String note = assertBridgeFinding("com.facebook.bar.Bar");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo$$PropsSetter,"));
  }

  @Test
  public void testParameterBridgeWithOnlyTheOverridingReturnTypeMissingIsNotReported()
      throws IOException {
    // The bridge `apply(Object)Object` exists because the parameter erases differently. Its
    // descriptor is the overridden method's erasure, so source-only ABI generation emits it
    // although the overriding method's return type is missing.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Mapper.java",
            "package com.facebook.bar; public abstract class Mapper<T> {"
                + " public abstract Object apply(T input); }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Result;",
                "public class Foo extends com.facebook.bar.Mapper<String> {",
                "  @Override public Result apply(String input) { return null; }",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testCovariantReturnBridgeWithMissingOverridingReturnTypeIsNotReported()
      throws IOException {
    // The bridge `make()Object` has the overridden method's descriptor, and source-only ABI
    // generation emits it although the overriding return type is missing, as for
    // `FbPipelineDraweeController.getCachedImage()Object`, whose `CloseableReference` return type
    // is
    // off the reduced classpath.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Factory.java",
            "package com.facebook.bar; public abstract class Factory {"
                + " public abstract Object make(); }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Result;",
                "public class Foo extends com.facebook.bar.Factory {",
                "  @Override public Result make() { return null; }",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testParameterBridgeWithMissingReturnAndTypeArgumentParameterIsNotReported()
      throws IOException {
    // The bridge `apply(Object)Object` has the descriptor of `Mapper.apply`, and no other `apply`
    // with one parameter can be taken for the implementation.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Mapper.java",
            "package com.facebook.bar; public abstract class Mapper<T> {"
                + " public abstract Object apply(T input); }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Result;",
                "public class Foo extends com.facebook.bar.Mapper<Result> {",
                "  @Override public Result apply(Result input) { return null; }",
                "}"));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  /**
   * Classpath for the overload tests: `com.facebook.bar` is on the reduced classpath, while
   * `com.facebook.baz`, `com.facebook.listener` and `com.facebook.qux` are off it.
   */
  private static final ImmutableMap<String, String> OVERLOAD_CLASSPATH =
      ImmutableMap.<String, String>builder()
          .put(
              "com/facebook/bar/Editor.java",
              "package com.facebook.bar; public interface Editor {"
                  + " Editor set(int id, boolean value); }")
          .put(
              "com/facebook/bar/ArrayEditor.java",
              "package com.facebook.bar; public interface ArrayEditor {"
                  + " ArrayEditor put(int id, boolean[] values); }")
          .put(
              "com/facebook/bar/CallerEditor.java",
              "package com.facebook.bar; public interface CallerEditor {"
                  + " CallerEditor set(int id, com.facebook.baz.Caller caller); }")
          .put(
              "com/facebook/bar/PairEditor.java",
              "package com.facebook.bar; public interface PairEditor {"
                  + " PairEditor put(com.facebook.baz.Caller caller, boolean value); }")
          .put(
              "com/facebook/bar/SimpleBuilder.java",
              "package com.facebook.bar; public interface SimpleBuilder {"
                  + " SimpleBuilder ctx(Object context); }")
          .put(
              "com/facebook/bar/Builder.java",
              "package com.facebook.bar; public abstract class Builder<B extends Builder<B, R>, R>"
                  + " implements SimpleBuilder { public B ctx(Object context) { return null; }"
                  + " public Object fetch(R request) { return null; } }")
          .put(
              "com/facebook/bar/SiblingBase.java",
              "package com.facebook.bar; public abstract class SiblingBase {"
                  + " public SiblingBase ctx(Object context) { return this; }"
                  + " public SiblingBase ctx(com.facebook.baz.Caller caller) { return this; } }")
          .put("com/facebook/baz/Caller.java", "package com.facebook.baz; public class Caller { }")
          .put(
              "com/facebook/baz/Failure.java",
              "package com.facebook.baz; public class Failure extends Exception { }")
          .put(
              "com/facebook/listener/Listener.java",
              "package com.facebook.listener; public interface Listener { }")
          .put(
              "com/facebook/baz/TriState.java",
              "package com.facebook.baz; public enum TriState { YES, NO }")
          .put(
              "com/facebook/qux/Request.java", "package com.facebook.qux; public class Request { }")
          .build();

  private void compileWithOverloads(String... lines) throws IOException {
    compileWithOverloads(ImmutableMap.of("Foo.java", Joiner.on('\n').join(lines)));
  }

  private void compileWithOverloads(Map<String, String> sources) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(OVERLOAD_CLASSPATH);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(sources);
  }

  private static String[] editorWith(String... members) {
    List<String> lines = new ArrayList<>();
    lines.add("package com.facebook.foo;");
    lines.add("import com.facebook.baz.Caller;");
    lines.add("public abstract class Foo implements com.facebook.bar.Editor {");
    for (String member : members) {
      lines.add("  " + member);
    }
    lines.add("}");
    return lines.toArray(new String[0]);
  }

  private static final String SET_OVERRIDE =
      "@Override public Foo set(int id, boolean value) { return this; }";

  @Test
  public void testOverloadAfterTheOverrideDecidesItsBridges() throws IOException {
    // On the reduced classpath the overload naming `Caller` matches `ctx(Object)`, so source-only
    // ABI generation finds no implementation for either `ctx` bridge. Only `Caller`'s provider
    // restores them; `fetch(Object)` keeps its bridge, as no other `fetch` can be taken for its
    // implementation.
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        "package com.facebook.foo;",
        "import com.facebook.baz.Caller;",
        "import com.facebook.qux.Request;",
        "public class Foo extends com.facebook.bar.Builder<Foo, Request> {",
        "  @Override public Foo ctx(Object context) { return this; }",
        "  public Foo ctx(Caller caller) { return this; }",
        "  @Override public Object fetch(Request request) { return null; }",
        "}");
    String note = assertBridgeFinding("com.facebook.baz.Caller");
    assertTrue(
        note,
        note.contains(
            "Bridge methods: ctx(java.lang.Object)com.facebook.bar.Builder,"
                + " ctx(java.lang.Object)com.facebook.bar.SimpleBuilder\n"));
  }

  @Test
  public void testAnInheritedImplementationTakenAwayByAnOverloadOfTheClassIsReported()
      throws IOException {
    // `Leaf` gets the bridge `get(int)Object` to `Mid.get`. While `Caller` is missing,
    // `Leaf.get(Caller)` matches `Mid.get(int)` and hides it, so the bridge has no implementation.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Api.java",
            "package com.facebook.bar; public interface Api { Object get(int id); }",
            "com/facebook/baz/Caller.java",
            "package com.facebook.baz; public class Caller { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Mid.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Mid {",
                    "  public String get(int id) { return null; }",
                    "}"),
            "Leaf.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Leaf extends Mid implements com.facebook.bar.Api {",
                    "  public String get(com.facebook.baz.Caller c) { return null; }",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.Caller");
    assertTrue(note, note.contains("get(int)java.lang.Object"));
  }

  @Test
  public void testAnInheritedImplementationBesideAnOverloadThatDoesNotMatchIsNotReported()
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Api.java",
            "package com.facebook.bar; public interface Api { Object get(int id); }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        ImmutableMap.of(
            "Mid.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Mid {",
                    "  public String get(int id) { return null; }",
                    "}"),
            "Leaf.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Leaf extends Mid implements com.facebook.bar.Api {",
                    "  public String get(String s) { return null; }",
                    "}")));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testAnAccessBridgeTakenAwayByAnOverloadNamingAMissingClassIsReported()
      throws IOException {
    // javac gives the public `Foo` the access bridge `set(int)void` for the public method of its
    // package-private superclass. While `Caller` is missing, `Foo.set(Caller)` matches that method
    // and hides it.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Caller.java", "package com.facebook.baz; public class Caller { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Base.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "abstract class Base {",
                    "  public void set(int id) {}",
                    "}"),
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Foo extends Base {",
                    "  public void set(com.facebook.baz.Caller c) {}",
                    "}")));
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testAPublicSuperclassNeedsNoAccessBridgeAndIsNotReported() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Caller.java", "package com.facebook.baz; public class Caller { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Base.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public abstract class Base {",
                    "  public void set(int id) {}",
                    "}"),
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Foo extends Base {",
                    "  public void set(com.facebook.baz.Caller c) {}",
                    "}")));
    assertNoBridgeFindings();
  }

  @Test
  public void testAnEarlierNonStaticOverloadOfATypeArgumentImplementationIsReported()
      throws IOException {
    // While `Ctx` and `Missing` are missing, `put(Ctx, int)` and the implementation
    // `put(Missing, int)` match, javac enters both, and each overrides the other. With `Missing`
    // present javac drops the implementation and `put(Ctx, int)` stands in for it, so `Missing`
    // alone restores the bridge.
    compileTypeArgumentSources(
        ImmutableMap.of(
            "Foo.java",
            "package com.facebook.foo; public class Foo implements"
                + " com.facebook.bar.S2<com.facebook.baz.Missing> { public void"
                + " put(com.facebook.baz.Ctx c, int i) {} @Override public void"
                + " put(com.facebook.baz.Missing m, int i) {} }"));
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAStaticMethodOfTheClassThatHidesTheBridgedMethodIsReported() throws IOException {
    // While `Ctx` is missing, the static `post(Ctx)` of `Foo` matches `Task.post` and hides it.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Task.java",
            "package com.facebook.bar; public abstract class Task<R> { public void post(R r) {} }",
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public class Missing { }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public abstract class Foo extends com.facebook.bar.Task<com.facebook.baz.Missing>"
                    + " {",
                "  public static void post(com.facebook.baz.Ctx c) {}",
                "  @Override public void post(com.facebook.baz.Missing m) {}",
                "}"));
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testALaterOverloadErroneousOnlyThroughItsReturnTypeIsReported() throws IOException {
    // `Ret put(String, int)` names a missing class only in its return type, so javac enters it
    // too; it matches the implementation `put(Missing, int)` while `Missing` is missing.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Base.java",
            "package com.facebook.bar; public class Base { public Object"
                + " put(com.facebook.baz.Missing m, int i) { return null; } }",
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public class Missing { }",
            "com/facebook/baz/Ret.java",
            "package com.facebook.baz; public class Ret { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends com.facebook.bar.Base {",
                "  @Override public String put(com.facebook.baz.Missing m, int i) { return null; }",
                "  public com.facebook.baz.Ret put(String s, int i) { return null; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnInheritedImplementationAClassFileSuperclassSuppliesIsNotReported()
      throws IOException {
    // `Mid` is a class file: source-only ABI generation finds `Mid.get(int)` again
    // (ElementsExtendedImpl.findHiddenImplementation), so `Leaf` keeps the bridge.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Api.java",
            "package com.facebook.bar; public interface Api { Object get(int id); }",
            "com/facebook/bar/Mid.java",
            "package com.facebook.bar; public class Mid { public String get(int id) { return null;"
                + " } }",
            "com/facebook/baz/Caller.java",
            "package com.facebook.baz; public class Caller { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Leaf extends com.facebook.bar.Mid implements com.facebook.bar.Api {",
                "  public String get(com.facebook.baz.Caller c) { return null; }",
                "}"));
    assertNoBridgeFindings();
  }

  @Test
  public void testAnArrayOverloadOfAnInheritedTypeArgumentImplementationStandsInForIt()
      throws IOException {
    // While `Result` is missing, `Leaf.post(String[])` matches `Mid.post(Result)`, the
    // implementation of `Sink.post`, and hides it; source-only ABI generation takes it as the
    // implementation (ElementsExtendedImpl.standsInForDroppedOverload) and keeps the bridge.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Sink.java",
            "package com.facebook.bar; public interface Sink<T> { void post(T t); }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Mid.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Mid {",
                    "  public void post(com.facebook.baz.Result r) {}",
                    "}"),
            "Leaf.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Leaf extends Mid",
                    "    implements com.facebook.bar.Sink<com.facebook.baz.Result> {",
                    "  public void post(String[] s) {}",
                    "}")));
    assertNoBridgeFindings();
  }

  @Test
  public void testAPublicOverloadOfAPackagePrivateSourceSuperclassIsReported() throws IOException {
    // `Foo` gets an access bridge for `Base.set(Long)`; while `Missing` is missing,
    // `Foo.set(Missing)`
    // matches it and hides it.
    compileTypeArgumentCase(
        "Base.java",
        "class Base { public void set(Long v) {} }",
        "Foo.java",
        "public class Foo extends Base implements com.facebook.bar.Setter<com.facebook.baz.Missing>"
            + " { public void set(com.facebook.baz.Missing r) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testALaterRawOverloadOfAnImplementationIsReported() throws IOException {
    // `set(Ctx, List)` names a missing class, so javac enters it after `set(int, List<String>)`;
    // its raw `List` makes it a subsignature of the implementation, and the two match.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Editor2.java",
            "package com.facebook.bar; public interface Editor2 { Object set(int id,"
                + " java.util.List<String> values); }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo implements com.facebook.bar.Editor2 {",
                "  @Override public String set(int id, java.util.List<String> values) { return"
                    + " null; }",
                "  public String set(com.facebook.baz.Ctx c, java.util.List values) { return null;"
                    + " }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAStaticMethodOfTheClassThatHidesAnInheritedImplementationIsReported()
      throws IOException {
    // While `Ctx` is missing, the static `put(Ctx, int)` of `Foo` matches the inherited
    // implementation `O.put(Missing, int)` and hides it.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, int i) {} }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " public static void put(com.facebook.baz.Ctx c, int i) {} }");
    assertBridgeFinding("com.facebook.baz.Ctx, com.facebook.baz.Missing");
  }

  @Test
  public void testMethodsOfAClassThatHideAnInheritedTypeArgumentImplementationAreReported()
      throws IOException {
    // While `Result` is missing, `Leaf.post(String)` and the static `Leaf.post(int)` match
    // `Mid.post(Result)`, the implementation of `Sink.post`, and hide it; neither stands in for it.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Sink.java",
            "package com.facebook.bar; public interface Sink<T> { void post(T t); }",
            "com/facebook/baz/Result.java",
            "package com.facebook.baz; public class Result { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Mid.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Mid {",
                    "  public void post(com.facebook.baz.Result r) {}",
                    "}"),
            "Leaf.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Leaf extends Mid",
                    "    implements com.facebook.bar.Sink<com.facebook.baz.Result> {",
                    "  public void post(String s) {}",
                    "  public static void post(int i) {}",
                    "}")));
    assertBridgeFinding("com.facebook.baz.Result");
  }

  @Test
  public void testAClassFileMethodWithTheBridgedSignatureDoesNotKeepTheBridge() throws IOException {
    // While `Caller` is missing, the later `get(Caller)` takes `Leaf.get(int)` away. Source-only
    // ABI generation then finds `Mid.get(int)`, whose erased signature is the bridged method's, so
    // it writes no bridge `get(int)Object` into `Leaf`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Api.java",
            "package com.facebook.bar; public interface Api { Object get(int id); }",
            "com/facebook/bar/Mid.java",
            "package com.facebook.bar; public class Mid { public Object get(int id) { return null;"
                + " } }",
            "com/facebook/baz/Caller.java",
            "package com.facebook.baz; public class Caller { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Leaf.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Leaf extends com.facebook.bar.Mid implements com.facebook.bar.Api"
                        + " {",
                    "  @Override public String get(int id) { return null; }",
                    "  public String get(com.facebook.baz.Caller c) { return null; }",
                    "}")));
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testAKotlinReturnTypePairKeepsTheBridgeToItsLaterMethod() throws IOException {
    // `Attached` declares `CharSequence container()` and then `final String container()`, as
    // kotlinc writes an override next to a property getter, and javac enters both from the class
    // file. javac takes the later one as the implementation of `container()CharSequence` and gives
    // each subclass the bridge `container()CharSequence` to it. Source-only ABI generation writes
    // the same bridge: `Attached` declares that descriptor, so it carries no bridge with it.
    assertAReturnTypePairKeepsTheBridge(true);
  }

  @Test
  public void testAReturnTypePairOfAnotherCompilerKeepsTheBridgeToItsLaterMethod()
      throws IOException {
    // The same pair in a class file kotlinc did not write: the bridge is the subclass's own, not
    // one that `Attached` lost.
    assertAReturnTypePairKeepsTheBridge(false);
  }

  private void assertAReturnTypePairKeepsTheBridge(boolean kotlin) throws IOException {
    testCompiler.addClasspath(ImmutableList.of(writeReturnTypePairBanners(true, kotlin, "bar")));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    assertEquals(
        ImmutableSet.of("com.facebook.foo.Async", "com.facebook.foo.Plain"),
        compileThroughJavacWithBridgeChecks(returnTypePairSubclasses("bar")));
    assertEquals(
        testCompiler.getDiagnosticMessages().toString(), 0, testCompiler.getErrorMessages().size());
    assertNoBridgeFindings();
    assertNoSuperclassFindings();
  }

  @Test
  public void testAKotlinReturnTypePairKeepsTheBridgeWhenChecked() throws IOException {
    // The same classes, entered only: the check computes each class's bridges itself.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testCompiler.addClasspath(ImmutableList.of(writeReturnTypePairBanners(true, true, "bar")));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(returnTypePairSubclasses("bar"));
    assertNoErrors();
    assertNoBridgeFindings();
    assertNoSuperclassFindings();
  }

  @Test
  public void testAReturnTypePairWithTheNarrowerMethodFirstGivesNoBridge() throws IOException {
    // With `final String container()` first, javac takes `container()CharSequence` itself as the
    // implementation and gives no subclass a bridge.
    testCompiler.addClasspath(ImmutableList.of(writeReturnTypePairBanners(false, true, "bar")));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    assertEquals(
        ImmutableSet.of(), compileThroughJavacWithBridgeChecks(returnTypePairSubclasses("bar")));
    assertNoBridgeFindings();
    assertNoSuperclassFindings();
  }

  @Test
  public void testAReturnTypePairUnderAMissingSupertypeIsStillReported() throws IOException {
    // With `AsyncBanner` off the reduced classpath, every bridge of `Async` is lost; `Plain` keeps
    // its bridge.
    testCompiler.addClasspath(ImmutableList.of(writeReturnTypePairBanners(true, true, "baz")));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    assertEquals(
        ImmutableSet.of("com.facebook.foo.Async", "com.facebook.foo.Plain"),
        compileThroughJavacWithBridgeChecks(returnTypePairSubclasses("baz")));
    String finding = assertBridgeFinding("com.facebook.baz.AsyncBanner");
    assertTrue(finding, finding.contains("bridge methods of com.facebook.foo.Async,"));
    assertTrue(finding, finding.contains("Bridge methods: container()java.lang.CharSequence"));
  }

  /** {@code Async} and {@code Plain}, subclasses of {@code Attached}; {@code Async} is async. */
  private static ImmutableMap<String, String> returnTypePairSubclasses(String interfacePackage) {
    return ImmutableMap.of(
        "Async.java",
        "package com.facebook.foo; public class Async extends com.facebook.bar.Attached"
            + " implements com.facebook."
            + interfacePackage
            + ".AsyncBanner<String> { }",
        "Plain.java",
        "package com.facebook.foo; public class Plain extends com.facebook.bar.Attached { }");
  }

  /**
   * {@code com.facebook.bar.Banner}, declaring {@code abstract CharSequence container()}; its
   * subclass {@code Attached}, declaring {@code CharSequence container()} and {@code final String
   * container()}, the wider one first when {@code wideFirst}, with {@code kotlin.Metadata} when
   * {@code kotlin}; and the interface {@code AsyncBanner<T>} in {@code
   * com.facebook.<interfacePackage>}, declaring {@code CharSequence container()}.
   */
  private static Path writeReturnTypePairBanners(
      boolean wideFirst, boolean kotlin, String interfacePackage) throws IOException {
    Path directory = Files.createTempDirectory("return-type-pair");
    ClassWriter banner = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
    banner.visit(
        Opcodes.V1_8,
        Opcodes.ACC_PUBLIC | Opcodes.ACC_ABSTRACT | Opcodes.ACC_SUPER,
        "com/facebook/bar/Banner",
        null,
        "java/lang/Object",
        null);
    writeConstructor(banner, "java/lang/Object");
    banner
        .visitMethod(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_ABSTRACT,
            "container",
            "()Ljava/lang/CharSequence;",
            null,
            null)
        .visitEnd();
    writeClassFile(directory, "com/facebook/bar/Banner", banner);

    ClassWriter attached = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
    attached.visit(
        Opcodes.V1_8,
        Opcodes.ACC_PUBLIC | Opcodes.ACC_ABSTRACT | Opcodes.ACC_SUPER,
        "com/facebook/bar/Attached",
        null,
        "com/facebook/bar/Banner",
        null);
    if (kotlin) {
      attached.visitAnnotation("Lkotlin/Metadata;", true).visitEnd();
    }
    writeConstructor(attached, "com/facebook/bar/Banner");
    if (wideFirst) {
      writeNullReturning(attached, Opcodes.ACC_PUBLIC, "()Ljava/lang/CharSequence;");
      writeNullReturning(attached, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, "()Ljava/lang/String;");
    } else {
      writeNullReturning(attached, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, "()Ljava/lang/String;");
      writeNullReturning(attached, Opcodes.ACC_PUBLIC, "()Ljava/lang/CharSequence;");
    }
    writeClassFile(directory, "com/facebook/bar/Attached", attached);

    String asyncBannerName = "com/facebook/" + interfacePackage + "/AsyncBanner";
    ClassWriter asyncBanner =
        new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
    asyncBanner.visit(
        Opcodes.V1_8,
        Opcodes.ACC_PUBLIC | Opcodes.ACC_ABSTRACT | Opcodes.ACC_INTERFACE,
        asyncBannerName,
        "<T:Ljava/lang/Object;>Ljava/lang/Object;",
        "java/lang/Object",
        null);
    asyncBanner
        .visitMethod(
            Opcodes.ACC_PUBLIC | Opcodes.ACC_ABSTRACT,
            "container",
            "()Ljava/lang/CharSequence;",
            null,
            null)
        .visitEnd();
    writeClassFile(directory, asyncBannerName, asyncBanner);
    return directory;
  }

  private static void writeConstructor(ClassWriter writer, String superName) {
    MethodVisitor init = writer.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
    init.visitCode();
    init.visitVarInsn(Opcodes.ALOAD, 0);
    init.visitMethodInsn(Opcodes.INVOKESPECIAL, superName, "<init>", "()V", false);
    init.visitInsn(Opcodes.RETURN);
    init.visitMaxs(0, 0);
    init.visitEnd();
  }

  private static void writeNullReturning(ClassWriter writer, int access, String descriptor) {
    MethodVisitor method = writer.visitMethod(access, "container", descriptor, null, null);
    method.visitCode();
    method.visitInsn(Opcodes.ACONST_NULL);
    method.visitInsn(Opcodes.ARETURN);
    method.visitMaxs(0, 0);
    method.visitEnd();
  }

  private static void writeClassFile(Path directory, String internalName, ClassWriter writer)
      throws IOException {
    writer.visitEnd();
    Path classFile = directory.resolve(internalName + ".class");
    Files.createDirectories(classFile.getParent());
    Files.write(classFile, writer.toByteArray());
  }

  @Test
  public void testAPrivateEarlierOverloadTakenInPlaceOfTheImplementationIsReported()
      throws IOException {
    // While `Ctx` is missing, javac keeps the private `get(Ctx)` in place of the implementation
    // `get(String)`; source-only ABI generation takes it, so the bridge `get(Object)Number` is
    // private, and never searches `CBaseS`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/ISt.java",
            "package com.facebook.bar; public interface ISt<T> { Number get(T t); }",
            "com/facebook/bar/CBaseS.java",
            "package com.facebook.bar; public class CBaseS { public Integer get(String s) { return"
                + " 0; } }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "FooFA.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class FooFA extends com.facebook.bar.CBaseS",
                    "    implements com.facebook.bar.ISt<String> {",
                    "  private Number get(com.facebook.baz.Ctx c) { return 0; }",
                    "  @Override public Integer get(String s) { return 0; }",
                    "}")));
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAnEarlierRawOverloadOfAnImplementationIsReported() throws IOException {
    // While `Ctx` is missing, `set(Ctx, List)` and the implementation differ only by erasure, so
    // javac enters both, and the raw method overrides the implementation.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Editor2.java",
            "package com.facebook.bar; public interface Editor2 { Object set(int id,"
                + " java.util.List<String> values); }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "@SuppressWarnings(\"rawtypes\")",
                "public class Foo implements com.facebook.bar.Editor2 {",
                "  public String set(com.facebook.baz.Ctx c, java.util.List values) { return null;"
                    + " }",
                "  @Override public String set(int id, java.util.List<String> values) { return"
                    + " null; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testALaterGenericOverloadThatMatchesOnceItsTypeVariablesAreRenamedIsReported()
      throws IOException {
    // javac relates two generic methods with the same bounds by reading the type variables of one
    // as the other's (Types.HasSameArgs.visitForAll): while `Ctx` is missing, the later
    // `get(Ctx, U)` matches the implementation `get(String, T)`, and the two override each other.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.BinGen<String> { @Override public <T extends"
            + " Number> Integer get(String s, T t) { return 0; } public <U extends Number> Integer"
            + " get(com.facebook.baz.Ctx c, U u) { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testALaterOverloadThatMatchesTheErasureOfAGenericImplementationIsReported()
      throws IOException {
    // While `Ctx` is missing, the later `get(Ctx, Number)` is a subsignature of the erasure of the
    // generic implementation `get(String, T)`, so it overrides it.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.BinGen<String> {"
            + " @Override public <T extends Number> Integer get(String s, T t) { return 0; }"
            + " public Integer get(com.facebook.baz.Ctx c, Number n) { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testALaterGenericOverloadWithOtherBoundsIsNotReported() throws IOException {
    // Generic methods whose type variables have other bounds never have the same arguments, so the
    // later `get(Ctx, U)` leaves the implementation in place.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.BinGen<String> {"
            + " @Override public <T extends Number> Integer get(String s, T t) { return 0; }"
            + " public <U extends CharSequence> Integer get(com.facebook.baz.Ctx c, U u) {"
            + " return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testALaterOverloadThatMatchesThroughANestedMissingClassIsReported()
      throws IOException {
    // javac reads a missing class as the same as any type at any depth, so while `Ctx` is missing
    // the later `put(List<Ctx>, Ctx)` matches the implementation `put(List<String>, String)`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Putter.java",
            "package com.facebook.bar; public interface Putter { Object put(java.util.List<String>"
                + " l, String s); }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import java.util.List;",
                "public class Foo implements com.facebook.bar.Putter {",
                "  @Override public String put(List<String> l, String s) { return null; }",
                "  public String put(List<com.facebook.baz.Ctx> l, com.facebook.baz.Ctx c) {",
                "    return null;",
                "  }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAnEarlierGenericOverloadOfAGenericImplementationIsReported() throws IOException {
    // javac reads the type variables of one generic method as the other's: while `Missing` is
    // missing, the earlier `<T> get(boolean, T)` has the arguments of the implementation
    // `<T> get(Missing, T)`, javac enters both, and each overrides the other.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(GENERIC_INTERFACE);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo implements com.facebook.bar.GenI<com.facebook.baz.Missing> {",
                "  public <T> Number get(boolean b, T t) { return 0; }",
                "  @Override public <T> Number get(com.facebook.baz.Missing m, T t) { return 0; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnEarlierOverloadThatMatchesTheErasureOfAGenericImplementationIsReported()
      throws IOException {
    // While `Ctx` and `Missing` are missing, the earlier `get(Ctx, Object)` has the arguments of
    // the
    // erasure of the implementation `<T> get(Missing, T)`: javac enters both, and it overrides the
    // implementation.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(GENERIC_INTERFACE);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo implements com.facebook.bar.GenI<com.facebook.baz.Missing> {",
                "  public Number get(com.facebook.baz.Ctx c, Object o) { return 0; }",
                "  @Override public <T> Number get(com.facebook.baz.Missing m, T t) { return 0; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Ctx, com.facebook.baz.Missing");
  }

  @Test
  public void testAMethodThatMatchesTheErasureOfAnInheritedGenericImplementationIsReported()
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(GENERIC_INTERFACE);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Mid.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Mid {",
                    "  public <T> Number get(com.facebook.baz.Missing m, T t) { return 0; }",
                    "}"),
            "Leaf.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Leaf extends Mid",
                    "    implements com.facebook.bar.GenI<com.facebook.baz.Missing> {",
                    "  public Number get(com.facebook.baz.Ctx c, Object o) { return 0; }",
                    "}")));
    assertBridgeFinding("com.facebook.baz.Ctx, com.facebook.baz.Missing");
  }

  @Test
  public void testAnUnboundedWildcardHasTheArgumentsOfAnObjectBoundedOne() throws IOException {
    // javac reads `?` as `? extends Object`: while `Missing` is missing, the earlier
    // `get(boolean, List<?>)` has the arguments of the implementation
    // `get(Missing, List<? extends Object>)`, javac enters both, and each overrides the other.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/AnyList.java",
            "package com.facebook.bar; public interface AnyList<T> { Number get(T t,"
                + " java.util.List<? extends Object> l); }",
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public class Missing { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo implements com.facebook.bar.AnyList<com.facebook.baz.Missing> {",
                "  public Number get(boolean b, java.util.List<?> l) { return 0; }",
                "  @Override public Number get(com.facebook.baz.Missing m,"
                    + " java.util.List<? extends Object> l) { return 0; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  private static final ImmutableMap<String, String> GENERIC_INTERFACE =
      ImmutableMap.of(
          "com/facebook/bar/GenI.java",
          "package com.facebook.bar; public interface GenI<A> { <T> Number get(A a, T t); }",
          "com/facebook/baz/Missing.java",
          "package com.facebook.baz; public class Missing { }",
          "com/facebook/baz/Ctx.java",
          "package com.facebook.baz; public class Ctx { }");

  @Test
  public void testTheLastMethodTakenThroughAnArraySiblingKeepsTheBridge() throws IOException {
    // While `Missing` is missing, `put(String[])` compares as unknown against `S1.put`, so every
    // method of `Foo` that overrides it stands in for the hidden `OB.put(Missing)`, and source-only
    // ABI generation takes the last one, the public `put(String)`: the bridge stays public.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " private void put(String[] s) {} public void put(String s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPrivateLastMethodTakenThroughAnArraySiblingLosesTheBridge() throws IOException {
    // With the declarations swapped, source-only ABI generation takes the private `put(String[])`,
    // so the bridge is private and leaves the ABI.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(String s) {} private void put(String[] s) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testGenericOverloadsWhoseTypeVariablesAreSwappedAreNotReported() throws IOException {
    // javac reads `<U, T>` against `<T, U>` by position, so the earlier `get(boolean, T, U)` reads
    // as `get(boolean, U, T)` against the implementation and does not match it.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Gen2.java",
            "package com.facebook.bar; public interface Gen2<A> { <X, Y> Number get(A a, X x, Y y);"
                + " }",
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public class Missing { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo implements com.facebook.bar.Gen2<com.facebook.baz.Missing> {",
                "  public <U, T> Number get(boolean b, T t, U u) { return 0; }",
                "  @Override public <T, U> Number get(com.facebook.baz.Missing m, T t, U u) {",
                "    return 0;",
                "  }",
                "}"));
    assertNoBridgeFindings();
  }

  @Test
  public void testAStaticGenericMethodOfASourceSuperclassDoesNotHideTheBridgedMethod()
      throws IOException {
    // A generic method never has the arguments of one that is not (Types.HasSameArgs, strict), so
    // the static `<X> post(Ctx)` of `Base` does not hide `Task.post`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Task.java",
            "package com.facebook.bar; public abstract class Task<R> { public void post(R r) {} }",
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public class Missing { }",
            "com/facebook/baz/Ctx.java",
            "package com.facebook.baz; public class Ctx { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Base.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public abstract class Base<R> extends com.facebook.bar.Task<R> {",
                    "  public static <X> void post(com.facebook.baz.Ctx c) {}",
                    "}"),
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public abstract class Foo extends Base<com.facebook.baz.Missing> {",
                    "  @Override public void post(com.facebook.baz.Missing m) {}",
                    "}")));
    assertNoBridgeFindings();
  }

  @Test
  public void testAnErroneousOverloadAfterAnArraySiblingLeavesNoImplementation()
      throws IOException {
    // javac enters `put(Ctx)` without comparing it, its type being erroneous, so both methods are
    // entered; while `Ctx` is missing each overrides the other, so neither is a member, and
    // `OB.put(Missing)` is hidden too: the bridge has no implementation.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " private void put(String[] s) {} public void put(com.facebook.baz.Ctx c) {} }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAPrivateArraySiblingOverAClassFileImplementationLeavesNoBridge()
      throws IOException {
    // `OC.put(Missing)` stays a member, but the private array method stands in for a dropped
    // implementation and is taken after it, so the bridge is private and leaves the ABI.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.bar.OC"
            + " implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " private void put(String[] s) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAStaticOverloadOfAClassBetweenHidesAClassFileImplementation() throws IOException {
    // While `Ctx` is missing, `Mid.put(Ctx)` hides `OC.put(Missing)` from `Foo`; a method that is
    // no member is not found again, so the bridge has no implementation.
    compileTypeArgumentCase(
        "Mid.java",
        "public abstract class Mid extends com.facebook.bar.OC {"
            + " public static void put(com.facebook.baz.Ctx c) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAStaticOverloadOfAClassBetweenHidesAnArrayMethodAbove() throws IOException {
    // While `Ctx` is missing, `Mid.put(Ctx)` hides `Top.put(String[])` and `OB.put(Missing)` from
    // `Foo`, so neither is taken and the bridge has no implementation.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Top.java",
        "public abstract class Top extends OB { public void put(String[] s) {} }",
        "Mid.java",
        "public abstract class Mid extends Top {"
            + " public static void put(com.facebook.baz.Ctx c) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAVarargsOverloadAfterTheImplementationLeavesNoBridge() throws IOException {
    // javac enters both, the varargs method with a clash; while `Missing` is missing each
    // overrides the other, so neither is a member and the bridge has no implementation.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Missing m) {} public void put(String... s) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnErroneousOverloadOverAClassFileImplementationIsNotReported()
      throws IOException {
    // `Foo.put(Ctx)` overrides `OC.put(Missing)`, which source-only ABI generation finds again in
    // the class file.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.bar.OC"
            + " implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Ctx c) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAScalarOverloadOverAClassFileImplementationIsNotReported() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.bar.OC"
            + " implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(String s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAMethodJavacDoesNotEnterHidesNoTypeArgumentImplementation() throws IOException {
    // javac enters the erroneous private `Mid.put(Ctx)` and then drops `Mid.put(String)`, whose
    // arguments match it while `Ctx` is missing (Check.checkUnique), so `OB.put(Missing)` stays
    // the implementation and the bridge is kept.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends OB {"
            + " private void put(com.facebook.baz.Ctx c) {} public void put(String s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " }");
    assertNoBridgeFindings();
  }

  @Test
  public void testFourMissingClassesThatAllDecideTheBridgeAreAllNamed() throws IOException {
    // While any of the four is missing, the erroneous overloads take `OB.put(Missing)` away, so
    // only all four providers together restore the bridge.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Ctx c) {}"
            + " public void put(com.facebook.baz.Ret r) {}"
            + " public void put(com.facebook.baz.Gone g) {} }");
    assertBridgeFinding(
        "com.facebook.baz.Ctx, com.facebook.baz.Gone, com.facebook.baz.Missing,"
            + " com.facebook.baz.Ret");
  }

  @Test
  public void testTheFewestClassesThatRestoreABridgeAreNamed() {
    assertEquals(
        ImmutableSet.of("B"),
        InterfaceValidator.restoringClasses(
            ImmutableList.of("A", "B", "C"), assumed -> assumed.contains("B")));
    assertEquals(
        ImmutableSet.of("A", "C"),
        InterfaceValidator.restoringClasses(
            ImmutableList.of("A", "B", "C"),
            assumed -> assumed.contains("A") && assumed.contains("C")));
  }

  @Test
  public void testALostBridgeWithNoMissingClassInvolvedHasUnknownProviders() {
    // No provider can restore such a bridge, so it is reported with that note, never dropped.
    assertNull(InterfaceValidator.restoringClasses(ImmutableList.<String>of(), assumed -> true));
  }

  @Test
  public void testAllInvolvedClassesAreNamedOnlyWhenTogetherTheyRestoreTheBridge() {
    ImmutableList<String> involved = ImmutableList.of("A", "B", "C", "D");
    assertEquals(
        ImmutableSet.copyOf(involved),
        InterfaceValidator.restoringClasses(involved, assumed -> assumed.size() == 4));
    assertNull(InterfaceValidator.restoringClasses(involved, assumed -> false));
    assertNull(InterfaceValidator.restoringClasses(ImmutableList.of("A", "B"), assumed -> false));
  }

  @Test
  public void testAGenericOverloadWithTheBridgedReturnTypeTakesACovariantBridgeAway()
      throws IOException {
    // While `Missing` is missing, javac drops the implementation, whose arguments match the
    // earlier `m(Missing)`; source-only ABI generation takes `m(Missing)`, whose erased return type
    // is the bridged method's, so it writes no bridge.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GenM {"
            + " public <T> Number m(com.facebook.baz.Missing x) { return null; }"
            + " @Override public <T> Integer m(T t) { return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAGenericOverloadWithAnotherReturnTypeKeepsACovariantBridge() throws IOException {
    // Source-only ABI generation takes `m(Missing)`, whose erased return type differs from the
    // bridged method's, so it writes the bridge `m(Object)Number`.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GenM {"
            + " public <T> String m(com.facebook.baz.Missing x) { return null; }"
            + " @Override public <T> Integer m(T t) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnOverloadWithTheBridgedReturnTypeTakesACovariantBridgeAway() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GetS {"
            + " public Number get(com.facebook.baz.Missing m) { return null; }"
            + " @Override public Integer get(String s) { return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnOverloadWithAnotherReturnTypeKeepsACovariantBridge() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GetS {"
            + " public String get(com.facebook.baz.Missing m) { return null; }"
            + " @Override public Integer get(String s) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testANonGenericOverloadThatStandsInForAGenericImplementationKeepsTheBridge()
      throws IOException {
    // javac drops the implementation, whose arguments match the earlier erroneous `m(Missing)` once
    // its type variable is read as declared (Check.checkUnique); source-only ABI generation takes
    // `m(Missing)` in its place, which needs the bridge `m(Object)Number` too.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GenM {"
            + " public Integer m(com.facebook.baz.Missing p) { return null; }"
            + " @Override public <T> Integer m(T t) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testALaterNonGenericOverloadTakesAGenericImplementationAway() throws IOException {
    // javac enters `m(String, Object)`, flagged CLASH, as its erasure matches the erroneous
    // implementation's; it overrides the implementation, which is no member, and stands in for
    // nothing, so the bridge has no implementation.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GenA<com.facebook.baz.Missing> {"
            + " @Override public <T> Number m(com.facebook.baz.Missing a, T t) { return null; }"
            + " public Number m(String p, Object x) { return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAStaticOverloadWithAnErroneousReturnTypeLeavesAGenericImplementation()
      throws IOException {
    // A static method overrides nothing, so the implementation stays a member and is taken.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GenA<com.facebook.baz.Missing> {"
            + " @Override public <T> Number m(com.facebook.baz.Missing a, T t) { return null; }"
            + " public static <T> com.facebook.baz.Missing m(String[] p, T x) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPrivateArrayOverloadTakesAGenericClassFileImplementationAway()
      throws IOException {
    // `OCGenA.m(Missing, T)` stays a member, but the private array method stands in for a dropped
    // implementation and is taken after it, so the bridge is private and leaves the ABI.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.bar.OCGenA"
            + " implements com.facebook.bar.GenA<com.facebook.baz.Missing> {"
            + " private <T> Number m(String[] p, T x) { return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAPublicArrayOverloadStandsInForAGenericSourceImplementation() throws IOException {
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O {"
            + " public <T> Number m(com.facebook.baz.Missing a, T t) { return null; } }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.GenA<com.facebook.baz.Missing> {"
            + " public <T> Number m(String[] p, T x) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnImplementationWhoseErasureMatchesTheNewestOverloadIsEntered()
      throws IOException {
    // javac compares the implementation with the entered methods newest first: its erasure matches
    // the generic `m(Missing)`'s, so it is entered, flagged CLASH, and not dropped as a duplicate
    // of `m(Ctx)`. The three methods override one another, and the bridge has no implementation.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GetO {"
            + " public String get(com.facebook.baz.Ctx p) { return null; }"
            + " public <T> String get(com.facebook.baz.Missing p) { return null; }"
            + " @Override public Integer get(Object o) { return null; } }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAnImplementationWhoseErasureMatchesNoNewerOverloadIsDropped() throws IOException {
    // With the overloads swapped, the newest is `m(Ctx)`, whose arguments the implementation has,
    // so javac drops the implementation; `m(Ctx)` stands in for it and keeps the bridge.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.GetO {"
            + " public <T> String get(com.facebook.baz.Missing p) { return null; }"
            + " public String get(com.facebook.baz.Ctx p) { return null; }"
            + " @Override public Integer get(Object o) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAGenericMethodJavacDoesNotEnterInItsInterfaceLosesItsBridge() throws IOException {
    // While `Missing` is missing, javac drops `S.m(T)`: its erasure matches the erroneous
    // `m(Missing)`'s, and so do its parameters read as declared (Check.checkUnique). `S` then has
    // no such method, and source-only ABI generation writes no bridge `m(Object)` into `C`.
    compileTypeArgumentCase(
        "S.java",
        "public interface S<X> { default void m(com.facebook.baz.Missing x) {}"
            + " <T extends X> void m(T t); }",
        "C.java",
        "public class C implements S<String> { public <T extends String> void m(T t) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAVarargsMethodJavacEntersWithAClashKeepsItsBridge() throws IOException {
    // `S.m(X...)` differs from the erroneous `m(Missing)` in varargs, so javac enters it, flagged
    // CLASH, and reports nothing, as the other method's type is erroneous.
    compileTypeArgumentCase(
        "S.java",
        "public interface S<X> { default void m(com.facebook.baz.Missing x) {}"
            + " void m(X... x); }",
        "C.java",
        "public class C implements S<String> { public void m(String... s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAMethodIsNotComparedWithAMethodJavacEnteredWithAClash() throws IOException {
    // javac enters `m(T extends Ctx)` flagged CLASH, as it matches the erroneous `m(Integer)` only
    // by erasure. It then compares `m(U)` with `m(Integer)` alone, skipping the flagged method
    // that `m(U)` would match, and enters it.
    compileTypeArgumentCase(
        "S.java",
        "public interface S<X> {"
            + " default com.facebook.baz.Missing m(Integer p) { return null; }"
            + " default <T extends com.facebook.baz.Ctx> void m(T p) {}"
            + " <U extends X> void m(U u); }",
        "C.java",
        "public class C implements S<String> { public <U extends String> void m(U u) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnOverloadTakesASourceGenericImplementationAwayThroughItsBound()
      throws IOException {
    // `O` names `Missing` in its own source, so `m(T)` erases to an error type there, which
    // `Foo.m(String[])` overrides: `O.m` is no member, and `Foo.m(String[])` does not override the
    // class-file `GBM.m`, whose type variable erases to `Missing` as the class file names it. The
    // bridge has no implementation.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O {"
            + " public <T extends com.facebook.baz.Missing> Integer m(T t) { return null; } }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.GBM {"
            + " public Integer m(String[] p) { return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAClassFileGenericImplementationIsNotTakenAwayThroughItsBound()
      throws IOException {
    // `OCBM.m` and `GBM.m` erase to `Missing` as their class files name it, which matches no
    // array, so `OCBM.m` stays the implementation.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.bar.OCBM implements com.facebook.bar.GBM {"
            + " private Number m(String[] p) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testIntersectionBoundsArePairedByInterface() throws IOException {
    // javac pairs the interfaces of two intersection bounds by class: the missing `MissingI` does
    // not match `Runnable`, so `Foo.m` does not override `O.m`, which stays the implementation.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O {"
            + " public <T extends Number & Runnable> Integer m(T t) { return null; } }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.GBR { public <T extends"
            + " com.facebook.baz.Missing & com.facebook.baz.MissingI> Integer m(T t) {"
            + " return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnIntersectionBoundWithAMissingClassPartOverridesAnother() throws IOException {
    // The missing class part matches `Number` and `Runnable` matches itself, so `Foo.m` overrides
    // `O.m`, which is no member; `Foo.m` itself does not have the bridged parameters, and the
    // bridge has no implementation.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O {"
            + " public <T extends Number & Runnable> Integer m(T t) { return null; } }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.GBR {"
            + " public <T extends com.facebook.baz.Missing & Runnable> Integer m(T t) {"
            + " return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAMethodWithAWildcardOfAMissingClassIsComparedAndDropped() throws IOException {
    // javac reads `List<? extends Missing>` as no erroneous type: it compares `S.m(List)` with the
    // erroneous `m(Missing)`, which matches it, and drops it without an error.
    compileTypeArgumentCase(
        "S.java",
        "public interface S<X> { default void m(com.facebook.baz.Missing x) {}"
            + " X m(java.util.List<? extends com.facebook.baz.Missing> l); }",
        "C.java",
        "public class C implements S<String> {"
            + " public String m(java.util.List<? extends com.facebook.baz.Missing> l) {"
            + " return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnErroneousMethodAfterAWildcardOfAMissingClassLeavesItEntered()
      throws IOException {
    // javac enters `S.m(List)` first, then the erroneous `m(Missing)` without comparing it.
    compileTypeArgumentCase(
        "S.java",
        "public interface S<X> { X m(java.util.List<? extends com.facebook.baz.Missing> l);"
            + " default void m(com.facebook.baz.Missing x) {} }",
        "C.java",
        "public class C implements S<String> {"
            + " public String m(java.util.List<? extends com.facebook.baz.Missing> l) {"
            + " return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPrivateArrayOverloadAfterTheImplementationIsNotReported() throws IOException {
    // javac drops `put(String[])`, whose arguments match the implementation's while `Missing` is
    // missing, so the implementation is taken.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Missing m) {} private void put(String[] s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnErroneousOverloadAfterAPublicArraySiblingLeavesNoImplementation()
      throws IOException {
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(String[] s) {} public void put(com.facebook.baz.Ctx c) {} }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAnArraySiblingAfterAnErroneousOverloadIsNeverEntered() throws IOException {
    // javac does not enter `put(String[])`, which matches the earlier `put(Ctx)` while `Ctx` is
    // missing (Check.checkUnique), so the public `put(Ctx)` stands in and the bridge stays public.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Ctx c) {} private void put(String[] s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAGenericArraySiblingLetsTheOtherMethodStandIn() throws IOException {
    // `put(T[])` compares as unknown, so `put(String)` stands in for the hidden `OB.put(Missing)`;
    // the generic method itself never overrides the non-generic bridged method.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Foo.java",
        "public class Foo extends OB implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public <T> void put(T[] t) {} public void put(String s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testOnlyTheSuperclassWithTheArrayDeclarationLetsItsMethodsStandIn()
      throws IOException {
    // Only `Mid`, whose `put(String[])` compares as unknown, lets its methods stand in, so
    // `Mid.put(String[])` is taken and the bridge stays public.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(String[] s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(String s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testOnlyTheClassWithTheArrayDeclarationLetsItsMethodsStandIn() throws IOException {
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(String s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(String[] s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPrivateMethodOfAClassWithoutAnArrayDeclarationDoesNotStandIn()
      throws IOException {
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(String[] s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " private void put(String s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnOverloadThatOverridesAnArraySiblingAboveLeavesNoImplementation()
      throws IOException {
    // While `Ctx` is missing, `Foo.put(Ctx)` overrides `Mid.put(String[])`, so javac's member
    // closure of `Foo` drops the array method and nothing stands in; `Foo.put(Ctx)` also hides
    // `OB.put(Missing)`, so the bridge has no implementation.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(String[] s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Ctx c) {} }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testAnOverloadOfAClassBetweenThatOverridesAnArraySiblingAboveLeavesNoImplementation()
      throws IOException {
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Top.java",
        "public abstract class Top extends OB { public void put(String[] s) {} }",
        "Mid.java",
        "public abstract class Mid extends Top { public void put(com.facebook.baz.Ctx c) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testTheArraySiblingOfTheNearestClassStandsIn() throws IOException {
    // `Foo.put(String[])` overrides `Mid.put(String[])`, so only the method of the nearest class
    // stands in, and the bridge stays public.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(String[] s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(String[] s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testTheArraySiblingOfAClassBetweenStandsInForTheOneAboveIt() throws IOException {
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Top.java",
        "public abstract class Top extends OB { public void put(String[] s) {} }",
        "Mid.java",
        "public abstract class Mid extends Top { public void put(String[] s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " }");
    assertNoBridgeFindings();
  }

  @Test
  public void testArraySiblingsOfTwoClassesThatDoNotOverrideEachOtherStandIn() throws IOException {
    // `Foo.put(Integer[])` and `Mid.put(String[])` both stand in and neither overrides the other;
    // the last one of the nearest class, `Foo.put(Integer[])`, is taken, and the bridge stays
    // public.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(String[] s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " public void put(Integer[] i) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testASuperclassOverloadThatAnArraySiblingOverridesDoesNotHideTheImplementation()
      throws IOException {
    // While `Ctx` is missing, `Foo.put(String[])` overrides `Mid.put(Ctx)`, so javac's member
    // closure of `Foo` drops it and `OB.put(Arg)` stays the implementation.
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.bar.Arg a) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(com.facebook.baz.Ctx c) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.bar.Arg> {"
            + " public void put(String[] s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testASuperclassOverloadThatAPrivateArraySiblingOverridesDoesNotHideTheImplementation()
      throws IOException {
    compileTypeArgumentCase(
        "OB.java",
        "public abstract class OB { public void put(com.facebook.bar.Arg a) {} }",
        "Mid.java",
        "public abstract class Mid extends OB { public void put(com.facebook.baz.Ctx c) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.bar.Arg> {"
            + " private void put(String[] s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnEarlierOverloadWithAnotherPrimitiveReturnDoesNotStandIn() throws IOException {
    // While `Caller` is missing, javac keeps `get(Caller)` in place of the implementation
    // `get(String)`, but its `long` cannot replace the bridged method's `int`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Getter.java",
            "package com.facebook.bar; public interface Getter<T> { int get(T t); }",
            "com/facebook/baz/Caller.java",
            "package com.facebook.baz; public class Caller { }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo implements com.facebook.bar.Getter<String> {",
                "  public long get(com.facebook.baz.Caller c) { return 0; }",
                "  @Override public int get(String s) { return 0; }",
                "}"));
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testOverloadsDecideTheBridgesOfTheirSiblingsAndOfTheInterface() throws IOException {
    // The class and its interface, both in this compilation, declare `boolean` and `TriState`
    // overloads. `set(int, boolean)` loses its bridge to the class's later `TriState` overload;
    // `Editor.override(int, boolean)` is not entered at all, after the interface's earlier
    // `TriState` overload.
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        ImmutableMap.of(
            "Editor.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.baz.TriState;",
                    "public interface Editor {",
                    "  Editor set(int id, boolean value);",
                    "  Editor set(int id, TriState value);",
                    "  Editor override(int id, TriState value);",
                    "  Editor override(int id, boolean value);",
                    "}"),
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.baz.TriState;",
                    "public abstract class Foo implements Editor {",
                    "  @Override public Foo set(int id, boolean value) { return this; }",
                    "  @Override public Foo set(int id, TriState value) { return this; }",
                    "  @Override public Foo override(int id, TriState value) { return this; }",
                    "  @Override public Foo override(int id, boolean value) { return this; }",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.TriState");
    assertTrue(
        note,
        note.contains(
            "Bridge methods: override(int,boolean)com.facebook.foo.Editor,"
                + " override(int,com.facebook.baz.TriState)com.facebook.foo.Editor,"
                + " set(int,boolean)com.facebook.foo.Editor,"
                + " set(int,com.facebook.baz.TriState)com.facebook.foo.Editor\n"));
  }

  @Test
  public void testOverloadAfterTheOverrideIsReported() throws IOException {
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        editorWith(SET_OVERRIDE, "public Foo set(int id, Caller caller) { return this; }"));
    String note = assertBridgeFinding("com.facebook.baz.Caller");
    assertTrue(note, note.contains("Bridge methods: set(int,boolean)com.facebook.bar.Editor\n"));
  }

  @Test
  public void testOverloadBeforeTheOverrideStandsInForItAndIsNotReported() throws IOException {
    // javac does not enter the override, and the overload takes its place in the bridge.
    compileWithOverloads(
        editorWith("public Foo set(int id, Caller caller) { return this; }", SET_OVERRIDE));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testStaticOverloadBeforeTheOverrideIsReported() throws IOException {
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        editorWith("public static Foo set(int id, Caller caller) { return null; }", SET_OVERRIDE));
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testPrivateOverloadBeforeTheOverrideIsReported() throws IOException {
    // Standing in, it would give the bridge its own private access, which no ABI keeps.
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        editorWith("private Foo set(int id, Caller caller) { return this; }", SET_OVERRIDE));
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testVoidOverloadBeforeTheOverrideIsReported() throws IOException {
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(editorWith("public void set(int id, Caller caller) { }", SET_OVERRIDE));
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testOverloadDifferingInVarargsIsReportedBeforeTheOverride() throws IOException {
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        "package com.facebook.foo;",
        "public abstract class Foo implements com.facebook.bar.ArrayEditor {",
        "  public Foo put(int id, com.facebook.baz.Caller... callers) { return this; }",
        "  @Override public Foo put(int id, boolean[] values) { return this; }",
        "}");
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testOverloadBeforeAnOverrideNamingAMissingClassNamesTheOverridesClass()
      throws IOException {
    // javac enters both, so the overload's class alone does not restore the bridge. With `Caller`
    // present javac drops the override, whose arguments match the overload's, and the overload
    // stands in for it, so `Caller` alone restores the bridge.
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        "package com.facebook.foo;",
        "import com.facebook.baz.Caller;",
        "public abstract class Foo implements com.facebook.bar.CallerEditor {",
        "  public Foo set(int id, com.facebook.qux.Request request) { return this; }",
        "  @Override public Foo set(int id, Caller caller) { return this; }",
        "}");
    assertBridgeFinding("com.facebook.baz.Caller");
  }

  @Test
  public void testAClassBothMethodsNameIsNotNamed() throws IOException {
    // Both methods take `Caller` first, so only `TriState` decides the match: with `Caller`
    // restored, they still match through it.
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        "package com.facebook.foo;",
        "import com.facebook.baz.Caller;",
        "import com.facebook.baz.TriState;",
        "public abstract class Foo implements com.facebook.bar.PairEditor {",
        "  @Override public Foo put(Caller caller, boolean value) { return this; }",
        "  public Foo put(Caller caller, TriState value) { return this; }",
        "}");
    assertBridgeFinding("com.facebook.baz.TriState");
  }

  @Test
  public void testOverloadBeforeTheOverriddenMethodOfASourceInterfaceIsReported()
      throws IOException {
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        ImmutableMap.of(
            "Editor.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public interface Editor {",
                    "  Editor set(int id, com.facebook.baz.Caller caller);",
                    "  Editor set(int id, boolean value);",
                    "}"),
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public abstract class Foo implements Editor {",
                    "  @Override public Foo set(int id, boolean value) { return this; }",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.Caller");
    assertTrue(note, note.contains("Bridge methods: set(int,boolean)com.facebook.foo.Editor\n"));
  }

  @Test
  public void testOverloadAfterTheOverriddenMethodOfASourceInterfaceIsNotReported()
      throws IOException {
    compileWithOverloads(
        ImmutableMap.of(
            "Editor.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public interface Editor {",
                    "  Editor set(int id, boolean value);",
                    "  Editor set(int id, com.facebook.baz.Caller caller);",
                    "}"),
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public abstract class Foo implements Editor {",
                    "  @Override public Foo set(int id, boolean value) { return this; }",
                    "}")));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testStaticOverloadInASourceSuperclassHidingTheOverriddenMethodIsReported()
      throws IOException {
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        "package com.facebook.foo;",
        "public class Foo {",
        "  public abstract static class Mid implements com.facebook.bar.Editor {",
        "    public static Mid set(int id, com.facebook.baz.Caller caller) { return null; }",
        "  }",
        "  public abstract static class Leaf extends Mid {",
        "    @Override public Leaf set(int id, boolean value) { return this; }",
        "  }",
        "}");
    String note = assertBridgeFinding("com.facebook.baz.Caller");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo.Leaf,"));
  }

  @Test
  public void testStaticOverloadInASourceSuperclassAboveAClassFileIsReported() throws IOException {
    // In a mixed module javac reads the module's Kotlin classes as class files: `Mid` comes from a
    // class file, and its superclass `Base` is a source of this compilation.
    testCompiler.setAllowCompilationErrors(true);
    String base =
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public abstract class Base implements com.facebook.bar.Editor {",
                "  public static Base set(int id, com.facebook.baz.Caller caller) { return null; }",
                "}");
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.<String, String>builder()
            .putAll(OVERLOAD_CLASSPATH)
            .put("com/facebook/foo/Base.java", base)
            .put(
                "com/facebook/mid/Mid.java",
                "package com.facebook.mid; public abstract class Mid extends com.facebook.foo.Base"
                    + " { }")
            .build());
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/mid:mid");
    compileWithValidation(
        ImmutableMap.of(
            "Base.java",
            base,
            "Leaf.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public abstract class Leaf extends com.facebook.mid.Mid {",
                    "  @Override public Leaf set(int id, boolean value) { return this; }",
                    "}")));
    String note = assertBridgeFinding("com.facebook.baz.Caller");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Leaf,"));
  }

  private void compileOverloadWithASupertypeOffTheClasspath() throws IOException {
    testCompiler.setAllowCompilationErrors(true);
    compileWithOverloads(
        "package com.facebook.foo;",
        "import com.facebook.baz.Caller;",
        "public abstract class Foo",
        "    implements com.facebook.bar.Editor, com.facebook.listener.Listener {",
        "  " + SET_OVERRIDE,
        "  public Foo set(int id, Caller caller) { return this; }",
        "}");
  }

  @Test
  public void testAMissingSupertypeIsNamedBeforeTheOverloadsOfTheClass() throws IOException {
    // Every bridge is lost while a supertype is missing, so only the supertype is named.
    compileOverloadWithASupertypeOffTheClasspath();
    String note = assertBridgeFinding("com.facebook.listener.Listener");
    assertTrue(note, note.contains("Bridge methods: set(int,boolean)com.facebook.bar.Editor\n"));
  }

  @Test
  public void testTheOverloadIsNamedOnceTheMissingSupertypeIsProvided() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/listener:listener");
    compileOverloadWithASupertypeOffTheClasspath();
    String note = assertBridgeFinding("com.facebook.baz.Caller");
    assertTrue(note, note.contains("Bridge methods: set(int,boolean)com.facebook.bar.Editor\n"));
  }

  private void assertOverloadAfterTheOverrideIsNotReported(String overload) throws IOException {
    compileWithOverloads(editorWith(SET_OVERRIDE, overload));
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testOverloadOnlyClassesOnTheReducedClasspathIsNotReported() throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public Foo set(int id, String value) { return this; }");
  }

  @Test
  public void testOverloadWithAnotherNameIsNotReported() throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public Foo put(int id, Caller caller) { return this; }");
  }

  @Test
  public void testOverloadWithAnotherArityIsNotReported() throws IOException {
    assertOverloadAfterTheOverrideIsNotReported("public Foo set(Caller caller) { return this; }");
  }

  @Test
  public void testOverloadNamingTheMissingClassOnlyInItsReturnTypeIsNotReported()
      throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public Caller set(int id, String value) { return null; }");
  }

  @Test
  public void testOverloadNamingTheMissingClassOnlyInItsThrowsClauseIsNotReported()
      throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public Foo set(int id, String value) throws com.facebook.baz.Failure { return this; }");
  }

  @Test
  public void testOverloadWithTypeParametersOfItsOwnIsNotReported() throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public <T> Foo set(int id, Caller caller) { return this; }");
  }

  @Test
  public void testOverloadTakingAnArrayWhereTheOverrideTakesNoneIsNotReported() throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public Foo set(int id, Caller[] callers) { return this; }");
  }

  @Test
  public void testOverloadTakingABoxedTypeWhereTheOverrideTakesAPrimitiveIsNotReported()
      throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public Foo set(Integer id, Caller caller) { return this; }");
  }

  @Test
  public void testOverloadNamingTheMissingClassOnlyInATypeArgumentIsNotReported()
      throws IOException {
    assertOverloadAfterTheOverrideIsNotReported(
        "public Foo set(int id, java.util.List<Caller> callers) { return this; }");
  }

  @Test
  public void testOverloadInAClassFileSuperclassIsNotReported() throws IOException {
    compileWithOverloads(
        "package com.facebook.foo;",
        "public abstract class Foo extends com.facebook.bar.SiblingBase {",
        "  @Override public Foo ctx(Object context) { return this; }",
        "}");
    assertNoErrors();
    assertNoBridgeFindings();
  }

  @Test
  public void testUnexpectedBridgeCheckFailureIsSkippedAndCounted() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    InterfaceValidator.bridgeCheckFaultForTesting =
        type -> {
          throw new ClassCastException("unexpected mirror for " + type);
        };
    try {
      compileWithValidation(
          Joiner.on('\n')
              .join(
                  "package com.facebook.foo;",
                  "public class Foo extends com.facebook.bar.Bar<String> {",
                  "  @Override public String get() { return null; }",
                  "  public static class Inner extends com.facebook.bar.Bar<Integer> {",
                  "    @Override public Integer get() { return null; }",
                  "  }",
                  "}"));
    } finally {
      InterfaceValidator.bridgeCheckFaultForTesting = null;
    }
    assertNoErrors();
    assertNoBridgeFindings();
    assertEquals(2, taskListenerFactory.getBridgeCheckSkips());
    List<String> skipNotes =
        testCompiler.getNoteMessages().stream()
            .filter(m -> m.contains("Bridge method check skipped"))
            .collect(Collectors.toList());
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 1, skipNotes.size());
    assertTrue(
        skipNotes.get(0),
        skipNotes
            .get(0)
            .contains(
                "Bridge method check skipped 2 classes: com.facebook.foo.Foo:"
                    + " java.lang.ClassCastException"));
  }

  @Test
  public void testSubclassOfClassFromNonAbiProcessorIsReported() throws IOException {
    // Source-only ABI generation does not run the processor, so the generated superclass is
    // missing there although this compilation has it.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testCompiler.addProcessor(
        new SourceGenerator(
            "com.facebook.foo.GenBase",
            "package com.facebook.foo; public abstract class GenBase<T> { public abstract T get();"
                + " }"),
        true);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends GenBase<String> {",
                "  @Override public String get() { return null; }",
                "}"));
    String note = assertBridgeFinding("com.facebook.foo.GenBase");
    assertTrue(note, note.contains("bridge methods of com.facebook.foo.Foo,"));
    assertTrue(
        note,
        note.contains(
            "an annotation processor that does not affect the ABI generates"
                + " com.facebook.foo.GenBase in this compilation, and source-only ABI generation"
                + " does not run it.\n"));
    assertTrue(
        note,
        note.contains(
            "Declare that processor as affecting the ABI, or keep com.facebook.foo.GenBase out of"
                + " the supertypes and bridged method signatures of com.facebook.foo.Foo.\n"));
    assertFalse(note, note.contains("source_only_abi_deps"));
  }

  @Test
  public void testGeneratedAndClasspathTypesOfAFindingNameOnlyTheProvidedEdge() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Getter.java",
            "package com.facebook.baz; public interface Getter<T> { T get(); }"));
    testCompiler.addProcessor(
        new SourceGenerator(
            "com.facebook.foo.GenBase",
            "package com.facebook.foo; public abstract class GenBase<T> { public abstract T get();"
                + " }"),
        true);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "public class Foo extends GenBase<String>",
                "    implements com.facebook.baz.Getter<String> {",
                "  @Override public String get() { return null; }",
                "}"));
    String note = assertBridgeFinding("com.facebook.baz.Getter, com.facebook.foo.GenBase");
    assertTrue(
        note,
        note.contains(
            "generates com.facebook.foo.GenBase in this compilation, and source-only ABI generation"
                + " does not run it; the reduced classpath lacks com.facebook.baz.Getter.\n"));
    assertTrue(
        note,
        note.contains(
            "of com.facebook.foo.Foo, and add the providers of com.facebook.baz.Getter to"
                + " source_only_abi_deps in "));
  }

  private static final ImmutableMap<String, String> J_S_OTHER_MISSING =
      ImmutableMap.of(
          "com/facebook/bar/J.java",
          "package com.facebook.bar; public interface J<T> { void put(T t); }",
          "com/facebook/bar/S.java",
          "package com.facebook.bar; public interface S<T> { void put(T t, int i); }",
          "com/facebook/baz/Other.java",
          "package com.facebook.baz; public class Other { }",
          "com/facebook/baz/Missing.java",
          "package com.facebook.baz; public class Missing { }");

  @Test
  public void testBridgeMethodsWhoseSameNameMethodsDifferInAnotherParameterAreNotReported()
      throws IOException {
    // `put(Missing, int)` and `put(String, long)` share a name and a number of parameters, but
    // `int` and `long` keep them apart while `Missing` is missing: the source-only ABI keeps both
    // bridges, `put(Object)` and `put(Object, int)`, as the library and the class ABI have them.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(J_S_OTHER_MISSING);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Missing;",
                "import com.facebook.baz.Other;",
                "public class Foo",
                "    implements com.facebook.bar.J<Other>, com.facebook.bar.S<Missing> {",
                "  @Override public void put(Other o) {}",
                "  @Override public void put(Missing m, int i) {}",
                "  public void put(String s, long l) {}",
                "}"));
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeWhoseEarlierSameNameMethodDiffersInAnotherParameterIsNotReported()
      throws IOException {
    // `put(String, long)` comes first, but `long` and `int` keep it apart from `put(Missing, int)`
    // while `Missing` is missing: javac enters both, and the source-only ABI keeps both bridges.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(J_S_OTHER_MISSING);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Missing;",
                "import com.facebook.baz.Other;",
                "public class Foo",
                "    implements com.facebook.bar.J<Other>, com.facebook.bar.S<Missing> {",
                "  @Override public void put(Other o) {}",
                "  public void put(String s, long l) {}",
                "  @Override public void put(Missing m, int i) {}",
                "}"));
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeIsReportedWhenAnEarlierMethodCanBeTakenForItsImplementation()
      throws IOException {
    // While `Missing` is missing, the earlier `put(String, int)` matches `put(Missing, int)`, which
    // javac then does not enter, and the source-only ABI loses the bridge `put(Object, int)`. Only
    // that bridge is reported: nothing can be confused with `put(Other)`, whose bridge it keeps.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(J_S_OTHER_MISSING);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Missing;",
                "import com.facebook.baz.Other;",
                "public class Foo",
                "    implements com.facebook.bar.J<Other>, com.facebook.bar.S<Missing> {",
                "  @Override public void put(Other o) {}",
                "  public void put(String s, int i) {}",
                "  @Override public void put(Missing m, int i) {}",
                "}"));
    String note = assertBridgeFinding("com.facebook.baz.Missing");
    assertTrue(note, note.contains("Bridge methods: put(java.lang.Object,int)void\n"));
  }

  @Test
  public void testABridgeWhoseImplementationPrecedesAMethodTakingTheSameArgumentsIsNotReported()
      throws IOException {
    // While `Missing` is missing, `put(String, int)` matches the earlier `put(Missing, int)`, so
    // javac does not enter `put(String, int)`: the implementation stays, and the source-only ABI
    // keeps both bridges, as the library and the class ABI have them.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(J_S_OTHER_MISSING);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.baz.Missing;",
                "import com.facebook.baz.Other;",
                "public class Foo",
                "    implements com.facebook.bar.J<Other>, com.facebook.bar.S<Missing> {",
                "  @Override public void put(Other o) {}",
                "  @Override public void put(Missing m, int i) {}",
                "  public void put(String s, int i) {}",
                "}"));
    assertNoBridgeFindings();
  }

  private static final ImmutableMap<String, String> API_AND_MISSING_EXCEPTION =
      ImmutableMap.of(
          "com/facebook/bar/Api.java",
          "package com.facebook.bar; public interface Api<T> { void use(T t); }",
          "com/facebook/baz/MissingException.java",
          "package com.facebook.baz; public class MissingException extends Exception { }");

  private static final String LOCAL_THROWING_MISSING_EXCEPTION =
      "package com.facebook.foo; public interface Local<T> {"
          + " void use(T t) throws com.facebook.baz.MissingException; }";

  @Test
  public void testABridgeJavacTakesFromAMethodWithoutTheMissingThrownTypeIsNotReported()
      throws IOException {
    // javac gives `Foo` one bridge `use(Object)` and takes it from `Api.use`, the first method with
    // that descriptor its translation visits (the superclasses, each followed by its interfaces,
    // then the class's own interfaces): the bridge declares no thrown types, as the source-only
    // ABI's does, and `Local.use`'s missing thrown type decides nothing.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(API_AND_MISSING_EXCEPTION);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Local.java",
            LOCAL_THROWING_MISSING_EXCEPTION,
            "Foo.java",
            "package com.facebook.foo; public class Foo"
                + " implements com.facebook.bar.Api<String>, Local<String> {"
                + " @Override public void use(String s) {} }"));
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeJavacTakesFromAMethodWithAMissingThrownTypeIsReported()
      throws IOException {
    // With `Local` first, javac takes the bridge from `Local.use`: the library's bridge declares
    // `MissingException`, and the source-only ABI's does not.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(API_AND_MISSING_EXCEPTION);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Local.java",
            LOCAL_THROWING_MISSING_EXCEPTION,
            "Foo.java",
            "package com.facebook.foo; public class Foo"
                + " implements Local<String>, com.facebook.bar.Api<String> {"
                + " @Override public void use(String s) {} }"));
    String note = assertBridgeFinding("com.facebook.baz.MissingException");
    assertTrue(note, note.contains("Bridge methods: use(java.lang.Object)void\n"));
  }

  /**
   * Class files on the reduced classpath (`com.facebook.bar`) and off it (`com.facebook.baz`)
   * declaring methods whose descriptors name the missing `M` or `ME`.
   */
  private static final ImmutableMap<String, String> LATER_DECLARATION_CLASS_FILES =
      ImmutableMap.<String, String>builder()
          .put("com/facebook/baz/M.java", "package com.facebook.baz; public interface M { }")
          .put(
              "com/facebook/baz/ME.java",
              "package com.facebook.baz; public class ME extends Exception { }")
          .put(
              "com/facebook/bar/C.java",
              "package com.facebook.bar; public interface C { com.facebook.baz.M get(); }")
          .put(
              "com/facebook/bar/CX.java",
              "package com.facebook.bar; public interface CX {"
                  + " com.facebook.baz.M get() throws java.io.IOException; }")
          .put(
              "com/facebook/bar/CB.java",
              "package com.facebook.bar; public abstract class CB {"
                  + " public abstract com.facebook.baz.M get(); }")
          .put(
              "com/facebook/bar/CP.java",
              "package com.facebook.bar; public interface CP {"
                  + " Object take(com.facebook.baz.M m); }")
          .put(
              "com/facebook/bar/CE.java",
              "package com.facebook.bar; public interface CE<T> {"
                  + " void use(T t) throws com.facebook.baz.ME; }")
          .build();

  /** Source supertypes declaring methods whose erasures name the missing `M` or `ME`. */
  private static final ImmutableMap<String, String> LATER_DECLARATION_SOURCES =
      ImmutableMap.<String, String>builder()
          .put(
              "A.java",
              "package com.facebook.foo; public interface A { com.facebook.baz.M get(); }")
          .put(
              "A2.java",
              "package com.facebook.foo; public interface A2 { com.facebook.baz.M get(); }")
          .put(
              "AT.java",
              "package com.facebook.foo; public interface AT {"
                  + " com.facebook.baz.M get() throws java.io.IOException; }")
          .put(
              "SB.java",
              "package com.facebook.foo; public abstract class SB {"
                  + " public abstract com.facebook.baz.M get(); }")
          .put(
              "SBT.java",
              "package com.facebook.foo; public abstract class SBT {"
                  + " public abstract com.facebook.baz.M get() throws java.io.IOException; }")
          .put(
              "AP.java",
              "package com.facebook.foo; public interface AP<T> { T take(com.facebook.baz.M m); }")
          .put(
              "AE.java",
              "package com.facebook.foo; public interface AE<T> {"
                  + " void use(T t) throws com.facebook.baz.ME; }")
          .put(
              "R.java",
              "package com.facebook.foo; public interface R extends com.facebook.baz.M { }")
          .build();

  /** Compiles {@code declaration}, in Foo.java, against the declarations above. */
  private void compileLaterDeclarationCase(String declaration) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(LATER_DECLARATION_CLASS_FILES);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.<String, String>builder()
            .putAll(LATER_DECLARATION_SOURCES)
            .put("Foo.java", "package com.facebook.foo; " + declaration)
            .build());
  }

  @Test
  public void testABridgeWrittenFromALaterClassFileInterfaceMethodIsNotReported()
      throws IOException {
    // javac takes the bridge `get()M` from `A.get`, the first method with that descriptor.
    // Source-only ABI generation cannot compute a bridge to `A.get`, whose return class is
    // missing, and writes it from `C.get`, which a class file declares: the same bridge.
    compileLaterDeclarationCase(
        "public interface Foo extends A, com.facebook.bar.C { @Override R get(); }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeTakenFromAClassFileInterfaceMethodFirstIsNotReported() throws IOException {
    compileLaterDeclarationCase(
        "public interface Foo extends com.facebook.bar.C, A { @Override R get(); }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeOnlyASourceMethodNamingAMissingReturnClassDecidesIsReported()
      throws IOException {
    // No method source-only ABI generation can compute declares `get()M`, so its ABI loses the
    // bridge.
    compileLaterDeclarationCase("public interface Foo extends A { @Override R get(); }");
    assertBridgeFinding("com.facebook.baz.M");
  }

  @Test
  public void testABridgeWrittenFromALaterMethodWithOtherThrownTypesIsReported()
      throws IOException {
    // javac's bridge throws `IOException`, as `AT.get` does; source-only ABI generation writes
    // it from `C.get`, which throws nothing.
    compileLaterDeclarationCase(
        "public interface Foo extends AT, com.facebook.bar.C { @Override R get(); }");
    assertBridgeFinding("com.facebook.baz.M");
  }

  @Test
  public void testABridgeWrittenFromALaterClassFileMethodOfAClassIsNotReported()
      throws IOException {
    // javac takes the bridge from the source superclass's `SB.get`, source-only ABI generation
    // from `C.get`: the same bridge.
    compileLaterDeclarationCase(
        "public class Foo extends SB implements com.facebook.bar.C {"
            + " @Override public R get() { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeToAClassFileSuperclassMethodIsNotReported() throws IOException {
    compileLaterDeclarationCase(
        "public class Foo extends com.facebook.bar.CB {"
            + " @Override public R get() { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeOnlyASourceSuperclassMethodNamingAMissingClassDecidesIsReported()
      throws IOException {
    compileLaterDeclarationCase(
        "public class Foo extends SB { @Override public R get() { return null; } }");
    assertBridgeFinding("com.facebook.baz.M");
  }

  @Test
  public void testABridgeOfAClassWrittenFromALaterMethodWithOtherThrownTypesIsReported()
      throws IOException {
    compileLaterDeclarationCase(
        "public class Foo extends SBT implements com.facebook.bar.C {"
            + " @Override public R get() { return null; } }");
    assertBridgeFinding("com.facebook.baz.M");
  }

  @Test
  public void testABridgeWithAMissingParameterClassWrittenFromALaterClassFileMethodIsNotReported()
      throws IOException {
    compileLaterDeclarationCase(
        "public class Foo implements AP<String>, com.facebook.bar.CP {"
            + " @Override public String take(com.facebook.baz.M m) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeWithAMissingParameterClassTakenFromAClassFileMethodIsNotReported()
      throws IOException {
    compileLaterDeclarationCase(
        "public class Foo implements com.facebook.bar.CP, AP<String> {"
            + " @Override public String take(com.facebook.baz.M m) { return null; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeWithAMissingThrownClassWrittenFromALaterClassFileMethodIsNotReported()
      throws IOException {
    // The class file names `ME`, so source-only ABI generation writes `use(Object)` with the
    // `Exceptions` javac takes from `AE.use`.
    compileLaterDeclarationCase(
        "public class Foo implements AE<String>, com.facebook.bar.CE<String> {"
            + " @Override public void use(String s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeWithAMissingThrownClassTakenFromAClassFileMethodIsNotReported()
      throws IOException {
    compileLaterDeclarationCase(
        "public class Foo implements com.facebook.bar.CE<String>, AE<String> {"
            + " @Override public void use(String s) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeWrittenFromTheFirstLaterMethodWhoseErasureResolvesIsNotReported()
      throws IOException {
    // Source-only ABI generation cannot compute `A2.get` either and writes the bridge from `C.get`.
    compileLaterDeclarationCase(
        "public interface Foo extends A, A2, com.facebook.bar.C { @Override R get(); }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeWrittenFromAFirstResolvedLaterMethodWithOtherThrownTypesIsReported()
      throws IOException {
    // Source-only ABI generation passes over `A2.get` and writes the bridge from `CX.get`, which
    // throws `IOException`; javac's bridge, from `A.get`, throws nothing.
    compileLaterDeclarationCase(
        "public interface Foo extends A, A2, com.facebook.bar.CX { @Override R get(); }");
    assertBridgeFinding("com.facebook.baz.M");
  }

  @Test
  public void testABridgeWrittenFromTheFirstOfTwoResolvedLaterMethodsIsNotReported()
      throws IOException {
    compileLaterDeclarationCase(
        "public interface Foo extends A, com.facebook.bar.C, com.facebook.bar.CX {"
            + " @Override R get(); }");
    assertNoBridgeFindings();
  }

  @Test
  public void testABridgeWrittenFromAFirstResolvedMethodWithOtherThrownTypesIsReported()
      throws IOException {
    // `CX.get` comes before `C.get`, so source-only ABI generation's bridge throws `IOException`.
    compileLaterDeclarationCase(
        "public interface Foo extends A, com.facebook.bar.CX, com.facebook.bar.C {"
            + " @Override R get(); }");
    assertBridgeFinding("com.facebook.baz.M");
  }

  @Test
  public void testAMissingReturnClassOnlyAnOnDemandImportSuppliesIsReported() throws IOException {
    // The on-demand import alone cannot tell source-only ABI generation `M`'s package, whichever
    // method it writes the bridge from.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(LATER_DECLARATION_CLASS_FILES);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "R.java",
            LATER_DECLARATION_SOURCES.get("R.java"),
            "AS.java",
            "package com.facebook.foo; import com.facebook.baz.*; public interface AS { M get(); }",
            "Foo.java",
            "package com.facebook.foo;"
                + " public interface Foo extends AS, com.facebook.bar.C { @Override R get(); }"));
    assertTrue(
        testCompiler.getErrorMessages().toString(),
        testCompiler.getErrorMessages().stream()
            .anyMatch(m -> m.contains("KOSABI_JASABI_STAR_IMPORT: com.facebook.baz.M")));
  }

  /**
   * Class files on the reduced classpath (`com.facebook.bar`) and off it (`com.facebook.baz`) for
   * implementations whose parameters take the missing `Missing` from a type argument.
   */
  private static final ImmutableMap<String, String> TYPE_ARGUMENT_CLASS_FILES =
      ImmutableMap.<String, String>builder()
          .put(
              "com/facebook/baz/Missing.java", "package com.facebook.baz; public class Missing { }")
          .put("com/facebook/baz/Ctx.java", "package com.facebook.baz; public class Ctx { }")
          .put(
              "com/facebook/bar/GenM.java",
              "package com.facebook.bar; public interface GenM { <T> Number m(T t); }")
          .put(
              "com/facebook/bar/GetS.java",
              "package com.facebook.bar; public interface GetS { Number get(String s); }")
          .put(
              "com/facebook/bar/GenA.java",
              "package com.facebook.bar; public interface GenA<A> { <T> Number m(A a, T t); }")
          .put(
              "com/facebook/bar/OCGenA.java",
              "package com.facebook.bar; public abstract class OCGenA {"
                  + " public <T> Number m(com.facebook.baz.Missing a, T t) { return null; } }")
          .put(
              "com/facebook/bar/GetO.java",
              "package com.facebook.bar; public interface GetO { Number get(Object o); }")
          .put(
              "com/facebook/baz/MissingI.java",
              "package com.facebook.baz; public interface MissingI { }")
          .put(
              "com/facebook/bar/GBR.java",
              "package com.facebook.bar; public interface GBR {"
                  + " <T extends Number & Runnable> Number m(T t); }")
          .put(
              "com/facebook/bar/GBM.java",
              "package com.facebook.bar; public interface GBM {"
                  + " <T extends com.facebook.baz.Missing> Number m(T t); }")
          .put(
              "com/facebook/bar/OCBM.java",
              "package com.facebook.bar; public abstract class OCBM {"
                  + " public <T extends com.facebook.baz.Missing> Integer m(T t) {"
                  + " return null; } }")
          .put("com/facebook/baz/Ret.java", "package com.facebook.baz; public class Ret { }")
          .put("com/facebook/baz/Gone.java", "package com.facebook.baz; public class Gone { }")
          .put("com/facebook/bar/Arg.java", "package com.facebook.bar; public class Arg { }")
          .put(
              "com/facebook/bar/S3.java",
              "package com.facebook.bar; public interface S3 {"
                  + " Object take(com.facebook.baz.Missing m); }")
          .put(
              "com/facebook/bar/I.java",
              "package com.facebook.bar; public interface I<T> {"
                  + " Number get(T t, java.util.List<String> l) throws java.io.IOException; }")
          .put(
              "com/facebook/bar/I1.java",
              "package com.facebook.bar; public interface I1<T> {"
                  + " Number get(T t) throws java.io.IOException; }")
          .put(
              "com/facebook/bar/S2.java",
              "package com.facebook.bar; public interface S2<T> { void put(T t, int i); }")
          .put(
              "com/facebook/bar/S4.java",
              "package com.facebook.bar; public interface S4<T> { void put(T t, Integer x); }")
          .put(
              "com/facebook/bar/S1.java",
              "package com.facebook.bar; public interface S1<T> { void put(T t); }")
          .put(
              "com/facebook/bar/OC.java",
              "package com.facebook.bar; public abstract class OC {"
                  + " public void put(com.facebook.baz.Missing m) {} }")
          .put(
              "com/facebook/bar/BinWild.java",
              "package com.facebook.bar; public interface BinWild<T> { Number get(T t,"
                  + " java.util.List<? extends Number> l) throws java.io.IOException; }")
          .put(
              "com/facebook/bar/BinCtx.java",
              "package com.facebook.bar; public interface BinCtx<T> {"
                  + " Number get(T t, java.util.List<com.facebook.baz.Ctx> l)"
                  + " throws java.io.IOException; }")
          .put(
              "com/facebook/bar/BinBound.java",
              "package com.facebook.bar; public interface BinBound<T> {"
                  + " <X extends Number & Runnable> Number get(T t, String s)"
                  + " throws java.io.IOException; }")
          .put(
              "com/facebook/bar/ArrDefault.java",
              "package com.facebook.bar; public interface ArrDefault {"
                  + " default Integer get(boolean[] a, java.util.List<String> l) { return 0; } }")
          .put(
              "com/facebook/bar/BinGen.java",
              "package com.facebook.bar; public interface BinGen<A> {"
                  + " <T extends Number> Number get(A a, T t) throws java.io.IOException; }")
          .put(
              "com/facebook/bar/BinSer.java",
              "package com.facebook.bar; public class BinSer { public java.io.Serializable"
                  + " get(com.facebook.baz.Missing m) { return null; } }")
          .put(
              "com/facebook/bar/WildDefault.java",
              "package com.facebook.bar; public interface WildDefault {"
                  + " default String get(java.util.List<? super String> l) { return \"\"; } }")
          .put(
              "com/facebook/bar/PlainDefault.java",
              "package com.facebook.bar; public interface PlainDefault {"
                  + " default String get(java.util.List<String> l) { return \"\"; } }")
          .put(
              "com/facebook/bar/S2Src.java",
              "package com.facebook.bar; public interface S2Src<T> { void set(T t, Object o); }")
          .put(
              "com/facebook/bar/BinPair.java",
              "package com.facebook.bar; public interface BinPair<T, V> { void put(T t, V v); }")
          .put(
              "com/facebook/bar/BinTwo.java",
              "package com.facebook.bar; public interface BinTwo<T> {"
                  + " Number get(T t, Integer x) throws java.io.IOException; }")
          .put(
              "com/facebook/bar/GetBase.java",
              "package com.facebook.bar; public class GetBase {"
                  + " public Number get(com.facebook.baz.Missing m, Integer x) { return 0; } }")
          .put(
              "com/facebook/bar/S5.java",
              "package com.facebook.bar; public interface S5<T, U> { void put(T t, U u); }")
          .put(
              "com/facebook/bar/Envelope.java",
              "package com.facebook.bar; public class Envelope<E> { public class Member { } }")
          .put(
              "com/facebook/bar/BinEnv.java",
              "package com.facebook.bar; public interface BinEnv<T> {"
                  + " Number get(T t, Envelope<String>.Member m) throws java.io.IOException; }")
          .put(
              "com/facebook/bar/BinRaw.java",
              "package com.facebook.bar; @SuppressWarnings(\"rawtypes\") public interface BinRaw<T>"
                  + " { Number get(T t, java.util.List l) throws java.io.IOException; }")
          .put(
              "com/facebook/bar/CBase.java",
              "package com.facebook.bar; public class CBase {"
                  + " public Integer get(com.facebook.baz.Missing m, java.util.List<String> l) {"
                  + " return 0; } }")
          .put(
              "com/facebook/bar/CProt.java",
              "package com.facebook.bar; public class CProt {"
                  + " protected Integer get(com.facebook.baz.Missing m, java.util.List<String> l) {"
                  + " return 0; } }")
          .put(
              "com/facebook/bar/Setter.java",
              "package com.facebook.bar; public interface Setter<T> { void set(T v); }")
          .put(
              "com/facebook/bar/CImpl.java",
              "package com.facebook.bar; public class CImpl {"
                  + " public Integer get(com.facebook.baz.Missing m) { return 0; } }")
          .build();

  /** Compiles the sources {@code namesAndSources} lists, name then source, against those. */
  private void compileTypeArgumentCase(String... namesAndSources) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(TYPE_ARGUMENT_CLASS_FILES);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    ImmutableMap.Builder<String, String> sources = ImmutableMap.builder();
    for (int i = 0; i < namesAndSources.length; i += 2) {
      sources.put(namesAndSources[i], "package com.facebook.foo; " + namesAndSources[i + 1]);
    }
    compileWithValidation(sources.build());
  }

  @Test
  public void testAnEarlierOverloadWhoseResolvedTypeArgumentDiffersIsNotReported()
      throws IOException {
    // `List<Integer>` and `List<String>` keep `get(boolean, List<Integer>)` apart from the later
    // `get(Missing, List<String>)` while `Missing` is missing: javac enters both, and the
    // source-only ABI keeps the bridge `get(Object, List)Number`.
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; import com.facebook.baz.Missing;"
            + " public class Foo implements com.facebook.bar.I<Missing> {"
            + " public Number get(boolean b, List<Integer> l) { return 0; }"
            + " @Override public Integer get(Missing m, List<String> l) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnEarlierOverloadWithTheSameResolvedTypeArgumentsIsReported() throws IOException {
    // `get(boolean, List<String>)` has the same arguments as the later `get(Missing, List<String>)`
    // while `Missing` is missing, so javac does not enter the implementation, and the source-only
    // ABI loses the bridge `get(Object, List)Number`.
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; import com.facebook.baz.Missing;"
            + " public class Foo implements com.facebook.bar.I<Missing> {"
            + " public Number get(boolean b, List<String> l) { return 0; }"
            + " @Override public Integer get(Missing m, List<String> l) { return 0; } }");
    String note = assertBridgeFinding("com.facebook.baz.Missing");
    assertTrue(note, note.contains("Bridge methods: get(java.lang.Object,java.util.List)"));
  }

  @Test
  public void testATypeArgumentPassedThroughAnotherInterfaceIsReported() throws IOException {
    // `Alias` passes `Missing` to `I`; as without it, the earlier `get(boolean, List<String>)`
    // drops the implementation.
    compileTypeArgumentCase(
        "Alias.java",
        "public interface Alias extends com.facebook.bar.I<com.facebook.baz.Missing> { }",
        "Foo.java",
        "import java.util.List; import com.facebook.baz.Missing;"
            + " public class Foo implements Alias {"
            + " public Number get(boolean b, List<String> l) { return 0; }"
            + " @Override public Integer get(Missing m, List<String> l) { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testALaterOverloadThatMatchesOnlyThroughItsOwnMissingClassIsLeftToTheSameNameCheck()
      throws IOException {
    // The source-only ABI loses the bridge `put(Object, int)` to the later `put(Ctx, int)`, but
    // `Ctx` decides it: `Missing`'s provider alone leaves the bridge lost and `Ctx`'s restores it,
    // so the check of same-name methods reports it.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " @Override public void put(com.facebook.baz.Missing m, int i) {}"
            + " public void put(com.facebook.baz.Ctx c, int i) {} }");
    assertBridgeFinding("com.facebook.baz.Ctx");
  }

  @Test
  public void testALaterOverloadThatTheTypeArgumentTellsApartIsReported() throws IOException {
    // `put(String, Ctx)` comes after the implementation and names a missing class itself; the
    // source-only ABI loses the bridge `put(Object, Integer)`, and `Missing`'s provider alone
    // restores it.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.S4<com.facebook.baz.Missing> {"
            + " @Override public void put(com.facebook.baz.Missing m, Integer x) {}"
            + " public void put(String s, com.facebook.baz.Ctx c) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnEarlierOverloadNamingAMissingClassReportsOnlyTheTypeArgument()
      throws IOException {
    // `handle(Object, Ctx)` drops the later implementation `handle(Missing, Integer)`; the
    // providers
    // of `Missing` and of `Ctx` each restore the bridge `handle(Object, Integer)`, and the finding
    // names the type argument.
    compileTypeArgumentCase(
        "Handler.java",
        "public abstract class Handler<T> { public abstract void handle(T call, Integer ix); }",
        "Foo.java",
        "public class Foo extends Handler<com.facebook.baz.Missing> {"
            + " public void handle(Object call, com.facebook.baz.Ctx params) {}"
            + " @Override public void handle(com.facebook.baz.Missing call, Integer ix) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnOverloadOfAnImplementationThatNamesTheMissingClassItselfIsNotReportedHere()
      throws IOException {
    // `S3.take(Missing)` names `Missing` itself, not through a type argument: the check of
    // same-name methods reports the overload that drops `take(Missing)`.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.S3 {"
            + " public String take(String s) { return null; }"
            + " @Override public String take(com.facebook.baz.Missing m) { return null; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnInheritedImplementationThatAMethodOfTheClassReplacesIsReported()
      throws IOException {
    // While `Missing` is missing, javac takes `Foo.put(String, int)` to override the inherited
    // `O.put(Missing, int)`, which leaves `Foo`'s members; source-only ABI generation finds no
    // implementation in a class file and loses the bridge `put(Object, int)`.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, int i) {} }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " public void put(String s, int i) {} }");
    String note = assertBridgeFinding("com.facebook.baz.Missing");
    assertTrue(note, note.contains("Bridge methods: put(java.lang.Object,int)void\n"));
  }

  @Test
  public void testAnInheritedImplementationThatAPrivateMethodOfTheClassReplacesIsReported()
      throws IOException {
    // javac's member closure takes the private `put(String, int)` to override `O.put(Missing,
    // int)` too: it does not look at the overriding method's modifiers.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, int i) {} }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " private void put(String s, int i) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAStaticMethodOfTheClassLeavesTheBridgeUnchecked() throws IOException {
    // Not modelled: static methods.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, int i) {} }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " public static void put(String s, int i) {} }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnInheritedImplementationThatAClassFileBetweenReplacesIsReported()
      throws IOException {
    // In a mixed module, javac reads the module's Kotlin classes as class files: `Mid` comes from a
    // class file and replaces the implementation of its source superclass `O`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    String o =
        "package com.facebook.foo; public abstract class O {"
            + " public void put(com.facebook.baz.Missing m, int i) {} }";
    withClasspath(
        ImmutableMap.<String, String>builder()
            .putAll(TYPE_ARGUMENT_CLASS_FILES)
            .put("com/facebook/foo/O.java", o)
            .put(
                "com/facebook/bar/Mid.java",
                "package com.facebook.bar; public abstract class Mid extends com.facebook.foo.O {"
                    + " public void put(String s, int i) {} }")
            .build());
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "O.java",
            o,
            "Foo.java",
            "package com.facebook.foo; public class Foo extends com.facebook.bar.Mid"
                + " implements com.facebook.bar.S2<com.facebook.baz.Missing> { }"));
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAClassFileBetweenWhoseOverloadNamesAMissingClassDoesNotReplaceTheImplementation()
      throws IOException {
    // A class file names `Ctx` by its binary name, which javac matches only to `Ctx` itself, so
    // `Mid.put(String, Ctx)` does not replace `O.put(Missing, Integer)`: the source-only ABI keeps
    // the bridge `put(Object, Integer)`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    String o =
        "package com.facebook.foo; public abstract class O {"
            + " public void put(com.facebook.baz.Missing m, Integer x) {} }";
    withClasspath(
        ImmutableMap.<String, String>builder()
            .putAll(TYPE_ARGUMENT_CLASS_FILES)
            .put("com/facebook/foo/O.java", o)
            .put(
                "com/facebook/bar/Mid.java",
                "package com.facebook.bar; public abstract class Mid extends com.facebook.foo.O {"
                    + " public void put(String s, com.facebook.baz.Ctx c) {} }")
            .build());
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "O.java",
            o,
            "Foo.java",
            "package com.facebook.foo; public class Foo extends com.facebook.bar.Mid"
                + " implements com.facebook.bar.S4<com.facebook.baz.Missing> { }"));
    assertNoBridgeFindings();
  }

  @Test
  public void testAClassFileBetweenReplacingTheImplementationNamesOnlyTheImplementationsClasses()
      throws IOException {
    // `O.put(Missing, Missing)` matches `Mid.put(String, Ctx)` through its own error types, so the
    // source-only ABI loses the bridge; `Missing`'s provider restores it, and `Ctx`, which a class
    // file names, decides nothing.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    String o =
        "package com.facebook.foo; public abstract class O {"
            + " public void put(com.facebook.baz.Missing m, com.facebook.baz.Missing n) {} }";
    withClasspath(
        ImmutableMap.<String, String>builder()
            .putAll(TYPE_ARGUMENT_CLASS_FILES)
            .put("com/facebook/foo/O.java", o)
            .put(
                "com/facebook/bar/Mid.java",
                "package com.facebook.bar; public abstract class Mid extends com.facebook.foo.O {"
                    + " public void put(String s, com.facebook.baz.Ctx c) {} }")
            .build());
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "O.java",
            o,
            "Foo.java",
            "package com.facebook.foo; public class Foo extends com.facebook.bar.Mid implements"
                + " com.facebook.bar.S5<com.facebook.baz.Missing, com.facebook.baz.Missing> { }"));
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testASourceClassBetweenWhoseOverloadNamesAMissingClassReplacesTheImplementation()
      throws IOException {
    // A source names `Ctx`, so javac has only an error type for it: `Mid.put(String, Ctx)` replaces
    // `O.put(Missing, Integer)`, and the source-only ABI loses the bridge; `Missing`'s provider
    // alone tells the two apart.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, Integer x) {} }",
        "Mid.java",
        "public abstract class Mid extends O {"
            + " public void put(String s, com.facebook.baz.Ctx c) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S4<com.facebook.baz.Missing> {"
            + " }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void
      testAMethodOfTheClassThatMatchesOnlyThroughItsOwnMissingClassIsLeftToTheSameNameCheck()
          throws IOException {
    // `Foo.put(Ctx, int)` replaces `O.put(Missing, int)` on the reduced classpath while either
    // class is missing, so the check of same-name methods names both.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, int i) {} }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Ctx c, int i) {} }");
    assertBridgeFinding("com.facebook.baz.Ctx, com.facebook.baz.Missing");
  }

  /** Compiles {@code sources}, given whole, against the type-argument class files. */
  private void compileTypeArgumentSources(Map<String, String> sources) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(TYPE_ARGUMENT_CLASS_FILES);
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(sources);
  }

  private static final String MISSING_SETTER_BASE =
      "public abstract class XO { public void put(com.facebook.baz.Missing m, int i) {} }";

  @Test
  public void testAPrivateMethodOfAClassBetweenDoesNotReplaceTheImplementation()
      throws IOException {
    // `Foo` does not inherit the private `Mid.put(String, int)` (Symbol.isInheritedIn), so javac
    // keeps `XO.put(Missing, int)` among `Foo`'s members and the source-only ABI keeps the bridge.
    compileTypeArgumentCase(
        "XO.java",
        MISSING_SETTER_BASE,
        "Mid.java",
        "public abstract class Mid extends XO { private void put(String s, int i) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPackagePrivateMethodOfAClassBetweenInAnotherPackageDoesNotReplaceIt()
      throws IOException {
    compileTypeArgumentSources(
        ImmutableMap.of(
            "XO.java",
            "package com.facebook.foo; " + MISSING_SETTER_BASE,
            "a/Mid.java",
            "package com.facebook.foo.a; public abstract class Mid extends com.facebook.foo.XO {"
                + " void put(String s, int i) {} }",
            "b/Foo.java",
            "package com.facebook.foo.b; public class Foo extends com.facebook.foo.a.Mid"
                + " implements com.facebook.bar.S2<com.facebook.baz.Missing> { }"));
    assertNoBridgeFindings();
  }

  @Test
  public void testAPackagePrivateMethodOfAClassBetweenInThePackageReplacesTheImplementation()
      throws IOException {
    compileTypeArgumentCase(
        "XO.java",
        MISSING_SETTER_BASE,
        "Mid.java",
        "public abstract class Mid extends XO { void put(String s, int i) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAPublicMethodOfAClassBetweenReplacesTheImplementation() throws IOException {
    compileTypeArgumentCase(
        "XO.java",
        MISSING_SETTER_BASE,
        "Mid.java",
        "public abstract class Mid extends XO { public void put(String s, int i) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAStaticMethodOfAClassBetweenLeavesTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "XO.java",
        MISSING_SETTER_BASE,
        "Mid.java",
        "public abstract class Mid extends XO { public static void put(String s, int i) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnEarlierStaticOverloadLeavesTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.I1<com.facebook.baz.Missing> {"
            + " public static Integer get(boolean b) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAGenericOverloadOfAGenericImplementationLeavesTheBridgeUnchecked()
      throws IOException {
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent { public <T extends Number> Integer get(com.facebook.baz.Missing m, T"
            + " t) { return 0; } }",
        "Foo.java",
        "public class Foo extends Parent"
            + " implements com.facebook.bar.BinGen<com.facebook.baz.Missing> {"
            + " public <T extends Number> void get(boolean b, Number n) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAClassFileImplementationWithAnotherReferenceReturnLeavesTheBridgeUnchecked()
      throws IOException {
    // Source-only ABI generation accepts `BinSer.get`'s `Serializable` return for the bridged
    // method's `Number` (ElementsExtendedImpl.returnTypeSubstitutable).
    compileTypeArgumentCase(
        "SupSer.java",
        "public class SupSer extends com.facebook.bar.BinSer {"
            + " @Override public Integer get(com.facebook.baz.Missing m) { return 0; } }",
        "Foo.java",
        "public class Foo extends SupSer"
            + " implements com.facebook.bar.I1<com.facebook.baz.Missing> {"
            + " public void get(boolean b) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAMissingClassInTheBoundOfATypeVariableLeavesTheBridgeUnchecked()
      throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo<U extends java.util.List<com.facebook.baz.Ctx>>"
            + " implements com.facebook.bar.BinPair<com.facebook.baz.Missing, U> {"
            + " public void put(boolean b, U u) {}"
            + " @Override public void put(com.facebook.baz.Missing m, U u) {} }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnEarlierOverloadWhoseEnclosingTypeArgumentDiffersIsNotReported()
      throws IOException {
    // `Envelope<Integer>.Member` and `Envelope<String>.Member` differ in their enclosing type.
    compileTypeArgumentCase(
        "Foo.java",
        "import com.facebook.bar.Envelope;"
            + " public class Foo implements com.facebook.bar.BinEnv<com.facebook.baz.Missing> {"
            + " public Number get(boolean b, Envelope<Integer>.Member m) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m, Envelope<String>.Member e)"
            + " { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnEarlierOverloadWithTheSameEnclosingTypeArgumentIsReported() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "import com.facebook.bar.Envelope;"
            + " public class Foo implements com.facebook.bar.BinEnv<com.facebook.baz.Missing> {"
            + " public Number get(boolean b, Envelope<String>.Member m) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m, Envelope<String>.Member e)"
            + " { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnEarlierGenericOverloadDoesNotDropANonGenericImplementation()
      throws IOException {
    // Not modelled: generic methods.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.I1<com.facebook.baz.Missing> {"
            + " public <M extends Number> Integer get(boolean b) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnEarlierNonGenericOverloadDropsTheImplementation() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.I1<com.facebook.baz.Missing> {"
            + " public Integer get(boolean b) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m) { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnImplementationAClassFileSuperclassDeclaresIsFoundAgain() throws IOException {
    // The earlier `get(boolean, List<String>)` takes the implementation away, but source-only ABI
    // generation finds `CBase.get(Missing, List<String>)` in the class file of `CBase`.
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; public class Foo extends com.facebook.bar.CBase"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " public Number get(boolean b, List<String> l) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m, List<String> l)"
            + " { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnImplementationFoundAgainBehindAPrivateEarlierOverloadIsNotReported()
      throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; public class Foo extends com.facebook.bar.CBase"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " private Number get(boolean b, List<String> l) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m, List<String> l)"
            + " { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnImplementationFoundAgainBehindAnOverloadNamingAMissingClassIsNotReported()
      throws IOException {
    // The earlier private `get(String, Ctx)` names a missing class itself; source-only ABI
    // generation still gives `Foo` the bridge `get(Object, Integer)`, as javac does.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.bar.GetBase implements"
            + " com.facebook.bar.BinTwo<com.facebook.baz.Missing> { private Number get(String s,"
            + " com.facebook.baz.Ctx c) { return 0; } @Override public Number"
            + " get(com.facebook.baz.Missing m, Integer x) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnImplementationAClassFileCouldSupplyLeavesTheBridgeUnchecked()
      throws IOException {
    // Source-only ABI generation takes `CProt.get` once no method of `Foo`'s members is taken,
    // and its bridge is then protected where javac's is public.
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; public class Foo extends com.facebook.bar.CProt"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " public Number get(boolean b, List<String> l) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m, List<String> l)"
            + " { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testARawParameterLeavesTheBridgeUnchecked() throws IOException {
    // Not modelled: `get(boolean, List)` is a subsignature of the erasure of
    // `get(Missing, List<String>)` (Types.isSubSignature).
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent {"
            + " public Integer get(com.facebook.baz.Missing m, java.util.List<String> l)"
            + " { return 0; } }",
        "Foo.java",
        "@SuppressWarnings(\"rawtypes\") public class Foo extends Parent"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " public void get(boolean b, java.util.List l) {} }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnOverloadThatAnErasedImplementationDoesNotTakeLeavesItAlone()
      throws IOException {
    // `get(boolean, List<String>)` is no subsignature of `get(Missing, List)`: the erasure goes one
    // way only.
    compileTypeArgumentCase(
        "Parent.java",
        "@SuppressWarnings(\"rawtypes\") public abstract class Parent {"
            + " public Number get(com.facebook.baz.Missing m, java.util.List l) { return 0; } }",
        "Foo.java",
        "public class Foo extends Parent implements"
            + " com.facebook.bar.BinRaw<com.facebook.baz.Missing> { public Number get(boolean b,"
            + " java.util.List<String> l) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testASourceMethodWithAnArrayParameterLeavesTheBridgeUnchecked() throws IOException {
    // Not modelled: arrays. (Source-only ABI generation takes `Mid.put(String[])` as the
    // implementation, ElementsExtendedImpl.standsInForDroppedOverload, and keeps the bridge.)
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m) {} }",
        "Mid.java",
        "public abstract class Mid extends O { public void put(String[] s) {} }",
        "Foo.java",
        "public class Foo extends Mid implements com.facebook.bar.S1<com.facebook.baz.Missing> {"
            + " }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAClassFileMethodWithAnArrayParameterTakesAwayASourceImplementation()
      throws IOException {
    // While `Missing` is missing, the class-file `Mid.put(String[])` overrides `O.put(Missing)`;
    // a class-file method never stands in, and a source implementation is not found again, so
    // the bridge has no implementation.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    String o =
        "package com.facebook.foo; public abstract class O {"
            + " public void put(com.facebook.baz.Missing m) {} }";
    withClasspath(
        ImmutableMap.<String, String>builder()
            .putAll(TYPE_ARGUMENT_CLASS_FILES)
            .put("com/facebook/foo/O.java", o)
            .put(
                "com/facebook/bar/Mid.java",
                "package com.facebook.bar; public abstract class Mid extends com.facebook.foo.O {"
                    + " public void put(String[] s) {} }")
            .build());
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "O.java",
            o,
            "Foo.java",
            "package com.facebook.foo; public class Foo extends com.facebook.bar.Mid"
                + " implements com.facebook.bar.S1<com.facebook.baz.Missing> { }"));
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnArrayOverloadBesideAScalarOneLeavesTheBridgeUnchecked() throws IOException {
    // Not modelled: arrays. The scalar overload alone takes the implementation away; with the
    // array overload source-only ABI generation keeps the bridge.
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent {"
            + " public Integer get(com.facebook.baz.Missing m, java.util.List<String> l)"
            + " { return 0; } }",
        "Foo.java",
        "import java.util.List; public class Foo extends Parent"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " public void get(boolean b, List<String> v) {}"
            + " public Integer get(boolean[] a, List<String> v) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAnArrayOverloadBeforeAScalarOneLeavesTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent {"
            + " public Integer get(com.facebook.baz.Missing m, java.util.List<String> l)"
            + " { return 0; } }",
        "Foo.java",
        "import java.util.List; public class Foo extends Parent"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " public Integer get(boolean[] a, List<String> v) { return 0; }"
            + " public void get(boolean b, List<String> v) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testRawArrayAndScalarOverloadsLeaveTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent {"
            + " public Integer get(com.facebook.baz.Missing m, java.util.List<String> l)"
            + " { return 0; } }",
        "Foo.java",
        "@SuppressWarnings(\"rawtypes\") public class Foo extends Parent"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " public void get(boolean b, java.util.List v) {}"
            + " public Integer get(boolean[] a, java.util.List v) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAVarargsOverloadLeavesTheBridgeUnchecked() throws IOException {
    // A varargs parameter is an array, so the array rule covers it.
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent { public Integer get(com.facebook.baz.Missing m) { return 0; } }",
        "Foo.java",
        "public class Foo extends Parent"
            + " implements com.facebook.bar.I1<com.facebook.baz.Missing> {"
            + " public Integer get(boolean... b) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAWildcardParameterLeavesTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; public class Foo"
            + " implements com.facebook.bar.BinWild<com.facebook.baz.Missing> {"
            + " public Number get(boolean b, List<? extends Number> l) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m, List<? extends Number> l)"
            + " { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAMissingClassInsideAParameterizedTypeLeavesTheBridgeUnchecked()
      throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; public class Foo"
            + " implements com.facebook.bar.BinCtx<com.facebook.baz.Missing> {"
            + " public Number get(boolean b, List<com.facebook.baz.Ctx> l) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m,"
            + " List<com.facebook.baz.Ctx> l) { return 0; } }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAGenericOverloadWithSeveralBoundsLeavesTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.BinBound<com.facebook.baz.Missing> {"
            + " public <X extends Number & Runnable> Number get(boolean b, String s) { return 0; }"
            + " @Override public <X extends Number & Runnable> Integer"
            + " get(com.facebook.baz.Missing m, String s) { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testATypeVariableWithAnIntersectionBoundLeavesTheBridgeUnchecked()
      throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo<U extends Number & Runnable>"
            + " implements com.facebook.bar.BinPair<com.facebook.baz.Missing, U> {"
            + " public void put(boolean b, U u) {}"
            + " @Override public void put(com.facebook.baz.Missing m, U u) {} }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnArrayParameterOfAnInterfaceMethodLeavesTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent {"
            + " public Integer get(com.facebook.baz.Missing m, java.util.List<String> l)"
            + " { return 0; } }",
        "Foo.java",
        "import java.util.List; public class Foo extends Parent implements"
            + " com.facebook.bar.I<com.facebook.baz.Missing>, com.facebook.bar.ArrDefault { public"
            + " void get(boolean b, List<String> v) {} }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAMethodTakingTheErasureOfATypeVariableReplacesTheImplementation()
      throws IOException {
    // `put(String, Number)` is a subsignature of the erasure of `put(Missing, V)`, V bounded by
    // `Number` (Types.isSubSignature).
    compileTypeArgumentCase(
        "O.java",
        "public class O<U extends Number> { public void put(com.facebook.baz.Missing m, U u) {} }",
        "Foo.java",
        "public class Foo<V extends Number> extends O<V>"
            + " implements com.facebook.bar.BinPair<com.facebook.baz.Missing, V> {"
            + " public void put(String s, Number n) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAMethodNotTakingTheErasureOfATypeVariableLeavesTheImplementation()
      throws IOException {
    compileTypeArgumentCase(
        "O.java",
        "public class O<U extends Number> { public void put(com.facebook.baz.Missing m, U u) {} }",
        "Foo.java",
        "public class Foo<V extends Number> extends O<V>"
            + " implements com.facebook.bar.BinPair<com.facebook.baz.Missing, V> {"
            + " public void put(String s, Integer n) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAWildcardInAnUnrelatedSameNameMethodLeavesTheBridgeUnchecked()
      throws IOException {
    // The decision covers every method with the name and arity, including one that can never
    // match the implementation, such as an interface's `get(List<? super String>)`.
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent { public Integer get(com.facebook.baz.Missing m) { return 0; } }",
        "Foo.java",
        "public class Foo extends Parent implements"
            + " com.facebook.bar.I1<com.facebook.baz.Missing>, com.facebook.bar.WildDefault {"
            + " public void get(boolean b) {} }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnUnrelatedSameNameMethodWithoutAWildcardLeavesTheCheckOn() throws IOException {
    compileTypeArgumentCase(
        "Parent.java",
        "public class Parent { public Integer get(com.facebook.baz.Missing m) { return 0; } }",
        "Foo.java",
        "public class Foo extends Parent implements"
            + " com.facebook.bar.I1<com.facebook.baz.Missing>, com.facebook.bar.PlainDefault {"
            + " public void get(boolean b) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAWildcardOverloadBeforeTheImplementationLeavesTheBridgeUnchecked()
      throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.S2Src<com.facebook.baz.Missing> {"
            + " public void set(java.util.List<?> l, Object o) {}"
            + " @Override public void set(com.facebook.baz.Missing c, Object o) {} }");
    // The check of same-name methods reports it.
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAParameterizedOverloadBeforeTheImplementationIsReported() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.S2Src<com.facebook.baz.Missing> {"
            + " public void set(java.util.List<String> l, Object o) {}"
            + " @Override public void set(com.facebook.baz.Missing c, Object o) {} }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAMissingSuperclassIsReportedWhateverTheOverloads() throws IOException {
    // The silence for constructs the type-argument clause does not model leaves the
    // missing-supertype rule alone.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.baz.Missing"
            + " implements com.facebook.bar.I1<com.facebook.baz.Ctx> {"
            + " public Integer get(boolean[] a) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Ctx c) { return 0; } }");
    assertBridgeFinding("com.facebook.baz.Missing");
  }

  @Test
  public void testAnInheritedImplementationThatNoMethodOfTheClassCanReplaceIsNotReported()
      throws IOException {
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, int i) {} }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " public void put(String s, long l) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPrivateMethodOfASourceInterfaceDoesNotTakeTheImplementationsPlace()
      throws IOException {
    compileTypeArgumentCase(
        "PI.java",
        "public interface PI<T> { Number get(T t) throws java.io.IOException;"
            + " private void get(int i) {} }",
        "Foo.java",
        "public class Foo implements PI<com.facebook.baz.Missing> {"
            + " @Override public Integer get(com.facebook.baz.Missing m) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAStaticMethodOfASourceInterfaceDoesNotTakeTheImplementationsPlace()
      throws IOException {
    compileTypeArgumentCase(
        "SI.java",
        "public interface SI<T> { Number get(T t) throws java.io.IOException;"
            + " static void get(int i) {} }",
        "Foo.java",
        "public class Foo implements SI<com.facebook.baz.Missing> {"
            + " @Override public Integer get(com.facebook.baz.Missing m) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAStaticMethodOfASourceSuperclassDoesNotTakeTheImplementationsPlace()
      throws IOException {
    compileTypeArgumentCase(
        "SC.java",
        "public abstract class SC<T> { public abstract Number get(T t) throws java.io.IOException;"
            + " public static void get(int i) {} }",
        "Foo.java",
        "public class Foo extends SC<com.facebook.baz.Missing> {"
            + " @Override public Integer get(com.facebook.baz.Missing m) { return 0; } }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPrivateOverloadNextToAClassFileImplementationIsNotReported() throws IOException {
    // Source-only ABI generation finds the implementation in the class file of `CImpl`.
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo extends com.facebook.bar.CImpl"
            + " implements com.facebook.bar.I1<com.facebook.baz.Missing> {"
            + " private void get(int i) {} }");
    assertNoBridgeFindings();
  }

  /**
   * Compiles `Foo`, which implements `Setter<Missing>` with `set(Missing)`, below the source
   * supertype {@code base}, which declares `set(Long)`. Source-only ABI generation matches a
   * parameter that names a missing class only to one that names the same class, so `set(Long)`
   * never takes the implementation's place, whatever its modifiers.
   */
  private void assertSupertypeOverloadIsNotReported(String base, String relation)
      throws IOException {
    compileTypeArgumentCase(
        "Base.java",
        base,
        "Foo.java",
        "public class Foo " + relation + " { public void set(com.facebook.baz.Missing r) {} }");
    assertNoBridgeFindings();
  }

  @Test
  public void testAPrivateOverloadOfASourceSuperclassIsNotReported() throws IOException {
    assertSupertypeOverloadIsNotReported(
        "class Base { private void set(Long v) {} }",
        "extends Base implements com.facebook.bar.Setter<com.facebook.baz.Missing>");
  }

  @Test
  public void testAPublicOverloadOfASourceSuperclassIsNotReported() throws IOException {
    // `Base` is public, so `Foo` needs no access bridge for `set(Long)`.
    assertSupertypeOverloadIsNotReported(
        "public class Base { public void set(Long v) {} }",
        "extends Base implements com.facebook.bar.Setter<com.facebook.baz.Missing>");
  }

  @Test
  public void testAStaticOverloadOfASourceSuperclassIsNotReported() throws IOException {
    assertSupertypeOverloadIsNotReported(
        "class Base { public static void set(Long v) {} }",
        "extends Base implements com.facebook.bar.Setter<com.facebook.baz.Missing>");
  }

  @Test
  public void testAStaticOverloadOfASourceInterfaceIsNotReported() throws IOException {
    assertSupertypeOverloadIsNotReported(
        "interface Base { static void set(Long v) {} }",
        "implements Base, com.facebook.bar.Setter<com.facebook.baz.Missing>");
  }

  @Test
  public void testADefaultOverloadOfASourceInterfaceIsNotReported() throws IOException {
    assertSupertypeOverloadIsNotReported(
        "interface Base { default void set(Long v) {} }",
        "implements Base, com.facebook.bar.Setter<com.facebook.baz.Missing>");
  }

  @Test
  public void testIsInheritedInFollowsJavacMembership() throws IOException {
    initCompiler(
        ImmutableMap.of(
            "p1/A.java",
            "package p1; public class A { private void a() {} public static void s() {}"
                + " public void pub() {} protected void prot() {} void pkg() {} }",
            "p1/I.java",
            "package p1; public interface I { static void is() {} default void d() {} }",
            "p1/B.java",
            "package p1; public class B extends A implements I { }",
            "p2/C.java",
            "package p2; public class C extends p1.B { }",
            "p1/E.java",
            "package p1; public class E extends p2.C { }"));
    TypeElement a = elements.getTypeElement("p1.A");
    TypeElement i = elements.getTypeElement("p1.I");
    TypeElement b = elements.getTypeElement("p1.B");
    TypeElement c = elements.getTypeElement("p2.C");
    TypeElement e = elements.getTypeElement("p1.E");
    assertTrue(InterfaceValidator.isInheritedIn(elements, findMethod("a", a), a));
    assertFalse(InterfaceValidator.isInheritedIn(elements, findMethod("a", a), b));
    assertTrue(InterfaceValidator.isInheritedIn(elements, findMethod("s", a), b));
    assertFalse(InterfaceValidator.isInheritedIn(elements, findMethod("is", i), b));
    assertTrue(InterfaceValidator.isInheritedIn(elements, findMethod("d", i), b));
    assertTrue(InterfaceValidator.isInheritedIn(elements, findMethod("pub", a), c));
    assertTrue(InterfaceValidator.isInheritedIn(elements, findMethod("prot", a), c));
    assertTrue(InterfaceValidator.isInheritedIn(elements, findMethod("pkg", a), b));
    // Package access ends at `C`, in another package, even though `E` is back in `p1`.
    assertFalse(InterfaceValidator.isInheritedIn(elements, findMethod("pkg", a), c));
    assertFalse(InterfaceValidator.isInheritedIn(elements, findMethod("pkg", a), e));
  }

  /** Compiles a source method bridged through a parameter array {@code depth} deep. */
  private void assertDeepArrayBridgeIsReported(int depth) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java", "package com.facebook.baz; public class Missing { }"));
    testCompiler.setAllowCompilationErrors(true);
    String array = "com.facebook.baz.Missing" + "[]".repeat(depth);
    compileWithValidation(
        ImmutableMap.of(
            "Local.java",
            "package com.facebook.foo; interface Local<T> { T use(" + array + " m); }",
            "Foo.java",
            "package com.facebook.foo; public class Foo implements Local<String> {"
                + " @Override public String use("
                + array
                + " m) { return null; } }"));
    String note = assertBridgeFinding("com.facebook.baz.Missing");
    assertTrue(note, note.contains("Bridge methods: use(" + array + ")java.lang.Object\n"));
  }

  @Test
  public void testABridgeThroughAnArrayFifteenDeepIsReported() throws IOException {
    assertDeepArrayBridgeIsReported(15);
  }

  @Test
  public void testABridgeThroughAnArraySixteenDeepIsReported() throws IOException {
    assertDeepArrayBridgeIsReported(16);
  }

  @Test
  public void testABridgeThroughAnArraySeventeenDeepIsReported() throws IOException {
    assertDeepArrayBridgeIsReported(17);
  }

  @Test
  public void testErasedClassFollowsWildcardsIntersectionsTypeVariablesAndDeepArrays()
      throws IOException {
    initCompiler(
        ImmutableMap.of(
            "Foo.java",
            "package com.facebook.foo;"
                + " public class Foo<T extends Number & Runnable, U extends T> { }"));
    TypeElement foo = elements.getTypeElement("com.facebook.foo.Foo");
    TypeElement number = elements.getTypeElement("java.lang.Number");
    TypeMirror numberType = number.asType();
    // `? extends Number` erases to `Number`; `?` and `? super Number` have no upper bound.
    assertEquals(number, InterfaceValidator.erasedClass(types.getWildcardType(numberType, null)));
    assertNull(InterfaceValidator.erasedClass(types.getWildcardType(null, null)));
    assertNull(InterfaceValidator.erasedClass(types.getWildcardType(null, numberType)));
    // `T`'s bound is the intersection `Number & Runnable`, which erases to its first bound.
    assertEquals(number, InterfaceValidator.erasedClass(foo.getTypeParameters().get(0).asType()));
    // `U` erases through its bound `T`.
    assertEquals(number, InterfaceValidator.erasedClass(foo.getTypeParameters().get(1).asType()));
    TypeMirror array = numberType;
    for (int depth = 0; depth < 17; depth++) {
      array = types.getArrayType(array);
    }
    assertEquals(number, InterfaceValidator.erasedClass(array));
  }

  @Test
  public void testABridgeCheckWhoseDiagnosticHandlerCannotBeInstalledSaysSo() throws IOException {
    InterfaceValidator.discardHandlerFailureForTesting = true;
    try {
      compileWerrorAgainstWarningClassFile(true, ImmutableMap.of("Foo.java", FOO_BRIDGING_BASE));
    } finally {
      InterfaceValidator.discardHandlerFailureForTesting = false;
    }
    assertNoBridgeFindings();
    List<String> checkNotes =
        testCompiler.getNoteMessages().stream()
            .filter(message -> message.contains("Bridge method check"))
            .collect(ImmutableList.toImmutableList());
    assertEquals(checkNotes.toString(), 1, checkNotes.size());
    assertTrue(
        checkNotes.get(0),
        checkNotes.get(0).contains("Bridge method check did not run: java.lang.LinkageError"));
  }

  /**
   * Compiles {@code sources} through every javac phase with the bridge method checks and returns
   * the classes whose bridge methods the checks computed: those javac generated with a bridge
   * method.
   */
  private Set<String> compileThroughJavacWithBridgeChecks(Map<String, String> sources)
      throws IOException {
    Set<String> computed = new TreeSet<>();
    testCompiler.setAllowCompilationErrors(true);
    initCompiler(sources);
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testCompiler.setTaskListener(taskListenerFactory.newTaskListener(testCompiler.getJavacTask()));
    InterfaceValidator.bridgeComputationForTesting =
        type -> computed.add(type.getQualifiedName().toString());
    try {
      testCompiler.compile();
    } finally {
      InterfaceValidator.bridgeComputationForTesting = null;
    }
    return computed;
  }

  private static final ImmutableMap<String, String> MID_BRIDGING_BAR_AND_SUB_INHERITING =
      ImmutableMap.of(
          "Mid.java",
          "package com.facebook.foo; public class Mid extends com.facebook.bar.Bar<String> {"
              + " @Override public String get() { return null; } }",
          "Sub.java",
          "package com.facebook.foo; public class Sub extends Mid { }");

  @Test
  public void testAClassWhoseBridgesAreAllInItsSuperclassIsSkipped() throws IOException {
    // javac gives `Mid` the bridge `get()Object` and `Sub` none: `Sub` inherits it, so `Sub` has
    // no bridge to lose and is not checked.
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    assertEquals(
        ImmutableSet.of("com.facebook.foo.Mid"),
        compileThroughJavacWithBridgeChecks(MID_BRIDGING_BAR_AND_SUB_INHERITING));
    String finding = assertBridgeFinding("com.facebook.bar.Bar");
    assertTrue(finding, finding.contains("bridge methods of com.facebook.foo.Mid,"));
  }

  @Test
  public void testAClassWhoseBridgesAreAllInItsSuperclassIsNotReportedWhenChecked()
      throws IOException {
    // The same sources, entered only: the check computes `Sub`'s bridges, finds none, and reports
    // exactly what the skipping compile reports.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    Set<String> computed = new TreeSet<>();
    testCompiler.setAllowCompilationErrors(true);
    InterfaceValidator.bridgeComputationForTesting =
        type -> computed.add(type.getQualifiedName().toString());
    try {
      compileWithValidation(MID_BRIDGING_BAR_AND_SUB_INHERITING);
    } finally {
      InterfaceValidator.bridgeComputationForTesting = null;
    }
    assertEquals(ImmutableSet.of("com.facebook.foo.Mid", "com.facebook.foo.Sub"), computed);
    String finding = assertBridgeFinding("com.facebook.bar.Bar");
    assertTrue(finding, finding.contains("bridge methods of com.facebook.foo.Mid,"));
  }

  @Test
  public void testMemberClassesWithBridgesInAClassWithoutOneAreNotSkipped() throws IOException {
    // `Outer` has no bridge, while each of its member classes has one: the skip is decided per
    // class, so all three are checked and reported.
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }",
            "com/facebook/bar/Sink.java",
            "package com.facebook.bar; public interface Sink<T> { void accept(T value); }"));
    assertEquals(
        ImmutableSet.of(
            "com.facebook.foo.Outer.Inner",
            "com.facebook.foo.Outer.NestedI",
            "com.facebook.foo.Outer.SNested"),
        compileThroughJavacWithBridgeChecks(
            ImmutableMap.of(
                "Outer.java",
                "package com.facebook.foo; public class Outer {"
                    + " public static class SNested extends com.facebook.bar.Bar<String> {"
                    + " @Override public String get() { return null; } }"
                    + " public class Inner extends com.facebook.bar.Bar<String> {"
                    + " @Override public String get() { return null; } }"
                    + " public interface NestedI extends com.facebook.bar.Sink<String> {"
                    + " @Override default void accept(String value) {} } }")));
    List<String> findings = bridgeFindings();
    assertEquals(testCompiler.getErrorMessages(), findings);
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 3, findings.size());
    for (String nested : ImmutableList.of("Inner", "NestedI", "SNested")) {
      assertTrue(
          findings.toString(),
          findings.stream()
              .anyMatch(
                  f -> f.contains("bridge methods of com.facebook.foo.Outer." + nested + ",")));
    }
  }

  @Test
  public void testAMemberClassExtendingItsEnclosingClassHasNoBridgeToLoseInTheModel()
      throws IOException {
    // javac translates `NestedSub` before `OuterB` adds its bridge `get()Object`, so it writes that
    // bridge in `NestedSub` too. The bridge model, which source-only ABI generation shares, gives
    // `NestedSub` none once `OuterB`'s bridges are known, so the check reports `OuterB` and
    // `NestedSub2` only: a known limit.
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar<T> { public abstract T get(); }"));
    assertEquals(
        ImmutableSet.of(
            "com.facebook.foo.OuterB",
            "com.facebook.foo.OuterB.NestedSub",
            "com.facebook.foo.OuterB.NestedSub2"),
        compileThroughJavacWithBridgeChecks(
            ImmutableMap.of(
                "OuterB.java",
                "package com.facebook.foo; public class OuterB extends com.facebook.bar.Bar<String>"
                    + " { public String get() { return \"\"; } public static class NestedSub"
                    + " extends OuterB { } public static class NestedSub2 extends OuterB { public"
                    + " String get() { return \"n\"; } } }")));
    List<String> findings = bridgeFindings();
    assertEquals(testCompiler.getErrorMessages(), findings);
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 2, findings.size());
    assertTrue(
        findings.toString(),
        findings.stream()
            .anyMatch(f -> f.contains("bridge methods of com.facebook.foo.OuterB.NestedSub2,")));
    assertFalse(
        findings.toString(),
        findings.stream()
            .anyMatch(f -> f.contains("bridge methods of com.facebook.foo.OuterB.NestedSub,")));
  }

  @Test
  public void testAClassJavacReEmitsABridgeInIsNotSkipped() throws IOException {
    // `Base`'s class file lacks the bridge `get()Object`, so javac re-emits it in `Foo`, which
    // declares no method: `Foo` is checked and the bridge is reported against `Base`.
    withClasspath(
        ImmutableMap.of(
            "com/facebook/baz/Missing.java",
            "package com.facebook.baz; public interface Missing { Object get(); }"));
    testCompiler.addClasspath(ImmutableList.of(writeBaseWithoutBridge(false)));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/baz:baz");
    assertEquals(
        ImmutableSet.of("com.facebook.foo.Foo"),
        compileThroughJavacWithBridgeChecks(
            ImmutableMap.of(
                "Foo.java",
                "package com.facebook.foo; public class Foo extends com.facebook.bar.Base { }")));
    assertNoBridgeFindings();
    assertEquals(testCompiler.getErrorMessages(), superclassFindings());
    assertSuperclassFinding("com.facebook.bar.Base: com.facebook.baz.Missing");
  }

  @Test
  public void testAClassInheritingItsImplementationOfAGenericMethodIsNotSkipped()
      throws IOException {
    // `Impl` declares no method; javac gives it the bridge `accept(Object)` to the `accept(String)`
    // it inherits from `Base`, because `Impl` is the class that implements `Sink<String>`.
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Sink.java",
            "package com.facebook.bar; public interface Sink<T> { void accept(T value); }"));
    assertEquals(
        ImmutableSet.of("com.facebook.foo.Impl"),
        compileThroughJavacWithBridgeChecks(
            ImmutableMap.of(
                "Base.java",
                "package com.facebook.foo; public class Base { public void accept(String value) {}"
                    + " }",
                "Impl.java",
                "package com.facebook.foo; public class Impl extends Base implements"
                    + " com.facebook.bar.Sink<String> { }")));
    String finding = assertBridgeFinding("com.facebook.bar.Sink");
    assertTrue(finding, finding.contains("bridge methods of com.facebook.foo.Impl,"));
    assertTrue(finding, finding.contains("Bridge methods: accept(java.lang.Object)void"));
  }

  @Test
  public void testAnInterfaceWithADefaultMethodBridgeIsNotSkipped() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Sink.java",
            "package com.facebook.bar; public interface Sink<T> { void accept(T value); }"));
    assertEquals(
        ImmutableSet.of("com.facebook.foo.StringSink"),
        compileThroughJavacWithBridgeChecks(
            ImmutableMap.of(
                "StringSink.java",
                "package com.facebook.foo; public interface StringSink extends"
                    + " com.facebook.bar.Sink<String> { @Override default void accept(String"
                    + " value) {} }")));
    String finding = assertBridgeFinding("com.facebook.bar.Sink");
    assertTrue(finding, finding.contains("bridge methods of com.facebook.foo.StringSink,"));
  }

  @Test
  public void testAnEnumWithABridgeIsNotSkipped() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Source.java",
            "package com.facebook.bar; public interface Source<T> { T get(); }"));
    assertEquals(
        ImmutableSet.of("com.facebook.foo.Color"),
        compileThroughJavacWithBridgeChecks(
            ImmutableMap.of(
                "Color.java",
                "package com.facebook.foo; public enum Color implements"
                    + " com.facebook.bar.Source<String> { RED; @Override public String get() {"
                    + " return \"\"; } }")));
    String finding = assertBridgeFinding("com.facebook.bar.Source");
    assertTrue(finding, finding.contains("bridge methods of com.facebook.foo.Color,"));
  }

  /**
   * Asserts that the only errors are bridge findings, one of them a class's own, and returns that
   * one.
   */
  private String assertBridgeFinding(String expectedMissing) {
    List<String> findings = bridgeFindings();
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 1, findings.size());
    assertTrue(
        testCompiler.getDiagnosticMessages().toString(),
        testCompiler.getErrorMessages().stream()
            .allMatch(
                m ->
                    m.contains("Source-only ABI generation cannot compute bridge methods")
                        || m.contains("KOSABI_JASABI_SUPERCLASS_LOST_BRIDGES")));
    String finding = findings.get(0);
    String marker = "KOSABI_JASABI_MISSING_SUPERTYPES: ";
    assertTrue(finding, finding.contains(marker));
    assertEquals(
        expectedMissing, finding.substring(finding.indexOf(marker) + marker.length()).trim());
    return finding;
  }

  private List<String> bridgeFindings() {
    return testCompiler.getErrorMessages().stream()
        .filter(m -> m.contains("Source-only ABI generation cannot compute bridge methods"))
        .collect(Collectors.toList());
  }

  private void assertNoBridgeFindings() {
    assertEquals(
        testCompiler.getDiagnosticMessages().toString(),
        0,
        testCompiler.getDiagnosticMessages().stream()
            .filter(m -> m.contains("Source-only ABI generation cannot compute bridge methods"))
            .count());
  }

  @Test
  public void testInheritedMemberCheckPreservesAvailableDiamondPath() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testBootClasspathMemberThroughAvailableDiamondBranchSucceeds();
  }

  @Test
  public void testInheritedMemberCheckPreservesQualifiedType() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testQualifiedBootClasspathMemberThroughMissingInterfaceSucceeds();
  }

  @Test
  public void testInheritedMemberCheckPreservesImportedType() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    testImportedBootClasspathMemberThroughMissingInterfaceSucceeds();
  }

  @Test
  public void testInheritedMemberCheckSkipsPrivateNestedClassThatNoAccessibleClassExtends()
      throws IOException {
    withMissingMapSubinterface();
    compileWithValidation(
        "import com.facebook.bar.Bar; class Foo { private abstract class Impl implements Bar {"
            + " public Entry<String, String> entry; } }");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCheckSkipsPrivateNestedClassOfInheritingOuter()
      throws IOException {
    withMissingMapSubinterface();
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "import com.facebook.bar.Bar;",
                    "abstract class Foo implements Bar {",
                    "  private static class Request {",
                    "    final Entry<String, String> entry;",
                    "    Request(Entry<String, String> entry) {",
                    "      this.entry = entry;",
                    "    }",
                    "  }",
                    "}")));
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCheckSkipsPrivateNestedInterfaceThatNoAccessibleClassImplements()
      throws IOException {
    withMissingMapSubinterface();
    compileWithValidation(
        "import com.facebook.bar.Bar; abstract class Foo implements Bar { private interface"
            + " Callback { void on(Entry<String, String> entry); } }");
    assertNoErrors();
  }

  private void withMissingMapSubinterface() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
  }

  @Test
  public void testInheritedMemberCheckCoversPrivateSuperclassOfAccessibleClass()
      throws IOException {
    // Shape (a): code outside reads `entry` through `Visible`.
    withMissingMapSubinterface();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "import com.facebook.bar.Bar; public abstract class Foo implements Bar { private static"
            + " class Base { public Entry<String, String> entry; } public static class Visible"
            + " extends Base {} }");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberCheckCoversPrivateClassAnAccessibleClassExtendsIndirectly()
      throws IOException {
    withMissingMapSubinterface();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "import com.facebook.bar.Bar; public abstract class Foo implements Bar { private static"
            + " class Base { public void use(Entry<String, String> entry) {} } private static class"
            + " Middle extends Base {} public static class Visible extends Middle {} }");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberCheckCoversPrivateInterfaceOfAccessibleClass() throws IOException {
    // Code outside calls the default method through `Visible`.
    withMissingMapSubinterface();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "import com.facebook.bar.Bar; public abstract class Foo implements Bar { private interface"
            + " Callback { default void on(Entry<String, String> entry) {} } public static class"
            + " Visible implements Callback {} }");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberCheckCoversHeaderOfPrivateSuperclassOfAccessibleClass()
      throws IOException {
    // `Visible` is an `Entry` for code outside.
    withMissingMapSubinterface();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "import com.facebook.bar.Bar; public abstract class Foo implements Bar { private abstract"
            + " static class Base implements Entry<String, String> {} public abstract static class"
            + " Visible extends Base {} }");
    assertMissingInheritedBar();
  }

  @Test
  public void testInheritedMemberCheckSkipsPrivateClassInAccessibleSignature() throws IOException {
    // Shape (b): code outside cannot use `Hidden`'s members against either ABI.
    withMissingMapSubinterface();
    compileWithValidation(
        "import com.facebook.bar.Bar; public abstract class Foo implements Bar { private static"
            + " class Hidden { public void use(Entry<String, String> entry) {} } public Hidden"
            + " hidden() { return null; } }");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCheckSkipsPrivateRequestClassOfMessagingProcessor()
      throws IOException {
    // The shape of `FBLiteMsysMessagingNotificationProcessor.PendingReminderNotifRequest`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/msys/IMessagingNotificationProcessor.java",
            "package com.facebook.msys; public interface IMessagingNotificationProcessor {"
                + " interface IMessageReminderResultCallback { void onResult(); } }"));
    compileWithValidation(
        ImmutableMap.of(
            "Processor.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.lite;",
                    "class Processor implements com.facebook.msys.IMessagingNotificationProcessor"
                        + " {",
                    "  private static class PendingReminderNotifRequest {",
                    "    final IMessageReminderResultCallback callback;",
                    "    PendingReminderNotifRequest(IMessageReminderResultCallback callback) {",
                    "      this.callback = callback;",
                    "    }",
                    "  }",
                    "}")));
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCheckSkipsPrivateBridgeOfCallerVerifier() throws IOException {
    // The shape of `AttributionCallerVerifier.PackageManagerBridgeBypassDetour`.
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/verification/TrustedCallerVerifier.java",
            "package com.facebook.verification; public abstract class TrustedCallerVerifier {"
                + " public interface PackageManagerBridge { void bypass(); } }",
            "com/facebook/missing/DynamicAwareTrustedCallerVerifier.java",
            "package com.facebook.missing; public abstract class DynamicAwareTrustedCallerVerifier"
                + " extends com.facebook.verification.TrustedCallerVerifier {}"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi(
        "//com/facebook/verification:verification");
    compileWithValidation(
        ImmutableMap.of(
            "AttributionCallerVerifier.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.attribution;",
                    "public class AttributionCallerVerifier",
                    "    extends com.facebook.missing.DynamicAwareTrustedCallerVerifier {",
                    "  private static class PackageManagerBridgeBypassDetour"
                        + " implements PackageManagerBridge {",
                    "    @Override",
                    "    public void bypass() {}",
                    "  }",
                    "}")));
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCheckSkipsPrivateMembersOfPrivateNestedClass() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
    compileWithValidation(
        "import com.facebook.bar.Bar; abstract class Foo implements Bar { private static class"
            + " Request { private Entry<String, String> entry; private void use(Entry<String,"
            + " String> entry) {} } }");
    assertNoErrors();
  }

  @Test
  public void testInheritedMemberCheckSkipsAnonymousClass() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
    compileWithValidation(
        "import com.facebook.bar.Bar; abstract class Foo implements Bar { Object listener = new"
            + " Object() { public Entry<String, String> entry; }; }");
    assertNoErrors();
  }

  @Test
  public void testReducedClasspathCheckDoesNotRequireAnnotationRules() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    compileWithValidation("@interface Foo { int value() default 1; }");
    assertNoErrors();
  }

  @Test
  public void testInheritedAnnotationSourceMethodIsDiscarded() throws IOException {
    withInheritedAnnotations();
    compileWithValidation(
        "import com.facebook.bar.Bar; class Foo implements Bar {"
            + " public @Source int number() { return 1; } }");
    assertNoErrors();
  }

  @Test
  public void testInheritedAnnotationSourceFieldAndParameterAreDiscarded() throws IOException {
    withInheritedAnnotations();
    compileWithValidation(
        "import com.facebook.bar.Bar; class Foo implements Bar {"
            + " @Source public int field; public void accept(@Source String value) {} }");
    assertNoErrors();
  }

  @Test
  public void testInheritedAnnotationSourceTypeUseIsDiscarded() throws IOException {
    withInheritedAnnotations();
    compileWithValidation(
        "import com.facebook.bar.Bar; class Foo implements Bar {"
            + " public java.util.List<@SourceType String> values; }");
    assertNoErrors();
  }

  @Test
  public void testInheritedAnnotationSourceTypeParameterIsDiscarded() throws IOException {
    withInheritedAnnotations();
    compileWithValidation(
        "import com.facebook.bar.Bar; class Foo implements Bar {"
            + " public <@SourceParameter T> void accept(T value) {} }");
    assertNoErrors();
  }

  @Test
  public void testInheritedAnnotationSourceContainerDiscardsNestedValue() throws IOException {
    withInheritedAnnotations();
    compileWithValidation(
        "import com.facebook.bar.Bar; class Foo implements Bar {"
            + " @Bar.SourceContainer(@Retained) public int number() { return 1; } }");
    assertNoErrors();
  }

  @Test
  public void testInheritedAnnotationClassRetentionRemainsChecked() throws IOException {
    assertInheritedAnnotationRejected("@Retained public int number() { return 1; }", "Retained");
  }

  @Test
  public void testInheritedAnnotationRuntimeRetentionRemainsChecked() throws IOException {
    assertInheritedAnnotationRejected("@Runtime public int number() { return 1; }", "Runtime");
  }

  @Test
  public void testInheritedAnnotationDefaultRetentionRemainsChecked() throws IOException {
    assertInheritedAnnotationRejected("@Default public int number() { return 1; }", "Default");
  }

  @Test
  public void testInheritedAnnotationSourceDescriptorRemainsChecked() throws IOException {
    assertInheritedAnnotationRejected("public Source value;", "Source");
  }

  @Test
  public void testInheritedAnnotationSourceMethodStillChecksReturnType() throws IOException {
    assertInheritedAnnotationRejected(
        "@Bar.Source public Source value() { return null; }", "Source");
  }

  @Test
  public void testInheritedAnnotationRetainedContainerKeepsSourceValue() throws IOException {
    assertInheritedAnnotationRejected(
        "@Bar.RetainedContainer(@Source) public int number() { return 1; }", "Source");
  }

  @Test
  public void testInheritedAnnotationDefaultKeepsSourceValue() throws IOException {
    assertInheritedAnnotationRejected(
        "public @interface Defaults { Bar.Source value() default @Source; }", "Source");
  }

  private void withInheritedAnnotations() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "import java.lang.annotation.*;",
                    "public interface Bar {",
                    "  @Retention(RetentionPolicy.SOURCE) @interface Source {}",
                    "  @Retention(RetentionPolicy.CLASS) @interface Retained {}",
                    "  @Retention(RetentionPolicy.RUNTIME) @interface Runtime {}",
                    "  @interface Default {}",
                    "  @Retention(RetentionPolicy.SOURCE) @Target(ElementType.TYPE_USE)",
                    "  @interface SourceType {}",
                    "  @Retention(RetentionPolicy.SOURCE) @Target(ElementType.TYPE_PARAMETER)",
                    "  @interface SourceParameter {}",
                    "  @Retention(RetentionPolicy.SOURCE)",
                    "  @interface SourceContainer { Retained value(); }",
                    "  @Retention(RetentionPolicy.RUNTIME)",
                    "  @interface RetainedContainer { Source value(); }",
                    "}")));
  }

  private void assertInheritedAnnotationRejected(String declaration, String annotation)
      throws IOException {
    withInheritedAnnotations();
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        "import com.facebook.bar.Bar; class Foo implements Bar { " + declaration + " }");
    assertEquals(1, testCompiler.getErrorMessages().size());
    String error = testCompiler.getErrorMessages().get(0);
    assertTrue(error, error.contains("Inherited member type com.facebook.bar.Bar." + annotation));
    assertTrue(error, error.contains("KOSABI_JASABI_MISSING_SUPERTYPES: com.facebook.bar.Bar"));
  }

  @Test
  public void testBootClasspathMemberThroughAvailableInterfaceSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.bar.Bar;"
            + " abstract class Foo implements Bar { Entry<String, String> entry; }");

    assertNoErrors();
  }

  @Test
  public void testImportedBootClasspathMemberThroughMissingInterfaceSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.bar.Bar; import java.util.Map.Entry;"
            + " abstract class Foo implements Bar { Entry<String, String> entry; }");

    assertNoErrors();
  }

  @Test
  public void testQualifiedBootClasspathMemberThroughMissingInterfaceSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.bar.Bar;"
            + " abstract class Foo implements Bar { java.util.Map.Entry<String, String> entry; }");

    assertNoErrors();
  }

  @Test
  public void testStaticallyImportedBootClasspathMemberThroughMissingInterfaceSucceeds()
      throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }"));
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.bar.Bar; import static java.util.Map.Entry;"
            + " abstract class Foo implements Bar { Entry<String, String> entry; }");

    assertNoErrors();
  }

  @Test
  public void testBootClasspathMemberThroughAvailableDiamondBranchSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public interface Bar extends java.util.Map<String, String> {"
                + " }",
            "com/facebook/baz/Baz.java",
            "package com.facebook.baz; public interface Baz extends java.util.Map<String, String> {"
                + " }"));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/baz:baz");
    compileWithValidation(
        "package com.facebook.foo; import com.facebook.bar.Bar; import com.facebook.baz.Baz;"
            + " abstract class Foo implements Bar, Baz { Entry<String, String> entry; }");

    assertNoErrors();
  }

  @Test
  public void testBootClasspathMemberThroughMissingSuperclassFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public abstract class Bar implements java.util.Map<String,"
                + " String> { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.bar.Bar;",
                "abstract class Foo extends Bar {",
                "  Entry<String, String> entry;",
                "}"));

    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:4: error: Source-only ABI generation requires that this member type"
                    + " reference be more explicit.",
                "  Entry<String, String> entry;",
                "  ^",
                "  To fix: ",
                "  Add an import for \"java.util.Map\"",
                "  Use \"Map.Entry\" here instead of \"Entry\"."));
  }

  @Test
  public void testImportedSuperclassMemberTypeFromClasspathSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "import com.facebook.foo.Baz;",
                    "public class Bar implements Baz { }"),
            "com/facebook/foo/Baz.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;", "public interface Baz { interface Inner { } }")));
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.Bar;",
                    "import com.facebook.foo.Baz.Inner;",
                    "class Foo extends Bar {",
                    "  Inner i;",
                    "}")));

    assertNoErrors();
  }

  @Test
  public void testPackageMemberTypeCompiledTogetherSucceeds() throws IOException {
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n').join("package com.facebook.foo;", "class Foo extends Bar { }"),
            "Bar.java",
            Joiner.on('\n').join("package com.facebook.foo;", "class Bar { }")));

    assertNoErrors();
  }

  @Test
  public void testPackageMemberTypeFromClasspathSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/foo/Bar.java",
            Joiner.on('\n').join("package com.facebook.foo;", "class Bar { }")));
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n').join("package com.facebook.foo;", "class Foo extends Bar { }")));

    assertNoErrors();
  }

  @Test
  public void testQualifiedPackageMemberInnerTypeFromClasspathSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/foo/Bar.java",
            Joiner.on('\n')
                .join("package com.facebook.foo;", "class Bar { static class Inner { } }")));
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n').join("package com.facebook.foo;", "class Foo extends Bar.Inner { }")));

    assertNoErrors();
  }

  @Test
  public void testUnqualifiedPackageMemberInnerTypeFromClasspathFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/foo/Bar.java",
            Joiner.on('\n')
                .join("package com.facebook.foo;", "class Bar { static class Inner { } }")));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join("package com.facebook.foo;", "class Foo extends Bar {", "  Inner i;", "}")));

    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: Source-only ABI generation requires that this member type"
                    + " reference be more explicit.",
                "  Inner i;",
                "  ^",
                "  To fix: ",
                "  Add an import for \"com.facebook.foo.Bar\"",
                "  Use \"Bar.Inner\" here instead of \"Inner\"."));
  }

  @Test
  public void testNonCanonicalUnqualifiedPackageMemberInnerTypeFromClasspathFails()
      throws IOException {
    withClasspath(CLASSPATH_WITH_COMPLEX_MEMBER_TYPES);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "FooBar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.baz;",
                    "import com.facebook.bar.Bar;",
                    "class FooBar extends Bar {",
                    "  StaticMember.StaticMemberer.StaticMemberest i;",
                    "}")));

    assertErrors(
        Joiner.on('\n')
            .join(
                "FooBar.java:4: error: Source-only ABI generation requires that this type be"
                    + " referred to by its canonical name.",
                "  StaticMember.StaticMemberer.StaticMemberest i;",
                "  ^",
                "  To fix: ",
                "  Add an import for \"com.facebook.baz.Baz.SuperStaticMember\"",
                "  Use \"SuperStaticMember\" here instead of \"StaticMember\"."),
        Joiner.on('\n')
            .join(
                "FooBar.java:4: error: Source-only ABI generation requires that this type be"
                    + " referred to by its canonical name.",
                "  StaticMember.StaticMemberer.StaticMemberest i;",
                "              ^",
                "  To fix: ",
                "  Use \"SuperStaticMemberer\" here instead of \"StaticMemberer\"."));
  }

  @Test
  public void testNonCanonicalInnerTypeErrorMessageWhenCanonicalOuterIsImported()
      throws IOException {
    withClasspath(CLASSPATH_WITH_COMPLEX_MEMBER_TYPES);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.Bar;",
                    "import com.facebook.baz.Baz;",
                    "public class Foo {",
                    "  Baz b;",
                    "  Bar.SuperStaticMember m;",
                    "}")));

    assertError(
        "Foo.java:6: error: Source-only ABI generation requires that this type be referred to by"
            + " its canonical name.\n"
            + "  Bar.SuperStaticMember m;\n"
            + "  ^\n"
            + "  To fix: \n"
            + "  Add an import for \"com.facebook.baz.Baz\"\n"
            + "  Use \"Baz\" here instead of \"Bar\".");
  }

  @Test
  public void testQualifiedNestedGenericSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "public class Bar<T> {",
                    "  public class Inner<U> { }",
                    "}")));

    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "public class Foo {",
                    "  com.facebook.bar.Bar<Integer>.Inner<String> i;",
                    "}")));

    assertNoErrors();
  }

  @Test
  public void testQualifiedAnnotatedTypeSucceeds() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.bar;",
                    "public class Bar {",
                    "  public class Inner { }",
                    "}")));

    taskListenerFactory.setRuleIsRequiredForSourceAbi(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import java.lang.annotation.*;",
                    "public class Foo {",
                    "  com.facebook.bar.@Anno Bar.Inner i;",
                    "}",
                    "@Target(ElementType.TYPE_USE)",
                    "@interface Anno { }")));

    assertNoErrors();
  }

  @Test
  public void testConstantCompiledTogetherSucceeds() throws IOException {
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "class Foo {",
                    "  public static final int CONSTANT = Constants.CONSTANT + 1 +"
                        + " Constants.CONSTANT2;",
                    "}"),
            "Constants.java",
            Joiner.on('\n')
                .join(
                    "class Constants {",
                    "  public static final int CONSTANT = 3 + 5;",
                    "  public static final int CONSTANT2 = 3;",
                    "}")));

    assertNoErrors();
  }

  @Test
  public void testConstantFromUnavailableTargetFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "Constants.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.constants;",
                    "public class Constants {",
                    "  public static final int CONSTANT = 3 + 5;",
                    "  public static final int CONST2 = 3;",
                    "}")));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "import com.facebook.constants.Constants;",
                    "class Foo {",
                    "  public static final int CONSTANT = Constants.CONSTANT + 1 +"
                        + " Constants.CONST2;",
                    "}")));

    assertErrors(
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: This constant will not be available during source-only ABI"
                    + " generation.",
                "  public static final int CONSTANT = Constants.CONSTANT + 1 + Constants.CONST2;",
                "                                              ^",
                "  To fix, add //com/facebook/constants:constants to this target's"
                    + " source_only_abi_deps.",
                "  A better fix is to move Constants to a new rule that contains only",
                "  constants, and add that rule to this target's source_only_abi_deps."),
        Joiner.on('\n')
            .join(
                "Foo.java:3: error: This constant will not be available during source-only ABI"
                    + " generation.",
                "  public static final int CONSTANT = Constants.CONSTANT + 1 + Constants.CONST2;",
                "                                                                       ^",
                "  To fix, add //com/facebook/constants:constants to this target's"
                    + " source_only_abi_deps.",
                "  A better fix is to move Constants to a new rule that contains only",
                "  constants, and add that rule to this target's source_only_abi_deps."));
    assertFixTextsOfferOnlySourceOnlyAbiDeps("//com/facebook/constants:constants");
  }

  @Test
  public void testConstantFromAvailableTargetFails() throws IOException {
    withClasspath(
        ImmutableMap.of(
            "Constants.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.constants;",
                    "public class Constants {",
                    "  public static final int CONSTANT = 3 + 5;",
                    "  public static final int CONST2 = 3;",
                    "}")));
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/constants:constants");
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "import com.facebook.constants.Constants;",
                    "class Foo {",
                    "  public static final int CONSTANT = Constants.CONSTANT + 1 +"
                        + " Constants.CONST2;",
                    "}")));

    assertNoErrors();
  }

  private static final ImmutableMap<String, String> STAR_IMPORT_CLASSPATH =
      ImmutableMap.of(
          "com/facebook/bar/Bar.java",
          "package com.facebook.bar; public class Bar { public static class Nested { public static"
              + " class Deeper { } } }",
          "com/facebook/bar/Baz.java",
          "package com.facebook.bar; public class Baz { }",
          "com/facebook/bar/Keep.java",
          "package com.facebook.bar; import java.lang.annotation.*;"
              + " @Retention(RetentionPolicy.CLASS) public @interface Keep { }",
          "com/facebook/bar/Gone.java",
          "package com.facebook.bar; import java.lang.annotation.*;"
              + " @Retention(RetentionPolicy.SOURCE) public @interface Gone { }",
          "zz/Bar.java",
          "package zz; public class Bar { public static class Nested { } }");

  private void compileStarImportUser(String... lines) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(STAR_IMPORT_CLASSPATH);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(Joiner.on('\n').join(lines));
  }

  private static String starImportError(
      int line, String importLine, String caret, String simpleNames, String qualifiedNames) {
    return Joiner.on('\n')
        .join(
            String.format(
                "Foo.java:%d: error: Source-only ABI generation resolves %s into package"
                    + " com.facebook.foo: this on-demand import alone supplies the file's API with"
                    + " %s, and the reduced classpath lacks %s.",
                line, simpleNames, simpleNames, qualifiedNames),
            importLine,
            caret,
            String.format(
                "  Import %s explicitly (arc aast codemod --jast kosabiexpandjavastarimports"
                    + " //:rule -- --only-locations <path of this file>:%d), or add the provider"
                    + " of %s to source_only_abi_deps in //:rule.",
                simpleNames, line, qualifiedNames),
            "  KOSABI_JASABI_STAR_IMPORT: " + qualifiedNames);
  }

  @Test
  public void testStarImportedTypeInSignatureOffReducedClasspathFails() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public Bar get() { return null; }",
        "}");
    assertError(
        starImportError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Bar",
            "com.facebook.bar.Bar"));
  }

  @Test
  public void testStarImportReportedWithoutLineDebugInfo() throws IOException {
    testCompiler.addCompilerOptions(ImmutableList.of("-g:none"));
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public Bar get() { return null; }",
        "}");
    assertError(
        starImportError(
                2,
                "import com.facebook.bar.*;",
                "                   ^",
                "Bar",
                "com.facebook.bar.Bar")
            .replace("<path of this file>:2)", "<path of this file>:<line of this import>)"));
  }

  @Test
  public void testStarImportedSupertypeOffReducedClasspathFails() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo extends Bar { }");
    assertError(
        starImportError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Bar",
            "com.facebook.bar.Bar"));
  }

  @Test
  public void testStarImportedRetainedAnnotationOffReducedClasspathFails() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;", "import com.facebook.bar.*;", "@Keep public class Foo { }");
    assertError(
        starImportError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Keep",
            "com.facebook.bar.Keep"));
  }

  @Test
  public void testStarImportedSourceAnnotationIsNotReported() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;", "import com.facebook.bar.*;", "@Gone public class Foo { }");
    assertNoErrors();
  }

  @Test
  public void testStarImportedTypeUsedOnlyInBodiesIsNotReported() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public Object get() { Bar bar = null; return Bar.class; }",
        "  private Bar hidden() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testSingleTypeImportBindsTheNameBeforeTheStarImport() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "import com.facebook.bar.Bar;",
        "public class Foo {",
        "  public Bar get() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testTopLevelClassOfTheFilePackageBindsTheNameBeforeTheStarImport()
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(
        ImmutableMap.of(
            "com/facebook/bar/Bar.java",
            "package com.facebook.bar; public class Bar { }",
            "com/facebook/foo/Bar.java",
            "package com.facebook.foo; public class Bar { }"));
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        Joiner.on('\n')
            .join(
                "package com.facebook.foo;",
                "import com.facebook.bar.*;",
                "public class Foo {",
                "  public Bar get() { return null; }",
                "}"));
    assertNoErrors();
  }

  @Test
  public void testClassTheFileDeclaresBindsTheNameBeforeTheStarImport() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public static class Bar { }",
        "  public Bar get() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testSingleTypeImportInAnotherFileDoesNotBindTheName() throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(STAR_IMPORT_CLASSPATH);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.*;",
                    "public class Foo {",
                    "  public Bar get() { return null; }",
                    "}"),
            "Other.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.Bar;",
                    "class Other {",
                    "  Bar bar() { return null; }",
                    "}")));
    assertError(
        starImportError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Bar",
            "com.facebook.bar.Bar"));
  }

  @Test
  public void testStarImportedTypeOnTheReducedClasspathIsNotReported() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo extends Bar {",
        "  public Baz get() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testStarImportedQualifierOffReducedClasspathFails() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public Bar.Nested get() { return null; }",
        "}");
    assertError(
        starImportError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Bar",
            "com.facebook.bar.Bar"));
  }

  @Test
  public void testFullyQualifiedNameIsNotReported() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public com.facebook.bar.Bar.Nested get() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testFullyQualifiedNameInAPackageOffReducedClasspathIsNotReported()
      throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public zz.Bar.Nested get() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testStaticStarImportedQualifierHeadIsReportedOnlyByTheInheritedMemberCheck()
      throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import static com.facebook.bar.Bar.*;",
        "public class Foo {",
        "  public Nested.Deeper get() { return null; }",
        "}");
    assertMissingInheritedBar();
  }

  private static final ImmutableMap<String, String> PACKAGE_SHADOW_CLASSPATH =
      ImmutableMap.of(
          "com/facebook/foo/Base.java",
          "package com.facebook.foo; public interface Base { }",
          "com/facebook/foo/Process.java",
          "package com.facebook.foo; public interface Process { }",
          "com/facebook/bar/Base.java",
          "package com.facebook.bar; public interface Base { }",
          "com/facebook/bar/Holder.java",
          "package com.facebook.bar; public final class Holder { public interface Base { } }",
          "com/facebook/bar/Generated.java",
          "package com.facebook.bar; public interface Generated { }");

  private void compileShadowedUser(String... lines) throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(PACKAGE_SHADOW_CLASSPATH);
    testCompiler.setAllowCompilationErrors(true);
    compileWithValidation(Joiner.on('\n').join(lines));
  }

  private static String shadowError(
      int line,
      String sourceLine,
      String caret,
      String resolution,
      String fix,
      String packageType) {
    return Joiner.on('\n')
        .join(
            String.format(
                "Foo.java:%d: error: Source-only ABI generation resolves %s, but the compile"
                    + " resolves it to %s of the file's own package, which the reduced classpath"
                    + " lacks.",
                line, resolution, packageType),
            sourceLine,
            caret,
            "  " + fix,
            "  KOSABI_JASABI_STAR_IMPORT: " + packageType);
  }

  private static String expandImportFix(int line, String packageType) {
    return String.format(
        "Import the names the file uses from this import explicitly (arc aast codemod --jast"
            + " kosabiexpandjavastarimports //:rule -- --only-locations <path of this file>:%d), or"
            + " add the provider of %s to source_only_abi_deps in //:rule.",
        line, packageType);
  }

  @Test
  public void testPackageClassShadowedByStarImportedClassFails() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileShadowedUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo implements Base {",
        "}");
    assertError(
        shadowError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Base through this on-demand import to com.facebook.bar.Base",
            expandImportFix(2, "com.facebook.foo.Base"),
            "com.facebook.foo.Base"));
  }

  @Test
  public void testPackageShadowReportedWithoutLineDebugInfo() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    testCompiler.addCompilerOptions(ImmutableList.of("-g:none"));
    compileShadowedUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo implements Base {",
        "}");
    assertError(
        shadowError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Base through this on-demand import to com.facebook.bar.Base",
            expandImportFix(2, "com.facebook.foo.Base")
                .replace("<path of this file>:2)", "<path of this file>:<line of this import>)"),
            "com.facebook.foo.Base"));
  }

  @Test
  public void testPackageClassShadowedByStaticStarImportedMemberTypeFails() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileShadowedUser(
        "package com.facebook.foo;",
        "import static com.facebook.bar.Holder.*;",
        "public class Foo implements Base {",
        "}");
    assertError(
        shadowError(
            2,
            "import static com.facebook.bar.Holder.*;",
            "                              ^",
            "Base through this on-demand import to com.facebook.bar.Holder.Base",
            expandImportFix(2, "com.facebook.foo.Base"),
            "com.facebook.foo.Base"));
  }

  @Test
  public void testPackageClassShadowedByJavaLangFailsOncePerFile() throws IOException {
    compileShadowedUser(
        "package com.facebook.foo;",
        "public class Foo {",
        "  public Process get() { return null; }",
        "  public Process other() { return null; }",
        "}");
    assertError(
        shadowError(
            3,
            "  public Process get() { return null; }",
            "         ^",
            "Process to java.lang.Process",
            "Write Process as com.facebook.foo.Process, or add the provider of"
                + " com.facebook.foo.Process to source_only_abi_deps in //:rule.",
            "com.facebook.foo.Process"));
  }

  @Test
  public void testPackageClassOnTheReducedClasspathIsNotReported() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/foo:foo");
    compileShadowedUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo implements Base {",
        "  public Process get() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testPackageClassWithoutACompetingImportIsNotReported() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileShadowedUser("package com.facebook.foo;", "public class Foo implements Base {", "}");
    assertNoErrors();
  }

  @Test
  public void testPackageClassShadowedByAClassOffTheReducedClasspathIsNotReported()
      throws IOException {
    compileShadowedUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo implements Base {",
        "}");
    assertNoErrors();
  }

  @Test
  public void testPackageClassGeneratedInThisCompileIsNotReported() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    withClasspath(PACKAGE_SHADOW_CLASSPATH);
    testCompiler.setAllowCompilationErrors(true);
    initCompiler(
        ImmutableMap.of(
            "Foo.java",
            Joiner.on('\n')
                .join(
                    "package com.facebook.foo;",
                    "import com.facebook.bar.*;",
                    "public class Foo implements Generated {",
                    "}")));
    testCompiler.setProcessors(
        ImmutableList.of(
            new AbstractProcessor() {
              @Override
              public Set<String> getSupportedAnnotationTypes() {
                return Collections.singleton("*");
              }

              @Override
              public SourceVersion getSupportedSourceVersion() {
                return SourceVersion.latestSupported();
              }

              @Override
              public boolean process(
                  Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
                if (processingEnv.getElementUtils().getTypeElement("com.facebook.foo.Generated")
                    == null) {
                  try (Writer writer =
                      processingEnv
                          .getFiler()
                          .createSourceFile("com.facebook.foo.Generated")
                          .openWriter()) {
                    writer.write("package com.facebook.foo; public interface Generated { }");
                  } catch (IOException e) {
                    throw new UncheckedIOException(e);
                  }
                }
                return false;
              }
            }));
    testCompiler.setTaskListener(taskListenerFactory.newTaskListener(testCompiler.getJavacTask()));
    testCompiler.parse();
    testCompiler.enter();

    // The compile resolves `Generated` to the class of the package that the processor generated,
    // which this compile builds; the on-demand import's `Generated` is on the reduced classpath.
    assertEquals(
        "com.facebook.foo.Generated",
        elements.getTypeElement("com.facebook.foo.Foo").getInterfaces().get(0).toString());
    assertNoErrors();
  }

  @Test
  public void testPackageClassFromNonAbiProcessorShadowedByJavaLangFails() throws IOException {
    compileWithGeneratingProcessor(
        true,
        ImmutableMap.of(),
        "package com.facebook.foo;",
        "public class Foo {",
        "  public Process get() { return null; }",
        "}");
    assertError(
        nonAbiShadowError(
            3,
            "  public Process get() { return null; }",
            "         ^",
            "Process to java.lang.Process",
            "Write Process as com.facebook.foo.Process.",
            "com.facebook.foo.Process"));
  }

  @Test
  public void testPackageClassFromAbiProcessorIsNotReported() throws IOException {
    compileWithGeneratingProcessor(
        false,
        ImmutableMap.of(),
        "package com.facebook.foo;",
        "public class Foo {",
        "  public Process get() { return null; }",
        "}");
    assertNoErrors();
  }

  @Test
  public void testStarImportedTypeFromNonAbiProcessorFails() throws IOException {
    compileWithGeneratingProcessor(
        true,
        ImmutableMap.of(),
        "package com.facebook.foo;",
        "import com.facebook.gen.*;",
        "public class Foo {",
        "  public Gen get() { return null; }",
        "}");
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:2: error: Source-only ABI generation resolves Gen into package"
                    + " com.facebook.foo: this on-demand import alone supplies the file's API with"
                    + " Gen, and only an annotation processor that does not affect the ABI"
                    + " generates com.facebook.gen.Gen.",
                "import com.facebook.gen.*;",
                "                   ^",
                "  Import Gen explicitly (arc aast codemod --jast kosabiexpandjavastarimports"
                    + " //:rule -- --only-locations <path of this file>:2).",
                "  KOSABI_JASABI_STAR_IMPORT: com.facebook.gen.Gen"));
  }

  @Test
  public void testStarImportedTypesFromNonAbiProcessorAndClasspathNameOnlyTheProvidedEdge()
      throws IOException {
    compileWithGeneratingProcessor(
        true,
        ImmutableMap.of(
            "com/facebook/gen/Other.java", "package com.facebook.gen; public interface Other { }"),
        "package com.facebook.foo;",
        "import com.facebook.gen.*;",
        "public class Foo implements Other {",
        "  public Gen get() { return null; }",
        "}");
    assertError(
        Joiner.on('\n')
            .join(
                "Foo.java:2: error: Source-only ABI generation resolves Gen, Other into package"
                    + " com.facebook.foo: this on-demand import alone supplies the file's API with"
                    + " Gen, Other, and the reduced classpath lacks or only an annotation processor"
                    + " that does not affect the ABI generates com.facebook.gen.Gen,"
                    + " com.facebook.gen.Other.",
                "import com.facebook.gen.*;",
                "                   ^",
                "  Import Gen, Other explicitly (arc aast codemod --jast"
                    + " kosabiexpandjavastarimports //:rule -- --only-locations <path of this"
                    + " file>:2), or add the provider of com.facebook.gen.Other to"
                    + " source_only_abi_deps in //:rule.",
                "  KOSABI_JASABI_STAR_IMPORT: com.facebook.gen.Gen, com.facebook.gen.Other"));
  }

  /**
   * Compiles {@code lines} as {@code Foo.java} against {@code classpath}, with a processor that
   * generates the interfaces {@code com.facebook.foo.Process} and {@code com.facebook.gen.Gen}.
   */
  private void compileWithGeneratingProcessor(
      boolean doesNotAffectAbi, ImmutableMap<String, String> classpath, String... lines)
      throws IOException {
    taskListenerFactory.setInheritedMemberTypesOnly(true);
    if (!classpath.isEmpty()) {
      withClasspath(classpath);
    }
    testCompiler.setAllowCompilationErrors(true);
    testCompiler.addProcessor(
        new AbstractProcessor() {
          private boolean generated;

          @Override
          public Set<String> getSupportedAnnotationTypes() {
            return Collections.singleton("*");
          }

          @Override
          public SourceVersion getSupportedSourceVersion() {
            return SourceVersion.latestSupported();
          }

          @Override
          public boolean process(
              Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
            if (generated) {
              return false;
            }
            generated = true;
            generate(
                "com.facebook.foo.Process",
                "package com.facebook.foo; public interface Process { }");
            generate("com.facebook.gen.Gen", "package com.facebook.gen; public interface Gen { }");
            return false;
          }

          private void generate(String name, String source) {
            try (Writer writer = processingEnv.getFiler().createSourceFile(name).openWriter()) {
              writer.write(source);
            } catch (IOException e) {
              throw new UncheckedIOException(e);
            }
          }
        },
        doesNotAffectAbi);
    initCompiler(ImmutableMap.of("Foo.java", Joiner.on('\n').join(lines)));
    testCompiler.setTaskListener(taskListenerFactory.newTaskListener(testCompiler.getJavacTask()));
    testCompiler.parse();
    testCompiler.enter();
  }

  private static String nonAbiShadowError(
      int line,
      String sourceLine,
      String caret,
      String resolution,
      String fix,
      String packageType) {
    return Joiner.on('\n')
        .join(
            String.format(
                "Foo.java:%d: error: Source-only ABI generation resolves %s, but the compile"
                    + " resolves it to %s of the file's own package, which only an annotation"
                    + " processor that does not affect the ABI generates.",
                line, resolution, packageType),
            sourceLine,
            caret,
            "  " + fix,
            "  KOSABI_JASABI_STAR_IMPORT: " + packageType);
  }

  @Test
  public void testSingleTypeImportedPackageClassIsNotReported() throws IOException {
    taskListenerFactory.addTargetAvailableForSourceOnlyAbi("//com/facebook/bar:bar");
    compileShadowedUser(
        "package com.facebook.foo;",
        "import com.facebook.foo.Base;",
        "import com.facebook.bar.*;",
        "public class Foo implements Base {",
        "}");
    assertNoErrors();
  }

  @Test
  public void testStaticStarImportedMemberTypeIsReportedOnlyByTheInheritedMemberCheck()
      throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import static com.facebook.bar.Bar.*;",
        "public class Foo {",
        "  public Nested get() { return null; }",
        "}");
    assertMissingInheritedBar();
  }

  @Test
  public void testOneErrorPerStarImportNamesEveryTypeItSupplies() throws IOException {
    compileStarImportUser(
        "package com.facebook.foo;",
        "import com.facebook.bar.*;",
        "public class Foo {",
        "  public Bar get() { return null; }",
        "  public Baz baz() { return null; }",
        "  public Bar again() { return null; }",
        "}");
    assertError(
        starImportError(
            2,
            "import com.facebook.bar.*;",
            "                   ^",
            "Bar, Baz",
            "com.facebook.bar.Bar, com.facebook.bar.Baz"));
  }

  /** Generates one source file in the first round. */
  private static class SourceGenerator extends AbstractProcessor {
    private final String typeName;
    private final String source;
    private boolean generated = false;

    private SourceGenerator(String typeName, String source) {
      this.typeName = typeName;
      this.source = source;
    }

    @Override
    public Set<String> getSupportedAnnotationTypes() {
      return ImmutableSet.of("*");
    }

    @Override
    public SourceVersion getSupportedSourceVersion() {
      return SourceVersion.latestSupported();
    }

    @Override
    public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
      if (!generated) {
        generated = true;
        try (Writer writer = processingEnv.getFiler().createSourceFile(typeName).openWriter()) {
          writer.write(source);
        } catch (IOException e) {
          throw new UncheckedIOException(e);
        }
      }
      return false;
    }
  }

  protected void compileWithValidation(String source) throws IOException {
    compileWithValidation(ImmutableMap.of("Foo.java", source));
  }

  protected Iterable<? extends CompilationUnitTree> compileWithValidation(
      Map<String, String> sources) throws IOException {
    Iterable<? extends CompilationUnitTree> units = compile(sources, taskListenerFactory);
    taskListenerFactory.finishBridgeChecks();
    return units;
  }

  private void assertFixTextsOfferOnlySourceOnlyAbiDeps(String provider) {
    List<String> messages = testCompiler.getErrorMessages();
    assertFalse(messages.isEmpty());
    for (String message : messages) {
      assertTrue(message, message.contains(provider));
      assertTrue(message, message.contains("source_only_abi_deps"));
      assertFalse(message, message.contains("required_for_source_only_abi"));
    }
  }
}
