/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook

import kotlin.metadata.KmDeclarationContainer
import kotlin.metadata.KmFunction
import kotlin.metadata.KmProperty
import kotlin.metadata.Visibility
import kotlin.metadata.isInline
import kotlin.metadata.jvm.JvmMethodSignature
import kotlin.metadata.jvm.KotlinClassMetadata
import kotlin.metadata.jvm.getterSignature
import kotlin.metadata.jvm.setterSignature
import kotlin.metadata.jvm.signature
import kotlin.metadata.visibility
import org.jetbrains.kotlin.load.java.JvmAnnotationNames
import org.jetbrains.kotlin.metadata.ProtoBuf
import org.jetbrains.kotlin.metadata.deserialization.Flags
import org.jetbrains.kotlin.metadata.deserialization.NameResolver
import org.jetbrains.kotlin.metadata.deserialization.TypeTable
import org.jetbrains.kotlin.metadata.jvm.JvmProtoBuf
import org.jetbrains.kotlin.metadata.jvm.deserialization.JvmNameResolver
import org.jetbrains.kotlin.metadata.jvm.deserialization.JvmProtoBufUtil
import org.jetbrains.kotlin.metadata.jvm.serialization.JvmStringTable
import org.jetbrains.kotlin.protobuf.MessageLite
import org.jetbrains.org.objectweb.asm.AnnotationVisitor
import org.jetbrains.org.objectweb.asm.ClassReader
import org.jetbrains.org.objectweb.asm.ClassVisitor
import org.jetbrains.org.objectweb.asm.ClassWriter
import org.jetbrains.org.objectweb.asm.FieldVisitor
import org.jetbrains.org.objectweb.asm.MethodVisitor
import org.jetbrains.org.objectweb.asm.Opcodes
import org.jetbrains.org.objectweb.asm.Type
import org.jetbrains.org.objectweb.asm.tree.AnnotationNode
import org.jetbrains.org.objectweb.asm.tree.ClassNode
import org.jetbrains.org.objectweb.asm.tree.FieldNode
import org.jetbrains.org.objectweb.asm.tree.InsnList
import org.jetbrains.org.objectweb.asm.tree.InsnNode
import org.jetbrains.org.objectweb.asm.tree.LineNumberNode
import org.jetbrains.org.objectweb.asm.tree.MethodNode

/** Transforms class file bytecode. Returns null if no transformation was needed. */
interface BytecodeTransformer {
  fun transform(bytes: ByteArray): ByteArray?
}

/**
 * Removes the private method that [InlineBodyStage] adds to a class so that the backend numbers the
 * class's `$WhenMappings` tables and cases as the full compile does. The method only replays that
 * order; the full compile has no such method.
 */
class WhenMappingsOrderMethodRemover : BytecodeTransformer {
  private val name = WHEN_MAPPINGS_ORDER_METHOD.toByteArray(Charsets.UTF_8)

  override fun transform(bytes: ByteArray): ByteArray? {
    // The name is in the constant pool of every class that has the method.
    if (!containsBytes(bytes, name)) return null
    val node = ClassNode()
    ClassReader(bytes).accept(node, 0)
    if (!node.methods.removeIf { it.name == WHEN_MAPPINGS_ORDER_METHOD }) return null
    val writer = ClassWriter(0)
    node.accept(writer)
    return writer.toByteArray()
  }
}

/** Whether [needle] occurs in [haystack], scanned directly without copying [haystack]. */
internal fun containsBytes(haystack: ByteArray, needle: ByteArray): Boolean {
  val needleLen = needle.size
  if (needleLen == 0 || haystack.size < needleLen) return false
  val first = needle[0]
  val max = haystack.size - needleLen
  var i = 0
  while (i <= max) {
    if (haystack[i] != first) {
      i++
      continue
    }
    var j = 1
    while (j < needleLen && haystack[i + j] == needle[j]) {
      j++
    }
    if (j == needleLen) return true
    i++
  }
  return false
}

/**
 * Removes the private placeholder that [InlineBodyStage] adds before a kept inline function so that
 * the backend numbers its local classes and lifted functions after those of earlier same-named
 * bodies the source-only ABI does not keep, with the local functions the backend lifted out of it.
 * The full compile has neither.
 */
// The backend lifts a placeholder's local functions into methods named `<name>$<local name>` with
// the `$` of the local name replaced (`render$_kosabi_numbering1`).
private val LIFTED_NUMBERING_PLACEHOLDER_MARKER =
    "$" + NUMBERING_PLACEHOLDER_MARKER.replace('$', '_')

class NumberingPlaceholderRemover : BytecodeTransformer {
  private val marker = NUMBERING_PLACEHOLDER_MARKER.toByteArray(Charsets.UTF_8)

  override fun transform(bytes: ByteArray): ByteArray? {
    // The marker is in the constant pool of every class that has the placeholder: it names the
    // placeholder's parameter in its LocalVariableTable.
    if (!containsBytes(bytes, marker)) return null
    val node = ClassNode()
    ClassReader(bytes).accept(node, 0)
    val removed =
        node.methods.removeIf {
          it.access and Opcodes.ACC_PRIVATE != 0 &&
              (it.name.contains(NUMBERING_PLACEHOLDER_MARKER) ||
                  it.name.contains(LIFTED_NUMBERING_PLACEHOLDER_MARKER) ||
                  (NUMBERING_PLACEHOLDER_DESCRIPTOR.matches(it.desc) &&
                      it.localVariables.orEmpty().any { variable ->
                        variable.name == NUMBERING_PLACEHOLDER_MARKER
                      }))
        }
    if (!removed) return null
    val writer = ClassWriter(0)
    node.accept(writer)
    return writer.toByteArray()
  }
}

