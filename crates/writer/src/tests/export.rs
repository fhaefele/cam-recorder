//! One file for each kind of recording, to be read by other programs:
//!
//! ```text
//! RECORDINGS=/var/tmp/recordings cargo test -p cam-recorder-writer export -- --ignored
//! ```
//!
//! The samples follow from the frame number, see [`sample`](super::rig::sample).

use std::{env, fs, io, path::Path, sync::Arc};

use cam_recorder_events::RequestSource;
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_segments::DamageKind;

use super::{
    contents::damaged,
    rig::{Delivered, Rig, Setup, damage},
};
use crate::{
    Publication,
    probe::{Probe, Production, Step},
};

struct FullDisk;

impl Probe for FullDisk {
    fn reached(&self, step: Step) -> io::Result<()> {
        match step {
            Step::ReadyToSync => Err(io::ErrorKind::StorageFull.into()),
            _ => Ok(()),
        }
    }
}

/// Stores a segment in which the second frame after the request differs.
fn disturbed(rig: &mut Rig, deliver: impl Fn(CameraName) -> Delivered) -> Publication {
    rig.arm();
    let reservation = rig.trigger();
    rig.groups(1);
    rig.group(deliver);
    if rig.selector.is_capturing() {
        rig.groups(1);
    } else {
        rig.end();
    }
    rig.store_ended(reservation)
}

/// The only file of the run gets a directory with the name of its case.
fn export(directory: &Path, case: &str, mut rig: Rig, store: impl FnOnce(&mut Rig) -> Publication) {
    store(&mut rig);
    let files = rig.files();
    assert_eq!(files.len(), 1, "{case}: {files:?}");
    let target = directory.join(case);
    fs::create_dir(&target).unwrap();
    for name in files {
        fs::copy(rig.path(&name), target.join(name)).unwrap();
    }
}

#[test]
#[ignore = "writes files for other programs"]
fn export_recordings() {
    let directory = env::var("RECORDINGS").expect("RECORDINGS names an existing directory");
    let export = |case: &str, setup: Setup, store: &dyn Fn(&mut Rig) -> Publication| {
        export(directory.as_ref(), case, Rig::new(setup), store);
    };
    for format in PixelFormat::ALL {
        for level in [0, 4, 9] {
            let mut setup = Setup::with(format);
            setup.level = level;
            let case = format!("valid-{format}-level-{level}");
            export(&case, setup, &|rig| rig.store_with(Arc::new(Production)));
        }
    }
    let mut unequal = Setup::with(PixelFormat::Mono12);
    unequal.cameras = vec![
        (CameraName::Camera1, 32, 40),
        (CameraName::Camera2, 48, 600),
        (CameraName::Camera3, 16, 256),
        (CameraName::Camera4, 160, 8),
    ];
    export("valid-four-cameras", unequal, &|rig| {
        rig.store_with(Arc::new(Production))
    });
    let small = Setup::small;
    for kind in [
        DamageKind::Dropped,
        DamageKind::Corrupt,
        DamageKind::Incomplete,
        DamageKind::FailedBuffer,
    ] {
        let case = format!("invalid-{kind:?}").to_lowercase();
        export(&case, small(), &|rig| {
            disturbed(rig, |camera| match camera {
                CameraName::Camera1 => Delivered::Lost(damage(kind)),
                _ => Delivered::Image,
            })
        });
    }
    export("invalid-nothing-known", small(), &|rig| {
        disturbed(rig, |camera| match camera {
            CameraName::Camera1 => Delivered::Unknown(damage(DamageKind::Dropped)),
            _ => Delivered::Image,
        })
    });
    // One frame was lost and nobody reported it.
    export("invalid-gap", small(), &|rig| {
        rig.arm();
        let reservation = rig.trigger();
        rig.groups(1);
        for number in [3004, 3005] {
            rig.group(|camera| match camera {
                CameraName::Camera3 => Delivered::Numbered(number),
                _ => Delivered::Image,
            });
        }
        rig.store_ended(reservation)
    });
    export("invalid-refused-requests", small(), &|rig| {
        let (reservation, handoff) = damaged(rig);
        rig.store_handoff(reservation, handoff, Arc::new(Production))
    });
    export("invalid-acknowledgement", small(), &|rig| {
        rig.arm();
        let request = rig.request(RequestSource::FrontGpi0, "GPI 0");
        let reservation = rig.trigger_with(request, Some("the output did not switch"));
        rig.groups(3);
        rig.store_ended(reservation)
    });
    export("invalid-found-out-late", small(), &|rig| {
        let (reservation, handoff) = rig.record();
        let (slot, written) = rig.write(reservation, handoff);
        rig.fault("the board lost its clock", 0);
        rig.publish(slot, Ok(written))
    });
    export("incomplete-stopped", small(), &|rig| {
        rig.arm();
        let reservation = rig.trigger();
        rig.groups(1);
        rig.stop_capture();
        rig.store_ended(reservation)
    });
    export("incomplete-missing-frame", small(), &|rig| {
        disturbed(rig, |camera| match camera {
            CameraName::Camera1 => Delivered::Nothing,
            _ => Delivered::Image,
        })
    });
    let mut empty = small();
    empty.pre = 0;
    export("incomplete-without-images", empty, &|rig| {
        rig.arm();
        let reservation = rig.trigger();
        rig.stop_capture();
        rig.store_ended(reservation)
    });
    export("failed-full-disk", small(), &|rig| {
        rig.store_with(Arc::new(FullDisk))
    });
}
