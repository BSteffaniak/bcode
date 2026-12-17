//! Generate the auth-broker contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/auth-broker.bpdl", "auth_broker.rs");
}
