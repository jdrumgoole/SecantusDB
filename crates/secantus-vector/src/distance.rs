//! Distance kernels, chosen once for the processor the program runs on.
//!
//! A vector is its elements' bytes, little-endian `f32`s at ANY alignment: a
//! value read from a store starts wherever its record does. Every sum is an
//! `f32`, as pgvector accumulates it; the order the terms are added in
//! depends on the kernel, as it does on the flags pgvector is compiled with.
//!
//! The two vectors of a call must have the same length: a caller checks its
//! dimensions first, and a kernel panics rather than read past either.

use std::sync::LazyLock;

/// The bytes of one element.
pub const ELEMENT: usize = 4;

type Pair = unsafe fn(*const u8, *const u8, usize) -> f32;

/// The kernels of one instruction set.
#[derive(Clone, Copy)]
pub struct Kernels {
    /// The instruction set's name, for a log line or a benchmark.
    pub name: &'static str,
    l2_squared: Pair,
    inner_product: Pair,
    l1: Pair,
    cosine_parts: unsafe fn(*const u8, *const u8, usize) -> (f32, f32, f32),
}

static KERNELS: LazyLock<Kernels> = LazyLock::new(|| *available().last().expect("plain Rust"));

/// The kernels for this processor.
pub fn kernels() -> Kernels {
    *KERNELS
}

/// Every set of kernels this processor runs, the preferred one last.
pub fn available() -> Vec<Kernels> {
    #[allow(unused_mut)]
    let mut out = vec![plain::KERNELS];
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            out.push(avx2::KERNELS);
        }
        if is_x86_feature_detected!("avx512f") {
            out.push(avx512::KERNELS);
        }
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("neon") {
        out.push(neon::KERNELS);
    }
    out
}

fn len(a: &[u8], b: &[u8]) -> usize {
    assert_eq!(a.len(), b.len(), "vectors of different lengths");
    assert_eq!(a.len() % ELEMENT, 0, "not a whole number of elements");
    a.len() / ELEMENT
}

impl Kernels {
    /// The square of the L2 distance.
    #[inline]
    pub fn l2_squared(&self, a: &[u8], b: &[u8]) -> f32 {
        let n = len(a, b);
        // SAFETY: both hold `n` elements, and `available` checked the
        // processor for these kernels.
        unsafe { (self.l2_squared)(a.as_ptr(), b.as_ptr(), n) }
    }

    #[inline]
    pub fn inner_product(&self, a: &[u8], b: &[u8]) -> f32 {
        let n = len(a, b);
        // SAFETY: as in `l2_squared`.
        unsafe { (self.inner_product)(a.as_ptr(), b.as_ptr(), n) }
    }

    /// The L1 (taxicab) distance.
    #[inline]
    pub fn l1(&self, a: &[u8], b: &[u8]) -> f32 {
        let n = len(a, b);
        // SAFETY: as in `l2_squared`.
        unsafe { (self.l1)(a.as_ptr(), b.as_ptr(), n) }
    }

    /// `1 - cos(a, b)`: NaN when either is the zero vector.
    #[inline]
    pub fn cosine(&self, a: &[u8], b: &[u8]) -> f64 {
        let n = len(a, b);
        // SAFETY: as in `l2_squared`.
        let (dot, na, nb) = unsafe { (self.cosine_parts)(a.as_ptr(), b.as_ptr(), n) };
        let similarity = f64::from(dot) / (f64::from(na) * f64::from(nb)).sqrt();
        // `clamp` keeps a NaN, as pgvector's two comparisons do.
        1.0 - similarity.clamp(-1.0, 1.0)
    }
}

