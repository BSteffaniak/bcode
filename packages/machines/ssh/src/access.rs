//! A key for the machines of one provider only, and the host keys that they have to show.
use crate::Connection;
use ssh_key::{Algorithm, LineEnding, PrivateKey, PublicKey, rand_core::OsRng};
use std::{
    fmt::Write as _,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

const KEY: &str = "key";

/// A directory that only this user can read, with a key and the host keys of machines.
#[derive(Clone, Debug)]
pub struct Access {
    directory: PathBuf,
}

/// The key by which a machine is recognised. Its private half has no `Debug`, so that no log gets it.
pub struct HostKey {
    /// For the machine alone, in the format of OpenSSH.
    pub private: String,
    /// As in a `known_hosts` file, after the name.
    pub public: String,
}

impl HostKey {
    /// A new one.
    ///
    /// # Errors
    /// When no key can be made here.
    pub fn random() -> io::Result<Self> {
        let key = new_key()?;
        Ok(Self {
            private: written(&key)?,
            public: public(&key)?,
        })
    }
}

impl Access {
    /// The files are in this directory, which is made when it is needed.
    #[must_use]
    pub const fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// The public half of the key, which is made when there is none.
    ///
    /// # Errors
    /// When the key can be neither read nor made. One that is damaged is not replaced, because machines
    /// may still trust it.
    pub fn public_key(&self) -> io::Result<String> {
        let path = self.directory.join(KEY);
        if !path.try_exists()? {
            let text = written(&new_key()?)?;
            match private_file(&path, &text)?.persist_noclobber(&path) {
                // Another process was first, and its key counts.
                Err(error) if error.error.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(error.error);
                }
                _ => {}
            }
        }
        public(&PrivateKey::read_openssh_file(&path).map_err(io::Error::other)?)
    }

    /// From now on, the machine of this name has to show this key.
    ///
    /// # Errors
    /// * The name is no single word of letters, digits, `-`, `_` and `.`.
    /// * The key is none.
    /// * It cannot be saved.
    pub fn trust(&self, name: &str, host_key: &str) -> io::Result<()> {
        let path = self.host(name)?;
        let key = PublicKey::from_openssh(host_key).map_err(io::Error::other)?;
        let key = PublicKey::from(key.key_data().clone());
        let key = key.to_openssh().map_err(io::Error::other)?;
        let file = private_file(&path, &format!("{name} {key}\n"))?;
        bcode_confined_fs::persist(file, &path).map(drop)
    }

    /// Whether the key of this machine is known.
    #[must_use]
    pub fn trusts(&self, name: &str) -> bool {
        self.host(name).is_ok_and(|path| path.is_file())
    }

    /// Forget the key of a machine that is gone.
    ///
    /// # Errors
    /// When there is one that cannot be removed.
    pub fn forget(&self, name: &str) -> io::Result<()> {
        match std::fs::remove_file(self.host(name)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// How to reach a machine with this key alone. It only connects when the machine shows the key that
    /// is trusted for its name, whatever its address is.
    ///
    /// # Errors
    /// When the name cannot be one.
    pub fn connection(
        &self,
        program: impl Into<PathBuf>,
        name: &str,
        address: &str,
    ) -> io::Result<Connection> {
        let known = option("UserKnownHostsFile", &self.host(name)?);
        let key = option("IdentityFile", &self.directory.join(KEY));
        let alias = format!("HostKeyAlias={name}");
        let options = [
            &*key,
            "IdentitiesOnly=yes",
            "IdentityAgent=none",
            "PreferredAuthentications=publickey",
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            &known,
            "GlobalKnownHostsFile=/dev/null",
            &alias,
            "UpdateHostKeys=no",
            "LogLevel=ERROR",
            "ConnectTimeout=30",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=4",
        ];
        let options = options.iter().flat_map(|option| ["-o", option]);
        let words = ["-F", "/dev/null"].into_iter().chain(options);
        Ok(Connection::new(program, address).with_options(words.map(str::to_owned)))
    }

    fn host(&self, name: &str) -> io::Result<PathBuf> {
        let word = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
        if name.is_empty() || name.starts_with(['.', '-']) || !name.bytes().all(word) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no machine can be called that",
            ));
        }
        Ok(self.directory.join("hosts").join(name))
    }
}

/// What a new machine does first, for services whose images have cloud-init: it takes this host key and
/// no other, lets nobody in with a password, and installs these packages.
///
/// The text holds the private half of the host key, so it must not be shown, logged or be an argument.
#[must_use]
pub fn cloud_config(host_key: &HostKey, packages: &[&str]) -> String {
    let mut text = format!(
        "#cloud-config\nssh_pwauth: false\ndisable_root: true\nssh_deletekeys: true\nssh_keys:\n  \
         ed25519_public: {}\n  ed25519_private: |\n",
        host_key.public
    );
    for line in host_key.private.lines() {
        let _ = writeln!(text, "    {line}");
    }
    if !packages.is_empty() {
        let _ = writeln!(text, "packages: [{}]", packages.join(", "));
    }
    text
}