/**
 * Strips @Throws annotations from bytecode.
 *
 * K2 JVM backend writes @Throws to both the method's throws clause AND to
 * RuntimeInvisibleAnnotations, while K1 only writes the throws clause. Safe Kotlin plugin reads
 *
 * @Throws from RuntimeInvisibleAnnotations and complains even when exceptions are properly caught.
 *   We strip @Throws from annotations while keeping the throws clause intact.
 */
class ThrowsAnnotationStripper : BytecodeTransformer {
  override fun transform(bytes: ByteArray): ByteArray? {
    // An annotation's descriptor is in the constant pool of every class that it annotates.
    if (THROWS_DESCRIPTORS.none { containsBytes(bytes, it) }) return null
    val reader = ClassReader(bytes)
    val writer = ClassWriter(0) // Don't compute frames/maxs, just copy

    var found = false
    val visitor =
        object : ClassVisitor(Opcodes.ASM9, writer) {
          // Filter class-level annotations
          override fun visitAnnotation(
              descriptor: String,
              visible: Boolean,
          ): AnnotationVisitor? {
            return if (isThrowsAnnotation(descriptor)) {
              found = true
              null // Skip @Throws annotation
            } else {
              super.visitAnnotation(descriptor, visible)
            }
          }

          // Filter method-level annotations
          override fun visitMethod(
              access: Int,
              name: String,
              descriptor: String,
              signature: String?,
              exceptions: Array<out String>?,
          ): MethodVisitor? {
            val methodVisitor = super.visitMethod(access, name, descriptor, signature, exceptions)
            return if (methodVisitor != null) {
              object : MethodVisitor(Opcodes.ASM9, methodVisitor) {
                override fun visitAnnotation(
                    desc: String,
                    visible: Boolean,
                ): AnnotationVisitor? {
                  return if (isThrowsAnnotation(desc)) {
                    found = true
                    null // Skip @Throws annotation
                  } else {
                    super.visitAnnotation(desc, visible)
                  }
                }
              }
            } else {
              null
            }
          }

          // Filter field-level annotations
          override fun visitField(
              access: Int,
              name: String,
              descriptor: String,
              signature: String?,
              value: Any?,
          ): FieldVisitor? {
            val fieldVisitor = super.visitField(access, name, descriptor, signature, value)
            return if (fieldVisitor != null) {
              object : FieldVisitor(Opcodes.ASM9, fieldVisitor) {
                override fun visitAnnotation(
                    desc: String,
                    visible: Boolean,
                ): AnnotationVisitor? {
                  return if (isThrowsAnnotation(desc)) {
                    found = true
                    null // Skip @Throws annotation
                  } else {
                    super.visitAnnotation(desc, visible)
                  }
                }
              }
            } else {
              null
            }
          }

          private fun isThrowsAnnotation(descriptor: String): Boolean {
            return descriptor == "Lkotlin/jvm/Throws;" || descriptor == "Lkotlin/Throws;"
          }
        }

    reader.accept(visitor, 0)
    return if (found) writer.toByteArray() else null
  }

  private companion object {
    val THROWS_DESCRIPTORS =
        listOf("Lkotlin/jvm/Throws;", "Lkotlin/Throws;").map { it.toByteArray(Charsets.UTF_8) }
  }
}

/**
 * Fails the protobuf-level stripping of [PrivateMetadataStripper] for the named classes (internal
 * names, separated by commas), so tests can reach what a failed stripping does.
 */
const val CONTRACT_METADATA_INJECTED_FAILURES_PROPERTY = "kosabi.abi.contractMetadata.injectFailure"

/**
 * Fails the compiler's protobuf read of the metadata in [PrivateMetadataStripper] for the named
 * classes (internal names, separated by commas), so tests can reach what a failed read does.
 */
const val CONTRACT_METADATA_INJECTED_READ_FAILURES_PROPERTY =
    "kosabi.abi.contractMetadata.injectReadFailure"

private fun isInjectedFailure(property: String, className: String): Boolean =
    System.getProperty(property)?.split(',')?.any { it.trim() == className } == true

/**
 * A class whose metadata [PrivateMetadataStripper] kept whole: one of its functions has a `holdsIn`
 * or "implies returns" contract clause, and stripping its private declarations at the protobuf
 * level failed with [detail].
 */
data class UnstrippedContractMetadata(val className: String, val detail: String)

/**
 * Strips private declarations from @Metadata annotation in bytecode.
 *
 * Private methods, properties, and constructors persist in Kotlin metadata (serialized into
 *
 * @Metadata annotation's d1/d2 arrays) even after being stripped from IR bytecode. This causes
 *   KSP2/DI processors to see private interface methods and fail with errors.
 *
 * This transformer:
 * 1. Reads the @Metadata annotation from each .class file
 * 2. Parses the metadata using kotlinx-metadata-jvm
 * 3. Filters out private functions, properties, and constructors
 * 4. Writes the modified metadata back to the class file
 */
class PrivateMetadataStripper : BytecodeTransformer {
  private val privateVisibilities =
      setOf(Visibility.PRIVATE, Visibility.PRIVATE_TO_THIS, Visibility.LOCAL)

  /**
   * The classes whose metadata [transform] kept whole, private declarations included, because its
   * protobuf-level stripping failed.
   */
  val unstrippedContractMetadata: MutableList<UnstrippedContractMetadata> = mutableListOf()

  override fun transform(bytes: ByteArray): ByteArray? = transform(bytes, {}, {})

