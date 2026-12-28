//! What the user configured, and whom the `oci` command signs in.
use crate::oci::Failure;
use bcode_machine_models::Refused;
use serde::Deserialize;
use std::path::{Path, PathBuf};

const PLUGIN_ID: &str = "bcode.oracle";
/// The code of a failure that a sign-in solves.
pub const NOT_SIGNED_IN: &str = "oracle_signed_out";
/// GB of a disk, unless configured. It is the least that Oracle documents for every image.
const USUAL_DISK: u32 = 50;
/// So many fit into a tag, by which the rules for them are found again.
const MOST_NETWORKS: usize = 12;

/// `[plugins.config."bcode.oracle"]`. All of it is optional.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Whether the user wrote any of this, which allows to use the account of `oci`.
    #[serde(skip)]
    pub is_written: bool,
    /// Whether machines may cost money.
    pub paid: bool,
    /// The profile of the `oci` command to use. Its usual one otherwise.
    pub profile: Option<String>,
    /// The compartment to make machines in, by its OCID. The whole account's root otherwise.
    pub compartment: Option<String>,
    /// GB of a new machine's disk.
    pub disk_gb: u32,
    /// The networks from which machines can be reached over SSH.
    pub ssh_from: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            is_written: false,
            paid: false,
            profile: None,
            compartment: None,
            disk_gb: USUAL_DISK,
            ssh_from: vec!["0.0.0.0/0".to_owned()],
        }
    }
}

impl Settings {
    /// Read the user's settings. They decide about money, so nothing in a repository can set them.
    pub fn load() -> Result<Self, Failure> {
        let mut overrides = bcode_config::ConfigLoadOverrides::from_environment();
        overrides.exclusive_config_path = bcode_config::process_exclusive_config_path();
        let files = bcode_config::user_config_paths();
        let config = bcode_config::load_config_from_paths_with_overrides(&files, &overrides)
            .map_err(|error| wrong(&error.to_string()))?;
        let own = config.plugins.config.get(PLUGIN_ID).cloned();
        own.map_or_else(|| Ok(Self::default()), Self::read)
    }

    fn read(settings: toml::Value) -> Result<Self, Failure> {
        let settings: Self = settings
            .try_into()
            .map_err(|error: toml::de::Error| wrong(error.message()))?;
        settings.check()?;
        Ok(Self {
            is_written: true,
            ..settings
        })
    }

    fn check(&self) -> Result<(), Failure> {
        if !(USUAL_DISK..=32_768).contains(&self.disk_gb) {
            return Err(wrong("disk_gb is at least 50 and at most 32768"));
        }
        if !(1..=MOST_NETWORKS).contains(&self.ssh_from.len())
            || !self.ssh_from.iter().all(|network| is_network(network))
        {
            return Err(wrong(
                "ssh_from needs 1 to 12 IPv4 networks such as \"203.0.113.7/32\" or \
                 \"203.0.113.0/24\"",
            ));
        }
        let compartment = self.compartment.as_deref();
        if compartment.is_some_and(|id| !is_ocid(id, "compartment") && !is_ocid(id, "tenancy")) {
            return Err(wrong("compartment is an OCID, ocid1.compartment.…"));
        }
        Ok(())
    }
}

fn wrong(error: &str) -> Failure {
    let message = format!("invalid [plugins.config.\"{PLUGIN_ID}\"]: {error}");
    Failure::new("oracle_settings", message).because(Refused::Impossible)
}

fn is_network(text: &str) -> bool {
    let Some((address, bits)) = text.split_once('/') else {
        return false;
    };
    let (Ok(address), Ok(bits)) = (address.parse::<std::net::Ipv4Addr>(), bits.parse::<u32>())
    else {
        return false;
    };
    // Oracle takes no address in place of its network.
    let behind = u32::MAX.checked_shr(bits).unwrap_or_default();
    bits <= 32 && address.to_bits() & behind == 0
}

/// Whether this is an identifier of Oracle's for such a thing, which is safe in an address.
pub fn is_ocid(text: &str, what: &str) -> bool {
    let rest = text
        .strip_prefix("ocid1.")
        .and_then(|rest| rest.strip_prefix(what));
    rest.is_some_and(|rest| {
        rest.starts_with('.')
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    })
}

/// Whom the `oci` command signs in, as its configuration file says. No key is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    pub tenancy: String,
    /// The region that is configured, in which the account can be asked.
    pub region: String,
    /// It has a token that ends, and not a key.
    pub is_session: bool,
}

/// The configuration file of the `oci` command.
pub fn config_file() -> PathBuf {
    let named = std::env::var_os("OCI_CLI_CONFIG_FILE").filter(|path| !path.is_empty());
    named.map_or_else(
        || std::env::home_dir().unwrap_or_default().join(".oci/config"),
        PathBuf::from,
    )
}

/// The profile that `oci` uses: the configured one, or its usual one.
pub fn profile_name(configured: Option<&str>) -> String {
    let from_environment = std::env::var("OCI_CLI_PROFILE").ok();
    let name = configured.or(from_environment.as_deref());
    let name = name.filter(|name| !name.is_empty());
    name.unwrap_or("DEFAULT").to_owned()
}

