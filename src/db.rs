//! SQLite databases (`.db`, `.sqlite`, `.sqlite3`, `.db3` ...): a read-only browser.
//!
//! The file is read by a small reader of the SQLite file format (this file, first half), so nothing is linked or
//! installed, the database is never opened for writing and never locked, and a database that is in use (WAL mode:
//! the recent changes are still in the `-wal` file) shows its latest committed state. The second half is the view:
//! tables / views on the left, rows in a virtualised grid (any size), the structure, and a detail pane for the
//! selected cell (full text, hex dump, image preview of image blobs).

use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
};

use eframe::egui::{self, vec2, Align, Color32, FontId, Layout, RichText, Sense, Ui};
use egui_extras::{Column as GridColumn, TableBuilder};

use crate::{
    content::{chip, Chip},
    find::{self, FindBar},
    icons, theme,
};

pub const EXTS: &[&str] = &["db", "sqlite", "sqlite3", "db3", "s3db", "sl3", "sqlitedb", "gpkg", "mbtiles", "vscdb"];

const MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Longest text kept for a grid cell (characters).
const CELL_CHARS: usize = 300;
/// Longest value kept for the detail pane.
const FULL_TEXT_CHARS: usize = 120_000;
/// Row payloads are assembled up to this size (grid) / this size (detail pane).
const PAYLOAD_GRID: usize = 2 << 20;
const PAYLOAD_FULL: usize = 32 << 20;
const MAX_COLUMNS: usize = 256;

pub fn is_sqlite(path: &Path) -> bool {
    let mut head = [0u8; 16];
    File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == MAGIC
}

// ==========================================================================================
// Reader
// ==========================================================================================

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Encoding {
    Utf8,
    Utf16le,
    Utf16be,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Real(f64),
    /// Text (cut to what is shown) and its full length in bytes.
    Text(String, usize),
    /// The first bytes of a blob and its full length.
    Blob(Vec<u8>, usize),
    /// A generated (virtual) column: it is not stored in the file.
    Computed,
}

pub struct Row {
    pub rowid: Option<i64>,
    pub values: Vec<Value>,
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub decl: String,
    pub pk: Option<usize>,
    pub not_null: bool,
    pub default: Option<String>,
    /// Stored in the record (false for GENERATED ... VIRTUAL).
    pub stored: bool,
    pub generated: bool,
}

#[derive(Clone, Debug)]
pub struct Table {
    pub name: String,
    pub sql: String,
    pub root: u32,
    pub columns: Vec<Column>,
    pub without_rowid: bool,
    pub virtual_table: bool,
    /// Index into `columns` of the INTEGER PRIMARY KEY that is an alias of the rowid.
    pub rowid_alias: Option<usize>,
    /// Record position -> column index (differs from the identity for WITHOUT ROWID tables and generated columns).
    order: Vec<usize>,
}

impl Table {
    pub fn is_system(&self) -> bool {
        self.name.starts_with("sqlite_")
    }

    pub fn has_rowid(&self) -> bool {
        !self.without_rowid && !self.virtual_table
    }

    /// Put a decoded record into column order.
    fn project(&self, row: Row) -> Row {
        if self.columns.is_empty() {
            return row; // the CREATE statement could not be read: show the record as it is
        }
        let mut out = vec![Value::Null; self.columns.len()];
        for (i, c) in self.columns.iter().enumerate() {
            if !c.stored {
                out[i] = Value::Computed;
            }
        }
        for (pos, v) in row.values.into_iter().enumerate() {
            if let Some(&col) = self.order.get(pos) {
                out[col] = v;
            }
        }
        if let (Some(alias), Some(id)) = (self.rowid_alias, row.rowid) {
            out[alias] = Value::Int(id);
        }
        Row { rowid: row.rowid, values: out }
    }
}

#[derive(Clone, Debug)]
pub struct Named {
    pub name: String,
    pub table: String,
    pub sql: String,
}

pub struct Database {
    pub path: PathBuf,
    pub file_size: u64,
    pub page_size: u32,
    pub page_count: u32,
    pub encoding: Encoding,
    pub user_version: u32,
    pub application_id: u32,
    /// SQLite version that last wrote the file, e.g. 3045001.
    pub sqlite_version: u32,
    pub freelist: u32,
    /// Committed frames found in the `-wal` file (their pages replace the ones in the main file).
    pub wal_pages: usize,
    pub tables: Vec<Table>,
    pub views: Vec<Named>,
    pub indexes: Vec<Named>,
    pub triggers: Vec<Named>,
    pub guess: Option<&'static str>,
    wal_map: Arc<HashMap<u32, u64>>,
    wal_path: Option<PathBuf>,
    usable: usize,
}

/// One run of cells of one page: a leaf page (all its cells), or a single cell of an interior page of an index tree.
#[derive(Clone, Copy, Debug)]
pub struct Seg {
    page: u32,
    first: u16,
    cells: u16,
    /// Ordinal (0-based row number) of the first cell.
    ord: u64,
}

