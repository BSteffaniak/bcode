//! One upstream login shared by many concurrent clients.
//!
//! Upstreams such as `ChatGPT` replace the refresh token on every use, so exactly one owner may
//! renew a login. [`SharedAccess`] is that owner: it renews ahead of expiry while clients keep
//! using the current token, runs at most one renewal at a time, and gives every waiting client
//! that renewal's outcome. A renewal runs detached from the client that caused it, so a client
//! disconnecting never abandons a rotated token.
use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::watch;

/// Start renewing this long before expiry, while the current token still serves clients.
const RENEW_AHEAD_SECONDS: u64 = 600;
/// A token closer to expiry than this is not handed to a client.
const MINIMUM_VALIDITY_SECONDS: u64 = 30;
/// A token rejected this soon after it was issued is not a stale token; renewing cannot help.
const FRESH_SECONDS: u64 = 60;
const FIRST_RETRY_SECONDS: u64 = 2;
const MAXIMUM_RETRY_SECONDS: u64 = 60;
/// How often a login that needs the owner is checked again, so signing in needs no restart.
const SIGN_IN_CHECK_SECONDS: u64 = 60;
/// How long one client waits for a renewal. The renewal itself continues afterwards.
const CLIENT_WAIT: Duration = Duration::from_secs(45);

/// Short-lived upstream access. The token never appears in `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken {
    /// The secret itself, such as a bearer token or API key.
    pub token: String,
    /// Absolute UNIX-seconds expiry.
    pub expires_at: u64,
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccessToken")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// An access token and the renewal that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    /// The upstream token.
    pub access: AccessToken,
    /// Increases with every renewal; identifies the token a rejection refers to.
    pub generation: u64,
}

/// Why a renewal produced no token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenewError {
    /// The upstream could not be reached or did not answer usefully. Retried after a delay.
    Unavailable,
    /// The login or key is missing, invalid or refused. The owner must sign in again or correct it.
    SignInRequired,
}

/// Why a client got no token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessError {
    /// No usable token right now; try again after this many seconds.
    Unavailable {
        /// Suggested delay before the next attempt.
        retry_after_seconds: u64,
    },
    /// The owner must sign in to the upstream again, or correct the key or its configuration.
    SignInRequired,
    /// The upstream refused a newly issued token, so the refusal is not about expiry.
    Refused,
}

/// A renewal in progress.
pub type Renewal = Pin<Box<dyn Future<Output = Result<AccessToken, RenewError>> + Send>>;

/// Gets new access for a login, such as by exchanging its refresh token or reading a stored key.
///
/// An implementation must store a rotated refresh token durably before it returns the new access
/// token, and must bound its own network calls: [`SharedAccess`] never cancels a renewal, because
/// that could discard a token the upstream has already rotated.
pub trait Renewer: Send + Sync + 'static {
    /// Perform one renewal. `refused` is the current token when the upstream refused it.
    fn renew(&self, refused: Option<String>) -> Renewal;
}

type Outcome = Option<Result<Arc<Access>, AccessError>>;

struct State {
    current: Arc<Access>,
    issued_at: u64,
    rejected: bool,
    running: Option<watch::Receiver<Outcome>>,
    sign_in_required: bool,
    failures: u32,
    retry_at: u64,
}

struct Inner {
    renewer: Box<dyn Renewer>,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
    state: Mutex<State>,
}

/// The single owner of one upstream login. Clones share the same login.
#[derive(Clone)]
pub struct SharedAccess {
    inner: Arc<Inner>,
}

const fn retry_delay(failures: u32) -> u64 {
    let shift = if failures > 5 { 5 } else { failures };
    let delay = FIRST_RETRY_SECONDS << shift;
    if delay > MAXIMUM_RETRY_SECONDS {
        MAXIMUM_RETRY_SECONDS
    } else {
        delay
    }
}

