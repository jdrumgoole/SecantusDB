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
//! result is persisted with the store: the libc collations, the ICU ones,
//! and the numbering they give (`secantus_pgplan::initdb`), installed for
//! the planner before any recorded catalog is read.

use secantus_pgplan::initdb::{IcuCollation, Layout, Numbering};
use secantus_pgplan::libc_import::LibcCollation;

/// Where the store keeps them: beside the databases (`DatabaseRegistry`'s
/// namespace), since every database has them.
const NAMESPACE: &str = "__secantus_pg__";
const COLLECTION: &str = "system_collations";
const ICU_COLLECTION: &str = "system_icu_collations";
const LAYOUT_COLLECTION: &str = "initdb_layout";

fn bson_err(e: impl std::fmt::Display) -> secantus_storage::StorageError {
    secantus_storage::StorageError::Bson(e.to_string())
}

fn read_docs(
    storage: &secantus_storage::Storage,
    collection: &str,
) -> secantus_storage::Result<Vec<bson::Document>> {
    storage
        .find_matching(NAMESPACE, collection, &bson::Document::new())?
        .iter()
        .map(|b| crate::decode_doc(b).map_err(|e| bson_err(format!("{e:?}"))))
        .collect()
}

fn write_docs(
    storage: &secantus_storage::Storage,
    collection: &str,
    docs: &[bson::Document],
) -> secantus_storage::Result<()> {
    storage.create_collection(NAMESPACE, collection)?;
    if docs.is_empty() {
        return Ok(());
    }
    let raw = docs
        .iter()
        .map(|d| {
            let mut buf = Vec::new();
            secantus_core::bsondoc::write(d, &mut buf).map_err(bson_err)?;
            Ok(buf)
        })
        .collect::<secantus_storage::Result<Vec<_>>>()?;
    storage.insert(NAMESPACE, collection, raw, true)?;
    Ok(())
}

fn unreadable(d: &bson::Document) -> secantus_storage::StorageError {
    secantus_storage::StorageError::Internal(format!("unreadable system collation record: {d}"))
}

/// Install the store's collations and `initdb` numbering for the planner,
/// importing them from the host first when the store is new. A store an
/// older server made keeps the numbering it was made with (the reference
/// cluster's, which its objects may already refer to), gaining the libc
/// imports in the reference's slots when it had none, as before.
pub(crate) fn install(storage: &secantus_storage::Storage) -> secantus_storage::Result<()> {
    let (libc, layout) = if storage.collection_exists(NAMESPACE, LAYOUT_COLLECTION)? {
        (read_libc(storage)?, read_layout(storage)?)
    } else {
        let had_libc = storage.collection_exists(NAMESPACE, COLLECTION)?;
        let new_store = !had_libc && is_new(storage)?;
        let (libc, layout) = if new_store {
            let mut libc = secantus_pgplan::libc_import::import_from_host();
            let mut layout = Layout::for_new_store(libc.len());
            match layout.numbering {
                Numbering::Host => {
                    let fit = secantus_pgplan::initdb::libc_capacity(layout.icu.len());
                    if libc.len() > fit {
                        eprintln!(
                            "secantusd-pg: the host lists {} usable locales; the first {fit} were \
                             imported as collations, {} had no oid left below 16384 beside the \
                             {} ICU collations and the objects initdb makes after them (RP-1546)",
                            libc.len(),
                            libc.len() - fit,
                            layout.icu.len()
                        );
                        libc.truncate(fit);
                        layout.libc_slots = fit as i64;
                    }
                    secantus_pgplan::initdb::number_host_imports(&mut libc);
                }
                Numbering::Reference => {
                    secantus_pgplan::initdb::number_reference_imports(&mut libc);
                }
            }
            (libc, layout)
        } else if had_libc {
            // Made by a server that imported the libc locales into the
            // reference's slots and kept the reference's ICU numbering.
            (read_libc(storage)?, Layout::reference())
        } else {
            // Made before any import: its catalog gains the host's libc
            // collations in the reference's slots, the rest as it was.
            let mut libc = secantus_pgplan::libc_import::import_from_host();
            secantus_pgplan::initdb::number_reference_imports(&mut libc);
            (libc, Layout::reference())
        };
        if !had_libc {
            write_docs(
                storage,
                COLLECTION,
                &libc.iter().map(libc_to_doc).collect::<Vec<_>>(),
            )?;
        }
        write_docs(
            storage,
            ICU_COLLECTION,
            &layout
                .icu
                .iter()
                .enumerate()
                .map(|(i, c)| icu_to_doc(layout.first_icu_oid() + i as i64, c))
                .collect::<Vec<_>>(),
        )?;
        // Last: a store is only numbered once this record exists.
        write_docs(storage, LAYOUT_COLLECTION, &[layout_to_doc(&layout)])?;
        (libc, layout)
    };
    secantus_pgplan::initdb::install(layout).map_err(secantus_storage::StorageError::Internal)?;
    secantus_pgplan::collation::set_system_libc_collations(
        libc.into_iter()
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

/// Has nothing been written to this store yet: no database, no server
/// state. (The storage's own `admin`, `config` and `local` are there from
/// its first open.)
fn is_new(storage: &secantus_storage::Storage) -> secantus_storage::Result<bool> {
    Ok(storage
        .list_databases()?
        .iter()
        .all(|db| matches!(db.as_str(), "admin" | "config" | "local")))
}

fn read_libc(storage: &secantus_storage::Storage) -> secantus_storage::Result<Vec<LibcCollation>> {
    let mut v: Vec<LibcCollation> = read_docs(storage, COLLECTION)?
        .iter()
        .map(|d| libc_from_doc(d).ok_or_else(|| unreadable(d)))
        .collect::<secantus_storage::Result<_>>()?;
    v.sort_by_key(|c| c.oid);
    Ok(v)
}

fn read_layout(storage: &secantus_storage::Storage) -> secantus_storage::Result<Layout> {
    let doc = read_docs(storage, LAYOUT_COLLECTION)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            secantus_storage::StorageError::Internal("empty initdb layout record".into())
        })?;
    let mut icu: Vec<(i64, IcuCollation)> = read_docs(storage, ICU_COLLECTION)?
        .iter()
        .map(|d| icu_from_doc(d).ok_or_else(|| unreadable(d)))
        .collect::<secantus_storage::Result<_>>()?;
    icu.sort_by_key(|(oid, _)| *oid);
    layout_from_doc(&doc, icu.into_iter().map(|(_, c)| c).collect()).ok_or_else(|| unreadable(&doc))
}

