#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Build-script generation of Bcode's BPDL service contracts.
//!
//! A contract crate's `build.rs` calls [`generate`] with its schema and the file to write
//! into `OUT_DIR`. Imports resolve through [`IMPORTABLE`] (Bcode's own packages) and
//! [`BMUX_IMPORTABLE`] (packages BMUX crates own), transitively: each imported schema is
//! compiled against its own imports, and the generated module's `SERVICE_PACKAGES` carries
//! every package the contract reaches.
//!
//! No crate reads another crate's directory by a guessed path, so each one builds from its own
//! packaged sources (a vendored build unpacks every crate on its own). The crate that owns an
//! importable schema publishes the schema's path, and the paths of the schemas it imports, as
//! `links` metadata; Cargo passes them to the build scripts of its direct dependents.
//!
//! Panics are the error channel: a build script fails the build by panicking.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use bmux_plugin_schema::ast::Schema;
use bmux_plugin_schema::codegen_rust::{ImportInfo, ImportMap};

/// BPDL packages other contracts import: package id, schema path within the owning crate, and
/// the Rust path of the module that crate generates it into.
///
/// The Rust path names the owning crate, whose manifest must set `links` (to its package name).
/// A contract crate importing one depends on that crate directly (as it must anyway, to name
/// the generated types).
pub const IMPORTABLE: &[(&str, &str, &str)] = &[
    (
        "bcode.composer",
        "bpdl/composer.bpdl",
        "::bcode_plugin_models::composer::bpdl",
    ),
    (
        "bcode.harness",
        "bpdl/harness.bpdl",
        "::bcode_harness_models::bpdl",
    ),
    (
        "bcode.judgement",
        "bpdl/judgement.bpdl",
        "::bcode_model::judgement_bpdl",
    ),
    (
        "bcode.model_provider",
        "bpdl/model-provider.bpdl",
        "::bcode_model::bpdl",
    ),
    (
        "bcode.native_delegation",
        "bpdl/native-delegation.bpdl",
        "::bcode_session_models::native_delegation_bpdl",
    ),
    (
        "bcode.provider_auth",
        "bpdl/provider-auth.bpdl",
        "::bcode_provider_auth_models::provider_auth_bpdl",
    ),
    (
        "bcode.provider_auth_managed",
        "bpdl/managed-auth.bpdl",
        "::bcode_provider_auth_models::managed::bpdl",
    ),
    (
        "bcode.session_import",
        "bpdl/session-import.bpdl",
        "::bcode_session_import::bpdl",
    ),
    (
        "bcode.session_models",
        "bpdl/provider-output.bpdl",
        "::bcode_session_models::bpdl",
    ),
    (
        "bcode.shell_command_analysis",
        "bpdl/shell-command-analysis.bpdl",
        "::bcode_shell_command_analysis_models::bpdl",
    ),
    ("bcode.tool", "bpdl/tool.bpdl", "::bcode_tool::bpdl"),
    (
        "bcode.tui_visual",
        "bpdl/tui-visual.bpdl",
        "::bcode_plugin_models::tui_card::bpdl",
    ),
    (
        "bcode.tui_visual_adapter",
        "bpdl/tui-visual-adapter.bpdl",
        "::bcode_plugin_models::tui_visual::bpdl",
    ),
    (
        "bcode.workflow_contracts",
        "bpdl/workflow-contracts.bpdl",
        "::bcode_workflow_models::bpdl",
    ),
    (
        "bcode.workflow_ui",
        "bpdl/workflow-ui.bpdl",
        "::bcode_workflow_ui_models::bpdl",
    ),
];

/// BPDL packages BMUX crates own that contracts import.
///
/// Each is its package id, the build-script variable naming the schema's path, and the Rust
/// path of the module the owning crate generates it into. The owning crate's build script
/// publishes the path as `links` metadata, which Cargo passes to the build scripts of its
/// direct dependents only: a contract crate importing one depends on the owning crate (as
/// it must anyway, to name the generated types), and this crate does not.
pub const BMUX_IMPORTABLE: &[(&str, &str, &str)] = &[(
    "bmux.tui_input",
    "DEP_BMUX_TUI_TUI_INPUT_BPDL",
    "::bmux_tui::input_contract::bpdl",
)];

