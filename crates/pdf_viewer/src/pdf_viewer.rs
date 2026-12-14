mod page_layout;
mod pdfium_worker;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use editor::{EditorSettings, items::entry_git_aware_label_color};
use file_icons::FileIcons;
use fs::{Fs, PathEventKind};
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, Bounds, Context, Element, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, Font, GlobalElementId, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, ObjectFit, ParentElement, PinchEvent, Pixels, Point, Render, RenderImage,
    ScrollDelta, ScrollWheelEvent, Style, Styled, StyledImage, Subscription, Task, WeakEntity,
    Window, actions, div, img, point, px, size,
};
use persistence::PdfViewerDb;
use project::{Project, ProjectEntryId, ProjectPath};
use settings::Settings;
use theme_settings::ThemeSettings;
use ui::{Tooltip, prelude::*};
use util::{ResultExt as _, paths::PathExt};
use workspace::{
    ItemId, ItemSettings, Pane, Workspace, WorkspaceId, delete_unloaded_items,
    invalid_item_view::InvalidItemView,
    item::{HighlightedText, Item, ProjectItem, SerializableItem, TabContentParams},
};

use crate::page_layout::{Anchor, PageLayout, clamp_zoom, fit_page_zoom, fit_width_zoom};
use crate::pdfium_worker::{DocumentHandle, PageSize};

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
}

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
            // Opening the first document loads the PDFium library, so keep it off the
            // main thread.
            let result = cx
                .background_spawn(async move {
                    let bytes = fs
                        .load_bytes(&abs_path)
                        .await
                        .with_context(|| format!("failed to read {}", abs_path.display()))?;
                    pdfium_worker::open_document(bytes).await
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
    _subscriptions: Vec<Subscription>,
}

impl PdfView {
    pub fn new(
        pdf_item: Entity<PdfItem>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.observe(&pdf_item, |_, _, cx| {
                cx.emit(PdfViewEvent::TitleChanged);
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

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
    /// needed, and builds the elements for the visible pages.
    fn layout_pages(
        &mut self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        images_to_drop: &mut Vec<Arc<RenderImage>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let viewport_width = f32::from(bounds.size.width);
        let viewport_height = f32::from(bounds.size.height);
        let Some(document) = self.pdf_item.read(cx).document().cloned() else {
            return div().into_any_element();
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
        let (scroll_x, scroll_y) = layout.clamp_scroll(
            (self.scroll.x, self.scroll.y),
            viewport_width,
            viewport_height,
        );
        self.scroll = point(scroll_x, scroll_y);

        if self.displayed_generation != Some(document.generation) {
            self.displayed_generation = Some(document.generation);
            self.pending_renders.clear();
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

        // Visible pages first, so they are rendered before the ones just off screen.
        let render_order = visible_pages
            .clone()
            .chain(prerender_pages.filter(|page_index| !visible_pages.contains(page_index)));
        for page_index in render_order {
            if let Some(page) = layout.pages.get(page_index) {
                let width = (page.width * scale_factor).round().max(1.0) as u32;
                let height = (page.height * scale_factor).round().max(1.0) as u32;
                self.ensure_page_rendered(&document, page_index, width, height, cx);
            }
        }

        self.pending_renders
            .retain(|page_index, _| keep_pages.contains(page_index));
        self.rendered_pages.retain(|page_index, page| {
            let keep = keep_pages.contains(page_index);
            if !keep {
                images_to_drop.push(page.image.clone());
            }
            keep
        });

        let page_background = gpui::white();
        let border_color = cx.theme().colors().border;
        let pages = visible_pages.filter_map(|page_index| {
            let page = layout.pages.get(page_index)?;
            let image = self
                .rendered_pages
                .get(&page_index)
                .map(|rendered| rendered.image.clone());
            Some(
                div()
                    .absolute()
                    .left(px(page.x - scroll_x))
                    .top(px(page.y - scroll_y))
                    .w(px(page.width))
                    .h(px(page.height))
                    .bg(page_background)
                    .border_1()
                    .border_color(border_color)
                    .when_some(image, |this, image| {
                        this.child(
                            img(image)
                                .id(ElementId::NamedInteger(
                                    "pdf-page".into(),
                                    page_index as u64,
                                ))
                                .size_full()
                                .object_fit(ObjectFit::Fill),
                        )
                    }),
            )
        });
        let element = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .children(pages)
            .into_any_element();

        self.layout = Some(layout);
        element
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

struct PdfPagesElement {
    view: Entity<PdfView>,
}

impl IntoElement for PdfPagesElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for PdfPagesElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<AnyElement>;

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
        let mut element = self.view.update(cx, |view, cx| {
            view.layout_pages(bounds, scale_factor, &mut images_to_drop, cx)
        });
        for image in images_to_drop {
            cx.drop_image(image, Some(window));
        }
        element.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
        Some(element)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(mut element) = prepaint.take() {
            element.paint(window, cx);
        }
    }
}

pub enum PdfViewEvent {
    TitleChanged,
}

impl EventEmitter<PdfViewEvent> for PdfView {}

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
                            .on_scroll_wheel(cx.listener(Self::handle_scroll_wheel))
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
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(content)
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
        let mut path = project_path.path.clone();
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
        _window: &mut Window,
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
