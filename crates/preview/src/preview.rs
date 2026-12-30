use crate::{
    board::{Board, End},
    configuration::{Configuration, Generation},
    handover::{self, Feed, Handover},
    image_thread::ImageThread,
    limits,
    routes::Routes,
    services::{Presentation, Services},
    status::{self, Outcome, Reporter},
};
use cam_recorder_config::Settings;
use cam_recorder_events::{PreviewFailure, PreviewReady, PreviewTiming};
use cam_recorder_web::{RunningServer, Server};
use std::{path::Path, sync::Arc, thread, time::Duration};

/// How long the pages have to fetch the outcome of the session.
const TIME_TO_TELL: Duration = Duration::from_millis(350);
const SERVER_GRACE: Duration = Duration::from_millis(100);
/// More than a picture with every display setting takes on a busy computer.
const TIME_FOR_LAST_PICTURE: Duration = Duration::from_millis(500);

/// Camera descriptions ready to publish after the new acquisition is confirmed.
pub struct PreparedChange(Arc<Configuration>);

/// A running preview.
pub struct Preview {
    board: Arc<Board>,
    handover: Arc<Handover>,
    limits: cam_recorder_config::Preview,
    server: Option<RunningServer>,
    player_warning: Option<String>,
    ready: PreviewReady,
}

/// The parts of a new preview.
pub struct Started {
    pub preview: Preview,
    /// For the thread that receives the images.
    pub feed: Feed,
    /// For whoever knows the state of the session.
    pub reporter: Reporter,
}

impl Preview {
    /// Starts the preview with the applied settings of a session. An error is no
    /// reason not to record.
    pub fn start(settings: &Settings, run_directory: &Path) -> Result<Started, PreviewFailure> {
        Self::start_with(settings, run_directory, Services::default())
    }

    /// Starts one low-priority server for Live and the other parts of this run.
    pub fn start_with(
        settings: &Settings,
        run_directory: &Path,
        services: Services,
    ) -> Result<Started, PreviewFailure> {
        // Threads inherit the priority of the one that starts them.
        let start = || {
            limits::lower_priority()
                .map_err(|error| format!("cannot lower the priority: {error}"))?;
            let writers = settings.recording.writer_workers;
            let mut services = services;
            let tuning = services.has_settings();
            let warning = services.fit_player(|player| {
                limits::check_file_descriptors(writers, player)?;
                limits::check_tasks(writers, player, tuning)
            })?;
            let mut started = Self::start_threads(settings, run_directory, services)?;
            started.preview.player_warning = warning;
            Ok(started)
        };
        let result = thread::scope(|scope| {
            let thread = thread::Builder::new().name("preview start".into());
            match thread.spawn_scoped(scope, start) {
                Ok(thread) => thread
                    .join()
                    .unwrap_or_else(|_| Err("internal error".into())),
                Err(error) => Err(format!("cannot start a thread: {error}")),
            }
        });
        result.map_err(|problem| PreviewFailure {
            message: format!("preview unavailable: {problem}"),
        })
    }

    fn start_threads(
        settings: &Settings,
        run_directory: &Path,
        mut services: Services,
    ) -> Result<Started, String> {
        let port = settings.preview.port;
        let server =
            Server::bind(port).map_err(|error| format!("cannot listen on port {port}: {error}"))?;
        let port = server.port();
        let ready = PreviewReady {
            url: server.url(),
            run_directory: run_directory.to_string_lossy().into_owned(),
            ssh_forwarding: Some(format!("ssh -N -L {port}:127.0.0.1:{port} <camera-host>")),
        };

        let (mut started, mut routes) =
            Self::start_live(settings, ready, services.presentation.take())?;
        routes.player_id = services.player_id.clone();
        // If this fails, the drop of the preview ends the image thread.
        let server = server
            .start(move |request| services.answer(&routes, request))
            .map_err(|error| format!("cannot start a thread: {error}"))?;
        started.preview.server = Some(server);
        Ok(started)
    }

