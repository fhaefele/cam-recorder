//! From stored chunks to the samples of one frame.
//!
//! This is deliberately not the code of an HDF5 library: the same code later
//! proves that a recording was written correctly.

use crate::{
    container::{Chunk, Container, Dataset, Element, Filter, Storage, Unreadable, product},
    layout::{MAX_CHUNKS, MAX_IMAGE_BYTES},
};
use cam_recorder_model::PixelFormat;
use flate2::{Decompress, FlushDecompress, Status};
use std::{fmt, ops::Range, sync::Arc};

/// Work for one frame, which can be much more than the frame if it shares its
/// chunks with others.
const MAX_DECODED_BYTES: u64 = 64 << 20;
/// Reading that many takes a second or two. Images of up to a million samples can
/// have one in every chunk.
const MAX_CHUNKS_PER_FRAME: u64 = 1 << 20;
/// Of the compression.
const MAX_LEVEL: u32 = 9;
const CHECKSUM_BYTES: usize = 4;
/// Of images one after the other that are missing.
const MAX_NAMED_RUNS: usize = 16;

/// The samples of one image, row by row from the top left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Samples {
    Eight(Vec<u8>),
    /// 10 or 12 bits, right-aligned.
    Sixteen(Vec<u16>),
}

/// Space for a frame and its chunks, reused by [`crate::Recording::read_image_into`].
/// Keep one per reader thread and drop it after the last frame.
pub struct ImageBuffer {
    pub(crate) samples: Samples,
    wide_bytes: Vec<u8>,
    expected: Vec<u8>,
    chunk: ChunkBuffer,
}

#[derive(Default)]
struct ChunkBuffer {
    data: Vec<u8>,
    scratch: Vec<u8>,
    decoder: Option<Decompress>,
}

impl Default for ImageBuffer {
    fn default() -> Self {
        Self {
            samples: Samples::Eight(Vec::new()),
            wide_bytes: Vec::new(),
            expected: Vec::new(),
            chunk: ChunkBuffer::default(),
        }
    }
}

impl ImageBuffer {
    fn prepare(&mut self, sample_bytes: usize) {
        match (&self.samples, sample_bytes) {
            (Samples::Eight(_), 2) => self.samples = Samples::Sixteen(Vec::new()),
            (Samples::Sixteen(_), 1) => self.samples = Samples::Eight(Vec::new()),
            _ => {}
        }
    }

    fn finish(&mut self, format: PixelFormat) -> Result<(), FrameError> {
        let Samples::Sixteen(samples) = &mut self.samples else {
            return Ok(());
        };
        let pairs = self.wide_bytes.as_chunks().0.iter().copied();
        samples.clear();
        samples.extend(pairs.map(u16::from_le_bytes));
        // Swapped bytes and other mistakes of a writer show here.
        if samples.iter().fold(0, |all, sample| all | sample) > format.max_sample() {
            return Err(FrameError(format!(
                "the image has samples with more than {} bits",
                format.significant_bits()
            )));
        }
        Ok(())
    }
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
///
/// Every listed chunk is in the file with all its filters. What is inside
/// the chunks shows when an image is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Images {
    pub(crate) rows: u64,
    pub(crate) height: u64,
    pub(crate) width: u64,
    pub(crate) sample_bytes: u8,
    /// Rows, height and width of a chunk.
    chunk: [u64; 3],
    filters: Vec<Filter>,
    pub(crate) damaged_index: bool,
    /// By image, then down, then across. `None` has no trustworthy entry.
    chunks: Arc<Vec<Option<Chunk>>>,
    /// Where the blocks of the index of the chunks are.
    index: Arc<Vec<Range<u64>>>,
}

/// The limit and the address claims cover all cameras in one file.
pub(crate) struct ChunkScan {
    left: u64,
    discarded: Vec<u64>,
}

impl ChunkScan {
    pub(crate) fn new() -> Self {
        Self {
            left: MAX_CHUNKS,
            discarded: Vec::new(),
        }
    }

