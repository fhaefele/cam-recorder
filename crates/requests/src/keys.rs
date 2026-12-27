//! Key events of the Kitty keyboard protocol.
//!
//! See <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>. With the features that
//! the recorder turns on, a key together with Ctrl arrives as
//! `ESC [ key : shifted key : base key ; modifiers : event u`. The other two keys may be
//! missing. Before that, and after a reset of the terminal, Ctrl+C arrives as a control
//! character.

use crate::{
    MonotonicNanos,
    csi::{Csi, CsiReader, number},
};

/// A press of the request key counts as a new one after this time without any
/// event of that key, even if its release was never reported.
///
/// A release gets lost when another window or program has the keyboard by then. Without
/// this limit the next request would be missed.
///
/// Some terminals, such as WezTerm, report the repeats of a held key as presses. They
/// normally come closer together, because the longest delay before a key repeats that
/// desktops offer is just under 2 s. If the connection stalls for longer while the key
/// is held, the next repeat counts as a new press.
const HELD_KEY_SILENCE_NS: u64 = 2_000_000_000;

/// A paste is over after this time without text, even if its end was not reported.
/// Keys do not extend it, or pressing Ctrl+C again and again would never help.
const PASTE_SILENCE_NS: u64 = 2_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Request,
    /// Ctrl+C
    Stop,
}

/// Ctrl+C from a terminal without the protocol.
const INTERRUPT: u8 = 0x03;

/// Finds the keys that mean something to the recorder.
#[derive(Debug)]
pub struct KeyReader {
    sequences: CsiReader,
    /// When the first byte of the current sequence arrived.
    began: MonotonicNanos,
    request_key: u32,
    /// The last event of the request key while it is down.
    request_key_down: Option<MonotonicNanos>,
    /// A held Ctrl+C must never confirm giving up an unfinished recording.
    stop_key_down: bool,
    /// The last text of a paste that is not over.
    pasting: Option<MonotonicNanos>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyEvent {
    Press,
    Repeat,
    Release,
}

struct Key {
    /// The lowercase letter for a letter.
    code: u32,
    /// Ctrl and no other modifier. The two locks do not matter.
    with_ctrl: bool,
    event: KeyEvent,
}

impl KeyReader {
    /// `letter` is the lowercase letter that requests a recording with Ctrl.
    pub fn new(letter: char) -> Self {
        Self {
            sequences: CsiReader::new(),
            began: MonotonicNanos(0),
            request_key: letter.into(),
            request_key_down: None,
            stop_key_down: false,
            pasting: None,
        }
    }

    /// Takes a byte that arrived at `now` and returns the key that it completes,
    /// with the time when the first byte of that key arrived.
    pub fn feed(&mut self, byte: u8, now: MonotonicNanos) -> Option<(KeyAction, MonotonicNanos)> {
        if byte == 0x1b {
            self.began = now;
        }
        self.pasting = self
            .pasting
            .filter(|&last| now.since(last) < PASTE_SILENCE_NS);
        let Some(sequence) = self.sequences.feed(byte) else {
            if byte == INTERRUPT {
                return self.pasting.is_none().then_some((KeyAction::Stop, now));
            }
            if self.sequences.is_between_sequences() {
                self.extend_paste(now);
            }
            return None;
        };
        match (sequence.parameters, sequence.last) {
            (b"200", b'~') => self.pasting = Some(now),
            (b"201", b'~') => self.pasting = None,
            _ => match Key::parse(sequence) {
                None => self.extend_paste(now),
                Some(_) if self.pasting.is_some() => {}
                Some(key) => return self.interpret(&key).map(|action| (action, self.began)),
            },
        }
        None
    }

    fn extend_paste(&mut self, now: MonotonicNanos) {
        if let Some(last) = &mut self.pasting {
            *last = now;
        }
    }

    fn interpret(&mut self, key: &Key) -> Option<KeyAction> {
        if key.code == self.request_key {
            return self.interpret_request_key(key);
        }
        if key.code != u32::from('c') {
            return None;
        }
        // Some terminals send repeated presses while a key is held. Only
        // a release can make another press a deliberate confirmation.
        if key.event == KeyEvent::Release {
            self.stop_key_down = false;
        } else if key.with_ctrl && key.event == KeyEvent::Press && !self.stop_key_down {
            self.stop_key_down = true;
            return Some(KeyAction::Stop);
        }
        None
    }

