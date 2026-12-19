//! Generate the model-provider and judgement contracts from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/model-provider.bpdl", "model_provider.rs");
    bcode_bpdl_build::generate("bpdl/judgement.bpdl", "judgement.rs");
}
