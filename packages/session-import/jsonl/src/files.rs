//! Finding, confining and reading log files.

use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Bytes that discovery reads at most from the start of a log.
pub const HEAD_BYTES: u64 = 256 * 1024;
/// Bytes that discovery reads at most from the end of a log.
pub const TAIL_BYTES: u64 = 64 * 1024;
/// Longest line an import reads. A longer one is skipped and counted.
pub const MAX_LINE_BYTES: u64 = 64 * 1024 * 1024;
/// Text that an import reads at most from one log, after decompression.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Regular files below `root` that lie `depth` directories deep and that `accept` takes.
///
/// Symbolic links below the root are not followed, so a link cannot lead the scan out of it.
/// A directory below the root that cannot be read is left out.
///
/// # Errors
///
/// Returns an error when the root itself cannot be read.
pub fn scan(root: &Path, depth: usize, accept: &dyn Fn(&Path) -> bool) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut directories = vec![(root.to_path_buf(), 0)];
    while let Some((directory, level)) = directories.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if level == 0 => return Err(error),
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() && level < depth {
                directories.push((path, level + 1));
            } else if kind.is_file() && level == depth && accept(&path) {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// Whether `path` names a file that [`scan`] would find below one of `roots`.
///
/// Both sides are resolved first, so neither `..` nor a symbolic link reaches another file.
pub fn is_below(
    path: &Path,
    roots: &[PathBuf],
    depth: usize,
    accept: &dyn Fn(&Path) -> bool,
) -> bool {
    let Ok(path) = fs::canonicalize(path) else {
        return false;
    };
    path.is_file()
        && accept(&path)
        && roots.iter().any(|root| {
            fs::canonicalize(root).is_ok_and(|root| {
                path.strip_prefix(root)
                    .is_ok_and(|relative| relative.components().count() == depth + 1)
            })
        })
}

/// The log's name without `.jsonl` or `.jsonl.zst`, or `None` for any other file.
pub fn log_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    name.strip_suffix(".jsonl")
        .or_else(|| name.strip_suffix(".jsonl.zst"))
}

fn is_compressed(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "zst")
}

/// Open the first `length` bytes of a log; what its writer adds meanwhile is not read.
fn open(path: &Path, length: u64) -> io::Result<Box<dyn BufRead>> {
    let file = File::open(path)?.take(length);
    Ok(if is_compressed(path) {
        Box::new(BufReader::new(zstd::stream::read::Decoder::new(file)?))
    } else {
        Box::new(BufReader::new(file))
    })
}

/// Pass the entries at the start of a log to `inspect` until it returns `false` or
/// [`HEAD_BYTES`] are read. Returns whether the whole log was seen.
pub fn read_head(path: &Path, mut inspect: impl FnMut(&Value) -> bool) -> io::Result<bool> {
    let mut reader = open(path, u64::MAX)?.take(HEAD_BYTES);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(reader.limit() > 0);
        }
        if let Ok(entry) = serde_json::from_slice(&line)
            && !inspect(&entry)
        {
            return Ok(false);
        }
    }
}

/// Pass the entries in the last [`TAIL_BYTES`] of a log to `inspect`.
///
/// Does nothing for a compressed log, whose end cannot be reached without reading all of it.
pub fn read_tail(path: &Path, mut inspect: impl FnMut(&Value)) -> io::Result<()> {
    if is_compressed(path) {
        return Ok(());
    }
    let mut file = File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
    // The first line of a window that starts inside the log is cut, and does not parse.
    for line in bytes.split(|byte| *byte == b'\n') {
        if let Ok(entry) = serde_json::from_slice(line) {
            inspect(&entry);
        }
    }
    Ok(())
}

/// One line of a log.
pub enum Line {
    /// A complete JSON entry.
    Entry(Value),
    /// A line that is not JSON, or is longer than [`MAX_LINE_BYTES`].
    Damaged,
    /// Text after the last line break that is not a whole entry: its writer has not finished it.
    Unfinished,
    /// The rest of the log cannot be read, or is beyond the size limit.
    Truncated,
}

/// Pass every line in the first `length` bytes of a log to `inspect`, in order.
///
/// # Errors
///
/// Returns an error when the file cannot be opened. An error after that ends the log with
/// [`Line::Truncated`], and what came before it stays usable.
pub fn read_lines(path: &Path, length: u64, mut inspect: impl FnMut(Line)) -> io::Result<()> {
    let mut reader = open(path, length)?.take(MAX_LOG_BYTES);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line);
        match read {
            Ok(0) => {
                if reader.limit() == 0 {
                    inspect(Line::Truncated);
                }
                return Ok(());
            }
            Ok(_) => {}
            Err(_) => {
                inspect(Line::Truncated);
                return Ok(());
            }
        }
        let ended = line.last() == Some(&b'\n');
        if line.trim_ascii().is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_slice(&line) {
            inspect(Line::Entry(entry));
        } else if ended {
            inspect(Line::Damaged);
        } else if u64::try_from(line.len()).is_ok_and(|length| length >= MAX_LINE_BYTES) {
            inspect(Line::Damaged);
            if skip_line(&mut reader).is_err() {
                inspect(Line::Truncated);
                return Ok(());
            }
        } else if reader.limit() > 0 {
            inspect(Line::Unfinished);
        }
    }
}

/// Read to the next line break without keeping the text.
fn skip_line(reader: &mut impl BufRead) -> io::Result<()> {
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(());
        }
        let position = buffer.iter().position(|byte| *byte == b'\n');
        let used = position.map_or(buffer.len(), |position| position + 1);
        reader.consume(used);
        if position.is_some() {
            return Ok(());
        }
    }
}
