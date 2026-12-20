//! Generate the model-provider, judgement and model-host contracts from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/model-provider.bpdl", "model_provider.rs");
    bcode_bpdl_build::generate("bpdl/judgement.bpdl", "judgement.rs");
    bcode_bpdl_build::generate("bpdl/model-host.bpdl", "model_host.rs");
}
