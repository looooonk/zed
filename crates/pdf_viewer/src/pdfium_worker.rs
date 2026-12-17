use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Instant,
};

use anyhow::{Context as _, Result, anyhow};
use futures::channel::oneshot;
use gpui::RenderImage;
use parking_lot::{Condvar, Mutex};
use pdfium_render::prelude::{
    PdfBitmapFormat, PdfDocument, PdfPage, PdfPoints, PdfRenderConfig, Pdfium, PdfiumError,
    PdfiumInternalError,
};

/// Overrides where the PDFium shared library is loaded from.
pub const PDFIUM_LIBRARY_PATH_ENV: &str = "ZED_PDFIUM_LIBRARY_PATH";

// Rendering is capped so that extreme zoom levels cannot allocate unbounded bitmaps
// or exceed GPU texture limits. Beyond the cap, pages are upscaled when drawn.
const MAX_RENDER_SIDE: u32 = 8192;
const MAX_RENDER_PIXELS: u64 = 24 * 1024 * 1024;

/// Enough for the pages on screen. A parsed page can hold tens of megabytes (detailed
/// vector figures, decoded images), so few are kept.
const RECENT_PAGES_PER_DOCUMENT: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageSize {
    pub width: f32,
    pub height: f32,
}

type Job = Box<dyn FnOnce(&mut WorkerState) + Send>;

struct WorkerState {
    pdfium: &'static Pdfium,
    documents: HashMap<u64, OpenDocument>,
}

struct OpenDocument {
    /// Recently rendered pages, least recently used first. Parsing a page can take longer
    /// than rasterizing it (e.g. detailed vector figures), and PDFium keeps decoded images
    /// with the page, so a page re-rendered at a new zoom level is much faster when cached.
    /// Declared before `document` so that pages are closed before their document.
    recent_pages: Vec<(usize, PdfPage<'static>)>,
    document: PdfDocument<'static>,
}

impl OpenDocument {
    fn load_page(&self, page_index: usize) -> Result<PdfPage<'static>> {
        self.document
            .pages()
            .get(i32::try_from(page_index).context("page index out of range")?)
            .map_err(pdfium_error)
            .with_context(|| format!("failed to load page {}", page_index + 1))
    }

    fn cached_page(&mut self, page_index: usize) -> Result<&PdfPage<'static>> {
        match self
            .recent_pages
            .iter()
            .position(|(index, _)| *index == page_index)
        {
            Some(position) => {
                let entry = self.recent_pages.remove(position);
                self.recent_pages.push(entry);
            }
            None => {
                let page = self.load_page(page_index)?;
                if self.recent_pages.len() >= RECENT_PAGES_PER_DOCUMENT {
                    self.recent_pages.remove(0);
                }
                self.recent_pages.push((page_index, page));
            }
        }
        self.recent_pages
            .last()
            .map(|(_, page)| page)
            .context("page cache is empty")
    }

    /// Doesn't cache the page it loads: extracting the text of a whole document would
    /// otherwise evict the pages on screen.
    fn with_page<T>(&self, page_index: usize, f: impl FnOnce(&PdfPage) -> Result<T>) -> Result<T> {
        match self
            .recent_pages
            .iter()
            .find(|(index, _)| *index == page_index)
        {
            Some((_, page)) => f(page),
            None => f(&self.load_page(page_index)?),
        }
    }
}

impl WorkerState {
    fn document(&self, document: &DocumentHandle) -> Result<&OpenDocument> {
        self.documents
            .get(&document.id)
            .context("PDF document is no longer open")
    }

    fn document_mut(&mut self, document: &DocumentHandle) -> Result<&mut OpenDocument> {
        self.documents
            .get_mut(&document.id)
            .context("PDF document is no longer open")
    }
}

/// Jobs that affect what is on screen (opening documents, rendering pages) run before
/// background work such as text extraction, so that searching never delays rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Priority {
    High,
    Low,
}

#[derive(Default)]
struct JobQueues {
    high: VecDeque<Job>,
    low: VecDeque<Job>,
}

#[derive(Default)]
struct JobQueue {
    queues: Mutex<JobQueues>,
    jobs_available: Condvar,
}

/// PDFium is not thread-safe, so a single dedicated thread owns the library and every open
/// document. Callers talk to it through jobs and get results back over oneshot channels.
struct Worker {
    queue: Arc<JobQueue>,
}