    /// The ordinary overlap check covers every pair of listed chunks.
    /// A rejected entry can lack a size, so check even its starting byte
    /// against those chunks before allowing any camera to show them.
    pub(crate) fn exclude_disputed<'a>(mut self, images: impl Iterator<Item = &'a mut Images>) {
        if self.discarded.is_empty() {
            return;
        }
        self.discarded.sort_unstable();
        for camera in images {
            for entry in Arc::make_mut(&mut camera.chunks) {
                let Some(chunk) = entry else { continue };
                let bytes = chunk.range();
                let next = self
                    .discarded
                    .partition_point(|&address| address < bytes.start);
                if self
                    .discarded
                    .get(next)
                    .is_some_and(|&address| address < bytes.end)
                {
                    *entry = None;
                    camera.damaged_index = true;
                }
            }
        }
    }
}

impl Images {
    pub(crate) fn find(
        container: &Container,
        dataset: &Dataset,
        scan: &mut ChunkScan,
    ) -> Result<Self, Unreadable> {
        let mut images = Self::describe(dataset).map_err(Unreadable)?;
        let listed = container.chunks(dataset, &mut scan.left)?;
        // Each list contributes at most the number of places charged to it.
        scan.discarded.extend(listed.discarded);
        images.damaged_index = listed.damaged;
        images.chunks = Arc::new(listed.chunks);
        images.index = Arc::new(listed.index);
        // Even data that does not get smaller only grows by a few bytes.
        let largest = images.chunk_bytes() + images.chunk_bytes() / 64 + 1024;
        if images.chunks().any(|chunk| {
            let range = chunk.range();
            range.end - range.start > largest
        }) {
            return Err("a stored chunk is much larger than its content".into());
        }
        Ok(images)
    }

    fn chunks(&self) -> impl Iterator<Item = Chunk> {
        self.chunks.iter().copied().flatten()
    }

