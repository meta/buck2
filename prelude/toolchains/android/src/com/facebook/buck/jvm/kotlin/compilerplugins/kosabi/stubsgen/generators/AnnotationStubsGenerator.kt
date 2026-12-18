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
import com.facebook.kotlin.compilerplugins.kosabi.common.Logger
import com.facebook.kotlin.compilerplugins.kosabi.common.filterDifferentOuterClassIn
import com.facebook.kotlin.compilerplugins.kosabi.common.outerClassOnlyQualifier
import com.facebook.kotlin.compilerplugins.kosabi.common.stub.model.KStub
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.calculateQualifierList
import org.jetbrains.kotlin.psi.KtAnnotationEntry
import org.jetbrains.kotlin.psi.KtClassLiteralExpression
import org.jetbrains.kotlin.psi.KtCollectionLiteralExpression
import org.jetbrains.kotlin.psi.KtDotQualifiedExpression
import org.jetbrains.kotlin.psi.KtExpression
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtNameReferenceExpression
import org.jetbrains.kotlin.psi.KtUserType
import org.jetbrains.kotlin.psi.psiUtil.getChildOfType

/**
 * Tuned stub type to Annotation Class
 * 1. ClassDeclaration's AnnotationEntry
 * 2. (TODO) function parameters
 * 3. (TODO) primary constructor
 */
class AnnotationStubsGenerator : StubsGenerator {
  override fun generateStubs(context: GenerationContext) {
    fun filterCandidates(imports: Collection<FullTypeQualifier>): List<FullTypeQualifier> =
        imports.filterDifferentOuterClassIn(context.declaredTypes).filterNot {
          context.externalTypeReferences.contains(it.outerClassOnlyQualifier())
        }
    val candidatesByFile =
        context.importedTypesByFile.mapValues { (_, imports) -> filterCandidates(imports) }
    val pooledCandidates = filterCandidates(context.importedTypes)
    val modulePkg = context.packageName()?.split(".").orEmpty()

    context.annotationEntries
        .mapNotNull { it.typeReference?.getChildOfType<KtUserType>() }
        .forEach { annotationType ->
          stubFor(
              context,
              candidatesByFile,
              pooledCandidates,
              modulePkg,
              annotationType.calculateQualifierList(),
              annotationType.containingKtFile,
          )
              ?.type = KStub.Type.ANNOTATION
        }

    // A class that `@OptIn` or `@SubclassOptInRequired` names is an opt-in marker: an annotation
    // class annotated `@RequiresOptIn`. Its stub says so, as the marker it stands for does.
    context.annotationEntries
        .filter { it.isOptInEntry(context) }
        .flatMap { it.valueArguments }
        .flatMap { argument ->
          when (val expression = argument.getArgumentExpression()) {
            is KtCollectionLiteralExpression -> expression.getInnerExpressions()
            null -> emptyList()
            else -> listOf(expression)
          }
        }
        .mapNotNull { (it as? KtClassLiteralExpression)?.receiverExpression }
        .forEach { marker ->
          val qualifiers = marker.qualifiers()
          if (qualifiers.isEmpty()) return@forEach
          stubFor(
              context,
              candidatesByFile,
              pooledCandidates,
              modulePkg,
              qualifiers,
              marker.containingKtFile,
          )
              ?.let {
                it.type = KStub.Type.ANNOTATION
                it.requiresOptIn = true
              }
        }
  }

  private fun stubFor(
      context: GenerationContext,
      candidatesByFile: Map<KtFile, List<FullTypeQualifier>>,
      pooledCandidates: Collection<FullTypeQualifier>,
      modulePkg: List<String>,
      genFullQualifier: List<String>,
      file: KtFile,
  ): KStub? {
    val fileCandidates = candidatesByFile[file] ?: pooledCandidates
    val imp =
        context.resolveImportedType(fileCandidates, genFullQualifier.first(), file)
            ?: context.resolveStarImportedType(pooledCandidates, genFullQualifier.first(), file)

    val pkg: String
    val name: String
    val inners: List<String>
    if (imp != null) {
      pkg = imp.pkgAsString()
      name = imp.names.first()
      inners = imp.names.drop(1) + genFullQualifier.drop(1)
    } else {
      // No import matches. A qualifier carrying its own package is written out in full; one
      // that carries none names a type of the module's own package. Either way this only
      // retypes a stub that already exists, so it cannot invent an annotation: an annotation
      // left as a plain class is what makes the use site unresolvable.
      val written = FullTypeQualifier(genFullQualifier).withMemberAsNestedName()
      if (written.pkg.isEmpty() && modulePkg.isNotEmpty()) {
        pkg = modulePkg.joinToString(".")
        name = genFullQualifier.first()
        inners = genFullQualifier.drop(1)
      } else {
        if (written.names.isEmpty()) return null
        pkg = written.pkgAsString()
        name = written.names.first()
        inners = written.names.drop(1)
      }
    }

    val stub =
        context.stubsContainer.find(pkg, name, inners)
            ?: nestUnderStubbedOuter(context, pkg, name, inners)
    if (stub == null) {
      Logger.log(
          """
          |  [Warning] stub not found
          |    - name: $pkg:$name
          |    - inners: $inners
        """
              .trimMargin(),
      )
    }
    return stub
  }

