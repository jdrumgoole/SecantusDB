//! Collations: `COLLATE "und-x-icu"`, a column's declared collation, and
//! `CREATE COLLATION` (the executor stores those and installs them here).
//!
//! This database's own collation is `C` (as the reference's `datcollate`),
//! so text compares by bytes unless a collation says otherwise. `C`, `POSIX`,
//! `ucs_basic` and `default` are that byte order. Any other collation is an
//! ICU one -- a `<language tag>-x-icu` name, or a `CREATE COLLATION` with
//! `provider = icu` -- evaluated with ICU4X over the same CLDR data ICU4C
//! uses. Its locale's `-u-` keywords are honoured: `ks` (strength), `kn`
//! (numeric ordering), `kf` (case first), `kc` (the case level), `co` (the
//! collation type) and `ka` (alternate handling).
//!
//! Order-sensitive operations over a collated value read its SORT KEY
//! (`__coll_key(collation, text)`, see `enum_order`), whose string order is
//! the collation's. A DETERMINISTIC collation breaks a tie by the text's
//! bytes, as PostgreSQL's does, so only identical strings compare equal; a
//! nondeterministic one (`deterministic = false`) compares equal whatever
//! its strength calls equal (`und-u-ks-level2` is case-insensitive).
//!
//! The key carries the original text after a `|`, so `min` / `max` can
//! hand the value back (`__coll_value`).

use super::*;
use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, Strength};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};

/// One collation `CREATE COLLATION` made.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UserCollation {
    pub name: String,
    /// `i` (icu), `c` (libc) or `d` (default).
    pub provider: char,
    /// The ICU locale (`und-u-ks-level2`), or the libc `lc_collate`.
    pub locale: String,
    pub deterministic: bool,
    pub oid: i64,
}

thread_local! {
    static USER_COLLATIONS: std::cell::RefCell<Vec<UserCollation>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static COLLATORS: std::cell::RefCell<std::collections::HashMap<String, Built>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

thread_local! {
    /// Does any column (or domain) of the database declare a collation?
    /// `true` until the server says otherwise: see [`text_is_byte_ordered`].
    static DECLARED_COLLATIONS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

thread_local! {
    /// The database's own collation (`datcollate`), which `default` names.
    static DATABASE_COLLATE: std::cell::RefCell<String> =
        std::cell::RefCell::new("C.UTF-8".to_string());
}

/// Record the database's collation, which a `default` collation is (the
/// server installs it with the catalog).
pub fn set_database_collate(collate: &str) {
    DATABASE_COLLATE.with(|c| *c.borrow_mut() = collate.to_string());
}

/// The collation `name` is, `default` read as the database's.
fn effective(name: &str) -> String {
    if name == "default" {
        DATABASE_COLLATE.with(|c| c.borrow().clone())
    } else {
        name.to_string()
    }
}

/// Does a string compare by its bytes under the collation `name` (`C`,
/// `POSIX`, `C.UTF-8`, or `default` where the database's is one)?
pub fn bytewise(name: &str) -> bool {
    matches!(effective(name).as_str(), "C" | "POSIX" | "C.UTF-8")
}

/// Is the collation `name` `C` or `POSIX` (`lc_collate_is_c`, which
/// `C.UTF-8` is not)?
pub fn is_c(name: &str) -> bool {
    matches!(effective(name).as_str(), "C" | "POSIX")
}

/// Does an equality under collation `name` compare bytes, as every
/// equality of the database's other text does? A deterministic collation's
/// equality is byte equality (`texteq` under `collation_is_deterministic`),
/// and only `CREATE COLLATION` makes one that is not: with no
/// nondeterministic user collation, dropping a deterministic COLLATE from
/// an equality leaves its answer as it is (RP-1971).
pub fn equality_is_bytewise(name: &str) -> bool {
    USER_COLLATIONS.with(|c| c.borrow().iter().all(|u| u.deterministic))
        && resolve(name).is_ok_and(|r| r.deterministic())
}

/// Record whether any column or domain of the database declares a
/// collation (the server installs it with the catalog).
pub fn set_declared_collations(any: bool) {
    DECLARED_COLLATIONS.with(|c| c.set(any));
}

/// Is a plain `text` / `varchar` / `name` value's order byte order -- no
/// column or domain declaring a collation, no user collation? Then two such
/// values compare as their bytes, whatever expression produced them.
pub fn text_is_byte_ordered() -> bool {
    !DECLARED_COLLATIONS.with(std::cell::Cell::get)
        && USER_COLLATIONS.with(|c| c.borrow().is_empty())
}

/// Install the database's collations for the statements that follow.
pub fn set_user_collations(collations: Vec<UserCollation>) {
    USER_COLLATIONS.with(|c| *c.borrow_mut() = collations);
}

/// The installed user collations.
pub fn user_collations() -> Vec<UserCollation> {
    USER_COLLATIONS.with(|c| c.borrow().clone())
}

/// What a collation name resolves to.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolved {
    /// Byte order: `C` and its equivalents.
    Bytes,
    Icu {
        locale: String,
        deterministic: bool,
    },
    /// A libc collation the store imported from its host (RP-1546):
    /// ordered by the host C library's `strcoll_l` under `locale`, ties
    /// broken by byte order, as PostgreSQL's `varstr_cmp` does.
    Libc {
        locale: String,
    },
    /// citext's comparison: `lower(a)` against `lower(b)` in byte order,
    /// nondeterministic (`Apple` and `apple` are equal). Reached only by
    /// [`CITEXT`], the collation a citext value carries implicitly.
    Lower,
}

/// The internal collation name a `citext` value carries implicitly: its
/// comparisons, ordering, grouping and uniqueness all go through it.
pub const CITEXT: &str = "__citext";

/// The collation a derived column carries when its rows' (or legs')
/// implicit collations conflict: PostgreSQL's `InvalidOid`, which
/// `transformValuesClause` and a set operation leave by
/// `select_common_collation(..., none_ok = true)` (RP-803). Such a column
/// takes no part in choosing a comparison's collation (a `Var` of
/// `COLLATE_NONE` strength); `collation for` it is NULL, and sorting or
/// comparing by it is [`indeterminate`] when it runs.
pub const INDETERMINATE: &str = "\u{1f}indeterminate";

/// A hash key over a column of no collation: [`sort_key`] answers
/// `hashtext`'s `check_collation_set` error for it (RP-820).
pub const INDETERMINATE_HASH: &str = "\u{1f}indeterminate-hash";

/// `check_collation_set`'s error: a string comparison reached with no
/// collation.
pub fn indeterminate() -> Error {
    Error::Sqlstate(
        "42P22",
        "could not determine which collation to use for string comparison".into(),
    )
}

/// The collation a column compares under: its declared one, else citext's
/// implicit one for a `citext` (or `citext[]`) column.
pub fn column_collation(column: &Column) -> Option<String> {
    column
        .extra
        .get_str("collation")
        .ok()
        .map(str::to_string)
        .or_else(|| is_citext(&column.pg_type).then(|| CITEXT.to_string()))
}

/// Is `ty` citext, with the extension's operators on the search path? A
/// citext whose schema the path does not reach compares as text, as on
/// PostgreSQL, where its `=` is then not found.
pub fn is_citext(ty: &str) -> bool {
    is_citext_type(ty) && crate::extension_visible("citext")
}

/// The functions the citext extension adds that no other type has, by
/// name, as `(name, arguments, the SQL they compute)` -- `$n` an argument.
/// Each is the extension's C function's rule (citext.c, 1.6): compare the
/// lowered strings, by the database's collation or (`pattern`) bytewise.
pub const CITEXT_ONLY_FUNCTIONS: &[(&str, usize, &str)] = &[
    ("citext", 1, "(($1)::text)::citext"),
    ("citext_eq", 2, "(lower(($1)::text) = lower(($2)::text))"),
    ("citext_ne", 2, "(lower(($1)::text) <> lower(($2)::text))"),
    ("citext_lt", 2, "(lower(($1)::text) < lower(($2)::text))"),
    ("citext_le", 2, "(lower(($1)::text) <= lower(($2)::text))"),
    ("citext_gt", 2, "(lower(($1)::text) > lower(($2)::text))"),
    ("citext_ge", 2, "(lower(($1)::text) >= lower(($2)::text))"),
    (
        "citext_cmp",
        2,
        "(case when lower(($1)::text) < lower(($2)::text) then -1 \
         when lower(($1)::text) = lower(($2)::text) then 0 else 1 end)",
    ),
    (
        "citext_larger",
        2,
        "((case when lower(($1)::text) > lower(($2)::text) then ($1)::text \
         else ($2)::text end)::citext)",
    ),
    (
        "citext_smaller",
        2,
        "((case when lower(($1)::text) < lower(($2)::text) then ($1)::text \
         else ($2)::text end)::citext)",
    ),
    ("citext_hash", 1, "hashtext(lower(($1)::text))"),
    (
        "citext_hash_extended",
        2,
        "hashtextextended(lower(($1)::text), $2)",
    ),
    (
        "citext_pattern_lt",
        2,
        "(lower(($1)::text) collate \"C\" < lower(($2)::text) collate \"C\")",
    ),
    (
        "citext_pattern_le",
        2,
        "(lower(($1)::text) collate \"C\" <= lower(($2)::text) collate \"C\")",
    ),
    (
        "citext_pattern_gt",
        2,
        "(lower(($1)::text) collate \"C\" > lower(($2)::text) collate \"C\")",
    ),
    (
        "citext_pattern_ge",
        2,
        "(lower(($1)::text) collate \"C\" >= lower(($2)::text) collate \"C\")",
    ),
    (
        "citext_pattern_cmp",
        2,
        "(case when lower(($1)::text) collate \"C\" < lower(($2)::text) collate \"C\" then -1 \
         when lower(($1)::text) = lower(($2)::text) then 0 else 1 end)",
    ),
    ("texticlike", 2, "(($1)::text ilike ($2)::text)"),
    ("texticnlike", 2, "(($1)::text not ilike ($2)::text)"),
    ("texticregexeq", 2, "(($1)::text ~* ($2)::text)"),
    ("texticregexne", 2, "(($1)::text !~* ($2)::text)"),
];

/// The SQL a citext-only function computes, when the extension is
/// installed (whether the call reaches it is the search path's question,
/// asked before planning).
pub fn citext_only_function(name: &str, args: usize) -> Option<&'static str> {
    if !crate::extension_installed("citext") {
        return None;
    }
    CITEXT_ONLY_FUNCTIONS
        .iter()
        .find(|(n, a, _)| *n == name && *a == args)
        .map(|(_, _, sql)| *sql)
}

