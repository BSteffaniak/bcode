#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Remote machines on [GitHub Codespaces](https://docs.github.com/codespaces), through the `gh`
//! command and the sign-in that it has.

mod account;
mod codespaces;
mod gh;
mod notices;
mod offers;
mod place;
mod placing;
mod seen;
mod spending;

use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, ActionResult, AttemptName, AttemptRequest, AttemptResult,
    KeptMachines, KindOfMachines, LimitAnswer, LimitCheck, LimitRequest, LimitResult, LimitState,
    LogRequest, LookAnswer, Machine, MachineAllowance, MachineCommand, MachineCommandRequest,
    MachineCreateRequest, MachineDeleted, MachineExtendRequest, MachineList, MachineLog,
    MachineProviderInfo, MachineRequest, MachineUsage, NoticeRequest, Notices, Offers, OtherSizes,
    ProjectList, RenameRequest, Room, RoomRequest, SignInPage, SignInRequest, SignInState,
    SignedOut, SizeList, SizedResult, SizedStart, SizesRequest, account as account_api, actions,
    allowances, attempts, bpdl::SERVICE_PACKAGES, care, contract, kind, looks,
    notices as notices_api, offers as offers_api, projects, resize, room, sign_in, sign_in_page,
    sizes, spending_limit,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::author::{self, Call, Deactivation, Declarations, Plugin};
use codespaces::Codespaces;
use gh::{Failure, NOT_SIGNED_IN, UNSUPPORTED};
use std::{future::ready, sync::Arc, time::Duration};

/// The provider of GitHub Codespaces.
#[derive(Default)]
pub struct CodespacesPlugin {
    codespaces: Arc<Codespaces>,
    /// Other programs need a runtime, which the host does not lend.
    runtime: RetainedRuntime,
}

impl CodespacesPlugin {
    /// Work with the service.
    async fn work<T, W>(&self, work: impl FnOnce(Arc<Codespaces>) -> W) -> author::Result<T>
    where
        T: Send + 'static,
        W: Future<Output = Result<T, Failure>> + Send + 'static,
    {
        let failed = |error: bcode_model_provider_runtime::ProviderRuntimeError| {
            author::Error::failed(error.to_string())
        };
        let runtime = self.runtime.get().map_err(failed)?;
        let done = runtime.execute(work(self.codespaces.clone())).await;
        done.map_err(failed)?
            .map_err(|failure| author::Error::service(failure.code, failure.message))
    }
}

/// Refuse what [`offers::offers`] declares as missing.
fn missing<T>(ability: Ability) -> author::Result<T> {
    let told = offers::offers().abilities.remove(ability.id());
    let reason = told.and_then(|told| told.missing).unwrap_or_default();
    Err(author::Error::service(UNSUPPORTED, reason))
}

