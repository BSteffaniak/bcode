//! Generate the path-discovery contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/path-search.bpdl", "path_search.rs");
}
