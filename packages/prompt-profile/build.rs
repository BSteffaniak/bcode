//! Generate the prompt-profile contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/prompt-profile.bpdl", "prompt_profile.rs");
}
