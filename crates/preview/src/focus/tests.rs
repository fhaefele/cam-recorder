use super::*;
use crate::simulation::{Cameras, settings};
use cam_recorder_model::CameraName::{Camera1, Camera4};

fn camera(format: PixelFormat, width: u64, height: u64) -> Cameras {
    let settings = settings(&[(1, width, height, 90), (4, 16, 8, 0)], format, 100, "");
    Cameras::new(&settings, 1)
}

fn patch(format: PixelFormat, sample: impl Fn(usize, usize) -> u16) -> Frame {
    let source = camera(format, 64, 64);
    let group = source.group(|_, x, y| sample(x, y)).unwrap();
    let area = Area::new(0, 0, 64, 64).unwrap();
    Frame::copy(&group.image(Camera1).unwrap(), area).unwrap()
}

// Alternating bands, optically blurred by a box of width 2 * radius + 1.
fn bands(format: PixelFormat, radius: usize) -> Frame {
    let full = format.max_sample();
    patch(format, |x, _| {
        let span = x + 16 - radius..=x + 16 + radius;
        let level = |column: usize| {
            if column % 16 < 8 {
                full / 4
            } else {
                3 * full / 4
            }
        };
        span.map(level).sum::<u16>() / (2 * radius + 1) as u16
    })
}

#[test]
fn sharp_bands_have_the_expected_score_and_lose_it_with_blur() {
    for format in PixelFormat::ALL {
        let [sharp, mild, blurred] = [0, 1, 3].map(|r| bands(format, r).score().unwrap());
        // Seven of the 63 pixel intervals cross an edge, at every row.
        let full = format.max_sample();
        let contrast = f64::from(3 * full / 4 - full / 4) / f64::from(full);
        let expected = contrast * (7.0_f64 / 63.0).sqrt();
        assert!((sharp - expected).abs() < 1e-12);
        assert!(sharp > mild && mild > blurred && blurred > 0.0);
    }
}

#[test]
fn native_low_bits_affect_the_score_even_when_display_samples_match() {
    for format in [PixelFormat::Mono10, PixelFormat::Mono12] {
        let unit = 1_u16 << (format.significant_bits() - 8);
        let score = |extra| {
            patch(format, |x, _| {
                if x < 32 {
                    64 * unit
                } else {
                    128 * unit + extra
                }
            })
            .score()
            .unwrap()
        };
        assert!(score(unit - 1) > score(0));
    }
}

#[test]
fn a_flat_dark_clipped_or_noisy_patch_cannot_set_a_peak() {
    for format in PixelFormat::ALL {
        let full = format.max_sample();
        let noisy = patch(format, |x, y| {
            // Fixed, decorrelated midtone samples with no saturation.
            let mut word = (y * 64 + x) as u32;
            word = (word ^ (word >> 8)).wrapping_mul(0x9e37_79b9);
            word = (word ^ (word >> 16)).wrapping_mul(0x85eb_ca6b);
            full / 4 + ((word >> 16) as u16 % (full / 2))
        });
        let dark = patch(format, |x, y| if (x, y) == (3, 3) { full } else { 0 });
        let flat = patch(
            format,
            |x, y| if (x, y) == (3, 3) { full } else { full / 2 },
        );
        let clipped = patch(format, |x, _| if x < 16 { full } else { full / 2 });
        let mut meter = Meter::default();
        for (frame, quality) in [
            (dark, Quality::Dark),
            (flat, Quality::LowDetail),
            (clipped, Quality::Clipped),
            (noisy, Quality::Noisy),
        ] {
            let reading = meter.measure(Camera1, &frame);
            assert_eq!(
                reading,
                Reading {
                    score: None,
                    peak: None,
                    quality
                }
            );
        }
        let dim = patch(format, |x, _| if x % 16 < 8 { 0 } else { full / 32 });
        assert_eq!(meter.measure(Camera1, &dim).quality, Quality::Reliable);
    }
}

#[test]
fn five_percent_near_white_disqualifies_an_otherwise_sharp_edge() {
    for (format, near_white) in [
        (PixelFormat::Mono8, 254),
        (PixelFormat::Mono10, 1018),
        (PixelFormat::Mono12, 4075),
    ] {
        let middle = format.max_sample() / 2;
        let stripe = |bright| patch(format, |x, _| if x < 4 { bright } else { middle });
        assert_eq!(stripe(format.max_sample()).score(), Err(Quality::Clipped));
        assert_eq!(stripe(near_white).score(), Err(Quality::Clipped));
        assert!(stripe(near_white - 1).score().is_ok());

        // One column is exactly five percent. Cross the limit by one pixel.
        let source = camera(format, 20, 16);
        let area = Area::new(0, 0, 20, 16).unwrap();
        let edge = |height| {
            let group = source
                .group(|_, x, y| {
                    if x == 0 && y < height {
                        near_white
                    } else {
                        middle
                    }
                })
                .unwrap();
            Frame::copy(&group.image(Camera1).unwrap(), area).unwrap()
        };
        assert_eq!(edge(16).score(), Err(Quality::Clipped));
        assert!(edge(15).score().is_ok());
    }
}

