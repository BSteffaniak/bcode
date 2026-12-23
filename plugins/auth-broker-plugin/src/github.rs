//! Short-lived GitHub access from the owner's GitHub App.
use crate::{
    contract::GithubApp,
    shared_access::{AccessToken, RenewError, Renewal, Renewer},
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};

const API: &str = "https://api.github.com";
/// GitHub's tokens last an hour. The margin covers the exchange and differing clocks.
const TOKEN_SECONDS: u64 = 3300;

/// Exchanges the app's private key for installation tokens.
pub struct InstallationTokens {
    app: Arc<GithubApp>,
    key: Arc<dyn Renewer>,
    clock: fn() -> u64,
    api: String,
}

impl InstallationTokens {
    /// Tokens for `app`. `key` reads its private key, in PEM form.
    ///
    /// # Errors
    /// * The app has no client or installation
    pub fn new(
        app: GithubApp,
        key: impl Renewer,
        clock: fn() -> u64,
    ) -> Result<Self, &'static str> {
        if app.client_id.is_empty() || app.installation_id == 0 {
            return Err("invalid GitHub App");
        }
        Ok(Self {
            app: Arc::new(app),
            key: Arc::new(key),
            clock,
            api: API.to_owned(),
        })
    }
}

#[derive(serde::Serialize)]
struct Claims<'a> {
    iss: &'a str,
    iat: u64,
    exp: u64,
}

async fn exchange(app: &GithubApp, key: &str, api: &str, now: u64) -> Result<String, RenewError> {
    #[derive(Deserialize)]
    struct Issued {
        token: String,
    }
    let key = EncodingKey::from_rsa_pem(key.as_bytes()).map_err(|_| RenewError::SignInRequired)?;
    // GitHub allows ten minutes, and advises a start in the past for differing clocks.
    let claims = Claims {
        iss: &app.client_id,
        iat: now.saturating_sub(60),
        exp: now + 300,
    };
    let assertion = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|_| RenewError::SignInRequired)?;
    let mut scope = serde_json::Map::new();
    if !app.repositories.is_empty() {
        scope.insert("repositories".to_owned(), app.repositories.clone().into());
    }
    if !app.permissions.is_empty() {
        scope.insert("permissions".to_owned(), serde_json::json!(app.permissions));
    }
    let response = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent("bcode-auth-broker")
        .build()
        .map_err(|_| RenewError::Unavailable)?
        .post(format!(
            "{api}/app/installations/{}/access_tokens",
            app.installation_id
        ))
        .bearer_auth(assertion)
        .header("accept", "application/vnd.github+json")
        .json(&scope)
        .send()
        .await
        .map_err(|_| RenewError::Unavailable)?;
    match response.status() {
        StatusCode::CREATED => {
            let body = response
                .bytes()
                .await
                .map_err(|_| RenewError::Unavailable)?;
            serde_json::from_slice::<Issued>(&body)
                .map(|issued| issued.token)
                .map_err(|_| RenewError::Unavailable)
        }
        // The key, the installation or the requested scope is wrong.
        StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY => {
            Err(RenewError::SignInRequired)
        }
        _ => Err(RenewError::Unavailable),
    }
}

