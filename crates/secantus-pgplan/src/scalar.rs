//! Scalar built-in functions.
//!
//! Types matter as much as values here. PostgreSQL's `length` answers `int4`,
//! its `exp` answers `float8`, and `abs` gives back whatever it was handed —
//! and the two rounding families disagree, exactly as they do in casts:
//! `round` on a `numeric` goes half AWAY FROM ZERO while on a `float8` it goes
//! half TO EVEN. Every case here was measured against PostgreSQL 14 rather
//! than assumed.

use crate::{compare_constants, decimal_arith, parse_numeric, Error, Result};
use bson::Bson;

/// Is this a scalar built-in this server implements?
pub fn is_scalar(name: &str) -> bool {
    variadic_base(name).is_some()
        || name == "secantus_hash_partition"
        || SCALAR_NAMES.contains(&name)
        || CATALOG_NAMES.contains(&name)
        || crate::arrays::is_array_function(name)
        || extension_scalar(name).is_some()
        || crate::fts::is_function(name)
        || crate::xml::is_function(name)
        || crate::validators::is_function(name)
        || crate::jsonops::FUNCTIONS.contains(&name)
        || crate::mathfn::FUNCTIONS.contains(&name)
        || crate::snapshots::FUNCTIONS.contains(&name)
        || crate::pgcrypto::is_function(name)
        || crate::vector::is_function(name)
        || crate::trgm::is_function(name)
        || crate::geom::FUNCTIONS.contains(&name)
}

/// Does this built-in's result type follow from its NAME alone?
///
/// Most do, and the planner uses that to type a call it has not run. The array
/// functions that answer an array do not: `array_remove(x, 1)` is whatever
/// `x` is, so they are typed from the CALL by `static_type` instead, and the
/// select-list fast path that only has a name has to step around them.
pub fn has_static_result_type(name: &str) -> bool {
    !crate::arrays::is_array_function(name) || crate::arrays::static_result_type(name).is_some()
}

/// The catalog functions that must be answered by the CONNECTION when they
/// stand alone, rather than folded here.
///
/// Each has a `ConstCol` of its own, and the server's value is the live one:
/// `current_setting` has to see a `set_config` from earlier in the session,
/// and folding it at plan time also means a caller with no session installed
/// (every planner unit test) gets "unrecognized configuration parameter" for
/// a GUC that exists. They are still reachable HERE, which is what makes
/// `current_setting('x') ~ '...'` work -- the expression path has no
/// `ConstCol` to defer to.
pub fn defers_to_connection(name: &str) -> bool {
    matches!(
        name,
        "current_database" | "current_catalog" | "current_setting"
    )
}

/// The catalog-facing built-ins, which a client calls inside an EXPRESSION at
/// least as often as on its own -- `version() LIKE 'PostgreSQL%'`,
/// `current_setting('x') ~ '...'`, `obj_description(oid) IS NULL`.
///
/// Kept apart from `SCALAR_NAMES` because they read SESSION state rather than
/// only their arguments, and because that is the fact worth seeing at a
/// glance: as a bare select-list target they become a `ConstCol` the server
/// resolves, and this list is what lets the constant evaluator reach them too.
/// Is `name` one of the catalog readers (`version`, `format_type`,
/// `obj_description` ...), which take this server's catalog columns?
pub(crate) fn is_catalog_reader(name: &str) -> bool {
    CATALOG_NAMES.contains(&name)
}

const CATALOG_NAMES: &[&str] = &[
    "version",
    "current_schema",
    "current_schemas",
    "current_database",
    "current_catalog",
    "current_setting",
    "pg_backend_pid",
    "pg_is_in_recovery",
    "pg_is_wal_replay_paused",
    "pg_postmaster_start_time",
    "pg_conf_load_time",
    "pg_tablespace_location",
    // Not `pg_blocking_pids`: it rides the executor hook like the advisory
    // locks (`correlated::SEQUENCE_FUNCTIONS`), and listing it here too
    // routes select lists through the const-col path, which cannot take a
    // column argument.
    "inet_client_addr",
    "inet_client_port",
    "inet_server_addr",
    "inet_server_port",
    "pg_client_encoding",
    "pg_reload_conf",
    "format_type",
    "oidvectortypes",
    "pg_encoding_max_length",
    "obj_description",
    "col_description",
    "shobj_description",
    "pg_get_expr",
    "pg_table_is_visible",
    "pg_relation_is_publishable",
    "pg_relation_is_updatable",
    "pg_column_is_updatable",
    "pg_is_other_temp_schema",
    "pg_settings_get_flags",
    "pg_get_userbyid",
    "pg_get_function_sqlbody",
];

/// The extension a function belongs to, when that extension's type is
/// installed. Without the extension PostgreSQL has no such function, and
/// neither does this server.
fn extension_scalar(name: &str) -> Option<crate::ExtensionType> {
    let owner = scalar_owner(name)?;
    let extension = match owner {
        crate::ExtensionType::Geometry => "postgis",
        crate::ExtensionType::Vector => "vector",
        crate::ExtensionType::Hstore => "hstore",
    };
    // In whatever schema: whether the call reaches it is the search path's
    // question, asked before planning (`refuse_invisible_extension_functions`).
    crate::extension_installed(extension).then_some(owner)
}

fn scalar_owner(name: &str) -> Option<crate::ExtensionType> {
    Some(match name {
        "st_geomfromgeojson" | "st_srid" | "st_astext" | "st_asewkt" | "st_geomfromtext"
        | "st_geomfromewkt" => crate::ExtensionType::Geometry,
        "hstore" | "akeys" | "avals" | "skeys" | "svals" | "exist" | "defined"
        | "hstore_to_json" | "hstore_to_jsonb" | "delete" => crate::ExtensionType::Hstore,
        _ => return None,
    })
}

/// The extension a scalar function of an extension type belongs to.
pub(crate) fn extension_of_scalar(name: &str) -> Option<&'static str> {
    scalar_owner(name).map(|o| match o {
        crate::ExtensionType::Geometry => "postgis",
        crate::ExtensionType::Vector => "vector",
        crate::ExtensionType::Hstore => "hstore",
    })
}

const SCALAR_NAMES: &[&str] = &[
    "pg_size_pretty",
    "pg_size_bytes",
    "pg_column_size",
    "to_char",
    "to_number",
    "similar_to_escape",
    "similar_escape",
    "jsonb_path_exists",
    "jsonb_path_match",
    "jsonb_path_query_first",
    "jsonb_path_query_array",
    "jsonb_path_exists_tz",
    "jsonb_path_match_tz",
    "jsonb_path_query_first_tz",
    "jsonb_path_query_array_tz",
    "gen_random_uuid",
    "uuid_generate_v4",
    "random",
    "upper",
    "lower",
    "initcap",
    "length",
    "char_length",
    "character_length",
    "octet_length",
    "bit_length",
    "btrim",
    "trim",
    "ltrim",
    "rtrim",
    "substr",
    "substring",
    "replace",
    "repeat",
    "reverse",
    "left",
    "right",
    "strpos",
    "position",
    "concat",
    "concat_ws",
    "md5",
    "sha224",
    "sha256",
    "sha384",
    "sha512",
    "quote_ident",
    "format",
    "chr",
    "ascii",
    "char",
    "split_part",
    "starts_with",
    "lpad",
    "rpad",
    "to_hex",
    "acldefault",
    "makeaclitem",
    "cash_words",
    "getdatabaseencoding",
    "pg_encoding_to_char",
    "pg_char_to_encoding",
    "translate",
    "overlay",
    "quote_literal",
    "quote_nullable",
    "normalize",
    "is_normalized",
    "regexp_count",
    "regexp_instr",
    "regexp_substr",
    "regexp_like",
    "regexp_split_to_array",
    "unistr",
    "convert_from",
    "abs",
    "ceil",
    "ceiling",
    "floor",
    "round",
    "trunc",
    "sqrt",
    "exp",
    "ln",
    "log",
    "log10",
    "power",
    "pow",
    "scale",
    "numeric_send",
    "min_scale",
    "trim_scale",
    "mod",
    "sign",
    "div",
    "greatest",
    "least",
    "get_byte",
    "set_byte",
    "encode",
    "decode",
    "now",
    // The planner's own: an inet / cidr value's order key (`enum_order`).
    "__net_sortkey",
    "__vector_sortkey",
    "__interval_key",
    "__range_sortkey",
    "__typmod_coerce",
    "__alias_check",
    "__net_op",
    "__net_arith",
    "__net_diff",
    "__coll_key",
    "__coll_keyv",
    "__coll_keys",
    "__coll_hash",
    "__coll_hash_extended",
    "__coll_cmp",
    "__coll_compare",
    "__coll_extreme",
    "__regex_quote",
    "__coll_value",
    "transaction_timestamp",
    "statement_timestamp",
    "clock_timestamp",
];

thread_local! {
    /// `(transaction start, statement start)` in Unix microseconds, as the
    /// executor installs them per statement (`set_clocks`).
    static CLOCKS: std::cell::Cell<Option<(i64, i64)>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// The PID of the backend this thread serves, as its `BackendKeyData`
    /// carried it (`set_backend_pid`).
    static BACKEND_PID: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// What `pg_reload_conf()` does on this thread's connection, and whether
/// its user may ask for it.
type ReloadConf = Box<dyn Fn() -> bool>;

thread_local! {
    static RELOAD_CONF: std::cell::RefCell<Option<ReloadConf>> =
        const { std::cell::RefCell::new(None) };
}

/// Install what `pg_reload_conf()` runs on this thread. The hook answers
/// `false` for a user who may not call it, and the call is then PostgreSQL's
/// 42501.
pub fn set_reload_conf(hook: Option<ReloadConf>) {
    RELOAD_CONF.with(|h| *h.borrow_mut() = hook);
}

thread_local! {
    /// The connection's `(client, server)` socket addresses, as
    /// `inet_client_addr()` and its kin answer them (`set_connection_addrs`).
    static CONNECTION_ADDRS: std::cell::Cell<Option<(std::net::SocketAddr, Option<std::net::SocketAddr>)>> =
        const { std::cell::Cell::new(None) };
}

/// Install, for the statements that follow on this thread, the client and
/// server addresses of the connection they are from; `None` where it has
/// none.
pub fn set_connection_addrs(addrs: Option<(std::net::SocketAddr, Option<std::net::SocketAddr>)>) {
    CONNECTION_ADDRS.with(|a| a.set(addrs));
}

/// `inet_client_addr()` & co.: the address (an IPv4-mapped one as IPv4) or
/// the port; NULL where there is no TCP connection.
fn connection_addr(name: &str) -> Bson {
    let Some((client, server)) = CONNECTION_ADDRS.with(|a| a.get()) else {
        return Bson::Null;
    };
    let addr = if name.starts_with("inet_client") {
        Some(client)
    } else {
        server
    };
    match (addr, name.ends_with("_port")) {
        (None, _) => Bson::Null,
        (Some(a), true) => Bson::Int32(i32::from(a.port())),
        // Carried as an `inet` is, its canonical `addr/masklen` text.
        (Some(a), false) => inet_of(a.ip()),
    }
}

/// An address as an `inet` value carries it: its canonical `addr/masklen`
/// text, the form `inet_client_addr()` and `pg_stat_activity` answer.
pub fn inet_of(ip: std::net::IpAddr) -> Bson {
    crate::net::normalize_inet(&ip.to_canonical().to_string()).map_or(Bson::Null, Bson::String)
}

/// When the server started: `pg_postmaster_start_time()`, and
/// `pg_conf_load_time()`, which this server's configuration shares.
pub fn postmaster_start() -> bson::DateTime {
    static START: std::sync::OnceLock<bson::DateTime> = std::sync::OnceLock::new();
    *START.get_or_init(bson::DateTime::now)
}

/// Install the PID `pg_backend_pid()` answers inside an expression, for the
/// statements that follow on this thread. A connection's statements can run
/// on any of the server's threads, and other connections' on this one, so
/// each installs its own.
pub fn set_backend_pid(pid: i32) {
    BACKEND_PID.with(|p| p.set(pid));
}

/// Install the transaction's and the statement's start for the statements
/// that follow on this thread.
pub fn set_clocks(transaction_start: i64, statement_start: i64) {
    CLOCKS.with(|c| c.set(Some((transaction_start, statement_start))));
}

/// The wall clock, in Unix microseconds.
pub fn wall_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// `now()`: the TRANSACTION's start, as PostgreSQL has it -- also
/// `transaction_timestamp()`, `CURRENT_TIMESTAMP` and the `'now'` literal,
/// so two reads in one transaction agree. Before the executor installed a
/// clock, the wall clock.
pub fn now_value() -> Bson {
    let micros = CLOCKS
        .with(|c| c.get())
        .map_or_else(wall_micros, |(t, _)| t);
    crate::timestamptz_value_from_micros(micros)
}

/// `statement_timestamp()`: the statement's start.
fn statement_value() -> Bson {
    let micros = CLOCKS
        .with(|c| c.get())
        .map_or_else(wall_micros, |(_, s)| s);
    crate::timestamptz_value_from_micros(micros)
}

/// `clock_timestamp()`: the wall clock, which moves within a statement.
fn clock_value() -> Bson {
    crate::timestamptz_value_from_micros(wall_micros())
}

pub(crate) fn text(v: &Bson) -> String {
    match v {
        Bson::String(s) => s.clone(),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Double(d) => d.to_string(),
        Bson::Decimal128(d) => crate::plain_numeric_text(&d.to_string()),
        v if crate::is_wide_numeric(v) => crate::numeric_text(v).unwrap_or_default(),
        // A boolean's text form is `t` / `f`: `concat(true)` is `t`
        // (measured), never `true`.
        Bson::Boolean(b) => (if *b { "t" } else { "f" }).to_string(),
        v if crate::vector::is_vector(v) => crate::vector::value_text(v),
        // A record prints as its output function does: `concat(t)` over a
        // row is `("ab ",1)` (15.19).
        other if crate::record_value_text(other).is_some() => {
            crate::record_value_text(other).unwrap_or_default()
        }
        other => format!("{other:?}"),
    }
}

fn as_f64(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(i) => Some(f64::from(*i)),
        Bson::Int64(i) => Some(*i as f64),
        Bson::Double(d) => Some(*d),
        Bson::Decimal128(d) => d.to_string().parse().ok(),
        v if crate::is_wide_numeric(v) => crate::numeric_text(v).and_then(|t| t.parse().ok()),
        _ => None,
    }
}

fn as_i64(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        Bson::Double(d) => Some(*d as i64),
        Bson::Decimal128(d) => d.to_string().parse::<f64>().ok().map(|f| f as i64),
        _ => None,
    }
}

fn wrong_args(name: &str) -> Error {
    Error::Parse(format!(
        "function {name} does not exist with that argument list"
    ))
}

/// A one-based, clamped slice of a string by CHARACTERS, which is how
/// PostgreSQL's `substring` counts: a start before 1 does not shift the text,
/// it consumes part of the requested length.
fn substring(s: &str, start: i64, len: Option<i64>) -> String {
    let chars: Vec<char> = s.chars().collect();
    let end = match len {
        Some(l) => start.saturating_add(l),
        None => i64::MAX,
    };
    chars
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            let pos = *i as i64 + 1;
            pos >= start && (len.is_none() || pos < end)
        })
        .map(|(_, c)| *c)
        .collect()
}

