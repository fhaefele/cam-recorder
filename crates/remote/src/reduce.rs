//! Smaller copies of complete grayscale Live overviews for one remote viewer.

use jpeg_encoder::{ColorType, Encoder};
use serde_json::Value;
use std::io::{BufRead, Cursor, Seek};

const MAX_HEADER: usize = 128 << 10;
const MAX_PIXELS: usize = 4 << 20;

/// The caller excludes crop, histogram and comparison queries. In particular,
/// a crop starting at (0, 0) need not carry the full camera description.
/// On any uncertainty keep the original packet, including all its images.
pub(crate) fn overview(data: &[u8], factor: usize) -> Option<Vec<u8>> {
    let (mut header, parts) = preflight(data, factor)?;

    // Write into one bounded buffer, then make room for the updated header.
    let mut packet = vec![0; data.len()];
    let mut written = 0;
    for (i, part) in parts.into_iter().enumerate() {
        let size = jpeg(
            part.png,
            part.width,
            part.height,
            factor,
            &mut packet[written..],
        )?;
        header["cameras"][i]["step"] = part.step.into();
        header["parts"][i] = size.into();
        written += size;
    }
    let json = serde_json::to_vec(&header).ok()?;
    let start = 4 + json.len();
    if json.len() > MAX_HEADER || start + written >= data.len() {
        return None;
    }
    packet.copy_within(..written, start);
    packet[..4].copy_from_slice(&(json.len() as u32).to_be_bytes());
    packet[4..start].copy_from_slice(&json);
    packet.truncate(start + written);
    packet.shrink_to_fit();
    Some(packet)
}

struct Part<'a> {
    png: &'a [u8],
    width: usize,
    height: usize,
    step: u32,
}

// A whole grid can fit the wire budget yet exceed the decoded pixel budget.
// Check all parts before allocating the output or decoding a single row.
fn preflight(data: &[u8], factor: usize) -> Option<(Value, Vec<Part<'_>>)> {
    if !matches!(factor, 2 | 4 | 8) || data.len() > crate::stream::MAX_PACKET {
        return None;
    }
    let (size, rest) = data.split_first_chunk::<4>()?;
    let size = u32::from_be_bytes(*size) as usize;
    if size > MAX_HEADER {
        return None;
    }
    let (json, mut images) = rest.split_at_checked(size)?;
    let header: Value = serde_json::from_slice(json).ok()?;
    let count = header["cameras"].as_array()?.len();
    if !(1..=4).contains(&count)
        || header["parts"].as_array()?.len() != count
        || header["number"].as_u64()? == 0
        || header["viewport"]["mode"] == "native"
        || header["state"]["viewport"]["mode"] == "native"
        || !header["state"]["focus"]["camera"].is_null()
    {
        return None;
    }

    let mut parts = Vec::with_capacity(count);
    let mut remaining = MAX_PIXELS;
    for i in 0..count {
        let camera = &header["cameras"][i];
        let name = camera["name"].as_str()?;
        let region = &camera["region"];
        if name.is_empty()
            || header["cameras"].as_array()?[..i]
                .iter()
                .any(|c| c["name"] == name)
            || camera["image"] != i
            || region["x"] != 0
            || region["y"] != 0
            || ["focus", "compared", "histogram", "auto_clahe"]
                .iter()
                .any(|key| camera.get(*key).is_some())
        {
            return None;
        }
        if let Some(state) = header.get("state") {
            let full = state["cameras"]
                .as_array()?
                .iter()
                .find(|c| c["name"] == name)?;
            if region["width"] != full["width"] || region["height"] != full["height"] {
                return None;
            }
        }
        let step = u32::try_from(camera["step"].as_u64()?).ok()?;
        if step == 0 {
            return None;
        }
        let extent = |key: &str| {
            let pixels = u32::try_from(region[key].as_u64()?).ok()?;
            let shown = pixels.div_ceil(step);
            (1..=16384).contains(&shown).then_some(shown as usize)
        };
        let (width, height) = (extent("width")?, extent("height")?);
        if width == 1 && height == 1 {
            return None;
        }
        remaining = remaining.checked_sub(width * height)?;
        let bytes = usize::try_from(header["parts"][i].as_u64()?).ok()?;
        let (png, rest) = images.split_at_checked(bytes)?;
        images = rest;
        parts.push(Part {
            png,
            width,
            height,
            step: step.checked_mul(factor as u32)?,
        });
    }
    if !images.is_empty() {
        return None;
    }
    // Read only the metadata here. Keep one decoder at a time even for
    // packets with large ancillary chunks.
    for part in &parts {
        grayscale(Cursor::new(part.png), part.width, part.height)?;
    }
    Some((header, parts))
}

