<!-- Source: https://docs.google.com/document/d/1CfCQDCSe6WD4rUr78IbxUlBfffx8ZfGQUfM5SsZ3_rU/ -->

# [RFC] Persistent Modifiers

import { FbInternalOnly } from 'docusaurus-plugin-internaldocs-fb/internal';

*tl;dr:*

- Buck2 cannot enforce "`compiler` depends on `os`" across the whole build, so transitions silently produce incoherent build configurations (for example, selecting an Apple Xcode toolchain version when the OS is Linux).
- Workarounds caused **5 silent WhatsApp iOS regressions in 6 months** and **load-time and memory SEVs** (including **\~50%** slower `fbcode` loads), and they block `buck build <target>` working without extra CLI args.
- **Persistent modifiers** let each constraint declare its conditions and invariants once, and Buck2 re-evaluates them at every `select()`, including after transitions and in library builds.

## Problem

Build settings in our repo depend on other constraints in the configuration.

- C++ `compiler` depends on `os`, and `xcode_version` only applies when `compiler` is `xcode`.
- Optimization levels and sanitizers depend on `build_mode`.
- Android `branch_protection` only applies on `arm64` CPUs.
- Wearables apps derive display capabilities and CPU microarch from `device`.

When a build changes one of these settings (through CLI flags, split transitions, or direct library builds), everything that depends on it should update automatically.

Today, Buck2 does not have one mechanism that handles these dependencies across `PACKAGE` files, CLI flags, transitions, and library builds, so every existing workaround breaks down (see [Where existing solutions fall short](problems.md) for full examples).