impl JobQueue {
    fn push(&self, priority: Priority, job: Job) {
        let mut queues = self.queues.lock();
        match priority {
            Priority::High => queues.high.push_back(job),
            Priority::Low => queues.low.push_back(job),
        }
        self.jobs_available.notify_one();
    }

    fn next_job(&self) -> Job {
        let mut queues = self.queues.lock();
        loop {
            if let Some(job) = queues.high.pop_front().or_else(|| queues.low.pop_front()) {
                return job;
            }
            self.jobs_available.wait(&mut queues);
        }
    }
}

static WORKER: OnceLock<Result<Worker, String>> = OnceLock::new();
static NEXT_DOCUMENT_ID: AtomicU64 = AtomicU64::new(0);

fn worker() -> Result<&'static Worker> {
    WORKER
        .get_or_init(start_worker)
        .as_ref()
        .map_err(|error| anyhow!("{error}"))
}

fn start_worker() -> Result<Worker, String> {
    let (init_sender, init_receiver) = mpsc::channel::<Result<(), String>>();
    let queue = Arc::new(JobQueue::default());
    std::thread::Builder::new()
        .name("pdfium".into())
        .spawn({
            let queue = queue.clone();
            move || {
                let pdfium = match load_pdfium() {
                    Ok(pdfium) => {
                        init_sender.send(Ok(())).ok();
                        pdfium
                    }
                    Err(error) => {
                        init_sender.send(Err(format!("{error:#}"))).ok();
                        return;
                    }
                };
                let mut state = WorkerState {
                    pdfium,
                    documents: HashMap::default(),
                };
                loop {
                    let job = queue.next_job();
                    job(&mut state);
                }
            }
        })
        .map_err(|error| format!("failed to spawn the PDFium thread: {error}"))?;

    init_receiver
        .recv()
        .map_err(|_| "the PDFium thread exited during startup".to_string())??;
    Ok(Worker { queue })
}

fn library_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os(PDFIUM_LIBRARY_PATH_ENV) {
        candidates.push(PathBuf::from(path));
    }
    if let Some(executable_dir) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.to_path_buf()))
    {
        let library_name = Pdfium::pdfium_platform_library_name();
        // Inside a macOS app bundle the executable lives in Contents/MacOS and bundled
        // dynamic libraries in Contents/Frameworks.
        candidates.push(executable_dir.join("../Frameworks").join(&library_name));
        candidates.push(executable_dir.join("../lib").join(&library_name));
        candidates.push(executable_dir.join(&library_name));
    }
    candidates
}

#[cfg(test)]
pub(crate) fn page_text_from_unicode(characters: &[u32]) -> PageText {
    let mut builder = PageTextBuilder::default();
    for (char_index, character) in characters.iter().enumerate() {
        builder.push_unicode(*character, char_index as u32);
    }
    builder.finish()
}

fn load_pdfium() -> Result<&'static Pdfium> {
    let mut errors = Vec::new();
    let mut bindings = None;
    for candidate in library_candidates() {
        if !candidate.exists() {
            continue;
        }
        match Pdfium::bind_to_library(&candidate) {
            Ok(loaded) => {
                bindings = Some(loaded);
                break;
            }
            Err(error) => errors.push(format!("{}: {error:?}", candidate.display())),
        }
    }
    let bindings = match bindings {
        Some(bindings) => bindings,
        None => Pdfium::bind_to_system_library().map_err(|error| {
            errors.push(format!("system library: {error:?}"));
            anyhow!(
                "could not load the PDFium library ({}). Set {PDFIUM_LIBRARY_PATH_ENV} to the path of libpdfium",
                errors.join("; ")
            )
        })?,
    };
    // The worker lives for the rest of the process, and documents borrow from `Pdfium`,
    // so leaking it gives them a 'static lifetime.
    Ok(Box::leak(Box::new(Pdfium::new(bindings))))
}

fn pdfium_error(error: PdfiumError) -> anyhow::Error {
    match error {
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FormatError) => {
            anyhow!("The file is not a valid PDF, or it is damaged.")
        }
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) => {
            anyhow!("Password-protected PDFs are not supported.")
        }
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::SecurityError) => {
            anyhow!("The document's security settings prevent it from being opened.")
        }
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FileError) => {
            anyhow!("The file could not be read.")
        }
        other => anyhow!("PDFium error: {other:?}"),
    }
}

