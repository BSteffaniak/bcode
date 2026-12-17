//! Generate the vox-control contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/vox-control.bpdl", "vox_control.rs");
}
