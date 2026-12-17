//! Generate the tool contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/tool.bpdl", "tool.rs");
}
