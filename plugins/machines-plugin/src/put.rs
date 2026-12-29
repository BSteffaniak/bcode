//! The record that a computer which somebody already had keeps of what Bcode put there.
//!
//! It is on that computer, as several computers may put things there, and one may forget. Each thing
//! is noted before its first byte is written: what it is, which computer puts it, and what was there
//! before. `bcode machine clear` undoes that and nothing else. `put.sh` tells what it looks like.
//! A machine that Bcode made needs none, as it goes as a whole.
use crate::{claude::write_private, providers::Provider, record, setup::quote};
use bcode_machine_models::Machine;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;

const LIBRARY: &str = include_str!("put.sh");

/// What this computer is called in the records of others.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Here {
    /// Letters, digits and nothing else.
    pub id: String,
    /// For people.
    pub name: String,
}

impl Here {
    /// Made up the first time that it is needed.
    ///
    /// # Errors
    /// When it cannot be read or kept.
    pub fn get() -> Result<Self, String> {
        let path = record::directory()
            .join("credentials")
            .join("this-computer");
        let failed = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
        let _alone = record::alone()?;
        match std::fs::read(&path) {
            Ok(text) => {
                let here: Self = serde_json::from_slice(&text).map_err(|error| failed(&error))?;
                let is_plain = |id: &str| id.chars().all(|one| one.is_ascii_alphanumeric());
                if here.id.is_empty() || !is_plain(&here.id) {
                    return Err(failed(&"it is damaged"));
                }
                Ok(here)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let here = Self {
                    id: uuid::Uuid::new_v4().simple().to_string(),
                    name: host_name(),
                };
                let text = serde_json::to_string(&here).map_err(|error| failed(&error))?;
                write_private(&path, &text).map_err(|error| failed(&error))?;
                Ok(here)
            }
            Err(error) => Err(failed(&error)),
        }
    }
}

/// How the owner of another computer can tell this one.
fn host_name() -> String {
    #[cfg(unix)]
    let name = {
        let system = rustix::system::uname();
        system.nodename().to_string_lossy().into_owned()
    };
    #[cfg(not(unix))]
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    let name = name.replace(char::is_control, "");
    if name.is_empty() {
        "a computer without a name".to_owned()
    } else {
        name
    }
}

/// Puts things on one such computer, in scripts that run there.
#[derive(Clone, Debug)]
pub struct Put {
    pub here: Here,
    /// Whether this computer put things there before there was a record.
    is_older: bool,
}

impl Put {
    /// Nothing for a machine that Bcode made.
    ///
    /// # Errors
    /// When this computer cannot say which one it is.
    pub fn on(provider: &Provider<'_>, machine: &Machine) -> Result<Option<Self>, String> {
        if !provider.info.existing {
            return Ok(None);
        }
        let record = record::load(&provider.info.provider_id, machine);
        Ok(Some(Self {
            here: Here::get()?,
            is_older: record.is_some_and(|record| record.noted_there != Some(true)),
        }))
    }

    /// The start of a script that uses the record without putting anything there.
    pub fn library(&self) -> String {
        format!(
            "{}set -e\nme={}\nmy_name={}\nolder={}\n{LIBRARY}\n",
            before(),
            self.here.id,
            quote(&self.here.name),
            if self.is_older { "1" } else { "" },
        )
    }

    /// The start of a script that puts something there.
    pub fn begins(&self) -> String {
        format!("{}open_record\n", self.library())
    }
}

/// What comes before all of these scripts.
#[cfg(not(test))]
const fn before() -> &'static str {
    ""
}

#[cfg(test)]
thread_local! {
    /// Where a script breaks off, for tests that have it do so.
    pub static BREAKS: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

#[cfg(test)]
fn before() -> String {
    BREAKS.with_borrow(Clone::clone)
}

/// The start of a script that puts something on a machine, wherever that is.
pub fn begins(put: Option<&Put>) -> String {
    put.map_or_else(String::new, Put::begins)
}
