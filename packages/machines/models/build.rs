//! Generate the machine provider contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/machine-provider.bpdl", "machine_provider.rs");
}