/// Is `ty` the citext extension's type, wherever it is installed? Such a
/// value is text to every operator and function citext does not define.
pub fn is_citext_type(ty: &str) -> bool {
    let Some(schema) = crate::extension_schema("citext") else {
        return false;
    };
    let t = ty.trim();
    let t = t
        .strip_prefix("public.")
        .or_else(|| t.strip_prefix(&format!("{schema}.")))
        .unwrap_or(t);
    t.eq_ignore_ascii_case("citext")
}

impl Resolved {
    /// Does ordering under it differ from byte order?
    pub fn is_locale(&self) -> bool {
        matches!(
            self,
            Resolved::Icu { .. } | Resolved::Libc { .. } | Resolved::Lower
        )
    }

    pub fn deterministic(&self) -> bool {
        !matches!(
            self,
            Resolved::Icu {
                deterministic: false,
                ..
            } | Resolved::Lower
        )
    }
}

/// Is `locale` the POSIX variant (`en-US-u-va-posix`)? ICU4C builds a
/// codepoint-order collator for it; PostgreSQL's `en-US-u-va-posix-x-icu`
/// orders that way too (measured 2026-10-18: ` `<`!`<`0`<`9`<`Z`<`a`,
/// `a0`<`aa`, `~` last), and codepoint order is what `Resolved::Bytes`
/// compares by.
fn posix_variant(locale: &str) -> bool {
    keyword(locale, "va").is_some_and(|v| v.eq_ignore_ascii_case("posix"))
}

fn does_not_exist(name: &str) -> Error {
    Error::Sqlstate(
        "42704",
        format!("collation \"{name}\" for encoding \"UTF8\" does not exist"),
    )
}

/// A libc locale (`en_US.UTF-8`) as the ICU locale it names (`en-US`).
fn libc_to_icu(locale: &str) -> String {
    let base = locale.split(['.', '@']).next().unwrap_or(locale);
    base.replace('_', "-")
}

/// Resolve a collation by name: a built-in, a user collation, or an
/// `<tag>-x-icu` name. `42704` when there is none.
pub fn resolve(name: &str) -> Result<Resolved> {
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    if matches!(name, "C" | "POSIX" | "ucs_basic" | "default") {
        return Ok(Resolved::Bytes);
    }
    if name == CITEXT {
        return Ok(Resolved::Lower);
    }
    if let Some(u) = USER_COLLATIONS.with(|c| c.borrow().iter().find(|u| u.name == name).cloned()) {
        return Ok(match u.provider {
            'c' | 'd' if matches!(u.locale.as_str(), "C" | "POSIX" | "") => Resolved::Bytes,
            'c' | 'd' => Resolved::Icu {
                locale: libc_to_icu(&u.locale),
                deterministic: u.deterministic,
            },
            _ => {
                if posix_variant(&u.locale) {
                    return Ok(Resolved::Bytes);
                }
                Resolved::Icu {
                    locale: u.locale.clone(),
                    deterministic: u.deterministic,
                }
            }
        });
    }
    if let Some(locale) = system_libc_locale(name) {
        return Ok(Resolved::Libc { locale });
    }
    if let Some(locale) = icu_builtin(name) {
        if posix_variant(locale) {
            return Ok(Resolved::Bytes);
        }
        return Ok(Resolved::Icu {
            locale: locale.to_string(),
            deterministic: true,
        });
    }
    Err(does_not_exist(name))
}

/// One libc collation the store imported from its host when it was
/// created (`pg_import_system_collations`, RP-1546).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemCollation {
    pub oid: i64,
    pub name: String,
    /// `collcollate` / `collctype`.
    pub locale: String,
    pub encoding: i32,
    pub version: Option<String>,
}

/// The store's imported libc collations: one list for the process, since
/// every database of a store is made from `template1`, which holds them.
static SYSTEM_LIBC: std::sync::RwLock<Vec<SystemCollation>> = std::sync::RwLock::new(Vec::new());

/// The oid PostgreSQL 15's `initdb` gives `ucs_basic`, the first
/// `setup_collation` makes; the imports follow it, then the ICU ones.
pub const UCS_BASIC_OID: i64 = 12340;

/// Install the store's imported libc collations (the server does it once,
/// when it opens the store).
pub fn set_system_libc_collations(list: Vec<SystemCollation>) {
    *SYSTEM_LIBC.write().unwrap_or_else(|e| e.into_inner()) = list;
}

/// The store's imported libc collations, in oid order.
pub fn system_libc_collations() -> Vec<SystemCollation> {
    SYSTEM_LIBC
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// `PG_UTF8`: the only database encoding this server has, so the only
/// imported collations a name reaches (PostgreSQL looks a name up for the
/// database's encoding or -1, `get_collation_oid`).
const PG_UTF8: i32 = 6;

fn system_libc_locale(name: &str) -> Option<String> {
    SYSTEM_LIBC
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|c| c.name == name && c.encoding == PG_UTF8)
        .map(|c| c.locale.clone())
}

/// The C library's locale objects, per platform, as `pg_locale.c` opens
/// them in `pg_newlocale_from_collation` and `varstr_cmp` compares under
/// them.
#[cfg(unix)]
mod sys {
    use super::{Error, Result};

    extern "C" {
        // Both in glibc and in macOS's libc; the `libc` crate binds neither
        // for these targets.
        fn strxfrm_l(
            dest: *mut libc::c_char,
            src: *const libc::c_char,
            n: libc::size_t,
            loc: libc::locale_t,
        ) -> libc::size_t;
    }

    pub(super) type Locale = libc::locale_t;

    /// `newlocale(LC_COLLATE_MASK | LC_CTYPE_MASK, locale, NULL)`.
    pub(super) fn open(name: &std::ffi::CStr) -> Option<Locale> {
        // SAFETY: `name` is a valid C string; a null base makes a new object.
        let loc = unsafe {
            libc::newlocale(
                libc::LC_COLLATE_MASK | libc::LC_CTYPE_MASK,
                name.as_ptr(),
                std::ptr::null_mut(),
            )
        };
        (!loc.is_null()).then_some(loc)
    }

    /// `strcoll_l`'s order, as `strxfrm_l`'s keys give it.
    pub(super) fn compare(loc: &Locale, a: &str, b: &str) -> Result<std::cmp::Ordering> {
        Ok(key(loc, a)?.cmp(&key(loc, b)?))
    }

    pub(super) fn free(loc: &Locale) {
        // SAFETY: opened by `newlocale`; the handle frees it once. glibc's
        // `freelocale` returns nothing; Darwin's returns an `int` (-1 only for
        // an invalid handle, which this one never is).
        unsafe {
            libc::freelocale(*loc);
        }
    }

    /// `strxfrm_l(text)`: bytes whose order is `strcoll_l`'s, which is
    /// what `varstr_cmp` compares by on a POSIX host.
    pub(super) fn key(loc: &Locale, text: &str) -> Result<Vec<u8>> {
        // A text value never holds a NUL byte (PostgreSQL refuses one).
        let src = std::ffi::CString::new(text).map_err(|_| {
            Error::Sqlstate(
                "22021",
                "invalid byte sequence for encoding \"UTF8\": 0x00".into(),
            )
        })?;
        let mut buf = vec![0u8; text.len() * 4 + 16];
        loop {
            // SAFETY: `buf` holds `buf.len()` bytes; `strxfrm_l` writes at
            // most that many and answers the length it needs.
            let need = unsafe { strxfrm_l(buf.as_mut_ptr().cast(), src.as_ptr(), buf.len(), *loc) };
            if need < buf.len() {
                buf.truncate(need);
                return Ok(buf);
            }
            buf.resize(need + 1, 0);
        }
    }
}

