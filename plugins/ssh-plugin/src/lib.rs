#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! The user's own computers as machines, through the installed `ssh` command.

mod ssh;

use bcode_machine_models::{
    AccountCheck, Identity, KeptMachines, KindOfMachines, LogRequest, Machine, MachineCommand,
    MachineCommandRequest, MachineCreateRequest, MachineDeleted, MachineExtendRequest, MachineList,
    MachineLog, MachineProviderInfo, MachineRequest, MachineUsage, Offers, RenameRequest,
    SignInRequest, SignedOut, account, care, contract, identity, kind, offers,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::{
    future::{Future, ready},
    path::{Path, PathBuf},
};

/// The provider of the user's own computers.
#[derive(Default)]
pub struct SshPlugin {
    ssh: ssh::Ssh,
    /// Where the computers are saved, unless that is the usual place.
    saved: Option<PathBuf>,
}

impl SshPlugin {
    /// Run one operation on the saved computers.
    fn with<T>(
        &self,
        operation: impl FnOnce(&ssh::Ssh, &Path) -> Result<T, ssh::Failure>,
    ) -> author::Result<T> {
        let saved = self.saved.clone().or_else(ssh::saved_computers);
        let saved = saved.ok_or_else(|| {
            author::Error::service("unavailable", "the home directory is unknown")
        })?;
        operation(&self.ssh, &saved)
            .map_err(|failure| author::Error::service(failure.code, failure.message))
    }
}

impl Plugin for SshPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn kind::v1::MachineKind>();
        d.provide::<dyn offers::v1::MachineOffers>();
        d.provide::<dyn account::v1::MachineAccount>();
        d.provide::<dyn care::v1::MachineCare>();
        d.provide::<dyn identity::v1::MachineIdentity>();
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
}

impl offers::v1::MachineOffers for SshPlugin {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(ssh::offers()))
    }
}

impl account::v1::MachineAccount for SshPlugin {
    fn check(&self, _cx: &Call) -> impl Future<Output = author::Result<AccountCheck>> + Send {
        ready(self.with(ssh::Ssh::check))
    }

    fn sign_in(
        &self,
        _cx: &Call,
        _request: SignInRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(Err(unsupported()))
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        ready(Err(unsupported()))
    }
}

impl care::v1::MachineCare for SshPlugin {
    fn rename(
        &self,
        _cx: &Call,
        request: RenameRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(self.with(|ssh, saved| ssh.rename(saved, &request.id, &request.name)))
    }

    fn recover(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn usage(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineUsage>> + Send {
        ready(Err(unsupported()))
    }

    fn logs(
        &self,
        _cx: &Call,
        _request: LogRequest,
    ) -> impl Future<Output = author::Result<MachineLog>> + Send {
        ready(Err(unsupported()))
    }

    fn kept(&self, _cx: &Call) -> impl Future<Output = author::Result<KeptMachines>> + Send {
        ready(Err(unsupported()))
    }
}

fn unsupported() -> author::Error {
    author::Error::service("machine_unsupported", bcode_machine_models::OWN_COMPUTER)
}

impl kind::v1::MachineKind for SshPlugin {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        // They are the user's own computers.
        ready(Ok(KindOfMachines {
            private: true,
            kept: true,
            against_credentials: None,
        }))
    }
}

impl identity::v1::MachineIdentity for SshPlugin {
    fn identify(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Identity>> + Send {
        ready(self.with(|ssh, saved| {
            let identity = ssh.identity(saved, &request.id)?;
            Ok(Identity { identity })
        }))
    }
}

bcode_plugin_sdk::declared_plugin!(
    SshPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            kind::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            offers::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            account::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            identity::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            care::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);
