//! Remember the requested sidebar, not its transient focus or rendered size.

use std::path::PathBuf;
use std::time::Duration;

use bcode_config::SavedTuiSidebar;
use tokio::sync::watch;

use crate::app::BmuxApp;

const fn snapshot(app: &BmuxApp) -> SavedTuiSidebar {
    SavedTuiSidebar {
        visible: app.monitor_pinned(),
        width: app.sidebar_width(),
    }
}

/// One pending value and at most one blocking write, even during a long drag.
pub struct SidebarWriter {
    latest: watch::Sender<SavedTuiSidebar>,
    worker: tokio::task::JoinHandle<()>,
}

impl SidebarWriter {
    #[must_use]
    pub(crate) fn start(app: &BmuxApp) -> Self {
        Self::start_at(bcode_config::default_tui_state_path(), snapshot(app))
    }

    fn start_at(path: PathBuf, initial: SavedTuiSidebar) -> Self {
        let (latest, mut changes) = watch::channel(initial);
        let worker = tokio::spawn(async move {
            let mut saved = initial;
            while changes.changed().await.is_ok() {
                // Restart the quiet period on each change. Closing the channel on
                // shutdown ends the wait immediately and flushes the last choice.
                while matches!(
                    tokio::time::timeout(Duration::from_millis(350), changes.changed()).await,
                    Ok(Ok(()))
                ) {}
                let sidebar = *changes.borrow_and_update();
                if sidebar == saved {
                    continue;
                }
                let target = path.clone();
                let write = tokio::task::spawn_blocking(move || {
                    bcode_config::set_tui_sidebar_at(&target, sidebar)
                });
                if matches!(write.await, Ok(Ok(_))) {
                    saved = sidebar;
                } else {
                    tracing::warn!("could not save sidebar preference in interactive TUI state");
                }
            }
        });
        Self { latest, worker }
    }

    pub(crate) fn observe(&self, app: &BmuxApp) {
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
        let writer = SidebarWriter::start_at(path.clone(), initial);
        writer.observe(&app);
        app.restore_sidebar(!initial.visible, 48);
        writer.observe(&app);
        app.restore_sidebar(initial.visible, initial.width);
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
        assert_eq!(
            bcode_config::load_tui_sidebar_from(&path).unwrap(),
            Some(SavedTuiSidebar {
                visible: true,
                width: 48
            })
        );
    }
}
