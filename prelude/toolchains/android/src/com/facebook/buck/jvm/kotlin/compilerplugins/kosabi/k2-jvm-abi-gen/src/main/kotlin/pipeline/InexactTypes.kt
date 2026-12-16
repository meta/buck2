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
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.nio.file.StandardOpenOption
import java.util.UUID
import java.util.concurrent.CancellationException
import org.jetbrains.kotlin.KtPsiSourceElement
import org.jetbrains.kotlin.fir.FirElement
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.diagnostics.FirDiagnosticHolder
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
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
import org.jetbrains.kotlin.fir.types.coneType
import org.jetbrains.kotlin.fir.types.coneTypeOrNull
import org.jetbrains.kotlin.fir.visitors.FirVisitorVoid
import org.jetbrains.kotlin.load.kotlin.JvmPackagePartSource
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtNamedFunction
import org.jetbrains.kotlin.psi.KtProperty
import org.jetbrains.kotlin.psi.KtPropertyAccessor
import org.jetbrains.kotlin.psi.KtTypeReference

/**
 * A declaration without a written type whose type the source-only ABI may not compute exactly: a
 * line of the `inexactTypesFile` report.
 */
internal data class InexactType(
    val packageName: String,
    val kind: String,
    val name: String,
    val owner: String?,
    val path: String,
) {
  /** `<package> <fun|val|var> <name> <owner class or -> <path>`, each field [encoded]. */
  fun line(relativePath: String): String =
      listOf(packageName.ifEmpty { "<root>" }, kind, name, owner ?: "-", relativePath).joinToString(
          " ",
      ) {
        encoded(it)
      }
}

/**
 * The declarations of the module's own [files] (any visibility, top-level or in a class, stand-ins
 * and stubs left out) without a written type whose type the ABI may not compute exactly: a function
 * with an expression body, or a property, whose
 * - type did not resolve, or names a class this compile cannot resolve or that stubgen fabricated
 *   (Kosabi writes an error type as `Any?` or `error.NonExistentClass`);
 * - initializer, delegate, getter or body (what the type is inferred from) holds an error
 *   expression, reference or type, or an expression or type that names such a class: a common
 *   supertype that one of them reaches degrades silently, to `Any` say;
 * - type is inferred from a declaration without a written type, stand-ins included, whose type is
 *   inexact.
 *
 * Errors anywhere in those expressions count, even where they may not reach the type: the report
 * errs on the side of listing a declaration. A declaration whose inspection throws counts as
 * inexact and is named in [InexactTypes.failures].
 */
internal fun findInexactTypes(
    session: FirSession,
    files: List<FirFile>,
    standInPaths: Set<String>,
): InexactTypes {
  val classes = InexactClasses(session)
  val nodes = LinkedHashMap<FirCallableSymbol<*>, InexactNode>()
  for (file in files) {
    val ktFile = (file.source as? KtPsiSourceElement)?.psi as? KtFile
    if (ktFile != null && ktFile.isStub()) continue
    val path = file.sourceFile?.path ?: ktFile?.virtualFile?.path ?: file.name
    val own = path !in standInPaths
    collect(
        file.declarations,
        file.packageDirective.packageFqName.asString(),
        null,
        path,
        own,
        nodes,
    )
  }
  val (inspected, failures) =
      inspectFailingClosed(nodes.values, true to emptySet(), { it.description }) {
        inspect(it, classes, nodes.keys)
      }
  for ((node, result) in inspected) {
    node.inexact = result.first
    node.uses += result.second
  }
  var changed = true
  while (changed) {
    changed = false
    for (node in nodes.values) {
      if (!node.inexact && node.uses.any { nodes.getValue(it).inexact }) {
        node.inexact = true
        changed = true
      }
    }
  }
  return InexactTypes(
      nodes.values.filter { it.inexact && it.reported != null }.mapNotNull { it.reported },
      failures,
  )
}

/**
 * The `inexactTypesFile` lines, and a `KOSABI_INEXACT_TYPES_FAILED` message per failed inspection.
 */
internal data class InexactTypes(val types: List<InexactType>, val failures: List<String>)

/**
 * [inspect] of each of [nodes]. An exception counts the node as [failed] and adds a
 * `KOSABI_INEXACT_TYPES_FAILED` message naming it ([describe]) to the returned failures;
 * cancellation and errors propagate.
 */
