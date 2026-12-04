//! An approximate set: a HyperLogLog over the members and a Bloom filter over
//! the same bytes, in one blob. The value knows nothing about SQLite; the
//! manager in `sketch_db.rs` owns the arena, the revision and the flush.
//!
//! Identity is the bytes the caller hands in. The header records whether those
//! bytes were raw or canonical JSON, and a merge across encodings is refused.

use crate::legacy_hash;
use crate::sketch_format::{
    Decoded, ENCODING_JSON, ENCODING_RAW, HASH_LEGACY_SHA1_MD5, Shape, bloom_rate, decode,
};
use crate::{Error, Result};
use sha2::{Digest, Sha256};

/// What a new sketch is created with. Both errors are optional; at least one
/// must be present.
#[derive(Debug, Clone, Copy)]
pub struct SketchOptions {
    pub capacity: u64,
    pub membership: Option<f64>,
    pub count: Option<f64>,
    pub encoding: u8,
    /// How many pending addends may wait for the file before a flush.
    pub flush_every: u64,
    /// True when the caller named the shape, so opening a sketch that already
    /// exists with other parameters is refused instead of silently reused.
    pub explicit: bool,
}

impl Default for SketchOptions {
    fn default() -> Self {
        Self {
            capacity: 1_000_000,
            membership: Some(0.01),
            count: Some(0.01),
            encoding: ENCODING_RAW,
            flush_every: 10_000,
            explicit: false,
        }
    }
}

impl SketchOptions {
    pub fn count_only(count: f64) -> Self {
        Self {
            membership: None,
            count: Some(count),
            ..Default::default()
        }
    }

    pub fn membership_only(capacity: u64, membership: f64) -> Self {
        Self {
            capacity,
            membership: Some(membership),
            count: None,
            ..Default::default()
        }
    }

    pub fn json(mut self) -> Self {
        self.encoding = ENCODING_JSON;
        self
    }

    /// The reviewed wire only opens raw-byte sketches.
    pub fn is_raw(&self) -> bool {
        self.encoding == ENCODING_RAW
    }

    /// The caller named the shape, so an existing sketch with other parameters
    /// is an error rather than a silent reuse.
    pub fn explicit(mut self) -> Self {
        self.explicit = true;
        self
    }

    /// How many pending addends may wait for the file before a flush.
    pub fn flushing_every(mut self, addends: u64) -> Self {
        self.flush_every = addends.max(1);
        self
    }
}

/// One sketch in memory.
#[derive(Debug, Clone)]
pub struct Sketch {
    shape: Shape,
    registers: Vec<u8>,
    filter: Vec<u8>,
}

impl Sketch {
    pub fn new(options: SketchOptions) -> Result<Self> {
        let shape = Shape::new(
            options.capacity,
            options.membership,
            options.count,
            options.encoding,
        )?;
        Ok(Self {
            registers: vec![0u8; shape.m as usize],
            filter: vec![0u8; shape.bits.div_ceil(8) as usize],
            shape,
        })
    }

