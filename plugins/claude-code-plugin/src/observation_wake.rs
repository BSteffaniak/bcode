//! Wake signal between the native stream reader and a bounded waiting `observe`.
//! A sequence change means the next page may differ; it is never delivery evidence.

use tokio::sync::watch;

#[derive(Default)]
pub struct ObservationWake(watch::Sender<u64>);

impl ObservationWake {
    pub fn notify(&self) {
        self.0
            .send_modify(|sequence| *sequence = sequence.wrapping_add(1));
    }

    pub fn sequence(&self) -> u64 {
        *self.0.borrow()
    }

    /// Wait for the sequence to move past `seen`.
    pub async fn changed(&self, seen: u64) {
        // This holds the sender, so the wait ends only by a notification.
        let _ = self
            .0
            .subscribe()
            .wait_for(|sequence| *sequence != seen)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::ObservationWake;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn waits_until_notified_or_timeout() {
        let wake = Arc::new(ObservationWake::default());
        let seen = wake.sequence();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), wake.changed(seen))
                .await
                .is_err()
        );

        let notifier = Arc::clone(&wake);
        let delayed = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            notifier.notify();
        });
        wake.changed(seen).await;
        delayed.await.unwrap();
        // A notification before the wait begins is not lost.
        let seen = wake.sequence();
        wake.notify();
        wake.changed(seen).await;
    }
}
