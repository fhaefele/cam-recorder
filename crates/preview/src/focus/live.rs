//! One shared choice of focus region. Only the image worker touches native
//! samples. The board updates a peak only when publishing the matching frame.

use super::{Area, Frame, ImageShape, MAX_ROW, MAX_SIDE, Meter, Quality, Reading, Region};
use crate::configuration::Shown;
use cam_recorder_display::{Image, Reduction, Samples, Settings, png};
use cam_recorder_images::{ImageLease, LeaseIdentity};
use cam_recorder_model::CameraName;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

// Allow scheduling jitter at 1 Hz without pairing frames across a long pause.
const MAX_GAP: Duration = Duration::from_millis(1250);

pub(crate) const SCRATCH_BYTES: u64 = (MAX_SIDE * MAX_SIDE * 2 + MAX_ROW) as u64;

#[derive(Clone, Copy, Default)]
pub(crate) struct Selection {
    pub revision: u64,
    target: Option<Target>,
}

#[derive(Clone, Copy)]
struct Target {
    camera: CameraName,
    region: Region,
    area: Area,
    since: Instant,
}

impl Selection {
    pub fn document(self) -> Value {
        json!({
            "revision": self.revision.to_string(),
            "camera": self.target.map(|t| t.camera.as_str()),
            "region": self.target.map(|t| t.region),
        })
    }
}

/// One full native patch and a weak identity. Offering an image again for
/// another view cannot turn one sharp frame into two consecutive sharp ones.
#[derive(Default)]
pub(crate) struct Sampler {
    frame: Option<Frame>,
    last: Option<(Instant, LeaseIdentity)>,
}

impl Sampler {
    pub fn copy(
        &mut self,
        choice: Selection,
        images: &ImageLease,
        since: Instant,
    ) -> Option<Pending<'_>> {
        let target = choice.target?;
        if since < target.since {
            return None;
        }
        let image = images.image(target.camera)?;
        let identity = images.identity();
        if self
            .last
            .as_ref()
            .is_some_and(|(time, last)| since < *time || *last == identity)
        {
            return None;
        }
        self.frame = match self.frame.take() {
            Some(buffer) => buffer.reuse(&image, target.area),
            None => Frame::copy(&image, target.area),
        };
        let frame = self.frame.as_ref()?;
        self.last = Some((since, identity));
        Some(Pending {
            camera: target.camera,
            revision: choice.revision,
            captured: since,
            frame,
        })
    }
}

pub(crate) struct Pending<'a> {
    pub camera: CameraName,
    revision: u64,
    captured: Instant,
    frame: &'a Frame,
}

impl Pending<'_> {
    pub fn region(&self) -> Region {
        self.frame.area.0
    }

    /// Use exactly the samples the meter sees, even when the main image
    /// is reduced, cropped elsewhere or sent as JPEG.
    pub fn loupe(&self, settings: &Settings) -> Vec<u8> {
        let Region { width, height, .. } = self.region();
        let bits = self.frame.shape.format().significant_bits() as u8;
        let native = &self.frame.samples;
        let bytes;
        let samples = if bits == 8 {
            bytes = native.iter().map(|&code| code as u8).collect::<Vec<_>>();
            Samples::Eight(&bytes)
        } else {
            Samples::Sixteen {
                samples: native,
                bits,
            }
        };
        png(
            &Image {
                width,
                height,
                samples,
            },
            settings,
            Reduction::None,
        )
    }

    /// Only after returning the group. No board lock during scoring.
    pub fn measure(self) -> Sample {
        Sample {
            revision: self.revision,
            captured: self.captured,
            shape: self.frame.shape,
            result: self.frame.score(),
        }
    }
}

pub(crate) struct Sample {
    revision: u64,
    captured: Instant,
    shape: ImageShape,
    result: Result<f64, Quality>,
}

#[derive(Clone, Copy)]
pub(crate) struct Report {
    pub camera: CameraName,
    revision: u64,
    reading: Reading,
    time_ms: u64,
}

impl Report {
    pub fn document(self) -> Value {
        json!({
            "revision": self.revision.to_string(),
            "score": self.reading.score,
            "peak": self.reading.peak,
            "quality": self.reading.quality,
            "sweep": self.reading.sweep,
            "relative_percent": self.reading.relative_percent,
            "time_ms": self.time_ms,
        })
    }
}

#[derive(Default)]
pub(crate) struct Comparisons {
    regions: BTreeMap<CameraName, Region>,
    meter: Meter,
    started: Option<Instant>,
    previous: Option<Instant>,
    pub latest: Option<Report>,
}

