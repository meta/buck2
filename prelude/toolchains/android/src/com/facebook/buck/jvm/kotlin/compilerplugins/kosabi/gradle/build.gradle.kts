/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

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
    // The compiler reads KGP 2.4.21 metadata, but the plugin runs on Gradle's
    // embedded Kotlin (2.3.0 on the lowest supported Gradle, 9.4.1): emit 2.3.
    jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    apiVersion.set(org.jetbrains.kotlin.gradle.dsl.KotlinVersion.KOTLIN_2_3)
    languageVersion.set(org.jetbrains.kotlin.gradle.dsl.KotlinVersion.KOTLIN_2_3)
  }
}

dependencies {
  compileOnly("org.jetbrains.kotlin:kotlin-gradle-plugin:2.4.21")
  compileOnly("org.jetbrains.kotlin:kotlin-gradle-plugin-api:2.4.21")
  // The Kotlin standard library comes from Gradle's own classloader.
  compileOnly(kotlin("stdlib", "2.4.21"))
  implementation("org.jetbrains.kotlin:kotlin-metadata-jvm:2.4.20") { isTransitive = false }
  // CompareABI's view of the class jar: EnclosingMethod and InnerClasses (NonAbiLocalClasses).
  implementation("org.ow2.asm:asm:9.7")
  testImplementation("org.junit.jupiter:junit-jupiter:5.10.1")
  testRuntimeOnly("org.junit.platform:junit-platform-launcher")
  // KosabiPluginTest applies the real KGP to a ProjectBuilder project.
  testImplementation("org.jetbrains.kotlin:kotlin-gradle-plugin:2.4.21")
}

tasks.test { useJUnitPlatform() }

gradlePlugin {
  plugins {
    create("kosabi") {
      id = "com.facebook.kosabi"
      implementationClass = "com.facebook.kosabi.gradle.KosabiPlugin"
    }
  }
}
