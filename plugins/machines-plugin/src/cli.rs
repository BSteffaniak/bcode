//! The `bcode machine` commands.
use crate::{
    again::{self, Again},
    begin::{self, Here, free_name},
    care,
    carry::{self, ended, forget_work, keep_work},
    choose::{
        AT_ONCE, Chosen, LOOKS_AT_ONCE, One, Which, at_once, choose, is_like_session, is_pattern,
        the_session, with_session,
    },
    claude::{self, ClaudeSignIn, SignIn},
    clear,
    config::{self, AgentConfig, Changes, MachinesConfig, Settings},
    copy,
    credentials::{self, Secret, Slot},
    ending::{self, Agreed, Lost},
    find::{Answers, Looked, Purpose, all_machines, find, look_up, missing},
    held::{self, Limits},
    install,
    layers::{self, Layer},
    look, next, overview,
    packs::Packs,
    placement::{
        self, Meaning, Places, Search, Wish,
        config::{NeedConfig, WhenFull},
        decide::{self, Candidate, Decision, Kind, Question, Target},
        going::{self, For},
        larger::{costs, is_covered},
        limits::Costs,
        show,
        size::Need,
        starts::{
            CANCELLED, Failure, Held, Ledger, Moves, Next, Order, SetUp, Start, Starts, State,
            Waits,
        },
        used::Earlier,
    },
    private,
    providers::{self, Begun, Provider, Providers},
    readiness,
    record::{self, Access, Claim, Named, Record},
    resize, rest, run, runs, service, setup,
    share::{self, Share},
    sign_ins::{
        bring::{Bringing, where_to},
        consent, found, older,
        rules::{self, ChosenWays, Way, chosen_ways, gives_nothing},
        there,
    },
    sizing::{self, Sizer},
    stores, talk,
    task::{self, NotGiven},
    timing, unsaved,
    work::{self, Doing, Limited, Work},
};
use bcode_client::BcodeClient;
use bcode_machine_models::{
    Ability, AgentState, CLAUDE_CREDIT, Ending, Losses, Machine, MachineCreateRequest, MachineLook,
    MachineState, SnapshotState,
};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use bcode_session_models::{SessionId, SessionSummary, current_unix_timestamp_ms};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use futures_util::future::{BoxFuture, join, try_join};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io::IsTerminal as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;

pub(crate) const DEFAULT_HOURS: f64 = 2.0;
const POLL: Duration = Duration::from_secs(3);
/// How often in a row a provider may fail to tell a machine's state while it starts.
const MOST_FAILURES: u32 = 10;
/// Copying a large disk takes minutes.
const START_LIMIT: Duration = Duration::from_mins(20);
/// How long one request to a provider may take.
pub(crate) const PROVIDER_LIMIT: Duration = Duration::from_mins(5);
/// Listing starts a machine's daemon when it is not running yet.
const SESSIONS_LIMIT: Duration = Duration::from_mins(1);

/// Run Bcode on remote machines.
///
/// Without a command, this opens a control panel for all machines and the agents on them.
#[derive(Debug, Parser)]
#[command(name = "machine")]
struct Cli {
    /// Do this with the machine of this identifier alone, and fail when it is gone. The names must
    /// follow its provider, as in `boat/web`. For programs that showed the machine before.
    #[arg(long, value_name = "ID", hide = true)]
    machine_id: Option<String>,
    /// Tell at the end how long each step took, in seconds since the beginning.
    #[arg(long, global = true, hide = true)]
    timing: bool,
    #[command(subcommand)]
    command: Option<Operation>,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Create a machine, wait for it and set it up.
    Create(Box<Create>),
    /// Use a computer you already have, reached over SSH, as a machine.
    ///
    /// Installs Bcode there when it is missing and leaves everything else as it is.
    Add(Add),
    /// Show the machines of every provider.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Give an agent a task, in a new session.
    ///
    /// With a machine's name before the task, that machine gets it. With the task alone, a new one is
    /// made for the project you are in. Returns once the agent has the task, and works on without
    /// this computer.
    #[command(
        override_usage = "bcode machine task [MACHINE] TASK [OPTIONS]\n       \
                                bcode machine task [MACHINE] --file FILE [OPTIONS]"
    )]
    Task(Box<Task>),
    /// Show where a new machine would be made and why, without making it.
    Place(Box<Place>),
    /// Let later tasks of its project use a machine again once it is idle.
    ///
    /// `task` and `open` do so by themselves with machines that got their name from Bcode.
    Reuse {
        name: String,
        /// Never use it again for another task.
        #[arg(long)]
        never: bool,
    },
    /// Show what waits for a place to run and for what, or see to it.
    ///
    /// What waits begins by itself while this computer is on and Bcode was used since it started.
    Queue(QueueOptions),
    /// Show what machines and the agents on them do, those that need somebody first.
    ///
    /// Of a machine that cannot be reached, the last look from this computer is shown with its age.
    Status(overview::Status),
    /// Wait until an agent finishes, fails or waits for an answer, and tell which.
    ///
    /// Succeeds when that happened. Exits with 3 when no agent works there, with 124 when the time
    /// is up, and with 1 when it could not find out.
    Wait(overview::Wait),
    /// Send a message to an agent that has a session already.
    Send(talk::Send),
    /// Let agents go on that a usage limit stopped, such as after the machine got another sign-in.
    ///
    /// Agents that ended normally are left alone. A machine that is off until the reset is started.
    GoOn(talk::GoOn),
    /// Show the sizes that a machine can have, or give it one.
    ///
    /// Its disk stays. Its agents are told first, and it stops once none works, or after 15 minutes. They
    /// go on when it is back. Where the provider cannot do that, the work moves on to a new machine.
    Size(resize::Resize),
    /// Show what agents ask, or answer it.
    Answer(talk::Answer),
    /// Open Bcode on a machine, in this terminal.
    ///
    /// Without a name, on a new one for the project you are in.
    Open(Box<Open>),
    /// Show the sessions on running machines, newest first.
    Sessions {
        /// Only this machine.
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Open a shell on a machine.
    Shell { name: String },
    /// Run a command on machines. One argument is a shell command line.
    ///
    /// On several machines it gets no input, and what it prints is shown when it is done. `runs` shows what
    /// goes on, also after the connection broke or this was stopped.
    Run {
        /// On every running machine. All words are the command then.
        #[arg(long)]
        all: bool,
        /// The machine. A pattern such as 'web*' or names with commas between them mean several.
        name: String,
        /// Give up on a machine after so many minutes. The command gets no input then either.
        #[arg(long, value_name = "MINUTES", value_parser = overview::minutes)]
        timeout: Option<Duration>,
        /// Have the folder there that you are in, as it is now, with changes that are not committed, and
        /// run in it. Waits for the machine, unless your settings say otherwise.
        #[arg(long, conflicts_with = "all")]
        from_here: bool,
        #[command(flatten)]
        folder: FolderOptions,
        #[arg(
            required_unless_present = "all",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        command: Vec<String>,
    },
    /// Show the commands that this computer runs on machines, read what they print, wait for them or end them.
    Runs(runs::Options),
    /// Start stopped machines and wait for them.
    Start {
        #[command(flatten)]
        which: Which,
        #[command(flatten)]
        stays: Stays,
        /// The provider's name for the size to start them with, as `size` shows it.
        #[arg(long)]
        size: Option<String>,
        /// Do not ask, should the provider say that something is lost with it, or that it might cost money.
        #[arg(long, short)]
        yes: bool,
    },
    /// Set how long machines stay on from now.
    Extend {
        #[command(flatten)]
        which: Which,
        #[command(flatten)]
        stays: StaysFor,
        /// Do not ask, should the provider say that something is lost with it.
        #[arg(long, short)]
        yes: bool,
    },
    /// Stop machines. Their disks are kept.
    ///
    /// Asks first where an agent still works, or where work was not pushed.
    Stop {
        #[command(flatten)]
        which: Which,
        /// Do not ask, whatever is interrupted.
        #[arg(long, short)]
        yes: bool,
    },
    /// Bring back machines that do not answer.
    ///
    /// Asks first, because programs there end and what was written last may be lost. `--all` and
    /// patterns mean only those that failed or do not answer now.
    Recover {
        #[command(flatten)]
        which: Which,
        /// Do not ask, whatever is lost.
        #[arg(long, short)]
        yes: bool,
    },
    /// Give a machine another name.
    Rename {
        name: String,
        /// Its new name.
        new: String,
        /// Do not ask, should the provider say that something is lost with it.
        #[arg(long, short)]
        yes: bool,
    },
    /// Keep copies of machines' disks apart from them, show them and delete them.
    #[command(subcommand)]
    Snapshot(care::Snapshots),
    /// Show what machines used up since they were created.
    Usage {
        #[command(flatten)]
        which: Which,
    },
    /// Show what its service wrote down about a machine, such as why it ended.
    ///
    /// Also of one that ended, when it was set up from this computer.
    Logs {
        name: String,
        /// At most so many of the last lines.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=5000))]
        lines: u32,
    },
    /// Copy files and directories to, from or between machines.
    Copy(copy::Copy),
    /// Show the providers of machines: whether each is ready, what it can do and what not, its sizes
    /// and places.
    Providers(service::Shown),
    /// Sign in to a provider, in this terminal or with a token from standard input.
    Login {
        /// The provider, as `providers` shows it.
        provider: String,
        /// Do not ask, should the provider say that something is lost with it.
        #[arg(long, short)]
        yes: bool,
    },
    /// Sign in with an agent on a machine itself, in this terminal.
    ///
    /// For the few sign-ins that cannot be brought there, once for each machine. `create`, `task`,
    /// `open` and `setup` offer it by themselves.
    SignIn(there::SigningIn),
    /// Let a provider's service stop by itself what would cost money, where it can.
    ///
    /// Leads through it, and looks afterwards whether it is set. Without a terminal, it only tells
    /// what is known.
    Limit(crate::limit::Limit),
    /// End this computer's sign-in to a provider. Asks first.
    Logout {
        /// The provider, as `providers` shows it.
        provider: String,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
    /// Do something that only one provider can, or show what there is.
    Action(service::Act),
    /// Set a machine up again, giving it a new identity at the broker.
    ///
    /// Use it after a failure, or to change what kind of machine it is. It adds no layers; `apply`
    /// does. Asks before it replaces files that were changed there.
    Setup(SettingUp),
    /// Send your current configuration, Git identity and credentials to machines again.
    ///
    /// `open` and `start` do this by themselves when something changed. They do not notice new
    /// output of a credential's command, and replace nothing that was changed on the machine. This
    /// names what was changed and asks before it is replaced. Edited settings are also set aside as
    /// `bcode.toml.replaced`.
    ///
    /// Settings that only the command which created a machine was given stay with it, as with
    /// `BCODE_CONFIG_TOML`. They are named here, and `--as-given` replaces them.
    ///
    /// `--all` and patterns mean the running machines that were set up from this computer.
    Sync {
        #[command(flatten)]
        which: Which,
        /// Replace the settings that stay with a machine by those that only this command is given.
        /// Without any, it has only your usual settings from now on.
        #[arg(long)]
        as_given: bool,
        /// Do not ask, whatever is replaced.
        #[arg(long, short)]
        yes: bool,
        /// Do not ask, and replace only the files that standard input names, one on each line. For
        /// programs that asked.
        #[arg(long, hide = true, conflicts_with = "yes")]
        agreed: bool,
    },
    /// Add layers from the configuration to machines. Those they already have are skipped.
    Apply(Apply),
    /// Make or renew a machine for others to copy: add its layers, sign it out and stop it.
    ///
    /// With a store, publish layers independently when each declares its paths and repositories
    /// are pinned. A machine that is gone once it is off is deleted instead of stopped.
    Prepare(Prepare),
    /// Preview layer rollback and retention without changing the store.
    LayersReport {
        /// Consider only generations earlier than this one.
        #[arg(long, value_name = "GENERATION")]
        before: Option<u64>,
    },
    /// Show the credentials that were made for machines, replace them or end them.
    ///
    /// Shows each with its fingerprint, when it was made and ends, and the machines that have it.
    /// The secret itself is never shown.
    Credentials(credentials::Arguments),
    /// Save a token for your Claude subscription, which machines then sign in with.
    ///
    /// Runs `claude setup-token`, or reads a token from standard input when it is piped in. Tells
    /// whether it can be used now, and asks whether machines that have an older one get it. New
    /// machines get it by themselves.
    ClaudeToken {
        #[command(flatten)]
        forget: Forgetting,
    },
    /// Sign in to GitHub once for all machines, apart from your own sign-in.
    ///
    /// Signs in with your browser, or reads a token from standard input when it is piped in. Asks
    /// whether machines that have an older sign-in get the new one. New machines get it by
    /// themselves.
    GithubLogin {
        #[command(flatten)]
        forget: Forgetting,
    },
    /// Go on with the work of a machine that ended, on a new one.
    ///
    /// Its checkouts are as they were, with what was not pushed or committed, and its sessions can
    /// be opened again. Works for machines that save their work, as those do that keep nothing.
    Continue(Continue),
    /// Move work on before machines end. Runs by itself while there is any.
    #[command(hide = true)]
    Watch,
    /// Find out what became of starts whose command ended. Runs by itself while there are any.
    #[command(hide = true)]
    Settle,
    /// Move the work of one machine on when it is about to end or has ended.
    #[command(hide = true)]
    HandOver { provider: String, machine: String },
    /// Stop a machine whose agents all wait for a usage limit, or start it again after the reset.
    #[command(hide = true)]
    Rest { plugin: String, machine: String },
    /// Stop a machine whose time is over and that its provider does not stop.
    #[command(hide = true)]
    End { provider: String, machine: String },
    /// Drop what this computer remembers of a machine that its provider can no longer tell about.
    ///
    /// Asks no provider and deletes no machine: one that is still there stays, with its access.
    Forget {
        name: String,
        /// Do not ask about work that it saved, which is deleted too.
        #[arg(long, short, visible_alias = "discard")]
        yes: bool,
    },
    /// Take what Bcode put on a computer that you already had off it again.
    ///
    /// The computer keeps a record of that, and nothing else there is touched: files that were
    /// replaced come back, and those that were changed since stay. What another computer put there
    /// stays as well, and so does the computer in the list.
    Clear(clear::Clear),
    /// End machines' access and delete them with their disks.
    ///
    /// Shows what is lost and asks first. Work that a machine saved is deleted too. A computer added
    /// with `add` is only taken off the list, which loses nothing.
    Delete {
        /// Machines, by name or by a pattern such as 'web*'.
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
        /// Do not ask, whatever is lost.
        #[arg(long, short, visible_alias = "discard")]
        yes: bool,
    },
}

/// How the folder is sent that a command begins with.
#[derive(Debug, Default, Args)]
struct FolderOptions {
    /// Send files that Git ignores or that look like secrets all the same, by a pattern of Git. Can be
    /// repeated.
    #[arg(long, value_name = "PATTERN", requires = "from_here")]
    also: Vec<String>,
    /// Have the files here that the command changes. One that changed here meanwhile is left alone.
    #[arg(long, requires = "from_here")]
    bring: bool,
    /// Send or bring files also when they have more than 200 MB.
    #[arg(long, requires = "from_here")]
    large: bool,
}

impl FolderOptions {
    fn wants(
        self,
        settings: &Settings,
        command: &[String],
        limit: Option<Duration>,
    ) -> Result<runs::FromHere, String> {
        let mut settings = settings.unplaced(None)?.run;
        settings.also.extend(self.also);
        if self.bring {
            settings.changed = Changes::Always;
        }
        let directory = std::env::current_dir().map_err(|error| error.to_string())?;
        Ok(runs::FromHere {
            directory,
            command: command_line(command),
            settings,
            large: self.large,
            limit,
        })
    }
}

#[derive(Debug, Args)]
struct SettingUp {
    name: String,
    /// Prepare this harness and its sign-ins without changing the default agent.
    #[arg(long)]
    harness: Option<String>,
    /// Kind of machine, from the configuration [default: as before].
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,
    /// What Claude Code signs in with there.
    #[arg(long, value_name = "SIGN_IN")]
    claude: Option<ClaudeSignIn>,
    /// How it uses a sign-in of yours: `subscription`, `api-credit` or both for `claude`, and `relay`,
    /// `token` or `copy` for others, or `none`. May be repeated.
    #[arg(long, value_name = "NAME=WAY", value_parser = chosen_ways)]
    sign_in: Vec<ChosenWays>,
    /// Do not ask, whatever is replaced.
    #[arg(long, short)]
    yes: bool,
}

#[derive(Debug, Args)]
struct Forgetting {
    /// Delete this computer's copy. It stays valid at its service, and machines keep it: `bcode
    /// machine credentials revoke` ends it.
    #[arg(long)]
    forget: bool,
    /// Do not ask: give it to machines that have an older one, if it can be used now. With
    /// `--forget`, delete it.
    #[arg(long, short)]
    yes: bool,
}

#[derive(Debug, Args)]
struct Apply {
    #[command(flatten)]
    which: Which,
    /// Add the layers of this profile.
    #[arg(long, value_name = "NAME", required_unless_present = "with")]
    profile: Option<String>,
    /// Add this layer and what it needs. May be repeated.
    #[arg(long, value_name = "LAYER")]
    with: Vec<String>,
    /// Run them again even where the machine has them.
    #[arg(long)]
    again: bool,
}

#[derive(Debug, Args)]
struct Composition {
    /// Generation to publish (zero for a local build).
    #[arg(long)]
    generation: Option<u64>,
    /// Rebuild and publish even matching layers.
    #[arg(long)]
    force_layers: bool,
}

#[derive(Debug, Args)]
struct Prepare {
    #[command(flatten)]
    composition: Composition,
    name: String,
    /// Kind of machine whose layers it gets, from the configuration.
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,
    /// Add this layer and what it needs. May be repeated.
    #[arg(long, value_name = "LAYER")]
    with: Vec<String>,
    /// Run source layers again. To rebuild matching published layers use --force-layers.
    #[arg(long)]
    again: bool,
    /// Provider to create it with. Ignored for a machine that exists.
    #[arg(long)]
    provider: Option<String>,
    /// Hours it may take before the machine stops by itself [default: as configured, else 2].
    #[arg(long)]
    hours: Option<f64>,
    /// Do not ask, whatever is replaced or the provider says is lost with it.
    #[arg(long, short)]
    yes: bool,
}

#[derive(Clone, Debug, Default, Args, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct RestoreLayers {
    /// Use only layers from earlier generations. Implies --plain.
    #[arg(long, value_name = "GENERATION", conflicts_with_all = ["copy_of", "snapshot", "no_setup"])]
    layers_before: Option<u64>,
}

#[derive(Clone, Debug, Default, Args, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Create {
    /// What to call it [default: after the project you are in, with a number].
    pub name: Option<String>,
    #[command(flatten)]
    pub fresh: Fresh,
    #[command(flatten)]
    pub(crate) restore: RestoreLayers,
    /// Such texts as `--instructions` names, that were read before.
    #[arg(skip)]
    pub told: Vec<String>,
    /// Settings that a machine before it was given alone.
    #[arg(skip)]
    pub layer: Option<String>,
    /// The harnesses whose agents worked on it, and the copies of sign-ins that it was allowed.
    #[arg(skip)]
    pub harnesses: BTreeSet<String>,
    #[arg(skip)]
    pub may_copy: BTreeSet<String>,
    /// Give this task to an agent there when the machine is ready.
    #[arg(long, value_name = "TEXT", conflicts_with_all = ["task_file", "no_setup"])]
    pub task: Option<String>,
    /// As `--task`, with the text of a file. `-` is standard input.
    #[arg(long, value_name = "FILE", conflicts_with = "no_setup")]
    pub task_file: Option<PathBuf>,
    /// Leave the machine as the provider made it.
    #[arg(long, conflicts_with_all = ["with", "claude", "instructions"])]
    pub no_setup: bool,
    /// Address of the Git remote it is for [default: that of the current checkout].
    #[arg(skip)]
    pub origin: Option<String>,
    /// A machine that is there already will do.
    #[arg(skip)]
    pub may_reuse: bool,
    /// The project that is brought there, and where an agent begins.
    #[arg(skip)]
    pub here: Option<Here>,
    /// Wait here while there is no place, in place of leaving that to the background. ctrl+c gives
    /// its place in the queue up.
    #[arg(long)]
    pub wait: bool,
    /// Who wants it, and how much.
    #[arg(skip)]
    pub by: By,
    /// The price that the user agreed to, when they were asked for one.
    #[arg(skip)]
    pub most: Option<Costs>,
}

/// Who wants a machine, and how much.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct By {
    /// An agent asked for it, so that it obeys every limit.
    pub is_agent: bool,
    /// The user wants it now, also past a limit.
    pub insists: bool,
    /// It fails when there is no place, whatever is configured.
    pub never_waits: bool,
}

/// What a new machine is like.
#[derive(Clone, Debug, Default, Args, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub(crate) struct Fresh {
    /// Kind of machine, from the configuration [default: that of the machine to copy, else the usual].
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// Add this layer and what it needs. May be repeated.
    #[arg(long, value_name = "LAYER")]
    pub with: Vec<String>,
    #[command(flatten)]
    pub anew: Anew,
    /// Machine whose disk to copy.
    #[arg(long, value_name = "NAME")]
    pub copy_of: Option<String>,
    /// Snapshot whose disk to copy, as `snapshot list` shows it.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["copy_of", "plain"])]
    pub snapshot: Option<String>,
    /// Copy no machine, whatever the configuration says. Packed layers are still unpacked.
    #[arg(long, conflicts_with = "copy_of")]
    pub plain: bool,
    /// Where it runs: a target, a group or a provider [default: as configured, else chosen].
    #[arg(long, value_name = "NAME", conflicts_with_all = ["target", "provider"])]
    pub on: Option<String>,
    /// Target or group of the configuration to create it on.
    #[arg(long, value_name = "NAME", conflicts_with = "provider")]
    pub target: Option<String>,
    /// Provider to create it with.
    #[arg(long)]
    pub provider: Option<String>,
    /// The same for the control panel: what the settings say of places at this provider holds.
    #[arg(long, value_name = "PROVIDER", hide = true, conflicts_with_all = ["on", "target", "provider"])]
    pub at_provider: Option<String>,
    /// The provider's name for a size, as `providers` shows them.
    #[arg(long)]
    pub size: Option<String>,
    /// Where to make it, or what it is part of, as `providers` shows the places.
    #[arg(long, visible_alias = "place")]
    pub project: Option<String>,
    /// Hours until it stops by itself [default: as configured, else 2].
    #[arg(long)]
    pub hours: Option<f64>,
    #[command(flatten)]
    pub idle: Idle,
    /// It is urgent: also use what limits keep for that.
    #[arg(long)]
    pub urgent: bool,
    #[command(flatten)]
    pub need: Needs,
    /// What Claude Code signs in with there [default: as configured, else a saved token, else the
    /// broker].
    #[arg(long, value_name = "SIGN_IN")]
    pub claude: Option<ClaudeSignIn>,
    /// How it uses a sign-in of yours: `subscription`, `api-credit` or both for `claude`, and for
    /// others `relay` through your broker, `token` made for machines or `copy`, or `none`.
    /// `bcode accounts` shows their names. May be repeated.
    #[arg(long, value_name = "NAME=WAY", value_parser = chosen_ways)]
    pub sign_in: Vec<ChosenWays>,
    /// File whose text every agent there is given, besides those in the configuration. `-` is
    /// standard input. May be repeated.
    #[arg(long, value_name = "FILE")]
    pub instructions: Vec<PathBuf>,
    #[command(flatten)]
    pub agent: AgentConfig,
    /// Do not ask, should the provider say that something is lost with it.
    #[arg(long, short)]
    pub yes: bool,
}

impl Fresh {
    /// Whether nothing is said of a new machine. A machine that is there can have another agent.
    fn is_empty(&self) -> bool {
        let rest = Self {
            agent: AgentConfig::default(),
            on: None,
            ..self.clone()
        };
        rest == Self::default()
    }
}

/// Whether a machine that is there already will do.
#[derive(Clone, Debug, Default, Args, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub(crate) struct Anew {
    /// Make a new machine, also where one of this project is idle. `create` always does.
    #[arg(long)]
    pub new: bool,
}

/// What the user typed of where a machine runs and how large it is.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub(crate) struct Typed {
    /// A target or a group.
    pub target: Option<String>,
    pub provider: Option<String>,
    pub size: Option<String>,
    pub project: Option<String>,
    pub need: Needs,
}

/// What the work needs of a machine.
#[derive(Clone, Debug, Default, Args, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub(crate) struct Needs {
    /// Processors that it needs at least.
    #[arg(long, value_name = "COUNT")]
    processors: Option<f64>,
    /// Memory that it needs at least, in GB.
    #[arg(long, value_name = "GB")]
    memory: Option<f64>,
    /// Disk that it needs at least, in GB.
    #[arg(long, value_name = "GB")]
    disk: Option<f64>,
    /// System that it needs, such as `linux` or `macos`.
    #[arg(long)]
    system: Option<String>,
    /// Architecture that it needs, such as `x86_64` or `aarch64`.
    #[arg(long)]
    architecture: Option<String>,
}

impl Needs {
    fn read(&self) -> Result<NeedConfig, String> {
        let need = NeedConfig {
            processors: self.processors,
            memory_gb: self.memory,
            disk_gb: self.disk,
            system: self.system.clone(),
            architecture: self.architecture.clone(),
            ..NeedConfig::default()
        };
        need.check().map(|()| need)
    }
}

#[derive(Debug, Args)]
pub(crate) struct Task {
    /// The machine to work on, if it is there already, and what to do.
    #[arg(value_name = "MACHINE] [TASK", num_args = 1..=2, required_unless_present = "file")]
    pub words: Vec<String>,
    /// Read what to do from this file. `-` is standard input.
    #[arg(long, value_name = "FILE")]
    pub file: Option<PathBuf>,
    /// Wait here while there is no place for a new machine, in place of leaving that to the
    /// background. ctrl+c gives its place in the queue up.
    #[arg(long)]
    pub wait: bool,
    #[command(flatten)]
    pub fresh: Fresh,
}

#[derive(Debug, Args)]
struct Open {
    /// The machine, or a session on it as in NAME/SESSION [default: a new one for the project you are in].
    name: Option<String>,
    /// Directory on the machine.
    #[arg(value_name = "DIRECTORY")]
    at: Option<String>,
    /// Continue this session, as shown by `sessions`. The first eight letters of its identifier are enough.
    #[arg(long, conflicts_with = "at", requires = "name", value_parser = session_letters)]
    session: Option<String>,
    #[command(flatten)]
    fresh: Fresh,
}

