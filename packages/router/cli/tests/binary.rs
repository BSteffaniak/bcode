#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Tests of the `brouter` binary. They use no network beyond the local host.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

/// A home directory with a configuration.
struct Home {
    directory: tempfile::TempDir,
}

impl Home {
    fn new(config: &str) -> Self {
        let home = Self {
            directory: tempfile::tempdir().expect("a temporary directory should be available"),
        };
        std::fs::write(home.path("brouter.toml"), config).expect("config should be written");
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    /// Returns a command that sees nothing of the environment of the test.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_brouter"));
        command
            .env_clear()
            .env("HOME", self.directory.path())
            .env("BROUTER_LOG_FILE", self.path("brouter.log"))
            .current_dir(self.directory.path())
            .args(arguments);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments)
            .output()
            .expect("brouter should run")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

const CONFIG: &str = r#"
    [telemetry]
    database_path = "~/telemetry.db"
    [router]
    default_judge = false
    [router.metadata]
    refresh_on_startup = false
    [providers.box]
    base_url = "http://127.0.0.1:1/v1"
    [models.good]
    provider = "box"
    model = "good-1"
    context_window = 100000
    quality = 90
    capabilities = ["chat"]
    [models.fair]
    provider = "box"
    model = "fair-1"
    context_window = 100000
    quality = 50
    input_cost_per_million = 0.0
    output_cost_per_million = 0.0
    capabilities = ["chat"]
    [router.profiles.fair_only]
    allow = [{ models = ["fair"] }]
"#;

#[test]
fn validate_and_serve_report_the_same_mistakes() {
    let home = Home::new(
        "[router]\ndefault_objective = \"best\"\n\
         [[router.profiles.p.deny]]\ncapabilities = [\"visoin\"]",
    );

    let validated = home.run(&["validate"]);
    let served = home.run(&["serve"]);
    let json = home.run(&["check-config", "--json"]);

    assert!(!validated.status.success() && !served.status.success() && !json.status.success());
    let mistakes = text(&validated.stderr);
    assert!(mistakes.contains("router.default_objective") && mistakes.contains("visoin"));
    assert_eq!(text(&served.stderr), mistakes);
    let report: Value = serde_json::from_slice(&json.stdout).expect("output should be JSON");
    assert_eq!(report["ok"], false);
    assert_eq!(report["errors"].as_array().map(Vec::len), Some(2));
}

#[test]
fn validate_reports_unknown_keys_and_unused_settings() {
    let unknown = Home::new("[router]\ndefault_objektive = \"cheapest\"").run(&["validate"]);
    assert!(!unknown.status.success());
    assert!(text(&unknown.stderr).contains("default_objektive"));

    let unused = Home::new("[router]\ndebug_headers = true");
    let validated = unused.run(&["validate"]);
    assert!(validated.status.success());
    assert!(text(&validated.stderr).contains("warning: router.debug_headers"));
    assert!(!unused.run(&["validate", "--strict"]).status.success());
}

#[test]
fn route_follows_its_options() {
    let home = Home::new(CONFIG);
    let route = |arguments: &[&str]| -> Value {
        let output = home.run(&[&["route", "hello"], arguments].concat());
        assert!(output.status.success(), "{}", text(&output.stderr));
        serde_json::from_slice(&output.stdout).expect("output should be JSON")
    };

    let default = route(&[]);
    assert_eq!(default["selected_model"], "good");
    assert_eq!(default["features"]["is_first_message"], true);
    let later = route(&["--first-message=false"]);
    assert_eq!(later["features"]["is_first_message"], false);
    let profile = route(&["--profile", "fair_only"]);
    assert_eq!(profile["selected_model"], "fair");
    let unknown = home.run(&["route", "hello", "--profile", "fair_onyl"]);
    assert!(!unknown.status.success());
}

#[test]
fn a_named_config_that_does_not_exist_is_an_error() {
    // There is a usable ./brouter.toml, which must not be taken instead.
    let home = Home::new(CONFIG);
    for command in ["serve", "validate", "doctor"] {
        let named = home.run(&[command, "--config", "typo.toml"]);
        let from_environment = home
            .command(&[command])
            .env("BROUTER_CONFIG", "typo.toml")
            .output()
            .expect("brouter should run");
        for (output, named_by) in [(named, "--config"), (from_environment, "BROUTER_CONFIG")] {
            assert!(!output.status.success(), "{command}");
            let error = text(&output.stderr);
            assert!(
                error.contains("typo.toml") && error.contains(named_by),
                "{command}: {error}"
            );
        }
    }
    let unset = home
        .command(&["validate"])
        .env("BROUTER_CONFIG", "")
        .output()
        .expect("brouter should run");
    assert!(unset.status.success(), "{}", text(&unset.stderr));
}

#[test]
fn an_empty_xdg_config_home_counts_as_unset() {
    // The ./brouter.toml is broken, so that taking it is an error.
    let home = Home::new("typo = 1");
    let directory = home.path(".config/brouter");
    std::fs::create_dir_all(&directory).expect("directory should be created");
    std::fs::write(directory.join("brouter.toml"), CONFIG).expect("config should be written");
    let output = home
        .command(&["validate"])
        .env("XDG_CONFIG_HOME", "")
        .output()
        .expect("brouter should run");
    assert!(output.status.success(), "{}", text(&output.stderr));
}

#[test]
fn logs_without_a_file_do_not_mix_with_results() {
    // The provider cannot be reached, which is logged.
    let home =
        Home::new(&CONFIG.replace("refresh_on_startup = false", "refresh_on_startup = true"));
    // The directory cannot be opened as a file.
    for log_file in ["off", "."] {
        for format in ["text", "json"] {
            let output = home
                .command(&["route", "hello"])
                .env("BROUTER_LOG_FILE", log_file)
                .env("BROUTER_LOG_FORMAT", format)
                .output()
                .expect("brouter should run");
            assert!(output.status.success(), "{}", text(&output.stderr));
            serde_json::from_slice::<Value>(&output.stdout).expect("output should be JSON");
            let logs = text(&output.stderr);
            assert!(logs.contains("introspection failed"), "{log_file}: {logs}");
        }
    }
}

/// Starts a provider that lists its models only with the right key. The first part of a
/// path can ask for another answer. A refusal echoes the key.
fn provider_with_key(key: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port should be free");
    let address = listener.local_addr().expect("listener has an address");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                request.push(byte[0]);
            }
            let request = text(&request).to_lowercase();
            // As a proxy, it gets the address of the provider too.
            let path = request.split(' ').nth(1).unwrap_or_default();
            let path = path
                .strip_prefix("http://openrouter.ai/api")
                .unwrap_or(path);
            let sent_key = request
                .lines()
                .find(|line| line.starts_with("authorization: "))
                .unwrap_or_default();
            let models = r#"{"data":[{"id":"paid","pricing":{"prompt":"0.000001"}}]}"#;
            let is_known = [
                format!("authorization: bearer {key}\r\n"),
                format!("x-api-key: {key}\r\n"),
            ]
            .iter()
            .any(|header| request.contains(header));
            let (status, body) = match path.split('/').nth(1).unwrap_or_default() {
                "page" => ("200 OK", "<html>"),
                "missing" => ("404 Not Found", "{}"),
                "broken" => ("500 Internal Server Error", "{}"),
                _ if is_known => ("200 OK", models),
                "public" => ("200 OK", models),
                _ if path == "/v1/models" && request.contains("host: openrouter.ai") => {
                    ("200 OK", models)
                }
                _ => ("401 Unauthorized", sent_key),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}")
}

