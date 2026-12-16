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
        bmux_plugin_schema::codegen_rust::emit_with_imports(&schema, &imports),
    )
    .expect("write generated model-provider contract");
}
