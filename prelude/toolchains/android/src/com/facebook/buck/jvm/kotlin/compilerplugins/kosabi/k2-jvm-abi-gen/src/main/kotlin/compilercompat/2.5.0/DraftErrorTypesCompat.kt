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

import org.jetbrains.kotlin.backend.jvm.JvmBackendContext
import org.jetbrains.kotlin.backend.jvm.JvmBackendExtension
import org.jetbrains.kotlin.backend.jvm.metadata.MetadataSerializer
import org.jetbrains.kotlin.cli.common.messages.CompilerMessageSeverity
import org.jetbrains.kotlin.cli.common.messages.MessageCollector
import org.jetbrains.kotlin.codegen.ClassBuilder
import org.jetbrains.kotlin.codegen.ClassBuilderMode
import org.jetbrains.kotlin.descriptors.ClassKind
import org.jetbrains.kotlin.descriptors.DescriptorVisibilities
import org.jetbrains.kotlin.descriptors.Modality
import org.jetbrains.kotlin.descriptors.impl.EmptyPackageFragmentDescriptor
import org.jetbrains.kotlin.fir.backend.jvm.FirJvmSerializerExtension
import org.jetbrains.kotlin.fir.backend.jvm.FirMetadataSerializer
import org.jetbrains.kotlin.fir.serialization.FirElementSerializer
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrDeclarationOrigin
import org.jetbrains.kotlin.ir.declarations.IrModuleFragment
import org.jetbrains.kotlin.ir.declarations.IrTypeParametersContainer
import org.jetbrains.kotlin.ir.declarations.impl.IrExternalPackageFragmentImpl
import org.jetbrains.kotlin.ir.declarations.impl.IrFactoryImpl
import org.jetbrains.kotlin.ir.symbols.impl.IrClassSymbolImpl
import org.jetbrains.kotlin.ir.symbols.impl.IrExternalPackageFragmentSymbolImpl
import org.jetbrains.kotlin.ir.types.IrErrorType
import org.jetbrains.kotlin.ir.types.IrSimpleType
import org.jetbrains.kotlin.ir.types.IrStarProjection
import org.jetbrains.kotlin.ir.types.IrType
import org.jetbrains.kotlin.ir.types.IrTypeArgument
import org.jetbrains.kotlin.ir.types.IrTypeProjection
import org.jetbrains.kotlin.ir.types.SimpleTypeNullability
import org.jetbrains.kotlin.ir.types.impl.IrErrorClassImpl
import org.jetbrains.kotlin.ir.types.impl.IrSimpleTypeImpl
import org.jetbrains.kotlin.ir.types.impl.makeTypeProjection
import org.jetbrains.kotlin.ir.util.TypeRemapper
import org.jetbrains.kotlin.ir.util.remapTypes
import org.jetbrains.kotlin.name.FqName
import org.jetbrains.kotlin.name.Name
import org.jetbrains.org.objectweb.asm.Type

/**
 * Draft ABI (`draft=true`): a backend extension whose metadata serializers write every error type
 * as `error/NonExistentClass`, as Meta's patched 2.2 and 2.3 compilers do. Error types reach the
 * 2.4.21 serializer outside the declarations [replaceErrorTypesForMetadata] rewrites, such as the
 * type of an `is` check in a contract, or a type argument a dependency's declaration substitutes.
 *
 * The stock serializer writes `error/NonExistentClass` only in KAPT3 mode, so this sets that mode
 * on the serializer's extension alone; codegen keeps its own mode. If the compiler internals do not
 * have the expected shape, the serializers are left unchanged and a warning is reported.
 */
internal class DraftErrorTypeBackendExtension(
    private val delegate: JvmBackendExtension,
    private val messageCollector: MessageCollector,
) : JvmBackendExtension by delegate {
  private var reportedFailure = false

  override fun createSerializer(
      context: JvmBackendContext,
      klass: IrClass,
      type: Type,
      bf: ClassBuilder,
      parentSerializer: MetadataSerializer?,
  ): MetadataSerializer {
    val serializer = delegate.createSerializer(context, klass, type, bf, parentSerializer)
    try {
      writeErrorTypesAsNonExistentClass(serializer)
    } catch (e: ReflectiveOperationException) {
      reportFailure(e)
    } catch (e: RuntimeException) {
      reportFailure(e)
    }
    return serializer
  }

  private fun reportFailure(e: Exception) {
    if (reportedFailure) return
    reportedFailure = true
    messageCollector.report(
        CompilerMessageSeverity.WARNING,
        "Kosabi draft ABI: cannot make the metadata serializer write error types as " +
            "`error/NonExistentClass` ($e); a metadata error type fails the draft.",
    )
  }
}

