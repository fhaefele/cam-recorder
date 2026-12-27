//! The blocks that connect the objects of an HDF5 file.
//!
//! Two generations exist. Files of the Python recorder have symbol tables and
//! headers of version 1, and no checksums over them. Newer files have link
//! messages and headers of version 2.

use super::{Allocated, Result, Unreadable};
use crate::budget::MetadataUse;
use rust_hdf5::{
    DatatypeMessage, Filter,
    format::{
        BlockReader, FormatContext, FormatError, FormatResult, UNDEF_ADDR,
        checksum::checksum_metadata,
        dense_attr::read_dense_attributes,
        dense_link::read_dense_links,
        local_heap::{LocalHeapHeader, local_heap_get_bytes},
        messages::{
            self, attr_info::AttributeInfoMessage, attribute::AttributeMessage,
            continuation::ContinuationMessage, data_layout::DataLayoutMessage,
            dataspace::DataspaceMessage, filter::FilterPipeline, link::LinkMessage,
            link::LinkTarget, link_info::LinkInfoMessage,
        },
        superblock::{SuperblockV0V1, SuperblockV2V3, SymbolTableCache, detect_superblock_version},
        symbol_table::SymbolTableNode,
    },
};
use std::{collections::HashSet, ops::Range};

/// Every recorder writes addresses and lengths of eight bytes.
pub(super) const SIZES: FormatContext = FormatContext {
    sizeof_addr: 8,
    sizeof_size: 8,
};
/// Children of a node in an index of chunks, unless the file has another number.
pub(super) const USUAL_CHILDREN: u64 = 64;
/// Enough for most headers, so that they take one read.
const HEADER_PROBE_BYTES: u64 = 512;
const MAX_NAME_BYTES: usize = 255;
const CUT: &str = "a block of the HDF5 structure is cut off";

/// Reads blocks after it has charged them to the budget.
pub(super) struct Reader<'a> {
    pub(super) file: Allocated,
    pub(super) used: &'a mut MetadataUse,
    pub(super) group_blocks: Option<GroupBlocks>,
    /// How many children each node in the indexes of chunks has space for, if the
    /// header of the file says it.
    pub(super) chunk_node_children: Option<u64>,
    /// Where the blocks of the objects are that were read, except for those that
    /// the library asked for. They have checksums.
    pub(super) blocks: Vec<Range<u64>>,
}

/// The sizes of the blocks in the indexes of groups, which the file declares
/// for all groups together. What is not used of a block is zero.
#[derive(Clone, Copy)]
pub(super) struct GroupBlocks {
    tree_node: u64,
    leaf: u64,
}

/// Who wrote an object, and so what its header can contain.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Recorder,
    Anybody,
}

/// A member of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Link {
    Object(u64),
    /// A path in this or another file.
    Elsewhere,
}

impl Link {
    pub(super) fn address(self) -> Result<u64> {
        match self {
            Self::Object(address) => Ok(address),
            Self::Elsewhere => Err("soft and external HDF5 links are not supported".into()),
        }
    }
}

/// Everything else in the header of an object depends on its kind. An attribute
/// with another number would otherwise be gone without a trace.
const IN_EVERY_HEADER: [u16; 6] = [
    messages::MSG_NULL,
    messages::MSG_ATTRIBUTE,
    messages::MSG_ATTR_INFO,
    messages::MSG_MOD_TIME,
    messages::MSG_OBJ_HEADER_CONTINUATION,
    messages::MSG_OBJ_REF_COUNT,
];

/// The names stay known if a value cannot be read.
pub(super) type Attributes = Result<Vec<(String, Result<AttributeMessage>)>>;

pub(super) struct Object {
    pub(super) attributes: Attributes,
    pub(super) content: Content,
}

/// What the index of a group says.
pub(super) struct Members {
    pub(super) links: Vec<(String, Link)>,
    /// Something follows the last entry in a block of the index, such as members
    /// that a smaller number of entries hides. Old versions of HDF5 also leave
    /// remains there.
    pub(super) has_more: bool,
}

