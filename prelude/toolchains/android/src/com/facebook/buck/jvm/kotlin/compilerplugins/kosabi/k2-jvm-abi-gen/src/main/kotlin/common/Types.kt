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
@file:OptIn(
    com.facebook.DeprecatedForRemovalCompilerApiCompat::class,
)

package com.facebook

import java.util.IdentityHashMap
import org.jetbrains.kotlin.GeneratedDeclarationKey
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.descriptors.DescriptorVisibilities
import org.jetbrains.kotlin.descriptors.Modality
import org.jetbrains.kotlin.fir.types.ConeKotlinType
import org.jetbrains.kotlin.ir.IrElement
import org.jetbrains.kotlin.ir.declarations.IrAnnotationContainer
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrConstructor
import org.jetbrains.kotlin.ir.declarations.IrDeclaration
import org.jetbrains.kotlin.ir.declarations.IrDeclarationContainer
import org.jetbrains.kotlin.ir.declarations.IrDeclarationOrigin
import org.jetbrains.kotlin.ir.declarations.IrDeclarationParent
import org.jetbrains.kotlin.ir.declarations.IrDeclarationWithName
import org.jetbrains.kotlin.ir.declarations.IrDeclarationWithVisibility
import org.jetbrains.kotlin.ir.declarations.IrField
import org.jetbrains.kotlin.ir.declarations.IrFunction
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.declarations.IrParameterKind
import org.jetbrains.kotlin.ir.declarations.IrProperty
import org.jetbrains.kotlin.ir.declarations.IrSimpleFunction
import org.jetbrains.kotlin.ir.declarations.IrTypeParametersContainer
import org.jetbrains.kotlin.ir.expressions.IrClassReference
import org.jetbrains.kotlin.ir.expressions.IrConstructorCall
import org.jetbrains.kotlin.ir.expressions.IrGetEnumValue
import org.jetbrains.kotlin.ir.types.IrSimpleType
import org.jetbrains.kotlin.ir.types.IrType
import org.jetbrains.kotlin.ir.types.IrTypeProjection
import org.jetbrains.kotlin.ir.types.classFqName
import org.jetbrains.kotlin.ir.types.classOrNull
import org.jetbrains.kotlin.ir.util.kotlinFqName
import org.jetbrains.kotlin.name.Name

data object JvmAbiGenPlugin : GeneratedDeclarationKey()

data class InterfaceMethodInfo(
    val name: Name,
    val returnType: ConeKotlinType,
    val valueParameters: List<Pair<Name, ConeKotlinType>>,
    val modality: Modality,
)

// Private classes the ABI must keep as stubs, or consumers break: a kept sealed
// type's metadata names every subclass in `sealedSubclasses` (dropping one lets
// consumers compile a non-exhaustive `when` that throws NoWhenBranchMatchedException),
// annotation arguments name classes javac annotation processors read
// (a missing one surfaces as an ERROR type), and a kept declaration's own
// annotations name their annotation class in the annotation table and Kotlin
// metadata (dropping a private one dangles those references and silently drops
// its semantics, e.g. `@DslMarker` scoping). Collect fq names transitively, plus
// private enclosing classes (a kept nested class needs its outers as stubs).
// Only classes that would otherwise be dropped need listing, but recording the
// full set is harmless.
internal fun collectMustKeepPrivateClassNames(moduleFragment: IrModuleFragment): Set<String> {
  val keep = mutableSetOf<String>()
  val droppedClasses = mutableListOf<IrClass>()
  val sealedClasses = mutableListOf<IrClass>()
  val sourceRetentionCache = IdentityHashMap<IrClass, Boolean>()

  fun collectClassesFromContainer(container: IrDeclarationContainer) {
    for (declaration in container.declarations) {
      if (declaration is IrClass) {
        if (declaration.isDroppedVisibility()) droppedClasses.add(declaration)
        if (declaration.modality == Modality.SEALED) sealedClasses.add(declaration)
        collectClassesFromContainer(declaration)
      }
    }
  }

  for (file in moduleFragment.files) {
    collectClassesFromContainer(file)
    for (declaration in file.declarations) {
      scanKeptDeclaration(declaration, keep, ownerKept = true, sourceRetentionCache)
    }
    // JVM-public nests of a private class stay referenceable (Kotlin cannot name them,
    // but same-package Java can, loudly at compile time): keep the outer as a shell, as
    // jvm-abi-gen does. A nest is JVM-public at any depth, also under a private nested
    // class. Only top-level outers need listing; nested owners survive structurally, and
    // nest members follow the normal visibility rules.
    for (declaration in file.declarations) {
      if (
          declaration is IrClass &&
              declaration.isDroppedVisibility() &&
              declaration.hasJvmPublicNest()
      ) {
        keep.addWithOuters(declaration)
      }
    }
  }
  if (keep.isEmpty() && sealedClasses.isEmpty()) return keep
  // A kept private class keeps its own annotations and, when sealed, its subclasses;
  // each can name further private classes.
  val scanned = mutableSetOf<String>()
  do {
    val keptBefore = keep.size
    if (sealedClasses.isNotEmpty()) keepSealedSubclasses(sealedClasses, keep)
    for (klass in droppedClasses) {
      val fqName = klass.kotlinFqName.asString()
      if (fqName in keep && scanned.add(fqName)) {
        scanKeptPrivateClass(klass, keep, sourceRetentionCache)
      }
    }
  } while (keep.size != keptBefore)
  return keep
}

