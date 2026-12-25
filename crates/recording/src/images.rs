//! From stored chunks to the samples of one frame.
//!
//! This is deliberately not the code of an HDF5 library: the same code later
//! proves that a recording was written correctly.

use crate::container::{
    ByteOrder, Container, Dataset, Element, Filter, Storage, Unreadable, product,
};
use flate2::bufread::ZlibDecoder;
use std::{fmt, io::Read};

pub(crate) const MAX_FRAME_BYTES: u64 = 32 << 20;
/// Work for one frame, which can be much more than the frame if it shares its
/// chunks with others.
const MAX_DECODED_BYTES: u64 = 64 << 20;
const MAX_CHUNKS_PER_FRAME: u64 = 4096;
const CHECKSUM_BYTES: usize = 4;

/// The samples of one image, row by row from the top left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Samples {
    Eight(Vec<u8>),
    /// 10 or 12 bits, right-aligned.
    Sixteen(Vec<u16>),
}

/// Why an image cannot be shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameError(pub(crate) String);

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FrameError {}

impl From<Unreadable> for FrameError {
    fn from(error: Unreadable) -> Self {
        Self(error.0)
    }
}

impl From<&str> for FrameError {
    fn from(problem: &str) -> Self {
        Self(problem.into())
    }
}

/// Images that can be read one at a time within fixed limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Images {
    dataset: Dataset,
    pub(crate) rows: u64,
    pub(crate) height: u64,
    pub(crate) width: u64,
    pub(crate) sample_bytes: u8,
    order: ByteOrder,
    /// Rows, height and width of a chunk.
    chunk: [u64; 3],
    filters: Vec<Filter>,
}

impl Images {
    pub(crate) fn new(dataset: &Dataset) -> Result<Self, String> {
        let [rows, height, width] = dataset.shape[..] else {
            return Err("expected rank-3 images dataset".into());
        };
        let Element::Unsigned {
            bytes: sample_bytes @ (1 | 2),
            order,
        } = dataset.element
        else {
            return Err("unsupported native grayscale pixel dtype".into());
        };
        if height == 0 || width == 0 {
            return Err("the images have no pixels".into());
        }
        let Storage::Chunked { shape, filters } = &dataset.storage else {
            // The library reads a block that was never written as zeros, which
            // would look like black images. The recorder always writes chunks.
            return Err("images that are not stored in chunks are not supported".into());
        };
        let images = Self {
            dataset: dataset.clone(),
            rows,
            height,
            width,
            sample_bytes,
            order,
            chunk: shape[..]
                .try_into()
                .map_err(|_| "the image chunks do not have three dimensions")?,
            filters: filters.clone(),
        };
        if images.frame_bytes().is_none_or(|b| b > MAX_FRAME_BYTES) {
            return Err("an image is larger than 32 MiB".into());
        }
        images.check_chunks()?;
        Ok(images)
    }

    pub(crate) fn frame_bytes(&self) -> Option<u64> {
        product(&[self.height, self.width, self.sample_bytes.into()])
    }

    fn check_chunks(&self) -> Result<(), String> {
        let [rows, height, width] = self.chunk;
        let chunks = product(&[self.height.div_ceil(height), self.width.div_ceil(width)]);
        let decoded = chunks
            .and_then(|chunks| product(&[chunks, rows, height, width, self.sample_bytes.into()]));
        if chunks.is_none_or(|chunks| chunks > MAX_CHUNKS_PER_FRAME)
            || decoded.is_none_or(|bytes| bytes > MAX_DECODED_BYTES)
        {
            return Err("reading one image would take more than 64 MiB or 4096 chunks".into());
        }
        for (index, filter) in self.filters.iter().enumerate() {
            match filter {
                Filter::Shuffle { element_bytes }
                    if *element_bytes == u32::from(self.sample_bytes) => {}
                Filter::Deflate { .. } | Filter::Fletcher32 => {}
                Filter::Shuffle { .. } => {
                    return Err("the images are shuffled with another sample size".into());
                }
                Filter::Lzf => return Err("images with LZF compression are not supported".into()),
                Filter::Other(id) => return Err(format!("unknown image filter {id}")),
            }
            let kind = std::mem::discriminant(filter);
            if self.filters[..index]
                .iter()
                .any(|f| std::mem::discriminant(f) == kind)
            {
                return Err("the images use the same filter twice".into());
            }
        }
        Ok(())
    }