  /**
   * As [transform]. Passes [onDeclarations] the declarations of the class when it has no private
   * declaration (this then returns null), and otherwise [onMetadata] the metadata of the class that
   * this returns (the input class when this returns null), when this read it.
   */
  fun transform(
      bytes: ByteArray,
      onDeclarations: (MetadataDeclarations) -> Unit,
      onMetadata: (KotlinClassMetadata) -> Unit,
  ): ByteArray? {
    val reader = ClassReader(bytes)

    // First pass: collect metadata annotation values
    var metadataKind: Int? = null
    var metadataVersion: IntArray? = null
    var data1: Array<String>? = null
    var data2: Array<String>? = null
    var extraString: String? = null
    var packageName: String? = null
    var extraInt: Int? = null

    reader.accept(
        object : ClassVisitor(Opcodes.ASM9) {
          override fun visitAnnotation(
              descriptor: String,
              visible: Boolean,
          ): AnnotationVisitor? {
            if (descriptor == "Lkotlin/Metadata;") {
              return object : AnnotationVisitor(Opcodes.ASM9) {
                override fun visit(name: String?, value: Any?) {
                  when (name) {
                    "k" -> metadataKind = value as? Int
                    "mv" -> metadataVersion = value as? IntArray
                    "xs" -> extraString = value as? String
                    "pn" -> packageName = value as? String
                    "xi" -> extraInt = value as? Int
                  }
                }

                override fun visitArray(name: String?): AnnotationVisitor {
                  return object : AnnotationVisitor(Opcodes.ASM9) {
                    private val list = mutableListOf<String>()

                    override fun visit(name: String?, value: Any?) {
                      if (value is String) {
                        list.add(value)
                      }
                    }

                    override fun visitEnd() {
                      when (name) {
                        "d1" -> data1 = list.toTypedArray()
                        "d2" -> data2 = list.toTypedArray()
                      }
                    }
                  }
                }
              }
            }
            return null
          }
        },
        ClassReader.SKIP_CODE or ClassReader.SKIP_DEBUG or ClassReader.SKIP_FRAMES,
    )

    // Only the metadata of a class with a private declaration changes, and only that needs
    // kotlin-metadata-jvm to rewrite it.
    val declarations = MetadataDeclarations.read(metadataKind, metadataVersion, data1, data2)
    if (declarations != null && !declarations.hasPrivateDeclarations) {
      onDeclarations(declarations)
      return null
    }

    // If no metadata annotation found, skip this file
    if (metadataKind == null || data1 == null || data2 == null) {
      return null
    }

    // Parse the metadata
    val header = Metadata(
        kind = metadataKind!!,
        metadataVersion = metadataVersion ?: intArrayOf(),
        data1 = data1!!,
        data2 = data2!!,
        extraString = extraString ?: "",
        packageName = packageName ?: "",
        extraInt = extraInt ?: 0,
    )

    val metadata =
        try {
          KotlinClassMetadata.readStrict(header)
        } catch (e: Exception) {
          return null
        }

    // When the protobuf-level stripping fails, the metadata may have a `holdsIn` clause that the
    // kotlin-metadata-jvm path below would drop, so the class keeps its metadata whole instead.
    val withContracts: Pair<Metadata, KotlinClassMetadata>?
    try {
      withContracts =
          stripWithContracts(header, reader.className)?.let {
            it to if (it === header) metadata else KotlinClassMetadata.readStrict(it)
          }
    } catch (e: Exception) {
      unstrippedContractMetadata += UnstrippedContractMetadata(reader.className, e.toString())
      onMetadata(metadata)
      return null
    }
    if (withContracts != null) {
      val (newHeader, newMetadata) = withContracts
      onMetadata(newMetadata)
      return if (newHeader === header) null else rewrite(reader, newHeader)
    }

    // Filter private declarations based on metadata type
    var modified = false
    when (metadata) {
      is KotlinClassMetadata.Class -> {
        val kmClass = metadata.kmClass
        val functionsRemoved = kmClass.functions.removeAll { it.visibility in privateVisibilities }
        val propertiesRemoved =
            kmClass.properties.removeAll { it.visibility in privateVisibilities }
        val constructorsRemoved =
            kmClass.constructors.removeAll { it.visibility in privateVisibilities }
        // Note: Private supertype stripping is done at the FIR level in
        // stripPrivateSupertypesFromFirMetadataSources() which has access to actual
        // visibility info. The bytecode post-processing approach was too aggressive
        // as it couldn't distinguish between private classes from the same target
        // vs. dependencies from the same package.
        modified = functionsRemoved || propertiesRemoved || constructorsRemoved
      }
      is KotlinClassMetadata.FileFacade -> {
        val kmPackage = metadata.kmPackage
        val functionsRemoved =
            kmPackage.functions.removeAll { it.visibility in privateVisibilities }
        val propertiesRemoved =
            kmPackage.properties.removeAll { it.visibility in privateVisibilities }
        modified = functionsRemoved || propertiesRemoved
      }
      is KotlinClassMetadata.MultiFileClassPart -> {
        val kmPackage = metadata.kmPackage
        val functionsRemoved =
            kmPackage.functions.removeAll { it.visibility in privateVisibilities }
        val propertiesRemoved =
            kmPackage.properties.removeAll { it.visibility in privateVisibilities }
        modified = functionsRemoved || propertiesRemoved
      }
      else -> {
        // SyntheticClass, MultiFileClassFacade, Unknown - no declarations to filter
      }
    }

    // If nothing was modified, skip rewriting the class file
    if (!modified) {
      onMetadata(metadata)
      return null
    }

    // Write the modified metadata back
    val newHeader =
        try {
          metadata.write()
        } catch (e: Exception) {
          return null
        }

    return rewrite(reader, newHeader).also { onMetadata(metadata) }
  }

