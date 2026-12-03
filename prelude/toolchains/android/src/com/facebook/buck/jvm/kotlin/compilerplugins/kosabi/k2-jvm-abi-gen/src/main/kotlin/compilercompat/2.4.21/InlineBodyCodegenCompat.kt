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

import java.lang.reflect.Method as ReflectMethod
import org.jetbrains.kotlin.backend.jvm.JvmBackendContext
import org.jetbrains.kotlin.backend.jvm.JvmBackendExtension
import org.jetbrains.kotlin.backend.jvm.JvmIrCodegenFactory
import org.jetbrains.kotlin.backend.jvm.localDelegatedProperties
import org.jetbrains.kotlin.backend.jvm.mapping.IrTypeMapper
import org.jetbrains.kotlin.backend.jvm.metadata.MetadataSerializer
import org.jetbrains.kotlin.cli.common.messages.MessageCollector
import org.jetbrains.kotlin.codegen.ClassBuilder
import org.jetbrains.kotlin.config.JVMConfigurationKeys
import org.jetbrains.kotlin.fir.backend.Fir2IrComponents
import org.jetbrains.kotlin.fir.backend.Fir2IrConfiguration
import org.jetbrains.kotlin.fir.backend.FirMetadataSource
import org.jetbrains.kotlin.fir.backend.jvm.FirJvmBackendExtension
import org.jetbrains.kotlin.fir.backend.jvm.FirJvmElementAwareStringTable
import org.jetbrains.kotlin.fir.backend.jvm.FirJvmSerializerExtension
import org.jetbrains.kotlin.fir.backend.jvm.FirMetadataSerializer
import org.jetbrains.kotlin.fir.backend.utils.extractFirDeclarations
import org.jetbrains.kotlin.fir.declarations.FirClass
import org.jetbrains.kotlin.fir.declarations.FirClassLikeDeclaration
import org.jetbrains.kotlin.fir.declarations.FirDeclaration
import org.jetbrains.kotlin.fir.declarations.FirFunction
import org.jetbrains.kotlin.fir.declarations.FirProperty
import org.jetbrains.kotlin.fir.serialization.FirElementAwareStringTable
import org.jetbrains.kotlin.fir.serialization.FirElementSerializer
import org.jetbrains.kotlin.fir.serialization.TypeApproximatorForMetadataSerializer
import org.jetbrains.kotlin.ir.declarations.IrClass
import org.jetbrains.kotlin.ir.declarations.IrSimpleFunction
import org.jetbrains.kotlin.metadata.jvm.serialization.JvmStringTable
import org.jetbrains.kotlin.name.ClassId
import org.jetbrains.kotlin.types.AbstractTypeApproximator
import org.jetbrains.org.objectweb.asm.Type
import org.jetbrains.org.objectweb.asm.commons.Method

// Every method is generated from its IR body, and the IR stripper has replaced every body except
// the kept ones, so kept bodies need no code generation hook. Only the metadata of their local
// classes needs one (KeptLocalClassBackendExtension).
internal fun generateCodeFromIrWithInlineBodiesCompat(
    input: ModuleCompilerIrBackendInputCompat,
    environment: ModuleCompilerEnvironmentCompat,
    keptInlineBodies: Set<IrSimpleFunction>,
    messageCollector: MessageCollector,
    beforeCodegen: (JvmIrCodegenFactory.CodegenInput) -> Unit = {},
): ModuleCompilerOutputCompat {
  val backendExtension =
      try {
        KeptLocalClassBackendExtension(
            input.components,
            input.irActualizedResult?.actualizedExpectDeclarations?.extractFirDeclarations(),
            Fir2IrConfiguration.forJvmCompilation(
                input.configuration.copy().apply { put(JVMConfigurationKeys.SKIP_BODIES, false) },
                environment.diagnosticsReporter,
            ),
        )
      } catch (e: Exception) {
        if (!isKosabiCompilerInternalsFailure(e)) throw e
        reportCompilerInternalsFailure(messageCollector, e)
        return generateCodeFromIrCompat(input, environment, beforeCodegen = beforeCodegen)
      }
  return generateCodeFromIrCompat(input, environment, backendExtension, beforeCodegen)
}

