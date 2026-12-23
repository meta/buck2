# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

KotlincProtocol = enum("classic", "kotlincd")

KotlinToolchainInfo = provider(
    doc = "Kotlin toolchain info",
    fields = {
        "annotation_processing_jar": provider_field(typing.Any, default = None),
        "class_loader_bootstrapper": provider_field(typing.Any, default = None),
        "compile_kotlin": provider_field(typing.Any, default = None),
        # The Kotlin compiles' counterpart of `JavaToolchainInfo.compile_time_read_marker`.
        "compile_time_read_marker": provider_field(Dependency | None, default = None),
        "dep_files": provider_field(typing.Any, default = None),
        "enable_incremental_compilation": provider_field(typing.Any, default = None),
        # Whether incremental kotlinc rounds compile in full when the compiler arguments change
        # and have the incremental compiler compute classpath changes when the classpath order
        # changes. Off restores the behaviour that tracks neither.
        "incremental_input_tracking": provider_field(bool, default = True),
        "java_binary_for_kotlincd": provider_field(typing.Any, default = None),
        "jvm_abi_gen_plugin": provider_field(typing.Any, default = None),
        "kapt_base64_encoder": provider_field(typing.Any, default = None),
        "kosabi_abi_validation_mode": provider_field(str, default = "off"),
        # Lets source_only library actions compile incrementally while the applicability plugin runs.
        "kosabi_applicability_incremental": provider_field(bool, default = False),
        "kosabi_applicability_plugin": provider_field(typing.Any, default = None),
        # Reduces the applicability classpath to class names and Kotlin facade metadata; see
        # AvailabilityJars. Without it, the full compile reads the dependencies' ABI jars.
        "kosabi_availability_jars": provider_field(typing.Any, default = None),
        "kosabi_jvm_abi_gen_k2_plugin": provider_field(typing.Any, default = None),
        # `option=value` pairs for the K2 JVM ABI gen plugin of source-only ABI actions.
        "kosabi_jvm_abi_gen_options": provider_field(list[str], default = []),
        "kosabi_kept_body_stub_check": provider_field(bool, default = True),
        "kosabi_shallow_class_usage": provider_field(bool, default = False),
        "kosabi_stubgen_engine": provider_field(str, default = "kotlinc"),
        "kosabi_stubs_gen_k2_plugin": provider_field(typing.Any, default = None),
        "kotlin_error_handler": provider_field(typing.Any, default = None),
        "kotlin_home_libraries": provider_field(typing.Any, default = None),
        "kotlin_stdlib": provider_field(typing.Any, default = None),
        "kotlin_version": provider_field(str),
        "kotlinc": provider_field(typing.Any, default = None),
        "kotlinc_protocol": provider_field(typing.Any, default = None),
        "kotlincd": provider_field(typing.Any, default = None),
        # A `JvmAotConfig`: one-shot kotlincd JVMs start from its launcher runtime, with its Java AOT cache.
        # None: classpath launch.
        "kotlincd_aot": provider_field(typing.Any, default = None),
        "kotlincd_debug_port": provider_field(typing.Any, default = None),
        "kotlincd_debug_target": provider_field(typing.Any, default = None),
        "kotlincd_jvm_args": provider_field(typing.Any, default = None),
        "kotlincd_jvm_args_target": provider_field(typing.Any, default = None),
        "kotlincd_main_class": provider_field(typing.Any, default = None),
        # Temporary A/B experiment: targets in the `kotlincd_small_action_ab_target_percent` arm get
        # `kotlincd_small_action_jvm_args` on compiles of at most `kotlincd_small_action_ab_max_srcs` sources, or on
        # every compile when that is `None`.
        "kotlincd_small_action_ab_max_srcs": provider_field(int | None, default = None),
        "kotlincd_small_action_ab_target_percent": provider_field(int | None, default = None),
        # Source archive basenames (e.g. small generated `.src.zip` files) that do not disqualify a compile from
        # `kotlincd_small_action_jvm_args`. Each allowlisted archive still counts as one source toward
        # `kotlincd_small_action_max_srcs` regardless of how many files it holds; other `.srcjar`/`.zip`/`.jar`
        # inputs keep the full JIT.
        "kotlincd_small_action_allowed_src_archives": provider_field(list[str], default = []),
        # JVM arguments for kotlincd runs outside persistent workers (remote execution) of compiles with at most
        # `kotlincd_small_action_max_srcs` sources: such a JVM lives a few seconds and spends most of its CPU in the JIT.
        "kotlincd_small_action_jvm_args": provider_field(list[str], default = []),
        "kotlincd_small_action_max_srcs": provider_field(int, default = 0),
        "kotlincd_worker": provider_field(typing.Any, default = None),
        # The same for a target's library action only (`library_ksp_options`). Empty by default.
        "library_ksp_options": provider_field(dict[str, list[str]], default = {}),
        # Whether kotlincd replaces read-only outputs before an incremental round: Buck2 leaves a failed
        # run's outputs read-only under `buck2.readonly_outputs`.
        "reclaim_read_only_outputs": provider_field(bool, default = False),
        "rokoko_compiler_bin": provider_field(typing.Any, default = None),
        "rokoko_compiler_driver": provider_field(typing.Any, default = None),
        "rokoko_compiler_mode": provider_field(str, default = "off"),
        "rokoko_compiler_shadow_stderr_summary": provider_field(bool, default = False),
        "rokoko_compiler_shadow_timeout_ms": provider_field(int, default = 30000),
        "rokoko_compiler_supported_compiler_plugins": provider_field(list[str], default = []),
        "rokoko_compiler_target_percent": provider_field(int, default = 0),
        "rokoko_compiler_target_prefixes": provider_field(list[str], default = []),
        "rokoko_compiler_targets": provider_field(list[str], default = []),
        "rokoko_kosabi_bin": provider_field(typing.Any, default = None),
        "rokoko_kosabi_ksp2_aot_cache": provider_field(typing.Any, default = None),
        "rokoko_kosabi_ksp2_launcher_runtime": provider_field(typing.Any, default = None),
        "rokoko_kosabi_ksp2_runner": provider_field(typing.Any, default = None),
        "rokoko_kosabi_mode": provider_field(str, default = "off"),
        "rokoko_kosabi_runner": provider_field(typing.Any, default = None),
        "rokoko_kosabi_supported_compiler_plugins": provider_field(list[str], default = []),
        "rokoko_kosabi_target_percent": provider_field(int, default = 0),
        "rokoko_kosabi_target_prefixes": provider_field(list[str], default = []),
        "rokoko_kosabi_targets": provider_field(list[str], default = []),
        "rokoko_kosabi_tier1_serve_percent": provider_field(int, default = 0),
        "rokoko_kosabi_tier1_serve_target_prefixes": provider_field(list[str], default = []),
        "rokoko_kosabi_tier1_serve_targets": provider_field(list[str], default = []),
        "rokoko_kosabi_tier2_serve_percent": provider_field(int, default = 0),
        "rokoko_kosabi_tier2_serve_target_prefixes": provider_field(list[str], default = []),
        "rokoko_kosabi_tier2_serve_targets": provider_field(list[str], default = []),
        "rokoko_kosabi_timeout_ms": provider_field(int, default = 0),
        # Populated together only when the split Tier 2 action is explicitly enabled.
        "rokoko_split_ksp2_abi_runner": provider_field(typing.Any, default = None),
        "rokoko_stubgen_cli": provider_field(typing.Any, default = None),
        "rokoko_stubgen_so": provider_field(typing.Any, default = None),
        # Optional sampled library KSP options (`processor -> (per_mille, options)`): given only to
        # targets whose deterministic label hash falls in `[0, per_mille)` mod 1000. Kept separate
        # from `library_ksp_options` so manual options still reach out-of-sample targets.
        "sampled_library_ksp_options": provider_field(dict[str, (int, list[str])], default = {}),
        "semanticdb_kotlinc": provider_field(typing.Any, default = None),
        "semanticdb_sourceroot": provider_field(typing.Any, default = None),
        # KSP processor name (`KSP:<provider class>`) -> `option=value` pairs given to KSP only in the
        # source-only ABI action of a target that runs that processor. Empty by default.
        "source_only_abi_ksp_options": provider_field(dict[str, list[str]], default = {}),
        "track_class_usage_plugin": provider_field(typing.Any, default = None),
        "track_files_which_skipped_compilation": provider_field(bool, default = False),
        "typechecker_cli": provider_field(typing.Any, default = None),
        "typechecker_enabled": provider_field(bool, default = False),
        # The standalone Ksp2Runner (`DefaultInfo` jar), the `JvmLauncherRuntimeInfo` that starts it and an optional
        # `JvmAotCacheInfo` for the `[typecheck]` subtarget's own full-mode KSP2 action. Without a runner or a launcher
        # runtime, `[typecheck]` reads KSP output from the library compile instead.
        "typechecker_ksp2_aot_cache": provider_field(typing.Any, default = None),
        "typechecker_ksp2_launcher_runtime": provider_field(typing.Any, default = None),
        "typechecker_ksp2_runner": provider_field(typing.Any, default = None),
        "typechecker_wrapper": provider_field(typing.Any, default = None),
    },
)
