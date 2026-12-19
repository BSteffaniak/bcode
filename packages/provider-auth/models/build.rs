//! Generate the managed authentication types, the provider-auth host contract and the
//! interactive authentication contract from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/managed-auth.bpdl", "managed_auth.rs");
    bcode_bpdl_build::generate("bpdl/provider-auth.bpdl", "provider_auth.rs");
    bcode_bpdl_build::generate("bpdl/auth.bpdl", "auth.rs");
}
