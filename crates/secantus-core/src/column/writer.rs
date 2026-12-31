//! Writes a column entry by entry, and goes on after an existing one.

use super::number::{has_number, scale_of_control};
use super::reader::{walk, Part, Reader};
use super::section::Section;
use super::stream::Stream;
use super::value::{take_apart, Node, ARRAY, OBJECT};
use super::{Element, Error};

/// Writes a column value by value.
///
/// The elements must be valid BSON values. Bytes that are none are written as they are.
#[derive(Clone, Debug)]
pub struct Writer {
    /// What is written, and the entries outside sections.
    plain: Stream,
    /// The open section; its bytes follow those of `plain`.
    section: Option<Section>,
    /// Room for the fields of an object.
    nodes: Vec<Node>,
}

impl Default for Writer {
    fn default() -> Writer {
        Writer::new()
    }
}

impl Writer {
    pub fn new() -> Writer {
        Writer::with(Stream::new())
    }

    fn with(plain: Stream) -> Writer {
        Writer {
            plain,
            section: None,
            nodes: Vec::new(),
        }
    }

    /// A writer that goes on after an existing column.
    ///
    /// The bytes up to the last literal outside a section stay, and what follows is made anew. A
    /// double column that this would change was made elsewhere: there only the last blocks are made
    /// anew, starting on the scale they have.
    pub fn resume(column: &[u8]) -> Result<Writer, Error> {
        let mut literal_end = 0;
        let mut controls = Vec::new();
        walk(column, |part| match part {
            Part::Literal { end } => {
                literal_end = end;
                controls.clear();
            }
            Part::Control { start } => controls.push(start),
            Part::Section => {}
        })?;

        let mut reader = Reader::new(column)?;
        let mut writer = Writer::new();
        if literal_end > 0 {
            let mut last = None;
            while reader.next_element() != Some(literal_end) || last.is_none() {
                last = reader.next().ok_or_else(Error::malformed)??;
            }
            let last = last.ok_or_else(Error::malformed)?;
            let kept = column[..literal_end].to_vec();
            writer = Writer::with(Stream::after_literal(kept, last.ty, &last.payload));
        }
        for entry in &mut reader {
            writer.push_entry(entry?.as_ref().map(|v| v.element()));
            // A cut that the column does not show was forgotten when it was taken up before.
            let next = writer.plain.out.len();
            if writer.plain.cut && next + 1 < column.len() && controls.binary_search(&next).is_err()
            {
                writer.plain.cut = false;
            }
        }
        if writer.section.is_none() {
            if writer.plain.is_double() && writer.bytes() != column {
                return Writer::resume_doubles(column, &controls);
            }
            writer.plain.cut = false;
        }
        writer.settle_read();
        Ok(writer)
    }

    /// Goes on after doubles that no writer like this one wrote. `controls` are the control bytes
    /// after the last literal, at least one.
    ///
    /// The entries of the last block wait again, on its scale. When they are not enough to write a
    /// block, those of the block before wait with them, and so on, but never beyond a change of the
    /// scale. Writing a full block again may lower the scale, as ever.
    fn resume_doubles(column: &[u8], controls: &[usize]) -> Result<Writer, Error> {
        let scale_at = |&at: &usize| scale_of_control(column[at]);
        let last = controls.last().ok_or_else(Error::malformed)?;
        let scale = scale_at(last);
        let other = controls.iter().rposition(|at| scale_at(at) != scale);
        let start = controls[other.map_or(0, |i| i + 1)];

        let mut reader = Reader::new(column)?;
        while reader.next_element() != Some(start) {
            reader.next().ok_or_else(Error::malformed)??;
        }
        let mut blocks = Vec::new();
        let mut entries = Vec::new();
        loop {
            let block = reader.next_block().filter(|&at| at < column.len());
            let payload = reader.present();
            let before = (payload.to_vec(), entries.len());
            let Some(entry) = reader.next() else {
                break;
            };
            entries.push(entry?);
            blocks.extend(block.map(|at| (at, before)));
        }
        let mut writer = Writer::new();
        for (at, (payload, first)) in blocks.into_iter().rev() {
            if !has_number(&payload, scale) {
                continue;
            }
            let (kept, control) = keep_blocks(column, controls, at);
            let length = kept.len();
            let stream = Stream::after_doubles(kept, control, &payload, scale);
            writer = Writer::with(stream);
            for entry in &entries[first..] {
                writer.push_entry(entry.as_ref().map(|v| v.element()));
            }
            if writer.plain.out.len() > length {
                break;
            }
        }
        writer.plain.cut = false;
        writer.settle_read();
        Ok(writer)
    }