/**
 * The FIR backend extension, except that the kotlin.Metadata of a local class names each local
 * class that has IR as a full compilation names it.
 *
 * With SKIP_BODIES, fir2ir's string table (`FirJvmElementAwareStringTable`) names a local class
 * after its first supertype, because local classes have no IR in such a compilation. The local
 * classes of kept inline bodies have IR: InlineBodyStage converts those bodies. A caller that
 * inlines a kept body regenerates its local classes from their bytes in the ABI, metadata included,
 * so each must carry the name and local-name marker of the full compilation. Local classes without
 * IR keep the supertype.
 */
internal class KeptLocalClassBackendExtension(
    private val components: Fir2IrComponents,
    private val actualizedExpectDeclarations: Set<FirDeclaration>?,
    fullCompilationConfiguration: Fir2IrConfiguration,
    private val delegate: JvmBackendExtension =
        FirJvmBackendExtension(components, actualizedExpectDeclarations),
) : JvmBackendExtension by delegate {

  private val fullCompilationComponents =
      object : Fir2IrComponents by components {
        override val configuration: Fir2IrConfiguration = fullCompilationConfiguration
      }

  // Internal in the compiler (FirMetadataSerializer.kt).
  private val serializerUtilities =
      Class.forName("org.jetbrains.kotlin.fir.backend.jvm.FirMetadataSerializerKt")
  private val copyToFreeProperty: ReflectMethod =
      serializerUtilities.getMethod(
          "copyToFreeProperty",
          FirProperty::class.java,
          AbstractTypeApproximator::class.java,
      )
  private val makeElementSerializer: ReflectMethod =
      serializerUtilities.methods.single { it.name == "makeElementSerializer" }

  override fun createSerializer(
      context: JvmBackendContext,
      klass: IrClass,
      type: Type,
      classBuilder: ClassBuilder,
      parentSerializer: MetadataSerializer?,
  ): MetadataSerializer {
    val metadata = klass.metadata
    if ((metadata as? FirMetadataSource.Class)?.fir?.symbol?.classId?.isLocal != true) {
      return delegate.createSerializer(context, klass, type, classBuilder, parentSerializer)
    }
    // `makeFirMetadataSerializerForIrClass`, with KeptLocalClassStringTable.
    val session = components.session
    val approximator = TypeApproximatorForMetadataSerializer(session)
    val localDelegatedProperties =
        klass.localDelegatedProperties.orEmpty().mapNotNull { symbol ->
          (symbol.owner.metadata as? FirMetadataSource.Property)?.fir?.let {
            copyToFreeProperty.invoke(null, it, approximator) as FirProperty
          }
        }
    val methodSignatures = mutableMapOf<FirFunction, Method>()
    val serializerExtension = FirJvmSerializerExtension(
        session,
        methodSignatures,
        context.state,
        localDelegatedProperties,
        approximator,
        components,
        KeptLocalClassStringTable(
            context.defaultTypeMapper,
            components,
            fullCompilationComponents,
        ),
    )
    val elementSerializer =
        makeElementSerializer.invoke(
            null,
            metadata,
            session,
            components.scopeSession,
            serializerExtension,
            approximator,
            parentSerializer,
            context.config.languageVersionSettings,
        ) as FirElementSerializer?
    return FirMetadataSerializer(
        methodSignatures,
        approximator,
        elementSerializer,
        actualizedExpectDeclarations,
    )
  }
}

private class KeptLocalClassStringTable(
    typeMapper: IrTypeMapper,
    private val components: Fir2IrComponents,
    fullCompilationComponents: Fir2IrComponents,
) : JvmStringTable(), FirElementAwareStringTable {
  private val abiNames = FirJvmElementAwareStringTable(typeMapper, components)
  private val fullCompilationNames =
      FirJvmElementAwareStringTable(typeMapper, fullCompilationComponents)

  override fun getLocalClassLikeDeclarationIdReplacement(
      declaration: FirClassLikeDeclaration,
  ): ClassId =
      if (
          declaration is FirClass &&
              components.classifierStorage.getCachedIrLocalClass(declaration) != null
      ) {
        fullCompilationNames.getLocalClassLikeDeclarationIdReplacement(declaration)
      } else {
        abiNames.getLocalClassLikeDeclarationIdReplacement(declaration)
      }
}
