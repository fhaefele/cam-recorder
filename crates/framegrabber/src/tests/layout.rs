use super::*;

/// Only camera 2 has the requested layout. Camera 1 needs a full setup.
fn matching_layout() -> Fake {
    let fake = Fake::new(&SERIALS);
    fake.put(1, p::REVERSE_X, false);
    fake.put(1, p::REVERSE_Y, true);
    fake.put(1, p::WIDTH, 1280);
    fake.put(1, p::HEIGHT, 512);
    fake.put(1, p::OFFSET_X, 48);
    fake.put(1, p::OFFSET_Y, 64);
    fake.put(1, p::PIXEL_FORMAT, p::PixelFormat::Mono12);
    fake
}

const LAYOUT: [&str; 7] = [
    "ReverseX",
    "ReverseY",
    "Width",
    "Height",
    "OffsetX",
    "OffsetY",
    "PixelFormat",
];

fn writes(fake: &Fake) -> Vec<String> {
    fake.state()
        .calls
        .iter()
        .filter(|call| call.starts_with("write "))
        .cloned()
        .collect()
}

#[test]
fn an_exact_layout_skips_only_that_cameras_layout_writes() {
    let original = Fake::new(&SERIALS);
    let (_, expected) = open(&original).unwrap();
    let mut full = writes(&original);
    full.retain(|call| {
        let Some(setting) = call.strip_prefix("write 1 ") else {
            return true;
        };
        !LAYOUT.contains(&setting.split_whitespace().next().unwrap())
    });

    let fake = matching_layout();
    let (_, opened) = open(&fake).unwrap();
    assert_eq!(writes(&fake), full);
    assert_eq!(opened, expected);
}

#[test]
fn any_unknown_or_changed_layout_field_requires_all_writes_and_every_final_check() {
    let original = Fake::new(&SERIALS);
    let (_, expected) = open(&original).unwrap();
    let full = writes(&original);
    let probe = matching_layout();
    open(&probe).unwrap();
    let calls = probe.state().calls.clone();
    for field in LAYOUT {
        let read = format!("read 1 {field}");
        let mut positions = calls
            .iter()
            .enumerate()
            .filter_map(|(i, call)| (*call == read).then_some(i));
        let initial = positions.next().unwrap();
        let final_check = positions.next().unwrap();
        assert!(positions.next().is_none());
        for trouble in [Trouble::Error, Trouble::OtherValue] {
            let fake = matching_layout();
            fake.state().trouble = Some((initial, trouble));
            let (_, opened) = open(&fake).unwrap();
            assert_eq!(writes(&fake), full, "{field}");
            assert_eq!(opened, expected);

            let fake = matching_layout();
            fake.state().trouble = Some((final_check, trouble));
            let failure = error(open(&fake));
            assert!(failure.released.unwrap().outputs_are_safe(), "{field}");
            assert!(fake.is_given_back());
        }
    }
}
