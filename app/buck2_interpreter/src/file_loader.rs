/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::Arc;

use allocative::Allocative;
use buck2_core::bzl::ImportPath;
use buck2_error::conversion::from_any_with_tag;
use buck2_hash::BuckFixedInsertionMap;
use derivative::Derivative;
use dupe::Dupe;
use starlark::codemap::FileSpan;
use starlark::environment::FrozenModule;
use starlark::eval::FileLoader;
use starlark::values::OwnedFrozenRef;
use starlark::values::ValueOf;
use starlark::values::structs::Struct;

use crate::paths::module::OwnedStarlarkModulePath;
use crate::paths::module::StarlarkModulePath;

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
enum FileLoaderError {
    #[error("`native` in `prelude.bzl` must be a struct")]
    NativeMustBeStruct,
}

#[derive(Default, Clone, Allocative, Debug)]
pub struct LoadedModules {
    /// In the order of the file's `load` statements, which `targets --imports` and the `audit`
    /// commands print.
    pub map: BuckFixedInsertionMap<OwnedStarlarkModulePath, LoadedModule>,
}

/// Written as the paths and then the modules, each as a list, so that the modules are read
/// back as one list of arcs: a module is read with every module it loads below it.
impl pagable::PagableSerialize for LoadedModules {
    fn pagable_serialize(
        &self,
        serializer: &mut dyn pagable::PagableSerializer,
    ) -> pagable::Result<()> {
        let paths: Vec<OwnedStarlarkModulePath> = self.map.keys().cloned().collect();
        let modules: Vec<LoadedModule> = self.map.values().map(Dupe::dupe).collect();
        paths.pagable_serialize(serializer)?;
        modules.pagable_serialize(serializer)
    }
}

impl<'de> pagable::PagableDeserialize<'de> for LoadedModules {
    fn pagable_deserialize<D: pagable::PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        let paths = Vec::<OwnedStarlarkModulePath>::pagable_deserialize(deserializer)?;
        let modules = Vec::<LoadedModule>::pagable_deserialize(deserializer)?;
        Ok(LoadedModules {
            map: paths.into_iter().zip(modules).collect(),
        })
    }
}

impl LoadedModules {
    pub fn imports(&self) -> impl Iterator<Item = &ImportPath> {
        self.map.values().map(|module| match module.path() {
            StarlarkModulePath::LoadFile(p)
            | StarlarkModulePath::JsonFile(p)
            | StarlarkModulePath::TomlFile(p) => p,
            _ => panic!("imports should only be bzl, json, or toml files"),
        })
    }
}

pub trait LoadResolver {
    fn resolve_load(
        &self,
        path: &str,
        location: Option<&FileSpan>,
    ) -> buck2_error::Result<OwnedStarlarkModulePath>;
}

pub struct ModuleDeps(pub Vec<LoadedModule>);

impl ModuleDeps {
    pub fn get_loaded_modules(&self) -> LoadedModules {
        LoadedModules {
            map: self
                .0
                .iter()
                .map(|dep| (dep.path().to_owned(), dep.dupe()))
                .collect(),
        }
    }
}

#[derive(Clone, Dupe, Allocative, Debug, pagable::Pagable)]
#[pagable(overlap_vec)]
pub struct LoadedModule(Arc<LoadedModuleData>);

#[derive(Derivative, Allocative, pagable::Pagable)]
#[derivative(Debug)]
struct LoadedModuleData {
    path: OwnedStarlarkModulePath,
    #[derivative(Debug = "ignore")]
    loaded_modules: LoadedModules,
    #[derivative(Debug = "ignore")]
    env: FrozenModule,
}

impl LoadedModule {
    pub fn new(
        path: OwnedStarlarkModulePath,
        loaded_modules: LoadedModules,
        env: FrozenModule,
    ) -> Self {
        Self(Arc::new(LoadedModuleData {
            path,
            loaded_modules,
            env,
        }))
    }

    pub fn loaded_modules(&self) -> &LoadedModules {
        &self.0.loaded_modules
    }