/// Stores credentials in the default vault of a home directory.
fn store_credentials(home: &Home, profile: &str, name: &str, value: &str) {
    let ssh = home.path(".ssh");
    let key_path = ssh.join("id_ed25519");
    let vault = home.path(".local/state/brouter/auth/vault");
    let store = sshenv_vault::SshenvStore::new(
        sshenv_vault::SshenvStoreConfig::new(&vault).with_private_key_paths(vec![key_path.clone()]),
    );
    if !vault.exists() {
        let key = ssh_key::PrivateKey::random(
            &mut ssh_key::rand_core::OsRng,
            ssh_key::Algorithm::Ed25519,
        )
        .expect("a key should be generated");
        let public_key = key.public_key().to_openssh().expect("the key is valid");
        std::fs::create_dir_all(&ssh).expect("the directory should be created");
        key.write_openssh_file(&key_path, ssh_key::LineEnding::LF)
            .expect("the key should be written");
        std::fs::write(ssh.join("id_ed25519.pub"), &public_key).expect("the key should be written");
        store.init(&public_key).expect("the vault should be made");
    }
    store
        .set_secret(profile, name, value.to_string().into())
        .expect("the credentials should be stored");
}

#[test]
fn doctor_passes_for_working_providers_of_each_kind() {
    let url = provider_with_key("right-key");
    let home = Home::new(&format!(
        r#"
        [providers.compatible_env]
        base_url = "{url}/v1"
        api_key_env = "TEST_KEY"
        [providers.anthropic_env]
        kind = "anthropic"
        base_url = "{url}/v1"
        api_key_env = "TEST_KEY"
        [providers.compatible_vault]
        base_url = "{url}/v1"
        api_key_env = "VAULT_KEY"
        auth_profile = "keys"
        [providers.anthropic_vault]
        kind = "anthropic"
        base_url = "{url}/v1"
        api_key_env = "VAULT_KEY"
        auth_profile = "keys"
        [providers.openai]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["{url}/usage"] }}
        "#
    ));
    store_credentials(&home, "keys", "VAULT_KEY", "right-key");
    store_credentials(
        &home,
        "codex",
        "BROUTER_OPENAI_CODEX_ACCESS_TOKEN",
        "right-key",
    );
    let doctor = |arguments: &[&str]| {
        home.command(&[&["doctor"], arguments].concat())
            .env("TEST_KEY", "right-key")
            .output()
            .expect("brouter should run")
    };

    let output = doctor(&[]);
    let shown = text(&output.stdout) + &text(&output.stderr);
    assert!(output.status.success(), "{shown}");
    assert_eq!(shown.matches(": ok (reachable").count(), 5, "{shown}");

    let report: Value =
        serde_json::from_slice(&doctor(&["--json"]).stdout).expect("output should be JSON");
    assert_eq!(report["ok"], true, "{report}");
    let check = &report["provider_checks"]["openai"];
    assert!(
        check["ok"] == true && check["confirmed"] == true,
        "{report}"
    );
}

