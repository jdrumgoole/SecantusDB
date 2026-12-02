//! The host's ICU collations, read as PostgreSQL 15's `initdb` reads them
//! (`pg_import_system_collations`' ICU half, `commands/collationcmds.c`),
//! RP-1546.
//!
//! PostgreSQL asks the ICU library it links: the root locale first, then
//! each of `uloc_getAvailable`'s locales as `uloc_toLanguageTag` spells it,
//! as a collation named `<tag>-x-icu` whose `collversion` is
//! `ucol_getVersion`'s and whose comment is the locale's English display
//! name (`get_icu_locale_comment`). This server compares strings with
//! ICU4X, so it links no ICU of its own: the host's library is opened at
//! run time (`dlopen`), with ICU's version-suffixed symbol names
//! (`ucol_open_74`), and only when a store is created. Without one the
//! caller falls back on the recorded reference list.

use std::ffi::{c_char, c_void, CStr, CString};

/// One ICU collation as `pg_import_system_collations` makes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostIcuCollation {
    /// `<langtag>-x-icu`.
    pub name: String,
    /// `colliculocale`: the language tag (ICU 54 and later).
    pub locale: String,
    /// `collversion`: `u_versionToString(ucol_getVersion(...))`.
    pub version: Option<String>,
    /// The `pg_description` comment: none when the display name is not
    /// ASCII, or did not fit PostgreSQL's 128-character buffer.
    pub comment: Option<String>,
}

type UErrorCode = i32;
type CountAvailable = unsafe extern "C" fn() -> i32;
type GetAvailable = unsafe extern "C" fn(i32) -> *const c_char;
type ToLanguageTag =
    unsafe extern "C" fn(*const c_char, *mut c_char, i32, i8, *mut UErrorCode) -> i32;
type GetDisplayName =
    unsafe extern "C" fn(*const c_char, *const c_char, *mut u16, i32, *mut UErrorCode) -> i32;
type ColOpen = unsafe extern "C" fn(*const c_char, *mut UErrorCode) -> *mut c_void;
type ColGetVersion = unsafe extern "C" fn(*const c_void, *mut u8);
type ColClose = unsafe extern "C" fn(*mut c_void);
type VersionToString = unsafe extern "C" fn(*const u8, *mut c_char);

/// ICU's entry points `initdb` calls, from one library.
struct Icu {
    count_available: CountAvailable,
    get_available: GetAvailable,
    to_language_tag: ToLanguageTag,
    get_display_name: GetDisplayName,
    col_open: ColOpen,
    col_get_version: ColGetVersion,
    col_close: ColClose,
    version_to_string: VersionToString,
}

/// `U_FAILURE`: an error is positive, a warning negative.
fn failed(status: UErrorCode) -> bool {
    status > 0
}

/// `dlopen` of the first of `names` that opens.
fn open_first(names: &[String]) -> Option<*mut c_void> {
    names.iter().find_map(|n| {
        let c = CString::new(n.as_str()).ok()?;
        // SAFETY: a valid C string; the handle is kept for the process
        // (never `dlclose`d), as a linked library would be.
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        (!h.is_null()).then_some(h)
    })
}

fn symbol(handles: &[*mut c_void], name: &str) -> Option<*mut c_void> {
    let c = CString::new(name).ok()?;
    handles.iter().find_map(|h| {
        // SAFETY: `h` is a live handle from `dlopen`.
        let p = unsafe { libc::dlsym(*h, c.as_ptr()) };
        (!p.is_null()).then_some(p)
    })
}

/// The library names to try, newest ICU first: the development link
/// (`libicui18n.so`), then each major version's soname; on macOS a
/// Homebrew `icu4c` (what the reference cluster's PostgreSQL linked)
/// before the system's `libicucore`.
fn candidates() -> Vec<(Vec<String>, Vec<String>)> {
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        for dir in ["/opt/homebrew/opt/icu4c/lib", "/usr/local/opt/icu4c/lib"] {
            out.push((
                vec![format!("{dir}/libicui18n.dylib")],
                vec![format!("{dir}/libicuuc.dylib")],
            ));
        }
        out.push((vec!["/usr/lib/libicucore.A.dylib".to_string()], Vec::new()));
    } else {
        out.push((
            vec!["libicui18n.so".to_string()],
            vec!["libicuuc.so".to_string()],
        ));
        for v in (40..=120).rev() {
            out.push((
                vec![format!("libicui18n.so.{v}")],
                vec![format!("libicuuc.so.{v}")],
            ));
        }
    }
    out
}

/// The suffix this library's symbols carry: none, or `_<major>`.
fn suffix(handles: &[*mut c_void]) -> Option<String> {
    if symbol(handles, "ucol_open").is_some() {
        return Some(String::new());
    }
    (40..=120)
        .rev()
        .map(|v| format!("_{v}"))
        .find(|s| symbol(handles, &format!("ucol_open{s}")).is_some())
}

