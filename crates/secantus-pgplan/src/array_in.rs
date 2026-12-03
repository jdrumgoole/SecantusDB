//! `array_in`: an array's text input, ported from PostgreSQL 15.20's
//! `arrayfuncs.c` (RP-1428).
//!
//! The steps run in PostgreSQL's order, each with its own error:
//!
//! 1. the optional dimension decoration (`[lo:hi]...=`), read with C's
//!    `atoi`;
//! 2. `ArrayCount`, a state machine over the braces that finds the
//!    dimensions and refuses a malformed literal with a DETAIL naming what
//!    is wrong (`Unexpected "," character.`), quoting the text from its
//!    first brace;
//! 3. the decoration checked against those dimensions, then
//!    `ArrayGetNItems` and `ArrayCheckBounds`;
//! 4. `ReadArrayStr`, which reads each element with its type's input, in
//!    order, placing it by its brace indexes. Its own structural checks
//!    carry no DETAIL and quote the whole text, as PostgreSQL's do.
//!
//! A structural error therefore always wins over an element's own
//! (`'{1,{2,x}}'::int[]` is `malformed array literal`, not `"x"`).

use bson::Bson;

use crate::array_assign::{check_bounds, n_items};
use crate::arrays::{bounded, MAXDIM};
use crate::{Error, Result};

/// PostgreSQL's `array_isspace`: the six ASCII whitespace characters and
/// nothing else. Rust's `char::is_whitespace` also strips U+0085 and U+00A0,
/// which PostgreSQL keeps -- a text array carrying either round-tripped to the
/// EMPTY ARRAY -- and `is_ascii_whitespace` omits the vertical tab.
pub(crate) fn array_isspace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}')
}

/// `malformed array literal: "<text>"` with PostgreSQL's DETAIL.
fn malformed(text: &str, detail: &str) -> Error {
    Error::InvalidText(format!(
        "malformed array literal: \"{text}\"\nDetail: {detail}"
    ))
}

fn too_many_dimensions(n: usize) -> Error {
    Error::Sqlstate(
        "54000",
        format!("number of array dimensions ({n}) exceeds the maximum allowed ({MAXDIM})"),
    )
}

/// C's `atoi`, which `array_in` reads a dimension bound with: `strtol`'s
/// value, saturated to a `long`, then truncated to an `int`
/// (`'[99999999999:99999999999]={1}'` has lower bound 1215752191 on 15.20,
/// and `[1-2]` is `[1]`).
fn c_atoi(s: &[char]) -> i32 {
    let (negative, digits) = match s.first() {
        Some('-') => (true, &s[1..]),
        Some('+') => (false, &s[1..]),
        _ => (false, s),
    };
    let limit = i128::from(i64::MAX) + 1;
    let mut v: i128 = 0;
    for d in digits.iter().map_while(|c| c.to_digit(10)) {
        v = (v * 10 + i128::from(d)).min(limit);
    }
    let long = if negative {
        (-v).max(i128::from(i64::MIN))
    } else {
        v.min(i128::from(i64::MAX))
    };
    // The truncation is the point: it is what the C cast does.
    #[allow(clippy::cast_possible_truncation)]
    let int = long as i64 as i32;
    int
}