    fn push_entry(&mut self, entry: Option<Element<'_>>) {
        match entry {
            Some(value) => self.push(value),
            None => self.push_missing(),
        }
    }

    pub fn push(&mut self, v: Element<'_>) {
        if v.ty == OBJECT || v.ty == ARRAY {
            let mut nodes = std::mem::take(&mut self.nodes);
            let whole = take_apart(v.ty, v.payload, false, &mut nodes).is_none();
            let joined = !whole && self.push_object(&nodes, v.payload);
            self.nodes = nodes;
            if joined {
                return;
            }
        }
        self.end_section();
        self.plain.push(v.ty, v.payload);
    }

    /// Adds an object to the open section, or to a new one. False: it has no leaf, and no section
    /// takes it.
    fn push_object(&mut self, nodes: &[Node], bytes: &[u8]) -> bool {
        if let Some(section) = &mut self.section {
            if section.push(nodes, bytes) {
                return true;
            }
        }
        if nodes[0].leaves == 0 {
            return false;
        }
        self.end_section();
        self.plain.flush();
        self.plain.restart();
        self.section = Some(Section::new(nodes, bytes));
        true
    }

    pub fn push_missing(&mut self) {
        if let Some(section) = &mut self.section {
            if section.push_missing() {
                return;
            }
            self.end_section();
        }
        self.plain.push_missing();
    }

    fn end_section(&mut self) {
        if let Some(section) = self.section.take() {
            section.finish(&mut self.plain.out);
        }
    }

    /// All entries of a command are in. Matters only for [`Writer::memory`].
    pub fn settle(&mut self) {
        match &mut self.section {
            Some(section) => section.settle(),
            None => self.plain.settle(),
        }
    }

    fn settle_read(&mut self) {
        match &mut self.section {
            Some(section) => section.settle(),
            None => self.plain.settle_read(),
        }
    }

    /// The bytes that the server keeps in memory for a column in this state, without its name.
    pub fn memory(&self) -> usize {
        match &self.section {
            Some(section) => section.memory(),
            None => self.plain.memory(),
        }
    }

    /// The same for a column that was read back and to which nothing was added yet.
    pub fn read_memory(&self) -> usize {
        match &self.section {
            Some(section) => section.memory(),
            None => self.plain.read_memory(),
        }
    }

    /// The column as it would end now. The writer can go on.
    pub fn bytes(&self) -> Vec<u8> {
        self.clone().finish()
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.end_section();
        self.plain.flush();
        let mut out = self.plain.out;
        out.push(0);
        out
    }
}

/// The column up to the block at `at`, and the control byte that the next block may join.
fn keep_blocks(column: &[u8], controls: &[usize], at: usize) -> (Vec<u8>, Option<usize>) {
    let next = controls.partition_point(|&control| control < at);
    let control = controls[next - 1];
    let blocks = (at - control - 1) / 8;
    if blocks == 0 {
        let before = next.checked_sub(2).map(|i| controls[i]);
        return (column[..control].to_vec(), before);
    }
    let mut kept = column[..at].to_vec();
    kept[control] = column[control] & 0xf0 | (blocks - 1) as u8;
    (kept, Some(control))
}
