//! The state of a folder, for another computer: with changes that are not committed and files that Git
//! does not know yet, but without those that it ignores.
//!
//! Git keeps the states in a store of its own beside the records of Bcode, one for each folder. The
//! folder's own repository is only read: neither its index nor its branches or objects change. In the
//! store, every byte is as on the disk, so that no filter of the user runs. `folder.sh` does the same on a
//! machine, which only gets what an earlier state lacks.
use crate::{again::WHICH_ONE, put, record, setup::quote};
use bcode_machine_models::folders::FileChange;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// What does something with `put_state`, `note_state`, `pack_state` or `forget_state` on a machine.
pub fn script(does: &str) -> String {
    format!("{WHICH_ONE}{}\n{does}", include_str!("folder.sh"))
}

/// So many bytes of files that Git does not know, or that a command changed, are more than anybody meant.
const MOST_NEW: u64 = 200 << 20;
/// So many of them are named then.
const NAMED: usize = 5;
/// The files that hold secrets by their names. One that Git knows is no secret any more.
const SECRET_ENDS: [&str; 7] = [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx"];
const SECRETS: [&str; 13] = [
    ".env",
    ".envrc",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
    "credentials",
    "credentials.json",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
];
/// How a directory begins that has what a machine sent, for as long as it is looked at.
const RECEIVED: &str = "received-";
/// What Git calls a file with a mode that nobody can use, for one that is not there.
const NOTHING: &str = "000000";

/// How long a state is kept after it was last used.
const KEPT: Duration = Duration::from_hours(7 * 24);

/// Why nothing became of a folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refused {
    /// It is more than anybody meant. This names the largest files.
    TooLarge(String),
    Failed(String),
}

impl From<String> for Refused {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::TooLarge(why) | Self::Failed(why)) = self;
        to.write_str(why)
    }
}

/// A folder as it was at one time.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct State {
    /// The same for the same content.
    pub id: String,
    /// Files that are not taken, as they look like secrets, and repositories within the folder that are
    /// not its own.
    pub held_back: Vec<String>,
    /// Files that look like secrets and are gone from the folder, but not from the last commit, which machines
    /// get as well.
    pub committed: Vec<String>,
    /// The commit that is checked out, and the name of its branch.
    head: Option<String>,
    branch: Option<String>,
    /// The user's own rules for what Git ignores.
    excludes: Vec<u8>,
}

/// What to take besides.
#[derive(Clone, Debug, Default)]
pub struct Also {
    /// Files that Git ignores or that look like secrets, as patterns of Git.
    pub paths: Vec<String>,
    /// Also when much of it is new.
    pub large: bool,
}

/// A file that differs between two states.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Changed {
    pub path: String,
    before: Entry,
    after: Entry,
}

/// What a state has under a path: the mode and the object, as Git calls them.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    mode: String,
    object: String,
}

impl Entry {
    /// None when a folder's state cannot have it, such as another repository.
    fn of(mode: &str, object: &str) -> Option<Self> {
        let is_mode = matches!(mode, NOTHING | "100644" | "100755" | "120000");
        (is_mode && is_object(object)).then(|| Self {
            mode: mode.to_owned(),
            object: object.to_owned(),
        })
    }

    fn is_there(&self) -> bool {
        self.mode != NOTHING
    }
}

impl Changed {
    /// How the file changed.
    pub fn kind(&self) -> FileChange {
        if !self.before.is_there() {
            FileChange::Added
        } else if self.after.is_there() {
            FileChange::Modified
        } else {
            FileChange::Removed
        }
    }
}

