/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kotlin.compilerplugins.kosabi.stubsgen.generators

import com.facebook.kotlin.compilerplugins.kosabi.common.FullTypeQualifier
import com.facebook.kotlin.compilerplugins.kosabi.common.JavaLangDefaultImports
import com.facebook.kotlin.compilerplugins.kosabi.common.filterDifferentOuterClassIn
import com.facebook.kotlin.compilerplugins.kosabi.common.outerClassOnlyQualifier
import com.facebook.kotlin.compilerplugins.kosabi.common.stub.model.KStub

/**
 * [PrimitiveStubsGenerator] generates OPEN CLASSES stubs for all alien classes.
 *
 * Alien Class = Class outside of Project Context.
 */
class PrimitiveStubsGenerator(private val postfixToSkip: String?) : StubsGenerator {

  override fun generateStubs(context: GenerationContext) {
    // Java imports join the creation set: stub-if-missing is file-independent. They stay out of
    // every resolution pool (see GenerationContext.javaImportedTypes) and are filtered only against
    // classpath external types so mixed Kotlin+Java modules still emit stubs for sibling classes
    // referenced only from Java sources when lazy skeletons do not load them.
    val kotlinImports =
        context.importedTypes.filterNot {
          context.externalTypeReferences.contains(it.outerClassOnlyQualifier())
        }
    val javaImports =
        context.javaImportedTypes.filterNot {
          context.classpathExternalTypeReferences.contains(it.outerClassOnlyQualifier())
        }
    val imports: Set<FullTypeQualifier> = (kotlinImports + javaImports).toSet()

    // We're creating simple stubs for everything we found not in classpaths
    imports
        .filterNot { it.pkgAsString().isSdkImport() }
        .filterDifferentOuterClassIn(context.declaredTypes)
        .filterNot { imp ->
          // Never fabricate a class the classpath already provides: the entry-name scan
          // misses skip-listed jars and typeless Kotlin declarations (typealiases), and a
          // phantom stub first on the abi-gen classpath shadows the real declaration.
          context.kotlinClasspathDeclarations.isProvided(imp.pkg, imp.names.first())
        }
        .filterNot { imp ->
          postfixToSkip != null &&
              imp.pkgAsString() == context.packageName() &&
              imp.names.first().endsWith(postfixToSkip)
        }
        .forEach { imp ->
          val pkg = imp.pkgAsString()
          val name = imp.names.first()
          // A lower-case-initial class name is stubbed only when usage proved its import a type.
          val isClassName = name.first().isUpperCase() || context.isProvenTypeImport(imp.pkg + name)
          if (isClassName && context.stubsContainer.find(pkg, name) == null) {
            context.stubsContainer.add(KStub(pkg, name))
          }
        }
  }
}

// Every package of kotlin-stdlib for the JVM (1.8.0 through 2.5.0-RC): the packages with class
// files, `kotlin.streams` (whose facade lives in `kotlin.streams.jdk8`), and `kotlin.native` and
// `kotlin.native.concurrent` (optional-expectation annotations that only the module metadata
// declares). Their types are SDK without a classpath lookup: built-ins such as `kotlin.Any` and
// `kotlin.collections.List` have no class file. Other `kotlin.*` packages come from other
// libraries (kotlin-reflect, kotlin-scripting-common) and get no fast path.
private val KOTLIN_STDLIB_PACKAGES = setOf(
    "kotlin",
    "kotlin.annotation",
    "kotlin.collections",
    "kotlin.collections.builders",
    "kotlin.collections.jdk8",
    "kotlin.collections.unsigned",
    "kotlin.comparisons",
    "kotlin.concurrent",
    "kotlin.concurrent.atomics",
    "kotlin.concurrent.internal",
    "kotlin.contracts",
    "kotlin.coroutines",
    "kotlin.coroutines.cancellation",
    "kotlin.coroutines.debug",
    "kotlin.coroutines.intrinsics",
    "kotlin.coroutines.jvm.internal",
    "kotlin.enums",
    "kotlin.experimental",
    "kotlin.internal",
    "kotlin.internal.jdk7",
    "kotlin.internal.jdk8",
    "kotlin.io",
    "kotlin.io.encoding",
    "kotlin.io.path",
    "kotlin.jdk7",
    "kotlin.js",
    "kotlin.jvm",
    "kotlin.jvm.functions",
    "kotlin.jvm.internal",
    "kotlin.jvm.internal.markers",
    "kotlin.jvm.internal.unsafe",
    "kotlin.jvm.jdk8",
    "kotlin.jvm.optionals",
    "kotlin.math",
    "kotlin.native",
    "kotlin.native.concurrent",
    "kotlin.properties",
    "kotlin.random",
    "kotlin.random.jdk8",
    "kotlin.ranges",
    "kotlin.reflect",
    "kotlin.sequences",
    "kotlin.streams",
    "kotlin.streams.jdk8",
    "kotlin.system",
    "kotlin.text",
    "kotlin.text.jdk8",
    "kotlin.text.unicode",
    "kotlin.time",
    "kotlin.time.jdk8",
    "kotlin.uuid",
)
private const val JAVA_STDLIB_PREFIX = "java"
// `jdk.compiler` classes are loaded from JRT rather than `jvmClasspathRoots`. Generated stubs would
// shadow the real classes and erase inherited member contracts used for JVM descriptor lowering.
private val JDK_COMPILER_PACKAGE_PREFIXES = listOf(
    "com.sun.source",
    "com.sun.tools.javac",
    "javax.annotation.processing",
    "javax.lang.model",
    "javax.tools",
)

// kotlin.Unit - is an SDK class
// kotlin.script.experimental.api.SourceCode - is not (kotlin-scripting-common)
// kotlinx.Parcelize - is not
private fun isKotlinSdk(pkg: String): Boolean = pkg in KOTLIN_STDLIB_PACKAGES

private fun isJavaSdk(pkg: String): Boolean =
    pkg == JAVA_STDLIB_PREFIX ||
        pkg.startsWith("$JAVA_STDLIB_PREFIX.") ||
        JDK_COMPILER_PACKAGE_PREFIXES.any { prefix ->
          pkg == prefix || pkg.startsWith("$prefix.")
        }

internal fun String.isSdkImport(): Boolean = isKotlinSdk(this) || isJavaSdk(this)

fun FullTypeQualifier.isSdkQualifier(): Boolean {
  val pkg = pkgAsString()
  return isKotlinSdk(pkg) || isJavaSdk(pkg)
}

// Types that don't require imports (auto-imported)
fun FullTypeQualifier.isAutoImported(): Boolean = JavaLangDefaultImports.isAutoImported(this)