  /**
   * The metadata in [header] without its private declarations, stripped at the protobuf level, when
   * one of its non-private functions has a contract clause with a condition kind
   * ([hasConditionalContract]): [header] itself when it declares nothing private, and null when no
   * such function has such a clause, or when [readConditionalContractData] cannot tell.
   * kotlin-metadata-jvm does not model a `holdsIn` clause (`condition.holdsIn(block)`, an effect
   * with a condition kind in the protobuf): writing its model back drops the clause, and a consumer
   * compiled against the ABI loses the smart cast it gives (`runIf(x != null) { x.length }`). The
   * compiler's own protobuf classes read and write every field, and the string table is kept whole,
   * so the rest of the metadata is the full compile's.
   */
  private fun stripWithContracts(header: Metadata, className: String): Metadata? {
    val (resolver, proto) = readConditionalContractData(header, className) ?: return null
    val message: MessageLite =
        when (proto) {
          is ProtoBuf.Class -> {
            val functions = proto.functionList.filterNot { isPrivate(it.flags) }
            val properties = proto.propertyList.filterNot { isPrivate(it.flags) }
            val constructors = proto.constructorList.filterNot { isPrivate(it.flags) }
            if (
                functions.size == proto.functionCount &&
                    properties.size == proto.propertyCount &&
                    constructors.size == proto.constructorCount
            ) {
              return header
            }
            proto
                .toBuilder()
                .clearFunction()
                .addAllFunction(functions)
                .clearProperty()
                .addAllProperty(properties)
                .clearConstructor()
                .addAllConstructor(constructors)
                .build()
          }
          is ProtoBuf.Package -> {
            val functions = proto.functionList.filterNot { isPrivate(it.flags) }
            val properties = proto.propertyList.filterNot { isPrivate(it.flags) }
            if (functions.size == proto.functionCount && properties.size == proto.propertyCount) {
              return header
            }
            proto
                .toBuilder()
                .clearFunction()
                .addAllFunction(functions)
                .clearProperty()
                .addAllProperty(properties)
                .build()
          }
          else -> return null
        }
    check(!isInjectedFailure(CONTRACT_METADATA_INJECTED_FAILURES_PROPERTY, className)) {
      "injected failure for `$className`"
    }
    val strings = JvmStringTable(resolver)
    val newData1 = JvmProtoBufUtil.writeData(message, strings)
    return Metadata(
        kind = header.kind,
        metadataVersion = header.metadataVersion,
        data1 = newData1,
        data2 = strings.strings.toTypedArray(),
        extraString = header.extraString,
        packageName = header.packageName,
        extraInt = header.extraInt,
    )
  }

  /**
   * [header]'s metadata as read by the compiler's protobuf classes, when one of its non-private
   * functions has a contract clause with a condition kind ([hasConditionalContract]). Null when
   * none has, and when the read fails: such metadata is not known to have such a clause, so it
   * takes the kotlin-metadata-jvm path, which already read it, as before. A `holdsIn` clause on a
   * private function goes with the function, so it does not count.
   */
  private fun readConditionalContractData(
      header: Metadata,
      className: String,
  ): Pair<JvmNameResolver, MessageLite>? {
    val data: Triple<JvmNameResolver, MessageLite, List<ProtoBuf.Function>> =
        try {
          check(!isInjectedFailure(CONTRACT_METADATA_INJECTED_READ_FAILURES_PROPERTY, className)) {
            "injected read failure for `$className`"
          }
          when (header.kind) {
            CLASS_KIND ->
                JvmProtoBufUtil.readClassDataFrom(header.data1, header.data2).let { (r, p) ->
                  Triple(r, p, p.functionList)
                }
            FILE_FACADE_KIND,
            MULTI_FILE_CLASS_PART_KIND ->
                JvmProtoBufUtil.readPackageDataFrom(header.data1, header.data2).let { (r, p) ->
                  Triple(r, p, p.functionList)
                }
            else -> return null
          }
        } catch (e: Exception) {
          return null
        }
    val (resolver, proto, functions) = data
    return if (functions.any { !isPrivate(it.flags) && hasConditionalContract(it) }) {
      resolver to proto
    } else {
      null
    }
  }

  /**
   * Whether [function]'s contract has a clause with a condition kind (`holdsIn`, or "implies
   * returns"), which kotlin-metadata-jvm does not model.
   */
  private fun hasConditionalContract(function: ProtoBuf.Function): Boolean =
      function.hasContract() &&
          function.contract.effectList.any {
            it.hasConditionKind() &&
                it.conditionKind != ProtoBuf.Effect.EffectConditionKind.CONCLUSION_CONDITION
          }

  private fun isPrivate(flags: Int): Boolean =
      when (Flags.VISIBILITY.get(flags)) {
        ProtoBuf.Visibility.PRIVATE,
        ProtoBuf.Visibility.PRIVATE_TO_THIS,
        ProtoBuf.Visibility.LOCAL -> true
        else -> false
      }

