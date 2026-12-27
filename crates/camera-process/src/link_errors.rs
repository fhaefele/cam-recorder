//! What the counters inside a camera say about its connection to the board.

use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc::channel},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{CameraError, LinkErrorRise};
use cam_recorder_model::CameraName;

use crate::{Cameras, spawn};

/// The value of each counter of one camera. It is empty for a camera without any.
///
/// The values alone say nothing. They can have risen in years on another cable.
pub type LinkErrorCounts = BTreeMap<String, Result<u64, CameraError>>;

/// The counters of each camera, or why they were not read.
pub type AllCounts = BTreeMap<CameraName, Result<LinkErrorCounts, CameraError>>;

/// Reads the counters of these cameras, and gives up after `limit`.
///
/// A reading that has begun cannot be interrupted, so its thread is returned. No other one
/// begins after the limit.
pub fn read<C: Cameras>(
    cameras: &Arc<C>,
    names: Vec<CameraName>,
    limit: Duration,
) -> (AllCounts, Option<JoinHandle<()>>) {
    let give_up = Instant::now() + limit;
    let too_late = || {
        let text = "the camera did not give its counters in time";
        Err(CameraError::failed(text))
    };
    let mut counts: AllCounts = names.iter().map(|&camera| (camera, too_late())).collect();
    let (found, finding) = channel();
    let source = Arc::clone(cameras);
    let reading = spawn("read link errors", move || {
        for camera in names {
            if Instant::now() >= give_up
                || found.send((camera, source.link_errors(camera))).is_err()
            {
                return;
            }
        }
    });
    let reading = match reading {
        Ok(reading) => reading,
        Err(error) => {
            let error = CameraError::failed(error);
            let failed = counts
                .into_keys()
                .map(|camera| (camera, Err(error.clone())));
            return (failed.collect(), None);
        }
    };
    while let Ok(found) = finding.recv_timeout(give_up.saturating_duration_since(Instant::now())) {
        counts.extend([found]);
    }
    (counts, Some(reading))
}

/// The errors between two readings, or why nothing is known about them.
pub fn between(
    earlier: Result<LinkErrorCounts, CameraError>,
    later: Result<LinkErrorCounts, CameraError>,
) -> Result<Vec<LinkErrorRise>, CameraError> {
    let (mut earlier, later) = (earlier?, later?);
    if later.is_empty() {
        let text = "the camera has no counters for errors of its connection";
        return Err(CameraError::failed(text));
    }
    let rise = |(counter, now): (String, Result<u64, CameraError>)| {
        let before = earlier.remove(&counter);
        let before = before.unwrap_or_else(|| Err(CameraError::failed("it was not there before")));
        let errors = match (before, now) {
            // They seem to begin anew together, so the others prove nothing either.
            (Ok(before), Ok(now)) if now < before => {
                return Err(CameraError::failed(format_args!(
                    "the counters of the camera began anew, {counter} fell from {before} to {now}"
                )));
            }
            (Ok(before), Ok(now)) => Ok(now - before),
            (Err(error), _) | (_, Err(error)) => Err(error),
        };
        Ok(LinkErrorRise { counter, errors })
    };
    later.into_iter().map(rise).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(counts: [(&str, Option<u64>); 2]) -> Result<LinkErrorCounts, CameraError> {
        let count = |(name, count): (&str, Option<u64>)| {
            let count = count.ok_or_else(|| CameraError::failed(format_args!("no {name}")));
            (name.to_owned(), count)
        };
        Ok(counts.into_iter().map(count).collect())
    }

    #[test]
    fn only_the_rise_of_a_counter_counts() {
        let errors = |earlier, later| {
            let rises = between(counts(earlier), counts(later)).unwrap();
            rises.into_iter().map(|rise| (rise.counter, rise.errors))
        };
        let rises = errors(
            [("a", Some(140)), ("b", Some(7))],
            [("a", Some(790)), ("b", Some(7))],
        );
        let expected = [("a".to_owned(), Ok(650)), ("b".to_owned(), Ok(0))];
        assert!(rises.eq(expected));
        // What could not be read once is unknown, and not 0.
        for (earlier, later) in [(None, Some(8)), (Some(8), None)] {
            let rises = errors(
                [("a", Some(1)), ("b", earlier)],
                [("a", Some(3)), ("b", later)],
            );
            let unknown = Err(CameraError::failed("no b"));
            assert!(rises.eq([("a".to_owned(), Ok(2)), ("b".to_owned(), unknown)]));
        }
    }

    #[test]
    fn nothing_is_known_without_counters_or_after_they_began_anew() {
        let before = || counts([("a", Some(4)), ("b", Some(90))]);
        let after = counts([("a", Some(5)), ("b", Some(2))]);
        let text = |result: Result<Vec<_>, CameraError>| result.unwrap_err().to_string();
        let fell = "the counters of the camera began anew, b fell from 90 to 2";
        assert_eq!(text(between(before(), after)), fell);
        let none = || Ok(LinkErrorCounts::new());
        assert!(text(between(none(), none())).contains("has no counters"));
        let failed = || Err(CameraError::failed("no answer"));
        assert_eq!(text(between(failed(), before())), "no answer");
        assert_eq!(text(between(before(), failed())), "no answer");
    }
}