private fun keepSealedSubclasses(sealedClasses: List<IrClass>, keep: MutableSet<String>) {
  val worklist = ArrayDeque(sealedClasses)
  val visited = mutableSetOf<String>()
  while (worklist.isNotEmpty()) {
    val sealedClass = worklist.removeFirst()
    if (
        sealedClass.modality != Modality.SEALED ||
            (sealedClass.isDroppedVisibility() && sealedClass.kotlinFqName.asString() !in keep)
    ) {
      continue
    }
    for (subSymbol in sealedClass.sealedSubclasses) {
      val sub = subSymbol.owner
      keep.addWithOuters(sub)
      if (sub.modality == Modality.SEALED && visited.add(sub.kotlinFqName.asString())) {
        worklist.add(sub)
      }
    }
  }
}

// The stripper keeps a private class as a shell: only its annotations, supertypes,
// constructors, nested classes and constants survive. A kept interface also keeps its
// non-private members.
private fun scanKeptPrivateClass(
    klass: IrClass,
    keep: MutableSet<String>,
    sourceRetentionCache: IdentityHashMap<IrClass, Boolean>,
) {
  scanAnnotations(klass, keep, sourceRetentionCache)
  scanSignatures(klass, keep)
  klass.declarations
      .filter {
        klass.kind == ClassKind.INTERFACE ||
            it is IrClass ||
            it is IrConstructor ||
            (it as? IrProperty)?.isConst == true
      }
      .forEach { scanKeptDeclaration(it, keep, ownerKept = true, sourceRetentionCache) }
}

private fun IrClass.hasDroppedVisibilityOrEnclosing(): Boolean {
  var current: IrDeclarationParent = this
  while (current is IrClass) {
    if (current.isDroppedVisibility()) return true
    current = current.parent
  }
  return false
}

private fun MutableSet<String>.addWithOuters(klass: IrClass) {
  if (!klass.hasDroppedVisibilityOrEnclosing()) return
  add(klass.kotlinFqName.asString())
  var parent = klass.parent
  while (parent is IrClass) {
    add(parent.kotlinFqName.asString())
    parent = parent.parent
  }
}

private fun isKeptOwner(declaration: IrDeclaration): Boolean {
  // Only declarations that survive stripping confer keep through their annotations:
  // a dropped owner's annotations die with it. The stripper keeps every constructor and
  // nested class of a kept owner; any other member must not be dropped-visibility.
  if (declaration is IrConstructor) return true
  if (declaration is IrClass && declaration.parent is IrClass) return true
  val visibility = (declaration as? IrDeclarationWithVisibility)?.visibility
  return visibility != DescriptorVisibilities.PRIVATE &&
      visibility != DescriptorVisibilities.PRIVATE_TO_THIS &&
      visibility != DescriptorVisibilities.LOCAL
}

private fun scanKeptDeclaration(
    declaration: IrDeclaration,
    keep: MutableSet<String>,
    ownerKept: Boolean,
    sourceRetentionCache: IdentityHashMap<IrClass, Boolean>,
) {
  val kept = ownerKept && isKeptOwner(declaration)
  if (kept) {
    scanAnnotations(declaration, keep, sourceRetentionCache)
    scanSignatures(declaration, keep)
    if (declaration is IrFunction) {
      declaration.forEachCompatValueParameter { scanAnnotations(it, keep, sourceRetentionCache) }
    }
    if (declaration is IrProperty) {
      declaration.getter?.let { accessor ->
        if (isKeptOwner(accessor)) {
          scanAnnotations(accessor, keep, sourceRetentionCache)
          scanSignatures(accessor, keep)
          accessor.forEachCompatValueParameter { scanAnnotations(it, keep, sourceRetentionCache) }
        }
      }
      declaration.setter?.let { accessor ->
        if (isKeptOwner(accessor)) {
          scanAnnotations(accessor, keep, sourceRetentionCache)
          scanSignatures(accessor, keep)
          accessor.forEachCompatValueParameter { scanAnnotations(it, keep, sourceRetentionCache) }
        }
      }
      declaration.backingField?.let {
        scanAnnotations(it, keep, sourceRetentionCache)
        scanSignatures(it, keep)
      }
    }
  }
  if (declaration is IrDeclarationContainer) {
    declaration.declarations.forEach {
      scanKeptDeclaration(it, keep, kept, sourceRetentionCache)
    }
  }
}