    /// Reads one image and nothing of the others except what shares its chunks.
    pub(crate) fn read(&self, container: &Container, row: u64) -> Result<Samples, FrameError> {
        if row >= self.rows {
            return Err("there is no such image".into());
        }
        let [rows, height, width] = self.chunk;
        let sample_bytes = usize::from(self.sample_bytes);
        let line_bytes = self.width as usize * sample_bytes;
        let plane_bytes = (height * width) as usize * sample_bytes;
        let chunk_bytes = rows as usize * plane_bytes;
        let mut frame = vec![0; self.height as usize * line_bytes];
        for down in 0..self.height.div_ceil(height) {
            for across in 0..self.width.div_ceil(width) {
                let place = [row / rows, down, across];
                let (stored, skipped) = container.read_chunk(&self.dataset, &place)?;
                let chunk = undo_filters(stored, &self.filters, skipped, chunk_bytes)?;
                let tile = Tile {
                    top: (down * height) as usize,
                    left: (across * width) as usize * sample_bytes,
                    line_bytes: width as usize * sample_bytes,
                };
                let plane = &chunk[(row % rows) as usize * plane_bytes..][..plane_bytes];
                tile.copy_visible(plane, &mut frame, line_bytes);
            }
        }
        Ok(if sample_bytes == 1 {
            Samples::Eight(frame)
        } else {
            let join = match self.order {
                ByteOrder::Little => u16::from_le_bytes,
                ByteOrder::Big => u16::from_be_bytes,
            };
            Samples::Sixteen(frame.as_chunks().0.iter().map(|&pair| join(pair)).collect())
        })
    }
}

/// Where a chunk lies in the image. Distances along a line are in bytes.
struct Tile {
    top: usize,
    left: usize,
    line_bytes: usize,
}

impl Tile {
    /// Chunks at the lower and right edge reach over the image.
    fn copy_visible(&self, plane: &[u8], frame: &mut [u8], frame_line_bytes: usize) {
        let visible = self.line_bytes.min(frame_line_bytes - self.left);
        let lines = frame.chunks_exact_mut(frame_line_bytes).skip(self.top);
        for (line, stored) in lines.zip(plane.chunks_exact(self.line_bytes)) {
            line[self.left..][..visible].copy_from_slice(&stored[..visible]);
        }
    }
}

/// Undoes the filters from the last to the first. Bit `i` of `skipped` is set if
/// filter `i` was not applied to this chunk.
fn undo_filters(
    mut data: Vec<u8>,
    filters: &[Filter],
    skipped: u32,
    chunk_bytes: usize,
) -> Result<Vec<u8>, FrameError> {
    for (index, filter) in filters.iter().enumerate().rev() {
        if skipped.checked_shr(index as u32).unwrap_or(0) & 1 == 1 {
            continue;
        }
        data = match filter {
            // A checksum of the uncompressed samples may still follow them.
            Filter::Deflate { .. } => inflate(&data, chunk_bytes + CHECKSUM_BYTES)?,
            Filter::Shuffle { element_bytes } => unshuffle(&data, *element_bytes as usize),
            Filter::Fletcher32 => {
                let Some((samples, stored)) = data.split_last_chunk::<CHECKSUM_BYTES>() else {
                    return Err("the checksum of a chunk is missing".into());
                };
                if fletcher32(samples) != u32::from_le_bytes(*stored) {
                    return Err("the checksum of a chunk does not match".into());
                }
                data.truncate(data.len() - CHECKSUM_BYTES);
                data
            }
            Filter::Lzf | Filter::Other(_) => return Err("unknown image filter".into()),
        };
    }
    if data.len() == chunk_bytes {
        Ok(data)
    } else {
        Err("a chunk does not have its declared size".into())
    }
}

