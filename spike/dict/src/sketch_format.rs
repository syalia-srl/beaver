//! The 64-byte header that describes a sketch payload, the two sizing
//! formulas, and the refusal of anything that does not parse.
//!
//! A sketch is one BLOB: this header, then the HyperLogLog registers, then the
//! Bloom filter bits. The header is the only description of the payload; the
//! row's `capacity` and `error_rate` columns are what 2.5 wrote and are never
//! trusted over it.

use crate::{Error, Result};

pub const MAGIC: [u8; 4] = *b"BVSK";
pub const VERSION: u8 = 1;
pub const HEADER_BYTES: usize = 64;
pub const KIND_APPROX_SET: u8 = 1;

pub const FLAG_REGISTERS: u8 = 1;
pub const FLAG_FILTER: u8 = 2;
const KNOWN_FLAGS: u8 = FLAG_REGISTERS | FLAG_FILTER;

pub const HASH_SHA256_128: u8 = 1;
/// A 2.5 payload read through a re-encoded header: SHA-1 registers and MD5
/// Bloom probes. Only a legacy archive produces it; a new sketch uses
/// `HASH_SHA256_128`.
pub const HASH_LEGACY_SHA1_MD5: u8 = 2;

/// `str` and `bytes` are hashed as they are.
pub const ENCODING_RAW: u8 = 1;
/// Anything else is canonical JSON, produced by the caller before the hash.
pub const ENCODING_JSON: u8 = 2;
/// A 2.5 payload hashed the UTF-8 bytes of Python's `json.dumps` text. The
/// native hasher still takes the caller's bytes, but the tag keeps that item
/// contract distinct from both `ENCODING_RAW` and 3.0 canonical JSON.
pub const ENCODING_JSON_25: u8 = 3;

const MIN_PRECISION: u8 = 4;
const MAX_PRECISION: u8 = 18;
const MAX_PROBES: u8 = 32;

/// The shape of one sketch: everything the header records except the magic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shape {
    pub flags: u8,
    pub hash: u8,
    pub encoding: u8,
    pub m: u64,
    pub bits: u64,
    pub k: u8,
    pub capacity: u64,
    pub membership: f32,
    pub count: f32,
}

impl Shape {
    pub fn new(
        capacity: u64,
        membership: Option<f64>,
        count: Option<f64>,
        encoding: u8,
    ) -> Result<Self> {
        // The header records both dials as float32. Compute from that same
        // narrowing so a payload written before this change keeps the exact
        // geometry its header describes; the float64 caller value is not a
        // second, conflicting shape.
        let membership = membership.map(|error| error as f32);
        let count = count.map(|error| error as f32);
        let mut flags = 0;
        let (mut bits, mut k) = (0, 0);
        if let Some(error) = membership {
            flags |= FLAG_FILTER;
            if capacity == 0 {
                return Err(Error::Invalid(
                    "a filter needs a capacity above zero".into(),
                ));
            }
            (bits, k) = bloom_params(capacity, f64::from(error))?;
        }
        let mut m = 0;
        if let Some(error) = count {
            flags |= FLAG_REGISTERS;
            m = 1 << hll_precision(f64::from(error))?;
        }
        if flags == 0 {
            return Err(Error::Invalid(
                "a sketch needs membership, count, or both".into(),
            ));
        }
        let shape = Self {
            flags,
            hash: HASH_SHA256_128,
            encoding,
            m,
            bits,
            k,
            capacity: if flags & FLAG_FILTER != 0 {
                capacity
            } else {
                0
            },
            membership: membership.unwrap_or(0.0),
            count: count.unwrap_or(0.0),
        };
        shape.validate()?;
        Ok(shape)
    }

    pub fn has_filter(&self) -> bool {
        self.flags & FLAG_FILTER != 0
    }

