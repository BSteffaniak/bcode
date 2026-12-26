//! Extraction from a local HTTP server and small handmade files.

use super::*;
use crate::extract::{ExtractorError, parse_native, run_native, run_pdftotext, select_extraction};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;

const LIMIT_MS: u64 = 20_000;

/// A one-page PDF. `font` is its font object.
fn pdf_with_font(text: &str, font: &str) -> Vec<u8> {
    let content = format!("BT /F1 12 Tf 20 100 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 200] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        font.to_owned(),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let xref = pdf.len();
    pdf.push_str("xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    pdf.into_bytes()
}

fn pdf(text: &str) -> Vec<u8> {
    pdf_with_font(
        text,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    )
}

/// Answer one request with `response`, then keep the connection open until the client closes it.
fn serve(response: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("client");
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        while !request.windows(4).any(|end| end == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
                _ => return,
            }
        }
        let _ = stream.write_all(&response);
        while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
    });
    format!("http://{address}")
}

fn response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn extract(arguments: serde_json::Value) -> Result<ExtractResponse, String> {
    let request = serde_json::from_value(arguments).expect("request");
    host().block_on(extract_document(request))
}

fn host() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn a_pdf_without_a_name_is_read_by_its_content() {
    for content_type in ["application/pdf", "application/octet-stream", "text/plain"] {
        let server = serve(response("200 OK", content_type, &pdf("Hello nameless")));
        let result = extract(json!({ "url": format!("{server}/download?id=7") })).expect("text");
        assert!(result.text.contains("Hello nameless"), "{result:?}");
        assert!(!result.truncated);
        assert_eq!(result.text_bytes, result.text.len());
        assert_eq!(result.full_text_bytes, result.text.len());
    }
}

#[test]
fn a_local_pdf_without_a_name_is_read_by_its_content() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("report");
    std::fs::write(&path, pdf("Hello local")).expect("fixture");
    let result = extract_document_path(&path).expect("text");
    assert!(result.text.contains("Hello local"), "{result:?}");
}

#[test]
fn another_type_is_refused_even_when_named_pdf() {
    let server = serve(response(
        "200 OK",
        "text/html; charset=utf-8",
        b"<p>Log in</p>",
    ));
    let error = extract(json!({ "url": format!("{server}/report.pdf") })).expect_err("a web page");
    assert!(error.contains("text/html"), "{error}");
}

#[test]
fn a_missing_file_reports_the_http_status_without_the_url() {
    let server = serve(response("404 Not Found", "application/pdf", &pdf("No")));
    let error =
        extract(json!({ "url": format!("{server}/a.pdf?token=secret") })).expect_err("missing");
    assert!(error.contains("404"), "{error}");
    assert!(!error.contains("secret"), "{error}");
}

#[test]
fn a_file_over_the_download_limit_is_refused() {
    let body = pdf("Too large");
    // Without a declared length the limit applies while reading.
    let mut undeclared = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    undeclared.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
    undeclared.extend_from_slice(&body);
    undeclared.extend_from_slice(b"\r\n0\r\n\r\n");
    for answer in [response("200 OK", "application/pdf", &body), undeclared] {
        let server = serve(answer);
        let error = extract(json!({ "url": server, "max_download_bytes": 100 }))
            .expect_err("a file over the limit");
        assert!(error.contains("download limit of 100 bytes"), "{error}");
    }
}

#[test]
fn the_text_limit_does_not_cut_the_file() {
    let server = serve(response("200 OK", "application/pdf", &pdf("Hello limited")));
    let result = extract(json!({ "url": server, "max_bytes": 7 })).expect("text");
    assert!(result.truncated);
    assert_eq!(result.text.len(), 7);
    assert_eq!(result.text_bytes, 7);
    assert!(result.full_text_bytes >= "Hello limited".len());
}

#[test]
fn a_slow_server_ends_at_the_time_limit() {
    // The body never comes.
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 900\r\n\r\n".to_vec();
    for answer in [Vec::new(), head] {
        let server = serve(answer);
        let error = extract(json!({ "url": server, "timeout_ms": 200 })).expect_err("slow");
        assert!(error.contains("download timed out after 200 ms"), "{error}");
    }
}

#[test]
fn a_long_url_is_downloaded() {
    let server = serve(response("200 OK", "application/pdf", &pdf("Hello signed")));
    let url = format!("{server}/report.pdf?signature={}", "a%2F".repeat(1000));
    let result = extract(json!({ "url": url })).expect("text");
    assert!(result.text.contains("Hello signed"), "{result:?}");
}

#[test]
fn a_broken_file_names_every_extractor() {
    let server = serve(response("200 OK", "application/pdf", b"%PDF-1.4\nbroken"));
    let error = extract(json!({ "url": server })).expect_err("broken");
    assert!(error.contains("native: "), "{error}");
    assert!(error.contains("pdftotext: "), "{error}");
}

#[test]
fn a_failing_extractor_leaves_the_text_of_the_other() {
    let failure = || ExtractorError::Parse("bad table".to_owned());
    let kept = select_extraction(Ok("native text".to_owned()), Err(failure())).expect("native");
    assert_eq!(
        (kept.text.as_str(), kept.extractor),
        ("native text", "native")
    );
    assert_eq!(kept.fallback_used.as_deref(), Some("pdftotext_failed"));

    let kept = select_extraction(Err(failure()), Ok("layout text".to_owned())).expect("layout");
    assert_eq!(
        (kept.text.as_str(), kept.extractor),
        ("layout text", "pdftotext")
    );

    let error = select_extraction(Err(ExtractorError::Panicked), Err(failure()))
        .expect_err("both failed")
        .to_string();
    assert!(error.contains("native: crashed"), "{error}");
    assert!(error.contains("pdftotext: bad table"), "{error}");
}

