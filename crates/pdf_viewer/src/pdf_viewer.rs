mod page_layout;
mod pdfium_worker;
mod text_selection;

use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use editor::{
    EditorSettings,
    actions::{Copy, SelectAll},
    items::entry_git_aware_label_color,
};
use file_icons::FileIcons;
use fs::{Fs, PathEventKind};
use futures::{FutureExt as _, StreamExt as _, future::Shared};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, ClipboardItem, ContentMask, Context, Corners,
    CursorStyle, DismissEvent, DispatchPhase, Element, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, Font, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, InteractiveElement, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, PinchEvent, Pixels, Point, Render, RenderImage,
    ScrollDelta, ScrollEvent, Style, Styled, Subscription, Task, WeakEntity, Window, actions,
    anchored, deferred, div, fill, outline, point, px, size,
};
use persistence::PdfViewerDb;
use project::{Project, ProjectEntryId, ProjectPath, search::SearchQuery};
use settings::{SeedQuerySetting, Settings};
use theme_settings::ThemeSettings;
use ui::{ContextMenu, Tooltip, prelude::*};
use util::{ResultExt as _, paths::PathExt};
use workspace::{
    ItemId, ItemSettings, Pane, Workspace, WorkspaceId, delete_unloaded_items,
    invalid_item_view::InvalidItemView,
    item::{HighlightedText, Item, ProjectItem, SerializableItem, TabContentParams},
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};

use crate::page_layout::{Anchor, PageLayout, PageRect, clamp_zoom, fit_page_zoom, fit_width_zoom};
use crate::pdfium_worker::{DocumentHandle, PageFraction, PageSize, PageText};
use crate::text_selection::{PageChars, TextPosition, page_char_range};

pub use crate::pdfium_worker::PDFIUM_LIBRARY_PATH_ENV;

actions!(
    pdf_viewer,
    [
        /// Zoom in.
        ZoomIn,
        /// Zoom out.
        ZoomOut,
        /// Zoom to actual size (100%).
        ZoomToActualSize,
        /// Zoom so the widest page fills the width of the view.
        FitWidth,
        /// Zoom so a whole page fits in the view.
        FitPage,
        /// Scroll to the next page.
        NextPage,
        /// Scroll to the previous page.
        PreviousPage,
        /// Scroll to the first page.
        FirstPage,
        /// Scroll to the last page.
        LastPage,
        /// Scroll up by a small amount.
        ScrollUp,
        /// Scroll down by a small amount.
        ScrollDown,
        /// Scroll left by a small amount.
        ScrollLeft,
        /// Scroll right by a small amount.
        ScrollRight,
        /// Scroll up by one screen.
        ScrollPageUp,
        /// Scroll down by one screen.
        ScrollPageDown,
    ]
);

const ZOOM_STEP: f32 = 1.2;
const SCROLL_LINE_HEIGHT: f32 = 40.0;
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(150);
const RERENDER_DEBOUNCE: Duration = Duration::from_millis(80);
/// Pages within this distance (in viewport heights) of the visible area are rendered
/// ahead of time and kept in memory.
const PRERENDER_VIEWPORTS: f32 = 0.5;
const KEEP_RENDERED_VIEWPORTS: f32 = 1.5;
/// While a selection is dragged past the edge of the view, the view scrolls this many
/// pixels per second for each pixel the pointer is past the edge, up to a maximum.
const AUTOSCROLL_SPEED: f32 = 12.0;
const AUTOSCROLL_MAX_DISTANCE: f32 = 250.0;
const AUTOSCROLL_FIRST_STEP: Duration = Duration::from_millis(16);
const AUTOSCROLL_MAX_STEP: Duration = Duration::from_millis(50);

pub fn init(cx: &mut App) {
    workspace::register_project_item::<PdfView>(cx);
    workspace::register_serializable_item::<PdfView>(cx);
}

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

pub struct LoadedDocument {
    handle: Arc<DocumentHandle>,
    page_sizes: Vec<PageSize>,
    generation: usize,
    load_started: Instant,
}

type DocumentText = Arc<Vec<PageText>>;

enum DocumentState {
    Loading,
    Loaded(Arc<LoadedDocument>),
    Failed(SharedString),
}

/// The project-level representation of an open PDF file. It is shared by every view of
/// the file (e.g. across splits) and reloads the document when the file changes on disk.
pub struct PdfItem {
    project_path: ProjectPath,
    abs_path: PathBuf,
    entry_id: Option<ProjectEntryId>,
    fs: Arc<dyn Fs>,
    state: DocumentState,
    next_generation: usize,
    reload_task: Option<Task<()>>,
    /// The text of every page of the document generation it was extracted from. Kept so
    /// that only the first search of a document waits for extraction.
    text: Option<(usize, Shared<Task<DocumentText>>)>,
    _watch_task: Task<()>,
}

impl PdfItem {
    fn new(
        project_path: ProjectPath,
        abs_path: PathBuf,
        entry_id: Option<ProjectEntryId>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) -> Self {
        let watch_task = cx.spawn({
            let fs = fs.clone();
            let abs_path = abs_path.clone();
            async move |this, cx| {
                // Watch the parent directory rather than the file itself: tools like LaTeX
                // often replace the file (write to a temporary path, then rename), which
                // would silently end a watch on the original file.
                let (Some(parent), Some(file_name)) = (abs_path.parent(), abs_path.file_name())
                else {
                    return;
                };
                // File watchers report resolved paths and only deliver events under the
                // watched path as given, so watch the directory's canonical path (it may
                // be or contain a symlink, e.g. /tmp on macOS).
                let parent = fs
                    .canonicalize(parent)
                    .await
                    .unwrap_or_else(|_| parent.to_path_buf());
                let watched_path = parent.join(file_name);
                let (mut events, _watcher) = fs.watch(&parent, Duration::from_millis(50)).await;
                while let Some(events) = events.next().await {
                    let changed = events.iter().any(|event| {
                        event.path == watched_path
                            || event.path == abs_path
                            // Events were dropped (e.g. during a burst of writes), so the
                            // file may have changed.
                            || (event.kind == Some(PathEventKind::Rescan)
                                && watched_path.starts_with(&event.path))
                    });
                    if changed
                        && this
                            .update(cx, |this, cx| this.reload(RELOAD_DEBOUNCE, cx))
                            .is_err()
                    {
                        break;
                    }
                }
            }
        });

        let mut this = Self {
            project_path,
            abs_path,
            entry_id,
            fs,
            state: DocumentState::Loading,
            next_generation: 0,
            reload_task: None,
            text: None,
            _watch_task: watch_task,
        };
        this.reload(Duration::ZERO, cx);
        this
    }

    fn reload(&mut self, debounce: Duration, cx: &mut Context<Self>) {
        let fs = self.fs.clone();
        let abs_path = self.abs_path.clone();
        self.reload_task = Some(cx.spawn(async move |this, cx| {
            if !debounce.is_zero() {
                cx.background_executor().timer(debounce).await;
            }
            let load_started = Instant::now();
            // Opening the first document loads the PDFium library, so keep it off the
            // main thread.
            let result = cx
                .background_spawn(async move {
                    let bytes = fs
                        .load_bytes(&abs_path)
                        .await
                        .with_context(|| format!("failed to read {}", abs_path.display()))?;
                    let byte_count = bytes.len();
                    let read_duration = load_started.elapsed();
                    let document = pdfium_worker::open_document(bytes).await?;
                    log::debug!(
                        "opened {} ({byte_count} bytes, {} pages): read in {read_duration:?}, parsed in {:?}",
                        abs_path.display(),
                        document.page_sizes.len(),
                        load_started.elapsed() - read_duration,
                    );
                    anyhow::Ok(document)
                })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(document) => {
                        let generation = this.next_generation;
                        this.next_generation += 1;
                        this.state = DocumentState::Loaded(Arc::new(LoadedDocument {
                            handle: document.handle,
                            page_sizes: document.page_sizes,
                            generation,
                            load_started,
                        }));
                    }
                    // A file that is still being written may fail to parse; keep showing
                    // the last good version, as the next change event will retry.
                    Err(error) if matches!(this.state, DocumentState::Loaded(_)) => {
                        log::warn!("failed to reload {}: {error:#}", this.abs_path.display());
                    }
                    Err(error) => {
                        log::error!("failed to open {}: {error:#}", this.abs_path.display());
                        this.state = DocumentState::Failed(format!("{error:#}").into());
                    }
                }
                this.reload_task = None;
                cx.notify();
            })
            .log_err();
        }));
    }

    fn document(&self) -> Option<&Arc<LoadedDocument>> {
        match &self.state {
            DocumentState::Loaded(document) => Some(document),
            _ => None,
        }
    }

    /// Pages are extracted one at a time between renders, so this never holds up what's on
    /// screen.
    fn document_text(&mut self, cx: &mut Context<Self>) -> Option<Shared<Task<DocumentText>>> {
        let document = self.document()?.clone();
        if let Some((generation, text)) = &self.text
            && *generation == document.generation
        {
            return Some(text.clone());
        }
        let generation = document.generation;
        let text = cx
            .background_spawn(async move {
                let started = Instant::now();
                let page_count = document.page_sizes.len();
                // Every page is queued at once; dropping this task drops the requests that
                // haven't run yet.
                let pages = futures::future::join_all((0..page_count).map(|page_index| {
                    pdfium_worker::extract_page_text(document.handle.clone(), page_index)
                }))
                .await;
                let pages = pages
                    .into_iter()
                    .enumerate()
                    .map(|(page_index, page)| {
                        page.unwrap_or_else(|error| {
                            log::warn!(
                                "failed to extract the text of PDF page {}: {error:#}",
                                page_index + 1
                            );
                            PageText::default()
                        })
                    })
                    .collect::<Vec<_>>();
                log::debug!(
                    "extracted the text of {page_count} PDF pages ({} bytes) in {:?}",
                    pages.iter().map(PageText::memory_size).sum::<usize>(),
                    started.elapsed()
                );
                Arc::new(pages)
            })
            .shared();
        self.text = Some((generation, text.clone()));
        Some(text)
    }

    fn file_name(&self) -> SharedString {
        self.abs_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into()
    }
}