    // Fletcher32 of a hole is zero, just like the four bytes after it.
    // Even nonzero bytes may belong to a previous use of the disk.
    pub(crate) fn hidden(&self, container: &Container) -> Option<&'static str> {
        let compressed = self
            .filters
            .iter()
            .any(|f| matches!(f, Filter::Deflate { .. }));
        (container.recovering() && !compressed && self.rows > 0).then_some(
            "uncompressed images are hidden because unwritten space in an unfinished file can look like valid samples"
        )
    }

    fn missing_reason(&self, container: &Container) -> Option<&'static str> {
        if self.damaged_index {
            Some("cannot be located in the damaged index")
        } else if container.recovering() {
            Some("cannot be read in full from the saved index and data")
        } else {
            None
        }
    }

    /// Says which images lack at least one chunk.
    pub(crate) fn missing(&self, container: &Container) -> Option<String> {
        let [rows, ..] = self.chunk;
        let layers = self.chunks.chunks(self.chunks_per_layer() as usize);
        let layers = (0..).step_by(rows as usize).zip(layers);
        let missing = layers.filter(|(_, chunks)| chunks.contains(&None));
        name_missing(
            self.missing_reason(container),
            missing.map(|(start, _)| start..(start + rows).min(self.rows)),
        )
    }

    /// A layer is as many images as a chunk is deep.
    fn chunks_per_layer(&self) -> u64 {
        let [_, height, width] = self.chunk;
        self.height.div_ceil(height) * self.width.div_ceil(width)
    }

    /// The images as described in the file, before their chunks are known.
    fn describe(dataset: &Dataset) -> Result<Self, String> {
        let [rows, height, width] = dataset.shape[..] else {
            return Err("expected rank-3 images dataset".into());
        };
        let Element::Unsigned {
            bytes: sample_bytes @ (1 | 2),
        } = dataset.element
        else {
            return Err("unsupported native grayscale pixel dtype".into());
        };
        if height == 0 || width == 0 {
            return Err("the images have no pixels".into());
        }
        let Storage::Chunked { shape, filters, .. } = &dataset.storage else {
            return Err("images that are not stored in chunks are not supported".into());
        };
        let images = Self {
            rows,
            height,
            width,
            sample_bytes,
            chunk: shape[..]
                .try_into()
                .map_err(|_| "the image chunks do not have three dimensions")?,
            filters: filters.clone(),
            damaged_index: false,
            chunks: Arc::default(),
            index: Arc::default(),
        };
        if images.frame_bytes().is_none_or(|b| b > MAX_IMAGE_BYTES) {
            return Err("an image is larger than 32 MiB".into());
        }
        images.check_chunks()?;
        Ok(images)
    }

    pub(crate) fn frame_bytes(&self) -> Option<u64> {
        product(&[self.height, self.width, self.sample_bytes.into()])
    }

    /// Uncompressed. The limits of [`Self::check_chunks`] keep this small.
    pub(crate) fn chunk_bytes(&self) -> u64 {
        self.chunk.iter().product::<u64>() * u64::from(self.sample_bytes)
    }

    fn check_chunks(&self) -> Result<(), String> {
        let [rows, height, width] = self.chunk;
        if height > self.height || width > self.width {
            return Err("the image chunks are larger than an image".into());
        }
        let chunks = product(&[self.height.div_ceil(height), self.width.div_ceil(width)]);
        let decoded = chunks
            .and_then(|chunks| product(&[chunks, rows, height, width, self.sample_bytes.into()]));
        if chunks.is_none_or(|chunks| chunks > MAX_CHUNKS_PER_FRAME)
            || decoded.is_none_or(|bytes| bytes > MAX_DECODED_BYTES)
        {
            return Err("reading one image would take more than 64 MiB or 1048576 chunks".into());
        }
        for (index, filter) in self.filters.iter().enumerate() {
            match filter {
                Filter::Shuffle { element_bytes }
                    if *element_bytes == u32::from(self.sample_bytes) => {}
                Filter::Deflate { level } if level.is_none_or(|level| level <= MAX_LEVEL) => {}
                Filter::Fletcher32 => {}
                Filter::Deflate { .. } => {
                    return Err("the images have an unknown compression level".into());
                }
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
        // Every recorder writes it, and without it damage would not show.
        if !self.filters.contains(&Filter::Fletcher32) {
            return Err("images without checksums are not supported".into());
        }
        Ok(())
    }

    pub(crate) fn check_read(
        &self,
        container: &Container,
        row: u64,
        format: PixelFormat,
    ) -> Result<(), FrameError> {
        if row >= self.rows {
            return Err("there is no such image".into());
        }
        if let Some(problem) = self.hidden(container) {
            return Err(problem.into());
        }
        if format.bytes_per_sample() != usize::from(self.sample_bytes) {
            return Err("the pixel format does not match the stored samples".into());
        }
        Ok(())
    }

    pub(crate) fn read(
        &self,
        container: &Container,
        row: u64,
        format: PixelFormat,
        buffer: &mut ImageBuffer,
    ) -> Result<(), FrameError> {
        let line_bytes = self.width as usize * usize::from(self.sample_bytes);
        buffer.prepare(usize::from(self.sample_bytes));
        let frame = match &mut buffer.samples {
            Samples::Eight(samples) => samples,
            Samples::Sixteen(_) => &mut buffer.wide_bytes,
        };
        frame.resize(self.height as usize * line_bytes, 0);
        self.tiles(container, row, &mut buffer.chunk, |tile, plane| {
            tile.copy_visible(plane, frame, line_bytes);
        })?;
        buffer.finish(format)
    }

    pub(crate) fn matches(
        &self,
        container: &Container,
        row: u64,
        format: PixelFormat,
        buffer: &mut ImageBuffer,
        mut copy: impl FnMut(Range<usize>, &mut [u8]),
    ) -> Result<bool, FrameError> {
        let line = self.width as usize * usize::from(self.sample_bytes);
        // Keep the normal assembly for tiled images and all range and
        // byte-order checks for samples wider than one byte.
        let strips = format == PixelFormat::Mono8 && self.chunk[2] == self.width;
        if !strips {
            self.read(container, row, format, buffer)?;
        }
        let expected = &mut buffer.expected;
        let mut next = 0;
        let mut equal = true;
        let mut compare = |bytes: &[u8]| {
            for part in bytes.chunks(32 * line) {
                let end = next + part.len() / line;
                expected.resize(part.len(), 0);
                copy(next..end, expected);
                // Unlike slice equality on musl, this can be vectorized.
                let pairs = part.iter().zip(expected.iter());
                equal &= pairs.fold(0, |diff, (a, b)| diff | (a ^ b)) == 0;
                next = end;
            }
        };
        if strips {
            // One tile across, in row order. Only the last can have padding.
            self.tiles(container, row, &mut buffer.chunk, |tile, plane| {
                let remaining = self.height as usize - tile.top;
                compare(&plane[..plane.len().min(remaining * line)]);
            })?;
        } else {
            compare(match &buffer.samples {
                Samples::Eight(samples) => samples,
                Samples::Sixteen(_) => &buffer.wide_bytes,
            });
        }
        Ok(equal && next == self.height as usize)
    }

    /// Every declared tile of this image, in order, including edge padding.
    fn tiles(
        &self,
        container: &Container,
        row: u64,
        stored: &mut ChunkBuffer,
        mut visit: impl FnMut(Tile, &[u8]),
    ) -> Result<(), FrameError> {
        let [rows, height, width] = self.chunk;
        let sample_bytes = usize::from(self.sample_bytes);
        let plane_bytes = (height * width) as usize * sample_bytes;
        let (down, across) = (self.height.div_ceil(height), self.width.div_ceil(width));
        let of_image = (row / rows * self.chunks_per_layer()) as usize;
        let mut chunks = self.chunks.iter().skip(of_image);
        for down in 0..down {
            for across in 0..across {
                let chunk = chunks.next().copied().flatten().ok_or_else(|| {
                    FrameError(missing_image(row, self.missing_reason(container)))
                })?;
                container.read_chunk(chunk, &mut stored.data)?;
                let decoded = stored.undo_filters(&self.filters, self.chunk_bytes() as usize)?;
                let tile = Tile {
                    top: (down * height) as usize,
                    left: (across * width) as usize * sample_bytes,
                    line_bytes: width as usize * sample_bytes,
                };
                let plane = &decoded[(row % rows) as usize * plane_bytes..][..plane_bytes];
                visit(tile, plane);
            }
        }
        Ok(())
    }
}

/// The number is not a position, which counts lost frames too.
fn missing_image(row: u64, reason: Option<&str>) -> String {
    if let Some(reason) = reason {
        return format!("stored image {row}, counted from 0, {reason}");
    }
    format!("stored image {row}, counted from 0, or a part of it was never written")
}

/// Names images that are missing, which are in order.
fn name_missing(reason: Option<&str>, images: impl Iterator<Item = Range<u64>>) -> Option<String> {
    let mut runs: Vec<Range<u64>> = Vec::new();
    let mut and_others = "";
    for next in images {
        if let Some(run) = runs.last_mut()
            && run.end == next.start
        {
            run.end = next.end;
        } else if runs.len() < MAX_NAMED_RUNS {
            runs.push(next);
        } else {
            and_others = " and others";
            break;
        }
    }
    if let [Range { start, end }] = runs[..]
        && end - start == 1
    {
        return Some(missing_image(start, reason));
    }
    let names = runs.iter().map(|run| match run.end - 1 {
        last if last == run.start => last.to_string(),
        last => format!("{}-{last}", run.start),
    });
    let names = names.collect::<Vec<_>>().join(", ");
    (!names.is_empty()).then(|| {
        if let Some(reason) = reason {
            return format!("stored images {names}{and_others}, counted from 0, {reason}");
        }
        format!(
            "stored images {names}{and_others}, counted from 0, or parts of them were never written"
        )
    })
}

/// No part of the file can belong to two places, and `others` are used by
/// something else. Then a wrong address in an index shows even if a sound chunk
/// lies there.
pub(crate) fn check_separate<'a>(
    images: impl Iterator<Item = &'a Images> + Clone,
    others: impl Iterator<Item = Range<u64>>,
) -> Result<(), Unreadable> {
    let chunks = images.clone().flat_map(Images::chunks).map(Chunk::range);
    let chunks = separate(chunks).ok_or("two images share a part of the file")?;
    let indexes = images.flat_map(|images| images.index.iter().cloned());
    let indexes = separate(indexes).ok_or("two indexes of images share a part of the file")?;
    if indexes.iter().any(|index| has_part_of(&chunks, index)) {
        return Err("an image shares a part of the file with an index of images".into());
    }
    for other in others {
        if has_part_of(&chunks, &other) {
            return Err("an image shares a part of the file with something else".into());
        }
        if has_part_of(&indexes, &other) {
            return Err("an index of images shares a part of the file with something else".into());
        }
    }
    Ok(())
}

