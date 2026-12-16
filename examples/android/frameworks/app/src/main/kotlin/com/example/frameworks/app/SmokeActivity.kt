/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.example.frameworks.app

import android.os.Bundle
import android.os.Parcel
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.room.Room
import com.example.frameworks.dagger.DaggerGreeterComponent
import com.example.frameworks.desugaring.nextDay
import com.example.frameworks.javaprocessors.DaggerOrigin
import com.example.frameworks.moshi.Person
import com.example.frameworks.parcelize.User
import com.example.frameworks.room.Word
import com.example.frameworks.room.WordDatabase
import com.example.frameworks.serialization.Project
import com.example.frameworks.viewbinding.inflateProfile
import com.squareup.moshi.Moshi
import kotlinx.serialization.json.Json

/** Runs each framework once and logs the results, for `adb logcat -s Frameworks`. */
class SmokeActivity : ComponentActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    val db =
        Room.inMemoryDatabaseBuilder(this, WordDatabase::class.java)
            .allowMainThreadQueries()
            .build()
    db.words().insert(Word(1, "room"))
    log("room", db.words().all())
    log("moshi", Moshi.Builder().build().adapter(Person::class.java).toJson(Person("Ada", 36)))
    log("dagger", DaggerGreeterComponent.create().greeter().greet())
    log("kapt", com.example.frameworks.kapt.DaggerGreeterComponent.create().greeter().greet())
    log("javaprocessors", DaggerOrigin.create().origin())
    log("serialization", Json.encodeToString(Project.serializer(), Project("buck2", 4000)))
    val parcel = Parcel.obtain()
    parcel.writeParcelable(User("ada", listOf("admin")), 0)
    parcel.setDataPosition(0)
    @Suppress("DEPRECATION")
    log("parcelize", parcel.readParcelable<User>(User::class.java.classLoader))
    parcel.recycle()
    log("viewbinding", inflateProfile(layoutInflater, "Ada", "Engineer").userName.text)
    log("desugaring", nextDay("2024-02-28"))
  }

  private fun log(framework: String, result: Any?) {
    Log.i("Frameworks", "$framework: $result")
  }
}