private fun writeErrorTypesAsNonExistentClass(serializer: MetadataSerializer) {
  if (serializer !is FirMetadataSerializer) return
  val elementSerializer =
      FirMetadataSerializer::class
          .java
          .getDeclaredField("serializer")
          .apply { isAccessible = true }
          .get(serializer) as? FirElementSerializer ?: return
  val extension =
      FirElementSerializer::class
          .java
          .getDeclaredField("extension")
          .apply { isAccessible = true }
          .get(elementSerializer) as? FirJvmSerializerExtension ?: return
  FirJvmSerializerExtension::class
      .java
      .getDeclaredField("classBuilderMode")
      .apply { isAccessible = true }
      .set(extension, ClassBuilderMode.KAPT3)
}

/**
 * Draft ABI (`draft=true`): replaces the types whose classifier is the IR error class with
 * `error.NonExistentClass` after lowering, right before codegen. The JVM type mapper writes the
 * error class as the invalid class name `<error-package>/...`, and lowerings create declarations
 * with such types (bridges, `$annotations` methods) after every IR generation extension has run.
 */
internal fun replaceErrorClassTypesForCodegen(irModuleFragment: IrModuleFragment, anyType: IrType) {
  val nonExistentClass = nonExistentIrClass(irModuleFragment, anyType)
  irModuleFragment.remapTypes(
      object : TypeRemapper {
        override fun enterScope(irTypeParametersContainer: IrTypeParametersContainer) {}

        override fun leaveScope() {}

        override fun remapType(type: IrType): IrType = replaced(type, nonExistentClass)
      },
  )
}

private fun replaced(type: IrType, nonExistentClass: IrClass): IrType {
  if (type is IrErrorType || (type as? IrSimpleType)?.classifier == IrErrorClassImpl.symbol) {
    val nullability =
        if (
            (type as? IrSimpleType)?.nullability == SimpleTypeNullability.MARKED_NULLABLE ||
                (type as? IrErrorType)?.isMarkedNullable == true
        ) {
          SimpleTypeNullability.MARKED_NULLABLE
        } else {
          SimpleTypeNullability.DEFINITELY_NOT_NULL
        }
    return IrSimpleTypeImpl(nonExistentClass.symbol, nullability, emptyList(), emptyList())
  }
  if (type !is IrSimpleType || type.arguments.isEmpty()) return type
  var changed = false
  val arguments =
      type.arguments.map { argument ->
        replacedArgument(argument, nonExistentClass).also { if (it !== argument) changed = true }
      }
  if (!changed) return type
  return IrSimpleTypeImpl(type.classifier, type.nullability, arguments, type.annotations)
}

private fun replacedArgument(argument: IrTypeArgument, nonExistentClass: IrClass): IrTypeArgument {
  if (argument is IrStarProjection || argument !is IrTypeProjection) return argument
  val type = replaced(argument.type, nonExistentClass)
  return if (type === argument.type) argument else makeTypeProjection(type, argument.variance)
}

private fun nonExistentIrClass(irModuleFragment: IrModuleFragment, anyType: IrType): IrClass {
  val packageFqName = FqName("error")
  // Codegen reads the containing declarations through descriptors.
  val packageFragment = IrExternalPackageFragmentImpl(
      IrExternalPackageFragmentSymbolImpl(
          EmptyPackageFragmentDescriptor(irModuleFragment.descriptor, packageFqName),
      ),
      packageFqName,
      irModuleFragment,
  )
  return IrFactoryImpl.createClass(
          startOffset = -1,
          endOffset = -1,
          origin = IrDeclarationOrigin.IR_EXTERNAL_DECLARATION_STUB,
          name = Name.identifier("NonExistentClass"),
          visibility = DescriptorVisibilities.PUBLIC,
          symbol = IrClassSymbolImpl(),
          kind = ClassKind.CLASS,
          modality = Modality.FINAL,
      )
      .apply {
        parent = packageFragment
        packageFragment.declarations += this
        superTypes = listOf(anyType)
      }
}