impl Plugin for CodespacesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn offers_api::v1::MachineOffers>();
        d.provide::<dyn account_api::v1::MachineAccount>();
        d.provide::<dyn sign_in::v1::MachineSignIn>();
        d.provide::<dyn sign_in_page::v1::MachineSignInPage>();
        d.provide::<dyn allowances::v1::MachineAllowances>();
        d.provide::<dyn care::v1::MachineCare>();
        d.provide::<dyn sizes::v1::MachineSizes>();
        d.provide::<dyn resize::v1::MachineResize>();
        d.provide::<dyn room::v1::MachineRoom>();
        d.provide::<dyn attempts::v1::MachineAttempts>();
        d.provide::<dyn notices_api::v1::MachineNotices>();
        d.provide::<dyn looks::v1::MachineLooks>();
        d.provide::<dyn projects::v1::MachineProjects>();
        d.provide::<dyn actions::v1::MachineActions>();
        d.provide::<dyn spending_limit::v1::MachineSpendingLimit>();
        d.provide::<dyn kind::v1::MachineKind>();
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let released = self.runtime.release(Duration::from_secs(5)).await;
        released.map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl contract::v1::MachineProvider for CodespacesPlugin {
    async fn describe(&self, _cx: &Call) -> author::Result<MachineProviderInfo> {
        self.work(|it| async move { Ok(it.describe().await) }).await
    }

    async fn list_machines(&self, _cx: &Call) -> author::Result<MachineList> {
        let machines = self.work(|it| async move { it.list().await }).await?;
        Ok(MachineList {
            machines,
            problems: Vec::new(),
        })
    }

    async fn get(&self, _cx: &Call, request: MachineRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.get(&request.id).await })
            .await
    }

    async fn create(&self, _cx: &Call, request: MachineCreateRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.create(&request).await })
            .await
    }

    fn extend(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(missing(Ability::Extend))
    }

    async fn start(&self, _cx: &Call, request: MachineExtendRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.start(&request.id).await })
            .await
    }

    async fn stop(&self, _cx: &Call, request: MachineRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.stop(&request.id).await })
            .await
    }

    async fn delete(&self, _cx: &Call, request: MachineRequest) -> author::Result<MachineDeleted> {
        self.work(|it| async move {
            it.delete(&request.id).await?;
            Ok(MachineDeleted { id: request.id })
        })
        .await
    }

    async fn reach(
        &self,
        _cx: &Call,
        request: MachineCommandRequest,
    ) -> author::Result<MachineCommand> {
        self.work(|it| async move { it.reach(&request.id, request.terminal).await })
            .await
    }
}

impl offers_api::v1::MachineOffers for CodespacesPlugin {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(offers::offers()))
    }
}

impl account_api::v1::MachineAccount for CodespacesPlugin {
    async fn check(&self, _cx: &Call) -> author::Result<AccountCheck> {
        self.work(|it| async move { it.check().await }).await
    }

    async fn sign_in(&self, _cx: &Call, request: SignInRequest) -> author::Result<MachineCommand> {
        self.work(|it| async move { Ok(it.sign_in(request.token).await) })
            .await
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        ready(missing(Ability::SignOut))
    }
}

impl sign_in::v1::MachineSignIn for CodespacesPlugin {
    async fn state(&self, _cx: &Call) -> author::Result<SignInState> {
        self.work(|it| async move {
            let failure = it.ready(false).await.err();
            let missing = failure.is_some_and(|failure| failure.code == NOT_SIGNED_IN);
            Ok(SignInState { missing })
        })
        .await
    }
}

impl allowances::v1::MachineAllowances for CodespacesPlugin {
    async fn allowance(&self, _cx: &Call) -> author::Result<MachineAllowance> {
        self.work(|it| async move { it.allowance().await }).await
    }
}

impl resize::v1::MachineResize for CodespacesPlugin {
    async fn sizes_for(&self, _cx: &Call, request: MachineRequest) -> author::Result<OtherSizes> {
        self.work(|it| async move { it.sizes_for(&request.id).await })
            .await
    }

    async fn start_sized(&self, _cx: &Call, request: SizedStart) -> author::Result<SizedResult> {
        let started =
            self.work(|it| async move { it.start_sized(&request.id, &request.size).await });
        Ok(SizedResult {
            started: Some(started.await?),
            ask: None,
        })
    }
}

impl care::v1::MachineCare for CodespacesPlugin {
    async fn rename(&self, _cx: &Call, request: RenameRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.rename(&request.id, &request.name).await })
            .await
    }

    fn recover(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(missing(Ability::Recover))
    }

    fn usage(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineUsage>> + Send {
        ready(missing(Ability::Usage))
    }

    async fn logs(&self, _cx: &Call, request: LogRequest) -> author::Result<MachineLog> {
        let lines = self.work(|it| async move { it.logs(&request.id, request.lines).await });
        Ok(MachineLog {
            lines: lines.await?,
        })
    }

    async fn kept(&self, _cx: &Call) -> author::Result<KeptMachines> {
        let machines = self.work(|it| async move { it.kept().await }).await?;
        Ok(KeptMachines { machines })
    }
}

