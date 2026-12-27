//! Generate the contracts from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/machine-provider.bpdl", "machine_provider.rs");
    bcode_bpdl_build::generate("bpdl/file-store.bpdl", "file_store.rs");
    bcode_bpdl_build::generate("bpdl/machine-credentials.bpdl", "machine_credentials.rs");
}
