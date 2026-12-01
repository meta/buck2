/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kosabi.gradle;

import java.io.ByteArrayInputStream;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;

/**
 * What changed between two versions of a sibling's ABI jar, as the names a dependent's sources
 * would have to mention for the change to reach the dependent's ABI.
 *
 * <p>For each class that was added, removed or changed: its simple names; the names of its added,
 * removed or changed fields and methods (a JVM accessor also gives its property name; synthetic
 * suffixes after {@code $} or {@code -} are cut off); and the names of the Kotlin declarations
 * whose metadata changed ({@link KotlinDecls}), which covers what the JVM members do not show
 * (operator and visibility flags, contracts, typealias expansions). The simple names of every class
 * in the given jars that extends a changed class, directly or not, are added too.
 *
 * <p>Class files are compared with constant pool references resolved, so a reordered pool is not a
 * change.
 */
final class ClassDelta {
  private ClassDelta() {}

  /** A name with this prefix means no name check is sound: the dependent rebuilds. */
  static final String REBUILD = "\u0000";

  record ClassInfo(
      String name,
      String superName,
      List<String> interfaces,
      byte[] headerHash,
      byte[] extrasHash,
      boolean local,
      Map<String, byte[]> members,
      KotlinDecls.Raw metadata) {}

  /** The changed names, or null when a jar or its metadata cannot be read. */
  static Set<String> names(Path oldJar, Path newJar, List<Path> currentProjectJars) {
    Map<String, ClassInfo> before = read(oldJar);
    Map<String, ClassInfo> after = read(newJar);
    if (before == null || after == null) return null;
    Set<String> names = new HashSet<>();
    Set<String> changedClasses = new HashSet<>();
    Set<String> all = new HashSet<>(before.keySet());
    all.addAll(after.keySet());
    for (String cls : all) {
      ClassInfo o = before.get(cls);
      ClassInfo n = after.get(cls);
      boolean present = o != null && n != null;
      boolean header = !present || !Arrays.equals(o.headerHash(), n.headerHash());
      boolean extras = present && !Arrays.equals(o.extrasHash(), n.extrasHash());
      Set<String> members = new HashSet<>();
      if (o != null && n != null) {
        Set<String> keys = new HashSet<>(o.members().keySet());
        keys.addAll(n.members().keySet());
        for (String m : keys) {
          if (!Arrays.equals(o.members().get(m), n.members().get(m))) members.add(m);
        }
      } else {
        members.addAll((o == null ? n : o).members().keySet());
      }
      KotlinDecls.Raw om = o == null ? null : o.metadata();
      KotlinDecls.Raw nm = n == null ? null : n.metadata();
      boolean metadata = !sameMetadata(om, nm);
      if (!header && !extras && members.isEmpty() && !metadata) continue;
      // A changed class: whoever names it, implements it or extends it may see the change (a
      // member added to an interface adds a delegating stub to every implementation, with
      // -jvm-default=disable or compatibility).
      changedClasses.add(cls);
      simpleNames(cls, names);
      if (present && header && !n.local()) {
        // Supertypes, flags or type parameters: inferred types can change where nothing names
        // the class (a common supertype), so no name check is sound.
        names.add(REBUILD + "class header: " + cls);
      }
      for (String m : members) memberName(m, cls, names);
      if (metadata) {
        Map<String, String> od = om == null ? Map.of() : KotlinDecls.of(om);
        Map<String, String> nd = nm == null ? Map.of() : KotlinDecls.of(nm);
        if (od == null || nd == null) return null;
        Set<String> keys = new HashSet<>(od.keySet());
        keys.addAll(nd.keySet());
        for (String k : keys) {
          if (Objects.equals(od.get(k), nd.get(k))) continue;
          String[] words = k.split(" ");
          boolean both = od.containsKey(k) && nd.containsKey(k);
          if (words[0].equals("header") && present && !n.local()) {
            names.add(REBUILD + "class metadata: " + cls);
          } else if (words[0].equals("alias") && both) {
            // An expansion shows wherever an inferred type goes through the alias.
            names.add(REBUILD + "typealias: " + words[1]);
          } else if (!words[0].equals("header") && !words[0].equals("ctor")) {
            names.add(words[1]);
          }
        }
      }
    }
    if (changedClasses.isEmpty()) return names;
    // Subclasses, in the sibling jars, of what changed: their inherited members changed too.
    Map<String, List<String>> subtypes = new HashMap<>();
    for (Path jar : currentProjectJars) {
      Map<String, ClassInfo> classes = read(jar);
      if (classes == null) return null;
      for (ClassInfo c : classes.values()) {
        if (c.superName() != null) {
          subtypes.computeIfAbsent(c.superName(), k -> new ArrayList<>()).add(c.name());
        }
        for (String i : c.interfaces())
          subtypes.computeIfAbsent(i, k -> new ArrayList<>()).add(c.name());
      }
    }
    ArrayDeque<String> queue = new ArrayDeque<>(changedClasses);
    Set<String> seen = new HashSet<>(changedClasses);
    while (!queue.isEmpty()) {
      for (String sub : subtypes.getOrDefault(queue.poll(), List.of())) {
        if (seen.add(sub)) {
          simpleNames(sub, names);
          queue.add(sub);
        }
      }
    }
    return names;
  }

