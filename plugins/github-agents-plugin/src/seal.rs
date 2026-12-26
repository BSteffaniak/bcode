//! Encrypting what only some may read.
use crate::git::run;
use std::path::{Path, PathBuf};

/// Those who may read what everyone can download.
pub struct Readers {
    /// The program `age`.
    pub program: PathBuf,
    /// File with their SSH public keys.
    pub keys: PathBuf,
}

impl Readers {
    /// Writes the text to this file so that only they can read it.
    pub fn seal(&self, text: &str, file: &Path) -> Result<(), String> {
        run(
            Path::new("."),
            &self.program.to_string_lossy(),
            &[
                "--encrypt",
                "--recipients-file",
                &self.keys.to_string_lossy(),
                "--output",
                &file.to_string_lossy(),
            ],
            Some(text),
        )
        .map(drop)
    }
}