impl SharedAccess {
    /// Share `access`, renewing it with `renewer`. `clock` returns UNIX seconds.
    #[must_use]
    pub fn new(
        access: AccessToken,
        renewer: impl Renewer,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                renewer: Box::new(renewer),
                clock: Box::new(clock),
                state: Mutex::new(State {
                    current: Arc::new(Access {
                        access,
                        generation: 0,
                    }),
                    issued_at: 0,
                    rejected: false,
                    running: None,
                    sign_in_required: false,
                    failures: 0,
                    retry_at: 0,
                }),
            }),
        }
    }

    /// The current token, waiting for a renewal only when no usable token remains.
    ///
    /// # Errors
    /// * [`AccessError::Unavailable`] when no usable token remains (expired, about to expire or
    ///   refused) and no renewal has produced one within the time a client waits
    /// * [`AccessError::SignInRequired`] when no usable token remains and renewing needs the owner
    ///
    /// # Panics
    /// When it has to start or wait for a renewal outside a Tokio runtime with time enabled.
    pub async fn acquire(&self) -> Result<Arc<Access>, AccessError> {
        let running = {
            let mut state = self.inner.lock();
            let now = (self.inner.clock)();
            let expires_at = state.current.access.expires_at;
            let usable =
                !state.rejected && expires_at > now.saturating_add(MINIMUM_VALIDITY_SECONDS);
            let due = state.rejected || expires_at <= now.saturating_add(RENEW_AHEAD_SECONDS);
            if due && state.running.is_none() && now >= state.retry_at {
                let refused = state.rejected.then(|| state.current.access.token.clone());
                state.running = Some(self.start_renewal(refused));
            }
            if usable {
                return Ok(Arc::clone(&state.current));
            }
            if state.sign_in_required && state.running.is_none() {
                return Err(AccessError::SignInRequired);
            }
            state
                .running
                .clone()
                .ok_or_else(|| AccessError::Unavailable {
                    retry_after_seconds: state.retry_at.saturating_sub(now).max(1),
                })?
        };
        Self::outcome(running).await
    }

    /// Report that the upstream refused the token of `generation`, and get a replacement.
    ///
    /// Many requests can fail with the same token at once. Only the first report renews it; later
    /// ones receive the token that replaced it.
    ///
    /// # Errors
    /// * [`AccessError::Refused`] when the refused token was only just issued
    /// * Otherwise as [`Self::acquire`]
    ///
    /// # Panics
    /// As [`Self::acquire`].
    pub async fn replace_rejected(&self, generation: u64) -> Result<Arc<Access>, AccessError> {
        {
            let mut state = self.inner.lock();
            if state.current.generation == generation && !state.rejected {
                let now = (self.inner.clock)();
                if now < state.issued_at.saturating_add(FRESH_SECONDS) {
                    return Err(AccessError::Refused);
                }
                state.rejected = true;
            }
        }
        self.acquire().await
    }

    async fn outcome(mut running: watch::Receiver<Outcome>) -> Result<Arc<Access>, AccessError> {
        let unavailable = AccessError::Unavailable {
            retry_after_seconds: FIRST_RETRY_SECONDS,
        };
        tokio::time::timeout(CLIENT_WAIT, running.wait_for(Option::is_some))
            .await
            .map_err(|_| unavailable)?
            .map_err(|_| unavailable)?
            .clone()
            .unwrap_or(Err(unavailable))
    }

    /// Run one renewal detached from the calling client.
    fn start_renewal(&self, refused: Option<String>) -> watch::Receiver<Outcome> {
        let (sender, receiver) = watch::channel(None);
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            // The inner task contains a panicking renewer, so waiting clients still get an answer.
            let renewal = inner.renewer.renew(refused);
            let renewed = tokio::spawn(renewal)
                .await
                .unwrap_or(Err(RenewError::Unavailable));
            let outcome = inner.settle(renewed);
            sender.send_replace(Some(outcome));
        });
        receiver
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Every critical section leaves the state consistent, so a poisoned lock is still usable.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settle(&self, renewed: Result<AccessToken, RenewError>) -> Result<Arc<Access>, AccessError> {
        let now = (self.clock)();
        let mut state = self.lock();
        state.running = None;
        match renewed {
            Ok(access) => {
                state.current = Arc::new(Access {
                    access,
                    generation: state.current.generation.saturating_add(1),
                });
                state.issued_at = now;
                state.rejected = false;
                state.sign_in_required = false;
                state.failures = 0;
                state.retry_at = 0;
                Ok(Arc::clone(&state.current))
            }
            Err(RenewError::Unavailable) => {
                let delay = retry_delay(state.failures);
                state.failures = state.failures.saturating_add(1);
                state.retry_at = now.saturating_add(delay);
                Err(AccessError::Unavailable {
                    retry_after_seconds: delay,
                })
            }
            Err(RenewError::SignInRequired) => {
                state.sign_in_required = true;
                state.retry_at = now.saturating_add(SIGN_IN_CHECK_SECONDS);
                drop(state);
                Err(AccessError::SignInRequired)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    /// A login whose renewals finish only when the test allows them to.
    struct Login {
        shared: SharedAccess,
        now: Arc<AtomicU64>,
        renewals: Arc<AtomicUsize>,
        gate: Arc<Semaphore>,
        result: Arc<Mutex<Option<RenewError>>>,
    }

    struct Gated {
        now: Arc<AtomicU64>,
        renewals: Arc<AtomicUsize>,
        gate: Arc<Semaphore>,
        result: Arc<Mutex<Option<RenewError>>>,
    }

    impl Renewer for Gated {
        fn renew(&self, _refused: Option<String>) -> Renewal {
            let number = self.renewals.fetch_add(1, Ordering::SeqCst) + 1;
            let gate = Arc::clone(&self.gate);
            let result = Arc::clone(&self.result);
            let now = Arc::clone(&self.now);
            Box::pin(async move {
                gate.acquire().await.expect("gate").forget();
                let failure = *result.lock().expect("result");
                failure.map_or_else(
                    || {
                        Ok(AccessToken {
                            token: format!("token-{number}"),
                            expires_at: now.load(Ordering::SeqCst) + 3600,
                        })
                    },
                    Err,
                )
            })
        }
    }

    fn login(now: u64, expires_at: u64) -> Login {
        let now = Arc::new(AtomicU64::new(now));
        let renewals = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let result = Arc::new(Mutex::new(None));
        let clock = Arc::clone(&now);
        let shared = SharedAccess::new(
            AccessToken {
                token: "token-0".into(),
                expires_at,
            },
            Gated {
                now: Arc::clone(&now),
                renewals: Arc::clone(&renewals),
                gate: Arc::clone(&gate),
                result: Arc::clone(&result),
            },
            move || clock.load(Ordering::SeqCst),
        );
        Login {
            shared,
            now,
            renewals,
            gate,
            result,
        }
    }

    impl Login {
        fn count(&self) -> usize {
            self.renewals.load(Ordering::SeqCst)
        }

        async fn until(&self, condition: impl Fn(&Self) -> bool + Send + Sync) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !condition(self) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("condition");
        }

        async fn until_idle(&self) {
            self.until(|login| login.shared.inner.lock().running.is_none())
                .await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn clients_meeting_an_expired_token_share_one_renewal() {
        let login = login(10_000, 9_000);
        let clients = (0..50)
            .map(|_| {
                let shared = login.shared.clone();
                tokio::spawn(async move { shared.acquire().await })
            })
            .collect::<Vec<_>>();
        login.until(|login| login.count() == 1).await;
        login.gate.add_permits(50);
        for client in clients {
            let access = client.await.expect("client").expect("access");
            assert_eq!(access.access.token, "token-1");
        }
        assert_eq!(login.count(), 1);
    }

    #[tokio::test]
    async fn a_token_near_expiry_keeps_serving_while_it_is_renewed() {
        let login = login(10_000, 10_300);
        for _ in 0..5 {
            let access = login.shared.acquire().await.expect("access");
            assert_eq!(access.access.token, "token-0");
        }
        login.until(|login| login.count() == 1).await;
        login.gate.add_permits(1);
        login.until_idle().await;
        let access = login.shared.acquire().await.expect("access");
        assert_eq!(access.access.token, "token-1");
        assert_eq!(login.count(), 1);
    }

    #[tokio::test]
    async fn a_client_disconnecting_does_not_abandon_the_renewal() {
        let login = login(10_000, 9_000);
        let shared = login.shared.clone();
        let client = tokio::spawn(async move { shared.acquire().await });
        login.until(|login| login.count() == 1).await;
        client.abort();
        assert!(client.await.expect_err("aborted").is_cancelled());
        login.gate.add_permits(1);
        login.until_idle().await;
        let access = login.shared.acquire().await.expect("access");
        assert_eq!(access.access.token, "token-1");
        assert_eq!(login.count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_rejections_of_one_token_renew_it_once() {
        let login = login(10_000, 20_000);
        login.gate.add_permits(50);
        let clients = (0..50)
            .map(|_| {
                let shared = login.shared.clone();
                tokio::spawn(async move { shared.replace_rejected(0).await })
            })
            .collect::<Vec<_>>();
        for client in clients {
            let access = client.await.expect("client").expect("access");
            assert_eq!(access.generation, 1);
        }
        assert_eq!(login.count(), 1);
        // A new token that is refused at once is not stale, so it is not renewed in a loop.
        assert_eq!(
            login.shared.replace_rejected(1).await,
            Err(AccessError::Refused)
        );
        assert_eq!(login.count(), 1);
    }

    #[tokio::test]
    async fn an_outage_keeps_the_valid_token_and_retries_after_a_delay() {
        let login = login(10_000, 10_300);
        *login.result.lock().expect("result") = Some(RenewError::Unavailable);
        login.gate.add_permits(1);
        login.shared.acquire().await.expect("still valid");
        login.until(|login| login.count() == 1).await;
        login.until_idle().await;
        login.shared.acquire().await.expect("still valid");
        assert_eq!(login.count(), 1, "no retry before the delay");

        *login.result.lock().expect("result") = None;
        login.gate.add_permits(1);
        login.now.store(10_002, Ordering::SeqCst);
        login.shared.acquire().await.expect("still valid");
        login.until(|login| login.count() == 2).await;
        login.until_idle().await;
        let access = login.shared.acquire().await.expect("renewed");
        assert_eq!(access.access.token, "token-2");
    }

    #[tokio::test]
    async fn an_outage_after_expiry_reports_when_to_retry() {
        let login = login(10_000, 9_000);
        *login.result.lock().expect("result") = Some(RenewError::Unavailable);
        login.gate.add_permits(1);
        let unavailable = Err(AccessError::Unavailable {
            retry_after_seconds: 2,
        });
        assert_eq!(login.shared.acquire().await, unavailable);
        assert_eq!(login.shared.acquire().await, unavailable);
        assert_eq!(login.count(), 1);
    }

    #[tokio::test]
    async fn a_refused_login_asks_for_sign_in_and_recovers_afterwards() {
        let login = login(10_000, 9_000);
        *login.result.lock().expect("result") = Some(RenewError::SignInRequired);
        login.gate.add_permits(1);
        for _ in 0..3 {
            assert_eq!(
                login.shared.acquire().await,
                Err(AccessError::SignInRequired)
            );
        }
        assert_eq!(login.count(), 1, "clients do not repeat a refused renewal");

        *login.result.lock().expect("result") = None;
        login.gate.add_permits(1);
        login.now.store(10_060, Ordering::SeqCst);
        let access = login.shared.acquire().await.expect("signed in again");
        assert_eq!(access.access.token, "token-2");
    }

    #[tokio::test]
    async fn a_panicking_renewer_still_answers_waiting_clients() {
        struct Panics;
        impl Renewer for Panics {
            fn renew(&self, _refused: Option<String>) -> Renewal {
                Box::pin(async { panic!("renewer") })
            }
        }
        let shared = SharedAccess::new(
            AccessToken {
                token: "token-0".into(),
                expires_at: 0,
            },
            Panics,
            || 10_000,
        );
        assert!(matches!(
            shared.acquire().await,
            Err(AccessError::Unavailable { .. })
        ));
    }

    #[test]
    fn debug_output_omits_the_token() {
        let access = AccessToken {
            token: "private-value".into(),
            expires_at: 1,
        };
        assert!(!format!("{access:?}").contains("private-value"));
    }
}