#[derive(Debug, Args)]
struct Place {
    /// Say everything that counted: the other places, what is against them, and what is needed.
    #[arg(long)]
    why: bool,
    #[command(flatten)]
    fresh: Fresh,
}

#[derive(Debug, Args)]
struct QueueOptions {
    /// Print it as JSON, in a form that keeps its meaning.
    #[arg(long)]
    json: bool,
    #[command(subcommand)]
    command: Option<Queue>,
}

#[derive(Debug, Subcommand)]
enum Queue {
    /// Let one that waits go before the others.
    Move {
        /// Its name.
        name: String,
        /// To the front.
        #[arg(long, required = true)]
        first: bool,
    },
    /// Give up a start of which nobody knows whether a machine was made.
    ///
    /// Limits no longer count what was reserved for it. Look at its provider whether there is a
    /// machine. For one that was made and is gone, limits no longer count that.
    Release {
        /// The machine's name, as in `web` or `boat/web`, or the identifier that a message named.
        name: String,
    },
    /// Start one that waits now, also past a limit, or go on with one that the background could not
    /// set up.
    Start {
        /// The machine's name, as in `web` or `boat/web`.
        name: String,
    },
    /// Give up a start that is not done. A machine that was made for it is deleted.
    Cancel {
        /// The machine's name, as in `web` or `boat/web`.
        name: String,
    },
}

#[derive(Clone, Debug, Default, Args)]
pub(crate) struct Continue {
    /// The machine whose work to go on with.
    pub name: String,
    /// Name of the new machine [default: the same]. One that exists gets the work added, and the
    /// options for creating one are ignored.
    #[arg(long = "as", value_name = "NAME")]
    pub target: Option<String>,
    /// Provider to create it with [default: the same].
    #[arg(long)]
    pub provider: Option<String>,
    /// The provider's name for a size.
    #[arg(long)]
    pub size: Option<String>,
    /// The provider's name for what it is part of.
    #[arg(long)]
    pub project: Option<String>,
    /// Hours until it stops by itself [default: as before, else as configured, else 2].
    #[arg(long)]
    pub hours: Option<f64>,
    /// Do not ask, should the provider say that something is lost with it.
    #[arg(long, short)]
    pub yes: bool,
    /// Where it was, whatever the rules would choose now.
    #[arg(skip)]
    pub stays_there: bool,
    /// See [`Create::most`].
    #[arg(skip)]
    pub most: Option<Costs>,
}

/// What a machine does when nobody uses it.
#[derive(Clone, Copy, Debug, Default, Args, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub(crate) struct Idle {
    /// Stay on when nobody uses it. `--stay-on=false` takes that back.
    #[arg(long, value_name = "YES", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub stay_on: Option<bool>,
}

/// How long a machine that starts stays on.
#[derive(Clone, Copy, Debug, Args)]
struct Stays {
    /// Hours until it stops by itself.
    #[arg(long)]
    hours: Option<f64>,
    #[command(flatten)]
    idle: Idle,
}

/// How long a machine stays on from now.
#[derive(Clone, Copy, Debug, Args)]
struct StaysFor {
    /// Hours from now until it stops by itself.
    #[arg(long)]
    hours: f64,
    #[command(flatten)]
    idle: Idle,
}

#[derive(Debug, Args)]
struct Add {
    /// Where it is, such as `user@host` or a name from `~/.ssh/config`.
    address: String,
    /// What to call it [default: its host name].
    #[arg(long)]
    name: Option<String>,
    /// Provider that reaches it.
    #[arg(long)]
    provider: Option<String>,
    /// Sign Claude Code in there, in place of the sign-in it has.
    #[arg(long, value_name = "SIGN_IN")]
    claude: Option<ClaudeSignIn>,
    /// Do not ask, whatever is replaced.
    #[arg(long, short)]
    yes: bool,
}

/// The command contribution for statically linked hosts.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |matches| match matches.subcommand() {
            Some(("claude-token" | "github-login", options)) => !options.get_flag("forget"),
            // The panel is drawn at once, and tells that it waits for the daemon.
            None | Some(("watch", _)) => false,
            Some(_) => true,
        },
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        if cli.timing {
            timing::begin();
        }
        let exit_code = if let Some(command) = cli.command {
            let is_run = is_run_on_one(&command);
            let done = Box::pin(run(command, cli.machine_id)).await;
            timing::tell();
            let done = done.or_else(|error| {
                if !is_run {
                    return Err(error);
                }
                // So that it is not taken for the status of the command.
                eprintln!("{}", printable_lines(&error));
                Ok(runs::FAILED)
            });
            // Much of what goes wrong is told in the words of a machine or a service.
            done.map_err(|error| printable_lines(&error))?
        } else {
            panel().await?;
            0
        };
        Ok(StaticCliOutcome {
            exit_code,
            ..StaticCliOutcome::default()
        })
    })
}

/// Show the control panel, which needs a terminal.
#[cfg(feature = "tui")]
async fn panel() -> Result<(), String> {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err(
            "the control panel needs a terminal; `bcode machine list` and the other commands do \
             not, see `bcode machine --help`"
                .to_owned(),
        );
    }
    carry::wake();
    crate::panel::run().await
}

#[cfg(not(feature = "tui"))]
#[allow(clippy::unused_async)] // As with the feature.
async fn panel() -> Result<(), String> {
    Err("this Bcode has no control panel; see `bcode machine --help`".to_owned())
}

/// Whether these are arguments of `bcode machine`.
#[cfg(all(test, feature = "tui"))]
pub(crate) fn is_understood(words: &[String]) -> bool {
    let words = std::iter::once("machine").chain(words.iter().map(|word| &**word));
    Cli::try_parse_from(words).is_ok()
}

/// Returns the exit status.
async fn run(command: Operation, machine: Option<String>) -> Result<u8, String> {
    let done = match command {
        Operation::ClaudeToken { ref forget } if forget.forget => {
            Some(credentials::forget(Slot::Claude, forget.yes))
        }
        Operation::GithubLogin { ref forget } if forget.forget => {
            Some(credentials::forget(Slot::Github, forget.yes))
        }
        Operation::Watch => Some(carry::watch().await),
        // Only for a machine that was made its provider has to be asked.
        Operation::Queue(QueueOptions {
            command: Some(Queue::Release { ref name }),
            ..
        }) => release(name).map(|did| did.then_some(())).transpose(),
        _ => None,
    };
    if let Some(done) = done {
        return done.map(|()| 0);
    }
    if !matches!(command, Operation::LayersReport { .. }) {
        carry::wake();
    }
    let settings = Settings::load();
    // With settings that cannot be used, nothing is set up by them.
    let only_looks = matches!(command, Operation::Settle) && settings.is_err();
    let settings = settings_for(&command, settings)?;
    // Nothing here submits model work, so the caller's account selection is irrelevant.
    let client = BcodeClient::default_endpoint_without_runtime_context();
    // A provider may take its time to start a machine, and would go on after we gave up.
    let patience = client.request_timeout().max(PROVIDER_LIMIT);
    let client = client.with_request_timeout(patience);
    if let Operation::LayersReport { before } = command {
        return layers_report(&client, &settings, before).await.map(|()| 0);
    }
    let mut providers = providers::enabled(&client).await?;
    providers.mean_only(machine);
    providers.lets_sign_in = may_sign_in(
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        placement::is_agent(),
    );
    providers.offers_there = providers.lets_sign_in && offers_there(&command);
    if let Operation::Queue(QueueOptions {
        command: Some(Queue::Release { name }),
        ..
    }) = &command
    {
        let told = stop_counting(&providers, name).await?;
        println!("{}", printable_lines(&told));
        return Ok(0);
    }
    if only_looks {
        Starts::here().settle(&providers, true).await;
        return Ok(0);
    }
    if let Operation::End { provider, machine } = &command {
        rest::end(&providers, provider, machine, now()).await?;
        return Ok(0);
    }
    if let Operation::Wait(arguments) = command {
        return overview::wait(&providers, arguments).await;
    }
    run_with(&client, &providers, &settings, command).await
}

/// Whether a command that lacks only a sign-in may begin one. An agent's commands also run in a
/// terminal, but nobody asked for that sign-in, which may make lasting tokens.
const fn may_sign_in(has_terminal: bool, is_agent: bool) -> bool {
    has_terminal && !is_agent
}

/// Whether a command ends with [`there::offer`] for the machine that it brings up to date.
const fn offers_there(command: &Operation) -> bool {
    matches!(
        command,
        Operation::Create(_) | Operation::Task(_) | Operation::Open(_) | Operation::Setup(_)
    )
}

/// The settings for a command. One that uses none also goes on when they cannot be used, and says so:
/// they may be those of a newer Bcode, and machines still have to be seen and stopped.
fn settings_for(
    command: &Operation,
    settings: Result<Settings, String>,
) -> Result<Settings, String> {
    settings.or_else(|error| {
        if uses_settings(command) {
            return Err(error);
        }
        eprintln!(
            "{}\nThis command does not use them and goes on.",
            printable_lines(&error)
        );
        Ok(Settings::default())
    })
}

/// Whether [`run_with`] gives the settings to this command.
const fn uses_settings(command: &Operation) -> bool {
    match command {
        Operation::Queue(options) => matches!(options.command, Some(Queue::Start { .. })),
        Operation::List { .. }
        | Operation::Sessions { .. }
        | Operation::Status(_)
        | Operation::Wait(_)
        | Operation::Reuse { .. }
        | Operation::Settle
        | Operation::End { .. }
        | Operation::Send(_)
        | Operation::Answer(_)
        | Operation::Shell { .. }
        | Operation::Run { .. }
        | Operation::Runs(_)
        | Operation::Stop { .. }
        | Operation::Recover { .. }
        | Operation::Snapshot(_)
        | Operation::Usage { .. }
        | Operation::Logs { .. }
        | Operation::Copy(_)
        | Operation::Providers(_)
        | Operation::Login { .. }
        | Operation::SignIn(_)
        | Operation::Limit(_)
        | Operation::Logout { .. }
        | Operation::Credentials(_)
        | Operation::ClaudeToken { .. }
        | Operation::GithubLogin { .. } => false,
        Operation::Create(_)
        | Operation::Place(_)
        | Operation::Add(_)
        | Operation::Task(_)
        | Operation::Open(_)
        | Operation::Start { .. }
        | Operation::Size(_)
        | Operation::Extend { .. }
        | Operation::Rename { .. }
        | Operation::Action(_)
        | Operation::Setup(_)
        | Operation::Clear(_)
        | Operation::Sync { .. }
        | Operation::Apply(_)
        | Operation::Prepare(_)
        | Operation::LayersReport { .. }
        | Operation::Continue(_)
        | Operation::Watch
        | Operation::HandOver { .. }
        | Operation::GoOn(_)
        | Operation::Rest { .. }
        | Operation::Forget { .. }
        | Operation::Delete { .. } => true,
    }
}

/// Returns the exit status.
async fn run_with(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    command: Operation,
) -> Result<u8, String> {
    match command {
        Operation::Create(arguments) => {
            check_typed(providers, &arguments.fresh).await?;
            Box::pin(create(client, providers, settings, *arguments)).await
        }
        Operation::Task(arguments) => {
            check_typed(providers, &arguments.fresh).await?;
            Box::pin(give_task(client, providers, settings, *arguments)).await
        }
        Operation::Queue(options) => {
            Box::pin(queue::run(client, providers, settings, options)).await
        }
        Operation::Run {
            from_here: true,
            name,
            timeout,
            folder,
            command,
            ..
        } => {
            let wants = folder.wants(settings, &command, timeout)?;
            Box::pin(runs::from_here(client, &name, &wants)).await
        }
        Operation::Runs(options) => Box::pin(runs::manage(client, options)).await,
        command if is_run_on_one(&command) => {
            let Operation::Run { name, command, .. } = command else {
                return Ok(0);
            };
            let (provider, machine) = find(providers, &name).await?;
            Box::pin(runs::attached(
                client,
                provider,
                &machine,
                &command_line(&command),
            ))
            .await
        }
        command => Box::pin(do_with(client, providers, settings, command))
            .await
            .map(|()| 0),
    }
}

/// Whether this is `run` on one machine, which passes input, output and exit status on.
fn is_run_on_one(command: &Operation) -> bool {
    if matches!(
        command,
        Operation::Run {
            from_here: true,
            ..
        }
    ) {
        return true;
    }
    matches!(command, Operation::Run { all: false, name, timeout: None, .. }
        if !is_pattern(name) && !name.contains(','))
}

/// Do what succeeds or fails.
async fn do_with(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    command: Operation,
) -> Result<(), String> {
    match command {
        Operation::Reuse { name, never } => reuse(providers, &name, !never).await,
        Operation::Place(place) => Box::pin(show_place(client, providers, settings, *place)).await,
        Operation::LayersReport { before } => layers_report(client, settings, before).await,
        Operation::Apply(arguments) => apply(providers, settings, arguments).await,
        Operation::Prepare(arguments) => {
            Box::pin(prepare(client, providers, settings, arguments)).await
        }
        Operation::Add(arguments) => Box::pin(add(providers, settings, arguments)).await,
        Operation::List { json } => list(providers, settings, json).await,
        Operation::Sessions { name, json } => sessions(providers, name.as_deref(), json).await,
        Operation::Continue(arguments) => {
            Box::pin(carry::go_on(client, providers, settings, arguments)).await
        }
        Operation::Open(arguments) => {
            check_typed(providers, &arguments.fresh).await?;
            Box::pin(open_on(client, providers, settings, *arguments)).await
        }
        Operation::Shell { name } => attach(providers, &name, true, None).await,
        Operation::Status(arguments) => overview::show(providers, arguments).await,
        Operation::Send(arguments) => talk::send(providers, arguments).await,
        Operation::GoOn(arguments) => talk::go_on(client, providers, settings, arguments).await,
        Operation::Answer(arguments) => talk::answer(providers, arguments).await,
        Operation::Run {
            all,
            name,
            timeout,
            command,
            ..
        } => run_on(providers, all, name, timeout, command).await,
        Operation::Start {
            which,
            stays,
            size,
            yes,
        } => {
            let size = size.as_deref();
            Box::pin(start(client, providers, settings, which, stays, size, yes)).await
        }
        Operation::Size(how) => Box::pin(resize::run(client, providers, settings, how)).await,
        Operation::Extend { which, stays, yes } => {
            Box::pin(extend(client, providers, settings, &which, &stays, yes)).await
        }
        Operation::Stop { which, yes } => stop(providers, &which, yes).await,
        Operation::Recover { which, yes } => care::recover(providers, &which, yes).await,
        Operation::Rename { name, new, yes } => {
            care::rename(providers, settings, &name, &new, yes).await
        }
        Operation::Snapshot(command) => care::snapshots(providers, command).await,
        Operation::Usage { which } => care::usage(providers, &which).await,
        Operation::Logs { name, lines } => care::logs(providers, &name, lines).await,
        Operation::Copy(options) => copy::copy(providers, &options).await,
        Operation::Providers(options) => service::show(providers, options).await,
        Operation::Login { provider, yes } => service::sign_in(providers, &provider, yes).await,
        Operation::SignIn(options) => Box::pin(there::run(providers, settings, options)).await,
        Operation::Limit(options) => crate::limit::set(providers, options).await,
        Operation::Logout { provider, yes } => service::sign_out(providers, &provider, yes).await,
        Operation::Action(options) => service::act(client, providers, settings, options).await,
        Operation::Setup(options) => Box::pin(set_up_again(providers, settings, options)).await,
        Operation::Clear(options) => {
            Box::pin(clear::clear(client, providers, settings, options)).await
        }
        Operation::Sync {
            which,
            as_given,
            yes,
            agreed,
        } => {
            let before = agreed_before(yes, agreed)?;
            sync(providers, settings, &which, as_given, before).await
        }
        Operation::Credentials(arguments) => Box::pin(credentials::run(providers, arguments)).await,
        Operation::ClaudeToken { forget } => save(providers, Slot::Claude, &forget).await,
        Operation::GithubLogin { forget } => save(providers, Slot::Github, &forget).await,
        Operation::Settle => {
            Starts::here().settle(providers, true).await;
            Box::pin(queue::look(client, providers, settings)).await;
            Ok(())
        }
        // Handled above.
        Operation::Create(_)
        | Operation::Task(_)
        | Operation::Queue(_)
        | Operation::Watch
        | Operation::Runs(_)
        | Operation::End { .. }
        | Operation::Wait(_) => Ok(()),
        Operation::HandOver { .. } | Operation::Rest { .. } => {
            Box::pin(see_to(client, providers, settings, command)).await
        }
        Operation::Delete { names, yes } => delete(client, providers, settings, &names, yes).await,
        Operation::Forget { name, yes } => forget(client, settings, &name, yes).await,
    }
}

/// Do what the process in the background asks for one machine.
async fn see_to(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    command: Operation,
) -> Result<(), String> {
    match command {
        Operation::HandOver { provider, machine } => {
            let (provider, machine) = (&*provider, &*machine);
            next::hand_over(client, providers, settings, provider, machine, None, now()).await
        }
        Operation::Rest { plugin, machine } => {
            let look = rest::look(client, providers, settings, &plugin, &machine, now());
            Box::pin(look).await
        }
        _ => Ok(()),
    }
}

/// Make a credential and save it.
async fn save(providers: &Providers<'_>, slot: Slot, options: &Forgetting) -> Result<(), String> {
    Box::pin(credentials::save(providers, slot, options.yes)).await
}

/// Note whether later tasks may use a machine.
async fn reuse(providers: &Providers<'_>, name: &str, may: bool) -> Result<(), String> {
    let (provider, machine) = find(providers, name).await?;
    if provider.info.existing {
        return Err(format!(
            "{name} is your own computer, which is only used where you name it, as with `--on {name}`"
        ));
    }
    let mut record = record::load(&provider.info.provider_id, &machine).ok_or_else(|| {
        format!("{name} was not set up from this computer; `bcode machine setup {name}` does that")
    })?;
    record.reuse = Some(may);
    record::save(provider, &machine, &record)?;
    println!(
        "{name}: {}",
        if may {
            "tasks of its project use it again when it is idle"
        } else {
            "no other task uses it by itself"
        }
    );
    Ok(())
}

/// Refuse the names that no sign-in has, which would otherwise change nothing without a word. What
/// is on a machine is known too, whatever became of its plugin.
async fn check_sign_ins(
    providers: &Providers<'_>,
    ways: &BTreeMap<String, Vec<Way>>,
    record: &Record,
) -> Result<(), String> {
    let mut names: BTreeSet<_> = Slot::ALL.map(|slot| slot.kind().to_owned()).into();
    names.extend(record.sign_ins.keys().chain(record.ways.keys()).cloned());
    names.insert(rules::ALL.to_owned());
    if ways.keys().all(|name| names.contains(name)) {
        return Ok(());
    }
    let (host, plugins) = providers.sign_ins();
    let all = found::ask(host, plugins).await;
    names.extend(all.sign_ins.into_iter().map(|found| found.told.name));
    let Some(unknown) = ways.keys().find(|name| !names.contains(*name)) else {
        return Ok(());
    };
    names.retain(|name| found::is_name(name) && !name.starts_with("settings-"));
    let names = names.into_iter().collect::<Vec<_>>().join(", ");
    let mut text = format!(
        "no sign-in is called {}. There are {names}, and `*` for all",
        printable(unknown)
    );
    for problem in all.problems {
        text.push('\n');
        text.push_str(&printable_lines(&problem));
    }
    Err(text)
}

/// The same for what the user typed for a new machine.
async fn check_typed(providers: &Providers<'_>, fresh: &Fresh) -> Result<(), String> {
    let ways = fresh.sign_in.iter().cloned().collect();
    Box::pin(check_sign_ins(providers, &ways, &Record::default())).await
}

