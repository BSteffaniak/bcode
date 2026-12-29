use super::*;
use crate::find::tests::{Access, Fake, Fakes, machine};

fn which(words: &[&str]) -> Which {
    let words: Vec<_> = words.iter().map(|word| (*word).to_owned()).collect();
    Which::new(&words, words.is_empty())
}

async fn chosen(fakes: &Fakes, words: &[&str]) -> Result<Vec<String>, String> {
    let providers = fakes.providers();
    let chosen = choose(&providers, &which(words)).await.found()?;
    let names = chosen.machines.iter().map(|one| {
        let provider = &one.provider.info.provider_id;
        format!("{provider}/{}", one.machine.name)
    });
    Ok(names.collect())
}

fn two_providers() -> Fakes {
    let with = |names: &[&str]| Fake {
        machines: names.iter().map(|name| machine(name, name)).collect(),
        ..Fake::default()
    };
    Fakes::new([
        ("one", with(&["bm10", "bm2", "web"])),
        ("two", with(&["bm3", "api"])),
    ])
}

#[test]
fn patterns_mean_names() {
    for (pattern, name, fit) in [
        ("*", "", true),
        ("bm*", "bm12", true),
        ("bm*", "abm1", false),
        ("*m?", "bm12", false),
        ("b*1*", "bm12", true),
        ("b?", "bü", true),
        ("bm", "bm1", false),
    ] {
        assert_eq!(fits(pattern, name), fit, "{pattern} {name}");
    }
}

#[tokio::test]
async fn several_machines_are_named_at_once_and_each_is_meant_once() {
    let fakes = two_providers();
    let bm = || Ok(vec!["one/bm2".into(), "two/bm3".into(), "one/bm10".into()]);
    assert_eq!(chosen(&fakes, &["bm*"]).await, bm());
    assert_eq!(chosen(&fakes, &["bm2,bm*", "bm3"]).await, bm());
    assert_eq!(
        chosen(&fakes, &["two/*"]).await,
        Ok(vec!["two/api".into(), "two/bm3".into()])
    );
    assert_eq!(chosen(&fakes, &[]).await.expect("all").len(), 5);
}

#[tokio::test]
async fn nothing_is_done_when_a_named_machine_is_not_there() {
    let fakes = two_providers();
    let error = chosen(&fakes, &["web", "wbe"]).await.expect_err("missing");
    assert!(error.contains("no machine is called wbe") && error.contains("Nothing was done"));
    let error = chosen(&fakes, &["bm2", "x*"]).await.expect_err("missing");
    assert!(error.contains("no machine's name fits x*"));
    // Neither beside a pattern.
    let error = chosen(&fakes, &["wbe", "bm*"]).await.expect_err("missing");
    assert_eq!(error, "no machine is called wbe\nNothing was done.");
}

#[tokio::test]
async fn one_that_fails_stops_none_of_the_others() {
    let fakes = two_providers();
    let providers = fakes.providers();
    let done = std::sync::Mutex::new(Vec::new());
    let done = &done;
    let result = choose(&providers, &which(&["bm*"]))
        .await
        .each(|_, machine| {
            Box::pin(async move {
                if machine.name == "bm3" {
                    return Err("it does not want to".to_owned());
                }
                done.lock().expect("done").push(machine.name);
                Ok(String::new())
            })
        })
        .await;
    assert_eq!(result, Err("it failed on 1 of 3 machines".to_owned()));
    assert_eq!(done.lock().expect("done").len(), 2);
}

#[tokio::test]
async fn a_computer_that_only_seems_off_is_not_left_out() {
    let own = Fake {
        machines: ["off", "on", "unknown"]
            .map(|name| machine(name, name))
            .into(),
        access: Access::Own,
        lists: Some(MachineState::Stopped),
        fails_for: Some("unknown"),
        ..Fake::default()
    };
    let fakes = Fakes::new([("one", own)]);
    fakes.set("off", MachineState::Stopped);
    let providers = fakes.providers();
    let which = Which::new(&[], true);
    let all = choose(&providers, &which).await.found().expect("found");
    let all = all.in_state(&which, &[MachineState::Running]).await;
    let names: Vec<_> = all.machines.iter().map(|one| &*one.machine.name).collect();
    assert_eq!(names, ["on"]);
    assert_eq!(all.machines[0].machine.state, MachineState::Running);
    assert!(
        matches!(&all.problems[..], [one] if one.contains("unknown") && one.contains("no answer")),
        "{:?}",
        all.problems
    );
}
