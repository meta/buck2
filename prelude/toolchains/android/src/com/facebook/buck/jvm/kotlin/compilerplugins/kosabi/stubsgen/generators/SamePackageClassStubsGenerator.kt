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
import com.facebook.kotlin.compilerplugins.kosabi.common.outerClassOnlyQualifier
import com.facebook.kotlin.compilerplugins.kosabi.common.stub.model.KStub
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.PlainKTBuiltInTypes
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.PlainKTJavaTypeAlias
import com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util.PlainKTStdlibTypes
import org.jetbrains.kotlin.psi.KtClassOrObject
import org.jetbrains.kotlin.psi.KtFile
import org.jetbrains.kotlin.psi.KtSuperTypeList
import org.jetbrains.kotlin.psi.KtUserType
import org.jetbrains.kotlin.psi.psiUtil.collectDescendantsOfType
import org.jetbrains.kotlin.psi.psiUtil.containingClassOrObject
import org.jetbrains.kotlin.psi.psiUtil.getChildOfType
import org.jetbrains.kotlin.psi.psiUtil.getStrictParentOfType
import org.jetbrains.kotlin.psi.psiUtil.parents

// Generate stubs for all unknown classes that are not declared from the module, nor from imported
// or class paths
// This is to handle cases like we have dependent module that use same package name as the current
// module. (Like a GraphQL model
// In this case explicit import for usage of those classes are not needed)
class SamePackageClassStubsGenerator : StubsGenerator {

