//! Lengths of BSON values, and an object or array as a flat list of its fields.

pub const DOUBLE: u8 = 0x01;
pub const STRING: u8 = 0x02;
pub const OBJECT: u8 = 0x03;
pub const ARRAY: u8 = 0x04;
pub const BINARY: u8 = 0x05;
pub const OBJECT_ID: u8 = 0x07;
pub const BOOL: u8 = 0x08;
pub const DATE: u8 = 0x09;
pub const CODE: u8 = 0x0d;
pub const CODE_WITH_SCOPE: u8 = 0x0f;
pub const INT32: u8 = 0x10;
pub const TIMESTAMP: u8 = 0x11;
pub const INT64: u8 = 0x12;
pub const DECIMAL: u8 = 0x13;

/// Objects nested deeper than this are not taken apart. A BSON document of the server has fewer levels.
const MAX_DEPTH: usize = 200;

fn length_at(bytes: &[u8], at: usize) -> Option<usize> {
    let raw = bytes.get(at..at.checked_add(4)?)?;
    let length = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    usize::try_from(length).ok()
}

/// The length of the text up to and with its zero byte.
fn cstring_len(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|&b| b == 0).map(|at| at + 1)
}

fn string_len(bytes: &[u8]) -> Option<usize> {
    let length = length_at(bytes, 0)?;
    let end = length.checked_add(4)?;
    (length >= 1 && *bytes.get(end - 1)? == 0).then_some(end)
}

/// The length of the payload of type `ty` that `bytes` begins with, or `None` when there is none.
pub fn payload_len(ty: u8, bytes: &[u8]) -> Option<usize> {
    let length = match ty {
        DOUBLE | DATE | TIMESTAMP | INT64 => 8,
        STRING | CODE | 0x0e => string_len(bytes)?,
        OBJECT | ARRAY => {
            let length = length_at(bytes, 0)?;
            if length < 5 || *bytes.get(length - 1)? != 0 {
                return None;
            }
            length
        }
        BINARY => length_at(bytes, 0)?.checked_add(5)?,
        0x06 | 0x0a | 0x7f | 0xff => 0,
        OBJECT_ID => 12,
        BOOL => 1,
        0x0b => {
            let pattern = cstring_len(bytes)?;
            pattern + cstring_len(&bytes[pattern..])?
        }
        0x0c => string_len(bytes)?.checked_add(12)?,
        CODE_WITH_SCOPE => {
            let length = length_at(bytes, 0)?;
            let code = string_len(bytes.get(4..length)?)?;
            let scope = payload_len(OBJECT, bytes.get(4 + code..length)?)?;
            if 4 + code + scope != length {
                return None;
            }
            length
        }
        INT32 => 4,
        DECIMAL => 16,
        _ => return None,
    };
    (length <= bytes.len()).then_some(length)
}

/// The fields of the object or array `document`: type, name and payload, each with its place in it.
/// Gives `None` once, and ends, where the bytes are no field.
struct Fields<'a> {
    document: &'a [u8],
    at: usize,
}

struct FieldAt {
    ty: u8,
    name: Span,
    payload: Span,
}

impl<'a> Fields<'a> {
    fn new(document: &'a [u8]) -> Option<Fields<'a>> {
        (payload_len(OBJECT, document)? == document.len()).then_some(Fields { document, at: 4 })
    }

    /// `Ok(None)` at the end of the document.
    fn next(&mut self) -> Result<Option<FieldAt>, ()> {
        let ty = self.document[self.at];
        if ty == 0 {
            return if self.at + 1 == self.document.len() {
                Ok(None)
            } else {
                Err(())
            };
        }
        let name = self.at + 1;
        let start = name + cstring_len(&self.document[name..]).ok_or(())?;
        let length = payload_len(ty, &self.document[start..]).ok_or(())?;
        self.at = start + length;
        if self.at >= self.document.len() {
            return Err(());
        }
        Ok(Some(FieldAt {
            ty,
            name: Span::new(name, start - 1),
            payload: Span::new(start, self.at),
        }))
    }
}

/// Whether `payload` is one whole value of type `ty`, all the way down.
pub fn is_sound(ty: u8, payload: &[u8]) -> bool {
    fn sound(ty: u8, payload: &[u8], depth: usize) -> bool {
        if payload_len(ty, payload) != Some(payload.len()) || depth > MAX_DEPTH {
            return false;
        }
        let document = match ty {
            OBJECT | ARRAY => payload,
            CODE_WITH_SCOPE => match string_len(&payload[4..]) {
                Some(code) => &payload[4 + code..],
                None => return false,
            },
            _ => return true,
        };
        let Some(mut fields) = Fields::new(document) else {
            return false;
        };
        loop {
            match fields.next() {
                Ok(None) => return true,
                Ok(Some(field)) if sound(field.ty, field.payload.of(document), depth + 1) => {}
                _ => return false,
            }
        }
    }
    sound(ty, payload, 0)
}

/// A part of a byte string.
#[derive(Clone, Copy, Debug, Default)]
pub struct Span {
    start: usize,
    end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Span {
        Span { start, end }
    }

    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn of<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        &bytes[self.start..self.end]
    }
}

