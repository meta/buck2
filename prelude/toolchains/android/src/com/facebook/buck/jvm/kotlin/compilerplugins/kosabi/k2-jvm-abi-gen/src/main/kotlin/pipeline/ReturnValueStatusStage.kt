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

import java.io.File
import org.jetbrains.kotlin.fir.FirSession
import org.jetbrains.kotlin.fir.containingClassLookupTag
import org.jetbrains.kotlin.fir.declarations.FirCallableDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclarationOrigin
import org.jetbrains.kotlin.fir.declarations.FirFile
import org.jetbrains.kotlin.fir.declarations.FirMemberDeclaration
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.declarations.FirRegularClass
import org.jetbrains.kotlin.fir.declarations.FirResolvedDeclarationStatus
import org.jetbrains.kotlin.fir.declarations.utils.sourceElement
import org.jetbrains.kotlin.fir.java.declarations.FirJavaClass
import org.jetbrains.kotlin.fir.resolve.ScopeSession
import org.jetbrains.kotlin.fir.resolve.providers.symbolProvider
import org.jetbrains.kotlin.fir.symbols.SymbolInternals
import org.jetbrains.kotlin.fir.symbols.impl.FirClassSymbol
import org.jetbrains.kotlin.fir.symbols.impl.FirTypeAliasSymbol
import org.jetbrains.kotlin.fir.types.ConeClassLikeType
import org.jetbrains.kotlin.fir.types.ConeErrorType
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.fir.types.FirResolvedTypeRef
import org.jetbrains.kotlin.fir.types.classId
import org.jetbrains.kotlin.fir.types.coneTypeOrNull
import org.jetbrains.kotlin.fir.unwrapFakeOverrides
import org.jetbrains.kotlin.load.java.sources.JavaSourceElement
import org.jetbrains.kotlin.load.java.structure.impl.VirtualFileBoundJavaClass
import org.jetbrains.kotlin.load.kotlin.KotlinJvmBinarySourceElement
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.kotlin.name.StandardClassIds
import org.jetbrains.kotlin.util.OperatorNameConventions

private const val MUST_USE_RETURN_VALUE_STATUS = "MustUse"

private const val UNSPECIFIED_RETURN_VALUE_STATUS = "Unspecified"

/** Annotations that a module without the return-value checker rejects. */
private val CHECKER_ANNOTATIONS: Set<ClassId> =
    listOf("MustUseReturnValues", "MustUseReturnValue", "IgnorableReturnValue").mapTo(HashSet()) {
      ClassId(FqName("kotlin"), Name.identifier(it))
    }

/** The evidence of `unknownReturnValueStatus=resolved` when the stage could not look for any. */
private const val UNKNOWN_CHECKER_EVIDENCE =
    "the stage could not tell whether the module of that member has the return-value checker"

/** Stands for a supertype that does not resolve at all, which has no class id to name. */
private const val UNRESOLVED_SUPERTYPE = "<unresolved supertype>"

/**
 * Fails the named steps of this stage, separated by commas, so tests can reach the fallbacks for a
 * stage that throws: `decide:<class id>.<member>`, `evidence:<class id>.<member>` and
 * `repair:<class id>.<member>` for an override, `delegate:<class id>` and `delegateCopies:<class
 * id>` for the members a class delegates.
 */
const val RETURN_VALUE_STATUS_INJECTED_FAILURES_PROPERTY =
    "kosabi.abi.returnValueStatus.injectFailure"

