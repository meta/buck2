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

import java.util.HashMap;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;
import kotlin.Metadata;
import kotlin.metadata.Attributes;
import kotlin.metadata.KmClass;
import kotlin.metadata.KmFunction;
import kotlin.metadata.KmPackage;
import kotlin.metadata.KmProperty;
import kotlin.metadata.jvm.JvmExtensionsKt;
import kotlin.metadata.jvm.JvmMetadataUtil;
import kotlin.metadata.jvm.JvmMethodSignature;
import kotlin.metadata.jvm.KotlinClassMetadata;
import org.objectweb.asm.AnnotationVisitor;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.Opcodes;

/**
 * The local and anonymous classes of a module that are not part of its ABI: those declared in the
 * body of a function that is not inline (or in an initializer), and the classes nested in them. No
 * consumer can name them, and no consumer inlines the body that creates them. The classes of an
 * inline function's body are ABI: callers copy them, so the source-only ABI must carry them.
 */
final class NonAbiLocalClasses {
  private NonAbiLocalClasses() {}

  private static final class Info {
    String outerClass;
    String outerMethod;
    String outerMethodDesc;

    /** InnerClasses entries naming this class's nested classes: nested name to outer name. */
    final Map<String, String> nested = new HashMap<>();

    final Map<String, Object> meta = new HashMap<>();
  }

  /** Internal names (a/b/C$d$1) of the non-ABI local classes among [classes] (name to bytes). */
  static Set<String> of(Map<String, byte[]> classes) {
    Map<String, Info> infos = new HashMap<>();
    for (Map.Entry<String, byte[]> e : classes.entrySet()) {
      infos.put(e.getKey(), read(e.getValue()));
    }
    Map<String, String> outers = new HashMap<>();
    for (Info i : infos.values()) outers.putAll(i.nested);
    Map<String, Set<String>> inlineCache = new HashMap<>();
    Map<String, Boolean> verdict = new HashMap<>();
    Set<String> out = new HashSet<>();
    for (String name : infos.keySet()) {
      if (isNonAbiLocal(name, infos, outers, inlineCache, verdict, new HashSet<>())) out.add(name);
    }
    return out;
  }

  private static boolean isNonAbiLocal(
      String name,
      Map<String, Info> infos,
      Map<String, String> outers,
      Map<String, Set<String>> inlineCache,
      Map<String, Boolean> verdict,
      Set<String> visiting) {
    Boolean known = verdict.get(name);
    if (known != null) return known;
    if (!visiting.add(name)) return false;
    Info info = infos.get(name);
    boolean result;
    if (info == null) {
      result = false;
    } else if (info.outerClass != null) {
      // A local or anonymous class (EnclosingMethod): ABI only inside an inline body, which a
      // class of that body also is when its enclosing class is itself kept.
      Set<String> inline = inlineMethods(info.outerClass, infos, inlineCache);
      // Unreadable metadata (null): compare the class rather than guess.
      boolean inInlineBody =
          inline == null
              || (info.outerMethod != null
                  && inline.contains(info.outerMethod + info.outerMethodDesc));
      boolean enclosingIsLocal =
          infos.containsKey(info.outerClass) && infos.get(info.outerClass).outerClass != null;
      if (inInlineBody) {
        result = false;
      } else if (enclosingIsLocal) {
        result = isNonAbiLocal(info.outerClass, infos, outers, inlineCache, verdict, visiting);
      } else {
        result = true;
      }
    } else {
      // A member class nested in a non-ABI local class.
      String outer = outers.get(name);
      result = outer != null && isNonAbiLocal(outer, infos, outers, inlineCache, verdict, visiting);
    }
    verdict.put(name, result);
    return result;
  }