fn is_object(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What became of changed files that were brought back.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Brought {
    pub written: Vec<String>,
    /// Those that differ here from what was taken, with where the machine's version is, unless it has none.
    pub conflicts: BTreeMap<String, Option<PathBuf>>,
    /// Those that could not be written, with the reason. They are as they were.
    pub failed: BTreeMap<String, String>,
}

/// What a machine tells of a folder after a command.
#[derive(Debug, Eq, PartialEq)]
pub struct Noted {
    pub state: String,
    /// Only to tell of. What is brought back is found out here.
    pub changed: Vec<Changed>,
    /// Repositories that came to be there, which stay there.
    pub left: Vec<String>,
}

/// What is written of a state that is kept.
#[derive(Deserialize, Serialize)]
struct Kept {
    top: PathBuf,
    state: State,
}

fn kept_ref(state: &str) -> String {
    format!("refs/states/kept-{state}")
}

/// A folder here, with its store.
#[derive(Debug)]
pub struct Folder {
    top: PathBuf,
    /// What it is called on machines.
    pub name: String,
    /// Its directory there, relative to those of all folders.
    pub place: String,
    store: PathBuf,
    /// Two that take a state at once would share an index.
    _alone: record::Locked,
}

/// What `put_state` gets on a machine.
pub struct Put {
    pub command: String,
    /// Its input begins with this.
    pub first: Vec<u8>,
    /// The rest of its input.
    pub pack: fs::File,
}

/// Find the pack in what `pack_state` printed, after whatever a login says. The file is read from there.
///
/// # Errors
/// When it cannot be read.
pub fn pack_in(mut told: fs::File) -> Result<Option<fs::File>, String> {
    /// No login says more.
    const MOST: u64 = 64 << 10;
    let failed = |error: std::io::Error| format!("could not read what a machine sent: {error}");
    told.rewind().map_err(failed)?;
    let mut first = Vec::new();
    (&told).take(MOST).read_to_end(&mut first).map_err(failed)?;
    let mark = b"pack\nPACK";
    let Some(at) = first.windows(mark.len()).position(|part| part == mark) else {
        return Ok(None);
    };
    let begin = at as u64 + b"pack\n".len() as u64;
    told.seek(SeekFrom::Start(begin)).map_err(failed)?;
    Ok(Some(told))
}

/// Run Git. Fails with what it says.
fn git(command: &mut Command, input: &[u8]) -> Result<Vec<u8>, String> {
    git_with(command, input, Stdio::piped(), Stdio::piped())
}

/// The same with files that it reads or writes. `input` is for one that reads no file.
fn git_with(
    command: &mut Command,
    input: &[u8],
    from: Stdio,
    to: Stdio,
) -> Result<Vec<u8>, String> {
    let failed = |error: std::io::Error| format!("could not run git: {error}");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    let mut child = command
        .stdin(from)
        .stdout(to)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let stdin = child.stdin.take();
    let output = std::thread::scope(|scope| {
        // It may print before it has read everything.
        scope.spawn(move || stdin.map(|mut stdin| stdin.write_all(input)));
        child.wait_with_output()
    })
    .map_err(failed)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let said = String::from_utf8_lossy(&output.stderr);
    Err(format!("git: {}", said.trim()))
}

fn line(output: Vec<u8>) -> Option<String> {
    let text = String::from_utf8(output).ok()?;
    let text = text.trim_end_matches('\n');
    (!text.is_empty()).then(|| text.to_owned())
}

/// Paths with a NUL after each. One that is no text cannot be taken.
fn paths(output: &[u8]) -> Result<Vec<String>, String> {
    let each = output.split(|byte| *byte == 0).filter(|it| !it.is_empty());
    each.map(|path| {
        String::from_utf8(path.to_vec())
            .map_err(|_| format!("{} is no text", String::from_utf8_lossy(path)))
    })
    .collect()
}

fn list<'a>(paths: impl IntoIterator<Item = &'a String>) -> Vec<u8> {
    let each = paths.into_iter().flat_map(|path| [&**path, "\0"]);
    each.collect::<String>().into_bytes()
}

fn looks_secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let is_example = |rest: &str| matches!(rest, "example" | "sample" | "template" | "dist");
    if let Some(kind) = name.strip_prefix(".env.") {
        return !is_example(kind);
    }
    SECRETS.contains(&&*name) || SECRET_ENDS.iter().any(|end| name.ends_with(end))
}

/// Reading the user's repository, without a lock on its index.
fn reads(directory: &Path, words: &[&str]) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(directory)
        .args(words)
        .env("GIT_OPTIONAL_LOCKS", "0");
    git(&mut command, b"")
}

/// The files of a folder, with the names that they have from its top.
#[derive(Default)]
struct Files {
    taken: BTreeSet<String>,
    /// Those that Git does not know, with their sizes.
    new: Vec<(u64, String)>,
    held_back: Vec<String>,
}

impl Files {
    /// Add those of a repository, and of its submodules, below `under`.
    fn add(&mut self, top: &Path, under: &str, also: &Also) -> Result<(), String> {
        let directory = top.join(under);
        let mut wanted = BTreeSet::new();
        if !also.paths.is_empty() {
            let words = ["ls-files", "-z", "-o", "--"].into_iter();
            let named = also.paths.iter().map(|path| &**path);
            let words: Vec<_> = words.chain(named).collect();
            wanted.extend(paths(&reads(&directory, &words)?)?);
        }
        let known = reads(&directory, &["ls-files", "-z", "-s"])?;
        for entry in paths(&known)? {
            let Some((facts, path)) = entry.split_once('\t') else {
                continue;
            };
            let full = format!("{under}{path}");
            if !facts.starts_with("160000") {
                self.taken.insert(full);
            } else if directory.join(path).join(".git").exists() {
                self.add(top, &format!("{full}/"), also)?;
            }
        }
        let new = reads(&directory, &["ls-files", "-z", "-o", "--exclude-standard"])?;
        for path in paths(&new)?.into_iter().chain(wanted.iter().cloned()) {
            let full = format!("{under}{path}");
            // Git names a repository of its own, and nothing in it.
            if path.ends_with('/') || looks_secret(&path) && !wanted.contains(&path) {
                self.held_back.push(full);
            } else if let Ok(file) = fs::symlink_metadata(top.join(&full))
                && self.taken.insert(full.clone())
            {
                self.new.push((file.len(), full));
            }
        }
        Ok(())
    }

    /// Leave out what is not there any more, and what is behind a link to another directory.
    fn keep_present(&mut self, top: &Path) {
        let mut directories = BTreeMap::new();
        self.taken.retain(|path| {
            let is_file = fs::symlink_metadata(top.join(path))
                .is_ok_and(|file| file.is_file() || file.is_symlink());
            is_file && is_within(top, path, &mut directories)
        });
    }

    fn check_size(&mut self) -> Result<(), Refused> {
        let Some(largest) = largest(&mut self.new) else {
            return Ok(());
        };
        Err(Refused::TooLarge(format!(
            "files that Git does not know have {largest}\nHave Git ignore what is not needed there, or send \
             it with --large."
        )))
    }
}

