//! Settings that the configuration files of a repository cannot make.
//!
//! The cooldowns of an auth pool are kept in state that all projects share, so whoever wrote one
//! repository does not decide how long the user's accounts rest everywhere else.
//!
//! Whether the plugins of a repository may run is the user's decision about that repository.

use std::path::{Path, PathBuf};

use crate::{ConfigLoadOverrides, RepositoryPlugins};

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
    if is_a_repositorys(path, discovered, chosen) {
        remove_cooldowns(document);
        remove_plugin_policy(document);
    }
}

/// Whether `path` is a file that discovery found in a repository, and the user did not name.
fn is_a_repositorys<'a>(
    path: &Path,
    discovered: &'a [PathBuf],
    chosen: impl IntoIterator<Item = &'a PathBuf>,
) -> bool {
    let path = located(path);
    let (own, committed): (Vec<_>, Vec<_>) = discovered
        .iter()
        .partition(|file| !is_repository_file(file, discovered));
    committed.into_iter().any(|file| located(file) == path)
        && !own
            .into_iter()
            .chain(chosen)
            .any(|file| located(file) == path)
}

/// Whether the plugins of a repository may load, as the user's own configuration file, the
/// environment and the command line say.
///
/// Nothing in a repository takes part, not even by selecting one of the user's composition
/// profiles. Configuration that cannot be read allows nothing: it counts as
/// [`RepositoryPlugins::Ask`].
#[must_use]
pub fn plugin_policy() -> RepositoryPlugins {
    policy_of(
        &crate::user_config_paths(),
        &crate::effective_config_overrides(&crate::ProcessConfigEnvironment),
    )
}

fn policy_of(users: &[PathBuf], overrides: &ConfigLoadOverrides) -> RepositoryPlugins {
    crate::composed_setting(users, overrides, &["plugins", "repository"])
        .ok()
        .flatten()
        .and_then(|value| value.try_into().ok())
        .unwrap_or_default()
}

/// The policy that this process was started with as an option. It is no part of the configuration
/// that a process started by this one reads, so it has to be handed on.
#[must_use]
pub fn plugin_policy_option() -> Option<RepositoryPlugins> {
    let options = crate::process_config_overrides()?.cli_config_toml?;
    let options: toml::Table = toml::from_str(&options).ok()?;
    let policy = options.get("plugins")?.get("repository")?;
    policy.clone().try_into().ok()
}

/// The configuration files of the repository that this process runs in which say whether its
/// plugins may load. That has no effect, and the user should know that they tried.
#[must_use]
pub fn refused_plugin_policies() -> Vec<PathBuf> {
    refused_policies(
        &crate::default_config_paths(),
        &crate::effective_config_overrides(&crate::ProcessConfigEnvironment),
    )
}

fn refused_policies(discovered: &[PathBuf], overrides: &ConfigLoadOverrides) -> Vec<PathBuf> {
    if overrides.exclusive_config_path.is_some() {
        return Vec::new();
    }
    let chosen = [
        &overrides.base_config_path,
        &overrides.env_config_path,
        &overrides.cli_config_path,
    ];
    discovered
        .iter()
        .filter(|file| is_a_repositorys(file, discovered, chosen.into_iter().flatten()))
        .filter(|file| {
            std::fs::read_to_string(file)
                .ok()
                .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
                .is_some_and(|mut document| remove_plugin_policy(&mut document))
        })
        .cloned()
        .collect()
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

/// Remove the policy for plugins, also from the patches of composition profiles. Returns whether
/// there was one.
fn remove_plugin_policy(document: &mut toml::Value) -> bool {
    let mut removed = document
        .get_mut("plugins")
        .and_then(toml::Value::as_table_mut)
        .is_some_and(|plugins| plugins.remove("repository").is_some());
    for profile in entries(document, &["composition", "profiles"]) {
        if let Some(patch) = profile.get_mut("patch") {
            removed |= remove_plugin_policy(patch);
        }
    }
    removed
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
    fn only_the_user_decides_about_the_plugins_of_repositories() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("home/bcode/bcode.toml");
        let repository = root.path().join("repository");
        let paths = [
            user.clone(),
            repository.join("bcode.toml"),
            repository.join(".bcode/bcode.toml"),
        ];
        let users = [user.clone()];
        let none = ConfigLoadOverrides::default();
        for (text, expected) in [
            ("", RepositoryPlugins::Ask),
            ("[plugins]\nrepository = \"ask\"", RepositoryPlugins::Ask),
            (
                "[plugins]\nrepository = \"allow\"",
                RepositoryPlugins::Allow,
            ),
            (
                "[plugins]\nrepository = \"never\"",
                RepositoryPlugins::Never,
            ),
            // What cannot be read allows nothing.
            ("[plugins]\nrepository = \"always\"", RepositoryPlugins::Ask),
            ("[plugins\nrepository = \"allow\"", RepositoryPlugins::Ask),
            (
                "[composition]\nactive_profile = \"open\"\n\
                 [composition.profiles.open.patch.plugins]\nrepository = \"allow\"",
                RepositoryPlugins::Allow,
            ),
        ] {
            write(&user, text);
            assert_eq!(policy_of(&users, &none), expected, "{text}");
        }

        // The command line comes before the user's file.
        write(&user, "[plugins]\nrepository = \"never\"");
        let option = ConfigLoadOverrides {
            cli_config_toml: Some("[plugins]\nrepository = \"allow\"".to_owned()),
            ..ConfigLoadOverrides::default()
        };
        assert_eq!(policy_of(&users, &option), RepositoryPlugins::Allow);

        // A repository neither sets it nor selects the user's profile that does.
        write(
            &user,
            "[composition.profiles.open.patch.plugins]\nrepository = \"allow\"",
        );
        let loaded = || {
            let config = load_config_from_paths_with_overrides(&paths, &none).unwrap();
            config.plugins.repository
        };
        for file in &paths[1..] {
            for text in [
                "[plugins]\nrepository = \"allow\"",
                "[composition]\nactive_profile = \"p\"\n\
                 [composition.profiles.p.patch.plugins]\nrepository = \"allow\"",
            ] {
                write(file, text);
                assert_eq!(loaded(), RepositoryPlugins::Ask, "{text}");
                assert_eq!(policy_of(&users, &none), RepositoryPlugins::Ask);
                assert_eq!(refused_policies(&paths, &none), std::slice::from_ref(file));
            }
            write(file, "[composition]\nactive_profile = \"open\"");
            assert_eq!(policy_of(&users, &none), RepositoryPlugins::Ask);
            assert_eq!(refused_policies(&paths, &none), [] as [PathBuf; 0]);
            std::fs::remove_file(file).unwrap();
        }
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
