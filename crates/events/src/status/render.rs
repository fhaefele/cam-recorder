use crate::{
    Capacity, Decision, Event, EventBody, FrameLoss, LifecycleState, RecordingSummary,
    RecoveryEpisode, RejectionReason, Request, Startup, StopReason, Style, Validity, json,
    style::{Role, one_line},
};
use std::{collections::HashSet, path::Path, time::Duration};

/// Turns the events of a session into text for people.
///
/// Every fact is on one line, and control characters in paths and messages are
/// escaped. The text can change between versions. Programs read the JSON.
pub struct EventRenderer {
    style: Style,
    pub(super) verbose: bool,
    capacity: u64,
    /// Segments whose slot is in use, as far as they were announced.
    in_flight: HashSet<String>,
    last_state: Option<LifecycleState>,
    inputs_enabled: bool,
    stopping: bool,
}

impl EventRenderer {
    /// `verbose` adds the applied configuration to the start of the session.
    pub fn new(style: Style, verbose: bool) -> Self {
        Self {
            style,
            verbose,
            capacity: 1,
            in_flight: HashSet::new(),
            last_state: None,
            inputs_enabled: false,
            stopping: false,
        }
    }

    /// The text without a final line end, or nothing if the event has no news
    /// for the operator.
    pub fn render(&mut self, event: &Event) -> Option<String> {
        use Role::{Error, Info, Section, Success, Warning};

        Some(match &event.body {
            EventBody::SessionStart(start) => [
                self.status(Section, "Recording session"),
                format!("  Configuration: {}", one_line(&start.configuration_path)),
                format!("  Run directory:  {}", one_line(&start.run_directory)),
            ]
            .join("\n"),
            EventBody::Startup(startup) => {
                self.stopping = false;
                self.last_state = None;
                self.inputs_enabled =
                    startup.keyboard_binding.is_some() || startup.front_gpio_enabled;
                self.capacity = startup.capacity.recording_capacity.get();
                // A recovery starts with the settings that were shown before.
                if event.acquisition_index.get() > 1 {
                    return None;
                }
                self.startup(startup)
            }
            EventBody::AcknowledgementStartup(route) => {
                let gpio = &route.details.gpio;
                format!(
                    "  Front GPIO: {}, {}, output {}\n  Acknowledgement: GPI1 {} / GPO1 {}",
                    one_line(&gpio.signal_mode),
                    one_line(&gpio.input_bias),
                    one_line(&gpio.output_inversion),
                    if gpio.front_gpi1_high { "high" } else { "low" },
                    one_line(&gpio.front_gpo1_source),
                )
            }
            EventBody::PreviewReady(preview) => {
                let mut text = format!("  Preview: {}", one_line(&preview.url));
                if let Some(command) = &preview.ssh_forwarding {
                    text += &format!("\n  SSH forwarding: {}", one_line(command));
                }
                text
            }
            EventBody::Notice(notice) => self.detail(Warning, "Notice", &notice.message),
            EventBody::PreviewFailure(failure) => {
                self.detail(Warning, "Preview warning", &failure.message)
            }
            EventBody::Lifecycle(lifecycle) => return self.lifecycle(&lifecycle.state),
            EventBody::TriggerEligibility(news) if news.eligible && self.inputs_enabled => self
                .detail(
                    Success,
                    "Armed",
                    "Ready for a Recording Trigger (Ctrl+C to stop)",
                ),
            EventBody::TuningLocked(_) => self.capacity(),
            EventBody::Request(request) => self.request(request),
            EventBody::FrameLoss(FrameLoss::SegmentSummary(summary))
                if !summary.valid && !summary.repeated_failure =>
            {
                let cause = summary.losses.first().map_or("Frame loss", String::as_str);
                self.pair(
                    Error,
                    "Recording Segment invalid",
                    summary.segment.event_id.as_str(),
                    cause,
                )
            }
            EventBody::Acknowledgement(event) if !event.repeated_failure => self.pair(
                Error,
                "Recording Segment invalid",
                event.segment.event_id.as_str(),
                &format!("Acknowledgement failed: {}", event.failure.as_ref()?),
            ),
            EventBody::WriterComplete(written) => match &written.validity {
                Validity::Valid => self.detail(Success, "Recording Segment:", &written.path),
                Validity::Invalid { cause } => self.pair(
                    Error,
                    "Saved invalid Recording Segment",
                    &written.path,
                    cause,
                ),
            },
            EventBody::WriterFailure(failure) => self.pair(
                Error,
                "Recording write failed",
                failure.segment.event_id.as_str(),
                &failure.error,
            ),
            EventBody::SegmentIncompleteQueued(queued) => {
                let path = Path::new(&queued.path);
                let name = path.file_name().unwrap_or(path.as_os_str());
                self.detail(
                    Warning,
                    "Incomplete Recording Segment queued",
                    &name.to_string_lossy(),
                )
            }
            EventBody::SegmentIncomplete(incomplete) => self.pair(
                Error,
                "Incomplete Recording Segment",
                &incomplete.path,
                &incomplete.failure_cause,
            ),
            EventBody::CapacityReleased(released) => {
                if !self.in_flight.remove(released.segment.event_id.as_str()) {
                    return None;
                }
                self.capacity()
            }
            EventBody::IntegrityFault(event) => {
                let label = "Acquisition integrity fault";
                let reason = &event.fault.reason;
                match &event.segment {
                    Some(segment) => self.pair(Error, label, segment.event_id.as_str(), reason),
                    None => self.detail(Error, label, reason),
                }
            }
            EventBody::RecoveryStarted(_) => self.status(
                Warning,
                "Recovery started. Pending recordings continue writing",
            ),
            EventBody::RecoveryRestarting(restart) => self.status(
                Info,
                &format!(
                    "Preparing for acquisition {}",
                    restart.next_acquisition_index
                ),
            ),
            EventBody::RecoveryRetry(retry) => progress(
                self.detail(Warning, "Could not reopen cameras", &retry.reason),
                &retry.episode,
            ),
            EventBody::RecoveryHistoryReady(ready)
                if ready.outstanding_segments >= self.capacity =>
            {
                self.detail(
                    Success,
                    "Fresh pre-trigger window ready",
                    "Waiting for a recording slot",
                )
            }
            EventBody::RecoveryComplete(complete) => {
                let label = "Camera acquisition recovered";
                let message = if complete.trigger_gate_open {
                    self.status(Success, label)
                } else {
                    self.detail(Success, label, "Settings unlocked")
                };
                progress(message, &complete.episode)
            }
            EventBody::RecoveryCancelled(cancelled) => {
                progress("Recovery cancelled".into(), &cancelled.episode)
            }
            EventBody::RecoveryFailed(failure) => progress(
                self.detail(Error, "Acquisition recovery failed", &failure.message),
                &failure.episode,
            ),
            EventBody::CleanupFailure(failure) => self.detail(
                Error,
                "Cleanup failed",
                &format!("{}: {}", failure.stage, failure.message),
            ),
            EventBody::ShutdownRequested(request) => {
                self.stopping = true;
                match &request.reason {
                    StopReason::CtrlC => "Stopping".into(),
                    StopReason::IntegrityFault => {
                        self.status(Warning, "Recording Trigger admission closed")
                    }
                    reason => self.detail(Warning, "Stopping", reason.as_str()),
                }
            }
            // The other events are for the log, or repeat what was shown.
            _ => return None,
        })
    }

