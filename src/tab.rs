//! Folder tab: expandable tree list + grid views, filter, and sort.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

use crate::config::Config;
use crate::dnd;
use crate::git_status::{self, GitDecor};
use crate::search;
use crate::sync_status::{self, SyncFileState};
use crate::thumbnails;
use crate::util::{
    self, can_write, content_type_description, display_name, format_mtime, format_size,
    icon_for_info, is_directory, is_hidden, is_symlink, listing_attributes, title_for_location,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    List,
    Grid,
}

pub struct FolderTab {
    pub root: gtk::Box,
    pub title: RefCell<String>,
    directory: gtk::DirectoryList,
    filter: gtk::CustomFilter,
    sorter: gtk::CustomSorter,
    /// Flat sorted model lives inside tree + grid selections (not stored).
    tree_selection: gtk::MultiSelection,
    grid_selection: gtk::MultiSelection,
    /// Anchor for Shift+click ranges (list / grid).
    tree_anchor: Rc<RefCell<Option<u32>>>,
    grid_anchor: Rc<RefCell<Option<u32>>>,
    stack: gtk::Stack,
    pub list_view: gtk::ColumnView,
    pub grid_view: gtk::GridView,
    status: gtk::Label,
    location: RefCell<gio::File>,
    history: RefCell<Vec<gio::File>>,
    history_index: RefCell<usize>,
    search_query: RefCell<String>,
    show_hidden: RefCell<bool>,
    sort_by: RefCell<String>,
    sort_folders_first: RefCell<bool>,
    sort_reversed: RefCell<bool>,
    view_mode: RefCell<ViewMode>,
    single_click: RefCell<bool>,
    icon_size: Rc<RefCell<i32>>,
    /// Shared with TreeListModel create_func for nested folders.
    tree_show_hidden: Rc<RefCell<bool>>,
    tree_search_query: Rc<RefCell<String>>,
    /// Child-directory filters so search/hidden updates re-evaluate expanded rows.
    child_filters: Rc<RefCell<Vec<gtk::CustomFilter>>>,
    /// Child-directory sorters so header / menu sort updates expanded folders.
    child_sorters: Rc<RefCell<Vec<gtk::CustomSorter>>>,
    tree_sort_by: Rc<RefCell<String>>,
    tree_sort_folders_first: Rc<RefCell<bool>>,
    tree_sort_reversed: Rc<RefCell<bool>>,
    /// True while we sync ColumnView header arrows from code (not a user click).
    sort_header_guard: Rc<Cell<bool>>,
    on_open: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    /// Middle-click: folders → new tab; files → default app (caller decides).
    on_middle: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    on_location: RefCell<Option<Rc<dyn Fn(gio::File)>>>,
    on_context: Rc<RefCell<Option<Rc<dyn Fn(Option<Vec<PathBuf>>, gtk::Widget, f64, f64)>>>>,
    on_sort: Rc<RefCell<Option<Rc<dyn Fn(String, bool)>>>>,
    /// Ghost FileInfo rows for deleted sync paths (when Show deleted is on).
    ghost_store: gio::ListStore,
    /// Recursive filename search hits (flat list under the browse models).
    search_store: gio::ListStore,
    /// Non-zero query → browsing list is hidden; only search_store shows.
    searching: Cell<bool>,
    search_gen: Arc<AtomicU64>,
    git_gen: Arc<AtomicU64>,
    git_debounce: Rc<Cell<u64>>,
    show_deleted: RefCell<bool>,
    /// Keeps FlattenListModel's parent list alive.
    _model_list: gio::ListStore,
}

