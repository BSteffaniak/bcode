//! Generate the provider-output types from their BPDL declaration.

fn main() {
    let schema_path = "bpdl/provider-output.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let source = std::fs::read_to_string(schema_path).expect("read provider-output types");
    let schema = bmux_plugin_schema::compile(&source).expect("compile provider-output types");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join("provider_output.rs"),
        bmux_plugin_schema::codegen_rust::emit(&schema),
    )
    .expect("write generated provider-output types");
}
