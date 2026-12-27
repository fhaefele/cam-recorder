//! The only module that calls the HDF5 C library.
//!
//! The library is not built for threads, so every call holds its global lock.
//! Values keep the types that recordings have always had: 64-bit numbers,
//! Booleans as an enumeration, and text of a fixed number of bytes.

use std::{
    cell::Cell,
    ffi::{CStr, CString, c_uint, c_void},
    fmt, fs, io,
    os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _},
    path::Path,
    ptr,
    sync::Once,
};

use hdf5_metno_sys::{
    LOCK,
    h5::{H5dont_atexit, H5open, herr_t, hsize_t},
    h5a::{H5Aclose, H5Acreate2, H5Adelete, H5Awrite},
    h5d::{H5Dclose, H5Dcreate2, H5Dwrite, H5Dwrite_chunk},
    h5e::{H5E_DEFAULT, H5E_WALK_UPWARD, H5E_error2_t, H5Eset_auto2, H5Ewalk2},
    h5f::{
        H5F_ACC_RDWR, H5F_ACC_TRUNC, H5F_LIBVER_EARLIEST, H5F_LIBVER_LATEST, H5F_SCOPE_LOCAL,
        H5Fclose, H5Fcreate, H5Fflush, H5Fopen,
    },
    h5g::{H5Gclose, H5Gcreate_anon, H5Gcreate2, H5Gopen2},
    h5i::hid_t,
    h5l::{H5Lcreate_hard, H5Ldelete},
    h5o::H5Olink,
    h5p::{
        H5P_CLS_DATASET_CREATE, H5P_CLS_FILE_ACCESS, H5P_DEFAULT, H5Pclose, H5Pcreate,
        H5Pset_chunk, H5Pset_deflate, H5Pset_fapl_stdio, H5Pset_file_locking, H5Pset_fletcher32,
        H5Pset_libver_bounds, H5Pset_obj_track_times, H5Pset_shuffle,
    },
    h5s::{H5S_ALL, H5S_SCALAR, H5S_UNLIMITED, H5Sclose, H5Screate, H5Screate_simple},
    h5t::{
        H5T_C_S1, H5T_CSET_ASCII, H5T_CSET_UTF8, H5T_NATIVE_DOUBLE, H5T_NATIVE_INT8,
        H5T_NATIVE_INT64, H5T_NATIVE_UINT8, H5T_NATIVE_UINT32, H5T_NATIVE_UINT64, H5T_STD_U8LE,
        H5T_STD_U16LE, H5T_STR_NULLPAD, H5T_cset_t, H5Tclose, H5Tcopy, H5Tenum_create,
        H5Tenum_insert, H5Tset_cset, H5Tset_size, H5Tset_strpad,
    },
};

/// Why the library could not do something with a file.
#[derive(Debug)]
pub(crate) struct Error {
    action: String,
    cause: Cause,
}