impl FolderTab {
    pub fn new(config: &Config, start: Option<gio::File>) -> Rc<Self> {
        let start_file = start.unwrap_or_else(|| gio::File::for_path(util::home_dir()));

        let directory = gtk::DirectoryList::new(
            Some(listing_attributes(is_network_file(&start_file))),
            Some(&start_file),
        );
        directory.set_monitored(!is_network_file(&start_file));

        let show_hidden_rc = Rc::new(RefCell::new(config.view.show_hidden));
        let search_query_rc = Rc::new(RefCell::new(String::new()));
        let child_filters: Rc<RefCell<Vec<gtk::CustomFilter>>> = Rc::new(RefCell::new(Vec::new()));
        let child_sorters: Rc<RefCell<Vec<gtk::CustomSorter>>> = Rc::new(RefCell::new(Vec::new()));
        let sort_by_rc = Rc::new(RefCell::new(config.view.sort_by.clone()));
        let sort_folders_first_rc = Rc::new(RefCell::new(config.view.sort_folders_first));
        let sort_reversed_rc = Rc::new(RefCell::new(config.view.sort_reversed));

        let filter = {
            let show_hidden = Rc::clone(&show_hidden_rc);
            let query = Rc::clone(&search_query_rc);
            // When recursive search is active the directory listing is hidden
            // (results live in search_store). The `searching` flag is set on the
            // tab after construction — filter reads query emptiness as a stand-in
            // until then; reinstall_filter refreshes when searching flips.
            gtk::CustomFilter::new(move |obj| {
                let q = query.borrow();
                // Non-empty query → hide directory listing (search_store shows hits).
                if !q.trim().is_empty() {
                    return false;
                }
                file_info_visible(obj, *show_hidden.borrow(), "")
            })
        };
        let filter_model = gtk::FilterListModel::new(Some(directory.clone()), Some(filter.clone()));

        let ghost_store = gio::ListStore::new::<gio::FileInfo>();
        let search_store = gio::ListStore::new::<gio::FileInfo>();
        let model_list = gio::ListStore::with_type(gio::ListModel::static_type());
        model_list.append(&filter_model);
        model_list.append(&ghost_store);
        model_list.append(&search_store);
        let flattened = gtk::FlattenListModel::new(Some(model_list.clone()));

        let sorter = gtk::CustomSorter::new(|_a, _b| gtk::Ordering::Equal);
        let flat_model = gtk::SortListModel::new(Some(flattened), Some(sorter.clone()));
        flat_model.set_incremental(true);

        let tree_model = {
            let show_hidden = Rc::clone(&show_hidden_rc);
            let sort_by = Rc::clone(&sort_by_rc);
            let sort_folders_first = Rc::clone(&sort_folders_first_rc);
            let sort_reversed = Rc::clone(&sort_reversed_rc);
            let child_filters = Rc::clone(&child_filters);
            let child_sorters = Rc::clone(&child_sorters);
            gtk::TreeListModel::new(flat_model.clone(), false, false, move |obj| {
                let Some(info) = obj.downcast_ref::<gio::FileInfo>() else {
                    return None;
                };
                if !is_directory(info) {
                    return None;
                }
                // Deleted ghosts have no on-disk children; open via navigate instead.
                if sync_status::is_deleted_file_info(info) {
                    return None;
                }
                let file = file_from_info(info)?;
                // A child DirectoryList would open another SFTP listing per folder.
                if is_network_file(&file) {
                    return None;
                }
                Some(make_child_model(
                    &file,
                    Rc::clone(&show_hidden),
                    Rc::clone(&sort_by),
                    Rc::clone(&sort_folders_first),
                    Rc::clone(&sort_reversed),
                    Rc::clone(&child_filters),
                    Rc::clone(&child_sorters),
                ))
            })
        };

        let tree_selection = gtk::MultiSelection::new(Some(tree_model));
        let grid_selection = gtk::MultiSelection::new(Some(flat_model.clone()));
        let tree_anchor = Rc::new(RefCell::new(None));
        let grid_anchor = Rc::new(RefCell::new(None));

        let on_open: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>> = Rc::new(RefCell::new(None));
        let on_middle: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>> =
            Rc::new(RefCell::new(None));
        let on_context: Rc<
            RefCell<Option<Rc<dyn Fn(Option<Vec<PathBuf>>, gtk::Widget, f64, f64)>>>,
        > = Rc::new(RefCell::new(None));
        let on_refresh: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));

        let icon_size = Rc::new(RefCell::new(config.view.icon_size));

        let list_view = build_tree_column_view(
            &tree_selection,
            Rc::clone(&tree_anchor),
            Rc::clone(&on_open),
            Rc::clone(&on_middle),
            Rc::clone(&on_context),
            Rc::clone(&on_refresh),
        );
        let grid_view = build_grid_view(
            &grid_selection,
            Rc::clone(&grid_anchor),
            Rc::clone(&icon_size),
            Rc::clone(&on_open),
            Rc::clone(&on_middle),
            Rc::clone(&on_context),
            Rc::clone(&on_refresh),
        );

        list_view.set_single_click_activate(false);
        grid_view.set_single_click_activate(false);
        list_view.set_enable_rubberband(false);
        grid_view.set_enable_rubberband(false);

        let list_scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&list_view)
            .build();
        list_scroll.add_css_class("files-view");
        let grid_scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&grid_view)
            .build();
        grid_scroll.add_css_class("files-view");

        let stack = gtk::Stack::new();
        stack.add_css_class("files-view");
        stack.add_named(&list_scroll, Some("list"));
        stack.add_named(&grid_scroll, Some("grid"));

        let mode = if config.is_grid() {
            ViewMode::Grid
        } else {
            ViewMode::List
        };
        stack.set_visible_child_name(if mode == ViewMode::Grid {
            "grid"
        } else {
            "list"
        });

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.add_css_class("dim-label");
        status.set_margin_start(8);
        status.set_margin_end(8);
        status.set_margin_top(2);
        status.set_margin_bottom(2);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&stack);
        root.append(&status);

        let tab = Rc::new(Self {
            root,
            title: RefCell::new(title_for_location(&start_file)),
            directory,
            filter,
            sorter,
            tree_selection,
            grid_selection,
            tree_anchor,
            grid_anchor,
            stack,
            list_view,
            grid_view,
            status,
            location: RefCell::new(start_file.clone()),
            history: RefCell::new(vec![start_file]),
            history_index: RefCell::new(0),
            search_query: RefCell::new(String::new()),
            show_hidden: RefCell::new(config.view.show_hidden),
            sort_by: RefCell::new(config.view.sort_by.clone()),
            sort_folders_first: RefCell::new(config.view.sort_folders_first),
            sort_reversed: RefCell::new(config.view.sort_reversed),
            view_mode: RefCell::new(mode),
            single_click: RefCell::new(config.behavior.single_click),
            icon_size,
            tree_show_hidden: show_hidden_rc,
            tree_search_query: search_query_rc,
            child_filters,
            child_sorters,
            tree_sort_by: sort_by_rc,
            tree_sort_folders_first: sort_folders_first_rc,
            tree_sort_reversed: sort_reversed_rc,
            sort_header_guard: Rc::new(Cell::new(false)),
            on_open,
            on_middle,
            on_location: RefCell::new(None),
            on_context,
            on_sort: Rc::new(RefCell::new(None)),
            ghost_store,
            search_store,
            searching: Cell::new(false),
            search_gen: Arc::new(AtomicU64::new(0)),
            git_gen: Arc::new(AtomicU64::new(0)),
            git_debounce: Rc::new(Cell::new(0)),
            show_deleted: RefCell::new(false),
            _model_list: model_list,
        });

        tab.reinstall_filter();
        tab.reinstall_sorter();
        attach_column_header_sorters(&tab.list_view);
        tab.sync_sort_headers();
        {
            let tab2 = Rc::clone(&tab);
            if let Some(sorter) = tab.list_view.sorter() {
                sorter.connect_changed(move |s, _| {
                    if tab2.sort_header_guard.get() {
                        return;
                    }
                    let Some(cvs) = s.downcast_ref::<gtk::ColumnViewSorter>() else {
                        return;
                    };
                    let Some(col) = cvs.primary_sort_column() else {
                        return;
                    };
                    let Some(title) = col.title() else {
                        return;
                    };
                    let Some(key) = sort_key_from_column_title(&title) else {
                        return;
                    };
                    let reversed = cvs.primary_sort_order() == gtk::SortType::Descending;
                    let folders = *tab2.sort_folders_first.borrow();
                    tab2.apply_sort(key, folders, reversed, false);
                });
            }
        }
        // Clicks are wired per-row in the factories; keep activate as Enter-key backup.
        tab.bind_activation();
        tab.bind_selection_changed();
        tab.refresh_sync_ui();
        tab.update_status();

        {
            let tab2 = Rc::clone(&tab);
            *on_refresh.borrow_mut() = Some(Rc::new(move || tab2.refresh()));
        }

        // Drop onto empty space in the current folder view.
        {
            let tab2 = Rc::clone(&tab);
            dnd::attach_drop_target(&list_scroll, move || tab2.location_path(), {
                let tab2 = Rc::clone(&tab);
                move || tab2.refresh()
            });
        }
        {
            let tab2 = Rc::clone(&tab);
            dnd::attach_drop_target(&grid_scroll, move || tab2.location_path(), {
                let tab2 = Rc::clone(&tab);
                move || tab2.refresh()
            });
        }

        // Right-click empty view space → background menu (New Folder, Paste, …).
        // Row gestures Claim button-3, so this only runs off-item. Attach to both
        // the scrolled window and the view so blank areas still receive clicks.
        attach_empty_context_menu(&list_scroll, &tab);
        attach_empty_context_menu(&grid_scroll, &tab);
        attach_empty_context_menu(&tab.list_view, &tab);
        attach_empty_context_menu(&tab.grid_view, &tab);

        {
            let tab2 = Rc::clone(&tab);
            tab.directory
                .connect_notify_local(Some("loading"), move |_, _| {
                    tab2.update_status();
                });
        }

        {
            let tab2 = Rc::clone(&tab);
            tab.directory.connect_items_changed(move |_, _, _, _| {
                let n = tab2.git_debounce.get() + 1;
                tab2.git_debounce.set(n);
                let tab3 = Rc::clone(&tab2);
                glib::timeout_add_local_once(std::time::Duration::from_millis(400), move || {
                    if tab3.git_debounce.get() != n {
                        return;
                    }
                    if let Some(path) = tab3.location_path() {
                        git_status::invalidate_under(&path);
                    }
                    tab3.refresh_git_status();
                });
            });
        }

        tab.start_git_scan(true, false);
        tab
    }

    pub fn set_on_open<F: Fn(gio::File, bool) + 'static>(&self, f: F) {
        *self.on_open.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_middle<F: Fn(gio::File, bool) + 'static>(&self, f: F) {
        *self.on_middle.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_location<F: Fn(gio::File) + 'static>(&self, f: F) {
        *self.on_location.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_context<F: Fn(Option<Vec<PathBuf>>, gtk::Widget, f64, f64) + 'static>(
        &self,
        f: F,
    ) {
        *self.on_context.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_sort<F: Fn(String, bool) + 'static>(&self, f: F) {
        *self.on_sort.borrow_mut() = Some(Rc::new(f));
    }

    pub fn location(&self) -> gio::File {
        self.location.borrow().clone()
    }

    pub fn location_path(&self) -> Option<PathBuf> {
        self.location.borrow().path()
    }

    pub fn is_trash(&self) -> bool {
        util::is_trash_location(&self.location.borrow())
    }

    pub fn is_recent(&self) -> bool {
        util::is_recent_location(&self.location.borrow())
    }

    pub fn is_bookmarks(&self) -> bool {
        util::is_bookmarks_location(&self.location.borrow())
    }

    pub fn navigate(&self, file: gio::File, push_history: bool) {
        // Skip reload when already here (sidebar may fire selected + activated).
        if util::is_virtual_places_location(&file) && self.location.borrow().uri() == file.uri() {
            self.rebuild_virtual_places_list(&file);
            if let Some(cb) = self.on_location.borrow().as_ref() {
                cb(file);
            }
            self.update_status();
            return;
        }
        if let (Some(cur), Some(next)) = (self.location.borrow().path(), file.path()) {
            let cur_c = cur.canonicalize().unwrap_or(cur);
            let next_c = next.canonicalize().unwrap_or(next);
            if cur_c == next_c
                && !util::is_trash_location(&file)
                && !util::is_trash_location(&self.location.borrow())
            {
                if let Some(cb) = self.on_location.borrow().as_ref() {
                    cb(file);
                }
                return;
            }
        }

        if push_history {
            let mut hist = self.history.borrow_mut();
            let mut idx = self.history_index.borrow_mut();
            hist.truncate(*idx + 1);
            hist.push(file.clone());
            *idx = hist.len() - 1;
        }
        *self.location.borrow_mut() = file.clone();
        *self.title.borrow_mut() = title_for_location(&file);
        // Leave recursive search results behind when changing folders.
        self.clear_search();
        thumbnails::bump_generation();
        // Clear then set: TreeListModel can keep showing the previous folder when
        // DirectoryList.set_file is called with only the new location (sidebar
        // Recent / Home clicks updated the terminal via on_location but not the list).
        // Pause the GFileMonitor while swapping — same race as refresh().
        self.directory.set_monitored(false);
        self.directory.set_file(None::<&gio::File>);
        if util::is_virtual_places_location(&file) {
            // Virtual Recent / Bookmarks — populate ghost_store; leave DirectoryList empty.
            self.rebuild_virtual_places_list(&file);
        } else {
            self.ghost_store.remove_all();
            apply_listing_mode(&self.directory, &file);
            self.directory.set_file(Some(&file));
            self.directory.set_monitored(!is_network_file(&file));
        }
        self.tree_selection.unselect_all();
        self.grid_selection.unselect_all();
        *self.tree_anchor.borrow_mut() = None;
        *self.grid_anchor.borrow_mut() = None;
        if let Some(cb) = self.on_location.borrow().as_ref() {
            cb(file);
        }
        if !util::is_virtual_places_location(&self.location.borrow()) {
            self.refresh_sync_ui();
        }
        self.update_status();
        self.start_git_scan(true, false);
    }

    /// Fill the main panel from places.toml (Recent or Bookmarks).
    fn rebuild_virtual_places_list(&self, file: &gio::File) {
        self.ghost_store.remove_all();
        if util::is_recent_location(file) {
            for path in crate::places::load().recent_folders {
                if let Some(info) = crate::places::file_info_for_recent_folder(&path) {
                    self.ghost_store.append(&info);
                }
            }
        } else if util::is_bookmarks_location(file) {
            for bm in crate::places::load_bookmarks() {
                if let Some(info) = crate::places::file_info_for_bookmark(&bm) {
                    self.ghost_store.append(&info);
                }
            }
        }
    }

    pub fn show_deleted(&self) -> bool {
        *self.show_deleted.borrow()
    }

    pub fn set_show_deleted(&self, show: bool) {
        *self.show_deleted.borrow_mut() = show;
        self.refresh_sync_ui();
    }

    /// Refresh ghost deleted rows and force emblem/column rebinds.
    pub fn refresh_sync_ui(&self) {
        self.rebuild_sync_ghosts();
        self.filter.changed(gtk::FilterChange::Different);
        self.list_view.queue_draw();
        self.grid_view.queue_draw();
    }

    /// Rebind / restyle rows after cut/copy so Cut items pick up (or drop) transparency.
    pub fn refresh_clipboard_ui(&self) {
        // Filter/sorter "changed" alone does not rebind rows that stay in the
        // model — walk visible file rows and apply clipboard-cut from file-target.
        restyle_cut_rows(self.list_view.upcast_ref());
        restyle_cut_rows(self.grid_view.upcast_ref());
        self.list_view.queue_draw();
        self.grid_view.queue_draw();
    }

    fn restyle_git_ui(&self) {
        restyle_git_rows(self.list_view.upcast_ref());
        restyle_git_rows(self.grid_view.upcast_ref());
        self.list_view.queue_draw();
        self.grid_view.queue_draw();
    }

    fn spawn_git_scan(&self, gen: u64, discover: bool, force: bool) {
        if !git_status::colors_enabled() {
            self.restyle_git_ui();
            return;
        }
        let latest = Arc::clone(&self.git_gen);
        let list = self.list_view.clone();
        let grid = self.grid_view.clone();
        let Some(cwd) = self.location_path() else {
            self.restyle_git_ui();
            return;
        };
        if util::is_trash_location(&self.location.borrow())
            || is_network_file(&self.location.borrow())
        {
            self.restyle_git_ui();
            return;
        }
        git_status::request_scan(cwd, gen, latest, discover, force, move || {
            restyle_git_rows(list.upcast_ref());
            restyle_git_rows(grid.upcast_ref());
            list.queue_draw();
            grid.queue_draw();
        });
    }

    fn start_git_scan(&self, discover: bool, force: bool) {
        if !git_status::colors_enabled() {
            self.restyle_git_ui();
            return;
        }
        let gen = self.git_gen.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        self.spawn_git_scan(gen, discover, force);
    }

    /// Paint or clear git name colors after the header switch changes.
    pub fn apply_git_colors(&self, on: bool) {
        if on {
            self.start_git_scan(true, true);
        } else {
            self.git_gen.fetch_add(1, AtomicOrdering::Relaxed);
            self.restyle_git_ui();
        }
    }

    /// Re-run porcelain for known repos without cancelling an in-flight discover.
    fn refresh_git_status(&self) {
        let gen = self.git_gen.load(AtomicOrdering::Relaxed);
        self.spawn_git_scan(gen, false, false);
    }

    fn rebuild_sync_ghosts(&self) {
        // Recent / Bookmarks views own ghost_store for the folder list.
        if util::is_virtual_places_location(&self.location.borrow()) {
            return;
        }
        self.ghost_store.remove_all();
        // Don't mix tombstones into recursive search results.
        if self.searching.get() || !self.search_query.borrow().is_empty() {
            return;
        }
        if !*self.show_deleted.borrow() {
            return;
        }
        let Some(dir) = self.location_path() else {
            return;
        };
        let Some((root, dir_rel)) = sync_status::path_under_sync_root(&dir) else {
            return;
        };
        // path_under_sync_root on the directory itself yields rel of that dir.
        let Some(status) = sync_status::load_client_status() else {
            return;
        };
        let existing: std::collections::HashSet<String> = {
            let mut set = std::collections::HashSet::new();
            let n = self.directory.n_items();
            for i in 0..n {
                if let Some(info) = self.directory.item(i).and_downcast::<gio::FileInfo>() {
                    set.insert(display_name(&info));
                }
            }
            set
        };
        for tomb in sync_status::tombstones_in_dir(&status, &dir_rel) {
            let name = Path::new(&tomb.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| tomb.path.clone());
            if existing.contains(&name) {
                continue;
            }
            let is_dir = sync_status::tombstone_looks_like_dir(&status, &tomb.path);
            let info = sync_status::make_deleted_file_info(&root, &tomb.path, tomb.ts, is_dir);
            self.ghost_store.append(&info);
        }
    }

    pub fn navigate_path(&self, path: &Path, push_history: bool) {
        if util::is_trash_path(path) {
            self.navigate(util::trash_file(), push_history);
        } else if util::is_recent_path(path) {
            self.navigate(util::recent_file(), push_history);
        } else if util::is_bookmarks_path(path) {
            self.navigate(util::bookmarks_file(), push_history);
        } else {
            self.navigate(gio::File::for_path(path), push_history);
        }
    }

    pub fn go_back(&self) -> bool {
        let idx = *self.history_index.borrow();
        if idx == 0 {
            return false;
        }
        *self.history_index.borrow_mut() = idx - 1;
        let file = self.history.borrow()[idx - 1].clone();
        self.navigate(file, false);
        true
    }

    pub fn go_forward(&self) -> bool {
        let idx = *self.history_index.borrow();
        let len = self.history.borrow().len();
        if idx + 1 >= len {
            return false;
        }
        *self.history_index.borrow_mut() = idx + 1;
        let file = self.history.borrow()[idx + 1].clone();
        self.navigate(file, false);
        true
    }

    pub fn go_up(&self) -> bool {
        let loc = self.location();
        if util::is_virtual_places_location(&loc) || util::is_trash_location(&loc) {
            return false;
        }
        if let Some(parent) = loc.parent() {
            self.navigate(parent, true);
            true
        } else {
            false
        }
    }

    pub fn can_back(&self) -> bool {
        *self.history_index.borrow() > 0
    }

    pub fn can_forward(&self) -> bool {
        *self.history_index.borrow() + 1 < self.history.borrow().len()
    }

    pub fn set_view_mode(&self, mode: ViewMode) {
        *self.view_mode.borrow_mut() = mode;
        self.stack
            .set_visible_child_name(if mode == ViewMode::Grid {
                "grid"
            } else {
                "list"
            });
    }

    pub fn toggle_view_mode(&self) {
        let next = if *self.view_mode.borrow() == ViewMode::List {
            ViewMode::Grid
        } else {
            ViewMode::List
        };
        self.set_view_mode(next);
    }

    pub fn view_mode(&self) -> ViewMode {
        *self.view_mode.borrow()
    }

    pub fn set_show_hidden(&self, show: bool) {
        *self.show_hidden.borrow_mut() = show;
        *self.tree_show_hidden.borrow_mut() = show;
        self.reinstall_filter();
        self.update_status();
    }

    pub fn show_hidden(&self) -> bool {
        *self.show_hidden.borrow()
    }

    pub fn set_search_query(
        self: &Rc<Self>,
        q: String,
        on_status: impl Fn(Option<String>) + 'static,
    ) {
        let q = q.trim().to_string();
        *self.search_query.borrow_mut() = q.clone();
        *self.tree_search_query.borrow_mut() = q.clone();

        let gen = self.search_gen.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        self.search_store.remove_all();

        if q.is_empty() {
            self.searching.set(false);
            self.reinstall_filter();
            on_status(None);
            self.update_status();
            return;
        }

        self.searching.set(true);
        self.reinstall_filter();
        on_status(Some("Searching…".into()));
        self.status.set_text("Searching…");

        let Some(root) = self.location_path() else {
            on_status(Some("No folder to search".into()));
            return;
        };
        if util::is_trash_location(&self.location.borrow()) {
            on_status(Some("Search is not available in Trash".into()));
            self.status.set_text("Search is not available in Trash");
            return;
        }
        if util::is_recent_location(&self.location.borrow()) {
            on_status(Some("Search is not available in Recent".into()));
            self.status.set_text("Search is not available in Recent");
            return;
        }
        if util::is_bookmarks_location(&self.location.borrow()) {
            on_status(Some("Search is not available in Bookmarks".into()));
            self.status.set_text("Search is not available in Bookmarks");
            return;
        }

        let show_hidden = *self.show_hidden.borrow();
        let tab = Rc::clone(self);
        let on_status = Rc::new(on_status);
        let root_for_info = root.clone();
        search::search_names_async(
            root,
            q,
            show_hidden,
            gen,
            Arc::clone(&self.search_gen),
            move |done_gen, hits| {
                if tab.search_gen.load(AtomicOrdering::Relaxed) != done_gen {
                    return;
                }
                tab.search_store.remove_all();
                let total = hits.len();
                for path in hits {
                    if let Some(info) = search::file_info_for_search_hit(&root_for_info, &path) {
                        tab.search_store.append(&info);
                    }
                }
                let msg = if total == 0 {
                    "No matches".to_string()
                } else if total >= search::MAX_NAME_HITS {
                    format!("{total}+ matches (truncated)")
                } else {
                    format!("{total} match{}", if total == 1 { "" } else { "es" })
                };
                on_status(Some(msg.clone()));
                tab.status.set_text(&msg);
            },
        );
    }

    /// Clear recursive search (e.g. when navigating to another folder).
    pub fn clear_search(&self) {
        if self.search_query.borrow().is_empty() && !self.searching.get() {
            return;
        }
        self.search_gen.fetch_add(1, AtomicOrdering::Relaxed);
        *self.search_query.borrow_mut() = String::new();
        *self.tree_search_query.borrow_mut() = String::new();
        self.searching.set(false);
        self.search_store.remove_all();
        self.reinstall_filter();
        self.update_status();
    }

    pub fn set_sort(&self, by: &str, folders_first: bool, reversed: bool) {
        self.apply_sort(by, folders_first, reversed, true);
    }

    pub fn sort_by(&self) -> String {
        self.sort_by.borrow().clone()
    }

    pub fn sort_reversed(&self) -> bool {
        *self.sort_reversed.borrow()
    }

    fn apply_sort(&self, by: &str, folders_first: bool, reversed: bool, sync_headers: bool) {
        *self.sort_by.borrow_mut() = by.to_string();
        *self.sort_folders_first.borrow_mut() = folders_first;
        *self.sort_reversed.borrow_mut() = reversed;
        *self.tree_sort_by.borrow_mut() = by.to_string();
        *self.tree_sort_folders_first.borrow_mut() = folders_first;
        *self.tree_sort_reversed.borrow_mut() = reversed;
        self.reinstall_sorter();
        if let Some(cb) = self.on_sort.borrow().as_ref() {
            cb(by.to_string(), reversed);
        }
        if sync_headers {
            self.sync_sort_headers();
        }
    }

    fn sync_sort_headers(&self) {
        self.sort_header_guard.set(true);
        sync_column_view_sort(
            &self.list_view,
            self.sort_by.borrow().as_str(),
            *self.sort_reversed.borrow(),
        );
        self.sort_header_guard.set(false);
    }

    pub fn set_icon_size(&self, size: i32) {
        *self.icon_size.borrow_mut() = size;
        // Rebind visible grid items with the new size.
        self.refresh();
    }

    pub fn icon_size(&self) -> i32 {
        *self.icon_size.borrow()
    }

    pub fn apply_config(&self, config: &Config) {
        *self.single_click.borrow_mut() = config.behavior.single_click;
        self.set_show_hidden(config.view.show_hidden);
        self.set_sort(
            &config.view.sort_by,
            config.view.sort_folders_first,
            config.view.sort_reversed,
        );
        self.set_icon_size(config.view.icon_size);
        self.set_view_mode(if config.is_grid() {
            ViewMode::Grid
        } else {
            ViewMode::List
        });
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        match *self.view_mode.borrow() {
            ViewMode::List => selected_paths_tree(&self.tree_selection),
            ViewMode::Grid => selected_paths_flat(&self.grid_selection, &self.location.borrow()),
        }
    }

    pub fn select_all(&self) {
        match *self.view_mode.borrow() {
            ViewMode::List => {
                self.tree_selection.select_all();
            }
            ViewMode::Grid => {
                self.grid_selection.select_all();
            }
        }
    }

    /// Navigate to the file’s parent folder and select it when the listing loads.
    pub fn reveal_path(self: &Rc<Self>, path: &Path) {
        let Some(parent) = path.parent() else {
            return;
        };
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
        else {
            return;
        };
        let already_there = self.location_path().as_ref().is_some_and(|p| p == parent);
        if !already_there {
            self.navigate_path(parent, true);
        }
        let tab = Rc::clone(self);
        let target = path.to_path_buf();
        let mut attempts = 0u32;
        glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
            attempts += 1;
            if tab.try_select_name(&name, Some(&target)) || attempts >= 40 {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn try_select_name(&self, name: &str, full_path: Option<&Path>) -> bool {
        match *self.view_mode.borrow() {
            ViewMode::List => {
                let n = self.tree_selection.n_items();
                for i in 0..n {
                    let Some(item) = self.tree_selection.item(i) else {
                        continue;
                    };
                    let Some(info) = info_from_selection_item(&item) else {
                        continue;
                    };
                    if display_name(&info) != name {
                        continue;
                    }
                    if let Some(want) = full_path {
                        if let Some(file) = resolve_file(&info, None) {
                            if file.path().as_deref() != Some(want) {
                                continue;
                            }
                        }
                    }
                    self.tree_selection.unselect_all();
                    self.tree_selection.select_item(i, true);
                    *self.tree_anchor.borrow_mut() = Some(i);
                    return true;
                }
                false
            }
            ViewMode::Grid => {
                let n = self.grid_selection.n_items();
                let loc = self.location.borrow().clone();
                for i in 0..n {
                    let Some(info) = self.grid_selection.item(i).and_downcast::<gio::FileInfo>()
                    else {
                        continue;
                    };
                    if display_name(&info) != name {
                        continue;
                    }
                    if let Some(want) = full_path {
                        if let Some(file) = resolve_file(&info, Some(&loc)) {
                            if file.path().as_deref() != Some(want) {
                                continue;
                            }
                        }
                    }
                    self.grid_selection.unselect_all();
                    self.grid_selection.select_item(i, true);
                    *self.grid_anchor.borrow_mut() = Some(i);
                    return true;
                }
                false
            }
        }
    }

    pub fn refresh(&self) {
        thumbnails::bump_generation();
        let file = self.location();
        if util::is_virtual_places_location(&file) {
            self.rebuild_virtual_places_list(&file);
            self.update_status();
            return;
        }
        // Pause the GFileMonitor while swapping the model. Otherwise a rename's
        // CREATED event races the new enumerator and the same file shows twice
        // until the next refresh. set_file(None) is still required — setting
        // the same location is a no-op on DirectoryList.
        self.directory.set_monitored(false);
        self.directory.set_file(None::<&gio::File>);
        apply_listing_mode(&self.directory, &file);
        self.directory.set_file(Some(&file));
        self.directory.set_monitored(!is_network_file(&file));
        self.refresh_sync_ui();
        self.update_status();
        if let Some(path) = self.location_path() {
            git_status::invalidate_under(&path);
        }
        self.start_git_scan(true, true);
    }

    pub fn pause_directory_monitor(&self) {
        self.directory.set_monitored(false);
    }

    pub fn resume_directory_monitor(&self) {
        if is_network_file(&self.location()) {
            return;
        }
        self.directory.set_monitored(true);
    }

    /// Reload after a modal / file-op finishes. Idle is too soon — ColumnView
    /// and TreeExpander are still tearing down and that crashes GTK.
    pub fn schedule_reload(self: &Rc<Self>) {
        let tab = Rc::clone(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(150), move || {
            tab.refresh();
        });
    }

    /// Focus the visible file view (list or grid). Used after tab switches so
    /// keyboard shortcuts are not trapped by the terminal after cwd sync.
    pub fn grab_files_focus(&self) {
        match *self.view_mode.borrow() {
            ViewMode::List => {
                self.list_view.set_can_focus(true);
                self.list_view.grab_focus();
            }
            ViewMode::Grid => {
                self.grid_view.set_can_focus(true);
                self.grid_view.grab_focus();
            }
        }
    }

    fn reinstall_filter(&self) {
        self.filter.changed(gtk::FilterChange::Different);
        for f in self.child_filters.borrow().iter() {
            f.changed(gtk::FilterChange::Different);
        }
    }

    fn reinstall_sorter(&self) {
        let sort_by = self.sort_by.borrow().clone();
        let folders_first = *self.sort_folders_first.borrow();
        let reversed = *self.sort_reversed.borrow();
        self.sorter
            .set_sort_func(move |a, b| compare_infos(a, b, &sort_by, folders_first, reversed));
        self.sorter.changed(gtk::SorterChange::Different);
        for s in self.child_sorters.borrow().iter() {
            s.changed(gtk::SorterChange::Different);
        }
    }

    fn bind_activation(&self) {
        // Enter / activate — multi-folder selection opens every selected item.
        {
            let selection = self.tree_selection.clone();
            let on_open = Rc::clone(&self.on_open);
            self.list_view.connect_activate(move |_, pos| {
                let paths = selected_paths_tree(&selection);
                if open_multi_folder_selection(&paths, &on_open) {
                    return;
                }
                activate_tree_at(&selection, &on_open, pos);
            });
        }
        {
            let selection = self.grid_selection.clone();
            let location = self.location.clone();
            let on_open = Rc::clone(&self.on_open);
            self.grid_view.connect_activate(move |_, pos| {
                let paths = selected_paths_flat(&selection, &location.borrow());
                if open_multi_folder_selection(&paths, &on_open) {
                    return;
                }
                activate_flat_at(&selection, &location, &on_open, pos);
            });
        }
    }

    fn bind_selection_changed(&self) {
        let status = self.status.clone();
        let tree = self.tree_selection.clone();
        let grid = self.grid_selection.clone();
        let view_mode = self.view_mode.clone();
        let update = move || match *view_mode.borrow() {
            ViewMode::List => update_status_label(&status, &tree),
            ViewMode::Grid => update_status_label(&status, &grid),
        };
        {
            let update = update.clone();
            self.tree_selection
                .connect_selection_changed(move |_, _, _| update());
        }
        {
            let update = update.clone();
            self.grid_selection
                .connect_selection_changed(move |_, _, _| update());
        }
    }

    pub fn update_status(&self) {
        match *self.view_mode.borrow() {
            ViewMode::List => update_status_label(&self.status, &self.tree_selection),
            ViewMode::Grid => update_status_label(&self.status, &self.grid_selection),
        }
    }
}

/// Right-click on empty view space: background menu (New Folder, Paste, …).
/// Row widgets Claim button-3, so this only fires off-item.
fn attach_empty_context_menu(widget: &impl IsA<gtk::Widget>, tab: &Rc<FolderTab>) {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    gesture.set_propagation_phase(gtk::PropagationPhase::Bubble);
    let tab = Rc::clone(tab);
    let host = widget.clone().upcast::<gtk::Widget>();
    gesture.connect_pressed(move |g, _, x, y| {
        // Clear selection so Paste / New Folder target the current directory.
        tab.tree_selection.unselect_all();
        tab.grid_selection.unselect_all();
        if let Some(cb) = tab.on_context.borrow().as_ref() {
            cb(None, host.clone(), x, y);
        }
        g.set_state(gtk::EventSequenceState::Claimed);
    });
    widget.add_controller(gesture);
}

fn file_info_visible(obj: &glib::Object, show_hidden: bool, query: &str) -> bool {
    let Some(info) = obj.downcast_ref::<gio::FileInfo>() else {
        return false;
    };
    if !show_hidden && is_hidden(info) {
        return false;
    }
    let q = query.trim().to_lowercase();
    if !q.is_empty() {
        let name = display_name(info).to_lowercase();
        if !name.contains(&q) {
            return false;
        }
    }
    true
}

fn make_child_model(
    file: &gio::File,
    show_hidden: Rc<RefCell<bool>>,
    sort_by: Rc<RefCell<String>>,
    folders_first: Rc<RefCell<bool>>,
    reversed: Rc<RefCell<bool>>,
    child_filters: Rc<RefCell<Vec<gtk::CustomFilter>>>,
    child_sorters: Rc<RefCell<Vec<gtk::CustomSorter>>>,
) -> gio::ListModel {
    let directory =
        gtk::DirectoryList::new(Some(listing_attributes(is_network_file(file))), Some(file));
    directory.set_monitored(!is_network_file(file));

    let filter =
        gtk::CustomFilter::new(move |obj| file_info_visible(obj, *show_hidden.borrow(), ""));
    child_filters.borrow_mut().push(filter.clone());
    let filter_model = gtk::FilterListModel::new(Some(directory), Some(filter));

    let sorter = gtk::CustomSorter::new(move |a, b| {
        compare_infos(
            a,
            b,
            sort_by.borrow().as_str(),
            *folders_first.borrow(),
            *reversed.borrow(),
        )
    });
    child_sorters.borrow_mut().push(sorter.clone());
    let sort_model = gtk::SortListModel::new(Some(filter_model), Some(sorter));
    sort_model.set_incremental(true);
    sort_model.upcast()
}

fn is_network_file(file: &gio::File) -> bool {
    crate::network::uri_is_network_scheme(&file.uri())
}

/// Attribute set for this location. Remote mounts skip content-type sniffing.
fn apply_listing_mode(directory: &gtk::DirectoryList, file: &gio::File) {
    directory.set_attributes(Some(listing_attributes(is_network_file(file))));
}

fn sort_key_from_column_title(title: &str) -> Option<&'static str> {
    match title {
        "Name" => Some("name"),
        "Size" => Some("size"),
        "Type" => Some("type"),
        "Modified" => Some("modified"),
        _ => None,
    }
}

