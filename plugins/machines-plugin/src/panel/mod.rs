//! The control panel: every machine and agent on one screen, with what can be done about them.
//!
//! [`bcode_machines_ui`] draws it. Here is what it shows and what does the work:
//!
//! * [`look`] and [`talk`] read what is on a machine, over the connection of the commands. Nothing
//!   has to be installed there but Bcode.
//! * [`events`] follows sessions over the machine's session bridge, and [`transcript`] draws them as
//!   Bcode draws its own.
//! * [`watch`] decides when machines and providers are asked, and keeps what they told.
//! * [`fleet`] turns that into what the panel shows.
//! * [`act`] does what is asked for, and [`work`] keeps what takes long, also when the panel is
//!   closed.
//!
//! `bcode machine` shows it on its own terminal ([`run`]), and `/machines` inside Bcode
//! ([`surface`]).

mod act;
mod appearance;
mod events;
mod fleet;
mod host;
mod look;
pub mod surface;
mod talk;
mod transcript;
mod watch;
mod work;

use bcode_machines_ui::run::{RunOptions, handoff};
use host::{Door, Host};
use std::sync::Arc;
use work::Works;

/// Show the panel on this terminal until the user leaves it, and until nothing would be lost by its
/// end.
pub async fn run() -> Result<(), String> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|error| error.to_string())?;
    let (terminal, requests) = handoff();
    let host = Host::new(runtime, Door::Terminal(terminal));
    let (theme, watcher) = appearance::follow(host.presenter());
    host.present(&theme);
    let works = host.works();
    let result = bcode_machines_ui::run::run(RunOptions {
        host: Arc::new(host),
        handoff: Some(requests),
    });
    drop(watcher);
    finish(&works).await;
    result.map_err(|error| error.to_string())
}

/// Wait for what would end with this process, and tell what goes on without it.
async fn finish(works: &Works) {
    let held = works.leave();
    if !held.is_empty() {
        eprintln!("{}… (ctrl+c does not wait for it)", held.join(", "));
    }
    let settled = tokio::select! {
        settled = works.settled() => settled,
        _ = tokio::signal::ctrl_c() => {
            eprintln!("Stopped waiting. It may still happen.");
            return;
        }
    };
    let (failures, on) = settled;
    for failure in failures {
        eprintln!("{failure}");
    }
    for (what, log) in on {
        eprintln!(
            "{what} goes on in the background and tells how in {}",
            log.display()
        );
    }
}
