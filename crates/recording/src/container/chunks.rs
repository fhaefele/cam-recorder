//! Finding the chunks of a dataset.

use super::{
    Result, product,
    structure::{SIZES, TreeKind, TreeNode, u32_at},
};
use crate::file::PinnedFile;
use rust_hdf5::format::{
    UNDEF_ADDR,
    chunk_index::fixed_array::{
        FixedArrayDataBlock, FixedArrayFilteredChunkElement, FixedArrayHeader,
        FixedArrayPagedPrefix, decode_filtered_page,
    },
    messages::data_layout::{ChunkIndexType, DataLayoutMessage},
};
use std::num::NonZeroU32;

/// Chunks of all datasets of a file together. 100,000 images of four cameras
/// with 2048 lines have 3.2 million. A list of them needs 64 MiB, whether they
/// were written or not.
pub(crate) const MAX_CHUNKS: u64 = 4 << 20;
/// Children of a node as the HDF5 libraries write it.
const USUAL_CHILDREN: u64 = 64;
/// Larger pages would be read before their size is known to be right.
const MAX_PAGE_BITS: u8 = 16;

const DAMAGED: &str = "the index of the chunks is damaged";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub(super) address: u64,
    /// Never 0, so that a place without a chunk needs no more memory.
    pub(super) bytes: NonZeroU32,
}

impl Chunk {
    /// Fails unless the chunk is inside the file and has all of its filters.
    fn new(file: &PinnedFile, address: u64, bytes: u64, skipped_filters: u32) -> Result<Self> {
        if skipped_filters != 0 {
            return Err("a chunk was stored without all of its filters".into());
        }
        let end = address.checked_add(bytes);
        let is_inside = end.is_some_and(|end| end <= file.bytes());
        let bytes = u32::try_from(bytes).ok().and_then(NonZeroU32::new);
        let bytes = bytes.filter(|_| is_inside).ok_or(DAMAGED)?;
        Ok(Self { address, bytes })
    }

    pub(crate) fn range(self) -> std::ops::Range<u64> {
        self.address..self.address + u64::from(self.bytes.get())
    }
}

/// How a file remembers its chunks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Index {
    /// No chunk was ever written.
    Nowhere,
    Tree(u64),
    /// Of the newest files. Its length is fixed as long as the dataset is.
    Array(u64),
    /// Of the newest files with only one chunk.
    Only {
        address: u64,
        bytes: u64,
    },
    Unsupported,
}

impl Index {
    /// The index and the chunk shape with the bytes of an element at its end.
    pub(super) fn of(layout: DataLayoutMessage) -> Result<(Self, Vec<u64>)> {
        let leaves_some_unfiltered = layout.dont_filter_partial_bound_chunks();
        match layout {
            DataLayoutMessage::ChunkedV3 {
                chunk_dims,
                b_tree_address,
            } => Ok((
                match b_tree_address {
                    UNDEF_ADDR => Self::Nowhere,
                    address => Self::Tree(address),
                },
                chunk_dims,
            )),
            DataLayoutMessage::ChunkedV4 {
                chunk_dims,
                index_type,
                index_address,
                single_chunk_filter,
                ..
            } => Ok((
                match (index_type, single_chunk_filter) {
                    _ if index_address == UNDEF_ADDR => Self::Nowhere,
                    _ if leaves_some_unfiltered => Self::Unsupported,
                    (ChunkIndexType::FixedArray, _) => Self::Array(index_address),
                    (ChunkIndexType::SingleChunk, Some(filter)) if filter.filter_mask == 0 => {
                        Self::Only {
                            address: index_address,
                            bytes: filter.nbytes,
                        }
                    }
                    _ => Self::Unsupported,
                },
                chunk_dims,
            )),
            _ => Err("not stored in chunks".into()),
        }
    }

    /// Lists the chunks in the order of their places, the last dimension
    /// fastest, with `None` where none was ever written. Fails unless every
    /// other place has exactly one chunk to which all filters were applied.
    ///
    /// Files of the Python recorder have no checksum over their index. Without
    /// this, one wrong bit in it shows an image in the place of another one.
    ///
    /// `left` is how many places may still be listed. It goes down even if the
    /// list turns out to be damaged at its end.
    pub(super) fn list(
        &self,
        file: &PinnedFile,
        shape: &[u64],
        chunk: &[u64],
        left: &mut u64,
    ) -> Result<Vec<Option<Chunk>>> {
        let grid = Grid { shape, chunk };
        let total = grid.places().filter(|total| total <= left);
        let total = total.ok_or("the images have too many chunks")?;
        *left -= total;
        let mut chunks = match *self {
            _ if total == 0 => Vec::new(),
            Self::Nowhere => Vec::new(),
            Self::Tree(address) => walk_tree(file, address, &grid)?,
            Self::Array(address) => read_array(file, address, total)?,
            Self::Only { address, bytes } if total == 1 => {
                vec![Some(Chunk::new(file, address, bytes, 0)?)]
            }
            Self::Only { .. } => return Err(DAMAGED.into()),
            Self::Unsupported => return Err("an unusual index of chunks".into()),
        };
        // Whoever fills a place knows that it exists, so this only adds some.
        chunks.resize(total as usize, None);
        Ok(chunks)
    }
}

/// The places that chunks have in a dataset.
struct Grid<'a> {
    shape: &'a [u64],
    chunk: &'a [u64],
}