pub(super) enum Content {
    Group(Members),
    Dataset(Box<DatasetParts>),
    Neither,
}

pub(super) struct DatasetParts {
    pub(super) space: DataspaceMessage,
    pub(super) datatype: DatatypeMessage,
    pub(super) layout: DataLayoutMessage,
    pub(super) filters: Vec<Filter>,
}

/// One entry in the header of an object.
struct Message {
    kind: u16,
    flags: u8,
    body: Vec<u8>,
}

impl Message {
    /// Files can keep a body that several objects share in another place.
    fn body(&self) -> Result<&[u8]> {
        if self.flags & messages::MSG_FLAG_SHARED == 0 {
            Ok(&self.body)
        } else {
            Err("shared HDF5 types and messages are not supported".into())
        }
    }
}

impl BlockReader for Reader<'_> {
    fn read_block(&mut self, offset: u64, length: u64) -> FormatResult<Vec<u8>> {
        self.up_to(offset, length)
            .map_err(|error| FormatError::InvalidData(error.0))
    }
}

impl<'a> Reader<'a> {
    pub(super) fn new(file: Allocated, used: &'a mut MetadataUse) -> Self {
        Self {
            file,
            used,
            group_blocks: None,
            chunk_node_children: None,
            blocks: Vec::new(),
        }
    }

    fn read(&mut self, address: u64, bytes: u64) -> Result<Vec<u8>> {
        self.used.reserve(bytes)?;
        Ok(self.file.read(address, bytes)?)
    }

    fn exactly(&mut self, address: u64, bytes: u64) -> Result<Vec<u8>> {
        self.blocks.push(self.file.part(address, bytes)?);
        self.read(address, bytes)
    }

    /// Reads less at the end of the file.
    fn up_to(&mut self, address: u64, bytes: u64) -> Result<Vec<u8>> {
        let rest = self.file.end().saturating_sub(address);
        self.read(address, bytes.min(rest))
    }

    /// Reads a block whose length shows at its start.
    fn block(
        &mut self,
        address: u64,
        probe_bytes: u64,
        length: impl Fn(&[u8]) -> Result<u64>,
    ) -> Result<Vec<u8>> {
        let mut block = self.up_to(address, probe_bytes)?;
        let length = length(&block)?;
        if length > block.len() as u64 {
            return self.exactly(address, length);
        }
        self.blocks.push(self.file.part(address, length)?);
        block.truncate(length as usize);
        Ok(block)
    }

    /// The address of the root group. Looks at the header of the file, which the
    /// indexes of all groups depend on and which says where the file ends.
    pub(super) fn root(&mut self, recover: bool) -> Result<u64> {
        let block = self.up_to(0, 128)?;
        let (bytes, sizes, base, end, root) = match detect_superblock_version(&block)? {
            0 | 1 => {
                let block = SuperblockV0V1::decode(&block)?;
                let [node, leaf] = [block.btree_internal_k, block.sym_leaf_k].map(u64::from);
                self.group_blocks = Some(GroupBlocks {
                    tree_node: 24 + 2 * node * 16 + 8,
                    leaf: 8 + 2 * leaf * 40,
                });
                let children = block.indexed_storage_k.map(|half| 2 * u64::from(half));
                self.chunk_node_children = Some(children.unwrap_or(USUAL_CHILDREN));
                (
                    96,
                    [block.sizeof_offsets, block.sizeof_lengths],
                    block.base_address,
                    block.end_of_file_address,
                    block.root_symbol_table_entry.obj_header_addr,
                )
            }
            _ => {
                let block = SuperblockV2V3::decode(&block)?;
                // Otherwise the extension can have another number.
                if block.superblock_extension_address == UNDEF_ADDR {
                    self.chunk_node_children = Some(USUAL_CHILDREN);
                }
                (
                    48,
                    [block.sizeof_offsets, block.sizeof_lengths],
                    block.base_address,
                    block.end_of_file_address,
                    block.root_group_object_header_address,
                )
            }
        };
        if sizes != [8, 8] || base != 0 {
            return Err("an unusual form of HDF5".into());
        }
        self.file = self.file.clone().until(end, recover)?;
        self.blocks.push(self.file.part(0, bytes)?);
        Ok(root)
    }