/// Windows, as PostgreSQL 15 builds there (`WIN32` in `pg_locale.c` and
/// `varlena.c`): the locale is `_create_locale(LC_ALL, collcollate)`, and
/// `varstr_cmp` maps UTF-8 text to UTF-16 and compares with `wcscoll_l`
/// (`_wcscoll_l`), breaking a tie by the bytes.
///
/// The locale is opened as PostgreSQL opens it, so a name the host lacks
/// is its `could not create locale`. Ordering under it is refused (RP-2116):
/// the UCRT's `_wcscoll_l` is `CompareStringEx(name, SORT_STRINGSORT)`,
/// and Windows has no sort key consistent with it. `LCMapStringEx` under
/// the same flags (and `_wcsxfrm_l`, which drops `SORT_STRINGSORT`)
/// disagrees on 73 BMP characters -- a trailing `-` or `'` ranks below a
/// case difference in the comparison, above it in the key (measured
/// 2026-12-11, Windows 11; PostgreSQL 14 on Windows orders `ab-` before
/// `aB`). This server orders text by byte keys, so the real mechanism
/// needs a comparator, not a key.
#[cfg(windows)]
mod sys {
    use super::{Error, Result};
    use std::os::raw::{c_char, c_int, c_void};

    /// `_locale_t`: an opaque pointer to the CRT's locale object.
    pub(super) type Locale = *mut c_void;

    const LC_ALL: c_int = 0;

    extern "C" {
        fn _create_locale(category: c_int, locale: *const c_char) -> Locale;
        fn _free_locale(loc: Locale);
    }

    pub(super) fn open(name: &std::ffi::CStr) -> Option<Locale> {
        // SAFETY: `name` is a valid C string.
        let loc = unsafe { _create_locale(LC_ALL, name.as_ptr()) };
        (!loc.is_null()).then_some(loc)
    }

    pub(super) fn free(loc: &Locale) {
        // SAFETY: opened by `_create_locale`; the handle frees it once.
        unsafe { _free_locale(*loc) }
    }

    /// `_NLSCMPERROR`: `_wcscoll_l` could not compare.
    const NLSCMPERROR: c_int = 2_147_483_647;

    extern "C" {
        fn _wcscoll_l(a: *const u16, b: *const u16, loc: Locale) -> c_int;
    }

    /// `varstr_cmp`'s WIN32 branch: both strings mapped from UTF-8 to
    /// UTF-16 (`MultiByteToWideChar`, which valid UTF-8 maps one to one) and
    /// compared by `wcscoll_l`, `could not compare Unicode strings` where it
    /// answers `_NLSCMPERROR`. The caller breaks a tie by the bytes.
    pub(super) fn compare(loc: &Locale, a: &str, b: &str) -> Result<std::cmp::Ordering> {
        let wide = |t: &str| -> Vec<u16> { t.encode_utf16().chain(std::iter::once(0)).collect() };
        let (a, b) = (wide(a), wide(b));
        // SAFETY: both are NUL-terminated UTF-16 buffers that outlive the
        // call; `loc` is a live `_create_locale` handle.
        let r = unsafe { _wcscoll_l(a.as_ptr(), b.as_ptr(), *loc) };
        if r == NLSCMPERROR {
            return Err(Error::Sqlstate(
                "XX000",
                format!(
                    "could not compare Unicode strings: {}",
                    std::io::Error::last_os_error()
                ),
            ));
        }
        Ok(r.cmp(&0))
    }

    pub(super) fn key(_: &Locale, _: &str) -> Result<Vec<u8>> {
        Err(Error::FeatureNotSupported(
            "ordering under a libc collation is not supported on Windows: PostgreSQL compares \
             with _wcscoll_l, which no Windows sort key reproduces (RP-2116)"
                .into(),
        ))
    }
}

/// A C library locale per locale, opened once a thread, as PostgreSQL
/// caches a `pg_locale_t` per collation for the backend's life.
struct LocaleHandle(sys::Locale);

impl Drop for LocaleHandle {
    fn drop(&mut self) {
        sys::free(&self.0);
    }
}

