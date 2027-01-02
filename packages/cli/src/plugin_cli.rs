//! The commands of the `bcode` command line that plugins have.
//!
//! A plugin's manifest names its commands, so the list of commands, the plugin behind a word and
//! a conflict between plugins are known without building or loading any of them. Only the
//! plugin whose command runs is asked for the command itself, by its packaging: a bundled plugin's
//! definition, or the library of the frontend that was installed with its backend. Neither stands
//! in for the other. What is wrong with an installed plugin fails its own commands only.

use std::collections::BTreeSet;
use std::ffi::OsString;

use bcode_plugin::{
    LoadedPlugin, PluginCliCommandDeclaration, PluginDefaultActivation, PluginManifest,
    PluginRoots, PluginSelection, RegisteredPlugin, StaticBundledPlugin,
};
use bcode_plugin_sdk::cli_extension::{
    self, classify_contract, classify_contract::Classification, invoke_contract,
    invoke_contract::Outcome,
};
use bcode_plugin_sdk::definition::{FrontendLeftOutReason, ProductExtensions};
use bcode_plugin_sdk::{StaticCliExecution, StaticCliOutcome, StaticCliRegistration};
use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::CliError;

/// Commands that stay the program's own: it starts itself with them, or they repair plugins.
const RESERVED: &[&str] = &["artifact-id", "help", "plugin", "server", "update"];

/// Why a plugin's command does not run.
#[derive(Debug, thiserror::Error)]
pub enum UnavailableCommand {
    /// Several enabled plugins have it.
    #[error(
        "the command `{command}` is contributed by the plugins {}; disable all but one of them",
        plugins.join(" and ")
    )]
    Contested {
        command: String,
        plugins: Vec<String>,
    },
    /// Its plugin is not enabled.
    #[error("the command `{command}` belongs to the plugin {plugin_id}, which is disabled")]
    Disabled { command: String, plugin_id: String },
    /// Its installed plugin cannot run it.
    #[error("the command `{command}` of the plugin {plugin_id} cannot run: {reason}; {remedy}")]
    Damaged {
        command: String,
        plugin_id: String,
        reason: String,
        remedy: &'static str,
    },
}

/// What the words of a launch say before any plugin is asked.
pub struct Located {
    /// The options of the root that stand before the command.
    pub options: ArgMatches,
    /// The command's name, also when `help` asks about it.
    command: Option<String>,
    /// Whether the launch asks for the list of commands.
    lists: bool,
    /// Whether the launch asks for help, about the program or a command.
    pub asks_for_help: bool,
    /// How many words, the program's name included, stand before the command, or before `help`.
    leading: usize,
}

/// Find the command among `words`, the first of which is the program's name.
///
/// Mistakes are left to the real parser: what stands before the first one counts here.
pub fn locate(words: &[OsString]) -> Located {
    let root = crate::root_command();
    let flag = |id: &'static str| Arg::new(id).long(id).action(ArgAction::SetTrue);
    let options = Command::new("bcode")
        .args(root.get_arguments().cloned())
        .groups(root.get_groups().cloned())
        .disable_help_flag(true)
        .disable_version_flag(true)
        .disable_help_subcommand(true)
        .arg(flag("help").short('h'))
        .arg(flag("version").short('V'))
        .allow_external_subcommands(true)
        .external_subcommand_value_parser(clap::value_parser!(OsString))
        .ignore_errors(true)
        .get_matches_from(words);
    // Before a command, these are about the program and end the launch.
    let help = options.get_flag("help");
    let named = if help || options.get_flag("version") {
        None
    } else {
        options.subcommand()
    };
    let Some((name, following)) = named else {
        return Located {
            options,
            command: None,
            lists: help,
            asks_for_help: help,
            leading: words.len(),
        };
    };
    let following = following.get_many::<OsString>("").into_iter().flatten();
    let leading = words.len().saturating_sub(following.clone().count() + 1);
    let asks_for_help = name == "help"
        || following
            .clone()
            .take_while(|word| *word != "--")
            .any(|word| word == "--help" || word == "-h");
    let command = if name == "help" {
        let mut following = following;
        following
            .next()
            .and_then(|word| word.to_str())
            .map(str::to_owned)
    } else {
        Some(name.to_owned())
    };
    Located {
        lists: command.is_none(),
        asks_for_help,
        options,
        command,
        leading,
    }
}

