//! Generate the harness contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/harness.bpdl", "harness.rs");
}