#[derive(Debug)]
enum Cause {
    /// What the operating system said.
    System(io::Error),
    Library(String),
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot {}: ", self.action)?;
        match &self.cause {
            Cause::System(error) => error.fmt(f),
            Cause::Library(problem) => write!(f, "HDF5: {problem}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    fn library(action: &str, problem: &str) -> Self {
        Self {
            action: action.to_owned(),
            cause: Cause::Library(problem.to_owned()),
        }
    }

    /// The reason that the last failed call left. The caller holds the lock.
    fn last(action: &str) -> Self {
        unsafe extern "C" fn keep_first(
            _: c_uint,
            error: *const H5E_error2_t,
            text: *mut c_void,
        ) -> herr_t {
            // SAFETY: `Error::last` passes a pointer to a live `Option<String>`,
            // and the library passes a valid entry with a text or null.
            unsafe {
                let text = &mut *text.cast::<Option<String>>();
                let description = (*error).desc;
                if text.is_none() && !description.is_null() {
                    *text = Some(CStr::from_ptr(description).to_string_lossy().into_owned());
                }
            }
            0
        }
        let mut text: Option<String> = None;
        // SAFETY: the callback only uses `text`, which outlives the call.
        unsafe {
            H5Ewalk2(
                H5E_DEFAULT,
                H5E_WALK_UPWARD,
                Some(keep_first),
                ptr::from_mut(&mut text).cast(),
            );
        }
        let text = text.unwrap_or_else(|| "unknown error".into());
        // The library writes the error number of a system call into its text.
        let number = text.split("errno = ").nth(1).and_then(|rest| {
            let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
            digits.parse().ok()
        });
        Self {
            action: action.to_owned(),
            cause: match number {
                Some(number) => Cause::System(io::Error::from_raw_os_error(number)),
                None => Cause::Library(text),
            },
        }
    }
}

/// Runs `work` while no other thread uses the library.
fn locked<T>(work: impl FnOnce() -> T) -> T {
    static START: Once = Once::new();
    thread_local! {
        static IS_QUIET: Cell<bool> = const { Cell::new(false) };
    }
    let _lock = LOCK.lock();
    START.call_once(|| {
        // SAFETY: nothing else uses the library yet. It shall not touch files
        // when the process ends, because a failed one may still be known to it.
        unsafe {
            H5dont_atexit();
            H5open();
        }
    });
    if !IS_QUIET.replace(true) {
        // Without this the library prints errors, and it asks every thread.
        // SAFETY: no function is given, so the null pointer is never used.
        unsafe { H5Eset_auto2(H5E_DEFAULT, None, ptr::null_mut()) };
    }
    work()
}

fn check(status: herr_t, action: &str) -> Result<()> {
    if status < 0 {
        Err(Error::last(action))
    } else {
        Ok(())
    }
}

/// An open object of the library.
struct Id {
    id: hid_t,
    close: unsafe extern "C" fn(hid_t) -> herr_t,
}

impl Id {
    /// Takes the result of a call that opens something. The caller holds the
    /// lock.
    fn new(id: hid_t, close: unsafe extern "C" fn(hid_t) -> herr_t, action: &str) -> Result<Self> {
        if id < 0 {
            Err(Error::last(action))
        } else {
            Ok(Self { id, close })
        }
    }