fn run_job<T: Send + 'static>(
    priority: Priority,
    job: impl FnOnce(&mut WorkerState) -> Result<T> + Send + 'static,
) -> oneshot::Receiver<Result<T>> {
    let (sender, receiver) = oneshot::channel();
    match worker() {
        Ok(worker) => worker.queue.push(
            priority,
            Box::new(move |state| {
                if sender.is_canceled() {
                    return;
                }
                let result = job(state);
                sender.send(result).ok();
            }),
        ),
        Err(error) => {
            sender.send(Err(error)).ok();
        }
    }
    receiver
}

async fn receive<T>(receiver: oneshot::Receiver<Result<T>>) -> Result<T> {
    receiver
        .await
        .map_err(|_| anyhow!("the PDFium thread dropped the request"))?
}

/// Owns an open PDFium document; the document is closed when this is dropped.
pub struct DocumentHandle {
    id: u64,
}

impl Drop for DocumentHandle {
    fn drop(&mut self) {
        let id = self.id;
        if let Some(Ok(worker)) = WORKER.get() {
            // Every job that uses the document holds its handle, so none can be waiting.
            worker.queue.push(
                Priority::High,
                Box::new(move |state| {
                    state.documents.remove(&id);
                }),
            );
        }
    }
}

pub struct OpenedDocument {
    pub handle: Arc<DocumentHandle>,
    pub page_sizes: Vec<PageSize>,
}

const DEFAULT_PAGE_SIZE: PageSize = PageSize {
    width: 612.0,
    height: 792.0,
};

pub async fn open_document(bytes: Vec<u8>) -> Result<OpenedDocument> {
    let receiver = run_job(Priority::High, move |state| {
        let document = state
            .pdfium
            .load_pdf_from_byte_vec(bytes, None)
            .map_err(pdfium_error)?;
        let pages = document.pages();
        let page_count = pages.len();
        let mut page_sizes: Vec<PageSize> = Vec::with_capacity(page_count.max(0) as usize);
        for index in 0..page_count {
            // One damaged page shouldn't make the whole document unreadable; it gets a
            // placeholder size and fails to render on its own.
            let size = match pages.page_size(index) {
                Ok(rect)
                    if rect.width().value.is_finite()
                        && rect.height().value.is_finite()
                        && rect.width().value > 0.0
                        && rect.height().value > 0.0 =>
                {
                    PageSize {
                        width: rect.width().value,
                        height: rect.height().value,
                    }
                }
                result => {
                    if let Err(error) = result {
                        log::warn!(
                            "failed to read the size of PDF page {}: {error:?}",
                            index + 1
                        );
                    }
                    page_sizes.last().copied().unwrap_or(DEFAULT_PAGE_SIZE)
                }
            };
            page_sizes.push(size);
        }
        let id = NEXT_DOCUMENT_ID.fetch_add(1, Ordering::Relaxed);
        state.documents.insert(
            id,
            OpenDocument {
                recent_pages: Vec::new(),
                document,
            },
        );
        // The handle is created here rather than by the caller so that, if the caller has
        // gone away by the time this job finishes, dropping the unsent result still
        // closes the document.
        Ok(OpenedDocument {
            handle: Arc::new(DocumentHandle { id }),
            page_sizes,
        })
    });
    receive(receiver).await
}

/// Clamps a requested render size so it stays within texture and memory limits,
/// preserving the page's aspect ratio.
pub fn clamp_render_size(width: u32, height: u32) -> (u32, u32) {
    let width = width.max(1) as f64;
    let height = height.max(1) as f64;
    let mut scale = 1.0f64;
    scale = scale.min(MAX_RENDER_SIDE as f64 / width);
    scale = scale.min(MAX_RENDER_SIDE as f64 / height);
    scale = scale.min((MAX_RENDER_PIXELS as f64 / (width * height)).sqrt());
    (
        ((width * scale).round() as u32).max(1),
        ((height * scale).round() as u32).max(1),
    )
}