/**
 * Return-value status of overrides that may override a member the source-only ABI compile cannot
 * read.
 *
 * The compiler gives an override the return-value status of the first member it overrides. A
 * supertype outside the source-only ABI classpath reaches this compile as a member-less stub or not
 * at all, so an override of one of its members finds nothing to override here, or only other,
 * visible members, while the library inherits the hidden member's status. When the library status
 * is `MustUse` and this compile resolves a weaker one, a consumer compiled with the checker that
 * discards the result compiles against this ABI and fails against the class ABI, which release
 * builds use.
 *
 * This stage writes `MustUse`, the strictest status such an override can have in the library, for
 * every override that may override an unreadable member: an override that overrides nothing here,
 * and an override or data-class `componentN` whose class has a supertype this compile cannot read,
 * directly or through another supertype. Overrides whose own annotations decide their status keep
 * the compiler's status. An override of a repaired override in this module is repaired itself, as
 * its class reaches the same unreadable class. A member a class implements by delegation (`by`)
 * gets the status written for the member it wraps. When the stage cannot decide for an override, it
 * writes `MustUse` too. This ABI is then never laxer than the class ABI; it is stricter where the
 * hidden member is not `MustUse`. With validation on, every changed status is recorded in
 * [AbiGenRepairLog] so [ValidationStage] can name it with the unreadable class; adding the target
 * that provides that class to this target's `source_only_abi_deps` makes the status exact.
 *
 * With `unknownReturnValueStatus=resolved` an override keeps the status the compiler resolved, as
 * if the hidden member had the default status of its module, which it has where that module does
 * not enable the checker. Where this compile sees that it does, the stage writes `MustUse` as above
 * and records the evidence, looked for only on the way from the supertypes the override may inherit
 * its status through to the unreadable classes: a stand-in source of the unreadable class's
 * package, or of the package of a class between, carries an annotation that only a module with the
 * checker accepts, or a readable class between has a member of its own whose status in its metadata
 * is not the default. When the stage cannot look, it writes `MustUse` too. Nothing else in this
 * compile shows the providing module's mode, so `resolved` is laxer than the class ABI where that
 * module enables the checker without such evidence.
 *
 * `resolved` is the default where the checker runs in every module without `-Xreturn-value-checker`
 * (language version 2.5, KT-87312). There every consumer reads these statuses, so `MustUse` over an
 * unannotated member of a module in the default mode would report a discarded result that the class
 * ABI does not, and such a member has the status this compile resolves for an override of nothing.
 * As the default, its fallbacks to `MustUse` are reported only under `abiValidationMode`, as
 * `mustUse`'s changes are.
 */
internal class ReturnValueStatusStage(private val repairLog: AbiGenRepairLog) : AbiGenStage {
  override val name = "ReturnValueStatus"

  /**
   * Must run on the resolved FIR, before any stage edits supertypes. [record] keeps every changed
   * status for [ValidationStage], or with [resolved] every status that fell back to `MustUse` on
   * checker evidence.
   */
  fun repair(
      analysisResults: FrontendOutputCompat,
      record: Boolean,
      resolved: Boolean = false,
      standInPaths: Set<String> = emptySet(),
  ) {
    // The compiler has no return-value statuses before Kotlin 2.3.
    if (RETURN_VALUE_STATUS_NAMES.isEmpty()) return
    val injectedFailures =
        System.getProperty(RETURN_VALUE_STATUS_INJECTED_FAILURES_PROPERTY)
            ?.split(',')
            ?.mapTo(HashSet()) { it.trim() }
            .orEmpty()
    for (output in analysisResults.outputs) {
      val overrides = mutableListOf<Override>()
      val classes = mutableListOf<FirRegularClass>()
      val firSnapshot = output.fir.toList()
      for (file in firSnapshot) {
        for (declaration in file.declarations) {
          if (declaration is FirRegularClass) collect(declaration, overrides, classes)
        }
      }
      val standInEvidence =
          if (resolved) checkerAnnotationsByPackage(firSnapshot, standInPaths) else emptyMap()
      ModuleRepair(
          output.session,
          output.scopeSession,
          record,
          resolved,
          standInEvidence,
          injectedFailures,
      )
          .run(overrides, classes)
    }
  }

  /** [generated] marks a data-class `componentN`, which implements a member without `override`. */
  private class Override(
      val member: FirCallableDeclaration,
      val owner: FirRegularClass,
      val generated: Boolean,
  )

  /**
   * The direct [supertypes] of an override's class that it may inherit its status through, and the
   * unreadable [classes] they are or reach.
   */
  private class Origins(val supertypes: List<ConeKotlinType?>, val classes: List<String>)

  /**
   * A status this stage wrote, over [computed], the status the compiler resolved, with the
   * [evidence] of `unknownReturnValueStatus=resolved`.
   */
  private class Change(
      val owner: FirRegularClass,
      val computed: String,
      val emitted: String,
      val unreadableClasses: List<String>,
      val evidence: String?,
  )

