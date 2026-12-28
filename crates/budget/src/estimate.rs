use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use cam_recorder_config::Settings;
use cam_recorder_images::{ImageShape, SlotLayout, TooLarge};

use crate::available::Available;

const MIB: u128 = 1024 * 1024;
/// Groups besides those that history and segments keep: one that is being
/// filled, two on their way between the processes, as a filled slot or as a
/// grant, and one that the preview may hold.
const WORKING_GROUPS: u128 = 4;
/// Recordings store images in chunks of this many rows.
const CHUNK_ROWS: u128 = 256;
/// Private memory of the recorder and the camera process, and of each writer
/// after the first.
const PROCESS_OVERHEAD: u128 = 512 * MIB;
const LEAST_WRITER_OVERHEAD: u128 = 64 * MIB;
/// Rendering is limited to 900 MB of answers. Allow also for allocator
/// retention, open recordings, alignment and the publication list.
const PLAYER: u128 = 2048 * MIB;
const LEAST_MARGIN: u128 = 512 * MIB;
const FILE_OVERHEAD: u128 = MIB;
const FRAME_METADATA: u128 = 128;

/// Estimated bytes of memory and disk space for one session.
///
/// The sizes have 128 bits because a session file may ask for far more than a
/// machine can have, and the refusal shall say how much.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Budget {
    /// The images of one segment.
    pub completed_segment_bytes: u128,
    /// The images kept for the pre-trigger frames of the next segment.
    pub live_pre_trigger_bytes: u128,
    /// The rest of the image pool: groups on their way, and alignment.
    pub capture_working_bytes: u128,
    /// The buffers of the camera SDK, as far as their number is known.
    pub acquisition_buffer_bytes: u128,
    pub writer_overhead_bytes: u128,
    pub process_overhead_bytes: u128,
    pub preview_worker_bytes: u128,
    /// Reserved only when the embedded Player fits alongside Live.
    pub player_bytes: u128,
    /// The image worker has one thread. HTTP requests run separately.
    pub preview_worker_cpu_percent: u8,
    pub safety_margin_bytes: u128,
    /// Everything above, with one segment per unit of `recording_capacity`.
    pub peak_memory_bytes: u128,
    /// The images of one recording, if compression saves nothing.
    pub disk_artifact_bytes: u128,
    /// The same with everything else in the file.
    pub recording_file_bytes: u128,
    /// All recordings that can be unfinished at once, with their metadata.
    pub disk_total_bytes: u128,
    /// The memory shared with the camera process, which is a part of the peak.
    pub shared_memory_bytes: u128,
    /// Hardware IDs of the cameras whose number of buffers is unknown.
    pub unknown_buffer_counts: Vec<String>,
    slots: u128,
}

/// Hardware IDs of the cameras whose number of buffers is unknown. This is also known
/// about a session that is too large for a [`Budget`].
pub fn unknown_buffer_counts(
    settings: &Settings,
    buffer_counts: &BTreeMap<String, u64>,
) -> Vec<String> {
    let ids = settings.cameras.values().map(|camera| &camera.hardware_id);
    ids.filter(|id| known_buffer_count(buffer_counts, id).is_none())
        .cloned()
        .collect()
}

fn known_buffer_count(buffer_counts: &BTreeMap<String, u64>, hardware_id: &str) -> Option<u64> {
    let count = buffer_counts.get(hardware_id).copied();
    count.filter(|&count| count > 0)
}

impl Budget {
    /// `buffer_counts` holds the SDK buffers of each camera by hardware ID.
    pub fn new(
        settings: &Settings,
        buffer_counts: &BTreeMap<String, u64>,
    ) -> Result<Self, EstimateTooLarge> {
        Self::for_session(settings, buffer_counts, false)
    }

    /// When changing settings the Player can already be serving requests.
    /// Include its reservation in the peak before checking the new settings.
    pub fn for_session(
        settings: &Settings,
        buffer_counts: &BTreeMap<String, u64>,
        player_running: bool,
    ) -> Result<Self, EstimateTooLarge> {
        let slot_bytes = slot_layout(settings)
            .map_err(|TooLarge| EstimateTooLarge)?
            .slot_bytes();
        let player_bytes = if player_running { PLAYER } else { 0 };
        Self::checked(
            settings,
            slot_bytes as u128,
            buffer_counts,
            player_bytes,
            None,
        )
        .ok_or(EstimateTooLarge)
    }