  /**
   * name+descriptor of the inline functions and inline accessors declared in [owner]; null when its
   * metadata cannot be read.
   */
  private static Set<String> inlineMethods(
      String owner, Map<String, Info> infos, Map<String, Set<String>> cache) {
    return cache.computeIfAbsent(
        owner,
        o -> {
          Set<String> out = new HashSet<>();
          Info info = infos.get(o);
          if (info == null || info.meta.isEmpty()) return out;
          try {
            KotlinClassMetadata md = KotlinClassMetadata.Companion.readLenient(metadata(info.meta));
            java.util.List<KmFunction> functions;
            java.util.List<KmProperty> properties;
            if (md instanceof KotlinClassMetadata.Class c) {
              KmClass k = c.getKmClass();
              functions = k.getFunctions();
              properties = k.getProperties();
            } else if (md instanceof KotlinClassMetadata.FileFacade f) {
              KmPackage p = f.getKmPackage();
              functions = p.getFunctions();
              properties = p.getProperties();
            } else if (md instanceof KotlinClassMetadata.MultiFileClassPart f) {
              KmPackage p = f.getKmPackage();
              functions = p.getFunctions();
              properties = p.getProperties();
            } else {
              return out;
            }
            boolean member = md instanceof KotlinClassMetadata.Class;
            for (KmFunction f : functions) {
              JvmMethodSignature s = JvmExtensionsKt.getSignature(f);
              if (Attributes.isInline(f) && s != null) {
                out.add(s.getName() + s.getDescriptor());
                // Classes of a defaulted lambda live in the `$default` bridge.
                out.add(
                    s.getName()
                        + "$default"
                        + defaultDescriptor(s.getDescriptor(), member ? o : null));
              }
            }
            for (KmProperty p : properties) {
              if (p.getGetter() != null && Attributes.isInline(p.getGetter())) {
                JvmMethodSignature g = JvmExtensionsKt.getGetterSignature(p);
                if (g != null) out.add(g.getName() + g.getDescriptor());
              }
              if (p.getSetter() != null && Attributes.isInline(p.getSetter())) {
                JvmMethodSignature s = JvmExtensionsKt.getSetterSignature(p);
                if (s != null) out.add(s.getName() + s.getDescriptor());
              }
            }
          } catch (RuntimeException | LinkageError e) {
            return null;
          }
          return out;
        });
  }

  /** The static `$default` bridge: the dispatch receiver first, then an int mask and a marker. */
  private static String defaultDescriptor(String desc, String owner) {
    int close = desc.indexOf(')');
    String params = desc.substring(1, close);
    return "("
        + (owner == null ? "" : "L" + owner + ";")
        + params
        + "ILjava/lang/Object;"
        + desc.substring(close);
  }

  @SuppressWarnings("unchecked")
  private static Metadata metadata(Map<String, Object> m) {
    java.util.List<String> d1 = (java.util.List<String>) m.getOrDefault("d1", java.util.List.of());
    java.util.List<String> d2 = (java.util.List<String>) m.getOrDefault("d2", java.util.List.of());
    return JvmMetadataUtil.Metadata(
        (Integer) m.getOrDefault("k", 1),
        (int[]) m.get("mv"),
        d1.toArray(new String[0]),
        d2.toArray(new String[0]),
        (String) m.getOrDefault("xs", ""),
        (String) m.getOrDefault("pn", ""),
        (Integer) m.getOrDefault("xi", 0));
  }

  private static Info read(byte[] bytes) {
    Info info = new Info();
    new ClassReader(bytes)
        .accept(
            new ClassVisitor(Opcodes.ASM9) {
              private String self;

              @Override
              public void visit(
                  int version,
                  int access,
                  String name,
                  String sig,
                  String superName,
                  String[] ifs) {
                self = name;
              }

              @Override
              public void visitOuterClass(String owner, String name, String descriptor) {
                info.outerClass = owner;
                info.outerMethod = name;
                info.outerMethodDesc = descriptor;
              }

              @Override
              public void visitInnerClass(
                  String name, String outerName, String innerName, int access) {
                if (outerName != null && outerName.equals(self)) info.nested.put(name, outerName);
              }

              @Override
              public AnnotationVisitor visitAnnotation(String descriptor, boolean visible) {
                if (!descriptor.equals("Lkotlin/Metadata;")) return null;
                return new AnnotationVisitor(Opcodes.ASM9) {
                  @Override
                  public void visit(String name, Object value) {
                    info.meta.put(name, value);
                  }

                  @Override
                  public AnnotationVisitor visitArray(String name) {
                    java.util.List<String> values = new java.util.ArrayList<>();
                    info.meta.put(name, values);
                    return new AnnotationVisitor(Opcodes.ASM9) {
                      @Override
                      public void visit(String n, Object v) {
                        values.add((String) v);
                      }
                    };
                  }
                };
              }
            },
            ClassReader.SKIP_CODE | ClassReader.SKIP_FRAMES | ClassReader.SKIP_DEBUG);
    return info;
  }
}
