//! ICU 57.1 collation: open a locale's collator, compare strings, make sort keys.
//!
//! The library is built from vendored sources with its symbols renamed, and its data is embedded.

use std::cmp::Ordering;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt;
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

/// The ICU release. Sort keys and order depend on it.
pub const ICU_VERSION: &str = "57.1";

/// A collator attribute, with the values of `UColAttribute` in `ucol.h`.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Attribute {
    FrenchCollation = 0,
    AlternateHandling = 1,
    CaseFirst = 2,
    CaseLevel = 3,
    NormalizationMode = 4,
    Strength = 5,
    NumericCollation = 7,
}

/// Attribute values: `UColAttributeValue` in `ucol.h`.
pub mod value {
    pub const PRIMARY: i32 = 0;
    pub const SECONDARY: i32 = 1;
    pub const TERTIARY: i32 = 2;
    pub const QUATERNARY: i32 = 3;
    pub const IDENTICAL: i32 = 15;
    pub const OFF: i32 = 16;
    pub const ON: i32 = 17;
    pub const SHIFTED: i32 = 20;
    pub const NON_IGNORABLE: i32 = 21;
    pub const LOWER_FIRST: i32 = 24;
    pub const UPPER_FIRST: i32 = 25;
}

/// Groups for [`Collator::set_max_variable`]: `UColReorderCode` in `ucol.h`.
pub mod reorder {
    pub const SPACE: i32 = 0x1000;
    pub const PUNCTUATION: i32 = 0x1001;
}

const U_MEMORY_ALLOCATION_ERROR: i32 = 7;

/// A `UErrorCode` that is a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Error(pub i32);

impl Error {
    /// The code's name in `utypes.h`, for the codes a collator can give.
    pub fn name(self) -> Option<&'static str> {
        Some(match self.0 {
            1 => "U_ILLEGAL_ARGUMENT_ERROR",
            2 => "U_MISSING_RESOURCE_ERROR",
            3 => "U_INVALID_FORMAT_ERROR",
            4 => "U_FILE_ACCESS_ERROR",
            5 => "U_INTERNAL_PROGRAM_ERROR",
            6 => "U_MESSAGE_PARSE_ERROR",
            U_MEMORY_ALLOCATION_ERROR => "U_MEMORY_ALLOCATION_ERROR",
            8 => "U_INDEX_OUTOFBOUNDS_ERROR",
            9 => "U_PARSE_ERROR",
            10 => "U_INVALID_CHAR_FOUND",
            15 => "U_BUFFER_OVERFLOW_ERROR",
            16 => "U_UNSUPPORTED_ERROR",
            27 => "U_INVALID_STATE_ERROR",
            29 => "U_USELESS_COLLATOR_ERROR",
            _ => return None,
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "ICU error {}", self.0),
        }
    }
}

impl std::error::Error for Error {}

fn check(status: i32) -> Result<(), Error> {
    // Negative codes are warnings.
    if status > 0 {
        Err(Error(status))
    } else {
        Ok(())
    }
}

#[repr(C)]
struct Raw {
    _opaque: [u8; 0],
}

extern "C" {
    fn secantus_icu_set_data(data: *const c_void) -> i32;
    fn secantus_icu_open(
        locale: *const c_char,
        out: *mut *mut Raw,
        flags: *mut i32,
        name: *mut c_char,
        valid: *mut c_char,
        cap: usize,
    ) -> i32;
    fn secantus_icu_close(coll: *mut Raw);
    fn secantus_icu_get_attribute(coll: *const Raw, attr: i32, value: *mut i32) -> i32;
    fn secantus_icu_set_attribute(coll: *mut Raw, attr: i32, value: i32) -> i32;
    fn secantus_icu_max_variable(coll: *const Raw) -> i32;
    fn secantus_icu_set_max_variable(coll: *mut Raw, group: i32) -> i32;
    fn secantus_icu_compare(
        coll: *const Raw,
        a: *const c_char,
        alen: i32,
        b: *const c_char,
        blen: i32,
        order: *mut i32,
    ) -> i32;
    fn secantus_icu_sort_key(
        coll: *const Raw,
        s: *const c_char,
        len: i32,
        out: *mut u8,
        cap: i32,
    ) -> i32;
}

const BOGUS: i32 = 1;

// ICU reads the data in place, and its header and tables need 16-byte alignment.
#[repr(C, align(16))]
struct Aligned<T: ?Sized>(T);

#[cfg(secantus_icu_built)]
static DATA: &Aligned<[u8]> = &Aligned(*include_bytes!(env!("SECANTUS_ICU_DATA")));
#[cfg(not(secantus_icu_built))]
static DATA: &Aligned<[u8]> = &Aligned([]);

// ICU must have its data before the first collator, and takes it once per process.
fn load_data() -> Result<(), Error> {
    static LOADED: OnceLock<i32> = OnceLock::new();
    // SAFETY: DATA is static and aligned; OnceLock runs this once, before any other call.
    check(*LOADED.get_or_init(|| unsafe { secantus_icu_set_data(DATA.0.as_ptr().cast()) }))
}

/// What [`Collator::open`] found.
#[derive(Debug)]
pub enum Opened {
    /// The locale is bogus to `icu::Locale`.
    Bogus,
    Collator {
        collator: Collator,
        /// The locale's canonical name.
        name: String,
        /// The locale ICU has data for (`ULOC_VALID_LOCALE`): `root` when it has none, and empty
        /// when `root` itself was asked for.
        valid: String,
    },
}

