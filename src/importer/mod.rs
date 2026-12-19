//! CSV / Excel import: reading files (CSV with any delimiter and encoding, .xlsx), previewing them with guessed
//! column types, and importing rows into a table in batches the UI drives step by step.

mod convert;
mod csv;
mod job;
mod preview;
#[cfg(test)]
#[path = "../../tests/api/xlsx.rs"]
mod testing;
mod text;
mod xlsx;

pub use job::{ImportJob, StepResult, start};
pub use preview::{Preview, preview};
pub use text::ENCODINGS;

use crate::error::{Error, Result};
use crate::util;
use bytes::Bytes;
use csv::CsvReader;
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use text::{Charset, TextReader};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use xlsx::XlsxReader;

/// Largest file that can be uploaded.
pub const MAX_UPLOAD: u64 = 8 << 30;
/// The most a single record may take up in the file; more means that a quote is missing (or that the file is hostile).
const RECORD_LIMIT: u64 = 1 << 30;
/// Jobs the UI abandoned (window closed mid-import) are rolled back after this time.
const ABANDONED: Duration = Duration::from_secs(15 * 60);

/// A record of a file as strings (`None`: missing cell).
pub type Row = Vec<Option<String>>;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SourceOptions {
    /// Encoding name (utf-8, utf-16le, windows-1250, …); empty = detect.
    pub encoding: Option<String>,
    /// Field delimiter; empty = detect.
    pub delimiter: Option<String>,
    /// Quote character; empty = none.
    pub quote: Option<String>,
    pub header: bool,
    #[serde(deserialize_with = "util::lenient::number")]
    pub skip_rows: i32,
    /// Worksheet name (.xlsx); empty = the first one.
    pub sheet: Option<String>,
}

