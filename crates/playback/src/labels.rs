//! Short names for files of which several can have the same name.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// The name of every file, with as many of its directories as it takes to tell it
/// from all others.
pub(crate) fn labels<'a>(paths: impl Iterator<Item = &'a Path>) -> HashMap<&'a Path, String> {
    let mut labels = HashMap::new();
    let mut open: Vec<_> = paths.collect::<HashSet<_>>().into_iter().collect();
    for parts in 1.. {
        if open.is_empty() {
            break;
        }
        // Two paths with the same end also had the same shorter ones, so none of
        // the labels before can be equal to one of these.
        let ends: Vec<_> = open.iter().map(|path| end(path, parts)).collect();
        let mut counts: HashMap<&Path, usize> = HashMap::new();
        for end in &ends {
            *counts.entry(end).or_default() += 1;
        }
        open = open
            .into_iter()
            .zip(&ends)
            .filter_map(|(path, end)| {
                let is_whole = path.components().count() <= parts;
                if counts[end.as_path()] > 1 && !is_whole {
                    return Some(path);
                }
                labels.insert(path, end.to_string_lossy().into_owned());
                None
            })
            .collect();
    }
    labels
}

/// The last parts of a path.
fn end(path: &Path, parts: usize) -> PathBuf {
    let others = path.components().count().saturating_sub(parts);
    path.components().skip(others).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_as_short_as_possible_and_all_different() {
        let expected = [
            ("/data/a/one.h5", "one.h5"),
            ("/data/a/clip.h5", "data/a/clip.h5"),
            ("/more/a/clip.h5", "more/a/clip.h5"),
            ("/more/b/clip.h5", "b/clip.h5"),
            ("/data/a/two.h5", "a/two.h5"),
            ("two.h5", "two.h5"),
        ];
        // The same file can be listed again after it was replaced.
        let paths = expected.iter().chain(&expected[..2]);
        let labels = labels(paths.map(|(path, _)| Path::new(path)));
        assert_eq!(labels.len(), expected.len());
        for (path, label) in expected {
            let label: PathBuf = label.split('/').collect();
            assert_eq!(labels[Path::new(path)], label.to_string_lossy(), "{path}");
        }
    }
}