  private static boolean sameMetadata(KotlinDecls.Raw a, KotlinDecls.Raw b) {
    if (a == null || b == null) return a == b;
    return Objects.equals(a.k(), b.k())
        && Arrays.equals(a.mv(), b.mv())
        && Arrays.equals(a.d1(), b.d1())
        && Arrays.equals(a.d2(), b.d2())
        && Objects.equals(a.xs(), b.xs())
        && Objects.equals(a.pn(), b.pn())
        && Objects.equals(a.xi(), b.xi());
  }

  /** `a/b/Outer$Inner` gives Outer and Inner. */
  private static void simpleNames(String internalName, Set<String> out) {
    String simple = internalName.substring(internalName.lastIndexOf('/') + 1);
    for (String part : simple.split("\\$")) {
      if (!part.isEmpty()) out.add(part);
    }
  }

  /** A member key is `kind name descriptor`. */
  private static void memberName(String key, String cls, Set<String> out) {
    String name = key.split(" ")[1];
    if (name.equals("<init>")) {
      simpleNames(cls, out);
      return;
    }
    if (name.equals("<clinit>")) return;
    String base = name.split("[$-]")[0];
    if (base.isEmpty()) return;
    out.add(base);
    // A Java or JVM accessor is also a Kotlin property: getFoo and isFoo read as foo.
    for (String prefix : new String[] {"get", "set", "is"}) {
      if (base.length() > prefix.length()
          && base.startsWith(prefix)
          && Character.isUpperCase(base.charAt(prefix.length()))) {
        String prop = base.substring(prefix.length());
        out.add(Character.toLowerCase(prop.charAt(0)) + prop.substring(1));
        out.add(prop);
      }
    }
  }

  private static final Map<String, Map<String, ClassInfo>> CACHE =
      Collections.synchronizedMap(
          new LinkedHashMap<>(64, 0.75f, true) {
            @Override
            protected boolean removeEldestEntry(Map.Entry<String, Map<String, ClassInfo>> e) {
              return size() > 256;
            }
          });