pub struct Reader {
    file: File,
    wal: Option<File>,
    wal_map: Arc<HashMap<u32, u64>>,
    page_size: usize,
    usable: usize,
    pages: u32,
    enc: Encoding,
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// SQLite varint (1-9 bytes, big endian). Returns (value, length).
fn varint(b: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    for i in 0..8 {
        let byte = *b.get(at + i)?;
        v = (v << 7) | (byte & 0x7f) as u64;
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    let byte = *b.get(at + 8)?;
    Some(((v << 8) | byte as u64, 9))
}

const BAD: &str = "The database file is damaged (or is not an ordinary SQLite file)";

impl Database {
    pub fn open(path: &Path) -> Result<Database, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let file_size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut head = [0u8; 100];
        file.read_exact(&mut head)
            .map_err(|_| "This file is too short to be a SQLite database".to_string())?;
        if &head[..16] != MAGIC {
            return Err("This is not a plain SQLite file (it may be encrypted, e.g. SQLCipher)".into());
        }
        let raw = be16(&head, 16).ok_or(BAD)? as u32;
        let page_size = if raw == 1 { 65536 } else { raw };
        if page_size < 512 || !page_size.is_power_of_two() {
            return Err(BAD.into());
        }
        let reserved = head[20] as u32;
        let usable = (page_size - reserved) as usize;
        let mut page_count = be32(&head, 28).ok_or(BAD)?;
        let counter = be32(&head, 24).ok_or(BAD)?;
        let valid_for = be32(&head, 92).ok_or(BAD)?;
        if page_count == 0 || counter != valid_for {
            page_count = (file_size / page_size as u64) as u32;
        }
        let encoding = match be32(&head, 56).ok_or(BAD)? {
            2 => Encoding::Utf16le,
            3 => Encoding::Utf16be,
            _ => Encoding::Utf8,
        };

        // The write-ahead log: committed frames hold newer versions of pages.
        let mut wal_map = HashMap::new();
        let mut wal_path = None;
        let candidate = PathBuf::from(format!("{}-wal", path.display()));
        if let Some((map, db_pages)) = read_wal(&candidate, page_size) {
            wal_path = Some(candidate);
            if let Some(n) = db_pages {
                page_count = page_count.max(n);
            }
            wal_map = map;
        }

        let mut db = Database {
            path: path.to_path_buf(),
            file_size,
            page_size,
            page_count,
            encoding,
            user_version: be32(&head, 60).unwrap_or(0),
            application_id: be32(&head, 68).unwrap_or(0),
            sqlite_version: be32(&head, 96).unwrap_or(0),
            freelist: be32(&head, 36).unwrap_or(0),
            wal_pages: wal_map.len(),
            tables: Vec::new(),
            views: Vec::new(),
            indexes: Vec::new(),
            triggers: Vec::new(),
            guess: None,
            wal_map: Arc::new(wal_map),
            wal_path,
            usable,
        };
        db.read_schema()?;
        db.guess = guess_kind(&db);
        Ok(db)
    }

    pub fn reader(&self) -> Result<Reader, String> {
        Ok(Reader {
            file: File::open(&self.path).map_err(|e| e.to_string())?,
            wal: match &self.wal_path {
                Some(p) => File::open(p).ok(),
                None => None,
            },
            wal_map: self.wal_map.clone(),
            page_size: self.page_size as usize,
            usable: self.usable,
            pages: self.page_count,
            enc: self.encoding,
        })
    }

    /// Stream the rows of one table to `f` (at most `max` of them) without loading it: used for catalog summaries.
    /// Returns the table's total row count (every leaf page is visited, row data is only decoded for the first `max`).
    pub fn scan_table(&self, name: &str, max: u64, mut f: impl FnMut(&Table, &Row)) -> Option<u64> {
        let table = self.tables.iter().find(|t| t.name.eq_ignore_ascii_case(name))?;
        if table.root == 0 || table.virtual_table {
            return None;
        }
        let mut reader = self.reader().ok()?;
        let cancel = AtomicBool::new(false);
        let mut segs: Vec<Seg> = Vec::new();
        let mut total = 0u64;
        reader
            .walk(table.root, &cancel, &mut |page, first, cells| {
                segs.push(Seg { page, first, cells, ord: total });
                total += cells as u64;
            })
            .ok()?;
        let want = total.min(max);
        let mut at = 0u64;
        while at < want {
            let n = (want - at).min(500) as usize;
            let rows = reader.rows(&segs, at, n, false).ok()?;
            if rows.is_empty() {
                break;
            }
            at += rows.len() as u64;
            for row in rows {
                let row = table.project(row);
                f(table, &row);
            }
        }
        Some(total)
    }

    fn read_schema(&mut self) -> Result<(), String> {
        let mut reader = self.reader()?;
        let cancel = AtomicBool::new(false);
        let mut segs: Vec<Seg> = Vec::new();
        let mut ord = 0u64;
        reader.walk(1, &cancel, &mut |page, first, cells| {
            segs.push(Seg { page, first, cells, ord });
            ord += cells as u64;
        })?;
        let rows = reader.rows(&segs, 0, ord.min(200_000) as usize, false)?;
        for row in rows {
            let text = |i: usize| match row.values.get(i) {
                Some(Value::Text(s, _)) => s.clone(),
                _ => String::new(),
            };
            let kind = text(0);
            let name = text(1);
            let table = text(2);
            let root = match row.values.get(3) {
                Some(Value::Int(n)) => *n as u32,
                _ => 0,
            };
            let sql = text(4);
            match kind.as_str() {
                "table" => self.tables.push(parse_table(name, sql, root)),
                "view" => self.views.push(Named { name, table, sql }),
                "index" => self.indexes.push(Named { name, table, sql }),
                "trigger" => self.triggers.push(Named { name, table, sql }),
                _ => {}
            }
        }
        // Ordinary tables first, SQLite's own bookkeeping tables last.
        self.tables.sort_by_key(|t| t.is_system());
        Ok(())
    }
}

/// Committed frames of a WAL file: page number -> file offset of the page's bytes, and the database size in pages.
fn read_wal(path: &Path, page_size: u32) -> Option<(HashMap<u32, u64>, Option<u32>)> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut head = [0u8; 32];
    f.read_exact(&mut head).ok()?;
    let magic = be32(&head, 0)?;
    if magic != 0x377f0682 && magic != 0x377f0683 {
        return None;
    }
    if be32(&head, 8)? != page_size {
        return None;
    }
    let (salt1, salt2) = (be32(&head, 16)?, be32(&head, 20)?);
    let frame = 24 + page_size as u64;
    let mut committed: HashMap<u32, u64> = HashMap::new();
    let mut pending: Vec<(u32, u64)> = Vec::new();
    let mut db_pages = None;
    let mut at = 32u64;
    let mut fh = [0u8; 24];
    while at + frame <= len {
        f.seek(SeekFrom::Start(at)).ok()?;
        f.read_exact(&mut fh).ok()?;
        if be32(&fh, 8)? != salt1 || be32(&fh, 12)? != salt2 {
            break; // left over from an earlier cycle of the log
        }
        let page = be32(&fh, 0)?;
        let commit = be32(&fh, 4)?;
        if page == 0 {
            break;
        }
        pending.push((page, at + 24));
        if commit != 0 {
            for (p, off) in pending.drain(..) {
                committed.insert(p, off);
            }
            db_pages = Some(commit);
        }
        at += frame;
    }
    if committed.is_empty() {
        None
    } else {
        Some((committed, db_pages))
    }
}

impl Reader {
    pub fn page(&mut self, n: u32) -> Result<Vec<u8>, String> {
        if n == 0 || n > self.pages.max(1) + 1_000_000 {
            return Err(BAD.into());
        }
        let mut buf = vec![0u8; self.page_size];
        if let (Some(off), Some(wal)) = (self.wal_map.get(&n), self.wal.as_mut()) {
            wal.seek(SeekFrom::Start(*off)).map_err(|e| e.to_string())?;
            wal.read_exact(&mut buf).map_err(|_| BAD.to_string())?;
            return Ok(buf);
        }
        self.file
            .seek(SeekFrom::Start((n as u64 - 1) * self.page_size as u64))
            .map_err(|e| e.to_string())?;
        self.file.read_exact(&mut buf).map_err(|_| BAD.to_string())?;
        Ok(buf)
    }

    /// Walk a b-tree in order, reporting runs of cells: (page, first cell, number of cells).
    pub fn walk(&mut self, root: u32, cancel: &AtomicBool, emit: &mut dyn FnMut(u32, u16, u16)) -> Result<(), String> {
        self.walk_page(root, 0, cancel, emit)
    }