fn inflate(compressed: &[u8], limit: usize) -> Result<Vec<u8>, FrameError> {
    let mut decoder = ZlibDecoder::new(compressed);
    let mut data = Vec::new();
    // One byte more than allowed tells a full chunk from one that is too long.
    let read = decoder
        .by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut data);
    if let Err(error) = read {
        return Err(FrameError(format!(
            "a chunk cannot be decompressed: {error}"
        )));
    }
    if data.len() > limit || !decoder.into_inner().is_empty() {
        return Err("a chunk does not have its declared size".into());
    }
    Ok(data)
}

/// Shuffled data has the first bytes of all elements, then the second bytes and
/// so on. Bytes that do not fill an element stay at the end.
fn unshuffle(data: &[u8], element_bytes: usize) -> Vec<u8> {
    let count = data.len() / element_bytes;
    if element_bytes == 1 || count == 0 {
        return data.to_vec();
    }
    let (planes, rest) = data.split_at(count * element_bytes);
    let mut elements = vec![0; planes.len()];
    for (byte, plane) in planes.chunks_exact(count).enumerate() {
        for (element, &value) in elements.chunks_exact_mut(element_bytes).zip(plane) {
            element[byte] = value;
        }
    }
    elements.extend_from_slice(rest);
    elements
}

/// The checksum of the HDF5 filter: 16-bit big-endian words, an odd last byte
/// counts as the high half of a word, and sums are folded so that only empty or
/// all-zero data has a zero.
fn fletcher32(data: &[u8]) -> u32 {
    let (words, rest) = data.as_chunks();
    let last = rest.first().map(|&byte| [byte, 0]);
    let (mut low, mut high) = (0_u32, 0_u32);
    // 360 additions of the largest word cannot overflow `high`.
    for block in words.chunks(360) {
        for &word in block {
            low += u32::from(u16::from_be_bytes(word));
            high += low;
        }
        (low, high) = (fold(low), fold(high));
    }
    if let Some(word) = last {
        low += u32::from(u16::from_be_bytes(word));
        high += low;
    }
    let (low, high) = (fold(fold(low)), fold(fold(high)));
    high << 16 | low
}