    pub(super) fn object(&mut self, address: u64, origin: Origin) -> Result<Object> {
        let messages = self.header(address)?;
        Ok(Object {
            attributes: self.attributes(&messages),
            content: self.content(&messages, origin)?,
        })
    }

    fn content(&mut self, messages: &[Message], origin: Origin) -> Result<Content> {
        let find = |kind| messages.iter().find(|message| message.kind == kind);
        let only = |kinds: &[u16]| {
            let is_known = |message: &Message| {
                IN_EVERY_HEADER.contains(&message.kind) || kinds.contains(&message.kind)
            };
            if origin == Origin::Anybody || messages.iter().all(is_known) {
                Ok(())
            } else {
                Err("an unusual entry in the header of an object")
            }
        };
        if let Some(table) = find(messages::MSG_SYMBOL_TABLE) {
            only(&[messages::MSG_SYMBOL_TABLE])?;
            let body = table.body()?;
            return Ok(Content::Group(
                self.symbol_table(u64_at(body, 0)?, u64_at(body, 8)?)?,
            ));
        }
        if let Some(info) = find(messages::MSG_LINK_INFO) {
            only(&[
                messages::MSG_LINK_INFO,
                messages::MSG_LINK,
                messages::MSG_GROUP_INFO,
            ])?;
            let (info, _) = LinkInfoMessage::decode(info.body()?, &SIZES)?;
            let mut links = Vec::new();
            for message in messages {
                if message.kind == messages::MSG_LINK {
                    links.push(link(LinkMessage::decode(message.body()?, &SIZES)?.0)?);
                }
            }
            for message in read_dense_links(&info, &SIZES, self)?.whole()? {
                links.push(link(message)?);
            }
            return Ok(Content::Group(Members {
                links,
                has_more: false,
            }));
        }
        let (Some(space), Some(datatype), Some(layout)) = (
            find(messages::MSG_DATASPACE),
            find(messages::MSG_DATATYPE),
            find(messages::MSG_DATA_LAYOUT),
        ) else {
            return Ok(Content::Neither);
        };
        if find(messages::MSG_EXTERNAL_FILE_LIST).is_some() {
            return Err("external and virtual HDF5 datasets are not supported".into());
        }
        only(&[
            messages::MSG_DATASPACE,
            messages::MSG_DATATYPE,
            messages::MSG_FILL_VALUE_OLD,
            messages::MSG_FILL_VALUE,
            messages::MSG_DATA_LAYOUT,
            messages::MSG_FILTER_PIPELINE,
        ])?;
        let filters = match find(messages::MSG_FILTER_PIPELINE) {
            Some(filters) => FilterPipeline::decode(filters.body()?)?.0.filters,
            None => Vec::new(),
        };
        Ok(Content::Dataset(Box::new(DatasetParts {
            space: DataspaceMessage::decode(space.body()?, &SIZES)?.0,
            datatype: DatatypeMessage::decode(datatype.body()?, &SIZES)?.0,
            layout: DataLayoutMessage::decode(layout.body()?, &SIZES)?.0,
            filters,
        })))
    }