enum Packaging {
    Bundled(StaticBundledPlugin),
    /// The backend that would load; its frontend comes from the same installation.
    Installed(Box<RegisteredPlugin>),
}

/// A plugin with commands.
pub struct Source {
    plugin_id: String,
    enabled: bool,
    /// It comes from a repository, whose commands take no word that the program or a plugin of
    /// the user has.
    of_repository: bool,
    commands: Vec<PluginCliCommandDeclaration>,
    packaging: Packaging,
}

impl Source {
    /// The commands themselves of a bundled plugin.
    fn registrations(&self) -> Result<Vec<StaticCliRegistration>, CliError> {
        match &self.packaging {
            Packaging::Bundled(plugin) => plugin
                .cli_registrations()
                .map_err(|error| CliError::PluginCli(error.to_string())),
            Packaging::Installed(_) => Ok(Vec::new()),
        }
    }
}

/// The plugins with commands, bundled and installed.
pub struct PluginCommands {
    selection: PluginSelection,
    sources: Vec<Source>,
    /// What is wrong with installed plugins that cannot be read, and may have any command.
    pub unreadable: Vec<String>,
}

/// Who runs the command of a launch.
pub enum Claim<'a> {
    /// The program itself, or nobody.
    Program,
    /// This plugin, with this declaration of the command.
    Plugin(&'a Source, &'a PluginCliCommandDeclaration),
    /// Nobody can.
    Unavailable(UnavailableCommand),
}

impl Located {
    /// The command, if a plugin may have it.
    pub fn word(&self) -> Option<&str> {
        let word = self.command.as_deref();
        word.filter(|word| !RESERVED.contains(word))
    }

    /// Whether every command is to be listed: for help, or because `root` has none of that name.
    pub fn lists(&self, root: &Command) -> bool {
        let word = self.command.as_deref();
        self.lists || word.is_some_and(|word| root.find_subcommand(word).is_none())
    }
}

/// The ids of those of `static_plugins`, with these `manifests`, that are enabled by default.
pub fn default_plugin_ids(
    static_plugins: &[StaticBundledPlugin],
    manifests: &[PluginManifest],
) -> Vec<String> {
    static_plugins
        .iter()
        .zip(manifests)
        .filter(|(plugin, _)| plugin.default_activation() == PluginDefaultActivation::Enabled)
        .map(|(_, manifest)| manifest.id.clone())
        .collect()
}

impl PluginCommands {
    /// Read the commands of the plugins that `config` selects from the manifests of
    /// `static_plugins` and of those installed in `roots`.
    pub fn read(
        config: &bcode_config::BcodeConfig,
        static_plugins: &[StaticBundledPlugin],
        roots: &PluginRoots,
    ) -> Result<Self, CliError> {
        let manifests = bcode_plugin::static_bundled_manifests(static_plugins)?;
        let defaults = default_plugin_ids(static_plugins, &manifests);
        let selection = bcode_config::plugin_selection_with_default_plugin_ids(config, &defaults);
        let mut ids = BTreeSet::new();
        let mut sources = Vec::new();
        for (plugin, manifest) in static_plugins.iter().zip(manifests) {
            ids.insert(manifest.id.clone());
            sources.push(Source {
                enabled: selection.is_enabled(&manifest.id),
                plugin_id: manifest.id,
                of_repository: false,
                commands: manifest.cli_commands,
                packaging: Packaging::Bundled(*plugin),
            });
        }
        let installed = roots.diagnose();
        for mut backend in installed.backends {
            // A bundled plugin comes before an installed one with its id, as its backend does.
            if ids.contains(&backend.manifest.id) {
                continue;
            }
            sources.push(Source {
                enabled: selection.is_enabled(&backend.manifest.id),
                plugin_id: backend.manifest.id.clone(),
                of_repository: (roots.repository.as_ref())
                    .is_some_and(|root| backend.manifest_path.starts_with(root)),
                commands: std::mem::take(&mut backend.manifest.cli_commands),
                packaging: Packaging::Installed(Box::new(backend)),
            });
        }
        sources.retain(|source| !source.commands.is_empty());
        let unreadable = installed
            .failures
            .into_iter()
            .filter(|(plugin_id, _)| {
                let known = plugin_id.as_ref();
                known.is_none_or(|id| !ids.contains(id) && selection.is_enabled(id))
            })
            .map(|(plugin_id, error)| {
                plugin_id.map_or_else(
                    || error.to_string(),
                    |plugin_id| format!("the plugin {plugin_id} cannot be read: {error}"),
                )
            })
            .collect();
        Ok(Self {
            selection,
            sources,
            unreadable,
        })
    }

