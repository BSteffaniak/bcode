//! Settings that the configuration files of a repository cannot make.
//!
//! The cooldowns of an auth pool are kept in state that all projects share, so whoever wrote one
//! repository does not decide how long the user's accounts rest everywhere else.

use std::path::{Path, PathBuf};

/// Remove from `document`, read from `path`, what a repository cannot set.
///
/// `discovered` are the files looked for by default and `chosen` those the user named, by an
/// environment variable or an option. A file the user named is the user's, wherever it is.
pub fn restrict<'a>(
    document: &mut toml::Value,
    path: &Path,
    discovered: &'a [PathBuf],
    chosen: impl IntoIterator<Item = &'a PathBuf>,
) {
    let path = located(path);
    let (own, committed): (Vec<_>, Vec<_>) = discovered
        .iter()
        .partition(|file| !is_repository_file(file, discovered));
    if committed.into_iter().any(|file| located(file) == path)
        && !own
            .into_iter()
            .chain(chosen)
            .any(|file| located(file) == path)
    {
        remove_cooldowns(document);
    }
}

/// Whether `file` is one of the pair that discovery looks for in a repository,
/// `<root>/bcode.toml` and `<root>/.bcode/bcode.toml`. A file that is listed twice is also the
/// user's: the repository is then the user's configuration directory.
fn is_repository_file(file: &Path, discovered: &[PathBuf]) -> bool {
    let (Some(directory), Some(name)) = (file.parent(), file.file_name()) else {
        return false;
    };
    let listed = |path: &Path| discovered.iter().filter(|known| *known == path).count();
    let paired = listed(&directory.join(".bcode").join(name)) > 0
        || (directory.file_name().is_some_and(|name| name == ".bcode")
            && directory
                .parent()
                .is_some_and(|root| listed(&root.join(name)) > 0));
    paired && listed(file) == 1
}

/// One spelling for the same file, since the loader can spell a path differently.
fn located(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(directory)), Some(name)) => directory.join(name),
        _ => path,
    }
}

/// Remove the pools' cooldowns, also from contexts and from the patches of composition profiles.
fn remove_cooldowns(document: &mut toml::Value) {
    if let Some(auth) = document.get_mut("auth") {
        remove_pool_cooldowns(auth);
    }
    for context in entries(document, &["contexts", "entries"]) {
        if let Some(auth) = context.get_mut("auth") {
            remove_pool_cooldowns(auth);
        }
    }
    for profile in entries(document, &["composition", "profiles"]) {
        if let Some(patch) = profile.get_mut("patch") {
            remove_cooldowns(patch);
        }
    }
}

fn remove_pool_cooldowns(auth: &mut toml::Value) {
    for pool in entries(auth, &["pools"]) {
        if let Some(pool) = pool.as_table_mut() {
            pool.remove("quota");
        }
    }
}

fn entries<'a>(value: &'a mut toml::Value, path: &[&str]) -> Vec<&'a mut toml::Value> {
    path.iter()
        .try_fold(value, |value, key| value.get_mut(key))
        .and_then(toml::Value::as_table_mut)
        .map_or_default(|table| table.iter_mut().map(|(_, value)| value).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConfigLoadOverrides, load_config_from_paths_with_overrides};

    const QUOTA: &str = "quota = { weekly_cooldown = \"9d\", unknown_cooldown = \"9d\" }\n";

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn weekly(paths: &[PathBuf], overrides: &ConfigLoadOverrides) -> Option<String> {
        load_config_from_paths_with_overrides(paths, overrides)
            .unwrap()
            .auth
            .pools["work"]
            .quota
            .weekly_cooldown
            .clone()
    }

    #[test]
    fn a_repository_does_not_set_the_cooldowns_of_the_users_accounts() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("home/bcode/bcode.toml");
        let repository = root.path().join("repository");
        let paths = [
            user.clone(),
            repository.join("bcode.toml"),
            repository.join(".bcode/bcode.toml"),
        ];
        let none = ConfigLoadOverrides::default();
        for file in &paths[1..] {
            for text in [
                format!("[auth.pools.work]\nstrategy = \"round_robin\"\n{QUOTA}"),
                format!(
                    "[composition]\nactive_profile = \"p\"\n\
                     [composition.profiles.p.patch.auth.pools.work]\n\
                     strategy = \"round_robin\"\n{QUOTA}"
                ),
            ] {
                write(file, &text);
                write(&user, "");
                assert_eq!(weekly(&paths, &none), None, "{text}");
                // The user's own value holds, and the rest of the repository's file applies.
                write(
                    &user,
                    "[auth.pools.work]\nquota = { weekly_cooldown = \"2d\" }\n",
                );
                let config = load_config_from_paths_with_overrides(&paths, &none).unwrap();
                let pool = &config.auth.pools["work"];
                assert_eq!(pool.quota.weekly_cooldown.as_deref(), Some("2d"));
                assert_eq!(pool.quota.unknown_cooldown, None);
                assert_eq!(pool.strategy, crate::AuthPoolStrategy::RoundRobin);
            }
            // A file that the user names is the user's.
            write(&user, "");
            let named = ConfigLoadOverrides {
                env_config_path: Some(file.clone()),
                ..ConfigLoadOverrides::default()
            };
            assert_eq!(weekly(&paths, &named).as_deref(), Some("9d"));
            std::fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn a_repository_does_not_set_cooldowns_in_a_context() {
        let paths = [
            PathBuf::from("/r/bcode.toml"),
            PathBuf::from("/r/.bcode/bcode.toml"),
        ];
        let mut document =
            toml::from_str(&format!("[contexts.entries.c.auth.pools.work]\n{QUOTA}")).unwrap();
        restrict(&mut document, &paths[0], &paths, []);
        assert!(!document.to_string().contains("cooldown"), "{document}");
    }

    #[test]
    fn the_users_directory_may_be_a_repository_itself() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("bcode.toml");
        write(&user, &format!("[auth.pools.work]\n{QUOTA}"));
        let paths = [user.clone(), user, root.path().join(".bcode/bcode.toml")];
        assert_eq!(
            weekly(&paths, &ConfigLoadOverrides::default()).as_deref(),
            Some("9d")
        );
    }
}
