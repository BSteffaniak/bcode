//! Downloads from a local HTTP server, and the processes and libraries that recognize text.

use super::*;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;

fn host() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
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

fn response(status: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn download(url: &str, max_bytes: u64, timeout_ms: u64) -> Result<Vec<u8>, String> {
    let directory = ocr_scratch_directory().expect("directory");
    let limits = download::Limits {
        max_bytes,
        timeout_ms,
    };
    host()
        .block_on(download::download(url, directory.path(), limits))
        .map(|path| std::fs::read(path).expect("downloaded file"))
        .map_err(|error| error.to_string())
}

#[test]
fn a_long_signed_url_is_downloaded() {
    let server = serve(response("200 OK", b"image"));
    let url = format!("{server}/image.png?signature={}", "a%2F".repeat(1000));
    assert_eq!(download(&url, 100, 20_000).expect("image"), b"image");
}

#[test]
fn a_failed_download_says_why_without_the_url() {
    let server = serve(response("404 Not Found", b"gone"));
    let error = download(&format!("{server}/?token=secret"), 100, 20_000).expect_err("missing");
    assert!(error.contains("404"), "{error}");
    assert!(!error.contains("secret"), "{error}");

    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nimage\r\n0\r\n\r\n";
    for answer in [response("200 OK", b"image"), chunked.to_vec()] {
        let error = download(&serve(answer), 4, 20_000).expect_err("too large");
        assert!(error.contains("download limit of 4 bytes"), "{error}");
    }

    let error = download(&serve(Vec::new()), 100, 200).expect_err("slow");
    assert!(error.contains("timed out after 200 ms"), "{error}");
}

/// The word `TEST` as a PNG, stored under a name without an extension.
#[cfg(all(
    feature = "system-tesseract",
    not(feature = "_bundled-tesseract-runtime")
))]
fn word_image(directory: &Path) -> PathBuf {
    const SCALE: u32 = 8;
    let glyphs = [
        [
            "11111", "00100", "00100", "00100", "00100", "00100", "00100",
        ],
        [
            "11111", "10000", "10000", "11110", "10000", "10000", "11111",
        ],
        [
            "11111", "10000", "10000", "11111", "00001", "00001", "11111",
        ],
        [
            "11111", "00100", "00100", "00100", "00100", "00100", "00100",
        ],
    ];
    let image = image::GrayImage::from_fn(33 * SCALE, 13 * SCALE, |x, y| {
        let (column, row) = ((x / SCALE).wrapping_sub(3), (y / SCALE).wrapping_sub(3));
        let dark = usize::try_from(column / 7)
            .ok()
            .and_then(|index| glyphs.get(index))
            .and_then(|glyph| glyph.get(usize::try_from(row).ok()?))
            .and_then(|line| line.as_bytes().get(usize::try_from(column % 7).ok()?))
            == Some(&b'1');
        image::Luma([if dark { 0 } else { 255 }])
    });
    let path = directory.join("source");
    image
        .save_with_format(&path, image::ImageFormat::Png)
        .expect("image");
    path
}

#[cfg(all(
    feature = "system-tesseract",
    not(feature = "_bundled-tesseract-runtime")
))]
#[test]
fn the_system_library_is_the_default_engine_and_recognizes_text() {
    let status = status_response().extract;
    assert_eq!(status.default_engine, "tesseract");
    let engine = &status.engines[0];
    assert_eq!(engine.name, "tesseract");
    assert!(engine.available, "{engine:?}");

    let directory = tempfile::tempdir().expect("directory");
    let request = serde_json::from_value(json!({
        "path": word_image(directory.path()),
        "options": { "psm": 7 }
    }))
    .expect("request");
    let result = host()
        .block_on(extract_async(request, PathBuf::from("."), None))
        .expect("text");
    assert_eq!(result.engine, "tesseract");
    assert!(result.text.contains("TEST"), "{result:?}");
}

#[cfg(unix)]
mod processes {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Instant;

    /// A program that records its process in `program.pid` and then sleeps.
    fn sleeping_program(directory: &Path) -> PathBuf {
        let path = directory.join("program");
        // Written by a child: a file this process holds open for writing, or that a concurrent
        // fork inherited, cannot be executed.
        let status = std::process::Command::new("sh")
            .args(["-c", "printf '%s' \"$1\" > \"$2\"", "sh"])
            .arg("#!/bin/sh\necho $$ > \"$0.new\"\nmv \"$0.new\" \"$0.pid\"\nexec sleep 600\n")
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
            let state = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .expect("ps")
                .stdout;
            let state = String::from_utf8_lossy(&state);
            let state = state.trim();
            (state.is_empty() || state.starts_with('Z')).then_some(())
        });
    }

    async fn recognize(program: PathBuf, timeout_ms: u64) -> Result<String, OcrError> {
        let image = Path::new("image.png");
        run_tesseract_cli(program.as_os_str(), image, "eng", None, timeout_ms).await
    }

    #[test]
    fn tesseract_ends_at_the_time_limit() {
        let directory = tempfile::tempdir().expect("directory");
        let program = sleeping_program(directory.path());
        let plugin = OcrPlugin::default();
        let work = plugin
            .runtime
            .get()
            .expect("runtime")
            .execute(recognize(program.clone(), 5_000));
        assert!(matches!(
            host().block_on(work),
            Ok(Err(OcrError::Timeout(5_000)))
        ));
        assert_ends(&started(&program));
    }

    #[test]
    fn tesseract_ends_when_the_call_is_cancelled() {
        let directory = tempfile::tempdir().expect("directory");
        let program = sleeping_program(directory.path());
        let plugin = OcrPlugin::default();
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let pid = std::thread::scope(|scope| {
            let canceller = scope.spawn(|| {
                let pid = started(&program);
                cancellation.cancel();
                pid
            });
            let work = plugin
                .runtime
                .get()
                .expect("runtime")
                .execute(recognize(program.clone(), 600_000));
            let outcome = host().block_on(until_cancelled(&cancellation, work));
            assert!(outcome.is_none());
            canceller.join().expect("canceller")
        });
        assert_ends(&pid);
    }
}
