//! What a new machine waits for.
use super::place_tests::{seller, size};
use super::several_tests::exits_with;
use super::*;
use crate::{
    find::tests::{Fake, Fakes},
    fleet::Fleet,
    stores::tests::{FILES, Files},
};

/// Takes tasks.
const BCODE: &str = r#"#!/bin/sh
case "$*" in
*--help*) ;;
"session start "*)
    cat >"$HOME/task"
    echo '{"session_id":"6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10"}' ;;
esac
"#;

#[tokio::test(flavor = "multi_thread")]
async fn what_does_not_need_each_other_is_done_at_once() {
    // It is named after the checkout that this runs in.
    let name = free_name(origin().await.as_deref(), |_| false);
    let mut fleet = Fleet::new([&*name]);
    fleet.program(&name, "bcode", BCODE);
    let mut reach = std::mem::take(&mut fleet.fake.reach);
    reach[1] = format!("sleep 0.5; {}", reach[1]);
    let store = record::directory().with_file_name("store");
    std::fs::create_dir_all(store.join("work")).expect("directory");
    FILES.get_or_init(|| Files(store));
    let one = Fake {
        reach,
        delay: Duration::from_millis(300),
        ..seller(vec![size("a", 4, 0.1)])
    };
    let two = Fake {
        delay: Duration::from_millis(300),
        ..seller(vec![size("a", 4, 0.5)])
    };
    let fakes = Fakes::new([("one", one), ("two", two)]);
    timing::begin();
    let words = ["create", "--task", "Do it."];
    let done = exits_with(&Settings::default(), &fakes, &words).await;
    assert_eq!(done, Ok(0));
    for (one, other) in [("places", "machines"), ("Bcode", "settings")] {
        assert!(timing::overlap(one, other), "{one} and {other}");
    }
    assert!(!timing::overlap("credentials", "create"), "it may fail");
    timing::tell();
}
