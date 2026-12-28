#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! GitHub Actions runners as remote machines, through the `gh` command and its sign-in.

mod cli;
mod credentials;
mod github;
mod machine_sign_in;
mod pipe;

use bcode_machine_models::{
    AccountCheck, ActionRequest, ActionResult, AttemptName, AttemptRequest, AttemptResult,
    KeptMachines, KindOfMachines, LogRequest, Machine, MachineCommand, MachineCommandRequest,
    MachineCreateRequest, MachineDeleted, MachineExtendRequest, MachineList, MachineLog,
    MachineProviderInfo, MachineRequest, MachineUsage, Offers, RenameRequest, Room, RoomRequest,
    SignInRequest, SignInState, SignedOut, SizeList, SizesRequest, account, actions,
    agent::{
        self, AgentDescription, FoundSignIns, PackRequest, PackedSettings, PackedSignIn,
        SettingsRequest,
    },
    attempts, care, contract,
    credential::{
        self, CredentialCheck, CredentialCheckRequest, CredentialCreateRequest, CredentialKind,
        CredentialRevokeRequest, CredentialRevoked, CredentialSteps,
    },
    kind, offers, room, sign_in, sizes,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::future::{Future, ready};

/// The provider of GitHub Actions runners.
#[derive(Default)]
pub struct GithubMachinesPlugin {
    github: github::Github,
    credentials: credentials::Credentials,
}

impl Plugin for GithubMachinesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn kind::v1::MachineKind>();
        d.provide::<dyn offers::v1::MachineOffers>();
        d.provide::<dyn account::v1::MachineAccount>();
        d.provide::<dyn care::v1::MachineCare>();
        d.provide::<dyn actions::v1::MachineActions>();
        d.provide::<dyn sign_in::v1::MachineSignIn>();
        d.provide::<dyn credential::v1::MachineCredential>();
        d.provide::<dyn agent::v1::AgentSignIn>();
        d.provide::<dyn sizes::v1::MachineSizes>();
        d.provide::<dyn room::v1::MachineRoom>();
        d.provide::<dyn attempts::v1::MachineAttempts>();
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
}

impl offers::v1::MachineOffers for GithubMachinesPlugin {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(self.github.offers()))
    }
}

impl account::v1::MachineAccount for GithubMachinesPlugin {
    fn check(&self, _cx: &Call) -> impl Future<Output = author::Result<AccountCheck>> + Send {
        ready(answer(self.github.check()))
    }

    fn sign_in(
        &self,
        _cx: &Call,
        request: SignInRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(Ok(self.github.sign_in(request.token)))
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        ready(Err(never_offered()))
    }
}

impl sign_in::v1::MachineSignIn for GithubMachinesPlugin {
    fn state(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInState>> + Send {
        let missing = self.github.lacks_sign_in();
        ready(Ok(SignInState { missing }))
    }
}

impl care::v1::MachineCare for GithubMachinesPlugin {
    fn rename(
        &self,
        _cx: &Call,
        _request: RenameRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(never_offered()))
    }

    fn recover(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(nothing_kept()))
    }

    fn usage(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineUsage>> + Send {
        ready(Err(never_offered()))
    }

    fn logs(
        &self,
        _cx: &Call,
        request: LogRequest,
    ) -> impl Future<Output = author::Result<MachineLog>> + Send {
        let lines = self.github.logs(&request.id, request.lines);
        ready(answer(lines.map(|lines| MachineLog { lines })))
    }

    fn kept(&self, _cx: &Call) -> impl Future<Output = author::Result<KeptMachines>> + Send {
        ready(Err(nothing_kept()))
    }
}

impl actions::v1::MachineActions for GithubMachinesPlugin {
    fn act(
        &self,
        _cx: &Call,
        request: ActionRequest,
    ) -> impl Future<Output = author::Result<ActionResult>> + Send {
        let message = self.github.act(&request);
        ready(answer(message.map(|message| ActionResult { message })))
    }
}

