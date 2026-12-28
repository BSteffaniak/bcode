//! Shell scripts of `agent-sign-in/v1` for the usual case: an agent that reads its sign-in from a file.

/// One file of a pack, and where it goes on a machine.
#[derive(Clone, Copy, Debug)]
pub struct PlacedFile<'a> {
    /// Its name in the pack: letters, digits, `.`, `_` and `-`.
    pub name: &'a str,
    /// Its path there, as it stands between double quotes in a shell, such as `$HOME/.agent/key`.
    pub target: &'a str,
    /// The name of another file of the pack, whose only line is in the target for as long as that is
    /// still the same sign-in. For one that its agent renews there. Without it, a target that was
    /// changed is the user's.
    pub identity: Option<&'a str>,
}

impl PlacedFile<'_> {
    /// Puts it there, unless the user has a file of their own.
    #[must_use]
    pub fn place(&self) -> String {
        let Self { name, target, .. } = self;
        format!(
            "set -e\numask 077\nf=\"$SIGN_IN_DIRECTORY/{name}\"\nt=\"{target}\"\n\
             if [ -e \"$t\" ] && [ ! -e \"$f.placed\" ]; then exit 0; fi\n\
             mkdir -p \"${{t%/*}}\"\ncp \"$f\" \"$t.new\"\nmv \"$t.new\" \"$t\"\n: >\"$f.placed\"\n"
        )
    }

    /// Takes it back, unless something else took its place.
    #[must_use]
    pub fn remove(&self) -> String {
        let Self { name, target, .. } = self;
        let is_same = self.identity.map_or_else(
            || "cmp -s \"$f\" \"$t\"".to_owned(),
            |identity| {
                format!(
                    "grep -qF -e \"$(cat \"$SIGN_IN_DIRECTORY/{identity}\")\" \"$t\" 2>/dev/null"
                )
            },
        );
        format!(
            "f=\"$SIGN_IN_DIRECTORY/{name}\"\nt=\"{target}\"\n\
             if [ -e \"$f.placed\" ] && {is_same}; then rm -f \"$t\"; fi\nrm -f \"$f.placed\"\n"
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::Path;

    fn run(home: &Path, script: &str) {
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .env("HOME", home)
            .env("SIGN_IN_DIRECTORY", home.join("pack"))
            .status();
        assert!(status.expect("shell").success(), "{script}");
    }

    #[test]
    fn a_file_is_placed_and_taken_back_and_the_users_own_stays() {
        let home = tempfile::tempdir().expect("directory");
        let home = home.path();
        std::fs::create_dir(home.join("pack")).expect("pack");
        std::fs::write(home.join("pack/key"), "secret").expect("key");
        std::fs::write(home.join("pack/account"), "account-1").expect("account");
        let target = home.join("a b/key");
        let read = || std::fs::read_to_string(&target).ok();
        let plain = PlacedFile {
            name: "key",
            target: "$HOME/a b/key",
            identity: None,
        };
        run(home, &plain.place());
        run(home, &plain.place());
        assert_eq!(read().as_deref(), Some("secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&target).expect("file").permissions();
            assert_eq!(mode.mode() & 0o077, 0, "others could read it");
        }
        run(home, &plain.remove());
        assert_eq!(read(), None);

        // One that was changed since is the user's.
        run(home, &plain.place());
        std::fs::write(&target, "mine").expect("changed");
        run(home, &plain.remove());
        assert_eq!(read().as_deref(), Some("mine"));
        run(home, &plain.place());
        run(home, &plain.remove());
        assert_eq!(read().as_deref(), Some("mine"));
        std::fs::remove_file(&target).expect("removed");

        // One that its agent renewed is still the same sign-in.
        let renewed = PlacedFile {
            identity: Some("account"),
            ..plain
        };
        run(home, &renewed.place());
        std::fs::write(&target, "newer secret of account-1").expect("renewed");
        run(home, &renewed.remove());
        assert_eq!(read(), None);
        run(home, &renewed.place());
        std::fs::write(&target, "secret of account-2").expect("another");
        run(home, &renewed.remove());
        assert_eq!(read().as_deref(), Some("secret of account-2"));
    }
}
