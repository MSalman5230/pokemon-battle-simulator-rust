//! Fast deterministic hashing for maps keyed by short identifiers.

use std::hash::{BuildHasherDefault, Hasher};

/// Word-at-a-time multiplicative hashing. Lookups by short ids such as move,
/// item, and ability names dominate. Map iteration order is never relied on.
#[derive(Default, Clone, Copy)]
pub struct FastHasher(u64);

pub type FastBuildHasher = BuildHasherDefault<FastHasher>;

const K: u64 = 0xf135_7aea_2e62_a9c5;

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.0 = (self.0.rotate_left(26) ^ u64::from_le_bytes(*chunk)).wrapping_mul(K);
        }
        if !rest.is_empty() {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.0 = (self.0.rotate_left(26) ^ u64::from_le_bytes(word)).wrapping_mul(K);
        }
    }

    #[inline]
    fn write_u8(&mut self, byte: u8) {
        self.0 = (self.0.rotate_left(26) ^ u64::from(byte)).wrapping_mul(K);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.0 = (self.0.rotate_left(26) ^ value as u64).wrapping_mul(K);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}