/// Whether the file has a profile of this name, whatever is in it.
pub fn has_profile(file: &Path, profile: &str) -> bool {
    let header = format!("[{profile}]");
    std::fs::read_to_string(file).is_ok_and(|text| text.lines().any(|line| line.trim() == header))
}

impl Login {
    /// The login of a profile.
    pub fn read(file: &Path, profile: Option<&str>) -> Result<Self, Failure> {
        let missing = |what: &str| {
            let message = format!("{what}; sign in with `bcode machine login oracle`");
            Failure::new(NOT_SIGNED_IN, message).because(Refused::Impossible)
        };
        let profile = &*profile_name(profile);
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(missing("nobody is signed in to Oracle Cloud here"));
            }
            Err(error) => {
                let message = format!("could not read {}: {error}", file.display());
                return Err(Failure::new("oracle_failed", message).because(Refused::Impossible));
            }
        };
        let value = |name: &str| value(&text, profile, name);
        let (Some(tenancy), Some(region)) = (value("tenancy"), value("region")) else {
            return Err(missing(&format!(
                "the `oci` profile {profile} has no sign-in"
            )));
        };
        let odd = |what: &str| {
            let message = format!("the `oci` profile {profile} {what}");
            Err(Failure::new("oracle_failed", message).because(Refused::Impossible))
        };
        // Other realms are of governments and have no Always Free, nor the same addresses.
        if !is_ocid(&tenancy, "tenancy") || !tenancy.starts_with("ocid1.tenancy.oc1.") {
            return odd("is not for Oracle's public cloud");
        }
        if !is_region(&region) {
            return odd("needs its region in full, such as eu-frankfurt-1");
        }
        let is_session = value("security_token_file").is_some();
        Ok(Self {
            tenancy,
            region,
            is_session,
        })
    }
}

pub fn is_region(text: &str) -> bool {
    text.contains('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// A value of the file, which is one of its profile or else of `DEFAULT`, as for the `oci` command.
fn value(text: &str, profile: &str, name: &str) -> Option<String> {
    let of = |wanted: &str| {
        let mut section = "";
        let mut is_there = false;
        let mut found = None;
        for line in text.lines().map(str::trim) {
            if let Some(name) = line.strip_prefix('[').and_then(|it| it.strip_suffix(']')) {
                section = name;
                is_there |= section == wanted;
            } else if section == wanted
                && !line.starts_with(['#', ';'])
                && let Some((key, value)) = line.split_once('=')
                && key.trim() == name
            {
                found = Some(value.trim().to_owned()).filter(|value| !value.is_empty());
            }
        }
        (is_there, found)
    };
    let (is_there, found) = of(profile);
    // A profile that is not there gets nothing from the usual one.
    found.or_else(|| of("DEFAULT").1.filter(|_| is_there))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Settings, Failure> {
        Settings::read(toml::Value::Table(toml::from_str(text).expect("toml")))
    }

    #[test]
    fn nothing_costs_money_unless_it_is_configured() {
        let usual = read("").expect("settings");
        // That it is written at all allows to use the account.
        assert!(usual.is_written && !Settings::default().is_written);
        let written = Settings {
            is_written: true,
            ..Settings::default()
        };
        assert_eq!(usual, written);
        let many = vec!["\"10.0.0.0/8\""; 13].join(",");
        read(&format!("ssh_from = [{many}]")).expect_err("too many");
        assert!(!usual.paid);
        assert!(read("paid = true").expect("settings").paid);
        for odd in [
            "payed = true",
            "disk_gb = 20",
            "ssh_from = []",
            "ssh_from = [\"home\"]",
            "ssh_from = [\"10.0.0.0/33\"]",
            "ssh_from = [\"10.0.0.1/24\"]",
            "ssh_from = [\"10.0.0.1/0\"]",
            "is_written = true",
            "compartment = \"mine\"",
            "compartment = \"ocid1.compartment.oc1..a&b\"",
        ] {
            let failure = read(odd).expect_err(odd);
            assert_eq!(failure.refused, Some(Refused::Impossible));
        }
    }

    #[test]
    fn a_login_is_that_of_its_profile() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("config");
        let missing = Login::read(&file, None).expect_err("no file");
        assert_eq!(missing.code, NOT_SIGNED_IN);
        std::fs::write(
            &file,
            "[DEFAULT]\ntenancy=ocid1.tenancy.oc1..one\nregion = eu-frankfurt-1\nkey_file=~/x\n\
             # region=us-ashburn-1\n[work]\nregion=uk-london-1\nsecurity_token_file=/t\n\
             [gov]\ntenancy=ocid1.tenancy.oc2..one\n[short]\nregion=FRA\n",
        )
        .expect("written");
        let usual = Login::read(&file, Some("DEFAULT")).expect("login");
        assert_eq!(usual.region, "eu-frankfurt-1");
        assert!(!usual.is_session);
        let work = Login::read(&file, Some("work")).expect("login");
        assert_eq!(work.tenancy, usual.tenancy);
        assert_eq!(work.region, "uk-london-1");
        assert!(work.is_session);
        let none = Login::read(&file, Some("none")).expect_err("no profile");
        assert_eq!(none.code, NOT_SIGNED_IN);
        for odd in ["gov", "short"] {
            let failure = Login::read(&file, Some(odd)).expect_err(odd);
            assert_ne!(failure.code, NOT_SIGNED_IN);
        }
    }
}