fn title_for_sort_key(key: &str) -> &'static str {
    match key {
        "size" => "Size",
        "type" => "Type",
        "modified" => "Modified",
        _ => "Name",
    }
}

fn attach_column_header_sorters(view: &gtk::ColumnView) {
    let columns = view.columns();
    for i in 0..columns.n_items() {
        let Some(col) = columns.item(i).and_downcast::<gtk::ColumnViewColumn>() else {
            continue;
        };
        let title = col.title().unwrap_or_default();
        if sort_key_from_column_title(&title).is_some() {
            col.set_sorter(Some(&gtk::CustomSorter::new(|_, _| gtk::Ordering::Equal)));
        }
    }
}

fn sync_column_view_sort(view: &gtk::ColumnView, by: &str, reversed: bool) {
    let want = title_for_sort_key(by);
    let order = if reversed {
        gtk::SortType::Descending
    } else {
        gtk::SortType::Ascending
    };
    let columns = view.columns();
    for i in 0..columns.n_items() {
        let Some(col) = columns.item(i).and_downcast::<gtk::ColumnViewColumn>() else {
            continue;
        };
        if col.title().as_deref() == Some(want) {
            view.sort_by_column(Some(&col), order);
            return;
        }
    }
}

fn compare_infos(
    a: &glib::Object,
    b: &glib::Object,
    sort_by: &str,
    folders_first: bool,
    reversed: bool,
) -> gtk::Ordering {
    let Some(ia) = a.downcast_ref::<gio::FileInfo>() else {
        return gtk::Ordering::Equal;
    };
    let Some(ib) = b.downcast_ref::<gio::FileInfo>() else {
        return gtk::Ordering::Equal;
    };
    let mut ord = Ordering::Equal;
    if folders_first {
        let da = is_directory(ia);
        let db = is_directory(ib);
        ord = match (da, db) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => Ordering::Equal,
        };
    }
    if ord == Ordering::Equal {
        ord = match sort_by {
            "size" => ia.size().cmp(&ib.size()),
            "type" => type_sort_key(ia).cmp(&type_sort_key(ib)),
            "modified" => {
                let ta = ia
                    .modification_date_time()
                    .map(|d| d.to_unix())
                    .unwrap_or(0);
                let tb = ib
                    .modification_date_time()
                    .map(|d| d.to_unix())
                    .unwrap_or(0);
                ta.cmp(&tb)
            }
            _ => {
                let na = display_name(ia);
                let nb = display_name(ib);
                // Avoid allocating lowercased Strings on every compare (N log N).
                na.as_bytes()
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(nb.as_bytes().iter().map(u8::to_ascii_lowercase))
            }
        };
    }
    if reversed {
        ord = ord.reverse();
    }
    match ord {
        Ordering::Less => gtk::Ordering::Smaller,
        Ordering::Greater => gtk::Ordering::Larger,
        Ordering::Equal => gtk::Ordering::Equal,
    }
}

