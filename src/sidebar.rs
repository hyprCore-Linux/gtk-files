//! Places sidebar (Home, XDG dirs, Computer, Trash, Mounted Drives, favorites, bookmarks, recent).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk4 as gtk;
use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::places;
use crate::sync_setup;
use crate::sync_status;
use crate::util::{home_dir, xdg_user_dir};

#[derive(Clone)]
pub enum Place {
    Path(PathBuf),
    /// Remote / non-local bookmark (e.g. sftp://).
    Uri(String),
    Trash,
    /// Virtual Recent folders view in the main panel.
    Recent,
    /// Virtual Bookmarks view in the main panel.
    Bookmarks,
    /// Opens the remembered-network connections picker.
    ConnectNetwork,
    /// Opens the gtk-sync installer (server or client dialog).
    SetupSync,
}

fn is_action_place(place: &Place) -> bool {
    matches!(place, Place::ConnectNetwork | Place::SetupSync)
}

pub struct Sidebar {
    pub root: gtk::Box,
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
    /// Keeps the docked panel alive; also registered via `transfer_panel::set_active`.
    #[allow(dead_code)]
    pub transfer: Rc<crate::transfer_panel::TransferPanel>,
    on_activate: RefCell<Option<Rc<dyn Fn(Place)>>>,
    on_open_tab: RefCell<Option<Rc<dyn Fn(Place)>>>,
    on_open_window: RefCell<Option<Rc<dyn Fn(Place)>>>,
    on_remove_sync_client: RefCell<Option<Rc<dyn Fn()>>>,
    on_remove_sync_server: RefCell<Option<Rc<dyn Fn()>>>,
    /// Last probed gtk-sync fingerprint (avoid rebuild flicker while polling).
    sync_fingerprint: RefCell<String>,
    /// Last client status.json fingerprint (file emblems).
    client_status_fingerprint: RefCell<String>,
    /// Busy/phase only — rebuild Sync row icon when this changes.
    client_busy_fingerprint: RefCell<String>,
    on_client_status: RefCell<Option<Rc<dyn Fn()>>>,
    /// Folders this window is showing (tabs). Used to refuse an unmount
    /// that would fail because a tab is still inside the drive.
    on_open_locations: RefCell<Option<Rc<dyn Fn() -> Vec<gio::File>>>>,
    /// Navigate every tab off a mount before unmounting it.
    on_leave_mount: RefCell<Option<Rc<dyn Fn(gio::File)>>>,
    /// Debounce Connect / Setup Sync — GTK can emit activate more than once per click.
    last_action_at: Cell<Option<Instant>>,
    /// When true, `row_selected` must not navigate (rebuild / programmatic select).
    suppress_activate: Cell<bool>,
    /// Last place the window asked the sidebar to highlight (survives rebuild).
    highlight: RefCell<Option<Place>>,
    /// Last rendered sidebar content fingerprint (skip no-op rebuilds / flash).
    content_fingerprint: RefCell<String>,
    /// Coalesce VolumeMonitor chatter so we don't thrash rebuild/scroll.
    mount_rebuild_queued: Cell<bool>,
    /// Debounce Recent-driven rebuilds while navigating folders.
    recent_rebuild_queued: Cell<bool>,
    /// Keep VolumeMonitor alive for mount add/remove signals.
    _volume_monitor: gio::VolumeMonitor,
}

impl Sidebar {
    pub fn new() -> Rc<Self> {
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        list.set_activate_on_single_click(true);
        list.add_css_class("navigation-sidebar");

        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&list)
            .build();

        let transfer = crate::transfer_panel::TransferPanel::new();
        crate::transfer_panel::set_active(&transfer);

        // "Places" + app menu sit in the window HeaderBar (same row as nav/pathbar).
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.set_hexpand(false);
        root.set_vexpand(true);
        root.append(&scroll);
        root.append(&transfer.root);

        let monitor = gio::VolumeMonitor::get();

        let sb = Rc::new(Self {
            root,
            list: list.clone(),
            scroll: scroll.clone(),
            transfer,
            on_activate: RefCell::new(None),
            on_open_tab: RefCell::new(None),
            on_open_window: RefCell::new(None),
            on_remove_sync_client: RefCell::new(None),
            on_remove_sync_server: RefCell::new(None),
            sync_fingerprint: RefCell::new(String::new()),
            client_status_fingerprint: RefCell::new(String::new()),
            client_busy_fingerprint: RefCell::new(String::new()),
            on_client_status: RefCell::new(None),
            on_open_locations: RefCell::new(None),
            on_leave_mount: RefCell::new(None),
            last_action_at: Cell::new(None),
            suppress_activate: Cell::new(false),
            highlight: RefCell::new(None),
            content_fingerprint: RefCell::new(String::new()),
            mount_rebuild_queued: Cell::new(false),
            recent_rebuild_queued: Cell::new(false),
            _volume_monitor: monitor.clone(),
        });

        sb.rebuild();
        schedule_gvfs_probe(Rc::clone(&sb));

        // Pick up gtk-sync server/client after install without restarting gtk-files.
        {
            let sb2 = Rc::clone(&sb);
            glib::timeout_add_local(std::time::Duration::from_secs(8), move || {
                sb2.refresh_sync_if_changed();
                glib::ControlFlow::Continue
            });
        }
        // Poll status.json for busy icon + per-file emblems (~1.5s).
        // Also drive Setup Sync loading state while an install is in progress.
        {
            let sb2 = Rc::clone(&sb);
            glib::timeout_add_local(std::time::Duration::from_millis(1500), move || {
                let pending = sync_setup::setup_progress().is_some();
                if pending {
                    sync_setup::refresh_setup_detail_for_elapsed();
                    sync_setup::tick_setup_progress();
                }
                sb2.poll_client_status();
                if pending || sync_setup::setup_progress().is_some() {
                    sb2.refresh_sync_if_changed();
                }
                // If still pending after tick (unit not up yet), ensure loading row stays.
                // refresh_sync_if_changed only rebuilds on fingerprint change — when we
                // first enter pending, notify_setup_progress already rebuilt.
                glib::ControlFlow::Continue
            });
        }

        // Split handlers so one click never runs both paths:
        // - navigable places → row_selected only
        // - action places (Connect / Setup Sync) → row_activated only (+ debounce)
        {
            let sb2 = Rc::clone(&sb);
            list.connect_row_activated(move |_, row| {
                let Some(place) = row_place(row) else {
                    return;
                };
                if !is_action_place(&place) {
                    return;
                }
                sb2.emit_place(place);
            });
        }
        {
            let sb2 = Rc::clone(&sb);
            list.connect_row_selected(move |_, row| {
                if sb2.suppress_activate.get() {
                    return;
                }
                let Some(row) = row else {
                    return;
                };
                let Some(place) = row_place(row) else {
                    return;
                };
                if is_action_place(&place) {
                    return;
                }
                sb2.emit_place(place);
            });
        }

