//! Generate the SDK's service contracts from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/host-failure.bpdl", "host_failure.rs");
    bcode_bpdl_build::generate(
        "bpdl/interaction-resources.bpdl",
        "interaction_resources.rs",
    );
    bcode_bpdl_build::generate("bpdl/cli-extension.bpdl", "cli_extension.rs");
    bcode_bpdl_build::generate("bpdl/invocation-host.bpdl", "invocation_host.rs");
    bcode_bpdl_build::generate("bpdl/background-job.bpdl", "background_job.rs");
    bcode_bpdl_build::generate("bpdl/prompt-contribution.bpdl", "prompt_contribution.rs");
    bcode_bpdl_build::generate("bpdl/session-status.bpdl", "session_status.rs");
    bcode_bpdl_build::generate("bpdl/tui-host.bpdl", "tui_host.rs");
    bcode_bpdl_build::generate("bpdl/product-host-session.bpdl", "product_host_session.rs");
    bcode_bpdl_build::generate("bpdl/tui-frontend.bpdl", "tui_frontend.rs");
    bcode_bpdl_build::generate(
        "bpdl/tui-frontend-settlement.bpdl",
        "tui_frontend_settlement.rs",
    );
    bcode_bpdl_build::generate("bpdl/workspace-access.bpdl", "workspace_access.rs");
    bcode_bpdl_build::generate("bpdl/delegation-notifiers.bpdl", "delegation_notifiers.rs");
    bcode_bpdl_build::generate("bpdl/settled-turn.bpdl", "settled_turn.rs");
    bcode_bpdl_build::generate(
        "bpdl/session-milestones-host.bpdl",
        "session_milestones_host.rs",
    );
    bcode_bpdl_build::generate(
        "bpdl/session-milestones-policy.bpdl",
        "session_milestones_policy.rs",
    );
}
