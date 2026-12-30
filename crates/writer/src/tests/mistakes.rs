//! Recordings that do not say what was captured. The verifier must refuse each
//! of them.

use std::{
    fs,
    os::unix::fs::FileExt as _,
    path::{Path, PathBuf},
    sync::{Arc, atomic::*},
};

use cam_recorder_model::PixelFormat;
use cam_recorder_recording::{CompletionState, Recording};

use super::rig::{Rig, Setup};
use crate::{
    Publication,
    content::Content,
    hdf5::{File, Value},
    probe::{Place, Probe, Production, Step},
    verify::verify,
    write::write,
};

const FILE: &str = "take-000001.incomplete.h5";

/// Stores a segment with a mistake and expects that this is noticed.
fn assert_refused(mut rig: Rig, mistake: impl Probe + 'static, expected: &str) {
    let publication = rig.store_with(Arc::new(mistake));
    let Publication::Failed(failure, _) = publication else {
        panic!("published in spite of the mistake: {publication:?}");
    };
    let text = failure.error;
    assert!(text.contains("recording verification failed: "), "{text}");
    assert!(text.contains(expected), "{text}");
    assert!(text.contains(FILE), "{text}");
    assert_eq!(rig.files().into_iter().collect::<Vec<_>>(), [FILE]);
    let kept = Recording::open(&rig.path(FILE)).unwrap();
    let state = kept.contents().completion_state();
    assert_eq!(state, Some(CompletionState::VerificationFailed));
}

fn open(path: &Path) -> File {
    let file = fs::File::options().read(true).write(true).open(path);
    File::open(&file.unwrap()).unwrap()
}

fn small(format: PixelFormat) -> Rig {
    Rig::new(Setup::with(format))
}

/// All images are black, so a wrong place shows in nothing but itself.
fn black() -> Rig {
    small(PixelFormat::Mono8).with_images(Box::new(|_, _, shape, bytes| {
        bytes.clear();
        bytes.resize(shape.bytes(), 0);
    }))
}

/// Exchanges the two bytes of one sample in the last chunk.
struct SwappedBytes;

impl Probe for SwappedBytes {
    fn samples(&self, place: Place, samples: &mut [u8]) {
        if (place.camera, place.image, place.row) == (1, 4, 256) {
            let sample = samples
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .find(|s| s[0] != s[1]);
            sample.unwrap().reverse();
        }
    }
}

/// Changes one bit of one sample.
struct OneBit;

impl Probe for OneBit {
    fn samples(&self, place: Place, samples: &mut [u8]) {
        if (place.camera, place.image, place.row) == (0, 3, 0) {
            samples[77] ^= 1;
        }
    }
}

/// Changes the places of chunks.
struct Placed<F>(F);

impl<F: Fn(Place) -> Option<Place> + Send + Sync> Probe for Placed<F> {
    fn place(&self, place: Place) -> Option<Place> {
        self.0(place)
    }
}

#[test]
fn swapped_bytes_of_a_single_sample_are_refused() {
    for format in [PixelFormat::Mono10, PixelFormat::Mono12] {
        assert_refused(small(format), SwappedBytes, "image 4 of Camera_3");
    }
}

#[test]
fn a_single_wrong_bit_is_refused() {
    for format in PixelFormat::ALL {
        assert_refused(small(format), OneBit, "image 3 of Camera_1 differs");
    }
}

#[test]
fn a_wrong_last_pixel_in_a_padded_strip_prevents_publication() {
    struct LastPixel;
    impl Probe for LastPixel {
        fn samples(&self, place: Place, samples: &mut [u8]) {
            if (place.camera, place.image, place.row) == (1, 4, 256) {
                // Setup::small has 24 columns and four visible rows in this chunk.
                samples[4 * 24 - 1] ^= 1;
            }
        }
    }
    assert_refused(
        small(PixelFormat::Mono8),
        LastPixel,
        "image 4 of Camera_3 differs",
    );
}

#[test]
fn reversed_frames_are_refused() {
    let reversed = Placed(|place: Place| {
        let image = match place.camera {
            0 => 4 - place.image,
            _ => place.image,
        };
        Some(Place { image, ..place })
    });
    assert_refused(small(PixelFormat::Mono8), reversed, "of Camera_1 differs");
}

/// Stores another image of the same camera.
struct Exchanged;

impl Probe for Exchanged {
    fn source(&self, camera: usize, image: u64) -> u64 {
        if (camera, image) == (1, 3) { 2 } else { image }
    }
}

/// Only the writer takes the wrong image, because the verifier looks for the
/// images on its own.
#[test]
fn a_row_with_the_image_of_another_frame_is_refused() {
    assert_refused(
        small(PixelFormat::Mono8),
        Exchanged,
        "image 3 of Camera_3 differs",
    );
}