impl project::ProjectItem for PdfItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Entity<Self>>>> {
        let project_ref = project.read(cx);
        // Reading files from remote hosts isn't supported; those fall through to the
        // other registered openers.
        if !project_ref.is_local() {
            return None;
        }
        let abs_path = project_ref.absolute_path(path, cx)?;
        if !is_pdf_path(&abs_path) {
            return None;
        }
        let entry_id = project_ref.entry_for_path(path, cx).map(|entry| entry.id);
        let fs = project_ref.fs().clone();
        let project_path = path.clone();
        let item = cx.new(|cx| PdfItem::new(project_path, abs_path, entry_id, fs, cx));
        Some(Task::ready(Ok(item)))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum FitMode {
    Width,
    Page,
}

struct RenderedPage {
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    generation: usize,
}

struct PendingRender {
    width: u32,
    height: u32,
    generation: usize,
    /// `None` once a render failed, so that the same render isn't retried every frame.
    _task: Option<Task<()>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PdfMatch {
    generation: usize,
    page_index: usize,
    char_range: Range<u32>,
}

impl PdfMatch {
    fn position(&self) -> (usize, u32) {
        (self.page_index, self.char_range.start)
    }
}

struct PageMatches {
    /// Index of each match on the page in the list of all matches.
    match_indices: Vec<usize>,
    char_ranges: Vec<Range<u32>>,
    /// Highlight rectangles of each match, once PDFium has computed them.
    rects: Option<Vec<Vec<PageFraction>>>,
    rects_task: Option<Task<()>>,
}

struct SearchHighlights {
    generation: usize,
    match_count: usize,
    pages: HashMap<usize, PageMatches>,
    active_match: Option<usize>,
}

impl SearchHighlights {
    fn active_match_rects(&self, page_index: usize) -> Option<&[PageFraction]> {
        let active_match = self.active_match?;
        let page = self.pages.get(&page_index)?;
        let position = page
            .match_indices
            .iter()
            .position(|match_index| *match_index == active_match)?;
        Some(page.rects.as_ref()?.get(position)?.as_slice())
    }
}

enum PageCharsState {
    Loading { _task: Task<()> },
    Loaded(Arc<PageChars>),
    Failed,
}

struct TextSelection {
    generation: usize,
    anchor: TextPosition,
    head: TextPosition,
}

impl TextSelection {
    fn range(&self) -> (TextPosition, TextPosition) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// What a drag selects: a double click selects words, a triple click whole lines.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SelectionUnit {
    Character,
    Word,
    Line,
}

struct SelectionDrag {
    unit: SelectionUnit,
    /// The word or line that was clicked, which stays selected wherever the pointer goes.
    initial: (TextPosition, TextPosition),
    mouse_position: Point<Pixels>,
    last_autoscroll: Option<Instant>,
}

struct TextHit {
    position: TextPosition,
    /// The character nearest to the point, if the page has any.
    char_index: Option<usize>,
    chars: Arc<PageChars>,
}

impl TextHit {
    fn unit_range(&self, unit: SelectionUnit) -> (TextPosition, TextPosition) {
        let page_index = self.position.page_index;
        let range = match (unit, self.char_index) {
            (SelectionUnit::Word, Some(char_index)) => self.chars.word_range(char_index),
            (SelectionUnit::Line, Some(char_index)) => self.chars.line_range(char_index),
            _ => return (self.position, self.position),
        };
        (
            TextPosition::new(page_index, range.start),
            TextPosition::new(page_index, range.end),
        )
    }
}

pub struct PdfView {
    pdf_item: Entity<PdfItem>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    zoom: f32,
    fit_mode: Option<FitMode>,
    scroll: Point<f32>,
    viewport_bounds: Option<Bounds<Pixels>>,
    layout: Option<PageLayout>,
    displayed_generation: Option<usize>,
    /// Content to keep at a viewport position the next time the layout is computed.
    pending_anchor: Option<(Anchor, Point<f32>)>,
    rendered_pages: HashMap<usize, RenderedPage>,
    pending_renders: HashMap<usize, PendingRender>,
    search: Option<SearchHighlights>,
    document_generation: Option<usize>,
    /// A match to scroll into view once its position on the page is known.
    match_to_reveal: Option<(usize, usize)>,
    /// Where the last activated match starts, so that the next search continues from
    /// there. Cleared when the view is scrolled, so the next search starts from the view.
    search_position: Option<(usize, u32)>,
    first_paint_logged: Option<usize>,
    /// The characters of the pages on and near the screen, for selecting text.
    page_chars: HashMap<usize, PageCharsState>,
    selection: Option<TextSelection>,
    selection_drag: Option<SelectionDrag>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl PdfView {
    pub fn new(
        pdf_item: Entity<PdfItem>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let document_generation = pdf_item
            .read(cx)
            .document()
            .map(|document| document.generation);
        let subscriptions = vec![
            cx.observe(&pdf_item, |this, pdf_item, cx| {
                cx.emit(PdfViewEvent::TitleChanged);
                // Matches refer to characters of a particular version of the document, so
                // the search bar searches again when it changes.
                let generation = pdf_item
                    .read(cx)
                    .document()
                    .map(|document| document.generation);
                if generation != this.document_generation {
                    this.document_generation = generation;
                    this.search = None;
                    this.match_to_reveal = None;
                    this.selection = None;
                    this.selection_drag = None;
                    cx.emit(SearchEvent::MatchesInvalidated);
                }
                cx.notify();
            }),
            cx.on_release_in(window, |this, window, cx| {
                for (_, page) in this.rendered_pages.drain() {
                    cx.drop_image(page.image, Some(window));
                }
            }),
        ];
        Self {
            pdf_item,
            project,
            focus_handle: cx.focus_handle(),
            zoom: 1.0,
            fit_mode: Some(FitMode::Width),
            scroll: point(0.0, 0.0),
            viewport_bounds: None,
            layout: None,
            displayed_generation: None,
            pending_anchor: None,
            rendered_pages: HashMap::default(),
            pending_renders: HashMap::default(),
            search: None,
            document_generation,
            match_to_reveal: None,
            search_position: None,
            first_paint_logged: None,
            page_chars: HashMap::default(),
            selection: None,
            selection_drag: None,
            context_menu: None,
            _subscriptions: subscriptions,
        }
    }

    fn viewport_size(&self) -> Option<(f32, f32)> {
        self.viewport_bounds
            .map(|bounds| (f32::from(bounds.size.width), f32::from(bounds.size.height)))
    }

    fn current_page(&self) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        let (_, viewport_height) = self.viewport_size()?;
        layout.page_at(self.scroll.y + viewport_height / 3.0)
    }

