//! What the image thread and the requests of the browsers share: the newest
//! images, who waits for some, and the state of the page.
//!
//! The recorder can replace the cameras after startup confirms a new
//! acquisition. It must not wait for a browser to release the board.

use crate::{
    configuration::{Configuration, Generation},
    focus::live::{Comparisons, Report, Sample, Selection},
    limits::Counted,
    picture::{Analysis, Region},
    presentation::{Edit, Viewport},
    services::Presentation,
    status::{Outcome, Reports, Status},
};
use cam_recorder_display::Settings;
use cam_recorder_events::PreviewTiming;
use cam_recorder_model::CameraName;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Browser pages that can show the live images at the same time.
pub(crate) const MAX_CLIENTS: usize = 4;
/// A page asks again at once, so one that did not for this long is gone.
const CLIENT_LEFT: Duration = Duration::from_secs(2);
/// Pictures that nobody fetched for this long are not sent any more. The page
/// says that there are no new ones.
const LONGEST_SHELF_LIFE: Duration = Duration::from_secs(1);
/// How often a waiting request looks for a new state of the recorder.
const STATUS_INTERVAL: Duration = Duration::from_millis(100);

/// The images of one group.
pub(crate) struct Frame {
    pub(crate) generation: Generation,
    /// When the camera process finished copying them.
    pub(crate) since: Instant,
    pub(crate) encode: Duration,
    pub(crate) capture_rate_hz: Option<f64>,
    /// The version of the state whose display settings the pictures have.
    pub(crate) display_version: u64,
    pub(crate) cameras: BTreeMap<CameraName, Sent>,
    pub(crate) crops: Vec<(Crop, Sent)>,
    /// Sent only with the focus report for this group and selection.
    pub(crate) loupe: Option<(Region, Arc<Counted>)>,
}

/// A picture on its way to browsers.
pub(crate) struct Sent {
    pub(crate) region: Region,
    pub(crate) step: usize,
    pub(crate) analysis: Option<Analysis>,
    pub(crate) file: Arc<Counted>,
    pub(crate) comparison: Comparison,
}

/// A comparison that cannot fit must not hold up the regular image.
pub(crate) enum Comparison {
    NotRequested,
    Unavailable,
    Ready(Arc<Counted>),
}

/// A part of the image of one camera that a page wants pixel by pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Crop {
    pub(crate) camera: CameraName,
    pub(crate) region: Region,
}

/// What a page has and what it wants.
pub(crate) struct Wish {
    /// Keep following the recorder without requesting or receiving images.
    pub(crate) status_only: bool,
    /// Use the page's own crop even when the recorder shares a viewport.
    pub(crate) independent: bool,
    pub(crate) generation: Generation,
    /// The number of its last images, 0 for none.
    pub(crate) seen: u64,
    /// The version of the state that it knows, 0 for none.
    pub(crate) version: u64,
    pub(crate) crop: Option<Crop>,
    pub(crate) compare: Option<CameraName>,
}

pub(crate) struct Board {
    presentation: Option<Box<Presentation>>,
    standalone: AtomicBool,
    generation: AtomicU64,
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    started: Instant,
    encode: Duration,
    image_responses: u64,
    number: u64,
    frame: Option<Arc<Frame>>,
    /// When the pictures of the frame were ready.
    published: Instant,
    clients: Vec<Client>,
    reports: Reports,
    page: PageState,
    focus: Comparisons,
    is_image_thread_running: bool,
}

/// Everything about the page except the images. Pages get it when it changes.
#[derive(Clone)]
pub(crate) struct PageState {
    pub(crate) config: Arc<Configuration>,
    pub(crate) generation: Generation,
    pub(crate) version: u64,
    pub(crate) status: Option<Arc<Status>>,
    /// As the browser keeps them. They hold for all pages.
    pub(crate) display: BTreeMap<CameraName, Map<String, Value>>,
    pub(crate) low_bandwidth: bool,
    /// Frames encoded before this version may no longer be shown.
    pub(crate) encoding_version: u64,
    pub(crate) focus: Selection,
    pub(crate) viewport: Option<Viewport>,
    pub(crate) end: Option<End>,
    settings: BTreeMap<CameraName, Settings>,
}

/// A display POST and a Live answer can arrive in either order.
#[derive(serde::Serialize)]
pub(crate) struct DisplayChange {
    version: u64,
    low_bandwidth: bool,
    encoding_version: u64,
}

/// Why there are no more images.
#[derive(Clone)]
pub(crate) enum End {
    Failed(String),
    /// The session is over. Nothing if the recorder did not say how.
    Session(Option<Outcome>),
}

struct Client {
    id: String,
    /// An answer to it is being made or sent.
    is_served: bool,
    last_served: Instant,
    /// When pictures were last made for this page, or it arrived.
    last_turn: Instant,
    needs_images: bool,
    independent: bool,
    /// Keep making this part even between requests until it goes into an
    /// answer. Another page can replace the group before this one comes back.
    crop: Option<Crop>,
    compare: Option<CameraName>,
    /// The version of the state that it got.
    version: u64,
}

impl Client {
    fn is_present(&self) -> bool {
        self.is_served || self.last_served.elapsed() < CLIENT_LEFT
    }

    fn wants_images(&self) -> bool {
        self.needs_images && self.is_present()
    }
}

/// Why a page gets no images now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// All places are taken.
    Full,
    /// The page has not received its last answer yet.
    Behind,
}

pub(crate) struct Update {
    pub(crate) page: Option<PageState>,
    pub(crate) generation: Generation,
    /// If there are images that the page does not have.
    pub(crate) frame: Option<(u64, Arc<Frame>)>,
    /// The exact region checked against the frame under the lock.
    pub(crate) crop: Option<Crop>,
    pub(crate) compare: Option<CameraName>,
    pub(crate) viewport: Option<Viewport>,
    pub(crate) focus: Option<Report>,
    pub(crate) waited: Duration,
}

impl Board {
    #[cfg(test)]
    pub(crate) fn new(reports: Reports, config: Configuration) -> Self {
        Self::with_presentation(reports, config, None)
    }