#[test]
fn the_vault_variable_can_start_with_a_tilde() {
    let url = provider_with_key("right-key");
    let home = Home::new(&format!(
        r#"
        [providers.key]
        base_url = "{url}/v1"
        api_key_env = "OPENROUTER_API_KEY"
        auth_profile = "openrouter"
        [providers.codex]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["{url}/usage"] }}
        "#
    ));
    store_credentials(
        &home,
        "codex",
        "BROUTER_OPENAI_CODEX_ACCESS_TOKEN",
        "right-key",
    );
    std::fs::rename(home.path(".local/state/brouter/auth/vault"), home.path("v"))
        .expect("the vault should be moved");
    let run = |arguments: &[&str]| {
        let output = home
            .command(arguments)
            .env("BROUTER_AUTH_VAULT", "~/v")
            .output()
            .expect("brouter should run");
        let shown = text(&output.stdout) + &text(&output.stderr);
        assert!(output.status.success(), "{shown}");
        shown
    };

    run(&["auth", "openrouter", "login", "--api-key", "right-key"]);
    let shown = run(&["doctor"]);
    assert_eq!(shown.matches(": ok (reachable").count(), 2, "{shown}");
    assert!(!home.path("~").exists());
}

/// Runs `doctor --json` with a right and a wrong key and returns its success and report.
fn doctor_report(home: &Home, proxy: &str) -> (bool, Value) {
    let output = home
        .command(&["doctor", "--json"])
        .env("RIGHT_KEY", "right-key")
        .env("WRONG_KEY", "wrong-key")
        .env("EMPTY_KEY", "")
        .env("OPENAI_API_KEY", "")
        .env("http_proxy", proxy)
        .output()
        .expect("brouter should run");
    let report = serde_json::from_slice(&output.stdout).expect("output should be JSON");
    (output.status.success(), report)
}

