/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.kotlin.compilerplugins.kosabi.stubsgen.util

/**
 * One bound of a type parameter of a class or method `Signature` attribute: the JVM binary name of
 * its class (`a/b/Outer$Inner`; null for a type variable or an array) and how many type arguments
 * its innermost class takes.
 */
data class TypeParameterBound(val binaryName: String?, val typeArguments: Int)

/**
 * A type parameter of a `Signature` attribute: its class bound, when it has one, and its interface
 * bounds. JVMS 4.7.9.1 writes the class bound slot first, possibly empty, so the attribute tells an
 * interface bound from a class bound even when the bound's own class file is missing.
 */
data class SignatureTypeParameter(
    val classBound: TypeParameterBound?,
    val interfaceBounds: List<TypeParameterBound>,
) {
  val boundCount: Int
    get() = (if (classBound == null) 0 else 1) + interfaceBounds.size
}

/**
 * The type parameters that the class or method `Signature` attribute [signature] declares, in
 * order; empty when it declares none or cannot be read.
 */
fun signatureTypeParameters(signature: String): List<SignatureTypeParameter> =
    if (!signature.startsWith("<")) {
      emptyList()
    } else {
      try {
        SignatureReader(signature).typeParameters()
      } catch (e: IndexOutOfBoundsException) {
        emptyList()
      } catch (e: IllegalStateException) {
        emptyList()
      }
    }

/** A reader of the JVMS 4.7.9.1 grammar, as far as type parameters and their bounds need it. */
private class SignatureReader(private val signature: String) {
  private var position = 0

  private val next: Char
    get() = signature[position]

  fun typeParameters(): List<SignatureTypeParameter> {
    expect('<')
    val parameters = mutableListOf<SignatureTypeParameter>()
    while (next != '>') {
      position = signature.indexOf(':', position)
      check(position > 0) { "type parameter without a bound" }
      expect(':')
      // A type parameter always has a bound, so a class bound slot followed by anything other
      // than another `:` holds a reference type, never the next type parameter's identifier.
      val classBound = if (next == ':') null else referenceType()
      val interfaceBounds = mutableListOf<TypeParameterBound>()
      while (next == ':') {
        expect(':')
        interfaceBounds += referenceType()
      }
      parameters += SignatureTypeParameter(classBound, interfaceBounds)
    }
    expect('>')
    return parameters
  }

  private fun referenceType(): TypeParameterBound =
      when (next) {
        'L' -> classType()
        'T' -> {
          position = signature.indexOf(';', position) + 1
          check(position > 0) { "unterminated type variable" }
          TypeParameterBound(null, 0)
        }
        '[' -> {
          position++
          if (next in PRIMITIVE_DESCRIPTORS) position++ else referenceType()
          TypeParameterBound(null, 0)
        }
        else -> error("unexpected `$next` at $position")
      }

  private fun classType(): TypeParameterBound {
    expect('L')
    var binaryName = identifier()
    var typeArguments = typeArguments()
    while (next == '.') {
      expect('.')
      binaryName += "$" + identifier()
      typeArguments = typeArguments()
    }
    expect(';')
    return TypeParameterBound(binaryName, typeArguments)
  }

  private fun identifier(): String {
    val start = position
    while (next != '<' && next != '.' && next != ';') {
      check(next != ':') { "`:` in a class name at $position" }
      position++
    }
    return signature.substring(start, position)
  }

  private fun typeArguments(): Int {
    if (next != '<') return 0
    expect('<')
    var count = 0
    while (next != '>') {
      when (next) {
        '*' -> position++
        '+',
        '-' -> {
          position++
          referenceType()
        }
        else -> referenceType()
      }
      count++
    }
    expect('>')
    return count
  }

  private fun expect(char: Char) {
    check(next == char) { "expected `$char` at $position" }
    position++
  }

  private companion object {
    const val PRIMITIVE_DESCRIPTORS = "BCDFIJSZ"
  }
}
