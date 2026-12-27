//! Explicit, reviewed configuration edits preserving unrelated TOML and comments.

mod comments;

use crate::{BcodeConfig, ConfigError};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// An exact-file edit preview. The original contents fence concurrent changes.
///
/// This type intentionally has no Debug or serialization implementation: existing
/// configuration may contain secrets and must not become public preview data.
pub struct ConfigEdit {
    path: PathBuf,
    original: Option<String>,
    updated: String,
}

impl ConfigEdit {
    /// Destination selected for this explicit edit.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Apply only if the source is unchanged since it was read. The replacement is atomic, follows
    /// a symbolic link to the file it names, and keeps the mode of an existing file. An edit that
    /// changes nothing writes nothing. Missing directories are private in the user's own
    /// configuration and state directories; elsewhere, as in a project, the umask decides.
    ///
    /// # Errors
    /// * [`ConfigError::ReadOnly`] when the file or its directory cannot be written.
    /// * The file changed since it was read.
    /// * Locking or other I/O failed.
    pub fn apply(self) -> Result<PathBuf, ConfigError> {
        let path =
            std::path::absolute(&self.path).map_err(|source| io_error(&self.path, source))?;
        self.check_unchanged(&path)?;
        if self.updated == self.original.as_deref().unwrap_or_default() {
            return Ok(self.path);
        }
        let target = link_target(&path)?;
        let existing = writable_metadata(&target)?;
        let own = [crate::default_config_dir(), crate::default_state_dir()];
        for file in [&path, &target] {
            let parent = file
                .parent()
                .ok_or_else(|| invalid("Configuration parent is unavailable"))?;
            create_parent(parent, &own).map_err(|source| write_error(&path, source))?;
        }
        let lock_path = path.with_extension("toml.lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| write_error(&path, source))?;
        lock.lock().map_err(|source| io_error(&lock_path, source))?;
        let temporary = staged(&target, self.updated.as_bytes(), existing.as_ref())
            .map_err(|source| write_error(&path, source))?;
        // Editors do not take the lock, so compare as late as possible.
        self.check_unchanged(&path)?;
        publish(temporary, &target).map_err(|source| write_error(&path, source))?;
        Ok(self.path)
    }

    /// The edit that writes the original text back after this one was applied, unless the file
    /// changes in between. `None` when there was no file.
    #[must_use]
    pub fn undo(&self) -> Option<Self> {
        self.original.as_ref().map(|original| Self {
            path: self.path.clone(),
            original: Some(self.updated.clone()),
            updated: original.clone(),
        })
    }

    /// Whether the file still has the text that this edit starts from.
    #[must_use]
    pub fn is_current(&self) -> bool {
        read_optional(&self.path).is_ok_and(|text| text == self.original)
    }

    fn check_unchanged(&self, path: &Path) -> Result<(), ConfigError> {
        if read_optional(path)? == self.original {
            Ok(())
        } else {
            Err(invalid(
                "Configuration changed in the meantime and was not written; review it and try again",
            ))
        }
    }
}

/// Create the missing directories of `parent`, for the user only inside one of their `own`.
fn create_parent(parent: &Path, own: &[PathBuf]) -> std::io::Result<()> {
    if own.iter().any(|own| parent.starts_with(own)) {
        bcode_confined_fs::create_private_dir_all(parent)
    } else {
        std::fs::create_dir_all(parent)
    }
}

/// The file a write to `path` must replace: `path` itself, or what its symbolic links name.
fn link_target(path: &Path) -> Result<PathBuf, ConfigError> {
    let mut target = path.to_owned();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let link =
                    std::fs::read_link(&target).map_err(|source| io_error(&target, source))?;
                target = target.parent().unwrap_or(&target).join(link);
            }
            Ok(_) => return Ok(target),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(target),
            Err(error) => return Err(io_error(&target, error)),
        }
    }
    Err(invalid("Configuration file has too many symbolic links"))
}

/// Fail with [`ConfigError::ReadOnly`] when the file that `path` names exists and may not be
/// changed. A directory that may not be written is noticed only by writing.
pub(crate) fn check_writable(path: &Path) -> Result<(), ConfigError> {
    let path = std::path::absolute(path).map_err(|source| io_error(path, source))?;
    writable_metadata(&link_target(&path)?).map(|_| ())
}

/// Metadata of an existing file that may be changed, or `None` when there is no file yet.
///
/// A rename needs only a writable directory, so the file itself is checked explicitly.
fn writable_metadata(target: &Path) -> Result<Option<std::fs::Metadata>, ConfigError> {
    let metadata = match std::fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(target, error)),
    };
    if !metadata.is_file() {
        return Err(invalid("Configuration is not a regular file"));
    }
    if metadata.permissions().readonly() {
        return Err(ConfigError::ReadOnly {
            path: target.to_owned(),
        });
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(target)
        .map_err(|source| write_error(target, source))?;
    Ok(Some(metadata))
}

/// Write synced contents beside `target`, with the mode and owner of the file they replace.
fn staged(
    target: &Path,
    contents: &[u8],
    existing: Option<&std::fs::Metadata>,
) -> std::io::Result<tempfile::NamedTempFile> {
    let mut temporary = tempfile::NamedTempFile::new_in(parent_of(target)?)?;
    temporary.write_all(contents)?;
    if let Some(existing) = existing {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // Matters when root edits a user's file; other users may not be allowed to.
            let _ = std::os::unix::fs::fchown(
                temporary.as_file(),
                Some(existing.uid()),
                Some(existing.gid()),
            );
        }
        temporary
            .as_file()
            .set_permissions(existing.permissions())?;
    }
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn publish(temporary: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()> {
    bcode_confined_fs::persist(temporary, target)?;
    bcode_confined_fs::sync_directory_path(parent_of(target)?)
}

fn parent_of(path: &Path) -> std::io::Result<&Path> {
    path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file parent is unavailable",
        )
    })
}

/// Replace a file with synced contents on the same filesystem. Caller owns locking.
pub(crate) fn atomic_replace(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    publish(staged(path, contents, None)?, path)
}

/// One configuration file being edited in place: only the keys that are set or removed change.
///
/// Every edit of a configuration file's values goes through this type, so comments, order and
/// formatting of the rest of the file survive. The one exception is the TOML editor's: dotted keys
/// of one table that have keys of another table between them (`a.x`, `b.x`, `a.y`) are brought
/// together.
pub(crate) struct ConfigDocument {
    path: PathBuf,
    original: Option<String>,
    document: toml_edit::DocumentMut,
}