    /// Whether a plugin of the user or of the program has the command `word`, enabled or not.
    fn users_have(&self, word: &str) -> bool {
        self.sources
            .iter()
            .filter(|source| !source.of_repository)
            .flat_map(|source| &source.commands)
            .any(|command| command.words().any(|name| name == word))
    }

    fn named(
        &self,
        word: &str,
        enabled: bool,
        root: &Command,
    ) -> Vec<(&Source, &PluginCliCommandDeclaration)> {
        let users_have = self.users_have(word);
        self.sources
            .iter()
            .filter(|source| source.enabled == enabled)
            .filter(|source| {
                !source.of_repository || !users_have && root.find_subcommand(word).is_none()
            })
            .flat_map(|source| source.commands.iter().map(move |command| (source, command)))
            .filter(|(_, command)| command.words().any(|name| name == word))
            // A plugin's command replaces the program's own of the same name, and takes no other
            // word from the program.
            .filter(|(_, command)| {
                root.find_subcommand(word)
                    .is_none_or(|own| own.get_name() == command.name)
            })
            .collect()
    }

    /// Who runs the command `word`, given the program's own commands in `root`.
    pub fn claim(&self, word: &str, root: &Command) -> Claim<'_> {
        match self.named(word, true, root).as_slice() {
            [] => self
                .named(word, false, root)
                .first()
                .map_or(Claim::Program, |(source, _)| {
                    Claim::Unavailable(UnavailableCommand::Disabled {
                        command: word.to_owned(),
                        plugin_id: source.plugin_id.clone(),
                    })
                }),
            [(source, command)] => Claim::Plugin(source, command),
            several => Claim::Unavailable(UnavailableCommand::Contested {
                command: word.to_owned(),
                plugins: several
                    .iter()
                    .map(|(source, _)| source.plugin_id.clone())
                    .collect(),
            }),
        }
    }

    /// `root` with the commands of every enabled plugin, for its help and for the message about a
    /// word that nobody knows. A plugin's command replaces the program's own of that name.
    pub fn list_in(&self, mut root: Command) -> Command {
        let disabled = self
            .sources
            .iter()
            .filter(|source| !source.enabled && !source.of_repository)
            .flat_map(|source| source.commands.iter().map(|command| command.name.as_str()))
            .collect::<BTreeSet<_>>();
        root = root.mut_subcommands(|command| {
            let hidden = disabled.contains(command.get_name());
            if hidden { command.hide(true) } else { command }
        });
        let mut taken = RESERVED
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<BTreeSet<_>>();
        for source in self.sources.iter().filter(|source| source.enabled) {
            for declaration in &source.commands {
                let command = stub(declaration, &root);
                let words = std::iter::once(command.get_name())
                    .chain(command.get_all_aliases())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let by_program = root
                    .find_subcommand(&declaration.name)
                    .is_some_and(|own| source.of_repository || own.get_name() != declaration.name);
                // Of plugins that have the same command, one lists it; running it names them all.
                if by_program
                    || words.iter().any(|word| {
                        taken.contains(word) || source.of_repository && self.users_have(word)
                    })
                {
                    continue;
                }
                taken.extend(words);
                root = with_command(root, command);
            }
        }
        root
    }

    /// `root` with the whole commands of the enabled bundled plugins, for documentation.
    pub fn compose_bundled(&self, mut root: Command) -> Result<Command, CliError> {
        let arguments = execution_mode_arguments(&root);
        for source in self.sources.iter().filter(|source| source.enabled) {
            for registration in source.registrations()? {
                let mut command = (registration.command)();
                if registration.invoke_with_execution.is_none() {
                    command = hide_execution_mode_help(command, &arguments);
                }
                root = with_command(root, command);
            }
        }
        Ok(root)
    }
}

