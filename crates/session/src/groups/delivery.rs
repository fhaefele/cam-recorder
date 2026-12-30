//! One fixed allocation per acquisition. Only the periodic timing event sorts
//! samples, without disturbing their eviction order.
use cam_recorder_events::{DeliveryTiming, GroupDuration};
use std::collections::VecDeque;

const LIMIT: usize = 256;

pub(crate) struct Window {
    period_ns: u64,
    groups: VecDeque<Sample>,
}

struct Sample {
    copy: u64,
    slot: u64,
    backlog: u64,
}

impl Window {
    pub(crate) fn new(period_ns: u64) -> Self {
        Self {
            period_ns,
            groups: VecDeque::with_capacity(LIMIT),
        }
    }

    pub(crate) fn observe(&mut self, copy: u64, slot: u64, backlog: u64) {
        if self.groups.len() == LIMIT {
            self.groups.pop_front();
        }
        self.groups.push_back(Sample {
            copy,
            slot,
            backlog,
        });
    }

    pub(crate) fn timing(&self) -> Option<DeliveryTiming> {
        let n = self.groups.len();
        if n == 0 {
            return None;
        }
        let summarize = |read: fn(&Sample) -> u64| {
            let mut times = [0; LIMIT];
            let times = &mut times[..n];
            for (time, sample) in times.iter_mut().zip(&self.groups) {
                *time = read(sample);
            }
            times.sort_unstable();
            GroupDuration {
                p50_ns: times[n.div_ceil(2) - 1],
                p99_ns: times[(99 * n).div_ceil(100) - 1],
                max_ns: times[n - 1],
                late: (n - times.partition_point(|&ns| ns <= self.period_ns)) as u64,
            }
        };
        Some(DeliveryTiming {
            groups: n as u64,
            copy: summarize(|group| group.copy),
            slot: summarize(|group| group.slot),
            backlog: summarize(|group| group.backlog),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_recent_groups_contribute_to_percentiles_and_late_counts() {
        let mut window = Window::new(100);
        assert!(window.timing().is_none());
        window.observe(999, 300, 1);
        let first = window.timing().unwrap();
        assert_eq!(first.groups, 1);
        assert_eq!(first.copy.p50_ns, 999);
        assert_eq!(first.slot.late, 1);
        assert_eq!(first.backlog.p99_ns, 1);
        for i in (1..=256).rev() {
            window.observe(i, 100, i * 2);
        }
        let full = window.timing().unwrap();
        assert_eq!(full.groups, 256);
        assert_eq!(
            full.copy,
            GroupDuration {
                p50_ns: 128,
                p99_ns: 254,
                max_ns: 256,
                late: 156
            }
        );
        assert_eq!(full.slot.max_ns, 100);
        assert_eq!(full.slot.late, 0);
        assert_eq!(full.backlog.p99_ns, 508);
        assert_eq!(full.backlog.late, 206);
        window.observe(1, 0, 0);
        assert_eq!(window.timing().unwrap().copy.max_ns, 255);
    }
}