private fun scanSignatures(declaration: IrDeclaration, keep: MutableSet<String>) {
  // A delegate backing field is always dropped (its type would dangle), so its
  // type must not confer keep: the field dies with the class that names it.
  if (declaration.isDelegateBackingField()) return
  // Supertypes and signatures name classes consumers must resolve (suppressed
  // EXPOSED_* or otherwise): keep them as stubs. A private interface a kept class
  // implements stays a supertype, with its members, as in the class ABI (KT-20088).
  if (declaration is IrClass) {
    for (superType in declaration.superTypes) {
      collectClassesFromType(superType, keep)
    }
  }
  if (declaration is IrSimpleFunction) {
    collectClassesFromType(declaration.returnType, keep)
  }
  if (declaration is IrFunction) {
    for (param in declaration.parameters) {
      if (param.kind != IrParameterKind.DispatchReceiver) {
        collectClassesFromType(param.type, keep)
      }
    }
  }
  if (declaration is IrTypeParametersContainer) {
    declaration.typeParameters.forEach { parameter ->
      parameter.superTypes.forEach { collectClassesFromType(it, keep) }
    }
  }
  if (declaration is IrField) {
    collectClassesFromType(declaration.type, keep)
  }
}

private fun collectClassesFromType(type: IrType, keep: MutableSet<String>) {
  val referenced = type.classOrNull?.owner as? IrClass
  if (referenced != null) {
    keep.addWithOuters(referenced)
  }
  for (argument in (type as? IrSimpleType)?.arguments.orEmpty()) {
    (argument as? IrTypeProjection)?.type?.let { collectClassesFromType(it, keep) }
  }
}

// Annotations on a kept declaration survive stripping, so their annotation class must
// stay as a stub: the annotation table and Kotlin metadata name it. jvm-abi-gen likewise
// copies annotation classes unchanged into the class ABI. A SOURCE-retention annotation
// reaches neither (codegen does not write it), so it confers no keep.
private fun scanAnnotations(
    owner: IrAnnotationContainer,
    keep: MutableSet<String>,
    sourceRetentionCache: IdentityHashMap<IrClass, Boolean>,
) {
  val annotations = owner.annotations
  if (annotations.isEmpty()) return
  for (annotation in annotations) {
    val annotationClass = annotation.symbol.owner.parent as? IrClass
    val isSourceRetention =
        if (annotationClass != null) {
          sourceRetentionCache.getOrPut(annotationClass) { annotation.hasSourceRetention() }
        } else {
          annotation.hasSourceRetention()
        }
    if (isSourceRetention) continue
    annotationClass?.let { keep.addWithOuters(it) }
    annotation.acceptChildren(
        object : IrElementVisitorVoidCompat() {
          override fun visitElement(element: IrElement) {
            val referenced = (element as? IrClassReference)?.symbol?.owner as? IrClass
            if (referenced != null) keep.addWithOuters(referenced)
            element.acceptChildren(this, null)
          }
        },
        null,
    )
  }
}

private fun IrClass.hasJvmPublicNest(): Boolean =
    declarations.filterIsInstance<IrClass>().any { nest ->
      !nest.isDroppedVisibility() || nest.hasJvmPublicNest()
    }

private fun IrClass.isDroppedVisibility(): Boolean {
  val visibility = (this as? IrDeclarationWithVisibility)?.visibility
  return visibility == DescriptorVisibilities.PRIVATE ||
      visibility == DescriptorVisibilities.PRIVATE_TO_THIS ||
      visibility == DescriptorVisibilities.LOCAL
}

// A synthesized delegate backing field (`by lazy` property delegates and
// `$$delegate_N` interface-delegation fields) is always dropped from the ABI,
// so it must neither survive stripping nor confer keep through its type.
internal fun IrDeclaration.isDelegateBackingField(): Boolean {
  if (this !is IrField) return false
  if (visibility != DescriptorVisibilities.PRIVATE) return false
  if (origin == IrDeclarationOrigin.PROPERTY_DELEGATE) return true
  return origin == IrDeclarationOrigin.DELEGATE ||
      (this as IrDeclarationWithName).name.asString().startsWith("\$\$delegate_")
}

internal data class MethodSignature(
    val name: String,
    val parameterTypes: List<String>,
)

internal fun IrSimpleFunction.methodSignature() = MethodSignature(
    name.asString(),
    compatValueParameters.map { it.type.classFqName?.asString() ?: it.type.toString() },
)

// Toolchain-provided packages dep tracking may skip. The trailing dots are load-bearing: `javax.*`
// and `kotlinx.*` are dependency namespaces (`javax.inject`, `kotlinx.coroutines`), not stdlib/JDK.
internal fun isStdlibOrJdkPackage(packageName: String): Boolean =
    packageName == "kotlin" ||
        packageName.startsWith("kotlin.") ||
        packageName == "java" ||
        packageName.startsWith("java.")

// Whether the annotation's class has `@Retention(SOURCE)`.
internal fun IrConstructorCall.hasSourceRetention(): Boolean {
  val annotationClass = symbol.owner.parent as? IrClass ?: return false
  return annotationClass.annotations.any { retention ->
    (retention.symbol.owner.parent as? IrClass)?.kotlinFqName?.asString() ==
        "kotlin.annotation.Retention" &&
        retention.valueArgumentsCountCompat > 0 &&
        (retention.getValueArgumentCompat(0) as? IrGetEnumValue)?.symbol?.owner?.name?.asString() ==
            "SOURCE"
  }
}
