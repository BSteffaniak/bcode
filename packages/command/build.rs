//! Generate the command contract from its BPDL declaration.

fn main() {
    let schema_path = "bpdl/command.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let source = std::fs::read_to_string(schema_path).expect("read command contract");
    let schema = bmux_plugin_schema::compile(&source).expect("compile command contract");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join("command.rs"),
        bmux_plugin_schema::codegen_rust::emit(&schema),
    )
    .expect("write generated command contract");
}
