//! Generate the feedback contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/feedback.bpdl", "feedback.rs");
}