    pub(crate) fn with_presentation(
        reports: Reports,
        config: Configuration,
        presentation: Option<Box<Presentation>>,
    ) -> Self {
        let viewport = presentation
            .as_ref()
            .and_then(|_| Viewport::initial(&config, None));
        Self {
            presentation,
            standalone: AtomicBool::new(false),
            generation: AtomicU64::new(Generation::INITIAL.0),
            state: Mutex::new(State {
                started: Instant::now(),
                encode: Duration::ZERO,
                image_responses: 0,
                number: 0,
                frame: None,
                published: Instant::now(),
                clients: Vec::new(),
                reports,
                page: PageState {
                    config: Arc::new(config),
                    generation: Generation::INITIAL,
                    version: 1,
                    status: None,
                    display: BTreeMap::new(),
                    low_bandwidth: false,
                    encoding_version: 1,
                    focus: Selection::default(),
                    viewport,
                    end: None,
                    settings: BTreeMap::new(),
                },
                focus: Comparisons::default(),
                is_image_thread_running: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change is complete before anything can panic.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.sync_generation(&mut state);
        state
    }

    /// The recorder must be able to restart even if a preview thread holding
    /// the lock is suspended. Preview threads retire the pictures themselves.
    pub(crate) fn restart(&self) -> Generation {
        Generation(self.generation.fetch_add(1, Ordering::Release) + 1)
    }

    /// Only the recorder knows that startup will never install a controller.
    /// Leave the change to the next preview turn, as for a camera restart.
    pub(crate) fn without_presentation(&self) {
        self.standalone.store(true, Ordering::Release);
    }

    /// Keep client reservations until the last byte of each answer has gone,
    /// even if it belongs to the old acquisition.
    fn sync_generation(&self, state: &mut State) -> bool {
        let generation = Generation(self.generation.load(Ordering::Acquire));
        let shared = self.shared();
        let remove_viewport = !shared && state.page.viewport.is_some();
        if state.page.generation == generation && !remove_viewport {
            return false;
        }
        state.page.generation = generation;
        state.page.version += 1;
        state.frame = None;
        state.page.focus = Selection::default();
        state.page.viewport = if shared {
            let selected = state.page.viewport.map(|view| view.camera);
            Viewport::initial(&state.page.config, selected)
        } else {
            None
        };
        state.focus = Comparisons::default();
        for client in &mut state.clients {
            client.crop = None;
            client.compare = None;
        }
        true
    }

    fn refresh(&self, state: &mut State) {
        // A restart can overlap a status read or a wait on the condition
        // variable. Never pair an old picture with a newly armed recorder.
        loop {
            state.refresh();
            if !self.sync_generation(state) {
                return;
            }
        }
    }

    /// Installs a changed configuration between acquisitions.
    pub(crate) fn replace(&self, config: Configuration) -> Generation {
        self.install(self.lock(), Arc::new(config))
    }

    /// The recorder retries on another turn if a browser has the lock.
    pub(crate) fn try_replace(
        &self,
        config: Arc<Configuration>,
    ) -> Result<Generation, Arc<Configuration>> {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(state)) => state.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(config),
        };
        Ok(self.install(state, config))
    }

    fn install(&self, mut state: MutexGuard<'_, State>, config: Arc<Configuration>) -> Generation {
        state.page.config = config;
        state.page.settings.clear();
        state.page.display.clear();
        let generation = self.restart();
        self.sync_generation(&mut state);
        drop(state);
        self.changed.notify_all();
        generation
    }

    // ---- The image thread ----

    /// Waits until a page wants new images. `false` if the preview stops.
    pub(crate) fn wait_for_demand(&self) -> bool {
        let is_idle = |state: &mut State| {
            !state.is_stopping() && !state.clients.iter().any(Client::wants_images)
        };
        let state = self.changed.wait_while(self.lock(), is_idle);
        !state.unwrap_or_else(PoisonError::into_inner).is_stopping()
    }

    /// Waits, but not after the preview was stopped.
    pub(crate) fn pause(&self, time: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), time, |state| !state.is_stopping());
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.lock().is_stopping()
    }

    /// An old offer must never be copied with new dimensions or crops.
    pub(crate) fn for_images(
        &self,
        generation: Generation,
    ) -> Option<(Arc<Configuration>, Vec<Crop>, Selection)> {
        let state = self.lock();
        if state.page.generation != generation {
            return None;
        }
        Some((
            Arc::clone(&state.page.config),
            state.wanted_crops(),
            state.page.focus,
        ))
    }

    /// Take the encoding mode and all camera adjustments from the same version.
    pub(crate) fn settings(&self) -> (u64, bool, BTreeMap<CameraName, Settings>) {
        let state = self.lock();
        (
            state.page.version,
            state.page.low_bandwidth,
            state.page.settings.clone(),
        )
    }

    /// Each page can ask for one extra picture, from the same pixels as its regular one.
    pub(crate) fn comparisons(&self) -> Vec<(CameraName, Option<Crop>)> {
        self.lock()
            .clients
            .iter()
            .filter(|client| client.wants_images())
            .filter_map(|client| Some((client.compare?, client.crop)))
            .collect()
    }

    #[cfg(test)]
    fn publish(&self, frame: Frame) {
        self.publish_measured(frame, None);
    }

    pub(crate) fn publish_measured(&self, frame: Frame, sample: Option<Sample>) {
        let mut state = self.lock();
        if frame.generation != state.page.generation
            || frame.display_version < state.page.encoding_version
            || state.is_stopping()
        {
            return;
        }
        let now = Instant::now();
        for client in &mut state.clients {
            if frame.has(client.crop, client.compare) {
                client.needs_images = false;
                if client.crop.is_some() {
                    client.last_turn = now;
                }
            }
        }
        state.number += 1;
        state.encode = state.encode.saturating_add(frame.encode);
        state.published = now;
        let selection = state.page.focus;
        state.focus.publish(selection, &frame.cameras, sample);
        let older = state.frame.replace(Arc::new(frame));
        drop(state);
        self.changed.notify_all();
        drop(older);
    }

    pub(crate) fn image_thread_runs(&self, is_running: bool) {
        self.lock().is_image_thread_running = is_running;
        self.changed.notify_all();
    }

    /// `false` if it still runs after this time.
    pub(crate) fn wait_for_image_thread(&self, limit: Duration) -> bool {
        self.wait_while(limit, |state| state.is_image_thread_running)
    }

    // ---- The requests ----

    /// A place for a page until its answer is sent.
    pub(crate) fn enter(self: &Arc<Self>, id: &str) -> Result<Visit, Refusal> {
        let mut state = self.lock();
        state.clients.retain(Client::is_present);
        let now = Instant::now();
        if let Some(client) = state.clients.iter_mut().find(|client| client.id == id) {
            if client.is_served {
                return Err(Refusal::Behind);
            }
            client.is_served = true;
        } else if state.clients.len() == MAX_CLIENTS {
            return Err(Refusal::Full);
        } else {
            state.clients.push(Client {
                id: id.into(),
                is_served: true,
                last_served: now,
                last_turn: now,
                needs_images: false,
                independent: false,
                crop: None,
                compare: None,
                version: 0,
            });
        }
        Ok(Visit {
            board: Arc::clone(self),
            id: id.into(),
        })
    }

    /// Pages that show the live images now.
    pub(crate) fn clients(&self) -> usize {
        self.lock().clients()
    }

    pub(crate) fn timing(&self, dropped_groups: u64) -> Option<PreviewTiming> {
        let state = self.state.try_lock().ok()?;
        let ns = |time: Duration| u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
        Some(PreviewTiming {
            elapsed_ns: ns(state.started.elapsed()),
            clients: state.clients() as u64,
            encoded_groups: state.number,
            encode_ns: ns(state.encode),
            image_responses: state.image_responses,
            dropped_groups,
        })
    }

    /// Reads the state of the page, or what `read` makes of it.
    pub(crate) fn page<T>(&self, read: impl FnOnce(&PageState) -> T) -> T {
        let mut state = self.lock();
        self.refresh(&mut state);
        read(&state.page)
    }

    pub(crate) fn shared(&self) -> bool {
        self.presentation().is_some()
    }

    fn presentation(&self) -> Option<&Presentation> {
        self.presentation
            .as_deref()
            .filter(|_| !self.standalone.load(Ordering::Acquire))
    }

    fn for_edit(&self, edit: Edit<'_>) -> Result<MutexGuard<'_, State>, &'static str> {
        let mut state = self.lock();
        if let Some(check) = self.presentation()
            && !edit
                .credentials
                .is_some_and(|credentials| credentials.accepted(check))
        {
            return Err("this page no longer controls the live view");
        }
        // The recorder can restart without the board lock, even during
        // the authority check. Never apply the old page's edit afterwards.
        self.sync_generation(&mut state);
        if edit.generation != state.page.generation {
            return Err("the cameras have changed");
        }
        if state.page.end.is_some() || state.reports.failed() {
            return Err("the preview has stopped");
        }
        Ok(state)
    }

    pub(crate) fn set_viewport(
        &self,
        edit: Edit<'_>,
        requested: Viewport,
    ) -> Result<(u64, Viewport), &'static str> {
        let mut state = self.for_edit(edit)?;
        let viewport = requested.changed(&state.page.config, state.page.viewport)?;
        state.page.viewport = Some(viewport);
        state.page.version += 1;
        for client in state
            .clients
            .iter_mut()
            .filter(|client| !client.independent)
        {
            client.crop = viewport.crop().filter(|_| client.needs_images);
            client.compare = client.compare.filter(|&camera| camera == viewport.camera);
        }
        let version = state.page.version;
        drop(state);
        self.changed.notify_all();
        Ok((version, viewport))
    }

    /// Returns the version of the state that has these settings.
    pub(crate) fn set_display(
        &self,
        edit: Edit<'_>,
        camera: CameraName,
        fields: Map<String, Value>,
        settings: Settings,
    ) -> Result<DisplayChange, &'static str> {
        let mut state = self.for_edit(edit)?;
        if !state.page.config.cameras.contains_key(&camera) {
            return Err("unknown camera");
        }
        state.page.display.insert(camera, fields);
        let previous = state
            .page
            .settings
            .insert(camera, settings)
            .unwrap_or_default();
        let change = state.page.low_bandwidth && previous.has_overlay() != settings.has_overlay();
        Ok(self.display_changed(state, change))
    }

    pub(crate) fn set_bandwidth(
        &self,
        edit: Edit<'_>,
        revision: u64,
        enabled: bool,
    ) -> Result<DisplayChange, &'static str> {
        let mut state = self.for_edit(edit)?;
        if revision != state.page.encoding_version {
            return Err("the cameras or display mode have changed");
        }
        let change = state.page.low_bandwidth != enabled;
        state.page.low_bandwidth = enabled;
        Ok(self.display_changed(state, change))
    }

    fn display_changed(
        &self,
        mut state: MutexGuard<'_, State>,
        encoding_changed: bool,
    ) -> DisplayChange {
        state.page.version += 1;
        if encoding_changed {
            state.page.encoding_version = state.page.version;
            state.frame = None;
        }
        let accepted = DisplayChange {
            version: state.page.version,
            low_bandwidth: state.page.low_bandwidth,
            encoding_version: state.page.encoding_version,
        };
        drop(state);
        self.changed.notify_all();
        accepted
    }

    /// There is one shared measurement. A delayed request from another tab
    /// cannot take it over, even when it still names the same camera.
    pub(crate) fn set_focus(
        &self,
        edit: Edit<'_>,
        revision: u64,
        camera: CameraName,
        region: Option<Region>,
        reset: bool,
    ) -> Result<(u64, Selection), &'static str> {
        let mut state = self.for_edit(edit)?;
        let State { page, focus, .. } = &mut *state;
        if revision != page.focus.revision {
            return Err("the cameras or focus region have changed");
        }
        let shown = page.config.cameras.get(&camera).ok_or("unknown camera")?;
        page.focus = focus.change(page.focus, camera, shown, region, reset)?;
        page.version += 1;
        let accepted = (page.version, page.focus);
        drop(state);
        self.changed.notify_all();
        Ok(accepted)
    }

    // ---- The end ----

    pub(crate) fn end(&self, end: End) {
        let mut state = self.lock();
        if state.is_stopping() {
            return;
        }
        self.refresh(&mut state);
        state.page.version += 1;
        state.page.end = Some(end);
        drop(state);
        self.changed.notify_all();
    }

    /// Waits until every page that is there has the newest state.
    pub(crate) fn wait_until_told(&self, limit: Duration) {
        self.wait_while(limit, |state| {
            let version = state.page.version;
            state
                .clients
                .iter()
                .any(|client| client.is_present() && (client.is_served || client.version < version))
        });
    }

    fn wait_while(&self, limit: Duration, condition: impl FnMut(&mut State) -> bool) -> bool {
        let result = self
            .changed
            .wait_timeout_while(self.lock(), limit, condition);
        !result.unwrap_or_else(PoisonError::into_inner).1.timed_out()
    }
}

