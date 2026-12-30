use super::*;
use crate::store::PluginName;

const LIBRARY: &str = "example.hello/backend/a-b/library";

struct Checkout {
    directory: tempfile::TempDir,
}

impl Checkout {
    fn new() -> Self {
        let clone = Self {
            directory: tempfile::tempdir().unwrap(),
        };
        clone.write(LIBRARY, "library");
        clone.write("example.hello/backend/a-b/plugin.toml", "declaration");
        clone
    }

    fn root(&self) -> PathBuf {
        self.directory.path().join("repository")
    }

    fn state(&self) -> PathBuf {
        self.directory.path().join("state")
    }

    fn write(&self, name: &str, text: &str) {
        let file = self.root().join(".bcode/plugins").join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn repository(&self) -> Repository {
        Repository::at(&self.root()).unwrap().unwrap()
    }

    fn standing(&self, policy: Policy) -> Standing {
        standing_at(&self.root(), policy, &self.state())
    }

    fn candidate(&self) -> Candidate {
        Candidate::of(&self.repository(), &self.state()).unwrap()
    }

    fn approve(&self) {
        let named = PluginName {
            id: "example.hello".to_owned(),
            name: "Hello".to_owned(),
            version: "1.0.0".to_owned(),
        };
        self.candidate().approve(vec![named]).unwrap();
    }

    /// Where the plugins load from under `ask`, or whether the approval is outdated.
    fn asked(&self) -> Result<PathBuf, bool> {
        match self.standing(Policy::Ask) {
            Standing::Loads { root, .. } => Ok(root),
            Standing::Unanswered { changed, .. } => Err(changed),
            other => panic!("{other:?}"),
        }
    }

    /// The directory of the answer.
    fn place(&self) -> PathBuf {
        let places = self.state().join("repository-plugins");
        let mut places = std::fs::read_dir(places).unwrap();
        places.next().unwrap().unwrap().path()
    }
}

#[test]
fn each_policy_decides_without_an_answer() {
    let clone = Checkout::new();
    assert_eq!(clone.asked(), Err(false));
    assert!(matches!(clone.standing(Policy::Never), Standing::Refused));
    let Standing::Loads { root, .. } = clone.standing(Policy::Allow) else {
        panic!("not loaded");
    };
    assert_eq!(root, clone.repository().directory());
    // To look at it recorded nothing.
    assert!(!clone.state().exists());
}

#[test]
fn what_was_approved_loads_from_a_private_copy() {
    let clone = Checkout::new();
    clone.approve();
    let root = clone.asked().unwrap();
    assert!(root.starts_with(clone.state()));
    assert_eq!(
        std::fs::read_to_string(root.join(LIBRARY)).unwrap(),
        "library"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: PathBuf| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(root.join(LIBRARY)), 0o600);
        assert_eq!(mode(root.join("example.hello")), 0o700);
        assert_eq!(mode(clone.place()), 0o700);
        assert_eq!(mode(clone.place().join("answer.json")), 0o600);
    }

    // The policy of the user comes first.
    assert!(matches!(clone.standing(Policy::Never), Standing::Refused));
}

#[test]
fn every_change_asks_again() {
    let clone = Checkout::new();
    let plugins = clone.root().join(".bcode/plugins");
    let library = plugins.join(LIBRARY);
    let changes: [(&str, &dyn Fn()); 4] = [
        ("changed", &|| std::fs::write(&library, "other").unwrap()),
        ("added", &|| clone.write("example.more/x", "x")),
        ("removed", &|| std::fs::remove_file(&library).unwrap()),
        ("renamed", &|| {
            std::fs::rename(&library, library.with_file_name("moved")).unwrap();
        }),
    ];
    for (name, change) in changes {
        clone.write(LIBRARY, "library");
        clone.approve();
        assert!(clone.asked().is_ok(), "{name}");
        change();
        assert_eq!(clone.asked(), Err(true), "{name}");
        let _ = std::fs::remove_dir_all(plugins.join("example.more"));
        let _ = std::fs::remove_file(library.with_file_name("moved"));
    }

    // The files that were approved are approved again when they are back.
    clone.write(LIBRARY, "library");
    clone.approve();
    clone.write(LIBRARY, "other");
    assert_eq!(clone.asked(), Err(true));
    clone.write(LIBRARY, "library");
    assert!(clone.asked().is_ok());
}

#[test]
fn a_file_swapped_after_the_check_does_not_load() {
    let clone = Checkout::new();
    // While the question is open: what was shown is approved, not what is there by now.
    let shown = clone.candidate();
    clone.write(LIBRARY, "swapped");
    assert_eq!(
        std::fs::read_to_string(shown.root().join(LIBRARY)).unwrap(),
        "library"
    );
    shown.approve(Vec::new()).unwrap();
    assert_eq!(clone.asked(), Err(true));

    // After the decision to load.
    clone.write(LIBRARY, "library");
    let root = clone.asked().unwrap();
    clone.write(LIBRARY, "swapped");
    assert_eq!(
        std::fs::read_to_string(root.join(LIBRARY)).unwrap(),
        "library"
    );
}