/// Sort key for the Type column. Uses the stored content type, or the
/// filename extension. Does not query the mime database.
fn type_sort_key(info: &gio::FileInfo) -> String {
    if is_directory(info) {
        return String::new();
    }
    if let Some(ct) = info.content_type() {
        if !ct.is_empty() {
            return ct.to_string();
        }
    }
    info.name()
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Corner badge overlaid on file/folder icons (GtkImage does not reliably
/// composite GEmblemedIcon, so we draw our own badges).
fn make_badge_emblem(
    pixel_size: i32,
    css_class: &str,
    halign: gtk::Align,
    valign: gtk::Align,
) -> gtk::Image {
    let emblem = gtk::Image::new();
    emblem.set_pixel_size(pixel_size);
    emblem.set_halign(halign);
    emblem.set_valign(valign);
    emblem.set_can_target(false);
    emblem.set_visible(false);
    emblem.add_css_class(css_class);
    emblem
}

fn make_symlink_emblem(pixel_size: i32) -> gtk::Image {
    // Bottom-right — classic symlink badge.
    make_badge_emblem(
        pixel_size,
        "symlink-emblem",
        gtk::Align::End,
        gtk::Align::End,
    )
}

fn make_lock_emblem(pixel_size: i32) -> gtk::Image {
    // Bottom-left — no-write / read-only lock (keeps clear of the symlink badge).
    make_badge_emblem(
        pixel_size,
        "lock-emblem",
        gtk::Align::Start,
        gtk::Align::End,
    )
}

fn make_sync_emblem(pixel_size: i32) -> gtk::Image {
    // Top-right — gtk-sync state (up to date / syncing / deleted).
    make_badge_emblem(
        pixel_size,
        "sync-emblem",
        gtk::Align::End,
        gtk::Align::Start,
    )
}

/// Local directories only. A network listing must not open each child.
fn local_dir_is_empty(info: &gio::FileInfo, file: &gio::File) -> bool {
    if !is_directory(info) || sync_status::is_deleted_file_info(info) {
        return false;
    }
    let uri = file.uri().to_string();
    if crate::network::uri_is_network_scheme(&uri) {
        return false;
    }
    let Some(path) = file.path() else {
        return false;
    };
    if crate::network::uri_is_network_scheme(&path.display().to_string()) {
        return false;
    }
    let Ok(mut entries) = std::fs::read_dir(&path) else {
        return false;
    };
    entries.next().is_none()
}

fn apply_empty_folder(row: &impl IsA<gtk::Widget>, info: &gio::FileInfo, file: &gio::File) -> bool {
    let empty = local_dir_is_empty(info, file);
    if empty {
        row.add_css_class("empty-folder");
    } else {
        row.remove_css_class("empty-folder");
    }
    empty
}

fn note_empty_folder(widget: &impl IsA<gtk::Widget>, empty: bool) {
    if !empty {
        return;
    }
    let extra = "Empty folder";
    match widget.tooltip_text() {
        Some(text) if text.contains(extra) => {}
        Some(text) => widget.set_tooltip_text(Some(&format!("{text}\n{extra}"))),
        None => widget.set_tooltip_text(Some(extra)),
    }
}

fn sync_state_for_info(info: &gio::FileInfo) -> Option<SyncFileState> {
    if sync_status::is_deleted_file_info(info) {
        return Some(SyncFileState::Deleted);
    }
    let file = file_from_info(info)?;
    let path = file.path()?;
    let (_root, rel) = sync_status::path_under_sync_root(&path)?;
    let status = sync_status::load_client_status()?;
    // On-disk listing row (not a Show-deleted ghost): never keep a Deleted
    // emblem from a leftover parent tombstone after a partial restore.
    status.state_for_entry(&rel, is_directory(info) || rel.is_empty(), true)
}

fn apply_sync_emblem(emblem: &gtk::Image, info: &gio::FileInfo) {
    if let Some(state) = sync_state_for_info(info) {
        emblem.set_icon_name(Some(state.icon_name()));
        emblem.set_visible(true);
        emblem.set_tooltip_text(Some(state.label()));
    } else {
        emblem.set_visible(false);
        emblem.set_tooltip_text(None);
    }
}

fn apply_sync_row_style(row: &impl IsA<gtk::Widget>, info: &gio::FileInfo) {
    if sync_status::is_deleted_file_info(info)
        || matches!(sync_state_for_info(info), Some(SyncFileState::Deleted))
    {
        row.add_css_class("sync-deleted");
    } else {
        row.remove_css_class("sync-deleted");
    }
}

fn apply_cut_row_style(row: &impl IsA<gtk::Widget>, info: &gio::FileInfo) {
    let cut = resolve_file(info, None)
        .and_then(|f| f.path())
        .map(|p| crate::clipboard::is_path_cut(&p))
        .unwrap_or(false);
    if cut {
        row.add_css_class("clipboard-cut");
    } else {
        row.remove_css_class("clipboard-cut");
    }
}

fn git_state_for_info(info: &gio::FileInfo) -> Option<GitDecor> {
    let file = resolve_file(info, None)?;
    let path = file.path()?;
    git_status::state_for_path(&path, is_directory(info))
}

fn apply_git_classes(row: &impl IsA<gtk::Widget>, state: Option<GitDecor>) {
    set_git_css_classes(row.upcast_ref(), state);
    let mut child = row.first_child();
    while let Some(c) = child {
        let next = c.next_sibling();
        if c.has_css_class("git-name") || c.is::<gtk::Label>() {
            set_git_css_classes(&c, state);
        }
        child = next;
    }
}

fn set_git_css_classes(widget: &gtk::Widget, state: Option<GitDecor>) {
    widget.remove_css_class("git-untracked");
    widget.remove_css_class("git-modified");
    widget.remove_css_class("git-deleted");
    widget.remove_css_class("git-conflict");
    if let Some(state) = state {
        widget.add_css_class(state.css_class());
    }
}

fn apply_git_row_style(row: &impl IsA<gtk::Widget>, info: &gio::FileInfo) {
    let state = if git_status::colors_enabled() {
        git_state_for_info(info)
    } else {
        None
    };
    apply_git_classes(row, state);
}

/// Apply git name colors on every `.file-row-content` under `root`.
fn restyle_git_rows(root: &gtk::Widget) {
    if root.has_css_class("file-row-content") {
        let state = if git_status::colors_enabled() {
            unsafe {
                root.data::<Rc<RefCell<Option<(gio::File, bool, PathBuf)>>>>("file-target")
                    .and_then(|ptr| {
                        ptr.as_ref().borrow().as_ref().and_then(|(_, is_dir, path)| {
                            git_status::state_for_path(path, *is_dir)
                        })
                    })
            }
        } else {
            None
        };
        apply_git_classes(root, state);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        let next = c.next_sibling();
        restyle_git_rows(&c);
        child = next;
    }
}

/// Apply / clear `clipboard-cut` on every `.file-row-content` under `root`.
fn restyle_cut_rows(root: &gtk::Widget) {
    if root.has_css_class("file-row-content") {
        let cut = unsafe {
            root.data::<Rc<RefCell<Option<(gio::File, bool, PathBuf)>>>>("file-target")
                .and_then(|ptr| {
                    ptr.as_ref()
                        .borrow()
                        .as_ref()
                        .map(|(_, _, path)| crate::clipboard::is_path_cut(path))
                })
                .unwrap_or(false)
        };
        if cut {
            root.add_css_class("clipboard-cut");
        } else {
            root.remove_css_class("clipboard-cut");
        }
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        let next = c.next_sibling();
        restyle_cut_rows(&c);
        child = next;
    }
}

fn overlay_badge(overlay: &gtk::Overlay, css_class: &str) -> Option<gtk::Image> {
    let mut child = overlay.first_child();
    while let Some(c) = child {
        let next = c.next_sibling();
        if let Ok(img) = c.downcast::<gtk::Image>() {
            if img.has_css_class(css_class) {
                return Some(img);
            }
        }
        child = next;
    }
    None
}

/// Show the symlink emblem for links; hide it otherwise (widgets are recycled).
fn apply_symlink_emblem(emblem: &gtk::Image, info: &gio::FileInfo) {
    if is_symlink(info) {
        emblem.set_icon_name(Some("emblem-symbolic-link"));
        emblem.set_visible(true);
    } else {
        emblem.set_visible(false);
    }
}

/// Show a lock when the current user cannot write/modify the item.
fn apply_lock_emblem(emblem: &gtk::Image, info: &gio::FileInfo) {
    if !can_write(info) {
        emblem.set_icon_name(Some("changes-prevent-symbolic"));
        emblem.set_visible(true);
    } else {
        emblem.set_visible(false);
    }
}

/// Tooltip for symlink and/or read-only; clear when neither applies (recycled rows).
fn apply_item_tooltip(widget: &impl IsA<gtk::Widget>, info: &gio::FileInfo) {
    let mut parts: Vec<String> = Vec::new();
    if is_symlink(info) {
        let target = info.symlink_target().map(|p| p.display().to_string());
        parts.push(match target {
            Some(t) if !t.is_empty() => format!("Symbolic link → {t}"),
            _ => "Symbolic link".to_string(),
        });
    }
    if !can_write(info) {
        parts.push("Read-only — you don't have permission to edit".to_string());
    }
    if let Some(git) = git_state_for_info(info) {
        parts.push(git.label().to_string());
    }
    if parts.is_empty() {
        widget.set_tooltip_text(None);
    } else {
        widget.set_tooltip_text(Some(&parts.join("\n")));
    }
}

fn file_from_info(info: &gio::FileInfo) -> Option<gio::File> {
    if let Some(obj) = info.attribute_object("standard::file") {
        if let Ok(file) = obj.downcast::<gio::File>() {
            return Some(file);
        }
    }
    // Fallback: some models strip the object attribute — rebuild from URI if present.
    if let Some(uri) = info.attribute_string("standard::target-uri") {
        return Some(gio::File::for_uri(&uri));
    }
    None
}

fn resolve_file(info: &gio::FileInfo, fallback_dir: Option<&gio::File>) -> Option<gio::File> {
    if let Some(f) = file_from_info(info) {
        return Some(f);
    }
    fallback_dir.map(|d| util::file_from_dir_and_info(d, info))
}

fn clear_file_target(widget: &impl IsA<gtk::Widget>) {
    unsafe {
        if let Some(ptr) =
            widget.data::<Rc<RefCell<Option<(gio::File, bool, PathBuf)>>>>("file-target")
        {
            *ptr.as_ref().borrow_mut() = None;
        }
    }
}

fn unbind_tree_name_row(item: &gtk::ListItem) {
    let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() else {
        return;
    };
    expander.set_list_row(None::<&gtk::TreeListRow>);
    if let Some(row) = expander.child().and_downcast::<gtk::Box>() {
        clear_file_target(&row);
    }
}

fn info_from_selection_item(item: &glib::Object) -> Option<gio::FileInfo> {
    if let Some(row) = item.downcast_ref::<gtk::TreeListRow>() {
        return row.item().and_downcast::<gio::FileInfo>();
    }
    item.clone().downcast::<gio::FileInfo>().ok()
}

fn activate_tree_at(
    selection: &gtk::MultiSelection,
    on_open: &Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    pos: u32,
) {
    let Some(item) = selection.item(pos) else {
        return;
    };
    let Some(info) = info_from_selection_item(&item) else {
        return;
    };
    // Deleted files: restore via context menu. Deleted folders: navigate so
    // Show deleted can list child tombstones under that relative path.
    if sync_status::is_deleted_file_info(&info) {
        if !is_directory(&info) {
            return;
        }
        let Some(file) = resolve_file(&info, None) else {
            return;
        };
        if let Some(cb) = on_open.borrow().as_ref() {
            cb(file, true);
        }
        return;
    }
    let Some(file) = resolve_file(&info, None) else {
        eprintln!(
            "gtk-files: could not resolve file for “{}”",
            display_name(&info)
        );
        return;
    };
    if let Some(cb) = on_open.borrow().as_ref() {
        cb(file, is_directory(&info));
    }
}

fn activate_flat_at(
    selection: &gtk::MultiSelection,
    location: &RefCell<gio::File>,
    on_open: &Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    pos: u32,
) {
    if let Some(info) = selection.item(pos).and_downcast::<gio::FileInfo>() {
        if sync_status::is_deleted_file_info(&info) {
            if !is_directory(&info) {
                return;
            }
            let Some(file) = resolve_file(&info, Some(&location.borrow())) else {
                return;
            };
            if let Some(cb) = on_open.borrow().as_ref() {
                cb(file, true);
            }
            return;
        }
        let file = resolve_file(&info, Some(&location.borrow()));
        let Some(file) = file else {
            return;
        };
        if let Some(cb) = on_open.borrow().as_ref() {
            cb(file, is_directory(&info));
        }
    }
}

fn open_resolved(
    on_open: &Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    file: gio::File,
    is_dir: bool,
) {
    if let Some(cb) = on_open.borrow().as_ref() {
        cb(file, is_dir);
    }
}

/// When several folders are selected, open each selected path (folders → new tabs
/// via the window handler; files → default app). Returns true if handled.
fn open_multi_folder_selection(
    paths: &[PathBuf],
    on_open: &Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
) -> bool {
    let dir_count = paths.iter().filter(|p| p.is_dir()).count();
    if dir_count <= 1 {
        return false;
    }
    for path in paths {
        if path.is_dir() {
            open_resolved(on_open, gio::File::for_path(path), true);
        } else if path.is_file() {
            open_resolved(on_open, gio::File::for_path(path), false);
        }
    }
    true
}

fn selected_paths_tree(selection: &gtk::MultiSelection) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let n = selection.n_items();
    for i in 0..n {
        if !selection.is_selected(i) {
            continue;
        }
        if let Some(item) = selection.item(i) {
            if let Some(info) = info_from_selection_item(&item) {
                if let Some(file) = resolve_file(&info, None) {
                    if let Some(p) = file.path() {
                        paths.push(p);
                    }
                }
            }
        }
    }
    paths
}

fn selected_paths_flat(selection: &gtk::MultiSelection, dir: &gio::File) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let n = selection.n_items();
    for i in 0..n {
        if !selection.is_selected(i) {
            continue;
        }
        if let Some(info) = selection.item(i).and_downcast::<gio::FileInfo>() {
            if let Some(child) = resolve_file(&info, Some(dir)) {
                if let Some(p) = child.path() {
                    paths.push(p);
                }
            }
        }
    }
    paths
}