    pub(crate) fn start_live(
        settings: &Settings,
        ready: PreviewReady,
        presentation: Option<Box<Presentation>>,
    ) -> Result<(Started, Routes), String> {
        let (reporter, reports) = status::channel();
        let board = Arc::new(Board::with_presentation(
            reports,
            Configuration::new(settings, &settings.preview),
            presentation,
        ));
        let period = Duration::from_secs(1) / u32::from(settings.preview.frame_rate_hz.max(1));
        let (feed, handover) = handover::channel(period);

        let images = ImageThread::new(settings, Arc::clone(&board), Arc::clone(&handover));
        let routes = Routes::new(&ready.run_directory, &images);
        board.image_thread_runs(true);
        thread::Builder::new()
            .name("preview images".into())
            .spawn(move || {
                images.run();
                images.board.image_thread_runs(false);
            })
            .map_err(|error| format!("cannot start a thread: {error}"))?;
        let preview = Self {
            board,
            handover,
            limits: settings.preview.clone(),
            server: None,
            player_warning: None,
            ready,
        };
        Ok((
            Started {
                preview,
                feed,
                reporter,
            },
            routes,
        ))
    }

    /// Sample Live activity without waiting for the server or image thread.
    pub fn timing(&self) -> Option<PreviewTiming> {
        self.board.timing(self.handover.dropped())
    }

    /// Use standalone Live controls for the rest of this run. Call only at
    /// startup, before announcing Live, if the controller could not be installed.
    /// A failed authority check or a disconnected browser must never trigger this.
    /// Does not wait for a browser or change the camera generation.
    pub fn without_presentation(&mut self) {
        self.board.without_presentation();
    }

    /// Installs the verified cameras between acquisitions. The server and its
    /// preview limits stay the same. Withdraw the old pool with [`Feed::withdraw`]
    /// before releasing it. Use [`Feed::offer_for`] with the returned generation
    /// for all groups of the new acquisition, including after a recovery.
    pub fn replace(&mut self, settings: &Settings) -> Generation {
        let config = Configuration::new(settings, &self.limits);
        let generation = self.board.replace(config);
        self.handover.switch_to(generation);
        generation
    }

    /// Prepare a camera change without making it visible to pages.
    pub fn prepare_change(&self, settings: &Settings) -> PreparedChange {
        PreparedChange(Arc::new(Configuration::new(settings, &self.limits)))
    }

    /// Install a verified change without waiting for a browser or image worker.
    /// On contention keep the change and retry on the next recorder turn. Only
    /// offer images once the new generation is known.
    pub fn try_replace(&mut self, change: PreparedChange) -> Result<Generation, PreparedChange> {
        let generation = self.board.try_replace(change.0).map_err(PreparedChange)?;
        self.handover.switch_to(generation);
        Ok(generation)
    }

    /// Starts another acquisition with unchanged cameras and settings. This
    /// never waits for a preview thread. As for [`Self::replace`], withdraw
    /// previous offers and use the new generation with [`Feed::offer_for`].
    pub fn restart(&mut self) -> Generation {
        let generation = self.board.restart();
        self.handover.switch_to(generation);
        generation
    }

    pub fn url(&self) -> &str {
        &self.ready.url
    }

    /// The event for a preview that has started.
    pub fn ready(&self) -> &PreviewReady {
        &self.ready
    }

    /// Why the Player could not start alongside Live.
    pub fn player_warning(&self) -> Option<&str> {
        self.player_warning.as_deref()
    }

    /// Shows the outcome of the session on all pages and ends the preview, within
    /// two seconds whatever the browsers do.
    ///
    /// Without an outcome the pages say that it is unknown. `false` means that a
    /// thread of the preview did not end in time. It does no harm, but may still
    /// hold one group of images.
    pub fn stop(mut self, outcome: Option<Outcome>) -> bool {
        self.end(outcome)
    }

    fn end(&mut self, outcome: Option<Outcome>) -> bool {
        self.board.end(End::Session(outcome));
        let is_server_gone = self.server.take().is_none_or(|server| {
            self.board.wait_until_told(TIME_TO_TELL);
            server.stop(SERVER_GRACE)
        });
        self.board.wait_for_image_thread(TIME_FOR_LAST_PICTURE) && is_server_gone
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if self.server.is_some() || !self.board.is_stopping() {
            self.end(None);
        }
    }
}
