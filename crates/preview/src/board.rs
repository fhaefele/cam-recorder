//! What the image thread and the requests of the browsers share: the newest
//! images, who waits for some, and the state of the page.
//!
//! Only threads of the preview use it. All of them have the same low priority.

use crate::{
    limits::Counted,
    picture::Region,
    status::{Outcome, Reports, Status},
};
use cam_recorder_display::Settings;
use cam_recorder_model::CameraName;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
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
    /// When the recorder offered them.
    pub(crate) since: Instant,
    /// The version of the state whose display settings the pictures have.
    pub(crate) display_version: u64,
    pub(crate) cameras: BTreeMap<CameraName, Sent>,
    pub(crate) crops: Vec<(Crop, Sent)>,
}

/// A picture on its way to browsers.
pub(crate) struct Sent {
    pub(crate) region: Region,
    pub(crate) step: usize,
    pub(crate) histogram: [u32; 256],
    pub(crate) file: Arc<Counted>,
}

/// A part of the image of one camera that a page wants pixel by pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Crop {
    pub(crate) camera: CameraName,
    pub(crate) region: Region,
}

/// What a page has and what it wants.
pub(crate) struct Wish {
    /// The number of its last images, 0 for none.
    pub(crate) seen: u64,
    /// The version of the state that it knows, 0 for none.
    pub(crate) version: u64,
    pub(crate) crop: Option<Crop>,
}

pub(crate) struct Board {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    number: u64,
    frame: Option<Arc<Frame>>,
    /// When the pictures of the frame were ready.
    published: Instant,
    clients: Vec<Client>,
    reports: Reports,
    page: PageState,
    is_stopping: bool,
    is_image_thread_running: bool,
}

/// Everything about the page except the images. Pages get it when it changes.
pub(crate) struct PageState {
    pub(crate) version: u64,
    pub(crate) status: Option<Status>,
    /// As the browser keeps them. They hold for all pages.
    pub(crate) display: BTreeMap<CameraName, Map<String, Value>>,
    pub(crate) end: Option<End>,
    settings: BTreeMap<CameraName, Settings>,
}

/// Why there are no more images.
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
    /// When it got its last images, or came. That decides whose turn it is,
    /// however often it has asked since.
    last_images: Instant,
    /// The images that it waits for. They stay wanted between an answer without
    /// images and its next request, or a page that needs a while to ask again
    /// would get none while the state changes often.
    wanted: Option<Option<Crop>>,
    /// The version of the state that it got.
    version: u64,
}

impl Client {
    fn is_present(&self) -> bool {
        self.is_served || self.last_served.elapsed() < CLIENT_LEFT
    }

