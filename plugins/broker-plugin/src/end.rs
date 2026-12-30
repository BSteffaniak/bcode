//! The broker's port on a machine that cannot reach the broker by itself.
//!
//! The [keeper](crate::keeper) runs `at attach` there, which hands its input and output to a process
//! that stays: that holds the port while the computer with the keeper is away, so that work waits
//! instead of failing.
use crate::link::{self, Current};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, UnixListener, UnixStream},
    sync::{mpsc, watch},
};

/// How long the port is held without a link. A weekend asleep is shorter, and tools gave up before.
const AWAY_LIMIT: Duration = Duration::from_hours(3 * 24);
/// Longer than any start takes. It is over as soon as the socket is there.
const START_LIMIT: Duration = Duration::from_secs(15);
const OK: &str = "ok";

fn socket(directory: &Path) -> PathBuf {
    directory.join("link.sock")
}

/// What both sides have to agree on: one of another Bcode or for another port is replaced.
fn greeting(port: u16) -> String {
    format!("link {} {port}", env!("CARGO_PKG_VERSION"))
}

/// Hand this process's input and output to the one that holds the port, and start that if needed.
///
/// # Errors
/// The port is taken, or that process does not start.
pub async fn attach(directory: &Path, port: u16) -> Result<(), String> {
    bcode_confined_fs::create_private_dir_all(directory).map_err(|error| error.to_string())?;
    let deadline = tokio::time::Instant::now() + START_LIMIT;
    let mut started: Option<tokio::process::Child> = None;
    let stream = loop {
        if let Some(stream) = greet(directory, port).await {
            break stream;
        }
        if let Some(child) = &mut started
            && let Ok(Some(_)) = child.try_wait()
        {
            return Err(format!(
                "the port {port} on this machine could not be used; another program may have it"
            ));
        }
        if tokio::time::Instant::now() > deadline {
            return Err("the process that holds the broker's port did not start".to_owned());
        }
        if started.is_none() {
            started = Some(start(directory, port)?);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let (mut read, mut write) = stream.into_split();
    let mut output = tokio::io::stdout();
    let begun = format!("\n{}\n", crate::at::MARK);
    output
        .write_all(begun.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    output.flush().await.map_err(|error| error.to_string())?;
    let mut input = crate::at::piped_input();
    // Either one ending ends the link.
    tokio::select! {
        ended = tokio::io::copy(&mut input, &mut write) => ended,
        ended = pass(&mut read, &mut output) => ended,
    }
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Copy without holding anything back.
async fn pass(
    from: &mut (impl tokio::io::AsyncRead + Unpin),
    to: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> std::io::Result<u64> {
    use tokio::io::AsyncReadExt as _;
    let mut part = vec![0; 32 * 1024];
    let mut all = 0;
    loop {
        let length = from.read(&mut part).await?;
        if length == 0 {
            return Ok(all);
        }
        to.write_all(&part[..length]).await?;
        to.flush().await?;
        all += length as u64;
    }
}

/// The process that holds the port, when it is there and fits.
async fn greet(directory: &Path, port: u16) -> Option<UnixStream> {
    let mut stream = UnixStream::connect(socket(directory)).await.ok()?;
    let greeting = format!("{}\n", greeting(port));
    stream.write_all(greeting.as_bytes()).await.ok()?;
    // Byte by byte, as what follows belongs to the link.
    let mut answer = String::new();
    loop {
        use tokio::io::AsyncReadExt as _;
        match stream.read_u8().await.ok()? {
            b'\n' => break,
            byte => answer.push(char::from(byte)),
        }
    }
    (answer == OK).then_some(stream)
}

fn start(directory: &Path, port: u16) -> Result<tokio::process::Child, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    tokio::process::Command::new(program)
        .args(["broker", "at", "end", "--port", &port.to_string()])
        .arg("--directory")
        .arg(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // It outlives this connection.
        .process_group(0)
        .spawn()
        .map_err(|error| error.to_string())
}

/// Hold the port until another takes over.
///
/// # Errors
/// The port or the socket cannot be used, such as when another process holds them.
pub async fn end(directory: &Path, port: u16) -> Result<(), String> {
    bcode_confined_fs::create_private_dir_all(directory).map_err(|error| error.to_string())?;
    // Whoever has the port is the one; only then the socket of an earlier one is of no use.
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| error.to_string())?;
    let path = socket(directory);
    let _ = std::fs::remove_file(&path);
    let socket = UnixListener::bind(&path).map_err(|error| error.to_string())?;
    let (current, link) = watch::channel::<Current>(None);
    tokio::spawn(link::hold(listener, link));
    let current = std::sync::Arc::new(current);
    let (replaced, mut over) = mpsc::channel::<()>(1);
    let mut away_since = tokio::time::Instant::now();
    loop {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_mins(1)) => {
                if current.borrow().is_some() {
                    away_since = tokio::time::Instant::now();
                } else if away_since.elapsed() > AWAY_LIMIT {
                    let _ = std::fs::remove_file(&path);
                    return Ok(());
                }
            }
            accepted = socket.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let (current, replaced) = (current.clone(), replaced.clone());
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut said = String::new();
                    if stream.read_line(&mut said).await.is_err() {
                        return;
                    }
                    if said.trim_end() != greeting(port) {
                        let _ = replaced.send(()).await;
                        return;
                    }
                    if stream.write_all(format!("{OK}\n").as_bytes()).await.is_ok() {
                        let _ = link::offer(stream, &current).await;
                    }
                });
            }
            _ = over.recv() => {
                let _ = std::fs::remove_file(&path);
                return Ok(());
            }
        }
    }
}

/// Have the process that holds the port give it up, if there is one.
pub async fn leave(directory: &Path) {
    let path = socket(directory);
    let Ok(mut stream) = UnixStream::connect(&path).await else {
        return;
    };
    if stream.write_all(b"leave\n").await.is_ok() {
        // It deletes the socket as it ends.
        let deadline = tokio::time::Instant::now() + START_LIMIT;
        while path.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
