//! Generate the agent-profile contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/agent-profile.bpdl", "agent_profile.rs");
}