    /// A disarmed full-sensor view retains the selector's pre-trigger history,
    /// but cannot start a segment. Keep the existing writers and Player.
    /// Check the recording budget separately before retiring its pool and
    /// again on return. Only the temporary pool has these smaller dimensions.
    pub fn sensor_preview(
        &self,
        settings: &Settings,
        buffer_counts: &BTreeMap<String, u64>,
    ) -> Result<Self, EstimateTooLarge> {
        let slot_bytes = slot_layout(settings)
            .map_err(|TooLarge| EstimateTooLarge)?
            .slot_bytes();
        Self::checked(
            settings,
            slot_bytes as u128,
            buffer_counts,
            self.player_bytes,
            Some(self),
        )
        .ok_or(EstimateTooLarge)
    }

    /// Returns nothing if a number does not fit into 128 bits.
    fn checked(
        settings: &Settings,
        slot_bytes: u128,
        buffer_counts: &BTreeMap<String, u64>,
        player_bytes: u128,
        return_to: Option<&Self>,
    ) -> Option<Self> {
        let recording = &settings.recording;
        let pre_trigger = u128::from(recording.window.pre_trigger_frames());
        let frames = if return_to.is_some() {
            0
        } else {
            u128::from(recording.window.total_frames())
        };
        let capacity = u128::from(recording.recording_capacity);
        let workers = u128::from(recording.writer_workers);

        let mut group = 0_u128;
        let mut chunked_group = 0_u128;
        let mut buffers = 0_u128;
        for camera in settings.cameras.values() {
            let region = camera.settings.readout_region;
            let height = u128::from(region.height());
            let row = u128::from(region.width())
                .checked_mul(settings.pixel_format.bytes_per_sample() as u128)?;
            let image = row.checked_mul(height)?;
            let stored_rows = height.next_multiple_of(CHUNK_ROWS.min(height));
            group = group.checked_add(image)?;
            chunked_group = chunked_group.checked_add(row.checked_mul(stored_rows)?)?;
            let count = known_buffer_count(buffer_counts, &camera.hardware_id).unwrap_or(0);
            buffers = buffers.checked_add(image.checked_mul(u128::from(count))?)?;
        }

        let segment = group.checked_mul(frames)?;
        let live = group.checked_mul(pre_trigger)?;
        let segments = segment.checked_mul(capacity)?;
        let slots = capacity
            .checked_mul(frames)?
            .checked_add(pre_trigger + WORKING_GROUPS)?;
        let shared = slots.checked_mul(slot_bytes)?;
        // Slots are at least as large as their images.
        let working = shared.checked_sub(segments.checked_add(live)?)?;

        let writers = match return_to {
            Some(original) => original.writer_overhead_bytes,
            None => workers
                .checked_mul(LEAST_WRITER_OVERHEAD.max(five_percent(segment)))?
                .checked_add(workers.checked_sub(1)?.checked_mul(PROCESS_OVERHEAD)?)?,
        };
        let preview = &settings.preview;
        let (preview_worker_bytes, preview_worker_cpu_percent) = if preview.enabled {
            (
                u128::from(preview.worker_memory_mib) * MIB,
                preview.worker_cpu_percent.min(100),
            )
        } else {
            (0, 0)
        };
        let subtotal = shared
            .checked_add(buffers)?
            .checked_add(writers)?
            .checked_add(PROCESS_OVERHEAD)?
            .checked_add(preview_worker_bytes)?
            .checked_add(player_bytes)?;
        let margin = LEAST_MARGIN.max(five_percent(subtotal));

        // Without compression, chunks reach the disk with their unused rows.
        let artifact = match recording.gzip_compression_level {
            0 => chunked_group.checked_mul(frames)?,
            _ => segment,
        };
        let metadata = frames * settings.cameras.len() as u128 * FRAME_METADATA;
        let file = if return_to.is_some() {
            0
        } else {
            artifact
                .checked_add(five_percent(artifact))?
                .checked_add(FILE_OVERHEAD + metadata)?
        };

        Some(Self {
            completed_segment_bytes: segment,
            live_pre_trigger_bytes: live,
            capture_working_bytes: working,
            acquisition_buffer_bytes: buffers,
            writer_overhead_bytes: writers,
            process_overhead_bytes: PROCESS_OVERHEAD,
            preview_worker_bytes,
            player_bytes,
            preview_worker_cpu_percent,
            safety_margin_bytes: margin,
            peak_memory_bytes: subtotal.checked_add(margin)?,
            disk_artifact_bytes: artifact,
            recording_file_bytes: file,
            disk_total_bytes: file.checked_mul(capacity)?,
            shared_memory_bytes: shared,
            unknown_buffer_counts: unknown_buffer_counts(settings, buffer_counts),
            slots,
        })
    }

