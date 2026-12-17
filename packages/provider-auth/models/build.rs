//! Generate the managed authentication types from their BPDL declaration.

fn main() {
    let schema_path = "bpdl/managed-auth.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let source = std::fs::read_to_string(schema_path).expect("read managed-auth types");
    let schema = bmux_plugin_schema::compile(&source).expect("compile managed-auth types");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    // A browser build only reads these values: generate the data types alone, without the
    // plugin SDK (which needs a native runtime).
    let generated = if std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|arch| arch == "wasm32") {
        bmux_plugin_schema::codegen_rust::emit_types(&schema, &Default::default())
    } else {
        bmux_plugin_schema::codegen_rust::emit(&schema)
    };
    std::fs::write(output.join("managed_auth.rs"), generated)
        .expect("write generated managed-auth types");
}
