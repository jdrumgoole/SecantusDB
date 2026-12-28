//! The host's libc collations, imported as PostgreSQL's `initdb` imports
//! them (`pg_import_system_collations`, `commands/collationcmds.c`), RP-1546.
//!
//! PostgreSQL runs `locale -a` once, when the cluster is created, and
//! writes one `pg_collation` row per usable locale, then one per
//! encoding-stripped alias (`en_US.utf8` -> `en_US`). Those rows live in
//! `template1`, so every database made later has them, and they are never
//! re-read from the host: a cluster moved to a machine with other locales
//! keeps its own list. The import here runs when a store is created and
//! is persisted with it, for the same reason.
//!
//! Everything below the host probe is a pure function of `locale -a`'s
//! output, so the algorithm is tested without the host.
//!
//! On Windows PostgreSQL 15 imports no libc collations: the `locale -a`
//! half of `pg_import_system_collations` is compiled only `!defined(WIN32)`
//! (16 added an `EnumSystemLocalesEx` import). A store made there starts
//! with none, and the pure algorithm below goes unused on that host,
//! though a store made on a POSIX host still carries its list across.
#![cfg_attr(not(unix), allow(dead_code))]

/// `PG_SQL_ASCII`: a C / POSIX locale, which PostgreSQL does not import
/// (the catalog has `C` and `POSIX` already).
pub(crate) const PG_SQL_ASCII: i32 = 0;
/// `PG_UTF8`.
pub(crate) const PG_UTF8: i32 = 6;
/// `PG_ENCODING_BE_LAST` (`PG_KOI8U`): an encoding above it is client-only.
const PG_ENCODING_BE_LAST: i32 = 34;

/// The oid `initdb` gives `ucs_basic` in PostgreSQL 15: the first one
/// `setup_collation` assigns. (PostgreSQL 16 fixed it at 962.)
pub(crate) const UCS_BASIC_OID: i64 = 12340;
/// The first oid an imported collation takes.
pub(crate) const FIRST_IMPORTED_OID: i64 = UCS_BASIC_OID + 1;
/// How many imports the reference cluster made (macOS, 2026-10-18): its
/// ICU collations, and every initdb object after them, are recorded at
/// the oids that follow those, so an import takes one of these slots
/// first. PostgreSQL numbers the ICU collations right after its host's
/// own imports instead; moving every recorded oid from 12341 up with the
/// host is RP-1546's follow-on, not modelled.
const REFERENCE_IMPORTS: i64 = 372;
/// Where imports past the reference's count go: above every oid the
/// recorded catalogs use (the highest is near 14400) and below
/// `FirstNormalObjectId` (16384).
const OVERFLOW_FIRST_OID: i64 = 15000;
const FIRST_NORMAL_OBJECT_ID: i64 = 16384;