  /**
   * For each package of the stand-in files of [files] ([standInPaths]), the first annotation of
   * [CHECKER_ANNOTATIONS] they carry, as evidence that the module providing the package has the
   * checker.
   */
  private fun checkerAnnotationsByPackage(
      files: List<FirFile>,
      standInPaths: Set<String>,
  ): Map<FqName, String> {
    val found = HashMap<FqName, String>()
    for (file in files) {
      val packageFqName = file.packageDirective.packageFqName
      if (file.sourceFile?.path !in standInPaths || packageFqName in found) continue
      val annotated =
          checkerAnnotation(file)?.let { "file `${file.name}`" to it }
              ?: annotatedIn(file.declarations)
              ?: continue
      found[packageFqName] =
          "the stand-in source `${file.name}` annotates ${annotated.first} with " +
              "`@${annotated.second.shortClassName}`, which only a module with the return-value " +
              "checker accepts"
    }
    return found
  }

  private fun annotatedIn(
      declarations: List<FirDeclaration>,
      owner: String? = null,
  ): Pair<String, ClassId>? {
    for (declaration in declarations) {
      val name =
          when (declaration) {
            is FirRegularClass -> declaration.symbol.classId.asString()
            is FirCallableDeclaration ->
                listOfNotNull(owner, declaration.symbol.name.asString()).joinToString(".")
            else -> continue
          }
      checkerAnnotation(declaration)?.let {
        return "`$name`" to it
      }
      if (declaration is FirRegularClass) {
        annotatedIn(declaration.declarations, name)?.let {
          return it
        }
      }
    }
    return null
  }

  private fun checkerAnnotation(declaration: FirDeclaration): ClassId? =
      declaration.annotations.firstNotNullOfOrNull { annotation ->
        annotation.annotationTypeRef.coneTypeOrNull?.classId?.takeIf { it in CHECKER_ANNOTATIONS }
      }

  private fun collect(
      owner: FirRegularClass,
      overrides: MutableList<Override>,
      classes: MutableList<FirRegularClass>,
  ) {
    classes += owner
    for (declaration in owner.declarations) {
      when (declaration) {
        is FirRegularClass -> collect(declaration, overrides, classes)
        is FirNamedFunctionCompat,
        is FirProperty -> {
          val member = declaration as FirCallableDeclaration
          when {
            member.status.isOverride -> overrides += Override(member, owner, generated = false)
            member.isGeneratedComponent() -> overrides += Override(member, owner, generated = true)
          }
        }
        else -> {}
      }
    }
  }

