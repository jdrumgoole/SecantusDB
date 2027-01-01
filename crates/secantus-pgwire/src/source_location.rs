//! Where PostgreSQL raises an error: the C file, line and function its
//! ErrorResponse names (fields F, L and R), which clients read. pgjdbc knows
//! a stale plan by its routine, and feathers-knex takes an error without one
//! for something other than PostgreSQL's.
//!
//! The table is what PostgreSQL 15.20 answered over this repository's SQL
//! corpora (`tools/probes/pg_error_locations.py`). Where one message is
//! raised in several places it has the one most often met. A message it does
//! not have, or that only this server sends, goes without.

static TABLE: &str = include_str!("source_locations.tsv");

pub(crate) struct Location {
    pub(crate) file: &'static str,
    pub(crate) line: usize,
    pub(crate) routine: &'static str,
}

/// The place of an error by its SQLSTATE, whether it has a position, and its
/// message.
pub(crate) fn find(code: &str, positioned: bool, message: &str) -> Option<Location> {
    if code == "P0001" {
        return Some(Location {
            file: "pl_exec.c",
            line: 3911,
            routine: "exec_stmt_raise",
        });
    }
    let message = template(message);
    // A bound value's error has no position where a literal's has one.
    let other = if positioned { "-" } else { "P" };
    let own = if positioned { "P" } else { "-" };
    let row = |position: &str| {
        // Sorted by SQLSTATE, so a code's rows stand together.
        let from = first_row_from(code);
        TABLE[from..]
            .lines()
            .take_while(|l| l.starts_with(code))
            .find_map(|l| {
                let mut f = l.split('\t').skip(1);
                (f.next()? == position && f.next()? == message).then_some(())?;
                Some(Location {
                    file: f.next()?,
                    line: f.next()?.parse().ok()?,
                    routine: f.next()?,
                })
            })
    };
    row(own).or_else(|| row(other))
}

/// The offset of the first row whose SQLSTATE is not below `code`.
fn first_row_from(code: &str) -> usize {
    let line_start = |at: usize| TABLE[..at].rfind('\n').map_or(0, |n| n + 1);
    let (mut low, mut high) = (0, TABLE.len());
    while low < high {
        let mid = (low + high) / 2;
        let mid = (0..=mid)
            .rev()
            .find(|i| TABLE.is_char_boundary(*i))
            .unwrap_or(0);
        let start = line_start(mid);
        if TABLE[start..].get(..5).is_some_and(|c| c < code) {
            low = TABLE[start..]
                .find('\n')
                .map_or(TABLE.len(), |n| start + n + 1);
        } else {
            high = start;
        }
    }
    low
}

/// The message without the names in it, as the probe writes it: what is
/// quoted is `%`, a number `#`.
fn template(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if (c == '"' || c == '\'')
            && let Some(end) = after.find(c)
        {
            out.push('%');
            rest = &after[end + 1..];
            continue;
        }
        if c.is_ascii_digit() {
            out.push('#');
            rest = after.trim_start_matches(|d: char| d.is_ascii_digit());
            continue;
        }
        out.push(c);
        rest = after;
    }
    for kind in [
        "function",
        "column",
        "operator",
        "procedure",
        "aggregate",
        "type",
    ] {
        if !out.strip_prefix(kind).is_some_and(|o| o.starts_with(' ')) {
            continue;
        }
        for end in ["does not exist", "already exists", "is not unique"] {
            if out.strip_suffix(end).is_some_and(|o| o.ends_with(' ')) {
                return format!("{kind} % {end}");
            }
        }
    }
    for head in ["operator does not exist: ", "operator is not unique: "] {
        if out.starts_with(head) {
            return format!("{head}%");
        }
    }
    for head in ["permission denied for ", "must be owner of "] {
        if let Some((what, _)) = out.strip_prefix(head).and_then(|o| o.split_once(' ')) {
            return format!("{head}{what} %");
        }
    }
    for head in ["value for domain ", "domain "] {
        if let Some((_, what)) = out.strip_prefix(head).and_then(|o| o.split_once(' ')) {
            return format!("{head}% {what}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_the_place_postgresql_names() {
        for (code, positioned, message, file, routine) in [
            (
                "22P02",
                true,
                "invalid input syntax for type integer: \"568225fbfe21222432e836ff\"",
                "numutils.c",
                "pg_strtoint32",
            ),
            // The same of a bound parameter, which has no position.
            (
                "22P02",
                false,
                "invalid input syntax for type integer: \"x\"",
                "numutils.c",
                "pg_strtoint32",
            ),
            (
                "42P01",
                true,
                "relation \"no such 12\" does not exist",
                "parse_relation.c",
                "parserOpenTable",
            ),
            (
                "42703",
                true,
                "column t.nosuch does not exist",
                "parse_relation.c",
                "errorMissingColumn",
            ),
            (
                "23505",
                false,
                "duplicate key value violates unique constraint \"t_pkey\"",
                "nbtinsert.c",
                "_bt_check_unique",
            ),
            (
                "42883",
                true,
                "operator does not exist: integer = text",
                "parse_oper.c",
                "op_error",
            ),
            ("P0001", false, "any text", "pl_exec.c", "exec_stmt_raise"),
        ] {
            let found = find(code, positioned, message).expect(message);
            assert_eq!((found.file, found.routine), (file, routine), "{message}");
            assert!(found.line > 0);
        }
        assert!(find("XX000", false, "a message of this server's own").is_none());
        assert!(find("ZZZZZ", false, "").is_none());
    }

    #[test]
    fn every_row_is_found_by_its_own_key() {
        let mut last = "";
        for row in TABLE.lines() {
            let f: Vec<&str> = row.split('\t').collect();
            assert_eq!(f.len(), 6, "{row}");
            assert!(last <= f[0], "{row}: out of order");
            last = f[0];
            if f[0] != "P0001" && template(f[2]) == f[2] {
                assert!(find(f[0], f[1] == "P", f[2]).is_some(), "{row}");
            }
        }
    }
}
