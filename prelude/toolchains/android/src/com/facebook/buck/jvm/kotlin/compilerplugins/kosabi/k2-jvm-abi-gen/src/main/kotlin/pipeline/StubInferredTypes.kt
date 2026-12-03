/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:SuppressWarnings("PackageLocationMismatch")
@file:OptIn(
    org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess::class,
    org.jetbrains.kotlin.fir.symbols.SymbolInternals::class,
    org.jetbrains.kotlin.fir.expressions.UnresolvedExpressionTypeAccess::class,
)

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.isStub
import org.jetbrains.kotlin.KtPsiSourceElement
import org.jetbrains.kotlin.KtSourceElement
import org.jetbrains.kotlin.descriptors.Visibilities
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirMemberDeclaration
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.utils.visibility
import org.jetbrains.kotlin.fir.expressions.FirExpression
import org.jetbrains.kotlin.fir.expressions.FirResolvable
import org.jetbrains.kotlin.fir.originalForSubstitutionOverride
import org.jetbrains.kotlin.fir.references.FirResolvedNamedReference
import org.jetbrains.kotlin.fir.resolve.providers.symbolProvider
import org.jetbrains.kotlin.fir.symbols.impl.FirCallableSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirClassSymbol
import org.jetbrains.kotlin.fir.types.ConeClassLikeType
import org.jetbrains.kotlin.fir.types.ConeDefinitelyNotNullType
import org.jetbrains.kotlin.fir.types.ConeErrorType
import org.jetbrains.kotlin.fir.types.ConeFlexibleType
import org.jetbrains.kotlin.fir.types.ConeIntersectionType
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.ConeKotlinTypeProjection
import org.jetbrains.kotlin.fir.types.coneTypeOrNull
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.load.kotlin.JvmPackagePartSource
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtNamedFunction
import org.jetbrains.kotlin.psi.KtProperty

/**
 * The non-private declarations of [files] without a written type whose initializer, getter,
 * delegate or expression body reads a class that stubgen fabricated, directly or through another
 * declaration without a written type (private ones included): it calls a member of one, constructs
 * one, or has a subexpression whose type mentions one (an `object` or companion used as a value, a
 * stub-typed parameter or receiver, a `List<Stub>`). Private declarations, members of private
 * classes and declarations whose type did not resolve at all are left out: the first two are not
 * consumer-visible, and the ABI validation already reports the last.
 *
 * A class counts as a stub when the class the compiler resolved comes from a stub classpath root
 * ([isFabricatedStub]), so no classpath root is listed.
 */
internal fun findStubInferredTypes(
    session: FirSession,
    files: List<FirFile>,
): List<StubInferredType> {
  val stubs = StubClasses(session)
  val nodes = LinkedHashMap<FirCallableSymbol<*>, Node>()
  for (file in files) {
    val ktFile = file.source.psiOrNull() as? KtFile
    if (ktFile != null && ktFile.isStub()) continue
    val pkg = file.packageDirective.packageFqName.asString()
    collect(file.declarations, if (pkg.isEmpty()) "" else "$pkg.", true, nodes)
  }
  for (node in nodes.values) {
    stubReads(node.bodies, stubs, nodes.keys).let {
      node.reads += it.first
      node.uses += it.second
    }
  }
  // A declaration without a written type that uses another one gets its type through it, so
  // stub reads propagate along those uses, private declarations included.
  var changed = true
  while (changed) {
    changed = false
    for (node in nodes.values) {
      for (used in node.uses) {
        val usedNode = nodes.getValue(used)
        if (usedNode.reads.isEmpty() || usedNode === node) continue
        val via = usedNode.name
        if (node.reads.add(via)) changed = true
        if (node.reads.addAll(usedNode.reads)) changed = true
      }
    }
  }
  return nodes.values
      .filter { it.reported && it.reads.isNotEmpty() }
      .map { StubInferredType(it.name, it.reads.toList(), it.position) }
}

/** A declaration without a written type and what its type is inferred from. */
private class Node(
    val name: String,
    val reported: Boolean,
    val bodies: List<FirElement>,
    val position: SourcePosition?,
) {
  val reads = linkedSetOf<String>()
  val uses = linkedSetOf<FirCallableSymbol<*>>()
}

private class StubClasses(private val session: FirSession) {
  private val classes = HashMap<ClassId, Boolean>()
  private val facades = HashMap<String, Boolean>()

  fun isStub(classId: ClassId): Boolean =
      !classId.isLocal &&
          classes.getOrPut(classId) {
            (session.symbolProvider.getClassLikeSymbolByClassId(classId) as? FirClassSymbol<*>)
                ?.isFabricatedStub() ?: false
          }