  /**
   * Class name to class info for every class in the jar; null when it cannot be read. Cached by
   * content, so a jar and its snapshot copies are read once.
   */
  static Map<String, ClassInfo> read(Path jar) {
    java.io.File f = jar.toFile();
    String key;
    try {
      MessageDigest md = SignatureHash.sha256();
      md.update(java.nio.file.Files.readAllBytes(jar));
      key = java.util.HexFormat.of().formatHex(md.digest());
    } catch (IOException e) {
      return null;
    }
    Map<String, ClassInfo> cached = CACHE.get(key);
    if (cached != null) return cached;
    Map<String, ClassInfo> out = new HashMap<>();
    try (ZipFile zip = new ZipFile(f)) {
      for (ZipEntry e : Collections.list(zip.entries())) {
        if (!e.getName().endsWith(".class")) continue;
        try (InputStream in = zip.getInputStream(e)) {
          ClassInfo c = new Parser(in.readAllBytes()).parse();
          out.put(c.name(), c);
        }
      }
    } catch (IOException | RuntimeException e) {
      return null;
    }
    CACHE.put(key, out);
    return out;
  }

  /** Reads one class file, hashing every part with constant pool references resolved. */
  static final class Parser {
    private final DataInputStream in;
    private int[] tags;
    private Object[] values; // Utf8, Integer, Float, Long, Double
    private int[][] refs; // indexes held by the other entry kinds
    private String[] resolved;
    private final MessageDigest extras = SignatureHash.sha256();
    private boolean local;

    Parser(byte[] bytes) {
      this.in = new DataInputStream(new ByteArrayInputStream(bytes));
    }

    ClassInfo parse() throws IOException {
      if (in.readInt() != 0xCAFEBABE) throw new IOException("not a class file");
      in.readUnsignedShort();
      in.readUnsignedShort();
      readPool();
      MessageDigest header = SignatureHash.sha256();
      int access = in.readUnsignedShort();
      String name = className(in.readUnsignedShort());
      int superIdx = in.readUnsignedShort();
      String superName = superIdx == 0 ? null : className(superIdx);
      List<String> interfaces = new ArrayList<>();
      for (int n = in.readUnsignedShort(); n > 0; n--)
        interfaces.add(className(in.readUnsignedShort()));
      update(header, access + "|" + name + "|" + superName + "|" + interfaces);
      Map<String, byte[]> members = new HashMap<>();
      for (String kind : new String[] {"field", "method"}) {
        for (int n = in.readUnsignedShort(); n > 0; n--) {
          int macc = in.readUnsignedShort();
          String mname = utf8(in.readUnsignedShort());
          String desc = utf8(in.readUnsignedShort());
          MessageDigest md = SignatureHash.sha256();
          update(md, Integer.toString(macc));
          attributes(in, md, null);
          members.put(kind + " " + mname + " " + desc, md.digest());
        }
      }
      Map<String, Object> meta = new HashMap<>();
      attributes(in, header, meta);
      KotlinDecls.Raw raw = null;
      if (meta.containsKey("d1") || meta.containsKey("k")) {
        raw =
            new KotlinDecls.Raw(
                (Integer) meta.get("k"),
                ints(meta.get("mv")),
                strings(meta.get("d1")),
                strings(meta.get("d2")),
                (String) meta.get("xs"),
                (String) meta.get("pn"),
                (Integer) meta.get("xi"));
      }
      return new ClassInfo(
          name, superName, interfaces, header.digest(), extras.digest(), local, members, raw);
    }

    private void readPool() throws IOException {
      int count = in.readUnsignedShort();
      tags = new int[count];
      values = new Object[count];
      refs = new int[count][];
      resolved = new String[count];
      for (int i = 1; i < count; i++) {
        int tag = in.readUnsignedByte();
        tags[i] = tag;
        switch (tag) {
          case 1 -> values[i] = in.readUTF();
          case 3 -> values[i] = in.readInt();
          case 4 -> values[i] = in.readFloat();
          case 5 -> {
            values[i] = in.readLong();
            i++;
          }
          case 6 -> {
            values[i] = in.readDouble();
            i++;
          }
          case 7, 8, 16, 19, 20 -> refs[i] = new int[] {in.readUnsignedShort()};
          case 9, 10, 11, 12, 17, 18 ->
              refs[i] = new int[] {in.readUnsignedShort(), in.readUnsignedShort()};
          case 15 -> refs[i] = new int[] {in.readUnsignedByte(), in.readUnsignedShort()};
          default -> throw new IOException("bad constant pool tag " + tag);
        }
      }
    }

