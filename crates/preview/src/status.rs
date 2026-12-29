//! What the recorder tells about itself.

use crate::Generation;
use cam_recorder_events::{CameraTiming, Capacity, RecordingSummary};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Instant;

/// A page has room for a few warnings. The session log has all of them.
const MAX_WARNINGS: usize = 16;
const MAX_TEXT_BYTES: usize = 600;
const MAX_DETAILS_BYTES: usize = 4 << 10;
/// All warnings together as JSON, where a text can be longer than it is.
const MAX_WARNINGS_BYTES: usize = 48 << 10;

/// The state of the recorder, always as a whole.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    /// Such as `armed` or `capturing-post`. Hyphens and underscores are shown as
    /// spaces.
    pub state: &'static str,
    /// Recordings that are being written.
    pub publishing: u64,
    pub capacity: Capacity,
    /// Why the last request was declined, until one is accepted.
    pub last_decline: Option<String>,
    /// Latest camera timing event, with its acquisition and emission time.
    pub timing: Option<(Generation, Instant, Arc<CameraTiming>)>,
    /// In the order of their occurrence.
    pub warnings: Vec<Warning>,
    pub omitted_warnings: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Warning {
    pub summary: String,
    /// What it is about, such as a camera or a file.
    pub context: Option<String>,
    /// To be copied by the operator.
    pub details: Value,
}

/// How a session ended.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub ending: Ending,
    pub summary: RecordingSummary,
}

/// Failures have a text for the operator.
#[derive(Clone, Debug)]
pub enum Ending {
    StoppedByOperator,
    TerminalClosed,
    Stopped,
    HardwareFailure(String),
    RecoveryFailed(String),
    AcquisitionFailed(String),
    PublicationFailed(String),
    RecordingFailed(String),
}

impl Status {
    /// Only send evidence for the cameras in this view. The event is keyed by
    /// hardware identity, which can sort differently from the camera slots.
    pub(crate) fn add_timing(&self, generation: Generation, cameras: &mut [Value]) {
        let Some((source, at, event)) = &self.timing else {
            return;
        };
        let age_ms = at.elapsed().as_secs_f64() * 1000.0;
        if *source != generation || age_ms > 2000.0 {
            return;
        }
        for camera in cameras {
            let Some(id) = camera["hardware_id"].as_str() else {
                continue;
            };
            if let Some(reading) = event.cameras.get(id) {
                camera["timing"] = json!({
                    "age_ms": age_ms,
                    "observed_rate_hz": reading.observed_rate_hz,
                    "receive_rate_hz": reading.receive_rate_hz,
                    "clock_source": reading.clock_source,
                    "interval_stddev_ns": reading.observed_rate_hz.and(reading.interval_stddev_ns),
                });
            }
        }
    }

    /// Keep a bounded history even during a long session. The page uses
    /// consecutive identifiers to keep the surviving rows in place.
    pub fn warn(&mut self, message: &str, context: &str) {
        if self.warnings.len() == MAX_WARNINGS {
            self.warnings.remove(0);
            self.omitted_warnings += 1;
        }
        let summary = shortened(message);
        self.warnings.push(Warning {
            details: json!({"event": context, "message": summary}),
            summary,
            context: Some(context.into()),
        });
    }

    pub(crate) fn document(&self) -> Value {
        // The newest ones that fit, in their order.
        let mut bytes = 0;
        let newest = self.warnings.iter().enumerate().rev().take(MAX_WARNINGS);
        let mut warnings: Vec<_> = newest
            .map(|(index, warning)| warning.document(self.omitted_warnings + index))
            .take_while(|warning| {
                bytes += warning.to_string().len();
                bytes <= MAX_WARNINGS_BYTES
            })
            .collect();
        warnings.reverse();
        json!({
            "state": self.state,
            "publishing": self.publishing,
            "in_flight": self.capacity.outstanding_segments,
            "capacity": self.capacity.recording_capacity,
            "last_decline": self.last_decline.as_deref().map(shortened),
            "omitted_warnings": self.omitted_warnings + self.warnings.len() - warnings.len(),
            "warnings": warnings,
        })
    }
}

