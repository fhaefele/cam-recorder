//! The only module that calls the HDF5 library.
//!
//! A file from somewhere else must not harm the program that reads it. The
//! library checks lengths against the size of the file, but variable-length
//! data makes it allocate what the file asks for, and a failed allocation ends
//! the process. Three rules follow:
//!
//! - [`Container::index`] looks at the type, shape and storage of every object
//!   first. Values are read only through the types of this module, which do not
//!   exist for variable-length, reference or compound data, or for data that is
//!   kept in other files.
//! - The caller knows the size of every value before it reads it.
//! - A panic of the library becomes an [`Unreadable`].

use rust_hdf5::{
    DatatypeMessage, FloatNormalization, H5Attribute, H5Dataset, H5File, LinkClass, StorageLayout,
    format::messages::filter::{FILTER_DEFLATE, FILTER_FLETCHER32, FILTER_LZF, FILTER_SHUFFLE},
};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
};

/// Members of all groups together. The recorder writes about 40 per camera.
const MAX_MEMBERS: usize = 4096;
/// The recorder nests four groups. A limit also ends a group that contains
/// itself.
const MAX_DEPTH: usize = 16;
const MAX_CHUNK_BYTES: u64 = 64 << 20;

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

pub(crate) type Result<T> = std::result::Result<T, Unreadable>;

