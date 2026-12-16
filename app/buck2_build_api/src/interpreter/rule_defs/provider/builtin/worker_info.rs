/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::fmt::Debug;
use std::sync::atomic;
use std::sync::atomic::AtomicU64;

use allocative::Allocative;
use buck2_build_api_derive::internal_provider;
use either::Either;
use starlark::any::ProvidesStaticType;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::values::EmptyList;
use starlark::values::Freeze;
use starlark::values::FreezeError;
use starlark::values::StarlarkPagable;
use starlark::values::Trace;
use starlark::values::UnpackValue;
use starlark::values::Value;
use starlark::values::ValueOf;
use starlark::values::dict::StarlarkDict;
use starlark::values::int::IntView;
use starlark::values::none::NoneType;
use starlark::values::string::StarlarkStr;

use crate as buck2_build_api;
use crate::interpreter::rule_defs::cmd_args::CommandLineArgLike;
use crate::interpreter::rule_defs::cmd_args::StarlarkCmdArgs;
use crate::interpreter::rule_defs::cmd_args::StarlarkCmdArgsView;
use crate::interpreter::rule_defs::cmd_args::cmd_args_like::StarlarkCmdArgsLike;

/// Provider that signals that a rule is a worker tool
#[internal_provider(worker_info_creator)]
#[derive(
    Clone,
    Debug,
    Trace,
    Freeze,
    ProvidesStaticType,
    Allocative,
    StarlarkPagable
)]
#[freeze(validator = validate_worker_info)]
pub struct WorkerInfo<'v> {
    // Command to spawn a new worker
    pub exe: ValueOf<'v, StarlarkCmdArgsView<'v>>,
    /// Environment for the command that spawns the worker.
    env: ValueOf<'v, Either<NoneType, StarlarkDict<'v, StarlarkStr, StarlarkCmdArgsLike>>>,
    // Maximum number of concurrent commands to execute on a worker instance without queuing
    pub concurrency: ValueOf<'v, Either<NoneType, IntView<'v>>>,
    // Whether to always run actions using this worker via the streaming API
    pub streaming: ValueOf<'v, Either<NoneType, bool>>,
    // Bazel remote persistent worker protocol capable worker
    pub supports_bazel_remote_persistent_worker_protocol: ValueOf<'v, bool>,

    pub id: u64,
}

fn next_id() -> u64 {
    static LAST_ID: AtomicU64 = AtomicU64::new(0);
    LAST_ID.fetch_add(1, atomic::Ordering::Relaxed) + 1
}

#[starlark_module]
fn worker_info_creator(globals: &mut GlobalsBuilder) {
    fn WorkerInfo<'v>(
        #[starlark(default = EmptyList)] exe: Value<'v>,
        #[starlark(default = NoneType)] env: ValueOf<
            'v,
            Either<NoneType, StarlarkDict<'v, StarlarkStr, StarlarkCmdArgsLike>>,
        >,
        #[starlark(require = named, default = NoneType)] concurrency: ValueOf<
            'v,
            Either<NoneType, IntView<'v>>,
        >,
        #[starlark(require = named, default = NoneType)] streaming: ValueOf<
            'v,
            Either<NoneType, bool>,
        >,
        #[starlark(require = named, default = false)]
        supports_bazel_remote_persistent_worker_protocol: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ValueOf<'v, WorkerInfo<'v>>> {
        let heap = eval.heap();
        let valid_exe = StarlarkCmdArgs::try_from_value(exe)?;
        let id = next_id();
        Ok(heap.alloc(WorkerInfo {
            exe: ValueOf::alloc(heap, valid_exe),
            env,
            id,
            concurrency,
            streaming,
            supports_bazel_remote_persistent_worker_protocol: heap
                .alloc(supports_bazel_remote_persistent_worker_protocol),
        }))
    }
}

impl<'v> WorkerInfo<'v> {
    pub fn exe_command_line(&self) -> &'v dyn CommandLineArgLike<'v> {
        self.exe.get().as_command_line_arg_like()
    }

    pub fn env(&self) -> buck2_error::Result<Vec<(&'v str, &'v dyn CommandLineArgLike<'v>)>> {
        let Some(env) = self.env.into_option() else {
            return Ok(Vec::new());
        };
        env.iter()
            .map(|entry| {
                let (key, value) = entry?;
                Ok((key.as_str(), value.get()))
            })
            .collect()
    }

    pub fn concurrency(&self) -> buck2_error::Result<Option<usize>> {
        Ok(self
            .concurrency
            .into_option()
            .map(|v| usize::unpack_value_err(v.to_value()))
            .transpose()?)
    }

    pub fn streaming(&self) -> bool {
        self.streaming.into_option().is_some_and(|v| v.get())
    }

    pub fn supports_bazel_remote_persistent_worker_protocol(&self) -> bool {
        self.supports_bazel_remote_persistent_worker_protocol.get()
    }
}

fn validate_worker_info<'v>(info: &WorkerInfo<'v>) -> buck2_error::Result<()> {
    info.concurrency()?;
    if info.exe.get().is_empty() {
        return Err(buck2_error::buck2_error!(
            buck2_error::ErrorTag::Input,
            "Value for `exe` field is an empty command line: `{}`",
            info.exe
        ));
    }
    Ok(())
}
