//! Finding the chunks of a dataset.

use super::{
    Allocated, Result, product,
    structure::{SIZES, TreeKind, TreeNode, USUAL_CHILDREN, u16_at, u32_at},
};
use rust_hdf5::format::{
    UNDEF_ADDR,
    chunk_index::fixed_array::{
        FixedArrayDataBlock, FixedArrayFilteredChunkElement, FixedArrayHeader,
        FixedArrayPagedPrefix, decode_filtered_page,
    },
    messages::data_layout::{ChunkIndexType, DataLayoutMessage},
};
use std::{num::NonZeroU32, ops::Range};

/// Larger pages would be read before their size is known to be right.
const MAX_PAGE_BITS: u8 = 16;

pub(crate) const DAMAGED: &str = "the index of the chunks is damaged";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub(super) address: u64,
    /// Never 0, so that a place without a chunk needs no more memory.
    pub(super) bytes: NonZeroU32,
}

impl Chunk {
    /// A cut can leave a sound entry whose data ends past the real EOF.
    /// Keep its place empty in every kind of index.
    fn locate(
        file: &Allocated,
        address: u64,
        bytes: u64,
        skipped_filters: u32,
    ) -> Result<Option<Self>> {
        if skipped_filters != 0 {
            return Err("a chunk was stored without all of its filters".into());
        }
        if file.cut_short(address, bytes) {
            return Ok(None);
        }
        file.part(address, bytes).map_err(|_| DAMAGED)?;
        let bytes = u32::try_from(bytes).ok().and_then(NonZeroU32::new);
        let bytes = bytes.ok_or(DAMAGED)?;
        Ok(Some(Self { address, bytes }))
    }

    fn from_leaf(file: &Allocated, node: &TreeNode, index: usize) -> Result<Option<Self>> {
        let key = node.key(index).ok_or(DAMAGED)?;
        let (bytes, skipped) = (u32_at(key, 0)?, u32_at(key, 4)?);
        Self::locate(file, node.child(index)?, bytes.into(), skipped)
    }

    pub(crate) fn range(self) -> Range<u64> {
        self.address..self.address + u64::from(self.bytes.get())
    }
}

