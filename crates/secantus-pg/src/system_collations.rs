//! The collations `initdb` imports from its host, and the numbering of
//! every `initdb` object that follows them, kept with the store (RP-1546).
//!
//! PostgreSQL's `initdb` runs `pg_import_system_collations` once, when the
//! cluster is created: the host's libc locales (`locale -a`), then the
//! locales of the ICU library it links. Their rows live in `template1`, so
//! every database made later has them, and they are never re-read: a
//! cluster moved to a machine with other locales keeps its own list. Every
//! object `initdb` makes after them (the snowball dictionaries,
//! `information_schema`, `plpgsql`) takes its oid after them too, so those
//! oids are the host's as well.
//!
//! Here the import runs when a store is created (the algorithms are
//! `secantus_pgplan::libc_import` and `secantus_pgplan::host_icu`), and its
//! result is persisted with the store as ONE document: the numbering, the
//! libc collations and the ICU ones, each with its oid. Inserting it is the
//! store's `initdb` committing: a creation interrupted before it left at
//! most the empty collection it goes in, and is started over. It is
//! installed for the planner before any recorded catalog is read.

use secantus_pgplan::initdb::{IcuCollation, Layout, Numbering};
use secantus_pgplan::libc_import::LibcCollation;
use secantus_storage::{Result, Storage, StorageError};

/// Where the store keeps them: beside the databases (`DatabaseRegistry`'s
/// namespace), since every database has them.
const NAMESPACE: &str = "__secantus_pg__";
/// The record: one document, `_id` 1.
const LAYOUT_COLLECTION: &str = "initdb_layout";
/// Where servers before the record kept their libc imports alone,
/// numbered into the reference cluster's slots.
const LEGACY_COLLECTION: &str = "system_collations";

fn internal(what: impl std::fmt::Display) -> StorageError {
    StorageError::Internal(format!("{what} (RP-1546)"))
}

fn read_docs(storage: &Storage, collection: &str) -> Result<Vec<bson::Document>> {
    storage
        .find_matching(NAMESPACE, collection, &bson::Document::new())?
        .iter()
        .map(|b| crate::decode_doc(b).map_err(|e| StorageError::Bson(format!("{e:?}"))))
        .collect()
}

/// Install the store's collations and `initdb` numbering for the planner,
/// importing them from the host first when the store is new.
pub(crate) fn install(storage: &Storage) -> Result<()> {
    let layout = load_or_create(
        storage,
        &|| secantus_pgplan::libc_import::import_from_host().map_err(internal),
        &Layout::for_new_store,
    )?;
    secantus_pgplan::initdb::install(layout).map_err(internal)
}

/// The store's layout: its record, or, where it has none, the one it is
/// given now and recorded. `import` lists the host's libc locales; a new
/// store is numbered by `new_layout`. A store an older server made keeps
/// the reference cluster's numbering, which its objects may already refer
/// to: its libc imports as that server recorded them, or, where it
/// recorded none, the host's in the reference's slots.
fn load_or_create(
    storage: &Storage,
    import: &dyn Fn() -> Result<Vec<LibcCollation>>,
    new_layout: &dyn Fn(Vec<LibcCollation>) -> Layout,
) -> Result<Layout> {
    if storage.collection_exists(NAMESPACE, LAYOUT_COLLECTION)? {
        if let Some(doc) = read_docs(storage, LAYOUT_COLLECTION)?.into_iter().next() {
            return layout_from_doc(&doc).map_err(|e| {
                internal(format!(
                    "this store's initdb collation record is not usable: {e}"
                ))
            });
        }
        // The collection was made and the record never inserted: a
        // creation interrupted before anything else was written. It starts
        // over below.
    }
    let layout = if storage.collection_exists(NAMESPACE, LEGACY_COLLECTION)? {
        let recorded = read_legacy(storage)?;
        if recorded.is_empty() {
            // That server made the collection and was stopped before its
            // insert (or its host listed nothing): import again, as it
            // would have.
            Layout::reference(import()?)
        } else {
            let pairs: Vec<(i64, String)> =
                recorded.iter().map(|c| (c.oid, c.name.clone())).collect();
            let layout = Layout::reference(recorded);
            layout
                .check_oids(&pairs, &icu_pairs(&layout))
                .map_err(|e| {
                    internal(format!(
                        "this store's libc collations are not numbered as its server numbered \
                         them: {e}"
                    ))
                })?;
            layout
        }
    } else if is_new(storage)? {
        new_layout(import()?)
    } else {
        // Made before any import: its catalog gains the host's libc
        // collations in the reference's slots, the rest as it was.
        Layout::reference(import()?)
    };
    record(storage, &layout)?;
    Ok(layout)
}

