/// The comparison of generated pulses with delivered frames after the pulses
/// were stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Audit {
    /// Every camera delivered one frame per pulse, which confirms all groups.
    Agreed,
    /// Pulses and frames differ. The text says how.
    Mismatch(String),
    /// There was no comparison or it proved nothing. The text says why.
    Inconclusive(String),
}

/// What is known about the groups of one acquisition.
#[derive(Debug, Default)]
pub(crate) struct Pairing {
    /// All groups before this one are confirmed.
    confirmed: u64,
    faulty_from: Option<u64>,
    audit: Option<Audit>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    /// A later group or the audit will tell.
    Open,
    Closed {
        /// Why the groups cannot be trusted, unless a reported fault says it.
        objection: Option<String>,
    },
}

impl Pairing {
    pub fn confirm(&mut self, groups: u64) {
        self.confirmed = self.confirmed.max(groups);
    }

    /// Every group before `first_group` is confirmed, none from there on.
    pub fn fail(&mut self, first_group: u64) {
        let first_group = self.faulty_from.map_or(first_group, |n| n.min(first_group));
        self.faulty_from = Some(first_group);
        self.confirm(first_group);
    }

    /// The first audit counts.
    pub fn end(&mut self, audit: Audit) {
        self.audit.get_or_insert(audit);
    }

    /// Whether all groups before `end` are paired correctly.
    pub fn proof(&self, end: u64) -> Proof {
        let closed = |objection| Proof::Closed { objection };
        if self.faulty_from.is_some_and(|first| end > first) {
            return closed(None);
        }
        match &self.audit {
            // A known fault explains the mismatch, and `end` lies before it.
            Some(Audit::Mismatch(text)) if self.faulty_from.is_none() => closed(Some(format!(
                "Frame Trigger correspondence is refuted: {text}"
            ))),
            _ if end <= self.confirmed => closed(None),
            Some(Audit::Agreed) => closed(None),
            Some(Audit::Mismatch(text) | Audit::Inconclusive(text)) => closed(Some(format!(
                "Frame Trigger correspondence could not be confirmed: {text}"
            ))),
            None => Proof::Open,
        }
    }
}