    fn walk_page(&mut self, n: u32, depth: u32, cancel: &AtomicBool, emit: &mut dyn FnMut(u32, u16, u16)) -> Result<(), String> {
        if depth > 32 {
            return Err(BAD.into());
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let p = self.page(n)?;
        let h = if n == 1 { 100 } else { 0 };
        let kind = *p.get(h).ok_or(BAD)?;
        let cells = be16(&p, h + 3).ok_or(BAD)?;
        match kind {
            0x0d | 0x0a => {
                if cells > 0 {
                    emit(n, 0, cells);
                }
            }
            0x05 | 0x02 => {
                let right = be32(&p, h + 8).ok_or(BAD)?;
                for i in 0..cells {
                    let off = be16(&p, h + 12 + 2 * i as usize).ok_or(BAD)? as usize;
                    let child = be32(&p, off).ok_or(BAD)?;
                    self.walk_page(child, depth + 1, cancel, emit)?;
                    if kind == 0x02 {
                        // The keys of an index tree are rows too (a WITHOUT ROWID table lives in one).
                        emit(n, i, 1);
                    }
                }
                self.walk_page(right, depth + 1, cancel, emit)?;
            }
            _ => return Err(BAD.into()),
        }
        Ok(())
    }

    /// `count` rows starting at row number `start`, from the runs found by `walk`.
    pub fn rows(&mut self, segs: &[Seg], start: u64, count: usize, full: bool) -> Result<Vec<Row>, String> {
        let mut out = Vec::with_capacity(count.min(1024));
        let mut s = segs.partition_point(|s| s.ord + s.cells as u64 <= start);
        let mut ord = start;
        while out.len() < count && s < segs.len() {
            let seg = segs[s];
            let page = self.page(seg.page)?;
            let h = if seg.page == 1 { 100 } else { 0 };
            let kind = *page.get(h).ok_or(BAD)?;
            let header = if kind == 0x05 || kind == 0x02 { 12 } else { 8 };
            let skip = ord.saturating_sub(seg.ord) as u16;
            let mut c = seg.first + skip;
            while c < seg.first + seg.cells && out.len() < count {
                let off = be16(&page, h + header + 2 * c as usize).ok_or(BAD)? as usize;
                out.push(self.decode_cell(&page, off, kind, full)?);
                c += 1;
                ord += 1;
            }
            s += 1;
        }
        Ok(out)
    }

    fn decode_cell(&mut self, page: &[u8], off: usize, kind: u8, full: bool) -> Result<Row, String> {
        let u = self.usable;
        let mut at = off;
        let mut rowid = None;
        if kind == 0x02 {
            at += 4; // left child pointer
        }
        let (psize, n) = varint(page, at).ok_or(BAD)?;
        at += n;
        if kind == 0x0d {
            let (id, n) = varint(page, at).ok_or(BAD)?;
            rowid = Some(id as i64);
            at += n;
        }
        let psize = psize as usize;
        // How much of the payload is on this page (SQLite's overflow rule).
        let max_local = if kind == 0x0d { u.saturating_sub(35) } else { ((u.saturating_sub(12)) * 64 / 255).saturating_sub(23) };
        let min_local = ((u.saturating_sub(12)) * 32 / 255).saturating_sub(23);
        let local = if psize <= max_local {
            psize
        } else {
            let k = min_local + (psize - min_local) % (u.saturating_sub(4)).max(1);
            if k <= max_local {
                k
            } else {
                min_local
            }
        };
        let cap = if full { PAYLOAD_FULL } else { PAYLOAD_GRID };
        let mut payload: Vec<u8> = Vec::with_capacity(local.min(cap));
        payload.extend_from_slice(page.get(at..at + local).ok_or(BAD)?);
        if psize > local {
            let mut next = be32(page, at + local).ok_or(BAD)?;
            let want = psize.min(cap);
            let mut hops = 0;
            while next != 0 && payload.len() < want && hops < 1_000_000 {
                let p = self.page(next)?;
                let take = (u.saturating_sub(4)).min(psize - payload.len()).min(p.len().saturating_sub(4));
                payload.extend_from_slice(&p[4..4 + take]);
                next = be32(&p, 0).ok_or(BAD)?;
                hops += 1;
            }
        }
        Ok(Row { rowid, values: self.decode_record(&payload, full) })
    }

    fn decode_record(&self, rec: &[u8], full: bool) -> Vec<Value> {
        let mut values = Vec::new();
        let Some((hsize, n)) = varint(rec, 0) else { return values };
        let hsize = (hsize as usize).min(rec.len());
        let mut types: Vec<u64> = Vec::new();
        let mut p = n;
        while p < hsize {
            let Some((t, n)) = varint(rec, p) else { break };
            types.push(t);
            p += n;
            if types.len() >= 4096 {
                break;
            }
        }
        let mut body = hsize;
        let (text_cap, blob_cap) = if full { (FULL_TEXT_CHARS, PAYLOAD_FULL) } else { (CELL_CHARS, 32) };
        for t in types {
            let size = match t {
                0 | 8 | 9 => 0,
                1 => 1,
                2 => 2,
                3 => 3,
                4 => 4,
                5 => 6,
                6 | 7 => 8,
                n if n >= 12 => ((n - 12) / 2) as usize,
                _ => 0,
            };
            let bytes = rec.get(body..(body + size).min(rec.len())).unwrap_or(&[]);
            let complete = bytes.len() == size;
            let v = match t {
                0 => Value::Null,
                8 => Value::Int(0),
                9 => Value::Int(1),
                1..=6 if complete => {
                    let mut v: i64 = if bytes[0] & 0x80 != 0 { -1 } else { 0 };
                    for b in bytes {
                        v = (v << 8) | *b as i64;
                    }
                    Value::Int(v)
                }
                7 if complete => Value::Real(f64::from_bits(u64::from_be_bytes(bytes.try_into().unwrap_or([0; 8])))),
                n if n >= 12 && n % 2 == 0 => Value::Blob(bytes[..bytes.len().min(blob_cap)].to_vec(), size),
                n if n >= 13 => Value::Text(self.decode_text(bytes, text_cap), size),
                _ => Value::Null, // cut off by the size limit
            };
            values.push(v);
            body += size;
        }
        values
    }

    fn decode_text(&self, bytes: &[u8], max_chars: usize) -> String {
        let text = match self.enc {
            Encoding::Utf8 => {
                // Cut by characters, not in the middle of one: look at no more than 4 bytes per character.
                let slice = &bytes[..bytes.len().min(max_chars * 4)];
                String::from_utf8_lossy(slice).into_owned()
            }
            Encoding::Utf16le | Encoding::Utf16be => {
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .take(max_chars + 1)
                    .map(|c| if self.enc == Encoding::Utf16le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
                    .collect();
                String::from_utf16_lossy(&units)
            }
        };
        if text.chars().count() > max_chars {
            let mut cut: String = text.chars().take(max_chars).collect();
            cut.push('…');
            cut
        } else {
            text
        }
    }
}

// ------------------------------------------------------------------------------------------
// CREATE TABLE
// ------------------------------------------------------------------------------------------

fn unquote(s: &str) -> String {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() >= 2 {
        let (a, z) = (b[0], b[b.len() - 1]);
        if (a == b'"' && z == b'"') || (a == b'`' && z == b'`') || (a == b'\'' && z == b'\'') {
            return s[1..s.len() - 1].replace(&format!("{0}{0}", a as char), &(a as char).to_string());
        }
        if a == b'[' && z == b']' {
            return s[1..s.len() - 1].to_string();
        }
    }
    s.to_string()
}

/// Split at commas that are not inside parentheses or quotes.
fn split_top(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for ch in body.chars() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == q || (q == '[' && ch == ']') {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' | '`' | '[' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                '(' => {
                    depth += 1;
                    cur.push(ch);
                }
                ')' => {
                    depth -= 1;
                    cur.push(ch);
                }
                ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
                _ => cur.push(ch),
            },
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// The text between the first "(" and its matching ")", and what follows.
fn paren_body(sql: &str) -> Option<(&str, &str)> {
    let start = sql.find('(')?;
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (i, ch) in sql[start..].char_indices() {
        match quote {
            Some(q) => {
                if ch == q || (q == '[' && ch == ']') {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' | '`' | '[' => quote = Some(ch),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some((&sql[start + 1..start + i], &sql[start + i + 1..]));
                    }
                }
                _ => {}
            },
        }
    }
    None
}

