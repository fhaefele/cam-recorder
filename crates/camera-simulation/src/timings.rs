//! One row per call that copies a group into the recorder's image pool.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
};

use cam_recorder_camera_process::DeliveryTiming;
use cam_recorder_camera_protocol::Frame;
use cam_recorder_model::CameraName;

use crate::Board;

#[derive(Debug, Default)]
struct Row {
    capture: u64,
    timing: DeliveryTiming,
    // Pending frames when this one was taken and empty polls since the previous one.
    pressure: [[u64; 2]; 4],
    // Cumulative losses and gaps before this image.
    losses: [[u64; 2]; 4],
    // Frame number, transfer and receipt in nanoseconds. Frame numbers start at 1.
    images: [[u64; 3]; 4],
}

// 600 seconds at 210 Hz plus startup and shutdown, under 42 MB.
#[derive(Debug)]
pub(crate) struct Timings<const LIMIT: usize = 140_000> {
    cameras: usize,
    rows: Vec<Row>,
    omitted: u64,
    invalid: u64,
    pressure: [[u64; 2]; 4],
}

impl<const LIMIT: usize> Timings<LIMIT> {
    pub fn new(cameras: usize) -> Self {
        Self {
            cameras,
            rows: Vec::with_capacity(LIMIT),
            omitted: 0,
            invalid: 0,
            pressure: [[0; 2]; 4],
        }
    }

    pub fn arrived(&mut self, camera: CameraName, waiting: usize, polls: u64) {
        self.pressure[camera as usize] = [waiting as u64, polls];
    }

    pub fn record(
        &mut self,
        capture: u64,
        timing: DeliveryTiming,
        frames: &BTreeMap<CameraName, Frame>,
    ) {
        if self.rows.len() == LIMIT {
            self.omitted += 1;
            return;
        }
        let mut row = Row {
            capture,
            timing,
            pressure: std::mem::take(&mut self.pressure),
            ..Row::default()
        };
        let last = self.rows.last();
        let DeliveryTiming {
            requested,
            started,
            ended,
            retries,
            last_retry,
            finishing,
            finished,
        } = timing;
        let retries_valid = if retries == 0 {
            last_retry == 0
        } else {
            (requested..=started).contains(&last_retry)
        };
        let mut valid = requested <= started
            && started <= ended
            && ended <= finishing
            && finishing <= finished
            && retries_valid
            && last.is_none_or(|last| last.timing.finished <= requested)
            && !frames.is_empty()
            && frames.len() == self.cameras;
        let previous = last.filter(|last| last.capture == capture);
        for (&camera, frame) in frames {
            let Frame::Delivered(image) = frame else {
                valid = false;
                continue;
            };
            let index = camera as usize;
            let [number, transfer, receipt] = previous.map_or([0; 3], |last| last.images[index]);
            // All cameras start together at 1 and must advance once per copy.
            valid &= number.checked_add(1) == Some(image.number)
                && image.lost == 0
                && image.missing_before == 0
                && transfer < image.transferred_ns
                && receipt < image.received.0
                && image.transferred_ns <= image.received.0
                && image.received.0 <= requested;
            row.losses[index] = [image.lost, image.missing_before];
            row.images[index] = [image.number, image.transferred_ns, image.received.0];
        }
        self.invalid += u64::from(!valid);
        self.rows.push(row);
    }