/// Modifier state for click gestures — gesture state alone often misses Ctrl/Shift.
fn event_modifiers(gesture: &impl IsA<gtk::Gesture>) -> gdk::ModifierType {
    let gesture = gesture.as_ref();
    let mut mods = gesture.current_event_state();
    if let Some(event) = gesture.current_event() {
        mods |= event.modifier_state();
    }
    if let Some(display) = gdk::Display::default() {
        if let Some(seat) = display.default_seat() {
            if let Some(pointer) = seat.pointer() {
                mods |= pointer.modifier_state();
            }
        }
    }
    mods
}

fn selection_add(selection: &gtk::MultiSelection, pos: u32) {
    // unselect_rest = false → keep the existing cherry-pick set.
    let _ = selection.select_item(pos, false);
}

fn selection_remove(selection: &gtk::MultiSelection, pos: u32) {
    let _ = selection.unselect_item(pos);
}

fn selection_set_exclusive(selection: &gtk::MultiSelection, pos: u32) {
    let _ = selection.select_item(pos, true);
}

/// File-manager style selection: click, Ctrl+click toggle, Shift+click range.
///
/// Returns `Some(pos)` when Ctrl+click hit an already-selected item — caller
/// should unselect that item on gesture **release** if no drag started (so
/// Ctrl+drag MOVE still works on a cherry-picked set).
fn apply_pointer_selection(
    selection: &gtk::MultiSelection,
    anchor: &RefCell<Option<u32>>,
    pos: u32,
    mods: gdk::ModifierType,
) -> Option<u32> {
    let n = selection.n_items();
    if n == 0 || pos >= n {
        return None;
    }

    let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
    let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);

    if shift {
        let start = anchor.borrow().unwrap_or(pos).min(n - 1);
        let pos = pos.min(n - 1);
        let (lo, hi) = if start <= pos {
            (start, pos)
        } else {
            (pos, start)
        };
        // Shift replaces with the range; Ctrl+Shift adds the range.
        selection.select_range(lo, hi - lo + 1, !ctrl);
        return None;
    }

    if ctrl {
        // Cherry-pick: add immediately; defer remove until release so Ctrl+drag
        // of an already-selected item keeps the multi-selection.
        if selection.is_selected(pos) {
            *anchor.borrow_mut() = Some(pos);
            return Some(pos);
        }
        selection_add(selection, pos);
        *anchor.borrow_mut() = Some(pos);
        return None;
    }

    // Plain click on an already-selected item keeps the multi-selection so
    // Ctrl-cherry-picked files can be dragged / copied / pasted together.
    // Clicking an unselected item becomes exclusive select.
    if selection.is_selected(pos) {
        *anchor.borrow_mut() = Some(pos);
        return None;
    }

    selection_set_exclusive(selection, pos);
    *anchor.borrow_mut() = Some(pos);
    None
}