/// The root arguments that carry a launch's execution mode.
pub fn execution_mode_arguments(root: &Command) -> Vec<Arg> {
    ["dangerously_bypass_all_permissions", "disable_all_tools"]
        .iter()
        .filter_map(|id| {
            root.get_arguments()
                .find(|argument| argument.get_id() == *id)
                .cloned()
        })
        .collect()
}

/// Hide execution-mode options from the help of a command that does not admit turns.
///
/// The options remain global so an invocation can still be diagnosed, without advertising them as
/// supported by commands such as `bcode machine` or `bcode session`. Adding hidden definitions
/// with the same ids keeps clap from propagating the visible root definitions into the command and
/// its subcommands.
pub fn hide_execution_mode_help(mut command: Command, arguments: &[Arg]) -> Command {
    for argument in arguments {
        if command
            .get_arguments()
            .any(|existing| existing.get_id() == argument.get_id())
        {
            continue;
        }
        command = command.arg(argument.clone().hide(true));
    }
    command
}

/// `root` with `command` in the place of its own command of that name.
fn with_command(root: Command, command: Command) -> Command {
    let name = command.get_name().to_owned();
    if root.find_subcommand(&name).is_some() {
        root.mut_subcommand(&name, |_| command)
    } else {
        root.subcommand(command)
    }
}

/// What the program knows of an installed plugin's command, for `root`.
fn stub(declaration: &PluginCliCommandDeclaration, root: &Command) -> Command {
    let aliases = declaration
        .aliases
        .iter()
        .filter(|alias| root.find_subcommand(alias).is_none())
        .cloned();
    let mut command = Command::new(declaration.name.clone())
        .aliases(aliases)
        .hide(declaration.hidden);
    if let Some(about) = &declaration.about {
        command = command.about(about.clone());
    }
    command
}

/// A plugin's command, parsed and ready to run.
pub struct Launch {
    /// The matches of the root, as for a command of the program.
    pub matches: ArgMatches,
    /// The command's name.
    pub name: String,
    /// Whether the daemon must run first.
    pub requires_daemon: bool,
    /// Whether the command admits agent turns, so that the execution mode flags apply to it.
    pub admits_execution: bool,
    run: Run,
}

enum Run {
    Bundled(StaticCliRegistration, ArgMatches),
    Installed(
        Box<LoadedPlugin>,
        ProductExtensions,
        classify_contract::CommandLine,
    ),
}

/// How parsing a plugin's command ended.
pub enum Parsed {
    /// It runs.
    Runs(Box<Launch>),
    /// Its library wrote help or an argument error; the launch ends with this status.
    Answered(u8),
}

