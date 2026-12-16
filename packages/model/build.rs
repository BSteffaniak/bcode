//! Generate the model-provider contract from its BPDL declaration.

use std::collections::BTreeMap;

use bmux_plugin_schema::codegen_rust::{ImportInfo, ImportMap};

/// BPDL packages the contract imports: alias, schema path and generated crate path.
const IMPORTS: &[(&str, &str, &str)] = &[
    (
        "session",
        "../session/models/bpdl/provider-output.bpdl",
        "::bcode_session_models::bpdl",
    ),
    (
        "history",
        "../session-import/bpdl/session-import.bpdl",
        "::bcode_session_import::bpdl",
    ),
];

fn main() {
    let schema_path = "bpdl/model-provider.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let mut schemas = BTreeMap::new();
    let mut imports = ImportMap::new();
    for (alias, path, crate_path) in IMPORTS {
        println!("cargo:rerun-if-changed={path}");
        let source = std::fs::read_to_string(path).expect("read imported contract");
        let schema = bmux_plugin_schema::compile(&source).expect("compile imported contract");
        schemas.insert((*alias).to_owned(), schema.clone());
        imports.insert(
            (*alias).to_owned(),
            ImportInfo {
                crate_path: (*crate_path).to_owned(),
                schema,
            },
        );
    }
    let source = std::fs::read_to_string(schema_path).expect("read model-provider contract");
    let schema = bmux_plugin_schema::compile_with_imports(&source, &schemas)
        .expect("compile model-provider contract");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join("model_provider.rs"),
        with_service_packages(
            bmux_plugin_schema::codegen_rust::emit_with_imports(&schema, &imports),
            std::iter::once(&schema).chain(schemas.values()),
        ),
    )
    .expect("write generated model-provider contract");
}

/// Append `SERVICE_PACKAGES` to the generated module: the contract's lowered BPDL
/// packages (its own first, then its imports) without documentation, from which a
/// plugin manifest declares the schema JSON callers are bridged through.
fn with_service_packages<'a>(
    mut generated: String,
    schemas: impl IntoIterator<Item = &'a bmux_plugin_schema::ast::Schema>,
) -> String {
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
    let mut packages = serde_json::to_value(packages).expect("lowered contract serializes");
    without_docs(&mut packages);
    generated.push_str(&format!(
        "\n/// The contract's lowered BPDL packages, its own first, without documentation.\n\
         pub const SERVICE_PACKAGES: &str = {:?};\n",
        packages.to_string()
    ));
    generated
}