    fn attributes(&mut self, messages: &[Message]) -> Attributes {
        // In memory they need much more than the few bytes that they can have.
        const ENTRY_BYTES: u64 = size_of::<(String, Result<AttributeMessage>)>() as u64;
        let mut attributes = Vec::new();
        for message in messages {
            match message.kind {
                messages::MSG_ATTRIBUTE => {
                    let body = message.body()?;
                    self.used.reserve_parsed(ENTRY_BYTES)?;
                    let decoded = AttributeMessage::decode(body, &SIZES);
                    let name = match &decoded {
                        Ok((value, _)) => value.name.clone(),
                        Err(_) => attribute_name(body)?,
                    };
                    let value = match decoded {
                        // More than a gap can be the next attribute.
                        Ok((_, used)) if body.len() >= used + 8 => {
                            Err("unexplained bytes after the value".into())
                        }
                        Ok((value, _)) => Ok(value),
                        Err(error) => Err(error.into()),
                    };
                    attributes.push((name, value));
                }
                messages::MSG_ATTR_INFO => {
                    let (info, _) = AttributeInfoMessage::decode(message.body()?, &SIZES)?;
                    for entry in read_dense_attributes(&info, &SIZES, self)? {
                        self.used.reserve_parsed(ENTRY_BYTES)?;
                        let value = entry.decoded().map_err(Unreadable::from).cloned();
                        attributes.push((entry.name().to_owned(), value));
                    }
                }
                _ => {}
            }
        }
        Ok(attributes)
    }

    /// All messages of an object, which can lie in several blocks.
    fn header(&mut self, address: u64) -> Result<Vec<Message>> {
        let mut messages = Vec::new();
        let start = self.block(address, HEADER_PROBE_BYTES, header_bytes)?;
        let version = if start.starts_with(b"OHDR") { 2 } else { 1 };
        let mut form = Form::Aligned;
        if version == 2 {
            form = Form::Packed {
                has_order: start[5] & 4 != 0,
            };
            let body = checked(&start)?;
            form.messages(&body[packed_prefix(&start)?.0..], &mut messages)?;
        } else {
            form.messages(&start[16..], &mut messages)?;
        }
        let mut blocks = HashSet::from([address]);
        let mut looked_at = 0;
        while let Some(message) = messages.get(looked_at) {
            looked_at += 1;
            if message.kind != messages::MSG_OBJ_HEADER_CONTINUATION {
                continue;
            }
            let (next, _) = ContinuationMessage::decode(message.body()?, &SIZES)?;
            if !blocks.insert(next.offset) {
                return Err("the header of an object contains itself".into());
            }
            let block = self.exactly(next.offset, next.length)?;
            if version == 2 {
                let body = checked(&block)?;
                let body = body.strip_prefix(b"OCHK").ok_or(CUT)?;
                form.messages(body, &mut messages)?;
            } else {
                form.messages(&block, &mut messages)?;
            }
        }
        // A damaged size can hide the messages that follow.
        if version == 1 && messages.len() != usize::from(u16_at(&start, 2)?) {
            return Err("the header of an object has another number of messages".into());
        }
        Ok(messages)
    }

    /// Reads the used part of a block in the index of a group. `size` is that of
    /// the whole block, if it is known.
    fn index_block(
        &mut self,
        address: u64,
        size: Option<u64>,
        used: impl Fn(&[u8]) -> Result<u64>,
        has_more: &mut bool,
    ) -> Result<Vec<u8>> {
        let Some(size) = size else {
            return self.block(address, 24, used);
        };
        let mut block = self.exactly(address, size)?;
        let used = used(&block)? as usize;
        let rest = block.get(used..).ok_or(CUT)?;
        *has_more |= rest.iter().any(|&byte| byte != 0);
        block.truncate(used);
        Ok(block)
    }

