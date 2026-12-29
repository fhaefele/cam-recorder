use ::png::{BitDepth, ColorType, Decoder};
use cam_recorder_display::{Image, Reduction, Samples, Settings, png};
use proptest::prelude::*;

struct Decoded {
    size: (u32, u32),
    colour: ColorType,
    depth: BitDepth,
    data: Vec<u8>,
}

fn decode(file: &[u8]) -> Decoded {
    let mut reader = Decoder::new(std::io::Cursor::new(file))
        .read_info()
        .unwrap();
    let mut data = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut data).unwrap();
    Decoded {
        size: (info.width, info.height),
        colour: info.color_type,
        depth: info.bit_depth,
        data,
    }
}

fn eight(samples: &[u8], width: usize) -> Image<'_> {
    Image {
        width,
        height: samples.len() / width,
        samples: Samples::Eight(samples),
    }
}

fn shown(image: &Image, settings: &str) -> Decoded {
    let settings = Settings::from_json(settings).unwrap();
    decode(&png(image, &settings, Reduction::None))
}

proptest! {
    #[test]
    fn samples_are_exact_without_display_settings(
        width in 1..40_usize,
        bits in prop_oneof![Just(10_u8), Just(12)],
        samples in prop::collection::vec(any::<u16>(), 1600),
    ) {
        let samples = &samples[..width * (1600 / width)];
        let low: Vec<_> = samples.iter().map(|&sample| sample as u8).collect();
        let decoded = decode(&png(&eight(&low, width), &Settings::default(), Reduction::None));
        prop_assert_eq!(decoded.size, (width as u32, (1600 / width) as u32));
        prop_assert_eq!((decoded.colour, decoded.depth), (ColorType::Grayscale, BitDepth::Eight));
        prop_assert_eq!(decoded.data, low);

        let samples: Vec<_> = samples.iter().map(|sample| sample >> (16 - bits)).collect();
        let image = Image {
            width,
            height: 1600 / width,
            samples: Samples::Sixteen { samples: &samples, bits },
        };
        let decoded = decode(&png(&image, &Settings::default(), Reduction::None));
        prop_assert_eq!(decoded.depth, BitDepth::Sixteen);
        let found: Vec<_> = decoded.data.as_chunks().0.iter()
            .map(|&pair| u16::from_be_bytes(pair) >> (16 - bits)).collect();
        prop_assert_eq!(found, samples);
    }

    /// Every combination works on every size, and what is black stays black.
    #[test]
    fn display_settings_never_fail_and_keep_the_size(
        width in 1..70_usize,
        height in 1..70_usize,
        hdr: bool, clahe: bool, clipping: bool, edges: bool,
        limit in 1..=64_u8,
        seed in any::<u8>(),
    ) {
        let samples: Vec<_> = (0..width * height)
            .map(|index| if index % 5 == 0 { 0 } else { (index * 37) as u8 ^ seed })
            .collect();
        let settings = format!(
            r#"{{"hdrEnabled": {hdr}, "claheEnabled": {clahe}, "clipping": {clipping},
                "edges": {edges}, "clipLimit": {limit}, "tileGridSize": 16}}"#
        );
        let decoded = shown(&eight(&samples, width), &settings);
        prop_assert_eq!(decoded.size, (width as u32, height as u32));
        let is_colour = clipping || edges;
        prop_assert_eq!(decoded.colour == ColorType::Rgb, is_colour);
        if !edges {
            let bytes = if is_colour { 3 } else { 1 };
            for index in (0..samples.len()).step_by(5) {
                prop_assert_eq!(decoded.data[index * bytes], 0);
            }
        }
    }
}

/// Whoever sends the files relies on this limit.
#[test]
fn files_of_pure_noise_are_hardly_larger_than_their_samples() {
    let (width, height) = (612, 512);
    // A generator with a period of 2^32.
    let mut state = 1_u32;
    let mut noise = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 16) as u16
    };
    let deep: Vec<_> = (0..width * height).map(|_| noise() >> 4).collect();
    let low: Vec<_> = deep.iter().map(|sample| (sample >> 4) as u8).collect();
    let twelve = Image {
        width,
        height,
        samples: Samples::Sixteen {
            samples: &deep,
            bits: 12,
        },
    };
    let marks = Settings::from_json(r#"{"clipping": true, "edges": true}"#).unwrap();
    for (image, settings, bytes_per_pixel) in [
        (eight(&low, width), Settings::default(), 1),
        (twelve, Settings::default(), 2),
        (eight(&low, width), marks, 3),
    ] {
        let bytes = png(&image, &settings, Reduction::None).len();
        let samples = bytes_per_pixel * width * height;
        assert!(bytes < samples + samples / 100, "{bytes} for {samples}");
    }
}

