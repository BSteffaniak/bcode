use super::*;

fn words(words: &[&str]) -> Vec<OsString> {
    std::iter::once("bcode")
        .chain(words.iter().copied())
        .map(Into::into)
        .collect()
}

fn declaration(name: &str, aliases: &[&str]) -> PluginCliCommandDeclaration {
    PluginCliCommandDeclaration {
        name: name.to_owned(),
        aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
        about: Some(format!("About {name}")),
        hidden: false,
    }
}

fn installed(plugin_id: &str, enabled: bool, command: PluginCliCommandDeclaration) -> Source {
    let manifest = format!(
        "id = '{plugin_id}'\nname = 'Test'\nversion = '1.0.0'\n\
         [runtime]\ntype = 'native'\nabi_version = 5\nlibrary = 'test'\n"
    );
    Source {
        plugin_id: plugin_id.to_owned(),
        enabled,
        of_repository: false,
        commands: vec![command],
        packaging: Packaging::Installed(Box::new(RegisteredPlugin {
            manifest_path: std::path::PathBuf::new(),
            manifest: toml::from_str(&manifest).unwrap(),
            library_path: None,
        })),
    }
}

fn commands(sources: Vec<Source>) -> PluginCommands {
    PluginCommands {
        selection: PluginSelection::default(),
        sources,
        unreadable: Vec::new(),
    }
}

/// The plugin with the command `word`, or why nobody runs it.
fn claimed(commands: &PluginCommands, word: &str) -> String {
    match commands.claim(word, &crate::root_command()) {
        Claim::Program => "program".to_owned(),
        Claim::Plugin(source, command) => format!("{} {}", source.plugin_id, command.name),
        Claim::Unavailable(reason) => reason.to_string(),
    }
}

#[test]
fn execution_mode_help_is_hidden_only_when_the_command_does_not_admit_turns() {
    let root = crate::root_command();
    let mut visible = with_command(
        root.clone(),
        Command::new("probe").subcommand(Command::new("child").about("Child help")),
    );
    visible.build();
    let help = visible
        .find_subcommand_mut("probe")
        .expect("probe")
        .render_help()
        .to_string();
    assert!(
        help.contains("--dangerously-bypass-all-permissions"),
        "{help}"
    );
    assert!(help.contains("--disable-all-tools"), "{help}");

    let hidden = hide_execution_mode_help(
        Command::new("probe").subcommand(Command::new("child").about("Child help")),
        &execution_mode_arguments(&root),
    );
    let mut hidden = with_command(root, hidden);
    let matches = hidden
        .try_get_matches_from_mut(["bcode", "probe", "child", "--yolo"])
        .expect("hidden flags remain accepted for the diagnostic");
    assert!(matches.get_flag("dangerously_bypass_all_permissions"));
    hidden.build();
    let probe = hidden.find_subcommand_mut("probe").expect("probe");
    let probe_help = probe.render_help().to_string();
    let child_help = probe
        .find_subcommand_mut("child")
        .expect("child")
        .render_help()
        .to_string();
    for help in [probe_help, child_help] {
        assert!(
            !help.contains("--dangerously-bypass-all-permissions")
                && !help.contains("--yolo")
                && !help.contains("--disable-all-tools")
                && !help.contains("--no-tools"),
            "{help}"
        );
    }
}

#[test]
fn the_command_is_found_behind_the_programs_options() {
    for (line, word, leading, lists) in [
        (&["usage", "--json"][..], Some("usage"), 1, false),
        (&["--context", "usage", "read"], Some("read"), 3, false),
        (
            &["--context=x", "--yolo", "read", "--", "x"],
            Some("read"),
            3,
            false,
        ),
        (&["help", "read"], Some("read"), 1, false),
        (&["help"], None, 1, true),
        (&["--help", "read"], None, 3, true),
        (&["-h"], None, 2, true),
        (&["--version"], None, 2, false),
        (&[], None, 1, false),
        // The program keeps these.
        (&["server", "run"], None, 1, false),
        (&["help", "plugin"], None, 1, false),
    ] {
        let located = locate(&words(line));
        assert_eq!(located.word(), word, "{line:?}");
        assert_eq!(located.leading, leading, "{line:?}");
        let root = crate::root_command()
            .subcommand(clap::Command::new("usage"))
            .subcommand(clap::Command::new("read"));
        assert_eq!(located.lists(&root), lists, "{line:?}");
    }
    let located = locate(&words(&["nobody"]));
    assert!(located.lists(&crate::root_command()));
}

