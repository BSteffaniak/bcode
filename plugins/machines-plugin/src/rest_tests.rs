use super::*;
use crate::{
    find::tests::{Fake, Fakes, machine},
    work::Work,
};
use bcode_session_models::SessionId;
use std::{os::unix::fs::PermissionsExt as _, path::Path};

const NOW: u64 = 1_800_000_000;
const HOUR: u64 = 60 * 60;
const NOTHING: [&str; 0] = [];
const WAITS: &str = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10";
const OTHER: &str = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a11";

/// Stands in for a machine's Bcode, which tells what the files `states` and `limits` say.
const BCODE: &str = r#"#!/bin/sh
echo "$*" >>"$HOME/asked"
case "$1 $2" in
"session list")
    while read -r id state; do
        printf '{"parent_id":null,"id":"%s","updated_at_ms":1}\n' "$id"
    done <"$HOME/states" ;;
"session activity") sed -n "s/^$3 \(.*\)/$3\t[\"\1\"]/p" "$HOME/states" ;;
"session limits") cat "$HOME/limits" ;;
esac
"#;

/// The home directory of a machine, and what this computer remembers.
struct There {
    directory: tempfile::TempDir,
}

impl There {
    fn new() -> Self {
        let there = Self {
            directory: tempfile::tempdir().expect("directory"),
        };
        std::fs::create_dir(there.home().join("bin")).expect("bin");
        there.program("bin/bcode", BCODE);
        there.program("bin/ps", "#!/bin/sh\ncat \"$HOME/programs\"\n");
        // Whatever the login shell of this computer sets, only these are found.
        there.program(
            "shell",
            "#!/bin/sh\nPATH=\"$HOME/bin:$PATH\"\nexport PATH\nexec sh -c \"$2\"\n",
        );
        there.program(
            ".local/state/bcode/work/save",
            "#!/bin/sh\necho saved >>\"$HOME/asked\"\n",
        );
        there.write("programs", "?\n");
        there.waits_until(Some(NOW + HOUR));
        record::use_directory(there.home().join("records"));
        there
    }

    fn home(&self) -> &Path {
        self.directory.path()
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.home().join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, text).expect("written");
    }

    fn program(&self, name: &str, text: &str) {
        self.write(name, text);
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(self.home().join(name), mode).expect("mode");
    }

    /// One session waits for a limit that is reset at this time.
    fn waits_until(&self, until: Option<u64>) {
        let at = until.map_or_else(|| "null".to_owned(), |until| format!("{until}000"));
        self.write("states", &format!("{WAITS} limit_wait\n{OTHER} idle\n"));
        self.write(
            "limits",
            &format!(
                r#"[{{"continues_at_ms":{},"limit":null,"resets_at_ms":{at},"session_id":"{WAITS}"}}]"#,
                format_args!("{}000", until.unwrap_or(NOW + HOUR))
            ),
        );
    }

    /// What Bcode there was asked since the last time, apart from what it only tells.
    fn asked(&self) -> Vec<String> {
        let path = self.home().join("asked");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines()
            .filter(|line| !line.starts_with("session "))
            .map(str::to_owned)
            .collect()
    }

    fn fakes(&self, disposable: bool) -> Fakes {
        let home = self.home().display();
        Fakes::new([(
            "one",
            Fake {
                machines: vec![machine("a", "web")],
                reach: vec![
                    "-c".to_owned(),
                    format!(
                        "HOME='{home}' SHELL='{home}/shell'; export HOME SHELL; \
                         unset XDG_STATE_HOME; eval \"$0\""
                    ),
                ],
                disposable,
                ..Fake::default()
            },
        )])
    }
}

fn record() -> Record {
    record::load("one", &machine("a", "web")).expect("record")
}

async fn look_at(fakes: &Fakes, now: u64) -> Vec<String> {
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let settings = Settings::default();
    fakes.asked();
    look(
        &client,
        &fakes.providers(),
        &settings,
        "plugin.one",
        "a",
        now,
    )
    .await
    .expect("looked");
    let mut asked = fakes.asked();
    asked.retain(|asked| {
        ["start", "stop", "delete"]
            .iter()
            .any(|does| asked.ends_with(does))
    });
    asked
}

fn limited(until: u64) -> Limited {
    Limited {
        id: WAITS.parse::<SessionId>().expect("id"),
        until,
    }
}

#[test]
fn only_a_machine_on_which_all_wait_for_long_rests() {
    let waits = |untils: &[u64]| InUse {
        limited: untils.iter().copied().map(limited).collect(),
        ..InUse::default()
    };
    let until = |in_use: &InUse| rest_of(in_use, NOW).map(|resting| resting.until);
    assert_eq!(
        until(&waits(&[NOW + 2 * HOUR, NOW + HOUR])),
        Some(NOW + HOUR)
    );
    assert_eq!(until(&InUse::default()), None);
    assert_eq!(until(&waits(&[NOW + 60])), None, "not worth it");
    assert_eq!(until(&waits(&[NOW + HOUR, 0])), None, "one is not known");
    let id = limited(0).id;
    let works = InUse {
        working: vec![id],
        ..waits(&[NOW + HOUR])
    };
    let shown = InUse {
        shown: Some(id),
        ..waits(&[NOW + HOUR])
    };
    assert_eq!((until(&works), until(&shown)), (None, None));
    assert_eq!(until_reset(&waits(&[NOW]), NOW), None);
}

