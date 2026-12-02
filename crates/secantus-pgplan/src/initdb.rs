//! Where `initdb`'s objects from 12341 up are numbered, on this host
//! (RP-1546).
//!
//! PostgreSQL 15's `initdb` hands out oids in creation order from one
//! counter. After `ucs_basic` (12340) it imports the host's libc locales
//! (`pg_import_system_collations`), then the ICU collations of the ICU
//! library it links, and then makes the snowball dictionaries,
//! `information_schema` and `plpgsql`. So every oid from 12341 up moves
//! with the host: on the reference cluster this server's catalogs are
//! recorded from (macOS, PostgreSQL 15.19, 2026-10-18) the 372 libc
//! imports put `und-x-icu` at 12713 and, after 907 ICU collations,
//! `information_schema` at 13679; PostgreSQL 15.20 on Ubuntu 24.04 (3
//! imports, ICU 74's 852) has them at 12344 and 13255.
//!
//! Every recorded file and literal keeps the reference's numbers, and is
//! read through [`oid`] / [`key`], which give the number the same object
//! has on the host a store was created on ([`Layout`], persisted with the
//! store and installed once per process before anything is read). An oid
//! below 12341 or from 16384 never moves.

use std::sync::OnceLock;

use crate::host_icu::HostIcuCollation;
use crate::libc_import::LibcCollation;

/// The oid PostgreSQL 15's `initdb` gives `ucs_basic`, the first
/// `setup_collation` makes; the imports follow it, then the ICU ones.
pub const UCS_BASIC_OID: i64 = 12340;
/// The first oid an imported collation takes.
pub const FIRST_IMPORTED_OID: i64 = UCS_BASIC_OID + 1;
/// `FirstNormalObjectId`.
pub const FIRST_NORMAL_OBJECT_ID: i64 = 16384;
/// How many libc collations the reference cluster imported.
pub const REFERENCE_LIBC_IMPORTS: i64 = 372;
/// The reference cluster's `und-x-icu`, its first ICU collation.
pub const REFERENCE_FIRST_ICU_OID: i64 = FIRST_IMPORTED_OID + REFERENCE_LIBC_IMPORTS;
/// How many ICU collations the reference cluster made.
pub const REFERENCE_ICU_COUNT: i64 = 907;
/// The reference cluster's first oid after its ICU collations (the
/// snowball dictionaries' `dsnowball_init`).
pub const REFERENCE_AFTER_ICU: i64 = REFERENCE_FIRST_ICU_OID + REFERENCE_ICU_COUNT;
/// The last oid the reference cluster's `initdb` handed out (the
/// `plpgsql` extension's last `pg_init_privs`-era object): the recorded
/// catalogs use none above it.
pub const REFERENCE_LAST_INITDB_OID: i64 = 14043;
/// Where a reference-numbered store put libc imports past the 372 slots.
const REFERENCE_OVERFLOW_FIRST_OID: i64 = 15000;

/// The reference cluster's ICU collations (`pg_icu_collations.tsv`).
const RECORDED_ICU: &str = include_str!("pg_icu_collations.tsv");

/// How a store's `initdb` oids are numbered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Numbering {
    /// As `initdb` numbers them on the host the store was created on.
    Host,
    /// As on the reference cluster: a store an older server made (whose
    /// objects already have those oids), or one made with
    /// `SECANTUS_PG_REFERENCE_INITDB=1`, which reproduces the reference's
    /// recorded answers on any host.
    Reference,
}

/// One built-in ICU collation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcuCollation {
    pub name: String,
    pub locale: String,
    pub version: Option<String>,
    /// `get_icu_locale_comment`'s, when read from the host's ICU; a
    /// recorded list's comments are kept by name elsewhere.
    pub comment: Option<String>,
}

impl From<HostIcuCollation> for IcuCollation {
    fn from(c: HostIcuCollation) -> Self {
        Self {
            name: c.name,
            locale: c.locale,
            version: c.version,
            comment: c.comment,
        }
    }
}

