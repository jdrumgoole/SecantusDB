//! The SQL catalog, as the Python server persists it.
//!
//! A declared table records its columns, types and primary key in a per-db
//! `__sql_catalog__` collection -- one document per table, keyed by table name.
//! A table maps 1:1 to a collection of the same name; a column maps to a
//! document *field*, and the single PRIMARY KEY column maps to `_id` so SQL PK
//! uniqueness rides the storage layer's `_id` index for free.
//!
//! **This format is a compatibility contract, not an implementation detail.**
//! The Python server, the Rust Mongo server and this one share one on-disk
//! store; a catalog document written subtly wrong here is read as truth by the
//! others. Every field the Python server emits is emitted here, in the same
//! order, including the ones that are always null today -- `golden.rs` pins the
//! exact document against a capture from the Python server.

use bson::{doc, Bson, Document};

pub const CATALOG_COLLECTION: &str = "__sql_catalog__";
/// The sequences' catalog (`pg_sequence`, with each one's `pg_class` name and
/// owner): one document per sequence, keyed by name. A sequence's STATE
/// (`last_value` / `log_cnt` / `is_called`, what `nextval` reads and moves)
/// is not here but in the sequence's own relation, `__sql_seq_<oid>__`, as
/// PostgreSQL keeps it in the sequence's own file (RP-1076).
pub const SEQUENCE_COLLECTION: &str = "__sql_sequences__";

/// The sequence document for a fresh `serial` column, owned by `owned_by`
/// (`table.column`, so dropping the table drops it). `max_value` is the
/// column type's ceiling, as PostgreSQL sizes a serial's sequence.
pub fn sequence_document(name: &str, owned_by: &str, max_value: i64) -> Document {
    doc! {
        "_id": name,
        "sequence": name,
        "last_value": 1i64,
        "start": 1i64,
        "increment": 1i64,
        "min_value": 1i64,
        "max_value": max_value,
        "cycle": false,
        "is_called": false,
        "owned_by": owned_by,
    }
}

/// Where a column's value lives inside the stored document.
///
/// The PK column is stored as `_id`; every other column as a field of its own
/// name. Kept as a method rather than a stored string so the two can never
/// disagree.
pub fn field_for(column: &str, pk: bool) -> String {
    if pk {
        "_id".to_string()
    } else {
        column.to_string()
    }
}

/// The field a written-`bpchar` PRIMARY KEY column (`Column::is_written_bpchar_key`)
/// keeps its value in, as written, and the member of a composite key's `_id`
/// a key column is keyed by (`composite_key_field`): its own name, unless a
/// filter cannot address that name as a path (`_id`, a dotted name, one
/// starting `$` or `__`), which takes a field of its own, `\u{1}` then the
/// name with each `.` as `\u{1}` (RP-1583).
pub fn written_bpchar_field(name: &str) -> String {
    if name != "_id" && !name.contains('.') && !name.starts_with('$') && !name.starts_with("__") {
        name.to_string()
    } else {
        format!("\u{1}{}", name.replace('.', "\u{1}"))
    }
}

/// The field a COMPOSITE primary key's column `name` is keyed by:
/// `_id.<name>`, the name made addressable (`written_bpchar_field`), so a
/// filter on `_id.x.y` never reads a key column `"x.y"` as a nested path.
pub fn composite_key_field(name: &str) -> String {
    format!("_id.{}", written_bpchar_field(name))
}

/// The hidden field beside a timestamp's `field` that keeps the microseconds
/// its millisecond date cannot: `__us_<field>`. A key member's is a member of
/// the key too (`_id.__us_<name>`), so two instants of one millisecond are
/// two keys.
pub const SUBMS_PREFIX: &str = "__us_";

pub fn companion_field(field: &str) -> String {
    match field.strip_prefix("_id.") {
        Some(name) => format!("_id.{SUBMS_PREFIX}{name}"),
        None => format!("{SUBMS_PREFIX}{field}"),
    }
}

/// Whether `name` is a [`companion_field`].
pub fn is_companion_field(name: &str) -> bool {
    name.strip_prefix("_id.")
        .unwrap_or(name)
        .starts_with(SUBMS_PREFIX)
}

/// The `Column::extra` key of a column's declared array dimensions.
pub const ATTNDIMS_KEY: &str = "attndims";

/// `Column::extra`'s key for the `_id.<name>` a composite key's
/// written-`bpchar` member is keyed by (`Column::key_field`); absent for a
/// single-column key, which is `_id`.
pub const KEY_FIELD_KEY: &str = "key_field";

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    /// A stored field other than the one the name implies: a COMPOSITE
    /// primary key's columns live at `_id.<name>` inside a subdocument `_id`,
    /// which is how the Python server lays one out too. `None` for everything
    /// else.
    pub field_override: Option<String>,
    /// The PostgreSQL type name, e.g. `int4` / `text`.
    pub pg_type: String,
    pub pk: bool,
    pub nullable: bool,
    /// The sequence a `serial` column draws its default from, by name.
    pub sequence: Option<String>,
    /// A LITERAL column DEFAULT, already cast to the column's type, applied
    /// when an INSERT omits the column. `Some(Bson::Null)` is an explicit
    /// `DEFAULT NULL`; `None` is no default at all.
    pub default: Option<Bson>,
    /// Where this column's values are READ from, for the RowDescription's
    /// `ftable` / `ftablecol`: `(relation oid, 1-based attnum)` for a column
    /// that passes a base table's column straight through, `None` for a
    /// computed one. Never stored: the wire layer stamps it when it reads
    /// the catalog, and a projection's output columns inherit it.
    pub source: Option<(i64, i16)>,
    /// `GENERATED ... AS IDENTITY`: `"always"` (a user-supplied value is
    /// rejected) or `"by_default"` (like a serial). The Python server's own
    /// spelling, because the two share this catalog.
    pub identity: Option<String>,
    /// Every catalog key this model does NOT own, kept verbatim.
    ///
    /// The Python server records more per column than this one models --
    /// `enum_type`, `domain_type`, `generated`, `comment`, `default_expr`,
    /// `composite_type` -- and they were written back as unconditional NULLs,
    /// so any Rust rewrite of a catalog row silently erased them. That was
    /// unreachable while nothing here rewrote an existing row; `ALTER TABLE`
    /// made it reachable, and a column that quietly stopped being an enum or
    /// a generated column is exactly the silent divergence this catalog is
    /// shared to avoid.
    pub extra: Document,
    /// `atttypmod`: a declared width or precision, plus the varlena header
    /// for the string types -- `char(4)` is 8 -- or -1 for none.
    ///
    /// Stored, and shared with the Python server, which writes a `char(n)`
    /// column as `type: "text"` with `decl_oid: 1042` and this modifier. The
    /// Rust side modelled neither field, so it read such a column as plain
    /// `text` (oid 25) with no width -- and wrote `type: "bpchar"`, which the
    /// Python side reads as text in turn. The VALUES always survived; the
    /// declared type did not, in either direction.
    pub typmod: i32,
}

