//! How commands get to a sprite: with `ssh`, a key of this plugin's own, and a certificate that
//! carries a token bound to that key. The service also has `fly sprites exec`. Whatever is used, the
//! rest of the plugin only knows [`Ssh::command`], [`Ssh::missing`] and [`Ssh::forget`].
use crate::{
    service::{Failure, Service},
    sprites::PREFIX,
    token,
};
use bcode_machine_models::MachineCommand;
use serde::Deserialize;
use ssh_key::{
    Algorithm, Certificate, LineEnding, PrivateKey, certificate::Builder, rand_core::OsRng,
};
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Where a command is to run.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub sprite: &'a str,
    pub organization: &'a str,
    /// Whether the command gets a terminal.
    pub terminal: bool,
}

const DAY: Duration = Duration::from_hours(24);
/// How long a certificate and its token are good for.
const LASTS: Duration = DAY.saturating_mul(30);
/// How long a command may take at least before its certificate ends.
const LEFT: Duration = DAY.saturating_mul(7);
/// In a certificate, the service looks for the token here.
const EXTENSION: &str = "token@sprites.dev";

const KEY: &str = "key";
/// The name that `ssh` expects beside [`KEY`].
const CERTIFICATE: &str = "key-cert.pub";

/// Runs as `sh -c LOCAL SSH DIRECTORY ADDRESS -t|-T BEGIN [COMMAND]`, where the relative names below
/// need no quoting. The command arrives as Base64 text, which every shell reads alike.
///
/// The user's settings are left out. They could offer other keys, which the service answers with a
/// question in the browser, or share a connection that stays open and keeps the sprite awake.
const LOCAL: &str = r#"cd "$1" 2>/dev/null || {
    echo 'not signed in; use `bcode machine login sprites`' >&2
    exit 1
}
address=$2 terminal=$3 begin=$4 command=
shift 4
if [ $# -gt 0 ]; then
    command=$(printf %s "$1" | base64) && command=$(printf %s "$command" | tr -d '\n') || exit
fi
exec "$0" "$terminal" -F /dev/null -i key -o CertificateFile=key-cert.pub \
    -o IdentitiesOnly=yes -o IdentityAgent=none -o PreferredAuthentications=publickey \
    -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=known_hosts \
    -o GlobalKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=30 \
    -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -- "$address" "$begin $command""#;

/// Runs there as `sh -c REMOTE sh AWAKE [COMMAND]`.
const REMOTE: &str = r#"setsid sh -lc "$1" bcode-awake </dev/null >/dev/null 2>&1 &
[ $# -gt 1 ] || exec "${SHELL:-/bin/sh}" -l
command=$(echo "$2" | base64 -d) || exit
exec sh -c "$command""#;

const AWAKE: &str = include_str!("awake.sh");

/// Reaches sprites with the `ssh` of this computer.
pub struct Ssh {
    /// Its name or path.
    pub program: PathBuf,
    /// Has the keys, certificates and host keys, apart for each sign-in.
    pub directory: PathBuf,
    /// Held while a certificate is made, so that many commands at once share one.
    making: tokio::sync::Mutex<()>,
}

impl Ssh {
    pub fn new(program: PathBuf, directory: PathBuf) -> Self {
        Self {
            program,
            directory,
            making: tokio::sync::Mutex::default(),
        }
    }

    /// The local program, as `machine-provider` wants it. Nothing in it is secret: arguments are
    /// shown to every user of this computer.
    pub async fn command(
        &self,
        service: &Service,
        target: Target<'_>,
    ) -> Result<MachineCommand, Failure> {
        let directory = self.directory.join(service.sign_in());
        {
            let _making = self.making.lock().await;
            prepare(&directory, service, target.organization).await?;
        }
        let Target {
            sprite,
            organization,
            terminal,
        } = target;
        let words = [
            "-c",
            LOCAL,
            &self.program.to_string_lossy(),
            &directory.to_string_lossy(),
            &format!("{sprite}--default--{organization}@sprites.dev"),
            if terminal { "-t" } else { "-T" },
            &format!("exec sh -c {} sh {}", quote(REMOTE), quote(AWAKE)),
        ];
        Ok(MachineCommand {
            program: "sh".to_owned(),
            args: words.map(str::to_owned).into(),
        })
    }

    /// What is missing on this computer.
    pub fn missing(&self) -> Option<String> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        // One with a directory is found from any.
        let found = std::env::split_paths(&path).any(|at| at.join(&self.program).is_file());
        (!found).then(|| "install OpenSSH: there is no `ssh` on the PATH".to_owned())
    }

    /// Remove all keys and certificates.
    pub fn forget(&self) -> Result<(), Failure> {
        match std::fs::remove_dir_all(&self.directory) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(failed(&self.directory, error))
            }
            _ => Ok(()),
        }
    }
}

