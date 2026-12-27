//! The HTTP [`Fetcher`]: `GET` requests without cookies, bounded in size and time, with
//! redirects admitted only to URLs the [`Transport`] admits.
//!
//! Each fetch runs on its own short-lived thread with a current-thread Tokio runtime, so
//! callers may be synchronous code or threads of another runtime.

use std::time::Duration;

use url::Url;

use crate::resources::{Fetched, Fetcher, Transport};

/// Redirect bound of one request: fewer than this many are followed, and the request fails at
/// the redirect that reaches it.
pub const MAX_REDIRECTS: usize = 5;

/// Fetches over HTTP(S) with `reqwest` (rustls).
#[derive(Debug, Clone, Default)]
pub struct HttpFetcher {
    _private: (),
}

impl HttpFetcher {
    /// A fetcher.
    #[must_use]
    pub const fn new() -> Self {
        Self { _private: () }
    }
}

fn client(transport: &Transport, timeout: Duration) -> Result<reqwest::Client, String> {
    let transport = transport.clone();
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout)
        .user_agent(concat!("bcode/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if transport.admits(attempt.url()).is_err() {
                attempt.error("redirected to a URL that is not admitted")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|error| format!("cannot start an HTTP client: {error}"))
}

async fn get(client: reqwest::Client, url: Url, max_bytes: u64) -> Result<Fetched, String> {
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| describe(&error))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the server answered {status}"));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(format!("it is larger than {max_bytes} bytes"));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let final_url = response.url().clone();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| describe(&error))? {
        if (bytes.len() + chunk.len()) as u64 > max_bytes {
            return Err(format!("it is larger than {max_bytes} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Fetched {
        bytes,
        content_type,
        url: final_url,
    })
}

fn describe(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "the request timed out".to_owned()
    } else if error.is_redirect() {
        "it redirects to a URL that is not admitted".to_owned()
    } else if error.is_connect() {
        "cannot connect to its host".to_owned()
    } else {
        format!("the request failed: {error}")
    }
}

impl Fetcher for HttpFetcher {
    fn fetch(
        &self,
        url: &Url,
        transport: &Transport,
        max_bytes: u64,
        timeout: Duration,
    ) -> Result<Fetched, String> {
        transport.admits(url)?;
        let client = client(transport, timeout)?;
        let url = url.clone();
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| format!("cannot start a fetch runtime: {error}"))?;
                    runtime.block_on(async move {
                        tokio::time::timeout(
                            timeout.saturating_add(Duration::from_secs(1)),
                            get(client, url, max_bytes),
                        )
                        .await
                        .unwrap_or_else(|_| Err("the request timed out".to_owned()))
                    })
                })
                .join()
                .unwrap_or_else(|_| Err("the fetch failed".to_owned()))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    use super::*;

    /// Serve `responses` (raw HTTP responses, one per connection) on a loopback port.
    fn serve(responses: Vec<Vec<u8>>) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buffer = [0_u8; 4096];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(&response);
            }
        });
        Url::parse(&format!("http://{address}/lib.js")).unwrap()
    }

    fn loopback() -> Transport {
        Transport {
            http_origin: None,
            loopback_http: true,
            ..Transport::default()
        }
    }

    #[test]
    fn fetches_bodies_with_their_media_type() {
        let url = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                .to_vec(),
        ]);
        let fetched = HttpFetcher::new()
            .fetch(&url, &loopback(), 1024, Duration::from_secs(5))
            .unwrap();
        assert_eq!(fetched.bytes, b"hello");
        assert_eq!(fetched.content_type.as_deref(), Some("text/javascript"));
    }

    #[test]
    fn refuses_bodies_over_the_bound_and_error_statuses() {
        let url = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789"
                .to_vec(),
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let error = HttpFetcher::new()
            .fetch(&url, &loopback(), 4, Duration::from_secs(5))
            .unwrap_err();
        assert!(error.contains("larger than 4 bytes"), "{error}");
        let error = HttpFetcher::new()
            .fetch(&url, &loopback(), 1024, Duration::from_secs(5))
            .unwrap_err();
        assert!(error.contains("404"), "{error}");
    }

    #[test]
    fn plain_http_needs_an_admitted_origin() {
        let url = Url::parse("http://example.com/x.js").unwrap();
        let error = HttpFetcher::new()
            .fetch(&url, &Transport::default(), 1024, Duration::from_secs(1))
            .unwrap_err();
        assert!(error.contains("only https"), "{error}");
    }

    /// A redirect counts like the first URL: the rules decide about each one.
    #[test]
    fn a_page_gets_nothing_from_a_denied_source_behind_a_redirect() {
        use crate::resources::{FetchLimits, SourceRules, localize};

        let ok = b"HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        let page = |denied: &str| {
            let target = serve(vec![ok.to_vec()]);
            let redirect = format!(
                "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let first = serve(vec![redirect.into_bytes()]);
            let port = |url: &Url| format!("127.0.0.1:{}", url.port().unwrap());
            let rules = SourceRules {
                allow: vec![port(&first)],
                deny: vec![denied.replace("TARGET", &port(&target))],
                ..SourceRules::default()
            };
            localize(
                &format!("<script src=\"{first}\"></script>"),
                None,
                &std::iter::once(first.to_string()).collect(),
                &rules,
                &loopback(),
                &HttpFetcher::new(),
                FetchLimits::default(),
            )
        };
        let denied = page("TARGET");
        assert!(denied.fetched.is_empty() && denied.assets.is_empty());
        assert!(
            denied.issues[0].reason.contains("not admitted"),
            "{:?}",
            denied.issues
        );
        assert_eq!(page("other.example").fetched.len(), 1);
    }

    #[test]
    fn times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let _held = listener.accept();
            std::thread::sleep(Duration::from_secs(5));
        });
        let url = Url::parse(&format!("http://{address}/slow.js")).unwrap();
        let error = HttpFetcher::new()
            .fetch(&url, &loopback(), 1024, Duration::from_millis(300))
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
    }
}
