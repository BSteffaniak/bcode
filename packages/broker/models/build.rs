//! Generate the contracts from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/broker.bpdl", "broker.rs");
}
