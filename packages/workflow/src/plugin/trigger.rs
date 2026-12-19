//! Plugin trigger kinds: a trigger that polls the contributing plugin for events after its
//! cursor and admits each one atomically with its cursor.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::contract::trigger::client::{PollEndpoint, PollRequest};
use bcode_workflow_models::contract::{
    INVALID_CONFIG_CODE, TriggerKindDescriptor, TriggerPollRequest, TriggerPollResponse, trigger,
};
use serde_json::{Value, json};

use super::{PluginCallError, PluginServices, call_endpoint};
use crate::trigger::{
    BoundTrigger, StopSignal, TriggerError, TriggerHandle, TriggerKind, TriggerSink,
    effective_config,
};

/// Extra time a poll call may take beyond the wait it grants the plugin.
const CALL_SLACK: Duration = Duration::from_secs(10);

/// A trigger kind contributed by a plugin through `workflow-trigger/v1`.
///
/// A running binding loops on `poll` calls: each passes the binding's durable
/// cursor and lets the plugin wait up to the configured poll wait for something to happen.
/// Every returned event goes through [`TriggerSink::emit`], which admits its run and moves the
/// cursor to the event's `cursor_after` in one storage transaction, and the loop continues from
/// that cursor. A crash between admission and the next poll therefore loses nothing and
/// admits nothing twice: the next start resumes from the stored cursor, and an event produced
/// again finds its run through its idempotency key.
#[derive(Debug, Clone)]
pub struct PluginTriggerKind {
    plugin_id: String,
    descriptor: TriggerKindDescriptor,
    services: Arc<dyn PluginServices>,
    wait: Duration,
}

impl PluginTriggerKind {
    /// The kind `descriptor` describes, polled from `plugin_id` through `services`, letting the
    /// plugin wait up to `wait` per poll.
    #[must_use]
    pub fn new(
        plugin_id: impl Into<String>,
        descriptor: TriggerKindDescriptor,
        services: Arc<dyn PluginServices>,
        wait: Duration,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            descriptor,
            services,
            wait,
        }
    }

    /// The contributing plugin.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
}

fn trigger_failure(error: PluginCallError) -> TriggerError {
    match error {
        PluginCallError::Service { code, message } if code == INVALID_CONFIG_CODE => {
            TriggerError::Config(message)
        }
        other => TriggerError::Failed(other.to_string()),
    }
}

struct Poller {
    services: Arc<dyn PluginServices>,
    plugin_id: String,
    request: TriggerPollRequest,
    sink: TriggerSink,
}

impl Poller {
    async fn poll(&self) -> Result<TriggerPollResponse, TriggerError> {
        let timeout = Duration::from_millis(self.request.wait_ms).saturating_add(CALL_SLACK);
        let request = PollRequest {
            request: self.request.clone(),
        };
        call_endpoint::<PollEndpoint>(&self.services, &self.plugin_id, &request, timeout)
            .await
            .map_err(trigger_failure)
    }

    async fn run(mut self, mut stop: StopSignal) -> Result<(), TriggerError> {
        while !stop.is_stopped() {
            let response = tokio::select! {
                () = stop.stopped() => return Ok(()),
                response = self.poll() => response?,
            };
            for event in response.events {
                let cursor = event.cursor_after.clone();
                self.sink.emit(event).await?;
                self.request.cursor = Some(cursor);
            }
            if let Some(cursor) = response.cursor
                && self.request.cursor.as_ref() != Some(&cursor)
            {
                self.sink.advance(cursor.clone()).await?;
                self.request.cursor = Some(cursor);
            }
            if response.finished {
                return Ok(());
            }
            if let Some(retry_after) = response.retry_after_ms.filter(|ms| *ms > 0) {
                let at = self.sink.now().saturating_add(retry_after);
                let clock = Arc::clone(self.sink.clock());
                tokio::select! {
                    () = stop.stopped() => return Ok(()),
                    () = clock.sleep_until(at) => {}
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl TriggerKind for PluginTriggerKind {
    fn kind(&self) -> &str {
        &self.descriptor.kind
    }

    fn version(&self) -> u32 {
        self.descriptor.version
    }

    fn config_schema(&self) -> Value {
        self.descriptor
            .config
            .as_ref()
            .map_or_else(|| json!({"type": "object"}), Clone::clone)
    }

    async fn start(
        &self,
        binding: &BoundTrigger,
        cursor: Option<Value>,
        sink: TriggerSink,
    ) -> Result<TriggerHandle, TriggerError> {
        if !self
            .services
            .providers(trigger::INTERFACE_ID_STR)
            .contains(&self.plugin_id)
        {
            return Err(TriggerError::Failed(format!(
                "plugin {} is not available",
                self.plugin_id
            )));
        }
        let poller = Poller {
            services: Arc::clone(&self.services),
            plugin_id: self.plugin_id.clone(),
            request: TriggerPollRequest {
                kind: self.descriptor.kind.clone(),
                binding: binding.id.to_string(),
                config: effective_config(&binding.binding),
                cursor,
                wait_ms: u64::try_from(self.wait.as_millis()).unwrap_or(u64::MAX),
                max_events: 64,
            },
            sink,
        };
        Ok(TriggerHandle::spawn(move |stop| poller.run(stop)))
    }
}