/// Set a machine up again, with another profile or other sign-ins if any are given.
async fn set_up_again(
    providers: &Providers<'_>,
    settings: &Settings,
    options: SettingUp,
) -> Result<(), String> {
    let (provider, machine) = find(providers, &options.name).await?;
    let (_used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
    let mut record = record::load_or_new(&provider.info.provider_id, &machine);
    if options.profile.is_some() {
        record.profile = settings.profile(options.profile.as_deref())?;
    }
    // The later choice for this machine counts, in whichever way it was said.
    if options.claude.is_some() {
        record.ways.remove(Slot::Claude.kind());
        record.claude = options.claude;
    }
    let ways: BTreeMap<_, _> = options.sign_in.into_iter().collect();
    check_sign_ins(providers, &ways, &record).await?;
    if gives_nothing(&ways) {
        record.ways.clear();
    }
    if ways.contains_key(Slot::Claude.kind()) || (gives_nothing(&ways) && options.claude.is_none())
    {
        record.claude = None;
    }
    // What was refused is asked again, as the user may want it now.
    record.no_copy.clear();
    record.not_there.clear();
    record.ways.extend(ways);
    let identity = (Limits::of(settings, provider)?)
        .identity(provider, &machine)
        .await?;
    private::ask_again(&provider.info.provider_id, &machine.name, &identity)?;
    let mut wares = Wares::read(settings, provider, record, Some(&machine), false).await?;
    wares.harnesses.extend(options.harness);
    wares.may_replace()?;
    wares.agree(provider, &machine, SET_UP, options.yes).await?;
    Box::pin(wares.set_up(provider, &machine)).await?;
    tell_kept(provider, &machine);
    setup::use_new_settings(provider, &machine).await?;
    there::offer_beside(provider, &machine).await;
    Ok(())
}

async fn extend(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    which: &Which,
    stays: &StaysFor,
    yes: bool,
) -> Result<(), String> {
    let lifetime = lifetime(Some(stays.hours))?;
    let chosen = choose(providers, which)
        .await
        .found()?
        .rented()
        .in_state(which, &[MachineState::Running])
        .await;
    let words = ("Set the time of", "extended");
    ending::agree_told(&[Ability::Extend], words, &chosen.names(), yes)?;
    chosen
        .each(|provider, machine| {
            Box::pin(async move {
                let until = now() + lifetime;
                let reserved =
                    going::reserve(&settings.placement, provider, &machine, until).await?;
                let machine = match provider.extend(&machine.id, lifetime).await {
                    Ok(machine) => machine,
                    Err(error) => {
                        reserved.take_back();
                        return Err(error);
                    }
                };
                going::before_a_task(provider, &machine).await?;
                rest::stay_on(provider, &machine, stays.idle.stay_on)?;
                keep_work(client, settings, provider, &machine).await;
                Ok(status(&machine))
            })
        })
        .await
}

/// Stop machines, after a question where something would be lost.
async fn stop(providers: &Providers<'_>, which: &Which, yes: bool) -> Result<(), String> {
    let chosen = choose(providers, which)
        .await
        .found()?
        .rented()
        .in_state(which, &[MachineState::Running, MachineState::Starting])
        .await;
    ending::agree_ending(Ending::Stop, &chosen.machines, yes).await?;
    chosen
        .each(|provider, machine| {
            Box::pin(async move {
                if !provider.is_asleep(&machine)
                    && (rest::of(provider, &machine).is_some()
                        || rest::unused_since(provider, &machine).is_some())
                {
                    rest::stays_off(provider, &machine)?;
                    return Ok(format!("{}, and stays off", status(&machine)));
                }
                let stopped = provider.stop(&machine.id).await?;
                rest::stays_off(provider, &machine)?;
                Ok(status(&stopped))
            })
        })
        .await
}

/// Start machines, and give them what changed since.
async fn start(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    which: Which,
    stays: Stays,
    size: Option<&str>,
    yes: bool,
) -> Result<(), String> {
    let chosen = choose(providers, &which)
        .await
        .found()?
        .rented()
        .in_state(&which, &[MachineState::Stopped, MachineState::Stopping])
        .await;
    ending::agree_told(
        &[Ability::Start],
        ("Start", "started"),
        &chosen.names(),
        yes,
    )?;
    chosen
        .each(|provider, machine| {
            Box::pin(async move {
                rest::stay_on(provider, &machine, stays.idle.stay_on)?;
                if let Some(size) = size {
                    let how = resize::How {
                        hours: stays.hours,
                        ..resize::How::typed(yes)
                    };
                    let sizer = Sizer {
                        client,
                        settings,
                        provider,
                    };
                    return resize::change(sizer, machine, size, how).await;
                }
                let machine =
                    start_again(client, settings, provider, &machine, stays.hours, yes).await?;
                Ok(status(&machine))
            })
        })
        .await
}

/// Start a machine that is stopped, and give it what it needs to be used again. With `yes`, the user
/// agreed to whatever there is to know about that.
pub(crate) async fn start_again(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    hours: Option<f64>,
    yes: bool,
) -> Result<Machine, String> {
    let lifetime = usual_lifetime(settings, provider, machine, hours)?;
    // Until it is off, a service may take it for one that runs, and refuse.
    let machine = stopped(provider, machine.clone()).await?;
    let sizer = Sizer {
        client,
        settings,
        provider,
    };
    // The user may have agreed to another size while it was off.
    if let Some(started) = Box::pin(sizing::start_kept(sizer, &machine, hours, yes)).await? {
        return Ok(started);
    }
    let reserved =
        going::reserve(&settings.placement, provider, &machine, now() + lifetime).await?;
    let machine = match turn_on(provider, &machine, lifetime, yes).await {
        Ok(machine) => machine,
        Err(error) => {
            reserved.take_back();
            return Err(error);
        }
    };
    let machine = started(client, settings, provider, machine).await?;
    if let Err(error) = Box::pin(sizing::runs_again(sizer, &machine)).await {
        eprintln!("{}: {error}", machine.name);
    }
    Ok(machine)
}

/// Have the provider start a machine, after a question where the user has to know something first.
/// With `yes`, they agreed to that before.
async fn turn_on(
    provider: &Provider<'_>,
    machine: &Machine,
    lifetime: u64,
    yes: bool,
) -> Result<Machine, String> {
    let ask = match ask_to_start(provider, machine, lifetime, yes).await? {
        Begun::On(machine) => return Ok(machine),
        Begun::Asks(ask) => ask,
    };
    let name = &machine.name;
    let id = &provider.info.provider_id;
    let refused = format!(
        "{ask}\n{name} was not started. If you mean it, use `bcode machine start {id}/{name} --yes`."
    );
    if yes || !provider.can_ask {
        return Err(refused);
    }
    // Nothing else is printed meanwhile, as nothing is waited for.
    if !ending::confirm(&format!("{ask}\nStart {name} anyway?"))? {
        return Err(format!("{name} was not started"));
    }
    match ask_to_start(provider, machine, lifetime, true).await? {
        Begun::On(machine) => Ok(machine),
        Begun::Asks(_) => Err(refused),
    }
}

/// Ask the provider for a start. When its answer takes long, say how the machine is.
async fn ask_to_start(
    provider: &Provider<'_>,
    machine: &Machine,
    lifetime: u64,
    agreed: bool,
) -> Result<Begun, String> {
    let tells = async {
        let mut pause = Duration::from_secs(10);
        loop {
            tokio::time::sleep(pause).await;
            pause = Duration::from_mins(1);
            let now = provider.get(&machine.id).await.ok();
            eprintln!("{}: {}", machine.name, not_on_yet(now.as_ref()));
        }
    };
    tokio::select! {
        begun = provider.start(machine, lifetime, agreed) => begun,
        () = tells => Err(format!("{} did not start", machine.name)),
    }
}

/// How a machine is that was to be started a while ago.
fn not_on_yet(now: Option<&Machine>) -> String {
    match now {
        Some(now) if now.state == MachineState::Stopping => status(now),
        _ => "still waiting for its start".to_owned(),
    }
}

/// How many seconds a machine runs, unless `hours` says it.
pub(crate) fn usual_lifetime(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    hours: Option<f64>,
) -> Result<u64, String> {
    let config = settings_of(settings, provider, machine)?.1;
    lifetime(hours.or(config.hours))
}

/// Wait for a machine that was just turned on, and give it what it needs to be used again.
pub(crate) async fn started(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: Machine,
) -> Result<Machine, String> {
    let machine = wait(provider, machine).await?;
    Box::pin(refresh_one(client, settings, provider, &machine, [])).await;
    // It ended with the machine.
    keep_work(client, settings, provider, &machine).await;
    Ok(machine)
}

/// Run a command on several machines, each over a connection of its own.
async fn run_on(
    providers: &Providers<'_>,
    all: bool,
    name: String,
    limit: Option<Duration>,
    mut command: Vec<String>,
) -> Result<(), String> {
    let which = if all {
        command.insert(0, name);
        Which::new(&[], true)
    } else {
        Which::new(&[name], false)
    };
    let command = again::marked(&command_line(&command));
    let command = &*command;
    choose(providers, &which)
        .await
        .found()?
        .in_state(&which, &[MachineState::Running])
        .await
        .each(|provider, machine| {
            Box::pin(async move {
                rest::start_if_stopping(provider, &machine).await?;
                let (_used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
                let ready = readiness::handoff(provider, &machine, "before command dispatch");
                let limit = if let Some(limit) = limit {
                    let start = std::time::Instant::now();
                    tokio::time::timeout(limit, ready)
                        .await
                        .map_err(|_| "time expired before command dispatch")??;
                    Some(
                        limit
                            .checked_sub(start.elapsed())
                            .ok_or("time expired before command dispatch")?,
                    )
                } else {
                    ready.await?;
                    None
                };
                let reach = provider.reach(&machine.id, false).await?;
                run::run(&reach, command, limit).await
            })
        })
        .await
}

async fn forget(
    client: &BcodeClient,
    settings: &Settings,
    name: &str,
    yes: bool,
) -> Result<(), String> {
    let found = record::all_named(Named::new(name))?;
    if found.is_empty() {
        return Err(format!("this computer remembers no machine called {name}"));
    }
    if found.iter().any(|(_, record)| record.work.is_some()) {
        let lost = Lost {
            name: name.to_owned(),
            losses: Losses {
                work: vec![format!(
                    "the work that it saved, which `bcode machine continue {name}` goes on with \
                     once it ended"
                )],
                ..Losses::default()
            },
        };
        ending::agree(Ending::Delete, &[lost], yes)?;
    }
    for (known, record) in found {
        match record.work {
            Some(work) => forget_work(client, settings, &work).await?,
            None => record::forget(&known.provider, &known.id)?,
        }
        eprintln!(
            "{name}: forgotten here. If the machine is still there, delete it at its provider."
        );
    }
    Ok(())
}

async fn delete(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    names: &[String],
    yes: bool,
) -> Result<(), String> {
    let (patterns, exact): (Vec<_>, Vec<_>) =
        (Which::new(names, false).names.into_iter()).partition(|name| is_pattern(name));
    let mut chosen = if patterns.is_empty() {
        Chosen {
            machines: Vec::new(),
            missing: Vec::new(),
            problems: Vec::new(),
        }
    } else {
        choose(providers, &Which::new(&patterns, false)).await
    };
    let mut lookups: Vec<BoxFuture<'_, _>> = Vec::new();
    for name in &exact {
        lookups.push(Box::pin(to_delete(providers, name)));
    }
    let mut missing = Vec::new();
    let mut ended = Vec::new();
    for (name, found) in exact.iter().zip(at_once(AT_ONCE, lookups).await) {
        match found {
            Ok(ToDelete::Machine(one)) => {
                let is_it = |other: &One<'_, '_>| {
                    other.machine.id == one.machine.id && std::ptr::eq(other.provider, one.provider)
                };
                if !chosen.machines.iter().any(is_it) {
                    chosen.machines.push(one);
                }
            }
            Ok(ToDelete::Work(work)) => ended.push((name, work)),
            Err(problem) => missing.push(problem),
        }
    }
    chosen.machines.retain(|one| {
        let Some(reason) = one.provider.lists_itself() else {
            return true;
        };
        // A pattern means those that can be deleted.
        if one.named {
            let name = &one.machine.name;
            missing.push(format!(
                "{name} stays: {reason}. `bcode machine clear {}/{name}` takes away what Bcode put \
                 there",
                one.provider.info.provider_id
            ));
        }
        false
    });
    if !missing.is_empty() {
        if names.len() > 1 {
            missing.push("Nothing was deleted.".to_owned());
        }
        return Err(missing.join("\n"));
    }
    if !yes {
        let mut lost = ending::losses(Ending::Delete, &chosen.machines).await;
        lost.extend(ended.iter().map(|(name, _)| Lost {
            name: (*name).clone(),
            losses: Losses {
                work: vec![
                    "the work that it saved before it ended, which `bcode machine continue` goes \
                     on with"
                        .to_owned(),
                ],
                ..Losses::default()
            },
        }));
        ending::agree(Ending::Delete, &lost, yes)?;
    }
    for (name, work) in &ended {
        let _ends = record::work_is_to_end(work)?;
        forget_work(client, settings, work).await?;
        println!("{name}: its saved work is deleted");
    }
    if chosen.machines.is_empty() && chosen.problems.is_empty() {
        return Ok(());
    }
    chosen
        .each(|provider, machine| {
            Box::pin(async move {
                let note = delete_one(client, settings, provider, &machine).await?;
                let done = if provider.info.existing {
                    "taken off the list"
                } else {
                    "deleted"
                };
                Ok(note.map_or_else(|| done.to_owned(), |note| format!("{done}; {note}")))
            })
        })
        .await
}

/// What a name to delete stands for.
enum ToDelete<'b, 'a> {
    Machine(One<'b, 'a>),
    /// The machine ended and only this is left.
    Work(Work),
}

async fn to_delete<'b, 'a>(
    providers: &'b Providers<'a>,
    name: &str,
) -> Result<ToDelete<'b, 'a>, String> {
    match look_up(providers, name, Purpose::Delete).await? {
        Looked::Found(provider, machine) => Ok(ToDelete::Machine(One {
            provider,
            machine,
            named: true,
        })),
        Looked::Missing(answers) => {
            let left = ended(&answers).await.into_iter();
            match left
                .map(|(work, _)| work)
                .find(|work| Named::new(name).did(work))
            {
                Some(work) => Ok(ToDelete::Work(work)),
                None => Err(missing(name, &answers).await),
            }
        }
    }
}

async fn delete_one(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Option<String>, String> {
    let (record, config) = settings_of(settings, provider, machine)?;
    provider.has_no_broker(&machine.id).await?;
    let _ends = record::is_to_end(&provider.info.provider_id, machine)?;
    // Access ends first, so that a failed deletion cannot leave a machine signed in.
    let note = setup::disconnect_for_good(provider, machine, &config).await;
    provider.delete(&machine.id).await?;
    match record.and_then(|record| record.work) {
        Some(work) => forget_work(client, settings, &work).await?,
        None => record::forget(&provider.info.provider_id, &machine.id)?,
    }
    Ok(note)
}

/// What this computer remembers of a machine, and the settings it has now.
pub(crate) fn settings_of(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(Option<Record>, MachinesConfig), String> {
    let info = &provider.info;
    let record = record::load(&info.provider_id, machine);
    let profile = record.as_ref().and_then(|record| record.profile.as_deref());
    let config = settings.placed(profile, &info.provider_id, info.existing, false)?;
    Ok((record, config))
}

/// What a machine gets, read before the machine is touched, so that something missing here shows
/// first. What `bcode`, `files` and `setup` name is only read later.
pub(crate) struct Wares {
    pub(crate) config: MachinesConfig,
    share: Share,
    pub(crate) sign_in: Option<SignIn>,
    record: Record,
    /// The settings that only this command was given.
    given: String,
    /// Whether a machine that has something already may be sent this in place of it.
    may_be_sent: bool,
    /// What may go there because of where it is.
    limits: Limits,
    /// The harnesses of agents that were chosen for what is about to be done there.
    harnesses: BTreeSet<String>,
    /// Whether it may have a copy of the sign-in to GitHub, as one that got it before.
    had_github: bool,
    /// What its agents get, once that is settled.
    sign_ins: Option<Bringing>,
}

/// The settings that a machine gets only because this command was given them, as TOML.
fn given(
    provider: &Provider<'_>,
    record: &Record,
    config: &MachinesConfig,
    chosen: bool,
) -> Result<String, String> {
    if config::overrides().is_empty() {
        return Ok(String::new());
    }
    let info = &provider.info;
    let usual = Settings::load_usual().and_then(|usual| {
        usual.placed(
            record.profile.as_deref(),
            &info.provider_id,
            info.existing,
            chosen,
        )
    });
    // Without these, the usual ones may not even be whole.
    share::given(config, usual.as_ref().unwrap_or(config))
}

/// Note the settings that only this command was given as those that stay with the machine.
fn keep_given(
    settings: &Settings,
    provider: &Provider<'_>,
    record: &mut Record,
    chosen: bool,
) -> Result<(), String> {
    let info = &provider.info;
    let profile = record.profile.as_deref();
    let config = settings.placed(profile, &info.provider_id, info.existing, chosen)?;
    record.layer = Some(given(provider, record, &config, chosen)?);
    Ok(())
}

impl Wares {
    /// As [`Self::read`], for a machine that is new here, with what commands print for it. The
    /// settings that only this command was given stay with it, unless it has those of one before it.
    async fn read_new(
        settings: &Settings,
        provider: &Provider<'_>,
        mut record: Record,
        machine: Option<&Machine>,
        chosen: bool,
    ) -> Result<Self, String> {
        if record.layer.is_none() {
            keep_given(settings, provider, &mut record, chosen)?;
        }
        let mut wares = Self::read(settings, provider, record, machine, chosen).await?;
        if provider.concern.is_some() {
            if !provider.info.existing {
                // Whether or not anything speaks against it, a new machine has nothing to lose.
                wares.sign_in.get_or_insert(SignIn::None);
            }
            if let Some(told) = held::told_of_keys(provider, &wares.share.written_keys()?) {
                eprintln!("{}", printable_lines(&told));
            }
        }
        wares.complete(provider).await?;
        if let Some(sign_ins) = &mut wares.sign_ins {
            sign_ins.is_new = !provider.info.existing;
        }
        Ok(wares)
    }

    /// The same for a machine that others are copied from. It gets the programs of agents, and is
    /// signed out in the end.
    async fn read_to_prepare(
        settings: &Settings,
        provider: &Provider<'_>,
        mut record: Record,
        chosen: bool,
    ) -> Result<Self, String> {
        keep_given(settings, provider, &mut record, chosen)?;
        let mut wares = Self::read(settings, provider, record, None, chosen).await?;
        let programs = Bringing::programs(provider, &wares.config, &wares.record).await;
        wares.sign_ins = Some(programs);
        wares.complete(provider).await?;
        Ok(wares)
    }

    /// Run the commands that print credentials, and settle with the user what is copied. Doing it
    /// again asks nothing.
    async fn complete(&mut self, provider: &Provider<'_>) -> Result<(), String> {
        self.share.complete().await?;
        self.agree_to_github(provider)?;
        if self.sign_ins.is_none() {
            let (config, record) = (&self.config, &mut self.record);
            let settled = Bringing::settle(
                provider,
                &self.limits,
                config,
                record,
                self.harnesses.iter().map(String::as_str),
                ask_unless_quiet(provider),
            );
            let mut settled = Box::pin(settled).await?;
            // It takes over from a subscription, and is there already where that is not used.
            if !matches!(self.sign_in, Some(SignIn::Subscription(_))) {
                settled.leave_out(CLAUDE_CREDIT);
            }
            if let Some(told) = settled
                .told_of_held()
                .filter(|_| !provider.channels.are_quiet())
            {
                eprintln!("{}", printable_lines(&told));
            }
            self.sign_ins = Some(settled);
        }
        Ok(())
    }

    /// Ask before this computer's sign-in to GitHub is copied, unless the user named it or the machine
    /// had it before.
    fn agree_to_github(&mut self, provider: &Provider<'_>) -> Result<(), String> {
        let name = Slot::Github.kind();
        let Some(github) = self.share.github.as_ref().filter(|_| self.share.is_copy) else {
            return Ok(());
        };
        if self.had_github || self.record.may_copy.contains(name) {
            return Ok(());
        }
        if may_copy_github_now(&self.record) {
            self.record.no_copy.remove(name);
        }
        if !self.record.no_copy.contains(name) {
            let copy = consent::Copy {
                name: name.to_owned(),
                title: "GitHub sign-in of `gh`".to_owned(),
                account: github.login.clone(),
                risk: Some("Whoever gets it can change your repositories".to_owned()),
            };
            let machine = where_to(provider, &self.record);
            let said = consent::settle(&[copy], &machine, ask_unless_quiet(provider))?;
            if said.may.contains(name) {
                self.record.may_copy.insert(name.to_owned());
                return Ok(());
            }
            if said.refused.is_empty() {
                eprintln!(
                    "{machine}: Git is not signed in, because that would copy your sign-in to \
                     GitHub. Allow it with `bcode accounts allow {name}`."
                );
                // So that this is settled the next time.
                self.record.sent = None;
            }
            self.record.no_copy.extend(said.refused);
        }
        self.share.github = None;
        Ok(())
    }

    /// Send a machine that others are copied from all that it needs until it is signed out.
    async fn send_to_prepare(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<(), String> {
        let (config, sign_in) = (&self.config, self.sign_in.as_ref());
        setup::send(provider, machine, config, &self.share, self.claude()).await?;
        let uses = setup::Uses::of(config, sign_in, None);
        setup::settle_access(provider, machine, config, &uses).await?;
        // `bring` consumes the programs chosen by `read_to_prepare`. After a publication
        // restore access for the next build, but do not rerun the user's setup script.
        if self.sign_ins.is_some() {
            setup::finish(provider, machine, config).await?;
            self.bring(provider, machine, true).await?;
        }
        Ok(())
    }

    /// Bring what the agents need there, and tell what they lack. Fails when it may still have what it
    /// should not have.
    async fn bring(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        again: bool,
    ) -> Result<(), String> {
        let bringing = self.sign_ins.take().unwrap_or_default();
        let record = &mut self.record;
        let brought = Box::pin(bringing.bring(provider, machine, record, again)).await;
        let tells = again || !self.harnesses.is_empty();
        let offers = provider.offers_there();
        if tells || offers {
            for lacking in Box::pin(bringing.lacking(provider, machine, tells)).await {
                // Setting it up is for all agents there.
                let offers = offers && (again || lacking.is_wanted);
                match lacking.there.filter(|_| offers) {
                    // Whoever said no is told again, and not asked.
                    Some(one) if !self.record.not_there.contains(&one.found.told.name) => {
                        provider.offer_later(&machine.id, one);
                    }
                    None if !tells => {}
                    _ => eprintln!("{}: {}", machine.name, printable_lines(&lacking.text)),
                }
            }
        }
        brought
    }

    /// The same for a machine that has everything else.
    async fn bring_alone(
        mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        used: Used,
    ) -> Result<(), String> {
        let before = self.record.clone();
        self.complete(provider).await?;
        if self.sign_in == Some(SignIn::Broker) {
            self.leave_claude(provider, machine, false).await?;
        }
        let access = self.settle_access(provider, machine, used).await;
        let brought = self.bring(provider, machine, false).await;
        if self.record != before {
            record::save(provider, machine, &self.record)?;
        }
        access.and(brought)
    }

    /// Before setup a copied disk may still have the original machine's broker identity.
    pub(crate) fn pending(&self) -> Record {
        let mut pending = self.record.clone();
        pending.sent = None;
        let broker = setup::Uses::of(&self.config, self.sign_in.as_ref(), self.sign_ins.as_ref());
        if !broker.all.is_empty() {
            pending.access = Access::Unfinished;
        }
        pending
    }

    /// Note that a machine is about to get access to these credentials of the broker, before it does.
    /// Until that is done it may use them and those that it had.
    fn note_access(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        wanted: &BTreeSet<String>,
    ) -> Result<(), String> {
        let has = self.record.brokered.as_ref();
        if self.config.broker.is_none() && has.is_none_or(BTreeSet::is_empty) {
            return Ok(());
        }
        if let Some(has) = &mut self.record.brokered {
            has.extend(wanted.iter().cloned());
        }
        self.record.access = Access::Unfinished;
        if self.config.broker.is_some() {
            // Later nobody could tell this name from the identifier, also when what follows fails.
            self.record.broker = Some(record::new_broker_name(provider, machine));
        }
        let known = record::load(&provider.info.provider_id, machine);
        let known = known.unwrap_or_else(|| Record {
            sent: None,
            ..self.record.clone()
        });
        let now = Record {
            brokered: self.record.brokered.clone(),
            access: Access::Unfinished,
            broker: self.record.broker.clone(),
            ..known
        };
        record::save(provider, machine, &now)
    }

    /// Give a machine that is there access to what it uses of the broker now, and to nothing else.
    /// While it is in use it only loses what it uses no more, unless an earlier attempt did not end:
    /// more access is for its setup.
    async fn settle_access(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        used: Used,
    ) -> Result<(), String> {
        let is_free = used == Used::ByNobody;
        if self.config.broker.is_none() && !is_free {
            // It may only be out of reach now.
            return Ok(());
        }
        let (config, sign_in) = (&self.config, self.sign_in.as_ref());
        let broker = setup::Uses::of(config, sign_in, self.sign_ins.as_ref());
        let has = self.record.brokered.as_ref();
        // What the broker itself has not got now may come back, and is no choice of the user's.
        let offers = |one: &String| (config.broker.as_ref()).is_some_and(|it| it.offers(one));
        let is_unfinished = self.record.access == Access::Unfinished;
        let is_less = has.map_or(is_unfinished || broker.all.is_empty(), |has| {
            let has_all = is_unfinished || broker.all.is_subset(has);
            has_all && has.difference(&broker.all).all(offers)
        });
        let is_right = has == Some(&broker.all) && !is_unfinished;
        if is_right || !(is_free || is_less) {
            return Ok(());
        }
        self.note_access(provider, machine, &broker.all)?;
        setup::settle_access(provider, machine, &self.config, &broker).await?;
        self.record.brokered = Some(broker.all);
        self.record.access = Access::Settled;
        Ok(())
    }

    /// The same as [`Self::look`], and tell the user about it.
    async fn read(
        settings: &Settings,
        provider: &Provider<'_>,
        record: Record,
        machine: Option<&Machine>,
        chosen: bool,
    ) -> Result<Self, String> {
        let wares = Self::look(settings, provider, record, machine, chosen).await?;
        if let Some(note) = &wares.share.note {
            eprintln!("{}", printable_lines(note));
        }
        Ok(wares)
    }

    /// `chosen` tells that the provider was named for this machine, of which `machine` is known unless
    /// it is still to be made. It prints nothing, because the
    /// control panel may have the screen.
    pub(crate) async fn look(
        settings: &Settings,
        provider: &Provider<'_>,
        mut record: Record,
        machine: Option<&Machine>,
        chosen: bool,
    ) -> Result<Self, String> {
        let info = &provider.info;
        // Nothing was put there without a record then.
        if machine.is_some_and(|machine| is_first_use(provider, machine)) {
            record.noted_there = Some(true);
        }
        let profile = record.profile.as_deref();
        // It may have been removed from the settings since.
        settings.profile(profile)?;
        let mut limits = Limits::of(settings, provider)?;
        let (mut is_named_private, mut not_private) = (false, None);
        if let Some(machine) = machine {
            let identity = limits.identity(provider, machine).await?;
            let ask = |name: &str| {
                if provider.channels.are_quiet() {
                    private::Word::Nobody
                } else {
                    private::ask(name)
                }
            };
            (limits, is_named_private, not_private) = limits.on(&machine.name, &identity, ask)?;
        }
        let mut config = if info.existing && is_named_private {
            settings.placed_private(profile, &info.provider_id, chosen)?
        } else {
            settings.placed(profile, &info.provider_id, info.existing, chosen)?
        };
        // Before the rest is settled, as it may take the place of a sign-in that has to stay here.
        if config.broker.is_none() {
            config.broker = provider.own_broker().await?;
        }
        let (copies, next) = older::apply(&mut config, &record, &limits)?;
        // Last, so that no rule sends what has to stay here.
        let ruled = (copies, next);
        let (sign_in, held) = held::settle(
            settings,
            provider,
            &limits,
            &mut config,
            record.claude,
            ruled,
        )
        .await?;
        // One that it got from here goes when it should have none any more, as when the user no longer
        // calls the computer private.
        let has_claude = |record: &Record| {
            let holds = record.holds.get(Slot::Claude.kind());
            holds.is_some_and(|holds| !holds.is_empty())
        };
        let sign_in =
            sign_in.or_else(|| (info.existing && has_claude(&record)).then_some(SignIn::None));
        let given = given(provider, &record, &config, chosen)?;
        let mut share = Share::read(
            &config,
            &record.instructions,
            &[record.layer.as_deref().unwrap_or_default(), &given],
            copies,
        )
        .await?;
        let is_unsure = (provider.concern.as_ref()).is_some_and(|concern| concern.is_unsure);
        let may_be_sent = !(is_unsure && held.is_some());
        let notes = not_private.into_iter().chain(held);
        let notes: Vec<_> = notes.chain(share.note.take()).collect();
        share.note = (!notes.is_empty()).then(|| notes.join("\n"));
        let had_github = share.github.as_ref().is_some_and(|github| {
            match record.holds.get(Slot::Github.kind()) {
                Some(held) => held.contains(&Secret::new(&github.token).fingerprint()),
                // An earlier version did not note which it has.
                None => record.sent.is_some(),
            }
        });
        share.may_drop_settings = record.layer.is_none();
        record.sent = Some(share.fingerprint(format!("{sign_in:?}").as_bytes())?);
        Ok(Self {
            config,
            share,
            sign_in,
            record,
            given,
            may_be_sent,
            limits,
            harnesses: BTreeSet::new(),
            had_github,
            sign_ins: None,
        })
    }

    /// What Claude Code signs in with, and whether that was chosen for this machine or for those of its
    /// provider, so that it also replaces what a computer has of its own.
    fn claude(&self) -> Option<(&SignIn, bool)> {
        let is_chosen = self.record.claude.is_some() || self.limits.names_claude();
        self.sign_in.as_ref().map(|sign_in| (sign_in, is_chosen))
    }

    /// Bring no sign-in to Claude Code on a computer that has one of its own, unless it was chosen: what
    /// comes from here would go over that. One that came from here before goes away again. `tells` says so.
    async fn leave_claude(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        tells: bool,
    ) -> Result<(), String> {
        if !provider.info.existing
            || !matches!(self.claude(), Some((sign_in, false)) if *sign_in != SignIn::None)
            || !claude::has_own(provider, machine).await?
        {
            return Ok(());
        }
        if tells && !provider.channels.are_quiet() {
            eprintln!(
                "{0}: Claude Code keeps its own sign-in there. `bcode machine setup {0} --claude \
                 subscription` or `--claude broker` replaces it",
                machine.name
            );
        }
        self.sign_in = Some(SignIn::None);
        Ok(())
    }

    /// Nothing is taken off a machine only because its provider had no answer this time.
    fn may_replace(&self) -> Result<(), String> {
        if self.may_be_sent {
            return Ok(());
        }
        Err("nothing was sent, and it keeps what it has. Try again later".to_owned())
    }

    /// Whether a machine gets more than files. A computer the user already had is left alone, unless
    /// it has something to give back.
    fn shares(&self, provider: &Provider<'_>, machine: &Machine) -> bool {
        let before = record::load(&provider.info.provider_id, machine);
        let untouched = before.is_none_or(|before| before.sent == self.record.sent);
        !(provider.info.existing && self.share.is_empty() && untouched)
    }

    /// What was changed on a machine and would be replaced by sending everything again, by its path.
    /// `files` tells that those of the settings are sent too, as when it is set up.
    async fn replaced(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        files: bool,
    ) -> Result<Vec<String>, String> {
        let files = if files { &*self.config.files } else { &[] };
        if files.is_empty() && !self.shares(provider, machine) {
            return Ok(Vec::new());
        }
        let files = setup::home_paths("files", files)?;
        let changed = self.share.changed(provider, machine, &files).await?;
        Ok(changed.all())
    }

    /// Ask before setting a machine up replaces files that were changed there.
    async fn agree(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        words: (&str, &str),
        yes: bool,
    ) -> Result<(), String> {
        if yes {
            return Ok(());
        }
        let lines = ending::replaced(&self.replaced(provider, machine, true).await?);
        ending::agree_to(words, &[Lost::of(machine.name.clone(), &lines)], yes)
    }

    async fn set_up(mut self, provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
        readiness::check(provider, machine, "before setup").await?;
        self.complete(provider).await?;
        self.leave_claude(provider, machine, true).await?;
        if readiness::supported(provider) {
            let setup = self.record.setup.get_or_insert_default();
            setup.before_settings = false;
            setup.needs_settings = true;
            record::save(provider, machine, &self.record)?;
        }
        let uses = setup::Uses::of(&self.config, self.sign_in.as_ref(), self.sign_ins.as_ref());
        self.note_access(provider, machine, &uses.all)?;
        self.giving(provider, machine)?;
        let config = &self.config;
        let install = install::ensure(provider, machine, config.bcode.as_deref());
        let install = timing::of("Bcode", install);
        let settings = setup::send(provider, machine, config, &self.share, self.claude());
        let settings = timing::of("settings", settings);
        if provider.info.existing {
            // One that cannot have Bcode is left as it is.
            install.await?;
            settings.await?;
        } else {
            let (installed, given) = join(install, settings).await;
            installed.and(given)?;
        }
        let access = async {
            let access = setup::settle_access(provider, machine, config, &uses).await;
            // What it should no longer have goes whether or not the broker answers.
            if access.is_err() && !uses.all.is_empty() {
                return access.map(Ok);
            }
            setup::finish(provider, machine, config).await?;
            Ok(access)
        };
        let access = timing::of("access", Box::pin(access)).await?;
        if access.is_ok() {
            self.record.brokered = Some(uses.all);
            self.record.access = Access::Settled;
        }
        let brought = self.bring(provider, machine, true).await;
        Box::pin(credentials::given(provider, machine, &mut self.record)).await;
        self.note_none(false);
        // From now on that computer tells what was there before.
        self.record.noted_there = provider.info.existing.then_some(true);
        if let Some(setup) = &mut self.record.setup {
            setup.needs_settings = access.is_err() || brought.is_err();
        }
        record::save(provider, machine, &self.record)?;
        access.and(brought)
    }

    /// Where nobody noted settings that stay with the machine, note that it has none, now that it has
    /// what this command sends. What only this command was given must not go away without a word
    /// later, so the machine stays without a note then, unless the user `agreed` to lose settings.
    fn note_none(&mut self, agreed: bool) {
        if self.record.layer.is_none() && (agreed || self.given.is_empty()) {
            self.record.layer = Some(String::new());
        }
    }

    /// Note which credentials a machine is about to get.
    fn giving(&mut self, provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
        let (github, sign_in) = (self.share.github.as_ref(), self.sign_in.as_ref());
        credentials::giving(provider, machine, &mut self.record, github, sign_in)
    }

    /// Send what may have changed, without setting the machine up from the start. Returns whether
    /// everything was sent, which is so unless something was changed there and is not to be replaced.
    async fn send(
        mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        agreed: &Agreed,
        used: Used,
    ) -> Result<bool, String> {
        self.may_replace()?;
        self.complete(provider).await?;
        self.leave_claude(provider, machine, true).await?;
        let shares = self.shares(provider, machine);
        self.giving(provider, machine)?;
        let whole = !shares || self.share.send(provider, machine, agreed).await?;
        if whole {
            self.note_none(*agreed != Agreed::nothing());
        } else {
            // They differ until they are sent, so that this is told again.
            self.record.sent = None;
        }
        if let Some((sign_in, any)) = self.claude() {
            claude::apply_over(provider, machine, sign_in, any).await?;
        }
        if shares {
            setup::use_new_settings(provider, machine).await?;
        }
        let access = self.settle_access(provider, machine, used).await;
        let brought = self.bring(provider, machine, false).await;
        Box::pin(credentials::given(provider, machine, &mut self.record)).await;
        if self.record.access == Access::Unfinished {
            self.record.sent = None;
        }
        record::save(provider, machine, &self.record)?;
        access.and(brought)?;
        let github = Slot::Github.kind();
        let has_github = (self.record.holds.get(github)).is_none_or(|holds| !holds.is_empty());
        if !whole && used == Used::ByNobody && self.share.github.is_none() && has_github {
            return Err(
                "it may still have a sign-in to GitHub, as files with it were changed there"
                    .to_owned(),
            );
        }
        Ok(whole)
    }
}

/// Whether somebody may work on a machine while it is brought up to date.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Used {
    Perhaps,
    /// Work comes there afterwards, and only if that went well.
    ByNobody,
}

/// What a question says is done when a machine is set up.
const SET_UP: (&str, &str) = ("Set up", "sent");

/// Whether the user allowed copies of this computer's sign-in to GitHub after they had refused one for
/// this machine.
fn may_copy_github_now(record: &Record) -> bool {
    let name = Slot::Github.kind();
    record.no_copy.contains(name) && consent::allowed().is_ok_and(|all| all.contains(name))
}

/// Whether agents were never used from here on this computer, which the user already had.
fn is_first_use(provider: &Provider<'_>, machine: &Machine) -> bool {
    provider.info.existing && !record::is_known(&provider.info.provider_id, &machine.id)
}

/// Set up a computer that the user already had and that agents were never used on from here, as
/// `setup` does. Returns whether that was so.
async fn first_use(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<bool, String> {
    let (id, name) = (&provider.info.provider_id, &machine.name);
    if !is_first_use(provider, machine) {
        return Ok(false);
    }
    eprintln!(
        "{name}: setting up Bcode there, as this is its first use from here. It goes to \
         ~/.local/lib/bcode and ~/.config/bcode, and what agents do to ~/.local/state/bcode. \
         `bcode machine clear {id}/{name}` takes that away again"
    );
    let set_up = async {
        let record = record::load_or_new(id, machine);
        let wares = Wares::read_new(settings, provider, record, Some(machine), false).await?;
        wares.agree(provider, machine, SET_UP, false).await?;
        Box::pin(wares.set_up(provider, machine)).await
    };
    set_up.await.map_err(|error| {
        format!("{name} was not set up: {error}\nTry again with `bcode machine setup {id}/{name}`.")
    })?;
    Ok(true)
}

/// Bring a running machine up to date before it is used, by an agent of `harness` if one was chosen.
/// Whatever goes wrong with that is shown, and the machine is used as it is.
async fn refresh(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    name: &str,
    harness: Option<&str>,
) -> Result<(), String> {
    let (provider, machine) = find(providers, name).await?;
    let machine = provider.usable(machine.clone()).unwrap_or(machine);
    Box::pin(refresh_one(client, settings, provider, &machine, harness)).await;
    Ok(())
}

pub(crate) async fn refresh_one(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    harnesses: impl IntoIterator<Item = &str>,
) {
    let harnesses = harnesses.into_iter().map(str::to_owned).collect();
    let used = Used::Perhaps;
    let done = bring_up_to_date(client, settings, provider, machine, harnesses, used).await;
    if let Err(error) = done {
        eprintln!("{} was not brought up to date: {error}", machine.name);
    }
}

/// The same for a machine that nobody uses, before other work goes there. It also gets access to what
/// it uses of the broker since.
///
/// # Errors
/// When it is not up to date, so that it may have a sign-in that is not for that work.
pub(crate) async fn refresh_unused(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    harnesses: impl IntoIterator<Item = &str>,
) -> Result<(), String> {
    let harnesses = harnesses.into_iter().map(str::to_owned).collect();
    let used = Used::ByNobody;
    let done = bring_up_to_date(client, settings, provider, machine, harnesses, used).await;
    done.map_err(|error| format!("{} was not brought up to date: {error}", machine.name))
}

async fn bring_up_to_date(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    harnesses: BTreeSet<String>,
    used: Used,
) -> Result<(), String> {
    setup_complete(provider, machine)?;
    if used == Used::ByNobody {
        readiness::check(provider, machine, "before reuse").await?;
    }
    let name = &machine.name;
    let _used = rest::using(&provider.info.provider_id, &machine.id, name).await;
    let Some(mut record) = record::load(&provider.info.provider_id, machine) else {
        return Ok(());
    };
    if machine.state != MachineState::Running {
        return Ok(());
    }
    // It may have been given more time by other means.
    if (record.work.as_ref())
        .is_some_and(|work| machine.stops_at.is_some_and(|ends| ends > work.ends))
    {
        keep_work(client, settings, provider, machine).await;
    }
    if let Err(error) = Box::pin(credentials::catch_up(provider, machine, &mut record)).await {
        let error = format!("it may still have an old credential: {error}");
        if used == Used::ByNobody {
            return Err(error);
        }
        eprintln!("{name}: {error}");
    }
    if record.sent.is_none() {
        eprintln!("{name}: the previous transfer is unconfirmed and a token may be stale");
    }
    // One that may have a copy now, after the user had said no, gets it with everything else.
    let sent = (record.sent.clone()).filter(|_| !may_copy_github_now(&record));
    let mut wares = Wares::read(settings, provider, record, Some(machine), false).await?;
    wares.harnesses = harnesses;
    if wares.record.sent == sent {
        if let Some(text) = kept_briefly(name, &wares.record) {
            eprintln!("{text}");
        }
        return Box::pin(wares.bring_alone(provider, machine, used)).await;
    }
    eprintln!("{name}: sending what changed in your settings");
    let nothing = Agreed::nothing();
    if Box::pin(wares.send(provider, machine, &nothing, used)).await? {
        tell_kept(provider, machine);
    }
    Ok(())
}

/// What was changed on a machine, and sending the settings again would replace, by its path.
pub(crate) async fn replaced_by_sync(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: Machine,
    as_given: bool,
) -> Result<Vec<String>, String> {
    let machine = provider.usable(rest::awaited(provider, machine).await?)?;
    let mut record = record::load_or_new(&provider.info.provider_id, &machine);
    if as_given {
        keep_given(settings, provider, &mut record, false)?;
    }
    let mut wares = Wares::look(settings, provider, record, Some(&machine), false).await?;
    wares.share.may_drop_settings |= as_given;
    wares.replaced(provider, &machine, false).await
}

/// What the user agreed to before a `sync`, which then asks nothing.
fn agreed_before(yes: bool, agreed: bool) -> Result<Option<Agreed>, String> {
    if agreed {
        return Agreed::read().map(Some);
    }
    Ok(yes.then_some(Agreed::All))
}

/// Send the settings again, after a question where something was changed that they replace.
/// `as_given` replaces those that stay with a machine by what only this command was given.
async fn sync(
    providers: &Providers<'_>,
    settings: &Settings,
    which: &Which,
    as_given: bool,
    before: Option<Agreed>,
) -> Result<(), String> {
    let mut chosen = choose(providers, which)
        .await
        .found()?
        .in_state(which, &[MachineState::Running])
        .await;
    // Prepared machines have no record. They stay signed out.
    chosen.machines.retain(
        |One {
             provider,
             machine,
             named,
         }| { *named || record::load(&provider.info.provider_id, machine).is_some() },
    );
    // What is replaced on each machine, which the user agreed to.
    let mut agreed = BTreeMap::new();
    if before.is_none() {
        let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
        for one in &chosen.machines {
            let look = replaced_by_sync(settings, one.provider, one.machine.clone(), as_given);
            looks.push(Box::pin(look));
        }
        let looks = at_once(LOOKS_AT_ONCE, looks).await;
        let mut lost = Vec::new();
        for (one, paths) in chosen.machines.iter().zip(looks) {
            // Sending fails for the same reason, and otherwise replaces nothing.
            let paths = paths.unwrap_or_default();
            let lines = ending::replaced(&paths);
            lost.push(Lost::of(one.machine.name.clone(), &lines));
            agreed.insert(one.key(), Agreed::Only(paths.into_iter().collect()));
        }
        ending::agree_to(("Send your settings to", "sent"), &lost, false)?;
    }
    let (agreed, before) = (&agreed, &before);
    chosen
        .each(|provider, machine| {
            Box::pin(async move {
                let key = (provider.info.provider_id.clone(), machine.id.clone());
                let (_used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
                let mut record =
                    record::load(&provider.info.provider_id, &machine).unwrap_or_default();
                if as_given {
                    keep_given(settings, provider, &mut record, false)?;
                }
                let mut wares =
                    Wares::read(settings, provider, record, Some(&machine), false).await?;
                wares.share.may_drop_settings |= as_given;
                let own = share::setting_names(wares.record.layer.as_deref().unwrap_or_default());
                let nothing = Agreed::nothing();
                let agreed = before.as_ref().or_else(|| agreed.get(&key));
                let agreed = agreed.unwrap_or(&nothing);
                if wares
                    .send(provider, &machine, agreed, Used::Perhaps)
                    .await?
                {
                    Ok(kept(&machine.name, &own, as_given))
                } else {
                    Err("it has not got everything".to_owned())
                }
            })
        })
        .await
}

/// What to say of a machine that has the current settings and keeps its `own`.
fn kept(name: &str, own: &[String], as_given: bool) -> String {
    let mut text = "has your current settings".to_owned();
    if !own.is_empty() {
        let own = printable(&own.join(", "));
        let _ = write!(text, ", and keeps those of its own: {own}");
        if !as_given {
            let _ = write!(
                text,
                ". `bcode machine sync {name} --as-given` replaces those by what it is given"
            );
        }
    }
    text
}

/// That a machine keeps settings of its own, when it does, where nothing was sent to it.
fn kept_briefly(name: &str, record: &Record) -> Option<String> {
    let own = share::setting_names(record.layer.as_deref()?).len();
    let settings = if own == 1 { "setting" } else { "settings" };
    (own > 0).then(|| {
        format!("{name} keeps {own} {settings} of its own; `bcode machine sync {name}` names them")
    })
}

/// The same as [`kept`] for a machine that was just sent the settings, when it keeps any of its own.
fn still_kept(provider: &Provider<'_>, machine: &Machine) -> Option<String> {
    let layer = record::load(&provider.info.provider_id, machine)?.layer?;
    let own = share::setting_names(&layer);
    (!own.is_empty()).then(|| kept(&machine.name, &own, false))
}

fn tell_kept(provider: &Provider<'_>, machine: &Machine) {
    if let Some(text) = still_kept(provider, machine) {
        eprintln!("{}: {text}", machine.name);
    }
}

/// Read the token only for machines that may use it. One without the usual sign-ins gets a sign-in only
/// when one was chosen for it.
pub(crate) fn claude_sign_in(
    choice: Option<ClaudeSignIn>,
    config: &MachinesConfig,
) -> Result<Option<SignIn>, String> {
    let choice = choice.or(config.claude);
    if !config.signs_in() && choice.is_none() {
        return Ok(None);
    }
    let token = match choice {
        None | Some(ClaudeSignIn::Subscription) => match claude::saved_token()? {
            // It could only not be deleted yet.
            Some(token) if credentials::has_ended(&token)? => None,
            token => token,
        },
        Some(ClaudeSignIn::Broker | ClaudeSignIn::None) => None,
    };
    let broker = config
        .broker
        .as_ref()
        .is_some_and(|broker| broker.claude.is_some());
    claude::choose(choice, token, broker)
}

/// The layers of a profile and those named beside it.
fn wanted_layers(
    settings: &Settings,
    profile: Option<&str>,
    with: Vec<String>,
) -> Result<(Vec<String>, Vec<Layer>), String> {
    let mut wanted = settings.profile_layers(profile);
    wanted.extend(with);
    let layers = layers::resolve(&settings.layers, &wanted)?;
    Ok((wanted, layers))
}

async fn apply(
    providers: &Providers<'_>,
    settings: &Settings,
    arguments: Apply,
) -> Result<(), String> {
    let Apply {
        which,
        profile,
        with,
        again,
    } = arguments;
    // Without a name, the usual profile is not meant.
    let profile = match profile {
        Some(profile) => settings.profile(Some(&profile))?,
        None => None,
    };
    let (_, layers) = wanted_layers(settings, profile.as_deref(), with)?;
    let layers = &layers;
    choose(providers, &which)
        .await
        .found()?
        .in_state(&which, &[MachineState::Running])
        .await
        .each(|provider, machine| {
            Box::pin(async move {
                let (_used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
                readiness::check(provider, &machine, "before applying layers").await?;
                layers::apply(provider, &machine, layers, runs(again)).await?;
                applied(provider, &machine, layers)?;
                Ok("has the layers".to_owned())
            })
        })
        .await
}

const fn runs(again: bool) -> layers::Run {
    if again {
        layers::Run::All
    } else {
        layers::Run::Missing
    }
}

/// What preparing a machine asks of its provider. Fails when it cannot do all of that: otherwise
/// it would show after an hour of work that a machine cannot be turned off.
fn preparing(
    owner: &Provider<'_>,
    known: Option<&Machine>,
    lifetime_seconds: u64,
) -> Result<Vec<Ability>, String> {
    let first = match known {
        Some(machine) if is_ready(owner, machine) => None,
        Some(machine) if machine.state == MachineState::Running => Some(Ability::Extend),
        Some(_) => Some(Ability::Start),
        None => Some(Ability::Create),
    };
    let mut does = Vec::from_iter(first);
    for ability in &does {
        owner.able(*ability, Some(lifetime_seconds))?;
    }
    // One that keeps nothing is deleted in the end.
    if owner.info.disposable {
        return Ok(does);
    }
    match owner.able(Ability::Stop, None) {
        Ok(()) => does.push(Ability::Stop),
        // It falls asleep once it is left alone.
        Err(_) if owner.lets_sleep() => {}
        Err(reason) => return Err(reason),
    }
    Ok(does)
}

/// Whether a machine can be used without a new time limit: where machines sleep, using one is enough
/// to wake it and to keep it awake.
fn is_ready(owner: &Provider<'_>, machine: &Machine) -> bool {
    owner.lets_sleep() && owner.usable(machine.clone()).is_ok()
}

/// The machine to prepare, once it runs for so long.
async fn turned_on(
    owner: &Provider<'_>,
    machine: Machine,
    lifetime_seconds: u64,
    yes: bool,
) -> Result<Machine, String> {
    if is_ready(owner, &machine) {
        return Ok(machine);
    }
    let machine = if machine.state == MachineState::Running {
        owner.extend(&machine.id, lifetime_seconds).await?
    } else {
        let machine = stopped(owner, machine).await?;
        turn_on(owner, &machine, lifetime_seconds, yes).await?
    };
    wait(owner, machine).await
}

/// Make a machine to prepare. Limits count it, but do not stop it.
async fn make_to_prepare(
    providers: &Providers<'_>,
    settings: &Settings,
    profile: Option<&str>,
    owner: &Provider<'_>,
    name: &str,
    config: &MachinesConfig,
    lifetime_seconds: u64,
) -> Result<Machine, String> {
    look_back(providers).await;
    let id = &owner.info.provider_id;
    let hours = placement::limits::hours(lifetime_seconds);
    let origin = origin().await;
    let repository = origin.as_deref().and_then(placement::repository);
    let (usual, _) = settings.usual_place(profile, repository.as_deref());
    let mut target = Target::of_provider(id);
    // The limits of the target that new machines there are made at count it too.
    let targets = usual.iter();
    let mut targets = targets.flat_map(|name| settings.placement.targets_of(name));
    if let Some((name, its)) = targets.find(|(_, target)| target.provider == *id) {
        name.clone_into(&mut target.name);
        target.is_configured = true;
        target.settings = its.clone();
    }
    target.hours = Some(hours);
    target.settings.project.clone_from(&config.project);
    let size = config.size.clone().map(placement::config::Sizes::One);
    target.settings.size = size.unwrap_or_default();
    let chosen = placement::decide::Chosen::Typed;
    let mut search = Search {
        config: &settings.placement,
        places: Places {
            targets: vec![target],
            is_ordered: true,
            group: None,
            chosen,
            provider: Some(id.clone()),
            is_elsewhere: false,
        },
        question: Question {
            need: Need {
                hours,
                ..Need::default()
            },
            repository,
            now: now(),
            chosen,
            ..Question::default()
        },
        profile: profile.map(str::to_owned),
        is_unnamed: false,
        told: BTreeMap::new(),
        starts: Starts::here(),
        order: Order::new(false),
    };
    search
        .ask(providers, &[Ability::Create], origin.as_deref())
        .await;
    let (mut decision, mut held) = loop {
        let (decision, held) =
            search.reserve(None, |ledger| given_name(ledger, name, search.question.now))?;
        if let Some(held) = held {
            break (decision, held);
        }
        if !(search.ask_again(providers, &decision, origin.as_deref())).await {
            return Err(decision.nothing());
        }
    };
    let candidate = decision.ranked.swap_remove(0);
    eprintln!("{name} on {}", held.start.why);
    for warning in &candidate.warnings {
        eprintln!("{name}: that is against a rule: {warning}");
    }
    let request = MachineCreateRequest {
        name: name.to_owned(),
        copy_of: None,
        address: None,
        size: config.size.clone(),
        project: candidate.project,
        origin,
        lifetime_seconds,
    };
    let made = async {
        // Another command may have made it since the name was checked.
        unused(owner, name).await?;
        let machine = wait(owner, held.make(owner, request, None).await?).await?;
        note_end(&search.starts, id, &machine);
        Ok(machine)
    };
    let made: Result<Machine, Failure> = made.await;
    held.finish()?;
    made.map_err(|failure| failure.about(name))
}

/// The name that the user gave, unless something else is made of it.
fn given_name(ledger: &Ledger, name: &str, now: u64) -> Result<String, String> {
    ledger.is_unused(name, now)?;
    if let Some(told) = ledger.may_turn_up(name, now) {
        eprintln!("{told}");
    }
    Ok(name.to_owned())
}

/// Limits count a machine until the end that its service tells, which has the last word.
fn note_end(starts: &Starts, provider: &str, machine: &Machine) {
    if let Some(stops) = machine.stops_at
        && let Err(error) = starts.runs(provider, &machine.id, now(), stops)
    {
        eprintln!("{}: limits do not know when it ends: {error}", machine.name);
    }
}

/// Find out what commands left behind that ended halfway, and name what stays unclear, before
/// another machine is made.
async fn look_back(providers: &Providers<'_>) {
    let starts = Starts::here();
    starts.settle(providers, false).await;
    for (name, note) in starts.notes() {
        eprintln!("{name}: {}", printable_lines(&note));
    }
    for start in starts.unclear(now()) {
        eprintln!(
            "{0}: {1} was asked for it, and nobody knows whether it was made. {2}",
            start.name,
            start.commitment.provider,
            printable_lines(&queue::what_then(&start))
        );
    }
}

async fn layers_report(
    client: &BcodeClient,
    settings: &Settings,
    before: Option<u64>,
) -> Result<(), String> {
    let store = stores::choose(client, settings.store.as_deref())
        .await?
        .ok_or("layers-report needs a store")?;
    let report = Packs::report(store, before).await?;
    println!("{}", printable_lines(&report));
    Ok(())
}

async fn prepare(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    arguments: Prepare,
) -> Result<(), String> {
    let Prepare {
        composition,
        name: called,
        profile,
        with,
        again,
        provider,
        hours,
        yes,
    } = arguments;
    let on = Named::new(&called);
    let name = on.name.to_owned();
    check_name(&name)?;
    let provider = on.provider.map(str::to_owned).or(provider);
    let profile = settings.profile(profile.as_deref())?;
    let (_, layers) = wanted_layers(settings, profile.as_deref(), with)?;
    let usual = settings.unplaced(profile.as_deref())?;
    let named = provider.as_deref().or(usual.provider.as_deref());
    let known = match look_up(providers, &called, Purpose::Use).await? {
        Looked::Found(owner, machine) => Some((owner, machine)),
        Looked::Missing(_) => None,
    };
    let owner = match &known {
        Some((owner, _)) if owner.info.existing => {
            return Err(format!("{name} is your own computer, which is not copied"));
        }
        Some((owner, _)) => *owner,
        None => {
            let owner = providers::choose(providers, named, false).await?;
            unused(owner, &name).await?;
            owner
        }
    };
    let mut packs = packs_to_prepare(client, settings, owner, &layers).await?;
    if packs.is_none() && (composition.generation.is_some() || composition.force_layers) {
        return Err(
            "publishing layers needs a store, kept paths and pinned repositories".to_owned(),
        );
    }
    let record = Record {
        profile,
        ..Record::default()
    };
    let mut wares = Wares::read_to_prepare(settings, owner, record, provider.is_some()).await?;
    let lifetime_seconds = lifetime(hours.or(wares.config.hours))?;
    let does = preparing(owner, known.as_ref().map(|it| &it.1), lifetime_seconds)?;
    ending::agree_told(&does, ("Prepare", "prepared"), &[(owner, &name)], yes)?;
    let is_new = known.is_none();
    let machine = if let Some((_, machine)) = known {
        turned_on(owner, machine, lifetime_seconds, yes).await?
    } else {
        let (profile, config) = (wares.record.profile.as_deref(), &wares.config);
        make_to_prepare(
            providers,
            settings,
            profile,
            owner,
            &name,
            config,
            lifetime_seconds,
        )
        .await?
    };
    let result = Box::pin(async {
        if !is_new {
            wares
                .agree(owner, &machine, ("Prepare", "sent"), yes)
                .await?;
        }
        // While it is signed in it is no machine to copy, so it gets no record that keeps it so.
        record::forget(&owner.info.provider_id, &machine.id)?;
        build_layers(
            owner,
            &machine,
            &mut wares,
            &layers,
            again,
            packs.as_mut().map(|packs| (packs, &composition)),
        )
        .await
    })
    .await;
    if let Err(error) = result {
        if packs.is_some()
            && let Err(stop) = finish(owner, &machine).await
        {
            return Err(format!("{error}\nCould not shut down {name}: {stop}"));
        }
        return Err(error);
    }
    finish(owner, &machine).await?;
    println!("{name}");
    Ok(())
}

async fn build_layers(
    owner: &Provider<'_>,
    machine: &Machine,
    wares: &mut Wares,
    layers: &[Layer],
    again: bool,
    separate: Option<(&mut Packs<'_>, &Composition)>,
) -> Result<(), String> {
    let name = &machine.name;
    let installed = install::ensure(owner, machine, wares.config.bcode.as_deref()).await;
    if let Err(error) = &installed {
        eprintln!("{name} has no Bcode yet, unless a layer brings it: {error}");
    }
    let mut result = if let Some((separate, composition)) = separate {
        Box::pin(prepare_layers(
            owner,
            machine,
            wares,
            separate,
            layers,
            composition.generation.unwrap_or_default(),
            composition.force_layers,
        ))
        .await
    } else {
        Box::pin(async {
            wares.send_to_prepare(owner, machine).await?;
            layers::apply(owner, machine, layers, runs(again)).await
        })
        .await
    };
    if result.is_ok() && installed.is_err() {
        result = install::ensure(owner, machine, wares.config.bcode.as_deref()).await;
    }
    end_preparation(owner, machine, &wares.config, result).await
}

async fn end_preparation(
    owner: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
    result: Result<(), String>,
) -> Result<(), String> {
    let name = &machine.name;
    // Even a failed setup may already have sent credentials.
    let signed_out = match setup::sign_out(owner, machine, config).await {
        Ok(()) => there::none_is_in(owner, machine).await,
        failed @ Err(_) => failed,
    };
    if let Err(error) = signed_out {
        let warning = format!("{name} may still be signed in, so do not copy it: {error}");
        return Err(match result {
            Ok(()) => warning,
            Err(build) => format!("{build}\n{warning}"),
        });
    }
    if let Err(error) = result {
        // It may be the reason that the machine is gone.
        let state = owner.get(&machine.id).await.map_or_else(
            |_| String::new(),
            |machine| format!("It is {}. ", status(&machine)),
        );
        return Err(format!(
            "{name} is not ready to copy: {error}\n{state}Continue with the same command."
        ));
    }
    Ok(())
}

/// Keep publication outside the interval where setup credentials are on the machine.
/// The caller also signs out on any error, including partial setup or a failed build.
async fn prepare_layers(
    owner: &Provider<'_>,
    machine: &Machine,
    wares: &mut Wares,
    packs: &mut Packs<'_>,
    layers: &[Layer],
    generation: u64,
    force: bool,
) -> Result<(), String> {
    packs
        .begin_layers(owner, machine, layers, generation, force)
        .await?;
    for layer in layers {
        // The catalog alone cannot tell us what dependencies are actually on this builder.
        // `reusable` checks the disk stamp and runs any always hook on a hit.
        if packs.reusable(owner, machine, layer).await? {
            continue;
        }
        Box::pin(wares.send_to_prepare(owner, machine)).await?;
        layers::apply(
            owner,
            machine,
            std::slice::from_ref(layer),
            layers::Run::All,
        )
        .await?;
        setup::sign_out(owner, machine, &wares.config).await?;
        there::ready_to_publish(owner, machine)
            .await
            .map_err(|error| format!("cannot publish {}: {error}", layer.name))?;
        packs.publish_layer(owner, machine, layer).await?;
    }
    Ok(())
}

/// A copyable builder can still run from source when its layers cannot be published.
async fn packs_to_prepare<'a>(
    client: &'a BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    layers: &[Layer],
) -> Result<Option<Packs<'a>>, String> {
    if !layers.is_empty()
        && layers.iter().all(|layer| {
            layer.is_packed() && (!layer.has_repository() || layer.revision().is_some())
        })
        && let Some(store) = stores::choose(client, settings.store.as_deref()).await?
    {
        return Ok(Some(Packs::load(store, layers)));
    }
    if provider.info.no_copies || provider.info.disposable {
        return Err(format!(
            "{} machines cannot be copied, so preparing one needs a store and layers that say what \
             they keep",
            provider.info.display_name
        ));
    }
    Ok(None)
}

/// Turn off a builder, deleting one that cannot keep its disk.
async fn finish(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    if provider.info.disposable {
        return provider.delete(&machine.id).await;
    }
    provider.channels.end(&machine.id);
    if provider.offered().can(Ability::Stop) {
        provider.stop(&machine.id).await?;
        stopped(provider, provider.get(&machine.id).await?).await?;
    }
    Ok(())
}

/// Unpacking only saves time, so the machine is used without it when it fails.
async fn unpack(packs: &Packs<'_>, provider: &Provider<'_>, machine: &Machine) {
    match packs.unpack(provider, machine).await {
        Ok(false) if !packs.made_on(&provider.info.provider_id) => {
            eprintln!(
                "{}: no compatible layers from other providers; building from source",
                machine.name
            );
        }
        Ok(_) => {}
        Err(error) => eprintln!("{}: its layers run from the start: {error}", machine.name),
    }
}

/// The command that adds the layers.
fn apply_command(name: &str, layers: &[String]) -> String {
    let mut command = format!("bcode machine apply {name}");
    for layer in layers {
        let _ = write!(command, " --with {layer}");
    }
    command
}

/// A search for a place, and what the new machine is copied from.
struct Sought<'s> {
    search: Search<'s>,
    snapshot: Option<String>,
    /// The machine to copy.
    source: Option<String>,
    /// Nothing usual is copied.
    without_copy: bool,
}

/// What a new machine is to be like, and who says so.
#[derive(Clone, Copy)]
struct Fresher<'f> {
    fresh: &'f Fresh,
    is_agents: bool,
    /// Nobody is there who could mean to go past a limit.
    is_alone: bool,
}

/// What a new machine has to have, also for its layers.
fn needed(
    settings: &Settings,
    fresh: &Fresh,
    profile: Option<&str>,
    repository: Option<&str>,
    hours: f64,
) -> Result<Need, String> {
    let need = placement::need(settings, &fresh.need.read()?, profile, repository, hours);
    let (_, layers) = wanted_layers(settings, profile, fresh.with.clone())?;
    match layers::needed_architecture(&layers)? {
        Some((layer, architecture)) => need.with_layer(layer, architecture),
        None => Ok(need),
    }
}

fn apply_target_defaults(
    places: &mut placement::Places,
    settings: &Settings,
    profile: Option<&str>,
    fresh: &Fresh,
) -> Result<(), String> {
    for target in &mut places.targets {
        let id = &target.settings.provider;
        let its = settings.placed(profile, id, false, places.is_elsewhere)?;
        let hours = fresh.hours.or(its.hours).unwrap_or(DEFAULT_HOURS);
        lifetime(Some(hours))?;
        target.hours = Some(hours);
        if let (Some(size), true) = (its.size, target.settings.size.list().is_empty()) {
            target.settings.size = placement::config::Sizes::One(size);
        }
        let project = fresh
            .project
            .clone()
            .or_else(|| target.settings.project.clone());
        target.settings.project = project.or(its.project);
    }
    Ok(())
}

/// Find out where a new machine with this profile may be made. A copy has to be made where the
/// original is.
async fn seek<'s>(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &'s Settings,
    asked: Fresher<'_>,
    profile: Option<&str>,
    origin: Option<&str>,
    packs: Option<&Packs<'_>>,
) -> Result<Sought<'s>, String> {
    let config = &settings.placement;
    let (fresh, is_agents) = (asked.fresh, asked.is_agents);
    let named = fresh.provider.as_ref().or(fresh.at_provider.as_ref());
    let (snapshot, provider) =
        from_snapshot(providers, fresh.snapshot.clone(), named.cloned()).await?;
    let repository = origin.and_then(placement::repository);
    let usual_place = settings.usual_place(profile, repository.as_deref());
    let leads_to = settings.providers_of(&usual_place);
    let provider = match (&fresh.copy_of, provider) {
        // A copy is made where its source is, whatever is usual for its profile.
        (Some(source), None) => Some(find(providers, source).await?.0.info.provider_id.clone()),
        (_, provider) => provider,
    };
    let is_there = (provider.as_deref()).is_some_and(|owner| leads_to.contains(owner));
    // The panel names one, and a snapshot is only at its own. What is configured there goes on to
    // hold.
    let is_open = fresh.on.is_none() && fresh.target.is_none() && !is_there;
    let its = if is_open { &provider } else { &fresh.provider };
    let wish = Wish {
        on: fresh.on.clone(),
        target: fresh.target.clone(),
        provider: its.clone(),
        obeys: is_agents || asked.is_alone,
    };
    let mut places = placement::places(providers, config, &wish, usual_place).await?;
    if let (Some(name), Some(owner)) = (&snapshot, &provider) {
        (places.keep_only(owner)).map_err(|error| format!("the snapshot {name}: {error}"))?;
    }
    if let Some(at) = &fresh.at_provider {
        places.keep_only(at)?;
    }
    let usual = settings.unplaced(profile)?;
    // A compatible build can come from any provider. Do not constrain placement to
    // the profile's copy source before probing the new machine's platform.
    let named = places.provider.as_deref();
    let without_copy = fresh.plain || snapshot.is_some() || packs.is_some();
    let mut source = match (&fresh.copy_of, &usual.copy_of) {
        (Some(source), _) => Some(source.clone()),
        (None, Some(source)) if !without_copy => usual_source(providers, source, named).await?,
        _ => None,
    };
    if let Some(name) = source.clone() {
        let (owner, _) = find(providers, &name).await?;
        match places.keep_only(&owner.info.provider_id) {
            Err(error) if fresh.copy_of.is_some() => return Err(format!("{name}: {error}")),
            // The usual one is not for machines elsewhere.
            Err(_) => source = None,
            Ok(()) => {}
        }
    }
    apply_target_defaults(&mut places, settings, profile, fresh)?;
    let hours = fresh.hours.or(usual.hours).unwrap_or(DEFAULT_HOURS);
    let need = needed(settings, fresh, profile, repository.as_deref(), hours)?;
    let starts = Starts::here().read().starts;
    let question = Question {
        need: Need {
            earlier: Earlier::of(&starts, repository.as_deref(), profile),
            ..need
        },
        repository,
        now: now(),
        urgent: fresh.urgent && !is_agents,
        chosen: places.chosen,
        moves_on: false,
        size: fresh.size.clone(),
    };
    let mut search = Search {
        config,
        places,
        question,
        profile: profile.map(str::to_owned),
        is_unnamed: false,
        told: BTreeMap::new(),
        starts: Starts::here(),
        order: Order::new(fresh.urgent && !is_agents),
    };
    let does = making(source.is_some(), snapshot.is_some());
    search.ask(providers, &does, origin).await;
    if search.may_end() && usual.auto_continue != Some(false) && usual.save_work != Some(false) {
        let store = stores::choose(client, settings.store.as_deref()).await;
        search.question.moves_on = matches!(store, Ok(Some(_)));
    }
    Ok(Sought {
        search,
        snapshot,
        source,
        without_copy,
    })
}

/// Say where a new machine would be made.
async fn show_place(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    arguments: Place,
) -> Result<(), String> {
    let Place { why, fresh } = arguments;
    let origin = origin().await;
    let profile = profile_for(
        providers,
        settings,
        fresh.profile.as_deref(),
        fresh.copy_of.as_deref(),
    )
    .await?;
    let (_, layers) = wanted_layers(settings, profile.as_deref(), fresh.with.clone())?;
    let packs = packed(client, settings, &layers, None).await;
    let origin = origin.as_deref();
    let profile = profile.as_deref();
    let packs = packs.as_ref();
    let asked = Fresher {
        fresh: &fresh,
        is_agents: placement::is_agent(),
        is_alone: false,
    };
    let sought = seek(client, providers, settings, asked, profile, origin, packs).await?;
    let search = sought.search;
    let decision = search.decide(&search.starts.read());
    let new = Create {
        fresh,
        may_reuse: true,
        ..Create::default()
    };
    let again = if why && again::is_wanted(settings, &new, profile) {
        let answers = crate::find::asked(providers).await;
        let project = search.question.repository.as_deref();
        let mut again = Again::new(&answers, profile, project);
        Some(again.told(&search, &new.fresh).await)
    } else {
        None
    };
    if let Some(first) = decision.ranked.first() {
        println!("{}", show::line(first, &decision.why));
    }
    if why {
        println!(
            "\n{}",
            show::table(&decision, &search.question.need).trim_end()
        );
        if let Some(again) = again {
            println!("\n{}", printable_lines(&again));
        }
    }
    if decision.ranked.is_empty() {
        return Err(decision.nothing());
    }
    Ok(())
}

/// Give up starts that stay unclear. Returns whether there were any.
fn release(name: &str) -> Result<bool, String> {
    if Starts::here().release(name)? == 0 {
        return Ok(false);
    }
    println!(
        "{name}: limits no longer count it. There may be a machine: look at `bcode machine list`, \
         and delete it there if so."
    );
    if Starts::here().waiting(name).is_some() {
        println!("It is tried again now. `bcode machine queue cancel {name}` gives it up instead.");
    }
    Ok(true)
}

/// Have limits no longer count a machine that was made, unless its provider still lists it. Returns
/// what to tell.
async fn stop_counting(providers: &Providers<'_>, name: &str) -> Result<String, String> {
    let starts = Starts::here();
    let made = starts.made(name, now());
    let on: BTreeSet<_> = (made.iter())
        .map(|start| (&*start.commitment.provider, &*start.name))
        .collect();
    if on.len() > 1 {
        let each: Vec<_> = on.iter().map(|(id, name)| format!("{id}/{name}")).collect();
        return Err(format!(
            "limits count machines called {name} on several providers; name one of {}",
            each.join(", ")
        ));
    }
    let Some((id, called)) = on.first() else {
        return Err(format!(
            "no start called {name} is unclear or counts for limits"
        ));
    };
    // One that cannot tell is why there is this command.
    let list = async { providers.named(id).await?.machines().await };
    let list = tokio::time::timeout(providers::LIST_LIMIT, list).await;
    let list = list.unwrap_or_else(|_| Err("it did not answer in time".to_owned()));
    let (machines, problem) = match list {
        Ok(list) => (list.machines, list.problems.into_iter().next()),
        Err(error) => (Vec::new(), Some(error)),
    };
    let is_there = |start: &&Start| {
        let mut ids = machines.iter().map(|machine| &*machine.id);
        ids.any(|id| start.machine.as_deref() == Some(id))
    };
    let (there, gone): (Vec<_>, Vec<_>) = made.iter().partition(is_there);
    if gone.is_empty() && !there.is_empty() {
        return Err(format!(
            "{called} is still there on {id}, so limits count it. `bcode machine delete \
             {id}/{called}` deletes it."
        ));
    }
    for start in gone {
        starts.give_up(start, now())?;
    }
    let told = format!("{called} on {id}: limits no longer count it.");
    Ok(match problem {
        Some(problem) => format!(
            "{told} {id} could not tell whether it is gone: {problem}\nIf it is still there, it \
             costs money, and counts again once it is listed."
        ),
        None => told,
    })
}

/// What the store has for the layers of a new machine. It only saves time, so machines are made
/// without it when it cannot be used.
async fn packed<'a>(
    client: &'a BcodeClient,
    settings: &Settings,
    layers: &[Layer],
    before: Option<u64>,
) -> Option<Packs<'a>> {
    if !layers.iter().any(Layer::is_packed) {
        return None;
    }
    let store = match stores::choose(client, settings.store.as_deref()).await {
        Ok(store) => store?,
        Err(error) => {
            eprintln!("starting without packed layers: {error}");
            return None;
        }
    };
    let mut packs = Packs::load(store, layers);
    packs.enable_composition().await;
    if let Some(before) = before {
        packs.before(before);
    }
    (!packs.is_empty()).then_some(packs)
}

