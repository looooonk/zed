use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

use anyhow::{Context as _, Result, anyhow};
use futures::channel::oneshot;
use gpui::RenderImage;
use pdfium_render::prelude::{
    PdfBitmapFormat, PdfDocument, PdfRenderConfig, Pdfium, PdfiumError, PdfiumInternalError,
};

/// Overrides where the PDFium shared library is loaded from.
pub const PDFIUM_LIBRARY_PATH_ENV: &str = "ZED_PDFIUM_LIBRARY_PATH";

// Rendering is capped so that extreme zoom levels cannot allocate unbounded bitmaps
// or exceed GPU texture limits. Beyond the cap, pages are upscaled when drawn.
const MAX_RENDER_SIDE: u32 = 8192;
const MAX_RENDER_PIXELS: u64 = 24 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageSize {
    pub width: f32,
    pub height: f32,
}

type Job = Box<dyn FnOnce(&mut WorkerState) + Send>;

struct WorkerState {
    pdfium: &'static Pdfium,
    documents: HashMap<u64, PdfDocument<'static>>,
}

/// PDFium is not thread-safe, so a single dedicated thread owns the library and every open
/// document. Callers talk to it through jobs and get results back over oneshot channels.
struct Worker {
    sender: mpsc::Sender<Job>,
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
    let (sender, receiver) = mpsc::channel::<Job>();
    let (init_sender, init_receiver) = mpsc::channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name("pdfium".into())
        .spawn(move || {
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
            while let Ok(job) = receiver.recv() {
                job(&mut state);
            }
        })
        .map_err(|error| format!("failed to spawn the PDFium thread: {error}"))?;

    init_receiver
        .recv()
        .map_err(|_| "the PDFium thread exited during startup".to_string())??;
    Ok(Worker { sender })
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
    job: impl FnOnce(&mut WorkerState) -> Result<T> + Send + 'static,
) -> oneshot::Receiver<Result<T>> {
    let (sender, receiver) = oneshot::channel();
    match worker() {
        Ok(worker) => {
            let send_result = worker.sender.send(Box::new(move |state| {
                if sender.is_canceled() {
                    return;
                }
                let result = job(state);
                sender.send(result).ok();
            }));
            if let Err(error) = send_result {
                log::error!("PDFium thread is not running: {error}");
            }
        }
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
            worker
                .sender
                .send(Box::new(move |state| {
                    state.documents.remove(&id);
                }))
                .ok();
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
    let receiver = run_job(move |state| {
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
        state.documents.insert(id, document);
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
    let receiver = run_job(move |state| {
        let document = state
            .documents
            .get(&document.id)
            .context("PDF document is no longer open")?;
        let page = document
            .pages()
            .get(i32::try_from(page_index).context("page index out of range")?)
            .map_err(pdfium_error)
            .with_context(|| format!("failed to load page {}", page_index + 1))?;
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
        Ok(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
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