  override fun generateStubs(context: GenerationContext) {

    val modulePkgName = context.packageName()
    val allKnownSymbols = mutableSetOf<String>()

    // Kotlin/Java built-in, stdlib types
    val sdkInternalTypes = setOf(
        PlainKTStdlibTypes,
        PlainKTBuiltInTypes,
        PlainKTJavaTypeAlias,
    )
        .flatMap { it.all() }

    allKnownSymbols.addAll(sdkInternalTypes)
    // `java.lang` default imports: the static list and the classpath's `java.lang` types. The
    // applicability checks read the same set (JavaLangDefaultImports).
    allKnownSymbols.addAll(
        JavaLangDefaultImports.knownNames(context.classpathExternalTypeReferences),
    )

    // Imported types and declared types. Other classpath types (android.*, javax.*, ...) need
    // explicit imports and are not included here, so their simple names do not hide same-package
    // types.
    val generatedTypesInModulePackage =
        context.knownGeneratedTypes.filter { it.pkgAsString() == modulePkgName }
    // A qualifier that carries no package (`Outer.Inner`) and whose outer no import,
    // declaration, or classpath entry owns names a nested type of the module's own
    // package. FullQualifiedClassStubsGenerator drops it for having no package and
    // InnerClassStubsGenerator can only reach it through an import, so nothing creates its outer:
    // counting that outer as known here is what leaves the usage with no stub at all.
    val nestedSamePackageQualifiers =
        context.fullQualifierTypes.filter {
          it.pkg.isEmpty() && it.member == null && it.names.size > 1
        }
    // A nested name (`Event` of `Message.Event`) resolves by its simple name only inside its outer,
    // inside subclasses of its outer, and through an import of the name or of its outer's members
    // (`import sse.Message.*`); spelling `Message.Event` does not make a plain `Event` resolve.
    // Known in every file, the name would hide a same-named type of another package, which then
    // gets no stub. So a nested name counts only in the file that declares it, in files that
    // star-import its outer's members, and in the files that spell its qualifier; a use in a
    // subclass of its outer is judged by [InheritedNestedClassifiers].
    val outersByNestedName: Map<String, Set<String>> =
        buildMap<String, MutableSet<String>> {
          for (type in context.declaredTypes + context.fullQualifierTypes) {
            type.names.zipWithNext { outer, nested -> getOrPut(nested) { mutableSetOf() } += outer }
          }
        }
    val qualifiedNestedNamesByFile: Map<KtFile, Set<String>> =
        context.fullQualifierTypesByFile.mapValues { (_, qualifiers) ->
          qualifiers.flatMapTo(mutableSetOf()) { it.names.drop(1) }
        }
    val nestedNamesDeclaredIn = mutableMapOf<KtFile, Set<String>>()
    fun nestedNameResolvesIn(file: KtFile, name: String): Boolean {
      val outers = outersByNestedName[name] ?: return false
      val declared =
          nestedNamesDeclaredIn.getOrPut(file) {
            file
                .collectDescendantsOfType<KtClassOrObject>()
                .filter { it.containingClassOrObject != null }
                .mapNotNullTo(mutableSetOf()) { it.name }
          }
      if (name in declared) return true
      // A use inside a subclass of the outer is [InheritedNestedClassifiers]' to judge: it resolves
      // the supertype as kotlinc does.
      return file.importDirectives.any { directive ->
        directive.isAllUnder && directive.importedFqName?.shortName()?.asString() in outers
      }
    }
    allKnownSymbols.addAll(
        (context.declaredTypes + (context.fullQualifierTypes - nestedSamePackageQualifiers.toSet()))
            .flatMap { it.pkg + it.names.take(1) + listOfNotNull(it.member) },
    )
    allKnownSymbols.addAll(generatedTypesInModulePackage.flatMap { it.segments + it.names })

    // Alias & type parameter names
    allKnownSymbols.addAll(context.typeAliasSymbol + context.importAlias + context.parameterNames)

    // Annotations
    allKnownSymbols.addAll(
        context.annotationEntries
            .mapNotNull { it.typeReference?.getChildOfType<KtUserType>() }
            .mapNotNull { it.referencedName },
    )

    // Imported types. A name that a file's import gives up for its alias (`import a.B as Alias`)
    // is not known in that file through the import: there the plain `B` names a type of the file's
    // own package, which needs the stub below.
    val importedSymbols = context.importedTypes.flatMapTo(mutableSetOf()) { it.segments + it.names }
    fun isKnownIn(file: KtFile, name: String): Boolean =
        name in allKnownSymbols ||
            name in qualifiedNestedNamesByFile[file].orEmpty() ||
            nestedNameResolvesIn(file, name) ||
            (name in importedSymbols && name !in context.aliasHiddenNamesByFile[file].orEmpty())

    // A classpath that carries the platform's own classes (android.jar) answers for its JDK
    // packages; the compiler's JDK can have classes that the target platform lacks.
    val classpathHasPlatform by lazy {
      context.kotlinClasspathDeclarations.isProvided(listOf("java", "lang"), "Object")
    }

    // A stub belongs to the package of the file that uses the type: the module's files can span
    // packages (examples, generated sources), and the first file's package is the wrong owner for
    // any other file's same-package usages.
    val inheritedNested = InheritedNestedClassifiers(context)
    val maybeUnknownByPkg: Map<String, Set<String>> =
        context.usedUserTypes
            .groupBy { it.containingKtFile }
            .map { (file, usages) ->
              val pkgSegments = context.packageSegmentsOf(file)
              val pkg = pkgSegments.joinToString(".")
              pkg to
                  usages
                      .filter { userType ->
                        val name = userType.referencedName
                        name != null && name.first().isUpperCase() && !isKnownIn(file, name)
                      }
                      // Inside a class whose supertype declares a nested classifier of that name,
                      // the simple name resolves to it before any same-package class. Checked
                      // last: it reads classpath supertypes, and most usages are known names.
                      .filterNot { userType -> inheritedNested.provides(userType) }
                      .mapNotNull { userType -> userType.referencedName }
                      .toSet()
                      .filterNot { name ->
                        // A stub shadows the real type (same FQN, sources win), so the ABI
                        // compiles against the stub: an open stub where the real type is final
                        // flips generic wildcard elision and corrupts signatures. The match is
                        // by exact FQN, so same-name types in other packages still stub.
                        val candidate =
                            FullTypeQualifier(pkgSegments + name).outerClassOnlyQualifier()
                        candidate != null && context.externalTypeReferences.contains(candidate)
                      }
                      .filterNot { name ->
                        // A same-package typealias of a dependency has no class file, so the
                        // check above misses it, and a class stub with its FQN wins over the
                        // typealias: the ABI then names the stub where kotlinc writes the
                        // expanded type.
                        context.kotlinClasspathDeclarations.isProvided(pkgSegments, name)
                      }
                      .filterNot { name ->
                        // A star import of a classpath or JDK package (`import java.util.*`)
                        // provides the name. A same-package stub would win over the star import,
                        // so the ABI would name the stub where kotlinc writes the imported type.
                        file.importDirectives.any { directive ->
                          directive.isAllUnder &&
                              directive.importedFqName?.let { fqName ->
                                val starPkg = fqName.pathSegments().map { it.asString() }
                                val starCandidate =
                                    FullTypeQualifier(starPkg + name).outerClassOnlyQualifier()
                                context.kotlinClasspathDeclarations.isProvided(starPkg, name) ||
                                    (starCandidate != null &&
                                        context.externalTypeReferences.contains(starCandidate)) ||
                                    (!classpathHasPlatform && isJdkClass(starPkg, name))
                              } == true
                        }
                      }
                      .toSet()
            }
            .groupBy({ (pkg, _) -> pkg }, { (_, names) -> names })
            .mapValues { (_, names) -> names.flatten().toSet() }
            .filter { (pkg, names) -> pkg.isNotEmpty() && names.isNotEmpty() }

    maybeUnknownByPkg.forEach { (pkg, typeNames) ->
      typeNames.forEach { typeName ->
        if (context.stubsContainer.find(pkg, typeName) == null) {
          context.stubsContainer.add(KStub(pkg, typeName))
        }
      }
    }

    // The usage is `Outer.Inner`, so the outer stub fabricated above still has to own an Inner for
    // the reference to resolve. Only outers fabricated here are nested into: an outer resolved any
    // other way already has its own owner, and its nesting belongs to that owner's generator.
    context.fullQualifierTypesByFile.forEach { (file, qualifiers) ->
      val pkg = context.packageSegmentsOf(file).joinToString(".")
      val fabricated = maybeUnknownByPkg[pkg].orEmpty()
      qualifiers
          .filter { it.pkg.isEmpty() && it.member == null && it.names.size > 1 }
          .filter { it.names.first() in fabricated }
          .forEach { qualifier ->
            var stubToEdit =
                context.stubsContainer.find(pkg, qualifier.names.first()) ?: return@forEach
            var innerPkg = "$pkg.${stubToEdit.name}"
            for (innerName in qualifier.names.drop(1)) {
              val innerStub =
                  stubToEdit.innerStubs.find { it.name == innerName }
                      ?: KStub(innerPkg, innerName).also { stubToEdit.innerStubs += it }
              innerPkg = "$innerPkg.$innerName"
              stubToEdit = innerStub
            }
          }
    }
  }
}

