//! Generate the workflow service contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/workflow.bpdl", "workflow.rs");
}
