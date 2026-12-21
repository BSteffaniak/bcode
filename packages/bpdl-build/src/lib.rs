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
//! Panics are the error channel: a build script fails the build by panicking.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use std::collections::BTreeSet;

use bmux_plugin_schema::ast::{InterfaceItem, Primitive, Schema, TypeRef};
use bmux_plugin_schema::codegen_rust::{ImportInfo, ImportMap};

/// BPDL packages other contracts import: package id, schema path from the workspace root,
/// and the Rust path of the module its owning crate generates it into.
pub const IMPORTABLE: &[(&str, &str, &str)] = &[
    (
        "bcode.harness",
        "packages/harness/models/bpdl/harness.bpdl",
        "::bcode_harness_models::bpdl",
    ),
    (
        "bcode.judgement",
        "packages/model/bpdl/judgement.bpdl",
        "::bcode_model::judgement_bpdl",
    ),
    (
        "bcode.model_provider",
        "packages/model/bpdl/model-provider.bpdl",
        "::bcode_model::bpdl",
    ),
    (
        "bcode.native_delegation",
        "packages/session/models/bpdl/native-delegation.bpdl",
        "::bcode_session_models::native_delegation_bpdl",
    ),
    (
        "bcode.provider_auth",
        "packages/provider-auth/models/bpdl/provider-auth.bpdl",
        "::bcode_provider_auth_models::provider_auth_bpdl",
    ),
    (
        "bcode.provider_auth_managed",
        "packages/provider-auth/models/bpdl/managed-auth.bpdl",
        "::bcode_provider_auth_models::managed::bpdl",
    ),
    (
        "bcode.session_import",
        "packages/session-import/bpdl/session-import.bpdl",
        "::bcode_session_import::bpdl",
    ),
    (
        "bcode.session_models",
        "packages/session/models/bpdl/provider-output.bpdl",
        "::bcode_session_models::bpdl",
    ),
    (
        "bcode.shell_command_analysis",
        "packages/shell-command-analysis/models/bpdl/shell-command-analysis.bpdl",
        "::bcode_shell_command_analysis_models::bpdl",
    ),
    (
        "bcode.tool",
        "packages/tool/bpdl/tool.bpdl",
        "::bcode_tool::bpdl",
    ),
    (
        "bcode.tui_visual_adapter",
        "packages/plugin/models/bpdl/tui-visual-adapter.bpdl",
        "::bcode_plugin_models::tui_visual::bpdl",
    ),
    (
        "bcode.workflow_contracts",
        "packages/workflow/models/bpdl/workflow-contracts.bpdl",
        "::bcode_workflow_models::bpdl",
    ),
    (
        "bcode.workflow_ui",
        "packages/workflow-ui/models/bpdl/workflow-ui.bpdl",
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
/// [`IMPORTABLE`] nor [`BMUX_IMPORTABLE`], or the output cannot be written.
pub fn generate(schema_path: &str, output: &str) {
    let mut resolver = Resolver::default();
    let (schema, imports) = resolver.load(Path::new(schema_path));
    let browser =
        std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|architecture| architecture == "wasm32");
    let mut generated = if browser {
        bmux_plugin_schema::codegen_rust::emit_types(&schema, &imports)
    } else {
        bmux_plugin_schema::codegen_rust::emit_with_imports(&schema, &imports)
    };
    relax_imported_eq(&schema, &imports, &mut generated);
    let packages =
        std::iter::once(&schema).chain(resolver.reached.iter().map(|(_, schema)| schema));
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

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Where an importable schema's source comes from.
enum Source {
    /// A Bcode schema: its path from the workspace root.
    Workspace(&'static str),
    /// A BMUX schema: the build-script variable naming the path its owning crate publishes.
    Dependency(&'static str),
}

/// Compiles schemas with their imports, remembering every imported package once, in the
/// order first reached.
#[derive(Default)]
struct Resolver {
    reached: Vec<(String, Schema)>,
}

impl Resolver {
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
        let bcode = IMPORTABLE
            .iter()
            .find(|(id, _, _)| *id == package)
            .map(|(_, path, crate_path)| (Source::Workspace(path), *crate_path));
        let bmux = BMUX_IMPORTABLE
            .iter()
            .find(|(id, _, _)| *id == package)
            .map(|(_, variable, crate_path)| (Source::Dependency(variable), *crate_path));
        let Some((source, crate_path)) = bcode.or(bmux) else {
            panic!(
                "BPDL package {package} is not importable; add it to \
                 bcode_bpdl_build::IMPORTABLE (or BMUX_IMPORTABLE for a BMUX crate's)"
            )
        };
        if let Some((_, schema)) = self.reached.iter().find(|(id, _)| id == package) {
            return (schema.clone(), crate_path);
        }
        let (schema, _) = match source {
            Source::Workspace(path) => self.load(&workspace_root().join(path)),
            Source::Dependency(variable) => {
                println!("cargo:rerun-if-env-changed={variable}");
                let path = std::env::var_os(variable).unwrap_or_else(|| {
                    panic!(
                        "BPDL package {package}: {variable} is not set; the importing crate \
                         must depend on the crate that owns it"
                    )
                });
                self.load(Path::new(&path))
            }
        };
        self.reached.push((package.to_owned(), schema.clone()));
        (schema, crate_path)
    }
}

/// A type by its interface and BPDL name.
type TypeKey = (String, String);

/// Drop `Eq` from the generated records and variants that reach a non-`Eq` imported type.
///
/// BMUX's Rust codegen derives `Eq` unless a float (or a handle) reaches a type through its
/// own schema; it assumes every type of another schema is `Eq`. A contract carrying an
/// imported record that holds floats (such as a judgement observation) would then not
/// compile. The imported schemas are at hand here, so the types that reach such a record
/// derive `PartialEq` alone, as BMUX derives for a type holding a float of its own.
fn relax_imported_eq(schema: &Schema, imports: &ImportMap, generated: &mut String) {
    let imported: BTreeMap<String, BTreeSet<TypeKey>> = imports
        .iter()
        .map(|(alias, import)| {
            (
                alias.clone(),
                non_eq_types(&import.schema, &BTreeMap::new()),
            )
        })
        .collect();
    let local = non_eq_types(schema, &imported);
    if local.is_empty() {
        return;
    }
    let mut module = String::new();
    let lines: Vec<&str> = generated.lines().collect();
    let mut relaxed: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    for (index, line) in lines.iter().enumerate() {
        if let Some(name) = line
            .strip_prefix("pub mod ")
            .and_then(|rest| rest.strip_suffix(" {"))
        {
            name.clone_into(&mut module);
            continue;
        }
        let Some(name) = line
            .strip_prefix("    pub struct ")
            .or_else(|| line.strip_prefix("    pub enum "))
            .and_then(|rest| rest.split([' ', '(', '{', ';']).next())
        else {
            continue;
        };
        let reaches = local.iter().any(|(interface, item)| {
            interface.replace(['-', '.'], "_") == module && pascal_case(item) == name
        });
        if !reaches {
            continue;
        }
        for attribute in (0..index).rev() {
            if !lines[attribute].starts_with("    #[") {
                break;
            }
            if lines[attribute].starts_with("    #[derive(") {
                relaxed[attribute] = lines[attribute].replace("PartialEq, Eq, ", "PartialEq, ");
                break;
            }
        }
    }
    let mut text = relaxed.join("\n");
    if generated.ends_with('\n') {
        text.push('\n');
    }
    *generated = text;
}

/// The records and variants of `schema` that a float, a handle or a non-`Eq` imported type
/// reaches. `imported` holds each import alias's non-`Eq` types; an unknown alias names an
/// interface of `schema` itself.
fn non_eq_types(
    schema: &Schema,
    imported: &BTreeMap<String, BTreeSet<TypeKey>>,
) -> BTreeSet<TypeKey> {
    fn reaches(
        ty: &TypeRef,
        interface: &str,
        found: &BTreeSet<TypeKey>,
        imported: &BTreeMap<String, BTreeSet<TypeKey>>,
    ) -> bool {
        match ty {
            TypeRef::Primitive(Primitive::F32 | Primitive::F64)
            | TypeRef::Stream(_)
            | TypeRef::Future(_)
            | TypeRef::Own(_)
            | TypeRef::Borrow(_) => true,
            TypeRef::Primitive(_) | TypeRef::Unit => false,
            TypeRef::Named(name) => found.contains(&(interface.to_owned(), name.clone())),
            TypeRef::Qualified { alias, name } => imported.get(alias).map_or_else(
                || found.contains(&(alias.clone(), name.clone())),
                |types| types.iter().any(|(_, item)| item == name),
            ),
            TypeRef::Option(inner) | TypeRef::List(inner) => {
                reaches(inner, interface, found, imported)
            }
            TypeRef::Map(key, value) | TypeRef::Result(key, value) => {
                reaches(key, interface, found, imported)
                    || reaches(value, interface, found, imported)
            }
            TypeRef::Tuple(items) => items
                .iter()
                .any(|item| reaches(item, interface, found, imported)),
        }
    }
    let mut found = BTreeSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for interface in &schema.interfaces {
            for item in &interface.items {
                let (name, types): (&String, Vec<&TypeRef>) = match item {
                    InterfaceItem::Record(record) => (
                        &record.name,
                        record.fields.iter().map(|field| &field.ty).collect(),
                    ),
                    InterfaceItem::Variant(variant) => (
                        &variant.name,
                        variant
                            .cases
                            .iter()
                            .flat_map(|case| {
                                case.payload
                                    .iter()
                                    .map(|field| &field.ty)
                                    .chain(&case.value)
                            })
                            .collect(),
                    ),
                    InterfaceItem::Newtype(newtype) => (&newtype.name, vec![&newtype.inner]),
                    _ => continue,
                };
                if types
                    .iter()
                    .any(|ty| reaches(ty, &interface.name, &found, imported))
                    && found.insert((interface.name.clone(), name.clone()))
                {
                    changed = true;
                }
            }
        }
    }
    found
}

/// A BPDL name as BMUX's codegen spells its Rust type.
fn pascal_case(name: &str) -> String {
    name.split(['-', '_', '.'])
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect()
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
