//! Checking a compressed column (binary subtype 7): the one kind of data the server looks into
//! while it reads a key. A column is a sequence of BSON values, blocks of packed differences
//! between values, and groups of blocks that share a reference document.

/// Whether the parts of a column end exactly where its data does.
pub fn is_sound(data: &[u8]) -> bool {
    parts(data).is_some()
}

fn parts(data: &[u8]) -> Option<()> {
    let mut bson = Bson { data, at: 0 };
    let mut in_group = false;
    loop {
        let first = bson.byte()?;
        match first {
            0 if in_group => in_group = false,
            0 => return (bson.at == data.len()).then_some(()),
            0xf0..=0xf2 if !in_group => {
                bson.whole_value(0x03)?;
                in_group = true;
            }
            // A block says itself how many words it has.
            0x20..=0xef | 0xf3..=0xf6 if first & 0x0f <= 6 => {
                bson.skip(8 * ((first & 0x0f) as usize + 1))?;
            }
            0x01..=0x13 | 0x7f | 0xff => {
                (bson.byte()? == 0).then_some(())?;
                bson.whole_value(first)?;
            }
            _ => return None,
        }
    }
}

/// A place in some BSON.
struct Bson<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bson<'_> {
    fn byte(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.at = self.at.checked_add(count)?;
        (self.at <= self.data.len()).then_some(())
    }

    fn len(&mut self) -> Option<usize> {
        let bytes = self.data.get(self.at..)?.first_chunk()?;
        self.at += 4;
        usize::try_from(i32::from_le_bytes(*bytes)).ok()
    }

    fn name(&mut self) -> Option<()> {
        let len = self.data.get(self.at..)?.iter().position(|b| *b == 0)?;
        self.skip(len + 1)
    }

    fn string(&mut self) -> Option<()> {
        let len = self.len()?;
        self.skip(len)?;
        (len > 0 && self.data[self.at - 1] == 0).then_some(())
    }

    /// Start a document: where it ends.
    fn open(&mut self) -> Option<usize> {
        let start = self.at;
        let len = self.len()?;
        let end = start.checked_add(len)?;
        (len >= 5 && end <= self.data.len()).then_some(end)
    }

    /// Pass over a value of a BSON type, if it is sound. The ends of the documents it is inside
    /// of are on a list rather than on the call stack, which a hostile value could exhaust.
    fn whole_value(&mut self, bson_type: u8) -> Option<()> {
        let mut ends = Vec::new();
        self.value(bson_type, &mut ends)?;
        while let Some(end) = ends.last() {
            // Something inside may have run over the end.
            if self.at >= *end {
                return None;
            }
            match self.byte()? {
                0 if self.at == *end => {
                    ends.pop();
                }
                0 => return None,
                bson_type => {
                    self.name()?;
                    self.value(bson_type, &mut ends)?;
                }
            }
        }
        Some(())
    }

    /// Pass over a value, or only open it if it has elements.
    fn value(&mut self, bson_type: u8, ends: &mut Vec<usize>) -> Option<()> {
        match bson_type {
            0x06 | 0x0a | 0x7f | 0xff => Some(()),
            0x01 | 0x09 | 0x11 | 0x12 => self.skip(8),
            0x02 | 0x0d | 0x0e => self.string(),
            0x03 | 0x04 => {
                ends.push(self.open()?);
                Some(())
            }
            0x05 => {
                let len = self.len()?;
                let subtype = self.byte()?;
                (subtype != 7).then_some(())?;
                self.skip(len)
            }
            0x07 => self.skip(12),
            0x08 => (self.byte()? <= 1).then_some(()),
            0x0b => {
                self.name()?;
                self.name()
            }
            0x0c => {
                self.string()?;
                self.skip(12)
            }
            0x0f => {
                let end = self.open()?;
                self.string()?;
                ends.push(self.open()?);
                (ends.last() == Some(&end)).then_some(())
            }
            0x10 => self.skip(4),
            0x13 => self.skip(16),
            _ => None,
        }
    }
}