    fn page_count(&self, cx: &App) -> Option<usize> {
        self.pdf_item
            .read(cx)
            .document()
            .map(|document| document.page_sizes.len())
    }

    fn set_zoom(&mut self, zoom: f32, focus: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let zoom = clamp_zoom(zoom);
        self.fit_mode = None;
        self.anchor_current_view(focus);
        self.zoom = zoom;
        cx.notify();
    }

    /// Remembers which content is at `focus` (a window position) so the next layout keeps it
    /// there. Without a focus point, the center of the viewport is used.
    fn anchor_current_view(&mut self, focus: Option<Point<Pixels>>) {
        if self.pending_anchor.is_some() {
            return;
        }
        let (Some(layout), Some(bounds)) = (self.layout.as_ref(), self.viewport_bounds) else {
            return;
        };
        let viewport_point = match focus {
            Some(position) => point(
                f32::from(position.x - bounds.origin.x),
                f32::from(position.y - bounds.origin.y),
            ),
            None => point(
                f32::from(bounds.size.width) / 2.0,
                f32::from(bounds.size.height) / 2.0,
            ),
        };
        if let Some(anchor) = layout.anchor_at(
            self.scroll.x + viewport_point.x,
            self.scroll.y + viewport_point.y,
        ) {
            self.pending_anchor = Some((anchor, viewport_point));
        }
    }

    fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom * ZOOM_STEP, None, cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom / ZOOM_STEP, None, cx);
    }

    fn zoom_to_actual_size(
        &mut self,
        _: &ZoomToActualSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_zoom(1.0, None, cx);
    }

    fn set_fit_mode(&mut self, fit_mode: FitMode, cx: &mut Context<Self>) {
        self.anchor_current_view(None);
        self.fit_mode = Some(fit_mode);
        cx.notify();
    }

    fn fit_width(&mut self, _: &FitWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.set_fit_mode(FitMode::Width, cx);
    }

    fn fit_page(&mut self, _: &FitPage, _: &mut Window, cx: &mut Context<Self>) {
        self.set_fit_mode(FitMode::Page, cx);
    }

