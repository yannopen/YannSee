//! Binary parser for the proprietary `.vlut` format (see `VLUT_SPEC.md`).
//!
//! 32-byte header (little-endian), then the 1D LUT (shaper) and the 3D LUT,
//! both in `f32` RGBA, ready for a direct `Rgba32Float` upload.

use std::fmt;
use std::path::Path;

pub const MAGIC: &[u8; 4] = b"VLUT";
pub const VERSION: u32 = 1;
pub const HEADER_SIZE: usize = 32;
const TEXEL_BYTES: usize = 4 * 4; // RGBA f32

/// Safety bounds: reject absurd files before allocating.
const MAX_LUT1D: u32 = 1 << 16;
const MAX_LUT3D: u32 = 256;

#[derive(Debug)]
pub enum VlutError {
    Io(std::io::Error),
    TooShort,
    BadMagic,
    UnsupportedVersion(u32),
    BadSize(&'static str, u32),
    BadShaperRange(f32, f32),
    LengthMismatch { expected: usize, actual: usize },
}

impl fmt::Display for VlutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "lecture impossible : {e}"),
            Self::TooShort => write!(f, "fichier trop court pour un en-tête VLUT"),
            Self::BadMagic => write!(f, "signature invalide (attendu \"VLUT\")"),
            Self::UnsupportedVersion(v) => write!(f, "version {v} non supportée (attendu {VERSION})"),
            Self::BadSize(name, v) => write!(f, "taille {name} invalide : {v}"),
            Self::BadShaperRange(a, b) => write!(f, "plage du shaper invalide : [{a}, {b}]"),
            Self::LengthMismatch { expected, actual } => {
                write!(f, "taille de fichier incohérente : {actual} octets, attendu {expected}")
            }
        }
    }
}

impl std::error::Error for VlutError {}

/// Loaded LUT. The data stays as raw `f32` LE RGBA bytes (identical to
/// x86_64 memory), sent as is to the GPU.
#[derive(Clone)]
pub struct Vlut {
    pub name: String,
    pub lut1d_size: u32,
    pub shaper_min: f32,
    pub shaper_max: f32,
    pub lut3d_size: u32,
    pub lut1d_data: Vec<u8>,
    pub lut3d_data: Vec<u8>,
}

impl fmt::Debug for Vlut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vlut")
            .field("name", &self.name)
            .field("lut1d_size", &self.lut1d_size)
            .field("shaper", &(self.shaper_min, self.shaper_max))
            .field("lut3d_size", &self.lut3d_size)
            .finish()
    }
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn f32_at(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

impl Vlut {
    pub fn load(path: &Path) -> Result<Self, VlutError> {
        let bytes = std::fs::read(path).map_err(VlutError::Io)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Self::parse(name, &bytes)
    }

    pub fn parse(name: String, b: &[u8]) -> Result<Self, VlutError> {
        if b.len() < HEADER_SIZE {
            return Err(VlutError::TooShort);
        }
        if &b[0..4] != MAGIC {
            return Err(VlutError::BadMagic);
        }
        let version = u32_at(b, 0x04);
        if version != VERSION {
            return Err(VlutError::UnsupportedVersion(version));
        }
        let lut1d_size = u32_at(b, 0x08);
        let shaper_min = f32_at(b, 0x0C);
        let shaper_max = f32_at(b, 0x10);
        let lut3d_size = u32_at(b, 0x14);
        // 0x18..0x20: reserved, ignored.

        if !(2..=MAX_LUT1D).contains(&lut1d_size) {
            return Err(VlutError::BadSize("lut1d_size", lut1d_size));
        }
        if !(2..=MAX_LUT3D).contains(&lut3d_size) {
            return Err(VlutError::BadSize("lut3d_size", lut3d_size));
        }
        if !shaper_min.is_finite() || !shaper_max.is_finite() || shaper_max <= shaper_min {
            return Err(VlutError::BadShaperRange(shaper_min, shaper_max));
        }

        let len1d = lut1d_size as usize * TEXEL_BYTES;
        let n3 = lut3d_size as usize;
        let len3d = n3 * n3 * n3 * TEXEL_BYTES;
        let expected = HEADER_SIZE + len1d + len3d;
        if b.len() != expected {
            return Err(VlutError::LengthMismatch { expected, actual: b.len() });
        }

        Ok(Self {
            name,
            lut1d_size,
            shaper_min,
            shaper_max,
            lut3d_size,
            lut1d_data: b[HEADER_SIZE..HEADER_SIZE + len1d].to_vec(),
            lut3d_data: b[HEADER_SIZE + len1d..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(n1: u32, n3: u32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(MAGIC);
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&n1.to_le_bytes());
        v.extend_from_slice(&0.0f32.to_le_bytes());
        v.extend_from_slice(&16.0f32.to_le_bytes());
        v.extend_from_slice(&n3.to_le_bytes());
        v.extend_from_slice(&[0u8; 8]);
        let texels = n1 as usize + (n3 as usize).pow(3);
        for _ in 0..texels {
            for c in [0.5f32, 0.25, 0.125, 1.0] {
                v.extend_from_slice(&c.to_le_bytes());
            }
        }
        v
    }

    #[test]
    fn parses_valid_file() {
        let l = Vlut::parse("t".into(), &build(16, 5)).unwrap();
        assert_eq!(l.lut1d_size, 16);
        assert_eq!(l.lut3d_size, 5);
        assert_eq!(l.lut1d_data.len(), 16 * 16);
        assert_eq!(l.lut3d_data.len(), 125 * 16);
        assert_eq!(l.shaper_max, 16.0);
    }

    #[test]
    fn rejects_bad_magic_and_length() {
        let mut b = build(4, 2);
        b[0] = b'X';
        assert!(matches!(Vlut::parse("t".into(), &b), Err(VlutError::BadMagic)));
        let mut b = build(4, 2);
        b.pop();
        assert!(matches!(Vlut::parse("t".into(), &b), Err(VlutError::LengthMismatch { .. })));
    }
}
