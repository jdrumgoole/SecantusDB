//! mongod's FTDC archive: the samples written to `<dbpath>/diagnostic.data`
//! (RM-417), in mongod's own file format, so its decoders read them.
//!
//! A file is a run of BSON documents, each `{_id: <date>, type: <n>, ...}`
//! (measured on 8.2.11, 2026-11-14):
//!
//! - `type: 0`, metadata, `doc: {start, buildInfo, getCmdLineOpts,
//!   hostInfo, end}`: the first document of every file;
//! - `type: 2`, periodic metadata, `count: <n>, doc: {start, getParameter,
//!   getClusterParameter, end}`: the first of each file (`count: 0`) whole,
//!   each later one only what changed since (`changes`). It is captured
//!   after the first sample and then every
//!   `diagnosticDataCollectionMetadataCaptureFrequency` samples, a new
//!   frequency counting from the next capture and a new file not moving
//!   the next one; a capture that finds no change writes nothing (measured
//!   on 8.2.11, 2026-11-30, RM-690);
//! - `type: 1`, a metric chunk, `data: BinData(0)`: a little-endian `u32`
//!   of the uncompressed length, then the zlib of the chunk's first sample
//!   (the reference document), a `u32` count of the metrics extracted from
//!   it, a `u32` count of the samples after it, and the samples as deltas,
//!   metric by metric, each an unsigned LEB128 varint, a run of zero deltas
//!   written as `0` and the run's length less one (`FTDCCompressor`).
//!
//! A chunk ends when it holds `diagnosticDataCollectionSamplesPerChunk`
//! samples or a sample's shape differs from its reference document. Every
//! `diagnosticDataCollectionSamplesPerInterimUpdate` samples the chunk so far
//! is rewritten to `metrics.interim`, which the next start copies into its
//! new file. A file past `diagnosticDataCollectionFileSizeMB` is closed, the
//! oldest files are removed while the directory is past
//! `diagnosticDataCollectionDirectorySizeMB`, and `metrics.<UTC time>-<n>` is
//! opened at once.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use bson::{doc, spec::BinarySubtype, Binary, Bson, DateTime, Document};

/// The interim file's name.
pub const INTERIM: &str = "metrics.interim";

/// The writer's limits, from the server's parameters.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub samples_per_chunk: usize,
    pub samples_per_interim: usize,
    pub file_bytes: u64,
    pub directory_bytes: u64,
    pub samples_per_capture: u64,
}

impl Limits {
    /// The limits `params` set now, mongod's defaults without them.
    pub fn from_params(params: Option<&crate::params::ServerParams>) -> Self {
        let n =
            |name, default: i64| params.map_or(default, |p| p.number(name, default)).max(1) as u64;
        Self {
            samples_per_chunk: n(SAMPLES_PER_CHUNK, 300) as usize,
            samples_per_interim: n(SAMPLES_PER_INTERIM, 10) as usize,
            file_bytes: n(FILE_SIZE_MB, 10) * 1024 * 1024,
            directory_bytes: n(DIRECTORY_SIZE_MB, 250) * 1024 * 1024,
            samples_per_capture: n(CAPTURE_FREQUENCY, 300),
        }
    }
}

pub const CAPTURE_FREQUENCY: &str = "diagnosticDataCollectionMetadataCaptureFrequency";
pub const DIRECTORY_PATH: &str = "diagnosticDataCollectionDirectoryPath";
pub const DIRECTORY_SIZE_MB: &str = "diagnosticDataCollectionDirectorySizeMB";
pub const FILE_SIZE_MB: &str = "diagnosticDataCollectionFileSizeMB";
pub const SAMPLES_PER_CHUNK: &str = "diagnosticDataCollectionSamplesPerChunk";
pub const SAMPLES_PER_INTERIM: &str = "diagnosticDataCollectionSamplesPerInterimUpdate";

/// The `diagnostic.data` directory of a store at `dbpath`.
pub fn directory_of(dbpath: &str) -> String {
    Path::new(dbpath)
        .join("diagnostic.data")
        .to_string_lossy()
        .into_owned()
}