#[test]
fn a_command_belongs_to_its_one_enabled_plugin() {
    let plugins = commands(vec![
        installed("a", true, declaration("one", &["uno", "session"])),
        installed("b", true, declaration("two", &["zwei"])),
        installed("c", true, declaration("deux", &["two"])),
        installed("d", false, declaration("three", &[])),
        installed("e", true, declaration("worktree", &[])),
        installed("f", false, declaration("one", &[])),
    ]);
    assert_eq!(claimed(&plugins, "one"), "a one");
    assert_eq!(claimed(&plugins, "uno"), "a one");
    assert_eq!(claimed(&plugins, "zwei"), "b two");
    assert_eq!(claimed(&plugins, "deux"), "c deux");
    assert_eq!(
        claimed(&plugins, "two"),
        "the command `two` is contributed by the plugins b and c; disable all but one of them"
    );
    assert_eq!(
        claimed(&plugins, "three"),
        "the command `three` belongs to the plugin d, which is disabled"
    );
    // A plugin replaces a command of the program by its name, and takes no other with an alias.
    assert_eq!(claimed(&plugins, "worktree"), "e worktree");
    assert_eq!(claimed(&plugins, "session"), "program");
    assert_eq!(claimed(&plugins, "nobody"), "program");
}

#[test]
fn help_lists_enabled_plugins_and_survives_their_conflicts() {
    let plugins = commands(vec![
        installed("a", true, declaration("one", &["plugin"])),
        installed("b", true, declaration("two", &[])),
        installed("c", true, declaration("two", &[])),
        installed("d", true, declaration("server", &[])),
        installed("e", false, declaration("worktree", &[])),
    ]);
    let mut root = plugins.list_in(crate::root_command());
    root.build();
    let help = root.render_help().to_string();
    assert!(help.contains("About one"), "{help}");
    assert_eq!(help.matches("About two").count(), 1, "{help}");
    assert!(!help.contains("About server"), "{help}");
    assert!(!help.contains("  worktree"), "{help}");
}

#[test]
fn a_plugin_of_a_repository_takes_no_command_from_anyone() {
    let theirs = |enabled, name, alias| Source {
        of_repository: true,
        ..installed("theirs", enabled, declaration(name, &[alias]))
    };
    let of_users = || installed("users", true, declaration("greet", &["hi"]));
    let alone = commands(vec![theirs(true, "new", "n")]);
    assert_eq!(claimed(&alone, "new"), "theirs new");
    assert_eq!(claimed(&alone, "n"), "theirs new");

    for enabled in [true, false] {
        for (name, alias) in [("worktree", "n"), ("new", "worktree")] {
            let plugins = commands(vec![theirs(enabled, name, alias)]);
            assert_eq!(claimed(&plugins, "worktree"), "program", "{name}");
            let mut root = plugins.list_in(crate::root_command());
            root.build();
            let own = root.find_subcommand("worktree").unwrap();
            assert_ne!(own.get_about().unwrap().to_string(), "About worktree");
            assert!(!own.is_hide_set());
        }
        for (name, alias) in [("greet", "n"), ("hi", "n"), ("new", "greet"), ("new", "hi")] {
            let plugins = commands(vec![of_users(), theirs(enabled, name, alias)]);
            for word in ["greet", "hi"] {
                assert_eq!(claimed(&plugins, word), "users greet", "{name} {alias}");
            }
            let root = plugins.list_in(crate::root_command());
            let listed = root.find_subcommand("hi").unwrap();
            assert_eq!(listed.get_about().unwrap().to_string(), "About greet");
        }
    }
    // Nor one of a disabled plugin of the user.
    let disabled = installed("users", false, declaration("greet", &[]));
    let plugins = commands(vec![disabled, theirs(true, "greet", "n")]);
    assert!(claimed(&plugins, "greet").contains("belongs to the plugin users"));
}
