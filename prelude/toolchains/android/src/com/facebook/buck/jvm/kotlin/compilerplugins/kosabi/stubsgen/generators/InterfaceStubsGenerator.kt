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
import org.jetbrains.kotlin.psi.KtClassOrObject
import org.jetbrains.kotlin.psi.KtUserType
import org.jetbrains.kotlin.psi.psiUtil.collectDescendantsOfType
import org.jetbrains.kotlin.psi.psiUtil.parents

/** [InnerClassStubsGenerator] should be after [CtorStubsGenerator] in the generation pipeline. */
class InterfaceStubsGenerator : StubsGenerator {
  override fun generateStubs(context: GenerationContext) {
    // A usage resolves against the imports of ITS OWN file. Pooling every file's imports attributes
    // a simple name to whichever file imported it first, so when two files import different types
    // of the same name the wrong stub is retyped and the real supertype is left a class.
    val candidatesByFile =
        context.importedTypesByFile.mapValues { (_, imports) ->
          imports.filterDifferentOuterClassIn(context.declaredTypes)
        }
    val pooledCandidates = context.importedTypes.filterDifferentOuterClassIn(context.declaredTypes)
    fun candidatesFor(type: KtUserType): List<FullTypeQualifier> =
        candidatesByFile[type.containingKtFile] ?: pooledCandidates

    // Every stubbed bound of a multi-bound type parameter is emitted as an interface. Kotlin
    // permits at most one non-interface bound, so at most one bound of a group can be a class, and
    // the rules stacked with this one require that bound to be written first and to be on the
    // reduced classpath -- where it is the real type, is never stubbed, and holds the class slot on
    // its own. Interface is therefore the sound kind for every bound this pass can reach.
    //
    // A stub is born a class and carries no ClassKind, so leaving stubbed bounds alone corrupts a
    // group whose bounds are all off the classpath: kotlinc hands the single class slot to
    // whichever stub comes first and discards the other class-kinded bounds, which moves the
    // erasure of the parameter.
    //
    // A group that holds a nested bound is left alone as a whole: on facecast's 36-bound clause,
    // retyping the group's OTHER tails broke resolution of the nested bound at position 13, and
    // dropping any one earlier retype cleared it. A nested interface stub in a class outer stub is
    // itself sound: kotlinc and javac accept a class whose InnerClasses entry describes an
    // interface member, and the classpath pass below makes that pair.
    val multiBoundStubs =
        context.multiBoundGroups
            .filterNot { group -> group.any { nested(context, candidatesFor(it), it) } }
            .flatMap { group -> group.filter { isStubbed(context, candidatesFor(it), it) } }

    // An ambiguous entry is a guess, and the module can settle it: a supertype it writes as a
    // constructor call anywhere is a class, so the guess must not turn that stub into an interface.
    val calledStubs =
        context.superclassCallTypes.mapNotNull {
          stubOf(context, candidatesFor(it), it, log = false)
        }

    for (iType in context.interfaceTypes + multiBoundStubs) {
      val stub = stubOf(context, candidatesFor(iType), iType, log = true) ?: continue
      if (iType in context.ambiguousInterfaceTypes && calledStubs.any { it === stub }) continue
      stub.type = KStub.Type.INTERFACE
    }

    // A type parameter erases to its first bound unless a bound is a class, which JVMS 4.7.9.1
    // writes first. A bound of a classpath supertype's type parameter that is off the reduced
    // classpath is a stub, born a class, or no class at all, which kotlinc takes for a class too:
    // the parameter then erases to it, and the module's bridges and overrides get descriptors the
    // class compiled against the real bound does not have. The supertype's `Signature` attribute
    // names each such bound as an interface bound, so its stub is made an interface, and created
    // when nothing created it. A nested bound's outer stub stays a class. A stub the module
    // constructs keeps its class shape.
    //
    // The pass trusts the attribute. A dependency's source-only ABI lists a class bound in an
    // interface slot only when that dependency fails its own build under the
    // `KOSABI/class-bound-not-first` rule, so no dependency that builds carries one.
    val declared = context.declaredTypes.mapTo(hashSetOf()) { it.segments }
    for ((binaryName, typeArguments) in
        classpathMultiBoundInterfaceBounds(context, ::candidatesFor)) {
      val stub = interfaceBoundStub(context, declared, binaryName, typeArguments) ?: continue
      if (stub.type == KStub.Type.INTERFACE || stub.ctor != null) continue
      // Redundant with the `ctor` check, which `CtorStubsGenerator` sets for every supertype
      // call.
      if (calledStubs.any { it === stub }) continue
      stub.type = KStub.Type.INTERFACE
    }
  }