/// Append `element`'s metrics to `out` (mongod's
/// `extractMetricsFromDocument`): a number as a 64-bit integer, a bool as
/// 0 or 1, a date as its milliseconds, a timestamp as its seconds and then
/// its increment, a document or array by its own elements.
fn metrics_of(value: &Bson, out: &mut Vec<i64>) {
    match value {
        Bson::Double(d) => out.push(*d as i64),
        Bson::Int32(n) => out.push(i64::from(*n)),
        Bson::Int64(n) => out.push(*n),
        Bson::Decimal128(d) => out.push(d.to_string().parse::<f64>().unwrap_or(0.0) as i64),
        Bson::Boolean(b) => out.push(i64::from(*b)),
        Bson::DateTime(t) => out.push(t.timestamp_millis()),
        Bson::Timestamp(t) => {
            out.push(i64::from(t.time));
            out.push(i64::from(t.increment));
        }
        Bson::Document(d) => d.values().for_each(|v| metrics_of(v, out)),
        Bson::Array(a) => a.iter().for_each(|v| metrics_of(v, out)),
        _ => {}
    }
}

fn is_metric(value: &Bson) -> bool {
    matches!(
        value,
        Bson::Double(_)
            | Bson::Int32(_)
            | Bson::Int64(_)
            | Bson::Decimal128(_)
            | Bson::Boolean(_)
            | Bson::DateTime(_)
            | Bson::Timestamp(_)
    )
}

/// Whether `sample` has `reference`'s shape: the same names in the same
/// order, metrics where it has metrics, and nested documents and arrays of
/// the same shape. A sample that does not starts a new chunk.
fn same_shape(reference: &Bson, sample: &Bson) -> bool {
    match (reference, sample) {
        (Bson::Document(r), Bson::Document(s)) => {
            r.len() == s.len()
                && r.iter()
                    .zip(s.iter())
                    .all(|((rk, rv), (sk, sv))| rk == sk && same_shape(rv, sv))
        }
        (Bson::Array(r), Bson::Array(s)) => {
            r.len() == s.len() && r.iter().zip(s).all(|(a, b)| same_shape(a, b))
        }
        (Bson::Document(_) | Bson::Array(_), _) | (_, Bson::Document(_) | Bson::Array(_)) => false,
        (r, s) => {
            is_metric(r) == is_metric(s)
                && matches!(r, Bson::Timestamp(_)) == matches!(s, Bson::Timestamp(_))
        }
    }
}

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// The samples of one chunk: its reference document and the metrics of
/// every sample after it.
#[derive(Default)]
pub struct Chunk {
    reference: Option<Document>,
    reference_metrics: Vec<i64>,
    samples: Vec<Vec<i64>>,
}

impl Chunk {
    /// How many samples the chunk holds, its reference included.
    pub fn len(&self) -> usize {
        self.reference
            .as_ref()
            .map_or(0, |_| 1 + self.samples.len())
    }

    pub fn is_empty(&self) -> bool {
        self.reference.is_none()
    }

    /// Add `sample` if it has the reference's shape (or the chunk is
    /// empty); `false`, adding nothing, if it does not.
    pub fn add(&mut self, sample: &Document) -> bool {
        let mut metrics = Vec::new();
        metrics_of(&Bson::Document(sample.clone()), &mut metrics);
        match &self.reference {
            None => {
                self.reference = Some(sample.clone());
                self.reference_metrics = metrics;
                true
            }
            Some(r) => {
                let fits = metrics.len() == self.reference_metrics.len()
                    && same_shape(&Bson::Document(r.clone()), &Bson::Document(sample.clone()));
                if fits {
                    self.samples.push(metrics);
                }
                fits
            }
        }
    }

    /// The chunk as mongod's `type: 1` document.
    pub fn to_document(&self) -> io::Result<Document> {
        let reference = self
            .reference
            .as_ref()
            .expect("an empty chunk is never written");
        let mut raw = secantus_core::bsondoc::to_vec(reference).map_err(io::Error::other)?;
        raw.extend((self.reference_metrics.len() as u32).to_le_bytes());
        raw.extend((self.samples.len() as u32).to_le_bytes());
        let mut zeros = 0u64;
        for (i, first) in self.reference_metrics.iter().enumerate() {
            let mut previous = *first;
            for sample in &self.samples {
                let delta = sample[i].wrapping_sub(previous) as u64;
                previous = sample[i];
                if delta == 0 {
                    zeros += 1;
                    continue;
                }
                if zeros > 0 {
                    varint(0, &mut raw);
                    varint(zeros - 1, &mut raw);
                    zeros = 0;
                }
                varint(delta, &mut raw);
            }
        }
        if zeros > 0 {
            varint(0, &mut raw);
            varint(zeros - 1, &mut raw);
        }
        let mut data = (raw.len() as u32).to_le_bytes().to_vec();
        let mut z = flate2::write::ZlibEncoder::new(&mut data, flate2::Compression::default());
        z.write_all(&raw)?;
        z.finish()?;
        let id = match reference.get("start") {
            Some(Bson::DateTime(t)) => *t,
            _ => DateTime::now(),
        };
        Ok(doc! {
            "_id": id,
            "type": 1_i32,
            "data": Binary { subtype: BinarySubtype::Generic, bytes: data },
        })
    }
}

