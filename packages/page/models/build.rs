//! Generate the page owner's contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/page.bpdl", "page.rs");
}
