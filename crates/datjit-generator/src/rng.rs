//! Deterministic hierarchical RNG with domain-separated substreams and seeded UUID v4.

use rand::{Rng, RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;
use uuid::Uuid;

const GOLDEN_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
const SUBSTREAM_SALT: u64 = 0xDA3E_39CB_94B9_5BDB;
const FNV_OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

/// Deterministic RNG wrapping `ChaCha8Rng` with domain-separated hierarchical
/// substreams.
///
/// Calling [`SeededRng::substream`] derives a fresh child RNG from this stream's
/// immutable seed identity and the provided `label` without mutating or drawing
/// from the parent stream.
#[derive(Debug, Clone)]
pub struct SeededRng {
    inner: ChaCha8Rng,
    seed_lo: u64,
    seed_hi: u64,
}

impl SeededRng {
    /// Construct a deterministic root RNG from a 64-bit seed.
    pub fn new(seed: u64) -> Self {
        let lo = seed;
        let hi = seed ^ GOLDEN_GAMMA;
        Self::from_pair(lo, hi)
    }

    fn from_pair(lo: u64, hi: u64) -> Self {
        let mut seed_bytes = [0u8; 32];
        seed_bytes[0..8].copy_from_slice(&lo.to_le_bytes());
        seed_bytes[8..16].copy_from_slice(&hi.to_le_bytes());
        seed_bytes[16..24].copy_from_slice(&splitmix64(lo ^ 0xBF58_476D_1CE4_E5B9).to_le_bytes());
        seed_bytes[24..32].copy_from_slice(&splitmix64(hi ^ 0x94D0_49BB_1331_11EB).to_le_bytes());
        Self {
            inner: ChaCha8Rng::from_seed(seed_bytes),
            seed_lo: lo,
            seed_hi: hi,
        }
    }

    /// Derive a deterministic domain-separated child RNG for `label`.
    ///
    /// Repeated calls with the same `label` on the same parent yield identical
    /// child streams without advancing the parent RNG.
    pub fn substream(&self, label: &str) -> Self {
        let mut hash = FNV_OFFSET_BASIS;
        for byte in self.seed_lo.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        for byte in self.seed_hi.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        for byte in label.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        let child_lo = splitmix64(hash);
        let child_hi = splitmix64(hash ^ SUBSTREAM_SALT);
        Self::from_pair(child_lo, child_hi)
    }
}

impl RngCore for SeededRng {
    fn next_u32(&mut self) -> u32 {
        self.inner.next_u32()
    }

    fn next_u64(&mut self) -> u64 {
        self.inner.next_u64()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.inner.fill_bytes(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.inner.try_fill_bytes(dest)
    }
}

/// Generate a deterministic RFC 4122 version-4 UUID from `rng`.
pub fn random_uuid_v4(rng: &mut impl Rng) -> Uuid {
    let mut bytes = [0u8; 16];
    rng.fill_bytes(&mut bytes);
    // Version 4 (0100xxxx)
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    // RFC 4122 variant (10xxxxxx)
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    Uuid::from_bytes(bytes)
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(GOLDEN_GAMMA);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_seeded_rng_determinism() {
        let mut r1 = SeededRng::new(42);
        let mut r2 = SeededRng::new(42);
        let seq1: Vec<u64> = (0..10).map(|_| r1.next_u64()).collect();
        let seq2: Vec<u64> = (0..10).map(|_| r2.next_u64()).collect();
        assert_eq!(seq1, seq2);

        let mut r3 = SeededRng::new(43);
        let seq3: Vec<u64> = (0..10).map(|_| r3.next_u64()).collect();
        assert_ne!(seq1, seq3);
    }

    #[test]
    fn test_substream_domain_separation_and_stability() {
        let root = SeededRng::new(12345);
        let mut a1 = root.substream("entity:User");
        let mut a2 = root.substream("entity:User");
        let mut b = root.substream("entity:Order");

        assert_eq!(a1.next_u64(), a2.next_u64());
        assert_ne!(a1.next_u64(), b.next_u64());

        // Hierarchical nesting is also deterministic and distinct
        let mut r0 = root.substream("entity:User").substream("row:0");
        let mut r1 = root.substream("entity:User").substream("row:1");
        assert_ne!(r0.next_u64(), r1.next_u64());
    }

    #[test]
    fn test_random_uuid_v4_rfc4122_and_deterministic() {
        let mut r1 = SeededRng::new(99);
        let mut r2 = SeededRng::new(99);
        for _ in 0..10 {
            let u1 = random_uuid_v4(&mut r1);
            let u2 = random_uuid_v4(&mut r2);
            assert_eq!(u1, u2);
            assert_eq!(u1.get_version_num(), 4);
            let bytes = u1.as_bytes();
            assert_eq!(bytes[6] >> 4, 4);
            assert_eq!(bytes[8] >> 6, 2);
        }
    }
}