#[cfg(unix)]
#[test]
fn links_count_as_what_they_lead_to() {
    let clone = Checkout::new();
    let outside = clone.directory.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("library"), "linked").unwrap();
    let link = clone.root().join(".bcode/plugins/example.linked");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    clone.approve();
    let copied = clone.asked().unwrap().join("example.linked");
    assert!(!copied.is_symlink());
    std::fs::write(outside.join("library"), "other").unwrap();
    assert_eq!(clone.asked(), Err(true));
    assert_eq!(
        std::fs::read_to_string(copied.join("library")).unwrap(),
        "linked"
    );

    // A cycle ends.
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(clone.root().join(".bcode/plugins"), &link).unwrap();
    assert!(matches!(
        clone.standing(Policy::Ask),
        Standing::Unreadable { .. }
    ));
}

#[test]
fn never_for_one_repository_holds_for_whatever_it_becomes() {
    let clone = Checkout::new();
    clone.approve();
    store::refuse(&clone.state(), clone.repository().directory()).unwrap();
    clone.write(LIBRARY, "other");
    for policy in [Policy::Ask, Policy::Allow, Policy::Never] {
        assert!(matches!(clone.standing(policy), Standing::Refused));
    }
    // The approved copy is gone with the approval.
    assert_eq!(std::fs::read_dir(clone.place()).unwrap().count(), 1);
}

#[test]
fn a_forgotten_answer_is_asked_for_again() {
    let clone = Checkout::new();
    let directory = clone.repository().directory().to_owned();
    assert!(!store::forget(&clone.state(), &directory).unwrap());
    clone.approve();
    assert!(store::forget(&clone.state(), &directory).unwrap());
    assert_eq!(clone.asked(), Err(false));
    assert_eq!(std::fs::read_dir(clone.place()).unwrap().count(), 0);
}

#[test]
fn an_answer_that_cannot_be_trusted_is_none() {
    let clone = Checkout::new();
    clone.approve();
    let copied = clone.asked().unwrap().join(LIBRARY);
    std::fs::write(copied, "damaged").unwrap();
    assert_eq!(clone.asked(), Err(false));
    // To approve the same files again replaces the damaged copy.
    clone.approve();
    assert!(clone.asked().is_ok());

    let answer = clone.place().join("answer.json");
    let text = std::fs::read_to_string(&answer).unwrap();
    for damaged in ["", "{}", &text.replace("approved", "always")] {
        std::fs::write(&answer, damaged).unwrap();
        assert_eq!(clone.asked(), Err(false), "{damaged}");
    }
    std::fs::write(&answer, &text).unwrap();
    assert!(clone.asked().is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let open = std::fs::Permissions::from_mode(0o777);
        std::fs::set_permissions(clone.place(), open).unwrap();
        assert_eq!(clone.asked(), Err(false));
    }
}

#[test]
fn an_answer_is_about_one_directory() {
    let clone = Checkout::new();
    clone.approve();
    let moved = clone.directory.path().join("moved");
    std::fs::rename(clone.root(), &moved).unwrap();
    assert!(matches!(
        standing_at(&moved, Policy::Ask, &clone.state()),
        Standing::Unanswered { changed: false, .. }
    ));
}

#[test]
fn a_question_leaves_nothing_behind() {
    let clone = Checkout::new();
    drop(clone.candidate());
    assert_eq!(std::fs::read_dir(clone.place()).unwrap().count(), 0);
}

#[test]
fn a_repository_without_plugins_has_no_question() {
    let clone = Checkout::new();
    let plugins = clone.root().join(".bcode/plugins");
    std::fs::remove_dir_all(plugins.join("example.hello")).unwrap();
    // What no plugin is discovered in is not worth a question either.
    std::fs::write(plugins.join(".gitkeep"), "").unwrap();
    assert!(matches!(clone.standing(Policy::Ask), Standing::Absent));
    std::fs::remove_dir_all(&plugins).unwrap();
    assert!(matches!(clone.standing(Policy::Ask), Standing::Absent));
}

#[test]
fn processes_differ_when_their_repository_plugins_do() {
    let clone = Checkout::new();
    let mut config = BcodeConfig::default();
    let identity = |config: &BcodeConfig| clone.standing(Policy::Ask).identity(config);
    clone.approve();
    assert_eq!(identity(&config), "");
    config.plugins.enabled.insert("example.hello".to_owned());
    let first = identity(&config);
    assert_ne!(first, "");
    clone.write(LIBRARY, "other");
    assert_eq!(identity(&config), "");
    clone.approve();
    assert!(![String::new(), first].contains(&identity(&config)));
}
