//! The writer and the check name every part of a recording themselves. Here both
//! are compared with the list that readers use.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use cam_recorder_recording::layout::{self, Column, DICTIONARY, Group};
use rust_hdf5::{DatatypeMessage, H5File};

use super::{
    contents::{complete, damaged},
    rig::{Rig, Setup},
};
use crate::probe::Production;

/// Values that this recorder does not know, and what is added later.
const NEVER_WRITTEN: [&str; 5] = [
    "framegrabber_buffer_count",
    "framegrabber_overflow_count",
    "trigger_acknowledgement_failures",
    "period_limit_violations",
    "validation",
];

fn is_stored_as(column: Column, kind: &DatatypeMessage) -> bool {
    match kind {
        DatatypeMessage::FixedPoint { size, signed, .. } => matches!(
            (column, size, signed),
            (Column::U64, 8, false)
                | (Column::I64, 8, true)
                | (Column::Dictionary, 4, false)
                | (Column::DictionaryTexts, 1, false)
        ),
        DatatypeMessage::FloatingPoint { size: 8, .. } => column == Column::F64,
        DatatypeMessage::Enum { .. } => column == Column::Boolean,
        DatatypeMessage::FixedString { .. } => column == Column::Text,
        _ => false,
    }
}

fn compare(file: &H5File, path: &str, group: &Group, cameras: &[&str]) {
    let stored = file.root_group().group(path).unwrap();
    let is_written = |name: &&str| !NEVER_WRITTEN.contains(name);
    let expected = group.required.iter().chain(group.optional).copied();
    let expected: BTreeSet<_> = expected.filter(is_written).collect();
    let attributes = stored.attr_names().unwrap();
    let attributes: BTreeSet<_> = attributes.iter().map(String::as_str).collect();
    assert_eq!(attributes, expected, "{path}");

    let mut expected: BTreeSet<_> = group.members.iter().chain(cameras).copied().collect();
    expected.retain(|name| is_written(name));
    let mut expected: BTreeSet<_> = expected.into_iter().map(str::to_owned).collect();
    for &(name, column) in group.columns {
        let mut check = |name: String, column| {
            let kind = file.dataset(&format!("{path}/{name}")).unwrap();
            let kind = kind.datatype().unwrap();
            assert!(is_stored_as(column, &kind), "{path}/{name}: {kind:?}");
            expected.insert(name);
        };
        check(name.to_owned(), column);
        if column == Column::Dictionary {
            check(format!("{name}{DICTIONARY}"), Column::DictionaryTexts);
        }
    }
    let members = stored.dataset_names().unwrap().into_iter();
    let members: BTreeSet<_> = members.chain(stored.group_names().unwrap()).collect();
    assert_eq!(members, expected, "{path}");
}

#[test]
fn a_recording_has_every_part_that_readers_know_and_no_other() {
    let mut rig = Rig::new(Setup::small());
    let (reservation, handoff) = damaged(&mut rig);
    let publication = rig.store_handoff(reservation, handoff, Arc::new(Production));
    let (event, _) = complete(publication);
    let file = H5File::options().no_locking();
    let file = file.open(Path::new(&event.path)).unwrap();
    let cameras = ["Camera_1", "Camera_3"];
    compare(&file, "/Video", &layout::VIDEO, &cameras);
    for (path, group) in [
        ("", &layout::RECORDING),
        ("/configuration", &layout::CONFIGURATION),
        ("/recording_trigger", &layout::TRIGGER),
        ("/rejected_triggers", &layout::REJECTIONS),
    ] {
        compare(&file, &format!("/Video/recording{path}"), group, &[]);
    }
    for camera in cameras {
        for (path, group) in [
            ("", &layout::CAMERA),
            ("/settings", &layout::SETTINGS),
            ("/timing", &layout::TIMING),
            ("/accounting", &layout::ACCOUNTING),
            ("/observations", &layout::OBSERVATIONS),
        ] {
            compare(&file, &format!("/Video/{camera}{path}"), group, &[]);
        }
    }
}