    /// The shape 2.5 implied from its two columns: capacity and one error rate
    /// used for both the HLL precision and the Bloom sizing, with a bare
    /// payload and SHA-1/MD5 hashing.
    ///
    /// The column is a SQLite REAL (float64) and 2.5 computed both formulas
    /// from that value. Narrowing it to float32 first can move a bit by one
    /// and silently read a payload with the wrong Bloom modulus, so this
    /// constructor keeps the full float64 for the geometry and only narrows
    /// the two reporting fields that the 3.0 header stores as float32.
    pub fn legacy(capacity: u64, error_rate: f64) -> Result<Self> {
        if !(0.0 < error_rate && error_rate < 1.0) {
            return Err(invalid(format_args!("error rate {error_rate}")));
        }
        if capacity == 0 {
            return Err(Error::Invalid(
                "a filter needs a capacity above zero".into(),
            ));
        }
        let (bits, k) = bloom_params(capacity, error_rate)?;
        let shape = Self {
            flags: FLAG_REGISTERS | FLAG_FILTER,
            hash: HASH_LEGACY_SHA1_MD5,
            encoding: ENCODING_JSON_25,
            m: 1 << hll_precision(error_rate)?,
            bits,
            k,
            capacity,
            membership: error_rate as f32,
            count: error_rate as f32,
        };
        shape.validate()?;
        Ok(shape)
    }

    pub fn has_registers(&self) -> bool {
        self.flags & FLAG_REGISTERS != 0
    }

    /// The register precision, recovered from `m`, which is a power of two.
    pub fn precision(&self) -> u8 {
        self.m.trailing_zeros() as u8
    }

    fn validate(&self) -> Result<()> {
        if self.flags == 0 || self.flags & !KNOWN_FLAGS != 0 {
            return Err(invalid(format_args!("flags {:#04x}", self.flags)));
        }
        if self.hash != HASH_SHA256_128 && self.hash != HASH_LEGACY_SHA1_MD5 {
            return Err(invalid(format_args!("hash {}", self.hash)));
        }
        if self.encoding != ENCODING_RAW
            && self.encoding != ENCODING_JSON
            && self.encoding != ENCODING_JSON_25
        {
            return Err(invalid(format_args!("encoding {}", self.encoding)));
        }
        if self.has_registers() {
            let p = self.precision();
            if !(MIN_PRECISION..=MAX_PRECISION).contains(&p) || 1u64 << p != self.m {
                return Err(invalid(format_args!("{} registers", self.m)));
            }
        } else if self.m != 0 {
            return Err(invalid(format_args!(
                "{} registers without the flag",
                self.m
            )));
        }
        if self.has_filter() {
            if self.bits == 0 {
                return Err(invalid(format_args!("0 filter bits")));
            }
            if !(1..=MAX_PROBES).contains(&self.k) {
                return Err(invalid(format_args!("k is {}, expected 1 to 32", self.k)));
            }
        } else if self.bits != 0 || self.k != 0 {
            return Err(invalid(format_args!(
                "{} filter bits without the flag",
                self.bits
            )));
        }
        Ok(())
    }

    /// Bytes the payload occupies after the header.
    pub fn payload_bytes(&self) -> usize {
        self.m as usize + self.bits.div_ceil(8) as usize
    }

    pub fn bytes(&self) -> usize {
        HEADER_BYTES + self.payload_bytes()
    }

    pub fn encode<'a>(&self, registers: &'a [u8], filter: &'a [u8]) -> Result<Vec<u8>> {
        if registers.len() != self.m as usize || filter.len() != self.bits.div_ceil(8) as usize {
            return Err(invalid(format_args!(
                "payload of {} and {} bytes does not match its shape",
                registers.len(),
                filter.len()
            )));
        }
        let mut out = vec![0u8; HEADER_BYTES];
        out[0..4].copy_from_slice(&MAGIC);
        out[4] = VERSION;
        out[5] = KIND_APPROX_SET;
        out[6] = self.flags;
        out[7] = self.hash;
        out[8] = self.encoding;
        out[12..20].copy_from_slice(&self.m.to_le_bytes());
        out[20..28].copy_from_slice(&self.bits.to_le_bytes());
        out[28] = self.k;
        out[32..40].copy_from_slice(&self.capacity.to_le_bytes());
        out[40..44].copy_from_slice(&self.membership.to_le_bytes());
        out[44..48].copy_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(registers);
        out.extend_from_slice(filter);
        Ok(out)
    }
}

/// One decoded payload, borrowed from the blob.
pub struct Decoded<'a> {
    pub shape: Shape,
    pub registers: &'a [u8],
    pub filter: &'a [u8],
}