impl credential::v1::MachineCredential for GithubMachinesPlugin {
    fn describe(&self, _cx: &Call) -> impl Future<Output = author::Result<CredentialKind>> + Send {
        ready(Ok(credentials::describe()))
    }

    fn create(
        &self,
        _cx: &Call,
        request: CredentialCreateRequest,
    ) -> impl Future<Output = author::Result<CredentialSteps>> + Send {
        ready(answer(credentials::create(&request.directory)))
    }

    fn check(
        &self,
        _cx: &Call,
        request: CredentialCheckRequest,
    ) -> impl Future<Output = author::Result<CredentialCheck>> + Send {
        ready(answer(self.credentials.check(&request.file)))
    }

    fn revoke(
        &self,
        _cx: &Call,
        request: CredentialRevokeRequest,
    ) -> impl Future<Output = author::Result<CredentialRevoked>> + Send {
        ready(answer(self.credentials.revoke(request.file.as_deref())))
    }
}

impl agent::v1::AgentSignIn for GithubMachinesPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<AgentDescription>> + Send {
        ready(Ok(AgentDescription {
            programs: Vec::new(),
        }))
    }

    fn find(&self, _cx: &Call) -> impl Future<Output = author::Result<FoundSignIns>> + Send {
        ready(Ok(machine_sign_in::find("gh".as_ref())))
    }

    fn pack(
        &self,
        _cx: &Call,
        _request: PackRequest,
    ) -> impl Future<Output = author::Result<PackedSignIn>> + Send {
        ready(Err(author::Error::service(
            "machine_unsupported",
            "whoever keeps the credentials of machines places this one",
        )))
    }

    fn settings(
        &self,
        _cx: &Call,
        _request: SettingsRequest,
    ) -> impl Future<Output = author::Result<PackedSettings>> + Send {
        ready(Ok(PackedSettings { packed: None }))
    }
}

impl sizes::v1::MachineSizes for GithubMachinesPlugin {
    fn sizes(
        &self,
        _cx: &Call,
        request: SizesRequest,
    ) -> impl Future<Output = author::Result<SizeList>> + Send {
        ready(answer(self.github.sizes(&request)))
    }
}

impl room::v1::MachineRoom for GithubMachinesPlugin {
    fn room(
        &self,
        _cx: &Call,
        request: RoomRequest,
    ) -> impl Future<Output = author::Result<Room>> + Send {
        ready(answer(self.github.room(&request)))
    }
}

impl attempts::v1::MachineAttempts for GithubMachinesPlugin {
    fn create_once(
        &self,
        _cx: &Call,
        request: AttemptRequest,
    ) -> impl Future<Output = author::Result<AttemptResult>> + Send {
        ready(answer(self.github.create_once(&request)))
    }

    fn find_attempt(
        &self,
        _cx: &Call,
        request: AttemptName,
    ) -> impl Future<Output = author::Result<AttemptResult>> + Send {
        ready(answer(self.github.find_attempt(&request)))
    }
}

/// For what is declared to be missing, with the reason.
fn never_offered() -> author::Error {
    author::Error::service("machine_unsupported", "GitHub does not offer that")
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

impl kind::v1::MachineKind for GithubMachinesPlugin {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        // Whoever may write to the repository can run code on its runners, and a runner keeps nothing.
        ready(Ok(KindOfMachines {
            private: false,
            kept: false,
            against_credentials: None,
        }))
    }
}

bcode_plugin_sdk::declared_plugin!(
    GithubMachinesPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_machine_models::agent::SERVICE_DESCRIPTOR,
            bcode_machine_models::agent_bpdl::SERVICE_PACKAGES
        ),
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
            care::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            actions::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            sign_in::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            credential::SERVICE_DESCRIPTOR,
            bcode_machine_models::credential_bpdl::SERVICE_PACKAGES
        ),
        (
            sizes::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            room::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            attempts::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);

/// The commands for statically linked hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}