/// What decides a store's `initdb` numbering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub numbering: Numbering,
    /// The oids the libc imports take after `ucs_basic`.
    pub libc_slots: i64,
    /// The ICU collations, in oid order from `12341 + libc_slots`.
    pub icu: Vec<IcuCollation>,
    /// The list was read from the host's ICU (its comments are ICU's),
    /// rather than the recorded reference list.
    pub icu_from_host: bool,
}

/// The recorded reference ICU collations, without comments.
pub fn recorded_icu() -> Vec<IcuCollation> {
    RECORDED_ICU
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut p = l.split('\t');
            let (_oid, name, locale) = (p.next()?, p.next()?, p.next()?);
            Some(IcuCollation {
                name: name.to_string(),
                locale: locale.to_string(),
                version: p.next().map(str::to_string),
                comment: None,
            })
        })
        .collect()
}

/// The reference ICU collations by their recorded oid, in oid order.
fn recorded_icu_names() -> &'static [(i64, String)] {
    static NAMES: OnceLock<Vec<(i64, String)>> = OnceLock::new();
    NAMES.get_or_init(|| {
        RECORDED_ICU
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| {
                let mut p = l.split('\t');
                Some((p.next()?.parse().ok()?, p.next()?.to_string()))
            })
            .collect()
    })
}

impl Layout {
    /// The reference cluster's own numbering.
    pub fn reference() -> Self {
        Self {
            numbering: Numbering::Reference,
            libc_slots: REFERENCE_LIBC_IMPORTS,
            icu: recorded_icu(),
            icu_from_host: false,
        }
    }

    /// `initdb`'s numbering on a host that imported `libc_imports` libc
    /// collations and whose ICU made `icu` (`None`: no ICU library, so the
    /// recorded list stands in).
    pub fn host(libc_imports: usize, icu: Option<Vec<IcuCollation>>) -> Self {
        let (icu, icu_from_host) = match icu {
            Some(list) => (list, true),
            None => (recorded_icu(), false),
        };
        Self {
            numbering: Numbering::Host,
            libc_slots: libc_imports as i64,
            icu,
            icu_from_host,
        }
    }

    /// The layout a store created now gets: the reference's when
    /// `SECANTUS_PG_REFERENCE_INITDB=1`, else this host's (its ICU read
    /// once per process).
    pub fn for_new_store(libc_imports: usize) -> Self {
        if reference_requested() {
            return Self::reference();
        }
        Self::host(libc_imports, host_icu())
    }

    /// The oid of `und-x-icu`.
    pub fn first_icu_oid(&self) -> i64 {
        FIRST_IMPORTED_OID + self.libc_slots
    }

    /// How far every object made after the ICU collations moved.
    pub fn delta(&self) -> i64 {
        self.first_icu_oid() + self.icu.len() as i64 - REFERENCE_AFTER_ICU
    }
}

/// `SECANTUS_PG_REFERENCE_INITDB=1`: create a store numbered as the
/// reference cluster was, whatever this host has.
pub fn reference_requested() -> bool {
    std::env::var("SECANTUS_PG_REFERENCE_INITDB").as_deref() == Ok("1")
}

/// The host ICU's collations, read once per process.
pub fn host_icu() -> Option<Vec<IcuCollation>> {
    static HOST: OnceLock<Option<Vec<IcuCollation>>> = OnceLock::new();
    HOST.get_or_init(|| {
        crate::host_icu::read().map(|l| l.into_iter().map(IcuCollation::from).collect())
    })
    .clone()
}

/// How many libc imports fit below `FirstNormalObjectId` beside `n_icu`
/// ICU collations and the objects `initdb` makes after them.
pub fn libc_capacity(n_icu: usize) -> usize {
    let after = REFERENCE_LAST_INITDB_OID + 1 - REFERENCE_AFTER_ICU;
    (FIRST_NORMAL_OBJECT_ID - FIRST_IMPORTED_OID - n_icu as i64 - after).max(0) as usize
}