    pub fn save(self, board: &Path) -> io::Result<()> {
        let state = Board::read(board)?;
        if !state.closed || !state.is_safe() {
            return Err(io::Error::other("simulated board not safely closed"));
        }
        let file = File::create_new(board.with_file_name("timings.csv"))?;
        let mut out = BufWriter::with_capacity(64 * 1024, file);
        write!(out, "capture,slot_request_ns,copy_start_ns,copy_end_ns")?;
        for name in CameraName::ALL {
            let camera = name.as_str();
            write!(
                out,
                ",{camera}_id,{camera}_transfer_ns,{camera}_received_ns"
            )?;
        }
        write!(
            out,
            ",no_grant_waits,last_retry_ns,finish_start_ns,finished_ns"
        )?;
        for name in CameraName::ALL {
            let camera = name.as_str();
            write!(
                out,
                ",{camera}_queued,{camera}_empty_polls,{camera}_lost,{camera}_missing"
            )?;
        }
        writeln!(out)?;
        for row in &self.rows {
            let t = row.timing;
            write!(
                out,
                "{},{},{},{}",
                row.capture, t.requested, t.started, t.ended
            )?;
            for image in row.images {
                match image {
                    [0, 0, 0] => write!(out, ",,,")?,
                    [id, transfer, received] => write!(out, ",{id},{transfer},{received}")?,
                }
            }
            write!(
                out,
                ",{},{},{},{}",
                t.retries, t.last_retry, t.finishing, t.finished
            )?;
            for ([waiting, polls], [lost, missing]) in row.pressure.into_iter().zip(row.losses) {
                write!(out, ",{waiting},{polls},{lost},{missing}")?;
            }
            writeln!(out)?;
        }
        let complete = !self.rows.is_empty() && self.omitted == 0 && self.invalid == 0;
        writeln!(
            out,
            "# rows={} omitted={} invalid={} complete={}",
            self.rows.len(),
            self.omitted,
            self.invalid,
            u8::from(complete)
        )?;
        out.flush()?;
        if !complete {
            return Err(io::Error::other("incomplete or inconsistent timing trial"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_camera_protocol::{FrameFacts, MonotonicNanos};
    use cam_recorder_model::CameraName::{Camera1, Camera4};
    use std::{fs, time::Duration};

    fn timing(requested: u64, started: u64, ended: u64) -> DeliveryTiming {
        DeliveryTiming {
            requested,
            started,
            ended,
            finishing: ended,
            finished: ended,
            ..DeliveryTiming::default()
        }
    }

    fn image(number: u64, transferred_ns: u64, received: u64) -> Frame {
        Frame::Delivered(FrameFacts {
            number,
            transferred_ns,
            received: MonotonicNanos(received),
            waited: Duration::ZERO,
            missing_before: 0,
            lost: 0,
        })
    }

    #[test]
    fn copy_timings_count_every_omission_without_growing() {
        let directory = tempfile::tempdir().unwrap();
        let board = directory.path().join("board");
        fs::write(&board, "closed\n").unwrap();
        let mut timings = Timings::<1>::new(1);
        let frames = BTreeMap::from([(Camera1, image(1, 10, 11))]);
        for _ in 0..3 {
            timings.record(1, timing(12, 13, 14), &frames);
        }
        assert!(timings.save(&board).is_err());
        let csv = fs::read_to_string(directory.path().join("timings.csv")).unwrap();
        assert_eq!(csv.lines().count(), 3);
        assert!(csv.ends_with("# rows=1 omitted=2 invalid=0 complete=0\n"));
    }

    #[test]
    fn copy_timings_reject_unmatched_images_and_reversed_clocks() {
        let directory = tempfile::tempdir().unwrap();
        let board = directory.path().join("board");
        fs::write(&board, "closed\n").unwrap();
        for (frame, request, start, end) in [
            (Frame::Missing, 12, 13, 14),
            (image(2, 10, 11), 12, 13, 14),
            (image(1, 11, 10), 12, 13, 14),
            (image(1, 10, 13), 12, 13, 14),
            (image(1, 10, 11), 13, 12, 14),
            (image(1, 10, 11), 12, 14, 13),
        ] {
            let mut timings = Timings::<1>::new(2);
            let frames = BTreeMap::from([(Camera1, image(1, 10, 11)), (Camera4, frame)]);
            timings.record(1, timing(request, start, end), &frames);
            assert_eq!(timings.invalid, 1);
        }
        let mut timings = Timings::<2>::new(1);
        for id in [1, 3] {
            let at = id * 10;
            let frames = BTreeMap::from([(Camera4, image(id, at, at + 1))]);
            timings.record(1, timing(at + 2, at + 3, at + 4), &frames);
        }
        assert!(timings.save(&board).is_err());
        let csv = fs::read_to_string(directory.path().join("timings.csv")).unwrap();
        assert!(csv.contains(",3,30,31,"));
        assert!(csv.ends_with("# rows=2 omitted=0 invalid=1 complete=0\n"));
    }

    #[test]
    fn copy_timings_keep_pressure_and_waits_with_the_right_frame() {
        let mut timings = Timings::<2>::new(1);
        timings.arrived(Camera4, 2, 8);
        let mut first = timing(12, 18, 19);
        first.retries = 2;
        first.last_retry = 17;
        timings.record(1, first, &BTreeMap::from([(Camera4, image(1, 10, 11))]));
        let mut second = timing(22, 23, 24);
        second.finishing = 25;
        timings.record(1, second, &BTreeMap::from([(Camera4, image(2, 20, 21))]));
        assert_eq!(timings.rows[0].pressure[3], [2, 8]);
        assert_eq!(timings.rows[1].pressure[3], [0, 0]);
        assert_eq!(timings.invalid, 1);
    }

    #[test]
    fn copy_timings_require_safe_close_and_a_new_file() {
        let directory = tempfile::tempdir().unwrap();
        let board = directory.path().join("board");
        let path = directory.path().join("timings.csv");
        let save = || {
            let mut timings = Timings::<1>::new(1);
            let frames = BTreeMap::from([(Camera1, image(1, 10, 11))]);
            timings.record(1, timing(12, 13, 14), &frames);
            timings.save(&board)
        };
        for state in [
            "pulses off\n",
            "acknowledgement high\nclosed\n",
            "pulses on\nclosed\n",
        ] {
            fs::write(&board, state).unwrap();
            assert!(save().is_err());
            assert!(!path.exists());
        }
        fs::write(&board, "closed\n").unwrap();
        fs::write(&path, "earlier trial").unwrap();
        assert_eq!(save().unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(path).unwrap(), "earlier trial");
    }
}
