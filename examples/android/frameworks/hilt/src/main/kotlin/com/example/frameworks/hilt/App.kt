/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.hilt

import android.app.Application
import android.os.Bundle
import androidx.activity.ComponentActivity
import dagger.Module
import dagger.Provides
import dagger.hilt.InstallIn
import dagger.hilt.android.AndroidEntryPoint
import dagger.hilt.android.HiltAndroidApp
import dagger.hilt.components.SingletonComponent
import javax.inject.Inject
import javax.inject.Singleton

@HiltAndroidApp(Application::class) class App : Hilt_App()

@Singleton
class Counter @Inject constructor() {
  var count = 0
}

interface Greeting {
  fun text(): String
}

@Module
@InstallIn(SingletonComponent::class)
object GreetingModule {
  @Provides
  fun greeting(): Greeting =
      object : Greeting {
        override fun text() = "Hello from Hilt"
      }
}

@AndroidEntryPoint(ComponentActivity::class)
class MainActivity : Hilt_MainActivity() {
  @Inject lateinit var counter: Counter
  @Inject lateinit var greeting: Greeting

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    counter.count++
  }
}
