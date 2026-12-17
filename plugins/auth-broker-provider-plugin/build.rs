//! Generate the auth-broker setup contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/auth-broker-setup.bpdl", "auth_broker_setup.rs");
}
