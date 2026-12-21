//! Remember the requested sidebar and the main screen's panel layout, not transient focus
//! or rendered size.

use std::cell::Cell;
use std::path::PathBuf;
use std::time::Duration;

use bcode_config::SavedTuiSidebar;
use tokio::sync::watch;

use crate::app::BmuxApp;

/// The saved layout, plus the visibility and width older versions read.
fn snapshot(app: &BmuxApp) -> SavedTuiSidebar {
    SavedTuiSidebar {
        visible: app.monitor_pinned(),
        width: app.sidebar_width(),
        layout: Some(app.main_panels().save_text()),
    }
}

/// One pending value and at most one blocking write, even during a long drag.
pub struct SidebarWriter {
    latest: watch::Sender<SavedTuiSidebar>,
    worker: tokio::task::JoinHandle<()>,
    /// The layout generation last observed, so unchanged layouts are not serialized again.
    observed: Cell<Option<u64>>,
}

impl SidebarWriter {
    #[must_use]
    pub(crate) fn start(app: &BmuxApp) -> Self {
        Self::start_at(bcode_config::default_tui_state_path(), snapshot(app))
    }

    fn start_at(path: PathBuf, initial: SavedTuiSidebar) -> Self {
        let (latest, mut changes) = watch::channel(initial.clone());
        let worker = tokio::spawn(async move {
            let mut saved = initial;
            while changes.changed().await.is_ok() {
                // Restart the quiet period on each change. Closing the channel on
                // shutdown ends the wait immediately and flushes the last choice.
                while matches!(
                    tokio::time::timeout(Duration::from_millis(350), changes.changed()).await,
                    Ok(Ok(()))
                ) {}
                let sidebar = changes.borrow_and_update().clone();
                if sidebar == saved {
                    continue;
                }
                let target = path.clone();
                let written = sidebar.clone();
                let write = tokio::task::spawn_blocking(move || {
                    bcode_config::set_tui_sidebar_at(&target, &written)
                });
                if matches!(write.await, Ok(Ok(_))) {
                    saved = sidebar;
                } else {
                    tracing::warn!("could not save sidebar preference in interactive TUI state");
                }
            }
        });
        Self {
            latest,
            worker,
            observed: Cell::new(None),
        }
    }

    pub(crate) fn observe(&self, app: &BmuxApp) {
        let generation = app.main_panels().generation();
        if self.observed.replace(Some(generation)) == Some(generation) {
            return;
        }
        let next = snapshot(app);
        if next != *self.latest.borrow() {
            self.latest.send_replace(next);
        }
    }

    pub(crate) async fn finish(self) {
        drop(self.latest);
        if self.worker.await.is_err() {
            tracing::warn!("sidebar preference worker stopped unexpectedly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unchanged_and_reverted_preferences_do_not_create_state() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tui.toml");
        let mut app = BmuxApp::new_with_history(None, &[], &[]);
        let initial = snapshot(&app);
        let writer = SidebarWriter::start_at(path.clone(), initial.clone());
        writer.observe(&app);
        app.restore_sidebar(!initial.visible, 48);
        writer.observe(&app);
        app.restore_sidebar(initial.visible, initial.width);
        assert_eq!(snapshot(&app), initial);
        writer.observe(&app);
        drop(app);
        writer.finish().await;
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn drag_coalesces_and_shutdown_flushes_the_last_width() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tui.toml");
        let mut app = BmuxApp::new_with_history(None, &[], &[]);
        let writer = SidebarWriter::start_at(path.clone(), snapshot(&app));
        for width in 30..=48 {
            app.restore_sidebar(true, width);
            writer.observe(&app);
            tokio::task::yield_now().await;
            assert!(!path.exists());
        }
        writer.observe(&app);
        drop(app);
        writer.finish().await;
        let saved = bcode_config::load_tui_sidebar_from(&path).unwrap().unwrap();
        assert!(saved.visible);
        assert_eq!(saved.width, 48);
        let restored = crate::main_panels::MainPanels::new();
        restored.load(&saved);
        assert!(restored.pinned());
        assert_eq!(restored.requested_width(), 48);
    }
}
