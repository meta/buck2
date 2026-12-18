# Where existing solutions fall short

import { FbInternalOnly } from 'docusaurus-plugin-internaldocs-fb/internal';

<div id="case-1-always-require--m-cfgncclversionlatest-to-be-used-with--m-sanitizer" className="anchorWithStickyNavbar"></div>

## Requiring `macos` to be used with `xcode`

In theory, we could require every user to pass `xcode` whenever `macos` is used, producing an incompatibility error whenever `macos` runs with `clang` or `msvc`.

```text
//app:bin -> toolchains//:cxx
    is incompatible with cfg//macos#a1b2c3d4 (cfg//cpp:compiler[xcode] unsatisfied), check the target's compatibility attributes
```

However, requiring `-m macos` alongside `-m xcode` on the CLI breaks the UX goal of standalone modifiers (`-m macos` should just work), and passing a macOS compiler flag on the CLI is not possible for a cross-platform release bundle where a single split transition produces `linux`, `macos`, and `windows` configurations.

```bash
# Users have to override the compiler manually on the CLI for the build to work
buck2 build //app:bin \
    -m cfg//:os[macos] \
    -m cfg//cpp:compiler[xcode]

# Impossible for a cross-platform release bundle
buck2 build //app:release_bundle -m ???
```

<div id="case-2-use-conditional-modifiers" className="anchorWithStickyNavbar"></div>

## Root `PACKAGE` conditional modifiers

Conditional modifiers are how modifiers support conditional logic today.

```python
# cfg//cpp/BUCK

conditional_modifier(
    name = "default_compiler",
    modifier = {
        "cfg//:os[macos]": "cfg//cpp:compiler[xcode]",
        "DEFAULT": "cfg//cpp:compiler[clang]",
    },
)

# root//PACKAGE

set_cfg_modifiers(["cfg//cpp:default_compiler"])
```

However, unconditional `PACKAGE` modifiers (such as setting `cfg//cpp:compiler[msvc]`) immediately override root `PACKAGE` conditional modifiers.

```python
# root//project_foo/PACKAGE

set_cfg_modifiers([
    # Overrides root PACKAGE's default_compiler even on macOS
    "cfg//cpp:compiler[msvc]",
])
```

Conditional modifiers also only apply where they are registered, so teams using them for shared or cross-cell targets end up dumping project-specific modifiers into the root `fbsource/PACKAGE` file, bloating a file loaded by every build:

<FbInternalOnly>

```python
# fbsource/PACKAGE
modifiers_list.extend(IG_CONDITIONAL_MODIFIERS)
modifiers_list.extend(WA_CONDITIONAL_MODIFIERS)  # 60+ order-dependent modifiers
modifiers_list.extend(WEARABLE_CONDITIONAL_MODIFIERS)
modifiers_list.extend(ARVR_CUDA_VERSION_MODIFIERS)
modifiers_list.extend(RUSTC_PLATFORM_MODIFIERS)
```

</FbInternalOnly>

Even if that were fixed, modifiers resolve eagerly once at top-level targets before transitions run. A split transition producing `linux`, `macos`, and `windows` configurations therefore inherits the top-level target's already-flattened `compiler` instead of re-evaluating per OS split.

<div id="case-3-use-a-transition-function" className="anchorWithStickyNavbar"></div>

## Transition functions

Transitions today require global context. The release bundle's OS split transition has to know about every OS-dependent constraint (`compiler`, link style, sanitizers, and more) just to produce a valid configuration for each split.

```python
# prelude//transitions/multi_os.bzl

def _multi_os_transition_impl(platform: PlatformInfo, refs: struct) -> dict[str, PlatformInfo]:
    linux_cfg = platform.configuration.copy()
    linux_cfg.insert(refs.linux[ConstraintValueInfo])

    macos_cfg = platform.configuration.copy()
    macos_cfg.insert(refs.macos[ConstraintValueInfo])
    # Must know about every OS-dependent constraint in the repo:
    macos_cfg.insert(refs.xcode[ConstraintValueInfo])
    macos_cfg.insert(refs.static[ConstraintValueInfo])
    macos_cfg.insert(refs.sanitizer_none[ConstraintValueInfo])
    # Breaks whenever a new OS-dependent constraint is added elsewhere.

    windows_cfg = platform.configuration.copy()
    windows_cfg.insert(refs.windows[ConstraintValueInfo])

    return {
        "linux": PlatformInfo(label = platform.label + "_linux", configuration = linux_cfg),
        "macos": PlatformInfo(label = platform.label + "_macos", configuration = macos_cfg),
        "windows": PlatformInfo(label = platform.label + "_windows", configuration = windows_cfg),
    }
```