        // Refresh Mounted Drives when volumes appear / disappear.
        // Ignore mount_changed (property chatter) — it does not change the list
        // and was flashing the whole sidebar. Debounce add/remove.
        {
            let sb2 = Rc::clone(&sb);
            let queue_rebuild = Rc::new(move || {
                if sb2.mount_rebuild_queued.get() {
                    return;
                }
                sb2.mount_rebuild_queued.set(true);
                let sb2 = Rc::clone(&sb2);
                glib::timeout_add_local_once(Duration::from_millis(250), move || {
                    sb2.mount_rebuild_queued.set(false);
                    // Fingerprint early-out inside rebuild skips the flash when
                    // the visible drive list did not actually change.
                    sb2.rebuild();
                });
            });
            {
                let queue_rebuild = Rc::clone(&queue_rebuild);
                monitor.connect_mount_added(move |_, _| queue_rebuild());
            }
            {
                let queue_rebuild = Rc::clone(&queue_rebuild);
                monitor.connect_mount_removed(move |_, _| queue_rebuild());
            }
            {
                let queue_rebuild = Rc::clone(&queue_rebuild);
                monitor.connect_volume_added(move |_, _| queue_rebuild());
            }
            {
                let queue_rebuild = Rc::clone(&queue_rebuild);
                monitor.connect_volume_removed(move |_, _| queue_rebuild());
            }
        }