fn update_status_label(label: &gtk::Label, selection: &impl IsA<gtk::SelectionModel>) {
    let selection = selection.as_ref();
    let total = selection.n_items();
    // Bitset size — O(selected), not O(total). Scanning every row freezes huge folders.
    let selected = selection.selection().size() as u32;
    if selected == 0 {
        label.set_text(&format!(
            "{} item{}",
            total,
            if total == 1 { "" } else { "s" }
        ));
    } else {
        label.set_text(&format!("{selected} of {total} selected"));
    }
}

fn build_tree_column_view(
    selection: &gtk::MultiSelection,
    anchor: Rc<RefCell<Option<u32>>>,
    on_open: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    on_middle: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    on_context: Rc<RefCell<Option<Rc<dyn Fn(Option<Vec<PathBuf>>, gtk::Widget, f64, f64)>>>>,
    on_refresh: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
) -> gtk::ColumnView {
    let view = gtk::ColumnView::new(Some(selection.clone()));
    view.set_reorderable(false);
    view.set_show_column_separators(false);
    view.set_enable_rubberband(false);
    view.add_css_class("data-table");
    view.add_css_class("file-list");

    // Name column with TreeExpander (chevron) + double-click to open
    {
        let factory = gtk::SignalListItemFactory::new();
        let selection = selection.clone();
        let anchor = Rc::clone(&anchor);
        let on_refresh = Rc::clone(&on_refresh);
        let on_middle = Rc::clone(&on_middle);
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            item.set_activatable(true);
            // Disable built-in exclusive select so Ctrl/Shift multi-select works.
            item.set_selectable(false);

            let expander = gtk::TreeExpander::new();
            // Indent by depth and reserve expander width for leaves so file icons
            // sit under the parent's folder icon, not under the chevron.
            expander.set_indent_for_depth(true);
            expander.set_indent_for_icon(true);
            expander.add_css_class("file-expander");

            let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            row.add_css_class("file-row-content");
            row.set_hexpand(true);
            row.set_margin_start(0);
            let icon = gtk::Image::new();
            icon.set_pixel_size(32);
            icon.set_can_target(false);
            let lock = make_lock_emblem(16);
            let symlink = make_symlink_emblem(16);
            let sync_em = make_sync_emblem(16);
            let icon_overlay = gtk::Overlay::new();
            icon_overlay.set_child(Some(&icon));
            icon_overlay.add_overlay(&lock);
            icon_overlay.add_overlay(&symlink);
            icon_overlay.add_overlay(&sync_em);
            icon_overlay.set_can_target(false);
            let label = gtk::Label::new(None);
            label.add_css_class("git-name");
            label.set_xalign(0.0);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label.set_hexpand(true);
            label.set_can_target(false);
            row.append(&icon_overlay);
            row.append(&label);

            let target: Rc<RefCell<Option<(gio::File, bool, PathBuf)>>> =
                Rc::new(RefCell::new(None));

            // Click / Ctrl+click / Shift+click; double-click opens.
            {
                let target = Rc::clone(&target);
                let on_open = Rc::clone(&on_open);
                let selection = selection.clone();
                let selection_release = selection.clone();
                let anchor = Rc::clone(&anchor);
                let list_item = item.clone();
                let row_focus = row.clone();
                let pending_ctrl_toggle = Rc::new(Cell::new(None::<u32>));
                let gesture = gtk::GestureClick::new();
                gesture.set_button(1);
                // Bubble + no Claim on single-press so DragSource can start a drag.
                {
                    let pending_ctrl_toggle = Rc::clone(&pending_ctrl_toggle);
                    gesture.connect_pressed(move |g, n_press, _, _| {
                        let pos = list_item.position();
                        let mods = event_modifiers(g);
                        let pending = apply_pointer_selection(&selection, &anchor, pos, mods);
                        pending_ctrl_toggle.set(pending);
                        // Take focus from the terminal so keyboard ops target files.
                        if let Some(view) = row_focus.ancestor(gtk::ColumnView::static_type()) {
                            view.grab_focus();
                        }
                        let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                        let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                        // Claim Ctrl/Shift so ColumnView cannot undo the multi-select.
                        // MOVE is decided at drop time (Ctrl held then), so claiming
                        // Ctrl+click does not break dragging an already-selected set.
                        if ctrl || shift {
                            g.set_state(gtk::EventSequenceState::Claimed);
                        }
                        if n_press >= 2 && !ctrl && !shift {
                            pending_ctrl_toggle.set(None);
                            let paths = selected_paths_tree(&selection);
                            if !open_multi_folder_selection(&paths, &on_open) {
                                if let Some((file, is_dir, _)) = target.borrow().clone() {
                                    open_resolved(&on_open, file, is_dir);
                                }
                            }
                            g.set_state(gtk::EventSequenceState::Claimed);
                        }
                    });
                }
                {
                    let pending_ctrl_toggle = Rc::clone(&pending_ctrl_toggle);
                    gesture.connect_released(move |_, _, _, _| {
                        if let Some(pos) = pending_ctrl_toggle.take() {
                            // Ctrl+click (no drag): toggle off this already-selected item.
                            selection_remove(&selection_release, pos);
                        }
                    });
                }
                {
                    let pending_ctrl_toggle = Rc::clone(&pending_ctrl_toggle);
                    gesture.connect_cancel(move |_, _| {
                        // Drag started (or gesture aborted) — keep selection.
                        pending_ctrl_toggle.set(None);
                    });
                }
                row.add_controller(gesture);
            }
            // Right-click: keep multi-selection if this item is already selected.
            // Gesture lives on the row (not TreeExpander): with hide_expander for
            // files, clicks on the icon/name never reached an expander controller,
            // so the empty-view menu stole the event and no file Properties menu appeared.
            {
                let target = Rc::clone(&target);
                let on_context = Rc::clone(&on_context);
                let selection = selection.clone();
                let list_item = item.clone();
                let anchor = row.clone();
                let gesture = gtk::GestureClick::new();
                gesture.set_button(3);
                gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
                gesture.connect_pressed(move |g, _, x, y| {
                    let pos = list_item.position();
                    if !selection.is_selected(pos) {
                        selection.unselect_all();
                        selection.select_item(pos, true);
                    }
                    let mut paths = selected_paths_tree(&selection);
                    if paths.is_empty() {
                        if let Some((_, _, p)) = target.borrow().clone() {
                            paths = vec![p];
                        }
                    }
                    let paths = if paths.is_empty() { None } else { Some(paths) };
                    if let Some(cb) = on_context.borrow().as_ref() {
                        cb(paths, anchor.clone().upcast(), x, y);
                    }
                    g.set_state(gtk::EventSequenceState::Claimed);
                });
                row.add_controller(gesture);
            }

            // Middle-click → open folder in a new tab (files → default app via callback).
            {
                let target = Rc::clone(&target);
                let on_middle = Rc::clone(&on_middle);
                let gesture = gtk::GestureClick::new();
                gesture.set_button(gdk::BUTTON_MIDDLE);
                gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
                gesture.connect_pressed(move |g, _, _, _| {
                    if let Some((file, is_dir, _)) = target.borrow().clone() {
                        if let Some(cb) = on_middle.borrow().as_ref() {
                            cb(file, is_dir);
                        }
                    }
                    g.set_state(gtk::EventSequenceState::Claimed);
                });
                row.add_controller(gesture);
            }

            // Drag files out; drop onto folders.
            {
                let target = Rc::clone(&target);
                let selection = selection.clone();
                let list_item = item.clone();
                dnd::attach_drag_source(&row, move || {
                    let Some((_, _, this)) = target.borrow().clone() else {
                        return Vec::new();
                    };
                    let mut paths = selected_paths_tree(&selection);
                    if !paths.iter().any(|p| p == &this) {
                        selection.unselect_all();
                        selection.select_item(list_item.position(), true);
                        paths = vec![this];
                    }
                    paths
                });
            }
            {
                let on_refresh = Rc::clone(&on_refresh);
                dnd::attach_folder_drop_target(&row, Rc::clone(&target), move || {
                    if let Some(cb) = on_refresh.borrow().as_ref() {
                        cb();
                    }
                });
            }

            unsafe {
                row.set_data("file-target", target);
            }

            expander.set_child(Some(&row));
            item.set_child(Some(&expander));
        });
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(tree_row) = item.item().and_downcast::<gtk::TreeListRow>() else {
                return;
            };
            let Some(info) = tree_row.item().and_downcast::<gio::FileInfo>() else {
                return;
            };
            let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() else {
                return;
            };
            expander.set_list_row(Some(&tree_row));
            // No in-tree children for deleted ghosts — open the folder instead.
            expander.set_hide_expander(
                !is_directory(&info) || sync_status::is_deleted_file_info(&info),
            );

            let Some(row) = expander.child().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(icon_overlay) = row.first_child().and_downcast::<gtk::Overlay>() else {
                return;
            };
            let Some(icon) = icon_overlay.first_child().and_downcast::<gtk::Image>() else {
                return;
            };
            let Some(symlink) = overlay_badge(&icon_overlay, "symlink-emblem") else {
                return;
            };
            let Some(lock) = overlay_badge(&icon_overlay, "lock-emblem") else {
                return;
            };
            let Some(sync_em) = overlay_badge(&icon_overlay, "sync-emblem") else {
                return;
            };
            let Some(label) = icon_overlay.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };
            label.set_text(&display_name(&info));
            apply_item_tooltip(&row, &info);
            apply_symlink_emblem(&symlink, &info);
            apply_lock_emblem(&lock, &info);
            apply_sync_emblem(&sync_em, &info);
            apply_sync_row_style(&row, &info);
            apply_cut_row_style(&row, &info);
            apply_git_row_style(&row, &info);
            if let Some(state) = sync_state_for_info(&info) {
                let mut tip = format!("{}\n{}", display_name(&info), state.label());
                if let Some(git) = git_state_for_info(&info) {
                    tip.push('\n');
                    tip.push_str(git.label());
                }
                row.set_tooltip_text(Some(&tip));
            }

            if let Some(file) = resolve_file(&info, None) {
                let path = file.path().unwrap_or_default();
                let is_dir = is_directory(&info);
                // List view: MIME icons (+ cached thumbs only). Generating from
                // multi‑megapixel JPEGs here freezes large photo folders.
                if sync_status::is_deleted_file_info(&info) {
                    icon.set_from_gicon(&icon_for_info(&info, false));
                    icon.set_pixel_size(32);
                    row.remove_css_class("empty-folder");
                } else {
                    thumbnails::apply_thumbnail(&icon, &file, &info, 32, false);
                    let empty = apply_empty_folder(&row, &info, &file);
                    note_empty_folder(&row, empty);
                }
                unsafe {
                    if let Some(ptr) =
                        row.data::<Rc<RefCell<Option<(gio::File, bool, PathBuf)>>>>("file-target")
                    {
                        *ptr.as_ref().borrow_mut() = Some((file, is_dir, path));
                    }
                }
            } else {
                icon.set_from_gicon(&icon_for_info(&info, false));
                icon.set_pixel_size(32);
                row.remove_css_class("empty-folder");
            }
        });
        factory.connect_unbind(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            unbind_tree_name_row(item);
        });
        let col = gtk::ColumnViewColumn::new(Some("Name"), Some(factory));
        col.set_expand(true);
        view.append_column(&col);
    }

    append_info_columns(&view);
    view
}