  /**
   * The interface bounds of the type parameters with two or more bounds that the classpath
   * supertypes of the module's classes and objects declare or inherit from their classpath
   * supertypes, as binary names mapped to their type argument counts (the largest one when the
   * attributes disagree), for the bounds whose class is off the reduced classpath.
   */
  private fun classpathMultiBoundInterfaceBounds(
      context: GenerationContext,
      candidatesFor: (KtUserType) -> List<FullTypeQualifier>,
  ): Map<String, Int> {
    val declarations = context.kotlinClasspathDeclarations
    val bounds = linkedMapOf<String, Int>()
    val supertypes =
        context.projectFiles
            .flatMap { it.collectDescendantsOfType<KtClassOrObject>() }
            .flatMap { it.superTypeListEntries }
            .mapNotNull { it.typeAsUserType }
    for (supertype in supertypes) {
      for (binaryName in classpathBinaryNames(context, candidatesFor(supertype), supertype)) {
        for ((bound, typeArguments) in declarations.multiBoundInterfaceBoundsOf(binaryName)) {
          if (!declarations.hasClass(bound)) bounds.merge(bound, typeArguments, ::maxOf)
        }
      }
    }
    return bounds
  }

  /** The binary names of the classpath classes that the supertype entry [type] can name. */
  private fun classpathBinaryNames(
      context: GenerationContext,
      candidates: Collection<FullTypeQualifier>,
      type: KtUserType,
  ): Set<String> {
    val qualifierList = type.calculateQualifierList()
    val imp = context.resolveImportedType(candidates, qualifierList.first(), type.containingKtFile)
    val qualifiedNames =
        if (imp != null) {
          listOf(imp.segments + qualifierList.drop(1))
        } else {
          listOf(qualifierList, context.packageSegmentsOf(type.containingKtFile) + qualifierList)
        }
    return qualifiedNames.flatMapTo(linkedSetOf()) {
      context.kotlinClasspathDeclarations.binaryNamesOfOneName(it.joinToString("."))
    }
  }