/// `chklocale.c`'s `encoding_match_list`: a CODESET spelling as the
/// PostgreSQL encoding it names. Matched ignoring ASCII case
/// (`pg_strcasecmp`), as there.
const ENCODING_MATCH_LIST: &[(i32, &str)] = &[
    (1, "EUC-JP"),
    (1, "eucJP"),
    (1, "IBM-eucJP"),
    (1, "sdeckanji"),
    (1, "CP20932"),
    (2, "EUC-CN"),
    (2, "eucCN"),
    (2, "IBM-eucCN"),
    (2, "GB2312"),
    (2, "dechanzi"),
    (2, "CP20936"),
    (3, "EUC-KR"),
    (3, "eucKR"),
    (3, "IBM-eucKR"),
    (3, "deckorean"),
    (3, "5601"),
    (3, "CP51949"),
    (4, "EUC-TW"),
    (4, "eucTW"),
    (4, "IBM-eucTW"),
    (4, "cns11643"),
    (PG_UTF8, "UTF-8"),
    (PG_UTF8, "utf8"),
    (PG_UTF8, "CP65001"),
    (8, "ISO-8859-1"),
    (8, "ISO8859-1"),
    (8, "iso88591"),
    (8, "CP28591"),
    (9, "ISO-8859-2"),
    (9, "ISO8859-2"),
    (9, "iso88592"),
    (9, "CP28592"),
    (10, "ISO-8859-3"),
    (10, "ISO8859-3"),
    (10, "iso88593"),
    (10, "CP28593"),
    (11, "ISO-8859-4"),
    (11, "ISO8859-4"),
    (11, "iso88594"),
    (11, "CP28594"),
    (12, "ISO-8859-9"),
    (12, "ISO8859-9"),
    (12, "iso88599"),
    (12, "CP28599"),
    (13, "ISO-8859-10"),
    (13, "ISO8859-10"),
    (13, "iso885910"),
    (14, "ISO-8859-13"),
    (14, "ISO8859-13"),
    (14, "iso885913"),
    (15, "ISO-8859-14"),
    (15, "ISO8859-14"),
    (15, "iso885914"),
    (16, "ISO-8859-15"),
    (16, "ISO8859-15"),
    (16, "iso885915"),
    (16, "CP28605"),
    (17, "ISO-8859-16"),
    (17, "ISO8859-16"),
    (17, "iso885916"),
    (22, "KOI8-R"),
    (22, "CP20866"),
    (34, "KOI8-U"),
    (34, "CP21866"),
    (20, "CP866"),
    (21, "CP874"),
    (29, "CP1250"),
    (23, "CP1251"),
    (23, "ansi-1251"),
    (24, "CP1252"),
    (30, "CP1253"),
    (31, "CP1254"),
    (32, "CP1255"),
    (18, "CP1256"),
    (33, "CP1257"),
    (19, "CP1258"),
    (25, "ISO-8859-5"),
    (25, "ISO8859-5"),
    (25, "iso88595"),
    (25, "CP28595"),
    (26, "ISO-8859-6"),
    (26, "ISO8859-6"),
    (26, "iso88596"),
    (26, "CP28596"),
    (27, "ISO-8859-7"),
    (27, "ISO8859-7"),
    (27, "iso88597"),
    (27, "CP28597"),
    (28, "ISO-8859-8"),
    (28, "ISO8859-8"),
    (28, "iso88598"),
    (28, "CP28598"),
    (35, "SJIS"),
    (35, "PCK"),
    (35, "CP932"),
    (35, "SHIFT_JIS"),
    (36, "BIG5"),
    (36, "BIG5HKSCS"),
    (36, "Big5-HKSCS"),
    (36, "CP950"),
    (37, "GBK"),
    (37, "CP936"),
    (38, "UHC"),
    (38, "CP949"),
    (40, "JOHAB"),
    (40, "CP1361"),
    (39, "GB18030"),
    (39, "CP54936"),
    (41, "SJIS_2004"),
    (PG_SQL_ASCII, "US-ASCII"),
];

/// `pg_get_encoding_from_locale` after the CODESET is read: the encoding
/// a CODESET names, or `None` (PostgreSQL's -1). `darwin` is macOS's
/// kluge: a locale reporting an empty CODESET is UTF-8 there.
pub(crate) fn encoding_of_codeset(codeset: &str, darwin: bool) -> Option<i32> {
    if let Some((enc, _)) = ENCODING_MATCH_LIST
        .iter()
        .find(|(_, name)| name.eq_ignore_ascii_case(codeset))
    {
        return Some(*enc);
    }
    if darwin && codeset.is_empty() {
        return Some(PG_UTF8);
    }
    None
}

/// One imported libc collation, as `pg_collation` holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LibcCollation {
    pub oid: i64,
    pub name: String,
    /// `collcollate` and `collctype`: the `locale -a` name.
    pub locale: String,
    pub encoding: i32,
    /// `collversion`.
    pub version: Option<String>,
}

/// `normalize_libc_locale_name`: the name with every encoding tag
/// (`.utf8`, `.ISO8859-1`) removed, when there was one.
fn normalize_libc_locale_name(old: &str) -> Option<String> {
    let bytes = old.as_bytes();
    let mut out = String::with_capacity(old.len());
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            changed = true;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    changed.then_some(out)
}

/// `get_collation_actual_version` for a libc collation: the C library's
/// version (`gnu_get_libc_version` on glibc), and none for `C`, `C.*`
/// and `POSIX`, which never change.
fn libc_collation_version(locale: &str, libc_version: Option<&str>) -> Option<String> {
    let c_like = locale.eq_ignore_ascii_case("C")
        || locale.eq_ignore_ascii_case("POSIX")
        || locale
            .get(..2)
            .is_some_and(|p| p.eq_ignore_ascii_case("C."));
    if c_like {
        None
    } else {
        libc_version.map(str::to_string)
    }
}

/// `pg_import_system_collations`' libc half over `locale -a`'s output:
/// every usable locale under its own name, in the order listed, then its
/// encoding-stripped alias, the aliases sorted by locale name, each made
/// only if no collation of that name and encoding exists yet. Oids are
/// handed out from [`FIRST_IMPORTED_OID`] in creation order, as
/// `GetNewOidWithIndex` hands them out during `initdb`.
#[cfg(test)]
fn import(
    locale_a: &str,
    encoding_of: impl Fn(&str) -> Option<i32>,
    libc_version: Option<&str>,
) -> Vec<LibcCollation> {
    let mut out = import_all(locale_a, encoding_of, libc_version);
    // No oid left below `FirstNormalObjectId`: `import_from_host` logs how
    // many, never drops them unsaid.
    out.retain(|c| c.oid < FIRST_NORMAL_OBJECT_ID);
    out
}

