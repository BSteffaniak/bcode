//! Generate the host-failure observer contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/host-failure.bpdl", "host_failure.rs");
}
