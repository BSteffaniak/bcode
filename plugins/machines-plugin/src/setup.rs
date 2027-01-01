//! Preparing a machine: Bcode, the user's files, its own broker identity, then the user's script.
use crate::{
    channel::MOST_INPUT,
    claude::{self, SignIn},
    config::{self, BrokerConfig, MachinesConfig},
    ending::Agreed,
    github,
    providers::{Provider, seconds},
    put::{Put, begins},
    record,
    share::{self, Share},
    sign_ins::{bring::Bringing, place},
};
use bcode_broker_models::BrokerGrantRequest;
use bcode_machine_models::Machine;
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    path::{Component, Path},
    process::Stdio,
};
use tokio::{io::AsyncWriteExt as _, process::Command};

/// The machine's broker identity, on the machine.
const IDENTITY: &str = "\"$HOME/.config/bcode/auth-broker-device.json\"";
/// A new one, until the broker knows it.
const NEW_IDENTITY: &str = "\"$HOME/.config/bcode/auth-broker-device.new.json\"";

/// Quote one word for a POSIX shell.
#[must_use]
pub fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The user's command line, in the machine's login shell.
pub fn login_shell(command: &str) -> String {
    format!("exec \"${{SHELL:-sh}}\" -lc {}", quote(command))
}

/// The same, after what a POSIX shell does before, which contains no single quotes. A mark follows
/// the last of what the command prints as errors. What comes then is of the connection, see
/// [`crate::channel::Errors`].
pub fn login_shell_after(before: &str, command: &str) -> String {
    let mark = crate::channel::MARK_ERRORS;
    // A word of its own instead of quotes within quotes, which shells read differently.
    format!(
        "exec sh -c '{before}\"${{SHELL:-sh}}\" -lc \"$1\"; s=$?; {}; exit \"$s\"' sh {}",
        mark.replace('\'', "\""),
        quote(command)
    )
}

/// Where programs are usually installed. A login shell may leave these out for a command over SSH,
/// as fish does with nix-darwin.
const PROGRAMS: &str = "$HOME/.local/bin:$HOME/.nix-profile/bin";
#[cfg(not(test))]
const PROGRAMS_FOR_ALL: &str = ":/etc/profiles/per-user/$(id -un)/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/opt/homebrew/bin:/usr/local/bin";
/// Tests must not find what the computer that runs them has, such as its Bcode.
#[cfg(test)]
const PROGRAMS_FOR_ALL: &str = "";

/// A POSIX command line that sees the environment of the machine's login shell, whichever shell
/// that is, and finds a Bcode installed by this plugin or in a usual place.
#[must_use]
pub fn login(command: &str) -> String {
    use base64::Engine as _;
    let command = format!("PATH=\"$PATH:{PROGRAMS}{PROGRAMS_FOR_ALL}\"; export PATH; {command}");
    // Shells disagree on quoting, but not about letters and digits.
    let command = base64::engine::general_purpose::STANDARD.encode(command);
    // Where it cannot be decoded, nothing runs and that is a failure.
    login_shell(&format!(
        "exec sh -c 'bcode_command=$(echo {command} | base64 -d) && eval \"$bcode_command\"'"
    ))
}

/// Run a command line on the machine without input for at most `limit`. Returns what it printed until
/// then, and why that is not all of it, if so.
///
/// # Errors
/// Fails when it printed nothing at all.
pub async fn remote_within(
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    limit: std::time::Duration,
) -> Result<(String, Option<String>), String> {
    let mut output = Vec::new();
    let answer = async {
        let mut channel = match provider.channels.take(&machine.id) {
            Some(channel) => channel,
            None => (provider.channels).open(&provider.reach(&machine.id, false).await?)?,
        };
        let Some(succeeded) = channel.run_into(command, &[], &mut output).await else {
            let words = channel.last_words().await;
            let words = words.map_or_else(String::new, |words| format!(": {words}"));
            return Err(format!("the connection ended{words}"));
        };
        provider.channels.put(&machine.id, channel);
        if succeeded {
            Ok(())
        } else {
            Err("a command failed there".to_owned())
        }
    };
    let ended = tokio::time::timeout(limit, answer).await;
    let ended = ended.unwrap_or_else(|_| Err(format!("did not answer within {}", seconds(limit))));
    let output = String::from_utf8_lossy(&output).into_owned();
    match ended {
        Ok(()) => Ok((output, None)),
        Err(problem) if output.trim().is_empty() => Err(problem),
        Err(problem) => Ok((output, Some(problem))),
    }
}