fn append_info_columns(view: &gtk::ColumnView) {
    // Size
    {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            // Must match Name column — otherwise clicks here exclusive-select.
            item.set_selectable(false);
            let label = gtk::Label::new(None);
            label.set_xalign(1.0);
            label.add_css_class("dim-label");
            item.set_child(Some(&label));
        });
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(info) = item.item().and_then(|o| info_from_selection_item(&o)) else {
                return;
            };
            let label = item.child().and_downcast::<gtk::Label>().unwrap();
            if is_directory(&info) {
                label.set_text("—");
            } else {
                label.set_text(&format_size(info.size() as u64));
            }
        });
        let col = gtk::ColumnViewColumn::new(Some("Size"), Some(factory));
        col.set_fixed_width(100);
        view.append_column(&col);
    }

    // Type
    {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            item.set_selectable(false);
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            label.add_css_class("dim-label");
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            item.set_child(Some(&label));
        });
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(info) = item.item().and_then(|o| info_from_selection_item(&o)) else {
                return;
            };
            let label = item.child().and_downcast::<gtk::Label>().unwrap();
            let mut text = content_type_description(&info);
            if is_symlink(&info) {
                text.push_str(" (link)");
            }
            label.set_text(&text);
        });
        let col = gtk::ColumnViewColumn::new(Some("Type"), Some(factory));
        col.set_fixed_width(140);
        view.append_column(&col);
    }

    // Modified
    {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            item.set_selectable(false);
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            label.add_css_class("dim-label");
            item.set_child(Some(&label));
        });
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(info) = item.item().and_then(|o| info_from_selection_item(&o)) else {
                return;
            };
            let label = item.child().and_downcast::<gtk::Label>().unwrap();
            label.set_text(&format_mtime(&info));
        });
        let col = gtk::ColumnViewColumn::new(Some("Modified"), Some(factory));
        col.set_fixed_width(140);
        view.append_column(&col);
    }

    // Sync status (gtk-sync client root only; empty otherwise)
    {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            item.set_selectable(false);
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            label.add_css_class("dim-label");
            label.add_css_class("caption");
            item.set_child(Some(&label));
        });
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(info) = item.item().and_then(|o| info_from_selection_item(&o)) else {
                return;
            };
            let label = item.child().and_downcast::<gtk::Label>().unwrap();
            if let Some(state) = sync_state_for_info(&info) {
                label.set_text(state.label());
            } else {
                label.set_text("");
            }
        });
        let col = gtk::ColumnViewColumn::new(Some("Sync"), Some(factory));
        col.set_fixed_width(100);
        view.append_column(&col);
    }
}