thread_local! {
    static LIBC_LOCALES: std::cell::RefCell<std::collections::HashMap<String, std::rc::Rc<LocaleHandle>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// `pg_newlocale_from_collation`'s libc branch: the locale, or
/// `could not create locale` when the host no longer has it.
fn libc_locale(locale: &str) -> Result<std::rc::Rc<LocaleHandle>> {
    if let Some(h) = LIBC_LOCALES.with(|m| m.borrow().get(locale).cloned()) {
        return Ok(h);
    }
    let name = std::ffi::CString::new(locale)
        .map_err(|_| Error::Sqlstate("22023", format!("could not create locale \"{locale}\"")))?;
    // `report_newlocale_failure`: neither `_create_locale` nor every
    // `newlocale` sets errno, and PostgreSQL reports ENOENT then.
    let Some(loc) = sys::open(&name) else {
        return Err(Error::Sqlstate(
            "22023",
            format!("could not create locale \"{locale}\": No such file or directory"),
        ));
    };
    let h = std::rc::Rc::new(LocaleHandle(loc));
    LIBC_LOCALES.with(|m| m.borrow_mut().insert(locale.to_string(), h.clone()));
    Ok(h)
}

/// The text's key under `locale`: bytes whose order is the C library
/// comparison `varstr_cmp` makes on this platform.
fn libc_key(locale: &str, text: &str) -> Result<Vec<u8>> {
    let h = libc_locale(locale)?;
    sys::key(&h.0, text)
}

/// Whether ordering under `collation` compares two values, not their sort
/// keys: a libc collation on Windows, which `varstr_cmp` compares with
/// `_wcscoll_l`, an order no Windows sort key reproduces (RP-2116). An
/// ORDER BY under it is keyed by [`COMPARATOR_KEY`], which the sort
/// compares by [`compare`]; an operator, an extreme, a partition bound and
/// a hypothetical row each call the same comparison.
pub fn orders_by_comparator(collation: &str) -> bool {
    cfg!(windows) && matches!(resolve(collation), Ok(Resolved::Libc { .. }))
}

/// `__coll_cmp(collation, text)`: an ORDER BY key under a collation that
/// orders by a comparator ([`orders_by_comparator`]).
pub const COMPARATOR_KEY: &str = "__coll_cmp";

/// `__coll_compare(collation, l, r)`: [`compare`] as -1, 0 or 1, for an
/// ordering operator under such a collation (`l < r` is `... < 0`).
pub const COMPARE_FN: &str = "__coll_compare";

/// `__coll_extreme(collation, 'min' | 'max', values)`: the least or
/// greatest of an array's non-null texts by [`compare`], for `min`, `max`,
/// `LEAST` and `GREATEST` under such a collation.
pub const EXTREME_FN: &str = "__coll_extreme";

/// The least (or `greatest`) of `values`' non-null texts under `collation`,
/// NULL when there is none: `text_smaller` / `text_larger` folded over
/// them, which keep the first of two that compare equal.
pub fn extreme(collation: &str, greatest: bool, values: &[Bson]) -> Result<Bson> {
    let mut best: Option<&str> = None;
    for v in values {
        let Bson::String(t) = v else { continue };
        best = Some(match best {
            None => t,
            Some(b) => {
                let ord = compare(collation, t, b)?;
                let wins = if greatest { ord.is_gt() } else { ord.is_lt() };
                if wins {
                    t
                } else {
                    b
                }
            }
        });
    }
    Ok(best.map_or(Bson::Null, |t| Bson::String(t.to_string())))
}

thread_local! {
    /// An ORDER BY that compares by [`compare`] is evaluating its keys.
    static COMPARATOR_SORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` as the ORDER BY that compares `__coll_cmp` keys by [`compare`]:
/// only there is the key its text.
pub fn with_comparator_sort<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            COMPARATOR_SORT.with(|c| c.set(self.0));
        }
    }
    let _reset = Reset(COMPARATOR_SORT.with(|c| c.replace(true)));
    f()
}

/// The value of `__coll_cmp(collation, text)`: the text tagged with its
/// collation (`{COMPARED: collation, "t": text}`), which the sort's
/// comparator reads back with [`compared_text`] and compares by
/// [`compare`]; its locale is opened as `varstr_cmp` opens it (`could not
/// create locale` first). The tag travels with the value, so a sort that
/// copies or spills its keys still compares them this way. Anywhere but a
/// sort key the order is refused by name: nothing there compares by the
/// comparator (RP-2116).
pub fn comparator_key(collation: &str, text: &str) -> Result<Bson> {
    if !COMPARATOR_SORT.with(std::cell::Cell::get) {
        return Err(Error::FeatureNotSupported(
            "ordering under a libc collation is not supported on Windows here: PostgreSQL \
             compares with _wcscoll_l, which no Windows sort key reproduces (RP-2116)"
                .into(),
        ));
    }
    compared_value(collation, text)
}

/// `text` tagged with the collation it compares under, for a caller that
/// compares two such values with [`compare_tagged`] itself (a sort's
/// comparator, a partition bound's `partition_rbound_cmp`). The locale is
/// opened here, as `varstr_cmp` opens it: `could not create locale` first.
pub fn compared_value(collation: &str, text: &str) -> Result<Bson> {
    if let Resolved::Libc { locale } = resolve(collation)? {
        libc_locale(&locale)?;
    }
    Ok(Bson::Document(
        bson::doc! { COMPARED: collation, "t": text },
    ))
}

/// Two [`compared_value`]s by [`compare`], under the first one's collation;
/// `None` when either is not one.
pub fn compare_tagged(a: &Bson, b: &Bson) -> Option<Result<std::cmp::Ordering>> {
    let ((collation, x), (_, y)) = (compared_text(a)?, compared_text(b)?);
    Some(compare(collation, x, y))
}

/// The field naming the collation in a [`comparator_key`] value.
const COMPARED: &str = "\u{1}coll_cmp";

/// A [`comparator_key`] value's collation and text.
pub fn compared_text(value: &Bson) -> Option<(&str, &str)> {
    let Bson::Document(d) = value else {
        return None;
    };
    match (d.len(), d.get(COMPARED), d.get("t")) {
        (2, Some(Bson::String(c)), Some(Bson::String(t))) => Some((c, t)),
        _ => None,
    }
}

/// `varstr_cmp` of two texts under `collation`: equal bytes are equal;
/// otherwise a libc collation's own comparison (`_wcscoll_l` on Windows,
/// `strcoll_l` elsewhere), a tie then broken by the bytes ("we follow
/// Perl's lead and sort 'equal' strings according to strcmp"). Any other
/// collation compares by its sort keys.
pub fn compare(collation: &str, a: &str, b: &str) -> Result<std::cmp::Ordering> {
    if a == b {
        return Ok(std::cmp::Ordering::Equal);
    }
    let by_locale = match resolve(collation)? {
        Resolved::Libc { locale } => {
            let h = libc_locale(&locale)?;
            sys::compare(&h.0, a, b)?
        }
        _ => sort_key(collation, a)?.cmp(&sort_key(collation, b)?),
    };
    Ok(by_locale.then_with(|| a.as_bytes().cmp(b.as_bytes())))
}

/// `__coll_compare` of two values: two texts by [`compare`]; two arrays as
/// `array_cmp` compares them under the collation -- element by element (a
/// NULL element after every value, two NULLs equal), then the fewer
/// elements first, then the fewer dimensions.
pub fn compare_values(collation: &str, a: &Bson, b: &Bson) -> Result<std::cmp::Ordering> {
    use std::cmp::Ordering;
    fn flat<'a>(v: &'a Bson, out: &mut Vec<&'a Bson>, depth: usize, dims: &mut usize) {
        match v {
            Bson::Array(items) => {
                *dims = (*dims).max(depth + 1);
                for i in items {
                    flat(i, out, depth + 1, dims);
                }
            }
            other => out.push(other),
        }
    }
    match (a, b) {
        (Bson::Array(_), Bson::Array(_)) => {
            let (mut fa, mut fb, mut da, mut db) = (Vec::new(), Vec::new(), 0, 0);
            flat(a, &mut fa, 0, &mut da);
            flat(b, &mut fb, 0, &mut db);
            for (x, y) in fa.iter().zip(&fb) {
                let ord = match (x, y) {
                    (Bson::Null, Bson::Null) => Ordering::Equal,
                    (Bson::Null, _) => Ordering::Greater,
                    (_, Bson::Null) => Ordering::Less,
                    (x, y) => compare_values(collation, x, y)?,
                };
                if ord != Ordering::Equal {
                    return Ok(ord);
                }
            }
            Ok(fa.len().cmp(&fb.len()).then(da.cmp(&db)))
        }
        (Bson::String(x), Bson::String(y)) => compare(collation, x, y),
        _ => Err(Error::Internal("__coll_compare arguments".into())),
    }
}

/// The collation an ORDER BY key compares under by [`compare`], where the
/// key is `__coll_cmp('<collation>', ...)`.
pub fn comparator_order(expr: &crate::ColumnExpr) -> Option<&str> {
    let crate::ColumnExpr::Row { expr, .. } = expr else {
        return None;
    };
    match key_call(expr)? {
        (COMPARATOR_KEY, collation, _) => Some(collation),
        _ => None,
    }
}

/// `__coll_key('<collation>', value)` or `__coll_cmp('<collation>', value)`,
/// which the rewrite makes of a sort key under a collation: the function,
/// the collation and the value keyed.
fn key_call(node: &pg_query::protobuf::Node) -> Option<(&str, &str, &pg_query::protobuf::Node)> {
    let Some(N::FuncCall(f)) = node.node.as_ref() else {
        return None;
    };
    let name = match f.funcname.as_slice() {
        [n] => match n.node.as_ref() {
            Some(N::String(s)) => s.sval.as_str(),
            _ => return None,
        },
        _ => return None,
    };
    if name != COMPARATOR_KEY && name != "__coll_key" {
        return None;
    }
    let [collation, value] = f.args.as_slice() else {
        return None;
    };
    match collation.node.as_ref() {
        Some(N::AConst(c)) => match c.val.as_ref() {
            Some(pg_query::protobuf::a_const::Val::Sval(s)) => Some((name, s.sval.as_str(), value)),
            _ => None,
        },
        _ => None,
    }
}

/// The value a sort key under a collation keys: `x` of the `__coll_key` or
/// `__coll_cmp` call the rewrite made of `x COLLATE c`. An ordered-set
/// aggregate sorts by the key and answers from the value.
pub fn keyed_value(node: &pg_query::protobuf::Node) -> Option<&pg_query::protobuf::Node> {
    key_call(node).map(|(_, _, value)| value)
}

/// Whether a sort key is `__coll_cmp(...)`: one the sort compares by
/// [`compare`], which only a sort over computed keys does.
pub fn is_comparator_key(node: &pg_query::protobuf::Node) -> bool {
    matches!(key_call(node), Some((COMPARATOR_KEY, ..)))
}

/// The collation a sort key expression keys its value under.
pub fn key_collation(expr: &crate::ColumnExpr) -> Option<&str> {
    let crate::ColumnExpr::Row { expr, .. } = expr else {
        return None;
    };
    key_call(expr).map(|(_, collation, _)| collation)
}

/// What a sort key under `collation` makes of `text`: its tagged text where
/// the collation orders by its comparator, its sort key elsewhere. A
/// hypothetical-set aggregate's direct argument compares with the sorted
/// rows' keys as this.
pub fn order_key(collation: &str, text: &str) -> Result<Bson> {
    if orders_by_comparator(collation) {
        compared_value(collation, text)
    } else {
        sort_key(collation, text).map(Bson::String)
    }
}

/// PostgreSQL 15.19's ICU collations, as `pg_collation` lists them there:
/// see the file's header for the ones left out.
const ICU_COLLATIONS: &str = include_str!("pg_icu_collations.tsv");

/// The built-in ICU collations served here, as `(oid, name, ICU locale)`.
/// A `<tag>-x-icu` name is a collation only when it is one of these, as in
/// PostgreSQL, where `initdb` creates one per locale its ICU knows.
pub fn icu_collations() -> impl Iterator<Item = (i64, &'static str, &'static str)> {
    // At the oids the reference cluster gave them. PostgreSQL's own follow
    // its host's libc imports (12341 + the number imported); every recorded
    // initdb oid from 12341 up would move with them, which is not modelled
    // (RP-1546's follow-on). The imports take the reference's 372 slots
    // before these, then oids above every recorded one.
    ICU_COLLATIONS
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut p = l.split('\t');
            Some((p.next()?.parse().ok()?, p.next()?, p.next()?))
        })
}

/// The recorded ICU collations by name: `(locale, collversion)`. Read once:
/// `pg_collation`'s rows ask for every built-in's version, and a scan of the
/// table per name made each read of the catalog quadratic in it (RP-1768).
fn icu_by_name(
) -> &'static std::collections::HashMap<&'static str, (&'static str, Option<&'static str>)> {
    static BY_NAME: std::sync::OnceLock<
        std::collections::HashMap<&'static str, (&'static str, Option<&'static str>)>,
    > = std::sync::OnceLock::new();
    BY_NAME.get_or_init(|| {
        let mut by_name = std::collections::HashMap::new();
        for l in ICU_COLLATIONS.lines() {
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let mut p = l.split('\t');
            let (Some(_oid), Some(name), Some(locale)) = (p.next(), p.next(), p.next()) else {
                continue;
            };
            // The first line of a name, as the scans this replaces found.
            by_name.entry(name).or_insert((locale, p.next()));
        }
        by_name
    })
}

/// The `collversion` the recorded ICU collation `name` has.
pub fn icu_collation_version(name: &str) -> Option<&'static str> {
    icu_by_name().get(name).and_then(|(_, v)| *v)
}

/// The ICU locale of a built-in ICU collation.
fn icu_builtin(name: &str) -> Option<&'static str> {
    icu_by_name().get(name).map(|(l, _)| *l)
}

/// Is `locale` one ICU can build a collator for? (`CREATE COLLATION`'s
/// check.)
pub fn valid_icu_locale(locale: &str) -> bool {
    build(locale).is_some()
}

/// The value of a `-u-` keyword in a locale tag (`ks` of `und-u-ks-level2`).
fn keyword<'a>(locale: &'a str, key: &str) -> Option<&'a str> {
    let lower = locale;
    let parts: Vec<&str> = lower.split(['-', '_']).collect();
    let u = parts.iter().position(|p| p.eq_ignore_ascii_case("u"))?;
    let rest = &parts[u + 1..];
    let i = rest.iter().position(|p| p.eq_ignore_ascii_case(key))?;
    rest.get(i + 1).copied().filter(|v| v.len() > 2)
}