impl Default for Ssh {
    fn default() -> Self {
        let directory = token::file().with_file_name("sprites-ssh");
        Self::new("ssh".into(), directory)
    }
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn failed(path: &Path, error: impl std::fmt::Display) -> Failure {
    Failure::failed(format!("could not use {}: {error}", path.display()))
}

/// Have a key and a certificate in this directory that are good for a while.
async fn prepare(directory: &Path, service: &Service, organization: &str) -> Result<(), Failure> {
    let path = directory.join(KEY);
    let key = match PrivateKey::read_openssh_file(&path) {
        Ok(key) if lasts(&directory.join(CERTIFICATE), &key) => return Ok(()),
        Ok(key) => key,
        // There is none, or it is damaged. Nothing else depends on it.
        Err(_) => {
            let key = PrivateKey::random(&mut OsRng, Algorithm::Ed25519);
            let key = key.map_err(|error| failed(&path, error))?;
            let text = key.to_openssh(LineEnding::LF);
            let text = text.map_err(|error| failed(&path, error))?;
            token::save(&path, &text).map_err(|error| failed(&path, error))?;
            key
        }
    };
    let ends = SystemTime::now() + LASTS;
    let token = bound_token(service, &key).await?;
    let path = directory.join(CERTIFICATE);
    let certificate = certify(&key, organization, &token, ends)
        .and_then(|certificate| certificate.to_openssh())
        .map_err(|error| failed(&path, error))?;
    token::save(&path, &certificate).map_err(|error| failed(&path, error))
}

/// Whether this certificate is one of the key and does not end soon.
fn lasts(certificate: &Path, key: &PrivateKey) -> bool {
    let needed = (SystemTime::now() + LEFT).duration_since(UNIX_EPOCH);
    Certificate::read_file(certificate).is_ok_and(|certificate| {
        certificate.public_key() == key.public_key().key_data()
            && needed.is_ok_and(|needed| certificate.valid_before() > needed.as_secs())
    })
}

/// A token that only works over SSH, with this key, to run commands on Bcode's sprites.
async fn bound_token(service: &Service, key: &PrivateKey) -> Result<String, Failure> {
    #[derive(Deserialize)]
    struct Made {
        token: String,
    }
    let wanted = serde_json::json!({
        "description": "Bcode machines over SSH",
        "ttl": LASTS.as_secs(),
        "name_prefix": PREFIX,
        "sprites": { "*": ["read", "exec", "fs", "console"] },
        "ssh_key": key.public_key().to_openssh().map_err(|_| Failure::unexpected())?,
    });
    let made = service.make::<Made>("/tokens", &wanted).await;
    made.map(|made| made.token).map_err(|failure| Failure {
        message: format!(
            "it could not make a token for SSH, which needs the rights read, exec, fs and console: {}",
            failure.message
        ),
        ..failure
    })
}

/// The key vouches for itself: the service trusts the token, and that only with this key.
fn certify(
    key: &PrivateKey,
    organization: &str,
    token: &str,
    ends: SystemTime,
) -> ssh_key::Result<Certificate> {
    let ends = ends.duration_since(UNIX_EPOCH)?.as_secs();
    let mut builder = Builder::new_with_random_nonce(&mut OsRng, key.public_key(), 0, ends)?;
    builder.key_id("bcode")?;
    builder.valid_principal(organization)?;
    builder.extension("permit-pty", "")?;
    builder.extension(EXTENSION, token)?;
    builder.sign(key)
}

#[cfg(all(test, unix))]
pub mod tests {
    use super::*;

    /// Put a certificate there that ends at this time.
    pub fn replace(directory: &Path, ends: SystemTime) {
        let key = PrivateKey::read_openssh_file(&directory.join(KEY)).expect("key");
        let certificate = certify(&key, "my-org", "old", ends).expect("certificate");
        let text = certificate.to_openssh().expect("text");
        std::fs::write(directory.join(CERTIFICATE), text).expect("written");
    }

    /// The token in the certificate there, when the certificate is as the service wants it.
    pub fn carried(directory: &Path) -> String {
        let key = PrivateKey::read_openssh_file(&directory.join(KEY)).expect("key");
        let path = directory.join(CERTIFICATE);
        let certificate = Certificate::read_file(&path).expect("certificate");
        let own = key.fingerprint(ssh_key::HashAlg::Sha256);
        certificate.validate([&own]).expect("signed and valid");
        assert_eq!(certificate.valid_principals(), ["my-org"]);
        certificate.extensions()[EXTENSION].clone()
    }
}