        sb
    }

    pub fn set_on_activate<F: Fn(Place) + 'static>(&self, f: F) {
        *self.on_activate.borrow_mut() = Some(Rc::new(f));
    }

    fn emit_place(&self, place: Place) {
        if self.suppress_activate.get() {
            return;
        }
        if is_action_place(&place) {
            let now = Instant::now();
            if let Some(prev) = self.last_action_at.get() {
                if now.duration_since(prev) < Duration::from_millis(750) {
                    return;
                }
            }
            self.last_action_at.set(Some(now));
        }
        // User chose this place — remember it so rebuild can restore without navigating.
        if !is_action_place(&place) {
            *self.highlight.borrow_mut() = Some(place.clone());
        }
        if let Some(cb) = self.on_activate.borrow().as_ref() {
            cb(place);
        }
    }

    fn with_activate_suppressed<F: FnOnce()>(&self, f: F) {
        let prev = self.suppress_activate.get();
        self.suppress_activate.set(true);
        f();
        self.suppress_activate.set(prev);
    }

    fn select_place_quiet(&self, place: &Place) {
        match place {
            Place::Trash => {
                let mut i = 0;
                while let Some(row) = self.list.row_at_index(i) {
                    if matches!(row_place(&row), Some(Place::Trash)) {
                        self.list.select_row(Some(&row));
                        return;
                    }
                    i += 1;
                }
            }
            Place::Path(path) => {
                let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
                let mut i = 0;
                while let Some(row) = self.list.row_at_index(i) {
                    if let Some(Place::Path(p)) = row_place(&row) {
                        let pc = p.canonicalize().unwrap_or_else(|_| p.clone());
                        if pc == canon || p == *path {
                            self.list.select_row(Some(&row));
                            return;
                        }
                    }
                    i += 1;
                }
            }
            Place::Uri(uri) => {
                let mut i = 0;
                while let Some(row) = self.list.row_at_index(i) {
                    if let Some(Place::Uri(u)) = row_place(&row) {
                        if u == *uri {
                            self.list.select_row(Some(&row));
                            return;
                        }
                    }
                    i += 1;
                }
            }
            Place::Recent => {
                let mut i = 0;
                while let Some(row) = self.list.row_at_index(i) {
                    if matches!(row_place(&row), Some(Place::Recent)) {
                        self.list.select_row(Some(&row));
                        return;
                    }
                    i += 1;
                }
            }
            Place::Bookmarks => {
                let mut i = 0;
                while let Some(row) = self.list.row_at_index(i) {
                    if matches!(row_place(&row), Some(Place::Bookmarks)) {
                        self.list.select_row(Some(&row));
                        return;
                    }
                    i += 1;
                }
            }
            Place::ConnectNetwork | Place::SetupSync => {}
        }
    }

    pub fn set_on_open_tab<F: Fn(Place) + 'static>(&self, f: F) {
        *self.on_open_tab.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_open_window<F: Fn(Place) + 'static>(&self, f: F) {
        *self.on_open_window.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_remove_sync_client<F: Fn() + 'static>(&self, f: F) {
        *self.on_remove_sync_client.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_remove_sync_server<F: Fn() + 'static>(&self, f: F) {
        *self.on_remove_sync_server.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_client_status<F: Fn() + 'static>(&self, f: F) {
        *self.on_client_status.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_open_locations<F: Fn() -> Vec<gio::File> + 'static>(&self, f: F) {
        *self.on_open_locations.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_on_leave_mount<F: Fn(gio::File) + 'static>(&self, f: F) {
        *self.on_leave_mount.borrow_mut() = Some(Rc::new(f));
    }

    fn poll_client_status(self: &Rc<Self>) {
        let status = sync_status::load_client_status();
        let busy_fp = status
            .as_ref()
            .map(|s| format!("{}", s.is_transferring()))
            .unwrap_or_else(|| "false".into());
        let full_fp = status
            .as_ref()
            .map(|s| s.fingerprint())
            .unwrap_or_default();

        if busy_fp != *self.client_busy_fingerprint.borrow() {
            *self.client_busy_fingerprint.borrow_mut() = busy_fp;
            // Do NOT full-rebuild here — wiping the places list every busy flip
            // makes the sidebar flash. Header chip + file emblems still refresh.
            if let Some(cb) = self.on_client_status.borrow().as_ref() {
                cb();
            }
            return;
        }

        if full_fp == *self.client_status_fingerprint.borrow() {
            return;
        }
        *self.client_status_fingerprint.borrow_mut() = full_fp;
        if let Some(cb) = self.on_client_status.borrow().as_ref() {
            cb();
        }
    }

    /// Rebuild after a short delay (folder navigation updating Recent).
    pub fn rebuild_debounced(self: &Rc<Self>) {
        if self.recent_rebuild_queued.get() {
            return;
        }
        self.recent_rebuild_queued.set(true);
        let sb = Rc::clone(self);
        glib::timeout_add_local_once(Duration::from_millis(600), move || {
            sb.recent_rebuild_queued.set(false);
            sb.rebuild();
        });
    }

    pub fn rebuild(self: &Rc<Self>) {
        // Skip no-op rebuilds — destroying/recreating every row is the flash.
        let next_fp = self.compute_content_fingerprint();
        if next_fp == *self.content_fingerprint.borrow() {
            // Still restore highlight without wiping widgets.
            let restore = self.highlight.borrow().clone();
            if let Some(place) = restore.as_ref() {
                self.with_activate_suppressed(|| {
                    self.select_place_quiet(place);
                });
            }
            return;
        }
        *self.content_fingerprint.borrow_mut() = next_fp;

        // Browse selection mode always keeps a row selected. Rebuilding would
        // otherwise auto-select Home and fire row_selected → navigate away from
        // Trash / the current folder.
        let restore = self.highlight.borrow().clone();
        let scroll_y = self.scroll.vadjustment().value();
        self.with_activate_suppressed(|| {
            while let Some(child) = self.list.first_child() {
                self.list.remove(&child);
            }

            let places_fixed: Vec<(&str, &str, Place)> = vec![
                ("user-home-symbolic", "Home", Place::Path(home_dir())),
                (
                    "preferences-system-time-symbolic",
                    "Recent",
                    Place::Recent,
                ),
                (
                    "user-bookmarks-symbolic",
                    "Bookmarks",
                    Place::Bookmarks,
                ),
                (
                    "user-desktop-symbolic",
                    "Desktop",
                    Place::Path(xdg_user_dir("DESKTOP", "Desktop")),
                ),
                (
                    "folder-documents-symbolic",
                    "Documents",
                    Place::Path(xdg_user_dir("DOCUMENTS", "Documents")),
                ),
                (
                    "folder-download-symbolic",
                    "Downloads",
                    Place::Path(xdg_user_dir("DOWNLOAD", "Downloads")),
                ),
                (
                    "folder-music-symbolic",
                    "Music",
                    Place::Path(xdg_user_dir("MUSIC", "Music")),
                ),
                (
                    "folder-pictures-symbolic",
                    "Pictures",
                    Place::Path(xdg_user_dir("PICTURES", "Pictures")),
                ),
                (
                    "folder-videos-symbolic",
                    "Videos",
                    Place::Path(xdg_user_dir("VIDEOS", "Videos")),
                ),
                (
                    "drive-harddisk-symbolic",
                    "Computer",
                    Place::Path(PathBuf::from("/")),
                ),
                ("user-trash-symbolic", "Trash", Place::Trash),
            ];

            for (icon, label, place) in places_fixed {
                if let Place::Path(ref p) = place {
                    if *p != home_dir() && p != Path::new("/") && !p.exists() {
                        continue;
                    }
                }
                let row = make_row(icon, label, place.clone());
                install_place_context_menu(&row, place, Rc::clone(self), None);
                self.list.append(&row);
            }

            // Mounted drives under /media (PN, MEDIA, USB, …), phone MTP/PTP,
            // and unmounted volumes ready to mount.
            let mounted = user_mounted_drives();
            let unmounted = unmounted_volumes();
            self.list.append(&make_header("Mounted Drives"));
            if mounted.is_empty() && unmounted.is_empty() {
                self.list.append(&make_dim_note("No extra drives mounted"));
            }
            for mount in mounted {
                let row = make_mount_row(&mount, Rc::clone(self));
                self.list.append(&row);
            }
            for volume in unmounted {
                let row = make_unmounted_volume_row(&volume, Rc::clone(self));
                self.list.append(&row);
            }

            // Network section is always shown: connect action + live mounts + ~/Network.
            let net_mounts = if volume_monitor_safe() {
                crate::network::sync_home_shortcuts();
                crate::network::network_mounts()
            } else {
                Vec::new()
            };
            let network_home = crate::network::network_home_dir();
            self.list.append(&make_header("Network"));
            {
                let place = Place::ConnectNetwork;
                let row = make_row(
                    "network-server-symbolic",
                    "Connect to Network…",
                    place.clone(),
                );
                // Action row: activate only (not selectable) so one click ≠ two dialogs.
                row.set_selectable(false);
                self.list.append(&row);
            }
            if network_home.is_dir() {
                let place = Place::Path(network_home.clone());
                let row = make_row("network-workgroup-symbolic", "Network Home", place.clone());
                install_place_context_menu(&row, place, Rc::clone(self), None);
                self.list.append(&row);
            }
            for mount in net_mounts {
                let row = make_network_mount_row(&mount, Rc::clone(self));
                self.list.append(&row);
            }

            // Sync section: Active → Setup Sync (directly under it) → client folder.
            sync_status::invalidate_sync_cache();
            let sync = sync_setup::probe_sync_status();
            *self.sync_fingerprint.borrow_mut() = sync.fingerprint();
            if let Some(st) = sync_status::load_client_status() {
                *self.client_status_fingerprint.borrow_mut() = st.fingerprint();
                *self.client_busy_fingerprint.borrow_mut() = format!("{}", st.is_transferring());
            } else {
                *self.client_status_fingerprint.borrow_mut() = String::new();
                *self.client_busy_fingerprint.borrow_mut() = String::new();
            }
            self.list.append(&make_header("Sync"));
            let sync_progress = sync_setup::setup_progress();
            if let Some(server) = sync.server.as_ref() {
                self.list
                    .append(&make_server_status_row(&server.endpoint_label(), Rc::clone(self)));
            } else if let Some(progress) = sync_progress
                .as_ref()
                .filter(|p| p.kind == sync_setup::SetupKind::Server)
            {
                self.list
                    .append(&make_sync_setup_pending_row(progress));
            }
            {
                let place = Place::SetupSync;
                let row = make_row_compact(
                    "list-add-symbolic",
                    "Setup Sync",
                    place,
                );
                row.set_selectable(false);
                self.list.append(&row);
            }
            if let Some(root) = sync.client_root {
                let name = root
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| root.display().to_string());
                let tip = root.display().to_string();
                let place = Place::Path(root);
                let busy = sync_status::load_client_status()
                    .map(|s| s.is_transferring())
                    .unwrap_or(false);
                let row = make_sync_client_row(&name, &tip, place, busy, Rc::clone(self));
                self.list.append(&row);
            } else if let Some(progress) = sync_progress
                .as_ref()
                .filter(|p| p.kind == sync_setup::SetupKind::Client)
            {
                self.list
                    .append(&make_sync_setup_pending_row(progress));
            }

            let data = places::load();

            // Favorites
            if !data.favorites.is_empty() {
                self.list.append(&make_header("Favorites"));
                for fav in &data.favorites {
                    let name = fav
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| fav.display().to_string());
                    let place = Place::Path(fav.clone());
                    let row = make_row("starred-symbolic", &name, place.clone());
                    let path = fav.clone();
                    let remove = PlaceRemove::Favorite(path);
                    install_place_context_menu(&row, place, Rc::clone(self), Some(remove));
                    self.list.append(&row);
                }
            }

            // Bookmarks live in the main panel via Place::Bookmarks (like Recent).

            if let Some(place) = restore.as_ref() {
                self.select_place_quiet(place);
            }
        });
        // Restore scroll after layout so Trash / deep places stay in view.
        let adj = self.scroll.vadjustment();
        let restore_y = scroll_y;
        glib::idle_add_local_once(move || {
            let upper = adj.upper() - adj.page_size();
            adj.set_value(restore_y.clamp(0.0, upper.max(0.0)));
        });
    }

    pub fn select_path(&self, path: &Path) {
        *self.highlight.borrow_mut() = Some(Place::Path(path.to_path_buf()));
        self.with_activate_suppressed(|| {
            self.select_place_quiet(&Place::Path(path.to_path_buf()));
        });
    }

    pub fn select_trash(&self) {
        *self.highlight.borrow_mut() = Some(Place::Trash);
        self.with_activate_suppressed(|| {
            self.select_place_quiet(&Place::Trash);
        });
    }

    pub fn select_recent(&self) {
        *self.highlight.borrow_mut() = Some(Place::Recent);
        self.with_activate_suppressed(|| {
            self.select_place_quiet(&Place::Recent);
        });
    }

    pub fn select_bookmarks(&self) {
        *self.highlight.borrow_mut() = Some(Place::Bookmarks);
        self.with_activate_suppressed(|| {
            self.select_place_quiet(&Place::Bookmarks);
        });
    }

    /// Rebuild sidebar if gtk-sync server/client status changed.
    pub fn refresh_sync_if_changed(self: &Rc<Self>) {
        let sync = sync_setup::probe_sync_status();
        let fp = sync.fingerprint();
        if fp != *self.sync_fingerprint.borrow() {
            *self.sync_fingerprint.borrow_mut() = fp;
            crate::sync_status::invalidate_sync_cache();
            self.rebuild();
            // Header chip must clear when the client disappears even if a stale
            // status.json fingerprint did not change.
            if let Some(cb) = self.on_client_status.borrow().as_ref() {
                cb();
            }
        }
    }

    /// Force a sync-status refresh (e.g. after launching the installer).
    pub fn refresh_sync_soon(self: &Rc<Self>) {
        for secs in [2u32, 6, 15] {
            let sb = Rc::clone(self);
            glib::timeout_add_local_once(std::time::Duration::from_secs(secs.into()), move || {
                sb.refresh_sync_if_changed();
            });
        }
    }

    /// Stable snapshot of everything the sidebar draws. Used to skip no-op rebuilds.
    fn compute_content_fingerprint(&self) -> String {
        let mut parts: Vec<String> = Vec::new();

        for (_, label, place) in [
            ("", "Home", Place::Path(home_dir())),
            ("", "Desktop", Place::Path(xdg_user_dir("DESKTOP", "Desktop"))),
            (
                "",
                "Documents",
                Place::Path(xdg_user_dir("DOCUMENTS", "Documents")),
            ),
            (
                "",
                "Downloads",
                Place::Path(xdg_user_dir("DOWNLOAD", "Downloads")),
            ),
            ("", "Music", Place::Path(xdg_user_dir("MUSIC", "Music"))),
            (
                "",
                "Pictures",
                Place::Path(xdg_user_dir("PICTURES", "Pictures")),
            ),
            ("", "Videos", Place::Path(xdg_user_dir("VIDEOS", "Videos"))),
            ("", "Computer", Place::Path(PathBuf::from("/"))),
            ("", "Trash", Place::Trash),
        ] {
            match &place {
                Place::Path(p) => {
                    if *p == home_dir() || p == Path::new("/") || p.exists() {
                        parts.push(format!("p:{label}:{}", p.display()));
                    }
                }
                Place::Trash => parts.push("p:Trash".into()),
                _ => {}
            }
        }

        for mount in user_mounted_drives() {
            parts.push(format!(
                "d:{}:{}",
                mount_display_name(&mount),
                mount_safe_id(&mount)
            ));
        }
        for vol in unmounted_volumes() {
            parts.push(format!("u:{}", vol.name()));
        }

        if volume_monitor_safe() {
            crate::network::sync_home_shortcuts();
            for mount in crate::network::network_mounts() {
                parts.push(format!("n:{}:{}", mount.name(), mount_safe_id(&mount)));
            }
        }
        let network_home = crate::network::network_home_dir();
        if network_home.is_dir() {
            parts.push(format!("nh:{}", network_home.display()));
        }

        let sync = sync_setup::probe_sync_status();
        parts.push(format!("s:{}", sync.fingerprint()));
        if let Some(progress) = sync_setup::setup_progress() {
            parts.push(format!(
                "sp:{:?}:{}:{}",
                progress.kind, progress.running, progress.detail
            ));
        }
        let busy = sync_status::load_client_status()
            .map(|s| s.is_transferring())
            .unwrap_or(false);
        parts.push(format!("sb:{busy}"));

        let data = places::load();
        for fav in &data.favorites {
            parts.push(format!("f:{}", fav.display()));
        }
        for bm in places::load_bookmarks() {
            parts.push(format!(
                "b:{}:{}:{}",
                bm.label,
                bm.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                bm.uri.clone().unwrap_or_default()
            ));
        }
        // Recent folders live in a popover now — do not fingerprint them here
        // or every navigate would rebuild the whole sidebar.

        parts.join("\n")
    }
}