    /// Drop preview if the full session exceeds available memory or the
    /// additional threads would leave too little address space.
    pub fn fit_preview(
        &mut self,
        available: u64,
        headroom: impl FnOnce() -> std::io::Result<u64>,
    ) -> Option<String> {
        if self.player_bytes != 0 {
            self.set_player(0);
        }
        if self.preview_worker_bytes == 0 {
            return None;
        }
        let subtotal =
            self.peak_memory_bytes - self.safety_margin_bytes - self.preview_worker_bytes;
        let margin = LEAST_MARGIN.max(five_percent(subtotal));
        if subtotal + margin > u128::from(available) {
            return None;
        }
        let reason = match self.memory_shortage(available) {
            Some(shortage) => format!("{shortage} with the preview"),
            None => match headroom() {
                Ok(bytes) if u128::from(bytes) >= self.peak_memory_bytes => return None,
                Ok(bytes) => format!(
                    "memory limits leave {bytes} B for recording and preview, {} B required",
                    self.peak_memory_bytes
                ),
                Err(error) => format!("cannot check memory limits ({error})"),
            },
        };
        self.preview_worker_bytes = 0;
        self.preview_worker_cpu_percent = 0;
        self.safety_margin_bytes = margin;
        self.peak_memory_bytes = subtotal + margin;
        Some(format!("preview unavailable: {reason}"))
    }

    /// Keep recording first, then Live. Return their preview warning and
    /// any separate Player warning. Neither warning refuses recording.
    pub fn fit_web(
        &mut self,
        available: u64,
        headroom: impl Fn() -> std::io::Result<u64>,
    ) -> (Option<String>, Option<String>) {
        let preview = self.fit_preview(available, &headroom);
        if self.preview_worker_bytes == 0 || self.memory_shortage(available).is_some() {
            return (preview, None);
        }

        // The current peak fits in u64, so the extra allowance and its
        // share of the margin fit in the u128 estimate.
        self.set_player(PLAYER);
        let warning = match self.memory_shortage(available) {
            Some(shortage) => Some(format!("Player unavailable: {shortage} with playback")),
            None => match headroom() {
                Ok(bytes) if u128::from(bytes) >= self.peak_memory_bytes => None,
                Ok(bytes) => Some(format!(
                    "Player unavailable: memory limits leave {bytes} B, playback and recording need {} B",
                    self.peak_memory_bytes,
                )),
                Err(error) => Some(format!(
                    "Player unavailable: cannot check memory limits ({error})"
                )),
            },
        };
        if warning.is_some() {
            self.set_player(0);
        }
        (None, warning)
    }

    fn set_player(&mut self, bytes: u128) {
        let subtotal =
            self.peak_memory_bytes - self.safety_margin_bytes - self.player_bytes + bytes;
        self.player_bytes = bytes;
        self.safety_margin_bytes = LEAST_MARGIN.max(five_percent(subtotal));
        self.peak_memory_bytes = subtotal + self.safety_margin_bytes;
    }

    /// The number of image slots to allocate.
    pub fn pool_slots(&self) -> Result<NonZeroU32, PoolTooLarge> {
        let addressable = isize::try_from(self.shared_memory_bytes).is_ok();
        u32::try_from(self.slots)
            .ok()
            .filter(|_| addressable)
            .and_then(NonZeroU32::new)
            .ok_or(PoolTooLarge {
                slots: self.slots,
                bytes: self.shared_memory_bytes,
            })
    }

    /// Everything the machine has too little of.
    ///
    /// If [`Self::unknown_buffer_counts`] is not empty, more may be missing.
    pub fn shortages(&self, available: &Available) -> Vec<Shortage> {
        let memory = self.memory_shortage(available.memory_bytes);
        let disk = self.disk_shortage(available.disk_bytes);
        memory.into_iter().chain(disk).collect()
    }

    pub fn memory_shortage(&self, available_bytes: u64) -> Option<Shortage> {
        let shortage = Shortage::Memory {
            required_bytes: self.peak_memory_bytes,
            available_bytes,
        };
        Some(shortage).filter(Shortage::is_real)
    }

    pub fn disk_shortage(&self, available_bytes: u64) -> Option<Shortage> {
        let shortage = Shortage::Disk {
            required_bytes: self.disk_total_bytes,
            available_bytes,
        };
        Some(shortage).filter(Shortage::is_real)
    }

    /// `limit_bytes` is that of [`file_size_limit`](crate::file_size_limit).
    /// The limit applies per file. The shared image pool is one memory
    /// file sized with ftruncate, including the padding of every slot.
    pub fn file_size_shortage(&self, limit_bytes: u64) -> Option<Shortage> {
        let shortage = if self.shared_memory_bytes > self.recording_file_bytes {
            Shortage::PoolFileSize {
                required_bytes: self.shared_memory_bytes,
                available_bytes: limit_bytes,
            }
        } else {
            Shortage::FileSize {
                required_bytes: self.recording_file_bytes,
                available_bytes: limit_bytes,
            }
        };
        Some(shortage).filter(Shortage::is_real)
    }