/// The `kc` keyword: on for `true` or `yes`, or with no value at all
/// (`-u-kc`, BCP 47's `true`).
fn case_level(locale: &str) -> bool {
    let parts: Vec<&str> = locale.split(['-', '_']).collect();
    let Some(u) = parts.iter().position(|p| p.eq_ignore_ascii_case("u")) else {
        return false;
    };
    let rest = &parts[u + 1..];
    let Some(i) = rest.iter().position(|p| p.eq_ignore_ascii_case("kc")) else {
        return false;
    };
    match rest.get(i + 1) {
        Some(v) if v.len() > 2 => v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes"),
        _ => true,
    }
}

/// Language and script pairs that PostgreSQL's ICU orders as the language
/// alone. ICU4C has no tailoring for them, and its fallback drops the
/// script (`az-Cyrl` -> `az`). ICU4X falls back to the root instead. Each
/// pair was measured against PostgreSQL 15.19 (`az-Cyrl-x-icu` orders as
/// `az-x-icu`, not as `und-x-icu`).
const SCRIPT_ORDERS_AS_LANGUAGE: [(&str, &str); 5] = [
    ("az", "Cyrl"),
    ("hi", "Latn"),
    ("pa", "Arab"),
    ("uz", "Arab"),
    ("uz", "Cyrl"),
];

/// A collator over ICU4X's compiled data, or over the generated data of a
/// locale that data does not tailor (`icu_data`).
enum Built {
    Compiled(CollatorBorrowed<'static>),
    Generated(Box<Collator>),
    /// A collator with a literal rewrite applied before keying: the conjunct
    /// tailoring CLDR has for mr / kok / as (`&ह<क्ष`, `&হ<ক্ষ`) that ICU4X
    /// does not apply (RP-005). Each rule rewrites a conjunct to the anchor
    /// letter plus one U+FFFD per rule position: U+FFFD is a symbol, whose
    /// primary sorts above every script letter, so the conjunct lands
    /// immediately after the anchor yet still above anything the anchor
    /// prefixes (क्षा after हा, which a zero-width joiner would not give),
    /// and successive rules list their conjuncts in order.
    Rewritten(Box<Built>, &'static [(&'static str, &'static str)]),
}

/// The Devanagari conjuncts and where CLDR's mr/kok tailoring puts them:
/// `क्ष` after ह, then `ज्ञ` (measured on PostgreSQL 15.19, 2026-10-18).
const DEVANAGARI_CONJUNCTS: &[(&str, &str)] = &[("क्ष", "ह\u{fffd}"), ("ज्ञ", "ह\u{fffd}\u{fffd}")];
/// Bengali's single tailored conjunct (Assamese, `as`): `ক্ষ` after হ.
const BENGALI_CONJUNCTS: &[(&str, &str)] = &[("ক্ষ", "হ\u{fffd}")];

impl Built {
    /// The strength and case level the collator keys to: what levels its
    /// sort key holds ([`icu4c_layout`]).
    fn levels(&self) -> (Strength, bool) {
        let options = match self {
            Built::Compiled(c) => c.resolved_options(),
            Built::Generated(c) => c.as_borrowed().resolved_options(),
            Built::Rewritten(inner, _) => return inner.levels(),
        };
        (options.strength, options.case_level == CaseLevel::On)
    }

    fn write_sort_key_to(&self, text: &str, key: &mut Vec<u8>) {
        match self {
            Built::Compiled(c) => {
                let _ = c.write_sort_key_to(text, key);
            }
            Built::Generated(c) => {
                let _ = c.as_borrowed().write_sort_key_to(text, key);
            }
            Built::Rewritten(inner, rules) => {
                // The common string has no conjunct: no copy, no rewrite.
                if rules.iter().any(|(from, _)| text.contains(from)) {
                    let rewritten: String = rules
                        .iter()
                        .fold(text.to_string(), |s, (from, to)| s.replace(from, to));
                    inner.write_sort_key_to(&rewritten, key);
                } else {
                    inner.write_sort_key_to(text, key);
                }
            }
        }
    }
}

/// The conjunct tailoring for `parsed`'s locale, if CLDR has one that ICU4X
/// does not apply: mr and kok in Devanagari, as in Bengali.
fn conjunct_tailoring(
    parsed: &icu_locale::Locale,
) -> Option<&'static [(&'static str, &'static str)]> {
    let language = parsed.id.language.as_str().to_string();
    let script = parsed.id.script.map(|s| s.as_str().to_string());
    match (language.as_str(), script.as_deref()) {
        ("mr" | "kok", None | Some("Deva")) => Some(DEVANAGARI_CONJUNCTS),
        ("as", None | Some("Beng")) => Some(BENGALI_CONJUNCTS),
        _ => None,
    }
}

fn build(locale: &str) -> Option<Built> {
    let mut parsed: icu_locale::Locale = locale.parse().ok()?;
    // `kok-Latn` orders as the root on PostgreSQL (measured 2026-10-18);
    // ICU4X would build kok's Devanagari collation for the Latn script.
    if parsed.id.language.as_str() == "kok"
        && parsed.id.script.is_some_and(|s| s.as_str() == "Latn")
    {
        parsed = "und".parse().ok()?;
    }
    if let Some(script) = parsed.id.script {
        let language = parsed.id.language;
        if SCRIPT_ORDERS_AS_LANGUAGE
            .iter()
            .any(|(l, s)| language.as_str() == *l && script.as_str() == *s)
        {
            // ICU4C ends at the language (`pa-Arab-PK` -> `pa-Arab` -> `pa`),
            // so the region goes too: ICU4X would read `pa-PK` as
            // `pa-Arab-PK` and fall back to the root again.
            parsed.id.script = None;
            parsed.id.region = None;
        }
    }
    let prefs = CollatorPreferences::from(&parsed);
    let mut options = CollatorOptions::default();
    options.strength = match keyword(locale, "ks")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("level1") => Some(Strength::Primary),
        Some("level2") => Some(Strength::Secondary),
        Some("level3") => Some(Strength::Tertiary),
        Some("level4") => Some(Strength::Quaternary),
        Some("identic") => Some(Strength::Identical),
        _ => None,
    };
    if keyword(locale, "ka").is_some_and(|v| v.eq_ignore_ascii_case("shifted")) {
        options.alternate_handling = Some(AlternateHandling::Shifted);
    }
    // `kc`: the case level, between the secondary and tertiary levels, so
    // `und-u-ks-level1-kc-true` tells `a` from `A` but not from `á`.
    if case_level(locale) {
        options.case_level = Some(CaseLevel::On);
    }
    let built = if crate::icu_data::covers(parsed.id.language.as_str()) {
        Built::Generated(Box::new(crate::icu_data::collator(prefs, options)?))
    } else {
        Built::Compiled(Collator::try_new(prefs, options).ok()?)
    };
    // The conjunct rule is a property of the LOCALE, so it applies however
    // the collator was built.
    Some(match conjunct_tailoring(&parsed) {
        Some(rules) => Built::Rewritten(Box::new(built), rules),
        None => built,
    })
}

/// `f` over the collator for ICU `locale`, built once per thread.
fn with_collator<T>(locale: &str, f: impl FnOnce(&Built) -> T) -> Result<T> {
    COLLATORS.with(|c| {
        let mut cache = c.borrow_mut();
        if !cache.contains_key(locale) {
            let collator = build(locale).ok_or_else(|| {
                Error::Sqlstate("22023", format!("could not create locale \"{locale}\""))
            })?;
            cache.insert(locale.to_string(), collator);
        }
        Ok(f(&cache[locale]))
    })
}

/// The sort key of `text` under ICU `locale`, as bytes.
fn icu_key(locale: &str, text: &str) -> Result<Vec<u8>> {
    with_collator(locale, |collator| {
        let mut key = Vec::new();
        collator.write_sort_key_to(text, &mut key);
        key
    })
}

/// ICU4C's `ucol_getSortKey` bytes for `text` under ICU `locale`,
/// terminating NUL included: what PostgreSQL's `hashtext` hashes under a
/// nondeterministic collation ([`hash_key`]).
fn icu4c_key(locale: &str, text: &str) -> Result<Vec<u8>> {
    with_collator(locale, |collator| {
        let mut key = Vec::new();
        collator.write_sort_key_to(text, &mut key);
        let (strength, case_level) = collator.levels();
        icu4c_layout(&key, strength, case_level)
    })
}

/// An ICU4X sort key laid out as ICU4C lays its out. Both write the same
/// weights (ICU4X's writer is a port of `CollationKeys::
/// writeSortKeyUpToQuaternary`), but ICU4X keeps the `01` that ends each
/// level after the primary, where ICU4C drops it (`SortKeyLevel::appendTo`
/// writes all but its trailing NO_CE byte), and ICU4X writes no
/// terminating `00`. The case level ends without one in both, and the
/// identical level is last. Measured against ICU4C 79 (the reference
/// PostgreSQL 15.20's) at every strength, shifted and not, and with `kc`.
fn icu4c_layout(key: &[u8], strength: Strength, case_level: bool) -> Vec<u8> {
    // The levels after the primary, each with whether it ends in a `01`.
    let mut levels: Vec<bool> = Vec::new();
    if strength != Strength::Primary {
        levels.push(true);
    }
    if case_level {
        levels.push(false);
    }
    if !matches!(strength, Strength::Primary | Strength::Secondary) {
        levels.push(true);
    }
    if matches!(strength, Strength::Quaternary | Strength::Identical) {
        levels.push(true);
    }
    if strength == Strength::Identical {
        levels.push(false);
    }
    // No level holds a `01` but as a separator or its end: weights avoid
    // bytes 00..02, and case nibbles and BOCSU bytes are above them.
    let mut out = Vec::with_capacity(key.len() + 1);
    let mut rest = key;
    let primary = rest.iter().position(|b| *b == 1).unwrap_or(rest.len());
    out.extend_from_slice(&rest[..primary]);
    rest = &rest[primary..];
    for ends in levels {
        // The separator.
        let Some((&1, after)) = rest.split_first() else {
            break;
        };
        out.push(1);
        let len = after.iter().position(|b| *b == 1).unwrap_or(after.len());
        out.extend_from_slice(&after[..len]);
        rest = &after[len..];
        if ends {
            rest = rest.get(1..).unwrap_or_default();
        }
    }
    out.push(0);
    out
}