  private inner class ModuleRepair(
      val session: FirSession,
      val scopeSession: ScopeSession,
      val record: Boolean,
      val resolved: Boolean,
      val standInEvidence: Map<FqName, String>,
      val injectedFailures: Set<String>,
  ) {
    /** Members whose status this stage changed, in the order it changed them. */
    private val changed = LinkedHashMap<FirCallableDeclaration, Change>()

    /** Members whose status depends on an unreadable member, [changed] ones included. */
    private val dependent = LinkedHashMap<FirCallableDeclaration, Change>()

    /** The members this stage reports and gives their delegated copies' status. */
    private val tracked
      get() = if (resolved) dependent else changed

    /** The first unreadable class a class is or reaches, or `null` if it reaches none. */
    private val unreadableClass = HashMap<ClassId, String?>()

    /** [checkerEvidenceIn] for each class it was asked about. */
    private val checkerEvidence = HashMap<ClassId, String?>()

    fun run(overrides: List<Override>, classes: List<FirRegularClass>) {
      for (override in overrides) {
        val (member, owner) = override.member to override.owner
        val decision =
            attempt(owner, member, "decide") {
              val overridden =
                  overriddenMembersCompat(session, scopeSession, member, owner).orEmpty()
              unreadableOrigins(override, overridden)
            }
        // Without a decision the override may inherit from anything: `MustUse` is never laxer.
        val decided = if (decision.isFailure) null else (decision.getOrNull() ?: continue)
        val origins = decided?.classes.orEmpty()
        // `resolved` keeps the compiler's status unless this compile sees the checker behind it,
        // and fails closed when it cannot look.
        val evidence =
            when {
              !resolved -> null
              decided == null -> UNKNOWN_CHECKER_EVIDENCE
              else -> {
                val found =
                    attempt(owner, member, "evidence") { checkerEvidence(decided.supertypes) }
                if (found.isFailure) UNKNOWN_CHECKER_EVIDENCE else found.getOrNull() ?: continue
              }
            }
        if (
            attempt(owner, member, "repair") { repair(member, owner, origins, evidence) }.isFailure
        ) {
          attempt(owner, member, "force") {
            // An own ignorable-like annotation decides the status in both compiles.
            if (!isIgnorableByOwnAnnotationCompat(session, member)) {
              write(member, owner, MUST_USE_RETURN_VALUE_STATUS, origins, evidence)
            }
          }
        }
      }
      if (tracked.isNotEmpty()) repairDelegated(classes)
      if (record) {
        for ((member, change) in tracked) {
          if (change.owner.isNonApi() || member.isNonApi()) continue
          repairLog.recordUnknownReturnValueStatus(
              UnknownReturnValueStatus(
                  owner = change.owner.symbol.classId.asString(),
                  member = member.symbol.name.asString(),
                  computed = change.computed,
                  emitted = change.emitted,
                  unreadableClasses = change.unreadableClasses,
                  evidence = change.evidence,
              ),
          )
        }
      }
    }

    /**
     * The unreadable classes [override] may inherit its status through, or `null` when it cannot
     * inherit from an unreadable member. It may when it overrides nothing here, or when a direct
     * supertype of its class is or reaches an unreadable type, whose members the library may find
     * first, and does not declare a member [override] overrides as a Kotlin declaration that is not
     * an override. Only such a declaration gets the same status in both compiles whatever is behind
     * it; a Java method can override a hidden member without `override`. A generated `componentN`
     * overrides nothing unless its class extends a supertype declaring it.
     */
    private fun unreadableOrigins(
        override: Override,
        overridden: List<FirCallableDeclaration>,
    ): Origins? {
      val supertypes = override.owner.superTypeRefs.map { (it as? FirResolvedTypeRef)?.coneType }
      if (overridden.isEmpty() && !override.generated) return origins(supertypes)
      val barriers =
          overridden.mapNotNullTo(HashSet()) { member ->
            val declaration = member.unwrapFakeOverrides()
            val classId = declaration.symbol.containingClassLookupTag()?.classId
            classId?.takeUnless { declaration.status.isOverride || isJavaClass(it) }
          }
      return origins(
          supertypes.filter { (it as? ConeClassLikeType)?.lookupTag?.classId !in barriers },
      )
          .takeUnless { it.classes.isEmpty() }
    }

    private fun origins(supertypes: List<ConeKotlinType?>): Origins {
      val reaching = supertypes.filter { unreadableIn(it, HashSet()) != null }
      return Origins(reaching, reaching.mapNotNull { unreadableIn(it, HashSet()) }.distinct())
    }

    /**
     * What shows that a module on the way from [supertypes] to an unreadable class has the
     * return-value checker, or `null` when nothing does.
     */
    private fun checkerEvidence(supertypes: List<ConeKotlinType?>): String? =
        supertypes.firstNotNullOfOrNull {
          checkerEvidenceIn(it, HashSet())
        }

    /**
     * The evidence of [checkerEvidence] in [type]'s class or a supertype on its way to an
     * unreadable class: an annotated stand-in source of the class's package, or, for a readable
     * dependency class, a member of its own whose status in its metadata is not the default.
     */
    @OptIn(SymbolInternals::class)
    private fun checkerEvidenceIn(type: ConeKotlinType?, visiting: MutableSet<ClassId>): String? {
      val classId = (type as? ConeClassLikeType)?.lookupTag?.classId ?: return null
      if (checkerEvidence.containsKey(classId)) return checkerEvidence[classId]
      if (!visiting.add(classId)) return null
      val found =
          when (val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId)) {
            null -> standInEvidence[classId.packageFqName]
            is FirTypeAliasSymbol ->
                checkerEvidenceIn(symbol.resolvedExpandedTypeRef.coneType, visiting)
            is FirClassSymbol<*> ->
                when {
                  symbol.isFabricatedStub() -> standInEvidence[classId.packageFqName]
                  unreadableIn(type, HashSet()) == null -> null
                  else ->
                      standInEvidence[classId.packageFqName]
                          ?: metadataEvidence(symbol)
                          ?: symbol.resolvedSuperTypes.firstNotNullOfOrNull {
                            checkerEvidenceIn(it, visiting)
                          }
                }
            else -> null
          }
      checkerEvidence[classId] = found
      return found
    }