    /// The last line of a session.
    pub fn summary(&self, summary: &RecordingSummary) -> String {
        let label = "Session stopped";
        let label = if summary.accepted() == summary.saved_valid {
            label.into()
        } else {
            self.status(Role::Error, label)
        };
        format!(
            "{label}  {} accepted, {} saved valid, {} saved invalid, {} incomplete, \
             {} publication failures, {} rejected",
            summary.accepted(),
            summary.saved_valid,
            summary.saved_invalid,
            summary.incomplete,
            summary.publication_failures,
            summary.rejected
        )
    }

    fn startup(&self, startup: &Startup) -> String {
        let inputs: Vec<_> = startup
            .keyboard_binding
            .as_deref()
            .into_iter()
            .chain(startup.front_gpio_enabled.then_some("Front GPI0"))
            .collect();
        let inputs = if inputs.is_empty() {
            "none enabled".into()
        } else {
            inputs.join(", ")
        };
        let mut lines = vec![
            format!(
                "  Capture: {} cameras at {}  /  {} pre + {} post frames",
                startup.camera_count,
                startup
                    .frame_rate_hz
                    .map_or("an unknown rate".into(), |rate| format!("{rate:?} Hz")),
                startup.pre_trigger_frames,
                startup.post_trigger_frames
            ),
            format!("  Recording Triggers: {}", one_line(&inputs)),
            format!(
                "  Applied SHA-256: {}",
                one_line(&startup.configuration_sha256)
            ),
            format!(
                "  Applied TOML:    {}",
                one_line(&startup.effective_configuration_path)
            ),
            self.capacity(),
        ];
        if self.verbose {
            lines.push("Applied configuration".into());
            lines.push(
                json::document(&startup.resolved_configuration)
                    .trim_end()
                    .into(),
            );
        }
        lines.join("\n")
    }