const DEVICE_SCHEMES: &[&str] = &["mtp", "gphoto", "gphoto2", "afc"];

thread_local! {
    /// `None` until a background `stat` of `/run/user/…/gvfs` finishes. While
    /// unknown or stuck, skip `VolumeMonitor::mounts()` so a wedged GVFS FUSE
    /// cannot block the UI on `request_wait_answer`.
    static GVFS_MONITOR_OK: Cell<Option<bool>> = const { Cell::new(None) };
}

fn volume_monitor_safe() -> bool {
    GVFS_MONITOR_OK.with(|c| c.get() == Some(true))
}

fn probe_gvfs_fuse_responsive() -> bool {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".into());
    let gvfs = format!("{runtime}/gvfs");
    match std::process::Command::new("timeout")
        .args(["0.4", "stat", "-t", &gvfs])
        .status()
    {
        // 124 = timeout(1) killed stat — FUSE is wedged.
        Ok(st) => st.code() != Some(124),
        Err(_) => true,
    }
}

fn schedule_gvfs_probe(sidebar: Rc<Sidebar>) {
    let done = Arc::new(AtomicBool::new(false));
    let ok = Arc::new(AtomicBool::new(false));
    {
        let done = Arc::clone(&done);
        let ok = Arc::clone(&ok);
        std::thread::Builder::new()
            .name("gtk-files-gvfs-probe".into())
            .spawn(move || {
                ok.store(probe_gvfs_fuse_responsive(), Ordering::SeqCst);
                done.store(true, Ordering::SeqCst);
            })
            .ok();
    }
    let started = Instant::now();
    glib::timeout_add_local(Duration::from_millis(50), move || {
        if !done.load(Ordering::SeqCst) {
            if started.elapsed() > Duration::from_secs(2) {
                GVFS_MONITOR_OK.with(|c| c.set(Some(false)));
                return glib::ControlFlow::Break;
            }
            return glib::ControlFlow::Continue;
        }
        let responsive = ok.load(Ordering::SeqCst);
        GVFS_MONITOR_OK.with(|c| c.set(Some(responsive)));
        if responsive {
            sidebar.rebuild();
        }
        glib::ControlFlow::Break
    });
}