  // `kotlin.OptIn` and `kotlin.SubclassOptInRequired`, written plain (kotlin is a default import)
  // or in full. A plain name resolves as Kotlin ranks scopes: an explicit import of the name
  // (`import kotlin.OptIn`, or any import aliased to it) decides alone; then a declaration of the
  // module in the file's own package, which is another annotation; then a star import of a package
  // that the module or its classpath gives such a class, also another annotation.
  private fun KtAnnotationEntry.isOptInEntry(context: GenerationContext): Boolean {
    val written =
        typeReference?.getChildOfType<KtUserType>()?.calculateQualifierList() ?: return false
    val simpleName = written.lastOrNull() ?: return false
    if (simpleName !in OPT_IN_ANNOTATIONS) return false
    if (written.size > 1) return written == listOf("kotlin", simpleName)
    val imports = containingKtFile.importDirectives
    val explicit = imports.firstOrNull {
      !it.isAllUnder && (it.aliasName ?: it.importedFqName?.shortName()?.asString()) == simpleName
    }
    if (explicit != null) return explicit.importedFqName?.asString() == "kotlin.$simpleName"
    val samePackage = FullTypeQualifier(context.packageSegmentsOf(containingKtFile) + simpleName)
    if (samePackage in context.declaredTypes) return false
    return imports.none {
      val imported = it.importedFqName ?: return@none false
      if (!it.isAllUnder || imported.asString() == "kotlin") return@none false
      val starred = FullTypeQualifier(
          imported.pathSegments().map { segment -> segment.asString() } + simpleName,
      )
      starred in context.declaredTypes || starred in context.externalTypeReferences
    }
  }

  // `Marker` and `com.dep.Outer.Marker` of `Marker::class` and `com.dep.Outer.Marker::class`.
  private fun KtExpression.qualifiers(): List<String> =
      when (this) {
        is KtNameReferenceExpression -> listOf(getReferencedName())
        is KtDotQualifiedExpression -> {
          val receiver = receiverExpression.qualifiers()
          val selector = (selectorExpression as? KtNameReferenceExpression)?.getReferencedName()
          if (receiver.isEmpty() || selector == null) emptyList() else receiver + selector
        }
        else -> emptyList()
      }

  // A nested annotation written only as `@Outer.Inner`, same-package and unimported, reaches no
  // other generator: there is no import for InnerClassStubsGenerator to walk, and
  // SamePackageClassStubsGenerator counts the annotation's own referencedName as a known symbol, so
  // nothing fabricates the inner. Nesting it is only safe when the outer is itself a stub: an outer
  // that is stubbed is off the reduced classpath, so everything nested in it is too, and the inner
  // cannot shadow a type that would otherwise resolve.
  private fun nestUnderStubbedOuter(
      context: GenerationContext,
      pkg: String,
      name: String,
      inners: List<String>,
  ): KStub? {
    if (inners.isEmpty()) return null
    var stubToEdit = context.stubsContainer.find(pkg, name) ?: return null
    var innerPkg = "$pkg.$name"
    for (innerName in inners) {
      val innerStub =
          stubToEdit.innerStubs.find { it.name == innerName }
              ?: KStub(innerPkg, innerName).also { stubToEdit.innerStubs += it }
      innerPkg = "$innerPkg.$innerName"
      stubToEdit = innerStub
    }
    return stubToEdit
  }
}

private val OPT_IN_ANNOTATIONS = setOf("OptIn", "SubclassOptInRequired")