/// How much files have, by size and name, with the largest of them. None when that is not too much.
fn largest(files: &mut [(u64, String)]) -> Option<String> {
    let all = files
        .iter()
        .fold(0_u64, |all, (size, _)| all.saturating_add(*size));
    if all <= MOST_NEW {
        return None;
    }
    files.sort_by(|one, other| other.cmp(one));
    let named = files.iter().take(NAMED);
    let named = named.map(|(size, path)| format!("  {} MB  {}", size >> 20, path.escape_debug()));
    let named = named.collect::<Vec<_>>().join("\n");
    Some(format!(
        "{} MB, the largest of which are\n{named}",
        all >> 20
    ))
}

/// Whether no directory above a path is a link. `known` has those that were looked at.
fn is_within(top: &Path, path: &str, known: &mut BTreeMap<String, bool>) -> bool {
    let Some((above, _)) = path.rsplit_once('/') else {
        return true;
    };
    if let Some(is_within) = known.get(above) {
        return *is_within;
    }
    let is_link = fs::symlink_metadata(top.join(above)).is_ok_and(|file| file.is_symlink());
    let is_so = !is_link && is_within(top, above, known);
    known.insert(above.to_owned(), is_so);
    is_so
}

impl Folder {
    /// The checkout that `directory` is in. `copy` tells several working copies on one machine apart.
    ///
    /// # Errors
    /// When it is in none, or its store cannot be made.
    pub fn of(directory: &Path, copy: Option<&str>) -> Result<Self, String> {
        let top = reads(directory, &["rev-parse", "--show-toplevel"])
            .ok()
            .and_then(line)
            .ok_or_else(|| {
                format!(
                    "{} is in no Git checkout, which it takes to know what may be sent",
                    directory.display()
                )
            })?;
        let top = PathBuf::from(top);
        let path = top.to_str().ok_or("the folder's name is no text")?;
        let name = top.file_name().and_then(OsStr::to_str).unwrap_or("folder");
        let name: String = name
            .replace(
                |one: char| !one.is_alphanumeric() && !"._-".contains(one),
                "-",
            )
            .trim_start_matches(['-', '.'])
            .to_owned();
        // Beside these, also on a disk that takes `Git` for the same.
        let name = if matches!(&*name.to_lowercase(), "" | "git" | "tree") {
            format!("{name}-folder")
        } else {
            name
        };
        let id = |what: &str| {
            let mut command = Command::new("git");
            command.args(["hash-object", "--stdin"]);
            let id = line(git(&mut command, what.as_bytes())?).ok_or("git said nothing")?;
            Ok::<_, String>(id[..id.len().min(16)].to_owned())
        };
        let store = record::directory().join("folders").join(id(path)?);
        let computer = put::Here::get()?.id;
        let place = id(&format!("{computer}\n{path}\n{}", copy.unwrap_or_default()))?;
        let failed = |error: std::io::Error| format!("{}: {error}", store.display());
        fs::create_dir_all(&store).map_err(failed)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).map_err(failed)?;
        }
        let lock = fs::File::create(store.join("lock")).map_err(failed)?;
        lock.lock().map_err(failed)?;
        let folder = Self {
            top,
            name,
            place,
            store,
            _alone: record::Locked::new(lock),
        };
        // Nobody else has it open, so these are of a process that was killed.
        for left in fs::read_dir(&folder.store).into_iter().flatten().flatten() {
            if left.file_name().to_string_lossy().starts_with(RECEIVED) {
                let _ = fs::remove_dir_all(left.path());
            }
        }
        folder.begin()?;
        Ok(folder)
    }

    fn begin(&self) -> Result<(), String> {
        let repository = self.store.join("git");
        if !repository.join("HEAD").exists() {
            let mut command = Command::new("git");
            command.args(["init", "-q", "--bare"]).arg(&repository);
            git(&mut command, b"")?;
        }
        // Whatever of it is there already is not stored again.
        let objects = reads(&self.top, &["rev-parse", "--git-path", "objects"])?;
        let objects = line(objects).ok_or("git did not tell where its objects are")?;
        let objects = self.top.join(objects);
        for (file, text) in [
            (
                "info/attributes",
                "* -text -filter -ident -eol -working-tree-encoding".to_owned(),
            ),
            ("objects/info/alternates", objects.display().to_string()),
        ] {
            let path = repository.join(file);
            let failed = |error: std::io::Error| format!("{}: {error}", path.display());
            path.parent()
                .map_or(Ok(()), fs::create_dir_all)
                .map_err(failed)?;
            fs::write(&path, format!("{text}\n")).map_err(failed)?;
        }
        Ok(())
    }

    /// Git for the store.
    fn states(&self, words: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
        git(&mut self.on_states(words), input)
    }

    fn on_states(&self, words: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .arg("--git-dir")
            .arg(self.store.join("git"))
            .arg("--work-tree")
            .arg(&self.top)
            .args(["-c", "core.bare=false", "-c", "core.autocrlf=false"])
            .args([
                "-c",
                "core.safecrlf=false",
                "-c",
                "core.logAllRefUpdates=false",
            ])
            .args(words)
            .current_dir(&self.top)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for who in ["AUTHOR", "COMMITTER"] {
            // The same content always gives the same state.
            command
                .env(format!("GIT_{who}_NAME"), "folder")
                .env(format!("GIT_{who}_EMAIL"), "folder@localhost")
                .env(format!("GIT_{who}_DATE"), "946684800 +0000");
        }
        command
    }

    /// A new file for something large, which nobody else finds and which is gone once it is closed.
    ///
    /// # Errors
    /// When it cannot be written.
    pub fn spare(&self) -> Result<fs::File, String> {
        tempfile::tempfile_in(&self.store)
            .map_err(|error| format!("{}: {error}", self.store.display()))
    }

    /// Take the folder as it is now.
    ///
    /// # Errors
    /// When something of it cannot be read, or more is new than anybody meant.
    pub fn take(&self, also: &Also) -> Result<State, Refused> {
        let mut files = Files::default();
        files.add(&self.top, "", also)?;
        files.keep_present(&self.top);
        if !also.large {
            files.check_size()?;
        }
        // The repository may have dropped what an earlier state shares with it.
        let id = self.write_state(&files).or_else(|_| {
            self.forget_index();
            self.write_state(&files)
        })?;
        self.states(&["update-ref", "refs/states/now", &id], b"")?;
        // Now and then it packs what became many files. The state is there without that too.
        let packs = ["-c", "gc.autoDetach=false", "gc", "--auto", "--quiet"];
        let _ = self.states(&packs, b"");
        let head = reads(&self.top, &["rev-parse", "-q", "--verify", "HEAD"]);
        let branch = reads(&self.top, &["symbolic-ref", "-q", "--short", "HEAD"]);
        files.held_back.sort_unstable();
        files.held_back.dedup();
        let committed = reads(&self.top, &["ls-tree", "-r", "-z", "--name-only", "HEAD"]);
        let mut committed = paths(&committed.unwrap_or_default())?;
        committed.retain(|path| looks_secret(path) && !files.taken.contains(path));
        Ok(State {
            id,
            held_back: files.held_back,
            committed,
            head: head.ok().and_then(line),
            branch: branch.ok().and_then(line),
            excludes: self.excludes(),
        })
    }

    /// Keep a state for commands that begin with it. Returns its name, which `begin_with` takes.
    ///
    /// # Errors
    /// When it cannot be written.
    pub fn keep(&self, state: &State) -> Result<String, String> {
        self.states(&["update-ref", &kept_ref(&state.id), &state.id], b"")?;
        let kept = Kept {
            top: self.top.clone(),
            state: state.clone(),
        };
        let text = serde_json::to_string(&kept).map_err(|error| error.to_string())?;
        let file = self.kept_file(&state.id);
        crate::claude::write_private(&file, &text)
            .map_err(|error| format!("{}: {error}", file.display()))?;
        // What nobody used for long goes.
        for old in fs::read_dir(self.store.join("states"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let used = old.metadata().and_then(|file| file.modified());
            let is_old = used.is_ok_and(|used| used.elapsed().is_ok_and(|since| since > KEPT));
            let name = old.path();
            let name = name.file_stem().and_then(OsStr::to_str);
            if let Some(name) = name.filter(|name| is_old && is_object(name)) {
                let _ = fs::remove_file(old.path());
                let _ = self.states(&["update-ref", "-d", &kept_ref(name)], b"");
            }
        }
        let store = self.store.file_name().and_then(OsStr::to_str);
        Ok(format!("{}-{}", store.unwrap_or_default(), state.id))
    }

    fn kept_file(&self, id: &str) -> PathBuf {
        self.store.join("states").join(format!("{id}.json"))
    }

    /// The folder of a state that was kept, and the state. Using it keeps it longer.
    ///
    /// # Errors
    /// When there is no such state any more, or its folder is gone.
    pub fn begin_with(name: &str, copy: Option<&str>) -> Result<(Self, State), String> {
        let unknown =
            || format!("there is no state {name} of a folder, or not any more; take it again");
        let is_plain = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
        let (store, id) = name.split_once('-').ok_or_else(unknown)?;
        if !is_plain(store) || !is_object(id) {
            return Err(unknown());
        }
        let store = record::directory().join("folders").join(store);
        let kept = store.join("states").join(format!("{id}.json"));
        let kept: Kept = (fs::read(kept).ok())
            .and_then(|text| serde_json::from_slice(&text).ok())
            .ok_or_else(unknown)?;
        let folder = Self::of(&kept.top, copy)?;
        if folder.store != store {
            return Err(format!(
                "{} is not the folder that it was",
                kept.top.display()
            ));
        }
        let file = fs::File::open(folder.kept_file(id));
        let _ = file.and_then(|file| file.set_modified(std::time::SystemTime::now()));
        Ok((folder, kept.state))
    }

    /// The directory of its checkout.
    pub fn top(&self) -> &Path {
        &self.top
    }

    /// So that every file is read again, and stored if nothing has it any more.
    fn forget_index(&self) {
        let _ = fs::remove_file(self.store.join("git/index"));
    }

    /// Fails when something of the state is missing, which Git does not notice by itself.
    fn write_state(&self, files: &Files) -> Result<String, String> {
        let tree = self.write_tree(files)?;
        let state = self.states(&["commit-tree", &tree, "-m", "folder"], b"")?;
        let state = line(state).ok_or("git wrote no state")?;
        let all = ["rev-list", "--objects", "--missing=print", &state];
        let all = self.states(&all, b"")?;
        if all
            .split(|byte| *byte == b'\n')
            .any(|one| one.starts_with(b"?"))
        {
            return Err("something of the state is missing".to_owned());
        }
        Ok(state)
    }

    fn write_tree(&self, files: &Files) -> Result<String, String> {
        let before = paths(&self.states(&["ls-files", "-z"], b"")?)?;
        let gone: Vec<_> = (before.iter())
            .filter(|path| !files.taken.contains(*path))
            .collect();
        if !gone.is_empty() {
            let words = ["update-index", "--force-remove", "-z", "--stdin"];
            self.states(&words, &list(gone))?;
        }
        let words = [
            "update-index",
            "--add",
            "--replace",
            "--remove",
            "-z",
            "--stdin",
        ];
        self.states(&words, &list(&files.taken))?;
        line(self.states(&["write-tree"], b"")?).ok_or_else(|| "git wrote no tree".to_owned())
    }

    /// The rules for what Git ignores that are not in the folder itself.
    fn excludes(&self) -> Vec<u8> {
        let mut rules = Vec::new();
        let global = reads(&self.top, &["config", "--path", "core.excludesFile"]);
        let usual = || {
            let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
            let config =
                config.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")));
            config.map(|config| config.join("git/ignore"))
        };
        let own = reads(&self.top, &["rev-parse", "--git-path", "info/exclude"]);
        let global = global.ok().and_then(line).map(PathBuf::from).or_else(usual);
        let own = own.ok().and_then(line).map(PathBuf::from);
        for path in global.into_iter().chain(own) {
            rules.extend(fs::read(self.top.join(path)).unwrap_or_default());
            rules.push(b'\n');
        }
        rules
    }

    /// The state that a machine is known to have, by its record's name.
    pub fn known(&self, machine: &str) -> Option<String> {
        let name = format!("refs/there/{machine}/{}", self.place);
        let known = self.states(&["rev-parse", "-q", "--verify", &name], b"");
        known.ok().and_then(line)
    }

    /// Remember that a machine has a state, or that nobody knows what it has.
    ///
    /// # Errors
    /// When it cannot be written.
    pub fn note(&self, machine: &str, state: Option<&str>) -> Result<(), String> {
        let name = format!("refs/there/{machine}/{}", self.place);
        let words = state.map_or(["update-ref", "-d", &name], |state| {
            ["update-ref", &name, state]
        });
        self.states(&words, b"").map(drop)
    }

    /// What brings a machine to a state that has the state `known`. With `anew`, what it has is broken.
    ///
    /// # Errors
    /// When Git cannot pack it, as the repository dropped something of it since. Taking the state again helps.
    pub fn put(&self, state: &State, known: Option<&str>, anew: bool) -> Result<Put, String> {
        let pack = |head: Option<&str>, known: Option<&str>| {
            // Its history stays here.
            let shallow = head.map(|head| format!("--shallow {head}\n{head}\n"));
            let without = known.map(|known| format!("^{known}^{{tree}}\n"));
            let wants = [shallow, Some(format!("{}\n", state.id)), without];
            let wants: String = wants.into_iter().flatten().collect();
            let words = ["pack-objects", "-q", "--revs", "--thin", "--stdout"];
            let mut pack = self.spare()?;
            let to = pack.try_clone().map_err(|error| error.to_string())?;
            let mut command = self.on_states(&words);
            git_with(&mut command, wants.as_bytes(), Stdio::piped(), to.into())?;
            pack.rewind().map_err(|error| error.to_string())?;
            Ok::<_, String>(pack)
        };
        // The repository may lack some of its last commit, as a partial clone does, or have dropped what the
        // known state shares with it.
        let head = state.head.as_deref();
        let (packed, head, known) = [(head, known), (None, known), (head, None)]
            .into_iter()
            .find_map(|(head, known)| Some((pack(head, known).ok()?, head, known)))
            .map_or_else(|| Ok((pack(None, None)?, None, None)), Ok::<_, String>)
            .inspect_err(|_| self.forget_index())?;
        let words = [
            &*self.place,
            &self.name,
            &state.id,
            known.unwrap_or_default(),
            head.unwrap_or_default(),
            state.branch.as_deref().unwrap_or_default(),
            if anew { "anew" } else { "" },
        ];
        let command = format!("put_state {}", words.map(quote).join(" "));
        let mut first = format!("{}\n", state.excludes.len()).into_bytes();
        first.extend(&state.excludes);
        Ok(Put {
            command,
            first,
            pack: packed,
        })
    }

    /// Bring the files that a machine changed since a state was taken. `pack` is read from where it is, and has
    /// what `after` has and `state` lacks. A file that is not as it was taken stays as it is, and what the machine has is put beside the
    /// store. With `only`, that is about these files alone.
    ///
    /// The machine may send anything. So only Git's own look at what arrived tells what changed, and nothing
    /// is used that is neither in the pack nor in the state.
    ///
    /// # Errors
    /// When what it sent is not in order, or is more than anybody meant and not `large`. Nothing was changed
    /// then.
    pub fn bring(
        &self,
        state: &str,
        after: &str,
        pack: fs::File,
        large: bool,
        only: Option<&BTreeSet<String>>,
    ) -> Result<Brought, Refused> {
        if state == after {
            return Ok(Brought::default());
        }
        let received = tempfile::Builder::new()
            .prefix(RECEIVED)
            .tempdir_in(&self.store)
            .map_err(|error| format!("{}: {error}", self.store.display()))?;
        let received = Received::of(received, &self.store, pack)?;
        let mut changed = received.changed(state, after)?;
        changed.retain(|one| only.is_none_or(|only| only.contains(&one.path)));
        if !large {
            received.check_size(&changed)?;
        }
        let mut brought = Brought::default();
        // It means a directory to some programs, and to others not.
        for one in changed.extract_if(.., |one| one.path.contains('\\')) {
            let reason = "files with a backslash in their names are not brought".to_owned();
            brought.failed.insert(one.path, reason);
        }
        let mut beside = None;
        // What makes place for others goes first.
        let (gone, new): (Vec<_>, Vec<_>) = changed.iter().partition(|one| !one.after.is_there());
        for one in gone.into_iter().chain(new) {
            let content = if one.after.is_there() {
                Some(received.git(&["cat-file", "blob", &one.after.object], b"")?)
            } else {
                None
            };
            let path = one.path.clone();
            match self.replace(one, content.as_deref()) {
                Ok(Replaced::Already) => {}
                Ok(Replaced::Done) => brought.written.push(path),
                Err(error) => drop(brought.failed.insert(path, error)),
                Ok(Replaced::Differs) => {
                    let other =
                        content.map(|content| self.put_beside(&mut beside, &path, &content));
                    match other.transpose() {
                        Ok(other) => drop(brought.conflicts.insert(path, other)),
                        Err(error) => drop(brought.failed.insert(path, error)),
                    }
                }
            }
        }
        Ok(brought)
    }

    /// Keep the machine's version of a file apart from the user's. `directory` is a new one for all of them.
    fn put_beside(
        &self,
        directory: &mut Option<(PathBuf, usize)>,
        path: &str,
        content: &[u8],
    ) -> Result<PathBuf, String> {
        let (directory, count) = directory.get_or_insert_with(|| {
            let new = uuid::Uuid::new_v4().simple().to_string();
            (self.store.join("other").join(new), 0)
        });
        *count += 1;
        // Never a link, and never a name that means something.
        let name = path.rsplit('/').next().unwrap_or_default();
        let name = name.replace(
            |one: char| !one.is_alphanumeric() && !"._-".contains(one),
            "-",
        );
        let name: String = name.chars().take(60).collect();
        let file = directory.join(format!("{count}-{name}"));
        fs::create_dir_all(directory)
            .and_then(|()| write_new(&file, content, true))
            .map_err(|error| format!("{}: {error}", file.display()))?;
        Ok(file)
    }

    /// Whether the folder has this under a path now.
    fn is_as(&self, full: &Path, entry: &Entry) -> Result<bool, String> {
        let failed = |error: std::io::Error| format!("{}: {error}", full.display());
        let file = match fs::symlink_metadata(full) {
            Ok(file) => file,
            Err(error) if is_absent(&error) => return Ok(!entry.is_there()),
            Err(error) => return Err(failed(error)),
        };
        if !entry.is_there() || !(file.is_file() || file.is_symlink()) {
            return Ok(false);
        }
        let content = if file.is_symlink() {
            let to = fs::read_link(full).map_err(failed)?;
            to.into_os_string().into_encoded_bytes()
        } else {
            fs::read(full).map_err(failed)?
        };
        let object = self.states(&["hash-object", "--stdin"], &content)?;
        Ok(line(object).as_deref() == Some(&entry.object) && mode(&file) == entry.mode)
    }

    /// Have a file as it is after a change, if it is still as before. Somebody may write it meanwhile.
    fn replace(&self, one: &Changed, content: Option<&[u8]>) -> Result<Replaced, String> {
        let to = self.top.join(&one.path);
        let failed = |error: std::io::Error| format!("{}: {error}", to.display());
        if !is_within(&self.top, &one.path, &mut BTreeMap::new()) {
            return Ok(Replaced::Differs);
        }
        if self.is_as(&to, &one.after)? {
            return Ok(Replaced::Already);
        }
        if !self.is_as(&to, &one.before)? {
            return Ok(Replaced::Differs);
        }
        let above = to.parent().ok_or("a file without a directory")?;
        let aside = above.join(format!(".bcode-{}", uuid::Uuid::new_v4().simple()));
        let Some(content) = content else {
            // Whoever wrote it just now has it aside, and gets it back.
            fs::rename(&to, &aside).map_err(failed)?;
            let removed = self.is_as(&aside, &one.before).and_then(|is_so| {
                if is_so {
                    fs::remove_file(&aside).map_err(failed)?;
                    return Ok(Replaced::Done);
                }
                Ok(Replaced::Differs)
            });
            if matches!(removed, Ok(Replaced::Done)) {
                self.remove_empty(above);
            } else {
                place_new(&aside, &to).map_err(|error| {
                    format!("{}: {error}; it is in {}", to.display(), aside.display())
                })?;
            }
            return removed;
        };
        match fs::create_dir_all(above) {
            Ok(()) => {}
            // A file is where the directory was.
            Err(_) if !above.is_dir() => return Ok(Replaced::Differs),
            Err(error) => return Err(failed(error)),
        }
        let before = fs::symlink_metadata(&to).ok();
        let prepared = if one.after.mode == "120000" {
            link(content, &aside)
        } else {
            write_new(&aside, content, before.is_some())
                .and_then(|()| permit(&aside, before.as_ref(), one.after.mode == "100755"))
        };
        let placed = prepared.map_err(failed).and_then(|()| {
            let seen = fs::symlink_metadata(&to).ok();
            if !self.is_as(&to, &one.before)? {
                return Ok(Replaced::Differs);
            }
            // Reading a large one takes a while, so this looks once more, as late as it can be.
            if fs::symlink_metadata(&to).ok().as_ref().map(facts) != seen.as_ref().map(facts) {
                return Ok(Replaced::Differs);
            }
            let placed = if one.before.is_there() {
                fs::rename(&aside, &to)
            } else {
                place_new(&aside, &to)
            };
            match placed {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(Replaced::Differs),
                placed => placed.map(|()| Replaced::Done).map_err(failed),
            }
        });
        if !matches!(placed, Ok(Replaced::Done)) {
            let _ = fs::remove_file(&aside);
        }
        placed
    }

    /// Directories that only a removed file was in go with it, as Git does it.
    fn remove_empty(&self, from: &Path) {
        for directory in from.ancestors() {
            // One that is not empty stays.
            if directory == self.top || fs::remove_dir(directory).is_err() {
                return;
            }
        }
    }
}