    pub(crate) fn empty_like(&self) -> Self {
        Self {
            shape: self.shape,
            registers: vec![0; self.registers.len()],
            filter: vec![0; self.filter.len()],
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let Decoded {
            shape,
            registers,
            filter,
        } = decode(bytes)?;
        Ok(Self {
            shape,
            registers: registers.to_vec(),
            filter: filter.to_vec(),
        })
    }

    /// Read a bare 2.5 payload through the shape its two columns describe.
    /// The bytes are not reinterpreted under SHA-256: membership uses the MD5
    /// the 2.5 writer used, and the count uses the stored registers.
    pub(crate) fn from_legacy(capacity: u64, error_rate: f64, bytes: &[u8]) -> Result<Self> {
        let shape = Shape::legacy(capacity, error_rate)?;
        if bytes.len() != shape.payload_bytes() {
            return Err(Error::Invalid(format!(
                "2.5 sketch payload is {} bytes; capacity {capacity} and error rate {error_rate} call for {}",
                bytes.len(),
                shape.payload_bytes()
            )));
        }
        let split = shape.m as usize;
        Ok(Self {
            shape,
            registers: bytes[..split].to_vec(),
            filter: bytes[split..].to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.shape
            .encode(&self.registers, &self.filter)
            .expect("the value always matches its own shape")
    }

    pub fn shape(&self) -> Shape {
        self.shape
    }

    pub fn has_filter(&self) -> bool {
        self.shape.has_filter()
    }

    pub fn has_registers(&self) -> bool {
        self.shape.has_registers()
    }

    /// Fold the item into both structures under the hash this payload uses.
    pub fn add(&mut self, item: &[u8]) {
        if self.shape.hash == HASH_LEGACY_SHA1_MD5 {
            let sha = legacy_hash::sha1(item);
            let mut digest = [0u8; 16];
            digest.copy_from_slice(&sha[..16]);
            self.add_registers(&digest);
            self.add_filter(&legacy_hash::md5(item), false);
            return;
        }
        let digest = digest(item);
        self.add_registers(&digest);
        self.add_filter(&digest, true);
    }

    fn add_registers(&mut self, digest: &[u8; 16]) {
        if self.shape.has_registers() {
            let (register, rank) = rank_of(digest, self.shape.precision());
            let slot = &mut self.registers[register];
            if rank > *slot {
                *slot = rank;
            }
        }
    }

    fn add_filter(&mut self, digest: &[u8; 16], or_one: bool) {
        if self.shape.has_filter() {
            let (h1, h2) = bases(digest, or_one);
            let legacy = self.shape.hash == HASH_LEGACY_SHA1_MD5;
            for probe in 0..self.shape.k as u64 {
                let bit = if legacy {
                    legacy_probe_bit(h1, h2, probe, self.shape.bits)
                } else {
                    probe_bit(h1, h2, probe, self.shape.bits)
                };
                self.filter[(bit / 8) as usize] |= 1 << (bit % 8);
            }
        }
    }

    /// `false` only when no bit was ever set for this item; the filter never
    /// reports a miss for something it holds. A counter-only sketch cannot
    /// answer, and says so instead of guessing.
    pub fn contains(&self, item: &[u8]) -> Result<bool> {
        if !self.shape.has_filter() {
            return Err(no_part("membership"));
        }
        let (h1, h2) = if self.shape.hash == HASH_LEGACY_SHA1_MD5 {
            bases(&legacy_hash::md5(item), false)
        } else {
            bases(&digest(item), true)
        };
        let legacy = self.shape.hash == HASH_LEGACY_SHA1_MD5;
        Ok((0..self.shape.k as u64).all(|probe| {
            let bit = if legacy {
                legacy_probe_bit(h1, h2, probe, self.shape.bits)
            } else {
                probe_bit(h1, h2, probe, self.shape.bits)
            };
            self.filter[(bit / 8) as usize] & (1 << (bit % 8)) != 0
        }))
    }

    /// The estimated number of distinct items: linear counting while the
    /// registers are mostly empty, the raw estimator after that.
    pub fn count(&self) -> Result<u64> {
        if !self.shape.has_registers() {
            return Err(no_part("count"));
        }
        let m = self.shape.m as f64;
        let mut zeros = 0u64;
        let mut sum = 0.0f64;
        let table = inverse_powers();
        for rank in &self.registers {
            if *rank == 0 {
                zeros += 1;
            }
            sum += table[(*rank as usize).min(table.len() - 1)];
        }
        let mut estimate = alpha(self.shape.m) * m * m / sum;
        if zeros > 0 && estimate <= 2.5 * m {
            estimate = m * (m / zeros as f64).ln();
        }
        Ok(if self.shape.hash == HASH_LEGACY_SHA1_MD5 {
            // 2.5 wrote `int(E)`; a legacy archive must read back exactly the
            // count 2.5 reported, not the rounded one a new sketch uses.
            estimate as u64
        } else {
            estimate.round() as u64
        })
    }

    /// The share of filter bits set, which is what the next false positive
    /// follows.
    pub fn fill(&self) -> f64 {
        if self.shape.bits == 0 {
            return 0.0;
        }
        let set: u64 = self
            .filter
            .iter()
            .map(|byte| byte.count_ones() as u64)
            .sum();
        set as f64 / self.shape.bits as f64
    }

    /// True when the count has passed what the filter was sized for, or, for a
    /// counter with no filter, when half its bits are set.
    pub fn saturated(&self) -> bool {
        if self.shape.has_registers() {
            return matches!(self.count(), Ok(n) if n > self.shape.capacity);
        }
        self.fill() > 0.5
    }

    /// The false-positive rate the filter is at right now.
    pub fn false_positive_rate(&self) -> f64 {
        let items = match self.count() {
            Ok(n) if n > 0 => n,
            _ => self.shape.capacity,
        };
        bloom_rate(self.shape.bits, self.shape.k, items)
    }

    /// Fold the other sketch into this one: OR over the filter, maximum per
    /// register. Both are the exact union of what the two had seen.
    pub fn merge(&mut self, other: &Sketch) -> Result<()> {
        let (a, b) = (self.shape, other.shape);
        if (a.flags, a.hash, a.encoding, a.m, a.bits, a.k)
            != (b.flags, b.hash, b.encoding, b.m, b.bits, b.k)
        {
            return Err(Error::Invalid(format!(
                "cannot merge sketches of different shapes: {} registers, {} bits, k={}, \
                 encoding {} against {} registers, {} bits, k={}, encoding {}",
                a.m, a.bits, a.k, a.encoding, b.m, b.bits, b.k, b.encoding
            )));
        }
        for (slot, value) in self.registers.iter_mut().zip(&other.registers) {
            if value > slot {
                *slot = *value;
            }
        }
        for (slot, value) in self.filter.iter_mut().zip(&other.filter) {
            *slot |= *value;
        }
        Ok(())
    }

    /// The encoding the bytes in this sketch were hashed under, so a caller can
    /// refuse to mix.
    pub fn encoding(&self) -> u8 {
        self.shape.encoding
    }
}

fn digest(item: &[u8]) -> [u8; 16] {
    let full = Sha256::digest(item);
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

fn bases(digest: &[u8; 16], or_one: bool) -> (u64, u64) {
    let mut low = [0u8; 8];
    let mut high = [0u8; 8];
    low.copy_from_slice(&digest[..8]);
    high.copy_from_slice(&digest[8..]);
    let second = u64::from_le_bytes(high);
    (
        u64::from_le_bytes(low),
        if or_one { second | 1 } else { second },
    )
}

fn probe_bit(h1: u64, h2: u64, probe: u64, bits: u64) -> u64 {
    h1.wrapping_add(probe.wrapping_mul(h2)) % bits
}

/// 2.5's Python computed `(h1 + probe * h2) % bits` with unbounded integers.
/// A u64 sum can wrap for MD5 halves, which would move the probe. The u128
/// form keeps the exact value Python reduced.
fn legacy_probe_bit(h1: u64, h2: u64, probe: u64, bits: u64) -> u64 {
    ((h1 as u128 + probe as u128 * h2 as u128) % bits as u128) as u64
}

/// The register an item falls in and its leading-zero rank, capped at what a
/// 64-bit word can carry.
pub(crate) fn rank_of(digest: &[u8; 16], precision: u8) -> (usize, u8) {
    let mut word = [0u8; 8];
    word.copy_from_slice(&digest[..8]);
    let x = u64::from_le_bytes(word);
    let register = (x & ((1u64 << precision) - 1)) as usize;
    let tail = x >> precision;
    let rank = if tail == 0 {
        64 - precision + 1
    } else {
        tail.trailing_zeros() as u8 + 1
    };
    (register, rank)
}

fn alpha(m: u64) -> f64 {
    match m {
        16 => 0.673,
        32 => 0.697,
        64 => 0.709,
        _ => 0.7213 / (1.0 + 1.079 / m as f64),
    }
}

/// `2^-rank` for every rank a register can hold. A table because `powi` inside
/// the 16k-register loop cost 300 µs against the 20 µs of the loop itself.
fn inverse_powers() -> &'static [f64; 66] {
    static TABLE: std::sync::OnceLock<[f64; 66]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0.0f64; 66];
        for (rank, slot) in table.iter_mut().enumerate() {
            *slot = 2.0f64.powi(-(rank as i32));
        }
        table
    })
}

fn no_part(part: &str) -> Error {
    Error::Invalid(format!(
        "this sketch has no {part}: create it with that part enabled"
    ))
}
