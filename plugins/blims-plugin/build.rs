//! Generate the Blims contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/blims.bpdl", "blims.rs");
}
