//! Generate the provider-output contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/provider-output.bpdl", "provider_output.rs");
    bcode_bpdl_build::generate("bpdl/native-delegation.bpdl", "native_delegation.rs");
}