    fn go_to_page(&mut self, page_index: usize, cx: &mut Context<Self>) {
        let Some(top) = self
            .layout
            .as_ref()
            .and_then(|layout| layout.scroll_to_page(page_index))
        else {
            return;
        };
        self.pending_anchor = None;
        self.match_to_reveal = None;
        self.search_position = None;
        self.scroll.y = top;
        self.clamp_scroll();
        cx.notify();
    }

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(current_page) = self.current_page() {
            self.go_to_page(current_page + 1, cx);
        }
    }

    fn previous_page(&mut self, _: &PreviousPage, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(current_page) = self.current_page() {
            self.go_to_page(current_page.saturating_sub(1), cx);
        }
    }

    fn first_page(&mut self, _: &FirstPage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_page(0, cx);
    }

    fn last_page(&mut self, _: &LastPage, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(page_count) = self.page_count(cx) {
            self.go_to_page(page_count.saturating_sub(1), cx);
        }
    }

    fn scroll_by(&mut self, delta_x: f32, delta_y: f32, cx: &mut Context<Self>) {
        self.pending_anchor = None;
        self.match_to_reveal = None;
        self.search_position = None;
        self.scroll.x += delta_x;
        self.scroll.y += delta_y;
        self.clamp_scroll();
        cx.notify();
    }

    fn clamp_scroll(&mut self) {
        if let (Some(layout), Some((width, height))) = (self.layout.as_ref(), self.viewport_size())
        {
            let (x, y) = layout.clamp_scroll((self.scroll.x, self.scroll.y), width, height);
            self.scroll = point(x, y);
        }
    }

    fn scroll_up(&mut self, _: &ScrollUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(0.0, -SCROLL_LINE_HEIGHT, cx);
    }

    fn scroll_down(&mut self, _: &ScrollDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(0.0, SCROLL_LINE_HEIGHT, cx);
    }

    fn scroll_left(&mut self, _: &ScrollLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(-SCROLL_LINE_HEIGHT, 0.0, cx);
    }

    fn scroll_right(&mut self, _: &ScrollRight, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(SCROLL_LINE_HEIGHT, 0.0, cx);
    }

    fn screen_scroll_distance(&self) -> f32 {
        self.viewport_size()
            .map(|(_, height)| (height - SCROLL_LINE_HEIGHT).max(SCROLL_LINE_HEIGHT))
            .unwrap_or(SCROLL_LINE_HEIGHT)
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(0.0, -self.screen_scroll_distance(), cx);
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(0.0, self.screen_scroll_distance(), cx);
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.delta {
            ScrollDelta::Pixels(pixels) => point(f32::from(pixels.x), f32::from(pixels.y)),
            ScrollDelta::Lines(lines) => {
                point(lines.x * SCROLL_LINE_HEIGHT, lines.y * SCROLL_LINE_HEIGHT)
            }
        };
        if event.modifiers.control || event.modifiers.platform {
            // Platforms report one notch of a mouse wheel as a varying number of lines, so
            // each line-based event zooms by at most one step. Trackpads report many small
            // pixel deltas instead.
            let zoom_factor = match event.delta {
                ScrollDelta::Lines(lines) => ZOOM_STEP.powf(lines.y.clamp(-1.0, 1.0)),
                ScrollDelta::Pixels(pixels) => {
                    let delta_y = f32::from(pixels.y);
                    if delta_y > 0.0 {
                        1.0 + delta_y * 0.01
                    } else {
                        1.0 / (1.0 + delta_y.abs() * 0.01)
                    }
                }
            };
            self.set_zoom(self.zoom * zoom_factor, Some(event.position), cx);
        } else {
            self.scroll_by(-delta.x, -delta.y, cx);
        }
        cx.stop_propagation();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom * (1.0 + event.delta), Some(event.position), cx);
    }

    /// Computes the page layout for the current viewport, schedules any renders that are
    /// needed, and collects what to paint for the visible pages.
    fn layout_pages(
        &mut self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        images_to_drop: &mut Vec<Arc<RenderImage>>,
        cx: &mut Context<Self>,
    ) -> PagesFrame {
        let viewport_width = f32::from(bounds.size.width);
        let viewport_height = f32::from(bounds.size.height);
        let mut frame = PagesFrame {
            border_color: cx.theme().colors().border,
            selecting: self.selection_drag.is_some(),
            ..PagesFrame::default()
        };
        let Some(document) = self.pdf_item.read(cx).document().cloned() else {
            return frame;
        };

        if self
            .viewport_bounds
            .is_some_and(|old_bounds| old_bounds.size != bounds.size)
            && self.fit_mode.is_some()
        {
            self.anchor_current_view(None);
        }
        self.viewport_bounds = Some(bounds);

        let page_sizes = &document.page_sizes;
        match self.fit_mode {
            Some(FitMode::Width) => self.zoom = fit_width_zoom(page_sizes, viewport_width),
            Some(FitMode::Page) => {
                self.zoom = fit_page_zoom(page_sizes, viewport_width, viewport_height)
            }
            None => {}
        }
        let layout = PageLayout::new(page_sizes, self.zoom, viewport_width);

        if let Some((anchor, viewport_point)) = self.pending_anchor.take()
            && let Some((x, y)) = layout.position_of(anchor)
        {
            self.scroll = point(x - viewport_point.x, y - viewport_point.y);
        }
        let scroll_before_autoscroll = self.scroll;
        let autoscrolled = self.autoscroll_selection(bounds);
        self.reveal_match(&layout, viewport_width, viewport_height, &document, cx);
        let (scroll_x, scroll_y) = layout.clamp_scroll(
            (self.scroll.x, self.scroll.y),
            viewport_width,
            viewport_height,
        );
        self.scroll = point(scroll_x, scroll_y);
        // Stops once the view can't scroll further.
        frame.autoscrolling = autoscrolled && self.scroll != scroll_before_autoscroll;

        if self.displayed_generation != Some(document.generation) {
            self.displayed_generation = Some(document.generation);
            self.pending_renders.clear();
            self.page_chars.clear();
            // Pages past the end of a document that got shorter will never be re-rendered.
            let page_count = page_sizes.len();
            self.rendered_pages.retain(|page_index, page| {
                let keep = *page_index < page_count;
                if !keep {
                    images_to_drop.push(page.image.clone());
                }
                keep
            });
        }

        let visible_pages = layout.pages_in_span(scroll_y, scroll_y + viewport_height);
        let prerender_margin = viewport_height * PRERENDER_VIEWPORTS;
        let prerender_pages = layout.pages_in_span(
            scroll_y - prerender_margin,
            scroll_y + viewport_height + prerender_margin,
        );
        let keep_margin = viewport_height * KEEP_RENDERED_VIEWPORTS;
        let keep_pages = layout.pages_in_span(
            scroll_y - keep_margin,
            scroll_y + viewport_height + keep_margin,
        );

        // Visible pages first, so they are rendered before the ones just off screen, and
        // renders before text, so that text never delays what's on screen.
        let render_order = visible_pages
            .clone()
            .chain(prerender_pages.filter(|page_index| !visible_pages.contains(page_index)))
            .collect::<Vec<_>>();
        for page_index in render_order.iter().copied() {
            if let Some(page) = layout.pages.get(page_index) {
                let (width, height) = page_pixel_size(page, scale_factor);
                self.ensure_page_rendered(&document, page_index, width, height, cx);
                self.ensure_match_rects(&document, page_index, cx);
            }
        }
        for page_index in render_order {
            self.ensure_page_chars(&document, page_index, cx);
        }

        self.pending_renders
            .retain(|page_index, _| keep_pages.contains(page_index));
        self.page_chars
            .retain(|page_index, _| keep_pages.contains(page_index));
        self.rendered_pages.retain(|page_index, page| {
            let keep = keep_pages.contains(page_index);
            if !keep {
                images_to_drop.push(page.image.clone());
            }
            keep
        });

        if self.first_paint_logged != Some(document.generation)
            && visible_pages
                .clone()
                .all(|page_index| self.rendered_pages.contains_key(&page_index))
        {
            self.first_paint_logged = Some(document.generation);
            log::debug!(
                "PDF visible pages first painted {:?} after the load started",
                document.load_started.elapsed()
            );
        }

        let match_color = cx.theme().colors().search_match_background;
        let active_match_color = cx.theme().colors().search_active_match_background;
        let selection_color = selection_color(cx);
        let selection = self
            .selection
            .as_ref()
            .filter(|selection| selection.generation == document.generation)
            .map(TextSelection::range);
        for page_index in visible_pages {
            let Some(page) = layout.pages.get(page_index) else {
                continue;
            };
            let page_bounds = page_bounds(page, bounds.origin, self.scroll, scale_factor);
            frame.pages.push(PageFrame {
                bounds: page_bounds,
                image: self
                    .rendered_pages
                    .get(&page_index)
                    .map(|rendered| rendered.image.clone()),
            });

            if let Some(search) = &self.search
                && let Some(page_matches) = search.pages.get(&page_index)
                && let Some(rects) = &page_matches.rects
            {
                for (match_index, match_rects) in page_matches.match_indices.iter().zip(rects) {
                    let color = if search.active_match == Some(*match_index) {
                        active_match_color
                    } else {
                        match_color
                    };
                    frame.highlights.extend(
                        match_rects
                            .iter()
                            .map(|rect| (fraction_bounds(page_bounds, rect), color)),
                    );
                }
            }

            if let Some(PageCharsState::Loaded(chars)) = self.page_chars.get(&page_index) {
                frame.text_lines.extend(
                    chars
                        .lines
                        .iter()
                        .map(|line| fraction_bounds(page_bounds, line)),
                );
                if let Some((start, end)) = selection
                    && let Some(range) = page_char_range(start, end, page_index, chars.chars.len())
                {
                    frame.highlights.extend(
                        chars
                            .selection_rects(range)
                            .iter()
                            .map(|rect| (fraction_bounds(page_bounds, rect), selection_color)),
                    );
                }
            }
        }

        self.layout = Some(layout);
        if frame.autoscrolling {
            self.update_drag_selection(cx);
        }
        frame
    }

    /// Scrolls the view while a selection is dragged past its edges. Returns whether it
    /// scrolled.
    fn autoscroll_selection(&mut self, bounds: Bounds<Pixels>) -> bool {
        let Some(drag) = self.selection_drag.as_mut() else {
            return false;
        };
        let distance_past = |position: Pixels, start: Pixels, end: Pixels| {
            let distance = if position < start {
                f32::from(position - start)
            } else if position > end {
                f32::from(position - end)
            } else {
                0.0
            };
            distance.clamp(-AUTOSCROLL_MAX_DISTANCE, AUTOSCROLL_MAX_DISTANCE)
        };
        let distance_x = distance_past(drag.mouse_position.x, bounds.left(), bounds.right());
        let distance_y = distance_past(drag.mouse_position.y, bounds.top(), bounds.bottom());
        if distance_x == 0.0 && distance_y == 0.0 {
            drag.last_autoscroll = None;
            return false;
        }
        // Scrolled by elapsed time, so the speed doesn't depend on the frame rate.
        let now = Instant::now();
        let elapsed = drag
            .last_autoscroll
            .map_or(AUTOSCROLL_FIRST_STEP, |last| now.duration_since(last))
            .min(AUTOSCROLL_MAX_STEP)
            .as_secs_f32();
        drag.last_autoscroll = Some(now);
        self.scroll.x += distance_x * AUTOSCROLL_SPEED * elapsed;
        self.scroll.y += distance_y * AUTOSCROLL_SPEED * elapsed;
        self.pending_anchor = None;
        self.match_to_reveal = None;
        self.search_position = None;
        true
    }

    fn ensure_page_chars(
        &mut self,
        document: &Arc<LoadedDocument>,
        page_index: usize,
        cx: &mut Context<Self>,
    ) {
        if self.page_chars.contains_key(&page_index) {
            return;
        }
        let Some(page_size) = document.page_sizes.get(page_index).copied() else {
            return;
        };
        let handle = document.handle.clone();
        let generation = document.generation;
        let task = cx.spawn(async move |this, cx| {
            let result = match pdfium_worker::extract_page_chars(handle, page_index).await {
                Ok(chars) => Ok(cx
                    .background_spawn(async move { PageChars::new(chars, page_size) })
                    .await),
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                let is_current = this.displayed_generation == Some(generation)
                    && matches!(
                        this.page_chars.get(&page_index),
                        Some(PageCharsState::Loading { .. })
                    );
                if !is_current {
                    return;
                }
                match result {
                    Ok(chars) => {
                        this.page_chars
                            .insert(page_index, PageCharsState::Loaded(Arc::new(chars)));
                        // A drag over this page couldn't find a character until now.
                        this.update_drag_selection(cx);
                    }
                    Err(error) => {
                        log::error!(
                            "failed to read the characters of PDF page {}: {error:#}",
                            page_index + 1
                        );
                        this.page_chars.insert(page_index, PageCharsState::Failed);
                    }
                }
                cx.notify();
            })
            .log_err();
        });
        self.page_chars
            .insert(page_index, PageCharsState::Loading { _task: task });
    }

    /// Finds the text position at a point in the window. A point between pages belongs to
    /// the nearest page.
    fn hit_test(&self, position: Point<Pixels>) -> Option<TextHit> {
        let layout = self.layout.as_ref()?;
        let bounds = self.viewport_bounds?;
        let x = f32::from(position.x - bounds.origin.x) + self.scroll.x;
        let y = f32::from(position.y - bounds.origin.y) + self.scroll.y;
        let page_index = layout.page_at(y)?;
        let page = layout.pages.get(page_index)?;
        let Some(PageCharsState::Loaded(chars)) = self.page_chars.get(&page_index) else {
            return None;
        };
        if page.width <= 0.0 || page.height <= 0.0 {
            return None;
        }
        let hit = chars.hit_test((x - page.x) / page.width, (y - page.y) / page.height);
        Some(TextHit {
            // A page without text still takes part in a selection that spans it.
            position: TextPosition::new(page_index, hit.as_ref().map_or(0, |hit| hit.caret)),
            char_index: hit.map(|hit| hit.char_index),
            chars: chars.clone(),
        })
    }

    fn begin_selection(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(generation) = self.document_generation else {
            return;
        };
        let Some(hit) = self.hit_test(event.position) else {
            if self.selection.take().is_some() {
                cx.notify();
            }
            return;
        };
        let unit = match event.click_count {
            0 | 1 => SelectionUnit::Character,
            2 => SelectionUnit::Word,
            _ => SelectionUnit::Line,
        };
        let extended_selection = self.selection.as_mut().filter(|selection| {
            event.modifiers.shift
                && unit == SelectionUnit::Character
                && selection.generation == generation
        });
        let initial = match extended_selection {
            Some(selection) => {
                selection.head = hit.position;
                (selection.anchor, selection.anchor)
            }
            None => {
                let (start, end) = hit.unit_range(unit);
                self.selection = Some(TextSelection {
                    generation,
                    anchor: start,
                    head: end,
                });
                (start, end)
            }
        };
        self.selection_drag = Some(SelectionDrag {
            unit,
            initial,
            mouse_position: event.position,
            last_autoscroll: None,
        });
        cx.notify();
    }

    fn drag_selection(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = self.selection_drag.as_mut() else {
            return;
        };
        drag.mouse_position = position;
        self.update_drag_selection(cx);
        // Past the edges of the view, the next frame scrolls it.
        if self
            .viewport_bounds
            .is_some_and(|bounds| !bounds.contains(&position))
        {
            cx.notify();
        }
    }

    /// Moves the selection's head to the text under the pointer.
    fn update_drag_selection(&mut self, cx: &mut Context<Self>) {
        let (Some(drag), Some(bounds)) = (self.selection_drag.as_ref(), self.viewport_bounds)
        else {
            return;
        };
        // Past the edges of the view, the selection follows the text at the edge.
        let position = point(
            drag.mouse_position.x.clamp(bounds.left(), bounds.right()),
            drag.mouse_position.y.clamp(bounds.top(), bounds.bottom()),
        );
        let Some(hit) = self.hit_test(position) else {
            return;
        };
        let (unit_start, unit_end) = hit.unit_range(drag.unit);
        let (initial_start, initial_end) = drag.initial;
        let (anchor, head) = if unit_start < initial_start {
            (initial_end, unit_start)
        } else {
            (initial_start, unit_end.max(initial_end))
        };
        if let Some(selection) = self.selection.as_mut()
            && (selection.anchor != anchor || selection.head != head)
        {
            selection.anchor = anchor;
            selection.head = head;
            cx.notify();
        }
    }

    fn end_selection_drag(&mut self, cx: &mut Context<Self>) {
        if self.selection_drag.take().is_some() {
            if self.selection.as_ref().is_some_and(TextSelection::is_empty) {
                self.selection = None;
            }
            cx.notify();
        }
    }

    fn current_selection(&self) -> Option<&TextSelection> {
        self.selection.as_ref().filter(|selection| {
            !selection.is_empty() && Some(selection.generation) == self.document_generation
        })
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let (Some(generation), Some(page_count)) = (self.document_generation, self.page_count(cx))
        else {
            return;
        };
        let Some(last_page) = page_count.checked_sub(1) else {
            return;
        };
        self.selection = Some(TextSelection {
            generation,
            anchor: TextPosition::new(0, 0),
            head: TextPosition::page_end(last_page),
        });
        self.selection_drag = None;
        cx.notify();
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let Some((start, end)) = self.current_selection().map(TextSelection::range) else {
            return;
        };
        let Some(document) = self.pdf_item.read(cx).document().cloned() else {
            return;
        };
        let last_page = end
            .page_index
            .min(document.page_sizes.len().saturating_sub(1));
        let pages = (start.page_index..=last_page)
            .map(|page_index| match self.page_chars.get(&page_index) {
                Some(PageCharsState::Loaded(chars)) => (page_index, Some(chars.clone())),
                _ => (page_index, None),
            })
            .collect::<Vec<_>>();
        let page_text = move |chars: &PageChars, page_index: usize| {
            let mut text = String::new();
            if let Some(range) = page_char_range(start, end, page_index, chars.chars.len()) {
                chars.push_text(range, &mut text);
            }
            text
        };

        // A selection on the pages on screen is copied right away. The characters of other
        // pages are read from the document first.
        if pages.iter().all(|(_, chars)| chars.is_some()) {
            let mut text = String::new();
            for (page_index, chars) in &pages {
                if let Some(chars) = chars {
                    text_selection::append_page_text(&mut text, &page_text(chars, *page_index));
                }
            }
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return;
        }
        cx.spawn(async move |_, cx| {
            let started = Instant::now();
            let mut text = String::new();
            for (page_index, chars) in pages {
                let chars = match chars {
                    Some(chars) => chars,
                    None => {
                        let page_size = document.page_sizes[page_index];
                        match pdfium_worker::extract_page_chars_for_copy(
                            document.handle.clone(),
                            page_index,
                        )
                        .await
                        {
                            Ok(chars) => Arc::new(
                                cx.background_spawn(
                                    async move { PageChars::new(chars, page_size) },
                                )
                                .await,
                            ),
                            Err(error) => {
                                log::error!(
                                    "failed to copy the text of PDF page {}: {error:#}",
                                    page_index + 1
                                );
                                return;
                            }
                        }
                    }
                };
                text_selection::append_page_text(&mut text, &page_text(&chars, page_index));
            }
            log::debug!(
                "copied {} characters of PDF text in {:?}",
                text.len(),
                started.elapsed()
            );
            cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text)));
        })
        .detach();
    }

    fn deploy_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_selection = self.current_selection().is_some();
        let focus_handle = self.focus_handle.clone();
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            menu.context(focus_handle)
                .action_disabled_when(!has_selection, "Copy", Box::new(Copy))
                .action("Select All", Box::new(SelectAll))
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this
                    .context_menu
                    .as_ref()
                    .is_some_and(|(context_menu, _, _)| {
                        context_menu.focus_handle(cx).contains_focused(window, cx)
                    })
                {
                    cx.focus_self(window);
                }
                this.context_menu.take();
                cx.notify();
            },
        );
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn ensure_page_rendered(
        &mut self,
        document: &Arc<LoadedDocument>,
        page_index: usize,
        width: u32,
        height: u32,
        cx: &mut Context<Self>,
    ) {
        let generation = document.generation;
        let existing = self.rendered_pages.get(&page_index);
        if existing.is_some_and(|page| {
            page.generation == generation && page.width == width && page.height == height
        }) {
            self.pending_renders.remove(&page_index);
            return;
        }
        if self
            .pending_renders
            .get(&page_index)
            .is_some_and(|pending| {
                pending.generation == generation
                    && pending.width == width
                    && pending.height == height
            })
        {
            return;
        }

        // While zooming, many sizes are requested in quick succession; a short delay lets
        // superseded requests be dropped before they reach the render thread. Pages with
        // nothing on screen yet are rendered immediately.
        let debounce = existing.is_some();
        let handle = document.handle.clone();
        let task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(RERENDER_DEBOUNCE).await;
            }
            let result = pdfium_worker::render_page(handle, page_index, width, height).await;
            this.update(cx, |this, cx| {
                let is_current = this
                    .pending_renders
                    .get(&page_index)
                    .is_some_and(|pending| {
                        pending.generation == generation
                            && pending.width == width
                            && pending.height == height
                    });
                if !is_current {
                    return;
                }
                match result {
                    Ok(image) => {
                        this.pending_renders.remove(&page_index);
                        let old_page = this.rendered_pages.insert(
                            page_index,
                            RenderedPage {
                                image,
                                width,
                                height,
                                generation,
                            },
                        );
                        if let Some(old_page) = old_page {
                            cx.drop_image(old_page.image, None);
                        }
                        cx.notify();
                    }
                    Err(error) => {
                        log::error!("failed to render PDF page {}: {error:#}", page_index + 1);
                        if let Some(pending) = this.pending_renders.get_mut(&page_index) {
                            pending._task = None;
                        }
                    }
                }
            })
            .log_err();
        });
        self.pending_renders.insert(
            page_index,
            PendingRender {
                width,
                height,
                generation,
                _task: Some(task),
            },
        );
    }

    fn reveal_match(
        &mut self,
        layout: &PageLayout,
        viewport_width: f32,
        viewport_height: f32,
        document: &Arc<LoadedDocument>,
        cx: &mut Context<Self>,
    ) {
        let Some((match_index, page_index)) = self.match_to_reveal else {
            return;
        };
        let Some(page) = layout.pages.get(page_index) else {
            self.match_to_reveal = None;
            return;
        };
        let Some(search) = &self.search else {
            self.match_to_reveal = None;
            return;
        };
        let Some(page_matches) = search.pages.get(&page_index) else {
            self.match_to_reveal = None;
            return;
        };
        if page_matches.rects.is_none() {
            self.ensure_match_rects(document, page_index, cx);
            return;
        }
        self.match_to_reveal = None;
        let rects = search
            .active_match_rects(page_index)
            .filter(|_| search.active_match == Some(match_index))
            .unwrap_or_default();
        // Without a position for the match (e.g. PDFium couldn't compute one), show its page.
        let (left, top, right, bottom) = if rects.is_empty() {
            (
                page.x,
                page.y,
                page.x + page.width,
                page.y + page.height.min(viewport_height),
            )
        } else {
            rects.iter().fold(
                (f32::MAX, f32::MAX, f32::MIN, f32::MIN),
                |(left, top, right, bottom), rect| {
                    (
                        left.min(page.x + rect.left * page.width),
                        top.min(page.y + rect.top * page.height),
                        right.max(page.x + rect.right * page.width),
                        bottom.max(page.y + rect.bottom * page.height),
                    )
                },
            )
        };
        if top < self.scroll.y || bottom > self.scroll.y + viewport_height {
            self.scroll.y = (top + bottom) / 2.0 - viewport_height / 2.0;
        }
        if left < self.scroll.x || right > self.scroll.x + viewport_width {
            self.scroll.x = (left + right) / 2.0 - viewport_width / 2.0;
        }
    }

    fn ensure_match_rects(
        &mut self,
        document: &Arc<LoadedDocument>,
        page_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        if search.generation != document.generation {
            return;
        }
        let Some(page_matches) = search.pages.get_mut(&page_index) else {
            return;
        };
        if page_matches.rects.is_some() || page_matches.rects_task.is_some() {
            return;
        }
        let handle = document.handle.clone();
        let char_ranges = page_matches.char_ranges.clone();
        page_matches.rects_task = Some(cx.spawn(async move |this, cx| {
            let result =
                pdfium_worker::text_range_rects(handle, page_index, char_ranges.clone()).await;
            this.update(cx, |this, cx| {
                let Some(page_matches) = this
                    .search
                    .as_mut()
                    .and_then(|search| search.pages.get_mut(&page_index))
                    .filter(|page_matches| page_matches.char_ranges == char_ranges)
                else {
                    return;
                };
                page_matches.rects_task = None;
                page_matches.rects = Some(result.unwrap_or_else(|error| {
                    log::error!(
                        "failed to locate matches on PDF page {}: {error:#}",
                        page_index + 1
                    );
                    Vec::new()
                }));
                cx.notify();
            })
            .log_err();
        }));
    }

    fn render_toolbar(&self, page_count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let current_page = self.current_page().map_or(1, |page| page + 1);
        let zoom_percentage = format!("{}%", (self.zoom * 100.0).round() as i32);
        let fit_mode = self.fit_mode;
        h_flex()
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_1()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new("pdf-previous-page", IconName::ChevronUp)
                            .icon_size(IconSize::Small)
                            .disabled(current_page <= 1)
                            .tooltip(|_, cx| {
                                Tooltip::for_action("Previous Page", &PreviousPage, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.previous_page(&PreviousPage, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("pdf-next-page", IconName::ChevronDown)
                            .icon_size(IconSize::Small)
                            .disabled(current_page >= page_count)
                            .tooltip(|_, cx| Tooltip::for_action("Next Page", &NextPage, cx))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.next_page(&NextPage, window, cx)
                            })),
                    )
                    .child(
                        Label::new(format!("Page {current_page} of {page_count}"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new("pdf-zoom-out", IconName::Dash)
                            .icon_size(IconSize::Small)
                            .tooltip(|_, cx| Tooltip::for_action("Zoom Out", &ZoomOut, cx))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.zoom_out(&ZoomOut, window, cx)
                            })),
                    )
                    .child(
                        Button::new("pdf-zoom-level", zoom_percentage)
                            .label_size(LabelSize::Small)
                            .tooltip(|_, cx| {
                                Tooltip::for_action("Actual Size", &ZoomToActualSize, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.zoom_to_actual_size(&ZoomToActualSize, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("pdf-zoom-in", IconName::Plus)
                            .icon_size(IconSize::Small)
                            .tooltip(|_, cx| Tooltip::for_action("Zoom In", &ZoomIn, cx))
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.zoom_in(&ZoomIn, window, cx)
                                }),
                            ),
                    )
                    .child(
                        Button::new("pdf-fit-width", "Fit Width")
                            .label_size(LabelSize::Small)
                            .toggle_state(fit_mode == Some(FitMode::Width))
                            .tooltip(|_, cx| Tooltip::for_action("Fit Width", &FitWidth, cx))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.fit_width(&FitWidth, window, cx)
                            })),
                    )
                    .child(
                        Button::new("pdf-fit-page", "Fit Page")
                            .label_size(LabelSize::Small)
                            .toggle_state(fit_mode == Some(FitMode::Page))
                            .tooltip(|_, cx| Tooltip::for_action("Fit Page", &FitPage, cx))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.fit_page(&FitPage, window, cx)
                            })),
                    ),
            )
    }
}

