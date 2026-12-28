//! Generate the contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/elsewhere-sessions.bpdl", "elsewhere_sessions.rs");
}
