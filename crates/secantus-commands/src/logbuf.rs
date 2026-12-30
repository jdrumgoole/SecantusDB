//! In-process log ring buffer surfaced through `getLog` — the Rust port of
//! `src/secantus/logbuf.py`.
//!
//! Real `mongod` keeps a bounded in-memory log accessible via
//! `db.adminCommand({getLog: "global"})`. The Rust server's `getLog` used to
//! return an empty array; this gives it a backing store the server appends to
//! (connection accepts, …) and [`crate::serverinfo::get_log`] reads. Pure
//! module — no I/O outside the in-memory deque.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use bson::spec::BinarySubtype;
use bson::{Bson, Document};

/// How many of the latest lines the log keeps and `getLog` returns: mongod's
/// ring holds 1024 and answers with 1023 of them (measured 8.2.11,
/// 2026-10-24).
pub const GET_LOG_LINES: usize = 1023;

/// How many bytes of lines, their newlines included, the log keeps: 168
/// lines of 6233 bytes, 10 of 101,233 (measured 8.2.12, 2026-12-30).
const MAX_LOG_BYTES: usize = 1024 * 1024;

/// The latest lines the log keeps whatever their size: two of 3 MB stay.
const MIN_LOG_LINES: usize = 2;

/// `maxLogSizeKB`: how much of one attribute a line shows, in KB of its
/// text; 0 is all of it. Read for every line, so it is an atomic of the
/// process, as the log itself is on mongod.
static MAX_ATTR_KB: AtomicU64 = AtomicU64::new(DEFAULT_MAX_ATTR_KB as u64);

/// mongod's `maxLogSizeKB` when nobody has set it.
pub const DEFAULT_MAX_ATTR_KB: i32 = 10;

/// Set `maxLogSizeKB`.
pub fn set_max_attr_kb(kb: i32) {
    MAX_ATTR_KB.store(u64::try_from(kb).unwrap_or(0), Ordering::Relaxed);
}

/// The tag of a startup warning, and the name of the log that keeps them.
pub const STARTUP_WARNINGS: &str = "startupWarnings";

/// One line of mongod's structured log: `{t, s, c, id, ctx, msg, attr?,
/// tags?}`.
#[derive(Clone, Debug)]
pub struct LogEntry {
    /// When the line was recorded.
    pub ts: bson::DateTime,
    /// mongod severity: `"I"` / `"W"` / `"E"` / `"D1"` ...
    pub severity: &'static str,
    /// mongod component: `"NETWORK"` / `"COMMAND"` / `"-"` (the default) ...
    pub component: &'static str,
    /// mongod's id for the message (`LOGV2(id, ...)`): 51803 is a `Slow
    /// query` line wherever it is written.
    pub id: i32,
    /// The thread that wrote it: `conn12`, `listener`, `initandlisten`.
    pub ctx: String,
    /// The message.
    pub msg: String,
    /// The message's attributes, when it has any.
    pub attr: Option<Document>,
    /// The logs the line also belongs to (`startupWarnings`).
    pub tags: Vec<&'static str>,
    /// What the line leaves out of its attributes, and their whole sizes,
    /// when one was too long to show (`maxLogSizeKB`).
    pub cut: Option<Cut>,
}

/// The `truncated` and `size` of a line with an attribute cut short.
#[derive(Clone, Debug, PartialEq)]
pub struct Cut {
    pub truncated: Document,
    pub size: Document,
}

impl LogEntry {
    /// A line at `severity`, under `component`, with mongod's `id`.
    pub fn new(
        severity: &'static str,
        component: &'static str,
        id: i32,
        ctx: impl Into<String>,
        msg: impl Into<String>,
    ) -> Self {
        LogEntry {
            ts: bson::DateTime::now(),
            severity,
            component,
            id,
            ctx: ctx.into(),
            msg: msg.into(),
            attr: None,
            tags: Vec::new(),
            cut: None,
        }
    }