impl ConfigDocument {
    /// Read the file, or start an empty one when it is missing.
    ///
    /// # Errors
    /// Returns an error when the file cannot be read or is not valid TOML.
    pub(crate) fn read(path: PathBuf) -> Result<Self, ConfigError> {
        let original = read_optional(&path)?;
        let text = original.as_deref().unwrap_or_default();
        let document = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| unparsable(&path, text, &error))?;
        Ok(Self {
            path,
            original,
            document,
        })
    }

    /// A document that belongs to no file, to render lines from.
    pub(crate) fn empty() -> Self {
        Self {
            path: PathBuf::new(),
            original: None,
            document: toml_edit::DocumentMut::new(),
        }
    }

    /// Set the value at `keys`, creating missing tables. An equal value stays as it is written, and
    /// a table is changed key by key, so that it keeps its header and comments.
    ///
    /// # Errors
    /// Returns an error when a parent is not a table or the value cannot be written as TOML.
    pub(crate) fn set(&mut self, keys: &[&str], value: &toml::Value) -> Result<(), ConfigError> {
        let (key, table) = self.parent(keys)?;
        set_in(table, key, value)
    }

    /// Set a string value; see [`Self::set`].
    pub(crate) fn set_str(&mut self, keys: &[&str], value: &str) -> Result<(), ConfigError> {
        self.set(keys, &toml::Value::String(value.to_owned()))
    }

    /// Remove the value or table at `keys` when it is present. Comments above it stay in the file:
    /// above the next entry below the same header, above the next table, or at the end.
    ///
    /// # Errors
    /// Returns an error when a parent is not a table.
    pub(crate) fn remove(&mut self, keys: &[&str]) -> Result<(), ConfigError> {
        if !self.contains(keys) {
            return Ok(());
        }
        let (key, table) = self.parent(keys)?;
        let (above, header) = match (table.key(key), table.get(key)) {
            (Some(key), Some(item)) => comments::above(key, item),
            _ => (String::new(), None),
        };
        let next = header.map_or_else(
            || comments::next_entry(self.document.as_item(), keys),
            |header| Err(Some(header)),
        );
        let (key, table) = self.parent(keys)?;
        table.remove(key);
        if above.is_empty() {
            return Ok(());
        }
        let after = match next {
            Ok(next) => {
                let next = next.iter().map(String::as_str).collect::<Vec<_>>();
                let (key, table) = self.parent(&next)?;
                if let Some(mut key) = table.key_mut(key) {
                    let prefix = comments::with(&above, key.leaf_decor().prefix());
                    key.leaf_decor_mut().set_prefix(prefix);
                }
                return Ok(());
            }
            Err(after) => after,
        };
        comments::put_back(&mut self.document, &above, after);
        Ok(())
    }

    /// Whether the file itself has a value or table at `keys`.
    pub(crate) fn contains(&self, keys: &[&str]) -> bool {
        keys.iter()
            .try_fold(self.document.as_item(), |item, key| {
                item.as_table_like()?.get(key)
            })
            .is_some_and(|item| !item.is_none())
    }

    /// Append a string to the existing array at `keys`, following its layout.
    ///
    /// # Errors
    /// Returns an error when there is no array at `keys`.
    pub(crate) fn push_str(&mut self, keys: &[&str], value: &str) -> Result<(), ConfigError> {
        let (key, table) = self.parent(keys)?;
        let array = table
            .get_mut(key)
            .and_then(toml_edit::Item::as_array_mut)
            .ok_or_else(|| invalid("Configuration value is not an array"))?;
        if !array.iter().any(|item| item.as_str() == Some(value)) {
            push_formatted(array, value);
        }
        Ok(())
    }

    fn parent<'a, 'k>(
        &'a mut self,
        keys: &[&'k str],
    ) -> Result<(&'k str, &'a mut dyn toml_edit::TableLike), ConfigError> {
        let (key, parents) = keys
            .split_last()
            .ok_or_else(|| invalid("Configuration path is empty"))?;
        let mut item = self.document.as_item_mut();
        for parent in parents {
            let inline = item.is_inline_table();
            let table = item
                .as_table_like_mut()
                .ok_or_else(|| invalid("Configuration path is not a table"))?;
            if table.get(parent).is_none_or(toml_edit::Item::is_none) {
                let new = if inline {
                    toml_edit::Item::Value(toml_edit::InlineTable::new().into())
                } else {
                    // No header of its own unless it gets values.
                    let mut table = toml_edit::Table::new();
                    table.set_implicit(true);
                    toml_edit::Item::Table(table)
                };
                table.insert(parent, new);
            }
            item = table
                .get_mut(parent)
                .ok_or_else(|| invalid("Configuration path is not a table"))?;
        }
        let table = item
            .as_table_like_mut()
            .ok_or_else(|| invalid("Configuration path is not a table"))?;
        Ok((key, table))
    }

    /// The edited file contents.
    pub(crate) fn render(&self) -> String {
        let rendered = self.document.to_string();
        let original = self.original();
        // The TOML editor writes plain line feeds and no byte order mark.
        let rendered = if original.contains("\r\n") {
            rendered.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            rendered
        };
        if original.starts_with('\u{feff}') && !rendered.starts_with('\u{feff}') {
            format!("\u{feff}{rendered}")
        } else {
            rendered
        }
    }

    /// Path of the file being edited.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Contents the edit started from, empty for a missing file.
    pub(crate) fn original(&self) -> &str {
        self.original.as_deref().unwrap_or_default()
    }

    fn raw(&self) -> Result<toml::Value, ConfigError> {
        toml::from_str(self.original())
            .map_err(|_| invalid("Existing configuration cannot be edited safely"))
    }

    /// Finish without further checks; the caller validates the result.
    pub(crate) fn into_edit(self) -> ConfigEdit {
        ConfigEdit {
            updated: self.render(),
            path: self.path,
            original: self.original,
        }
    }

    /// Finish without further checks, starting a file that did not exist yet with `heading`.
    pub(crate) fn into_new_edit(self, heading: &str) -> ConfigEdit {
        let mut edit = self.into_edit();
        if edit.original.is_none() {
            edit.updated.insert_str(0, heading);
        }
        edit
    }

    /// Finish after checking that the file still has the configuration schema.
    fn into_schema_checked_edit(self) -> Result<ConfigEdit, ConfigError> {
        let edit = self.into_edit();
        let mut resolved: toml::Value = toml::from_str(&edit.updated)
            .map_err(|_| invalid("Edited configuration fails schema validation"))?;
        crate::shared_pools::expand(&mut resolved, &edit.path)?;
        resolved
            .try_into::<BcodeConfig>()
            .map_err(|_| invalid("Edited configuration fails schema validation"))?;
        Ok(edit)
    }
}

/// Set one key of a table; see [`ConfigDocument::set`].
fn set_in(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    value: &toml::Value,
) -> Result<(), ConfigError> {
    match (table.get_mut(key), value) {
        (Some(toml_edit::Item::ArrayOfTables(current)), toml::Value::Array(new))
            if new.iter().all(toml::Value::is_table) =>
        {
            while current.len() > new.len() {
                current.remove(current.len() - 1);
            }
            for (index, new) in new.iter().filter_map(toml::Value::as_table).enumerate() {
                if current.get(index).is_none() {
                    current.push(toml_edit::Table::new());
                }
                if let Some(current) = current.get_mut(index) {
                    merge(current, new)?;
                }
            }
        }
        (Some(current), toml::Value::Table(new)) if current.is_table_like() => {
            if let Some(current) = current.as_table_like_mut() {
                merge(current, new)?;
            }
            if new.is_empty()
                && let Some(current) = current.as_table_mut()
            {
                // Without keys, only a header of its own keeps the table in the file.
                current.set_implicit(false);
                current.set_dotted(false);
            }
        }
        (Some(toml_edit::Item::Value(current)), _) => {
            if plain(current).as_ref() != Some(value) {
                // The decoration holds the spacing and a trailing comment.
                let mut new = formatted(value)?;
                *new.decor_mut() = current.decor().clone();
                *current = new;
            }
        }
        _ => {
            table.insert(key, toml_edit::Item::Value(formatted(value)?));
        }
    }
    Ok(())
}

/// Give a table exactly the keys of `new`, touching only what differs.
fn merge(table: &mut dyn toml_edit::TableLike, new: &toml::Table) -> Result<(), ConfigError> {
    let removed: Vec<String> = table
        .iter()
        .map(|(key, _)| key.to_owned())
        .filter(|key| !new.contains_key(key))
        .collect();
    for key in removed {
        table.remove(&key);
    }
    new.iter()
        .try_for_each(|(key, value)| set_in(table, key, value))
}

fn formatted(value: &toml::Value) -> Result<toml_edit::Value, ConfigError> {
    format!("value = {value}")
        .parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|mut parsed| parsed.remove("value"))
        .and_then(|item| item.into_value().ok())
        .ok_or_else(|| invalid("Invalid TOML value"))
}

/// The value without its formatting.
fn plain(value: &toml_edit::Value) -> Option<toml::Value> {
    let mut value = value.clone();
    value.decor_mut().clear();
    toml::from_str::<toml::Table>(&format!("value = {value}"))
        .ok()?
        .remove("value")
}

/// Append to an array. In an array of several lines the value gets its own line, and comments
/// stay behind the elements they follow.
fn push_formatted(array: &mut toml_edit::Array, value: &str) {
    let text = |raw: Option<&toml_edit::RawString>| {
        raw.and_then(toml_edit::RawString::as_str)
            .unwrap_or_default()
            .replace("\r\n", "\n")
    };
    let mut prefix = "";
    let mut rest = String::new();
    let mut indent = "  ".to_owned();
    if let Some(last) = array.iter_mut().last() {
        prefix = " ";
        rest = text(last.decor().suffix());
        if let Some((_, own)) = text(last.decor().prefix()).rsplit_once('\n') {
            own.clone_into(&mut indent);
        }
        last.decor_mut().set_suffix("");
    }
    let all = format!("{rest}{}", text(Some(array.trailing())));
    let mut value = toml_edit::Value::from(value);
    if let Some((before, after)) = all.rsplit_once('\n') {
        *value.decor_mut() = toml_edit::Decor::new(format!("{before}\n{indent}"), "");
        array.set_trailing(format!("\n{after}"));
    } else {
        *value.decor_mut() = toml_edit::Decor::new(prefix, rest);
    }
    array.push_formatted(value);
}

