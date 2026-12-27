//! Native setup is shared with the in-session execution picker.

pub(super) async fn run(
    shell: &mut bcode_tui::TerminalShell,
    no_discovery: bool,
    launch: bcode_tui::TuiLaunchOptions,
) -> Result<bool, super::CliError> {
    let outcome = bcode_tui::run_native_setup_in_shell(shell, no_discovery, Some(launch)).await?;
    let refresh = match outcome {
        bcode_tui::NativeSetupOutcome::Unchanged => false,
        bcode_tui::NativeSetupOutcome::Refresh => true,
        bcode_tui::NativeSetupOutcome::Launch(result) => {
            // A failed start may have created a session. The failure ends the setup, because
            // going back to the choices would be an indirect retry.
            Box::pin(super::launch_setup(shell, result, no_discovery, launch)).await?;
            false
        }
        bcode_tui::NativeSetupOutcome::ExternalApproved(candidate) => {
            // One confirmation: save the recommended model and start chatting.
            super::external_setup::save_recommended_external_model(&candidate)?;
            if !shell.stop_requested() {
                Box::pin(super::super::run_new_session_tui_in_shell(
                    shell, None, launch,
                ))
                .await?;
            }
            false
        }
    };
    if refresh && !shell.stop_requested() {
        let host = super::super::load_cli_plugin_host()?;
        Box::pin(super::select_backend(&host, shell, no_discovery, launch)).await?;
    }
    Ok(true)
}
