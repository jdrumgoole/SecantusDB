//! snappy 1.1.10, zstd 1.5.5 and zlib 1.3.2 as static libraries, for C code and `extern`
//! declarations in other crates. The functions here show that the three are linked.
#![no_std]

#[cfg(test)]
extern crate std;

use core::ffi::{c_char, c_uint, CStr};

extern "C" {
    fn snappy_max_compressed_length(source_length: usize) -> usize;
    fn ZSTD_versionNumber() -> c_uint;
    fn zlibVersion() -> *const c_char;
}

/// The most bytes snappy can make of `len` bytes.
pub fn snappy_max_compressed_length_of(len: usize) -> usize {
    // SAFETY: arithmetic on the argument.
    unsafe { snappy_max_compressed_length(len) }
}

/// zstd's version: 10505 for 1.5.5.
pub fn zstd_version() -> u32 {
    // SAFETY: returns a constant.
    unsafe { ZSTD_versionNumber() }
}

/// zlib's version.
pub fn zlib_version() -> &'static CStr {
    // SAFETY: zlib returns a static string.
    unsafe { CStr::from_ptr(zlibVersion()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::{c_int, c_ulong, c_void};
    use std::vec;
    use std::vec::Vec;

    extern "C" {
        fn snappy_compress(
            input: *const c_char,
            len: usize,
            out: *mut c_char,
            out_len: *mut usize,
        ) -> c_int;
        fn snappy_uncompress(
            input: *const c_char,
            len: usize,
            out: *mut c_char,
            out_len: *mut usize,
        ) -> c_int;
        fn ZSTD_compressBound(len: usize) -> usize;
        fn ZSTD_compress(
            dst: *mut c_void,
            cap: usize,
            src: *const c_void,
            len: usize,
            level: c_int,
        ) -> usize;
        fn ZSTD_decompress(dst: *mut c_void, cap: usize, src: *const c_void, len: usize) -> usize;
        fn ZSTD_isError(code: usize) -> c_uint;
        fn compressBound(len: c_ulong) -> c_ulong;
        fn compress2(
            dst: *mut u8,
            dst_len: *mut c_ulong,
            src: *const u8,
            len: c_ulong,
            level: c_int,
        ) -> c_int;
        fn uncompress(dst: *mut u8, dst_len: *mut c_ulong, src: *const u8, len: c_ulong) -> c_int;
    }

    fn snappy(data: &[u8]) -> Vec<u8> {
        let mut len = snappy_max_compressed_length_of(data.len());
        let mut out = vec![0u8; len];
        // SAFETY: out holds len bytes.
        let status = unsafe {
            snappy_compress(
                data.as_ptr().cast(),
                data.len(),
                out.as_mut_ptr().cast(),
                &mut len,
            )
        };
        assert_eq!(status, 0);
        out.truncate(len);
        out
    }

    // Text with matches at many distances, and then bytes that do not compress.
    fn sample() -> Vec<u8> {
        let mut x = 0x2545_f491u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let words = [
            "locale",
            "collation",
            "strength",
            "numericOrdering",
            "index",
            "_id",
        ];
        let mut data = Vec::new();
        while data.len() < 200_000 {
            data.extend_from_slice(words[next() as usize % words.len()].as_bytes());
            data.push(b'0' + (next() % 10) as u8);
        }
        data.extend((0..50_000).map(|_| next() as u8));
        data
    }

    fn fnv(data: &[u8]) -> u64 {
        data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
        })
    }

    #[test]
    fn versions() {
        assert_eq!(snappy_max_compressed_length_of(600), 32 + 600 + 100);
        assert_eq!(zstd_version(), 10505);
        assert_eq!(zlib_version(), c"1.3.2");
    }

    #[test]
    fn snappy_round_trip() {
        for data in [sample(), Vec::new(), vec![7; 1]] {
            let packed = snappy(&data);
            let mut len = data.len();
            let mut back = vec![0u8; len];
            // SAFETY: back holds len bytes.
            let status = unsafe {
                snappy_uncompress(
                    packed.as_ptr().cast(),
                    packed.len(),
                    back.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            assert_eq!((status, len), (0, data.len()));
            assert!(back == data);
        }
    }

    // The bytes the CRC instruction gives on x86-64: a target without it must give them too.
    #[test]
    fn snappy_bytes_are_the_same_on_every_target() {
        let packed = snappy(&sample());
        assert_eq!(
            (packed.len(), fnv(&packed)),
            (100_755, 3_879_904_853_036_662_358)
        );
    }

    #[test]
    fn zstd_round_trip() {
        let data = sample();
        // SAFETY: the buffers hold the lengths passed.
        unsafe {
            let mut packed = vec![0u8; ZSTD_compressBound(data.len())];
            let n = ZSTD_compress(
                packed.as_mut_ptr().cast(),
                packed.len(),
                data.as_ptr().cast(),
                data.len(),
                3,
            );
            assert_eq!(ZSTD_isError(n), 0);
            assert!(n < data.len());
            let mut back = vec![0u8; data.len()];
            let m = ZSTD_decompress(
                back.as_mut_ptr().cast(),
                back.len(),
                packed.as_ptr().cast(),
                n,
            );
            assert_eq!(m, data.len());
            assert!(back == data);
        }
    }

    #[test]
    fn zlib_round_trip() {
        let data = sample();
        // SAFETY: the buffers hold the lengths passed.
        unsafe {
            let mut n = compressBound(data.len() as c_ulong);
            let mut packed = vec![0u8; n as usize];
            let len = data.len() as c_ulong;
            assert_eq!(
                compress2(packed.as_mut_ptr(), &mut n, data.as_ptr(), len, 6),
                0
            );
            assert!((n as usize) < data.len());
            let mut m = data.len() as c_ulong;
            let mut back = vec![0u8; data.len()];
            assert_eq!(uncompress(back.as_mut_ptr(), &mut m, packed.as_ptr(), n), 0);
            assert_eq!(m as usize, data.len());
            assert!(back == data);
        }
    }
}