    pub fn imports(&self) -> impl Iterator<Item = &ImportPath> {
        self.0.loaded_modules.imports()
    }

    pub fn path(&self) -> StarlarkModulePath<'_> {
        self.0.path.borrow()
    }

    pub fn env(&self) -> &FrozenModule {
        &self.0.env
    }

    /// The prelude's `native` struct, whose members are exposed as extra globals when evaluating
    /// `BUCK` files.
    ///
    /// The result borrows this module; use [`OwnedFrozenRef::add_to_heap`] to read the members on
    /// another heap.
    pub fn native_globals_for_buck_files(
        &self,
    ) -> buck2_error::Result<Option<OwnedFrozenRef<'_, ValueOf<'static, Struct<'static>>>>> {
        let Some(native) = self
            .0
            .env
            .get_option_ref("native")
            .map_err(|e| from_any_with_tag(e, buck2_error::ErrorTag::Tier0))?
        else {
            return Ok(None);
        };
        let native = native.try_map(|v| {
            ValueOf::new(v)
                .ok_or_else(|| buck2_error::Error::from(FileLoaderError::NativeMustBeStruct))
        })?;
        Ok(Some(native))
    }
}

pub struct InterpreterFileLoader {
    loaded_modules: LoadedModules,
    info: Arc<dyn LoadResolver>,
}

impl InterpreterFileLoader {
    pub fn new(loaded_modules: LoadedModules, info: Arc<dyn LoadResolver>) -> Self {
        Self {
            loaded_modules,
            info,
        }
    }
}

fn to_diagnostic(err: &buck2_error::Error, id: &str) -> buck2_error::Error {
    buck2_error::buck2_error!(
        buck2_error::ErrorTag::Tier0,
        "UnknownError in {}: {}",
        id,
        err
    )
}

impl InterpreterFileLoader {
    /// Used for looking up modules by id.
    fn find_module(&self, id: StarlarkModulePath) -> buck2_error::Result<&FrozenModule> {
        match self.loaded_modules.map.get(&id) {
            Some(v) => Ok(&v.0.env),
            None => Err(to_diagnostic(
                &buck2_error::buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Should have had an env for {}. had <{:?}>",
                    id,
                    self.loaded_modules.map.keys().collect::<Vec<_>>()
                ),
                &id.to_string(),
            )),
        }
    }
}

