//! Generate the command contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/command.bpdl", "command.rs");
}