impl Grid<'_> {
    fn places(&self) -> Option<u64> {
        let extents = self.shape.iter().zip(self.chunk);
        let counts: Vec<_> = extents.map(|(all, one)| all.div_ceil(*one)).collect();
        product(&counts)
    }

    /// The number of the place that starts at these offsets, if there is one.
    /// [`Self::places`] must fit in 64 bits.
    fn place(&self, mut offsets: impl Iterator<Item = u64>) -> Option<u64> {
        let mut place = 0;
        for (all, one) in self.shape.iter().zip(self.chunk) {
            let offset = offsets.next()?;
            if offset >= *all || offset % one != 0 {
                return None;
            }
            place = place * all.div_ceil(*one) + offset / one;
        }
        // The last one is inside of an element.
        (offsets.next() == Some(0)).then_some(place)
    }
}

fn walk_tree(file: &PinnedFile, root: u64, grid: &Grid) -> Result<Vec<Option<Chunk>>> {
    // A key has the stored size, the skipped filters, and an offset for every
    // dimension and one inside the element.
    let key_bytes = 8 * (grid.shape.len() as u64 + 2);
    let usual_bytes = 24 + USUAL_CHILDREN * (key_bytes + 8) + key_bytes;
    let mut chunks = Vec::new();
    let mut pending = vec![(root, None)];
    while let Some((address, level)) = pending.pop() {
        let rest = file.bytes().saturating_sub(address);
        let mut block = file.read(address, usual_bytes.min(rest))?;
        let bytes = TreeNode::bytes(&block, key_bytes)?;
        if bytes > block.len() as u64 {
            block = file.read(address, bytes)?;
        } else {
            block.truncate(bytes as usize);
        }
        let node = TreeNode::decode(block, TreeKind::Chunks, level)?;
        // So every node leads to a chunk, and the number of nodes is limited.
        if node.children == 0 {
            return Err(DAMAGED.into());
        }
        if let Some(below) = node.level.checked_sub(1) {
            for index in (0..node.children).rev() {
                pending.push((node.child(index)?, Some(below)));
            }
            continue;
        }
        for index in 0..node.children {
            let key = node.key(index);
            let offsets = key[8..].as_chunks().0.iter().copied();
            let place = grid.place(offsets.map(u64::from_le_bytes));
            // An entry with a wrong place takes that of another one, which shows
            // here unless that one is missing as well.
            let place = place.filter(|&place| place >= chunks.len() as u64);
            chunks.resize(place.ok_or(DAMAGED)? as usize, None);
            let (bytes, skipped_filters) = (u32_at(key, 0)?, u32_at(key, 4)?);
            let address = node.child(index)?;
            let chunk = Chunk::new(file, address, bytes.into(), skipped_filters)?;
            chunks.push(Some(chunk));
        }
    }
    Ok(chunks)
}

fn read_array(file: &PinnedFile, address: u64, total: u64) -> Result<Vec<Option<Chunk>>> {
    const FILTERED: u8 = 1;
    let header = file.read(address, FixedArrayHeader::disk_size(&SIZES) as u64)?;
    let header = FixedArrayHeader::decode(&header, &SIZES)?;
    // An element is an address, a length and four bytes for skipped filters.
    let length_bytes = usize::from(header.element_size).checked_sub(12);
    let length_bytes = length_bytes.filter(|bytes| (1..=8).contains(bytes));
    let (Some(length_bytes), FILTERED) = (length_bytes, header.client_id) else {
        return Err(DAMAGED.into());
    };
    // A checksum covers this number, so it is not damaged.
    if header.num_elmts > total {
        let problem = "a maxshape larger than the images is not supported in this HDF5 version";
        return Err(problem.into());
    }
    if header.num_elmts != total || header.max_dblk_page_nelmts_bits > MAX_PAGE_BITS {
        return Err(DAMAGED.into());
    }
    let mut chunks = Vec::new();
    if header.data_blk_addr == UNDEF_ADDR {
        return Ok(chunks);
    }
    let element_bytes = u64::from(header.element_size);
    let block = header.data_blk_addr;
    if !header.is_paged() {
        let count = header.num_elmts;
        let bytes = file.read(block, 18 + count * element_bytes)?;
        let block =
            FixedArrayDataBlock::decode_filtered(&bytes, &SIZES, count as usize, length_bytes)?;
        add_all(file, block.filtered_elements, &mut chunks)?;
        return Ok(chunks);
    }
    let pages = header.npages();
    let prefix = file.read(block, 18 + pages.div_ceil(8))?;
    let prefix = FixedArrayPagedPrefix::decode(&prefix, &SIZES, pages)?;
    let mut page_address = block + prefix.prefix_size as u64;
    let mut left = header.num_elmts;
    for page in 0..pages {
        let count = left.min(header.dblk_page_nelmts());
        left -= count;
        let bytes = count * element_bytes + 4;
        let start = page_address;
        page_address += bytes;
        if !prefix.page_initialized(page as usize) {
            chunks.resize(chunks.len() + count as usize, None);
            continue;
        }
        let elements = file.read(start, bytes)?;
        let elements = decode_filtered_page(&elements, &SIZES, count as usize, length_bytes)?;
        add_all(file, elements, &mut chunks)?;
    }
    Ok(chunks)
}

fn add_all(
    file: &PinnedFile,
    elements: Vec<FixedArrayFilteredChunkElement>,
    chunks: &mut Vec<Option<Chunk>>,
) -> Result<()> {
    for element in elements {
        let (address, bytes) = (element.address, element.chunk_size);
        chunks.push(match (address, bytes, element.filter_mask) {
            (UNDEF_ADDR, 0, 0) => None,
            (_, _, skipped) => Some(Chunk::new(file, address, bytes, skipped)?),
        });
    }
    Ok(())
}