/// Renders a page to a BGRA image of the given pixel size. Dropping the returned future
/// before the worker starts the job skips the render entirely.
pub async fn render_page(
    document: Arc<DocumentHandle>,
    page_index: usize,
    width: u32,
    height: u32,
) -> Result<Arc<RenderImage>> {
    let (width, height) = clamp_render_size(width, height);
    let receiver = run_job(Priority::High, move |state| {
        let started = Instant::now();
        let page = state.document_mut(&document)?.cached_page(page_index)?;
        let config = PdfRenderConfig::new()
            .set_target_size(width as i32, height as i32)
            .set_format(PdfBitmapFormat::BGRA)
            .set_reverse_byte_order(false)
            .render_form_data(true)
            .render_annotations(true);
        let bitmap = page
            .render_with_config(&config)
            .map_err(pdfium_error)
            .with_context(|| format!("failed to render page {}", page_index + 1))?;
        let bitmap_width = bitmap.width() as u32;
        let bitmap_height = bitmap.height() as u32;
        let bytes = tightly_packed_rows(bitmap.as_raw_bytes(), bitmap_width, bitmap_height)?;
        let buffer = image::RgbaImage::from_raw(bitmap_width, bitmap_height, bytes)
            .context("rendered bitmap has an unexpected size")?;
        log::trace!(
            "rendered PDF page {} at {bitmap_width}x{bitmap_height} in {:?}",
            page_index + 1,
            started.elapsed()
        );
        Ok(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
    });
    receive(receiver).await
}

/// The searchable text of a page, normalized for matching.
#[derive(Default)]
pub struct PageText {
    pub text: String,
    /// The PDFium character index that each byte of `text` came from.
    char_indices: Vec<u32>,
}

impl PageText {
    pub fn char_range(&self, byte_range: Range<usize>) -> Option<Range<u32>> {
        if byte_range.is_empty() {
            return None;
        }
        let start = *self.char_indices.get(byte_range.start)?;
        let last = *self.char_indices.get(byte_range.end.checked_sub(1)?)?;
        Some(start..last.max(start) + 1)
    }

    pub fn memory_size(&self) -> usize {
        self.text.len() + self.char_indices.len() * std::mem::size_of::<u32>()
    }
}

#[derive(Default)]
struct PageTextBuilder {
    text: String,
    char_indices: Vec<u32>,
    joining_hyphenated_word: bool,
}

impl PageTextBuilder {
    fn push(&mut self, character: char, char_index: u32) {
        let mut buffer = [0; 4];
        let encoded = character.encode_utf8(&mut buffer);
        self.text.push_str(encoded);
        self.char_indices
            .extend(std::iter::repeat_n(char_index, encoded.len()));
    }

    fn push_unicode(&mut self, unicode: u32, char_index: u32) {
        // PDFium reports a hyphen that splits a word across lines as U+0002. Dropping it and
        // the line break lets the word be found as a whole.
        if unicode == 0x02 {
            self.joining_hyphenated_word = true;
            return;
        }
        let character = char::from_u32(unicode).unwrap_or(' ');
        let is_line_break = character == '\r' || character == '\n';
        if self.joining_hyphenated_word {
            if is_line_break {
                return;
            }
            self.joining_hyphenated_word = false;
        }
        if character.is_whitespace() || character.is_control() || character == '\u{fffe}' {
            if !self.text.is_empty() && !self.text.ends_with(' ') {
                self.push(' ', char_index);
            }
            return;
        }
        // Typographic ligatures, common in documents typeset with TeX, would otherwise
        // prevent words like "find" from matching.
        let expansion = match character {
            '\u{fb00}' => Some("ff"),
            '\u{fb01}' => Some("fi"),
            '\u{fb02}' => Some("fl"),
            '\u{fb03}' => Some("ffi"),
            '\u{fb04}' => Some("ffl"),
            '\u{fb05}' | '\u{fb06}' => Some("st"),
            _ => None,
        };
        match expansion {
            Some(expansion) => {
                for character in expansion.chars() {
                    self.push(character, char_index);
                }
            }
            None => self.push(character, char_index),
        }
    }

    fn finish(mut self) -> PageText {
        if self.text.ends_with(' ') {
            self.text.pop();
            self.char_indices.pop();
        }
        self.text.shrink_to_fit();
        self.char_indices.shrink_to_fit();
        PageText {
            text: self.text,
            char_indices: self.char_indices,
        }
    }
}

pub async fn extract_page_text(
    document: Arc<DocumentHandle>,
    page_index: usize,
) -> Result<PageText> {
    let receiver = run_job(Priority::Low, move |state| {
        let started = Instant::now();
        let page_text = state.document(&document)?.with_page(page_index, |page| {
            let text = page
                .text()
                .map_err(pdfium_error)
                .with_context(|| format!("failed to read the text of page {}", page_index + 1))?;
            let mut builder = PageTextBuilder::default();
            for character in text.chars().iter() {
                let Ok(char_index) = u32::try_from(character.index()) else {
                    break;
                };
                builder.push_unicode(character.unicode_value(), char_index);
            }
            Ok(builder.finish())
        })?;
        log::trace!(
            "extracted {} bytes of text from PDF page {} in {:?}",
            page_text.text.len(),
            page_index + 1,
            started.elapsed()
        );
        Ok(page_text)
    });
    receive(receiver).await
}

/// A rectangle on a page, in fractions of the page's displayed width and height, measured
/// from its top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageFraction {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// Maps PDF page space (points, y up, before the page's /Rotate) to fractions of the page
/// as displayed. Sampled from PDFium so that rotation and crop box offsets match rendering.
struct DisplayTransform {
    origin: (f32, f32),
    x_axis: (f32, f32),
    y_axis: (f32, f32),
}

impl DisplayTransform {
    const SAMPLE_SPAN: f32 = 1000.0;
    const DEVICE_SIZE: i32 = 1 << 20;

    fn new(page: &PdfPage) -> Result<Self> {
        let config = PdfRenderConfig::new().set_fixed_size(Self::DEVICE_SIZE, Self::DEVICE_SIZE);
        let sample = |x: f32, y: f32| -> Result<(f32, f32)> {
            let (device_x, device_y) = page
                .points_to_pixels(PdfPoints::new(x), PdfPoints::new(y), &config)
                .map_err(pdfium_error)?;
            let size = Self::DEVICE_SIZE as f32;
            Ok((device_x as f32 / size, device_y as f32 / size))
        };
        let origin = sample(0.0, 0.0)?;
        let x_end = sample(Self::SAMPLE_SPAN, 0.0)?;
        let y_end = sample(0.0, Self::SAMPLE_SPAN)?;
        Ok(Self {
            origin,
            x_axis: (
                (x_end.0 - origin.0) / Self::SAMPLE_SPAN,
                (x_end.1 - origin.1) / Self::SAMPLE_SPAN,
            ),
            y_axis: (
                (y_end.0 - origin.0) / Self::SAMPLE_SPAN,
                (y_end.1 - origin.1) / Self::SAMPLE_SPAN,
            ),
        })
    }

    fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.origin.0 + x * self.x_axis.0 + y * self.y_axis.0,
            self.origin.1 + x * self.x_axis.1 + y * self.y_axis.1,
        )
    }

    fn rect(&self, left: f32, bottom: f32, right: f32, top: f32) -> PageFraction {
        let (x0, y0) = self.apply(left, bottom);
        let (x1, y1) = self.apply(right, top);
        PageFraction {
            left: x0.min(x1),
            top: y0.min(y1),
            right: x0.max(x1),
            bottom: y0.max(y1),
        }
    }
}