#[test]
fn higher_levels_brighten_dark_samples_more() {
    let samples = [0, 10, 100, 255];
    let level = |level| {
        let settings = format!(r#"{{"hdrEnabled": true, "hdrLevel": {level}}}"#);
        shown(&eight(&samples, 4), &settings).data
    };
    // 255 * ln(1 + 2^level * x / 255) / ln(1 + 2^level), rounded.
    assert_eq!(level(1), [0, 18, 134, 255]);
    assert_eq!(level(6), [0, 77, 199, 255]);
}

#[test]
fn local_contrast_spreads_a_flat_part_over_the_whole_range() {
    // Every tile has the values from 100 to 107 equally often.
    let line: Vec<_> = (0..512).map(|x| 100 + (x % 64 / 8) as u8).collect();
    let settings = r#"{"claheEnabled": true, "clipLimit": 64, "tileGridSize": 8}"#;
    let data = shown(&eight(&line.repeat(64), 512), settings).data;
    let values: Vec<_> = data[..64].iter().step_by(8).copied().collect();
    assert_eq!(values, [32, 64, 96, 128, 159, 191, 223, 255]);
}

#[test]
fn local_contrast_has_no_seams_between_its_tiles() {
    // The values change in the middle of the tiles, so each lies in two of them.
    let line: Vec<_> = (0..512).map(|x| 100 + ((x + 32) / 64) as u8).collect();
    let settings = r#"{"claheEnabled": true, "clipLimit": 64, "tileGridSize": 8}"#;
    let data = shown(&eight(&line.repeat(64), 512), settings).data;
    let part = &data[96..160];
    assert!(part[0].abs_diff(part[63]) > 40, "{part:?}");
    assert!(
        part.windows(2).all(|pair| pair[0].abs_diff(pair[1]) <= 2),
        "{part:?}"
    );
}

#[test]
fn clipping_and_edges_follow_the_source() {
    let samples = [253, 254, 255, 100, 100, 112, 100, 180];
    let data = shown(&eight(&samples, 8), r#"{"clipping": true}"#).data;
    let pixels = data.as_chunks::<3>().0;
    assert_eq!(
        pixels[..4],
        [[253; 3], [255, 40, 40], [255, 40, 40], [100; 3]]
    );

    let data = shown(&eight(&samples, 8), r#"{"edges": true}"#).data;
    let pixels = data.as_chunks::<3>().0;
    // Both faint and strong edges get the selected colour.
    assert_eq!(pixels[0], [253; 3]);
    assert_eq!(pixels[4], [25, 217, 25]);
    assert_eq!(pixels[6], [25, 217, 25]);
    assert_eq!(pixels[7], [180; 3]);
}

#[test]
fn peaking_sees_the_same_dark_steps_before_contrast_at_each_depth() {
    let view = r#"{"edges":true,"edgeMode":"only","edgeColor":"cyan"}"#;
    let adjusted = r#"{"edges":true,"edgeMode":"only","edgeColor":"cyan",
                       "hdrEnabled":true,"claheEnabled":true}"#;
    let row = [1_u8, 2, 4, 7, 7, 13];
    let pixels = row.repeat(16);
    let image = eight(&pixels, row.len());
    let expected = shown(&image, view).data;
    let cyan = [0, 255, 255];
    let black = [0; 3];
    let line = [black, black, cyan, black, cyan, black];
    assert_eq!(expected.as_chunks::<3>().0, line.repeat(16));
    for bits in [10, 12, 16] {
        let shift = bits - 8;
        let deep: Vec<_> = pixels.iter().map(|&v| u16::from(v) << shift).collect();
        let image = Image {
            samples: Samples::Sixteen {
                samples: &deep,
                bits,
            },
            ..image
        };
        assert_eq!(shown(&image, adjusted).data, expected);
    }

    let sensitive = |level| {
        let settings = format!(r#"{{"edges":true,"edgeSensitivity":"{level}","edgeMode":"only"}}"#);
        let file = shown(&image, &settings);
        file.data
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|pixel| pixel[1] > 0)
            .count()
    };
    assert_eq!(sensitive("low"), 16);
    assert_eq!(sensitive("auto"), 32);
    assert_eq!(sensitive("high"), 64);
}

#[test]
fn clipping_wins_over_peaking_even_with_no_background() {
    let image = eight(&[254, 0, 255, 255], 1);
    let settings = r#"{"clipping":true,"edges":true,"edgeColor":"magenta",
                      "edgeMode":"only","hdrEnabled":true}"#;
    let clipped = [255, 40, 40];
    let data = shown(&image, settings).data;
    assert_eq!(
        data.as_chunks::<3>().0,
        [clipped, [255, 0, 255], clipped, clipped]
    );
}

#[test]
fn isolated_pixels_in_a_dark_field_have_no_peaking_halo_even_at_the_border() {
    let edges = r#"{"edges":true,"edgeMode":"only","edgeSensitivity":"high","clipping":true}"#;
    for spot in [0, 1, 4, 8, 9, 40, 44, 71, 72, 76, 80] {
        for value in [0, 10, 255] {
            let mut field = [4; 81];
            field[spot] = value;
            let data = shown(&eight(&field, 9), edges).data;
            let mut expected = [[0; 3]; 81];
            if value == 255 {
                expected[spot] = [255, 40, 40];
            }
            assert_eq!(
                data.as_chunks::<3>().0,
                expected,
                "spot {spot} value {value}"
            );
        }
    }
}

#[test]
fn a_faint_diagonal_edge_has_support_on_both_slopes() {
    for rising in [false, true] {
        let pixels: Vec<_> = (0..9)
            .flat_map(|y| {
                (0..9).map(move |x| {
                    let boundary = if rising { 8 - y } else { y };
                    if x > boundary { 8 } else { 2 }
                })
            })
            .collect();
        let data = shown(&eight(&pixels, 9), r#"{"edges":true,"edgeMode":"only"}"#).data;
        let marks = data.as_chunks::<3>().0;
        for y in 1..8 {
            let x = if rising { 8 - y } else { y };
            assert_eq!(marks[9 * y + x], [0, 255, 0]);
        }
    }
}

#[test]
fn weaker_steps_get_a_lighter_tint_in_overlay_mode() {
    let samples = [2, 5, 2, 35].repeat(8);
    let data = shown(&eight(&samples, 4), r#"{"edges":true}"#).data;
    for row in data.as_chunks::<3>().0.as_chunks::<4>().0 {
        assert_eq!(row[0], [1, 129, 1]);
        assert_eq!(row[2], [0, 192, 0]);
    }
}

#[test]
fn automatic_peaking_rejects_noise_and_keeps_detail_in_the_same_image() {
    let mut state = 1_u32;
    let samples: Vec<_> = (0..128 * 128)
        .map(|index| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 28) as u8 + if index % 128 < 64 { 0 } else { 40 }
        })
        .collect();
    let image = eight(&samples, 128);
    let data = shown(
        &image,
        r#"{"edges":true,"edgeMode":"only","edgeColor":"yellow"}"#,
    )
    .data;
    let mut detected = 0;
    let mut noise = 0;
    for (index, &pixel) in data.as_chunks::<3>().0.iter().enumerate() {
        if pixel == [255, 255, 0] {
            if index % 128 == 63 {
                detected += 1;
            } else {
                noise += 1;
            }
        }
    }
    assert_eq!(detected, 128);
    assert_eq!(noise, 0);
}

#[test]
fn reduced_images_have_the_mean_of_each_square() {
    let samples = [
        10, 20, 30, 40, 50, //
        10, 20, 30, 40, 51, //
        90, 90, 0, 1, 7,
    ];
    let file = png(&eight(&samples, 5), &Settings::default(), Reduction::Half);
    let decoded = decode(&file);
    assert_eq!(decoded.size, (3, 2));
    assert_eq!(decoded.data, [15, 35, 51, 90, 1, 7]);

    let deep = [4095, 4095, 0, 16];
    let image = Image {
        width: 2,
        height: 2,
        samples: Samples::Sixteen {
            samples: &deep,
            bits: 12,
        },
    };
    let decoded = decode(&png(&image, &Settings::default(), Reduction::Quarter));
    assert_eq!((decoded.size, decoded.depth), ((1, 1), BitDepth::Eight));
    assert_eq!(decoded.data, [128]);

    let clipping = Settings::from_json(r#"{"clipping": true}"#).unwrap();
    let decoded = decode(&png(&eight(&samples, 5), &clipping, Reduction::Half));
    assert_eq!(decoded.size, (5, 3));
}
