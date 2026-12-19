//! Generate the tool contracts from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/tool.bpdl", "tool.rs");
    bcode_bpdl_build::generate("bpdl/admission.bpdl", "admission.rs");
}
