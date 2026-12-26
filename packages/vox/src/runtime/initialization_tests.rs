//! Delivery-fence behavior; never opens real adapters.
use super::*;

struct BlockingSink {
    entered: SyncSender<()>,
    release: Receiver<()>,
    delivered: Arc<AtomicUsize>,
}

impl TextSink for BlockingSink {
    fn deliver(&mut self, _: &str, cancel: &Cancellation) -> Result<()> {
        self.entered.send(()).expect("signal delivery entry");
        self.release
            .recv_timeout(Duration::from_secs(3))
            .expect("release delivery");
        cancel.check()?;
        self.delivered.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn cancellation_at_delivery_boundary_is_propagated_without_retry() {
    let counts = Arc::new(Counts::default());
    let (entered_tx, entered) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let (recognition_tx, _) = mpsc::sync_channel(1);
    let (_, recognition_rx) = mpsc::sync_channel(1);
    let delivered = Arc::new(AtomicUsize::new(0));
    let handle = Runtime::new(
        Config::default(),
        Box::new(FakeAudio(Arc::clone(&counts), false)),
        Box::new(FakeRecognizer {
            counts,
            entered: recognition_tx,
            release: recognition_rx,
            block: false,
        }),
        Box::new(FakeGate(true)),
        Box::new(FakeProcessor),
        Box::new(BlockingSink {
            entered: entered_tx,
            release: release_rx,
            delivered: Arc::clone(&delivered),
        }),
    )
    .into_handle()
    .expect("start injected runtime");
    start_and_stop(&handle);
    entered
        .recv_timeout(Duration::from_secs(2))
        .expect("delivery entered");
    assert!(matches!(handle.status(), Status::Delivering { .. }));
    handle.action(Action::Cancel).expect("cancel delivery");
    assert_eq!(handle.status(), Status::Idle);
    let shared = Arc::downgrade(&handle.controller.shared);
    release.send(()).expect("release");
    drop(handle);
    let deadline = Instant::now() + Duration::from_secs(2);
    while shared.strong_count() > 0 {
        assert!(Instant::now() < deadline, "workers did not exit");
        thread::yield_now();
    }
    assert_eq!(delivered.load(Ordering::SeqCst), 0);
}
