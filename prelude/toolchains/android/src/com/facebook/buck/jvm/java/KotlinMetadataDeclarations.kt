/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java

import kotlin.metadata.KmClass
import kotlin.metadata.KmClassifier
import kotlin.metadata.KmConstructor
import kotlin.metadata.KmFunction
import kotlin.metadata.KmPackage
import kotlin.metadata.KmProperty
import kotlin.metadata.KmType
import kotlin.metadata.KmValueParameter
import kotlin.metadata.declaresDefaultValue
import kotlin.metadata.isConst
import kotlin.metadata.isInfix
import kotlin.metadata.isInline
import kotlin.metadata.isLateinit
import kotlin.metadata.isNullable
import kotlin.metadata.isOperator
import kotlin.metadata.isSuspend
import kotlin.metadata.isVar
import kotlin.metadata.jvm.KotlinClassMetadata
import kotlin.metadata.jvm.Metadata
import kotlin.metadata.jvm.fieldSignature
import kotlin.metadata.jvm.getterSignature
import kotlin.metadata.jvm.setterSignature
import kotlin.metadata.jvm.signature
import kotlin.metadata.kind
import kotlin.metadata.modality
import kotlin.metadata.visibility
import org.objectweb.asm.tree.AnnotationNode

/**
 * Prints a class's `@kotlin.Metadata` as one line per declaration: its kind, name, Kotlin types,
 * visibility and modifiers, and JVM signatures, in a stable order.
 *
 * The first line holds a hash of the metadata decoded and written back, so it does not depend on
 * how the string table is laid out, while any change to the declarations, their order, or an
 * attribute that the declaration lines do not spell out changes it.
 */
object KotlinMetadataDeclarations {

  @JvmStatic
  fun render(annotation: AnnotationNode): List<String> =
      try {
        val decoded = KotlinClassMetadata.readStrict(metadata(annotation))
        val lines = ArrayList<String>()
        lines += "kotlin metadata: ${hash(decoded.write())}"
        when (decoded) {
          is KotlinClassMetadata.Class -> lines += declarations(decoded.kmClass)
          is KotlinClassMetadata.FileFacade -> lines += declarations(decoded.kmPackage)
          is KotlinClassMetadata.MultiFileClassPart ->
              lines += declarations(decoded.kmPackage) + "  facade ${decoded.facadeClassName}"
          is KotlinClassMetadata.MultiFileClassFacade ->
              lines += decoded.partClassNames.map { "  part $it" }
          is KotlinClassMetadata.SyntheticClass ->
              decoded.kmLambda?.let { lines += "  lambda ${function(it.function)}" }
          is KotlinClassMetadata.Unknown -> {}
        }
        lines
      } catch (e: Exception) {
        // Metadata of a version that cannot be read strictly or written back, or with an argument
        // of an unexpected type.
        listOf(
            "kotlin metadata (cannot decode: ${e.message}): ${sha256(annotation.values.toString())}",
        )
      }

  // The conversion KotlinMetadataReader.readMetadata does too; that one falls back to a lenient
  // read, which cannot be written back for the hash.
  private fun metadata(annotation: AnnotationNode): Metadata {
    val values = annotation.values.orEmpty().chunked(2).associate { (k, v) -> k as String to v }
    return Metadata(
        kind = values["k"] as Int?,
        metadataVersion = (values["mv"] as List<*>?)?.map { it as Int }?.toIntArray(),
        data1 = (values["d1"] as List<*>?)?.map { it as String }?.toTypedArray(),
        data2 = (values["d2"] as List<*>?)?.map { it as String }?.toTypedArray(),
        extraString = values["xs"] as String?,
        packageName = values["pn"] as String?,
        extraInt = values["xi"] as Int?,
    )
  }

  private fun declarations(km: KmClass): List<String> =
      listOf(
          "  class ${km.name}: ${km.visibility} ${km.modality} ${km.kind}" +
              typeParameters(km.typeParameters.map { it.name }) +
              " : " +
              km.supertypes.joinToString { type(it) },
      ) +
          (km.constructors.map { constructor(it) } +
                  km.functions.map { function(it) } +
                  km.properties.map { property(it) } +
                  km.typeAliases.map { "typealias ${it.name} = ${type(it.underlyingType)}" } +
                  km.nestedClasses.map { "nested class $it" } +
                  km.enumEntries.map { "enum entry $it" } +
                  km.sealedSubclasses.map { "sealed subclass $it" } +
                  listOfNotNull(km.companionObject?.let { "companion object $it" }))
              .sorted()
              .map { "  $it" }

  private fun declarations(km: KmPackage): List<String> =
      (km.functions.map { function(it) } +
              km.properties.map { property(it) } +
              km.typeAliases.map { "typealias ${it.name} = ${type(it.underlyingType)}" })
          .sorted()
          .map { "  $it" }

  private fun constructor(c: KmConstructor): String =
      "constructor(${parameters(c.valueParameters)}) ${c.visibility} ${c.signature}"

  @OptIn(kotlin.contracts.ExperimentalContracts::class)
  private fun function(f: KmFunction): String =
      "fun " +
          typeParameters(f.typeParameters.map { it.name }) +
          (f.receiverParameterType?.let { type(it) + "." } ?: "") +
          "${f.name}(${parameters(f.valueParameters)}): ${type(f.returnType)} " +
          "${f.visibility} ${f.modality}" +
          modifiers(
              "inline" to f.isInline,
              "suspend" to f.isSuspend,
              "operator" to f.isOperator,
              "infix" to f.isInfix,
          ) +
          (if (f.contract != null) " with contract" else "") +
          " ${f.signature}"

  private fun property(p: KmProperty): String =
      (if (p.isVar) "var " else "val ") +
          (p.receiverParameterType?.let { type(it) + "." } ?: "") +
          "${p.name}: ${type(p.returnType)} ${p.visibility} ${p.modality}" +
          modifiers("const" to p.isConst, "lateinit" to p.isLateinit) +
          " field=${p.fieldSignature} get=${p.getterSignature} set=${p.setterSignature}"

  private fun parameters(parameters: List<KmValueParameter>): String = parameters.joinToString {
    "${it.name}: ${type(it.type)}" + if (it.declaresDefaultValue) " = ..." else ""
  }

  private fun typeParameters(names: List<String>): String =
      if (names.isEmpty()) "" else names.joinToString(prefix = "<", postfix = "> ")

  private fun modifiers(vararg flags: Pair<String, Boolean>): String =
      flags.filter { it.second }.joinToString("") { " " + it.first }

  private fun type(t: KmType): String {
    val name =
        when (val c = t.classifier) {
          is KmClassifier.Class -> c.name
          is KmClassifier.TypeAlias -> c.name
          is KmClassifier.TypeParameter -> "T${c.id}"
        }
    val arguments =
        if (t.arguments.isEmpty()) ""
        else
            t.arguments.joinToString(prefix = "<", postfix = ">") { p ->
              p.type?.let { type(it) } ?: "*"
            }
    return name + arguments + if (t.isNullable) "?" else ""
  }

  private fun hash(m: kotlin.Metadata): String = sha256(
      listOf(
          m.kind,
          m.metadataVersion.toList(),
          m.data1.toList(),
          m.data2.toList(),
          m.extraString,
          m.packageName,
          m.extraInt,
      )
          .toString(),
  )

  private fun sha256(text: String): String = NormalizedJarDump.sha256(text.toByteArray())
}
