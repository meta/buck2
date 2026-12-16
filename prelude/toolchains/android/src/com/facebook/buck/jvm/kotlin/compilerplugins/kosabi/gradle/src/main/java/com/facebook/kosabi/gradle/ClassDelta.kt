/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle

import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.io.IOException
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.ArrayDeque
import java.util.ArrayList
import java.util.Collections
import java.util.HashMap
import java.util.HashSet
import java.util.HexFormat
import java.util.LinkedHashMap
import java.util.zip.ZipFile

/**
 * What changed between two versions of a sibling's ABI jar, as the names a dependent's sources
 * would have to mention for the change to reach the dependent's ABI.
 *
 * For each class that was added, removed or changed: its simple names; the names of its added,
 * removed or changed fields and methods (a JVM accessor also gives its property name; synthetic
 * suffixes after `$` or `-` are cut off); and the names of the Kotlin declarations whose metadata
 * changed ([KotlinDecls]), which covers what the JVM members do not show (operator and visibility
 * flags, contracts, typealias expansions). The simple names of every class in the given jars that
 * extends a changed class, directly or not, are added too.
 *
 * Class files are compared with constant pool references resolved, so a reordered pool is not a
 * change.
 */
internal object ClassDelta {
  /** A name with this prefix means no name check is sound: the dependent rebuilds. */
  internal const val REBUILD = "\u0000"

  data class ClassInfo(
      val name: String,
      val superName: String?,
      val interfaces: List<String>,
      val headerHash: ByteArray,
      val extrasHash: ByteArray,
      val local: Boolean,
      val members: Map<String, ByteArray>,
      val metadata: KotlinDecls.Raw?,
  )

  /** The changed names, or null when a jar or its metadata cannot be read. */
  @JvmStatic
  fun names(
      oldJar: Path,
      newJar: Path,
      currentProjectJars: List<Path>,
  ): Set<String>? {
    val before = read(oldJar)
    val after = read(newJar)
    if (before == null || after == null) return null
    val names = HashSet<String>()
    val changedClasses = HashSet<String>()
    val all = HashSet(before.keys)
    all.addAll(after.keys)
    for (cls in all) {
      val o = before[cls]
      val n = after[cls]
      val present = o != null && n != null
      val header = !present || !bytesEqual(o!!.headerHash, n!!.headerHash)
      val extras = present && !bytesEqual(o!!.extrasHash, n!!.extrasHash)
      val members = HashSet<String>()
      if (o != null && n != null) {
        val keys = HashSet(o.members.keys)
        keys.addAll(n.members.keys)
        for (m in keys) {
          if (!bytesEqual(o.members[m], n.members[m])) members.add(m)
        }
      } else {
        val existing = o ?: n!!
        members.addAll(existing.members.keys)
      }
      val om = o?.metadata
      val nm = n?.metadata
      val metadata = !sameMetadata(om, nm)
      if (!header && !extras && members.isEmpty() && !metadata) continue
      // A changed class: whoever names it, implements it or extends it may see the change (a
      // member added to an interface adds a delegating stub to every implementation, with
      // -jvm-default=disable or compatibility).
      changedClasses.add(cls)
      simpleNames(cls, names)
      if (present && header && !n!!.local) {
        // Supertypes, flags or type parameters: inferred types can change where nothing names
        // the class (a common supertype), so no name check is sound.
        names.add(REBUILD + "class header: " + cls)
      }
      for (m in members) memberName(m, cls, names)
      if (metadata) {
        val od = if (om == null) emptyMap() else KotlinDecls.of(om)
        val nd = if (nm == null) emptyMap() else KotlinDecls.of(nm)
        if (od == null || nd == null) return null
        val keys = HashSet(od.keys)
        keys.addAll(nd.keys)
        for (k in keys) {
          if (od[k] == nd[k]) continue
          val words = k.split(" ")
          val both = od.containsKey(k) && nd.containsKey(k)
          if (words[0] == "header" && present && !n!!.local) {
            names.add(REBUILD + "class metadata: " + cls)
          } else if (words[0] == "alias" && both) {
            // An expansion shows wherever an inferred type goes through the alias.
            names.add(REBUILD + "typealias: " + words[1])
          } else if (words[0] != "header" && words[0] != "ctor") {
            names.add(words[1])
          }
        }
      }
    }
    if (changedClasses.isEmpty()) return names
    // Subclasses, in the sibling jars, of what changed: their inherited members changed too.
    val subtypes = HashMap<String, MutableList<String>>()
    for (jar in currentProjectJars) {
      val classes = read(jar)
      if (classes == null) return null
      for (c in classes.values) {
        if (c.superName != null) {
          subtypes.getOrPut(c.superName) { ArrayList() }.add(c.name)
        }
        for (i in c.interfaces) subtypes.getOrPut(i) { ArrayList() }.add(c.name)
      }
    }
    val queue = ArrayDeque(changedClasses)
    val seen = HashSet(changedClasses)
    while (!queue.isEmpty()) {
      for (sub in subtypes.getOrDefault(queue.poll()!!, emptyList())) {
        if (seen.add(sub)) {
          simpleNames(sub, names)
          queue.add(sub)
        }
      }
    }
    return names
  }

