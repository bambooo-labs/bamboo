// SPDX-License-Identifier: Elastic-2.0
//! Scaled `int8` vector quantization and SIMD dot products.
//!
//! Layout of a `VEC/{uuid}` value: 4-byte little-endian `f32` scale followed by
//! `D` signed `i8` components (`772` bytes at `D = 768`), then optionally an
//! 8-byte little-endian model tag ([`MODEL_TAG_LEN`]) naming the embedding
//! model and prefixes that made it (`780` bytes at `D = 768`). Values written
//! before model tags existed, or by a server without `[embedding]`, have no tag.
//!
//! ```text
//! scale = max_i |v_i| / 127
//! q_i   = clamp(round(v_i / scale), -127, 127)
//! dot(a, b) ≈ (Σ a_q[i] · b_q[i]) · scale_a · scale_b
//! ```

use bamboo_core::error::{BambooError, Result};

/// Default embedding dimensionality.
pub const DEFAULT_DIMS: usize = 768;

/// Encoded byte length for `dims` components (without a model tag).
pub const fn encoded_len(dims: usize) -> usize {
    4 + dims
}

/// Bytes of the optional model tag at the end of a `VEC/` value.
pub const MODEL_TAG_LEN: usize = 8;

/// The model tag of an encoded vector: `None` for an untagged value.
pub fn encoded_model(b: &[u8], dims: usize) -> Result<Option<u64>> {
    let plain = encoded_len(dims);
    if b.len() == plain {
        return Ok(None);
    }
    if b.len() == plain + MODEL_TAG_LEN {
        let mut tag = [0u8; MODEL_TAG_LEN];
        tag.copy_from_slice(&b[plain..]);
        return Ok(Some(u64::from_le_bytes(tag)));
    }
    Err(length_err(b.len(), dims))
}

fn length_err(got: usize, dims: usize) -> BambooError {
    BambooError::Codec(format!(
        "encoded vector must be {} or {} bytes for {dims} dims, got {got}",
        encoded_len(dims),
        encoded_len(dims) + MODEL_TAG_LEN
    ))
}

/// A scaled `int8` vector.
#[derive(Clone, Debug, PartialEq)]
pub struct QuantizedVec {
    pub scale: f32,
    pub data: Vec<i8>,
}

impl QuantizedVec {
    /// Quantize an `f32` vector. Rejects empty or non-finite input.
    pub fn quantize(v: &[f32]) -> Result<Self> {
        if v.is_empty() {
            return Err(BambooError::InvalidArgument(
                "cannot quantize an empty vector".into(),
            ));
        }
        if v.iter().any(|x| !x.is_finite()) {
            return Err(BambooError::InvalidArgument(
                "vector contains NaN or infinite components".into(),
            ));
        }
        let max = v.iter().fold(0f32, |m, x| m.max(x.abs()));
        if max == 0.0 {
            return Ok(QuantizedVec {
                scale: 0.0,
                data: vec![0; v.len()],
            });
        }
        let scale = max / 127.0;
        let inv = 1.0 / scale;
        let data = v
            .iter()
            .map(|x| (x * inv).round().clamp(-127.0, 127.0) as i8)
            .collect();
        Ok(QuantizedVec { scale, data })
    }

    /// L2-normalize then quantize, so dot products approximate cosine.
    pub fn quantize_normalized(v: &[f32]) -> Result<Self> {
        Self::quantize(&l2_normalize(v))
    }

    pub fn dims(&self) -> usize {
        self.data.len()
    }

