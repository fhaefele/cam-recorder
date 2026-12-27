//! The objects of an HDF5 file.
//!
//! A file from somewhere else must not harm the program that reads it. An HDF5
//! library allocates what the file asks for and opens other files that it
//! names. So this module finds its way through a file by itself: it reads every
//! block with [`Reader`], which charges its size to the budget first, and
//! leaves only the decoding of a block to the library.
//!
//! [`Container::index`] looks at the type, shape and place of every object, but
//! at no value. The caller knows the size of every value before it reads it.
//!
//! The library may panic on damaged blocks, so the caller contains that.

mod chunks;
mod extents;
mod structure;

use crate::{budget::MetadataUse, file::PinnedFile};
use extents::{Allocated, Extents, Use};
use rust_hdf5::{
    ByteOrder, DatatypeMessage, FloatNormalization,
    format::{
        FormatError, UNDEF_ADDR,
        messages::{
            attribute::AttributeMessage,
            data_layout::DataLayoutMessage,
            dataspace::DataspaceMessage,
            filter::{FILTER_DEFLATE, FILTER_FLETCHER32, FILTER_LZF, FILTER_SHUFFLE},
        },
    },
};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    ops::Range,
    sync::Arc,
};
use structure::{GroupBlocks, Link, Object, Origin, Reader};

pub(crate) use chunks::{Chunk, DAMAGED as DAMAGED_INDEX, Index, Listed};

/// Members of all groups together. The recorder writes about 40 per camera.
const MAX_MEMBERS: usize = 4096;
/// The recorder nests four groups. A limit also ends a group that contains
/// itself.
const MAX_DEPTH: usize = 16;
/// The padding of text in the file format.
const FILLED_WITH_ZEROS: u8 = 1;
const MAX_CHUNK_BYTES: u64 = 64 << 20;

pub(crate) const WRONG_SIZE: &str = "the stored value does not have its declared size";

/// Why something in a file cannot be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unreadable(pub(crate) String);

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Unreadable {
    fn from(reason: &str) -> Self {
        Self(reason.into())
    }
}

impl From<FormatError> for Unreadable {
    fn from(error: FormatError) -> Self {
        Self(error.to_string())
    }
}

impl From<std::io::Error> for Unreadable {
    fn from(error: std::io::Error) -> Self {
        Self(if error.kind() == std::io::ErrorKind::UnexpectedEof {
            "a part lies outside the file".into()
        } else {
            error.to_string()
        })
    }
}

pub(crate) type Result<T> = std::result::Result<T, Unreadable>;

/// The types of a recording. Every recorder writes numbers with the low byte
/// first, so another order is damage. It would turn a dark image into another
/// one that nothing tells from a sound one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Element {
    Unsigned {
        bytes: u8,
    },
    Signed {
        bytes: u8,
    },
    Float {
        bytes: u8,
    },
    Boolean,
    /// Text of a fixed number of bytes. One that is shorter has zeros at its end.
    Text {
        bytes: u32,
    },
    Unsupported(String),
}

impl Element {
    fn of(datatype: &DatatypeMessage) -> Self {
        // A single byte has no order.
        let is_little =
            |size: u32, order: &ByteOrder| size == 1 || *order == ByteOrder::LittleEndian;
        let supported = match datatype {
            DatatypeMessage::FixedPoint {
                size: size @ (1 | 2 | 4 | 8),
                byte_order,
                signed,
                bit_offset: 0,
                bit_precision,
                ..
            } if u32::from(*bit_precision) == size * 8 && is_little(*size, byte_order) => {
                let bytes = *size as u8;
                Some(if *signed {
                    Self::Signed { bytes }
                } else {
                    Self::Unsigned { bytes }
                })
            }
            DatatypeMessage::FloatingPoint {
                size,
                byte_order,
                sign_location,
                bit_offset: 0,
                exponent_location,
                exponent_size,
                mantissa_location: 0,
                mantissa_size,
                exponent_bias,
                normalization: FloatNormalization::Implied,
                ..
            } if is_little(*size, byte_order) => {
                let layout = (
                    *sign_location,
                    *exponent_location,
                    *exponent_size,
                    *mantissa_size,
                    *exponent_bias,
                );
                match (size, layout) {
                    (4, (31, 23, 8, 23, 127)) | (8, (63, 52, 11, 52, 1023)) => {
                        Some(Self::Float { bytes: *size as u8 })
                    }
                    _ => None,
                }
            }
            DatatypeMessage::Enum { base, members }
                if matches!(**base, DatatypeMessage::FixedPoint { size: 1, .. })
                    && members.len() == 2
                    && members.iter().any(|m| m.name == "FALSE" && m.value == [0])
                    && members.iter().any(|m| m.name == "TRUE" && m.value == [1]) =>
            {
                Some(Self::Boolean)
            }
            DatatypeMessage::FixedString {
                size: size @ 1..,
                padding: FILLED_WITH_ZEROS,
                ..
            } => Some(Self::Text { bytes: *size }),
            _ => None,
        };
        supported.unwrap_or_else(|| {
            Self::Unsupported(
                match datatype {
                    DatatypeMessage::VarLenString { .. }
                    | DatatypeMessage::VarLenSequence { .. } => "variable-length data",
                    DatatypeMessage::Compound { .. } => "compound data",
                    DatatypeMessage::Reference { .. } => "references",
                    DatatypeMessage::Enum { .. } => "an enumeration that is not Boolean",
                    _ => "such numbers or other data",
                }
                .into(),
            )
        })
    }