/// What became of a file.
enum Replaced {
    Done,
    /// Somebody else had the same change.
    Already,
    /// It is not as it was taken.
    Differs,
}

fn is_absent(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Write a file that is not there yet, for the user alone where others may not know of it.
fn write_new(file: &Path, content: &[u8], is_private: bool) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if is_private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = is_private;
    options.open(file)?.write_all(content)
}

/// Give a file its name, unless something has it.
fn place_new(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => fs::remove_file(from),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(error),
        // A disk without such links.
        Err(_) if fs::symlink_metadata(to).is_err() => fs::rename(from, to),
        Err(error) => Err(error),
    }
}

/// What a machine sent, in a repository of its own, where nothing of the user's is found.
struct Received {
    directory: tempfile::TempDir,
    /// What the machine sent.
    objects: BTreeSet<String>,
}

impl Received {
    fn of(directory: tempfile::TempDir, store: &Path, pack: fs::File) -> Result<Self, String> {
        let mut received = Self {
            directory,
            objects: BTreeSet::new(),
        };
        received.git(&["init", "-q", "--bare"], b"")?;
        let mut objects = store
            .join("git/objects")
            .into_os_string()
            .into_encoded_bytes();
        objects.push(b'\n');
        let alternates = received.directory.path().join("objects/info/alternates");
        let failed = |error: std::io::Error| format!("{}: {error}", alternates.display());
        fs::write(&alternates, &objects).map_err(failed)?;
        // Git reads some files of the folder to check them, which are only sent when they changed. A pack that
        // builds on what it does not have is refused all the same: it could tell the machine what that is.
        let mut command = received.on_received(&["index-pack", "--stdin", "--fsck-objects"]);
        git_with(&mut command, b"", pack.into(), Stdio::piped())?;
        // Only of what was sent.
        fs::remove_file(&alternates).map_err(failed)?;
        let all = [
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ];
        let all = String::from_utf8(received.git(&all, b"")?).unwrap_or_default();
        received.objects = all.lines().map(str::to_owned).collect();
        fs::write(&alternates, &objects).map_err(failed)?;
        Ok(received)
    }

