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

package com.facebook

import java.io.File
import org.jetbrains.kotlin.backend.common.extensions.IrGenerationExtension
import org.jetbrains.kotlin.backend.common.extensions.IrPluginContext
import org.jetbrains.kotlin.cli.common.messages.CompilerMessageSeverity
import org.jetbrains.kotlin.cli.common.messages.MessageCollector
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.ir.IrElement
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrConstructor
import org.jetbrains.kotlin.ir.declarations.IrDeclarationContainer
import org.jetbrains.kotlin.ir.declarations.IrDeclarationOrigin
import org.jetbrains.kotlin.ir.declarations.IrField
import org.jetbrains.kotlin.ir.declarations.IrFile
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.declarations.IrProperty
import org.jetbrains.kotlin.ir.expressions.IrClassReference
import org.jetbrains.kotlin.ir.expressions.IrConstructorCall
import org.jetbrains.kotlin.ir.expressions.impl.IrErrorExpressionImpl
import org.jetbrains.kotlin.ir.symbols.IrClassifierSymbol
import org.jetbrains.kotlin.ir.symbols.IrTypeParameterSymbol
import org.jetbrains.kotlin.ir.symbols.UnsafeDuringIrConstructionAPI
import org.jetbrains.kotlin.ir.types.IrErrorType
import org.jetbrains.kotlin.ir.types.IrSimpleType
import org.jetbrains.kotlin.ir.types.IrType
import org.jetbrains.kotlin.ir.types.IrTypeProjection
import org.jetbrains.kotlin.ir.types.classFqName
import org.jetbrains.kotlin.ir.types.classOrNull
import org.jetbrains.kotlin.ir.types.classifierOrNull
import org.jetbrains.kotlin.ir.util.classId
import org.jetbrains.kotlin.ir.util.fileOrNull
import org.jetbrains.kotlin.ir.util.hasAnnotation
import org.jetbrains.kotlin.ir.visitors.IrVisitorVoid
import org.jetbrains.kotlin.ir.visitors.acceptChildrenVoid
import org.jetbrains.kotlin.name.FqName

internal const val SERIALIZATION_PLUGIN_IR_EXTENSION =
    "org.jetbrains.kotlinx.serialization.compiler.extensions.SerializationLoweringExtension"

/**
 * Runs the kotlinx.serialization IR extension on abi-gen's body-less IR.
 *
 * The extension writes the bodies of the declarations it adds from the classes' field initializers,
 * and fails on a field without one where the full compilation has one (an optional property).
 * abi-gen converts the module without initializers, so each field of a class gets a placeholder
 * initializer while the extension runs, and loses it afterwards; the bodies the extension wrote
 * from the placeholders are stubbed like every other body: a constructor it adds loses its body, so
 * the IR stripper gives it a stub delegation as it does every constructor without one. The
 * declarations it adds, and their entries in the class metadata, depend only on the declarations of
 * the class.
 *
 * The extension also looks up a serializer for each type it serializes, and reads the serializable
 * properties of the superclass. A Kosabi stub has neither: the extension fails on it, or adds a
 * constructor that misses the superclass's properties. A serializable class that names a stub where
 * the extension reads it is therefore hidden from the extension, as is one that extends a hidden
 * serializable class; it keeps the declarations the plugin's frontend gives it. The extension
 * reads, of a class (not of an enum class, an object or an interface, whose serializers name no
 * property):
 * - a supertype that is a stub, and the type arguments of a serializable superclass, which type its
 *   inherited properties;
 * - the type of each property with a backing field that is neither delegated nor `@Transient`, its
 *   type arguments at any depth included, typealiases expanded.
 *
 * It also reads, of any serializable class, the serializer class of `@Serializable(with = ...)`. A
 * type needs no serializer lookup where `@Contextual`, `@Polymorphic` or `@Serializable(with =
 * ...)` on the property, the type or the type's class chooses its serializer (then only that
 * serializer class is read), or where the file's `@UseContextualSerialization` or `@UseSerializers`
 * covers its class (the class that a serializer of `@UseSerializers` serializes, through generic
 * base classes too); a stub serializer class of `@UseSerializers` hides every serializable class of
 * its file. The classes nested in a hidden class are not hidden with it: serializable ones that
 * name no stub are shown to the extension at the end of their file while it runs. A stub classpath
 * entry that cannot be read fails the compilation: any class off the source files could then be a
 * stub.
 */
