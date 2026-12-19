//! Generate the session-search provider contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/session-search.bpdl", "session_search.rs");
}