/// `substring(s FROM pattern [FOR escape])`.
///
/// Without an escape the pattern is a POSIX regex and the answer is the first
/// CAPTURE GROUP when there is one, the whole match otherwise -- so
/// A PostgreSQL regular expression's POSIX character classes as the server's
/// `C.UTF-8` ctype reads them. The regex crate's `[[:alpha:]]` is ASCII-only,
/// where PostgreSQL under a UTF-8 locale counts `é` as a letter; `[:digit:]`
/// stays ASCII, as PostgreSQL's does (measured on 14 under `C.UTF-8`).
pub fn pg_regex_source(pattern: &str) -> String {
    pg_regex_source_nl(pattern, false)
}

/// [`pg_regex_source`], with every negated bracket missing the newline
/// when `nlstop` (`REG_NLSTOP`: `select E'a\nb' ~ '(?n)a[^x]b'` is `f` on
/// 15.20, where `\D` and `\W` still match it).
pub fn pg_regex_source_nl(pattern: &str, nlstop: bool) -> String {
    const WORD: &str = r"\p{Alphabetic}\p{M}\p{Nd}\p{Pc}\p{Join_Control}";
    // A word boundary as `regcomp` builds one: a word character, or none
    // (the string's end included), behind and ahead. Spelled out for the
    // same reason as the class escapes below: `secantus-core` reads `\b`
    // as mongod does, over ASCII word characters.
    let boundary = |behind: bool, ahead: bool| {
        let side = |word: bool| if word { '=' } else { '!' };
        format!("(?<{}[{WORD}])(?{}[{WORD}])", side(behind), side(ahead))
    };
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len());
    let mut in_bracket = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // `[[:<:]]` and `[[:>:]]`, the older spellings of `\m` and `\M`.
        if !in_bracket && c == '[' {
            let word = match chars.get(i..i + 7) {
                Some(['[', '[', ':', '<', ':', ']', ']']) => Some(boundary(false, true)),
                Some(['[', '[', ':', '>', ':', ']', ']']) => Some(boundary(true, false)),
                _ => None,
            };
            if let Some(word) = word {
                out.push_str(&word);
                i += 7;
                continue;
            }
        }
        if c == '\\' {
            // The class escapes are spelled out as the `regex` crate's own
            // Unicode definitions. A pattern lowered to a MongoDB `$regex`
            // filter is compiled by `secantus-core`, which reads `\w`, `\d`
            // and `\s` as mongod's ASCII classes; spelled out, they mean the
            // same on every path here.
            let spelled = match chars.get(i + 1) {
                Some('w') if in_bracket => Some(WORD.to_string()),
                Some('w') => Some(format!("[{WORD}]")),
                Some('W') => Some(format!("[^{WORD}]")),
                Some('d') => Some(r"\p{Nd}".to_string()),
                Some('D') => Some(r"\P{Nd}".to_string()),
                Some('s') => Some(r"\p{White_Space}".to_string()),
                Some('S') => Some(r"\P{White_Space}".to_string()),
                Some('m') if !in_bracket => Some(boundary(false, true)),
                Some('M') if !in_bracket => Some(boundary(true, false)),
                Some('y') if !in_bracket => Some(format!(
                    "(?:{}|{})",
                    boundary(false, true),
                    boundary(true, false)
                )),
                Some('Y') if !in_bracket => Some(format!(
                    "(?:{}|{})",
                    boundary(true, true),
                    boundary(false, false)
                )),
                _ => None,
            };
            if let Some(spelled) = spelled {
                out.push_str(&spelled);
                i += 2;
                continue;
            }
            out.push(c);
            if let Some(n) = chars.get(i + 1) {
                out.push(*n);
            }
            i += 2;
            continue;
        }
        if in_bracket && c == '[' && chars.get(i + 1) == Some(&':') {
            let rest: String = chars[i + 2..].iter().collect();
            if let Some(end) = rest.find(":]") {
                let class = &rest[..end];
                let mapped = match class {
                    "alpha" => Some("\\p{Alphabetic}"),
                    "upper" => Some("\\p{Uppercase}"),
                    "lower" => Some("\\p{Lowercase}"),
                    "alnum" => Some("\\p{Alphabetic}0-9"),
                    _ => None,
                };
                if let Some(m) = mapped {
                    out.push_str(m);
                    i += 2 + class.chars().count() + 2;
                    continue;
                }
            }
        }
        if !in_bracket && c == '[' {
            in_bracket = true;
            out.push(c);
            i += 1;
            // A leading `^` and a leading `]` belong to the bracket.
            let negated = chars.get(i) == Some(&'^');
            if negated {
                out.push('^');
                i += 1;
            }
            if chars.get(i) == Some(&']') {
                out.push(']');
                i += 1;
            }
            if negated && nlstop {
                out.push_str("\\n");
            }
            continue;
        }
        if in_bracket && c == ']' {
            in_bracket = false;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// PostgreSQL 15's `regexp_count` / `regexp_instr` / `regexp_substr` /
/// `regexp_like`, over CHARACTER positions (1-based, as PostgreSQL counts).
/// Measured against PostgreSQL 15.19: an empty match counts at every
/// position, `g` is refused, and out-of-range parameters are 22023.
fn regexp_function(name: &str, args: &[Bson]) -> Result<Bson> {
    let text = |i: usize| -> Option<String> {
        args.get(i).map(|v| match v {
            Bson::String(s) => s.clone(),
            other => crate::value_text(other),
        })
    };
    let int = |i: usize, param: &str, default: i64, min: i64| -> Result<i64> {
        let Some(v) = args.get(i) else {
            return Ok(default);
        };
        let n = match v {
            Bson::Int32(n) => i64::from(*n),
            Bson::Int64(n) => *n,
            Bson::String(s) => s.trim().parse().map_err(|_| {
                Error::InvalidText(format!("invalid input syntax for type integer: \"{s}\""))
            })?,
            other => crate::value_text(other).parse().unwrap_or(default),
        };
        if n < min {
            return Err(Error::Sqlstate(
                "22023",
                format!("invalid value for parameter \"{param}\": {n}"),
            ));
        }
        Ok(n)
    };
    let (subject, pattern) = (text(0).unwrap_or_default(), text(1).unwrap_or_default());
    // Where each function keeps its flags.
    let flags_at = match name {
        "regexp_count" => 3,
        "regexp_like" => 2,
        "regexp_instr" => 5,
        _ => 4,
    };
    let flags = text(flags_at).unwrap_or_default();
    // The numbers are checked first, then the options, then the regex
    // compiled (measured on 15.20: `regexp_count('a', '(', 0)` is the
    // start's 22023).
    crate::builtins_regex::check_regex_numbers(name, args)?;
    if flags.contains('g') {
        return Err(Error::Sqlstate(
            "22023",
            format!("{name}() does not support the \"global\" option"),
        ));
    }
    crate::regcomp::check(&pattern, crate::regcomp::options_cflags(&flags))?;
    let source = crate::regex_flavour::compile_source(
        &pattern,
        crate::regex_flavour::ReFlags::options(&flags),
    );
    let re = crate::pg_regex::PgRegex::new(&source)
        .map_err(|e| Error::InvalidRegex(format!("invalid regular expression: {e}")))?;
    if name == "regexp_like" {
        return Ok(Bson::Boolean(re.is_match(&subject)?));
    }
    let start = if name == "regexp_like" {
        1
    } else {
        int(2, "start", 1, 1)?
    };
    // The byte offset of character `start`; past the end, no match.
    let chars: Vec<(usize, char)> = subject.char_indices().collect();
    let char_at = |byte: usize| {
        chars
            .iter()
            .position(|(b, _)| *b >= byte)
            .unwrap_or(chars.len())
    };
    let from = match chars.get(start as usize - 1) {
        Some((b, _)) => *b,
        None if start as usize - 1 == chars.len() => subject.len(),
        None => {
            return Ok(match name {
                "regexp_substr" => Bson::Null,
                _ => Bson::Int32(0),
            })
        }
    };
    if name == "regexp_count" {
        let n = re.captures_all(&subject[from..])?.len();
        return Ok(Bson::Int32(i32::try_from(n).unwrap_or(i32::MAX)));
    }
    let nth = int(3, "n", 1, 1)?;
    let (endoption, subexpr) = if name == "regexp_instr" {
        let e = int(4, "endoption", 0, 0)?;
        if e > 1 {
            return Err(Error::Sqlstate(
                "22023",
                format!("invalid value for parameter \"endoption\": {e}"),
            ));
        }
        (e, int(6, "subexpr", 0, 0)?)
    } else {
        (0, int(5, "subexpr", 0, 0)?)
    };
    let hit = re
        .captures_all(&subject[from..])?
        .into_iter()
        .nth(nth as usize - 1);
    let group = hit
        .as_ref()
        .and_then(|c| c.get(subexpr as usize).copied().flatten());
    Ok(match (name, group) {
        ("regexp_substr", Some((a, b))) => Bson::String(subject[from..][a..b].to_string()),
        ("regexp_substr", None) => Bson::Null,
        (_, Some((start, end))) => {
            let byte = from + if endoption == 1 { end } else { start };
            Bson::Int32(char_at(byte) as i32 + 1)
        }
        (_, None) => Bson::Int32(0),
    })
}

/// `substring('abc' from '(b)')` and `substring('abc' from 'b')` both give
/// `b`, by different routes. No match is NULL, not the empty string.
///
/// With an escape it is the SQL-standard form: `%` and `_` are the LIKE
/// wildcards and the escape character doubled around `"` marks the part to
/// return, so `substring('abcde' from '%#"c#"%' for '#')` is `c`.
fn substring_pattern(subject: &str, pattern: &str, escape: Option<String>) -> Result<Bson> {
    let source = match escape.as_deref() {
        None => pattern.to_string(),
        // `substring(s similar p escape e)` is `textregexsubstr` over
        // `similar_escape(p, e)`: an empty escape is none, a longer one 22025.
        Some(esc) => similar_escape(pattern, Some(esc))?,
    };
    crate::regcomp::check(&source, crate::regcomp::ADVANCED)?;
    let re = crate::pg_regex::PgRegex::new(&crate::regex_flavour::compile_source(
        &source,
        crate::regex_flavour::ReFlags::operator(false),
    ))
    .map_err(|e| Error::InvalidText(format!("invalid regular expression: {e}")))?;
    let Some(caps) = re.captures(subject)? else {
        return Ok(Bson::Null);
    };
    let found = crate::pg_regex::group_text(subject, &caps, usize::from(caps.len() > 1));
    Ok(match found {
        Some(m) => Bson::String(m.to_string()),
        None => Bson::Null,
    })
}

/// `quote_literal(x)` -- the text as a SQL string literal.
///
/// A backslash forces the `E'...'` form, in which backslashes are doubled;
/// otherwise a plain `'...'` with every quote doubled. Measured on PostgreSQL
/// 14.13: `quote_literal('a\b')` is `E'a\\b'` and `quote_literal("it's")`
/// is `'it''s'`.
fn quote_literal_text(v: &str) -> String {
    if v.contains('\\') {
        format!("E'{}'", v.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", v.replace('\'', "''"))
    }
}

/// `unistr(text)` -- decode PostgreSQL's Unicode escapes.
///
/// Four spellings, and the HINT PostgreSQL prints for a bad one names all of
/// them: `\XXXX`, `\+XXXXXX`, `\uXXXX`, `\UXXXXXXXX`. A doubled backslash is
/// a literal backslash. Anything else is `42601 invalid Unicode escape`.
fn unistr(input: &str) -> Result<String> {
    let bad = || Error::Parse("invalid Unicode escape".to_string());
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let next = *chars.get(i + 1).ok_or_else(bad)?;
        let (digits, skip) = match next {
            '\\' => {
                out.push('\\');
                i += 2;
                continue;
            }
            '+' => (6, 2),
            'u' => (4, 2),
            'U' => (8, 2),
            c if c.is_ascii_hexdigit() => (4, 1),
            _ => return Err(bad()),
        };
        let start = i + skip;
        let end = start + digits;
        if end > chars.len() {
            return Err(bad());
        }
        let hex: String = chars[start..end].iter().collect();
        let code = u32::from_str_radix(&hex, 16).map_err(|_| bad())?;
        out.push(char::from_u32(code).ok_or_else(bad)?);
        i = end;
    }
    Ok(out)
}

/// Evaluate a scalar built-in. `None` means "not one of ours".
pub fn call(name: &str, args: &[Bson]) -> Option<Result<Bson>> {
    if !is_scalar(name) {
        return None;
    }
    Some(eval(name, args))
}

/// The `VARIADIC "any"` built-in a `\u{1f}variadic_<name>` call stands for
/// (`func_cast::spread_variadic`): `VARIADIC x` over a value that is not an
/// `ARRAY[...]` constructor, spread when it runs.
fn variadic_base(name: &str) -> Option<&str> {
    name.strip_prefix("\u{1f}variadic_")
        .filter(|b| matches!(*b, "concat" | "concat_ws" | "format"))
}

/// The array's elements, flattened, as the call's last arguments. A NULL
/// array is a NULL result, except for `format`, which then has no
/// arguments beyond its format (PostgreSQL 15.19: `too few arguments`).
fn eval_variadic(base: &str, args: &[Bson]) -> Result<Bson> {
    fn flat(v: &Bson, out: &mut Vec<Bson>) {
        match v {
            Bson::Array(items) => items.iter().for_each(|i| flat(i, out)),
            other => out.push(other.clone()),
        }
    }
    let Some((last, fixed)) = args.split_last() else {
        return eval(base, args);
    };
    let mut spread = fixed.to_vec();
    match crate::arrays::strip(last) {
        v @ Bson::Array(_) => flat(&v, &mut spread),
        Bson::Null if base == "format" => {}
        Bson::Null => return Ok(Bson::Null),
        other => spread.push(other),
    }
    eval(base, &spread)
}

fn eval(name: &str, args: &[Bson]) -> Result<Bson> {
    if let Some(base) = variadic_base(name) {
        return eval_variadic(base, args);
    }
    // Most scalar built-ins are NULL-propagating: given a NULL argument the
    // answer is NULL, not an error. Four are not, and all four IGNORE a NULL
    // argument instead: `concat` and `concat_ws` skip them, and `greatest` /
    // `least` pick the extreme of what remains, so `greatest(1, NULL)` is 1.
    // `format_type(oid, NULL)` is NOT null-propagating in its SECOND
    // argument: a NULL typmod means "no modifier", and PostgreSQL answers
    // `integer` rather than NULL.
    if name == "format_type" {
        return format_type_call(args);
    }
    // A hash partition's condition: NULL keys are part of the hash.
    if name == "secantus_hash_partition" {
        return crate::hashpart::satisfies(args);
    }
    // The array built-ins each decide what a NULL argument means -- see
    // `arrays`' header -- so they are routed BEFORE the blanket guard below.
    if crate::arrays::is_array_function(name) {
        return crate::arrays::call(name, args);
    }
    // Every other built-in sees an array's elements, not its lower bounds.
    if args.iter().any(crate::arrays::is_bounded) {
        let plain: Vec<Bson> = args.iter().map(crate::arrays::strip).collect();
        // `greatest` / `least` answer one of their ARGUMENTS, bounds and all:
        // compared by their elements, returned as given.
        if matches!(name, "greatest" | "least") {
            return eval(name, &plain).map(|out| {
                plain
                    .iter()
                    .position(|p| *p == out)
                    .map_or(out, |i| args[i].clone())
            });
        }
        return eval(name, &plain);
    }
    if let Some(out) = crate::fts::call(name, args) {
        return out;
    }
    if let Some(out) = crate::validators::call(name, args) {
        return out;
    }
    if let Some(out) = crate::xml::call(name, args) {
        return out;
    }
    if let Some(out) = crate::jsonops::call(name, args) {
        return out;
    }
    if let Some(out) = crate::mathfn::call(name, args) {
        return out;
    }
    if let Some(out) = crate::snapshots::call(name, args) {
        return out;
    }
    if crate::trgm::is_function(name) {
        return crate::trgm::call(name, args);
    }
    if let Some(out) = crate::pgcrypto::call(name, args) {
        return out;
    }
    if let Some(out) = crate::vector::call(name, args) {
        return out;
    }
    if let Some(out) = crate::geom::call(name, args) {
        return out;
    }
    if crate::jsonpath::is_function(name) {
        return crate::jsonpath_call(name, args);
    }
    // A sort by a column of no collation fails as the sort starts, before
    // any value is compared (`varstr_sortsupport`'s `check_collation_set`):
    // a NULL key fails too (RP-803).
    if name == "__coll_key"
        && matches!(args.first(), Some(Bson::String(c)) if c == crate::collation::INDETERMINATE)
    {
        return Err(crate::collation::indeterminate());
    }
    if !matches!(
        name,
        "concat" | "concat_ws" | "greatest" | "least" | "format" | "quote_nullable"
    ) && args.iter().any(|a| a == &Bson::Null)
    {
        return Ok(Bson::Null);
    }
    let arg = |i: usize| args.get(i).cloned().unwrap_or(Bson::Null);
    let s = |i: usize| text(&arg(i));
    let need = |n: usize| -> Result<()> {
        if args.len() == n {
            Ok(())
        } else {
            Err(wrong_args(name))
        }
    };

    match name {
        "now" | "transaction_timestamp" => {
            need(0)?;
            Ok(now_value())
        }
        "__net_op" => {
            need(3)?;
            match (arg(1), arg(2)) {
                (Bson::Null, _) | (_, Bson::Null) => Ok(Bson::Null),
                (l, r) => crate::net::containment(&s(0), &text(&l), &text(&r))
                    .unwrap_or_else(|| Err(Error::Internal("not a network operator".into())))
                    .map(Bson::Boolean),
            }
        }
        "__net_arith" => {
            // (op, left or NULL for the prefix `~`, right)
            need(3)?;
            let left = if s(0) == "~" { None } else { Some(arg(1)) };
            crate::net::arith(&s(0), left.as_ref(), &arg(2))
        }
        "__coll_key" => {
            need(2)?;
            crate::collation::sort_key(&s(0), &s(1)).map(Bson::String)
        }
        "__coll_cmp" => {
            need(2)?;
            crate::collation::comparator_key(&s(0), &s(1))
        }
        "__coll_compare" => {
            need(3)?;
            let ord = crate::collation::compare_values(&s(0), &arg(1), &arg(2))?;
            Ok(Bson::Int32(ord as i32))
        }
        "__coll_extreme" => {
            need(3)?;
            let Bson::Array(items) = arg(2) else {
                return Err(Error::Internal("__coll_extreme arguments".into()));
            };
            crate::collation::extreme(&s(0), s(1) == "max", &items)
        }
        "__coll_keyv" => {
            need(2)?;
            crate::collation::sort_key_with_value(&s(0), &s(1)).map(Bson::String)
        }
        "__coll_hash" | "__coll_hash_extended" => {
            // (collation, hash function, its arguments): the function run
            // under that input collation.
            if args.len() < 3 {
                return Err(Error::Internal("__coll_hash arguments".into()));
            }
            let rest: Vec<Bson> = (2..args.len()).map(arg).collect();
            crate::hashfn::call_collated(&s(1), &rest, "", Some(&s(0)))
                .unwrap_or_else(|| Err(Error::Internal(format!("__coll_hash({})", s(1)))))
        }
        "__coll_keys" => {
            // (collation, array): each element's key, a NULL kept NULL.
            need(2)?;
            match arg(1) {
                v @ Bson::Array(_) => crate::collation::keyed(&s(0), &v),
                other => Ok(other),
            }
        }
        "__regex_quote" => {
            // citext's pattern quoting: every character but [a-zA-Z_0-9]
            // backslashed, so the text matches itself as a regex.
            need(1)?;
            if arg(0) == Bson::Null {
                return Ok(Bson::Null);
            }
            let mut out = String::new();
            for c in s(0).chars() {
                if !(c.is_ascii_alphanumeric() || c == '_') {
                    out.push('\\');
                }
                out.push(c);
            }
            Ok(Bson::String(out))
        }
        "__coll_value" => {
            need(1)?;
            Ok(Bson::String(crate::collation::key_value(&s(0))))
        }
        "__net_diff" => {
            need(2)?;
            crate::net::diff(&arg(0), &arg(1))
        }
        // `__alias_check` is evaluated by `const_value`, which can type its
        // arguments; here (no types) it is the expression it wraps.
        "__alias_check" => {
            need(2)?;
            Ok(arg(1))
        }
        // `__typmod_coerce(value, type, typmod)`: a modifier applied as a
        // column assignment applies it (`typmod_cast`).
        "__typmod_coerce" => {
            need(3)?;
            if arg(0) == Bson::Null || arg(2) == Bson::Null {
                return Ok(Bson::Null);
            }
            let typmod = as_i64(&arg(2))
                .and_then(|t| i32::try_from(t).ok())
                .ok_or_else(|| wrong_args(name))?;
            // `AdjustIntervalForTypmod`: a field mask the grammar cannot
            // write is refused.
            if s(1) == "interval"
                && typmod >= 0
                && !crate::typmod_cast::INTERVAL_RANGES
                    .iter()
                    .any(|(m, _)| *m == typmod >> 16)
            {
                return Err(Error::Sqlstate(
                    "XX000",
                    format!("unrecognized interval typmod: {typmod}"),
                ));
            }
            crate::fit_length(arg(0), &s(1), typmod)
        }
        "__range_sortkey" => {
            need(2)?;
            crate::range_ops::sort_key(&arg(0), &s(1))
        }
        "__vector_sortkey" => {
            need(1)?;
            Ok(crate::vector::data(&arg(0)).map_or(Bson::Null, crate::vector::sort_key))
        }
        "__interval_key" => {
            // `interval_cmp_value`: a month of 30 days, a day of 24 hours,
            // in digits that order as the count does.
            need(1)?;
            Ok(match crate::Interval::from_bson(&arg(0)) {
                Some(iv) => Bson::String(format!(
                    "{:032x}",
                    iv.comparable_micros().cast_unsigned() ^ (1 << 127)
                )),
                None => Bson::Null,
            })
        }
        "__net_sortkey" => {
            need(1)?;
            Ok(match arg(0) {
                Bson::Null => Bson::Null,
                v => crate::net::sort_key(&text(&v)).map_or(Bson::Null, Bson::String),
            })
        }
        "statement_timestamp" => {
            need(0)?;
            Ok(statement_value())
        }
        "clock_timestamp" => {
            need(0)?;
            Ok(clock_value())
        }
        "similar_to_escape" | "similar_escape" => {
            let esc = if args.len() > 1 { Some(s(1)) } else { None };
            similar_escape(&s(0), esc.as_deref()).map(Bson::String)
        }
        "to_char" => {
            need(2)?;
            match crate::formatting::to_char_value(&arg(0), &s(1), false) {
                Some(out) => out.map(Bson::String),
                None => Err(Error::Unsupported("to_char() of this type".into())),
            }
        }
        "to_number" => {
            need(2)?;
            match crate::formatting::to_number(&s(0), &s(1))? {
                Some(text) => crate::cast_value(Bson::String(text), "numeric"),
                None => Ok(Bson::Null),
            }
        }
        // A version-4 UUID: 122 random bits, the version nibble 4 and the
        // RFC 4122 variant bits.
        "gen_random_uuid" | "uuid_generate_v4" => {
            need(0)?;
            let (hi, lo) = (random_u64(), random_u64());
            let hi = (hi & !0xF000) | 0x4000;
            let lo = (lo & !(0b11 << 62)) | (0b10 << 62);
            let text = format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                hi >> 32,
                (hi >> 16) & 0xFFFF,
                hi & 0xFFFF,
                lo >> 48,
                lo & 0xFFFF_FFFF_FFFF
            );
            crate::cast_value(Bson::String(text), "uuid")
        }
        // Uniform in [0, 1), from 53 random bits -- a double's mantissa.
        "random" => {
            need(0)?;
            Ok(Bson::Double(
                (random_u64() >> 11) as f64 / (1u64 << 53) as f64,
            ))
        }
        "st_geomfromgeojson" => {
            need(1)?;
            let g = crate::geometry::from_geojson(&s(0))?;
            Ok(Bson::String(crate::geometry::to_hex(&g)))
        }
        "st_geomfromtext" | "st_geomfromewkt" => {
            let mut g = crate::geometry::from_wkt(&s(0))?;
            if let Some(srid) = args.get(1) {
                let srid = match srid {
                    Bson::Int32(n) => i64::from(*n),
                    Bson::Int64(n) => *n,
                    Bson::Double(n) => *n as i64,
                    _ => 0,
                };
                g.srid = i32::try_from(srid).unwrap_or(0);
            }
            Ok(Bson::String(crate::geometry::to_hex(&g)))
        }
        "st_srid" => {
            need(1)?;
            let g = crate::geometry::from_text(&s(0))?;
            Ok(Bson::Int32(g.srid))
        }
        "st_astext" | "st_asewkt" => {
            need(1)?;
            let g = crate::geometry::from_text(&s(0))?;
            Ok(Bson::String(crate::geometry::to_wkt(
                &g,
                name == "st_asewkt",
            )))
        }
        "hstore" => {
            need(2)?;
            let pairs = match (&args[0], &args[1]) {
                (Bson::Array(keys), Bson::Array(vals)) => {
                    if keys.len() != vals.len() {
                        return Err(Error::DataException("arrays must have same bounds".into()));
                    }
                    keys.iter()
                        .zip(vals)
                        .map(|(k, v)| {
                            (
                                text(k),
                                if *v == Bson::Null {
                                    None
                                } else {
                                    Some(text(v))
                                },
                            )
                        })
                        .collect()
                }
                (Bson::Array(_), _) | (_, Bson::Array(_)) => return Err(wrong_args(name)),
                _ => vec![(s(0), Some(s(1)))],
            };
            Ok(Bson::String(crate::hstore::render(&crate::hstore::unique(
                pairs,
            ))))
        }
        "akeys" | "skeys" => {
            need(1)?;
            let pairs = crate::hstore::parse(&s(0))?;
            Ok(Bson::Array(
                pairs.into_iter().map(|(k, _)| Bson::String(k)).collect(),
            ))
        }
        "avals" | "svals" => {
            need(1)?;
            let pairs = crate::hstore::parse(&s(0))?;
            Ok(Bson::Array(
                pairs
                    .into_iter()
                    .map(|(_, v)| v.map(Bson::String).unwrap_or(Bson::Null))
                    .collect(),
            ))
        }
        "exist" => {
            need(2)?;
            let pairs = crate::hstore::parse(&s(0))?;
            Ok(Bson::Boolean(crate::hstore::has_key(&pairs, &s(1))))
        }
        "defined" => {
            need(2)?;
            let pairs = crate::hstore::parse(&s(0))?;
            Ok(Bson::Boolean(crate::hstore::get(&pairs, &s(1)).is_some()))
        }
        "delete" => {
            need(2)?;
            let mut pairs = crate::hstore::parse(&s(0))?;
            let key = s(1);
            pairs.retain(|(k, _)| *k != key);
            Ok(Bson::String(crate::hstore::render(&pairs)))
        }
        "hstore_to_json" | "hstore_to_jsonb" => {
            need(1)?;
            let pairs = crate::hstore::parse(&s(0))?;
            let obj = crate::json::Json::Object(
                pairs
                    .into_iter()
                    .map(|(k, v)| {
                        (
                            k,
                            v.map(crate::json::Json::Str)
                                .unwrap_or(crate::json::Json::Null),
                        )
                    })
                    .collect(),
            );
            Ok(Bson::String(if name == "hstore_to_json" {
                crate::json::render_json(&obj)
            } else {
                crate::json::render_jsonb(&obj)
            }))
        }
        // Unicode-aware, as a UTF-8-locale PostgreSQL maps case -- but the
        // SIMPLE mapping (towupper / towlower, one character to one), never
        // the full one: `upper('ß')` is `ß`, not `SS`. `İ` lowers to `i`, as
        // glibc has it. (This box's reference runs lc_ctype=C, which maps no
        // non-ASCII letter at all; tasks/backlog-rust-postgres.md records why that is not
        // matched.)
        "upper" => {
            need(1)?;
            Ok(Bson::String(s(0).chars().map(simple_upper).collect()))
        }
        "lower" => {
            need(1)?;
            Ok(Bson::String(s(0).chars().map(simple_lower).collect()))
        }
        "initcap" => {
            need(1)?;
            let mut out = String::new();
            let mut fresh = true;
            for c in s(0).chars() {
                if c.is_alphanumeric() {
                    if fresh {
                        out.push(simple_upper(c));
                    } else {
                        out.push(simple_lower(c));
                    }
                    fresh = false;
                } else {
                    out.push(c);
                    fresh = true;
                }
            }
            Ok(Bson::String(out))
        }
        // `length` counts CHARACTERS; `octet_length` counts bytes. They differ
        // the moment the text is not ASCII.
        "length" | "char_length" | "character_length" => {
            need(1)?;
            // `length(bytea)` is a BYTE count, not a character count.
            if let Bson::Binary(b) = &arg(0) {
                return Ok(Bson::Int32(b.bytes.len() as i32));
            }
            Ok(Bson::Int32(s(0).chars().count() as i32))
        }
        "octet_length" => {
            need(1)?;
            if let Bson::Binary(b) = &arg(0) {
                return Ok(Bson::Int32(b.bytes.len() as i32));
            }
            // The text's bytes in the server encoding (RP-064).
            Ok(Bson::Int32(
                crate::server_encoding::bytes(&s(0)).len() as i32
            ))
        }
        "bit_length" => {
            need(1)?;
            if let Bson::Binary(b) = &arg(0) {
                return Ok(Bson::Int32((b.bytes.len() * 8) as i32));
            }
            Ok(Bson::Int32(
                (crate::server_encoding::bytes(&s(0)).len() * 8) as i32,
            ))
        }
        "get_byte" => {
            need(2)?;
            let bytes = crate::bytea::parse(&arg(0))?;
            let n = as_i64(&arg(1)).ok_or_else(|| wrong_args(name))?;
            crate::bytea::get_byte(&bytes, n).map(Bson::Int32)
        }
        "set_byte" => {
            need(3)?;
            let bytes = crate::bytea::parse(&arg(0))?;
            let n = as_i64(&arg(1)).ok_or_else(|| wrong_args(name))?;
            let v = as_i64(&arg(2)).ok_or_else(|| wrong_args(name))?;
            crate::bytea::set_byte(&bytes, n, v).map(crate::bytea::to_binary)
        }
        "encode" => {
            need(2)?;
            let bytes = crate::bytea::parse(&arg(0))?;
            crate::bytea::encode(&bytes, &s(1)).map(Bson::String)
        }
        "decode" => {
            need(2)?;
            crate::bytea::decode(&s(0), &s(1)).map(crate::bytea::to_binary)
        }
        "btrim" | "trim" | "ltrim" | "rtrim" => {
            if args.is_empty() || args.len() > 2 {
                return Err(wrong_args(name));
            }
            let subject = s(0);
            let set: Vec<char> = if args.len() == 2 {
                s(1).chars().collect()
            } else {
                vec![' ']
            };
            let trimmed = match name {
                "ltrim" => subject.trim_start_matches(|c| set.contains(&c)).to_string(),
                "rtrim" => subject.trim_end_matches(|c| set.contains(&c)).to_string(),
                _ => subject.trim_matches(|c| set.contains(&c)).to_string(),
            };
            Ok(Bson::String(trimmed))
        }
        "substr" | "substring" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(wrong_args(name));
            }
            // `substring(s FROM pattern)` is a different function sharing the
            // name: a STRING second argument is a POSIX pattern, not an offset,
            // and answers the first capture group when the pattern has one and
            // the whole match otherwise. With a third string argument it is
            // the SQL-standard form, whose `%` / `_` and `#"..."#` delimiters
            // mark the part to return.
            //
            // Told apart by the ARGUMENT's type, as PostgreSQL's own overload
            // resolution does. Reading the second argument as an integer
            // regardless answered `42601 function substring does not exist
            // with that argument list` for every regex use.
            if matches!(arg(1), Bson::String(_)) {
                return substring_pattern(&s(0), &s(1), args.get(2).map(text));
            }
            let start = as_i64(&arg(1)).ok_or_else(|| wrong_args(name))?;
            let len = if args.len() == 3 {
                let l = as_i64(&arg(2)).ok_or_else(|| wrong_args(name))?;
                if l < 0 {
                    return Err(Error::SubstringError(
                        "negative substring length not allowed".into(),
                    ));
                }
                Some(l)
            } else {
                None
            };
            Ok(Bson::String(substring(&s(0), start, len)))
        }
        "replace" => {
            need(3)?;
            Ok(Bson::String(s(0).replace(&s(1), &s(2))))
        }
        "repeat" => {
            need(2)?;
            let n = as_i64(&arg(1)).unwrap_or(0).max(0) as usize;
            let subject = s(0);
            crate::cancel::text_of(subject.len().saturating_mul(n))?;
            Ok(Bson::String(subject.repeat(n)))
        }
        "reverse" => {
            need(1)?;
            Ok(Bson::String(s(0).chars().rev().collect()))
        }
        "left" | "right" => {
            need(2)?;
            let chars: Vec<char> = s(0).chars().collect();
            let n = as_i64(&arg(1)).unwrap_or(0);
            // A negative count means "all but this many from the other end".
            let take = if n >= 0 {
                (n as usize).min(chars.len())
            } else {
                chars.len().saturating_sub(n.unsigned_abs() as usize)
            };
            let out: String = if name == "left" {
                chars.iter().take(take).collect()
            } else {
                chars.iter().skip(chars.len() - take).collect()
            };
            Ok(Bson::String(out))
        }
        // 1-based, and 0 when absent.
        "strpos" | "position" => {
            need(2)?;
            let (haystack, needle) = (s(0), s(1));
            Ok(Bson::Int32(match haystack.find(&needle) {
                Some(byte_idx) => haystack[..byte_idx].chars().count() as i32 + 1,
                None => 0,
            }))
        }
        "concat" => Ok(Bson::String(
            args.iter()
                .filter(|a| *a != &Bson::Null)
                .map(text)
                .collect::<Vec<_>>()
                .join(""),
        )),
        "concat_ws" => {
            if args.is_empty() {
                return Err(wrong_args(name));
            }
            let sep = s(0);
            Ok(Bson::String(
                args[1..]
                    .iter()
                    .filter(|a| *a != &Bson::Null)
                    .map(text)
                    .collect::<Vec<_>>()
                    .join(&sep),
            ))
        }
        "sha224" | "sha256" | "sha384" | "sha512" => {
            use sha2::Digest;
            let bytes = match &args[0] {
                Bson::Binary(b) => b.bytes.clone(),
                other => text(other).into_bytes(),
            };
            let digest: Vec<u8> = match name {
                "sha224" => sha2::Sha224::digest(&bytes).to_vec(),
                "sha256" => sha2::Sha256::digest(&bytes).to_vec(),
                "sha384" => sha2::Sha384::digest(&bytes).to_vec(),
                _ => sha2::Sha512::digest(&bytes).to_vec(),
            };
            Ok(Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: digest,
            }))
        }
        "md5" => {
            need(1)?;
            Ok(Bson::String(md5_hex(&crate::server_encoding::bytes(&s(0)))))
        }
        "quote_ident" => {
            need(1)?;
            Ok(Bson::String(quote_identifier(&s(0))))
        }
        "format" => {
            if args.is_empty() {
                return Err(wrong_args(name));
            }
            // A NULL format string is a NULL answer; NULL ARGUMENTS are
            // formatted (`%s` as empty, `%L` as the bare word NULL).
            if arg(0) == Bson::Null {
                return Ok(Bson::Null);
            }
            pg_format(&s(0), &args[1..]).map(Bson::String)
        }
        "chr" => {
            need(1)?;
            let n = as_i64(&arg(0)).ok_or_else(|| wrong_args(name))?;
            let too_large = || {
                Error::Sqlstate(
                    "54000",
                    format!("requested character too large for encoding: {n}"),
                )
            };
            // `pg_chr` outside UTF8: the argument is a byte of the server
            // encoding, past 127 only in a single-byte one (RP-064).
            let enc = crate::server_encoding::server_encoding();
            if enc != "UTF8" && enc != "SQL_ASCII" {
                if n == 0 {
                    return Err(Error::Sqlstate(
                        "54000",
                        "null character not permitted".into(),
                    ));
                }
                let byte = u8::try_from(n).map_err(|_| too_large())?;
                if crate::server_encoding::multi_byte() && byte > 127 {
                    return Err(too_large());
                }
                let c = crate::server_encoding::char_of_byte(byte).ok_or_else(too_large)?;
                return Ok(Bson::String(c.to_string()));
            }
            let c = u32::try_from(n)
                .ok()
                .filter(|n| *n != 0)
                .and_then(char::from_u32)
                .ok_or_else(|| {
                    Error::InvalidText(format!("requested character too large for encoding: {n}"))
                })?;
            Ok(Bson::String(c.to_string()))
        }
        // `"char"(x)` is a FUNCTION call on PostgreSQL: `char(integer)`
        // (`i4tochar`) or `char(text)` (`text_char`), chosen by the usual
        // overload rules, so an int2 promotes to int4 where the CAST
        // `x::int2::"char"` has no path (42846), and an int8 resolves to
        // neither (42883). Only those two overloads reach here.
        "char" => {
            need(1)?;
            match arg(0) {
                Bson::Int32(i) => crate::char_from_int(i64::from(i)),
                Bson::Int64(i) => crate::char_from_int(i),
                other => Ok(Bson::String(crate::char_out(crate::char_in(
                    &crate::value_text(&other),
                )))),
            }
        }
        "ascii" => {
            need(1)?;
            // Outside UTF8, the first byte in the server encoding (RP-064).
            let enc = crate::server_encoding::server_encoding();
            if enc != "UTF8" && enc != "SQL_ASCII" {
                let text = s(0);
                let first = crate::server_encoding::bytes(&text)
                    .first()
                    .copied()
                    .unwrap_or(0);
                if crate::server_encoding::multi_byte() && first > 127 {
                    return Err(Error::Sqlstate(
                        "54000",
                        "requested character too large".into(),
                    ));
                }
                return Ok(Bson::Int32(i32::from(first)));
            }
            Ok(Bson::Int32(s(0).chars().next().map_or(0, |c| c as i32)))
        }
        // `split_part(s, sep, n)` -- a NEGATIVE `n` counts from the END
        // (`split_part('a,b,c', ',', -1)` is `c`), and only ZERO is an error.
        // Refusing every non-positive field rejected a form PostgreSQL has
        // supported since 14, and the message named the wrong rule: it says
        // "must not be zero", not "must be greater than zero".
        //
        // An EMPTY separator is not a split at all: the whole string is field
        // one. Rust's `split("")` yields empty edge pieces instead.
        "split_part" => {
            need(3)?;
            let n = as_i64(&arg(2)).unwrap_or(0);
            if n == 0 {
                return Err(Error::InvalidParameter(
                    "field position must not be zero".into(),
                ));
            }
            let subject = s(0);
            let sep = s(1);
            let parts: Vec<&str> = if sep.is_empty() {
                vec![subject.as_str()]
            } else {
                subject.split(&sep as &str).collect()
            };
            let idx = if n > 0 {
                (n - 1) as usize
            } else {
                match parts.len().checked_sub((-n) as usize) {
                    Some(i) => i,
                    None => return Ok(Bson::String(String::new())),
                }
            };
            Ok(Bson::String(
                parts.get(idx).copied().unwrap_or("").to_string(),
            ))
        }
        "starts_with" => {
            need(2)?;
            Ok(Bson::Boolean(s(0).starts_with(&s(1))))
        }
        // `lpad` / `rpad` count CHARACTERS, not bytes, and TRUNCATE when the
        // target is shorter than the input: `lpad('abcdef', 3)` is `abc`. A
        // target of 0 or less is the empty string, and an EMPTY fill cannot
        // pad, so the input comes back unchanged.
        "lpad" | "rpad" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(wrong_args(name));
            }
            let subject: Vec<char> = s(0).chars().collect();
            let width = as_i64(&arg(1)).ok_or_else(|| wrong_args(name))?;
            if width <= 0 {
                return Ok(Bson::String(String::new()));
            }
            let width = width as usize;
            if subject.len() >= width {
                return Ok(Bson::String(subject[..width].iter().collect()));
            }
            let fill: Vec<char> = if args.len() == 3 {
                s(2).chars().collect()
            } else {
                vec![' ']
            };
            if fill.is_empty() {
                return Ok(Bson::String(subject.iter().collect()));
            }
            // Each character may take the encoding's longest.
            let longest = crate::server_encoding::max_length();
            crate::cancel::text_of(width.saturating_mul(longest))?;
            let pad: String = fill.iter().cycle().take(width - subject.len()).collect();
            let body: String = subject.iter().collect();
            Ok(Bson::String(if name == "lpad" {
                format!("{pad}{body}")
            } else {
                format!("{body}{pad}")
            }))
        }
        // The server encoding is UTF8.
        "getdatabaseencoding" => Ok(Bson::String("UTF8".into())),
        "pg_encoding_to_char" => {
            need(1)?;
            let id = as_i64(&arg(0)).ok_or_else(|| wrong_args(name))?;
            Ok(Bson::String(
                usize::try_from(id)
                    .ok()
                    .and_then(|i| PG_ENCODINGS.get(i))
                    .map_or("", |n| *n)
                    .to_string(),
            ))
        }
        "pg_char_to_encoding" => {
            need(1)?;
            // Any of PostgreSQL's names for an encoding (`abc` is WIN1258).
            let wanted = crate::builtins_text::encoding_by_name(&crate::value_text(&arg(0)));
            Ok(Bson::Int32(
                wanted
                    .and_then(|w| PG_ENCODINGS.iter().position(|n| *n == w))
                    .map_or(-1, |i| i as i32),
            ))
        }
        // `acldefault` / `makeaclitem` (acl.c): strict, so a NULL is NULL.
        // The most bytes one character takes in encoding `n` (PostgreSQL
        // 15.19's `pg_wchar_table`, measured for 0..41); NULL for an id no
        // encoding has.
        "pg_encoding_max_length" => {
            need(1)?;
            let Some(n) = as_i64(&arg(0)) else {
                return Ok(Bson::Null);
            };
            Ok(match n {
                0 | 8..=34 => Bson::Int32(1),
                35..=38 | 41 => Bson::Int32(2),
                1..=3 | 5 | 40 => Bson::Int32(3),
                4 | 6 | 7 | 39 => Bson::Int32(4),
                _ => Bson::Null,
            })
        }
        "acldefault" | "makeaclitem" if args.contains(&Bson::Null) => Ok(Bson::Null),
        "acldefault" => {
            need(2)?;
            let owner = as_i64(&arg(1)).ok_or_else(|| wrong_args(name))?;
            let items: Vec<Bson> = crate::acl::acldefault(&text(&arg(0)), owner)?
                .into_iter()
                .map(Bson::String)
                .collect();
            // `acldefault` builds its ACL with one dimension even when it is
            // empty (a column's, a type's for nobody): unlike the literal
            // `'{}'`, `aclexplode` reads it as no privileges.
            Ok(if items.is_empty() {
                crate::arrays::one_dimensional_empty()
            } else {
                Bson::Array(items)
            })
        }
        "makeaclitem" => {
            need(4)?;
            let oid = |i: usize| as_i64(&arg(i)).ok_or_else(|| wrong_args(name));
            let grantable = matches!(arg(3), Bson::Boolean(true));
            Ok(Bson::String(crate::acl::makeaclitem(
                oid(0)?,
                oid(1)?,
                &text(&arg(2)),
                grantable,
            )?))
        }
        "cash_words" => {
            need(1)?;
            match crate::money::cents_of(&arg(0)) {
                Some(c) => Ok(Bson::String(crate::money::words(c))),
                None => Err(wrong_args(name)),
            }
        }
        // `to_hex`'s WIDTH follows the argument's TYPE, not its value: an
        // `int4` -1 is `ffffffff` and an `int8` -1 is `ffffffffffffffff`.
        // Formatting from the value alone would collapse the two.
        "to_hex" => {
            need(1)?;
            Ok(Bson::String(match arg(0) {
                Bson::Int32(i) => format!("{:x}", i as u32),
                Bson::Int64(i) => format!("{:x}", i as u64),
                other => match as_i64(&other) {
                    Some(i) => format!("{:x}", i as u64),
                    None => return Err(wrong_args(name)),
                },
            }))
        }
        // `translate(s, from, to)` -- a character at position i in `from`
        // becomes `to[i]`, or is DELETED when `to` is shorter. Only the FIRST
        // occurrence of a character in `from` counts.
        "translate" => {
            need(3)?;
            let from: Vec<char> = s(1).chars().collect();
            let to: Vec<char> = s(2).chars().collect();
            let mut out = String::new();
            for c in s(0).chars() {
                match from.iter().position(|f| *f == c) {
                    Some(i) => {
                        if let Some(r) = to.get(i) {
                            out.push(*r);
                        }
                    }
                    None => out.push(c),
                }
            }
            Ok(Bson::String(out))
        }
        // `overlay(s placing r from p [for n])` -- replace `n` characters at
        // 1-based `p` with `r`; `n` defaults to `r`'s own length. A `p` below
        // 1 is PostgreSQL's own "negative substring length not allowed", the
        // same error the `substring` it is defined in terms of gives.
        "overlay" => {
            if args.len() < 3 || args.len() > 4 {
                return Err(wrong_args(name));
            }
            let subject: Vec<char> = s(0).chars().collect();
            let placing: Vec<char> = s(1).chars().collect();
            let from = as_i64(&arg(2)).ok_or_else(|| wrong_args(name))?;
            if from < 1 {
                return Err(Error::SubstringError(
                    "negative substring length not allowed".into(),
                ));
            }
            let count = match args.len() {
                4 => as_i64(&arg(3)).ok_or_else(|| wrong_args(name))?,
                _ => placing.len() as i64,
            };
            if count < 0 {
                return Err(Error::SubstringError(
                    "negative substring length not allowed".into(),
                ));
            }
            let head_end = ((from - 1) as usize).min(subject.len());
            let tail_start = (((from - 1) + count) as usize).min(subject.len());
            let mut out: String = subject[..head_end].iter().collect();
            out.extend(placing.iter());
            out.extend(subject[tail_start..].iter());
            Ok(Bson::String(out))
        }
        // `quote_literal` is NULL-propagating; `quote_nullable` answers the
        // four-character string `NULL` instead -- which is the whole reason
        // the two exist as a pair, and which `psql` renders identically to a
        // real NULL, so probe it with `IS NULL` rather than by eye.
        "quote_literal" | "quote_nullable" => {
            need(1)?;
            if arg(0) == Bson::Null {
                return Ok(if name == "quote_nullable" {
                    Bson::String("NULL".into())
                } else {
                    Bson::Null
                });
            }
            Ok(Bson::String(quote_literal_text(&s(0))))
        }
        "regexp_split_to_array" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(wrong_args(name));
            }
            let flags = if args.len() == 3 { s(2) } else { String::new() };
            crate::regcomp::check(&s(1), crate::regcomp::options_cflags(&flags))?;
            let re = crate::pg_regex::PgRegex::new(&crate::regex_flavour::compile_source(
                &s(1),
                crate::regex_flavour::ReFlags::options(&flags),
            ))
            .map_err(|e| Error::InvalidRegex(format!("invalid regular expression: {e}")))?;
            let subject = s(0);
            // `setup_regexp_matches` with `ignore_degenerate`: an empty
            // match at the start or the end of the string, or just after
            // the match before it, splits nothing.
            let mut parts: Vec<Bson> = Vec::new();
            let (mut piece, mut prev_end) = (0, 0);
            for groups in re.captures_all(&subject)? {
                let Some((start, end)) = groups.first().copied().flatten() else {
                    continue;
                };
                if start < subject.len() && end > prev_end {
                    parts.push(Bson::String(subject[piece..start].to_string()));
                    piece = end;
                }
                prev_end = end;
            }
            parts.push(Bson::String(subject[piece..].to_string()));
            Ok(Bson::Array(parts))
        }
        "unistr" => {
            need(1)?;
            Ok(Bson::String(unistr(&s(0))?))
        }
        // `normalize(text [, form])` -- Unicode normalisation, NFC by default.
        // The form arrives as an ordinary string constant (`NFD` and friends
        // are grammar keywords, so an unknown one is a SYNTAX error before it
        // ever reaches here, and needs no check).
        "normalize" => {
            if args.is_empty() || args.len() > 2 {
                return Err(wrong_args(name));
            }
            use unicode_normalization::UnicodeNormalization;
            let subject = s(0);
            let form = if args.len() == 2 {
                s(1).to_ascii_uppercase()
            } else {
                "NFC".to_string()
            };
            Ok(Bson::String(match form.as_str() {
                "NFC" => subject.nfc().collect(),
                "NFD" => subject.nfd().collect(),
                "NFKC" => subject.nfkc().collect(),
                "NFKD" => subject.nfkd().collect(),
                _ => {
                    // The form as it was written, not upper-cased.
                    return Err(Error::InvalidParameter(format!(
                        "invalid normalization form: {}",
                        if args.len() > 1 { s(1) } else { form.clone() }
                    )));
                }
            }))
        }
        "regexp_count" | "regexp_instr" | "regexp_substr" | "regexp_like" => {
            regexp_function(name, args)
        }
        // `s IS [form] NORMALIZED`: whether `normalize(s, form)` is `s`.
        "is_normalized" => {
            if args.is_empty() || args.len() > 2 {
                return Err(wrong_args(name));
            }
            let normal = eval("normalize", args)?;
            Ok(Bson::Boolean(normal == Bson::String(s(0))))
        }
        // `convert_from(bytea, encoding)` -- decode stored bytes as text.
        "convert_from" => {
            need(2)?;
            let bytes = match arg(0) {
                Bson::Binary(b) => b.bytes,
                other => text(&other).into_bytes(),
            };
            // Only LATIN1's octets are their own code points: LATIN2's 0xB1
            // is `ą`, which this used to answer as LATIN1's `±`.
            let (encoding, _) = crate::builtins_text::encoding(&s(1), "source ")?;
            let text = crate::builtins_text::decode(&bytes, &encoding)?;
            // The result is the server encoding's text: a character it has
            // no byte for is 22P05, named in the source's bytes (RP-064).
            let server = crate::server_encoding::server_encoding();
            if let Err(c) = crate::server_encoding::encode(&server, &text) {
                let source = crate::builtins_text::encoding_by_name(&s(1)).unwrap_or("UTF8");
                let shown: Vec<String> = crate::server_encoding::encode(source, &c.to_string())
                    .unwrap_or_else(|_| c.to_string().into_bytes())
                    .iter()
                    .map(|b| format!("0x{b:02x}"))
                    .collect();
                return Err(Error::Sqlstate(
                    "22P05",
                    format!(
                        "character with byte sequence {} in encoding \"{source}\" has no equivalent in encoding \"{server}\"",
                        shown.join(" ")
                    ),
                ));
            }
            Ok(Bson::String(text))
        }
        // --- numeric -------------------------------------------------------
        // `abs` gives back the type it was handed, so an exact numeric stays
        // exact rather than becoming a float.
        "abs" => {
            need(1)?;
            Ok(match arg(0) {
                Bson::Int32(i) => Bson::Int32(
                    i.checked_abs()
                        .ok_or_else(|| Error::NumericOutOfRange("integer out of range".into()))?,
                ),
                Bson::Int64(i) => Bson::Int64(
                    i.checked_abs()
                        .ok_or_else(|| Error::NumericOutOfRange("bigint out of range".into()))?,
                ),
                Bson::Double(d) => Bson::Double(d.abs()),
                v if crate::is_numeric(&v) => {
                    let t = crate::numeric_text(&v).unwrap_or_default();
                    parse_numeric(t.strip_prefix('-').unwrap_or(&t))?
                }
                other => return Err(Error::Unsupported(format!("abs of {other:?}"))),
            })
        }
        "sign" => {
            need(1)?;
            let f = as_f64(&arg(0)).ok_or_else(|| wrong_args(name))?;
            let out = if f > 0.0 {
                1
            } else if f < 0.0 {
                -1
            } else {
                0
            };
            // `sign` answers `float8` for a float or an integer, and `numeric`
            // only when handed one -- so `sign(-3)` is `-1.0`, not `-1`.
            Ok(match arg(0) {
                v if crate::is_numeric(&v) => {
                    parse_numeric(&out.to_string()).expect("a one-digit decimal")
                }
                _ => Bson::Double(f64::from(out)),
            })
        }
        "ceil" | "ceiling" | "floor" | "trunc" | "round" => numeric_rounding(name, args),
        // Over a `numeric` argument these are numeric functions, with
        // numeric.c's result scales (`numeric_math`); two-argument `log`
        // exists ONLY over numeric. Otherwise they are the float8 ones.
        "sqrt" | "exp" | "ln" | "log" | "log10" | "power" | "pow"
            if (args.iter().any(crate::is_numeric) || (name == "log" && args.len() == 2))
                && !args.iter().any(|a| matches!(a, Bson::Double(_))) =>
        {
            if args.contains(&Bson::Null) {
                return Ok(Bson::Null);
            }
            let texts: Option<Vec<String>> = args
                .iter()
                .map(crate::numeric::numeric_operand_text)
                .collect();
            let texts = texts.ok_or_else(|| wrong_args(name))?;
            crate::numeric_math::call(name, &texts).unwrap_or_else(|| Err(wrong_args(name)))
        }
        "numeric_send" => {
            need(1)?;
            if arg(0) == Bson::Null {
                return Ok(Bson::Null);
            }
            let text =
                crate::numeric::numeric_operand_text(&arg(0)).ok_or_else(|| wrong_args(name))?;
            Ok(crate::bytea::to_binary(crate::numeric_math::numeric_send(
                &text,
            )))
        }
        "scale" | "min_scale" | "trim_scale" => {
            need(1)?;
            if arg(0) == Bson::Null {
                return Ok(Bson::Null);
            }
            let text =
                crate::numeric::numeric_operand_text(&arg(0)).ok_or_else(|| wrong_args(name))?;
            crate::numeric_math::call(name, &[text]).unwrap_or_else(|| Err(wrong_args(name)))
        }
        "sqrt" | "exp" | "ln" | "log" | "log10" | "power" | "pow" => float_math(name, args),
        "mod" => {
            need(2)?;
            let whole = |v: &Bson| matches!(v, Bson::Int32(_) | Bson::Int64(_));
            match (arg(0), arg(1)) {
                (_, b) if as_f64(&b) == Some(0.0) => Err(Error::DivisionByZero),
                // `mod(numeric, numeric)` is the `%` operator: the
                // remainder keeps its fraction (`mod(7.5, 2)` is 1.5), where
                // truncating both to integers answered 1.
                (a, b) if !(whole(&a) && whole(&b)) => crate::eval_binary("%", a, b),
                (Bson::Int32(a), b) => Ok(Bson::Int32(
                    a % i32::try_from(as_i64(&b).unwrap_or(1)).unwrap_or(1),
                )),
                (a, b) => {
                    let (x, y) = (
                        as_i64(&a).ok_or_else(|| wrong_args(name))?,
                        as_i64(&b).ok_or_else(|| wrong_args(name))?,
                    );
                    Ok(Bson::Int64(x % y))
                }
            }
        }
        // `div` is defined on `numeric`, so integer arguments are coerced and
        // the answer is a `numeric` -- not the `int8` the arithmetic suggests.
        "div" => {
            need(2)?;
            let whole = |v: &Bson| matches!(v, Bson::Int32(_) | Bson::Int64(_));
            if !(whole(&arg(0)) && whole(&arg(1))) {
                // With a fraction on either side it is the quotient,
                // truncated: `div(9.9, 0.3)` is 33. Truncating the operands
                // first made that a division by zero.
                if as_f64(&arg(1)) == Some(0.0) {
                    return Err(Error::DivisionByZero);
                }
                let numeric = |v: Bson| match v {
                    Bson::Int32(i) => parse_numeric(&i.to_string()),
                    Bson::Int64(i) => parse_numeric(&i.to_string()),
                    other => Ok(other),
                };
                let quotient = crate::eval_binary("/", numeric(arg(0))?, numeric(arg(1))?)?;
                return eval("trunc", &[quotient]);
            }
            let (a, b) = (
                as_i64(&arg(0)).ok_or_else(|| wrong_args(name))?,
                as_i64(&arg(1)).ok_or_else(|| wrong_args(name))?,
            );
            if b == 0 {
                return Err(Error::DivisionByZero);
            }
            parse_numeric(&(a / b).to_string())
        }
        "greatest" | "least" => {
            if args.is_empty() {
                return Err(wrong_args(name));
            }
            // NULLs are IGNORED here, so an all-NULL call answers NULL and a
            // mixed one answers the extreme of the non-NULLs.
            let mut best: Option<Bson> = None;
            for a in args.iter().filter(|a| *a != &Bson::Null) {
                best = Some(match best {
                    None => a.clone(),
                    // Records order by `record_cmp`, called as
                    // `ExecEvalMinMax` calls it, (current, next), so its
                    // field checks name the two in that order.
                    Some(cur) if crate::record_fields(a).is_some() => {
                        match crate::record_cmp(&cur, a) {
                            Some(o) => {
                                let o = o?;
                                if (name == "greatest" && o == std::cmp::Ordering::Less)
                                    || (name == "least" && o == std::cmp::Ordering::Greater)
                                {
                                    a.clone()
                                } else {
                                    cur
                                }
                            }
                            None => cur,
                        }
                    }
                    Some(cur) => {
                        let take = match compare_constants(a, &cur) {
                            Some(o) => {
                                (name == "greatest") == (o == std::cmp::Ordering::Greater)
                                    && o != std::cmp::Ordering::Equal
                            }
                            None => false,
                        };
                        if take {
                            a.clone()
                        } else {
                            cur
                        }
                    }
                });
            }
            // The result has the arguments' COMMON type: `least(1, 2.5)` is
            // the numeric 1, `greatest(1, 2.5::float8)` a float8.
            let any_double = args.iter().any(|a| matches!(a, Bson::Double(_)));
            let any_numeric = args.iter().any(crate::is_numeric);
            let any_int64 = args.iter().any(|a| matches!(a, Bson::Int64(_)));
            Ok(match best {
                Some(Bson::Int32(i)) if any_double => Bson::Double(f64::from(i)),
                Some(Bson::Int64(i)) if any_double => Bson::Double(i as f64),
                Some(v) if any_double && crate::is_numeric(&v) => Bson::Double(
                    crate::numeric_text(&v)
                        .and_then(|t| crate::numeric::numeric_text_to_f64(&t))
                        .unwrap_or(f64::NAN),
                ),
                Some(Bson::Int32(i)) if any_numeric => crate::numeric::numeric_bson(&i.to_string()),
                Some(Bson::Int64(i)) if any_numeric => crate::numeric::numeric_bson(&i.to_string()),
                Some(Bson::Int32(i)) if any_int64 => Bson::Int64(i64::from(i)),
                Some(v) => v,
                None => Bson::Null,
            })
        }
        // The catalog-facing functions, which a client calls INSIDE an
        // expression at least as often as on its own: `version() LIKE
        // 'PostgreSQL%'`, `current_setting('x') ~ '...'`,
        // `obj_description(oid) IS NULL`. As a bare select-list target they
        // become a `ConstCol` the server resolves; reaching them here is what
        // makes the expression form work too.
        "version" | "current_schema" => crate::session_function(name)
            .ok_or_else(|| Error::Unsupported(format!("function {name}()"))),
        "current_database" | "current_catalog" => Ok(Bson::String(crate::session_database())),
        // The effective search path as `name[]`: the schemas on the path
        // that exist, with the implicitly-searched `pg_catalog` first when
        // the argument asks for it and the path does not already name it
        // (measured on PostgreSQL 15: `{pg_catalog,public}` / `{public}`,
        // a nonexistent schema left out).
        "current_schemas" => {
            let implicit = match args.first() {
                Some(Bson::Boolean(b)) => *b,
                _ => return Ok(Bson::Null),
            };
            let path: Vec<String> = crate::schemas::search_path()
                .into_iter()
                .filter(|s| {
                    crate::schemas::schema_exists(s) && s != "pg_temp" && !s.starts_with("pg_temp_")
                })
                .collect();
            let mut out: Vec<Bson> = Vec::new();
            if implicit && !path.iter().any(|s| s == "pg_catalog") {
                out.push(Bson::String("pg_catalog".into()));
            }
            out.extend(path.into_iter().map(Bson::String));
            Ok(Bson::Array(out))
        }
        "pg_backend_pid" => Ok(Bson::Int32(BACKEND_PID.with(|p| p.get()))),
        // A single node is never a standby replaying WAL (RP-071).
        "pg_is_in_recovery" => Ok(Bson::Boolean(false)),
        "pg_is_wal_replay_paused" => Err(Error::Sqlstate(
            "55000",
            "recovery is not in progress".into(),
        )),
        "pg_postmaster_start_time" | "pg_conf_load_time" => Ok(Bson::DateTime(postmaster_start())),
        // The two tablespaces `initdb` makes live in the data directory,
        // which is '' (`pg_tablespace_location`); there are no others.
        "pg_tablespace_location" => match args.first() {
            None | Some(Bson::Null) => Ok(Bson::Null),
            Some(v) => match crate::regclass_oid(v).or_else(|| match v {
                Bson::Int32(i) => Some(i64::from(*i)),
                Bson::Int64(i) => Some(*i),
                other => crate::value_text(other).trim().parse().ok(),
            }) {
                Some(0 | 1663 | 1664) => Ok(Bson::String(String::new())),
                Some(oid) => Err(Error::Sqlstate(
                    "58P01",
                    format!("could not stat file \"pg_tblspc/{oid}\": No such file or directory"),
                )),
                None => Ok(Bson::Null),
            },
        },
        "inet_client_addr" | "inet_client_port" | "inet_server_addr" | "inet_server_port" => {
            Ok(connection_addr(name))
        }
        // The session's `client_encoding`, by its canonical name.
        "pg_client_encoding" => Ok(Bson::String(
            crate::session_setting("client_encoding").unwrap_or_else(|| "UTF8".into()),
        )),
        // PostgreSQL answers true once the signal is sent, whatever the
        // reload then makes of the files.
        "pg_reload_conf" => {
            let allowed = RELOAD_CONF.with(|h| h.borrow().as_ref().is_none_or(|hook| hook()));
            if allowed {
                Ok(Bson::Boolean(true))
            } else {
                Err(Error::Sqlstate(
                    "42501",
                    "permission denied for function pg_reload_conf".to_string(),
                ))
            }
        }
        "current_setting" => {
            let Some(Bson::String(key)) = args.first() else {
                return Ok(Bson::Null);
            };
            let missing_ok = matches!(args.get(1), Some(Bson::Boolean(true)));
            match crate::session_setting(key) {
                Some(v) => Ok(Bson::String(v)),
                // PostgreSQL's own refusal for an unknown GUC, unless the
                // second argument asked for NULL instead.
                None if missing_ok => Ok(Bson::Null),
                None => Err(Error::UndefinedObject(format!(
                    "unrecognized configuration parameter \"{key}\""
                ))),
            }
        }
        // `COMMENT ON` text, published by the server per catalog version:
        // `obj_description(oid [, catalog])` is an object's own comment,
        // `col_description(table_oid, attnum)` a column's. NULL for an
        // uncommented object, as in PostgreSQL.
        "obj_description" | "col_description" | "shobj_description" => {
            let oid = match args.first() {
                Some(Bson::Int32(i)) => i64::from(*i),
                Some(Bson::Int64(i)) => *i,
                // Any object-identifier type: its oid (`'int4'::regtype`).
                Some(other) => {
                    match crate::regclass_oid(other).or_else(|| crate::regtype_oid(other)) {
                        Some(o) => o,
                        None => return Ok(Bson::Null),
                    }
                }
                None => return Ok(Bson::Null),
            };
            if name == "shobj_description" {
                let catalog = match args.get(1) {
                    Some(Bson::String(s)) => s.clone(),
                    _ => return Ok(Bson::Null),
                };
                return Ok(crate::shared_comment(oid, &catalog).map_or(Bson::Null, Bson::String));
            }
            let subid = if name == "col_description" {
                match args.get(1) {
                    Some(Bson::Int32(i)) => *i,
                    Some(Bson::Int64(i)) => i32::try_from(*i).unwrap_or(-1),
                    _ => return Ok(Bson::Null),
                }
            } else {
                0
            };
            Ok(crate::object_comment(oid, subid)?.map_or(Bson::Null, Bson::String))
        }
        // `pg_get_expr(adbin, adrelid)` renders a stored expression. This
        // server keeps `adbin` as the rendered TEXT already (see the
        // `pg_attrdef` rows), so it hands the first argument straight back.
        "pg_get_expr" => Ok(match args.first() {
            Some(Bson::String(sql)) => {
                // `pg_get_expr(tree, relid, true)`: printed anew, without
                // the parentheses precedence makes needless.
                let pretty = match args.get(2) {
                    Some(Bson::Boolean(true)) => args
                        .get(1)
                        .and_then(oid_argument)
                        .and_then(crate::user_relation_key)
                        .and_then(|key| crate::schemas::table_def(&key))
                        .and_then(|def| crate::ruleutils::expr_def_pretty(sql, &def)),
                    _ => None,
                };
                Bson::String(crate::stored_names::printed(
                    pretty.as_deref().unwrap_or(sql),
                ))
            }
            Some(other) => other.clone(),
            None => Bson::Null,
        }),
        // Every object lives on the one search path (`public`, then
        // `pg_catalog`), so any object is visible by its bare name.
        // Every table is a regular, permanent one or a view; a view (or a
        // missing oid) is not publishable, which only the catalog can tell,
        // and psql's publication footer asks it about tables.
        // A function body is kept as its source text (`prosrc`), never as
        // a SQL-standard `BEGIN ATOMIC` parse tree, so there is none.
        "pg_get_function_sqlbody" => Ok(Bson::Null),
        // Each oid as `format_type` writes it, joined by `, ` (RP-957).
        "oidvectortypes" => match args.first() {
            None | Some(Bson::Null) => Ok(Bson::Null),
            Some(v) => Ok(Bson::String(
                crate::hashfn::oidvector_oids(v)?
                    .into_iter()
                    .map(|o| format_type_oid(i64::from(o), None))
                    .collect::<Vec<_>>()
                    .join(", "),
            )),
        },
        "pg_get_userbyid" => Ok(match args.first() {
            None | Some(Bson::Null) => Bson::Null,
            Some(Bson::Int32(i)) => Bson::String(crate::regobj::role_name(i64::from(*i))),
            Some(Bson::Int64(i)) => Bson::String(crate::regobj::role_name(*i)),
            // A regclass, or another type with an implicit cast to `oid`.
            Some(other) => Bson::String(crate::regobj::role_name(
                match crate::cast_value(other.clone(), "oid")? {
                    Bson::Int64(oid) => oid,
                    _ => return Ok(Bson::Null),
                },
            )),
        }),
        // `pg_relation_is_updatable(rel, include_triggers)`: the events a
        // relation takes, as a mask (insert 8, update 4, delete 16 -- 28 for
        // all three): a table (a catalog too, measured on 15.19) takes all,
        // a view all when it is automatically updatable and none otherwise,
        // an oid naming nothing none. `pg_column_is_updatable` follows it.
        "pg_relation_is_updatable" | "pg_column_is_updatable" => {
            if args.contains(&Bson::Null) {
                return Ok(Bson::Null);
            }
            let oid = args
                .first()
                .and_then(|v| crate::regclass_oid(v).or_else(|| as_i64(v)))
                .unwrap_or(0);
            let relation = crate::regclass_text(oid);
            let mask = if oid == 0 || relation == oid.to_string() {
                0
            } else {
                let bare = relation.trim_matches('"');
                match crate::view_definition(bare).or_else(|| crate::view_definition(&relation)) {
                    Some(sql) if !crate::view_dml::is_updatable(&sql) => 0,
                    _ => 28,
                }
            };
            Ok(if name == "pg_relation_is_updatable" {
                Bson::Int32(mask)
            } else {
                Bson::Boolean(mask & 4 == 4)
            })
        }
        // `pg_settings_get_flags(name)`: a setting's flags, from PostgreSQL
        // 15.19's own (`pg_settings_flags.tsv`); the name is matched without
        // case, and one no setting has is NULL.
        "pg_settings_get_flags" => {
            const FLAGS: &str = include_str!("pg_settings_flags.tsv");
            let v = arg(0);
            if v == Bson::Null {
                return Ok(Bson::Null);
            }
            let wanted = text(&v).to_ascii_lowercase();
            Ok(FLAGS
                .lines()
                .filter(|l| !l.starts_with('#'))
                .filter_map(|l| l.split_once('\t'))
                .find(|(n, _)| n.to_ascii_lowercase() == wanted)
                .map_or(Bson::Null, |(_, flags)| {
                    Bson::Array(
                        flags
                            .split(',')
                            .filter(|f| !f.is_empty())
                            .map(|f| Bson::String(f.to_string()))
                            .collect(),
                    )
                }))
        }
        // `pg_is_other_temp_schema(oid)`: another session's `pg_temp_N`.
        "pg_is_other_temp_schema" => {
            let v = arg(0);
            if v == Bson::Null {
                return Ok(Bson::Null);
            }
            let oid = crate::regobj::from_bson(&v)
                .map(|(_, o)| o)
                .or_else(|| as_i64(&v));
            let name = oid
                .map(|o| crate::regobj::text("regnamespace", o))
                .unwrap_or_default();
            let own = crate::schemas::temp_schema();
            Ok(Bson::Boolean(
                name.starts_with("pg_temp_") && own.as_deref() != Some(name.as_str()),
            ))
        }
        "pg_relation_is_publishable" => Ok(
            match args.first().and_then(|a| match a {
                Bson::Null => None,
                Bson::Int32(i) => Some(i64::from(*i)),
                Bson::Int64(i) => Some(*i),
                other => crate::regclass_oid(other)
                    .or_else(|| crate::value_text(other).trim().parse().ok()),
            }) {
                None => Bson::Null,
                Some(oid) => crate::relation_is_publishable(oid).map_or(Bson::Null, Bson::Boolean),
            },
        ),
        "pg_table_is_visible" => Ok(
            match args.first().and_then(|a| match a {
                Bson::Null => None,
                Bson::Int32(i) => Some(i64::from(*i)),
                Bson::Int64(i) => Some(*i),
                other => crate::regclass_oid(other)
                    .or_else(|| crate::value_text(other).trim().parse().ok()),
            }) {
                None => Bson::Null,
                Some(oid) => crate::table_is_visible(oid).map_or(Bson::Null, Bson::Boolean),
            },
        ),
        n if n.starts_with("pg_") && n.ends_with("_is_visible") => Ok(match args.first() {
            None | Some(Bson::Null) => Bson::Null,
            Some(_) => Bson::Boolean(true),
        }),
        "pg_size_pretty" => size_pretty(&args[0]),
        "pg_size_bytes" => size_bytes(&crate::value_text(&args[0])),
        // Over a stored column the lowering passes its declared type.
        "pg_column_size" => Ok(match args.get(1).and_then(Bson::as_str) {
            Some(mark) if mark.starts_with(STORED_SIZE_MARK) => {
                crate::datum_size::column_size(&args[0], &mark[STORED_SIZE_MARK.len()..], true)
                    .map_or(Bson::Null, Bson::Int32)
            }
            _ => column_size(&args[0]),
        }),
        // A PROCEDURE is not callable in an expression.
        _ if crate::correlated::is_user_procedure(name, args.len()) => Err(Error::Sqlstate(
            "42809",
            format!(
                "{name}({}) is a procedure",
                args.iter()
                    .map(|a| match a {
                        Bson::String(_) | Bson::Null => "unknown".to_string(),
                        other => crate::display_type(crate::inferred_type(other)),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
        // PostgreSQL names the argument types it could not match; a
        // constant string argument is an untyped literal, `unknown`.
        _ => Err(Error::Unsupported(format!(
            "function {name}({})",
            args.iter()
                .map(|a| match a {
                    Bson::String(_) | Bson::Null => "unknown".to_string(),
                    other => crate::display_type(crate::inferred_type(other)),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// `format_type(oid, typmod)` renders a type the way PostgreSQL writes it in
/// an error or a `\d`: `integer`, `numeric(10,2)`.
fn format_type_call(args: &[Bson]) -> Result<Bson> {
    let Some(oid) = args.first().and_then(|v| match v {
        Bson::Int32(x) => Some(i64::from(*x)),
        Bson::Int64(x) => Some(*x),
        // `format_type('timestamp'::regtype, 3)`: a regtype is its oid.
        other => crate::regtype_oid(other),
    }) else {
        // A NULL OID is the one argument that DOES make it NULL.
        return Ok(Bson::Null);
    };
    let typmod = args.get(1).and_then(|v| match v {
        Bson::Int32(x) => Some(*x),
        Bson::Int64(x) => i32::try_from(*x).ok(),
        _ => None,
    });
    Ok(Bson::String(format_type_oid(oid, typmod)))
}

/// `format_type_extended(oid, typmod, FORMAT_TYPE_ALLOW_INVALID)`: the
/// invalid oid 0 is `-` and an oid no type has is `???` (PostgreSQL
/// 15.19; `format_type(0, NULL)` was `pg_node_tree[]`).
pub(crate) fn format_type_oid(oid: i64, typmod: Option<i32>) -> String {
    if oid == 0 {
        return "-".to_string();
    }
    let Some(name) = crate::pgtypes::type_name_of_oid(oid) else {
        // A user type (enum, composite, range, domain, ...) prints as its
        // regtype name; only an oid nothing knows is `???`.
        let text = crate::regtype_text(oid);
        if text == oid.to_string() {
            return "???".to_string();
        }
        // `printTypmod` of a type with no `typmodout`: `vector(3)[]`.
        return match typmod.filter(|m| *m >= 0) {
            Some(m) if crate::vector::is_vector_oid(oid) => {
                let element = text.trim_end_matches("[]");
                format!("{element}({m}){}", &text[element.len()..])
            }
            _ => text,
        };
    };
    // Oid 18 is the one-byte `"char"`, which the planner's names call
    // `char` and read as `bpchar` elsewhere (`format_type(18, NULL)` was
    // `character`; RP-301).
    let name = match oid {
        18 => crate::QUOTED_CHAR.to_string(),
        1002 => format!("{}[]", crate::QUOTED_CHAR),
        _ => name,
    };
    format_type_text(&name, typmod)
}

/// `format_type`'s rendering: the display name, with the declared width or
/// precision put back on when the modifier carries one.
pub fn format_type_text_public(name: &str, typmod: Option<i32>) -> String {
    format_type_text(name, typmod)
}

pub(crate) fn format_type_text(name: &str, typmod: Option<i32>) -> String {
    // An array prints its element with the modifier, then `[]`
    // (`timestamp(2) without time zone[]`).
    if let Some(element) = name.strip_suffix("[]") {
        return format!("{}[]", format_type_text(element, typmod));
    }
    // `format_type_extended` with FORMAT_TYPE_TYPEMOD_GIVEN and no modifier:
    // a bare `bit` / `character` is `bit(1)` / `character(1)` per the SQL
    // spec, so it prints the type's own name instead, which the parser
    // will not give a bogus modifier -- `"bit"` (quoted, a keyword) and
    // `bpchar`. `format_type(1560, -1)` on PostgreSQL 15.19; `NULL` keeps
    // `bit` (RP-494).
    if typmod.is_some_and(|m| m < 0) {
        match name {
            "bit" => return "\"bit\"".to_string(),
            "bpchar" => return "bpchar".to_string(),
            _ => {}
        }
    }
    // A user's type, qualified where the search path does not find it.
    let display = crate::format_type_be(name);
    let Some(typmod) = typmod.filter(|m| *m >= 0) else {
        return display;
    };
    // Each type's own `typmodout`, measured on PostgreSQL 15.19.
    match name {
        // A `numeric`'s two numbers are packed into one modifier; the scale
        // is an 11-bit signed field.
        "numeric" | "decimal" if typmod >= 4 => {
            let packed = typmod - 4;
            let scale = ((packed & 0x7ff) ^ 1024) - 1024;
            format!("{display}({},{scale})", (packed >> 16) & 0xffff)
        }
        "varchar" | "bpchar" if typmod >= 4 => format!("{display}({})", typmod - 4),
        "bit" | "varbit" => format!("{display}({typmod})"),
        "timestamp" | "timestamptz" | "time" | "timetz" => {
            let (base, rest) = display.split_once(' ').unwrap_or((display.as_str(), ""));
            format!("{base}({typmod}) {rest}").trim_end().to_string()
        }
        "interval" => {
            let (range, precision) = (typmod >> 16, typmod & 0xffff);
            let fields = match range {
                4 => " year",
                2 => " month",
                8 => " day",
                1024 => " hour",
                2048 => " minute",
                4096 => " second",
                6 => " year to month",
                1032 => " day to hour",
                3080 => " day to minute",
                7176 => " day to second",
                3072 => " hour to minute",
                7168 => " hour to second",
                6144 => " minute to second",
                _ => "",
            };
            if precision == 0xffff {
                format!("interval{fields}")
            } else {
                format!("interval{fields}({precision})")
            }
        }
        // `format_type_extended` names these types itself and prints their
        // modifier by its own rules (above), or not at all.
        "bool" | "bpchar" | "float4" | "float8" | "int2" | "int4" | "int8" | "numeric"
        | "decimal" | "varchar" => display,
        // Any other type is `printTypmod` with no `typmodout`: the modifier
        // in parentheses (`format_type(25, 7)` is `text(7)`; RP-301).
        _ => format!("{display}({typmod})"),
    }
}

/// `ceil` / `floor` / `trunc` / `round`, which keep an exact input exact.
///
/// `round(numeric)` goes half AWAY FROM ZERO and `round(float8)` goes half TO
/// EVEN — the same split the integer casts have, and the same trap.
fn numeric_rounding(name: &str, args: &[Bson]) -> Result<Bson> {
    let subject = args.first().cloned().unwrap_or(Bson::Null);
    // `round(x, n)` is numeric-only in PostgreSQL and keeps n decimal places.
    if args.len() == 2 {
        if name != "round" && name != "trunc" {
            return Err(wrong_args(name));
        }
        let places = as_i64(&args[1]).unwrap_or(0);
        let text = text(&subject);
        return round_decimal_text(&text, places, name == "round").ok_or_else(|| wrong_args(name));
    }
    if args.len() != 1 {
        return Err(wrong_args(name));
    }
    Ok(match subject {
        // An integer has no rounding overload of its own: PostgreSQL picks
        // the float8 one (float8 is its category's preferred type), so
        // `round(1)` is the double `1`.
        Bson::Int32(i) => Bson::Double(f64::from(i)),
        Bson::Int64(i) => Bson::Double(i as f64),
        Bson::Double(d) => Bson::Double(match name {
            "ceil" | "ceiling" => d.ceil(),
            "floor" => d.floor(),
            "trunc" => d.trunc(),
            _ => d.round_ties_even(),
        }),
        ref v if crate::is_numeric(v) => {
            let t = text(&subject);
            let places = 0;
            let out = match name {
                "ceil" | "ceiling" => decimal_ceil_floor(&t, true),
                "floor" => decimal_ceil_floor(&t, false),
                "trunc" => round_decimal_text(&t, places, false),
                _ => round_decimal_text(&t, places, true),
            };
            out.ok_or_else(|| wrong_args(name))?
        }
        other => return Err(Error::Unsupported(format!("{name} of {other:?}"))),
    })
}

/// Round or truncate a decimal to `places` decimal places, on the DIGITS --
/// `numeric_round` / `numeric_trunc`. Rounding is half away from zero, as
/// PostgreSQL rounds a `numeric`. A NEGATIVE `places` rounds to the left of
/// the point (`round(1250, -2)` is 1300), and the result's scale is
/// `max(places, 0)`. NaN and the infinities come back as they are.
fn round_decimal_text(text: &str, places: i64, round: bool) -> Option<Bson> {
    let t = text.trim();
    let bare = t.trim_start_matches(['-', '+']);
    if bare.eq_ignore_ascii_case("nan") || bare.eq_ignore_ascii_case("infinity") {
        return parse_numeric(t).ok();
    }
    let (neg, body) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (mantissa, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], body[i + 1..].parse::<i64>().ok()?),
        None => (body, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if !int_part
        .bytes()
        .chain(frac_part.bytes())
        .all(|b| b.is_ascii_digit())
        || (int_part.is_empty() && frac_part.is_empty())
    {
        return None;
    }
    // value = digits x 10^e
    let mut digits: Vec<u8> = format!("{int_part}{frac_part}").into_bytes();
    let e = exp - i64::try_from(frac_part.len()).ok()?;
    // The exponent of the last digit kept.
    let target = -places;
    if e < target {
        let drop = usize::try_from(target - e).ok()?;
        let round_up = round
            && drop <= digits.len()
            && digits.get(digits.len() - drop).is_some_and(|d| *d >= b'5');
        digits.truncate(digits.len().saturating_sub(drop));
        if digits.is_empty() {
            digits.push(b'0');
        }
        if round_up {
            let mut i = digits.len();
            loop {
                if i == 0 {
                    digits.insert(0, b'1');
                    break;
                }
                i -= 1;
                if digits[i] == b'9' {
                    digits[i] = b'0';
                } else {
                    digits[i] += 1;
                    break;
                }
            }
        }
    } else {
        // Exact already: append zeros down to the target exponent.
        let pad = usize::try_from(e - target).ok()?;
        if pad > 1_000_000 {
            return None;
        }
        digits.extend(std::iter::repeat_n(b'0', pad));
    }
    // `digits` x 10^target now; the result keeps max(places, 0) decimals.
    if target > 0 {
        digits.extend(std::iter::repeat_n(b'0', usize::try_from(target).ok()?));
    }
    let scale = usize::try_from(places.max(0)).ok()?;
    let s = String::from_utf8(digits).ok()?;
    let s = s.trim_start_matches('0');
    let s = if s.len() <= scale {
        format!("{}{s}", "0".repeat(scale + 1 - s.len()))
    } else {
        s.to_string()
    };
    let (whole, frac) = s.split_at(s.len() - scale);
    let zero = whole.bytes().chain(frac.bytes()).all(|b| b == b'0');
    let mut out = String::new();
    if neg && !zero {
        out.push('-');
    }
    out.push_str(whole);
    if scale > 0 {
        out.push('.');
        out.push_str(frac);
    }
    parse_numeric(&out).ok()
}

fn decimal_ceil_floor(text: &str, up: bool) -> Option<Bson> {
    let truncated = round_decimal_text(text, 0, false)?;
    let neg = text.trim_start().starts_with('-');
    let has_fraction = text
        .split_once('.')
        .is_some_and(|(_, f)| f.chars().any(|c| c != '0'));
    if !has_fraction {
        return Some(truncated);
    }
    let adjust = if up { !neg } else { neg };
    if !adjust {
        return Some(truncated);
    }
    let one = if neg { "-1" } else { "1" };
    match decimal_arith("+", &crate::numeric_text(&truncated)?, one) {
        Some(Ok(v)) => Some(v),
        _ => None,
    }
}

/// The float-valued family. PostgreSQL answers `float8` for all of these when
/// given a float or an integer, and `numeric` only where the input is one --
/// which for `ln` / `log` / `sqrt` it keeps, so those are left to the float
/// path here and their exactness is not claimed.
fn float_math(name: &str, args: &[Bson]) -> Result<Bson> {
    let f =
        |i: usize| -> Result<f64> { args.get(i).and_then(as_f64).ok_or_else(|| wrong_args(name)) };
    // PostgreSQL's float.c: `dsqrt`, `dlog1`, `dlog10`, `dexp`, `dpow`, with
    // their SQLSTATEs (2201F / 2201E / 22003).
    let range = |what: &str| Error::Sqlstate("22003", format!("value out of range: {what}"));
    let log_of = |x: f64| -> Result<f64> {
        if x == 0.0 {
            return Err(Error::Sqlstate(
                "2201E",
                "cannot take logarithm of zero".into(),
            ));
        }
        if x < 0.0 {
            return Err(Error::Sqlstate(
                "2201E",
                "cannot take logarithm of a negative number".into(),
            ));
        }
        Ok(x)
    };
    let out = match name {
        "sqrt" => {
            let x = f(0)?;
            if x < 0.0 {
                return Err(Error::Sqlstate(
                    "2201F",
                    "cannot take square root of a negative number".into(),
                ));
            }
            x.sqrt()
        }
        "exp" => {
            let x = f(0)?;
            let r = x.exp();
            if r.is_infinite() && !x.is_infinite() {
                return Err(range("overflow"));
            }
            if r == 0.0 && !x.is_infinite() {
                return Err(range("underflow"));
            }
            r
        }
        "ln" => log_of(f(0)?)?.ln(),
        "log" | "log10" if args.len() == 1 => log_of(f(0)?)?.log10(),
        "log" => f(1)?.log(f(0)?),
        "power" | "pow" => {
            let (x, y) = (f(0)?, f(1)?);
            if x.is_nan() {
                if y.is_nan() || y != 0.0 {
                    f64::NAN
                } else {
                    1.0
                }
            } else if y.is_nan() {
                if x != 1.0 {
                    f64::NAN
                } else {
                    1.0
                }
            } else if x == 0.0 && y < 0.0 {
                return Err(Error::Sqlstate(
                    "2201F",
                    "zero raised to a negative power is undefined".into(),
                ));
            } else if x < 0.0 && y.floor() != y {
                return Err(Error::Sqlstate(
                    "2201F",
                    "a negative number raised to a non-integer power yields a complex result"
                        .into(),
                ));
            } else if y.is_infinite() {
                let ax = x.abs();
                if ax == 1.0 {
                    1.0
                } else if (y > 0.0) == (ax > 1.0) {
                    f64::INFINITY
                } else {
                    0.0
                }
            } else if x.is_infinite() {
                if y == 0.0 {
                    1.0
                } else if x > 0.0 {
                    if y > 0.0 {
                        f64::INFINITY
                    } else {
                        0.0
                    }
                } else {
                    let odd = (y % 2.0).abs() == 1.0;
                    match (y > 0.0, odd) {
                        (true, true) => f64::NEG_INFINITY,
                        (true, false) => f64::INFINITY,
                        (false, true) => -0.0,
                        (false, false) => 0.0,
                    }
                }
            } else {
                let r = x.powf(y);
                if r.is_infinite() {
                    return Err(range("overflow"));
                }
                if r == 0.0 && x != 0.0 {
                    return Err(range("underflow"));
                }
                r
            }
        }
        _ => return Err(Error::Unsupported(format!("function {name}()"))),
    };
    Ok(Bson::Double(out))
}

/// One character's SIMPLE uppercase: its full mapping when that is a single
/// character, else itself (`ß` stays `ß`).
fn simple_upper(c: char) -> char {
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// One character's SIMPLE lowercase; `İ` (U+0130) is `i`, as towlower has it.
pub(crate) fn simple_lower(c: char) -> char {
    if c == '\u{130}' {
        return 'i';
    }
    let mut it = c.to_lowercase();
    match (it.next(), it.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// MD5, for `md5()`. Small enough to carry rather than take a dependency for.
/// PostgreSQL's `format()`: `%s` (text, NULL empty), `%I` (`quote_ident`,
/// NULL is an error), `%L` (`quote_literal`, NULL is the word `NULL`), `%%`,
/// each optionally positional (`%2$s`). Measured on 16: too few arguments is
/// `22023 too few arguments for format()`, an unknown specifier is
/// `22023 unrecognized format() type specifier "x"`, and `%I` of NULL is
/// `22004 null values cannot be formatted as an SQL identifier`.
fn pg_format(fmt: &str, args: &[Bson]) -> Result<String> {
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    let mut next_arg = 0usize;
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(&after) = chars.peek() else {
            return Err(Error::InvalidParameter(
                "unterminated format() type specifier".into(),
            ));
        };
        if after == '%' {
            chars.next();
            out.push('%');
            continue;
        }
        // `%[n$][-][width | * | *n$]type`.
        let digits_of = |chars: &mut std::iter::Peekable<std::str::Chars>| {
            let mut d = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_ascii_digit() {
                    d.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            d
        };
        let position = |n: &str| -> Result<usize> {
            let n: usize = n.parse().unwrap_or(0);
            if n == 0 {
                return Err(Error::InvalidParameter(
                    "format specifies argument 0, but arguments are numbered from 1".into(),
                ));
            }
            Ok(n - 1)
        };
        let mut digits = digits_of(&mut chars);
        let mut explicit_index = None;
        if !digits.is_empty() && chars.peek() == Some(&'$') {
            chars.next();
            explicit_index = Some(position(&digits)?);
            digits.clear();
        }
        let mut left = false;
        if digits.is_empty() {
            while chars.peek() == Some(&'-') {
                chars.next();
                left = true;
            }
        }
        let mut width: Option<i64> = None;
        if digits.is_empty() && chars.peek() == Some(&'*') {
            chars.next();
            let d = digits_of(&mut chars);
            let wi = if !d.is_empty() && chars.peek() == Some(&'$') {
                chars.next();
                position(&d)?
            } else {
                let i = next_arg;
                next_arg += 1;
                i
            };
            let w = args
                .get(wi)
                .ok_or_else(|| Error::InvalidParameter("too few arguments for format()".into()))?;
            width = match w {
                Bson::Null => None,
                Bson::Int32(v) => Some(i64::from(*v)),
                Bson::Int64(v) => Some(*v),
                other => {
                    let t = text(other);
                    Some(t.trim().parse().map_err(|_| {
                        Error::InvalidText(format!(
                            "invalid input syntax for type integer: \"{t}\""
                        ))
                    })?)
                }
            };
        } else {
            if digits.is_empty() {
                digits = digits_of(&mut chars);
            }
            if !digits.is_empty() {
                width = digits.parse().ok();
            }
        }
        if let Some(w) = width {
            if w < 0 {
                left = true;
                width = Some(-w);
            }
        }
        let index = match explicit_index {
            Some(i) => i,
            None => {
                let i = next_arg;
                next_arg += 1;
                i
            }
        };
        let Some(spec) = chars.next() else {
            return Err(Error::InvalidParameter(
                "unterminated format() type specifier".into(),
            ));
        };
        let value = args
            .get(index)
            .ok_or_else(|| Error::InvalidParameter("too few arguments for format()".into()))?;
        let field_start = out.len();
        match spec {
            's' => {
                if *value != Bson::Null {
                    out.push_str(&text(value));
                }
            }
            'I' => {
                if *value == Bson::Null {
                    return Err(Error::NullValueNotAllowed(
                        "null values cannot be formatted as an SQL identifier".into(),
                    ));
                }
                out.push_str(&quote_identifier(&text(value)));
            }
            'L' => {
                if *value == Bson::Null {
                    out.push_str("NULL");
                } else {
                    out.push_str(&quote_literal(&text(value)));
                }
            }
            other => {
                return Err(Error::InvalidParameter(format!(
                    "unrecognized format() type specifier \"{other}\""
                )));
            }
        }
        // Pad the field to its width, on the right when left-justified.
        if let Some(w) = width {
            let field: String = out[field_start..].to_string();
            let n = field.chars().count() as i64;
            if n < w {
                let pad = " ".repeat((w - n) as usize);
                out.truncate(field_start);
                if left {
                    out.push_str(&field);
                    out.push_str(&pad);
                } else {
                    out.push_str(&pad);
                    out.push_str(&field);
                }
            }
        }
    }
    Ok(out)
}

/// PostgreSQL's `quote_literal`: single quotes doubled, and a backslash
/// forces the `E'...'` form with the backslashes doubled too.
pub fn quote_literal(text: &str) -> String {
    let body = text.replace('\'', "''");
    if body.contains('\\') {
        format!("E'{}'", body.replace('\\', "\\\\"))
    } else {
        format!("'{body}'")
    }
}

/// PostgreSQL's `quote_identifier`: an identifier is left bare only when it
/// is all lower-case letters, digits and underscores, does not start with a
/// digit, AND is not a keyword of any category above UNRESERVED. Measured on
/// 16: `select`, `user`, `between`, `cross` and `order` are quoted, while
/// `int4`, `abort` and `zone` (unreserved) are not. Embedded double quotes
/// are doubled.
pub fn quote_identifier(ident: &str) -> String {
    let plain = !ident.is_empty()
        && ident
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !ident.chars().next().is_some_and(|c| c.is_ascii_digit());
    let safe = plain && !is_reserved_word(ident);
    if safe {
        ident.to_string()
    } else {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }
}

/// Whether a plain lower-case word is a keyword PostgreSQL would quote: any
/// keyword category except UNRESERVED. The scanner classifies a lone word.
fn is_reserved_word(word: &str) -> bool {
    use pg_query::protobuf::KeywordKind;
    let Ok(scanned) = pg_query::scan(word) else {
        return false;
    };
    let [tok] = scanned.tokens.as_slice() else {
        return false;
    };
    matches!(
        KeywordKind::try_from(tok.keyword_kind),
        Ok(KeywordKind::ColNameKeyword
            | KeywordKind::TypeFuncNameKeyword
            | KeywordKind::ReservedKeyword)
    )
}

pub fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64)
        .map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32)
        .collect();
    let (mut a0, mut b0, mut c0, mut d0) =
        (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk
            .chunks(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f2 = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f2.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    [a0, b0, c0, d0]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The RESULT type of a scalar, for the describe pass -- which sees no value
/// to infer from. The string functions answer text; the numeric ones vary by
/// input and fall back to text only when unknown, which is also what an
/// untyped output column defaults to.
pub fn static_result_type(name: &str) -> &'static str {
    if let Some(base) = variadic_base(name) {
        return static_result_type(base);
    }
    if name == "secantus_hash_partition" || name == "__net_op" {
        return "bool";
    }
    if name == "__net_arith" {
        return "inet";
    }
    if name == "__net_diff" || name == "__coll_hash_extended" {
        return "int8";
    }
    if name == "__coll_hash" || name == "__coll_compare" {
        return "int4";
    }
    if let Some(t) = crate::correlated::executor_function_type(name) {
        return t;
    }
    if matches!(
        name,
        "pg_relation_size"
            | "pg_total_relation_size"
            | "pg_table_size"
            | "pg_indexes_size"
            | "pg_database_size"
            | "pg_size_bytes"
    ) {
        return "int8";
    }
    if name == "pg_size_pretty" {
        return "text";
    }
    if matches!(name, "sha224" | "sha256" | "sha384" | "sha512") {
        return "bytea";
    }
    if name == "pg_column_size" {
        return "int4";
    }
    if let Some(t) = crate::arrays::static_result_type(name) {
        return t;
    }
    if let Some(t) = crate::fts::result_type(name) {
        return t;
    }
    if let Some(t) = crate::validators::result_type(name) {
        return t;
    }
    if let Some(t) = crate::xml::result_type(name) {
        return t;
    }
    if let Some(t) = crate::jsonops::result_type(name) {
        return t;
    }
    if let Some(t) = crate::mathfn::result_type(name) {
        return t;
    }
    if let Some(t) = crate::snapshots::result_type(name) {
        return t;
    }
    if crate::trgm::is_function(name) {
        if let Some(t) = crate::trgm::result_type(name) {
            return t;
        }
    }
    if let Some(t) = crate::pgcrypto::result_type(name) {
        return t;
    }
    if let Some(t) = crate::vector::result_type(name) {
        return t;
    }
    if let Some(t) = crate::geom::result_type(name) {
        return t;
    }
    match name {
        "gen_random_uuid" | "uuid_generate_v4" => "uuid",
        "random" => "float8",
        "length" | "char_length" | "character_length" | "octet_length" | "bit_length"
        | "strpos" | "position" | "ascii" | "get_byte" => "int4",
        "abs" | "ceil" | "ceiling" | "floor" | "round" | "trunc" | "mod" | "div" => "numeric",
        "sqrt" | "exp" | "ln" | "log" | "log10" | "power" | "pow" | "sign" => "float8",
        "scale" | "min_scale" => "int4",
        "current_schema" | "current_database" | "current_user" | "session_user"
        | "pg_client_encoding" => "name",
        "current_schemas" => "name[]",
        "inet_client_addr" | "inet_server_addr" => "inet",
        "inet_client_port" | "inet_server_port" => "int4",
        "char" => crate::QUOTED_CHAR,
        "trim_scale" => "numeric",
        "numeric_send" => "bytea",
        "starts_with" => "bool",
        n if n.starts_with("pg_") && n.ends_with("_is_visible") => "bool",
        "pg_relation_is_publishable" | "pg_column_is_updatable" | "pg_is_other_temp_schema" => {
            "bool"
        }
        "pg_relation_is_updatable" => "int4",
        "pg_settings_get_flags" => "text[]",
        "pg_get_userbyid" | "getdatabaseencoding" | "pg_encoding_to_char" => "name",
        "pg_char_to_encoding" => "int4",
        "pg_get_function_sqlbody" | "oidvectortypes" => "text",
        "to_number" => "numeric",
        "jsonb_path_exists"
        | "jsonb_path_match"
        | "jsonb_path_exists_tz"
        | "jsonb_path_match_tz"
        | "is_normalized"
        | "regexp_like" => "bool",
        "regexp_count" | "regexp_instr" => "int4",
        "regexp_substr" => "text",
        "jsonb_path_query_first"
        | "jsonb_path_query_array"
        | "jsonb_path_query_first_tz"
        | "jsonb_path_query_array_tz" => "jsonb",
        "acldefault" => "aclitem[]",
        "pg_encoding_max_length" => "int4",
        "makeaclitem" => "aclitem",
        "lpad" | "rpad" | "to_hex" | "cash_words" | "translate" | "overlay" | "quote_literal"
        | "quote_nullable" | "unistr" | "convert_from" | "normalize" => "text",
        "regexp_split_to_array" => "text[]",
        "set_byte" | "decode" => "bytea",
        "now"
        | "transaction_timestamp"
        | "statement_timestamp"
        | "clock_timestamp"
        | "pg_postmaster_start_time"
        | "pg_conf_load_time" => "timestamptz",
        "st_geomfromgeojson" | "st_geomfromtext" | "st_geomfromewkt" => "geometry",
        "st_srid" => "int4",
        "hstore" | "delete" => "hstore",
        "akeys" | "avals" => "text[]",
        "exist" | "defined" => "bool",
        "hstore_to_json" => "json",
        "hstore_to_jsonb" => "jsonb",
        _ => "text",
    }
}

/// 64 random bits. `RandomState` is seeded from the operating system once per
/// process and stepped for every instance, so each call hashes to a fresh,
/// unpredictable value without a dependency on a random-number crate.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.finish()
}

/// `similar_escape_internal`: a SQL `SIMILAR TO` pattern as an anchored
/// POSIX regex. `%` is `.*`, `_` is `.`, `(` is non-capturing, the regex
/// metacharacters `\ . ^ $` are escaped, a bracket expression passes through,
/// and escape-double-quotes split the pattern into its three SUBSTRING parts.
fn similar_escape(pattern: &str, escape: Option<&str>) -> Result<String> {
    let esc: Option<char> = match escape {
        None => Some('\\'),
        Some("") => None,
        Some(e) => {
            if e.chars().count() > 1 {
                return Err(Error::Sqlstate("22025", "invalid escape string".into()));
            }
            e.chars().next()
        }
    };
    let mut r = String::from("^(?:");
    let mut after = false;
    let mut nquotes = 0;
    let mut depth = 0;
    let mut pos = 0;
    for c in pattern.chars() {
        if after {
            if c == '"' && depth < 1 {
                match nquotes {
                    0 => r.push_str("){1,1}?("),
                    1 => r.push_str("){1,1}(?:"),
                    _ => {
                        return Err(Error::Sqlstate(
                            "2200C",
                            "SQL regular expression may not contain more than two escape-double-quote separators"
                                .into(),
                        ))
                    }
                }
                nquotes += 1;
            } else {
                r.push('\\');
                r.push(c);
                pos = 3;
            }
            after = false;
        } else if Some(c) == esc {
            after = true;
        } else if depth > 0 {
            if c == '\\' {
                r.push('\\');
            }
            r.push(c);
            if c == ']' && pos > 2 {
                depth -= 1;
            } else if c == '[' {
                depth += 1;
                pos = 3;
            } else if c == '^' {
                pos += 1;
            } else {
                pos = 3;
            }
        } else if c == '[' {
            r.push(c);
            depth = 1;
            pos = 1;
        } else if c == '%' {
            r.push_str(".*");
        } else if c == '_' {
            r.push('.');
        } else if c == '(' {
            r.push_str("(?:");
        } else if matches!(c, '\\' | '.' | '^' | '$') {
            r.push('\\');
            r.push(c);
        } else {
            r.push(c);
        }
    }
    r.push_str(")$");
    Ok(r)
}

/// `pg_size_pretty(bigint | numeric)`, PostgreSQL 14's rule: bytes below
/// 10 kB, then each unit while the value stays under 20 of it (with a half
/// unit of rounding carried in one spare bit), up to TB.
fn size_pretty(v: &Bson) -> Result<Bson> {
    let size: i128 = match v {
        Bson::Int32(i) => i128::from(*i),
        Bson::Int64(i) => i128::from(*i),
        Bson::Double(d) => *d as i128,
        other => crate::value_text(other)
            .split('.')
            .next()
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| Error::InvalidText("invalid size".into()))?,
    };
    let limit: i128 = 10 * 1024;
    let limit2 = limit * 2 - 1;
    let half_rounded = |x: i128| (x + if x < 0 { -1 } else { 1 }) / 2;
    if size.abs() < limit {
        return Ok(Bson::String(format!("{size} bytes")));
    }
    let mut s = size >> 9;
    for unit in ["kB", "MB", "GB"] {
        if s.abs() < limit2 {
            return Ok(Bson::String(format!("{} {unit}", half_rounded(s))));
        }
        s >>= 10;
    }
    Ok(Bson::String(format!("{} TB", half_rounded(s))))
}

/// `pg_size_bytes(text)`: a number, then optionally `bytes` / `kB` / `MB` /
/// `GB` / `TB` (any case, 1024-based).
fn size_bytes(text: &str) -> Result<Bson> {
    let t = text.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let invalid = || Error::Sqlstate("22023", format!("invalid size: \"{text}\""));
    let value: f64 = num.trim().parse().map_err(|_| invalid())?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "bytes" => 1.0,
        "kb" => 1024.0,
        "mb" => 1024.0 * 1024.0,
        "gb" => 1024.0 * 1024.0 * 1024.0,
        "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => {
            return Err(Error::Sqlstate(
                "22023",
                format!("invalid size: \"{text}\""),
            ))
        }
    };
    Ok(Bson::Int64((value * mult) as i64))
}

/// `pg_column_size(value)`: the bytes the value's datum takes -- a short
/// varlena (under 127 bytes) carries a 1-byte header, a longer one 4.
/// The marker on `pg_column_size`'s second (internal) argument that names
/// a stored column's declared type.
pub(crate) const STORED_SIZE_MARK: &str = "\u{1f}stored:";

fn column_size(v: &Bson) -> Bson {
    match v {
        Bson::Null => Bson::Null,
        Bson::Boolean(_) => Bson::Int32(1),
        Bson::Int32(_) => Bson::Int32(4),
        Bson::Int64(_) | Bson::Double(_) | Bson::DateTime(_) => Bson::Int32(8),
        other => {
            let n = crate::value_text(other).len();
            Bson::Int32(if n < 127 { n + 1 } else { n + 4 } as i32)
        }
    }
}

/// PostgreSQL's encoding ids (`pg_enc`), in id order.
pub(crate) const PG_ENCODINGS: &[&str] = &[
    "SQL_ASCII",
    "EUC_JP",
    "EUC_CN",
    "EUC_KR",
    "EUC_TW",
    "EUC_JIS_2004",
    "UTF8",
    "MULE_INTERNAL",
    "LATIN1",
    "LATIN2",
    "LATIN3",
    "LATIN4",
    "LATIN5",
    "LATIN6",
    "LATIN7",
    "LATIN8",
    "LATIN9",
    "LATIN10",
    "WIN1256",
    "WIN1258",
    "WIN866",
    "WIN874",
    "KOI8R",
    "WIN1251",
    "WIN1252",
    "ISO_8859_5",
    "ISO_8859_6",
    "ISO_8859_7",
    "ISO_8859_8",
    "WIN1250",
    "WIN1253",
    "WIN1254",
    "WIN1255",
    "WIN1257",
    "KOI8U",
    "SJIS",
    "BIG5",
    "GBK",
    "UHC",
    "GB18030",
    "JOHAB",
    "SHIFT_JIS_2004",
];

fn oid_argument(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        other => crate::regclass_oid(other),
    }
}

/// An expression's `'name'::regclass` constants and casts to user types as
/// ruleutils prints them: the relation or type qualified while its schema is
/// off the search path, as pg_dump sets it (`nextval('public.c_id_seq'::
/// regclass)`, `'ok'::public.mood`); a `pg_catalog` relation always bare.
pub(crate) fn regclass_constants_visible(sql: &str) -> String {
    use pg_query::protobuf::Token;
    if !sql.contains("::") {
        return sql.to_string();
    }
    let Ok(scan) = pg_query::scan(sql) else {
        return sql.to_string();
    };
    let t = scan.tokens;
    let text = |i: usize| &sql[t[i].start as usize..t[i].end as usize];
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    for i in 0..t.len() {
        // `::mood`: a user type, named as it is visible.
        if i > 0 && text(i - 1) == "::" && t[i].token == Token::Ident as i32 {
            let name = text(i);
            let qualified = i + 2 < t.len() && text(i + 1) == ".";
            // Looked up by its stored name, whatever the path: the text names
            // the type the expression was written with.
            let user = !qualified
                && crate::pgtypes::oid_of_name(name).is_none()
                && crate::user_type_or_array_oid(&crate::pgtypes::user_type_key(name)).is_some();
            if user {
                out.push_str(&sql[cursor..t[i].start as usize]);
                out.push_str(&crate::schemas::visible_name(name));
                cursor = t[i].end as usize;
            } else if qualified && t[i + 2].token == Token::Ident as i32 {
                let key = format!("{name}.{}", text(i + 2));
                if crate::user_type_or_array_oid(&key).is_some() {
                    out.push_str(&sql[cursor..t[i].start as usize]);
                    out.push_str(&crate::schemas::visible_name(&key));
                    cursor = t[i + 2].end as usize;
                }
            }
            continue;
        }
        let cast = t[i].token == Token::Sconst as i32
            && i + 2 < t.len()
            && text(i + 1) == "::"
            && text(i + 2).eq_ignore_ascii_case("regclass");
        if !cast {
            continue;
        }
        let lit = text(i);
        let name = lit[1..lit.len() - 1].replace("''", "'");
        if name.contains('"') || crate::is_pg_catalog_relation(&name) {
            continue;
        }
        let shown = crate::schemas::visible_name(&name);
        out.push_str(&sql[cursor..t[i].start as usize]);
        out.push_str(&quote_literal(&shown));
        cursor = t[i].end as usize;
    }
    out.push_str(&sql[cursor..]);
    out
}

#[cfg(test)]
mod pg_regex_source_tests {
    use super::pg_regex_source;

    /// The spelled-out class escapes match exactly what the `regex` crate's
    /// own Unicode classes match, so no path that compiles a PostgreSQL
    /// pattern changed meaning when `secantus-core` made them ASCII for
    /// mongod.
    #[test]
    fn class_escapes_keep_the_regex_crates_meaning() {
        let samples: Vec<char> = (0u32..0x3000)
            .chain([0x1f600, 0x200d, 0x2028, 0xff10, 0xfeff])
            .filter_map(char::from_u32)
            .collect();
        for pattern in [
            r"^\w$",
            r"^\W$",
            r"^\d$",
            r"^\D$",
            r"^\s$",
            r"^\S$",
            r"^[\w]$",
            r"^[^\w-]$",
            r"^[\d\s]$",
            r"^[x\W]$",
        ] {
            let own = regex::Regex::new(pattern).unwrap();
            let spelled = regex::Regex::new(&pg_regex_source(pattern)).unwrap();
            for c in &samples {
                let s = c.to_string();
                assert_eq!(
                    own.is_match(&s),
                    spelled.is_match(&s),
                    "{pattern} on U+{:04X}",
                    *c as u32
                );
            }
        }
    }
}