impl Renewer for InstallationTokens {
    fn renew(&self, _refused: Option<String>) -> Renewal {
        let (app, key, clock) = (Arc::clone(&self.app), self.key.renew(None), self.clock);
        let api = self.api.clone();
        Box::pin(async move {
            let key = key.await?;
            let now = clock();
            let token = exchange(&app, &key.token, &api, now).await?;
            Ok(AccessToken {
                token,
                expires_at: now + TOKEN_SECONDS,
            })
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use axum::{Json, Router, extract::Path, http::HeaderMap, routing::post};
    use std::collections::BTreeMap;

    /// A key made for these tests only.
    const KEY: &str = "-----BEGIN RSA PRIVATE KEY-----\n\
        MIIEpQIBAAKCAQEAtoheEvt7T1Ae1QDi4eBXSxv449CRbTb2H5DcHyCbOz9cdND5\n\
        H78gN2/+KnMPZe1MWDzwb5x1YWt6VZ5Kv8fozwERxx+1qT1aodvsJS6dQjA/Z0jI\n\
        cMLav+60w9gQhiaETtMHlRPn7pGmx57oCC1zlRPWA0e9+FsAL2ZMfPX99oacftTy\n\
        PVnCuBfpr99oJ6oa0iJvZA60iWJGrGTmZaUHtXNC5PaT74XnDlwiQ40iiSkk/MKV\n\
        U6QQvZLi2Npzr7DcSOsOB9ouShd8JWeFkXf/HSDcf8xq/rqY41UW5eWPd1JcS9xh\n\
        WT5x/dcng6lnZBLtXlnAfCvZcZNXJtqPIF8vBQIDAQABAoIBAA4lAhk5eKQ8Qq9h\n\
        2rMDNfCBkedhdat/a1Il4RDeb3kHX2xD91Ig9uek247BjMtquJRL4JvdhXEPqZKx\n\
        6fvzi1RjMlP6XpLnSLsrNiDpfFExOPCRgMrQJrBh2Ismlp02peEP1FIWkU345nIo\n\
        m7VqhD7koxxs9kklEB4cMMgsLcppIX3LsJITbEjJDCy6lYg007wW6X7JpOedBAFt\n\
        oSx18pFNhNcxZa3BxQZAfAzc8D0HwUqVA6MUiAXnZcDxMxDmFSvkdXS0WMuAJPDK\n\
        GYboz9raV/Yd6qr6/eL+WnDWHVztSqH+f3yDqinSD0zF14VxxTqmhehDT7amxNkS\n\
        XKdAon8CgYEA2Dnei7NmSRRCMfMytN+nCceyOLPlmmYIzwN3VGfqIqUw6MeuEDjm\n\
        3XiOWOVnoKUaF9nxa2Glgdzp9tdOsCmKKZIkWRLdHXTpFAsgC2bvlaMxzAa8n+mb\n\
        M3yu9o88bcvdvxBBgd1JdcID1aplWYmRJc/aHl/71935S30W6NfELscCgYEA2Bve\n\
        0OmtY5nWUxuH0DOAtoLbZzi1276WNCplSRiEH9o99ZBUMMiRvZfYToebr2lQcLN/\n\
        3nQkDpDXhEXz6FE9Z1RFcRLXIiFtZSg3FBaauOMAIxNeVzk7evoBnwfrbxhhdLcS\n\
        /2RolqLMiKBFk6YRO82FlBt4hSUU8RSlJBkBV9MCgYEAm/2jv8U9FZu35bE9858m\n\
        MrgOqzmdezYBRNeLTylokHX8QvNLcAidBUnj594YVJzHpk1lDcL0VCu73oiWDCDr\n\
        u/HipyAkxQuC2yLri05HqfyCAF8b1YICpbJdxyKuxcc9wolHuRib1oiRm6PCWkYU\n\
        oOLCyQcV+TX6k6s6y+BdeCECgYEAlvn5kyf9ezzpL4xnOHwSqu8Girliy479bppD\n\
        wmo/O+WDLcBUIPSuZK7lbg9tI4HGscWlSmsHGan09rLMMHw5EqwcC1/nLi/+NhJ/\n\
        UChulUX5PYf1e6g/Nq3cXhbxUt7MjvarbgLe0oYPsE+P7BOzrHzrmkoKy7HZTIdo\n\
        y6wwdQMCgYEAuq7tJgJb2N1j8Gl+pKxP92xWfRkAleg3i0Bh9tmP+STMe5wB4O88\n\
        cP0tac3zpedOfsD7hByEaWrAW3RoI5km737HQPugHCvpI7NDq58KVWSYaUG7JFdQ\n\
        9Txoo5plioOBQp3S6NmuR80eUImQT5thwpOnznMDoCu3qlEtRjBgK4k=\n\
        -----END RSA PRIVATE KEY-----";

    struct Key(&'static str);
    impl Renewer for Key {
        fn renew(&self, _refused: Option<String>) -> Renewal {
            let token = self.0.to_owned();
            Box::pin(async move {
                Ok(AccessToken {
                    token,
                    expires_at: u64::MAX,
                })
            })
        }
    }

    const fn now() -> u64 {
        1_800_000_000
    }

    async fn github(status: StatusCode) -> String {
        let answer = move |Path(id): Path<u64>, headers: HeaderMap, body: String| async move {
            let assertion = headers["authorization"].to_str().expect("text").to_owned();
            assert_eq!(assertion.split('.').count(), 3);
            let token = serde_json::json!({ "token": format!("{id} {body}") });
            (
                axum::http::StatusCode::from_u16(status.as_u16()).expect("status"),
                Json(token),
            )
        };
        let router = Router::new().route("/app/installations/{id}/access_tokens", post(answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}")
    }

    fn app(repositories: &[&str]) -> GithubApp {
        GithubApp {
            name: "github".into(),
            client_id: "Iv1.test".into(),
            installation_id: 7,
            repositories: repositories.iter().map(|&name| name.into()).collect(),
            permissions: BTreeMap::new(),
        }
    }

    async fn renew(status: StatusCode, key: &'static str) -> Result<AccessToken, RenewError> {
        let mut tokens = InstallationTokens::new(app(&["bcode"]), Key(key), now).expect("app");
        tokens.api = github(status).await;
        tokens.renew(None).await
    }

    #[tokio::test]
    async fn the_key_is_exchanged_for_a_narrow_token_that_expires() {
        let access = renew(StatusCode::CREATED, KEY).await.expect("token");
        assert_eq!(access.token, r#"7 {"repositories":["bcode"]}"#);
        assert_eq!(access.expires_at, now() + TOKEN_SECONDS);
    }

    #[tokio::test]
    async fn a_wrong_key_needs_the_owner_and_an_outage_does_not() {
        for (status, key, expected) in [
            (StatusCode::CREATED, "no key", RenewError::SignInRequired),
            (StatusCode::UNAUTHORIZED, KEY, RenewError::SignInRequired),
            (StatusCode::NOT_FOUND, KEY, RenewError::SignInRequired),
            (StatusCode::BAD_GATEWAY, KEY, RenewError::Unavailable),
            (StatusCode::FORBIDDEN, KEY, RenewError::Unavailable),
        ] {
            assert_eq!(renew(status, key).await, Err(expected), "{status}");
        }
        let mut incomplete = app(&[]);
        incomplete.installation_id = 0;
        assert!(InstallationTokens::new(incomplete, Key(KEY), now).is_err());
    }
}