struct PageFrame {
    bounds: Bounds<Pixels>,
    image: Option<Arc<RenderImage>>,
}

/// What a frame of the pages area paints.
#[derive(Default)]
struct PagesFrame {
    pages: Vec<PageFrame>,
    border_color: Hsla,
    /// Translucent rectangles over the pages: search matches, then the selection.
    highlights: Vec<(Bounds<Pixels>, Hsla)>,
    /// Lines of text, where the pointer shows a text cursor.
    text_lines: Vec<Bounds<Pixels>>,
    selecting: bool,
    autoscrolling: bool,
}

/// The size in device pixels that a page is rendered at.
fn page_pixel_size(page: &PageRect, scale_factor: f32) -> (u32, u32) {
    (
        (page.width * scale_factor).round().max(1.0) as u32,
        (page.height * scale_factor).round().max(1.0) as u32,
    )
}

/// Where a page is drawn in the window: aligned to device pixels and exactly the size of
/// its rendering, so that the rendering is drawn pixel for pixel, without resampling.
fn page_bounds(
    page: &PageRect,
    origin: Point<Pixels>,
    scroll: Point<f32>,
    scale_factor: f32,
) -> Bounds<Pixels> {
    let snap = |value: f32| (value * scale_factor).round() / scale_factor;
    let (width, height) = page_pixel_size(page, scale_factor);
    Bounds::new(
        point(
            px(snap(f32::from(origin.x) + page.x - scroll.x)),
            px(snap(f32::from(origin.y) + page.y - scroll.y)),
        ),
        size(
            px(width as f32 / scale_factor),
            px(height as f32 / scale_factor),
        ),
    )
}

