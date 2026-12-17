//! Generate the model-provider contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/model-provider.bpdl", "model_provider.rs");
}
