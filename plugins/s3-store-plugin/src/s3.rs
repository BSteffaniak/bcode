//! The few S3 requests that a file store needs, signed with version 4 signatures in the address.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    fmt::Write as _,
    io::{ErrorKind, Write as _},
    path::PathBuf,
    process::{Command, Stdio},
};

/// Services refuse links that live longer than a week.
const LONGEST: u64 = 7 * 24 * 60 * 60;
/// For the requests made here.
const SHORT: u64 = 15 * 60;

/// A bucket and the key to it.
#[derive(Clone, Deserialize, Serialize)]
pub struct Bucket {
    /// Its address without a final slash. Files are below it.
    address: String,
    region: String,
    key_id: String,
    secret: String,
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Bucket({})", self.address)
    }
}

impl Bucket {
    pub fn new(
        address: &str,
        region: Option<String>,
        key_id: String,
        secret: String,
    ) -> Result<Self, String> {
        let address = address.trim().trim_end_matches('/').to_owned();
        let host = host(&address).ok_or(
            "the address must be that of the bucket, such as https://ACCOUNT.r2.cloudflarestorage.com/BUCKET",
        )?;
        let region = region.unwrap_or_else(|| usual_region(host));
        let [key_id, secret] = [key_id, secret].map(|text| text.trim().to_owned());
        let whole =
            |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic());
        if !whole(&key_id) || !whole(&secret) || !whole(&region) {
            return Err("this is not an access key".to_owned());
        }
        Ok(Self {
            address,
            region,
            key_id,
            secret,
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// Whether the key can write, read and delete files.
    pub fn check(&self) -> Result<(), String> {
        let name = "bcode-check";
        self.write(name, name)?;
        let read = self.read(name)?;
        self.delete(&[name.to_owned()])?;
        (read.as_deref() == Some(name))
            .then_some(())
            .ok_or_else(|| "the bucket did not return what was written to it".to_owned())
    }

    pub fn read(&self, name: &str) -> Result<Option<String>, String> {
        let link = self.link("GET", name, SHORT)?;
        match self.request(&format!("url = \"{link}\"\n"))? {
            (200, text) => Ok(Some(text)),
            (404, _) => Ok(None),
            (status, text) => Err(self.refused(status, &text)),
        }
    }

    pub fn write(&self, name: &str, content: &str) -> Result<(), String> {
        let link = self.link("PUT", name, SHORT)?;
        let mut file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        file.write_all(content.as_bytes())
            .map_err(|error| error.to_string())?;
        let path = file.path().display().to_string().replace('\\', "/");
        match self.request(&format!("url = \"{link}\"\nupload-file = \"{path}\"\n"))? {
            (200..=299, _) => Ok(()),
            (status, text) => Err(self.refused(status, &text)),
        }
    }

    pub fn delete(&self, names: &[String]) -> Result<(), String> {
        // One after the other over one connection.
        for names in names.chunks(100) {
            let mut requests = String::new();
            for name in names {
                if !requests.is_empty() {
                    requests
                        .push_str("next\nsilent\nshow-error\nwrite-out = \"\\n%{http_code}\"\n");
                }
                let link = self.link("DELETE", name, SHORT)?;
                let _ = write!(requests, "url = \"{link}\"\nrequest = \"DELETE\"\n");
            }
            let (last, text) = self.request(&requests)?;
            let statuses = text.lines().filter_map(|line| line.parse().ok());
            for status in statuses.chain([last]) {
                if !matches!(status, 200..=299 | 404) {
                    return Err(self.refused(status, &text));
                }
            }
        }
        Ok(())
    }

    fn refused(&self, status: u16, text: &str) -> String {
        // The service explains itself in XML.
        let part = |name: &str| {
            let (_, rest) = text.split_once(&format!("<{name}>"))?;
            Some(rest.split_once('<')?.0)
        };
        let reason = part("Message").or_else(|| part("Code")).unwrap_or("");
        format!("{} answered {status} {reason}", self.address)
            .trim_end()
            .to_owned()
    }

    /// Run `curl`, giving it links where other programs cannot see them.
    fn request(&self, settings: &str) -> Result<(u16, String), String> {
        let mut child = Command::new("curl")
            .args(["-q", "-sS", "--connect-timeout", "20", "--max-time", "120"])
            .args(["-w", "\n%{http_code}", "-K", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("could not run curl: {error}"))?;
        if let Some(mut input) = child.stdin.take() {
            input
                .write_all(settings.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        let output = child
            .wait_with_output()
            .map_err(|error| error.to_string())?;
        let text = String::from_utf8_lossy(&output.stdout);
        let (text, status) = text.rsplit_once('\n').unwrap_or(("", &text));
        match status.trim().parse() {
            Ok(status) if status != 0 => Ok((status, text.to_owned())),
            _ => Err(format!(
                "{} did not answer: {}",
                self.address,
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        }
    }

    /// An address that allows one method on one file until it expires.
    pub fn link(&self, method: &str, name: &str, lifetime_seconds: u64) -> Result<String, String> {
        self.link_at(method, name, lifetime_seconds, Utc::now())
    }

    fn link_at(
        &self,
        method: &str,
        name: &str,
        lifetime_seconds: u64,
        now: DateTime<Utc>,
    ) -> Result<String, String> {
        let plain = !name.is_empty()
            && name
                .split('/')
                .all(|part| !part.is_empty() && !part.starts_with('.'))
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+/".contains(&byte));
        if !plain {
            return Err(format!("{name} cannot be the name of a stored file"));
        }
        let host = host(&self.address).ok_or("the bucket's address is damaged; sign in again")?;
        let after_host = self.address.find(host).unwrap_or_default() + host.len();
        let path = format!(
            "{}/{}",
            &self.address[after_host..],
            name.replace('+', "%2B")
        );
        let (day, time) = (now.format("%Y%m%d"), now.format("%Y%m%dT%H%M%SZ"));
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={time}\
             &X-Amz-Expires={}&X-Amz-SignedHeaders=host",
            encoded(&format!("{}/{scope}", self.key_id)),
            lifetime_seconds.clamp(1, LONGEST),
        );
        let request = format!("{method}\n{path}\n{query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
        let text = format!(
            "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
            hex::encode(Sha256::digest(request))
        );
        let mut key = format!("AWS4{}", self.secret).into_bytes();
        for part in [
            &*day.to_string(),
            &*self.region,
            "s3",
            "aws4_request",
            &*text,
        ] {
            key = hmac(&key, part.as_bytes()).to_vec();
        }
        Ok(format!(
            "{}{path}?{query}&X-Amz-Signature={}",
            &self.address[..after_host],
            hex::encode(key)
        ))
    }
}

/// The host, with its port, of an address that can be used.
fn host(address: &str) -> Option<&str> {
    let rest = address
        .strip_prefix("https://")
        // Such as a MinIO on this computer.
        .or_else(|| address.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let plain = |text: &str, more: &[u8]| {
        text.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || more.contains(&byte))
    };
    (!host.is_empty() && plain(host, b"-.:") && plain(path, b"-_./")).then_some(host)
}

fn usual_region(host: &str) -> String {
    let labels: Vec<_> = host.split('.').collect();
    let named = labels
        .iter()
        .position(|label| *label == "s3")
        .and_then(|at| labels.get(at + 1))
        .filter(|label| label.contains('-'));
    match named {
        Some(region) => (*region).to_owned(),
        None if host.ends_with(".r2.cloudflarestorage.com") => "auto".to_owned(),
        None => "us-east-1".to_owned(),
    }
}

fn encoded(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// HMAC with SHA-256, as in RFC 2104.
fn hmac(key: &[u8], text: &[u8]) -> [u8; 32] {
    let mut block = [0; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x36))
        .chain_update(text)
        .finalize();
    Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn file() -> PathBuf {
    bcode_config::default_config_dir().join("s3-store.json")
}

/// The bucket chosen with `login`.
pub fn saved() -> Result<Option<Bucket>, String> {
    let path = file();
    match std::fs::read(&path) {
        Ok(text) => serde_json::from_slice(&text)
            .map(Some)
            .map_err(|_| format!("{} is damaged; sign in again", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

pub fn save(bucket: &Bucket) -> Result<(), String> {
    let path = file();
    let write = || {
        let directory = path.parent().ok_or(ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(directory)?;
        // Only the owner can read a named temporary file, also once it has its final name.
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&serde_json::to_vec(bucket)?)?;
        file.persist(&path)?;
        Ok::<_, std::io::Error>(())
    };
    write().map_err(|error| format!("could not write {}: {error}", path.display()))
}

pub fn forget() -> Result<(), String> {
    match std::fs::remove_file(file()) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket(address: &str) -> Result<Bucket, String> {
        Bucket::new(address, None, " id ".into(), "secret\n".into())
    }

    #[test]
    fn links_are_signed_as_amazon_documents_it() {
        let bucket = Bucket::new(
            "https://examplebucket.s3.amazonaws.com",
            None,
            "AKIAIOSFODNN7EXAMPLE".into(),
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        )
        .expect("bucket");
        let now = DateTime::from_timestamp(1_369_353_600, 0).expect("time");
        let link = bucket.link_at("GET", "test.txt", 86400, now).expect("link");
        assert_eq!(
            link,
            "https://examplebucket.s3.amazonaws.com/test.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=\
             aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn a_bucket_can_be_part_of_the_host_or_the_path() {
        for (address, start, region) in [
            (
                "https://a.r2.cloudflarestorage.com/box/",
                "https://a.r2.cloudflarestorage.com/box/x?",
                "auto",
            ),
            (
                "https://box.s3.eu-west-1.amazonaws.com",
                "https://box.s3.eu-west-1.amazonaws.com/x?",
                "eu-west-1",
            ),
            (
                "http://localhost:9000/box",
                "http://localhost:9000/box/x?",
                "us-east-1",
            ),
        ] {
            let bucket = bucket(address).expect("bucket");
            assert!(
                bucket.link("GET", "x", 1).expect("link").starts_with(start),
                "{address}"
            );
            assert_eq!(bucket.region, region, "{address}");
            assert!(!format!("{bucket:?}").contains("secret"));
        }
        for address in [
            "",
            "box",
            "ftp://host/box",
            "https:///box",
            "https://host/a\"b",
            "https://me@host/box",
        ] {
            assert!(bucket(address).is_err(), "{address}");
        }
    }

    #[test]
    fn names_stay_inside_the_bucket() {
        let bucket = bucket("https://host/box").expect("bucket");
        for name in ["", "/a", "a//b", "../a", "a/../b", "a b", "a?b", "a\"b"] {
            assert!(bucket.link("GET", name, 1).is_err(), "{name}");
        }
        assert!(
            bucket
                .link("GET", "a+b/1", 1)
                .expect("link")
                .contains("/box/a%2Bb/1?")
        );
    }
}
