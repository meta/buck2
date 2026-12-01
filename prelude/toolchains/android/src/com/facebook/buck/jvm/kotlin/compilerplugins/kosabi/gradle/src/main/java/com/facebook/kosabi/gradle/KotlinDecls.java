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

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import kotlin.Metadata;
import kotlin.metadata.KmClass;
import kotlin.metadata.KmConstructor;
import kotlin.metadata.KmFunction;
import kotlin.metadata.KmPackage;
import kotlin.metadata.KmProperty;
import kotlin.metadata.KmTypeAlias;
import kotlin.metadata.jvm.JvmExtensionsKt;
import kotlin.metadata.jvm.JvmMetadataUtil;
import kotlin.metadata.jvm.JvmMetadataVersion;
import kotlin.metadata.jvm.KotlinClassMetadata;

/**
 * The Kotlin declarations of one class file's metadata, each with a fingerprint: the metadata of
 * that declaration alone, written with a fresh string table. Two versions of a declaration have the
 * same fingerprint exactly when everything the metadata says about it is the same (flags such as
 * {@code operator} or {@code internal}, types, contracts, typealias expansions, version
 * requirements), however the rest of the file changed.
 *
 * <p>Keys are {@code header} (the class or package without its members, so class flags, supertypes,
 * type parameters, nested classes, enum entries), {@code fun <name> <jvm signature>}, {@code prop
 * <name> <getter>}, {@code ctor <jvm signature>} and {@code alias <name>}; the declaration name is
 * the second word.
 */
final class KotlinDecls {
  private KotlinDecls() {}

  /** The metadata annotation's elements, as the class file holds them. */
  record Raw(Integer k, int[] mv, String[] d1, String[] d2, String xs, String pn, Integer xi) {}

  /** Key to fingerprint; null when the metadata cannot be read or written. */
  static Map<String, String> of(Raw raw) {
    try {
      Metadata md =
          JvmMetadataUtil.Metadata(
              raw.k(), raw.mv(), raw.d1(), raw.d2(), raw.xs(), raw.pn(), raw.xi());
      KotlinClassMetadata m = KotlinClassMetadata.Companion.readStrict(md);
      Map<String, String> out = new HashMap<>();
      if (m instanceof KotlinClassMetadata.Class c) {
        KmClass cls = c.getKmClass();
        members(cls.getFunctions(), cls.getProperties(), cls.getTypeAliases(), out);
        for (KmConstructor ctor : new ArrayList<>(cls.getConstructors())) {
          KmClass one = new KmClass();
          one.setName("x/X");
          one.getConstructors().add(ctor);
          out.put(
              "ctor " + JvmExtensionsKt.getSignature(ctor),
              fingerprint(new KotlinClassMetadata.Class(one, version(), 0).write()));
        }
        cls.getFunctions().clear();
        cls.getProperties().clear();
        cls.getTypeAliases().clear();
        cls.getConstructors().clear();
        out.put(
            "header",
            fingerprint(new KotlinClassMetadata.Class(cls, c.getVersion(), c.getFlags()).write()));
      } else if (m instanceof KotlinClassMetadata.FileFacade f) {
        pkg(f.getKmPackage(), out);
        out.put(
            "header",
            fingerprint(
                new KotlinClassMetadata.FileFacade(f.getKmPackage(), f.getVersion(), f.getFlags())
                    .write()));
      } else if (m instanceof KotlinClassMetadata.MultiFileClassPart p) {
        pkg(p.getKmPackage(), out);
        out.put(
            "header",
            fingerprint(
                new KotlinClassMetadata.MultiFileClassPart(
                        p.getKmPackage(), p.getFacadeClassName(), p.getVersion(), p.getFlags())
                    .write()));
      } else {
        // Facades of multi-file classes, lambdas and other synthetic classes declare nothing.
        out.put(
            "header", String.join("\u0000", raw.d1()) + "\u0001" + String.join("\u0000", raw.d2()));
      }
      return out;
    } catch (RuntimeException | LinkageError e) {
      return null;
    }
  }

  private static void pkg(KmPackage p, Map<String, String> out) {
    members(p.getFunctions(), p.getProperties(), p.getTypeAliases(), out);
    p.getFunctions().clear();
    p.getProperties().clear();
    p.getTypeAliases().clear();
  }

  private static void members(
      List<KmFunction> functions,
      List<KmProperty> properties,
      List<KmTypeAlias> aliases,
      Map<String, String> out) {
    for (KmFunction f : functions) {
      KmPackage one = new KmPackage();
      one.getFunctions().add(f);
      out.put("fun " + f.getName() + " " + JvmExtensionsKt.getSignature(f), write(one));
    }
    for (KmProperty p : properties) {
      KmPackage one = new KmPackage();
      one.getProperties().add(p);
      out.put("prop " + p.getName() + " " + JvmExtensionsKt.getGetterSignature(p), write(one));
    }
    for (KmTypeAlias a : aliases) {
      KmPackage one = new KmPackage();
      one.getTypeAliases().add(a);
      out.put("alias " + a.getName(), write(one));
    }
  }

  private static String write(KmPackage p) {
    return fingerprint(new KotlinClassMetadata.FileFacade(p, version(), 0).write());
  }

  private static JvmMetadataVersion version() {
    return JvmMetadataVersion.LATEST_STABLE_SUPPORTED;
  }

  private static String fingerprint(Metadata md) {
    return String.join("\u0000", md.d1()) + "\u0001" + String.join("\u0000", md.d2());
  }
}