    /**
     * A member of [symbol]'s own, not an override, whose status in its metadata is not the default,
     * which only a module with the checker writes.
     */
    @OptIn(SymbolInternals::class)
    private fun metadataEvidence(symbol: FirClassSymbol<*>): String? {
      if (symbol.origin != FirDeclarationOrigin.Library) return null
      for (declaration in symbol.fir.declarations) {
        val member = declaration as? FirCallableDeclaration ?: continue
        // Metadata has no `override` flag, and an override may inherit its status whatever the
        // module's mode, as every `hashCode` takes `Any.hashCode`'s. A member read from it is an
        // override when it has an `Any` member's signature, which a broken supertype chain hides
        // from the scope, or when it overrides something visible here.
        if (
            member.status.isOverride ||
                member.hasAnyMemberSignature() ||
                !overriddenMembersCompat(session, scopeSession, member, symbol.fir).isNullOrEmpty()
        ) {
          continue
        }
        val status = returnValueStatusCompat(member) ?: continue
        if (status == UNSPECIFIED_RETURN_VALUE_STATUS) continue
        return "`${symbol.classId.asString()}.${member.symbol.name.asString()}` is `$status` in " +
            "its metadata, which only a module with the return-value checker writes"
      }
      return null
    }

    private fun isJavaClass(classId: ClassId): Boolean {
      val origin = session.symbolProvider.getClassLikeSymbolByClassId(classId)?.origin
      return origin is FirDeclarationOrigin.Java
    }

    /**
     * The first class [type]'s class is or reaches that is unreadable here: missing from this
     * compile, or a member-less stand-in that stubgen fabricated for a class off the classpath.
     */
    private fun unreadableIn(type: ConeKotlinType?, visiting: MutableSet<ClassId>): String? {
      if (type == null || type is ConeErrorType) return UNRESOLVED_SUPERTYPE
      val classId = (type as? ConeClassLikeType)?.lookupTag?.classId ?: return null
      if (unreadableClass.containsKey(classId)) return unreadableClass[classId]
      if (!visiting.add(classId)) return null
      val found =
          when (val symbol = session.symbolProvider.getClassLikeSymbolByClassId(classId)) {
            null -> classId.asString()
            is FirTypeAliasSymbol -> unreadableIn(symbol.resolvedExpandedTypeRef.coneType, visiting)
            is FirClassSymbol<*> ->
                if (symbol.isFabricatedStub()) {
                  classId.asString()
                } else {
                  symbol.resolvedSuperTypes.firstNotNullOfOrNull { unreadableIn(it, visiting) }
                }
            else -> null
          }
      unreadableClass[classId] = found
      return found
    }

    /**
     * Writes the status [member] gets when the member it overrides is `MustUse`, unless its own
     * annotations decide its status whatever it overrides: then the compiler's status is exact.
     */
    private fun repair(
        member: FirCallableDeclaration,
        owner: FirRegularClass,
        origins: List<String>,
        evidence: String?,
    ) {
      val possible = RETURN_VALUE_STATUS_NAMES.associateWith { overriddenStatus ->
        returnValueStatusOverridingCompat(session, member, owner, overriddenStatus)
      }
      if (possible.values.toSet().size == 1) return
      write(member, owner, possible.getValue(MUST_USE_RETURN_VALUE_STATUS), origins, evidence)
    }

    private fun write(
        member: FirCallableDeclaration,
        owner: FirRegularClass,
        status: String,
        origins: List<String>,
        evidence: String? = null,
    ) {
      val current = returnValueStatusCompat(member) ?: return
      if (current == status) {
        dependent[member] = Change(owner, current, status, origins, evidence)
        return
      }
      val key = key(owner, member)
      if ("replace:$key" in injectedFailures || !replaceReturnValueStatusCompat(member, status)) {
        repairLog.recordFailedRepair(
            key,
            "could not replace the return-value status $current with $status",
        )
        // The member keeps `current`: record what the ABI emits, so reports and delegated copies
        // match it under `resolved`.
        dependent[member] = Change(owner, current, current, origins, evidence)
        return
      }
      dependent[member] = Change(owner, current, status, origins, evidence)
      changed[member] = Change(owner, current, status, origins, evidence)
    }

