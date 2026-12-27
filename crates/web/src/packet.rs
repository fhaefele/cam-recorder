//! Images of several cameras in one answer, so that a browser gets all of them
//! or none.
//!
//! | Bytes | Content |
//! | --- | --- |
//! | 4 | Length of the header, big-endian |
//! | as given | JSON header. `parts` holds the length of every image |
//! | rest | The images, one after the other |

use crate::response::Piece;
use serde::Serialize;
use std::fmt;

pub const MAX_PARTS: usize = 8;
const MAX_HEADER_BYTES: usize = 128 << 10;
/// For 128 MiB of samples. PNG files of noise are slightly larger than that.
const MAX_PARTS_BYTES: usize = 136 << 20;

/// The images do not fit into one packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketTooLarge;

impl fmt::Display for PacketTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the images are too large to be shown together")
    }
}

impl std::error::Error for PacketTooLarge {}

/// Builds a packet. `header` must be a JSON object without `parts`.
pub fn packet<P: Into<Piece>>(
    header: &impl Serialize,
    parts: Vec<P>,
) -> Result<Vec<Piece>, PacketTooLarge> {
    #[derive(Serialize)]
    struct Header<'a, T> {
        #[serde(flatten)]
        content: &'a T,
        parts: Vec<usize>,
    }
    let parts: Vec<Piece> = parts.into_iter().map(P::into).collect();
    let lengths: Vec<_> = parts.iter().map(|part| part.len()).collect();
    if lengths.len() > MAX_PARTS || lengths.iter().sum::<usize>() > MAX_PARTS_BYTES {
        return Err(PacketTooLarge);
    }
    let header = serde_json::to_vec(&Header {
        content: header,
        parts: lengths,
    });
    let header = header.map_err(|_| PacketTooLarge)?;
    if header.len() > MAX_HEADER_BYTES {
        return Err(PacketTooLarge);
    }
    let length = (header.len() as u32).to_be_bytes();
    let mut pieces: Vec<Piece> = vec![length.to_vec().into(), header.into()];
    pieces.extend(parts);
    Ok(pieces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_packet_is_its_header_length_header_and_images() {
        let pieces = packet(&json!({"a": 1}), vec![vec![7, 8], vec![9]]).unwrap();
        let expected = b"\0\0\0\x15{\"a\":1,\"parts\":[2,1]}\x07\x08\x09";
        assert_eq!(pieces.concat(), expected);
    }

    #[test]
    fn packets_have_fixed_limits() {
        let large = |bytes: usize| vec![0; bytes];
        let empty = json!({});
        let half = MAX_PARTS_BYTES / 2;
        assert!(packet(&empty, vec![large(half), large(half)]).is_ok());
        assert!(packet(&empty, vec![large(half), large(half + 1)]).is_err());
        assert!(packet(&empty, vec![large(0); MAX_PARTS + 1]).is_err());
        let long = json!({"text": "x".repeat(MAX_HEADER_BYTES)});
        assert!(packet(&long, vec![large(0)]).is_err());
    }
}