/// [`import`] with no oid limit.
fn import_all(
    locale_a: &str,
    encoding_of: impl Fn(&str) -> Option<i32>,
    libc_version: Option<&str>,
) -> Vec<LibcCollation> {
    let mut out: Vec<LibcCollation> = Vec::new();
    let mut aliases: Vec<(String, String, i32)> = Vec::new();
    let exists = |out: &[LibcCollation], name: &str, enc: i32| {
        // Collation names are unique per encoding (`pg_collation`'s
        // `(collname, collencoding, collnamespace)` key); `C` and `POSIX`
        // are in the catalog already, for every encoding (-1).
        matches!(name, "C" | "POSIX" | "ucs_basic" | "default")
            || out.iter().any(|c| c.name == name && c.encoding == enc)
    };
    for locale in locale_a.lines() {
        // A name `fgets` read whole (PostgreSQL skips one too long for its
        // buffer, which `lines` cannot produce here).
        if locale.is_empty() || !locale.is_ascii() {
            continue;
        }
        let Some(enc) = encoding_of(locale) else {
            continue;
        };
        if !(0..=PG_ENCODING_BE_LAST).contains(&enc) || enc == PG_SQL_ASCII {
            continue;
        }
        if !exists(&out, locale, enc) {
            out.push(LibcCollation {
                oid: 0,
                name: locale.to_string(),
                locale: locale.to_string(),
                encoding: enc,
                version: libc_collation_version(locale, libc_version),
            });
        }
        if let Some(alias) = normalize_libc_locale_name(locale) {
            aliases.push((locale.to_string(), alias, enc));
        }
    }
    // `qsort` by locale name (`cmpaliases`: strcmp).
    aliases.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (locale, alias, enc) in aliases {
        if !exists(&out, &alias, enc) {
            out.push(LibcCollation {
                oid: 0,
                name: alias,
                version: libc_collation_version(&locale, libc_version),
                locale,
                encoding: enc,
            });
        }
    }
    for (i, c) in out.iter_mut().enumerate() {
        c.oid = import_oid(i as i64);
    }
    out
}

/// The oid of the `n`th import (from 0): the reference's slots, then the
/// overflow range.
fn import_oid(n: i64) -> i64 {
    if n < REFERENCE_IMPORTS {
        FIRST_IMPORTED_OID + n
    } else {
        OVERFLOW_FIRST_OID + (n - REFERENCE_IMPORTS)
    }
}

/// How many imports fit below `FirstNormalObjectId`.
#[cfg(test)]
const IMPORT_CAPACITY: usize =
    (REFERENCE_IMPORTS + FIRST_NORMAL_OBJECT_ID - OVERFLOW_FIRST_OID) as usize;

/// Where the store keeps its imported collations: beside the databases
/// (`DatabaseRegistry`'s namespace), since every database has them.
const NAMESPACE: &str = "__secantus_pg__";
const COLLECTION: &str = "system_collations";

/// Install the store's imported libc collations for the planner, importing
/// them from the host first when the store has none recorded: a new store,
/// or one an older server made (whose catalog then gains them, as
/// `pg_import_system_collations` would). Never re-read once recorded: a
/// store moved to another host keeps its own list, as a cluster does.
pub(crate) fn install(storage: &secantus_storage::Storage) -> secantus_storage::Result<()> {
    let list = if storage.collection_exists(NAMESPACE, COLLECTION)? {
        let mut v: Vec<LibcCollation> = storage
            .find_matching(NAMESPACE, COLLECTION, &bson::Document::new())?
            .iter()
            .map(|b| {
                crate::decode_doc(b)
                    .map_err(|e| secantus_storage::StorageError::Bson(format!("{e:?}")))
                    .and_then(|d| {
                        from_doc(&d).ok_or_else(|| {
                            secantus_storage::StorageError::Internal(format!(
                                "unreadable system collation record: {d}"
                            ))
                        })
                    })
            })
            .collect::<secantus_storage::Result<_>>()?;
        v.sort_by_key(|c| c.oid);
        v
    } else {
        // Asked once a process: one that has confined itself after `prepare`
        // may run no command.
        static HOST: std::sync::OnceLock<Vec<LibcCollation>> = std::sync::OnceLock::new();
        let v = HOST.get_or_init(import_from_host).clone();
        storage.create_collection(NAMESPACE, COLLECTION)?;
        if !v.is_empty() {
            let docs = v
                .iter()
                .map(|c| {
                    let mut buf = Vec::new();
                    secantus_core::bsondoc::write(&to_doc(c), &mut buf)
                        .map_err(|e| secantus_storage::StorageError::Bson(e.to_string()))?;
                    Ok(buf)
                })
                .collect::<secantus_storage::Result<Vec<_>>>()?;
            storage.insert(NAMESPACE, COLLECTION, docs, true)?;
        }
        v
    };
    secantus_pgplan::collation::set_system_libc_collations(
        list.into_iter()
            .map(|c| secantus_pgplan::collation::SystemCollation {
                oid: c.oid,
                name: c.name,
                locale: c.locale,
                encoding: c.encoding,
                version: c.version,
            })
            .collect(),
    );
    Ok(())
}