    fn wanted(&self) -> Option<Option<Crop>> {
        self.wanted.filter(|_| self.is_present())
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
    /// If there are images that the page does not have.
    pub(crate) frame: Option<(u64, Arc<Frame>)>,
    pub(crate) waited: Duration,
}

impl Board {
    pub(crate) fn new(reports: Reports) -> Self {
        Self {
            state: Mutex::new(State {
                number: 0,
                frame: None,
                published: Instant::now(),
                clients: Vec::new(),
                reports,
                page: PageState {
                    version: 1,
                    status: None,
                    display: BTreeMap::new(),
                    end: None,
                    settings: BTreeMap::new(),
                },
                is_stopping: false,
                is_image_thread_running: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change is complete before anything can panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- The image thread ----

    /// Waits until a page wants new images. `false` if the preview stops.
    pub(crate) fn wait_for_demand(&self) -> bool {
        let is_idle = |state: &mut State| {
            !state.is_stopping && state.clients.iter().all(|client| client.wanted().is_none())
        };
        let state = self.changed.wait_while(self.lock(), is_idle);
        !state.unwrap_or_else(PoisonError::into_inner).is_stopping
    }

    /// Waits, but not after the preview was stopped.
    pub(crate) fn pause(&self, time: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), time, |state| !state.is_stopping);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.lock().is_stopping
    }

    /// The parts of images that pages wait for, each once and the longest wait
    /// first.
    pub(crate) fn wanted_crops(&self) -> Vec<Crop> {
        let state = self.lock();
        let mut wanted: Vec<_> = state
            .clients
            .iter()
            .filter_map(|client| Some((client.last_images, client.wanted()??)))
            .collect();
        wanted.sort_by_key(|&(last_images, _)| last_images);
        let mut crops = Vec::new();
        for (_, crop) in wanted {
            if !crops.contains(&crop) {
                crops.push(crop);
            }
        }
        crops
    }

    /// The display settings, and the version of the state that they are from.
    pub(crate) fn settings(&self) -> (u64, BTreeMap<CameraName, Settings>) {
        let state = self.lock();
        (state.page.version, state.page.settings.clone())
    }

    pub(crate) fn publish(&self, frame: Frame) {
        let mut state = self.lock();
        for client in &mut state.clients {
            if client.wanted.is_some_and(|crop| frame.has(crop)) {
                client.wanted = None;
            }
        }
        state.number += 1;
        state.published = Instant::now();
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
                last_images: now,
                wanted: None,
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
        let state = self.lock();
        let clients = state.clients.iter();
        clients.filter(|client| client.is_present()).count()
    }

    /// Reads the state of the page, or what `read` makes of it.
    pub(crate) fn page<T>(&self, read: impl FnOnce(&PageState) -> T) -> T {
        let mut state = self.lock();
        state.refresh();
        read(&state.page)
    }

    /// Returns the version of the state that has these settings.
    pub(crate) fn set_display(
        &self,
        camera: CameraName,
        fields: Map<String, Value>,
        settings: Settings,
    ) -> u64 {
        let mut state = self.lock();
        state.page.display.insert(camera, fields);
        state.page.settings.insert(camera, settings);
        state.page.version += 1;
        let version = state.page.version;
        drop(state);
        self.changed.notify_all();
        version
    }

    // ---- The end ----

    pub(crate) fn end(&self, end: End) {
        let mut state = self.lock();
        state.refresh();
        state.page.version += 1;
        state.is_stopping |= matches!(end, End::Session(_));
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
    fn refresh(&mut self) {
        if let Some(status) = self.reports.read()
            && self.page.status.as_ref() != Some(&status)
        {
            self.page.status = Some(status);
            self.page.version += 1;
        }
    }

    fn client(&mut self, id: &str) -> Option<&mut Client> {
        self.clients.iter_mut().find(|client| client.id == id)
    }
}

impl Frame {
    fn has(&self, crop: Option<Crop>) -> bool {
        crop.is_none_or(|crop| self.crop(crop).is_some())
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
            state.refresh();
            let is_new =
                state.number > wish.seen && state.published.elapsed() <= LONGEST_SHELF_LIFE;
            let frame = state.frame.as_ref();
            let frame = frame
                .filter(|frame| is_new && frame.has(wish.crop))
                .cloned();
            // Also if the answer is only a new state.
            let wanted = (frame.is_none() && state.page.end.is_none()).then_some(wish.crop);
            if let Some(client) = state.client(&self.id)
                && client.wanted != wanted
            {
                client.wanted = wanted;
                self.board.changed.notify_all();
            }
            let waited = start.elapsed();
            let is_answered = frame.is_some() || state.page.version != wish.version;
            if is_answered || waited >= limit {
                let (number, version) = (state.number, state.page.version);
                if let Some(client) = state.client(&self.id) {
                    client.version = version;
                    if frame.is_some() {
                        client.last_images = Instant::now();
                    }
                }
                let frame = frame.map(|frame| (number, frame));
                return Update { frame, waited };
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
    use crate::status::{self, tests::status};
    use std::thread;

    fn frame(crops: Vec<(Crop, Sent)>) -> Frame {
        Frame {
            since: Instant::now(),
            display_version: 1,
            cameras: BTreeMap::new(),
            crops,
        }
    }

    #[test]
    fn a_slow_page_gets_images_while_the_state_changes_all_the_time() {
        let (mut reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports));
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
                seen: 0,
                version: 0,
                crop: None,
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
    fn an_equal_state_is_no_news() {
        let (mut reporter, reports) = status::channel();
        let board = Board::new(reports);
        let mut version_after = |publishing| {
            reporter.report(status(publishing));
            board.page(|page| page.version)
        };
        let first = version_after(1);
        assert_eq!(version_after(1), first);
        assert_eq!(version_after(2), first + 1);
    }

    #[test]
    fn a_page_that_left_wants_no_images() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports));
        let visit = board.enter("page").unwrap();
        let wish = Wish {
            seen: 0,
            version: 0,
            crop: None,
        };
        assert!(visit.wait(&wish, Duration::ZERO).frame.is_none());
        drop(visit);
        let is_wanted = || board.lock().clients[0].wanted().is_some();
        assert!(is_wanted());
        thread::sleep(CLIENT_LEFT);
        assert!(!is_wanted());
    }

    #[test]
    fn the_page_without_images_for_the_longest_time_is_first() {
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports));
        let crop = |x| Crop {
            camera: CameraName::Camera1,
            region: Region {
                x,
                y: 0,
                width: 1,
                height: 1,
            },
        };
        let wish = |seen, x| Wish {
            seen,
            version: 1,
            crop: Some(crop(x)),
        };
        let short = Duration::from_millis(1);
        let first = board.enter("first").unwrap();
        let second = board.enter("second").unwrap();
        let sent = Sent {
            region: crop(1).region,
            step: 1,
            histogram: [0; 256],
            file: Arc::new(crate::limits::Memory::new(9).count(Vec::new())),
        };
        board.publish(frame(vec![(crop(1), sent)]));
        assert!(first.wait(&wish(0, 1), short).frame.is_some());
        // The second page gives up and asks again after the first one.
        assert!(second.wait(&wish(0, 2), short).frame.is_none());
        let limit = Duration::from_secs(5);
        thread::scope(|scope| {
            scope.spawn(|| first.wait(&wish(1, 1), limit));
            while board.wanted_crops().is_empty() {}
            scope.spawn(|| second.wait(&wish(1, 2), limit));
            while board.wanted_crops().len() < 2 {}
            assert_eq!(board.wanted_crops(), [crop(2), crop(1)]);
            board.end(End::Failed(String::new()));
        });
    }
}
