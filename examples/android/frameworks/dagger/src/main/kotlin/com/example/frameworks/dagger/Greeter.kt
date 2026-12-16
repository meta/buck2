/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.dagger

import dagger.Component
import dagger.Module
import dagger.Provides
import javax.inject.Inject
import javax.inject.Named

class Greeter @Inject constructor(@Named("name") private val name: String) {
  fun greet() = "Hello, $name!"
}

@Module
object NameModule {
  @Provides @Named("name") fun name() = "Buck2"
}

@Component(modules = [NameModule::class])
interface GreeterComponent {
  fun greeter(): Greeter
}