internal fun <N, R> inspectFailingClosed(
    nodes: Collection<N>,
    failed: R,
    describe: (N) -> String,
    inspect: (N) -> R,
): Pair<Map<N, R>, List<String>> {
  val failures = mutableListOf<String>()
  val results = nodes.associateWith { node ->
    try {
      inspect(node)
    } catch (e: CancellationException) {
      throw e
    } catch (e: Exception) {
      failures += "KOSABI_INEXACT_TYPES_FAILED ${describe(node)}: $e"
      failed
    }
  }
  return results to failures
}

private class InexactNode(
    val declaration: FirDeclaration,
    val bodies: List<FirElement>,
    val reported: InexactType?,
    path: String,
) {
  val description: String =
      "declaration=`${(declaration as? FirCallableDeclaration)?.symbol?.callableId}` path=`$path`"

  var inexact = false
  val uses = linkedSetOf<FirCallableSymbol<*>>()
}

private fun collect(
    declarations: List<FirDeclaration>,
    packageName: String,
    owner: String?,
    path: String,
    own: Boolean,
    nodes: MutableMap<FirCallableSymbol<*>, InexactNode>,
) {
  for (declaration in declarations) {
    when (declaration) {
      is FirRegularClass ->
          collect(
              declaration.declarations,
              packageName,
              declaration.symbol.classId.asSingleFqName().asString(),
              path,
              own,
              nodes,
          )
      is FirProperty -> {
        val psi = (declaration.source as? KtPsiSourceElement)?.psi as? KtProperty ?: continue
        if (psi.typeReference != null || psi.getter?.hasWrittenType() == true) continue
        val kind = if (declaration.isVar) "var" else "val"
        nodes[declaration.symbol] =
            InexactNode(
                declaration,
                listOfNotNull(
                    declaration.initializer,
                    declaration.delegate,
                    declaration.getter?.body,
                ),
                InexactType(packageName, kind, declaration.name.asString(), owner, path).takeIf {
                  own
                },
                path,
            )
      }
      is FirFunction -> {
        val psi = (declaration.source as? KtPsiSourceElement)?.psi as? KtNamedFunction ?: continue
        // A block body without a written type returns `Unit`.
        if (psi.typeReference != null || !psi.hasBody() || psi.hasBlockBody()) continue
        nodes[declaration.symbol] =
            InexactNode(
                declaration,
                listOfNotNull(declaration.body),
                InexactType(packageName, "fun", psi.name ?: continue, owner, path).takeIf { own },
                path,
            )
      }
      else -> Unit
    }
  }
}

// `KtPropertyAccessor.returnTypeReference` is deprecated with an error in Kotlin 2.5, and its
// replacement `typeReference` does not exist in earlier versions.
private fun KtPropertyAccessor.hasWrittenType(): Boolean =
    generateSequence(firstChild) { it.nextSibling }.any { it is KtTypeReference }

/** Whether [node]'s own type or bodies are inexact, and the declarations in `inferred` it uses. */
private fun inspect(
    node: InexactNode,
    classes: InexactClasses,
    inferred: Set<FirCallableSymbol<*>>,
): Pair<Boolean, Set<FirCallableSymbol<*>>> {
  val returnTypeRef =
      when (val declaration = node.declaration) {
        is FirProperty -> declaration.returnTypeRef
        is FirFunction -> declaration.returnTypeRef
        else -> return true to emptySet()
      }
  val returnType = (returnTypeRef as? FirResolvedTypeRef)?.coneType
  var inexact =
      returnTypeRef is FirDiagnosticHolder || returnType == null || classes.inexact(returnType)
  val uses = linkedSetOf<FirCallableSymbol<*>>()
  val visitor =
      object : FirVisitorVoid() {
        override fun visitElement(element: FirElement) {
          if (element is FirDiagnosticHolder) inexact = true
          if (element is FirResolvedTypeRef) {
            if (classes.inexact(element.coneType)) inexact = true
          }
          if (element is FirExpression) {
            element.coneTypeOrNull?.let { if (classes.inexact(it)) inexact = true }
          }
          if (element is FirResolvable) {
            val symbol =
                (element.calleeReference as? FirResolvedNamedReference)?.resolvedSymbol
                    as? FirCallableSymbol<*>
            if (symbol != null) {
              val original = symbol.fir.originalForSubstitutionOverride?.symbol ?: symbol
              if (original in inferred) uses += original
              if (classes.isStubMember(symbol)) inexact = true
            }
          }
          element.acceptChildren(this)
        }
      }
  node.bodies.forEach { it.accept(visitor) }
  return inexact to uses
}