/// Have the start of `v` in the processor's cache by the time it is read.
#[inline]
pub(crate) fn prefetch(v: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    for line in v.chunks(64).take(8) {
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
        // SAFETY: a prefetch reads nothing the program can see, and SSE is
        // part of x86-64.
        unsafe { _mm_prefetch::<_MM_HINT_T0>(line.as_ptr().cast()) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = v;
}

/// Element `i` of a vector.
#[inline]
pub fn element(v: &[u8], i: usize) -> f32 {
    let at = i * ELEMENT;
    f32::from_le_bytes([v[at], v[at + 1], v[at + 2], v[at + 3]])
}

/// A vector's elements.
pub fn elements(v: &[u8]) -> impl ExactSizeIterator<Item = f32> + '_ {
    v.as_chunks().0.iter().map(|c| f32::from_le_bytes(*c))
}

/// The bytes of `values`, as every function here reads them.
pub fn to_bytes(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// The L2 norm, summed in `f64` as pgvector's `vector_norm` does.
pub fn norm(v: &[u8]) -> f64 {
    elements(v)
        .map(|x| f64::from(x) * f64::from(x))
        .sum::<f64>()
        .sqrt()
}

/// The bits `a` and `b` differ in.
pub fn hamming(a: &[u8], b: &[u8]) -> u32 {
    assert_eq!(a.len(), b.len(), "vectors of different lengths");
    let ((wide_a, rest_a), (wide_b, rest_b)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let words = wide_a.iter().zip(wide_b);
    let bytes = rest_a.iter().zip(rest_b);
    words
        .map(|(x, y)| (u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y)).count_ones())
        .sum::<u32>()
        + bytes.map(|(x, y)| (x ^ y).count_ones()).sum::<u32>()
}

/// Vectors of signed bytes. Every sum is a whole number: 8,192 products of
/// two bytes fit an `i32` sixteen times over.
pub mod int8 {
    #[inline(always)]
    fn sum(a: &[u8], b: &[u8], term: impl Fn(i32, i32) -> i32) -> i32 {
        assert_eq!(a.len(), b.len(), "vectors of different lengths");
        a.iter()
            .zip(b)
            .map(|(x, y)| term(i32::from(*x as i8), i32::from(*y as i8)))
            .sum()
    }

    pub fn l2_squared(a: &[u8], b: &[u8]) -> i32 {
        sum(a, b, |x, y| (x - y) * (x - y))
    }

    pub fn inner_product(a: &[u8], b: &[u8]) -> i32 {
        sum(a, b, |x, y| x * y)
    }

    /// NaN when either is the zero vector.
    pub fn cosine(a: &[u8], b: &[u8]) -> f32 {
        let (dot, na, nb) = (
            inner_product(a, b),
            inner_product(a, a),
            inner_product(b, b),
        );
        (f64::from(dot) / (f64::from(na) * f64::from(nb)).sqrt()) as f32
    }
}

/// Kernels without intrinsics. Sixteen running sums, which the compiler puts
/// in whatever vector registers the target guarantees.
mod plain {
    use super::{Kernels, ELEMENT};

    pub(super) const KERNELS: Kernels = Kernels {
        name: "plain",
        l2_squared: |a, b, n| unsafe { sum(a, b, n, |x, y| (x - y) * (x - y)) },
        inner_product: |a, b, n| unsafe { sum(a, b, n, |x, y| x * y) },
        l1: |a, b, n| unsafe { sum(a, b, n, |x, y| (x - y).abs()) },
        cosine_parts: |a, b, n| unsafe {
            (
                sum(a, b, n, |x, y| x * y),
                sum(a, a, n, |x, y| x * y),
                sum(b, b, n, |x, y| x * y),
            )
        },
    };

    const LANES: usize = 16;

    #[inline(always)]
    unsafe fn sum(a: *const u8, b: *const u8, n: usize, term: impl Fn(f32, f32) -> f32) -> f32 {
        // SAFETY: the caller passes `n` elements at each pointer.
        let (a, b) = unsafe {
            (
                std::slice::from_raw_parts(a, n * ELEMENT),
                std::slice::from_raw_parts(b, n * ELEMENT),
            )
        };
        let mut sums = [0f32; LANES];
        let (wide_a, rest_a) = a.as_chunks::<{ LANES * ELEMENT }>();
        let (wide_b, rest_b) = b.as_chunks::<{ LANES * ELEMENT }>();
        for (x, y) in wide_a.iter().zip(wide_b) {
            for (i, s) in sums.iter_mut().enumerate() {
                *s += term(super::element(x, i), super::element(y, i));
            }
        }
        let rest: f32 = super::elements(rest_a)
            .zip(super::elements(rest_b))
            .map(|(x, y)| term(x, y))
            .sum();
        sums.iter().sum::<f32>() + rest
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::Kernels;
    use std::arch::x86_64::*;

    pub(super) const KERNELS: Kernels = Kernels {
        name: "avx2",
        l2_squared,
        inner_product,
        l1,
        cosine_parts,
    };

    const LANES: usize = 8;

    #[target_feature(enable = "avx2,fma")]
    unsafe fn load(p: *const u8, i: usize) -> __m256 {
        unsafe { _mm256_loadu_ps(p.cast::<f32>().add(i)) }
    }

    /// The last `left` (1 to 7) elements, the other lanes zero.
    #[target_feature(enable = "avx2,fma")]
    unsafe fn load_tail(p: *const u8, i: usize, left: usize) -> __m256 {
        const MASK: [i32; 16] = [-1, -1, -1, -1, -1, -1, -1, -1, 0, 0, 0, 0, 0, 0, 0, 0];
        unsafe {
            let mask = _mm256_loadu_si256(MASK.as_ptr().add(LANES - left).cast());
            _mm256_maskload_ps(p.cast::<f32>().add(i), mask)
        }
    }

    #[target_feature(enable = "avx2,fma")]
    fn total(v: __m256) -> f32 {
        let half = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps::<1>(v));
        let pair = _mm_add_ps(half, _mm_movehl_ps(half, half));
        _mm_cvtss_f32(_mm_add_ss(pair, _mm_movehdup_ps(pair)))
    }

    macro_rules! kernel {
        ($name:ident, |$s:ident, $x:ident, $y:ident| $step:expr) => {
            #[target_feature(enable = "avx2,fma")]
            unsafe fn $name(a: *const u8, b: *const u8, n: usize) -> f32 {
                let step = |$s: __m256, $x: __m256, $y: __m256| -> __m256 { $step };
                unsafe {
                    let zero = _mm256_setzero_ps();
                    let (mut s0, mut s1, mut s2, mut s3) = (zero, zero, zero, zero);
                    let mut i = 0;
                    while i + 4 * LANES <= n {
                        s0 = step(s0, load(a, i), load(b, i));
                        s1 = step(s1, load(a, i + LANES), load(b, i + LANES));
                        s2 = step(s2, load(a, i + 2 * LANES), load(b, i + 2 * LANES));
                        s3 = step(s3, load(a, i + 3 * LANES), load(b, i + 3 * LANES));
                        i += 4 * LANES;
                    }
                    while i + LANES <= n {
                        s0 = step(s0, load(a, i), load(b, i));
                        i += LANES;
                    }
                    if i < n {
                        s1 = step(s1, load_tail(a, i, n - i), load_tail(b, i, n - i));
                    }
                    total(_mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3)))
                }
            }
        };
    }

    kernel!(l2_squared, |s, x, y| {
        let d = _mm256_sub_ps(x, y);
        _mm256_fmadd_ps(d, d, s)
    });
    kernel!(inner_product, |s, x, y| _mm256_fmadd_ps(x, y, s));
    kernel!(l1, |s, x, y| {
        let d = _mm256_sub_ps(x, y);
        _mm256_add_ps(s, _mm256_andnot_ps(_mm256_set1_ps(-0.0), d))
    });

    #[target_feature(enable = "avx2,fma")]
    unsafe fn cosine_parts(a: *const u8, b: *const u8, n: usize) -> (f32, f32, f32) {
        unsafe {
            let zero = _mm256_setzero_ps();
            let mut dot = [zero; 2];
            let mut na = [zero; 2];
            let mut nb = [zero; 2];
            let mut i = 0;
            while i + 2 * LANES <= n {
                for k in 0..2 {
                    let (x, y) = (load(a, i + k * LANES), load(b, i + k * LANES));
                    dot[k] = _mm256_fmadd_ps(x, y, dot[k]);
                    na[k] = _mm256_fmadd_ps(x, x, na[k]);
                    nb[k] = _mm256_fmadd_ps(y, y, nb[k]);
                }
                i += 2 * LANES;
            }
            while i < n {
                let (x, y) = if i + LANES <= n {
                    (load(a, i), load(b, i))
                } else {
                    (load_tail(a, i, n - i), load_tail(b, i, n - i))
                };
                dot[0] = _mm256_fmadd_ps(x, y, dot[0]);
                na[0] = _mm256_fmadd_ps(x, x, na[0]);
                nb[0] = _mm256_fmadd_ps(y, y, nb[0]);
                i += LANES;
            }
            (
                total(_mm256_add_ps(dot[0], dot[1])),
                total(_mm256_add_ps(na[0], na[1])),
                total(_mm256_add_ps(nb[0], nb[1])),
            )
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod avx512 {
    use super::Kernels;
    use std::arch::x86_64::*;

    pub(super) const KERNELS: Kernels = Kernels {
        name: "avx512",
        l2_squared,
        inner_product,
        l1,
        cosine_parts,
    };

    const LANES: usize = 16;

    #[target_feature(enable = "avx512f")]
    unsafe fn load(p: *const u8, i: usize) -> __m512 {
        unsafe { _mm512_loadu_ps(p.cast::<f32>().add(i)) }
    }

    /// The last `left` (1 to 15) elements, the other lanes zero.
    #[target_feature(enable = "avx512f")]
    unsafe fn load_tail(p: *const u8, i: usize, left: usize) -> __m512 {
        unsafe { _mm512_maskz_loadu_ps((1u16 << left) - 1, p.cast::<f32>().add(i)) }
    }

    macro_rules! kernel {
        ($name:ident, |$s:ident, $x:ident, $y:ident| $step:expr) => {
            #[target_feature(enable = "avx512f")]
            unsafe fn $name(a: *const u8, b: *const u8, n: usize) -> f32 {
                let step = |$s: __m512, $x: __m512, $y: __m512| -> __m512 { $step };
                unsafe {
                    let zero = _mm512_setzero_ps();
                    let (mut s0, mut s1, mut s2, mut s3) = (zero, zero, zero, zero);
                    let mut i = 0;
                    while i + 4 * LANES <= n {
                        s0 = step(s0, load(a, i), load(b, i));
                        s1 = step(s1, load(a, i + LANES), load(b, i + LANES));
                        s2 = step(s2, load(a, i + 2 * LANES), load(b, i + 2 * LANES));
                        s3 = step(s3, load(a, i + 3 * LANES), load(b, i + 3 * LANES));
                        i += 4 * LANES;
                    }
                    while i + LANES <= n {
                        s0 = step(s0, load(a, i), load(b, i));
                        i += LANES;
                    }
                    if i < n {
                        s1 = step(s1, load_tail(a, i, n - i), load_tail(b, i, n - i));
                    }
                    _mm512_reduce_add_ps(_mm512_add_ps(
                        _mm512_add_ps(s0, s1),
                        _mm512_add_ps(s2, s3),
                    ))
                }
            }
        };
    }

    kernel!(l2_squared, |s, x, y| {
        let d = _mm512_sub_ps(x, y);
        _mm512_fmadd_ps(d, d, s)
    });
    kernel!(inner_product, |s, x, y| _mm512_fmadd_ps(x, y, s));
    kernel!(l1, |s, x, y| _mm512_add_ps(
        s,
        _mm512_abs_ps(_mm512_sub_ps(x, y))
    ));

    #[target_feature(enable = "avx512f")]
    unsafe fn cosine_parts(a: *const u8, b: *const u8, n: usize) -> (f32, f32, f32) {
        unsafe {
            let zero = _mm512_setzero_ps();
            let mut dot = [zero; 2];
            let mut na = [zero; 2];
            let mut nb = [zero; 2];
            let mut i = 0;
            while i + 2 * LANES <= n {
                for k in 0..2 {
                    let (x, y) = (load(a, i + k * LANES), load(b, i + k * LANES));
                    dot[k] = _mm512_fmadd_ps(x, y, dot[k]);
                    na[k] = _mm512_fmadd_ps(x, x, na[k]);
                    nb[k] = _mm512_fmadd_ps(y, y, nb[k]);
                }
                i += 2 * LANES;
            }
            while i < n {
                let (x, y) = if i + LANES <= n {
                    (load(a, i), load(b, i))
                } else {
                    (load_tail(a, i, n - i), load_tail(b, i, n - i))
                };
                dot[0] = _mm512_fmadd_ps(x, y, dot[0]);
                na[0] = _mm512_fmadd_ps(x, x, na[0]);
                nb[0] = _mm512_fmadd_ps(y, y, nb[0]);
                i += LANES;
            }
            (
                _mm512_reduce_add_ps(_mm512_add_ps(dot[0], dot[1])),
                _mm512_reduce_add_ps(_mm512_add_ps(na[0], na[1])),
                _mm512_reduce_add_ps(_mm512_add_ps(nb[0], nb[1])),
            )
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::Kernels;
    use std::arch::aarch64::*;

    pub(super) const KERNELS: Kernels = Kernels {
        name: "neon",
        l2_squared,
        inner_product,
        l1,
        cosine_parts,
    };

    const LANES: usize = 4;

    #[target_feature(enable = "neon")]
    unsafe fn load(p: *const u8, i: usize) -> float32x4_t {
        unsafe { vreinterpretq_f32_u8(vld1q_u8(p.add(i * 4))) }
    }

    /// The last `left` (1 to 3) elements, the other lanes zero.
    #[target_feature(enable = "neon")]
    unsafe fn load_tail(p: *const u8, i: usize, left: usize) -> float32x4_t {
        let mut last = [0u8; 16];
        unsafe {
            std::ptr::copy_nonoverlapping(p.add(i * 4), last.as_mut_ptr(), left * 4);
            load(last.as_ptr(), 0)
        }
    }

    macro_rules! kernel {
        ($name:ident, |$s:ident, $x:ident, $y:ident| $step:expr) => {
            #[target_feature(enable = "neon")]
            unsafe fn $name(a: *const u8, b: *const u8, n: usize) -> f32 {
                let step =
                    |$s: float32x4_t, $x: float32x4_t, $y: float32x4_t| -> float32x4_t { $step };
                unsafe {
                    let zero = vdupq_n_f32(0.0);
                    let (mut s0, mut s1, mut s2, mut s3) = (zero, zero, zero, zero);
                    let mut i = 0;
                    while i + 4 * LANES <= n {
                        s0 = step(s0, load(a, i), load(b, i));
                        s1 = step(s1, load(a, i + LANES), load(b, i + LANES));
                        s2 = step(s2, load(a, i + 2 * LANES), load(b, i + 2 * LANES));
                        s3 = step(s3, load(a, i + 3 * LANES), load(b, i + 3 * LANES));
                        i += 4 * LANES;
                    }
                    while i + LANES <= n {
                        s0 = step(s0, load(a, i), load(b, i));
                        i += LANES;
                    }
                    if i < n {
                        s1 = step(s1, load_tail(a, i, n - i), load_tail(b, i, n - i));
                    }
                    vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)))
                }
            }
        };
    }

    kernel!(l2_squared, |s, x, y| {
        let d = vsubq_f32(x, y);
        vfmaq_f32(s, d, d)
    });
    kernel!(inner_product, |s, x, y| vfmaq_f32(s, x, y));
    kernel!(l1, |s, x, y| vaddq_f32(s, vabdq_f32(x, y)));

    #[target_feature(enable = "neon")]
    unsafe fn cosine_parts(a: *const u8, b: *const u8, n: usize) -> (f32, f32, f32) {
        unsafe {
            let zero = vdupq_n_f32(0.0);
            let mut dot = [zero; 2];
            let mut na = [zero; 2];
            let mut nb = [zero; 2];
            let mut i = 0;
            while i + 2 * LANES <= n {
                for k in 0..2 {
                    let (x, y) = (load(a, i + k * LANES), load(b, i + k * LANES));
                    dot[k] = vfmaq_f32(dot[k], x, y);
                    na[k] = vfmaq_f32(na[k], x, x);
                    nb[k] = vfmaq_f32(nb[k], y, y);
                }
                i += 2 * LANES;
            }
            while i < n {
                let (x, y) = if i + LANES <= n {
                    (load(a, i), load(b, i))
                } else {
                    (load_tail(a, i, n - i), load_tail(b, i, n - i))
                };
                dot[0] = vfmaq_f32(dot[0], x, y);
                na[0] = vfmaq_f32(na[0], x, x);
                nb[0] = vfmaq_f32(nb[0], y, y);
                i += LANES;
            }
            (
                vaddvq_f32(vaddq_f32(dot[0], dot[1])),
                vaddvq_f32(vaddq_f32(na[0], na[1])),
                vaddvq_f32(vaddq_f32(nb[0], nb[1])),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_bits_match_the_definition() {
        for n in (0..=20).chain([64, 100, 8192]) {
            let a: Vec<i8> = (0..n).map(|i| (i * 37 % 256) as u8 as i8).collect();
            let b: Vec<i8> = (0..n).map(|i| (i * 91 % 256) as u8 as i8).collect();
            let bytes = |v: &[i8]| v.iter().map(|x| *x as u8).collect::<Vec<u8>>();
            let (pa, pb) = (bytes(&a), bytes(&b));
            let sum = |f: &dyn Fn(i64, i64) -> i64| -> i64 {
                a.iter()
                    .zip(&b)
                    .map(|(x, y)| f((*x).into(), (*y).into()))
                    .sum()
            };
            let dot = sum(&|x, y| x * y);
            assert_eq!(
                i64::from(int8::l2_squared(&pa, &pb)),
                sum(&|x, y| (x - y).pow(2))
            );
            assert_eq!(i64::from(int8::inner_product(&pa, &pb)), dot);
            let bits = pa.iter().zip(&pb).map(|(x, y)| (x ^ y).count_ones()).sum();
            assert_eq!(hamming(&pa, &pb), bits);
        }
        assert_eq!(int8::cosine(&[3, 4], &[6, 8]), 1.0);
        assert_eq!(int8::cosine(&[1, 0], &[0xff, 0]), -1.0);
        assert!(int8::cosine(&[0, 0], &[1, 1]).is_nan());
        let low = [0x80; 8192];
        assert_eq!(int8::inner_product(&low, &low), 8192 * 128 * 128);
    }

    /// Every length around the kernels' strides, at every alignment, agrees
    /// with the sum taken one element at a time. The values are small
    /// integers, whose sums an `f32` holds exactly in any order.
    #[test]
    fn every_kernel_matches_the_definition() {
        for k in available() {
            for n in (0..=70).chain([128, 129, 143, 768, 1536]) {
                let a: Vec<f32> = (0..n).map(|i| (i * 7 % 11) as f32 - 5.0).collect();
                let b: Vec<f32> = (0..n).map(|i| (i * 5 % 13) as f32 - 6.0).collect();
                let sum = |f: &dyn Fn(f32, f32) -> f32| -> f32 {
                    a.iter().zip(&b).map(|(x, y)| f(*x, *y)).sum()
                };
                for shift in 0..4 {
                    let place = |v: &[f32]| {
                        let mut out = vec![0xffu8; shift];
                        out.extend(to_bytes(v));
                        out
                    };
                    let (pa, pb) = (place(&a), place(&b));
                    let (pa, pb) = (&pa[shift..], &pb[shift..]);
                    let what = format!("{} of {n} at {shift}", k.name);
                    assert_eq!(
                        k.l2_squared(pa, pb),
                        sum(&|x, y| (x - y) * (x - y)),
                        "l2 {what}"
                    );
                    assert_eq!(k.inner_product(pa, pb), sum(&|x, y| x * y), "ip {what}");
                    assert_eq!(k.l1(pa, pb), sum(&|x, y| (x - y).abs()), "l1 {what}");
                    let (dot, na, nb) = (
                        f64::from(sum(&|x, y| x * y)),
                        f64::from(sum(&|x, _| x * x)),
                        f64::from(sum(&|_, y| y * y)),
                    );
                    let want = 1.0 - (dot / (na * nb).sqrt()).clamp(-1.0, 1.0);
                    let got = k.cosine(pa, pb);
                    assert!(
                        got == want || got.is_nan() && want.is_nan(),
                        "cosine {what}: {got} for {want}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_zero_vector_has_no_cosine() {
        let (a, b) = (to_bytes(&[1.0, 2.0]), to_bytes(&[0.0, 0.0]));
        for k in available() {
            assert!(k.cosine(&a, &b).is_nan());
        }
    }

    #[test]
    fn an_overflowing_distance_is_infinite() {
        let (a, b) = (to_bytes(&[3e38]), to_bytes(&[-3e38]));
        for k in available() {
            assert_eq!(k.l2_squared(&a, &b), f32::INFINITY);
            assert_eq!(k.l1(&a, &b), f32::INFINITY);
        }
    }

    #[test]
    #[should_panic(expected = "different lengths")]
    fn different_lengths_are_refused() {
        kernels().l2_squared(&to_bytes(&[1.0]), &to_bytes(&[1.0, 2.0]));
    }

    #[test]
    fn the_norm_is_summed_in_double_precision() {
        assert_eq!(norm(&to_bytes(&[3.0, 4.0])), 5.0);
        // The squares overflow an f32.
        assert_eq!(norm(&to_bytes(&[3e37, 4e37])) as f32, 5e37);
    }
}