fn unparsable(path: &Path, text: &str, error: &toml_edit::TomlError) -> ConfigError {
    // The parser's own message quotes the source, which may hold credentials.
    let line = error
        .span()
        .and_then(|span| text.get(..span.start))
        .map(|before| before.matches('\n').count() + 1);
    ConfigError::NotEditable {
        path: path.to_owned(),
        reason: line.map_or_else(
            || "it is not valid TOML".to_owned(),
            |line| format!("line {line} is not valid TOML"),
        ),
    }
}

/// Plan one explicit non-secret TOML field edit or override removal.
///
/// Paths are key segments, not a dot-separated expression (plugin IDs may contain dots).
/// Interactive presentation and authentication storage have dedicated APIs and are rejected.
///
/// # Errors
/// Returns an error for an unsupported field or value, an unreadable file, malformed TOML, or
/// invalid configuration.
pub fn plan_field_edit(
    path: PathBuf,
    keys: &[String],
    value: Option<toml::Value>,
) -> Result<ConfigEdit, ConfigError> {
    if keys.first().is_some_and(|key| key == "contexts") {
        let selection = keys.len() == 2 && keys[1] == "active";
        let valid = selection
            || (keys.len() == 5
                && keys[1] == "entries"
                && keys[3] == "model"
                && keys[4] == "profile");
        if !valid {
            return Err(invalid(
                "Only context-local model profile selection is supported by this editor",
            ));
        }
        if selection {
            let Some(toml::Value::String(context)) = &value else {
                return Err(invalid("Select a context ID explicitly"));
            };
            crate::contexts::qualify(context, "validation")?;
        } else {
            crate::contexts::qualify(&keys[2], "validation")?;
        }
        if !matches!(&value, Some(toml::Value::String(name)) if !name.trim().is_empty()) {
            return Err(invalid("Select a non-empty context-local model profile"));
        }
        return plan_validated_field_edit(path, keys, value);
    }
    if keys.is_empty()
        || keys.iter().any(String::is_empty)
        || matches!(
            keys[0].as_str(),
            "tui" | "presentation" | "auth" | "composition"
        )
    {
        return Err(invalid(
            "Use the dedicated presentation or authentication editor for this field",
        ));
    }
    let root: toml::Value = toml::Value::try_from(BcodeConfig::default())
        .map_err(|_| invalid("Configuration schema is unavailable"))?;
    if root.get(&keys[0]).is_none() {
        return Err(invalid("Unknown configuration section"));
    }
    let allowed = match keys[0].as_str() {
        "model" => {
            keys.len() == 2
                && matches!(
                    keys[1].as_str(),
                    "profile" | "model_id" | "provider_plugin_id" | "auth_profile" | "auth_pool"
                )
        }
        "onboarding" => {
            keys.len() == 2 && matches!(keys[1].as_str(), "credential_discovery" | "open_browser")
        }
        "plugins" | "skills" => {
            keys.len() == 2 && matches!(keys[1].as_str(), "enabled" | "disabled")
        }
        _ => false,
    };
    if !allowed {
        return Err(invalid("This field requires a dedicated domain editor"));
    }
    plan_validated_field_edit(path, keys, value)
}

/// Plan the selection of a configured model profile at `keys`, as [`plan_field_edit`] does.
///
/// A native tool that the same file remembers would win over the profile, so it is forgotten.
///
/// # Errors
/// Returns the errors of [`plan_field_edit`].
pub fn plan_model_profile_selection(
    path: PathBuf,
    keys: &[String],
    profile: toml::Value,
) -> Result<ConfigEdit, ConfigError> {
    let edit = plan_field_edit(path, keys, Some(profile))?;
    let mut document = ConfigDocument {
        document: edit
            .updated
            .parse()
            .map_err(|error| unparsable(&edit.path, &edit.updated, &error))?,
        path: edit.path,
        original: edit.original,
    };
    document.remove(&["execution", "default_selection"])?;
    document.into_schema_checked_edit()
}

/// Plan an explicit execution default without changing provider or authentication settings.
///
/// This does not establish catalog membership, readiness, or permission to execute. The caller
/// must present the exact route/account choice for approval; managed admission still applies.
/// Passing `None` removes only this preference and restores ordinary provider default behavior.
///
/// # Errors
/// Rejects invalid references, malformed configuration, and inaccessible destinations.
pub fn plan_execution_preference(
    path: PathBuf,
    preference: Option<&crate::ExecutionPreference>,
) -> Result<ConfigEdit, ConfigError> {
    let value = preference
        .map(|preference| {
            preference.validate().map_err(invalid)?;
            toml::Value::try_from(preference).map_err(|_| invalid("Invalid execution preference"))
        })
        .transpose()?;
    let keys = ["execution", "default_selection"].map(str::to_owned);
    plan_validated_field_edit(path, &keys, value)
}

/// Plan one reviewed plugin settings replacement, fenced against stale discovery/setup input.
///
/// Plugin-owned typed preparation supplies `settings`; this editor does not interpret native
/// protocols or credentials. `expected` must equal the destination's current plugin settings
/// (`None` means absent). Other plugins, provider defaults, and auth bindings are untouched.
///
/// # Errors
/// Rejects invalid plugin IDs, non-table settings, stale input, malformed files, or I/O failure.
pub fn plan_plugin_configuration(
    path: PathBuf,
    plugin_id: &str,
    expected: Option<&toml::Value>,
    settings: &toml::Value,
) -> Result<ConfigEdit, ConfigError> {
    if plugin_id.is_empty()
        || plugin_id.len() > 256
        || !plugin_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        || !settings.is_table()
    {
        return Err(invalid("Invalid plugin configuration target"));
    }
    let mut document = ConfigDocument::read(path)?;
    require_plugin_settings(&document.raw()?, plugin_id, expected)?;
    document.set(&["plugins", "config", plugin_id], settings)?;
    document.into_schema_checked_edit()
}

fn require_plugin_settings(
    raw: &toml::Value,
    plugin_id: &str,
    expected: Option<&toml::Value>,
) -> Result<(), ConfigError> {
    let current = raw
        .get("plugins")
        .and_then(|value| value.get("config"))
        .and_then(|value| value.get(plugin_id));
    if current == expected {
        Ok(())
    } else {
        Err(invalid(
            "Plugin configuration changed since setup preparation",
        ))
    }
}

/// Reviewed edit retaining the current configuration policy/provenance fence.
/// No configuration contents are exposed through Debug or serialization.
pub struct PolicyConfigEdit {
    edit: ConfigEdit,
    reference: crate::recovery::ConfigRecoveryReference,
    allowed_roots: Vec<PathBuf>,
}

impl PolicyConfigEdit {
    /// Exact destination verified against retained load-time provenance.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.edit.path()
    }

    /// See [`ConfigEdit::undo`].
    #[must_use]
    pub fn undo(&self) -> Option<ConfigEdit> {
        self.edit.undo()
    }

    /// Explicitly commit after review, rejecting changed policy or destination contents.
    ///
    /// # Errors
    /// Returns an error for changed policy, concurrent edits, locking, or I/O failures.
    pub fn apply(self) -> Result<PathBuf, ConfigError> {
        crate::recovery::resolve_with_roots(&self.reference, &self.allowed_roots)
            .map_err(|_| invalid("Configuration policy changed since review; prepare again"))?;
        self.edit.apply()
    }
}

/// Plan remembering a default in the current, verified single-file configuration context.
///
/// # Errors
/// Rejects inline, context-scoped, stale, unconfined, or otherwise unreproducible policy,
/// several active files, an invalid preference, or an uneditable destination. Explicit
/// multi-file/context editing requires a separate caller-owned workflow.
pub fn plan_execution_preference_with_policy(
    effective: &BcodeConfig,
    reference: &crate::recovery::ConfigRecoveryReference,
    allowed_roots: &[PathBuf],
    preference: Option<&crate::ExecutionPreference>,
) -> Result<PolicyConfigEdit, ConfigError> {
    let path = policy_edit_path(effective, reference, allowed_roots)?;
    let edit = plan_execution_preference(path, preference)?;
    Ok(PolicyConfigEdit {
        edit,
        reference: reference.clone(),
        allowed_roots: allowed_roots.to_vec(),
    })
}