#[test]
fn the_copy_uses_sensor_coordinates_and_releases_the_single_slot() {
    let area = Area::new(3, 5, 13, 11).unwrap();
    for format in PixelFormat::ALL {
        let source = camera(format, 16, 16);
        let group = source.group(|_, x, y| (x + 16 * y) as u16).unwrap();
        let image = group.image(Camera1).unwrap();
        let frame = Frame::copy(&image, area).unwrap();
        let expected: Vec<u16> = (5..16)
            .flat_map(|y| (3..16).map(move |x| x + y * 16))
            .collect();
        assert_eq!(frame.samples, expected);
        drop(group);
        assert_eq!(source.pool.usage().retained, 0);

        let group = source.group(|_, _, _| 11).unwrap();
        let image = group.image(Camera1).unwrap();
        let storage = (frame.samples.as_ptr(), frame.row.as_ptr());
        let next = frame.reuse(&image, area).unwrap();
        assert_eq!((next.samples.as_ptr(), next.row.as_ptr()), storage);
        assert_eq!(next.samples, vec![11; 13 * 11]);
        let outside = Area::new(3, 6, 13, 11).unwrap();
        assert!(next.reuse(&image, outside).is_none());
    }
}

#[test]
fn area_limits_apply_to_each_axis_and_the_last_pixel_counts() {
    assert!(Area::new(0, 0, 8, 8).is_some());
    assert!(Area::new(0, 0, 512, 512).is_some());
    for length in [0, 7, 513, usize::MAX] {
        assert!(Area::new(0, 0, length, 8).is_none());
        assert!(Area::new(0, 0, 8, length).is_none());
    }
    assert!(Area::new(usize::MAX, 0, 8, 8).is_none());
    assert!(Area::new(0, usize::MAX - 1, 8, 8).is_none());

    // A single resolved edge at the far side of the largest selection.
    let source = camera(PixelFormat::Mono12, 520, 512);
    let group = source
        .group(|_, x, _| if x == 519 { 3072 } else { 1024 })
        .unwrap();
    let image = group.image(Camera1).unwrap();
    let area = Area::new(8, 0, 512, 512).unwrap();
    let frame = Frame::copy(&image, area).unwrap();
    assert!(frame.score().is_ok());
    let moved = Area::new(7, 0, 512, 512).unwrap();
    assert_eq!(
        frame.reuse(&image, moved).unwrap().score(),
        Err(Quality::LowDetail)
    );
}

#[test]
fn peaks_require_consecutive_evidence_and_resets_are_independent() {
    let mut meter = Meter::default();
    let sharp = bands(PixelFormat::Mono8, 0);
    let blurred = bands(PixelFormat::Mono8, 3);
    let flat = patch(PixelFormat::Mono8, |_, _| 60);
    let best = sharp.score().ok();
    let lower = blurred.score().ok();
    assert_eq!(meter.measure(Camera1, &sharp).peak, None);
    assert_eq!(meter.measure(Camera1, &flat).peak, None);
    assert_eq!(meter.measure(Camera1, &sharp).peak, None);
    assert_eq!(meter.measure(Camera1, &blurred).peak, lower);
    assert_eq!(meter.measure(Camera1, &sharp).peak, lower);
    assert_eq!(meter.measure(Camera1, &sharp).peak, best);
    assert_eq!(meter.measure(Camera1, &flat).peak, best);
    assert_eq!(meter.measure(Camera4, &blurred).peak, None);
    assert_eq!(meter.measure(Camera4, &blurred).peak, lower);
    meter.reset(Camera4);
    assert_eq!(meter.measure(Camera4, &blurred).peak, None);
    assert_eq!(meter.measure(Camera1, &blurred).peak, best);
    meter.reset_all();
    assert_eq!(meter.measure(Camera1, &sharp).peak, None);
    assert_eq!(meter.measure(Camera4, &blurred).peak, None);
}

#[test]
fn comparisons_restart_on_area_shape_and_format_changes() {
    let mut meter = Meter::default();
    let a = Area::new(0, 0, 32, 32).unwrap();
    let b = Area::new(2, 0, 32, 32).unwrap();
    let c = Area::new(2, 0, 32, 24).unwrap();
    for (area, width, format) in [
        (a, 64, PixelFormat::Mono8),
        (b, 64, PixelFormat::Mono8),
        (c, 64, PixelFormat::Mono8),
        (c, 80, PixelFormat::Mono8),
        (c, 80, PixelFormat::Mono12),
    ] {
        let source = camera(format, width, 64);
        let group = source
            .group(|_, x, _| if x < 16 { 96 } else { 192 })
            .unwrap();
        let frame = Frame::copy(&group.image(Camera1).unwrap(), area).unwrap();
        assert_eq!(meter.measure(Camera1, &frame).peak, None);
        assert!(meter.measure(Camera1, &frame).peak.is_some());
    }
}