Transitions also cannot be enforced globally and do not apply to library targets built directly:

```bash
# Direct library builds skip transitions, so compiler stays clang
buck2 build //app:my_lib -m cfg//:os[macos]
```

The prelude's `constraint_overrides` transition has the same limitations and adds a lot of maintenance overhead. For example, suppose a binary overrides its OS to `macos` via `constraint_overrides` (or swaps its platform via `platform_override`):

```python
# app//BUCK

cxx_binary(
    name = "mac_tool",
    constraint_overrides = [
        "cfg//:os[macos]",
        # Still has to manually list every OS-dependent override,
        # and each one must be pre-registered in the global registry:
        "cfg//cpp:compiler[xcode]",
        "cfg//:sanitizer[none]",
    ],
)

# Alternatively, swapping the whole platform drops non-passthrough constraints:
cxx_binary(
    name = "mac_tool_platform",
    platform_override = "cfg//platforms:macos",
)
```

Under the hood, `constraint_overrides` only stamps each listed `ConstraintValueInfo` onto the incoming configuration (or replaces it with `platform_override` while copying only the hardcoded `buck2.passthrough_constraints` allowlist). Setting `cfg//:os[macos]` does not re-evaluate `compiler` or `sanitizer`, so the target still has to list every dependent override manually, while `platform_override` silently drops any incoming modifiers outside `buck2.passthrough_constraints`.

Trying to add conditionality via `select()` inside `constraint_overrides` (or any incoming transition attr) is also unsound. Incoming transitions run to produce the target's post-transition configuration, whereas `select()` on a target attribute is supposed to evaluate against that post-transition configuration, creating a circular dependency. Today, Buck2 papers over this by resolving the `select()` twice (once pre-transition to feed the transition, and again post-transition) and failing the build if the two results diverge. As a result, a `select()` in `constraint_overrides` breaks whenever the transition itself changes a constraint that the `select()` reads (including via `platform_override`), and still cannot react to transitions elsewhere in the graph.

Because transitions cannot read resolved providers from rule attributes, every supported value in `constraint_overrides` and `platform_override` also has to be pre-registered in a repo-wide registry (`buck2.constraints` / `constraint_override_registry`). This makes the registry heavy to maintain and unsuitable for decentralized conditional rules. Like custom transitions, it only runs on rules wired with the transition.

<div id="case-4-use-nested-selects" className="anchorWithStickyNavbar"></div>

## Nested `select()`s

Nesting `os` checks inside the C++ toolchain alias works across transitions:

```python
# toolchains//BUCK

alias(
    name = "cxx",
    actual = select({
        "cfg//:os[macos]": ":xcode_toolchain",
        "DEFAULT": select({
            "cfg//cpp:compiler[msvc]": ":msvc_toolchain",
            "DEFAULT": ":clang_toolchain",
        }),
    }),
)
```

However, this leaves a footgun. Any downstream `select()` directly on `cfg//cpp:compiler[msvc]` silently matches the wrong branch on the `macos` split unless every caller remembers to nest an `os` check first.

```python
# app//BUCK
cxx_library(
    name = "my_lib",
    compiler_flags = select({
        # Footgun: if PACKAGE set compiler[msvc], this still matches on the macos
        # split and passes MSVC flags to Xcode unless every caller also nests os[macos].
        "cfg//cpp:compiler[msvc]": ["/W4"],
        "DEFAULT": ["-Wall"],
    }),
)
```

Deeply nested `select()`s also make `BUCK` files and macros harder to read and maintain across the repo.

Nested `select()`s also carry build-speed and memory costs. Repeating nested selector trees across `BUCK` files and macros inflates coerced target-node memory in DICE and adds Starlark evaluation work during package loading, because every target stores its own copy of the branching logic instead of declaring the relationship once on the constraint. During target configuration, Buck2 then has to evaluate that nested `select()` on every attribute of every target that uses it rather than resolving the constraint once per configuration and matching a flat key.

---
