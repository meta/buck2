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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    // `Foo.put(Ctx, int)` would still replace `O.put(Missing, int)` with `Missing` on the reduced
    // classpath: `Ctx` decides, and the check of same-name methods reports it.
    compileTypeArgumentCase(
        "O.java",
        "public abstract class O { public void put(com.facebook.baz.Missing m, int i) {} }",
        "Foo.java",
        "public class Foo extends O implements com.facebook.bar.S2<com.facebook.baz.Missing> {"
            + " public void put(com.facebook.baz.Ctx c, int i) {} }");
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    // Not modelled: source-only ABI generation would take `CProt.get` only after no method of
    // `Foo`'s members was taken, and its bridge would be protected where javac's is public.
    compileTypeArgumentCase(
        "Foo.java",
        "import java.util.List; public class Foo extends com.facebook.bar.CProt"
            + " implements com.facebook.bar.I<com.facebook.baz.Missing> {"
            + " public Number get(boolean b, List<String> l) { return 0; }"
            + " @Override public Integer get(com.facebook.baz.Missing m, List<String> l)"
            + " { return 0; } }");
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
  public void testAClassFileMethodWithAnArrayParameterLeavesTheBridgeUnchecked()
      throws IOException {
    // Not modelled: arrays.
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
  }

  @Test
  public void testAGenericOverloadWithSeveralBoundsLeavesTheBridgeUnchecked() throws IOException {
    compileTypeArgumentCase(
        "Foo.java",
        "public class Foo implements com.facebook.bar.BinBound<com.facebook.baz.Missing> {"
            + " public <X extends Number & Runnable> Number get(boolean b, String s) { return 0; }"
            + " @Override public <X extends Number & Runnable> Integer"
            + " get(com.facebook.baz.Missing m, String s) { return 0; } }");
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertNoBridgeFindings();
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
    assertSupertypeOverloadIsNotReported(
        "class Base { public void set(Long v) {} }",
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