  /**
   * The stub of the class [binaryName] (`a/b/Outer$Inner`), which is off the reduced classpath:
   * created with [typeArguments] type parameters when nothing created it, together with the outer
   * stubs it lacks, as classes. Null for a class of the default package, for one that the module
   * declares or whose outer class it declares (segments in [declared]), for a class nested in a
   * lower-case outer or in a package whose last segment is capitalised, and when an outer class is
   * on the classpath, which a stub would shadow.
   */
  private fun interfaceBoundStub(
      context: GenerationContext,
      declared: Set<List<String>>,
      binaryName: String,
      typeArguments: Int,
  ): KStub? {
    val pkgSegments = binaryName.substringBeforeLast('/', "").split('/')
    val names = binaryName.substringAfterLast('/').split('$')
    if ((pkgSegments + names).any { it.isEmpty() }) return null
    val pkg = pkgSegments.joinToString(".")
    // Like the other generators, write no stubs for the Kotlin and Java SDKs.
    if (pkg.isSdkImport()) return null
    // The renderer nests a stub in its outer only when the outer starts with an upper-case
    // letter or is a proven nested class, which this pass does not mark: it would write a bound
    // nested in a lower-case outer under another name. A bound in a package whose last segment
    // is capitalised is skipped as well, although the renderer names it right: that skip only
    // misses a stub.
    if (
        names.dropLast(1).any { !it.first().isUpperCase() } ||
            pkgSegments.last().first().isUpperCase()
    ) {
      return null
    }
    if ((1..names.size).any { depth -> pkgSegments + names.take(depth) in declared }) return null
    val pkgPath = pkgSegments.joinToString("/")
    val outerOnClasspath =
        (1 until names.size).any { depth ->
          context.kotlinClasspathDeclarations.hasClass(
              "$pkgPath/" + names.take(depth).joinToString("$"),
          )
        }
    if (outerOnClasspath) return null
    var stub =
        context.stubsContainer.find(pkg, names.first())
            ?: KStub(pkg, names.first()).also { context.stubsContainer.add(it) }
    var owner = names.first()
    for (inner in names.drop(1)) {
      val outer = stub
      stub =
          outer.innerStubs.find { it.name == inner }
              ?: KStub("$pkg.$owner", inner).also { outer.innerStubs += it }
      owner = "$owner.$inner"
    }
    if (stub.genericTypes == 0) stub.genericTypes = typeArguments
    Logger.log(
        """
        |  [Classpath interface bound]
        |    - name: $pkg:${names.joinToString(".")}
        |    - typeArguments: $typeArguments
      """
            .trimMargin(),
    )
    return stub
  }