impl Default for SourceOptions {
    fn default() -> Self {
        SourceOptions { encoding: None, delimiter: None, quote: Some("\"".into()), header: true, skip_rows: 0, sheet: None }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PreviewRequest {
    pub file_id: String,
    pub source: SourceOptions,
    pub decimal_comma: bool,
    /// YMD, DMY or MDY for dates like 03/04/2024; empty = suggest one from the data.
    pub date_order: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Mapping {
    /// The file's column, counted from 0.
    #[serde(deserialize_with = "util::lenient::number")]
    pub source: i32,
    pub column: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImportStart {
    pub file_id: String,
    pub source: SourceOptions,
    pub db: String,
    pub table: String,
    /// Columns of a table to create; null imports into an existing table.
    pub create: Option<Vec<NewColumn>>,
    /// With `create`: add an auto-increment "id" primary key.
    pub add_id: bool,
    pub mapping: Vec<Mapping>,
    /// insert (duplicates are errors), ignore (skip duplicates), replace, update (update existing rows).
    pub mode: String,
    /// Empty cells: auto (NULL except in text columns), null, empty.
    pub empty: String,
    /// Cell text meaning NULL (\N by default, as LOAD DATA writes it); empty = none.
    pub null_text: Option<String>,
    pub decimal_comma: bool,
    pub date_order: Option<String>,
    pub stop_on_error: bool,
    /// All or nothing: one transaction, rolled back on error or cancel.
    pub transaction: bool,
    /// Empty the table first (TRUNCATE, or DELETE inside a transaction).
    pub truncate: bool,
    /// Only return the SQL that would run.
    pub dry_run: bool,
}

impl Default for ImportStart {
    fn default() -> Self {
        ImportStart {
            file_id: String::new(),
            source: SourceOptions::default(),
            db: String::new(),
            table: String::new(),
            create: None,
            add_id: false,
            mapping: vec![],
            mode: "insert".into(),
            empty: "auto".into(),
            null_text: Some("\\N".into()),
            decimal_comma: false,
            date_order: None,
            stop_on_error: true,
            transaction: false,
            truncate: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Csv,
    Xlsx,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Csv => "csv",
            Kind::Xlsx => "xlsx",
        }
    }
}

/// An uploaded file.
#[derive(Debug)]
pub struct ImportFile {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
    pub size: u64,
}

/// Uploaded files and running import jobs. Files live in a per-process temp folder removed on exit: a new, randomly
/// named one that only this user can open (on Linux /tmp is shared, and a fixed name could be taken over).
pub struct ImportStore {
    dir: Mutex<Option<PathBuf>>,
    files: Mutex<HashMap<String, Arc<ImportFile>>>,
    jobs: Mutex<HashMap<String, Arc<ImportJob>>>,
}

const DIR_PREFIX: &str = "zawsql-import-";

impl Default for ImportStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ImportStore {
    pub fn new() -> Self {
        remove_old_folders();
        ImportStore { dir: Mutex::default(), files: Mutex::default(), jobs: Mutex::default() }
    }

    /// The folder for uploaded files. Another process's cleanup may have taken it after a day without imports; a new
    /// one is made then.
    fn folder(&self) -> io::Result<PathBuf> {
        let mut dir = lock(&self.dir);
        if let Some(d) = dir.as_ref().filter(|d| d.is_dir()) {
            return Ok(d.clone());
        }
        let new = std::env::temp_dir().join(format!("{DIR_PREFIX}{}", util::new_id()));
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new(); // not recursive: fails when the name is taken
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&new)?;
        Ok(dir.insert(new).clone())
    }

    /// Writes an upload to disk as it arrives.
    pub async fn save<E: std::fmt::Display>(
        &self,
        body: impl Stream<Item = Result<Bytes, E>> + Unpin,
        name: &str,
        ct: &CancellationToken,
    ) -> Result<Arc<ImportFile>> {
        let id = util::new_id();
        let path = self.folder()?.join(&id);
        let checked = async {
            let size = tokio::select! {
                r = write_body(body, &path, MAX_UPLOAD) => r?,
                _ = ct.cancelled() => return Err(Error::Cancelled),
            };
            Ok((size, kind_of(name, &path)?))
        };
        let (size, kind) = match checked.await {
            Ok(r) => r,
            Err(e) => {
                let _ = fs::remove_file(&path);
                return Err(e);
            }
        };
        let file = Arc::new(ImportFile { id: id.clone(), path, name: name.to_string(), kind, size });
        lock(&self.files).insert(id, file.clone());
        Ok(file)
    }

    pub fn file(&self, id: &str) -> Result<Arc<ImportFile>> {
        lock(&self.files).get(id).cloned().ok_or_else(|| Error::api("The import file is gone; choose it again."))
    }

    pub fn delete_file(&self, id: &str) {
        let removed = lock(&self.files).remove(id);
        if let Some(f) = removed {
            let _ = fs::remove_file(&f.path);
        }
    }

    fn add_job(&self, job: ImportJob) -> String {
        let id = job.id.clone();
        let abandoned: Vec<_> = {
            let mut jobs = lock(&self.jobs);
            jobs.insert(id.clone(), Arc::new(job));
            jobs.extract_if(|_, j| j.idle_for() > ABANDONED).map(|(_, j)| j).collect()
        };
        for j in abandoned {
            tokio::spawn(async move { j.close().await });
        }
        id
    }

    /// A running import of a session.
    pub fn job(&self, sid: &str, id: &str) -> Result<Arc<ImportJob>> {
        let job = lock(&self.jobs).get(id).filter(|j| j.sid == sid).cloned();
        job.ok_or_else(|| Error::api("This import is no longer running."))
    }

    /// Ends a job; its open transaction is rolled back.
    pub async fn remove_job(&self, id: &str) {
        let removed = lock(&self.jobs).remove(id);
        if let Some(j) = removed {
            j.close().await;
        }
    }

    /// Rolls back running imports and deletes uploaded files.
    pub async fn close(&self) {
        let jobs: Vec<_> = lock(&self.jobs).drain().map(|(_, j)| j).collect();
        futures_util::future::join_all(jobs.iter().map(|j| j.close())).await;
        lock(&self.files).clear();
        if let Some(dir) = lock(&self.dir).take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Removes folders left behind by processes that didn't exit cleanly (other users' ones can't be removed).
fn remove_old_folders() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else { return };
    let yesterday = SystemTime::now() - Duration::from_secs(24 * 3600);
    for e in entries.flatten() {
        let is_old = || e.metadata().is_ok_and(|m| m.is_dir() && m.modified().is_ok_and(|t| t < yesterday));
        if e.file_name().to_string_lossy().starts_with(DIR_PREFIX) && is_old() {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// Writes a request body to a new file that only this user can read; returns its size.
async fn write_body<E: std::fmt::Display>(mut body: impl Stream<Item = Result<Bytes, E>> + Unpin, path: &Path, limit: u64) -> Result<u64> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    let mut size = 0;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| Error::api(format!("The upload was interrupted: {e}")))?;
        size += chunk.len() as u64;
        if size > limit {
            return Err(Error::api(format!("Request body too large. The max request body size is {limit} bytes.")));
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(size)
}

/// Whether an upload is a workbook or text, by its contents; other things are refused.
fn kind_of(name: &str, path: &Path) -> Result<Kind> {
    let file_name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let extension = file_name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    if extension == "xls" {
        return Err(Error::api("Old Excel .xls files can't be read. Save the sheet as .xlsx or CSV."));
    }
    let mut start = vec![];
    fs::File::open(path)?.take(4).read_to_end(&mut start)?;
    if start != b"PK\x03\x04" {
        return Ok(Kind::Csv);
    }
    if !matches!(extension.as_str(), "xlsx" | "xlsm" | "") {
        return Err(Error::api(format!("{name} is a ZIP archive, not a CSV or .xlsx file.")));
    }
    Ok(Kind::Xlsx)
}

enum Rows {
    Csv(CsvReader),
    Xlsx(Box<XlsxReader>),
}

impl Rows {
    fn next(&mut self) -> Result<Option<Row>> {
        match self {
            Rows::Csv(r) => r.next(),
            Rows::Xlsx(r) => r.next(),
        }
    }
}

/// A file opened with its options: skipped rows and the header row consumed, data rows numbered.
pub struct SourceReader {
    rows: Rows,
    pub header: Vec<String>,
    /// 1-based record number in the file of the last data row returned (header and skipped rows counted).
    pub row_number: u64,
    pub encoding: Option<String>,
    pub delimiter: Option<char>,
}

impl SourceReader {
    pub fn open(file: &ImportFile, o: &SourceOptions) -> Result<Self> {
        let given = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
        let (rows, encoding, delimiter) = match file.kind {
            Kind::Xlsx => (Rows::Xlsx(Box::new(XlsxReader::open(&file.path, o.sheet.as_deref())?)), None, None),
            Kind::Csv => {
                let charset = match given(&o.encoding) {
                    Some(name) => Charset::by_name(&name)?,
                    None => Charset::detect(&file.path)?,
                };
                let quote = o.quote.as_deref().and_then(|q| q.chars().next());
                let delimiter = match given(&o.delimiter).as_deref() {
                    Some("\\t") => '\t',
                    Some(d) => d.chars().next().unwrap_or(','),
                    None => csv::detect_delimiter(&csv::sample(TextReader::open(&file.path, &charset)?)?, quote)?,
                };
                let reader = CsvReader::new(TextReader::open(&file.path, &charset)?, delimiter, quote);
                (Rows::Csv(reader), Some(charset.name), Some(delimiter))
            }
        };
        let mut r = SourceReader { rows, header: vec![], row_number: 0, encoding, delimiter };
        for _ in 0..o.skip_rows {
            if r.next()?.is_none() {
                break;
            }
        }
        if o.header {
            r.header = r.next()?.unwrap_or_default().into_iter().map(Option::unwrap_or_default).collect();
        }
        Ok(r)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Row>> {
        let row = self.rows.next()?;
        self.row_number += row.is_some() as u64;
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file to import; deleted when dropped.
    pub struct TempFile(pub ImportFile);

    impl TempFile {
        pub fn new(name: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!("zawsql-test-{}", util::new_id()));
            fs::write(&path, bytes).unwrap();
            let kind = if name.ends_with(".xlsx") { Kind::Xlsx } else { Kind::Csv };
            TempFile(ImportFile { id: "x".into(), path, name: name.into(), kind, size: bytes.len() as u64 })
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0.path);
        }
    }

    #[test]
    fn encoding_is_detected_from_bom_or_valid_utf8_and_falls_back_to_windows_1252() {
        let detect = |bytes: &[u8]| Charset::detect(&TempFile::new("a.csv", bytes).0.path).unwrap().name;
        assert_eq!(detect("név;ár\nÁrvíztűrő;1\n".as_bytes()), "utf-8");
        assert_eq!(detect(b"\xff\xfea\0;\0b\0"), "utf-16");
        assert_eq!(detect(b"\xfe\xff\0a"), "utf-16BE");
        assert_eq!(detect(&encoding_rs::WINDOWS_1250.encode("nazwa\nZażółć gęślą jaźń\n").0), "windows-1252");
        // A character cut in two at the end of the sample.
        assert_eq!(detect(format!("{}żż", "x".repeat((1 << 20) - 1)).as_bytes()), "utf-8");
    }

    async fn upload(store: &ImportStore, name: &str, body: &'static [u8]) -> Result<Arc<ImportFile>> {
        let chunks = body.chunks(3).map(|c| Ok::<_, String>(Bytes::from_static(c)));
        store.save(futures_util::stream::iter(chunks), name, &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn uploads_are_private_checked_and_removed() {
        let store = ImportStore::new();
        let csv = upload(&store, "a.b.CSV", b"a,b\n1,2").await.unwrap();
        assert_eq!((csv.kind, csv.size, fs::read(&csv.path).unwrap().as_slice()), (Kind::Csv, 7, &b"a,b\n1,2"[..]));
        let dir = csv.path.parent().unwrap().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&dir), mode(&csv.path)), (0o700, 0o600));
        }
        assert_eq!(upload(&store, "book", b"PK\x03\x04...").await.unwrap().kind, Kind::Xlsx);
        assert!(upload(&store, "x.XLS", b"\xd0\xcf").await.unwrap_err().to_string().contains(".xls files"));
        assert!(upload(&store, "x.zip", b"PK\x03\x04").await.unwrap_err().to_string().contains("ZIP archive"));
        let broken = futures_util::stream::iter([Ok(Bytes::from_static(b"a")), Err("gone")]);
        assert!(store.save(broken, "x.csv", &CancellationToken::new()).await.is_err());
        let endless = futures_util::stream::repeat_with(|| Ok::<_, String>(Bytes::from_static(b"0123456789")));
        assert!(write_body(endless, &dir.join("big"), 25).await.unwrap_err().to_string().contains("too large"));
        fs::remove_file(dir.join("big")).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2); // refused ones are gone

        store.delete_file(&csv.id);
        assert!(store.file(&csv.id).is_err() && !csv.path.exists());
        store.close().await;
        assert!(!dir.exists());
    }
}