    fn git(&self, words: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
        git(&mut self.on_received(words), input)
    }

    fn on_received(&self, words: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .arg("--git-dir")
            .arg(self.directory.path())
            .args(["-c", "core.protectHFS=true", "-c", "core.protectNTFS=true"])
            .args(words)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    }

    /// What differs between a state of the store and one that was sent, when all of it is in order.
    fn changed(&self, state: &str, after: &str) -> Result<Vec<Changed>, String> {
        let not_in_order = |what: &str| format!("what the machine sent is not in order: {what}");
        if !is_object(after) || !self.objects.contains(after) {
            return Err(not_in_order("the state is missing"));
        }
        let known = self.git(&["ls-tree", "-r", "-z", state], b"")?;
        let known: BTreeSet<_> = (paths(&known)?.iter())
            .filter_map(|entry| Some(entry.split_once('\t')?.0.rsplit(' ').next()?.to_owned()))
            .collect();
        let differs = ["diff-tree", "-r", "-z", "--no-renames", state, after];
        let changed = differences(&self.git(&differs, b"")?)
            .ok_or_else(|| not_in_order("it has more than files and links"))?;
        let there = || changed.iter().filter(|one| one.after.is_there());
        let all: BTreeSet<_> = there().map(|one| &*one.path).collect();
        let mut entries = Vec::new();
        for one in &changed {
            let path = one.path.escape_debug();
            check_path(&one.path)?;
            let mut above = one.path.rmatch_indices('/').map(|(at, _)| &one.path[..at]);
            if one.after.is_there() && above.any(|above| all.contains(above)) {
                return Err(not_in_order(&format!("{path} is in a file")));
            }
            let object = &one.after.object;
            if one.after.is_there() && !self.objects.contains(object) && !known.contains(object) {
                return Err(not_in_order(&format!("{path} was not sent")));
            }
            // One that is not brought needs no name that Git takes.
            if one.after.is_there() && !one.path.contains('\\') {
                entries.extend(format!("{} {object}\t{}\0", one.after.mode, one.path).into_bytes());
            }
        }
        if all.len() != there().count() {
            return Err(not_in_order("a file is there twice"));
        }
        // Git knows more names that some disk takes for `.git`.
        self.git(&["update-index", "-z", "--index-info"], &entries)
            .map_err(|error| not_in_order(&error))?;
        Ok(changed)
    }

