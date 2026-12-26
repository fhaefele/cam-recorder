//! From image rows to a stored chunk.

use std::ops::Range;

use cam_recorder_images::Image;
use libdeflater::{CompressionError, CompressionLvl, Compressor};

/// Applies the filters of the images: shuffle, deflate and Fletcher32.
///
/// It keeps its buffers, so memory is only allocated for the first chunk.
pub(super) struct Encoder {
    compressor: Compressor,
    samples: Vec<u8>,
    shuffled: Vec<u8>,
}

impl Encoder {
    /// `level` is a gzip level from 0 to 9.
    pub fn new(level: u8) -> Self {
        let level = CompressionLvl::new(level.into()).unwrap_or_default();
        Self {
            compressor: Compressor::new(level),
            samples: Vec::new(),
            shuffled: Vec::new(),
        }
    }

    /// Copies `rows` of an image and fills them up with zeros to `chunk_rows`.
    pub fn load(&mut self, image: &Image, rows: Range<usize>, chunk_rows: usize) -> &mut [u8] {
        let row_bytes = image.shape().row_bytes();
        let copied = rows.len() * row_bytes;
        self.samples.resize(chunk_rows * row_bytes, 0);
        image.copy_rows(rows, &mut self.samples[..copied]);
        self.samples[copied..].fill(0);
        &mut self.samples
    }

    /// Filters the loaded rows and replaces the contents of `stored`.
    pub fn encode(&mut self, wide: bool, stored: &mut Vec<u8>) -> Result<(), CompressionError> {
        let samples = if wide {
            shuffle(&self.samples, &mut self.shuffled);
            &self.shuffled
        } else {
            &self.samples
        };
        stored.resize(self.compressor.zlib_compress_bound(samples.len()), 0);
        let bytes = self.compressor.zlib_compress(samples, stored)?;
        stored.truncate(bytes);
        stored.extend(checksum(stored).to_le_bytes());
        Ok(())
    }
}

/// Puts the low bytes of all 16-bit samples before the high bytes.
fn shuffle(samples: &[u8], shuffled: &mut Vec<u8>) {
    shuffled.resize(samples.len(), 0);
    let (low, high) = shuffled.split_at_mut(samples.len() / 2);
    for ((sample, low), high) in samples.as_chunks::<2>().0.iter().zip(low).zip(high) {
        [*low, *high] = *sample;
    }
}

/// Fletcher32 as the HDF5 library calculates it.
///
/// Both sums are taken modulo 65535 over big-endian words, where an odd last
/// byte is the high half of a word. A sum that is a multiple of 65535 is only 0
/// if all bytes were 0, and otherwise 65535.
fn checksum(data: &[u8]) -> u32 {
    const MODULUS: u64 = 65535;
    let (mut first, mut second) = (0_u64, 0_u64);
    let mut only_zeros = true;
    let mut add = |words: &mut dyn Iterator<Item = [u8; 2]>| {
        for word in words {
            first += u64::from(u16::from_be_bytes(word));
            second += first;
        }
        only_zeros &= first == 0;
        first %= MODULUS;
        second %= MODULUS;
    };
    let (words, last) = data.as_chunks::<2>();
    for block in words.chunks(1 << 16) {
        add(&mut block.iter().copied());
    }
    add(&mut last.iter().map(|&byte| [byte, 0]));
    let represented = |sum| {
        if sum == 0 && !only_zeros {
            MODULUS
        } else {
            sum
        }
    };
    // Both are below 2^16.
    (represented(second) << 16 | represented(first)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_are_those_of_the_library() {
        for (data, expected) in [
            (&[0xff, 0xff][..], [0xff, 0xff, 0xff, 0xff]),
            (&[0, 1, 0, 2], [3, 0, 4, 0]),
            (&[1], [0, 1, 0, 1]),
            (&[0, 0, 0], [0, 0, 0, 0]),
            (&[], [0, 0, 0, 0]),
        ] {
            assert_eq!(checksum(data).to_le_bytes(), expected, "{data:?}");
        }
        // 2^17 words of 0xffff: every sum is a multiple of the modulus.
        assert_eq!(checksum(&[0xff; 1 << 18]), 0xffff_ffff);
        // The first word counts 70,000 times in the second sum.
        let mut data = vec![0; 140_000];
        data[1] = 3;
        assert_eq!(checksum(&data), ((70_000 * 3 % 65_535) << 16) | 3);
    }

    #[test]
    fn shuffling_separates_low_and_high_bytes() {
        let mut shuffled = Vec::new();
        shuffle(&[1, 2, 3, 4, 5, 6], &mut shuffled);
        assert_eq!(shuffled, [1, 3, 5, 2, 4, 6]);
    }
}
