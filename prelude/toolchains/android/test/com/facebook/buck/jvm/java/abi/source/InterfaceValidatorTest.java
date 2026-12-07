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
import static org.junit.Assert.assertTrue;

import com.facebook.buck.jvm.java.testutil.compiler.CompilerTreeApiTest;
import com.google.common.base.Joiner;
import com.google.common.collect.ImmutableList;
import com.google.common.collect.ImmutableMap;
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
import java.util.stream.Collectors;
import javax.annotation.processing.AbstractProcessor;
import javax.annotation.processing.RoundEnvironment;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.TypeElement;
import javax.tools.ToolProvider;
import org.junit.Before;
import org.junit.Test;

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

  private static final String FOO_BRIDGING_BASE =
      "package com.facebook.foo; public abstract class Foo extends"
          + " com.facebook.bar.Base<String> { @Override public String get() { return \"\"; } }";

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
    assertNoBridgeNotes();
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
  public void testBridgeChecksReadClassFilesUntracked() throws IOException {
    // The class files only the checks read must not count as used by the compile.
    InterfaceValidator.bridgeCheckFaultForTesting =
        type -> assertTrue(type.toString(), taskListenerFactory.untracked);
    try {
      assertEquals("[]", compileWerrorAgainstWarningClassFile(true));
    } finally {
      InterfaceValidator.bridgeCheckFaultForTesting = null;
    }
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
    assertNoBridgeNotes();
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
    assertNoBridgeNotes();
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

  private List<String> bridgeNotes() {
    return testCompiler.getNoteMessages().stream()
        .filter(m -> m.contains("Source-only ABI generation cannot compute bridge methods"))
        .collect(Collectors.toList());
  }

  private void assertNoBridgeNotes() {
    assertEquals(testCompiler.getDiagnosticMessages().toString(), 0, bridgeNotes().size());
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