/// A character of a page's text, and where it is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageChar {
    pub unicode: u32,
    /// `None` for characters that aren't drawn, such as the spaces and line breaks PDFium
    /// infers between words and lines.
    pub bounds: Option<PageFraction>,
}

/// Reads every character of a page with its bounds. The bounds span the font's full
/// height rather than each glyph's shape, so a line of text has an even height.
/// Reads the characters of a page on screen, with where they are drawn.
pub async fn extract_page_chars(
    document: Arc<DocumentHandle>,
    page_index: usize,
) -> Result<Vec<PageChar>> {
    let receiver = run_job(Priority::High, move |state| {
        let page = state.document_mut(&document)?.cached_page(page_index)?;
        read_page_chars(page, page_index)
    });
    receive(receiver).await
}

/// Reads the characters of a page for copying its text. Pages off screen are read without
/// displacing the pages on screen from the cache, and after anything the screen waits for.
pub async fn extract_page_chars_for_copy(
    document: Arc<DocumentHandle>,
    page_index: usize,
) -> Result<Vec<PageChar>> {
    let receiver = run_job(Priority::Low, move |state| {
        state
            .document(&document)?
            .with_page(page_index, |page| read_page_chars(page, page_index))
    });
    receive(receiver).await
}

fn read_page_chars(page: &PdfPage, page_index: usize) -> Result<Vec<PageChar>> {
    let started = Instant::now();
    let transform = DisplayTransform::new(page)?;
    let text = page
        .text()
        .map_err(pdfium_error)
        .with_context(|| format!("failed to read the text of page {}", page_index + 1))?;
    let chars = text
        .chars()
        .iter()
        .map(|character| {
            let bounds = if character.is_generated().unwrap_or(false) {
                None
            } else {
                character
                    .loose_bounds()
                    .ok()
                    .map(|bounds| {
                        transform.rect(
                            bounds.left().value,
                            bounds.bottom().value,
                            bounds.right().value,
                            bounds.top().value,
                        )
                    })
                    .filter(|rect| {
                        rect.left.is_finite()
                            && rect.top.is_finite()
                            && rect.right > rect.left
                            && rect.bottom > rect.top
                    })
            };
            PageChar {
                unicode: character.unicode_value(),
                bounds,
            }
        })
        .collect::<Vec<_>>();
    log::trace!(
        "read {} characters of PDF page {} in {:?}",
        chars.len(),
        page_index + 1,
        started.elapsed()
    );
    Ok(chars)
}