#[test]
fn a_skipped_chunk_is_refused_even_if_it_is_black() {
    let missing = Place {
        camera: 1,
        image: 2,
        row: 256,
    };
    let skipped = || Placed(move |place| (place != missing).then_some(place));
    assert_refused(
        small(PixelFormat::Mono12),
        skipped(),
        "/Video/Camera_3/images: stored image 2,",
    );
    assert_refused(
        black(),
        skipped(),
        "/Video/Camera_3/images: stored image 2,",
    );
}

#[test]
fn swapped_cameras_are_refused() {
    let swapped = Placed(|place: Place| {
        Some(Place {
            camera: 1 - place.camera,
            ..place
        })
    });
    assert_refused(small(PixelFormat::Mono8), swapped, "differs");
}

#[test]
fn swapped_chunks_of_an_image_are_refused() {
    let mut setup = Setup::with(PixelFormat::Mono8);
    for camera in &mut setup.cameras {
        camera.2 = 512;
    }
    let swapped = Placed(|place: Place| {
        Some(Place {
            row: 256 - place.row,
            ..place
        })
    });
    assert_refused(Rig::new(setup), swapped, "differs");
}

/// Passes the first verification and damages the file before the second one.
struct DamagedLate {
    path: PathBuf,
    done: Arc<AtomicBool>,
}

