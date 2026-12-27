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
/// What the one that reads usage is called there.
pub const CALLED_FOR_USAGE: &str = "Bcode usage";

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

/// Whether this can be a token at all.
pub fn is_token(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic())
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

/// What the service calls the token that is used.
pub async fn id(service: &Service) -> Result<String, Failure> {
    #[derive(Deserialize)]
    struct Told {
        id: String,
    }
    let told: Told = service.read("/tokens/self", &[]).await?;
    Ok(told.id)
}

/// Have the service make a token that only reaches the sprites of this plugin, and save that. It may
/// end with the given one, about which Fly.io's documentation contradicts itself.
pub async fn narrow(service: &Service, saved: &Path) -> Result<(), Failure> {
    // Without a `ttl` it has no end of its own.
    let wanted = serde_json::json!({
        "description": CALLED,
        "policy": { "name_prefix": PREFIX, "label": LABEL },
        "privileges": ["sprite.full_access"],
    });
    make(service, &wanted, saved).await.map_err(|failure| Failure {
        message: format!(
            "it cannot make a token that is only for Bcode's machines, so nothing was saved: {}",
            failure.message
        ),
        ..failure
    })
}

/// Have the service make the token that only reads usage, which one that is limited to some sprites
/// may not. It reads that of the whole organization, and nothing else. `saved` is where the other
/// token is.
pub async fn for_usage(service: &Service, saved: &Path) -> Result<(), Failure> {
    let wanted = serde_json::json!({
        "description": CALLED_FOR_USAGE,
        "privileges": ["usage.read"],
    });
    make(service, &wanted, &usage_file(saved)).await
}

/// Where the token that reads usage is, beside the other one.
pub fn usage_file(saved: &Path) -> PathBuf {
    saved.with_file_name("sprites-usage-token")
}

async fn make(service: &Service, wanted: &serde_json::Value, path: &Path) -> Result<(), Failure> {
    #[derive(Deserialize)]
    struct Made {
        id: String,
        token: String,
    }
    let made: Made = service.make("/tokens", wanted).await?;
    if let Err(error) = save(path, &made.token) {
        let _ = revoke(service, &made.id).await;
        let path = path.display();
        return Err(Failure::failed(format!("could not write {path}: {error}")));
    }
    Ok(())
}

/// End a token, and those that were made from it.
pub async fn revoke(service: &Service, id: &str) -> Result<(), Failure> {
    service.remove(&format!("/tokens/{id}")).await
}
