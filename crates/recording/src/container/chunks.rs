//! Finding the chunks of a dataset.

use super::{
    Result, Unreadable, product,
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

/// Chunks of all datasets of a file together. 100,000 images of four cameras
/// with 2048 lines have 3.2 million. A list of them needs 64 MiB.
pub(crate) const MAX_CHUNKS: u64 = 4 << 20;
/// Children of a node as the HDF5 libraries write it.
const USUAL_CHILDREN: u64 = 64;
/// Larger pages would be read before their size is known to be right.
const MAX_PAGE_BITS: u8 = 16;

const DAMAGED: &str = "the index of the chunks is damaged";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub(super) address: u64,
    pub(super) bytes: u32,
}

impl Chunk {
    pub(crate) fn range(self) -> std::ops::Range<u64> {
        self.address..self.address + u64::from(self.bytes)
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
    Only(Chunk),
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
                        Self::Only(Chunk {
                            address: index_address,
                            bytes: filter.nbytes.try_into().map_err(|_| DAMAGED)?,
                        })
                    }
                    _ => Self::Unsupported,
                },
                chunk_dims,
            )),
            _ => Err("not stored in chunks".into()),
        }
    }

    /// Lists the chunks in the order of their places, the last dimension
    /// fastest. Fails unless every place has exactly one chunk to which all
    /// filters were applied.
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
    ) -> Result<Vec<Chunk>> {
        let grid = shape.iter().zip(chunk);
        let grid: Vec<_> = grid.map(|(all, one)| all.div_ceil(*one)).collect();
        let total = product(&grid).filter(|total| total <= left);
        let total = total.ok_or("the images have too many chunks")?;
        *left -= total;
        let mut places = Places {
            total,
            shape,
            chunk,
            next: vec![0; shape.len()],
            file_bytes: file.bytes(),
            chunks: Vec::new(),
        };
        match *self {
            _ if places.total == 0 => {}
            Self::Nowhere => {}
            Self::Tree(address) => walk_tree(file, address, &mut places)?,
            Self::Array(address) => read_array(file, address, &mut places)?,
            Self::Only(Chunk { address, bytes }) => places.add(address, bytes.into(), 0)?,
            Self::Unsupported => return Err("an unusual index of chunks".into()),
        }
        if (places.chunks.len() as u64) < places.total {
            return Err(places.missing());
        }
        Ok(places.chunks)
    }
}

/// The places of the chunks, which are filled one after the other.
struct Places<'a> {
    shape: &'a [u64],
    chunk: &'a [u64],
    total: u64,
    file_bytes: u64,
    /// Where the next chunk starts in the dataset.
    next: Vec<u64>,
    chunks: Vec<Chunk>,
}

impl Places<'_> {
    fn advance(&mut self) {
        let extents = self.shape.iter().zip(self.chunk);
        for (offset, (all, one)) in self.next.iter_mut().zip(extents).rev() {
            *offset = offset.saturating_add(*one);
            if *offset < *all {
                return;
            }
            *offset = 0;
        }
    }

    fn missing(&self) -> Unreadable {
        let row = self.next.first().copied().unwrap_or(0);
        Unreadable(format!("image {row} or a part of it was never written"))
    }

    fn add_all(&mut self, elements: Vec<FixedArrayFilteredChunkElement>) -> Result<()> {
        for element in elements {
            if element.address == UNDEF_ADDR {
                return Err(self.missing());
            }
            self.add(element.address, element.chunk_size, element.filter_mask)?;
        }
        Ok(())
    }

    fn add(&mut self, address: u64, bytes: u64, skipped_filters: u32) -> Result<()> {
        if skipped_filters != 0 {
            return Err("a chunk was stored without all of its filters".into());
        }
        let is_inside = address
            .checked_add(bytes)
            .is_some_and(|end| end <= self.file_bytes);
        let bytes = u32::try_from(bytes).ok().filter(|&bytes| bytes > 0);
        match bytes {
            Some(bytes) if is_inside && (self.chunks.len() as u64) < self.total => {
                self.chunks.push(Chunk { address, bytes });
                self.advance();
                Ok(())
            }
            _ => Err(DAMAGED.into()),
        }
    }
}

fn walk_tree(file: &PinnedFile, root: u64, places: &mut Places) -> Result<()> {
    // A key has the stored size, the skipped filters, and an offset for every
    // dimension and one inside the element.
    let key_bytes = 8 * (places.shape.len() as u64 + 2);
    let usual_bytes = 24 + USUAL_CHILDREN * (key_bytes + 8) + key_bytes;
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
            let stored = key[8..]
                .as_chunks()
                .0
                .iter()
                .copied()
                .map(u64::from_le_bytes);
            match stored.cmp(places.next.iter().copied().chain([0])) {
                std::cmp::Ordering::Equal => {}
                std::cmp::Ordering::Greater => return Err(places.missing()),
                std::cmp::Ordering::Less => return Err(DAMAGED.into()),
            }
            places.add(node.child(index)?, u32_at(key, 0)?.into(), u32_at(key, 4)?)?;
        }
    }
    Ok(())
}

fn read_array(file: &PinnedFile, address: u64, places: &mut Places) -> Result<()> {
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
    if header.num_elmts > places.total {
        let problem = "a maxshape larger than the images is not supported in this HDF5 version";
        return Err(problem.into());
    }
    if header.num_elmts != places.total || header.max_dblk_page_nelmts_bits > MAX_PAGE_BITS {
        return Err(DAMAGED.into());
    }
    if header.data_blk_addr == UNDEF_ADDR {
        return Ok(());
    }
    let element_bytes = u64::from(header.element_size);
    let block = header.data_blk_addr;
    if !header.is_paged() {
        let count = header.num_elmts;
        let bytes = file.read(block, 18 + count * element_bytes)?;
        let block =
            FixedArrayDataBlock::decode_filtered(&bytes, &SIZES, count as usize, length_bytes)?;
        return places.add_all(block.filtered_elements);
    }
    let pages = header.npages();
    let prefix = file.read(block, 18 + pages.div_ceil(8))?;
    let prefix = FixedArrayPagedPrefix::decode(&prefix, &SIZES, pages)?;
    let mut page_address = block + prefix.prefix_size as u64;
    let mut left = header.num_elmts;
    for page in 0..pages {
        if !prefix.page_initialized(page as usize) {
            return Err(places.missing());
        }
        let count = left.min(header.dblk_page_nelmts());
        left -= count;
        let bytes = count * element_bytes + 4;
        let elements = file.read(page_address, bytes)?;
        page_address += bytes;
        places.add_all(decode_filtered_page(
            &elements,
            &SIZES,
            count as usize,
            length_bytes,
        )?)?;
    }
    Ok(())
}
