//! A bounded plan of synthetic inputs, waits and screenshots for one GUI owner.
//!
//! Every step is validated when it is added, before the first one is sent.
//! Each input or capture has a planned offset from the start of the sequence:
//! the sum of the waits before it. Execution sleeps until that offset on the
//! monotonic clock, so the time an exchange takes does not shift later steps.
//! The waits are the timeline the caller asked for, never a freshness poll.
//!
//! A failed step ends the sequence. Accepted input is never repeated or undone,
//! so keys pressed before the failure stay pressed.
use super::{Operation, Reply};
use crate::engine::Result;
use playbit_api::abi::syscall::{EventKind, MAX_EVENT_BYTES};
use std::time::{Duration, Instant};

/// Inputs, waits and screenshots all count as steps.
pub const STEPS_MAX: usize = 256;
pub const WAIT_MAX: Duration = Duration::from_secs(60);
/// The sum of all waits. A call blocks its caller for the timeline plus the
/// time each exchange takes, which a responsive owner keeps to milliseconds.
pub const DURATION_MAX: Duration = Duration::from_secs(300);
const _: () = assert!(WAIT_MAX.as_secs() <= DURATION_MAX.as_secs());
/// Each capture is at most `MAX_SCREENSHOT_BYTES`; a caller may retain all of them.
pub const SCREENSHOTS_MAX: usize = 8;

/// One synthetic input in its unencoded form. The operation is encoded when it
/// is sent, because window keyboard input carries the time of its encoding.
pub enum Input {
    Click { target: u32 },
    Submit { target: u32, text: String },
    Key { target: Option<u32>, key: String, pressed: bool },
    Pointer { target: u32, phase: String, x: u32, y: u32, button: Option<String> },
}

impl Input {
    pub fn operation(&self) -> Result<Operation> {
        match self {
            Self::Click { target } => Ok(Operation::Input {
                kind: EventKind::Click as u32,
                target: *target,
                data: vec![],
            }),
            Self::Submit { target, text } => {
                if text.len() > MAX_EVENT_BYTES {
                    return Err("Submitted text exceeds the input event size limit".into());
                }
                Ok(Operation::Input {
                    kind: EventKind::Submit as u32,
                    target: *target,
                    data: text.as_bytes().to_vec(),
                })
            }
            Self::Key { target, key, pressed } => Operation::key(*target, key, *pressed),
            Self::Pointer { target, phase, x, y, button } => {
                Operation::pointer(*target, phase, *x, *y, button.as_deref())
            }
        }
    }
}

enum Action {
    Input(Input),
    Screenshot,
}

struct Event {
    /// The caller's name for this step: a script line or a list position.
    origin: usize,
    offset: Duration,
    action: Action,
}

#[derive(Default)]
pub struct Sequence {
    events: Vec<Event>,
    steps: usize,
    screenshots: usize,
    /// The sum of the waits so far: the offset of the next event.
    duration: Duration,
}

#[derive(Debug)]
pub struct Outcome {
    pub elapsed_ms: u64,
    /// The longest any step started after its planned offset.
    pub late_ms_max: u64,
}

impl Sequence {
    pub fn steps(&self) -> usize {
        self.steps
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    pub fn input(&mut self, origin: usize, input: Input) -> Result<()> {
        input.operation()?;
        self.step()?;
        self.events.push(Event { origin, offset: self.duration, action: Action::Input(input) });
        Ok(())
    }

    pub fn wait(&mut self, wait: Duration) -> Result<()> {
        if wait > WAIT_MAX {
            return Err(format!("A wait is at most {} s", WAIT_MAX.as_secs()).into());
        }
        // Both operands are bounded, so the sum cannot overflow.
        if self.duration + wait > DURATION_MAX {
            return Err(format!("A sequence lasts at most {} s", DURATION_MAX.as_secs()).into());
        }
        self.step()?;
        self.duration += wait;
        Ok(())
    }

    pub fn screenshot(&mut self, origin: usize) -> Result<()> {
        if self.screenshots == SCREENSHOTS_MAX {
            return Err(format!("A sequence has at most {SCREENSHOTS_MAX} screenshots").into());
        }
        self.step()?;
        self.screenshots += 1;
        self.events.push(Event { origin, offset: self.duration, action: Action::Screenshot });
        Ok(())
    }

    fn step(&mut self) -> Result<()> {
        if self.steps == STEPS_MAX {
            return Err(format!("A sequence has at most {STEPS_MAX} steps").into());
        }
        self.steps += 1;
        Ok(())
    }

    /// Run every step once, in order. `send` performs one exchange with the
    /// owner; `capture` receives each PNG with its step's origin. `unit` names
    /// an origin in errors, for example "line" or "step".
    pub fn execute(
        &self,
        unit: &str,
        mut send: impl FnMut(Operation) -> Result<Reply>,
        mut capture: impl FnMut(usize, Vec<u8>) -> Result<()>,
    ) -> Result<Outcome> {
        let start = Instant::now();
        let mut late_max = Duration::ZERO;
        for (completed, event) in self.events.iter().enumerate() {
            sleep_until(start + event.offset);
            late_max = late_max.max(start.elapsed().saturating_sub(event.offset));
            let result = match &event.action {
                Action::Input(input) => {
                    input.operation().and_then(&mut send).and_then(|reply| match reply {
                        Reply::Accepted { .. } => Ok(()),
                        _ => Err("Unexpected input reply".into()),
                    })
                }
                Action::Screenshot => send(Operation::Screenshot).and_then(|reply| match reply {
                    Reply::Screenshot { png, .. } => capture(event.origin, png),
                    _ => Err("Unexpected screenshot reply".into()),
                }),
            };
            if let Err(error) = result {
                return Err(format!(
                    "{unit} {}: {error}. Stopped here: {completed} of {} inputs and \
                     screenshots completed, and accepted input is not undone.",
                    event.origin,
                    self.events.len()
                )
                .into());
            }
        }
        // A trailing wait holds the caller until the timeline it wrote has passed.
        sleep_until(start + self.duration);
        Ok(Outcome {
            elapsed_ms: milliseconds(start.elapsed()),
            late_ms_max: milliseconds(late_max),
        })
    }
}

fn milliseconds(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).expect("a process lifetime fits u64 milliseconds")
}

