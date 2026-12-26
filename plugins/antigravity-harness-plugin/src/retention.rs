//! Connection-local delivery receipts and canonical read-only hydration handoff.
use crate::transport::AcpError;
use bcode_harness_models::{
    HarnessCanonicalAck, HarnessHydrationReply, HarnessHydrationRequest, HarnessNativeReference,
    HarnessObservation, HarnessRetentionContext, HarnessRetentionPage, MAX_HARNESS_ITEMS,
    harness_observations_digest,
};
use std::collections::BTreeMap;

pub struct Retention {
    connection: String,
    delivered: Option<(HarnessRetentionPage, Vec<HarnessObservation>)>,
    acknowledged: Option<HarnessCanonicalAck>,
    requests: BTreeMap<HarnessNativeReference, HarnessHydrationRequest>,
    /// Lookups answered by the replies applied last. An attempt at a page can be lost after
    /// that; the host then reads the same replies again, at a later revision.
    answered: BTreeMap<String, HarnessNativeReference>,
    canonical_revision: u64,
    enabled: bool,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            connection: uuid::Uuid::new_v4().to_string(),
            delivered: None,
            acknowledged: None,
            requests: BTreeMap::new(),
            answered: BTreeMap::new(),
            canonical_revision: 0,
            enabled: false,
        }
    }
}

impl Retention {
    pub(super) fn deliver(
        &mut self,
        observations: &[HarnessObservation],
    ) -> Result<HarnessRetentionPage, AcpError> {
        let page = HarnessRetentionPage {
            connection_id: self.connection.clone(),
            page_id: uuid::Uuid::new_v4().to_string(),
            observations_digest: harness_observations_digest(observations)
                .map_err(|_| AcpError::Bounds)?,
        };
        if self.enabled && self.delivered.is_some() {
            return Err(AcpError::Uncertain);
        }
        self.delivered = Some((page.clone(), observations.to_vec()));
        Ok(page)
    }

    pub(super) fn apply(
        &mut self,
        context: &HarnessRetentionContext,
        session: &str,
        generation: u64,
    ) -> Result<(Vec<HarnessObservation>, Vec<HarnessHydrationReply>), AcpError> {
        context
            .validate_for(session, generation)
            .map_err(|_| AcpError::Protocol)?;
        if context.connection_id != self.connection {
            return Err(AcpError::Stale);
        }
        if let Some(ack) = &context.acknowledgment
            && self.acknowledged.as_ref() != Some(ack)
        {
            let (page, _) = self.delivered.as_ref().ok_or(AcpError::Stale)?;
            if ack.page_id != page.page_id
                || ack.observations_digest != page.observations_digest
                || ack.canonical_revision < self.canonical_revision
            {
                return Err(AcpError::Stale);
            }
        }
        let minimum_revision = context
            .acknowledgment
            .as_ref()
            .map_or(self.canonical_revision, |ack| {
                self.canonical_revision.max(ack.canonical_revision)
            });
        let replies: Vec<_> = context
            .hydration
            .iter()
            .filter(|reply| self.answered.get(&reply.request_id) != Some(&reply.reference))
            .cloned()
            .collect();
        for reply in &replies {
            let request = self.requests.get(&reply.reference).ok_or(AcpError::Stale)?;
            if reply.request_id != request.request_id || reply.canonical_revision < minimum_revision
            {
                return Err(AcpError::Stale);
            }
        }
        let mut observations = Vec::new();
        if let Some(ack) = &context.acknowledgment
            && self.acknowledged.as_ref() != Some(ack)
        {
            observations = self.delivered.take().ok_or(AcpError::Stale)?.1;
            self.canonical_revision = ack.canonical_revision;
            self.acknowledged = Some(ack.clone());
        }
        self.enabled = true;
        if !replies.is_empty() {
            self.answered.clear();
        }
        for reply in &replies {
            self.requests.remove(&reply.reference);
            self.answered
                .insert(reply.request_id.clone(), reply.reference.clone());
        }
        Ok((observations, replies))
    }

    #[must_use]
    pub(super) const fn ready(&self) -> bool {
        !self.enabled || self.delivered.is_none()
    }

    #[allow(dead_code)]
    pub(super) fn request(&mut self, reference: HarnessNativeReference) -> Result<(), AcpError> {
        reference.validate().map_err(|_| AcpError::Protocol)?;
        if !self.requests.contains_key(&reference) {
            if self.requests.len() >= MAX_HARNESS_ITEMS {
                return Err(AcpError::Bounds);
            }
            self.requests.insert(
                reference.clone(),
                HarnessHydrationRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    reference,
                },
            );
        }
        Ok(())
    }

    #[must_use]
    pub(super) fn requests(&self) -> Vec<HarnessHydrationRequest> {
        self.requests.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{HarnessCanonicalAck, HarnessHydrationResolution};

    /// The host reads its replies again for every attempt at a page, so an attempt repeated after
    /// something else was recorded carries the same lookup at a later revision.
    #[test]
    fn a_repeated_context_is_applied_once_even_at_a_later_revision() {
        let mut retention = Retention::default();
        let reference = HarnessNativeReference {
            kind: bcode_harness_models::HarnessNativeReferenceKind::Turn,
            native_id: "turn".into(),
            native_turn_id: None,
        };
        retention.request(reference.clone()).unwrap();
        let page = retention.deliver(&[]).unwrap();
        let mut context = HarnessRetentionContext {
            connection_id: page.connection_id,
            acknowledgment: Some(HarnessCanonicalAck {
                page_id: page.page_id,
                canonical_revision: 1,
                observations_digest: page.observations_digest,
            }),
            hydration: vec![HarnessHydrationReply {
                request_id: retention.requests()[0].request_id.clone(),
                reference,
                canonical_revision: 1,
                resolution: HarnessHydrationResolution::Unavailable,
            }],
        };
        assert_eq!(retention.apply(&context, "session", 1).unwrap().1.len(), 1);
        for revision in [1, 7] {
            context.hydration[0].canonical_revision = revision;
            let (observations, replies) = retention.apply(&context, "session", 1).unwrap();
            assert!(
                observations.is_empty() && replies.is_empty(),
                "applied once"
            );
        }
        // Asking about the same reference again is a new lookup, which its own reply answers.
        retention
            .request(context.hydration[0].reference.clone())
            .unwrap();
        assert_eq!(
            retention.apply(&context, "session", 1).unwrap().1,
            Vec::new()
        );
        assert_eq!(retention.requests().len(), 1);
        context.hydration[0].request_id = "unasked".into();
        assert!(retention.apply(&context, "session", 1).is_err());
    }
}