    /// The line with its attributes, each cut to `maxLogSizeKB`.
    pub fn attr(mut self, attr: Document) -> Self {
        let limit = MAX_ATTR_KB.load(Ordering::Relaxed) as usize * 1024;
        let (attr, cut) = cut_attributes(attr, limit);
        self.attr = Some(attr);
        self.cut = cut;
        self
    }

    /// The line as one of the server's startup warnings, which `getLog:
    /// "startupWarnings"` returns.
    pub fn startup_warning(mut self) -> Self {
        self.tags.push(STARTUP_WARNINGS);
        self
    }

    /// The line as mongod's JSON formatter writes it, column padding
    /// included: `{"t":{"$date":"..."},"s":"I",  "c":"COMMAND",  "id":51803,
    /// "ctx":"conn8","msg":"Slow query","attr":{...}}` (measured 8.2.11,
    /// 2026-10-24: `"s"` padded to 10 columns, `"c"` to 16, `"id"` to 14).
    pub fn render(&self) -> String {
        let quoted = |s: &str| {
            Bson::String(s.to_string())
                .into_relaxed_extjson()
                .to_string()
        };
        let mut line = format!(
            "{{\"t\":{{\"$date\":\"{}\"}},",
            secantus_core::logtime::log_timestamp(self.ts.timestamp_millis())
        );
        line.push_str(&format!("{:<10}", format!("\"s\":\"{}\",", self.severity)));
        line.push_str(&format!("{:<16}", format!("\"c\":\"{}\",", self.component)));
        line.push_str(&format!("{:<14}", format!("\"id\":{},", self.id)));
        line.push_str(&format!(
            "\"ctx\":{},\"msg\":{}",
            quoted(&self.ctx),
            quoted(&self.msg)
        ));
        if let Some(attr) = &self.attr {
            line.push_str(",\"attr\":");
            line.push_str(&log_json(attr));
        }
        if !self.tags.is_empty() {
            let tags: Vec<String> = self.tags.iter().map(|t| quoted(t)).collect();
            line.push_str(&format!(",\"tags\":[{}]", tags.join(",")));
        }
        if let Some(cut) = &self.cut {
            line.push_str(&format!(
                ",\"truncated\":{},\"size\":{}",
                log_json(&cut.truncated),
                log_json(&cut.size)
            ));
        }
        line.push('}');
        line
    }
}

/// `attr` with each attribute cut to `limit` bytes of its text, and what was
/// cut. As mongod 8.2.12 does it (measured 2026-12-30): a document or an
/// array is written until a value would take its text past the limit; that
/// value and all after it are left out, the documents around it closed. The
/// line's `truncated` names the value with its type and BSON size, and how
/// many values each level left out (`omitted`); `size` has the attribute's
/// BSON size. A string attribute is cut to the limit, and nothing says so.
fn cut_attributes(attr: Document, limit: usize) -> (Document, Option<Cut>) {
    // No value's text is eight times its BSON, so most lines end here.
    let is_short = |size: usize| size.saturating_mul(8) <= limit;
    if limit == 0 || crate::bsondoc::to_vec(&attr).map_or(true, |b| is_short(b.len())) {
        return (attr, None);
    }
    let (mut truncated, mut size) = (Document::new(), Document::new());
    let attr = attr
        .into_iter()
        .map(|(name, value)| {
            let value = match value {
                Bson::String(mut s) if s.len() > limit => {
                    let mut at = limit;
                    while !s.is_char_boundary(at) {
                        at -= 1;
                    }
                    truncated.insert(
                        name.clone(),
                        bson::doc! { "type": "string", "size": s.len() as i32 },
                    );
                    s.truncate(at);
                    Bson::String(s)
                }
                whole @ (Bson::Document(_) | Bson::Array(_)) => {
                    let whole_size = value_size(&whole);
                    let (shown, cut) = cut_value(whole, &mut 1, limit);
                    if let Some(cut) = cut {
                        truncated.insert(name.clone(), cut);
                        size.insert(name.clone(), whole_size);
                    }
                    shown
                }
                other => other,
            };
            (name, value)
        })
        .collect();
    let cut = (!size.is_empty()).then_some(Cut { truncated, size });
    (attr, cut)
}

