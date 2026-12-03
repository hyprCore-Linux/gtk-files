//! Main application window: sidebar, toolbar, tabs, actions.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4 as gtk;
use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::*;
use gtk::prelude::*;

use crate::archive::{self, CompressFormat};
use crate::clipboard::{self, ClipOp, SharedClipboard};
use crate::config::Config;
use crate::file_ops;
use crate::find_in_files;
use crate::iso_write;
use crate::network;
use crate::open_with;
use crate::pathbar::PathBar;
use crate::places;
use crate::prefs;
use crate::properties;
use crate::scripts::{self, ConvertFormat};
use crate::search::SearchBar;
use crate::sidebar::{Place, Sidebar};
use crate::sync_setup;
use crate::sync_status;
use crate::tab::{FolderTab, ViewMode};
use crate::templates;
use crate::terminal_panel::TerminalPanel;
use crate::util::{self, show_error};

pub struct FilesWindow {
    pub window: gtk::ApplicationWindow,
    pub config: Rc<RefCell<Config>>,
    pub(crate) clipboard: SharedClipboard,
    notebook: gtk::Notebook,
    tabs: RefCell<Vec<Rc<FolderTab>>>,
    /// File columns. The right notebook is kept alive while Dual Pane is off.
    files_paned: gtk::Paned,
    right_notebook: gtk::Notebook,
    right_tabs: RefCell<Vec<Rc<FolderTab>>>,
    active_right: Cell<bool>,
    /// Bumped whenever a pane is chosen, so a late tab-switch cannot steal it.
    pane_gen: Cell<u64>,
    dual_pane: gtk::Switch,
    dual_row: gtk::Box,
    dual_busy: Cell<bool>,
    git_colors: gtk::Switch,
    git_row: gtk::Box,
    /// True while the … bar is showing File / Edit / View / Go.
    menu_open: Cell<bool>,
    sidebar: Rc<Sidebar>,
    pathbar: Rc<PathBar>,
    search: Rc<SearchBar>,
    terminal: Rc<TerminalPanel>,
    find_in_files: Rc<find_in_files::FindInFilesPanel>,
    tools_notebook: gtk::Notebook,
    /// Page index of the Find in Files tab in `tools_notebook`.
    find_page: u32,
    back_btn: gtk::Button,
    forward_btn: gtk::Button,
    /// Visible only while browsing `trash:///`.
    empty_trash_btn: gtk::Button,
    /// Horizontal: Places sidebar | (files + bottom tools)
    paned: gtk::Paned,
    /// Vertical: file view | bottom tools (terminal / find in files)
    content_paned: gtk::Paned,
    /// Ctrl+Space: bottom tools are half the files+tools paned.
    terminal_half: Cell<bool>,
    /// Height restored by the second Ctrl+Space (config default ~200px).
    terminal_compact_height: Cell<i32>,
    /// Ignore a second Ctrl+Space in the same key event (accel + capture).
    terminal_toggle_at: Cell<Option<Instant>>,
    /// Paths captured when a file-view context menu opens (selection can clear
    /// when the popover steals focus).
    context_paths: RefCell<Option<Vec<PathBuf>>>,
    /// Header chip left of search: syncing status + current file names.
    sync_header: gtk::Box,
    sync_header_icon: gtk::Image,
    sync_header_label: gtk::Label,
}

