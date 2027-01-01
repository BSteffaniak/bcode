//! A running Boat can still be filling its disk with packed layers.
use crate::{
    packs::ARRIVING,
    providers::Provider,
    setup::{login, remote_within},
};
use bcode_machine_models::Machine;
use std::time::Duration;

pub fn supported(provider: &Provider<'_>) -> bool {
    provider
        .offered()
        .told(bcode_machine_models::Ability::SetupDiskProbe)
        .is_some_and(|ability| ability.missing.is_none())
}

const LIMIT: Duration = Duration::from_secs(10);
const SPACE: &str = r#"LC_ALL=C df -Pk "$HOME" | awk 'END {print "space", $3, $4}'"#;

// Use the actual command directory. A permission check alone misses quotas, exhausted
// inodes and delayed allocation. Only remove the file this invocation created.
const WRITE: &str = r#"
umask 077
runs="$HOME/.local/state/bcode/runs"
mkdir -p "$runs" || exit 1
probe=$(mktemp "$runs/.probe.XXXXXXXX") || exit 1
trap 'rm -f -- "$probe"' EXIT
printf 'ready\n' >"$probe" && sync -d "$probe" && grep -qx ready "$probe" || exit 1
"#;

pub enum Failure {
    Unreachable(String),
    Arriving(String),
    Blocked(String),
}

impl Failure {
    fn message(self) -> String {
        match self {
            Self::Unreachable(why) | Self::Arriving(why) | Self::Blocked(why) => why,
        }
    }
}

#[derive(Default)]
struct Space {
    peak: u64,
    free: Option<u64>,
}

impl Space {
    fn observe(&mut self, output: &str) {
        self.free = None;
        for line in output.lines() {
            let mut words = line.split_whitespace();
            if let (Some("space"), Some(used), Some(free), None) =
                (words.next(), words.next(), words.next(), words.next())
                && let (Ok(used), Ok(free)) = (used.parse::<u64>(), free.parse::<u64>())
            {
                self.peak = self.peak.max(used);
                self.free = Some(free);
            }
        }
    }

    fn report(&self, name: &str, stage: &str, outcome: &str) -> String {
        let free = self
            .free
            .map_or_else(|| "unknown".to_owned(), |k| format!("{} MiB", k / 1024));
        format!(
            "{name}: {stage}: {outcome}, {free} available, sampled peak {} MiB used",
            self.peak / 1024
        )
    }

    async fn wait(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        stage: &str,
    ) -> Result<(), Failure> {
        let command = login(&format!(
            r#"{SPACE}
if [ -e "{ARRIVING}" ]; then
    flock -sn "{ARRIVING}" true || echo arriving
fi
({WRITE}) && echo writable || echo unwritable"#
        ));
        let mut delays = [1, 2, 4, 8, 15, 30, 30, 30, 30, 30].into_iter();
        loop {
            let answer = remote_within(provider, machine, &command, LIMIT).await;
            let output = match answer {
                Ok((output, None)) => output,
                Ok((_, Some(why))) | Err(why) => {
                    return Err(Failure::Unreachable(format!(
                        "{}: {stage}: space probe unavailable: {why}",
                        machine.name
                    )));
                }
            };
            self.observe(&output);
            let arriving = output.lines().any(|line| line == "arriving");
            let outcome = match output.lines().last() {
                Some("writable") if self.free.is_some_and(|k| k > 0) => {
                    eprintln!(
                        "{}",
                        self.report(&machine.name, stage, "command state writable")
                    );
                    return Ok(());
                }
                _ if arriving => "waiting for layer transfer and cleanup",
                _ if self.free == Some(0) => "no space left on device",
                _ if self.free.is_none() => "space probe unavailable",
                _ => "cannot write command state",
            };
            let report = self.report(&machine.name, stage, outcome);
            let Some(delay) = delays.next() else {
                if arriving {
                    return Err(Failure::Arriving(report));
                }
                return Err(Failure::Blocked(format!(
                    "{report}. Check space and permissions in ~/.local/state/bcode/runs on this machine. Check `bcode machine sessions` and the queue before retrying on {}. Do not create another machine.",
                    machine.name
                )));
            };
            let pause = if cfg!(test) {
                Duration::from_millis(delay)
            } else {
                Duration::from_secs(delay)
            };
            eprintln!("{report}. Checking again in {pause:?}");
            tokio::time::sleep(pause).await;
        }
    }
}

pub async fn handoff(
    provider: &Provider<'_>,
    machine: &Machine,
    stage: &str,
) -> Result<(), String> {
    dispatch(provider, machine, stage)
        .await
        .map_err(Failure::message)
}

pub async fn dispatch(
    provider: &Provider<'_>,
    machine: &Machine,
    stage: &str,
) -> Result<(), Failure> {
    crate::cli::setup_complete(provider, machine).map_err(Failure::Blocked)?;
    probe(provider, machine, stage).await
}

pub async fn check(provider: &Provider<'_>, machine: &Machine, stage: &str) -> Result<(), String> {
    probe(provider, machine, stage)
        .await
        .map_err(Failure::message)
}

async fn probe(provider: &Provider<'_>, machine: &Machine, stage: &str) -> Result<(), Failure> {
    if supported(provider) {
        Space::default().wait(provider, machine, stage).await?;
    }
    Ok(())
}

/// Sample alongside the single transfer. The arrival lock outlives the foreground
/// command when there are deferred parts. Never restart the transfer on a probe failure.
pub async fn transfer(
    provider: &Provider<'_>,
    machine: &Machine,
    unpack: impl Future<Output = ()>,
) -> Result<(), String> {
    if !supported(provider) {
        unpack.await;
        return Ok(());
    }
    let mut space = Space::default();
    let command = login(SPACE);
    let monitor = async {
        loop {
            if let Ok((output, None)) = remote_within(provider, machine, &command, LIMIT).await {
                space.observe(&output);
                eprintln!(
                    "{}",
                    space.report(&machine.name, "packed layers", "transferring and unpacking")
                );
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    };
    tokio::select! {
        () = unpack => (),
        () = monitor => unreachable!(),
    }
    space
        .wait(provider, machine, "packed layer cleanup")
        .await
        .map_err(Failure::message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_restores_available_space_without_erasing_the_peak() {
        let mut space = Space::default();
        space.observe("space 1024 8192");
        space.observe("space 9216 0");
        space.observe("space 2048 7168");
        let report = space.report("pilot", "cleanup", "writable");
        assert!(report.contains("7 MiB available") && report.contains("peak 9 MiB used"));
        space.observe("space invalid 8192");
        assert_eq!(space.free, None);
        assert_eq!(space.peak, 9216);
    }
}
