//! Generate code review's service contracts from their BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/code-review.bpdl", "code_review.rs");
}