fn sleep_until(deadline: Instant) {
    if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        std::thread::sleep(remaining);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
mod tests {
    use super::*;
    use crate::store::Id;

    fn key(pressed: bool) -> Input {
        Input::Key { target: None, key: "space".into(), pressed }
    }

    fn accepted() -> Result<Reply> {
        Ok(Reply::Accepted { instance: Id::from_bytes([1; 16]), generation: 1 })
    }

    #[test]
    fn offsets_accumulate_waits_and_ignore_the_steps_between_them() {
        // Build a timeline with adjacent events and waits, then read the planned offsets.
        let mut sequence = Sequence::default();
        sequence.input(1, key(true)).unwrap();
        sequence.wait(Duration::from_millis(450)).unwrap();
        sequence.screenshot(3).unwrap();
        sequence.input(4, key(false)).unwrap();
        sequence.wait(Duration::from_millis(50)).unwrap();
        sequence.wait(Duration::from_secs(1)).unwrap();
        sequence.input(7, key(true)).unwrap();
        sequence.wait(Duration::from_millis(5)).unwrap();
        let planned: Vec<_> =
            sequence.events.iter().map(|event| (event.origin, event.offset.as_millis())).collect();
        assert_eq!(planned, [(1, 0), (3, 450), (4, 450), (7, 1500)]);
        assert_eq!((sequence.steps(), sequence.duration().as_millis()), (8, 1505));
    }

    #[test]
    fn each_bound_rejects_the_step_that_exceeds_it() {
        // Fill each limit exactly, then add one more step of that kind.
        let mut sequence = Sequence::default();
        assert!(sequence.wait(WAIT_MAX + Duration::from_millis(1)).is_err());
        assert!(
            sequence
                .input(1, Input::Key { target: None, key: "unknown".into(), pressed: true })
                .is_err()
        );
        assert!(
            sequence
                .input(1, Input::Submit { target: 1, text: "x".repeat(MAX_EVENT_BYTES + 1) })
                .is_err()
        );
        assert_eq!(sequence.steps(), 0, "a rejected step is not counted");
        for _ in 0..DURATION_MAX.as_secs() / WAIT_MAX.as_secs() {
            sequence.wait(WAIT_MAX).unwrap();
        }
        assert!(sequence.wait(Duration::from_millis(1)).is_err());
        for origin in 0..SCREENSHOTS_MAX {
            sequence.screenshot(origin).unwrap();
        }
        assert!(sequence.screenshot(0).is_err());
        while sequence.steps() < STEPS_MAX {
            sequence.input(0, key(true)).unwrap();
        }
        assert!(sequence.input(0, key(false)).is_err());
        assert!(sequence.wait(Duration::ZERO).is_err());
        assert_eq!(sequence.duration(), DURATION_MAX);
    }

    #[test]
    fn execution_sends_in_order_no_earlier_than_planned_and_stops_at_a_failure() {
        // Record when a fake owner receives each operation, then fail the third exchange.
        let mut sequence = Sequence::default();
        sequence.input(1, key(true)).unwrap();
        sequence.wait(Duration::from_millis(30)).unwrap();
        sequence.screenshot(3).unwrap();
        sequence.input(4, key(false)).unwrap();
        sequence.wait(Duration::from_millis(10)).unwrap();
        let start = Instant::now();
        let mut sent = Vec::new();
        let mut captured = Vec::new();
        let outcome = sequence
            .execute(
                "line",
                |operation| {
                    sent.push(start.elapsed());
                    match operation {
                        Operation::Screenshot => Ok(Reply::Screenshot {
                            instance: Id::from_bytes([1; 16]),
                            generation: 1,
                            png: b"png".to_vec(),
                        }),
                        _ => accepted(),
                    }
                },
                |origin, png| {
                    captured.push((origin, png));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(captured, [(3, b"png".to_vec())]);
        assert_eq!(sent.len(), 3);
        assert!(sent[1] >= Duration::from_millis(30) && sent[2] >= Duration::from_millis(30));
        assert!(outcome.elapsed_ms >= 40, "the trailing wait is honored");

        let mut exchanges = 0;
        let error = sequence
            .execute(
                "line",
                |_| {
                    exchanges += 1;
                    if exchanges == 2 { Err("queue is full".into()) } else { accepted() }
                },
                |_, _| Ok(()),
            )
            .unwrap_err()
            .to_string();
        assert_eq!(exchanges, 2, "no step follows a failed one");
        assert!(error.starts_with("line 3: queue is full. Stopped here: 1 of 3 "), "{error}");
    }
}
