//! mongod's nesting limit on the BSON of a request.
//!
//! mongod validates each document of a message as it parses the message and
//! refuses one nested past `maxBSONDepth` levels, before the command is looked
//! up. The walk is iterative and reads the bytes. Measured against mongod
//! 8.2.11, 2026-12-28.

/// mongod's `BSONDepth::kDefaultMaxAllowableDepth`: how many containers may be
/// nested in a document, itself not counted.
pub const MAX_BSON_DEPTH: usize = 200;

/// The fewest bytes a nested container takes: a type byte, an empty name's
/// NUL, a length and a terminator. A shorter document cannot be too deep.
const MIN_LEVEL_BYTES: usize = 7;

/// A document nested too deeply, with what mongod's message says of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooDeep {
    /// The dotted path of the container past the limit.
    pub path: String,
    /// The document's top-level `_id`, encoded as the only field of a
    /// document, when it is a scalar and was read before the deep field.
    pub id: Option<Vec<u8>>,
}

impl TooDeep {
    /// mongod's message, given the `_id` as mongod prints it.
    pub fn message(&self, id: Option<&str>) -> String {
        format!(
            "BSONObj exceeds maximum nested object depth in element with field name '{}' in {}",
            self.path,
            object_text(id)
        )
    }
}

/// How mongod names the document at fault, given its `_id` as it prints it.
pub(crate) fn object_text(id: Option<&str>) -> String {
    match id {
        Some(id) => format!("object with _id: {id}"),
        None => "object with unknown _id".to_string(),
    }
}

/// `element`, encoded, as the only field of a document.
pub(crate) fn only_field(element: &[u8]) -> Vec<u8> {
    let mut one = ((element.len() + 5) as u32).to_le_bytes().to_vec();
    one.extend_from_slice(element);
    one.push(0);
    one
}

/// A container being read: its name, and where the elements of the one around
/// it end.
struct Open<'a> {
    end: usize,
    name: &'a [u8],
}

/// What stops [`too_deep`]'s walk of `doc`, if it is nested past
/// [`MAX_BSON_DEPTH`]. Malformed bytes end the walk with `None`: the decoder
/// reads elements in the same order and stops at the same place, so it never
/// goes deeper than the walk has.
pub fn too_deep(doc: &[u8]) -> Option<TooDeep> {
    if doc.len() < MIN_LEVEL_BYTES * MAX_BSON_DEPTH {
        return None;
    }
    walk(doc)
}

fn walk(doc: &[u8]) -> Option<TooDeep> {
    let len = container_len(doc, 0, doc.len())?;
    let mut open: Vec<Open<'_>> = Vec::new();
    // The end of the innermost open container's elements (its terminator).
    let mut end = len - 1;
    let mut at = 4;
    let mut id = None;
    loop {
        if at == end {
            // Its terminator, then on with the container around it.
            at = end + 1;
            let mut closed = open.pop()?;
            // A scope is the last of its value, which closes with it.
            if closed.name == SCOPE {
                closed = open.pop()?;
            }
            end = closed.end;
            continue;
        }
        if at > end {
            return None;
        }
        let element = at;
        let kind = doc[at];
        at += 1;
        let name_end = at + doc[at..end].iter().position(|b| *b == 0)?;
        let name = &doc[at..name_end];
        at = name_end + 1;
        // Where a container this element holds begins, and the levels it is.
        let (start, levels) = match kind {
            0x03 | 0x04 => (at, 1),
            // Code with scope: its length, its code, then the scope, which
            // mongod counts as a level of its own inside the value's.
            0x0F => {
                let code = usize::try_from(super::rd_i32_checked(doc, at + 4)?).ok()?;
                (at.checked_add(8)?.checked_add(code)?, 2)
            }
            _ => {
                let size = super::value_size(kind, &doc[at..end])?;
                if open.is_empty() && name == b"_id" {
                    id = Some(only_field(&doc[element..at + size]));
                }
                at += size;
                continue;
            }
        };
        if open.len() + levels > MAX_BSON_DEPTH {
            let mut path: Vec<&[u8]> = open
                .iter()
                .map(|o| o.name)
                .filter(|n| *n != SCOPE)
                .collect();
            path.push(name);
            return Some(TooDeep {
                path: String::from_utf8_lossy(&path.join(&b'.')).into_owned(),
                id,
            });
        }
        let inner = container_len(doc, start, end)?;
        open.push(Open { end, name });
        if levels == 2 {
            open.push(Open { end, name: SCOPE });
        }
        at = start + 4;
        end = start + inner - 1;
    }
}

/// The name an open scope is kept under; no element's can hold a NUL.
const SCOPE: &[u8] = b"\0scope";