fn mount_root_uri(mount: &gio::Mount) -> String {
    mount.root().uri().to_string()
}

fn mount_uri_is_gvfs(uri: &str) -> bool {
    let u = uri.to_ascii_lowercase();
    u.contains("/gvfs/")
        || u.contains("gvfsd-fuse")
        || DEVICE_SCHEMES.iter().any(|s| u.starts_with(&format!("{s}:")))
        || crate::network::uri_is_network_scheme(&u)
}

/// Local path only when it will not touch a stuck FUSE mount.
fn mount_safe_local_path(mount: &gio::Mount) -> Option<PathBuf> {
    let uri = mount_root_uri(mount);
    if !uri.starts_with("file://") || mount_uri_is_gvfs(&uri) {
        return None;
    }
    mount.root().path()
}

fn mount_safe_id(mount: &gio::Mount) -> String {
    mount_safe_local_path(mount)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| mount_root_uri(mount))
}

/// User-facing mounts for the Mounted Drives sidebar section.
/// Includes `/media` / `/run/media` volumes (PN, MEDIA, USB sticks, …),
/// phone MTP / camera PTP mounts under GVFS, and classic removable drives —
/// not the root FS, boot, or snap mounts.
fn user_mounted_drives() -> Vec<gio::Mount> {
    if !volume_monitor_safe() {
        return Vec::new();
    }
    let monitor = gio::VolumeMonitor::get();
    let mut mounts: Vec<gio::Mount> = monitor
        .mounts()
        .into_iter()
        .filter(is_user_mounted_drive)
        .collect();
    mounts.sort_by(|a, b| {
        mount_display_name(a)
            .to_ascii_lowercase()
            .cmp(&mount_display_name(b).to_ascii_lowercase())
            .then_with(|| mount_safe_id(a).cmp(&mount_safe_id(b)))
    });
    mounts
}

fn mount_uri_scheme(mount: &gio::Mount) -> String {
    mount
        .root()
        .uri_scheme()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Phone MTP, camera PTP (`gphoto`/`gphoto2`), or iOS AFC mount via GVFS.
fn is_phone_or_camera_mount(mount: &gio::Mount) -> bool {
    let uri = mount_root_uri(mount);
    let scheme = mount_uri_scheme(mount);
    if DEVICE_SCHEMES.iter().any(|s| *s == scheme) {
        return true;
    }
    let u = uri.to_ascii_lowercase();
    u.contains("/gvfs/")
        && DEVICE_SCHEMES
            .iter()
            .any(|sch| u.contains(&format!("{sch}:")))
}

fn is_user_mounted_drive(mount: &gio::Mount) -> bool {
    // Phones / cameras often have no GDrive and live under /run/user/…/gvfs/.
    if is_phone_or_camera_mount(mount) {
        return true;
    }

    let uri = mount_root_uri(mount);
    if mount_uri_is_gvfs(&uri) {
        return false;
    }
    let Some(path) = mount_safe_local_path(mount) else {
        return false;
    };
    let s = path.to_string_lossy();
    if s == "/" || s.starts_with("/boot") || s.starts_with("/snap") || s.starts_with("/var/") {
        return false;
    }

    // Anything under the classic automount roots is a "mounted drive" the
    // user expects to browse / eject — including NVMe partitions at /media.
    if s.starts_with("/media/") || s.starts_with("/run/media/") {
        return true;
    }

    if let Some(drive) = mount.drive() {
        if drive.is_removable() || drive.can_eject() || mount.can_eject() {
            return !drive_looks_system_root(&drive);
        }
    }

    false
}

fn drive_looks_system_root(drive: &gio::Drive) -> bool {
    // Keep the OS root disk out of Mounted Drives when its only mount is `/`.
    // Removable USB drives without a unix-device id (some phones) are kept.
    if drive.is_removable() || drive.can_eject() {
        return false;
    }
    let id = drive
        .identifier("unix-device")
        .unwrap_or_default()
        .to_ascii_lowercase();
    id.is_empty()
}

/// Prefer a human label over bare GVFS scheme names like "mtp".
fn mount_display_name(mount: &gio::Mount) -> String {
    if let Some(vol) = mount.volume() {
        let n = vol.name().to_string();
        if !n.is_empty() {
            return n;
        }
    }
    if let Some(drive) = mount.drive() {
        let n = drive.name().to_string();
        if !n.is_empty() {
            return n;
        }
    }
    let raw = mount.name().to_string();
    let lower = raw.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "" | "mtp" | "gphoto" | "gphoto2" | "afc" | "ptp"
    ) {
        if let Some(pretty) = pretty_name_from_device_uri(&mount.root().uri()) {
            return pretty;
        }
        if raw.is_empty() {
            return "Phone".into();
        }
    }
    raw
}

/// `mtp://nubia_REDMAGIC_10_Pro_SERIAL/` → `nubia REDMAGIC 10 Pro`.
fn pretty_name_from_device_uri(uri: &str) -> Option<String> {
    let rest = uri.split("://").nth(1)?;
    let host = rest.split('/').next()?.trim();
    if host.is_empty() {
        return None;
    }
    let host = host
        .strip_prefix("host=")
        .unwrap_or(host)
        .trim_matches(|c| c == '[' || c == ']');
    let mut parts: Vec<&str> = host.split('_').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    // Drop trailing serial-like tokens (long alphanumeric IDs).
    while parts.len() > 1 {
        let last = *parts.last().unwrap();
        let serialish = last.len() >= 8 && last.chars().all(|c| c.is_ascii_alphanumeric());
        if serialish {
            parts.pop();
        } else {
            break;
        }
    }
    Some(parts.join(" "))
}

/// Volumes that exist but are not currently mounted (show with a Mount button).
fn unmounted_volumes() -> Vec<gio::Volume> {
    if !volume_monitor_safe() {
        return Vec::new();
    }
    let monitor = gio::VolumeMonitor::get();
    let mut vols: Vec<gio::Volume> = monitor
        .volumes()
        .into_iter()
        .filter(|v| v.get_mount().is_none() && v.can_mount())
        .collect();
    vols.sort_by(|a, b| {
        a.name()
            .to_ascii_lowercase()
            .cmp(&b.name().to_ascii_lowercase())
    });
    vols
}

fn make_dim_note(text: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_selectable(false);
    row.set_activatable(false);
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.add_css_class("dim-label");
    label.add_css_class("caption");
    label.set_margin_start(16);
    label.set_margin_end(8);
    label.set_margin_top(2);
    label.set_margin_bottom(4);
    row.set_child(Some(&label));
    row
}

fn make_header(text: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_selectable(false);
    row.set_activatable(false);
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.add_css_class("dim-label");
    label.add_css_class("caption-heading");
    label.set_margin_start(10);
    label.set_margin_end(8);
    label.set_margin_top(10);
    label.set_margin_bottom(2);
    row.set_child(Some(&label));
    row.set_widget_name("header");
    row
}

