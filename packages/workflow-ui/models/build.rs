//! Generate the workflow UI's data from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/workflow-ui.bpdl", "workflow_ui.rs");
}