    /// Refuses a session that does not fit or whose size is not fully known.
    ///
    /// After this, [`Self::pool_slots`] succeeds.
    ///
    /// `directory` is the one of the session, for the message.
    pub fn require(&self, available: &Available, directory: &Path) -> Result<(), CannotRecord> {
        if let Some(hardware_id) = self.unknown_buffer_counts.first() {
            return Err(CannotRecord::UnknownBufferCount(hardware_id.clone()));
        }
        let shortages = self.shortages(available);
        if !shortages.is_empty() {
            return Err(CannotRecord::Shortages {
                directory: directory.to_owned(),
                shortages,
            });
        }
        self.pool_slots().map_err(CannotRecord::PoolTooLarge)?;
        Ok(())
    }
}

/// Five percent, rounded up to whole bytes.
fn five_percent(bytes: u128) -> u128 {
    bytes.div_ceil(20)
}

/// The slots that hold the images of this session.
pub fn slot_layout(settings: &Settings) -> Result<SlotLayout, TooLarge> {
    let shapes = settings
        .cameras
        .iter()
        .map(|(&name, camera)| {
            let region = camera.settings.readout_region;
            Ok((name, ImageShape::new(region, settings.pixel_format)?))
        })
        .collect::<Result<_, TooLarge>>()?;
    SlotLayout::new(&shapes)
}

/// Something the machine has too little of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortage {
    Memory {
        required_bytes: u128,
        available_bytes: u64,
    },
    Disk {
        required_bytes: u128,
        available_bytes: u64,
    },
    /// A recording exceeds the per-file limit.
    FileSize {
        required_bytes: u128,
        available_bytes: u64,
    },
    /// The file backing the shared image pool exceeds the per-file limit.
    PoolFileSize {
        required_bytes: u128,
        available_bytes: u64,
    },
}

impl Shortage {
    fn is_real(&self) -> bool {
        let (_, required_bytes, available_bytes) = self.details();
        required_bytes > u128::from(available_bytes)
    }

    fn details(&self) -> (&'static str, u128, u64) {
        match *self {
            Self::Memory {
                required_bytes,
                available_bytes,
            } => (
                "record estimate exceeds available memory",
                required_bytes,
                available_bytes,
            ),
            Self::Disk {
                required_bytes,
                available_bytes,
            } => (
                "record estimate exceeds free disk space",
                required_bytes,
                available_bytes,
            ),
            Self::FileSize {
                required_bytes,
                available_bytes,
            } => (
                "record estimate exceeds the limit for the size of a file",
                required_bytes,
                available_bytes,
            ),
            Self::PoolFileSize {
                required_bytes,
                available_bytes,
            } => (
                "shared image pool exceeds the limit for the size of a file",
                required_bytes,
                available_bytes,
            ),
        }
    }
}

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (reason, required, available) = self.details();
        write!(
            f,
            "{reason} ({required} B required, {available} B available)"
        )
    }
}

/// Why a session is refused before it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CannotRecord {
    /// The hardware ID of a camera with an unknown number of SDK buffers.
    UnknownBufferCount(String),
    Shortages {
        directory: PathBuf,
        shortages: Vec<Shortage>,
    },
    PoolTooLarge(PoolTooLarge),
}

impl fmt::Display for CannotRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownBufferCount(hardware_id) => {
                write!(f, "acquisition buffer count unavailable for {hardware_id}")
            }
            Self::Shortages {
                directory,
                shortages,
            } => {
                write!(f, "Cannot record to {}: ", directory.display())?;
                for (index, shortage) in shortages.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{shortage}")?;
                }
                Ok(())
            }
            Self::PoolTooLarge(error) => error.fmt(f),
        }
    }
}

impl Error for CannotRecord {}

/// The session needs an image pool that no machine can have, however much memory
/// it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolTooLarge {
    pub slots: u128,
    pub bytes: u128,
}

impl fmt::Display for PoolTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the session keeps {} groups of images ({} B) at once, \
             more than one image pool can hold",
            self.slots, self.bytes
        )
    }
}

impl Error for PoolTooLarge {}

/// The session needs more memory than can be counted or addressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EstimateTooLarge;

impl fmt::Display for EstimateTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the images of this session need more memory than any system can address")
    }
}

impl Error for EstimateTooLarge {}