/// The bytes PostgreSQL's `hashtext` / `hashbpchar` hash for `text` under
/// `collation`: the ICU sort key under a nondeterministic collation, so
/// that values it calls equal hash alike; `None` under any other, whose
/// hash is of the text's own bytes.
pub fn hash_key(collation: &str, text: &str) -> Result<Option<Vec<u8>>> {
    Ok(match resolve(collation)? {
        Resolved::Icu {
            locale,
            deterministic: false,
        } => Some(icu4c_key(&locale, text)?),
        _ => None,
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// `__coll_key(collation, text)`: a string whose order AND equality are the
/// collation's. See the module header.
pub fn sort_key(collation: &str, text: &str) -> Result<String> {
    if collation == INDETERMINATE {
        return Err(indeterminate());
    }
    if collation == INDETERMINATE_HASH {
        return Err(Error::Sqlstate(
            "42P22",
            "could not determine which collation to use for string hashing".into(),
        ));
    }
    Ok(match resolve(collation)? {
        // Byte order: the text's own bytes, hex, keep that order.
        Resolved::Bytes => hex(text.as_bytes()),
        Resolved::Lower => hex(lower(text).as_bytes()),
        // Deterministic, as every libc collation is: equal under
        // `strcoll_l`, then byte order (`varstr_cmp`'s `strcmp`).
        Resolved::Libc { locale } => {
            format!(
                "{}!{}",
                hex(&libc_key(&locale, text)?),
                hex(text.as_bytes())
            )
        }
        Resolved::Icu {
            locale,
            deterministic,
        } => {
            let key = hex(&icu_key(&locale, text)?);
            if deterministic {
                format!("{key}!{}", hex(text.as_bytes()))
            } else {
                key
            }
        }
    })
}

/// `value` with each string in it, at any depth of an array, replaced by
/// its [`sort_key`]: two values so keyed compare as the collation does.
pub fn keyed(collation: &str, value: &Bson) -> Result<Bson> {
    Ok(match value {
        Bson::String(s) => Bson::String(sort_key(collation, s)?),
        Bson::Array(items) => Bson::Array(
            items
                .iter()
                .map(|v| keyed(collation, v))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// citext's `lower`: the database's (simple, per-character) case mapping.
pub fn lower(text: &str) -> String {
    text.chars().map(crate::scalar::simple_lower).collect()
}

/// `__coll_keyv(collation, text)`: the sort key carrying its text after a
/// `|`, so an extreme (`min`, `greatest`) can be read back.
pub fn sort_key_with_value(collation: &str, text: &str) -> Result<String> {
    Ok(format!("{}|{text}", sort_key(collation, text)?))
}

/// `__coll_value(key)`: the text a key was made from.
pub fn key_value(key: &str) -> String {
    key.split_once('|')
        .map_or_else(String::new, |(_, t)| t.to_string())
}

/// The collatable types.
pub fn collatable(ty: &str) -> bool {
    matches!(
        ty,
        "text"
            | "varchar"
            | "bpchar"
            | "name"
            | "unknown"
            | "citext"
            | "character varying"
            | "character"
    ) || ty.ends_with("[]") && collatable(ty.trim_end_matches("[]"))
        // A domain takes its base type's collation (`DefineDomain`), so it
        // is collatable when its innermost base is (RP-769).
        || crate::domains::base_type_and_typmod(ty).is_some_and(|(base, _, _)| collatable(&base))
}

/// A `COLLATE` clause's collation name.
/// Every `COLLATE` in a statement names a collation that exists: 42704 at
/// the clause otherwise, as PostgreSQL's parse analysis reports it. Checked
/// once here because some paths that only ORDER by a collation (an
/// aggregate's `ORDER BY ... COLLATE`) fell back to no ordering at all.
pub(crate) fn check_clauses(stmt: &N) -> Result<()> {
    let check = |cc: &pg_query::protobuf::CollateClause| -> Result<()> {
        resolve(&clause_name(cc)).map(|_| ()).inspect_err(|_| {
            if cc.location >= 0 {
                crate::set_error_location(cc.location);
            }
        })
    };
    // Over a column the type comes first (`int_col COLLATE "x"` is 42804
    // `collations are not supported by type integer`), which only the
    // planner can tell; it checks those itself.
    let over_column = |cc: &pg_query::protobuf::CollateClause| {
        matches!(
            cc.arg.as_deref().and_then(|a| a.node.as_ref()),
            Some(N::ColumnRef(_))
        )
    };
    for (n, _, _, _) in stmt.nodes() {
        match n {
            pg_query::NodeRef::CollateClause(cc) if !over_column(cc) => check(cc)?,
            // The node walk does not enter an aggregate's own ORDER BY.
            pg_query::NodeRef::FuncCall(f) => {
                for o in &f.agg_order {
                    let Some(N::SortBy(sb)) = o.node.as_ref() else {
                        continue;
                    };
                    let Some(inner) = sb.node.as_deref().and_then(|x| x.node.as_ref()) else {
                        continue;
                    };
                    for (m, _, _, _) in inner.nodes() {
                        if let pg_query::NodeRef::CollateClause(cc) = m {
                            check(cc)?;
                        }
                    }
                    if let N::CollateClause(cc) = inner {
                        check(cc)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn clause_name(cc: &pg_query::protobuf::CollateClause) -> String {
    cc.collname
        .iter()
        .filter_map(|n| match n.node.as_ref()? {
            N::String(s) => Some(s.sval.clone()),
            _ => None,
        })
        .next_back()
        .unwrap_or_default()
}

fn def_text(arg: Option<&pg_query::protobuf::Node>) -> Option<String> {
    match arg?.node.as_ref()? {
        N::String(s) => Some(s.sval.clone()),
        N::TypeName(t) => Some(type_name_of(t)),
        N::Boolean(b) => Some(b.boolval.to_string()),
        N::Integer(i) => Some(i.ival.to_string()),
        N::List(l) => l.items.iter().rev().find_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        }),
        _ => None,
    }
}

fn truth(v: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" | "t" => Ok(true),
        "false" | "off" | "no" | "0" | "f" => Ok(false),
        _ => Err(Error::Sqlstate(
            "22023",
            "deterministic requires a Boolean value".into(),
        )),
    }
}

/// `CREATE COLLATION [IF NOT EXISTS] name (provider = ..., locale = ...,
/// deterministic = ...)` or `... FROM existing`.
pub(crate) fn plan_create(d: &pg_query::protobuf::DefineStmt) -> Result<Statement> {
    let name = d
        .defnames
        .iter()
        .rev()
        .find_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let (mut provider, mut locale, mut lc_collate, mut lc_ctype, mut deterministic, mut from) = (
        None::<String>,
        None::<String>,
        None::<String>,
        None::<String>,
        None::<bool>,
        None::<String>,
    );
    for e in &d.definition {
        let Some(N::DefElem(e)) = e.node.as_ref() else {
            continue;
        };
        let v = def_text(e.arg.as_deref());
        match e.defname.to_ascii_lowercase().as_str() {
            "provider" => provider = v,
            "locale" => locale = v,
            "lc_collate" => lc_collate = v,
            "lc_ctype" => lc_ctype = v,
            "deterministic" => deterministic = Some(truth(&v.unwrap_or_default())?),
            "version" => {}
            "from" => from = v,
            other => {
                set_error_location(e.location);
                return Err(Error::Sqlstate(
                    "42601",
                    format!("collation attribute \"{other}\" not recognized"),
                ));
            }
        }
    }
    let collation = if let Some(source) = from {
        match source.as_str() {
            "C" | "POSIX" | "ucs_basic" | "default" => UserCollation {
                name,
                provider: 'c',
                locale: if source == "POSIX" {
                    "POSIX".into()
                } else {
                    "C".into()
                },
                deterministic: true,
                oid: 0,
            },
            _ => match user_collations().into_iter().find(|u| u.name == source) {
                Some(u) => UserCollation { name, oid: 0, ..u },
                None => match icu_builtin(&source) {
                    Some(locale) => UserCollation {
                        name,
                        provider: 'i',
                        locale: locale.to_string(),
                        deterministic: true,
                        oid: 0,
                    },
                    None => return Err(does_not_exist(&source)),
                },
            },
        }
    } else {
        let provider = match provider.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("libc") => 'c',
            Some("icu") => 'i',
            Some(other) => {
                return Err(Error::Sqlstate(
                    "42P17",
                    format!("unrecognized collation provider: {other}"),
                ))
            }
        };
        let deterministic = deterministic.unwrap_or(true);
        if provider == 'c' && !deterministic {
            return Err(Error::FeatureNotSupported(
                "nondeterministic collations not supported with this provider".into(),
            ));
        }
        let locale = if provider == 'i' {
            locale.ok_or_else(|| {
                Error::Sqlstate("42P17", "parameter \"locale\" must be specified".into())
            })?
        } else {
            match (locale, lc_collate, lc_ctype) {
                (Some(l), _, _) => l,
                (None, Some(c), Some(_)) => c,
                (None, None, _) => {
                    return Err(Error::Sqlstate(
                        "42P17",
                        "parameter \"lc_collate\" must be specified".into(),
                    ))
                }
                (None, Some(_), None) => {
                    return Err(Error::Sqlstate(
                        "42P17",
                        "parameter \"lc_ctype\" must be specified".into(),
                    ))
                }
            }
        };
        UserCollation {
            name,
            provider,
            locale,
            deterministic,
            oid: 0,
        }
    };
    Ok(Statement::CreateCollation {
        collation,
        if_not_exists: d.if_not_exists,
    })
}

/// `DROP COLLATION [IF EXISTS] name [, ...] [CASCADE]`.
pub(crate) fn plan_drop(d: &pg_query::protobuf::DropStmt) -> Result<Statement> {
    let names = d
        .objects
        .iter()
        .filter_map(|o| match o.node.as_ref() {
            Some(N::List(l)) => l.items.iter().rev().find_map(|n| match n.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.clone()),
                _ => None,
            }),
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect();
    Ok(Statement::DropCollation {
        names,
        if_exists: d.missing_ok,
        cascade: pg_query::protobuf::DropBehavior::try_from(d.behavior)
            == Ok(pg_query::protobuf::DropBehavior::DropCascade),
    })
}

/// citext's operators where the planner's own passes cannot see them, run
/// on a statement with its tables known (RP-178):
///
/// - the byte-order comparisons (`~<~` and the rest) arrive here as `<`
///   over operands `pattern_ops` wrapped in `COLLATE "C"` (location -1):
///   over a citext operand they compare the lowered strings, as
///   `citext_pattern_lt` does;
/// - `OPERATOR(s.=)` (or `<`, ...) named with citext's schema is citext's
///   comparison of the lowered strings whether or not the path reaches
///   `s`; named with `pg_catalog` it is text's.
pub fn citext_operators(
    node: &mut N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> crate::Result<()> {
    let Some(schema) = crate::extension_schema("citext") else {
        return Ok(());
    };
    // A walk of the whole statement: a cancellation point first and every
    // so many nodes, as between every pass.
    crate::cancel::check()?;
    let tables: Vec<TableDef> = node
        .nodes()
        .into_iter()
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::RangeVar(r) => lookup(&r.relname),
            _ => None,
        })
        .collect();
    let citext_operand = |n: &pg_query::protobuf::Node| -> bool {
        match n.node.as_ref() {
            Some(N::TypeCast(tc)) => tc.type_name.as_ref().is_some_and(|t| {
                t.array_bounds.is_empty() && is_citext_type(&crate::type_name_of(t))
            }),
            Some(N::ColumnRef(c)) => {
                let Some(N::String(name)) = c.fields.last().and_then(|f| f.node.as_ref()) else {
                    return false;
                };
                let mut types = tables
                    .iter()
                    .filter_map(|t| t.columns.iter().find(|col| col.name == name.sval))
                    .map(|col| is_citext_type(&col.pg_type));
                types.next().is_some_and(|first| first && types.all(|t| t))
            }
            _ => false,
        }
    };
    // SAFETY: the pointers `nodes_mut` hands out point into `node`, which
    // outlives the loop; each AExpr is changed in place, never replaced.
    unsafe {
        let nodes = node.nodes_mut();
        crate::cancel::check()?;
        for (i, (n, _, _)) in nodes.into_iter().enumerate() {
            if i % 4096 == 0 {
                crate::cancel::check()?;
            }
            let pg_query::NodeMut::AExpr(e) = n else {
                continue;
            };
            let e = &mut *e;
            let parts: Vec<String> = e
                .name
                .iter()
                .filter_map(|n| match n.node.as_ref()? {
                    N::String(s) => Some(s.sval.clone()),
                    _ => None,
                })
                .collect();
            let comparison = |op: &str| matches!(op, "=" | "<>" | "<" | "<=" | ">" | ">=");
            match parts.as_slice() {
                // `pattern_ops`'s `COLLATE "C"` over a citext operand.
                [op] if comparison(op) => {
                    for side in [&mut e.lexpr, &mut e.rexpr] {
                        let Some(N::CollateClause(cc)) =
                            side.as_deref_mut().and_then(|n| n.node.as_mut())
                        else {
                            continue;
                        };
                        if cc.location != -1 {
                            continue;
                        }
                        if let Some(arg) = cc.arg.take() {
                            cc.arg = Some(Box::new(if citext_operand(&arg) {
                                lowered_fn(*arg)
                            } else {
                                *arg
                            }));
                        }
                    }
                }
                [s, op] if comparison(op) && (*s == schema || s == "pg_catalog") => {
                    let citext = [e.lexpr.as_deref(), e.rexpr.as_deref()]
                        .into_iter()
                        .flatten()
                        .any(&citext_operand);
                    if !citext {
                        continue;
                    }
                    let to: fn(pg_query::protobuf::Node) -> pg_query::protobuf::Node =
                        if *s == schema { lowered_fn } else { as_text_fn };
                    for side in [&mut e.lexpr, &mut e.rexpr] {
                        if let Some(arg) = side.take() {
                            *side = Some(Box::new(to(*arg)));
                        }
                    }
                    e.name = vec![crate::string_node(op)];
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn as_text_fn(arg: pg_query::protobuf::Node) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(arg)),
            type_name: Some(crate::type_name_node("text")),
            location: -1,
        }))),
    }
}

fn lowered_fn(arg: pg_query::protobuf::Node) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
            funcname: vec![crate::string_node("lower")],
            args: vec![as_text_fn(arg)],
            funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
            location: -1,
            ..Default::default()
        }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ordered(locale: &str, words: &[&str]) -> String {
        let mut keyed: Vec<(Vec<u8>, &str)> = words
            .iter()
            .map(|w| (icu_key(locale, w).unwrap(), *w))
            .collect();
        keyed.sort();
        keyed.iter().map(|(_, w)| *w).collect::<Vec<_>>().join(",")
    }

    /// PostgreSQL 15.19 (`ORDER BY w COLLATE "haw-x-icu"` and
    /// `"ln-CD-x-icu"`): tailorings ICU4X's compiled data lacks, from the
    /// generated data (`icu_data`).
    #[test]
    fn generated_tailorings_order_as_postgres() {
        assert_eq!(ordered("haw", &["a", "e", "b", "o"]), "a,e,o,b");
        assert_eq!(ordered("haw-US", &["a", "e", "b", "o"]), "a,e,o,b");
        assert_eq!(ordered("ln-CD", &["ə", "ɛ", "f"]), "ɛ,ə,f");
        assert_eq!(ordered("und", &["ə", "ɛ", "f"]), "ə,ɛ,f");
    }

    /// PostgreSQL 15.19 orders these script variants as their language
    /// (`ORDER BY w COLLATE "az-Cyrl-x-icu"` and so on), not as the root.
    #[test]
    fn script_variants_order_as_their_language() {
        let words = ["i", "ı", "h", "x", "q", "k", "ch", "c", "ç", "d"];
        let root = "c,ç,ch,d,h,i,ı,k,q,x";
        assert_eq!(ordered("und", &words), root);
        for az in ["az-Cyrl", "az-Cyrl-AZ"] {
            assert_eq!(ordered(az, &words), "c,ch,ç,d,h,x,ı,i,k,q", "{az}");
        }
        for uz in ["uz-Cyrl", "uz-Arab"] {
            assert_eq!(ordered(uz, &words), "c,ç,d,h,i,ı,k,q,x,ch", "{uz}");
        }
        for name in [
            "az-Cyrl-x-icu",
            "az-Cyrl-AZ-x-icu",
            "hi-Latn-IN-x-icu",
            "pa-Arab-PK-x-icu",
            "uz-Arab-AF-x-icu",
            "uz-Cyrl-UZ-x-icu",
        ] {
            assert!(icu_builtin(name).is_some(), "{name}");
        }
    }

    /// RP-005: the conjunct tailoring CLDR has for mr / kok / as that ICU4X
    /// does not apply, measured on PostgreSQL 15.19 (2026-10-18): `क्ष` and
    /// `ज्ञ` sort after `ह` (`क्ष` first); Assamese `ক্ষ` after `হ`.
    #[test]
    fn conjunct_tailorings_order_as_postgres() {
        assert_eq!(ordered("mr", &["क", "क्ष", "ख", "ह"]), "क,ख,ह,क्ष");
        assert_eq!(ordered("mr-IN", &["क", "ज्ञ", "क्ष", "ह"]), "क,ह,क्ष,ज्ञ");
        assert_eq!(ordered("kok", &["क", "क्ष", "ख", "ह"]), "क,ख,ह,क्ष");
        assert_eq!(ordered("kok-Deva-IN", &["क", "क्ष", "ख", "ह"]), "क,ख,ह,क्ष");
        assert_eq!(ordered("as", &["ক", "ক্ষ", "খ", "হ"]), "ক,খ,হ,ক্ষ");
        assert_eq!(ordered("as-IN", &["ক", "ক্ষ", "খ", "হ"]), "ক,খ,হ,ক্ষ");
        // The conjunct keeps its place above anything the anchor prefixes:
        // क्षा sorts after हा.
        assert_eq!(ordered("mr", &["क्षा", "हा"]), "हा,क्षा");
    }

    /// RP-005: `kok-Latn` orders as the root (measured on PostgreSQL 15.19),
    /// and `en-US-u-va-posix` — its `va` variant — by codepoints
    /// (` `<`!`<`0`<`9`<`Z`<`a`, `a0`<`aa`, `~` last), which is what
    /// `Resolved::Bytes` compares by.
    #[test]
    fn kok_latn_orders_as_root_and_posix_as_bytes() {
        let words = &["a", "A", "b", "z", "á", "ä", "1", " "];
        assert_eq!(ordered("kok-Latn", words), ordered("und", words));
        assert_eq!(ordered("kok-Latn-IN", words), ordered("und", words));
        let key = |t: &str| sort_key("en-US-u-va-posix-x-icu", t).unwrap();
        assert!(key("a0") < key("aa"), "'0' sorts before 'a'");
        assert!(key("Z") < key("a"), "uppercase before lowercase");
        assert!(key(" ") < key("!"), "space first");
        assert!(key("~") > key("z"), "'~' (0x7E) sorts after letters");
    }

    /// RP-1436: the key PostgreSQL's `hashtext` hashes under a
    /// nondeterministic collation, `ucol_getSortKey`'s bytes with their NUL,
    /// as ICU4C 79 writes them (PostgreSQL 15.20, Homebrew), at each
    /// strength and with `ka` and `kc`.
    #[test]
    fn icu4c_keys_are_icu4cs_bytes() {
        let key = |locale: &str, text: &str| hex(&icu4c_key(locale, text).unwrap());
        for (locale, text, icu4c) in [
            ("und-u-ks-level1", "a", "2b00"),
            ("und-u-ks-level1", "", "00"),
            ("und-u-ks-level2", "A", "2b010500"),
            ("und-u-ks-level2", "", "0100"),
            ("und-u-ks-level2", "a b-c", "2b042d050e2f010900"),
            ("und-u-ks-level3", "A", "2b010501dc00"),
            ("und-u-ks-level3", "", "010100"),
            ("und-u-ks-level4", "a b-c", "2b042d050e2f010901090100"),
            ("und-u-ks-level4-ka-shifted", "-", "010101050e00"),
            ("und-u-ks-level4-ka-shifted", "a", "2b01050105011c00"),
            ("und-u-ks-identic", "a", "2b0105010501019200"),
            ("und-u-ks-identic", "", "0101010100"),
            ("und-u-ks-identic-ka-shifted", "-", "010101050e015e00"),
            ("und-u-ks-level1-kc-true", "a", "2b0100"),
            ("und-u-ks-level1-kc-true", "A", "2b01f000"),
            ("und-u-ks-level2-kc-true", "A", "2b010501f000"),
            ("und-u-ks-level3-kc", "a", "2b010501010500"),
            ("und-u-ks-level3-kc", "A", "2b010501f001dc00"),
        ] {
            assert_eq!(key(locale, text), icu4c, "{locale} {text:?}");
        }
        // `hashtextextended('a' COLLATE ci, 0)` there, `ci` level 2.
        let a = icu4c_key("und-u-ks-level2", "a").unwrap();
        assert_eq!(
            crate::hashpart::hash_bytes_extended(&a, 0) as i64,
            6_114_878_613_555_879_726
        );
    }

    /// Windows: a libc collation the host has opens, as in PostgreSQL,
    /// but no sort KEY is made under it: it orders by the `_wcscoll_l`
    /// comparison (RP-2116), and a use that still asks for a key is refused
    /// by name.
    #[cfg(windows)]
    #[test]
    fn windows_refuses_ordering_under_a_libc_collation() {
        assert!(libc_locale("en_US.utf8").is_ok());
        let err = libc_key("en_US.utf8", "co-op").unwrap_err();
        assert!(
            matches!(&err, Error::FeatureNotSupported(m) if m.contains("RP-2116")),
            "{err:?}"
        );
    }

    /// `varstr_cmp`'s WIN32 branch under `en_US.utf8`: PostgreSQL 14.24 and
    /// 15.20 for Windows order these words so (RP-2116's gap test).
    #[cfg(windows)]
    #[test]
    fn windows_compares_a_libc_collation_by_wcscoll_l() {
        let loc = libc_locale("en_US.utf8").unwrap();
        let mut words = vec![
            "co-op", "coop", "ab-", "aB", "Ab", "ab", "a-b", "a b", "it's", "its", "cote", "côte",
            "ab--", "-ab",
        ];
        words.sort_by(|a, b| {
            sys::compare(&loc.0, a, b)
                .unwrap()
                .then_with(|| a.as_bytes().cmp(b.as_bytes()))
        });
        assert_eq!(
            words,
            [
                "-ab", "a-b", "a b", "ab", "ab-", "ab--", "aB", "Ab", "co-op", "coop", "cote",
                "côte", "it's", "its"
            ]
        );
    }

    /// A comparator key is its text tagged with the collation, and only a
    /// sort key's evaluation makes one: anywhere else it is refused by name.
    #[test]
    fn a_comparator_key_is_made_only_for_a_sort() {
        let err = comparator_key("C", "ab").unwrap_err();
        assert!(
            matches!(&err, Error::FeatureNotSupported(m) if m.contains("RP-2116")),
            "{err:?}"
        );
        let key = with_comparator_sort(|| comparator_key("C", "ab")).unwrap();
        assert_eq!(compared_text(&key), Some(("C", "ab")));
        assert_eq!(compared_text(&Bson::String("ab".into())), None);
        // The flag does not outlive the sort key.
        assert!(comparator_key("C", "ab").is_err());
    }

    /// A value tagged outside a sort (a partition bound, a hypothetical
    /// row) compares with another by the collation; anything else does not.
    #[test]
    fn tagged_values_compare_by_their_collation() {
        use std::cmp::Ordering;
        let tag = |t: &str| compared_value("C", t).unwrap();
        let cmp = |a: &str, b: &str| compare_tagged(&tag(a), &tag(b)).unwrap().unwrap();
        assert_eq!(cmp("Ab", "ab"), Ordering::Less);
        assert_eq!(cmp("ab", "ab"), Ordering::Equal);
        assert_eq!(cmp("b", "ab"), Ordering::Greater);
        assert!(compare_tagged(&tag("a"), &Bson::String("a".into())).is_none());
        // What a sort key under a collation makes of a text: its key where
        // the collation is keyed, as `__coll_key` answers.
        if !orders_by_comparator("C") {
            assert_eq!(
                order_key("C", "ab").unwrap(),
                Bson::String(sort_key("C", "ab").unwrap())
            );
        }
    }

    /// The value a collation's sort key keys is read back from the call
    /// the rewrite made, and nothing else is taken for one.
    #[test]
    fn a_sort_key_call_names_its_value() {
        let expr = |sql: &str| crate::enum_order::parse_expr(sql).unwrap();
        let key = expr("SELECT __coll_key('C', lower(x))");
        assert!(keyed_value(&key).is_some_and(|v| matches!(v.node, Some(N::FuncCall(_)))));
        assert!(!is_comparator_key(&key));
        assert!(is_comparator_key(&expr("SELECT __coll_cmp('C', x)")));
        assert!(keyed_value(&expr("SELECT lower(x)")).is_none());
        assert!(keyed_value(&expr("SELECT __coll_key('C')")).is_none());
    }

    /// `array_cmp`'s order, and `text_larger` / `text_smaller` folded.
    #[test]
    fn values_compare_as_array_cmp_and_extremes_skip_nulls() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let t = |s: &str| Bson::String(s.into());
        let arr = |v: Vec<Bson>| Bson::Array(v);
        let cmp = |a: &Bson, b: &Bson| compare_values("C", a, b).unwrap();
        assert_eq!(cmp(&t("a"), &t("b")), Less);
        assert_eq!(cmp(&arr(vec![t("a")]), &arr(vec![t("a"), t("b")])), Less);
        assert_eq!(cmp(&arr(vec![t("b")]), &arr(vec![t("a"), t("b")])), Greater);
        assert_eq!(
            cmp(&arr(vec![t("a"), Bson::Null]), &arr(vec![t("a"), t("z")])),
            Greater
        );
        assert_eq!(cmp(&arr(vec![Bson::Null]), &arr(vec![Bson::Null])), Equal);
        let values = [Bson::Null, t("b"), t("a"), Bson::Null, t("c")];
        assert_eq!(extreme("C", false, &values).unwrap(), t("a"));
        assert_eq!(extreme("C", true, &values).unwrap(), t("c"));
        assert_eq!(extreme("C", true, &[Bson::Null]).unwrap(), Bson::Null);
    }

    /// A locale the host does not have is PostgreSQL's
    /// `report_newlocale_failure`, on either platform.
    #[test]
    fn a_missing_locale_is_could_not_create_locale() {
        let err = libc_key("xx_NOWHERE.NONE", "a").unwrap_err();
        assert!(
            matches!(&err, Error::Sqlstate("22023", m)
                if m == "could not create locale \"xx_NOWHERE.NONE\": No such file or directory"),
            "{err:?}"
        );
    }
}