impl Probe for DamagedLate {
    fn reached(&self, step: Step) -> std::io::Result<()> {
        if step == Step::MarkedComplete {
            let file = open(&self.path);
            let settings = file.group("/Video/Camera_3/settings").unwrap();
            settings.replace("gamma", Value::Real(1.5)).unwrap();
            drop(settings);
            file.close().unwrap();
            self.done.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[test]
fn damage_after_the_first_verification_is_refused() {
    let rig = small(PixelFormat::Mono8);
    let done = Arc::new(AtomicBool::new(false));
    let damage = DamagedLate {
        path: rig.path(FILE),
        done: Arc::clone(&done),
    };
    assert_refused(rig, damage, "gamma");
    assert!(done.load(Ordering::Relaxed));
}

/// Changes the key behind the last image. The HDF5 library then shows a black
/// image in its place.
struct HiddenImage(PathBuf);

impl Probe for HiddenImage {
    fn reached(&self, step: Step) -> std::io::Result<()> {
        if step == Step::MarkedComplete {
            let mut bytes = fs::read(&self.0)?;
            let mut blocks = bytes.windows(8);
            let node = blocks.position(|block| block == b"TREE\x01\0\x05\0");
            let behind = node.unwrap() + 24 + 5 * 48 + 8;
            assert_eq!(bytes[behind], 5);
            bytes[behind] = 1;
            fs::write(&self.0, bytes)?;
        }
        Ok(())
    }
}

#[test]
fn an_image_that_only_the_hdf5_library_would_miss_is_refused() {
    let rig = Rig::new(Setup::long(3));
    let hidden = HiddenImage(rig.path(FILE));
    assert_refused(rig, hidden, "the index of the chunks is damaged");
}

/// Something in a file that can be changed.
#[derive(Debug)]
enum Target {
    Attribute { group: String, name: String },
    Dataset(String),
}

fn targets(path: &Path) -> Vec<Target> {
    let file = rust_hdf5::H5File::options()
        .no_locking()
        .open(path)
        .unwrap();
    let mut targets = Vec::new();
    let mut pending = vec!["/Video".to_owned()];
    while let Some(path) = pending.pop() {
        let group = file.root_group().group(&path).unwrap();
        let attributes = group.attr_names().unwrap().into_iter();
        targets.extend(attributes.map(|name| Target::Attribute {
            group: path.clone(),
            name,
        }));
        let child = |name| format!("{path}/{name}");
        let datasets = group.dataset_names().unwrap().into_iter().map(child);
        targets.extend(
            datasets
                .filter(|path| !path.ends_with("/images"))
                .map(Target::Dataset),
        );
        pending.extend(group.group_names().unwrap().into_iter().map(child));
    }
    targets
}

impl Target {
    /// Changes the value a little and keeps its type. Returns false if there is
    /// no value.
    fn change(&self, path: &Path) -> bool {
        let reader = rust_hdf5::H5File::options()
            .no_locking()
            .open(path)
            .unwrap();
        match self {
            Self::Attribute { group, name } => {
                let attribute = reader.root_group().group(group).unwrap();
                let attribute = attribute.attr(name).unwrap();
                let raw = attribute.read_raw().unwrap();
                let shape = attribute.shape().unwrap();
                let kind = attribute.datatype().unwrap();
                drop((attribute, reader));
                let file = open(path);
                let group = file.group(group).unwrap();
                let words: Vec<[u8; 8]> = raw.as_chunks().0.to_vec();
                match kind {
                    rust_hdf5::DatatypeMessage::FixedPoint { .. } => {
                        let mut values: Vec<_> =
                            words.into_iter().map(i64::from_le_bytes).collect();
                        *values.last_mut().unwrap() += 1;
                        let value = match shape[..] {
                            [] => Value::Integer(values[0]),
                            _ => Value::Integers(&values),
                        };
                        group.replace(name, value).unwrap();
                    }
                    rust_hdf5::DatatypeMessage::FloatingPoint { .. } => {
                        let bits = u64::from_le_bytes(words[0]) ^ 1;
                        let value = Value::Real(f64::from_bits(bits));
                        group.replace(name, value).unwrap();
                    }
                    rust_hdf5::DatatypeMessage::Enum { .. } => {
                        group.replace(name, Value::Boolean(raw[0] == 0)).unwrap();
                    }
                    _ => {
                        let mut text = String::from_utf8(raw).unwrap().replace('\0', "");
                        text.push('!');
                        group.replace(name, Value::Text(&text)).unwrap();
                    }
                }
                drop(group);
                file.close().unwrap();
                true
            }
            Self::Dataset(name) => {
                let bytes = reader.dataset(name).unwrap().read_raw_bytes().unwrap();
                drop(reader);
                if bytes.is_empty() {
                    return false;
                }
                let file = open(path);
                let start = file.dataset_position(name).unwrap();
                file.close().unwrap();
                let place = start + bytes.len() as u64 - 1;
                let file = fs::File::options().write(true).open(path).unwrap();
                file.write_all_at(&[bytes[bytes.len() - 1] ^ 1], place)
                    .unwrap();
                true
            }
        }
    }
}

/// Changes the last key of the last index of images. Every image can still be found,
/// but not by a reader that insists on a sound index.
struct IndexKey(PathBuf);

impl Probe for IndexKey {
    fn reached(&self, step: Step) -> std::io::Result<()> {
        if step == Step::Written {
            let mut bytes = fs::read(&self.0)?;
            let is_leaf = |part: &[u8]| part == b"TREE\x01\0";
            let node = bytes.windows(6).rposition(is_leaf).unwrap();
            let entries = usize::from(u16::from_le_bytes([bytes[node + 6], bytes[node + 7]]));
            // After the header of the node, each entry has a key and an address.
            let last_key = node + 24 + entries * 48;
            // No chunk starts at such a row.
            bytes[last_key + 16] ^= 1;
            fs::write(&self.0, bytes)?;
        }
        Ok(())
    }
}

/// Under its final name nobody could open it any more.
#[test]
fn a_damaged_index_is_refused_in_a_segment_with_a_loss_too() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = super::contents::damaged(&mut rig);
    let path = reservation.path().with_extension("incomplete.h5");
    let mistake = Arc::new(IndexKey(path.clone()));
    let publication = rig.store_handoff(reservation, handoff, mistake);
    let Publication::Failed(failure, _) = publication else {
        panic!("published in spite of the damage: {publication:?}");
    };
    assert!(
        failure.error.contains("index of the chunks is damaged"),
        "{}",
        failure.error
    );
    // Its images are still there for whoever opens the unfinished file.
    Recording::open(&path).unwrap();
}

/// A segment with a lost frame and a refused request, so that every column of a
/// recording has values.
#[test]
fn every_value_and_every_unknown_object_is_compared() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = super::contents::damaged(&mut rig);
    let name = reservation.path();
    let name = name.file_name().unwrap().to_str().unwrap();
    let content = Content::new(
        &handoff.segment,
        &handoff.provisional_outcome,
        &rig.session,
        name,
    )
    .unwrap();
    let original = rig.path("original");
    fs::write(&original, []).unwrap();
    write(
        &original,
        &content,
        rig.threads,
        &Production,
        &mut (0..0),
        None,
    )
    .unwrap();
    let changed = rig.path("changed");
    let restore = || fs::copy(&original, &changed).map(drop).unwrap();
    let check = || verify(&changed, &content, CompletionState::Incomplete, rig.threads);
    restore();
    check().unwrap();

    let mut count = 0;
    for target in targets(&original) {
        restore();
        if target.change(&changed) {
            assert!(check().is_err(), "{target:?} was changed unnoticed");
            count += 1;
        }
    }
    assert!(count > 150, "only {count} values were changed");

    let change = |path: &str, change: &dyn Fn(&crate::hdf5::Group)| {
        restore();
        let file = open(&changed);
        change(&file.group(path).unwrap());
        file.close().unwrap();
        assert!(check().is_err());
    };
    for group in ["/", "/Video", "/Video/Camera_1/observations"] {
        change(group, &|group| {
            group.set("surplus", Value::Integer(1)).unwrap()
        });
        change(group, &|group| {
            group.write_text("surplus", "text").unwrap();
        });
        change(group, &|group| {
            group.link(".", "surplus").unwrap();
        });
    }
}