    /**
     * A member a class implements by delegation copies the status of the member it wraps when the
     * compiler first looks its name up in the class, which happens before this stage whenever the
     * class or a subclass declares a member of that name. Gives each copy of a member this stage
     * changed the status written for that member; copies made from now on read it themselves. When
     * the wrapped members cannot be read, every copy under a changed name gets `MustUse` unless the
     * member it wraps is ignorable by its own annotation, which makes the copy ignorable in both
     * compiles.
     */
    private fun repairDelegated(classes: List<FirRegularClass>) {
      val names = tracked.keys.mapTo(HashSet()) { it.symbol.name }
      for (klass in classes) {
        val delegated =
            attempt(klass, "delegate", "read the members it delegates and the members they wrap") {
              delegatedMembersCompat(session, scopeSession, klass, names)
            }
        if (delegated.isSuccess) {
          for ((copy, wrapped) in delegated.getOrThrow()) {
            val change = wrapped.firstNotNullOfOrNull { tracked[it] } ?: continue
            write(copy, klass, change.emitted, change.unreadableClasses, change.evidence)
          }
          continue
        }
        val copies =
            attempt(klass, "delegateCopies", "read the members it delegates") {
              delegatedCopiesCompat(session, scopeSession, klass, names)
            }
        for (copy in copies.getOrNull().orEmpty()) {
          val ignorable = runCatching {
            delegatedWrappedMemberCompat(copy)?.let {
              isIgnorableByOwnAnnotationCompat(session, it)
            }
          }
          if (ignorable.getOrNull() == true) continue
          write(copy, klass, MUST_USE_RETURN_VALUE_STATUS, emptyList())
        }
      }
    }

    private fun <T> attempt(
        owner: FirRegularClass,
        member: FirCallableDeclaration,
        step: String,
        block: () -> T,
    ): Result<T> = attempt(key(owner, member), step, "$step its return-value status", block)

    private fun <T> attempt(
        klass: FirRegularClass,
        step: String,
        action: String,
        block: () -> T,
    ): Result<T> = attempt(klass.symbol.classId.asString(), step, action, block)

    private fun <T> attempt(key: String, step: String, action: String, block: () -> T): Result<T> =
        try {
          check("$step:$key" !in injectedFailures) { "injected failure" }
          Result.success(block())
        } catch (failure: RuntimeException) {
          repairLog.recordFailedRepair(
              key,
              "could not $action: ${failure.javaClass.simpleName}: ${failure.message}",
          )
          Result.failure(failure)
        }
  }

  private fun key(owner: FirRegularClass, member: FirCallableDeclaration): String =
      "${owner.symbol.classId.asString()}.${member.symbol.name.asString()}"

  // No consumer sees a member of a private or local class, so its status is not ABI.
  private fun FirMemberDeclaration.isNonApi(): Boolean =
      (status as? FirResolvedDeclarationStatus)?.effectiveVisibility?.privateApi ?: false
}

/** Whether this is `equals(Any?)`, `hashCode()` or `toString()`, which override `Any`'s. */
private fun FirCallableDeclaration.hasAnyMemberSignature(): Boolean {
  val function = this as? FirNamedFunctionCompat ?: return false
  if (function.receiverParameter != null) return false
  val parameters = function.valueParameters
  return when (function.name) {
    OperatorNameConventions.EQUALS ->
        parameters.singleOrNull()?.returnTypeRef?.coneTypeOrNull?.classId == StandardClassIds.Any
    OperatorNameConventions.HASH_CODE,
    OperatorNameConventions.TO_STRING -> parameters.isEmpty()
    else -> false
  }
}

/** A data class's generated `componentN`. */
private fun FirCallableDeclaration.isGeneratedComponent(): Boolean =
    origin == FirDeclarationOrigin.Synthetic.DataClassMember &&
        symbol.name.asString().startsWith("component")

/** Whether stubgen fabricated this class: its class file comes from the stub classpath. */
@OptIn(SymbolInternals::class)
internal fun FirClassSymbol<*>.isFabricatedStub(): Boolean {
  val location =
      when (val fir = fir) {
        is FirJavaClass ->
            if (fir.origin is FirDeclarationOrigin.Java.Library) {
              runCatching { fir.toBinaryJavaClassCompat().virtualFile?.path }.getOrNull()
            } else {
              null
            }
        is FirRegularClass ->
            when (val source = fir.sourceElement) {
              is KotlinJvmBinarySourceElement -> source.binaryClass.location
              is JavaSourceElement ->
                  (source.javaElement as? VirtualFileBoundJavaClass)?.virtualFile?.path
              else -> null
            }
        else -> null
      } ?: return false
  return isStubClassFileLocation(location)
}

/** Whether a class file at [location] (`/a.jar!/p/C.class` or a path) is on the stub classpath. */
internal fun isStubClassFileLocation(location: String): Boolean {
  val path = location.replace('\\', '/')
  val jar = path.substringBefore("!/", missingDelimiterValue = "")
  if (jar.isNotEmpty()) return File(jar).isStubClasspathRoot()
  return generateSequence(File(path).parentFile) { it.parentFile }.any { it.isStubClasspathRoot() }
}