- **Transitions have to hardcode repo-wide knowledge and cannot apply to library builds.** When a split or incoming transition changes `os` or `cpu` (such as fat binaries, Android multi-arch APKs, `apple_bundle`'s `minimum_os_version`, and `Antlir` CPU transitions), dependent constraints become mismatched unless the transition manually rewrites every one of them. Direct library builds from local iteration or CI do not get those transitions at all, causing broken builds or cache misses.
- **Legacy conditional modifiers do not apply in transitions and are easy to overwrite by accident.** Because Buck2 resolves conditional modifiers eagerly at top-level targets, transitions immediately invalidate them, forcing WhatsApp and Wearables to maintain fragile custom Starlark transitions. To reach shared targets, teams dump project rules into the root `fbsource/PACKAGE` file, and any unconditional sub-`PACKAGE` modifier (such as pinning `msvc` for Windows) silently wipes out root conditional rules on other OSes.
- **Nested** **`select()`s hurt load speed and leave silent footguns.** Repeating `os` or `build_mode` checks inside nested selects is the only workaround that survives transitions, but any target that forgets to nest can silently evaluate differently than intended, and duplicating selects across thousands of targets inflates memory and load time.

Beyond those workarounds, constraint owners also have no way to enforce basic invariants about when a constraint is meaningful (such as "Android API level only applies when `os` is Android" or "fbcode Clang version is only valid when `runtime` is `fbcode`"). Without enforceable invariants, configurations across the repo accumulate contradictory constraint values that macros and build rules have to reason around.

### Why this is high impact

- Overridden root modifiers and custom transition workarounds cause **silent regressions** whenever a new rule, target wrapper, or constraint lands. WhatsApp iOS hit **5 silent regressions in the past 6 months** alone (<FbInternalOnly>[1](https://www.internalfb.com/diff/D106826779)</FbInternalOnly>, <FbInternalOnly>[2](https://www.internalfb.com/diff/D108206475)</FbInternalOnly>, <FbInternalOnly>[3](https://www.internalfb.com/diff/D121093812)</FbInternalOnly>, <FbInternalOnly>[4](https://www.internalfb.com/diff/D125514276)</FbInternalOnly>, <FbInternalOnly>[5](https://www.internalfb.com/diff/D138137954)</FbInternalOnly>).
- Workarounds degrade build speed, load time, and memory across the entire repo. During buckconfig removal, adding nested `select()`s to compiler flags in `fbcode` macros triggered a <FbInternalOnly>[**SEV3 build-speed regression**](https://www.internalfb.com/sevmanager/view/471894)</FbInternalOnly> that slowed `fbcode` loads by **\~50%**. Later, a change that added `select()`s to every C++ target's linker flags helped push a **\~14k-target** `BUCK` file past the Starlark memory limit, contributing to a <FbInternalOnly>[**SEV2**](https://www.internalfb.com/sevmanager/view/646635)</FbInternalOnly> that blocked Wearables firmware CI for **\~5 days**. Also, root `fbsource/PACKAGE` now carries **60+ order-dependent WhatsApp modifiers** alongside IG, Wearables, ARVR CUDA, and Rustc modifiers, bloating a file loaded by every build.
- These gaps block **Buck2's configuration North Star** of making `buck build <target>` work out of the box, deleting legacy `platform()` targets, and removing modefiles and buckconfigs. Without persistent modifiers, teams cannot collapse combinatorial platforms (for example, Wearables maintains **\~40** **`platform()`** **targets growing toward 100+** for `(device, arch, usage)` combinations) or replace `dev`/`opt` modefiles with single unified modifiers.
- Missing constraint invariants leave the repo with **incoherent configurations** that cause recurring breakages and slow down rule and macro refactoring. For example, unconditional `LLVM` modifiers in `xplat/PACKAGE` and `third-party/PACKAGE` <FbInternalOnly>[leak a Clang 17 constraint onto Android builds](https://fb.workplace.com/groups/fbsource.dev/permalink/3858377437641383/)</FbInternalOnly> that actually compile with NDK LLVM 19. During the LLVM 21 migration, that leaked constraint <FbInternalOnly>[forked ARVR Android configuration hashes](https://www.internalfb.com/tasks/T297447853)</FbInternalOnly> into **\~27-29k RE exec-h/day** of duplicate byte-identical compiles. Other examples include:
  - The same leaked Clang 17 constraint <FbInternalOnly>[forced workaround `select()` branches](https://www.internalfb.com/diff/D80980948)</FbInternalOnly> on Android.
  - `fbcode` GCC platforms carried a hardcoded Clang 17 constraint that <FbInternalOnly>[broke GCC builds whenever a package pinned another Clang version](https://www.internalfb.com/diff/D77278557)</FbInternalOnly>, and an attempt by our Rust partners to <FbInternalOnly>[remove that constraint from GCC platforms](https://www.internalfb.com/diff/D77277617)</FbInternalOnly> broke WhatsApp iOS and had to be reverted.
  - Contradictory configurations that combine `os:android` with `runtime:fbcode` triggered ambiguous `select()` failures and wrong linkage during <FbInternalOnly>[`xplat/folly` unification](https://fb.workplace.com/groups/fbsource.dev/permalink/3834094686736325/)</FbInternalOnly> and <FbInternalOnly>[`xplat/quic` refactors](https://www.internalfb.com/diff/D91073980)</FbInternalOnly>.
  - <FbInternalOnly>[Moving `fbcode` macro logic onto a universal C++ toolchain](https://fb.workplace.com/groups/fbsource.dev/permalink/4125476277598163/)</FbInternalOnly> has required adding synthetic constraints just to identify which configurations match.

## Proposal

Today, Buck2 resolves modifiers eagerly at the top-level target into a flat `constraint_setting -> constraint_value` map and discards the modifiers before any transition runs. With **persistent modifiers**, each configuration instead stores an **ordered list** of modifiers per constraint (ordered from lowest to highest precedence across platform, `PACKAGE`, target, CLI, and transitions) and resolves them lazily at `select()` time.

![Comparison of Configuration today (single resolved value per constraint) versus Configuration with persistent modifiers (default plus ordered modifiers per constraint for compiler)](/img/persistent_modifiers/configuration_comparison.svg)

When a target evaluates a constraint in a `select()`, Buck2 walks that constraint's modifiers in precedence order, skips any entry whose condition is inactive, and resolves to the highest-precedence active modifier. Because modifiers persist across the configured target graph, transitions only set the constraint they own (such as `os`) and every dependent constraint re-evaluates automatically.

### Cross-OS fat binary walkthrough

Consider a cross-OS `release_bundle` built on `linux` that uses a split transition to compile `:my_bin` for `macos` and `windows`. The repo defaults `compiler` by `os`, while `project_foo` wants `clang` on Windows and repo requires `xcode` on macOS builds.

```python
# cfg//cpp/BUCK

constraint(
    name = "compiler",
    values = ["clang", "xcode", "msvc"],
    default = select({
        "cfg//:os[macos]": "xcode",
        "cfg//:os[windows]": "msvc",
        "DEFAULT": "clang",
    }),
)

# root//project_foo/cfg/BUCK

conditional_modifier(
    name = "clang_on_windows",
    modifier = "cfg//cpp:compiler[clang]",
    active = select({
        "cfg//:os[windows]": True,
        "DEFAULT": False,  # Skipped off Windows so does not apply to other OSes
    }),
)

# root//project_foo/PACKAGE

set_cfg_modifiers([
    "root//project_foo/cfg:clang_on_windows",
])

# root//project_foo/BUCK

release_bundle(
    name = "release_bundle",
    # Split transition sets only os=macos and os=windows on :my_bin
    binary = ":my_bin",
)
```

```bash
# Default os is linux
buck2 build root//project_foo:release_bundle
```

![Split transition from release_bundle built on linux into macos and windows builds of my_bin showing compiler resolving to xcode on macos via conditional default and activating clang_on_windows on windows](/img/persistent_modifiers/cross_os_fat_binary_walkthrough.svg)

Each target's configuration resolves at `select()` time as follows:

- On `//project_foo:release_bundle` (built on `linux`), `clang_on_windows` evaluates `active = False` and is skipped while remaining stored in the configuration. `compiler` falls back to `default` and resolves to `clang`.
- On the `macos` split of `:my_bin`, the transition changes only `os` to `macos`. `clang_on_windows` stays skipped, and `compiler`'s conditional `default` re-evaluates to `xcode`.
- On the `windows` split of `:my_bin`, `os` becomes `windows`. `clang_on_windows` activates (`active = True`) and resolves `compiler` to `clang` instead of the repo default `msvc`.

<div id="basic-api" className="anchorWithStickyNavbar"></div>
<div id="default" className="anchorWithStickyNavbar"></div>

### Core API primitives

The walkthrough above uses two core primitives of the basic API. The third, `active`, scopes constraints that only apply in specific contexts and is covered in the next section.

- A `constraint()`'s **conditional** **`default`** accepts a `select()` (as on `compiler` above). This gives the repo one source of truth for dependent defaults while still letting projects override the value where valid.
- A persistent **`conditional_modifier()`** lets projects define scoped overrides (as with `clang_on_windows` above) without modifying the constraint definition or clobbering other OSes. Setting `active = False` skips only that modifier so lower-precedence `PACKAGE` modifiers or `default` still apply, and it does not make the target constraint inactive.

<div id="invariant" className="anchorWithStickyNavbar"></div>
<div id="compatibility" className="anchorWithStickyNavbar"></div>

### Active constraints and incompatibility

Some constraints only apply in specific contexts. For example, `xcode_version` is only meaningful when `compiler` is `xcode`. Constraints express this with an `active` attribute.

```python
# cfg//cpp/BUCK

constraint(
    name = "xcode_version",
    values = ["stable", "staging"],
    default = "stable",
    active = select({
        "cfg//cpp:compiler[xcode]": True,
        "DEFAULT": False,
    }),
)
```

When `compiler` is not `xcode`, `active` supersedes `default` and any explicit modifier (such as a `PACKAGE` setting), so `xcode_version` resolves to the built-in read-only `INACTIVE` value rather than `stable` (it cannot be set as a modifier or in `platform()`). When an invalid combination should fail the build loudly instead of becoming inactive or falling back (such as forbidding `tsan` on Windows or NCCL off Linux), `active` or `per_value_active` can return `select_incompatible("...")`. This keeps hard invariants in the constraint definition instead of spreading `target_compatible_with` across the repo.

See [Advanced API](#advanced-api) for the full API and resolution semantics, and [Configuration identity, deduplication, and modifier collapsing](#configuration-identity-deduplication-and-modifier-collapsing) for how Buck2 avoids configuration splits on shared dependencies.

---

# Advanced API

## Derived constraints

To abstract and reuse common `select()` logic across targets, `derived_constraint()` defines a read-only constraint whose value is computed purely from other constraints. For example, we can expose whether any sanitizer is enabled:

```python
# cfg//BUCK file

derived_constraint(
    name = "is_sanitizer_enabled",
    values = ["yes", "no"],
    value = select({
        "cfg//:sanitizer[none]": "no",
        "DEFAULT": "yes",
    }),
)
```

Attempting to set a `derived_constraint()` as a modifier, transition, or platform constraint produces an error. `derived_constraint()` supports the same constraint-wide `active` attribute as `constraint()` (returning `True`, `False` for `[INACTIVE]`, or `select_incompatible(...)`, and `value` may also return `select_incompatible(...)`), so domain-scoped derived constraints do not need fake `"none"` sentinel values. It does not accept `per_value_active` because there is no modifier list to evaluate. Separating derived constraints from `constraint()` keeps `default` unambiguous (always an overridable fallback).

`derived_constraint()` also serves as the escape hatch for the rare case where a constraint genuinely needs both decentralized project-authored `conditional_modifier()` targets and arbitrary value-to-value rewriting (for example, remapping `o3` to `o2` under sanitizers when `default` cannot cover the mapping). In that case, the author defines an input `constraint()` and computes the final read surface in a `derived_constraint()` on top of it.

## Per-value `active` and `[RESET]`

Individual values can be scoped the same way as constraint-wide `active` via `per_value_active`. In our repo, Linux and Windows toolchains often do not have exact matching versions; for example, Clang `17` is available on both Linux and Windows, while Clang `19` is only available on Linux:

```python
# cfg//cpp/BUCK

constraint(
    name = "clang_version",
    values = ["17", "19"],
    active = select({
        "cfg//cpp:compiler[clang]": True,
        "DEFAULT": False,
    }),
    default = select({
        "cfg//:os[linux]": "19",
        "cfg//:os[windows]": "17",
    }),
    per_value_active = {
        # Active on both Linux and Windows whenever compiler is clang
        "17": True,
        "19": select({
            "cfg//:os[linux]": True,
            "DEFAULT": False,
        }),
    },
)
```

On Windows with `compiler[clang]`, `per_value_active` returns `False` for `19`, so a `PACKAGE` modifier set to `:clang_version[19]` is skipped and falls back to `17`. Whenever `compiler` is not `clang` (such as `msvc` on Windows or `xcode` on macOS), constraint-wide `active` resolves `clang_version` to `INACTIVE`. `default` must also produce an accepted value, so a `default` of `19` on Windows would be a build error in `clang_version`'s definition rather than a silent fallback.

Individual values in `per_value_active` can also return `select_incompatible(...)` when a specific value should fail loudly instead of falling back (for example, forbidding `tsan` on Windows):

```python
# cfg//BUCK

constraint(
    name = "sanitizer",
    values = ["asan", "tsan", "ubsan", "none"],
    default = "none",
    per_value_active = {
        "tsan": select({
            "cfg//:os[windows]": select_incompatible(
                "TSAN is not supported on Windows",
            ),
            "DEFAULT": True,
        }),
    },
)
```

The same pattern enforces hard OS invariants on `compiler` itself (where an invalid OS/compiler pairing should fail loudly rather than fall back, unlike compiler versions such as `clang_version`):

```python
# cfg//cpp/BUCK

constraint(
    name = "compiler",
    values = ["clang", "xcode", "msvc"],
    default = select({
        "cfg//:os[macos]": "xcode",
        "cfg//:os[windows]": "msvc",
        "DEFAULT": "clang",
    }),
    per_value_active = {
        "xcode": select({
            "cfg//:os[macos]": True,
            "DEFAULT": select_incompatible("Xcode is only supported on macOS"),
        }),
        "msvc": select({
            "cfg//:os[windows]": True,
            "DEFAULT": select_incompatible("MSVC is only supported on Windows"),
        }),
        "clang": select({
            "cfg//:os[macos]": select_incompatible("macOS builds require Xcode"),
            "DEFAULT": True,
        }),
    },
)
```

Because `compiler` rejects `clang` on macOS via `select_incompatible(...)`, a cross-OS project that wants `clang` on Windows still scopes its override with `conditional_modifier()` and `active = False` off Windows (as in `clang_on_windows` above), so the macOS split skips the override and resolves to `xcode` instead of failing compatibility.

### Resetting to conditional default (`[RESET]`)

When a parent `PACKAGE` file pins a specific value, a sub-package or CLI user may want to undo that override so the constraint follows its conditional `default` again rather than hardcoding another value. Users and sub-packages can reset back to the conditional default using the built-in `constraint[RESET]` modifier (for example, `cfg//cpp:compiler[RESET]`).

## Resolution semantics

### Precedence order

Modifiers for each constraint are stored in an ordered list from lowest to highest precedence in the same order modifiers apply today:

1. `platform()` entries (plain `constraint[value]` entries only, sitting just above the constraint's `default`)
2. Root and nested `PACKAGE` modifiers (outermost to innermost)
3. Target modifiers
4. CLI modifiers (`-m`)
5. Transition function modifiers (applied via `ConfigurationInfo.apply()`) (Note: it is known that this ordering has problems and it will likely change in a future RFC)

### Evaluation order

Resolving a constraint `C` in a configuration follows a fixed three-stage sequence. `False` on constraint-wide `active` resolves `C` to `[INACTIVE]`, and `False` on a `conditional_modifier()` or `per_value_active` skips that modifier entry. `select_incompatible(msg)` halts immediately. `default` must always produce a value that `per_value_active` accepts, and any other outcome is a build error in `C`'s definition.

1. **Check constraint-wide** **`active`** **(if specified).** If it returns `False`, stop immediately and resolve `C` to `[INACTIVE]` (the sole path to `[INACTIVE]`, short-circuited so `default` does not need unreachable branches). If it returns `select_incompatible(msg)`, stop immediately and produce that incompatibility. If it returns `True` (or is omitted), continue to step 2.
2. **Evaluate** **`C`'s modifiers from highest to lowest precedence.** Evaluating in reverse precedence order produces the same result as applying modifiers from lowest to highest precedence, while ensuring overridden entries never trigger `select_incompatible(...)` or dependency cycles.
   - If the entry is `constraint[RESET]`, stop and proceed directly to step 3.
   - If the entry is a `conditional_modifier()`, evaluate its `active` predicate (if present): `False` skips the entry and continues to lower-precedence entries, and `select_incompatible(msg)` stops with that incompatibility. Otherwise its `modifier` target is either `constraint[RESET]` (jumps to step 3) or a value `v` (proceeds to the per-value check below).
   - For any produced value `v` (from a direct value modifier, a `platform()` entry, or a `conditional_modifier()`), check `per_value_active[v]` (falling back to `per_value_active["DEFAULT"]` if specified, otherwise `True`): if `True`, resolve `C` to `v` and stop; if `False`, skip the entry and continue to lower-precedence entries; if `select_incompatible(msg)`, stop immediately and produce that incompatibility.
3. **Evaluate** **`default`.** If no modifiers are present, if every entry was skipped, or if an entry jumped to `default` via `[RESET]`, evaluate `C`'s `default` to `v_def` (`select_incompatible(...)` is not allowed in `default`, and an unmatched `select()` is a build error) and check `per_value_active[v_def]`. If `True`, resolve `C` to `v_def`. If `False` or `select_incompatible(msg)`, report a build error in `C`'s definition that names `v_def` and, for `select_incompatible(msg)`, includes `msg`.

### Example: Android multi-arch split transition (`[INACTIVE]` persistence)

For a concrete example of constraint-wide `active` persisting across a split transition, consider an `android_binary` build of `root//project_foo:app_apk` on `x86_64`, which uses a split transition to build its native `:native_lib` dependency for `x86_64` and `arm64`, with an ARM64-only `branch_protection` constraint set to `pac` in `project_foo/PACKAGE`:

```python
# cfg//arm/BUCK

constraint(
    name = "branch_protection",
    values = ["pac", "none"],
    default = "none",
    active = select({
        "cfg//:cpu[arm64]": True,
        "DEFAULT": False,
    }),
)

# root//project_foo/PACKAGE

set_cfg_modifiers([
    "cfg//arm:branch_protection[pac]",
])

# root//project_foo/BUCK

android_binary(
    name = "app_apk",
    # split transition building :native_lib for x86_64 and arm64
    deps = [":native_lib"],
)

cxx_library(
    name = "native_lib",
    ...
)

# Build command
# buck2 build root//project_foo:app_apk -m cfg//:cpu[x86_64]
```

![Comparison of Configuration today (single resolved value per constraint) versus Configuration with persistent modifiers (default plus ordered modifiers per constraint for branch_protection)](/img/persistent_modifiers/branch_protection_comparison.svg)

Because `branch_protection` keeps its stored modifier (`pac`) even when constraint-wide `active` evaluates to `False` at the top-level target, each target in the split resolves automatically:

![Split transition from app_apk built on x86_64 into x86_64 and arm64 builds of native_lib showing branch_protection staying INACTIVE on x86_64 and activating pac (arm64 only) on arm64](/img/persistent_modifiers/android_multi_arch_walkthrough.svg)

- On `//project_foo:app_apk` (built on `x86_64`, where the CPU architecture on the APK itself does not matter) and the `x86_64` split of `:native_lib`, `branch_protection`'s `active` predicate evaluates to `False`, so the constraint resolves to `[INACTIVE]` while keeping `pac` stored in the configuration.
- On the `arm64` split of `:native_lib`, `branch_protection`'s modifiers remain intact while `cpu` becomes `arm64`, so `branch_protection` activates (`active = True`) and resolves to `pac`.

### Selecting on `[INACTIVE]` and reserved names

Targets can select on `INACTIVE` explicitly via `:xcode_version[INACTIVE]` (or reference it in `config_setting()` and `target_compatible_with`) to write an exhaustive `select()` without a catch-all `DEFAULT` branch:

```python
# app//BUCK

cxx_library(
    name = "my_lib",
    compiler_flags = select({
        "cfg//cpp:xcode_version[stable]": ["-Dxcode_stable"],
        "cfg//cpp:xcode_version[staging]": ["-Dxcode_staging"],
        "cfg//cpp:xcode_version[INACTIVE]": [],
    }),
)
```

`INACTIVE` is only available as a value when at least one branch of `active` is `False`. When a constraint resolves to `[INACTIVE]`, any downstream `select()` that omits `[INACTIVE]` fails to match concrete value branches and falls through to `"DEFAULT"`.

Uppercase `DEFAULT`, `RESET`, and `INACTIVE` are reserved and cannot appear in `values`. `constraint[RESET]` is valid only as a modifier and rejected in `platform()`, `select()`, or `config_setting()`.

### Cycle detection

Cycles in the constraint dependency graph are not allowed. Because `default` and `derived_constraint` definitions are static, Buck2 can reject static cycles among them eagerly. However, per-project `conditional_modifier()` targets can introduce cycles that only appear in specific configurations (for example, if a project defines a `conditional_modifier` on constraint `A` that selects on `B` while another modifier on `B` selects on `A`). Buck2 therefore tracks an active evaluation stack during lazy resolution and reports a clear cycle error naming the chain of constraints and modifiers whenever a constraint depends on itself.

### `select_incompatible(...)`

`select_incompatible(...)` is allowed in `constraint.active`, `constraint.per_value_active`, `conditional_modifier.active`, `derived_constraint.active`, and `derived_constraint.value`, and is not allowed in `constraint.default`. `default` also never produces an incompatibility indirectly. When `per_value_active` rejects the value `default` produces, Buck2 reports a build error in the constraint's definition instead. Because constraint resolution is lazy, it only triggers when a target actually evaluates the constraint (via `select()`, `config_setting()`, `target_compatible_with`, or `.eval()`), leaving targets that never read it unaffected (for example, non-NCCL targets on Windows). When triggered by `active` or a modifier's value, it surfaces as standard target incompatibility: compatible-only target patterns skip the target, a split transition fails if a required split is incompatible unless the rule filters incompatible splits, and `.eval()` inside a transition returns an `IncompatibleConstraintInfo`.

### `select()` rules and constraint attribute interactions

`select()` expressions inside `constraint()`, `derived_constraint()`, and `conditional_modifier()` may reference constraint values and pure constraint-only `config_setting()` targets, and cannot reference buckconfig-backed `config_setting()` targets (`values` or `root_values`) for now. Keeping buckconfigs out of configuration rules preserves cell-independent configuration resolution and lets tools like `buck2 audit eval-cfg` evaluate any constraint from the configuration alone. If a `select()` in `default` or `derived_constraint.value` has no matching branch at resolution time, Buck2 reports a standard build error.

- **`conditional_modifier()`** **attributes:** `conditional_modifier()` takes `name`, `modifier`, and the same `active` attribute as `constraint()` (`Select[bool | select_incompatible]`), evaluated lazily at `select()` time. Omitting `active` means always `True`. Unlike legacy `conditional_modifier()`, `modifier` must be a single modifier target (`constraint[value]`, `constraint[RESET]`, or a `configuration_alias()` to one) that already identifies its constraint, not a `select()` or nested dict, so `active` stays the single mechanism for conditionality.
- **`aliases`:** Declared constraint aliases work anywhere a value subtarget works, including `conditional_modifier.modifier`, and `derived_constraint()` supports the same `aliases` attribute. Keys in `per_value_active` must use canonical names from `values` (or `"DEFAULT"`).
- **`allow_trivial_constraint`:** A single-value `constraint()` or `derived_constraint()` with a conditional `active` attribute already has two observable states (its value and `[INACTIVE]`), so it does not require `allow_trivial_constraint = True` (for example, the Wearables `microarch` constraint below).
- **`[INACTIVE]`** **availability:** `constraint[INACTIVE]` is only exposed as a selectable value when at least one branch of `active` is `False`; referencing it on a constraint that can never resolve to `[INACTIVE]` is an error.
- **`execution_modifier`:** Existing `execution_modifier` behavior on `constraint()` remains unchanged for execution platforms.

### Execution platforms

Execution transitions replace the target configuration with execution modifiers from targets and selected execution platform rather than inheriting target-platform modifiers. Target `PACKAGE` modifiers, CLI target modifiers, and persistent `conditional_modifier()` targets therefore do not leak into execution dependencies. Execution platforms can still define their own constraints and conditional defaults independently.

<div id="configurationinfo-and-platforminfo-api-changes" className="anchorWithStickyNavbar"></div>

## `ConfigurationInfo` API and Starlark contract

Under the unified constraint rule, `ConfigurationInfo` exposes `.get()`, mutable 1-arg `.insert(value)`, `.pop(key)`, and `.copy()` (alongside the legacy `.constraints` dict being deprecated). Under this RFC, `ConfigurationInfo` stores an ordered list of modifiers per constraint, `.apply()` replaces `.insert()` for applying modifiers, and `.eval()` resolves a constraint to a value:

- `.eval(constraint)` evaluates the constraint's modifiers (falling back to `default`) together with `active` and `per_value_active`, and returns a distinct `ResolvedConstraintValueInfo` (separate from `ConstraintValueInfo`, with no cross-type `==` or `hash`, so evaluated values cannot be accidentally written back with `.apply()` or collide as dict keys). `ResolvedConstraintValueInfo` exposes explicit `.is_inactive` and `.matches(constraint_value)` methods so `[INACTIVE]` is never overloaded onto `None` alongside unset legacy defaultless constraints. Visibility is checked against the transition's defining package rather than the transitioning user target. If `active` or `per_value_active` returns `select_incompatible(...)`, `.eval()` returns an `IncompatibleConstraintInfo` with that error message. A `default` rejected by `per_value_active` is still a build error. This replaces `.get()`, which we will deprecate and remove.
- `.apply(modifier)` mutates the `ConfigurationInfo` in place (use `.copy()` for split transitions), takes only a `ModifierInfo` provider (covering `constraint[value]`, `constraint[RESET]`, and `conditional_modifier()`, each of which identifies its constraint), and appends it at highest precedence for that constraint, matching how `PACKAGE` and CLI modifiers layer. Dropping earlier entries beneath a modifier that is never skipped (such as `constraint[RESET]` or a value whose `per_value_active` is unconditionally `True`) is purely internal canonicalization. Because evaluating the previous value would trigger lazy resolution, `.apply()` returns `None`. `derived_constraint()` values and `constraint[INACTIVE]` provide no `ModifierInfo`, so they cannot be applied. This replaces `.insert()`, which we will deprecate and remove.
- `.copy_constraint(other, constraint)` copies `constraint`'s full modifier list from `other`, replacing `self`'s modifiers for `constraint` without flattening them through `.eval()`. This covers transitions that forward one constraint from an incoming platform onto a fresh base configuration. Passing a `derived_constraint()` is an error.
- **Removing** **`.pop()`:** For unified constraints, applying `constraint[RESET]` via `.apply()` clears the constraint back to its `default` (and canonicalizes to an empty modifier list), making `.pop()` redundant. We will keep `.pop()` deprecated only for legacy defaultless constraints during migration and remove it once migration completes.

As part of the unified constraint rule rollout, we will migrate transition functions off raw `.constraints` iteration and remove the raw access path so transitions cannot inspect raw modifier lists directly.

### Starlark contract

- **Matcher vs. runtime** **`ConfigurationInfo`:** Today `ConfigurationInfo` serves both as a predicate returned by `config_setting()` and `constraint_value()` and as a runtime configuration on `PlatformInfo.configuration`. The `ConfigurationInfo(constraints = ..., values = ..., root_values = ...)` constructor retains its matcher role and allows `constraint[INACTIVE]` entries inside `config_setting()` matchers. Runtime modifier and evaluation methods (`.eval()`, `.apply()`, and `.copy_constraint()`) apply only to runtime configurations from `PlatformInfo.configuration`, and calling them on a matcher `ConfigurationInfo` is an error.
- **Providers accepted by** **`.apply()`** **and exposed by** **`derived_constraint()`:** `.apply(modifier)` accepts only `ModifierInfo`, so anything that cannot be set is rejected by provider type rather than by a runtime check. `constraint[value]` targets provide both `ConstraintValueInfo` (for `.matches()`) and `ModifierInfo` (for `.apply()`), while `constraint[RESET]` and `conditional_modifier()` targets provide only `ModifierInfo`. A `derived_constraint()` provides `ConstraintSettingInfo` (so `.eval()` can query it), and its value subtargets provide `ConstraintValueInfo` and matcher `ConfigurationInfo` without `ModifierInfo`, so they can be matched but never applied.
- **`ResolvedConstraintValueInfo`:** `.eval(constraint)` returns a `ResolvedConstraintValueInfo` for every unified or derived constraint, an `IncompatibleConstraintInfo` (exposing `.constraint` and `.reason`, with no `.matches()`, `.value`, or `.label`) when resolution hits `select_incompatible(...)`, and `None` only for an unset legacy defaultless constraint. `ResolvedConstraintValueInfo` exposes `.is_inactive` (bool), `.matches(constraint_value)` (bool), `.label` (the resolved value's `ProvidersLabel`, or `None` when inactive), and `.value` (the resolved value string, or `None` when inactive). It supports `==` and `hash` with other `ResolvedConstraintValueInfo` instances while forbidding cross-type equality and hashing with `ConstraintValueInfo`.
- **Visibility and incompatibility in** **`.eval()`:** Visibility is checked on the requested `constraint` target against the transition's defining package (consistent with transition `refs`), not on internal constraints referenced transitively by `default`, `active`, or `per_value_active`. When evaluation hits `select_incompatible(...)`, `.eval()` returns an `IncompatibleConstraintInfo` in both transitions and the BXL inspection API.

## Debugging/visualizing constraints

To keep select-time modifier resolution debuggable, we will update `buck2 audit` commands and CLI diagnostics as follows:

- `buck2 audit configurations` resolves and prints constraints present in the configuration (platform entries or persistent modifiers) by default so output matches what `select()` sees. Constraints that resolve to `[INACTIVE]` are omitted by default, and any constraint whose `active` or `per_value_active` resolves to `select_incompatible(...)` renders its incompatibility inline rather than failing the command. A constraint whose `default` is rejected by `per_value_active` renders that definition error inline the same way. To query an unset conditional-default or `derived_constraint()` target that is not stored in the configuration, use `buck2 audit eval-cfg`.
- `buck2 audit configurations --modifiers` prints the raw ordered modifiers stored in the configuration (for example, to inspect persistent `conditional_modifier()` targets or see why two configuration hashes differ).
- `buck2 audit eval-cfg <cfg> <constraint> --explain` shows constraint-wide `active` (including `[INACTIVE]` or `select_incompatible(...)`), walks each modifier entry from highest to lowest precedence reporting `conditional_modifier.active` and `per_value_active` (matched, skipped, or incompatible), notes whether evaluation reached `default`, and, if `per_value_active` rejected the value `default` produced, reports the definition error.
- **CLI no-op diagnostics (warning by default, gated on** **`W(T)`):** When a user passes a CLI modifier (either a direct value modifier or a `conditional_modifier()`) that is skipped (via `conditional_modifier.active` or `per_value_active`) or targets a constraint resolving to `[INACTIVE]` across *every* requested top-level target, and none of those top-level targets' transitive transition write-sets `W(T)` can mutate the modifier's condition constraints, Buck2 emits a warning by default. Gating on `W(T)` means Buck2 does not have to track where each stored modifier came from, and it still avoids false warnings on split transitions (for example, passing `-m cfg//cpp:clang_version[17]` from macOS when building a cross-platform release bundle). Treating direct value modifiers and `conditional_modifier()` targets uniformly as warnings also keeps multi-OS CLI invocations working (for example, passing both `ios_15` and `macos_13`), while leaving a strict opt-in error mode open as a future option. CLI modifiers that trigger `select_incompatible(...)` (such as `-m cfg//:sanitizer[tsan] -m cfg//:os[windows]`) still fail loudly everywhere without needing this check.

We will also add a BXL API that can inspect stored modifiers, resolution traces, and `select_incompatible(...)` results directly from a configuration (surfacing incompatibility on the returned inspection result rather than aborting the BXL script), mirroring the `audit` commands above.

---

<div id="migrationdeprecation" className="anchorWithStickyNavbar"></div>

# Migration, Deprecation, and Architecture Changes

## Conditional behavior

Persistent modifiers (`constraint()` with conditional `default`, `active`, and `per_value_active`, `derived_constraint()`, and persistent `conditional_modifier()`) provide a single model for conditionality that works across all configuration features. Once this feature ships, we will deprecate and remove two existing mechanisms:

- **Legacy (modifier-resolution-time) conditional modifiers**, which suffer from the problems outlined in [Where existing solutions fall short](problems.md). Existing uses will migrate onto conditional `default`s, `active` / `per_value_active` rules, or the new persistent select-time `conditional_modifier()`. An opt-in `persistent = True` parameter on `conditional_modifier()` switches a target from the legacy dict form to the new persistent `(name, modifier, active)` form so both coexist during migration. Once every legacy use migrates, persistent resolution becomes the only behavior and the `persistent` parameter is removed.
- **`select()`** **inside transition attrs.** Today these have to be double-resolved (pre-transition and post-transition), and the build fails if the two resolutions diverge.

Long term, we would also like to remove the ability to evaluate or read constraints directly inside transition functions (for example, throwing on `.eval()` in transitions while still allowing it in contexts like BXL), since conditionality should not live in local transition functions. We will consider that change at a later time.

## Select resolution semantics

Today, `select` picks the most "refined" key when multiple keys match. For example, if a configuration matches both `linux` and `linux-arm64`, `select` resolves to `linux-arm64`.

With persistent modifiers, refinement becomes less obvious because a single `select` key can hide transitive constraint dependencies (for example, `compiler[xcode]` depends on `os[macos]`). To avoid bundling a repo-wide breaking change into this RFC, refinement will continue to be computed strictly from the constraints directly referenced in each `select` key, ignoring transitive modifier dependencies.

Long term, we still want to switch `select` to match the *first* matching key instead of the most refined key, since refinement encourages fragile select definitions and is unintuitive for users. We will pursue that change in a separate RFC.

## Configuration identity, deduplication, and modifier collapsing

### Why we need modifier collapsing

Today, Buck2 resolves modifiers eagerly at top-level targets into a flat `constraint -> value` map before analysis runs. If `//project_a:bin` and `//project_b:bin` both resolve `compiler` to `clang` on Linux, they get the same configuration key and share one analysis of every common dependency like `//common:folly`.

With persistent modifiers, configurations carry ordered modifier lists so downstream transitions can re-evaluate them. Unconditional modifiers are still easy to canonicalize eagerly. When `default` is a plain string whose `per_value_active` is unconditionally `True` (such as `default = "clang"`), an empty list is identical to `[cfg//cpp:compiler[clang]]`, and any non-skippable modifier (`constraint[RESET]`, a `conditional_modifier()` without `active` whose value's `per_value_active` is unconditionally `True`, or a direct value modifier whose `per_value_active` is unconditionally `True`) can drop all earlier entries for that constraint.

Skippable modifiers (`conditional_modifier()` with `active`, values with conditional `per_value_active`, and conditional `default`s) cannot be simplified eagerly because a downstream transition could flip their condition later. Without collapsing, every `PACKAGE` that adds one of these modifiers carries a distinct modifier list into every shared dependency below it. For example, suppose `//project_a/PACKAGE` sets `clang_on_windows` and `//project_b/PACKAGE` sets nothing, and both build on Linux with a shared dependency on `//common:folly`. Even though `compiler` resolves to `clang` everywhere inside `//common:folly`, the two builds carry `[clang_on_windows]` and `[]` as different configuration keys, splitting `//common:folly` into duplicate analyses, extra daemon memory, and extra non-content-based RE cache misses. By contrast, `//project_a:release_bundle` above an OS split transition genuinely must keep `clang_on_windows` uncollapsed so its Windows split can activate it.

### Why this requires more advanced configuration trimming

Standard whole-constraint configuration trimming (as proposed in the Configuration Trimming RFC) tracks transitive constraint read-sets `R(T)` bottom-up and drops constraints that a subgraph never reads, while keeping every read constraint verbatim. That works for niche constraints that a shared library ignores, whereas hot global constraints like `compiler`, `opt_level`, and `sanitizer` are read by almost every C++ library and would keep their uncollapsed modifier lists (a gap the Configuration Trimming RFC flags as an open question for `select()` defaults).

To deduplicate shared dependencies under persistent modifiers, we need **write-set-aware modifier collapsing**, which builds on the same bottom-up, post-configuration trimming architecture (configuring nodes in the incoming request configuration first, keying analysis and configured-target identity bottom-up, verifying reuse in DICE, and removing configuration names from hashes) and extends it with transition write-sets and per-constraint partial evaluation:

1. **Compute transitive target-transition write-sets** **`W(T)`** **bottom-up from the configured graph.** Buck2 configures each node in the incoming request configuration first and derives `W(T)` dynamically from the constraints each reachable target transition actually mutates, using the change records from the <FbInternalOnly>[Transitions RFC](https://docs.google.com/document/d/1qdmLVZpN9O5kI2dOOUmJ-4ihGJxCfzms4Qs1U-wVsdg/edit?tab=t.ovn4buejybja)</FbInternalOnly> (`cfg_change` / `cfg_replace`), where an unused `constraint_overrides` records an empty write-set. Execution transitions are excluded because they swap to the execution platform rather than mutating the target configuration.
2. **Partially evaluate each kept constraint's modifier list against** **`W(T)`** **before keying analysis.** Unlike whole-constraint trimming, which makes a binary keep-or-drop decision per constraint, collapsing simplifies each kept constraint's modifier stack. Before hashing `T`'s collapsed configuration, if a constraint's constraint-wide `active` only depends on constraints outside `W(T)` and evaluates to `False`, Buck2 collapses the entire constraint to `[INACTIVE]` and drops its modifiers. Otherwise, Buck2 evaluates each constraint `C`'s modifiers from highest to lowest precedence. Whenever an entry `m_i` (its `conditional_modifier.active` and its resulting `per_value_active[v]`) only depends transitively on constraints outside `W(T)`, its outcome is fixed across `T`'s entire transitive subgraph:
   - If `m_i` is skipped (via `conditional_modifier.active` or `per_value_active`), Buck2 drops `m_i` from the list.
   - If `m_i` resolves to an active value `v`, Buck2 replaces `m_i` and all lower-precedence entries `[m_1 .. m_i]` with `[v]` (and drops the list completely if `v` equals a plain constant `default`).
   - If no modifiers remain and `C`'s conditional `default` only depends transitively on constraints outside `W(T)`, Buck2 collapses `C` to that resolved default value `v_def` as well so an unset conditional `default` and an explicit modifier with the same value deduplicate.
3. **Preserve only transition-sensitive entries.** Only entries whose condition constraints (including `per_value_active` and conditional `default`) transitively intersect `W(T)` remain uncollapsed in the collapsed configuration key.

In practice, most shared library subgraphs (such as `//common:folly`) have no target transitions mutating `os`, `build_mode`, or `sanitizer`, so their modifier lists collapse completely to concrete values and achieve full analysis deduplication across packages. Before broad rollout, we will measure both configuration-count growth and bottom-up write-set propagation overhead on representative fbcode and mobile builds. An upcoming RFC will also improve transition safety so that Buck2 rejects unsound transitions up front instead of deduplicating different modifier sets that happen to collapse into the same configuration.

---