/// Rectangles that share an edge on the page share it on screen too, so adjacent
/// highlights neither overlap nor leave a gap between them.
fn fraction_bounds(page_bounds: Bounds<Pixels>, rect: &PageFraction) -> Bounds<Pixels> {
    let origin = page_bounds.origin;
    let page_size = page_bounds.size;
    Bounds::from_corners(
        point(
            origin.x + page_size.width * rect.left,
            origin.y + page_size.height * rect.top,
        ),
        point(
            origin.x + page_size.width * rect.right,
            origin.y + page_size.height * rect.bottom,
        ),
    )
}

fn selection_color(cx: &App) -> Hsla {
    let mut color = cx.theme().players().local().selection;
    // Themes choose the selection color for their editor background, but pages are white,
    // so the opacity is kept in a range that stays visible and keeps text readable.
    color.a = color.a.clamp(0.25, 0.4);
    color
}

struct PdfPagesElement {
    view: Entity<PdfView>,
}

struct PdfPagesPrepaint {
    frame: PagesFrame,
    hitbox: Hitbox,
    line_hitboxes: Vec<Hitbox>,
}

impl Element for PdfPagesElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<PdfPagesPrepaint>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (
            window.request_layout(
                Style {
                    size: size(relative(1.).into(), relative(1.).into()),
                    ..Default::default()
                },
                [],
                cx,
            ),
            (),
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let scale_factor = window.scale_factor();
        let mut images_to_drop = Vec::new();
        let frame = self.view.update(cx, |view, cx| {
            view.layout_pages(bounds, scale_factor, &mut images_to_drop, cx)
        });
        for image in images_to_drop {
            cx.drop_image(image, Some(window));
        }
        if frame.autoscrolling {
            let view = self.view.clone();
            window.on_next_frame(move |_, cx| view.update(cx, |_, cx| cx.notify()));
        }
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let line_hitboxes = frame
            .text_lines
            .iter()
            .map(|line| window.insert_hitbox(*line, HitboxBehavior::Normal))
            .collect();
        Some(PdfPagesPrepaint {
            frame,
            hitbox,
            line_hitboxes,
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let Some(PdfPagesPrepaint {
            frame,
            hitbox,
            line_hitboxes,
        }) = prepaint.take()
        else {
            return;
        };
        // Pages and highlights are painted directly rather than as elements, since a common
        // word can have thousands of matches on screen.
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for page in &frame.pages {
                // The border goes around the page rather than over its edges.
                window.paint_quad(outline(
                    page.bounds.dilate(px(1.)),
                    frame.border_color,
                    BorderStyle::Solid,
                ));
                window.paint_quad(fill(page.bounds, gpui::white()));
                if let Some(image) = &page.image {
                    window
                        .paint_image(
                            page.bounds,
                            page.bounds,
                            Corners::default(),
                            image.clone(),
                            0,
                            false,
                        )
                        .log_err();
                }
            }
            for (highlight_bounds, color) in &frame.highlights {
                window.paint_quad(fill(*highlight_bounds, *color));
            }
        });

        for line_hitbox in &line_hitboxes {
            window.set_cursor_style(CursorStyle::IBeam, line_hitbox);
        }
        if frame.selecting {
            window.set_cursor_style(CursorStyle::IBeam, &hitbox);
        }

        window.on_mouse_event({
            let view = self.view.clone();
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                match event.button {
                    MouseButton::Left => {
                        view.update(cx, |view, cx| view.begin_selection(event, cx));
                    }
                    MouseButton::Right => {
                        view.update(cx, |view, cx| {
                            view.deploy_context_menu(event.position, window, cx)
                        });
                        // Keeps the view from taking focus back from the menu.
                        window.prevent_default();
                    }
                    _ => {}
                }
            }
        });
        // Listened to on the whole window, so that a drag continues outside the view.
        window.on_mouse_event({
            let view = self.view.clone();
            move |event: &MouseMoveEvent, phase, _, cx| {
                if phase != DispatchPhase::Bubble || view.read(cx).selection_drag.is_none() {
                    return;
                }
                view.update(cx, |view, cx| {
                    if event.pressed_button == Some(MouseButton::Left) {
                        view.drag_selection(event.position, cx);
                    } else {
                        view.end_selection_drag(cx);
                    }
                });
            }
        });
        window.on_mouse_event({
            let view = self.view.clone();
            move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && view.read(cx).selection_drag.is_some()
                {
                    view.update(cx, |view, cx| view.end_selection_drag(cx));
                }
            }
        });
    }
}

