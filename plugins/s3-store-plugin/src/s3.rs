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
        let [region, key_id, secret] = [region, key_id, secret].map(|text| text.trim().to_owned());
        let whole =
            |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic());
        if !whole(&region) {
            return Err(
                "the region must be the service's name for it, such as eu-west-1".to_owned(),
            );
        }
        if !whole(&key_id) || !whole(&secret) {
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

    /// Whether the key can write, read and delete files, and tell which ones are missing.
    pub fn check(&self) -> Result<(), String> {
        let name = "bcode-check";
        self.write(name, name)?;
        let read = self.read(name);
        self.delete(&[name.to_owned()])?;
        if read?.as_deref() != Some(name) {
            return Err("the bucket did not return what was written to it".to_owned());
        }
        // Without the right to list the bucket, Amazon refuses to say that a file is missing.
        match self.read(name) {
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err("the bucket still has a file that was deleted from it".to_owned()),
            Err(error) => Err(format!(
                "the key cannot tell which files are missing. On Amazon S3 it needs to list the \
                 bucket (s3:ListBucket): {error}"
            )),
        }
    }

    pub fn read(&self, name: &str) -> Result<Option<String>, String> {
        self.get(name).map(|file| file.map(|(body, _)| body))
    }

    pub fn read_versioned(&self, name: &str) -> Result<Option<(String, String)>, String> {
        let Some((body, headers)) = self.get(name)? else {
            return Ok(None);
        };
        let version = etag(&headers)
            .ok_or_else(|| format!("{} did not return a strong ETag for {name}", self.address))?;
        Ok(Some((body, version.to_owned())))
    }

    fn get(&self, name: &str) -> Result<Option<(String, String)>, String> {
        let link = self.link("GET", name, SHORT)?;
        let answer = self.request(&format!("url = \"{link}\"\n"))?;
        match answer.status {
            200 if !is_whole(&answer.headers, answer.body.len()) => {
                Err(format!("{} sent only a part of {name}", self.address))
            }
            200 => String::from_utf8(answer.body)
                .map(|body| (body, answer.headers))
                .map(Some)
                .map_err(|_| format!("{name} in {} is damaged", self.address)),
            404 => Ok(None),
            status => Err(self.refused(status, &answer.text())),
        }
    }

    pub fn write(&self, name: &str, content: &str) -> Result<(), String> {
        self.put(name, content, None).map(drop)
    }

    pub fn compare_write(
        &self,
        name: &str,
        expected: Option<&str>,
        content: &str,
    ) -> Result<bool, String> {
        let condition = match expected {
            None => ("if-none-match", "*"),
            Some(tag) if strong_tag(tag) => ("if-match", tag),
            Some(_) => return Err("invalid S3 ETag".to_owned()),
        };
        self.put(name, content, Some(condition))
    }

    fn put(
        &self,
        name: &str,
        content: &str,
        condition: Option<(&str, &str)>,
    ) -> Result<bool, String> {
        let link = self.link_at("PUT", name, SHORT, Utc::now(), condition)?;
        let mut file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        file.write_all(content.as_bytes())
            .map_err(|error| error.to_string())?;
        let path = file.path().display().to_string().replace('\\', "/");
        let mut settings = format!("url = \"{link}\"\nupload-file = \"{path}\"\n");
        if let Some((key, value)) = condition {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(settings, "header = \"{key}: {escaped}\"");
        }
        let answer = self.request(&settings)?;
        match answer.status {
            200..=299 => Ok(true),
            409 | 412 if condition.is_some() => Ok(false),
            404 if matches!(condition, Some(("if-match", _)))
                && answer.text().contains("<Code>NoSuchKey</Code>") =>
            {
                Ok(false)
            }
            status => Err(self.refused(status, &answer.text())),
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
            let answer = self.request(&requests)?;
            let (last, text) = (answer.status, answer.text());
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
    /// An answer that arrived only in part is an error, unless it is a refusal anyway.
    fn request(&self, settings: &str) -> Result<Answer, String> {
        let headers = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        let mut child = Command::new("curl")
            .args(["-q", "-sS", "--connect-timeout", "20", "--max-time", "120"])
            .args(["-w", "\n%{http_code}", "-K", "-", "-D"])
            .arg(headers.path())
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
        let mut body = output.stdout;
        // The status is on a line of its own after the body.
        let end = body.iter().rposition(|byte| *byte == b'\n').unwrap_or(0);
        let status = String::from_utf8_lossy(&body.split_off(end))
            .trim()
            .parse()
            .unwrap_or(0);
        let refused = status >= 400 && status != 404;
        if output.status.success() && status != 0 || refused {
            let headers = std::fs::read(headers.path()).map_err(|error| error.to_string())?;
            return Ok(Answer {
                status,
                headers: String::from_utf8_lossy(&headers).into_owned(),
                body,
            });
        }
        let problem = if status == 0 {
            "did not answer"
        } else {
            "did not finish its answer"
        };
        Err(format!(
            "{} {problem}: {}",
            self.address,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    /// An address that allows one method on one file until it expires.
    pub fn link(&self, method: &str, name: &str, lifetime_seconds: u64) -> Result<String, String> {
        self.link_at(method, name, lifetime_seconds, Utc::now(), None)
    }

    fn link_at(
        &self,
        method: &str,
        name: &str,
        lifetime_seconds: u64,
        now: DateTime<Utc>,
        condition: Option<(&str, &str)>,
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
        // Bind the precondition to the signature: dropping it must invalidate the PUT.
        let mut signed = "host".to_owned();
        let mut headers = format!("host:{host}\n");
        if let Some((key, value)) = condition {
            let _ = write!(signed, ";{key}");
            let _ = writeln!(headers, "{key}:{value}");
        }
        let query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={time}\
             &X-Amz-Expires={}&X-Amz-SignedHeaders={}",
            encoded(&format!("{}/{scope}", self.key_id)),
            lifetime_seconds.clamp(1, LONGEST),
            encoded(&signed),
        );
        let request = format!("{method}\n{path}\n{query}\n{headers}\n{signed}\nUNSIGNED-PAYLOAD");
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

/// What a service answered. The headers are those of the first request.
struct Answer {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Answer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Accept exactly one quoted strong validator, never a wildcard or a list.
fn strong_tag(tag: &str) -> bool {
    tag.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .is_some_and(|s| {
            s.bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b'"')
        })
}

fn etag(headers: &str) -> Option<&str> {
    let mut tags = headers
        .lines()
        .rev()
        .take_while(|line| !line.starts_with("HTTP/"))
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("etag"));
    let tag = tags.next()?.1.trim();
    (tags.next().is_none() && strong_tag(tag)).then_some(tag)
}

/// Whether a body of this length is all that the headers announce. One whose end cannot be told
/// from a broken connection is not.
fn is_whole(headers: &str, length: usize) -> bool {
    let mut announced = None;
    let mut has_end = false;
    for line in headers.lines() {
        if line.starts_with("HTTP/") {
            // Those before it were a proxy's. From version 2 on, every answer marks its end.
            announced = None;
            has_end = !line.starts_with("HTTP/1");
        } else if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                announced = value.trim().parse().ok();
            }
            has_end |= name.eq_ignore_ascii_case("transfer-encoding");
        }
    }
    announced.map_or(has_end, |announced: usize| announced == length)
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
    let labels: Vec<_> = host
        .split('.')
        .filter(|label| *label != "dualstack")
        .collect();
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
        bcode_confined_fs::create_private_dir_all(directory)?;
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
        let link = bucket
            .link_at("GET", "test.txt", 86400, now, None)
            .expect("link");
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
                "https://box.s3.dualstack.eu-west-1.amazonaws.com",
                "https://box.s3.dualstack.eu-west-1.amazonaws.com/x?",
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
    fn a_wrong_region_is_not_blamed_on_the_key() {
        let new = |region: &str, key_id: &str| {
            let address = "https://box.s3.amazonaws.com";
            Bucket::new(address, Some(region.into()), key_id.into(), "secret".into())
        };
        for region in ["", " ", "eu west 1"] {
            let error = new(region, "id").expect_err("region");
            assert!(error.contains("region"), "{error}");
        }
        let error = new("eu-west-1", "").expect_err("key");
        assert!(error.contains("access key"), "{error}");
        assert_eq!(
            new(" eu-west-1\n", "id").expect("bucket").region,
            "eu-west-1"
        );
    }

    /// A service on this computer that gives each request to `answer`, one connection at a time.
    fn serve(mut answer: impl FnMut(&str) -> String + Send + 'static) -> Bucket {
        use std::io::Read as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                let mut connection = connection.expect("connection");
                let mut request = Vec::new();
                let mut part = [0; 4096];
                loop {
                    let text = String::from_utf8_lossy(&request).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("Content-Length: "))
                            .map_or(0, |length| length.parse().expect("length"));
                        if body.len() >= length {
                            break;
                        }
                    }
                    let count = connection.read(&mut part).expect("request");
                    request.extend_from_slice(&part[..count]);
                }
                let answer = answer(&String::from_utf8_lossy(&request));
                connection.write_all(answer.as_bytes()).expect("answer");
                // The connection is cut here, whatever the answer announced.
            }
        });
        bucket(&format!("http://{address}/box")).expect("bucket")
    }

    #[test]
    fn versions_come_from_the_final_get_and_condition_the_signed_put() {
        let bucket = serve(|request| {
            let request = request.to_ascii_lowercase();
            let status = if request.starts_with("get ") {
                return "HTTP/1.1 200 OK\r\neTag: \"ABC-2\"\r\nContent-Length: 3\r\n\r\nold"
                    .to_owned();
            } else if request.contains("\r\nif-none-match: *\r\n")
                && request.contains("signedheaders=host%3bif-none-match")
            {
                "412 Precondition Failed"
            } else if request.contains("\r\nif-match: \"abc-2\"\r\n")
                && request.contains("signedheaders=host%3bif-match")
                && request.ends_with("\r\n\r\nnew")
            {
                "200 OK"
            } else {
                "400 Bad Request"
            };
            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n")
        });
        let (body, version) = bucket.read_versioned("index").expect("GET").expect("file");
        assert_eq!(body, "old");
        assert_eq!(version, "\"ABC-2\"");
        assert_eq!(bucket.compare_write("index", None, "new"), Ok(false));
        assert_eq!(
            bucket.compare_write("index", Some(&version), "new"),
            Ok(true)
        );
        assert_eq!(
            etag("HTTP/1.1 100 Continue\r\nETag: \"proxy\"\r\n\r\nHTTP/2 200\r\n"),
            None
        );
    }

    #[test]
    fn unsafe_or_missing_validators_and_service_failures_are_not_conflicts() {
        let response =
            |status| serve(move |_| format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n"));
        let bucket = response("200 OK");
        assert!(bucket.read_versioned("index").is_err());
        for bad in ["*", "W/\"weak\"", "\"a\",\"b\"", "\"a\r\nb\""] {
            assert!(bucket.compare_write("index", Some(bad), "new").is_err());
        }
        assert_eq!(response("404 Not Found").read_versioned("index"), Ok(None));
        assert_eq!(
            response("409 Conflict").compare_write("index", None, "new"),
            Ok(false)
        );
        assert!(
            response("403 Forbidden")
                .compare_write("index", None, "new")
                .is_err()
        );
    }

    #[test]
    fn a_transfer_that_breaks_is_no_file() {
        let read = |answer: &'static str| serve(move |_| answer.to_owned()).read("state");
        let whole = "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nall\nof 1";
        assert_eq!(read(whole), Ok(Some("all\nof 1".to_owned())));
        let parts = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nall\r\n0\r\n\r\n";
        assert_eq!(read(parts), Ok(Some("all".to_owned())));
        let missing = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(read(missing), Ok(None));
        for cut in [
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nthe first pa",
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nall\r\n",
            // Nothing tells whether this is all.
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nperhaps all",
            "HTTP/1.1 404 Not Found\r\nContent-Length: 100\r\n\r\nno",
            "",
        ] {
            assert!(read(cut).is_err(), "{cut}");
        }
        let refused = "HTTP/1.1 403 Forbidden\r\nContent-Length: 100\r\n\r\n<Code>Denied</Code>";
        assert!(read(refused).expect_err("refused").ends_with("403 Denied"));
    }

    #[test]
    fn a_key_has_to_tell_which_files_are_missing() {
        let keeps = |missing: &'static str| {
            let mut file: Option<String> = None;
            serve(move |request| {
                let (head, body) = request.split_once("\r\n\r\n").expect("request");
                let (status, body) = match head.split(' ').next() {
                    Some("PUT") => {
                        file = Some(body.to_owned());
                        ("200 OK", String::new())
                    }
                    Some("DELETE") => {
                        file = None;
                        ("200 OK", String::new())
                    }
                    _ => file
                        .clone()
                        .map_or_else(|| (missing, String::new()), |file| ("200 OK", file)),
                };
                format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            })
        };
        assert_eq!(keeps("404 Not Found").check(), Ok(()));
        let error = keeps("403 Forbidden").check().expect_err("cannot list");
        assert!(error.contains("s3:ListBucket"), "{error}");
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
