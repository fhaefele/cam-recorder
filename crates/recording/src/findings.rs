//! What is wrong with a recording.

use std::{collections::BTreeMap, fmt};

/// Damaged files can have a problem in every row.
const MAX_FINDINGS: usize = 64;
const MAX_CHARACTERS: usize = 2048;

/// What a problem means for the use of a recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Impact {
    /// Something could not be checked. Nothing contradicts the recording.
    Note,
    /// The file is damaged or contradicts itself, but every image that can be
    /// read is the right one.
    Evidence,
    /// The images are the right ones as well, but the file contradicts itself about
    /// the numbers, the times or the settings of their frames. Nothing can be
    /// proven with these.
    Frames,
    /// It is not certain which images these are, so they must not be shown.
    Images,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub impact: Impact,
    /// The part of the file, empty for the file as a whole.
    pub place: String,
    pub problem: String,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.place.is_empty() {
            write!(f, "{}: ", self.place)?;
        }
        f.write_str(&self.problem)
    }
}

/// The first problems of a file and the number of the others.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Findings {
    kept: Vec<Finding>,
    omitted_errors: u64,
    omitted_notes: u64,
    /// The first one of each kind, also if it was omitted.
    first: BTreeMap<Impact, Finding>,
}

impl Findings {
    pub fn iter(&self) -> std::slice::Iter<'_, Finding> {
        self.kept.iter()
    }

    /// Everything above a note.
    pub fn errors(&self) -> impl Iterator<Item = &Finding> {
        self.iter().filter(|finding| finding.impact > Impact::Note)
    }

    pub fn notes(&self) -> impl Iterator<Item = &Finding> {
        self.iter().filter(|finding| finding.impact == Impact::Note)
    }

    pub fn omitted_errors(&self) -> u64 {
        self.omitted_errors
    }

    pub fn omitted_notes(&self) -> u64 {
        self.omitted_notes
    }

    /// The first finding with [`Impact::Images`], also if it was omitted.
    pub fn against_images(&self) -> Option<&Finding> {
        self.first.get(&Impact::Images)
    }

    /// The first finding with [`Impact::Frames`], also if it was omitted.
    pub fn against_frames(&self) -> Option<&Finding> {
        self.first.get(&Impact::Frames)
    }

    pub(crate) fn add(&mut self, impact: Impact, place: &str, problem: impl fmt::Display) {
        let is_note = impact == Impact::Note;
        let alike = if is_note {
            self.notes().count()
        } else {
            self.errors().count()
        };
        let keep = alike < MAX_FINDINGS;
        if !keep {
            let omitted = if is_note {
                &mut self.omitted_notes
            } else {
                &mut self.omitted_errors
            };
            *omitted += 1;
        }
        let is_first = !self.first.contains_key(&impact);
        if !keep && !is_first {
            return;
        }
        let finding = Finding {
            impact,
            place: shortened(place.to_owned()),
            problem: shortened(problem.to_string()),
        };
        if is_first {
            self.first.insert(impact, finding.clone());
        }
        if keep {
            self.kept.push(finding);
        }
    }
}

fn shortened(mut text: String) -> String {
    if let Some((end, _)) = text.char_indices().nth(MAX_CHARACTERS) {
        text.truncate(end);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flood_of_problems_keeps_the_first_ones_and_the_verdicts() {
        let mut findings = Findings::default();
        findings.add(Impact::Note, "first", "cannot be checked");
        for row in 0..70 {
            findings.add(Impact::Evidence, "row", row);
        }
        assert!(findings.against_images().is_none());
        findings.add(Impact::Images, "camera", "é".repeat(3000));
        findings.add(Impact::Images, "camera", "later");
        findings.add(Impact::Frames, "camera", "numbers");

        assert_eq!(findings.notes().count(), 1);
        assert_eq!(findings.errors().count(), 64);
        assert_eq!(findings.errors().last().unwrap().to_string(), "row: 63");
        assert_eq!(findings.omitted_errors(), 9);
        let decisive = findings.against_images().unwrap();
        assert_eq!(decisive.problem, "é".repeat(2048));
        assert_eq!(findings.against_frames().unwrap().problem, "numbers");
    }
}