/// The BSON size of a value, without its type and name.
fn value_size(value: &Bson) -> i32 {
    let mut doc = Document::new();
    doc.insert("", value.clone());
    // The document's length and end, the value's type and its empty name.
    crate::bsondoc::to_vec(&doc).map_or(0, |b| b.len() as i32 - 7)
}

/// The length of a value's text in the log.
fn text_len(value: &Bson) -> usize {
    let mut doc = Document::new();
    doc.insert("", value.clone());
    log_json(&doc).len() - "{\"\":}".len()
}

/// [`cut_attributes`] for one document or array, whose opening brace is
/// already counted in `written`: what is shown of it, and its part of
/// `truncated`.
fn cut_value(value: Bson, written: &mut usize, limit: usize) -> (Bson, Option<Document>) {
    let is_array = matches!(value, Bson::Array(_));
    let fields: Vec<(String, Bson)> = match value {
        Bson::Document(d) => d.into_iter().collect(),
        Bson::Array(a) => a
            .into_iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        other => return (other, None),
    };
    let count = fields.len();
    let mut shown: Vec<(String, Bson)> = Vec::new();
    let mut cut = None;
    for (at, (name, value)) in fields.into_iter().enumerate() {
        let before = *written;
        *written += usize::from(at > 0);
        if !is_array {
            *written += text_len(&Bson::String(name.clone())) + 1;
        }
        let nested = matches!(value, Bson::Document(_) | Bson::Array(_));
        let (part, inner, left_out) = if nested {
            *written += 1;
            let (part, inner) = cut_value(value, written, limit);
            (Some(part), inner, count - at - 1)
        } else {
            *written += text_len(&value);
            if *written <= limit {
                (Some(value), None, 0)
            } else {
                *written = before;
                let what = bson::doc! {
                    "type": secantus_core::query::bson_type_name(&value),
                    "size": value_size(&value),
                };
                (None, Some(what), count - at)
            }
        };
        if let Some(part) = part {
            shown.push((name.clone(), part));
        }
        if let Some(inner) = inner {
            let mut truncated = Document::new();
            truncated.insert(name, inner);
            let mut here = bson::doc! {"truncated": truncated};
            if left_out > 0 {
                here.insert("omitted", left_out as i64);
            }
            cut = Some(here);
            break;
        }
    }
    *written += 1;
    let shown = if is_array {
        Bson::Array(shown.into_iter().map(|(_, v)| v).collect())
    } else {
        Bson::Document(shown.into_iter().collect())
    };
    (shown, cut)
}

/// A document as mongod's log writes it: relaxed Extended JSON, except that
/// a UUID is `{"$uuid": "..."}` and a double with no fraction is written
/// without one (`"priority":1` for a member's double 1.0, 8.2.11 measured
/// 2026-12-16; relaxed Extended JSON would write `1.0`).
pub fn log_json(doc: &Document) -> String {
    fn uuids(v: &Bson) -> Bson {
        match v {
            Bson::Binary(b) if b.subtype == BinarySubtype::Uuid && b.bytes.len() == 16 => {
                let h: String = b.bytes.iter().map(|x| format!("{x:02x}")).collect();
                let text = format!(
                    "{}-{}-{}-{}-{}",
                    &h[0..8],
                    &h[8..12],
                    &h[12..16],
                    &h[16..20],
                    &h[20..32]
                );
                let mut d = Document::new();
                d.insert("$uuid", text);
                Bson::Document(d)
            }
            Bson::Document(d) => {
                Bson::Document(d.iter().map(|(k, v)| (k.clone(), uuids(v))).collect())
            }
            Bson::Array(a) => Bson::Array(a.iter().map(uuids).collect()),
            Bson::Double(f) if f.fract() == 0.0 && f.abs() < 1e15 => Bson::Int64(*f as i64),
            other => other.clone(),
        }
    }
    uuids(&Bson::Document(doc.clone()))
        .into_relaxed_extjson()
        .to_string()
}