impl Column {
    pub fn new(name: &str, pg_type: &str, pk: bool) -> Self {
        Self {
            name: name.to_string(),
            pg_type: pg_type.to_string(),
            pk,
            // A PRIMARY KEY column is NOT NULL by definition.
            nullable: !pk,
            sequence: None,
            default: None,
            source: None,
            identity: None,
            extra: Document::new(),
            field_override: None,
            typmod: -1,
        }
    }

    /// The catalog keys this model owns, and therefore writes itself. Anything
    /// else a document carries is kept in `extra` and written back unchanged.
    /// What `to_document` writes for the keys this model does not own.
    ///
    /// `extra` keeps only what DIFFERS from these, so a column built here
    /// round-trips to ITSELF (the nulls carry no information and would
    /// otherwise make `def -> doc -> def` inequal), while a real value the
    /// other server wrote is still preserved.
    fn unmodelled_defaults() -> Document {
        doc! {
            "default_expr": Bson::Null,
            "comment": Bson::Null,
            "enum_type": Bson::Null,
            "domain_type": Bson::Null,
            "generated": Bson::Null,
            "composite_type": Bson::Null,
            "composite_fields": Bson::Null,
            "json_plain": false,
        }
    }

    const OWNED_KEYS: &'static [&'static str] = &[
        "name",
        "type",
        "field",
        "pk",
        "nullable",
        "has_default",
        "default",
        "sequence",
        "identity",
        "decl_oid",
        "typmod",
    ];

    /// The `(type, decl_oid)` pair the catalog stores for this column.
    ///
    /// The Python server records a declared string type as `text` plus the
    /// oid it was declared with, so that is what both servers write.
    fn stored_type(&self) -> (&str, Bson) {
        match self.pg_type.as_str() {
            "bpchar" => ("text", Bson::Int32(1042)),
            "varchar" => ("text", Bson::Int32(1043)),
            other => (other, Bson::Null),
        }
    }

    /// The internal type name for a stored `(type, decl_oid)` pair.
    fn type_from_stored(pg_type: &str, decl_oid: Option<i32>) -> String {
        match decl_oid {
            Some(1042) => "bpchar".to_string(),
            Some(1043) => "varchar".to_string(),
            _ => pg_type.to_string(),
        }
    }

    /// Whether this column is a `bpchar` PRIMARY KEY column whose row keeps
    /// the value as written under the column's own name, while its key field
    /// (`key_field`: `_id`, or `_id.<name>` in a composite key) holds it with
    /// its trailing blanks trimmed -- the key `bpchareq` / `bcTruelen`
    /// compare (Joe, 2026-11-18; RP-693, and RP-1341 for a composite key).
    /// A table created before that layout keeps the value in its key field,
    /// trimmed.
    pub fn is_written_bpchar_key(&self) -> bool {
        self.pk && self.field_override.as_deref() == Some(written_bpchar_field(&self.name).as_str())
    }

    /// The field a PRIMARY KEY column is KEYED by: `_id`, or a composite
    /// key's `_id.<name>`. It is the column's own `field` but for a
    /// written-`bpchar` key (`is_written_bpchar_key`), whose own field holds
    /// the value as written.
    pub fn key_field(&self) -> String {
        if self.is_written_bpchar_key() {
            self.extra
                .get_str(KEY_FIELD_KEY)
                .unwrap_or("_id")
                .to_string()
        } else {
            self.field()
        }
    }

    /// Key this column by `key` (`_id`, or a composite key's `_id.<name>`)
    /// as a PRIMARY KEY column: an unsized `bpchar` takes the
    /// written-`bpchar` layout, any other column is stored in `key` itself.
    /// A timestamp is keyed as a member even when it is the whole key: its
    /// microseconds are a member beside it.
    pub fn set_key_field(&mut self, key: &str) {
        let member;
        let key = if key == "_id" && self.is_timestamp() {
            member = composite_key_field(&self.name);
            &member
        } else {
            key
        };
        self.extra.remove(KEY_FIELD_KEY);
        self.field_override = if self.takes_written_bpchar_key() {
            if key != "_id" {
                self.extra.insert(KEY_FIELD_KEY, key);
            }
            Some(written_bpchar_field(&self.name))
        } else {
            (key != "_id").then(|| key.to_string())
        };
    }

    /// Store this column in a field of its own again: it left the key.
    pub fn clear_key_field(&mut self) {
        self.extra.remove(KEY_FIELD_KEY);
        self.field_override = None;
    }

    /// Whether `field` holds this column's value: its own field, or the one
    /// a written-`bpchar` key is keyed by.
    pub fn is_stored_at(&self, field: &str) -> bool {
        self.field() == field || (self.is_written_bpchar_key() && self.key_field() == field)
    }

    /// Whether this column's cells hold an unsized `bpchar` value as written,
    /// trailing blanks and all (`bpcharin` at typmod -1 drops none; RP-693
    /// step 5): any unsized `bpchar` column but a key column of a table
    /// created before the written layout, or one whose name cannot take it
    /// (`takes_written_bpchar_key`), whose stored value IS the key, trimmed.
    /// Every index over such a column keys it trimmed (`bcTruelen`):
    /// `key_field` for a written-`bpchar` key
    /// (`is_written_bpchar_key`), an expression index for a UNIQUE or a
    /// CREATE INDEX. A store this server can open (format 15) was written
    /// after RP-693 step 2 made a UNIQUE that expression index; a plain
    /// CREATE INDEX made before this layout is a storage index over the
    /// value, which a filter on the column no longer reads.
    pub fn keeps_written_bpchar(&self) -> bool {
        self.pg_type == "bpchar" && self.typmod <= 4 && (!self.pk || self.is_written_bpchar_key())
    }

    /// Whether this column is one member of a COMPOSITE primary key, keyed
    /// by `_id.<name>`.
    pub fn is_composite_key_member(&self) -> bool {
        self.pk && self.field_override.is_some() && self.key_field().starts_with("_id.")
    }

    /// Whether a new PRIMARY KEY column like this one takes the
    /// written-`bpchar` layout (`is_written_bpchar_key`): an unsized
    /// `bpchar`, whose value is not padded back on the way out, whatever
    /// its name (`written_bpchar_field`; RP-1583).
    pub fn takes_written_bpchar_key(&self) -> bool {
        (self.pg_type == "bpchar" && self.typmod <= 4) || self.is_vector()
    }

    /// Whether this column's values are a date and its [`companion_field`].
    pub fn is_timestamp(&self) -> bool {
        matches!(
            self.pg_type.trim_start_matches("pg_catalog."),
            "timestamp" | "timestamptz"
        )
    }

    /// Whether this is a column of pgvector's `vector`, whose key holds each
    /// -0 as 0 (`vector_cmp` calls them equal), its value as written apart.
    fn is_vector(&self) -> bool {
        self.pg_type == "vector" || self.pg_type.ends_with(".vector")
    }

    /// Whether this is a key column whose key is derived from its value
    /// (`derive_bpchar_keys`).
    fn is_derived_key(&self) -> bool {
        self.pk && (self.pg_type == "bpchar" || self.is_vector())
    }

    pub fn field(&self) -> String {
        match &self.field_override {
            Some(f) => f.clone(),
            None => field_for(&self.name, self.pk),
        }
    }

    /// The column sub-document, field-for-field as the Python server writes it.
    ///
    /// The many always-null members are deliberate: they are part of the shared
    /// on-disk shape, and omitting them would make a Python-side read see a
    /// column with missing keys rather than explicit nulls.
    pub fn to_document(&self) -> Document {
        let (stored_type, decl_oid) = self.stored_type();
        let mut out = doc! {
            "name": &self.name,
            "type": stored_type,
            "field": self.field(),
            "pk": self.pk,
            "nullable": self.nullable,
            "has_default": self.default.is_some(),
            "default": self.default.clone().unwrap_or(Bson::Null),
            "default_expr": Bson::Null,
            "comment": Bson::Null,
            "sequence": self.sequence.as_deref().map_or(Bson::Null, Bson::from),
            "identity": self.identity.as_deref().map_or(Bson::Null, Bson::from),
            "enum_type": Bson::Null,
            "domain_type": Bson::Null,
            "generated": Bson::Null,
            "composite_type": Bson::Null,
            "composite_fields": Bson::Null,
            "json_plain": false,
            "decl_oid": decl_oid,
            "typmod": self.typmod,
        };
        // Anything the other server wrote that this one does not model goes
        // back exactly as it came, OVER the nulls above.
        for (k, v) in &self.extra {
            out.insert(k.clone(), v.clone());
        }
        out
    }

    /// An EXPRESSION default (`now()`, `gen_random_uuid()`), as SQL text,
    /// evaluated for each row an INSERT leaves the column out of. Stored under
    /// the Python server's `default_expr` key, beside `has_default: false`.
    pub fn default_expr(&self) -> Option<&str> {
        self.extra.get_str("default_expr").ok()
    }

    /// Set or clear the expression default. A literal default and an
    /// expression one are exclusive.
    pub fn set_default_expr(&mut self, expr: Option<String>) {
        match expr {
            Some(e) => {
                self.default = None;
                self.extra.insert("default_expr", e);
            }
            None => {
                self.extra.remove("default_expr");
            }
        }
    }

    /// How PostgreSQL's catalog prints a FOLDED constant default that was
    /// written as an expression (`DEFAULT 1 + 2` stores 3, prints `(1 + 2)`).
    /// Display only; the value is `default`.
    pub fn default_sql(&self) -> Option<&str> {
        self.extra.get_str("default_sql").ok()
    }

    pub fn set_default_sql(&mut self, sql: Option<String>) {
        match sql {
            Some(s) => {
                self.extra.insert("default_sql", s);
            }
            None => {
                self.extra.remove("default_sql");
            }
        }
    }

    /// `pg_attribute.attndims`: how many `[]` the column's type was WRITTEN
    /// with (`BuildDescForRelation` counts `typeName->arrayBounds`), not
    /// whether it is an array: `_int4` is 0, `int[][]` 2, `int[3]` 1. A
    /// column whose definition PostgreSQL builds from a type oid (LIKE, a
    /// partition's, an inherited one, `OF type`) has none.
    pub fn ndims(&self) -> i32 {
        self.extra.get_i32(ATTNDIMS_KEY).unwrap_or(0)
    }

    pub fn set_ndims(&mut self, ndims: i32) {
        if ndims > 0 {
            self.extra.insert(ATTNDIMS_KEY, ndims);
        } else {
            self.extra.remove(ATTNDIMS_KEY);
        }
    }

    pub fn from_document(d: &Document) -> Option<Self> {
        let decl_oid = d.get_i32("decl_oid").ok();
        Some(Self {
            name: d.get_str("name").ok()?.to_string(),
            field_override: d
                .get_str("field")
                .ok()
                .filter(|f| {
                    f.starts_with("_id.")
                        // A written-`bpchar` key's own field (RP-693,
                        // RP-1583).
                        || (d.get_bool("pk").unwrap_or(false)
                            && d.get_str("name").is_ok_and(|n| written_bpchar_field(n) == *f))
                })
                .map(str::to_string),
            pg_type: Self::type_from_stored(d.get_str("type").ok()?, decl_oid),
            pk: d.get_bool("pk").unwrap_or(false),
            nullable: d.get_bool("nullable").unwrap_or(true),
            sequence: d.get_str("sequence").ok().map(str::to_string),
            identity: d.get_str("identity").ok().map(str::to_string),
            // Everything this model does not own, kept so a rewrite puts it
            // back rather than erasing it.
            extra: {
                let defaults = Self::unmodelled_defaults();
                d.iter()
                    .filter(|(k, v)| {
                        !Self::OWNED_KEYS.contains(&k.as_str())
                            && defaults.get(k.as_str()) != Some(v)
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            },
            default: d
                .get_bool("has_default")
                .unwrap_or(false)
                .then(|| d.get("default").cloned().unwrap_or(Bson::Null)),
            source: None,
            typmod: d.get_i32("typmod").unwrap_or(-1),
        })
    }
}

/// A declared CHECK constraint. `expression` is the SQL text of the
/// predicate (PostgreSQL's deparse of what the user wrote, e.g. `(a > 0)`);
/// the server re-plans it against the table's columns on every write.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckConstraint {
    pub name: String,
    pub expression: String,
    /// `COMMENT ON CONSTRAINT`, shared with the Python server.
    pub comment: Option<String>,
    /// Added `NOT VALID`: enforced on new writes, not yet checked against the
    /// rows already there (`VALIDATE CONSTRAINT` does that). Recorded only
    /// when set, so the shared shape is unchanged otherwise.
    pub not_valid: bool,
}