  private fun stubOf(
      context: GenerationContext,
      candidates: Collection<FullTypeQualifier>,
      iType: KtUserType,
      log: Boolean,
  ): KStub? {
    val qualifierList = iType.calculateQualifierList()
    val imp = context.resolveImportedType(candidates, qualifierList.first(), iType.containingKtFile)
    val pkg: String
    val name: String
    val inners: List<String>

    if (imp == null) {
      // No import matches. A qualifier carrying its own package is written out in full; one
      // carrying none names a type of the using file's own package, and a trailing segment
      // here names a nested type whatever its case.
      val written = FullTypeQualifier(qualifierList).withMemberAsNestedName()
      if (written.pkg.isEmpty()) {
        starImportedStub(context, iType, qualifierList)?.let {
          return it
        }
        val filePkg = context.packageSegmentsOf(iType.containingKtFile)
        if (filePkg.isEmpty()) {
          if (log) {
            Logger.log(
                """
        |  [Warning] ImportTypes not found
        |    - name: $qualifierList
      """
                    .trimMargin(),
            )
          }
          return null
        }
        pkg = filePkg.joinToString(".")
        name = qualifierList.first()
        inners = qualifierList.drop(1)
      } else {
        if (written.names.isEmpty()) return null
        pkg = written.pkgAsString()
        name = written.names.first()
        inners = written.names.drop(1)
      }
    } else {
      pkg = imp.pkgAsString()
      name = imp.names.first()
      inners = imp.names.drop(1) + qualifierList.drop(1)
    }

    val stub = context.stubsContainer.find(pkg, name, inners)
    if (stub == null && log) {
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

  /**
   * The stub that a name with no import and no package resolves to through a star import of the
   * using file, when nothing binds the name first ([boundBeforeStarImports]) and no stub of the
   * file's own package has it: Kotlin resolves explicit imports, then the file's package, then star
   * imports. Another file's import of the type creates the stub; null when no star-imported package
   * has one or more than one does.
   */
  private fun starImportedStub(
      context: GenerationContext,
      iType: KtUserType,
      qualifierList: List<String>,
  ): KStub? {
    if (boundBeforeStarImports(context, iType, qualifierList.first())) return null
    val file = iType.containingKtFile
    val filePkg = context.packageSegmentsOf(file)
    if (
        filePkg.isNotEmpty() &&
            context.stubsContainer.find(
                filePkg.joinToString("."),
                qualifierList.first(),
                qualifierList.drop(1),
            ) != null
    ) {
      return null
    }
    val stubs =
        file.importDirectives
            .filter { it.isAllUnder && it.aliasName == null }
            .mapNotNull { it.importedFqName?.asString() }
            .filter { it != filePkg.joinToString(".") }
            .mapNotNull { pkg ->
              context.stubsContainer.find(pkg, qualifierList.first(), qualifierList.drop(1))
            }
            .distinct()
    return stubs.singleOrNull()
  }

  /**
   * Whether something other than a star import binds [name] at [iType]: an explicit import of the
   * using file, or a type that the module declares, or the classpath holds, in the file's package
   * or nested in a class enclosing [iType]. Kotlin resolves those before star imports, and the
   * module's own declarations are never stubbed, so no stub stands for them.
   */
  private fun boundBeforeStarImports(
      context: GenerationContext,
      iType: KtUserType,
      name: String,
  ): Boolean {
    val file = iType.containingKtFile
    val imported =
        file.importDirectives.any {
          !it.isAllUnder && (it.aliasName ?: it.importedFqName?.shortName()?.asString()) == name
        }
    if (imported) return true
    val scopes = buildList {
      add(file.packageFqName.pathSegments().map { it.asString() })
      add(context.packageSegmentsOf(file))
      iType.parents.filterIsInstance<KtClassOrObject>().forEach { klass ->
        klass.fqName?.let { fq -> add(fq.pathSegments().map { it.asString() }) }
      }
    }
    return scopes.any { scope ->
      val qualifier = FullTypeQualifier.unsafeBuildQualifier(scope + name)
      qualifier in context.declaredTypes ||
          qualifier in context.externalTypeReferences ||
          qualifier.outerClassOnlyQualifier()?.let { it in context.externalTypeReferences } == true
    }
  }

  // Whether [type] names a nested type: the multi-bound pass leaves a group that holds one alone.
  private fun nested(
      context: GenerationContext,
      candidates: Collection<FullTypeQualifier>,
      type: KtUserType,
  ): Boolean {
    val qualifierList = type.calculateQualifierList()
    val imp = context.resolveImportedType(candidates, qualifierList.first(), type.containingKtFile)
    return when {
      imp != null -> (imp.names.drop(1) + qualifierList.drop(1)).isNotEmpty()
      qualifierList.size > 1 ->
          FullTypeQualifier(qualifierList).withMemberAsNestedName().names.drop(1).isNotEmpty()
      else -> false
    }
  }

  // A stub exists exactly when the type is off the reduced classpath. A bound that is not stubbed
  // is the real type and already carries its own kind, so retyping it is neither needed nor safe.
  private fun isStubbed(
      context: GenerationContext,
      candidates: Collection<FullTypeQualifier>,
      first: KtUserType,
  ): Boolean {
    val qualifierList = first.calculateQualifierList()
    val imp = context.resolveImportedType(candidates, qualifierList.first(), first.containingKtFile)
    val pkg: String
    val name: String
    val inners: List<String>
    if (imp != null) {
      pkg = imp.pkgAsString()
      name = imp.names.first()
      inners = imp.names.drop(1) + qualifierList.drop(1)
    } else if (qualifierList.size > 1) {
      val full = FullTypeQualifier(qualifierList).withMemberAsNestedName()
      if (full.names.isEmpty()) return false
      pkg = full.pkgAsString()
      name = full.names.first()
      inners = full.names.drop(1)
    } else {
      // A single segment with no import is either declared in this module -- never stubbed -- or
      // a builtin, which is treated as stubbed because that only costs the retyping. The last
      // segment is the declared name: an all-caps Java class (`DFS`) parses as a member, with no
      // names.
      return context.declaredTypes.none { it.segments.last() == qualifierList.first() }
    }
    return context.stubsContainer.find(pkg, name, inners) != null
  }
}