fn fold(sum: u32) -> u32 {
    (sum & 0xffff) + (sum >> 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use proptest::prelude::*;
    use std::io::Write;

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(4));
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn with_checksum(mut data: Vec<u8>) -> Vec<u8> {
        let sum = fletcher32(&data);
        data.extend(sum.to_le_bytes());
        data
    }

    const ALL: [Filter; 3] = [
        Filter::Shuffle { element_bytes: 2 },
        Filter::Deflate { level: Some(4) },
        Filter::Fletcher32,
    ];

    #[test]
    fn checksums_match_values_computed_by_hand() {
        assert_eq!(fletcher32(&[]), 0);
        assert_eq!(fletcher32(&[0, 0, 0]), 0);
        assert_eq!(fletcher32(&[0, 1, 0, 2]), 0x0004_0003);
        assert_eq!(fletcher32(&[1]), 0x0100_0100);
        assert_eq!(fletcher32(&[0xff, 0xff]), 0xffff_ffff);
    }

    proptest! {
        #[test]
        fn checksums_are_sums_modulo_65535(data in prop::collection::vec(any::<u8>(), 0..5000)) {
            let (mut low, mut high) = (0_u64, 0_u64);
            for word in data.chunks(2) {
                low += u64::from(word[0]) << 8 | u64::from(*word.get(1).unwrap_or(&0));
                high += low;
            }
            let sum = fletcher32(&data);
            prop_assert_eq!(u64::from(sum & 0xffff) % 65535, low % 65535);
            prop_assert_eq!(u64::from(sum >> 16) % 65535, high % 65535);
            prop_assert_eq!(sum & 0xffff == 0, low == 0);
        }
    }

    #[test]
    fn filters_are_undone_in_reverse_unless_they_were_skipped() {
        let samples = [1, 2, 3, 4, 5, 6];
        let shuffled = [1, 3, 5, 2, 4, 6];
        let undo = |stored, skipped| undo_filters(stored, &ALL, skipped, samples.len());

        assert_eq!(undo(with_checksum(deflate(&shuffled)), 0).unwrap(), samples);
        assert_eq!(
            undo(with_checksum(shuffled.into()), 0b010).unwrap(),
            samples
        );
        assert_eq!(
            undo(with_checksum(deflate(&samples)), 0b001).unwrap(),
            samples
        );
        assert_eq!(undo(samples.into(), 0b111).unwrap(), samples);

        let checksum_first = [Filter::Fletcher32, Filter::Deflate { level: None }];
        let stored = deflate(&with_checksum(samples.into()));
        assert_eq!(
            undo_filters(stored, &checksum_first, 0, 6).unwrap(),
            samples
        );
    }

    #[test]
    fn damaged_chunks_are_never_shown() {
        let undo = |stored, skipped| undo_filters(stored, &ALL, skipped, 6);
        let good = with_checksum(deflate(&[1, 3, 5, 2, 4, 6]));
        for position in 0..good.len() {
            let mut damaged = good.clone();
            damaged[position] ^= 0x10;
            assert!(undo(damaged, 0).is_err(), "byte {position}");
        }
        assert!(undo(vec![1, 2, 3], 0).is_err(), "shorter than a checksum");
        assert!(
            undo(with_checksum(deflate(&[1; 5])), 0).is_err(),
            "too short"
        );
        assert!(
            undo(with_checksum(deflate(&[1; 7])), 0).is_err(),
            "too long"
        );
        let mut trailing = deflate(&[1; 6]);
        trailing.push(0);
        assert!(
            undo(with_checksum(trailing), 0).is_err(),
            "more than one stream"
        );
        assert!(undo(vec![1; 7], 0b111).is_err(), "unfiltered and too long");
    }

    #[test]
    fn a_chunk_cannot_grow_beyond_its_declared_size() {
        let bomb = deflate(&vec![0; 40 << 20]);
        assert!(bomb.len() < 200_000);
        assert!(inflate(&bomb, 100).is_err());
    }

    fn dataset(shape: [u64; 3], chunk: [u64; 3], filters: &[Filter]) -> Dataset {
        Dataset {
            path: "/images".into(),
            element: Element::Unsigned {
                bytes: 2,
                order: ByteOrder::Little,
            },
            shape: shape.into(),
            storage: Storage::Chunked {
                shape: chunk.into(),
                filters: filters.into(),
            },
        }
    }

    #[test]
    fn images_that_cost_too_much_or_cannot_be_decoded_are_refused_beforehand() {
        let refused = |shape, chunk, filters: &[Filter]| {
            Images::new(&dataset(shape, chunk, filters)).is_err()
        };
        assert!(!refused([3, 300, 4], [1, 256, 4], &ALL));
        assert!(!refused([u64::MAX, 4096, 4096], [1, 4096, 4096], &ALL));
        assert!(refused([3, 0, 4], [1, 1, 4], &ALL), "no pixels");
        assert!(refused([3, 4097, 4096], [1, 256, 4096], &ALL), "frame size");
        assert!(refused([3, u64::MAX, 4], [1, 256, 4], &ALL), "overflow");
        assert!(
            refused([3, 4096, 4096], [3, 4096, 4096], &ALL),
            "chunk rows"
        );
        assert!(refused([3, 100, 100], [1, 1, 1], &ALL), "too many chunks");
        for filters in [
            vec![Filter::Lzf],
            vec![Filter::Other(32001)],
            vec![Filter::Shuffle { element_bytes: 4 }],
            vec![Filter::Shuffle { element_bytes: 0 }],
            vec![Filter::Fletcher32, Filter::Fletcher32],
        ] {
            assert!(refused([3, 4, 4], [1, 4, 4], &filters), "{filters:?}");
        }
    }
}