/// An open collator. Closed on drop.
#[derive(Debug)]
pub struct Collator(NonNull<Raw>);

// SAFETY: icu::Collator has no thread affinity, and its const methods may run concurrently.
// Everything that changes one takes &mut self.
unsafe impl Send for Collator {}
unsafe impl Sync for Collator {}

impl Drop for Collator {
    fn drop(&mut self) {
        // SAFETY: the pointer came from secantus_icu_open and is closed once.
        unsafe { secantus_icu_close(self.0.as_ptr()) }
    }
}

// ICU lengths are int32_t.
fn icu_len(s: &[u8]) -> i32 {
    i32::try_from(s.len()).expect("a collated string is under 2 GiB")
}

impl Collator {
    /// Opens the collator of a locale, such as `en_US` or `de@collation=phonebook`.
    pub fn open(locale: &str) -> Result<Opened, Error> {
        // A NUL would cut the name short and open another locale.
        let Ok(locale) = CString::new(locale) else {
            return Ok(Opened::Bogus);
        };
        load_data()?;
        // Longer than any name icu::Locale takes from data; more is U_BUFFER_OVERFLOW_ERROR.
        const CAP: usize = 512;
        let (mut name, mut valid) = ([0u8; CAP], [0u8; CAP]);
        let (mut raw, mut flags) = (ptr::null_mut(), 0);
        // SAFETY: the buffers hold CAP bytes and the locale ends in NUL.
        check(unsafe {
            secantus_icu_open(
                locale.as_ptr(),
                &mut raw,
                &mut flags,
                name.as_mut_ptr().cast(),
                valid.as_mut_ptr().cast(),
                CAP,
            )
        })?;
        if flags & BOGUS != 0 {
            return Ok(Opened::Bogus);
        }
        let text = |b: &[u8]| {
            let s = CStr::from_bytes_until_nul(b).expect("the shim ends names in NUL");
            s.to_string_lossy().into_owned()
        };
        Ok(Opened::Collator {
            collator: Collator(NonNull::new(raw).ok_or(Error(U_MEMORY_ALLOCATION_ERROR))?),
            name: text(&name),
            valid: text(&valid),
        })
    }

    pub fn attribute(&self, a: Attribute) -> Result<i32, Error> {
        let mut value = 0;
        // SAFETY: self is open.
        check(unsafe { secantus_icu_get_attribute(self.0.as_ptr(), a as i32, &mut value) })?;
        Ok(value)
    }

    pub fn set_attribute(&mut self, a: Attribute, value: i32) -> Result<(), Error> {
        // SAFETY: self is open and not shared; ICU refuses a value it does not know.
        check(unsafe { secantus_icu_set_attribute(self.0.as_ptr(), a as i32, value) })
    }

    /// The last group of characters that `SHIFTED` ignores, one of [`reorder`].
    pub fn max_variable(&self) -> i32 {
        // SAFETY: self is open.
        unsafe { secantus_icu_max_variable(self.0.as_ptr()) }
    }

    pub fn set_max_variable(&mut self, group: i32) -> Result<(), Error> {
        // SAFETY: self is open and not shared; ICU refuses a group it does not know.
        check(unsafe { secantus_icu_set_max_variable(self.0.as_ptr(), group) })
    }

    /// Compares UTF-8. An invalid sequence weighs as U+FFFD.
    ///
    /// Panics on a string of 2 GiB or more, or when ICU runs out of memory.
    pub fn compare_bytes(&self, a: &[u8], b: &[u8]) -> Ordering {
        let mut order = 0;
        // SAFETY: self is open and the lengths are the slices' own.
        let status = unsafe {
            secantus_icu_compare(
                self.0.as_ptr(),
                a.as_ptr().cast(),
                icu_len(a),
                b.as_ptr().cast(),
                icu_len(b),
                &mut order,
            )
        };
        // An order made up here would corrupt an index.
        if let Err(e) = check(status) {
            panic!("ICU could not compare two strings: {e}");
        }
        order.cmp(&0)
    }

    pub fn compare(&self, a: &str, b: &str) -> Ordering {
        self.compare_bytes(a.as_bytes(), b.as_bytes())
    }

    /// Appends the sort key of `s`, without ICU's final NUL. Keys compare as bytes.
    ///
    /// Panics on a string of 2 GiB or more, or when ICU runs out of memory.
    pub fn sort_key_into(&self, s: &str, out: &mut Vec<u8>) {
        // Enough for most text at the default strength.
        out.reserve(s.len() * 2 + 16);
        loop {
            let room = out.spare_capacity_mut();
            let cap = i32::try_from(room.len()).unwrap_or(i32::MAX);
            // SAFETY: self is open, and ICU writes at most cap bytes of the spare room.
            let need = unsafe {
                secantus_icu_sort_key(
                    self.0.as_ptr(),
                    s.as_ptr().cast(),
                    icu_len(s.as_bytes()),
                    room.as_mut_ptr().cast(),
                    cap,
                )
            };
            assert!(need > 0, "ICU could not make a sort key");
            if need <= cap {
                // SAFETY: ICU wrote need bytes, and the last is the NUL left out.
                unsafe { out.set_len(out.len() + need as usize - 1) };
                return;
            }
            out.reserve(need as usize);
        }
    }

    pub fn sort_key(&self, s: &str) -> Vec<u8> {
        let mut key = Vec::new();
        self.sort_key_into(s, &mut key);
        key
    }
}
