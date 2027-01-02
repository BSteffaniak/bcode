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
use bcode_feedback::remote::validate_origin;
use bcode_feedback_models::ReportPolicy;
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
    /// Maximum new items filed per machine session before holding (default: 3).
    #[arg(long)]
    pub max_new_per_session: Option<u32>,
    /// Maximum new items filed per rolling 24h across all machines before holding (default: 20).
    #[arg(long)]
    pub max_new_per_day: Option<u32>,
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

/// Canonicalize and validate the server's public origin and report policy from `args`.
///
/// # Errors
/// Returns an error if the bind/ingress combination, origin URL, or report policy is invalid.
pub fn resolve_serve_options(args: &ServeArgs) -> Result<(String, FeedbackHttpOptions), String> {
    if !args.bind.ip().is_loopback() && !args.trusted_tls_ingress {
        return Err(
            "binding a non-loopback address requires --trusted-tls-ingress behind a TLS proxy"
                .to_owned(),
        );
    }
    let raw_origin = args
        .origin
        .clone()
        .unwrap_or_else(|| format!("http://{}", args.bind));
    let origin = validate_origin(&raw_origin).map_err(|error| error.to_string())?;
    let mut policy = ReportPolicy::default();
    if let Some(per_session) = args.max_new_per_session {
        policy.max_new_per_session = per_session;
    }
    if let Some(per_day) = args.max_new_per_day {
        policy.max_new_per_day = per_day;
    }
    policy.validate().map_err(|error| error.to_string())?;
    Ok((
        origin,
        FeedbackHttpOptions {
            policy,
            agent_resolution_disabled: false,
        },
    ))
}

/// Run the standalone feedback HTTP server until Ctrl-C.
///
/// # Errors
/// Returns an error if arguments, keys, store, or listener setup fails.
pub async fn run(args: ServeArgs) -> Result<(), String> {
    let (origin, http_options) = resolve_serve_options(&args)?;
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
    let app = standalone_router(store, http_options, auth, system_clock_ms());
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

#[cfg(test)]
mod tests {
    use clap::FromArgMatches as _;

    use super::*;

    fn parse(args: &[&str]) -> ServeArgs {
        let matches = subcommand().try_get_matches_from(args).unwrap();
        ServeArgs::from_arg_matches(&matches).unwrap()
    }

    #[test]
    fn origin_is_canonicalized_and_non_origins_are_rejected() {
        let args = parse(&[
            "serve",
            "--origin",
            "https://FEEDBACK.EXAMPLE:443/",
            "--max-new-per-session",
            "1",
            "--max-new-per-day",
            "5",
        ]);
        let (origin, options) = resolve_serve_options(&args).unwrap();
        assert_eq!(origin, "https://feedback.example");
        assert_eq!(options.policy.max_new_per_session, 1);
        assert_eq!(options.policy.max_new_per_day, 5);

        let with_path = parse(&["serve", "--origin", "https://feedback.example/subpath"]);
        assert!(resolve_serve_options(&with_path).is_err());

        let insecure = parse(&["serve", "--origin", "http://feedback.example"]);
        assert!(resolve_serve_options(&insecure).is_err());
    }
}