fn first_word(s: &str) -> (String, &str) {
    let s = s.trim_start();
    let b = s.as_bytes();
    if b.is_empty() {
        return (String::new(), "");
    }
    let end = match b[0] {
        b'"' | b'`' | b'\'' => {
            let q = b[0];
            let mut i = 1;
            while i < b.len() {
                if b[i] == q {
                    if b.get(i + 1) == Some(&q) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            i
        }
        b'[' => s.find(']').map(|i| i + 1).unwrap_or(s.len()),
        _ => s.find(|c: char| c.is_whitespace() || c == '(').unwrap_or(s.len()),
    };
    (unquote(&s[..end]), &s[end..])
}

const CONSTRAINT_WORDS: &[&str] = &[
    "PRIMARY", "NOT", "NULL", "UNIQUE", "CHECK", "DEFAULT", "COLLATE", "REFERENCES", "GENERATED", "AS", "CONSTRAINT",
];

fn parse_table(name: String, sql: String, root: u32) -> Table {
    let upper = sql.to_ascii_uppercase();
    let virtual_table = upper.trim_start().starts_with("CREATE VIRTUAL");
    let mut columns: Vec<Column> = Vec::new();
    let mut pk_list: Vec<String> = Vec::new();
    let mut without_rowid = false;
    if !virtual_table {
        if let Some((body, tail)) = paren_body(&sql) {
            without_rowid = tail.to_ascii_uppercase().contains("WITHOUT ROWID");
            for item in split_top(body) {
                let item = item.trim();
                let up = item.to_ascii_uppercase();
                let is_constraint = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
                    .iter()
                    .any(|w| up.starts_with(w) && up[w.len()..].starts_with(|c: char| c.is_whitespace() || c == '('));
                if is_constraint {
                    if let Some(at) = up.find("PRIMARY KEY") {
                        if let Some((cols, _)) = paren_body(&item[at..]) {
                            for c in split_top(cols) {
                                let (n, _) = first_word(&c);
                                pk_list.push(n);
                            }
                        }
                    }
                    continue;
                }
                let (cname, rest) = first_word(item);
                if cname.is_empty() {
                    continue;
                }
                let rest_up = rest.to_ascii_uppercase();
                // The declared type: words up to the first constraint keyword.
                let mut decl = String::new();
                let mut remaining = rest;
                loop {
                    let trimmed = remaining.trim_start();
                    if trimmed.is_empty() {
                        break;
                    }
                    let w_end = trimmed.find(|c: char| c.is_whitespace()).unwrap_or(trimmed.len());
                    let word = &trimmed[..w_end];
                    if CONSTRAINT_WORDS.contains(&word.to_ascii_uppercase().as_str()) {
                        break;
                    }
                    // A parenthesised size belongs to the type: take it whole.
                    if let Some(open) = word.find('(') {
                        let before = &trimmed[..open];
                        let Some((inner, after)) = paren_body(&trimmed[open..]) else { break };
                        if !decl.is_empty() {
                            decl.push(' ');
                        }
                        decl.push_str(before);
                        decl.push('(');
                        decl.push_str(inner);
                        decl.push(')');
                        remaining = after;
                        continue;
                    }
                    if !decl.is_empty() {
                        decl.push(' ');
                    }
                    decl.push_str(word);
                    remaining = &trimmed[w_end..];
                }
                let generated = rest_up.contains("GENERATED ALWAYS")
                    || rest_up.trim_start().starts_with("AS (")
                    || rest_up.contains(" AS (");
                let stored_generated = rest_up.contains("STORED");
                let default = rest_up.find("DEFAULT").map(|at| {
                    let tail = rest[at + 7..].trim_start();
                    if tail.starts_with('(') {
                        paren_body(tail).map(|(i, _)| format!("({i})")).unwrap_or_default()
                    } else {
                        first_word(tail).0
                    }
                });
                columns.push(Column {
                    name: cname,
                    decl,
                    pk: if rest_up.contains("PRIMARY KEY") { Some(0) } else { None },
                    not_null: rest_up.contains("NOT NULL"),
                    default: default.filter(|d| !d.is_empty()),
                    stored: !generated || stored_generated,
                    generated,
                });
            }
        }
    }
    // Primary key from a table constraint, with its order.
    if !pk_list.is_empty() {
        for c in columns.iter_mut() {
            c.pk = None;
        }
        for (i, n) in pk_list.iter().enumerate() {
            if let Some(c) = columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(n)) {
                c.pk = Some(i);
            }
        }
    }
    columns.truncate(MAX_COLUMNS);
    let pks = columns.iter().filter(|c| c.pk.is_some()).count();
    let rowid_alias = if !without_rowid && !virtual_table && pks == 1 {
        columns.iter().position(|c| c.pk.is_some() && c.decl.eq_ignore_ascii_case("INTEGER"))
    } else {
        None
    };
    // Record order: stored columns in table order; a WITHOUT ROWID table stores its primary key columns first.
    let mut order: Vec<usize> = Vec::new();
    if without_rowid {
        let mut keys: Vec<(usize, usize)> = columns.iter().enumerate().filter_map(|(i, c)| c.pk.map(|p| (p, i))).collect();
        keys.sort();
        order.extend(keys.iter().map(|(_, i)| *i));
    }
    for (i, c) in columns.iter().enumerate() {
        if c.stored && !order.contains(&i) {
            order.push(i);
        }
    }
    Table { name, sql, root, columns, without_rowid, virtual_table, rowid_alias, order }
}

// ------------------------------------------------------------------------------------------
// What kind of database is this?
// ------------------------------------------------------------------------------------------

fn guess_kind(db: &Database) -> Option<&'static str> {
    let has = |n: &str| db.tables.iter().any(|t| t.name.eq_ignore_ascii_case(n));
    let has_col = |t: &str, c: &str| {
        db.tables
            .iter()
            .find(|x| x.name.eq_ignore_ascii_case(t))
            .map_or(false, |x| x.columns.iter().any(|y| y.name.eq_ignore_ascii_case(c)))
    };
    Some(if has("moz_places") {
        "Firefox history and bookmarks"
    } else if has("moz_cookies") {
        "Firefox cookies"
    } else if has("urls") && has("visits") {
        "Chrome / Edge browsing history"
    } else if has("cookies") && has_col("cookies", "host_key") {
        "Chrome / Edge cookies"
    } else if has("gpkg_contents") || db.application_id == 0x4750_4b47 {
        "GeoPackage (map data)"
    } else if (has("tiles") && has("metadata")) || db.application_id == 0x4d50_4244 {
        "MBTiles (map tiles)"
    } else if has("message") && has("handle") && has("chat") {
        "Apple Messages"
    } else if has("message") && has("jid") {
        "WhatsApp"
    } else if has("room_master_table") {
        "Android Room database"
    } else if has("android_metadata") {
        "Android app database"
    } else if has("ItemTable") && db.tables.len() <= 3 {
        "Key-value store (VS Code / Electron state)"
    } else if has("django_migrations") {
        "Django database"
    } else if has("__EFMigrationsHistory") {
        "Entity Framework Core database"
    } else if has("alembic_version") {
        "Alembic-managed database"
    } else if has("Z_PRIMARYKEY") && has("Z_METADATA") {
        "Core Data store"
    } else if has("schema_migrations") {
        "Database with migrations (Rails and others)"
    } else {
        return None;
    })
}

/// A readable date for a number in a column that looks like a date: Unix seconds / ms / µs, Chrome / WebKit µs,
/// Apple (Cocoa) seconds.
pub fn guess_time(column: &str, v: i64) -> Option<String> {
    let name = column.to_ascii_lowercase();
    let hinted = ["time", "date", "_at", "created", "modified", "updated", "stamp", "visit", "expire", "expir", "last_"]
        .iter()
        .any(|h| name.contains(h));
    if !hinted || v <= 0 {
        return None;
    }
    let secs: i64 = if (946_684_800..4_102_444_800).contains(&v) {
        v
    } else if (946_684_800_000..4_102_444_800_000).contains(&v) {
        v / 1000
    } else if (946_684_800_000_000..4_102_444_800_000_000).contains(&v) {
        v / 1_000_000
    } else if (12_000_000_000_000_000..13_500_000_000_000_000).contains(&v) {
        v / 1_000_000 - 11_644_473_600
    } else if v < 946_684_800 && v > 100_000_000 {
        v + 978_307_200 // seconds since 2001-01-01
    } else {
        return None;
    };
    let dt = chrono::DateTime::from_timestamp(secs, 0)?;
    Some(dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
}

pub fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}


// ==== VIEW ====

const CHUNK: u64 = 64;
const ROW_H: f32 = 22.0;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The runs of cells of one table, filled in by a background thread while the table can already be browsed.
#[derive(Default)]
struct SegIndex {
    segs: Vec<Seg>,
    total: u64,
    done: bool,
    error: Option<String>,
}

type Shared = Arc<Mutex<SegIndex>>;

fn spawn_index(db: &Arc<Database>, root: u32, ctx: &egui::Context) -> (Shared, Arc<AtomicBool>) {
    let shared: Shared = Arc::new(Mutex::new(SegIndex::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let (db, ctx, out, stop) = (db.clone(), ctx.clone(), shared.clone(), cancel.clone());
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
            let mut reader = db.reader()?;
            let mut buf: Vec<Seg> = Vec::new();
            let mut ord = 0u64;
            let flush = |buf: &mut Vec<Seg>, ord: u64| {
                let mut g = lock(&out);
                g.segs.extend(buf.drain(..));
                g.total = ord;
                drop(g);
                ctx.request_repaint();
            };
            reader.walk(root, &stop, &mut |page, first, cells| {
                buf.push(Seg { page, first, cells, ord });
                ord += cells as u64;
                if buf.len() >= 256 {
                    flush(&mut buf, ord);
                }
            })?;
            flush(&mut buf, ord);
            Ok(())
        }));
        let mut g = lock(&out);
        g.done = true;
        g.error = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_) => Some("The table could not be read".into()),
        };
        drop(g);
        ctx.request_repaint();
    });
    (shared, cancel)
}

struct TableState {
    index: Shared,
    cancel: Arc<AtomicBool>,
    cache: HashMap<u64, Vec<Row>>,
    error: Option<String>,
}

