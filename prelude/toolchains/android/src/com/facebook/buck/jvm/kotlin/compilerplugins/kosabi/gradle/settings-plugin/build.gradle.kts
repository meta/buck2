/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

// A separate jar: settings plugins load in the settings classloader, which cannot see the Kotlin
// Gradle plugin that the main Kosabi plugin compiles against.
plugins {
  `java-gradle-plugin`
  kotlin("jvm") version "2.4.21"
}

group = "com.facebook.kosabi"

version = "0.1.0-poc"

java {
  sourceCompatibility = JavaVersion.VERSION_17
  targetCompatibility = JavaVersion.VERSION_17
}

kotlin {
  compilerOptions {
    // As the main plugin: compile with 2.4.21, emit API/language 2.3 for the
    // lowest supported Gradle's embedded Kotlin, without bundling the stdlib.
    jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    apiVersion.set(org.jetbrains.kotlin.gradle.dsl.KotlinVersion.KOTLIN_2_3)
    languageVersion.set(org.jetbrains.kotlin.gradle.dsl.KotlinVersion.KOTLIN_2_3)
  }
}

dependencies {
  // The Kotlin standard library comes from Gradle's own classloader.
  compileOnly(kotlin("stdlib", "2.4.21"))
}

gradlePlugin {
  plugins {
    create("kosabiSettings") {
      id = "com.facebook.kosabi.settings"
      implementationClass = "com.facebook.kosabi.gradle.settings.KosabiSettingsPlugin"
    }
  }
}
