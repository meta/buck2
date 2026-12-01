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
}

group = "com.facebook.kosabi"

version = "0.1.0-poc"

java {
  sourceCompatibility = JavaVersion.VERSION_17
  targetCompatibility = JavaVersion.VERSION_17
}

gradlePlugin {
  plugins {
    create("kosabiSettings") {
      id = "com.facebook.kosabi.settings"
      implementationClass = "com.facebook.kosabi.gradle.settings.KosabiSettingsPlugin"
    }
  }
}