    /// A small pack can hold very large files, or one of them many times.
    fn check_size(&self, changed: &[Changed]) -> Result<(), Refused> {
        let new: Vec<_> = changed.iter().filter(|one| one.after.is_there()).collect();
        let objects: String = new
            .iter()
            .flat_map(|one| [&one.after.object, "\n"])
            .collect();
        let sizes = self.git(
            &["cat-file", "--batch-check=%(objectsize)"],
            objects.as_bytes(),
        )?;
        let sizes = String::from_utf8(sizes).unwrap_or_default();
        let sizes: Vec<u64> = sizes.lines().filter_map(|size| size.parse().ok()).collect();
        if sizes.len() != new.len() {
            return Err("git did not tell how large the files are".to_owned().into());
        }
        let paths = new.iter().map(|one| one.path.clone());
        largest(&mut sizes.into_iter().zip(paths).collect::<Vec<_>>()).map_or(Ok(()), |largest| {
            Err(Refused::TooLarge(format!(
                "the files that the command changed have {largest}\nNone was brought. Bring them with --large."
            )))
        })
    }
}

/// A path must not lead out of the folder, or into its repository.
fn check_path(path: &str) -> Result<(), String> {
    let is_plain =
        |part: &str| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git");
    if path.split(['/', '\\']).all(is_plain) && !path.contains('\0') {
        Ok(())
    } else {
        Err(format!(
            "{} is no path of a file in the folder",
            path.escape_debug()
        ))
    }
}