pub fn decode(bytes: &[u8]) -> Result<Decoded<'_>> {
    if bytes.len() < HEADER_BYTES {
        return Err(invalid(format_args!(
            "{} bytes is shorter than the {HEADER_BYTES}-byte header",
            bytes.len()
        )));
    }
    if bytes[0..4] != MAGIC {
        return Err(invalid(format_args!(
            "no BVSK magic, written by 2.5: run the 3.0 upgrade"
        )));
    }
    if bytes[4] != VERSION {
        return Err(invalid(format_args!(
            "version {}, expected {VERSION}",
            bytes[4]
        )));
    }
    if bytes[5] != KIND_APPROX_SET {
        return Err(invalid(format_args!(
            "kind {}, expected {KIND_APPROX_SET} (approximate set)",
            bytes[5]
        )));
    }
    if bytes[9] != 0 || bytes[29] != 0 || bytes[48..HEADER_BYTES].iter().any(|b| *b != 0) {
        return Err(invalid(format_args!("a reserved header byte is set")));
    }
    let mut m = [0u8; 8];
    m.copy_from_slice(&bytes[12..20]);
    let mut bits = [0u8; 8];
    bits.copy_from_slice(&bytes[20..28]);
    let mut capacity = [0u8; 8];
    capacity.copy_from_slice(&bytes[32..40]);
    let mut membership = [0u8; 4];
    membership.copy_from_slice(&bytes[40..44]);
    let mut count = [0u8; 4];
    count.copy_from_slice(&bytes[44..48]);

    let shape = Shape {
        flags: bytes[6],
        hash: bytes[7],
        encoding: bytes[8],
        m: u64::from_le_bytes(m),
        bits: u64::from_le_bytes(bits),
        k: bytes[28],
        capacity: u64::from_le_bytes(capacity),
        membership: f32::from_le_bytes(membership),
        count: f32::from_le_bytes(count),
    };
    shape.validate()?;
    let expected = HEADER_BYTES + shape.payload_bytes();
    if bytes.len() != expected {
        return Err(invalid(format_args!(
            "{} bytes, header and shape call for {expected}",
            bytes.len()
        )));
    }
    let mut at = HEADER_BYTES;
    let registers = &bytes[at..at + shape.m as usize];
    at += shape.m as usize;
    let filter = &bytes[at..];
    Ok(Decoded {
        shape,
        registers,
        filter,
    })
}

/// Register precision for a requested count error: `p = 2 log2(1.04/error)`,
/// clamped to 4..=18, which is 16 KiB at the default 1% and 256 KiB at 0.2%.
pub fn hll_precision(error: f64) -> Result<u8> {
    if !(error > 0.0 && error < 1.0) {
        return Err(invalid(format_args!(
            "count error {error}, expected above 0 and below 1"
        )));
    }
    let p = (2.0 * (1.04f64 / error).log2()).ceil();
    Ok(p.clamp(MIN_PRECISION as f64, MAX_PRECISION as f64) as u8)
}

/// Filter bits and probes for a capacity and a false-positive target.
pub fn bloom_params(capacity: u64, error: f64) -> Result<(u64, u8)> {
    if capacity == 0 {
        return Err(invalid(format_args!("capacity 0")));
    }
    if !(error > 0.0 && error < 1.0) {
        return Err(invalid(format_args!(
            "membership error {error}, expected above 0 and below 1"
        )));
    }
    let ln2 = std::f64::consts::LN_2;
    let bits = (-(capacity as f64) * error.ln() / (ln2 * ln2)).ceil();
    if bits > (u64::MAX / 8) as f64 {
        return Err(invalid(format_args!("{bits} filter bits do not fit")));
    }
    let k = ((bits / capacity as f64) * ln2).ceil();
    Ok((bits as u64, k.clamp(1.0, MAX_PROBES as f64) as u8))
}

/// The rate that rounding `k` up to a whole number actually delivers.
pub fn bloom_rate(bits: u64, k: u8, items: u64) -> f64 {
    if bits == 0 || items == 0 {
        return 0.0;
    }
    let per = (k as f64) * (items as f64) / (bits as f64);
    (1.0 - (-per).exp()).powi(k as i32)
}

fn invalid(args: std::fmt::Arguments<'_>) -> Error {
    Error::Invalid(format!("sketch: {args}"))
}
