//! Composer contributors of dynamically loaded frontends.
//!
//! A contributor in this program inspects the composer's text at once. One of a loaded frontend
//! does it on a worker: the frame loop leaves the text with it and goes on, and asks again when
//! the answer arrived. Typing never waits for it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use bcode_plugin_sdk::composer::{
    ComposerActivation, ComposerDocument, PluginOwnedComposerContribution,
};
use bcode_plugin_sdk::definition::ProductExtensions;
use bcode_plugin_sdk::tui::portable as wire;
use bmux_tui_runtime::InvalidationSignal;
use tokio::sync::watch;

/// What the contributors of enabled plugins say about one revision of the composer's text.
#[derive(Debug, PartialEq, Eq)]
pub enum ComposerActivationState {
    /// No contributor takes it.
    None,
    /// The first contributor that takes it, in the order of the plugins' priorities.
    Active(PluginOwnedComposerContribution, ComposerActivation),
    /// A loaded frontend that comes first was asked and has not answered yet.
    /// [`super::PluginTuiPresentation::frontend_ready`] tells when it did.
    Pending,
}

/// What one contributor says; `None` while a loaded frontend was not heard.
pub type ContributorAnswer = Option<Option<ComposerActivation>>;

/// The composer contributors of one loaded frontend.
pub struct RemoteComposer {
    kinds: BTreeSet<String>,
    /// The latest text. A revision that another one replaced before the worker came to it is
    /// not inspected.
    wanted: watch::Sender<Option<Arc<ComposerDocument>>>,
    answer: Arc<Mutex<Answer>>,
}

#[derive(Default)]
struct Answer {
    /// The text that `activations` are about.
    document: Option<Arc<ComposerDocument>>,
    activations: BTreeMap<String, ComposerActivation>,
    /// The frontend failed; its contributors take nothing from now on.
    failed: bool,
}

impl RemoteComposer {
    /// Start the worker for contributors of `kinds`. `ready` tells the frame loop of each
    /// answer.
    pub(super) fn start(
        owner: ProductExtensions,
        plugin_id: String,
        kinds: BTreeSet<String>,
        ready: InvalidationSignal,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let (wanted, mut latest) = watch::channel(None::<Arc<ComposerDocument>>);
        let answer = Arc::new(Mutex::new(Answer::default()));
        let answered = Arc::clone(&answer);
        runtime.spawn(async move {
            while latest.changed().await.is_ok() {
                let Some(document) = latest.borrow_and_update().clone() else {
                    continue;
                };
                let activations = activate(&owner, &document).await;
                let Ok(mut answer) = answered.lock() else {
                    break;
                };
                answer.failed = activations.is_none();
                answer.activations = activations.unwrap_or_default();
                answer.document = Some(document);
                let failed = answer.failed;
                drop(answer);
                ready.request();
                if failed {
                    // A failed operation is not replayed.
                    tracing::warn!("the frontend of plugin '{plugin_id}' completes no more");
                    break;
                }
            }
        });
        Self {
            kinds,
            wanted,
            answer,
        }
    }

    /// What the contributor of `kind` says about `document`. Asks the frontend if it was not
    /// asked yet.
    pub(super) fn activate(&self, kind: &str, document: &ComposerDocument) -> ContributorAnswer {
        // The rules of `PluginComposerRegistry::activate`, before anything crosses.
        if !self.kinds.contains(kind)
            || document.validate().is_err()
            || !document.allows_activation()
        {
            return Some(None);
        }
        let Ok(answer) = self.answer.lock() else {
            return Some(None);
        };
        if answer.failed {
            return Some(None);
        }
        if answer.document.as_deref() == Some(document) {
            return Some(
                answer
                    .activations
                    .get(kind)
                    .filter(|activation| activation.validate(document).is_ok())
                    .cloned(),
            );
        }
        drop(answer);
        self.wanted.send_if_modified(|wanted| {
            let asked = wanted.as_deref() == Some(document);
            if !asked {
                *wanted = Some(Arc::new(document.clone()));
            }
            !asked
        });
        None
    }
}

/// The activations of `document` by contributor kind, or `None` if the frontend failed.
async fn activate(
    owner: &ProductExtensions,
    document: &Arc<ComposerDocument>,
) -> Option<BTreeMap<String, ComposerActivation>> {
    let request = wire::Request::ActivateComposer {
        document: Arc::clone(document),
    };
    match super::dynamic::invoke(owner, request).await {
        Ok(wire::Response::ComposerActivations(activations)) => Some(activations),
        Ok(_) | Err(_) => None,
    }
}
