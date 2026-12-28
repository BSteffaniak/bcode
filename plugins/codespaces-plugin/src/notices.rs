//! What the user should know before a machine is made, and whether to leave one alone.
use crate::{codespaces::Codespaces, gh::Failure, place::BLANK};
use bcode_machine_models::NoticeRequest;
use serde::Deserialize;
use std::collections::BTreeSet;

/// The most that GitHub returns at once.
const PAGE: usize = 100;

#[derive(Deserialize)]
struct Secret {
    name: String,
    visibility: String,
}

impl Codespaces {
    /// GitHub gives a codespace the secrets that the user allowed for its repository, and has no way
    /// to leave them out.
    pub async fn notices(&self, request: &NoticeRequest) -> Result<Vec<String>, Failure> {
        let place = self.place(request.project.as_deref(), request.origin.as_deref());
        let repository = place.await?.repository;
        Ok(match self.secrets(&repository).await {
            Ok(names) if names.is_empty() => Vec::new(),
            Ok(names) => vec![format!(
                "it gets these Codespaces secrets of yours, as you allowed them for {repository}: \
                 {}; change that at https://github.com/settings/codespaces",
                names.join(", ")
            )],
            Err(failure) => vec![format!(
                "it is not known which of your Codespaces secrets it gets: {}",
                failure.message
            )],
        })
    }

    /// The names of the user's secrets that codespaces of a repository get.
    async fn secrets(&self, repository: &str) -> Result<Vec<String>, Failure> {
        #[derive(Deserialize)]
        struct Page {
            secrets: Vec<Secret>,
        }
        let mut names = Vec::new();
        for page in 1.. {
            let path = format!("user/codespaces/secrets?per_page={PAGE}&page={page}");
            let Page { secrets } = self.gh.get(&path).await?;
            let is_last = secrets.len() < PAGE;
            for secret in secrets {
                // It is shown, and becomes part of a path.
                let is_name =
                    (secret.name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
                if !is_name || secret.name.is_empty() {
                    return Err(Failure::unexpected());
                }
                if self.is_for(&secret, repository).await? {
                    names.push(secret.name);
                }
            }
            if is_last {
                break;
            }
        }
        Ok(names)
    }

    async fn is_for(&self, secret: &Secret, repository: &str) -> Result<bool, Failure> {
        #[derive(Deserialize)]
        struct Selected {
            total_count: usize,
            repositories: Vec<Repository>,
        }
        #[derive(Deserialize)]
        struct Repository {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Known {
            private: bool,
        }
        match &*secret.visibility {
            "all" => return Ok(true),
            "private" if repository == BLANK => return Ok(false),
            "private" => {
                let path = format!("repos/{repository}");
                return Ok(self.gh.get::<Known>(&path).await?.private);
            }
            "selected" => {}
            _ => return Err(Failure::unexpected()),
        }
        // Where GitHub does not know pages, the first one comes again.
        let mut seen = BTreeSet::new();
        for page in 1.. {
            let path = format!(
                "user/codespaces/secrets/{}/repositories?per_page={PAGE}&page={page}",
                secret.name
            );
            let selected: Selected = self.gh.get(&path).await?;
            let before = seen.len();
            let names = selected.repositories.into_iter().map(|one| one.full_name);
            seen.extend(names.map(|name| name.to_ascii_lowercase()));
            if seen.contains(&repository.to_ascii_lowercase()) {
                return Ok(true);
            }
            if seen.len() >= selected.total_count {
                break;
            }
            if seen.len() == before {
                return Err(Failure::failed(
                    "GitHub tells only some of their repositories",
                ));
            }
        }
        Ok(false)
    }
}