    fn symbol_table(&mut self, tree: u64, heap: u64) -> Result<Members> {
        let heap = LocalHeapHeader::decode(&self.exactly(heap, 32)?, 8, 8)?;
        let names = self.exactly(heap.data_addr, heap.data_size)?;
        let mut links = Vec::new();
        let mut has_more = false;
        let mut pending = vec![(tree, None)];
        while let Some((address, level)) = pending.pop() {
            let size = self.group_blocks.map(|blocks| blocks.tree_node);
            let used = |start: &[u8]| TreeNode::bytes(start, 8);
            let block = self.index_block(address, size, used, &mut has_more)?;
            let node = TreeNode::decode(block, TreeKind::Group, level, 8)?;
            if let Some(below) = node.level.checked_sub(1) {
                for index in (0..node.children).rev() {
                    pending.push((node.child(index)?, Some(below)));
                }
                continue;
            }
            for index in 0..node.children {
                let child = node.child(index)?;
                let size = self.group_blocks.map(|blocks| blocks.leaf);
                let used = |start: &[u8]| Ok(8 + 40 * u64::from(u16_at(start, 6)?));
                let block = self.index_block(child, size, used, &mut has_more)?;
                for entry in SymbolTableNode::decode(&block, 8, 8, u16::MAX)?.entries {
                    let name = local_heap_get_bytes(&names, entry.name_offset)?;
                    let link = match entry.cache {
                        SymbolTableCache::SoftLink { .. } => Link::Elsewhere,
                        _ => Link::Object(entry.obj_header_addr),
                    };
                    let name = object_name(name)?;
                    // Nothing else shows damage to a name in these files.
                    if links.last().is_some_and(|(before, _)| *before >= name) {
                        return Err("the members of an HDF5 group are not in order".into());
                    }
                    links.push((name, link));
                    if links.len() > super::MAX_MEMBERS {
                        return Err("the HDF5 structure is too large for a recording".into());
                    }
                }
            }
        }
        Ok(Members { links, has_more })
    }
}

fn link(message: LinkMessage) -> Result<(String, Link)> {
    let link = match message.target {
        LinkTarget::Hard { address } => Link::Object(address),
        _ => Link::Elsewhere,
    };
    Ok((object_name(message.name.as_bytes())?, link))
}

/// Many members can share one long name in the heap, so that copies of it need
/// much more memory than the file.
fn object_name(name: &[u8]) -> Result<String> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err("the name of an HDF5 object is empty or too long".into());
    }
    let name = std::str::from_utf8(name).map_err(|_| "the name of an HDF5 object is not UTF-8")?;
    Ok(name.to_owned())
}

/// The name of an attribute whose value cannot be decoded.
fn attribute_name(body: &[u8]) -> Result<String> {
    let start = if body.first() == Some(&3) { 9 } else { 8 };
    let bytes = usize::from(u16_at(body, 2)?);
    let name = body.get(start..start + bytes).ok_or(CUT)?;
    let name = name.split(|&byte| byte == 0).next().unwrap_or_default();
    Ok(String::from_utf8_lossy(name).into_owned())
}

/// The length of the first block of a header, by its first bytes.
fn header_bytes(start: &[u8]) -> Result<u64> {
    if start.starts_with(b"OHDR") {
        let (prefix, messages) = packed_prefix(start)?;
        let bytes = messages.checked_add(prefix as u64 + 4);
        return bytes.ok_or(CUT.into());
    }
    if start.first() != Some(&1) {
        return Err("an unknown kind of HDF5 object".into());
    }
    Ok(16 + u64::from(u32_at(start, 8)?))
}

/// The length of what comes before the messages of version 2, and that of the
/// messages.
fn packed_prefix(start: &[u8]) -> Result<(usize, u64)> {
    let (Some(2), Some(&flags)) = (start.get(4), start.get(5)) else {
        return Err("an unknown kind of HDF5 object".into());
    };
    let times = if flags & 0x20 == 0 { 0 } else { 16 };
    let thresholds = if flags & 0x10 == 0 { 0 } else { 4 };
    let at = 6 + times + thresholds;
    let width = 1 << (flags & 3);
    let mut length = [0; 8];
    let stored = start.get(at..at + width).ok_or(CUT)?;
    length[..width].copy_from_slice(stored);
    Ok((at + width, u64::from_le_bytes(length)))
}

/// A block without the checksum at its end.
fn checked(block: &[u8]) -> Result<&[u8]> {
    let (body, checksum) = block.split_last_chunk().ok_or(CUT)?;
    if checksum_metadata(body) == u32::from_le_bytes(*checksum) {
        Ok(body)
    } else {
        Err("the checksum of an HDF5 object does not match".into())
    }
}

/// How messages follow each other.
enum Form {
    /// Version 1 fills everything up to multiples of eight bytes.
    Aligned,
    Packed {
        has_order: bool,
    },
}