  private fun sameMetadata(a: KotlinDecls.Raw?, b: KotlinDecls.Raw?): Boolean {
    if (a == null || b == null) return a === b
    return a.k == b.k &&
        a.mv.contentEquals(b.mv) &&
        a.d1.contentEquals(b.d1) &&
        a.d2.contentEquals(b.d2) &&
        a.xs == b.xs &&
        a.pn == b.pn &&
        a.xi == b.xi
  }

  /** `a/b/Outer$Inner` gives Outer and Inner. */
  private fun simpleNames(internalName: String, out: MutableSet<String>) {
    val simple = internalName.substring(internalName.lastIndexOf('/') + 1)
    for (part in simple.split("$")) {
      if (!part.isEmpty()) out.add(part)
    }
  }

  /** A member key is `kind name descriptor`. */
  private fun memberName(key: String, cls: String, out: MutableSet<String>) {
    val name = key.split(" ")[1]
    if (name == "<init>") {
      simpleNames(cls, out)
      return
    }
    if (name == "<clinit>") return
    val base = name.split('$', '-')[0]
    if (base.isEmpty()) return
    out.add(base)
    // A Java or JVM accessor is also a Kotlin property: getFoo and isFoo read as foo.
    for (prefix in arrayOf("get", "set", "is")) {
      if (
          base.length > prefix.length &&
              base.startsWith(prefix) &&
              Character.isUpperCase(base[prefix.length])
      ) {
        val prop = base.substring(prefix.length)
        out.add("${Character.toLowerCase(prop[0])}${prop.substring(1)}")
        out.add(prop)
      }
    }
  }

  private val CACHE: MutableMap<String, Map<String, ClassInfo>> =
      Collections.synchronizedMap(
          object : LinkedHashMap<String, Map<String, ClassInfo>>(64, 0.75f, true) {
            override fun removeEldestEntry(
                eldest: MutableMap.MutableEntry<String, Map<String, ClassInfo>>,
            ): Boolean {
              return size > 256
            }
          },
      )

  /**
   * Class name to class info for every class in the jar; null when it cannot be read. Cached by
   * content, so a jar and its snapshot copies are read once.
   */
  @JvmStatic
  fun read(jar: Path): Map<String, ClassInfo>? {
    val f = jar.toFile()
    val key: String
    try {
      val md = SignatureHash.sha256()
      md.update(Files.readAllBytes(jar))
      key = HexFormat.of().formatHex(md.digest())
    } catch (e: IOException) {
      return null
    }
    val cached = CACHE[key]
    if (cached != null) return cached
    val out = HashMap<String, ClassInfo>()
    try {
      ZipFile(f).use { zip ->
        for (e in Collections.list(zip.entries())) {
          if (!e.name.endsWith(".class")) continue
          zip.getInputStream(e).use { input ->
            val c = Parser(input.readAllBytes()).parse()
            out[c.name] = c
          }
        }
      }
    } catch (e: IOException) {
      return null
    } catch (e: RuntimeException) {
      return null
    }
    CACHE[key] = out
    return out
  }

  /** Reads one class file, hashing every part with constant pool references resolved. */
  internal class Parser(bytes: ByteArray) {
    private val input = DataInputStream(ByteArrayInputStream(bytes))
    private lateinit var tags: IntArray
    private lateinit var values: Array<Any?> // Utf8, Integer, Float, Long, Double
    private lateinit var refs: Array<IntArray> // indexes held by the other entry kinds
    private lateinit var resolved: Array<String?>
    private val extras = SignatureHash.sha256()
    private var local = false

