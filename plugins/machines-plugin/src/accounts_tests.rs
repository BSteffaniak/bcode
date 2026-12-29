//! With a plugin that is not there and directories as machines.
use super::*;
use crate::{
    credentials::Secret,
    fleet::Fleet,
    sign_ins::place::{
        Placed,
        tests::{Agent, Both, SECRET},
    },
};

fn config(text: &str) -> MachinesConfig {
    Settings::of(text).unplaced(None).expect("settings")
}

#[tokio::test]
async fn each_account_tells_where_it_is_and_the_one_command_that_is_missing() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let (agent, fleet) = (Agent::default(), Fleet::new(["web"]));
    let both = Both::new(&agent, &fleet);
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let web = crate::find::tests::machine("web", "web");
    let record = Record {
        sign_ins: [(
            "agent-key".to_owned(),
            Placed {
                way: Some(Way::Copy),
                mark: "copy-one-".to_owned(),
                renew_by: None,
            },
        )]
        .into(),
        ..Record::default()
    };
    record::save(provider, &web, &record).expect("saved");

    let list = collect(&providers, config(""), false).await.expect("list");
    let [account] = &list.accounts[..] else {
        panic!("{list:?}");
    };
    assert_eq!(account.state, AccountState::SignedIn);
    assert_eq!(account.machines[0].name, "web");
    assert_eq!(account.machines[0].works, None);
    let fix = Some("bcode accounts allow agent-key");
    assert_eq!(account.fix.as_deref(), fix);
    let text = text_of(account, false);
    assert!(text.contains("web (copy)") && text.contains("allow agent-key"));
    // One that was made on a machine and is kept for the others.
    assert!(text_of(account, true).contains("`bcode accounts forget agent-key` takes it back"));
    let json = serde_json::to_string(&list).expect("json");
    assert!(!json.contains(SECRET));

    // Once it is allowed, nothing is missing.
    consent::allow(["agent-key".to_owned()]).expect("allowed");
    let list = collect(&providers, config(""), false).await.expect("list");
    assert_eq!(
        (&list.accounts[0].missing, &list.accounts[0].fix),
        (&None, &None)
    );
    // Nothing was placed there, so it does not work.
    let checked = collect(&providers, config(""), true).await.expect("list");
    assert_eq!(checked.accounts[0].machines[0].works, None);
}

#[test]
fn a_token_of_an_earlier_version_is_told_without_its_secret() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    assert_eq!(token(Slot::Github, &[]), Ok(None));
    let secret = Secret {
        token: "gho_0123456789abcdefABCD".to_owned(),
        account: Some("me".to_owned()),
    };
    Slot::Github.save(&secret).expect("saved");
    let told = token(Slot::Github, &[]).expect("told").expect("a token");
    assert_eq!(told.account.as_deref(), Some("me"));
    assert!(!format!("{told:?}").contains("gho_"));
}
