//! The fixed words of the event format.

/// An enum of fixed words that also keeps a word it does not know.
///
/// Later versions may add words without a new event version, so a reader must
/// not lose an event over one. The recorder itself never writes `Other`.
macro_rules! words {
    ($(#[$meta:meta])* $name:ident { $($(#[$variant_meta:meta])* $variant:ident = $word:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(from = "String", into = "String")]
        pub enum $name {
            $($(#[$variant_meta])* $variant,)+
            /// A word of a later version or of another recorder.
            Other(String),
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $word,)+
                    Self::Other(word) => word,
                }
            }
        }

        impl From<String> for $name {
            fn from(word: String) -> Self {
                match word.as_str() {
                    $($word => Self::$variant,)+
                    _ => Self::Other(word),
                }
            }
        }

        impl From<$name> for String {
            fn from(word: $name) -> Self {
                match word {
                    $name::Other(word) => word,
                    word => word.as_str().into(),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

words! {
    /// The progress of acquisition. Whether a Recording Trigger would be
    /// accepted is told by [`TriggerEligibility`](crate::TriggerEligibility).
    LifecycleState {
        HardwareReady = "hardware-ready",
        Arming = "arming",
        Armed = "armed",
        CapturingPost = "capturing_post",
        WriterBusy = "writer_busy",
        TuningDraining = "tuning-draining",
        FrameTriggersStopped = "frame-triggers-stopped",
        FrameTriggerStopFailed = "frame-trigger-stop-failed",
    }
}

words! {
    RequestGate {
        Open = "open",
        Closed = "closed",
    }
}

words! {
    /// Where a Recording Trigger Request came from.
    RequestSource {
        Keyboard = "keyboard",
        FrontGpi0 = "front-gpi0",
    }
}

words! {
    /// Why a Recording Trigger Request was not accepted.
    RejectionReason {
        NotArmed = "not_armed",
        CapturingPost = "capturing_post",
        /// No recording slot was free.
        WriterBusy = "writer_busy",
        BoundaryProcessing = "trigger-boundary-processing",
        BoundaryUnavailable = "trigger-boundary-unavailable",
        FilenameUnavailable = "recording-filename-unavailable",
        AcknowledgementOutputBusy = "acknowledgement-output-busy",
        ShuttingDown = "shutting-down",
        Tuning = "tuning",
    }
}

words! {
    /// Which limit keeps a rejected request out of the recording file.
    RejectionLimit {
        Rows = "rows",
        ConfiguredInput = "configured_input",
        AcknowledgementRoute = "acknowledgement_route_startup_json",
    }
}

words! {
    BoundaryStage {
        CaptureLock = "capture-lock",
        DrainToStableBoundary = "drain-to-stable-boundary",
    }
}

words! {
    AcknowledgementPhase {
        CommandIssued = "command-issued",
        LowFailed = "low-failed",
        Completed = "completed",
    }
}

words! {
    /// What is known about the acknowledgement output after a stop.
    AcknowledgementOutput {
        Low = "low",
        Unknown = "unknown",
        NotOpened = "not-opened",
    }
}

words! {
    FrameStatus {
        Accepted = "accepted",
        Dropped = "dropped",
        Corrupt = "corrupt",
        Incomplete = "incomplete",
        FailedBuffer = "failed_buffer",
    }
}

words! {
    /// The interface that delivered a frame.
    FrameSource {
        FramegrabberSdk = "framegrabber_sdk",
    }
}

words! {
    /// The counter that a frame identifier comes from.
    FrameIdSource {
        SdkDmaNumber = "sdk-dma-number",
        Unknown = "unknown",
    }
}

words! {
    /// Why a finished recording was not followed by an armed recorder.
    DrainReason {
        Recovery = "recovery",
        WriterFailure = "writer-failure",
        Tuning = "tuning",
        Shutdown = "shutdown",
    }
}

words! {
    /// Why a session stops.
    StopReason {
        CtrlC = "ctrl-c",
        Sigterm = "sigterm",
        Sighup = "sighup",
        /// The terminal that sends keyboard requests is gone.
        TerminalClosed = "terminal-closed",
        IntegrityFault = "acquisition-integrity-fault",
        WriterFailure = "writer-failure",
        LogFailure = "runtime-log-failure",
    }
}

words! {
    CleanupStage {
        HardwareStartup = "recording-hardware-startup",
        HardwareClose = "recording-hardware-close",
        TerminalRestore = "keyboard-terminal-restore",
        RuntimeLog = "runtime-log",
    }
}

words! {
    /// The kind of an error, independent of the names of Rust types.
    ErrorType {
        Interrupted = "interrupted",
        Configuration = "configuration",
        Discovery = "discovery",
        Hardware = "hardware",
        Acquisition = "acquisition",
        Publication = "publication",
        Resources = "resources",
        Io = "io",
        Timeout = "timeout",
        Internal = "internal",
    }
}

words! {
    RoiCorrection {
        ReduceFps = "reduce-fps",
        FitRoi = "fit-roi",
    }
}