impl FilesWindow {
    pub fn new(
        app: &gtk::Application,
        config: Rc<RefCell<Config>>,
        clipboard: SharedClipboard,
    ) -> Rc<Self> {
        let cfg = config.borrow().clone();
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("GTK Files")
            .default_width(cfg.window.width)
            .default_height(cfg.window.height)
            .build();

        let header = gtk::HeaderBar::new();
        gtk_theme::prepare_headerbar(&header);
        header.add_css_class("files-headerbar");

        let (app_menu, app_icons) = build_app_menu();

        // Same reveal as the other suite apps: … swaps for a horizontal
        // File / Edit / View / Go bar. Places stays the left column.
        let reveal_menubar = gtk_theme::install_reveal_menubar(
            &header,
            &window,
            "GTK Files",
            &app_menu,
            Some(&app_icons),
        );
        if let Some(title_box) = reveal_menubar.title.parent() {
            header.remove(&title_box);
        }

        let places_label = gtk::Label::new(Some("Places"));
        places_label.set_xalign(0.0);
        places_label.set_hexpand(true);
        let places_header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        places_header.add_css_class("places-header");
        places_header.set_valign(gtk::Align::Center);
        places_header.set_hexpand(false);
        places_header.set_margin_end(4);
        places_header.append(&places_label);
        places_header.set_size_request(cfg.window.sidebar_width, -1);

        let back_btn = gtk::Button::from_icon_name("go-previous-symbolic");
        back_btn.set_tooltip_text(Some("Back"));
        let forward_btn = gtk::Button::from_icon_name("go-next-symbolic");
        forward_btn.set_tooltip_text(Some("Forward"));
        let up_btn = gtk::Button::from_icon_name("go-up-symbolic");
        up_btn.set_tooltip_text(Some("Parent folder"));

        let nav = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        nav.add_css_class("linked");
        nav.append(&back_btn);
        nav.append(&forward_btn);
        nav.append(&up_btn);

        let pathbar = PathBar::new();
        // Keep breadcrumbs on the left (not as a centered title widget) so the
        // sync chip on the right can update without shifting folder location.
        pathbar.root.set_hexpand(true);
        pathbar.root.set_halign(gtk::Align::Fill);
        pathbar.root.set_margin_start(8);
        pathbar.root.set_margin_end(8);

        let toolbar_start = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        toolbar_start.add_css_class("files-toolbar-start");
        toolbar_start.set_hexpand(true);
        toolbar_start.set_halign(gtk::Align::Fill);
        toolbar_start.set_valign(gtk::Align::Center);
        toolbar_start.append(&places_header);
        toolbar_start.append(reveal_menubar.controls());
        toolbar_start.append(&nav);
        toolbar_start.append(&pathbar.root);
        header.pack_start(&toolbar_start);
        // Empty title widget — avoid HeaderBar mirroring window.set_title().
        header.set_title_widget(Some(&gtk::Label::new(None)));

        let search_btn = gtk::Button::from_icon_name("edit-find-symbolic");
        search_btn.set_tooltip_text(Some("Search files under this folder"));
        let view_btn = gtk::Button::from_icon_name("view-grid-symbolic");
        view_btn.set_tooltip_text(Some("Toggle list/grid view"));
        let empty_trash_btn = gtk::Button::with_label("Empty Trash");
        empty_trash_btn.set_tooltip_text(Some("Permanently delete all items in the Trash"));
        empty_trash_btn.add_css_class("destructive-action");
        empty_trash_btn.set_visible(false);

        let sync_header_icon = gtk::Image::from_icon_name("view-refresh-symbolic");
        sync_header_icon.set_pixel_size(16);
        sync_header_icon.set_halign(gtk::Align::Start);
        let sync_header_label = gtk::Label::new(None);
        sync_header_label.add_css_class("caption");
        sync_header_label.add_css_class("sync-header-label");
        sync_header_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        // Fixed character cell so filename changes do not reflow the header.
        sync_header_label.set_width_chars(24);
        sync_header_label.set_max_width_chars(24);
        sync_header_label.set_xalign(0.0);
        sync_header_label.set_halign(gtk::Align::Start);
        let sync_header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        sync_header.add_css_class("sync-header-status");
        sync_header.set_valign(gtk::Align::Center);
        sync_header.set_halign(gtk::Align::End);
        // Icon (16) + spacing (6) + ~24 monospace cells — keep allocation stable.
        sync_header.set_size_request(220, -1);
        sync_header.set_hexpand(false);
        sync_header.append(&sync_header_icon);
        sync_header.append(&sync_header_label);
        sync_header.set_visible(false);

        // pack_end order: first = rightmost. Dual Pane sits just left of those.
        let fw_slot: Rc<RefCell<Option<Rc<FilesWindow>>>> = Rc::new(RefCell::new(None));
        let dual_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        dual_row.set_valign(gtk::Align::Center);
        dual_row.set_margin_end(8);
        dual_row.set_tooltip_text(Some("Dual panel (Ctrl+Alt+N)"));
        dual_row.set_visible(false);
        let dual_label = gtk::Label::new(Some("Dual Panel"));
        dual_label.add_css_class("dim-label");
        let dual_pane = gtk::Switch::new();
        dual_pane.set_valign(gtk::Align::Center);
        dual_pane.set_tooltip_text(Some("Dual panel (Ctrl+Alt+N)"));
        dual_pane.set_active(cfg.view.dual_panel);
        dual_row.append(&dual_label);
        dual_row.append(&dual_pane);
        let git_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        git_row.set_valign(gtk::Align::Center);
        git_row.set_margin_end(8);
        git_row.set_tooltip_text(Some("Turn git folder colors on or off"));
        git_row.set_visible(false);
        let git_label = gtk::Label::new(Some("Git Colors"));
        git_label.add_css_class("dim-label");
        let git_colors = gtk::Switch::new();
        git_colors.set_valign(gtk::Align::Center);
        git_colors.set_tooltip_text(Some(
            "Blue added, orange modified, red deleted",
        ));
        git_colors.set_active(cfg.view.git_colors);
        git_row.append(&git_label);
        git_row.append(&git_colors);
        reveal_menubar.keep_open_on(&dual_row);
        reveal_menubar.keep_open_on(&git_row);
        header.pack_end(&view_btn);
        header.pack_end(&search_btn);
        // Fixed-width chip immediately left of the magnifying-glass.
        header.pack_end(&sync_header);
        // Pack after sync chip so it sits just left of search when Trash is open.
        header.pack_end(&empty_trash_btn);
        header.pack_end(&dual_row);
        header.pack_end(&git_row);
        window.set_titlebar(Some(&header));

        let sidebar = Sidebar::new();
        let search = SearchBar::new();

        let notebook = make_files_notebook();
        let right_notebook = make_files_notebook();

        let files_paned = gtk::Paned::new(gtk::Orientation::Horizontal);
        files_paned.set_hexpand(true);
        files_paned.set_vexpand(true);
        files_paned.set_resize_start_child(true);
        files_paned.set_resize_end_child(true);
        files_paned.set_shrink_start_child(true);
        files_paned.set_shrink_end_child(true);
        files_paned.set_wide_handle(true);
        files_paned.set_start_child(Some(&notebook));

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_hexpand(true);
        content.set_vexpand(true);
        content.append(&search.root);
        content.append(&files_paned);

        let terminal = TerminalPanel::new(&util::home_dir());

        // Placeholder; real panel wired after `fw` exists (needs callbacks).
        let tools_notebook = gtk::Notebook::new();
        tools_notebook.remove_css_class("frame");
        tools_notebook.set_scrollable(true);
        tools_notebook.set_hexpand(true);
        tools_notebook.set_vexpand(true);
        // Soft floor for the tools strip; shrink-end must be true below or VTE/Find
        // natural heights lock the divider and the handle feels stuck.
        tools_notebook.set_size_request(-1, 120);
        tools_notebook.add_css_class("gtk-content");
        terminal.root.set_hexpand(true);
        terminal.root.set_vexpand(true);
        terminal.root.set_size_request(-1, 80);
        let term_label = gtk::Label::new(Some("Terminal"));
        tools_notebook.append_page(&terminal.root, Some(&term_label));

        // Bottom tools (terminal / find in files) under the file view.
        let content_paned = gtk::Paned::new(gtk::Orientation::Vertical);
        content_paned.set_hexpand(true);
        content_paned.set_vexpand(true);
        content_paned.set_start_child(Some(&content));
        content_paned.set_end_child(Some(&tools_notebook));
        content_paned.set_resize_start_child(true);
        content_paned.set_shrink_start_child(true);
        // Keep bottom height stable on window resize, but allow the user to drag
        // past VTE / Find-in-Files natural size (shrink must be true).
        content_paned.set_resize_end_child(false);
        content_paned.set_shrink_end_child(true);
        content_paned.set_wide_handle(true);

        let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
        paned.set_start_child(Some(&sidebar.root));
        paned.set_end_child(Some(&content_paned));
        paned.set_resize_start_child(false);
        paned.set_shrink_start_child(false);
        paned.set_position(cfg.window.sidebar_width);

        // Keep Places header width aligned with the sidebar column.
        {
            let places = places_header.clone();
            paned.connect_notify_local(Some("position"), move |p, _| {
                let w = p.position().max(120);
                places.set_size_request(w, -1);
            });
        }

        window.set_child(Some(&paned));

        // Callbacks filled once `fw` exists (see `fw_slot` above — created with header).
        let on_reveal = {
            let slot = Rc::clone(&fw_slot);
            Rc::new(move |path: PathBuf| {
                let Some(fw) = slot.borrow().clone() else {
                    return;
                };
                fw.current_tab().reveal_path(&path);
                fw.sync_chrome();
            }) as Rc<dyn Fn(PathBuf)>
        };
        let on_open_folder = {
            let slot = Rc::clone(&fw_slot);
            Rc::new(move |folder: PathBuf| {
                let Some(fw) = slot.borrow().clone() else {
                    return;
                };
                fw.current_tab().navigate_path(&folder, true);
                fw.sync_chrome();
            }) as Rc<dyn Fn(PathBuf)>
        };
        let find_in_files =
            find_in_files::FindInFilesPanel::new(&window, on_reveal, on_open_folder);
        let find_label = gtk::Label::new(Some("Find in Files"));
        let find_page = tools_notebook.append_page(&find_in_files.root, Some(&find_label));

        let fw = Rc::new(Self {
            window: window.clone(),
            config: Rc::clone(&config),
            clipboard: {
                clipboard::set_active(Rc::clone(&clipboard));
                clipboard
            },
            notebook: notebook.clone(),
            tabs: RefCell::new(Vec::new()),
            files_paned: files_paned.clone(),
            right_notebook: right_notebook.clone(),
            right_tabs: RefCell::new(Vec::new()),
            active_right: Cell::new(false),
            pane_gen: Cell::new(0),
            dual_pane: dual_pane.clone(),
            dual_row: dual_row.clone(),
            dual_busy: Cell::new(false),
            git_colors: git_colors.clone(),
            git_row: git_row.clone(),
            menu_open: Cell::new(false),
            sidebar: Rc::clone(&sidebar),
            pathbar: Rc::clone(&pathbar),
            search: Rc::clone(&search),
            terminal: Rc::clone(&terminal),
            find_in_files: Rc::clone(&find_in_files),
            tools_notebook: tools_notebook.clone(),
            find_page,
            back_btn: back_btn.clone(),
            forward_btn: forward_btn.clone(),
            empty_trash_btn: empty_trash_btn.clone(),
            paned: paned.clone(),
            content_paned: content_paned.clone(),
            terminal_half: Cell::new(false),
            terminal_compact_height: Cell::new(compact_terminal_height(cfg.window.terminal_height)),
            terminal_toggle_at: Cell::new(None),
            context_paths: RefCell::new(None),
            sync_header: sync_header.clone(),
            sync_header_icon: sync_header_icon.clone(),
            sync_header_label: sync_header_label.clone(),
        });
        *fw_slot.borrow_mut() = Some(Rc::clone(&fw));
        fw.update_sync_header();
        {
            let fw2 = Rc::clone(&fw);
            fw.terminal.set_on_cwd_from_shell(move |path| {
                let tab = fw2.current_tab();
                if tab.is_trash() {
                    return;
                }
                if let Some(cur) = tab.location_path() {
                    let a = cur.canonicalize().unwrap_or(cur);
                    let b = path.canonicalize().unwrap_or(path.clone());
                    if a == b {
                        return;
                    }
                }
                // Do not call sync_chrome(): that force-feeds `cd` and would
                // wipe the command the user just typed.
                tab.navigate_path(&path, true);
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            empty_trash_btn.connect_clicked(move |_| {
                let tab = fw2.current_tab();
                file_ops::empty_trash(Some(&fw2.window), move || tab.refresh());
            });
        }

        // Place the divider so the bottom tools keep their configured height.
        {
            let vpaned = content_paned.clone();
            let term_h = cfg.window.terminal_height.max(120);
            window.connect_map(move |_| {
                let vpaned = vpaned.clone();
                glib::idle_add_local_once(move || {
                    let total = vpaned.height();
                    if total > term_h + 160 {
                        vpaned.set_position(total - term_h);
                    }
                });
            });
        }

        fw.install_actions(app);
        install_clipboard_shortcuts(&fw);

        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_activate(move |place| {
                fw2.open_place_in_current_tab(&place);
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_open_tab(move |place| {
                fw2.open_place_in_new_tab(&place);
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_open_window(move |place| {
                fw2.open_place_in_new_window(&place);
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_remove_sync_client(move || {
                let fw3 = Rc::clone(&fw2);
                sync_setup::confirm_remove_client(Some(&fw2.window), move || {
                    fw3.sidebar.rebuild();
                    fw3.sidebar.refresh_sync_soon();
                });
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_remove_sync_server(move || {
                let fw3 = Rc::clone(&fw2);
                sync_setup::confirm_remove_server(Some(&fw2.window), move || {
                    fw3.sidebar.refresh_sync_soon();
                });
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_client_status(move || {
                for tab in fw2.all_tabs() {
                    tab.refresh_sync_ui();
                }
                fw2.update_sync_header();
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_open_locations(move || {
                fw2.all_tabs().iter().map(|tab| tab.location()).collect()
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sidebar.set_on_leave_mount(move |root| {
                fw2.leave_mount(&root);
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            sync_setup::set_on_setup_progress(move || {
                fw2.sidebar.rebuild();
                fw2.sidebar.refresh_sync_if_changed();
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            pathbar.set_on_navigate(move |path| {
                fw2.current_tab().navigate_path(&path, true);
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            pathbar.set_on_open_tab(move |path| {
                fw2.open_path_in_new_tab(&path);
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            pathbar.set_on_open_window(move |path| {
                fw2.open_path_in_new_window(&path);
            });
        }

        // After pathbar/sidebar callbacks are wired — first tab syncs chrome into them.
        crate::git_status::set_colors_enabled(cfg.view.show_git_colors && cfg.view.git_colors);
        fw.add_tab(Some(gio::File::for_path(util::home_dir())));
        {
            let fw2 = Rc::clone(&fw);
            dual_pane.connect_active_notify(move |sw| {
                if fw2.dual_busy.get() {
                    return;
                }
                let on = sw.is_active();
                {
                    let mut c = fw2.config.borrow_mut();
                    c.view.dual_panel = on;
                    c.save();
                }
                if on {
                    fw2.open_dual_pane();
                } else {
                    fw2.close_dual_pane_view();
                }
            });
        }
        if cfg.view.show_dual_panel && cfg.view.dual_panel {
            fw.open_dual_pane();
        }
        {
            let fw2 = Rc::clone(&fw);
            git_colors.connect_active_notify(move |sw| {
                let on = sw.is_active();
                {
                    let mut c = fw2.config.borrow_mut();
                    c.view.git_colors = on;
                    c.save();
                }
                fw2.apply_git_color_setting();
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            reveal_menubar.hamburger().connect_toggled(move |btn| {
                fw2.menu_open.set(btn.is_active());
                fw2.sync_header_toggles();
            });
        }
        fw.wire_pane_switch(&right_notebook, true);

        {
            let fw2 = Rc::clone(&fw);
            search.set_on_changed(move |q| {
                let bar = Rc::clone(&fw2.search);
                fw2.current_tab().set_search_query(q, move |msg| {
                    bar.set_status(msg.as_deref());
                });
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            back_btn.connect_clicked(move |_| {
                fw2.current_tab().go_back();
                fw2.sync_chrome();
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            forward_btn.connect_clicked(move |_| {
                fw2.current_tab().go_forward();
                fw2.sync_chrome();
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            up_btn.connect_clicked(move |_| {
                fw2.current_tab().go_up();
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            search_btn.connect_clicked(move |_| fw2.search.toggle());
        }
        {
            let fw2 = Rc::clone(&fw);
            view_btn.connect_clicked(move |_| {
                fw2.current_tab().toggle_view_mode();
                let mode = fw2.current_tab().view_mode();
                fw2.config.borrow_mut().view.mode = match mode {
                    ViewMode::Grid => "grid".into(),
                    ViewMode::List => "list".into(),
                };
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            notebook.connect_switch_page(move |_, page, _| {
                let fw3 = Rc::clone(&fw2);
                let page = page.clone();
                fw2.note_pane(false);
                let gen = fw2.pane_gen.get();
                glib::idle_add_local_once(move || {
                    if fw3.pane_gen.get() != gen {
                        return;
                    }
                    // Sync terminal to the tab being shown (not only pathbar/sidebar).
                    if let Some(tab) = fw3.tab_for_page(&page) {
                        if let Some(p) = tab.location().path() {
                            fw3.terminal.sync_cwd_force(&p);
                        }
                        // feed_cd can leave focus in the VTE; reclaim after a beat
                        // so the terminal finishes processing input first.
                        let tab_focus = Rc::clone(&tab);
                        glib::timeout_add_local_once(
                            std::time::Duration::from_millis(75),
                            move || {
                                tab_focus.grab_files_focus();
                            },
                        );
                    }
                    fw3.sync_chrome();
                });
            });
        }
        {
            let fw2 = Rc::clone(&fw);
            window.connect_close_request(move |w| {
                if crate::iso_write::intercept_main_window_close(w.upcast_ref())
                    == glib::Propagation::Stop
                {
                    return glib::Propagation::Stop;
                }
                let mut c = fw2.config.borrow_mut();
                c.window.width = w.width();
                c.window.height = w.height();
                c.window.sidebar_width = fw2.paned.position();
                c.window.sidebar_visible = true;
                if fw2.terminal_half.get() {
                    c.window.terminal_height = fw2.terminal_compact_height.get();
                } else {
                    let total = fw2.content_paned.height();
                    let pos = fw2.content_paned.position();
                    if total > pos + 100 {
                        c.window.terminal_height = total - pos;
                    }
                }
                let tab = fw2.current_tab();
                c.view.show_hidden = tab.show_hidden();
                c.view.sort_by = tab.sort_by();
                c.view.sort_reversed = tab.sort_reversed();
                c.view.icon_size = tab.icon_size();
                c.view.thumbnail_size =
                    crate::config::thumbnail_name_for_pixels(tab.icon_size()).into();
                c.view.mode = match tab.view_mode() {
                    ViewMode::Grid => "grid".into(),
                    ViewMode::List => "list".into(),
                };
                c.save();
                glib::Propagation::Proceed
            });
        }

        // Open folder in a new tab; for files, open with the MIME default app.
        {
            let action = gio::SimpleAction::new("open-in-tab", None);
            let fw2 = Rc::clone(&fw);
            action.connect_activate(move |_, _| {
                fw2.action_open_in_tab();
            });
            fw.window.add_action(&action);
        }

        fw.sync_chrome();
        fw
    }

    pub fn present(&self) {
        self.window.present();
    }

    pub fn add_tab(self: &Rc<Self>, start: Option<gio::File>) -> Rc<FolderTab> {
        // Need Rc<Self> for wiring — callers always have the window in an Rc.
        // Use a lightweight approach: wire via callbacks set below from `new`/`add_tab_rc`.
        let tab = FolderTab::new(&self.config.borrow(), start);

        // Ellipsize inside the expanded tab slot (tab-expand on the notebook page).
        let title = gtk::Label::builder()
            .label(tab.title.borrow().as_str())
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .width_chars(4)
            .hexpand(true)
            .halign(gtk::Align::Fill)
            .single_line_mode(true)
            .xalign(0.0)
            .build();
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.set_focus_on_click(false);
        close.set_hexpand(false);
        close.set_valign(gtk::Align::Center);

        let tab_label = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tab_label.set_hexpand(true);
        tab_label.set_halign(gtk::Align::Fill);
        tab_label.set_valign(gtk::Align::Fill);
        tab_label.append(&title);
        tab_label.append(&close);

        let right = self.active_is_right();
        let notebook = if right {
            self.right_notebook.clone()
        } else {
            self.notebook.clone()
        };
        let page_idx = notebook.append_page(&tab.root, Some(&tab_label));
        notebook.set_tab_reorderable(&tab.root, true);
        notebook.set_tab_label(&tab.root, Some(&tab_label));
        {
            let page = notebook.page(&tab.root);
            page.set_tab_expand(true);
            page.set_tab_fill(true);
        }
        notebook.set_current_page(Some(page_idx));

        if right {
            self.right_tabs.borrow_mut().push(Rc::clone(&tab));
        } else {
            self.tabs.borrow_mut().push(Rc::clone(&tab));
        }
        install_files_tab_menu(self, &tab_label, &tab.root);
        self.watch_pane_focus(&tab);

        {
            let fw_self = Rc::clone(self);
            let notebook = notebook.clone();
            let root = tab.root.clone();
            close.connect_clicked(move |_| {
                if let Some(idx) = page_index_of(&notebook, &root) {
                    fw_self.close_page(&notebook, idx);
                }
            });
        }

        {
            let title = title.clone();
            let sidebar = Rc::clone(&self.sidebar);
            let pathbar = Rc::clone(&self.pathbar);
            let back = self.back_btn.clone();
            let forward = self.forward_btn.clone();
            let window = self.window.clone();
            let terminal = Rc::clone(&self.terminal);
            let tab_ref = Rc::clone(&tab);
            let fw = Rc::clone(self);
            tab.set_on_location(move |file| {
                let name = util::title_for_location(&file);
                title.set_text(&name);
                // The other column can navigate without stealing Places or the path bar.
                if !fw.tab_is_current(&tab_ref) {
                    return;
                }
                window.set_title(Some(&format!("{name} — GTK Files")));
                if util::is_trash_location(&file) {
                    sidebar.select_trash();
                    pathbar.set_location(Path::new("trash:///"));
                } else if util::is_recent_location(&file) {
                    sidebar.select_recent();
                    pathbar.set_location(Path::new("recent:///"));
                } else if util::is_bookmarks_location(&file) {
                    sidebar.select_bookmarks();
                    pathbar.set_location(Path::new("bookmarks:///"));
                } else if let Some(p) = file.path() {
                    if places::record_recent_folder(&p) {
                        sidebar.rebuild_debounced();
                    }
                    sidebar.select_path(&p);
                    pathbar.set_location(&p);
                    terminal.sync_cwd(&p);
                }
                back.set_sensitive(tab_ref.can_back());
                forward.set_sensitive(tab_ref.can_forward());
                fw.update_special_chrome();
                // Folder changed — drop any recursive search UI state.
                fw.search.clear_query();
            });
        }

        {
            let fw = Rc::clone(self);
            let tab2 = Rc::clone(&tab);
            tab.set_on_open(move |file, is_dir| {
                fw.activate_tab_pane(&tab2);
                fw.open_activated(&tab2, file, is_dir);
            });
        }

        {
            let fw = Rc::clone(self);
            let tab2 = Rc::clone(&tab);
            tab.set_on_middle(move |file, is_dir| {
                fw.activate_tab_pane(&tab2);
                fw.open_middle(file, is_dir);
            });
        }

        {
            let fw = Rc::clone(self);
            let tab2 = Rc::clone(&tab);
            tab.set_on_context(move |selection, anchor, x, y| {
                fw.activate_tab_pane(&tab2);
                show_context_menu(&fw, &anchor, selection, x, y);
            });
        }

        {
            let fw = Rc::clone(self);
            tab.set_on_sort(move |key, reversed| {
                let mut c = fw.config.borrow_mut();
                c.view.sort_by = key;
                c.view.sort_reversed = reversed;
            });
        }

        tab
    }

    /// Prefer paths captured for an open context menu; otherwise use the view selection.
    fn target_paths(&self) -> Vec<PathBuf> {
        self.context_paths
            .borrow()
            .clone()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| self.current_tab().selected_paths())
    }

    pub fn current_tab(&self) -> Rc<FolderTab> {
        if self.active_is_right() {
            if let Some(tab) = tab_on_notebook(&self.right_notebook, &self.right_tabs) {
                return tab;
            }
        }
        // Resolve by notebook page widget — tab reorder would desync a Vec index.
        if let Some(tab) = tab_on_notebook(&self.notebook, &self.tabs) {
            return tab;
        }
        let tabs = self.tabs.borrow();
        Rc::clone(tabs.last().expect("at least one tab"))
    }

    fn active_is_right(&self) -> bool {
        self.active_right.get() && self.files_paned.end_child().is_some()
    }

    /// New tabs opened from this folder stay in its column.
    fn activate_tab_pane(&self, tab: &Rc<FolderTab>) {
        self.note_pane(self.tab_in_right(tab));
    }

    fn note_pane(&self, right: bool) {
        self.pane_gen.set(self.pane_gen.get().wrapping_add(1));
        self.active_right
            .set(right && self.files_paned.end_child().is_some());
    }

    fn tab_is_current(&self, tab: &Rc<FolderTab>) -> bool {
        let tabs = if self.tab_in_right(tab) {
            &self.right_tabs
        } else {
            &self.tabs
        };
        let notebook = if self.tab_in_right(tab) {
            &self.right_notebook
        } else {
            &self.notebook
        };
        let Some(current) = tab_on_notebook(notebook, tabs) else {
            return false;
        };
        Rc::ptr_eq(&current, tab) && self.tab_in_right(tab) == self.active_is_right()
    }

    fn tab_in_right(&self, tab: &Rc<FolderTab>) -> bool {
        self.right_tabs.borrow().iter().any(|t| Rc::ptr_eq(t, tab))
    }

    fn all_tabs(&self) -> Vec<Rc<FolderTab>> {
        let mut tabs = self.tabs.borrow().clone();
        tabs.extend(self.right_tabs.borrow().iter().cloned());
        tabs
    }

    fn tab_for_page(&self, page: &gtk::Widget) -> Option<Rc<FolderTab>> {
        for tabs in [&self.tabs, &self.right_tabs] {
            if let Some(tab) = tabs.borrow().iter().find(|t| {
                let root: gtk::Widget = t.root.clone().upcast();
                &root == page
            }).cloned() {
                return Some(tab);
            }
        }
        None
    }

    fn watch_pane_focus(self: &Rc<Self>, tab: &Rc<FolderTab>) {
        for view in [
            tab.list_view.clone().upcast::<gtk::Widget>(),
            tab.grid_view.clone().upcast::<gtk::Widget>(),
        ] {
            let fw = Rc::clone(self);
            let tab = Rc::clone(tab);
            let focus = gtk::EventControllerFocus::new();
            focus.connect_enter(move |_| {
                fw.note_pane(fw.tab_in_right(&tab));
                fw.sync_chrome();
            });
            view.add_controller(focus);
        }
    }

    fn wire_pane_switch(self: &Rc<Self>, notebook: &gtk::Notebook, right: bool) {
        let fw = Rc::clone(self);
        notebook.connect_switch_page(move |_, page, _| {
            let fw = Rc::clone(&fw);
            let page = page.clone();
            fw.note_pane(right);
            let gen = fw.pane_gen.get();
            glib::idle_add_local_once(move || {
                if fw.pane_gen.get() != gen {
                    return;
                }
                if let Some(tab) = fw.tab_for_page(&page) {
                    if let Some(p) = tab.location().path() {
                        fw.terminal.sync_cwd_force(&p);
                    }
                    tab.grab_files_focus();
                }
                fw.sync_chrome();
            });
        });
    }

    /// Right-hand folder column at half the width. The left column stays put.
    fn open_dual_pane(self: &Rc<Self>) {
        if self.files_paned.end_child().is_some() {
            self.sync_dual_switch(true);
            self.place_files_half();
            return;
        }
        self.files_paned.set_end_child(Some(&self.right_notebook));
        self.active_right.set(true);
        if self.right_tabs.borrow().is_empty() {
            let start = tab_on_notebook(&self.notebook, &self.tabs)
                .map(|t| t.location())
                .unwrap_or_else(|| gio::File::for_path(util::home_dir()));
            let tab = self.add_tab(Some(start));
            tab.grab_files_focus();
        } else if let Some(tab) = tab_on_notebook(&self.right_notebook, &self.right_tabs) {
            tab.grab_files_focus();
        }
        self.sync_chrome();
        self.sync_dual_switch(true);
        self.place_files_half();
    }

    fn close_dual_pane_view(&self) {
        self.active_right.set(false);
        self.files_paned.set_end_child(None::<&gtk::Widget>);
        if let Some(tab) = tab_on_notebook(&self.notebook, &self.tabs) {
            tab.grab_files_focus();
        }
        self.sync_chrome();
    }

    fn sync_header_toggles(&self) {
        let open = self.menu_open.get();
        let view = self.config.borrow().view.clone();
        self.dual_row.set_visible(open && view.show_dual_panel);
        self.git_row.set_visible(open && view.show_git_colors);
    }

    fn apply_git_color_setting(&self) {
        let on = {
            let view = &self.config.borrow().view;
            view.show_git_colors && view.git_colors
        };
        crate::git_status::set_colors_enabled(on);
        for tab in self.tabs.borrow().iter() {
            tab.apply_git_colors(on);
        }
        for tab in self.right_tabs.borrow().iter() {
            tab.apply_git_colors(on);
        }
    }

    fn close_dual_pane(&self) {
        self.close_dual_pane_view();
        self.sync_dual_switch(false);
    }

    fn sync_dual_switch(&self, on: bool) {
        if self.dual_pane.is_active() == on {
            return;
        }
        let was = self.dual_busy.get();
        self.dual_busy.set(true);
        self.dual_pane.set_active(on);
        self.dual_busy.set(was);
    }

    fn place_files_half(&self) {
        let paned = self.files_paned.clone();
        glib::idle_add_local(move || {
            let w = paned.width();
            if w > 1 {
                paned.set_position(w / 2);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    pub fn sync_chrome(&self) {
        let tab = self.current_tab();
        let file = tab.location();
        self.window.set_title(Some(&format!(
            "{} — GTK Files",
            util::title_for_location(&file)
        )));
        if util::is_trash_location(&file) {
            self.sidebar.select_trash();
            self.pathbar.set_location(Path::new("trash:///"));
        } else if util::is_recent_location(&file) {
            self.sidebar.select_recent();
            self.pathbar.set_location(Path::new("recent:///"));
        } else if util::is_bookmarks_location(&file) {
            self.sidebar.select_bookmarks();
            self.pathbar.set_location(Path::new("bookmarks:///"));
        } else if let Some(p) = file.path() {
            self.sidebar.select_path(&p);
            self.pathbar.set_location(&p);
            self.terminal.sync_cwd_force(&p);
        } else {
            // Remote URI (sftp:// …) — show the URI in the path bar.
            let uri = file.uri().to_string();
            self.pathbar.set_location(Path::new(&uri));
        }
        self.back_btn.set_sensitive(tab.can_back());
        self.forward_btn.set_sensitive(tab.can_forward());
        self.update_special_chrome();
        self.update_sync_header();
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.borrow().len()
    }

    fn update_special_chrome(&self) {
        let tab = self.current_tab();
        self.empty_trash_btn.set_visible(tab.is_trash());
        // New Folder does not apply inside trash:/// or the Recent view.
        if let Some(action) = self.window.lookup_action("new-folder") {
            action
                .downcast_ref::<gio::SimpleAction>()
                .map(|a| a.set_enabled(!(tab.is_trash() || tab.is_recent() || tab.is_bookmarks())));
        }
    }

    /// Update the header-bar sync chip (fixed on the right of the path bar).
    pub fn update_sync_header(&self) {
        let Some(status) = sync_status::load_client_status() else {
            self.sync_header.set_visible(false);
            return;
        };
        // Only show when a client is configured / status file is live.
        if sync_status::client_sync_root().is_none() {
            self.sync_header.set_visible(false);
            return;
        }
        let Some(msg) = status.header_message() else {
            self.sync_header.set_visible(false);
            return;
        };
        // Text is already padded to a fixed width; keep icon stable while busy
        // so the chip allocation does not twitch between files.
        self.sync_header_label.set_text(&msg);
        self.sync_header.set_tooltip_text(Some(&status.header_tooltip()));
        self.sync_header_icon
            .set_icon_name(Some("view-refresh-symbolic"));
        self.sync_header.set_visible(true);
    }

    fn place_to_file(place: &Place) -> gio::File {
        match place {
            Place::Path(p) => gio::File::for_path(p),
            Place::Uri(uri) => gio::File::for_uri(uri),
            Place::Trash => util::trash_file(),
            Place::Recent => util::recent_file(),
            Place::Bookmarks => util::bookmarks_file(),
            Place::ConnectNetwork | Place::SetupSync => {
                gio::File::for_path(network::network_home_dir())
            }
        }
    }

    fn open_place_in_current_tab(self: &Rc<Self>, place: &Place) {
        match place {
            Place::Recent => {
                self.current_tab().navigate(util::recent_file(), true);
            }
            Place::Bookmarks => {
                self.current_tab().navigate(util::bookmarks_file(), true);
            }
            Place::ConnectNetwork => {
                self.action_connect_server();
                return;
            }
            Place::SetupSync => {
                self.action_setup_sync();
                return;
            }
            Place::Path(p) => self.current_tab().navigate_path(p, true),
            Place::Uri(uri) => {
                // Mount if needed, then open.
                let fw = Rc::clone(self);
                let uri = uri.clone();
                network::mount_and_open(&self.window, &uri, Rc::new(move |file| {
                    fw.current_tab().navigate(file, true);
                    let fw2 = Rc::clone(&fw);
                    glib::idle_add_local_once(move || {
                        fw2.sidebar.rebuild();
                        fw2.sync_chrome();
                    });
                }));
                return;
            }
            Place::Trash => self.current_tab().navigate(util::trash_file(), true),
        }
        self.sync_chrome();
    }

    fn open_place_in_new_tab(self: &Rc<Self>, place: &Place) {
        if matches!(place, Place::ConnectNetwork) {
            self.action_connect_server();
            return;
        }
        if matches!(place, Place::SetupSync) {
            self.action_setup_sync();
            return;
        }
        self.add_tab(Some(Self::place_to_file(place)));
        self.sync_chrome();
    }

    fn open_place_in_new_window(self: &Rc<Self>, place: &Place) {
        if matches!(place, Place::ConnectNetwork) {
            self.action_connect_server();
            return;
        }
        if matches!(place, Place::SetupSync) {
            self.action_setup_sync();
            return;
        }
        let Some(app) = self.window.application() else {
            return;
        };
        let new = FilesWindow::new(&app, Rc::clone(&self.config), Rc::clone(&self.clipboard));
        new.current_tab().navigate(Self::place_to_file(place), true);
        new.sync_chrome();
        new.present();
    }

    fn open_path_in_new_tab(self: &Rc<Self>, path: &Path) {
        if util::is_trash_path(path) {
            self.add_tab(Some(util::trash_file()));
            self.sync_chrome();
            return;
        }
        if util::is_recent_path(path) {
            self.add_tab(Some(util::recent_file()));
            self.sync_chrome();
            return;
        }
        if util::is_bookmarks_path(path) {
            self.add_tab(Some(util::bookmarks_file()));
            self.sync_chrome();
            return;
        }
        if !path.exists() {
            return;
        }
        self.add_tab(Some(gio::File::for_path(path)));
        self.sync_chrome();
    }

    fn open_path_in_new_window(&self, path: &Path) {
        if util::is_trash_path(path) {
            let Some(app) = self.window.application() else {
                return;
            };
            let new = FilesWindow::new(&app, Rc::clone(&self.config), Rc::clone(&self.clipboard));
            new.current_tab().navigate(util::trash_file(), true);
            new.sync_chrome();
            new.present();
            return;
        }
        if util::is_recent_path(path) {
            let Some(app) = self.window.application() else {
                return;
            };
            let new = FilesWindow::new(&app, Rc::clone(&self.config), Rc::clone(&self.clipboard));
            new.current_tab().navigate(util::recent_file(), true);
            new.sync_chrome();
            new.present();
            return;
        }
        if util::is_bookmarks_path(path) {
            let Some(app) = self.window.application() else {
                return;
            };
            let new = FilesWindow::new(&app, Rc::clone(&self.config), Rc::clone(&self.clipboard));
            new.current_tab().navigate(util::bookmarks_file(), true);
            new.sync_chrome();
            new.present();
            return;
        }
        if !path.exists() {
            return;
        }
        let Some(app) = self.window.application() else {
            return;
        };
        let new = FilesWindow::new(&app, Rc::clone(&self.config), Rc::clone(&self.clipboard));
        new.current_tab()
            .navigate(gio::File::for_path(path), true);
        new.sync_chrome();
        new.present();
    }

    fn install_actions(self: &Rc<Self>, _app: &gtk::Application) {
        let win = &self.window;

        {
            let act_theme = gio::SimpleAction::new_stateful(
                "theme",
                Some(glib::VariantTy::STRING),
                &gtk_theme::load_theme_id().to_variant(),
            );
            act_theme.connect_activate(move |action, param| {
                let Some(id) = param.and_then(|p| p.get::<String>()) else {
                    return;
                };
                gtk_theme::select_theme(&id, |_| {});
                action.set_state(&id.to_variant());
            });
            win.add_action(&act_theme);

            let fw = Rc::clone(self);
            gtk_theme::watch_theme(move |profile| {
                fw.terminal.apply_theme_profile(profile);
                if let Some(action) = fw.window.lookup_action("theme") {
                    action
                        .downcast_ref::<gio::SimpleAction>()
                        .map(|a| a.set_state(&profile.id.to_variant()));
                }
            });
            gtk_theme::install_open_theme_editor_action(win);
        }

        bind(win, "setup-sync", self, |fw, _, _| {
            fw.action_setup_sync();
        });

        bind(win, "new-tab", self, |fw, _, _| {
            fw.add_tab(Some(fw.current_tab().location()));
        });
        bind(win, "close-tab", self, |fw, _, _| {
            fw.close_current_tab();
        });
        bind(win, "dual-pane", self, |fw, _, _| {
            if !fw.config.borrow().view.show_dual_panel {
                return;
            }
            fw.dual_pane.set_active(!fw.dual_pane.is_active());
        });
        {
            let show = self.config.borrow().view.show_dual_panel;
            let action = gio::SimpleAction::new_stateful(
                "show-dual-panel",
                None,
                &show.to_variant(),
            );
            let fw = Rc::clone(self);
            action.connect_change_state(move |action, state| {
                let active = state.and_then(|s| s.get::<bool>()).unwrap_or(false);
                {
                    let mut c = fw.config.borrow_mut();
                    c.view.show_dual_panel = active;
                    c.save();
                }
                fw.sync_header_toggles();
                if active {
                    if fw.dual_pane.is_active() {
                        fw.open_dual_pane();
                    }
                } else {
                    fw.close_dual_pane_view();
                }
                action.set_state(&active.to_variant());
            });
            win.add_action(&action);
        }
        {
            let show = self.config.borrow().view.show_git_colors;
            let action = gio::SimpleAction::new_stateful(
                "show-git-colors",
                None,
                &show.to_variant(),
            );
            let fw = Rc::clone(self);
            action.connect_change_state(move |action, state| {
                let active = state.and_then(|s| s.get::<bool>()).unwrap_or(false);
                {
                    let mut c = fw.config.borrow_mut();
                    c.view.show_git_colors = active;
                    c.save();
                }
                fw.sync_header_toggles();
                fw.apply_git_color_setting();
                action.set_state(&active.to_variant());
            });
            win.add_action(&action);
        }
        bind(win, "new-window", self, |fw, _, _| {
            let app = fw.window.application().unwrap();
            let new = FilesWindow::new(&app, Rc::clone(&fw.config), Rc::clone(&fw.clipboard));
            new.present();
        });
        bind(win, "go-back", self, |fw, _, _| {
            fw.current_tab().go_back();
            fw.sync_chrome();
        });
        bind(win, "go-forward", self, |fw, _, _| {
            fw.current_tab().go_forward();
            fw.sync_chrome();
        });
        bind(win, "go-up", self, |fw, _, _| {
            fw.current_tab().go_up();
        });
        bind(win, "go-home", self, |fw, _, _| {
            fw.current_tab()
                .navigate(gio::File::for_path(util::home_dir()), true);
        });
        bind(win, "reload", self, |fw, _, _| {
            fw.current_tab().refresh();
        });
        bind(win, "edit-location", self, |fw, _, _| {
            fw.pathbar.show_entry();
        });
        bind(win, "clear-terminal", self, |fw, _, _| {
            fw.terminal.clear_screen();
        });
        bind(win, "terminal-half-height", self, |fw, _, _| {
            fw.action_terminal_half_height();
        });
        bind(win, "open-folder", self, |fw, _, _| fw.action_open_folder());
        bind(win, "new-terminal", self, |fw, _, _| {
            fw.action_new_terminal();
        });
        bind(win, "search", self, |fw, _, _| {
            fw.search.toggle();
        });
        bind(win, "find-in-files", self, |fw, _, _| {
            fw.action_find_in_files();
        });
        bind(win, "toggle-view", self, |fw, _, _| {
            fw.current_tab().toggle_view_mode();
        });
        bind(win, "show-hidden", self, |fw, _, _| {
            let tab = fw.current_tab();
            let next = !tab.show_hidden();
            tab.set_show_hidden(next);
            fw.config.borrow_mut().view.show_hidden = next;
        });
        for (name, size) in [
            ("thumb-small", "small"),
            ("thumb-medium", "medium"),
            ("thumb-large", "large"),
            ("thumb-larger", "larger"),
            ("thumb-largest", "largest"),
        ] {
            let size = size.to_string();
            bind(win, name, self, move |fw, _, _| {
                fw.config.borrow_mut().set_thumbnail_size(&size);
                let px = fw.config.borrow().view.icon_size;
                for tab in fw.tabs.borrow().iter() {
                    tab.set_icon_size(px);
                }
                fw.config.borrow().save();
            });
        }
        bind(win, "select-all", self, |fw, _, _| {
            fw.current_tab().select_all();
        });
        bind(win, "new-folder", self, |fw, _, _| fw.action_new_folder());
        bind(win, "add-to-folder", self, |fw, _, _| {
            fw.action_add_to_folder()
        });
        bind(win, "new-file", self, |fw, _, _| fw.action_new_file());
        {
            let action = gio::SimpleAction::new(
                "create-from-template",
                Some(glib::VariantTy::STRING),
            );
            let fw = Rc::clone(self);
            action.connect_activate(move |_, param| {
                let Some(name) = param.and_then(|p| p.get::<String>()) else {
                    return;
                };
                fw.action_create_from_template(&name);
            });
            win.add_action(&action);
        }
        bind(win, "cut", self, |fw, _, _| fw.action_cut_copy(ClipOp::Cut));
        bind(win, "copy", self, |fw, _, _| fw.action_cut_copy(ClipOp::Copy));
        bind(win, "copy-name", self, |fw, _, _| fw.action_copy_name());
        bind(win, "copy-path", self, |fw, _, _| fw.action_copy_path());
        bind(win, "copy-name-path", self, |fw, _, _| fw.action_copy_name_path());
        bind(win, "copy-link-target", self, |fw, _, _| fw.action_copy_link_target());
        bind(win, "show-link-target", self, |fw, _, _| fw.action_show_link_target());
        bind(win, "goto-link-target", self, |fw, _, _| fw.action_goto_link_target());
        bind(win, "add-favorite", self, |fw, _, _| fw.action_add_favorite());
        bind(win, "remove-bookmark", self, |fw, _, _| fw.action_remove_bookmark());
        bind(win, "add-bookmark", self, |fw, _, _| fw.action_add_bookmark());
        bind(win, "connect-server", self, |fw, _, _| fw.action_connect_server());
        bind(win, "show-deleted", self, |fw, _, _| fw.action_toggle_show_deleted());
        bind(win, "restore-version", self, |fw, _, _| fw.action_restore_version());
        bind(win, "paste", self, |fw, _, _| fw.action_paste());
        bind(win, "paste-into", self, |fw, _, _| fw.action_paste_into());
        bind(win, "duplicate", self, |fw, _, _| fw.action_duplicate());
        bind(win, "create-link", self, |fw, _, _| fw.action_create_link());
        bind(win, "trash", self, |fw, _, _| fw.action_trash());
        bind(win, "delete", self, |fw, _, _| fw.action_delete());
        bind(win, "rename", self, |fw, _, _| fw.action_rename());
        bind(win, "properties", self, |fw, _, _| fw.action_properties());
        bind(win, "open", self, |fw, _, _| fw.action_open());
        bind(win, "open-with", self, |fw, _, _| fw.action_open_with());
        bind(win, "open-item-location", self, |fw, _, _| {
            fw.action_open_item_location();
        });
        for format in [
            ConvertFormat::Jpeg,
            ConvertFormat::Png,
            ConvertFormat::Pdf,
            ConvertFormat::Webp,
        ] {
            bind(win, format.action_name(), self, move |fw, _, _| {
                fw.action_convert(format);
            });
        }
        bind(win, "extract-here", self, |fw, _, _| fw.action_extract_here());
        bind(win, "write-iso", self, |fw, _, _| fw.action_write_iso());
        for format in [CompressFormat::Zip, CompressFormat::TarGz] {
            bind(win, format.action_name(), self, move |fw, _, _| {
                fw.action_compress(format);
            });
        }
        bind(win, "preferences", self, |fw, _, _| {
            let config = Rc::clone(&fw.config);
            let fw2 = Rc::clone(fw);
            prefs::show_preferences(Some(&fw.window), config, move |theme| {
                let cfg = fw2.config.borrow().clone();
                for tab in fw2.tabs.borrow().iter() {
                    tab.apply_config(&cfg);
                }
                if let Some(profile) = theme {
                    fw2.terminal.apply_theme_profile(profile);
                }
            });
        });
        bind(win, "empty-trash", self, |fw, _, _| {
            let tab = fw.current_tab();
            file_ops::empty_trash(Some(&fw.window), move || tab.refresh());
        });

        for (name, key) in [
            ("sort-name", "name"),
            ("sort-size", "size"),
            ("sort-type", "type"),
            ("sort-modified", "modified"),
        ] {
            let key = key.to_string();
            bind(win, name, self, move |fw, _, _| {
                let folders = fw.config.borrow().view.sort_folders_first;
                let rev = fw.config.borrow().view.sort_reversed;
                fw.current_tab().set_sort(&key, folders, rev);
                fw.config.borrow_mut().view.sort_by = key.clone();
            });
        }
    }

    fn close_current_tab(self: &Rc<Self>) {
        let notebook = if self.active_is_right() {
            self.right_notebook.clone()
        } else {
            self.notebook.clone()
        };
        let page = notebook.current_page().unwrap_or(0);
        self.close_page(&notebook, page);
    }

    fn close_tab_at(self: &Rc<Self>, page: u32) {
        self.close_page(&self.notebook.clone(), page);
    }

    fn close_page(self: &Rc<Self>, notebook: &gtk::Notebook, page: u32) {
        let right = notebook == &self.right_notebook;
        let page_widget = notebook.nth_page(Some(page));
        notebook.remove_page(Some(page));
        if let Some(widget) = page_widget {
            let tabs = if right { &self.right_tabs } else { &self.tabs };
            tabs.borrow_mut().retain(|t| {
                let root: gtk::Widget = t.root.clone().upcast();
                root != widget
            });
        }
        let empty = if right {
            self.right_tabs.borrow().is_empty()
        } else {
            self.tabs.borrow().is_empty()
        };
        if empty {
            if right {
                self.active_right.set(true);
                let tab = self.add_tab(Some(gio::File::for_path(util::home_dir())));
                tab.grab_files_focus();
                self.sync_chrome();
            } else if self.right_tabs.borrow().is_empty()
                || self.files_paned.end_child().is_none()
            {
                // No permanent home tab — closing the last tab closes the window.
                self.window.close();
            } else {
                self.active_right.set(false);
                let tab = self.add_tab(Some(gio::File::for_path(util::home_dir())));
                tab.grab_files_focus();
                self.sync_chrome();
            }
        } else {
            self.sync_chrome();
        }
    }

    /// Folders → new tab; files → default app for their MIME type.
    fn action_open_in_tab(self: &Rc<Self>) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        let mut rebuilt = false;
        for path in paths {
            if path.is_dir() {
                self.add_tab(Some(gio::File::for_path(&path)));
            } else if path.is_file() {
                if places::record_recent_for_file(&path) {
                    rebuilt = true;
                }
                util::open_file_default(Some(&self.window), &gio::File::for_path(&path));
            }
        }
        if rebuilt {
            self.sidebar.rebuild_debounced();
        }
    }

    fn notebook_of(&self, widget: &gtk::Widget) -> Option<(gtk::Notebook, u32)> {
        for notebook in [&self.notebook, &self.right_notebook] {
            if let Some(idx) = page_index_of(notebook, widget) {
                return Some((notebook.clone(), idx));
            }
        }
        None
    }

    /// Move a folder tab into a brand-new window (shell stays on the remaining tabs).
    fn move_tab_to_new_window(self: &Rc<Self>, page: u32) {
        self.move_tab_to_new_window_from(&self.notebook.clone(), page);
    }

    fn move_tab_to_new_window_from(self: &Rc<Self>, notebook: &gtk::Notebook, page: u32) {
        let location = notebook.nth_page(Some(page)).and_then(|widget| {
            self.tab_for_page(&widget).map(|t| t.location())
        });
        let Some(location) = location else {
            return;
        };
        let Some(app) = self.window.application() else {
            return;
        };
        // Don't leave the source window empty without a tab.
        if notebook.n_pages() <= 1 && self.tabs.borrow().len() + self.right_tabs.borrow().len() <= 1 {
            let new = FilesWindow::new(&app, Rc::clone(&self.config), Rc::clone(&self.clipboard));
            // Replace the default home tab with this location.
            if let Some(p) = location.path() {
                new.current_tab().navigate_path(&p, true);
            } else {
                new.current_tab().navigate(location, true);
            }
            new.present();
            return;
        }
        self.close_page(notebook, page);
        let new = FilesWindow::new(&app, Rc::clone(&self.config), Rc::clone(&self.clipboard));
        if let Some(p) = location.path() {
            new.current_tab().navigate_path(&p, true);
        } else {
            new.current_tab().navigate(location, true);
        }
        new.present();
    }

    fn action_cut_copy(&self, op: ClipOp) {
        let selected = self.current_tab().selected_paths();
        let context = self
            .context_paths
            .borrow()
            .clone()
            .filter(|p| !p.is_empty())
            .unwrap_or_default();
        let mut paths = selected;
        if paths.is_empty() {
            paths = context;
        }
        if paths.is_empty() {
            return;
        }
        clipboard::set_files(&self.clipboard, paths, op, &self.window);
        self.refresh_clipboard_visuals();
    }

    fn refresh_clipboard_visuals(&self) {
        for tab in self.all_tabs() {
            tab.refresh_clipboard_ui();
        }
    }

    fn action_copy_name(&self) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        let names = paths.iter().filter_map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
        });
        self.window
            .clipboard()
            .set_text(&places::quoted_list(names));
    }

    fn action_copy_path(&self) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        let items = paths.iter().map(|p| p.display().to_string());
        self.window
            .clipboard()
            .set_text(&places::quoted_list(items));
    }

    fn action_copy_name_path(&self) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        // Full paths, quoted and space-separated:
        // "/path/to/a" "/path/to/b"
        let items = paths.iter().map(|p| p.display().to_string());
        self.window
            .clipboard()
            .set_text(&places::quoted_list(items));
    }

    /// Copy a symlink's destination path (as stored in the link) to the clipboard.
    fn action_copy_link_target(&self) {
        let paths = self.target_paths();
        let Some(path) = paths.first() else {
            return;
        };
        let Some(target) = util::symlink_target(path) else {
            show_error(
                Some(&self.window),
                "Copy Link Target",
                "This item is not a symbolic link.",
            );
            return;
        };
        self.window
            .clipboard()
            .set_text(&target.to_string_lossy());
    }

    /// Show a dialog with the link's raw target and its resolved absolute path.
    fn action_show_link_target(&self) {
        let paths = self.target_paths();
        let Some(path) = paths.first() else {
            return;
        };
        let Some(raw) = util::symlink_target(path) else {
            show_error(
                Some(&self.window),
                "Show Link Target",
                "This item is not a symbolic link.",
            );
            return;
        };
        let resolved = util::resolved_symlink_target(path);
        let link_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let mut detail = format!("{link_name}\n\nLink target:\n{}", raw.display());
        if let Some(resolved) = resolved {
            if resolved != raw {
                detail.push_str(&format!("\n\nResolved path:\n{}", resolved.display()));
            }
            if !resolved.exists() {
                detail.push_str("\n\n⚠ Target does not exist (broken link).");
            }
        }
        gtk_theme::present_message(Some(&self.window), "Symbolic Link", &detail);
    }

    /// Navigate to a symlink's target: directories open, files are revealed.
    fn action_goto_link_target(&self) {
        let paths = self.target_paths();
        let Some(path) = paths.first() else {
            return;
        };
        let Some(resolved) = util::resolved_symlink_target(path) else {
            show_error(
                Some(&self.window),
                "Go to Link Target",
                "This item is not a symbolic link.",
            );
            return;
        };
        if !resolved.exists() {
            show_error(
                Some(&self.window),
                "Go to Link Target",
                &format!("Target does not exist:\n{}", resolved.display()),
            );
            return;
        }
        if resolved.is_dir() {
            self.current_tab().navigate_path(&resolved, true);
        } else {
            self.current_tab().reveal_path(&resolved);
        }
        self.sync_chrome();
    }

    fn action_add_favorite(&self) {
        let paths = self.target_paths();
        let mut added = false;
        for path in paths {
            let target = if path.is_dir() {
                path
            } else {
                path.parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or(path)
            };
            if places::add_favorite(&target) {
                added = true;
            }
        }
        if added {
            self.sidebar.rebuild();
        }
    }

    fn action_add_bookmark(&self) {
        let paths = self.target_paths();
        let mut added = false;
        for path in paths {
            let target = if path.is_dir() {
                path
            } else {
                path.parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or(path)
            };
            if places::add_bookmark(&target) {
                added = true;
            }
        }
        if added {
            self.sidebar.rebuild();
            if self.current_tab().is_bookmarks() {
                self.current_tab().refresh();
            }
        }
    }

    fn action_remove_bookmark(&self) {
        let paths = self.target_paths();
        let mut removed = false;
        for path in paths {
            let target = if path.is_dir() {
                path
            } else {
                path.parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or(path)
            };
            if places::remove_bookmark(&target) {
                removed = true;
            }
        }
        if removed {
            self.sidebar.rebuild();
            if self.current_tab().is_bookmarks() {
                self.current_tab().refresh();
            }
        }
    }

    fn action_connect_server(self: &Rc<Self>) {
        let fw = Rc::clone(self);
        network::show_network_picker(
            &self.window,
            Rc::new(move |file| {
                fw.current_tab().navigate(file, true);
                let fw2 = Rc::clone(&fw);
                glib::idle_add_local_once(move || {
                    fw2.sidebar.rebuild();
                    fw2.sync_chrome();
                });
            }),
        );
    }

    fn action_setup_sync(self: &Rc<Self>) {
        let folder = self.current_tab().location_path();
        sync_setup::launch_setup_sync(Some(&self.window), folder.as_deref());
        self.sidebar.refresh_sync_soon();
    }

    fn action_toggle_show_deleted(&self) {
        let tab = self.current_tab();
        let Some(dir) = tab.location_path() else {
            return;
        };
        if !sync_status::is_under_sync_root(&dir) {
            show_error(
                Some(&self.window),
                "Show deleted",
                "Open a folder inside the gtk-sync client sync root first.",
            );
            return;
        }
        tab.set_show_deleted(!tab.show_deleted());
    }

    fn action_restore_version(self: &Rc<Self>) {
        let paths = self.target_paths();
        let Some(path) = paths.first() else {
            show_error(
                Some(&self.window),
                "Restore",
                "Select a file in the sync folder.",
            );
            return;
        };
        if sync_status::path_under_sync_root(path).is_none() {
            show_error(
                Some(&self.window),
                "Restore",
                "This path is not inside the active gtk-sync client folder.",
            );
            return;
        }
        let fw = Rc::clone(self);
        sync_status::show_restore_dialog(&self.window, path, move || {
            fw.current_tab().refresh();
            fw.current_tab().refresh_sync_ui();
            fw.sidebar.refresh_sync_soon();
        });
    }

    /// Paste into the folder currently shown in the tab (Ctrl+V / Paste).
    fn action_paste(&self) {
        let tab = self.current_tab();
        let Some(dir) = tab.location_path() else {
            show_error(Some(&self.window), "Paste", "Cannot paste into this location");
            return;
        };
        self.paste_to(&dir, &tab);
    }

    /// Paste into a single right-clicked folder (Paste Into Folder).
    fn action_paste_into(&self) {
        let tab = self.current_tab();
        let targets = self.target_paths();
        let Some(dir) = targets.into_iter().next().filter(|p| p.is_dir()) else {
            show_error(
                Some(&self.window),
                "Paste Into Folder",
                "Select a folder to paste into",
            );
            return;
        };
        self.paste_to(&dir, &tab);
    }

    fn paste_to(&self, dir: &Path, tab: &Rc<FolderTab>) {
        let clip = Rc::clone(&self.clipboard);
        let window = self.window.clone();
        let refresh_tab = Rc::clone(tab);
        let dest = dir.to_path_buf();
        if !clipboard::is_empty(&clip) {
            let tabs_snap: Vec<Rc<FolderTab>> = self.all_tabs();
            file_ops::paste_into(Some(&window), &dest, &clip, move || {
                refresh_tab.refresh();
                for t in &tabs_snap {
                    t.refresh_clipboard_ui();
                }
            });
            return;
        }
        // Fall back to system clipboard (files copied from other apps).
        let window2 = window.clone();
        clipboard::read_paths_from_gdk(&window, move |paths| {
            if paths.is_empty() {
                show_error(
                    Some(&window2),
                    "Paste",
                    "Nothing to paste — copy or cut files first",
                );
                return;
            }
            file_ops::drop_into(Some(&window2), &dest, &paths, false, false, move || {
                refresh_tab.refresh();
            });
        });
    }

    fn action_duplicate(&self) {
        let tab = self.current_tab();
        for path in self.target_paths() {
            if let Err(e) = file_ops::duplicate(&path) {
                show_error(Some(&self.window), "Duplicate failed", &e);
            }
        }
        tab.refresh();
    }

    fn action_create_link(&self) {
        let tab = self.current_tab();
        let Some(dir) = tab.location_path() else {
            show_error(Some(&self.window), "Create Link", "Cannot create link here");
            return;
        };
        for path in self.target_paths() {
            if let Err(e) = file_ops::create_link(&path, &dir) {
                show_error(Some(&self.window), "Create Link failed", &e);
            }
        }
        tab.refresh();
    }

    fn action_trash(&self) {
        let tab = self.current_tab();
        let paths = self.target_paths();
        let confirm = self.config.borrow().behavior.confirm_trash;
        file_ops::trash_paths(Some(&self.window), &paths, confirm, move || tab.refresh());
    }

    fn action_delete(&self) {
        let tab = self.current_tab();
        let paths = self.target_paths();
        let confirm = self.config.borrow().behavior.confirm_delete;
        file_ops::delete_permanent(Some(&self.window), &paths, confirm, move || tab.refresh());
    }

    fn action_new_terminal(&self) {
        // Always the folder currently shown in the tab (right-click context is
        // for the view you're in — not a selected child unless it's empty trash).
        let dir = self
            .current_tab()
            .location_path()
            .unwrap_or_else(util::home_dir);
        if let Err(e) = util::open_terminal_here(&dir) {
            show_error(Some(&self.window), "Could not open terminal", &e);
        }
    }

    fn action_open_folder(&self) {
        let parent = self.window.clone();
        let tab = self.current_tab();
        let start = tab.location();
        let sidebar = Rc::clone(&self.sidebar);
        gtk_theme::present_file_chooser_at(
            Some(&parent),
            "Open Folder",
            gtk::FileChooserAction::SelectFolder,
            "Open",
            None,
            None,
            Some(&start),
            move |file| {
                let Some(file) = file else {
                    return;
                };
                if let Some(p) = file.path() {
                    if places::record_recent_folder(&p) {
                        sidebar.rebuild_debounced();
                    }
                    sidebar.select_path(&p);
                }
                tab.navigate(file, true);
            },
        );
    }

    /// Open paths from the context menu or current selection.
    /// One folder → navigate this tab; multiple folders → one new tab each;
    /// files → MIME default application.
    fn action_open(self: &Rc<Self>) {
        self.open_paths(&self.target_paths());
    }

    fn open_paths(self: &Rc<Self>, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let dirs: Vec<&PathBuf> = paths.iter().filter(|p| p.is_dir()).collect();
        let files: Vec<&PathBuf> = paths.iter().filter(|p| p.is_file()).collect();

        if dirs.len() > 1 {
            for d in dirs {
                self.add_tab(Some(gio::File::for_path(d)));
            }
        } else if let Some(d) = dirs.first() {
            self.current_tab()
                .navigate(gio::File::for_path(d), true);
        }

        let mut rebuilt = false;
        for f in files {
            if places::record_recent_for_file(f) {
                rebuilt = true;
            }
            util::open_file_default(Some(&self.window), &gio::File::for_path(f));
        }
        if rebuilt {
            self.sidebar.rebuild_debounced();
        }
    }

    /// Activate (Enter / double-click): multi-folder selection opens each in a new tab.
    fn open_activated(self: &Rc<Self>, tab: &Rc<FolderTab>, file: gio::File, is_dir: bool) {
        if is_dir {
            let multi_dirs = tab.selected_paths().iter().filter(|p| p.is_dir()).count() > 1;
            if multi_dirs {
                self.add_tab(Some(file));
            } else {
                tab.navigate(file, true);
            }
            return;
        }
        if let Some(p) = file.path() {
            if places::record_recent_for_file(&p) {
                self.sidebar.rebuild_debounced();
            }
        }
        util::open_file_default(Some(&self.window), &file);
    }

    /// Middle-click: always open folders in a new tab; files with the default app.
    fn open_middle(self: &Rc<Self>, file: gio::File, is_dir: bool) {
        if is_dir {
            self.add_tab(Some(file));
            self.sync_chrome();
            return;
        }
        if let Some(p) = file.path() {
            if places::record_recent_for_file(&p) {
                self.sidebar.rebuild_debounced();
            }
        }
        util::open_file_default(Some(&self.window), &file);
    }

    fn action_open_with(&self) {
        let paths = self.target_paths();
        let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() {
            return;
        }
        open_with::show_open_with(Some(&self.window), &files);
    }

    /// Navigate to each item's parent folder and select it (search hits, nested rows).
    fn action_open_item_location(self: &Rc<Self>) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        let mut by_parent: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
        for path in paths {
            let Some(parent) = path.parent().map(Path::to_path_buf) else {
                continue;
            };
            if let Some((_, items)) = by_parent.iter_mut().find(|(p, _)| *p == parent) {
                items.push(path);
            } else {
                by_parent.push((parent, vec![path]));
            }
        }
        for (i, (parent, items)) in by_parent.into_iter().enumerate() {
            let tab = if i == 0 {
                self.current_tab()
            } else {
                self.add_tab(Some(gio::File::for_path(&parent)))
            };
            if let Some(first) = items.first() {
                tab.reveal_path(first);
            }
        }
    }

    fn action_convert(&self, format: ConvertFormat) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        let n = scripts::convert_files(Some(&self.window), &paths, format);
        if n > 0 {
            self.current_tab().refresh();
        }
    }

    fn action_write_iso(&self) {
        let paths = self.target_paths();
        if paths.len() != 1 || !iso_write::is_iso(&paths[0]) {
            show_error(
                Some(&self.window),
                "Write to USB Drive",
                "Select a single .iso file.",
            );
            return;
        }
        iso_write::show_write_dialog(self.window.upcast_ref(), &paths[0]);
    }

    fn action_extract_here(&self) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        let n = archive::extract_here(Some(&self.window), &paths);
        if n > 0 {
            self.current_tab().refresh();
        }
    }

    fn action_compress(&self, format: CompressFormat) {
        let paths = self.target_paths();
        if paths.is_empty() {
            return;
        }
        let n = archive::compress_selection(Some(&self.window), &paths, format);
        if n > 0 {
            self.current_tab().refresh();
        }
    }

    /// Ctrl+Space: half-window terminal, then the compact default height again.
    fn action_terminal_half_height(&self) {
        let now = Instant::now();
        if self
            .terminal_toggle_at
            .get()
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(80))
        {
            return;
        }
        self.terminal_toggle_at.set(Some(now));

        let paned = &self.content_paned;
        let total = paned.height();
        if total < 240 {
            return;
        }
        let current = (total - paned.position()).max(0);
        let half = total / 2;
        let already_half = current >= half.saturating_sub(32);

        if self.terminal_half.get() || already_half {
            let cap = (half - 40).max(120);
            let compact = self.terminal_compact_height.get().clamp(120, cap);
            paned.set_position((total - compact).max(160));
            self.terminal_half.set(false);
            self.config.borrow_mut().window.terminal_height = compact;
        } else {
            if current >= 120 && current < half.saturating_sub(32) {
                self.terminal_compact_height
                    .set(compact_terminal_height(current));
            }
            paned.set_position(half);
            self.terminal_half.set(true);
        }
    }

    fn action_find_in_files(self: &Rc<Self>) {
        let directory = self
            .current_tab()
            .location_path()
            .unwrap_or_else(util::home_dir);
        self.find_in_files.set_directory(&directory);
        self.tools_notebook.set_current_page(Some(self.find_page));
        // Ensure the bottom tools strip is visible / tall enough to use.
        let paned = self.content_paned.clone();
        let saved = self.config.borrow().window.terminal_height.max(180);
        glib::idle_add_local_once(move || {
            let total = paned.height();
            if total > saved + 160 {
                let pos = paned.position();
                if total - pos < 140 {
                    paned.set_position(total - saved);
                }
            }
        });
        self.find_in_files.focus_search();
    }

    fn action_properties(&self) {
        let paths = self.target_paths();
        if !paths.is_empty() {
            properties::show_properties(Some(&self.window), &paths);
        } else if let Some(p) = self.current_tab().location_path() {
            properties::show_properties(Some(&self.window), &[p]);
        }
    }

    fn action_rename(&self) {
        let tab = self.current_tab();
        let paths = self.target_paths();
        let Some(path) = paths.first().cloned() else {
            return;
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        let dialog = gtk::Window::builder()
            .title("Rename")
            .modal(true)
            .transient_for(&self.window)
            .default_width(360)
            .build();
        gtk_theme::style_dialog(&dialog);
        let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
        vbox.set_margin_start(16);
        vbox.set_margin_end(16);
        vbox.set_margin_top(16);
        vbox.set_margin_bottom(16);
        let entry = gtk::Entry::builder().text(&name).hexpand(true).build();
        entry.select_region(0, -1);
        vbox.append(&gtk::Label::new(Some("New name:")));
        vbox.append(&entry);
        let error = gtk::Label::new(None);
        error.add_css_class("error");
        error.add_css_class("dim-label");
        error.set_wrap(true);
        error.set_xalign(0.0);
        error.set_visible(false);
        vbox.append(&error);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let cancel =
            gtk_theme::labeled_button(gtk_theme::icon_for_label("Cancel"), "Cancel");
        let ok = gtk_theme::labeled_button(gtk_theme::icon_for_label("Rename"), "Rename");
        ok.add_css_class("suggested-action");
        buttons.append(&cancel);
        buttons.append(&ok);
        vbox.append(&buttons);
        dialog.set_child(Some(&vbox));

        {
            let d = dialog.clone();
            cancel.connect_clicked(move |_| d.close());
        }

        let rename_once = Rc::new(RefCell::new(Some((
            path,
            entry.clone(),
            dialog.clone(),
            error.clone(),
            Rc::clone(&tab),
        ))));

        let run = {
            let rename_once = Rc::clone(&rename_once);
            move || {
                let taken = rename_once.borrow_mut().take();
                let Some((path, entry, dialog, error, tab)) = taken else {
                    return;
                };
                let new_name = entry.text().to_string();
                entry.remove_css_class("error");
                error.set_visible(false);
                // Pause before rename so CREATED cannot add a duplicate while
                // the old name is still listed.
                tab.pause_directory_monitor();
                match file_ops::rename(&path, &new_name) {
                    Ok(_) => {
                        error.set_visible(false);
                        dialog.close();
                        tab.schedule_reload();
                    }
                    Err(e) => {
                        tab.resume_directory_monitor();
                        // Never refresh on failure — DirectoryList can crash if a
                        // colliding name was applied to the model.
                        error.set_text(&e);
                        error.set_visible(true);
                        entry.add_css_class("error");
                        entry.grab_focus();
                        entry.select_region(0, -1);
                        *rename_once.borrow_mut() =
                            Some((path, entry, dialog, error, tab));
                    }
                }
            }
        };
        {
            let run = run.clone();
            ok.connect_clicked(move |_| run());
        }
        {
            entry.connect_activate(move |_| run());
        }
        dialog.present();
        entry.grab_focus();
    }

    fn action_new_folder(&self) {
        self.prompt_new_item("New Folder", "untitled folder", true);
    }

    /// Move the current folder off `root` so the drive can be unmounted.
    fn leave_mount(&self, root: &gio::File) {
        let home = gio::File::for_path(util::home_dir());
        let away = if util::file_is_inside(&home, root) {
            gio::File::for_path("/")
        } else {
            home
        };
        for tab in self.all_tabs() {
            if util::file_is_inside(&tab.location(), root) {
                tab.navigate(away.clone(), true);
            }
        }
        self.sync_chrome();
    }

    /// Create a folder in the current directory and move the selection into it.
    /// If that name is already a folder, warn and move only after confirmation.
    fn action_add_to_folder(&self) {
        let paths = self.target_paths();
        if paths.is_empty() {
            show_error(
                Some(&self.window),
                "Add to Folder",
                "Select the files to move into the new folder.",
            );
            return;
        }
        let tab = self.current_tab();
        let Some(dir) = tab.location_path() else {
            show_error(
                Some(&self.window),
                "Add to Folder",
                "Cannot create a folder here",
            );
            return;
        };

        let dialog = gtk::Window::builder()
            .title("Add to Folder")
            .modal(true)
            .transient_for(&self.window)
            .default_width(380)
            .build();
        gtk_theme::style_dialog(&dialog);
        let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
        vbox.set_margin_start(16);
        vbox.set_margin_end(16);
        vbox.set_margin_top(16);
        vbox.set_margin_bottom(16);
        let hint = gtk::Label::new(Some("Create a folder and move the selection into it."));
        hint.set_xalign(0.0);
        hint.set_wrap(true);
        vbox.append(&hint);
        let entry = gtk::Entry::builder()
            .text("New Folder")
            .hexpand(true)
            .build();
        entry.select_region(0, -1);
        vbox.append(&entry);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk_theme::labeled_button(gtk_theme::icon_for_label("Cancel"), "Cancel");
        let ok = gtk_theme::labeled_button(gtk_theme::icon_for_label("Create"), "Create");
        ok.add_css_class("suggested-action");
        buttons.append(&cancel);
        buttons.append(&ok);
        vbox.append(&buttons);
        dialog.set_child(Some(&vbox));

        {
            let d = dialog.clone();
            cancel.connect_clicked(move |_| d.close());
        }

        let window = self.window.clone();
        let tab = Rc::clone(&tab);
        let entry_run = entry.clone();
        let dialog_run = dialog.clone();
        let run = Rc::new(RefCell::new(None::<Box<dyn Fn()>>));
        let run_slot = Rc::clone(&run);
        *run.borrow_mut() = Some(Box::new(move || {
            let name = entry_run.text().trim().to_string();
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\0')
            {
                show_error(Some(&window), "Add to Folder", "Invalid folder name");
                return;
            }
            let dest = dir.join(&name);
            let paths = paths.clone();
            let window = window.clone();
            let tab = Rc::clone(&tab);
            let dialog = dialog_run.clone();
            if dest.symlink_metadata().is_ok() {
                if !dest.is_dir() {
                    show_error(
                        Some(&window),
                        "Add to Folder",
                        &format!("“{name}” already exists and is not a folder."),
                    );
                    return;
                }
                let window_move = window.clone();
                let tab_move = Rc::clone(&tab);
                let dest_move = dest.clone();
                let paths_move = paths.clone();
                let dialog_move = dialog.clone();
                util::confirm_dialog(
                    Some(&window),
                    "Folder already exists",
                    &format!("“{name}” already exists. Move the selected items into it?"),
                    "Move",
                    move |ok| {
                        if !ok {
                            return;
                        }
                        dialog_move.close();
                        move_selection_into(&window_move, &tab_move, &dest_move, &paths_move);
                    },
                );
                return;
            }
            match file_ops::create_folder(&dir, &name) {
                Ok(created) => {
                    dialog.close();
                    move_selection_into(&window, &tab, &created, &paths);
                }
                Err(e) => show_error(Some(&window), "Add to Folder", &e),
            }
        }));
        {
            let run_slot = Rc::clone(&run_slot);
            ok.connect_clicked(move |_| {
                if let Some(run) = run_slot.borrow().as_ref() {
                    run();
                }
            });
        }
        {
            let run_slot = Rc::clone(&run);
            entry.connect_activate(move |_| {
                if let Some(run) = run_slot.borrow().as_ref() {
                    run();
                }
            });
        }
        dialog.present();
        entry.grab_focus();
    }

    fn action_new_file(&self) {
        self.prompt_new_item("New Document", "Untitled Document", false);
    }

    /// Destination for "Create New File": right-clicked folder, else current location.
    fn template_dest_dir(&self) -> Option<PathBuf> {
        let targets = self.target_paths();
        if targets.len() == 1 && targets[0].is_dir() {
            return Some(targets[0].clone());
        }
        self.current_tab().location_path()
    }

    fn action_create_from_template(&self, template_name: &str) {
        let Some(dest_dir) = self.template_dest_dir() else {
            show_error(
                Some(&self.window),
                "Create New File",
                "Cannot create a file here",
            );
            return;
        };
        let src = templates::templates_dir().join(template_name);
        match templates::create_from_template(&src, &dest_dir) {
            Ok(_) => self.current_tab().refresh(),
            Err(e) => show_error(Some(&self.window), "Create New File", &e),
        }
    }

    fn prompt_new_item(&self, title: &str, default_name: &str, is_folder: bool) {
        let tab = self.current_tab();
        let Some(dir) = tab.location_path() else {
            show_error(Some(&self.window), title, "Cannot create here");
            return;
        };

        let dialog = gtk::Window::builder()
            .title(title)
            .modal(true)
            .transient_for(&self.window)
            .default_width(360)
            .build();
        gtk_theme::style_dialog(&dialog);
        let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
        vbox.set_margin_start(16);
        vbox.set_margin_end(16);
        vbox.set_margin_top(16);
        vbox.set_margin_bottom(16);
        let entry = gtk::Entry::builder()
            .text(default_name)
            .hexpand(true)
            .build();
        entry.select_region(0, -1);
        vbox.append(&entry);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let cancel =
            gtk_theme::labeled_button(gtk_theme::icon_for_label("Cancel"), "Cancel");
        let ok = gtk_theme::labeled_button(gtk_theme::icon_for_label("Create"), "Create");
        ok.add_css_class("suggested-action");
        buttons.append(&cancel);
        buttons.append(&ok);
        vbox.append(&buttons);
        dialog.set_child(Some(&vbox));

        {
            let d = dialog.clone();
            cancel.connect_clicked(move |_| d.close());
        }

        let state = Rc::new(RefCell::new(Some((
            dir,
            entry.clone(),
            dialog.clone(),
            self.window.clone(),
            Rc::clone(&tab),
            is_folder,
        ))));

        let run = {
            let state = Rc::clone(&state);
            move || {
                if let Some((dir, entry, dialog, window, tab, is_folder)) =
                    state.borrow_mut().take()
                {
                    let name = entry.text().to_string();
                    let res = if is_folder {
                        file_ops::create_folder(&dir, &name)
                    } else {
                        file_ops::create_empty_file(&dir, &name)
                    };
                    match res {
                        Ok(_) => {
                            tab.refresh();
                            dialog.close();
                        }
                        Err(e) => {
                            *state.borrow_mut() =
                                Some((dir, entry, dialog, window.clone(), tab, is_folder));
                            show_error(Some(&window), "Could not create", &e);
                        }
                    }
                }
            }
        };
        {
            let run = run.clone();
            ok.connect_clicked(move |_| run());
        }
        {
            entry.connect_activate(move |_| run());
        }
        dialog.present();
        entry.grab_focus();
    }
}

fn move_selection_into(
    window: &gtk::ApplicationWindow,
    tab: &Rc<FolderTab>,
    dest: &Path,
    paths: &[PathBuf],
) {
    let moving: Vec<PathBuf> = paths
        .iter()
        .filter(|path| *path != dest && !dest.starts_with(path))
        .cloned()
        .collect();
    if moving.is_empty() {
        show_error(
            Some(window),
            "Add to Folder",
            "None of the selected items can be moved into that folder.",
        );
        return;
    }
    let tab = Rc::clone(tab);
    file_ops::drop_into(Some(window), dest, &moving, true, false, move || {
        tab.refresh();
    });
}

fn bind<F>(win: &gtk::ApplicationWindow, name: &str, fw: &Rc<FilesWindow>, f: F)
where
    F: Fn(&Rc<FilesWindow>, &gio::SimpleAction, Option<&glib::Variant>) + 'static,
{
    let action = gio::SimpleAction::new(name, None);
    let fw = Rc::clone(fw);
    action.connect_activate(move |a, v| f(&fw, a, v));
    win.add_action(&action);
}

/// Ctrl+C/X/V/A for the file view.
///
/// Dual path: ShortcutController (Managed) + EventControllerKey (Capture) so
/// copy/paste still works when focus is on the tree, list, or other chrome.
fn install_clipboard_shortcuts(fw: &Rc<FilesWindow>) {
    let controller = gtk::ShortcutController::new();
    controller.set_scope(gtk::ShortcutScope::Managed);
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    add_clip_shortcut(&controller, fw, "<Control>c", |fw| {
        if focus_is_text_field(fw) {
            return glib::Propagation::Proceed;
        }
        if fw.current_tab().selected_paths().is_empty() {
            return glib::Propagation::Proceed;
        }
        fw.action_cut_copy(ClipOp::Copy);
        glib::Propagation::Stop
    });
    add_clip_shortcut(&controller, fw, "<Control>x", |fw| {
        if focus_is_text_field(fw) {
            return glib::Propagation::Proceed;
        }
        if fw.current_tab().selected_paths().is_empty() {
            return glib::Propagation::Proceed;
        }
        fw.action_cut_copy(ClipOp::Cut);
        glib::Propagation::Stop
    });
    add_clip_shortcut(&controller, fw, "<Control>v", |fw| {
        if focus_is_text_field(fw) {
            return glib::Propagation::Proceed;
        }
        fw.action_paste();
        glib::Propagation::Stop
    });
    add_clip_shortcut(&controller, fw, "<Control>a", |fw| {
        if focus_is_text_field(fw) || focus_is_terminal(fw) {
            return glib::Propagation::Proceed;
        }
        fw.current_tab().select_all();
        glib::Propagation::Stop
    });

    fw.window.add_controller(controller);

    // Raw key capture as a fallback when ShortcutController misses the event.
    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    let fw_keys = Rc::clone(fw);
    key.connect_key_pressed(move |_, keyval, _keycode, state| {
        let mods = state.intersection(gtk::accelerator_get_default_mod_mask());
        let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
        let is_l = matches!(keyval, gdk::Key::l | gdk::Key::L);
        if ctrl && !shift && matches!(keyval, gdk::Key::space | gdk::Key::KP_Space) {
            if focus_is_text_field(&fw_keys) {
                return glib::Propagation::Proceed;
            }
            fw_keys.action_terminal_half_height();
            return glib::Propagation::Stop;
        }
        if ctrl && shift && is_l {
            fw_keys.pathbar.show_entry();
            return glib::Propagation::Stop;
        }
        if ctrl && !shift && is_l {
            if focus_is_text_field(&fw_keys) {
                return glib::Propagation::Proceed;
            }
            if focus_is_terminal(&fw_keys) {
                return glib::Propagation::Proceed;
            }
            fw_keys.terminal.clear_screen();
            return glib::Propagation::Stop;
        }
        if !(ctrl && !shift) {
            return glib::Propagation::Proceed;
        }
        // VTE swallows app accels while focused — still open folder search.
        if matches!(keyval, gdk::Key::f | gdk::Key::F) {
            fw_keys.search.toggle();
            return glib::Propagation::Stop;
        }
        if !matches!(
            keyval,
            gdk::Key::c
                | gdk::Key::C
                | gdk::Key::v
                | gdk::Key::V
                | gdk::Key::x
                | gdk::Key::X
                | gdk::Key::a
                | gdk::Key::A
        ) {
            return glib::Propagation::Proceed;
        }

        if focus_is_text_field(&fw_keys) {
            return glib::Propagation::Proceed;
        }

        match keyval {
            gdk::Key::c | gdk::Key::C => {
                if fw_keys.current_tab().selected_paths().is_empty() {
                    return glib::Propagation::Proceed;
                }
                fw_keys.action_cut_copy(ClipOp::Copy);
                glib::Propagation::Stop
            }
            gdk::Key::x | gdk::Key::X => {
                if fw_keys.current_tab().selected_paths().is_empty() {
                    return glib::Propagation::Proceed;
                }
                fw_keys.action_cut_copy(ClipOp::Cut);
                glib::Propagation::Stop
            }
            gdk::Key::v | gdk::Key::V => {
                fw_keys.action_paste();
                glib::Propagation::Stop
            }
            gdk::Key::a | gdk::Key::A => {
                if focus_is_terminal(&fw_keys) {
                    return glib::Propagation::Proceed;
                }
                fw_keys.current_tab().select_all();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });
    fw.window.add_controller(key);
}

fn add_clip_shortcut<F>(controller: &gtk::ShortcutController, fw: &Rc<FilesWindow>, trigger: &str, f: F)
where
    F: Fn(&FilesWindow) -> glib::Propagation + 'static,
{
    let Some(trigger) = gtk::ShortcutTrigger::parse_string(trigger) else {
        return;
    };
    let fw = Rc::clone(fw);
    let action = gtk::CallbackAction::new(move |_, _| f(&fw));
    controller.add_shortcut(gtk::Shortcut::new(Some(trigger), Some(action)));
}

fn focus_widget(fw: &FilesWindow) -> Option<gtk::Widget> {
    gtk::prelude::GtkWindowExt::focus(&fw.window)
}

fn focus_is_terminal(fw: &FilesWindow) -> bool {
    focus_widget(fw).is_some_and(|f| is_descendant_of(&f, fw.terminal.root.upcast_ref()))
}

/// Compact bottom-panel height: the config/default strip, not a half-window size.
fn compact_terminal_height(height: i32) -> i32 {
    if (120..=360).contains(&height) {
        height
    } else {
        200
    }
}

fn focus_is_text_field(fw: &FilesWindow) -> bool {
    let Some(focus) = focus_widget(fw) else {
        return false;
    };
    // Path bar / search / rename — not the VTE (that is handled separately).
    focus.ancestor(gtk::Entry::static_type()).is_some()
        || focus.ancestor(gtk::Text::static_type()).is_some()
        || focus.ancestor(gtk::TextView::static_type()).is_some()
}

fn is_descendant_of(widget: &impl IsA<gtk::Widget>, ancestor: &gtk::Widget) -> bool {
    let mut current = Some(widget.clone().upcast::<gtk::Widget>());
    while let Some(w) = current {
        if w == *ancestor {
            return true;
        }
        current = w.parent();
    }
    false
}

fn install_files_tab_menu(
    fw: &Rc<FilesWindow>,
    tab_label: &gtk::Box,
    page_root: &impl IsA<gtk::Widget>,
) {
    let group = gio::SimpleActionGroup::new();
    {
        let fw = Rc::clone(fw);
        let root = page_root.clone().upcast::<gtk::Widget>();
        let close = gio::SimpleAction::new("close", None);
        close.connect_activate(move |_, _| {
            if let Some((notebook, idx)) = fw.notebook_of(&root) {
                fw.close_page(&notebook, idx);
            }
        });
        group.add_action(&close);
    }
    {
        let fw = Rc::clone(fw);
        let root = page_root.clone().upcast::<gtk::Widget>();
        let move_act = gio::SimpleAction::new("new-window", None);
        move_act.connect_activate(move |_, _| {
            if let Some((notebook, idx)) = fw.notebook_of(&root) {
                fw.move_tab_to_new_window_from(&notebook, idx);
            }
        });
        group.add_action(&move_act);
    }
    tab_label.insert_action_group("ftab", Some(&group));

    let menu = gio::Menu::new();
    let mut icons = gtk_theme::IconMenu::new();
    icons.append_action(&menu, "Open in New Window", "ftab.new-window");
    icons.append_action(&menu, "Close Tab", "ftab.close");

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    icons.bind_popover(&popover);
    popover.set_parent(tab_label);
    popover.set_has_arrow(false);
    {
        let popover_weak = popover.downgrade();
        tab_label.connect_destroy(move |_| {
            if let Some(p) = popover_weak.upgrade() {
                p.unparent();
            }
        });
    }

    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    {
        let popover = popover.clone();
        let fw = Rc::clone(fw);
        let root = page_root.clone().upcast::<gtk::Widget>();
        gesture.connect_pressed(move |gesture, _n, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(idx) = page_index_of(&fw.notebook, &root) {
                fw.notebook.set_current_page(Some(idx));
            }
            popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            popover.popup();
        });
    }
    tab_label.add_controller(gesture);
}

fn make_files_notebook() -> gtk::Notebook {
    let notebook = gtk::Notebook::new();
    notebook.remove_css_class("frame");
    notebook.set_scrollable(true);
    notebook.set_hexpand(true);
    notebook.set_vexpand(true);
    notebook.add_css_class("gtk-files-tabs");
    notebook
}

fn tab_on_notebook(
    notebook: &gtk::Notebook,
    tabs: &RefCell<Vec<Rc<FolderTab>>>,
) -> Option<Rc<FolderTab>> {
    let page = notebook.current_page()?;
    let widget = notebook.nth_page(Some(page))?;
    tabs.borrow().iter().find(|t| {
        let root: gtk::Widget = t.root.clone().upcast();
        root == widget
    }).cloned()
}

fn page_index_of(notebook: &gtk::Notebook, widget: &impl IsA<gtk::Widget>) -> Option<u32> {
    let n = notebook.n_pages();
    for i in 0..n {
        if let Some(page) = notebook.nth_page(Some(i)) {
            if page == *widget.upcast_ref::<gtk::Widget>() {
                return Some(i);
            }
        }
    }
    None
}

fn build_app_menu() -> (gio::Menu, gtk_theme::IconMenu) {
    let menu = gio::Menu::new();
    let mut icons = gtk_theme::IconMenu::new();

    let file = gio::Menu::new();
    icons.append_action(&file, "New Window", "win.new-window");
    icons.append_action(&file, "New Tab", "win.new-tab");
    icons.append_action(&file, "New Folder…", "win.new-folder");
    icons.append_action(&file, "New Document", "win.new-file");
    icons.append_action(&file, "Open Folder…", "win.open-folder");
    icons.append_action(&file, "Open With...", "win.open-with");
    icons.append_action(&file, "Open Item Location", "win.open-item-location");
    icons.append_action(&file, "New Terminal Here", "win.new-terminal");
    icons.append_action(&file, "Empty Trash…", "win.empty-trash");
    icons.append_action(&file, "Close Tab", "win.close-tab");
    menu.append_submenu(Some("_File"), &file);

    let edit = gio::Menu::new();
    icons.append_action(&edit, "Cut", "win.cut");
    icons.append_action(&edit, "Copy", "win.copy");
    icons.append_action(&edit, "Copy Name(s)", "win.copy-name");
    icons.append_action(&edit, "Copy Path", "win.copy-path");
    icons.append_action(&edit, "Copy Name(s) and Path(s)", "win.copy-name-path");
    icons.append_action(&edit, "Paste", "win.paste");
    icons.append_action(&edit, "Duplicate", "win.duplicate");
    icons.append_action(&edit, "Create Link", "win.create-link");
    icons.append_action(&edit, "Add to Favorites", "win.add-favorite");
    icons.append_action(&edit, "Add Bookmark", "win.add-bookmark");
    icons.append_action(&edit, "Select All", "win.select-all");
    icons.append_action(&edit, "Add to Folder…", "win.add-to-folder");
    icons.append_action(&edit, "Rename…", "win.rename");
    icons.append_action(&edit, "Move to Trash", "win.trash");
    icons.append_action(&edit, "Delete Permanently…", "win.delete");
    icons.append_action(&edit, "Preferences…", "win.preferences");
    menu.append_submenu(Some("_Edit"), &edit);

    let view = gio::Menu::new();
    icons.append_action(&view, "Reload", "win.reload");
    // Check item: shows or hides the header switch. The switch is the second setting.
    view.append(Some("Dual Panel"), Some("win.show-dual-panel"));
    view.append(Some("Git Colors"), Some("win.show-git-colors"));
    icons.append_action(&view, "Toggle List/Grid", "win.toggle-view");
    // Toggle item: plain append so GTK can show a checkmark.
    view.append(Some("Show Hidden Files"), Some("win.show-hidden"));
    icons.append_action(&view, "Search…", "win.search");
    icons.append_action(&view, "Find in Files…", "win.find-in-files");
    // Radio leaves stay plain; only the submenu parent gets an icon.
    let thumbs = gio::Menu::new();
    thumbs.append(Some("Small"), Some("win.thumb-small"));
    thumbs.append(Some("Medium"), Some("win.thumb-medium"));
    thumbs.append(Some("Large"), Some("win.thumb-large"));
    thumbs.append(Some("Larger"), Some("win.thumb-larger"));
    thumbs.append(Some("Largest"), Some("win.thumb-largest"));
    icons.append_submenu(&view, "Thumbnail Size", &thumbs, "image-x-generic-symbolic");
    let sort = gio::Menu::new();
    sort.append(Some("By Name"), Some("win.sort-name"));
    sort.append(Some("By Size"), Some("win.sort-size"));
    sort.append(Some("By Type"), Some("win.sort-type"));
    sort.append(Some("By Modified"), Some("win.sort-modified"));
    icons.append_submenu(&view, "Sort", &sort, "view-sort-ascending-symbolic");
    gtk_theme::append_profile_menu(&view, "win.theme");
    menu.append_submenu(Some("_View"), &view);

    let go = gio::Menu::new();
    icons.append_action(&go, "Back", "win.go-back");
    icons.append_action(&go, "Forward", "win.go-forward");
    icons.append_action(&go, "Parent Folder", "win.go-up");
    icons.append_action(&go, "Home", "win.go-home");
    icons.append_action(&go, "Enter Location…", "win.edit-location");
    icons.append_action(&go, "Connect to Server…", "win.connect-server");
    icons.append(
        &go,
        "Setup Sync…",
        "win.setup-sync",
        "list-add-symbolic",
    );
    menu.append_submenu(Some("_Go"), &go);

    icons.append_action(&menu, "Keyboard Shortcuts", "app.shortcuts");
    icons.append_action(&menu, "About", "app.about");

    (menu, icons)
}

fn show_context_menu(
    fw: &Rc<FilesWindow>,
    anchor: &impl IsA<gtk::Widget>,
    selection: Option<Vec<PathBuf>>,
    x: f64,
    y: f64,
) {
    let menu = gio::Menu::new();
    let mut icons = gtk_theme::IconMenu::new();
    if let Some(paths) = selection.as_ref() {
        let open = gio::Menu::new();
        icons.append_action(&open, "Open", "win.open");
        let all_dirs = paths.iter().all(|p| p.is_dir());
        let all_files = paths.iter().all(|p| p.is_file());
        // Open With is for files only — folders use Open / Open in New Tab.
        if all_files && !paths.is_empty() {
            icons.append_action(&open, "Open With...", "win.open-with");
        }
        if all_dirs {
            icons.append_action(&open, "Open in New Tab", "win.open-in-tab");
        } else if all_files {
            icons.append_action(&open, "Open with Default Application", "win.open-in-tab");
        } else {
            // Mixed files + folders: open folders in tabs and files with the default app.
            icons.append_action(&open, "Open in New Tab / Default App", "win.open-in-tab");
        }
        icons.append_action(&open, "Open Item Location", "win.open-item-location");
        icons.append_action(&open, "New Terminal Here", "win.new-terminal");
        menu.append_section(None, &open);

        let edit = gio::Menu::new();
        icons.append_action(&edit, "Cut", "win.cut");
        icons.append_action(&edit, "Copy", "win.copy");
        icons.append_action(&edit, "Copy Name(s)", "win.copy-name");
        icons.append_action(&edit, "Copy Path", "win.copy-path");
        icons.append_action(&edit, "Copy Name(s) and Path(s)", "win.copy-name-path");
        icons.append_action(&edit, "Paste", "win.paste");
        if paths.len() == 1 && paths[0].is_dir() {
            icons.append_action(&edit, "Paste Into Folder", "win.paste-into");
        }
        icons.append_action(&edit, "Duplicate", "win.duplicate");
        icons.append_action(&edit, "Create Link", "win.create-link");
        icons.append_action(&edit, "Add to Favorites", "win.add-favorite");
        icons.append_action(&edit, "Add Bookmark", "win.add-bookmark");
        if paths.iter().any(|p| places::is_bookmark(p)) {
            icons.append_action(&edit, "Remove Bookmark", "win.remove-bookmark");
        }
        icons.append_action(&edit, "Add to Folder…", "win.add-to-folder");
        icons.append_action(&edit, "Rename...", "win.rename");
        menu.append_section(None, &edit);

        if paths.len() == 1 && paths[0].is_dir() {
            append_create_new_file_menu(&menu, &mut icons);
        }

        if paths.iter().any(|p| p.is_file()) {
            let scripts_menu = gio::Menu::new();
            icons.append_action(&scripts_menu, "Convert to JPEG", "win.convert-to-jpeg");
            icons.append_action(&scripts_menu, "Convert to PNG", "win.convert-to-png");
            icons.append_action(&scripts_menu, "Convert to PDF", "win.convert-to-pdf");
            icons.append_action(&scripts_menu, "Convert to WebP", "win.convert-to-webp");
            icons.append_submenu(&menu, "Scripts", &scripts_menu, "system-run-symbolic");
        }

        let any_archive = paths.iter().any(|p| archive::is_archive(p));
        if any_archive {
            // Top-level shortcuts: extract into the current folder (unzip/untar here).
            let extract = gio::Menu::new();
            icons.append_action(&extract, "Unzip / Untar Here", "win.extract-here");
            menu.append_section(None, &extract);
        }
        if !paths.is_empty() {
            let archive_menu = gio::Menu::new();
            if any_archive {
                icons.append_action(&archive_menu, "Unzip / Untar Here", "win.extract-here");
            }
            icons.append_action(&archive_menu, "Compress as ZIP…", "win.compress-zip");
            icons.append_action(
                &archive_menu,
                "Compress as tar.gz…",
                "win.compress-tar-gz",
            );
            icons.append_submenu(&menu, "Archive", &archive_menu, "package-x-generic-symbolic");
        }

        if paths.len() == 1 && iso_write::is_iso(&paths[0]) {
            let usb = gio::Menu::new();
            icons.append(
                &usb,
                "Write to USB Drive…",
                "win.write-iso",
                "drive-removable-media-symbolic",
            );
            menu.append_section(None, &usb);
        }

        // Symbolic-link actions only make sense for a single link.
        if paths.len() == 1 && util::is_symlink_path(&paths[0]) {
            let link = gio::Menu::new();
            icons.append_action(&link, "Copy Link Target", "win.copy-link-target");
            icons.append_action(&link, "Show Link Target", "win.show-link-target");
            icons.append_action(&link, "Go to Link Target", "win.goto-link-target");
            menu.append_section(None, &link);
        }

        let under_sync = paths
            .iter()
            .any(|p| sync_status::path_under_sync_root(p).is_some());
        if under_sync {
            let sync = gio::Menu::new();
            if paths.len() == 1 {
                let label = if sync_status::path_is_deleted_folder(&paths[0]) {
                    "Restore Deleted Folder…"
                } else if sync_status::path_is_sync_deleted(&paths[0]) || !paths[0].exists()
                {
                    "Restore Deleted…"
                } else {
                    "Restore Previous Version…"
                };
                icons.append_action(&sync, label, "win.restore-version");
            }
            let show_label = if fw.current_tab().show_deleted() {
                "Hide Deleted"
            } else {
                "Show Deleted"
            };
            icons.append_action(&sync, show_label, "win.show-deleted");
            menu.append_section(None, &sync);
        }

        let danger = gio::Menu::new();
        icons.append_action(&danger, "Move to Trash", "win.trash");
        icons.append_action(&danger, "Delete Permanently...", "win.delete");
        icons.append_action(&danger, "Properties", "win.properties");
        menu.append_section(None, &danger);
    } else {
        icons.append_action(&menu, "New Folder...", "win.new-folder");
        append_create_new_file_menu(&menu, &mut icons);
        icons.append_action(&menu, "New Terminal Here", "win.new-terminal");
        icons.append_action(&menu, "Paste", "win.paste");
        icons.append_action(&menu, "Select All", "win.select-all");
        icons.append_action(&menu, "Properties", "win.properties");
        if fw.current_tab().is_trash() {
            icons.append_action(&menu, "Empty Trash...", "win.empty-trash");
        }
        if fw
            .current_tab()
            .location_path()
            .map(|p| sync_status::is_under_sync_root(&p))
            .unwrap_or(false)
        {
            let sync = gio::Menu::new();
            let show_label = if fw.current_tab().show_deleted() {
                "Hide Deleted"
            } else {
                "Show Deleted"
            };
            icons.append_action(&sync, show_label, "win.show-deleted");
            menu.append_section(None, &sync);
        }
    }

    // Keep the popover alive; dropping it immediately destroys the menu.
    thread_local! {
        static ACTIVE: RefCell<Option<gtk::PopoverMenu>> = const { RefCell::new(None) };
    }

    ACTIVE.with(|slot| {
        if let Some(old) = slot.borrow_mut().take() {
            old.popdown();
            old.unparent();
        }

        // Set after dismissing any previous menu so its `closed` handler cannot
        // clear the paths for this new invocation.
        *fw.context_paths.borrow_mut() = selection.clone();

        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        icons.bind_popover(&popover);
        popover.set_has_arrow(false);
        popover.set_autohide(true);

        // PopoverMenu is its own native surface; explicitly re-export the window
        // action map so custom IconMenu rows can resolve `win.*`.
        popover.insert_action_group("win", Some(fw.window.upcast_ref::<gio::ActionGroup>()));

        let parent: gtk::Widget = fw.window.clone().upcast();
        let (px, py) = anchor
            .translate_coordinates(&parent, x, y)
            .unwrap_or((x, y));

        popover.set_parent(&parent);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
            px.round() as i32,
            py.round() as i32,
            1,
            1,
        )));
        // Prefer the side with more free space so a tall menu near the bottom
        // opens upward instead of being crushed into a scrolled strip.
        popover.set_position(popover_position_for_point(&parent, px, py));
        popover.set_halign(gtk::Align::Start);

        let fw_close = Rc::clone(fw);
        popover.connect_closed(move |_| {
            // Defer clear so Actionable activation still sees context_paths.
            let fw = Rc::clone(&fw_close);
            glib::idle_add_local_once(move || {
                *fw.context_paths.borrow_mut() = None;
            });
        });

        popover.popup();
        *slot.borrow_mut() = Some(popover);
    });
}

/// Prefer Top when there isn’t enough room below for a tall file context menu.
fn popover_position_for_point(parent: &impl IsA<gtk::Widget>, _px: f64, py: f64) -> gtk::PositionType {
    // Approximate height of the file context menu (Open/Edit/Scripts/Trash…).
    const MENU_HINT_PX: f64 = 420.0;
    let height = parent.as_ref().height().max(1) as f64;
    let space_above = py.max(0.0);
    let space_below = (height - py).max(0.0);
    if space_below < MENU_HINT_PX && space_above > space_below {
        gtk::PositionType::Top
    } else {
        gtk::PositionType::Bottom
    }
}

/// Submenu of files from `~/Templates`.
fn append_create_new_file_menu(menu: &gio::Menu, icons: &mut gtk_theme::IconMenu) {
    let templates = templates::list_templates();
    if templates.is_empty() {
        icons.append_action(menu, "New Document", "win.new-file");
        return;
    }
    let sub = gio::Menu::new();
    for path in templates {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let detailed =
            gio::Action::print_detailed_name("win.create-from-template", Some(&name.to_variant()));
        icons.append_action(&sub, &name, &detailed);
    }
    icons.append_submenu(menu, "Create New File", &sub, "document-new-symbolic");
}