fn build_grid_view(
    selection: &gtk::MultiSelection,
    anchor: Rc<RefCell<Option<u32>>>,
    icon_size: Rc<RefCell<i32>>,
    on_open: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    on_middle: Rc<RefCell<Option<Rc<dyn Fn(gio::File, bool)>>>>,
    on_context: Rc<RefCell<Option<Rc<dyn Fn(Option<Vec<PathBuf>>, gtk::Widget, f64, f64)>>>>,
    on_refresh: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
) -> gtk::GridView {
    let factory = gtk::SignalListItemFactory::new();
    let selection_for_factory = selection.clone();
    let anchor_for_factory = Rc::clone(&anchor);
    let icon_size_setup = Rc::clone(&icon_size);
    let on_refresh = Rc::clone(&on_refresh);
    let on_middle = Rc::clone(&on_middle);
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        item.set_activatable(true);
        // Disable built-in exclusive select so Ctrl/Shift multi-select works.
        item.set_selectable(false);

        let size = *icon_size_setup.borrow();
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 4);
        // Room for the largest preset so recycled widgets can grow.
        box_.set_size_request(192 + 24, 192 + 48);
        box_.set_halign(gtk::Align::Center);
        box_.add_css_class("file-row-content");
        let icon = gtk::Image::new();
        icon.set_pixel_size(size);
        icon.set_halign(gtk::Align::Center);
        icon.set_can_target(false);
        let lock = make_lock_emblem((size / 3).clamp(16, 48));
        let symlink = make_symlink_emblem((size / 3).clamp(16, 48));
        let sync_em = make_sync_emblem((size / 3).clamp(16, 48));
        let icon_overlay = gtk::Overlay::new();
        icon_overlay.set_child(Some(&icon));
        icon_overlay.add_overlay(&lock);
        icon_overlay.add_overlay(&symlink);
        icon_overlay.add_overlay(&sync_em);
        icon_overlay.set_halign(gtk::Align::Center);
        icon_overlay.set_can_target(false);
        let label = gtk::Label::new(None);
        label.add_css_class("git-name");
        label.set_wrap(true);
        label.set_justify(gtk::Justification::Center);
        label.set_lines(2);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_max_width_chars(12);
        label.set_can_target(false);
        box_.append(&icon_overlay);
        box_.append(&label);

        let target: Rc<RefCell<Option<(gio::File, bool, PathBuf)>>> = Rc::new(RefCell::new(None));
        {
            let target = Rc::clone(&target);
            let on_open = Rc::clone(&on_open);
            let selection = selection_for_factory.clone();
            let anchor = Rc::clone(&anchor_for_factory);
            let list_item = item.clone();
            let box_focus = box_.clone();
            let pending_ctrl_toggle = Rc::new(Cell::new(None::<u32>));
            let gesture = gtk::GestureClick::new();
            gesture.set_button(1);
            // Bubble + no Claim on single-press so DragSource can start a drag.
            {
                let pending_ctrl_toggle = Rc::clone(&pending_ctrl_toggle);
                gesture.connect_pressed(move |g, n_press, _, _| {
                    let pos = list_item.position();
                    let mods = event_modifiers(g);
                    let pending = apply_pointer_selection(&selection, &anchor, pos, mods);
                    pending_ctrl_toggle.set(pending);
                    if let Some(view) = box_focus.ancestor(gtk::GridView::static_type()) {
                        view.grab_focus();
                    }
                    let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                    let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                    if ctrl || shift {
                        g.set_state(gtk::EventSequenceState::Claimed);
                    }
                    if n_press >= 2 && !ctrl && !shift {
                        pending_ctrl_toggle.set(None);
                        let parent = target
                            .borrow()
                            .as_ref()
                            .and_then(|(_, _, p)| p.parent().map(gio::File::for_path))
                            .unwrap_or_else(|| gio::File::for_path("/"));
                        let paths = selected_paths_flat(&selection, &parent);
                        if !open_multi_folder_selection(&paths, &on_open) {
                            if let Some((file, is_dir, _)) = target.borrow().clone() {
                                open_resolved(&on_open, file, is_dir);
                            }
                        }
                        g.set_state(gtk::EventSequenceState::Claimed);
                    }
                });
            }
            {
                let selection = selection_for_factory.clone();
                let pending_ctrl_toggle = Rc::clone(&pending_ctrl_toggle);
                gesture.connect_released(move |_, _, _, _| {
                    if let Some(pos) = pending_ctrl_toggle.take() {
                        selection_remove(&selection, pos);
                    }
                });
            }
            {
                let pending_ctrl_toggle = Rc::clone(&pending_ctrl_toggle);
                gesture.connect_cancel(move |_, _| {
                    pending_ctrl_toggle.set(None);
                });
            }
            box_.add_controller(gesture);
        }
        {
            let target = Rc::clone(&target);
            let on_context = Rc::clone(&on_context);
            let selection = selection_for_factory.clone();
            let list_item = item.clone();
            let box_widget = box_.clone();
            let gesture = gtk::GestureClick::new();
            gesture.set_button(3);
            gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
            gesture.connect_pressed(move |g, _, x, y| {
                let pos = list_item.position();
                if !selection.is_selected(pos) {
                    selection.unselect_all();
                    selection.select_item(pos, true);
                }
                let parent = target
                    .borrow()
                    .as_ref()
                    .and_then(|(_, _, p)| p.parent().map(gio::File::for_path))
                    .unwrap_or_else(|| gio::File::for_path("/"));
                let mut paths = selected_paths_flat(&selection, &parent);
                if paths.is_empty() {
                    if let Some((_, _, p)) = target.borrow().clone() {
                        paths = vec![p];
                    }
                }
                let paths = if paths.is_empty() { None } else { Some(paths) };
                if let Some(cb) = on_context.borrow().as_ref() {
                    cb(paths, box_widget.clone().upcast(), x, y);
                }
                g.set_state(gtk::EventSequenceState::Claimed);
            });
            box_.add_controller(gesture);
        }

        // Middle-click → open folder in a new tab (files → default app via callback).
        {
            let target = Rc::clone(&target);
            let on_middle = Rc::clone(&on_middle);
            let gesture = gtk::GestureClick::new();
            gesture.set_button(gdk::BUTTON_MIDDLE);
            gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
            gesture.connect_pressed(move |g, _, _, _| {
                if let Some((file, is_dir, _)) = target.borrow().clone() {
                    if let Some(cb) = on_middle.borrow().as_ref() {
                        cb(file, is_dir);
                    }
                }
                g.set_state(gtk::EventSequenceState::Claimed);
            });
            box_.add_controller(gesture);
        }

        {
            let target = Rc::clone(&target);
            let selection = selection_for_factory.clone();
            let list_item = item.clone();
            dnd::attach_drag_source(&box_, move || {
                let Some((_, _, this)) = target.borrow().clone() else {
                    return Vec::new();
                };
                let parent = this
                    .parent()
                    .map(gio::File::for_path)
                    .unwrap_or_else(|| gio::File::for_path(&this));
                let mut paths = selected_paths_flat(&selection, &parent);
                if !paths.iter().any(|p| p == &this) {
                    selection.unselect_all();
                    selection.select_item(list_item.position(), true);
                    paths = vec![this];
                }
                paths
            });
        }
        {
            let on_refresh = Rc::clone(&on_refresh);
            dnd::attach_folder_drop_target(&box_, Rc::clone(&target), move || {
                if let Some(cb) = on_refresh.borrow().as_ref() {
                    cb();
                }
            });
        }

        unsafe {
            box_.set_data("file-target", target);
        }
        item.set_child(Some(&box_));
    });
    let icon_size_bind = Rc::clone(&icon_size);
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(info) = item.item().and_downcast::<gio::FileInfo>() else {
            return;
        };
        let Some(box_) = item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(icon_overlay) = box_.first_child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let Some(icon) = icon_overlay.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        let Some(symlink) = overlay_badge(&icon_overlay, "symlink-emblem") else {
            return;
        };
        let Some(lock) = overlay_badge(&icon_overlay, "lock-emblem") else {
            return;
        };
        let Some(sync_em) = overlay_badge(&icon_overlay, "sync-emblem") else {
            return;
        };
        let Some(label) = icon_overlay.next_sibling().and_downcast::<gtk::Label>() else {
            return;
        };
        label.set_text(&display_name(&info));
        apply_item_tooltip(&box_, &info);

        let size = *icon_size_bind.borrow();
        let badge = (size / 3).clamp(16, 48);
        symlink.set_pixel_size(badge);
        lock.set_pixel_size(badge);
        sync_em.set_pixel_size(badge);
        apply_symlink_emblem(&symlink, &info);
        apply_lock_emblem(&lock, &info);
        apply_sync_emblem(&sync_em, &info);
        apply_sync_row_style(&box_, &info);
        apply_cut_row_style(&box_, &info);
        apply_git_row_style(&box_, &info);
        if let Some(file) = resolve_file(&info, None) {
            let path = file.path().unwrap_or_default();
            let is_dir = is_directory(&info);
            // Deleted ghosts: folder/file icon + trash sync emblem.
            // Grid: allow thumbnail generation via the bounded worker pool.
            if sync_status::is_deleted_file_info(&info) {
                icon.set_from_gicon(&icon_for_info(&info, false));
                icon.set_pixel_size(size);
                box_.remove_css_class("empty-folder");
            } else {
                thumbnails::apply_thumbnail(&icon, &file, &info, size, true);
                let empty = apply_empty_folder(&box_, &info, &file);
                note_empty_folder(&box_, empty);
            }
            unsafe {
                if let Some(ptr) =
                    box_.data::<Rc<RefCell<Option<(gio::File, bool, PathBuf)>>>>("file-target")
                {
                    *ptr.as_ref().borrow_mut() = Some((file, is_dir, path));
                }
            }
        } else {
            icon.set_from_gicon(&icon_for_info(&info, false));
            icon.set_pixel_size(size);
            box_.remove_css_class("empty-folder");
        }
    });
    factory.connect_unbind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        if let Some(box_) = item.child().and_downcast::<gtk::Box>() {
            clear_file_target(&box_);
        }
    });

    let view = gtk::GridView::new(Some(selection.clone()), Some(factory));
    view.set_enable_rubberband(false);
    view.set_max_columns(12);
    view.set_min_columns(2);
    view.add_css_class("file-grid");
    view
}
