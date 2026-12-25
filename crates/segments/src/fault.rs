use cam_recorder_events::Fault;

/// Which groups a fault makes unusable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Extent {
    /// Not known. Every segment that is still here is affected.
    Unknown,
    /// This group and all later ones. This says nothing about the pairing of
    /// the groups before it.
    From { group: u64 },
    /// The pairing check failed, for any reason. All groups before `first_group`
    /// are confirmed.
    Pairing {
        first_group: u64,
        /// For `first_group` and those after it, whether the frame of every
        /// camera is known to belong to the group. The frames of a camera are
        /// kept until the first one that is not.
        on_time: Vec<Vec<bool>>,
    },
}

impl Extent {
    pub(crate) fn first_group(&self) -> Option<u64> {
        match self {
            Self::Unknown => None,
            Self::From { group } => Some(*group),
            Self::Pairing { first_group, .. } => Some(*first_group),
        }
    }

    pub(crate) fn is_usable(&self, group: u64, camera: usize) -> bool {
        let Some(offset) = self.first_group().and_then(|n| group.checked_sub(n)) else {
            return true;
        };
        let Self::Pairing { on_time, .. } = self else {
            return false;
        };
        let cameras = usize::try_from(offset).ok().and_then(|n| on_time.get(n));
        cameras
            .and_then(|cameras| cameras.get(camera))
            .is_some_and(|&on_time| on_time)
    }
}

/// What the session does about a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterFault {
    /// End an open capture and start the cameras again. A session that is
    /// already stopping goes on with that.
    Recover,
    /// End an open capture and the session.
    Stop,
    /// Fill the window of an open capture, which stays invalid, and end the
    /// session.
    FinishThenStop,
}

#[derive(Debug)]
pub(crate) struct ReportedFault {
    pub fault: Fault,
    pub first_group: Option<u64>,
}