/// Non-activatable two-line server status: "Active" + indented host:port.
fn make_server_status_row(endpoint: &str, sidebar: Rc<Sidebar>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_selectable(false);
    row.set_activatable(false);

    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    outer.set_margin_start(16);
    outer.set_margin_end(4);
    outer.set_margin_top(1);
    outer.set_margin_bottom(4);

    let image = gtk::Image::from_icon_name("network-server-symbolic");
    image.set_valign(gtk::Align::Start);
    image.add_css_class("dim-label");

    let texts = gtk::Box::new(gtk::Orientation::Vertical, 0);
    texts.set_hexpand(true);

    let active = gtk::Label::new(Some("Active"));
    active.set_xalign(0.0);
    active.add_css_class("caption");

    let host = gtk::Label::new(Some(endpoint));
    host.set_xalign(0.0);
    host.set_margin_start(8);
    host.set_ellipsize(gtk::pango::EllipsizeMode::End);
    host.add_css_class("caption");
    host.add_css_class("dim-label");
    host.set_tooltip_text(Some(endpoint));

    texts.append(&active);
    texts.append(&host);
    outer.append(&image);
    outer.append(&texts);

    let remove = gtk::Button::from_icon_name("list-remove-symbolic");
    remove.add_css_class("flat");
    remove.add_css_class("circular");
    remove.set_tooltip_text(Some("Uninstall sync server…"));
    remove.set_valign(gtk::Align::Start);
    remove.set_focus_on_click(false);
    remove.connect_clicked(move |_| {
        if let Some(cb) = sidebar.on_remove_sync_server.borrow().as_ref() {
            cb();
        }
    });
    outer.append(&remove);

    row.set_child(Some(&outer));
    row.set_widget_name("sync-status");
    row
}

/// Loading row while Setup Sync install is running / waiting for the unit.
fn make_sync_setup_pending_row(progress: &sync_setup::SetupProgress) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_selectable(false);
    row.set_activatable(false);

    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    outer.set_margin_start(16);
    outer.set_margin_end(8);
    outer.set_margin_top(4);
    outer.set_margin_bottom(4);

    let spinner = gtk::Spinner::new();
    spinner.set_spinning(true);
    spinner.set_valign(gtk::Align::Center);
    spinner.set_size_request(16, 16);

    let texts = gtk::Box::new(gtk::Orientation::Vertical, 2);
    texts.set_hexpand(true);

    let title = match progress.kind {
        sync_setup::SetupKind::Server => "Setting up server…",
        sync_setup::SetupKind::Client => "Setting up client…",
    };
    let head = gtk::Label::new(Some(title));
    head.set_xalign(0.0);
    head.add_css_class("caption");

    let detail = gtk::Label::new(Some(&progress.detail));
    detail.set_xalign(0.0);
    detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
    detail.add_css_class("caption");
    detail.add_css_class("dim-label");
    detail.set_tooltip_text(Some(
        "Setup is still running. This can take a minute while packages and services start.",
    ));

    texts.append(&head);
    texts.append(&detail);
    outer.append(&spinner);
    outer.append(&texts);

    row.set_child(Some(&outer));
    row.set_widget_name("sync-setup-pending");
    row
}

/// Sync client folder row with disconnect control (keeps files on disk).
fn make_sync_client_row(
    name: &str,
    tip: &str,
    place: Place,
    busy: bool,
    sidebar: Rc<Sidebar>,
) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    box_.set_margin_start(8);
    box_.set_margin_end(4);
    box_.set_margin_top(2);
    box_.set_margin_bottom(2);

    let image = if busy {
        let img = gtk::Image::from_icon_name("view-refresh-symbolic");
        img.set_tooltip_text(Some("Syncing…"));
        img
    } else {
        gtk::Image::from_icon_name("folder-symbolic")
    };
    let lbl = gtk::Label::new(Some(name));
    lbl.set_xalign(0.0);
    lbl.set_hexpand(true);
    lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
    box_.append(&image);
    box_.append(&lbl);

    let disconnect = gtk::Button::from_icon_name("media-eject-symbolic");
    disconnect.add_css_class("flat");
    disconnect.add_css_class("circular");
    disconnect.set_tooltip_text(Some("Disconnect sync folder…"));
    disconnect.set_valign(gtk::Align::Center);
    disconnect.set_focus_on_click(false);
    {
        let sidebar = Rc::clone(&sidebar);
        disconnect.connect_clicked(move |btn| {
            if let Some(row) = btn
                .ancestor(gtk::ListBoxRow::static_type())
                .and_downcast::<gtk::ListBoxRow>()
            {
                row.set_activatable(false);
                glib::idle_add_local_once({
                    let row = row.clone();
                    move || row.set_activatable(true)
                });
            }
            if let Some(cb) = sidebar.on_remove_sync_client.borrow().as_ref() {
                cb();
            }
        });
    }
    box_.append(&disconnect);

    row.set_child(Some(&box_));
    row.set_tooltip_text(Some(tip));
    row.set_widget_name("place");
    set_row_place(&row, place.clone());
    install_place_context_menu(
        &row,
        place,
        sidebar,
        Some(PlaceRemove::SyncClient),
    );
    row
}

fn make_row(icon: &str, label: &str, place: Place) -> gtk::ListBoxRow {
    make_row_styled(icon, label, place, false)
}

fn make_row_compact(icon: &str, label: &str, place: Place) -> gtk::ListBoxRow {
    make_row_styled(icon, label, place, true)
}

fn make_row_styled(icon: &str, label: &str, place: Place, compact: bool) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    box_.set_margin_start(if compact { 16 } else { 8 });
    box_.set_margin_end(8);
    box_.set_margin_top(if compact { 1 } else { 4 });
    box_.set_margin_bottom(if compact { 2 } else { 4 });
    let image = gtk::Image::from_icon_name(icon);
    let lbl = gtk::Label::new(Some(label));
    lbl.set_xalign(0.0);
    lbl.set_hexpand(true);
    lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
    if compact {
        lbl.add_css_class("caption");
    }
    box_.append(&image);
    box_.append(&lbl);
    row.set_child(Some(&box_));

    // Keep a CSS-safe name for headers/trash; store the real Place in widget data
    // so paths with `/` are not lost via widget-name / CSS identifier limits.
    row.set_widget_name(match &place {
        Place::Path(_) | Place::Uri(_) => "place",
        Place::Trash => "trash",
        Place::Recent => "recent",
        Place::Bookmarks => "bookmarks",
        Place::ConnectNetwork => "connect-network",
        Place::SetupSync => "setup-sync",
    });
    set_row_place(&row, place);
    row
}

fn make_mount_row(mount: &gio::Mount, sidebar: Rc<Sidebar>) -> gtk::ListBoxRow {
    make_mount_row_with_icon(mount, sidebar, &mount_icon_name(mount))
}