/// Number libc imports as `initdb` does: from 12341 in creation order.
/// Imports past [`libc_capacity`] are dropped, and the caller logs them.
pub fn number_host_imports(list: &mut [LibcCollation]) {
    for (i, c) in list.iter_mut().enumerate() {
        c.oid = FIRST_IMPORTED_OID + i as i64;
    }
}

/// Number libc imports as a reference-numbered store does: the
/// reference's 372 slots, then from 15000 (above every recorded oid);
/// none past 16383.
pub fn number_reference_imports(list: &mut Vec<LibcCollation>) {
    for (i, c) in list.iter_mut().enumerate() {
        let n = i as i64;
        c.oid = if n < REFERENCE_LIBC_IMPORTS {
            FIRST_IMPORTED_OID + n
        } else {
            REFERENCE_OVERFLOW_FIRST_OID + (n - REFERENCE_LIBC_IMPORTS)
        };
    }
    list.retain(|c| c.oid < FIRST_NORMAL_OBJECT_ID);
}

/// The installed layout and its reference-oid map.
struct Mapping {
    layout: Layout,
    /// Each reference ICU collation's oid here (`None`: this host's ICU
    /// does not have it), by `reference oid - 12713`.
    icu: Vec<Option<i64>>,
}

impl Mapping {
    fn new(layout: Layout) -> Self {
        let first = layout.first_icu_oid();
        let here: std::collections::HashMap<&str, i64> = layout
            .icu
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.as_str(), first + i as i64))
            .collect();
        let mut icu = vec![None; REFERENCE_ICU_COUNT as usize];
        for (oid, name) in recorded_icu_names() {
            if let Some(slot) = icu.get_mut((oid - REFERENCE_FIRST_ICU_OID) as usize) {
                *slot = here.get(name.as_str()).copied();
            }
        }
        Self { layout, icu }
    }
}

static MAPPING: OnceLock<Mapping> = OnceLock::new();

fn mapping() -> &'static Mapping {
    // A process that has opened no store (a unit test, a tool) numbers as
    // a store created on its host now would.
    MAPPING.get_or_init(|| {
        let imports = crate::libc_import::import_from_host();
        let fit = imports.len().min(libc_capacity(
            host_icu().map_or(REFERENCE_ICU_COUNT as usize, |l| l.len()),
        ));
        Mapping::new(Layout::for_new_store(fit))
    })
}

/// Install a store's layout, before anything recorded is read. A process
/// serves stores of one numbering: once another layout is in force (a
/// store opened earlier, or data already read under this host's), a store
/// numbered otherwise is refused, since its recorded catalogs could not be
/// told apart from the first one's.
pub fn install(layout: Layout) -> Result<(), String> {
    let mut fresh = Some(layout);
    let m = MAPPING.get_or_init(|| Mapping::new(fresh.take().expect("unset")));
    match fresh {
        None => Ok(()),
        Some(l) if l == m.layout => Ok(()),
        Some(l) => Err(format!(
            "this process already serves catalogs numbered for {} libc and {} ICU collations \
             ({:?}); this store's were numbered for {} and {} ({:?}), RP-1546",
            m.layout.libc_slots,
            m.layout.icu.len(),
            m.layout.numbering,
            l.libc_slots,
            l.icu.len(),
            l.numbering
        )),
    }
}

/// The layout in force.
pub fn layout() -> &'static Layout {
    &mapping().layout
}

