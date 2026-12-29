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

/// Defines `replace FILE` for a shell, which has the file contain what is on standard input.
///
/// All of it is written beside the file first, so that nothing is lost when that fails. The file keeps its
/// mode, and stays where a link leads to it.
pub const REPLACE: &str = r#"replace() {
    r=$1
    while [ -L "$r" ]; do
        l=$(readlink "$r")
        case $l in /*) r=$l ;; *) r=${r%/*}/$l ;; esac
    done
    rm -f "$r.bcode-new"
    if [ -e "$r" ]; then cp -p "$r" "$r.bcode-new" || return 1; fi
    cat >"$r.bcode-new" && mv -f "$r.bcode-new" "$r"
}
"#;

/// Defines `noted_at FILE` for a shell, which sets `t` to the path in that file.
///
/// Scripts that place something note where, as the variables that the path is made of may change until it
/// is taken back. An earlier version did not, and then `t` stays as it is.
pub const NOTED_AT: &str = r#"noted_at() { if [ -s "$1" ]; then t=$(cat "$1"); fi; }
"#;

impl PlacedFile<'_> {
    /// Whether the target is still the sign-in of the pack.
    fn is_same(&self) -> String {
        self.identity.map_or_else(
            || "cmp -s \"$f\" \"$t\"".to_owned(),
            |identity| format!("grep -qF -f \"$SIGN_IN_DIRECTORY/{identity}\" \"$t\" 2>/dev/null"),
        )
    }

    /// Puts it there, unless the user has a file of their own, whose path is in `$SIGN_IN_DIRECTORY/kept`
    /// then. That it does is noted before, so that it can be taken back wherever this breaks off.
    #[must_use]
    pub fn place(&self) -> String {
        let Self { name, target, .. } = self;
        let is_same = self.is_same();
        format!(
            r#"set -e
umask 077
{NOTED_AT}f="$SIGN_IN_DIRECTORY/{name}"
t="{target}"
noted_at "$f.placed"
if [ -e "$t" ] || [ -L "$t" ]; then
    if [ ! -e "$f.placed" ] || ! {is_same}; then
        printf '%s\n' "$t" >"$SIGN_IN_DIRECTORY/kept"
        exit 0
    fi
fi
[ -d "${{t%/*}}" ] || : >"$f.made"
printf '%s\n' "$t" >"$f.placed"
mkdir -p "${{t%/*}}"
cp "$f" "$t.bcode-new"
mv -f "$t.bcode-new" "$t"
"#
        )
    }

    /// Takes it back, unless something else took its place. The path of what stays then is added to
    /// `$SIGN_IN_DIRECTORY/kept`, as it may still have something of the sign-in in it, and that of a newer
    /// sign-in of the same account, which goes, to `$SIGN_IN_DIRECTORY/gone`.
    #[must_use]
    pub fn remove(&self) -> String {
        let Self { name, target, .. } = self;
        let is_same = self.is_same();
        format!(
            r#"{NOTED_AT}f="$SIGN_IN_DIRECTORY/{name}"
t="{target}"
noted_at "$f.placed"
if [ -e "$f.placed" ]; then
    rm -f "$t.bcode-new" || exit 1
    if [ -e "$t" ] && ! {is_same}; then
        printf '%s\n' "$t" >>"$SIGN_IN_DIRECTORY/kept"
    else
        if [ -e "$t" ] && ! cmp -s "$f" "$t"; then
            printf '%s\n' "$t" >>"$SIGN_IN_DIRECTORY/gone" || exit 1
        fi
        rm -f "$t" || exit 1
        if [ -e "$f.made" ]; then rmdir "${{t%/*}}" 2>/dev/null || :; fi
        rm -f "$f.placed" "$f.made"
    fi
fi
"#
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::Path;

    fn run(home: &Path, script: &str) {
        run_with(home, None, script);
    }

    fn run_with(home: &Path, agent: Option<&Path>, script: &str) {
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .env("HOME", home)
            .envs(agent.map(|agent| ("AGENT_HOME", agent)))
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
        assert!(!home.join("a b").exists());
        // The user's own that came where placing it broke off is not replaced.
        std::fs::write(home.join("pack/key.placed"), "").expect("noted");
        std::fs::create_dir(home.join("a b")).expect("directory");
        std::fs::write(&target, "own").expect("own");
        run(home, &plain.place());
        run(home, &plain.remove());
        assert_eq!(read().as_deref(), Some("own"));
        std::fs::remove_file(&target).expect("removed");
        std::fs::remove_file(home.join("pack/kept")).expect("told");

        // One that was changed since is the user's.
        run(home, &plain.place());
        std::fs::write(&target, "mine").expect("changed");
        run(home, &plain.remove());
        assert_eq!(read().as_deref(), Some("mine"));
        let kept = std::fs::read_to_string(home.join("pack/kept")).expect("told");
        assert_eq!(kept, format!("{}\n", target.display()));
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
        // It may have been the user who signed in, so that is told.
        let gone = std::fs::read_to_string(home.join("pack/gone")).expect("told");
        assert_eq!(gone, format!("{}\n", target.display()));
        run(home, &renewed.place());
        std::fs::write(&target, "secret of account-2").expect("another");
        run(home, &renewed.remove());
        assert_eq!(read().as_deref(), Some("secret of account-2"));
    }

    #[test]
    fn a_file_is_taken_back_from_where_it_was_placed() {
        let home = tempfile::tempdir().expect("directory");
        let home = home.path();
        std::fs::create_dir(home.join("pack")).expect("pack");
        std::fs::write(home.join("pack/key"), "secret").expect("key");
        let file = PlacedFile {
            name: "key",
            target: "${AGENT_HOME:-$HOME/.agent}/key",
            identity: None,
        };
        let (one, two) = (home.join("one"), home.join("two"));
        for later in [None, Some(&*two)] {
            run_with(home, Some(&one), &file.place());
            assert!(one.join("key").exists());
            run_with(home, later, &file.remove());
            assert!(!one.exists());
        }
        // An earlier version only noted that it placed it.
        run_with(home, Some(&one), &file.place());
        std::fs::write(home.join("pack/key.placed"), "").expect("noted");
        run_with(home, Some(&one), &file.remove());
        assert!(!one.join("key").exists());
    }
}
