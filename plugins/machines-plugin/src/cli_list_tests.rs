use super::*;
use crate::find::tests::{Fake, Fakes, machine};

#[tokio::test]
async fn a_list_that_may_not_be_whole_fails() {
    let mut stopped = machine("b", "web");
    stopped.state = MachineState::Stopped;
    let works = Fake {
        machines: vec![stopped],
        ..Fake::default()
    };
    let fails = Fake {
        fails: Some("API rate limit exceeded"),
        ..Fake::default()
    };
    let not_set_up = Fake {
        not_set_up: true,
        ..Fake::default()
    };
    for (other, is_whole) in [(fails, false), (not_set_up, true)] {
        let fakes = Fakes::new([("one", other), ("two", works.clone())]);
        for json in [true, false] {
            let providers = fakes.providers();
            assert_eq!(list(&providers, json).await.is_ok(), is_whole);
            assert_eq!(sessions(&providers, None, json).await.is_ok(), is_whole);
        }
    }
}