/// The oid the object the reference cluster numbered `reference` has
/// here: `None` for a reference ICU collation (or libc import) this
/// host's `initdb` did not make.
pub fn oid(reference: i64) -> Option<i64> {
    if !(FIRST_IMPORTED_OID..FIRST_NORMAL_OBJECT_ID).contains(&reference) {
        return Some(reference);
    }
    let m = mapping();
    if reference < REFERENCE_FIRST_ICU_OID {
        // The reference's own libc imports: only a reference-numbered
        // store has them there.
        return (m.layout.numbering == Numbering::Reference).then_some(reference);
    }
    if reference < REFERENCE_AFTER_ICU {
        return m.icu[(reference - REFERENCE_FIRST_ICU_OID) as usize];
    }
    Some(reference + m.layout.delta())
}

/// [`oid`] for a recorded object every host's `initdb` makes (one after
/// the ICU collations, or below 12341).
pub fn shifted(reference: i64) -> i64 {
    debug_assert!(
        !(FIRST_IMPORTED_OID..REFERENCE_AFTER_ICU).contains(&reference),
        "{reference} is a host-dependent collation"
    );
    key(reference)
}

/// A recorded oid as a KEY in a recorded model (a B-tree page's tuples,
/// a histogram's bounds): [`oid`], and for an object this host did not
/// make, the oid of the one before it here, so the model's order holds.
pub fn key(reference: i64) -> i64 {
    if let Some(o) = oid(reference) {
        return o;
    }
    let m = mapping();
    if reference < REFERENCE_FIRST_ICU_OID {
        // The libc import in that slot here, or the last one.
        let i = reference - FIRST_IMPORTED_OID;
        return FIRST_IMPORTED_OID + i.min(m.layout.libc_slots - 1);
    }
    let i = (reference - REFERENCE_FIRST_ICU_OID) as usize;
    m.icu[..i]
        .iter()
        .rev()
        .find_map(|o| *o)
        .unwrap_or(m.layout.first_icu_oid() - 1)
}

/// The oid of the `i`th ICU collation here.
pub fn icu_oid(i: usize) -> i64 {
    layout().first_icu_oid() + i as i64
}

/// Is the layout in force the reference's own (every recorded oid
/// stands)?
pub fn is_reference() -> bool {
    let l = layout();
    l.libc_slots == REFERENCE_LIBC_IMPORTS && l.delta() == 0 && !l.icu_from_host
}

/// `field` with every whole integer token in it (not part of a word,
/// decimal or negative number) read through [`key`].
pub fn remap_ints(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = String::with_capacity(field.len());
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let joined = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-';
            let before = start.checked_sub(1).map(|j| b[j]);
            let after = b.get(i).copied();
            let token = &field[start..i];
            match token.parse::<i64>() {
                Ok(n) if !before.is_some_and(joined) && !after.is_some_and(joined) => {
                    out.push_str(&key(n).to_string());
                }
                _ => out.push_str(token),
            }
        } else {
            let ch = field[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8().max(1);
        }
    }
    out
}

/// A TOAST relation's name carries its table's oid (`pg_toast_13863`,
/// `pg_toast_13863_index`): `field` with each such name's oid moved.
pub fn remap_toast_names(field: &str) -> String {
    const P: &str = "pg_toast_";
    let mut out = String::with_capacity(field.len());
    let mut rest = field;
    while let Some(at) = rest.find(P) {
        let (head, tail) = rest.split_at(at + P.len());
        out.push_str(head);
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        match tail[..digits].parse::<i64>() {
            Ok(n) if digits > 0 => out.push_str(&key(n).to_string()),
            _ => out.push_str(&tail[..digits]),
        }
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

/// A tab-separated record with the integers of `columns` (0-based) read
/// through [`key`]; comment lines (`#`) and other columns as they were.
pub fn remap_tsv(text: &str, columns: &[usize]) -> String {
    if is_reference() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.starts_with('#') {
            out.push_str(line);
            continue;
        }
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let cells: Vec<String> = body
            .split('\t')
            .enumerate()
            .map(|(i, c)| {
                if columns.contains(&i) {
                    remap_ints(c)
                } else {
                    c.to_string()
                }
            })
            .collect();
        out.push_str(&cells.join("\t"));
        out.push_str(nl);
    }
    out
}

/// `information_schema`'s namespace oid (13679 on the reference cluster).
pub fn information_schema_namespace() -> i64 {
    shifted(13679)
}

/// The `plpgsql` language's oid (14035 on the reference cluster).
pub fn plpgsql_language() -> i64 {
    shifted(14035)
}

/// A recorded tab-separated file, its oid columns read through [`key`]
/// once: `initdb_tsv!(include_str!("x.tsv"), [0, 3])`.
#[macro_export]
macro_rules! initdb_tsv {
    ($text:expr, $cols:expr) => {{
        static S: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        S.get_or_init(|| $crate::initdb::remap_tsv($text, &$cols))
            .as_str()
    }};
}

/// `pg15_function_defs.tsv` (a built-in function's oid, then its source),
/// its oids moved.
pub fn function_defs() -> &'static str {
    initdb_tsv!(include_str!("pg15_function_defs.tsv"), [0])
}

