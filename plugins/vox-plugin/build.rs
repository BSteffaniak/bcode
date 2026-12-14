//! Generate the vox-control contract from its BPDL declaration.

fn main() {
    let schema_path = "bpdl/vox-control.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let source = std::fs::read_to_string(schema_path).expect("read vox-control contract");
    let schema = bmux_plugin_schema::compile(&source).expect("compile vox-control contract");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join("vox_control.rs"),
        bmux_plugin_schema::codegen_rust::emit(&schema),
    )
    .expect("write generated vox-control contract");
}