/// Whether two values are the same BSON, byte for byte (so a NaN is
/// unchanged, and a number of another type is not).
fn same_bytes(a: &Bson, b: &Bson) -> io::Result<bool> {
    let bytes =
        |v: &Bson| secantus_core::bsondoc::to_vec(&doc! {"": v.clone()}).map_err(io::Error::other);
    Ok(bytes(a)? == bytes(b)?)
}

/// What changed from `before` to `after`, two periodic metadata documents:
/// each collector with a changed field, holding its changed fields whole
/// between its own `start` and `end`. `None` when nothing changed but the
/// stamps.
fn changes(before: &Document, after: &Document) -> io::Result<Option<Document>> {
    let stamp = |name: &str| name == "start" || name == "end";
    let mut out = Document::new();
    let mut changed = false;
    for (name, value) in after {
        let Bson::Document(collector) = value else {
            out.insert(name, value.clone());
            continue;
        };
        let old = before.get_document(name).ok();
        let mut fields = Document::new();
        let mut differs = false;
        for (field, value) in collector {
            if !stamp(field) {
                if let Some(was) = old.and_then(|o| o.get(field)) {
                    if same_bytes(was, value)? {
                        continue;
                    }
                }
                differs = true;
            }
            fields.insert(field, value.clone());
        }
        if differs {
            changed = true;
            out.insert(name, fields);
        }
    }
    Ok(changed.then_some(out))
}

/// The open archive file.
struct Archive {
    file: File,
    size: u64,
}

/// The metadata a `Writer` asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Metadata {
    /// The head of a new file.
    File,
    /// A capture of the periodic metadata.
    Periodic,
}

/// The writer of one `diagnostic.data` directory.
pub struct Writer {
    dir: PathBuf,
    archive: Option<Archive>,
    chunk: Chunk,
    since_interim: usize,
    /// The last periodic metadata captured for the open file, and the
    /// `count` of the next one written; `None` until its first capture.
    periodic: Option<(Document, i32)>,
    /// How many samples remain until the next capture, the sample that
    /// triggers it included.
    until_capture: u64,
}

fn append(file: &mut File, document: &Document) -> io::Result<u64> {
    let bytes = secantus_core::bsondoc::to_vec(document).map_err(io::Error::other)?;
    file.write_all(&bytes)?;
    Ok(bytes.len() as u64)
}