    /// The size of one value, unless values of this type are never read.
    pub(crate) fn bytes(&self) -> Option<u64> {
        match self {
            Self::Unsigned { bytes } | Self::Signed { bytes } | Self::Float { bytes } => {
                Some(u64::from(*bytes))
            }
            Self::Boolean => Some(1),
            Self::Text { bytes } => Some(u64::from(*bytes)),
            Self::Unsupported(_) => None,
        }
    }
}

/// Where the values of a dataset or attribute are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// The dataset was created, but never written.
    Nowhere,
    At(Range<u64>),
    /// Small values can be part of the structure.
    Inside(Vec<u8>),
    /// The values cannot be the ones that were written.
    Wrong(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Storage {
    /// One uninterrupted, unfiltered block.
    Whole(Place),
    Chunked {
        shape: Vec<u64>,
        filters: Vec<Filter>,
        index: Index,
    },
}

/// One step that was applied to a chunk before it was stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    Shuffle { element_bytes: u32 },
    Deflate { level: Option<u32> },
    Fletcher32,
    Lzf,
    Other(u16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Dataset {
    pub(crate) element: Element,
    pub(crate) shape: Vec<u64>,
    pub(crate) storage: Storage,
}

impl Dataset {
    fn describe(parts: structure::DatasetParts, file: &Allocated) -> Result<Self> {
        let shape = shape(&parts.space)?;
        let element_bytes = u64::from(parts.datatype.element_size());
        let has_size = |stored| {
            let declared = product(&shape).and_then(|count| count.checked_mul(element_bytes));
            declared == Some(stored)
        };
        let storage = match parts.layout {
            DataLayoutMessage::Contiguous { address, size, .. } => Storage::Whole(match address {
                UNDEF_ADDR => Place::Nowhere,
                _ if !has_size(size) => Place::Wrong(WRONG_SIZE.into()),
                _ => match file.part(address, size) {
                    Ok(part) => Place::At(part),
                    Err(error) => Place::Wrong(Unreadable::from(error).0),
                },
            }),
            DataLayoutMessage::Compact { data, .. } => {
                Storage::Whole(if has_size(data.len() as u64) {
                    Place::Inside(data)
                } else {
                    Place::Wrong(WRONG_SIZE.into())
                })
            }
            DataLayoutMessage::Virtual { .. } => {
                return Err("external and virtual HDF5 datasets are not supported".into());
            }
            layout => {
                let (index, mut chunk) = Index::of(layout)?;
                // The last dimension is the bytes of an element.
                if chunk.pop() != Some(element_bytes) || chunk.len() != shape.len() {
                    return Err("the chunk shape does not match the dataset".into());
                }
                let bytes = product(&chunk).and_then(|count| count.checked_mul(element_bytes));
                if bytes.is_none_or(|bytes| bytes > MAX_CHUNK_BYTES) {
                    return Err("an HDF5 chunk is larger than 64 MiB".into());
                }
                if bytes == Some(0) {
                    return Err("an HDF5 chunk is empty".into());
                }
                Storage::Chunked {
                    shape: chunk,
                    filters: parts.filters.iter().map(Filter::of).collect(),
                    index,
                }
            }
        };
        Ok(Self {
            element: Element::of(&parts.datatype),
            shape,
            storage,
        })
    }
}

fn shape(space: &DataspaceMessage) -> Result<Vec<u64>> {
    use rust_hdf5::format::messages::dataspace::DataspaceClass;
    match space.class {
        DataspaceClass::Scalar | DataspaceClass::Simple => Ok(space.dims.clone()),
        DataspaceClass::Null => Err("HDF5 data without a value is not supported".into()),
        DataspaceClass::Unknown(_) => Err("an unknown kind of HDF5 shape".into()),
    }
}

impl Filter {
    fn of(filter: &rust_hdf5::Filter) -> Self {
        let parameter = filter.cd_values.first().copied();
        match filter.id {
            FILTER_SHUFFLE => Self::Shuffle {
                element_bytes: parameter.unwrap_or(0),
            },
            FILTER_DEFLATE => Self::Deflate { level: parameter },
            FILTER_FLETCHER32 => Self::Fletcher32,
            FILTER_LZF => Self::Lzf,
            other => Self::Other(other),
        }
    }
}

pub(crate) fn product(shape: &[u64]) -> Option<u64> {
    shape
        .iter()
        .try_fold(1_u64, |total, &extent| total.checked_mul(extent))
}

pub(crate) struct Attribute<'a> {
    pub(crate) element: Element,
    /// Empty for a single value.
    pub(crate) shape: Vec<u64>,
    /// As stored. The caller compares the size.
    pub(crate) bytes: &'a [u8],
}

struct Node {
    /// Where the object starts. Several names can lead to it.
    address: u64,
    attributes: structure::Attributes,
    content: Content,
}

enum Content {
    Group {
        members: Vec<String>,
        has_more: bool,
    },
    Dataset(Dataset),
}

fn is_inside(path: &str, group: &str) -> bool {
    let rest = path.strip_prefix(group);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// An HDF5 file. Paths start with `/` and have no final `/`.
pub(crate) struct Container {
    file: Allocated,
    /// The members of the root group.
    root: Vec<(String, Link)>,
    /// The blocks of the root group and the header of the file.
    root_blocks: Vec<Range<u64>>,
    group_blocks: Option<GroupBlocks>,
    chunk_node_children: Option<u64>,
    recover: bool,
    nodes: BTreeMap<String, Node>,
    /// Without the chunks and their indexes.
    extents: Extents,
}

impl Container {
    pub(crate) fn open(
        file: &Arc<PinnedFile>,
        used: &mut MetadataUse,
        recover: bool,
    ) -> Result<Self> {
        let mut reader = Reader::new(Allocated::whole(file), used);
        let root = reader
            .root(recover)
            .and_then(|address| reader.object(address, Origin::Anybody))
            .map_err(|error| Unreadable(format!("cannot read this as an HDF5 file: {error}")))?;
        let structure::Content::Group(root) = root.content else {
            return Err("cannot read this as an HDF5 file: it has no root group".into());
        };
        Ok(Self {
            root: root.links,
            root_blocks: reader.blocks,
            group_blocks: reader.group_blocks,
            chunk_node_children: reader.chunk_node_children,
            recover,
            file: reader.file,
            nodes: BTreeMap::new(),
            extents: Extents::default(),
        })
    }

    pub(crate) fn cut_off(&self) -> Option<String> {
        self.file.cut_off()
    }

    pub(crate) fn recovering(&self) -> bool {
        self.recover
    }

    fn reader<'a>(&'a self, used: &'a mut MetadataUse) -> Reader<'a> {
        Reader {
            group_blocks: self.group_blocks,
            ..Reader::new(self.file.clone(), used)
        }
    }

    /// Whether the root group has a member, without a look at it.
    pub(crate) fn has_root(&self, name: &str) -> bool {
        self.root.iter().any(|(member, _)| member == name)
    }

    /// Looks at one group in the root group before everything else. Another
    /// layout may contain things that [`Self::index`] refuses.
    pub(crate) fn enter(&mut self, name: &str, used: &mut MetadataUse) -> Result<()> {
        let link = self.root.iter().find(|(member, _)| member == name);
        let address = link.ok_or("there is no such object")?.1.address()?;
        let object = self.reader(used).object(address, Origin::Recorder)?;
        let node = Node {
            address,
            attributes: object.attributes,
            content: Content::Group {
                members: Vec::new(),
                has_more: false,
            },
        };
        self.nodes.insert(format!("/{name}"), node);
        Ok(())
    }

    /// Looks at the type, shape and place of every object. Fails for links that
    /// lead out of the file and for anything a recording cannot contain.
    pub(crate) fn index(&mut self, used: &mut MetadataUse) -> Result<()> {
        let mut reader = self.reader(used);
        let mut nodes = BTreeMap::new();
        let mut extents = Extents::default();
        for block in &self.root_blocks {
            extents.add(block.clone(), Use::Structure);
        }
        let mut seen = HashSet::new();
        let mut count = 0;
        let mut pending = Vec::new();
        let mut members_of = |path: &str, depth, links: Vec<(String, Link)>| {
            count += links.len();
            if count > MAX_MEMBERS || depth > MAX_DEPTH {
                return Err("the HDF5 structure is too large for a recording".into());
            }
            let mut members = Vec::with_capacity(links.len());
            let mut found = Vec::with_capacity(links.len());
            for (name, link) in links {
                found.push((format!("{path}/{name}"), link.address()?, depth + 1));
                members.push(name);
            }
            Ok::<_, Unreadable>((members, found))
        };
        let (_, found) = members_of("", 0, self.root.clone())?;
        pending.extend(found);
        while let Some((path, address, depth)) = pending.pop() {
            let of_path = |error: Unreadable| Unreadable(format!("{path}: {error}"));
            let origin = if is_inside(&path, "/Video") {
                Origin::Recorder
            } else {
                Origin::Anybody
            };
            let Object {
                attributes,
                content,
            } = reader.object(address, origin).map_err(of_path)?;
            let blocks = std::mem::take(&mut reader.blocks);
            let is_new = seen.insert(address);
            for block in blocks.into_iter().filter(|_| is_new) {
                extents.add(block, Use::Structure);
            }
            let content = match content {
                structure::Content::Group(found) => {
                    let has_more = found.has_more;
                    let (members, found) = members_of(&path, depth, found.links)?;
                    pending.extend(found);
                    Content::Group { members, has_more }
                }
                structure::Content::Dataset(parts) => {
                    let dataset = Dataset::describe(*parts, &reader.file).map_err(of_path)?;
                    if let Storage::Whole(Place::At(part)) = &dataset.storage
                        && is_new
                    {
                        extents.add(part.clone(), Use::Values(address));
                    }
                    Content::Dataset(dataset)
                }
                structure::Content::Neither => {
                    return Err(of_path("neither an HDF5 group nor a dataset".into()));
                }
            };
            let node = Node {
                address,
                attributes,
                content,
            };
            nodes.insert(path, node);
        }
        self.nodes = nodes;
        self.refuse_shared(&mut extents)?;
        self.extents = extents;
        Ok(())
    }

    /// Nobody knows which of two datasets has the wrong address, so none of them
    /// has values.
    fn refuse_shared(&mut self, extents: &mut Extents) -> Result<()> {
        let partners = extents.partners()?;
        if !partners.is_empty() {
            let problems = sharing_problems(&partners, self.nodes.iter());
            refuse(self.nodes.values_mut(), &problems);
        }
        Ok(())
    }

    /// The parts of the file that are used, except by chunks and their indexes.
    pub(crate) fn parts(&self) -> impl Iterator<Item = Range<u64>> {
        self.extents.parts()
    }

    /// Pairs of names inside a group that lead to the same object. An object with
    /// more than two names is in several pairs.
    pub(crate) fn same_objects(&self, path: &str) -> Vec<(&str, &str)> {
        let nodes = self.nodes.iter().filter(|(name, _)| is_inside(name, path));
        let mut nodes: Vec<_> = nodes.map(|(name, node)| (node.address, name)).collect();
        nodes.sort_unstable();
        let pairs = nodes.windows(2).filter(|pair| pair[0].0 == pair[1].0);
        pairs
            .map(|pair| (pair[0].1.as_str(), pair[1].1.as_str()))
            .collect()
    }

    /// The indexed groups inside a group that can have members which the index
    /// does not count.
    pub(crate) fn groups_with_more(&self, path: &str) -> impl Iterator<Item = &str> {
        let has_more = |node: &Node| matches!(node.content, Content::Group { has_more: true, .. });
        self.nodes
            .iter()
            .filter(move |(name, node)| has_more(node) && is_inside(name, path))
            .map(|(name, _)| name.as_str())
    }

    /// The names in an indexed group, or `None` if there is no such group.
    pub(crate) fn members(&self, path: &str) -> Option<&[String]> {
        match &self.nodes.get(path)?.content {
            Content::Group { members, .. } => Some(members),
            Content::Dataset(_) => None,
        }
    }

    pub(crate) fn dataset(&self, path: &str) -> Option<&Dataset> {
        match &self.nodes.get(path)?.content {
            Content::Dataset(dataset) => Some(dataset),
            Content::Group { .. } => None,
        }
    }

    /// Whether two groups have the same column under a name. HDF5 can link an
    /// object from several groups.
    pub(crate) fn is_same_data(&self, group: &str, other: &str, name: &str) -> bool {
        let address = |group| self.address(&format!("{group}/{name}"));
        address(group) == address(other)
    }

    /// Where an object starts, which all of its names have in common.
    pub(crate) fn address(&self, path: &str) -> Option<u64> {
        Some(self.nodes.get(path)?.address)
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        self.nodes.contains_key(path)
    }

    /// The attributes of a group or dataset that is known to exist.
    pub(crate) fn attribute_names(&self, owner: &str) -> Result<Vec<String>> {
        let attributes = self.attributes(owner)?;
        Ok(attributes.iter().map(|(name, _)| name.clone()).collect())
    }

    pub(crate) fn attribute(&self, owner: &str, name: &str) -> Result<Attribute<'_>> {
        let attributes = self.attributes(owner)?;
        let found = attributes.iter().find(|(stored, _)| stored == name);
        let (_, attribute) = found.ok_or("there is no such attribute")?;
        let AttributeMessage {
            datatype,
            dataspace,
            data,
            ..
        } = attribute.as_ref().map_err(Clone::clone)?;
        Ok(Attribute {
            element: Element::of(datatype),
            shape: shape(dataspace)?,
            bytes: data,
        })
    }

    fn attributes(&self, owner: &str) -> Result<&[(String, Result<AttributeMessage>)]> {
        let node = self.nodes.get(owner).ok_or("there is no such object")?;
        node.attributes.as_deref().map_err(Clone::clone)
    }

    /// The `bytes` of a dataset as stored.
    pub(crate) fn read(&self, dataset: &Dataset, bytes: u64) -> Result<Vec<u8>> {
        match &dataset.storage {
            _ if bytes == 0 => Ok(Vec::new()),
            Storage::Whole(Place::At(part)) => Ok(self.file.read(part.start, bytes)?),
            Storage::Whole(Place::Inside(stored)) => Ok(stored.clone()),
            Storage::Whole(Place::Nowhere) => Err("the values were never written".into()),
            Storage::Whole(Place::Wrong(problem)) => Err(Unreadable(problem.clone())),
            Storage::Chunked { .. } => Err("the values are stored in chunks".into()),
        }
    }

    /// Finds every chunk of a dataset. See [`Index::list`].
    pub(crate) fn chunks(&self, dataset: &Dataset, left: &mut u64) -> Result<Listed> {
        let Storage::Chunked { shape, index, .. } = &dataset.storage else {
            return Err("the values are not stored in chunks".into());
        };
        let children = self.chunk_node_children;
        index.list(
            &self.file,
            children,
            &dataset.shape,
            shape,
            left,
            self.recover,
        )
    }

    pub(crate) fn read_chunk(&self, chunk: Chunk, bytes: &mut Vec<u8>) -> Result<()> {
        self.file
            .read_into(chunk.address, chunk.bytes.get().into(), bytes)
            .map_err(Into::into)
    }
}

/// Describes what datasets share, by their addresses. A damaged file can have
/// millions of overlaps and thousands of names for one dataset, so this and
/// [`refuse`] look at each name once.
fn sharing_problems<'a>(
    partners: &BTreeMap<u64, Use>,
    nodes: impl Iterator<Item = (&'a String, &'a Node)>,
) -> BTreeMap<u64, String> {
    let mut names = BTreeMap::new();
    for (name, node) in nodes {
        names.entry(node.address).or_insert(name.as_str());
    }
    let describe = |partner: &Use| match partner {
        Use::Structure => "lies in the structure of the file".into(),
        Use::Values(address) => {
            let name = names.get(address).copied().unwrap_or_default();
            format!("shares a part of the file with {name}")
        }
    };
    partners
        .iter()
        .map(|(&address, partner)| (address, describe(partner)))
        .collect()
}