/// What changes when somebody writes a file or puts another one in its place.
#[cfg(unix)]
fn facts(file: &fs::Metadata) -> impl PartialEq + use<> {
    use std::os::unix::fs::MetadataExt as _;
    (
        file.len(),
        file.ino(),
        file.mtime(),
        file.mtime_nsec(),
        file.ctime(),
        file.ctime_nsec(),
    )
}

#[cfg(not(unix))]
fn facts(file: &fs::Metadata) -> impl PartialEq + use<> {
    (file.len(), file.modified().ok())
}

#[cfg(unix)]
fn mode(file: &fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt as _;
    if file.is_symlink() {
        "120000"
    } else if file.permissions().mode() & 0o100 != 0 {
        "100755"
    } else {
        "100644"
    }
}

#[cfg(unix)]
fn link(to: &[u8], at: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    std::os::unix::fs::symlink(OsStr::from_bytes(to), at)
}

/// What the one before allowed others stays allowed, and nothing else.
#[cfg(unix)]
fn permit(file: &Path, before: Option<&fs::Metadata>, runs: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let before = before.filter(|before| before.is_file());
    let mode = match before {
        Some(before) => before.permissions().mode() & 0o777,
        None => fs::metadata(file)?.permissions().mode() & 0o777,
    };
    // Whoever reads it may run it.
    let runs = if runs { (mode & 0o444) >> 2 } else { 0 };
    fs::set_permissions(file, fs::Permissions::from_mode(mode & !0o111 | runs))
}

