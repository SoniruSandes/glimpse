//! PDF through pdfium (pdfium-render), for Linux and other non-Windows systems.
//! libpdfium (libpdfium.so) is loaded at run time from the executable's folder, or the system.
//! One worker thread owns the document and renders the pages the UI asks for.

use std::{
    path::Path,
    sync::mpsc::{self, TryRecvError},
};

use eframe::egui;
use pdfium_render::prelude::*;

use super::{apply_request, PdfError, PdfHit, PdfLoaded, PdfMsg, PdfReq, SearchJob, MAX_PDF_HITS, THUMB_WIDTH};

const RENDER_WIDTH: i32 = 1400;
const SIZE_CHUNK: u32 = 40;

const MISSING: &str = "PDF support needs libpdfium (libpdfium.so). Put it next to the quicklook executable \
(https://github.com/bblanchon/pdfium-binaries) or install it system-wide.";

fn bind() -> Result<Pdfium, String> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    if let Some(dir) = exe_dir {
        if let Ok(bindings) = Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(&dir)) {
            return Ok(Pdfium::new(bindings));
        }
    }
    Pdfium::bind_to_system_library()
        .map(Pdfium::new)
        .map_err(|_| MISSING.to_string())
}

fn aspect(pages: &PdfPages, index: u32) -> Option<f32> {
    let page = pages.get(index as u16).ok()?;
    let (w, h) = (page.width().value, page.height().value);
    (w > 0.0).then(|| h / w)
}

/// Search the next few pages of `job`. Pdfium gives the exact rectangles of every match.
fn search_pages(pages: &PdfPages, job: &mut SearchJob, count: u32) -> Vec<PdfHit> {
    let end = (job.next + 8).min(count);
    let mut hits = Vec::new();
    for index in job.next..end {
        let Ok(page) = pages.get(index as u16) else { continue };
        let (w, h) = (page.width().value, page.height().value);
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        let Ok(text) = page.text() else { continue };
        let options = PdfSearchOptions::new().match_case(job.case);
        // pdfium-render 0.8.37: `search` returns a Result (older versions returned the search directly).
        let Ok(search) = text.search(&job.query, &options) else { continue };
        while let Some(segments) = search.find_next() {
            let mut rects = Vec::new();
            for segment in segments.iter() {
                let b = segment.bounds();
                // PDF coordinates start at the bottom left; the UI's start at the top left.
                rects.push([
                    b.left().value / w,
                    1.0 - b.top().value / h,
                    b.right().value / w,
                    1.0 - b.bottom().value / h,
                ]);
            }
            hits.push(PdfHit { page: index, rects });
            job.found += 1;
            if job.found >= MAX_PDF_HITS {
                job.next = count;
                return hits;
            }
        }
    }
    job.next = end;
    hits
}

fn render(pages: &PdfPages, index: u32, width: i32) -> Result<egui::ColorImage, String> {
    let page = pages.get(index as u16).map_err(|e| e.to_string())?;
    let config = PdfRenderConfig::new()
        .set_target_width(width)
        .set_clear_color(PdfColor::WHITE)
        .set_format(PdfBitmapFormat::BGRA);
    let bitmap = page.render_with_config(&config).map_err(|e| e.to_string())?;
    let (w, h) = (bitmap.width() as usize, bitmap.height() as usize);
    let bytes = bitmap.as_raw_bytes();
    let mut rgba = Vec::with_capacity(w * h * 4);
    for px in bytes.chunks_exact(4) {
        rgba.extend_from_slice(&[px[2], px[1], px[0], 255]); // BGRA -> RGBA
    }
    Ok(egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba))
}

pub fn open(path: &Path, ctx: &egui::Context, password: Option<&str>) -> Result<PdfLoaded, PdfError> {
    let (req_tx, req_rx) = mpsc::channel::<PdfReq>();
    let (resp_tx, resp_rx) = mpsc::channel::<PdfMsg>();
    let (init_tx, init_rx) = mpsc::channel::<Result<(u32, f32), PdfError>>();
    let path = path.to_path_buf();
    let password = password.map(str::to_string);
    let ctx = ctx.clone();

    std::thread::spawn(move || {
        let pdfium = match bind() {
            Ok(p) => p,
            Err(e) => {
                let _ = init_tx.send(Err(PdfError::Other(e)));
                return;
            }
        };
        let document = match pdfium.load_pdf_from_file(&path, password.as_deref()) {
            Ok(d) => d,
            Err(PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError)) => {
                let _ = init_tx.send(Err(PdfError::Locked));
                return;
            }
            Err(e) => {
                let _ = init_tx.send(Err(PdfError::Other(e.to_string())));
                return;
            }
        };
        let pages = document.pages();
        let count = (pages.len() as u32).min(u16::MAX as u32);
        let first_aspect = aspect(&pages, 0).unwrap_or(1.414);
        let _ = init_tx.send(Ok((count, first_aspect)));

        let mut queue: Vec<u32> = Vec::new();
        let mut thumbs: Vec<u32> = Vec::new();
        let mut search: Option<SearchJob> = None;
        let mut next_size = 1u32;
        let mut width = RENDER_WIDTH;
        loop {
            let idle_work = next_size < count || search.is_some() || !thumbs.is_empty();
            if queue.is_empty() && !idle_work {
                match req_rx.recv() {
                    Ok(PdfReq::Width(w)) => width = w as i32,
                    Ok(req) => apply_request(req, &mut queue, &mut thumbs, &mut search),
                    Err(_) => return,
                }
            }
            loop {
                match req_rx.try_recv() {
                    Ok(PdfReq::Width(w)) => width = w as i32,
                    Ok(req) => apply_request(req, &mut queue, &mut thumbs, &mut search), // newest request wins
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }

            if !queue.is_empty() {
                let page = queue.remove(0);
                if let Ok(image) = render(&pages, page, width) {
                    if resp_tx.send(PdfMsg::Page(page, image)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            } else if !thumbs.is_empty() {
                // Sidebar thumbnails: small and cheap, but pages always go first.
                let page = thumbs.remove(0);
                if let Ok(image) = render(&pages, page, THUMB_WIDTH as i32) {
                    if resp_tx.send(PdfMsg::Thumb(page, image)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            } else if let Some(job) = search.as_mut() {
                // Rendering comes first; searching uses the idle time, a few pages at a time.
                let hits = search_pages(&pages, job, count);
                let (id, done) = (job.id, job.next >= count);
                if done {
                    search = None;
                }
                if resp_tx.send(PdfMsg::Hits { id, hits, done }).is_err() {
                    return;
                }
                ctx.request_repaint();
            } else if next_size < count {
                let end = (next_size + SIZE_CHUNK).min(count);
                let aspects: Vec<f32> = (next_size..end).map(|i| aspect(&pages, i).unwrap_or(1.414)).collect();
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