impl PluginCommands {
    /// Parse `words` as a launch of `command` of `source`. Help and argument errors of the
    /// program's own parser exit the process.
    pub async fn parse(
        &self,
        source: &Source,
        command: &PluginCliCommandDeclaration,
        located: &Located,
        words: &[OsString],
        root: Command,
    ) -> Result<Parsed, CliError> {
        match &source.packaging {
            Packaging::Bundled(_) => {
                let registrations = source.registrations()?;
                let arguments = execution_mode_arguments(&root);
                let mut root = root;
                for registration in &registrations {
                    let mut command = (registration.command)();
                    if registration.invoke_with_execution.is_none() {
                        command = hide_execution_mode_help(command, &arguments);
                    }
                    root = with_command(root, command);
                }
                let matches = root.get_matches_from(words);
                let missing = || {
                    CliError::PluginCli(format!(
                        "the plugin {} does not have the command `{}` that its manifest names",
                        source.plugin_id, command.name
                    ))
                };
                let (name, own) = matches.subcommand().ok_or_else(missing)?;
                let registration = registrations
                    .into_iter()
                    .find(|registration| (registration.command)().get_name() == name)
                    .ok_or_else(missing)?;
                Ok(Parsed::Runs(Box::new(Launch {
                    name: name.to_owned(),
                    requires_daemon: (registration.requires_daemon)(own),
                    admits_execution: registration.invoke_with_execution.is_some(),
                    run: Run::Bundled(registration, own.clone()),
                    matches,
                })))
            }
            Packaging::Installed(backend) => {
                self.parse_installed(source, backend, command, located, words, root)
                    .await
            }
        }
    }

    async fn parse_installed(
        &self,
        source: &Source,
        backend: &RegisteredPlugin,
        command: &PluginCliCommandDeclaration,
        located: &Located,
        words: &[OsString],
        root: Command,
    ) -> Result<Parsed, CliError> {
        let damaged = |(reason, remedy): (String, &'static str)| UnavailableCommand::Damaged {
            command: command.name.clone(),
            plugin_id: source.plugin_id.clone(),
            reason,
            remedy,
        };
        let (leading, own) = words.split_at(located.leading);
        let line = classify_contract::CommandLine {
            program: words.first().map_or_else(
                || std::ffi::OsStr::new("bcode").into(),
                |word| word.as_os_str().into(),
            ),
            arguments: own.iter().map(|word| word.as_os_str().into()).collect(),
            global_options: cli_extension::global_options(&root),
        };
        // The options of the root before the command are the program's to parse. Its own parser
        // then reads those after the command from the library's answer, as if they stood here.
        let mut leading = leading.to_vec();
        leading.push(command.name.clone().into());
        let own = stub(command, &root);
        let root = with_command(root, own);
        root.clone().get_matches_from(&leading);
        let (plugin, extensions) = self.load(backend).await.map_err(damaged)?;
        let classified = call::<classify_contract::client::ClassifyEndpoint>(
            &extensions,
            cli_extension::CLASSIFY,
            &classify_contract::client::ClassifyRequest { line: line.clone() },
        )
        .await;
        let classified = match classified {
            Ok(classified) => classified,
            Err(reason) => {
                stop(&plugin);
                return Err(damaged((reason, "rebuild or update the plugin")).into());
            }
        };
        match classified {
            Classification::Answered { exit_code } => {
                stop(&plugin);
                Ok(Parsed::Answered(exit_code))
            }
            Classification::Runs {
                requires_daemon,
                admits_execution,
                global_options,
            } => {
                leading.extend(global_options.into_iter().map(OsString::from));
                Ok(Parsed::Runs(Box::new(Launch {
                    matches: root.get_matches_from(&leading),
                    name: command.name.clone(),
                    requires_daemon,
                    admits_execution,
                    run: Run::Installed(Box::new(plugin), extensions, line),
                })))
            }
        }
    }