    internal fun parse(): ClassInfo {
      if (input.readInt() != 0xCAFEBABE.toInt()) throw IOException("not a class file")
      input.readUnsignedShort()
      input.readUnsignedShort()
      readPool()
      val header = SignatureHash.sha256()
      val access = input.readUnsignedShort()
      val name = className(input.readUnsignedShort())
      val superIdx = input.readUnsignedShort()
      val superName = if (superIdx == 0) null else className(superIdx)
      val interfaces = ArrayList<String>()
      repeat(input.readUnsignedShort()) { interfaces.add(className(input.readUnsignedShort())) }
      update(header, "$access|$name|$superName|$interfaces")
      val members = HashMap<String, ByteArray>()
      for (kind in arrayOf("field", "method")) {
        repeat(input.readUnsignedShort()) {
          val macc = input.readUnsignedShort()
          val mname = utf8(input.readUnsignedShort())
          val desc = utf8(input.readUnsignedShort())
          val md = SignatureHash.sha256()
          update(md, macc.toString())
          attributes(input, md, null)
          members["$kind $mname $desc"] = md.digest()
        }
      }
      val meta = HashMap<String, Any?>()
      attributes(input, header, meta)
      var raw: KotlinDecls.Raw? = null
      if (meta.containsKey("d1") || meta.containsKey("k")) {
        raw =
            KotlinDecls.Raw(
                meta["k"] as Int?,
                ints(meta["mv"]),
                strings(meta["d1"]),
                strings(meta["d2"]),
                meta["xs"] as String?,
                meta["pn"] as String?,
                meta["xi"] as Int?,
            )
      }
      return ClassInfo(
          name,
          superName,
          interfaces,
          header.digest(),
          extras.digest(),
          local,
          members,
          raw,
      )
    }

    private fun readPool() {
      val count = input.readUnsignedShort()
      tags = IntArray(count)
      values = arrayOfNulls(count)
      refs = Array(count) { IntArray(0) }
      resolved = arrayOfNulls(count)
      var i = 1
      while (i < count) {
        val tag = input.readUnsignedByte()
        tags[i] = tag
        when (tag) {
          1 -> values[i] = input.readUTF()
          3 -> values[i] = input.readInt()
          4 -> values[i] = input.readFloat()
          5 -> {
            values[i] = input.readLong()
            i++
          }
          6 -> {
            values[i] = input.readDouble()
            i++
          }
          7,
          8,
          16,
          19,
          20 -> refs[i] = intArrayOf(input.readUnsignedShort())
          9,
          10,
          11,
          12,
          17,
          18 -> refs[i] = intArrayOf(input.readUnsignedShort(), input.readUnsignedShort())
          15 -> refs[i] = intArrayOf(input.readUnsignedByte(), input.readUnsignedShort())
          else -> throw IOException("bad constant pool tag $tag")
        }
        i++
      }
    }

    /** A pool entry as text, independent of where in the pool it and its parts sit. */
    private fun resolve(i: Int): String {
      if (i <= 0 || i >= tags.size) return "#$i"
      if (resolved[i] != null) return resolved[i]!!
      val s =
          when (tags[i]) {
            1 -> "U:" + values[i]
            3,
            4,
            5,
            6 -> "N" + tags[i] + ":" + values[i]
            7 -> "C:" + utf8(refs[i][0])
            8 -> "S:" + utf8(refs[i][0])
            16 -> "T:" + utf8(refs[i][0])
            19,
            20 -> "M" + tags[i] + ":" + utf8(refs[i][0])
            9,
            10,
            11 -> "R" + tags[i] + ":" + resolve(refs[i][0]) + "." + resolve(refs[i][1])
            12 -> utf8(refs[i][0]) + ":" + utf8(refs[i][1])
            // Bootstrap method indexes point into this class's own table, hashed with it.
            17,
            18 -> "D" + tags[i] + ":" + refs[i][0] + ":" + resolve(refs[i][1])
            15 -> "H" + refs[i][0] + ":" + resolve(refs[i][1])
            else -> "?"
          }
      resolved[i] = s
      return s
    }

    private fun utf8(i: Int): String {
      return values[i] as String
    }

    private fun className(i: Int): String {
      return utf8(refs[i][0])
    }