fn to_doc(c: &LibcCollation) -> bson::Document {
    bson::doc! {
        "_id": c.oid,
        "name": &c.name,
        "locale": &c.locale,
        "encoding": c.encoding,
        "version": c.version.clone().map_or(bson::Bson::Null, bson::Bson::String),
    }
}

fn from_doc(d: &bson::Document) -> Option<LibcCollation> {
    Some(LibcCollation {
        oid: d.get_i64("_id").ok()?,
        name: d.get_str("name").ok()?.to_string(),
        locale: d.get_str("locale").ok()?.to_string(),
        encoding: d.get_i32("encoding").ok()?,
        version: d.get_str("version").ok().map(str::to_string),
    })
}

/// Windows: none, as PostgreSQL 15 imports none there (see the module
/// header), and with no warning, which is in the compiled-out half too.
#[cfg(not(unix))]
pub(crate) fn import_from_host() -> Vec<LibcCollation> {
    Vec::new()
}

/// The host's own answers to what [`import`] asks: `locale -a`'s output,
/// each locale's CODESET, and the C library's version.
#[cfg(unix)]
pub(crate) fn import_from_host() -> Vec<LibcCollation> {
    let listed = std::process::Command::new("locale")
        .arg("-a")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let all = import_all(&listed, host_encoding, host_libc_version().as_deref());
    let usable = all.len();
    let out: Vec<LibcCollation> = all
        .into_iter()
        .filter(|c| c.oid < FIRST_NORMAL_OBJECT_ID)
        .collect();
    // `pg_import_system_collations` warns the same when `locale -a` gave
    // nothing it could use (a host without the command, or without
    // locales).
    if usable == 0 {
        eprintln!("secantusd-pg: WARNING:  no usable system locales were found");
    }
    if usable > out.len() {
        eprintln!(
            "secantusd-pg: the host lists {usable} usable locales; the first {} were imported as \
             collations, {} had no oid left below 16384 (RP-1546)",
            out.len(),
            usable - out.len()
        );
    }
    out
}

// The `libc` crate does not declare it for Apple targets, where
// `<xlocale/_langinfo.h>` does.
#[cfg(target_os = "macos")]
extern "C" {
    fn nl_langinfo_l(item: libc::nl_item, loc: libc::locale_t) -> *mut libc::c_char;
}
#[cfg(all(unix, not(target_os = "macos")))]
use libc::nl_langinfo_l;

/// `pg_get_encoding_from_locale(locale)`: C and POSIX are SQL_ASCII;
/// otherwise the locale's CODESET, read without touching the process's
/// own locale (`newlocale` / `nl_langinfo_l`, where PostgreSQL swaps
/// `setlocale` back and forth).
#[cfg(unix)]
fn host_encoding(locale: &str) -> Option<i32> {
    if locale.eq_ignore_ascii_case("C") || locale.eq_ignore_ascii_case("POSIX") {
        return Some(PG_SQL_ASCII);
    }
    let name = std::ffi::CString::new(locale).ok()?;
    // SAFETY: `name` is a valid C string; the locale object is freed
    // before return, and the CODESET string is copied out first.
    let codeset = unsafe {
        let loc = libc::newlocale(libc::LC_CTYPE_MASK, name.as_ptr(), std::ptr::null_mut());
        if loc.is_null() {
            return None;
        }
        let p = nl_langinfo_l(libc::CODESET, loc);
        let s = if p.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
        };
        libc::freelocale(loc);
        s?
    };
    encoding_of_codeset(&codeset, cfg!(target_os = "macos"))
}

