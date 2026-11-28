// SPDX-License-Identifier: Elastic-2.0
//! Embedding cache keyed by the SHA-1 of the embedded text.
//!
//! Binary layout (little-endian), written by
//! `bench/longmemeval/embed_openai.py`:
//!
//! ```text
//! b"BAMBEMB1"  u32 dims  u64 count  count × ( [u8; 20] sha1  f32 × dims )
//! ```

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

pub const MAGIC: &[u8; 8] = b"BAMBEMB1";

#[derive(Debug, Default)]
pub struct Embeddings {
    dims: usize,
    map: HashMap<[u8; 20], Vec<f32>>,
}

fn parse_hex(h: &str) -> Option<[u8; 20]> {
    if h.len() != 40 {
        return None;
    }
    let mut out = [0u8; 20];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

impl Embeddings {
    #[cfg(test)]
    pub fn with_dims(dims: usize) -> Self {
        Embeddings {
            dims,
            map: HashMap::new(),
        }
    }

    pub fn dims(&self) -> usize {
        self.dims
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn get_hex(&self, h: &str) -> Option<&[f32]> {
        self.map.get(&parse_hex(h)?).map(Vec::as_slice)
    }

    #[cfg(test)]
    pub fn insert_hex(&mut self, h: &str, v: Vec<f32>) -> Result<()> {
        let k = parse_hex(h).context("bad hash")?;
        if v.len() != self.dims {
            bail!("expected {} dims, got {}", self.dims, v.len());
        }
        self.map.insert(k, v);
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut f = std::io::BufReader::new(std::fs::File::open(path)?);
        Self::read(&mut f)
    }

    pub fn read(r: &mut impl Read) -> Result<Self> {
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic).context("reading header")?;
        if &magic != MAGIC {
            bail!("not a Bamboo embedding cache (bad magic)");
        }
        let mut b4 = [0u8; 4];
        r.read_exact(&mut b4)?;
        let dims = u32::from_le_bytes(b4) as usize;
        if dims == 0 || dims > 8192 {
            bail!("implausible dimension count {dims}");
        }
        let mut b8 = [0u8; 8];
        r.read_exact(&mut b8)?;
        let count = u64::from_le_bytes(b8);
        let mut map = HashMap::with_capacity(usize::try_from(count).unwrap_or(0).min(1 << 24));
        let mut key = [0u8; 20];
        let mut buf = vec![0u8; dims * 4];
        for i in 0..count {
            r.read_exact(&mut key)
                .with_context(|| format!("record {i} of {count}: truncated file"))?;
            r.read_exact(&mut buf)
                .with_context(|| format!("record {i} of {count}: truncated file"))?;
            let v = buf
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            map.insert(key, v);
        }
        Ok(Embeddings { dims, map })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(dims: u32, recs: &[([u8; 20], Vec<f32>)]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend(dims.to_le_bytes());
        out.extend((recs.len() as u64).to_le_bytes());
        for (k, v) in recs {
            out.extend(k);
            for x in v {
                out.extend(x.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn round_trips_and_looks_up_by_hex() {
        let k = [0xab; 20];
        let bytes = encode(3, &[(k, vec![1.0, -2.5, 0.0])]);
        let e = Embeddings::read(&mut bytes.as_slice()).unwrap();
        assert_eq!((e.dims(), e.len()), (3, 1));
        assert_eq!(e.get_hex(&"ab".repeat(20)), Some(&[1.0f32, -2.5, 0.0][..]));
        assert_eq!(e.get_hex(&"AB".repeat(20)), Some(&[1.0f32, -2.5, 0.0][..]));
        assert_eq!(e.get_hex(&"00".repeat(20)), None);
        assert_eq!(e.get_hex("ab"), None);
        assert_eq!(e.get_hex(&"zz".repeat(20)), None);
    }

    #[test]
    fn rejects_corrupt_files() {
        assert!(Embeddings::read(&mut &b"nope"[..]).is_err());
        assert!(Embeddings::read(&mut &b"BAMBEMB2\x01\0\0\0\0\0\0\0\0\0\0\0"[..]).is_err());
        let mut bytes = encode(2, &[([1; 20], vec![1.0, 2.0])]);
        bytes.truncate(bytes.len() - 1);
        let e = Embeddings::read(&mut bytes.as_slice()).unwrap_err();
        assert!(format!("{e:#}").contains("truncated"), "{e:#}");
        assert!(Embeddings::read(&mut encode(0, &[]).as_slice()).is_err());
    }
}
