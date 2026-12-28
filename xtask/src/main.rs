#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Bcode release and repository validation tasks.

mod architecture;
mod bmux_lock;
mod theme_gallery;
mod xray_dev;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fmt::Write as FmtWrite;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const PACKAGE_NAME: &str = "bcode";
const BINARY_NAME: &str = "bcode";
const DIST_DIR: &str = "target/dist";
const DEFAULT_DEV_CODESIGN_IDENTITY: &str = "Bcode Dev";
const DEV_CODESIGN_KEYCHAIN_RELATIVE_DIR: &str = "Library/Application Support/bcode/dev-signing";
const DEV_CODESIGN_KEYCHAIN_NAME: &str = "bcode-dev-signing.keychain-db";
const DEV_CODESIGN_PASSWORD_FILE: &str = "password";
const DEV_CODESIGN_P12_PASSWORD: &str = "bcode-dev-signing";
/// Describes the packaged Tesseract runtimes; only packaged trees hold it.
const RUNTIME_MANIFEST: &str = "manifest.json";
const WINDOWS_TIMESTAMP_URL: &str = "http://timestamp.digicert.com";

#[derive(Debug)]
struct XtaskError(String);

type Result<T> = std::result::Result<T, XtaskError>;

impl fmt::Display for XtaskError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for XtaskError {}