/// Plan remembering a default in the configuration that this process uses now.
///
/// # Errors
/// Returns the errors of [`plan_execution_preference_with_policy`], and an error when the
/// configuration cannot be loaded or does not come from one verified file.
pub fn plan_current_execution_preference(
    preference: Option<&crate::ExecutionPreference>,
) -> Result<PolicyConfigEdit, ConfigError> {
    let (config, launch) = crate::recovery::load_current_config_with_recovery_context()?;
    let unverified = |_| invalid("The configuration does not come from one verified file");
    let sources = launch
        .recovery_sources
        .as_ref()
        .ok_or_else(|| invalid("The configuration does not come from one verified file"))?;
    let roots =
        crate::recovery::default_allowed_recovery_roots(&sources.cwd).map_err(unverified)?;
    let reference =
        crate::recovery::capture_with_sources(&config, sources, &roots).map_err(unverified)?;
    plan_execution_preference_with_policy(&config, &reference, &roots, preference)
}

/// Plan reviewed plugin setup in the same policy-fenced destination as execution preferences.
///
/// `expected` is the destination's current plugin settings, not merged effective settings.
/// This changes no provider selection, authentication profile, pool, or binding.
///
/// # Errors
/// Rejects unsupported policy, stale settings, malformed configuration, or inaccessible files.
pub fn plan_plugin_configuration_with_policy(
    effective: &BcodeConfig,
    reference: &crate::recovery::ConfigRecoveryReference,
    allowed_roots: &[PathBuf],
    plugin_id: &str,
    expected: Option<&toml::Value>,
    settings: &toml::Value,
) -> Result<PolicyConfigEdit, ConfigError> {
    let path = policy_edit_path(effective, reference, allowed_roots)?;
    let edit = plan_plugin_configuration(path, plugin_id, expected, settings)?;
    Ok(PolicyConfigEdit {
        edit,
        reference: reference.clone(),
        allowed_roots: allowed_roots.to_vec(),
    })
}

/// One reviewed plugin replacement in an atomic execution setup edit.
/// Settings are produced by plugin-owned preparation, never interpreted as native protocol here.
pub struct PluginConfigurationUpdate<'a> {
    /// Exact plugin whose settings are being reviewed.
    pub plugin_id: &'a str,
    /// Current destination settings (`None` requires absence).
    pub expected: Option<&'a toml::Value>,
    /// Complete proposed settings, retaining unrelated instance entries.
    pub settings: &'a toml::Value,
}