/// Run a shell command line on the machine and return what it prints.
pub async fn remote(
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: &[u8],
) -> Result<String, String> {
    #[cfg(test)]
    breaks::begins(&machine.id)?;
    let done = remote_now(provider, machine, command, input).await;
    #[cfg(test)]
    breaks::meanwhile().await;
    #[cfg(test)]
    breaks::ends(&machine.id)?;
    done
}

/// What a test has go wrong, at the step of its choice: a command on a machine, or a question to a
/// provider.
#[cfg(test)]
pub mod breaks {
    use std::{
        cell::{Cell, RefCell},
        path::PathBuf,
        time::Duration,
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Fault {
        /// The connection ends before the command arrives, or before its answer does.
        Unsent,
        Unanswered,
        /// Bcode there fails.
        Bcode,
        /// The provider fails before it does something, or after that.
        Refused,
        Silent,
        /// The machine is gone all at once.
        Gone(&'static str),
    }

    #[derive(Clone, Debug)]
    pub struct Breaks {
        pub fault: Option<Fault>,
        /// Which step, from 0 on, and how many of those after it.
        pub at: usize,
        pub lasts: usize,
        /// The machine alone, where it is one.
        pub on: Option<&'static str>,
        pub steps: usize,
        pub homes: PathBuf,
        /// Machines that no command reaches any more.
        pub gone: Vec<String>,
        /// What went wrong.
        pub did: Vec<String>,
    }

    /// What changes something at a provider.
    const CHANGES: [&str; 5] = ["create-once", "start", "stop", "extend", "delete"];

    thread_local! {
        pub static NOW: RefCell<Option<Breaks>> = const { RefCell::new(None) };
    }

    impl Breaks {
        fn is_now(&self) -> bool {
            // This step was counted already.
            let step = self.steps - 1;
            (self.at..=self.at + self.lasts).contains(&step)
        }
    }

    fn with(on: &str, faults: &[Fault], what: impl FnOnce(&mut Breaks) -> bool) -> bool {
        NOW.with_borrow_mut(|breaks| {
            breaks.as_mut().is_some_and(|breaks| {
                let is_meant = breaks.fault.is_some_and(|fault| faults.contains(&fault))
                    && breaks.on.is_none_or(|it| it == on);
                what(breaks) && is_meant && breaks.is_now()
            })
        })
    }

    fn note(what: String) {
        NOW.with_borrow_mut(|breaks| breaks.as_mut().expect("breaks").did.push(what));
    }

    pub fn begins(id: &str) -> Result<(), String> {
        let counts = |breaks: &mut Breaks| {
            let fault = breaks.fault;
            let is_remote = matches!(
                fault,
                None | Some(Fault::Unsent | Fault::Unanswered | Fault::Bcode)
            );
            breaks.steps += usize::from(is_remote && breaks.on.is_none_or(|it| it == id));
            is_remote && breaks.steps > 0
        };
        let is_gone = NOW.with_borrow(|it| {
            it.as_ref()
                .is_some_and(|breaks| breaks.gone.iter().any(|gone| gone == id))
        });
        if is_gone {
            return Err("the connection ended".to_owned());
        }
        if with(id, &[Fault::Unsent, Fault::Bcode], counts) {
            let homes = NOW.with_borrow(|it| {
                let breaks = it.as_ref().expect("breaks");
                (breaks.fault == Some(Fault::Bcode)).then(|| breaks.homes.clone())
            });
            note(format!("command on {id}"));
            let Some(homes) = homes else {
                return Err("the connection ended".to_owned());
            };
            std::fs::write(homes.join(id).join("broken"), "").expect("written");
        }
        Ok(())
    }

    pub fn ends(id: &str) -> Result<(), String> {
        if with(id, &[Fault::Bcode], |breaks| breaks.steps > 0) {
            let homes = NOW.with_borrow(|it| it.as_ref().expect("breaks").homes.clone());
            let _ = std::fs::remove_file(homes.join(id).join("broken"));
        }
        if with(id, &[Fault::Unanswered], |breaks| breaks.steps > 0) {
            note(format!("answer of {id}"));
            return Err("the connection ended before it answered".to_owned());
        }
        Ok(())
    }

    /// The user does something after so many commands were answered.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Meanwhile {
        After(usize),
        Now,
    }

    thread_local! {
        pub static USER: Cell<Option<Meanwhile>> = const { Cell::new(None) };
    }

    /// Whoever sent this command goes on when the user is done, or waits for something of it.
    async fn waits() {
        for _ in 0..600 {
            if USER.get() != Some(Meanwhile::Now) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn meanwhile() {
        match USER.get() {
            Some(Meanwhile::After(0)) => {
                USER.set(Some(Meanwhile::Now));
                waits().await;
            }
            Some(Meanwhile::After(count)) => USER.set(Some(Meanwhile::After(count - 1))),
            Some(Meanwhile::Now) | None => {}
        }
    }

    /// No command reaches this machine any more.
    pub fn is_gone(id: &str) {
        NOW.with_borrow_mut(|it| {
            it.as_mut().expect("breaks").gone.push(id.to_owned());
        });
    }

    /// The same for a question to a provider. Returns what goes wrong with it.
    /// Steps at which it would be the same as another fault, or none, are not counted.
    pub fn asks(operation: &str, is_there: impl Fn(&str) -> bool) -> Option<Fault> {
        NOW.with_borrow_mut(|breaks| {
            let breaks = breaks.as_mut()?;
            let fault = breaks.fault?;
            let is_meant = match fault {
                Fault::Refused => true,
                Fault::Silent => CHANGES.contains(&operation),
                Fault::Gone(id) => is_there(id),
                Fault::Unsent | Fault::Unanswered | Fault::Bcode => false,
            };
            if !is_meant {
                return None;
            }
            breaks.steps += 1;
            breaks.is_now().then(|| {
                breaks.did.push(operation.to_owned());
                fault
            })
        })
    }
}

async fn remote_now(
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: &[u8],
) -> Result<String, String> {
    if input.len() > MOST_INPUT {
        return remote_alone(provider, machine, command, input).await;
    }
    let mut channel = match provider.channels.take(&machine.id) {
        Some(channel) => channel,
        None => (provider.channels).open(&provider.reach(&machine.id, false).await?)?,
    };
    let Some((succeeded, output)) = channel.run(command, input).await else {
        let ended = format!("the connection to {} ended", machine.name);
        return Err(match channel.last_words().await {
            Some(words) => format!("{ended}: {words}"),
            None => ended,
        });
    };
    provider.channels.put(&machine.id, channel);
    if !succeeded {
        return Err(format!("a command failed on {}", machine.name));
    }
    String::from_utf8(output).map_err(|_| "unexpected output from the machine".to_owned())
}

/// As `remote`, over a connection of its own.
async fn remote_alone(
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: &[u8],
) -> Result<String, String> {
    let reach = provider.reach(&machine.id, false).await?;
    let mut child = Command::new(&reach.program)
        .args(&reach.args)
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if provider.channels.are_quiet() {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("could not run {}: {error}", reach.program))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that ends without reading its input reports its own failure.
        let _ = stdin.write_all(input).await;
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("a command failed on {}", machine.name));
    }
    String::from_utf8(output.stdout).map_err(|_| "unexpected output from the machine".to_owned())
}

/// This Bcode. Tests put a program beside the device's file instead.
fn own_program(device: &Path) -> std::io::Result<std::path::PathBuf> {
    if cfg!(test) {
        Ok(device.with_extension("sh"))
    } else {
        std::env::current_exe()
    }
}

/// Run this Bcode's own broker commands as the owner.
async fn broker(broker: &BrokerConfig, arguments: &[&str]) -> Result<(), String> {
    let output =
        Command::new(own_program(&broker.owner_device).map_err(|error| error.to_string())?)
            .args(["auth-broker", "machines", "--device"])
            .arg(config::local_path(&broker.owner_device)?)
            .args(arguments)
            .stdin(Stdio::null())
            // Whoever waits for it may give up.
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "auth broker: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// Let the machine with this key use these credentials, in place of what it could use before.
async fn admit(
    provider: &Provider<'_>,
    machine: &Machine,
    settings: &BrokerConfig,
    name: &str,
    key: &str,
    credentials: &[&String],
) -> Result<(), String> {
    if settings.is_own {
        let request = BrokerGrantRequest {
            name: name.to_owned(),
            public_key: key.to_owned(),
            credentials: credentials.iter().copied().cloned().collect(),
            daily_tokens: settings.daily_tokens,
            route: provider.route(&machine.id),
        };
        return provider.admit(request).await;
    }
    let mut arguments = vec!["add", name, "--public-key", key];
    for credential in credentials {
        arguments.extend(["--allow", credential.as_str()]);
    }
    let limit = settings.daily_tokens.map(|tokens| tokens.to_string());
    if let Some(limit) = &limit {
        arguments.extend(["--daily-tokens", limit]);
    }
    broker(settings, &arguments).await
}

/// Send a machine the user's files, settings and sign-ins, which needs no Bcode there. A computer the
/// user already had only gets what is set for it. The sign-in of Claude Code says whether it takes the
/// place of one that such a computer has of its own.
pub async fn send(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
    share: &Share,
    sign_in: Option<(&SignIn, bool)>,
) -> Result<(), String> {
    let own = provider.info.existing;
    // Before anything adds its own settings beside those in the files.
    if !config.files.is_empty() {
        let files = home_paths("files", &config.files)?;
        let home = std::env::home_dir().ok_or("the home directory is unknown")?;
        let archive = archive(&home, &files).await?;
        put_files(provider, machine, &files, &archive).await?;
    }
    // A copied machine loses what the original had, also when it gets nothing itself.
    if !own || !share.is_empty() {
        share.send(provider, machine, &Agreed::All).await?;
    }
    if let Some((sign_in, any)) = sign_in {
        claude::apply_over(provider, machine, sign_in, any).await?;
    }
    Ok(())
}

/// Put an archive with these files into the home directory there.
pub async fn put_files(
    provider: &Provider<'_>,
    machine: &Machine,
    files: &[&str],
    archive: &[u8],
) -> Result<(), String> {
    let Some(put) = Put::on(provider, machine)? else {
        let unpack = login(&unpack_command(files));
        return remote(provider, machine, &unpack, archive).await.map(drop);
    };
    // What was added to them the last time is not theirs.
    let apart = claude::kept_apart(&put, provider, machine).await?;
    let script = apart.as_deref().unwrap_or_default();
    let script = format!("{}{script}put_home_files", put.begins());
    let done = remote(provider, machine, &login(&script), archive).await;
    if apart.is_some() {
        // Also after a failure, as other computers may have a sign-in there.
        let added = claude::add_back(&put, provider, machine, None).await;
        return done.and(added);
    }
    done.map(drop)
}

/// The credentials of the broker that a machine uses.
#[derive(Debug, Default)]
pub struct Uses {
    claude: Option<String>,
    github: Option<String>,
    /// With those of other sign-ins.
    pub all: BTreeSet<String>,
}

impl Uses {
    /// The broker gives a machine only what the machine uses.
    pub fn of(
        config: &MachinesConfig,
        sign_in: Option<&SignIn>,
        sign_ins: Option<&Bringing>,
    ) -> Self {
        let broker = config.broker.as_ref();
        let claude = broker
            .and_then(|broker| broker.claude.clone())
            .filter(|_| sign_in == Some(&SignIn::Broker));
        let github = broker
            .and_then(|broker| broker.github.clone())
            .filter(|_| github::brokered(config));
        let mut all: BTreeSet<_> = claude.iter().chain(&github).cloned().collect();
        if let Some(feedback) = broker.and_then(|broker| broker.feedback.clone()) {
            all.insert(feedback);
        } else if let Some(broker) = broker
            && crate::share::feedback_remote_matches_broker(&broker.url)
        {
            all.insert(bcode_feedback_models::FEEDBACK_CREDENTIAL_NAME.to_owned());
        }
        let others = sign_ins.into_iter().flat_map(Bringing::broker_credentials);
        all.extend(others.cloned());
        Self {
            claude,
            github,
            all,
        }
    }
}

/// Give a machine that has Bcode access to what it uses of the broker, and to nothing else.
/// Repeating it gives the machine a new identity there and ends the access of its earlier one, which
/// is also how a copied machine gets its own. The earlier one stays in use until the broker knows the
/// new one. A machine that uses nothing has no access and no identity.
pub async fn settle_access(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
    uses: &Uses,
) -> Result<(), String> {
    if let Some(settings) = &config.broker
        && !settings.names_any()
    {
        return Err("the broker settings name no credential to use".to_owned());
    }
    let Some(settings) = config.broker.as_ref().filter(|_| !uses.all.is_empty()) else {
        return leave_broker(provider, machine, config).await;
    };
    let name = record::new_broker_name(provider, machine);
    let put = Put::on(provider, machine)?;
    let new = put.as_ref().map_or_else(
        || NEW_IDENTITY.to_owned(),
        |put| format!("\"$P/device-{}\"", put.here.id),
    );
    let init = init_command(&new, &settings.url, &name);
    let init = login(&format!("{}{init}", begins(put.as_ref())));
    let output = remote(provider, machine, &init, &[]).await.map_err(|error| {
        format!("could not create the broker key on {}: {error}. Check that its Bcode supports 'auth-broker init --device' and update it if needed", machine.name)
    })?;
    // A login shell may print greetings first.
    let key = output.lines().next_back().unwrap_or_default();
    let credentials: Vec<_> = uses.all.iter().collect();
    admit(provider, machine, settings, &name, key, &credentials).await?;
    // Other agents are pointed at it by what brings their sign-ins.
    let connects = uses.claude.is_some() || uses.github.is_some();
    let connect = connect_command(uses.claude.as_ref(), uses.github.as_ref());
    let explain = |error: String| {
        if connects {
            format!(
                "could not connect the broker key: {error}. Check 'bcode auth-broker connect --help' there and update Bcode if it lacks the requested sign-in"
            )
        } else {
            error
        }
    };
    let Some(put) = put else {
        let mut command = format!("mv -f {NEW_IDENTITY} {IDENTITY}");
        if connects {
            let _ = write!(command, " && {connect}");
        }
        return remote(provider, machine, &login(&command), &[])
            .await
            .map(drop)
            .map_err(explain);
    };
    let use_it = format!("{}use_identity\n", put.begins());
    if uses.claude.is_some() {
        remote(provider, machine, &login(&use_it), &[]).await?;
        return claude::connect(&put, provider, machine, &connect)
            .await
            .map_err(explain);
    }
    let command = if connects {
        format!("{use_it}: | on_copies {connect}")
    } else {
        format!("{use_it}undo_texts broker >\"$T/said\"\naloud")
    };
    remote(provider, machine, &login(&command), &[])
        .await
        .map(drop)
        .map_err(explain)
}

/// Separates an answer from what a login shell prints first.
const HAS_IDENTITY: &str = "--- broker identity: yes";

/// End the access of a machine and delete its identity, if it has one. That goes last, so that
/// another attempt finds it when the broker did not answer.
async fn leave_broker(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
) -> Result<(), String> {
    let name = record::broker_name(&provider.info.provider_id, machine);
    let is_ours = match (provider.info.existing, name) {
        (false, _) => String::new(),
        // One that the user made there with the program is theirs.
        (true, Some(name)) => {
            let name = quote(&format!("\"name\":\"{name}\""));
            format!(" && grep -qF -e {name} \"$one\"")
        }
        (true, None) => return Ok(()),
    };
    let put = Put::on(provider, machine)?;
    let pending = put.as_ref().map_or_else(String::new, |put| {
        let id = &put.here.id;
        format!("\"$HOME/.config/bcode/machine/put/device-{id}\"")
    });
    let each = |does: &str| {
        login(&format!(
            "for one in {IDENTITY} {NEW_IDENTITY} {pending}; do \
             if [ -e \"$one\" ]{is_ours}; then {does}; fi; done"
        ))
    };
    let look = each(&format!("echo '{HAS_IDENTITY}'"));
    let answer = remote(provider, machine, &look, &[]).await?;
    if !answer.lines().any(|line| line == HAS_IDENTITY) {
        return Ok(());
    }
    if let Some(note) = disconnect(provider, machine, config).await? {
        eprintln!("{}: {note}", machine.name);
    }
    // What was there before comes back. One from before there was a record goes by its name.
    if let Some(put) = put {
        let undo = format!(
            "{}undo_identity >\"$T/said\"\naloud\n\
             for one in {IDENTITY} {NEW_IDENTITY}; do\n\
             if [ -e \"$one\" ]{is_ours} && ! is_put \"$one\"; then rm -f \"$one\"; fi\ndone",
            put.begins()
        );
        return remote(provider, machine, &login(&undo), &[])
            .await
            .map(drop);
    }
    let forget = each("rm -f \"$one\"");
    remote(provider, machine, &forget, &[]).await.map(drop)
}

/// Have a computer that keeps a record note what nobody can undo later.
pub async fn note(provider: &Provider<'_>, machine: &Machine, what: &str) -> Result<(), String> {
    let Some(put) = Put::on(provider, machine)? else {
        return Ok(());
    };
    let note = login(&format!("{}note {}", put.begins(), quote(what)));
    remote(provider, machine, &note, &[]).await.map(drop)
}

/// Run the user's script on a machine that has everything else.
pub async fn finish(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
) -> Result<(), String> {
    if let Some(script) = &config.setup {
        let script = config::local_path(script)?;
        let script = std::fs::read(&script)
            .map_err(|error| format!("could not read {}: {error}", script.display()))?;
        note(provider, machine, "your `setup` script ran").await?;
        remote(provider, machine, &login("sh -s"), &script).await?;
    }
    Ok(())
}

/// Have the machine's Bcode begin anew with settings that were just sent, and tell the user when it
/// goes on as it is, with what that means.
///
/// A running daemon reads settings for each new session, but keeps the plugins and the environment
/// that it started with. It refuses sessions whose settings name other plugins, and the first such
/// session after its work is done replaces it; only a new environment needs another `sync`.
pub async fn use_new_settings(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    if let Some(reason) = restart_idle(provider, machine).await? {
        eprintln!("{}: {}", machine.name, goes_on(&machine.name, &reason));
    }
    Ok(())
}

/// What it means that Bcode on a machine was not restarted for new settings.
fn goes_on(name: &str, reason: &str) -> String {
    // An agent that a usage limit stopped is in the way too, and does not work.
    let why = reason.split_once("work goes on in ").map_or_else(
        || format!("({reason})"),
        |(_, sessions)| format!("because of unfinished {sessions}"),
    );
    format!(
        "Bcode there was not restarted {why}. Its agents use a new sign-in within a few seconds, \
         and new sessions the new settings. Only if you changed which plugins there are, new \
         sessions wait until those are finished, and for changed environment variables, repeat \
         `bcode machine sync {name}` then."
    )
}

/// Stop the machine's Bcode when it has nothing to do; it starts by itself when it is needed. One
/// that has work is left alone. Returns why, then.
pub async fn restart_idle(
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Option<String>, String> {
    let answer = remote(provider, machine, &login(STOP_IDLE), &[]).await?;
    Ok(not_restarted(&answer).map(str::to_owned))
}

const NOT_RESTARTED: &str = "--- bcode was not restarted: ";

/// Why Bcode went on, in the answer of [`STOP_IDLE`].
fn not_restarted(answer: &str) -> Option<&str> {
    answer
        .lines()
        .find_map(|line| line.strip_prefix(NOT_RESTARTED))
}

/// Only when there is no daemon to stop, a failure means nothing: no socket, or nobody behind it.
const STOP_IDLE: &str = r#"said=$(bcode server stop-if-idle --wait 2>&1) || case "$said" in
*'(os error 2)'* | *'(os error 111)'* | *'(os error 61)'*) ;;
*) echo "--- bcode was not restarted: $(echo "$said" | head -n 1)" ;;
esac"#;

/// Take the sign-ins that setup gave the machine off it, so that it can be copied. Copied
/// configuration and files stay, with any keys written in them.
pub async fn sign_out(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
) -> Result<(), String> {
    // A stopped machine may keep its programs, and with them what they signed in with.
    let stop = login("bcode server stop >/dev/null 2>&1 || :");
    remote(provider, machine, &stop, &[]).await?;
    place::remove_all(provider, machine).await?;
    share::remove(provider, machine).await?;
    claude::apply(provider, machine, &SignIn::None).await?;
    if let Some(note) = disconnect(provider, machine, config).await? {
        eprintln!("{}: {note}", machine.name);
    }
    let forget = login(&format!("rm -f {IDENTITY} {NEW_IDENTITY}"));
    remote(provider, machine, &forget, &[]).await.map(drop)
}

/// End the machine's broker access. Without a broker there is none to end. Returns what the user
/// should know when the broker ends it later.
pub async fn disconnect(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
) -> Result<Option<String>, String> {
    match record::broker_name(&provider.info.provider_id, machine) {
        Some(name) => end_access(provider, &name, config).await,
        // That name is another machine's.
        None => Ok(None),
    }
}

/// How long the broker may take to end the access of a machine that is deleted next. Others may wait for
/// that machine meanwhile.
const BROKER_LIMIT: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(test) { 5 } else { 60 });