    /** A pool entry as text, independent of where in the pool it and its parts sit. */
    String resolve(int i) {
      if (i <= 0 || i >= tags.length) return "#" + i;
      if (resolved[i] != null) return resolved[i];
      String s =
          switch (tags[i]) {
            case 1 -> "U:" + values[i];
            case 3, 4, 5, 6 -> "N" + tags[i] + ":" + values[i];
            case 7 -> "C:" + utf8(refs[i][0]);
            case 8 -> "S:" + utf8(refs[i][0]);
            case 16 -> "T:" + utf8(refs[i][0]);
            case 19, 20 -> "M" + tags[i] + ":" + utf8(refs[i][0]);
            case 9, 10, 11 -> "R" + tags[i] + ":" + resolve(refs[i][0]) + "." + resolve(refs[i][1]);
            case 12 -> utf8(refs[i][0]) + ":" + utf8(refs[i][1]);
            // Bootstrap method indexes point into this class's own table, hashed with it.
            case 17, 18 -> "D" + tags[i] + ":" + refs[i][0] + ":" + resolve(refs[i][1]);
            case 15 -> "H" + refs[i][0] + ":" + resolve(refs[i][1]);
            default -> "?";
          };
      resolved[i] = s;
      return s;
    }

    String utf8(int i) {
      return (String) values[i];
    }

    String className(int i) {
      return utf8(refs[i][0]);
    }

    private void attributes(DataInputStream in, MessageDigest md, Map<String, Object> meta)
        throws IOException {
      for (int n = in.readUnsignedShort(); n > 0; n--) {
        String attr = utf8(in.readUnsignedShort());
        byte[] body = in.readNBytes(in.readInt());
        DataInputStream a = new DataInputStream(new ByteArrayInputStream(body));
        if (meta != null && (attr.equals("SourceDebugExtension") || attr.equals("InnerClasses"))) {
          // Line mappings of inlined code and the nested class table: they change with any
          // inline body or local class, which the members and the classes themselves show.
          update(extras, attr);
          extras.update(body);
          continue;
        }
        if (meta != null && attr.equals("EnclosingMethod")) local = true;
        update(md, attr);
        switch (attr) {
          case "RuntimeVisibleAnnotations", "RuntimeInvisibleAnnotations" -> {
            for (int k = a.readUnsignedShort(); k > 0; k--) annotation(a, md, meta);
          }
          case "RuntimeVisibleParameterAnnotations", "RuntimeInvisibleParameterAnnotations" -> {
            for (int p = a.readUnsignedByte(); p > 0; p--) {
              update(md, "param");
              for (int k = a.readUnsignedShort(); k > 0; k--) annotation(a, md, null);
            }
          }
          case "AnnotationDefault" -> value(a, md, null, null);
          case "Signature", "ConstantValue", "SourceFile", "NestHost" ->
              update(md, resolve(a.readUnsignedShort()));
          case "Exceptions", "NestMembers", "PermittedSubclasses" -> {
            for (int k = a.readUnsignedShort(); k > 0; k--)
              update(md, resolve(a.readUnsignedShort()));
          }
          case "InnerClasses" -> {
            for (int k = a.readUnsignedShort(); k > 0; k--) {
              update(
                  md,
                  resolve(a.readUnsignedShort())
                      + "|"
                      + resolve(a.readUnsignedShort())
                      + "|"
                      + resolve(a.readUnsignedShort())
                      + "|"
                      + a.readUnsignedShort());
            }
          }
          case "EnclosingMethod" ->
              update(md, resolve(a.readUnsignedShort()) + "|" + resolve(a.readUnsignedShort()));
          case "MethodParameters" -> {
            for (int k = a.readUnsignedByte(); k > 0; k--) {
              update(md, resolve(a.readUnsignedShort()) + "|" + a.readUnsignedShort());
            }
          }
          case "BootstrapMethods" -> {
            for (int k = a.readUnsignedShort(); k > 0; k--) {
              update(md, resolve(a.readUnsignedShort()));
              for (int j = a.readUnsignedShort(); j > 0; j--)
                update(md, resolve(a.readUnsignedShort()));
            }
          }
          case "Code" -> code(a, md);
          default -> md.update(body);
        }
      }
    }

