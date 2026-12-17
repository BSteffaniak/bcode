//! Generate the session-import contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/session-import.bpdl", "session_import.rs");
}
