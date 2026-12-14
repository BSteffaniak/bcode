//! Generate the session-import contract from its BPDL declaration.

fn main() {
    let schema_path = "bpdl/session-import.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let source = std::fs::read_to_string(schema_path).expect("read session-import contract");
    let schema = bmux_plugin_schema::compile(&source).expect("compile session-import contract");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join("session_import.rs"),
        bmux_plugin_schema::codegen_rust::emit(&schema),
    )
    .expect("write generated session-import contract");
}
