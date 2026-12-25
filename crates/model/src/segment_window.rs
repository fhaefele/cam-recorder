use std::fmt;

/// How many frames a Recording Segment keeps before and from its trigger on.
///
/// It holds at least one post-trigger frame and at most
/// [`SegmentWindow::MAX_FRAMES`] frames in total.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SegmentWindow {
    pre_trigger_frames: u32,
    post_trigger_frames: u32,
}

impl SegmentWindow {
    pub const MAX_FRAMES: u32 = 100_000;

    pub fn new(
        pre_trigger_frames: u32,
        post_trigger_frames: u32,
    ) -> Result<Self, InvalidSegmentWindow> {
        let total = pre_trigger_frames.checked_add(post_trigger_frames);
        if post_trigger_frames == 0 || total.is_none_or(|total| total > Self::MAX_FRAMES) {
            return Err(InvalidSegmentWindow {
                pre_trigger_frames,
                post_trigger_frames,
            });
        }
        Ok(Self {
            pre_trigger_frames,
            post_trigger_frames,
        })
    }

    pub const fn pre_trigger_frames(self) -> u32 {
        self.pre_trigger_frames
    }

    pub const fn post_trigger_frames(self) -> u32 {
        self.post_trigger_frames
    }

    pub const fn total_frames(self) -> u32 {
        self.pre_trigger_frames + self.post_trigger_frames
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidSegmentWindow {
    pub pre_trigger_frames: u32,
    pub post_trigger_frames: u32,
}

impl fmt::Display for InvalidSegmentWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid window of {} pre-trigger and {} post-trigger frames, \
             expected at least one post-trigger frame and at most {} frames in total",
            self.pre_trigger_frames,
            self.post_trigger_frames,
            SegmentWindow::MAX_FRAMES
        )
    }
}

impl std::error::Error for InvalidSegmentWindow {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_is_bounded_and_never_empty() {
        let window = SegmentWindow::new(99_997, 3).unwrap();
        assert_eq!(window.total_frames(), SegmentWindow::MAX_FRAMES);
        assert!(SegmentWindow::new(0, 1).is_ok());
        for (pre, post) in [(99_997, 4), (5, 0), (u32::MAX, 2)] {
            assert!(SegmentWindow::new(pre, post).is_err(), "{pre} + {post}");
        }
    }
}