fn make_unmounted_volume_row(volume: &gio::Volume, sidebar: Rc<Sidebar>) -> gtk::ListBoxRow {
    let name = volume.name().to_string();
    let row = gtk::ListBoxRow::new();
    row.set_selectable(false);
    row.set_activatable(false);

    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    box_.set_margin_start(8);
    box_.set_margin_end(4);
    box_.set_margin_top(2);
    box_.set_margin_bottom(2);

    let image = gtk::Image::from_icon_name(volume_icon_name(volume));
    image.add_css_class("dim-label");
    let lbl = gtk::Label::new(Some(&name));
    lbl.set_xalign(0.0);
    lbl.set_hexpand(true);
    lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
    lbl.add_css_class("dim-label");
    lbl.set_tooltip_text(Some("Not mounted"));
    box_.append(&image);
    box_.append(&lbl);

    let mount_btn = gtk::Button::from_icon_name("media-playback-start-symbolic");
    mount_btn.add_css_class("flat");
    mount_btn.add_css_class("circular");
    mount_btn.set_tooltip_text(Some("Mount"));
    mount_btn.set_valign(gtk::Align::Center);
    mount_btn.set_focus_on_click(false);
    let volume = volume.clone();
    let sidebar = Rc::clone(&sidebar);
    mount_btn.connect_clicked(move |_| {
        mount_volume(&volume, Rc::clone(&sidebar));
    });
    box_.append(&mount_btn);

    row.set_child(Some(&box_));
    row.set_widget_name("unmounted-volume");
    row
}

fn mount_volume(volume: &gio::Volume, sidebar: Rc<Sidebar>) {
    let volume = volume.clone();
    let op = gtk::MountOperation::new(None::<&gtk::Window>);
    volume.mount(
        gio::MountMountFlags::NONE,
        Some(&op),
        None::<&gio::Cancellable>,
        move |res| {
            if let Err(e) = res {
                eprintln!("gtk-files: mount failed: {e}");
            }
            // VolumeMonitor signals also rebuild; this covers quiet failures.
            sidebar.rebuild();
        },
    );
}

fn make_network_mount_row(mount: &gio::Mount, sidebar: Rc<Sidebar>) -> gtk::ListBoxRow {
    make_mount_row_with_icon(mount, sidebar, crate::network::network_mount_icon(mount))
}

fn make_mount_row_with_icon(
    mount: &gio::Mount,
    sidebar: Rc<Sidebar>,
    icon_name: &str,
) -> gtk::ListBoxRow {
    let name = mount_display_name(mount);
    let root = mount.root();
    let place = mount_safe_local_path(mount)
        .map(Place::Path)
        .unwrap_or_else(|| Place::Uri(root.uri().to_string()));

    let row = gtk::ListBoxRow::new();
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    box_.set_margin_start(8);
    box_.set_margin_end(4);
    box_.set_margin_top(2);
    box_.set_margin_bottom(2);

    let image = gtk::Image::from_icon_name(icon_name);
    let lbl = gtk::Label::new(Some(&name));
    lbl.set_xalign(0.0);
    lbl.set_hexpand(true);
    lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
    if let Some(path) = mount_safe_local_path(mount) {
        lbl.set_tooltip_text(Some(&path.display().to_string()));
    } else {
        lbl.set_tooltip_text(Some(&root.uri()));
    }
    box_.append(&image);
    box_.append(&lbl);

    let can_eject = mount.can_eject() || mount.can_unmount();
    if can_eject {
        let eject = gtk::Button::from_icon_name("media-eject-symbolic");
        eject.add_css_class("flat");
        eject.add_css_class("circular");
        eject.set_tooltip_text(Some("Eject / Unmount"));
        eject.set_valign(gtk::Align::Center);
        eject.set_focus_on_click(false);
        let mount = mount.clone();
        let sidebar_eject = Rc::clone(&sidebar);
        eject.connect_clicked(move |btn| {
            // Stop the ListBox from activating the row when eject is clicked.
            if let Some(row) = btn
                .ancestor(gtk::ListBoxRow::static_type())
                .and_downcast::<gtk::ListBoxRow>()
            {
                row.set_activatable(false);
                glib::idle_add_local_once({
                    let row = row.clone();
                    move || row.set_activatable(true)
                });
            }
            let parent = btn.root().and_downcast::<gtk::Window>();
            request_eject_or_unmount(&mount, parent.as_ref(), &sidebar_eject);
        });
        box_.append(&eject);
    }

    row.set_child(Some(&box_));
    row.set_widget_name("place");
    set_row_place(&row, place.clone());
    install_place_context_menu(&row, place, sidebar, None);
    row
}

fn mount_icon_name(mount: &gio::Mount) -> String {
    if is_phone_or_camera_mount(mount) {
        let scheme = mount_uri_scheme(mount);
        if scheme.starts_with("gphoto") {
            return "camera-photo-symbolic".into();
        }
        return "phone-symbolic".into();
    }
    if let Some(drive) = mount.drive() {
        let id = drive
            .identifier("unix-device")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if id.contains("sr") || id.contains("cdrom") {
            return "media-optical-symbolic".into();
        }
    }
    "drive-removable-media-symbolic".into()
}

fn volume_icon_name(volume: &gio::Volume) -> &'static str {
    let id = volume
        .identifier("unix-device")
        .unwrap_or_default()
        .to_ascii_lowercase();
    // USB bus devices are typically phones / cameras waiting for MTP/PTP mount.
    if id.starts_with("/dev/bus/usb/") {
        return "phone-symbolic";
    }
    if id.contains("sr") || id.contains("cdrom") {
        return "media-optical-symbolic";
    }
    "drive-harddisk-symbolic"
}

/// Refuse the unmount when a tab is still inside the drive, and offer to
/// leave that folder first. Otherwise unmount and show a dialog if it fails.
fn request_eject_or_unmount(mount: &gio::Mount, parent: Option<&gtk::Window>, sidebar: &Sidebar) {
    let root = mount.root();
    let open = sidebar
        .on_open_locations
        .borrow()
        .as_ref()
        .map(|f| f())
        .unwrap_or_default();
    let inside: Vec<String> = open
        .iter()
        .filter(|file| crate::util::file_is_inside(file, &root))
        .map(|file| {
            file.path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| file.uri().to_string())
        })
        .collect();
    if inside.is_empty() {
        eject_or_unmount(mount, parent.cloned());
        return;
    }
    let name = mount_display_name(mount);
    let listed = inside.join("\n");
    let detail = format!(
        "This window is showing a folder on “{name}”:\n\n{listed}\n\nUnmounting now would fail because that folder is still open."
    );
    let mount = mount.clone();
    let parent_win = parent.cloned();
    let leave = sidebar.on_leave_mount.borrow().clone();
    crate::util::confirm_dialog(
        parent,
        "Can't unmount",
        &detail,
        "Leave and Unmount",
        move |ok| {
            if !ok {
                return;
            }
            if let Some(leave) = leave {
                leave(root);
            }
            let mount = mount.clone();
            let parent_win = parent_win.clone();
            // Let the tab release the directory before the unmount.
            glib::idle_add_local_once(move || {
                eject_or_unmount(&mount, parent_win);
            });
        },
    );
}