  /** [reader]'s class with the `kotlin.Metadata` of [newHeader]. */
  private fun rewrite(reader: ClassReader, newHeader: Metadata): ByteArray {
    val writer = ClassWriter(0)
    val visitor =
        object : ClassVisitor(Opcodes.ASM9, writer) {
          override fun visitAnnotation(
              descriptor: String,
              visible: Boolean,
          ): AnnotationVisitor? {
            return if (descriptor == "Lkotlin/Metadata;") {
              // Replace with new metadata
              val av = super.visitAnnotation(descriptor, visible)
              av?.visit("k", newHeader.kind)
              av?.visit("mv", newHeader.metadataVersion)
              av?.visitArray("d1")?.apply {
                newHeader.data1.forEach { visit(null, it) }
                visitEnd()
              }
              av?.visitArray("d2")?.apply {
                newHeader.data2.forEach { visit(null, it) }
                visitEnd()
              }
              if (newHeader.extraString.isNotEmpty()) {
                av?.visit("xs", newHeader.extraString)
              }
              if (newHeader.packageName.isNotEmpty()) {
                av?.visit("pn", newHeader.packageName)
              }
              av?.visit("xi", newHeader.extraInt)
              // Return null to skip the original annotation values
              object : AnnotationVisitor(Opcodes.ASM9) {
                override fun visitEnd() {
                  av?.visitEnd()
                }
              }
            } else {
              super.visitAnnotation(descriptor, visible)
            }
          }
        }

    reader.accept(visitor, 0)
    return writer.toByteArray()
  }

  private companion object {
    const val CLASS_KIND = 1
    const val FILE_FACADE_KIND = 2
    const val MULTI_FILE_CLASS_PART_KIND = 5
  }
}

/**
 * Stubs the state-machine method of a suspend inline function as jvm-abi-gen does in a class ABI.
 *
 * kotlinc generates a suspend inline function twice: `name`, with a state machine, which runs only
 * for a call that is not inlined, and `name$$forInline`, which the inliner copies to each call
 * site. jvm-abi-gen keeps the twin and replaces the body of `name` with `aconst_null; athrow`.
 */
class SuspendInlineDispatchStubber : BytecodeTransformer {
  override fun transform(bytes: ByteArray): ByteArray? {
    // The name of every `$$forInline` twin is in the constant pool of its class.
    if (!containsBytes(bytes, FOR_INLINE_SUFFIX_BYTES)) return null
    val node = ClassNode()
    ClassReader(bytes).accept(node, 0)
    // The inliner copies local and anonymous classes (which have an EnclosingMethod attribute) to
    // each call site whole, so jvm-abi-gen leaves them unchanged.
    if (node.outerClass != null) {
      return null
    }
    val twins =
        node.methods
            .filter { it.name.endsWith(FOR_INLINE_SUFFIX) }
            .mapTo(HashSet()) { it.name.removeSuffix(FOR_INLINE_SUFFIX) + it.desc }
    if (twins.isEmpty()) {
      return null
    }
    var stubbed = false
    for (method in node.methods) {
      if (method.name + method.desc !in twins || method.instructions.size() == 0) {
        continue
      }
      val static = method.access and Opcodes.ACC_STATIC != 0
      method.instructions =
          InsnList().apply {
            add(InsnNode(Opcodes.ACONST_NULL))
            add(InsnNode(Opcodes.ATHROW))
          }
      method.tryCatchBlocks = mutableListOf()
      method.localVariables = null
      method.visibleLocalVariableAnnotations = null
      method.invisibleLocalVariableAnnotations = null
      method.maxStack = 1
      method.maxLocals = (Type.getArgumentsAndReturnSizes(method.desc) shr 2) - if (static) 1 else 0
      stubbed = true
    }
    if (!stubbed) {
      return null
    }
    val writer = ClassWriter(0)
    node.accept(writer)
    return writer.toByteArray()
  }

  private companion object {
    const val FOR_INLINE_SUFFIX = "\$\$forInline"
    val FOR_INLINE_SUFFIX_BYTES = FOR_INLINE_SUFFIX.toByteArray(Charsets.UTF_8)
  }
}

/**
 * A kept inline-body numbering donor to stub post-codegen, identified by the internal name of its
 * owner class and its JVM name and descriptor.
 */
data class DonorMethod(val owner: String, val name: String, val desc: String)

/**
 * Stubs the methods InlineBodyStage lowered real for their numbering side effect.
 *
 * A kept body behind a same-named donor numbers its local classes as in a full compile only when
 * the donor's inlined content lowers with it. The donor method itself must not ship: it is not a
 * kept inline body, so it is replaced with `aconst_null; athrow` exactly as a class ABI stubs a
 * non-ABI method. An empty donor set leaves every class unchanged.
 */
class NumberingDonorStubber : BytecodeTransformer {
  var donors: Set<DonorMethod> = emptySet()

  private val consumed = HashSet<DonorMethod>()

  /** Recorded donors no class file matched: their real bodies would ship silently. */
  fun unmatched(): Set<DonorMethod> = donors - consumed

  override fun transform(bytes: ByteArray): ByteArray? {
    if (donors.isEmpty()) {
      return null
    }
    val node = ClassNode()
    ClassReader(bytes).accept(node, 0)
    var stubbed = false
    for (method in node.methods) {
      if (DonorMethod(node.name, method.name, method.desc) !in donors) {
        continue
      }
      consumed += DonorMethod(node.name, method.name, method.desc)
      val static = method.access and Opcodes.ACC_STATIC != 0
      method.instructions =
          InsnList().apply {
            add(InsnNode(Opcodes.ACONST_NULL))
            add(InsnNode(Opcodes.ATHROW))
          }
      method.tryCatchBlocks = mutableListOf()
      method.localVariables = null
      method.visibleLocalVariableAnnotations = null
      method.invisibleLocalVariableAnnotations = null
      method.maxStack = 1
      method.maxLocals = (Type.getArgumentsAndReturnSizes(method.desc) shr 2) - if (static) 1 else 0
      stubbed = true
    }
    if (!stubbed) {
      return null
    }
    val writer = ClassWriter(0)
    node.accept(writer)
    return writer.toByteArray()
  }
}