/// Generate the contract at `schema_path` (relative to the calling crate) into
/// `OUT_DIR/<output>`.
///
/// A native build gets the full emission (types, identity, clients and provider traits);
/// a browser (`wasm32`) build gets the data types and identity alone, which need no plugin
/// SDK. Both end with `SERVICE_PACKAGES`: the lowered BPDL packages the contract reaches,
/// its own first, without documentation, from which a plugin declares the schema JSON
/// callers are bridged through.
///
/// # Panics
///
/// When a schema cannot be read or does not compile, an import is in neither
/// [`IMPORTABLE`] nor [`BMUX_IMPORTABLE`], an imported schema that the caller does not own
/// has its path published by no direct dependency (a BMUX package needs its owning crate as
/// one), the calling crate owns an importable schema without setting `links`, a variable
/// Cargo sets for build scripts is missing, or the output cannot be written.
pub fn generate(schema_path: &str, output: &str) {
    let mut resolver = Resolver::from_environment();
    let path = resolver.manifest_dir.join(schema_path);
    let (schema, mut imports) = resolver.load(&path);
    // An interface's identity covers every type it reaches, also those that an imported
    // package imports itself. No alias has a dot, so a package id is a key of its own.
    for reached in &resolver.reached {
        let (_, crate_path) = resolver.locate(&reached.package);
        imports
            .entry(reached.package.clone())
            .or_insert_with(|| ImportInfo {
                crate_path: crate_path.to_owned(),
                schema: reached.schema.clone(),
            });
    }
    for interface in &schema.interfaces {
        assert!(
            !bmux_plugin_schema::canonical::interface_contract(&schema, interface, &imports)
                .is_empty(),
            "{}: interface {} has no contract identity; every type it reaches must be declared",
            path.display(),
            interface.name,
        );
    }
    let published = resolver.published(&schema.plugin.plugin_id, &path);
    assert!(
        published.is_empty() || std::env::var_os("CARGO_MANIFEST_LINKS").is_some(),
        "{} owns the importable BPDL package {}: set `links = \"{}\"` in its [package], so the \
         crates importing it learn the schema's path",
        resolver.crate_name,
        schema.plugin.plugin_id,
        resolver.crate_name,
    );
    for (key, path) in published {
        println!("cargo::metadata={key}={}", path.display());
    }
    let browser =
        std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|architecture| architecture == "wasm32");
    let mut generated = if browser {
        bmux_plugin_schema::codegen_rust::emit_types(&schema, &imports)
    } else {
        bmux_plugin_schema::codegen_rust::emit_with_imports(&schema, &imports)
    };
    let packages =
        std::iter::once(&schema).chain(resolver.reached.iter().map(|reached| &reached.schema));
    let _ = write!(
        generated,
        "\n/// The contract's lowered BPDL packages, its own first, without documentation.\n\
         pub const SERVICE_PACKAGES: &str = {:?};\n",
        service_packages(packages)
    );
    let directory = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set"));
    std::fs::write(directory.join(output), generated)
        .unwrap_or_else(|error| panic!("write generated {output}: {error}"));
}

/// The metadata key naming where a package's schema is, as dependents' build scripts see it
/// after `DEP_<LINKS>_`.
fn metadata_key(package: &str) -> String {
    format!(
        "BPDL_{}",
        package.replace(['.', '-'], "_").to_ascii_uppercase()
    )
}

/// The crate an [`IMPORTABLE`] Rust path belongs to.
fn owner(crate_path: &str) -> &str {
    let path = crate_path.trim_start_matches("::");
    path.split_once("::").map_or(path, |(owner, _)| owner)
}

/// An imported package: its id, where its schema is, and the compiled schema.
struct Reached {
    package: String,
    path: PathBuf,
    schema: Schema,
}

/// Compiles schemas with their imports, remembering every imported package once, each after
/// the packages it imports.
struct Resolver {
    /// The crate whose build script runs, and its directory.
    crate_name: String,
    manifest_dir: PathBuf,
    /// Schemas the crate's dependencies publish, by [`metadata_key`].
    dependencies: BTreeMap<String, PathBuf>,
    reached: Vec<Reached>,
}

