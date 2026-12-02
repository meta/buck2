/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use allocative::Allocative;
use buck2_interpreter::extra::InterpreterHostArchitecture;
use buck2_interpreter::extra::InterpreterHostPlatform;
use buck2_interpreter::extra::xcode::XcodeVersionInfo;
use derivative::Derivative;
use pagable::Pagable;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::singleton_heap_name;
use starlark::starlark_module;
use starlark::values::FrozenHeapName;
use starlark::values::OwnedFrozen;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::none::NoneOr;

use crate::interpreter::build_context::BuildContext;

/// The records that `host_info()` returns. In a module of their own for their names, which
/// are what a Starlark program sees: `HostInfo` is also the name of what holds the value.
mod records {
    use either::Either;
    use starlark::values::ValueOf;
    use starlark::values::none::NoneType;
    use starlark::values::record::Record;
    use starlark::values::string::StarlarkStr;

    #[derive(Record)]
    pub(super) struct HostInfo<'v> {
        pub(super) os: ValueOf<'v, HostInfoOs<'v>>,
        pub(super) arch: ValueOf<'v, HostInfoArch<'v>>,
        /// Always true. Kept because user Starlark probes it to tell Buck2 apart from other
        /// evaluators of the same files.
        pub(super) buck2: ValueOf<'v, bool>,
        pub(super) xcode: ValueOf<'v, HostInfoXcode<'v>>,
    }

    #[derive(Record)]
    pub(super) struct HostInfoOs<'v> {
        pub(super) is_linux: ValueOf<'v, bool>,
        pub(super) is_macos: ValueOf<'v, bool>,
        pub(super) is_windows: ValueOf<'v, bool>,
        pub(super) is_freebsd: ValueOf<'v, bool>,
        pub(super) is_unknown: ValueOf<'v, bool>,
    }

    #[derive(Record)]
    pub(super) struct HostInfoArch<'v> {
        pub(super) is_x86_64: ValueOf<'v, bool>,
        pub(super) is_aarch64: ValueOf<'v, bool>,
        pub(super) is_arm: ValueOf<'v, bool>,
        pub(super) is_riscv64: ValueOf<'v, bool>,
        pub(super) is_armeb: ValueOf<'v, bool>,
        pub(super) is_i386: ValueOf<'v, bool>,
        pub(super) is_mips: ValueOf<'v, bool>,
        pub(super) is_mips64: ValueOf<'v, bool>,
        pub(super) is_mipsel: ValueOf<'v, bool>,
        pub(super) is_mipsel64: ValueOf<'v, bool>,
        pub(super) is_powerpc: ValueOf<'v, bool>,
        pub(super) is_ppc64: ValueOf<'v, bool>,
        pub(super) is_unknown: ValueOf<'v, bool>,
    }

    /// Each field is `None` where there is no Xcode.
    #[derive(Record)]
    pub(super) struct HostInfoXcode<'v> {
        pub(super) version_string: ValueOf<'v, Either<NoneType, StarlarkStr>>,
        pub(super) major_version: ValueOf<'v, Either<NoneType, StarlarkStr>>,
        pub(super) minor_version: ValueOf<'v, Either<NoneType, StarlarkStr>>,
        pub(super) patch_version: ValueOf<'v, Either<NoneType, StarlarkStr>>,
        pub(super) build_number: ValueOf<'v, Either<NoneType, StarlarkStr>>,
    }
}