/**
 * Strips LineNumberTable entries from the method bodies that no consumer inlines.
 *
 * Consumers read the method bodies of an ABI jar only to inline them. The line numbers of the other
 * bodies change whenever a line is added or removed above them, so keeping those numbers changes
 * the ABI jar on edits that keep the ABI, and every action that reads the jar runs again. A class
 * still changes on such an edit if it has a kept inline body below the edit, or a kept inline body
 * that inlines another function: its SourceDebugExtension records the line count of the file.
 *
 * Keeps the line numbers of inline functions and inline property accessors (matched by JVM name and
 * descriptor), of the `$default` and `$$forInline` methods of inline functions (matched by name),
 * and of all methods of local and anonymous classes: an inline function copies the classes it
 * declares to each call site. Leaves unchanged multi-file class facades, which carry copies of the
 * inline bodies of their parts, synthetic classes other than `$DefaultImpls`, and classes without
 * readable Kotlin metadata.
 */
class StubLineNumberStripper : BytecodeTransformer {
  override fun transform(bytes: ByteArray): ByteArray? = transform(bytes, metadata = null)

  /**
   * As [transform], with the Kotlin [metadata] of the class or its [declarations] when the caller
   * has already read either.
   */
  fun transform(
      bytes: ByteArray,
      metadata: KotlinClassMetadata?,
      declarations: MetadataDeclarations? = null,
  ): ByteArray? {
    // The attribute's name is in the constant pool of every class with a line number.
    if (!containsBytes(bytes, LINE_NUMBER_TABLE)) return null
    val node = ClassNode()
    ClassReader(bytes).accept(node, 0)
    // Only local and anonymous classes have an EnclosingMethod attribute.
    if (node.outerClass != null) {
      return null
    }
    val isKept = keptInlineMethodPredicate(node, metadata, declarations) ?: return null
    var stripped = false
    for (method in node.methods) {
      if (isKept(method.name, method.desc)) {
        continue
      }
      val instructions = method.instructions.iterator()
      while (instructions.hasNext()) {
        if (instructions.next() is LineNumberNode) {
          instructions.remove()
          stripped = true
        }
      }
    }
    if (!stripped) {
      return null
    }
    val writer = ClassWriter(0)
    node.accept(writer)
    return writer.toByteArray()
  }

  /**
   * Whether a method of [node], given by JVM name and descriptor, keeps its line numbers: an inline
   * function or accessor, or the `$default` or `$$forInline` method of one. Null leaves the class
   * unchanged.
   */
  internal fun keptInlineMethodPredicate(
      node: ClassNode,
      metadata: KotlinClassMetadata? = null,
      declarations: MetadataDeclarations? = null,
  ): ((String, String) -> Boolean)? {
    val inline =
        when {
          metadata != null -> inlineSignatures(node, metadata)
          declarations != null -> declarations.inlineSignatures(node.name)
          else -> inlineSignatures(node, readMetadata(node))
        } ?: return null
    val signatures = inline.mapTo(HashSet()) { it.name + it.descriptor }
    val names = inline.mapTo(HashSet()) { it.name }
    return { name, descriptor ->
      name + descriptor in signatures ||
          VARIANT_SUFFIXES.any { name.endsWith(it) && name.removeSuffix(it) in names }
    }
  }

  /** The inline functions and accessors of [node], or null to leave the class unchanged. */
  private fun inlineSignatures(
      node: ClassNode,
      metadata: KotlinClassMetadata?,
  ): Set<JvmMethodSignature>? {
    val container: KmDeclarationContainer =
        when (metadata) {
          is KotlinClassMetadata.Class -> metadata.kmClass
          is KotlinClassMetadata.FileFacade -> metadata.kmPackage
          is KotlinClassMetadata.MultiFileClassPart -> metadata.kmPackage
          // An interface cannot declare a non-private inline function, so `$DefaultImpls` has no
          // body that a consumer inlines. The inliner copies other synthetic classes, such as
          // `$WhenMappings`, to the call site of an inline body that uses them.
          is KotlinClassMetadata.SyntheticClass ->
              return if (node.name.endsWith("\$DefaultImpls")) emptySet() else null
          else -> return null
        }
    val signatures = mutableSetOf<JvmMethodSignature>()
    for (function in container.functions) {
      if (function.isInline) {
        signatures += function.signature ?: return null
      }
    }
    // InlineBodyStage keeps no accessor body today, so these entries only keep stub lines.
    for (property in container.properties) {
      if (property.getter.isInline) {
        signatures += property.getterSignature ?: return null
      }
      if (property.setter?.isInline == true) {
        signatures += property.setterSignature ?: return null
      }
    }
    return signatures
  }

  private fun readMetadata(node: ClassNode): KotlinClassMetadata? {
    val annotation = node.kotlinMetadataAnnotation() ?: return null
    return try {
      KotlinClassMetadata.readLenient(kotlinMetadataOf(annotation))
    } catch (e: Exception) {
      null
    }
  }

  private companion object {
    val VARIANT_SUFFIXES = listOf("\$default", "\$\$forInline")
    val LINE_NUMBER_TABLE = "LineNumberTable".toByteArray(Charsets.UTF_8)
  }
}