impl Drop for TableState {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Table(usize),
    View(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Data,
    Structure,
}

struct Hit {
    ord: u64,
    col: usize,
    start: usize,
    end: usize,
}

struct Search {
    hits: Arc<Mutex<Vec<Hit>>>,
    done: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

enum DetailKind {
    Null,
    Text(String),
    Number(String, Option<String>),
    Blob { hex: String, len: usize, image: Option<egui::TextureHandle>, mime: Option<&'static str> },
    Error(String),
}

struct Detail {
    title: String,
    /// What "copy" puts on the clipboard.
    copy: String,
    kind: DetailKind,
}

pub struct DbView {
    db: Arc<Database>,
    reader: Option<Reader>,
    entries: Vec<Entry>,
    sel: usize,
    tab: Tab,
    filter: String,
    state: HashMap<usize, TableState>,
    counts: Arc<Mutex<Vec<Option<u64>>>>,
    cell: Option<(u64, usize)>,
    detail: Option<Detail>,
    pub find: FindBar,
    search: Option<Search>,
    hits: Vec<Hit>,
    hit_map: HashMap<(u64, usize), Vec<(usize, usize, usize)>>,
    scroll_to_row: Option<usize>,
    ctx: egui::Context,
}

/// Cell text as shown (and searched): one line.
fn shown(v: &Value) -> Option<String> {
    Some(match v {
        Value::Int(n) => n.to_string(),
        Value::Real(f) => real_text(*f),
        Value::Text(s, _) => s.replace(['\n', '\r', '\t'], " "),
        _ => return None,
    })
}

fn real_text(f: f64) -> String {
    if f.is_finite() && f == f.trunc() && f.abs() < 1e15 {
        format!("{f:.1}")
    } else {
        format!("{f}")
    }
}

fn image_kind(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG") {
        Some("PNG")
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("JPEG")
    } else if head.starts_with(b"GIF8") {
        Some("GIF")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("WebP")
    } else if head.starts_with(b"BM") && head.len() > 14 {
        Some("BMP")
    } else {
        None
    }
}

fn blob_label(head: &[u8], len: usize) -> String {
    match image_kind(head) {
        Some(k) => format!("{k} image · {}", human_bytes(len as u64)),
        None => format!("BLOB · {}", human_bytes(len as u64)),
    }
}

fn hex_dump(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (i, line) in bytes.chunks(16).take(256).enumerate() {
        out.push_str(&format!("{:08x}  ", i * 16));
        for j in 0..16 {
            match line.get(j) {
                Some(b) => out.push_str(&format!("{b:02x} ")),
                None => out.push_str("   "),
            }
            if j == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for b in line {
            out.push(if (0x20..0x7f).contains(b) { *b as char } else { '.' });
        }
        out.push_str("|\n");
    }
    out
}

fn count_text(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

impl DbView {
    pub fn new(ctx: &egui::Context, db: Database) -> Self {
        let db = Arc::new(db);
        let mut entries: Vec<Entry> = (0..db.tables.len()).map(Entry::Table).collect();
        entries.extend((0..db.views.len()).map(Entry::View));
        let counts = Arc::new(Mutex::new(vec![None; db.tables.len()]));
        // Row counts for the list on the left: cheap for ordinary files, skipped for very large ones.
        if db.file_size <= 200 << 20 {
            let (db2, counts2, ctx2) = (db.clone(), counts.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let Ok(mut reader) = db2.reader() else { return };
                    for (i, t) in db2.tables.iter().enumerate() {
                        if t.root == 0 || t.virtual_table {
                            continue;
                        }
                        let mut n = 0u64;
                        let stop = AtomicBool::new(false);
                        if reader.walk(t.root, &stop, &mut |_, _, cells| n += cells as u64).is_ok() {
                            lock(&counts2)[i] = Some(n);
                            ctx2.request_repaint();
                        }
                    }
                }));
            });
        }
        let first = entries
            .iter()
            .position(|e| matches!(e, Entry::Table(i) if !db.tables[*i].is_system()))
            .unwrap_or(0);
        let reader = db.reader().ok();
        let mut view = Self {
            db,
            reader,
            entries,
            sel: first,
            tab: Tab::Data,
            filter: String::new(),
            state: HashMap::new(),
            counts,
            cell: None,
            detail: None,
            find: FindBar::new(),
            search: None,
            hits: Vec::new(),
            hit_map: HashMap::new(),
            scroll_to_row: None,
            ctx: ctx.clone(),
        };
        view.select(first);
        view
    }

    pub fn chips(&self) -> Vec<Chip> {
        let mut chips = vec![chip(icons::DATABASE, format!("SQLite · {} tables", self.db.tables.iter().filter(|t| !t.is_system()).count()))];
        if let Some(Entry::Table(i)) = self.entries.get(self.sel) {
            if let Some(n) = self.row_count(*i) {
                chips.push(chip(icons::LIST_NUMBERS, format!("{} rows", count_text(n))));
            }
        }
        chips
    }

    fn row_count(&self, ti: usize) -> Option<u64> {
        if let Some(st) = self.state.get(&ti) {
            let g = lock(&st.index);
            if g.done {
                return Some(g.total);
            }
        }
        lock(&self.counts).get(ti).copied().flatten()
    }

    fn select(&mut self, at: usize) {
        self.sel = at;
        self.cell = None;
        self.detail = None;
        self.hits.clear();
        self.hit_map.clear();
        self.search = None;
        match self.entries.get(at).copied() {
            Some(Entry::Table(ti)) => {
                let t = &self.db.tables[ti];
                if t.virtual_table || t.root == 0 {
                    self.tab = Tab::Structure;
                } else {
                    self.ensure_state(ti);
                }
            }
            Some(Entry::View(_)) => self.tab = Tab::Structure,
            None => {}
        }
        if self.find.open && self.tab == Tab::Data {
            self.start_search();
        }
    }

    fn ensure_state(&mut self, ti: usize) {
        if !self.state.contains_key(&ti) {
            let root = self.db.tables[ti].root;
            let (index, cancel) = spawn_index(&self.db, root, &self.ctx);
            // Only a few tables are kept: the others are dropped (their threads stop).
            if self.state.len() >= 6 {
                self.state.clear();
            }
            self.state.insert(ti, TableState { index, cancel, cache: HashMap::new(), error: None });
        }
    }

    // ---- Find ----

