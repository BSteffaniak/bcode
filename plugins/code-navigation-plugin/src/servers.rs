//! Which servers run: one per language and project, shared by every caller of this process.

use crate::connection::{Connection, Launch};
use crate::{Settings, uri};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

/// How often a running server's memory and idle time are looked at.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Language {
    Rust,
    TypeScript,
}

impl Language {
    /// The language of a file, when a server for it is supported.
    pub fn of(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" => Some(Self::TypeScript),
            _ => None,
        }
    }

    pub const fn server(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::TypeScript => "deno",
        }
    }

    /// The project a file belongs to: the outermost Cargo workspace, or the nearest package,
    /// never above `workspace`.
    pub fn project(self, file: &Path, workspace: &Path) -> PathBuf {
        let parents = file
            .ancestors()
            .skip(1)
            .take_while(|directory| directory.starts_with(workspace));
        let mut project = None;
        for directory in parents {
            match self {
                Self::Rust => {
                    let Ok(manifest) = std::fs::read_to_string(directory.join("Cargo.toml")) else {
                        continue;
                    };
                    if project.is_none() || manifest.contains("[workspace]") {
                        project = Some(directory);
                    }
                }
                Self::TypeScript => {
                    let markers = ["tsconfig.json", "deno.json", "package.json"];
                    if markers.iter().any(|name| directory.join(name).is_file()) {
                        project = Some(directory);
                        break;
                    }
                }
            }
        }
        project.unwrap_or(workspace).to_owned()
    }

    /// Files whose change the server must learn about.
    fn watches(self, path: &Path) -> bool {
        let name = path.file_name().and_then(|name| name.to_str());
        Self::of(path) == Some(self)
            || match self {
                Self::Rust => matches!(name, Some("Cargo.toml" | "Cargo.lock")),
                Self::TypeScript => matches!(name, Some("tsconfig.json" | "package.json")),
            }
    }

    fn document_language(self, path: &Path) -> &'static str {
        match (self, path.extension().and_then(|name| name.to_str())) {
            (Self::Rust, _) => "rust",
            (Self::TypeScript, Some("tsx")) => "typescriptreact",
            (Self::TypeScript, Some("jsx")) => "javascriptreact",
            (Self::TypeScript, Some("js" | "mjs")) => "javascript",
            (Self::TypeScript, _) => "typescript",
        }
    }

    fn launch(self, settings: &Settings) -> Launch {
        let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        match self {
            Self::Rust => {
                let run = settings.run_project_code;
                // A repository's `.cargo/config.toml` can name programs that cargo runs in place
                // of the compiler. The environment wins over that file.
                let environment = if run {
                    Vec::new()
                } else {
                    vec![
                        pair("RUSTC", "rustc"),
                        pair("RUSTC_WRAPPER", ""),
                        pair("RUSTC_WORKSPACE_WRAPPER", ""),
                        pair("CARGO_NET_OFFLINE", "true"),
                    ]
                };
                let mut options = json!({
                    "cachePriming": {"enable": false},
                    "checkOnSave": false,
                    "cargo": {"buildScripts": {"enable": run}},
                    "procMacro": {"enable": run},
                });
                if let (Some(options), Some(extra)) =
                    (options.as_object_mut(), settings.rust_analyzer.as_object())
                {
                    options.extend(extra.clone());
                }
                Launch {
                    program: self.server().to_owned(),
                    arguments: Vec::new(),
                    environment,
                    settings: options,
                    reports_readiness: true,
                }
            }
            Self::TypeScript => Launch {
                program: self.server().to_owned(),
                arguments: vec!["lsp".to_owned()],
                environment: vec![pair("DENO_NO_UPDATE_CHECK", "1")],
                settings: json!({"enable": true, "cacheOnSave": false, "lint": false}),
                reports_readiness: false,
            },
        }
    }
}

/// What the server was last told about a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    length: u64,
}