    fn lifecycle(&mut self, state: &LifecycleState) -> Option<String> {
        let repeated = self.last_state.replace(state.clone()).as_ref() == Some(state);
        if repeated {
            return None;
        }
        let label = match state {
            LifecycleState::HardwareReady => {
                return Some(self.status(Role::Section, "Hardware ready"));
            }
            LifecycleState::FrameTriggerStopFailed => {
                return Some(self.status(Role::Error, "Frame Trigger stop failed"));
            }
            LifecycleState::Arming => "Arming",
            // With inputs, the operator waits for the trigger eligibility.
            LifecycleState::Armed if self.inputs_enabled || self.stopping => return None,
            LifecycleState::Armed => "Armed",
            LifecycleState::CapturingPost => "Capturing post-trigger frames",
            LifecycleState::WriterBusy => "Writing recording segment",
            LifecycleState::TuningDraining => "Draining recording segments for camera tuning",
            LifecycleState::FrameTriggersStopped => "Frame Triggers stopped",
            LifecycleState::Other(_) => return None,
        };
        Some(label.into())
    }

    fn request(&mut self, request: &Request) -> String {
        let source = request.source.as_str();
        match &request.decision {
            Decision::Accepted { segment, .. } => {
                let id = segment.event_id.as_str();
                self.in_flight.insert(id.into());
                let accepted = self.pair(Role::Info, "Recording Trigger accepted", source, id);
                format!("{accepted}\n{}", self.capacity())
            }
            Decision::Rejected {
                reason,
                limit,
                error,
            } => {
                let Capacity {
                    recording_capacity,
                    outstanding_segments,
                } = request.capacity;
                let full = *reason == RejectionReason::WriterBusy
                    && outstanding_segments == recording_capacity.get();
                let mut text = if full {
                    "Recording Capacity full".into()
                } else {
                    reason.as_str().replace(['_', '-'], " ")
                };
                if let Some(error) = error {
                    text += &format!(" ({error})");
                }
                text += &format!(" ({outstanding_segments}/{recording_capacity} in flight)");
                let mut lines = self.pair(Role::Error, "Recording Trigger declined", source, &text);
                if let Some(limit) = limit {
                    lines.push('\n');
                    lines += &self.pair(
                        Role::Warning,
                        "HDF5 rejection limit reached",
                        limit.as_str(),
                        "Further details are in runtime.jsonl",
                    );
                }
                lines
            }
        }
    }

    fn capacity(&self) -> String {
        // An acceptance can be shown before the release that made room for it.
        let used = (self.in_flight.len() as u64).min(self.capacity);
        let free = match self.capacity - used {
            0 => "full".into(),
            1 => "1 slot free".into(),
            free => format!("{free} slots free"),
        };
        format!(
            "{}  {used}/{} in flight  /  {}",
            self.status(Role::Warning, "Recording Capacity"),
            self.capacity,
            self.status(Role::Warning, &free)
        )
    }

    fn status(&self, role: Role, label: &str) -> String {
        self.style.paint(role, label)
    }

    fn detail(&self, role: Role, label: &str, detail: &str) -> String {
        format!("{}  {}", self.status(role, label), one_line(detail))
    }

    fn pair(&self, role: Role, label: &str, first: &str, second: &str) -> String {
        let (first, second) = (one_line(first), one_line(second));
        format!("{}  {first}  /  {second}", self.status(role, label))
    }
}

fn progress(message: String, episode: &RecoveryEpisode) -> String {
    let elapsed = Duration::from_nanos(episode.elapsed_ns).as_secs_f64();
    let attempts = episode.episode_attempts;
    let suffix = if attempts == 1 { "" } else { "s" };
    format!("{message}\n  {attempts} open attempt{suffix} in {elapsed:.1} s since the first fault")
}