    /// Load the frontend that was installed with `backend`, or say why not and what to do.
    async fn load(
        &self,
        backend: &RegisteredPlugin,
    ) -> Result<(LoadedPlugin, ProductExtensions), (String, &'static str)> {
        const REBUILD: &str = "rebuild or update the plugin";
        let failed = |error: bcode_plugin::PluginLoadError| (error.to_string(), REBUILD);
        let plugin_id = &backend.manifest.id;
        let frontend = bcode_plugin::frontends_installed_with(std::slice::from_ref(backend))
            .map_err(failed)?
            .remove(plugin_id)
            .ok_or_else(|| {
                (
                    "its frontend, which has the command, is not installed".to_owned(),
                    "install the plugin again",
                )
            })?
            .map_err(failed)?;
        let config = bcode_plugin_config::bind_shared_plugin_activations(
            &self.selection,
            [plugin_id.clone()],
            std::collections::BTreeMap::new(),
        )
        .remove(plugin_id)
        .unwrap_or_default();
        let plugin = bcode_plugin::load_registered_frontend_with_config(&frontend, config)
            .map_err(failed)?;
        let extensions = plugin
            .activate()
            .and_then(|()| plugin.frontend_extensions());
        let checked = match extensions {
            Ok(extensions) => match extensions.descriptor().await {
                Ok(descriptor) => descriptor
                    .unsupported_cli()
                    .map_or(Ok(extensions), |reason: FrontendLeftOutReason| {
                        Err((reason.to_string(), reason.remedy(false)))
                    }),
                Err(error) => Err((error.message, REBUILD)),
            },
            Err(error) => Err(failed(error)),
        };
        match checked {
            Ok(extensions) => Ok((plugin, extensions)),
            Err(reason) => {
                stop(&plugin);
                Err(reason)
            }
        }
    }
}

/// Stop a frontend whose command ended. The command's own result stands.
fn stop(plugin: &LoadedPlugin) {
    if let Err(error) = plugin.deactivate() {
        tracing::warn!(plugin_id = %plugin.manifest().id, %error, "plugin did not stop");
    }
}

/// Call one operation of a command line contract.
async fn call<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    extensions: &ProductExtensions,
    contract: &'static str,
    request: &E::Request,
) -> Result<E::Response, String> {
    let frame = cli_extension::request_frame::<E>(request)
        .map_err(|_| "the call to the plugin cannot be encoded".to_owned())?;
    let answer = extensions
        .invoke(contract, frame)
        .await
        .map_err(|error| error.message)?;
    cli_extension::decode_response_frame::<E>(&answer)
        .map_err(|_| "the plugin's answer cannot be read".to_owned())
}

impl Launch {
    /// Release an installed frontend that will not run after a rejected launch.
    pub fn release(&self) {
        if let Run::Installed(plugin, ..) = &self.run {
            stop(plugin);
        }
    }

    /// Run the command, under `execution` if the launch asked for a mode.
    pub async fn run(
        self,
        execution: Option<StaticCliExecution>,
    ) -> Result<StaticCliOutcome, CliError> {
        match self.run {
            Run::Bundled(registration, matches) => {
                match (execution, registration.invoke_with_execution) {
                    (Some(execution), Some(invoke)) => invoke(matches, execution),
                    _ => (registration.invoke)(matches),
                }
                .await
                .map_err(CliError::PluginCli)
            }
            Run::Installed(plugin, extensions, line) => {
                let ended = invoke_installed(&extensions, line, execution).await;
                stop(&plugin);
                ended
            }
        }
    }
}

async fn invoke_installed(
    extensions: &ProductExtensions,
    line: classify_contract::CommandLine,
    execution: Option<StaticCliExecution>,
) -> Result<StaticCliOutcome, CliError> {
    let state = bcode_plugin_sdk::process_state::contract::State::of(
        bcode_process_state::snapshot(),
        bcode_ipc::host_program(),
    )
    .map_err(|_| CliError::PluginCli("the process state cannot be encoded".to_owned()))?;
    let outcome = call::<invoke_contract::client::InvokeEndpoint>(
        extensions,
        cli_extension::INVOKE,
        &invoke_contract::client::InvokeRequest {
            invocation: invoke_contract::Invocation {
                line,
                execution: execution.map(Into::into),
                state,
            },
        },
    )
    .await
    .map_err(CliError::PluginCli)?;
    match outcome {
        Outcome::Completed {
            exit_code,
            host_action,
        } => Ok(StaticCliOutcome {
            exit_code,
            host_action: host_action.map(Into::into),
        }),
        Outcome::Failed { message } => Err(CliError::PluginCli(message)),
        // The library's panic hook wrote why. Going on here ends the program as a panic of a
        // bundled command does.
        Outcome::Panicked => std::panic::resume_unwind(Box::new("a plugin's command panicked")),
    }
}

#[cfg(test)]
mod tests;
