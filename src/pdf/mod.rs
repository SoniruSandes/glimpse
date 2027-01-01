//! PDF support. Windows uses the built-in Windows.Data.Pdf renderer; Linux (and others) use pdfium,
//! loaded at run time (libpdfium next to the executable). Both speak the same small protocol:
//! the UI sends lists of page numbers it needs; the worker answers with sizes and rendered pages.

use std::sync::mpsc::{Receiver, Sender};

use eframe::egui;

/// What the UI asks the worker for.
pub enum PdfReq {
    /// "I need these pages" (the newest list wins).
    Pages(Vec<u32>),
    /// Pixel width to render pages at from now on (it grows when zoomed in).
    Width(u32),
    /// "I need these page thumbnails" (small renders for the sidebar; the newest list wins, pages come first).
    Thumbs(Vec<u32>),
    /// Find text (Ctrl+F). An empty query cancels. `id` tells the answers of an old search from the current one.
    Search { id: u64, query: String, case: bool },
}

/// One match of a text search.
#[derive(Clone)]
pub struct PdfHit {
    pub page: u32,
    /// The match as rectangles in fractions of the page (left, top, right, bottom). Empty when the engine can only
    /// say which page the text is on (Windows' built-in renderer has no text positions).
    pub rects: Vec<[f32; 4]>,
}

pub enum PdfMsg {
    /// Height/width ratios for pages start .. start+len.
    Sizes { start: u32, aspects: Vec<f32> },
    Page(u32, egui::ColorImage),
    /// A small render of a page for the thumbnail sidebar.
    Thumb(u32, egui::ColorImage),
    /// Matches of search `id`, in page order; `done` when the whole document has been searched.
    Hits { id: u64, hits: Vec<PdfHit>, done: bool },
}

/// A search that is being worked through a few pages at a time.
#[allow(dead_code)]
pub(crate) struct SearchJob {
    pub id: u64,
    pub query: String,
    pub case: bool,
    pub next: u32,
    pub found: usize,
}

/// Width in pixels of a thumbnail render (shown at about 130 px; the rest is for sharp high-DPI screens).
#[allow(dead_code)]
pub(crate) const THUMB_WIDTH: u32 = 200;

/// Stop looking after this many matches.
#[allow(dead_code)]
pub(crate) const MAX_PDF_HITS: usize = 5000;

#[allow(dead_code)]
pub(crate) fn apply_request(req: PdfReq, queue: &mut Vec<u32>, thumbs: &mut Vec<u32>, search: &mut Option<SearchJob>) {
    match req {
        PdfReq::Pages(list) => *queue = list,
        PdfReq::Width(_) => {} // taken by the worker loop itself
        PdfReq::Thumbs(list) => *thumbs = list,
        PdfReq::Search { id, query, case } => {
            *search = if query.is_empty() { None } else { Some(SearchJob { id, query, case, next: 0, found: 0 }) };
        }
    }
}

pub struct PdfLoaded {
    pub page_count: u32,
    pub first_aspect: f32,
    pub req_tx: Sender<PdfReq>,
    pub resp_rx: Receiver<PdfMsg>,
}

pub enum PdfError {
    /// The PDF needs a password (or the one given was wrong).
    Locked,
    Other(String),
}

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::open;

#[cfg(not(windows))]
mod pdfium;
#[cfg(not(windows))]
pub use pdfium::open;