/// Has nothing been written to this store yet: no database, no server
/// state. (The storage's own `admin`, `config` and `local` are there from
/// its first open, and an interrupted creation may have left the record's
/// empty collection.)
fn is_new(storage: &Storage) -> Result<bool> {
    for db in storage.list_databases()? {
        match db.as_str() {
            "admin" | "config" | "local" => {}
            NAMESPACE => {
                if storage
                    .list_collections(NAMESPACE)?
                    .iter()
                    .any(|c| c != LAYOUT_COLLECTION)
                {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Insert the record: one document, so the store is numbered entirely or
/// not at all.
fn record(storage: &Storage, layout: &Layout) -> Result<()> {
    storage.create_collection(NAMESPACE, LAYOUT_COLLECTION)?;
    let mut buf = Vec::new();
    secantus_core::bsondoc::write(&layout_to_doc(layout), &mut buf)
        .map_err(|e| StorageError::Bson(e.to_string()))?;
    let (n, errors) = storage.insert(NAMESPACE, LAYOUT_COLLECTION, vec![buf], true)?;
    if n != 1 || !errors.is_empty() {
        return Err(internal(format!(
            "could not record this store's initdb collations: {n} written, errors {errors:?}"
        )));
    }
    Ok(())
}

fn read_legacy(storage: &Storage) -> Result<Vec<LibcCollation>> {
    let mut v: Vec<LibcCollation> = read_docs(storage, LEGACY_COLLECTION)?
        .iter()
        .map(|d| {
            libc_from_doc(d)
                .ok_or_else(|| internal(format!("unreadable system collation record: {d}")))
        })
        .collect::<Result<_>>()?;
    v.sort_by_key(|c| c.oid);
    Ok(v)
}

fn icu_pairs(layout: &Layout) -> Vec<(i64, String)> {
    layout
        .icu
        .iter()
        .enumerate()
        .map(|(i, c)| (layout.first_icu_oid() + i as i64, c.name.clone()))
        .collect()
}

fn opt(v: &Option<String>) -> bson::Bson {
    v.clone().map_or(bson::Bson::Null, bson::Bson::String)
}

fn layout_to_doc(layout: &Layout) -> bson::Document {
    let libc: Vec<bson::Bson> = layout
        .libc
        .iter()
        .map(|c| bson::Bson::Document(libc_to_doc(c)))
        .collect();
    let icu: Vec<bson::Bson> = layout
        .icu
        .iter()
        .enumerate()
        .map(|(i, c)| {
            bson::Bson::Document(bson::doc! {
                "oid": layout.first_icu_oid() + i as i64,
                "name": &c.name,
                "locale": &c.locale,
                "version": opt(&c.version),
                "comment": opt(&c.comment),
                "tailored": c.tailored.map_or(bson::Bson::Null, bson::Bson::Boolean),
            })
        })
        .collect();
    bson::doc! {
        "_id": 1,
        "numbering": match layout.numbering {
            Numbering::Host => "host",
            Numbering::Reference => "reference",
        },
        "libc_slots": layout.libc_slots,
        "icu_from_host": layout.icu_from_host,
        "icu_source": &layout.icu_source,
        "libc": libc,
        "icu": icu,
    }
}

/// The record read back, its oids checked against the numbering it
/// names: a record that numbers otherwise is refused, never renumbered.
fn layout_from_doc(d: &bson::Document) -> std::result::Result<Layout, String> {
    let field = |k: &str| format!("field \"{k}\" is missing or mistyped");
    let numbering = match d.get_str("numbering").map_err(|_| field("numbering"))? {
        "host" => Numbering::Host,
        "reference" => Numbering::Reference,
        other => return Err(format!("unknown numbering \"{other}\"")),
    };
    let libc_slots = d.get_i64("libc_slots").map_err(|_| field("libc_slots"))?;
    let mut libc = Vec::new();
    for v in d.get_array("libc").map_err(|_| field("libc"))? {
        let c = v
            .as_document()
            .and_then(libc_from_doc)
            .ok_or_else(|| format!("unreadable libc collation {v}"))?;
        libc.push(c);
    }
    let mut icu = Vec::new();
    let mut stored_icu = Vec::new();
    for v in d.get_array("icu").map_err(|_| field("icu"))? {
        let (oid, c) = v
            .as_document()
            .and_then(icu_from_doc)
            .ok_or_else(|| format!("unreadable ICU collation {v}"))?;
        stored_icu.push((oid, c.name.clone()));
        icu.push(c);
    }
    let stored_libc: Vec<(i64, String)> = libc.iter().map(|c| (c.oid, c.name.clone())).collect();
    // What the numbering gives these collations.
    let mut renumbered = libc;
    let expected_slots = match numbering {
        Numbering::Host => {
            secantus_pgplan::initdb::number_host_imports(&mut renumbered);
            renumbered.len() as i64
        }
        Numbering::Reference => {
            secantus_pgplan::initdb::number_reference_imports(&mut renumbered);
            secantus_pgplan::initdb::REFERENCE_LIBC_IMPORTS
        }
    };
    if libc_slots != expected_slots {
        return Err(format!(
            "it reserves {libc_slots} libc oids, its numbering {expected_slots}"
        ));
    }
    let layout = Layout {
        numbering,
        libc: renumbered,
        libc_slots,
        icu,
        icu_from_host: d
            .get_bool("icu_from_host")
            .map_err(|_| field("icu_from_host"))?,
        icu_source: d
            .get_str("icu_source")
            .map_err(|_| field("icu_source"))?
            .to_string(),
    };
    layout.check_oids(&stored_libc, &stored_icu)?;
    Ok(layout)
}

fn libc_to_doc(c: &LibcCollation) -> bson::Document {
    bson::doc! {
        "_id": c.oid,
        "name": &c.name,
        "locale": &c.locale,
        "encoding": c.encoding,
        "version": opt(&c.version),
    }
}

fn libc_from_doc(d: &bson::Document) -> Option<LibcCollation> {
    Some(LibcCollation {
        oid: d.get_i64("_id").ok()?,
        name: d.get_str("name").ok()?.to_string(),
        locale: d.get_str("locale").ok()?.to_string(),
        encoding: d.get_i32("encoding").ok()?,
        version: d.get_str("version").ok().map(str::to_string),
    })
}

fn icu_from_doc(d: &bson::Document) -> Option<(i64, IcuCollation)> {
    Some((
        d.get_i64("oid").ok()?,
        IcuCollation {
            name: d.get_str("name").ok()?.to_string(),
            locale: d.get_str("locale").ok()?.to_string(),
            version: d.get_str("version").ok().map(str::to_string),
            comment: d.get_str("comment").ok().map(str::to_string),
            tailored: d.get_bool("tailored").ok(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locales(names: &[&str]) -> Vec<LibcCollation> {
        names
            .iter()
            .map(|n| LibcCollation {
                oid: 0,
                name: n.to_string(),
                locale: n.to_string(),
                encoding: 6,
                version: None,
            })
            .collect()
    }

    fn icu() -> Vec<IcuCollation> {
        ["und-x-icu", "af-x-icu", "da-x-icu"]
            .iter()
            .map(|n| IcuCollation {
                name: n.to_string(),
                locale: n.trim_end_matches("-x-icu").to_string(),
                version: Some("153.121".into()),
                comment: None,
                tailored: Some(*n == "da-x-icu"),
            })
            .collect()
    }

    fn host_layout(libc: Vec<LibcCollation>) -> Layout {
        Layout::host(libc, Some(("test ICU".into(), icu())))
    }

    fn the_host() -> Result<Vec<LibcCollation>> {
        Ok(locales(&["C.utf8", "en_US.utf8", "en_US"]))
    }

    fn never() -> Result<Vec<LibcCollation>> {
        panic!("a recorded store imported again")
    }

    struct Store {
        storage: Storage,
        _dir: tempfile::TempDir,
    }

    fn store() -> Store {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = Storage::open(dir.path().to_str().expect("utf-8")).expect("open");
        Store { storage, _dir: dir }
    }

    fn insert(storage: &Storage, db: &str, coll: &str, docs: &[bson::Document]) {
        storage.create_collection(db, coll).expect("create");
        if docs.is_empty() {
            return;
        }
        let raw = docs
            .iter()
            .map(|d| {
                let mut b = Vec::new();
                secantus_core::bsondoc::write(d, &mut b).expect("encode");
                b
            })
            .collect();
        let (n, errors) = storage.insert(db, coll, raw, true).expect("insert");
        assert_eq!((n, errors.len()), (docs.len(), 0));
    }

    #[test]
    fn a_new_store_is_numbered_once_and_read_back() {
        let s = store();
        let made = load_or_create(&s.storage, &the_host, &host_layout).expect("create");
        assert_eq!(made.numbering, Numbering::Host);
        assert_eq!(
            made.libc.iter().map(|c| c.oid).collect::<Vec<_>>(),
            vec![12341, 12342, 12343]
        );
        assert_eq!(made.first_icu_oid(), 12344);
        let read = load_or_create(&s.storage, &never, &host_layout).expect("read");
        assert_eq!(read, made);
    }

    #[test]
    fn a_creation_stopped_before_its_record_starts_over() {
        // Stopped between making the record's collection and inserting it.
        let s = store();
        insert(&s.storage, NAMESPACE, LAYOUT_COLLECTION, &[]);
        let made = load_or_create(&s.storage, &the_host, &host_layout).expect("create");
        assert_eq!(made.numbering, Numbering::Host);
        assert_eq!(made.libc.len(), 3);
        let read = load_or_create(&s.storage, &never, &host_layout).expect("read");
        assert_eq!(read, made);
    }

    #[test]
    fn an_older_servers_imports_keep_the_reference_numbering() {
        let s = store();
        let mut old = locales(&["C.utf8", "en_US.utf8", "en_US"]);
        secantus_pgplan::initdb::number_reference_imports(&mut old);
        insert(
            &s.storage,
            NAMESPACE,
            LEGACY_COLLECTION,
            &old.iter().map(libc_to_doc).collect::<Vec<_>>(),
        );
        insert(&s.storage, "postgres", "t", &[bson::doc! {"_id": 1}]);
        let made = load_or_create(&s.storage, &never, &host_layout).expect("create");
        assert_eq!(made.numbering, Numbering::Reference);
        assert_eq!(made.libc, old);
        assert_eq!(made.first_icu_oid(), 12713);
        let read = load_or_create(&s.storage, &never, &host_layout).expect("read");
        assert_eq!(read, made);
    }

    #[test]
    fn an_older_servers_interrupted_import_is_made_again() {
        // That server made its collection and stopped before the insert.
        let s = store();
        insert(&s.storage, NAMESPACE, LEGACY_COLLECTION, &[]);
        insert(&s.storage, "postgres", "t", &[bson::doc! {"_id": 1}]);
        let made = load_or_create(&s.storage, &the_host, &host_layout).expect("create");
        assert_eq!(made.numbering, Numbering::Reference);
        assert_eq!(
            made.libc.iter().map(|c| c.oid).collect::<Vec<_>>(),
            vec![12341, 12342, 12343]
        );
    }

    #[test]
    fn a_store_made_before_any_import_gains_the_hosts_in_the_reference_slots() {
        let s = store();
        insert(&s.storage, "postgres", "t", &[bson::doc! {"_id": 1}]);
        let made = load_or_create(&s.storage, &the_host, &host_layout).expect("create");
        assert_eq!(made.numbering, Numbering::Reference);
        assert_eq!(made.libc.len(), 3);
    }

    #[test]
    fn a_record_numbered_otherwise_is_refused_by_name() {
        let layout = host_layout(the_host().expect("host"));
        let mut doc = layout_to_doc(&layout);
        let mut icu = doc.get_array("icu").expect("icu").clone();
        if let Some(bson::Bson::Document(d)) = icu.get_mut(2) {
            d.insert("oid", 12399_i64);
        }
        doc.insert("icu", icu);
        assert_eq!(
            layout_from_doc(&doc),
            Err(
                "the store records ICU collation \"da-x-icu\" at oid 12399, its layout numbers \
                 \"da-x-icu\" 12346"
                    .into()
            )
        );
        let mut doc = layout_to_doc(&layout);
        doc.insert("libc_slots", 372_i64);
        assert_eq!(
            layout_from_doc(&doc),
            Err("it reserves 372 libc oids, its numbering 3".into())
        );
        assert_eq!(layout_from_doc(&layout_to_doc(&layout)), Ok(layout));
    }

    #[test]
    fn a_failed_import_fails_the_creation() {
        let s = store();
        let fail = || -> Result<Vec<LibcCollation>> {
            Err(internal("could not execute command \"locale -a\": denied"))
        };
        let e = load_or_create(&s.storage, &fail, &host_layout).expect_err("must fail");
        assert!(format!("{e:?}").contains("locale -a"), "{e:?}");
        assert!(!s
            .storage
            .collection_exists(NAMESPACE, LAYOUT_COLLECTION)
            .expect("exists"));
    }
}
