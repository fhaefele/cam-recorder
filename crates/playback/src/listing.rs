//! Which files of a directory are recordings, and in what order.

use std::{
    cmp::Ordering,
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

/// More files than this are not looked at.
const MAX_ENTRIES: usize = 200_000;
const MAX_RECORDINGS: usize = 10_000;
/// A directory below itself can only come from a damaged file system.
const MAX_DEPTH: usize = 64;

/// Where to look for recordings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directory {
    pub path: PathBuf,
    /// Also look into directories below, but not through links.
    pub recursive: bool,
}

/// The files that were found, and what kept others from being found.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) problem: Option<String>,
}

impl Directory {
    /// Finished recording names in playback order. Fail instead of returning
    /// part of a collection if any directory could not be fully listed.
    pub fn finished_files(&self) -> Result<Vec<PathBuf>, String> {
        let listing = self.list();
        match listing.problem {
            Some(problem) => Err(problem),
            None => Ok(listing.files),
        }
    }

    /// All finished recordings by name, in their natural order.
    pub(crate) fn list(&self) -> Listing {
        let mut listing = Listing::default();
        let mut remaining = MAX_ENTRIES;
        self.visit(&self.path, 0, &mut remaining, &mut listing);
        listing.files.sort_by(|a, b| natural_order(a, b));
        listing
    }

    fn visit(&self, path: &Path, depth: usize, remaining: &mut usize, listing: &mut Listing) {
        let mut visit = || -> io::Result<()> {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                if *remaining == 0 {
                    return Err(io::Error::other(format!(
                        "more than {MAX_ENTRIES} files, the others are not listed"
                    )));
                }
                *remaining -= 1;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    if self.recursive && depth < MAX_DEPTH {
                        self.visit(&path, depth + 1, remaining, listing);
                    }
                } else if is_finished_recording(&path) {
                    if listing.files.len() == MAX_RECORDINGS {
                        return Err(io::Error::other(format!(
                            "more than {MAX_RECORDINGS} recordings, the others are not listed"
                        )));
                    }
                    listing.files.push(path);
                }
            }
            Ok(())
        };
        if let Err(error) = visit()
            && listing.problem.is_none()
        {
            listing.problem = Some(format!("{}: {error}", path.display()));
        }
    }
}

fn is_finished_recording(path: &Path) -> bool {
    let extension = path.extension().and_then(OsStr::to_str);
    let is_recording =
        extension.is_some_and(|e| e.eq_ignore_ascii_case("h5") || e.eq_ignore_ascii_case("hdf5"));
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    is_recording && !stem.contains(".incomplete")
}

/// `clip2` comes before `clip10`, and upper and lower case count as the same.
fn natural_order(a: &Path, b: &Path) -> Ordering {
    let parts = |path: &Path| -> Vec<Vec<Part>> {
        let components = path.components();
        components
            .map(|component| split(&component.as_os_str().to_string_lossy()))
            .collect()
    };
    parts(a).cmp(&parts(b)).then_with(|| a.cmp(b))
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    /// The number of digits without leading zeros, and the digits.
    Number(usize, String),
    Text(String),
}

fn split(name: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = name;
    while let Some(first) = rest.chars().next() {
        let is_number = first.is_ascii_digit();
        let end = rest.find(|c: char| c.is_ascii_digit() != is_number);
        let (part, others) = rest.split_at(end.unwrap_or(rest.len()));
        parts.push(if is_number {
            let digits = part.trim_start_matches('0');
            Part::Number(digits.len(), digits.into())
        } else {
            Part::Text(part.to_lowercase())
        });
        rest = others;
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn names(directory: &Path, recursive: bool) -> Vec<String> {
        let directory = Directory {
            path: directory.into(),
            recursive,
        };
        let listing = directory.list();
        assert_eq!(listing.problem, None);
        let relative = listing
            .files
            .iter()
            .map(|file| file.strip_prefix(&directory.path));
        relative
            .map(|file| file.unwrap().to_string_lossy().replace('\\', "/"))
            .collect()
    }

    #[test]
    fn finished_recordings_are_listed_in_natural_order() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("b/deep")).unwrap();
        fs::create_dir(directory.path().join("folder.h5")).unwrap();
        for name in [
            "clip10.h5",
            "Clip2.H5",
            "clip1.hdf5",
            "clip3.incomplete.h5",
            "clip4.incomplete-2.h5",
            "clip5.h5.part",
            "notes.txt",
            "b/clip007.h5",
            "b/deep/clip6.h5",
        ] {
            fs::write(directory.path().join(name), "").unwrap();
        }
        assert_eq!(
            names(directory.path(), false),
            ["clip1.hdf5", "Clip2.H5", "clip10.h5"]
        );
        assert_eq!(
            names(directory.path(), true),
            [
                "b/clip007.h5",
                "b/deep/clip6.h5",
                "clip1.hdf5",
                "Clip2.H5",
                "clip10.h5"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_to_files_are_followed_but_not_links_to_directories() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("a.h5"), "").unwrap();
        symlink("a.h5", directory.path().join("b.h5")).unwrap();
        symlink(".", directory.path().join("loop")).unwrap();
        assert_eq!(names(directory.path(), true), ["a.h5", "b.h5"]);
    }

    #[test]
    fn a_missing_directory_is_reported() {
        let directory = Directory {
            path: "/does/not/exist".into(),
            recursive: true,
        };
        let problem = directory.list().problem.unwrap();
        assert!(problem.contains("exist: "), "{problem}");
    }

    proptest! {
        /// Sorting needs an order without contradictions.
        #[test]
        fn the_order_is_total(names in prop::collection::vec("[aB0-2.]{0,5}", 3)) {
            let [a, b, c] = [0, 1, 2].map(|index| Path::new(&names[index]));
            prop_assert_eq!(natural_order(a, b), natural_order(b, a).reverse());
            if natural_order(a, b).is_le() && natural_order(b, c).is_le() {
                prop_assert!(natural_order(a, c).is_le());
            }
        }
    }
}
