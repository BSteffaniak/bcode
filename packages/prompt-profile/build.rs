//! Generate the prompt-profile contract from its BPDL declaration.

use std::collections::BTreeMap;

use bmux_plugin_schema::codegen_rust::{ImportInfo, ImportMap};

/// BPDL packages the contract imports: alias, schema path and generated crate path.
const IMPORTS: &[(&str, &str, &str)] = &[
    (
        "model",
        "../model/bpdl/model-provider.bpdl",
        "::bcode_model::bpdl",
    ),
    ("tool", "../tool/bpdl/tool.bpdl", "::bcode_tool::bpdl"),
];

/// Packages the imported contracts import in turn, which the lowered schema JSON callers
/// bridge through must also carry.
const TRANSITIVE: &[&str] = &[
    "../session/models/bpdl/provider-output.bpdl",
    "../session-import/bpdl/session-import.bpdl",
];

fn main() {
    let schema_path = "bpdl/prompt-profile.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let mut schemas = BTreeMap::new();
    let mut imports = ImportMap::new();
    for (alias, path, crate_path) in IMPORTS {
        let schema = compile(path);
        schemas.insert((*alias).to_owned(), schema.clone());
        imports.insert(
            (*alias).to_owned(),
            ImportInfo {
                crate_path: (*crate_path).to_owned(),
                schema,
            },
        );
    }
    let transitive: Vec<_> = TRANSITIVE.iter().map(|path| compile(path)).collect();
    let source = std::fs::read_to_string(schema_path).expect("read prompt-profile contract");
    let schema = bmux_plugin_schema::compile_with_imports(&source, &schemas)
        .expect("compile prompt-profile contract");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join("prompt_profile.rs"),
        with_service_packages(
            bmux_plugin_schema::codegen_rust::emit_with_imports(&schema, &imports),
            std::iter::once(&schema)
                .chain(schemas.values())
                .chain(&transitive),
        ),
    )
    .expect("write generated prompt-profile contract");
}

fn compile(path: &str) -> bmux_plugin_schema::ast::Schema {
    println!("cargo:rerun-if-changed={path}");
    let source = std::fs::read_to_string(path).expect("read imported contract");
    bmux_plugin_schema::compile(&source).expect("compile imported contract")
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