    /// Serialize as `scale (f32 LE) ++ i8[D]`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(encoded_len(self.data.len()));
        out.extend_from_slice(&self.scale.to_le_bytes());
        out.extend(self.data.iter().map(|q| *q as u8));
        out
    }

    /// Serialize with a model tag; tag `0` (unknown) writes the untagged form.
    pub fn to_bytes_tagged(&self, model: u64) -> Vec<u8> {
        let mut out = self.to_bytes();
        if model != 0 {
            out.extend_from_slice(&model.to_le_bytes());
        }
        out
    }

    /// Deserialize, checking the expected dimensionality.
    pub fn from_bytes(b: &[u8], dims: usize) -> Result<Self> {
        let (scale, data) = split_encoded(b, dims)?;
        Ok(QuantizedVec {
            scale,
            data: data.to_vec(),
        })
    }

    /// Approximate dot product with another quantized vector.
    pub fn dot(&self, other: &QuantizedVec) -> Result<f32> {
        if self.dims() != other.dims() {
            return Err(BambooError::InvalidArgument(format!(
                "dimension mismatch: {} vs {}",
                self.dims(),
                other.dims()
            )));
        }
        Ok(dot_i8(&self.data, &other.data) as f32 * self.scale * other.scale)
    }

    /// Score directly against an encoded `VEC/` value without allocating.
    pub fn dot_encoded(&self, encoded: &[u8]) -> Result<f32> {
        let (scale, data) = split_encoded(encoded, self.dims())?;
        Ok(dot_i8(&self.data, data) as f32 * self.scale * scale)
    }

    /// Dequantize back to `f32` (lossy).
    pub fn to_f32(&self) -> Vec<f32> {
        self.data
            .iter()
            .map(|q| f32::from(*q) * self.scale)
            .collect()
    }
}

/// Split an encoded vector (tagged or not) into its scale and `i8` components.
pub fn split_encoded(b: &[u8], dims: usize) -> Result<(f32, &[i8])> {
    let plain = encoded_len(dims);
    if b.len() != plain && b.len() != plain + MODEL_TAG_LEN {
        return Err(length_err(b.len(), dims));
    }
    let scale = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let body = &b[4..plain];
    // SAFETY: `u8` and `i8` have identical size, alignment and validity, so a
    // `&[u8]` may be reinterpreted as `&[i8]` of the same length and lifetime.
    let data = unsafe { std::slice::from_raw_parts(body.as_ptr().cast::<i8>(), body.len()) };
    Ok((scale, data))
}

/// L2-normalize (returns zeros for a zero vector).
pub fn l2_normalize(v: &[f32]) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm == 0.0 || !norm.is_finite() {
        return v.to_vec();
    }
    v.iter().map(|x| x / norm).collect()
}

/// Exact `f32` cosine similarity (reference implementation).
pub fn cosine_f32(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

/// Integer dot product of two equal-length `i8` slices (extra elements of
/// the longer slice are ignored), dispatching to the fastest kernel.
pub fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was verified at runtime just above.
            return unsafe { dot_avx2(a, b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is a mandatory feature of every aarch64 target.
        return unsafe { dot_neon(a, b) };
    }
    #[allow(unreachable_code)]
    dot_portable(a, b)
}

/// Scalar reference kernel.
pub fn dot_scalar(a: &[i8], b: &[i8]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| i32::from(*x) * i32::from(*y))
        .sum()
}

