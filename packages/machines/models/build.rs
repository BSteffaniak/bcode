//! Generate the contracts from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/machine-provider.bpdl", "machine_provider.rs");
    bcode_bpdl_build::generate("bpdl/file-store.bpdl", "file_store.rs");
    bcode_bpdl_build::generate("bpdl/machine-credentials.bpdl", "machine_credentials.rs");
    bcode_bpdl_build::generate("bpdl/agent-sign-ins.bpdl", "agent_sign_ins.rs");
    bcode_bpdl_build::generate("bpdl/accounts.bpdl", "accounts.rs");
    bcode_bpdl_build::generate("bpdl/machine-runs.bpdl", "machine_runs.rs");
}
