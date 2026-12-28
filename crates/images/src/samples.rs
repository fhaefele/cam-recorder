//! Copies between ordinary memory and the words of the shared memory.
//!
//! The other process can write to the shared memory at any time if it does not
//! keep to the rules. Every access is therefore an atomic load or store of a
//! whole word. A forbidden write can then change the samples that are read, but
//! it is no data race, and no reference to plain bytes ever claims that they
//! stay as they are.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use cam_recorder_model::PixelFormat;

pub const WORD_BYTES: usize = size_of::<u64>();

/// Stores an image as delivered by a camera, with every sample right-aligned.
///
/// `words` must cover `delivered`. Bytes after the image in its last word
/// become zero.
pub fn store(words: &[AtomicU64], delivered: &[u8], format: PixelFormat) {
    match format {
        PixelFormat::Mono8 => store_words(words, delivered, |word| word),
        // The samples of four neighbours move together. The mask removes the
        // bits that come from the next higher sample.
        PixelFormat::Mono10 => {
            store_words(words, delivered, |word| (word >> 6) & 0x03ff_03ff_03ff_03ff)
        }
        PixelFormat::Mono12 => {
            store_words(words, delivered, |word| (word >> 4) & 0x0fff_0fff_0fff_0fff)
        }
    }
}

fn store_words(words: &[AtomicU64], delivered: &[u8], convert: impl Fn(u64) -> u64) {
    let (chunks, rest) = delivered.as_chunks::<WORD_BYTES>();
    let (whole, last) = words.split_at(chunks.len());
    // Batch the source loads before the streaming stores. Each destination
    // remains a separate atomic word, including in the last partial batch.
    const BATCH: usize = 8;
    let (batches, tail) = whole.as_chunks::<BATCH>();
    let (sources, remaining) = chunks.as_chunks::<BATCH>();
    for (batch, source) in batches.iter().zip(sources) {
        let values = source.map(|chunk| convert(u64::from_le_bytes(chunk)).to_le());
        for (word, value) in batch.iter().zip(values) {
            store_uncached(word, value);
        }
    }
    for (word, chunk) in tail.iter().zip(remaining) {
        store_uncached(word, convert(u64::from_le_bytes(*chunk)).to_le());
    }
    if !rest.is_empty() {
        let mut chunk = [0; WORD_BYTES];
        chunk[..rest.len()].copy_from_slice(rest);
        store_uncached(&last[0], convert(u64::from_le_bytes(chunk)).to_le());
    }
    order_uncached_stores();
}

/// A relaxed store that does not load the old content of the memory first.
///
/// The images of one group do not fit into the caches, so loading them would only
/// use the memory a second time. The caller has to call [`order_uncached_stores`]
/// afterwards.
#[cfg(all(target_arch = "x86_64", not(miri)))]
fn store_uncached(word: &AtomicU64, value: u64) {
    // SAFETY: The address belongs to an atomic word, and the processor stores an
    // aligned word as a whole.
    unsafe {
        std::arch::asm!(
            "movnti [{word}], {value}",
            word = in(reg) word.as_ptr(),
            value = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// Without this other stores of this thread could be seen earlier, also the one that
/// says that the image is complete.
#[cfg(all(target_arch = "x86_64", not(miri)))]
fn order_uncached_stores() {
    // SAFETY: The instruction only orders stores.
    unsafe { std::arch::asm!("sfence", options(nostack, preserves_flags)) };
}

#[cfg(not(all(target_arch = "x86_64", not(miri))))]
fn store_uncached(word: &AtomicU64, value: u64) {
    word.store(value, Relaxed);
}

#[cfg(not(all(target_arch = "x86_64", not(miri))))]
fn order_uncached_stores() {}

/// Copies the stored bytes from byte `start` on until `target` is full.
///
/// Panics if `words` end before that.
pub fn load(words: &[AtomicU64], start: usize, target: &mut [u8]) {
    let bytes = |word: &AtomicU64| word.load(Relaxed).to_ne_bytes();
    let mut words = &words[start / WORD_BYTES..];
    let mut target = target;
    let skipped = start % WORD_BYTES;
    if skipped != 0 && !target.is_empty() {
        let (head, others) = target.split_at_mut(target.len().min(WORD_BYTES - skipped));
        head.copy_from_slice(&bytes(&words[0])[skipped..skipped + head.len()]);
        words = &words[1..];
        target = others;
    }
    let (chunks, tail) = target.as_chunks_mut::<WORD_BYTES>();
    let (whole, last) = words.split_at(chunks.len());
    for (chunk, word) in chunks.iter_mut().zip(whole) {
        *chunk = bytes(word);
    }
    if !tail.is_empty() {
        tail.copy_from_slice(&bytes(&last[0])[..tail.len()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn stored(delivered: &[u8], format: PixelFormat) -> Vec<AtomicU64> {
        let words: Vec<_> = (0..delivered.len().div_ceil(WORD_BYTES))
            .map(|_| AtomicU64::new(u64::MAX))
            .collect();
        store(&words, delivered, format);
        words
    }

    #[test]
    fn wide_samples_are_right_aligned_little_endian() {
        // Five samples, so that the last word is only partly used. The low bits
        // of a delivered sample carry nothing and must not reach a neighbour.
        let delivered: Vec<u8> = [0xffff_u16, 0x0040, 0x1230, 0x803f, 0xfff0]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        for (format, expected) in [
            (PixelFormat::Mono10, [1023_u16, 1, 72, 512, 1023]),
            (PixelFormat::Mono12, [4095, 4, 291, 2051, 4095]),
        ] {
            let words = stored(&delivered, format);
            let mut read = [0; 10];
            load(&words, 0, &mut read);
            let samples: Vec<u16> = read
                .chunks(2)
                .map(|pair| u16::from(pair[0]) + 256 * u16::from(pair[1]))
                .collect();
            assert_eq!(samples, expected, "{format}");
        }
    }

    #[test]
    fn batches_and_the_tail_keep_each_sample_and_zero_padding() {
        let source: Vec<u8> = (0..256).map(|i| (i * 73 + 19) as u8).collect();
        for (format, shift) in [
            (PixelFormat::Mono8, 0),
            (PixelFormat::Mono10, 6),
            (PixelFormat::Mono12, 4),
        ] {
            for length in (56..=150).step_by(format.bytes_per_sample()) {
                let input = &source[1..=length];
                let mut expected = input.to_vec();
                if shift != 0 {
                    for sample in expected.chunks_exact_mut(2) {
                        let value = u16::from_le_bytes([sample[0], sample[1]]);
                        sample.copy_from_slice(&(value >> shift).to_le_bytes());
                    }
                }
                let words = stored(input, format);
                expected.resize(words.len() * WORD_BYTES, 0);
                let mut read = vec![0xa5; expected.len()];
                load(&words, 0, &mut read);
                assert_eq!(read, expected, "{format} {length}");
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: if cfg!(miri) { 24 } else { 512 },
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn any_part_reads_back(
            (image, start, end) in proptest::collection::vec(any::<u8>(), 0..70)
                .prop_flat_map(|image| {
                    let length = image.len();
                    (Just(image), 0..=length, 0..=length)
                })
        ) {
            let (start, end) = (start.min(end), start.max(end));
            let words = stored(&image, PixelFormat::Mono8);
            let mut read = vec![0xa5; end - start];
            load(&words, start, &mut read);
            prop_assert_eq!(&read, &image[start..end]);
        }
    }

    #[test]
    #[should_panic]
    fn nothing_beyond_the_words_can_be_read() {
        load(&stored(&[7; 16], PixelFormat::Mono8), 9, &mut [0; 8]);
    }
}