impl sizes::v1::MachineSizes for CodespacesPlugin {
    async fn sizes(&self, _cx: &Call, request: SizesRequest) -> author::Result<SizeList> {
        self.work(|it| async move { it.sizes(&request).await })
            .await
    }
}

impl room::v1::MachineRoom for CodespacesPlugin {
    async fn room(&self, _cx: &Call, request: RoomRequest) -> author::Result<Room> {
        self.work(|it| async move { it.room(&request).await }).await
    }
}

impl attempts::v1::MachineAttempts for CodespacesPlugin {
    async fn create_once(
        &self,
        _cx: &Call,
        request: AttemptRequest,
    ) -> author::Result<AttemptResult> {
        self.work(|it| async move { it.create_once(&request).await })
            .await
    }

    async fn find_attempt(
        &self,
        _cx: &Call,
        request: AttemptName,
    ) -> author::Result<AttemptResult> {
        self.work(|it| async move { it.find_attempt(&request).await })
            .await
    }
}

impl notices_api::v1::MachineNotices for CodespacesPlugin {
    async fn before_create(&self, _cx: &Call, request: NoticeRequest) -> author::Result<Notices> {
        let lines = self.work(|it| async move { it.notices(&request).await });
        Ok(Notices {
            lines: lines.await?,
        })
    }
}

impl looks::v1::MachineLooks for CodespacesPlugin {
    async fn may_look(&self, _cx: &Call, request: MachineRequest) -> author::Result<LookAnswer> {
        let leave = self.work(|it| async move { it.left_alone(&request.id).await });
        Ok(LookAnswer {
            leave: leave.await?,
        })
    }
}

impl actions::v1::MachineActions for CodespacesPlugin {
    async fn act(&self, _cx: &Call, request: ActionRequest) -> author::Result<ActionResult> {
        let message = self.work(|it| async move { it.act(&request).await });
        Ok(ActionResult {
            message: message.await?,
        })
    }
}

impl projects::v1::MachineProjects for CodespacesPlugin {
    async fn projects(&self, _cx: &Call, request: MachineRequest) -> author::Result<ProjectList> {
        let projects = self.work(|it| async move { it.projects(&request.id).await });
        Ok(ProjectList {
            projects: projects.await?,
        })
    }
}

impl sign_in_page::v1::MachineSignInPage for CodespacesPlugin {
    fn page(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInPage>> + Send {
        std::future::ready(Ok(SignInPage {
            page: "https://github.com/login/device".to_owned(),
            about: "GitHub's sign-in page".to_owned(),
        }))
    }
}

impl kind::v1::MachineKind for CodespacesPlugin {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        // Only the account that made a codespace can connect to it, and one that is off keeps its disk.
        ready(Ok(KindOfMachines {
            private: true,
            kept: true,
            against_credentials: None,
        }))
    }
}

impl spending_limit::v1::MachineSpendingLimit for CodespacesPlugin {
    async fn state(&self, _cx: &Call, request: LimitRequest) -> author::Result<LimitState> {
        self.work(|it| async move { it.spending_limit(&request).await })
            .await
    }

    async fn check(&self, _cx: &Call, request: LimitRequest) -> author::Result<LimitCheck> {
        self.work(|it| async move { it.check_limit(&request).await })
            .await
    }

    async fn answer(&self, _cx: &Call, request: LimitAnswer) -> author::Result<LimitResult> {
        self.work(|it| async move { it.answer_limit(&request).await })
            .await
    }
}

bcode_plugin_sdk::declared_plugin!(
    CodespacesPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (contract::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (offers_api::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (account_api::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (sign_in::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (sign_in_page::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (allowances::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (care::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (sizes::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (resize::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (room::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (attempts::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (notices_api::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (looks::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (projects::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (actions::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (spending_limit::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (kind::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
    ],
);

#[cfg(all(test, unix))]
mod tests;
