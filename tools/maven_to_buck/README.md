# maven_to_buck

Generates BUCK files for Maven dependencies, so a Java, Kotlin or Android project can use
libraries from Google's Maven and Maven Central without writing a `remote_file` and a
`prebuilt_jar` or `android_prebuilt_aar` for each one by hand. It needs Python 3.9 or newer and
nothing else.

List the libraries you use, one `group:artifact:version` per line:

```
# app/libs/external_deps.txt
androidx.activity:activity-ktx:1.10.1
androidx.compose.material3:material3:1.3.2
junit:junit:4.13.2
```

Then run, from the project root:

```sh
python3 path/to/buck2/tools/maven_to_buck/maven_to_buck.py \
    app/libs/external_deps.txt --out app/libs --package //app/libs
```

A BOM in the list versions the libraries listed as `group:artifact`, as Gradle's `platform()`
does:

```
androidx.compose:compose-bom:2025.01.00
androidx.compose.material3:material3
androidx.compose.ui:ui-tooling-preview
```

A Gradle project can pass its version catalog instead of a list:

```sh
python3 path/to/buck2/tools/maven_to_buck/maven_to_buck.py \
    gradle/libs.versions.toml --out app/libs --package //app/libs
```

Every entry in its `[libraries]` is read, in any of the catalog's forms, with versions from
`[versions]`; `[bundles]` and `[plugins]` are ignored. Reading a catalog needs Python 3.11 or
newer.

It resolves the compile and runtime dependencies of those libraries and writes one BUCK file per
artifact, such as `app/libs/androidx/activity/activity-ktx/BUCK`. Depend on
`//app/libs/androidx/activity/activity-ktx:activity-ktx`.

How it resolves:

- When two libraries ask for different versions of a third, the highest version wins, as in
  Gradle. The constraints AndroidX publishes (in each POM's `dependencyManagement`) count too, so
  the AndroidX libraries of one family stay on one version.
- Test, provided and optional dependencies are left out, as are exclusions.
- An APK, such as `androidx.test:orchestrator`, gets a `remote_file` of the APK named after the
  artifact, for tests to install, as Gradle's `androidTestUtil` does.
- Parent POMs, properties, imported BOMs and version ranges are followed.
- A BOM in the list raises the versions of the libraries it manages anywhere in the graph, but
  never lowers them. It gets no BUCK file of its own.
- A Kotlin Multiplatform library, such as `androidx.compose.ui:ui`, resolves to the module Gradle
  picks from its module metadata for Android: `ui-android`, or the `-jvm` module for a library
  without an Android one. The library's BUCK file is an `alias` of that module, and every
  dependency on the library or its `-jvm` module goes to it, so its classes are on the classpath
  once.

Options:

- `--repo URL`: the repositories to search, in order. The default is Google's Maven, then Maven
  Central.
- `--mirror URL`: download everything from a mirror of those repositories. The BUCK files still
  name the public repositories; with a mirror, AndroidX and other Google groups get Google's Maven
  and the rest Maven Central.
- `--cache DIR`: where downloaded POMs and checksums are kept between runs
  (`~/.cache/buck2-maven-to-buck`).
- `--prune`: delete the BUCK files of artifacts that are no longer needed. Only files this tool
  wrote are ever deleted.

To change a version, edit the list and run the tool again.
