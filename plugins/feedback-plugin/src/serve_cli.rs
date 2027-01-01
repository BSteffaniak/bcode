//! Standalone `bcode feedback serve` command so a shared feedback store can be hosted anywhere.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use bcode_feedback::FeedbackStore;
use bcode_feedback::http_server::{
    FeedbackHttpOptions, StandaloneAuth, standalone_router, system_clock_ms,
};
use clap::{Args, Command};

/// Arguments for `bcode feedback serve`.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Socket address to bind, such as `127.0.0.1:8787`.
    #[arg(long, default_value = "127.0.0.1:8787")]
    pub bind: SocketAddr,
    /// Public origin URL clients address assertions to (defaults to `http://<bind>`).
    #[arg(long)]
    pub origin: Option<String>,
    /// Acknowledge that a non-loopback bind sits behind trusted TLS ingress.
    #[arg(long)]
    pub trusted_tls_ingress: bool,
    /// State directory holding `feedback/feedback.db` and `machines.json`.
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    /// Owner Ed25519 device key as `ID=PUBLIC_KEY` (repeatable).
    #[arg(long = "owner", value_name = "ID=PUBLIC_KEY")]
    pub owners: Vec<String>,
    /// Optional owner-only file containing a static owner bearer token.
    #[arg(long)]
    pub owner_token_file: Option<PathBuf>,
}

/// Clap subcommand definition attached to `bcode feedback`.
#[must_use]
pub fn subcommand() -> Command {
    <ServeArgs as clap::Args>::augment_args(
        Command::new("serve").about(
            "Host a standalone remote feedback service over HTTP (for sharing across machines)",
        ),
    )
}

/// Run the standalone feedback HTTP server until Ctrl-C.
///
/// # Errors
/// Returns an error if arguments, keys, store, or listener setup fails.
pub async fn run(args: ServeArgs) -> Result<(), String> {
    if !args.bind.ip().is_loopback() && !args.trusted_tls_ingress {
        return Err(
            "binding a non-loopback address requires --trusted-tls-ingress behind a TLS proxy"
                .to_owned(),
        );
    }
    let origin = args
        .origin
        .unwrap_or_else(|| format!("http://{}", args.bind));
    let mut owners = BTreeMap::new();
    for entry in &args.owners {
        let (id, key) = entry
            .split_once('=')
            .ok_or_else(|| format!("--owner must be ID=PUBLIC_KEY, got {entry:?}"))?;
        owners.insert(id.trim().to_owned(), key.trim().to_owned());
    }
    let owner_token = match &args.owner_token_file {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            let trimmed = text.trim().to_owned();
            if trimmed.is_empty() {
                return Err(format!("owner token file {} is empty", path.display()));
            }
            Some(trimmed)
        }
        None => None,
    };
    if owners.is_empty() && owner_token.is_none() {
        return Err(
            "provide at least one --owner ID=PUBLIC_KEY or --owner-token-file so the owner can administer the service"
                .to_owned(),
        );
    }
    let state_dir = args
        .state_dir
        .unwrap_or_else(bcode_config::default_state_dir);
    let store = Arc::new(Mutex::new(
        FeedbackStore::open_in_state_dir(&state_dir).map_err(|error| error.to_string())?,
    ));
    let registry_path = state_dir.join("feedback").join("machines.json");
    let auth = Arc::new(StandaloneAuth::open(
        origin,
        owners,
        owner_token.as_deref(),
        Some(registry_path),
        Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        }),
    )?);
    let app = standalone_router(
        store,
        FeedbackHttpOptions::default(),
        auth,
        system_clock_ms(),
    );
    let listener = tokio::net::TcpListener::bind(args.bind)
        .await
        .map_err(|error| format!("cannot bind {}: {error}", args.bind))?;
    eprintln!("feedback service listening on {}", args.bind);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|error| error.to_string())
}