pub(crate) async fn create(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    mut arguments: Create,
) -> Result<u8, String> {
    if arguments.origin.is_none() {
        arguments.origin = origin().await;
    }
    let file = arguments.task_file.clone();
    let task = the_task(arguments.task.take(), file.as_deref())?;
    arguments.task.clone_from(&task);
    let took_over = arguments.layer.is_some();
    let made = Box::pin(make(client, providers, settings, arguments)).await?;
    let Outcome::Made(mut made) = made else {
        return Ok(WAITS);
    };
    made.keep(client, settings).await;
    // They came from the machine whose work goes on here, and not from this command.
    if took_over {
        tell_kept(made.provider, &made.machine);
    }
    println!("{}", made.machine.name);
    if let Some(task) = task {
        let chosen = AgentConfig::default();
        made.give(settings, chosen, &task, file.as_deref()).await?;
    } else {
        there::offer_beside(made.provider, &made.machine).await;
    }
    made.finish().map(|()| 0)
}

/// The name of the snapshot to create a machine from, and the provider, which is that of the
/// snapshot.
async fn from_snapshot(
    providers: &Providers<'_>,
    snapshot: Option<String>,
    chosen: Option<String>,
) -> Result<(Option<String>, Option<String>), String> {
    let Some(name) = snapshot else {
        return Ok((None, chosen));
    };
    let (owner, snapshot) = care::snapshot(providers, &name).await?;
    let owner = owner.info.provider_id.clone();
    if snapshot.state != SnapshotState::Ready {
        return Err(format!("the snapshot {name} is not ready"));
    }
    if chosen.is_some_and(|chosen| chosen != owner) {
        return Err(format!("the snapshot {name} is one of {owner}"));
    }
    Ok((Some(snapshot.name), Some(owner)))
}

