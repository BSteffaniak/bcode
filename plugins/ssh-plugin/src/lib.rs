#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! The user's own computers as machines, through the installed `ssh` command.

mod ssh;

use bcode_machine_models::{
    Machine, MachineAllowance, MachineCommand, MachineCommandRequest, MachineCreateRequest,
    MachineDeleted, MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest,
    contract,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::{
    future::{Future, ready},
    path::Path,
};

/// The provider of the user's own computers.
#[derive(Default)]
pub struct SshPlugin {
    ssh: ssh::Ssh,
}

impl SshPlugin {
    /// Run one operation on the saved computers.
    fn with<T>(
        &self,
        operation: impl FnOnce(&ssh::Ssh, &Path) -> Result<T, ssh::Failure>,
    ) -> author::Result<T> {
        let saved = ssh::saved_computers().ok_or_else(|| {
            author::Error::service("unavailable", "the home directory is unknown")
        })?;
        operation(&self.ssh, &saved)
            .map_err(|failure| author::Error::service(failure.code, failure.message))
    }
}

impl Plugin for SshPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
    }
}

impl contract::v1::MachineProvider for SshPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineProviderInfo>> + Send {
        ready(Ok(self.ssh.describe()))
    }

    fn list_machines(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineList>> + Send {
        ready(self.with(|ssh, saved| {
            ssh.list(saved).map(|machines| MachineList {
                machines,
                problems: Vec::new(),
            })
        }))
    }

    fn get(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(self.with(|ssh, saved| ssh.get(saved, &request.id)))
    }

    fn create(
        &self,
        _cx: &Call,
        request: MachineCreateRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(self.with(|ssh, saved| ssh.add(saved, &request)))
    }

    fn extend(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn start(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn stop(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn delete(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineDeleted>> + Send {
        ready(self.with(|ssh, saved| {
            ssh.remove(saved, &request.id)
                .map(|()| MachineDeleted { id: request.id })
        }))
    }

    fn reach(
        &self,
        _cx: &Call,
        request: MachineCommandRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(self.with(|ssh, saved| ssh.reach(saved, &request.id, request.terminal)))
    }

    fn allowance(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineAllowance>> + Send {
        ready(Err(author::Error::service(
            "machine_unsupported",
            "your own computers have no limits",
        )))
    }
}

fn unsupported() -> author::Error {
    author::Error::service(
        "machine_unsupported",
        "this is your own computer, which Bcode neither turns on nor off",
    )
}

bcode_plugin_sdk::declared_plugin!(
    SshPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        contract::SERVICE_DESCRIPTOR,
        bcode_machine_models::bpdl::SERVICE_PACKAGES
    )],
);
