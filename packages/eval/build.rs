//! Generate the SDK evaluation artifact contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/sdk-artifact.bpdl", "sdk_artifact.rs");
}