/// `array_in` for `text`, whose elements use the delimiter `delim`, each
/// element (the NULL one included) read by `read`.
pub(crate) fn array_in(
    text: &str,
    delim: char,
    read: &mut dyn FnMut(Bson) -> Result<Bson>,
) -> Result<Bson> {
    let chars: Vec<char> = text.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let bound_char = |c: char| c.is_ascii_digit() || c == '-' || c == '+';
    let scan = |from: usize| {
        let mut q = from;
        while at(q).is_some_and(bound_char) {
            q += 1;
        }
        q
    };

    // The dimension decoration: one `[n]` or `[m:n]` per dimension, with
    // whitespace allowed between them but not within.
    let mut p = 0;
    let mut dim: Vec<i32> = Vec::new();
    let mut lower: Vec<i32> = Vec::new();
    loop {
        while at(p).is_some_and(array_isspace) {
            p += 1;
        }
        if at(p) != Some('[') {
            break;
        }
        p += 1;
        if dim.len() >= MAXDIM {
            return Err(too_many_dimensions(dim.len() + 1));
        }
        let mut q = scan(p);
        if q == p {
            return Err(malformed(
                text,
                "\"[\" must introduce explicitly-specified array dimensions.",
            ));
        }
        let lb = if at(q) == Some(':') {
            let lb = c_atoi(&chars[p..q]);
            p = q + 1;
            q = scan(p);
            if q == p {
                return Err(malformed(text, "Missing array dimension value."));
            }
            lb
        } else {
            1
        };
        if at(q) != Some(']') {
            return Err(malformed(text, "Missing \"]\" after array dimensions."));
        }
        let ub = c_atoi(&chars[p..q]);
        p = q + 1;
        if ub < lb {
            return Err(Error::Sqlstate(
                "2202E",
                "upper bound cannot be less than lower bound".into(),
            ));
        }
        // C int arithmetic: `[-2147483648:2147483647]` wraps to 0, which
        // then fails to match the contents.
        dim.push(ub.wrapping_sub(lb).wrapping_add(1));
        lower.push(lb);
    }

    if dim.is_empty() {
        if at(p) != Some('{') {
            return Err(malformed(
                text,
                "Array value must start with \"{\" or dimension information.",
            ));
        }
        dim = array_count(&chars[p..], delim)?;
        lower = vec![1; dim.len()];
    } else {
        if at(p) != Some('=') {
            return Err(malformed(text, "Missing \"=\" after array dimensions."));
        }
        p += 1;
        while at(p).is_some_and(array_isspace) {
            p += 1;
        }
        if at(p) != Some('{') {
            return Err(malformed(text, "Array contents must start with \"{\"."));
        }
        if array_count(&chars[p..], delim)? != dim {
            return Err(malformed(
                text,
                "Specified array dimensions do not match array contents.",
            ));
        }
    }

    let dims: Vec<i64> = dim.iter().map(|&d| i64::from(d)).collect();
    let lbs: Vec<i64> = lower.iter().map(|&l| i64::from(l)).collect();
    let nitems = n_items(&dims)?;
    check_bounds(&dims, &lbs)?;
    if nitems == 0 {
        return Ok(Bson::Array(Vec::new()));
    }
    let nitems = usize::try_from(nitems).unwrap_or(0);
    let values = read_array_str(&chars[p..], text, nitems, &dim, delim, read)?;
    let mut values = values.into_iter();
    Ok(bounded(nest(&dim, &mut values), &lbs))
}

/// `values`, row-major, as the nested array of dimensions `dim`.
fn nest(dim: &[i32], values: &mut std::vec::IntoIter<Bson>) -> Bson {
    match dim.split_first() {
        None => values.next().unwrap_or(Bson::Null),
        Some((&d, rest)) => Bson::Array((0..d).map(|_| nest(rest, values)).collect()),
    }
}

/// `ArrayParseState`, `ArrayCount`'s position in the grammar. (PostgreSQL's
/// `ARRAY_ELEM_COMPLETED` is tested but never entered, so it is left out.)
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    NoLevel,
    LevelStarted,
    ElemStarted,
    QuotedElemStarted,
    QuotedElemCompleted,
    ElemDelimited,
    LevelCompleted,
    LevelDelimited,
}