#[derive(Default)]
struct Documents {
    /// Every watched file, as of the last look.
    seen: BTreeMap<PathBuf, Stamp>,
    /// Version of each document the server was given the text of.
    open: BTreeMap<PathBuf, i32>,
}

/// A shared server for one language and project.
pub struct Server {
    pub connection: Arc<Connection>,
    pub language: Language,
    pub project: PathBuf,
    documents: Mutex<Documents>,
    last_used: Mutex<Instant>,
}

impl Server {
    fn touch(&self) {
        *self
            .last_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn last_used(&self) -> Instant {
        *self
            .last_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Tell the server about every file that changed on disk since the last question, and give it
    /// `file` itself. Returns the number of changed files.
    ///
    /// Changed files are sent with their text, as if an editor had them open. The server then
    /// answers from that text without a race against its own file watcher, because it handles
    /// messages in order. Blocks on the file system.
    pub fn synchronize(&self, file: &Path) -> usize {
        let now = scan(self.language, &self.project);
        let mut documents = self
            .documents
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let first = documents.seen.is_empty();
        let mut events = Vec::new();
        let mut changed = Vec::new();
        for (path, stamp) in &now {
            match documents.seen.get(path) {
                Some(before) if before == stamp => continue,
                Some(_) => events.push(json!({"uri": uri::from_path(path), "type": 2})),
                None => events.push(json!({"uri": uri::from_path(path), "type": 1})),
            }
            changed.push(path.clone());
        }
        let removed: Vec<PathBuf> = documents
            .seen
            .keys()
            .filter(|path| !now.contains_key(*path))
            .cloned()
            .collect();
        for path in &removed {
            events.push(json!({"uri": uri::from_path(path), "type": 3}));
            if documents.open.remove(path).is_some() {
                self.connection.notify(
                    "textDocument/didClose",
                    &json!({"textDocument": {"uri": uri::from_path(path)}}),
                );
            }
        }
        documents.seen = now;
        let count = if first { 0 } else { events.len() };
        if count > 0 {
            for path in &changed {
                self.send_text(&mut documents, path);
            }
            self.connection.notify(
                "workspace/didChangeWatchedFiles",
                &json!({"changes": events}),
            );
        }
        if !documents.open.contains_key(file) {
            self.send_text(&mut documents, file);
        }
        drop(documents);
        count
    }

    fn send_text(&self, documents: &mut Documents, path: &Path) {
        if Language::of(path) != Some(self.language) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let version = documents.open.entry(path.to_owned()).or_insert(0);
        *version += 1;
        let document = uri::from_path(path);
        if *version == 1 {
            self.connection.notify(
                "textDocument/didOpen",
                &json!({"textDocument": {
                    "uri": document,
                    "languageId": self.language.document_language(path),
                    "version": *version,
                    "text": text,
                }}),
            );
        } else {
            self.connection.notify(
                "textDocument/didChange",
                &json!({
                    "textDocument": {"uri": document, "version": *version},
                    "contentChanges": [{"text": text}],
                }),
            );
        }
    }

    /// Ask the server, and wait for the answer at most until `deadline`.
    ///
    /// `Ok(None)` when the time is over. The server keeps working on it, which makes the next
    /// question about the same thing fast.
    pub async fn ask(
        &self,
        method: &str,
        params: &Value,
        deadline: Instant,
    ) -> Result<Option<Value>, String> {
        let answer = self.connection.request(method, params);
        let answer = tokio::time::timeout_at(deadline.into(), answer).await;
        self.touch();
        match answer {
            Err(_) => Ok(None),
            Ok(Ok(answer)) => answer.map(Some),
            Ok(Err(_)) => Err(self
                .connection
                .status()
                .ended
                .unwrap_or_else(|| "the server did not answer".to_owned())),
        }
    }
}

fn scan(language: Language, project: &Path) -> BTreeMap<PathBuf, Stamp> {
    ignore::WalkBuilder::new(project)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| language.watches(entry.path()))
        .filter_map(|entry| {
            let metadata = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            let stamp = Stamp {
                modified: metadata.modified().ok(),
                length: metadata.len(),
            };
            Some((entry.into_path(), stamp))
        })
        .collect()
}

type Running = BTreeMap<(Language, PathBuf), Arc<Server>>;

/// The running servers.
#[derive(Default)]
pub struct Servers {
    running: Arc<Mutex<Running>>,
}

impl Servers {
    /// The live server for a project.
    pub fn find(&self, language: Language, project: &Path) -> Option<Arc<Server>> {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(language, project.to_owned()))
            .filter(|server| server.connection.status().ended.is_none())
            .cloned()
    }

