/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:Suppress("PackageLocationMismatch")
@file:OptIn(
    org.jetbrains.kotlin.fir.declarations.DirectDeclarationsAccess::class,
    org.jetbrains.kotlin.fir.symbols.SymbolInternals::class,
    org.jetbrains.kotlin.fir.expressions.UnresolvedExpressionTypeAccess::class,
)

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.isStub
import java.util.Collections
import java.util.IdentityHashMap
import org.jetbrains.kotlin.KtPsiSourceElement
import org.jetbrains.kotlin.KtSourceElement
import org.jetbrains.kotlin.descriptors.Visibilities
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.FirAnonymousObject
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirMemberDeclaration
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.utils.visibility
import org.jetbrains.kotlin.fir.expressions.FirAnonymousObjectExpression
import org.jetbrains.kotlin.fir.expressions.FirBlock
import org.jetbrains.kotlin.fir.expressions.FirExpression
import org.jetbrains.kotlin.fir.expressions.FirResolvable
import org.jetbrains.kotlin.fir.expressions.FirReturnExpression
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
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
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
    standInPaths: Set<String> = emptySet(),
    checkStubs: Boolean = true,
    shadowing: UnreadableShadowing? = null,
): List<StubInferredType> {
  val stubs = StubClasses(session)
  val nodes = LinkedHashMap<FirCallableSymbol<*>, Node>()
  val ownDeclarations: MutableSet<FirDeclaration> = Collections.newSetFromMap(IdentityHashMap())
  for (file in files) {
    val ktFile = file.source.psiOrNull() as? KtFile
    if (ktFile != null && ktFile.isStub()) continue
    val own = file.sourceFile?.path !in standInPaths
    if (own) ownDeclarations += file.declarations
    val pkg = file.packageDirective.packageFqName.asString()
    collect(file.declarations, if (pkg.isEmpty()) "" else "$pkg.", own, file, nodes)
  }
  // Only nodes transitively reachable from a reported (own non-private) declaration can affect the
  // output; walking only that frontier avoids scanning bodies in hundreds of loaded stand-in files.
  val reachable = LinkedHashSet<Node>()
  val worklist = ArrayDeque<Node>()
  for (node in nodes.values) {
    if (node.reported && reachable.add(node)) {
      worklist.addLast(node)
    }
  }
  while (worklist.isNotEmpty()) {
    val node = worklist.removeFirst()
    stubReads(node.bodies, stubs, nodes.keys).let {
      if (checkStubs) node.reads += it.first
      node.uses += it.second
    }
    if (shadowing != null) {
      node.shadowed =
          node.bodies.firstNotNullOfOrNull {
            shadowing.shadowedRead(it, node.file, ownDeclarations)
          }
    }
    for (used in node.uses) {
      val usedNode = nodes.getValue(used)
      if (reachable.add(usedNode)) {
        worklist.addLast(usedNode)
      }
    }
  }
  // A declaration without a written type that uses another one gets its type through it, so
  // stub reads propagate along those uses, private declarations included.
  var changed = true
  while (changed) {
    changed = false
    for (node in reachable) {
      for (used in node.uses) {
        val usedNode = nodes.getValue(used)
        if (usedNode.reads.isEmpty() || usedNode === node) continue
        val via = usedNode.name
        if (node.reads.add(via)) changed = true
        if (node.reads.addAll(usedNode.reads)) changed = true
      }
      for (used in node.uses) {
        val usedNode = nodes.getValue(used)
        if (node.shadowed != null || usedNode.shadowed == null || usedNode === node) continue
        node.shadowed = "${usedNode.shadowed}, in `${usedNode.name}`"
        changed = true
      }
    }
  }
  return reachable
      .filter { it.reported && (it.reads.isNotEmpty() || it.shadowed != null) }
      .map { StubInferredType(it.name, it.reads.toList(), it.position, it.shadowed) }
}

/** A declaration without a written type and what its type is inferred from. */
private class Node(
    val name: String,
    val reported: Boolean,
    val bodies: List<FirElement>,
    val position: SourcePosition?,
    val file: FirFile,
) {
  /** The first call an unreadable dependency may shadow, described, or null. */
  var shadowed: String? = null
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
    file: FirFile,
    nodes: MutableMap<FirCallableSymbol<*>, Node>,
) {
  for (declaration in declarations) {
    when (declaration) {
      is FirRegularClass ->
          collect(
              declaration.declarations,
              declaration.symbol.classId.asSingleFqName().asString() + ".",
              visible && !declaration.isPrivate(),
              file,
              nodes,
          )
      is FirProperty -> {
        val psi = declaration.source.psiOrNull() as? KtProperty
        if (psi != null) {
          if (psi.typeReference != null) continue
        } else if (
            declaration.returnTypeRef.source?.kind
                !is org.jetbrains.kotlin.KtFakeSourceElementKind.ImplicitTypeRef
        ) {
          continue
        }
        if (declaration.returnTypeRef.coneTypeOrNull is ConeErrorType) continue
        val reported = visible && !declaration.isPrivate()
        val rawBodies = listOfNotNull(
            declaration.initializer,
            declaration.delegate,
            declaration.getter?.body,
        )
        nodes[declaration.symbol] =
            Node(
                owner + declaration.name.asString(),
                reported,
                inferredTypeSources(reported, rawBodies, declaration.returnTypeRef),
                psi?.position(),
                file,
            )
      }
      is FirFunction -> {
        val psi = declaration.source.psiOrNull() as? KtNamedFunction
        val fnName: String
        if (psi != null) {
          if (psi.typeReference != null || !psi.hasBody() || psi.hasBlockBody()) continue
          fnName = psi.name ?: continue
        } else {
          val named =
              declaration as? org.jetbrains.kotlin.fir.declarations.FirNamedFunction ?: continue
          if (
              declaration.returnTypeRef.source?.kind !is
                  org.jetbrains.kotlin.KtFakeSourceElementKind.ImplicitTypeRef ||
                  declaration.body == null
          ) {
            continue
          }
          fnName = named.name.asString()
        }
        if (declaration.returnTypeRef.coneTypeOrNull is ConeErrorType) continue
        val reported = visible && !declaration.isPrivate()
        val rawBodies = listOfNotNull(declaration.body)
        nodes[declaration.symbol] =
            Node(
                owner + fnName,
                reported,
                inferredTypeSources(reported, rawBodies, declaration.returnTypeRef),
                psi?.position(),
                file,
            )
      }
      else -> Unit
    }
  }
}

/**
 * For a non-private declaration returning an anonymous object (`= object : Super { ... }`), Kotlin
 * approximates its public type from the anonymous object's explicit supertypes rather than its
 * member bodies. Checking only those supertypes (and the resolved return type) avoids false
 * positives from stub calls inside the object's methods while still flagging stub supertypes.
 */
private fun inferredTypeSources(
    reported: Boolean,
    rawBodies: List<FirElement>,
    returnTypeRef: FirElement,
): List<FirElement> {
  if (!reported) return rawBodies
  val anonymousObject = rawBodies.singleOrNull()?.unwrapAnonymousObject() ?: return rawBodies
  return anonymousObject.superTypeRefs + returnTypeRef
}

private fun FirElement.unwrapAnonymousObject(): FirAnonymousObject? =
    when (this) {
      is FirAnonymousObjectExpression -> anonymousObject
      is FirReturnExpression -> result.unwrapAnonymousObject()
      is FirBlock -> statements.singleOrNull()?.unwrapAnonymousObject()
      else -> null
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
          if (element is FirResolvedTypeRef) readType(element.coneType)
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