/// `ArrayCount`: the dimensions of the braced literal `s` (which starts at
/// its `{`), outermost first; none for an empty array. A malformed literal
/// is refused with the DETAIL PostgreSQL gives, quoting `s`.
fn array_count(s: &[char], delim: char) -> Result<Vec<i32>> {
    use State::*;
    let text: String = s.iter().collect();
    let fail = |detail: &str| malformed(&text, detail);
    let unexpected = |c: char| malformed(&text, &format!("Unexpected \"{c}\" character."));
    let mut nest_level = 0usize;
    let mut ndim = 1usize;
    let mut temp = [0i32; MAXDIM];
    let mut nelems = [1i32; MAXDIM];
    let mut nelems_last = [0i32; MAXDIM];
    let mut in_quotes = false;
    let mut eo_array = false;
    let mut empty_array = true;
    let mut state = NoLevel;
    let mut ptr = 0usize;
    while !eo_array {
        let mut itemdone = false;
        while !itemdone {
            if matches!(state, ElemStarted | QuotedElemStarted) {
                empty_array = false;
            }
            match s.get(ptr).copied() {
                None => return Err(fail("Unexpected end of input.")),
                Some('\\') => {
                    // An escape must follow a level start, an element start
                    // or a delimiter; either way an element has started.
                    if !matches!(
                        state,
                        LevelStarted | ElemStarted | QuotedElemStarted | ElemDelimited
                    ) {
                        return Err(unexpected('\\'));
                    }
                    if state != QuotedElemStarted {
                        state = ElemStarted;
                    }
                    if ptr + 1 < s.len() {
                        ptr += 1;
                    } else {
                        return Err(fail("Unexpected end of input."));
                    }
                }
                Some('"') => {
                    if !matches!(state, LevelStarted | QuotedElemStarted | ElemDelimited) {
                        return Err(fail("Unexpected array element."));
                    }
                    in_quotes = !in_quotes;
                    state = if in_quotes {
                        QuotedElemStarted
                    } else {
                        QuotedElemCompleted
                    };
                }
                Some('{') if !in_quotes => {
                    if !matches!(state, NoLevel | LevelStarted | LevelDelimited) {
                        return Err(unexpected('{'));
                    }
                    state = LevelStarted;
                    if nest_level >= MAXDIM {
                        return Err(too_many_dimensions(nest_level + 1));
                    }
                    temp[nest_level] = 0;
                    nest_level += 1;
                    ndim = ndim.max(nest_level);
                }
                Some('}') if !in_quotes => {
                    if !(matches!(state, ElemStarted | QuotedElemCompleted | LevelCompleted)
                        || (nest_level == 1 && state == LevelStarted))
                    {
                        return Err(unexpected('}'));
                    }
                    state = LevelCompleted;
                    if nest_level == 0 {
                        return Err(fail("Unmatched \"}\" character."));
                    }
                    nest_level -= 1;
                    if nelems_last[nest_level] != 0 && nelems[nest_level] != nelems_last[nest_level]
                    {
                        return Err(fail(
                            "Multidimensional arrays must have sub-arrays with matching dimensions.",
                        ));
                    }
                    nelems_last[nest_level] = nelems[nest_level];
                    nelems[nest_level] = 1;
                    if nest_level == 0 {
                        eo_array = true;
                        itemdone = true;
                    } else {
                        temp[nest_level - 1] += 1;
                    }
                }
                Some(c) if !in_quotes && c == delim => {
                    if !matches!(state, ElemStarted | QuotedElemCompleted | LevelCompleted) {
                        return Err(unexpected(delim));
                    }
                    state = if state == LevelCompleted {
                        LevelDelimited
                    } else {
                        ElemDelimited
                    };
                    itemdone = true;
                    // The literal starts with its `{`, so a delimiter is
                    // always inside a level.
                    nelems[nest_level.saturating_sub(1)] += 1;
                }
                Some(c) if !in_quotes && !array_isspace(c) => {
                    if !matches!(state, LevelStarted | ElemStarted | ElemDelimited) {
                        return Err(fail("Unexpected array element."));
                    }
                    state = ElemStarted;
                }
                Some(_) => {}
            }
            if !itemdone {
                ptr += 1;
            }
        }
        temp[ndim - 1] += 1;
        ptr += 1;
    }
    // Only whitespace may follow the closing brace.
    if s.get(ptr..)
        .unwrap_or_default()
        .iter()
        .any(|&c| !array_isspace(c))
    {
        return Err(fail("Junk after closing right brace."));
    }
    if empty_array {
        return Ok(Vec::new());
    }
    Ok(temp[..ndim].to_vec())
}