    fn interpret_request_key(&mut self, key: &Key) -> Option<KeyAction> {
        if key.event == KeyEvent::Release {
            // Whatever the modifiers, because Ctrl is often let go first.
            self.request_key_down = None;
            return None;
        }
        let is_down = self
            .request_key_down
            .is_some_and(|last| self.began.since(last) < HELD_KEY_SILENCE_NS);
        if is_down || key.event == KeyEvent::Repeat {
            if let Some(last) = &mut self.request_key_down {
                *last = self.began;
            }
            return None;
        }
        if !key.with_ctrl {
            return None;
        }
        self.request_key_down = Some(self.began);
        Some(KeyAction::Request)
    }
}

impl Key {
    /// `key[:shifted key[:base key]];modifiers[:event][;text]`
    fn parse(sequence: Csi<'_>) -> Option<Self> {
        const CTRL: u32 = 0b100;
        const LOCKS: u32 = 0b1100_0000;

        if sequence.last != b'u' {
            return None;
        }
        let mut fields = sequence.parameters.split(|&byte| byte == b';');
        let mut keys = fields.next()?.split(|&byte| byte == b':').map(number);
        let code = keys.next()??;
        // On a layout without Latin letters, the key that is there on the base layout.
        let base_code = keys.nth(1).flatten();
        let ascii = |code: u32| u8::try_from(code).ok().filter(u8::is_ascii);
        // Alacritty reports the capital letter with caps lock.
        let code = ascii(code)
            .or(base_code.and_then(ascii))
            .map_or(code, |letter| letter.to_ascii_lowercase().into());
        let mut state = fields.next()?.split(|&byte| byte == b':');
        // The protocol adds 1 to the modifiers.
        let modifiers = number(state.next()?)?.checked_sub(1)?;
        let event = match state.next() {
            None | Some(b"1") => KeyEvent::Press,
            Some(b"2") => KeyEvent::Repeat,
            Some(b"3") => KeyEvent::Release,
            Some(_) => return None,
        };
        let complete = state.next().is_none() && fields.nth(1).is_none();
        complete.then_some(Self {
            code,
            with_ctrl: modifiers & !LOCKS == CTRL,
            event,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const MS: u64 = 1_000_000;

    /// Feeds pieces with the millisecond in which each arrives.
    fn actions_at(letter: char, pieces: &[(u64, &[u8])]) -> Vec<(KeyAction, u64)> {
        let mut keys = KeyReader::new(letter);
        pieces
            .iter()
            .flat_map(|&(ms, bytes)| bytes.iter().map(move |&byte| (ms, byte)))
            .filter_map(|(ms, byte)| keys.feed(byte, MonotonicNanos(ms * MS)))
            .map(|(action, began)| (action, began.0 / MS))
            .collect()
    }

    fn actions(letter: char, bytes: &[u8]) -> Vec<KeyAction> {
        let actions = actions_at(letter, &[(0, bytes)]);
        actions.into_iter().map(|(action, _)| action).collect()
    }

    const PRESS: &[u8] = b"\x1b[114;5u";
    const REPEAT: &[u8] = b"\x1b[114;5:2u";
    const RELEASE: &[u8] = b"\x1b[114;1:3u";

    #[test]
    fn a_held_chord_requests_once_until_it_is_released() {
        let held = [PRESS, REPEAT, PRESS, REPEAT, REPEAT].concat();
        assert_eq!(actions('r', &held), [KeyAction::Request]);
        let twice = [&held, RELEASE, PRESS, RELEASE].concat();
        assert_eq!(actions('r', &twice), [KeyAction::Request; 2]);
        assert_eq!(actions('r', &[REPEAT, RELEASE].concat()), []);
    }

    #[test]
    fn a_chord_held_for_long_requests_once() {
        let mut pieces = vec![(0, PRESS)];
        pieces.extend((1..100).map(|second| (second * 1000, REPEAT)));
        // A repeat that was labelled as a press.
        pieces.push((100_000, PRESS));
        assert_eq!(actions_at('r', &pieces), [(KeyAction::Request, 0)]);
    }

    #[test]
    fn a_lost_release_does_not_cost_the_next_request() {
        let pieces = [
            (0, PRESS),
            (1000, REPEAT),
            (2999, PRESS),
            (4999, PRESS),
            (5000, PRESS),
        ];
        assert_eq!(
            actions_at('r', &pieces),
            [(KeyAction::Request, 0), (KeyAction::Request, 4999)]
        );
    }

    #[test]
    fn only_ctrl_and_the_letter_request() {
        for (sequence, requests) in [
            ("\x1b[114;5u", 1),
            ("\x1b[114;5:1u", 1),
            ("\x1b[114;69u", 1),            // with caps lock
            ("\x1b[114;197:1u", 1),         // with both locks
            ("\x1b[114:82:114;5:1;18u", 1), // with alternative keys and text
            ("\x1b[82;5u", 1),              // with caps lock in Alacritty
            ("\x1b[1082::114;5u", 1),       // Cyrillic, with the key of the base layout
            ("\x1b[1082:1050:114;5:1u", 1),
            ("\x1b[1082;5u", 0),
            ("\x1b[1082:114;5u", 0),
            ("\x1b[1082::;5u", 0),
            ("\x1b[112::114;5u", 0), // P on another Latin layout
            ("\x1b[82;6u", 0),
            ("\x1b[114u", 0),
            ("\x1b[114;1u", 0),
            ("\x1b[114;0u", 0),
            ("\x1b[114;6u", 0),  // with shift
            ("\x1b[114;7u", 0),  // with alt
            ("\x1b[114;13u", 0), // with super
            ("\x1b[114;5:4u", 0),
            ("\x1b[114;5:1:1u", 0),
            ("\x1b[114;5;1;1u", 0),
            ("\x1b[?114;5u", 0),
            ("\x1b[114;5 u", 0),
            ("\x1b[115;5u", 0),
            ("\x1b[4294967410;5u", 0),
            ("\x1b[+114;5u", 0),
            ("\x1b[114;5~", 0),
            ("\x1b[A\x1bOP\x1br\x12rR", 0),
            ("Ctrl+R 114;5u [114;5u", 0),
        ] {
            assert_eq!(
                actions('r', sequence.as_bytes()).len(),
                requests,
                "{sequence:?}"
            );
        }
    }

    #[test]
    fn ctrl_c_stops_on_every_press_only() {
        let bytes = b"\x1b[99;5u\x1b[99;5:2u\x1b[99;5:3u\x1b[99;1u\x1b[99;6u";
        assert_eq!(actions('r', bytes), [KeyAction::Stop]);
    }

    #[test]
    fn a_held_ctrl_c_cannot_confirm_abandoning_a_recording() {
        let press = &b"\x1b[99;5u"[..];
        let keys = [
            (0, press),
            (1500, press),
            (4000, press),
            (4100, b"\x1b[99;1:3u"),
            (4200, press),
        ];
        assert_eq!(
            actions_at('r', &keys),
            [(KeyAction::Stop, 0), (KeyAction::Stop, 4200)]
        );
    }

    #[test]
    fn ctrl_c_stops_with_caps_lock_and_on_other_layouts() {
        for sequence in ["\x1b[67;5u", "\x1b[1089::99;5u", "\x1b[1089:1057:99;5u"] {
            let bytes = sequence.as_bytes();
            assert_eq!(actions('r', bytes), [KeyAction::Stop], "{sequence:?}");
        }
    }

    #[test]
    fn ctrl_z_means_nothing_unless_it_requests() {
        let bytes = b"\x1b[122;5u\x1b[122;5:3u";
        assert_eq!(actions('r', bytes), []);
        assert_eq!(actions('z', bytes), [KeyAction::Request]);
    }

    #[test]
    fn the_time_is_that_of_the_first_byte() {
        let pieces: [(u64, &[u8]); 6] = [
            (3, b"\x1b"),
            (5, b"\x1b"), // starts again
            (6, b"[11"),
            (7, b"4;"),
            (8, b"5"),
            (9, b"u"),
        ];
        assert_eq!(actions_at('r', &pieces), [(KeyAction::Request, 5)]);
    }

    #[test]
    fn pasted_text_does_nothing() {
        let paste = [b"\x1b[200~", PRESS, b"\x1b[99;5u\x03 r\n\x1b[11"].concat();
        assert_eq!(actions('r', &paste), []);
        let paste_and_press = [&paste, &b"\x1b[201~"[..], PRESS].concat();
        assert_eq!(actions('r', &paste_and_press), [KeyAction::Request]);
    }

    #[test]
    fn a_paste_without_an_end_does_not_block_the_keyboard() {
        let pieces: [(u64, &[u8]); 4] = [
            (0, b"\x1b[200~abc"),
            (1000, PRESS),
            (1500, b"def\x1b[A"),
            (3500, b"\x1b[99;5u"),
        ];
        assert_eq!(actions_at('r', &pieces), [(KeyAction::Stop, 3500)]);
    }

    #[test]
    fn keys_do_not_extend_a_paste_without_an_end() {
        for ctrl_c in [&b"\x1b[99;5u"[..], b"\x03"] {
            let pieces: [(u64, &[u8]); 4] = [
                (0, b"\x1b[200~abc"),
                (1000, ctrl_c),
                (1900, ctrl_c),
                (2100, ctrl_c),
            ];
            assert_eq!(actions_at('r', &pieces), [(KeyAction::Stop, 2100)]);
        }
    }

    /// Input whose meaning is known without parsing it.
    #[derive(Clone, Debug)]
    enum Piece {
        Request(KeyAct),
        Stop,
        Noise(Vec<u8>),
        Paste(Vec<u8>),
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum KeyAct {
        Press,
        Repeat,
        Release,
    }

    fn noise() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            // Anything but the start of a sequence.
            prop::collection::vec(any::<u8>().prop_filter("escape", |b| *b != 0x1b), 0..20),
            // A sequence that the next one interrupts.
            "\x1b\\[[0-9;:]{0,80}".prop_map(String::into_bytes),
            // Other keys and answers of the terminal.
            "\x1b\\[[?<>]?[0-9;:]{0,80}[A-Za-tv-z]".prop_map(String::into_bytes),
        ]
    }

    fn piece() -> impl Strategy<Value = Piece> {
        prop_oneof![
            4 => prop_oneof![
                Just(KeyAct::Press), Just(KeyAct::Repeat), Just(KeyAct::Release)
            ].prop_map(Piece::Request),
            1 => Just(Piece::Stop),
            3 => noise().prop_map(Piece::Noise),
            1 => noise().prop_map(|mut text| {
                text.extend(PRESS);
                Piece::Paste(text)
            }),
        ]
    }

    proptest! {
        #[test]
        fn known_input_in_noise_has_its_known_meaning(
            pieces in prop::collection::vec(piece(), 0..40)
        ) {
            let mut bytes = Vec::new();
            let mut expected = Vec::new();
            let mut down = false;
            for piece in &pieces {
                match piece {
                    Piece::Request(act) => {
                        bytes.extend(match act {
                            KeyAct::Press => PRESS,
                            KeyAct::Repeat => REPEAT,
                            KeyAct::Release => RELEASE,
                        });
                        if *act == KeyAct::Press && !down {
                            expected.push(KeyAction::Request);
                        }
                        down = (down || *act == KeyAct::Press) && *act != KeyAct::Release;
                    }
                    Piece::Stop => {
                        bytes.extend(b"\x1b[99;5u\x1b[99;1:3u");
                        expected.push(KeyAction::Stop);
                    }
                    // A cut sequence and the text after it could form a key.
                    Piece::Noise(noise) => {
                        bytes.extend(noise.iter().chain(b"\x1b\x00"));
                        let stops = noise.iter().filter(|&&byte| byte == INTERRUPT);
                        expected.extend(stops.map(|_| KeyAction::Stop));
                    }
                    Piece::Paste(text) => {
                        bytes.extend(b"\x1b[200~");
                        bytes.extend(text);
                        bytes.extend(b"\x1b[201~");
                    }
                }
            }
            prop_assert_eq!(actions('r', &bytes), expected);
        }

        /// Compares with a reading of the whole input at once.
        #[test]
        fn random_bytes_stop_only_where_ctrl_c_is_spelled(
            bytes in prop::collection::vec(
                prop::sample::select(b"\x1b[99;5u:1\xff".to_vec()), 0..400
            )
        ) {
            let spelled = bytes
                .split(|&byte| byte == 0x1b)
                .skip(1)
                .filter(|text| {
                    let Some(end) = text.iter().position(|byte| *byte == b'u' || *byte == 0xff)
                    else { return false };
                    let Ok(body) = std::str::from_utf8(&text[..end]) else { return false };
                    let Some(body) = body.strip_prefix('[') else { return false };
                    let fields: Vec<&str> = body.split(';').collect();
                    text[end] == b'u'
                        && !body.contains('[')
                        && body.len() <= 64
                        && (2..=3).contains(&fields.len())
                        && fields[0].split(':').next() == Some("99")
                        && ["5", "5:1"].contains(&fields[1])
                })
                .count();
            let stops = actions('r', &bytes);
            prop_assert_eq!(stops.is_empty(), spelled == 0);
            prop_assert!(stops.len() <= spelled);
            prop_assert!(stops.iter().all(|&key| key == KeyAction::Stop));
        }

        #[test]
        fn a_press_after_random_bytes_is_understood(
            bytes in prop::collection::vec(any::<u8>(), 0..400)
        ) {
            let mut pieces: Vec<(u64, &[u8])> = vec![(0, &bytes)];
            pieces.push((10_000, PRESS));
            let actions = actions_at('r', &pieces);
            prop_assert_eq!(actions.last(), Some(&(KeyAction::Request, 10_000)));
        }
    }
}