#[test]
fn a_machine_is_looked_at_while_that_is_of_use() {
    let mut record = Record {
        plugin: Some("plugin.one".to_owned()),
        may_rest_until: Some(NOW + HOUR),
        ..Record::default()
    };
    assert!(is_watched(&record, NOW) && !is_watched(&record, NOW + HOUR));
    assert_eq!(due(&record, None), 0);
    assert_eq!(due(&record, Some(NOW)), NOW + LOOK);
    record.resting = Some(Resting {
        until: NOW + 5 * HOUR,
        sessions: Vec::new(),
    });
    assert_eq!(due(&record, Some(NOW)), NOW + 5 * HOUR);
    assert!(is_watched(&record, NOW + 6 * HOUR), "it is started late");
    assert!(!is_watched(&record, NOW + 5 * HOUR + LATE));
    record.moving = Some(InUse::default());
    assert!(!is_watched(&record, NOW), "its work moves on");
}

#[tokio::test]
async fn a_machine_is_off_until_the_limit_is_reset() {
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = machine("a", "web");
    record::save(provider, &web, &Record::default()).expect("saved");
    assert_eq!(note(&Settings::default(), provider, &web, NOW), Ok(true));

    // Somebody uses it: a terminal there, or a program here.
    there.write("programs", "?\npts/0\n");
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    there.write("programs", "?\n");
    let used = using("one", "a").expect("used");
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    drop(used);
    // An agent works, or nobody knows when the limit is reset.
    there.write(
        "states",
        &format!("{WAITS} limit_wait\n{OTHER} permission_wait\n"),
    );
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    there.waits_until(None);
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    assert_eq!(record().resting, None);

    there.waits_until(Some(NOW + HOUR));
    assert_eq!(look_at(&fakes, NOW).await, ["plugin.one stop"]);
    let resting = Resting {
        until: NOW + HOUR,
        sessions: vec![limited(NOW + HOUR)],
    };
    assert_eq!(record().resting, Some(resting));
    assert_eq!(there.asked(), NOTHING, "Bcode there still waits");
    assert_eq!(look_at(&fakes, NOW + HOUR - 1).await, NOTHING);

    assert_eq!(look_at(&fakes, NOW + HOUR).await, ["plugin.one start"]);
    assert_eq!(record().resting, None);
    assert_eq!(there.asked().last().expect("asked"), "server start");

    // One that the user stops stays off.
    stays_off(provider, &web).expect("noted");
    assert!(!is_watched(&record(), NOW));
}

#[tokio::test]
async fn a_machine_that_was_started_meanwhile_is_left_running() {
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let record = Record {
        resting: Some(Resting {
            until: NOW,
            sessions: Vec::new(),
        }),
        ..Record::default()
    };
    record::save(providers.all().await[0], &machine("a", "web"), &record).expect("saved");
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    assert_eq!(self::record().resting, None);
    assert_eq!(there.asked(), ["server start"]);
}

#[tokio::test]
async fn a_machine_that_keeps_nothing_saves_its_work_until_the_reset() {
    let there = There::new();
    let fakes = there.fakes(true);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = machine("a", "web");
    let mut before = Record {
        work: Some(Work {
            provider: "one".to_owned(),
            machine: "a".to_owned(),
            name: "web".to_owned(),
            file: "work/one-a.tar.gz".to_owned(),
            ends: NOW + 2 * HOUR,
        }),
        ..Record::default()
    };
    record::save(provider, &web, &before).expect("saved");
    let settings = Settings::default();
    // Its work would be lost.
    assert_eq!(note(&settings, provider, &web, NOW), Ok(false));
    before.moves_on = true;
    record::save(provider, &web, &before).expect("saved");
    assert_eq!(note(&settings, provider, &web, NOW), Ok(true));

    assert_eq!(look_at(&fakes, NOW).await, ["plugin.one delete"]);
    assert_eq!(there.asked(), ["server stop", "saved"]);
    let after = record();
    let resting = after.resting.clone().expect("resting");
    assert_eq!(resting.until, NOW + HOUR);
    assert_eq!(after.moving.expect("moving").limited, resting.sessions);
    // Until then nothing else happens.
    let client = BcodeClient::default_endpoint_without_runtime_context();
    carry::hand_over(&client, &providers, &settings, "one", "a", None, NOW + 1)
        .await
        .expect("waits");
    let asked = fakes.asked();
    assert!(!asked.iter().any(|asked| asked.ends_with("create")));
}