pub enum PdfViewEvent {
    TitleChanged,
}

impl EventEmitter<PdfViewEvent> for PdfView {}

impl EventEmitter<SearchEvent> for PdfView {}

impl SearchableItem for PdfView {
    type Match = PdfMatch;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: true,
            word: true,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    fn search_bar_visibility_changed(
        &mut self,
        visible: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Start extracting text while the query is typed, so the first search is quick.
        if visible {
            self.pdf_item
                .update(cx, |pdf_item, cx| pdf_item.document_text(cx));
        }
    }

    fn clear_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.search.take().is_some() {
            cx.notify();
        }
        self.match_to_reveal = None;
    }

    fn update_matches(
        &mut self,
        matches: &[PdfMatch],
        active_match_index: Option<usize>,
        _token: SearchToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(generation) = matches.first().map(|search_match| search_match.generation) else {
            self.clear_matches(window, cx);
            return;
        };
        // After a reload, the search bar keeps the old matches until it has searched again.
        if Some(generation) != self.document_generation {
            return;
        }
        // Matches are sorted by page, so they are grouped by page rather than looked up
        // one at a time; a common word can have hundreds of thousands of them.
        let matches_by_page = || matches.chunk_by(|a, b| a.page_index == b.page_index);

        // The search bar updates the matches each time the active match changes.
        if let Some(search) = &mut self.search
            && search.generation == generation
            && search.match_count == matches.len()
            && matches_by_page().all(|page_matches| {
                page_matches.first().is_some_and(|first| {
                    search.pages.get(&first.page_index).is_some_and(|page| {
                        page.char_ranges.len() == page_matches.len()
                            && page.char_ranges.iter().zip(page_matches).all(
                                |(char_range, search_match)| *char_range == search_match.char_range,
                            )
                    })
                })
            })
        {
            if search.active_match != active_match_index {
                search.active_match = active_match_index;
                cx.notify();
            }
            return;
        }

        let mut old_pages = match self.search.take() {
            Some(search) if search.generation == generation => search.pages,
            _ => HashMap::default(),
        };
        let mut pages: HashMap<usize, PageMatches> = HashMap::default();
        let mut first_match_index = 0;
        for page_matches in matches_by_page() {
            let Some(first) = page_matches.first() else {
                continue;
            };
            let page = pages
                .entry(first.page_index)
                .or_insert_with(|| PageMatches {
                    match_indices: Vec::new(),
                    char_ranges: Vec::new(),
                    rects: None,
                    rects_task: None,
                });
            page.match_indices
                .extend(first_match_index..first_match_index + page_matches.len());
            page.char_ranges.extend(
                page_matches
                    .iter()
                    .map(|search_match| search_match.char_range.clone()),
            );
            first_match_index += page_matches.len();
        }
        // Keep the rectangles of pages whose matches are unchanged.
        for (page_index, page) in &mut pages {
            if let Some(old_page) = old_pages.remove(page_index)
                && old_page.char_ranges == page.char_ranges
            {
                page.rects = old_page.rects;
                page.rects_task = old_page.rects_task;
            }
        }
        self.search = Some(SearchHighlights {
            generation,
            match_count: matches.len(),
            pages,
            active_match: active_match_index,
        });
        cx.notify();
    }

    fn query_suggestion(
        &mut self,
        _seed_query_override: Option<SeedQuerySetting>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> String {
        String::new()
    }

    fn activate_match(
        &mut self,
        index: usize,
        matches: &[PdfMatch],
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(search_match) = matches
            .get(index)
            .filter(|search_match| Some(search_match.generation) == self.document_generation)
        else {
            return;
        };
        if let Some(search) = &mut self.search {
            search.active_match = Some(index);
        }
        self.search_position = Some(search_match.position());
        self.match_to_reveal = Some((index, search_match.page_index));
        // The search bar learns which match is active through this event.
        cx.emit(SearchEvent::ActiveMatchChanged);
        cx.notify();
    }

    fn select_matches(
        &mut self,
        _matches: &[PdfMatch],
        _token: SearchToken,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn replace(
        &mut self,
        _: &PdfMatch,
        _: &SearchQuery,
        _token: SearchToken,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<PdfMatch>> {
        let Some((generation, text)) = self.pdf_item.update(cx, |pdf_item, cx| {
            let generation = pdf_item.document()?.generation;
            Some((generation, pdf_item.document_text(cx)?))
        }) else {
            return Task::ready(Vec::new());
        };
        cx.background_spawn(async move {
            let pages = text.await;
            let started = Instant::now();
            let matches = find_text_matches(&query, &pages, generation);
            log::debug!(
                "found {} PDF matches in {:?}",
                matches.len(),
                started.elapsed()
            );
            matches
        })
    }

    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[PdfMatch],
        _token: SearchToken,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        if matches.is_empty() {
            return None;
        }
        // Matches can share a starting character (e.g. inside a ligature), so the active
        // match is kept rather than found again from its position.
        if let Some(active_match) = self.search.as_ref().and_then(|search| search.active_match)
            && matches
                .get(active_match)
                .is_some_and(|search_match| Some(search_match.position()) == self.search_position)
        {
            return Some(active_match);
        }
        let position = self.search_position.unwrap_or_else(|| {
            let first_visible_page = self.layout.as_ref().map_or(0, |layout| {
                layout
                    .pages_in_span(self.scroll.y, self.scroll.y + 1.0)
                    .start
            });
            (first_visible_page, 0)
        });
        Some(match direction {
            Direction::Next => matches
                .iter()
                .position(|search_match| search_match.position() >= position)
                .unwrap_or(0),
            Direction::Prev => matches
                .iter()
                .rposition(|search_match| search_match.position() <= position)
                .unwrap_or(matches.len() - 1),
        })
    }
}

fn find_text_matches(query: &SearchQuery, pages: &[PageText], generation: usize) -> Vec<PdfMatch> {
    let mut matches: Vec<PdfMatch> = Vec::new();
    for (page_index, page) in pages.iter().enumerate() {
        for byte_range in query.search_str(&page.text) {
            let Some(char_range) = page.char_range(byte_range) else {
                continue;
            };
            // Every letter of an expanded ligature maps to the same character, so e.g. "f"
            // matches twice in "ﬀ".
            if matches.last().is_some_and(|previous| {
                previous.page_index == page_index && previous.char_range == char_range
            }) {
                continue;
            }
            matches.push(PdfMatch {
                generation,
                page_index,
                char_range,
            });
        }
    }
    matches
}

impl Focusable for PdfView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PdfView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item = self.pdf_item.read(cx);
        let content = match &item.state {
            DocumentState::Loading => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(Label::new("Loading PDF…").color(Color::Muted))
                .into_any_element(),
            DocumentState::Failed(error) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .p_4()
                .child(Label::new(format!("Could not open {}", item.file_name())))
                .child(Label::new(error.clone()).color(Color::Muted))
                .into_any_element(),
            DocumentState::Loaded(document) => {
                let page_count = document.page_sizes.len();
                v_flex()
                    .size_full()
                    .child(self.render_toolbar(page_count, cx))
                    .child(
                        div()
                            .id("pdf-pages")
                            .flex_1()
                            .w_full()
                            .overflow_hidden()
                            .on_scroll(cx.listener(Self::handle_scroll))
                            .on_pinch(cx.listener(Self::handle_pinch))
                            .child(PdfPagesElement { view: cx.entity() }),
                    )
                    .into_any_element()
            }
        };

        div()
            .track_focus(&self.focus_handle(cx))
            .key_context("PdfViewer")
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::zoom_to_actual_size))
            .on_action(cx.listener(Self::fit_width))
            .on_action(cx.listener(Self::fit_page))
            .on_action(cx.listener(Self::next_page))
            .on_action(cx.listener(Self::previous_page))
            .on_action(cx.listener(Self::first_page))
            .on_action(cx.listener(Self::last_page))
            .on_action(cx.listener(Self::scroll_up))
            .on_action(cx.listener(Self::scroll_down))
            .on_action(cx.listener(Self::scroll_left))
            .on_action(cx.listener(Self::scroll_right))
            .on_action(cx.listener(Self::scroll_page_up))
            .on_action(cx.listener(Self::scroll_page_down))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::select_all))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(content)
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Item for PdfView {
    type Event = PdfViewEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(workspace::item::ItemEvent)) {
        match event {
            PdfViewEvent::TitleChanged => {
                f(workspace::item::ItemEvent::UpdateTab);
                f(workspace::item::ItemEvent::UpdateBreadcrumbs);
            }
        }
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.pdf_item.entity_id(), self.pdf_item.read(cx))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(
            self.pdf_item
                .read(cx)
                .abs_path
                .compact()
                .to_string_lossy()
                .into_owned()
                .into(),
        )
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let project_path = self.pdf_item.read(cx).project_path.clone();
        let label_color = if ItemSettings::get_global(cx).git_status {
            let project = self.project.read(cx);
            let git_status = project
                .project_path_git_status(&project_path, cx)
                .map(|status| status.summary())
                .unwrap_or_default();
            project
                .entry_for_path(&project_path, cx)
                .map(|entry| {
                    entry_git_aware_label_color(git_status, entry.is_ignored, params.selected)
                })
                .unwrap_or_else(|| params.text_color())
        } else {
            params.text_color()
        };

        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(label_color)
            .when(params.preview, |this| this.italic())
            .into_any_element()
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.pdf_item.read(cx).file_name()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        let abs_path = &self.pdf_item.read(cx).abs_path;
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(abs_path, cx))
            .flatten()
            .map(Icon::from_path)
    }

    fn breadcrumb_location(&self, cx: &App) -> workspace::ToolbarItemLocation {
        if EditorSettings::get_global(cx).toolbar.breadcrumbs {
            workspace::ToolbarItemLocation::PrimaryLeft
        } else {
            workspace::ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        let project = self.project.read(cx);
        let project_path = &self.pdf_item.read(cx).project_path;
        let mut path = project_path.path.to_rel_path_buf();
        // When a single file is opened as its own worktree, its relative path is empty.
        if (project.visible_worktrees(cx).count() > 1 || path.is_empty())
            && let Some(worktree) = project.worktree_for_id(project_path.worktree_id, cx)
        {
            path = worktree.read(cx).root_name().join(&path);
        }
        let text = path.display(project.path_style(cx)).to_string();
        let font = ThemeSettings::get_global(cx).buffer_font.clone();
        Some((
            vec![HighlightedText {
                text: text.into(),
                highlights: vec![],
            }],
            Some(font),
        ))
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let pdf_item = self.pdf_item.clone();
        let project = self.project.clone();
        let zoom = self.zoom;
        let fit_mode = self.fit_mode;
        let scroll = self.scroll;
        Task::ready(Some(cx.new(|cx| {
            let mut view = PdfView::new(pdf_item, project, window, cx);
            view.zoom = zoom;
            view.fit_mode = fit_mode;
            view.scroll = scroll;
            view
        })))
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self
    where
        Self: Sized,
    {
        Self::new(item, project, window, cx)
    }

    fn for_broken_project_item(
        abs_path: &Path,
        is_local: bool,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView>
    where
        Self: Sized,
    {
        Some(InvalidItemView::new(abs_path, is_local, error, window, cx))
    }
}

impl SerializableItem for PdfView {
    fn serialized_item_kind() -> &'static str {
        "PdfView"
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        let db = PdfViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let pdf_path = db
                .get_pdf_path(item_id, workspace_id)?
                .context("No PDF path found")?;

            let (worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(pdf_path.clone(), false, cx)
                })
                .await
                .context("Path not found")?;
            let worktree_id = worktree.update(cx, |worktree, _cx| worktree.id());
            let project_path = ProjectPath {
                worktree_id,
                path: relative_path,
            };

            let open_task = cx
                .update(|_, cx| {
                    <PdfItem as project::ProjectItem>::try_open(&project, &project_path, cx)
                })?
                .context("not a local PDF file")?;
            let pdf_item = open_task.await?;
            cx.update(|window, cx| Ok(cx.new(|cx| PdfView::new(pdf_item, project, window, cx))))?
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let db = PdfViewerDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "pdf_viewers", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let pdf_path = self.pdf_item.read(cx).abs_path.clone();
        let db = PdfViewerDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_pdf_path(item_id, workspace_id, pdf_path).await },
        ))
    }

    fn should_serialize(&self, _event: &Self::Event) -> bool {
        false
    }
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct PdfViewerDb(ThreadSafeConnection);

    impl Domain for PdfViewerDb {
        const NAME: &str = stringify!(PdfViewerDb);

        const MIGRATIONS: &[&str] = &[sql!(
                CREATE TABLE pdf_viewers (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,

                    pdf_path BLOB,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
        )];
    }

    db::static_connection!(PdfViewerDb, [WorkspaceDb]);

    impl PdfViewerDb {
        query! {
            pub async fn save_pdf_path(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                pdf_path: PathBuf
            ) -> Result<()> {
                INSERT OR REPLACE INTO pdf_viewers(item_id, workspace_id, pdf_path)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_pdf_path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT pdf_path
                FROM pdf_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use util::paths::PathMatcher;

    use super::*;
    use crate::pdfium_worker::page_text_from_unicode;

    #[test]
    fn test_find_text_matches() {
        // "di\u{fb00}erent off": the ligature is character 2.
        let mut characters: Vec<u32> = "di".chars().map(|character| character as u32).collect();
        characters.push(0xfb00);
        characters.extend("erent off".chars().map(|character| character as u32));
        let pages = vec![page_text_from_unicode(&characters), PageText::default()];

        let query = SearchQuery::text(
            "f",
            false,
            false,
            false,
            PathMatcher::default(),
            PathMatcher::default(),
            false,
            None,
        )
        .unwrap();
        let ranges: Vec<_> = find_text_matches(&query, &pages, 3)
            .into_iter()
            .map(|search_match| {
                assert_eq!(search_match.generation, 3);
                (search_match.page_index, search_match.char_range)
            })
            .collect();
        assert_eq!(ranges, vec![(0, 2..3), (0, 10..11), (0, 11..12)]);

        let query = SearchQuery::text(
            "different",
            true,
            false,
            false,
            PathMatcher::default(),
            PathMatcher::default(),
            false,
            None,
        )
        .unwrap();
        let ranges: Vec<_> = find_text_matches(&query, &pages, 0)
            .into_iter()
            .map(|search_match| search_match.char_range)
            .collect();
        assert_eq!(ranges, vec![0..8]);
    }
}