fn contained<T>(work: impl FnOnce() -> rust_hdf5::Result<T>) -> Result<T> {
    // The library recovers its locks after a panic, and nothing of this crate
    // is changed by `work`.
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(result) => result.map_err(|error| Unreadable(error.to_string())),
        Err(_) => Err("the HDF5 reader failed on damaged data".into()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ByteOrder {
    Little,
    Big,
}

/// The types of a recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Element {
    Unsigned {
        bytes: u8,
        order: ByteOrder,
    },
    Signed {
        bytes: u8,
        order: ByteOrder,
    },
    Float {
        bytes: u8,
        order: ByteOrder,
    },
    Boolean,
    /// Text of a fixed number of bytes, filled up with `padding`.
    Text {
        bytes: u32,
        padding: Padding,
    },
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Padding {
    /// Ends at the first zero byte.
    Terminated,
    Zeros,
    Spaces,
}

impl Element {
    fn of(datatype: &DatatypeMessage) -> Self {
        let order = |order: &rust_hdf5::ByteOrder| match order {
            rust_hdf5::ByteOrder::LittleEndian => Some(ByteOrder::Little),
            rust_hdf5::ByteOrder::BigEndian => Some(ByteOrder::Big),
            rust_hdf5::ByteOrder::Vax => None,
        };
        let supported = match datatype {
            DatatypeMessage::FixedPoint {
                size: size @ (1 | 2 | 4 | 8),
                byte_order,
                signed,
                bit_offset: 0,
                bit_precision,
                ..
            } if u32::from(*bit_precision) == size * 8 => order(byte_order).map(|order| {
                let bytes = *size as u8;
                if *signed {
                    Self::Signed { bytes, order }
                } else {
                    Self::Unsigned { bytes, order }
                }
            }),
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
            } => {
                let layout = (
                    *sign_location,
                    *exponent_location,
                    *exponent_size,
                    *mantissa_size,
                    *exponent_bias,
                );
                match (size, layout) {
                    (4, (31, 23, 8, 23, 127)) | (8, (63, 52, 11, 52, 1023)) => order(byte_order)
                        .map(|order| Self::Float {
                            bytes: *size as u8,
                            order,
                        }),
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
            DatatypeMessage::FixedString { size, padding, .. } if *size > 0 => match padding {
                0 => Some(Padding::Terminated),
                1 => Some(Padding::Zeros),
                2 => Some(Padding::Spaces),
                _ => None,
            }
            .map(|padding| Self::Text {
                bytes: *size,
                padding,
            }),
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
                    _ => "an unusual number or data type",
                }
                .into(),
            )
        })
    }

    /// The size of one value, unless values of this type are never read.
    pub(crate) fn bytes(&self) -> Option<u64> {
        match self {
            Self::Unsigned { bytes, .. }
            | Self::Signed { bytes, .. }
            | Self::Float { bytes, .. } => Some(u64::from(*bytes)),
            Self::Boolean => Some(1),
            Self::Text { bytes, .. } => Some(u64::from(*bytes)),
            Self::Unsupported(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Storage {
    /// One uninterrupted, unfiltered block.
    Whole,
    Chunked {
        shape: Vec<u64>,
        filters: Vec<Filter>,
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
    pub(crate) path: String,
    pub(crate) element: Element,
    pub(crate) shape: Vec<u64>,
    pub(crate) storage: Storage,
}

impl Dataset {
    fn describe(path: String, dataset: &H5Dataset) -> Result<Self> {
        let layout = contained(|| dataset.storage_layout())?;
        // Even the shape of virtual data makes the library open other files.
        if layout == StorageLayout::Virtual || !contained(|| dataset.external_files())?.is_empty() {
            return Err("external and virtual HDF5 datasets are not supported".into());
        }
        let shape = contained(|| dataset.shape())?;
        let element = Element::of(&contained(|| dataset.datatype())?);
        let storage = if layout == StorageLayout::Chunked {
            let chunk = contained(|| Ok(dataset.chunk_dims()))?
                .ok_or(Unreadable::from("the chunk shape is missing"))?;
            let element_bytes = dataset.element_size() as u64;
            if chunk.contains(&0)
                || product(&chunk)
                    .and_then(|count| count.checked_mul(element_bytes))
                    .is_none_or(|bytes| bytes > MAX_CHUNK_BYTES)
            {
                return Err("an HDF5 chunk is larger than 64 MiB".into());
            }
            let filters = contained(|| dataset.filters())?;
            Storage::Chunked {
                shape: chunk,
                filters: filters.iter().map(Filter::of).collect(),
            }
        } else {
            Storage::Whole
        };
        if contained(|| Ok(dataset.is_null()))? {
            return Err("an HDF5 dataset without a shape is not supported".into());
        }
        Ok(Self {
            path,
            element,
            shape,
            storage,
        })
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

/// An attribute whose value has not been read yet.
pub(crate) struct Attribute {
    attribute: H5Attribute,
    pub(crate) element: Element,
    /// Empty for a single value.
    pub(crate) shape: Vec<u64>,
}

impl Attribute {
    /// The value as stored. The caller has checked type and size.
    pub(crate) fn read(&self) -> Result<Vec<u8>> {
        contained(|| self.attribute.read_raw())
    }
}

enum Node {
    Group { members: Vec<String> },
    Dataset(Dataset),
}

/// An HDF5 file. Paths start with `/` and have no final `/`.
pub(crate) struct Container {
    file: H5File,
    nodes: BTreeMap<String, Node>,
}

/// Which objects have attributes.
#[derive(Clone, Copy)]
pub(crate) enum Owner<'a> {
    Group(&'a str),
    Dataset(&'a str),
}

impl Container {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        // The recorder may hold a lock on a file that it still writes. Changes
        // are found by looking at the file again after reading.
        let file = contained(|| H5File::options().no_locking().open(path))
            .map_err(|error| Unreadable(format!("cannot read this as an HDF5 file: {error}")))?;
        Ok(Self {
            file,
            nodes: BTreeMap::new(),
        })
    }

    /// The names in the root group, without a look at the objects.
    pub(crate) fn root_names(&self) -> Result<Vec<String>> {
        contained(|| self.file.root_group().link_names())
    }

    /// Looks at the type, shape and storage of every object. Fails for links
    /// that lead out of the file and for anything a recording cannot contain.
    pub(crate) fn index(&mut self) -> Result<()> {
        let mut pending = vec![(String::new(), 0)];
        let mut count = 0;
        while let Some((path, depth)) = pending.pop() {
            let group = contained(|| {
                let root = self.file.root_group();
                if path.is_empty() {
                    Ok(root)
                } else {
                    root.group(&path)
                }
            })?;
            let members = contained(|| group.link_names())?;
            count += members.len();
            if count > MAX_MEMBERS || depth > MAX_DEPTH {
                return Err("the HDF5 structure is too large for a recording".into());
            }
            for name in &members {
                if contained(|| group.link_class(name))? != LinkClass::Hard {
                    return Err("soft and external HDF5 links are not supported".into());
                }
            }
            let datasets: HashSet<_> = contained(|| group.dataset_names())?.into_iter().collect();
            let groups: HashSet<_> = contained(|| group.group_names())?.into_iter().collect();
            for name in &members {
                let child = format!("{path}/{name}");
                if groups.contains(name) {
                    pending.push((child, depth + 1));
                } else if datasets.contains(name) {
                    let dataset = contained(|| self.file.dataset(&child))?;
                    let described = Dataset::describe(child.clone(), &dataset)
                        .map_err(|error| Unreadable(format!("{child}: {error}")))?;
                    self.nodes.insert(child, Node::Dataset(described));
                } else {
                    return Err(Unreadable(format!(
                        "{child} is neither an HDF5 group nor a dataset"
                    )));
                }
            }
            self.nodes.insert(path, Node::Group { members });
        }
        Ok(())
    }

    /// The names in an indexed group, or `None` if there is no such group.
    pub(crate) fn members(&self, path: &str) -> Option<&[String]> {
        match self.nodes.get(path)? {
            Node::Group { members } => Some(members),
            Node::Dataset(_) => None,
        }
    }

    pub(crate) fn dataset(&self, path: &str) -> Option<&Dataset> {
        match self.nodes.get(path)? {
            Node::Dataset(dataset) => Some(dataset),
            Node::Group { .. } => None,
        }
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        self.nodes.contains_key(path)
    }

    pub(crate) fn attribute_names(&self, owner: Owner) -> Result<Vec<String>> {
        contained(|| match owner {
            Owner::Group(path) => self.file.root_group().group(path)?.attr_names(),
            Owner::Dataset(path) => self.file.dataset(path)?.attr_names(),
        })
    }

    pub(crate) fn attribute(&self, owner: Owner, name: &str) -> Result<Attribute> {
        let attribute = contained(|| match owner {
            Owner::Group(path) => self.file.root_group().group(path)?.attr(name),
            Owner::Dataset(path) => self.file.dataset(path)?.attr(name),
        })?;
        if contained(|| attribute.is_null())? {
            return Err("an attribute without a value".into());
        }
        Ok(Attribute {
            element: Element::of(&contained(|| attribute.datatype())?),
            shape: contained(|| attribute.shape())?,
            attribute,
        })
    }

    /// All values as stored. The caller has checked the size.
    pub(crate) fn read(&self, dataset: &Dataset) -> Result<Vec<u8>> {
        debug_assert_eq!(dataset.storage, Storage::Whole);
        contained(|| self.file.dataset(&dataset.path)?.read_raw_bytes())
    }

    /// A chunk as stored, by its place in the grid of chunks, and a mask that
    /// has bit `i` set if filter `i` was left out.
    pub(crate) fn read_chunk(&self, dataset: &Dataset, place: &[u64]) -> Result<(Vec<u8>, u32)> {
        contained(|| self.file.dataset(&dataset.path)?.read_chunk_raw_at(place))
    }
}