#[cfg(not(unix))]
fn mode(_: &fs::Metadata) -> &'static str {
    "100644"
}

#[cfg(not(unix))]
fn link(_: &[u8], _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
fn permit(_: &Path, _: Option<&fs::Metadata>, _: bool) -> std::io::Result<()> {
    Ok(())
}

/// What `git diff-tree -z` prints. None when that is not of files and links alone.
fn differences(output: &[u8]) -> Option<Vec<Changed>> {
    let all = paths(output).ok()?;
    let (each, []) = all.as_chunks::<2>() else {
        return None;
    };
    // ":MODE MODE OBJECT OBJECT STATUS", and then the path.
    each.iter()
        .map(|[facts, path]| {
            let facts: Vec<_> = facts.strip_prefix(':')?.split(' ').collect();
            let [before, after, old, new, _] = facts[..] else {
                return None;
            };
            Some(Changed {
                path: path.clone(),
                before: Entry::of(before, old)?,
                after: Entry::of(after, new)?,
            })
        })
        .collect()
}

/// What `note_state` tells.
pub fn noted(output: &str) -> Option<Noted> {
    use base64::Engine as _;
    let told = |word: &str| output.lines().find_map(|line| line.strip_prefix(word));
    let list = |word: &str| {
        let list = base64::engine::general_purpose::STANDARD.decode(told(word)?);
        list.ok()
    };
    let state = told("state ").filter(|state| is_object(state))?;
    Some(Noted {
        state: state.to_owned(),
        changed: differences(&list("changed ")?)?,
        left: paths(&list("left ")?).ok()?,
    })
}

#[cfg(all(test, unix))]
#[path = "folder_tests.rs"]
mod tests;