/// An option of `ssh` with a path, in which it would read spaces and `%` otherwise.
fn option(name: &str, path: &Path) -> String {
    let path = path.to_string_lossy().replace('%', "%%");
    format!("{name}=\"{path}\"")
}

fn new_key() -> io::Result<PrivateKey> {
    PrivateKey::random(&mut OsRng, Algorithm::Ed25519).map_err(io::Error::other)
}

fn written(key: &PrivateKey) -> io::Result<String> {
    let text = key.to_openssh(LineEnding::LF).map_err(io::Error::other)?;
    Ok(text.to_string())
}

fn public(key: &PrivateKey) -> io::Result<String> {
    key.public_key().to_openssh().map_err(io::Error::other)
}

/// A file beside its final place that only this user can read.
fn private_file(path: &Path, text: &str) -> io::Result<tempfile::NamedTempFile> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    bcode_confined_fs::create_private_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(text.as_bytes())?;
    Ok(file)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt as _, process::Command};

    #[test]
    fn the_key_is_made_once_and_only_its_user_can_read_it() {
        let directory = tempfile::tempdir().expect("directory");
        let access = Access::new(directory.path().join("some keys"));
        let first = access.public_key().expect("key");
        assert!(first.starts_with("ssh-ed25519 "));
        assert_eq!(access.public_key().expect("key"), first);
        let path = directory.path().join("some keys/key");
        let mode = path.metadata().expect("key").permissions().mode();
        assert_eq!(mode & 0o077, 0);
        std::fs::write(&path, "damaged").expect("written");
        access.public_key().expect_err("damaged");
        assert_eq!(std::fs::read_to_string(&path).expect("kept"), "damaged");
    }

    #[test]
    fn only_a_known_machine_is_trusted_and_names_stay_in_their_directory() {
        let directory = tempfile::tempdir().expect("directory");
        let access = Access::new(directory.path().to_owned());
        let key = HostKey::random().expect("key").public;
        assert!(!access.trusts("one"));
        access.trust("one", &key).expect("trusted");
        assert!(access.trusts("one"));
        access.forget("one").expect("forgotten");
        access.forget("one").expect("forgotten before");
        assert!(!access.trusts("one"));
        access.trust("one", "no key").expect_err("no key");
        // A second line would trust another machine.
        access
            .trust("one", &format!("{key}\n* {key}"))
            .expect_err("two lines");
        for name in ["", "..", "../one", "a b", "-x", "a\nb"] {
            access.trust(name, &key).expect_err("no name");
            assert!(access.connection("ssh", name, "me@box").is_err());
        }
    }

    /// What `ssh` itself understands of the options.
    #[test]
    fn ssh_reads_the_options_as_they_are_meant() {
        let directory = tempfile::tempdir().expect("directory");
        let access = Access::new(directory.path().join("a b%d"));
        let connection = access.connection("ssh", "one", "me@192.0.2.1");
        let args = connection.expect("connection").command(false).args;
        // `-G` prints the settings and connects to nothing.
        let output = Command::new("ssh").arg("-G").args(&args[4..]).output();
        let Ok(output) = output else {
            return; // Without `ssh` there is nothing to check.
        };
        assert!(output.status.success(), "{output:?}");
        let told = String::from_utf8(output.stdout).expect("text");
        let hosts = access.host("one").expect("path");
        for line in [
            "stricthostkeychecking true".to_owned(),
            "hostkeyalias one".to_owned(),
            "user me".to_owned(),
            "identitiesonly yes".to_owned(),
            "batchmode yes".to_owned(),
            format!("userknownhostsfile {}", hosts.display()),
        ] {
            // Some versions print a path before they read what `%` stands for in it.
            let is_there = told.lines().any(|one| one.replace("%%", "%") == line);
            assert!(is_there, "{line} in\n{told}");
        }
    }

    #[test]
    fn a_new_machine_gets_its_host_key_whole() {
        let key = HostKey::random().expect("key");
        let text = cloud_config(&key, &["zstd"]);
        assert!(text.starts_with("#cloud-config\n"));
        let (_, block) = text.split_once("ed25519_private: |\n").expect("key");
        let lines = block.lines().map_while(|line| line.strip_prefix("    "));
        let private = lines.collect::<Vec<_>>().join("\n");
        let read = PrivateKey::from_openssh(private).expect("the same key");
        assert_eq!(public(&read).expect("public"), key.public);
        assert!(text.ends_with("packages: [zstd]\n"));
    }
}
