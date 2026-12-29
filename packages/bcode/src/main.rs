#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[cfg(feature = "allocator-mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn build_info() -> bcode_build_info::BuildInfo {
    let mode = match env!("BCODE_BUILD_MODE") {
        "developer" => bcode_build_info::BuildMode::Developer,
        "distribution" => bcode_build_info::BuildMode::Distribution,
        value => panic!("invalid embedded Bcode build mode: {value}"),
    };
    let commit = env!("BCODE_BUILD_GIT_COMMIT");
    let git = if commit.is_empty() {
        bcode_build_info::GitState::Unavailable
    } else {
        bcode_build_info::GitState::Revision {
            short_commit: commit.to_owned(),
            dirty: env!("BCODE_BUILD_GIT_DIRTY") == "1",
        }
    };
    let built_at = match env!("BCODE_BUILD_TIMESTAMP") {
        "" => None,
        value => Some(
            value
                .parse::<u64>()
                .expect("build script must embed a valid build timestamp"),
        ),
    };
    bcode_build_info::BuildInfo::new(
        env!("CARGO_PKG_VERSION"),
        mode,
        git,
        env!("BCODE_BUILD_DIGEST"),
    )
    .and_then(|info| {
        info.with_diagnostics(
            env!("BCODE_BUILD_TARGET"),
            env!("BCODE_BUILD_PROFILE"),
            env!("BCODE_BUILD_FEATURES")
                .split(',')
                .filter(|feature| !feature.is_empty())
                .map(ToOwned::to_owned)
                .collect(),
            env!("BCODE_BUILD_COMPILER"),
            match env!("BCODE_RELEASE_CHANNEL") {
                "" => None,
                channel => Some(channel.to_owned()),
            },
            built_at,
        )
    })
    .expect("build script must embed valid Bcode build information")
}

/// Stack size for runtime worker and blocking threads.
const RUNTIME_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() {
    // A background shell job's supervisor runs before anything else: no runtime, no logging,
    // no configuration (see `bcode_shell_plugin::job_supervisor`).
    if let Some(code) = bcode_shell_plugin::job_supervisor::process_entry() {
        std::process::exit(code);
    }
    if let Some(code) = bcode_cli::xray_export_process_entry(&build_info()) {
        std::process::exit(code);
    }
    bcode_cli::record_process_entry();
    match bcode_cli::try_run_artifact_id_probe() {
        Ok(true) => return,
        Ok(false) => {}
        Err(_) => {
            eprintln!("artifact identity output unavailable");
            std::process::exit(1);
        }
    }
    if let Err(error) = bcode_cli::try_run_update() {
        eprintln!("error: {error}");
        std::process::exit(i32::from(error.exit_code()));
    }
    // SAFETY: the async runtime does not exist yet, and nothing before it starts a thread.
    unsafe { bcode_cli::anchor_config_environment() };
    // Delegated tool calls nest the tool plugin, managed-session dispatch and the native harness
    // plugin call on one blocking thread; the 2 MiB default overflows in unoptimized builds.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(RUNTIME_THREAD_STACK_BYTES)
        .enable_all()
        .build()
        .expect("failed to build async runtime");
    bcode_cli::record_runtime_ready();
    runtime.block_on(async {
        let build_info = build_info();
        #[cfg(feature = "bundled-plugins")]
        let result = bcode_cli::run_with_static_bundled(
            build_info,
            bcode_bundled_plugins::static_bundled_plugins(),
        )
        .await;
        #[cfg(not(feature = "bundled-plugins"))]
        let result = bcode_cli::run(build_info).await;

        if let Err(error) = result {
            if std::env::args_os().any(|argument| argument == "--json-errors") {
                let diagnostic = bcode_cli::CliDiagnosticError::from_error(&error);
                match serde_json::to_string(&diagnostic) {
                    Ok(json) => eprintln!("{json}"),
                    Err(_) => eprintln!("{{\"schema_version\":1,\"code\":\"cli_failure\",\"phase\":\"operation\",\"message\":\"CLI operation failed.\"}}"),
                }
            } else if !matches!(error, bcode_cli::CliError::PluginCliExit(_)) {
                // A plugin that returns a status has said what there is to say.
                eprintln!("error: {error}");
            }
            std::process::exit(i32::from(error.exit_code()));
        }
    });
}