/// The identity of the machine to copy, if any, once its disk is complete.
async fn to_copy(
    providers: &Providers<'_>,
    provider: &Provider<'_>,
    source: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(source) = source else {
        return Ok(None);
    };
    let (_, machine) = find(providers, source).await?;
    // Until it has stopped, a copy would have its disk as it was some time before.
    Ok(Some(stopped(provider, machine).await?.id))
}

/// What making a machine asks of its provider.
fn making(copy: bool, snapshot: bool) -> Vec<Ability> {
    let from = [
        (copy, Ability::Copy),
        (snapshot, Ability::Snapshots),
        (true, Ability::Create),
    ];
    from.into_iter()
        .filter_map(|(does, ability)| does.then_some(ability))
        .collect()
}

/// Fail when the provider would refuse a machine like the one that was recorded, on which the work
/// of that one is to go on. Then that one must not be deleted for it.
pub(crate) async fn able_to_replace(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    provider: &Provider<'_>,
    record: &Record,
) -> Result<(), String> {
    let provider_id = &*provider.info.provider_id;
    let profile = settings.profile(record.profile.as_deref())?;
    let config = settings.placed(profile.as_deref(), provider_id, false, true)?;
    let seconds = lifetime(record.hours.or(config.hours))?;
    provider.able(Ability::Create, Some(seconds))?;
    let Err(refused) = provider.able(Ability::Copy, None) else {
        return Ok(());
    };
    let Some(source) = config.copy_of.filter(|_| !record.plain) else {
        return Ok(());
    };
    // It is only copied where nothing is packed for it.
    let (_, layers) = wanted_layers(settings, profile.as_deref(), record.with.clone())?;
    let packs = packed(client, settings, &layers, None).await;
    let copies =
        packs.is_none() && (usual_source(providers, &source, Some(provider_id)).await?).is_some();
    if copies { Err(refused) } else { Ok(()) }
}

/// The profile for a new machine: the named one, else that of the machine it copies, which may have
/// none. The usual one without a source, or when this computer did not set that up as a machine, as
/// with a prepared one.
async fn profile_for(
    providers: &Providers<'_>,
    settings: &Settings,
    named: Option<&str>,
    copy_of: Option<&str>,
) -> Result<Option<String>, String> {
    let (None, Some(source)) = (named, copy_of) else {
        return settings.profile(named);
    };
    let (owner, machine) = find(providers, source).await?;
    match record::load(&owner.info.provider_id, &machine) {
        Some(Record { profile: None, .. }) => Ok(None),
        Some(Record { profile, .. }) => settings.profile(profile.as_deref()).map_err(|error| {
            format!("{error}, as which {source} was created; choose one with --profile")
        }),
        None => settings.profile(None),
    }
}

/// How long a place may take to start a machine before the next one is tried, unless it is
/// configured, in minutes.
const START_WITHIN: f64 = 10.0;

/// What a new machine is made of, wherever that is.
struct Plan<'p, 's> {
    client: &'p BcodeClient,
    settings: &'s Settings,
    arguments: Create,
    profile: Option<String>,
    wanted: Vec<String>,
    layers: Vec<Layer>,
    packs: Option<Packs<'p>>,
    sought: Sought<'s>,
    /// The work that goes on there.
    moves: Option<Moves>,
    /// Nobody is there who could answer or read.
    is_alone: bool,
}

/// A machine that is ready for its task.
struct Made<'b, 'a> {
    provider: &'b Provider<'a>,
    machine: Machine,
    /// No other task takes it until this is dropped.
    #[allow(dead_code)] // It is held.
    claim: Option<Claim>,
    /// It was used before.
    is_again: bool,
    /// It is still to save its work from now on.
    keeps: bool,
    /// Its start, until nothing is left to do.
    held: Option<Held>,
}

impl Made<'_, '_> {
    /// Nothing is left to do for its start, whether or not all went well: the user was told.
    fn finish(&mut self) -> Result<(), String> {
        self.held.take().map_or(Ok(()), |mut held| held.finish())
    }

    /// Have it save its work from now on, if it is new and should.
    async fn keep(&mut self, client: &BcodeClient, settings: &Settings) {
        if std::mem::take(&mut self.keeps) {
            let keep = keep_work(client, settings, self.provider, &self.machine);
            timing::of("saving", keep).await;
        }
    }

    /// Bring the project there, while it learns to save its work. Returns the agent for the task alone,
    /// with the directory to begin in unless another one is configured.
    async fn bring(
        &mut self,
        client: &BcodeClient,
        settings: &Settings,
        here: &Here,
        chosen: AgentConfig,
    ) -> Result<AgentConfig, String> {
        let keeps = std::mem::take(&mut self.keeps);
        let keep = async {
            if keeps {
                let keep = keep_work(client, settings, self.provider, &self.machine);
                timing::of("saving", keep).await;
            }
        };
        join(Box::pin(self.bring_project(settings, here, chosen)), keep)
            .await
            .0
    }

    async fn bring_project(
        &self,
        settings: &Settings,
        here: &Here,
        chosen: AgentConfig,
    ) -> Result<AgentConfig, String> {
        let (provider, machine) = (self.provider, &self.machine);
        let (record, config) = settings_of(settings, provider, machine)?;
        let agent = agent_for_task(config, record, chosen.clone());
        let directory = if agent.directory.is_some() {
            agent.directory
        } else {
            let bring = async {
                if self.is_again {
                    here.bring_afresh(provider, machine).await
                } else {
                    here.bring(provider, machine).await
                }
            };
            let brought = timing::of("project", bring).await;
            brought.map_err(|error| {
                format!(
                    "{} is ready, but the project is not there: {error}",
                    machine.name
                )
            })?
        };
        // A new machine has the rest of it in its record.
        Ok(AgentConfig {
            directory,
            ..if self.is_again {
                chosen
            } else {
                AgentConfig::default()
            }
        })
    }

    /// Note that the task is about to be given, unless the user gave the start up.
    async fn gives(&mut self) -> Result<(), String> {
        if let Some(held) = &mut self.held
            && let Err(error) = held.gives()
        {
            if held.is_cancelled() {
                held.clear_up(Some(self.provider)).await?;
            }
            return Err(format!("{}: {error}", self.machine.name));
        }
        Ok(())
    }

    /// Offer what an agent has to be signed in with there. Whoever ends this command meanwhile wants no
    /// agent to begin, so that nothing is left for the background before that is asked.
    async fn sign_in(&mut self, agent: &AgentConfig, file: Option<&Path>) -> Result<(), String> {
        self.gives().await?;
        if let Some(held) = &mut self.held {
            held.start.note = Some(format!(
                "its command ended before the task was given, so no agent has the task. Give it with `{}`",
                task_command(&self.machine.name, agent.harness(), file)
            ));
            held.finish()?;
        }
        let ready = sign_in_before(self.provider, &self.machine, agent, file).await;
        // The user is there, and is told what became of it.
        if let Some(held) = &mut self.held {
            held.start.note = None;
            held.save()?;
        }
        ready
    }

    /// Have an agent there begin with the task, which is sent once whatever happens.
    async fn give(
        &mut self,
        settings: &Settings,
        agent: AgentConfig,
        task: &str,
        file: Option<&Path>,
    ) -> Result<(), String> {
        if self.provider.has_to_offer(&self.machine.id) {
            self.sign_in(&agent, file).await?;
        }
        self.gives().await?;
        let given = start_task(settings, self.provider, &self.machine, agent, task, file).await;
        self.finish()?;
        given.map(drop).map_err(|error| error.text)
    }
}

/// What became of a start.
enum Outcome<'b, 'a> {
    Made(Box<Made<'b, 'a>>),
    /// It waits in the queue, and the user was told.
    Waits,
}

/// The exit status of a command whose start waits.
const WAITS: u8 = 4;

/// Have a machine that is ready: one that is there already where that will do, else a new one where
/// there is a place, which is set up. Without a place, it waits.
async fn make<'a, 'b>(
    client: &BcodeClient,
    providers: &'b Providers<'a>,
    settings: &Settings,
    mut arguments: Create,
) -> Result<Outcome<'b, 'a>, String> {
    arguments.by.is_agent = placement::is_agent();
    let mut held = None;
    let made = Box::pin(start_with(
        client, providers, settings, arguments, &mut held, None,
    ))
    .await;
    if made.is_err()
        && let Some(mut held) = held
    {
        // The user is told why.
        held.finish()?;
    }
    made
}

/// The same, for the start in `held` if that waited already. In the background there is `decided`,
/// which is told once a place is reserved. What an error leaves is in `held`.
async fn start_with<'a, 'b>(
    client: &BcodeClient,
    providers: &'b Providers<'a>,
    settings: &Settings,
    arguments: Create,
    held: &mut Option<Held>,
    mut decided: Option<oneshot::Sender<()>>,
) -> Result<Outcome<'b, 'a>, String> {
    let is_alone = decided.is_some();
    let stays = arguments.wait && !is_alone;
    if held.is_none() {
        let urgent = arguments.fresh.urgent && !arguments.by.is_agent;
        queue::let_others_begin(settings, &Order::new(urgent)).await;
    }
    let mut arguments = Some(arguments);
    while let Some(asked) = arguments.take() {
        let moves = held.as_ref().and_then(|held| held.start.moves.clone());
        // Which machines there are is for a name that is free, and for those that are idle.
        let is_unnamed = asked.name.is_none();
        let there = async {
            let ask = timing::of("machines", crate::find::asked(providers));
            Ok(if is_unnamed { Some(ask.await) } else { None })
        };
        let plan = plan(client, providers, settings, asked, moves, is_alone);
        let (mut plan, there) = Box::pin(try_join(plan, there)).await?;
        if let Some(made) = Box::pin(plan.begin(providers, there, held, &mut decided)).await? {
            return Ok(Outcome::Made(Box::new(made)));
        }
        if stays && let Some(held) = held {
            queue::wait_for_turn(settings, held).await?;
            arguments = Some(plan.arguments);
        }
    }
    Ok(Outcome::Waits)
}

/// Wait for a machine that was just made, and delete it when it did not start within `limit`.
async fn started_within(
    provider: &Provider<'_>,
    machine: Machine,
    limit: Option<Duration>,
) -> Result<Machine, Failure> {
    let (id, called) = (machine.id.clone(), machine.name.clone());
    if let Some(machine) = wait_within(provider, machine, limit).await? {
        return Ok(machine);
    }
    let minutes = limit.map_or(0, |limit| limit.as_secs() / 60);
    if let Err(error) = provider.delete(&id).await {
        let provider_id = &*provider.info.provider_id;
        return Err(Failure::Other(format!(
            "{called} did not start within {minutes} minutes and could not be deleted: \
             {error}\nIt is still there and costs money. Delete it with `bcode machine \
             delete {provider_id}/{called}`."
        )));
    }
    Err(Failure::Refused(format!(
        "it did not start within {minutes} minutes and is deleted"
    )))
}