impl State {
    fn clients(&self) -> usize {
        self.clients
            .iter()
            .filter(|client| client.is_present())
            .count()
    }

    /// Each part once and the longest wait first.
    fn wanted_crops(&self) -> Vec<Crop> {
        let mut wanted: Vec<_> = self
            .clients
            .iter()
            .filter(|client| client.is_present())
            .filter_map(|client| Some((client.last_turn, client.crop?)))
            .collect();
        wanted.sort_by_key(|&(last_turn, _)| last_turn);
        let mut crops = Vec::new();
        for (_, crop) in wanted {
            if !crops.contains(&crop) {
                crops.push(crop);
            }
        }
        crops
    }

    fn is_stopping(&self) -> bool {
        matches!(self.page.end, Some(End::Session(_)))
    }

    fn refresh(&mut self) {
        if self.reports.failed() {
            // The image thread can fail before the status reporter.
            if self.page.status.take().is_some() || self.page.end.is_none() {
                self.page
                    .end
                    .get_or_insert_with(|| End::Failed("Preview stopped updating".into()));
                self.page.version += 1;
            }
            return;
        }
        if let Some(status) = self.reports.read()
            && self.page.status.as_deref() != Some(&status)
        {
            self.page.status = Some(Arc::new(status));
            self.page.version += 1;
        }
    }