/// A declared UNIQUE constraint, in the Python server's on-disk shape
/// (`src/secantus/sql/catalog.py`'s `UniqueConstraint`). Every key that side
/// writes is round-tripped here, including the ones this server does not act
/// on yet, so a table created by one server reads back intact in the other —
/// dropping an unknown key would silently rewrite the other server's catalog.
///
/// `deferrable` constraints are judged at COMMIT rather than per write, so they
/// are deliberately NOT backed by a storage index; `exclusion` marks an
/// `EXCLUDE (col WITH =)`, which is unique enforcement reported as `23P01`.
#[derive(Debug, Clone, PartialEq)]
pub struct UniqueConstraint {
    pub name: String,
    pub columns: Vec<String>,
    pub deferrable: bool,
    pub initially_deferred: bool,
    pub comment: Option<String>,
    pub exclusion: bool,
    /// An `EXCLUDE` constraint's per-column operators when any is not `=`
    /// (`&&` over a range): enforced by the executor row by row rather than
    /// by a unique index. Empty for UNIQUE and for an all-`=` EXCLUDE, which
    /// is the Python server's shape.
    pub exclusion_ops: Vec<String>,
    /// The EXCLUDE's access method (`gist`, `btree`), for its definition.
    pub exclusion_method: Option<String>,
    /// `UNIQUE NULLS NOT DISTINCT` (PostgreSQL 15): NULLs collide like any
    /// other value. Recorded only when set, so the shared shape is unchanged
    /// for every constraint without it.
    pub nulls_not_distinct: bool,
    /// A DEFERRABLE PRIMARY KEY (RP-281). Storage's `_id_` is unique per
    /// write, so a deferrable key cannot be the row's `_id`: the table keeps
    /// a generated one, and the key is judged as a deferrable UNIQUE is (at
    /// statement end, or at COMMIT when deferred) while the catalogs report
    /// it as the PRIMARY KEY. Recorded only when set.
    pub primary: bool,
    /// The oid its index drew when the constraint was made: PostgreSQL's
    /// one counter, so an index's oid is its place in creation order.
    /// `None` for a constraint recorded before oids were drawn.
    pub oid: Option<i64>,
    /// Its index's storage parameters (`UNIQUE (b) WITH (fillfactor = 70)`,
    /// `ALTER INDEX ... SET`), as `pg_class.reloptions` keeps them.
    /// Recorded only when set.
    pub reloptions: Vec<String>,
}