fn refuse<'a>(nodes: impl Iterator<Item = &'a mut Node>, problems: &BTreeMap<u64, String>) {
    for node in nodes {
        if let Content::Dataset(dataset) = &mut node.content
            && let Some(problem) = problems.get(&node.address)
        {
            dataset.storage = Storage::Whole(Place::Wrong(problem.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::MAX_CHUNKS;
    use rust_hdf5::{
        FilterPipeline, H5Dataset, H5File,
        format::{LibverBound, checksum::checksum_metadata, messages::datatype::BitPad},
    };

    /// Work for every overlap and every name would take minutes for a small file.
    #[test]
    fn many_overlaps_and_names_need_one_look_at_each_name() {
        let node = |address| Node {
            address,
            attributes: Ok(Vec::new()),
            content: Content::Dataset(Dataset {
                element: Element::Unsigned { bytes: 1 },
                shape: vec![9_000],
                storage: Storage::Whole(Place::At(0..9_000)),
            }),
        };
        let names = (0..100).map(|name| (format!("/a{name:02}"), node(7)));
        let mut nodes: BTreeMap<_, _> = names.collect();
        nodes.insert("/b".into(), node(8));
        nodes.insert("/c".into(), node(9));
        let mut extents = Extents::default();
        extents.add(0..9_000, Use::Values(7));
        extents.add(1..2, Use::Values(8));
        for block in 1..3_000 {
            extents.add(3 * block..3 * block + 2, Use::Structure);
        }
        extents.add(9_000..9_001, Use::Values(9));

        let partners = extents.partners().unwrap();
        assert_eq!(partners.len(), 2);
        let mut visits = 0;
        let problems = sharing_problems(&partners, nodes.iter().inspect(|_| visits += 1));
        assert_eq!(visits, nodes.len());
        visits = 0;
        refuse(nodes.values_mut().inspect(|_| visits += 1), &problems);
        assert_eq!(visits, nodes.len());

        let place = |name: &str| match &nodes[name].content {
            Content::Dataset(Dataset {
                storage: Storage::Whole(place),
                ..
            }) => place.clone(),
            _ => panic!("{name}"),
        };
        let of_a = Place::Wrong("shares a part of the file with /b".into());
        assert_eq!([place("/a00"), place("/a99")], [of_a.clone(), of_a]);
        let of_b = "shares a part of the file with /a00";
        assert_eq!(place("/b"), Place::Wrong(of_b.into()));
        assert_eq!(place("/c"), Place::At(0..9_000));
    }

    #[test]
    fn two_parts_of_the_structure_do_not_overlap() {
        let mut extents = Extents::default();
        extents.add(0..8, Use::Structure);
        extents.add(8..16, Use::Structure);
        assert_eq!(extents.partners().unwrap(), BTreeMap::new());
        extents.add(15..17, Use::Structure);
        let problem = extents.partners().unwrap_err();
        assert_eq!(problem.0, "two HDF5 objects share a part of the file");
    }

    #[test]
    fn only_a_number_of_several_bytes_has_an_order() {
        let number = |size: u32, byte_order| {
            Element::of(&DatatypeMessage::FixedPoint {
                size,
                byte_order,
                signed: false,
                bit_offset: 0,
                bit_precision: 8 * size as u16,
                lsb_pad: BitPad::Zero,
                msb_pad: BitPad::Zero,
            })
        };
        let byte = Element::Unsigned { bytes: 1 };
        assert_eq!(number(1, ByteOrder::BigEndian), byte);
        assert_eq!(number(1, ByteOrder::LittleEndian), byte);
        let two_bytes = Element::Unsigned { bytes: 2 };
        assert_eq!(number(2, ByteOrder::LittleEndian), two_bytes);
        let turned = number(2, ByteOrder::BigEndian);
        assert!(matches!(turned, Element::Unsupported(_)), "{turned:?}");
    }

    /// The recorder fills text with zeros. Another padding would be read as a
    /// part of the text.
    #[test]
    fn text_is_filled_with_zeros() {
        let text = |padding| {
            Element::of(&DatatypeMessage::FixedString {
                size: 9,
                padding,
                charset: 1,
            })
        };
        assert_eq!(text(1), Element::Text { bytes: 9 });
        for padding in [0, 2] {
            let other = text(padding);
            assert!(matches!(other, Element::Unsupported(_)), "{other:?}");
        }
    }

    const VERSIONS: [LibverBound; 6] = [
        LibverBound::Earliest,
        LibverBound::V18,
        LibverBound::V110,
        LibverBound::V112,
        LibverBound::V114,
        LibverBound::V200,
    ];

    /// Writes a file with the library, changes its bytes and indexes it.
    fn container(
        version: LibverBound,
        write: impl FnOnce(&H5File),
        damage: impl FnOnce(&mut Vec<u8>),
    ) -> Result<Container> {
        indexed(version, write, damage).0
    }

    fn indexed(
        version: LibverBound,
        write: impl FnOnce(&H5File),
        damage: impl FnOnce(&mut Vec<u8>),
    ) -> (Result<Container>, MetadataUse) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        let file = H5File::options().libver(version).create(&path).unwrap();
        write(&file);
        file.close().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        damage(&mut bytes);
        std::fs::write(&path, bytes).unwrap();
        let file = Arc::new(PinnedFile::open(&path).unwrap());
        let mut used = MetadataUse::default();
        let container = Container::open(&file, &mut used, false).and_then(|mut container| {
            container.index(&mut used)?;
            Ok(container)
        });
        (container, used)
    }

    fn position(bytes: &[u8], part: &[u8]) -> usize {
        let mut parts = bytes.windows(part.len());
        parts.position(|bytes| bytes == part).unwrap()
    }

    fn checked_bytes(file: &H5File, name: &str, shape: [u64; 2], chunk: [u64; 2]) -> H5Dataset {
        growing_bytes(file, name, shape, chunk, shape)
    }

    fn growing_bytes(
        file: &H5File,
        name: &str,
        shape: [u64; 2],
        chunk: [u64; 2],
        largest: [u64; 2],
    ) -> H5Dataset {
        let checksum = rust_hdf5::Filter {
            id: FILTER_FLETCHER32,
            flags: 0,
            cd_values: Vec::new(),
            name: None,
        };
        let dataset = file.new_dataset::<u8>().shape(shape).chunk(&chunk);
        let dataset = dataset.max_shape(&largest.map(Some));
        let filters = FilterPipeline {
            filters: vec![checksum],
        };
        dataset.filter_pipeline(filters).create(name).unwrap()
    }

    #[test]
    fn many_members_and_attributes_are_found_in_every_version() {
        for version in VERSIONS {
            let write = |file: &H5File| {
                let group = file.create_group("group").unwrap();
                for number in 0..300_i64 {
                    let name = format!("member {number}");
                    let member = group.new_dataset::<i64>().shape([2]).create(&name).unwrap();
                    member.write_raw(&[number, -number]).unwrap();
                    let name = format!("attribute {number}");
                    group.set_attr_numeric(&name, &number).unwrap();
                }
            };
            let container = container(version, write, |_| {}).unwrap();
            let members = container.members("/group").unwrap();
            assert_eq!(members.len(), 300);
            if version == LibverBound::Earliest {
                assert!(members.is_sorted());
            }
            assert_eq!(container.attribute_names("/group").unwrap().len(), 300);
            for number in 0..300_i64 {
                let name = format!("attribute {number}");
                let attribute = container.attribute("/group", &name).unwrap();
                assert_eq!(attribute.bytes, number.to_le_bytes());
                let member = container.dataset(&format!("/group/member {number}"));
                let values = container.read(member.unwrap(), 16).unwrap();
                assert_eq!(values[8..], (-number).to_le_bytes());
            }
        }
    }

    /// The versions have different indexes, also for one chunk, for few and for
    /// more than a page of 1024.
    #[test]
    fn every_chunk_is_found_in_every_version() {
        for version in VERSIONS {
            for rows in [1, 3, 1024, 2500_u16] {
                let write = |file: &H5File| {
                    let shape = [rows.into(), 5];
                    let values: Vec<_> = (0..rows).flat_map(|r| [r as u8, 1, 2, 3, 4]).collect();
                    let dataset = checked_bytes(file, "values", shape, [1, 3]);
                    dataset.write_raw(&values).unwrap();
                };
                let container = container(version, write, |_| {}).unwrap();
                let dataset = container.dataset("/values").unwrap();
                let mut left = 2 * u64::from(rows);
                let Listed { chunks, index, .. } = container.chunks(dataset, &mut left).unwrap();
                assert_eq!((chunks.len(), left), (2 * usize::from(rows), 0));
                for (row, pair) in chunks.as_chunks::<2>().0.iter().enumerate() {
                    // Four bytes of checksum follow the values.
                    let mut bytes = Vec::new();
                    container.read_chunk(pair[0].unwrap(), &mut bytes).unwrap();
                    assert_eq!(bytes[..3], [row as u8, 1, 2]);
                    container.read_chunk(pair[1].unwrap(), &mut bytes).unwrap();
                    assert_eq!(bytes[..2], [3, 4]);
                }
                assert!(!index.is_empty());
                let chunks = chunks.iter().copied().flatten().map(Chunk::range);
                let mut used: Vec<_> = chunks.chain(index).chain(container.parts()).collect();
                used.sort_by_key(|part| part.start);
                assert!(used.windows(2).all(|pair| pair[0].end <= pair[1].start));
                let too_many = container.chunks(dataset, &mut (2 * u64::from(rows) - 1));
                let problem = "the images have too many chunks";
                assert_eq!(too_many.unwrap_err().0, problem);
            }
        }
    }

    /// The chunk after a missing one keeps its place, also after a whole page or
    /// block of the index that does not exist.
    #[test]
    fn missing_chunks_leave_their_place_empty_in_every_version() {
        let cases = [
            (1, 0..1),
            (3, 0..3),
            (3, 1..2),
            (3, 2..3),
            (2500, 900..2100),
        ];
        for version in VERSIONS {
            for (rows, missing) in cases.clone() {
                let write = |file: &H5File| {
                    let dataset = checked_bytes(file, "values", [rows, 3], [1, 3]);
                    for row in (0..rows).filter(|row| !missing.contains(row)) {
                        dataset
                            .write_chunk_at(&[row, 0], &[row as u8, 2, 3])
                            .unwrap();
                    }
                };
                let container = container(version, write, |_| {}).unwrap();
                let dataset = container.dataset("/values").unwrap();
                let listed = container.chunks(dataset, &mut { MAX_CHUNKS }).unwrap();
                assert_eq!(listed.chunks.len() as u64, rows);
                for (row, chunk) in (0..rows).zip(listed.chunks) {
                    let first = chunk.map(|chunk| {
                        let mut bytes = Vec::new();
                        container.read_chunk(chunk, &mut bytes).unwrap();
                        bytes[0]
                    });
                    let expected = (!missing.contains(&row)).then_some(row as u8);
                    assert_eq!(first, expected, "{version:?} {rows} {row}");
                }
            }
        }
    }

    /// Such a file is not damaged.
    #[test]
    fn a_maxshape_larger_than_the_data_is_named_as_the_problem() {
        for version in VERSIONS {
            let write = |file: &H5File| {
                let dataset = growing_bytes(file, "values", [2, 3], [1, 3], [5, 3]);
                dataset.write_raw(&[1, 2, 3, 4, 5, 6]).unwrap();
            };
            let container = container(version, write, |_| {}).unwrap();
            let dataset = container.dataset("/values").unwrap();
            let chunks = container.chunks(dataset, &mut { MAX_CHUNKS });
            if [LibverBound::Earliest, LibverBound::V18].contains(&version) {
                assert_eq!(chunks.unwrap().chunks.len(), 2);
            } else {
                let problem = "a maxshape larger than the images is not supported \
                               in this HDF5 version";
                assert_eq!(chunks.unwrap_err().0, problem, "{version:?}");
            }
        }
    }

    #[test]
    fn damaged_headers_are_refused() {
        let write = |file: &H5File| {
            file.create_group("group").unwrap();
        };
        // The newer versions have a checksum for every block.
        for version in &VERSIONS[1..] {
            let damage = |bytes: &mut Vec<u8>| {
                let header = bytes.windows(4).rposition(|b| b == b"OHDR").unwrap();
                bytes[header + 12] ^= 1;
            };
            let problem = container(*version, write, damage).err().unwrap();
            assert!(problem.0.contains("checksum"), "{problem}");
        }
    }

    /// They need much more memory than the few bytes in the file.
    #[test]
    fn attributes_are_charged_with_the_memory_that_they_need() {
        for version in VERSIONS {
            let used = |count: i8| {
                let write = |file: &H5File| {
                    let group = file.create_group("group").unwrap();
                    for number in 0..count {
                        group
                            .set_attr_numeric(&format!("{number}"), &number)
                            .unwrap();
                    }
                };
                let (container, used) = indexed(version, write, |_| {});
                container.unwrap();
                used.bytes_read
            };
            // At most twice as many bytes are read as each one has in the file.
            let entry_bytes = size_of::<(String, Result<AttributeMessage>)>() as u64;
            let charged = used(100) - used(0);
            assert!(charged > 100 * (entry_bytes + 30), "{version:?} {charged}");
        }
    }

    #[test]
    fn long_names_are_refused() {
        for version in [LibverBound::Earliest, LibverBound::V18] {
            let with = |length| {
                let write = |file: &H5File| {
                    file.create_group(&"n".repeat(length)).unwrap();
                };
                container(version, write, |_| {})
            };
            assert!(with(255).is_ok());
            assert!(with(256).is_err());
        }
    }

    fn two_rows(damage: impl FnOnce(&mut Vec<u8>)) -> Unreadable {
        two_rows_in(LibverBound::Earliest, damage)
    }

    fn two_rows_in(version: LibverBound, damage: impl FnOnce(&mut Vec<u8>)) -> Unreadable {
        let write = |file: &H5File| {
            let dataset = checked_bytes(file, "values", [2, 3], [1, 3]);
            dataset.write_raw(&[1, 2, 3, 4, 5, 6]).unwrap();
        };
        let container = container(version, write, damage).unwrap();
        let dataset = container.dataset("/values").unwrap();
        container.chunks(dataset, &mut { MAX_CHUNKS }).unwrap_err()
    }

    #[test]
    fn a_tree_has_at_most_two_nodes_per_chunk_place() {
        for count in [4, 5] {
            let write = |file: &H5File| {
                let dataset = checked_bytes(file, "values", [2, 3], [1, 3]);
                dataset.write_raw(&[1, 2, 3, 4, 5, 6]).unwrap();
            };
            // A chain of nodes, each leading only to the next.
            let damage = |bytes: &mut Vec<u8>| {
                let mut node = position(bytes, b"TREE\x01");
                bytes[node + 6..][..2].copy_from_slice(&1_u16.to_le_bytes());
                let leaf = bytes[node..][..24 + 40 + 32].to_vec();
                for level in (1..count).rev() {
                    let child = bytes.len();
                    bytes.extend_from_slice(&leaf);
                    bytes[node + 5] = level;
                    bytes[node + 56..][..8].copy_from_slice(&(child as u64).to_le_bytes());
                    node = child;
                }
                let end = bytes.len() as u64;
                bytes[40..48].copy_from_slice(&end.to_le_bytes());
            };
            let container = container(LibverBound::Earliest, write, damage).unwrap();
            let dataset = container.dataset("/values").unwrap();
            let result = container.chunks(dataset, &mut { MAX_CHUNKS });
            let expected = (count > 4).then_some("the index of the chunks is damaged");
            assert_eq!(result.err().map(|e| e.0).as_deref(), expected);
        }
    }

    #[test]
    fn a_paged_array_reserves_its_entire_data_block() {
        let write = |file: &H5File| {
            let dataset = checked_bytes(file, "values", [2500, 3], [1, 3]);
            dataset.write_chunk_at(&[0, 0], &[1, 2, 3]).unwrap();
        };
        let mut block = 0;
        let container = container(LibverBound::V110, write, |bytes| {
            block = position(bytes, b"FADB") as u64;
        })
        .unwrap();
        let dataset = container.dataset("/values").unwrap();
        let listed = container.chunks(dataset, &mut { MAX_CHUNKS }).unwrap();
        // One byte for the page bitmap, 14 per entry and a checksum on
        // each of three pages, even those without a chunk.
        let end = block + 18 + 1 + 2500 * 14 + 3 * 4;
        assert_eq!(listed.index[1], block..end);
    }

    #[test]
    fn damaged_indexes_are_refused() {
        const ENTRY_BYTES: usize = 40;
        let node = |bytes: &[u8]| position(bytes, b"TREE\x01");
        let outside = two_rows(|bytes| {
            let end = bytes.len() as u64 - 1;
            let address = node(bytes) + 24 + ENTRY_BYTES - 8;
            bytes[address..][..8].copy_from_slice(&end.to_le_bytes());
        });
        assert_eq!(outside.0, "the index of the chunks is damaged");

        // Only multiples of 1 row, 3 columns and 0 bytes are the start of a chunk.
        for dimension in [1, 2] {
            let beside = two_rows(|bytes| {
                let offsets = node(bytes) + 24 + ENTRY_BYTES + 8;
                bytes[offsets + 8 * dimension] = 1;
            });
            assert_eq!(beside.0, "the index of the chunks is damaged");
        }

        // The key after the last chunk says that the chunk is not there.
        let behind = two_rows(|bytes| {
            let second = node(bytes) + 24 + ENTRY_BYTES;
            bytes.copy_within(second..second + 32, second + ENTRY_BYTES);
        });
        assert_eq!(behind.0, "the index of the chunks is damaged");

        // One row, but the second chunk stays and is also for the first row.
        let twice = two_rows(|bytes| {
            let shape = [2_u64, 3].map(u64::to_le_bytes).concat();
            let rows = position(bytes, &shape);
            bytes[rows] = 1;
            let second = node(bytes) + 24 + ENTRY_BYTES;
            bytes[second + 8] = 0;
        });
        assert_eq!(twice.0, "the index of the chunks is damaged");

        let empty = two_rows(|bytes| {
            let children = node(bytes) + 6;
            bytes[children] = 0;
        });
        assert_eq!(empty.0, "the index of the chunks is damaged");

        let contains_itself = two_rows(|bytes| {
            let node = node(bytes);
            bytes[node + 5] = 1;
            let child = node + 24 + ENTRY_BYTES - 8;
            bytes[child..][..8].copy_from_slice(&(node as u64).to_le_bytes());
        });
        assert_eq!(contains_itself.0, "an HDF5 index is damaged");
    }

    /// The HDF5 library would look for a chunk in the node beside its own.
    #[test]
    fn wrong_keys_above_the_chunks_are_refused() {
        for change in [-1, 0, 1] {
            let write = |file: &H5File| {
                let dataset = checked_bytes(file, "values", [200, 3], [1, 3]);
                dataset.write_raw(&[7; 600]).unwrap();
            };
            let damage = |bytes: &mut Vec<u8>| {
                let row = position(bytes, b"TREE\x01\x01") + 24 + 40 + 8;
                bytes[row] = bytes[row].strict_add_signed(change);
            };
            let container = container(LibverBound::Earliest, write, damage).unwrap();
            let dataset = container.dataset("/values").unwrap();
            let listed = container.chunks(dataset, &mut { MAX_CHUNKS });
            let problem = listed.err().map(|problem| problem.0);
            let expected = (change != 0).then_some("the index of the chunks is damaged");
            assert_eq!(problem.as_deref(), expected, "{change}");
        }
    }

    /// Contradictions that the checksums of the newer versions cover.
    #[test]
    fn impossible_arrays_of_chunks_are_refused() {
        const HEADER_BYTES: usize = 24;
        let changed = |signature: &'static [u8], length: usize, at: usize, new: &'static [u8]| {
            two_rows_in(LibverBound::V110, move |bytes| {
                let block = &mut bytes[..];
                let start = position(block, signature);
                let (body, checksum) = block[start..][..length + 4].split_at_mut(length);
                assert_eq!(*checksum, checksum_metadata(body).to_le_bytes());
                body[at..][..new.len()].copy_from_slice(new);
                checksum.copy_from_slice(&checksum_metadata(body).to_le_bytes());
            })
        };
        let element_bytes = 8 + 2 + 4;
        let elements = 14 + 2 * element_bytes;
        let cases = [
            ("fewer chunks", changed(b"FAHD", HEADER_BYTES, 8, &[1])),
            ("larger pages", changed(b"FAHD", HEADER_BYTES, 7, &[17])),
            (
                "a size but no place",
                changed(b"FADB", elements, 14, &[0xff; 8]),
            ),
        ];
        for (case, problem) in cases {
            assert_eq!(problem.0, "the index of the chunks is damaged", "{case}");
        }
    }
}