    private fun attributes(
        input: DataInputStream,
        md: MessageDigest,
        meta: MutableMap<String, Any?>?,
    ) {
      repeat(input.readUnsignedShort()) {
        val attr = utf8(input.readUnsignedShort())
        val body = input.readNBytes(input.readInt())
        val a = DataInputStream(ByteArrayInputStream(body))
        if (meta != null && (attr == "SourceDebugExtension" || attr == "InnerClasses")) {
          // Line mappings of inlined code and the nested class table: they change with any
          // inline body or local class, which the members and the classes themselves show.
          update(extras, attr)
          extras.update(body)
          return@repeat
        }
        if (meta != null && attr == "EnclosingMethod") local = true
        update(md, attr)
        val m = md
        when (attr) {
          "RuntimeVisibleAnnotations",
          "RuntimeInvisibleAnnotations" -> {
            repeat(a.readUnsignedShort()) { annotation(a, m, meta) }
          }
          "RuntimeVisibleParameterAnnotations",
          "RuntimeInvisibleParameterAnnotations" -> {
            repeat(a.readUnsignedByte()) {
              update(m, "param")
              repeat(a.readUnsignedShort()) { annotation(a, m, null) }
            }
          }
          "AnnotationDefault" -> value(a, m, null)
          "Signature",
          "ConstantValue",
          "SourceFile",
          "NestHost" -> update(m, resolve(a.readUnsignedShort()))
          "Exceptions",
          "NestMembers",
          "PermittedSubclasses" -> {
            repeat(a.readUnsignedShort()) { update(m, resolve(a.readUnsignedShort())) }
          }
          "InnerClasses" -> {
            repeat(a.readUnsignedShort()) {
              update(
                  m,
                  resolve(a.readUnsignedShort()) +
                      "|" +
                      resolve(a.readUnsignedShort()) +
                      "|" +
                      resolve(a.readUnsignedShort()) +
                      "|" +
                      a.readUnsignedShort(),
              )
            }
          }
          "EnclosingMethod" ->
              update(m, resolve(a.readUnsignedShort()) + "|" + resolve(a.readUnsignedShort()))
          "MethodParameters" -> {
            repeat(a.readUnsignedByte()) {
              update(m, resolve(a.readUnsignedShort()) + "|" + a.readUnsignedShort())
            }
          }
          "BootstrapMethods" -> {
            repeat(a.readUnsignedShort()) {
              update(m, resolve(a.readUnsignedShort()))
              repeat(a.readUnsignedShort()) { update(m, resolve(a.readUnsignedShort())) }
            }
          }
          "Code" -> code(a, m)
          else -> m.update(body)
        }
      }
    }

    private fun code(a: DataInputStream, md: MessageDigest) {
      update(md, a.readUnsignedShort().toString() + "|" + a.readUnsignedShort())
      val code = a.readNBytes(a.readInt())
      instructions(code, md)
      repeat(a.readUnsignedShort()) {
        update(
            md,
            a.readUnsignedShort().toString() +
                "|" +
                a.readUnsignedShort() +
                "|" +
                a.readUnsignedShort() +
                "|" +
                resolve(a.readUnsignedShort()),
        )
      }
      repeat(a.readUnsignedShort()) {
        val attr = utf8(a.readUnsignedShort())
        val body = a.readNBytes(a.readInt())
        when (attr) {
          "StackMapTable" -> {} // derived from the code
          "LocalVariableTable",
          "LocalVariableTypeTable" -> {
            update(md, attr)
            val b = DataInputStream(ByteArrayInputStream(body))
            repeat(b.readUnsignedShort()) {
              update(
                  md,
                  b.readUnsignedShort().toString() +
                      "|" +
                      b.readUnsignedShort() +
                      "|" +
                      resolve(b.readUnsignedShort()) +
                      "|" +
                      resolve(b.readUnsignedShort()) +
                      "|" +
                      b.readUnsignedShort(),
              )
            }
          }
          else -> {
            update(md, attr)
            md.update(body)
          }
        }
      }
    }

    /** Opcodes and operands, with pool operands resolved. */
    private fun instructions(c: ByteArray, md: MessageDigest) {
      var pc = 0
      val sb = StringBuilder()
      while (pc < c.size) {
        val op = c[pc].toInt() and 0xff
        sb.append(op).append(' ')
        when (op) {
          0x12 -> { // ldc
            sb.append(resolve(c[pc + 1].toInt() and 0xff))
            pc += 2
          }
          0x13,
          0x14,
          0xb2,
          0xb3,
          0xb4,
          0xb5,
          0xb6,
          0xb7,
          0xb8,
          0xbb,
          0xbd,
          0xc0,
          0xc1 -> {
            sb.append(resolve(u2(c, pc + 1)))
            pc += 3
          }
          0xb9 -> { // invokeinterface
            sb.append(resolve(u2(c, pc + 1))).append(' ').append(c[pc + 3].toInt())
            pc += 5
          }
          0xba -> { // invokedynamic
            sb.append(resolve(u2(c, pc + 1)))
            pc += 5
          }
          0xc5 -> { // multianewarray
            sb.append(resolve(u2(c, pc + 1))).append(' ').append(c[pc + 3].toInt())
            pc += 4
          }
          0xaa -> { // tableswitch
            val p = (pc + 4) and 3.inv()
            val lo = s4(c, p + 4)
            val hi = s4(c, p + 8)
            val end = p + 12 + (hi - lo + 1) * 4
            for (k in pc + 1 until end) sb.append(c[k].toInt()).append(',')
            pc = end
          }
          0xab -> { // lookupswitch
            val p = (pc + 4) and 3.inv()
            val npairs = s4(c, p + 4)
            val end = p + 8 + npairs * 8
            for (k in pc + 1 until end) sb.append(c[k].toInt()).append(',')
            pc = end
          }
          0xc4 -> { // wide
            val len = if ((c[pc + 1].toInt() and 0xff) == 0x84) 6 else 4
            for (k in pc + 1 until pc + len) sb.append(c[k].toInt()).append(',')
            pc += len
          }
          else -> {
            val len = LENGTHS[op]
            for (k in pc + 1 until pc + len) sb.append(c[k].toInt()).append(',')
            pc += Math.max(len, 1)
          }
        }
        sb.append(';')
      }
      update(md, sb.toString())
    }

