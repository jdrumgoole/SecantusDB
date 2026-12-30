use bson::Document;

use super::*;

fn int32(v: i32) -> Value {
    Value {
        ty: 0x10,
        payload: v.to_le_bytes().to_vec(),
    }
}

fn double(v: f64) -> Value {
    Value {
        ty: 0x01,
        payload: v.to_bits().to_le_bytes().to_vec(),
    }
}

fn object(v: Document) -> Value {
    let payload = crate::bsondoc::to_vec(&v).unwrap();
    Value { ty: 0x03, payload }
}

fn write(entries: &[Option<Value>]) -> Vec<u8> {
    let mut writer = Writer::new();
    push_all(&mut writer, entries);
    writer.finish()
}

fn push_all(writer: &mut Writer, entries: &[Option<Value>]) {
    for entry in entries {
        match entry {
            Some(v) => writer.push(v.element()),
            None => writer.push_missing(),
        }
    }
}

#[test]
fn small_columns_byte_by_byte() {
    let one = [0x10, 0, 1, 0, 0, 0];
    let with = |rest: &[u8]| [&one[..], rest].concat();
    assert_eq!(write(&[Some(int32(1))]), with(&[0]));
    assert_eq!(
        write(&[Some(int32(1)), Some(int32(2))]),
        with(&[0x80, 0x2e, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    assert_eq!(
        write(&[Some(int32(1)), None, Some(int32(2))]),
        with(&[0x80, 0xfd, 0xff, 0xff, 0xff, 0x0b, 0, 0, 0, 0])
    );
    assert_eq!(
        write(&[Some(double(0.0)), Some(double(1.0))]),
        [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x90, 0x2e, 0, 0, 0, 0, 0, 0, 0, 0]
    );
    let objects = [
        Some(object(bson::doc! {"a": 1})),
        Some(object(bson::doc! {"a": 2})),
    ];
    assert_eq!(
        write(&objects),
        [0xf1, 12, 0, 0, 0, 0x10, 0x61, 0, 1, 0, 0, 0, 0, 0x80, 0x0d, 0, 0, 0, 8, 0, 0, 0, 0, 0]
    );
}

#[test]
fn an_empty_column() {
    assert_eq!(Writer::new().finish(), [0]);
    assert_eq!(read_all(&[0]), Ok(vec![]));
    assert_eq!(read_all(&[]).unwrap_err().code, 378);
    let mut writer = Writer::resume(&[0]).unwrap();
    writer.push(int32(1).element());
    assert_eq!(writer.finish(), write(&[Some(int32(1))]));
}

#[test]
fn a_leaf_that_comes_after_many_missing_entries() {
    let missing = vec![None; 5_000];
    let fields: Document = (0..3_000)
        .map(|i| (format!("f{i}"), Bson::Int32(i)))
        .collect();
    let mut grown = fields.clone();
    grown.insert("last", 1);
    let mut entries = vec![Some(object(fields))];
    entries.extend_from_slice(&missing);
    entries.push(Some(object(grown)));
    let column = write(&entries);
    assert_eq!(read_all(&column).unwrap(), entries);
}

#[test]
fn wide_objects_with_absent_and_new_fields() {
    let field = |i: i32| (format!("{:03}", i * 7 % 1000), Bson::Int32(i));
    let entries: Vec<_> = (0..30)
        .map(|n| {
            let fields = (0..400).filter(|i| n == 0 || (i * 31 + n) % 5 != 0);
            let more = (400..400 + 10 * n).filter(|i| (i + n) % 3 == 0);
            Some(object(fields.chain(more).map(field).collect()))
        })
        .collect();
    assert_eq!(read_all(&write(&entries)).unwrap(), entries);
}

#[test]
fn values_that_are_none_can_only_be_repeated() {
    let odd = |ty: u8, payload: &[u8]| {
        Some(Value {
            ty,
            payload: payload.to_vec(),
        })
    };
    let entries = [
        odd(0x10, &[1]),
        odd(0x10, &[1]),
        odd(0x10, &[1, 2]),
        odd(0x03, &[9]),
        odd(0x02, &[]),
        odd(0x05, &[1]),
        odd(0x07, &[1; 3]),
    ];
    // Not a column that can be read, but no panic either.
    write(&entries);
    // A bool of another byte than 0 and 1 is kept.
    let bools = [odd(8, &[1]), odd(8, &[2]), odd(8, &[2]), odd(8, &[0])];
    assert_eq!(read_all(&write(&bools)).unwrap(), bools);
}

#[test]
fn a_hostile_run_does_not_fill_the_memory() {
    let text = vec![b'x'; 1 << 20];
    let mut column = vec![0x02, 0];
    column.extend_from_slice(&(text.len() as u32 + 1).to_le_bytes());
    column.extend_from_slice(&text);
    column.push(0);
    column.push(0x8f);
    column.extend_from_slice(&[0xff; 8].repeat(16));
    column.push(0);
    assert_eq!(read_all(&column).unwrap_err().code, 378);
    // One by one it can be read.
    assert_eq!(Reader::new(&column).unwrap().count(), 1 + 16 * 1_920);
}

#[test]
fn deep_objects() {
    let nest = |depth: usize| {
        let mut payload = object(bson::doc! {"a": 1}).payload;
        for _ in 0..depth {
            let length = payload.len() as u32 + 8;
            let mut outer = length.to_le_bytes().to_vec();
            outer.extend_from_slice(&[3, b'a', 0]);
            outer.extend_from_slice(&payload);
            outer.push(0);
            payload = outer;
        }
        Some(Value { ty: 3, payload })
    };
    for depth in [100, 10_000] {
        let entries = [nest(depth), nest(depth), nest(1)];
        let read = read_all(&write(&entries)).unwrap();
        assert_eq!(read, entries);
        assert_eq!(read[0].as_ref().unwrap().to_bson().is_some(), depth == 100);
    }
}

/// xorshift: the same numbers on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }

    fn scalar(&mut self) -> Value {
        let small = self.below(40) as i64 - 20;
        let raw = self.below(u64::MAX);
        let (ty, payload): (u8, Vec<u8>) = match self.below(16) {
            0 => return int32(small as i32),
            1 => return int32(raw as i32),
            2 => (0x12, raw.to_le_bytes().to_vec()),
            3 => (0x12, (small << self.below(60)).to_le_bytes().to_vec()),
            4 => (0x09, (small * 1_000).to_le_bytes().to_vec()),
            5 => return double(small as f64 / [1.0, 2.0, 4.0, 10.0, 1e4, 3.0][raw as usize % 6]),
            6 => return double([f64::NAN, -0.0, 9_007_199_254_740_992.0, 1e300][raw as usize % 4]),
            7 | 8 => {
                let text = "abcdefghijklmnopqrstuvwxyz";
                let text = &text[self.below(3) as usize..][..self.below(20) as usize];
                let mut payload = (text.len() as u32 + 1).to_le_bytes().to_vec();
                payload.extend_from_slice(text.as_bytes());
                payload.push(0);
                (0x02, payload)
            }
            9 => {
                let length = self.below(18) as usize;
                let mut payload = (length as u32).to_le_bytes().to_vec();
                payload.push(self.below(2) as u8);
                payload.extend((0..length).map(|_| self.below(256) as u8));
                (0x05, payload)
            }
            10 => (0x08, vec![(raw & 1) as u8]),
            11 => (0x0a, vec![]),
            12 => (
                0x07,
                (0..12).map(|i| if i == raw % 12 { 1 } else { 0 }).collect(),
            ),
            13 => (
                0x13,
                (0..16).map(|i| if i == raw % 16 { 1 } else { 0 }).collect(),
            ),
            14 => (0x11, raw.to_le_bytes().to_vec()),
            _ => (0x0b, vec![b'a' + (raw & 1) as u8, 0, 0]),
        };
        Value { ty, payload }
    }

    fn document(&mut self, depth: u64) -> Document {
        let mut document = Document::new();
        for name in ["a", "b", "c", "d"] {
            let v = match self.below(8) {
                0 | 1 => continue,
                2 if depth < 3 => Bson::Document(self.document(depth + 1)),
                3 if depth < 3 => Bson::Array(
                    self.document(depth + 1)
                        .into_iter()
                        .map(|(_, v)| v)
                        .collect(),
                ),
                4 => self.scalar().to_bson().unwrap(),
                _ => Bson::Int32(self.below(9) as i32),
            };
            document.insert(name, v);
        }
        document
    }

    /// Entries that often go on like the one before.
    fn entries(&mut self) -> Vec<Option<Value>> {
        let mut entries: Vec<Option<Value>> = Vec::new();
        let count = 1 + self.below(150);
        let mode = self.below(5);
        while (entries.len() as u64) < count {
            let entry = match (self.below(8), mode) {
                (0, _) => None,
                (1 | 2, _) if !entries.is_empty() => {
                    let last = entries[entries.len() - 1].clone();
                    let times = [1, 2, 70, 130][self.below(4) as usize];
                    entries.extend(std::iter::repeat_n(last, times));
                    continue;
                }
                (_, 0) => Some(self.scalar()),
                (_, 1 | 2) => Some(object(self.document(0))),
                (_, 3) => Some(double(self.below(5_000) as f64 / 100.0)),
                _ => Some(double(
                    self.below(9_999) as f64 / [1.0, 10.0, 7.0][self.below(3) as usize],
                )),
            };
            entries.push(entry);
        }
        entries
    }
}

#[test]
fn random_entries_come_back_and_can_be_continued() {
    let mut random = Random(7);
    for _ in 0..1_500 {
        let entries = random.entries();
        let column = write(&entries);
        assert_eq!(read_all(&column).unwrap(), entries);

        // `bytes` gives the column of the entries so far, and changes nothing.
        let part = random.below(entries.len() as u64 + 1) as usize;
        let mut writer = Writer::new();
        push_all(&mut writer, &entries[..part]);
        let first = writer.bytes();
        assert_eq!(first, write(&entries[..part]));
        push_all(&mut writer, &entries[part..]);
        assert_eq!(writer.finish(), column);

        // What is taken up keeps all entries. The bytes can differ only by a forgotten cut.
        let mut writer = Writer::resume(&first).unwrap();
        assert_eq!(writer.bytes().len(), first.len());
        push_all(&mut writer, &entries[part..]);
        assert_eq!(read_all(&writer.finish()).unwrap(), entries);
    }
}

/// Reads to the end, at most so many entries, and takes the column up when it can be read.
fn try_read(column: &[u8]) {
    let Ok(reader) = Reader::new(column) else {
        assert!(Writer::resume(column).is_err());
        return;
    };
    let mut entries = Vec::new();
    for entry in reader.take(20_000) {
        match entry {
            Ok(entry) => {
                if let Some(v) = &entry {
                    v.to_bson();
                }
                entries.push(entry);
            }
            Err(_) => {
                assert!(Writer::resume(column).is_err());
                return;
            }
        }
    }
    if entries.len() < 20_000 {
        let writer = Writer::resume(column).unwrap();
        assert_eq!(read_all(&writer.finish()).unwrap(), entries);
    }
}

#[test]
fn damaged_columns_do_no_harm() {
    let mut random = Random(99);
    for _ in 0..1_500 {
        let column = write(&random.entries());
        try_read(&column[..random.below(column.len() as u64) as usize]);
        for _ in 0..6 {
            let mut damaged = column.clone();
            for _ in 0..1 + random.below(3) {
                let at = random.below(column.len() as u64) as usize;
                damaged[at] = match random.below(3) {
                    0 => damaged[at] ^ 1 << random.below(8),
                    1 => random.below(256) as u8,
                    _ => [0, 0x80, 0x90, 0xf0, 0xf1, 0xf2, 0xff, 0x7f][random.below(8) as usize],
                };
            }
            try_read(&damaged);
        }
    }
}

#[test]
fn random_blocks_do_no_harm() {
    let mut random = Random(5);
    for _ in 0..20_000 {
        let mut column = Vec::new();
        for _ in 0..random.below(4) {
            if random.below(2) == 0 {
                let v = random.scalar();
                column.extend_from_slice(&[v.ty, 0]);
                column.extend_from_slice(&v.payload);
            }
            let blocks = random.below(3) as u8;
            column.push([0x80, 0x80, 0x90, 0xb0][random.below(4) as usize] | blocks);
            for _ in 0..=blocks {
                let word = random.below(u64::MAX) >> random.below(64) << 4;
                column.extend_from_slice(&(word | random.below(16)).to_le_bytes());
            }
        }
        column.push(0);
        try_read(&column);

        let length = random.below(60);
        let bytes: Vec<u8> = (0..length).map(|_| random.below(256) as u8).collect();
        try_read(&bytes);
    }
}