impl Warning {
    fn document(&self, index: usize) -> Value {
        let is_short = self.details.to_string().len() <= MAX_DETAILS_BYTES;
        json!({
            "id": index,
            "summary": shortened(&self.summary),
            "context": self.context.as_deref().map(shortened),
            "details": if is_short {
                self.details.clone()
            } else {
                json!({"note": "The details are too long for this page. The session log has them."})
            },
        })
    }
}

fn shortened(text: &str) -> String {
    if text.len() <= MAX_TEXT_BYTES {
        return text.into();
    }
    format!("{}…", &text[..text.floor_char_boundary(MAX_TEXT_BYTES)])
}

impl Outcome {
    pub(crate) fn document(&self) -> Value {
        #[derive(Serialize)]
        struct Document<'a> {
            title: &'static str,
            is_failure: bool,
            cause: Option<String>,
            #[serde(flatten)]
            summary: &'a RecordingSummary,
        }
        let (title, cause) = self.title_and_cause();
        let document = Document {
            title,
            is_failure: cause.is_some() || self.summary.accepted() != self.summary.saved_valid,
            cause: cause.map(shortened),
            summary: &self.summary,
        };
        serde_json::to_value(document).unwrap_or_default()
    }

    /// The most serious of what went wrong.
    fn title_and_cause(&self) -> (&'static str, Option<&str>) {
        let RecordingSummary {
            saved_invalid,
            incomplete,
            publication_failures,
            ..
        } = self.summary;
        match &self.ending {
            Ending::HardwareFailure(cause) => ("Hardware failure", Some(cause)),
            Ending::RecoveryFailed(cause) => ("Acquisition recovery failed", Some(cause)),
            Ending::AcquisitionFailed(cause) => ("Acquisition failed", Some(cause)),
            Ending::PublicationFailed(cause) => ("Publication failed", Some(cause)),
            Ending::RecordingFailed(cause) => ("Recording failed", Some(cause)),
            _ if publication_failures > 0 => ("Publication failed", None),
            _ if incomplete > 0 => ("Incomplete recording", None),
            _ if saved_invalid > 0 => ("Saved invalid segment", None),
            Ending::StoppedByOperator => ("Stopped by operator", None),
            Ending::TerminalClosed => ("Terminal closed", None),
            Ending::Stopped => ("Session stopped", None),
        }
    }
}

/// Tells the preview the state of the recorder. Only the newest one counts.
///
/// There are three places for a state. One belongs to the recorder, one to the
/// preview, and the third is exchanged for one of these in a single step. So
/// [`Self::report`] never waits, wherever the preview is suspended.
pub struct Reporter {
    places: Arc<Places>,
    own: usize,
}

/// The preview's end.
pub(crate) struct Reports {
    places: Arc<Places>,
    own: usize,
}

struct Places {
    failed: AtomicBool,
    /// The number of the third place, with [`IS_NEW`] if the preview has not
    /// taken what is in it.
    third: AtomicUsize,
    /// The locks are never contended, because each place has one owner.
    places: [Mutex<Option<Status>>; 3],
}

const IS_NEW: usize = 4;

pub(crate) fn channel() -> (Reporter, Reports) {
    let places = Arc::new(Places {
        failed: AtomicBool::new(false),
        third: AtomicUsize::new(2),
        places: Default::default(),
    });
    let reporter = Reporter {
        places: Arc::clone(&places),
        own: 0,
    };
    (reporter, Reports { places, own: 1 })
}

impl Places {
    fn replace(&self, place: usize, status: Option<Status>) -> Option<Status> {
        let place = self.places[place].lock();
        let mut place = place.unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *place, status)
    }
}

impl Reporter {
    /// Tell pages to discard stale status after a panic. Does not wait for a browser.
    pub fn fail(&self) {
        self.places.failed.store(true, Ordering::Release);
    }

    /// Replaces the state that the page shows. It does not wait.
    pub fn report(&mut self, status: Status) {
        self.places.replace(self.own, Some(status));
        let new = self.own | IS_NEW;
        self.own = self.places.third.swap(new, Ordering::AcqRel) & !IS_NEW;
    }
}