/// The chunks of a dataset in the order of their places, and their index.
#[derive(Debug, Default)]
pub(crate) struct Listed {
    /// `None` has no trustworthy entry.
    pub(crate) chunks: Vec<Option<Chunk>>,
    /// Where the blocks of the index are.
    pub(crate) index: Vec<Range<u64>>,
    pub(crate) damaged: bool,
    /// Addresses still claimed by rejected entries, including those
    /// whose size did not survive. At most one per place in this grid.
    pub(crate) discarded: Vec<u64>,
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
    /// fastest. Only in a temporary file can an unreadable tree entry
    /// leave a hole instead of invalidating the entire list.
    ///
    /// `node_children` is the space for children that every node of a tree has,
    /// if the file says it. `left` is how many places may still be listed. It goes
    /// down even if the list turns out to be damaged at its end.
    pub(super) fn list(
        &self,
        file: &Allocated,
        node_children: Option<u64>,
        shape: &[u64],
        chunk: &[u64],
        left: &mut u64,
        recover: bool,
    ) -> Result<Listed> {
        let grid = Grid { shape, chunk };
        let total = grid.places().filter(|total| total <= left);
        let total = total.ok_or("the images have too many chunks")?;
        *left -= total;
        let mut listed = match *self {
            _ if total == 0 => Listed::default(),
            Self::Nowhere => Listed::default(),
            Self::Tree(address) => walk_tree(file, address, node_children, &grid, total, recover)?,
            Self::Array(address) => read_array(file, address, total)?,
            Self::Only { address, bytes } if total == 1 => Listed {
                chunks: vec![Chunk::locate(file, address, bytes, 0)?],
                ..Listed::default()
            },
            Self::Only { .. } => return Err(DAMAGED.into()),
            Self::Unsupported => return Err("an unusual index of chunks".into()),
        };
        // Whoever fills a place knows that it exists, so this only adds some.
        listed.chunks.resize(total as usize, None);
        Ok(listed)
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

    /// Number of chunk positions strictly below a tree boundary. Unlike a
    /// chunk's own key, the boundary need not be a position on the grid.
    fn before(&self, boundary: &[u64], total: u64) -> u64 {
        let mut offsets = boundary.iter();
        let mut below = 0;
        let mut stride = total;
        for (all, one) in self.shape.iter().zip(self.chunk) {
            let Some(&offset) = offsets.next() else {
                return below;
            };
            let count = all.div_ceil(*one);
            // The tree is only walked for a nonempty grid. Every smaller
            // coordinate contributes all combinations of later coordinates.
            stride /= count;
            below += offset.div_ceil(*one).min(count) * stride;
            if offset >= *all || offset % one != 0 {
                return below;
            }
        }
        // A nonzero byte offset follows the chunk at these coordinates.
        below + u64::from(offsets.next().is_some_and(|&byte| byte > 0))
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

/// A parent can already point at a node that has not reached disk. Keep
/// walking its siblings, but never infer a chunk position from a neighbour.
fn walk_tree(
    file: &Allocated,
    root: u64,
    node_children: Option<u64>,
    grid: &Grid,
    total: u64,
    recover: bool,
) -> Result<Listed> {
    let mut listed = Listed::default();
    let mut tree = Tree {
        file,
        key_bytes: 8 * (grid.shape.len() as u64 + 2),
        node_children,
        // At most two nodes per place. Charge even invalid nodes and all
        // their entries before following pointers or allocating for keys.
        nodes_left: 2 * total,
        entries_left: 3 * total,
    };
    let everything = Vec::new()..vec![u64::MAX];
    let mut pending = vec![(root, None, everything)];
    while let Some((address, level, within)) = pending.pop() {
        let node = tree.read(address, level, &mut listed.index, recover);
        let Some(node) = listed.accept(node, recover)? else {
            continue;
        };
        let mut keys = listed.keys(&node, address, grid.chunk, recover)?;
        let children = node.children;
        if let Some(below) = node.level.checked_sub(1) {
            // Bound the stack even for a deep tree of very wide nodes.
            if pending.len() + children > 1 << 16 {
                return Err(DAMAGED.into());
            }
            for index in (0..children).rev() {
                // Only the immediate separator bounds this child. A
                // surviving key beyond a gap would widen its range.
                let next = keys.get(index + 1);
                if !keys[index].usable || next.is_some_and(|key| !key.usable) {
                    continue;
                }
                let start = keys[index].position.clone().max(within.start.clone());
                // Without a closing key the parent still bounds the subtree.
                let end = next
                    .map_or(&within.end, |key| (&key.position).min(&within.end))
                    .clone();
                if start >= end {
                    listed.accept::<()>(Err(DAMAGED.into()), recover)?;
                    continue;
                }
                if let Some(child) = listed.accept(node.child(index), recover)? {
                    pending.push((child, Some(below), start..end));
                }
            }
            continue;
        }
        if recover {
            // Even a misaligned closing key can narrow the range. It
            // never supplies a chunk position or extends the parent.
            let end = keys
                .get(children)
                .map_or(&within.end, |key| (&key.position).min(&within.end));
            let bounds = grid.before(&within.start, total)..grid.before(end, total);
            exclude_crowded(&mut keys[..children], grid, bounds);
        }
        for (index, key) in keys[..children].iter().enumerate() {
            let offsets = &key.position;
            let place = grid.place(offsets.iter().copied()).filter(|&place| {
                key.usable && within.contains(offsets) && place >= listed.chunks.len() as u64
            });
            if let Some(place) = listed.accept(place.ok_or_else(|| DAMAGED.into()), recover)?
                && let Some(chunk) = listed.accept(Chunk::from_leaf(file, &node, index), recover)?
            {
                listed.chunks.resize(place as usize, None);
                listed.chunks.push(chunk);
                if chunk.is_some() {
                    continue;
                }
            }
            // Every rejected entry can still dispute another image's
            // address, regardless of which validation failed.
            if let Ok(at) = node.child(index)
                && at != 0
            {
                if listed.discarded.len() as u64 >= total {
                    return Err(DAMAGED.into());
                }
                listed.discarded.push(at);
            }
        }
    }
    Ok(listed)
}

/// Keep the physical slots even when their addresses cannot be used.
/// A surviving position can contradict another key without locating a chunk.
struct Key {
    /// Empty only when no position survived.
    position: Vec<u64>,
    usable: bool,
}

impl Listed {
    fn keys(
        &mut self,
        node: &TreeNode,
        address: u64,
        chunk: &[u64],
        recover: bool,
    ) -> Result<Vec<Key>> {
        let bound = node
            .key(node.children)
            .filter(|key| !recover || key.iter().any(|&byte| byte != 0));
        let present = |slot| {
            if slot == node.children {
                return bound.is_some();
            }
            // Zero is the file header, never a child. Only leaves
            // give the stored size of a chunk.
            slot < node.complete_entries()
                && node.child(slot).is_ok_and(|at| at != 0)
                && (node.level != 0 || node.key(slot).is_some_and(|key| !key.starts_with(&[0; 4])))
        };
        let mut keys = Vec::with_capacity(node.children + 1);
        for slot in 0..node.children {
            // On either side of a gap a sector can end inside an entry.
            // Even a partial address may point at a valid but unrelated image.
            let usable = !recover
                || present(slot)
                    && !(node.crosses_sector(address, slot)
                        && (!present(slot + 1) || slot > 0 && !present(slot - 1)));
            let position = match node.key(slot) {
                // A zero-filled gap has no key. A surviving size, even
                // without an address, still supports a claim on the origin.
                Some(key) if !usable && slot != 0 && key.iter().all(|&b| b == 0) => Vec::new(),
                Some(key) => offsets(key),
                None if recover => Vec::new(),
                None => return Err(DAMAGED.into()),
            };
            keys.push(Key { position, usable });
        }
        if let Some(key) = self.accept(bound.ok_or_else(|| DAMAGED.into()), recover)? {
            keys.push(Key {
                position: offsets(key),
                usable: true,
            });
        }
        for key in &mut keys {
            key.usable &= key
                .position
                .iter()
                .zip(chunk)
                .all(|(at, one)| at % one == 0);
        }
        if keys.iter().any(|key| !key.usable)
            || !keys.is_sorted_by(|one, next| one.position < next.position)
        {
            if !recover {
                return Err(DAMAGED.into());
            }
            self.damaged = true;
            exclude_conflicts(&mut keys);
        }
        Ok(keys)
    }

    fn accept<T>(&mut self, result: Result<T>, recover: bool) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(_) if recover => {
                self.damaged = true;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

/// HDF5 compares a position with keys on both sides. A usable key must
/// exceed every earlier one and precede every later one, including the
/// final bound. In particular neither of two equal keys wins.
fn exclude_conflicts(keys: &mut [Key]) {
    let mut largest: Option<&Vec<u64>> = None;
    for key in keys.iter_mut().filter(|key| !key.position.is_empty()) {
        key.usable &= largest.is_none_or(|earlier| earlier < &key.position);
        largest = largest.max(Some(&key.position));
    }
    let mut smallest: Option<&Vec<u64>> = None;
    for key in keys.iter_mut().rev().filter(|key| !key.position.is_empty()) {
        key.usable &= smallest.is_none_or(|later| later > &key.position);
        smallest = Some(smallest.map_or(&key.position, |later| later.min(&key.position)));
    }
}

/// A gap needs at least one distinct place for each missing slot. For
/// positions p and q in slots i and j, q - p must be at least j - i.
/// Thus place minus slot cannot decrease, even in a sparse leaf.
fn exclude_crowded(keys: &mut [Key], grid: &Grid, bounds: Range<u64>) {
    let minimum = i128::from(bounds.start);
    let maximum = i128::from(bounds.end) - keys.len() as i128;
    let margin = |index: usize, key: &Key| {
        let place = grid.place(key.position.iter().copied())?;
        let value = i128::from(place) - index as i128;
        // An impossible position has already counted against duplicates
        // and out-of-order keys. It cannot constrain the remaining space.
        (minimum..=maximum).contains(&value).then_some(value)
    };
    let mut lower = minimum;
    for (index, key) in keys.iter_mut().enumerate() {
        let Some(value) = margin(index, key) else {
            key.usable = false;
            continue;
        };
        key.usable &= value >= lower;
        lower = lower.max(value);
    }
    let mut upper = maximum;
    for (index, key) in keys.iter_mut().enumerate().rev() {
        if let Some(value) = margin(index, key) {
            key.usable &= value <= upper;
            upper = upper.min(value);
        }
    }
}

struct Tree<'a> {
    file: &'a Allocated,
    key_bytes: u64,
    node_children: Option<u64>,
    nodes_left: u64,
    entries_left: u64,
}

impl Tree<'_> {
    fn read(
        &mut self,
        address: u64,
        level: Option<u8>,
        index: &mut Vec<Range<u64>>,
        recover: bool,
    ) -> Result<TreeNode> {
        self.nodes_left = self.nodes_left.checked_sub(1).ok_or(DAMAGED)?;
        let bytes_for = |children| 24 + children * (self.key_bytes + 8) + self.key_bytes;
        let rest = self.file.end().saturating_sub(address);
        let reserved = self.node_children.map_or(0, bytes_for);
        let mut block = self
            .file
            .read(address, bytes_for(USUAL_CHILDREN).min(rest))?;
        let children = u64::from(u16_at(&block, 6)?);
        let bytes = bytes_for(children);
        // Unused space in a node is often zero and can look like an image.
        index.push(address..address + bytes.max(reserved).min(rest));
        self.entries_left = self.entries_left.checked_sub(children).ok_or(DAMAGED)?;
        let bytes = if recover { bytes.min(rest) } else { bytes };
        if bytes > block.len() as u64 {
            block = self.file.read(address, bytes)?;
        } else {
            block.truncate(bytes as usize);
        }
        let node = TreeNode::decode(block, TreeKind::Chunks, level, self.key_bytes as usize)?;
        if node.children == 0 {
            return Err(DAMAGED.into());
        }
        Ok(node)
    }
}

/// The place in a key, which can be compared with others.
fn offsets(key: &[u8]) -> Vec<u64> {
    let offsets = key[8..].as_chunks().0.iter().copied();
    offsets.map(u64::from_le_bytes).collect()
}

fn read_array(file: &Allocated, address: u64, total: u64) -> Result<Listed> {
    const FILTERED: u8 = 1;
    let header_bytes = FixedArrayHeader::disk_size(&SIZES) as u64;
    let of_header = file.part(address, header_bytes)?;
    let header = file.read(address, header_bytes)?;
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
        let index = vec![of_header];
        return Ok(Listed {
            chunks,
            index,
            ..Listed::default()
        });
    }
    let element_bytes = u64::from(header.element_size);
    let block = header.data_blk_addr;
    if !header.is_paged() {
        let count = header.num_elmts;
        let bytes = file.read(block, 18 + count * element_bytes)?;
        let index = vec![of_header, block..block + bytes.len() as u64];
        let block =
            FixedArrayDataBlock::decode_filtered(&bytes, &SIZES, count as usize, length_bytes)?;
        add_all(file, block.filtered_elements, &mut chunks)?;
        return Ok(Listed {
            chunks,
            index,
            ..Listed::default()
        });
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
    let index = vec![of_header, block..page_address];
    Ok(Listed {
        chunks,
        index,
        ..Listed::default()
    })
}

fn add_all(
    file: &Allocated,
    elements: Vec<FixedArrayFilteredChunkElement>,
    chunks: &mut Vec<Option<Chunk>>,
) -> Result<()> {
    for element in elements {
        let (address, bytes) = (element.address, element.chunk_size);
        chunks.push(match (address, bytes, element.filter_mask) {
            (UNDEF_ADDR, 0, 0) => None,
            (_, _, skipped) => Chunk::locate(file, address, bytes, skipped)?,
        });
    }
    Ok(())
}
