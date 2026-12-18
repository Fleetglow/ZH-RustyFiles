//! Recycle Bin page: browse and sort deleted items, restore, empty. All shell work off the UI thread.
//! Every layout shares the same sort and search (name or original location). Details also sorts by clicking a column header.
//! "Kalıcı olarak sil" removes the selected items from the bin for good (Delete or Shift+Delete, the
//! menu, the button) after a confirmation of ours; the bin's own settings open as a small dialog
//! (`recycle_settings_view`). Right click opens our menu.

use crate::t;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures::{SinkExt, StreamExt};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarHandle};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::{SortDir, format};
use rf_win::recycle::RecycleItem;
use serde::{Deserialize, Serialize};

use crate::actions::{
    ClearSelection, CutItems, DeleteItems, DeletePermanently, ExtendFirst, ExtendLast, ExtendLeft, ExtendNext,
    ExtendPageDown, ExtendPageUp, ExtendPrev, ExtendRight, InvertSelection, PageDown, PageUp, Refresh,
    SelectAll, SelectFirst, SelectLast, SelectLeft, SelectNext, SelectPrev, SelectRight, ShowContextMenu, ToggleSelection,
};
use crate::fluent_menu::{self, Item, Menu, MenuIcon};
use crate::folder_view::{
    COL_ROW_H, COL_W, DEFAULT_GRID_SIZE, DEFAULT_ROW_SIZE, FolderView, GRID_SIZES, GridStyle, LIST_COL_MAX, LIST_COL_MIN, LIST_MEASURE_MOST,
    LIST_WIDTHS, PAGE_STEP, TILE_VISUAL, ViewMode, details_row_height, fitted_thumbnail_size,
    list_row_height, marquee_reach, marquee_scroll_speed, next_linear_index, photos, thumbnail_extension_strip, tile_extension_space,
};
use crate::image_cache::ImageCache;
use crate::recycle_settings_view::{BinDialogEvent, BinSettingsDialog, Store};
use crate::recycle_text;
use crate::settings::Settings;
use crate::theme::{self, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Col {
    Name,
    Location,
    Deleted,
    Size,
    Type,
}

impl Col {
    fn label(self) -> &'static str {
        match self {
            Self::Name => t!("Ad"),
            Self::Location => t!("Özgün konum"),
            Self::Deleted => t!("Silinme tarihi"),
            Self::Size => t!("Boyut"),
            Self::Type => t!("Tür"),
        }
    }

    fn initial_direction(self) -> SortDir {
        match self {
            Self::Name | Self::Location | Self::Type => SortDir::Asc,
            Self::Deleted | Self::Size => SortDir::Desc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Layout {
    Details,
    List,
    Cards,
    Grid,
    Photos,
    Columns,
}

impl Layout {
    fn from_folder_layout(mode: ViewMode, style: GridStyle) -> Self {
        match (mode, style) {
            (ViewMode::Details, _) => Self::Details,
            (ViewMode::Grid, GridStyle::List) => Self::List,
            (ViewMode::Grid, GridStyle::Cards) => Self::Cards,
            (ViewMode::Grid, GridStyle::Tiles) => Self::Grid,
            (ViewMode::Grid, GridStyle::Photos) => Self::Photos,
            (ViewMode::Columns, _) => Self::Columns,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    layout: Layout,
    sort_by: Col,
    sort_direction: SortDir,
    dirs_first: bool,
    files_first: bool,
    row_size: u8,
    grid_size: u8,
    list_size: u8,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            layout: Layout::Details,
            sort_by: Col::Deleted,
            sort_direction: SortDir::Desc,
            dirs_first: false,
            files_first: false,
            row_size: DEFAULT_ROW_SIZE,
            grid_size: DEFAULT_GRID_SIZE,
            list_size: 0,
        }
    }
}

impl Preferences {
    pub(crate) fn folder_layout(self) -> (ViewMode, GridStyle) {
        match self.layout {
            Layout::Details => (ViewMode::Details, GridStyle::Tiles),
            Layout::List => (ViewMode::Grid, GridStyle::List),
            Layout::Cards => (ViewMode::Grid, GridStyle::Cards),
            Layout::Grid => (ViewMode::Grid, GridStyle::Tiles),
            Layout::Photos => (ViewMode::Grid, GridStyle::Photos),
            Layout::Columns => (ViewMode::Columns, GridStyle::Tiles),
        }
    }

    pub(crate) fn layout_size(self) -> Option<u8> {
        Some(match self.layout {
            Layout::Details => self.row_size.min(crate::folder_view::ROW_SIZES.len() as u8 - 1),
            Layout::List => self.list_size.min(LIST_WIDTHS.len() as u8),
            Layout::Grid | Layout::Photos => self.grid_size.min(GRID_SIZES.len() as u8 - 1),
            Layout::Cards | Layout::Columns => return None,
        })
    }

    fn set_layout_size(&mut self, n: u8) {
        let (mode, style) = self.folder_layout();
        let n = n.min(FolderView::size_stops(mode, style) as u8 - 1);
        match self.layout {
            Layout::Details => self.row_size = n,
            Layout::List => self.list_size = n,
            Layout::Grid | Layout::Photos => self.grid_size = n,
            Layout::Cards | Layout::Columns => {}
        }
    }

    fn grid_geometry(self) -> (f32, f32, u32) {
        GRID_SIZES[(self.grid_size as usize).min(GRID_SIZES.len() - 1)]
    }

    fn row_height(self, text_percent: u16) -> Pixels {
        let base = match self.layout {
            Layout::Details => details_row_height(self.row_size),
            Layout::List => list_row_height(),
            Layout::Columns => COL_ROW_H,
            Layout::Cards => px(72.),
            Layout::Photos => px(photos::UNIT),
            Layout::Grid => {
                let (_, height, thumb) = self.grid_geometry();
                px(height) + tile_extension_space(px(thumb as f32 * TILE_VISUAL))
            }
        };
        // Keep enlarged text inside its row, with identical geometry for rendering and selection.
        base * (crate::settings::rem_for(text_percent) / 16.).max(1.)
    }

    fn picture_size(self, row_height: Pixels, cell_width: Pixels) -> Pixels {
        let picture = match self.layout {
            Layout::Details => px(ROW_PICTURE),
            Layout::List => px(20.),
            Layout::Columns => px(16.),
            Layout::Cards => px(48.),
            Layout::Photos => px(GRID_SIZES[0].2 as f32 * TILE_VISUAL),
            Layout::Grid => {
                let (_, _, thumb) = self.grid_geometry();
                px(thumb as f32 * TILE_VISUAL).min((cell_width - px(16.)).max(px(1.)))
            }
        };
        picture.min(row_height)
    }

    fn wheel(&mut self, action: WheelAction, steps: i32) {
        let step = steps.signum();
        for _ in 0..steps.unsigned_abs() {
            let (mode, style) = self.folder_layout();
            match action {
                WheelAction::Layout => {
                    if let Some((mode, style)) = FolderView::stepped_layout(mode, style, step) {
                        self.layout = Layout::from_folder_layout(mode, style);
                    }
                }
                WheelAction::Size => {
                    if let Some(size) = self.layout_size().and_then(|n| step_size(mode, style, n, step)) {
                        self.set_layout_size(size);
                    }
                }
                WheelAction::Zoom => self.zoom(step),
            }
        }
    }

    fn zoom(&mut self, delta: i32) {
        let (mode, style) = self.folder_layout();
        let grid_size = self.grid_size.min(GRID_SIZES.len() as u8 - 1);
        if let Some((mode, style, size)) = zoom_layout(mode, style, grid_size, delta) {
            self.layout = Layout::from_folder_layout(mode, style);
            self.grid_size = size;
        }
    }
}

#[derive(Clone, Copy)]
enum WheelAction {
    Layout,
    Size,
    Zoom,
}

fn step_size(mode: ViewMode, style: GridStyle, size: u8, delta: i32) -> Option<u8> {
    let next = (size as i32 + delta).clamp(0, FolderView::size_stops(mode, style) as i32 - 1) as u8;
    (next != size).then_some(next)
}

/// Explorer's size sequence: Details, List, then the Tiles grid from smallest to largest.
fn zoom_layout(mode: ViewMode, style: GridStyle, grid_size: u8, delta: i32) -> Option<(ViewMode, GridStyle, u8)> {
    match (mode, style, delta) {
        (ViewMode::Details, _, 1..) => Some((ViewMode::Grid, GridStyle::List, grid_size)),
        (ViewMode::Grid, GridStyle::Tiles, ..=-1) if grid_size == 0 => Some((ViewMode::Grid, GridStyle::List, 0)),
        (ViewMode::Grid, GridStyle::Tiles | GridStyle::Photos, _) => step_size(mode, style, grid_size, delta).map(|size| (mode, style, size)),
        (ViewMode::Grid, GridStyle::List, ..=0) => Some((ViewMode::Details, GridStyle::Tiles, grid_size)),
        (_, _, 1..) => Some((ViewMode::Grid, GridStyle::Tiles, 0)),
        _ => None,
    }
}

const MIN_NAME_WIDTH: f32 = 120.;

struct ResizeColumn {
    column: Col,
    start_x: Pixels,
    width: f32,
    name_width: f32,
}

/// The state the command bar over the page is drawn from, read off the page in one go.
pub(crate) struct BinBar {
    /// A shown row is selected (the same rule the commands act by).
    pub has_sel: bool,
    pub busy: bool,
    /// The bin is still being read: the count so far is not all of it yet.
    pub loading: bool,
    /// The bin listed nothing.
    pub empty: bool,
    /// All the items the bin listed, and the rows the search lets through.
    pub count: usize,
    pub shown: usize,
    pub total: u64,
    /// What the last command did, and whether it is a problem.
    pub status: Option<(String, bool)>,
}

struct ResizeGhost;

impl Render for ResizeGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

fn name_cell(cell: Div, width: Option<f32>) -> Div {
    match width {
        Some(width) => cell.w(px(width)).flex_shrink_0(),
        None => cell.flex_1().min_w(px(MIN_NAME_WIDTH)),
    }
}

/// A selection box: where the press was and where the pointer is, in the list's content coordinates (scrolled with the rows), and the
/// selection it adds to.
struct Band {
    start: Point<Pixels>,
    cur: Point<Pixels>,
    base: HashSet<usize>,
    edge: Point<Pixels>,
    over: f32,
}

struct PhotoLayout {
    geometry: photos::Layout,
    order: Vec<usize>,
}

impl PhotoLayout {
    fn new(items: &Rows, order: &[usize], aspects: &HashMap<usize, f32>, width: f32, target: f32) -> Self {
        let geometry = photos::ungrouped(order.len(), |pos| {
            matches!(row_category(&items[order[pos]]), crate::icons::Category::Image | crate::icons::Category::Video)
        }, |pos| aspects.get(&order[pos]).copied().unwrap_or(1.), width, target);
        let order = geometry.order.iter().map(|&pos| order[pos]).collect();
        Self { geometry, order }
    }
}

pub struct RecycleView {
    /// Shared with the background task that puts the rows in order (the search box asks for it at every key, and a bin of 130,000
    /// items takes a moment to filter and sort: that must not hold the interface thread).
    items: Rows,
    /// The rows shown: indices into `items`, filtered and in sort order.
    order: Vec<usize>,
    /// Indices into `items`.
    selected: HashSet<usize>,
    /// Cursor and Shift anchor are indices into `items` too, so sorting won't move them to other items.
    cursor: Option<usize>,
    anchor: Option<usize>,
    focus_walk: bool,
    /// A plain press on a row, while the button is held: the place in `order` it was on. Moving over other rows selects the run
    /// between (`rf_core::recycle_bin::sweep_selection`).
    sweep: Option<usize>,
    /// A plain press on a row that was already selected, while the button is held: that row and where the press was. Moving the
    /// pointer a few pixels drags the selection out of the bin (issue 1817); let go without that, the row alone is selected.
    drag_from: Option<(usize, Point<Pixels>)>,

    /// A selection box drawn from the list's empty space (issue 200), while the button is held.
    band: Option<Band>,
    band_scroll: Option<Task<()>>,
    /// A row took the press now being handled (the list under it does not start a box then).
    row_hit: bool,
    scroll: UniformListScrollHandle,
    preferences: Preferences,
    zoom_acc: f32,
    content_width: Pixels,
    content_height: Pixels,
    photo_aspects: RefCell<HashMap<usize, f32>>,
    photo_layout: Option<Rc<PhotoLayout>>,
    photos_dirty: Cell<bool>,
    column_row_height: Pixels,
    column_top_pad: Pixels,
    list_rows: usize,
    list_fit: Option<(Pixels, bool, f32)>,
    name_width: Option<f32>,
    location_width: f32,
    deleted_width: f32,
    size_width: f32,
    column_scroll: ScrollHandle,
    column_resize: Option<ResizeColumn>,
    /// The search box (made at the first draw: it needs the window).
    search: Option<Entity<InputState>>,
    _search_sub: Option<Subscription>,
    activity: Activity,
    incomplete: bool,
    sort_lock: Arc<futures::lock::Mutex<()>>,
    _task: Option<Task<()>>,
    /// Tells the reading of the bin that is still going to stop (a new `reload` replaces it).
    cancel: Option<Arc<AtomicBool>>,
    /// Counts the readings of the bin, so that what an older one sends is not taken for the newer one's.
    load_gen: u64,
    /// Rejects obsolete search results, including those waiting for the previous sort to finish.
    arrange_gen: Arc<AtomicU64>,
    /// The view takes the keyboard once so its list actions reach it before the outer folder view.
    focus: FocusHandle,
    took_focus: bool,
    /// What the last command did, under the title; `true` = it is a problem.
    status: Option<(String, bool)>,
    /// The bin's settings dialog, while it is open.
    settings: Option<Entity<BinSettingsDialog>>,
    _settings_sub: Option<Subscription>,
    _blur_sub: Option<Subscription>,
    /// The shared cache of the shell's own icons: a row asks it for the picture of the item's stored copy.
    images: Entity<ImageCache>,
    _images_sub: Subscription,
    /// Watches on the bin's folders while this page lives, so that a bin emptied or filled from anywhere (the Dock's menu, the desktop
    /// icon, Explorer, another program) shows here at once (issue 3193).
    _bin_watches: Vec<rf_win::watch::DirWatch>,
    _bin_task: Option<Task<()>>,
}

/// The rows to show: those matching `query` (full name or original location, case-insensitive), by
/// `col` (names break ties).
fn arrange(items: &Rows, query: &str, preferences: Preferences) -> Vec<usize> {
    let q = rf_core::entry::fold_case(query.trim());
    let names = (0..items.len()).map(|i| shown_name(&items[i], true)).collect::<Vec<_>>();
    let extensions = (preferences.sort_by == Col::Type).then(|| (0..items.len()).map(|i| item_extension(&items[i])).collect::<Vec<_>>());
    let mut v: Vec<usize> = (0..items.len())
        .filter(|&i| matches(&items[i], &q))
        .collect();
    v.sort_by(|&a, &b| {
        let (x, y) = (&items[a], &items[b]);
        if x.is_dir != y.is_dir {
            if preferences.dirs_first {
                return y.is_dir.cmp(&x.is_dir);
            }
            if preferences.files_first {
                return x.is_dir.cmp(&y.is_dir);
            }
        }
        let o = match preferences.sort_by {
            Col::Name => std::cmp::Ordering::Equal,
            Col::Location => rf_core::sort::natural_cmp(&x.original_location, &y.original_location),
            Col::Deleted => x.deleted_ms.cmp(&y.deleted_ms),
            Col::Size => x.size.cmp(&y.size),
            Col::Type => extensions.as_ref().map_or(std::cmp::Ordering::Equal, |exts| exts[a].cmp(&exts[b])),
        }
        .then_with(|| rf_core::sort::natural_cmp(&names[a], &names[b]));
        if preferences.sort_direction == SortDir::Desc { o.reverse() } else { o }
    });
    v
}

/// Resolve the current item against the displayed order, which can change while the cursor stays on that item.
fn navigation_target(order: &[usize], cursor: Option<usize>, delta: isize) -> Option<(usize, usize)> {
    let position = cursor.and_then(|item| order.iter().position(|&i| i == item));
    let next = next_linear_index(order.len(), position, delta)?;
    Some((next, order[next]))
}

fn navigation_selection(order: &[usize], selected: &HashSet<usize>, anchor: Option<usize>, cursor: Option<usize>, target: usize, delta: isize, extend: bool) -> (HashSet<usize>, Option<usize>) {
    let anchor = anchor.or(cursor).or_else(|| if delta < 0 { order.last().copied() } else { order.first().copied() });
    rf_core::recycle_bin::click_selection(order, selected, anchor, target, false, extend)
}

/// Whether the search box's text `q` (already folded and trimmed) lets the row of `it` through.
fn matches(it: &RecycleItem, q: &str) -> bool {
    q.is_empty() || rf_core::entry::fold_case(&shown_name(it, true)).contains(q) || rf_core::entry::fold_case(&it.original_location).contains(q)
}

/// How many items the reading of the bin hands to the page at a time.
const BATCH: usize = 1000;

#[derive(Default)]
struct Activity {
    loading: bool,
    busy: bool,
    arranging: bool,
}

impl Activity {
    fn begin_load(&mut self) {
        self.loading = true;
        self.arranging = false;
    }

    fn blocked(&self) -> bool {
        self.busy || self.arranging
    }
}

/// A search snapshot shares immutable batches with the list. Only the last batch can be short (issue 2113).
#[derive(Clone, Default)]
struct Rows {
    batches: Vec<Arc<[RecycleItem]>>,
    len: usize,
    total: u64,
}

impl Rows {
    fn push(&mut self, batch: Vec<RecycleItem>) {
        debug_assert!(self.len % BATCH == 0 && batch.len() <= BATCH);
        self.len += batch.len();
        self.total = batch.iter().fold(self.total, |sum, item| sum.saturating_add(item.size));
        self.batches.push(batch.into());
    }

    fn append_visible(&mut self, batch: Vec<RecycleItem>, query: &str, shown: &mut Vec<usize>) {
        let q = rf_core::entry::fold_case(query.trim());
        let from = self.len;
        self.push(batch);
        shown.extend((from..self.len).filter(|&i| matches(&self[i], &q)));
    }

    fn len(&self) -> usize { self.len }
    fn is_empty(&self) -> bool { self.len == 0 }

    fn get(&self, i: usize) -> Option<&RecycleItem> {
        self.batches.get(i / BATCH)?.get(i % BATCH)
    }
}

impl std::ops::Index<usize> for Rows {
    type Output = RecycleItem;
    fn index(&self, i: usize) -> &Self::Output {
        &self.batches[i / BATCH][i % BATCH]
    }
}

/// Batches appended since the snapshot already used this query. An older request may never publish its rows.
fn apply_order(current: u64, turn: u64, shown: &mut Vec<usize>, previous_len: usize, mut order: Vec<usize>) -> bool {
    if current != turn {
        return false;
    }
    order.extend_from_slice(&shown[previous_len..]);
    *shown = order;
    true
}

impl RecycleView {
    pub fn new(images: Entity<ImageCache>, cx: &mut Context<Self>) -> Self {
        // (an icon arrives later than the row: the page draws again when the cache has news)
        let _images_sub = cx.observe(&images, |_, _, cx| cx.notify());
        cx.observe_global::<Settings>(|this, cx| {
            let preferences = cx.global::<Settings>().recycle_view;
            if this.preferences == preferences {
                // Global display settings can change independently of the bin's layout.
                cx.notify();
            } else {
                this.apply_preferences(preferences, cx);
            }
        }).detach();
        let mut this = Self {
            items: Rows::default(),
            order: Vec::new(),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            focus_walk: false,
            sweep: None,
            drag_from: None,
            band: None,
            band_scroll: None,
            row_hit: false,
            scroll: UniformListScrollHandle::new(),
            preferences: cx.global::<Settings>().recycle_view,
            zoom_acc: 0.,
            content_width: px(0.),
            content_height: px(0.),
            photo_aspects: RefCell::default(),
            photo_layout: None,
            photos_dirty: Cell::new(true),
            column_row_height: list_row_height(),
            column_top_pad: LIST_PAD,
            list_rows: 1,
            list_fit: None,
            name_width: None,
            location_width: 260.,
            deleted_width: 130.,
            size_width: 90.,
            column_scroll: ScrollHandle::new(),
            column_resize: None,
            search: None,
            _search_sub: None,
            activity: Activity::default(),
            incomplete: false,
            sort_lock: Arc::new(futures::lock::Mutex::new(())),
            _task: None,
            cancel: None,
            load_gen: 0,
            arrange_gen: Arc::new(AtomicU64::new(0)),
            focus: cx.focus_handle(),
            took_focus: false,
            status: None,
            settings: None,
            _settings_sub: None,
            _blur_sub: None,
            images,
            _images_sub,
            _bin_watches: Vec::new(),
            _bin_task: None,
        };
        this.reload(cx);
        this.watch_bin(cx);
        this
    }

    pub(crate) fn list_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub(crate) fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.took_focus = true;
        self.search_box(window, cx).update(cx, |input, cx| input.focus(window, cx));
    }

    /// Reads the bin again whenever its folders change (issue 3193: after the Recycle Bin was emptied from the Dock or the desktop
    /// icon, the page that was already open kept listing the old items; only our own buttons and a tab switch read the bin again, and
    /// the bin sends no notice we listen to). The folders are those the Dock and the desktop icon watch (`existing_bin_dirs`); a drive
    /// whose bin folder does not exist yet has nothing to show.
    fn watch_bin(&mut self, cx: &mut Context<Self>) {
        let (tx, mut pokes) = futures::channel::mpsc::unbounded::<()>();
        self._bin_task = Some(cx.spawn(async move |this, cx| {
            // (looking at the drives is not for the interface thread)
            let dirs = cx.background_spawn(async { rf_win::desktop::binwatch::existing_bin_dirs() }).await;
            let watches: Vec<rf_win::watch::DirWatch> = dirs
                .iter()
                .filter_map(|dir| {
                    let poke = tx.clone();
                    rf_win::watch::watch_dir(dir, std::time::Duration::from_millis(400), move || {
                        let _ = poke.unbounded_send(());
                    })
                    .map_err(|e| log::warn!("recycle bin: {} not watched: {e}", dir.display()))
                    .ok()
                })
                .collect();
            drop(tx);
            if this.update(cx, |v, _| v._bin_watches = watches).is_err() {
                return;
            }
            while pokes.next().await.is_some() {
                // (a command of this page reads the bin again itself when it is done)
                if this.update(cx, |v, cx| if !v.activity.busy { v.reload(cx) }).is_err() {
                    return;
                }
            }
        }));
    }

    /// Reads the bin again, off the UI thread and a batch at a time (issue 2113): the rows of what has been read so far are shown while the
    /// rest is still coming (the shell's own listing of a bin of 125,000 items took half an hour, and nothing was drawn until it
    /// was over). The order the rows are shown in is made off the UI thread too, once the reading is over.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.cancel.take() {
            old.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.load_gen += 1;
        let reading = self.load_gen;
        // (an ordering still on its way is for rows that are gone now)
        self.arrange_gen.fetch_add(1, Ordering::Relaxed);
        self.activity.begin_load();
        self.incomplete = false;
        self.end_press(cx);
        self.invalidate_layout();
        self.photo_aspects.get_mut().clear();
        self.cursor = None;
        self.focus_walk = false;
        self.items = Rows::default();
        self.order.clear();
        self.selected.clear();
        self.reset_gesture();
        // Bound the queue when disk reads run ahead of painting. Closing the receiver releases a blocked send.
        let (mut tx, mut rx) = futures::channel::mpsc::channel(3);
        let work = cx.background_spawn(async move {
            rf_win::recycle::load_records(BATCH, &|| cancel.load(Ordering::Relaxed), &mut |batch| {
                if futures::executor::block_on(tx.send(batch)).is_err() {
                    cancel.store(true, Ordering::Relaxed);
                }
            })
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            while let Some(batch) = rx.next().await {
                if this.update(cx, |v, cx| {
                    if v.load_gen == reading {
                        v.push_batch(batch, cx);
                    }
                }).is_err() {
                    return;
                }
            }
            let result = work.await;
            let _ = this.update(cx, |v, cx| {
                if v.load_gen != reading {
                    return;
                }
                v.activity.loading = false;
                // A command may have started while the first rows were visible. Only its completion clears busy.
                let complete = match result {
                    Ok(report) => {
                        if report.skipped + report.errors > 0 {
                            log::warn!("recycle bin: {} invalid pairs, {} read errors", report.skipped, report.errors);
                        }
                        report.errors == 0
                    }
                    Err(e) => {
                        log::warn!("recycle bin: {e:#}");
                        false
                    }
                };
                if complete || !v.items.is_empty() {
                    crate::workspace::set_recycle_full(!v.items.is_empty(), cx);
                }
                v.incomplete = !complete;
                v.rearrange(false, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn reset_gesture(&mut self) {
        self.anchor = None;
        self.sweep = None;
        self.drag_from = None;
        self.band = None;
        self.band_scroll = None;
    }

    fn query(&self, cx: &App) -> String {
        self.search.as_ref().map(|s| s.read(cx).value().to_string()).unwrap_or_default()
    }

    fn push_batch(&mut self, batch: Vec<RecycleItem>, cx: &mut Context<Self>) {
        let query = self.query(cx);
        self.items.append_visible(batch, &query, &mut self.order);
        self.invalidate_layout();
        cx.notify();
    }

    fn display_status(&self) -> Option<(String, bool)> {
        self.status.clone().or_else(|| self.incomplete.then(|| (t!("Geri Dönüşüm Kutusu'nun tamamı okunamadı").to_string(), true)))
    }

    // Issue 2113: re-filter the existing rows even during loading. Do not act on an old selection
    // while the query is changing. A final pass sorts the whole list after the last batch.
    fn rearrange(&mut self, typing: bool, cx: &mut Context<Self>) {
        let turn = self.arrange_gen.fetch_add(1, Ordering::Relaxed) + 1;
        self.activity.arranging = true;
        self.end_press(cx);
        self.reset_gesture();
        if typing {
            self.order.clear();
            self.selected.clear();
            self.cursor = None;
            self.focus_walk = false;
            self.invalidate_layout();
        }
        let previous_len = self.order.len();
        let items = self.items.clone();
        let (query, preferences) = (self.query(cx), self.preferences);
        let newest = Arc::clone(&self.arrange_gen);
        let lock = Arc::clone(&self.sort_lock);
        cx.spawn(async move |this, cx| {
            if typing {
                cx.background_executor().timer(std::time::Duration::from_millis(150)).await;
            }
            if newest.load(Ordering::Relaxed) != turn {
                return;
            }
            let order = cx.background_spawn(async move {
                // At most one full sort per view. Waiting requests check their generation again.
                let _guard = lock.lock().await;
                (newest.load(Ordering::Relaxed) == turn).then(|| arrange(&items, &query, preferences))
            }).await;
            let Some(order) = order else { return };
            let _ = this.update(cx, |v, cx| {
                if apply_order(v.arrange_gen.load(Ordering::Relaxed), turn, &mut v.order, previous_len, order) {
                    v.activity.arranging = false;
                    v.reset_gesture();
                    v.invalidate_layout();
                    v.retain_visible_selection();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The search box over the list, made at the first ask (it needs the window): by the page, or by the command bar over it, which is
    /// drawn before the page.
    pub(crate) fn search_box(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        match &self.search {
            Some(s) => s.clone(),
            None => {
                let s = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Kutuda ara")));
                self._search_sub = Some(cx.subscribe(&s, |this, _, ev: &InputEvent, cx| {
                    if let InputEvent::Change = ev {
                        this.rearrange(true, cx);
                        cx.notify();
                    }
                }));
                self.search = Some(s.clone());
                s
            }
        }
    }

    /// What the command bar over the page shows: while that bar is up the page keeps no header of its own (the bar carries the page's
    /// commands, its search box, its count and the last command's answer).
    pub(crate) fn bar(&self) -> BinBar {
        BinBar {
            has_sel: !self.selected.is_empty(),
            busy: self.activity.blocked(),
            loading: self.activity.loading,
            empty: self.items.is_empty(),
            count: self.items.len(),
            shown: self.order.len(),
            total: self.items.total,
            status: self.display_status(),
        }
    }

    fn invalidate_layout(&mut self) {
        self.photo_layout = None;
        self.list_fit = None;
    }

    fn retain_visible_selection(&mut self) {
        // Items filtered away do not take part in the next command or Shift range.
        let shown: HashSet<usize> = self.order.iter().copied().collect();
        self.selected.retain(|i| shown.contains(i));
        self.cursor = self.cursor.filter(|i| shown.contains(i));
        self.anchor = self.anchor.filter(|i| shown.contains(i));
        self.focus_walk &= self.cursor.is_some();
    }

    /// A column header flips the current direction, or starts the new column at its usual direction.
    fn sort_by_header(&mut self, col: Col, cx: &mut Context<Self>) {
        let direction = if self.preferences.sort_by == col { self.preferences.sort_direction.flip() } else { col.initial_direction() };
        self.change_preferences(Preferences { sort_by: col, sort_direction: direction, ..self.preferences }, cx);
    }

    pub(crate) fn set_folder_layout(&mut self, mode: ViewMode, style: GridStyle, cx: &mut Context<Self>) {
        let layout = Layout::from_folder_layout(mode, style);
        self.change_preferences(Preferences { layout, ..self.preferences }, cx);
    }

    pub(crate) fn set_layout_size(&mut self, size: u8, cx: &mut Context<Self>) {
        let mut preferences = self.preferences;
        preferences.set_layout_size(size);
        self.change_preferences(preferences, cx);
    }

    pub(crate) fn zoom(&mut self, delta: i32, cx: &mut Context<Self>) {
        let mut preferences = self.preferences;
        preferences.zoom(delta);
        self.change_preferences(preferences, cx);
    }

    fn ctrl_wheel(&mut self, ev: &ScrollEvent, cx: &mut Context<Self>) {
        const STEP: f32 = 40.;
        self.zoom_acc += match ev.delta {
            ScrollDelta::Lines(p) => {
                let (distance, per_notch) = if p.y != 0. {
                    (p.y, rf_win::appvolume::wheel_lines())
                } else {
                    // Shift can send the wheel sideways, with a different system setting for its travel.
                    use windows::Win32::UI::WindowsAndMessaging::{SPI_GETWHEELSCROLLCHARS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW};
                    let mut chars = 3u32;
                    // SAFETY: this parameter writes one u32 to the supplied pointer.
                    let _ = unsafe { SystemParametersInfoW(SPI_GETWHEELSCROLLCHARS, 0, Some(&mut chars as *mut u32 as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
                    (p.x, chars)
                };
                rf_win::appvolume::notches_of_lines(distance, per_notch) * STEP
            }
            ScrollDelta::Pixels(p) => f32::from(if p.y != px(0.) { p.y } else { p.x }),
        };
        let steps = (self.zoom_acc / STEP) as i32;
        self.zoom_acc -= steps as f32 * STEP;
        let action = match (cx.global::<Settings>().ctrl_wheel_layouts, ev.modifiers.shift) {
            (true, false) => WheelAction::Layout,
            (true, true) => WheelAction::Size,
            (false, _) => WheelAction::Zoom,
        };
        let mut preferences = self.preferences;
        preferences.wheel(action, steps);
        self.change_preferences(preferences, cx);
    }

    pub(crate) fn sort_fixed(&mut self, key: rf_core::SortKey, direction: SortDir, cx: &mut Context<Self>) {
        let sort_by = match key {
            rf_core::SortKey::Name => Col::Name,
            rf_core::SortKey::Size => Col::Size,
            rf_core::SortKey::Type => Col::Type,
            _ => return,
        };
        self.change_preferences(Preferences { sort_by, sort_direction: direction, ..self.preferences }, cx);
    }

    fn change_preferences(&mut self, preferences: Preferences, cx: &mut Context<Self>) {
        if self.preferences == preferences {
            return;
        }
        self.apply_preferences(preferences, cx);
        crate::settings::update_live(cx, |s| s.recycle_view = preferences);
    }

    fn apply_preferences(&mut self, preferences: Preferences, cx: &mut Context<Self>) {
        let before = self.preferences;
        if before == preferences {
            return;
        }
        self.end_press(cx);
        self.preferences = preferences;
        if preferences.grid_size != before.grid_size {
            self.photos_dirty.set(true);
        }
        if preferences.layout != before.layout {
            self.photo_layout = None;
            self.column_resize = None;
            self.column_scroll.set_offset(point(px(0.), px(0.)));
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        if preferences.sort_by != before.sort_by || preferences.sort_direction != before.sort_direction
            || preferences.dirs_first != before.dirs_first || preferences.files_first != before.files_first
        {
            self.rearrange(false, cx);
        }
        cx.notify();
    }

    pub(crate) fn view_items(&self, cx: &mut Context<Self>) -> Vec<Item> {
        let me = cx.entity().downgrade();
        [
            (Layout::Details, t!("Ayrıntılar"), L::List),
            (Layout::List, t!("Liste"), L::TextAlignJustify),
            (Layout::Cards, t!("Kartlar"), L::LayoutList),
            (Layout::Grid, t!("Izgara"), L::LayoutGrid),
            (Layout::Photos, t!("Fotoğraflar"), L::Images),
            (Layout::Columns, t!("Sütunlar"), L::Columns3),
        ].into_iter().map(|(layout, label, icon)| {
            let me = me.clone();
            Item::action(label, MenuIcon::Lucide(icon), move |_, cx| {
                let _ = me.update(cx, |v, cx| v.change_preferences(Preferences { layout, ..v.preferences }, cx));
            }).checked(self.preferences.layout == layout)
        }).collect()
    }

    pub(crate) fn sort_items(&self, cx: &mut Context<Self>) -> Vec<Item> {
        let me = cx.entity().downgrade();
        let mut items: Vec<_> = [Col::Name, Col::Type, Col::Location, Col::Deleted, Col::Size].into_iter().map(|col| {
            let me = me.clone();
            Item::action(col.label(), MenuIcon::None, move |_, cx| {
                let _ = me.update(cx, |v, cx| v.change_preferences(Preferences { sort_by: col, ..v.preferences }, cx));
            }).checked(self.preferences.sort_by == col)
        }).collect();
        items.extend(crate::ctx_menu::sort_direction_items(self.preferences.sort_direction, move |dir, _, cx| {
            let _ = me.update(cx, |v, cx| v.change_preferences(Preferences { sort_direction: dir, ..v.preferences }, cx));
        }));
        items
    }

    pub(crate) fn order_items(&self, cx: &mut Context<Self>) -> [Item; 3] {
        let me = cx.entity().downgrade();
        crate::ctx_menu::order_items(self.preferences.dirs_first, self.preferences.files_first, move |dirs_first, files_first, cx| {
            let _ = me.update(cx, |v, cx| v.change_preferences(Preferences { dirs_first, files_first, ..v.preferences }, cx));
        })
    }

    fn show_menu(&self, items: Vec<Item>, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_none() {
            fluent_menu::show(Menu { quick: Vec::new(), items }, position, window, cx);
        }
    }

    fn run(&mut self, cx: &mut Context<Self>, f: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
        self.activity.busy = true;
        let work = cx.background_spawn(async move {
            rf_win::shell::ensure_com();
            f()
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |v, cx| {
                if let Err(e) = result {
                    log::warn!("recycle: {e:#}");
                    v.status = Some((e.to_string(), true));
                }
                v.activity.busy = false;
                v.reload(cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn restore_selected(&mut self, cx: &mut Context<Self>) {
        if self.activity.blocked() {
            return;
        }
        // (only rows that are shown: the same rule as the deletion's)
        let items: Vec<RecycleItem> = rf_core::recycle_bin::command_targets(&self.order, &self.selected).into_iter().filter_map(|i| self.items.get(i).cloned()).collect();
        if !items.is_empty() {
            self.status = None;
            self.run(cx, move || rf_win::recycle::restore(&items));
        }
    }

    /// Ctrl+X: the selected items go to the clipboard to be pasted into another folder (`rf_win::recycle::cut`).
    /// Drags the selected rows out of the bin, as File Explorer does (issue 1817): let go over a folder (ours or Explorer's), they are
    /// restored there under their own names. The bin is read again when the drag is over, and once more a moment later (a drop on one
    /// of our windows restores on the shell's thread after the drag has ended).
    fn drag_rows_out(&mut self, cx: &mut Context<Self>) {
        if self.activity.blocked() {
            return;
        }
        let keys: Vec<String> = rf_core::recycle_bin::command_targets(&self.order, &self.selected)
            .into_iter()
            .filter_map(|i| self.items.get(i))
            .map(|it| it.parsing_path.clone())
            .collect();
        if keys.is_empty() {
            return;
        }
        let ui_thread = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        unsafe {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
        }
        self.activity.busy = true;
        cx.notify();
        rf_win::dnd::drag_asked();
        let (tx, rx) = futures::channel::oneshot::channel::<()>();
        rf_win::sta::run_drag(move |owner| {
            if let Err(e) = rf_win::recycle::drag_out(owner, ui_thread, &keys) {
                log::warn!("recycle bin: drag: {e:#}");
            }
            let _ = tx.send(());
        });
        cx.spawn(async move |this, cx| {
            let completed = rx.await.is_ok();
            let Ok(reading) = this.update(cx, |v, cx| {
                v.activity.busy = false;
                v.reload(cx);
                v.load_gen
            }) else { return };
            if completed {
                cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
                let _ = this.update(cx, |v, cx| {
                    if v.load_gen == reading && !v.activity.busy {
                        v.reload(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Ctrl+X: the selected items go to the clipboard to be pasted into another folder (`rf_win::recycle::cut`).
    fn cut_selected(&mut self, cx: &mut Context<Self>) {
        if self.activity.blocked() {
            return;
        }
        let items: Vec<RecycleItem> = rf_core::recycle_bin::command_targets(&self.order, &self.selected).into_iter().filter_map(|i| self.items.get(i).cloned()).collect();
        if items.is_empty() {
            return;
        }
        self.status = None;
        self.activity.busy = true;
        let (tx, rx) = futures::channel::oneshot::channel();
        rf_win::sta::run(move |_| {
            let _ = tx.send(rf_win::recycle::cut(&items));
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |v, cx| {
                v.activity.busy = false;
                if let Ok(Err(e)) = result {
                    v.status = Some((e.to_string(), true));
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    /// Asks with our own dialog (issue 870: Windows' own question and progress window froze, empty, over the glass), then empties.
    pub(crate) fn empty_bin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.items.is_empty() || self.activity.blocked() {
            return;
        }
        let me = cx.entity().downgrade();
        confirm_empty(window, cx, move |cx| {
            let _ = me.update(cx, |v, cx| {
                if v.activity.blocked() {
                    return;
                }
                v.status = None;
                // (asked already: no Windows dialog, no progress window; `run` is off the interface thread)
                v.run(cx, || rf_win::recycle::empty(false));
            });
        });
    }

    /// Delete, Shift+Delete and Ctrl+D reach the page also while the search box has the keyboard (the box does not take the
    /// two last ones); typing there is not a command on the rows, so it is ignored then.
    fn delete_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // (the action is handled here either way, so that it does not travel on to the folder list behind the page)
        cx.stop_propagation();
        if self.search_focused(window, cx) {
            return;
        }
        self.delete_selected(window, cx);
    }

    fn search_focused(&self, window: &Window, cx: &App) -> bool {
        self.search.as_ref().is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window))
    }

    fn list_action(&self, window: &Window, cx: &mut Context<Self>) -> bool {
        // Even when the input passes a binding through, it must not reach the outer folder's list.
        cx.stop_propagation();
        !self.search_focused(window, cx) && self.settings.is_none()
    }

    pub(crate) fn select_all_items(&mut self, cx: &mut Context<Self>) {
        if self.activity.blocked() { return; }
        self.selected = self.order.iter().copied().collect();
        self.focus_walk = false;
        cx.notify();
    }

    pub(crate) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selected.clear();
        self.focus_walk = false;
        cx.notify();
    }

    pub(crate) fn invert_selection(&mut self, cx: &mut Context<Self>) {
        if self.activity.blocked() { return; }
        self.selected = rf_core::recycle_bin::inverted(&self.order, &self.selected);
        self.focus_walk = false;
        cx.notify();
    }

    fn column_first(&self, cx: &Context<Self>) -> bool {
        self.preferences.layout == Layout::List && cx.global::<Settings>().list_columns_first
    }

    fn display_order(&self) -> &[usize] {
        self.photo_layout.as_ref().map_or(self.order.as_slice(), |layout| layout.order.as_slice())
    }

    fn navigation_delta(&self, key: &str, cols: usize, column_first: bool) -> Option<isize> {
        if matches!(key, "up" | "down")
            && let Some(layout) = &self.photo_layout
            && let Some(pos) = self.cursor.and_then(|i| self.order.iter().position(|&id| id == i))
        {
            let geometry = &layout.geometry;
            let next = geometry.vertical(pos, key == "down");
            return (pos != next).then(|| geometry.pos_of[next] as isize - geometry.pos_of[pos] as isize);
        }
        let rows = self.list_rows.max(1);
        Some(match key {
            "up" => if column_first { -1 } else { -(cols as isize) },
            "down" => if column_first { 1 } else { cols as isize },
            "left" if !matches!(self.preferences.layout, Layout::Details | Layout::Columns) => if column_first { -(rows as isize) } else { -1 },
            "right" if !matches!(self.preferences.layout, Layout::Details | Layout::Columns) => if column_first { rows as isize } else { 1 },
            "home" => isize::MIN / 2,
            "end" => isize::MAX / 2,
            "pageup" => -PAGE_STEP,
            "pagedown" => PAGE_STEP,
            _ => return None,
        })
    }

    fn move_cursor(&mut self, delta: isize, cols: usize, extend: bool, focus_only: bool, column_first: bool, cx: &mut Context<Self>) {
        if let Some((pos, item)) = navigation_target(self.display_order(), self.cursor, delta) {
            if !focus_only {
                (self.selected, self.anchor) = navigation_selection(self.display_order(), &self.selected, self.anchor, self.cursor, item, delta, extend);
            }
            self.cursor = Some(item);
            self.focus_walk = focus_only;
            self.reveal_item(pos, cols, column_first);
            cx.notify();
        }
    }

    fn navigate_action(&mut self, key: &str, extend: bool, window: &Window, cx: &mut Context<Self>) {
        if self.list_action(window, cx) {
            let cols = self.layout_cells().0;
            if let Some(delta) = self.navigation_delta(key, cols, self.column_first(cx)) {
                self.move_cursor(delta, cols, extend, false, self.column_first(cx), cx);
            }
        }
    }

    fn on_list_key(&mut self, ev: &KeyDownEvent, window: &Window, cx: &mut Context<Self>) {
        let m = &ev.keystroke.modifiers;
        if m.alt || m.platform {
            return;
        }
        let key = ev.keystroke.key.as_str();
        if m.control {
            let cols = self.layout_cells().0;
            if let Some(delta) = self.navigation_delta(key, cols, self.column_first(cx)) && self.list_action(window, cx) {
                self.move_cursor(delta, cols, false, true, self.column_first(cx), cx);
            }
        } else if key == "space" && !m.shift && !self.search_focused(window, cx) {
            cx.stop_propagation();
            if !ev.is_held && self.settings.is_none() {
                self.look_selected(cx);
            }
        }
    }

    /// "Kalıcı olarak sil": asks (our dialog: how many items, that it cannot be undone), then deletes exactly the selected, shown items.
    pub fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.activity.blocked() || self.settings.is_some() {
            return;
        }
        let rows = rf_core::recycle_bin::command_targets(&self.order, &self.selected);
        if rows.is_empty() {
            return;
        }
        let facts = rf_core::recycle_bin::delete_facts(rows.iter().map(|&i| (self.items[i].is_dir, self.items[i].size)));
        let name = (rows.len() == 1).then(|| self.items[rows[0]].name.clone());
        let keys: Vec<String> = rows.iter().map(|&i| self.items[i].parsing_path.clone()).collect();
        let reading = self.load_gen;
        let query = self.query(cx);
        let me = cx.entity().downgrade();
        crate::prompt::show(
            recycle_text::delete_title(),
            Some(recycle_text::delete_message(facts, name.as_deref())),
            None,
            vec![
                crate::prompt::Button::new(t!("Kalıcı olarak sil"), crate::prompt::Kind::Danger, move |_, _, cx| {
                    // Sorting the last batch may have completed while the prompt was open. The same
                    // query and listing still identify the confirmed paths, even in a different order.
                    me.update(cx, |v, cx| {
                        if v.activity.busy || v.load_gen != reading || v.query(cx) != query {
                            return Err(t!("Liste değişti. Öğeleri yeniden seçin.").to_string());
                        }
                        v.delete_now(keys.clone(), cx);
                        Ok(())
                    }).unwrap_or(Ok(()))
                }),
                crate::prompt::Button::cancel(),
            ],
            window,
            cx,
        );
    }

    /// The deletion itself, off the UI thread; the list is read again and the status line says what happened (counted from the
    /// bin's listing before and after, not from the shell's answer alone).
    fn delete_now(&mut self, keys: Vec<String>, cx: &mut Context<Self>) {
        self.activity.busy = true;
        self.status = None;
        let work = cx.background_spawn(async move { rf_core::recycle_bin::delete_through(&rf_win::recycle::ShellBin::new(&keys), &keys) });
        cx.spawn(async move |this, cx| {
            let report = work.await;
            if report.error.is_some() || report.collateral > 0 {
                log::warn!("recycle delete: requested {}, deleted {}, left {}, collateral {}, error {:?}", report.requested, report.deleted, report.left, report.collateral, report.error);
            }
            let _ = this.update(cx, |v, cx| {
                v.activity.busy = false;
                v.status = Some(recycle_text::delete_status(&report));
                v.reload(cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            return;
        }
        let store: Store = std::sync::Arc::new(rf_win::recycle_settings::SystemBinSettings);
        let dlg = cx.new(|cx| BinSettingsDialog::new(store, window, cx));
        self._settings_sub = Some(cx.subscribe_in(&dlg, window, |this, _, ev: &BinDialogEvent, window, cx| {
            let BinDialogEvent::Closed(saved) = ev;
            this.settings = None;
            this.status = match saved {
                Some(rf_core::recycle_bin::SaveOutcome::Saved { .. }) => Some((t!("Geri Dönüşüm Kutusu ayarları kaydedildi").to_string(), false)),
                Some(rf_core::recycle_bin::SaveOutcome::Unchanged) => Some((t!("Ayarlarda değişiklik yok").to_string(), false)),
                None => this.status.take(),
            };
            window.focus(&this.focus, cx);
            cx.notify();
        }));
        self.settings = Some(dlg);
        cx.notify();
    }

    /// On a row, act on the selection. On the background, also offer commands for the list.
    fn context_menu(&mut self, background: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            return;
        }
        let has_sel = !rf_core::recycle_bin::command_targets(&self.order, &self.selected).is_empty() && !self.activity.blocked();
        let me = cx.entity().downgrade();
        let mut items = Vec::new();
        {
            let me = me.clone();
            items.push(
                Item::action(t!("Geri yükle"), MenuIcon::Lucide(L::Undo2), move |_, cx| {
                    let _ = me.update(cx, |v, cx| v.restore_selected(cx));
                })
                .enabled(has_sel),
            );
        }
        {
            let me = me.clone();
            items.push(
                Item::action(t!("Kes"), MenuIcon::Lucide(L::Scissors), move |_, cx| {
                    let _ = me.update(cx, |v, cx| v.cut_selected(cx));
                })
                .hint("Ctrl+X")
                .enabled(has_sel),
            );
        }
        {
            let me = me.clone();
            items.push(
                Item::action(t!("Kalıcı olarak sil"), MenuIcon::Lucide(L::TrashOff), move |window, cx| {
                    let _ = me.update(cx, |v, cx| v.delete_selected(window, cx));
                })
                .hint("Shift+Del")
                .enabled(has_sel),
            );
        }
        if background {
            items.push(Item::Separator);
            items.push(Item::sub(t!("Sayfa düzeni"), MenuIcon::Lucide(L::LayoutGrid), self.view_items(cx)));
            let mut sort = self.sort_items(cx);
            sort.push(Item::Separator);
            sort.extend(self.order_items(cx));
            items.push(Item::sub(t!("Sırala"), MenuIcon::Lucide(L::ArrowUpDown), sort));
            items.push(Item::action(t!("Yenile"), MenuIcon::Lucide(L::RotateCw), {
                let me = me.clone();
                move |_, cx| { let _ = me.update(cx, |v, cx| v.reload(cx)); }
            }).hint(crate::keymap_editor::menu_keys("Ctrl+R", cx)).enabled(!self.activity.busy));
            items.push(Item::Separator);
            items.push(Item::action(t!("Tümünü seç"), MenuIcon::Lucide(L::SquareCheck), {
                let me = me.clone();
                move |_, cx| { let _ = me.update(cx, |v, cx| v.select_all_items(cx)); }
            }).hint(crate::keymap_editor::menu_keys("Ctrl+A", cx)).enabled(!self.order.is_empty()));
            items.push(Item::action(t!("Hiçbirini seçme"), MenuIcon::Lucide(L::Square), {
                let me = me.clone();
                move |_, cx| { let _ = me.update(cx, |v, cx| v.clear_selection(cx)); }
            }).enabled(!self.selected.is_empty()));
            items.push(Item::action(t!("Seçimi tersine çevir"), MenuIcon::Lucide(L::ArrowLeftRight), {
                let me = me.clone();
                move |_, cx| { let _ = me.update(cx, |v, cx| v.invert_selection(cx)); }
            }).enabled(!self.order.is_empty()));
        }
        items.push(Item::Separator);
        items.push(Item::action(t!("Geri Dönüşüm Kutusu ayarları…"), MenuIcon::Lucide(L::Settings), move |window, cx| {
            let _ = me.update(cx, |v, cx| v.open_settings(window, cx));
        }));
        self.show_menu(items, window.mouse_position(), window, cx);
    }
}

fn button(id: &'static str, icon: L, label: &'static str, enabled: bool, p: &Palette) -> Stateful<Div> {
    h_flex()
        .id(id)
        .h(px(30.))
        .px_3()
        .gap_2()
        .items_center()
        .flex_shrink_0()
        .whitespace_nowrap()
        .rounded(theme::RADIUS_SM)
        .text_sm()
        .bg(p.hover)
        .when(enabled, |d| d.hover(|s| s.bg(p.pressed)).cursor_pointer())
        .when(!enabled, |d| d.opacity(0.5))
        .child(Icon::new(icon).size(px(14.)))
        .child(label)
}

/// The stored copy keeps the extension even if the shell hid it from the original name.
fn shown_name(it: &RecycleItem, show_ext: bool) -> std::borrow::Cow<'_, str> {
    let name = it.name.as_str();
    if it.is_dir || name.is_empty() {
        return name.into();
    }
    if let Some(ext) = std::path::Path::new(&it.parsing_path).extension().and_then(|ext| ext.to_str()).filter(|ext| !ext.is_empty()) {
        let has_ext = name.rsplit_once('.').is_some_and(|(_, suffix)| {
            suffix.eq_ignore_ascii_case(ext)
                || ((!suffix.is_ascii() || !ext.is_ascii()) && suffix.to_lowercase() == ext.to_lowercase())
        });
        if !has_ext {
            return if show_ext { format!("{name}.{ext}").into() } else { name.into() };
        }
    }
    if show_ext {
        return name.into();
    }
    let entry = rf_core::Entry::new(name, rf_core::EntryKind::File, 0, 0, 0, 0);
    name[..entry.stem_len()].into()
}

/// The preview cache joins the parent and entry name, so both must refer to the stored copy.
fn stored_preview_target(it: &RecycleItem) -> Option<(std::path::PathBuf, rf_core::Entry)> {
    let path = std::path::PathBuf::from(&it.parsing_path);
    if !path.is_absolute() {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let kind = if it.is_dir { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
    let entry = rf_core::Entry::new(name, kind, it.size, 0, 0, 0);
    Some((path, entry))
}

/// Windows can hide the extension in the display name. The stored path keeps the file's real type.
fn item_extension(it: &RecycleItem) -> String {
    if it.is_dir {
        return String::new();
    }
    std::path::Path::new(&it.parsing_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .or_else(|| std::path::Path::new(&it.name).extension().and_then(|ext| ext.to_str()))
        .unwrap_or_default()
        .to_lowercase()
}

fn row_category(it: &RecycleItem) -> crate::icons::Category {
    if it.is_dir {
        crate::icons::Category::Folder
    } else {
        crate::icons::category_for_ext(&item_extension(it))
    }
}

fn row_icon(it: &RecycleItem) -> L {
    crate::icons::icon_for(row_category(it))
}

/// The shell's own icon for an item, asked of the shared cache for the item's stored copy in the bin (`$R...`, which keeps the
/// extension, so a zip gets the zip icon). `None` while it is being made, or when the item has no stored path.
fn bin_icon(images: &Entity<ImageCache>, it: &RecycleItem, size: u32, cx: &mut Context<RecycleView>) -> Option<std::sync::Arc<RenderImage>> {
    let path = std::path::Path::new(&it.parsing_path);
    let (dir, name) = (path.parent()?, path.file_name()?.to_str()?);
    let kind = if it.is_dir { rf_core::EntryKind::Dir } else { rf_core::EntryKind::File };
    let entry = rf_core::Entry::new(name, kind, 0, 0, 0, 0);
    images.update(cx, |c, cx| c.icon_sized(dir, &entry, size, cx))
}

/// The side of a row's picture or icon slot: a little larger than an icon, so that a deleted photo's thumbnail can be told (discussion
/// 1249: "a small thumbnail so they can see how the graphic looks before restoring"), and the same for every row, so the names line up.
const ROW_PICTURE: f32 = 24.;

/// As in a normal folder, eligible files use the shared cache. The key is the stored copy.
fn thumbnail_entry<'a>(it: &'a RecycleItem, layout: Layout, settings: &Settings) -> Option<(&'a std::path::Path, rf_core::Entry)> {
    if it.is_dir || !settings.show_thumbnails || (layout == Layout::List && !settings.list_thumbnails) || layout == Layout::Columns {
        return None;
    }
    let path = std::path::Path::new(&it.parsing_path);
    let (dir, name) = (path.parent()?, path.file_name()?.to_str()?);
    let entry = rf_core::Entry::new(name, rf_core::EntryKind::File, 0, 0, 0, 0);
    crate::icons::has_thumbnail(&entry).then_some((dir, entry))
}

fn bin_thumb(images: &Entity<ImageCache>, it: &RecycleItem, layout: Layout, size: Pixels, scale: f32, grid_step: Option<u32>, cx: &mut Context<RecycleView>) -> Option<std::sync::Arc<RenderImage>> {
    let (dir, entry) = thumbnail_entry(it, layout, cx.global::<Settings>())?;
    let box_px = (f32::from(size) * scale).ceil().max(1.) as u32;
    images.update(cx, |c, cx| {
        if let Some(step) = grid_step {
            c.thumbnail_fit(dir, &entry, step.max(box_px), box_px, cx)
        } else {
            c.thumbnail(dir, &entry, box_px.max(32), cx)
        }
    })
}

/// The picture of a deleted picture or video, under the pointer on its row (discussion 1235: a name alone does not tell which photo it
/// was). Made from the item's stored copy in the bin (`$R...`) by the shared cache; the tip draws again when the picture arrives.
struct BinPictureTip {
    images: Entity<ImageCache>,
    dir: std::path::PathBuf,
    entry: rf_core::Entry,
    name: SharedString,
}

/// The picture's longest side in the tip.
const TIP_PICTURE: u32 = 192;

impl Render for BinPictureTip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let (dir, entry) = (self.dir.clone(), self.entry.clone());
        let picture = self.images.update(cx, |c, cx| c.thumbnail(&dir, &entry, TIP_PICTURE, cx));
        v_flex()
            .p_2()
            .gap_1()
            .max_w(px(TIP_PICTURE as f32 + 16.))
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(p.border)
            // (solid: the rows showed through the window's see-through fill)
            .bg({
                let mut fill = theme::popup_fill(&p).unwrap_or(p.content_bg);
                fill.a = 1.0;
                fill
            })
            .text_xs()
            .text_color(p.text_secondary)
            .child(match picture {
                Some(im) => img(im).max_w(px(TIP_PICTURE as f32)).max_h(px(TIP_PICTURE as f32)).object_fit(ObjectFit::Contain).into_any_element(),
                None => div().size(px(TIP_PICTURE as f32 / 2.)).into_any_element(),
            })
            .child(div().overflow_hidden().text_ellipsis().whitespace_nowrap().child(self.name.clone()))
    }
}

/// The tip for a row, when its item is a picture or a video with a stored copy and thumbnails are on.
fn picture_tip(images: &Entity<ImageCache>, it: &RecycleItem, label: SharedString, cx: &App) -> Option<impl Fn(&mut Window, &mut App) -> AnyView + 'static> {
    use crate::icons::Category;
    if it.is_dir || !matches!(row_category(it), Category::Image | Category::Video) || !cx.global::<crate::settings::Settings>().show_thumbnails {
        return None;
    }
    let path = std::path::PathBuf::from(&it.parsing_path);
    let (dir, name) = (path.parent()?.to_path_buf(), path.file_name()?.to_str()?.to_string());
    let entry = rf_core::Entry::new(&name, rf_core::EntryKind::File, 0, 0, 0, 0);
    let images = images.clone();
    Some(move |_: &mut Window, cx: &mut App| -> AnyView {
        let (images, dir, entry, name) = (images.clone(), dir.clone(), entry.clone(), label.clone());
        cx.new(|cx| {
            cx.observe(&images, |_, _, cx| cx.notify()).detach();
            BinPictureTip { images, dir, entry, name }
        })
        .into()
    })
}

impl RecycleView {
    /// The selection box of item `i` (issue 3096): ticked while it is selected and shown while the pointer is over its row.
    /// A press on it adds the item to the selection or takes it out. The bin has its own list so it never drew this box.
    fn selection_check(&self, i: usize, selected: bool, p: &Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id(("rb-chk", i))
            .size(px(16.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .border_1()
            .when(selected, |d| d.bg(p.accent).border_color(p.accent))
            .when(!selected, |d| d.bg(p.card_bg).border_color(p.text_tertiary).invisible().group_hover("rbrow", |s| s.visible()))
            .when(selected, |d| d.child(Icon::new(L::Check).size(px(11.)).text_color(p.accent_text)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.row_hit = true;
                    if !this.selected.remove(&i) {
                        this.selected.insert(i);
                    }
                    this.anchor = Some(i);
                    this.drag_from = None;
                    this.sweep = None;
                    cx.notify();
                }),
            )
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }

    fn close_look() -> bool {
        use std::sync::atomic::Ordering;
        if !crate::folder_view::QUICK_LOOK_OPEN.swap(false, Ordering::Relaxed) {
            return false;
        }
        crate::look::ipc::send(crate::look::ipc::Msg::Close, false);
        true
    }

    /// Follow the selected cursor, or the sole selected row when the cursor is elsewhere.
    pub(crate) fn preview_target(&self) -> Option<(std::path::PathBuf, rf_core::Entry)> {
        let index = self.cursor.filter(|i| self.selected.contains(i)).or_else(|| {
            self.selected.iter().copied().next().filter(|_| self.selected.len() == 1)
        })?;
        stored_preview_target(self.items.get(index)?)
    }

    /// Space toggles DirectLook for the stored copy (`$R...`) of the single selected file.
    fn look_selected(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::Ordering;
        if !cx.global::<crate::settings::Settings>().directlook_enabled || Self::close_look() {
            return;
        }
        let mut sel = self.selected.iter().copied();
        let (Some(i), None) = (sel.next(), sel.next()) else { return };
        let Some(it) = self.items.get(i).filter(|it| !it.is_dir && !it.parsing_path.is_empty()) else { return };
        crate::archive_view::look_send(std::path::PathBuf::from(&it.parsing_path), it.size, false);
        crate::folder_view::QUICK_LOOK_OPEN.store(true, Ordering::Relaxed);
    }

    fn measure_list_fit(&mut self, window: &Window, show_ext: bool) {
        if self.preferences.layout != Layout::List || (self.preferences.list_size as usize) < LIST_WIDTHS.len() {
            return;
        }
        let font = px(f32::from(window.rem_size()) * 0.875);
        if self.list_fit.is_some_and(|(size, measured_ext, _)| size == font && measured_ext == show_ext) {
            return;
        }
        let width = if self.order.len() > LIST_MEASURE_MOST {
            LIST_COL_MAX
        } else {
            let style = window.text_style();
            let longest = self.order.iter().map(|&i| {
                let name = shown_name(&self.items[i], show_ext);
                f32::from(window.text_system().layout_line(name.as_ref(), font, &[style.to_run(name.len())], None).width)
            }).fold(0., f32::max);
            // Icon, padding and gap of the List cells, which use rem units for spacing.
            (longest + 20. + f32::from(window.rem_size()) * 1.5).max(LIST_COL_MIN)
        };
        self.list_fit = Some((font, show_ext, width));
    }

    fn layout_cells(&self) -> (usize, Pixels) {
        let preferred = match self.preferences.layout {
            Layout::Details | Layout::Photos => return (1, px(0.)),
            Layout::Columns => return (1, COL_W.min((self.content_width - LIST_PAD * 2.).max(px(1.)))),
            Layout::List => LIST_WIDTHS.get(self.preferences.list_size as usize).copied()
                .unwrap_or_else(|| self.list_fit.map_or(LIST_COL_MIN, |(_, _, width)| width)),
            Layout::Cards => 228.,
            Layout::Grid => {
                let (width, _, _) = self.preferences.grid_geometry();
                width
            }
        };
        let available = (self.content_width - LIST_PAD * 2.).max(px(1.));
        let width = px(preferred).min(available);
        let cols = ((available / width).floor() as usize).max(1);
        (cols, width)
    }

    fn prepare_photos(&mut self) {
        if self.preferences.layout != Layout::Photos || (!self.photos_dirty.replace(false) && self.photo_layout.is_some()) {
            return;
        }
        let width = f32::from((self.content_width - LIST_PAD * 2.).max(px(1.))).floor();
        let target = photos::target_height(self.preferences.grid_geometry().0);
        self.photo_layout = Some(Rc::new(PhotoLayout::new(&self.items, &self.order, self.photo_aspects.get_mut(), width, target)));
    }

    fn render_photo_units(&self, geometry: &photos::Layout, range: std::ops::Range<usize>, scale: f32, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let unit = px(photos::UNIT);
        let mut drawn = None;
        range.map(|u| {
            let li = geometry.line_at(u);
            let mut slot = div().w_full().h(unit);
            if drawn == Some(li) {
                return slot.into_any_element();
            }
            drawn = Some(li);
            let line = &geometry.lines[li];
            let mut row = div().relative().top(-unit * (u - line.first) as f32).w_full().h(unit * line.units as f32);
            match &line.kind {
                photos::LineKind::Pics { items, height } => {
                    for &(pos, x, width) in items {
                        row = row.child(div().absolute().left(px(x)).top_0().h(px(*height))
                            .child(self.render_item(self.order[pos], px(width), px(*height), true, scale, p, cx)));
                    }
                }
                photos::LineKind::Others { items } => {
                    for &(pos, x) in items {
                        let height = px(photos::OTHER_PITCH - photos::GAP);
                        row = row.child(div().absolute().left(px(x)).top_0().h(height)
                            .child(self.render_item(self.order[pos], px(photos::OTHER_W), height, false, scale, p, cx)));
                    }
                }
                photos::LineKind::Header(..) => {}
            }
            slot = slot.child(row);
            slot.into_any_element()
        }).collect()
    }

    fn list_pitch(&self, fallback: Pixels, rows: usize) -> Pixels {
        let height = self.scroll.0.borrow().last_item_size.map_or(px(0.), |size| size.contents.height);
        measured_pitch(height, rows, fallback)
    }

    fn reveal_column(&mut self, pos: usize) {
        let rows = self.list_rows.max(1);
        let column = pos / rows;
        let width = self.layout_cells().1;
        let left = column as f32 * f32::from(width + LIST_COLUMN_GAP) + f32::from(LIST_PAD);
        let right = left + f32::from(width) + f32::from(LIST_PAD);
        let viewport = self.column_scroll.bounds().size.width;
        let mut offset = self.column_scroll.offset();
        let visible_left = -f32::from(offset.x);
        let visible_right = visible_left + f32::from(viewport);
        if left < visible_left {
            offset.x = px(-left);
        } else if right > visible_right {
            offset.x = px(-(right - f32::from(viewport)));
        }
        self.column_scroll.set_offset(offset);
    }

    fn reveal_item(&mut self, pos: usize, cols: usize, column_first: bool) {
        if column_first {
            self.reveal_column(pos);
        } else if let Some(layout) = &self.photo_layout {
            let g = &layout.geometry;
            let line = &g.lines[g.line_of[g.order[pos]]];
            let top = (-f32::from(self.scroll.0.borrow().base_handle.offset().y) / photos::UNIT).max(0.) as usize;
            let unit = if line.first < top { line.first } else { line.first + line.units - 1 };
            self.scroll.scroll_to_item(unit, ScrollStrategy::Nearest);
        } else {
            self.scroll.scroll_to_item(pos / cols, ScrollStrategy::Nearest);
        }
    }

    pub(crate) fn keyboard_entered(&mut self, cx: &mut Context<Self>) {
        let cursor_valid = self.cursor.is_some_and(|i| self.order.contains(&i));
        let selected_item = self.display_order().iter().copied().find(|i| self.selected.contains(i));
        let item = self.cursor.filter(|i| self.order.contains(i)).or(selected_item).or_else(|| self.display_order().first().copied());
        if let Some(item) = item {
            if !cursor_valid && selected_item.is_none() {
                self.selected = HashSet::from([item]);
                self.anchor = Some(item);
            }
            self.cursor = Some(item);
            self.focus_walk = false;
            if let Some(pos) = self.display_order().iter().position(|i| *i == item) {
                self.reveal_item(pos, self.layout_cells().0, self.column_first(cx));
            }
            cx.notify();
        }
    }

    fn render_item(&self, i: usize, cell_width: Pixels, row_height: Pixels, photo: bool, scale: f32, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let it = &self.items[i];
        let selected = self.selected.contains(&i);
        let layout = self.preferences.layout;
        let picture_size = self.preferences.picture_size(row_height, cell_width);
        let icon_size = if layout == Layout::Details { px(16.).min(picture_size) } else { picture_size };
        let icon_pixels = (f32::from(icon_size) * scale).ceil().max(32.) as u32;
        let grid = matches!(layout, Layout::Grid | Layout::Photos);
        let grid_step = grid.then(|| if layout == Layout::Photos && !photo { GRID_SIZES[0].2 } else { self.preferences.grid_geometry().2 });
        let request_size = if photo { px((f32::from(cell_width.max(row_height)) / 64.).ceil() * 64.) } else { picture_size };
        let (visual, fitted) = if let Some(im) = bin_thumb(&self.images, it, layout, request_size, scale, grid_step, cx) {
            if photo {
                let size = im.size(0);
                let aspect = (size.width.0 as f32).max(1.) / (size.height.0 as f32).max(1.);
                let mut aspects = self.photo_aspects.borrow_mut();
                if aspects.get(&i).is_none_or(|a| (a / aspect - 1.).abs() > 0.01) {
                    aspects.insert(i, aspect);
                    self.photos_dirty.set(true);
                    cx.notify();
                }
                (img(im).size_full().object_fit(ObjectFit::Contain).rounded(px(4.)).into_any_element(), (cell_width, row_height))
            } else if grid {
                let (w, h) = fitted_thumbnail_size(&im, picture_size);
                (img(im).w(w).h(h).object_fit(ObjectFit::Contain).rounded(px(3.)).into_any_element(), (w, h))
            } else {
                let image = img(im).max_w(picture_size).max_h(picture_size).object_fit(ObjectFit::Contain).rounded(px(3.));
                (image.into_any_element(), (picture_size, picture_size))
            }
        } else {
            let icon = if let Some(im) = bin_icon(&self.images, it, icon_pixels, cx) {
                img(im).size(icon_size).into_any_element()
            } else {
                Icon::new(row_icon(it)).size(icon_size).text_color(theme::kind_color(row_category(it), p.dark)).into_any_element()
            };
            (icon, (icon_size, icon_size))
        };
        let picture = div().h(picture_size).w(if layout == Layout::Details { px(ROW_PICTURE) } else { picture_size })
            .when(photo, |d| d.size_full())
            .relative().flex_shrink_0().flex().items_center().justify_center().child(visual);
        let space = if grid && !photo { tile_extension_space(picture_size) } else { px(0.) };
        let picture = if space > px(0.) {
            let extensions = &cx.global::<Settings>().thumb_extension_badges;
            let strip = thumbnail_extension_strip(&item_extension(it), extensions, picture_size, fitted, space);
            div().w(picture_size).h(picture_size + space).pt(space).flex_shrink_0().child(picture.children(strip))
        } else {
            picture
        };
        let label = SharedString::from(shown_name(it, cx.global::<Settings>().show_extensions).into_owned());
        let name = div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label.clone());
        let muted = || div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().text_color(p.text_secondary);
        let size_label = || format::size(it.size);
        let deleted_label = || format::datetime(it.deleted_ms);
        let checkboxes = cx.global::<Settings>().show_checkboxes;
        let cell = match layout {
            Layout::Details => h_flex().w_full().px_3().gap_2().items_center().line_height(row_height)
                .when(checkboxes, |d| d.child(self.selection_check(i, selected, p, cx)))
                .child(picture)
                .child(name_cell(name, self.name_width))
                .child(muted().w(px(self.location_width)).flex_shrink_0().child(it.original_location.clone()))
                .child(muted().w(px(self.deleted_width)).flex_shrink_0().child(deleted_label()))
                .child(muted().w(px(self.size_width)).flex_shrink_0().pr(px(8.)).flex().justify_end().child(size_label())),
            Layout::List | Layout::Columns => h_flex().px_2().gap_2().items_center().child(picture).child(name.flex_1()),
            Layout::Cards => h_flex().px_2().gap_2().items_center().child(picture).child(
                v_flex().min_w_0().flex_1().gap_1().child(name)
                    .child(muted().text_xs().child(it.original_location.clone()))
                    .child(muted().text_xs().child(format!("{} · {}", deleted_label(), size_label()))),
            ),
            Layout::Photos if photo => div().relative().size_full().overflow_hidden().bg(p.tile_bg).child(picture)
                .when(selected || (self.focus_walk && self.cursor == Some(i)), |d| {
                    d.child(div().absolute().inset_0().rounded(theme::RADIUS_SM).border_2().border_color(p.selection_border))
                }),
            Layout::Grid | Layout::Photos => v_flex().px_2().gap_1().items_center().justify_center().child(picture).child(name.max_w_full().text_center()),
        };
        cell.id(("rb", i)).group("rbrow")
            .role(Role::ListBoxOption)
            .aria_label(label.clone())
            .aria_selected(selected)
            .when_some(picture_tip(&self.images, it, label, cx), |d, tip| d.tooltip(tip))
            .h_full()
            .when(layout != Layout::Details, |d| d.w(cell_width).flex_shrink_0())
            .rounded(theme::RADIUS_SM)
            .text_sm()
            .when(selected, |d| d.bg(p.selection))
            .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
            .when(!photo && self.focus_walk && self.cursor == Some(i) && !selected, |d| d.border_1().border_color(p.selection_border))
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if this.settings.is_some() {
                    return;
                }
                window.focus(&this.focus, cx);
                if !this.selected.contains(&i) {
                    this.selected = HashSet::from([i]);
                    this.anchor = Some(i);
                }
                this.cursor = Some(i);
                this.focus_walk = false;
                cx.notify();
                this.context_menu(false, window, cx);
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                this.row_hit = true;
                window.focus(&this.focus, cx);
                let plain = !ev.modifiers.control && !ev.modifiers.shift;
                if plain && this.selected.contains(&i) {
                    this.drag_from = Some((i, ev.position));
                    this.sweep = None;
                    return;
                }
                (this.selected, this.anchor) = rf_core::recycle_bin::click_selection(this.display_order(), &this.selected, this.anchor, i, ev.modifiers.control, ev.modifiers.shift);
                this.cursor = Some(i);
                this.focus_walk = false;
                this.sweep = if plain { this.display_order().iter().position(|&item| item == i) } else { None };
                cx.notify();
            }))
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                let Some(from) = this.sweep else { return };
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.sweep = None;
                    return;
                }
                let order = this.display_order();
                let Some(pos) = order.iter().position(|&item| item == i) else { return };
                let now = rf_core::recycle_bin::sweep_selection(order, from, pos);
                if now != this.selected || this.cursor != Some(i) {
                    this.selected = now;
                    this.cursor = Some(i);
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    /// Window position -> the list's content coordinates (the rows scroll under it).
    fn content_point(&self, pos: Point<Pixels>, cx: &Context<Self>) -> Point<Pixels> {
        if self.column_first(cx) {
            return pos - self.column_scroll.bounds().origin - self.column_scroll.offset();
        }
        let st = self.scroll.0.borrow();
        let b = st.base_handle.bounds();
        let off = st.base_handle.offset();
        // The list bounds already include any horizontal offset of the enclosing scroller.
        pos - b.origin - off
    }

    fn begin_band(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.row_hit) {
            return;
        }
        window.focus(&self.focus, cx);
        let at = self.content_point(ev.position, cx);
        let base = if ev.modifiers.control || ev.modifiers.shift { self.selected.clone() } else { HashSet::new() };
        self.selected = base.clone();
        self.focus_walk = false;
        self.band = Some(Band { start: at, cur: at, base, edge: ev.position, over: 0. });
        cx.notify();
    }

    fn band_moved(&mut self, ev: &MouseMoveEvent, area: Bounds<Pixels>, cx: &mut Context<Self>) {
        if ev.pressed_button != Some(MouseButton::Left) {
            self.end_press(cx);
            return;
        }
        let Some(band) = self.band.as_mut() else { return };
        let (left, top) = (f32::from(area.origin.x), f32::from(area.origin.y));
        let (right, bottom) = (left + f32::from(area.size.width), top + f32::from(area.size.height));
        let ((x, y), over) = marquee_reach((f32::from(ev.position.x), f32::from(ev.position.y)), (left, top, right, bottom));
        let edge = point(px(x), px(y));
        band.edge = edge;
        band.over = over;
        self.update_band(edge, cx);
        if over == 0. || self.column_first(cx) {
            self.band_scroll = None;
        } else if self.band_scroll.is_none() {
            const STEP: std::time::Duration = std::time::Duration::from_millis(16);
            self.band_scroll = Some(cx.spawn(async move |view, cx| {
                loop {
                    cx.background_executor().timer(STEP).await;
                    if view.update(cx, |v, cx| v.scroll_band(STEP.as_secs_f32(), cx)).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn scroll_band(&mut self, secs: f32, cx: &mut Context<Self>) {
        let Some(band) = self.band.as_ref() else { return };
        let base = self.scroll.0.borrow().base_handle.clone();
        let mut offset = base.offset();
        let y = (offset.y - px(marquee_scroll_speed(band.over) * secs)).clamp(-base.max_offset().y, px(0.));
        if y != offset.y {
            offset.y = y;
            base.set_offset(offset);
            self.update_band(band.edge, cx);
        }
    }

    fn update_band(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let cur = self.content_point(position, cx);
        let (cols, cell_width) = self.layout_cells();
        let layout = self.preferences.layout;
        let row_height = self.preferences.row_height(cx.global::<Settings>().text_percent);
        let column_first = self.column_first(cx);
        let rows = self.list_rows.max(1);
        let pitch = if column_first { self.column_row_height } else { self.list_pitch(row_height, self.order.len().div_ceil(cols)) };
        let Some(b) = self.band.as_mut() else { return };
        b.cur = cur;
        let top_pad = if column_first { self.column_top_pad } else { LIST_PAD };
        let top = b.start.y.min(cur.y) - top_pad;
        let bottom = b.start.y.max(cur.y) - top_pad;
        let left = b.start.x.min(cur.x) - LIST_PAD;
        let right = b.start.x.max(cur.x) - LIST_PAD;
        self.selected = if layout == Layout::Details {
            rf_core::recycle_bin::band_selection(&self.order, &b.base, f32::from(top), f32::from(bottom), f32::from(pitch))
        } else if let Some(layout) = &self.photo_layout {
            let mut selected = b.base.clone();
            if bottom >= px(0.) {
                selected.extend(layout.geometry.hit(f32::from(top)..f32::from(bottom), f32::from(left)..f32::from(right))
                    .into_iter().map(|pos| self.order[pos]));
            }
            selected
        } else {
            let mut selected = b.base.clone();
            let max_cols = if column_first { self.order.len().div_ceil(rows) } else { cols };
            let column_pitch = cell_width + if column_first { LIST_COLUMN_GAP } else { px(0.) };
            if right >= px(0.) && left < column_pitch * max_cols as f32 && bottom >= px(0.) {
                let first_row = (top / pitch).floor().max(0.) as usize;
                let last_row = ((bottom / pitch).floor().max(0.) as usize).min(if column_first { rows } else { self.order.len().div_ceil(cols) }.saturating_sub(1));
                let first_col = (left / column_pitch).floor().max(0.) as usize;
                let last_col = ((right / column_pitch).floor().max(0.) as usize).min(max_cols - 1);
                for row in first_row..=last_row {
                    for col in first_col..=last_col {
                        let cell_left = column_pitch * col as f32;
                        if right <= cell_left || left >= cell_left + cell_width {
                            continue;
                        }
                        let pos = if column_first { column_first_position(col, row, rows, self.order.len()) } else { Some(row * cols + col) };
                        if let Some(item) = pos.and_then(|pos| self.order.get(pos)) {
                            selected.insert(*item);
                        }
                    }
                }
            }
            selected
        };
        cx.notify();
    }

    /// Lay out visible columns directly in the horizontal scroll surface, like the folder's List view.
    fn render_column_list(&mut self, row_height: Pixels, p: &Palette, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let (_, cell_width) = self.layout_cells();
        let scale = window.scale_factor();
        let row_height = window.pixel_snap(row_height);
        let top_pad = window.pixel_snap(LIST_PAD);
        self.column_row_height = row_height;
        self.column_top_pad = top_pad;
        let device_height = (f32::from(self.content_height) * scale).round() as usize;
        let device_pad = (f32::from(top_pad) * scale).round() as usize;
        let device_row = ((f32::from(row_height) * scale).round() as usize).max(1);
        let rows = (device_height.saturating_sub(device_pad * 2) / device_row).max(1);
        self.list_rows = rows;
        let columns = self.order.len().div_ceil(rows);
        let column_width = cell_width + LIST_COLUMN_GAP;
        let content_width = column_width * columns as f32 - LIST_COLUMN_GAP + LIST_PAD * 2.;
        let viewport = self.content_width.max(self.column_scroll.bounds().size.width);
        let left = (-self.column_scroll.offset().x).clamp(px(0.), (content_width - viewport).max(px(0.)));
        let first = ((left - LIST_PAD).max(px(0.)) / column_width).floor() as usize;
        let last = (((left + viewport - LIST_PAD).max(px(0.)) / column_width).ceil() as usize).max(first + 1).min(columns);
        let columns = (first..last).map(|column| {
            let start = column * rows;
            v_flex().absolute().left(LIST_PAD + column_width * column as f32).top(top_pad).w(cell_width)
                .children((start..(start + rows).min(self.order.len())).map(|pos| {
                    div().h(row_height).child(self.render_item(self.order[pos], cell_width, row_height, false, scale, p, cx))
                }))
        }).collect::<Vec<_>>();
        div().id("recycle-list-column-content").relative().h_full().w(content_width.max(viewport)).flex_shrink_0()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::begin_band))
            .children(columns)
            .children(self.render_band(p, point(px(0.), px(0.))))
            .into_any_element()
    }

    fn end_press(&mut self, cx: &mut Context<Self>) {
        self.sweep = None;
        if let Some((i, _)) = self.drag_from.take() {
            (self.selected, self.anchor) = rf_core::recycle_bin::click_selection(&self.order, &self.selected, self.anchor, i, false, false);
            self.cursor = Some(i);
            self.focus_walk = false;
            cx.notify();
        }
        self.band_scroll = None;
        if self.band.take().is_some() {
            cx.notify();
        }
    }

    fn render_band(&self, p: &Palette, offset: Point<Pixels>) -> Option<AnyElement> {
        let b = self.band.as_ref()?;
        let (w, h) = ((b.start.x - b.cur.x).abs(), (b.start.y - b.cur.y).abs());
        if w < px(3.) && h < px(3.) {
            return None;
        }
        Some(
            div()
                .absolute()
                .left(b.start.x.min(b.cur.x) + offset.x)
                .top(b.start.y.min(b.cur.y) + offset.y)
                .w(w)
                .h(h)
                .bg(p.selection)
                .border_1()
                .border_color(p.selection_border)
                .into_any_element(),
        )
    }
}

/// Shared by the list, column headers, and selection hit testing.
const LIST_PAD: Pixels = px(6.);
const LIST_COLUMN_GAP: Pixels = px(4.);

fn measured_pitch(content_height: Pixels, rows: usize, fallback: Pixels) -> Pixels {
    let measured = f32::from(content_height) / rows.max(1) as f32;
    if measured > 1. { px(measured) } else { fallback }
}

fn column_first_position(column: usize, row: usize, rows: usize, count: usize) -> Option<usize> {
    let pos = column.saturating_mul(rows.max(1)).saturating_add(row);
    (pos < count).then_some(pos)
}

impl Render for RecycleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.row_hit = false;
        let p = Palette::for_window(window);
        let total: u64 = self.items.total;
        let has_sel = !self.selected.is_empty();
        let search = self.search_box(window, cx);
        let filtered = self.order.len() != self.items.len();
        let layout = self.preferences.layout;
        let sort_col = self.preferences.sort_by;
        let sort_desc = self.preferences.sort_direction == SortDir::Desc;
        let checkboxes = cx.global::<crate::settings::Settings>().show_checkboxes;
        let name_width = Rc::new(Cell::new(self.name_width.unwrap_or(MIN_NAME_WIDTH)));
        let measure_name = Rc::clone(&name_width);
        let col_head = |id: &'static str, label: &'static str, col: Col, width: Option<f32>, cx: &mut Context<Self>| {
            let name_width = Rc::clone(&name_width);
            let resize = div()
                .id(("rb-column-resize", col as usize))
                .absolute()
                .right_0()
                .top_0()
                .w(px(8.))
                .h_full()
                .flex()
                .justify_end()
                .cursor_col_resize()
                .child(div().w(px(1.)).h_full().bg(p.divider))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let name_width = name_width.get();
                    this.column_resize = Some(ResizeColumn { column: col, start_x: ev.position.x, width: width.unwrap_or(name_width), name_width });
                }))
                .on_drag(col, |_, _, _, cx| cx.new(|_| ResizeGhost));
            let label = h_flex()
                .id(id)
                .size_full()
                .pr(px(8.))
                .gap_1()
                .items_center()
                .when(col == Col::Size, |d| d.justify_end())
                .cursor_pointer()
                .hover(|s| s.text_color(p.text))
                .child(div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label))
                .when(sort_col == col, |d| d.child(Icon::new(if sort_desc { L::ChevronDown } else { L::ChevronUp }).size(px(12.)).flex_shrink_0()))
                .on_click(cx.listener(move |this, _, _, cx| this.sort_by_header(col, cx)));
            let cell = div().relative().h_full().child(label).child(resize);
            if col == Col::Name {
                name_cell(cell, width)
            } else {
                cell.w(px(width.unwrap_or_default())).flex_shrink_0()
            }
        };
        let columns = h_flex()
            .h(px(30.))
            .flex_shrink_0()
            .mx(LIST_PAD)
            .px_3()
            .gap_2()
            .items_center()
            .text_xs()
            .text_color(p.text_secondary)
            .border_b_1()
            .border_color(p.divider)
            .when(checkboxes, |d| d.child(div().w(px(16.)).flex_shrink_0()))
            .child(div().w(px(ROW_PICTURE)).flex_shrink_0())
            .child(col_head("rb-h-name", t!("Ad"), Col::Name, self.name_width, cx).child(
                canvas(move |bounds, _, _| measure_name.set(f32::from(bounds.size.width)), |_, _, _, _| {}).absolute().inset_0(),
            ))
            .child(col_head("rb-h-loc", t!("Özgün konum"), Col::Location, Some(self.location_width), cx))
            .child(col_head("rb-h-del", t!("Silinme tarihi"), Col::Deleted, Some(self.deleted_width), cx))
            .child(col_head("rb-h-size", t!("Boyut"), Col::Size, Some(self.size_width), cx));
        let header = (!cx.global::<Settings>().show_toolbar).then(|| h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .flex_shrink_0()
            .flex_wrap()
            .items_center()
            .border_b_1()
            .border_color(p.divider)
            .child(Icon::new(L::Trash).size(px(18.)).text_color(p.text_secondary))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(120.))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Geri Dönüşüm Kutusu")))
                    .child(div().text_xs().text_color(p.text_secondary).child(if self.activity.loading {
                        // (the bin is still being read: what it says is what has been read so far)
                        format!("{} · {}", t!("Yükleniyor…"), crate::i18n::items(self.items.len()))
                    } else if filtered {
                        format!("{} / {} · {}", self.order.len(), crate::i18n::items(self.items.len()), format::size(total))
                    } else {
                        format!("{} · {}", crate::i18n::items(self.items.len()), format::size(total))
                    }))
                    .children(self.display_status().as_ref().map(|(s, problem)| {
                        div().text_xs().text_color(if *problem { p.danger } else { p.text_secondary }).child(s.clone())
                    })),
            )
            .child(
                h_flex()
                    .w(px(220.))
                    .max_w_full()
                    .flex_shrink_0()
                    .h(px(30.))
                    .px_2()
                    .gap_1()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .bg(p.hover)
                    .child(Icon::new(L::Search).size(px(14.)).text_color(p.text_secondary))
                    .child(crate::text_menu::input(&search).appearance(false).cleanable(true)),
            )
            .child(
                button("rb-restore", L::Undo2, t!("Geri yükle"), has_sel && !self.activity.blocked(), &p)
                    .when(has_sel && !self.activity.blocked(), |b| b.on_click(cx.listener(|this, _, _, cx| this.restore_selected(cx)))),
            )
            .child(
                button("rb-delete", L::TrashOff, t!("Kalıcı olarak sil"), has_sel && !self.activity.blocked(), &p)
                    .when(has_sel && !self.activity.blocked(), |b| b.on_click(cx.listener(|this, _, window, cx| this.delete_selected(window, cx)))),
            )
            .child(
                // (a greyed button takes no click: an empty bin asked whether to empty it, issue 409)
                button("rb-empty", L::Trash, t!("Kutuyu boşalt"), !self.items.is_empty() && !self.activity.blocked(), &p)
                    .when(!self.items.is_empty() && !self.activity.blocked(), |b| b.on_click(cx.listener(|this, _, window, cx| this.empty_bin(window, cx)))),
            )
            .child(
                button("rb-settings", L::Settings, t!("Ayarlar"), true, &p).on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            ));

        self.measure_list_fit(window, cx.global::<Settings>().show_extensions);
        self.prepare_photos();
        let column_first = self.column_first(cx);
        let body: AnyElement = if (self.activity.loading && self.items.is_empty()) || (self.activity.arranging && self.order.is_empty()) {
            div().p_6().text_sm().text_color(p.text_secondary).child(t!("Yükleniyor…")).into_any_element()
        } else if self.items.is_empty() && self.incomplete {
            div().p_6().text_sm().text_color(p.text_secondary).child(t!("Geri Dönüşüm Kutusu'nun tamamı okunamadı")).into_any_element()
        } else if self.items.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(L::Trash).size(px(40.)).text_color(p.text_tertiary))
                .child(div().text_color(p.text_secondary).child(t!("Geri dönüşüm kutusu boş")))
                .into_any_element()
        } else if self.order.is_empty() {
            div().p_6().text_sm().text_color(p.text_secondary).child(t!("Eşleşen öğe yok")).into_any_element()
        } else if column_first {
            let row_height = self.preferences.row_height(cx.global::<Settings>().text_percent);
            self.render_column_list(row_height, &p, window, cx)
        } else {
            let (cols, cell_width) = self.layout_cells();
            let row_height = self.preferences.row_height(cx.global::<Settings>().text_percent);
            let photos = self.photo_layout.clone();
            let rows = photos.as_ref().map_or_else(|| self.order.len().div_ceil(cols), |p| p.geometry.total);
            self.list_rows = rows;
            let mut list = uniform_list(
                "recycle-rows",
                rows,
                cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                    let p = Palette::for_window(window);
                    let scale = window.scale_factor();
                    if let Some(photos) = &photos {
                        return this.render_photo_units(&photos.geometry, range, scale, &p, cx);
                    }
                    let item_count = this.order.len();
                    range.map(|row| {
                        h_flex().h(row_height).w_full().children((row * cols..((row + 1) * cols).min(item_count))
                            .map(|pos| this.render_item(this.order[pos], cell_width, row_height, false, scale, &p, cx))).into_any_element()
                    }).collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.scroll)
            .size_full()
            .p(LIST_PAD);
            list.style().restrict_scroll_to_axis = Some(true);
            // Like other virtual locations, the bin has a current column but no ancestor or child columns.
            let divider = (layout == Layout::Columns).then(|| div().absolute().top_0().bottom_0().left(cell_width + LIST_PAD).w(px(1.)).bg(p.divider));
            div()
                .id("recycle-list")
                .relative()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, cx.listener(Self::begin_band))
                .child(list)
                .children(divider)
                .when(layout != Layout::Details && cx.global::<Settings>().show_scrollbar, |d| {
                    d.child(Scrollbar::vertical(&self.scroll).id("recycle-layout-scrollbar").mode(crate::folder_view::scrollbar_mode()))
                })
                .children(self.render_band(&p, self.scroll.0.borrow().base_handle.offset()))
                .into_any_element()
        };
        let view = cx.entity().downgrade();
        let interaction = canvas({
                let view = view.clone();
                move |bounds, window, cx| {
                    if column_first && view.update(cx, |this, cx| {
                        if this.content_height != bounds.size.height {
                            this.content_height = bounds.size.height;
                            cx.notify();
                            return true;
                        }
                        false
                    }).unwrap_or(false) {
                        window.request_animation_frame();
                    }
                }
            }, move |bounds, _, window, _| {
                let area = bounds.intersect(&window.content_mask().bounds);
                let wheel_view = view.clone();
                window.on_mouse_event(move |ev: &ScrollEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && ev.modifiers.control && area.contains(&ev.position)
                        && wheel_view.update(cx, |v, cx| v.ctrl_wheel(ev, cx)).is_ok()
                    {
                        cx.stop_propagation();
                    }
                });
                let view = view.clone();
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = view.update(cx, |v, cx| {
                            if let Some((_, at)) = v.drag_from {
                                if ev.pressed_button != Some(MouseButton::Left) {
                                    v.drag_from = None;
                                } else if (ev.position.x - at.x).abs() > px(4.) || (ev.position.y - at.y).abs() > px(4.) {
                                    v.drag_from = None;
                                    v.drag_rows_out(cx);
                                }
                            } else if v.band.is_some() {
                                v.band_moved(ev, area, cx);
                            }
                        });
                    }
                });
            }).absolute().inset_0();
        if self._blur_sub.is_none() {
            self._blur_sub = Some(cx.on_blur(&self.focus, window, |this, _, cx| this.end_press(cx)));
        }
        if !self.took_focus {
            // once, when the view first shows: the keys of this page are its own
            self.took_focus = true;
            window.focus(&self.focus, cx);
        }
        v_flex()
            .id("recycle-view")
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| this.on_list_key(ev, window, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, window, cx| this.navigate_action("up", false, window, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, window, cx| this.navigate_action("down", false, window, cx)))
            .on_action(cx.listener(|this, _: &SelectLeft, window, cx| this.navigate_action("left", false, window, cx)))
            .on_action(cx.listener(|this, _: &SelectRight, window, cx| this.navigate_action("right", false, window, cx)))
            .on_action(cx.listener(|this, _: &SelectFirst, window, cx| this.navigate_action("home", false, window, cx)))
            .on_action(cx.listener(|this, _: &SelectLast, window, cx| this.navigate_action("end", false, window, cx)))
            .on_action(cx.listener(|this, _: &PageUp, window, cx| this.navigate_action("pageup", false, window, cx)))
            .on_action(cx.listener(|this, _: &PageDown, window, cx| this.navigate_action("pagedown", false, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendPrev, window, cx| this.navigate_action("up", true, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendNext, window, cx| this.navigate_action("down", true, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendLeft, window, cx| this.navigate_action("left", true, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendRight, window, cx| this.navigate_action("right", true, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendFirst, window, cx| this.navigate_action("home", true, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendLast, window, cx| this.navigate_action("end", true, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendPageUp, window, cx| this.navigate_action("pageup", true, window, cx)))
            .on_action(cx.listener(|this, _: &ExtendPageDown, window, cx| this.navigate_action("pagedown", true, window, cx)))
            .on_action(cx.listener(|this, _: &DeleteItems, window, cx| this.delete_key(window, cx)))
            .on_action(cx.listener(|this, _: &DeletePermanently, window, cx| this.delete_key(window, cx)))
            .on_action(cx.listener(|this, _: &CutItems, window, cx| {
                if this.list_action(window, cx) {
                    this.cut_selected(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Refresh, window, cx| {
                if this.list_action(window, cx) && !this.activity.busy {
                    this.reload(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectAll, window, cx| {
                if this.list_action(window, cx) {
                    this.select_all_items(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &InvertSelection, window, cx| {
                if this.list_action(window, cx) {
                    this.invert_selection(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleSelection, window, cx| {
                if this.list_action(window, cx) && let Some(item) = this.cursor {
                    if !this.selected.remove(&item) {
                        this.selected.insert(item);
                    }
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &ClearSelection, window, cx| {
                if this.list_action(window, cx) && !Self::close_look() {
                    this.clear_selection(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ShowContextMenu, window, cx| {
                if this.list_action(window, cx) {
                    this.context_menu(this.selected.is_empty(), window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    if this.settings.is_none() {
                        window.focus(&this.focus, cx);
                        this.context_menu(true, window, cx);
                    }
                }),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_press(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_press(cx)))
            .on_drag_move(cx.listener(|this, ev: &DragMoveEvent<Col>, _, cx| {
                let Some(drag) = &this.column_resize else { return };
                let width = drag.width + f32::from(ev.event.position.x - drag.start_x);
                // Keep the Name width at the start of the drag so growing a column moves the columns after it.
                this.name_width.get_or_insert(drag.name_width);
                match drag.column {
                    Col::Name => this.name_width = Some(width.clamp(MIN_NAME_WIDTH, 4000.).round()),
                    Col::Location => this.location_width = width.clamp(70., 1000.).round(),
                    Col::Deleted => this.deleted_width = width.clamp(70., 1000.).round(),
                    Col::Size => this.size_width = width.clamp(70., 1000.).round(),
                    Col::Type => return,
                }
                cx.notify();
            }))
            .children(header)
            .child(if self.items.is_empty() || layout != Layout::Details {
                if column_first {
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .child(div()
                            .id("recycle-list-columns")
                            .size_full()
                            .min_w_0()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&self.column_scroll)
                            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                                let delta = ev.delta.pixel_delta(window.line_height());
                                if !ev.modifiers.control && delta.x.abs() <= px(0.5) && delta.y.abs() >= px(0.5) {
                                    let mut offset = this.column_scroll.offset();
                                    offset.x = (offset.x + delta.y).clamp(-this.column_scroll.max_offset().x, px(0.));
                                    this.column_scroll.set_offset(offset);
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }))
                            .child(body))
                        .when(cx.global::<Settings>().show_scrollbar, |d| {
                            d.child(Scrollbar::horizontal(&self.column_scroll).id("recycle-layout-horizontal-scrollbar").mode(crate::folder_view::scrollbar_mode()))
                        })
                        .child(interaction)
                        .into_any_element()
                } else {
                    div().relative().flex_1().min_h_0().flex().flex_col().overflow_hidden().child(body).child(interaction).into_any_element()
                }
            } else {
                // Scroll the headers and rows together so widening a column keeps later columns reachable.
                // (the wheel stays on its own axis: a plain wheel turned the rows AND moved the columns sideways, which GPUI does for a box
                // that scrolls only sideways)
                let width = self.name_width.unwrap_or(MIN_NAME_WIDTH) + self.location_width + self.deleted_width + self.size_width;
                let padding = 2. * (6. + 12.) + 4. * 8. + ROW_PICTURE + if checkboxes { 16. + 8. } else { 0. };
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div().id("recycle-column-scroll").size_full().overflow_x_scroll().restrict_scroll_to_axis().track_scroll(&self.column_scroll).child(
                            v_flex().size_full().min_w(px(width + padding)).child(columns).child(
                                div().relative().flex_1().min_h_0().flex().flex_col().overflow_hidden().child(body).child(interaction),
                            ),
                        ),
                    )
                    .child(Scrollbar::horizontal(&self.column_scroll).id("recycle-column-scrollbar").mode(crate::folder_view::scrollbar_mode()))
                    // the rows' own scrollbar, as the file list has it (issue 1442: the Recycle Bin had none, only the wheel scrolled it);
                    // over the visible part, whatever the columns' sideways scroll
                    .when(cx.global::<crate::settings::Settings>().show_scrollbar, |d| {
                        let rows = VisibleRows { rows: self.scroll.clone(), visible: self.column_scroll.clone() };
                        d.child(Scrollbar::vertical(&rows).id("recycle-scrollbar").mode(crate::folder_view::scrollbar_mode()))
                    })
                    .into_any_element()
            })
            .child({
                let view = cx.entity();
                canvas(move |bounds, window, cx| {
                    if view.update(cx, |this, cx| {
                        let changed = this.content_width != bounds.size.width;
                        this.content_width = bounds.size.width;
                        if !changed {
                            return false;
                        }
                        this.photos_dirty.set(true);
                        if this.preferences.layout != Layout::Details {
                            cx.notify();
                            return true;
                        }
                        false
                    }) {
                        window.request_animation_frame();
                    }
                }, |_, _, _, _| {}).absolute().size_full()
            })
            .children(self.settings.clone())
    }
}

/// The rows' scroll for the Recycle Bin's vertical scrollbar, placed over the part of the list that is on screen. The rows are as wide as
/// all the columns and scroll sideways inside `visible` (the box that holds them), so the rows' own bounds reach past its right edge, and
/// a scrollbar placed by them was drawn there, cut off (issue 1442). The scrolling itself is the rows'.
#[derive(Clone)]
struct VisibleRows {
    rows: UniformListScrollHandle,
    visible: ScrollHandle,
}

impl ScrollbarHandle for VisibleRows {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        let rows = self.rows.viewport_bounds();
        let shown = self.visible.bounds();
        if shown.size.width <= px(0.) {
            return rows;
        }
        Bounds { origin: point(shown.origin.x, rows.origin.y), size: size(shown.size.width, rows.size.height) }
    }

    fn offset(&self) -> Point<Pixels> {
        self.rows.offset()
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        self.rows.set_offset(offset);
    }

    fn content_size(&self) -> Size<Pixels> {
        self.rows.content_size()
    }
}

#[cfg(test)]
mod tests {
    use super::{Col, Preferences, measured_pitch};
    use gpui_kit::px;
    use rf_core::SortDir;
    use rf_core::SortDir::{Asc, Desc};
    use rf_win::recycle::RecycleItem;

    fn item(name: &str, from: &str, deleted_ms: i64, size: u64) -> RecycleItem {
        RecycleItem { name: name.into(), original_location: from.into(), deleted_ms, size, parsing_path: String::new(), is_dir: false }
    }

    #[test]
    fn preview_reads_the_stored_copy_with_its_real_extension() {
        let mut row = item("report", r"C:\Documents", 0, 42);
        assert!(super::stored_preview_target(&row).is_none());
        row.parsing_path = r"C:\$Recycle.Bin\SID\$R123.pdf".into();
        let (path, entry) = super::stored_preview_target(&row).unwrap();
        assert_eq!(path, std::path::Path::new(&row.parsing_path));
        assert_eq!(&*entry.name, "$R123.pdf");
        assert_eq!(&*entry.ext, "pdf");
        assert_eq!(entry.size, 42);
    }

    #[test]
    fn a_new_query_excludes_old_rows_and_keeps_matches_arriving_during_the_search() {
        use super::{BATCH, Rows, apply_order};
        let mut items = Rows::default();
        let mut shown = Vec::new();
        let mut batch = vec![item("old.log", "", 0, 3); BATCH];
        batch[5].name = "old.txt".to_string();
        items.append_visible(batch, "", &mut shown);
        let snapshot = items.clone();
        let previous_len = shown.len();
        items.append_visible(vec![item("new.txt", "", 1, 5), item("new.log", "", 2, 4)], "txt", &mut shown);
        assert_eq!(items.total, 3 * BATCH as u64 + 9);
        assert_eq!(snapshot.len(), BATCH);
        assert!(apply_order(2, 2, &mut shown, previous_len, super::arrange(&snapshot, "txt", Preferences { sort_by: Col::Name, sort_direction: Asc, ..Preferences::default() })));
        let selected = shown.iter().copied().collect();
        assert_eq!(rf_core::recycle_bin::command_targets(&shown, &selected), [5, BATCH]);
        assert!(!apply_order(2, 1, &mut shown, previous_len, vec![0]));
        assert_eq!(shown, [5, BATCH]);
        assert_eq!(super::arrange(&items, "txt", Preferences { sort_by: Col::Name, sort_direction: Asc, ..Preferences::default() }), [BATCH, 5]);
    }

    #[test]
    fn a_large_listing_can_be_filtered_and_cleared_across_batch_boundaries() {
        use super::{BATCH, Rows, apply_order};
        let mut items = Rows::default();
        let mut shown = Vec::new();
        let count = 132_609;
        for start in (0..count).step_by(BATCH) {
            let batch = (start..(start + BATCH).min(count)).map(|i| {
                item(if i % BATCH == 0 { "match.txt" } else { "other.log" }, "", i as i64, 7)
            }).collect();
            items.append_visible(batch, "txt", &mut shown);
        }
        assert_eq!(shown.len(), 133);
        assert_eq!(items.total, count as u64 * 7);
        assert_eq!(items[count - 1].deleted_ms, (count - 1) as i64);
        let previous_len = shown.len();
        assert!(apply_order(3, 3, &mut shown, previous_len, super::arrange(&items, "", Preferences { sort_by: Col::Deleted, sort_direction: Desc, ..Preferences::default() })));
        assert_eq!(shown.len(), count);
        assert_eq!(shown[0], count - 1);
    }

    #[test]
    fn a_reload_and_late_sort_cannot_release_an_active_command() {
        let mut activity = super::Activity::default();
        activity.begin_load();
        assert!(!activity.blocked());
        activity.busy = true;
        activity.begin_load();
        activity.loading = false;
        assert!(activity.blocked());
        activity.arranging = true;
        activity.busy = false;
        assert!(activity.blocked());
        activity.arranging = false;
        assert!(!activity.blocked());
        let mut shown = Vec::new();
        assert!(!super::apply_order(9, 8, &mut shown, 100, vec![99]));
        assert!(shown.is_empty());
    }

    #[test]
    fn a_zip_in_the_bin_is_drawn_as_an_archive_and_a_folder_as_a_folder() {
        use super::row_icon;
        use gpui_kit::assets::IconName as L;
        let mut z = item("belgeler.zip", r"C:\x", 1, 1);
        assert!(matches!(row_icon(&z), L::FileArchive));
        z.name = "foto.JPG".into();
        assert!(matches!(row_icon(&z), L::FileImage));
        z.name = "README".into();
        assert!(matches!(row_icon(&z), L::File));
        z.name = "klasör".into();
        z.is_dir = true;
        assert!(matches!(row_icon(&z), L::Folder));
    }

    #[test]
    fn hidden_extensions_use_the_stored_files_media_type() {
        use super::row_category;
        use crate::icons::Category;
        let mut photo = item("photo.2026", r"C:\Pictures", 1, 1);
        photo.parsing_path = r"C:\$Recycle.Bin\$RPHOTO.JPG".into();
        assert!(matches!(row_category(&photo), Category::Image));
        let mut video = item("video", r"C:\Videos", 1, 1);
        video.parsing_path = r"C:\$Recycle.Bin\$RVIDEO.MP4".into();
        assert!(matches!(row_category(&video), Category::Video));
    }

    #[test]
    fn recycle_display_names_follow_the_extension_setting() {
        use super::shown_name;
        for (shell_name, stored_name, is_dir, with_ext, without_ext) in [
            ("photo.2026", "$RPHOTO.JPG", false, "photo.2026.JPG", "photo.2026"),
            ("photo.2026.jpg", "$RPHOTO.JPG", false, "photo.2026.jpg", "photo.2026"),
            ("clip", "$RVIDEO.MP4", false, "clip.MP4", "clip"),
            ("archive.tar.gz", "$RARCHIVE.GZ", false, "archive.tar.gz", "archive.tar"),
            ("report.2", "$RREPORT.2", false, "report.2", "report"),
            ("file.Ü", "$RFILE.ü", false, "file.Ü", "file"),
            (".gitignore", "$RFILE.gitignore", false, ".gitignore", ".gitignore"),
            (".config", "$RFILE.json", false, ".config.json", ".config"),
            ("README", "$RFILE", false, "README", "README"),
            ("folder.2026", "$RDIR.2026", true, "folder.2026", "folder.2026"),
            ("fallback.pdf", "", false, "fallback.pdf", "fallback"),
        ] {
            let mut it = item(shell_name, r"C:\x", 0, 0);
            if !stored_name.is_empty() {
                it.parsing_path = format!(r"C:\$Recycle.Bin\{stored_name}");
            }
            it.is_dir = is_dir;
            assert_eq!(shown_name(&it, true).as_ref(), with_ext);
            assert_eq!(shown_name(&it, false).as_ref(), without_ext);
            assert_eq!(it.name, shell_name);
        }
    }

    #[test]
    fn measured_pitch_preserves_fractional_uniform_list_rows() {
        assert_eq!(measured_pitch(px(2971.), 100, px(30.)), px(29.71));
        assert_eq!(measured_pitch(px(0.), 100, px(30.)), px(30.));
        assert_eq!(measured_pitch(px(2971.), 0, px(30.)), px(2971.));
    }

    #[test]
    fn column_first_index_mapping_stays_inside_order_bounds() {
        let rows = 3;
        let count = 8_usize;
        let mut positions = Vec::new();
        for row in 0..rows {
            for column in 0..count.div_ceil(rows) {
                if let Some(pos) = super::column_first_position(column, row, rows, count) { positions.push(pos); }
            }
        }
        assert_eq!(positions, vec![0, 3, 6, 1, 4, 7, 2, 5]);
    }

    #[test]
    fn enlarged_text_grows_every_layouts_rows() {
        use super::{Layout, Preferences};
        for layout in [Layout::Details, Layout::List, Layout::Cards, Layout::Grid, Layout::Columns] {
            let preferences = Preferences { layout, ..Preferences::default() };
            assert_eq!(preferences.row_height(125), preferences.row_height(100) * 1.25);
            assert_eq!(preferences.row_height(75), preferences.row_height(100));
        }
    }

    #[test]
    fn recycle_preferences_round_trip_without_changing_folder_defaults() {
        use super::{Layout, Preferences};
        let mut settings: crate::settings::Settings = toml::from_str("").unwrap();
        assert_eq!(settings.recycle_view, Preferences::default());
        let folder_default = settings.default_view;
        settings.recycle_view = toml::from_str("layout = 'cards'\nsort_by = 'size'\nsort_direction = 'Asc'").unwrap();
        assert_eq!(settings.recycle_view, Preferences { layout: Layout::Cards, sort_by: Col::Size, sort_direction: Asc, ..Preferences::default() });
        settings.recycle_view.row_size = 3;
        settings.recycle_view.grid_size = 5;
        settings.recycle_view.list_size = 4;
        let serialized = toml::to_string(&settings).unwrap();
        let restored: crate::settings::Settings = toml::from_str(&serialized).unwrap();
        assert_eq!(restored.recycle_view, settings.recycle_view);
        assert_eq!(restored.default_view, folder_default);
        assert_eq!(restored.list_item_width, settings.list_item_width);
    }

    #[test]
    fn recycle_zoom_uses_the_folder_steps_and_keeps_each_layouts_size() {
        use super::{Layout, Preferences};
        use super::GRID_SIZES;
        let mut preferences = Preferences::default();
        preferences.set_layout_size(3);
        preferences.zoom(1);
        assert_eq!(preferences.layout, Layout::List);
        preferences.set_layout_size(4);
        preferences.zoom(1);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::Grid, Some(0)));
        preferences.set_layout_size(u8::MAX);
        assert_eq!(preferences.layout_size(), Some(GRID_SIZES.len() as u8 - 1));
        preferences.zoom(-(GRID_SIZES.len() as i32));
        preferences.zoom(-1);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::List, Some(4)));
        preferences.zoom(-1);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::Details, Some(3)));
    }

    #[test]
    fn layout_wheel_changes_one_layout_per_notch_and_preserves_grid_size() {
        use super::{Layout, Preferences, WheelAction};
        let mut preferences = Preferences { layout: Layout::Grid, grid_size: 3, ..Preferences::default() };
        preferences.wheel(WheelAction::Layout, -1);
        assert_eq!(preferences.layout, Layout::Cards);
        preferences.wheel(WheelAction::Layout, 2);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::Photos, Some(3)));
        preferences.wheel(WheelAction::Layout, 1);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::Columns, None));
        preferences.wheel(WheelAction::Layout, -1);
        preferences.wheel(WheelAction::Size, -2);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::Photos, Some(1)));
        preferences.wheel(WheelAction::Zoom, 1);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::Photos, Some(2)));
        preferences.wheel(WheelAction::Layout, -1);
        assert_eq!((preferences.layout, preferences.layout_size()), (Layout::Grid, Some(2)));
    }

    #[test]
    fn photo_navigation_and_hit_testing_follow_the_drawn_rows() {
        use super::{HashMap, PhotoLayout, Rows};
        let mut items = Rows::default();
        items.push(vec![item("report.pdf", "", 0, 0), item("landscape.jpg", "", 0, 0), item("clip.mp4", "", 0, 0)]);
        let layout = PhotoLayout::new(&items, &[2, 0, 1], &HashMap::from([(1, 2.), (2, 0.5)]), 200., 100.);
        assert_eq!(layout.order, [2, 1, 0]);
        assert_eq!(layout.geometry.vertical(0, true), 1);
        assert_eq!(layout.geometry.hit(10.0..20.0, 5.0..10.0), [0]);
    }

    #[test]
    fn recycle_pictures_fit_even_at_the_smallest_row_size() {
        use super::{Layout, Preferences};
        use gpui_kit::px;
        let mut preferences = Preferences::default();
        preferences.set_layout_size(0);
        let height = preferences.row_height(100);
        assert!(preferences.picture_size(height, px(0.)) <= height);
        preferences.layout = Layout::Grid;
        preferences.set_layout_size(u8::MAX);
        let height = preferences.row_height(100);
        assert!(preferences.picture_size(height, px(796.)) < height);
        assert!(preferences.picture_size(height, px(76.)) < px(76.));
    }

    #[test]
    fn navigation_clamps_and_starts_at_the_same_end_as_folder_view() {
        use super::{PAGE_STEP, navigation_target};
        let order: Vec<_> = (0..35).collect();
        assert_eq!(navigation_target(&[], None, 1), None);
        assert_eq!(navigation_target(&order, None, 1), Some((0, 0)));
        assert_eq!(navigation_target(&order, None, -1), Some((34, 34)));
        assert_eq!(navigation_target(&order, None, isize::MIN / 2), Some((0, 0)));
        assert_eq!(navigation_target(&order, None, isize::MAX / 2), Some((34, 34)));
        assert_eq!(navigation_target(&order, Some(4), PAGE_STEP), Some((24, 24)));
        assert_eq!(navigation_target(&order, Some(24), PAGE_STEP), Some((34, 34)));
        assert_eq!(navigation_target(&order, Some(4), -PAGE_STEP), Some((0, 0)));
        assert_eq!(navigation_target(&order, Some(33), 3), Some((34, 34)));
    }

    #[test]
    fn navigation_and_shift_ranges_follow_the_filtered_sorted_order() {
        use super::{navigation_selection, navigation_target};
        use std::collections::HashSet;
        let items = [item("keep 10", "", 0, 0), item("other", "", 0, 0), item("keep 1", "", 0, 0), item("keep 2", "", 0, 0)];
        let order = arrange(&items, "keep", Col::Name, Asc);
        assert_eq!(order, [2, 3, 0]);
        assert_eq!(navigation_target(&order, Some(1), 1), Some((0, 2)));
        assert_eq!(navigation_target(&order, Some(2), 1), Some((1, 3)));
        let (selected, anchor) = navigation_selection(&order, &HashSet::from([2]), None, Some(2), 0, 2, true);
        assert_eq!(selected, HashSet::from([2, 3, 0]));
        assert_eq!(anchor, Some(2));
        let (selected, anchor) = navigation_selection(&order, &selected, anchor, Some(0), 3, -1, true);
        assert_eq!(selected, HashSet::from([2, 3]));
        assert_eq!(anchor, Some(2));
        let (selected, anchor) = navigation_selection(&order, &HashSet::new(), None, None, 2, isize::MIN / 2, true);
        assert_eq!(selected, HashSet::from([2, 3, 0]));
        assert_eq!(anchor, Some(0));
    }

    #[test]
    fn wheel_visits_all_six_layouts_and_stops_at_both_ends() {
        use super::{Layout, WheelAction};
        let layouts = [Layout::Details, Layout::List, Layout::Cards, Layout::Grid, Layout::Photos, Layout::Columns];
        let mut prefs = Preferences::default();
        for &(delta, expected) in &[(-1, Layout::Details), (1, Layout::List)] {
            prefs.wheel(WheelAction::Layout, delta);
            assert_eq!(prefs.layout, expected);
        }
        for &next in &layouts[2..] {
            prefs.wheel(WheelAction::Layout, 1);
            assert_eq!(prefs.layout, next);
        }
        prefs.wheel(WheelAction::Layout, 1);
        assert_eq!(prefs.layout, Layout::Columns);
        for &prev in layouts[..5].iter().rev() {
            prefs.wheel(WheelAction::Layout, -1);
            assert_eq!(prefs.layout, prev);
        }
    }

    #[test]
    fn size_steps_clamp_and_zoom_traverses_every_grid_size() {
        use super::{FolderView, GRID_SIZES, GridStyle, Layout, Preferences, ViewMode, step_size, zoom_layout};
        let tile = (ViewMode::Grid, GridStyle::Tiles);
        let list = (ViewMode::Grid, GridStyle::List);
        let details = (ViewMode::Details, GridStyle::Tiles);
        for (layout, (mode, style)) in [(Layout::Details, details), (Layout::List, list), (Layout::Grid, tile)] {
            let last = FolderView::size_stops(mode, style) as u8 - 1;
            assert_eq!(step_size(mode, style, 0, -1), None);
            assert_eq!(step_size(mode, style, 0, 1), Some(1));
            assert_eq!(step_size(mode, style, last, 1), None);
            assert_eq!(step_size(mode, style, u8::MAX, 1), Some(last));
            let mut preferences = Preferences { layout, ..Preferences::default() };
            preferences.set_layout_size(0);
            assert_eq!(preferences.layout_size(), Some(0));
            preferences.set_layout_size(u8::MAX);
            assert_eq!(preferences.layout_size(), Some(last));
        }
        let last = GRID_SIZES.len() as u8 - 1;
        assert_eq!(zoom_layout(details.0, details.1, 0, -1), None);
        assert_eq!(zoom_layout(details.0, details.1, 0, 1), Some((list.0, list.1, 0)));
        assert_eq!(zoom_layout(list.0, list.1, last, 1), Some((tile.0, tile.1, 0)));
        assert_eq!(zoom_layout(ViewMode::Grid, GridStyle::Cards, last, 1), Some((tile.0, tile.1, 0)));
        assert_eq!(zoom_layout(ViewMode::Grid, GridStyle::Cards, 0, -1), None);
        for size in 0..=last {
            let up = (size < last).then_some((tile.0, tile.1, size + 1));
            let down = size.checked_sub(1).map_or((list.0, list.1, 0), |size| (tile.0, tile.1, size));
            assert_eq!(zoom_layout(tile.0, tile.1, size, 1), up);
            assert_eq!(zoom_layout(tile.0, tile.1, size, -1), Some(down));
        }
        assert_eq!(zoom_layout(list.0, list.1, 0, -1), Some((details.0, details.1, 0)));
        let mut preferences = Preferences { layout: Layout::Grid, grid_size: u8::MAX, ..Preferences::default() };
        preferences.zoom(-1);
        assert_eq!(preferences.layout_size(), Some(last - 1));
    }

    fn rows(items: &[RecycleItem]) -> super::Rows {
        let mut rows = super::Rows::default();
        for batch in items.chunks(super::BATCH) {
            rows.push(batch.to_vec());
        }
        rows
    }

    fn arrange(items: &[RecycleItem], query: &str, sort_by: Col, sort_direction: SortDir) -> Vec<usize> {
        super::arrange(&rows(items), query, Preferences { sort_by, sort_direction, ..Preferences::default() })
    }

    #[test]
    fn folder_order_stays_the_same_when_reversing_the_sort() {
        let items = [item("a", "", 0, 0), RecycleItem { is_dir: true, ..item("b", "", 0, 0) }];
        for sort_direction in [Asc, Desc] {
            let preferences = Preferences { sort_by: Col::Name, sort_direction, dirs_first: true, ..Preferences::default() };
            assert_eq!(super::arrange(&rows(&items), "", preferences), [1, 0]);
            let preferences = Preferences { dirs_first: false, files_first: true, ..preferences };
            assert_eq!(super::arrange(&rows(&items), "", preferences), [0, 1]);
        }
    }

    #[test]
    fn every_sort_field_reverses_direction_with_natural_name_ties() {
        let items = [item("a 10.jpg", r"C:\Pictures", 100, 5), item("a 2.jpg", r"C:\Pictures", 100, 5), item("z.mp4", r"D:\Videos", 200, 10)];
        for col in [Col::Name, Col::Location, Col::Deleted, Col::Size, Col::Type] {
            assert_eq!(arrange(&items, "", col, Asc), vec![1, 0, 2]);
            assert_eq!(arrange(&items, "", col, Desc), vec![2, 0, 1]);
        }
    }

    #[test]
    fn type_sort_uses_the_stored_extension_even_when_the_name_hides_it() {
        let items = [
            RecycleItem { parsing_path: r"C:\$Recycle.Bin\$RPHOTO.JPG".into(), ..item("z", "", 0, 0) },
            RecycleItem { parsing_path: r"C:\$Recycle.Bin\$RREPORT.PDF".into(), ..item("a", "", 0, 0) },
        ];
        assert_eq!(arrange(&items, "", Col::Type, Asc), [0, 1]);
        assert_eq!(arrange(&items, "", Col::Type, Desc), [1, 0]);
    }

    #[test]
    fn a_deleted_pdf_uses_its_stored_copy_and_respects_the_list_thumbnail_switch() {
        use super::{Layout, Settings, thumbnail_entry};
        let pdf = RecycleItem { parsing_path: r"C:\$Recycle.Bin\$RREPORT.PDF".into(), ..item("report", r"D:\Docs", 0, 0) };
        let mut settings = Settings::default();
        settings.show_thumbnails = true;
        settings.list_thumbnails = true;
        for layout in [Layout::Details, Layout::List, Layout::Cards, Layout::Grid, Layout::Photos] {
            let (dir, entry) = thumbnail_entry(&pdf, layout, &settings).unwrap();
            assert_eq!(dir, std::path::Path::new(r"C:\$Recycle.Bin"));
            assert_eq!(&*entry.name, "$RREPORT.PDF");
        }
        settings.list_thumbnails = false;
        assert!(thumbnail_entry(&pdf, Layout::List, &settings).is_none());
        assert!(thumbnail_entry(&pdf, Layout::Details, &settings).is_some());
        settings.show_thumbnails = false;
        assert!(thumbnail_entry(&pdf, Layout::Details, &settings).is_none());
    }

    #[test]
    fn the_list_sorts_by_a_column_and_filters_by_name_or_location() {
        let items = [item("rapor 10.pdf", r"C:\Belgeler", 300, 5), item("Rapor 2.pdf", r"D:\İş", 100, 50), item("foto.jpg", r"C:\Resimler", 200, 500)];
        assert_eq!(arrange(&items, "", Col::Deleted, Desc), vec![0, 2, 1]);
        assert_eq!(arrange(&items, "", Col::Size, Asc), vec![0, 1, 2]);
        // names the natural way: 2 before 10, whatever the case
        assert_eq!(arrange(&items, "", Col::Name, Asc), vec![2, 1, 0]);
        assert_eq!(arrange(&items, "", Col::Location, Asc), vec![0, 2, 1]);
        assert_eq!(arrange(&items, "RAPOR", Col::Name, Asc), vec![1, 0]);
        // (the Turkish dotted İ of the location)
        assert_eq!(arrange(&items, "iş", Col::Name, Asc), vec![1]);
        assert!(arrange(&items, "yok", Col::Name, Asc).is_empty());
    }
}

/// "Empty the Recycle Bin?": our dialog, so the bin's button, the sidebar menu and the Desktop's icon ask the same way and none of them
/// shows Windows' progress window (issue 870). `on_yes` runs when the user agrees.
pub(crate) fn confirm_empty(window: &mut Window, cx: &mut App, on_yes: impl Fn(&mut App) + 'static) {
    let on_yes = std::rc::Rc::new(on_yes);
    crate::prompt::show(
        t!("Geri Dönüşüm Kutusu boşaltılsın mı?"),
        Some(t!("Kutudaki tüm öğeler kalıcı olarak silinecek. Bu geri alınamaz.").to_string()),
        None,
        vec![
            crate::prompt::Button::new(t!("Boşalt"), crate::prompt::Kind::Danger, move |_, _, cx| {
                on_yes(cx);
                Ok(())
            }),
            crate::prompt::Button::cancel(),
        ],
        window,
        cx,
    );
}