impl UniqueConstraint {
    pub fn new(name: &str, columns: Vec<String>) -> Self {
        Self {
            name: name.to_string(),
            columns,
            deferrable: false,
            initially_deferred: false,
            comment: None,
            exclusion: false,
            exclusion_ops: Vec::new(),
            exclusion_method: None,
            nulls_not_distinct: false,
            primary: false,
            oid: None,
            reloptions: Vec::new(),
        }
    }

    pub fn to_document(&self) -> Document {
        let mut d = doc! {
            "name": &self.name,
            "columns": self.columns.iter().map(|c| Bson::String(c.clone()))
                .collect::<Vec<_>>(),
            "deferrable": self.deferrable,
            "initially_deferred": self.initially_deferred,
            "comment": self.comment.clone().map(Bson::String).unwrap_or(Bson::Null),
            "exclusion": self.exclusion,
        };
        if !self.exclusion_ops.is_empty() {
            d.insert("exclusion_ops", self.exclusion_ops.clone());
        }
        if let Some(m) = &self.exclusion_method {
            d.insert("exclusion_method", m.as_str());
        }
        if self.primary {
            d.insert("primary", true);
        }
        if self.nulls_not_distinct {
            d.insert("nulls_not_distinct", true);
        }
        if let Some(oid) = self.oid {
            d.insert("oid", oid);
        }
        if !self.reloptions.is_empty() {
            d.insert("reloptions", self.reloptions.clone());
        }
        d
    }

