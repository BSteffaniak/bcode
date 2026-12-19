//! Generate the managed authentication types and the provider-auth host contract from their
//! BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/managed-auth.bpdl", "managed_auth.rs");
    bcode_bpdl_build::generate("bpdl/provider-auth.bpdl", "provider_auth.rs");
}
