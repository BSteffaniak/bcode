//! Generate the inbox contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/inbox.bpdl", "inbox.rs");
}
