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
    // A change of 1 is no edge, one of 12 is just none and 80 is a strong one.
    assert_eq!(pixels[0], [253; 3]);
    assert_eq!(pixels[4], [100; 3]);
    assert_eq!(pixels[6], [168, 96, 87]);
    assert_eq!(pixels[7], [180; 3]);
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
