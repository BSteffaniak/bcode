//! Generate the workflow plugin contracts from their BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/workflow-contracts.bpdl", "workflow_contracts.rs");
}