pub async fn text_range_rects(
    document: Arc<DocumentHandle>,
    page_index: usize,
    char_ranges: Vec<Range<u32>>,
) -> Result<Vec<Vec<PageFraction>>> {
    let receiver = run_job(Priority::High, move |state| {
        let started = Instant::now();
        let page = state.document_mut(&document)?.cached_page(page_index)?;
        let transform = DisplayTransform::new(page)?;
        let text = page
            .text()
            .map_err(pdfium_error)
            .with_context(|| format!("failed to read the text of page {}", page_index + 1))?;
        let rects = char_ranges
            .iter()
            .map(|range| {
                text.segments_subset(range.start as usize, (range.end - range.start) as usize)
                    .iter()
                    .map(|segment| {
                        let bounds = segment.bounds();
                        transform.rect(
                            bounds.left().value,
                            bounds.bottom().value,
                            bounds.right().value,
                            bounds.top().value,
                        )
                    })
                    .collect()
            })
            .collect();
        log::trace!(
            "computed {} PDF match rectangles on page {} in {:?}",
            char_ranges.len(),
            page_index + 1,
            started.elapsed()
        );
        Ok(rects)
    });
    receive(receiver).await
}

fn tightly_packed_rows(bytes: Vec<u8>, width: u32, height: u32) -> Result<Vec<u8>> {
    let row_length = width as usize * 4;
    let height = height as usize;
    if height == 0 || row_length == 0 {
        return Err(anyhow!("rendered bitmap is empty"));
    }
    let stride = bytes.len() / height;
    if stride == row_length {
        return Ok(bytes);
    }
    if stride < row_length {
        return Err(anyhow!(
            "rendered bitmap stride {stride} is smaller than its row length {row_length}"
        ));
    }
    let mut packed = Vec::with_capacity(row_length * height);
    for row in bytes.chunks_exact(stride).take(height) {
        packed.extend_from_slice(&row[..row_length]);
    }
    Ok(packed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clamp_render_size() {
        assert_eq!(clamp_render_size(1000, 1500), (1000, 1500));
        assert_eq!(clamp_render_size(0, 0), (1, 1));
        let (width, height) = clamp_render_size(20000, 10000);
        assert!(width <= MAX_RENDER_SIDE && height <= MAX_RENDER_SIDE);
        assert!((width as f32 / height as f32 - 2.0).abs() < 0.01);
        let (width, height) = clamp_render_size(8000, 8000);
        assert!(width as u64 * height as u64 <= MAX_RENDER_PIXELS + 2 * 8000);
    }

    #[test]
    fn test_tightly_packed_rows() {
        let padded = vec![1, 2, 3, 4, 0, 0, 5, 6, 7, 8, 0, 0];
        assert_eq!(
            tightly_packed_rows(padded, 1, 2).ok(),
            Some(vec![1, 2, 3, 4, 5, 6, 7, 8])
        );
        assert!(tightly_packed_rows(vec![1, 2], 1, 1).is_err());
    }

    fn unicode(text: &str) -> Vec<u32> {
        text.chars().map(|character| character as u32).collect()
    }

    #[test]
    fn test_page_text_normalization() {
        // Line breaks and runs of whitespace become single spaces.
        let text = page_text_from_unicode(&unicode("one\r\ntwo  \tthree \r\n"));
        assert_eq!(text.text, "one two three");
        assert_eq!(text.char_range(4..7), Some(5..8));

        // A word hyphenated across lines is joined.
        let mut characters = unicode("exam");
        characters.push(0x02);
        characters.extend(unicode("\r\nple"));
        let text = page_text_from_unicode(&characters);
        assert_eq!(text.text, "example");
        assert_eq!(text.char_range(0..7), Some(0..10));

        // Ligatures are expanded, and every part maps to the ligature's character.
        let text = page_text_from_unicode(&[0x66, 0xfb01, 0x6e, 0x64]);
        assert_eq!(text.text, "ffind");
        assert_eq!(text.char_range(1..5), Some(1..4));
        assert_eq!(text.char_range(1..2), Some(1..2));

        // Multi-byte characters map every byte to the same character.
        let text = page_text_from_unicode(&unicode("née"));
        assert_eq!(text.text.len(), 4);
        assert_eq!(text.char_range(1..3), Some(1..2));
        assert_eq!(text.char_range(0..0), None);
        assert_eq!(text.char_range(2..2), None);
    }

    fn text_pdf(rotate: u32) -> Vec<u8> {
        let content = "BT /F1 20 Tf 10 50 Td (Hello World) Tj ET";
        format!(
            "%PDF-1.4
1 0 obj <</Type/Catalog/Pages 2 0 R>> endobj
2 0 obj <</Type/Pages/Kids[3 0 R]/Count 1>> endobj
3 0 obj <</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Rotate {rotate}/Contents 4 0 R/Resources <</Font <</F1 5 0 R>>>>>> endobj
4 0 obj <</Length {}>> stream
{content}
endstream endobj
5 0 obj <</Type/Font/Subtype/Type1/BaseFont/Helvetica>> endobj
trailer <</Root 1 0 R>>
%%EOF
",
            content.len()
        )
        .into_bytes()
    }

    // Requires the PDFium library, so it only runs when ZED_PDFIUM_LIBRARY_PATH is set.
    #[test]
    fn test_page_text_and_match_rects() {
        if std::env::var_os(PDFIUM_LIBRARY_PATH_ENV).is_none() {
            eprintln!("skipping: {PDFIUM_LIBRARY_PATH_ENV} is not set");
            return;
        }
        futures::executor::block_on(async {
            let document = open_document(text_pdf(0)).await.unwrap();
            let text = extract_page_text(document.handle.clone(), 0).await.unwrap();
            assert_eq!(text.text, "Hello World");
            let world = text.char_range(6..11).unwrap();
            let rects = text_range_rects(document.handle.clone(), 0, vec![world])
                .await
                .unwrap();
            // "World" starts about halfway along the 200pt line of text, 50pt from the bottom.
            let [rect] = rects[0][..] else {
                panic!("expected one rectangle, got {rects:?}");
            };
            assert!((0.3..0.45).contains(&rect.left), "{rect:?}");
            assert!((0.5..0.75).contains(&rect.right), "{rect:?}");
            assert!((0.3..0.5).contains(&rect.top), "{rect:?}");
            assert!((0.45..0.6).contains(&rect.bottom), "{rect:?}");

            // Rotated 90 degrees clockwise, the line of text runs down the page.
            let document = open_document(text_pdf(90)).await.unwrap();
            assert_eq!(
                document.page_sizes,
                vec![PageSize {
                    width: 100.0,
                    height: 200.0
                }]
            );
            let text = extract_page_text(document.handle.clone(), 0).await.unwrap();
            let hello = text.char_range(0..5).unwrap();
            let rects = text_range_rects(document.handle.clone(), 0, vec![hello])
                .await
                .unwrap();
            let [rect] = rects[0][..] else {
                panic!("expected one rectangle, got {rects:?}");
            };
            assert!((0.4..0.55).contains(&rect.left), "{rect:?}");
            assert!((0.55..0.7).contains(&rect.right), "{rect:?}");
            assert!((0.03..0.07).contains(&rect.top), "{rect:?}");
            assert!((0.2..0.35).contains(&rect.bottom), "{rect:?}");
        });
    }

    // Requires the PDFium library, so it only runs when ZED_PDFIUM_LIBRARY_PATH is set.
    #[test]
    fn test_page_chars_selection() {
        use crate::text_selection::PageChars;

        if std::env::var_os(PDFIUM_LIBRARY_PATH_ENV).is_none() {
            eprintln!("skipping: {PDFIUM_LIBRARY_PATH_ENV} is not set");
            return;
        }
        futures::executor::block_on(async {
            let document = open_document(text_pdf(0)).await.unwrap();
            let chars = extract_page_chars(document.handle.clone(), 0)
                .await
                .unwrap();
            let unicode = chars.iter().map(|char| char.unicode).collect::<Vec<_>>();
            assert_eq!(
                String::from_iter(unicode.iter().filter_map(|c| char::from_u32(*c))),
                "Hello World"
            );
            assert_eq!(
                extract_page_chars_for_copy(document.handle.clone(), 0)
                    .await
                    .unwrap()
                    .iter()
                    .map(|char| char.unicode)
                    .collect::<Vec<_>>(),
                unicode
            );
            let chars = PageChars::new(chars, document.page_sizes[0]);
            assert_eq!(chars.lines.len(), 1, "{:?}", chars.lines);

            // A point inside "World" selects that word.
            let hit = chars.hit_test(0.5, 0.45).unwrap();
            let word = chars.word_range(hit.char_index);
            let mut text = String::new();
            chars.push_text(word.clone(), &mut text);
            assert_eq!(text, "World");
            let [rect] = chars.selection_rects(word)[..] else {
                panic!("expected one rectangle");
            };
            assert!((0.3..0.45).contains(&rect.left), "{rect:?}");
            assert!((0.5..0.75).contains(&rect.right), "{rect:?}");

            // On the rotated page the line runs down the page, and the hit test follows it.
            let document = open_document(text_pdf(90)).await.unwrap();
            let chars = extract_page_chars(document.handle.clone(), 0)
                .await
                .unwrap();
            let chars = PageChars::new(chars, document.page_sizes[0]);
            let first = chars.lines[0];
            let hit = chars
                .hit_test((first.left + first.right) / 2.0, first.top + 0.01)
                .unwrap();
            assert_eq!(hit.char_index, 0);
            assert_eq!(hit.caret, 0);
        });
    }

    // Requires the PDFium library, so it only runs when ZED_PDFIUM_LIBRARY_PATH is set.
    #[test]
    fn test_open_and_render_document() {
        if std::env::var_os(PDFIUM_LIBRARY_PATH_ENV).is_none() {
            eprintln!("skipping: {PDFIUM_LIBRARY_PATH_ENV} is not set");
            return;
        }
        // A 200x100pt page whose left half is filled red. The cross-reference table is
        // omitted, which PDFium repairs on load.
        let pdf = b"%PDF-1.4
1 0 obj <</Type/Catalog/Pages 2 0 R>> endobj
2 0 obj <</Type/Pages/Kids[3 0 R]/Count 1>> endobj
3 0 obj <</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 4 0 R>> endobj
4 0 obj <</Length 25>> stream
1 0 0 rg 0 0 100 100 re f
endstream endobj
trailer <</Root 1 0 R>>
%%EOF
";
        futures::executor::block_on(async {
            let document = open_document(pdf.to_vec()).await.unwrap();
            assert_eq!(
                document.page_sizes,
                vec![PageSize {
                    width: 200.0,
                    height: 100.0
                }]
            );

            let image = render_page(document.handle.clone(), 0, 400, 200)
                .await
                .unwrap();
            let rendered_size = image.size(0);
            assert_eq!((rendered_size.width.0, rendered_size.height.0), (400, 200));
            let bytes = image.as_bytes(0).unwrap();
            let pixel = |x: usize, y: usize| {
                let offset = (y * 400 + x) * 4;
                bytes[offset..offset + 4].to_vec()
            };
            // BGRA: red on the left, white on the right.
            assert_eq!(pixel(50, 100), vec![0, 0, 255, 255]);
            assert_eq!(pixel(350, 100), vec![255, 255, 255, 255]);

            assert!(
                render_page(document.handle.clone(), 1, 10, 10)
                    .await
                    .is_err()
            );
            assert!(open_document(b"not a pdf".to_vec()).await.is_err());
        });
    }
}