/// Portable kernel: 32 independent lanes that LLVM auto-vectorizes.
pub fn dot_portable(a: &[i8], b: &[i8]) -> i32 {
    const LANES: usize = 32;
    let mut acc = [0i32; LANES];
    let (ca, ra) = a.as_chunks::<LANES>();
    let (cb, rb) = b.as_chunks::<LANES>();
    let tail = dot_scalar(ra, rb);
    for (x, y) in ca.iter().zip(cb) {
        for i in 0..LANES {
            acc[i] += i32::from(x[i]) * i32::from(y[i]);
        }
    }
    acc.iter().sum::<i32>() + tail
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_avx2(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let chunks = n / 32;
    let mut acc = _mm256_setzero_si256();
    for i in 0..chunks {
        // SAFETY: `i * 32 + 32 <= n`, so each 32-byte unaligned load is in bounds.
        let va = _mm256_loadu_si256(a.as_ptr().add(i * 32).cast::<__m256i>());
        let vb = _mm256_loadu_si256(b.as_ptr().add(i * 32).cast::<__m256i>());
        let a_lo = _mm256_cvtepi8_epi16(_mm256_castsi256_si128(va));
        let a_hi = _mm256_cvtepi8_epi16(_mm256_extracti128_si256::<1>(va));
        let b_lo = _mm256_cvtepi8_epi16(_mm256_castsi256_si128(vb));
        let b_hi = _mm256_cvtepi8_epi16(_mm256_extracti128_si256::<1>(vb));
        acc = _mm256_add_epi32(acc, _mm256_madd_epi16(a_lo, b_lo));
        acc = _mm256_add_epi32(acc, _mm256_madd_epi16(a_hi, b_hi));
    }
    let mut lanes = [0i32; 8];
    _mm256_storeu_si256(lanes.as_mut_ptr().cast::<__m256i>(), acc);
    let tail = dot_scalar(&a[chunks * 32..], &b[chunks * 32..]);
    lanes.iter().sum::<i32>() + tail
}

#[cfg(target_arch = "aarch64")]
unsafe fn dot_neon(a: &[i8], b: &[i8]) -> i32 {
    use std::arch::aarch64::*;
    let n = a.len();
    let chunks = n / 16;
    let mut acc = vdupq_n_s32(0);
    for i in 0..chunks {
        // SAFETY: `i * 16 + 16 <= n`, so each 16-byte load is in bounds.
        let va = vld1q_s8(a.as_ptr().add(i * 16));
        let vb = vld1q_s8(b.as_ptr().add(i * 16));
        let lo = vmull_s8(vget_low_s8(va), vget_low_s8(vb));
        let hi = vmull_high_s8(va, vb);
        acc = vpadalq_s16(acc, lo);
        acc = vpadalq_s16(acc, hi);
    }
    vaddvq_s32(acc) + dot_scalar(&a[chunks * 16..], &b[chunks * 16..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn model_tags_round_trip_and_old_values_still_read() {
        let q = QuantizedVec::quantize(&[0.5, -1.0, 0.25]).unwrap();
        let plain = q.to_bytes();
        assert_eq!(
            q.to_bytes_tagged(0),
            plain,
            "tag 0 writes the untagged form"
        );
        assert_eq!(encoded_model(&plain, 3).unwrap(), None);
        let tagged = q.to_bytes_tagged(0xABCD);
        assert_eq!(tagged.len(), encoded_len(3) + MODEL_TAG_LEN);
        assert_eq!(encoded_model(&tagged, 3).unwrap(), Some(0xABCD));
        assert_eq!(QuantizedVec::from_bytes(&tagged, 3).unwrap(), q);
        assert_eq!(
            q.dot_encoded(&tagged).unwrap(),
            q.dot_encoded(&plain).unwrap()
        );
        assert!(encoded_model(&tagged[..9], 3).is_err());
        assert!(split_encoded(&tagged[..9], 3).is_err());
    }

    /// Deterministic xorshift + Box-Muller Gaussian generator.
    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn uniform(&mut self) -> f64 {
            (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
        }
        fn gauss(&mut self) -> f32 {
            let u1 = self.uniform().max(1e-12);
            let u2 = self.uniform();
            ((-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()) as f32
        }
        fn vec(&mut self, d: usize) -> Vec<f32> {
            (0..d).map(|_| self.gauss()).collect()
        }
    }

    fn pearson(x: &[f64], y: &[f64]) -> f64 {
        let n = x.len() as f64;
        let mx = x.iter().sum::<f64>() / n;
        let my = y.iter().sum::<f64>() / n;
        let cov: f64 = x.iter().zip(y).map(|(a, b)| (a - mx) * (b - my)).sum();
        let vx: f64 = x.iter().map(|a| (a - mx).powi(2)).sum();
        let vy: f64 = y.iter().map(|b| (b - my).powi(2)).sum();
        cov / (vx.sqrt() * vy.sqrt())
    }

    #[test]
    fn encoded_size_is_772_bytes_at_768_dims() {
        let mut r = Rng(7);
        let q = QuantizedVec::quantize(&r.vec(DEFAULT_DIMS)).unwrap();
        let b = q.to_bytes();
        assert_eq!(b.len(), 772);
        assert_eq!(QuantizedVec::from_bytes(&b, DEFAULT_DIMS).unwrap(), q);
        assert!(QuantizedVec::from_bytes(&b, 767).is_err());
    }

    #[test]
    fn quantization_bounds_and_edge_cases() {
        let q = QuantizedVec::quantize(&[1.0, -1.0, 0.5, 0.0]).unwrap();
        assert_eq!(q.data, vec![127, -127, 64, 0]);
        let z = QuantizedVec::quantize(&[0.0; 4]).unwrap();
        assert_eq!(z.scale, 0.0);
        assert!(QuantizedVec::quantize(&[]).is_err());
        assert!(QuantizedVec::quantize(&[f32::NAN]).is_err());
        assert!(QuantizedVec::quantize(&[f32::INFINITY]).is_err());
    }

    /// Gate 1 exit criterion: quantized cosine correlates > 0.995 with `f32`
    /// cosine across 1,000 random 768-dim vectors.
    #[test]
    fn cosine_recall_correlation_exceeds_0_995() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let query = r.vec(DEFAULT_DIMS);
        let qq = QuantizedVec::quantize_normalized(&query).unwrap();
        let mut exact = Vec::new();
        let mut approx = Vec::new();
        for i in 0..1000 {
            // Mix in a varying amount of the query so cosines span [-1, 1].
            let alpha = (i as f32 / 999.0) * 2.0 - 1.0;
            let noise = r.vec(DEFAULT_DIMS);
            let doc: Vec<f32> = query
                .iter()
                .zip(&noise)
                .map(|(q, n)| alpha * q + (1.0 - alpha.abs()) * n)
                .collect();
            exact.push(f64::from(cosine_f32(&query, &doc)));
            let dq = QuantizedVec::quantize_normalized(&doc).unwrap();
            approx.push(f64::from(qq.dot_encoded(&dq.to_bytes()).unwrap()));
        }
        let rho = pearson(&exact, &approx);
        assert!(rho > 0.995, "correlation {rho}");
        let max_err = exact
            .iter()
            .zip(&approx)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        assert!(max_err < 0.02, "max abs error {max_err}");
    }

    #[test]
    fn pure_random_vectors_also_correlate() {
        let mut r = Rng(42);
        let mut exact = Vec::new();
        let mut approx = Vec::new();
        for _ in 0..1000 {
            let a = r.vec(DEFAULT_DIMS);
            let b = r.vec(DEFAULT_DIMS);
            exact.push(f64::from(cosine_f32(&a, &b)));
            let qa = QuantizedVec::quantize_normalized(&a).unwrap();
            let qb = QuantizedVec::quantize_normalized(&b).unwrap();
            approx.push(f64::from(qa.dot(&qb).unwrap()));
        }
        assert!(pearson(&exact, &approx) > 0.995);
    }

    proptest! {
        #[test]
        fn simd_kernels_match_scalar(v in proptest::collection::vec((any::<i8>(), any::<i8>()), 0..300)) {
            let a: Vec<i8> = v.iter().map(|p| p.0.max(-127)).collect();
            let b: Vec<i8> = v.iter().map(|p| p.1.max(-127)).collect();
            let s = dot_scalar(&a, &b);
            prop_assert_eq!(dot_portable(&a, &b), s);
            prop_assert_eq!(dot_i8(&a, &b), s);
        }

        #[test]
        fn round_trip_any_vector(v in proptest::collection::vec(-1e6f32..1e6, 1..64)) {
            let q = QuantizedVec::quantize(&v).unwrap();
            let b = q.to_bytes();
            prop_assert_eq!(b.len(), encoded_len(v.len()));
            prop_assert_eq!(QuantizedVec::from_bytes(&b, v.len()).unwrap(), q.clone());
            // Each component is within half a quantization step.
            for (orig, deq) in v.iter().zip(q.to_f32()) {
                prop_assert!((orig - deq).abs() <= q.scale * 0.5 + 1e-3 * orig.abs().max(1.0));
            }
        }
    }
}
