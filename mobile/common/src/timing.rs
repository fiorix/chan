//! Diagnostic timestamps for mobile navigation and listener recovery.

use std::time::Instant;

pub(crate) struct Span {
    stage: &'static str,
    started: Instant,
}

impl Span {
    pub(crate) fn new(stage: &'static str) -> Self {
        mark_phase(stage, "start");
        Self {
            stage,
            started: Instant::now(),
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        tracing::info!(
            target: "chan_mobile::timing",
            stage = self.stage,
            phase = "end",
            elapsed_ms = self.started.elapsed().as_millis(),
            thread = ?std::thread::current().id(),
            "mobile timing"
        );
    }
}

pub(crate) fn mark(stage: &'static str) {
    mark_phase(stage, "at");
}

fn mark_phase(stage: &'static str, phase: &'static str) {
    tracing::info!(
        target: "chan_mobile::timing",
        stage,
        phase,
        thread = ?std::thread::current().id(),
        "mobile timing"
    );
}