#[test]
fn doctor_does_not_claim_what_it_cannot_confirm() {
    let url = provider_with_key("right-key");
    let home = Home::new(&format!(
        r#"
        [providers.public_compatible]
        base_url = "{url}/public"
        api_key_env = "WRONG_KEY"
        [providers.public_anthropic]
        kind = "anthropic"
        base_url = "{url}/public"
        api_key_env = "WRONG_KEY"
        [providers.unused_profile]
        base_url = "{url}/public"
        auth_profile = "keys"
        [providers.no_list]
        base_url = "{url}/missing"
        api_key_env = "RIGHT_KEY"
        [providers.openrouter_like]
        base_url = "{url}/missing"
        api_key_env = "RIGHT_KEY"
        [providers.not_introspected]
        base_url = "{url}/broken"
        introspection = {{ disabled = true }}
        [providers.codex_missing]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["{url}/missing", "{url}/broken"] }}
        [providers.codex_half_reachable]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["http://127.0.0.1:1/usage", "{url}/broken"] }}
        "#
    ));
    store_credentials(&home, "codex", "BROUTER_OPENAI_CODEX_ACCESS_TOKEN", "old");
    let (is_success, report) = doctor_report(&home, "");
    assert!(is_success, "{report}");
    for (provider, reason) in [
        ("public_compatible", "list is public"),
        ("public_anthropic", "list is public"),
        ("unused_profile", "no key is sent"),
        ("no_list", "no usable model list"),
        ("openrouter_like", "no usable model list"),
        ("not_introspected", "no usable model list"),
        ("codex_missing", "no usage endpoint"),
        ("codex_half_reachable", "no usage endpoint"),
    ] {
        let check = &report["provider_checks"][provider];
        assert_eq!(check["ok"], true, "{provider}: {check}");
        assert_eq!(check["confirmed"], false, "{provider}: {check}");
        let message = check["message"].as_str().unwrap_or_default();
        assert!(message.contains(reason), "{provider}: {message}");
    }
    let shown = text(&home.run(&["doctor"]).stdout);
    assert!(shown.contains("unused_profile: not confirmed"), "{shown}");
}

#[test]
fn doctor_asks_openrouter_for_the_account() {
    let url = provider_with_key("right-key");
    for (key, is_right) in [("RIGHT_KEY", true), ("WRONG_KEY", false)] {
        let home = Home::new(&format!(
            "[providers.any]\nbase_url = \"http://openrouter.ai/api/v1\"\napi_key_env = \"{key}\""
        ));
        let (is_success, report) = doctor_report(&home, &url);
        assert_eq!(is_success, is_right, "{report}");
        let check = &report["provider_checks"]["any"];
        assert_eq!(check["confirmed"], is_right, "{report}");
        let message = check["message"].as_str().unwrap_or_default();
        assert_eq!(message.contains("/auth/key returned 401"), !is_right);
    }
}

#[test]
fn doctor_shows_no_secrets() {
    let url = provider_with_key("right-key");
    let host = url.trim_start_matches("http://");
    let home = Home::new(&format!(
        r#"
        [providers.echo]
        base_url = "{url}/v1"
        api_key_env = "WRONG_KEY"
        [providers.password]
        base_url = "http://user:hunter2@{host}/v1"
        [providers.page]
        base_url = "http://user:hunter2@{host}/page"
        [providers.unreachable]
        base_url = "http://user:hunter2@127.0.0.1:1/v1"
        [providers.codex]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["http://127.0.0.1:1/usage?token=hunter2"] }}
        "#
    ));
    store_credentials(&home, "codex", "BROUTER_OPENAI_CODEX_ACCESS_TOKEN", "old");
    let (is_success, report) = doctor_report(&home, "");
    assert!(!is_success);
    let checks = report["provider_checks"].as_object().expect("an object");
    assert!(checks.values().all(|check| check["ok"] == false));
    let shown = report.to_string();
    for secret in ["wrong-key", "hunter2", "user:"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    assert!(shown.contains("/v1/models returned 401"), "{shown}");
}

/// An empty variable is no key, but some providers need none.
#[test]
fn an_empty_key_is_the_same_everywhere() {
    let url = provider_with_key("right-key");
    let home = Home::new(&format!(
        "[providers.box]\nbase_url = \"{url}/public\"\napi_key_env = \"EMPTY_KEY\""
    ));
    let (is_success, report) = doctor_report(&home, "");
    assert!(is_success, "{report}");
    let check = &report["provider_checks"]["box"];
    assert_eq!(check["confirmed"], false, "{check}");
    let message = check["message"].as_str().unwrap_or_default();
    assert!(message.contains("no key is sent"), "{message}");
    // OPENAI_API_KEY is empty too, which adds no provider.
    assert_eq!(report["providers"], 1, "{report}");
    let warnings = report["warnings"].to_string();
    assert!(warnings.contains("EMPTY_KEY, which is not set or empty"));
}

const ZERO_PRICE: &str = r#"
    [models.paid]
    provider = "box"
    model = "paid"
    context_window = 1000
    input_cost_per_million = 0.0
    capabilities = ["embeddings"]
"#;