/**
 * What [PrivateMetadataStripper] and [StubLineNumberStripper] read of the Kotlin metadata of a
 * class: whether a function, property or constructor is private, and the JVM signatures of the
 * inline functions and accessors.
 *
 * Reads them with the compiler's metadata classes. kotlinc loads a compiler plugin in a new class
 * loader for every compilation, so the plugin's kotlin-metadata-jvm runs cold in each one, while
 * the compiler's metadata classes have already read the classpath. The answers are those of
 * `KotlinClassMetadata.readLenient`, which reads the same protobuf messages; [read] returns null
 * where that throws.
 */
class MetadataDeclarations
private constructor(
    private val kind: Int,
    /** Whether a function, property or constructor is private, private to this, or local. */
    val hasPrivateDeclarations: Boolean,
    private val inlineSignatures: Set<JvmMethodSignature>?,
) {
  /**
   * The inline functions and accessors of the class named [internalName], as
   * [StubLineNumberStripper] reads them from `KotlinClassMetadata`: null to leave the class
   * unchanged.
   */
  fun inlineSignatures(internalName: String): Set<JvmMethodSignature>? =
      when (kind) {
        KotlinClassMetadata.CLASS_KIND,
        KotlinClassMetadata.FILE_FACADE_KIND,
        KotlinClassMetadata.MULTI_FILE_CLASS_PART_KIND -> inlineSignatures
        KotlinClassMetadata.SYNTHETIC_CLASS_KIND ->
            if (internalName.endsWith("\$DefaultImpls")) emptySet() else null
        else -> null
      }

  companion object {
    /** The declarations of the `kotlin.Metadata` with these arguments, or null if unreadable. */
    fun read(
        kind: Int?,
        metadataVersion: IntArray?,
        data1: Array<String>?,
        data2: Array<String>?,
    ): MetadataDeclarations? {
      if (kind == null || !isReadable(metadataVersion)) return null
      return try {
        when (kind) {
          KotlinClassMetadata.CLASS_KIND -> {
            if (data1.isNullOrEmpty()) return null
            val (strings, proto) = JvmProtoBufUtil.readClassDataFrom(data1, data2 ?: emptyArray())
            of(
                kind,
                strings,
                TypeTable(proto.typeTable),
                proto.functionList,
                proto.propertyList,
                proto.constructorList,
            )
          }
          KotlinClassMetadata.FILE_FACADE_KIND,
          KotlinClassMetadata.MULTI_FILE_CLASS_PART_KIND -> {
            if (data1.isNullOrEmpty()) return null
            val (strings, proto) = JvmProtoBufUtil.readPackageDataFrom(data1, data2 ?: emptyArray())
            of(
                kind,
                strings,
                TypeTable(proto.typeTable),
                proto.functionList,
                proto.propertyList,
                emptyList(),
            )
          }
          else -> MetadataDeclarations(kind, hasPrivateDeclarations = false, null)
        }
      } catch (e: Exception) {
        null
      }
    }

    // `readLenient` reads every version from 1.1.0, Kotlin 1.0's, on.
    private fun isReadable(version: IntArray?): Boolean {
      if (version == null || version.isEmpty()) return false
      val major = version[0]
      val minor = version.getOrElse(1) { -1 }
      val patch = version.getOrElse(2) { -1 }
      return major > 1 || (major == 1 && (minor > 1 || (minor == 1 && patch >= 0)))
    }

    private val privateVisibilities = setOf(
        ProtoBuf.Visibility.PRIVATE,
        ProtoBuf.Visibility.PRIVATE_TO_THIS,
        ProtoBuf.Visibility.LOCAL,
    )

    private fun isPrivate(flags: Int): Boolean = Flags.VISIBILITY.get(flags) in privateVisibilities

    private fun of(
        kind: Int,
        strings: NameResolver,
        types: TypeTable,
        functions: List<ProtoBuf.Function>,
        properties: List<ProtoBuf.Property>,
        constructors: List<ProtoBuf.Constructor>,
    ): MetadataDeclarations {
      val hasPrivateDeclarations =
          functions.any { isPrivate(it.flags) } ||
              properties.any { isPrivate(it.flags) } ||
              constructors.any { isPrivate(it.flags) }
      return MetadataDeclarations(
          kind,
          hasPrivateDeclarations,
          inlineSignatures(strings, types, functions, properties),
      )
    }

    // As `KmFunction.signature`, `KmProperty.getterSignature` and `setterSignature`, and the
    // `isInline` of a function and of an accessor, whose flags default to non-inline ones.
    private fun inlineSignatures(
        strings: NameResolver,
        types: TypeTable,
        functions: List<ProtoBuf.Function>,
        properties: List<ProtoBuf.Property>,
    ): Set<JvmMethodSignature>? {
      val signatures = mutableSetOf<JvmMethodSignature>()
      for (function in functions) {
        if (Flags.IS_INLINE.get(function.flags)) {
          val signature =
              JvmProtoBufUtil.getJvmMethodSignature(function, strings, types) ?: return null
          signatures += JvmMethodSignature(signature.name, signature.desc)
        }
      }
      for (property in properties) {
        val signature =
            if (property.hasExtension(JvmProtoBuf.propertySignature)) {
              property.getExtension(JvmProtoBuf.propertySignature)
            } else {
              null
            }
        if (property.hasGetterFlags() && Flags.IS_INLINE_ACCESSOR.get(property.getterFlags)) {
          if (signature == null || !signature.hasGetter()) return null
          signatures +=
              JvmMethodSignature(
                  strings.getString(signature.getter.name),
                  strings.getString(signature.getter.desc),
              )
        }
        if (
            Flags.HAS_SETTER.get(property.flags) &&
                property.hasSetterFlags() &&
                Flags.IS_INLINE_ACCESSOR.get(property.setterFlags)
        ) {
          if (signature == null || !signature.hasSetter()) return null
          signatures +=
              JvmMethodSignature(
                  strings.getString(signature.setter.name),
                  strings.getString(signature.setter.desc),
              )
        }
      }
      return signatures
    }
  }
}