impl Comparisons {
    pub fn change(
        &mut self,
        current: Selection,
        camera: CameraName,
        shown: &Shown,
        region: Option<Region>,
        reset: bool,
    ) -> Result<Selection, &'static str> {
        let target = if let Some(region) = region {
            if !region.is_within(shown.width, shown.height) {
                return Err("the focus region is outside the camera image");
            }
            if shown.width > MAX_ROW / shown.format.bytes_per_sample() {
                return Err("the image rows are too wide for focus measurement");
            }
            let width = region.width.min(MAX_SIDE);
            let height = region.height.min(MAX_SIDE);
            let area = Area::new(
                region.x + (region.width - width) / 2,
                region.y + (region.height - height) / 2,
                width,
                height,
            )
            .ok_or("the focus region needs at least eight pixels on each side")?;
            if self.regions.insert(camera, region) != Some(region) || reset {
                self.meter.reset(camera);
            }
            Some(Target {
                camera,
                region,
                area,
                since: Instant::now(),
            })
        } else {
            if current.target.map(|t| t.camera) != Some(camera) {
                return Err("this camera is not measuring focus");
            }
            self.regions.remove(&camera);
            self.meter.reset(camera);
            None
        };
        if let Some(old) = current.target
            && old.camera != camera
        {
            self.interrupt(old.camera);
        }
        self.latest = None;
        Ok(Selection {
            revision: current.revision + 1,
            target,
        })
    }

    /// Keep a proven peak, but don't pair samples across a gap or camera switch.
    fn interrupt(&mut self, camera: CameraName) {
        if let Some(history) = self.meter.cameras.get_mut(&camera) {
            history.pass = Default::default();
        }
    }

    pub fn publish<T>(
        &mut self,
        current: Selection,
        cameras: &BTreeMap<CameraName, T>,
        sample: Option<Sample>,
    ) {
        self.latest = None;
        let Some(target) = current.target else {
            return;
        };
        // A repeated frame has no new sample either, but it isn't a gap.
        if !cameras.contains_key(&target.camera) {
            self.interrupt(target.camera);
            return;
        }
        let Some(sample) = sample.filter(|s| s.revision == current.revision) else {
            return;
        };
        if self
            .previous
            .replace(sample.captured)
            .is_some_and(|last| sample.captured.duration_since(last) > MAX_GAP)
        {
            self.interrupt(target.camera);
        }
        // One clock for all viewers, even across a camera switch or reset.
        let start = *self.started.get_or_insert(sample.captured);
        self.latest = Some(Report {
            time_ms: sample.captured.duration_since(start).as_millis() as u64,
            camera: target.camera,
            revision: sample.revision,
            reading: self
                .meter
                .record(target.camera, target.area, sample.shape, sample.result),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulation::{Cameras, settings};
    use cam_recorder_model::{
        CameraName::{Camera1, Camera2},
        PixelFormat,
    };

    fn shown() -> Shown {
        Shown {
            width: 520,
            height: 16,
            format: PixelFormat::Mono12,
            step: 4,
        }
    }

    #[test]
    fn live_focus_reuses_storage_and_measures_distinct_groups_without_a_timer() {
        let settings = settings(
            &[(1, 520, 16, 0), (2, 16, 8, 0)],
            PixelFormat::Mono12,
            200,
            "",
        );
        let source = Cameras::new(&settings, 1);
        let mut sampler = Sampler::default();
        let mut comparisons = Comparisons::default();
        let disabled = Selection::default();
        let group = || {
            source
                .group(|_, x, _| if x < 260 { 1000 } else { 2000 })
                .unwrap()
        };
        let first = group();
        assert!(sampler.copy(disabled, &first, Instant::now()).is_none());
        assert!(sampler.frame.is_none());
        let whole = Some(Region::whole(520, 16));
        let choice = comparisons
            .change(disabled, Camera1, &shown(), whole, false)
            .unwrap();
        assert_eq!(
            choice.target.unwrap().area,
            Area::new(4, 0, 512, 16).unwrap()
        );
        let now = choice.target.unwrap().since;
        assert!(
            sampler
                .copy(choice, &first, now - Duration::from_secs(1))
                .is_none()
        );
        let pending = sampler.copy(choice, &first, now).unwrap();
        let storage = pending.frame.samples.as_ptr();
        let repeated = first.clone();
        drop(first);
        comparisons.publish(choice, &settings.cameras, Some(pending.measure()));
        assert!(comparisons.latest.unwrap().reading.peak.is_none());
        let duplicate = sampler.copy(choice, &repeated, now);
        assert!(duplicate.is_none());
        comparisons.publish(choice, &settings.cameras, duplicate.map(Pending::measure));
        assert!(comparisons.latest.is_none());
        drop(repeated);
        assert_eq!(source.pool.usage().retained, 0);

        // Same slot, same clock tick, but a different source frame.
        let second = group();
        let pending = sampler.copy(choice, &second, now).unwrap();
        assert_eq!(storage, pending.frame.samples.as_ptr());
        drop(second);
        assert_eq!(source.pool.usage().retained, 0);
        comparisons.publish(choice, &settings.cameras, Some(pending.measure()));
        let reading = comparisons.latest.unwrap().reading;
        assert!(reading.score.is_some());
        assert_eq!(reading.peak, reading.score);
    }

    #[test]
    fn source_time_controls_the_sweep_at_slow_and_fast_preview_rates() {
        let settings = settings(&[(1, 520, 16, 0)], PixelFormat::Mono12, 200, "");
        let source = Cameras::new(&settings, 1);
        for period in [33, 100, 1020] {
            let mut sampler = Sampler::default();
            let mut comparisons = Comparisons::default();
            let selection = comparisons
                .change(
                    Selection::default(),
                    Camera1,
                    &shown(),
                    Some(Region::whole(520, 16)),
                    false,
                )
                .unwrap();
            let start = selection.target.unwrap().since;
            let mut sample = |millis, contrast: u16| {
                let group = source
                    .group(|_, x, _| if x < 260 { 1000 } else { 1000 + contrast })
                    .unwrap();
                let captured = start + Duration::from_millis(millis);
                let patch = sampler.copy(selection, &group, captured).unwrap();
                drop(group);
                comparisons.publish(selection, &settings.cameras, Some(patch.measure()));
                let document = comparisons.latest.unwrap().document();
                assert_eq!(document["time_ms"], millis);
                document
            };
            for i in 0..2 {
                let flat = sample(i * period, 400);
                assert_eq!(flat["sweep"], "seeking");
                assert!(flat["relative_percent"].is_null());
            }
            assert_eq!(sample(2 * period, 800)["sweep"], "unstable");
            let high = sample(3 * period, 800);
            assert_eq!(high["sweep"], "rising");
            assert!(high["relative_percent"].is_null());
            assert!(sample(4 * period, 400)["relative_percent"].is_null());
            let lower = sample(5 * period, 400);
            assert_eq!(lower["sweep"], "confirmed");
            assert_eq!(lower["relative_percent"], 50.0);
            let resumed = sample(5 * period + 2000, 400);
            assert_eq!(resumed["sweep"], "seeking");
            assert_eq!(resumed["peak"], high["peak"]);
            assert!(resumed["relative_percent"].is_null());
        }
    }

    #[test]
    fn live_focus_rejects_late_scores_and_keeps_peaks_separate() {
        let settings = settings(
            &[(1, 520, 16, 0), (2, 520, 16, 0)],
            PixelFormat::Mono12,
            200,
            "",
        );
        let source = Cameras::new(&settings, 1);
        let mut sampler = Sampler::default();
        let mut next = |choice| {
            let group = source
                .group(|_, x, _| if x % 16 < 8 { 200 } else { 3200 })
                .unwrap();
            sampler
                .copy(choice, &group, Instant::now())
                .unwrap()
                .measure()
        };
        let mut history = Comparisons::default();
        let area = Some(Region::whole(520, 16));
        let first = history
            .change(Selection::default(), Camera1, &shown(), area, false)
            .unwrap();
        history.publish(first, &settings.cameras, Some(next(first)));
        history.publish(first, &settings.cameras, Some(next(first)));
        let peak = history.latest.unwrap().reading.peak.unwrap();
        let other = history
            .change(first, Camera2, &shown(), area, false)
            .unwrap();
        assert!(history.latest.is_none());
        history.publish(other, &settings.cameras, Some(next(other)));
        assert!(history.latest.unwrap().reading.peak.is_none());
        let back = history
            .change(other, Camera1, &shown(), area, false)
            .unwrap();
        history.publish(back, &settings.cameras, Some(next(back)));
        assert_eq!(history.latest.unwrap().reading.peak, Some(peak));
        let delayed = next(back);
        let reset = history.change(back, Camera1, &shown(), area, true).unwrap();
        history.publish(reset, &settings.cameras, Some(delayed));
        assert!(history.latest.is_none());
        history.publish(reset, &settings.cameras, Some(next(reset)));
        assert!(history.latest.unwrap().reading.peak.is_none());
        history.publish(reset, &settings.cameras, Some(next(reset)));
        // The centre 512 columns stay the same but the operator's region changed.
        let smaller = Some(Region {
            x: 4,
            ..Region::whole(512, 16)
        });
        let moved = history
            .change(reset, Camera1, &shown(), smaller, false)
            .unwrap();
        history.publish(moved, &settings.cameras, Some(next(moved)));
        assert!(history.latest.unwrap().reading.peak.is_none());
        let off = history
            .change(moved, Camera1, &shown(), None, false)
            .unwrap();
        assert!(off.target.is_none() && history.latest.is_none());
    }

    #[test]
    fn live_focus_refuses_oversized_source_rows_even_for_small_areas() {
        let wide = Shown {
            width: MAX_ROW / 2 + 1,
            ..shown()
        };
        let mut history = Comparisons::default();
        assert!(
            history
                .change(
                    Selection::default(),
                    Camera1,
                    &wide,
                    Some(Region::whole(8, 8)),
                    false
                )
                .is_err()
        );
        assert!(history.regions.is_empty());
    }
}
