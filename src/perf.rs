//! Slow-step notes for hafif.log: a frame that takes long to draw, or a
//! UI-thread handler (list refresh, loading a page while scrolling) that
//! holds the window up, is written as one WARN line, so a user can send
//! numbers when scrolling feels laggy.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Longer than this (about two frames at 60 Hz) counts as slow.
pub const SLOW: Duration = Duration::from_millis(30);
/// Slow steps are summed up and written at most this often.
const LOG_EVERY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Tally {
    /// Per step: how many slow ones, the longest, the total (ms).
    steps: BTreeMap<&'static str, (u32, u64, u64)>,
    last_log: Option<Instant>,
}

thread_local! {
    static TALLY: RefCell<Tally> = RefCell::default();
    static FRAME_START: RefCell<Option<Instant>> = const { RefCell::new(None) };
}

/// Notes a step that took `took`; slow ones go to the log in a summary.
pub fn note(step: &'static str, took: Duration) {
    if took < SLOW {
        return;
    }
    let ms = took.as_millis() as u64;
    let line = TALLY.with_borrow_mut(|t| {
        let e = t.steps.entry(step).or_default();
        e.0 += 1;
        e.1 = e.1.max(ms);
        e.2 += ms;
        let now = Instant::now();
        if t.last_log.is_some_and(|l| now.duration_since(l) < LOG_EVERY) {
            return None;
        }
        t.last_log = Some(now);
        Some(summary(&std::mem::take(&mut t.steps)))
    });
    if let Some(line) = line {
        log::warn!("Yavaş adım: {line}");
    }
}

fn summary(steps: &BTreeMap<&'static str, (u32, u64, u64)>) -> String {
    steps
        .iter()
        .map(|(name, (n, max, total))| format!("{name} {n} kez, en uzun {max} ms, ort. {} ms", total / *n as u64))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Times the rest of a scope: `let _t = perf::span("yenileme");`.
pub struct Span(&'static str, Instant);

pub fn span(step: &'static str) -> Span {
    Span(step, Instant::now())
}

impl Drop for Span {
    fn drop(&mut self) {
        note(self.0, self.1.elapsed());
    }
}

/// Notes frames that take long to draw. Not every renderer reports
/// frames (the software one may not); then nothing is noted.
pub fn watch_frames(window: &slint::Window) {
    let res = window.set_rendering_notifier(|state, _| match state {
        slint::RenderingState::BeforeRendering => {
            FRAME_START.with_borrow_mut(|s| *s = Some(Instant::now()));
        }
        slint::RenderingState::AfterRendering => {
            if let Some(start) = FRAME_START.with_borrow_mut(|s| s.take()) {
                note("kare çizimi", start.elapsed());
            }
        }
        _ => {}
    });
    if let Err(e) = res {
        log::info!("kare süresi ölçülemiyor: {e:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_lists_each_step() {
        let mut m = BTreeMap::new();
        m.insert("yenileme", (2, 50, 80));
        m.insert("kare çizimi", (1, 40, 40));
        assert_eq!(summary(&m), "kare çizimi 1 kez, en uzun 40 ms, ort. 40 ms | yenileme 2 kez, en uzun 50 ms, ort. 40 ms");
    }
}