/**
 * Sorts the members of a class as jvm-abi-gen sorts them in a class ABI when its own
 * `preserveDeclarationOrder` option is not set: fields and methods by name and then descriptor, and
 * the functions and properties of the Kotlin metadata by name and then JVM signature, a property's
 * getter signature standing for it.
 *
 * jvm-abi-gen sorts only the classes it strips. It copies annotation classes and the classes whose
 * metadata has the public ABI flag (classes an inline function copies to its call sites) unchanged,
 * and drops the other local and anonymous classes and `$WhenMappings` classes, so all of those keep
 * the order kotlinc generates.
 */
class JvmAbiGenMemberSorter : BytecodeTransformer {
  override fun transform(bytes: ByteArray): ByteArray? {
    val node = ClassNode()
    ClassReader(bytes).accept(node, 0)
    val metadataAnnotation = node.kotlinMetadataAnnotation()
    if (!isStrippedByJvmAbiGen(node, metadataAnnotation)) {
      return null
    }
    val fields = node.fields.sortedWith(compareBy(FieldNode::name, FieldNode::desc))
    val methods = node.methods.sortedWith(compareBy(MethodNode::name, MethodNode::desc))
    val metadata = metadataAnnotation?.let { sortedMetadata(it) }
    if (fields == node.fields && methods == node.methods && metadata == null) {
      return null
    }
    node.fields = fields
    node.methods = methods
    if (metadata != null) {
      metadataAnnotation.values = annotationValues(metadata)
    }
    val writer = ClassWriter(0)
    node.accept(writer)
    return writer.toByteArray()
  }

  private fun isStrippedByJvmAbiGen(node: ClassNode, metadata: AnnotationNode?): Boolean {
    // Only local and anonymous classes have an EnclosingMethod attribute.
    if (
        node.access and Opcodes.ACC_ANNOTATION != 0 ||
            node.outerClass != null ||
            node.name.endsWith("\$WhenMappings")
    ) {
      return false
    }
    val extraInt = metadata?.values?.chunked(2)?.firstOrNull { it[0] == "xi" }?.get(1) as Int?
    return extraInt == null || extraInt and JvmAnnotationNames.METADATA_PUBLIC_ABI_FLAG == 0
  }

  /**
   * The metadata of [annotation] with its functions and properties sorted, or null if they already
   * are or the metadata cannot be rewritten.
   */
  private fun sortedMetadata(annotation: AnnotationNode): kotlin.Metadata? {
    val metadata =
        try {
          KotlinClassMetadata.readStrict(kotlinMetadataOf(annotation))
        } catch (e: Exception) {
          return null
        }
    val container: KmDeclarationContainer =
        when (metadata) {
          is KotlinClassMetadata.Class -> metadata.kmClass
          is KotlinClassMetadata.FileFacade -> metadata.kmPackage
          is KotlinClassMetadata.MultiFileClassPart -> metadata.kmPackage
          else -> return null
        }
    // The keys of `JvmAbiMetadataProcessor.removePrivateDeclarations`, including its "null" for a
    // missing signature.
    val functions =
        container.functions.sortedWith(compareBy(KmFunction::name, { it.signature.toString() }))
    val properties =
        container.properties.sortedWith(
            compareBy(KmProperty::name, { it.getterSignature.toString() }),
        )
    if (functions == container.functions && properties == container.properties) {
      return null
    }
    container.functions.clear()
    container.functions += functions
    container.properties.clear()
    container.properties += properties
    return try {
      metadata.write()
    } catch (e: Exception) {
      null
    }
  }

  /** The arguments of a `kotlin.Metadata` annotation for [header], omitting default values. */
  private fun annotationValues(header: kotlin.Metadata): List<Any> = buildList {
    add("k")
    add(header.kind)
    add("mv")
    add(header.metadataVersion.toList())
    if (header.data1.isNotEmpty()) {
      add("d1")
      add(header.data1.toList())
    }
    if (header.data2.isNotEmpty()) {
      add("d2")
      add(header.data2.toList())
    }
    if (header.extraString.isNotEmpty()) {
      add("xs")
      add(header.extraString)
    }
    if (header.packageName.isNotEmpty()) {
      add("pn")
      add(header.packageName)
    }
    if (header.extraInt != 0) {
      add("xi")
      add(header.extraInt)
    }
  }
}

private fun ClassNode.kotlinMetadataAnnotation(): AnnotationNode? =
    visibleAnnotations?.firstOrNull {
      it.desc == "Lkotlin/Metadata;"
    }

/**
 * The `kotlin.Metadata` that [annotation] holds. ASM lists annotation arguments as alternating
 * names and values. kotlinc omits an argument that has its default value (`d1` and `d2` in
 * `$DefaultImpls`), and this factory, unlike the `kotlin.Metadata` constructor, takes null for it.
 */
private fun kotlinMetadataOf(annotation: AnnotationNode): kotlin.Metadata {
  val values = annotation.values.orEmpty().chunked(2).associate { it[0] as String to it[1] }
  return kotlin.metadata.jvm.Metadata(
      values["k"] as Int?,
      (values["mv"] as List<*>?)?.map { it as Int }?.toIntArray(),
      (values["d1"] as List<*>?)?.map { it as String }?.toTypedArray(),
      (values["d2"] as List<*>?)?.map { it as String }?.toTypedArray(),
      values["xs"] as String?,
      values["pn"] as String?,
      values["xi"] as Int?,
  )
}