/// The latest lines, within a number of lines and of bytes.
#[derive(Default)]
struct Ring {
    /// Each line with the length of its text, its newline included.
    lines: VecDeque<(usize, LogEntry)>,
    bytes: usize,
}

impl Ring {
    fn push(&mut self, entry: LogEntry, capacity: usize) {
        let len = entry.render().len() + 1;
        self.bytes += len;
        self.lines.push_back((len, entry));
        while self.lines.len() > capacity
            || (self.bytes > MAX_LOG_BYTES && self.lines.len() > MIN_LOG_LINES)
        {
            let Some((len, _)) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= len;
        }
    }
}

/// Thread-safe bounded ring buffer of [`LogEntry`]; older entries are dropped
/// when the buffer is full. Poison-tolerant so a panicked writer can't wedge it.
pub struct LogBuffer {
    entries: Mutex<Ring>,
    /// The lines tagged [`STARTUP_WARNINGS`]. mongod keeps them in a log of
    /// their own, so later lines never push them out (measured 8.2.11,
    /// 2026-11-30: both were still there after 7214 lines).
    startup_warnings: Mutex<Ring>,
    capacity: usize,
    /// Every line ever written: `getLog`'s `totalLinesWritten`.
    written: AtomicU64,
}

impl LogBuffer {
    /// A buffer with the default capacity.
    pub fn new() -> Self {
        Self::with_capacity(GET_LOG_LINES)
    }

    /// A buffer retaining at most `capacity` entries (clamped to `>= 1`).
    pub fn with_capacity(capacity: usize) -> Self {
        LogBuffer {
            entries: Mutex::default(),
            startup_warnings: Mutex::default(),
            capacity: capacity.max(1),
            written: AtomicU64::new(0),
        }
    }

