//! Registering the ready-made embedded daemon host from async code when the process already has
//! another in-process host.
//!
//! The registration is process-wide, so this file is its own test binary with one test.

use std::sync::Arc;

use bcode_server::InProcessServerOptions;
use bcode_server::embedded_host::{
    EmbeddedDaemonHost, EmbeddedDaemonHostError, EmbeddedDaemonHostOptions,
};

#[tokio::test]
async fn a_second_host_is_refused_without_a_panic_in_async_code() {
    assert!(bcode_daemon_lifecycle::register_in_process_daemon_host(
        Arc::new(|_| Ok(()))
    ));
    let options = EmbeddedDaemonHostOptions {
        server: InProcessServerOptions {
            static_plugins: Vec::new(),
            host_name: "embedded host test".to_owned(),
            bcode_cli: None,
            idle_shutdown: false,
            private_env: Vec::new(),
        },
        thread_name: "embedded-test-daemon".to_owned(),
    };
    for _ in 0..2 {
        assert_eq!(
            EmbeddedDaemonHost::register(options.clone()).err(),
            Some(EmbeddedDaemonHostError::AlreadyRegistered)
        );
    }
    assert!(EmbeddedDaemonHost::get().is_none());
}