#[test]
fn doctor_warns_of_a_zero_that_hides_a_reported_price() {
    let url = provider_with_key("right-key");
    let home = Home::new(&format!(
        "[providers.box]\nbase_url = \"{url}/public\"\nintrospection = {{ enabled = true }}\n{ZERO_PRICE}"
    ));
    let output = home.run(&["doctor"]);
    let shown = text(&output.stderr);
    let warning = "models.paid.input_cost_per_million is 0 and replaces the price of 1 ";
    assert!(
        output.status.success() && shown.contains(warning),
        "{shown}"
    );
    let (_, report) = doctor_report(&home, "");
    assert!(report["warnings"].to_string().contains(warning), "{report}");
}

#[test]
fn doctor_names_the_reason_of_a_failure() {
    let url = provider_with_key("right-key");
    let home = Home::new(&format!(
        r#"
        [providers.wrong_key]
        base_url = "{url}/v1"
        api_key_env = "WRONG_KEY"
        [providers.no_key]
        base_url = "{url}/v1"
        api_key_env = "UNSET_KEY"
        [providers.no_profile]
        base_url = "{url}/v1"
        api_key_env = "UNSET_KEY"
        auth_profile = "absent"
        [providers.no_url]
        kind = "open-ai-compatible"
        [providers.no_api]
        base_url = "{url}/page"
        [providers.unreachable]
        base_url = "http://127.0.0.1:1/v1"
        [providers.codex_login]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["{url}/usage"] }}
        [providers.codex_mixed]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["{url}/usage", "{url}/missing"] }}
        [providers.codex_unreachable]
        kind = "openai-codex"
        auth_profile = "codex"
        introspection = {{ usage_endpoints = ["http://127.0.0.1:1/usage"] }}
        [providers.codex_none]
        kind = "openai-codex"
        "#
    ));
    store_credentials(
        &home,
        "codex",
        "BROUTER_OPENAI_CODEX_ACCESS_TOKEN",
        "old-token",
    );
    let output = home
        .command(&["doctor", "--json"])
        .env("WRONG_KEY", "wrong")
        .output()
        .expect("brouter should run");
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).expect("output should be JSON");
    assert_eq!(report["ok"], false);
    for (provider, reason) in [
        ("wrong_key", "401"),
        ("no_key", "UNSET_KEY is not set"),
        ("no_profile", "profile absent was not found"),
        ("no_url", "requires base_url"),
        ("no_api", "did not return JSON"),
        ("unreachable", "refused"),
        ("codex_login", "401"),
        ("codex_mixed", "401"),
        ("codex_unreachable", "refused"),
        ("codex_none", "requires auth_profile"),
    ] {
        let check = &report["provider_checks"][provider];
        assert_eq!(check["ok"], false, "{provider}");
        let message = check["message"].as_str().unwrap_or_default();
        assert!(message.contains(reason), "{provider}: {message}");
    }
}

#[cfg(unix)]
mod unix {
    use std::net::TcpStream;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use bmux_pty::{PtyCommand, PtyEvent, PtySize};

    use super::*;

    /// Ends the server even if the test fails.
    struct Server(Child);

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn connect(port: u16) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => return stream,
                Err(error) if Instant::now() > deadline => panic!("no server: {error}"),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    #[test]
    fn sessions_and_logs_of_a_stopped_server_are_complete() {
        let home = Home::new(CONFIG);
        let port = free_port();
        let mut server = Server(
            home.command(&["serve", "--port", &port.to_string()])
                .stderr(Stdio::null())
                .spawn()
                .expect("brouter should start"),
        );
        let body = r#"{"model":"brouter/auto","messages":[{"role":"user","content":"hello"}]}"#;
        let mut stream = connect(port);
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
             x-brouter-session: my-session\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .expect("request should be sent");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("the server should answer");
        // Nothing listens at the provider, which does not matter here.
        assert!(response.starts_with("HTTP/1.1 5"), "{response}");

        let killed = Command::new("kill")
            .arg(server.0.id().to_string())
            .status()
            .expect("kill should run");
        assert!(killed.success());
        let status = server.0.wait().expect("the server should stop");

        assert!(status.success(), "{status}");
        let log = std::fs::read_to_string(home.path("brouter.log")).expect("there is a log");
        let last = log.lines().last().unwrap_or_default();
        assert!(last.contains("stopping brouter server"), "{log}");
        assert!(home.path("telemetry.db").exists());
        let sessions = home.run(&["sessions", "list"]);
        assert!(text(&sessions.stdout).contains("my-session"));
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a port should be free")
            .port()
    }

