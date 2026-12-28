#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What every place for an auth broker has to do, as one check for all of them.
//!
//! A plugin calls [`check`] in a test of its own, with a stand-in for its service.

use bcode_broker_models::{
    PlaceApplyRequest, PlaceFile, PlacePlanRequest, PlaceReachRequest, PlaceRequest, PlaceState,
    place,
};
use bmux_plugin_sdk::author::Error;
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{io::AsyncWriteExt as _, process::Command};

/// How long a stand-in may take for what it does in the background.
const LIMIT: Duration = Duration::from_secs(20);

type Checked<T = ()> = Result<T, String>;

fn told<T>(what: &str, answer: Result<T, Error>) -> Checked<T> {
    answer.map_err(|error| format!("{what}: {error:?}"))
}

fn must(holds: bool, what: &str) -> Checked {
    holds.then_some(()).ok_or_else(|| what.to_owned())
}

struct Place {
    api: place::v1::Client,
    name: String,
    account: Option<String>,
    listen: String,
}

impl Place {
    fn request(&self) -> PlaceRequest {
        PlaceRequest {
            name: self.name.clone(),
            account: self.account.clone(),
        }
    }

    async fn state(&self) -> Checked<PlaceState> {
        told("state", self.api.state(self.request()).await).map(|status| status.state)
    }

    /// Run a command as the plugin says that it runs there. Returns its output and whether it
    /// succeeded.
    async fn run(&self, command: &str, input: &str) -> Checked<(String, bool)> {
        let request = PlaceReachRequest {
            name: self.name.clone(),
            account: self.account.clone(),
            terminal: false,
        };
        let reach = told("reach", self.api.reach(request).await)?;
        let mut child = Command::new(reach.program)
            .args(reach.args)
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| format!("reach names a program that does not run: {error}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes()).await;
        }
        let output = tokio::time::timeout(LIMIT, child.wait_with_output())
            .await
            .map_err(|_| "a command there does not end with its input")?
            .map_err(|error| error.to_string())?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok((text, output.status.success()))
    }

    fn wanted(&self, text: &str, may_make: bool) -> PlaceApplyRequest {
        PlaceApplyRequest {
            name: self.name.clone(),
            account: self.account.clone(),
            choice: None,
            may_make,
            may_change_cost: false,
            files: vec![PlaceFile {
                name: "said.txt".to_owned(),
                text: text.to_owned(),
            }],
            // It has quotes and variables, which must arrive as they are.
            command:
                "cat \"$FILES/said.txt\" >\"$HOME/heard\"; echo 'a \"b\" $c' >\"$HOME/words\"; \
                      echo x >>\"$HOME/starts\"; exec sleep 600"
                    .to_owned(),
            listen: self.listen.clone(),
        }
    }

    /// Whether it refuses to make one that nobody agreed to.
    async fn makes_none_unasked(&self) -> Checked {
        let refused = self.api.apply(self.wanted("unasked", false)).await;
        must(
            matches!(&refused, Err(error) if error.service_code() == Some("place_missing")),
            "it makes one that may not be made, or does not say `place_missing`",
        )?;
        must(
            self.state().await? == PlaceState::Missing,
            "it made one that may not be made",
        )
    }

    async fn apply(&self, text: &str, may_make: bool) -> Checked {
        let request = self.wanted(text, may_make);
        told("apply", self.api.apply(request).await)?;
        let begin = tokio::time::Instant::now();
        loop {
            if self.state().await? == PlaceState::Running
                && self.run("cat \"$HOME/heard\"", "").await?.0 == text
            {
                return Ok(());
            }
            if begin.elapsed() > LIMIT {
                return Err("the command does not run with the files that were given".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Check a place with a stand-in for its service. It makes one, changes it and removes it.
///
/// # Errors
/// What the place does not do as `broker-place/v1` says.
pub async fn check<P: place::v1::BrokerPlace>(plugin: &Arc<P>) -> Result<(), String> {
    let api = place::v1::Client::direct(plugin.clone());
    let info = told("describe", api.describe().await)?;
    let has_texts = [
        &info.place_id,
        &info.display_name,
        &info.stays_up,
        &info.secrets,
    ];
    must(
        has_texts.iter().all(|text| !text.trim().is_empty()),
        "describe leaves something out",
    )?;
    must(
        info.problem.is_none(),
        "it is not ready with its stand-in service",
    )?;
    let plan = told("plan", api.plan(PlacePlanRequest { choice: None }).await)?;
    let is_name = (1..=128).contains(&plan.name.len())
        && (plan.name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
    must(is_name, "the planned name has other characters")?;
    must(
        plan.listen.parse::<std::net::SocketAddr>().is_ok(),
        "the plan names no address to serve on",
    )?;
    if let Some(address) = &plan.address {
        must(
            address.starts_with("https://") && !address.ends_with('/'),
            "the planned address is no HTTPS origin",
        )?;
    }
    let other = told("plan", api.plan(PlacePlanRequest { choice: None }).await)?;
    must(other.name != plan.name, "two plans have one name")?;

    let place = Place {
        api,
        name: plan.name,
        account: plan.account,
        listen: plan.listen,
    };
    must(
        place.state().await? == PlaceState::Missing,
        "planning made something",
    )?;
    place.makes_none_unasked().await?;
    place.apply("first", true).await?;
    let (words, _) = place.run("cat \"$HOME/words\"", "").await?;
    must(
        words == "a \"b\" $c\n",
        "the command was changed on its way",
    )?;
    let (echoed, _) = place.run("cat", "one\ntwo").await?;
    must(echoed == "one\ntwo", "input and output do not pass through")?;
    let (_, succeeded) = place.run("exit 3", "").await?;
    must(!succeeded, "a command that fails there succeeds here")?;
    let (mode, _) = place.run("ls -ld \"$HOME\"", "").await?;
    must(
        mode.get(4..10) == Some("------"),
        "others can read the home directory",
    )?;

    place.apply("second", false).await?;
    let (starts, _) = place.run("cat \"$HOME/starts\"", "").await?;
    must(
        starts.lines().count() >= 2,
        "a change does not start the command again with its home directory",
    )?;
    told("log", place.api.log(place.request()).await)?;

    for _ in 0..2 {
        told("remove", place.api.remove(place.request()).await)?;
        must(
            place.state().await? == PlaceState::Missing,
            "something is left after `remove`",
        )?;
    }
    place.makes_none_unasked().await
}
