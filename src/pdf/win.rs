//! PDF rendering through the Windows.Data.Pdf runtime API (built into Windows 10/11, no extra DLLs).
//! One worker thread owns the document. The UI sends "I need these pages" lists; the worker renders
//! the newest list first-to-last and, when idle, collects every page's size for the scroll layout.

use std::{
    path::Path,
    sync::mpsc::{self, TryRecvError},
};

use eframe::egui;
use windows::{
    core::{Interface, HSTRING},
    Data::Pdf::{PdfDocument, PdfPageRenderOptions},
    Storage::{
        Streams::{DataReader, IRandomAccessStream, InMemoryRandomAccessStream},
        StorageFile,
    },
    Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED},
    UI::Color,
};

const RENDER_WIDTH: u32 = 1400;
const SIZE_CHUNK: u32 = 40;

use super::{apply_request, PdfError, PdfHit, PdfLoaded, PdfMsg, PdfReq, SearchJob, MAX_PDF_HITS, THUMB_WIDTH};

pub fn open(path: &Path, ctx: &egui::Context, password: Option<&str>) -> Result<PdfLoaded, PdfError> {
    let (req_tx, req_rx) = mpsc::channel::<PdfReq>();
    let (resp_tx, resp_rx) = mpsc::channel::<PdfMsg>();
    let (init_tx, init_rx) = mpsc::channel::<Result<(u32, f32), PdfError>>();
    let password = password.map(str::to_string);
    let path = path.to_path_buf();
    let ctx = ctx.clone();
    let search_tx = spawn_search_thread(path.clone(), resp_tx.clone(), ctx.clone());

    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let doc = match load_document(&path, password.as_deref()) {
            Ok(doc) => doc,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };
        let count = doc.PageCount().unwrap_or(0);
        let first_aspect = page_aspect(&doc, 0).unwrap_or(1.414);
        let _ = init_tx.send(Ok((count, first_aspect)));

        let mut queue: Vec<u32> = Vec::new();
        let mut thumbs: Vec<u32> = Vec::new();
        // Text search runs on its own thread (see below), so this worker only passes the requests on.
        let mut ignored_search: Option<SearchJob> = None;
        let mut next_size = 1u32;
        let mut width = RENDER_WIDTH;
        let forward = |req: PdfReq, queue: &mut Vec<u32>, thumbs: &mut Vec<u32>, ignored: &mut Option<SearchJob>| match req {
            PdfReq::Search { id, query, case } => {
                let _ = search_tx.send((id, query, case));
            }
            other => apply_request(other, queue, thumbs, ignored),
        };
        loop {
            let idle_work = next_size < count || !thumbs.is_empty();
            if queue.is_empty() && !idle_work {
                match req_rx.recv() {
                    Ok(PdfReq::Width(w)) => width = w,
                    Ok(req) => forward(req, &mut queue, &mut thumbs, &mut ignored_search),
                    Err(_) => return,
                }
            }
            loop {
                match req_rx.try_recv() {
                    Ok(PdfReq::Width(w)) => width = w,
                    Ok(req) => forward(req, &mut queue, &mut thumbs, &mut ignored_search), // newest request wins
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }

            if !queue.is_empty() {
                let page = queue.remove(0);
                if let Ok(image) = render_page(&doc, page, width) {
                    if resp_tx.send(PdfMsg::Page(page, image)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            } else if !thumbs.is_empty() {
                // Sidebar thumbnails: small and cheap, but pages always go first.
                let page = thumbs.remove(0);
                if let Ok(image) = render_page(&doc, page, THUMB_WIDTH) {
                    if resp_tx.send(PdfMsg::Thumb(page, image)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            } else if next_size < count {
                let end = (next_size + SIZE_CHUNK).min(count);
                let aspects: Vec<f32> = (next_size..end).map(|i| page_aspect(&doc, i).unwrap_or(1.414)).collect();
                if resp_tx.send(PdfMsg::Sizes { start: next_size, aspects }).is_err() {
                    return;
                }
                next_size = end;
                ctx.request_repaint();
            }
        }
    });

    let (page_count, first_aspect) = init_rx.recv().map_err(|e| PdfError::Other(e.to_string()))??;
    if page_count == 0 {
        return Err(PdfError::Other("PDF has no pages".into()));
    }
    Ok(PdfLoaded { page_count, first_aspect, req_tx, resp_rx })
}

/// Windows.Data.Pdf can only draw pages, it cannot read their text. So text search uses a small pure-Rust text
/// extractor on its own thread (the pages keep rendering meanwhile). It knows which page a match is on, not where on
/// the page, so a match is shown as a marker beside the page rather than a highlighted word.
/// Password-protected PDFs can't be searched on Windows (the extractor can't open them).
fn spawn_search_thread(
    path: std::path::PathBuf,
    resp_tx: mpsc::Sender<PdfMsg>,
    ctx: egui::Context,
) -> mpsc::Sender<(u64, String, bool)> {
    let (tx, rx) = mpsc::channel::<(u64, String, bool)>();
    std::thread::spawn(move || {
        let mut pages: Option<Vec<String>> = None;
        let mut pending: Option<(u64, String, bool)> = None;
        loop {
            let (mut id, mut query, mut case) = match pending.take() {
                Some(p) => p,
                None => match rx.recv() {
                    Ok(p) => p,
                    Err(_) => return,
                },
            };
            while let Ok(newer) = rx.try_recv() {
                (id, query, case) = newer; // newest request wins
            }
            let Some(needle) = crate::find::Needle::new(&query, case) else { continue };
            let texts = pages.get_or_insert_with(|| {
                // First search in this document: read the text of every page (can take a while for long files).
                let extracted = std::fs::read(&path).ok().and_then(|bytes| {
                    std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(&bytes).ok()).ok().flatten()
                });
                extracted.unwrap_or_default()
            });

            let mut batch: Vec<PdfHit> = Vec::new();
            let mut total = 0usize;
            let mut interrupted = false;
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            for (index, text) in texts.iter().enumerate() {
                ranges.clear();
                crate::find::find_in(text, &needle, &mut ranges);
                for _ in 0..ranges.len() {
                    batch.push(PdfHit { page: index as u32, rects: Vec::new() });
                    total += 1;
                }
                if total >= MAX_PDF_HITS {
                    break;
                }
                if index % 25 == 24 {
                    if resp_tx.send(PdfMsg::Hits { id, hits: std::mem::take(&mut batch), done: false }).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                    if let Ok(newer) = rx.try_recv() {
                        pending = Some(newer); // abandon this search, start the newer one
                        interrupted = true;
                        break;
                    }
                }
            }
            if !interrupted {
                if resp_tx.send(PdfMsg::Hits { id, hits: batch, done: true }).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        }
    });
    tx
}

fn werr(e: windows::core::Error) -> String {
    e.message()
}

/// ERROR_WRONG_PASSWORD (and E_ACCESSDENIED, which some Windows builds report instead).
fn classify(e: windows::core::Error) -> PdfError {
    match e.code().0 as u32 {
        0x8007_052B | 0x8007_0005 => PdfError::Locked,
        _ => PdfError::Other(e.message()),
    }
}

fn load_document(path: &Path, password: Option<&str>) -> Result<PdfDocument, PdfError> {
    let full = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = full.to_string_lossy().into_owned();
    let text = text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text);

    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(text))
        .map_err(classify)?
        .get()
        .map_err(classify)?;
    let operation = match password {
        Some(pw) => PdfDocument::LoadFromFileWithPasswordAsync(&file, &HSTRING::from(pw)),
        None => PdfDocument::LoadFromFileAsync(&file),
    };
    operation.map_err(classify)?.get().map_err(classify)
}

fn page_aspect(doc: &PdfDocument, index: u32) -> Option<f32> {
    let size = doc.GetPage(index).ok()?.Size().ok()?;
    (size.Width > 0.0).then(|| size.Height / size.Width)
}

fn render_page(doc: &PdfDocument, index: u32, width: u32) -> Result<egui::ColorImage, String> {
    let page = doc.GetPage(index).map_err(werr)?;
    let options = PdfPageRenderOptions::new().map_err(werr)?;
    options.SetDestinationWidth(width).map_err(werr)?;
    options
        .SetBackgroundColor(Color { A: 255, R: 255, G: 255, B: 255 })
        .map_err(werr)?;

    let stream: IRandomAccessStream = InMemoryRandomAccessStream::new()
        .map_err(werr)?
        .cast()
        .map_err(werr)?;
    page.RenderWithOptionsToStreamAsync(&stream, &options)
        .map_err(werr)?
        .get()
        .map_err(werr)?;

    let size = stream.Size().map_err(werr)? as u32;
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0).map_err(werr)?).map_err(werr)?;
    reader.LoadAsync(size).map_err(werr)?.get().map_err(werr)?;
    let mut bytes = vec![0u8; size as usize];
    reader.ReadBytes(&mut bytes).map_err(werr)?;

    let rgba = image::load_from_memory(&bytes).map_err(|e| e.to_string())?.to_rgba8();
    let dims = [rgba.width() as usize, rgba.height() as usize];
    Ok(egui::ColorImage::from_rgba_unmultiplied(dims, rgba.as_raw()))
}