impl FileLoader for InterpreterFileLoader {
    /// The Interpreter will call this to resolve and load imports for load()
    /// statements.
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        match self.info.resolve_load(path, None) {
            Ok(import) => Ok(self.find_module(import.borrow())?.dupe()),
            Err(e) => Err(to_diagnostic(&e, path).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use buck2_error::buck2_error;
    use pagable::PagableDeserialize;
    use pagable::PagableSerialize;
    use pagable::testing::TestingDeserializer;
    use pagable::testing::TestingSerializer;
    use starlark::environment::Module;

    use super::*;
    use crate::testing::Buck2TestHeapName;

    struct TestLoadResolver {}

    impl LoadResolver for TestLoadResolver {
        fn resolve_load(
            &self,
            path: &str,
            _location: Option<&FileSpan>,
        ) -> buck2_error::Result<OwnedStarlarkModulePath> {
            match path {
                "//some/package:import.bzl" => Ok(OwnedStarlarkModulePath::LoadFile(
                    ImportPath::testing_new("root//some/package:import.bzl"),
                )),
                "cell1//next/package:import.bzl" => Ok(OwnedStarlarkModulePath::LoadFile(
                    ImportPath::testing_new("cell1//next/package:import.bzl"),
                )),
                "alias2//last/package:import.bzl" => Ok(OwnedStarlarkModulePath::LoadFile(
                    ImportPath::testing_new("cell2//last/package:import.bzl"),
                )),
                _ => Err(buck2_error!(buck2_error::ErrorTag::Tier0, "error")),
            }
        }
    }

    fn resolver() -> Arc<TestLoadResolver> {
        Arc::new(TestLoadResolver {})
    }

    fn env(name: StarlarkModulePath) -> FrozenModule {
        // Test
        // ast-grep-ignore: rust/buck2-no-starlark-module
        Module::with_temp_heap(|m| {
            m.set("name", m.heap().alloc(name.to_string()).to_value());
            m.freeze_named(Buck2TestHeapName::frozen_heap_name())
        })
        .unwrap()
    }

    fn loaded_modules_for(paths: &[&str]) -> LoadedModules {
        let resolver = resolver();
        LoadedModules {
            map: paths
                .iter()
                .map(|path| {
                    let import_path = resolver.resolve_load(path, None).unwrap();
                    let module = LoadedModule::new(
                        import_path.clone(),
                        LoadedModules::default(),
                        env(import_path.borrow()),
                    );
                    (import_path, module)
                })
                .collect(),
        }
    }

    /// The same things that the `TestLoadResolver` supports.
    fn loaded_modules() -> LoadedModules {
        loaded_modules_for(&[
            "//some/package:import.bzl",
            "cell1//next/package:import.bzl",
            "alias2//last/package:import.bzl",
        ])
    }

    #[test]
    fn loaded_modules_are_read_back_in_the_order_of_the_loads() -> pagable::Result<()> {
        let modules = loaded_modules();
        let mut serializer = TestingSerializer::new();
        modules.pagable_serialize(&mut serializer)?;
        let bytes = serializer.finish();
        let read = LoadedModules::pagable_deserialize(&mut TestingDeserializer::new(&bytes))?;

        let paths = |modules: &LoadedModules| {
            modules
                .map
                .iter()
                .map(|(path, module)| {
                    assert_eq!(path.borrow(), module.path());
                    path.to_string()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(&read), paths(&modules));
        assert_eq!(read.map.len(), 3);
        Ok(())
    }

    #[test]
    fn no_resolution() -> buck2_error::Result<()> {
        let path = "some//random:file.bzl".to_owned();
        let loader = InterpreterFileLoader::new(loaded_modules(), resolver());
        match loader.load(&path) {
            Ok(_) => panic!("Expected load failure for {path}"),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains(&path),
                    "Error should reference the failed path: {msg}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn missing_in_loaded_modules() -> buck2_error::Result<()> {
        let path = "cell1//next/package:import.bzl".to_owned();
        let resolver = resolver();
        let id = resolver.resolve_load(&path, None)?;

        let loaded_modules = loaded_modules_for(&[
            "//some/package:import.bzl",
            "alias2//last/package:import.bzl",
        ]);
        let loader = InterpreterFileLoader::new(loaded_modules, resolver);
        match loader.load(&path) {
            Ok(_) => panic!("Expected load failure for {path}"),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("Should have had an env"),
                    "Error should indicate missing module: {msg}"
                );
                let id_str = id.to_string();
                assert!(
                    msg.contains(&id_str),
                    "Error should reference the missing module {id_str}: {msg}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn valid_load() -> buck2_error::Result<()> {
        let path = "cell1//next/package:import.bzl".to_owned();
        let resolver = resolver();
        let id = resolver.resolve_load(&path, None)?.to_string();

        let loader = InterpreterFileLoader::new(loaded_modules(), resolver);
        let loaded = loader.load(&path)?;

        let v = loaded.get("name").unwrap();
        assert_eq!(v.as_ref().value().unpack_str(), Some(id.as_str()));

        Ok(())
    }

    #[test]
    fn valid_find() -> buck2_error::Result<()> {
        let path = "cell1//next/package:import.bzl".to_owned();
        let resolver = resolver();
        let resolved = resolver.resolve_load(&path, None)?;
        let borrow = resolved.borrow();

        let loader = InterpreterFileLoader::new(loaded_modules(), resolver);
        let found = loader.find_module(borrow)?;

        let v = found.get("name").unwrap();
        assert_eq!(
            v.as_ref().value().unpack_str(),
            Some(borrow.to_string().as_str())
        );

        Ok(())
    }
}
