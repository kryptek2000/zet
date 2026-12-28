use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT_REDRAW: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StageOutcome {
    Ok,
    MissingFrame,
    EngineError,
}

impl StageOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::MissingFrame => "missing_frame",
            Self::EngineError => "engine_error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExtractionOutcome {
    Ok,
    MissingFrame,
    EngineError,
}

impl ExtractionOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::MissingFrame => "missing_frame",
            Self::EngineError => "engine_error",
        }
    }
}

pub(super) fn format_extraction_record(
    tab_index: usize,
    engine: &'static str,
    outcome: ExtractionOutcome,
    elapsed_us: u128,
) -> String {
    format!(
        "perf: extract tab_index={tab_index} engine={engine} outcome={} elapsed_us={elapsed_us}",
        outcome.as_str()
    )
}

pub(super) fn classify_outcome(
    engine_error: bool,
    ghostty: bool,
    has_ghostty_frame: bool,
) -> StageOutcome {
    if engine_error {
        StageOutcome::EngineError
    } else if ghostty && !has_ghostty_frame {
        StageOutcome::MissingFrame
    } else {
        StageOutcome::Ok
    }
}

pub(super) fn enabled_timestamp(enabled: bool, clock: impl FnOnce() -> Instant) -> Option<Instant> {
    enabled.then(clock)
}

pub(super) fn next_redraw_id() -> u64 {
    NEXT_REDRAW.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StageDurations {
    pub terminal_us: u128,
    pub total_us: u128,
}

pub(super) fn stage_durations(
    total_start: Instant,
    terminal_start: Instant,
    terminal_end: Instant,
    total_end: Instant,
) -> StageDurations {
    let total_us = total_end.saturating_duration_since(total_start).as_micros();
    let terminal_us = terminal_end
        .saturating_duration_since(terminal_start)
        .as_micros()
        .min(total_us);
    StageDurations {
        terminal_us,
        total_us,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StageRecord {
    pub redraw_id: u64,
    pub engine: &'static str,
    pub outcome: StageOutcome,
    pub durations: StageDurations,
}

impl StageRecord {
    pub(super) fn format(self) -> String {
        format!(
            "perf: redraw={} engine={} outcome={} terminal_stage_us={} total_stage_us={}",
            self.redraw_id,
            self.engine,
            self.outcome.as_str(),
            self.durations.terminal_us,
            self.durations.total_us,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn disabled_timestamp_does_not_read_the_clock() {
        let called = AtomicBool::new(false);
        assert!(enabled_timestamp(false, || {
            called.store(true, Ordering::SeqCst);
            Instant::now()
        })
        .is_none());
        assert!(!called.load(Ordering::SeqCst));
    }

    #[test]
    fn stage_durations_keep_terminal_inside_total() {
        let start = Instant::now();
        let terminal_start = start + std::time::Duration::from_micros(10);
        let terminal_end = start + std::time::Duration::from_micros(40);
        let end = start + std::time::Duration::from_micros(100);
        let durations = stage_durations(start, terminal_start, terminal_end, end);
        assert_eq!(durations.terminal_us, 30);
        assert_eq!(durations.total_us, 100);
    }

    #[test]
    fn stage_outcome_classifies_terminal_draw_paths() {
        assert_eq!(classify_outcome(false, false, false), StageOutcome::Ok);
        assert_eq!(
            classify_outcome(false, true, false),
            StageOutcome::MissingFrame
        );
        assert_eq!(
            classify_outcome(true, true, true),
            StageOutcome::EngineError
        );
    }

    #[test]
    fn stage_records_are_monotonic_and_content_free() {
        let first = next_redraw_id();
        let second = next_redraw_id();
        assert!(second > first);
        let record = StageRecord {
            redraw_id: second,
            engine: "zet-term",
            outcome: StageOutcome::Ok,
            durations: StageDurations {
                terminal_us: 4,
                total_us: 9,
            },
        }
        .format();
        assert!(record.contains("engine=zet-term"));
        assert!(record.contains("terminal_stage_us=4"));
        assert!(!record.contains("PRIVATE_TERMINAL_CONTENT"));
    }
}
