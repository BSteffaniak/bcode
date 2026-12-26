#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! GitHub Actions runners as remote machines, through the `gh` command and its sign-in.

mod cli;
mod github;
mod pipe;

use bcode_machine_models::{
    Machine, MachineAllowance, MachineCommand, MachineCommandRequest, MachineCreateRequest,
    MachineDeleted, MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest,
    contract,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::future::{Future, ready};

/// The provider of GitHub Actions runners.
#[derive(Default)]
pub struct GithubMachinesPlugin {
    github: github::Github,
}

impl Plugin for GithubMachinesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
    }
}

impl contract::v1::MachineProvider for GithubMachinesPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineProviderInfo>> + Send {
        ready(Ok(self.github.describe()))
    }

    fn list_machines(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineList>> + Send {
        ready(answer(self.github.list()))
    }

    fn get(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.github.get(&request.id)))
    }

    fn create(
        &self,
        _cx: &Call,
        request: MachineCreateRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.github.create(&request)))
    }

    fn extend(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(author::Error::service(
            "machine_unsupported",
            "a GitHub runner's time is set when it is created",
        )))
    }

    fn start(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(nothing_kept()))
    }

    fn stop(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(nothing_kept()))
    }

    fn delete(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineDeleted>> + Send {
        ready(answer(
            self.github
                .delete(&request.id)
                .map(|()| MachineDeleted { id: request.id }),
        ))
    }

    fn reach(
        &self,
        _cx: &Call,
        request: MachineCommandRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(answer(self.github.reach(&request.id, request.terminal)))
    }

    fn allowance(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineAllowance>> + Send {
        ready(Err(author::Error::service(
            "machine_unsupported",
            "GitHub does not tell what is left",
        )))
    }
}

fn nothing_kept() -> author::Error {
    author::Error::service(
        "machine_unsupported",
        "a GitHub runner keeps nothing once it is off; delete it and create another",
    )
}

fn answer<T>(result: Result<T, github::Failure>) -> author::Result<T> {
    result.map_err(|failure| author::Error::service(failure.code, failure.message))
}

bcode_plugin_sdk::declared_plugin!(
    GithubMachinesPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        contract::SERVICE_DESCRIPTOR,
        bcode_machine_models::bpdl::SERVICE_PACKAGES
    )],
);

/// The commands for statically linked hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}