    /// The server for a project, started when none runs. The least recently used one is stopped
    /// when there would be too many.
    pub fn find_or_start(
        &self,
        language: Language,
        project: &Path,
        settings: &Settings,
    ) -> Result<Arc<Server>, String> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        running.retain(|_, server| server.connection.status().ended.is_none());
        let key = (language, project.to_owned());
        if let Some(server) = running.get(&key) {
            server.touch();
            return Ok(Arc::clone(server));
        }
        while running.len() >= settings.max_servers.max(1) {
            let oldest = running
                .iter()
                .min_by_key(|(_, server)| server.last_used())
                .map(|(key, _)| key.clone());
            let Some(server) = oldest.and_then(|key| running.remove(&key)) else {
                break;
            };
            server
                .connection
                .stop("stopped to make room for another project");
        }
        let server = Arc::new(Server {
            connection: Connection::start(&language.launch(settings), project)?,
            language,
            project: project.to_owned(),
            documents: Mutex::default(),
            last_used: Mutex::new(Instant::now()),
        });
        running.insert(key, Arc::clone(&server));
        drop(running);
        tokio::spawn(watch(Arc::downgrade(&server), settings.clone()));
        Ok(server)
    }

    pub fn stop_all(&self) {
        let running =
            std::mem::take(&mut *self.running.lock().unwrap_or_else(PoisonError::into_inner));
        for server in running.values() {
            server.connection.stop("bcode stopped the server");
        }
    }
}

/// Stop a server that nobody uses, or that needs more memory than it may have.
async fn watch(server: Weak<Server>, settings: Settings) {
    loop {
        tokio::time::sleep(WATCH_INTERVAL).await;
        let Some(server) = server.upgrade() else {
            return;
        };
        let connection = &server.connection;
        if connection.status().ended.is_some() {
            return;
        }
        let limit = settings.max_memory_mib;
        if connection
            .resident_bytes()
            .is_some_and(|bytes| bytes > limit * 1024 * 1024)
        {
            connection.stop(&format!(
                "stopped because it needed more than {limit} MiB of memory"
            ));
        } else if server.last_used().elapsed() > Duration::from_secs(settings.idle_seconds) {
            connection.stop("stopped because nobody used it");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rust_file_belongs_to_the_outermost_workspace_below_the_boundary() {
        let directory = tempfile::tempdir().expect("directory");
        let root = directory.path();
        let member = root.join("repo/member/src");
        std::fs::create_dir_all(&member).expect("directories");
        std::fs::write(root.join("Cargo.toml"), "[workspace]").expect("outside");
        std::fs::write(root.join("repo/Cargo.toml"), "[workspace]").expect("workspace");
        std::fs::write(root.join("repo/member/Cargo.toml"), "[package]").expect("member");
        let file = member.join("lib.rs");
        let project = |boundary: &str| Language::Rust.project(&file, &root.join(boundary));
        assert_eq!(project("repo"), root.join("repo"));
        assert_eq!(project("repo/member"), root.join("repo/member"));
        assert_eq!(project("repo/member/src"), root.join("repo/member/src"));
    }
}
