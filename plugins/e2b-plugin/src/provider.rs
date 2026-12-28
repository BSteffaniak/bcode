//! One entry as the contract wants a provider.
use crate::{
    cli,
    config::{Concern, Entry},
    offers,
    place::Place,
    service::{Failure, UNSUPPORTED},
};
use bcode_machine_models::{
    AccountCheck, AttemptName, AttemptRequest, AttemptResult, CredentialsConcern, EntryRequest,
    KeptMachines, KindOfMachines, LogRequest, LookAnswer, Machine, MachineAllowance,
    MachineCommand, MachineCommandRequest, MachineCreateRequest, MachineDeleted,
    MachineExtendRequest, MachineList, MachineLog, MachineProviderInfo, MachineRequest,
    MachineUsage, Offers, RenameRequest, Room, RoomRequest, SignInRequest, SignInState, SignedOut,
    SizeList, SizesRequest, account, allowances, attempts, care, contract, kind, looks,
    offers as offers_api, room, sign_in, sizes,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::{
    PortableServiceProvider,
    author::{self, Call, Provides},
    typed_dispatch::dispatch_portable_checked,
};
use std::{
    future::ready,
    sync::{Arc, Mutex, PoisonError},
};

/// What an entry serves.
pub fn interfaces(entry: &Entry) -> Vec<String> {
    let mut all = vec![
        contract::INTERFACE_ID_STR,
        offers_api::INTERFACE_ID_STR,
        account::INTERFACE_ID_STR,
        sign_in::INTERFACE_ID_STR,
        care::INTERFACE_ID_STR,
        sizes::INTERFACE_ID_STR,
        room::INTERFACE_ID_STR,
        attempts::INTERFACE_ID_STR,
        kind::INTERFACE_ID_STR,
    ];
    if entry.tells_balance {
        all.push(allowances::INTERFACE_ID_STR);
    }
    if entry.wakes {
        all.push(looks::INTERFACE_ID_STR);
    }
    all.into_iter().map(str::to_owned).collect()
}

/// The provider of one entry, for one question.
pub struct Provider {
    pub place: Place,
    runtime: Arc<RetainedRuntime>,
    /// Why it failed. The way back through an interface keeps only the text.
    failed: Mutex<Option<Failure>>,
}

impl Provider {
    pub const fn new(place: Place, runtime: Arc<RetainedRuntime>) -> Self {
        Self {
            place,
            runtime,
            failed: Mutex::new(None),
        }
    }

    /// Answer a question to one of its interfaces.
    pub async fn answer(self, cx: &Call, request: &EntryRequest) -> author::Result<Vec<u8>> {
        type Portable = fn(Arc<Provider>, Call) -> Arc<dyn PortableServiceProvider>;
        let all: [(&str, Portable); 11] = [
            (
                contract::INTERFACE_ID_STR,
                <dyn contract::v1::MachineProvider>::portable,
            ),
            (
                offers_api::INTERFACE_ID_STR,
                <dyn offers_api::v1::MachineOffers>::portable,
            ),
            (
                account::INTERFACE_ID_STR,
                <dyn account::v1::MachineAccount>::portable,
            ),
            (
                sign_in::INTERFACE_ID_STR,
                <dyn sign_in::v1::MachineSignIn>::portable,
            ),
            (
                care::INTERFACE_ID_STR,
                <dyn care::v1::MachineCare>::portable,
            ),
            (
                sizes::INTERFACE_ID_STR,
                <dyn sizes::v1::MachineSizes>::portable,
            ),
            (
                room::INTERFACE_ID_STR,
                <dyn room::v1::MachineRoom>::portable,
            ),
            (
                attempts::INTERFACE_ID_STR,
                <dyn attempts::v1::MachineAttempts>::portable,
            ),
            (
                kind::INTERFACE_ID_STR,
                <dyn kind::v1::MachineKind>::portable,
            ),
            (
                looks::INTERFACE_ID_STR,
                <dyn looks::v1::MachineLooks>::portable,
            ),
            (
                allowances::INTERFACE_ID_STR,
                <dyn allowances::v1::MachineAllowances>::portable,
            ),
        ];
        let wanted = &request.interface_id;
        let known = all.into_iter().find(|(interface, _)| interface == wanted);
        let Some((_, portable)) = known.filter(|_| interfaces(&self.place.entry).contains(wanted))
        else {
            return Err(author::Error::service(
                "unsupported_service_interface",
                format!("{} does not serve {wanted}", self.place.entry.name),
            ));
        };
        let provider = Arc::new(self);
        let served = portable(provider.clone(), cx.clone());
        let answer =
            dispatch_portable_checked(&*served, &request.operation, &request.request, None);
        answer.await.map_err(|error| {
            let mut failed = provider
                .failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            failed.take().map_or_else(
                || author::Error::failed(error.to_string()),
                |failure| author::Error::service(failure.code, failure.message),
            )
        })
    }

    fn told(&self, failure: Failure) -> author::Error {
        let error = author::Error::service(failure.code, failure.message.clone());
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(failure);
        error
    }

    /// Work with the service.
    async fn work<T, W>(&self, work: impl FnOnce(Place) -> W) -> author::Result<T>
    where
        T: Send + 'static,
        W: Future<Output = Result<T, Failure>> + Send + 'static,
    {
        let failed = |error: bcode_model_provider_runtime::ProviderRuntimeError| {
            author::Error::failed(error.to_string())
        };
        let runtime = self.runtime.get().map_err(failed)?;
        let done = runtime.execute(work(self.place.clone())).await;
        done.map_err(failed)?.map_err(|failure| self.told(failure))
    }
}

impl contract::v1::MachineProvider for Provider {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineProviderInfo>> + Send {
        ready(Ok(self.place.describe()))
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

impl offers_api::v1::MachineOffers for Provider {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(offers::offers(&self.place.entry)))
    }
}

impl kind::v1::MachineKind for Provider {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        let entry = &self.place.entry;
        let concern = entry.against_credentials.clone();
        ready(Ok(KindOfMachines {
            private: entry.private,
            // A pause keeps the disk, and nothing else ends a machine here.
            kept: true,
            against_credentials: concern
                .map(|Concern { why, link }| CredentialsConcern { why, link }),
        }))
    }
}