/// The same for a machine that is deleted next. A broker that does not answer is no reason to keep
/// it, as it may cost something. Returns what the user should know.
pub async fn disconnect_for_good(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
) -> Option<String> {
    let ended = disconnect(provider, machine, config);
    tokio::time::timeout(BROKER_LIMIT, Box::pin(ended))
        .await
        .unwrap_or_else(|_| {
            let limit = seconds(BROKER_LIMIT);
            Err(format!("the broker did not answer within {limit}"))
        })
        .unwrap_or_else(|error| {
            let name = record::broker_name(&provider.info.provider_id, machine);
            let name = name.unwrap_or_default();
            let how = config.broker.as_ref().filter(|broker| !broker.is_own);
            let how = how.map(|broker| {
                let device = quote(&broker.owner_device.display().to_string());
                format!(
                    ". `bcode auth-broker machines --device {device} remove {name}` does that once \
                     the broker answers"
                )
            });
            Some(format!(
                "its access at the broker as {name} has still to be ended ({error}){}",
                how.unwrap_or_default()
            ))
        })
}

/// End the access that a machine got under this name.
pub async fn end_access(
    provider: &Provider<'_>,
    name: &str,
    config: &MachinesConfig,
) -> Result<Option<String>, String> {
    // It may be from before other settings, and the one that has no broker of the user's knows none.
    let own = provider.end_admission(name).await.map(|later| {
        later.map(|why| {
            format!(
                "its access at your broker is still to be ended, which happens by itself ({why})"
            )
        })
    });
    let Some(settings) = config.broker.as_ref().filter(|broker| !broker.is_own) else {
        return own;
    };
    match broker(settings, &["remove", name]).await {
        // Never registered, or already removed.
        Err(error) if error.contains("broker_name_unknown") => own,
        result => result.and(own),
    }
}