fn grayscale<R: BufRead + Seek>(source: R, width: usize, height: usize) -> Option<png::Reader<R>> {
    let mut decoder = png::Decoder::new_with_limits(source, png::Limits { bytes: 4 << 20 });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width as usize != width
        || info.height as usize != height
        || info.color_type != png::ColorType::Grayscale
        || info.bit_depth != png::BitDepth::Eight
        || info.interlaced
        || info.animation_control.is_some()
        || info.trns.is_some()
    {
        return None;
    }
    Some(reader)
}

/// Match Live's sampling grid, anchored at the first pixel on each axis.
/// ceil(ceil(width / old_step) / factor) equals ceil(width / new_step).
fn jpeg(
    png: &[u8],
    width: usize,
    height: usize,
    factor: usize,
    mut output: &mut [u8],
) -> Option<usize> {
    let mut source = Cursor::new(png);
    let mut reader = grayscale(&mut source, width, height)?;
    let (columns, rows) = (width.div_ceil(factor), height.div_ceil(factor));
    let mut samples = Vec::with_capacity(columns * rows);
    for y in 0..height {
        let row = reader.next_row().ok()??;
        if y.is_multiple_of(factor) {
            samples.extend(row.data().iter().step_by(factor));
        }
    }
    if reader.next_row().ok()?.is_some() {
        return None;
    }
    reader.finish().ok()?;
    if source.position() != png.len() as u64 {
        return None;
    }
    let length = output.len();
    Encoder::new(&mut output, 80)
        .encode(&samples, columns as u16, rows as u16, ColorType::Luma)
        .ok()?;
    Some(length - output.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_web::packet;
    use serde_json::json;

    fn png(width: u32, height: u32, rgb: bool, offset: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = png::Encoder::new(&mut bytes, width, height);
        writer.set_compression(png::Compression::NoCompression);
        if rgb {
            writer.set_color(png::ColorType::Rgb);
        }
        let mut writer = writer.write_header().unwrap();
        let samples: Vec<_> = (0..width * height * if rgb { 3 } else { 1 })
            .map(|n| (n as u8).wrapping_add(offset))
            .collect();
        writer.write_image_data(&samples).unwrap();
        writer.finish().unwrap();
        bytes
    }

    fn header() -> Value {
        json!({
            "number": 34, "session": "a-b", "generation": "9", "waited_ms": 15.5,
            "state": {"cameras": [
                {"name":"camera1", "width":129, "height":95},
                {"name":"camera2", "width":121, "height":87}
            ]},
            "cameras": [
                {"name":"camera1","image":0,"age_ms":7.5,"step":2,
                    "region":{"x":0,"y":0,"width":129,"height":95}},
                {"name":"camera2","image":1,"age_ms":8,"step":1,
                    "region":{"x":0,"y":0,"width":121,"height":87}}
            ]
        })
    }

    fn original(header: &Value) -> Vec<u8> {
        packet(
            header,
            vec![png(65, 48, false, 11), png(121, 87, false, 143)],
        )
        .unwrap()
        .concat()
    }

    #[test]
    fn both_cameras_keep_their_own_sample_grid_and_metadata() {
        let input = original(&header());
        for factor in [2, 4, 8] {
            let output = overview(&input, factor).unwrap();
            assert!(output.len() < input.len());
            let mut expected = header();
            expected["cameras"][0]["step"] = (factor * 2).into();
            expected["cameras"][1]["step"] = factor.into();
            let files: Vec<_> = [(65_usize, 48_usize, 11_u8), (121, 87, 143)]
                .into_iter()
                .map(|(width, height, offset)| {
                    let w = width.div_ceil(factor);
                    let h = height.div_ceil(factor);
                    let samples: Vec<_> = (0..w * h)
                        .map(|i| {
                            let source = (i / w * width + i % w) * factor;
                            (source as u8).wrapping_add(offset)
                        })
                        .collect();
                    let mut jpeg = Vec::new();
                    Encoder::new(&mut jpeg, 80)
                        .encode(&samples, w as u16, h as u16, ColorType::Luma)
                        .unwrap();
                    jpeg
                })
                .collect();
            expected["parts"] = json!(files.iter().map(Vec::len).collect::<Vec<_>>());
            let (length, rest) = output.split_first_chunk().unwrap();
            let (json, images) = rest.split_at(u32::from_be_bytes(*length) as usize);
            assert_eq!(serde_json::from_slice::<Value>(json).unwrap(), expected);
            assert_eq!(images, files.concat());
            assert!(overview(&output, factor).is_none());
        }
    }

    #[test]
    fn preflight_counts_all_cameras_before_decoding_rows() {
        let mut image = Vec::new();
        let mut encoder = png::Encoder::new(&mut image, 1920, 1080);
        encoder.set_compression(png::Compression::Fast);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&vec![0; 1920 * 1080])
            .unwrap();

        let grid = |count: usize| {
            let cameras: Vec<_> = (0..count)
                .map(|i| {
                    json!({
                        "name":format!("camera{i}"),"image":i,"step":1,
                        "region":{"x":0,"y":0,"width":1920,"height":1080}
                    })
                })
                .collect();
            packet(
                &json!({"number":1,"cameras":cameras}),
                vec![image.clone(); count],
            )
            .unwrap()
            .concat()
        };
        // Two fit just under the limit. The third would exceed it even
        // when the requested JPEGs would be much smaller.
        let pair = grid(2);
        let four = grid(4);
        assert!(four.len() <= crate::stream::MAX_PACKET);
        assert!(preflight(&pair, 8).is_some());
        assert!(preflight(&four, 8).is_none());
        assert!(overview(&four, 8).is_none());
    }

    #[test]
    fn special_views_keep_the_entire_original_packet() {
        for (field, value) in [
            ("/cameras/1/image", json!(0)),
            ("/cameras/1/name", json!("camera1")),
            ("/cameras/1/region/x", json!(1)),
            ("/state/cameras/1/width", json!(122)),
            ("/cameras/1/step", json!(0)),
            ("/cameras/1/step", json!(2)),
        ] {
            let mut h = header();
            *h.pointer_mut(field).unwrap() = value;
            assert!(overview(&original(&h), 2).is_none(), "{field}");
        }
        for field in ["histogram", "compared", "focus"] {
            let mut h = header();
            h["cameras"][1][field] = json!(true);
            assert!(overview(&original(&h), 2).is_none(), "{field}");
        }
        let mut h = header();
        h["viewport"] = json!({"mode":"native"});
        assert!(overview(&original(&h), 2).is_none());
        let mut h = header();
        h["state"]["focus"] = json!({"camera":"camera1"});
        assert!(overview(&original(&h), 2).is_none());
        let rgb = packet(
            &header(),
            vec![png(65, 48, false, 11), png(121, 87, true, 143)],
        )
        .unwrap();
        assert!(preflight(&rgb.concat(), 2).is_none());
        assert!(overview(&rgb.concat(), 2).is_none());
    }

    #[test]
    fn keep_small_or_incomplete_packets_and_refuse_unknown_factors() {
        let mut h = header();
        h.as_object_mut().unwrap().remove("state");
        let mut input = original(&h);
        assert!(overview(&input, 2).is_some());
        for factor in [0, 1, 3, 16] {
            assert!(overview(&input, factor).is_none());
        }
        assert!(overview(&input[..3], 2).is_none());
        assert!(overview(&vec![0; crate::stream::MAX_PACKET + 1], 2).is_none());
        assert!(overview(&input[..input.len() - 1], 2).is_none());
        input.push(0);
        assert!(overview(&input, 2).is_none());
        let tiny = json!({"number":1,"cameras":[{"image":0,"name":"camera1","step":1,
            "region":{"x":0,"y":0,"width":4,"height":4}}]});
        let file = packet(&tiny, vec![png(4, 4, false, 0)]).unwrap();
        assert!(overview(&file.concat(), 2).is_none());
    }
}
