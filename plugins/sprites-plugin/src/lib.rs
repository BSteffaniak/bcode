#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Remote machines on [Fly.io Sprites](https://docs.fly.io/sprites), which sleep while nothing uses
//! them. They are controlled over HTTPS and reached over SSH.

mod cli;
mod flyctl;
mod offers;
mod reach;
mod service;
mod sprites;
mod token;

use bcode_machine_models::{
    AccountCheck, KeptMachines, KindOfMachines, LogRequest, Machine, MachineCommand,
    MachineCommandRequest, MachineCreateRequest, MachineDeleted, MachineExtendRequest, MachineList,
    MachineLog, MachineProviderInfo, MachineRequest, MachineUsage, Offers, OtherSizes,
    RenameRequest, SignInRequest, SignInState, SignedOut, SizeList, SizedResult, SizedStart,
    SizesRequest, SleepingMachines, account, bpdl::SERVICE_PACKAGES, care, contract, kind,
    offers as offers_api, resize, sign_in, sizes, sleep,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::author::{self, Call, Deactivation, Declarations, Plugin};
use service::{Failure, UNSUPPORTED};
use sprites::Sprites;
use std::{future::ready, sync::Arc, time::Duration};

/// The provider of Fly.io Sprites.
#[derive(Default)]
pub struct SpritesPlugin {
    sprites: Arc<Sprites>,
    /// Connections need a runtime, which the host does not lend.
    runtime: RetainedRuntime,
}

impl SpritesPlugin {
    /// Work with the service.
    async fn work<T, W>(&self, work: impl FnOnce(Arc<Sprites>) -> W) -> author::Result<T>
    where
        T: Send + 'static,
        W: Future<Output = Result<T, Failure>> + Send + 'static,
    {
        let failed = |error: bcode_model_provider_runtime::ProviderRuntimeError| {
            author::Error::failed(error.to_string())
        };
        let runtime = self.runtime.get().map_err(failed)?;
        let done = runtime.execute(work(self.sprites.clone())).await;
        done.map_err(failed)?.map_err(told)
    }
}

fn told(failure: Failure) -> author::Error {
    author::Error::service(failure.code, failure.message)
}

/// Refuse what [`offers::offers`] declares as missing.
fn missing<T>(ability: bcode_machine_models::Ability) -> author::Result<T> {
    let told = offers::offers().abilities.remove(ability.id());
    let reason = told.and_then(|told| told.missing).unwrap_or_default();
    Err(author::Error::service(UNSUPPORTED, reason))
}

impl Plugin for SpritesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn kind::v1::MachineKind>();
        d.provide::<dyn sleep::v1::MachineSleep>();
        d.provide::<dyn offers_api::v1::MachineOffers>();
        d.provide::<dyn account::v1::MachineAccount>();
        d.provide::<dyn sign_in::v1::MachineSignIn>();
        d.provide::<dyn care::v1::MachineCare>();
        d.provide::<dyn sizes::v1::MachineSizes>();
        d.provide::<dyn resize::v1::MachineResize>();
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let released = self.runtime.release(Duration::from_secs(5)).await;
        released.map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl contract::v1::MachineProvider for SpritesPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineProviderInfo>> + Send {
        ready(Ok(self.sprites.describe()))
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

    async fn extend(&self, _cx: &Call, request: MachineExtendRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.extend(&request.id, request.lifetime_seconds).await })
            .await
    }

    async fn start(&self, _cx: &Call, request: MachineExtendRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.start(&request.id, request.lifetime_seconds).await })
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

impl sleep::v1::MachineSleep for SpritesPlugin {
    async fn asleep(&self, _cx: &Call) -> author::Result<SleepingMachines> {
        let sprites = self.work(|it| async move { it.sprites().await }).await?;
        let asleep = sprites.iter().filter(|sprite| sprite.is_asleep());
        Ok(SleepingMachines {
            ids: asleep.map(sprites::Sprite::machine_id).collect(),
        })
    }
}

impl offers_api::v1::MachineOffers for SpritesPlugin {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(offers::offers()))
    }
}

impl sizes::v1::MachineSizes for SpritesPlugin {
    fn sizes(
        &self,
        _cx: &Call,
        _request: SizesRequest,
    ) -> impl Future<Output = author::Result<SizeList>> + Send {
        ready(Ok(offers::sizes()))
    }
}

impl account::v1::MachineAccount for SpritesPlugin {
    async fn check(&self, _cx: &Call) -> author::Result<AccountCheck> {
        self.work(|it| async move { it.check().await }).await
    }

    fn sign_in(
        &self,
        _cx: &Call,
        request: SignInRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        let command = |program: std::path::PathBuf| MachineCommand {
            program: program.display().to_string(),
            args: cli::login(request.token),
        };
        ready(
            std::env::current_exe()
                .map(command)
                .map_err(|error| author::Error::failed(format!("could not find bcode: {error}"))),
        )
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        let signed_out = |note| SignedOut { note: Some(note) };
        ready(self.sprites.sign_out().map(signed_out).map_err(told))
    }
}

impl sign_in::v1::MachineSignIn for SpritesPlugin {
    fn state(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInState>> + Send {
        let missing = self.sprites.lacks_sign_in();
        ready(Ok(SignInState { missing }))
    }
}

impl resize::v1::MachineResize for SpritesPlugin {
    async fn sizes_for(&self, _cx: &Call, request: MachineRequest) -> author::Result<OtherSizes> {
        self.work(|it| async move { it.sizes_for(&request.id).await })
            .await
    }

    async fn start_sized(&self, _cx: &Call, request: SizedStart) -> author::Result<SizedResult> {
        let started = self.work(|it| async move {
            it.start_sized(&request.id, &request.size, request.lifetime_seconds)
                .await
        });
        Ok(SizedResult {
            started: Some(started.await?),
            ask: None,
        })
    }
}

impl care::v1::MachineCare for SpritesPlugin {
    fn rename(
        &self,
        _cx: &Call,
        _request: RenameRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(missing(bcode_machine_models::Ability::Rename))
    }

    fn recover(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(missing(bcode_machine_models::Ability::Recover))
    }

    async fn usage(&self, _cx: &Call, request: MachineRequest) -> author::Result<MachineUsage> {
        self.work(|it| async move { it.usage(&request.id).await })
            .await
    }

    fn logs(
        &self,
        _cx: &Call,
        _request: LogRequest,
    ) -> impl Future<Output = author::Result<MachineLog>> + Send {
        ready(missing(bcode_machine_models::Ability::Logs))
    }

    fn kept(&self, _cx: &Call) -> impl Future<Output = author::Result<KeptMachines>> + Send {
        ready(missing(bcode_machine_models::Ability::Kept))
    }
}

/// The `bcode sprites` command for statically linked hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

impl kind::v1::MachineKind for SpritesPlugin {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        // Only the owner of the organization's token can get at a sprite, and one that sleeps keeps its
        // disk.
        ready(Ok(KindOfMachines {
            private: true,
            kept: true,
            against_credentials: None,
        }))
    }
}

bcode_plugin_sdk::declared_plugin!(
    SpritesPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (kind::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (contract::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (sleep::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (offers_api::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (account::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (sign_in::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (care::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (sizes::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
        (resize::SERVICE_DESCRIPTOR, SERVICE_PACKAGES),
    ],
);