    /// Append one line.
    pub fn log(&self, entry: LogEntry) {
        if entry.tags.contains(&STARTUP_WARNINGS) {
            self.startup_warnings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(entry.clone(), self.capacity);
        }
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry, self.capacity);
        self.written.fetch_add(1, Ordering::Relaxed);
    }

    /// How many lines have ever been written.
    pub fn total_written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// The most recent `n` entries (oldest-first); `None` = all.
    pub fn tail(&self, n: Option<usize>) -> Vec<LogEntry> {
        let q = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let skip = n.map_or(0, |n| q.lines.len().saturating_sub(n));
        q.lines.iter().skip(skip).map(|(_, e)| e.clone()).collect()
    }

    /// The startup warnings (oldest-first), however many lines followed them.
    pub fn startup_warnings(&self) -> Vec<LogEntry> {
        let w = self
            .startup_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        w.lines.iter().map(|(_, e)| e.clone()).collect()
    }

    /// Number of retained entries.
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lines
            .len()
    }

    /// Whether the buffer holds no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_and_tail_are_oldest_first() {
        let buf = LogBuffer::new();
        buf.log(LogEntry::new("I", "NETWORK", 1, "conn1", "one"));
        buf.log(LogEntry::new("I", "NETWORK", 1, "conn1", "two"));
        let all = buf.tail(None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].msg, "one");
        assert_eq!(all[1].msg, "two");
        assert_eq!(buf.tail(Some(1)).len(), 1);
        assert_eq!(buf.tail(Some(1))[0].msg, "two");
    }

    #[test]
    fn capacity_drops_oldest() {
        let buf = LogBuffer::with_capacity(2);
        for msg in ["a", "b", "c"] {
            buf.log(LogEntry::new("I", "NETWORK", 1, "conn1", msg));
        }
        assert_eq!(buf.total_written(), 3);
        let all = buf.tail(None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].msg, "b");
        assert_eq!(all[1].msg, "c");
    }

    /// mongod 8.2.12's lines for these commands, measured 2026-12-30.
    #[test]
    fn a_long_attribute_is_cut_where_mongod_cuts_it() {
        use bson::doc;
        let cut = |command: Document| {
            let (attr, cut) = cut_attributes(doc! {"command": command}, 10 * 1024);
            (log_json(&attr).len() - r#"{"command":}"#.len(), cut)
        };
        let find = |n: usize| doc! {"find": "c", "filter": {"x": "g".repeat(n)}, "limit": 1};
        assert_eq!(cut(find(10_201)), (10_241, None));
        let (len, cut_at_limit) = cut(find(10_202));
        assert_eq!(len, 10_232);
        assert_eq!(
            cut_at_limit.unwrap().truncated,
            doc! {"command": {"truncated": {"limit": {"type": "int", "size": 4_i32}}, "omitted": 1_i64}}
        );
        let ints: Vec<i32> = (0..5000).collect();
        let (_, c) = cut(doc! {"find": "c", "filter": {"x": {"$in": ints}}, "limit": 1});
        assert_eq!(
            c.unwrap().truncated,
            doc! {"command": {"truncated": {"filter": {"truncated": {"x": {"truncated": {
                "$in": {"truncated": {"2263": {"type": "int", "size": 4_i32}}, "omitted": 2737_i64}
            }}}}}, "omitted": 1_i64}}
        );
        let (attr, none) = cut_attributes(doc! {"errMsg": "é".repeat(9000)}, 10 * 1024);
        assert_eq!(attr.get_str("errMsg").unwrap().len(), 10 * 1024);
        assert!(none.is_none());
    }

    #[test]
    fn the_ring_keeps_a_megabyte_and_at_least_two_lines() {
        let buf = LogBuffer::new();
        let line = |n: usize| LogEntry::new("I", "COMMAND", 1, "conn1", "m".repeat(n));
        for _ in 0..300 {
            buf.log(line(6000));
        }
        let kept = buf.tail(None);
        let bytes: usize = kept.iter().map(|e| e.render().len() + 1).sum();
        assert!(
            bytes <= MAX_LOG_BYTES && bytes + 7000 > MAX_LOG_BYTES,
            "{bytes}"
        );
        for _ in 0..3 {
            buf.log(line(3_000_000));
        }
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.total_written(), 303);
    }

    /// RM-305: mongod keeps its startup warnings apart from the global log.
    #[test]
    fn startup_warnings_outlive_the_global_ring() {
        let buf = LogBuffer::with_capacity(2);
        buf.log(LogEntry::new("W", "CONTROL", 22120, "initandlisten", "w").startup_warning());
        for msg in ["a", "b", "c"] {
            buf.log(LogEntry::new("I", "NETWORK", 1, "conn1", msg));
        }
        assert!(buf.tail(None).iter().all(|e| e.id != 22120));
        let kept = buf.startup_warnings();
        assert_eq!(kept.len(), 1);
        assert!(kept[0]
            .render()
            .ends_with("\"msg\":\"w\",\"tags\":[\"startupWarnings\"]}"));
    }

    /// mongod 8.2.11's padding, measured 2026-10-24.
    #[test]
    fn renders_as_mongod_s_formatter_does() {
        let mut doc = bson::Document::new();
        doc.insert(
            "id",
            bson::Binary {
                subtype: BinarySubtype::Uuid,
                bytes: vec![0x11; 16],
            },
        );
        let line = LogEntry::new("I", "WRITE", 51803, "conn8", "Slow query")
            .attr(bson::doc! {"type": "update", "lsid": doc})
            .render();
        let after_t = &line[line.find("},").unwrap() + 2..];
        assert!(
            after_t.starts_with(
                "\"s\":\"I\",  \"c\":\"WRITE\",    \"id\":51803,   \"ctx\":\"conn8\",\"msg\":\"Slow query\","
            ),
            "{line}"
        );
        assert!(
            line.ends_with(
                "\"attr\":{\"type\":\"update\",\"lsid\":{\"id\":{\"$uuid\":\"11111111-1111-1111-1111-111111111111\"}}}}"
            ),
            "{line}"
        );
    }
}