impl Form {
    fn messages(&self, mut block: &[u8], messages: &mut Vec<Message>) -> Result<()> {
        let prefix = match self {
            Self::Aligned => 8,
            Self::Packed { has_order } => 4 + 2 * usize::from(*has_order),
        };
        // Less than a prefix is a gap, which only version 2 has.
        while block.len() >= prefix {
            let (kind, bytes, flags) = match self {
                Self::Aligned => (u16_at(block, 0)?, u16_at(block, 2)?, block[4]),
                Self::Packed { .. } => (block[0].into(), u16_at(block, 1)?, block[3]),
            };
            let end = prefix + usize::from(bytes);
            let body = block.get(prefix..end).ok_or(CUT)?;
            if flags & messages::MSG_FLAG_FAIL_IF_UNKNOWN_ALWAYS != 0
                && kind > messages::MSG_FILE_SPACE_INFO
            {
                return Err("an unknown kind of HDF5 message".into());
            }
            messages.push(Message {
                kind,
                flags,
                body: body.to_vec(),
            });
            block = &block[end..];
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TreeKind {
    Group = 0,
    Chunks = 1,
}

/// A node of a B-tree of version 1. Keys and children alternate, and a key
/// comes first and last.
pub(super) struct TreeNode {
    block: Vec<u8>,
    key_bytes: usize,
    /// 0 for the nodes whose children are no nodes.
    pub(super) level: u8,
    pub(super) children: usize,
}

impl TreeNode {
    /// The length of a node, by its first 24 bytes.
    pub(super) fn bytes(start: &[u8], key_bytes: u64) -> Result<u64> {
        let children = u64::from(u16_at(start, 6)?);
        Ok(24 + children * (key_bytes + 8) + key_bytes)
    }

    /// `level` is what the node above says, or `None` for the first one. Levels
    /// only go down, so no path leads back to a node.
    pub(super) fn decode(
        block: Vec<u8>,
        kind: TreeKind,
        level: Option<u8>,
        key_bytes: usize,
    ) -> Result<Self> {
        let children = usize::from(u16_at(&block, 6)?);
        let node = Self {
            key_bytes,
            level: *block.get(5).ok_or(CUT)?,
            children,
            block,
        };
        if !node.block.starts_with(b"TREE")
            || node.block[4] != kind as u8
            || level.is_some_and(|level| level != node.level)
        {
            return Err("an HDF5 index is damaged".into());
        }
        Ok(node)
    }

    /// A cut can leave the last address or the closing key incomplete.
    pub(super) fn complete_entries(&self) -> usize {
        self.block.len().saturating_sub(24) / (self.key_bytes + 8)
    }

    /// Test the smaller write unit. A 4 KiB boundary is also a sector boundary.
    pub(super) fn crosses_sector(&self, address: u64, index: usize) -> bool {
        const SECTOR: u64 = 512;
        let size = (self.key_bytes + 8) as u64;
        let start = address + 24 + index as u64 * size;
        start % SECTOR + size > SECTOR
    }

    pub(super) fn key(&self, index: usize) -> Option<&[u8]> {
        let start = 24 + index * (self.key_bytes + 8);
        self.block.get(start..start + self.key_bytes)
    }

    pub(super) fn child(&self, index: usize) -> Result<u64> {
        let child = u64_at(
            &self.block,
            24 + index * (self.key_bytes + 8) + self.key_bytes,
        )?;
        if child == UNDEF_ADDR {
            return Err("an HDF5 index is damaged".into());
        }
        Ok(child)
    }
}

fn bytes_at<const N: usize>(block: &[u8], at: usize) -> Result<[u8; N]> {
    let bytes = block.get(at..).and_then(|rest| rest.first_chunk());
    bytes.copied().ok_or(CUT.into())
}

pub(super) fn u16_at(block: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes_at(block, at)?))
}

pub(super) fn u32_at(block: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes_at(block, at)?))
}

pub(super) fn u64_at(block: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes_at(block, at)?))
}