#[test]
fn a_panic_of_the_native_extractor_is_a_failure() {
    // The built-in extractor panics on this composite font without descendants.
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("panics.pdf");
    let document = pdf_with_font("Hello", "<< /Type /Font /Subtype /Type0 /BaseFont /X >>");
    std::fs::write(&path, document).expect("fixture");
    let outcome = host().block_on(run_native(path, parse_native, LIMIT_MS));
    assert!(
        matches!(outcome, Err(ExtractorError::Panicked)),
        "{outcome:?}"
    );
}

#[test]
fn a_slow_native_extractor_ends_at_the_time_limit() {
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    let parse = move |_: &Path| {
        let _ = finished.recv();
        Ok(String::new())
    };
    let host = host();
    let outcome = host.block_on(run_native(PathBuf::new(), parse, 50));
    assert!(matches!(outcome, Err(ExtractorError::Timeout(50))));
    drop(finish);
}

#[test]
fn a_blocked_native_extractor_does_not_hold_a_synchronous_caller() {
    let (finish, blocked) = std::sync::mpsc::channel::<()>();
    let (returned, outcome) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let parse = move |_: &Path| {
            let _ = blocked.recv();
            Ok(String::new())
        };
        let _ = returned.send(run_to_completion(run_native(PathBuf::new(), parse, 50)));
    });
    // The parser is still blocked while the caller gets its answer.
    let outcome = outcome
        .recv_timeout(Duration::from_secs(30))
        .expect("the caller waits for the blocked parser");
    assert!(matches!(outcome, Ok(Err(ExtractorError::Timeout(50)))));
    drop(finish);
}

#[test]
fn a_local_path_can_be_extracted_within_another_runtime() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("report.pdf");
    std::fs::write(&path, pdf("Hello nested")).expect("fixture");
    let result = host().block_on(async { extract_document_path(&path) });
    assert!(result.expect("text").text.contains("Hello nested"));
}

#[cfg(unix)]
mod processes {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Instant;

    /// A program that runs `script`, whose `$0.pid` holds its process.
    fn program(directory: &Path, script: &str) -> PathBuf {
        let path = directory.join("program");
        // Written by a child: a file this process holds open for writing, or that a concurrent
        // fork inherited, cannot be executed.
        let status = Command::new("sh")
            .args(["-c", "printf '%s' \"$1\" > \"$2\"", "sh"])
            .arg(format!(
                "#!/bin/sh\necho $$ > \"$0.new\"\nmv \"$0.new\" \"$0.pid\"\n{script}\n"
            ))
            .arg(&path)
            .status()
            .expect("shell");
        assert!(status.success());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
        path
    }

    fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(found) = probe() {
                return found;
            }
            assert!(Instant::now() < deadline, "waited too long");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn started(program: &Path) -> String {
        let pid = program.with_extension("pid");
        wait_for(|| std::fs::read_to_string(&pid).ok())
    }

    /// A killed process counts as ended before its parent, this process, has reaped it.
    fn assert_ends(pid: &str) {
        wait_for(|| {
            let state = Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .expect("ps")
                .stdout;
            let state = String::from_utf8_lossy(&state);
            let state = state.trim();
            (state.is_empty() || state.starts_with('Z')).then_some(())
        });
    }

    #[test]
    fn native_text_survives_a_failing_pdftotext() {
        let directory = tempfile::tempdir().expect("directory");
        let program = program(directory.path(), "echo no license >&2\nexit 3");
        let document = directory.path().join("report.pdf");
        std::fs::write(&document, pdf("Hello survivor")).expect("fixture");
        let text_path = directory.path().join("text");
        let kept = host()
            .block_on(extract::extract_pdf_text(
                &document,
                &text_path,
                program.as_os_str(),
                LIMIT_MS,
            ))
            .expect("native text");
        assert!(kept.text.contains("Hello survivor"));
        assert_eq!(kept.fallback_used.as_deref(), Some("pdftotext_failed"));

        std::fs::write(&document, "%PDF-broken").expect("fixture");
        let error = host()
            .block_on(extract::extract_pdf_text(
                &document,
                &text_path,
                program.as_os_str(),
                LIMIT_MS,
            ))
            .expect_err("both failed")
            .to_string();
        assert!(error.contains("no license"), "{error}");
    }

    #[test]
    fn pdftotext_ends_at_the_time_limit() {
        let directory = tempfile::tempdir().expect("directory");
        let program = program(directory.path(), "exec sleep 600");
        let plugin = DocumentPlugin::default();
        let run = {
            let (program, text) = (program.clone(), directory.path().join("text"));
            async move { run_pdftotext(program.as_os_str(), Path::new("in"), &text, 5_000).await }
        };
        let outcome = host().block_on(plugin.runtime.get().expect("runtime").execute(run));
        assert!(matches!(outcome, Ok(Err(ExtractorError::Timeout(5_000)))));
        assert_ends(&started(&program));
    }

    #[test]
    fn pdftotext_ends_when_the_call_is_cancelled() {
        let directory = tempfile::tempdir().expect("directory");
        let program = program(directory.path(), "exec sleep 600");
        let plugin = DocumentPlugin::default();
        let run = {
            let (program, text) = (program.clone(), directory.path().join("text"));
            async move { run_pdftotext(program.as_os_str(), Path::new("in"), &text, 600_000).await }
        };
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let pid = std::thread::scope(|scope| {
            let canceller = scope.spawn(|| {
                let pid = started(&program);
                cancellation.cancel();
                pid
            });
            let work = plugin.runtime.get().expect("runtime").execute(run);
            let outcome = host().block_on(until_cancelled(&cancellation, work));
            assert!(outcome.is_none());
            canceller.join().expect("canceller")
        });
        assert_ends(&pid);
    }
}
