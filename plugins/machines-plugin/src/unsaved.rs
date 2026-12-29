//! Work in a machine's checkouts that is nowhere else yet.
use crate::{providers::Provider, setup};
use bcode_machine_models::Machine;
use std::{fmt::Write as _, time::Duration};

const LIMIT: Duration = Duration::from_secs(30);

/// Prints changed files, commits that no remote has, stashes and the directory of each checkout.
const LOOK: &str = concat!(
    include_str!("checkouts.sh"),
    r#"cd
checkouts all | while IFS= read -r at; do
    changed=$(git -C "$at" status --porcelain 2>/dev/null </dev/null | wc -l)
    commits=$(git -C "$at" rev-list HEAD --branches --not --remotes 2>/dev/null </dev/null | wc -l)
    stashes=$(git -C "$at" stash list 2>/dev/null </dev/null | wc -l)
    echo $changed $commits $stashes "$at"
done"#
);

/// The work in checkouts that would be lost with the machine, one line for each checkout that has
/// some. Empty when none has.
pub async fn on(provider: &Provider<'_>, machine: &Machine) -> Result<String, String> {
    let command = setup::login(LOOK);
    let answer = setup::remote(provider, machine, &command, &[]);
    let output = tokio::time::timeout(LIMIT, answer)
        .await
        .unwrap_or_else(|_| Err(format!("{} did not answer", machine.name)))?;
    Ok(described(&output))
}

/// Prints the checkouts in which something changed since the work of another machine was put there.
/// Without a note of that time, all with work that is nowhere else.
const LOOK_SINCE: &str = concat!(
    include_str!("checkouts.sh"),
    r#"cd
restored=${XDG_STATE_HOME:-$HOME/.local/state}/bcode/restored
newer=-newer
# When something was put there, whatever time it has.
! find . -prune -cnewer . >/dev/null 2>&1 || newer=-cnewer
checkouts all | while IFS= read -r at; do
    if [ -e "$restored" ]; then
        log=$(git -C "$at" rev-parse --absolute-git-dir 2>/dev/null </dev/null)/logs/HEAD
        found=$(find "$at" "$log" -name .git -prune -o ! -type d $newer "$restored" -print 2>/dev/null | head -n 1)
    else
        found=$(git -C "$at" status --porcelain 2>/dev/null </dev/null | head -n 1)
    fi
    [ -z "$found" ] || echo "changed $at"
done"#
);

/// Whether somebody did something in the checkouts of a machine that has the work of another one, since
/// that was put there.
pub async fn since_restored(provider: &Provider<'_>, machine: &Machine) -> Result<bool, String> {
    let command = setup::login(LOOK_SINCE);
    let answer = setup::remote(provider, machine, &command, &[]);
    let output = tokio::time::timeout(LIMIT, answer)
        .await
        .unwrap_or_else(|_| Err(format!("{} did not answer", machine.name)))?;
    Ok(output.lines().any(|line| line.starts_with("changed ")))
}

/// A directory of a machine for people. One in its home directory is told from there.
pub fn placed(directory: &str) -> String {
    if directory.starts_with('/') {
        directory.to_owned()
    } else {
        format!("~/{directory}")
    }
}

fn described(output: &str) -> String {
    let mut text = String::new();
    for line in output.lines() {
        let mut parts = line.splitn(4, ' ');
        let mut count = || parts.next().and_then(|part| part.parse::<u64>().ok());
        let (Some(changed), Some(commits), Some(stashes)) = (count(), count(), count()) else {
            // A login shell may print something of its own.
            continue;
        };
        let Some(directory) = parts.next() else {
            continue;
        };
        let found: Vec<_> = [
            (commits, "commit"),
            (changed, "changed file"),
            (stashes, "stash"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| match (count, what) {
            (1, _) => format!("1 {what}"),
            (_, "stash") => format!("{count} stashes"),
            _ => format!("{count} {what}s"),
        })
        .collect();
        if !found.is_empty() {
            // Text from a machine must not control this terminal.
            let directory = directory.replace(char::is_control, " ");
            let _ = write!(text, "\n  {}: {}", placed(&directory), found.join(", "));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, process::Command};

    fn sh(home: &Path, script: &str) -> String {
        let output = Command::new("sh")
            .args(["-ec", script])
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home)
            .output()
            .expect("shell");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("text")
    }

    #[test]
    fn only_work_that_no_remote_has_is_named() {
        let home = tempfile::tempdir().expect("home");
        let home = home.path();
        sh(
            home,
            r#"
            commit() { git -C "$1" -c user.name=a -c user.email=a@b commit -q --allow-empty -m "$2"; }
            git init -q --bare .origin
            git clone -q .origin pushed 2>/dev/null
            commit pushed one
            git -C pushed push -q origin HEAD 2>/dev/null
            git clone -q .origin "work/two words" 2>/dev/null
            commit "work/two words" two
            commit "work/two words" three
            echo >"work/two words/file"
            git init -q .cache/tool
            echo >.cache/tool/file
            "#,
        );
        let found = described(&sh(home, LOOK));
        assert_eq!(found, "\n  ~/work/two words: 2 commits, 1 changed file");
    }

    #[test]
    fn worktrees_count_wherever_they_are() {
        let directory = tempfile::tempdir().expect("directory");
        let home = directory.path().join("home");
        std::fs::create_dir(&home).expect("home");
        sh(
            &home,
            r#"
            git init -q --bare .origin
            git clone -q .origin web 2>/dev/null
            cd web
            git -c user.name=a -c user.email=a@b commit -q --allow-empty -m one
            git push -q origin HEAD 2>/dev/null
            for at in .claude/worktrees/x a/b/c/d/deep ../../outside gone; do
                git worktree add -q --detach "$at"
                echo >"$at/file"
            done
            rm -r gone
            "#,
        );
        let found = described(&sh(&home, LOOK));
        let outside = directory.path().canonicalize().expect("path");
        let outside = outside.join("outside").display().to_string();
        for at in ["~/web/.claude/worktrees/x", "~/web/a/b/c/d/deep", &outside] {
            assert!(
                found.contains(&format!("\n  {at}: 1 changed file")),
                "{found}"
            );
        }
        assert!(!found.contains("gone"), "{found}");
    }

    #[test]
    fn a_home_directory_can_be_a_checkout_itself() {
        let home = tempfile::tempdir().expect("home");
        let home = home.path();
        sh(
            home,
            "git init -q; echo >dots; git init -q inner; echo >inner/file",
        );
        let found = described(&sh(home, LOOK));
        // Git shows the checkout inside as one new directory.
        assert!(found.contains("\n  ~/.: 2 changed files"), "{found}");
        assert!(found.contains("\n  ~/inner: 1 changed file"), "{found}");
    }

    #[test]
    fn a_machine_cannot_write_to_the_terminal() {
        assert_eq!(
            described("Welcome!\n1 0 2 a\u{1b}[2J\n0 0 0 b"),
            "\n  ~/a [2J: 1 changed file, 2 stashes"
        );
    }
}