fn load() -> Option<Icu> {
    for (i18n, uc) in candidates() {
        let Some(h) = open_first(&i18n) else {
            continue;
        };
        let mut handles = vec![h];
        handles.extend(open_first(&uc));
        let Some(sfx) = suffix(&handles) else {
            continue;
        };
        let sym = |n: &str| symbol(&handles, &format!("{n}{sfx}"));
        // SAFETY: each pointer is ICU's function of that name, whose C
        // signature the type spells (`uloc.h`, `ucol.h`, `uversion.h`).
        let icu = unsafe {
            Icu {
                count_available: std::mem::transmute::<*mut c_void, CountAvailable>(sym(
                    "uloc_countAvailable",
                )?),
                get_available: std::mem::transmute::<*mut c_void, GetAvailable>(sym(
                    "uloc_getAvailable",
                )?),
                to_language_tag: std::mem::transmute::<*mut c_void, ToLanguageTag>(sym(
                    "uloc_toLanguageTag",
                )?),
                get_display_name: std::mem::transmute::<*mut c_void, GetDisplayName>(sym(
                    "uloc_getDisplayName",
                )?),
                col_open: std::mem::transmute::<*mut c_void, ColOpen>(sym("ucol_open")?),
                col_get_version: std::mem::transmute::<*mut c_void, ColGetVersion>(sym(
                    "ucol_getVersion",
                )?),
                col_close: std::mem::transmute::<*mut c_void, ColClose>(sym("ucol_close")?),
                version_to_string: std::mem::transmute::<*mut c_void, VersionToString>(sym(
                    "u_versionToString",
                )?),
            }
        };
        return Some(icu);
    }
    None
}

impl Icu {
    /// `get_icu_language_tag`: `uloc_toLanguageTag(strict)`, into
    /// `ULOC_FULLNAME_CAPACITY` (157) bytes. PostgreSQL raises an error
    /// (and `initdb` fails) where this answers `None`.
    fn language_tag(&self, locale: &CStr) -> Option<String> {
        let mut buf = [0 as c_char; 157];
        let mut status: UErrorCode = 0;
        // SAFETY: `buf` holds `buf.len()` bytes; ICU writes at most that.
        let len = unsafe {
            (self.to_language_tag)(
                locale.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as i32,
                1,
                &mut status,
            )
        };
        if failed(status) || len < 0 || len as usize >= buf.len() {
            return None;
        }
        // SAFETY: ICU NUL-terminated it (the length is below the capacity).
        Some(
            unsafe { CStr::from_ptr(buf.as_ptr()) }
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// `get_icu_locale_comment`: the English display name, when every
    /// UTF-16 unit is ASCII and it fit in 128 units.
    fn comment(&self, locale: &CStr) -> Option<String> {
        let mut buf = [0u16; 128];
        let mut status: UErrorCode = 0;
        let en = c"en";
        // SAFETY: `buf` holds `buf.len()` units; ICU writes at most that.
        let len = unsafe {
            (self.get_display_name)(
                locale.as_ptr(),
                en.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as i32,
                &mut status,
            )
        };
        if failed(status) || len < 0 {
            return None;
        }
        let units = &buf[..(len as usize).min(buf.len())];
        if units.iter().any(|u| *u > 127) {
            return None;
        }
        Some(units.iter().map(|u| char::from(*u as u8)).collect())
    }

    /// `get_collation_actual_version` for an ICU collation: the collator's
    /// version as `u_versionToString` writes it.
    fn version(&self, locale: &CStr) -> Option<String> {
        let mut status: UErrorCode = 0;
        // SAFETY: a valid C string; the collator is closed before return.
        unsafe {
            let coll = (self.col_open)(locale.as_ptr(), &mut status);
            if failed(status) || coll.is_null() {
                return None;
            }
            let mut info = [0u8; 4];
            (self.col_get_version)(coll, info.as_mut_ptr());
            (self.col_close)(coll);
            // U_MAX_VERSION_STRING_LENGTH.
            let mut buf = [0 as c_char; 20];
            (self.version_to_string)(info.as_ptr(), buf.as_mut_ptr());
            Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        }
    }

    /// The collations, in creation order: the root locale (`""`, tag
    /// `und`), then every available locale; a tag that is not ASCII is
    /// skipped, and a name already made is not made again
    /// (`CollationCreate`'s `if_not_exists`).
    fn collations(&self) -> Vec<HostIcuCollation> {
        let mut out: Vec<HostIcuCollation> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        // SAFETY: ICU's own count.
        let n = unsafe { (self.count_available)() };
        for i in -1..n {
            let name: CString = if i == -1 {
                CString::default()
            } else {
                // SAFETY: `i` is below the count; ICU returns a static string.
                let p = unsafe { (self.get_available)(i) };
                if p.is_null() {
                    continue;
                }
                // SAFETY: a NUL-terminated string ICU owns.
                unsafe { CStr::from_ptr(p) }.to_owned()
            };
            let Some(tag) = self.language_tag(&name) else {
                eprintln!(
                    "secantusd-pg: ICU could not convert locale \"{}\" to a language tag; \
                     not imported",
                    name.to_string_lossy()
                );
                continue;
            };
            if !tag.is_ascii() {
                continue;
            }
            let collname = format!("{tag}-x-icu");
            if !seen.insert(collname.clone()) {
                continue;
            }
            let Ok(ctag) = CString::new(tag.as_str()) else {
                continue;
            };
            out.push(HostIcuCollation {
                name: collname,
                version: self.version(&ctag),
                comment: self.comment(&name),
                locale: tag,
            });
        }
        out
    }
}

/// The host ICU's collations, or `None` when no ICU library opens.
pub fn read() -> Option<Vec<HostIcuCollation>> {
    let icu = load()?;
    let list = icu.collations();
    (!list.is_empty()).then_some(list)
}

#[cfg(test)]
mod tests {
    /// Where the host has an ICU, the root locale comes first, as `und`.
    #[test]
    fn the_root_locale_is_first() {
        let Some(list) = super::read() else {
            return; // no ICU on this host: the recorded list is used
        };
        assert_eq!(list[0].name, "und-x-icu");
        assert_eq!(list[0].locale, "und");
        assert!(list.iter().all(|c| c.name.ends_with("-x-icu")));
    }
}