    #[test]
    fn the_server_does_not_show_a_password_of_a_base_url() {
        let url = provider_with_key("right-key").replace("http://", "http://user:hunter2@");
        let home = Home::new(&format!(
            r#"
            [telemetry]
            disabled = true
            [providers.compatible]
            base_url = "{url}/public"
            introspection = {{ enabled = true }}
            [providers.claude]
            kind = "anthropic"
            base_url = "{url}/public"
            introspection = {{ enabled = true }}
            [providers.no_catalog]
            kind = "anthropic"
            base_url = "{url}/public"
            introspection = {{ enabled = true, catalog = false }}
            [models.good]
            provider = "compatible"
            model = "good-1"
            context_window = 100000
            capabilities = ["chat"]
            "#
        ));
        let port = free_port();
        let _server = Server(
            home.command(&["serve", "--port", &port.to_string()])
                .stderr(Stdio::null())
                .spawn()
                .expect("brouter should start"),
        );
        let ask = |head: &str, body: &str| {
            let mut stream = connect(port);
            write!(
                stream,
                "{head} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
                 content-length: {}\r\n\r\n{body}",
                body.len()
            )
            .expect("request should be sent");
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .expect("the server should answer");
            response
        };
        let snapshots = ask("GET /v1/brouter/introspection", "");
        ask(
            "POST /v1/chat/completions",
            r#"{"model":"good","messages":[{"role":"user","content":"hello"}]}"#,
        );

        let shown = url.replace("user:hunter2@", "") + "/public";
        assert_eq!(snapshots.matches(&shown).count(), 3, "{snapshots}");
        // The log is written in the background, so a line can come after the answer.
        let deadline = Instant::now() + Duration::from_secs(30);
        let log = loop {
            let log = std::fs::read_to_string(home.path("brouter.log")).unwrap_or_default();
            if log.ends_with('\n') && log.contains("provider request initiated") {
                break log;
            }
            assert!(
                Instant::now() < deadline,
                "the request is not logged: {log}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let request = log
            .lines()
            .find(|line| line.contains("provider request initiated"))
            .expect("the request is logged");
        assert!(request.contains(&shown), "{request}");
        assert!(!snapshots.contains("hunter2") && !log.contains("hunter2"));
    }

    #[test]
    fn the_server_warns_of_a_zero_that_hides_a_reported_price() {
        let url = provider_with_key("right-key");
        // The price is reported at the start or only by a later refresh.
        for metadata in [
            "refresh_interval_ms = 0",
            "refresh_on_startup = false\nrefresh_interval_ms = 50",
        ] {
            let home = Home::new(&format!(
                "[telemetry]\ndisabled = true\n[router.metadata]\n{metadata}\n\
                 [providers.box]\nbase_url = \"{url}/public\"\n\
                 introspection = {{ enabled = true }}\n{ZERO_PRICE}"
            ));
            let _server = Server(
                home.command(&["serve", "--port", "0"])
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("brouter should start"),
            );
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let log = std::fs::read_to_string(home.path("brouter.log")).unwrap_or_default();
                if log.contains("models.paid.input_cost_per_million is 0 and replaces") {
                    break;
                }
                assert!(Instant::now() < deadline, "{metadata}: {log}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn a_typed_key_is_not_shown() {
        let home = Home::new("");
        let mut terminal = PtyCommand::new(env!("CARGO_BIN_EXE_brouter"))
            .args(["auth", "openrouter", "login", "--recipient-key", "missing"])
            .arg("--vault")
            .arg(home.path("vault"))
            .env("HOME", home.directory.path())
            .env("BROUTER_LOG_FILE", "off")
            .env_remove("OPENROUTER_API_KEY")
            .current_dir(home.directory.path())
            .spawn(PtySize::new(200, 24))
            .expect("brouter should start");
        let mut shown = Vec::new();
        let mut is_typed = false;
        let mut has_exited = false;
        while let Some(event) = terminal.next_event_timeout(Duration::from_secs(30)) {
            match event {
                PtyEvent::Output(bytes) => shown.extend(bytes),
                PtyEvent::Exited(_) => has_exited = true,
                PtyEvent::Stdout(_) => {}
            }
            if !is_typed && text(&shown).contains("API key: ") {
                is_typed = true;
                terminal
                    .writer()
                    .and_then(|writer| writer.write("sk-very-secret\n"))
                    .expect("the key should be typed");
            }
        }

        assert!(is_typed && has_exited, "{}", text(&shown));
        assert!(!text(&shown).contains("very-secret"), "{}", text(&shown));
    }
}