impl Resolver {
    /// The resolver of the running build script.
    fn from_environment() -> Self {
        let dependencies = std::env::vars_os()
            .filter_map(|(name, path)| {
                let name = name.into_string().ok()?;
                let (_, package) = name.strip_prefix("DEP_")?.split_once("_BPDL_")?;
                Some((format!("BPDL_{package}"), PathBuf::from(path)))
            })
            .collect();
        Self {
            crate_name: std::env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME is set"),
            manifest_dir: std::env::var_os("CARGO_MANIFEST_DIR")
                .expect("CARGO_MANIFEST_DIR is set")
                .into(),
            dependencies,
            reached: Vec::new(),
        }
    }

    /// The metadata this crate publishes for `package`, just loaded from `path`: the paths of
    /// its schema and of every schema it reaches, when the crate owns it and others import it.
    fn published(&self, package: &str, path: &Path) -> Vec<(String, PathBuf)> {
        let owned = IMPORTABLE
            .iter()
            .any(|(id, _, crate_path)| *id == package && owner(crate_path) == self.crate_name);
        if !owned {
            return Vec::new();
        }
        std::iter::once((metadata_key(package), path.to_owned()))
            .chain(
                self.reached
                    .iter()
                    .map(|reached| (metadata_key(&reached.package), reached.path.clone())),
            )
            .collect()
    }

    /// Where the schema of an importable package is, and the Rust path of its module.
    fn locate(&self, package: &str) -> (PathBuf, &'static str) {
        if let Some((_, schema, crate_path)) = IMPORTABLE.iter().find(|(id, _, _)| *id == package) {
            let owner = owner(crate_path);
            let path = if owner == self.crate_name {
                self.manifest_dir.join(schema)
            } else {
                self.dependencies
                    .get(&metadata_key(package))
                    .unwrap_or_else(|| {
                        panic!(
                            "BPDL package {package}: no dependency of {} publishes its schema; \
                             {} must depend on {owner}, which owns it",
                            self.crate_name, self.crate_name
                        )
                    })
                    .clone()
            };
            return (path, crate_path);
        }
        let Some((_, variable, crate_path)) =
            BMUX_IMPORTABLE.iter().find(|(id, _, _)| *id == package)
        else {
            panic!(
                "BPDL package {package} is not importable; add it to \
                 bcode_bpdl_build::IMPORTABLE (or BMUX_IMPORTABLE for a BMUX crate's)"
            )
        };
        println!("cargo:rerun-if-env-changed={variable}");
        let path = std::env::var_os(variable).unwrap_or_else(|| {
            panic!(
                "BPDL package {package}: {variable} is not set; the importing crate \
                 must depend on the crate that owns it"
            )
        });
        (path.into(), crate_path)
    }

    /// Compile the schema at `path` against its imports, and the import map its code is
    /// generated with.
    fn load(&mut self, path: &Path) -> (Schema, ImportMap) {
        println!("cargo:rerun-if-changed={}", path.display());
        let source = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let declared = bmux_plugin_schema::compile(&source)
            .unwrap_or_else(|error| panic!("compile {}: {error}", path.display()));
        let mut schemas = BTreeMap::new();
        let mut imports = ImportMap::new();
        for import in &declared.imports {
            let (package, crate_path) = self.import(&import.plugin_id);
            schemas.insert(import.alias.clone(), package.clone());
            imports.insert(
                import.alias.clone(),
                ImportInfo {
                    crate_path: crate_path.to_owned(),
                    schema: package,
                },
            );
        }
        let schema = bmux_plugin_schema::compile_with_imports(&source, &schemas)
            .unwrap_or_else(|error| panic!("compile {}: {error}", path.display()));
        (schema, imports)
    }