/// The C library's version, where PostgreSQL records one: glibc's.
#[cfg(unix)]
fn host_libc_version() -> Option<String> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `gnu_get_libc_version` returns a static C string.
        let v = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
        Some(v.to_string_lossy().into_owned())
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux_enc(l: &str) -> Option<i32> {
        if l == "C" || l == "POSIX" {
            return Some(PG_SQL_ASCII);
        }
        let codeset = l
            .split_once('.')
            .map(|(_, c)| c.split('@').next().unwrap_or(c));
        match codeset {
            Some(c) => encoding_of_codeset(c, false),
            None => Some(8), // a bare glibc name is ISO-8859-1
        }
    }

    /// The Linux box's `locale -a` (2026-12-02) gives what PostgreSQL
    /// 15.20's `initdb` made there: C.utf8 12341, en_US.utf8 12342, and
    /// the alias en_US 12343; versions only on the en_US pair.
    #[test]
    fn the_linux_box_imports_what_postgresql_did() {
        let got = import("C\nC.utf8\nPOSIX\nen_US.utf8\n", linux_enc, Some("2.39"));
        let rows: Vec<_> = got
            .iter()
            .map(|c| {
                (
                    c.oid,
                    c.name.as_str(),
                    c.locale.as_str(),
                    c.encoding,
                    c.version.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (12341, "C.utf8", "C.utf8", 6, None),
                (12342, "en_US.utf8", "en_US.utf8", 6, Some("2.39")),
                (12343, "en_US", "en_US.utf8", 6, Some("2.39")),
            ]
        );
    }

    /// An alias is made after every listed name, and not when that name
    /// is itself listed with the same encoding.
    #[test]
    fn an_alias_never_shadows_a_listed_locale() {
        let got = import("de_DE.utf8\nde_DE\nde_DE@euro\n", linux_enc, None);
        let names: Vec<_> = got.iter().map(|c| (c.name.as_str(), c.encoding)).collect();
        // de_DE (LATIN1) is listed; de_DE.utf8's alias de_DE is UTF8, a
        // different encoding, so it is made as well.
        assert_eq!(
            names,
            vec![
                ("de_DE.utf8", 6),
                ("de_DE", 8),
                ("de_DE@euro", 8),
                ("de_DE", 6)
            ]
        );
    }

    #[test]
    fn non_ascii_unknown_and_client_only_locales_are_skipped() {
        let enc = |l: &str| match l {
            "ja_JP.sjis" => Some(35),
            "xx_XX.weird" => None,
            _ => linux_enc(l),
        };
        let got = import(
            "bokm\u{e5}l\nja_JP.sjis\nxx_XX.weird\nfr_FR.utf8\n",
            enc,
            None,
        );
        let names: Vec<_> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["fr_FR.utf8", "fr_FR"]);
    }

    #[test]
    fn aliases_go_in_locale_name_order() {
        let got = import("en_US.utf8\nen_GB.utf8\n", linux_enc, None);
        let names: Vec<_> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["en_US.utf8", "en_GB.utf8", "en_GB", "en_US"]);
    }

    /// Past the reference's 372 slots, imports go above every recorded
    /// oid; past 16383 there is none left.
    #[test]
    fn imports_past_the_reference_count_go_above_the_recorded_oids() {
        let listed: String = (0..2000).map(|i| format!("l{i:04}\n")).collect();
        let got = import(&listed, |_| Some(PG_UTF8), None);
        assert_eq!(got.len(), IMPORT_CAPACITY);
        assert_eq!(got[0].oid, 12341);
        assert_eq!(got[371].oid, 12712);
        assert_eq!(got[372].oid, 15000);
        assert_eq!(got.last().map(|c| c.oid), Some(16383));
    }

    #[test]
    fn normalize_strips_every_encoding_tag() {
        assert_eq!(
            normalize_libc_locale_name("en_US.utf8").as_deref(),
            Some("en_US")
        );
        assert_eq!(
            normalize_libc_locale_name("br_FR.iso885915@euro").as_deref(),
            Some("br_FR@euro")
        );
        assert_eq!(normalize_libc_locale_name("en_US"), None);
    }

    #[test]
    fn codesets_match_ignoring_case_and_darwin_reads_empty_as_utf8() {
        assert_eq!(encoding_of_codeset("utf-8", false), Some(PG_UTF8));
        assert_eq!(encoding_of_codeset("ANSI_X3.4-1968", false), None);
        assert_eq!(encoding_of_codeset("", false), None);
        assert_eq!(encoding_of_codeset("", true), Some(PG_UTF8));
    }
}
