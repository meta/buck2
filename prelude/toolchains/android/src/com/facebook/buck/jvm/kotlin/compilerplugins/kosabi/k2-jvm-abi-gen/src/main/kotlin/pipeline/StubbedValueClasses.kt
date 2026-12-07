/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

@file:Suppress("PackageLocationMismatch", "OPT_IN_USAGE_ERROR")
@file:OptIn(com.facebook.DirectDeclarationsAccessCompat::class)

package com.facebook

import com.facebook.buck.jvm.kotlin.compilerplugins.common.isStub
import org.jetbrains.kotlin.KtPsiSourceElement
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirMemberDeclaration
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.primaryConstructorIfAny
import org.jetbrains.kotlin.fir.declarations.utils.effectiveVisibility
import org.jetbrains.kotlin.fir.declarations.valueClassRepresentation
import org.jetbrains.kotlin.fir.resolve.fullyExpandedType
import org.jetbrains.kotlin.fir.resolve.providers.symbolProvider
import org.jetbrains.kotlin.fir.symbols.SymbolInternals
import org.jetbrains.kotlin.fir.symbols.impl.FirClassSymbol
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.classId
import org.jetbrains.kotlin.fir.types.coneTypeOrNull
import org.jetbrains.kotlin.fir.types.isMarkedNullable
import org.jetbrains.kotlin.fir.types.lowerBoundIfFlexible
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.psi.KtFile

/**
 * One `KOSABI_STUBBED_VALUE_CLASS` message per non-private declaration of [files] whose JVM name or
 * descriptor depends on a class this compile has only as a Kosabi stub while [valueClasses] says it
 * is a value class: a value parameter, receiver, context parameter or return type, or the
 * underlying type of one of this module's value classes. A value class mangles the names of the
 * functions that take it and unboxes to its underlying type; its stub is a plain class, so the ABI
 * would name and type those functions differently from the class ABI.
 *
 * [valueClasses] holds `<package>.<simple name>` lines, so a stub matches by its package and its
 * innermost name. A line may end in ` boxed-nullable`: that value class's underlying type is
 * primitive or nullable, so its nullable form is the boxed class, as for its stub, and a nullable
 * use of it where nothing mangles (a top-level return type) is not refused.
 */
internal fun findStubbedValueClasses(
    session: FirSession,
    files: List<FirFile>,
    valueClasses: Set<String>,
): List<String> {
  if (valueClasses.isEmpty()) return emptyList()
  val names = valueClasses.mapTo(HashSet()) { it.substringBefore(' ') }
  val boxedNullable =
      valueClasses
          .filter { it.endsWith(" $BOXED_NULLABLE") }
          .mapTo(HashSet()) { it.substringBefore(' ') }
  val stubs = HashMap<ClassId, Boolean>()
  fun stubbedValueClass(type: ConeKotlinType?, unmangled: Boolean): String? {
    val expanded = type?.fullyExpandedType(session)?.lowerBoundIfFlexible() ?: return null
    val classId = expanded.classId ?: return null
    if (classId.isLocal) return null
    val name =
        classId.packageFqName.asString().let { if (it.isEmpty()) "" else "$it." } +
            classId.shortClassName.asString()
    if (name !in names) return null
    if (unmangled && expanded.isMarkedNullable && name in boxedNullable) return null
    return name.takeIf { stubs.getOrPut(classId) { isStubClass(session, classId) } }
  }
  val found = ArrayList<String>()
  for (file in files) {
    val ktFile = (file.source as? KtPsiSourceElement)?.psi as? KtFile
    if (ktFile != null && ktFile.isStub()) continue
    val path = file.sourceFile?.path ?: file.name
    val prefix =
        file.packageDirective.packageFqName.asString().let { if (it.isEmpty()) "" else "$it." }
    collect(session, file.declarations, prefix, path, ::stubbedValueClass, found, topLevel = true)
  }
  return found
}

@OptIn(SymbolInternals::class)
private fun collect(
    session: FirSession,
    declarations: List<FirDeclaration>,
    prefix: String,
    path: String,
    stubbedValueClass: (ConeKotlinType?, Boolean) -> String?,
    found: MutableList<String>,
    topLevel: Boolean = false,
) {
  for (declaration in declarations) {
    if (declaration is FirMemberDeclaration && declaration.effectiveVisibility.privateApi) continue
    when (declaration) {
      is FirRegularClass -> {
        val name = prefix + declaration.name.asString()
        if (declaration.valueClassRepresentation != null) {
          val underlying =
              declaration.symbol
                  .primaryConstructorIfAny(session)
                  ?.fir
                  ?.valueParameters
                  ?.singleOrNull()
                  ?.returnTypeRef
                  ?.coneTypeOrNull
          stubbedValueClass(underlying, true)?.let { found += message(name, path, it) }
        }
        collect(session, declaration.declarations, "$name.", path, stubbedValueClass, found)
      }
      is FirCallableDeclaration -> {
        val types = ArrayList<ConeKotlinType?>()
        types += declaration.receiverParameter?.typeRef?.coneTypeOrNull
        types += declaration.contextParameters.map { it.returnTypeRef.coneTypeOrNull }
        if (declaration is FirFunction) {
          types += declaration.valueParameters.map { it.returnTypeRef.coneTypeOrNull }
        }
        // A `var`'s setter takes its type as a value parameter, which mangles even when nullable.
        val setter = (declaration as? FirProperty)?.takeIf { it.isVar }?.setter
        if (setter != null && !setter.effectiveVisibility.privateApi) {
          types += declaration.returnTypeRef.coneTypeOrNull
        }
        val name = prefix + (declaration.symbol.callableId?.callableName?.asString() ?: "<init>")
        // A member's name mangles on its return type; a top-level one's does not.
        val returned = stubbedValueClass(declaration.returnTypeRef.coneTypeOrNull, topLevel)
        (types.mapNotNull { stubbedValueClass(it, false) } + listOfNotNull(returned))
            .distinct()
            .forEach {
              found += message(name, path, it)
            }
      }
      else -> {}
    }
  }
}

/** The [findStubbedValueClasses] line suffix for a value class whose nullable form is boxed. */
internal const val BOXED_NULLABLE = "boxed-nullable"

private fun message(declaration: String, path: String, valueClass: String): String =
    "Kosabi stubbed value class: `$declaration` ($path) has `$valueClass` in its JVM signature, " +
        "but this compile has only a Kosabi stub of it, and `$valueClass` is a value class of a " +
        "sibling module. A stub is a plain class, so the ABI would get the mangled name and the " +
        "unboxed descriptor wrong. Put the declaring module on this module's compile classpath " +
        "(`kosabi.sourceOnlyAbiDeps`) or build in chained mode. KOSABI_STUBBED_VALUE_CLASS " +
        "declaration=`$declaration` class=`$valueClass`"

/** Whether stubgen fabricated [classId]: a stub source (stub marker) or a stub class file. */
@OptIn(SymbolInternals::class)
private fun isStubClass(session: FirSession, classId: ClassId): Boolean {
  val symbol =
      session.symbolProvider.getClassLikeSymbolByClassId(classId) as? FirClassSymbol<*>
          ?: return false
  val ktFile = (symbol.source as? KtPsiSourceElement)?.psi?.containingFile as? KtFile
  if (ktFile != null) return ktFile.isStub()
  return symbol.isFabricatedStub()
}