    /// Closing can write to the file and fail.
    fn close(self, action: &str) -> Result<()> {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: the ID is open, and `ManuallyDrop` keeps `drop` from closing
        // it a second time. The library gives it up even if it reports an error.
        locked(|| check(unsafe { (this.close)(this.id) }, action))
    }
}

impl Drop for Id {
    fn drop(&mut self) {
        // SAFETY: the ID is open and belongs to this value.
        locked(|| unsafe { (self.close)(self.id) });
    }
}

fn name(text: &str, action: &str) -> Result<CString> {
    CString::new(text).map_err(|_| Error::library(action, "a name contains a zero byte"))
}

/// The value of an attribute.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Value<'a> {
    Integer(i64),
    Integers(&'a [i64]),
    Real(f64),
    Boolean(bool),
    Text(&'a str),
}

/// The values of a one-dimensional dataset.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Column<'a> {
    Bytes(&'a [u8]),
    Codes(&'a [u32]),
    Unsigned(&'a [u64]),
    Signed(&'a [i64]),
    Real(&'a [f64]),
    Boolean(&'a [bool]),
}

/// The type of a value.
enum Type {
    /// One of the library.
    Known(hid_t),
    Own(Id),
}

impl Type {
    fn id(&self) -> hid_t {
        match self {
            Self::Known(id) => *id,
            Self::Own(id) => id.id,
        }
    }
}

/// Text of `bytes` bytes, filled up with zeros. The caller holds the lock.
fn text_type(bytes: usize, characters: H5T_cset_t, action: &str) -> Result<Type> {
    // SAFETY: the calls get IDs that are open and no pointers.
    unsafe {
        let text = Id::new(H5Tcopy(*H5T_C_S1), H5Tclose, action)?;
        check(H5Tset_size(text.id, bytes), action)?;
        check(H5Tset_strpad(text.id, H5T_STR_NULLPAD), action)?;
        check(H5Tset_cset(text.id, characters), action)?;
        Ok(Type::Own(text))
    }
}

/// The caller holds the lock.
fn boolean_type(action: &str) -> Result<Type> {
    // SAFETY: the names end with a zero byte, and the values have the size of
    // the base type.
    unsafe {
        let boolean = Id::new(H5Tenum_create(*H5T_NATIVE_INT8), H5Tclose, action)?;
        for (name, value) in [(c"FALSE", 0_i8), (c"TRUE", 1)] {
            let value = ptr::from_ref(&value).cast();
            check(H5Tenum_insert(boolean.id, name.as_ptr(), value), action)?;
        }
        Ok(Type::Own(boolean))
    }
}

/// The caller holds the lock.
fn space(shape: &[u64], largest: Option<&[u64]>, action: &str) -> Result<Id> {
    // SAFETY: both pointers lead to as many numbers as the rank says, or are
    // null where the library allows it.
    unsafe {
        let id = if shape.is_empty() {
            H5Screate(H5S_SCALAR)
        } else {
            let largest = largest.map_or(ptr::null(), <[u64]>::as_ptr);
            H5Screate_simple(shape.len() as i32, shape.as_ptr(), largest)
        };
        Id::new(id, H5Sclose, action)
    }
}

/// An HDF5 file that is open for writing.
///
/// Dropping it closes it, but only [`File::close`] tells whether everything was
/// written.
pub(crate) struct File(Id);

impl File {
    /// Empties an existing file and makes it an HDF5 file that every version of
    /// the library can read.
    pub fn create(path: &Path) -> Result<Self> {
        let action = "create the file";
        Self::with(path, action, |path, access| {
            // SAFETY: the path ends with a zero byte and the property list is
            // open.
            unsafe { H5Fcreate(path, H5F_ACC_TRUNC, H5P_DEFAULT, access) }
        })
    }

    /// Opens a file to change it. It does not need a name.
    pub fn open(file: &fs::File) -> Result<Self> {
        let action = "open the file again";
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        Self::with(path.as_ref(), action, |path, access| {
            // SAFETY: as in `create`. The usual driver would ask the system
            // for the real path behind this one, and there is none.
            unsafe {
                if H5Pset_fapl_stdio(access) < 0 {
                    return -1;
                }
                H5Fopen(path, H5F_ACC_RDWR, access)
            }
        })
    }

    fn with(
        path: &Path,
        action: &str,
        open: impl FnOnce(*const std::ffi::c_char, hid_t) -> hid_t,
    ) -> Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| Error::library(action, "the path contains a zero byte"))?;
        locked(|| {
            // SAFETY: the property list is open during the calls.
            let access = unsafe {
                let access = Id::new(H5Pcreate(*H5P_CLS_FILE_ACCESS), H5Pclose, action)?;
                let (low, high) = (H5F_LIBVER_EARLIEST, H5F_LIBVER_LATEST);
                check(H5Pset_libver_bounds(access.id, low, high), action)?;
                // A reader that locks the file must not make the recorder fail.
                check(H5Pset_file_locking(access.id, 0, 1), action)?;
                access
            };
            Id::new(open(path.as_ptr(), access.id), H5Fclose, action).map(Self)
        })
    }

    /// Creates a group from its complete path. The groups above it exist.
    pub fn create_group(&self, path: &str) -> Result<Group> {
        let action = format!("create {path}");
        let path = name(path, &action)?;
        locked(|| {
            // SAFETY: the file is open and the path ends with a zero byte.
            let id = unsafe {
                H5Gcreate2(
                    self.0.id,
                    path.as_ptr(),
                    H5P_DEFAULT,
                    H5P_DEFAULT,
                    H5P_DEFAULT,
                )
            };
            Id::new(id, H5Gclose, &action).map(Group)
        })
    }

    /// Creates a group that is lost if [`Group::enter`] does not give it a name.
    pub fn create_unnamed_group(&self) -> Result<Group> {
        let action = "create a group";
        locked(|| {
            // SAFETY: the file is open.
            let id = unsafe { H5Gcreate_anon(self.0.id, H5P_DEFAULT, H5P_DEFAULT) };
            Id::new(id, H5Gclose, action).map(Group)
        })
    }

    pub fn group(&self, path: &str) -> Result<Group> {
        let action = format!("open {path}");
        let path = name(path, &action)?;
        locked(|| {
            // SAFETY: the file is open and the path ends with a zero byte.
            let id = unsafe { H5Gopen2(self.0.id, path.as_ptr(), H5P_DEFAULT) };
            Id::new(id, H5Gclose, &action).map(Group)
        })
    }

    /// Where the values of a dataset that is stored in one piece begin in the
    /// file.
    #[cfg(test)]
    pub fn dataset_position(&self, path: &str) -> Result<u64> {
        use hdf5_metno_sys::h5d::{H5Dget_offset, H5Dopen2};
        let action = format!("find {path}");
        let path = name(path, &action)?;
        locked(|| {
            // SAFETY: the file is open and the path ends with a zero byte.
            unsafe {
                let id = H5Dopen2(self.0.id, path.as_ptr(), H5P_DEFAULT);
                let dataset = Id::new(id, H5Dclose, &action)?;
                Ok(H5Dget_offset(dataset.id))
            }
        })
    }

    /// Writes everything that the library still holds, so that the file can be
    /// read as it is now if the program ends or the disk is full later.
    pub fn flush(&self) -> Result<()> {
        // SAFETY: the file is open.
        let status = || unsafe { H5Fflush(self.0.id, H5F_SCOPE_LOCAL) };
        locked(|| check(status(), "write the structure of the file"))
    }

    /// Writes everything that the library still holds and closes the file.
    /// Groups and datasets have to be closed before.
    pub fn close(self) -> Result<()> {
        self.0.close("complete the file")
    }
}

pub(crate) struct Group(Id);

impl Group {
    pub fn set(&self, name: &str, value: Value) -> Result<()> {
        set_attribute(&self.0, name, value)
    }

    /// Replaces the value of an existing attribute, also by a longer one.
    pub fn replace(&self, attribute: &str, value: Value) -> Result<()> {
        self.remove_attribute(attribute)?;
        self.set(attribute, value)
    }

    pub fn remove_attribute(&self, attribute: &str) -> Result<()> {
        let action = format!("remove the attribute {attribute}");
        let attribute = name(attribute, &action)?;
        // SAFETY: the group is open and the name ends with a zero byte.
        let status = || unsafe { H5Adelete(self.0.id, attribute.as_ptr()) };
        locked(|| check(status(), &action))
    }

    /// Removes a member. Its values are gone if it has no other name.
    pub fn remove(&self, member: &str) -> Result<()> {
        let action = format!("remove {member}");
        let member = name(member, &action)?;
        // SAFETY: as in `remove_attribute`.
        let status = || unsafe { H5Ldelete(self.0.id, member.as_ptr(), H5P_DEFAULT) };
        locked(|| check(status(), &action))
    }

    /// Makes this group a member of `parent`.
    pub fn enter(&self, parent: &Self, member: &str) -> Result<()> {
        let action = format!("add {member}");
        let member = name(member, &action)?;
        // SAFETY: both groups are open and the name ends with a zero byte.
        let status = || unsafe {
            H5Olink(
                self.0.id,
                parent.0.id,
                member.as_ptr(),
                H5P_DEFAULT,
                H5P_DEFAULT,
            )
        };
        locked(|| check(status(), &action))
    }

    pub fn write(&self, name: &str, column: Column) -> Result<Dataset> {
        let action = format!("write {name}");
        locked(|| {
            let (count, kind, values): (_, _, *const c_void) = match column {
                Column::Bytes(v) => (v.len(), Type::Known(*H5T_NATIVE_UINT8), v.as_ptr().cast()),
                Column::Codes(v) => (v.len(), Type::Known(*H5T_NATIVE_UINT32), v.as_ptr().cast()),
                Column::Unsigned(v) => {
                    (v.len(), Type::Known(*H5T_NATIVE_UINT64), v.as_ptr().cast())
                }
                Column::Signed(v) => (v.len(), Type::Known(*H5T_NATIVE_INT64), v.as_ptr().cast()),
                Column::Real(v) => (v.len(), Type::Known(*H5T_NATIVE_DOUBLE), v.as_ptr().cast()),
                Column::Boolean(v) => (v.len(), boolean_type(&action)?, v.as_ptr().cast()),
            };
            self.dataset(name, &kind, &[count as u64], values, &action)
        })
    }

    /// Writes texts that all take as many bytes as the longest.
    pub fn write_texts<T: AsRef<str>>(&self, name: &str, texts: &[T]) -> Result<Dataset> {
        self.fixed_texts(name, texts, &[texts.len() as u64])
    }

    /// Writes a dataset that is one text.
    pub fn write_text(&self, name: &str, text: &str) -> Result<Dataset> {
        self.fixed_texts(name, &[text], &[])
    }

    fn fixed_texts<T: AsRef<str>>(
        &self,
        name: &str,
        texts: &[T],
        shape: &[u64],
    ) -> Result<Dataset> {
        let action = format!("write {name}");
        let lengths = texts.iter().map(|text| text.as_ref().len());
        let width = lengths.max().unwrap_or(0).max(1);
        let mut bytes = Vec::with_capacity(width * texts.len());
        for text in texts {
            let end = bytes.len() + width;
            bytes.extend_from_slice(text.as_ref().as_bytes());
            bytes.resize(end, 0);
        }
        locked(|| {
            let kind = text_type(width, H5T_CSET_UTF8, &action)?;
            self.dataset(name, &kind, shape, bytes.as_ptr().cast(), &action)
        })
    }

    /// Creates a dataset that is stored in one piece, and writes it. `values`
    /// leads to as many values of `kind` as `shape` says. The caller holds the
    /// lock.
    fn dataset(
        &self,
        name: &str,
        kind: &Type,
        shape: &[u64],
        values: *const c_void,
        action: &str,
    ) -> Result<Dataset> {
        let name = self::name(name, action)?;
        let space = space(shape, None, action)?;
        // SAFETY: all IDs are open. The callers of this private function pass
        // slices whose elements have the type and number that the IDs describe,
        // and the library only reads them during the call.
        unsafe {
            let creation = creation_properties(action)?;
            let id = H5Dcreate2(
                self.0.id,
                name.as_ptr(),
                kind.id(),
                space.id,
                H5P_DEFAULT,
                creation.id,
                H5P_DEFAULT,
            );
            let dataset = Id::new(id, H5Dclose, action)?;
            if !shape.contains(&0) {
                let written =
                    H5Dwrite(dataset.id, kind.id(), H5S_ALL, H5S_ALL, H5P_DEFAULT, values);
                check(written, action)?;
            }
            Ok(Dataset(dataset))
        }
    }

    /// Gives a dataset of this group a second name in it. Paths are relative.
    pub fn link(&self, target: &str, link: &str) -> Result<()> {
        self.link_from(self, target, link)
    }

    /// Makes a member of another group also one of this group.
    pub fn share(&self, other: &Self, member: &str) -> Result<()> {
        self.link_from(other, member, member)
    }

    fn link_from(&self, other: &Self, target: &str, link: &str) -> Result<()> {
        let action = format!("link {link} to {target}");
        let (target, link) = (name(target, &action)?, name(link, &action)?);
        // SAFETY: both groups are open and the names end with a zero byte.
        let status = || unsafe {
            H5Lcreate_hard(
                other.0.id,
                target.as_ptr(),
                self.0.id,
                link.as_ptr(),
                H5P_DEFAULT,
                H5P_DEFAULT,
            )
        };
        locked(|| check(status(), &action))
    }

    /// Creates the dataset `images` without images.
    pub fn create_images(&self, layout: &ImageLayout) -> Result<Images> {
        let action = "create the images";
        let shape = [layout.images, layout.height, layout.width];
        // A chunk must not be larger than the largest shape.
        let rows = if layout.images == 0 {
            H5S_UNLIMITED
        } else {
            layout.images
        };
        let largest = [rows, layout.height, layout.width];
        let chunk = [1, layout.chunk_rows, layout.width];
        locked(|| {
            let space = space(&shape, Some(&largest), action)?;
            // SAFETY: all IDs are open, and the chunk has the three dimensions
            // that the rank says.
            unsafe {
                let kind = if layout.wide {
                    *H5T_STD_U16LE
                } else {
                    *H5T_STD_U8LE
                };
                let creation = creation_properties(action)?;
                check(H5Pset_chunk(creation.id, 3, chunk.as_ptr()), action)?;
                check(H5Pset_shuffle(creation.id), action)?;
                let level = c_uint::from(layout.compression_level);
                check(H5Pset_deflate(creation.id, level), action)?;
                check(H5Pset_fletcher32(creation.id), action)?;
                let id = H5Dcreate2(
                    self.0.id,
                    c"images".as_ptr(),
                    kind,
                    space.id,
                    H5P_DEFAULT,
                    creation.id,
                    H5P_DEFAULT,
                );
                Id::new(id, H5Dclose, action).map(Images)
            }
        })
    }
}

/// The caller holds the lock.
fn creation_properties(action: &str) -> Result<Id> {
    // SAFETY: the calls get IDs that are open and no pointers.
    unsafe {
        let creation = Id::new(H5Pcreate(*H5P_CLS_DATASET_CREATE), H5Pclose, action)?;
        // Without times, equal recordings are equal files.
        check(H5Pset_obj_track_times(creation.id, 0), action)?;
        Ok(creation)
    }
}

fn set_attribute(owner: &Id, attribute: &str, value: Value) -> Result<()> {
    let action = format!("write the attribute {attribute}");
    let attribute = name(attribute, &action)?;
    // An empty text is stored as one zero byte, because no type has no bytes.
    let text = match value {
        Value::Text("") => "\0",
        Value::Text(text) => text,
        _ => "",
    };
    locked(|| {
        let count = [match value {
            Value::Integers(values) => values.len() as u64,
            _ => 1,
        }];
        let (kind, shape, bytes): (_, &[u64], *const c_void) = match &value {
            Value::Integer(value) => (
                Type::Known(*H5T_NATIVE_INT64),
                &[],
                ptr::from_ref(value).cast(),
            ),
            Value::Integers(values) => (
                Type::Known(*H5T_NATIVE_INT64),
                &count,
                values.as_ptr().cast(),
            ),
            Value::Real(value) => (
                Type::Known(*H5T_NATIVE_DOUBLE),
                &[],
                ptr::from_ref(value).cast(),
            ),
            Value::Boolean(value) => (boolean_type(&action)?, &[], ptr::from_ref(value).cast()),
            Value::Text(_) => {
                let kind = text_type(text.len(), H5T_CSET_ASCII, &action)?;
                (kind, &[], text.as_ptr().cast())
            }
        };
        let space = space(shape, None, &action)?;
        // SAFETY: all IDs are open, the name ends with a zero byte, and `bytes`
        // leads to as many values of `kind` as `shape` says.
        unsafe {
            let id = H5Acreate2(
                owner.id,
                attribute.as_ptr(),
                kind.id(),
                space.id,
                H5P_DEFAULT,
                H5P_DEFAULT,
            );
            let attribute = Id::new(id, H5Aclose, &action)?;
            check(H5Awrite(attribute.id, kind.id(), bytes), &action)
        }
    })
}

/// A dataset that is completely written.
pub(crate) struct Dataset(Id);

impl Dataset {
    pub fn set(&self, name: &str, value: Value) -> Result<()> {
        set_attribute(&self.0, name, value)
    }
}

/// How the images of one camera are stored.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImageLayout {
    pub images: u64,
    pub height: u64,
    pub width: u64,
    /// The rows of a chunk. It is as wide as an image.
    pub chunk_rows: u64,
    /// Samples have 16 bits instead of 8.
    pub wide: bool,
    pub compression_level: u8,
}

/// The images of one camera.
pub(crate) struct Images(Id);

impl Images {
    /// Stores a chunk whose filters were already applied. `row` is the first
    /// row of the chunk.
    pub fn write_chunk(&self, image: u64, row: u64, stored: &[u8]) -> Result<()> {
        let offset: [hsize_t; 3] = [image, row, 0];
        let action = "write images";
        // SAFETY: the dataset is open and has three dimensions, and the library
        // only reads `stored` during the call.
        let status = || unsafe {
            H5Dwrite_chunk(
                self.0.id,
                H5P_DEFAULT,
                0,
                offset.as_ptr(),
                stored.len(),
                stored.as_ptr().cast(),
            )
        };
        locked(|| check(status(), action))
    }

    pub fn close(self) -> Result<()> {
        self.0.close("complete the images")
    }
}