fn layout_to_doc(layout: &Layout) -> bson::Document {
    bson::doc! {
        "_id": 1,
        "numbering": match layout.numbering {
            Numbering::Host => "host",
            Numbering::Reference => "reference",
        },
        "libc_slots": layout.libc_slots,
        "icu_from_host": layout.icu_from_host,
    }
}

fn layout_from_doc(d: &bson::Document, icu: Vec<IcuCollation>) -> Option<Layout> {
    Some(Layout {
        numbering: match d.get_str("numbering").ok()? {
            "host" => Numbering::Host,
            "reference" => Numbering::Reference,
            _ => return None,
        },
        libc_slots: d.get_i64("libc_slots").ok()?,
        icu,
        icu_from_host: d.get_bool("icu_from_host").ok()?,
    })
}

fn libc_to_doc(c: &LibcCollation) -> bson::Document {
    bson::doc! {
        "_id": c.oid,
        "name": &c.name,
        "locale": &c.locale,
        "encoding": c.encoding,
        "version": c.version.clone().map_or(bson::Bson::Null, bson::Bson::String),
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

fn icu_to_doc(oid: i64, c: &IcuCollation) -> bson::Document {
    let opt = |v: &Option<String>| v.clone().map_or(bson::Bson::Null, bson::Bson::String);
    bson::doc! {
        "_id": oid,
        "name": &c.name,
        "locale": &c.locale,
        "version": opt(&c.version),
        "comment": opt(&c.comment),
    }
}

fn icu_from_doc(d: &bson::Document) -> Option<(i64, IcuCollation)> {
    Some((
        d.get_i64("_id").ok()?,
        IcuCollation {
            name: d.get_str("name").ok()?.to_string(),
            locale: d.get_str("locale").ok()?.to_string(),
            version: d.get_str("version").ok().map(str::to_string),
            comment: d.get_str("comment").ok().map(str::to_string),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip() {
        let c = IcuCollation {
            name: "af-x-icu".into(),
            locale: "af".into(),
            version: Some("153.121.44.8".into()),
            comment: None,
        };
        assert_eq!(
            icu_from_doc(&icu_to_doc(12345, &c)),
            Some((12345, c.clone()))
        );
        let l = LibcCollation {
            oid: 12341,
            name: "C.utf8".into(),
            locale: "C.utf8".into(),
            encoding: 6,
            version: None,
        };
        assert_eq!(libc_from_doc(&libc_to_doc(&l)), Some(l));
        let layout = Layout::host(3, Some(vec![c]));
        assert_eq!(
            layout_from_doc(&layout_to_doc(&layout), layout.icu.clone()),
            Some(layout)
        );
    }
}
