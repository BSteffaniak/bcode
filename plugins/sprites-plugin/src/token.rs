//! The sign-in: a token of the service that can do no more than this plugin needs.
use crate::{
    service::{Failure, Service},
    sprites::{LABEL, PREFIX},
};
use serde::Deserialize;
use std::{
    io::Write as _,
    path::{Path, PathBuf},
};

/// What the token is called at Fly.io.
pub const CALLED: &str = "Bcode machines";

/// A token, and whether this plugin made it.
pub struct Token {
    pub text: String,
    /// One of this plugin's own labels what it creates, and may not name labels itself.
    pub is_own: bool,
}

/// Where the token is saved.
pub fn file() -> PathBuf {
    bcode_config::default_config_dir().join("sprites-token")
}

/// The token to use: that of the environment, or the saved one.
pub fn find(saved: &Path) -> Result<Option<Token>, Failure> {
    if let Ok(text) = std::env::var("SPRITE_TOKEN")
        && !text.trim().is_empty()
    {
        return Ok(Some(Token {
            text: text.trim().to_owned(),
            is_own: false,
        }));
    }
    Ok(read(saved)?.map(|text| Token { text, is_own: true }))
}

/// The saved token.
pub fn read(saved: &Path) -> Result<Option<String>, Failure> {
    match std::fs::read_to_string(saved) {
        Ok(text) => Ok(Some(text.trim().to_owned()).filter(|text| !text.is_empty())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::failed(format!(
            "could not read {}: {error}",
            saved.display()
        ))),
    }
}

/// The name of the organization whose sprites a token reaches.
pub async fn organization(service: &Service) -> Result<Option<String>, Failure> {
    #[derive(Deserialize)]
    struct Page {
        #[serde(default)]
        name: Option<String>,
    }
    let query = [("prefix", PREFIX), ("max_results", "1")];
    let page: Page = service.read("/sprites", &query).await?;
    Ok(page.name)
}

/// The organization of the saved token, when it is another one than this.
pub async fn other_organization(
    address: &str,
    saved: &str,
    this: Option<&str>,
) -> Result<Option<String>, Failure> {
    let before = organization(&Service::new(address, saved.to_owned())?).await?;
    Ok(before.filter(|before| Some(&**before) != this))
}

/// Write a file that only this user can read.
pub fn save(saved: &Path, text: &str) -> std::io::Result<()> {
    let directory = saved.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    bcode_confined_fs::create_private_dir_all(directory)?;
    // Only the owner can read a named temporary file, also once it has its final name.
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(text.as_bytes())?;
    file.persist(saved)?;
    Ok(())
}

/// Forget the saved token. It is still valid at Fly.io.
pub fn forget(saved: &Path) -> Result<(), Failure> {
    match std::fs::remove_file(saved) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(Failure::failed(
            format!("could not remove {}: {error}", saved.display()),
        )),
        _ => Ok(()),
    }
}

/// The token that another one was made with.
#[derive(Debug)]
pub struct Given {
    pub id: String,
    /// The new one goes on without it. A token that was made below another has the other's
    /// identifier before a colon in its own, and ends with it.
    pub can_end: bool,
}

/// What the service calls the token that is used.
pub async fn id(service: &Service) -> Result<String, Failure> {
    #[derive(Deserialize)]
    struct Told {
        id: String,
    }
    let told: Told = service.read("/tokens/self", &[]).await?;
    Ok(told.id)
}

/// Have the service make a token that only reaches the sprites of this plugin, and save that. Returns
/// the given one, which is not kept.
pub async fn narrow(service: &Service, saved: &Path) -> Result<Given, Failure> {
    #[derive(Deserialize)]
    struct Made {
        id: String,
        token: String,
    }
    let given = id(service).await?;
    // Without a `ttl` it is a token of its own, without an end.
    let wanted = serde_json::json!({
        "description": CALLED,
        "policy": { "name_prefix": PREFIX, "label": LABEL },
        "privileges": ["sprite.full_access", "usage.read"],
    });
    let made: Made = service
        .make("/tokens", &wanted)
        .await
        .map_err(|failure| Failure {
            message: format!(
                "it cannot make a token that is only for Bcode's machines, so nothing was saved: {}",
                failure.message
            ),
            ..failure
        })?;
    if let Err(error) = save(saved, &made.token) {
        let _ = revoke(service, &made.id).await;
        let path = saved.display();
        return Err(Failure::failed(format!("could not write {path}: {error}")));
    }
    Ok(Given {
        can_end: made.id != given && !made.id.contains(':'),
        id: given,
    })
}

/// End a token, and those that were made from it.
pub async fn revoke(service: &Service, id: &str) -> Result<(), Failure> {
    service.remove(&format!("/tokens/{id}")).await
}
