//! The state of a folder, for another computer: with changes that are not committed and files that Git
//! does not know yet, but without those that it ignores.
//!
//! Git keeps the states in a store of its own beside the records of Bcode, one for each folder. The
//! folder's own repository is only read: neither its index nor its branches or objects change. In the
//! store, every byte is as on the disk, so that no filter of the user runs. `folder.sh` does the same on a
//! machine, which only gets what an earlier state lacks.
use crate::{put, record, setup::quote};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Defines `put_state`, `note_state` and `pack_state`.
pub const SCRIPT: &str = include_str!("folder.sh");
/// So many bytes of files that Git does not know are more than anybody meant.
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
/// What Git calls a file with a mode that nobody can use, for one that is not there.
const NOTHING: &str = "000000";

/// A folder as it was at one time.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct State {
    /// The same for the same content.
    pub id: String,
    /// Files that are not taken, as they look like secrets, and repositories within the folder that are
    /// not its own.
    pub held_back: Vec<String>,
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
    fn is_there(&self) -> bool {
        self.mode != NOTHING
    }
}

/// What became of changed files that were brought back.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Brought {
    pub written: Vec<String>,
    /// Those that differ here from what was taken, with where the other version is.
    pub conflicts: BTreeMap<String, PathBuf>,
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

/// Run Git. Fails with what it says.
fn git(command: &mut Command, input: &[u8]) -> Result<Vec<u8>, String> {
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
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

    fn check_size(&mut self) -> Result<(), String> {
        let all: u64 = self.new.iter().map(|(size, _)| size).sum();
        if all <= MOST_NEW {
            return Ok(());
        }
        self.new.sort_by(|one, other| other.cmp(one));
        let largest = self.new.iter().take(NAMED);
        let largest = largest.map(|(size, path)| format!("  {} MB  {path}", size >> 20));
        Err(format!(
            "files that Git does not know have {} MB, the largest of which are\n{}\nHave Git ignore what is \
             not needed there, or send it with --large.",
            all >> 20,
            largest.collect::<Vec<_>>().join("\n")
        ))
    }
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
        let name = if matches!(&*name, "" | "git" | "tree") {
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
        git(&mut command, input)
    }

    /// Take the folder as it is now.
    ///
    /// # Errors
    /// When something of it cannot be read, or more is new than anybody meant.
    pub fn take(&self, also: &Also) -> Result<State, String> {
        let mut files = Files::default();
        files.add(&self.top, "", also)?;
        files.keep_present(&self.top);
        if !also.large {
            files.check_size()?;
        }
        // The repository may have dropped what an earlier state shares with it.
        let tree = self.write_tree(&files).or_else(|_| {
            let _ = fs::remove_file(self.store.join("git/index"));
            self.write_tree(&files)
        })?;
        let state = self.states(&["commit-tree", &tree, "-m", "folder"], b"")?;
        let id = line(state).ok_or("git wrote no state")?;
        self.states(&["update-ref", "refs/states/now", &id], b"")?;
        // Now and then it packs what became many files. The state is there without that too.
        let packs = ["-c", "gc.autoDetach=false", "gc", "--auto", "--quiet"];
        let _ = self.states(&packs, b"");
        let head = reads(&self.top, &["rev-parse", "-q", "--verify", "HEAD"]);
        let branch = reads(&self.top, &["symbolic-ref", "-q", "--short", "HEAD"]);
        files.held_back.sort_unstable();
        files.held_back.dedup();
        Ok(State {
            id,
            held_back: files.held_back,
            head: head.ok().and_then(line),
            branch: branch.ok().and_then(line),
            excludes: self.excludes(),
        })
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

    /// What `put_state` gets there: the command, and its input.
    ///
    /// # Errors
    /// When Git cannot pack it.
    pub fn put(&self, state: &State, known: Option<&str>) -> Result<(String, Vec<u8>), String> {
        let pack = |head: Option<&str>, known: Option<&str>| {
            // Its history stays here.
            let shallow = head.map(|head| format!("--shallow {head}\n{head}\n"));
            let without = known.map(|known| format!("^{known}^{{tree}}\n"));
            let wants = [shallow, Some(format!("{}\n", state.id)), without];
            let wants: String = wants.into_iter().flatten().collect();
            let words = ["pack-objects", "-q", "--revs", "--thin", "--stdout"];
            self.states(&words, wants.as_bytes())
        };
        // The repository may lack some of its last commit, as a partial clone does, or have dropped what the
        // known state shares with it.
        let head = state.head.as_deref();
        let (packed, head, known) = [(head, known), (None, known), (head, None)]
            .into_iter()
            .find_map(|(head, known)| Some((pack(head, known).ok()?, head, known)))
            .map_or_else(|| Ok((pack(None, None)?, None, None)), Ok::<_, String>)?;
        let words = [
            &*self.place,
            &self.name,
            &state.id,
            known.unwrap_or_default(),
            head.unwrap_or_default(),
            state.branch.as_deref().unwrap_or_default(),
        ];
        let command = format!("put_state {}", words.map(quote).join(" "));
        let mut input = format!("{}\n", state.excludes.len()).into_bytes();
        input.extend(&state.excludes);
        input.extend(packed);
        Ok((command, input))
    }

    /// Bring files that were changed on a machine since a state was taken. `pack` has what they are now.
    /// One that is not as it was taken stays as it is, and what the machine has is put beside the store.
    ///
    /// # Errors
    /// When one cannot be read or written. Those before it are.
    pub fn bring(&self, changed: &[Changed], pack: &[u8], name: &str) -> Result<Brought, String> {
        self.states(&["index-pack", "--stdin", "--fix-thin"], pack)?;
        let mut brought = Brought::default();
        // What makes place for others goes first.
        let (gone, new): (Vec<_>, Vec<_>) = changed.iter().partition(|one| !one.after.is_there());
        for one in gone.into_iter().chain(new) {
            check_path(&one.path)?;
            let is_free = is_within(&self.top, &one.path, &mut BTreeMap::new());
            if is_free && self.is_as(&one.path, &one.after)? {
                continue;
            }
            if is_free && self.is_as(&one.path, &one.before)? {
                self.write(&self.top.join(&one.path), &one.after)?;
                brought.written.push(one.path.clone());
                continue;
            }
            let beside = self.store.join("other").join(name).join(&one.path);
            if one.after.is_there() {
                self.write(&beside, &one.after)?;
            }
            brought.conflicts.insert(one.path.clone(), beside);
        }
        Ok(brought)
    }

    /// Whether the folder has this under a path now.
    fn is_as(&self, path: &str, entry: &Entry) -> Result<bool, String> {
        let full = self.top.join(path);
        let Ok(file) = fs::symlink_metadata(&full) else {
            return Ok(!entry.is_there());
        };
        if !entry.is_there() || file.is_dir() {
            return Ok(false);
        }
        let content = if file.is_symlink() {
            let to = fs::read_link(&full).map_err(|error| format!("{path}: {error}"))?;
            to.into_os_string().into_encoded_bytes()
        } else {
            fs::read(&full).map_err(|error| format!("{path}: {error}"))?
        };
        let object = self.states(&["hash-object", "--stdin"], &content)?;
        Ok(line(object).as_deref() == Some(&entry.object) && mode(&file) == entry.mode)
    }

    fn write(&self, to: &Path, entry: &Entry) -> Result<(), String> {
        let failed = |error: std::io::Error| format!("{}: {error}", to.display());
        if !entry.is_there() {
            return fs::remove_file(to).map_err(failed);
        }
        let above = to.parent().ok_or("a file without a directory")?;
        fs::create_dir_all(above).map_err(failed)?;
        let content = self.states(&["cat-file", "blob", &entry.object], b"")?;
        // Whoever reads it meanwhile sees the one before.
        let new = above.join(format!(".bcode-{}", uuid::Uuid::new_v4().simple()));
        let written = if entry.mode == "120000" {
            link(&content, &new)
        } else {
            fs::write(&new, content).and_then(|()| run_by_all(&new, entry.mode == "100755"))
        };
        written
            .and_then(|()| fs::rename(&new, to))
            .map_err(|error| {
                let _ = fs::remove_file(&new);
                failed(error)
            })
    }
}

/// A machine may send anything. A path must not lead out of the folder, or into its repository.
fn check_path(path: &str) -> Result<(), String> {
    let is_plain = |part: &str| {
        !matches!(part, "" | "." | "..")
            && !part.eq_ignore_ascii_case(".git")
            && !part.contains('\\')
    };
    if path.split('/').all(is_plain) && !path.contains('\0') {
        Ok(())
    } else {
        Err(format!(
            "{} is no path of a file in the folder",
            path.escape_debug()
        ))
    }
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

#[cfg(unix)]
fn run_by_all(file: &Path, runs: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if !runs {
        return Ok(());
    }
    // As whoever reads it may.
    let mode = fs::metadata(file)?.permissions().mode();
    fs::set_permissions(file, fs::Permissions::from_mode(mode | (mode & 0o444) >> 2))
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
fn run_by_all(_: &Path, _: bool) -> std::io::Result<()> {
    Ok(())
}

/// What `note_state` tells: the state, and what differs from the one before.
pub fn noted(output: &str) -> Option<(String, Vec<Changed>)> {
    use base64::Engine as _;
    let told = |word: &str| output.lines().find_map(|line| line.strip_prefix(word));
    let state = told("state ")?;
    let is_id = !state.is_empty() && state.bytes().all(|byte| byte.is_ascii_hexdigit());
    let changed = told("changed ")?;
    let changed = base64::engine::general_purpose::STANDARD.decode(changed);
    let changed = paths(&changed.ok()?).ok()?;
    let each = changed.as_chunks::<2>().0.iter();
    // ":MODE MODE OBJECT OBJECT STATUS", and then the path.
    let changed: Option<Vec<_>> = each
        .map(|one| {
            let mut facts = one[0].strip_prefix(':')?.split(' ').map(str::to_owned);
            let (before, after) = (facts.next()?, facts.next()?);
            let entry = |mode, object| Entry { mode, object };
            Some(Changed {
                path: one[1].clone(),
                before: entry(before, facts.next()?),
                after: entry(after, facts.next()?),
            })
        })
        .collect();
    is_id.then(|| Some((state.to_owned(), changed?)))?
}

#[cfg(all(test, unix))]
#[path = "folder_tests.rs"]
mod tests;
