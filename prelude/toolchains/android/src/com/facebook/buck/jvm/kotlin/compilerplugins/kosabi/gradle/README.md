# Kosabi Gradle plugin

Gradle plugins that bring Kosabi source-only ABIs to Gradle builds of Kotlin JVM projects, as Buck
uses them: each module publishes a Kosabi ABI (built from its sources and external jars, with stubs
for sibling declarations) as a secondary variant of `apiElements`, and consumers compile against
those ABIs. A consumer's `compileKotlin` then waits for its dependencies' cheap ABI tasks instead of
their full compiles, so the build graph flattens.

- `com.facebook.kosabi`: the module plugin (`KosabiPlugin`). Applied with the Kotlin JVM plugin, or
  with the Kotlin Multiplatform plugin for the module's JVM targets (opt-in, see below).
- `com.facebook.kosabi.settings`: a settings plugin that requests the largest Kotlin compiles first
  (`kosabi.firstCompiles`, default 3).

It drives the Kosabi compiler plugins in the parent directory. Build their jars with Buck2 from a
checkout of [buck2](https://github.com/meta/buck2) and copy them into one directory, the
plugin directory (`kosabi.pluginDir`):

| jar | how to get it |
|---|---|
| `stubsgen_k2.jar` | `buck2 build --show-full-output prelude//toolchains/android/src/com/facebook/buck/jvm/kotlin/compilerplugins/kosabi/stubsgen:stubsgen_k2` |
| `k2-jvm-abi-gen.jar` | `buck2 build --show-full-output prelude//toolchains/android/src/com/facebook/buck/jvm/kotlin/compilerplugins/kosabi/k2-jvm-abi-gen:k2-jvm-abi-gen` |
| `jvm-abi-gen.jar` | JetBrains' `org.jetbrains.kotlin:jvm-abi-gen` from Maven Central (only for `kosabi.classAbi=true`) |
| `compareAbi.jar` | only for `kosabiCompareAbi`; the CompareABI tool is not open source yet |

Each [buck2 release](https://github.com/meta/buck2/releases) (`latest` and the dated tags) also carries
these jars prebuilt: `kosabi-stubsgen-k2-<kotlin>.jar` and `kosabi-k2-jvm-abi-gen-<kotlin>.jar` for
Kotlin `2.4.20` and `2.5.20-dev-6103`, `kosabi-gradle-plugin.jar`, `kosabi-gradle-settings-plugin.jar`
and their checksums in `kosabi-SHA256SUMS`. Rename the compiler plugin jars to the names above in the
plugin directory. The plugin jar does not bundle its runtime dependencies:
add `org.jetbrains.kotlin:kotlin-metadata-jvm:2.4.20` and `org.ow2.asm:asm:9.7` from Maven Central.

Build the Gradle plugins with Gradle 9 and JDK 17 or later: `gradle build` in this directory.
The plugin is written in Kotlin, compiled with Kotlin 2.4.21 against `apiVersion` and
`languageVersion` 2.3 (the Kotlin that Gradle 9.4.1 embeds); `kotlin-stdlib` is `compileOnly`
and comes from Gradle's own classloader (see `gradle.properties`). `JavaBodies`, a main class of
the plugin jar used by the benchmark kit's `make_headers.sh`, needs `kotlin-stdlib` on its
classpath when run outside Gradle.

## Use

```kotlin
// settings.gradle.kts
pluginManagement { includeBuild("<path to this directory>") }
plugins { id("com.facebook.kosabi.settings") }
// each Kotlin module's build.gradle.kts
plugins { kotlin("jvm"); id("com.facebook.kosabi") }
```

`kosabiAbi` builds a module's ABI (`build/kosabi/abi.jar`, `build/kosabi/abi-classes`);
`kosabiCompareAbi` compares it with the ABI of the real classes (CompareABI, as Buck's tests do).

A consumer's `compileJava` reads the ABIs too, unless javac runs annotation processors in it or it
compiles a module (`module-info.java`, `--module-path`): an annotation processor sees what an ABI
leaves out, such as private members, and would generate different code. Such a compile reads the
real classes, and the build logs one line naming it. The processors that kapt and KSP run read the
real classes too (their main tasks, `kaptKotlin` and `kspKotlin`; in a multiplatform module, the
tasks of each compilation with an ABI, such as `kaptKotlinJvm` and `kspKotlinJvm`), with one log
line per task; `compileKotlin` and kapt's stub generation keep reading ABIs. A multiplatform JVM
target's Java compile always reads the real classes.

### Keep the plugin off the root project's buildscript classpath

Apply the plugin to the Kotlin modules, never to the root project, and put its jars on their
buildscript classpaths alone. A jar on the **root** project's buildscript classpath — an init
script that adds one there is the usual way it happens — makes the Kotlin plugin's in-process
Build Tools API compiles cold for the whole build: on a JetBrains Kotlin build, `build-tools-api`
compiled in 13-35 s that way against 2-3 s with the root classpath untouched.

The `plugins { id("com.facebook.kosabi") }` route above leaves the root project alone. A build
that cannot change its scripts can apply the plugin from an init script instead, project by
project:

```groovy
// -Pkosabi.pluginJars=<plugin jar>:<its runtime jars: asm, kotlin-metadata-jvm>
def jars = (gradle.startParameter.projectProperties["kosabi.pluginJars"] ?: "").tokenize(File.pathSeparator)
gradle.allprojects { p ->
  if (p == p.rootProject || jars.isEmpty()) return
  p.buildscript.dependencies.add("classpath", p.files(jars))
  for (id in ["org.jetbrains.kotlin.jvm", "org.jetbrains.kotlin.multiplatform"]) {
    p.pluginManager.withPlugin(id) {
      p.pluginManager.apply(p.buildscript.classLoader.loadClass("com.facebook.kosabi.gradle.KosabiPlugin"))
    }
  }
}
```

A project whose buildscript classpath differs from its siblings' then holds its own copy of the
plugin's classes; Gradle shares one copy between the projects whose classpaths are identical.
Either way it costs nothing: the compiler classloaders live in the JVM, not in those copies, so
one compiler of a version serves every copy in a build, and the next build of that daemon reuses
it.

## Per-module modes (`kosabi-modes.properties` in the root project, or `kosabi.modesFile`)

Keys are project paths without the leading `:` (`compiler\:frontend=flatsi`); unlisted modules are `flat`.

In `flat`, `flat:<deps>`, `flatsi` and `standin`, a consumer stubs only the siblings listed with
a Kosabi mode. Unlisted siblings and `class` siblings stay on its classpath as their real class
jars: always correct (stubsgen stubs only what carries a Kosabi ABI), but slower than stubbing,
since the ABI then waits for those full compiles. List every Kosabi module for full flat speed,
and list modules without Kotlin sources (or with Kosabi disabled) as `class`.

| mode | ABI classpath | waits for |
|---|---|---|
| `flat` | external jars + stubs | nothing |
| `flat:<p1>,<p2>` | + the listed siblings' ABIs (Buck's `source_only_abi_deps`) | those ABIs |
| `flatsi` | flat, plus the sibling source files in `kosabi-standins/<path with : as _>.txt` as stand-ins (Kosabi `standInSources`) | nothing |
| `standin` | flat, every sibling source as a stand-in | nothing |
| `abidep`, `abidep:<deps>` | as `flat`, `flat:<deps>`; consumers read this module's ABI whole, as they read a `source_only_abi_deps` entry, and never stub it | as `flat` |
| `chained` | every sibling ABI | all sibling ABIs |
| `wave`, `wave3`, `wave4` | levels of tolerant draft ABIs (Kosabi `draft=true`); the real ABI compiles against the siblings' last draft level | drafts |
| `header` | upstream `kotlinc -Xheader-mode` against sibling ABIs (comparison only) | all sibling ABIs |
| `class` | no Kosabi ABI: consumers read the class jar (Buck's `abi_generation_mode = "class"`) | the compile |

`abidep` suits a module that most modules depend on and that depends on few itself, such as the
standard library of a build that compiles its own: stubbing it in every consumer would be costly
and error-prone, and its consumers then wait for its cheap ABI, not its compile.

## Multiplatform modules

The plugin gives a Kotlin Multiplatform module's JVM targets Kosabi ABIs only when the modes file
lists the module; an unlisted multiplatform module builds as it does without the plugin. A listed
module's mode applies to each of its JVM targets: its `main` compilation (common and JVM source
sets, with the fragments, refines edges and options its compile uses) gets the ABI task
`kosabi<Target>Abi` (`build/kosabi/<target>/abi.jar`), published as secondary variants of
`<target>ApiElements`, and the compile classpaths of the compilations it lists consume sibling ABIs.
Mode `class` only consumes. A multiplatform module takes modes `flat`, `abidep`, `chained` and
`class` only, and its ABI fails rather than stub a sibling: list such siblings as `abidep`.

Mode `abidep` on a multiplatform module needs Kosabi jars with the W4 fixes: an older
`k2-jvm-abi-gen.jar` writes wrong ABIs without an error (an older stdlib `$default` body folded a
default to 0). When the plugin configures such a module, it resolves the ABI's compiler and probes
the jar for the marker `kosabi-kmp-abi-v<N>` (N >= 1) in the value description of abi-gen's
`outputDir` option. It fails the configuration with "needs Kosabi with the W4 fixes
(kosabi-kmp-abi-v1)" when the marker is missing or the probe fails. The configuration cache runs
the probe again before it reuses an entry.
A build without this mode or `kosabi.declarationCompilations` (below) runs no probe.

A target whose jar also holds the classes of further compilations lists them after a `+`:
`kotlin-stdlib=abidep+mainJdk7,mainJdk8`. Each gets its own ABI task
(`kosabi<Target><Compilation>Abi`), which reads the ABIs of the listed compilations it is
associated with (Kotlin's `associateWith`) as friends, and the target's variants publish all of
them. Further compilations take mode `flat` or `abidep` only, and not `kosabi.classAbi`; list a
compilation after the ones it is associated with. `kosabi<Target>CompareAbi` compares their merged ABI with the target's jar.

### Compile-only declaration compilations

A module can compile some declarations only to compile against them, as `:kotlin-stdlib` compiles
`compileOnlyDeclarations` (`java.lang.AutoCloseable` and others that its `-Xjdk-release=6` JDK
lacks) and reads its output as `compileOnly`. Its ABI then waits for that compile.
`-Pkosabi.declarationCompilations=:kotlin-stdlib:compileOnlyDeclarations` makes the ABI task of each
compilation that reads those classes compile their sources itself, a plain kotlinc run with that
compilation's own options, classpath and JDK, and leaves the classes and the wait off its classpath.
The entries are `<project path>:<compilation>`, at most one per project, for a multiplatform JVM
target or a Kotlin JVM module whose ABI this plugin builds; an entry for another project does
nothing. A compilation that does not exist, has its own ABI, has Java sources, or whose classes no
ABI reads fails the configuration (a reused configuration cache entry skips these checks). The run
leaves out the compilation's compiler plugins, so name only declarations that need none. Each ABI
that reads the classes compiles them again on each run: name only a few small files. Draft ABIs
(`wave`) still read the classes.

`kosabi.declarationCompilations` needs Kosabi jars with the W4 fixes too: each ABI whose compile
classpath carries the declarations' classes probes its `k2-jvm-abi-gen.jar` as mode `abidep` does
(above), also in Kotlin JVM modules and draft ABIs.

## Properties

| property | default | effect |
|---|---|---|
| `kosabi.enabled` | `true` | `false`: a stock build |
| `kosabi.consume` | `true` | `false`: consumers compile against the real classes; ABI tasks stay published but run only when requested (e.g. `check`) |
| `kosabi.pluginDir` | `.` | directory with the jars above |
| `kosabi.pluginDirs` | unset | `<version prefix>=<directory>` per compiler line (`2.4=/jars/2.4,2.5=/jars/2.5`), for modules on another compiler (below) |
| `kosabi.compilerClasspath` | KGP's version | kotlin-compiler-embeddable version for Kosabi's kotlinc runs (set it when KGP is a bootstrap or dev build); a module on its own compiler version uses that version instead |
| `kosabi.modesFile` | `kosabi-modes.properties` | per-module modes |
| `kosabi.abiClasspathSubstitutions` | unset | `<project path>=<jar>,...`: ABI tasks read the jar instead of that project's own output |
| `kosabi.declarationCompilations` | unset | `<project path>:<compilation>,...`: ABIs compile these compile-only compilations' sources instead of waiting for their compiles (above) |
| `kosabi.compileClasspathSubstitutions` | unset | `<shell project>=<project>,...`: compile classpaths read the project instead of the class-less shell (below) |
| `kosabi.mode` | unset | one mode for every module |
| `kosabi.javaAbi` | `javac` | `stripped`: the Java part of a mixed module's ABI is compiled from body-stripped sources |
| `kosabi.classAbi` | `false` | compiles also write JetBrains' class ABI, and CompareABI compares against it |
| `kosabi.draft` | `false` | every ABI is a tolerant draft; its warnings list what keeps a module from a flat ABI |
| `kosabi.isolation` | `worker` when the daemon heap is below 12 GiB, else `daemon`; always `daemon` on Windows and on JDKs without `SO_PEERCRED` | set `daemon` to keep ABIs in the Gradle daemon; `process`: run Kosabi in Gradle worker processes (Gradle stops them after every build); `worker`: run each kotlinc and javac call in a long-lived compile server, one per ABI slot (default slots: memory / 16 GiB, at most Gradle's max workers), which keeps its compiler loaded and JIT-compiled across builds and exits after 2 h idle or once every Gradle daemon it served has exited; the servers listen on `rw-------` Unix-domain sockets in `<java.io.tmpdir>/kosabi-<user>/`, a directory that must be `rwx------`, and serve only their own user (`SO_PEERCRED`: Linux and macOS JDKs; elsewhere `worker` fails) |
| `kosabi.maxParallelAbis` | daemon heap / 3 GiB (at least 1); no bound with `kosabi.isolation=process` | at most N Kosabi ABI tasks run at once (a shared build service with `maxParallelUsages = N`); a large N removes the bound |
| `kosabi.workerHeap` | memory / (2 x parallel ABIs), within 3 GiB..8 GiB | `-Xmx` of the worker processes under `kosabi.isolation=process` (`8g`, `6144m`: a size in `m` or `g`); parallel ABIs is the smaller of `kosabi.maxParallelAbis` and Gradle's max workers |
| `kosabi.firstCompiles` | `3` | settings plugin: how many of the largest compiles to request first |
| `-Dkosabi.lazyStandIns` | `true` | Kosabi `lazyStandIns` for `flatsi`/`standin` |
| `-Dkosabi.standInJvmDefault` | `no-compatibility` | Kosabi `standInJvmDefault`: the `-jvm-default` mode of the stand-ins' modules |
| `-Dkosabi.standInJvmDefaultPaths` | unset | `<mode> <path prefix>` lines file for stand-ins from modules in another mode; a relative path resolves against the root project dir |
| `-Dkosabi.draftOption` | `true` | `false`: drafts do not pass abi-gen `draft=true` |
| `-Dkosabi.inProcessStubsgen` | `true` when the abi-gen jar has `stubsgenDir` | in modules that run stubgen, the ABI compile runs it itself (abi-gen `stubsgenDir`) instead of a separate compile; `false`: the separate compile; an abi-gen jar without the option keeps the separate compile, and an explicit `true` then warns once per build (once per worker process under `kosabi.isolation=process`) |
| `-Dkosabi.headerModeType` | `compilation` | kotlinc `-Xheader-mode-type` for `header` mode |
| `kosabi.unreadableDeclarations` | `true` | flat ABIs refuse a kept inline body whose call a declaration of a stubbed sibling could shadow (below); `false` turns the check off |
| `-Dkosabi.unknownReturnValueStatus` | `resolved` (`mustUse` when a module passes `-Xreturn-value-checker`) | `mustUse` or `resolved`: pin abi-gen's `unknownReturnValueStatus` (below) |
| `-Dkosabi.abiValidationMode` | unset (`off`) | `off`, `warn`, or `error`: pass abi-gen `abiValidationMode` to report or fail ABI repairs, including unknown return-value statuses and stub-only descriptor leaks |
| `KOSABI_REUSE` (env) | on | `false`: never reuse an ABI whose inputs' signatures did not change |

## Modules on another compiler version

A module can compile on another Kotlin version than the one KGP carries: KGP's `compilerVersion`,
which its Build Tools API compilation runs (the Kotlin repository builds its Gradle-facing modules
on the previous release this way, with `-language-version 2.1`). Kosabi then runs stubsgen and
abi-gen on that same compiler, because another compiler rejects the module's own options and writes
a different metadata version. The module's `kotlinc` options reach it unchanged.

The Kosabi jars for that compiler line come from `kosabi.pluginDirs` (the entry whose version
prefix is the longest one the module's compiler version starts with, matched at version-component
boundaries: `2.4` matches `2.4.21`, never `2.41.0`), else from
`<kosabi.pluginDir>/<major>.<minor>/`. Such a directory holds `stubsgen_k2.jar` and
`k2-jvm-abi-gen.jar`, plus that compiler's `jvm-abi-gen.jar` with `kosabi.classAbi=true`.
Directories are read as for `kosabi.pluginDir`: a relative one resolves against the module's
directory. `kotlin-compiler-embeddable` of the module's version must resolve from the build's own
repositories.

```
gradle build -Pkosabi.pluginDirs=2.4=/jars/kosabi-2.4,2.5.0=/jars/kosabi-2.5.0
```

A module whose compiler version has no such directory keeps the class ABI (as mode `class`), with a
warning naming the directory; the rest of the build is unchanged. Modules on KGP's own compiler
read `kosabi.pluginDir`, whatever these entries say.

## ABI classpath substitutions

An ABI waits for every project on its classpath that has no Kosabi ABI of its own, because it
reads that project's class jar. A module every ABI depends on -- the Kotlin standard library of a
build that compiles its own -- therefore serializes the whole build behind one compile.

Mode `abidep` on that project (above) removes the wait for every compile, real ones included,
when the project has a Kosabi ABI. Otherwise,
`kosabi.abiClasspathSubstitutions=:kotlin-stdlib=/path/to/kotlin-stdlib.jar,...` points the ABI
tasks at a jar of that project instead: a bootstrap or released jar whose declarations the module
sources already compile against. The ABIs then depend on neither that project's compile nor its
ABI, while the real compiles still read the project's own output, so the build's classes do not
change. The substituted project is treated as complete on the ABI classpath, so its declarations
are not stubbed, and a module whose own ABI is built in levels (`wave`) reads the jar at every
level.

A module reads the jars of the substituted projects its own classpath resolves, and no others.
Each key is a project path of this build, leading colon and all (`:core:util`, not `core/util` or
`core:util`); a key naming no project fails the build, as does a project named twice. A jar path
may hold `=`, the first one in an entry separating it from the project path, but not `,`. A
relative path is resolved against the root project's directory, and a jar that is not there fails
the build at configuration time.

Substitute only a project the consuming modules read as a class jar: one in mode `class`, or one
whose consumers are in a full-classpath mode (`chained`, `wave`, `header`). A project that has a
Kosabi ABI of its own is already off its consumers' classpaths, so substituting it removes no wait
-- it only replaces the stubs Kosabi would have written with a jar. A project named here and in a
consumer's `sourceOnlyAbiDeps` (mode `flat:<p1>,<p2>`) is read as the jar, not as its Kosabi ABI.

Before the ABIs run, each jar is checked against the sources of the project it replaces: the
top-level classes, interfaces, objects and typealiases that the project's JVM main sources (Kotlin
JVM or multiplatform, and Java) declare and the jar lacks. A module whose sources hold the simple
name of one of them as a word does not substitute that project: it reads the project as it would
without this property (as its class jar, its Kosabi ABI or stubs, by mode), so it may wait for the
project, and logs `kosabi: <task> does not substitute <project>, because <jar> lacks <names>`. The
other modules keep the jar. The check reads only sources, so it does not wait for the project's
compile, and it is a configuration input: a configuration cache entry is reused only while its
result stays the same.

The check does not see nested classes, members, top-level functions and properties, or constant
values, and it reads only the module's own sources, not the ABIs of its siblings. A missing one
usually fails the ABI with an unresolved type or reference, and the error names the substitution
jars the ABI read. Some differences do not fail: a constant whose value differs is folded into the
consumers' ABIs from the jar, and a call can resolve to another overload or extension than the
project's sources declare. `kosabiCompareAbi` (which `check` runs) compares each ABI with the real
classes and reports these mismatches, so run it when enabling the property.

## Unknown return-value status

A member that overrides one whose own declaration the ABI classpath does not carry -- a Kosabi
stub stands in for it, or its class is off the classpath -- leaves abi-gen unable to read the
return-value status the member inherits. abi-gen then writes `MustUse`, never laxer than the
class ABI but not necessarily what a class-ABI build writes, and `kosabiCompareAbi` prints the
difference as a soft one (`ABI_SOFT RETURN_VALUE_STATUS`), so its verdict stays MATCH and
nothing fails. A consumer compiled with `-Xreturn-value-checker` can therefore disagree between
this ABI and the classes.

`-Dkosabi.abiValidationMode=error` (or `warn`) enables abi-gen's validation checks instead,
stopping the build (or warning) when abi-gen has to repair an ABI because a dependency is off the
classpath, including upgraded return-value statuses and stub-only descriptor leaks.
Unset, `unknownReturnValueStatus` chooses: `resolved` when no Kotlin compilation of the build
passes `-Xreturn-value-checker`, `mustUse` when one does, with one warning naming the modules. The
default is build-wide: one module's flag flips every module's ABI. The plugin records the flagged
modules in `.gradle/kosabi` of the root project, or under the Gradle user home when that directory
is not writable; with neither writable, the default is `mustUse`, with one warning.
(`-Xreturn-value-checker=disable` passes the flag with the checker off and keeps `resolved`.)

`abiValidationMode` stays off by default because it is not a narrow check. In a `flat` module every
stubbed dependency type or override whose return-value status is upgraded to `MustUse` is reported
-- a `Unit`-returning callback override included, where no consumer could ever disagree -- and so
is an override of a sibling that `flatsi` leaves out of its stand-in list. A build that is green
today can therefore stop. Turn it on when a build's ABIs have to be validated strictly, after
reading how many findings it names: internally, `kosabiCompareAbi`'s `ABI_SOFT RETURN_VALUE_STATUS`
lines list return-value status mismatches without failing anything; otherwise run with
`-Dkosabi.abiValidationMode=warn` or `error` on a throwaway build and read the diagnostics.

The diagnostic names the unreadable class. The fixes, cheapest first: name that project in the
module's mode (`c=flat:b`, or `kosabi { sourceOnlyAbiDeps.add(":b") }`), add it to the module's
stand-ins (`flatsi` with `kosabi-standins/<path with : as _>.txt`, or `standin`, which takes
every sibling source), or give the module a mode whose classpath carries it (`chained`, `wave`).
`header` mode runs no abi-gen, and a draft ABI downgrades missing-dependency errors to warnings,
so `kosabi.draft=true` and the `wave` levels keep building.

Explicit values pass verbatim: on jars that predate the option they fail at the abi-gen
step with `unsupported plugin option: com.facebook.k2.jvm.abi.gen.gradle:unknownReturnValueStatus`,
and an explicit `resolved` on a jar that predates the value fails with abi-gen's value error.
The default instead probes the jar and passes nothing to one that does not accept the value
(with one info line), so older jars keep working. Setting the option through `freeCompilerArgs`
does not work: the plugin passes its own value, and the compiler rejects the option twice.

Detection covers every Kotlin compile task the build configures (JVM, Android, multiplatform,
and JS modules alike, whatever their Kosabi mode); tasks registered after their module's
evaluation are missed. The plugin is not Isolated-Projects-compatible.

## Kept inline bodies and unreadable siblings

A flat ABI cannot read the siblings it stubs, so a kept inline body can call another function than
the full compile does. When a stubbed sibling declares `ifEmpty` in the caller's own package, the
full compile calls that one, but the ABI compile sees only stdlib `ifEmpty` and keeps a body that
calls it. Every consumer then inlines the stdlib call: the build stays green and its classes differ
from a stock build's.

`kosabi.unreadableDeclarations` (on by default) hands abi-gen the public top-level functions and
properties, with their parameter counts, of the siblings that each `flat`, `flat:<deps>`, `flatsi`
and `standin` ABI stubs. A stand-in source's declarations are left out, as the ABI compile reads
them; a stand-in inside the root counts only for its own file, and one outside it for the file
under the root whose path from the root is the longest that its own path ends with, if that file is
a listed sibling's, so copies in a headers tree outside the root count and a copy of an unlisted
file counts for none. A file that appears or goes at such a path reruns the `flatsi` ABI. `chained`,
`wave` and `header` ABIs read every sibling and get nothing. abi-gen then refuses a body whose call
or property read such a declaration could shadow, and the ABI fails with
`KOSABI_UNREADABLE_SHADOWING call=<name> resolved=<declaration> shadowing=<package>` (a draft ABI
gives the function a throwing body and warns). The fixes: add the sibling file that declares the
name to the module's stand-ins (`flatsi`), name the sibling in the module's mode
(`flat:<sibling>`), or give the module a mode that reads every sibling (`chained`).

abi-gen refuses only when a listed function could take the call's arguments: a sibling's
same-named overload with other parameters does not refuse. By default, an abi-gen jar without the
option, or whose option predates parameter counts, gets nothing (an info line per jar), and so does
every ABI when neither the root's `.gradle/kosabi` nor the task's temporary directory takes the
probe's sample file. By default the option also needs a jar whose option description names
`kosabi-unreadable-v2` or a later version: an older jar can refuse a call resolved to the very
declaration its entry lists, so it gets nothing (an info line per jar). When the build sets
`kosabi.unreadableDeclarations=true`, a jar without the option or an unwritable sample fails the
ABI task, and an older jar gets the option with a warning, once per build and jar.

The plugin finds the declarations by a text scan, not a parse: a declaration starts in column 0
outside comments and strings, and `private`, `internal` and `expect` ones are left out. Gaps that
list a declaration a consumer cannot call, so the ABI fails loudly: a multi-line comment between a
declaration and its modifiers, modifiers before a multi-line annotation on the same line,
`@DeprecatedSinceKotlin(hiddenSince = ...)`, and files with a `#!` line or lone carriage-return
line ends. A stand-in on another file system root than the build's (another Windows drive) fails
the ABI task; a module source there is left out of its module's list (an info line). Each module
writes its list (`build/kosabi/top-levels.txt`; each ABI of a multiplatform module its own, beside
its ABI) only when the check is on, and leaves it empty otherwise.

## Compile classpath substitutions

A shell project holds no classes of its own and only re-exports another project, yet its jar can
still wait for that project's compile: Kotlin's `:kotlin-stdlib-jdk7` and `:kotlin-stdlib-jdk8`
hold only a `module-info.class`, compiled against the real `:kotlin-stdlib` jar, so every module
that reads them waits for the full standard library compile.

```
-Pkosabi.compileClasspathSubstitutions=:kotlin-stdlib-jdk7=:kotlin-stdlib,:kotlin-stdlib-jdk8=:kotlin-stdlib
```

In each project where the plugin is active (a Kotlin JVM module, or a multiplatform module listed in
the modes file), Gradle then replaces each shell on every compile classpath (`compileClasspath`
and every `<name>CompileClasspath`) with its project. Runtime classpaths and published variants keep
the shell. The shells and their replacement projects keep their own classpaths, because a shell's
module-info compile reads the shells it requires. The ABI tasks take the entries as an input.

Both sides are project paths of this build. A shell is named once, never replaces itself, and is no
other entry's replacement. After every project is evaluated, and at the latest before any task
runs, each shell must be a Kotlin JVM or Java project with no main sources or resources (in any
language) that re-exports its replacement (an api dependency on it, or on a shell with the same
replacement), since runtime classpaths keep the shell. Its api dependencies must be plain dependencies on its replacement or on a shell with
the same replacement (no configuration, attributes, capabilities, artifacts, excludes or
`isTransitive = false`), or api dependencies of the replacement's JVM variants too, declared the
same way, and its dependency constraints must be the replacement's too.
Otherwise the build fails at configuration time, because the substitution would hide classes or
change versions on the consumers' compile classpaths. The shells' sources are a configuration
input: adding one fails the next build even when it reuses a configuration cache entry.

A shell whose main sources or resources come from a task, or that is not configured in the build
(configure on demand), also fails. Not checked: anything the shell's `jar` task adds beyond its
main source set (another source set's output, such as `java9` beyond its `module-info.class`, or
`jar { from(...) }`). A consumer that compiles its own
`module-info.java` that requires a shell's module no longer finds that module, and javac fails.

## Results

The open-source Kotlin compiler (JetBrains/kotlin 2.4.21; 184 modules, generated into a standalone
Gradle build, 160-core machine, median of 6 clean builds): 49.2 s stock, 20.0 s with `chained` ABIs
(2.46x) and 15.2 s with `flat` ABIs and `kosabi.maxParallelAbis=24` (3.23x). All 21,075 compiled
classes are byte-identical with and without Kosabi.