impl From<io::Error> for XtaskError {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<zip::result::ZipError> for XtaskError {
    fn from(error: zip::result::ZipError) -> Self {
        Self(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandName {
    Architecture,
    BmuxLockCheck,
    Build,
    Release,
    VerifyRelease,
    DevSign,
    DevRelease,
    UpdateTesseractCatalog,
    DiscoverTesseractUpstream,
    UpdateTesseractPolicy,
    PackageTesseractRuntimes,
    SmokeTestTesseract,
    ThemeGallery,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeneratedWriteMode {
    Write,
    Check,
    DryRun,
}

impl GeneratedWriteMode {
    /// What happened to generated content that `written` describes when it is written.
    const fn outcome(self, written: &'static str) -> &'static str {
        match self {
            Self::Write => written,
            Self::Check => "up to date:",
            Self::DryRun => "dry run, nothing written:",
        }
    }
}

/// The commands with their usage. The first word of a usage is the command's name.
const COMMANDS: [(CommandName, &str); 13] = [
    (
        CommandName::Architecture,
        "architecture [--target <triple>]",
    ),
    (CommandName::BmuxLockCheck, "bmux-lock-check"),
    (
        CommandName::Build,
        "build [--target <triple>] [--features <feature,...>]",
    ),
    (
        CommandName::Release,
        "release --target <triple> --version <version> [--features <feature,...>] [--out-dir <path>] [--skip-notarize]",
    ),
    (
        CommandName::VerifyRelease,
        "verify-release --target <triple> --version <version> [--features <feature,...>] [--out-dir <path>]",
    ),
    (
        CommandName::DevRelease,
        "dev-release [--target <triple>] [--features <feature,...>] [--identity <name>]",
    ),
    (
        CommandName::DevSign,
        "dev-sign --target <triple> [--binary <path>] [--identity <name>]",
    ),
    (
        CommandName::UpdateTesseractCatalog,
        "update-tesseract-catalog [--check | --dry-run]",
    ),
    (
        CommandName::DiscoverTesseractUpstream,
        "discover-tesseract-upstream",
    ),
    (
        CommandName::UpdateTesseractPolicy,
        "update-tesseract-policy [--prune] [--check | --dry-run]",
    ),
    (
        CommandName::PackageTesseractRuntimes,
        "package-tesseract-runtimes [--target <triple>] [--binary <path>] [--out-dir <path>]",
    ),
    (
        CommandName::SmokeTestTesseract,
        "smoke-test-tesseract [--target <triple>] [--binary <path>] [--out-dir <path>]",
    ),
    (
        CommandName::ThemeGallery,
        "theme-gallery [--check | --dry-run]",
    ),
];

impl CommandName {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "help" | "--help" | "-h" => return Some(Self::Help),
            "tesseract-smoke" => return Some(Self::SmokeTestTesseract),
            _ => {}
        }
        COMMANDS
            .into_iter()
            .find(|(_, usage)| usage.split(' ').next() == Some(name))
            .map(|(command, _)| command)
    }
}

#[derive(Debug)]
struct Options {
    command: CommandName,
    target: String,
    version: String,
    out_dir: PathBuf,
    dev_binary: Option<PathBuf>,
    dev_identity: String,
    allow_create_dev_identity: bool,
    skip_notarize: bool,
    generated_write_mode: GeneratedWriteMode,
    prune_tesseract_policy: bool,
    features: Option<Vec<String>>,
}

impl Options {
    fn parse() -> Result<Self> {
        let mut args = env::args().skip(1);
        let command = match args.next() {
            None => CommandName::Help,
            Some(name) => CommandName::parse(&name)
                .ok_or_else(|| format_error(format!("unknown xtask command `{name}`")))?,
        };

        let mut target = env::var("TARGET").unwrap_or_else(|_| host_target());
        let mut version = env::var("VERSION").unwrap_or_else(|_| workspace_version());
        let mut out_dir = PathBuf::from(DIST_DIR);
        let mut dev_binary = None;
        let env_dev_identity = env::var("BCODE_DEV_CODESIGN_IDENTITY").ok();
        let mut allow_create_dev_identity = env_dev_identity.is_none();
        let mut dev_identity =
            env_dev_identity.unwrap_or_else(|| DEFAULT_DEV_CODESIGN_IDENTITY.to_owned());
        let mut skip_notarize = env_flag("BCODE_SKIP_NOTARIZE");
        let mut generated_write_mode = GeneratedWriteMode::Write;
        let mut prune_tesseract_policy = false;
        let mut features = None;

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--target" => target = require_value(&mut args, "--target")?,
                "--version" => version = require_value(&mut args, "--version")?,
                "--out-dir" => out_dir = PathBuf::from(require_value(&mut args, "--out-dir")?),
                "--binary" => {
                    dev_binary = Some(PathBuf::from(require_value(&mut args, "--binary")?));
                }
                "--identity" => {
                    dev_identity = require_value(&mut args, "--identity")?;
                    allow_create_dev_identity = false;
                }
                "--features" => {
                    let value = require_value(&mut args, "--features")?;
                    features
                        .get_or_insert_with(Vec::new)
                        .extend(parse_features(&value)?);
                }
                "--skip-notarize" => skip_notarize = true,
                "--check" => generated_write_mode = GeneratedWriteMode::Check,
                "--dry-run" => generated_write_mode = GeneratedWriteMode::DryRun,
                "--prune" => prune_tesseract_policy = true,
                "--help" | "-h" => return Ok(Self::help()),
                unknown => return Err(format_error(format!("unknown option `{unknown}`"))),
            }
        }

        let options = Self {
            command,
            target,
            version,
            out_dir,
            dev_binary,
            dev_identity,
            allow_create_dev_identity,
            skip_notarize,
            generated_write_mode,
            prune_tesseract_policy,
            features,
        };
        validate_artifact_inputs(&options)?;
        Ok(options)
    }

    fn help() -> Self {
        Self {
            command: CommandName::Help,
            target: host_target(),
            version: workspace_version(),
            out_dir: PathBuf::from(DIST_DIR),
            dev_binary: None,
            dev_identity: DEFAULT_DEV_CODESIGN_IDENTITY.to_owned(),
            allow_create_dev_identity: true,
            skip_notarize: false,
            generated_write_mode: GeneratedWriteMode::Write,
            prune_tesseract_policy: false,
            features: None,
        }
    }
}

fn normalize_release_version(version: &str) -> Result<&str> {
    let normalized = version.strip_prefix('v').unwrap_or(version);
    if normalized.is_empty() {
        return Err(format_error("release version must not be empty"));
    }
    Ok(normalized)
}

fn validate_artifact_inputs(options: &Options) -> Result<()> {
    if matches!(
        options.command,
        CommandName::Release | CommandName::VerifyRelease
    ) {
        let requested = normalize_release_version(&options.version)?;
        let workspace = workspace_version();
        if requested != workspace {
            return Err(format_error(format!(
                "release version `{}` does not match workspace version `{workspace}`",
                options.version
            )));
        }
    }
    if matches!(
        options.command,
        CommandName::Release | CommandName::VerifyRelease
    ) && (options.version.is_empty()
        || !options
            .version
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        || options.version.chars().any(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'))
        }))
    {
        return Err(format_error(
            "release version must start with an ASCII letter or digit and contain only ASCII letters, digits, `.`, `-`, or `_`",
        ));
    }
    if matches!(
        options.command,
        CommandName::Release
            | CommandName::VerifyRelease
            | CommandName::PackageTesseractRuntimes
            | CommandName::SmokeTestTesseract
    ) {
        let root = workspace_root();
        let out_dir = if options.out_dir.is_absolute() {
            options.out_dir.clone()
        } else {
            root.join(&options.out_dir)
        };
        let canonical_parent =
            out_dir
                .parent()
                .unwrap_or(&root)
                .canonicalize()
                .map_err(|error| {
                    format_error(format!("release output parent is unavailable: {error}"))
                })?;
        let canonical_root = root
            .canonicalize()
            .map_err(|error| format_error(format!("workspace root is unavailable: {error}")))?;
        if !canonical_parent.starts_with(&canonical_root) {
            return Err(format_error(
                "release output directory must remain under the workspace root",
            ));
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    if env::args_os().nth(1).is_some_and(|arg| arg == "xray-dev") {
        return xray_dev::run(env::args_os().skip(2).collect());
    }
    let options = Options::parse()?;
    match options.command {
        CommandName::Architecture => architecture::check(&options.target),
        CommandName::BmuxLockCheck => bmux_lock::check(),
        CommandName::Build => build(&options),
        CommandName::Release => release(&options),
        CommandName::VerifyRelease => verify_release(&options),
        CommandName::DevSign => dev_sign(&options),
        CommandName::DevRelease => dev_release(&options),
        CommandName::UpdateTesseractCatalog => update_tesseract_catalog(&options),
        CommandName::DiscoverTesseractUpstream => discover_tesseract_upstream(),
        CommandName::UpdateTesseractPolicy => update_tesseract_policy(&options),
        CommandName::PackageTesseractRuntimes => package_tesseract_runtimes(&options),
        CommandName::SmokeTestTesseract => smoke_test_tesseract(&options),
        CommandName::ThemeGallery => theme_gallery::run(&options),
        CommandName::Help => {
            print_help();
            Ok(())
        }
    }
}

#[derive(Debug, Clone)]
struct TesseractSyncPolicy {
    versions: Vec<String>,
    default: String,
    latest: String,
    leptonica_default: String,
    tessdata_flavor: String,
    tessdata_repo: String,
    tessdata_commit: String,
    tessdata_languages: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct VersionTag {
    major: u64,
    minor: u64,
    patch: u64,
}

impl VersionTag {
    fn parse(tag: &str) -> Option<Self> {
        let tag = tag.strip_prefix('v').unwrap_or(tag);
        let mut parts = tag.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        parts.next().is_none().then_some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for VersionTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug)]
struct UpstreamTesseractState {
    policy: TesseractSyncPolicy,
    tesseract_versions: Vec<VersionTag>,
    leptonica_versions: Vec<VersionTag>,
    tessdata_commit: String,
}

#[derive(Debug)]
struct TesseractPolicyUpdate {
    policy: TesseractSyncPolicy,
    tesseract_added: Vec<String>,
    leptonica_changed: bool,
    tessdata_changed: bool,
}

#[derive(Debug)]
struct ResolvedTesseractVersion {
    version: String,
    url: String,
    sha256: String,
    leptonica: String,
}

#[derive(Debug)]
struct ResolvedArtifact {
    url: String,
    sha256: String,
}

fn discover_tesseract_upstream() -> Result<()> {
    let state = discover_upstream_tesseract_state()?;
    let update = recommended_tesseract_policy_update(&state);
    let latest_tesseract = state
        .tesseract_versions
        .last()
        .ok_or_else(|| format_error("no upstream Tesseract versions discovered"))?
        .to_string();
    let latest_leptonica = state
        .leptonica_versions
        .last()
        .ok_or_else(|| format_error("no upstream Leptonica versions discovered"))?
        .to_string();

    println!(
        "current policy Tesseract versions: {}",
        state.policy.versions.join(", ")
    );
    println!("latest upstream Tesseract: {latest_tesseract}");
    println!(
        "current policy Leptonica: {}",
        state.policy.leptonica_default
    );
    println!("latest upstream Leptonica: {latest_leptonica}");
    println!("current tessdata commit: {}", state.policy.tessdata_commit);
    println!("latest tessdata commit: {}", state.tessdata_commit);
    if update.tesseract_added.is_empty() && !update.leptonica_changed && !update.tessdata_changed {
        println!("policy is already up to date with discovered upstream state");
    } else {
        println!("recommended policy update:");
        if !update.tesseract_added.is_empty() {
            println!("  add Tesseract: {}", update.tesseract_added.join(", "));
        }
        if update.leptonica_changed {
            println!("  set Leptonica: {}", update.policy.leptonica_default);
        }
        if update.tessdata_changed {
            println!("  pin tessdata commit: {}", update.policy.tessdata_commit);
        }
        println!("run: cargo xtask update-tesseract-policy");
    }
    Ok(())
}

fn update_tesseract_policy(options: &Options) -> Result<()> {
    let mut update = recommended_tesseract_policy_update(&discover_upstream_tesseract_state()?);
    if options.prune_tesseract_policy {
        let latest = update.policy.latest.clone();
        update.policy.versions.retain(|version| version == &latest);
        update.tesseract_added.clear();
    }
    let report = apply_tesseract_policy(&workspace_root(), &update.policy, options, sha256_url)?;
    println!("{report}");
    Ok(())
}

/// Write `policy` and everything generated from it below `root`, and say what happened.
///
/// `checksum` returns the SHA-256 of what a URL serves.
fn apply_tesseract_policy(
    root: &Path,
    policy: &TesseractSyncPolicy,
    options: &Options,
    checksum: impl Fn(&str) -> Result<String>,
) -> Result<String> {
    let policy_path = root.join("packages/tesseract-sys/bundled/sync-policy.toml");
    write_generated_file(&policy_path, &render_tesseract_sync_policy(policy), options)?;
    // Not read back from the file, which a dry run leaves as it was.
    let catalog = sync_tesseract_catalog(root, policy, options, checksum)?;
    Ok(format!(
        "{} Tesseract policy: default={}, latest={}, versions={}, leptonica={}, tessdata={}\n{catalog}",
        options.generated_write_mode.outcome("updated"),
        policy.default,
        policy.latest,
        policy.versions.join(","),
        policy.leptonica_default,
        policy.tessdata_commit
    ))
}

fn discover_upstream_tesseract_state() -> Result<UpstreamTesseractState> {
    let policy_path = workspace_root().join("packages/tesseract-sys/bundled/sync-policy.toml");
    let policy = read_tesseract_sync_policy(&policy_path)?;
    Ok(UpstreamTesseractState {
        tesseract_versions: github_semver_tags("tesseract-ocr", "tesseract")?
            .into_iter()
            .filter(|version| version.major == 5)
            .collect(),
        leptonica_versions: github_semver_tags("DanBloomberg", "leptonica")?,
        tessdata_commit: github_branch_commit(
            "tesseract-ocr",
            &policy.tessdata_repo,
            &policy.tessdata_commit,
        )?,
        policy,
    })
}

fn recommended_tesseract_policy_update(state: &UpstreamTesseractState) -> TesseractPolicyUpdate {
    let mut policy = state.policy.clone();
    let old_versions = policy.versions.clone();
    let current_latest = old_versions
        .iter()
        .filter_map(|version| VersionTag::parse(version))
        .max();
    for version in &state.tesseract_versions {
        if current_latest.is_some_and(|current| version <= &current) {
            continue;
        }
        let version = version.to_string();
        if !policy.versions.contains(&version) {
            policy.versions.push(version);
        }
    }
    policy
        .versions
        .sort_by_key(|version| VersionTag::parse(version));
    policy.versions.dedup();
    if let Some(latest) = state.tesseract_versions.last() {
        policy.latest = latest.to_string();
        policy.default.clone_from(&policy.latest);
    }
    if let Some(latest) = state.leptonica_versions.last() {
        policy.leptonica_default = latest.to_string();
    }
    policy.tessdata_commit.clone_from(&state.tessdata_commit);
    let tesseract_added = policy
        .versions
        .iter()
        .filter(|version| !old_versions.contains(version))
        .cloned()
        .collect();
    TesseractPolicyUpdate {
        leptonica_changed: policy.leptonica_default != state.policy.leptonica_default,
        tessdata_changed: policy.tessdata_commit != state.policy.tessdata_commit,
        policy,
        tesseract_added,
    }
}

fn github_semver_tags(owner: &str, repo: &str) -> Result<Vec<VersionTag>> {
    let text = fetch_url(&format!(
        "https://api.github.com/repos/{owner}/{repo}/git/matching-refs/tags/"
    ))?;
    let mut versions = text
        .split("\"ref\":")
        .skip(1)
        .filter_map(|chunk| chunk.split('"').nth(1))
        .filter_map(|reference| reference.strip_prefix("refs/tags/"))
        .filter_map(VersionTag::parse)
        .collect::<Vec<_>>();
    versions.sort();
    versions.dedup();
    Ok(versions)
}

fn github_branch_commit(owner: &str, repo: &str, branch_or_commit: &str) -> Result<String> {
    if is_git_sha(branch_or_commit) {
        return Ok(branch_or_commit.to_owned());
    }
    let text = fetch_url(&format!(
        "https://api.github.com/repos/{owner}/{repo}/commits/{branch_or_commit}"
    ))?;
    text.split("\"sha\":")
        .nth(1)
        .and_then(|chunk| chunk.split('"').nth(1))
        .map(str::to_owned)
        .ok_or_else(|| format_error("failed to parse GitHub commit sha"))
}

fn fetch_url(url: &str) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("bcode-xtask/0.0.1")
        .build()
        .map_err(|error| format_error(format!("failed to build HTTP client: {error}")))?;
    client
        .get(url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::text)
        .map_err(|error| format_error(format!("failed to fetch {url}: {error}")))
}

fn is_git_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn render_tesseract_sync_policy(policy: &TesseractSyncPolicy) -> String {
    format!(
        "[tesseract]\ndefault  = \"{}\"\nlatest   = \"{}\"\nversions = [{}]\n\n[leptonica]\ndefault_version = \"{}\"\n\n[tessdata]\ncommit    = \"{}\"\nflavor    = \"{}\"\nlanguages = [{}]\nrepo      = \"{}\"\n",
        policy.default,
        policy.latest,
        policy
            .versions
            .iter()
            .map(|version| format!("\"{version}\""))
            .collect::<Vec<_>>()
            .join(", "),
        policy.leptonica_default,
        policy.tessdata_commit,
        policy.tessdata_flavor,
        policy
            .tessdata_languages
            .iter()
            .map(|language| format!("\"{language}\""))
            .collect::<Vec<_>>()
            .join(", "),
        policy.tessdata_repo
    )
}

fn update_tesseract_catalog(options: &Options) -> Result<()> {
    let root = workspace_root();
    let policy_path = root.join("packages/tesseract-sys/bundled/sync-policy.toml");
    let policy = read_tesseract_sync_policy(&policy_path)?;
    let report = sync_tesseract_catalog(&root, &policy, options, sha256_url)?;
    println!("{report}");
    Ok(())
}

/// Write the catalog and the features of `policy` below `root`, and say what happened.
fn sync_tesseract_catalog(
    root: &Path,
    policy: &TesseractSyncPolicy,
    options: &Options,
    checksum: impl Fn(&str) -> Result<String>,
) -> Result<String> {
    let catalog_path = root.join("packages/tesseract-sys/bundled/catalog.generated.toml");
    validate_tesseract_sync_policy(policy)?;

    let resolved_tesseract = policy
        .versions
        .iter()
        .map(|version| {
            let url = tesseract_source_url(version);
            let sha256 = checksum(&url)?;
            Ok(ResolvedTesseractVersion {
                version: version.clone(),
                url,
                sha256,
                leptonica: policy.leptonica_default.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let leptonica_url = leptonica_source_url(&policy.leptonica_default);
    let leptonica = ResolvedArtifact {
        sha256: checksum(&leptonica_url)?,
        url: leptonica_url,
    };
    let tessdata = policy
        .tessdata_languages
        .iter()
        .map(|language| {
            let url = tessdata_url(&policy.tessdata_repo, &policy.tessdata_commit, language);
            Ok((
                language.clone(),
                ResolvedArtifact {
                    sha256: checksum(&url)?,
                    url,
                },
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;

    let catalog = render_tesseract_catalog(policy, &resolved_tesseract, &leptonica, &tessdata);
    write_generated_file(&catalog_path, &catalog, options)?;
    sync_tesseract_feature_blocks(root, policy, options)?;

    Ok(format!(
        "{} bundled Tesseract catalog: {} version(s), {} tessdata language(s)",
        options.generated_write_mode.outcome("synced"),
        policy.versions.len(),
        policy.tessdata_languages.len()
    ))
}

fn read_tesseract_sync_policy(path: &Path) -> Result<TesseractSyncPolicy> {
    let policy_text = fs::read_to_string(path)
        .map_err(|error| format_error(format!("failed to read {}: {error}", path.display())))?;
    let policy = policy_text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format_error(format!("failed to parse policy TOML: {error}")))?;
    Ok(TesseractSyncPolicy {
        versions: string_array(&policy, &["tesseract", "versions"])
            .ok_or_else(|| format_error("policy must contain tesseract.versions"))?,
        default: string_value(&policy, &["tesseract", "default"])
            .ok_or_else(|| format_error("policy must contain tesseract.default"))?,
        latest: string_value(&policy, &["tesseract", "latest"])
            .ok_or_else(|| format_error("policy must contain tesseract.latest"))?,
        leptonica_default: string_value(&policy, &["leptonica", "default_version"])
            .ok_or_else(|| format_error("policy must contain leptonica.default_version"))?,
        tessdata_flavor: string_value(&policy, &["tessdata", "flavor"])
            .ok_or_else(|| format_error("policy must contain tessdata.flavor"))?,
        tessdata_repo: string_value(&policy, &["tessdata", "repo"])
            .ok_or_else(|| format_error("policy must contain tessdata.repo"))?,
        tessdata_commit: string_value(&policy, &["tessdata", "commit"])
            .ok_or_else(|| format_error("policy must contain tessdata.commit"))?,
        tessdata_languages: string_array(&policy, &["tessdata", "languages"])
            .ok_or_else(|| format_error("policy must contain tessdata.languages"))?,
    })
}

fn validate_tesseract_sync_policy(policy: &TesseractSyncPolicy) -> Result<()> {
    if policy.versions.is_empty() {
        return Err(format_error("policy tesseract.versions cannot be empty"));
    }
    for alias in [&policy.default, &policy.latest] {
        if !policy.versions.contains(alias) {
            return Err(format_error(format!(
                "alias version {alias} is not listed in tesseract.versions"
            )));
        }
    }
    if policy.tessdata_languages.is_empty() {
        return Err(format_error("policy tessdata.languages cannot be empty"));
    }
    Ok(())
}

fn string_value(document: &toml_edit::DocumentMut, path: &[&str]) -> Option<String> {
    let mut item = document.as_item();
    for segment in path {
        item = item.get(segment)?;
    }
    item.as_str().map(ToOwned::to_owned)
}

fn string_array(document: &toml_edit::DocumentMut, path: &[&str]) -> Option<Vec<String>> {
    let mut item = document.as_item();
    for segment in path {
        item = item.get(segment)?;
    }
    item.as_array().map(|array| {
        array
            .iter()
            .filter_map(|value| value.as_str().map(ToOwned::to_owned))
            .collect()
    })
}

fn tesseract_source_url(version: &str) -> String {
    format!("https://github.com/tesseract-ocr/tesseract/archive/refs/tags/{version}.zip")
}

fn leptonica_source_url(version: &str) -> String {
    format!("https://github.com/DanBloomberg/leptonica/archive/refs/tags/{version}.zip")
}

fn tessdata_url(repo: &str, commit: &str, language: &str) -> String {
    format!("https://github.com/tesseract-ocr/{repo}/raw/{commit}/{language}.traineddata")
}

fn sha256_url(url: &str) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("bcode-xtask/0.0.1")
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_mins(5))
        .build()
        .map_err(|error| format_error(format!("failed to build HTTP client: {error}")))?;
    let mut last_error = None;
    for attempt in 1..=5 {
        match client
            .get(url)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .and_then(reqwest::blocking::Response::bytes)
        {
            Ok(bytes) => {
                let digest = Sha256::digest(&bytes);
                return Ok(hex::encode(digest));
            }
            Err(error) => {
                last_error = Some(error);
                if attempt < 5 {
                    std::thread::sleep(Duration::from_secs(attempt * 2));
                }
            }
        }
    }
    Err(format_error(format!(
        "failed to hash {url}: {}",
        last_error.map_or_else(|| "unknown error".to_string(), |error| error.to_string())
    )))
}

fn render_tesseract_catalog(
    policy: &TesseractSyncPolicy,
    tesseract: &[ResolvedTesseractVersion],
    leptonica: &ResolvedArtifact,
    tessdata: &BTreeMap<String, ResolvedArtifact>,
) -> String {
    let mut output = String::from(
        "# @generated by cargo xtask update-tesseract-catalog\n# Do not edit manually.\n\n",
    );
    output.push_str("[aliases]\n");
    writeln!(output, "default = \"{}\"", policy.default).expect("write to string cannot fail");
    writeln!(output, "latest  = \"{}\"\n", policy.latest).expect("write to string cannot fail");
    writeln!(output, "[leptonica.\"{}\"]", policy.leptonica_default)
        .expect("write to string cannot fail");
    writeln!(output, "sha256 = \"{}\"", leptonica.sha256).expect("write to string cannot fail");
    writeln!(output, "url    = \"{}\"\n", leptonica.url).expect("write to string cannot fail");
    for entry in tesseract {
        writeln!(output, "[tesseract.\"{}\"]", entry.version).expect("write to string cannot fail");
        writeln!(output, "leptonica = \"{}\"", entry.leptonica)
            .expect("write to string cannot fail");
        writeln!(output, "sha256    = \"{}\"", entry.sha256).expect("write to string cannot fail");
        writeln!(output, "url       = \"{}\"\n", entry.url).expect("write to string cannot fail");
    }
    writeln!(output, "[tessdata.{}]", policy.tessdata_flavor).expect("write to string cannot fail");
    writeln!(output, "commit = \"{}\"\n", policy.tessdata_commit)
        .expect("write to string cannot fail");
    for (language, artifact) in tessdata {
        writeln!(
            output,
            "[tessdata.{}.languages.{language}]",
            policy.tessdata_flavor
        )
        .expect("write to string cannot fail");
        writeln!(output, "sha256 = \"{}\"", artifact.sha256).expect("write to string cannot fail");
        writeln!(output, "url    = \"{}\"\n", artifact.url).expect("write to string cannot fail");
    }
    output
}

fn write_generated_file(path: &Path, contents: &str, options: &Options) -> Result<()> {
    let current = fs::read_to_string(path).ok();
    if current.as_deref() == Some(contents) {
        return Ok(());
    }
    match options.generated_write_mode {
        GeneratedWriteMode::Check => {
            return Err(format_error(format!("{} is stale", path.display())));
        }
        GeneratedWriteMode::DryRun => {
            println!("would update {}", path.display());
            return Ok(());
        }
        GeneratedWriteMode::Write => {}
    }
    fs::write(path, contents)
        .map_err(|error| format_error(format!("failed to write {}: {error}", path.display())))
}

fn sync_tesseract_feature_blocks(
    root: &Path,
    policy: &TesseractSyncPolicy,
    options: &Options,
) -> Result<()> {
    sync_tesseract_sys_features(
        &root.join("packages/tesseract-sys/Cargo.toml"),
        policy,
        options,
    )?;
    sync_tesseract_ocr_features(
        &root.join("packages/tesseract-ocr/Cargo.toml"),
        policy,
        options,
    )?;
    sync_ocr_plugin_features(&root.join("plugins/ocr-plugin/Cargo.toml"), policy, options)?;
    sync_bundled_plugins_features(
        &root.join("packages/bundled-plugins/Cargo.toml"),
        policy,
        options,
    )?;
    sync_bcode_features(&root.join("packages/bcode/Cargo.toml"), policy, options)
}

/// Writes the alias features shared by every crate in the Tesseract feature
/// chain. `-all` selects several versions, which only dynamic bundling supports.
fn set_tesseract_alias_features(
    features: &mut toml_edit::Table,
    prefix: &str,
    policy: &TesseractSyncPolicy,
    dynamic_dependencies: &[&str],
) {
    set_feature(features, prefix, &[format!("{prefix}-default")]);
    set_feature(
        features,
        &format!("{prefix}-default"),
        &[feature_name(prefix, &policy.default)],
    );
    set_feature(
        features,
        &format!("{prefix}-latest"),
        &[feature_name(prefix, &policy.latest)],
    );
    let mut all = vec![format!("{prefix}-dynamic")];
    all.extend(
        policy
            .versions
            .iter()
            .map(|version| feature_name(prefix, version)),
    );
    set_feature(features, &format!("{prefix}-all"), &all);
    let dynamic: Vec<String> = dynamic_dependencies
        .iter()
        .map(|&dependency| dependency.to_owned())
        .collect();
    set_feature(features, &format!("{prefix}-dynamic"), &dynamic);
}

fn feature_name(prefix: &str, version: &str) -> String {
    format!("{prefix}-v{}", version.replace('.', "-"))
}

fn array_item(value: &str) -> toml_edit::Value {
    toml_edit::Value::from(value)
}

fn set_feature(features: &mut toml_edit::Table, name: &str, deps: &[String]) {
    let mut array = toml_edit::Array::new();
    for dep in deps {
        array.push(array_item(dep));
    }
    features[name] = toml_edit::value(array);
}

fn load_cargo_toml(path: &Path) -> Result<toml_edit::DocumentMut> {
    let text = fs::read_to_string(path)
        .map_err(|error| format_error(format!("failed to read {}: {error}", path.display())))?;
    text.parse::<toml_edit::DocumentMut>()
        .map_err(|error| format_error(format!("failed to parse {}: {error}", path.display())))
}

fn features_table(document: &mut toml_edit::DocumentMut) -> Result<&mut toml_edit::Table> {
    document
        .get_mut("features")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| format_error("Cargo.toml must contain a [features] table"))
}

fn write_cargo_toml(
    path: &Path,
    document: &toml_edit::DocumentMut,
    options: &Options,
) -> Result<()> {
    write_generated_file(path, &document.to_string(), options)
}

fn sync_tesseract_sys_features(
    path: &Path,
    policy: &TesseractSyncPolicy,
    options: &Options,
) -> Result<()> {
    let mut document = load_cargo_toml(path)?;
    let features = features_table(&mut document)?;
    set_tesseract_alias_features(features, "bundled-tesseract", policy, &[]);
    set_feature(
        features,
        "bundled-tesseract-build",
        &[
            "dep:reqwest".to_owned(),
            "dep:sha2".to_owned(),
            "dep:zip".to_owned(),
        ],
    );
    for version in &policy.versions {
        set_feature(
            features,
            &feature_name("bundled-tesseract", version),
            &["bundled-tesseract-build".to_owned()],
        );
    }
    write_cargo_toml(path, &document, options)
}

fn sync_tesseract_ocr_features(
    path: &Path,
    policy: &TesseractSyncPolicy,
    options: &Options,
) -> Result<()> {
    let mut document = load_cargo_toml(path)?;
    let features = features_table(&mut document)?;
    set_tesseract_alias_features(
        features,
        "bundled-tesseract",
        policy,
        // A dynamic runtime is resolved from the bcode artifact's resources.
        &[
            "artifact-resources",
            "bcode_tesseract_sys/bundled-tesseract-dynamic",
        ],
    );
    for version in &policy.versions {
        let feature = feature_name("bundled-tesseract", version);
        set_feature(
            features,
            &feature,
            &[format!("bcode_tesseract_sys/{feature}")],
        );
    }
    write_cargo_toml(path, &document, options)
}

fn sync_ocr_plugin_features(
    path: &Path,
    policy: &TesseractSyncPolicy,
    options: &Options,
) -> Result<()> {
    let mut document = load_cargo_toml(path)?;
    let features = features_table(&mut document)?;
    set_tesseract_alias_features(
        features,
        "bundled-tesseract",
        policy,
        &["bcode_tesseract_ocr?/bundled-tesseract-dynamic"],
    );
    for version in &policy.versions {
        let feature = feature_name("bundled-tesseract", version);
        set_feature(
            features,
            &feature,
            &[
                "_bundled-tesseract-runtime".to_owned(),
                format!("bcode_tesseract_ocr/{feature}"),
            ],
        );
    }
    write_cargo_toml(path, &document, options)
}

fn sync_bundled_plugins_features(
    path: &Path,
    policy: &TesseractSyncPolicy,
    options: &Options,
) -> Result<()> {
    let mut document = load_cargo_toml(path)?;
    let features = features_table(&mut document)?;
    set_tesseract_alias_features(
        features,
        "bundled-ocr-tesseract",
        policy,
        &["bcode_ocr_plugin?/bundled-tesseract-dynamic"],
    );
    for version in &policy.versions {
        set_feature(
            features,
            &feature_name("bundled-ocr-tesseract", version),
            &[
                "static-bundled-ocr-plugin".to_owned(),
                format!(
                    "bcode_ocr_plugin/{}",
                    feature_name("bundled-tesseract", version)
                ),
            ],
        );
    }
    write_cargo_toml(path, &document, options)
}

fn sync_bcode_features(path: &Path, policy: &TesseractSyncPolicy, options: &Options) -> Result<()> {
    let mut document = load_cargo_toml(path)?;
    let features = features_table(&mut document)?;
    set_tesseract_alias_features(
        features,
        "bundled-ocr-tesseract",
        policy,
        &["bcode_bundled_plugins?/bundled-ocr-tesseract-dynamic"],
    );
    for version in &policy.versions {
        let feature = feature_name("bundled-ocr-tesseract", version);
        set_feature(
            features,
            &feature,
            &[
                "static-bundled-ocr-plugin".to_owned(),
                format!("bcode_bundled_plugins/{feature}"),
            ],
        );
    }
    write_cargo_toml(path, &document, options)
}

fn package_tesseract_runtimes(options: &Options) -> Result<()> {
    ensure_windows_release_runs_natively(&options.target, "package-tesseract-runtimes")?;
    let target_kind = TargetKind::parse(&options.target)?;
    let source = latest_bundled_runtime_root(&options.target)?;
    let binary = options
        .dev_binary
        .clone()
        .unwrap_or_else(|| built_binary(&options.target, target_kind));
    let binary_dir = binary.parent().ok_or_else(|| {
        format_error(format!(
            "failed to determine binary directory for {}",
            binary.display()
        ))
    })?;
    let destination = if options.out_dir == Path::new(DIST_DIR) {
        binary_dir.join("bcode-runtimes").join("tesseract")
    } else {
        options.out_dir.clone()
    };
    recreate_dir(&destination)?;
    copy_dir_recursive(&source, &destination)?;
    write_runtime_manifest(&destination)?;
    println!(
        "packaged bundled Tesseract runtimes: {} -> {}",
        source.display(),
        destination.display()
    );
    Ok(())
}

fn smoke_test_tesseract(options: &Options) -> Result<()> {
    ensure_windows_release_runs_natively(&options.target, "smoke-test-tesseract")?;
    let target_kind = TargetKind::parse(&options.target)?;
    let binary = options
        .dev_binary
        .clone()
        .unwrap_or_else(|| built_binary(&options.target, target_kind));
    let runtime_root = if options.out_dir == Path::new(DIST_DIR) {
        binary
            .parent()
            .ok_or_else(|| format_error("failed to determine binary directory"))?
            .join("bcode-runtimes")
            .join("tesseract")
    } else {
        options.out_dir.clone()
    };
    ensure_file(&binary)?;
    // The checks below run it from another directory.
    let binary = fs::canonicalize(binary)?;
    if options.out_dir == Path::new(DIST_DIR) && !runtime_root.exists() {
        // Static bundled builds carry Tesseract and tessdata in the executable.
        let binary_dir = binary
            .parent()
            .ok_or_else(|| format_error("failed to determine binary directory"))?;
        smoke_test_packaged_ocr(&binary, binary_dir, target_kind, None)?;
        println!(
            "smoke-tested statically bundled Tesseract in {}",
            binary.display()
        );
        return Ok(());
    }
    ensure_dir(&runtime_root)?;
    // Programs accept only an absolute runtime root from the environment.
    let runtime_root = fs::canonicalize(runtime_root)?;
    let expected_runtime = latest_bundled_runtime_root(&options.target)?;
    verify_packaged_runtime(&runtime_root, &expected_runtime)?;
    run_command(
        Command::new(&binary)
            .arg("--version")
            .env("BCODE_TESSERACT_RUNTIME_ROOT", &runtime_root),
    )?;
    run_dynamic_tesseract_smoke(&runtime_root)?;
    println!(
        "smoke-tested bcode binary with bundled Tesseract runtime root {}",
        runtime_root.display()
    );
    Ok(())
}

fn runtime_build_search_dirs(target: &str, root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![
        root.join("target")
            .join(target)
            .join("release")
            .join("build"),
        root.join("target").join(target).join("debug").join("build"),
    ];
    if target == host_target() {
        dirs.push(root.join("target").join("debug").join("build"));
    }
    dirs
}

fn latest_bundled_runtime_root(target: &str) -> Result<PathBuf> {
    runtime_build_search_dirs(target, &workspace_root())
        .into_iter()
        .filter(|dir| dir.is_dir())
        .flat_map(|dir| bundled_runtime_roots(&dir).unwrap_or_default())
        .max_by_key(|path| {
            path.metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
        })
        .ok_or_else(|| {
            format_error(
                "failed to find built bundled Tesseract runtimes; runtime trees exist only for builds with the bundled-ocr-tesseract-dynamic feature",
            )
        })
}

/// The runtimes that build scripts left below `build_dir`. Cargo names their output directories
/// `<package>/<hash>/out`, and before version 1.101 `<package>-<hash>/out`.
fn bundled_runtime_roots(build_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for package in fs::read_dir(build_dir)? {
        let package = package?.path();
        if !package.is_dir() {
            continue;
        }
        let mut units = vec![package.clone()];
        for unit in fs::read_dir(&package)? {
            units.push(unit?.path());
        }
        roots.extend(
            units
                .into_iter()
                .map(|unit| unit.join("out").join("bundled-runtimes"))
                .filter(|path| path.is_dir()),
        );
    }
    Ok(roots)
}

fn runtime_tree_manifest(root: &Path) -> Result<BTreeMap<String, (u64, String)>> {
    fn visit(
        root: &Path,
        directory: &Path,
        manifest: &mut BTreeMap<String, (u64, String)>,
    ) -> Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                return Err(format_error(format!(
                    "Tesseract runtime contains unsupported symlink {}",
                    path.display()
                )));
            }
            if file_type.is_dir() {
                visit(root, &path, manifest)?;
            } else if file_type.is_file() {
                let relative = zip_entry_name(path.strip_prefix(root).map_err(|_| {
                    format_error(format!("runtime path escaped root: {}", path.display()))
                })?)?;
                let length = entry.metadata()?.len();
                manifest.insert(relative, (length, archive_sha256(&path)?));
            }
        }
        Ok(())
    }

    let mut manifest = BTreeMap::new();
    visit(root, root, &mut manifest)?;
    Ok(manifest)
}

/// Checks that `packaged` holds exactly the files of `built` and the manifest that describes them.
fn verify_packaged_runtime(packaged: &Path, built: &Path) -> Result<()> {
    let mut expected = runtime_tree_manifest(built)?;
    let description = runtime_manifest(built)?;
    expected.insert(
        RUNTIME_MANIFEST.to_owned(),
        (
            description.len() as u64,
            sha256_bytes(description.as_bytes()),
        ),
    );
    let actual = runtime_tree_manifest(packaged)?;
    let mut differences = Vec::new();
    for (path, content) in &expected {
        match actual.get(path) {
            None => differences.push(format!("missing {path}")),
            Some(found) if found != content => differences.push(format!("changed {path}")),
            Some(_) => {}
        }
    }
    differences.extend(
        actual
            .keys()
            .filter(|path| !expected.contains_key(*path))
            .map(|path| format!("additional {path}")),
    );
    if differences.is_empty() {
        return Ok(());
    }
    Err(format_error(format!(
        "packaged Tesseract runtime {} does not exactly match built runtime {}: {}",
        packaged.display(),
        built.display(),
        differences.join(", ")
    )))
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    ensure_dir(source)?;
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if source_path.is_dir() {
            copy_dir_recursive(&source_path, &destination_path)?;
        } else {
            fs::copy(&source_path, &destination_path).map_err(|error| {
                format_error(format!(
                    "failed to copy {} to {}: {error}",
                    source_path.display(),
                    destination_path.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn write_runtime_manifest(runtime_root: &Path) -> Result<()> {
    fs::write(
        runtime_root.join(RUNTIME_MANIFEST),
        runtime_manifest(runtime_root)?,
    )?;
    Ok(())
}

/// The contents of the manifest for the runtimes below `runtime_root`.
fn runtime_manifest(runtime_root: &Path) -> Result<String> {
    let catalog = load_cargo_toml(
        &workspace_root().join("packages/tesseract-sys/bundled/catalog.generated.toml"),
    )?;
    let default = string_value(&catalog, &["aliases", "default"])
        .ok_or_else(|| format_error("catalog is missing aliases.default"))?;
    let latest = string_value(&catalog, &["aliases", "latest"])
        .ok_or_else(|| format_error("catalog is missing aliases.latest"))?;
    let mut versions = fs::read_dir(runtime_root)?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect::<Vec<_>>();
    versions.sort();
    if versions.is_empty() {
        return Err(format_error(format!(
            "bundled Tesseract runtime root {} contains no version directories",
            runtime_root.display()
        )));
    }
    let mut languages = Vec::new();
    if let Some(first_version) = versions.first() {
        let tessdata = runtime_root.join(first_version).join("tessdata");
        if tessdata.is_dir() {
            languages = fs::read_dir(tessdata)?
                .filter_map(std::result::Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter_map(|name| name.strip_suffix(".traineddata").map(str::to_string))
                .collect();
            languages.sort();
        }
    }
    Ok(format!(
        "{{\n  \"default\": \"{}\",\n  \"latest\": \"{}\",\n  \"versions\": [{}],\n  \"languages\": [{}]\n}}\n",
        json_escape(&default),
        json_escape(&latest),
        json_array(&versions),
        json_array(&languages)
    ))
}

fn json_array(values: &[String]) -> String {
    values
        .iter()
        .map(|value| format!("\"{}\"", json_escape(value)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn json_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root")
        .to_path_buf()
}

fn parse_features(value: &str) -> Result<Vec<String>> {
    let features = value
        .split(',')
        .map(str::trim)
        .filter(|feature| !feature.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if features.is_empty() {
        Err(format_error("--features requires at least one feature"))
    } else {
        Ok(features)
    }
}

fn selected_features(options: &Options, default_distribution: bool) -> Vec<String> {
    let mut features = options.features.clone().unwrap_or_else(|| {
        vec![if default_distribution {
            "distribution".to_owned()
        } else {
            "app".to_owned()
        }]
    });
    features.push("app".to_owned());
    features
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// How a release build ships bundled Tesseract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TesseractPackaging {
    /// No bundled Tesseract.
    None,
    /// Tesseract and tessdata are linked into the executable.
    Static,
    /// Runtime trees ship in `bcode-runtimes/tesseract` beside the executable.
    Dynamic,
}

impl TesseractPackaging {
    fn from_features(features: &[String]) -> Self {
        let bundled = features.iter().any(|feature| {
            feature == "distribution"
                || feature == "bundled-ocr-tesseract"
                || feature.starts_with("bundled-ocr-tesseract-")
        });
        let dynamic = features.iter().any(|feature| {
            feature == "bundled-ocr-tesseract-dynamic" || feature == "bundled-ocr-tesseract-all"
        });
        match (bundled, dynamic) {
            (false, _) => Self::None,
            (true, false) => Self::Static,
            (true, true) => Self::Dynamic,
        }
    }

    const fn ships_runtime_tree(self) -> bool {
        matches!(self, Self::Dynamic)
    }
}

fn generated_artifact_id() -> String {
    let unique = format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos()),
        env::var("GITHUB_RUN_ID").unwrap_or_default()
    );
    format!("bcode-{}", sha256_bytes(unique.as_bytes())[..32].to_owned())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BcodeBuildPurpose {
    Developer,
    Distribution,
}

impl BcodeBuildPurpose {
    const fn distribution_env(self) -> &'static str {
        match self {
            Self::Developer => "0",
            Self::Distribution => "1",
        }
    }
}

fn git_commit_timestamp() -> Option<String> {
    let output = Command::new("git")
        .args(["--no-pager", "show", "-s", "--format=%ct", "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    let timestamp = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && timestamp.parse::<u64>().is_ok_and(|value| value > 0))
        .then_some(timestamp)
}

fn build_bcode_release(
    target: &str,
    features: &[String],
    purpose: BcodeBuildPurpose,
) -> Result<()> {
    let artifact_id = generated_artifact_id();
    // Build deliberately before Cargo; build.rs only verifies and snapshots these bytes.
    let web_dist = xray_dev::build_web_dist(&workspace_root())?;
    let tui_bundle = selected_browser_bundle(features, purpose)?;
    let mut command = Command::new("cargo");
    // Embed only a bundle verified here; never one merely inherited from the environment.
    match &tui_bundle {
        Some(bundle) => command.env(TUI_WEB_BUNDLE_ENV, bundle),
        None => command.env_remove(TUI_WEB_BUNDLE_ENV),
    };
    command
        .env("BCODE_XRAY_WEB_DIST", &web_dist)
        .env("BCODE_ARTIFACT_ID", &artifact_id)
        .env("BCODE_DISTRIBUTION_BUILD", purpose.distribution_env());
    if purpose == BcodeBuildPurpose::Distribution {
        command.env(
            "BCODE_RELEASE_CHANNEL",
            env::var("BCODE_RELEASE_CHANNEL").unwrap_or_else(|_| "stable".to_owned()),
        );
        if env::var_os("SOURCE_DATE_EPOCH").is_none()
            && let Some(timestamp) = git_commit_timestamp()
        {
            command.env("SOURCE_DATE_EPOCH", timestamp);
        }
    }
    command
        .arg("build")
        .arg("--release")
        .arg("--package")
        .arg(PACKAGE_NAME)
        .arg("--bin")
        .arg(BINARY_NAME);
    command
        .arg("--no-default-features")
        .arg("--features")
        .arg(features.join(","))
        .arg("--target")
        .arg(target);
    run_command(&mut command)?;
    println!("built bcode artifact identity: {artifact_id}");
    Ok(())
}

fn build(options: &Options) -> Result<()> {
    let features = selected_features(options, false);
    build_bcode_release(&options.target, &features, BcodeBuildPurpose::Developer)
}

const TUI_WEB_BUNDLE_ENV: &str = "BCODE_TUI_WEB_BUNDLE";

fn features_enable_web_renderer(features: &[String]) -> bool {
    features
        .iter()
        .any(|feature| matches!(feature.as_str(), "distribution" | "web-renderer"))
}

/// Selects the browser TUI distribution to embed. Distribution builds with the web renderer
/// require one; developer builds embed one only when `BCODE_TUI_WEB_BUNDLE` names it.
fn selected_browser_bundle(
    features: &[String],
    purpose: BcodeBuildPurpose,
) -> Result<Option<PathBuf>> {
    if !features_enable_web_renderer(features) {
        return Ok(None);
    }
    let Some(source) = env::var_os(TUI_WEB_BUNDLE_ENV).map(PathBuf::from) else {
        if purpose == BcodeBuildPurpose::Distribution {
            return Err(format_error(
                "web releases require BCODE_TUI_WEB_BUNDLE pointing to a built immutable distribution",
            ));
        }
        return Ok(None);
    };
    verified_browser_bundle(&source)?;
    Ok(Some(source.canonicalize()?))
}

const BROWSER_BUNDLE_FILES: [&str; 9] = [
    "index.html",
    "bootstrap.js",
    "browser-session.js",
    "session-list.js",
    "launch-token.js",
    "interactive-surface.js",
    "bcode_tui_web.js",
    "bcode_tui_web_bg.wasm",
    "manifest.json",
];

/// Verifies a browser TUI distribution and returns the bytes of its files by name.
///
/// Builds embed the files from `root`, not these bytes.
fn verified_browser_bundle(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    if !fs::symlink_metadata(root)?.file_type().is_dir() {
        return Err(format_error(
            "browser bundle root must be a directory, not a link",
        ));
    }
    let entries = fs::read_dir(root)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<BTreeSet<_>>>()?;
    let expected = BROWSER_BUNDLE_FILES
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<BTreeSet<_>>();
    if entries != expected {
        return Err(format_error(
            "unexpected browser bundle directory inventory",
        ));
    }
    let mut files = BTreeMap::new();
    let mut total = 0_u64;
    for name in BROWSER_BUNDLE_FILES {
        let path = root.join(name);
        let metadata = fs::symlink_metadata(&path)?;
        let limit = if name == "manifest.json" {
            64 * 1024
        } else {
            64 * 1024 * 1024
        };
        if !metadata.file_type().is_file() || metadata.len() == 0 || metadata.len() > limit {
            return Err(format_error(format!("invalid browser bundle file: {name}")));
        }
        let mut bytes = Vec::new();
        File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
        total = total.saturating_add(bytes.len() as u64);
        if bytes.len() as u64 > limit || total > 96 * 1024 * 1024 {
            return Err(format_error("browser bundle exceeds bounds"));
        }
        if name == "bcode_tui_web_bg.wasm" {
            if !bytes.starts_with(b"\0asm\x01\0\0\0") || bytes.len() <= 8 {
                return Err(format_error("invalid browser WASM"));
            }
        } else {
            std::str::from_utf8(&bytes).map_err(|_| format_error("non-UTF8 browser asset"))?;
        }
        files.insert(name.to_owned(), bytes);
    }
    let manifest: serde_json::Value = serde_json::from_slice(&files["manifest.json"])
        .map_err(|error| format_error(format!("invalid browser manifest: {error}")))?;
    if manifest["schema_version"] != 2
        || manifest["protocol"]
            != serde_json::json!({"session_view":1,"browser_bridge":1,"canvas":1})
    {
        return Err(format_error("unsupported browser bundle protocol"));
    }
    let mut digests = BTreeMap::new();
    for (name, bytes) in files
        .iter()
        .filter(|(name, _)| name.as_str() != "manifest.json")
    {
        digests.insert(
            name.clone(),
            serde_json::json!({
                "bytes": bytes.len(), "sha256": hex::encode(Sha256::digest(bytes)),
            }),
        );
    }
    let inventory =
        serde_json::to_value(&digests).map_err(|error| format_error(error.to_string()))?;
    let canonical =
        serde_json::to_vec(&digests).map_err(|error| format_error(error.to_string()))?;
    let identity = hex::encode(Sha256::digest(canonical));
    if manifest["files"] != inventory || manifest["artifact_sha256"] != identity {
        return Err(format_error("browser bundle inventory/digest mismatch"));
    }
    Ok(files)
}

fn release(options: &Options) -> Result<()> {
    ensure_windows_release_runs_natively(&options.target, "release")?;
    let features = selected_features(options, true);
    let tesseract = TesseractPackaging::from_features(&features);
    let target_kind = TargetKind::parse(&options.target)?;
    // Fail before compiling when a required browser bundle is missing or invalid.
    selected_browser_bundle(&features, BcodeBuildPurpose::Distribution)?;
    if target_kind == TargetKind::Windows {
        windows_signing_configuration()?;
    }
    build_bcode_release(&options.target, &features, BcodeBuildPurpose::Distribution)?;

    let binary = built_binary(&options.target, target_kind);
    ensure_file(&binary)?;
    let artifact_id_before_postprocessing = if options.target == host_target() {
        Some(probe_artifact_identity(&binary)?)
    } else {
        None
    };
    if target_kind == TargetKind::Macos {
        sign_macos_release_binary(&binary)?;
        verify_macos_signature(&binary)?;
    } else if target_kind == TargetKind::Linux {
        strip_binary(&binary);
    } else if target_kind == TargetKind::Windows {
        sign_windows_release_binary_if_configured(&binary)?;
    }
    if let Some(expected_artifact_id) = artifact_id_before_postprocessing.as_deref() {
        let actual_artifact_id = probe_artifact_identity(&binary)?;
        if actual_artifact_id != expected_artifact_id {
            return Err(format_error(format!(
                "artifact identity changed during signing/stripping: expected {expected_artifact_id}, found {actual_artifact_id}"
            )));
        }
        println!("verified post-processing artifact identity: {actual_artifact_id}");
    }

    let staging_dir = staging_dir(options);
    recreate_dir(&staging_dir)?;
    let staged_binary = staging_dir.join(binary_file_name(target_kind));
    copy_release_binary(&binary, &staged_binary)?;
    if let Some(expected_artifact_id) = artifact_id_before_postprocessing.as_deref() {
        let staged_artifact_id = probe_artifact_identity(&staged_binary)?;
        if staged_artifact_id != expected_artifact_id {
            return Err(format_error(format!(
                "artifact identity changed while staging release: expected {expected_artifact_id}, found {staged_artifact_id}"
            )));
        }
    }
    if tesseract.ships_runtime_tree() {
        let runtime_source = latest_bundled_runtime_root(&options.target)?;
        let runtime_destination = staging_dir.join("bcode-runtimes").join("tesseract");
        recreate_dir(&runtime_destination)?;
        copy_dir_recursive(&runtime_source, &runtime_destination)?;
        write_runtime_manifest(&runtime_destination)?;
    }

    let archive = archive_path(options, target_kind);
    if archive.exists() {
        fs::remove_file(&archive)?;
    }
    create_archive(&archive, &staging_dir)?;

    if target_kind == TargetKind::Macos && !options.skip_notarize {
        notarize_macos_archive(&archive)?;
    }

    write_checksum(&archive)?;
    println!("release artifact: {}", archive.display());
    Ok(())
}

fn verify_release(options: &Options) -> Result<()> {
    let features = selected_features(options, true);
    let tesseract = TesseractPackaging::from_features(&features);
    let target_kind = TargetKind::parse(&options.target)?;
    let archive = archive_path(options, target_kind);
    ensure_file(&archive)?;
    ensure_file(&checksum_path(&archive))?;
    verify_checksum(&archive)?;
    verify_archive_contents(&archive, target_kind, tesseract)?;
    if target_kind == TargetKind::Macos {
        let binary = built_binary(&options.target, target_kind);
        ensure_file(&binary)?;
        verify_macos_signature(&binary)?;
    } else if target_kind == TargetKind::Windows && windows_signing_requested()? {
        verify_windows_signature(&built_binary(&options.target, target_kind))?;
    }
    if options.target == host_target() {
        smoke_test_release_archive(
            &archive,
            target_kind,
            tesseract,
            features_enable_web_renderer(&features),
            normalize_release_version(&options.version)?,
        )?;
    } else {
        println!(
            "skipping extracted artifact execution for non-host target {} on {}",
            options.target,
            host_target()
        );
    }

    println!("verified release artifact: {}", archive.display());
    Ok(())
}

fn ensure_windows_release_runs_natively(target: &str, operation: &str) -> Result<()> {
    if TargetKind::parse(target)? != TargetKind::Windows {
        return Ok(());
    }
    let host = host_target();
    if target != host {
        return Err(format_error(format!(
            "{operation} requires a native Windows host matching target `{target}`; current host is `{host}`"
        )));
    }
    Ok(())
}

fn dev_release(options: &Options) -> Result<()> {
    ensure_windows_release_runs_natively(&options.target, "dev-release")?;
    let features = selected_features(options, true);
    let target_kind = TargetKind::parse(&options.target)?;
    build_bcode_release(&options.target, &features, BcodeBuildPurpose::Developer)?;
    let binary = built_binary(&options.target, target_kind);
    ensure_file(&binary)?;
    let artifact_id_before_postprocessing = if options.target == host_target() {
        Some(probe_artifact_identity(&binary)?)
    } else {
        None
    };

    match target_kind {
        TargetKind::Macos => {
            let (signing_identity, keychain) = ensure_dev_codesign_identity(
                &options.dev_identity,
                options.allow_create_dev_identity,
            )?;
            sign_macos_dev_binary(&binary, &signing_identity, keychain.as_deref())?;
            verify_macos_signature(&binary)?;
            println!(
                "dev release ready: {} signed with identity `{}`",
                binary.display(),
                options.dev_identity
            );
        }
        TargetKind::Linux => {
            strip_binary(&binary);
            println!("dev release ready: {}", binary.display());
        }
        TargetKind::Windows => {
            println!("dev release ready: {}", binary.display());
        }
    }

    if let Some(expected_artifact_id) = artifact_id_before_postprocessing {
        let actual_artifact_id = probe_artifact_identity(&binary)?;
        if actual_artifact_id != expected_artifact_id {
            return Err(format_error(format!(
                "artifact identity changed during signing/stripping: expected {expected_artifact_id}, found {actual_artifact_id}"
            )));
        }
        println!("verified post-processing artifact identity: {actual_artifact_id}");
        let mut prepare = Command::new(&binary);
        prepare.args(["server", "prepare-image"]);
        // Do not inherit the invoking daemon's endpoint/artifact identity. Preserve
        // the user's config/state scope so preparation benefits the next normal launch.
        for key in [
            "BCODE_IPC_ENDPOINT",
            "BCODE_IPC_ENDPOINT_NAMESPACE",
            "BCODE_DAEMON_LOG",
            "BCODE_DAEMON_READY_STDOUT",
            "BCODE_EXECUTABLE_DIGEST",
            "BCODE_STARTUP_CORRELATION",
        ] {
            prepare.env_remove(key);
        }
        run_command(&mut prepare)?;
        println!("prepared immutable daemon image for the next launch");
    }

    Ok(())
}

fn dev_sign(options: &Options) -> Result<()> {
    let target_kind = TargetKind::parse(&options.target)?;
    if target_kind != TargetKind::Macos {
        return Err(format_error(
            "dev-sign is currently only supported on macOS",
        ));
    }

    let binary = options
        .dev_binary
        .clone()
        .unwrap_or_else(|| built_binary(&options.target, target_kind));
    ensure_file(&binary)?;
    let (signing_identity, keychain) =
        ensure_dev_codesign_identity(&options.dev_identity, options.allow_create_dev_identity)?;
    sign_macos_dev_binary(&binary, &signing_identity, keychain.as_deref())?;
    verify_macos_signature(&binary)?;
    println!(
        "dev-signed {} with identity `{}`",
        binary.display(),
        options.dev_identity
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Macos,
    Linux,
    Windows,
}

impl TargetKind {
    fn parse(target: &str) -> Result<Self> {
        match target {
            "aarch64-apple-darwin" | "x86_64-apple-darwin" => Ok(Self::Macos),
            "aarch64-unknown-linux-gnu" | "x86_64-unknown-linux-gnu" => Ok(Self::Linux),
            "x86_64-pc-windows-msvc" => Ok(Self::Windows),
            "x86_64-windows" => Err(format_error(
                "unsupported release target `x86_64-windows`; use `x86_64-pc-windows-msvc`",
            )),
            _ => Err(format_error(format!(
                "unsupported release target `{target}`; supported targets are listed by `cargo xtask help`"
            ))),
        }
    }
}

fn ensure_dev_codesign_identity(
    identity: &str,
    allow_create: bool,
) -> Result<(String, Option<PathBuf>)> {
    if allow_create && identity == DEFAULT_DEV_CODESIGN_IDENTITY {
        return ensure_default_dev_codesign_identity(identity);
    }

    if let Some(identity_hash) = codesign_identity_hash(identity)? {
        return Ok((identity_hash, None));
    }

    Err(format_error(format!(
        "code-signing identity `{identity}` was not found; create it or choose another with --identity"
    )))
}

fn ensure_default_dev_codesign_identity(identity: &str) -> Result<(String, Option<PathBuf>)> {
    if let Some(signing_identity) = existing_default_dev_codesign_identity(identity)? {
        return Ok(signing_identity);
    }

    println!("creating local development code-signing identity `{identity}`");
    create_and_verify_default_dev_codesign_identity(identity)?
        .map_or_else(|| recreate_unusable_dev_codesign_identity(identity), Ok)
}

fn existing_default_dev_codesign_identity(
    identity: &str,
) -> Result<Option<(String, Option<PathBuf>)>> {
    let keychain = dev_codesign_keychain_dir()?.join(DEV_CODESIGN_KEYCHAIN_NAME);
    let password_path = dev_codesign_keychain_dir()?.join(DEV_CODESIGN_PASSWORD_FILE);
    if !keychain.exists() || !password_path.exists() {
        return Ok(None);
    }

    let password = fs::read_to_string(password_path)?.trim().to_owned();
    configure_dev_codesign_keychain(&keychain, &password)?;
    let Some(identity_hash) = codesign_identity_hash_in_keychain(identity, &keychain)? else {
        return Ok(None);
    };

    if dev_codesign_identity_can_sign(&identity_hash, &keychain)? {
        Ok(Some((identity_hash, Some(keychain))))
    } else {
        Ok(None)
    }
}

fn recreate_unusable_dev_codesign_identity(identity: &str) -> Result<(String, Option<PathBuf>)> {
    println!("recreating unusable local development code-signing identity `{identity}`");
    let keychain_dir = dev_codesign_keychain_dir()?;
    if keychain_dir.exists() {
        fs::remove_dir_all(&keychain_dir)?;
    }
    create_and_verify_default_dev_codesign_identity(identity)?.map_or_else(
        || import_default_dev_identity_into_user_keychain(identity),
        Ok,
    )
}

fn import_default_dev_identity_into_user_keychain(
    identity: &str,
) -> Result<(String, Option<PathBuf>)> {
    println!("importing local development code-signing identity `{identity}` into user keychain");
    let keychain = default_user_keychain()?;
    if let Some(identity_hash) = codesign_identity_hash_in_keychain(identity, &keychain)?
        && dev_codesign_identity_can_sign(&identity_hash, &keychain)?
    {
        return Ok((identity_hash, Some(keychain)));
    }

    let certificate = PathBuf::from("target/xtask/dev-codesign/bcode-dev.cert.pem");
    let p12 = PathBuf::from("target/xtask/dev-codesign/bcode-dev.p12");

    ensure_file(&certificate)?;
    ensure_file(&p12)?;

    run_command(
        Command::new("security")
            .arg("import")
            .arg(&p12)
            .arg("-P")
            .arg(DEV_CODESIGN_P12_PASSWORD)
            .arg("-A")
            .arg("-f")
            .arg("pkcs12")
            .arg("-k")
            .arg(&keychain)
            .arg("-T")
            .arg("/usr/bin/codesign")
            .arg("-T")
            .arg("/usr/bin/security"),
    )?;

    let Some(identity_hash) = codesign_identity_hash_in_keychain(identity, &keychain)? else {
        return Err(format_error(format!(
            "imported `{identity}`, but codesign still cannot find it in the user keychain"
        )));
    };

    if dev_codesign_identity_can_sign(&identity_hash, &keychain)? {
        Ok((identity_hash, Some(keychain)))
    } else {
        Err(format_error(format!(
            "imported `{identity}`, but codesign cannot use it to sign"
        )))
    }
}

fn default_user_keychain() -> Result<PathBuf> {
    let output = command_output(
        Command::new("security")
            .arg("default-keychain")
            .arg("-d")
            .arg("user"),
    )?;
    let keychain = output.trim().trim_matches('"');
    if keychain.is_empty() {
        Err(format_error(
            "security default-keychain returned an empty path",
        ))
    } else {
        Ok(PathBuf::from(keychain))
    }
}

fn create_and_verify_default_dev_codesign_identity(
    identity: &str,
) -> Result<Option<(String, Option<PathBuf>)>> {
    let keychain = create_default_dev_codesign_identity(identity)?;
    let Some(identity_hash) = codesign_identity_hash_in_keychain(identity, &keychain)? else {
        return Ok(None);
    };

    if dev_codesign_identity_can_sign(&identity_hash, &keychain)? {
        Ok(Some((identity_hash, Some(keychain))))
    } else {
        Ok(None)
    }
}

fn codesign_identity_hash(identity: &str) -> Result<Option<String>> {
    let output = command_output(
        Command::new("security")
            .arg("find-identity")
            .arg("-v")
            .arg("-p")
            .arg("codesigning"),
    )?;
    Ok(find_identity_hash(&output, identity))
}

fn codesign_identity_hash_in_keychain(identity: &str, keychain: &Path) -> Result<Option<String>> {
    let output = command_output(
        Command::new("security")
            .arg("find-identity")
            .arg("-v")
            .arg("-p")
            .arg("codesigning")
            .arg(keychain),
    )?;
    Ok(find_identity_hash(&output, identity))
}

fn find_identity_hash(output: &str, identity: &str) -> Option<String> {
    output.lines().find_map(|line| {
        if line.contains(identity) {
            line.split_whitespace().nth(1).map(str::to_owned)
        } else {
            None
        }
    })
}

fn create_default_dev_codesign_identity(identity: &str) -> Result<PathBuf> {
    let keychain_dir = dev_codesign_keychain_dir()?;
    fs::create_dir_all(&keychain_dir)?;
    let keychain = keychain_dir.join(DEV_CODESIGN_KEYCHAIN_NAME);
    let password_path = keychain_dir.join(DEV_CODESIGN_PASSWORD_FILE);
    let password = ensure_dev_codesign_password(&password_path)?;

    if !keychain.exists() {
        run_sensitive_command(
            Command::new("security")
                .arg("create-keychain")
                .arg("-p")
                .arg(&password)
                .arg(&keychain),
            "security create-keychain <bcode dev keychain>",
        )?;
    }

    configure_dev_codesign_keychain(&keychain, &password)?;

    let dir = PathBuf::from("target/xtask/dev-codesign");
    recreate_dir(&dir)?;
    let key = dir.join("bcode-dev.key.pem");
    let certificate = dir.join("bcode-dev.cert.pem");
    let p12 = dir.join("bcode-dev.p12");

    run_command(
        Command::new("openssl")
            .arg("req")
            .arg("-new")
            .arg("-newkey")
            .arg("rsa:2048")
            .arg("-x509")
            .arg("-days")
            .arg("3650")
            .arg("-nodes")
            .arg("-subj")
            .arg(format!("/CN={identity}/"))
            .arg("-addext")
            .arg("basicConstraints=critical,CA:FALSE")
            .arg("-addext")
            .arg("keyUsage=critical,digitalSignature")
            .arg("-addext")
            .arg("extendedKeyUsage=codeSigning")
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&certificate),
    )?;

    run_command(
        Command::new("openssl")
            .arg("pkcs12")
            .arg("-export")
            .arg("-out")
            .arg(&p12)
            .arg("-inkey")
            .arg(&key)
            .arg("-in")
            .arg(&certificate)
            .arg("-passout")
            .arg(format!("pass:{DEV_CODESIGN_P12_PASSWORD}")),
    )?;

    run_command(
        Command::new("security")
            .arg("import")
            .arg(&p12)
            .arg("-P")
            .arg(DEV_CODESIGN_P12_PASSWORD)
            .arg("-f")
            .arg("pkcs12")
            .arg("-k")
            .arg(&keychain)
            .arg("-T")
            .arg("/usr/bin/codesign")
            .arg("-T")
            .arg("/usr/bin/security"),
    )?;

    trust_dev_codesign_certificate(&certificate, &keychain)?;

    run_sensitive_command(
        Command::new("security")
            .arg("set-key-partition-list")
            .arg("-S")
            .arg("apple-tool:,apple:,codesign:")
            .arg("-s")
            .arg("-k")
            .arg(&password)
            .arg(&keychain),
        "security set-key-partition-list <bcode dev keychain>",
    )?;

    Ok(keychain)
}

fn trust_dev_codesign_certificate(certificate: &Path, keychain: &Path) -> Result<()> {
    run_command(
        Command::new("security")
            .arg("add-trusted-cert")
            .arg("-r")
            .arg("trustRoot")
            .arg("-p")
            .arg("codeSign")
            .arg("-k")
            .arg(keychain)
            .arg(certificate),
    )
}

fn configure_dev_codesign_keychain(keychain: &Path, password: &str) -> Result<()> {
    run_sensitive_command(
        Command::new("security")
            .arg("unlock-keychain")
            .arg("-p")
            .arg(password)
            .arg(keychain),
        "security unlock-keychain <bcode dev keychain>",
    )?;

    run_command(
        Command::new("security")
            .arg("set-keychain-settings")
            .arg("-lut")
            .arg("21600")
            .arg(keychain),
    )?;
    add_keychain_to_user_search_list(keychain)
}

fn dev_codesign_identity_can_sign(identity_hash: &str, keychain: &Path) -> Result<bool> {
    let probe = PathBuf::from("target/xtask/dev-codesign/codesign-probe");
    if let Some(parent) = probe.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy("/usr/bin/true", &probe).map_err(|error| {
        format_error(format!(
            "failed to create codesign probe {}: {error}",
            probe.display()
        ))
    })?;

    let status = Command::new("codesign")
        .arg("--force")
        .arg("--keychain")
        .arg(keychain)
        .arg("--sign")
        .arg(identity_hash)
        .arg(&probe)
        .status()
        .map_err(|error| format_error(format!("failed to run codesign probe: {error}")))?;

    Ok(status.success())
}

fn add_keychain_to_user_search_list(keychain: &Path) -> Result<()> {
    let output = command_output(
        Command::new("security")
            .arg("list-keychains")
            .arg("-d")
            .arg("user"),
    )?;

    let keychain_text = keychain.to_string_lossy();
    let mut keychains = vec![keychain.to_path_buf()];
    keychains.extend(output.lines().filter_map(|line| {
        let existing = line.trim().trim_matches('"');
        if existing.is_empty() || existing == keychain_text {
            None
        } else {
            Some(PathBuf::from(existing))
        }
    }));

    let mut command = Command::new("security");
    command
        .arg("list-keychains")
        .arg("-d")
        .arg("user")
        .arg("-s");
    for listed_keychain in keychains {
        command.arg(listed_keychain);
    }
    run_command(&mut command)
}

fn dev_codesign_keychain_dir() -> Result<PathBuf> {
    let home = env::var("HOME").map_err(|_| format_error("HOME is required for dev signing"))?;
    Ok(PathBuf::from(home).join(DEV_CODESIGN_KEYCHAIN_RELATIVE_DIR))
}

fn ensure_dev_codesign_password(path: &Path) -> Result<String> {
    if path.exists() {
        return fs::read_to_string(path)
            .map(|password| password.trim().to_owned())
            .map_err(Into::into);
    }

    let password = command_output(Command::new("openssl").arg("rand").arg("-hex").arg("32"))?
        .trim()
        .to_owned();
    fs::write(path, format!("{password}\n"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(password)
}

fn sign_macos_dev_binary(binary: &Path, identity: &str, keychain: Option<&Path>) -> Result<()> {
    let mut command = Command::new("codesign");
    command.arg("--force");
    if let Some(keychain) = keychain {
        command.arg("--keychain").arg(keychain);
    }
    command.arg("--sign").arg(identity).arg(binary);
    run_command(&mut command)
}

fn windows_signing_configuration() -> Result<Option<(std::ffi::OsString, String)>> {
    windows_signing_configuration_from(
        env::var_os("WINDOWS_CODESIGN_CERTIFICATE_PFX_PATH"),
        env::var("WINDOWS_CODESIGN_CERTIFICATE_PASSWORD").ok(),
    )
}

fn windows_signing_configuration_from(
    certificate: Option<std::ffi::OsString>,
    password: Option<String>,
) -> Result<Option<(std::ffi::OsString, String)>> {
    let certificate = certificate.filter(|value| !value.is_empty());
    let password = password.filter(|value| !value.is_empty());
    match (certificate, password) {
        (None, None) => Ok(None),
        (Some(certificate), Some(password)) => Ok(Some((certificate, password))),
        (Some(_), None) => Err(format_error(
            "WINDOWS_CODESIGN_CERTIFICATE_PASSWORD is required when Windows signing is configured",
        )),
        (None, Some(_)) => Err(format_error(
            "WINDOWS_CODESIGN_CERTIFICATE_PFX_PATH is required when a Windows signing password is configured",
        )),
    }
}

fn windows_signing_requested() -> Result<bool> {
    Ok(windows_signing_configuration()?.is_some())
}

fn sign_windows_release_binary_if_configured(binary: &Path) -> Result<()> {
    let Some((certificate, password)) = windows_signing_configuration()? else {
        println!(
            "WINDOWS_CODESIGN_CERTIFICATE_PFX_PATH not set; leaving {} unsigned",
            binary.display()
        );
        return Ok(());
    };
    run_sensitive_command(
        Command::new("signtool")
            .arg("sign")
            .arg("/fd")
            .arg("SHA256")
            .arg("/td")
            .arg("SHA256")
            .arg("/tr")
            .arg(WINDOWS_TIMESTAMP_URL)
            .arg("/f")
            .arg(certificate)
            .arg("/p")
            .arg(password)
            .arg(binary),
        "signtool sign /fd SHA256 /td SHA256 /tr <timestamp-url> /f <certificate> /p <redacted> <binary>",
    )?;
    verify_windows_signature(binary)
}

fn verify_windows_signature(binary: &Path) -> Result<()> {
    ensure_file(binary)?;
    run_command(
        Command::new("signtool")
            .arg("verify")
            .arg("/pa")
            .arg("/all")
            .arg("/tw")
            .arg("/v")
            .arg(binary),
    )
}

fn sign_macos_release_binary(binary: &Path) -> Result<()> {
    if let Some(identity) = nonempty_env("APPLE_CODESIGN_IDENTITY") {
        return sign_macos_binary(binary, &identity, true);
    }
    // Apple silicon runs no program without a signature, but accepts one without an identity.
    // The hardened runtime would keep such a program from loading plugin libraries.
    println!("APPLE_CODESIGN_IDENTITY not set; signing ad hoc");
    sign_macos_binary(binary, "-", false)
}

/// A variable's value. Workflows pass secrets that do not exist as empty ones.
fn nonempty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn sign_macos_binary(binary: &Path, identity: &str, hardened_runtime: bool) -> Result<()> {
    let mut command = Command::new("codesign");
    command.arg("--force");
    if hardened_runtime {
        command.arg("--options").arg("runtime");
        command.arg("--timestamp");
    }
    command.arg("--sign").arg(identity).arg(binary);
    run_command(&mut command)
}

fn verify_macos_signature(binary: &Path) -> Result<()> {
    run_command(
        Command::new("codesign")
            .arg("--verify")
            .arg("--strict")
            .arg("--verbose=2")
            .arg(binary),
    )?;
    run_command(
        Command::new("codesign")
            .arg("-dv")
            .arg("--verbose=4")
            .arg(binary),
    )
}

fn notarize_macos_archive(archive: &Path) -> Result<()> {
    // Apple notarizes only what a Developer ID signed.
    if nonempty_env("APPLE_CODESIGN_IDENTITY").is_none() {
        println!("APPLE_CODESIGN_IDENTITY not set; skipping notarization");
        return Ok(());
    }
    let Some(apple_id) = nonempty_env("APPLE_ID") else {
        println!("APPLE_ID not set; skipping notarization");
        return Ok(());
    };
    let password = nonempty_env("APPLE_APP_SPECIFIC_PASSWORD").ok_or_else(|| {
        format_error("APPLE_APP_SPECIFIC_PASSWORD is required when APPLE_ID is set")
    })?;
    let team_id = nonempty_env("APPLE_TEAM_ID")
        .ok_or_else(|| format_error("APPLE_TEAM_ID is required when APPLE_ID is set"))?;

    run_sensitive_command(
        Command::new("xcrun")
            .arg("notarytool")
            .arg("submit")
            .arg(archive)
            .arg("--apple-id")
            .arg(apple_id)
            .arg("--password")
            .arg(password)
            .arg("--team-id")
            .arg(team_id)
            .arg("--wait"),
        &format!(
            "xcrun notarytool submit {} --apple-id <redacted> --password <redacted> \
             --team-id <redacted> --wait",
            archive.display()
        ),
    )
}

fn strip_binary(binary: &Path) {
    match Command::new("strip").arg(binary).status() {
        Ok(status) if status.success() => println!("stripped {}", binary.display()),
        Ok(_) | Err(_) => println!("strip unavailable or failed; continuing without stripping"),
    }
}

fn validate_archive_destination(archive: &Path, staging_dir: &Path) -> Result<()> {
    let staging = staging_dir.canonicalize().map_err(|error| {
        format_error(format!(
            "failed to canonicalize release staging directory {}: {error}",
            staging_dir.display()
        ))
    })?;
    if archive.exists() {
        let metadata = fs::symlink_metadata(archive)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format_error(format!(
                "refusing unsafe release archive destination {}",
                archive.display()
            )));
        }
    }
    let parent = archive
        .parent()
        .ok_or_else(|| format_error("archive path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    if parent.starts_with(&staging) {
        return Err(format_error(
            "release archive destination must not be inside its staging tree",
        ));
    }
    Ok(())
}

fn create_archive(archive: &Path, staging_dir: &Path) -> Result<()> {
    validate_archive_destination(archive, staging_dir)?;
    if archive
        .extension()
        .is_some_and(|extension| extension == "zip")
    {
        create_zip_archive(archive, staging_dir)
    } else {
        run_command(
            Command::new("tar")
                .arg("-czf")
                .arg(archive)
                .arg("-C")
                .arg(staging_dir)
                .arg("."),
        )
    }
}

fn create_zip_archive(archive: &Path, staging_dir: &Path) -> Result<()> {
    validate_archive_destination(archive, staging_dir)?;
    let mut paths = archive_source_files(staging_dir)?;
    paths.sort();
    let file = File::create(archive)?;
    let mut writer = zip::ZipWriter::new(file);
    for path in paths {
        let relative = path.strip_prefix(staging_dir).map_err(|error| {
            format_error(format!(
                "failed to make {} relative to {}: {error}",
                path.display(),
                staging_dir.display()
            ))
        })?;
        let name = zip_entry_name(relative)?;
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(archive_file_mode(&path)?);
        writer.start_file(name, options)?;
        let mut source = File::open(&path)?;
        io::copy(&mut source, &mut writer)?;
    }
    writer.finish()?;
    Ok(())
}

fn archive_file_mode(path: &Path) -> Result<u32> {
    let permissions = path.metadata()?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        Ok(permissions.mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        Ok(if permissions.readonly() { 0o444 } else { 0o644 })
    }
}

fn archive_source_files(root: &Path) -> Result<Vec<PathBuf>> {
    let canonical_root = root.canonicalize().map_err(|error| {
        format_error(format!(
            "failed to canonicalize release staging root {}: {error}",
            root.display()
        ))
    })?;
    let mut files = Vec::new();
    collect_archive_source_files(root, &canonical_root, &mut files)?;
    Ok(files)
}

fn collect_archive_source_files(
    directory: &Path,
    canonical_root: &Path,
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(format_error(format!(
                "release staging contains symbolic link {}",
                path.display()
            )));
        }
        let canonical = path.canonicalize().map_err(|error| {
            format_error(format!(
                "failed to canonicalize release staging entry {}: {error}",
                path.display()
            ))
        })?;
        if !canonical.starts_with(canonical_root) {
            return Err(format_error(format!(
                "release staging entry escapes its authorized root: {}",
                path.display()
            )));
        }
        if metadata.is_dir() {
            collect_archive_source_files(&path, canonical_root, files)?;
        } else if metadata.is_file() {
            files.push(path);
        } else {
            return Err(format_error(format!(
                "release staging contains unsupported entry {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn zip_entry_name(path: &Path) -> Result<String> {
    let components = path
        .components()
        .map(|component| match component {
            std::path::Component::Normal(value) => {
                value.to_str().map(str::to_owned).ok_or_else(|| {
                    format_error(format!("release path is not UTF-8: {}", path.display()))
                })
            }
            _ => Err(format_error(format!(
                "release path is not a safe relative path: {}",
                path.display()
            ))),
        })
        .collect::<Result<Vec<_>>>()?;
    if components.is_empty() {
        return Err(format_error("release archive entry path is empty"));
    }
    Ok(components.join("/"))
}

fn archive_sha256(archive: &Path) -> Result<String> {
    let mut file = File::open(archive)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn write_checksum(archive: &Path) -> Result<()> {
    let file_name = archive
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| format_error("archive path has no UTF-8 file name"))?;
    let checksum = checksum_path(archive);
    fs::write(
        checksum,
        format!("{}  {file_name}\n", archive_sha256(archive)?),
    )?;
    Ok(())
}

fn verify_checksum(archive: &Path) -> Result<()> {
    let checksum_path = checksum_path(archive);
    let checksum_text = fs::read_to_string(&checksum_path)?;
    let mut fields = checksum_text.split_whitespace();
    let expected = fields
        .next()
        .ok_or_else(|| format_error(format!("empty checksum file {}", checksum_path.display())))?;
    let listed_name = fields.next().ok_or_else(|| {
        format_error(format!(
            "checksum file {} omits its archive filename",
            checksum_path.display()
        ))
    })?;
    if fields.next().is_some()
        || expected.len() != 64
        || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
        || listed_name.strip_prefix('*').unwrap_or(listed_name)
            != archive
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or_default()
    {
        return Err(format_error(format!(
            "checksum file {} has invalid or mismatched contents",
            checksum_path.display()
        )));
    }
    let actual = archive_sha256(archive)?;
    if expected.eq_ignore_ascii_case(&actual) {
        Ok(())
    } else {
        Err(format_error(format!(
            "checksum mismatch for {}: expected {expected}, got {actual}",
            archive.display()
        )))
    }
}

fn verify_archive_contents(
    archive: &Path,
    target_kind: TargetKind,
    tesseract: TesseractPackaging,
) -> Result<()> {
    if target_kind == TargetKind::Linux {
        return verify_tar_archive_contents(archive, target_kind, tesseract);
    }
    let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
    let mut entries = std::collections::BTreeSet::new();
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        if !entry.is_dir() {
            entries.insert(entry.name().to_owned());
        }
    }
    verify_required_archive_entries(&entries, archive, target_kind, tesseract)
}

fn verify_tar_archive_contents(
    archive: &Path,
    target_kind: TargetKind,
    tesseract: TesseractPackaging,
) -> Result<()> {
    let listing = command_output(Command::new("tar").arg("-tzf").arg(archive))?;
    let entries = listing
        .lines()
        .map(|entry| entry.trim_start_matches("./").to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    verify_required_archive_entries(&entries, archive, target_kind, tesseract)
}

fn verification_extraction_path(archive: &Path) -> PathBuf {
    archive
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(
            ".{}-{}-{}.verify",
            archive
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("archive"),
            std::process::id(),
            next_verification_temp_id()
        ))
}

fn next_verification_temp_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn smoke_test_release_archive(
    archive: &Path,
    target_kind: TargetKind,
    tesseract: TesseractPackaging,
    web_renderer: bool,
    expected_version: &str,
) -> Result<()> {
    let extraction = verification_extraction_path(archive);
    recreate_dir(&extraction)?;
    let extraction = fs::canonicalize(extraction)?;
    let result = smoke_test_release_archive_in(
        archive,
        target_kind,
        &extraction,
        tesseract,
        web_renderer,
        expected_version,
    );
    let cleanup = fs::remove_dir_all(&extraction);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error.into()),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn expected_binary_version(version: &str) -> String {
    format!("{BINARY_NAME} v{version}")
}

fn verify_binary_version(command: &mut Command, expected_version: &str) -> Result<()> {
    let output = command_output(command)?;
    let expected = expected_binary_version(expected_version);
    let actual = output.trim();
    if actual != expected {
        return Err(format_error(format!(
            "packaged version mismatch: expected {expected:?}, found {actual:?}"
        )));
    }
    println!("verified packaged version: {actual}");
    Ok(())
}

fn probe_artifact_identity(binary: &Path) -> Result<String> {
    let output = Command::new(binary).arg("artifact-id").output()?;
    if !output.status.success() {
        return Err(format_error(format!(
            "artifact identity probe failed for {}: {}",
            binary.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let artifact_id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let valid = !artifact_id.is_empty()
        && artifact_id.len() <= 128
        && artifact_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !valid {
        return Err(format_error(format!(
            "artifact identity probe returned invalid identity {artifact_id:?}"
        )));
    }
    Ok(artifact_id)
}

fn verify_extracted_artifact_identity(binary: &Path) -> Result<()> {
    let artifact_id = probe_artifact_identity(binary)?;
    println!("verified extracted artifact identity: {artifact_id}");
    Ok(())
}

fn smoke_test_release_archive_in(
    archive: &Path,
    target_kind: TargetKind,
    extraction: &Path,
    tesseract: TesseractPackaging,
    web_renderer: bool,
    expected_version: &str,
) -> Result<()> {
    if target_kind == TargetKind::Linux {
        run_command(
            Command::new("tar")
                .arg("-xzf")
                .arg(archive)
                .arg("-C")
                .arg(extraction),
        )?;
    } else {
        let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
        extract_zip_confined(&mut zip, extraction)?;
    }
    let binary = extraction.join(binary_file_name(target_kind));
    ensure_file(&binary)?;
    let mut version = Command::new(&binary);
    version.arg("--version");
    if target_kind == TargetKind::Windows {
        let smoke_root = extraction.join("windows version smoke 状态");
        fs::create_dir_all(smoke_root.join("temp"))?;
        windows_product_smoke_environment(&mut version, extraction, &smoke_root, None);
        verify_binary_version(&mut version, expected_version)?;
        fs::remove_dir_all(smoke_root)?;
    } else {
        verify_binary_version(&mut version, expected_version)?;
    }
    verify_extracted_artifact_identity(&binary)?;
    if web_renderer {
        verify_embedded_browser_bundle(&binary)?;
        // Exercise explicit-bundle validation without a daemon or provider: invalid
        // assets must fail before startup and must not downgrade to the HTML frontend.
        smoke_test_packaged_browser_rejection(&binary, extraction)?;
    }
    match tesseract {
        TesseractPackaging::None => {}
        TesseractPackaging::Static => {
            smoke_test_packaged_ocr(&binary, extraction, target_kind, None)?;
        }
        TesseractPackaging::Dynamic => smoke_test_extracted_tesseract(extraction, target_kind)?,
    }
    if target_kind == TargetKind::Windows {
        // A build takes an hour, so report everything that is wrong with it.
        let failures = [
            ("shell", smoke_test_windows_shell_tool(&binary, extraction)),
            (
                "paths",
                smoke_test_windows_path_security(&binary, extraction),
            ),
            ("sign-in", smoke_test_windows_dpapi(&binary, extraction)),
            ("server", smoke_test_windows_daemon(&binary, extraction)),
        ]
        .into_iter()
        .filter_map(|(name, result)| result.err().map(|error| format!("{name}: {error}")))
        .collect::<Vec<_>>();
        if !failures.is_empty() {
            return Err(format_error(failures.join("\n")));
        }
        if windows_signing_requested()? {
            verify_windows_signature(&binary)?;
        }
    }
    Ok(())
}

/// Checks that the packaged binary embeds a valid browser TUI distribution.
fn verify_embedded_browser_bundle(binary: &Path) -> Result<()> {
    let digest = command_output(Command::new(binary).args(["web", "--verify-tui-assets"]))?;
    let digest = digest.trim();
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format_error(format!(
            "packaged web release reported no embedded browser TUI digest: {digest:?}"
        )));
    }
    println!("verified embedded browser TUI: {digest}");
    Ok(())
}

/// Writes a complete browser distribution whose manifest digests do not match its files.
fn write_mismatched_browser_bundle(directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    let mut files = serde_json::Map::new();
    for name in BROWSER_BUNDLE_FILES {
        if name == "manifest.json" {
            continue;
        }
        let bytes: &[u8] = if name == "bcode_tui_web_bg.wasm" {
            b"\0asm\x01\0\0\0\0"
        } else {
            b"deliberately mismatched release"
        };
        fs::write(directory.join(name), bytes)?;
        files.insert(
            name.to_owned(),
            serde_json::json!({ "bytes": bytes.len(), "sha256": "0".repeat(64) }),
        );
    }
    let manifest = serde_json::json!({
        "schema_version": 2,
        "artifact_sha256": "0".repeat(64),
        "protocol": { "session_view": 1, "browser_bridge": 1, "canvas": 1 },
        "files": files,
    });
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec(&manifest).map_err(|error| format_error(error.to_string()))?,
    )?;
    Ok(())
}

/// Whether `state` holds nothing beyond a client's pin of its executable image (image, lease, and
/// lock files).
///
/// A client pins its image once it reaches or starts a daemon, so a rejected launch may leave that
/// pin, but no daemon record, log, or session.
fn state_holds_only_client_image_pin(state: &Path) -> Result<bool> {
    let entries = match fs::read_dir(state) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let name = entry?.file_name();
        match name.to_str() {
            Some("daemon-images" | "daemon-image-leases") => {}
            Some("daemons") => {
                for daemon_entry in fs::read_dir(state.join("daemons"))? {
                    if daemon_entry?.file_name() != "daemon-images.lock" {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn smoke_test_packaged_browser_rejection(binary: &Path, extraction: &Path) -> Result<()> {
    let root = extraction.join("browser rejection smoke");
    fs::create_dir_all(root.join("home"))?;
    let bundle = root.join("mismatched tui");
    write_mismatched_browser_bundle(&bundle)?;
    let config = root.join("config.toml");
    fs::write(&config, "[skills]\nenabled = false\n")?;
    let output_file = root.join("output.log");
    let mut command = Command::new(binary);
    command.env_clear();
    for name in [
        "PATH",
        "SYSTEMROOT",
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
    ] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .args(["--state-root"])
        .arg(root.join("state"))
        .arg("web")
        .arg("--tui-assets")
        .arg(&bundle)
        .env("BCODE_CONFIG", &config)
        .env("HOME", root.join("home"))
        .env("USERPROFILE", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home/config"))
        .env("XDG_STATE_HOME", root.join("home/state"))
        .env("APPDATA", root.join("home/config"))
        .env("LOCALAPPDATA", root.join("home/state"))
        .stdin(Stdio::null())
        .stdout(File::create(&output_file)?)
        .stderr(File::create(root.join("error.log"))?);
    let mut child = command.spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait()? {
            let diagnostics = fs::read_to_string(root.join("error.log"))?;
            if status.success() || !diagnostics.contains("TUI asset digest mismatch") {
                return Err(format_error(format!(
                    "packaged web launch did not reject mismatched bundled assets: {status}: {diagnostics}"
                )));
            }
            if !state_holds_only_client_image_pin(&root.join("state"))? {
                return Err(format_error(
                    "invalid packaged browser assets initialized daemon state",
                ));
            }
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format_error(
                "packaged invalid-browser launch did not terminate before daemon startup",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn smoke_test_extracted_tesseract(extraction: &Path, target_kind: TargetKind) -> Result<()> {
    let runtime_root = extraction.join("bcode-runtimes").join("tesseract");
    ensure_dir(&runtime_root)?;
    let binary = extraction.join(binary_file_name(target_kind));
    smoke_test_packaged_ocr(&binary, extraction, target_kind, Some(&runtime_root))?;
    run_dynamic_tesseract_smoke(&runtime_root)
}

/// Runs the library smoke test against a dynamic runtime tree.
fn run_dynamic_tesseract_smoke(runtime_root: &Path) -> Result<()> {
    run_command(
        Command::new("cargo")
            .arg("run")
            .arg("--package")
            .arg("bcode_tesseract_ocr")
            .arg("--bin")
            .arg("tesseract-smoke")
            .arg("--no-default-features")
            .arg("--features")
            .arg("bundled-tesseract-default,bundled-tesseract-dynamic")
            .env("BCODE_TESSERACT_RUNTIME_ROOT", runtime_root),
    )
}

fn write_windows_ocr_fixture(path: &Path) -> Result<()> {
    const SCALE: u32 = 8;
    const GLYPH_WIDTH: u32 = 5;
    const GLYPH_HEIGHT: u32 = 7;
    const GAP: u32 = 2;
    const MARGIN: u32 = 12;
    let glyphs = [
        [
            "11111", "00100", "00100", "00100", "00100", "00100", "00100",
        ],
        [
            "11111", "10000", "10000", "11110", "10000", "10000", "11111",
        ],
        [
            "11111", "10000", "10000", "11111", "00001", "00001", "11111",
        ],
        [
            "11111", "00100", "00100", "00100", "00100", "00100", "00100",
        ],
    ];
    let width = MARGIN * 2
        + u32::try_from(glyphs.len()).expect("fixture glyph count fits u32") * GLYPH_WIDTH * SCALE
        + u32::try_from(glyphs.len().saturating_sub(1)).expect("fixture gap count fits u32")
            * GAP
            * SCALE;
    let height = MARGIN * 2 + GLYPH_HEIGHT * SCALE;
    let mut image = image::GrayImage::from_pixel(width, height, image::Luma([255]));
    let mut x = MARGIN;
    for glyph in glyphs {
        for (row, pattern) in glyph.iter().enumerate() {
            for (column, pixel) in pattern.bytes().enumerate() {
                if pixel != b'1' {
                    continue;
                }
                let row = u32::try_from(row).expect("fixture row fits u32");
                let column = u32::try_from(column).expect("fixture column fits u32");
                for dy in 0..SCALE {
                    for dx in 0..SCALE {
                        image.put_pixel(
                            x + column * SCALE + dx,
                            MARGIN + row * SCALE + dy,
                            image::Luma([0]),
                        );
                    }
                }
            }
        }
        x += (GLYPH_WIDTH + GAP) * SCALE;
    }
    image
        .save_with_format(path, image::ImageFormat::Png)
        .map_err(|error| format_error(format!("failed to write OCR smoke fixture: {error}")))
}

/// The service message that carries a preparation, as the host sends it.
fn tool_preparation_json(
    request: &bcode_tool::ToolPreparationRequest,
) -> serde_json::Result<String> {
    serde_json::to_string(&bcode_tool::contract::client::PrepareToolRequest {
        request: request.clone(),
    })
}

/// The service message that carries an invocation, as the host sends it.
fn tool_invocation_json(request: &bcode_tool::ToolInvocationRequest) -> serde_json::Result<String> {
    serde_json::to_string(&bcode_tool::contract::client::InvokeToolRequest {
        request: request.clone(),
    })
}

fn tool_preparation_payload(
    invocation_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
    working_directory: &Path,
) -> bcode_tool::ToolPreparationRequest {
    bcode_tool::ToolPreparationRequest {
        invocation: bcode_tool::ToolInvocationDescriptor {
            invocation_id: invocation_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments,
        },
        host_context: vec![bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            payload: serde_json::json!({ "working_directory": working_directory }),
        }],
    }
}

/// Recognizes a fixture through the packaged binary's OCR plugin, with an
/// isolated environment so only the packaged Tesseract can satisfy it.
fn smoke_test_packaged_ocr(
    binary: &Path,
    extraction: &Path,
    target_kind: TargetKind,
    runtime_root: Option<&Path>,
) -> Result<()> {
    let smoke_root = extraction.join("OCR smoke 状态");
    fs::create_dir_all(smoke_root.join("temp"))?;
    let fixture = smoke_root.join("fixture test.png");
    write_windows_ocr_fixture(&fixture)?;
    let working_directory = extraction.canonicalize()?;
    let prepare = tool_preparation_payload(
        "packaged-ocr-smoke",
        "ocr.extract",
        serde_json::json!({
            "path": fixture,
            "language": "eng",
            "engine": "tesseract",
            "max_bytes": 1024,
            "timeout_ms": 30_000
        }),
        &working_directory,
    );
    let mut prepare_command = Command::new(binary);
    prepare_command.args([
        "plugin",
        "invoke",
        "bcode.ocr",
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_PREPARE_TOOL.as_str(),
        &tool_preparation_json(&prepare)
            .map_err(|error| format_error(format!("failed to encode OCR preparation: {error}")))?,
    ]);
    packaged_ocr_smoke_environment(
        &mut prepare_command,
        extraction,
        &smoke_root,
        target_kind,
        runtime_root,
    );
    let prepared_output = command_output(&mut prepare_command)?;
    let prepared = decode_tool_preparation_response(&prepared_output)?;
    verify_ocr_preparation(&prepared)?;
    let invocation = bcode_tool::ToolInvocationRequest {
        tool_call_id: "packaged-ocr-smoke".to_owned(),
        name: "ocr.extract".to_owned(),
        arguments: prepare.invocation.arguments,
        preparation_descriptor: prepared.descriptor,
    };
    let mut invoke_command = Command::new(binary);
    invoke_command.args([
        "plugin",
        "invoke",
        "bcode.ocr",
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_INVOKE_TOOL.as_str(),
        &tool_invocation_json(&invocation)
            .map_err(|error| format_error(format!("failed to encode OCR invocation: {error}")))?,
    ]);
    packaged_ocr_smoke_environment(
        &mut invoke_command,
        extraction,
        &smoke_root,
        target_kind,
        runtime_root,
    );
    let invocation_output = command_output(&mut invoke_command)?;
    let response = decode_tool_invocation_response(&invocation_output)?;
    if response.is_error || !response.output.to_ascii_lowercase().contains("test") {
        return Err(format_error(format!(
            "packaged OCR smoke did not recognize expected text: {}",
            response.output
        )));
    }
    fs::remove_dir_all(smoke_root)?;
    Ok(())
}

fn packaged_ocr_smoke_environment(
    command: &mut Command,
    extraction: &Path,
    smoke_root: &Path,
    target_kind: TargetKind,
    runtime_root: Option<&Path>,
) {
    if target_kind == TargetKind::Windows {
        windows_product_smoke_environment(command, extraction, smoke_root, runtime_root);
        return;
    }
    // `PATH` holds only the extraction so an installed `tesseract` CLI cannot
    // stand in for the packaged engine.
    command
        .env_clear()
        .current_dir(extraction)
        .env("PATH", extraction)
        .env("HOME", smoke_root)
        .env("TMPDIR", smoke_root.join("temp"))
        .env("BCODE_CONFIG_TOML", "")
        .env("BCODE_STATE_DIR", smoke_root.join("state"));
    if let Some(runtime_root) = runtime_root {
        command.env("BCODE_TESSERACT_RUNTIME_ROOT", runtime_root);
    }
}

fn response_json(output: &str) -> Result<&str> {
    let trimmed = output.trim();
    if trimmed.starts_with("ERROR\t") {
        return Err(format_error(format!(
            "packaged plugin service returned an error: {trimmed}"
        )));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(format_error(
            "packaged plugin service mixed diagnostics with its JSON payload",
        ));
    }
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err(format_error(
            "packaged plugin service returned no complete JSON payload",
        ));
    }
    Ok(trimmed)
}

fn decode_tool_preparation_response(output: &str) -> Result<bcode_tool::ToolPreparationResponse> {
    serde_json::from_str(response_json(output)?)
        .map_err(|error| format_error(format!("invalid OCR preparation response: {error}")))
}

fn verify_ocr_preparation(prepared: &bcode_tool::ToolPreparationResponse) -> Result<()> {
    let fact = prepared
        .authorization
        .iter()
        .find(|fact| fact.resource.as_deref() == Some("ocr.extract"))
        .ok_or_else(|| {
            format_error("packaged OCR preparation emitted no correlated authorization fact")
        })?;
    if fact.schema_version == 0 || fact.action.is_empty() || fact.namespace.is_empty() {
        return Err(format_error(
            "packaged OCR preparation emitted an incomplete authorization fact",
        ));
    }
    let source_path = prepared
        .descriptor
        .get("source_path")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format_error("packaged OCR preparation omitted its confined source path"))?;
    if !Path::new(source_path).is_absolute() {
        return Err(format_error(
            "packaged OCR preparation source path was not absolute",
        ));
    }
    Ok(())
}

fn decode_tool_invocation_response(output: &str) -> Result<bcode_tool::ToolInvocationResponse> {
    serde_json::from_str(response_json(output)?)
        .map_err(|error| format_error(format!("invalid OCR invocation response: {error}")))
}

fn smoke_test_windows_shell_tool(binary: &Path, extraction: &Path) -> Result<()> {
    let smoke_root = extraction.join("windows shell smoke 状态");
    fs::create_dir_all(smoke_root.join("temp"))?;
    let working_directory = extraction.canonicalize()?;
    let arguments = serde_json::json!({
        "command": "echo packaged-windows-shell-smoke",
        "cwd": "windows shell smoke 状态",
        "timeout_ms": 30_000,
        "columns": 80,
        "rows": 24,
        "format_commands": false
    });
    let preparation = tool_preparation_payload(
        "windows-shell-smoke",
        "shell.run",
        arguments.clone(),
        &working_directory,
    );
    let mut prepare_command = Command::new(binary);
    prepare_command.args([
        "plugin",
        "invoke",
        "bcode.shell",
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_PREPARE_TOOL.as_str(),
        &tool_preparation_json(&preparation).map_err(|error| {
            format_error(format!("failed to encode Shell preparation: {error}"))
        })?,
    ]);
    windows_product_smoke_environment(&mut prepare_command, extraction, &smoke_root, None);
    let prepared = decode_tool_preparation_response(&command_output(&mut prepare_command)?)?;
    verify_shell_preparation(&prepared, &working_directory)?;
    let invocation = bcode_tool::ToolInvocationRequest {
        tool_call_id: "windows-shell-smoke".to_owned(),
        name: "shell.run".to_owned(),
        arguments,
        preparation_descriptor: prepared.descriptor,
    };
    let mut invoke_command = Command::new(binary);
    invoke_command.args([
        "plugin",
        "invoke",
        "bcode.shell",
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_INVOKE_TOOL.as_str(),
        &tool_invocation_json(&invocation)
            .map_err(|error| format_error(format!("failed to encode Shell invocation: {error}")))?,
    ]);
    windows_product_smoke_environment(&mut invoke_command, extraction, &smoke_root, None);
    let response = decode_tool_invocation_response(&command_output(&mut invoke_command)?)?;
    verify_shell_invocation_response(&response)?;
    smoke_test_windows_shell_timeout(binary, extraction, &smoke_root, &working_directory)
}

fn smoke_test_windows_shell_timeout(
    binary: &Path,
    extraction: &Path,
    smoke_root: &Path,
    working_directory: &Path,
) -> Result<()> {
    let timeout_arguments = serde_json::json!({
        "command": "ping -n 30 127.0.0.1 >NUL",
        "cwd": "windows shell smoke 状态",
        "timeout_ms": 250,
        "columns": 80,
        "rows": 24,
        "format_commands": false
    });
    let timeout_preparation = tool_preparation_payload(
        "windows-shell-timeout-smoke",
        "shell.run",
        timeout_arguments,
        working_directory,
    );
    let mut timeout_prepare_command = Command::new(binary);
    timeout_prepare_command.args([
        "plugin",
        "invoke",
        "bcode.shell",
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_PREPARE_TOOL.as_str(),
        &tool_preparation_json(&timeout_preparation).map_err(|error| {
            format_error(format!(
                "failed to encode Shell timeout preparation: {error}"
            ))
        })?,
    ]);
    windows_product_smoke_environment(&mut timeout_prepare_command, extraction, smoke_root, None);
    let timeout_prepared =
        decode_tool_preparation_response(&command_output(&mut timeout_prepare_command)?)?;
    verify_shell_timeout_preparation(&timeout_prepared, working_directory)?;
    let timeout_invocation = bcode_tool::ToolInvocationRequest {
        tool_call_id: "windows-shell-timeout-smoke".to_owned(),
        name: "shell.run".to_owned(),
        arguments: timeout_preparation.invocation.arguments,
        preparation_descriptor: timeout_prepared.descriptor,
    };
    let mut timeout_invoke_command = Command::new(binary);
    timeout_invoke_command.args([
        "plugin",
        "invoke",
        "bcode.shell",
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_INVOKE_TOOL.as_str(),
        &tool_invocation_json(&timeout_invocation).map_err(|error| {
            format_error(format!(
                "failed to encode Shell timeout invocation: {error}"
            ))
        })?,
    ]);
    windows_product_smoke_environment(&mut timeout_invoke_command, extraction, smoke_root, None);
    let timeout_response =
        decode_tool_invocation_response(&command_output(&mut timeout_invoke_command)?)?;
    verify_shell_timeout_response(&timeout_response)
}

fn verify_shell_timeout_preparation(
    prepared: &bcode_tool::ToolPreparationResponse,
    expected_workspace: &Path,
) -> Result<()> {
    let workspace = prepared
        .descriptor
        .get("workspace_root")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format_error("packaged Shell timeout preparation omitted its workspace"))?;
    if Path::new(workspace) != expected_workspace
        || prepared
            .descriptor
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            != Some(250)
    {
        return Err(format_error(
            "packaged Shell timeout preparation did not retain its confined workspace and timeout",
        ));
    }
    Ok(())
}

fn verify_shell_timeout_response(response: &bcode_tool::ToolInvocationResponse) -> Result<()> {
    let Some(bcode_tool::ToolInvocationResult::Artifact { artifact }) = response.result.as_ref()
    else {
        return Err(format_error(
            "packaged Shell timeout smoke returned no semantic artifact",
        ));
    };
    let metadata = &artifact.metadata;
    if artifact.producer_plugin_id != "bcode.shell"
        || artifact.schema != "bcode.shell.run"
        || metadata
            .get("timed_out")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        || metadata
            .get("cancelled")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
    {
        return Err(format_error(format!(
            "packaged Shell timeout smoke returned an unstable terminal result: {metadata}"
        )));
    }
    Ok(())
}

fn verify_shell_preparation(
    prepared: &bcode_tool::ToolPreparationResponse,
    expected_workspace: &Path,
) -> Result<()> {
    let fact = prepared
        .authorization
        .iter()
        .find(|fact| fact.resource.as_deref() == Some("shell.run"))
        .ok_or_else(|| {
            format_error("packaged Shell preparation emitted no correlated authorization fact")
        })?;
    if fact.schema_version == 0 || fact.action.is_empty() || fact.namespace.is_empty() {
        return Err(format_error(
            "packaged Shell preparation emitted an incomplete authorization fact",
        ));
    }
    let workspace = prepared
        .descriptor
        .get("workspace_root")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format_error("packaged Shell preparation omitted its workspace root"))?;
    if Path::new(workspace) != expected_workspace {
        return Err(format_error(format!(
            "packaged Shell preparation workspace {workspace} did not match {}",
            expected_workspace.display()
        )));
    }
    if prepared
        .descriptor
        .get("timeout_ms")
        .and_then(serde_json::Value::as_u64)
        != Some(30_000)
    {
        return Err(format_error(
            "packaged Shell preparation did not retain its bounded timeout",
        ));
    }
    Ok(())
}

fn verify_shell_invocation_response(response: &bcode_tool::ToolInvocationResponse) -> Result<()> {
    if response.is_error {
        return Err(format_error(format!(
            "packaged Shell smoke returned an error: {}",
            response.output
        )));
    }
    let Some(bcode_tool::ToolInvocationResult::Artifact { artifact }) = response.result.as_ref()
    else {
        return Err(format_error(
            "packaged Shell smoke returned no semantic artifact",
        ));
    };
    if artifact.producer_plugin_id != "bcode.shell" || artifact.schema != "bcode.shell.run" {
        return Err(format_error(
            "packaged Shell smoke returned an unexpected artifact contract",
        ));
    }
    let metadata = &artifact.metadata;
    let output = metadata
        .get("output_tail")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if metadata.get("mode").and_then(serde_json::Value::as_str) != Some("terminal")
        || metadata
            .get("exit_code")
            .and_then(serde_json::Value::as_i64)
            != Some(0)
        || metadata
            .get("timed_out")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
        || metadata
            .get("cancelled")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
        || !output.contains("packaged-windows-shell-smoke")
    {
        return Err(format_error(format!(
            "packaged Shell smoke returned an invalid terminal result: {metadata}"
        )));
    }
    Ok(())
}

fn windows_product_smoke_environment(
    command: &mut Command,
    extraction: &Path,
    smoke_root: &Path,
    runtime_root: Option<&Path>,
) {
    command
        .env_clear()
        .current_dir(extraction)
        .env("PATH", extraction)
        .env("SYSTEMROOT", env::var_os("SYSTEMROOT").unwrap_or_default())
        .env(
            "WINDIR",
            env::var_os("WINDIR")
                .or_else(|| env::var_os("SYSTEMROOT"))
                .unwrap_or_default(),
        )
        .env("BCODE_CONFIG_TOML", "")
        .env("BCODE_STATE_DIR", smoke_root.join("state"))
        .env("USERPROFILE", smoke_root)
        .env("APPDATA", smoke_root.join("appdata"))
        .env("LOCALAPPDATA", smoke_root.join("local-appdata"))
        .env("TEMP", smoke_root.join("temp"))
        .env("TMP", smoke_root.join("temp"));
    if let Some(runtime_root) = runtime_root {
        command.env("BCODE_TESSERACT_RUNTIME_ROOT", runtime_root);
    }
}

fn smoke_test_windows_path_security(binary: &Path, extraction: &Path) -> Result<()> {
    let smoke_root = extraction.join("windows path smoke 状态");
    let workspace = smoke_root.join("authorized workspace");
    let outside = smoke_root.join("outside fixtures");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&outside)?;
    write_windows_ocr_fixture(&outside.join("fixture.png"))?;
    let link = workspace.join("escape directory");
    let link_status = Command::new("cmd")
        .args([
            "/D",
            "/C",
            "mklink",
            "/J",
            &link.display().to_string(),
            &outside.display().to_string(),
        ])
        .status()?;
    if !link_status.success() {
        return Err(format_error(
            "Windows path smoke could not create the required directory reparse-point fixture",
        ));
    }
    let canonical_workspace = workspace.canonicalize()?;
    let preparation = tool_preparation_payload(
        "windows-path-smoke",
        "ocr.extract",
        serde_json::json!({
            "path": "escape directory/fixture.png",
            "language": "eng",
            "engine": "tesseract"
        }),
        &canonical_workspace,
    );
    let mut command = Command::new(binary);
    command.args([
        "plugin",
        "invoke",
        "bcode.ocr",
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_PREPARE_TOOL.as_str(),
        &tool_preparation_json(&preparation).map_err(|error| {
            format_error(format!(
                "failed to encode path-security preparation: {error}"
            ))
        })?,
    ]);
    windows_product_smoke_environment(&mut command, extraction, &smoke_root, None);
    let answer = match command_output(&mut command) {
        Ok(output) => output,
        Err(error) => error.to_string(),
    };
    if !answer.contains("plugin service error invalid_preparation:")
        || !answer.contains("escapes workspace")
    {
        return Err(format_error(format!(
            "packaged path-security smoke did not reject reparse-point escape: {answer}"
        )));
    }
    fs::remove_dir_all(smoke_root)?;
    Ok(())
}

fn smoke_test_windows_dpapi(binary: &Path, extraction: &Path) -> Result<()> {
    let smoke_root = extraction.join("windows DPAPI smoke 状态");
    fs::create_dir_all(smoke_root.join("temp"))?;
    let vault = smoke_root.join("auth vault.age");
    let config = smoke_root.join("config.toml");
    fs::write(
        &config,
        format!(
            "[auth.profiles.windows-smoke]\nprovider_id = \"xai\"\nowner_plugin_id = \"bcode.openai-compatible\"\nbackend = \"sshenv\"\nscheme = \"api_key\"\n\n[auth.profiles.windows-smoke.settings]\nprofile = \"windows-smoke\"\nvault = {:?}\ndevice_seal = \"required\"\ndevice_seal_backend = \"windows-dpapi-current-user\"\ndevice_seal_strict = \"true\"\n",
            vault.display().to_string()
        ),
    )?;
    let key = WindowsDeviceKey::in_home(
        &env::home_dir().ok_or_else(|| format_error("the user's profile folder is unknown"))?,
    );
    let mut login = Command::new(binary);
    login.args([
        "login",
        "xai",
        "--api-key",
        "bcode-windows-dpapi-smoke-secret",
        "--profile",
        "windows-smoke",
        "--vault",
        &vault.display().to_string(),
    ]);
    windows_auth_smoke_environment(&mut login, extraction, &smoke_root, &config);
    let login_output = command_output(&mut login)?;
    if !login_output.to_lowercase().contains("authentication saved") {
        return Err(format_error(
            "packaged DPAPI login did not report successful enrollment",
        ));
    }
    let mut inspect = Command::new(binary);
    inspect.args([
        "auth",
        "security",
        "--provider",
        "xai",
        "--profile",
        "windows-smoke",
        "--vault",
        &vault.display().to_string(),
        "--require-backend",
        "windows-dpapi-current-user",
    ]);
    windows_auth_smoke_environment(&mut inspect, extraction, &smoke_root, &config);
    let inspect_output = command_output(&mut inspect)?;
    let status: bcode_provider_auth::security::AuthSecurityStatus =
        serde_json::from_str(response_json(&inspect_output)?).map_err(|error| {
            format_error(format!("invalid packaged DPAPI security status: {error}"))
        })?;
    if !status.vault_exists
        || !status.profile_exists
        || !status.profile_device_sealed
        || !status.policy_satisfied
        || status.device_seal_backend.as_deref() != Some("windows-dpapi")
    {
        return Err(format_error(format!(
            "packaged DPAPI security status was incomplete: {status:?}"
        )));
    }
    if inspect_output.contains("bcode-windows-dpapi-smoke-secret") {
        return Err(format_error(
            "packaged DPAPI security output leaked the smoke credential",
        ));
    }

    if key.existed {
        println!(
            "kept the device key that was already at {}; not testing an unusable one",
            key.path.display()
        );
    } else {
        ensure_file(&key.path)?;
        fs::write(&key.path, "not-valid-dpapi-ciphertext\n")?;
        let mut inspect = Command::new(binary);
        inspect.args([
            "auth",
            "security",
            "--provider",
            "xai",
            "--profile",
            "windows-smoke",
            "--vault",
            &vault.display().to_string(),
        ]);
        windows_auth_smoke_environment(&mut inspect, extraction, &smoke_root, &config);
        verify_unusable_device_key_status(&command_output(&mut inspect)?)?;
    }

    fs::remove_dir_all(&smoke_root)?;
    Ok(())
}

/// The device key that Windows sign-ins are sealed with.
///
/// Windows gives the user's own profile folder whatever the environment says, so this file cannot
/// be moved into the smoke directory. One that a check made is removed when this is dropped.
struct WindowsDeviceKey {
    path: PathBuf,
    existed: bool,
}

impl WindowsDeviceKey {
    fn in_home(home: &Path) -> Self {
        let path = home.join(".sshenv").join("device-seal-dpapi");
        let existed = path.exists();
        Self { path, existed }
    }
}

impl Drop for WindowsDeviceKey {
    fn drop(&mut self) {
        if !self.existed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Check the security status of a sign-in whose device key cannot be used.
fn verify_unusable_device_key_status(output: &str) -> Result<()> {
    for secret in [
        "bcode-windows-dpapi-smoke-secret",
        "not-valid-dpapi-ciphertext",
    ] {
        if output.contains(secret) {
            return Err(format_error(
                "packaged DPAPI security status exposed secret data",
            ));
        }
    }
    let status: bcode_provider_auth::security::AuthSecurityStatus =
        serde_json::from_str(response_json(output)?).map_err(|error| {
            format_error(format!("invalid packaged DPAPI security status: {error}"))
        })?;
    if status.policy_satisfied
        || !status
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "auth_vault_profile_unlock_failed")
    {
        return Err(format_error(format!(
            "packaged DPAPI security status accepted an unusable device key: {status:?}"
        )));
    }
    Ok(())
}

fn windows_auth_smoke_environment(
    command: &mut Command,
    extraction: &Path,
    smoke_root: &Path,
    config: &Path,
) {
    windows_product_smoke_environment(command, extraction, smoke_root, None);
    command.env("BCODE_CONFIG", config);
}

fn smoke_test_windows_shell_contract() -> Result<()> {
    let output = Command::new("cmd")
        .args(["/C", "echo bcode-windows-shell-smoke"])
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || !stdout.contains("bcode-windows-shell-smoke") {
        return Err(format_error(format!(
            "Windows shell smoke test failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    smoke_test_windows_child_termination()
}

fn smoke_test_windows_child_termination() -> Result<()> {
    let mut child = Command::new("cmd")
        .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
        .spawn()?;
    std::thread::sleep(Duration::from_millis(100));
    child.kill()?;
    let status = child.wait()?;
    if status.success() {
        Err(format_error(
            "Windows shell cancellation smoke process unexpectedly succeeded",
        ))
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct WindowsSmokeState {
    registry_path: String,
    instance_id: String,
    executable_path: String,
    executable_digest: String,
}

fn read_windows_smoke_records(
    state_dir: &Path,
) -> Result<Vec<bcode_daemon_lifecycle::DaemonRecord>> {
    let registry = bcode_daemon_lifecycle::registry_dir(state_dir);
    let mut records = Vec::new();
    for entry in fs::read_dir(&registry)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        {
            records.push(
                serde_json::from_slice(&fs::read(entry.path())?).map_err(|error| {
                    format_error(format!("invalid daemon smoke record: {error}"))
                })?,
            );
        }
    }
    Ok(records)
}

fn windows_smoke_state(
    binary: &Path,
    smoke_root: &Path,
    records: Vec<bcode_daemon_lifecycle::DaemonRecord>,
) -> Result<WindowsSmokeState> {
    let state_dir = smoke_root.join("state");
    // The directory is the smoke daemon's own. Its namespace is that of the packaged program,
    // not of this one.
    let [record] = <[_; 1]>::try_from(records).map_err(|records| {
        format_error(format!(
            "Windows smoke daemon should have one registry record, not {}",
            records.len()
        ))
    })?;
    let executable_path = record.executable_path.as_deref().ok_or_else(|| {
        format_error("Windows smoke daemon registry record has no executable path")
    })?;
    let canonical_executable = executable_path.canonicalize()?;
    let expected_executable = binary.canonicalize()?;
    let image_root = state_dir.join("daemon-images").canonicalize()?;
    if !canonical_executable.starts_with(&image_root) {
        return Err(format_error(format!(
            "Windows smoke daemon executable {} escaped isolated image root {}",
            canonical_executable.display(),
            image_root.display()
        )));
    }
    let executable_digest = record.executable_digest.clone().ok_or_else(|| {
        format_error("Windows smoke daemon registry record has no executable digest")
    })?;
    if executable_digest != archive_sha256(binary)?
        || executable_digest != archive_sha256(&expected_executable)?
        || executable_digest != archive_sha256(&canonical_executable)?
    {
        return Err(format_error(
            "Windows smoke daemon executable digest does not match extracted binary",
        ));
    }
    let registry_path = bcode_daemon_lifecycle::scoped_record_path(&state_dir, &record);
    ensure_file(&registry_path)?;
    Ok(WindowsSmokeState {
        registry_path: registry_path.display().to_string(),
        instance_id: record.instance_id,
        executable_path: canonical_executable.display().to_string(),
        executable_digest,
    })
}

fn windows_smoke_environment(
    command: &mut Command,
    extraction: &Path,
    smoke_root: &Path,
    config: &Path,
) {
    windows_product_smoke_environment(command, extraction, smoke_root, None);
    command
        .env("BCODE_CONFIG", config)
        .env(
            "BCODE_TESSERACT_RUNTIME_ROOT",
            extraction.join("bcode-runtimes").join("tesseract"),
        )
        .env("APPDATA", smoke_root.join("appdata"))
        .env("LOCALAPPDATA", smoke_root.join("local-appdata"))
        .env("TEMP", smoke_root.join("temp"))
        .env("TMP", smoke_root.join("temp"))
        .env("BCODE_DAEMON_LOG", smoke_root.join("daemon.log"));
}

fn windows_long_smoke_root(extraction: &Path, label: &str) -> PathBuf {
    let mut root = extraction.join(format!("{label} 状态 with spaces"));
    let mut index = 0_u8;
    while root.as_os_str().to_string_lossy().encode_utf16().count() < 280 {
        root.push(format!("long path segment {index:02} 数据"));
        index = index.wrapping_add(1);
    }
    root
}

fn smoke_test_windows_daemon(binary: &Path, extraction: &Path) -> Result<()> {
    let smoke_root = windows_long_smoke_root(extraction, "windows daemon smoke");
    fs::create_dir_all(smoke_root.join("temp"))?;
    let config = smoke_root.join("config.toml");
    fs::write(&config, "")?;
    smoke_test_windows_shell_contract()?;
    let isolated_environment = |command: &mut Command| {
        windows_smoke_environment(command, extraction, &smoke_root, &config);
    };
    let mut start = Command::new(binary);
    start.args(["server", "start"]);
    isolated_environment(&mut start);
    if let Err(error) = run_command(&mut start) {
        let mut force_stop = Command::new(binary);
        force_stop.args(["server", "stop", "--force", "--yes"]);
        isolated_environment(&mut force_stop);
        let _ = force_stop.status();
        return Err(error);
    }

    let result = smoke_test_running_windows_daemon(binary, &smoke_root, &isolated_environment)
        .and_then(|first_state| {
            let mut second_start = Command::new(binary);
            second_start.args(["server", "start"]);
            isolated_environment(&mut second_start);
            run_command(&mut second_start)?;
            let second_state = windows_smoke_state(
                binary,
                &smoke_root,
                read_windows_smoke_records(&smoke_root.join("state"))?,
            )?;
            if first_state.instance_id != second_state.instance_id
                || first_state.registry_path != second_state.registry_path
                || first_state.executable_path != second_state.executable_path
                || first_state.executable_digest != second_state.executable_digest
            {
                return Err(format_error(
                    "second Windows daemon start did not reuse the registered extracted daemon",
                ));
            }
            Ok(first_state)
        });
    let mut stop = Command::new(binary);
    stop.args(["server", "stop"]);
    isolated_environment(&mut stop);
    let stop_result = run_command(&mut stop);
    match (result, stop_result) {
        (Err(error), _) => {
            let mut force_stop = Command::new(binary);
            force_stop.args(["server", "stop", "--force", "--yes"]);
            isolated_environment(&mut force_stop);
            let _ = force_stop.status();
            Err(error)
        }
        (Ok(_), Err(error)) => Err(error),
        (Ok(state), Ok(())) => {
            // Stopping answers while the daemon is still shutting down.
            let deadline = Instant::now() + Duration::from_secs(30);
            while Path::new(&state.registry_path).exists() {
                if Instant::now() >= deadline {
                    return Err(format_error(
                        "Windows daemon registry record remained after graceful shutdown",
                    ));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let mut cleanup = Command::new(binary);
            cleanup.args(["server", "cleanup"]);
            isolated_environment(&mut cleanup);
            run_command(&mut cleanup)?;
            // Cleaning up keeps the images that were used last.
            ensure_file(Path::new(&state.executable_path))
        }
    }
}

fn smoke_test_running_windows_daemon(
    binary: &Path,
    smoke_root: &Path,
    isolated_environment: &impl Fn(&mut Command),
) -> Result<WindowsSmokeState> {
    let mut status = Command::new(binary);
    status.args(["server", "status", "--verbose"]);
    isolated_environment(&mut status);
    let output_text = command_output(&mut status)?;
    let records = read_windows_smoke_records(&smoke_root.join("state"))?;
    let state = windows_smoke_state(binary, smoke_root, records)?;
    if !output_text.contains(&state.instance_id)
        || !output_text.contains(&state.executable_digest)
        || !output_text.contains(&state.executable_path)
        || !output_text.contains("registry identity: consistent")
    {
        return Err(format_error(
            "Windows daemon verbose status did not report the persisted isolated identity",
        ));
    }
    Ok(state)
}

fn extract_zip_confined<R: io::Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    destination: &Path,
) -> Result<()> {
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| format_error(format!("unsafe ZIP entry path `{}`", entry.name())))?;
        let output = destination.join(enclosed);
        if entry.is_dir() {
            fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = File::create(&output)?;
        io::copy(&mut entry, &mut file)?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&output, fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    Ok(())
}

fn verify_required_archive_entries(
    entries: &BTreeSet<String>,
    archive: &Path,
    target_kind: TargetKind,
    tesseract: TesseractPackaging,
) -> Result<()> {
    let mut required = vec![binary_file_name(target_kind)];
    if tesseract.ships_runtime_tree() {
        required.push("bcode-runtimes/tesseract/manifest.json");
    }
    for name in required {
        if !entries.contains(name) {
            return Err(format_error(format!(
                "release archive {} is missing required entry `{name}`",
                archive.display()
            )));
        }
    }
    if !tesseract.ships_runtime_tree() {
        return Ok(());
    }
    let runtime_prefix = "bcode-runtimes/tesseract/";
    if !entries.iter().any(|name| {
        name.starts_with(runtime_prefix)
            && (name.ends_with("/lib/tesseract.dll")
                || name.ends_with("/lib/libtesseract.dylib")
                || name.ends_with("/lib/libtesseract.so"))
    }) {
        return Err(format_error(format!(
            "release archive {} contains no canonical bundled Tesseract runtime library",
            archive.display()
        )));
    }
    if target_kind == TargetKind::Windows
        && !entries
            .iter()
            .any(|name| name.starts_with(runtime_prefix) && name.ends_with("/lib/leptonica.dll"))
    {
        return Err(format_error(format!(
            "release archive {} contains no canonical bundled Leptonica runtime library",
            archive.display()
        )));
    }
    if !entries
        .iter()
        .any(|name| name.starts_with(runtime_prefix) && name.ends_with("/tessdata/eng.traineddata"))
    {
        return Err(format_error(format!(
            "release archive {} contains no bundled English Tesseract language data",
            archive.display()
        )));
    }
    Ok(())
}

fn built_binary(target: &str, target_kind: TargetKind) -> PathBuf {
    built_release_binary(target, binary_file_name(target_kind))
}

fn built_release_binary(target: &str, file_name: &str) -> PathBuf {
    PathBuf::from("target")
        .join(target)
        .join("release")
        .join(file_name)
}

fn copy_release_binary(source: &Path, destination: &Path) -> Result<()> {
    fs::copy(source, destination).map_err(|error| {
        format_error(format!(
            "failed to copy {} to {}: {error}",
            source.display(),
            destination.display()
        ))
    })?;
    fs::set_permissions(destination, source.metadata()?.permissions())?;
    Ok(())
}

fn staging_dir(options: &Options) -> PathBuf {
    options.out_dir.join("staging").join(artifact_stem(options))
}

fn archive_path(options: &Options, target_kind: TargetKind) -> PathBuf {
    options.out_dir.join(format!(
        "{}.{}",
        artifact_stem(options),
        archive_extension(target_kind)
    ))
}

const fn archive_extension(target_kind: TargetKind) -> &'static str {
    match target_kind {
        TargetKind::Macos | TargetKind::Windows => "zip",
        TargetKind::Linux => "tar.gz",
    }
}

fn artifact_stem(options: &Options) -> String {
    format!("{BINARY_NAME}-{}-{}", options.version, options.target)
}

fn checksum_path(archive: &Path) -> PathBuf {
    PathBuf::from(format!("{}.sha256", archive.display()))
}

const fn binary_file_name(target_kind: TargetKind) -> &'static str {
    match target_kind {
        TargetKind::Macos | TargetKind::Linux => BINARY_NAME,
        TargetKind::Windows => "bcode.exe",
    }
}

fn recreate_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format_error(format!(
                    "refusing to replace release directory link {}",
                    path.display()
                )));
            }
            if !metadata.is_dir() {
                return Err(format_error(format!(
                    "refusing to replace non-directory release path {}",
                    path.display()
                )));
            }
            fs::remove_dir_all(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format_error(format!(
                "failed to inspect release directory {}: {error}",
                path.display()
            )));
        }
    }
    fs::create_dir_all(path)?;
    Ok(())
}

fn ensure_file(path: &Path) -> Result<()> {
    if path.is_file() {
        Ok(())
    } else {
        Err(format_error(format!("expected file {}", path.display())))
    }
}

fn ensure_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        Ok(())
    } else {
        Err(format_error(format!(
            "expected directory {}",
            path.display()
        )))
    }
}

fn run_command(command: &mut Command) -> Result<()> {
    println!("running: {}", display_command(command));
    let status = command.status().map_err(|error| {
        format_error(format!(
            "failed to run {}: {error}",
            display_command(command)
        ))
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(format_error(format!(
            "command failed with {status}: {}",
            display_command(command)
        )))
    }
}

fn run_sensitive_command(command: &mut Command, display: &str) -> Result<()> {
    println!("running: {display}");
    let status = command
        .status()
        .map_err(|error| format_error(format!("failed to run {display}: {error}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(format_error(format!(
            "command failed with {status}: {display}"
        )))
    }
}

fn command_output(command: &mut Command) -> Result<String> {
    println!("running: {}", display_command(command));
    let output = command
        .stdout(Stdio::piped())
        .output()
        .map_err(|error| format_error(format!("failed to run command: {error}")))?;
    if output.status.success() {
        String::from_utf8(output.stdout)
            .map_err(|error| format_error(format!("command output was not UTF-8: {error}")))
    } else {
        Err(format_error(format!(
            "command failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

fn display_command(command: &Command) -> String {
    let mut parts = Vec::new();
    parts.push(command.get_program().to_string_lossy().into_owned());
    parts.extend(command.get_args().map(shell_quote));
    parts.join(" ")
}

fn shell_quote(value: &OsStr) -> String {
    let text = value.to_string_lossy();
    if text.contains(' ') {
        format!("'{text}'")
    } else {
        text.into_owned()
    }
}

fn require_value(args: &mut impl Iterator<Item = String>, name: &str) -> Result<String> {
    args.next()
        .ok_or_else(|| format_error(format!("{name} requires a value")))
}

fn env_flag(name: &str) -> bool {
    env::var(name).is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
}

fn host_target() -> String {
    host_target_for(env::consts::ARCH, env::consts::OS)
}

fn host_target_for(arch: &str, os: &str) -> String {
    match (arch, os) {
        ("aarch64", "macos") => "aarch64-apple-darwin".to_owned(),
        ("x86_64", "macos") => "x86_64-apple-darwin".to_owned(),
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu".to_owned(),
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu".to_owned(),
        ("x86_64", "windows") => "x86_64-pc-windows-msvc".to_owned(),
        _ => format!("{arch}-{os}"),
    }
}

fn workspace_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

fn format_error(message: impl Into<String>) -> XtaskError {
    XtaskError(message.into())
}

fn print_help() {
    let commands = COMMANDS
        .iter()
        .map(|(_, usage)| *usage)
        .chain([
            "xray-dev [--demo] [--no-open] [--require-pairing] [--lifetime-seconds <1..86400>]",
        ])
        .fold(String::new(), |commands, usage| {
            commands + "  cargo xtask " + usage + "\n"
        });
    println!(
        "Bcode release tasks\n\n\
         Usage:\n\
         {commands}\n\
         Supported release targets:\n\
           * aarch64-apple-darwin\n\
           * x86_64-apple-darwin\n\
           * aarch64-unknown-linux-gnu\n\
           * x86_64-unknown-linux-gnu\n\
           * x86_64-pc-windows-msvc\n\n\
         macOS release env:\n\
           * APPLE_CODESIGN_IDENTITY, or the program is signed ad hoc\n\
           * APPLE_ID, APPLE_APP_SPECIFIC_PASSWORD, APPLE_TEAM_ID for notarization\n\n\
         macOS dev signing:\n\
           * defaults to `Bcode Dev`\n\
           * override with --identity or BCODE_DEV_CODESIGN_IDENTITY"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const TESSERACT_FEATURE_MANIFESTS: [&str; 5] = [
        "packages/tesseract-sys/Cargo.toml",
        "packages/tesseract-ocr/Cargo.toml",
        "plugins/ocr-plugin/Cargo.toml",
        "packages/bundled-plugins/Cargo.toml",
        "packages/bcode/Cargo.toml",
    ];

    fn manifest_features(path: &Path) -> BTreeMap<String, Vec<String>> {
        let mut manifest = load_cargo_toml(path).expect("manifest");
        features_table(&mut manifest)
            .expect("features table")
            .iter()
            .map(|(name, value)| {
                let dependencies = value
                    .as_array()
                    .expect("feature array")
                    .iter()
                    .map(|dependency| dependency.as_str().expect("feature string").to_owned())
                    .collect();
                (name.to_owned(), dependencies)
            })
            .collect()
    }

    #[test]
    fn tesseract_feature_sync_reproduces_checked_in_feature_blocks() {
        let root = workspace_root();
        let temp = tempfile::tempdir().expect("temp dir");
        for manifest in TESSERACT_FEATURE_MANIFESTS {
            let destination = temp.path().join(manifest);
            fs::create_dir_all(destination.parent().expect("manifest parent"))
                .expect("manifest directory");
            fs::copy(root.join(manifest), destination).expect("copy manifest");
        }
        let policy = read_tesseract_sync_policy(
            &root.join("packages/tesseract-sys/bundled/sync-policy.toml"),
        )
        .expect("sync policy");
        sync_tesseract_feature_blocks(temp.path(), &policy, &Options::help())
            .expect("sync feature blocks");
        for manifest in TESSERACT_FEATURE_MANIFESTS {
            assert_eq!(
                manifest_features(&temp.path().join(manifest)),
                manifest_features(&root.join(manifest)),
                "{manifest} feature block drifted from the Tesseract feature generator"
            );
        }
    }

    #[test]
    fn a_dry_run_shows_the_catalog_of_the_proposed_policy_and_writes_nothing() {
        const GENERATED: [&str; 2] = [
            "packages/tesseract-sys/bundled/sync-policy.toml",
            "packages/tesseract-sys/bundled/catalog.generated.toml",
        ];
        let root = workspace_root();
        let temp = tempfile::tempdir().expect("temp dir");
        let files = GENERATED.into_iter().chain(TESSERACT_FEATURE_MANIFESTS);
        for file in files.clone() {
            let destination = temp.path().join(file);
            fs::create_dir_all(destination.parent().expect("parent")).expect("directory");
            fs::copy(root.join(file), destination).expect("copy");
        }
        let contents = || {
            files
                .clone()
                .map(|file| fs::read_to_string(temp.path().join(file)).expect("file"))
                .collect::<Vec<_>>()
        };
        let before = contents();
        let mut proposed =
            read_tesseract_sync_policy(&temp.path().join(GENERATED[0])).expect("policy");
        proposed.versions.push("5.999.0".to_owned());
        proposed.latest = "5.999.0".to_owned();
        let apply = |mode| {
            let options = Options {
                generated_write_mode: mode,
                ..Options::help()
            };
            apply_tesseract_policy(temp.path(), &proposed, &options, |_| Ok("0".repeat(64)))
        };

        let report = apply(GeneratedWriteMode::DryRun).expect("dry run");
        assert_eq!(contents(), before);
        let catalog = format!(
            "dry run, nothing written: bundled Tesseract catalog: {} version(s)",
            proposed.versions.len()
        );
        assert!(report.contains(&catalog), "{report}");
        assert!(report.contains("latest=5.999.0"), "{report}");
        assert!(apply(GeneratedWriteMode::Check).is_err());
        assert_eq!(contents(), before);

        // The same policy does change every file when it is written.
        apply(GeneratedWriteMode::Write).expect("write");
        let written = contents();
        assert!(written.iter().zip(&before).all(|(new, old)| new != old));
        assert!(written[1].contains("5.999.0"));
        apply(GeneratedWriteMode::Check).expect("up to date");
    }

    #[test]
    fn rejected_web_launch_may_leave_only_the_client_image_pin() {
        let state = tempfile::tempdir().expect("state");
        assert!(state_holds_only_client_image_pin(&state.path().join("missing")).expect("missing"));
        fs::create_dir_all(state.path().join("daemon-images/artifact")).expect("images");
        fs::create_dir_all(state.path().join("daemon-image-leases")).expect("leases");
        fs::create_dir_all(state.path().join("daemons")).expect("daemons");
        fs::write(state.path().join("daemons/daemon-images.lock"), b"").expect("lock");
        assert!(state_holds_only_client_image_pin(state.path()).expect("pin only"));
        fs::write(state.path().join("daemons/daemon.json"), b"{}").expect("record");
        assert!(!state_holds_only_client_image_pin(state.path()).expect("record"));
        fs::remove_file(state.path().join("daemons/daemon.json")).expect("remove record");
        fs::create_dir(state.path().join("sessions")).expect("sessions");
        assert!(!state_holds_only_client_image_pin(state.path()).expect("sessions"));
    }

    #[test]
    fn tesseract_packaging_ships_runtime_trees_only_for_dynamic_bundles() {
        let packaging = |features: &[&str]| {
            TesseractPackaging::from_features(
                &features
                    .iter()
                    .map(|feature| (*feature).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(packaging(&["app"]), TesseractPackaging::None);
        assert_eq!(packaging(&["distribution"]), TesseractPackaging::Static);
        assert_eq!(
            packaging(&["app", "bundled-ocr-tesseract"]),
            TesseractPackaging::Static
        );
        assert_eq!(
            packaging(&["distribution", "bundled-ocr-tesseract-dynamic"]),
            TesseractPackaging::Dynamic
        );
        assert_eq!(
            packaging(&["app", "bundled-ocr-tesseract-all"]),
            TesseractPackaging::Dynamic
        );
        let entries = std::collections::BTreeSet::from(["bcode".to_owned()]);
        assert!(
            verify_required_archive_entries(
                &entries,
                Path::new("release.tar.gz"),
                TargetKind::Linux,
                TesseractPackaging::Static,
            )
            .is_ok()
        );
        assert!(
            verify_required_archive_entries(
                &entries,
                Path::new("release.tar.gz"),
                TargetKind::Linux,
                TesseractPackaging::Dynamic,
            )
            .is_err()
        );
    }

    #[test]
    fn explicit_release_features_replace_distribution_and_imply_app() {
        let mut options = Options::help();
        options.features = Some(vec![
            "web-renderer".to_owned(),
            "static-bundled-shell-plugin".to_owned(),
        ]);
        assert_eq!(
            selected_features(&options, true),
            vec![
                "app".to_owned(),
                "static-bundled-shell-plugin".to_owned(),
                "web-renderer".to_owned(),
            ]
        );
    }

    #[test]
    fn release_and_build_feature_defaults_are_distinct() {
        let options = Options::help();
        assert_eq!(selected_features(&options, false), vec!["app".to_owned()]);
        assert_eq!(
            selected_features(&options, true),
            vec!["app".to_owned(), "distribution".to_owned()]
        );
    }

    #[test]
    fn optional_release_assets_follow_selected_features() {
        assert_eq!(
            TesseractPackaging::from_features(&["static-bundled-plugins".to_owned()]),
            TesseractPackaging::None
        );
        assert_eq!(
            TesseractPackaging::from_features(&["bundled-ocr-tesseract-v5-5-2".to_owned()]),
            TesseractPackaging::Static
        );
    }

    #[test]
    fn release_targets_are_exact_and_canonical() {
        assert_eq!(
            TargetKind::parse("x86_64-pc-windows-msvc").expect("Windows target"),
            TargetKind::Windows
        );
        assert_eq!(
            TargetKind::parse("aarch64-apple-darwin").expect("macOS target"),
            TargetKind::Macos
        );
        assert_eq!(
            TargetKind::parse("x86_64-unknown-linux-gnu").expect("Linux target"),
            TargetKind::Linux
        );
        assert!(TargetKind::parse("aarch64-pc-windows-msvc").is_err());
        assert!(TargetKind::parse("custom-linux-target").is_err());
    }

    #[test]
    fn windows_host_uses_the_canonical_msvc_target() {
        assert_eq!(
            host_target_for("x86_64", "windows"),
            "x86_64-pc-windows-msvc"
        );
    }

    #[test]
    fn windows_shorthand_suggests_the_canonical_target() {
        let error = TargetKind::parse("x86_64-windows").expect_err("shorthand must fail");
        assert!(error.0.contains("x86_64-pc-windows-msvc"));
    }

    #[test]
    #[ignore = "requires BCODE_E2E_BUNDLE pointing to an actual built browser distribution"]
    fn browser_distribution_rejects_tamper_and_accepts_exact_rollback() {
        let source =
            PathBuf::from(std::env::var_os("BCODE_E2E_BUNDLE").expect("real bundle required"));
        let assets = verified_browser_bundle(&source).expect("actual built distribution");
        let directory = tempfile::tempdir().expect("bundle directory");
        for (name, bytes) in &assets {
            fs::write(directory.path().join(name), bytes).expect("copy real asset");
        }
        let manifest_path = directory.path().join("manifest.json");
        let unexpected = directory.path().join("unexpected.js");
        fs::write(&unexpected, b"unmanifested asset").expect("unexpected asset");
        assert!(verified_browser_bundle(directory.path()).is_err());
        fs::remove_file(unexpected).expect("restore exact inventory");
        let unexpected_directory = directory.path().join("unexpected");
        fs::create_dir(&unexpected_directory).expect("unexpected directory");
        assert!(verified_browser_bundle(directory.path()).is_err());
        fs::remove_dir(unexpected_directory).expect("restore directory inventory");
        #[cfg(unix)]
        {
            let link_root = tempfile::tempdir().expect("link directory");
            let link = link_root.path().join("bundle");
            std::os::unix::fs::symlink(directory.path(), &link).expect("root link");
            assert!(verified_browser_bundle(&link).is_err());
            let bootstrap = directory.path().join("bootstrap.js");
            fs::remove_file(&bootstrap).expect("remove copied bootstrap");
            std::os::unix::fs::symlink(source.join("bootstrap.js"), &bootstrap)
                .expect("asset link");
            assert!(verified_browser_bundle(directory.path()).is_err());
            fs::remove_file(&bootstrap).expect("remove asset link");
            fs::write(&bootstrap, &assets["bootstrap.js"]).expect("restore real bootstrap");
        }
        assert!(verified_browser_bundle(directory.path()).is_ok());
        let manifest: serde_json::Value =
            serde_json::from_slice(assets.get("manifest.json").expect("real manifest"))
                .expect("manifest JSON");
        assert!(verified_browser_bundle(directory.path()).is_ok());
        fs::write(directory.path().join("bootstrap.js"), b"tampered").expect("tamper");
        assert!(verified_browser_bundle(directory.path()).is_err());
        fs::write(
            directory.path().join("bootstrap.js"),
            assets.get("bootstrap.js").expect("real bootstrap"),
        )
        .expect("rollback");
        assert!(verified_browser_bundle(directory.path()).is_ok());
        for field in ["session_view", "browser_bridge", "canvas"] {
            let mut mixed = manifest.clone();
            mixed["protocol"][field] = 2.into();
            fs::write(&manifest_path, serde_json::to_vec(&mixed).expect("mixed")).expect("publish");
            assert!(verified_browser_bundle(directory.path()).is_err());
        }
    }

    #[test]
    #[cfg(unix)]
    fn archive_creation_rejects_link_destination() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).expect("staging");
        fs::write(staging.join("bcode"), b"binary").expect("binary");
        let outside = temp.path().join("outside.zip");
        fs::write(&outside, b"preserve").expect("outside");
        let archive = temp.path().join("release.zip");
        symlink(&outside, &archive).expect("archive link");

        assert!(create_zip_archive(&archive, &staging).is_err());
        assert_eq!(fs::read(&outside).expect("preserved"), b"preserve");
    }

    #[test]
    fn archive_creation_rejects_destination_inside_staging() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).expect("staging");
        fs::write(staging.join("bcode"), b"binary").expect("binary");

        assert!(create_zip_archive(&staging.join("release.zip"), &staging).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn recreate_dir_rejects_link_destinations() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("temp dir");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).expect("outside");
        let linked = temp.path().join("linked");
        symlink(&outside, &linked).expect("directory link");

        assert!(recreate_dir(&linked).is_err());
        assert!(outside.is_dir());
    }

    #[test]
    #[cfg(unix)]
    fn packaged_version_probe_requires_exact_distribution_output() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().expect("temp dir");
        let binary = temp.path().join("bcode-version-fixture");
        fs::write(&binary, "#!/bin/sh\nprintf 'bcode v0.0.1-alpha.0\\n'\n")
            .expect("fixture binary");
        let mut permissions = fs::metadata(&binary).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&binary, permissions).expect("executable fixture");

        let mut exact = Command::new(&binary);
        assert!(verify_binary_version(&mut exact, "0.0.1-alpha.0").is_ok());
        let mut mismatch = Command::new(&binary);
        assert!(verify_binary_version(&mut mismatch, "9.9.9").is_err());
    }

    #[test]
    fn build_purpose_selects_explicit_distribution_metadata() {
        assert_eq!(BcodeBuildPurpose::Developer.distribution_env(), "0");
        assert_eq!(BcodeBuildPurpose::Distribution.distribution_env(), "1");
        assert_eq!(expected_binary_version("1.2.3"), "bcode v1.2.3");
    }

    #[test]
    fn release_version_normalization_and_agreement_are_strict() {
        assert_eq!(
            normalize_release_version("v1.2.3").expect("version"),
            "1.2.3"
        );
        assert_eq!(
            normalize_release_version("1.2.3").expect("version"),
            "1.2.3"
        );
        assert!(normalize_release_version("v").is_err());

        let mut options = Options::help();
        options.command = CommandName::Release;
        options.version = "v999.0.0".to_owned();
        assert!(validate_artifact_inputs(&options).is_err());
    }

    #[test]
    fn release_artifact_inputs_reject_unsafe_versions_and_output_roots() {
        let mut options = Options::help();
        options.command = CommandName::Release;
        options.version = "../escape".to_owned();
        assert!(validate_artifact_inputs(&options).is_err());
        for version in [".hidden", "-option", "_private"] {
            options.version = version.to_owned();
            assert!(validate_artifact_inputs(&options).is_err(), "{version}");
        }

        options.version = format!("v{}", workspace_version());
        assert!(validate_artifact_inputs(&options).is_ok());

        let outside = tempfile::tempdir().expect("outside output");
        options.out_dir = outside.path().join("dist");
        assert!(validate_artifact_inputs(&options).is_err());
    }

    #[test]
    fn non_host_runtime_search_never_falls_back_to_host_build_outputs() {
        let root = Path::new("/workspace");
        let non_host = if host_target() == "x86_64-pc-windows-msvc" {
            "x86_64-unknown-linux-gnu"
        } else {
            "x86_64-pc-windows-msvc"
        };
        let dirs = runtime_build_search_dirs(non_host, root);
        assert_eq!(dirs.len(), 2);
        assert!(
            dirs.iter()
                .all(|path| path.starts_with(root.join("target").join(non_host)))
        );
        assert!(!dirs.contains(&root.join("target").join("debug").join("build")));
    }

    #[test]
    fn recreate_dir_rejects_non_directory_paths() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("release");
        std::fs::write(&file, b"do not replace").expect("file");

        assert!(recreate_dir(&file).is_err());
        assert_eq!(
            std::fs::read(&file).expect("preserved file"),
            b"do not replace"
        );
    }

    #[test]
    fn windows_release_requires_native_windows_execution() {
        let host = host_target();
        assert!(ensure_windows_release_runs_natively(&host, "release").is_ok());
        if host != "x86_64-pc-windows-msvc" {
            let error = ensure_windows_release_runs_natively("x86_64-pc-windows-msvc", "release")
                .expect_err("cross-host Windows release must fail");
            assert!(error.0.contains("requires a native Windows host"));
            assert!(error.0.contains(&host));
            for operation in ["package-tesseract-runtimes", "smoke-test-tesseract"] {
                let error =
                    ensure_windows_release_runs_natively("x86_64-pc-windows-msvc", operation)
                        .expect_err("cross-host Windows runtime operation must fail");
                assert!(error.0.contains(operation));
            }
        }
    }

    #[test]
    fn windows_long_smoke_roots_cover_spaces_unicode_and_legacy_max_path() {
        let root = windows_long_smoke_root(Path::new(r"C:\\release"), "daemon smoke");
        let text = root.as_os_str().to_string_lossy();
        assert!(text.contains(' '));
        assert!(text.contains("数据"));
        assert!(text.encode_utf16().count() >= 280);
    }

    #[test]
    fn an_unusable_device_key_must_be_reported_without_secrets() {
        let status = |satisfied: bool, code: &str, message: &str| {
            serde_json::json!({
                "vault_path": "vault", "profile": "windows-smoke", "policy": "Required",
                "vault_exists": true, "vault_version": 2, "profile_keys_enabled": true,
                "profile_exists": true, "profile_device_sealed": true,
                "device_seal_backend": "windows-dpapi", "device_seal_mode": null,
                "device_seal_strict": true, "device_seal_keychain_service": null,
                "policy_satisfied": satisfied,
                "diagnostics": [{
                    "severity": "warning", "code": code, "message": message, "remediation": null
                }],
            })
            .to_string()
        };
        let code = "auth_vault_profile_unlock_failed";
        verify_unusable_device_key_status(&status(false, code, "not valid hex")).unwrap();
        for refused in [
            status(true, code, "not valid hex"),
            status(false, "auth_vault_missing", "missing"),
            status(false, code, "bcode-windows-dpapi-smoke-secret"),
            status(false, code, "not-valid-dpapi-ciphertext"),
        ] {
            assert!(verify_unusable_device_key_status(&refused).is_err());
        }
    }

    #[test]
    fn only_a_device_key_the_check_made_is_removed() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".sshenv").join("device-seal-dpapi");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let made = WindowsDeviceKey::in_home(home.path());
        fs::write(&path, "made").unwrap();
        drop(made);
        assert!(!path.exists());
        fs::write(&path, "kept").unwrap();
        drop(WindowsDeviceKey::in_home(home.path()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "kept");
    }

    #[test]
    fn platform_release_file_names_and_extensions_are_explicit() {
        assert_eq!(binary_file_name(TargetKind::Windows), "bcode.exe");
        assert_eq!(archive_extension(TargetKind::Windows), "zip");
        assert_eq!(archive_extension(TargetKind::Macos), "zip");
        assert_eq!(archive_extension(TargetKind::Linux), "tar.gz");
    }

    /// The Apple account goes to `xcrun` and into nothing that the release command prints.
    #[cfg(unix)]
    #[test]
    fn notarizing_prints_no_secret() {
        use std::os::unix::fs::PermissionsExt as _;
        const NAME: &str = "tests::notarizing_prints_no_secret";
        const ARCHIVE: &str = "BCODE_TEST_NOTARIZE_ARCHIVE";
        // The variables are read from the environment, so the command runs in another process.
        if let Some(archive) = env::var_os(ARCHIVE) {
            match notarize_macos_archive(Path::new(&archive)) {
                Ok(()) => println!("notarized"),
                Err(error) => println!("error: {error} {error:?}"),
            }
            return;
        }
        let directory = tempfile::tempdir().expect("directory");
        let tool = directory.path().join("xcrun");
        fs::write(
            &tool,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >\"$0.args\"\nexit \"$XCRUN_STATUS\"\n",
        )
        .expect("tool");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("mode");
        let present = directory.path().display().to_string();
        let absent = directory.path().join("absent").display().to_string();
        for (path, status, outcome) in [
            (&present, "0", "notarized"),
            (&present, "1", "error: command failed"),
            (&absent, "0", "error: failed to run"),
        ] {
            let output = Command::new(env::current_exe().expect("test program"))
                .args([NAME, "--exact", "--nocapture"])
                .env(ARCHIVE, "bcode.zip")
                // Alone, since macOS has the real tool in /usr/bin.
                .env("PATH", path)
                .env("XCRUN_STATUS", status)
                .env("APPLE_CODESIGN_IDENTITY", "identity")
                .env("APPLE_ID", "marker-account")
                .env("APPLE_APP_SPECIFIC_PASSWORD", "marker-password")
                .env("APPLE_TEAM_ID", "marker-team")
                .output()
                .expect("run");
            let printed = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(printed.contains(outcome), "{printed}");
            assert!(printed.contains("notarytool submit bcode.zip"), "{printed}");
            assert!(!printed.contains("marker-"), "{printed}");
        }
        let passed = fs::read_to_string(tool.with_extension("args")).expect("arguments");
        assert!(passed.contains("--password\nmarker-password\n"), "{passed}");
    }

    #[test]
    fn windows_signing_configuration_requires_a_complete_secret_pair() {
        assert!(
            windows_signing_configuration_from(None, None)
                .expect("unsigned configuration")
                .is_none()
        );
        assert!(
            windows_signing_configuration_from(
                Some(std::ffi::OsString::from("certificate.pfx")),
                Some("password".to_owned())
            )
            .expect("complete signing configuration")
            .is_some()
        );
        let missing_password = windows_signing_configuration_from(
            Some(std::ffi::OsString::from("certificate.pfx")),
            None,
        )
        .expect_err("certificate without password must fail");
        assert!(
            missing_password
                .0
                .contains("WINDOWS_CODESIGN_CERTIFICATE_PASSWORD")
        );
        let missing_certificate =
            windows_signing_configuration_from(None, Some("password".to_owned()))
                .expect_err("password without certificate must fail");
        assert!(
            missing_certificate
                .0
                .contains("WINDOWS_CODESIGN_CERTIFICATE_PFX_PATH")
        );
    }

    #[test]
    fn zip_entry_names_are_safe_and_portable() {
        assert_eq!(
            zip_entry_name(Path::new("bcode-runtimes/tesseract/manifest.json")).expect("safe path"),
            "bcode-runtimes/tesseract/manifest.json"
        );
        assert!(zip_entry_name(Path::new("../bcode.exe")).is_err());
        assert!(zip_entry_name(Path::new("/bcode.exe")).is_err());
    }

    #[test]
    fn zip_archive_contains_staged_files_and_rejects_missing_required_entries() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("staging");
        let runtime = staging.join("bcode-runtimes/tesseract/5.5.2");
        fs::create_dir_all(runtime.join("lib")).expect("runtime lib dir");
        fs::create_dir_all(runtime.join("tessdata")).expect("tessdata dir");
        fs::write(staging.join("bcode.exe"), b"bcode").expect("bcode");
        fs::write(
            staging.join("bcode-runtimes/tesseract/manifest.json"),
            b"{}",
        )
        .expect("manifest");
        fs::write(runtime.join("lib/tesseract.dll"), b"runtime").expect("runtime DLL");
        fs::write(runtime.join("lib/leptonica.dll"), b"runtime").expect("Leptonica DLL");
        fs::write(runtime.join("tessdata/eng.traineddata"), b"language").expect("language data");
        let archive = temp.path().join("release.zip");
        create_zip_archive(&archive, &staging).expect("create archive");
        verify_archive_contents(&archive, TargetKind::Windows, TesseractPackaging::Dynamic)
            .expect("complete archive");

        fs::remove_file(staging.join("bcode.exe")).expect("remove product binary");
        let incomplete = temp.path().join("incomplete.zip");
        create_zip_archive(&incomplete, &staging).expect("create incomplete archive");
        assert!(
            verify_archive_contents(
                &incomplete,
                TargetKind::Windows,
                TesseractPackaging::Dynamic
            )
            .is_err()
        );
    }

    #[test]
    #[cfg(unix)]
    fn archive_creation_rejects_staging_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).expect("staging");
        let outside = temp.path().join("outside.exe");
        fs::write(&outside, b"outside").expect("outside file");
        symlink(&outside, staging.join("bcode.exe")).expect("symlink");
        let archive = temp.path().join("release.zip");
        assert!(create_zip_archive(&archive, &staging).is_err());
    }

    #[test]
    fn windows_archive_requires_canonical_leptonica_dll() {
        let entries = std::collections::BTreeSet::from([
            "bcode.exe".to_owned(),
            "bcode-runtimes/tesseract/manifest.json".to_owned(),
            "bcode-runtimes/tesseract/5.5.2/lib/tesseract.dll".to_owned(),
            "bcode-runtimes/tesseract/5.5.2/tessdata/eng.traineddata".to_owned(),
        ]);
        assert!(
            verify_required_archive_entries(
                &entries,
                Path::new("release.zip"),
                TargetKind::Windows,
                TesseractPackaging::Dynamic,
            )
            .is_err()
        );
    }

    #[test]
    fn zip_extraction_rejects_parent_traversal() {
        let temp = tempfile::tempdir().expect("temp dir");
        let archive_path = temp.path().join("unsafe.zip");
        let mut writer = zip::ZipWriter::new(File::create(&archive_path).expect("archive"));
        writer
            .start_file("../escape.exe", zip::write::SimpleFileOptions::default())
            .expect("unsafe entry");
        writer.write_all(b"escape").expect("entry bytes");
        writer.finish().expect("finish archive");
        let mut archive = zip::ZipArchive::new(File::open(&archive_path).expect("open archive"))
            .expect("ZIP archive");
        let destination = temp.path().join("extract");
        fs::create_dir_all(&destination).expect("destination");
        assert!(extract_zip_confined(&mut archive, &destination).is_err());
        assert!(!temp.path().join("escape.exe").exists());
    }

    #[test]
    fn failed_release_smoke_removes_extraction_directory() {
        let temp = tempfile::tempdir().expect("temp dir");
        let archive = temp.path().join("invalid.zip");
        let staging = temp.path().join("staging");
        fs::create_dir_all(&staging).expect("staging");
        fs::write(staging.join("not-bcode"), b"invalid").expect("invalid artifact");
        create_zip_archive(&archive, &staging).expect("archive");
        let first_extraction = verification_extraction_path(&archive);
        let second_extraction = verification_extraction_path(&archive);
        assert_ne!(first_extraction, second_extraction);
        assert!(
            smoke_test_release_archive(
                &archive,
                TargetKind::Windows,
                TesseractPackaging::Dynamic,
                false,
                "0.0.1-alpha.0",
            )
            .is_err()
        );
        let leaked = fs::read_dir(temp.path())
            .expect("temp entries")
            .filter_map(std::result::Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".verify"));
        assert!(!leaked);
    }

    #[test]
    fn every_listed_command_is_parsed_as_itself() {
        for (command, usage) in COMMANDS {
            let name = usage.split(' ').next().expect("name");
            assert_eq!(CommandName::parse(name), Some(command), "{usage}");
        }
        assert_eq!(CommandName::parse("unknown"), None);
    }

    #[test]
    fn only_a_written_update_is_reported_as_one() {
        for (mode, reported) in [
            (GeneratedWriteMode::Write, true),
            (GeneratedWriteMode::Check, false),
            (GeneratedWriteMode::DryRun, false),
        ] {
            assert_eq!(mode.outcome("updated") == "updated", reported);
        }
    }

    #[test]
    fn built_runtimes_are_found_in_both_layouts_of_cargo() {
        let temp = tempfile::tempdir().expect("temp dir");
        for unit in ["sys-0123", "sys/4567"] {
            let runtimes = temp.path().join(unit).join("out/bundled-runtimes");
            fs::create_dir_all(runtimes).expect("runtimes");
        }
        fs::create_dir_all(temp.path().join("other/89ab/out")).expect("other package");
        fs::write(temp.path().join("file"), "").expect("file");
        let mut roots = bundled_runtime_roots(temp.path()).expect("roots");
        roots.sort();
        assert_eq!(
            roots,
            ["sys/4567", "sys-0123"]
                .map(|unit| temp.path().join(unit).join("out/bundled-runtimes"))
        );
    }

    #[test]
    fn packaged_runtime_must_match_the_built_one_and_its_manifest() {
        type Change<'a> = &'a dyn Fn(&Path);

        let temp = tempfile::tempdir().expect("temp dir");
        let built = temp.path().join("built");
        let packaged = temp.path().join("packaged");
        fs::create_dir_all(built.join("5.5.2/lib")).expect("built lib");
        fs::create_dir_all(built.join("5.5.2/tessdata")).expect("built tessdata");
        fs::write(built.join("5.5.2/lib/tesseract.dll"), b"dll").expect("built DLL");
        fs::write(built.join("5.5.2/tessdata/eng.traineddata"), b"eng").expect("built language");

        let after = |change: Change<'_>| {
            recreate_dir(&packaged).expect("destination");
            copy_dir_recursive(&built, &packaged).expect("copy runtime");
            write_runtime_manifest(&packaged).expect("manifest");
            change(&packaged);
            verify_packaged_runtime(&packaged, &built).map_err(|error| error.to_string())
        };
        after(&|_| ()).expect("freshly packaged runtime");

        let library = "5.5.2/lib/tesseract.dll";
        let remove = |path: &'static str| {
            move |root: &Path| fs::remove_file(root.join(path)).expect("remove file")
        };
        let write = |path: &'static str, content: &'static str| {
            move |root: &Path| fs::write(root.join(path), content).expect("write file")
        };
        let cases: [(Change<'_>, &str); 7] = [
            (&remove(library), "missing 5.5.2/lib/tesseract.dll"),
            (&write(library, "DLL"), "changed 5.5.2/lib/tesseract.dll"),
            (&write("5.5.2/extra", ""), "additional 5.5.2/extra"),
            (
                &write("5.5.2/manifest.json", "{}"),
                "additional 5.5.2/manifest.json",
            ),
            (&remove(RUNTIME_MANIFEST), "missing manifest.json"),
            (&write(RUNTIME_MANIFEST, "{}"), "changed manifest.json"),
            (
                &|root| {
                    let path = root.join(RUNTIME_MANIFEST);
                    let manifest = fs::read_to_string(&path).expect("read manifest");
                    fs::write(&path, manifest.replace("5.5.2\"]", "5.5.3\"]")).expect("manifest");
                },
                "changed manifest.json",
            ),
        ];
        for (change, expected) in cases {
            let error = after(change).expect_err(expected);
            assert!(error.ends_with(&format!(": {expected}")), "{error}");
        }
    }

    #[test]
    fn checksum_round_trip_detects_archive_changes() {
        let temp = tempfile::tempdir().expect("temp dir");
        let archive = temp.path().join("release.zip");
        fs::write(&archive, b"original").expect("archive");
        write_checksum(&archive).expect("write checksum");
        verify_checksum(&archive).expect("valid checksum");
        let checksum = checksum_path(&archive);
        let digest = archive_sha256(&archive).expect("digest");
        fs::write(&checksum, format!("{digest}  other.zip\n")).expect("mismatched name");
        assert!(verify_checksum(&archive).is_err());
        fs::write(&checksum, format!("{digest}  release.zip extra\n")).expect("extra field");
        assert!(verify_checksum(&archive).is_err());
        write_checksum(&archive).expect("restore checksum");
        fs::write(&archive, b"changed").expect("change archive");
        assert!(verify_checksum(&archive).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn archives_are_made_from_relative_paths() {
        // As in a release, where everything is below `target/dist`.
        let directory = tempfile::tempdir_in(".").expect("directory");
        let directory = Path::new(directory.path().file_name().expect("name"));
        let staging = directory.join("staging");
        fs::create_dir(&staging).expect("staging");
        fs::write(staging.join("bcode"), "program").expect("program");
        let archive = directory.join("bcode.tar.gz");
        create_archive(&archive, &staging).expect("archive");
        let listed = Command::new("tar").arg("-tzf").arg(&archive).output();
        let listed = String::from_utf8(listed.expect("tar").stdout).expect("names");
        assert!(listed.lines().any(|name| name == "./bcode"), "{listed}");
    }
}
