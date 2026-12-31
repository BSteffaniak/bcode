//! Generate the `bmux/v1` contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/bmux.bpdl", "bmux.rs");
}