/// The parts in their order, or `None` if two of them overlap.
fn separate(parts: impl Iterator<Item = Range<u64>>) -> Option<Vec<Range<u64>>> {
    let mut parts: Vec<_> = parts.collect();
    parts.sort_unstable_by_key(|part| part.start);
    let is_separate = parts.windows(2).all(|pair| pair[0].end <= pair[1].start);
    is_separate.then_some(parts)
}

/// Whether one of the separate parts overlaps another one.
fn has_part_of(parts: &[Range<u64>], other: &Range<u64>) -> bool {
    let before = parts.partition_point(|part| part.end <= other.start);
    let next = parts.get(before);
    next.is_some_and(|part| part.start < other.end)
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

impl ChunkBuffer {
    /// Undoes the filters from the last to the first.
    fn undo_filters(
        &mut self,
        filters: &[Filter],
        chunk_bytes: usize,
    ) -> Result<&[u8], FrameError> {
        let mut data = &mut self.data;
        let mut scratch = &mut self.scratch;
        for filter in filters.iter().rev() {
            match filter {
                // A checksum of the uncompressed samples may still follow them.
                Filter::Deflate { .. } => {
                    let decoder = self.decoder.get_or_insert_with(|| Decompress::new(true));
                    inflate(decoder, data, chunk_bytes + CHECKSUM_BYTES, scratch)?;
                    // Swap references so the next short read cannot shrink the
                    // inflated buffer and force us to zero it again.
                    std::mem::swap(&mut data, &mut scratch);
                }
                Filter::Shuffle { element_bytes } => {
                    unshuffle(data, *element_bytes as usize, scratch);
                }
                Filter::Fletcher32 => {
                    let Some((samples, stored)) = data.split_last_chunk::<CHECKSUM_BYTES>() else {
                        return Err("the checksum of a chunk is missing".into());
                    };
                    if fletcher32(samples) != u32::from_le_bytes(*stored) {
                        return Err("the checksum of a chunk does not match".into());
                    }
                    data.truncate(data.len() - CHECKSUM_BYTES);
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
}

fn inflate(
    decoder: &mut Decompress,
    compressed: &[u8],
    limit: usize,
    data: &mut Vec<u8>,
) -> Result<(), FrameError> {
    decoder.reset(true);
    // Give the decoder room to finish the stream even for a full chunk.
    // The limit applies even when the previous image had larger chunks.
    data.resize(limit + 1, 0);
    let status = decoder
        .decompress(compressed, data, FlushDecompress::Finish)
        .map_err(|error| FrameError(format!("a chunk cannot be decompressed: {error}")))?;
    let bytes = decoder.total_out() as usize;
    if status != Status::StreamEnd || bytes > limit || decoder.total_in() != compressed.len() as u64
    {
        return Err("a chunk does not have its declared size".into());
    }
    data.truncate(bytes);
    Ok(())
}

/// Shuffled data has the first bytes of all elements, then the second bytes and
/// so on. Bytes that do not fill an element stay at the end.
fn unshuffle(data: &mut Vec<u8>, element_bytes: usize, elements: &mut Vec<u8>) {
    let count = data.len() / element_bytes;
    if element_bytes == 1 || count == 0 {
        return;
    }
    let (planes, rest) = data.split_at(count * element_bytes);
    elements.resize(planes.len(), 0);
    for (byte, plane) in planes.chunks_exact(count).enumerate() {
        for (element, &value) in elements.chunks_exact_mut(element_bytes).zip(plane) {
            element[byte] = value;
        }
    }
    elements.extend_from_slice(rest);
    std::mem::swap(data, elements);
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
    use crate::container::Index;
    use flate2::{Compression, write::ZlibEncoder};
    use proptest::prelude::*;
    use std::io::Write;

    fn decoded(data: Vec<u8>, filters: &[Filter], bytes: usize) -> Result<Vec<u8>, FrameError> {
        let mut chunk = ChunkBuffer {
            data,
            ..ChunkBuffer::default()
        };
        Ok(chunk.undo_filters(filters, bytes)?.to_vec())
    }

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
    fn filters_are_undone_in_reverse() {
        let samples = [1, 2, 3, 4, 5, 6];
        let stored = with_checksum(deflate(&[1, 3, 5, 2, 4, 6]));
        assert_eq!(decoded(stored, &ALL, 6).unwrap(), samples);

        let checksum_first = [Filter::Fletcher32, Filter::Deflate { level: None }];
        let stored = deflate(&with_checksum(samples.into()));
        assert_eq!(decoded(stored, &checksum_first, 6).unwrap(), samples);
    }

    #[test]
    fn damaged_chunks_are_never_shown() {
        let undo = |stored| decoded(stored, &ALL, 6);
        let good = with_checksum(deflate(&[1, 3, 5, 2, 4, 6]));
        for position in 0..good.len() {
            let mut damaged = good.clone();
            damaged[position] ^= 0x10;
            assert!(undo(damaged).is_err(), "byte {position}");
        }
        assert!(undo(vec![1, 2, 3]).is_err(), "shorter than a checksum");
        assert!(undo(with_checksum(deflate(&[1; 5]))).is_err(), "too short");
        assert!(undo(with_checksum(deflate(&[1; 7]))).is_err(), "too long");
        let mut truncated = deflate(&[1; 6]);
        truncated.pop();
        assert!(
            undo(with_checksum(truncated)).is_err(),
            "missing zlib trailer"
        );
        let mut trailing = deflate(&[1; 6]);
        trailing.push(0);
        assert!(
            undo(with_checksum(trailing)).is_err(),
            "more than one stream"
        );
        let unfiltered = with_checksum(vec![1; 7]);
        let checksum = [Filter::Fletcher32];
        assert!(decoded(unfiltered, &checksum, 6).is_err(), "too long");
    }

    #[test]
    fn the_next_chunk_reuses_the_buffers_but_no_previous_samples() {
        let mut chunk = ChunkBuffer::default();
        for n in [500, 3, 0, 7] {
            let samples = vec![n as u8; n];
            chunk.data = with_checksum(deflate(&samples));
            assert_eq!(chunk.undo_filters(&ALL, n).unwrap(), samples);

            chunk.data = with_checksum(vec![0xff; 8]);
            assert!(chunk.undo_filters(&ALL, n).is_err());
        }
    }

    #[test]
    fn a_short_read_preserves_the_inflated_workspace() {
        let mut chunk = ChunkBuffer::default();
        for value in [7, 42] {
            let samples = [value; 4096];
            let stored = with_checksum(deflate(&samples));
            chunk.data.resize(stored.len(), 0);
            chunk.data.copy_from_slice(&stored);
            let decoded = chunk.undo_filters(&ALL[1..], samples.len()).unwrap();
            assert_eq!(decoded, samples);
            assert_eq!(chunk.scratch.len(), samples.len());
            assert!(chunk.data.len() < samples.len());
        }
        // A shorter stream cannot borrow the previous image's tail.
        chunk.data = with_checksum(deflate(&[1; 4095]));
        assert!(chunk.undo_filters(&ALL[1..], 4096).is_err());
    }

    #[test]
    fn a_chunk_cannot_grow_beyond_its_declared_size() {
        let bomb = deflate(&vec![0; 40 << 20]);
        assert!(bomb.len() < 200_000);
        let mut bytes = vec![0; 1024];
        assert!(inflate(&mut Decompress::new(true), &bomb, 100, &mut bytes).is_err());
        assert_eq!(bytes.len(), 101);
    }

    fn dataset(shape: [u64; 3], chunk: [u64; 3], filters: &[Filter]) -> Dataset {
        Dataset {
            element: Element::Unsigned { bytes: 2 },
            shape: shape.into(),
            storage: Storage::Chunked {
                shape: chunk.into(),
                filters: filters.into(),
                index: Index::Nowhere,
            },
        }
    }

    #[test]
    fn missing_images_are_named_once_and_not_without_end() {
        let missing = |rows: &[u64]| name_missing(None, rows.iter().map(|&row| row..row + 1));
        assert_eq!(missing(&[]), None);
        let text = missing(&[0, 2, 3, 4, 6, 7]).unwrap();
        let expected =
            "stored images 0, 2-4, 6-7, counted from 0, or parts of them were never written";
        assert_eq!(text, expected);
        let every_second: Vec<_> = (0..100).map(|index| 2 * index).collect();
        let text = missing(&every_second).unwrap();
        let end = "28, 30 and others, counted from 0, or parts of them were never written";
        assert!(text.ends_with(end), "{text}");
    }

    #[test]
    fn images_that_cost_too_much_or_cannot_be_decoded_are_refused_beforehand() {
        let refused = |shape, chunk, filters: &[Filter]| {
            Images::describe(&dataset(shape, chunk, filters)).is_err()
        };
        assert!(!refused([3, 300, 4], [1, 256, 4], &ALL));
        assert!(!refused([u64::MAX, 4096, 4096], [1, 4096, 4096], &ALL));
        assert!(refused([3, 0, 4], [1, 1, 4], &ALL), "no pixels");
        assert!(refused([3, 4, 4], [1, 5, 4], &ALL), "chunk height");
        assert!(refused([3, 4, 4], [1, 4, 5], &ALL), "chunk width");
        assert!(refused([3, 4097, 4096], [1, 256, 4096], &ALL), "frame size");
        assert!(refused([3, u64::MAX, 4], [1, 256, 4], &ALL), "overflow");
        assert!(
            refused([3, 4096, 4096], [3, 4096, 4096], &ALL),
            "chunk rows"
        );
        assert!(!refused([3, 1024, 1024], [1, 1, 1], &ALL));
        assert!(refused([3, 1024, 1025], [1, 1, 1], &ALL), "too many chunks");
        for filters in [
            vec![Filter::Lzf, Filter::Fletcher32],
            vec![Filter::Other(32001), Filter::Fletcher32],
            vec![Filter::Shuffle { element_bytes: 4 }, Filter::Fletcher32],
            vec![Filter::Shuffle { element_bytes: 0 }, Filter::Fletcher32],
            vec![Filter::Fletcher32, Filter::Fletcher32],
            vec![Filter::Deflate { level: Some(10) }, Filter::Fletcher32],
            vec![],
            ALL[..2].to_vec(),
        ] {
            assert!(refused([3, 4, 4], [1, 4, 4], &filters), "{filters:?}");
        }
    }
}