impl looks::v1::MachineLooks for Provider {
    async fn may_look(&self, _cx: &Call, request: MachineRequest) -> author::Result<LookAnswer> {
        let leave = self.work(|it| async move { it.left_alone(&request.id).await });
        Ok(LookAnswer {
            leave: leave.await?,
        })
    }
}

impl sizes::v1::MachineSizes for Provider {
    async fn sizes(&self, _cx: &Call, _request: SizesRequest) -> author::Result<SizeList> {
        self.work(|it| async move { Ok(it.sizes().await) }).await
    }
}

impl room::v1::MachineRoom for Provider {
    async fn room(&self, _cx: &Call, _request: RoomRequest) -> author::Result<Room> {
        self.work(|it| async move { it.room().await }).await
    }
}

impl attempts::v1::MachineAttempts for Provider {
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

impl allowances::v1::MachineAllowances for Provider {
    async fn allowance(&self, _cx: &Call) -> author::Result<MachineAllowance> {
        self.work(|it| async move { it.allowance().await }).await
    }
}

impl account::v1::MachineAccount for Provider {
    async fn check(&self, _cx: &Call) -> author::Result<AccountCheck> {
        self.work(|it| async move { it.check().await }).await
    }

    fn sign_in(
        &self,
        _cx: &Call,
        request: SignInRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        let command = self
            .place
            .runs(cli::login(&self.place.entry.id, request.token));
        ready(command.map_err(|failure| self.told(failure)))
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        let signed_out = |note| SignedOut { note: Some(note) };
        let done = self.place.sign_out().map(signed_out);
        ready(done.map_err(|failure| self.told(failure)))
    }
}

impl sign_in::v1::MachineSignIn for Provider {
    fn state(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInState>> + Send {
        ready(Ok(SignInState {
            missing: self.place.lacks_key(),
        }))
    }
}

impl care::v1::MachineCare for Provider {
    async fn rename(&self, _cx: &Call, request: RenameRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.rename(&request.id, &request.name).await })
            .await
    }

    async fn recover(&self, _cx: &Call, request: MachineRequest) -> author::Result<Machine> {
        self.work(|it| async move { it.recover(&request.id).await })
            .await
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
        let why = "the service does not keep what machines print";
        ready(Err(self.told(Failure::new(UNSUPPORTED, why))))
    }

    async fn kept(&self, _cx: &Call) -> author::Result<KeptMachines> {
        self.work(|it| async move { it.kept().await }).await
    }
}
