//! Where time goes until a machine works: one line behind `--timing`, to measure real providers.
use std::{
    fmt::Write as _,
    sync::{Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

/// When this command began, if it is measured.
static BEGUN: OnceLock<Instant> = OnceLock::new();
#[cfg(not(test))]
static STEPS: Mutex<Vec<Step>> = Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    /// Every test runs on a thread of its own, and all of them may run in one process.
    static STEPS: Mutex<Vec<Step>> = const { Mutex::new(Vec::new()) };
}

/// One step, by the time since the beginning.
#[derive(Clone, Debug)]
struct Step {
    what: &'static str,
    from: Duration,
    to: Duration,
}

fn with_steps<T>(use_them: impl FnOnce(&mut Vec<Step>) -> T) -> T {
    let locked = |steps: &Mutex<Vec<Step>>| {
        use_them(&mut steps.lock().unwrap_or_else(PoisonError::into_inner))
    };
    #[cfg(not(test))]
    return locked(&STEPS);
    #[cfg(test)]
    STEPS.with(locked)
}

/// Measure from now on.
pub fn begin() {
    BEGUN.get_or_init(Instant::now);
}

/// Note how long a step takes. Several may run at once.
pub async fn of<F: Future>(what: &'static str, step: F) -> F::Output {
    let Some(begun) = BEGUN.get() else {
        return step.await;
    };
    let from = begun.elapsed();
    let done = step.await;
    let to = begun.elapsed();
    with_steps(|steps| steps.push(Step { what, from, to }));
    done
}

/// Print what was measured since the last time.
pub fn tell() {
    let Some(begun) = BEGUN.get() else {
        return;
    };
    let steps = with_steps(std::mem::take);
    if !steps.is_empty() {
        eprintln!("{}", line(steps, begun.elapsed()));
    }
}

/// The steps by when they began, with that and their end in seconds.
fn line(mut steps: Vec<Step>, all: Duration) -> String {
    steps.sort_by_key(|step| step.from);
    let mut text = format!("timing: {:.1} s", all.as_secs_f64());
    for Step { what, from, to } in steps {
        let (from, to) = (from.as_secs_f64(), to.as_secs_f64());
        let _ = write!(text, ", {what} {from:.1}–{to:.1}");
    }
    text
}

/// Whether two steps ran at once.
#[cfg(test)]
pub fn overlap(one: &str, other: &str) -> bool {
    let of = |name: &str| with_steps(|steps| steps.iter().find(|step| step.what == name).cloned());
    let (one, other) = (of(one).expect("step"), of(other).expect("step"));
    one.from < other.to && other.from < one.to
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_told_by_when_they_began_also_those_that_ran_at_once() {
        let step = |what, from, to| Step {
            what,
            from: Duration::from_millis(from),
            to: Duration::from_millis(to),
        };
        let steps = vec![step("task", 2000, 2500), step("create", 100, 2000)];
        assert_eq!(
            line(steps, Duration::from_millis(2600)),
            "timing: 2.6 s, create 0.1–2.0, task 2.0–2.5"
        );
    }
}