/// Find out all that a new machine is made of, and where it may be.
async fn plan<'p, 's>(
    client: &'p BcodeClient,
    providers: &Providers<'_>,
    settings: &'s Settings,
    mut arguments: Create,
    moves: Option<Moves>,
    is_alone: bool,
) -> Result<Plan<'p, 's>, String> {
    for path in std::mem::take(&mut arguments.fresh.instructions) {
        arguments.told.push(given_text(&path)?);
    }
    if let Some(name) = &arguments.name {
        check_name(name)?;
    }
    if !is_alone {
        timing::of("earlier starts", Box::pin(look_back(providers))).await;
    }
    // A profile copy could introduce newer layers even when the catalog is empty.
    if arguments.restore.layers_before.is_some() {
        arguments.fresh.plain = true;
    }
    let fresh = &arguments.fresh;
    let profile = profile_for(
        providers,
        settings,
        fresh.profile.as_deref(),
        fresh.copy_of.as_deref(),
    )
    .await?;
    let (wanted, layers) = wanted_layers(settings, profile.as_deref(), fresh.with.clone())?;
    let packs = if fresh.copy_of.is_some() || fresh.snapshot.is_some() || arguments.no_setup {
        None
    } else {
        timing::of(
            "packs",
            packed(client, settings, &layers, arguments.restore.layers_before),
        )
        .await
    };
    let origin = arguments.origin.as_deref();
    let its = profile.as_deref();
    let packed = packs.as_ref();
    let asked = Fresher {
        fresh,
        // Nobody typed it when work moves on by itself, so that it obeys the rules.
        is_agents: arguments.by.is_agent || moves.is_some(),
        is_alone,
    };
    let sought = seek(client, providers, settings, asked, its, origin, packed);
    let mut sought = timing::of("places", sought).await?;
    sought.search.is_unnamed =
        (moves.as_ref()).map_or_else(|| arguments.name.is_none(), |moves| moves.is_unnamed);
    Ok(Plan {
        client,
        settings,
        arguments,
        profile,
        wanted,
        layers,
        packs,
        sought,
        moves,
        is_alone,
    })
}

/// Tell whoever waits for it that a place is reserved.
fn tell(decided: &mut Option<oneshot::Sender<()>>) {
    if let Some(decided) = decided.take() {
        // Nobody may wait for it any more.
        let _ = decided.send(());
    }
}

/// Asks about copies, unless the control panel has the screen.
fn ask_unless_quiet(
    provider: &Provider<'_>,
) -> impl FnOnce(&[consent::Copy], &str) -> consent::Word + use<> {
    let is_quiet = provider.channels.are_quiet();
    move |copies, machine| {
        if is_quiet {
            consent::Word::Nobody
        } else {
            consent::ask(copies, machine)
        }
    }
}

/// The names of all machines that this computer knows of.
fn names(answers: Answers<'_, '_>) -> BTreeSet<String> {
    let machines = answers
        .machines
        .into_iter()
        .map(|(_, machine)| machine.name);
    machines.chain(record::names()).collect()
}

impl Plan<'_, '_> {
    /// Have a machine that is ready, unless there is no place and the start waits, which is in `held`
    /// then.
    async fn begin<'a, 'b>(
        &mut self,
        providers: &'b Providers<'a>,
        there: Option<Answers<'b, 'a>>,
        held: &mut Option<Held>,
        decided: &mut Option<oneshot::Sender<()>>,
    ) -> Result<Option<Made<'b, 'a>>, String> {
        if let Some(waited) = held.as_ref() {
            self.sought.search.order = waited.start.order();
        }
        let reuses = again::is_wanted(self.settings, &self.arguments, self.profile.as_deref());
        let (taken, mut again) = if let Some(answers) = there {
            let project = self.sought.search.question.repository.as_deref();
            let again = reuses.then(|| Again::new(&answers, self.profile.as_deref(), project));
            (names(answers), again)
        } else {
            (BTreeSet::new(), None)
        };
        loop {
            // The place before may have taken its time.
            self.sought.search.question.now = now();
            if let Some(again) = &mut again
                && let Some(mut made) =
                    Box::pin(timing::of("idle ones", self.use_again(again))).await?
            {
                tell(decided);
                made.held = held.take();
                return Ok(Some(made));
            }
            let mut decision = self.reserve(held, &taken)?;
            let Some(chosen) = (held.as_mut()).filter(|held| held.start.state == State::Chosen)
            else {
                let origin = self.arguments.origin.as_deref();
                let search = &mut self.sought.search;
                if search.ask_again(providers, &decision, origin).await
                    || self.goes_past(&decision, held.is_some())?
                {
                    continue;
                }
                self.wait(&decision, held, &taken)?;
                return Ok(None);
            };
            tell(decided);
            let has_others = decision.ranked.len() > 1;
            let candidate = decision.ranked.swap_remove(0);
            let name = chosen.start.name.clone();
            if let Some(most) = &self.arguments.most
                && !is_covered(most, &costs(&candidate.size))
            {
                return Err(format!(
                    "{} costs more now than what you agreed to",
                    candidate.target.name
                ));
            }
            match &self.moves {
                Some(moves) => eprintln!(
                    "{} moves on from {} to {}",
                    moves.name, moves.provider, chosen.start.why
                ),
                None => eprintln!("{name} on {}", chosen.start.why),
            }
            for warning in &candidate.warnings {
                eprintln!("{name}: that is against a rule: {warning}");
            }
            let made = self.make_on(providers, &candidate, chosen, has_others);
            let (why, was_full) = match Box::pin(made).await {
                Ok((provider, machine)) => {
                    // Another task that begins now must not take it for one that is idle.
                    let claim = record::claim(&provider.info.provider_id, &machine.id);
                    return Ok(Some(Made {
                        provider,
                        machine,
                        claim,
                        is_again: false,
                        keeps: !self.arguments.no_setup,
                        held: held.take(),
                    }));
                }
                Err(Failure::Refused(why)) if has_others => (why, false),
                Err(Failure::Full(why)) => (why, true),
                Err(failure) => return Err(failure.about(&name)),
            };
            if has_others {
                eprintln!("{name}: {why}. Trying the next place");
            }
            if chosen.start.waits.is_some() {
                chosen.wait_again()?;
            } else {
                chosen.finish()?;
                *held = None;
            }
            let target = &candidate.target.name;
            self.sought.search.refuse(target, why, was_full);
        }
    }

    /// The name of the new machine: the one that was given, else one that is free.
    fn name(&self, ledger: &Ledger, taken: &BTreeSet<String>) -> Result<String, String> {
        let now = self.sought.search.question.now;
        if let Some(name) = &self.arguments.name {
            return given_name(ledger, name, now);
        }
        let of_starts = |name: &str| {
            let mut starts = ledger.starts.iter();
            starts.any(|start| start.name == name && start.has_name(now))
        };
        let is_taken = |name: &str| taken.contains(name) || of_starts(name);
        Ok(free_name(self.arguments.origin.as_deref(), is_taken))
    }

    /// What the user typed of the place, for the machine that this one's work moves on to.
    fn typed(&self) -> Typed {
        let (fresh, places) = (&self.arguments.fresh, &self.sought.search.places);
        let mut typed = Typed {
            size: fresh.size.clone(),
            project: fresh.project.clone(),
            need: fresh.need.clone(),
            ..Typed::default()
        };
        let named = [
            &fresh.on,
            &fresh.target,
            &fresh.provider,
            &fresh.at_provider,
        ];
        if named.iter().all(|name| name.is_none()) {
            return typed;
        }
        let only = places.targets.first().filter(|only| only.is_configured);
        if fresh.at_provider.is_none() {
            let target = only.map(|only| only.name.clone());
            typed.target = places.group.clone().or(target);
        }
        if typed.target.is_none() {
            let its = places.targets.first().map(|only| &only.settings.provider);
            typed.provider = fresh.at_provider.as_ref().or(its).cloned();
        }
        typed
    }

    /// Decide, and reserve the first place if there is one.
    fn reserve(
        &self,
        held: &mut Option<Held>,
        taken: &BTreeSet<String>,
    ) -> Result<Decision, String> {
        let search = &self.sought.search;
        if let Some(waited) = held {
            return search.reserve_for(waited);
        }
        let wanted = Some(Box::new(self.arguments.clone()));
        let (decision, new) = search.reserve(wanted, |ledger| self.name(ledger, taken))?;
        *held = new;
        Ok(decision)
    }

    /// Whether to go past a limit, as nothing else is left. One that waited is not asked about again.
    ///
    /// # Errors
    /// When the user wants neither that nor to wait, with what is in the way.
    fn goes_past(&mut self, decision: &Decision, waited: bool) -> Result<bool, String> {
        let search = &mut self.sought.search;
        let is_typed = search.question.chosen == decide::Chosen::Typed;
        if std::mem::take(&mut self.arguments.by.insists)
            && !self.arguments.by.is_agent
            && !is_typed
        {
            search.insist_on_any();
            return Ok(true);
        }
        let mut limited = decision.removed.iter();
        let limited = limited.find(|one| matches!(one.reason.kind, Kind::Limit { .. }));
        let asks = self.settings.placement.when_full == WhenFull::Ask
            && !(self.arguments.by.is_agent || self.is_alone || waited)
            && std::io::stdin().is_terminal();
        let Some(limited) = limited.filter(|_| asks) else {
            return Ok(false);
        };
        let nothing = decision.nothing();
        let question = format!(
            "{}\nMake it on {} all the same?",
            printable_lines(&nothing),
            printable(&limited.target.name)
        );
        if ending::confirm(&question)? {
            search.insist(&limited.target);
            return Ok(true);
        }
        let may_wait = !decision.waits_for().is_empty();
        if may_wait && ending::confirm("Wait until there is a place?")? {
            return Ok(false);
        }
        Err(nothing)
    }

    /// Have the start wait, as there is no place now.
    ///
    /// # Errors
    /// When waiting would not help, or is not wanted, with what is in the way.
    fn wait(
        &self,
        decision: &Decision,
        held: &mut Option<Held>,
        taken: &BTreeSet<String>,
    ) -> Result<(), String> {
        let (search, asked) = (&self.sought.search, &self.arguments);
        let at = decision.waits_for();
        let fails = self.settings.placement.when_full == WhenFull::Fail && !asked.wait;
        if at.is_empty() || held.is_none() && (fails || asked.by.never_waits) {
            return Err(decision.nothing());
        }
        let has_own_settings = !config::overrides().is_empty();
        if has_own_settings && !asked.wait && held.is_none() {
            return Err(format!(
                "{}\nIt does not wait in the background, which does not know the settings that only \
                 this command was given. `--wait` waits here.",
                decision.nothing()
            ));
        }
        let changed = placement::told::settings_changed();
        if let Some(waited) = held {
            let waits = waited.start.waits.get_or_insert_default();
            waits.go_on(at, None, changed, now());
            return waited.save();
        }
        let mut waits = Waits {
            urgent: search.question.urgent,
            is_attended: asked.wait,
            ..Waits::default()
        };
        waits.go_on(at, None, changed, now());
        let wanted = Box::new(asked.clone());
        let new = search.wait(wanted, waits, |ledger| self.name(ledger, taken))?;
        eprintln!("{}", printable_lines(&queue::told(&new.start)));
        *held = Some(new);
        Ok(())
    }

    /// Take a machine that is there already, if one comes before a new one.
    async fn use_again<'b, 'a>(
        &self,
        again: &mut Again<'b, 'a>,
    ) -> Result<Option<Made<'b, 'a>>, String> {
        let (search, fresh) = (&self.sought.search, &self.arguments.fresh);
        let Some(taken) = again.take(self.client, self.settings, search, fresh).await else {
            again.tell_unpushed();
            return Ok(None);
        };
        rest::stay_on(taken.provider, &taken.machine, fresh.idle.stay_on)?;
        Ok(Some(Made {
            provider: taken.provider,
            machine: taken.machine,
            claim: Some(taken.claim),
            is_again: true,
            keeps: false,
            held: None,
        }))
    }

    /// Refuse a name that the user typed and that is taken.
    async fn name_is_free(
        &self,
        providers: &Providers<'_>,
        provider: &Provider<'_>,
    ) -> Result<(), String> {
        match (&self.arguments.name, &self.sought.search.places.provider) {
            (None, _) => Ok(()),
            (Some(name), Some(_)) => unused(provider, name).await,
            (Some(name), None) => unused_anywhere(providers, name).await,
        }
    }

    /// What stays with the machine of what was said for it. `usual_hours` are those of the settings.
    fn noted(&self, candidate: &Candidate, usual_hours: Option<f64>) -> Record {
        let (fresh, target) = (&self.arguments.fresh, &candidate.target);
        Record {
            profile: self.profile.clone(),
            claude: fresh.claude,
            with: fresh.with.clone(),
            instructions: self.arguments.told.clone(),
            layer: self.arguments.layer.clone(),
            agent: fresh.agent.clone(),
            ways: fresh.sign_in.iter().cloned().collect(),
            harnesses: self.arguments.harnesses.clone(),
            may_copy: self.arguments.may_copy.clone(),
            plain: fresh.plain || self.sought.snapshot.is_some(),
            hours: fresh.hours.or(usual_hours),
            stays_on: fresh.idle.stay_on == Some(true),
            project: target.settings.project.clone(),
            target: target.is_configured.then(|| target.name.clone()),
            typed: Some(self.typed()),
            origin: self.arguments.origin.clone(),
            ..Record::default()
        }
    }

    /// Make the machine at one place. With `has_others`, another one is tried when it does not start.
    async fn make_on<'a, 'b>(
        &self,
        providers: &'b Providers<'a>,
        candidate: &Candidate,
        held: &mut Held,
        has_others: bool,
    ) -> Result<(&'b Provider<'a>, Machine), Failure> {
        let (settings, fresh) = (self.settings, &self.arguments.fresh);
        let target = &candidate.target;
        let provider = providers.named(&target.settings.provider).await?;
        let provider_id = &*provider.info.provider_id;
        let name = held.start.name.clone();
        let is_elsewhere = self.sought.search.places.is_elsewhere;
        let profile = self.profile.as_deref();
        let placed = settings.placed(profile, provider_id, false, is_elsewhere)?;
        // The provider's own settings may name another machine to copy.
        let source = match (&fresh.copy_of, &placed.copy_of) {
            (None, Some(source)) if !self.sought.without_copy => {
                usual_source(providers, source, Some(provider_id)).await?
            }
            _ => self.sought.source.clone(),
        };
        let record = self.noted(candidate, placed.hours);
        // A missing credential shows before there is a machine.
        let wares = Box::pin(async {
            if self.arguments.no_setup {
                if source.is_some() || self.sought.snapshot.is_some() {
                    held::may_stay_as_copied(provider)?;
                }
                return Ok(None);
            }
            let wares = Wares::read_new(settings, provider, record, None, is_elsewhere);
            wares.await.map(Some)
        });
        let is_free = timing::of("name", self.name_is_free(providers, provider));
        let ((), wares) = try_join(is_free, timing::of("credentials", wares)).await?;
        let packs = self.packs.as_ref().filter(|_| source.is_none());
        held.start.set_up = Some(SetUp {
            record: wares.as_ref().map(|wares| wares.record.clone()),
            is_elsewhere,
            unpacks: packs.is_some(),
        });
        let does = making(source.is_some(), self.sought.snapshot.is_some());
        let asked = [(provider, &*name)];
        ending::agree_told(&does, ("Create", "created"), &asked, fresh.yes)?;
        if !fresh.yes {
            crate::limit::offer(providers, provider).await;
        }
        let request = MachineCreateRequest {
            name,
            copy_of: to_copy(providers, provider, source.as_deref()).await?,
            address: None,
            size: candidate.size_to_ask_for(fresh.size.as_deref()),
            project: candidate.project.clone(),
            origin: self.arguments.origin.clone(),
            lifetime_seconds: lifetime(Some(candidate.hours))?,
        };
        let snapshot = self.sought.snapshot.clone();
        let made = held.make(provider, request, snapshot);
        let machine = timing::of("create", made).await?;
        // A copied disk can already contain an old token while the provider is starting.
        // Save the intended settings before waiting, without claiming that they arrived.
        if let Some(wares) = &wares
            && !record::is_known(provider_id, &machine.id)
        {
            record::save(provider, &machine, &wares.pending())?;
        }
        if machine.name != held.start.name {
            eprintln!("{}: it is called {} there", held.start.name, machine.name);
        }
        let limit = target.settings.start_within;
        let limit = limit.or_else(|| (has_others && !target.is_configured).then_some(START_WITHIN));
        let limit = limit.map(|minutes| Duration::from_secs_f64(minutes * 60.0));
        let called = machine.name.clone();
        let machine = timing::of("start", started_within(provider, machine, limit)).await?;
        tell_new(provider, &machine);
        note_end(&self.sought.search.starts, provider_id, &machine);
        // Before anything that would clone it again.
        if wares.is_some() {
            begin::link_projects(provider, &machine).await;
        }
        if held.is_cancelled() {
            held.clear_up(Some(provider)).await?;
            return Err(Failure::Other(format!("{called}: {CANCELLED}")));
        }
        if let Some(wares) = wares {
            Box::pin(equip(
                provider,
                &machine,
                wares,
                &self.layers,
                &self.wanted,
                packs,
            ))
            .await?;
        } else if let Some(packs) = packs {
            unpack(packs, provider, &machine).await;
        }
        Ok((provider, machine))
    }
}

/// Tell what the provider says of a new machine, and when that does not end by itself.
fn tell_new(provider: &Provider<'_>, machine: &Machine) {
    if let Some(detail) = &machine.detail {
        eprintln!("{}: {}", machine.name, printable(detail));
    }
    if let Some(limit) = endless(provider, machine) {
        eprintln!("{}: {limit}", machine.name);
    }
}

/// What the provider says about how long its machines last, for one that does not end by itself.
fn endless(provider: &Provider<'_>, machine: &Machine) -> Option<String> {
    if machine.stops_at.is_some() {
        return None;
    }
    let told = provider.offered().told(Ability::Create)?;
    told.limit.as_deref().map(printable)
}

/// The task that was given as text or in a file, if any.
fn the_task(text: Option<String>, file: Option<&Path>) -> Result<Option<String>, String> {
    let task = match file {
        Some(file) => Some(given_text(file)?),
        None => text,
    };
    if task.as_ref().is_some_and(|task| task.trim().is_empty()) {
        return Err("the task is empty".to_owned());
    }
    Ok(task)
}

/// Whether the words name a machine, and what they say is to be done. How many there are decides,
/// and never what they say or which machines exist.
fn whom(words: Vec<String>, has_file: bool) -> Result<(Option<String>, Option<String>), String> {
    let mut words = words.into_iter();
    match (words.next(), words.next(), has_file) {
        (Some(_), Some(_), true) => Err("the task is in the file, so name only the machine".into()),
        (Some(machine), Some(task), false) => Ok((Some(machine), Some(task))),
        (machine, None, true) => Ok((machine, None)),
        (Some(task), None, false) if !task.trim().contains(char::is_whitespace) => Err(format!(
            "“{task}” is one word. For a machine, name the task too: `bcode machine task {task} \
             \"TASK\"`. A task of one word is given with `--file -`"
        )),
        (task, _, _) => Ok((None, task)),
    }
}

/// The machine that is there already, if the words or `--on` mean one.
async fn there_already(
    providers: &Providers<'_>,
    settings: &Settings,
    name: Option<String>,
    fresh: &Fresh,
) -> Result<Option<String>, String> {
    let name = match (name, &fresh.on) {
        (Some(_), Some(_)) => {
            return Err("a machine is named already, so `--on` is too much".into());
        }
        (Some(name), None) => name,
        (None, None) => return Ok(None),
        (None, Some(on)) => {
            match placement::meaning_of(providers, &settings.placement, on).await? {
                Meaning::Machine => on.clone(),
                Meaning::Unknown => match look_up(providers, on, Purpose::Use).await? {
                    Looked::Found(..) => on.clone(),
                    Looked::Missing(_) => {
                        return Err(format!(
                            "nothing is called {on}: no machine, target, group or provider"
                        ));
                    }
                },
                Meaning::Target | Meaning::Group | Meaning::Provider => return Ok(None),
            }
        }
    };
    // It can get another size, which only has to be named.
    let rest = Fresh {
        size: None,
        yes: false,
        ..fresh.clone()
    };
    if !rest.is_empty() || fresh.yes && fresh.size.is_none() {
        return Err(format!(
            "{name} is there already, and some of these options are for a new machine"
        ));
    }
    Ok(Some(name))
}

pub(crate) async fn give_task(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    arguments: Task,
) -> Result<u8, String> {
    let Task {
        words,
        file,
        wait,
        fresh,
    } = arguments;
    let (name, text) = whom(words, file.is_some())?;
    let is_named = name.is_some();
    let task = the_task(text, file.as_deref())?.ok_or("there is no task")?;
    let Some(name) = there_already(providers, settings, name, &fresh).await? else {
        let new = Create {
            fresh,
            task: Some(task.clone()),
            task_file: file.clone(),
            wait,
            ..Create::default()
        };
        let begun = Box::pin(begin(client, providers, settings, new)).await?;
        let Some(Beginning { mut made, agent }) = begun else {
            return Ok(WAITS);
        };
        let given = made.give(settings, agent, &task, file.as_deref());
        return given.await.map(|()| 0);
    };
    let (provider, machine) = find(providers, &name).await.map_err(|error| {
        if is_named && file.is_none() {
            format!("{error}\nFor a new machine, put the whole task into quotes.")
        } else {
            error
        }
    })?;
    rest::start_if_stopping(provider, &machine).await?;
    let how = resize::How::typed(fresh.yes);
    let size = fresh.size.as_deref();
    let sized = resize::before_use(client, settings, provider, machine, size, how);
    let machine = Box::pin(sized).await?;
    let reached_for = For::Agent;
    let (_used, machine) = rest::keep_running(provider, &machine, reached_for).await?;
    readiness::handoff(provider, &machine, "before task sign-in").await?;
    if !Box::pin(first_use(settings, provider, &machine)).await? {
        refresh(client, providers, settings, &name, fresh.agent.harness()).await?;
    }
    sign_in_before(provider, &machine, &fresh.agent, file.as_deref()).await?;
    start_task(
        settings,
        provider,
        &machine,
        fresh.agent,
        &task,
        file.as_deref(),
    )
    .await
    .map(|_| 0)
    .map_err(|error| error.text)
}

/// A machine with the project that the user is in.
struct Beginning<'b, 'a> {
    made: Made<'b, 'a>,
    /// What was chosen for this task alone, with the directory to begin in unless another one is
    /// configured.
    agent: AgentConfig,
}

/// Have a machine for the project that the user is in, unless that waits.
async fn begin<'a, 'b>(
    client: &BcodeClient,
    providers: &'b Providers<'a>,
    settings: &Settings,
    new: Create,
) -> Result<Option<Beginning<'b, 'a>>, String> {
    let here = timing::of("project here", Here::read(Path::new("."))).await;
    let chosen = new.fresh.agent.clone();
    let new = Create {
        may_reuse: true,
        origin: here.origin.clone(),
        here: Some(here.clone()),
        ..new
    };
    let made = Box::pin(make(client, providers, settings, new)).await?;
    let Outcome::Made(mut made) = made else {
        return Ok(None);
    };
    match made.bring(client, settings, &here, chosen).await {
        Ok(agent) => Ok(Some(Beginning { made: *made, agent })),
        Err(error) => {
            made.finish()?;
            Err(error)
        }
    }
}

/// Open Bcode on a machine that is there, or on a new one.
async fn open_on(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    arguments: Open,
) -> Result<(), String> {
    let Open {
        name,
        at,
        mut session,
        fresh,
    } = arguments;
    let mut name = name;
    if session.is_none()
        && let Some(word) = &name
        && let Some((on, letters)) = with_session(providers, word).await
    {
        if at.is_some() {
            return Err("a session has its own directory, so name only one of them".to_owned());
        }
        session = Some(letters.to_owned());
        name = Some(on.to_owned());
    }
    if let Some(name) = there_already(providers, settings, name, &fresh).await? {
        // Its settings are sent before it is shown, and it has to run for that.
        let (provider, machine) = find(providers, &name).await?;
        provider.gives_terminals()?;
        rest::start_if_stopping(provider, &machine).await?;
        let how = resize::How::typed(fresh.yes);
        let size = fresh.size.as_deref();
        let sized = resize::before_use(client, settings, provider, machine, size, how);
        let machine = Box::pin(sized).await?;
        let is_new = if is_first_use(provider, &machine) {
            // Its state in a list may be an older one.
            let (_used, machine) = rest::keep_running(provider, &machine, For::Agent).await?;
            Box::pin(first_use(settings, provider, &machine)).await?
        } else {
            false
        };
        if !is_new {
            refresh(client, providers, settings, &name, fresh.agent.harness()).await?;
        }
        there::offer_beside(provider, &machine).await;
        return open(providers, &name, at, session).await;
    }
    let new = Create {
        fresh,
        // It is wanted here.
        wait: true,
        ..Create::default()
    };
    let begun = Box::pin(begin(client, providers, settings, new)).await?;
    let mut begun = begun.ok_or("there is no machine yet")?;
    begun.made.finish()?;
    let (provider, machine) = (begun.made.provider, &begun.made.machine);
    let name = format!("{}/{}", provider.info.provider_id, machine.name);
    there::offer_beside(provider, machine).await;
    timing::tell();
    // It is claimed for as long as it is open.
    open(providers, &name, at.or(begun.agent.directory), None).await
}

/// Why an agent does not have its task.
struct Untaken {
    /// No agent has it, so that it may be given again.
    is_certain: bool,
    text: String,
}

impl From<String> for Untaken {
    fn from(text: String) -> Self {
        Self {
            is_certain: true,
            text,
        }
    }
}

/// Offer what an agent has to be signed in with on the machine itself, before it gets a task.
///
/// # Errors
/// When that failed. Then no agent gets the task, which could only fail too.
async fn sign_in_before(
    provider: &Provider<'_>,
    machine: &Machine,
    chosen: &AgentConfig,
    file: Option<&Path>,
) -> Result<(), String> {
    let offered = there::offer(provider, machine).await;
    offered.map_err(|error| {
        // A machine that is new knows its agent.
        format!(
            "{error}\nNo agent has the task. Give it then with `{}`.",
            task_command(&machine.name, chosen.harness(), file)
        )
    })
}

/// The command that gives a task to an agent of a machine. `file` is where its text came from.
fn task_command(name: &str, harness: Option<&str>, file: Option<&Path>) -> String {
    let text = file.map_or_else(
        || "\"TASK\"".to_owned(),
        |file| format!("--file {}", file.display()),
    );
    let harness = harness.map(|harness| format!(" --harness {harness}"));
    format!(
        "bcode machine task {name} {text}{}",
        harness.unwrap_or_default()
    )
}

/// The model that an agent uses, as messages name it, when one was chosen.
fn model_used(agent: &AgentConfig) -> String {
    agent
        .model
        .as_deref()
        .map_or_else(String::new, |model| format!(" with model {model}"))
}

/// Says that an agent has the task, naming its model when one was chosen.
fn task_started(name: &str, agent: &AgentConfig) -> String {
    format!("An agent on {name} has the task{}.", model_used(agent))
}

