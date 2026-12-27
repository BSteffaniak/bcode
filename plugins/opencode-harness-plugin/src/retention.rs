//! Receipts of delivered pages: the next page is offered once the host has kept the last one.
use crate::server::OpenCodeError;
use bcode_harness_models::{
    HarnessCanonicalAck, HarnessObservation, HarnessRetentionContext, HarnessRetentionPage,
    harness_observations_digest,
};

/// Delivery state of one session's pages. This adapter never asks the host for old observations.
pub struct Retention {
    connection: String,
    delivered: Option<HarnessRetentionPage>,
    acknowledged: Option<HarnessCanonicalAck>,
    /// The host acknowledges pages.
    enabled: bool,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            connection: uuid::Uuid::new_v4().to_string(),
            delivered: None,
            acknowledged: None,
            enabled: false,
        }
    }
}

impl Retention {
    /// Describe a page that is about to be delivered.
    ///
    /// # Errors
    /// * `Uncertain` if the last page is not acknowledged yet.
    /// * `Bounds` if the observations cannot be digested.
    pub fn deliver(
        &mut self,
        observations: &[HarnessObservation],
    ) -> Result<HarnessRetentionPage, OpenCodeError> {
        if !self.ready() {
            return Err(OpenCodeError::Uncertain);
        }
        let page = HarnessRetentionPage {
            connection_id: self.connection.clone(),
            page_id: uuid::Uuid::new_v4().to_string(),
            observations_digest: harness_observations_digest(observations)
                .map_err(|_| OpenCodeError::Bounds)?,
        };
        self.delivered = Some(page.clone());
        Ok(page)
    }

    /// Take the host's acknowledgement. A repeated one changes nothing.
    ///
    /// # Errors
    /// * `Protocol` for a context that is invalid.
    /// * `Stale` for one that belongs to another page or connection.
    pub fn apply(
        &mut self,
        context: &HarnessRetentionContext,
        session: &str,
        generation: u64,
    ) -> Result<(), OpenCodeError> {
        context
            .validate_for(session, generation)
            .map_err(|_| OpenCodeError::Protocol)?;
        if context.connection_id != self.connection || !context.hydration.is_empty() {
            return Err(OpenCodeError::Stale);
        }
        if let Some(ack) = &context.acknowledgment
            && self.acknowledged.as_ref() != Some(ack)
        {
            let known = self.delivered.as_ref().is_some_and(|page| {
                page.page_id == ack.page_id && page.observations_digest == ack.observations_digest
            });
            let revision = self
                .acknowledged
                .as_ref()
                .map_or(0, |last| last.canonical_revision);
            if !known || ack.canonical_revision < revision {
                return Err(OpenCodeError::Stale);
            }
            self.delivered = None;
            self.acknowledged = Some(ack.clone());
        }
        self.enabled = true;
        Ok(())
    }

    /// Whether another page may be delivered.
    #[must_use]
    pub const fn ready(&self) -> bool {
        !self.enabled || self.delivered.is_none()
    }
}