    fn start_search(&mut self) {
        self.search = None;
        self.hits.clear();
        self.hit_map.clear();
        self.find.count = 0;
        self.find.current = 0;
        self.find.capped = false;
        let Some(Entry::Table(ti)) = self.entries.get(self.sel).copied() else { return };
        if self.find.query.is_empty() || self.tab != Tab::Data {
            return;
        }
        let Some(st) = self.state.get(&ti) else { return };
        let (index, table, db, ctx) = (st.index.clone(), self.db.tables[ti].clone(), self.db.clone(), self.ctx.clone());
        let (query, case) = (self.find.query.clone(), self.find.case);
        let hits: Arc<Mutex<Vec<Hit>>> = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (h2, d2, c2) = (hits.clone(), done.clone(), cancel.clone());
        std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(needle) = find::Needle::new(&query, case) else { return };
                let Ok(mut reader) = db.reader() else { return };
                let mut ord = 0u64;
                let mut found: Vec<(usize, usize)> = Vec::new();
                'scan: loop {
                    if c2.load(Ordering::Relaxed) {
                        return;
                    }
                    let (rows, finished) = {
                        let g = lock(&index);
                        if ord >= g.total {
                            if g.done {
                                break 'scan;
                            }
                            drop(g);
                            std::thread::sleep(std::time::Duration::from_millis(15));
                            continue;
                        }
                        let rows = reader.rows(&g.segs, ord, 256, false).unwrap_or_default();
                        (rows, g.done)
                    };
                    let _ = finished;
                    if rows.is_empty() {
                        break;
                    }
                    let mut fresh: Vec<Hit> = Vec::new();
                    for (k, row) in rows.into_iter().enumerate() {
                        let row = table.project(row);
                        for (c, v) in row.values.iter().enumerate() {
                            let Some(text) = shown(v) else { continue };
                            found.clear();
                            find::find_in(&text, &needle, &mut found);
                            for &(start, end) in &found {
                                fresh.push(Hit { ord: ord + k as u64, col: c, start, end });
                            }
                        }
                    }
                    ord += 256;
                    if !fresh.is_empty() {
                        let mut g = lock(&h2);
                        g.extend(fresh);
                        let capped = g.len() >= find::MAX_HITS;
                        drop(g);
                        ctx.request_repaint();
                        if capped {
                            break;
                        }
                    }
                }
            }));
            d2.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });
        self.search = Some(Search { hits, done, cancel });
    }

    /// Take over the hits found so far; returns true when the current match should be shown.
    fn poll_search(&mut self) {
        let Some(search) = &self.search else { return };
        let g = lock(&search.hits);
        let had = self.hits.len();
        if g.len() > had {
            for (k, h) in g.iter().enumerate().skip(had) {
                self.hit_map.entry((h.ord, h.col)).or_default().push((h.start, h.end, k));
            }
            self.hits.extend(g[had..].iter().map(|h| Hit { ord: h.ord, col: h.col, start: h.start, end: h.end }));
        }
        drop(g);
        self.find.count = self.hits.len();
        self.find.capped = self.hits.len() >= find::MAX_HITS;
        self.find.busy = !search.done.load(Ordering::Relaxed);
        if had == 0 && !self.hits.is_empty() {
            self.find.current = 0;
            self.scroll_to_row = Some(self.hits[0].ord as usize);
        }
    }

    // ---- detail pane ----

    fn load_detail(&mut self, ti: usize, ord: u64, col: usize) {
        let table = &self.db.tables[ti];
        let Some(st) = self.state.get(&ti) else { return };
        let Some(reader) = self.reader.as_mut() else { return };
        let col_name = table.columns.get(col).map(|c| c.name.clone()).unwrap_or_else(|| format!("column {}", col + 1));
        let mut title = format!("{}.{} · row {}", table.name, col_name, count_text(ord + 1));
        let rows = {
            let g = lock(&st.index);
            reader.rows(&g.segs, ord, 1, true)
        };
        let row = match rows {
            Ok(mut r) if !r.is_empty() => table.project(r.remove(0)),
            Ok(_) => return,
            Err(e) => {
                self.detail = Some(Detail { title, copy: String::new(), kind: DetailKind::Error(e) });
                return;
            }
        };
        let value = row.values.get(col).cloned().unwrap_or(Value::Null);
        let (copy, kind) = match value {
            Value::Null => (String::new(), DetailKind::Null),
            Value::Computed => (String::new(), DetailKind::Error("A generated column: it is calculated by SQLite, not stored in the file".into())),
            Value::Int(n) => {
                title.push_str(" · INTEGER");
                (n.to_string(), DetailKind::Number(n.to_string(), guess_time(&col_name, n)))
            }
            Value::Real(f) => {
                title.push_str(" · REAL");
                (real_text(f), DetailKind::Number(format!("{f}"), None))
            }
            Value::Text(s, len) => {
                title.push_str(&format!(" · TEXT · {}", human_bytes(len as u64)));
                (s.clone(), DetailKind::Text(s))
            }
            Value::Blob(bytes, len) => {
                let mime = image_kind(&bytes);
                title.push_str(&format!(" · BLOB · {}", human_bytes(len as u64)));
                let mut image = None;
                if mime.is_some() && bytes.len() == len {
                    if let Ok(img) = image::load_from_memory(&bytes) {
                        let img = img.thumbnail(1200, 1200).to_rgba8();
                        let (w, h) = (img.width() as usize, img.height() as usize);
                        let color = egui::ColorImage::from_rgba_unmultiplied([w, h], img.as_raw());
                        image = Some(self.ctx.load_texture("db-blob", color, egui::TextureOptions::LINEAR));
                    }
                }
                let hex = hex_dump(&bytes[..bytes.len().min(4096)]);
                (hex.clone(), DetailKind::Blob { hex, len, image, mime })
            }
        };
        self.detail = Some(Detail { title, copy, kind });
    }

    // ---- UI ----

    pub fn ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        // Find (Ctrl+F)
        self.find.ui(&ctx, ui.max_rect(), ui.id().with("db_find"));
        if !self.find.open {
            if self.search.is_some() {
                self.search = None;
                self.hits.clear();
                self.hit_map.clear();
            }
        } else {
            if self.find.take_changed() {
                self.start_search();
            }
            self.poll_search();
            let step = self.find.take_step();
            if step != 0 && self.find.count > 0 {
                self.find.advance(step);
                if let Some(h) = self.hits.get(self.find.current) {
                    self.scroll_to_row = Some(h.ord as usize);
                }
            }
            if self.find.busy {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
        }

        egui::SidePanel::left("db_side")
            .frame(egui::Frame::none().fill(theme::PANEL_FILL).inner_margin(egui::Margin::same(8.0)))
            .resizable(true)
            .default_width(230.0)
            .width_range(150.0..=440.0)
            .show_inside(ui, |ui| self.sidebar(ui));
        egui::CentralPanel::default().frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(10.0, 6.0))).show_inside(ui, |ui| self.main(ui));
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        if let Some(guess) = self.db.guess {
            ui.label(RichText::new(guess).size(12.5).color(theme::ACCENT));
            ui.add_space(4.0);
        }
        if self.entries.len() > 10 {
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width(f32::INFINITY));
            ui.add_space(4.0);
        }
        let needle = self.filter.to_lowercase();
        let mut clicked: Option<usize> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let mut last_group = "";
            for (at, entry) in self.entries.iter().enumerate() {
                let (name, icon, group, right, dim) = match *entry {
                    Entry::Table(i) => {
                        let t = &self.db.tables[i];
                        let n = self.row_count(i).map(count_text).unwrap_or_default();
                        (t.name.as_str(), if t.virtual_table { icons::CUBE } else { icons::TABLE }, if t.is_system() { "System" } else { "Tables" }, n, t.is_system())
                    }
                    Entry::View(i) => (self.db.views[i].name.as_str(), icons::EYE, "Views", String::new(), false),
                };
                if !needle.is_empty() && !name.to_lowercase().contains(&needle) {
                    continue;
                }
                if group != last_group {
                    last_group = group;
                    ui.add_space(6.0);
                    ui.label(RichText::new(group.to_uppercase()).size(11.0).color(Color32::from_gray(120)));
                }
                if entry_row(ui, at == self.sel, icon, name, &right, dim).clicked() {
                    clicked = Some(at);
                }
            }
            ui.add_space(14.0);
            self.info_ui(ui);
        });
        if let Some(at) = clicked {
            if at != self.sel {
                self.select(at);
            }
        }
    }

    fn info_ui(&self, ui: &mut Ui) {
        ui.label(RichText::new("DATABASE").size(11.0).color(Color32::from_gray(120)));
        let db = &self.db;
        let mut rows: Vec<(&str, String)> = vec![
            ("Size", human_bytes(db.file_size)),
            ("Pages", format!("{} × {}", count_text(db.page_count as u64), human_bytes(db.page_size as u64))),
            (
                "Encoding",
                match db.encoding {
                    Encoding::Utf8 => "UTF-8",
                    Encoding::Utf16le => "UTF-16 LE",
                    Encoding::Utf16be => "UTF-16 BE",
                }
                .to_string(),
            ),
        ];
        if db.sqlite_version > 0 {
            rows.push(("SQLite", format!("{}.{}.{}", db.sqlite_version / 1_000_000, db.sqlite_version / 1000 % 1000, db.sqlite_version % 1000)));
        }
        if db.user_version != 0 {
            rows.push(("user_version", db.user_version.to_string()));
        }
        if db.application_id != 0 {
            rows.push(("application_id", format!("{:#010x}", db.application_id)));
        }
        if db.freelist > 0 {
            rows.push(("Free pages", count_text(db.freelist as u64)));
        }
        if db.wal_pages > 0 {
            rows.push(("Write-ahead log", format!("{} newer pages applied", db.wal_pages)));
        }
        rows.push(("Indexes", db.indexes.len().to_string()));
        if !db.triggers.is_empty() {
            rows.push(("Triggers", db.triggers.len().to_string()));
        }
        egui::Grid::new("db_info").num_columns(2).spacing([10.0, 3.0]).show(ui, |ui| {
            for (k, v) in rows {
                ui.label(RichText::new(k).size(12.5).color(Color32::from_gray(140)));
                ui.label(RichText::new(v).size(12.5));
                ui.end_row();
            }
        });
    }

    fn main(&mut self, ui: &mut Ui) {
        let Some(entry) = self.entries.get(self.sel).copied() else {
            ui.centered_and_justified(|ui| ui.weak("This database has no tables"));
            return;
        };
        let (name, can_browse) = match entry {
            Entry::Table(i) => {
                let t = &self.db.tables[i];
                (t.name.clone(), !(t.virtual_table || t.root == 0))
            }
            Entry::View(i) => (self.db.views[i].name.clone(), false),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(&name).size(17.0).strong());
            if let Entry::Table(i) = entry {
                if let Some(n) = self.row_count(i) {
                    ui.label(RichText::new(format!("{} rows", count_text(n))).color(Color32::from_gray(140)));
                } else if can_browse {
                    ui.label(RichText::new("counting rows…").color(Color32::from_gray(120)));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if can_browse {
                    let before = self.tab;
                    ui.selectable_value(&mut self.tab, Tab::Structure, "Structure");
                    ui.selectable_value(&mut self.tab, Tab::Data, "Data");
                    if before != self.tab && self.find.open {
                        self.start_search();
                    }
                }
            });
        });
        ui.add_space(2.0);
        ui.separator();
        match (self.tab, entry) {
            (Tab::Data, Entry::Table(i)) if can_browse => self.data_ui(ui, i),
            _ => self.structure_ui(ui, entry),
        }
    }

    fn data_ui(&mut self, ui: &mut Ui, ti: usize) {
        self.ensure_state(ti);
        // The detail pane (bottom) first, so the grid takes what is left.
        let mut close_detail = false;
        if let Some(detail) = &self.detail {
            egui::TopBottomPanel::bottom("db_detail")
                .resizable(true)
                .default_height(170.0)
                .height_range(80.0..=520.0)
                .frame(egui::Frame::none().fill(theme::CARD_FILL).inner_margin(egui::Margin::same(8.0)))
                .show_inside(ui, |ui| close_detail = detail_ui(ui, detail));
        }
        if close_detail {
            self.detail = None;
            self.cell = None;
        }

        let DbView { db, reader, state, hit_map, find, scroll_to_row, cell, .. } = self;
        let table = &db.tables[ti];
        let Some(st) = state.get_mut(&ti) else { return };
        let Some(reader) = reader.as_mut() else {
            ui.colored_label(Color32::LIGHT_RED, "The file could not be opened for reading");
            return;
        };
        let idx = lock(&st.index);
        if let Some(e) = idx.error.clone().or_else(|| st.error.clone()) {
            ui.colored_label(Color32::LIGHT_RED, e);
        }
        let total = idx.total as usize;
        if !idx.done {
            let t = idx.total;
            st.cache.retain(|k, _| k + CHUNK <= t); // a half-filled last chunk must not stay cached
        }
        if total == 0 {
            ui.centered_and_justified(|ui| ui.weak(if idx.done { "This table is empty" } else { "Reading…" }));
            return;
        }
        // Columns: the declared ones (or, if the CREATE statement could not be read, as many as the first row has).
        let ncols = if table.columns.is_empty() {
            cached(&mut st.cache, reader, &idx.segs, table, 0, &mut st.error).map_or(0, |r| r.values.len())
        } else {
            table.columns.len()
        };
        let marking = find.open && !hit_map.is_empty();
        let current = find.current;
        let scroll = scroll_to_row.take();
        let mut picked: Option<(u64, usize)> = None;
        let selected = *cell;

        ui.push_id(("db_grid", ti), |ui| egui::ScrollArea::horizontal().auto_shrink([false, false]).show(ui, |ui| {
            let mut b = TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .cell_layout(Layout::left_to_right(Align::Center))
                .column(GridColumn::initial(64.0).at_least(40.0));
            for c in 0..ncols {
                let w = match table.columns.get(c).map(|c| c.decl.to_ascii_uppercase()) {
                    Some(t) if t.contains("INT") || t.contains("REAL") || t.contains("BOOL") => 90.0,
                    Some(t) if t.contains("BLOB") => 110.0,
                    _ => 170.0,
                };
                b = b.column(GridColumn::initial(w).at_least(40.0).clip(true));
            }
            if let Some(r) = scroll {
                b = b.scroll_to_row(r.min(total.saturating_sub(1)), Some(Align::Center));
            }
            b.header(38.0, |mut header| {
                header.col(|ui| {
                    ui.weak(if table.has_rowid() { "rowid" } else { "#" });
                });
                for c in 0..ncols {
                    header.col(|ui| {
                        let col = table.columns.get(c);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let name = col.map(|c| c.name.clone()).unwrap_or_else(|| format!("column {}", c + 1));
                            if col.map_or(false, |c| c.pk.is_some()) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 3.0;
                                    ui.label(RichText::new(icons::KEY).family(theme::icon_family()).size(12.0).color(theme::ACCENT));
                                    ui.strong(name);
                                });
                            } else {
                                ui.strong(name);
                            }
                            let decl = col.map(|c| c.decl.as_str()).unwrap_or("");
                            ui.label(RichText::new(if decl.is_empty() { "—" } else { decl }).size(11.0).color(Color32::from_gray(120)));
                        });
                    });
                }
            })
            .body(|body| {
                body.rows(ROW_H, total, |mut row| {
                    let ord = row.index() as u64;
                    let Some(r) = cached(&mut st.cache, reader, &idx.segs, table, ord, &mut st.error) else {
                        row.col(|ui| {
                            ui.weak("…");
                        });
                        return;
                    };
                    row.col(|ui| {
                        let label = match r.rowid {
                            Some(id) if table.has_rowid() => id.to_string(),
                            _ => (ord + 1).to_string(),
                        };
                        ui.label(RichText::new(label).monospace().size(12.0).color(Color32::from_gray(120)));
                    });
                    for c in 0..ncols {
                        row.col(|ui| {
                            let Some(v) = r.values.get(c) else { return };
                            let name = table.columns.get(c).map(|c| c.name.as_str()).unwrap_or("");
                            let hits = if marking { hit_map.get(&(ord, c)) } else { None };
                            if cell_ui(ui, v, name, hits, current, selected == Some((ord, c))) {
                                picked = Some((ord, c));
                            }
                        });
                    }
                });
            });
        }));
        drop(idx);
        if let Some((ord, c)) = picked {
            self.cell = Some((ord, c));
            self.load_detail(ti, ord, c);
        }
    }

    fn structure_ui(&mut self, ui: &mut Ui, entry: Entry) {
        let db = self.db.clone();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(6.0);
            let (sql, table_name) = match entry {
                Entry::Table(i) => {
                    let t = &db.tables[i];
                    if !t.columns.is_empty() {
                        ui.label(RichText::new("Columns").strong());
                        egui::Grid::new("db_columns").striped(true).num_columns(5).spacing([18.0, 5.0]).show(ui, |ui| {
                            for h in ["Name", "Type", "Key", "Not null", "Default"] {
                                ui.label(RichText::new(h).size(12.0).color(Color32::from_gray(130)));
                            }
                            ui.end_row();
                            for c in &t.columns {
                                ui.label(RichText::new(&c.name).strong());
                                ui.label(if c.decl.is_empty() { "—".to_string() } else { c.decl.clone() });
                                ui.label(if c.pk.is_some() { "primary key" } else { "" });
                                ui.label(if c.not_null { "yes" } else { "" });
                                ui.label(c.default.clone().unwrap_or_default());
                                ui.end_row();
                            }
                        });
                        let mut notes: Vec<&str> = Vec::new();
                        if t.without_rowid {
                            notes.push("WITHOUT ROWID table");
                        }
                        if t.rowid_alias.is_some() {
                            notes.push("the primary key is the rowid");
                        }
                        if t.columns.iter().any(|c| c.generated) {
                            notes.push("generated columns are not stored in the file");
                        }
                        if !notes.is_empty() {
                            ui.label(RichText::new(notes.join(" · ")).size(12.0).color(Color32::from_gray(130)));
                        }
                        ui.add_space(10.0);
                    }
                    if t.virtual_table {
                        ui.label(RichText::new("A virtual table: its rows come from an SQLite extension (such as full-text search) and cannot be read without it. The tables it keeps its data in are listed on the left.").color(Color32::from_gray(150)));
                        ui.add_space(8.0);
                    }
                    (t.sql.clone(), Some(t.name.clone()))
                }
                Entry::View(i) => (db.views[i].sql.clone(), None),
            };
            if let Some(tn) = &table_name {
                let indexes: Vec<_> = db.indexes.iter().filter(|x| x.table.eq_ignore_ascii_case(tn)).collect();
                if !indexes.is_empty() {
                    ui.label(RichText::new("Indexes").strong());
                    for x in indexes {
                        let unique = x.sql.to_ascii_uppercase().starts_with("CREATE UNIQUE");
                        ui.label(format!("{}{}", x.name, if unique { "  (unique)" } else { "" })).on_hover_text(x.sql.clone());
                    }
                    ui.add_space(10.0);
                }
                let triggers: Vec<_> = db.triggers.iter().filter(|x| x.table.eq_ignore_ascii_case(tn)).collect();
                if !triggers.is_empty() {
                    ui.label(RichText::new("Triggers").strong());
                    for x in triggers {
                        ui.label(&x.name).on_hover_text(x.sql.clone());
                    }
                    ui.add_space(10.0);
                }
            }
            ui.horizontal(|ui| {
                ui.label(RichText::new("SQL").strong());
                if crate::theme::icon_button(ui, icons::COPY_SIMPLE, "Copy", false, true).clicked() {
                    let text = sql.clone();
                    ui.ctx().output_mut(|o| o.copied_text = text);
                }
            });
            let mut text: &str = sql.as_str();
            ui.add(egui::TextEdit::multiline(&mut text).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
        });
    }
}

