use std::{collections::BTreeMap, error::Error, fmt, ops::Range};

use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};

use crate::samples::WORD_BYTES;

/// Slots start on a page, so that each can be protected on its own.
pub(crate) const PAGE_BYTES: usize = 4096;
/// Images start on a cache line, so that threads filling different images of a
/// group do not slow each other down.
const IMAGE_ALIGNMENT: usize = 64;

/// The size and sample format of the images of one camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageShape {
    width: usize,
    height: usize,
    format: PixelFormat,
    bytes: usize,
}

impl ImageShape {
    /// Fails if an image would not fit into the address space.
    pub fn new(region: ReadoutRegion, format: PixelFormat) -> Result<Self, TooLarge> {
        let width = usize::try_from(region.width()).map_err(|_| TooLarge)?;
        let height = usize::try_from(region.height()).map_err(|_| TooLarge)?;
        let bytes = width
            .checked_mul(format.bytes_per_sample())
            .and_then(|row| row.checked_mul(height))
            .ok_or(TooLarge)?;
        Ok(Self {
            width,
            height,
            format,
            bytes,
        })
    }

    pub const fn width(self) -> usize {
        self.width
    }

    pub const fn height(self) -> usize {
        self.height
    }

    pub const fn format(self) -> PixelFormat {
        self.format
    }

    /// Bytes of one row. Rows follow each other without a gap.
    pub const fn row_bytes(self) -> usize {
        self.width * self.format.bytes_per_sample()
    }

    /// Bytes of the whole image.
    pub const fn bytes(self) -> usize {
        self.bytes
    }

    /// How many parts of the image can be copied independently of each other.
    pub const fn parts(self) -> usize {
        self.bytes.div_ceil(self.part_bytes())
    }

    /// The bytes of one part, which begins with a whole word. It is empty from the
    /// number [`Self::parts`] on.
    pub(crate) fn part(self, number: usize) -> Range<usize> {
        let position = |number: usize| number.saturating_mul(self.part_bytes()).min(self.bytes);
        position(number)..position(number.saturating_add(1))
    }

    const fn part_bytes(self) -> usize {
        let least = self.bytes.div_ceil(MAX_PARTS).next_multiple_of(PAGE_BYTES);
        if least > PART_BYTES {
            least
        } else {
            PART_BYTES
        }
    }
}

/// A thread that is held up delays only its part. Smaller ones make the copy of a
/// group no faster.
const PART_BYTES: usize = 1 << 20;
/// The finished parts of an image are the bits of one number.
pub(crate) const MAX_PARTS: usize = u64::BITS as usize;

/// Where the images of one group lie within a slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotLayout {
    images: BTreeMap<CameraName, Placement>,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub shape: ImageShape,
    pub offset: usize,
}

impl SlotLayout {
    /// Fails if one slot would not fit into the address space.
    pub fn new(shapes: &BTreeMap<CameraName, ImageShape>) -> Result<Self, TooLarge> {
        let mut images = BTreeMap::new();
        let mut end = 0_usize;
        for (&camera, &shape) in shapes {
            let offset = end
                .checked_next_multiple_of(IMAGE_ALIGNMENT)
                .ok_or(TooLarge)?;
            end = offset.checked_add(shape.bytes).ok_or(TooLarge)?;
            images.insert(camera, Placement { shape, offset });
        }
        let bytes = end
            .max(1)
            .checked_next_multiple_of(PAGE_BYTES)
            .ok_or(TooLarge)?;
        Ok(Self { images, bytes })
    }

    /// Bytes of one slot, including what alignment adds.
    pub const fn slot_bytes(&self) -> usize {
        self.bytes
    }

    pub fn shapes(&self) -> impl Iterator<Item = (CameraName, ImageShape)> + '_ {
        self.images
            .iter()
            .map(|(&camera, placement)| (camera, placement.shape))
    }

    pub(crate) fn placement(&self, camera: CameraName) -> Option<Placement> {
        self.images.get(&camera).copied()
    }

    /// The bytes of a whole slot within the pool.
    pub(crate) const fn slot_range(&self, slot: u32) -> Range<usize> {
        let start = slot as usize * self.bytes;
        start..start + self.bytes
    }

    /// The bytes of one image within the pool, extended to whole words.
    pub(crate) fn image_range(&self, slot: u32, image: Placement) -> Range<usize> {
        let start = self.slot_range(slot).start + image.offset;
        start..start + image.shape.bytes.next_multiple_of(WORD_BYTES)
    }

    /// Bytes of `slots` slots, if a mapping can be that large.
    pub(crate) fn total_bytes(&self, slots: u32) -> Result<usize, TooLarge> {
        usize::try_from(slots)
            .ok()
            .and_then(|slots| slots.checked_mul(self.bytes))
            .filter(|&bytes| isize::try_from(bytes).is_ok())
            .ok_or(TooLarge)
    }
}

/// The images need more bytes than a process can address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

impl fmt::Display for TooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the images need more memory than a process can address")
    }
}

impl Error for TooLarge {}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(width: u64, height: u64, format: PixelFormat) -> Result<ImageShape, TooLarge> {
        ImageShape::new(ReadoutRegion::new(8, 4, width, height).unwrap(), format)
    }

    #[test]
    fn unequal_images_of_a_group_do_not_overlap() {
        let layout = SlotLayout::new(&BTreeMap::from([
            (
                CameraName::Camera1,
                shape(33, 3, PixelFormat::Mono8).unwrap(),
            ),
            (
                CameraName::Camera2,
                shape(50, 41, PixelFormat::Mono12).unwrap(),
            ),
            (
                CameraName::Camera4,
                shape(7, 5, PixelFormat::Mono10).unwrap(),
            ),
        ]))
        .unwrap();

        let ranges: Vec<_> = layout
            .images
            .iter()
            .map(|(&camera, image)| (camera, image.offset, image.offset + image.shape.bytes()))
            .collect();
        assert_eq!(
            ranges,
            [
                (CameraName::Camera1, 0, 99),
                (CameraName::Camera2, 128, 4228),
                (CameraName::Camera4, 4288, 4358),
            ]
        );
        assert_eq!(layout.slot_bytes(), 8192);
    }

    #[test]
    fn sizes_beyond_the_address_space_are_refused() {
        let largest = i64::MAX as u64;
        assert_eq!(shape(largest, 3, PixelFormat::Mono8), Err(TooLarge));
        assert_eq!(shape(largest, 1, PixelFormat::Mono12).map(drop), Ok(()));

        let one_huge = shape(largest, 1, PixelFormat::Mono12).unwrap();
        let shapes = [CameraName::Camera1, CameraName::Camera2].map(|name| (name, one_huge));
        assert_eq!(SlotLayout::new(&shapes.into()), Err(TooLarge));

        let page = shape(4096, 1, PixelFormat::Mono8).unwrap();
        let layout = SlotLayout::new(&[(CameraName::Camera1, page)].into()).unwrap();
        assert_eq!(layout.total_bytes(3), Ok(3 * 4096));
        let half = shape(1 << 62, 1, PixelFormat::Mono8).unwrap();
        let layout = SlotLayout::new(&[(CameraName::Camera1, half)].into()).unwrap();
        assert_eq!(layout.total_bytes(2), Err(TooLarge));
    }
}
