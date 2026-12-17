//! Generate the managed authentication contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/managed-auth.bpdl", "managed_auth.rs");
}