    private void code(DataInputStream a, MessageDigest md) throws IOException {
      update(md, a.readUnsignedShort() + "|" + a.readUnsignedShort());
      byte[] code = a.readNBytes(a.readInt());
      instructions(code, md);
      for (int k = a.readUnsignedShort(); k > 0; k--) {
        update(
            md,
            a.readUnsignedShort()
                + "|"
                + a.readUnsignedShort()
                + "|"
                + a.readUnsignedShort()
                + "|"
                + resolve(a.readUnsignedShort()));
      }
      for (int n = a.readUnsignedShort(); n > 0; n--) {
        String attr = utf8(a.readUnsignedShort());
        byte[] body = a.readNBytes(a.readInt());
        switch (attr) {
          case "StackMapTable" -> {} // derived from the code
          case "LocalVariableTable", "LocalVariableTypeTable" -> {
            update(md, attr);
            DataInputStream b = new DataInputStream(new ByteArrayInputStream(body));
            for (int k = b.readUnsignedShort(); k > 0; k--) {
              update(
                  md,
                  b.readUnsignedShort()
                      + "|"
                      + b.readUnsignedShort()
                      + "|"
                      + resolve(b.readUnsignedShort())
                      + "|"
                      + resolve(b.readUnsignedShort())
                      + "|"
                      + b.readUnsignedShort());
            }
          }
          default -> {
            update(md, attr);
            md.update(body);
          }
        }
      }
    }

    /** Opcodes and operands, with pool operands resolved. */
    private void instructions(byte[] c, MessageDigest md) {
      int pc = 0;
      StringBuilder sb = new StringBuilder();
      while (pc < c.length) {
        int op = c[pc] & 0xff;
        sb.append(op).append(' ');
        switch (op) {
          case 0x12 -> { // ldc
            sb.append(resolve(c[pc + 1] & 0xff));
            pc += 2;
          }
          case 0x13, 0x14, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xbb, 0xbd, 0xc0, 0xc1 -> {
            sb.append(resolve(u2(c, pc + 1)));
            pc += 3;
          }
          case 0xb9 -> { // invokeinterface
            sb.append(resolve(u2(c, pc + 1))).append(' ').append(c[pc + 3]);
            pc += 5;
          }
          case 0xba -> { // invokedynamic
            sb.append(resolve(u2(c, pc + 1)));
            pc += 5;
          }
          case 0xc5 -> { // multianewarray
            sb.append(resolve(u2(c, pc + 1))).append(' ').append(c[pc + 3]);
            pc += 4;
          }
          case 0xaa -> { // tableswitch
            int p = (pc + 4) & ~3;
            int lo = s4(c, p + 4);
            int hi = s4(c, p + 8);
            int end = p + 12 + (hi - lo + 1) * 4;
            for (int k = pc + 1; k < end; k++) sb.append(c[k]).append(',');
            pc = end;
          }
          case 0xab -> { // lookupswitch
            int p = (pc + 4) & ~3;
            int npairs = s4(c, p + 4);
            int end = p + 8 + npairs * 8;
            for (int k = pc + 1; k < end; k++) sb.append(c[k]).append(',');
            pc = end;
          }
          case 0xc4 -> { // wide
            int len = (c[pc + 1] & 0xff) == 0x84 ? 6 : 4;
            for (int k = pc + 1; k < pc + len; k++) sb.append(c[k]).append(',');
            pc += len;
          }
          default -> {
            int len = LENGTHS[op];
            for (int k = pc + 1; k < pc + len; k++) sb.append(c[k]).append(',');
            pc += Math.max(len, 1);
          }
        }
        sb.append(';');
      }
      update(md, sb.toString());
    }