/// A row of the list on the left.
fn entry_row(ui: &mut Ui, selected: bool, icon: &str, name: &str, right: &str, dim: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, 5.0, theme::ACCENT.gamma_multiply(0.30));
    } else if response.hovered() {
        painter.rect_filled(rect, 5.0, Color32::from_white_alpha(14));
    }
    let tone = if dim { Color32::from_gray(130) } else { Color32::from_gray(225) };
    painter.text(rect.left_center() + vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, icon, FontId::new(15.0, theme::icon_family()), if selected { theme::ACCENT } else { tone });
    let right_w = if right.is_empty() { 0.0 } else { painter.layout_no_wrap(right.to_string(), FontId::proportional(12.0), tone).size().x + 8.0 };
    let clip = egui::Rect::from_min_max(rect.min, egui::pos2(rect.right() - right_w - 4.0, rect.bottom()));
    painter.with_clip_rect(clip).text(rect.left_center() + vec2(30.0, 0.0), egui::Align2::LEFT_CENTER, name, FontId::proportional(14.0), tone);
    if !right.is_empty() {
        painter.text(rect.right_center() - vec2(8.0, 0.0), egui::Align2::RIGHT_CENTER, right, FontId::proportional(12.0), Color32::from_gray(125));
    }
    response
}

/// One grid cell. Returns true when it was clicked.
fn cell_ui(ui: &mut Ui, v: &Value, column: &str, hits: Option<&Vec<(usize, usize, usize)>>, current: usize, selected: bool) -> bool {
    let weak = Color32::from_gray(120);
    let normal = ui.visuals().text_color();
    let (text, color, right) = match v {
        Value::Null => ("NULL".to_string(), weak, false),
        Value::Computed => ("(generated)".to_string(), weak, false),
        Value::Int(_) | Value::Real(_) => (shown(v).unwrap_or_default(), normal, true),
        Value::Text(..) => (shown(v).unwrap_or_default(), normal, false),
        Value::Blob(head, len) => (blob_label(head, *len), Color32::from_rgb(150, 170, 210), false),
    };
    let response = match hits {
        Some(list) if matches!(v, Value::Text(..) | Value::Int(_) | Value::Real(_)) => {
            let ranges: Vec<(usize, usize)> = list.iter().map(|h| (h.0, h.1)).collect();
            let cur = list.iter().position(|h| h.2 == current);
            let job = egui::text::LayoutJob::single_section(
                text,
                egui::TextFormat { font_id: egui::TextStyle::Body.resolve(ui.style()), color, ..Default::default() },
            );
            ui.add(egui::Label::new(find::mark_job(job, &ranges, cur)).wrap_mode(egui::TextWrapMode::Truncate).sense(Sense::click()))
        }
        _ => {
            let label = egui::Label::new(RichText::new(text).color(color)).wrap_mode(egui::TextWrapMode::Truncate).sense(Sense::click());
            if right {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.add(label)).inner
            } else {
                ui.add(label)
            }
        }
    };
    if selected {
        ui.painter().rect_filled(response.rect.expand2(vec2(4.0, 1.0)), 3.0, theme::ACCENT.gamma_multiply(0.28));
    }
    // A tooltip only where it adds something: a date behind a number, or the start of a long text.
    let tip: Option<String> = match v {
        Value::Int(n) => guess_time(column, *n),
        Value::Text(s, len) if *len > 60 => Some(s.chars().take(500).collect()),
        _ => None,
    };
    if let Some(tip) = tip {
        response.clone().on_hover_ui(|ui| {
            ui.set_max_width(380.0);
            ui.label(tip);
        });
    }
    response.context_menu(|ui| {
        if ui.button("Copy value").clicked() {
            let s = match v {
                Value::Text(s, _) => s.clone(),
                Value::Blob(h, n) => format!("{} bytes ({})", n, blob_label(h, *n)),
                other => shown(other).unwrap_or_default(),
            };
            ui.ctx().output_mut(|o| o.copied_text = s);
            ui.close_menu();
        }
    });
    response.clicked()
}