/// `ReadArrayStr`: the `nitems` elements of the braced literal `s`, read
/// with `read`, each at the row-major offset of its brace indexes in an
/// array of dimensions `dim` (an element no item reaches is NULL).
/// `ArrayCount` has already checked the structure, so its own checks carry
/// no DETAIL, and they quote `orig`, the whole literal.
fn read_array_str(
    s: &[char],
    orig: &str,
    nitems: usize,
    dim: &[i32],
    delim: char,
    read: &mut dyn FnMut(Bson) -> Result<Bson>,
) -> Result<Vec<Bson>> {
    let malformed = || Error::InvalidText(format!("malformed array literal: \"{orig}\""));
    let ndim = dim.len();
    // `mda_get_prod`: the stride of each dimension.
    let mut prod = vec![1i64; ndim];
    for j in (0..ndim.saturating_sub(1)).rev() {
        prod[j] = prod[j + 1] * i64::from(dim[j + 1]);
    }
    let offset = |indx: &[i64; MAXDIM]| -> i64 { (0..ndim).map(|j| indx[j] * prod[j]).sum() };
    let mut indx = [0i64; MAXDIM];
    let mut values = vec![Bson::Null; nitems];
    let mut nest_level = 0usize;
    let mut in_quotes = false;
    let mut eo_array = false;
    let mut src = 0usize;
    while !eo_array {
        let mut itemdone = false;
        let mut leadingspace = true;
        let mut hasquoting = false;
        let mut i: i64 = -1;
        let mut item = String::new();
        // The end of the item's significant text: trailing unquoted
        // whitespace is dropped.
        let mut end = 0usize;
        while !itemdone {
            match s.get(src).copied() {
                None => return Err(malformed()),
                Some('\\') => {
                    src += 1;
                    let c = s.get(src).copied().ok_or_else(malformed)?;
                    item.push(c);
                    src += 1;
                    leadingspace = false;
                    end = item.len();
                    hasquoting = true;
                }
                Some('"') => {
                    in_quotes = !in_quotes;
                    if in_quotes {
                        leadingspace = false;
                    } else {
                        end = item.len();
                    }
                    hasquoting = true;
                    src += 1;
                }
                Some('{') if !in_quotes => {
                    if nest_level >= ndim {
                        return Err(malformed());
                    }
                    nest_level += 1;
                    indx[nest_level - 1] = 0;
                    src += 1;
                }
                Some('}') if !in_quotes => {
                    if nest_level == 0 {
                        return Err(malformed());
                    }
                    if i == -1 {
                        i = offset(&indx);
                    }
                    indx[nest_level - 1] = 0;
                    nest_level -= 1;
                    if nest_level == 0 {
                        eo_array = true;
                        itemdone = true;
                    } else {
                        indx[nest_level - 1] += 1;
                    }
                    src += 1;
                }
                Some(c) if in_quotes => {
                    item.push(c);
                    src += 1;
                }
                Some(c) if c == delim => {
                    if i == -1 {
                        i = offset(&indx);
                    }
                    itemdone = true;
                    indx[ndim - 1] += 1;
                    src += 1;
                }
                Some(c) if array_isspace(c) => {
                    if !leadingspace {
                        item.push(c);
                    }
                    src += 1;
                }
                Some(c) => {
                    item.push(c);
                    src += 1;
                    leadingspace = false;
                    end = item.len();
                }
            }
        }
        item.truncate(end);
        let slot = usize::try_from(i)
            .ok()
            .filter(|&i| i < nitems)
            .ok_or_else(malformed)?;
        // An UNQUOTED `NULL` is the null element; a quoted one is the string.
        let value = if !hasquoting && item.eq_ignore_ascii_case("NULL") {
            Bson::Null
        } else {
            Bson::String(item)
        };
        values[slot] = read(value)?;
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int_array(text: &str) -> std::result::Result<Bson, String> {
        array_in(text, ',', &mut |v| Ok(v)).map_err(|e| e.to_string())
    }

    #[test]
    fn atoi_saturates_then_truncates() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(c_atoi(&chars("99999999999")), 1_215_752_191);
        assert_eq!(c_atoi(&chars("1-2")), 1);
        assert_eq!(c_atoi(&chars("-")), 0);
        assert_eq!(c_atoi(&chars("99999999999999999999999")), -1);
        assert_eq!(c_atoi(&chars("-99999999999999999999999")), 0);
    }

    #[test]
    fn details_follow_array_count() {
        let detail = |text: &str| {
            let e = int_array(text).unwrap_err();
            e.split_once("\nDetail: ").map(|(_, d)| d.to_string())
        };
        assert_eq!(
            detail("x").as_deref(),
            Some("Array value must start with \"{\" or dimension information.")
        );
        assert_eq!(
            detail("{1,}").as_deref(),
            Some("Unexpected \"}\" character.")
        );
        assert_eq!(detail("{1").as_deref(), Some("Unexpected end of input."));
        assert_eq!(
            detail("{1} x").as_deref(),
            Some("Junk after closing right brace.")
        );
        assert_eq!(
            detail("[1:2]={1}").as_deref(),
            Some("Specified array dimensions do not match array contents.")
        );
    }

    #[test]
    fn array_count_quotes_from_the_first_brace() {
        let e = int_array("[1:2]=  {1,}").unwrap_err();
        assert!(e.starts_with("malformed array literal: \"{1,}\""), "{e}");
    }

    #[test]
    fn ragged_nesting_places_by_offset() {
        // PostgreSQL 15.20: '{{1},{{2}}}'::int[] is {{{1}},{{2}}}.
        let s = |v: &str| Bson::String(v.into());
        assert_eq!(
            int_array("{{1},{{2}}}").unwrap(),
            Bson::Array(vec![
                Bson::Array(vec![Bson::Array(vec![s("1")])]),
                Bson::Array(vec![Bson::Array(vec![s("2")])]),
            ])
        );
    }
}