// The JDK is not on the stubsgen classpath of a JVM compilation (kotlinc reads it from the JDK
// home), so when the classpath has no platform classes its classes are looked up in the compiler's
// own JDK. The platform class loader sees the JDK modules only, not the compiler's classpath.
internal fun isJdkClass(pkgSegments: List<String>, name: String): Boolean =
    pkgSegments.isNotEmpty() &&
        ClassLoader.getPlatformClassLoader()
            .getResource(pkgSegments.joinToString("/") + "/" + name + ".class") != null

/**
 * The nested classifiers that a usage reaches by simple name through the supertypes of the classes
 * around it (`ExtensionRegistrarContext` in a subclass of `FirExtensionRegistrar`). A supertype is
 * looked up among the classes of the module's sources and stand-ins, then on the classpath; one
 * found nowhere (a stub) contributes nothing.
 */
private class InheritedNestedClassifiers(private val context: GenerationContext) {
  private val classesByFqName: Map<String, KtClassOrObject> by lazy {
    val index = mutableMapOf<String, KtClassOrObject>()
    fun add(declarations: List<*>) {
      declarations.filterIsInstance<KtClassOrObject>().forEach { cls ->
        cls.fqName?.asString()?.let { index.putIfAbsent(it, cls) }
        add(cls.declarations)
      }
    }
    context.projectFiles.forEach { add(it.declarations) }
    index
  }
  private val namesByClass = mutableMapOf<KtClassOrObject, Set<String>>()

  fun provides(userType: KtUserType): Boolean {
    if (userType.qualifier != null) return false
    val name = userType.referencedName ?: return false
    return userType.parents.filterIsInstance<KtClassOrObject>().any { owner ->
      // A supertype list does not see the nested classifiers of the supertypes it declares.
      userType.getStrictParentOfType<KtSuperTypeList>()?.parent != owner &&
          name in inheritedNames(owner)
    }
  }

  private fun inheritedNames(cls: KtClassOrObject): Set<String> =
      namesByClass[cls]
          ?: run {
            namesByClass[cls] = emptySet() // a supertype cycle contributes nothing
            val names = mutableSetOf<String>()
            for (entry in cls.superTypeListEntries) {
              val superType = entry.typeReference?.typeElement as? KtUserType ?: continue
              // The first candidate that a module source or the classpath declares is the one
              // kotlinc resolves: an explicit import of a classpath class wins over a same-package
              // source class.
              for (candidate in candidatesOf(superType, cls.containingKtFile)) {
                val source = classesByFqName[candidate]
                if (source != null) {
                  source.declarations.filterIsInstance<KtClassOrObject>().mapNotNullTo(names) {
                    it.name
                  }
                  names += inheritedNames(source)
                  break
                }
                val binary =
                    context.kotlinClasspathDeclarations
                        .binaryNamesOfOneName(candidate)
                        .firstOrNull()
                if (binary != null) {
                  names += context.kotlinClasspathDeclarations.inheritedNestedNamesOf(binary)
                  break
                }
              }
            }
            names.also { namesByClass[cls] = it }
          }

  /** The qualified names that a written supertype may denote, in Kotlin's lookup order. */
  private fun candidatesOf(type: KtUserType, file: KtFile): List<String> {
    val segments = generateSequence(type) { it.qualifier }.mapNotNull { it.referencedName }.toList()
    val first = segments.last()
    val rest = segments.dropLast(1).reversed()
    fun withRest(head: String) = (listOf(head) + rest).joinToString(".")
    val imports = file.importDirectives
    val explicit = imports.mapNotNull { directive ->
      val fqName = directive.importedFqName ?: return@mapNotNull null
      if (directive.isAllUnder) return@mapNotNull null
      val bound = directive.aliasName ?: fqName.shortName().asString()
      if (bound == first) withRest(fqName.asString()) else null
    }
    val pkg = file.packageFqName.asString()
    val samePackage = withRest(if (pkg.isEmpty()) first else "$pkg.$first")
    val star =
        imports
            .filter { it.isAllUnder }
            .mapNotNull { it.importedFqName?.asString() }
            .map { withRest("$it.$first") }
    return explicit + samePackage + star + withRest(first)
  }
}