    fn client(&mut self, id: &str) -> Option<&mut Client> {
        self.clients.iter_mut().find(|client| client.id == id)
    }
}

impl Frame {
    fn has(&self, crop: Option<Crop>, compare: Option<CameraName>) -> bool {
        // An absent camera cannot supply a crop or comparison. Send the rest.
        let sent = match crop {
            Some(crop) if self.cameras.contains_key(&crop.camera) => {
                let Some(sent) = self.crop(crop) else {
                    return false;
                };
                Some(sent)
            }
            _ => compare.and_then(|camera| self.cameras.get(&camera)),
        };
        compare.is_none()
            || sent.is_none_or(|sent| !matches!(sent.comparison, Comparison::NotRequested))
    }

    pub(crate) fn crop(&self, crop: Crop) -> Option<&Sent> {
        let mut crops = self.crops.iter();
        crops.find(|(made, _)| *made == crop).map(|(_, sent)| sent)
    }
}

/// A page whose request is being answered. It ends when the answer is sent, so
/// a page never has more than one answer on its way.
pub(crate) struct Visit {
    board: Arc<Board>,
    id: String,
}

impl Visit {
    /// Waits for new images or a new state, up to a time.
    pub(crate) fn wait(&self, wish: &Wish, limit: Duration) -> Update {
        let start = Instant::now();
        let mut state = self.board.lock();
        loop {
            self.board.refresh(&mut state);
            let generation = state.page.generation;
            let current = wish.generation == generation;
            let is_new = !wish.status_only
                && current
                && !state.is_stopping()
                && state.number > wish.seen
                && state.published.elapsed() <= LONGEST_SHELF_LIFE;
            // A new shared selection can wake this request. Re-evaluate the
            // crop each time, including a return to the whole image.
            let viewport = state.page.viewport.filter(|_| !wish.independent);
            let crop = viewport.map_or(wish.crop, Viewport::crop);
            let compare = wish.compare.filter(|&camera| {
                current
                    && viewport.is_none_or(|view| view.camera == camera)
                    && crop.is_none_or(|crop| crop.camera == camera)
                    && state
                        .page
                        .settings
                        .get(&camera)
                        .is_some_and(|s| s.without_peaking() != *s)
            });
            let frame = state.frame.as_ref();
            let frame = frame
                .filter(|frame| is_new && frame.has(crop, compare))
                .cloned();
            // An image request still needs images if only the state changed.
            let needs_images = !wish.status_only && frame.is_none() && state.page.end.is_none();
            if let Some(client) = state.client(&self.id) {
                if needs_images && !client.needs_images {
                    self.board.changed.notify_all();
                }
                client.independent = wish.independent;
                client.needs_images = needs_images;
                client.crop = crop.filter(|_| current && needs_images);
                client.compare = compare.filter(|_| needs_images);
            }
            let waited = start.elapsed();
            let changed = !current || state.page.version != wish.version;
            let is_answered = state.is_stopping() || frame.is_some() || changed;
            if is_answered || waited >= limit {
                let (number, version) = (state.number, state.page.version);
                if let Some(client) = state.client(&self.id) {
                    client.version = version;
                    if frame.is_some() {
                        client.last_turn = Instant::now();
                    }
                }
                if frame.is_some() {
                    state.image_responses = state.image_responses.saturating_add(1);
                }
                let frame = frame.map(|frame| (number, frame));
                // Read the descriptions under the same lock as the frame.
                let page = changed.then(|| PageState {
                    viewport,
                    ..state.page.clone()
                });
                return Update {
                    generation,
                    viewport,
                    crop,
                    compare,
                    page,
                    focus: frame.as_ref().and(state.focus.latest),
                    frame,
                    waited,
                };
            }
            let pause = STATUS_INTERVAL.min(limit - waited);
            let result = self.board.changed.wait_timeout(state, pause);
            state = result.unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

impl Drop for Visit {
    fn drop(&mut self) {
        let mut state = self.board.lock();
        if let Some(client) = state.client(&self.id) {
            client.is_served = false;
            client.last_served = Instant::now();
        }
        drop(state);
        self.board.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        focus::live::Sampler,
        simulation::{Cameras, settings},
        status::{self, tests::status},
    };
    use cam_recorder_model::PixelFormat;
    use std::thread;

    fn edit(generation: Generation) -> Edit<'static> {
        Edit {
            generation,
            credentials: None,
        }
    }

    fn crop(x: usize) -> Crop {
        Crop {
            camera: CameraName::Camera1,
            region: Region {
                x,
                y: 0,
                width: 1,
                height: 1,
            },
        }
    }

    fn wish(seen: u64, x: usize) -> Wish {
        Wish {
            status_only: false,
            independent: false,
            generation: Generation::INITIAL,
            seen,
            version: 1,
            crop: Some(crop(x)),
            compare: None,
        }
    }

    fn sent() -> Sent {
        Sent {
            region: crop(1).region,
            step: 1,
            analysis: None,
            comparison: Comparison::NotRequested,
            file: Arc::new(crate::limits::Memory::new(9).count(Vec::new())),
        }
    }

    fn frame(crops: Vec<(Crop, Sent)>) -> Frame {
        Frame {
            generation: Generation::INITIAL,
            since: Instant::now(),
            encode: Duration::from_nanos(31),
            capture_rate_hz: None,
            display_version: 1,
            cameras: BTreeMap::from([(CameraName::Camera1, sent())]),
            crops,
            loupe: None,
        }
    }

    #[test]
    fn preview_timing_skips_busy_state_and_counts_one_encoding_for_two_pages() {
        let board = Arc::new(Board::new(status::channel().1, Configuration::default()));
        let held = board.lock();
        assert!(board.timing(0).is_none());
        drop(held);
        let first = board.enter("first").unwrap();
        let second = board.enter("second").unwrap();
        let request = Wish {
            crop: None,
            ..wish(0, 0)
        };
        assert!(first.wait(&request, Duration::ZERO).frame.is_none());
        board.publish(frame(vec![]));
        for page in [&first, &second] {
            assert!(page.wait(&request, Duration::ZERO).frame.is_some());
        }
        let timing = board.timing(3).unwrap();
        assert_eq!(timing.clients, 2);
        assert_eq!(timing.image_responses, 2);
        assert_eq!(timing.encoded_groups, 1);
        assert_eq!(timing.encode_ns, 31);
        assert_eq!(timing.dropped_groups, 3);

        board.restart();
        board.publish(frame(vec![])); // A late group from the old generation.
        let later = board.timing(4).unwrap();
        assert_eq!(later.encoded_groups, 1);
        assert_eq!(later.encode_ns, 31);
        assert_eq!(later.image_responses, 2);
        assert_eq!(later.dropped_groups, 4);
    }

    #[test]
    fn bandwidth_overlay_and_focus_changes_are_refused_after_failure_or_shutdown() {
        for end in [
            Some(End::Failed("image thread failed".into())),
            Some(End::Session(None)),
            None,
        ] {
            let settings = focus_settings();
            let config = Configuration::new(&settings, &settings.preview);
            let (reporter, reports) = status::channel();
            let board = Board::new(reports, config);
            let initial = Generation::INITIAL;
            let jpeg = board.set_bandwidth(edit(initial), 1, true).unwrap();
            board.publish(Frame {
                display_version: jpeg.version,
                ..frame(vec![])
            });
            if let Some(end) = end {
                board.end(end);
            } else {
                // No page read or wait between this failure and the edits.
                reporter.fail();
                assert!(board.lock().page.end.is_none());
            }
            let before = board.settings();
            let last = board.lock().frame.clone().unwrap();
            assert!(select(&board, initial).is_err());
            assert!(
                board
                    .set_bandwidth(edit(initial), jpeg.encoding_version, false)
                    .is_err()
            );
            for overlay in [r#"{"clipping":true}"#, r#"{"edges":true}"#] {
                let fields = serde_json::from_str(overlay).unwrap();
                let settings = Settings::from_json(overlay).unwrap();
                assert!(
                    board
                        .set_display(edit(initial), CameraName::Camera1, fields, settings)
                        .is_err()
                );
            }
            assert_eq!(board.settings(), before);
            let state = board.lock();
            assert_eq!(state.page.focus.revision, 0);
            assert!(state.page.display.is_empty());
            assert_eq!(state.page.encoding_version, jpeg.encoding_version);
            assert!(Arc::ptr_eq(&last, state.frame.as_ref().unwrap()));
        }
    }

    #[test]
    fn changing_bandwidth_discards_published_and_in_flight_images() {
        let board = Board::new(status::channel().1, Configuration::default());
        let initial = Generation::INITIAL;
        board.publish(frame(vec![]));
        assert!(board.lock().frame.is_some());
        let jpeg = board.set_bandwidth(edit(initial), 1, true).unwrap();
        assert!(board.lock().frame.is_none());
        let encoding = Frame {
            display_version: jpeg.version,
            ..frame(vec![])
        };
        let png = board
            .set_bandwidth(edit(initial), jpeg.encoding_version, false)
            .unwrap();
        board.publish(encoding);
        board.publish(frame(vec![])); // The original PNG is obsolete too.
        assert!(board.lock().frame.is_none());
        board.publish(Frame {
            display_version: png.version,
            ..frame(vec![])
        });
        assert!(board.lock().frame.is_some());
        let next = board.replace(Configuration::default());
        assert!(
            board
                .set_bandwidth(edit(initial), png.encoding_version, true)
                .is_err()
        );
        assert!(
            board
                .set_bandwidth(edit(next), png.encoding_version, true)
                .is_ok()
        );
    }

    fn focus_settings() -> cam_recorder_config::Settings {
        settings(&[(1, 16, 8, 0), (2, 16, 8, 0)], PixelFormat::Mono8, 200, "")
    }

    fn select(board: &Board, generation: Generation) -> Result<Selection, &'static str> {
        board
            .set_focus(
                edit(generation),
                0,
                CameraName::Camera1,
                Some(Region::whole(16, 8)),
                false,
            )
            .map(|(_, active)| active)
    }

    fn focus_sample(source: &Cameras, sampler: &mut Sampler, active: Selection) -> Sample {
        let images = source
            .group(|_, x, _| if x % 8 < 4 { 64 } else { 192 })
            .unwrap();
        let patch = sampler.copy(active, &images, Instant::now()).unwrap();
        drop(images);
        patch.measure()
    }

    #[test]
    fn disabling_focus_retires_the_loupe_even_for_a_new_viewer_of_the_same_frame() {
        use crate::{handover, image_thread::ImageThread, routes::Routes};
        use cam_recorder_web::{Method, Request};
        use serde_json::json;

        let settings = focus_settings();
        let config = Configuration::new(&settings, &settings.preview);
        let board = Arc::new(Board::new(status::channel().1, config));
        let worker = ImageThread::new(
            &settings,
            Arc::clone(&board),
            handover::channel(Duration::ZERO).1,
        );
        let routes = Routes::new("", &worker);
        let read = |client: &str| {
            let request = Request {
                method: Method::Get,
                path: "/api/live".into(),
                query: [("client", client)].into_iter().collect(),
                body: vec![],
            };
            let bytes = routes.answer(&request, false).unwrap().body();
            let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
            serde_json::from_slice::<Value>(&bytes[4..4 + size]).unwrap()
        };
        let initial = Generation::INITIAL;
        let active = select(&board, initial).unwrap();
        let source = Cameras::new(&settings, 1);
        let sample = focus_sample(&source, &mut Sampler::default(), active);
        let mut group = frame(vec![]);
        group.cameras.insert(CameraName::Camera2, sent());
        let area = Region::whole(16, 8);
        group.loupe = Some((area, Arc::new(worker.memory.count(vec![1, 2, 3]))));
        board.publish_measured(group, Some(sample));
        let before = read("before");
        assert_eq!(before["parts"], json!([0, 0, 3]));
        assert_eq!(before["cameras"][0]["focus"]["loupe"], 2);
        assert_eq!(before["cameras"][0]["focus"]["region"], json!(area));
        assert_eq!(before["cameras"][1]["image"], 1);
        assert!(before["cameras"][1].get("focus").is_none());

        board
            .set_focus(
                edit(initial),
                active.revision,
                CameraName::Camera1,
                None,
                false,
            )
            .unwrap();
        let after = read("after");
        assert_eq!(after["number"], before["number"]);
        assert_eq!(after["parts"], json!([0, 0]));
        assert!(after["cameras"][0].get("focus").is_none());
    }

    #[test]
    fn live_focus_needs_two_reliable_frames_after_a_missing_camera() {
        let settings = focus_settings();
        let config = Configuration::new(&settings, &settings.preview);
        let board = Board::new(status::channel().1, config);
        let active = select(&board, Generation::INITIAL).unwrap();
        let source = Cameras::new(&settings, 1);
        let mut sampler = Sampler::default();
        let mut reliable = || {
            let sample = focus_sample(&source, &mut sampler, active);
            board.publish_measured(frame(Vec::new()), Some(sample));
            let report = board.lock().focus.latest.unwrap().document();
            assert_eq!(report["quality"], "reliable");
            report
        };
        let missing = || {
            let mut partial = frame(Vec::new());
            partial.cameras = BTreeMap::from([(CameraName::Camera2, sent())]);
            board.publish(partial);
            assert!(board.lock().focus.latest.is_none());
        };

        assert!(reliable()["peak"].is_null());
        missing();
        assert!(reliable()["peak"].is_null());
        let confirmed = reliable();
        let score = confirmed["score"].as_f64().unwrap();
        assert_eq!(confirmed["peak"], score);
        missing();
        assert_eq!(reliable()["peak"], score);
    }

    #[test]
    fn live_focus_replacement_retires_old_scores_even_at_the_same_revision() {
        let settings = focus_settings();
        let config = || Configuration::new(&settings, &settings.preview);
        let source = Cameras::new(&settings, 1);
        for replace in [false, true] {
            let board = Board::new(status::channel().1, config());
            let initial = Generation::INITIAL;
            let jpeg = board.set_bandwidth(edit(initial), 1, true).unwrap();
            let old_frame = || Frame {
                capture_rate_hz: Some(200.0),
                display_version: jpeg.version,
                ..frame(vec![])
            };
            let active = select(&board, initial).unwrap();
            let mut sampler = Sampler::default();
            let mut sample = |choice| focus_sample(&source, &mut sampler, choice);
            board.publish_measured(old_frame(), Some(sample(active)));
            board.publish_measured(old_frame(), Some(sample(active)));
            assert!(board.lock().focus.latest.unwrap().document()["peak"].is_number());
            let late = sample(active);

            let next = if replace {
                board.replace(config())
            } else {
                board.restart()
            };
            {
                let state = board.lock();
                assert!(state.frame.is_none() && state.focus.latest.is_none());
                assert_eq!(state.page.focus.revision, 0);
            }
            assert!(select(&board, initial).is_err());
            let fresh = select(&board, next).unwrap();
            assert_eq!(fresh.revision, active.revision);
            // Neither old acquisition work nor an obsolete encoding can
            // bring the previous frame or its rate back.
            board.publish_measured(old_frame(), Some(late));
            board.publish(Frame {
                generation: next,
                ..frame(vec![])
            });
            assert!(board.lock().frame.is_none());

            let first = Frame {
                generation: next,
                display_version: board.settings().0,
                ..frame(vec![])
            };
            board.publish_measured(first, Some(sample(fresh)));
            let state = board.lock();
            assert!(state.frame.as_ref().unwrap().capture_rate_hz.is_none());
            let reading = state.focus.latest.unwrap().document();
            assert!(reading["score"].is_number() && reading["peak"].is_null());
        }
    }

    #[test]
    fn restart_does_not_wait_for_a_suspended_page_or_give_it_old_images_when_armed() {
        let (mut reporter, reports) = status::channel();
        let board = Board::new(reports, Configuration::default());
        board.publish(frame(vec![]));
        let (send, receive) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let mut stalled = board.lock();
            assert!(stalled.frame.is_some());
            scope.spawn(|| {
                let next = board.restart();
                reporter.report(status(0));
                send.send(next).unwrap();
            });
            let next = receive.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_ne!(next, Generation::INITIAL);
            board.refresh(&mut stalled);
            assert_eq!(stalled.page.generation, next);
            assert_eq!(stalled.page.status.as_deref(), Some(&status(0)));
            assert!(stalled.frame.is_none());
        });
        // The image thread could also be finishing an old group.
        board.publish(frame(vec![]));
        assert!(board.lock().frame.is_none());
        assert_eq!(board.replace(Configuration::default()), Generation(3));
    }

    #[test]
    fn a_suspended_browser_delays_the_change_without_blocking_capture() {
        let board = Board::new(status::channel().1, Configuration::default());
        board.publish(frame(vec![]));
        let next = Arc::new(Configuration::default());
        let client = board.lock();
        let pending = board.try_replace(Arc::clone(&next)).unwrap_err();
        assert!(Arc::ptr_eq(&pending, &next));
        assert_eq!(client.page.generation, Generation::INITIAL);
        drop(client);

        let generation = board.try_replace(pending).ok().unwrap();
        assert_ne!(generation, Generation::INITIAL);
        board.publish(frame(vec![]));
        let state = board.lock();
        assert!(Arc::ptr_eq(&next, &state.page.config));
        assert!(state.frame.is_none());
    }

    fn controlled_edit() -> Edit<'static> {
        Edit {
            generation: Generation::INITIAL,
            credentials: Some(crate::presentation::Credentials {
                client: "operator",
                run: "run",
                lease: Some("current"),
                unclaimed_epoch: None,
            }),
        }
    }

    #[test]
    fn standalone_startup_does_not_wait_for_a_suspended_browser() {
        let settings = focus_settings();
        let board = Board::with_presentation(
            status::channel().1,
            Configuration::new(&settings, &settings.preview),
            Some(Box::new(|_, _, _, _| false)),
        );
        let (done, completion) = std::sync::mpsc::sync_channel(1);
        thread::scope(|scope| {
            let browser = board.lock();
            assert!(browser.page.viewport.is_some());
            scope.spawn(|| {
                board.without_presentation();
                done.send(()).unwrap();
            });
            let result = completion.recv_timeout(Duration::from_secs(5));
            drop(browser);
            result.unwrap();
        });
        assert!(!board.shared());
        let state = board.lock();
        assert!(state.page.viewport.is_none());
        assert_eq!(state.page.generation, Generation::INITIAL);
        assert_eq!(state.page.version, 2);
    }

    #[test]
    fn restart_during_the_presentation_check_refuses_an_old_edit() {
        let board = Arc::new_cyclic(|weak: &std::sync::Weak<Board>| {
            let weak = weak.clone();
            let check = move |_: &str, _: &str, _: Option<&str>, _: Option<&str>| {
                let board = weak.upgrade().unwrap();
                assert!(board.state.try_lock().is_err());
                board.restart();
                true
            };
            let settings = focus_settings();
            Board::with_presentation(
                status::channel().1,
                Configuration::new(&settings, &settings.preview),
                Some(Box::new(check)),
            )
        });
        assert!(board.set_bandwidth(controlled_edit(), 1, true).is_err());
        let state = board.lock();
        assert_eq!(state.page.generation, Generation(2));
        assert!(!state.page.low_bandwidth);
    }

    #[test]
    fn waiting_visits_follow_viewport_changes_and_ignore_earlier_crops() {
        let settings = focus_settings();
        let board = Arc::new(Board::with_presentation(
            status::channel().1,
            Configuration::new(&settings, &settings.preview),
            Some(Box::new(|_, _, _, _| true)),
        ));
        let select = |revision, region| {
            board
                .set_viewport(
                    controlled_edit(),
                    Viewport {
                        revision,
                        camera: CameraName::Camera1,
                        region,
                        scale: 1.0,
                    },
                )
                .unwrap()
        };
        let (version, _) = select(1, Some(crop(1).region));
        let visit = board.enter("observer").unwrap();
        let old = Wish {
            version,
            ..wish(0, 3)
        };
        let limit = Duration::from_secs(5);
        let update = thread::scope(|scope| {
            let waiting = scope.spawn(|| visit.wait(&old, limit));
            assert!(board.wait_while(limit, |s| s.wanted_crops().is_empty()));
            assert_eq!(board.lock().wanted_crops(), [crop(1)]);
            select(2, Some(crop(2).region));
            waiting.join().unwrap()
        });
        assert_eq!(update.crop, Some(crop(2)));
        assert_eq!(update.viewport.unwrap().revision, 3);
        assert!(update.frame.is_none());
        assert_eq!(board.lock().wanted_crops(), [crop(2)]);
        board.publish(frame(vec![(crop(1), sent()), (crop(3), sent())]));
        assert!(visit.wait(&old, Duration::ZERO).frame.is_none());
        board.publish(frame(vec![(crop(2), sent())]));
        assert!(visit.wait(&old, Duration::ZERO).frame.is_some());

        select(3, None);
        let whole = visit.wait(&old, Duration::ZERO);
        assert!(whole.crop.is_none() && whole.frame.is_some());
    }

    #[test]
    fn a_shared_pan_leaves_an_independent_crop_waiting_for_its_turn() {
        let settings = focus_settings();
        let board = Arc::new(Board::with_presentation(
            status::channel().1,
            Configuration::new(&settings, &settings.preview),
            Some(Box::new(|_, _, _, _| true)),
        ));
        let own = Wish {
            independent: true,
            ..wish(0, 3)
        };
        let viewer = board.enter("viewer").unwrap();
        viewer.wait(&own, Duration::ZERO);
        let shared = Viewport {
            revision: 1,
            camera: CameraName::Camera1,
            region: Some(crop(1).region),
            scale: 1.0,
        };
        board.set_viewport(controlled_edit(), shared).unwrap();
        assert_eq!(board.lock().wanted_crops(), [crop(3)]);
        board.publish(frame(vec![(crop(3), sent())]));
        let update = viewer.wait(&own, Duration::ZERO);
        assert!(update.frame.is_some());
        assert_eq!(update.crop, Some(crop(3)));
        assert!(update.viewport.is_none());
        assert!(update.page.unwrap().viewport.is_none());
    }

    #[test]
    fn replacement_discards_pending_crops_and_late_pictures_but_keeps_visits() {
        let board = Arc::new(Board::new(status::channel().1, Configuration::default()));
        board.publish(frame(vec![(crop(1), sent())]));
        let first = board.enter("first").unwrap();
        let sending = first.wait(
            &Wish {
                version: 0,
                ..wish(0, 1)
            },
            Duration::ZERO,
        );
        let other = board.enter("other").unwrap();
        let old = wish(1, 2);
        other.wait(&old, Duration::ZERO);
        assert_eq!(board.lock().wanted_crops(), [crop(2)]);

        let next = board.replace(Configuration::default());
        assert!(board.lock().frame.is_none());
        assert!(board.lock().wanted_crops().is_empty());
        assert!(board.for_images(Generation::INITIAL).is_none());
        assert!(matches!(board.enter("first"), Err(Refusal::Behind)));
        assert_eq!(sending.page.unwrap().generation, Generation::INITIAL);
        assert_eq!(sending.frame.unwrap().1.generation, Generation::INITIAL);

        // A request validated just before replacement must not restore its crop.
        let update = other.wait(&old, Duration::ZERO);
        assert!(update.frame.is_none());
        assert_eq!(update.page.unwrap().generation, next);
        assert!(board.lock().wanted_crops().is_empty());
        let current = Frame {
            generation: next,
            ..frame(vec![])
        };
        board.publish(current);
        board.publish(frame(vec![]));
        let state = board.lock();
        assert_eq!(state.number, 2);
        assert_eq!(state.frame.as_ref().unwrap().generation, next);
    }

    #[test]
    fn a_missing_camera_does_not_hold_up_the_others_at_one_to_one() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports, Configuration::default()));
        let visit = board.enter("page").unwrap();
        let mut partial = frame(Vec::new());
        partial.cameras = BTreeMap::from([(CameraName::Camera2, sent())]);
        board.publish(partial);
        let (_, group) = visit.wait(&wish(0, 1), Duration::ZERO).frame.unwrap();
        assert!(group.cameras.contains_key(&CameraName::Camera2));
        // A present camera still needs its exact crop.
        board.publish(frame(Vec::new()));
        assert!(visit.wait(&wish(1, 1), Duration::ZERO).frame.is_none());
    }

    #[test]
    fn a_slow_page_keeps_its_crop_until_it_gets_images() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports, Configuration::default()));
        let ask = |id, x| {
            board
                .enter(id)
                .unwrap()
                .wait(&wish(0, x), Duration::ZERO)
                .frame
        };
        assert!(ask("slow", 1).is_none());
        assert!(ask("fast", 2).is_none());
        // Only one crop fits at a time. Both pages must get a turn.
        board.publish(frame(vec![(crop(1), sent())]));
        assert_eq!(board.lock().wanted_crops(), [crop(2), crop(1)]);
        board.publish(frame(vec![(crop(2), sent())]));
        assert!(ask("fast", 2).is_some());
        assert_eq!(board.lock().wanted_crops(), [crop(1)]);
        board.publish(frame(vec![(crop(1), sent())]));
        assert_eq!(ask("slow", 1).unwrap().0, 3);
        assert!(board.lock().wanted_crops().is_empty());
    }

    #[test]
    fn a_slow_page_gets_images_while_the_state_changes_all_the_time() {
        let (mut reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports, Configuration::default()));
        let mut images = 0;
        thread::scope(|scope| {
            scope.spawn(|| {
                while board.wait_for_demand() {
                    thread::sleep(Duration::from_millis(5));
                    board.publish(frame(Vec::new()));
                }
            });
            scope.spawn(|| {
                for number in 0.. {
                    reporter.report(status(number));
                    thread::sleep(Duration::from_millis(10));
                    if board.is_stopping() {
                        break;
                    }
                }
            });
            let mut wish = Wish {
                status_only: false,
                independent: false,
                generation: Generation::INITIAL,
                seen: 0,
                version: 0,
                crop: None,
                compare: None,
            };
            for _ in 0..20 {
                let visit = board.enter("page").unwrap();
                if let Some((number, _)) = visit.wait(&wish, Duration::from_secs(5)).frame {
                    wish.seen = number;
                    images += 1;
                }
                wish.version = board.page(|page| page.version);
                drop(visit);
                thread::sleep(Duration::from_millis(60));
            }
            board.end(End::Session(None));
        });
        // Every other answer has images.
        assert!(images >= 5, "{images} of 20");
    }

    #[test]
    fn a_failed_reporter_clears_armed_even_after_the_image_thread_failed() {
        let (mut reporter, reports) = status::channel();
        let board = Board::new(reports, Configuration::default());
        reporter.report(status(0));
        board.end(End::Failed("image thread".into()));
        let version = board.page(|page| {
            assert_eq!(page.status.as_ref().unwrap().state, "armed");
            page.version
        });
        reporter.fail();
        for _ in 0..2 {
            board.page(|page| {
                assert!(page.status.is_none());
                assert!(matches!(&page.end, Some(End::Failed(reason)) if reason == "image thread"));
                assert_eq!(page.version, version + 1);
            });
        }
    }

    #[test]
    fn a_late_failure_cannot_replace_the_outcome() {
        let (reporter, reports) = status::channel();
        let board = Board::new(reports, Configuration::default());
        board.end(End::Failed("first".into()));
        board.end(End::Session(Some(Outcome {
            ending: status::Ending::StoppedByOperator,
            summary: Default::default(),
        })));
        let version = board.page(|page| page.version);
        board.end(End::Failed("late".into()));
        reporter.fail();
        board.page(|page| {
            assert!(matches!(page.end, Some(End::Session(Some(_)))));
            assert_eq!(page.version, version);
        });
    }

    #[test]
    fn a_page_that_knows_the_outcome_does_not_wait_for_images() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports, Configuration::default()));
        board.end(End::Session(None));
        let visit = board.enter("late").unwrap();
        let wish = Wish {
            status_only: false,
            independent: false,
            generation: Generation::INITIAL,
            seen: 0,
            version: board.page(|page| page.version),
            crop: None,
            compare: None,
        };
        let limit = Duration::from_secs(2);
        let update = visit.wait(&wish, limit);
        assert!(update.waited < limit);
        board.publish(frame(Vec::new()));
        assert!(visit.wait(&wish, Duration::ZERO).frame.is_none());
    }

    #[test]
    fn an_equal_state_is_no_news() {
        let (mut reporter, reports) = status::channel();
        let board = Board::new(reports, Configuration::default());
        let mut version_after = |publishing| {
            reporter.report(status(publishing));
            board.page(|page| page.version)
        };
        let first = version_after(1);
        assert_eq!(version_after(1), first);
        assert_eq!(version_after(2), first + 1);
    }

    #[test]
    fn status_only_withdraws_image_demand_and_follows_the_session() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports, Configuration::default()));
        let local = board.enter("local").unwrap();
        let active = wish(0, 1);
        local.wait(&active, Duration::ZERO);
        assert_eq!(board.lock().wanted_crops(), [crop(1)]);

        let paused = Wish {
            status_only: true,
            version: 0,
            ..wish(0, 1)
        };
        assert!(local.wait(&paused, Duration::ZERO).page.is_some());
        assert!(!board.lock().clients[0].wants_images());
        assert!(board.lock().wanted_crops().is_empty());

        let other = board.enter("other").unwrap();
        other.wait(&active, Duration::ZERO);
        local.wait(&paused, Duration::ZERO);
        assert_eq!(board.lock().wanted_crops(), [crop(1)]);
        board.publish(frame(vec![(crop(1), sent())]));
        assert!(local.wait(&paused, Duration::ZERO).frame.is_none());
        assert!(other.wait(&active, Duration::ZERO).frame.is_some());
        assert!(local.wait(&active, Duration::ZERO).frame.is_some());

        board.end(End::Session(None));
        let page = local.wait(&paused, Duration::ZERO).page.unwrap();
        assert!(matches!(page.end, Some(End::Session(_))));
    }

    #[test]
    fn a_page_that_left_wants_no_images() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports, Configuration::default()));
        let visit = board.enter("page").unwrap();
        let wish = Wish {
            status_only: false,
            independent: false,
            generation: Generation::INITIAL,
            seen: 0,
            version: 0,
            crop: None,
            compare: None,
        };
        assert!(visit.wait(&wish, Duration::ZERO).frame.is_none());
        drop(visit);
        let is_wanted = || board.lock().clients[0].wants_images();
        assert!(is_wanted());
        thread::sleep(CLIENT_LEFT);
        assert!(!is_wanted());
    }

    #[test]
    fn the_page_without_images_for_the_longest_time_is_first() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports, Configuration::default()));
        let short = Duration::from_millis(1);
        let first = board.enter("first").unwrap();
        let second = board.enter("second").unwrap();
        board.publish(frame(vec![(crop(1), sent())]));
        assert!(first.wait(&wish(0, 1), short).frame.is_some());
        // The second page gives up and asks again after the first one.
        assert!(second.wait(&wish(0, 2), short).frame.is_none());
        let limit = Duration::from_secs(5);
        thread::scope(|scope| {
            scope.spawn(|| first.wait(&wish(1, 1), limit));
            while board.lock().wanted_crops().is_empty() {}
            scope.spawn(|| second.wait(&wish(1, 2), limit));
            while board.lock().wanted_crops().len() < 2 {}
            assert_eq!(board.lock().wanted_crops(), [crop(2), crop(1)]);
            board.end(End::Failed(String::new()));
        });
    }
}