/// `pg15_function_sigs.tsv`, its oids moved.
pub fn function_sigs() -> &'static str {
    initdb_tsv!(include_str!("pg15_function_sigs.tsv"), [0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux_box() -> Mapping {
        // PostgreSQL 15.20 on Ubuntu 24.04: 3 libc imports, ICU 74's 852
        // collations (the recorded names but 56, and `kok-IN-x-icu`).
        let mut icu = recorded_icu();
        icu.truncate(852);
        Mapping::new(Layout::host(3, Some(icu)))
    }

    #[test]
    fn the_shift_is_the_hosts_count_against_the_references() {
        let m = linux_box();
        assert_eq!(m.layout.first_icu_oid(), 12344);
        assert_eq!(m.layout.delta(), (3 - 372) + (852 - 907));
        assert_eq!(13679 + m.layout.delta(), 13255);
        assert_eq!(m.icu[0], Some(12344));
        assert_eq!(m.icu[906], None);
    }

    #[test]
    fn the_reference_layout_moves_nothing() {
        let m = Mapping::new(Layout::reference());
        assert_eq!(m.layout.delta(), 0);
        assert!(m
            .icu
            .iter()
            .enumerate()
            .all(|(i, o)| *o == Some(REFERENCE_FIRST_ICU_OID + i as i64)));
    }

    #[test]
    fn integers_inside_words_and_numbers_are_not_oids() {
        // Under whatever layout this process has, nothing but whole
        // tokens moves.
        for s in ["pg_toast_13863", "1.13679", "-13679", "x13679", "abc"] {
            assert_eq!(remap_ints(s), s);
        }
        assert_eq!(remap_ints("{1,13679}"), format!("{{1,{}}}", key(13679)));
        assert_eq!(
            remap_toast_names("pg_toast_13863_index"),
            format!("pg_toast_{}_index", key(13863))
        );
    }

    #[test]
    fn reference_imports_overflow_above_the_recorded_oids() {
        let mut list: Vec<LibcCollation> = (0..2000)
            .map(|i| LibcCollation {
                oid: 0,
                name: format!("l{i:04}"),
                locale: format!("l{i:04}"),
                encoding: 6,
                version: None,
            })
            .collect();
        number_reference_imports(&mut list);
        assert_eq!(list[0].oid, 12341);
        assert_eq!(list[371].oid, 12712);
        assert_eq!(list[372].oid, 15000);
        assert_eq!(list.last().map(|c| c.oid), Some(16383));
    }

    #[test]
    fn host_capacity_keeps_every_initdb_oid_below_16384() {
        let cap = libc_capacity(852) as i64;
        let last =
            FIRST_IMPORTED_OID + cap + 852 + (REFERENCE_LAST_INITDB_OID - REFERENCE_AFTER_ICU);
        assert_eq!(last, FIRST_NORMAL_OBJECT_ID - 1);
    }
}