/** Which classes this compile cannot resolve or only has as a stubgen stub. */
private class InexactClasses(private val session: FirSession) {
  private val inexactClasses = HashMap<ClassId, Boolean>()

  fun inexact(classId: ClassId): Boolean =
      !classId.isLocal &&
          inexactClasses.getOrPut(classId) {
            when (val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId)) {
              null -> true
              is FirClassSymbol<*> -> symbol.isFabricatedStub() || inStubFile(symbol.fir)
              else -> false
            }
          }

  fun inexact(type: ConeKotlinType): Boolean =
      when (type) {
        is ConeErrorType -> true
        is ConeFlexibleType -> inexact(type.lowerBound) || inexact(type.upperBound)
        is ConeDefinitelyNotNullType -> inexact(type.original)
        is ConeIntersectionType -> type.intersectedTypes.any { inexact(it) }
        is ConeClassLikeType ->
            inexact(type.lookupTag.classId) ||
                type.typeArguments.any { argument ->
                  (argument as? ConeKotlinTypeProjection)?.type?.let { inexact(it) } == true
                }
        else -> false
      }

  /** Whether [symbol] is a member of such a class or a top-level declaration of a stub. */
  fun isStubMember(symbol: FirCallableSymbol<*>): Boolean {
    symbol.callableId?.classId?.let {
      return inexact(it)
    }
    if (inStubFile(symbol.fir)) return true
    val location =
        (symbol.fir.containerSource as? JvmPackagePartSource)?.knownJvmBinaryClass?.location
            ?: return false
    return stubLocations.getOrPut(location) { isStubClassFileLocation(location) }
  }

  private val stubLocations = HashMap<String, Boolean>()

  private fun inStubFile(declaration: FirDeclaration): Boolean =
      ((declaration.source as? KtPsiSourceElement)?.psi?.containingFile as? KtFile)?.isStub() ==
          true
}

/**
 * [path] relative to the longest of [directoryRoots] (the module's source roots that are
 * directories) that contains it, else to the longest of [listedRoots], else absolute; with `/`.
 */
internal fun inexactTypeSourcePath(
    path: String,
    directoryRoots: List<String>,
    listedRoots: List<String>,
): String {
  val normalized = File(path).absoluteFile.normalize().invariantPath()
  for (roots in listOf(directoryRoots, listedRoots)) {
    val root =
        roots
            .map { File(it).absoluteFile.normalize().invariantPath().trimEnd('/') + "/" }
            .filter { normalized.startsWith(it) }
            .maxByOrNull { it.length }
    if (root != null) return normalized.substring(root.length)
  }
  return normalized
}

private fun File.invariantPath(): String = path.replace(File.separatorChar, '/')

/** Deletes [report], so that a compile that fails before writing it leaves none. */
internal fun deleteInexactTypesReport(report: String) {
  try {
    Files.deleteIfExists(File(report).toPath())
  } catch (e: IOException) {
    throw IllegalStateException("inexactTypesFile: cannot delete `$report`: $e", e)
  }
}

/**
 * Writes [types] to [report], one sorted line each; an empty file when there is none. [write] fills
 * a file next to [report] that then replaces it in one atomic move, so a compile that dies or fails
 * while writing leaves no report rather than a partial one.
 */
internal fun writeInexactTypes(
    report: File,
    types: List<InexactType>,
    directoryRoots: List<String>,
    listedRoots: List<String>,
    write: (Path, ByteArray) -> Unit = { path, bytes ->
      Files.write(path, bytes, StandardOpenOption.CREATE_NEW)
    },
) {
  val lines =
      types
          .map { it.line(inexactTypeSourcePath(it.path, directoryRoots, listedRoots)) }
          .distinct()
          .sorted()
  val target = report.toPath().toAbsolutePath()
  Files.createDirectories(target.parent)
  val partial = target.resolveSibling("${target.fileName}.${UUID.randomUUID()}.partial")
  try {
    write(partial, lines.joinToString("") { it + "\n" }.toByteArray(Charsets.UTF_8))
    Files.move(partial, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
  } finally {
    Files.deleteIfExists(partial)
  }
}

/** [field] with `%` and whitespace percent-encoded, so that a line splits into its fields. */
internal fun encoded(field: String): String = buildString {
  for (char in field) {
    if (char == '%' || char.isWhitespace()) {
      for (byte in char.toString().toByteArray(Charsets.UTF_8)) {
        append('%').append("%02X".format(byte.toInt() and 0xFF))
      }
    } else {
      append(char)
    }
  }
}