    private void annotation(DataInputStream a, MessageDigest md, Map<String, Object> meta)
        throws IOException {
      String type = utf8(a.readUnsignedShort());
      boolean isMetadata = meta != null && type.equals("Lkotlin/Metadata;");
      if (meta != null && type.equals("Lkotlin/jvm/internal/SourceDebugExtension;")) md = extras;
      if (!isMetadata) update(md, "@" + type);
      for (int k = a.readUnsignedShort(); k > 0; k--) {
        String element = utf8(a.readUnsignedShort());
        if (isMetadata) {
          List<Object> vals = new ArrayList<>();
          value(a, SignatureHash.sha256(), vals, null);
          meta.put(
              element,
              vals.size() == 1
                      && !element.equals("d1")
                      && !element.equals("d2")
                      && !element.equals("mv")
                  ? vals.get(0)
                  : vals);
        } else {
          update(md, element);
          value(a, md, null, null);
        }
      }
    }

    private void value(DataInputStream a, MessageDigest md, List<Object> vals, Object unused)
        throws IOException {
      int tag = a.readUnsignedByte();
      update(md, String.valueOf((char) tag));
      switch (tag) {
        case 'B', 'C', 'D', 'F', 'I', 'J', 'S', 'Z', 's', 'c' -> {
          int idx = a.readUnsignedShort();
          update(md, resolve(idx));
          if (vals != null) vals.add(values[idx]);
        }
        case 'e' -> {
          update(md, resolve(a.readUnsignedShort()));
          update(md, resolve(a.readUnsignedShort()));
        }
        case '@' -> annotation(a, md, null);
        case '[' -> {
          for (int k = a.readUnsignedShort(); k > 0; k--) value(a, md, vals, null);
        }
        default -> throw new IOException("bad element value tag " + tag);
      }
    }
  }

  @SuppressWarnings("unchecked")
  private static String[] strings(Object o) {
    if (o == null) return new String[0];
    List<Object> l = (List<Object>) o;
    return l.stream().map(String.class::cast).toArray(String[]::new);
  }

  @SuppressWarnings("unchecked")
  private static int[] ints(Object o) {
    if (o == null) return new int[0];
    List<Object> l = (List<Object>) o;
    return l.stream().mapToInt(x -> (Integer) x).toArray();
  }

  private static int u2(byte[] c, int p) {
    return ((c[p] & 0xff) << 8) | (c[p + 1] & 0xff);
  }

  private static int s4(byte[] c, int p) {
    return ((c[p] & 0xff) << 24)
        | ((c[p + 1] & 0xff) << 16)
        | ((c[p + 2] & 0xff) << 8)
        | (c[p + 3] & 0xff);
  }

  private static void update(MessageDigest md, String s) {
    md.update(s.getBytes(StandardCharsets.UTF_8));
    md.update((byte) 0);
  }

  /** Instruction lengths in bytes, opcode included; the variable-length ones are handled apart. */
  private static final int[] LENGTHS = new int[256];

  static {
    Arrays.fill(LENGTHS, 1);
    for (int op :
        new int[] {0x10, 0x15, 0x16, 0x17, 0x18, 0x19, 0x36, 0x37, 0x38, 0x39, 0x3a, 0xa9, 0xbc}) {
      LENGTHS[op] = 2;
    }
    for (int op : new int[] {0x11, 0x84, 0xc6, 0xc7}) LENGTHS[op] = 3;
    for (int op = 0x99; op <= 0xa8; op++) LENGTHS[op] = 3; // if*, goto, jsr
    LENGTHS[0xc8] = 5; // goto_w
    LENGTHS[0xc9] = 5; // jsr_w
  }
}