internal class SerializationPluginGuard(
    private val delegate: IrGenerationExtension,
    private val stubClasspathRoots: List<File>,
    private val stubSourcePaths: Set<String>,
    private val messageCollector: MessageCollector,
) : IrGenerationExtension {

  /**
   * JVM internal names of the classes the stub classpath declares; null, after reporting an error,
   * when it cannot be read. Every class off the source files then counts as a stub.
   */
  private val stubClassNames: Set<String>? by lazy {
    val names = HashSet<String>()
    for (root in stubClasspathRoots) {
      try {
        addClassNames(root, names)
      } catch (e: Exception) {
        messageCollector.report(
            CompilerMessageSeverity.ERROR,
            "Kosabi source-only ABI: cannot read the Kosabi stub classpath entry `$root`, which " +
                "tells which classes that `@Serializable` classes name are stubs: $e",
            null,
        )
        return@lazy null
      }
    }
    names
  }

  private val namesStub = HashMap<IrClass, Boolean>()

  override fun generate(moduleFragment: IrModuleFragment, pluginContext: IrPluginContext) {
    val hidden = mutableListOf<Triple<IrDeclarationContainer, Int, IrClass>>()
    val shown = mutableListOf<Pair<IrFile, IrClass>>()
    for (file in moduleFragment.files) {
      collectHidden(file, file, reachable = true, hidden, shown)
    }
    val placeholders = mutableListOf<IrField>()
    val constructors = HashSet<IrConstructor>()
    moduleFragment.acceptChildrenVoid(
        object : IrVisitorVoid() {
          override fun visitElement(element: IrElement) {
            element.acceptChildrenVoid(this)
          }

          override fun visitConstructor(declaration: IrConstructor) {
            constructors += declaration
          }

          override fun visitField(declaration: IrField) {
            if (
                declaration.initializer == null &&
                    declaration.parent is IrClass &&
                    (declaration.correspondingPropertySymbol != null ||
                        declaration.origin == IrDeclarationOrigin.DELEGATE)
            ) {
              declaration.initializer =
                  pluginContext.irFactory.createExpressionBody(
                      -1,
                      -1,
                      IrErrorExpressionImpl(-1, -1, declaration.type, PLACEHOLDER),
                  )
              placeholders += declaration
            }
          }
        },
    )
    for ((parent, _, irClass) in hidden) parent.declarations.remove(irClass)
    for ((file, irClass) in shown) file.declarations.add(irClass)
    try {
      delegate.generate(moduleFragment, pluginContext)
    } finally {
      for ((file, irClass) in shown) file.declarations.remove(irClass)
      for ((parent, index, irClass) in hidden.sortedBy { it.second }) {
        parent.declarations.add(index.coerceAtMost(parent.declarations.size), irClass)
      }
      for (field in placeholders) field.initializer = null
    }
    moduleFragment.acceptChildrenVoid(
        object : IrVisitorVoid() {
          override fun visitElement(element: IrElement) {
            element.acceptChildrenVoid(this)
          }

          override fun visitConstructor(declaration: IrConstructor) {
            if (declaration !in constructors) declaration.body = null
          }
        },
    )
  }

  /**
   * Adds to [hidden] each class of [container] to hide from the extension, with its index, when the
   * extension reaches [container]; and to [shown] each serializable class that it would not reach
   * otherwise, because a class around it is hidden, and that is not hidden itself.
   */
  private fun collectHidden(
      container: IrDeclarationContainer,
      file: IrFile,
      reachable: Boolean,
      hidden: MutableList<Triple<IrDeclarationContainer, Int, IrClass>>,
      shown: MutableList<Pair<IrFile, IrClass>>,
  ) {
    container.declarations.forEachIndexed { index, declaration ->
      if (declaration !is IrClass) return@forEachIndexed
      val serializable = declaration.isSerializable()
      when {
        serializable && declaration.namesStub() -> {
          if (reachable) hidden += Triple(container, index, declaration)
          collectHidden(declaration, file, reachable = false, hidden, shown)
        }
        reachable -> collectHidden(declaration, file, reachable = true, hidden, shown)
        // The companion and the `$serializer` class of a hidden class are its own declarations,
        // and the extension needs nothing from a class that is not serializable.
        !serializable || declaration.isCompanion -> {
          collectHidden(declaration, file, reachable = false, hidden, shown)
        }
        else -> {
          shown += file to declaration
          collectHidden(declaration, file, reachable = true, hidden, shown)
        }
      }
    }
  }

  private fun IrClass.isSerializable(): Boolean =
      hasAnnotation(SERIALIZABLE) ||
          declarations.any { it is IrClass && it.name.asString() == SERIALIZER_CLASS }

  @OptIn(UnsafeDuringIrConstructionAPI::class)
  private fun IrClass.namesStub(): Boolean {
    namesStub[this]?.let {
      return it
    }
    // A cycle through supertypes is a frontend error; reading it as no stub ends the walk.
    namesStub[this] = false
    val serializers = fileSerializers(fileOrNull)
    val result =
        isStub() ||
            when (val chosen = serializerChoice(annotations, forClass = true)) {
              // Only the serializer class is read: the class is not lowered as serializable.
              is SerializerChoice.Chosen -> chosen.namesStub
              null ->
                  kind == ClassKind.CLASS &&
                      (serializers.namesStub ||
                          superTypes.any { it.namesStubSuperclass(serializers) } ||
                          declarations.any {
                            it is IrProperty && it.isSerialized() && it.namesStub(serializers)
                          })
            }
    namesStub[this] = result
    return result
  }

  /**
   * Whether this supertype of a class is a stub, or a serializable superclass whose type arguments
   * or own declarations name a stub where the extension reads them.
   */
  @OptIn(UnsafeDuringIrConstructionAPI::class)
  private fun IrType.namesStubSuperclass(serializers: FileSerializers): Boolean {
    if (this is IrErrorType) return true
    val owner = classOrNull?.owner ?: return false
    if (owner.isStub()) return true
    if (owner.kind != ClassKind.CLASS || !owner.isSerializable()) return false
    val arguments = (this as? IrSimpleType)?.arguments.orEmpty()
    return arguments.any { (it as? IrTypeProjection)?.type?.namesStub(serializers) == true } ||
        (owner.fileOrNull != null && owner.namesStub())
  }

  private fun IrProperty.isSerialized(): Boolean =
      backingField != null && !isDelegated && !hasAnnotation(TRANSIENT)

  private fun IrProperty.namesStub(serializers: FileSerializers): Boolean {
    val field = backingField ?: return false
    return when (val chosen = serializerChoice(annotations + field.annotations)) {
      is SerializerChoice.Chosen -> chosen.namesStub
      null -> field.type.namesStub(serializers)
    }
  }

  /** Whether the extension looks up the serializer of a stub to serialize this type. */
  @OptIn(UnsafeDuringIrConstructionAPI::class)
  private fun IrType.namesStub(serializers: FileSerializers): Boolean {
    if (this is IrErrorType) return true
    if (this !is IrSimpleType) return false
    serializerChoice(annotations)?.let {
      return it.namesStub
    }
    if (classifier in serializers.covered) return false
    val owner = classOrNull?.owner
    if (owner?.isStub() == true) return true
    // The class's own `@Serializable(with = ...)` chooses the serializer the extension reads.
    val chosen = owner?.let { serializerChoice(it.annotations, forClass = true) }
    if (chosen?.namesStub == true) return true
    return arguments.any { (it as? IrTypeProjection)?.type?.namesStub(serializers) == true }
  }

  /** The serializer that [annotations] choose for a class, a property or a type. */
  private sealed interface SerializerChoice {
    val namesStub: Boolean

    /** A serializer that needs no lookup, or the class of `@Serializable(with = ...)`. */
    class Chosen(override val namesStub: Boolean) : SerializerChoice
  }

  /**
   * `@Contextual` and `@Polymorphic` choose a serializer for a property or a type only; on a class
   * ([forClass]) only `@Serializable(with = ...)` does.
   */
  private fun serializerChoice(
      annotations: List<IrConstructorCall>,
      forClass: Boolean = false,
  ): SerializerChoice? {
    for (annotation in annotations) {
      when (annotation.type.classFqName) {
        CONTEXTUAL,
        POLYMORPHIC -> if (!forClass) return SerializerChoice.Chosen(namesStub = false)
        SERIALIZABLE -> {
          val with = classReferences(annotation).firstOrNull() ?: continue
          return SerializerChoice.Chosen(namesStub = with.isStubClassType())
        }
      }
    }
    return null
  }

  /** What the annotations of a file tell the extension about its serializers. */
  private class FileSerializers(
      /** The classes that `@UseContextualSerialization` or `@UseSerializers` covers. */
      val covered: Set<IrClassifierSymbol>,
      /** Whether a serializer class of `@UseSerializers` is a stub. */
      val namesStub: Boolean,
  )

  private val fileSerializers = HashMap<IrFile, FileSerializers>()

  @OptIn(UnsafeDuringIrConstructionAPI::class)
  private fun fileSerializers(file: IrFile?): FileSerializers {
    if (file == null) return FileSerializers(emptySet(), namesStub = false)
    return fileSerializers.getOrPut(file) {
      val covered = HashSet<IrClassifierSymbol>()
      var namesStub = false
      for (annotation in file.annotations) {
        when (annotation.type.classFqName) {
          USE_CONTEXTUAL_SERIALIZATION ->
              classReferences(annotation).mapNotNullTo(covered) { it.classifierOrNull }
          USE_SERIALIZERS ->
              for (serializer in classReferences(annotation)) {
                val owner = serializer.classOrNull?.owner
                if (owner == null || serializer.isStubClassType()) {
                  namesStub = true
                } else {
                  owner.serializedClassifier()?.let(covered::add)
                }
              }
        }
      }
      FileSerializers(covered, namesStub)
    }
  }

  /**
   * The class of `T` in the `KSerializer<T>` that this serializer class implements, through generic
   * base classes too; [arguments] maps the type parameters of this class to the type arguments its
   * subclass gives them. Null when `T` stays a type parameter.
   */
  @OptIn(UnsafeDuringIrConstructionAPI::class)
  private fun IrClass.serializedClassifier(
      arguments: Map<IrTypeParameterSymbol, IrType> = emptyMap(),
  ): IrClassifierSymbol? {
    for (superType in superTypes) {
      val superArguments =
          (superType as? IrSimpleType)?.arguments.orEmpty().map { argument ->
            (argument as? IrTypeProjection)?.type?.let {
              arguments[it.classifierOrNull as? IrTypeParameterSymbol] ?: it
            }
          }
      if (superType.classFqName == KSERIALIZER) {
        return superArguments.singleOrNull()?.classifierOrNull?.takeIf {
          it !is IrTypeParameterSymbol
        }
      }
      val owner = superType.classOrNull?.owner ?: continue
      val ownerArguments =
          owner.typeParameters
              .zip(superArguments)
              .mapNotNull { (parameter, argument) -> argument?.let { parameter.symbol to it } }
              .toMap()
      owner.serializedClassifier(ownerArguments)?.let {
        return it
      }
    }
    return null
  }

  private fun IrType.isStubClassType(): Boolean =
      this is IrErrorType || classOrNull?.owner?.isStub() != false

  /** The types of the class references in the arguments of [annotation]. */
  private fun classReferences(annotation: IrConstructorCall): List<IrType> {
    val types = mutableListOf<IrType>()
    annotation.acceptChildrenVoid(
        object : IrVisitorVoid() {
          override fun visitElement(element: IrElement) {
            element.acceptChildrenVoid(this)
          }

          override fun visitClassReference(expression: IrClassReference) {
            types += expression.classType
          }
        },
    )
    return types
  }

  private fun IrClass.isStub(): Boolean {
    val file = fileOrNull
    if (file != null) {
      return file.fileEntry.name in stubSourcePaths
    }
    val classId = classId ?: return true
    val names = stubClassNames ?: return true
    val packagePath = classId.packageFqName.asString().replace('.', '/')
    val className = classId.relativeClassName.asString().replace('.', '$')
    return (if (packagePath.isEmpty()) className else "$packagePath/$className") in names
  }

  private companion object {
    const val PLACEHOLDER = "Kosabi: field initializer the source-only ABI does not convert"
    val SERIALIZABLE = FqName("kotlinx.serialization.Serializable")
    val TRANSIENT = FqName("kotlinx.serialization.Transient")
    val CONTEXTUAL = FqName("kotlinx.serialization.Contextual")
    val POLYMORPHIC = FqName("kotlinx.serialization.Polymorphic")
    val USE_CONTEXTUAL_SERIALIZATION = FqName("kotlinx.serialization.UseContextualSerialization")
    val USE_SERIALIZERS = FqName("kotlinx.serialization.UseSerializers")
    val KSERIALIZER = FqName("kotlinx.serialization.KSerializer")
    const val SERIALIZER_CLASS = "\$serializer"
  }
}