/// Plan one atomic file replacement for plugin setup and the remembered execution default.
///
/// Pass both adapter and generic catalog updates in `updates`. All expected values and the
/// current configuration provenance are checked before any write. The returned edit requires
/// explicit approval/application. No provider defaults or auth profiles/pools/bindings change.
/// Native preparation must be revalidated immediately before application by the caller.
///
/// # Errors
/// Rejects unsupported/stale policy, no updates or more than 16, duplicate targets, invalid
/// plugin IDs/settings, stale expected values, invalid preference, malformed files, or I/O errors.
pub fn plan_execution_setup_with_policy(
    effective: &BcodeConfig,
    reference: &crate::recovery::ConfigRecoveryReference,
    allowed_roots: &[PathBuf],
    updates: &[PluginConfigurationUpdate<'_>],
    preference: &crate::ExecutionPreference,
) -> Result<PolicyConfigEdit, ConfigError> {
    plan_execution_setup(
        effective,
        reference,
        allowed_roots,
        updates,
        Some(preference),
    )
}

/// Plan native instance setup without changing the remembered model or provider selection.
/// All plugin updates share one provenance-fenced atomic replacement.
///
/// # Errors
/// Rejects stale configuration, unsupported edit policy, no updates or more than 16, duplicate
/// or invalid targets, conflicting plugin settings, malformed files, or I/O errors.
pub fn plan_native_setup_with_policy(
    effective: &BcodeConfig,
    reference: &crate::recovery::ConfigRecoveryReference,
    allowed_roots: &[PathBuf],
    updates: &[PluginConfigurationUpdate<'_>],
) -> Result<PolicyConfigEdit, ConfigError> {
    plan_execution_setup(effective, reference, allowed_roots, updates, None)
}

fn plan_execution_setup(
    effective: &BcodeConfig,
    reference: &crate::recovery::ConfigRecoveryReference,
    allowed_roots: &[PathBuf],
    updates: &[PluginConfigurationUpdate<'_>],
    preference: Option<&crate::ExecutionPreference>,
) -> Result<PolicyConfigEdit, ConfigError> {
    let path = policy_edit_path(effective, reference, allowed_roots)?;
    if let Some(preference) = preference {
        preference.validate().map_err(invalid)?;
    }
    if updates.is_empty() || updates.len() > 16 {
        return Err(invalid("Invalid execution setup update count"));
    }
    let mut document = ConfigDocument::read(path)?;
    let raw = document.raw()?;
    let mut targets = std::collections::BTreeSet::new();
    for update in updates {
        if update.plugin_id.is_empty()
            || update.plugin_id.len() > 256
            || !update
                .plugin_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            || !update.settings.is_table()
            || !targets.insert(update.plugin_id)
        {
            return Err(invalid("Invalid or duplicate plugin configuration target"));
        }
        require_plugin_settings(&raw, update.plugin_id, update.expected)?;
        document.set(&["plugins", "config", update.plugin_id], update.settings)?;
    }
    if let Some(preference) = preference {
        let preference = toml::Value::try_from(preference)
            .map_err(|_| invalid("Invalid execution preference"))?;
        document.set(&["execution", "default_selection"], &preference)?;
    }
    let edit = document.into_schema_checked_edit()?;
    // Recheck provenance after constructing the entire proposal, not just at entry.
    policy_edit_path(effective, reference, allowed_roots)?;
    Ok(PolicyConfigEdit {
        edit,
        reference: reference.clone(),
        allowed_roots: allowed_roots.to_vec(),
    })
}

fn policy_edit_path(
    effective: &BcodeConfig,
    reference: &crate::recovery::ConfigRecoveryReference,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, ConfigError> {
    let replayed = crate::recovery::resolve_with_roots(reference, allowed_roots)
        .map_err(|_| invalid("Current configuration policy cannot be verified for editing"))?;
    if crate::recovery::execution_fingerprint(effective)
        .map_err(|_| invalid("Current configuration policy cannot be verified for editing"))?
        != reference.execution_digest
        || effective.active_context.is_some()
        || replayed.active_context.is_some()
        || reference.sources.active_context.is_some()
        || reference.sources.inline_overrides
    {
        return Err(invalid(
            "Current context requires explicit configuration editing",
        ));
    }
    let sources = &reference.sources;
    let path = edit_destination(sources, &reference.source_presence).ok_or_else(|| {
        invalid("Several configuration files are active; edit the intended file explicitly")
    })?;
    Ok(if path.is_absolute() {
        path.clone()
    } else {
        sources.cwd.join(path)
    })
}

/// The one file a reviewed edit may change, chosen without guessing between active layers.
///
/// * An exclusive file is the only layer.
/// * Otherwise the single present layer is edited; nothing it could be shadowed by exists.
/// * With no layer present, an explicit (base, environment or command-line) file is created
///   when exactly one was named; with none named, the first discovered (user) file is.
/// * Several present layers, or several named-but-absent explicit files, are refused.
fn edit_destination<'a>(
    sources: &'a crate::recovery::ConfigRecoverySources,
    presence: &[bool],
) -> Option<&'a PathBuf> {
    if let Some(path) = &sources.exclusive_config_path {
        return Some(path);
    }
    let explicit: Vec<&PathBuf> = sources
        .base_config_path
        .iter()
        .chain(sources.env_config_path.iter())
        .chain(sources.cli_config_path.iter())
        .collect();
    // Presence follows replay order: base, discovered, environment, command line.
    let layers: Vec<&PathBuf> = sources
        .base_config_path
        .iter()
        .chain(sources.discovered_paths.iter())
        .chain(sources.env_config_path.iter())
        .chain(sources.cli_config_path.iter())
        .collect();
    if layers.len() != presence.len() {
        return None;
    }
    let mut present = layers
        .iter()
        .zip(presence)
        .filter_map(|(path, present)| present.then_some(*path));
    match (present.next(), present.next()) {
        (Some(path), None) => Some(path),
        (Some(_), Some(_)) => None,
        (None, _) => match explicit.as_slice() {
            [path] => Some(path),
            [] => sources.discovered_paths.first(),
            _ => None,
        },
    }
}

fn plan_validated_field_edit(
    path: PathBuf,
    keys: &[String],
    value: Option<toml::Value>,
) -> Result<ConfigEdit, ConfigError> {
    let keys = keys.iter().map(String::as_str).collect::<Vec<_>>();
    let mut document = ConfigDocument::read(path)?;
    match value {
        Some(value) => document.set(&keys, &value)?,
        None => document.remove(&keys)?,
    }
    document.into_schema_checked_edit()
}

/// Plan creation of an empty user-defined context without selecting it or copying credentials.
///
/// # Errors
/// Rejects invalid IDs, duplicate definitions, malformed files, and inaccessible destinations.
pub fn plan_context_creation(
    path: PathBuf,
    context: &str,
    label: &str,
) -> Result<ConfigEdit, ConfigError> {
    crate::contexts::qualify(context, "validation")?;
    let mut document = ConfigDocument::read(path)?;
    if document.contains(&["contexts", "entries", context]) {
        return Err(invalid(
            "Context already exists; creation cannot overwrite its configuration",
        ));
    }
    document.set_str(&["contexts", "entries", context, "label"], label)?;
    document.into_schema_checked_edit()
}

/// Plan a context-local account declaration without writing credentials or changing bindings.
///
/// # Errors
/// Rejects invalid local IDs, duplicate declarations, or malformed destination files.
pub fn plan_context_auth_profile(
    path: PathBuf,
    context: &str,
    local: &str,
    profile: &crate::AuthProfileConfig,
) -> Result<ConfigEdit, ConfigError> {
    crate::contexts::qualify(context, local)?;
    let mut document = ConfigDocument::read(path)?;
    let keys = ["contexts", "entries", context, "auth", "profiles", local];
    if document.contains(&keys) {
        return Err(invalid(
            "Context account already exists; declaration cannot overwrite it",
        ));
    }
    let value =
        toml::Value::try_from(profile).map_err(|_| invalid("Invalid account declaration"))?;
    document.set(&keys, &value)?;
    document.into_schema_checked_edit()
}

/// Plan a complete default model selection in one atomic file replacement.
///
/// The caller must resolve the model through the catalog before presenting this edit.
/// Also removes `model.profile` and a remembered native tool.
///
/// # Errors
/// Returns an error for empty selection, invalid TOML, or inaccessible configuration.
pub fn plan_model_selection(
    path: PathBuf,
    provider_plugin_id: &str,
    model_id: &str,
) -> Result<ConfigEdit, ConfigError> {
    plan_scoped_model_selection(path, None, provider_plugin_id, model_id, None)
}

/// Plan provider, model, and optional local account selection as one reviewed edit.
///
/// Context selection never modifies global model defaults or sibling contexts.
/// Also removes the target's `model.profile` and, when `auth_profile` is given, its `auth_pool`.
/// A native tool that the same file remembers would win over the model, so it is forgotten.
///
/// # Errors
/// Rejects invalid context/account IDs, empty targets, and malformed configuration.
pub fn plan_scoped_model_selection(
    path: PathBuf,
    context: Option<&str>,
    provider_plugin_id: &str,
    model_id: &str,
    auth_profile: Option<&str>,
) -> Result<ConfigEdit, ConfigError> {
    if let Some(context) = context {
        crate::contexts::qualify(context, auth_profile.unwrap_or("validation"))?;
    }
    if provider_plugin_id.is_empty() || model_id.is_empty() {
        return Err(invalid("Provider and model are required"));
    }
    plan_model_target_edit(
        path,
        context,
        provider_plugin_id,
        Some(model_id),
        auth_profile,
    )
}

fn plan_model_target_edit(
    path: PathBuf,
    context: Option<&str>,
    provider_plugin_id: &str,
    model_id: Option<&str>,
    auth_profile: Option<&str>,
) -> Result<ConfigEdit, ConfigError> {
    let mut document = ConfigDocument::read(path)?;
    let model = context.map_or_else(
        || vec!["model"],
        |context| vec!["contexts", "entries", context, "model"],
    );
    let key = |name| [model.as_slice(), &[name]].concat();
    document.set_str(&key("provider_plugin_id"), provider_plugin_id)?;
    if let Some(model_id) = model_id {
        document.set_str(&key("model_id"), model_id)?;
        // A remembered native tool would win over the model.
        document.remove(&["execution", "default_selection"])?;
    } else {
        document.remove(&key("model_id"))?;
    }
    document.remove(&key("profile"))?;
    if let Some(profile) = auth_profile {
        // An explicitly selected account replaces pool routing; otherwise references are preserved.
        document.set_str(&key("auth_profile"), profile)?;
        document.remove(&key("auth_pool"))?;
    }
    let edit = document.into_edit();
    toml::from_str::<BcodeConfig>(&edit.updated)
        .map_err(|_| invalid("Invalid model configuration"))?;
    Ok(edit)
}

/// Plan a context-local account/provider selection, clearing model and pool overrides.
/// The account must already exist in the caller's effective context configuration.
///
/// # Errors
/// Rejects invalid IDs, unavailable accounts, and malformed destination files.
pub fn plan_context_account_selection(
    path: PathBuf,
    config: &BcodeConfig,
    local: &str,
) -> Result<ConfigEdit, ConfigError> {
    let discovery = crate::contexts::prepare_model_discovery(config, Some(local))?;
    plan_model_target_edit(
        path,
        Some(&discovery.context),
        &discovery.provider_plugin_id,
        None,
        Some(local),
    )
}

fn read_optional(path: &Path) -> Result<Option<String>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, error)),
    }
}
fn invalid(message: &str) -> ConfigError {
    ConfigError::Composition {
        message: message.to_owned(),
    }
}
fn write_error(path: &Path, source: std::io::Error) -> ConfigError {
    match source.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            ConfigError::ReadOnly {
                path: path.to_owned(),
            }
        }
        _ => io_error(path, source),
    }
}
fn io_error(path: &Path, source: std::io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(text: &str, change: impl FnOnce(&mut ConfigDocument)) -> String {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        std::fs::write(&path, text).unwrap();
        let mut document = ConfigDocument::read(path).unwrap();
        change(&mut document);
        document.render()
    }

    #[test]
    fn comments_above_a_removed_entry_stay_in_the_file() {
        const TOOL: &str = "[execution.default_selection] # tool\nmodel_id = 'tool'\n\
                            # of the tool\nroute = { kind = 'x' }\n";
        const HEADING: &str = "\n# == Tools ==\n\n# [tui]\n# mouse = true\n";
        let removed = |text: &str| {
            edited(text, |document| {
                document
                    .remove(&["execution", "default_selection"])
                    .unwrap();
            })
        };
        for (before, after) in [
            // Above the next table, whichever table it is.
            (
                format!("[model]\nprofile = 'a'\n{HEADING}{TOOL}\n# next\n[page]\n"),
                format!("[model]\nprofile = 'a'\n{HEADING}\n# next\n[page]\n"),
            ),
            (
                format!("[page]\n{HEADING}{TOOL}[[plugins.x]]\na = 1\n[model]\n"),
                format!("[page]\n{HEADING}[[plugins.x]]\na = 1\n[model]\n"),
            ),
            // At the end of the file, before what is there already.
            (
                format!("[page]\n{HEADING}{TOOL}# last\n"),
                format!("[page]\n{HEADING}# last\n"),
            ),
            (format!("# top\n{TOOL}"), "# top\n".to_owned()),
            // A table below it can have comments too.
            (
                format!("[page]\n{TOOL}\n# old\n[execution.default_selection.y]\n[model]\n"),
                "[page]\n\n# old\n[model]\n".to_owned(),
            ),
            // Without a table of its own.
            (
                "[execution]\n# why\ndefault_selection = { a = 1 }\nb = 2\n[page]\n".to_owned(),
                "[execution]\n# why\nb = 2\n[page]\n".to_owned(),
            ),
            (
                "[page]\n[execution]\n# why\ndefault_selection.a = 1\n[model]\n".to_owned(),
                "[page]\n[execution]\n# why\n[model]\n".to_owned(),
            ),
            // Dotted keys belong to the nearest header, and the next one is an entry too.
            (
                "[page]\n[execution]\n# why\ndefault_selection.a = 1\nother.b.c = 2\n[model]\n"
                    .to_owned(),
                "[page]\n[execution]\n# why\nother.b.c = 2\n[model]\n".to_owned(),
            ),
            (
                "# why\nexecution.default_selection = { a = 1 }\nmodel.profile = 'a'\n[page]\n"
                    .to_owned(),
                "# why\nmodel.profile = 'a'\n[page]\n".to_owned(),
            ),
            (
                "model.profile = 'a'\n# why\nexecution.default_selection.a = 1\n[page]\n[tui]\n"
                    .to_owned(),
                "model.profile = 'a'\n# why\n[page]\n[tui]\n".to_owned(),
            ),
            (
                format!("[page]\r\n\r\n# old\r\n{}", TOOL.replace('\n', "\r\n")),
                "[page]\r\n\r\n# old\r\n".to_owned(),
            ),
            // Nothing to keep.
            (
                format!("[page]\n\n{TOOL}\n[model]\n"),
                "[page]\n\n[model]\n".to_owned(),
            ),
        ] {
            assert_eq!(removed(&before), after, "from:\n{before}");
        }
    }

    #[test]
    fn a_comment_of_a_dotted_key_stays_below_its_header() {
        let text = "[page]\n[contexts.entries.work]\n# why\nmodel.auth_pool = 'a'\n[tui]\n";
        let after = edited(text, |document| {
            document
                .remove(&["contexts", "entries", "work", "model", "auth_pool"])
                .unwrap();
        });
        assert_eq!(after, "[page]\n[contexts.entries.work]\n# why\n[tui]\n");
    }

    #[test]
    fn an_undone_edit_leaves_the_exact_text_unless_the_file_changed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        let text = "[execution.default_selection] # mine\nmodel_id = 'tool' # why\n\
                    route = { kind = 'model_provider', provider_plugin_id = 'example' }\n";
        for later in [None, Some("# edited\n")] {
            std::fs::write(&path, text).unwrap();
            let edit = plan_execution_preference(path.clone(), None).unwrap();
            let undo = edit.undo().unwrap();
            assert!(!undo.is_current());
            edit.apply().unwrap();
            assert!(undo.is_current());
            assert!(!std::fs::read_to_string(&path).unwrap().contains("tool"));
            if let Some(later) = later {
                std::fs::write(&path, later).unwrap();
            }
            assert_eq!(undo.apply().is_err(), later.is_some());
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                later.unwrap_or(text)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_users_own_directories_become_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let temp = tempfile::tempdir().unwrap();
        let own = [temp.path().join("config/bcode")];
        std::fs::create_dir(temp.path().join("ordinary")).unwrap();

        create_parent(&own[0].join("profiles"), &own).unwrap();
        assert_eq!(mode(&own[0]), 0o700);
        assert_eq!(mode(&own[0].join("profiles")), 0o700);

        let project = temp.path().join("repo/.bcode");
        model_edit(&project.join("bcode.toml")).apply().unwrap();
        assert_eq!(mode(&project), mode(&temp.path().join("ordinary")));
    }

    #[test]
    fn a_document_keeps_everything_around_a_changed_value() {
        let set = |document: &mut ConfigDocument| {
            document.set_str(&["model", "model_id"], "new").unwrap();
        };
        for (before, after) in [
            (
                "# top\n[model]\n# why\nmodel_id  =  'old'  # note\n\n[tui] # last\n",
                "# top\n[model]\n# why\nmodel_id  =  \"new\"  # note\n\n[tui] # last\n",
            ),
            // An equal value keeps its quotes.
            ("[model]\nmodel_id = 'new'\n", "[model]\nmodel_id = 'new'\n"),
            (
                "model = { model_id = 'old', profile = 'a' } # one line\n",
                "model = { model_id = \"new\", profile = 'a' } # one line\n",
            ),
            (
                "model.profile = 'a'\nmodel.model_id = 'old'\n",
                "model.profile = 'a'\nmodel.model_id = \"new\"\n",
            ),
            (
                "[model]\r\nmodel_id = 'old' # crlf\r\n[tui]\r\n",
                "[model]\r\nmodel_id = \"new\" # crlf\r\n[tui]\r\n",
            ),
            (
                "\u{feff}[model]\nmodel_id = 'old'\n",
                "\u{feff}[model]\nmodel_id = \"new\"\n",
            ),
            (
                "[tui]\n[model]\nmodel_id = 'old'\n[page]\n[model.settings]\n[tui.mouse]\n",
                "[tui]\n[model]\nmodel_id = \"new\"\n[page]\n[model.settings]\n[tui.mouse]\n",
            ),
        ] {
            assert_eq!(edited(before, set), after);
        }
        let inline = edited("model = { model_id = 'm' }\n", |document| {
            document
                .set_str(&["model", "profiles", "a", "model_id"], "x")
                .unwrap();
        });
        let parsed: toml::Value = toml::from_str(&inline).unwrap();
        assert_eq!(
            parsed["model"]["profiles"]["a"]["model_id"].as_str(),
            Some("x")
        );
        assert_eq!(parsed["model"]["model_id"].as_str(), Some("m"));
    }

    #[test]
    fn a_table_is_changed_key_by_key() {
        let section = "# top\n[a] # header\n# why\nkeep = 'x' # note\nold = 1 # gone\n\n\
            # nested\n[a.route] # path\nkind  =  'k'\n# id\nid = 'one'\n\n\
            # list\n[[a.items]] # first\nn = 1 # n\n\n[[a.items]]\nn = 2\n\n[tail] # end\n";
        let set = |text: &str, value: &str| {
            let value: toml::Value = toml::from_str(value).unwrap();
            let after = edited(text, |document| document.set(&["a"], &value).unwrap());
            let parsed: toml::Value = toml::from_str(&after).unwrap();
            assert_eq!(parsed["a"], value, "{after}");
            after
        };
        let same = "keep = 'x'\nold = 1\nroute = { kind = 'k', id = 'one' }\nitems = [{ n = 1 }, { n = 2 }]";
        assert_eq!(set(section, same), section);
        assert_eq!(
            set(
                section,
                "keep = 'x'\nnew = 2\nroute = { kind = 'k', id = 'two' }\nitems = [{ n = 3 }]"
            ),
            "# top\n[a] # header\n# why\nkeep = 'x' # note\nnew = 2\n\n\
             # nested\n[a.route] # path\nkind  =  'k'\n# id\nid = \"two\"\n\n\
             # list\n[[a.items]] # first\nn = 3 # n\n\n[tail] # end\n"
        );
        assert_eq!(
            set("a = { x = 1, y = 'k' } # one line\n", "x = 2\ny = 'k'"),
            "a = { x = 2, y = 'k' } # one line\n"
        );
        for text in [section, "[a.b]\nx = 1\n", "a.b = 1\n", "a = { b = 1 }\n"] {
            set(text, "");
            set(text, "b = {}");
            set(text, "b = 'text'");
            set(text, "b = { c = [{ d = 1 }] }");
        }
        set("a = 1\n", "b = 1");
        // A remembered execution default is written as a section by hand.
        let remembered = "[execution.default_selection] # mine\n# model\nmodel_id = 'm'\n";
        assert_eq!(
            edited(remembered, |document| {
                let value = toml::from_str("model_id = 'n'").unwrap();
                document
                    .set(&["execution", "default_selection"], &value)
                    .unwrap();
            }),
            remembered.replace("'m'", "\"n\"")
        );
    }

    #[test]
    fn a_list_keeps_its_layout_and_comments() {
        for (before, after) in [
            ("a = []\n", "a = [\"x\"]\n"),
            ("a = ['b'] # c\n", "a = ['b', \"x\"] # c\n"),
            ("a = [ 'b' ]\n", "a = [ 'b', \"x\" ]\n"),
            ("a = ['b',]\n", "a = ['b', \"x\",]\n"),
            ("a = ['x']\n", "a = ['x']\n"),
            (
                "a = [\n    'b', # one\n    # two\n]\n",
                "a = [\n    'b', # one\n    # two\n    \"x\",\n]\n",
            ),
            (
                "a = [\n\t'b' # one\n]\n",
                "a = [\n\t'b', # one\n\t\"x\"\n]\n",
            ),
            ("a = [\n  # none\n]\n", "a = [\n  # none\n  \"x\"\n]\n"),
        ] {
            assert_eq!(
                edited(before, |document| document.push_str(&["a"], "x").unwrap()),
                after
            );
        }
    }

    fn model_edit(path: &Path) -> ConfigEdit {
        plan_model_selection(path.to_owned(), "example.provider", "new").unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_write_keeps_the_mode_and_the_symbolic_link() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let temp = tempfile::tempdir().unwrap();
        let dotfiles = temp.path().join("dotfiles");
        let config = temp.path().join("config");
        std::fs::create_dir(&dotfiles).unwrap();
        std::fs::create_dir(&config).unwrap();
        let real = dotfiles.join("bcode.toml");
        let link = config.join("bcode.toml");
        for mode in [0o644, 0o600, 0o664] {
            std::fs::write(&real, "[model]\nmodel_id = 'old'\n").unwrap();
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(mode)).unwrap();
            let _ = std::fs::remove_file(&link);
            symlink("../dotfiles/bcode.toml", &link).unwrap();
            model_edit(&link).apply().unwrap();
            assert_eq!(
                std::fs::read_link(&link).unwrap(),
                Path::new("../dotfiles/bcode.toml")
            );
            assert!(
                std::fs::read_to_string(&real)
                    .unwrap()
                    .contains("model_id = \"new\"")
            );
            let after = std::fs::metadata(&real).unwrap().permissions().mode();
            assert_eq!(after & 0o777, mode);
        }
        // A link to a file that does not exist yet stays a link too.
        std::fs::remove_file(&real).unwrap();
        model_edit(&link).apply().unwrap();
        assert!(link.is_symlink() && real.is_file());
        // Nothing temporary is left behind.
        assert_eq!(std::fs::read_dir(&dotfiles).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_read_only_store_is_reported_and_kept() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store.toml");
        let link = temp.path().join("bcode.toml");
        std::fs::write(&store, "[model]\n").unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o444)).unwrap();
        symlink(&store, &link).unwrap();
        let error = model_edit(&link).apply().unwrap_err();
        assert!(matches!(error, ConfigError::ReadOnly { .. }), "{error}");
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "[model]\n");
        assert!(link.is_symlink());
    }

    #[test]
    fn a_change_by_somebody_else_is_not_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        for (before, meanwhile) in [
            (Some("[model]\n"), Some("[model]\nmodel_id = 'theirs'\n")),
            (Some("[model]\n"), None),
            (None, Some("[tui]\n")),
        ] {
            let write = |text: Option<&str>| match text {
                Some(text) => std::fs::write(&path, text).unwrap(),
                None => drop(std::fs::remove_file(&path)),
            };
            write(before);
            let edit = model_edit(&path);
            write(meanwhile);
            assert!(edit.apply().is_err());
            assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), meanwhile);
        }
    }

    #[test]
    fn native_setup_preserves_selection_and_rejects_stale_atomic_proposal() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let original = "# retain comment\n[model]\nmodel_id = 'unchanged'\n";
        std::fs::write(&path, original).unwrap();
        let effective = crate::load_config_from_paths(std::slice::from_ref(&path)).unwrap();
        let sources = crate::recovery::ConfigRecoverySources {
            cwd: temp.path().to_owned(),
            exclusive_config_path: Some(path.clone()),
            ..Default::default()
        };
        let roots = vec![temp.path().to_owned()];
        let reference =
            crate::recovery::capture_with_sources(&effective, &sources, &roots).unwrap();
        let adapter: toml::Value =
            toml::from_str("[instances.primary]\nexecutable = '/native'\n").unwrap();
        let catalog: toml::Value = toml::from_str("enabled = true\n[instances]\n").unwrap();
        let updates = [
            PluginConfigurationUpdate {
                plugin_id: "example.native",
                expected: None,
                settings: &adapter,
            },
            PluginConfigurationUpdate {
                plugin_id: "bcode.harness",
                expected: None,
                settings: &catalog,
            },
        ];
        let edit = plan_native_setup_with_policy(&effective, &reference, &roots, &updates).unwrap();
        let stale =
            plan_native_setup_with_policy(&effective, &reference, &roots, &updates).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        edit.apply().unwrap();
        assert!(stale.apply().is_err());
        let reopened = crate::load_config_from_paths(std::slice::from_ref(&path)).unwrap();
        assert_eq!(reopened.model, effective.model);
        assert_eq!(reopened.execution, effective.execution);
        assert_eq!(reopened.plugins.config["example.native"], adapter);
        assert_eq!(reopened.plugins.config["bcode.harness"], catalog);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# retain comment")
        );
    }

    #[test]
    fn atomic_execution_setup_updates_both_plugins_and_default_in_one_fenced_write() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        let original = "# keep\n[model]\nmodel_id = 'ordinary'\nauth_pool = 'existing'\n[plugins.config.other]\nkeep = true\n";
        std::fs::write(&path, original).unwrap();
        let effective = crate::load_config_from_paths(std::slice::from_ref(&path)).unwrap();
        let sources = crate::recovery::ConfigRecoverySources {
            cwd: temp.path().to_owned(),
            exclusive_config_path: Some(path.clone()),
            ..Default::default()
        };
        let roots = vec![temp.path().to_owned()];
        let reference =
            crate::recovery::capture_with_sources(&effective, &sources, &roots).unwrap();
        let adapter: toml::Value =
            toml::from_str("[instances.primary]\nexecutable = '/native'\n").unwrap();
        let catalog: toml::Value =
            toml::from_str("enabled = true\ndefault_instance = 'primary'\n").unwrap();
        let updates = [
            PluginConfigurationUpdate {
                plugin_id: "example.native",
                expected: None,
                settings: &adapter,
            },
            PluginConfigurationUpdate {
                plugin_id: "bcode.harness",
                expected: None,
                settings: &catalog,
            },
        ];
        let preference = crate::ExecutionPreference {
            model_id: "observed-model".into(),
            route: bcode_model::execution::ExecutionRoute::ManagedHarness {
                instance_id: "primary".into(),
                plugin_id: "example.native".into(),
            },
            account_reference: Some("native-account".into()),
        };
        let first =
            plan_execution_setup_with_policy(&effective, &reference, &roots, &updates, &preference)
                .unwrap();
        let stale =
            plan_execution_setup_with_policy(&effective, &reference, &roots, &updates, &preference)
                .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        first.apply().unwrap();
        assert!(stale.apply().is_err());
        let text = std::fs::read_to_string(&path).unwrap();
        let config: BcodeConfig = toml::from_str(&text).unwrap();
        assert_eq!(config.execution.default_selection, Some(preference));
        assert_eq!(config.plugins.config["example.native"], adapter);
        assert_eq!(config.plugins.config["bcode.harness"], catalog);
        assert_eq!(config.model, effective.model);
        assert_eq!(config.auth, effective.auth);
        assert_eq!(
            config.plugins.config["other"],
            effective.plugins.config["other"]
        );
        assert!(text.starts_with("# keep"));
    }

    #[test]
    fn policy_edit_requires_current_single_file_and_rejects_changed_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        std::fs::write(&path, "[model]\nmodel_id = 'ordinary'\n").unwrap();
        let effective = crate::load_config_from_paths(std::slice::from_ref(&path)).unwrap();
        let sources = crate::recovery::ConfigRecoverySources {
            cwd: temp.path().to_owned(),
            exclusive_config_path: Some(path.clone()),
            ..Default::default()
        };
        let roots = vec![temp.path().to_owned()];
        let reference =
            crate::recovery::capture_with_sources(&effective, &sources, &roots).unwrap();
        let edit =
            plan_execution_preference_with_policy(&effective, &reference, &roots, None).unwrap();
        assert_eq!(edit.path(), path);
        std::fs::write(&path, "[model]\nmodel_id = 'changed'\n").unwrap();
        assert!(edit.apply().is_err());
        assert!(
            plan_execution_preference_with_policy(&effective, &reference, &roots, None).is_err()
        );
        let mut layered = reference;
        layered.sources.exclusive_config_path = None;
        layered.sources.discovered_paths = vec![path, temp.path().join("optional.toml")];
        assert!(plan_execution_preference_with_policy(&effective, &layered, &roots, None).is_err());
    }

    #[test]
    fn discovered_layers_edit_the_single_present_file_or_create_the_user_file() {
        let temp = tempfile::tempdir().unwrap();
        let user = temp.path().join("user/bcode.toml");
        let project = temp.path().join("project/bcode.toml");
        let hidden = temp.path().join("project/.bcode/bcode.toml");
        std::fs::create_dir_all(temp.path().join("user")).unwrap();
        std::fs::create_dir_all(temp.path().join("project/.bcode")).unwrap();
        let discovered = vec![user.clone(), project.clone(), hidden];
        let sources = crate::recovery::ConfigRecoverySources {
            cwd: temp.path().join("project"),
            discovered_paths: discovered.clone(),
            ..Default::default()
        };
        let roots = vec![temp.path().to_owned()];
        // Isolated state: a remembered startup choice on the host must not leak in.
        let environment = crate::ConfigEnvironmentSnapshot::isolated(temp.path());
        let plan = || {
            let effective = crate::load_config_from_paths_with_overrides_and_environment(
                &discovered,
                &crate::ConfigLoadOverrides::default(),
                &environment,
            )
            .unwrap();
            let reference =
                crate::recovery::capture_with_sources(&effective, &sources, &roots).unwrap();
            plan_execution_preference_with_policy(&effective, &reference, &roots, None)
        };

        // First run: no file exists yet, so the user file is created.
        assert_eq!(plan().unwrap().path(), user);
        // One present layer is edited wherever it lives.
        std::fs::write(&project, "[model]\nmodel_id = 'project'\n").unwrap();
        assert_eq!(plan().unwrap().path(), project);
        // Two present layers are ambiguous.
        std::fs::write(&user, "[model]\nmodel_id = 'user'\n").unwrap();
        assert!(plan().is_err());
    }

    #[test]
    fn execution_preference_is_reviewed_clearable_and_preserves_provider_auth() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        let original = "# keep\n[model]\nmodel_id = 'ordinary'\nprovider_plugin_id = 'ordinary.provider'\nauth_pool = 'existing-pool'\n[plugins.config.other]\nkeep = true\n";
        std::fs::write(&path, original).unwrap();
        let preference = crate::ExecutionPreference {
            model_id: "discovered-model".into(),
            route: bcode_model::execution::ExecutionRoute::ManagedHarness {
                instance_id: "primary".into(),
                plugin_id: "example.native".into(),
            },
            account_reference: Some("native-account".into()),
        };
        let edit = plan_execution_preference(path.clone(), Some(&preference)).unwrap();
        let stale = plan_execution_preference(path.clone(), Some(&preference)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        edit.apply().unwrap();
        assert!(stale.apply().is_err());
        let config: crate::BcodeConfig =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.execution.default_selection, Some(preference));
        let before: toml::Value = toml::from_str(original).unwrap();
        let after: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(before["model"], after["model"]);
        assert_eq!(before["plugins"], after["plugins"]);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# keep")
        );
        plan_execution_preference(path.clone(), None)
            .unwrap()
            .apply()
            .unwrap();
        let cleared: crate::BcodeConfig =
            toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(cleared.execution.default_selection.is_none());
        assert_eq!(cleared.model, config.model);
    }

    #[test]
    fn plugin_setup_is_scoped_and_checks_preparation_and_apply_fences() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        let original =
            "# keep\n[model]\nmodel_id = 'ordinary'\n[plugins.config.other]\nkeep = true\n";
        std::fs::write(&path, original).unwrap();
        let settings: toml::Value = toml::from_str("enabled = true\n[instances]\n").unwrap();
        let first =
            plan_plugin_configuration(path.clone(), "example.native", None, &settings).unwrap();
        let stale =
            plan_plugin_configuration(path.clone(), "example.native", None, &settings).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        first.apply().unwrap();
        assert!(stale.apply().is_err());
        assert!(
            plan_plugin_configuration(path.clone(), "example.native", None, &settings).is_err()
        );
        let after: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after["plugins"]["config"]["example.native"], settings);
        assert_eq!(after["model"]["model_id"].as_str(), Some("ordinary"));
        assert_eq!(
            after["plugins"]["config"]["other"]["keep"].as_bool(),
            Some(true)
        );
        assert!(
            plan_plugin_configuration(path, "example.native", Some(&settings), &settings).is_ok()
        );
    }

    #[test]
    fn context_account_declaration_is_reviewed_and_uses_isolated_storage() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        std::fs::write(
            &path,
            "[contexts]\nactive = 'custom'\n[contexts.entries.custom]\n",
        )
        .unwrap();
        let profile = crate::AuthProfileConfig {
            backend: "sshenv".to_owned(),
            provider_id: Some("example".to_owned()),
            owner_plugin_id: Some("example.plugin".to_owned()),
            scheme: Some("oauth".to_owned()),
            ..Default::default()
        };
        let edit = plan_context_auth_profile(path.clone(), "custom", "account", &profile).unwrap();
        let before = crate::load_config_from_paths(std::slice::from_ref(&path)).unwrap();
        assert!(before.auth.profiles.is_empty());
        edit.apply().unwrap();
        assert!(plan_context_auth_profile(path.clone(), "custom", "account", &profile).is_err());
        let loaded = crate::load_config_from_paths(&[path]).unwrap();
        let id = crate::contexts::qualify("custom", "account").unwrap();
        assert_eq!(loaded.auth.profiles[&id].settings["profile"], id);
        assert!(loaded.auth.bindings.is_empty());
    }

    #[test]
    fn context_creation_is_reviewed_nonselecting_and_conflict_fenced() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        let first = plan_context_creation(path.clone(), "custom", "Custom label").unwrap();
        let stale = plan_context_creation(path.clone(), "other", "Other").unwrap();
        assert!(!path.exists());
        first.apply().unwrap();
        assert!(stale.apply().is_err());
        assert!(plan_context_creation(path.clone(), "custom", "Replacement").is_err());
        let config = crate::load_config_from_paths(&[path]).unwrap();
        assert!(config.active_context.is_none());
        let contexts = config.contexts.unwrap();
        assert!(contexts.entries["custom"].auth.profiles.is_empty());
        assert_eq!(
            contexts.entries["custom"].label.as_deref(),
            Some("Custom label")
        );
    }

    #[test]
    fn explicit_context_selection_edit_preserves_definitions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        std::fs::write(&path, "[contexts]\nactive = 'alpha'\n[contexts.entries.alpha]\nlabel = 'First'\n[contexts.entries.beta]\nlabel = 'Second'\n").unwrap();
        let edit = plan_field_edit(
            path.clone(),
            &["contexts".to_owned(), "active".to_owned()],
            Some(toml::Value::String("beta".to_owned())),
        )
        .unwrap();
        edit.apply().unwrap();
        let config = crate::load_config_from_paths(&[path]).unwrap();
        assert_eq!(config.active_context.as_deref(), Some("beta"));
        assert_eq!(config.contexts.unwrap().entries.len(), 2);
    }

    #[test]
    fn context_model_edit_preserves_global_and_sibling_selections() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        let original = "# preserved\n[model]\nprofile = 'global'\n[contexts.entries.alpha.model]\nprofile = 'before'\n[contexts.entries.beta.model]\nprofile = 'sibling'\n";
        std::fs::write(&path, original).unwrap();
        let keys = ["contexts", "entries", "alpha", "model", "profile"].map(str::to_owned);
        let edit = plan_field_edit(
            path.clone(),
            &keys,
            Some(toml::Value::String("after".to_owned())),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        edit.apply().unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["model"]["profile"].as_str(), Some("global"));
        assert_eq!(
            parsed["contexts"]["entries"]["alpha"]["model"]["profile"].as_str(),
            Some("after")
        );
        assert_eq!(
            parsed["contexts"]["entries"]["beta"]["model"]["profile"].as_str(),
            Some("sibling")
        );
        assert!(text.starts_with("# preserved"));
    }

    #[test]
    fn preserves_comments_and_rejects_stale_review() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        std::fs::write(&path, "# keep me\n[model]\nmodel_id = 'old'\n").unwrap();
        let keys = vec!["model".to_owned(), "model_id".to_owned()];
        let first = plan_field_edit(
            path.clone(),
            &keys,
            Some(toml::Value::String("first".to_owned())),
        )
        .unwrap();
        let stale = plan_field_edit(
            path.clone(),
            &keys,
            Some(toml::Value::String("stale".to_owned())),
        )
        .unwrap();
        first.apply().unwrap();
        assert!(stale.apply().is_err());
        let contents = std::fs::read_to_string(path).unwrap();
        assert!(contents.contains("# keep me"));
        assert!(contents.contains("first"));
    }
    #[test]
    fn model_selection_is_one_reviewed_edit_and_preserves_other_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bcode.toml");
        std::fs::write(&path, "# preserved\n[model]\nprofile = 'old'\nauth_profile = 'account'\n[onboarding]\ncredential_discovery = false\n").unwrap();
        plan_model_selection(path.clone(), "bcode.provider", "model-name")
            .unwrap()
            .apply()
            .unwrap();
        let contents = std::fs::read_to_string(path).unwrap();
        let config: BcodeConfig = toml::from_str(&contents).unwrap();
        assert_eq!(
            config.model.provider_plugin_id.as_deref(),
            Some("bcode.provider")
        );
        assert_eq!(config.model.model_id.as_deref(), Some("model-name"));
        assert_eq!(config.model.auth_profile.as_deref(), Some("account"));
        assert!(config.model.profile.is_none());
        assert!(!config.onboarding.credential_discovery);
        assert!(contents.contains("# preserved"));
    }

    #[test]
    fn presentation_and_auth_require_domain_editors() {
        for section in ["auth", "tui", "presentation"] {
            assert!(plan_field_edit(PathBuf::from("unused"), &[section.to_owned()], None).is_err());
        }
    }
}
