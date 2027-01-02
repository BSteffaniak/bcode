//! New machines that have a layer from before its script changed.
use super::queue_tests::{change, homes, left, start, tasks};
use super::several_tests::does_with;
use super::*;
use crate::{
    find::tests::{Fakes, machine},
    fleet::Fleet,
    placement::starts::State,
};

/// The layer `web`, which needs `tool`. Each notes its run and leaves something.
fn settings(tool: &str, web: &str) -> Settings {
    Settings::of(&format!(
        "inherit = false\nprofile = \"dev\"\n\
         [layers.tool]\nrun = '''echo tool >>ran; {tool}'''\nkeeps = [\"tool\"]\n\
         [layers.web]\nneeds = [\"tool\"]\nrun = '''echo web >>ran; {web}'''\nkeeps = [\"web\"]\n\
         [profiles.dev]\nlayers = [\"web\"]"
    ))
}

/// A machine for a task, which is to be set up. It has the layer `tool` of these settings, if any.
async fn made(has: Option<&Settings>) -> (Fleet, Fakes) {
    let fleet = homes(["web"]);
    let mut fakes = fleet.fakes();
    fakes.plugins.get_mut("one").expect("one").machines = vec![machine("web", "web")];
    if let Some(has) = has {
        let words = ["apply", "web", "--with", "tool"];
        assert_eq!(does_with(has, &fakes, &words).await, Ok(()));
        fleet.write("web", "ran", "");
    }
    left("web", State::Made, |start| {
        start.set_up = Some(SetUp {
            record: Some(Record {
                profile: Some("dev".to_owned()),
                ..Record::default()
            }),
            ..SetUp::default()
        });
        start.wanted.as_mut().expect("wanted").no_setup = false;
    });
    (fleet, fakes)
}

fn ran(fleet: &Fleet) -> String {
    std::fs::read_to_string(fleet.home("web").join("ran")).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_login_shell_prints_hides_no_outdated_layer() {
    let older = settings("echo older >tool", "echo web >web");
    let (fleet, fakes) = made(Some(&older)).await;
    let words = ["apply", "web", "--with", "web"];
    assert_eq!(does_with(&older, &fakes, &words).await, Ok(()));
    // Such as the title of the window.
    let profile = std::fs::read_to_string(fleet.home("web").join(".profile")).expect("profile");
    fleet.write("web", ".profile", &format!("{profile}\nprintf title\n"));
    fleet.write("web", "ran", "");
    let newer = settings("echo newer >tool", "echo web >web");
    let (_, layers) = wanted_layers(&newer, Some("dev"), Vec::new()).expect("layers");
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let done = layers::apply(provider, &machine("web", "web"), &layers, layers::Run::New).await;
    assert_eq!(done, Ok(()));
    assert_eq!(ran(&fleet), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_for_which_memory_ran_out_is_not_begun_again_on_that_size() {
    let (fleet, mut fakes) = made(None).await;
    std::fs::create_dir(fleet.home("web").join("proc")).expect("proc");
    let proc = fleet.home("web").join("proc").display().to_string();
    let one = fakes.plugins.get_mut("one").expect("one");
    let sees =
        format!("BCODE_PROC='{proc}' BCODE_CGROUP='{proc}'; export BCODE_PROC BCODE_CGROUP; ");
    one.reach[1].insert_str(0, &sees);
    let has = |kb: &str| fleet.write("web", "proc/meminfo", &format!("MemTotal: {kb} kB\n"));
    has("8000000");
    fleet.write("web", "proc/vmstat", "oom_kill 3\n");
    // As a build tool does whose compiler was killed.
    let killed =
        "echo tool >tool; [ -e enough ] || { echo \"oom_kill 4\" >proc/vmstat; exit 101; }";
    let settings = settings(killed, "echo web >web");
    for _ in 0..3 {
        assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
        // So much time went by that it may be tried again.
        change("web", |start| start.tried = start.tried.saturating_sub(100));
    }
    let apply = ["apply", "web", "--with", "web"];
    assert!(does_with(&settings, &fakes, &apply).await.is_err());
    assert_eq!(ran(&fleet), "tool\n", "it runs once");
    let told = start("web").note.expect("note");
    for says in [
        "memory ran out on web, which has 8.2 GB. It is not tried again until the machine has more \
         memory. `bcode machine size web SIZE` gives it more",
        "`bcode machine apply web --with tool --again`",
    ] {
        assert!(told.contains(says), "{told}");
    }

    // With more, it goes on where it was.
    fleet.write("web", "enough", "");
    let go_on = ["queue", "start", "web"];
    assert!(does_with(&settings, &fakes, &go_on).await.is_err());
    has("16000000");
    assert_eq!(does_with(&settings, &fakes, &go_on).await, Ok(()));
    assert_eq!(ran(&fleet), "tool\ntool\nweb\n");
    assert_eq!(tasks(&fleet, "web"), "Do it.\n");
}
