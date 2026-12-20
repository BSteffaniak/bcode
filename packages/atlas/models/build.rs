//! Generate the Atlas plugin contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/atlas.bpdl", "atlas.rs");
}