fn eject_or_unmount(mount: &gio::Mount, parent: Option<gtk::Window>) {
    let mount = mount.clone();
    let parent_err = parent.clone();
    if mount.can_eject() {
        mount.eject_with_operation(
            gio::MountUnmountFlags::NONE,
            None::<&gio::MountOperation>,
            None::<&gio::Cancellable>,
            move |res| {
                if let Err(e) = res {
                    crate::util::show_error(
                        parent_err.as_ref(),
                        "Can't eject",
                        &e.to_string(),
                    );
                }
            },
        );
    } else if mount.can_unmount() {
        mount.unmount_with_operation(
            gio::MountUnmountFlags::NONE,
            None::<&gio::MountOperation>,
            None::<&gio::Cancellable>,
            move |res| {
                if let Err(e) = res {
                    crate::util::show_error(
                        parent_err.as_ref(),
                        "Can't unmount",
                        &e.to_string(),
                    );
                }
            },
        );
    }
}

enum PlaceRemove {
    Favorite(PathBuf),
    SyncClient,
}

impl PlaceRemove {
    fn label(&self) -> &'static str {
        match self {
            PlaceRemove::Favorite(_) => "Remove from Favorites",
            PlaceRemove::SyncClient => "Disconnect Sync Folder…",
        }
    }
}

fn install_place_context_menu(
    row: &gtk::ListBoxRow,
    place: Place,
    sidebar: Rc<Sidebar>,
    remove: Option<PlaceRemove>,
) {
    let group = gio::SimpleActionGroup::new();
    {
        let sidebar = Rc::clone(&sidebar);
        let place = place.clone();
        let act = gio::SimpleAction::new("open-tab", None);
        act.connect_activate(move |_, _| {
            if let Some(cb) = sidebar.on_open_tab.borrow().as_ref() {
                cb(place.clone());
            }
        });
        group.add_action(&act);
    }
    {
        let sidebar = Rc::clone(&sidebar);
        let place = place.clone();
        let act = gio::SimpleAction::new("open-window", None);
        act.connect_activate(move |_, _| {
            if let Some(cb) = sidebar.on_open_window.borrow().as_ref() {
                cb(place.clone());
            }
        });
        group.add_action(&act);
    }
    let remove_label = remove.as_ref().map(|r| r.label());
    if let Some(remove) = remove {
        let sidebar = Rc::clone(&sidebar);
        let act = gio::SimpleAction::new("remove", None);
        act.connect_activate(move |_, _| {
            match &remove {
                PlaceRemove::Favorite(p) => {
                    places::remove_favorite(p);
                    sidebar.rebuild();
                }
                PlaceRemove::SyncClient => {
                    if let Some(cb) = sidebar.on_remove_sync_client.borrow().as_ref() {
                        cb();
                    }
                }
            }
        });
        group.add_action(&act);
    }
    row.insert_action_group("place", Some(&group));

    let menu = gio::Menu::new();
    let mut icons = gtk_theme::IconMenu::new();
    let open = gio::Menu::new();
    icons.append(
        &open,
        "Open in New Tab",
        "place.open-tab",
        "tab-new-symbolic",
    );
    icons.append(
        &open,
        "Open in New Window",
        "place.open-window",
        "window-new-symbolic",
    );
    menu.append_section(None, &open);

    if let Some(label) = remove_label {
        let danger = gio::Menu::new();
        icons.append(&danger, label, "place.remove", "list-remove-symbolic");
        menu.append_section(None, &danger);
    }

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    icons.bind_popover(&popover);
    popover.set_parent(row);
    popover.set_has_arrow(false);
    {
        let popover_weak = popover.downgrade();
        row.connect_destroy(move |_| {
            if let Some(p) = popover_weak.upgrade() {
                p.unparent();
            }
        });
    }

    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    {
        let popover = popover.clone();
        gesture.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            popover.set_pointing_to(Some(&gdk::Rectangle::new(
                x.round() as i32,
                y.round() as i32,
                1,
                1,
            )));
            popover.popup();
        });
    }
    row.add_controller(gesture);

    // Middle-click → open in a new tab (Home, bookmarks, Recent, Devices, Trash…).
    let middle = gtk::GestureClick::new();
    middle.set_button(gdk::BUTTON_MIDDLE);
    {
        let sidebar = Rc::clone(&sidebar);
        let place = place.clone();
        middle.connect_pressed(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            if let Some(cb) = sidebar.on_open_tab.borrow().as_ref() {
                cb(place.clone());
            }
        });
    }
    row.add_controller(middle);
}

fn set_row_place(row: &gtk::ListBoxRow, place: Place) {
    // Store as a plain String — more reliable than boxing the Place enum via set_data.
    let encoded = match place {
        Place::Trash => "trash".to_string(),
        Place::Path(p) => format!("path:{}", p.to_string_lossy()),
        Place::Uri(u) => format!("uri:{u}"),
        Place::Recent => "recent".to_string(),
        Place::Bookmarks => "bookmarks".to_string(),
        Place::ConnectNetwork => "connect-network".to_string(),
        Place::SetupSync => "setup-sync".to_string(),
    };
    unsafe {
        row.set_data("gtk-files-place", encoded);
    }
}

fn row_place(row: &gtk::ListBoxRow) -> Option<Place> {
    let name = row.widget_name();
    if name == "header" {
        return None;
    }
    unsafe {
        if let Some(ptr) = row.data::<String>("gtk-files-place") {
            let encoded = ptr.as_ref();
            if encoded == "trash" {
                return Some(Place::Trash);
            }
            if encoded == "recent" {
                return Some(Place::Recent);
            }
            if encoded == "bookmarks" {
                return Some(Place::Bookmarks);
            }
            if encoded == "connect-network" {
                return Some(Place::ConnectNetwork);
            }
            if encoded == "setup-sync" {
                return Some(Place::SetupSync);
            }
            if let Some(rest) = encoded.strip_prefix("path:") {
                return Some(Place::Path(PathBuf::from(rest)));
            }
            if let Some(rest) = encoded.strip_prefix("uri:") {
                return Some(Place::Uri(rest.to_string()));
            }
        }
    }
    if name == "trash" {
        return Some(Place::Trash);
    }
    if name == "recent" {
        return Some(Place::Recent);
    }
    if name == "bookmarks" {
        return Some(Place::Bookmarks);
    }
    if name == "connect-network" {
        return Some(Place::ConnectNetwork);
    }
    if name == "setup-sync" {
        return Some(Place::SetupSync);
    }
    None
}