impl Writer {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            archive: None,
            chunk: Chunk::default(),
            since_interim: 0,
            periodic: None,
            until_capture: 1,
        }
    }

    /// The archive file's name for a file opened at `now`: mongod's
    /// `metrics.<YYYY-MM-DDTHH-MM-SSZ>-<n>`, `n` counting past a name in use.
    fn archive_name(&self, now: DateTime) -> PathBuf {
        let stamp = now
            .try_to_rfc3339_string()
            .unwrap_or_default()
            .get(..19)
            .unwrap_or("")
            .replace(':', "-");
        (0..)
            .map(|n| self.dir.join(format!("metrics.{stamp}Z-{n:05}")))
            .find(|p| !p.exists())
            .expect("an unused name")
    }

    /// Open a new archive file: its metadata (`type: 0`), and then the
    /// chunk a previous run left in `metrics.interim`.
    fn open(&mut self, metadata: &Document) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let now = DateTime::now();
        let path = self.archive_name(now);
        let mut file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)?;
        let mut size = append(
            &mut file,
            &doc! {"_id": now, "type": 0_i32, "doc": metadata.clone()},
        )?;
        let interim = self.dir.join(INTERIM);
        if self.chunk.is_empty() && interim.exists() {
            let bytes = fs::read(&interim)?;
            file.write_all(&bytes)?;
            size += bytes.len() as u64;
            fs::remove_file(&interim)?;
        }
        file.sync_data()?;
        self.archive = Some(Archive { file, size });
        self.periodic = None;
        Ok(())
    }

    /// Write the chunk to the archive and start the next one.
    fn flush(&mut self) -> io::Result<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        let document = self.chunk.to_document()?;
        let archive = self.archive.as_mut().expect("opened before a flush");
        archive.size += append(&mut archive.file, &document)?;
        archive.file.sync_data()?;
        self.chunk = Chunk::default();
        self.since_interim = 0;
        let interim = self.dir.join(INTERIM);
        if interim.exists() {
            fs::remove_file(interim)?;
        }
        Ok(())
    }

    /// Write `sample`, then the periodic metadata when a capture is due.
    /// `collect` answers the metadata a new file or a capture needs.
    pub fn write(
        &mut self,
        sample: &Document,
        limits: Limits,
        mut collect: impl FnMut(Metadata) -> Document,
    ) -> io::Result<()> {
        if self.archive.is_none() {
            self.open(&collect(Metadata::File))?;
        }
        if !self.chunk.add(sample) {
            self.flush()?;
            self.chunk.add(sample);
        }
        if self.chunk.len() >= limits.samples_per_chunk.max(2) {
            self.flush()?;
        } else {
            self.since_interim += 1;
            if self.since_interim >= limits.samples_per_interim {
                self.since_interim = 0;
                let document = self.chunk.to_document()?;
                let tmp = self.dir.join("metrics.interim.temp");
                fs::write(
                    &tmp,
                    secantus_core::bsondoc::to_vec(&document).map_err(io::Error::other)?,
                )?;
                fs::rename(tmp, self.dir.join(INTERIM))?;
            }
        }
        self.rotate_if_full(limits, &mut collect)?;
        self.until_capture -= 1;
        if self.until_capture == 0 {
            self.until_capture = limits.samples_per_capture;
            self.capture(collect(Metadata::Periodic))?;
            self.rotate_if_full(limits, &mut collect)?;
        }
        Ok(())
    }

    /// Write a capture of the periodic metadata: whole if it is the file's
    /// first, else what changed, if anything did.
    fn capture(&mut self, captured: Document) -> io::Result<()> {
        let (count, document) = match &self.periodic {
            None => (0, captured.clone()),
            Some((before, count)) => match changes(before, &captured)? {
                Some(delta) => (*count, delta),
                None => return Ok(()),
            },
        };
        let id = match captured.get("start") {
            Some(Bson::DateTime(t)) => *t,
            _ => DateTime::now(),
        };
        let archive = self.archive.as_mut().expect("opened before a capture");
        archive.size += append(
            &mut archive.file,
            &doc! {"_id": id, "type": 2_i32, "count": count, "doc": document},
        )?;
        archive.file.sync_data()?;
        self.periodic = Some((captured, count + 1));
        Ok(())
    }

    /// Close an archive file past its limit, with the chunk in progress,
    /// and open the next.
    fn rotate_if_full(
        &mut self,
        limits: Limits,
        collect: &mut impl FnMut(Metadata) -> Document,
    ) -> io::Result<()> {
        if self
            .archive
            .as_ref()
            .is_some_and(|a| a.size >= limits.file_bytes)
        {
            self.flush()?;
            self.archive = None;
            self.prune(limits.directory_bytes)?;
            self.open(&collect(Metadata::File))?;
        }
        Ok(())
    }

    /// Remove the oldest archive files while the directory is past `limit`.
    fn prune(&self, limit: u64) -> io::Result<()> {
        let mut files: Vec<(String, u64)> = fs::read_dir(&self.dir)?
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let archive = name.starts_with("metrics.") && !name.starts_with(INTERIM);
                archive.then(|| (name, e.metadata().map(|m| m.len()).unwrap_or(0)))
            })
            .collect();
        files.sort();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        for (name, size) in files {
            if total <= limit {
                break;
            }
            fs::remove_file(self.dir.join(name))?;
            total -= size;
        }
        Ok(())
    }

    /// Write the chunk in progress, as mongod does when it stops.
    pub fn close(&mut self) -> io::Result<()> {
        if self.archive.is_some() {
            self.flush()?;
        }
        self.archive = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn limits(chunk: usize, interim: usize) -> Limits {
        Limits {
            samples_per_chunk: chunk,
            samples_per_interim: interim,
            file_bytes: 10 << 20,
            directory_bytes: 250 << 20,
            samples_per_capture: 300,
        }
    }

    fn decode_chunk(d: &Document) -> (Document, u32, u32, Vec<u8>) {
        let bytes = &d.get_binary_generic("data").unwrap()[..];
        let length = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&bytes[4..])
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(raw.len(), length);
        let reference = secantus_core::bsondoc::from_bytes(&raw).unwrap();
        let at = secantus_core::bsondoc::to_vec(&reference).unwrap().len();
        let n = |i: usize| u32::from_le_bytes(raw[i..i + 4].try_into().unwrap());
        (reference, n(at), n(at + 4), raw[at + 8..].to_vec())
    }

    fn documents(path: &Path) -> Vec<Document> {
        let bytes = fs::read(path).unwrap();
        let mut out = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let d = secantus_core::bsondoc::from_bytes(&bytes[at..]).unwrap();
            at += secantus_core::bsondoc::to_vec(&d).unwrap().len();
            out.push(d);
        }
        out
    }

    #[test]
    fn deltas_are_varints_by_metric_with_zero_runs() {
        // mongod 8.2.11 wrote `dc07 ee07 e007 00 02 01 01 01` for a `start`
        // advancing 988, 1006 and 992 ms, three unchanged metrics, then one
        // rising by 1 each sample.
        let mut chunk = Chunk::default();
        let mut t = 1_000_000;
        for (i, step) in [0, 988, 1006, 992].into_iter().enumerate() {
            t += step;
            chunk.add(&doc! {
                "start": DateTime::from_millis(t),
                "a": 5_i32, "b": true, "c": 7_i64, "d": i as i64,
            });
        }
        let (reference, metrics, samples, deltas) = decode_chunk(&chunk.to_document().unwrap());
        assert_eq!(reference.get_i32("a").unwrap(), 5);
        assert_eq!((metrics, samples), (5, 3));
        let mut want = Vec::new();
        for v in [988, 1006, 992, 0, 8, 1, 1, 1] {
            varint(v, &mut want);
        }
        assert_eq!(deltas, want);
    }

    #[test]
    fn a_sample_of_another_shape_starts_a_chunk() {
        let mut chunk = Chunk::default();
        assert!(chunk.add(&doc! {"a": 1_i32, "s": "x"}));
        assert!(chunk.add(&doc! {"a": 2_i64, "s": "y"}));
        assert!(!chunk.add(&doc! {"b": 2_i32, "s": "y"}));
        assert!(!chunk.add(&doc! {"a": "no", "s": "y"}));
        assert!(!chunk.add(&doc! {"a": {"t": bson::Timestamp {time: 1, increment: 2}}, "s": "y"}));
    }

    #[test]
    fn a_file_starts_with_metadata_and_holds_full_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Writer::new(dir.path());
        for i in 0..5_i32 {
            w.write(&doc! {"n": i}, limits(2, 10), |what| match what {
                Metadata::File => doc! {"buildInfo": {}},
                Metadata::Periodic => doc! {"getParameter": {}},
            })
            .unwrap();
        }
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        let docs = documents(&dir.path().join(&names[0]));
        assert_eq!(
            docs.iter()
                .map(|d| d.get_i32("type").unwrap())
                .collect::<Vec<_>>(),
            [0, 2, 1, 1]
        );
        assert_eq!(docs[1].get_i32("count"), Ok(0));
        assert_eq!(docs[1].get_document("doc"), Ok(&doc! {"getParameter": {}}));
        w.close().unwrap();
        let docs = documents(&dir.path().join(&names[0]));
        assert_eq!(docs.len(), 5);
        assert_eq!(decode_chunk(&docs[4]).0, doc! {"n": 4});
    }

    #[test]
    fn the_interim_file_is_carried_into_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Writer::new(dir.path());
        for i in 0..3_i32 {
            w.write(&doc! {"n": i}, limits(300, 2), |_| Document::new())
                .unwrap();
        }
        assert!(dir.path().join(INTERIM).exists());
        drop(w); // a crash: nothing flushed
        let mut next = Writer::new(dir.path());
        next.write(&doc! {"n": 9}, limits(300, 2), |_| Document::new())
            .unwrap();
        assert!(!dir.path().join(INTERIM).exists());
        let carried: Vec<Document> = fs::read_dir(dir.path())
            .unwrap()
            .flat_map(|e| documents(&e.unwrap().path()))
            .filter(|d| d.get_i32("type") == Ok(1))
            .collect();
        assert_eq!(carried.len(), 1);
        assert_eq!(decode_chunk(&carried[0]).2, 1, "the interim's two samples");
    }

    #[test]
    fn a_full_file_rotates_and_the_directory_is_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Writer::new(dir.path());
        let small = Limits {
            samples_per_chunk: 2,
            samples_per_interim: 100,
            file_bytes: 1,
            directory_bytes: 1,
            samples_per_capture: 300,
        };
        for i in 0..6_i32 {
            w.write(&doc! {"n": i}, small, |_| Document::new()).unwrap();
        }
        let left = fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(
            left, 1,
            "every closed file is past the directory's limit, and the next is open"
        );
    }

    #[test]
    fn changes_hold_each_changed_field_whole() {
        let at = DateTime::from_millis;
        let take = |t: i64, a: i32, b: i32| {
            doc! {
                "start": at(t),
                "getParameter": {
                    "start": at(t), "a": a, "n": f64::NAN, "v": {"x": 1, "y": b}, "ok": 1.0, "end": at(t),
                },
                "getClusterParameter": {"start": at(t), "ok": 1.0, "end": at(t)},
                "end": at(t),
            }
        };
        assert_eq!(changes(&take(1, 5, 6), &take(2, 5, 6)).unwrap(), None);
        assert_eq!(
            changes(&take(1, 5, 6), &take(2, 5, 7)).unwrap(),
            Some(doc! {
                "start": at(2),
                "getParameter": {"start": at(2), "v": {"x": 1, "y": 7}, "end": at(2)},
                "end": at(2),
            })
        );
    }

    /// The `(sample, count)` of each capture written, with the frequency
    /// `frequency(sample)` and a parameter that changes with every sample.
    fn captures(samples: i64, frequency: impl Fn(i64) -> u64) -> Vec<(i64, i32)> {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Writer::new(dir.path());
        for i in 0..samples {
            let mut l = limits(300, 300);
            l.samples_per_capture = frequency(i);
            w.write(&doc! {"n": i}, l, |_| doc! {"getParameter": {"p": i}})
                .unwrap();
        }
        let file = fs::read_dir(dir.path()).unwrap().next().unwrap().unwrap();
        documents(&file.path())
            .iter()
            .filter(|d| d.get_i32("type") == Ok(2))
            .map(|d| {
                let p = d.get_document("doc").unwrap();
                let p = p.get_document("getParameter").unwrap();
                (p.get_i64("p").unwrap(), d.get_i32("count").unwrap())
            })
            .collect()
    }

    #[test]
    fn a_new_capture_frequency_counts_from_the_next_capture() {
        // As mongod 8.2.11 captured, 2026-11-30.
        let changed = captures(48, |i| if i < 20 { 13 } else { 7 });
        assert_eq!(
            changed,
            [(0, 0), (13, 1), (26, 2), (33, 3), (40, 4), (47, 5)]
        );
        assert_eq!(captures(60, |i| if i < 12 { 1000 } else { 7 }), [(0, 0)]);
    }

    #[test]
    fn a_new_file_opens_at_once_and_waits_for_the_next_capture() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Writer::new(dir.path());
        let mut l = limits(300, 300);
        l.samples_per_capture = 3;
        let mut write = |i: i64, file_bytes: u64| {
            l.file_bytes = file_bytes;
            w.write(&doc! {"n": i}, l, |_| doc! {"getParameter": {"p": i}})
                .unwrap();
        };
        write(0, 10 << 20);
        write(1, 1); // past the limit: closed with its chunk
        (2..7).for_each(|i| write(i, 10 << 20));
        w.close().unwrap();
        let mut paths: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        let shape = |p: &PathBuf| -> Vec<(i32, Option<i32>)> {
            documents(p)
                .iter()
                .map(|d| (d.get_i32("type").unwrap(), d.get_i32("count").ok()))
                .collect()
        };
        assert_eq!(paths.len(), 2);
        assert_eq!(shape(&paths[0]), [(0, None), (2, Some(0)), (1, None)]);
        assert_eq!(
            shape(&paths[1]),
            [(0, None), (2, Some(0)), (2, Some(1)), (1, None)]
        );
        let first = &documents(&paths[1])[1];
        assert_eq!(
            first.get_document("doc"),
            Ok(&doc! {"getParameter": {"p": 3_i64}})
        );
    }

    #[test]
    fn archive_names_are_utc_seconds_and_count_past_a_clash() {
        let dir = tempfile::tempdir().unwrap();
        let w = Writer::new(dir.path());
        let t = DateTime::from_millis(1_794_121_279_040);
        let first = w.archive_name(t);
        assert_eq!(
            first.file_name().unwrap(),
            "metrics.2026-11-08T07-01-19Z-00000"
        );
        fs::write(&first, b"").unwrap();
        assert_eq!(
            w.archive_name(t).file_name().unwrap(),
            "metrics.2026-11-08T07-01-19Z-00001"
        );
    }
}