/// Have an agent begin with a task, and say how to look at it.
async fn start_task(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    chosen: AgentConfig,
    task: &str,
    file: Option<&Path>,
) -> Result<AgentConfig, Untaken> {
    readiness::handoff(provider, machine, "before task dispatch").await?;
    let (record, config) = settings_of(settings, provider, machine)?;
    let has_build = config.bcode.is_some();
    let agent = agent_for_task(config, record, chosen);
    going::before_a_task(provider, machine).await?;
    let session = timing::of("task", task::give(provider, machine, &agent, task))
        .await
        .map_err(|failure| Untaken {
            is_certain: !matches!(failure, NotGiven::Perhaps(_)),
            text: not_given(&machine.name, &agent, &failure, file, has_build),
        })?;
    provider.note_task(&machine.id);
    let name = &machine.name;
    let started = task_started(name, &agent);
    // The panel finds the session in what is printed.
    if provider.gives_terminals().is_ok() {
        eprintln!("{started} Look at it with:");
        println!("bcode machine open {name} --session {session}");
    } else {
        eprintln!(
            "{started} The panel `bcode machine` shows it, and \
             `bcode machine status {name}` how far it is. Its session:"
        );
        println!("{session}");
    }
    Ok(agent)
}

/// The agent for a task: that of the settings, unless one was chosen for the machine when it was
/// created, or for this task.
fn agent_for_task(
    config: MachinesConfig,
    record: Option<Record>,
    chosen: AgentConfig,
) -> AgentConfig {
    let machines = record.unwrap_or_default().agent;
    config.agent.with(machines).with(chosen)
}

/// Says that a task was not given, and how to give it later. `file` is where its text came from, and
/// `has_build` tells that the user named a build of Bcode for machines.
fn not_given(
    name: &str,
    agent: &AgentConfig,
    failure: &NotGiven,
    file: Option<&Path>,
    has_build: bool,
) -> String {
    let again = task_command(name, None, file);
    // What Bcode there advises to run is meant for the machine, not for this computer.
    let there = |reason: &str| {
        reason.replace(
            "`bcode server stop`",
            &format!("`bcode machine run {name} bcode server stop`"),
        )
    };
    match failure {
        NotGiven::Certainly(reason) => {
            let reason = there(reason);
            let other = if agent.harness().is_none() {
                "\nIt was for Bcode's own agent, because no `--harness` is chosen."
            } else {
                ""
            };
            format!(
                "No agent on {name} works on the task: {reason}{other}\n\
                 Give it later with `{again}`."
            )
        }
        NotGiven::TooOld(old) => format!(
            "No agent on {name} works on the task: {}.\nGive it later with `{again}`.",
            old.advice(name, has_build)
        ),
        NotGiven::Perhaps(reason) => {
            let reason = there(reason);
            format!(
                "It is not certain that an agent on {name} got the task: {reason}\n\
                 Look at `bcode machine sessions` first. If none has it, give it with `{again}`."
            )
        }
    }
}

/// The text of a file, or of standard input for `-`.
pub(crate) fn given_text(path: &Path) -> Result<String, String> {
    if path == Path::new("-") {
        return std::io::read_to_string(std::io::stdin())
            .map_err(|error| format!("could not read standard input: {error}"));
    }
    share::read_text(&config::local_path(path)?)
}