impl Reports {
    pub(crate) fn failed(&self) -> bool {
        self.places.failed.load(Ordering::Acquire)
    }

    /// The newest state, if it was not read yet.
    pub(crate) fn read(&mut self) -> Option<Status> {
        if self.places.third.load(Ordering::Relaxed) & IS_NEW == 0 {
            return None;
        }
        self.own = self.places.third.swap(self.own, Ordering::AcqRel) & !IS_NEW;
        self.places.replace(self.own, None)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{num::NonZeroU64, thread};

    pub(crate) fn status(publishing: u64) -> Status {
        Status {
            state: "armed",
            publishing,
            capacity: Capacity {
                recording_capacity: NonZeroU64::MIN,
                outstanding_segments: 0,
            },
            last_decline: None,
            timing: None,
            warnings: Vec::new(),
            omitted_warnings: 0,
        }
    }

    #[test]
    fn states_arrive_in_order_and_the_last_one_always() {
        const LAST: u64 = 200_000;
        let (mut reporter, mut reports) = channel();
        let writer = thread::spawn(move || {
            for number in 1..=LAST {
                reporter.report(status(number));
            }
        });
        let mut last = 0;
        while last < LAST {
            let is_finished = writer.is_finished();
            match reports.read() {
                Some(status) => {
                    assert!(status.publishing > last);
                    last = status.publishing;
                }
                None => assert!(!is_finished, "the last state is lost"),
            }
        }
        writer.join().unwrap();
        assert!(reports.read().is_none());
    }

    #[test]
    fn a_page_gets_the_newest_warnings_and_no_excessive_details() {
        let mut status = status(0);
        for number in 0..40 {
            status.warnings.push(Warning {
                summary: format!("{number} {}", "ä".repeat(10_000)),
                context: None,
                details: json!({ "text": "x".repeat(4096 * (number % 2)) }),
            });
        }
        let document = status.document();
        assert_eq!(document["omitted_warnings"], 24);
        let warnings = document["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 16);
        assert_eq!(warnings[0]["id"], 24);
        assert_eq!(warnings[0]["details"], json!({ "text": "" }));
        assert!(warnings[1]["details"]["note"].is_string());

        // Every character of these becomes six in JSON.
        for warning in &mut status.warnings {
            warning.summary = "\u{1}".repeat(10_000);
            warning.context = Some(warning.summary.clone());
        }
        let document = status.document();
        assert!(document.to_string().len() < 64 << 10);
        assert_eq!(
            document["warnings"].as_array().unwrap().last().unwrap()["id"],
            39
        );
    }

    #[test]
    fn discarded_warnings_keep_their_numbers() {
        let mut status = status(0);
        for i in 0..50 {
            status.warn(&format!("warning {i}"), "notice");
        }
        assert_eq!(status.warnings.len(), 16);
        let document = status.document();
        assert_eq!(document["omitted_warnings"], 34);
        assert_eq!(document["warnings"][0]["id"], 34);
        assert_eq!(document["warnings"][0]["summary"], "warning 34");
    }

    #[test]
    fn the_outcome_names_the_most_serious_problem() {
        let outcome = |ending, summary| Outcome { ending, summary }.document();
        let fine = RecordingSummary {
            saved_valid: 2,
            rejected: 1,
            ..RecordingSummary::default()
        };
        let document = outcome(Ending::StoppedByOperator, fine);
        assert_eq!(document["title"], "Stopped by operator");
        assert_eq!(document["is_failure"], false);
        assert_eq!(document["accepted"], 2);
        let bad = RecordingSummary {
            saved_invalid: 1,
            incomplete: 1,
            ..fine
        };
        let document = outcome(Ending::StoppedByOperator, bad);
        assert_eq!(document["title"], "Incomplete recording");
        assert_eq!(document["is_failure"], true);
        let document = outcome(Ending::HardwareFailure("no link".into()), bad);
        assert_eq!(document["title"], "Hardware failure");
        assert_eq!(document["cause"], "no link");
    }
}