/// One chunk of rows (cached) -> the row.
fn cached<'a>(
    cache: &'a mut HashMap<u64, Vec<Row>>,
    reader: &mut Reader,
    segs: &[Seg],
    table: &Table,
    ord: u64,
    error: &mut Option<String>,
) -> Option<&'a Row> {
    let chunk = ord - ord % CHUNK;
    if !cache.contains_key(&chunk) {
        if cache.len() > 96 {
            cache.retain(|k, _| k.abs_diff(chunk) <= 16 * CHUNK);
        }
        let rows = match reader.rows(segs, chunk, CHUNK as usize, false) {
            Ok(rows) => rows.into_iter().map(|r| table.project(r)).collect(),
            Err(e) => {
                *error = Some(e);
                Vec::new()
            }
        };
        cache.insert(chunk, rows);
    }
    cache.get(&chunk)?.get((ord - chunk) as usize)
}

/// The pane under the grid. Returns true when it should close.
fn detail_ui(ui: &mut Ui, d: &Detail) -> bool {
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(&d.title).monospace().size(12.0).color(Color32::from_gray(150)));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::icon_button(ui, icons::X, "Close", false, true).clicked() {
                close = true;
            }
            if !d.copy.is_empty() && theme::icon_button(ui, icons::COPY_SIMPLE, "Copy", false, true).clicked() {
                let text = d.copy.clone();
                ui.ctx().output_mut(|o| o.copied_text = text);
            }
        });
    });
    ui.add_space(2.0);
    match &d.kind {
        DetailKind::Null => {
            ui.weak("NULL");
        }
        DetailKind::Error(e) => {
            ui.colored_label(Color32::LIGHT_RED, e);
        }
        DetailKind::Number(text, time) => {
            ui.label(RichText::new(text).monospace().size(15.0));
            if let Some(t) = time {
                ui.label(RichText::new(format!("≈ {t}")).color(theme::ACCENT));
            }
        }
        DetailKind::Text(text) => {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let mut s: &str = text.as_str();
                ui.add(egui::TextEdit::multiline(&mut s).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY).frame(false));
            });
        }
        DetailKind::Blob { hex, len, image, mime } => {
            ui.horizontal_top(|ui| {
                if let Some(tex) = image {
                    let avail = ui.available_height().max(60.0);
                    let size = tex.size_vec2();
                    let scale = (avail / size.y).min(ui.available_width() * 0.45 / size.x).min(1.0);
                    ui.vertical(|ui| {
                        ui.image((tex.id(), size * scale));
                        if let Some(m) = mime {
                            ui.label(RichText::new(format!("{m} image")).size(11.5).color(Color32::from_gray(130)));
                        }
                    });
                    ui.separator();
                }
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    ui.label(RichText::new(hex).monospace().size(12.0));
                    if *len > 4096 {
                        ui.label(RichText::new(format!("… first 4 KB of {}", human_bytes(*len as u64))).size(11.5).color(Color32::from_gray(130)));
                    }
                });
            });
        }
    }
    close
}