    pub fn from_document(d: &Document) -> Option<Self> {
        Some(Self {
            name: d.get_str("name").ok()?.to_string(),
            columns: d
                .get_array("columns")
                .ok()?
                .iter()
                .filter_map(|b| b.as_str().map(str::to_string))
                .collect(),
            deferrable: d.get_bool("deferrable").unwrap_or(false),
            initially_deferred: d.get_bool("initially_deferred").unwrap_or(false),
            comment: d.get_str("comment").ok().map(str::to_string),
            exclusion: d.get_bool("exclusion").unwrap_or(false),
            exclusion_ops: d
                .get_array("exclusion_ops")
                .map(|a| {
                    a.iter()
                        .filter_map(|b| b.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            exclusion_method: d.get_str("exclusion_method").ok().map(str::to_string),
            nulls_not_distinct: d.get_bool("nulls_not_distinct").unwrap_or(false),
            primary: d.get_bool("primary").unwrap_or(false),
            oid: d.get_i64("oid").ok(),
            reloptions: d
                .get_array("reloptions")
                .map(|a| {
                    a.iter()
                        .filter_map(|b| b.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// A declared FOREIGN KEY constraint, in the Python server's on-disk shape.
/// `on_delete` / `on_update` are the referential action keywords as PostgreSQL
/// spells them (`NO ACTION`, `RESTRICT`, `CASCADE`, `SET NULL`, `SET DEFAULT`);
/// `None` is the default (`NO ACTION`).
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_delete: Option<String>,
    pub on_update: Option<String>,
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// `MATCH FULL`: a key with SOME null columns is a violation, not a
    /// pass. Written only when set, so the shared document shape is the
    /// Python server's for the default MATCH SIMPLE.
    pub match_full: bool,
    /// `COMMENT ON CONSTRAINT`, shared with the Python server.
    pub comment: Option<String>,
    /// The oid `CreateConstraintEntry` drew for it from PostgreSQL's one
    /// counter, so its place in creation order among what depends on the
    /// referenced table (RP-560). `None` for a key recorded before foreign
    /// keys drew oids. Recorded only when set.
    pub oid: Option<i64>,
}

impl CheckConstraint {
    pub fn to_document(&self) -> Document {
        let mut d = doc! {
            "name": &self.name,
            "expression": &self.expression,
            "comment": self.comment.clone().map_or(Bson::Null, Bson::String),
        };
        if self.not_valid {
            d.insert("not_valid", true);
        }
        d
    }

    pub fn from_document(d: &Document) -> Option<Self> {
        Some(Self {
            name: d.get_str("name").ok()?.to_string(),
            expression: d.get_str("expression").ok()?.to_string(),
            comment: d.get_str("comment").ok().map(str::to_string),
            not_valid: d.get_bool("not_valid").unwrap_or(false),
        })
    }
}

impl ForeignKey {
    pub fn to_document(&self) -> Document {
        let mut d = doc! {
            "name": &self.name,
            "columns": self.columns.clone(),
            "ref_table": &self.ref_table,
            "ref_columns": self.ref_columns.clone(),
            "on_delete": self.on_delete.as_deref().map_or(Bson::Null, Bson::from),
            "on_update": self.on_update.as_deref().map_or(Bson::Null, Bson::from),
            "deferrable": self.deferrable,
            "initially_deferred": self.initially_deferred,
            "comment": self.comment.clone().map_or(Bson::Null, Bson::String),
        };
        if self.match_full {
            d.insert("match_full", true);
        }
        if let Some(oid) = self.oid {
            d.insert("oid", oid);
        }
        d
    }

    pub fn from_document(d: &Document) -> Option<Self> {
        let strings = |key: &str| -> Option<Vec<String>> {
            Some(
                d.get_array(key)
                    .ok()?
                    .iter()
                    .filter_map(|b| b.as_str().map(str::to_string))
                    .collect(),
            )
        };
        Some(Self {
            name: d.get_str("name").ok()?.to_string(),
            columns: strings("columns")?,
            ref_table: d.get_str("ref_table").ok()?.to_string(),
            ref_columns: strings("ref_columns")?,
            on_delete: d.get_str("on_delete").ok().map(str::to_string),
            on_update: d.get_str("on_update").ok().map(str::to_string),
            deferrable: d.get_bool("deferrable").unwrap_or(false),
            initially_deferred: d.get_bool("initially_deferred").unwrap_or(false),
            match_full: d.get_bool("match_full").unwrap_or(false),
            comment: d.get_str("comment").ok().map(str::to_string),
            oid: d.get_i64("oid").ok(),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableDef {
    pub name: String,
    pub columns: Vec<Column>,
    /// `CREATE TEMP TABLE`: reflected as living in a `pg_temp_N` schema.
    pub temp: bool,
    pub check_constraints: Vec<CheckConstraint>,
    pub foreign_keys: Vec<ForeignKey>,
    pub unique_constraints: Vec<UniqueConstraint>,
    /// Every table-level catalog key this model does not own -- `comment`,
    /// `pk_name`, `pk_comment`, `pk_column_order`, `expr_indexes` -- kept
    /// verbatim, as `Column::extra` does for columns. They used to be written
    /// back as NULLs, so a Rust rewrite of a table erased what the Python
    /// server recorded (a `COMMENT ON TABLE`, a named primary key).
    pub extra: Document,
    /// The system columns a stored table answers besides its own --
    /// `ctid`, `xmin`, `cmin`, `xmax`, `cmax` -- each read from a hidden
    /// field the writer stamps on every row ([`SYSTEM_FIELDS`]). Found by
    /// name ([`TableDef::column`]), never listed with `columns`.
    pub system_columns: Vec<Column>,
}

/// The hidden fields behind a stored table's system columns:
/// `(column, field, type)`. `xmax` has none: a live row's is 0.
pub const SYSTEM_FIELDS: [(&str, &str, &str); 5] = [
    ("ctid", "__sys_ctid", "tid"),
    ("xmin", "__sys_xmin", "xid"),
    ("cmin", "__sys_cid", "cid"),
    ("xmax", "__sys_xmax", "xid"),
    ("cmax", "__sys_cid", "cid"),
];

/// The system columns, as [`TableDef::system_columns`] holds them.
pub fn system_columns() -> Vec<Column> {
    SYSTEM_FIELDS
        .iter()
        .map(|(name, field, ty)| {
            let mut c = Column::new(name, ty, false);
            c.field_override = Some((*field).to_string());
            c
        })
        .collect()
}

/// The key a `bpchar` or `vector` value is compared by: its trailing blanks
/// dropped, or each -0 of its elements as 0 (BSON's float32 vector: two bytes,
/// then the elements little-endian).
pub fn key_of_value(v: &Bson) -> Bson {
    match v {
        Bson::String(s) => Bson::String(s.trim_end_matches(' ').to_string()),
        Bson::Binary(b) if b.subtype == bson::spec::BinarySubtype::Vector => {
            let mut key = b.clone();
            let elements = key.bytes.get_mut(2..).unwrap_or_default();
            for e in elements.as_chunks_mut::<4>().0 {
                if *e == [0, 0, 0, 0x80] {
                    e.fill(0);
                }
            }
            Bson::Binary(key)
        }
        other => other.clone(),
    }
}

impl TableDef {
    /// Whether a row of this table needs `derive_bpchar_keys`: it has a
    /// `bpchar` or `vector` PRIMARY KEY column, or a timestamp's, whose
    /// microseconds are in the key.
    pub fn has_bpchar_key(&self) -> bool {
        self.columns
            .iter()
            .any(|c| c.is_derived_key() || (c.is_timestamp() && c.is_composite_key_member()))
    }

    /// Whether `derive_bpchar_keys` may change a row of this table: it has a
    /// `bpchar` PRIMARY KEY column, or a composite key to put in order.
    pub fn has_derived_key(&self) -> bool {
        self.has_bpchar_key() || self.columns.iter().any(Column::is_composite_key_member)
    }

    /// Key `row` (keyed by stored field, a composite key flattened to
    /// `_id.<name>`) by `bpchar`'s comparison, which ignores trailing blanks
    /// (`bpchareq` / `bcTruelen`; RP-693): a written-`bpchar` key column
    /// (`Column::is_written_bpchar_key`) sets its key field from its value
    /// as written, trimmed; every other `bpchar` key column -- a `char(n)`,
    /// or an unsized key of a table created before that layout -- is stored
    /// trimmed, and its key field is trimmed in place, whatever path built
    /// the row (COPY's did not). A row without the column's field is left
    /// alone: an UPDATE's SET list names only what it changes. A composite
    /// key's fields are left in table-column order (`canonical_key_order`).
    pub fn derive_bpchar_keys(&self, d: &mut Document) {
        let trim = key_of_value;
        for c in self.columns.iter().filter(|c| c.is_derived_key()) {
            if c.is_written_bpchar_key() {
                if let Some(v) = d.get(c.field()) {
                    let key = trim(v);
                    d.insert(c.key_field(), key);
                }
            } else {
                let f = c.field();
                if let Some(v) = d.get(&f) {
                    let key = trim(v);
                    d.insert(f, key);
                }
            }
        }
        self.canonical_key_order(d);
    }

    /// Put a composite primary key's `_id.<name>` fields in TABLE-column
    /// order, so the `_id` subdocument they become on write is the same
    /// document however the statement listed its columns: two that differ
    /// only in field order are different keys. A timestamp is followed by its
    /// microseconds, 0 for none: every row's key has the same members.
    pub fn canonical_key_order(&self, d: &mut Document) {
        for c in self.columns.iter().filter(|c| c.is_composite_key_member()) {
            let f = c.key_field();
            let companion = companion_field(&f);
            let rest = d.remove(&companion);
            if let Some(v) = d.remove(&f) {
                d.insert(f, v);
                if c.is_timestamp() {
                    d.insert(companion, rest.unwrap_or(Bson::Int32(0)));
                }
            }
        }
    }

    /// `extra`'s record of each column's attnum, kept once a column has
    /// been dropped (until then a column's attnum is its place).
    const ATTNUMS: &'static str = "attnums";
    /// `extra`'s dropped columns' attnums, the slots `pg_attribute` keeps.
    const DROPPED_ATTNUMS: &'static str = "dropped_attnums";

    fn ints(&self, key: &str) -> Option<Vec<i16>> {
        let a = self.extra.get_array(key).ok()?;
        Some(
            a.iter()
                .filter_map(|v| match v {
                    Bson::Int32(n) => i16::try_from(*n).ok(),
                    Bson::Int64(n) => i16::try_from(*n).ok(),
                    _ => None,
                })
                .collect(),
        )
    }

    /// The attnum of the column at `index`: PostgreSQL numbers a table's
    /// columns once and for good, so a dropped column leaves its number.
    pub fn attnum(&self, index: usize) -> i16 {
        self.ints(Self::ATTNUMS)
            .and_then(|a| a.get(index).copied())
            .unwrap_or_else(|| i16::try_from(index + 1).unwrap_or(i16::MAX))
    }

    /// The attnum of the column named `name`.
    pub fn attnum_of(&self, name: &str) -> Option<i16> {
        self.columns
            .iter()
            .position(|c| c.name == name)
            .map(|i| self.attnum(i))
    }

    /// The dropped columns' attnums, ascending.
    pub fn dropped_attnums(&self) -> Vec<i16> {
        let mut d = self.ints(Self::DROPPED_ATTNUMS).unwrap_or_default();
        d.sort_unstable();
        d
    }

    /// `pg_class.relnatts`: every attnum the table has used, a dropped
    /// column's slot included (PostgreSQL never renumbers or reuses one).
    pub fn natts(&self) -> i16 {
        (0..self.columns.len())
            .map(|i| self.attnum(i))
            .chain(self.dropped_attnums())
            .max()
            .unwrap_or(0)
    }

    /// Drop the column at `index`, leaving its attnum as a dropped slot.
    pub fn drop_column_at(&mut self, index: usize) {
        if index >= self.columns.len() {
            return;
        }
        let mut attnums: Vec<i16> = (0..self.columns.len()).map(|i| self.attnum(i)).collect();
        let slot = attnums.remove(index);
        self.columns.remove(index);
        let mut dropped = self.dropped_attnums();
        dropped.push(slot);
        self.extra.insert(
            Self::ATTNUMS,
            attnums.into_iter().map(i32::from).collect::<Vec<_>>(),
        );
        self.extra.insert(
            Self::DROPPED_ATTNUMS,
            dropped.into_iter().map(i32::from).collect::<Vec<_>>(),
        );
    }

    /// Add a column, numbered after every attnum the table has used.
    pub fn push_column(&mut self, column: Column) {
        if let Some(mut attnums) = self.ints(Self::ATTNUMS) {
            let next = attnums
                .iter()
                .chain(self.dropped_attnums().iter())
                .max()
                .copied()
                .unwrap_or(0)
                + 1;
            attnums.push(next);
            self.extra.insert(
                Self::ATTNUMS,
                attnums.into_iter().map(i32::from).collect::<Vec<_>>(),
            );
        }
        self.columns.push(column);
    }

    pub fn new(name: &str, columns: Vec<Column>) -> Self {
        Self {
            name: name.to_string(),
            columns,
            temp: false,
            check_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            unique_constraints: Vec::new(),
            extra: Document::new(),
            system_columns: Vec::new(),
        }
    }

    const OWNED_KEYS: &'static [&'static str] = &[
        "_id",
        "table",
        "collection",
        "columns",
        "temp",
        "foreign_keys",
        "check_constraints",
        "unique_constraints",
    ];

    /// What `to_document` writes for the keys this model does not own; see
    /// `Column::unmodelled_defaults`.
    fn unmodelled_defaults() -> Document {
        doc! {
            "comment": Bson::Null,
            "pk_name": Bson::Null,
            "pk_comment": Bson::Null,
            "pk_column_order": Bson::Null,
            "expr_indexes": Vec::<Bson>::new(),
        }
    }

    /// `COMMENT ON TABLE`'s text, if any.
    pub fn comment(&self) -> Option<&str> {
        self.extra.get_str("comment").ok()
    }

    /// Set or clear (`None`) the table's comment.
    pub fn set_comment(&mut self, comment: Option<String>) {
        match comment {
            Some(c) => {
                self.extra.insert("comment", c);
            }
            None => {
                self.extra.remove("comment");
            }
        }
    }

    /// One of the table's own columns, never a system column: what an
    /// INSERT or UPDATE may name as a target.
    pub fn user_column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// Is `name` one of the system columns PostgreSQL gives every table
    /// (`ctid`, `xmin`, `cmin`, `xmax`, `cmax`, `tableoid`)?
    pub fn is_system_column_name(name: &str) -> bool {
        matches!(
            name,
            "ctid" | "xmin" | "cmin" | "xmax" | "cmax" | "tableoid"
        )
    }

    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns
            .iter()
            .find(|c| c.name == name)
            .or_else(|| self.system_columns.iter().find(|c| c.name == name))
    }

    /// The stored field for a column name, for lowering a predicate: the PK
    /// becomes `_id`. Returns `None` for a column the table does not have, so
    /// the caller can raise PostgreSQL's 42703 rather than invent a field.
    pub fn field_of(&self, column: &str) -> Option<String> {
        self.column(column).map(|c| c.field())
    }

    pub fn to_document(&self) -> Document {
        // In the Python server's key order (the golden test pins it), each
        // unmodelled key its stored value or its default.
        let defaults = Self::unmodelled_defaults();
        let get = |k: &str| -> Bson {
            self.extra
                .get(k)
                .cloned()
                .or_else(|| defaults.get(k).cloned())
                .unwrap_or(Bson::Null)
        };
        let mut out = doc! {
            "_id": &self.name,
            "table": &self.name,
            "collection": &self.name,
            "columns": self.columns.iter().map(|c| Bson::Document(c.to_document()))
                .collect::<Vec<_>>(),
            "comment": get("comment"),
            "pk_name": get("pk_name"),
            "pk_comment": get("pk_comment"),
            "pk_column_order": get("pk_column_order"),
            "temp": self.temp,
            "foreign_keys": self.foreign_keys.iter().map(|f| Bson::Document(f.to_document()))
                .collect::<Vec<_>>(),
            "check_constraints": self.check_constraints.iter()
                .map(|c| Bson::Document(c.to_document()))
                .collect::<Vec<_>>(),
            "unique_constraints": self.unique_constraints.iter()
                .map(|u| Bson::Document(u.to_document()))
                .collect::<Vec<_>>(),
            "expr_indexes": get("expr_indexes"),
        };
        // Keys neither model knows, after the known ones.
        for (k, v) in &self.extra {
            if !out.contains_key(k) {
                out.insert(k.clone(), v.clone());
            }
        }
        out
    }

    pub fn from_document(d: &Document) -> Option<Self> {
        let cols = d.get_array("columns").ok()?;
        Some(Self {
            name: d.get_str("table").ok()?.to_string(),
            columns: cols
                .iter()
                .filter_map(|b| b.as_document())
                .filter_map(Column::from_document)
                .collect(),
            temp: d.get_bool("temp").unwrap_or(false),
            check_constraints: d
                .get_array("check_constraints")
                .map(|a| {
                    a.iter()
                        .filter_map(|b| b.as_document())
                        .filter_map(CheckConstraint::from_document)
                        .collect()
                })
                .unwrap_or_default(),
            foreign_keys: d
                .get_array("foreign_keys")
                .map(|a| {
                    a.iter()
                        .filter_map(|b| b.as_document())
                        .filter_map(ForeignKey::from_document)
                        .collect()
                })
                .unwrap_or_default(),
            unique_constraints: d
                .get_array("unique_constraints")
                .map(|a| {
                    a.iter()
                        .filter_map(|b| b.as_document())
                        .filter_map(UniqueConstraint::from_document)
                        .collect()
                })
                .unwrap_or_default(),
            extra: {
                let defaults = Self::unmodelled_defaults();
                d.iter()
                    .filter(|(k, v)| {
                        !Self::OWNED_KEYS.contains(&k.as_str())
                            && defaults.get(k.as_str()) != Some(v)
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            },
            system_columns: system_columns(),
        })
    }
}

#[cfg(test)]
mod golden;

#[cfg(test)]
mod bpchar_key_tests {
    use super::{Column, TableDef};
    use bson::{doc, Bson};

    fn written_key() -> Column {
        let mut c = Column::new("a", "bpchar", true);
        c.field_override = Some("a".into());
        c
    }

    #[test]
    fn a_written_bpchar_key_round_trips_through_the_catalog() {
        // RP-693: the layout is the column's `field`, so it survives a restart.
        let c = written_key();
        let back = Column::from_document(&c.to_document()).unwrap();
        assert!(back.is_written_bpchar_key());
        assert!(!back.is_composite_key_member());
        assert_eq!(back.field(), "a");
    }

    #[test]
    fn a_key_stored_before_the_layout_stays_in_id() {
        // A store written before RP-693 names `_id` as the key's field: it
        // keeps that layout and its answers.
        let c = Column::new("a", "bpchar", true);
        let back = Column::from_document(&c.to_document()).unwrap();
        assert_eq!(back.field_override, None);
        assert!(!back.is_written_bpchar_key());
        assert_eq!(back.field(), "_id");
        // A non-key column whose field is its name has no override either.
        let plain = Column::new("a", "bpchar", false);
        assert_eq!(
            Column::from_document(&plain.to_document())
                .unwrap()
                .field_override,
            None
        );
    }

    #[test]
    fn derive_bpchar_keys_trims_the_key_and_keeps_the_value() {
        let def = TableDef::new("p", vec![written_key(), Column::new("b", "int4", false)]);
        let mut d = doc! { "a": "k  ", "b": 1 };
        def.derive_bpchar_keys(&mut d);
        assert_eq!(d.get("a"), Some(&Bson::String("k  ".into())));
        assert_eq!(d.get("_id"), Some(&Bson::String("k".into())));
        // A SET list without the key leaves `_id` alone.
        let mut set = doc! { "b": 2 };
        def.derive_bpchar_keys(&mut set);
        assert_eq!(set, doc! { "b": 2 });
    }

    #[test]
    fn derive_bpchar_keys_trims_every_other_bpchar_key_in_place() {
        // The old layout, a `char(n)` and a composite member are stored
        // trimmed; a COPY row reaching the write untrimmed is keyed trimmed.
        let def = TableDef::new("p", vec![Column::new("a", "bpchar", true)]);
        let mut d = doc! { "_id": "w  " };
        def.derive_bpchar_keys(&mut d);
        assert_eq!(d, doc! { "_id": "w" });

        let mut a = Column::new("a", "bpchar", true);
        a.field_override = Some("_id.a".into());
        let mut b = Column::new("b", "int4", true);
        b.field_override = Some("_id.b".into());
        let def = TableDef::new("q", vec![a, b]);
        let mut d = doc! { "_id.a": "w ", "_id.b": 1 };
        def.derive_bpchar_keys(&mut d);
        assert_eq!(d, doc! { "_id.a": "w", "_id.b": 1 });
        assert!(def.columns[0].is_composite_key_member());
    }

    #[test]
    fn a_composite_members_key_field_round_trips_and_is_derived_in_order() {
        // RP-1341: each member keeps its value, `_id.<name>` is it trimmed,
        // in table-column order however the row was built.
        let mut a = Column::new("a", "bpchar", true);
        a.set_key_field("_id.a");
        let mut b = Column::new("b", "int4", true);
        b.set_key_field("_id.b");
        let a = Column::from_document(&a.to_document()).unwrap();
        assert!(a.is_written_bpchar_key() && a.is_composite_key_member());
        assert_eq!((a.field(), a.key_field()), ("a".into(), "_id.a".into()));
        assert_eq!((b.field(), b.key_field()), ("_id.b".into(), "_id.b".into()));
        assert!(a.is_stored_at("a") && a.is_stored_at("_id.a") && !a.is_stored_at("_id"));
        let mut dropped = a.clone();
        dropped.pk = false;
        dropped.clear_key_field();
        assert_eq!(dropped.field(), "a");
        assert!(dropped.extra.is_empty());
        let def = TableDef::new("q", vec![a, b]);
        let mut d = doc! { "_id.b": 1, "a": "w " };
        def.derive_bpchar_keys(&mut d);
        assert_eq!(d, doc! { "a": "w ", "_id.a": "w", "_id.b": 1 });
    }

    #[test]
    fn any_unsized_bpchar_key_takes_the_layout() {
        assert!(Column::new("a", "bpchar", true).takes_written_bpchar_key());
        let mut sized = Column::new("a", "bpchar", true);
        sized.typmod = 7;
        assert!(!sized.takes_written_bpchar_key());
        assert!(!Column::new("a", "text", true).takes_written_bpchar_key());
        // A name a filter cannot address keeps its value in a field of its
        // own, and is still a written key (RP-1583).
        for (name, field) in [
            ("a", "a"),
            ("_id", "\u{1}_id"),
            ("x.y", "\u{1}x\u{1}y"),
            ("$d", "\u{1}$d"),
            ("__k", "\u{1}__k"),
        ] {
            let mut c = Column::new(name, "bpchar", true);
            assert!(c.takes_written_bpchar_key(), "{name}");
            c.set_key_field("_id");
            assert_eq!(c.field(), field);
            assert!(c.is_written_bpchar_key(), "{name}");
            assert_eq!(c.key_field(), "_id");
            let back = Column::from_document(&c.to_document()).unwrap();
            assert!(back.is_written_bpchar_key(), "{name}");
            assert_eq!(back.field(), field);
        }
    }
}