/// Paths from the named setting, which must stay inside the home directory.
pub fn home_paths<'a>(setting: &str, files: &'a [String]) -> Result<Vec<&'a str>, String> {
    files
        .iter()
        .map(|file| {
            let path = file.strip_prefix("~/").unwrap_or(file);
            let inside = Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)));
            if inside && !path.is_empty() && !path.starts_with('-') {
                Ok(path)
            } else {
                Err(format!(
                    "`{setting}` takes paths in the home directory, not {file}"
                ))
            }
        })
        .collect()
}

/// Pack files with the contents of what they link to.
pub async fn archive(home: &Path, files: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("tar")
        .arg("-C")
        .arg(home)
        .args(["-chf", "-"])
        .args(files)
        // Without it macOS adds files that hold its own attributes.
        .env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("could not run tar: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "could not read the configured files: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// A configuration manager's files are read-only, which would stop the next copy and every edit.
fn unpack_command(files: &[&str]) -> String {
    let files: Vec<_> = files.iter().map(|file| quote(file)).collect();
    let writable = format!("chmod -R u+w {}", files.join(" "));
    // Later this tells what was changed there.
    let names: Vec<_> = (files.iter())
        .map(|file| quote(&format!("./{file}")))
        .collect();
    let note = format!(
        "(umask 077 && mkdir -p .config/bcode/machine && cd .config/bcode/machine && : >home-sums && \
         cd && {{ find {} ! -type d -exec cksum {{}} + >.config/bcode/machine/home-sums 2>/dev/null || :; }})",
        names.join(" ")
    );
    format!("cd && {{ {writable} 2>/dev/null; tar -xf - && {writable} && {note}; }}")
}

/// Makes an identity in the file `new`.
fn init_command(new: &str, url: &str, name: &str) -> String {
    format!(
        "umask 077 && mkdir -p \"$HOME/.config/bcode\" && rm -f {new} && \
         bcode auth-broker init --device {new} --broker-url {} --name {}",
        quote(url),
        quote(name)
    )
}

fn connect_command(claude: Option<&String>, github: Option<&String>) -> String {
    let mut command = format!("bcode auth-broker connect --device {IDENTITY}");
    for (option, credential) in [("--claude", claude), ("--github", github)] {
        if let Some(credential) = credential {
            let _ = write!(command, " {option} {}", quote(credential));
        }
    }
    command
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(command: &str) -> String {
        let output = std::process::Command::new("sh")
            .args(["-c", command])
            .env("SHELL", "/bin/sh")
            .output()
            .expect("shell");
        String::from_utf8(output.stdout).expect("text")
    }

    #[test]
    fn words_reach_the_machine_unchanged() {
        for word in ["plain", "it's", "$HOME `id`; exit", "a\nb", ""] {
            assert_eq!(shell(&format!("printf %s {}", quote(word))), word);
            let nested = login(&format!("printf %s {}", quote(word)));
            assert_eq!(shell(&nested), word);
        }
    }

    #[test]
    fn a_command_that_cannot_be_read_there_fails() {
        let directory = tempfile::tempdir().expect("directory");
        // A login shell of macOS adds the system's programs before it reads this.
        let path = format!("PATH='{}'; export PATH\n", directory.path().display());
        std::fs::write(directory.path().join(".profile"), path).expect("profile");
        let is_done = || {
            std::process::Command::new("/bin/sh")
                .args(["-c", &login("exit 0")])
                .env("SHELL", "/bin/sh")
                .env("HOME", directory.path())
                .env("PATH", directory.path())
                .stderr(Stdio::null())
                .status()
                .expect("shell")
                .success()
        };
        assert!(!is_done());
        // The same with a shell but no `base64`.
        std::os::unix::fs::symlink("/bin/sh", directory.path().join("sh")).expect("shell");
        assert!(!is_done());
    }

    #[test]
    fn a_daemon_that_goes_on_is_told_from_one_that_is_not_there() {
        let answer = |bcode: &str| shell(&format!("bcode() {{ {bcode}; }}\n{STOP_IDLE}"));
        let busy = answer("echo 'daemon_busy: daemon has active work' >&2; return 1");
        assert_eq!(
            not_restarted(&busy),
            Some("daemon_busy: daemon has active work")
        );
        // Agents that a limit stopped are in the way too, and do not work.
        let limited = goes_on("web", "daemon_busy: work goes on in session 1 (Tabs)");
        assert!(limited.contains("unfinished session 1 (Tabs)"), "{limited}");
        assert!(!limited.contains("work goes on"), "{limited}");
        assert!(goes_on("web", "daemon has 1 active turn").contains("1 active turn"));
        let absent = "echo 'No such file or directory (os error 2)' >&2; return 1";
        assert_eq!(not_restarted(&answer(absent)), None);
        assert_eq!(not_restarted(&answer("echo 'idle server stopping'")), None);
    }

    #[test]
    fn copied_files_stay_in_the_home_directory() {
        let paths =
            |file: &str| home_paths("files", &[file.to_owned()]).map(|paths| paths.join(","));
        assert_eq!(
            paths("~/.claude/CLAUDE.md").as_deref(),
            Ok(".claude/CLAUDE.md")
        );
        assert_eq!(paths(".config/bcode").as_deref(), Ok(".config/bcode"));
        for file in ["", "~/", "/etc/passwd", "../x", "a/../../x", "-T"] {
            assert!(paths(file).is_err(), "{file}");
        }
    }

    #[tokio::test]
    async fn files_are_copied_again_even_when_they_are_read_only_links() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let directory = tempfile::tempdir().expect("directory");
        let (here, there) = (
            directory.path().join("here"),
            directory.path().join("there"),
        );
        std::fs::create_dir_all(here.join("it's")).expect("here");
        std::fs::create_dir(&there).expect("there");
        let managed = directory.path().join("managed");
        symlink(&managed, here.join("it's/config")).expect("link");
        let files = ["it's"];
        for contents in ["one", "two"] {
            let _ = std::fs::remove_file(&managed);
            std::fs::write(&managed, contents).expect("write");
            let read_only = std::fs::Permissions::from_mode(0o444);
            std::fs::set_permissions(&managed, read_only).expect("mode");
            let packed = archive(&here, &files).await.expect("archive");
            let mut unpacking = Command::new("sh")
                .args(["-c", &unpack_command(&files)])
                .env("HOME", &there)
                .stdin(Stdio::piped())
                .spawn()
                .expect("shell");
            let mut input = unpacking.stdin.take().expect("input");
            input.write_all(&packed).await.expect("send");
            drop(input);
            assert!(unpacking.wait().await.expect("wait").success());
            let copy = there.join("it's/config");
            assert_eq!(std::fs::read_to_string(&copy).expect("copy"), contents);
            let mode = std::fs::symlink_metadata(&copy).expect("metadata");
            assert!(mode.is_file() && !mode.permissions().readonly());
        }
        assert!(archive(&here, &["missing"]).await.is_err());
    }

    #[test]
    fn connecting_names_only_the_tools_that_use_the_broker() {
        let [plan, git] = ["the plan", "git"].map(str::to_owned);
        assert!(connect_command(Some(&plan), None).ends_with(".json\" --claude 'the plan'"));
        assert!(
            connect_command(Some(&plan), Some(&git))
                .ends_with(".json\" --claude 'the plan' --github 'git'")
        );
        assert!(connect_command(None, None).ends_with(".json\""));
    }
}