fn applied(provider: &Provider<'_>, machine: &Machine, layers: &[Layer]) -> Result<(), String> {
    if !layers.is_empty()
        && readiness::supported(provider)
        && let Some(mut record) = record::load(&provider.info.provider_id, machine)
        && let Some(setup) = &mut record.setup
    {
        setup
            .layers
            .retain(|name| !layers.iter().any(|layer| &layer.name == name));
        record::save(provider, machine, &record)?;
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum SetupProgress {
    Untracked,
    Preflight,
    Ready,
}

pub(crate) fn setup_complete(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    if setup_progress(provider, machine)? == SetupProgress::Preflight {
        return Err(format!(
            "{}: setup pending. Resume the queued start or run `bcode machine setup {}`.",
            machine.name, machine.name
        ));
    }
    Ok(())
}

/// Whether setup was tracked locally. A known unfinished setup blocks handoff.
fn setup_progress(provider: &Provider<'_>, machine: &Machine) -> Result<SetupProgress, String> {
    if !readiness::supported(provider) {
        return Ok(SetupProgress::Untracked);
    }
    let name = &machine.name;
    if let Some(record) = record::load(&provider.info.provider_id, machine) {
        if let Some(setup) = record.setup {
            if setup.needs_settings {
                return Err(format!(
                    "{name}: setup incomplete. Verify any previous sign-in before resuming with `bcode machine setup {name}`."
                ));
            }
            if setup.before_settings {
                return Ok(SetupProgress::Preflight);
            }
            if !setup.layers.is_empty() {
                return Err(format!(
                    "{name}: layers incomplete. Resume with `{}`.",
                    apply_command(name, &setup.layers)
                ));
            }
            return Ok(SetupProgress::Ready);
        }
    } else if record::is_known(&provider.info.provider_id, &machine.id) {
        return Err(format!("{name}: cannot verify the setup record"));
    }
    Ok(SetupProgress::Untracked)
}

/// Set a new machine up and add its layers.
async fn equip(
    provider: &Provider<'_>,
    machine: &Machine,
    mut wares: Wares,
    layers: &[Layer],
    wanted: &[String],
    packs: Option<&Packs<'_>>,
) -> Result<(), String> {
    let name = &machine.name;
    if readiness::supported(provider) {
        wares.record.setup = Some(Box::new(record::Setup {
            before_settings: true,
            needs_settings: false,
            layers: wanted.to_vec(),
        }));
        record::save(provider, machine, &wares.record)?;
    }
    let set_up = async {
        if let Some(packs) = packs {
            let transfer = readiness::transfer(provider, machine, unpack(packs, provider, machine));
            timing::of("unpack", Box::pin(transfer)).await?;
        }
        Box::pin(wares.set_up(provider, machine)).await
    };
    set_up.await.map_err(|error| {
        format!(
            "{name} was created but not set up: {error}\n\
             Try again with `bcode machine setup {name}`{}.",
            if layers.is_empty() {
                String::new()
            } else {
                format!(", then `{}`", apply_command(name, wanted))
            }
        )
    })?;
    // After signing in, so that they can reach what the user can.
    let applying = layers::apply(provider, machine, layers, layers::Run::New);
    timing::of("layers", applying).await.map_err(|error| {
        format!(
            "{name} was created, but {error}\n\
                 Continue with `{}`.",
            apply_command(name, wanted)
        )
    })?;
    applied(provider, machine, layers)?;
    readiness::check(provider, machine, "after setup").await?;
    timing::of("programs", again::note_programs(provider, machine)).await;
    Ok(())
}

async fn add(providers: &Providers<'_>, settings: &Settings, arguments: Add) -> Result<(), String> {
    let Add {
        address,
        name,
        provider,
        claude,
        yes,
    } = arguments;
    let name = name.unwrap_or_else(|| host_name(&address).to_owned());
    check_name(&name).map_err(|error| format!("{error}; choose one with --name"))?;
    let provider = providers::choose(providers, provider.as_deref(), true).await?;
    unused(provider, &name).await?;
    let record = Record {
        name: Some(name.clone()),
        claude,
        ..Record::default()
    };
    // Before it is added, so that something missing here shows first.
    let mut wares = Wares::read_new(settings, provider, record.clone(), None, false).await?;
    let machine = provider
        .create(MachineCreateRequest {
            name: name.clone(),
            copy_of: None,
            address: Some(address),
            size: None,
            project: None,
            origin: None,
            lifetime_seconds: 0,
        })
        .await?;
    let set_up = async {
        if wares.limits.names_private(&name) {
            wares = Wares::read_new(settings, provider, record, Some(&machine), false).await?;
        }
        wares.agree(provider, &machine, SET_UP, yes).await?;
        Box::pin(wares.set_up(provider, &machine)).await
    };
    set_up.await.map_err(|error| {
        format!(
            "{name} was added but not set up: {error}\n\
             Try again with `bcode machine setup {name}`."
        )
    })?;
    println!("{name}");
    Ok(())
}

/// The address of the Git remote of the checkout this runs in, without any sign-in it holds.
pub(crate) async fn origin() -> Option<String> {
    let output = tokio::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    address(output)
}

/// The same of the checkout at `directory`, for callers that cannot wait asynchronously.
pub(crate) fn origin_in(directory: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(["remote", "get-url", "origin"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    address(output)
}

fn address(output: std::process::Output) -> Option<String> {
    let address = String::from_utf8(output.stdout).ok()?;
    let address = address.trim();
    (output.status.success() && !address.is_empty()).then(|| without_sign_in(address))
}

pub(crate) fn without_sign_in(address: &str) -> String {
    let Some((scheme, rest)) = address.split_once("://") else {
        return address.to_owned();
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    format!("{scheme}://{host}/{path}")
}

/// The host in an address such as `user@host` or `ssh://user@host:22`.
fn host_name(address: &str) -> &str {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    host.split([':', '/']).next().unwrap_or(host)
}

pub(crate) async fn unused(provider: &Provider<'_>, name: &str) -> Result<(), String> {
    let list = provider.machines().await?;
    for problem in &list.problems {
        eprintln!("{}", provider.says(problem));
    }
    if list.machines.iter().any(|old| old.name == name) {
        return Err(format!("there is already a machine called {name}"));
    }
    Ok(())
}

/// The same for a machine whose place the rules chose: with another choice, a machine of this name
/// may have been made elsewhere.
async fn unused_anywhere(providers: &Providers<'_>, name: &str) -> Result<(), String> {
    const OTHERWISE: &str = "Choose another name, or say where with `--on`.";
    let answers = all_machines(providers).await;
    let mut machines = answers.machines.iter();
    if let Some((owner, _)) = machines.find(|(_, old)| old.name == name) {
        return Err(format!(
            "there is already a machine called {name} on {}. {OTHERWISE}",
            owner.info.provider_id
        ));
    }
    // One that cannot tell now may have the machine that is remembered here.
    let known = record::all_named(Named::new(name));
    let may_have = |provider: &Provider<'_>| {
        !provider.info.not_set_up
            && (known.as_ref()).map_or_else(
                |_| provider.lists_itself().is_none(),
                |all| all.iter().any(|(one, _)| one.is_of(provider)),
            )
    };
    let mut failed = answers.failed.iter();
    if let Some((owner, problem)) = failed.find(|(owner, _)| may_have(owner)) {
        return Err(format!(
            "there may be a machine called {name} on {}, which cannot tell now: {problem}\n\
             {OTHERWISE}",
            owner.info.provider_id
        ));
    }
    Ok(())
}

/// The machine new ones usually copy, unless it is gone: providers delete those that stay off for
/// long. It also does not serve machines of another provider. While a provider cannot be asked,
/// the name is kept and looking it up explains why.
async fn usual_source(
    providers: &Providers<'_>,
    source: &str,
    named: Option<&str>,
) -> Result<Option<String>, String> {
    let answers = all_machines(providers).await;
    let owner = (answers.machines.iter())
        .find(|(owner, machine)| Named::new(source).is(&owner.info.provider_id, &machine.name))
        .map(|(owner, _)| &*owner.info.provider_id);
    if owner.is_some() && named.is_some() && owner != named {
        return Ok(None);
    }
    let gone = owner.is_none()
        && (answers.failed.iter())
            .all(|(provider, _)| provider.info.not_set_up || provider.info.no_copies);
    if gone {
        eprintln!("{source}, which new machines copy, no longer exists; starting without it");
    }
    Ok((!gone).then(|| source.to_owned()))
}

/// Wait for a machine that is stopping. Any other is returned as it is.
pub(crate) async fn stopped(
    provider: &Provider<'_>,
    mut machine: Machine,
) -> Result<Machine, String> {
    let started = Instant::now();
    if machine.state == MachineState::Stopping {
        eprintln!("{}: {}", machine.name, status(&machine));
    }
    while machine.state == MachineState::Stopping {
        if started.elapsed() > START_LIMIT {
            return Err(format!("{} is still {}", machine.name, status(&machine)));
        }
        tokio::time::sleep(POLL).await;
        machine = provider.get(&machine.id).await?;
    }
    Ok(machine)
}

/// Wait until the machine is ready to use.
pub(crate) async fn wait(provider: &Provider<'_>, machine: Machine) -> Result<Machine, String> {
    let name = machine.name.clone();
    let ready = wait_within(provider, machine, None).await?;
    ready.ok_or_else(|| format!("{name} did not start"))
}

/// Wait until the machine is ready to use, or return nothing when it takes longer than `limit`.
async fn wait_within(
    provider: &Provider<'_>,
    mut machine: Machine,
    limit: Option<Duration>,
) -> Result<Option<Machine>, String> {
    let started = Instant::now();
    let mut shown = None;
    let mut failures = 0;
    let mut pause = POLL / 8;
    loop {
        match machine.state {
            MachineState::Running => return Ok(Some(machine)),
            // Nobody used it yet.
            _ if provider.is_asleep(&machine) => return provider.usable(machine).map(Some),
            MachineState::Starting => {}
            // A start that was only just accepted may still show the state it began in.
            MachineState::Stopped | MachineState::Stopping
                if started.elapsed() < Duration::from_secs(60) => {}
            _ => return Err(format!("{} is {}", machine.name, status(&machine))),
        }
        if limit.is_some_and(|limit| started.elapsed() > limit) {
            return Ok(None);
        }
        // Until others are done, a runner may take hours to come.
        if limit.is_none() && started.elapsed() > START_LIMIT && !provider.info.disposable {
            return Err(format!("{} is still {}", machine.name, status(&machine)));
        }
        let status = status(&machine);
        if shown.as_ref() != Some(&status) {
            eprintln!("{}: {status}", machine.name);
            shown = Some(status);
        }
        tokio::time::sleep(pause).await;
        // Many are ready in a moment.
        pause = (pause * 2).min(POLL);
        match provider.get(&machine.id).await {
            Ok(now) => {
                machine = now;
                failures = 0;
            }
            // A service may fail for a moment, which must not leave a machine half made.
            Err(error) if failures == MOST_FAILURES => return Err(error),
            // The first ones follow each other at once.
            Err(_) if pause < POLL => {}
            Err(_) => failures += 1,
        }
    }
}

async fn list(providers: &Providers<'_>, settings: &Settings, json: bool) -> Result<(), String> {
    let answers = all_machines(providers).await;
    let left = ended(&answers).await;
    let starts = Starts::here();
    // Nobody may have looked since this computer was off.
    starts.end_waiting(settings.placement.waits_for(), now());
    let ledger = starts.read();
    let whole = answers.check_whole();
    let machines = with_looks(answers.machines);
    let ones: Vec<_> = (machines.iter())
        .map(|(provider, machine, _)| One {
            provider,
            machine: machine.clone(),
            named: false,
        })
        .collect();
    let kept = overview::kept_until(&ones).await;
    let kept = |provider: &Provider<'_>, machine: &Machine| {
        let key = (provider.info.provider_id.clone(), machine.id.clone());
        kept.get(&key).copied()
    };
    if json {
        let now_ms = current_unix_timestamp_ms();
        let machines: Vec<_> = machines
            .iter()
            .map(|(provider, machine, look)| {
                let agent = look
                    .as_ref()
                    .and_then(|look| overview::present(look, now_ms).first().copied());
                serde_json::json!({
                    "provider": provider.info.provider_id,
                    "machine": machine,
                    "asleep": provider.is_asleep(machine),
                    "kept_until": kept(provider, machine),
                    "short": sizing::noted_of(provider, machine),
                    "agent": agent,
                    "seen_at_ms": look.as_ref().map(|look| look.observed_at_ms),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&machines).map_err(|error| error.to_string())?
        );
    } else {
        for (provider, machine, look) in machines {
            let days = kept(provider, &machine).map(|until| until.saturating_sub(now()) / 86_400);
            let days = days.map_or_else(String::new, |days| format!(", kept for {days} more days"));
            let its = ledger.of(&provider.info.provider_id, &machine.id);
            let (name, kept) = listed_as(&machine.name, its);
            println!(
                "{name}\t{}\t{}{}{days}{}{kept}",
                provider.info.provider_id,
                provider.status(&machine),
                look.as_ref().map_or_default(did),
                noted(provider, &machine)
            );
        }
        for (work, record) in left {
            let next = ledger.next_of(&work.provider, &work.machine);
            println!(
                "{}\t{}\tended, {}",
                work.name,
                work.provider,
                after_end(&work, record, &next)
            );
        }
        let waiting = queue::shown(&queue::view(&ledger, now()), false);
        if !waiting.is_empty() {
            print!("\nWaiting to start:\n{waiting}");
        }
    }
    whole
}

/// What comes after a machine that ended with saved work.
fn after_end(work: &Work, record: Record, next: &Next) -> String {
    let moves = record.moving.is_some();
    let resting = record.resting.filter(|it| moves && now() < it.until);
    if let Some(left) = record.left.filter(|left| !left.is_over) {
        let why = left.stuck.as_deref().map_or_else(String::new, |why| {
            format!(", which could not save it yet, so what was saved before is kept: {why}")
        });
        format!("its work went on at {}{why}", left.provider)
    } else if let Some(resting) = resting {
        let until = work::local_time(resting.until);
        format!("goes on at {until} after a usage limit")
    } else if !moves {
        format!("go on with `bcode machine continue {}`", work.name)
    } else if matches!(next, Next::Waits(_) | Next::Unclear(_) | Next::NeedsUser(_)) {
        "and its work waits for a new machine".to_owned()
    } else {
        let why = record.refused.map_or_else(String::new, |refused| {
            format!(", which fails so far: {}", printable(&refused.why))
        });
        format!("moving on to a new machine{why}")
    }
}

/// How the list calls a machine that this start made, and why it is still there if no work moves on to
/// it.
fn listed_as(name: &str, start: Option<&Start>) -> (String, String) {
    if let Some(kept) = start.and_then(|start| start.kept.as_deref()) {
        return (name.to_owned(), format!(", {}", printable(kept)));
    }
    let moves = start.and_then(|start| start.moves.as_ref());
    let name = moves.map_or_else(
        || name.to_owned(),
        |moves| format!("{}, being prepared as {name}", moves.name),
    );
    (name, String::new())
}

/// These machines, the most urgent first, each that runs with the last look at it from this computer.
/// Listing them connects to none.
fn with_looks<'a, 'b>(
    machines: Vec<(&'a Provider<'b>, Machine)>,
) -> Vec<(&'a Provider<'b>, Machine, Option<MachineLook>)> {
    let mut machines: Vec<_> = (machines.into_iter())
        .map(|(provider, machine)| {
            let runs = machine.state == MachineState::Running;
            let look = runs.then(|| crate::look::kept(provider, &machine));
            (provider, machine, look.flatten())
        })
        .collect();
    let now_ms = current_unix_timestamp_ms();
    machines.sort_by_cached_key(|(_, machine, look)| {
        let urgency = overview::urgency(machine, look.is_none(), look.as_ref(), now_ms);
        (urgency, crate::choose::natural(&machine.name))
    });
    machines
}

/// What the agent that matters most did at this look, and the most urgent other one if that is more
/// urgent, such as one that failed while another works.
fn did(look: &MachineLook) -> String {
    let now = current_unix_timestamp_ms();
    let agents = overview::present(look, now);
    let does = match (
        agents.first(),
        agents.iter().min_by_key(|one| one.state.urgency()),
    ) {
        (Some(first), Some(urgent)) if urgent.state.urgency() < first.state.urgency() => {
            let [first, urgent] = [first, urgent].map(|agent| overview::word(&agent.state));
            format!("{first} and {urgent}")
        }
        (Some(first), _) => overview::word(&first.state).to_owned(),
        _ if look.agents_unknown => "unknown".to_owned(),
        _ => "no agent".to_owned(),
    };
    let age = overview::span(now.saturating_sub(look.observed_at_ms));
    format!(", {does}, seen {age} ago")
}

/// What this computer knows about a machine beside its state: when it starts again, and what could
/// not be saved.
fn noted(provider: &Provider<'_>, machine: &Machine) -> String {
    let mut text = String::new();
    if let Some(resting) = rest::of(provider, machine) {
        let at = work::local_time(resting.until);
        let _ = write!(text, ", starts again at {at} after a usage limit");
    } else if let Some(since) = rest::unused_since(provider, machine) {
        let at = work::local_time(since);
        let _ = write!(text, ", not used since {at}, starts when you use it");
    }
    let record = record::load(&provider.info.provider_id, machine).unwrap_or_default();
    if !record.unsaved.is_empty() {
        let paths = work::in_home(&record.unsaved);
        let _ = write!(text, ", could not save everything in {paths}");
    }
    if let Some(short) = sizing::noted_of(provider, machine) {
        let _ = write!(text, ", {}", printable(&short));
    }
    text
}

/// Connect this process's input and output to a command on the machine.
async fn attach(
    providers: &Providers<'_>,
    name: &str,
    terminal: bool,
    command: Option<&str>,
) -> Result<(), String> {
    let (provider, machine) = find(providers, name).await?;
    connect(provider, &machine, terminal, command, For::Moment).await
}

/// Wait until a machine ends whose service does not see to that, and say so ten minutes before.
/// Returns why the connection to it ends.
pub(crate) async fn until_its_end(
    provider: &Provider<'_>,
    machine: &Machine,
    used: &rest::Used,
    terminal: bool,
) -> String {
    /// How long before its end somebody is told, in seconds.
    const TOLD: u64 = 10 * 60;
    let name = &machine.name;
    let id = &provider.info.provider_id;
    let watch = async {
        let mut was_told = 0;
        loop {
            // Somebody may give it more time meanwhile.
            let start = Starts::here().of_machine(id, &machine.id);
            let Some(ends) = start
                .filter(|start| !matches!(start.ends.as_deref(), None | Some(going::STOPS)))
                .map(|start| start.commitment.ends())
            else {
                return std::future::pending().await;
            };
            let now = now();
            if ends <= now {
                return format!(
                    "{name}: its time is over, so the connection ends. What runs there goes on when \
                     you open it again, or with `bcode machine extend {name} --hours 2`"
                );
            }
            // What is reserved for a moment goes on by itself.
            if ends - now <= TOLD && was_told != ends && !used.is_a_moment() {
                was_told = ends;
                let text = format!(
                    "{name} ends in {} minutes; `bcode machine extend {name} --hours 2` goes on",
                    (ends - now).div_ceil(60)
                );
                if terminal {
                    // A program has the screen, which this leaves alone: the terminal shows it.
                    eprint!("\x1b]9;{}\x07", printable(&text));
                } else {
                    eprintln!("{text}");
                }
            }
            let next = if ends - now > TOLD {
                ends - now - TOLD
            } else {
                ends - now
            };
            tokio::time::sleep(Duration::from_secs(next.min(20))).await;
        }
    };
    tokio::select! {
        why = watch => why,
        () = used.is_over() => format!("{name}: a limit is reached, so the connection ends"),
    }
}

async fn connect(
    provider: &Provider<'_>,
    machine: &Machine,
    terminal: bool,
    command: Option<&str>,
    reached_for: For,
) -> Result<(), String> {
    let output = Stdio::inherit();
    connect_with(provider, machine, terminal, command, reached_for, output).await
}

/// The same, with another place for what the command prints.
pub(crate) async fn connect_with(
    provider: &Provider<'_>,
    machine: &Machine,
    terminal: bool,
    command: Option<&str>,
    reached_for: For,
    output: Stdio,
) -> Result<(), String> {
    let name = &machine.name;
    if terminal {
        provider.gives_terminals()?;
    }
    rest::start_if_stopping(provider, machine).await?;
    let (used, machine) = rest::keep_running(provider, machine, reached_for).await?;
    let reach = provider.reach(&machine.id, terminal).await?;
    let status = tokio::select! {
        status = run::attached(&reach, command, terminal, output) => status?,
        // Its programs go on when it does.
        why = until_its_end(provider, &machine, &used, terminal) => return Err(why),
    };
    if status.success() {
        Ok(())
    } else {
        Err(format!("the command failed on {name}"))
    }
}

/// Tell what is still only on a machine that keeps nothing. It is no failure when that cannot be
/// found out.
async fn remind(provider: &Provider<'_>, machine: &Machine) {
    if !provider.info.disposable {
        return;
    }
    let name = &machine.name;
    let saves = record::load(&provider.info.provider_id, machine)
        .is_some_and(|record| record.work.is_some());
    let unsaved = unsaved::on(provider, machine).await;
    if saves {
        // It may also be gone.
        if unsaved.is_ok_and(|unsaved| unsaved.is_empty()) {
            return;
        }
        eprintln!(
            "{name}: when it has ended, go on with its work with `bcode machine continue {name}`"
        );
    } else if let Ok(unsaved) = unsaved
        && !unsaved.is_empty()
    {
        eprintln!(
            "{name}: {}, and keeps nothing after that. Not pushed yet:{unsaved}",
            status(machine)
        );
    }
}

pub(crate) fn session_letters(text: &str) -> Result<String, String> {
    if is_like_session(text) {
        Ok(text.to_owned())
    } else {
        Err("that is no session, or fewer than eight letters of one".to_owned())
    }
}

/// Show Bcode on a machine. When its work moves on to another one meanwhile, that is shown next.
async fn open(
    providers: &Providers<'_>,
    name: &str,
    mut directory: Option<String>,
    mut session: Option<String>,
) -> Result<(), String> {
    let mut name = name.to_owned();
    loop {
        // Bcode resumes a session only from the session's own directory.
        let mut shown = None;
        if let Some(letters) = &session {
            let (id, its) = session_directory(providers, &name, letters).await?;
            (shown, directory) = (Some(id), Some(its));
        }
        let command = setup::login(&open_command(directory.as_deref(), shown));
        let (provider, machine) = find(providers, &name).await?;
        let closed = connect(provider, &machine, true, Some(&command), For::Agent).await;
        if closed.is_ok() {
            remind(provider, &machine).await;
            return Ok(());
        }
        let Some(next) = next::follow(providers, provider, &machine).await? else {
            remind(provider, &machine).await;
            return closed;
        };
        name = next.name;
        session = next.shown.map(|id| id.to_string());
    }
}

fn open_command(directory: Option<&str>, session: Option<SessionId>) -> String {
    let directory = directory.map_or_else(String::new, |directory| {
        format!("cd {} && ", setup::quote(directory))
    });
    let session = session.map_or_else(String::new, |session| format!(" tui {session}"));
    format!("{directory}exec bcode{session}")
}

/// The session on the machine that these letters mean, and where it works.
async fn session_directory(
    providers: &Providers<'_>,
    name: &str,
    letters: &str,
) -> Result<(SessionId, String), String> {
    let (provider, machine) = find(providers, name).await?;
    let (_used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
    let command = setup::login(work::LIST_SESSIONS);
    let answer = setup::remote(provider, &machine, &command, &[]);
    let output = tokio::time::timeout(SESSIONS_LIMIT, answer)
        .await
        .unwrap_or_else(|_| Err(format!("{name} did not answer")))?;
    let session = the_session(summaries(&output), |found| found.id, letters, name)?;
    let directory = session.working_directory.to_string_lossy();
    Ok((session.id, directory.into_owned()))
}

/// A session as `sessions` shows it.
struct FoundSession {
    machine: String,
    session: SessionSummary,
    doing: Option<Doing>,
    /// The usage limit that its agent is at.
    limit: Option<AgentState>,
}

impl FoundSession {
    fn json(&self) -> serde_json::Value {
        let doing = self.doing.map(Doing::name);
        let mut found = serde_json::json!({
            "machine": self.machine, "session": self.session, "doing": doing
        });
        if let Some(limit) = &self.limit {
            add_limit(&mut found, limit);
        }
        found
    }

    /// What its agent does, unless it does nothing.
    fn label(&self) -> Option<String> {
        let doing = || self.doing.map(|doing| doing.label().to_owned());
        self.limit.as_ref().map(limit_label).or_else(doing)
    }
}

fn add_limit(found: &mut serde_json::Value, limit: &AgentState) {
    if let AgentState::UsageLimit {
        until_ms, goes_on, ..
    } = limit
    {
        found["doing"] = "limited".into();
        found["limit"] = serde_json::json!({"until_ms": until_ms, "goes_on": goes_on});
    }
}

/// A usage limit that an agent is at, with when it ends.
fn limit_label(limit: &AgentState) -> String {
    let ends = match limit {
        AgentState::UsageLimit { until_ms, .. } => *until_ms,
        _ => None,
    };
    let ends = ends.map(|until| format!(", {}", overview::ends_in(until)));
    overview::word(limit).to_owned() + &ends.unwrap_or_default()
}

/// The agents of a machine that are at a usage limit. Without an answer nothing is known of any.
async fn limits(provider: &Provider<'_>, machine: &Machine) -> BTreeMap<SessionId, AgentState> {
    let look = look::look(provider, machine, look::At::Agents, look::LIMIT).await;
    let agents = look.map_or_default(|look| look.agents);
    let limited = |state: &AgentState| matches!(state, AgentState::UsageLimit { .. });
    (agents.into_iter())
        .filter(|agent| limited(&agent.state))
        .map(|agent| (agent.session_id, agent.state))
        .collect()
}

/// The sessions whose machine is gone until a usage limit is reset, with its name. They are only
/// known from when it ended.
fn moved_off(name: Option<&str>) -> Vec<(String, Limited)> {
    let mut waiting = Vec::new();
    for (work, record) in record::with_work() {
        let is_meant = name.is_none_or(|name| Named::new(name).did(&work));
        let sessions = record
            .resting
            .filter(|_| is_meant && record.moving.is_some());
        for limited in sessions.map_or_else(Vec::new, |rest| rest.sessions) {
            waiting.push((work.name.clone(), limited));
        }
    }
    waiting
}

/// What was found of the sessions on machines.
struct FoundSessions {
    running: Vec<FoundSession>,
    /// Those that wait for a usage limit while their machine is off, with its name.
    off: Vec<(String, Limited)>,
    /// Whether all machines were asked.
    whole: Result<(), String>,
}

/// Ask every running machine at once. One that does not answer hides none of the others.
async fn find_sessions(
    providers: &Providers<'_>,
    name: Option<&str>,
) -> Result<FoundSessions, String> {
    let mut waiting = moved_off(name);
    let (machines, whole) = if let Some(name) = name {
        match find(providers, name).await {
            Err(_) if !waiting.is_empty() => (Vec::new(), Ok(())),
            found => {
                let (provider, machine) = found?;
                let machine = rest::awaited(provider, machine).await?;
                let machine = provider.usable(machine.clone()).unwrap_or(machine);
                (vec![(provider, machine)], Ok(()))
            }
        }
    } else {
        let answers = all_machines(providers).await;
        let whole = answers.check_whole();
        (answers.machines, whole)
    };
    for (provider, machine) in &machines {
        for limited in rest::of(provider, machine).map_or_else(Vec::new, |rest| rest.sessions) {
            waiting.push((machine.name.clone(), limited));
        }
    }
    if let (Some(name), [(provider, machine)]) = (name, &machines[..])
        && machine.state != MachineState::Running
        && waiting.is_empty()
    {
        return Err(format!("{name} is {}", provider.status(machine)));
    }
    let command = setup::login(&work::list_sessions());
    let asked = machines
        .iter()
        .filter(|(_, machine)| machine.state == MachineState::Running)
        .map(async |(provider, machine)| {
            let answer = setup::remote(provider, machine, &command, &[]);
            let answer = tokio::time::timeout(SESSIONS_LIMIT, answer)
                .await
                .unwrap_or_else(|_| Err("did not answer".to_owned()));
            let limits = match &answer {
                Ok(_) => limits(provider, machine).await,
                Err(_) => BTreeMap::new(),
            };
            (&machine.name, answer, limits)
        });
    let mut found = Vec::new();
    for (machine, answer, mut limits) in futures_util::future::join_all(asked).await {
        match answer {
            Ok(output) => {
                let doing = work::doing(&output);
                found.extend(summaries(&output).map(|session| {
                    let doing = doing.get(&session.id).copied();
                    FoundSession {
                        machine: machine.clone(),
                        doing,
                        limit: (limits.remove(&session.id))
                            .or_else(|| doing.and_then(Doing::limit)),
                        session,
                    }
                }));
            }
            Err(error) if name.is_some() => return Err(error),
            Err(error) => eprintln!("{machine}: {error}"),
        }
    }
    found.sort_by_key(|found| std::cmp::Reverse(found.session.updated_at_ms));
    Ok(FoundSessions {
        running: found,
        off: waiting,
        whole,
    })
}

async fn sessions(providers: &Providers<'_>, name: Option<&str>, json: bool) -> Result<(), String> {
    let FoundSessions {
        running,
        off,
        whole,
    } = find_sessions(providers, name).await?;
    if json {
        let mut found: Vec<_> = running.iter().map(FoundSession::json).collect();
        found.extend(off.iter().map(|(machine, limited)| {
            let mut found = serde_json::json!({"machine": machine, "session": {"id": limited.id}});
            add_limit(&mut found, &limited.state());
            found
        }));
        println!(
            "{}",
            serde_json::to_string_pretty(&found).map_err(|error| error.to_string())?
        );
    } else {
        for found in running {
            println!(
                "{}\t{}\t{}\t{}{}",
                found.machine,
                found.session.id,
                printable(&found.session.working_directory.to_string_lossy()),
                printable(found.session.display_title()),
                (found.label()).map_or_else(String::new, |label| format!("\t{label}"))
            );
        }
        for (machine, limited) in off {
            println!(
                "{machine}\t{}\t\t\t{}, and the machine is off",
                limited.id,
                limit_label(&limited.state())
            );
        }
    }
    whole
}

/// The sessions among a machine's output lines, without those its own pickers hide.
pub(crate) fn summaries(output: &str) -> impl Iterator<Item = SessionSummary> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<SessionSummary>(line).ok())
        .filter(SessionSummary::is_picker_visible)
}

/// Text from a machine must not control this terminal.
pub(crate) fn printable(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// The same for text of several lines, which it keeps apart.
pub(crate) fn printable_lines(text: &str) -> String {
    let lines: Vec<_> = text.split('\n').map(printable).collect();
    lines.join("\n")
}

/// One argument is a command line already; several are words, which keep their boundaries.
fn command_line(command: &[String]) -> String {
    match command {
        [line] => line.clone(),
        words => words
            .iter()
            .map(|word| setup::quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

pub(crate) fn check_name(name: &str) -> Result<(), String> {
    let valid = (1..=64).contains(&name.len())
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
    if valid {
        Ok(())
    } else {
        Err("a machine name has up to 64 letters, digits, dots, dashes and underscores".to_owned())
    }
}

fn lifetime(hours: Option<f64>) -> Result<u64, String> {
    let seconds = hours.unwrap_or(DEFAULT_HOURS) * 3600.0;
    if (60.0..=31_536_000.0).contains(&seconds) {
        Ok(Duration::from_secs_f64(seconds).as_secs())
    } else {
        Err("hours must be between a minute and a year".to_owned())
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

pub(crate) fn status(machine: &Machine) -> String {
    let mut status = match machine.state {
        MachineState::Starting => "starting",
        MachineState::Running => "running",
        MachineState::Stopping => "stopping",
        MachineState::Stopped => "stopped",
        MachineState::Failed => "failed",
    }
    .to_owned();
    if let Some(detail) = &machine.detail {
        let _ = write!(status, " ({detail})");
    }
    if let (MachineState::Running, Some(stops_at)) = (machine.state, machine.stops_at) {
        let minutes = stops_at.saturating_sub(now()) / 60;
        let _ = write!(status, ", stops in {}h{:02}m", minutes / 60, minutes % 60);
    }
    status
}

#[path = "queue.rs"]
mod queue;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_sent_only_when_that_is_asked_for() {
        let understood = |words: &str| Cli::try_parse_from(words.split(' '));
        let parsed = understood("machine run web --from-here --bring --also .env -- cargo test");
        let command = parsed.expect("understood").command;
        let Some(Operation::Run {
            from_here: true,
            folder,
            command,
            ..
        }) = command
        else {
            panic!("no such command");
        };
        assert!(folder.bring && folder.also == [".env"] && command == ["cargo", "test"]);
        assert!(understood("machine run web --bring -- true").is_err());
        assert!(understood("machine run --all --from-here true").is_err());
        // What belongs to the command stays with it.
        assert!(understood("machine run web tool --bring").is_ok());
    }

    #[test]
    fn an_address_is_passed_on_without_its_sign_in() {
        for (address, passed) in [
            (
                "https://me:secret@github.com/me/x",
                "https://github.com/me/x",
            ),
            ("https://github.com/me/x@y", "https://github.com/me/x@y"),
            ("git@github.com:me/x", "git@github.com:me/x"),
        ] {
            assert_eq!(without_sign_in(address), passed);
        }
    }

    fn parse(arguments: &[&str]) -> Result<Operation, clap::Error> {
        let arguments = std::iter::once("machine").chain(arguments.iter().copied());
        Cli::try_parse_from(arguments).map(|cli| cli.command.expect("command"))
    }

    #[test]
    fn layer_publication_needs_no_extra_flag() {
        let Ok(Operation::Prepare(local)) = parse(&["prepare", "base"]) else {
            panic!("local build");
        };
        assert_eq!(local.composition.generation, None);
        assert!(!local.composition.force_layers);
        let Ok(Operation::Prepare(build)) =
            parse(&["prepare", "base", "--generation", "42", "--force-layers"])
        else {
            panic!("forced build");
        };
        assert_eq!(build.composition.generation, Some(42));
        assert!(build.composition.force_layers);
        assert!(matches!(parse(&["prepare", "base", "--again"]),
            Ok(Operation::Prepare(build)) if build.again && !build.composition.force_layers));
    }

    #[test]
    fn rollback_uses_an_optional_generation_and_never_an_explicit_copy() {
        assert!(matches!(
            parse(&["layers-report"]),
            Ok(Operation::LayersReport { before: None })
        ));
        assert!(matches!(
            parse(&["layers-report", "--before", "42"]),
            Ok(Operation::LayersReport { before: Some(42) })
        ));
        assert!(
            matches!(parse(&["create", "box", "--layers-before", "42"]), Ok(Operation::Create(create)) if create.restore.layers_before == Some(42))
        );
        for source in ["--copy-of", "--snapshot"] {
            assert!(parse(&["create", "box", "--layers-before", "42", source, "base"]).is_err());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn independent_restores_override_only_implicit_copies() {
        let mut fleet = crate::fleet::Fleet::new(["base", "other"]);
        fleet.fake = fleet.fake.offering(&Ability::ALL);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let settings = Settings::of("store = 'none'\n[profiles.web]\ncopy_of = 'base'");
        let dir = tempfile::tempdir().expect("store");
        let files = stores::tests::Files(dir.path().to_owned());
        let packs = Packs::load(files.store(), &[]);
        for (restore, explicit, expected) in [
            (None, None, Some("base")),
            (Some(&packs), None, None),
            (Some(&packs), Some("other"), Some("other")),
        ] {
            let fresh = Fresh {
                copy_of: explicit.map(str::to_owned),
                ..Fresh::default()
            };
            let asked = Fresher {
                fresh: &fresh,
                is_agents: false,
                is_alone: false,
            };
            let sought = seek(
                &client,
                &providers,
                &settings,
                asked,
                Some("web"),
                None,
                restore,
            )
            .await
            .expect("placement");
            assert_eq!(sought.source.as_deref(), expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ordinary_preparation_can_run_from_source() {
        let fleet = crate::fleet::Fleet::new(["base"]);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let owner = providers.named("one").await.expect("provider");
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let dir = tempfile::tempdir().expect("store");
        stores::tests::Files::use_directory(dir.path().to_owned());
        let mut settings = Settings::of("[layers.web]\nrepository = 'https://example.com/me/web'");
        let layers =
            |settings: &Settings| wanted_layers(settings, None, vec!["web".into()]).unwrap().1;
        assert!(
            packs_to_prepare(&client, &settings, owner, &layers(&settings))
                .await
                .unwrap()
                .is_none()
        );
        settings.layers.get_mut("web").unwrap().rebuild_revision = Some("a".repeat(40));
        assert!(
            packs_to_prepare(&client, &settings, owner, &layers(&settings))
                .await
                .unwrap()
                .is_some()
        );
        settings.store = Some("none".into());
        assert!(
            packs_to_prepare(&client, &settings, owner, &layers(&settings))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn explicit_publication_and_reporting_require_a_store() {
        let fleet = crate::fleet::Fleet::new(["base"]);
        let fakes = fleet.fakes();
        let settings = Settings::of("store = 'none'");
        for words in [
            &["prepare", "base", "--generation", "0", "--yes"][..],
            &["prepare", "base", "--force-layers", "--yes"],
            &["layers-report"],
        ] {
            let error = several_tests::does_with(&settings, &fakes, words)
                .await
                .expect_err("store required");
            assert!(error.contains("needs a store"), "{error}");
            assert_eq!(fakes.changes(), Vec::<String>::new());
        }
    }

    #[test]
    fn setup_accepts_a_harness() {
        let Ok(Operation::Setup(options)) = parse(&["setup", "box", "--harness", "codex"]) else {
            panic!("setup");
        };
        assert_eq!(options.harness.as_deref(), Some("codex"));
    }

    #[test]
    fn remote_commands_keep_their_options_and_word_boundaries() {
        let Ok(Operation::Run { name, command, .. }) =
            parse(&["run", "box", "cargo", "test", "--", "a b"])
        else {
            panic!("run");
        };
        assert_eq!(name, "box");
        assert_eq!(command_line(&command), "'cargo' 'test' '--' 'a b'");
        assert_eq!(command_line(&["ls | wc".into()]), "ls | wc");
        assert!(parse(&["run", "box"]).is_err());
        assert!(parse(&["create", "box", "--plain", "--copy-of", "base"]).is_err());
        assert!(matches!(
            parse(&["create", "box", "--claude", "subscription"]),
            Ok(Operation::Create(create))
                if matches!(create.fresh.claude, Some(ClaudeSignIn::Subscription))
        ));
        assert!(parse(&["create", "box", "--claude", "broker", "--no-setup"]).is_err());
        assert!(parse(&["create", "box", "--with", "web", "--no-setup"]).is_err());
        for told in ["--instructions", "--task", "--task-file"] {
            assert!(parse(&["create", "box", told, "a"]).is_ok(), "{told}");
            assert!(parse(&["create", "box", told, "a", "--no-setup"]).is_err());
        }
    }

    #[test]
    fn a_task_that_was_not_given_can_be_given_later() {
        let reason = || "it is slow".to_owned();
        let own = AgentConfig::default();
        let tool = AgentConfig {
            harness: Some("tool".to_owned()),
            ..AgentConfig::default()
        };
        let message = not_given(
            "web",
            &tool,
            &NotGiven::Certainly(reason()),
            Some(Path::new("a.md")),
            false,
        );
        assert!(message.contains("`bcode machine task web --file a.md`"));
        assert!(message.contains("it is slow") && !message.contains("machine sessions"));
        let busy = NotGiven::Certainly("end its work with `bcode server stop`".to_owned());
        assert!(
            not_given("web", &tool, &busy, None, false)
                .contains("`bcode machine run web bcode server stop`"),
            "the daemon of this computer is not meant"
        );
        assert!(!message.contains("--harness"));
        let message = not_given("web", &own, &NotGiven::Certainly(reason()), None, false);
        assert!(message.contains("Bcode's own agent") && message.contains("--harness"));
        let message = not_given("web", &own, &NotGiven::Perhaps(reason()), None, false);
        assert!(message.contains("`bcode machine task web \"TASK\"`"));
        assert!(message.contains("`bcode machine sessions` first"));
    }

    #[test]
    fn a_task_goes_to_the_same_agent_with_create_and_later() {
        let config = |text: &str| -> MachinesConfig { toml::from_str(text).expect("settings") };
        let set = r#"agent = { harness = "tool", model = "large" }"#;
        for (settings, options) in [
            (set, &[][..]),
            ("", &[]),
            ("", &["--harness", "other"]),
            (set, &["--harness", "other"]),
            (set, &["--harness", "tool"]),
            (set, &["--model", "small"]),
            (set, &["--harness", "none"]),
        ] {
            let words = |command: &[&'static str]| [command, options].concat();
            let Ok(Operation::Create(create)) = parse(&words(&["create", "box", "--task", "a"]))
            else {
                panic!("create");
            };
            let Ok(Operation::Task(task)) = parse(&words(&["task", "box", "a"])) else {
                panic!("task");
            };
            let record = Record {
                agent: create.fresh.agent,
                ..Record::default()
            };
            // `create` remembers what was chosen, and a task without options follows that too.
            let created = agent_for_task(config(settings), Some(record), AgentConfig::default());
            // A machine that was made without options, and one that is not remembered here.
            for record in [Some(Record::default()), None] {
                let later = agent_for_task(config(settings), record, task.fresh.agent.clone());
                assert_eq!(later, created, "{settings} {options:?}");
            }
            if options.is_empty() && !settings.is_empty() {
                assert_eq!(created.harness(), Some("tool"));
            }
        }
    }

    #[test]
    fn a_task_naming_the_same_harness_keeps_the_model() {
        let config = || -> MachinesConfig {
            toml::from_str(r#"agent = { harness = "tool", model = "large" }"#).expect("settings")
        };
        let chosen = AgentConfig {
            harness: Some("tool".to_owned()),
            ..AgentConfig::default()
        };
        let agent = agent_for_task(config(), None, chosen);
        assert_eq!(agent.harness(), Some("tool"));
        assert_eq!(agent.model.as_deref(), Some("large"));
        let other = AgentConfig {
            harness: Some("other".to_owned()),
            ..AgentConfig::default()
        };
        let agent = agent_for_task(config(), None, other);
        assert_eq!(
            (agent.harness(), agent.model.as_deref()),
            (Some("other"), None)
        );
    }

    #[test]
    fn a_task_that_started_names_the_model() {
        let own = AgentConfig::default();
        assert_eq!(task_started("web", &own), "An agent on web has the task.");
        let model = AgentConfig {
            model: Some("large".to_owned()),
            ..AgentConfig::default()
        };
        assert_eq!(
            task_started("web", &model),
            "An agent on web has the task with model large."
        );
        assert_eq!(model_used(&model), " with model large");
        assert_eq!(model_used(&own), "");
    }

    #[test]
    fn a_task_is_text_or_a_file() {
        let Ok(Operation::Task(task)) = parse(&["task", "box", "Do it.", "--model", "large"])
        else {
            panic!("task");
        };
        assert_eq!(task.fresh.agent.model.as_deref(), Some("large"));
        let (machine, text) = whom(task.words, false).expect("both");
        assert_eq!(machine.as_deref(), Some("box"));
        assert_eq!(
            the_task(text, None),
            Ok(Some("Do it.".to_owned())),
            "as it was written"
        );
        assert!(parse(&["task"]).is_err());
        assert!(parse(&["task", "box", "Do it.", "more"]).is_err());
        assert!(parse(&["create", "box", "--task", "a", "--task-file", "b"]).is_err());
        assert_eq!(the_task(None, None), Ok(None));
        assert!(the_task(Some(" \n".to_owned()), None).is_err());
        let file = tempfile::NamedTempFile::new().expect("file");
        std::fs::write(file.path(), "From a file.").expect("written");
        let read = the_task(None, Some(file.path()));
        assert_eq!(read, Ok(Some("From a file.".to_owned())));
    }

    #[test]
    fn the_number_of_words_tells_a_machine_from_a_task() {
        let of = |words: &[&str], has_file| {
            whom(
                words.iter().map(|&word| word.to_owned()).collect(),
                has_file,
            )
        };
        let text = |text: &str| Some(text.to_owned());
        assert_eq!(
            of(&["web", "Fix it."], false),
            Ok((text("web"), text("Fix it.")))
        );
        assert_eq!(of(&["Fix it."], false), Ok((None, text("Fix it."))));
        assert_eq!(of(&["web"], true), Ok((text("web"), None)));
        assert_eq!(of(&[], true), Ok((None, None)));
        assert!(of(&["web", "Fix it."], true).is_err());
        let error = of(&["web"], false).expect_err("a forgotten task");
        assert!(error.contains("task web \"TASK\""), "{error}");
    }

    #[test]
    fn a_place_is_named_once_and_only_for_new_machines() {
        for command in [
            &["create", "box"][..],
            &["task", "Fix it."],
            &["open"],
            &["place"],
        ] {
            let with = |options: &[&'static str]| parse(&[command, options].concat());
            assert!(
                with(&["--on", "plan", "--memory", "8"]).is_ok(),
                "{command:?}"
            );
            assert!(with(&["--on", "plan", "--provider", "one"]).is_err());
            assert!(with(&["--target", "plan", "--provider", "one"]).is_err());
        }
        let Ok(Operation::Open(open)) = parse(&["open", "--on", "web", "--harness", "tool"]) else {
            panic!("open");
        };
        assert!(
            open.fresh.is_empty(),
            "a machine that is there can be meant"
        );
        let Ok(Operation::Open(open)) = parse(&["open", "web", "--hours", "3"]) else {
            panic!("open");
        };
        assert!(!open.fresh.is_empty());
    }

    #[test]
    fn layers_are_added_by_name_or_profile() {
        assert!(parse(&["apply", "box"]).is_err());
        assert!(parse(&["apply", "box", "--profile", "web"]).is_ok());
        let command = apply_command("box", &["web".into(), "api".into()]);
        let words: Vec<_> = command.split(' ').skip(2).collect();
        let Ok(Operation::Apply(apply)) = parse(&words) else {
            panic!("{command}");
        };
        assert_eq!(apply.which.names, ["box"]);
        assert_eq!(apply.with, ["web", "api"]);
    }

    #[test]
    fn an_added_computer_is_named_after_its_host_and_keeps_its_sign_in() {
        for (address, name) in [
            ("box", "box"),
            ("me@studio.local", "studio.local"),
            ("ssh://me@10.0.0.2:2222", "10.0.0.2"),
        ] {
            assert_eq!(host_name(address), name);
        }
        let config = MachinesConfig {
            claude: Some(ClaudeSignIn::None),
            ..MachinesConfig::default()
        };
        let left_alone = MachinesConfig {
            inherit: Some(false),
            ..MachinesConfig::default()
        };
        assert_eq!(claude_sign_in(None, &left_alone), Ok(None));
        assert_eq!(claude_sign_in(None, &config), Ok(Some(SignIn::None)));
        let chosen = claude_sign_in(Some(ClaudeSignIn::None), &left_alone);
        assert_eq!(chosen, Ok(Some(SignIn::None)));
    }

    #[test]
    fn a_session_is_opened_by_its_identifier() {
        let id = SessionId::new();
        let parsed = parse(&["open", "box", "--session", &id.to_string()]);
        assert!(
            matches!(parsed, Ok(Operation::Open(open)) if open.session == Some(id.to_string()))
        );
        assert_eq!(
            open_command(Some("/work/a b"), Some(id)),
            format!("cd '/work/a b' && exec bcode tui {id}")
        );
        assert!(parse(&["open", "box", "--session", "x; reboot"]).is_err());
    }

    #[test]
    fn sessions_are_found_between_other_output() {
        let id = SessionId::new();
        let session = serde_json::json!({
            "id": id, "name": "a\u{1b}[2Jb", "client_count": 0,
            "created_at_ms": 1, "updated_at_ms": 2, "added_later": true
        });
        let output = format!("Welcome!\n{session}\n{{}}\n");
        let found: Vec<_> = summaries(&output).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, id);
        assert_eq!(printable(found[0].display_title()), "a [2Jb");
    }

    #[test]
    fn names_are_plain_words() {
        for name in ["box", "bcode-2", "a.b_c"] {
            assert_eq!(check_name(name), Ok(()));
        }
        for name in ["", "-box", "a b", "a/b", "ü", &"a".repeat(65)] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn lifetimes_are_bounded() {
        assert_eq!(lifetime(None), Ok(7200));
        assert_eq!(lifetime(Some(0.5)), Ok(1800));
        for hours in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e9] {
            assert!(lifetime(Some(hours)).is_err());
        }
    }
}

#[cfg(test)]
#[path = "cli_list_tests.rs"]
mod list_tests;

#[cfg(test)]
#[path = "life_tests.rs"]
mod life_tests;

#[cfg(test)]
#[path = "access_tests.rs"]
mod access_tests;

#[cfg(test)]
#[path = "several_tests.rs"]
pub(crate) mod several_tests;

#[cfg(test)]
#[path = "again_tests.rs"]
mod again_tests;

#[cfg(test)]
#[path = "place_tests.rs"]
pub mod place_tests;

#[cfg(test)]
#[path = "queue_tests.rs"]
mod queue_tests;

#[cfg(test)]
#[path = "next_tests.rs"]
mod next_tests;

#[cfg(all(test, unix))]
#[path = "existing_tests.rs"]
mod existing_tests;

#[cfg(all(test, unix))]
#[path = "clear_tests.rs"]
mod clear_tests;

#[cfg(all(test, unix))]
#[path = "timing_tests.rs"]
mod timing_tests;