    fn import(&mut self, package: &str) -> (Schema, &'static str) {
        let (path, crate_path) = self.locate(package);
        if let Some(reached) = self
            .reached
            .iter()
            .find(|reached| reached.package == package)
        {
            return (reached.schema.clone(), crate_path);
        }
        let (schema, _) = self.load(&path);
        self.reached.push(Reached {
            package: package.to_owned(),
            path,
            schema: schema.clone(),
        });
        (schema, crate_path)
    }
}

/// The lowered packages as JSON, documentation removed.
fn service_packages<'a>(schemas: impl IntoIterator<Item = &'a Schema>) -> String {
    fn without_docs(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                for (key, field) in fields.iter_mut() {
                    if key == "docs" {
                        *field = serde_json::Value::Array(Vec::new());
                    } else {
                        without_docs(field);
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(without_docs),
            _ => {}
        }
    }
    let packages: Vec<_> = schemas
        .into_iter()
        .map(bmux_plugin_schema::ir::lower)
        .collect();
    let mut packages = serde_json::to_value(packages).expect("lowered packages serialize");
    without_docs(&mut packages);
    packages.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build script's resolver for `crate_name` at `manifest_dir`, seeing what its direct
    /// `dependencies` published.
    fn resolver(
        crate_name: &str,
        manifest_dir: &Path,
        dependencies: &[Vec<(String, PathBuf)>],
    ) -> Resolver {
        Resolver {
            crate_name: crate_name.to_owned(),
            manifest_dir: manifest_dir.to_owned(),
            dependencies: dependencies.iter().flatten().cloned().collect(),
            reached: Vec::new(),
        }
    }

    /// What `crate_name`, unpacked alone at `manifest_dir`, publishes for `package`.
    fn publish(
        crate_name: &str,
        manifest_dir: &Path,
        package: &str,
        source: &str,
        dependencies: &[Vec<(String, PathBuf)>],
    ) -> Vec<(String, PathBuf)> {
        let (_, file, _) = IMPORTABLE.iter().find(|(id, _, _)| *id == package).unwrap();
        let path = manifest_dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, source).unwrap();
        let mut resolver = resolver(crate_name, manifest_dir, dependencies);
        let (schema, _) = resolver.load(&path);
        resolver.published(&schema.plugin.plugin_id, &path)
    }

    /// Crates unpacked in unrelated directories, as vendoring does, import each other's
    /// schemas, and an owner passes on the ones its own schema reaches.
    #[test]
    fn imports_resolve_through_what_dependencies_publish() {
        let vendor = tempfile::tempdir().unwrap();
        let session = publish(
            "bcode_session_models",
            &vendor.path().join("session"),
            "bcode.session_models",
            "plugin bcode.session_models version 1;\n",
            &[],
        );
        let import = publish(
            "bcode_session_import",
            &vendor.path().join("import"),
            "bcode.session_import",
            "plugin bcode.session_import version 1;\n",
            &[],
        );
        let model = publish(
            "bcode_model",
            &vendor.path().join("model"),
            "bcode.model_provider",
            "plugin bcode.model_provider version 1;\n\
             import session = bcode.session_models;\n\
             import history = bcode.session_import;\n",
            &[session, import],
        );
        let importer = vendor.path().join("importer.bpdl");
        std::fs::write(
            &importer,
            "plugin bcode.importer version 1;\nimport model = bcode.model_provider;\n",
        )
        .unwrap();
        // Only the model crate is a direct dependency.
        let mut resolver = resolver("bcode_importer", vendor.path(), &[model]);
        let (_, imports) = resolver.load(&importer);
        assert_eq!(imports["model"].crate_path, "::bcode_model::bpdl");
        let reached: Vec<_> = resolver
            .reached
            .iter()
            .map(|reached| reached.package.as_str())
            .collect();
        assert_eq!(
            reached,
            [
                "bcode.session_models",
                "bcode.session_import",
                "bcode.model_provider"
            ]
        );
        assert_eq!(resolver.published("bcode.importer", &importer), []);
    }

    #[test]
    #[should_panic(expected = "bcode_importer must depend on bcode_tool")]
    fn an_import_no_dependency_publishes_names_the_missing_dependency() {
        let _ = resolver("bcode_importer", Path::new("."), &[]).locate("bcode.tool");
    }
}