  /** The stub facade that declares the top-level callable [symbol], if any. */
  fun stubFacade(symbol: FirCallableSymbol<*>): String? {
    val source = symbol.fir.containerSource as? JvmPackagePartSource ?: return null
    val location = source.knownJvmBinaryClass?.location ?: return null
    val stub = facades.getOrPut(location) { isStubClassFileLocation(location) }
    return if (stub)
        (source.facadeClassName ?: source.className)
            .fqNameForTopLevelClassMaybeWithDollars
            .asString()
    else null
  }
}

private fun collect(
    declarations: List<FirDeclaration>,
    owner: String,
    visible: Boolean,
    nodes: MutableMap<FirCallableSymbol<*>, Node>,
) {
  for (declaration in declarations) {
    when (declaration) {
      is FirRegularClass ->
          collect(
              declaration.declarations,
              declaration.symbol.classId.asSingleFqName().asString() + ".",
              visible && !declaration.isPrivate(),
              nodes,
          )
      is FirProperty -> {
        val psi = declaration.source.psiOrNull() as? KtProperty ?: continue
        if (psi.typeReference != null) continue
        if (declaration.returnTypeRef.coneTypeOrNull is ConeErrorType) continue
        nodes[declaration.symbol] =
            Node(
                owner + declaration.name.asString(),
                visible && !declaration.isPrivate(),
                listOfNotNull(
                    declaration.initializer,
                    declaration.delegate,
                    declaration.getter?.body,
                ),
                psi.position(),
            )
      }
      is FirFunction -> {
        val psi = declaration.source.psiOrNull() as? KtNamedFunction ?: continue
        if (psi.typeReference != null || !psi.hasBody() || psi.hasBlockBody()) continue
        if (declaration.returnTypeRef.coneTypeOrNull is ConeErrorType) continue
        nodes[declaration.symbol] =
            Node(
                owner + psi.name,
                visible && !declaration.isPrivate(),
                listOfNotNull(declaration.body),
                psi.position(),
            )
      }
      else -> Unit
    }
  }
}

private fun FirMemberDeclaration.isPrivate(): Boolean = Visibilities.isPrivate(visibility)

/**
 * Stub classes and members that [elements] read, in first-read order, and the [inferred]
 * declarations they use.
 */
private fun stubReads(
    elements: List<FirElement>,
    stubs: StubClasses,
    inferred: Set<FirCallableSymbol<*>>,
): Pair<List<String>, Set<FirCallableSymbol<*>>> {
  val reads = linkedSetOf<String>()
  val uses = linkedSetOf<FirCallableSymbol<*>>()
  fun readType(type: ConeKotlinType) {
    when (type) {
      is ConeFlexibleType -> {
        readType(type.lowerBound)
        readType(type.upperBound)
      }
      is ConeDefinitelyNotNullType -> readType(type.original)
      is ConeIntersectionType -> type.intersectedTypes.forEach(::readType)
      is ConeClassLikeType -> {
        val classId = type.lookupTag.classId
        if (stubs.isStub(classId)) reads += classId.asSingleFqName().asString()
        for (argument in type.typeArguments) {
          (argument as? ConeKotlinTypeProjection)?.type?.let(::readType)
        }
      }
      else -> Unit
    }
  }
  val visitor =
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          if (element is FirResolvable) {
            val symbol =
                (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                    as? FirCallableSymbol<*>
            if (symbol != null) {
              val original = symbol.fir.originalForSubstitutionOverride?.symbol ?: symbol
              if (original in inferred) uses += original
              val owner =
                  symbol.callableId
                      ?.classId
                      ?.takeIf { stubs.isStub(it) }
                      ?.asSingleFqName()
                      ?.asString()
                      ?: symbol
                          .takeIf { symbol.callableId?.classId == null }
                          ?.let(stubs::stubFacade)
              if (owner != null) reads += owner + "." + symbol.name.asString()
            }
          }
          if (element is FirExpression) element.coneTypeOrNull?.let(::readType)
          element.acceptChildren(this)
        }
      }
  elements.forEach { it.accept(visitor) }
  return reads.toList() to uses
}

private fun KtSourceElement?.psiOrNull() = (this as? KtPsiSourceElement)?.psi

private fun org.jetbrains.kotlin.com.intellij.psi.PsiElement.position(): SourcePosition? {
  val file = containingFile ?: return null
  val path = file.virtualFile?.path ?: file.name
  val text = file.text ?: return null
  val offset = textOffset.coerceIn(0, text.length)
  val lineStart = text.lastIndexOf('\n', offset - 1) + 1
  return SourcePosition(
      path,
      text.substring(0, offset).count { it == '\n' } + 1,
      offset - lineStart + 1,
  )
}