/// One field of an object. An object is the list of its fields, depth first, with itself as the first.
#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub ty: u8,
    /// An object or array that is taken apart; otherwise a leaf.
    pub tree: bool,
    pub name: Span,
    pub payload: Span,
    /// The number of nodes from this one to the end of what it holds.
    pub size: usize,
    /// The number of leaves in it; 1 for a leaf.
    pub leaves: usize,
    /// It is, or holds, an empty object or array.
    pub holds_empty: bool,
}

impl Node {
    pub fn is_empty_tree(&self) -> bool {
        self.tree && self.size == 1
    }
}

/// Takes the object or array `bytes` apart into `nodes`. With `whole_arrays` an inner array is a leaf.
pub fn take_apart(ty: u8, bytes: &[u8], whole_arrays: bool, nodes: &mut Vec<Node>) -> Option<()> {
    fn walk(
        bytes: &[u8],
        parent: usize,
        base: usize,
        whole_arrays: bool,
        depth: usize,
        nodes: &mut Vec<Node>,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut fields = Fields::new(bytes)?;
        while let Some(field) = fields.next().ok()? {
            let at = nodes.len();
            let tree = field.ty == OBJECT || (field.ty == ARRAY && !whole_arrays);
            nodes.push(Node {
                ty: field.ty,
                tree,
                name: Span::new(base + field.name.start, base + field.name.end),
                payload: Span::new(base + field.payload.start, base + field.payload.end),
                size: 1,
                leaves: usize::from(!tree),
                holds_empty: false,
            });
            if tree {
                let inner = base + field.payload.start;
                let bytes = field.payload.of(bytes);
                walk(bytes, at, inner, whole_arrays, depth + 1, nodes)?;
            }
            nodes[parent].leaves += nodes[at].leaves;
            nodes[parent].holds_empty |= nodes[at].holds_empty;
        }
        nodes[parent].size = nodes.len() - parent;
        nodes[parent].holds_empty |= nodes[parent].size == 1;
        Some(())
    }
    nodes.clear();
    nodes.push(Node {
        ty,
        tree: true,
        name: Span::default(),
        payload: Span::new(0, bytes.len()),
        size: 1,
        leaves: 0,
        holds_empty: false,
    });
    walk(bytes, 0, 0, whole_arrays, 0, nodes)
}

/// Builds the document of `nodes`, whose names lie in `bytes`. `leaf` gives the type and payload of a
/// leaf by its number, or `None` when it is absent. An object left without fields is left out.
pub fn put_together<'a>(
    nodes: &[Node],
    bytes: &[u8],
    leaf: impl Fn(usize) -> Option<(u8, &'a [u8])>,
    out: &mut Vec<u8>,
) {
    struct Open {
        end: usize,
        field: usize,
        document: usize,
    }
    fn close(open: &Open, out: &mut Vec<u8>, keep: bool) {
        if out.len() == open.document + 4 && !keep {
            out.truncate(open.field);
            return;
        }
        out.push(0);
        let length = (out.len() - open.document) as u32;
        out[open.document..open.document + 4].copy_from_slice(&length.to_le_bytes());
    }

    let mut open: Vec<Open> = Vec::new();
    let mut leaves = 0;
    for (at, node) in nodes.iter().enumerate() {
        while open.last().is_some_and(|o| o.end == at) {
            let last = open.pop().expect("one is open");
            close(&last, out, false);
        }
        let field = out.len();
        if node.tree {
            if at > 0 {
                out.push(node.ty);
                out.extend_from_slice(node.name.of(bytes));
                out.push(0);
            }
            let tree = Open {
                end: at + node.size,
                field,
                document: out.len(),
            };
            out.extend_from_slice(&[0; 4]);
            if node.size == 1 {
                close(&tree, out, true);
            } else {
                open.push(tree);
            }
        } else {
            if let Some((ty, payload)) = leaf(leaves) {
                out.push(ty);
                out.extend_from_slice(node.name.of(bytes));
                out.push(0);
                out.extend_from_slice(payload);
            }
            leaves += 1;
        }
    }
    while let Some(last) = open.pop() {
        close(&last, out, open.is_empty());
    }
}