fn new_host_info(
    host_platform: InterpreterHostPlatform,
    host_architecture: InterpreterHostArchitecture,
    xcode_info: Option<&XcodeVersionInfo>,
) -> OwnedFrozen<Value<'static>> {
    OwnedFrozen::build(FrozenHeapName::Singleton(singleton_heap_name!()), |heap| {
        let flag = |x: bool| ValueOf::alloc_frozen(heap, x);

        let os = |x| flag(host_platform == x);
        let os = heap.alloc(records::HostInfoOs {
            is_linux: os(InterpreterHostPlatform::Linux),
            is_macos: os(InterpreterHostPlatform::MacOS),
            is_windows: os(InterpreterHostPlatform::Windows),
            is_freebsd: os(InterpreterHostPlatform::FreeBsd),
            is_unknown: os(InterpreterHostPlatform::Unknown),
        });

        let arch = |x| flag(host_architecture == x);
        let arch = heap.alloc(records::HostInfoArch {
            is_x86_64: arch(InterpreterHostArchitecture::X86_64),
            is_aarch64: arch(InterpreterHostArchitecture::AArch64),
            is_arm: arch(InterpreterHostArchitecture::Arm),
            is_riscv64: arch(InterpreterHostArchitecture::Riscv64),
            is_armeb: flag(false),
            is_i386: arch(InterpreterHostArchitecture::X86),
            is_mips: arch(InterpreterHostArchitecture::Mips),
            is_mips64: arch(InterpreterHostArchitecture::Mips64),
            is_mipsel: flag(false),
            is_mipsel64: flag(false),
            is_powerpc: arch(InterpreterHostArchitecture::PowerPc),
            is_ppc64: arch(InterpreterHostArchitecture::PowerPc64),
            is_unknown: arch(InterpreterHostArchitecture::Unknown),
        });

        let xcode = |sel: fn(&XcodeVersionInfo) -> &String| {
            ValueOf::alloc_frozen(
                heap,
                NoneOr::from_option(xcode_info.map(|info| sel(info).as_str())),
            )
        };
        let xcode = heap.alloc(records::HostInfoXcode {
            version_string: xcode(|x| &x.version_string),
            major_version: xcode(|x| &x.major_version),
            minor_version: xcode(|x| &x.minor_version),
            patch_version: xcode(|x| &x.patch_version),
            build_number: xcode(|x| &x.build_number),
        });

        heap.alloc(records::HostInfo {
            os,
            arch,
            buck2: flag(true),
            xcode,
        })
        .to_value()
    })
}

#[starlark_module]
pub(crate) fn register_host_info(builder: &mut GlobalsBuilder) {
    /// The `host_info()` function is used to get the current OS and processor architecture on the host. The record returned is laid out thusly:
    ///
    /// ```python
    /// HostInfo(
    ///     os=HostInfoOs(
    ///         is_linux=True|False,
    ///         is_macos=True|False,
    ///         is_windows=True|False,
    ///         is_freebsd=True|False,
    ///         is_unknown=True|False,
    ///     ),
    ///     arch=HostInfoArch(
    ///         is_aarch64=True|False,
    ///         is_arm=True|False,
    ///         is_armeb=True|False,
    ///         is_i386=True|False,
    ///         is_mips=True|False,
    ///         is_mips64=True|False,
    ///         is_mipsel=True|False,
    ///         is_mipsel64=True|False,
    ///         is_powerpc=True|False,
    ///         is_ppc64=True|False,
    ///         is_riscv64=True|False,
    ///         is_x86_64=True|False,
    ///         is_unknown=True|False,
    ///     ),
    ///     buck2=True,
    ///     xcode=HostInfoXcode(
    ///         version_string=None|str,
    ///         major_version=None|str,
    ///         minor_version=None|str,
    ///         patch_version=None|str,
    ///         build_number=None|str,
    ///     ),
    /// )
    /// ```
    #[starlark(speculative_exec_safe)]
    fn host_info<'v>(
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, records::HostInfo<'v>>> {
        // Keeping this `speculative_exec_safe` is safe because BuildContext's `HostInfo`,
        // even when evaluated speculatively, is going to be the same across all interpreters
        // that might reuse each other's output.
        let host_info = &BuildContext::from_context(eval)?.host_info;
        ValueOf::new_err(host_info.value.as_ref().add_to_heap(eval.heap()))
    }
}

#[derive(Derivative, Clone, Debug, Allocative, Pagable)]
#[derivative(PartialEq)]
pub struct HostInfo {
    // These first three fields are for equality only, otherwise not used
    pub platform: InterpreterHostPlatform,
    arch: InterpreterHostArchitecture,
    xcode: Option<XcodeVersionInfo>,
    // The actual value which we ignore for equality, which is OK because of above
    #[derivative(PartialEq = "ignore")]
    value: OwnedFrozen<Value<'static>>,
}

impl HostInfo {
    pub(crate) fn new(
        platform: InterpreterHostPlatform,
        arch: InterpreterHostArchitecture,
        xcode: Option<XcodeVersionInfo>,
    ) -> Self {
        let value = new_host_info(platform, arch, xcode.as_ref());
        Self {
            platform,
            arch,
            xcode,
            value,
        }
    }
}