    private fun annotation(
        a: DataInputStream,
        md: MessageDigest,
        meta: MutableMap<String, Any?>?,
    ) {
      val type = utf8(a.readUnsignedShort())
      val isMetadata = meta != null && type == "Lkotlin/Metadata;"
      var m = md
      if (meta != null && type == "Lkotlin/jvm/internal/SourceDebugExtension;") m = extras
      if (!isMetadata) update(m, "@$type")
      repeat(a.readUnsignedShort()) {
        val element = utf8(a.readUnsignedShort())
        if (isMetadata) {
          val vals = ArrayList<Any?>()
          value(a, SignatureHash.sha256(), vals)
          meta!![element] =
              if (vals.size == 1 && element != "d1" && element != "d2" && element != "mv") {
                vals[0]
              } else {
                vals
              }
        } else {
          update(m, element)
          value(a, m, null)
        }
      }
    }

    private fun value(
        a: DataInputStream,
        md: MessageDigest,
        vals: MutableList<Any?>?,
    ) {
      val tag = a.readUnsignedByte()
      update(md, tag.toChar().toString())
      when (tag) {
        'B'.code,
        'C'.code,
        'D'.code,
        'F'.code,
        'I'.code,
        'J'.code,
        'S'.code,
        'Z'.code,
        's'.code,
        'c'.code -> {
          val idx = a.readUnsignedShort()
          update(md, resolve(idx))
          vals?.add(values[idx])
        }
        'e'.code -> {
          update(md, resolve(a.readUnsignedShort()))
          update(md, resolve(a.readUnsignedShort()))
        }
        '@'.code -> annotation(a, md, null)
        '['.code -> {
          repeat(a.readUnsignedShort()) { value(a, md, vals) }
        }
        else -> throw IOException("bad element value tag $tag")
      }
    }
  }

  private fun bytesEqual(a: ByteArray?, b: ByteArray?): Boolean {
    if (a == null || b == null) return a === b
    return a.contentEquals(b)
  }

  @Suppress("UNCHECKED_CAST")
  private fun strings(o: Any?): Array<String> {
    if (o == null) return emptyArray()
    val l = o as List<Any?>
    return l.map { it as String }.toTypedArray()
  }

  @Suppress("UNCHECKED_CAST")
  private fun ints(o: Any?): IntArray {
    if (o == null) return IntArray(0)
    val l = o as List<Any?>
    return l.map { it as Int }.toIntArray()
  }

  private fun u2(c: ByteArray, p: Int): Int {
    return ((c[p].toInt() and 0xff) shl 8) or (c[p + 1].toInt() and 0xff)
  }

  private fun s4(c: ByteArray, p: Int): Int {
    return ((c[p].toInt() and 0xff) shl 24) or
        ((c[p + 1].toInt() and 0xff) shl 16) or
        ((c[p + 2].toInt() and 0xff) shl 8) or
        (c[p + 3].toInt() and 0xff)
  }

  private fun update(md: MessageDigest, s: String) {
    md.update(s.toByteArray(StandardCharsets.UTF_8))
    md.update(0.toByte())
  }

  /** Instruction lengths in bytes, opcode included; the variable-length ones are handled apart. */
  private val LENGTHS =
      IntArray(256).apply {
        fill(1)
        for (op in
            intArrayOf(
                0x10,
                0x15,
                0x16,
                0x17,
                0x18,
                0x19,
                0x36,
                0x37,
                0x38,
                0x39,
                0x3a,
                0xa9,
                0xbc,
            )) {
          this[op] = 2
        }
        for (op in intArrayOf(0x11, 0x84, 0xc6, 0xc7)) this[op] = 3
        for (op in 0x99..0xa8) this[op] = 3 // if*, goto, jsr
        this[0xc8] = 5 // goto_w
        this[0xc9] = 5 // jsr_w
      }
}