/// The declared length of the container at `start`, when it fits before `end`
/// and is terminated.
fn container_len(doc: &[u8], start: usize, end: usize) -> Option<usize> {
    let len = usize::try_from(super::rd_i32_checked(doc, start)?).ok()?;
    let last = start.checked_add(len)?;
    (len >= 5 && last <= end && doc[last - 1] == 0).then_some(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(kind: u8, name: &[u8], value: &[u8]) -> Vec<u8> {
        let mut e = vec![kind];
        e.extend_from_slice(name);
        e.push(0);
        e.extend_from_slice(value);
        e
    }

    fn document(elements: &[Vec<u8>]) -> Vec<u8> {
        let body = elements.concat();
        let mut d = ((body.len() + 5) as i32).to_le_bytes().to_vec();
        d.extend_from_slice(&body);
        d.push(0);
        d
    }

    /// `levels` containers of `kind`, the outermost the document's one field.
    fn nested(levels: usize, kind: u8, name: &[u8]) -> Vec<u8> {
        let mut d = document(&[]);
        for _ in 0..levels {
            d = document(&[element(kind, name, &d)]);
        }
        d
    }

    fn scoped(scope: &[u8]) -> Vec<u8> {
        let code = b"f\0";
        let mut v = ((8 + code.len() + scope.len()) as i32)
            .to_le_bytes()
            .to_vec();
        v.extend_from_slice(&(code.len() as i32).to_le_bytes());
        v.extend_from_slice(code);
        v.extend_from_slice(scope);
        v
    }

    #[test]
    fn two_hundred_levels_are_accepted_and_one_more_is_not() {
        for kind in [0x03, 0x04] {
            assert_eq!(too_deep(&nested(200, kind, b"a")), None);
            let deep = too_deep(&nested(201, kind, b"a")).expect("refused");
            assert_eq!(deep.path, vec!["a"; 201].join("."));
            assert_eq!(deep.id, None);
        }
    }

    #[test]
    fn a_document_of_the_smallest_containers_is_still_read() {
        // Empty names: the fewest bytes a level can take.
        assert_eq!(too_deep(&nested(200, 0x03, b"")), None);
        assert!(too_deep(&nested(201, 0x03, b"")).is_some());
    }

    #[test]
    fn a_deep_field_after_others_is_found() {
        let deep = document(&[
            element(0x03, b"first", &nested(150, 0x03, b"x")),
            element(0x0F, b"code", &scoped(&nested(150, 0x03, b"y"))),
            element(0x02, b"s", b"\x02\0\0\0v\0"),
            element(0x03, b"a", &nested(200, 0x04, b"0")),
        ]);
        let found = too_deep(&deep).expect("refused");
        assert_eq!(found.path, format!("a{}", ".0".repeat(200)));
    }

    #[test]
    fn a_scope_is_two_levels() {
        let with = |levels| document(&[element(0x0F, b"c", &scoped(&nested(levels, 0x03, b"a")))]);
        assert_eq!(too_deep(&with(198)), None);
        let found = too_deep(&with(199)).expect("refused");
        assert_eq!(found.path, format!("c{}", ".a".repeat(199)));
    }

    #[test]
    fn the_id_is_named_only_when_it_is_a_scalar_read_first() {
        let id = element(0x10, b"_id", &7i32.to_le_bytes());
        let deep = element(0x03, b"a", &nested(200, 0x03, b"a"));
        let before = too_deep(&document(&[id.clone(), deep.clone()])).expect("refused");
        assert_eq!(before.id, Some(document(std::slice::from_ref(&id))));
        let after = too_deep(&document(&[deep, id])).expect("refused");
        assert_eq!(after.id, None);
        assert!(before.message(Some("7")).ends_with("in object with _id: 7"));
        assert!(after.message(None).ends_with("in object with unknown _id"));
    }

    #[test]
    fn malformed_bytes_end_the_walk() {
        let whole = nested(300, 0x03, b"a");
        // A length that runs past the end, and a type that does not exist.
        let mut long = whole.clone();
        long[7..11].copy_from_slice(&i32::MAX.to_le_bytes());
        assert_eq!(too_deep(&long), None);
        let mut unknown = whole.clone();
        unknown[4] = 0x63;
        assert_eq!(too_deep(&unknown), None);
        for cut in 0..whole.len() {
            assert_eq!(too_deep(&whole[..cut]), None);
        }
    }

    #[test]
    fn a_million_levels_are_refused() {
        // Built from both ends: nesting through `document` would be quadratic.
        let levels = 1_000_000usize;
        let mut d = Vec::with_capacity(levels * 8 + 5);
        for left in (0..=levels).rev() {
            d.extend_from_slice(&((left * 8 + 5) as i32).to_le_bytes());
            if left > 0 {
                d.extend_from_slice(b"\x03a\0");
            }
        }
        d.resize(levels * 8 + 5, 0);
        assert!(too_deep(&d).is_some());
    }
}
