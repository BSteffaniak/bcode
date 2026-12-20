//! Long-lived plugin service notification streams.
//!
//! A notification stream is one `plugin-notification/v1` `watch` invocation
//! ([`bcode_plugin_models::notification`]) of one watched interface that stays open while the host consumes it; the provider emits change notifications as ordinary
//! invocation events under the consumer's credit window (see `event_credit`). Streams are
//! admitted through their own bounded lane, so they never occupy capacity reserved for tool,
//! model or query work, but each still holds one of its plugin's declared concurrency slots.
//! Only concurrently executed plugins can serve one; an exclusive plugin's single worker would
//! otherwise be held for the life of the stream.
//!
//! Deactivating the runtime closes the lane and cancels every open stream before plugins are
//! deactivated, so a watch never holds plugin shutdown.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use bcode_plugin_models::notification::contract;
use tokio::sync::oneshot;

use crate::{
    PluginExecutorKind, PluginInvocationCancelHandle, PluginInvocationClass, PluginInvocationId,
    PluginInvocationScope, PluginLoadError, PluginResourceLimiter, PluginRuntimeHost,
    StreamingServiceInvocation, StreamingServiceInvocationEvent, event_credit,
    next_plugin_invocation_id,
};

/// Notification streams one runtime holds open at most, across all plugins.
pub const MAX_NOTIFICATION_STREAMS: usize = 32;

/// The runtime's notification-stream lane and the streams open on it.
#[derive(Debug)]
pub struct NotificationStreams {
    limiter: PluginResourceLimiter,
    open: Mutex<BTreeMap<PluginInvocationId, PluginInvocationCancelHandle>>,
}

impl Default for NotificationStreams {
    fn default() -> Self {
        Self {
            limiter: PluginResourceLimiter::new(MAX_NOTIFICATION_STREAMS, MAX_NOTIFICATION_STREAMS),
            open: Mutex::default(),
        }
    }
}

impl NotificationStreams {
    fn open(
        &self,
    ) -> std::sync::MutexGuard<'_, BTreeMap<PluginInvocationId, PluginInvocationCancelHandle>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reject new streams and cancel every open one.
    pub fn close(&self) {
        self.limiter.close();
        let open = std::mem::take(&mut *self.open());
        for cancel in open.into_values() {
            cancel.cancel();
        }
    }

    fn is_closed(&self) -> bool {
        self.limiter.global.is_closed()
    }
}

/// One open notification stream. Dropping it cancels the provider's watch.
#[derive(Debug)]
pub struct PluginNotificationStream {
    invocation: StreamingServiceInvocation,
    streams: Arc<NotificationStreams>,
    id: PluginInvocationId,
}

impl PluginNotificationStream {
    /// Wait for the provider's next notification event, or its final response once the watch
    /// ended.
    ///
    /// # Errors
    ///
    /// Returns an error when the invocation ended without a response, or was already finished.
    pub async fn next_event(&mut self) -> Result<StreamingServiceInvocationEvent, PluginLoadError> {
        self.invocation.next_event().await
    }

    /// Request the provider to end the watch.
    pub fn cancel(&self) {
        self.invocation.cancel.cancel();
    }
}

impl Drop for PluginNotificationStream {
    fn drop(&mut self) {
        self.streams.open().remove(&self.id);
    }
}

impl PluginRuntimeHost {
    /// Open `plugin_id`'s notification stream for `interface_id`.
    ///
    /// Admission waits for a slot on the runtime's notification lane (at most
    /// [`MAX_NOTIFICATION_STREAMS`]) and for one of the plugin's own concurrency slots.
    ///
    /// # Errors
    ///
    /// Returns an error when the plugin is not loaded, does not declare `interface_id` or
    /// `plugin-notification/v1`, runs exclusively, or the runtime is shutting down.
    pub async fn open_notification_stream(
        &self,
        plugin_id: &str,
        interface_id: &str,
    ) -> Result<PluginNotificationStream, PluginLoadError> {
        let executor = self
            .executors
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| PluginLoadError::PluginNotLoaded(plugin_id.to_owned()))?;
        let unsupported = |reason: &str| PluginLoadError::NotificationStreamUnsupported {
            plugin_id: plugin_id.to_owned(),
            reason: reason.to_owned(),
        };
        let declares = |declared: &str| {
            executor
                .manifest
                .services
                .iter()
                .any(|service| service.interface_id == declared)
        };
        if !declares(interface_id) {
            return Err(unsupported("the plugin does not declare this interface"));
        }
        if !declares(contract::INTERFACE_ID_STR) {
            return Err(unsupported("the plugin does not serve notifications"));
        }
        if matches!(executor.executor, PluginExecutorKind::Exclusive(_)) {
            return Err(unsupported("the plugin runs exclusively"));
        }
        let payload = bcode_plugin_models::notification::watch_payload(interface_id)
            .map_err(|_| unsupported("the watch request did not encode"))?;
        let class = PluginInvocationClass::Service;
        let resource_permit = self
            .acquire_service_resources_in(
                &executor,
                &PluginInvocationScope::Global,
                class,
                &self.notification_streams.limiter,
            )
            .await?;
        let (response, response_receiver) = oneshot::channel();
        let (event_sender, event_receiver) = event_credit::event_channel();
        let invocation_id = next_plugin_invocation_id();
        let cancel = PluginInvocationCancelHandle {
            id: invocation_id,
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
        };
        self.notification_streams
            .open()
            .insert(invocation_id, cancel.clone());
        let invocation = executor
            .start_service_with_events_scoped(
                contract::INTERFACE_ID_STR.to_owned(),
                contract::OP_WATCH.as_str().to_owned(),
                payload,
                class,
                PluginInvocationScope::Global,
                invocation_id,
                cancel.clone(),
                None,
                response,
                event_sender,
                response_receiver,
                event_receiver,
                Arc::new(resource_permit),
            )
            .await;
        let stream = match invocation {
            Ok(invocation) => PluginNotificationStream {
                invocation,
                streams: Arc::clone(&self.notification_streams),
                id: invocation_id,
            },
            Err(error) => {
                self.notification_streams.open().remove(&invocation_id);
                return Err(error);
            }
        };
        // A close that raced admission must still end this stream.
        if self.notification_streams.is_closed() {
            cancel.cancel();
        }
        Ok(stream)
    }
}
