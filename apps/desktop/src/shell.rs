mod power_settings;
mod progress_view;
mod remote_zip;
use crate::{
    expand_wildcard_urls, install_browser_hosts_into, next_numbered_filename, resolve_category_dir,
    tools::{
        list_browsers, native_host_executable, open_browser_extension_setup, update_ytdlp_managed,
    },
    updater::{self, friendly_updater_error},
    view_model::{
        self, classify_icon_kind, compute_nav_counts, demo_telemetry_batch, display_path,
        format_bytes, format_duration, format_eta, format_minute_of_day, format_speed_with_unit,
        format_transfer_percent, is_torrent_input, looks_like_direct_file_url, looks_like_http_url,
        matches_filter, pair_video_with_best_audio, parse_minute_of_day, parse_speed_limit_bps,
        parse_speed_limit_slider_mbps, post_action_from_index, post_action_label,
        should_clear_seeded_headers, url_origin, video_format_options, NavFilter,
    },
    win32, AppState, BrowserCardModel, CategoryNavModel, CompletionAlert, CompletionBannerWindow,
    ConnectionRowModel, DaemonOptions, DiagnosticCheckRowModel, DownloadCompleteWindow,
    DownloadConfirmWindow, DownloadProgressWindow, DropBasketWindow, FormatOptionModel,
    HostStatRowModel, InspectorModel, LogEntryModel, MainWindow, MiniModeWindow,
    MiniTransferRowModel, OpenPickerEvent, PaletteActionModel, PlaylistGroupModel,
    PlaylistItemModel, QueueItem, RssFeedRuleItem, SegmentTileModel, SiteGrabItemRow,
    SiteLoginItem, SpeedGraphModel, SubtitleItemModel, TagChipModel, Theme, ToolchainStatus,
    TorrentFileRowModel, TorrentPeerRowModel, TorrentPreviewFileModel, TransferRowModel, UiBridge,
    WatchFolderItem,
};
use i_slint_backend_winit::{
    winit::{event::WindowEvent, window::ResizeDirection},
    EventResult, WinitWindowAccessor,
};
use muda::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use progress_view::{connection_detail, populate_progress_window_with_unit};
pub use progress_view::{populate_complete_window, populate_progress_window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{
    ComponentHandle, FilterModel, Model, ModelRc, SharedString, Timer, TimerMode, VecModel,
};
use slipstream_media::probe::PLAYLIST_PAGE_SIZE;
use slipstream_protocol::{
    default_download_queues, AccentMode, AddHttpDownloadRequest, AddMediaDownloadRequest,
    AddTorrentRequest, AppSettings, AudioPreset, BrowserKind, ConfirmPendingDownloadRequest,
    CreateTorrentRequest, DownloadCategory, DownloadQueueSpec, LogEntry, MediaContainer,
    MediaFormatOption, MediaProbeResult, PendingDownloadPreview, PlaylistEntry, ProbeMediaRequest,
    ProxyMode, RefreshDownloadUrlRequest, RssFeedRule, ScheduleMode, SegmentState,
    SelectedPlaylistEntry, SiteAuthScheme, SiteGrabRequest, SiteLoginEntry, SpeedSample,
    TelemetryBatch, ThemeMode, ToolSource, TorrentFileEntry, TorrentPeerSummary,
    TorrentPreviewResult, TransferCompletionOptions, TransferKind, TransferSnapshot,
    TransferStatus, UpdateMode, UpdateProgress, UpdateProgressStage, WatchFolderRule,
};
use slipstream_torrent::{parse_magnet_uri, CancellationToken};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MAX_SPEED_SAMPLES: usize = 7_200;
const MAX_PENDING_PICKER_REQUESTS: usize = 16;
const SPARKLINE_SAMPLES: usize = 28;

const APP_ICON_PNG: &[u8] = include_bytes!("../icons/icon.png");
const CUSTOM_VPN_ADAPTER: &str = "Custom adapter";
const NETWORK_COOKIE_BROWSERS: [&str; 4] = ["chrome", "edge", "brave", "firefox"];

fn optional_text(raw: &str) -> Option<String> {
    let raw = raw.trim();
    (!raw.is_empty()).then(|| raw.to_owned())
}

fn format_upload_kib(rate_bps: Option<u64>) -> SharedString {
    rate_bps
        .map(|rate| (rate / 1024).max(1).to_string())
        .unwrap_or_default()
        .into()
}

fn parse_upload_kib(raw: &str) -> Result<Option<u64>, &'static str> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let rate = raw
        .parse::<u64>()
        .ok()
        .and_then(|kib| kib.checked_mul(1024))
        .filter(|&bps| bps <= u64::from(u32::MAX))
        .ok_or("Enter a whole upload limit in KiB/s, or leave it blank for unlimited.")?;
    Ok((rate != 0).then_some(rate))
}

#[derive(Clone, Copy)]
enum CreateTorrentPicker {
    SourceFile,
    SourceFolder,
    Output,
}

enum TorrentPowerAction {
    Recheck,
    MoveStorage,
    AddTrackers(Vec<String>),
    Reannounce,
    UploadLimit(Option<u64>),
}

pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = slipstream_native_host::token::portable_data_directory() {
        return dir;
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("SlipStream"))
        .unwrap_or_else(|| std::env::temp_dir().join("SlipStream"))
}

pub fn default_resource_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

#[derive(Default)]
struct SharedBridgeSlots {
    pending_telemetry: Mutex<PendingTelemetry>,
    telemetry_scheduled: AtomicBool,
    app: Mutex<Option<Arc<AppState>>>,
}

#[derive(Default)]
struct PendingTelemetry {
    batch: Option<TelemetryBatch>,
    speeds: VecDeque<SpeedSample>,
}

type UiTask = Box<dyn FnOnce() + Send>;
type UiScheduler = dyn Fn(UiTask) -> Result<(), String> + Send + Sync;

pub struct NativeUi {
    slots: Arc<SharedBridgeSlots>,
    schedule: Arc<UiScheduler>,
    quitting: AtomicBool,
}

impl NativeUi {
    fn new(slots: Arc<SharedBridgeSlots>) -> Self {
        Self {
            slots,
            schedule: Arc::new(|task| {
                slint::invoke_from_event_loop(task).map_err(|error| error.to_string())
            }),
            quitting: AtomicBool::new(false),
        }
    }

    fn dispatch(&self, task: impl FnOnce() + Send + 'static) -> Result<(), String> {
        (self.schedule)(Box::new(task))
    }

    fn dispatch_logged(&self, task: impl FnOnce() + Send + 'static) {
        if let Err(error) = self.dispatch(task) {
            tracing::debug!(%error, "could not dispatch UI update");
        }
    }
}

impl UiBridge for NativeUi {
    fn show_main_window(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { self.dispatch(|| with_controller(|ctrl| ctrl.show_main_window())) })
    }

    fn emit_telemetry(&self, batch: &TelemetryBatch) -> Result<(), String> {
        // Keep samples with increasing timestamps when the event loop coalesces snapshots.
        let mut pending = self.slots.pending_telemetry.lock().unwrap();
        push_speed_sample(&mut pending.speeds, speed_sample(batch));
        pending.batch = Some(batch.clone());
        if self.slots.telemetry_scheduled.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let slots = self.slots.clone();
        let queued = self.dispatch(move || {
            let pending = {
                let mut pending = slots.pending_telemetry.lock().unwrap();
                let snapshot = std::mem::take(&mut *pending);
                slots.telemetry_scheduled.store(false, Ordering::Release);
                snapshot
            };
            if let Some(latest) = pending.batch {
                with_controller(|ctrl| {
                    for sample in pending.speeds {
                        push_speed_sample(&mut ctrl.speed_history, sample);
                    }
                    ctrl.refresh_speed_graph();
                    ctrl.apply_telemetry(latest);
                });
            }
        });
        if queued.is_err() {
            self.slots
                .telemetry_scheduled
                .store(false, Ordering::Release);
        }
        queued
    }

    fn emit_open_picker(&self, event: &OpenPickerEvent) -> Result<(), String> {
        let event = event.clone();
        self.dispatch(move || with_controller(|ctrl| ctrl.open_add_dialog_with_seed(event)))
    }

    fn defer_picker_delivery(&self, generation: u64) -> Option<Result<(), String>> {
        let slots = self.slots.clone();
        Some(self.dispatch(move || {
            let app = slots.app.lock().unwrap().clone();
            if let Some(app) = app {
                app.deliver_picker(generation, |event| {
                    let mut accepted = false;
                    with_controller(|ctrl| {
                        if ctrl.pending_picker_requests.len() < MAX_PENDING_PICKER_REQUESTS {
                            ctrl.open_add_dialog_with_seed(event.clone());
                            accepted = true;
                        }
                    });
                    accepted
                });
            }
        }))
    }

    fn emit_grabber_changed(&self) {
        self.dispatch_logged(|| {
            with_controller(|ctrl| {
                if ctrl.main.get_grabber_open() {
                    ctrl.refresh_grabber_rows();
                } else if ctrl
                    .app
                    .as_ref()
                    .is_some_and(|app| !app.grabber_rows().is_empty())
                {
                    ctrl.show_main_window();
                    ctrl.open_site_grabber();
                }
            });
        });
    }

    fn prompt_cnl(
        &self,
        origin: Option<String>,
        count: usize,
    ) -> Pin<Box<dyn Future<Output = crate::cnl::Decision> + Send + '_>> {
        Box::pin(async move {
            let (reply, response) = tokio::sync::oneshot::channel();
            self.dispatch_logged(move || {
                if !reply.is_closed() {
                    with_controller(|ctrl| {
                        let owner = hwnd_of(ctrl.main.window());
                        let _ =
                            reply.send(crate::cnl::prompt_window(owner, origin.as_deref(), count));
                    });
                }
            });
            response.await.unwrap_or(crate::cnl::Decision::NotNow)
        })
    }

    fn emit_settings_changed(&self) {
        self.dispatch_logged(|| with_controller(|ctrl| ctrl.refresh_theme_from_settings()));
    }

    fn has_main_window(&self) -> bool {
        true
    }

    fn supports_dialogs(&self) -> bool {
        true
    }

    fn open_confirm_dialog(&self, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.dispatch(move || with_controller(|ctrl| ctrl.open_confirm_dialog(&id)))
    }

    fn close_confirm_dialog(&self, id: &str) {
        let id = id.to_owned();
        self.dispatch_logged(move || with_controller(|ctrl| ctrl.close_confirm_dialog(&id)));
    }

    fn open_progress_dialog(&self, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.dispatch(move || with_controller(|ctrl| ctrl.open_progress_dialog(&id)))
    }

    fn open_automatic_progress_dialog(&self, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.dispatch(move || {
            with_controller(|ctrl| {
                ctrl.open_transfer_dialog(&id, TransferDialog::AutomaticProgress)
            })
        })
    }

    fn close_progress_dialog(&self, id: &str) {
        let id = id.to_owned();
        self.dispatch_logged(move || with_controller(|ctrl| ctrl.close_progress_dialog(&id)));
    }

    fn open_complete_dialog(&self, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.dispatch(move || with_controller(|ctrl| ctrl.open_complete_dialog(&id)))
    }

    fn trigger_ready_check(&self, generation: u64) -> Result<(), String> {
        let app = self.slots.app.lock().unwrap().clone();
        if let Some(app) = app {
            return self.dispatch(move || {
                with_controller(|_| {
                    if let Err(error) = app.window_ready(generation) {
                        tracing::debug!(%error, "could not deliver queued download dialogs");
                    }
                });
            });
        }
        Err("The download dialog is still starting.".into())
    }

    fn trigger_exit_countdown(&self, _queue_id: &str) {
        self.dispatch_logged(|| with_controller(|ctrl| ctrl.start_exit_countdown()));
    }

    fn request_quit(&self) {
        self.quitting.store(true, Ordering::Release);
        self.dispatch_logged(|| {
            if let Err(error) = slint::quit_event_loop() {
                tracing::debug!(%error, "could not quit the UI event loop");
            }
        });
    }
}

struct ConfirmWindowState {
    window: DownloadConfirmWindow,
    cascade: i32,
    selected_category_id: String,
    overwrite_existing: bool,
    submitting: bool,
}

struct ProgressWindowState {
    window: DownloadProgressWindow,
    cascade: i32,
    models: ProgressModels,
    snapshot: TransferSnapshot,
    speed_edit_revision: u64,
    speed_dirty: bool,
}

#[derive(Default)]
pub struct ProgressModels {
    segments_model: Rc<VecModel<f32>>,
    connections_model: Rc<VecModel<ConnectionRowModel>>,
    peers_model: Rc<VecModel<TorrentPeerRowModel>>,
}

impl ProgressModels {
    pub fn attach(&self, window: &DownloadProgressWindow) {
        window.set_segments(self.segments_model.clone().into());
        window.set_connections(self.connections_model.clone().into());
        window.set_peers(self.peers_model.clone().into());
    }

    pub fn update_peers(&self, window: &DownloadProgressWindow, summary: &TorrentPeerSummary) {
        self.update_peers_with_unit(window, summary, false);
    }

    pub fn update_peers_with_unit(
        &self,
        window: &DownloadProgressWindow,
        summary: &TorrentPeerSummary,
        speed_unit_bits: bool,
    ) {
        sync_vec_model_by(
            &self.peers_model,
            peer_rows(summary, speed_unit_bits),
            PartialEq::eq,
        );
        window.set_peers_summary_text(peer_summary_text(summary).into());
    }
}

#[derive(Default)]
pub struct DesktopModels {
    playlist_groups_model: Rc<VecModel<PlaylistGroupModel>>,
    transfer_rows_model: Rc<VecModel<TransferRowModel>>,
    categories_model: Rc<VecModel<CategoryNavModel>>,
    tags_model: Rc<VecModel<TagChipModel>>,
    category_options_model: Rc<VecModel<SharedString>>,
    queues_model: Rc<VecModel<QueueItem>>,
    queue_options_model: Rc<VecModel<SharedString>>,
    log_entries_model: Rc<VecModel<LogEntryModel>>,
    inspector_segments_model: Rc<VecModel<SegmentTileModel>>,
    inspector_files_model: Rc<VecModel<TorrentFileRowModel>>,
    inspector_peers_model: Rc<VecModel<TorrentPeerRowModel>>,
    row_segment_models: HashMap<String, Rc<VecModel<f32>>>,
    playlist_item_models: HashMap<String, Rc<VecModel<TransferRowModel>>>,
}

impl DesktopModels {
    pub fn attach(&self, main: &MainWindow) {
        main.set_playlist_groups(self.playlist_groups_model.clone().into());
        let rows = self.transfer_rows_model.clone();
        main.set_transfer_rows(rows.clone().into());
        main.set_active_rows(ModelRc::new(FilterModel::new(rows.clone(), |row| {
            !row.in_playlist && !row.is_completed
        })));
        main.set_completed_rows(ModelRc::new(FilterModel::new(rows, |row| {
            !row.in_playlist && row.is_completed
        })));
        main.set_categories(self.categories_model.clone().into());
        main.set_tags(self.tags_model.clone().into());
        main.set_category_options(self.category_options_model.clone().into());
        main.set_queue_items(self.queues_model.clone().into());
        main.set_queue_options(self.queue_options_model.clone().into());
        main.set_log_entries(self.log_entries_model.clone().into());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TransferDialog {
    Progress,
    AutomaticProgress,
    Complete,
}

impl TransferDialog {
    fn skip_completed(
        self,
        fresh: TransferStatus,
        cached: Option<TransferStatus>,
        auto_close: bool,
    ) -> bool {
        let done = |status| matches!(status, TransferStatus::Completed | TransferStatus::Seeding);
        self == Self::AutomaticProgress && auto_close && (done(fresh) || cached.is_some_and(done))
    }
}

struct CompleteWindowState {
    window: DownloadCompleteWindow,
    cascade: i32,
    snapshot: TransferSnapshot,
}

#[derive(Default)]
struct AddDialogRuntime {
    generation: u64,
    source: String,
    probe: Option<MediaProbeResult>,
    video_in_playlist_urls: Option<(String, String)>,
    media_probe_cancel: Option<CancellationToken>,
    seeded_headers: HashMap<String, String>,
    seeded_origin: Option<String>,
    selected_format_id: Option<String>,
    checked_playlist: BTreeMap<u32, SelectedPlaylistEntry>,
    whole_playlist: bool,
    playlist_page_start: u32,
    playlist_page_probe: Option<Arc<MediaProbeResult>>,
    playlist_page_cancel: Option<CancellationToken>,
    checked_subtitles: HashSet<String>,
    torrent_preview: Option<TorrentPreviewResult>,
    torrent_preview_token: Option<String>,
    torrent_preview_cancel: Option<CancellationToken>,
    checked_preview_files: HashSet<usize>,
    preview_disk_free: Option<u64>,
}

impl AddDialogRuntime {
    fn page_start(&self) -> u32 {
        self.playlist_page_start.max(1)
    }

    fn playlist_page_items(&self) -> impl Iterator<Item = &PlaylistEntry> {
        let first = self.page_start();
        let end = first.saturating_add(PLAYLIST_PAGE_SIZE);
        self.playlist_page_probe
            .as_deref()
            .or(self.probe.as_ref())
            .into_iter()
            .flat_map(|probe| &probe.playlist_items)
            .filter(move |item| (first..end).contains(&item.index))
    }
}

fn select_playlist_entry(item: &PlaylistEntry) -> SelectedPlaylistEntry {
    SelectedPlaylistEntry {
        index: item.index,
        title: item.title.clone(),
        url: item.url.clone(),
    }
}

enum PickerRequest {
    Source(OpenPickerEvent),
    BatchText(String),
}

#[derive(Default)]
pub struct TransferSelection {
    selected_id: Option<String>,
    selected_ids: HashSet<String>,
    selection_anchor: Option<String>,
    visible_ids: Vec<String>,
    initialized: bool,
}

impl TransferSelection {
    pub fn select_only(&mut self, id: &str) {
        self.selected_ids.clear();
        self.selected_ids.insert(id.to_owned());
        self.selected_id = Some(id.to_owned());
        self.selection_anchor = self.selected_id.clone();
        self.initialized = true;
    }

    pub fn select_all(&mut self) {
        self.selected_ids = self.visible_ids.iter().cloned().collect();
        self.update_primary();
        self.selection_anchor.clone_from(&self.selected_id);
        self.initialized = true;
    }

    fn clear(&mut self) {
        self.selected_ids.clear();
        self.selected_id = None;
        self.selection_anchor = None;
        self.initialized = true;
    }

    fn update_primary(&mut self) {
        if self
            .selected_id
            .as_ref()
            .is_none_or(|id| !self.selected_ids.contains(id))
        {
            self.selected_id = self
                .visible_ids
                .iter()
                .find(|id| self.selected_ids.contains(*id))
                .cloned();
        }
    }

    fn update_visible(&mut self, visible: Vec<String>) {
        let ids: HashSet<_> = visible.iter().collect();
        self.selected_ids.retain(|id| ids.contains(id));
        if self
            .selection_anchor
            .as_ref()
            .is_some_and(|id| !ids.contains(id))
        {
            self.selection_anchor = None;
        }
        self.visible_ids = visible;
        if !self.initialized {
            if let Some(first) = self.visible_ids.first().cloned() {
                self.select_only(&first);
            }
        }
        self.update_primary();
    }

    fn click(&mut self, id: &str, ctrl: bool, shift: bool) {
        if shift {
            let positions = self.selection_anchor.as_ref().and_then(|anchor| {
                let start = self
                    .visible_ids
                    .iter()
                    .position(|visible| visible == anchor)?;
                let end = self.visible_ids.iter().position(|visible| visible == id)?;
                Some((start.min(end), start.max(end)))
            });
            if let Some((start, end)) = positions {
                if !ctrl {
                    self.selected_ids.clear();
                }
                self.selected_ids
                    .extend(self.visible_ids[start..=end].iter().cloned());
                self.selected_id = Some(id.to_owned());
                return;
            }
        }
        if ctrl {
            self.selection_anchor = Some(id.to_owned());
            if self.selected_ids.remove(id) {
                self.update_primary();
            } else {
                self.selected_ids.insert(id.to_owned());
                self.selected_id = Some(id.to_owned());
            }
        } else {
            self.select_only(id);
        }
    }

    fn ordered_ids(&self) -> Vec<String> {
        self.visible_ids
            .iter()
            .filter(|id| self.selected_ids.contains(*id))
            .cloned()
            .collect()
    }
}

struct ControllerState {
    main: MainWindow,
    runtime: tokio::runtime::Handle,
    app: Option<Arc<AppState>>,
    demo_mode: bool,
    is_light: bool,
    is_mono: bool,
    is_maximized: bool,
    speed_unit_bits: bool,
    confirm_cascade_counter: i32,
    progress_cascade_counter: i32,
    complete_cascade_counter: i32,
    position_save_timers: HashMap<&'static str, Timer>,
    last_batch: Option<TelemetryBatch>,
    speed_history: VecDeque<SpeedSample>,
    expanded_playlists: HashSet<String>,
    selection: TransferSelection,
    categories: Vec<DownloadCategory>,
    queues: Vec<DownloadQueueSpec>,
    draft_queues: Vec<DownloadQueueSpec>,
    draft_watch_folders: Vec<WatchFolderRule>,
    zip_preview_revision: u64,
    zip_preview: Option<Arc<slipstream_engine::RemoteZipPreview>>,
    zip_extract_cancel: Option<slipstream_engine::remotezip::CancellationToken>,
    settings_session_id: u64,
    create_torrent_session_id: u64,
    settings_initial_alt_speed: bool,
    rss_feeds_model: Rc<VecModel<RssFeedRuleItem>>,
    site_logins_model: Rc<VecModel<SiteLoginItem>>,
    grabber_items_model: Rc<VecModel<SiteGrabItemRow>>,
    grabber_scanned: Vec<slipstream_protocol::SiteGrabItem>,
    grabber_visible: HashMap<String, slipstream_protocol::SiteGrabItem>,
    grabber_session_id: u64,
    grabber_scan: Option<tokio::task::JoinHandle<()>>,
    pending_bulk_remove: Vec<String>,
    drop_basket: Option<DropBasketWindow>,
    mini_mode: Option<MiniModeWindow>,
    mini_mode_items_model: Rc<VecModel<MiniTransferRowModel>>,
    exit_countdown_timer: Timer,
    exit_countdown_remaining: i32,
    torrent_file_priorities: HashMap<String, HashMap<usize, slipstream_torrent::FilePriority>>,
    torrent_file_filter: String,
    completion_banner: Option<CompletionBannerWindow>,
    completion_timer: Timer,
    settings_task: Option<tokio::task::JoinHandle<()>>,
    preference_revision: u64,
    saved_preference_revision: u64,
    logs: Vec<LogEntry>,
    models: DesktopModels,
    last_disk_check: Option<Instant>,
    disk_space: Option<(u64, u64)>,
    torrent_files: HashMap<String, Vec<TorrentFileEntry>>,
    torrent_file_selections: HashMap<String, HashSet<usize>>,
    torrent_padding_files: HashMap<String, HashSet<usize>>,
    torrent_files_pending: HashMap<String, Instant>,
    torrent_file_apply_pending: HashSet<String>,
    torrent_peers: HashMap<String, TorrentPeerSummary>,
    torrent_peers_pending: HashSet<String>,
    torrent_actions_pending: HashSet<String>,
    pending_transfer_dialogs: HashSet<(String, TransferDialog)>,
    torrent_preview_files_model: Rc<VecModel<TorrentPreviewFileModel>>,
    toast_timer: Timer,
    confirm_windows: HashMap<String, ConfirmWindowState>,
    progress_windows: HashMap<String, ProgressWindowState>,
    complete_windows: HashMap<String, CompleteWindowState>,
    add_state: AddDialogRuntime,
    pending_picker_requests: VecDeque<PickerRequest>,
    refresh_target_id: Option<String>,
    verify_target_id: Option<String>,
    last_clipboard_seq: u32,
    clipboard_in_flight: Arc<AtomicBool>,
    theme_poll_counter: u8,
    _tray_icon: Option<TrayIcon>,
    tray_menu_ids: TrayMenuIds,
}

#[derive(Default)]
struct TrayMenuIds {
    show: Option<muda::MenuId>,
    add: Option<muda::MenuId>,
    pause_all: Option<muda::MenuId>,
    resume_all: Option<muda::MenuId>,
    drop_basket: Option<CheckMenuItem>,
    quit: Option<muda::MenuId>,
}

thread_local! {
    static CONTROLLER: RefCell<Option<Rc<RefCell<ControllerState>>>> = const { RefCell::new(None) };
}

fn with_controller<F: FnOnce(&mut ControllerState)>(f: F) {
    CONTROLLER.with(|cell| {
        if let Some(rc) = cell.borrow().as_ref() {
            let mut guard = rc.borrow_mut();
            f(&mut guard);
        }
    });
}

fn hwnd_of(window: &slint::Window) -> isize {
    let mut result = 0_isize;
    window.with_winit_window(|w| {
        if let Ok(handle) = w.window_handle() {
            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                result = win32_handle.hwnd.get();
            }
        }
    });
    result
}

fn apply_native_window_chrome(window: &slint::Window) {
    window.with_winit_window(|w| {
        if let Ok(handle) = w.window_handle() {
            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                win32::round_corners(win32_handle.hwnd.get());
            }
        }
    });
}

fn foreground_dialog_at(window: &slint::Window, saved: Option<(i32, i32)>, cascade: i32) {
    apply_native_window_chrome(window);
    let hwnd = hwnd_of(window);
    win32::position_window_at(hwnd, saved, cascade);
    if win32::bring_dialog_to_front(hwnd) {
        slint::Timer::single_shot(Duration::from_millis(750), move || {
            win32::release_dialog_topmost(hwnd);
        });
    }
    window.with_winit_window(|window| window.focus_window());
}

fn activate_existing_dialog(window: &slint::Window) {
    apply_native_window_chrome(window);
    window.with_winit_window(|window| {
        window.set_minimized(false);
        window.focus_window();
    });
    let hwnd = hwnd_of(window);
    if win32::bring_dialog_to_front(hwnd) {
        slint::Timer::single_shot(Duration::from_millis(750), move || {
            win32::release_dialog_topmost(hwnd);
        });
    }
}

fn drag_slint_window(window: &slint::Window) {
    window.with_winit_window(|w| {
        let _ = w.drag_window();
    });
}

fn toggle_maximize_slint_window(window: &slint::Window, currently_max: bool) -> bool {
    let mut next_max = currently_max;
    window.with_winit_window(|w| {
        next_max = !w.is_maximized();
        w.set_maximized(next_max);
    });
    next_max
}

fn resolve_theme_flags(settings: &AppSettings) -> (bool, bool) {
    let light = match settings.theme {
        ThemeMode::Light => true,
        ThemeMode::Dark => false,
        ThemeMode::System => win32::is_system_light_theme(),
    };
    let mono = settings.accent == AccentMode::Mono;
    (light, mono)
}

pub fn configure_ui_fonts(theme: &Theme<'_>) {
    use std::{ptr, sync::OnceLock};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumFontFamiliesExW, GetDC, ReleaseDC, LOGFONTW, TEXTMETRICW,
    };
    fn installed(family: &str) -> bool {
        unsafe extern "system" fn found(
            _: *const LOGFONTW,
            _: *const TEXTMETRICW,
            _: u32,
            data: isize,
        ) -> i32 {
            // The caller passes a live bool for this synchronous enumeration.
            unsafe {
                *(data as *mut bool) = true;
            }
            0
        }
        let mut available = false;
        // An all-zero LOGFONTW with DEFAULT_CHARSET asks GDI to match the face.
        let mut query: LOGFONTW = unsafe { std::mem::zeroed() };
        query.lfCharSet = 1;
        for (slot, unit) in query.lfFaceName.iter_mut().zip(family.encode_utf16()) {
            *slot = unit;
        }
        unsafe {
            let dc = GetDC(ptr::null_mut());
            if !dc.is_null() {
                EnumFontFamiliesExW(
                    dc,
                    &query,
                    Some(found),
                    (&mut available as *mut bool) as isize,
                    0,
                );
                ReleaseDC(ptr::null_mut(), dc);
            }
        }
        available
    }
    static FONTS: OnceLock<(&str, &str, &str)> = OnceLock::new();
    let &(sans, display, mono) = FONTS.get_or_init(|| {
        let preferred = |family, fallback| if installed(family) { family } else { fallback };
        (
            preferred("Segoe UI Variable Text", "Segoe UI"),
            preferred("Segoe UI Variable Display", "Segoe UI"),
            preferred("Cascadia Mono", "Consolas"),
        )
    });
    theme.set_font_sans(sans.into());
    theme.set_font_display(display.into());
    theme.set_font_mono(mono.into());
}

macro_rules! set_win_theme {
    ($win:expr, $light:expr, $mono:expr) => {{
        let global = $win.global::<Theme<'_>>();
        configure_ui_fonts(&global);
        global.set_is_light($light);
        global.set_is_mono($mono);
    }};
}

fn format_option_detail(f: &MediaFormatOption) -> String {
    let parts: Vec<String> = [
        Some(f.container.to_ascii_uppercase()),
        f.filesize_bytes.map(format_bytes),
        f.bitrate_kbps.map(|b| format!("{b:.0} kbps")),
    ]
    .into_iter()
    .flatten()
    .collect();
    parts.join(" • ")
}

fn build_tray_icon() -> Option<(TrayIcon, TrayMenuIds)> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    let icon = tray_icon::Icon::from_rgba(img.into_raw(), w, h).ok()?;

    let show_item = MenuItem::new("Show SlipStream", true, None);
    let add_item = MenuItem::new("Add Download...", true, None);
    let pause_item = MenuItem::new("Pause All", true, None);
    let resume_item = MenuItem::new("Resume All", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let basket_item = CheckMenuItem::new("Drop Basket", true, false, None);

    let ids = TrayMenuIds {
        show: Some(show_item.id().clone()),
        add: Some(add_item.id().clone()),
        pause_all: Some(pause_item.id().clone()),
        resume_all: Some(resume_item.id().clone()),
        quit: Some(quit_item.id().clone()),
        drop_basket: Some(basket_item.clone()),
    };

    let menu = Menu::new();
    let _ = menu.append(&show_item);
    let _ = menu.append(&add_item);
    let _ = menu.append(&basket_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&pause_item);
    let _ = menu.append(&resume_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit_item);

    let tray = TrayIconBuilder::new()
        .with_tooltip("SlipStream")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_icon(icon)
        .build()
        .ok()?;
    Some((tray, ids))
}

fn sync_vec_model_by<T: Clone + 'static, F: Fn(&T, &T) -> bool>(
    model: &VecModel<T>,
    next: Vec<T>,
    same: F,
) {
    while model.row_count() > next.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, item) in next.into_iter().enumerate() {
        match model.row_data(index) {
            Some(current) if !same(&current, &item) => model.set_row_data(index, item),
            Some(_) => {}
            None => model.push(item),
        }
    }
}

fn reconcile_vec_model_by_key<T: Clone + 'static>(
    model: &VecModel<T>,
    next: Vec<T>,
    key: impl Fn(&T) -> &str,
    same: impl Fn(&T, &T) -> bool,
) {
    let next_keys: HashSet<_> = next.iter().map(&key).collect();
    for index in (0..model.row_count()).rev() {
        if model
            .row_data(index)
            .is_some_and(|row| !next_keys.contains(key(&row)))
        {
            model.remove(index);
        }
    }

    for (index, item) in next.into_iter().enumerate() {
        if let Some(current) = model.row_data(index) {
            if key(&current) == key(&item) {
                if !same(&current, &item) {
                    model.set_row_data(index, item);
                }
                continue;
            }
            if let Some(from) = (index + 1..model.row_count()).find(|&from| {
                model
                    .row_data(from)
                    .is_some_and(|row| key(&row) == key(&item))
            }) {
                let current = model.remove(from);
                model.insert(index, if same(&current, &item) { current } else { item });
                continue;
            }
        }
        model.insert(index, item);
    }
}

fn sync_row_segments(
    models: &mut HashMap<String, Rc<VecModel<f32>>>,
    transfer: &TransferSnapshot,
) -> ModelRc<f32> {
    let model = models.entry(transfer.id.clone()).or_default();
    sync_vec_model_by(model, transfer.ui_segments.to_vec(), PartialEq::eq);
    model.clone().into()
}

fn same_transfer_row(a: &TransferRowModel, b: &TransferRowModel) -> bool {
    a.id == b.id
        && a.filename == b.filename
        && a.selected == b.selected
        && a.category_name == b.category_name
        && a.tags_summary == b.tags_summary
        && a.size_text == b.size_text
        && a.speed_text == b.speed_text
        && a.eta_text == b.eta_text
        && a.added_text == b.added_text
        && a.in_playlist == b.in_playlist
        && a.kind == b.kind
        && a.status == b.status
        && a.is_active == b.is_active
        && a.is_paused == b.is_paused
        && a.is_completed == b.is_completed
        && a.is_torrent == b.is_torrent
        && a.is_error == b.is_error
        && a.percent == b.percent
        && a.progress_label == b.progress_label
        && a.meta_line == b.meta_line
        && a.source_domain == b.source_domain
        && a.protocol_label == b.protocol_label
        && a.tag_text == b.tag_text
        && a.sha_verified == b.sha_verified
        && a.error_text == b.error_text
        && a.segment_tone == b.segment_tone
        && a.icon_kind == b.icon_kind
        && a.can_pause_resume == b.can_pause_resume
        && a.playlist_index_text == b.playlist_index_text
        && a.format_summary == b.format_summary
        && a.file_missing == b.file_missing
        && a.row_number_text == b.row_number_text
        && a.seeds_text == b.seeds_text
}

fn peer_rows(summary: &TorrentPeerSummary, speed_unit_bits: bool) -> Vec<TorrentPeerRowModel> {
    summary
        .peers
        .iter()
        .map(|peer| TorrentPeerRowModel {
            address: peer.address.clone().into(),
            state_label: peer.state.clone().into(),
            state_tone: match peer.state.as_str() {
                "Live" | "live" => 2,
                "Connecting" | "connecting" => 3,
                _ => 0,
            },
            downloaded_text: format_bytes(peer.downloaded_bytes).into(),
            speed_text: format_speed_with_unit(peer.download_speed_bps, speed_unit_bits).into(),
            pieces_text: peer.pieces_downloaded.to_string().into(),
            direction_text: if peer.incoming { "In" } else { "Out" }.into(),
        })
        .collect()
}

fn peer_summary_text(summary: &TorrentPeerSummary) -> String {
    format!(
        "Live: {} • Connecting: {} • Queued: {} • Seen: {}",
        summary.live, summary.connecting, summary.queued, summary.seen
    )
}

fn wildcard_batch(source: &str) -> Option<Vec<String>> {
    let source = source.trim();
    if !view_model::looks_like_wildcard_url(source) {
        return None;
    }
    let normalized = view_model::normalize_wildcard_pattern(source);
    // The engine accepts [first-last]. An IPv6 host leaves the input unchanged.
    expand_wildcard_urls(&normalized)
        .ok()
        .filter(|urls| urls.len() > 1 || urls.first().is_some_and(|url| url != &normalized))
}

fn should_auto_probe(source: &str) -> bool {
    !is_torrent_input(source)
        && looks_like_http_url(source)
        && !looks_like_direct_file_url(source)
        && wildcard_batch(source).is_none()
}

fn can_load_full_playlist(source: &str) -> bool {
    let Ok(url) = slipstream_protocol::validate_http_url(source.trim()) else {
        return false;
    };
    url.host_str().is_some_and(|host| {
        let host = host.trim_end_matches('.');
        host == "youtube.com"
            || host.ends_with(".youtube.com")
            || matches!(host, "youtu.be" | "www.youtu.be")
    }) && url
        .query_pairs()
        .any(|(key, value)| key == "list" && !value.is_empty())
        && !crate::daemon::is_pure_playlist_url(&url)
}

fn playlist_max_height(index: i32) -> Option<u32> {
    usize::try_from(index)
        .ok()
        .and_then(|index| {
            [
                None,
                Some(2160),
                Some(1440),
                Some(1080),
                Some(720),
                Some(480),
                Some(360),
            ]
            .get(index)
        })
        .copied()
        .flatten()
}

fn should_auto_preview(source: &str) -> bool {
    let source = source.trim();
    if source.to_ascii_lowercase().starts_with("magnet:") {
        parse_magnet_uri(source).is_ok()
    } else {
        is_torrent_input(source)
    }
}

fn rejected_padding_file(error: &str) -> Option<usize> {
    error
        .strip_prefix("invalid torrent state: padding file ")?
        .strip_suffix(" is not selectable")?
        .parse()
        .ok()
}

fn can_stop(transfer: &TransferSnapshot) -> bool {
    matches!(
        transfer.status,
        TransferStatus::Active
            | TransferStatus::Queued
            | TransferStatus::Probing
            | TransferStatus::Remuxing
            | TransferStatus::Seeding
    )
}

fn restores_main_window(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
    )
}

fn transfer_category(transfer: &TransferSnapshot) -> &str {
    transfer.category_id.as_deref().unwrap_or("general")
}

fn clean_format_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed {
        "Mp3_320" => return Some("MP3 320k".into()),
        "M4aAac" => return Some("M4A AAC".into()),
        "Opus" => return Some("OPUS".into()),
        "Flac" => return Some("FLAC".into()),
        "Wav" => return Some("WAV".into()),
        "Original" => return Some("Original".into()),
        _ => {}
    }
    // Suppress raw yt-dlp numeric/composite format IDs such as "0", "18", "137+251", "248-1".
    let has_digit = trimmed.bytes().any(|b| b.is_ascii_digit());
    let only_raw_id_chars = trimmed
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'_'));
    if has_digit && only_raw_id_chars {
        return None;
    }
    Some(trimmed.to_owned())
}

fn display_format_pill(t: &TransferSnapshot) -> Option<String> {
    t.format_tags.iter().find_map(|tag| clean_format_tag(tag))
}

fn media_extension_pill(filename: &str) -> Option<String> {
    let ext = Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())?
        .trim()
        .to_ascii_uppercase();
    matches!(
        ext.as_str(),
        "MP4"
            | "MKV"
            | "WEBM"
            | "MP3"
            | "M4A"
            | "OPUS"
            | "FLAC"
            | "WAV"
            | "SRT"
            | "VTT"
            | "JPG"
            | "JPEG"
            | "PNG"
            | "WEBP"
    )
    .then_some(ext)
}

fn transfer_to_row(
    t: &TransferSnapshot,
    compact: bool,
    row_number: usize,
    file_missing: bool,
    speed_unit_bits: bool,
    segments: &mut HashMap<String, Rc<VecModel<f32>>>,
) -> TransferRowModel {
    let (percent, progress_label) = format_transfer_percent(t);
    let is_paused = t.status == TransferStatus::Paused;
    let is_completed = t.status == TransferStatus::Completed;
    let is_torrent = t.kind == TransferKind::Torrent;
    let is_active = matches!(
        t.status,
        TransferStatus::Active
            | TransferStatus::Probing
            | TransferStatus::Remuxing
            | TransferStatus::Seeding
    );
    let is_error = t.status == TransferStatus::Failed || t.error_message.is_some();
    let format_pill = display_format_pill(t);
    let tag_text = format_pill.clone().unwrap_or_else(|| match t.kind {
        TransferKind::Torrent => format!("{} peers", t.active_peers),
        TransferKind::Media => media_extension_pill(&t.filename).unwrap_or_else(|| "MEDIA".into()),
        TransferKind::Http => format!("{} conn", t.active_connections.max(1)),
    });

    let progress_bytes = match t.total_bytes {
        Some(total) => format!(
            "{} / {}",
            format_bytes(t.downloaded_bytes),
            format_bytes(total)
        ),
        None => format_bytes(t.downloaded_bytes),
    };
    let mut parts = vec![progress_bytes];
    if t.download_speed_bps > 0 {
        parts.push(format_speed_with_unit(
            t.download_speed_bps,
            speed_unit_bits,
        ));
    }
    if let Some(eta) = t.eta_seconds {
        parts.push(format!("{} left", format_eta(Some(eta))));
    } else if is_paused {
        parts.push("Paused".into());
    } else if t.status == TransferStatus::Queued {
        parts.push("Queued".into());
    } else if t.status == TransferStatus::Probing {
        parts.push(
            if is_torrent {
                if t.total_bytes.is_some() {
                    "Initializing..."
                } else {
                    "Finding peers..."
                }
            } else {
                "Probing..."
            }
            .into(),
        );
    } else if t.status == TransferStatus::Remuxing {
        parts.push("Remuxing...".into());
    }
    if compact {
        parts.truncate(2);
    }
    if is_torrent {
        parts.push(format!("{} peers", t.active_peers));
        parts.push(format!(
            "↑ {}",
            format_speed_with_unit(t.upload_speed_bps, speed_unit_bits)
        ));
    }

    let segment_tone = if is_paused {
        2
    } else if is_torrent {
        1
    } else {
        0
    };

    TransferRowModel {
        id: t.id.clone().into(),
        filename: t.filename.clone().into(),
        selected: false,
        category_name: transfer_category(t).into(),
        tags_summary: t.tags.join(", ").into(),
        size_text: format_bytes(t.total_bytes.unwrap_or(t.downloaded_bytes)).into(),
        speed_text: format_speed_with_unit(t.download_speed_bps, speed_unit_bits).into(),
        eta_text: format_eta(t.eta_seconds).into(),
        added_text: t
            .created_at
            .with_timezone(&chrono::Local)
            .format("%b %d")
            .to_string()
            .into(),
        in_playlist: t.playlist_id.is_some(),
        kind: match t.kind {
            TransferKind::Http => "http",
            TransferKind::Media => "media",
            TransferKind::Torrent => "torrent",
        }
        .into(),
        status: format!("{:?}", t.status).to_ascii_lowercase().into(),
        is_active,
        is_paused,
        is_completed,
        is_torrent,
        is_error,
        percent,
        progress_label: progress_label.into(),
        meta_line: parts.join(" • ").into(),
        source_domain: t.source_domain.clone().into(),
        protocol_label: t.protocol_label.clone().into(),
        tag_text: tag_text.into(),
        sha_verified: match t.sha256_verified {
            Some(true) => 1,
            Some(false) => 2,
            None => 0,
        },
        error_text: view_model::display_message(t.error_message.as_deref().unwrap_or_default())
            .into(),
        segments: sync_row_segments(segments, t),
        segment_tone,
        icon_kind: classify_icon_kind(&t.filename, t.kind),
        can_pause_resume: !is_completed && t.status != TransferStatus::Canceled,
        playlist_index_text: t
            .playlist_index
            .map(|i| i.to_string())
            .unwrap_or_default()
            .into(),
        format_summary: format_pill.unwrap_or_default().into(),
        file_missing,
        row_number_text: row_number.to_string().into(),
        seeds_text: if is_torrent {
            t.seed_count
                .map(|count| count.to_string())
                .unwrap_or_else(|| "—".into())
                .into()
        } else {
            "—".into()
        },
    }
}

impl DesktopModels {
    pub fn update_inspector(
        &self,
        main: &MainWindow,
        selected: Option<&TransferSnapshot>,
        peers: Option<&TorrentPeerSummary>,
    ) {
        self.update_inspector_with_unit(main, selected, peers, false);
    }

    pub(crate) fn update_inspector_with_unit(
        &self,
        main: &MainWindow,
        selected: Option<&TransferSnapshot>,
        peers: Option<&TorrentPeerSummary>,
        speed_unit_bits: bool,
    ) {
        let previous = main.get_inspector();
        let inspector = self.build_inspector(selected, peers, speed_unit_bits);
        if previous.id != inspector.id {
            main.set_context_menu_open(false);
        }
        if !inspector.is_torrent && main.get_inspector_tab() == 2 {
            main.set_inspector_tab(0);
        }
        if previous != inspector {
            main.set_inspector(inspector);
        }
    }

    fn build_inspector(
        &self,
        selected: Option<&TransferSnapshot>,
        peers: Option<&TorrentPeerSummary>,
        speed_unit_bits: bool,
    ) -> InspectorModel {
        let inspector = InspectorModel {
            segments: self.inspector_segments_model.clone().into(),
            torrent_files: self.inspector_files_model.clone().into(),
            peers: self.inspector_peers_model.clone().into(),
            ..InspectorModel::default()
        };
        let Some(t) = selected else {
            sync_vec_model_by(&self.inspector_segments_model, Vec::new(), PartialEq::eq);
            return inspector;
        };

        let (status_label, status_tone) = match t.status {
            TransferStatus::Active => ("Active", 1),
            TransferStatus::Probing => (
                if t.kind == TransferKind::Torrent {
                    if t.total_bytes.is_some() {
                        "Initializing"
                    } else {
                        "Finding peers"
                    }
                } else {
                    "Probing"
                },
                1,
            ),
            TransferStatus::Remuxing => ("Remuxing", 1),
            TransferStatus::Seeding => ("Seeding", 2),
            TransferStatus::Completed => ("Completed", 2),
            TransferStatus::Paused => ("Paused", 0),
            TransferStatus::Queued => ("Queued", 0),
            TransferStatus::Failed => ("Failed", 3),
            TransferStatus::Canceled => ("Canceled", 0),
        };

        let seg_models: Vec<SegmentTileModel> = t
            .segments
            .iter()
            .take(16)
            .map(|s| {
                let (code, lbl) = match s.state {
                    SegmentState::Active => (0, "Active"),
                    SegmentState::Completed => (1, "Done"),
                    SegmentState::Paused => (2, "Paused"),
                    SegmentState::Split => (3, "Split"),
                    SegmentState::Error => (4, "Error"),
                    SegmentState::Pending => (5, "Pending"),
                };
                SegmentTileModel {
                    index_text: format!("{:02}", s.index).into(),
                    bytes_text: format_bytes(s.downloaded_bytes).into(),
                    state_code: code,
                    state_label: lbl.into(),
                }
            })
            .collect();

        let size_text = match t.total_bytes {
            Some(total) => format!(
                "{} / {}",
                format_bytes(t.downloaded_bytes),
                format_bytes(total)
            ),
            None => format_bytes(t.downloaded_bytes),
        };
        let (sha_text, sha_tone) = match t.sha256_verified {
            Some(true) => ("SHA-256 Verified".to_owned(), 2),
            Some(false) => ("SHA-256 Verification Failed".to_owned(), 3),
            None => (String::new(), 0),
        };
        let is_completed = t.status == TransferStatus::Completed;

        sync_vec_model_by(&self.inspector_segments_model, seg_models, PartialEq::eq);

        let is_torrent = t.kind == TransferKind::Torrent;
        let ratio = if let Some(p) = peers {
            p.ratio
        } else if t.downloaded_bytes == 0 {
            0.0
        } else {
            t.uploaded_bytes as f64 / t.downloaded_bytes as f64
        };
        InspectorModel {
            has_selection: true,
            id: t.id.clone().into(),
            filename: t.filename.clone().into(),
            source_url: t.source_url.clone().into(),
            connection_detail: connection_detail(t).into(),
            source_domain: t.source_domain.clone().into(),
            save_dir: display_path(&t.save_dir).into(),
            protocol_label: t.protocol_label.clone().into(),
            status_label: status_label.into(),
            status_tone,
            status: format!("{:?}", t.status).to_ascii_lowercase().into(),
            kind: match t.kind {
                TransferKind::Http => "http",
                TransferKind::Media => "media",
                TransferKind::Torrent => "torrent",
            }
            .into(),
            is_media: t.kind == TransferKind::Media,
            is_torrent,
            is_paused: t.status == TransferStatus::Paused,
            is_completed,
            can_pause_resume: !is_completed && t.status != TransferStatus::Canceled,
            can_stop: can_stop(t),
            can_verify: t.kind == TransferKind::Http && is_completed,
            can_refresh_url: (t.kind == TransferKind::Http && !is_completed)
                || (t.kind == TransferKind::Media
                    && matches!(
                        t.status,
                        TransferStatus::Queued | TransferStatus::Paused | TransferStatus::Failed
                    )),
            can_preview: matches!(t.kind, TransferKind::Http | TransferKind::Media)
                && matches!(t.status, TransferStatus::Active | TransferStatus::Paused)
                && t.downloaded_bytes > 0,
            can_export_sspart: t.kind == TransferKind::Http
                && !is_completed
                && t.status != TransferStatus::Canceled,
            connections_count: i32::from(effective_connections_count(t)),
            speed_text: if t.download_speed_bps > 0 {
                format_speed_with_unit(t.download_speed_bps, speed_unit_bits)
            } else {
                "--".into()
            }
            .into(),
            eta_text: format_eta(t.eta_seconds).into(),
            size_text: size_text.into(),
            connections_text: if t.kind == TransferKind::Torrent {
                format!("{} peers / {} conn", t.active_peers, t.active_connections)
            } else {
                format!("{} conn", t.active_connections)
            }
            .into(),
            upload_speed_text: format_speed_with_unit(t.upload_speed_bps, speed_unit_bits).into(),
            ratio_text: format!("{ratio:.2}").into(),
            pieces_text: peers
                .map(|p| format!("{}/{}", p.completed_pieces, p.total_pieces))
                .unwrap_or_else(|| "—".into())
                .into(),
            peers_summary_text: peers
                .map(peer_summary_text)
                .unwrap_or_else(|| format!("Live: {}", t.active_peers))
                .into(),
            trackers_text: peers
                .map(|p| p.trackers.join("\n"))
                .unwrap_or_default()
                .into(),
            sha_text: sha_text.into(),
            sha_tone,
            error_message: t.error_message.clone().unwrap_or_default().into(),
            completion_notice: t.completion_notice.clone().unwrap_or_default().into(),
            duration_text: String::new().into(),
            category_id: t.category_id.as_deref().unwrap_or_default().into(),
            tags_summary: t.tags.join(", ").into(),
            ..inspector
        }
    }

    pub fn update_inspector_files(
        &self,
        files: &[TorrentFileEntry],
        file_selection: Option<&HashSet<usize>>,
    ) {
        self.update_inspector_files_with_priorities(files, file_selection, None);
    }

    pub(crate) fn update_inspector_files_with_priorities(
        &self,
        files: &[TorrentFileEntry],
        file_selection: Option<&HashSet<usize>>,
        priorities: Option<&HashMap<usize, slipstream_torrent::FilePriority>>,
    ) {
        let torrent_rows = view_model::grouped_torrent_files(files)
            .into_iter()
            .map(|(f, folder, name)| {
                let selected =
                    file_selection.map_or(f.selected, |indices| indices.contains(&f.index));
                let priority = if !selected {
                    slipstream_torrent::FilePriority::Skip
                } else {
                    match priorities.and_then(|map| map.get(&f.index).copied()) {
                        Some(slipstream_torrent::FilePriority::Skip) | None => {
                            slipstream_torrent::FilePriority::Normal
                        }
                        Some(other) => other,
                    }
                };
                let (priority_code, priority_label) = match priority {
                    slipstream_torrent::FilePriority::Skip => (0, "Skip"),
                    slipstream_torrent::FilePriority::Normal => (1, "Normal"),
                    slipstream_torrent::FilePriority::High => (2, "High"),
                    slipstream_torrent::FilePriority::Maximum => (3, "Max"),
                };
                TorrentFileRowModel {
                    index: f.index as i32,
                    relative_path: f.relative_path.clone().into(),
                    folder_label: folder.into(),
                    display_name: name.into(),
                    size_text: format_bytes(f.size_bytes).into(),
                    downloaded_text: format_bytes(f.downloaded_bytes).into(),
                    selected,
                    priority_code,
                    priority_label: priority_label.into(),
                }
            })
            .collect();

        sync_vec_model_by(&self.inspector_files_model, torrent_rows, PartialEq::eq);
    }

    pub fn update_inspector_peers(&self, peers: Option<&TorrentPeerSummary>) {
        self.update_inspector_peers_with_unit(peers, false);
    }

    pub(crate) fn update_inspector_peers_with_unit(
        &self,
        peers: Option<&TorrentPeerSummary>,
        speed_unit_bits: bool,
    ) {
        sync_vec_model_by(
            &self.inspector_peers_model,
            peers
                .map(|summary| peer_rows(summary, speed_unit_bits))
                .unwrap_or_default(),
            PartialEq::eq,
        );
    }

    pub fn apply_telemetry_snapshot(
        &mut self,
        main: &MainWindow,
        batch: &TelemetryBatch,
        speed_history: &[u64],
        expanded_playlists: &HashSet<String>,
        selection: &mut TransferSelection,
        categories: &[DownloadCategory],
    ) {
        self.apply_telemetry_snapshot_with_app(
            main,
            batch,
            speed_history,
            expanded_playlists,
            selection,
            categories,
            None,
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_telemetry_snapshot_with_app(
        &mut self,
        main: &MainWindow,
        batch: &TelemetryBatch,
        speed_history: &[u64],
        expanded_playlists: &HashSet<String>,
        selection: &mut TransferSelection,
        categories: &[DownloadCategory],
        app: Option<&AppState>,
        speed_unit_bits: bool,
    ) {
        let counts = compute_nav_counts(&batch.transfers);
        main.set_count_all(counts.all);
        main.set_count_active(counts.active);
        main.set_count_completed(counts.completed);
        main.set_count_queued(counts.queued);
        main.set_count_torrents(counts.torrents);
        main.set_count_paused(counts.paused);

        main.set_speed_down_text(
            format_speed_with_unit(batch.aggregate_down_bps, speed_unit_bits).into(),
        );
        main.set_speed_up_text(
            format_speed_with_unit(batch.aggregate_up_bps, speed_unit_bits).into(),
        );
        let is_missing = |t: &TransferSnapshot| {
            app.map_or_else(
                || AppState::is_completed_file_missing(t),
                |a| a.is_completed_file_missing_for(t),
            )
        };
        let missing_count = batch.transfers.iter().filter(|t| is_missing(t)).count() as i32;
        main.set_missing_completed_count(missing_count);
        let summary = if batch.active_count > 0 {
            format!(
                "{} active • {} threads",
                batch.active_count, batch.active_threads
            )
        } else {
            "Idle".into()
        };
        main.set_active_summary_text(summary.into());

        let (line_cmd, fill_cmd) = view_model::build_sparkline_paths(speed_history, 180.0, 28.0);
        main.set_spark_line_cmd(line_cmd.into());
        main.set_spark_fill_cmd(fill_cmd.into());

        if let Some(limit) = batch.speed_limit_bps {
            main.set_speed_limit_label(format_speed_with_unit(limit, speed_unit_bits).into());
            main.set_speed_limit_active(true);
        } else {
            main.set_speed_limit_label("Unlimited".into());
            main.set_speed_limit_active(false);
        }

        let any_active_or_queued = batch.transfers.iter().any(|t| {
            matches!(
                t.status,
                TransferStatus::Active
                    | TransferStatus::Queued
                    | TransferStatus::Probing
                    | TransferStatus::Remuxing
            )
        });
        main.set_all_paused(!any_active_or_queued && counts.paused > 0);

        let nav = NavFilter::from_nav_id(&main.get_active_nav());
        let query = main.get_search_query().to_string().to_ascii_lowercase();
        let active_category = main.get_active_category_filter();
        let active_tag = main.get_active_tag_filter();
        let active_queue = main.get_active_queue_filter();
        self.update_filters(&batch.transfers, categories);
        let filter = |t: &&TransferSnapshot| {
            matches_filter(t, nav, &query)
                && (active_category.is_empty() || transfer_category(t) == active_category.as_str())
                && (active_tag.is_empty() || t.tags.iter().any(|tag| tag == active_tag.as_str()))
                && (active_queue.is_empty() || t.queue_id == active_queue.as_str())
        };
        let sorted;
        let visible = if main.get_compact_table_view() {
            let mut rows: Vec<_> = batch.transfers.iter().filter(filter).cloned().collect();
            view_model::sort_transfers(
                &mut rows,
                &main.get_sort_column(),
                main.get_sort_ascending(),
            );
            sorted = rows;
            sorted.iter().collect::<Vec<_>>()
        } else {
            batch.transfers.iter().filter(filter).collect()
        };

        let transfer_ids: HashSet<_> = batch.transfers.iter().map(|t| t.id.as_str()).collect();
        self.row_segment_models
            .retain(|id, _| transfer_ids.contains(id.as_str()));
        let playlist_ids: HashSet<_> = batch
            .transfers
            .iter()
            .filter_map(|t| t.playlist_id.as_deref())
            .collect();
        self.playlist_item_models
            .retain(|id, _| playlist_ids.contains(id.as_str()));

        let table = main.get_compact_table_view();
        let mut playlist_map: HashMap<&str, Vec<&TransferSnapshot>> = HashMap::new();
        if !table {
            for &transfer in &visible {
                if let Some(id) = transfer.playlist_id.as_deref() {
                    playlist_map.entry(id).or_default().push(transfer);
                }
            }
        }
        let mut playlists: Vec<_> = playlist_map
            .into_iter()
            .map(|(id, mut items)| {
                items.sort_by_key(|t| t.playlist_index.unwrap_or(0));
                let title = items
                    .iter()
                    .find_map(|t| t.playlist_title.as_deref())
                    .unwrap_or("Playlist Queue");
                (title, id, items)
            })
            .collect();
        playlists.sort_by_key(|(title, id, _)| (*title, *id));
        let mut ids = Vec::with_capacity(visible.len());
        if table {
            ids.extend(visible.iter().map(|t| t.id.clone()));
        } else {
            for (_, id, items) in &playlists {
                if expanded_playlists.contains(*id) {
                    ids.extend(items.iter().map(|t| t.id.clone()));
                }
            }
            for completed in [false, true] {
                ids.extend(
                    visible
                        .iter()
                        .filter(|t| {
                            t.playlist_id.is_none()
                                && (t.status == TransferStatus::Completed) == completed
                        })
                        .map(|t| t.id.clone()),
                );
            }
        }
        selection.update_visible(ids);

        let category_names: HashMap<_, _> = categories
            .iter()
            .map(|c| (c.id.as_str(), c.name.as_str()))
            .collect();
        let mut make_row = |transfer: &TransferSnapshot, compact, row_number: usize| {
            let mut row = transfer_to_row(
                transfer,
                compact,
                row_number,
                is_missing(transfer),
                speed_unit_bits,
                &mut self.row_segment_models,
            );
            row.category_name = category_names
                .get(transfer_category(transfer))
                .copied()
                .unwrap_or("General")
                .into();
            row.selected = selection.selected_ids.contains(&transfer.id);
            row
        };
        let rows = visible
            .iter()
            .enumerate()
            .map(|(idx, t)| make_row(t, false, idx + 1))
            .collect();
        let playlist_groups = playlists
            .into_iter()
            .map(|(title, pid, items)| {
                let total = items
                    .first()
                    .and_then(|t| t.playlist_total)
                    .unwrap_or(items.len() as u32);
                let done_cnt = items
                    .iter()
                    .filter(|t| t.status == TransferStatus::Completed)
                    .count();
                let failed_cnt = items
                    .iter()
                    .filter(|t| t.status == TransferStatus::Failed)
                    .count();
                let active_cnt = items
                    .iter()
                    .filter(|t| {
                        matches!(
                            t.status,
                            TransferStatus::Active
                                | TransferStatus::Probing
                                | TransferStatus::Remuxing
                        )
                    })
                    .count();
                let speed_sum: u64 = items.iter().map(|t| t.download_speed_bps).sum();
                let any_paused = items.iter().any(|t| t.status == TransferStatus::Paused);
                let is_paused = items.iter().any(|t| t.playlist_paused == Some(true))
                    || (any_paused && active_cnt == 0);
                let has_pause_items = items.iter().any(|t| {
                    matches!(
                        t.status,
                        TransferStatus::Active
                            | TransferStatus::Queued
                            | TransferStatus::Probing
                            | TransferStatus::Remuxing
                    )
                });
                let mut summary_parts = vec![format!("{done_cnt}/{total} completed")];
                if failed_cnt > 0 {
                    summary_parts.push(format!("{failed_cnt} failed"));
                }
                if is_paused {
                    summary_parts.push("Paused".into());
                }
                if active_cnt > 0 {
                    summary_parts.push(format!("{active_cnt} active"));
                }
                if speed_sum > 0 {
                    summary_parts.push(format_speed_with_unit(speed_sum, speed_unit_bits));
                }
                let row_models = items
                    .iter()
                    .enumerate()
                    .map(|(idx, t)| make_row(t, true, idx + 1))
                    .collect();
                let item_model = self.playlist_item_models.entry(pid.to_owned()).or_default();
                reconcile_vec_model_by_key(
                    item_model,
                    row_models,
                    |row| row.id.as_str(),
                    same_transfer_row,
                );
                let pct_avg = if items.is_empty() {
                    0.0
                } else {
                    items
                        .iter()
                        .map(|t| format_transfer_percent(t).0)
                        .sum::<f32>()
                        / items.len() as f32
                };
                PlaylistGroupModel {
                    playlist_id: pid.into(),
                    title: title.into(),
                    expanded: expanded_playlists.contains(pid),
                    summary_line: summary_parts.join(" • ").into(),
                    overall_percent: pct_avg,
                    is_paused,
                    has_pause_items: !is_paused && has_pause_items,
                    has_resume_items: is_paused && (any_paused || has_pause_items),
                    first_transfer_id: items
                        .first()
                        .map(|t| t.id.clone())
                        .unwrap_or_default()
                        .into(),
                    items: item_model.clone().into(),
                }
            })
            .collect();
        reconcile_vec_model_by_key(
            &self.playlist_groups_model,
            playlist_groups,
            |group| group.playlist_id.as_str(),
            PartialEq::eq,
        );
        reconcile_vec_model_by_key(
            &self.transfer_rows_model,
            rows,
            |row| row.id.as_str(),
            same_transfer_row,
        );
        main.set_selected_id(selection.selected_id.as_deref().unwrap_or_default().into());
        main.set_selected_count(selection.selected_ids.len() as i32);
        if selection.selected_ids.len() <= 1 {
            main.set_bulk_editor(0);
        }
    }

    fn update_filters(&self, transfers: &[TransferSnapshot], categories: &[DownloadCategory]) {
        let mut category_counts = HashMap::new();
        let mut tag_counts = std::collections::BTreeMap::new();
        for transfer in transfers {
            *category_counts
                .entry(transfer_category(transfer))
                .or_insert(0) += 1;
            for tag in &transfer.tags {
                *tag_counts.entry(tag).or_insert(0) += 1;
            }
        }
        let category_rows = categories
            .iter()
            .map(|category| CategoryNavModel {
                id: category.id.as_str().into(),
                name: category.name.as_str().into(),
                count: category_counts
                    .get(category.id.as_str())
                    .copied()
                    .unwrap_or_default(),
            })
            .collect();
        reconcile_vec_model_by_key(
            &self.categories_model,
            category_rows,
            |row| row.id.as_str(),
            PartialEq::eq,
        );
        let tag_rows = tag_counts
            .into_iter()
            .map(|(tag, count)| TagChipModel {
                tag: tag.as_str().into(),
                count,
            })
            .collect();
        reconcile_vec_model_by_key(
            &self.tags_model,
            tag_rows,
            |row| row.tag.as_str(),
            PartialEq::eq,
        );
        let options = std::iter::once("Automatic".into())
            .chain(
                categories
                    .iter()
                    .map(|category| category.name.as_str().into()),
            )
            .collect();
        sync_vec_model_by(&self.category_options_model, options, PartialEq::eq);
    }

    pub fn sync_queues(&self, transfers: &[TransferSnapshot], queues: &[DownloadQueueSpec]) {
        let mut queue_counts = HashMap::new();
        for transfer in transfers {
            *queue_counts.entry(transfer.queue_id.as_str()).or_insert(0) += 1;
        }
        let rows: Vec<QueueItem> = queues
            .iter()
            .map(|q| QueueItem {
                id: q.id.as_str().into(),
                name: q.name.as_str().into(),
                count: queue_counts.get(q.id.as_str()).copied().unwrap_or_default(),
                max_concurrent: q.max_concurrent as i32,
                paused: q.paused,
                post_action: post_action_label(q.post_action).into(),
            })
            .collect();
        reconcile_vec_model_by_key(
            &self.queues_model,
            rows,
            |row| row.id.as_str(),
            PartialEq::eq,
        );
        let options: Vec<SharedString> = queues.iter().map(|q| q.name.as_str().into()).collect();
        sync_vec_model_by(&self.queue_options_model, options, PartialEq::eq);
    }
}

pub fn populate_confirm_preview(
    win: &DownloadConfirmWindow,
    preview: &PendingDownloadPreview,
    settings: &AppSettings,
    save_dir: &str,
    filename: &str,
    cat_idx: usize,
) {
    let cat_names: Vec<SharedString> = settings
        .categories
        .iter()
        .map(|c| c.name.clone().into())
        .collect();
    let cat_label = settings
        .categories
        .get(cat_idx)
        .map(|c| c.name.clone())
        .unwrap_or_else(|| "General".into());

    win.set_has_duplicate(preview.duplicate.is_some());
    win.set_is_duplicate_view(preview.duplicate.is_some());
    win.set_duplicate_filename(
        preview
            .duplicate
            .as_ref()
            .map(|d| d.filename.clone())
            .unwrap_or_else(|| preview.filename.clone())
            .into(),
    );
    win.set_url(preview.url.clone().into());
    win.set_source_domain(preview.source_domain.clone().into());
    win.set_size_text(
        preview
            .expected_size_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "Unknown size".into())
            .into(),
    );
    win.set_icon_kind(classify_icon_kind(filename, TransferKind::Http));
    win.set_category_names(ModelRc::from(Rc::new(VecModel::from(cat_names))));
    win.set_category_index(cat_idx as i32);
    win.set_category_label(cat_label.into());
    let display_save_dir = display_path(save_dir);
    win.set_save_dir(display_save_dir.clone().into());
    win.set_resolved_dir_hint(display_save_dir.into());
    win.set_filename(filename.into());
}

fn speed_sample(batch: &TelemetryBatch) -> SpeedSample {
    SpeedSample {
        timestamp_ms: batch.timestamp.timestamp_millis(),
        down_bps: batch.aggregate_down_bps,
        up_bps: batch.aggregate_up_bps,
    }
}

fn push_speed_sample(history: &mut VecDeque<SpeedSample>, sample: SpeedSample) {
    if history
        .back()
        .is_some_and(|last| sample.timestamp_ms <= last.timestamp_ms)
    {
        return;
    }
    let cutoff = sample.timestamp_ms.saturating_sub(30 * 60 * 1_000);
    while history.len() >= MAX_SPEED_SAMPLES
        || history
            .front()
            .is_some_and(|first| first.timestamp_ms < cutoff)
    {
        history.pop_front();
    }
    history.push_back(sample);
}

fn sparkline_samples(history: &VecDeque<SpeedSample>) -> Vec<u64> {
    history
        .iter()
        .skip(history.len().saturating_sub(SPARKLINE_SAMPLES))
        .map(|s| s.down_bps)
        .collect()
}

pub fn populate_speed_graph(main: &MainWindow, samples: &VecDeque<SpeedSample>) {
    populate_speed_graph_with_unit(main, samples, false);
}

pub(crate) fn populate_speed_graph_with_unit(
    main: &MainWindow,
    samples: &VecDeque<SpeedSample>,
    speed_unit_bits: bool,
) {
    let chart = view_model::build_dual_speed_chart_with_unit(
        samples,
        main.get_graph_window_seconds() as u64,
        320.0,
        120.0,
        speed_unit_bits,
    );
    main.set_speed_graph(SpeedGraphModel {
        down_line: chart.down_line_cmd.into(),
        down_fill: chart.down_fill_cmd.into(),
        up_line: chart.up_line_cmd.into(),
        up_fill: chart.up_fill_cmd.into(),
        peak_down: chart.peak_down_text.into(),
        peak_up: chart.peak_up_text.into(),
        avg_down: chart.avg_down_text.into(),
        avg_up: chart.avg_up_text.into(),
        scale_max: chart.scale_max_text.into(),
    });
}

fn update_basket(basket: &DropBasketWindow, batch: &TelemetryBatch, speed_unit_bits: bool) {
    basket.set_down_speed(format_speed_with_unit(batch.aggregate_down_bps, speed_unit_bits).into());
    basket.set_up_speed(format_speed_with_unit(batch.aggregate_up_bps, speed_unit_bits).into());
    basket.set_active_count(batch.active_count as i32);
}

fn wire_file_drop(window: &slint::Window) {
    window.on_winit_window_event(|_, event| {
        if let WindowEvent::DroppedFile(path) = event {
            let path = path.clone();
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| ctrl.handle_dropped_file(path));
            });
            EventResult::PreventDefault
        } else {
            EventResult::Propagate
        }
    });
}

fn wire_remember_moved_position<W: ComponentHandle + 'static>(
    window: &W,
    kind: &'static str,
    cascade: i32,
    drag_armed: Arc<AtomicBool>,
    handle_file_drop: bool,
) {
    let weak = window.as_weak();
    window
        .window()
        .on_winit_window_event(move |_, event| match event {
            WindowEvent::DroppedFile(path) if handle_file_drop => {
                let path = path.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| ctrl.handle_dropped_file(path));
                });
                EventResult::PreventDefault
            }
            WindowEvent::Moved(_) if drag_armed.load(Ordering::Relaxed) => {
                let weak_save = weak.clone();
                let drag_flag = drag_armed.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        let timer = ctrl.position_save_timers.entry(kind).or_default();
                        let weak_inner = weak_save.clone();
                        let flag_inner = drag_flag.clone();
                        timer.start(
                            TimerMode::SingleShot,
                            Duration::from_millis(350),
                            move || {
                                flag_inner.store(false, Ordering::Relaxed);
                                with_controller(|ctrl| {
                                    if let Some(w) = weak_inner.upgrade() {
                                        if w.window().is_visible() {
                                            ctrl.remember_dialog_position(
                                                kind,
                                                w.window(),
                                                cascade,
                                            );
                                        }
                                    }
                                });
                            },
                        );
                    });
                });
                EventResult::Propagate
            }
            _ => EventResult::Propagate,
        });
}

fn batch_url_count(text: &str) -> usize {
    let mut seen = HashSet::new();
    let mut in_block = false;
    let mut block_has_url = false;
    for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
        match line {
            "<" => {
                in_block = true;
                block_has_url = false;
                continue;
            }
            ">" => {
                in_block = false;
                continue;
            }
            "" => continue,
            _ => {}
        }
        if line.starts_with('#')
            || line.split_once(':').is_some_and(|(prefix, _)| {
                ["cookie", "referer", "referrer"]
                    .iter()
                    .any(|field| prefix.eq_ignore_ascii_case(field))
            })
            || (in_block && block_has_url)
        {
            continue;
        }
        block_has_url = true;
        if line.chars().any(char::is_control) {
            continue;
        }
        if slipstream_torrent::is_magnet_or_info_hash_source(line) {
            if let Ok(normalized) = slipstream_torrent::normalize_torrent_source(line) {
                if let Ok(mut url) = url::Url::parse(&normalized) {
                    url.set_fragment(None);
                    seen.insert(url);
                }
            }
            continue;
        }
        if view_model::looks_like_wildcard_url(line) {
            let normalized = view_model::normalize_wildcard_pattern(line);
            if let Ok(expanded) = expand_wildcard_urls(&normalized) {
                for candidate in expanded {
                    if let Ok(mut url) = url::Url::parse(&candidate) {
                        if matches!(url.scheme(), "http" | "https") && url.has_host() {
                            url.set_fragment(None);
                            seen.insert(url);
                        }
                    }
                }
            }
            continue;
        }
        if let Ok(mut url) = url::Url::parse(line) {
            if matches!(url.scheme(), "http" | "https") && url.has_host() {
                url.set_fragment(None);
                seen.insert(url);
            }
        }
    }
    seen.len()
}

async fn bulk_operation(
    app: &AppState,
    ids: &[String],
    action: BulkAction,
) -> Result<usize, String> {
    match action {
        BulkAction::Pause => Ok(app.bulk_pause(ids).await),
        BulkAction::Resume => Ok(app.bulk_resume(ids).await),
        BulkAction::Stop => Ok(app.bulk_stop(ids).await),
        BulkAction::Remove {
            delete_files,
            permanent,
        } => Ok(app
            .bulk_remove_with_policy(ids, delete_files, permanent)
            .await),
        BulkAction::Category(category) => app.set_transfers_category(ids, category).await,
        BulkAction::Queue(queue_id) => app.set_transfers_queue(ids, &queue_id).await,
        BulkAction::Limit(limit) => app.bulk_set_speed_limit(ids, limit).await,
    }
}

enum BulkAction {
    Pause,
    Resume,
    Stop,
    Remove { delete_files: bool, permanent: bool },
    Category(Option<String>),
    Queue(String),
    Limit(Option<u64>),
}

impl ControllerState {
    fn show_main_window(&mut self) {
        if let Some(mini) = self.mini_mode.as_ref().map(|m| m.clone_strong()) {
            if mini.window().is_visible() {
                self.remember_dialog_position("mini", mini.window(), 0);
                let _ = mini.hide();
            }
        }
        let _ = self.main.show();
        self.main
            .window()
            .with_winit_window(|window| window.set_minimized(false));
        apply_native_window_chrome(self.main.window());
        win32::bring_window_to_front(hwnd_of(self.main.window()));
    }

    fn sync_automation_status(&self) {
        if let Some(app) = &self.app {
            let st = app.automation_status();
            self.main.set_alt_speed_active(st.alt_speed_active);
            self.main
                .set_vpn_kill_switch_active(st.vpn_kill_switch_active);
            let (badge, tone) = if st.guard_active {
                ("Guard", 3)
            } else if st.schedule_window_active {
                ("Schedule", 1)
            } else {
                ("", 0)
            };
            self.main.set_automation_badge(badge.into());
            self.main.set_automation_badge_tone(tone);
            if let Some(limit) = st.effective_speed_limit_bps {
                self.main.set_speed_limit_label(
                    format_speed_with_unit(limit, self.speed_unit_bits).into(),
                );
                self.main.set_speed_limit_active(true);
            } else {
                self.main.set_speed_limit_label("Unlimited".into());
                self.main.set_speed_limit_active(false);
            }
        }
    }

    fn sync_settings_automation_models(&self) {
        let queue_rows: Vec<QueueItem> = self
            .draft_queues
            .iter()
            .map(|q| QueueItem {
                id: q.id.as_str().into(),
                name: q.name.as_str().into(),
                count: 0,
                max_concurrent: q.max_concurrent as i32,
                paused: q.paused,
                post_action: post_action_label(q.post_action).into(),
            })
            .collect();
        self.main
            .set_set_queue_items(ModelRc::from(Rc::new(VecModel::from(queue_rows))));
        let watch_rows: Vec<WatchFolderItem> = self
            .draft_watch_folders
            .iter()
            .map(|w| WatchFolderItem {
                id: w.id.as_str().into(),
                folder: display_path(&w.folder).into(),
                target_save_dir: w
                    .target_save_dir
                    .as_deref()
                    .map(display_path)
                    .unwrap_or_default()
                    .into(),
                enabled: w.enabled,
                delete_after_add: w.delete_torrent_after_add,
            })
            .collect();
        self.main
            .set_set_watch_folders(ModelRc::from(Rc::new(VecModel::from(watch_rows))));
        let watch_queue_options: Vec<SharedString> =
            std::iter::once(SharedString::from("Default queue"))
                .chain(self.draft_queues.iter().map(|q| q.name.as_str().into()))
                .collect();
        let current_watch_q = self.main.get_set_watch_queue_index();
        let max_watch_q = watch_queue_options.len().saturating_sub(1) as i32;
        self.main
            .set_set_watch_queue_options(ModelRc::from(Rc::new(VecModel::from(
                watch_queue_options,
            ))));
        if current_watch_q > max_watch_q {
            self.main.set_set_watch_queue_index(0);
        }
    }

    fn sync_rss_feeds(&self, rules: &[RssFeedRule]) {
        let rows = rules
            .iter()
            .map(|rule| RssFeedRuleItem {
                id: rule.id.as_str().into(),
                name: rule.name.as_str().into(),
                feed_url: rule.feed_url.as_str().into(),
                include_pattern: rule.include_pattern.as_str().into(),
                exclude_pattern: rule.exclude_pattern.as_str().into(),
                poll_interval_minutes: i32::from(rule.poll_interval_minutes),
                enabled: rule.enabled,
                auto_start: rule.auto_start,
                last_error: rule.last_error.as_deref().unwrap_or_default().into(),
            })
            .collect();
        sync_vec_model_by(&self.rss_feeds_model, rows, PartialEq::eq);
    }

    fn refresh_theme_from_settings(&mut self) {
        let (light, mono) = self
            .app
            .as_ref()
            .map(|a| resolve_theme_flags(&a.settings()))
            .unwrap_or((self.is_light, self.is_mono));
        self.apply_theme(light, mono);
        if let Some(app) = &self.app {
            let settings = app.settings();
            if self.main.get_settings_open() {
                self.sync_rss_feeds(&settings.rss_feeds);
                self.sync_network_secrets(&settings);
            }
            if self.preference_revision == self.saved_preference_revision {
                self.load_preferences(&settings);
            }
            let mut changed = false;
            if self.categories != settings.categories {
                self.categories = settings.categories;
                changed = true;
            }
            if self.queues != settings.queues {
                self.queues = settings.queues;
                changed = true;
            }
            if changed {
                self.refresh_views();
            }
        }
        self.sync_automation_status();
    }

    fn apply_theme(&mut self, is_light: bool, is_mono: bool) {
        self.is_light = is_light;
        self.is_mono = is_mono;
        self.main.set_theme_light(is_light);
        self.main.set_theme_mono(is_mono);
        set_win_theme!(&self.main, is_light, is_mono);
        for entry in self.confirm_windows.values() {
            set_win_theme!(&entry.window, is_light, is_mono);
        }
        for entry in self.progress_windows.values() {
            set_win_theme!(&entry.window, is_light, is_mono);
        }
        for entry in self.complete_windows.values() {
            set_win_theme!(&entry.window, is_light, is_mono);
        }
        if let Some(basket) = &self.drop_basket {
            set_win_theme!(basket, is_light, is_mono);
        }
        if let Some(mini) = &self.mini_mode {
            set_win_theme!(mini, is_light, is_mono);
        }
        if let Some(banner) = &self.completion_banner {
            set_win_theme!(banner, is_light, is_mono);
        }
    }

    fn sync_tray_icon(&mut self, hide: bool) {
        if self.demo_mode || hide {
            self._tray_icon = None;
            self.tray_menu_ids = TrayMenuIds::default();
            return;
        }
        if self._tray_icon.is_none() {
            if let Some((icon, ids)) = build_tray_icon() {
                if let Some(item) = &ids.drop_basket {
                    item.set_checked(self.main.get_show_drop_basket());
                }
                self._tray_icon = Some(icon);
                self.tray_menu_ids = ids;
            }
        }
    }

    fn saved_dialog_position(&self, kind: &str) -> Option<(i32, i32)> {
        self.app
            .as_ref()?
            .settings()
            .dialog_positions
            .get(kind)
            .map(|pos| (pos.x, pos.y))
    }

    fn remember_dialog_position(
        &mut self,
        kind: &'static str,
        window: &slint::Window,
        cascade: i32,
    ) {
        let Some(app) = &self.app else { return };
        let Some((raw_x, raw_y)) = win32::window_position(hwnd_of(window)) else {
            return;
        };
        let offset = cascade.rem_euclid(6) * win32::FLOATING_DIALOG_CASCADE_PX;
        let pos = slipstream_protocol::DialogPosition {
            x: raw_x.saturating_sub(offset),
            y: raw_y.saturating_sub(offset),
        };
        if app.settings().dialog_positions.get(kind) == Some(&pos) {
            return;
        }
        self.queue_settings_save(
            move |settings| {
                settings.dialog_positions.insert(kind.to_owned(), pos);
            },
            |_, _| {},
        );
    }

    fn load_preferences(&mut self, settings: &AppSettings) {
        let next_speed_bits = settings.speed_unit == "bits";
        let speed_unit_changed = self.speed_unit_bits != next_speed_bits;
        self.speed_unit_bits = next_speed_bits;
        if !self.main.get_settings_open() {
            self.main.set_set_speed_unit_bits(next_speed_bits);
        }
        let table_changed = self.main.get_compact_table_view() != settings.compact_table_view
            || self.main.get_sort_column().as_str() != settings.sort_column
            || self.main.get_sort_ascending() != settings.sort_ascending
            || self.main.get_show_row_numbers() != settings.show_row_numbers
            || self.main.get_show_seeds_column() != settings.show_seeds_column;
        self.main
            .set_compact_table_view(settings.compact_table_view);
        self.main.set_show_row_numbers(settings.show_row_numbers);
        self.main.set_show_seeds_column(settings.show_seeds_column);
        self.main
            .set_sort_column(settings.sort_column.as_str().into());
        self.main.set_sort_ascending(settings.sort_ascending);
        self.sync_tray_icon(settings.hide_tray_icon);
        self.set_basket_visible(settings.show_drop_basket);
        if table_changed || speed_unit_changed {
            self.refresh_views();
        }
        if speed_unit_changed {
            self.refresh_speed_graph();
            self.sync_mini_mode();
            self.sync_automation_status();
            if let (Some(basket), Some(batch)) = (&self.drop_basket, &self.last_batch) {
                update_basket(basket, batch, self.speed_unit_bits);
            }
            for (id, entry) in &self.progress_windows {
                populate_progress_window_with_unit(
                    &entry.models,
                    &entry.window,
                    &entry.snapshot,
                    false,
                    self.speed_unit_bits,
                );
                if let Some(summary) = self.torrent_peers.get(id) {
                    entry.models.update_peers_with_unit(
                        &entry.window,
                        summary,
                        self.speed_unit_bits,
                    );
                }
            }
            if let Some(id) = self.selection.selected_id.as_deref() {
                self.models.update_inspector_peers_with_unit(
                    self.torrent_peers.get(id),
                    self.speed_unit_bits,
                );
            }
        }
    }

    fn queue_settings_save(
        &mut self,
        edit: impl FnOnce(&mut AppSettings) + Send + 'static,
        done: impl FnOnce(&mut Self, Result<(), String>) + Send + 'static,
    ) {
        self.queue_settings_operation(
            move |app| async move { app.update_settings(edit).await },
            done,
        );
    }

    fn queue_settings_operation<F>(
        &mut self,
        operation: impl FnOnce(Arc<AppState>) -> F + Send + 'static,
        done: impl FnOnce(&mut Self, Result<(), String>) + Send + 'static,
    ) where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        let Some(app) = self.app.clone() else { return };
        let previous = self.settings_task.take();
        self.settings_task = Some(self.runtime.spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let result = operation(app).await;
            let _ =
                slint::invoke_from_event_loop(move || with_controller(|ctrl| done(ctrl, result)));
        }));
    }

    fn persist_preferences(&mut self) {
        if self.app.is_none() {
            return;
        }
        let table = self.main.get_compact_table_view();
        let column = self.main.get_sort_column().to_string();
        let ascending = self.main.get_sort_ascending();
        let basket = self.main.get_show_drop_basket();
        self.preference_revision = self.preference_revision.wrapping_add(1);
        let revision = self.preference_revision;
        self.queue_settings_save(
            move |settings| {
                settings.compact_table_view = table;
                settings.sort_column = column;
                settings.sort_ascending = ascending;
                settings.show_drop_basket = basket;
            },
            move |ctrl, result| {
                if let Err(error) = result {
                    ctrl.show_toast(format!("Could not save preferences: {error}"), true);
                }
                if ctrl.preference_revision == revision {
                    ctrl.saved_preference_revision = revision;
                    if let Some(app) = &ctrl.app {
                        ctrl.load_preferences(&app.settings());
                    }
                }
            },
        );
    }

    fn toggle_drop_basket(&mut self) {
        self.set_basket_visible(!self.main.get_show_drop_basket());
        self.persist_preferences();
    }

    fn set_basket_visible(&mut self, visible: bool) {
        self.main.set_show_drop_basket(visible);
        if let Some(item) = &self.tray_menu_ids.drop_basket {
            item.set_checked(visible);
        }
        if !visible {
            if let Some(basket) = self.drop_basket.as_ref().map(|b| b.clone_strong()) {
                if basket.window().is_visible() {
                    self.remember_dialog_position("drop_basket", basket.window(), 0);
                }
                let _ = basket.hide();
            }
            return;
        }
        if self.drop_basket.is_none() {
            match DropBasketWindow::new() {
                Ok(basket) => {
                    let weak = basket.as_weak();
                    let drag_armed = Arc::new(AtomicBool::new(false));
                    let drag_armed_cb = drag_armed.clone();
                    basket.on_start_drag(move || {
                        if let Some(basket) = weak.upgrade() {
                            drag_armed_cb.store(true, Ordering::Relaxed);
                            drag_slint_window(basket.window());
                        }
                    });
                    basket.on_show_main(|| with_controller(ControllerState::show_main_window));
                    basket.on_add_download(|| {
                        with_controller(|ctrl| {
                            ctrl.open_add_dialog_with_seed(OpenPickerEvent {
                                url: None,
                                headers: HashMap::new(),
                            });
                        })
                    });
                    basket.on_hide_basket(|| with_controller(ControllerState::toggle_drop_basket));
                    basket.window().on_close_requested(|| {
                        // Defer hiding until Slint has finished processing this window event.
                        let _ = slint::invoke_from_event_loop(|| {
                            with_controller(|ctrl| {
                                if ctrl.main.get_show_drop_basket() {
                                    ctrl.toggle_drop_basket();
                                }
                            })
                        });
                        slint::CloseRequestResponse::HideWindow
                    });
                    wire_remember_moved_position(&basket, "drop_basket", 0, drag_armed, true);
                    set_win_theme!(&basket, self.is_light, self.is_mono);
                    if let Some(batch) = &self.last_batch {
                        update_basket(&basket, batch, self.speed_unit_bits);
                    }
                    self.drop_basket = Some(basket);
                }
                Err(error) => {
                    self.show_toast(format!("Could not create Drop Basket: {error}"), true)
                }
            }
        }
        if let Some(basket) = &self.drop_basket {
            if !basket.window().is_visible() {
                let saved = self.saved_dialog_position("drop_basket");
                if let Err(error) = basket.show() {
                    self.show_toast(format!("Could not show Drop Basket: {error}"), true);
                } else {
                    apply_native_window_chrome(basket.window());
                    win32::position_drop_basket_at(hwnd_of(basket.window()), saved);
                }
            }
        }
    }

    fn completion_alert(&mut self, alert: CompletionAlert) {
        let Some(app) = &self.app else { return };
        let settings = app.settings();
        if settings.sound_on_complete {
            win32::play_completion_sound();
        }
        if !settings.notify_on_complete {
            return;
        }
        let main_focused = self
            .main
            .window()
            .with_winit_window(|window| window.has_focus())
            .unwrap_or(false);
        if self.main.window().is_visible() && main_focused {
            self.show_toast(format!("Download complete: {}", alert.filename), false);
            return;
        }
        if self.completion_banner.is_none() {
            let Ok(banner) = CompletionBannerWindow::new() else {
                return;
            };
            let weak = banner.as_weak();
            banner.on_dismissed(move || {
                if let Some(banner) = weak.upgrade() {
                    let _ = banner.hide();
                }
            });
            self.completion_banner = Some(banner);
        }
        let banner = self.completion_banner.as_ref().unwrap();
        set_win_theme!(banner, self.is_light, self.is_mono);
        banner.set_headline("Download complete".into());
        banner.set_filename(alert.filename.into());
        if banner.show().is_ok() {
            win32::position_drop_basket(hwnd_of(banner.window()));
            if self
                .drop_basket
                .as_ref()
                .is_some_and(|basket| basket.window().is_visible())
            {
                let mut position = banner.window().position();
                position.y -= (82.0 * banner.window().scale_factor()) as i32;
                banner.window().set_position(position);
            }
            let weak = banner.as_weak();
            self.completion_timer
                .start(TimerMode::SingleShot, Duration::from_secs(6), move || {
                    if let Some(banner) = weak.upgrade() {
                        let _ = banner.hide();
                    }
                });
        }
    }

    fn refresh_speed_graph(&self) {
        if self.main.get_studio_mode() == 1 && !self.main.get_inspector_collapsed() {
            populate_speed_graph_with_unit(&self.main, &self.speed_history, self.speed_unit_bits);
        }
    }

    fn refresh_logs(&mut self) {
        if let Some(app) = &self.app {
            let logs = app.get_logs();
            if self.logs != logs {
                self.logs = logs;
                self.update_log_rows();
            }
        }
    }

    fn filtered_logs(&self) -> impl Iterator<Item = &LogEntry> {
        let level = self.main.get_log_level();
        self.logs
            .iter()
            .rev()
            .filter(move |entry| level == "All" || entry.level.eq_ignore_ascii_case(level.as_str()))
    }

    fn update_log_rows(&self) {
        let rows = self
            .filtered_logs()
            .map(|entry| LogEntryModel {
                timestamp: entry
                    .timestamp
                    .with_timezone(&chrono::Local)
                    .format("%H:%M:%S")
                    .to_string()
                    .into(),
                level: entry.level.to_ascii_uppercase().into(),
                category: entry.category.as_str().into(),
                message: entry.message.as_str().into(),
            })
            .collect();
        sync_vec_model_by(&self.models.log_entries_model, rows, PartialEq::eq);
    }

    fn log_action(&mut self, action: &str) {
        let Some(app) = self.app.clone() else { return };
        match action {
            "Copy" => {
                let text = self
                    .filtered_logs()
                    .map(|entry| {
                        format!(
                            "{} [{}] [{}] {}",
                            entry.timestamp.to_rfc3339(),
                            entry.level,
                            entry.category,
                            entry.message
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\r\n");
                match win32::copy_to_clipboard(&text) {
                    Ok(()) => self.show_toast("Copied log entries", false),
                    Err(error) => self.show_toast(format!("Could not copy logs: {error}"), true),
                }
            }
            "Clear" => {
                app.clear_logs();
                self.refresh_logs();
                self.show_toast("Logs cleared", false);
            }
            "Export .log…" => {
                let owner = hwnd_of(self.main.window());
                self.runtime.spawn(async move {
                    let path = tokio::task::spawn_blocking(move || {
                        win32::pick_text_export_file(owner, "slipstream.log")
                    })
                    .await;
                    if let Ok(Some(path)) = path {
                        let result = app.export_logs(&path).await;
                        let _ = slint::invoke_from_event_loop(move || {
                            with_controller(|ctrl| match result {
                                Ok(count) => {
                                    ctrl.show_toast(format!("Exported {count} log entries"), false)
                                }
                                Err(error) => {
                                    ctrl.show_toast(format!("Could not export logs: {error}"), true)
                                }
                            })
                        });
                    }
                });
            }
            _ => {}
        }
    }

    fn show_toast(&mut self, message: impl Into<SharedString>, error: bool) {
        self.main.set_toast_text(message.into());
        self.main.set_toast_error(error);
        self.main.set_toast_visible(true);
        self.toast_timer
            .start(TimerMode::SingleShot, Duration::from_secs(4), || {
                with_controller(|ctrl| ctrl.main.set_toast_visible(false));
            });
    }

    fn transfer(&self, id: &str) -> Option<&TransferSnapshot> {
        self.last_batch
            .as_ref()
            .and_then(|b| b.transfers.iter().find(|t| t.id == id))
            .or_else(|| self.progress_windows.get(id).map(|entry| &entry.snapshot))
            .or_else(|| self.complete_windows.get(id).map(|entry| &entry.snapshot))
    }

    fn refresh_views(&mut self) {
        let Some(batch) = &self.last_batch else {
            return;
        };
        let active_queue = self.main.get_active_queue_filter();
        if !active_queue.is_empty() && !self.queues.iter().any(|q| q.id == active_queue.as_str()) {
            self.main.set_active_queue_filter("".into());
        }
        self.models.apply_telemetry_snapshot_with_app(
            &self.main,
            batch,
            &sparkline_samples(&self.speed_history),
            &self.expanded_playlists,
            &mut self.selection,
            &self.categories,
            self.app.as_deref(),
            self.speed_unit_bits,
        );
        self.models.sync_queues(&batch.transfers, &self.queues);
        self.sync_automation_status();
        self.refresh_inspector();
        if let Some(id) = self.selection.selected_id.clone() {
            if self
                .transfer(&id)
                .is_some_and(|t| t.kind == TransferKind::Torrent)
                && !self.torrent_files.contains_key(&id)
            {
                self.poll_torrent_files(id);
            }
        }
    }

    fn refresh_inspector(&mut self) {
        let id = self
            .selection
            .selected_id
            .as_deref()
            .unwrap_or_default()
            .to_owned();
        let previous = self.main.get_inspector();
        let switched = previous.id.as_str() != id.as_str();
        if switched {
            self.torrent_file_filter.clear();
            self.main.set_torrent_file_filter("".into());
            self.main.set_torrent_max_seeds_input("".into());
            self.main.set_torrent_rename_old("".into());
            self.main.set_torrent_rename_new("".into());
            self.main.set_torrent_add_peer_input("".into());
            self.main.set_torrent_ban_peer_input("".into());
            self.refresh_inspector_files();
            self.models.update_inspector_peers_with_unit(
                self.torrent_peers.get(&id),
                self.speed_unit_bits,
            );
        }
        let peers = self.torrent_peers.get(&id);
        self.models.update_inspector_with_unit(
            &self.main,
            self.transfer(&id),
            peers,
            self.speed_unit_bits,
        );
        let updated = self.main.get_inspector();
        if previous.id != updated.id || previous.category_id != updated.category_id {
            let index = self
                .categories
                .iter()
                .position(|category| category.id == updated.category_id.as_str());
            self.main
                .set_inspector_category_index(index.map_or(0, |index| index as i32 + 1));
        }
        if previous.id != updated.id || previous.tags_summary != updated.tags_summary {
            self.main.set_inspector_tags(updated.tags_summary);
        }
        if previous.id != updated.id {
            self.main.set_add_tracker_input("".into());
            self.main.set_torrent_upload_limit_input("".into());
            self.main.set_torrent_upload_limit_loaded(false);
            self.main
                .set_torrent_action_pending(self.torrent_actions_pending.contains(&id));
        }
    }

    fn refresh_inspector_files(&self) {
        let id = self.selection.selected_id.as_deref().unwrap_or_default();
        let files = self.torrent_files.get(id).map_or(&[][..], Vec::as_slice);
        let filtered: Vec<TorrentFileEntry>;
        let visible = if self.torrent_file_filter.is_empty() {
            files
        } else {
            filtered = files
                .iter()
                .filter(|f| {
                    f.relative_path
                        .to_ascii_lowercase()
                        .contains(&self.torrent_file_filter)
                })
                .cloned()
                .collect();
            &filtered
        };
        self.models.update_inspector_files_with_priorities(
            visible,
            self.torrent_file_selections.get(id),
            self.torrent_file_priorities.get(id),
        );
        self.main
            .set_torrent_files_applying(self.torrent_file_apply_pending.contains(id));
    }

    fn apply_telemetry(&mut self, batch: TelemetryBatch) {
        if self
            .last_batch
            .as_ref()
            .is_some_and(|last| batch.timestamp < last.timestamp)
        {
            return;
        }
        if self.main.get_exit_countdown_active()
            && (batch.active_count > 0
                || batch.transfers.iter().any(|t| {
                    matches!(
                        t.status,
                        TransferStatus::Active
                            | TransferStatus::Queued
                            | TransferStatus::Probing
                            | TransferStatus::Remuxing
                            | TransferStatus::Seeding
                    )
                }))
        {
            self.exit_countdown_timer.stop();
            self.exit_countdown_remaining = 0;
            self.main.set_exit_countdown_active(false);
            self.show_toast("Automatic exit canceled — active work detected", false);
        }
        if let Some(basket) = &self.drop_basket {
            update_basket(basket, &batch, self.speed_unit_bits);
        }
        if self.main.get_studio_mode() == 2 {
            self.refresh_logs();
        }

        if self
            .last_disk_check
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(5))
        {
            let dir = self
                .app
                .as_ref()
                .map(|a| PathBuf::from(a.settings().default_download_dir))
                .unwrap_or_else(default_data_dir);
            self.disk_space = win32::disk_space_info(&dir);
            self.last_disk_check = Some(Instant::now());
            if let Some((free, total)) = self.disk_space.filter(|&(_, total)| total > 0) {
                self.main
                    .set_disk_free_text(format!("{} free", format_bytes(free)).into());
                self.main.set_disk_used_ratio(
                    (total.saturating_sub(free) as f32 / total as f32).clamp(0.05, 1.0),
                );
            } else {
                self.main
                    .set_disk_free_text("Disk space unavailable".into());
                self.main.set_disk_used_ratio(0.0);
            }
        }

        for transfer in &batch.transfers {
            if let Some(entry) = self.progress_windows.get_mut(&transfer.id) {
                populate_progress_window_with_unit(
                    &entry.models,
                    &entry.window,
                    transfer,
                    !entry.speed_dirty,
                    self.speed_unit_bits,
                );
                if transfer.kind == TransferKind::Torrent && !entry.window.get_show_details() {
                    entry
                        .window
                        .set_peers_summary_text(format!("Live: {}", transfer.active_peers).into());
                }
                entry.snapshot = transfer.clone();
            }
            if let Some(entry) = self.complete_windows.get_mut(&transfer.id) {
                populate_complete_window(&entry.window, transfer);
                entry.snapshot = transfer.clone();
            }
        }

        let visible_ids: HashSet<_> = batch
            .transfers
            .iter()
            .map(|transfer| transfer.id.as_str())
            .collect();
        self.torrent_files
            .retain(|id, _| visible_ids.contains(id.as_str()));
        self.torrent_file_selections
            .retain(|id, _| visible_ids.contains(id.as_str()));
        self.torrent_file_priorities
            .retain(|id, _| visible_ids.contains(id.as_str()));
        self.torrent_padding_files
            .retain(|id, _| visible_ids.contains(id.as_str()));
        self.torrent_peers.retain(|id, _| {
            visible_ids.contains(id.as_str()) || self.progress_windows.contains_key(id)
        });
        let remove_id = self.main.get_remove_confirm_id();
        if self.main.get_remove_confirm_open()
            && !remove_id.is_empty()
            && !visible_ids.contains(remove_id.as_str())
            && !self.progress_windows.contains_key(remove_id.as_str())
            && !self.complete_windows.contains_key(remove_id.as_str())
        {
            self.main.set_remove_confirm_open(false);
        }
        self.last_batch = Some(batch);
        self.refresh_views();
        self.sync_mini_mode();
    }

    fn poll_torrent_files(&mut self, id: String) {
        let Some(app) = self.app.clone() else { return };
        if self.torrent_file_apply_pending.contains(&id)
            || self.torrent_files_pending.contains_key(&id)
        {
            return;
        }
        let requested_at = Instant::now();
        self.torrent_files_pending.insert(id.clone(), requested_at);
        self.runtime.spawn(async move {
            let result = app.list_torrent_file_snapshots(&id).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if ctrl.torrent_files_pending.get(&id) != Some(&requested_at) {
                        return;
                    }
                    ctrl.torrent_files_pending.remove(&id);
                    if ctrl.transfer(&id).is_none() {
                        return;
                    }
                    // A failed poll while metadata is resolving preserves the last successful list.
                    match result {
                        Ok(snapshots) => {
                            let padding = ctrl.torrent_padding_files.get(&id);
                            let mut files = Vec::with_capacity(snapshots.len());
                            let mut priorities = HashMap::with_capacity(snapshots.len());
                            for snap in snapshots {
                                if padding.is_some_and(|set| set.contains(&snap.index)) {
                                    continue;
                                }
                                priorities.insert(snap.index, snap.priority);
                                files.push(TorrentFileEntry {
                                    index: snap.index,
                                    relative_path: snap.relative_path,
                                    size_bytes: snap.size_bytes,
                                    downloaded_bytes: snap.downloaded_bytes,
                                    selected: snap.selected,
                                });
                            }
                            ctrl.torrent_file_priorities.insert(id.clone(), priorities);
                            ctrl.torrent_files.insert(id.clone(), files);
                            if ctrl.selection.selected_id.as_deref() == Some(&id) {
                                ctrl.refresh_inspector_files();
                            }
                        }
                        Err(_) => {
                            ctrl.torrent_files.entry(id).or_default();
                        }
                    }
                });
            });
        });
    }

    fn poll_torrent_details(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let mut ids = HashSet::new();
        if let Some(id) = self.selection.selected_id.clone() {
            if self
                .transfer(&id)
                .is_some_and(|t| t.kind == TransferKind::Torrent)
            {
                self.poll_torrent_files(id.clone());
                ids.insert(id);
            }
        }
        ids.extend(
            self.progress_windows
                .iter()
                .filter(|(_, entry)| {
                    entry.window.get_is_torrent() && entry.window.get_show_details()
                })
                .map(|(id, _)| id.clone()),
        );
        for id in ids {
            if !self.torrent_peers_pending.insert(id.clone()) {
                continue;
            }
            let load_upload_limit = self.selection.selected_id.as_deref() == Some(&id)
                && !self.main.get_torrent_upload_limit_loaded();
            let app = app.clone();
            self.runtime.spawn(async move {
                let result = app.get_torrent_peers(&id).await;
                let upload_limit = if load_upload_limit {
                    app.torrent_upload_limit(&id).await.ok()
                } else {
                    None
                };
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.torrent_peers_pending.remove(&id);
                        if let Ok(summary) = result {
                            if let Some(entry) = ctrl.progress_windows.get(&id) {
                                entry.models.update_peers_with_unit(
                                    &entry.window,
                                    &summary,
                                    ctrl.speed_unit_bits,
                                );
                            }
                            if ctrl.transfer(&id).is_some() {
                                ctrl.torrent_peers.insert(id.clone(), summary);
                                if ctrl.selection.selected_id.as_deref() == Some(&id) {
                                    ctrl.models.update_inspector_peers_with_unit(
                                        ctrl.torrent_peers.get(&id),
                                        ctrl.speed_unit_bits,
                                    );
                                    ctrl.refresh_inspector();
                                }
                            }
                        }
                        if let Some(limit) = upload_limit {
                            if ctrl.selection.selected_id.as_deref() == Some(&id)
                                && !ctrl.main.get_torrent_upload_limit_loaded()
                            {
                                ctrl.main
                                    .set_torrent_upload_limit_input(format_upload_kib(limit));
                                ctrl.main.set_torrent_upload_limit_loaded(true);
                            }
                        }
                    });
                });
            });
        }
    }

    fn close_add_dialog(&mut self) {
        self.clear_add_probe_ui();
        self.add_state = AddDialogRuntime {
            generation: self.add_state.generation.wrapping_add(1),
            ..AddDialogRuntime::default()
        };
        self.main.set_add_open(false);
        self.main.set_add_submitting(false);
        match self.pending_picker_requests.pop_front() {
            Some(PickerRequest::Source(event)) => self.open_add_dialog_with_seed(event),
            Some(PickerRequest::BatchText(text)) => self.open_batch_text(text),
            None => {}
        }
        if let Some(app) = &self.app {
            if let Err(error) = app.flush_picker() {
                tracing::debug!(%error, "could not deliver queued download dialogs");
            }
        }
    }

    fn import_metalink(&self) {
        if !self.main.get_add_open() || self.main.get_add_submitting() || self.app.is_none() {
            return;
        }
        let generation = self.add_state.generation;
        let owner = hwnd_of(self.main.window());
        self.main.set_add_submitting(true);
        self.main.set_add_error_text("".into());
        std::thread::spawn(move || {
            let picked = win32::pick_metalink_file(owner);
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.main.get_add_open() || ctrl.add_state.generation != generation {
                        return;
                    }
                    let Some((path, app)) = picked.zip(ctrl.app.clone()) else {
                        ctrl.main.set_add_submitting(false);
                        return;
                    };
                    let save_dir = optional_text(&ctrl.main.get_add_save_dir());
                    let queue_id = ctrl
                        .queues
                        .get(ctrl.main.get_add_queue_index().max(0) as usize)
                        .map(|queue| queue.id.clone());
                    ctrl.runtime.spawn(async move {
                        let result = async {
                            let entries = app.parse_metalink_file(Path::new(&path)).await?;
                            app.enqueue_metalink_entries(entries, save_dir, queue_id)
                                .await
                        }
                        .await;
                        let _ = slint::invoke_from_event_loop(move || {
                            with_controller(|ctrl| {
                                if !ctrl.main.get_add_open()
                                    || ctrl.add_state.generation != generation
                                {
                                    return;
                                }
                                if let Ok(ids) = &result {
                                    ctrl.show_toast(
                                        format!("Queued {} Metalink files.", ids.len()),
                                        false,
                                    );
                                }
                                ctrl.finish_add_submission(generation, result.map(|_| ()));
                            });
                        });
                    });
                });
            });
        });
    }

    fn open_site_grabber(&mut self) {
        if self.app.is_none() || self.main.get_grabber_open() {
            return;
        }
        self.grabber_session_id = self.grabber_session_id.wrapping_add(1);
        self.main.set_grabber_target_url("".into());
        self.main.set_grabber_depth_index(1);
        self.main.set_grabber_hide_pages(true);
        self.main.set_grabber_hide_images(false);
        self.grabber_scanned.clear();
        self.main.set_grabber_same_origin_only(true);
        self.main.set_grabber_extensions("".into());
        self.main.set_grabber_include_pattern("".into());
        self.main.set_grabber_exclude_pattern("".into());
        self.main.set_grabber_scanning(false);
        self.main.set_grabber_enqueuing(false);
        self.main.set_grabber_error_text("".into());
        self.main.set_grabber_scanned_count_text("".into());
        self.grabber_items_model.set_vec(Vec::new());
        self.main
            .set_grabber_items(self.grabber_items_model.clone().into());
        self.main.set_grabber_open(true);
        self.refresh_grabber_rows();
    }

    fn clear_site_grabber(&mut self) {
        if self.main.get_grabber_scanning() || self.main.get_grabber_enqueuing() {
            return;
        }
        self.grabber_scanned.clear();
        self.grabber_visible.clear();
        self.main.set_grabber_scanned_count_text("".into());
        self.main.set_grabber_error_text("".into());
        if let Some(app) = &self.app {
            app.clear_grabber_inbox();
        }
        self.refresh_grabber_rows();
    }

    fn close_site_grabber(&mut self) {
        self.main.set_grabber_open(false);
        self.grabber_visible.clear();
        if let Some(scan) = self.grabber_scan.take() {
            scan.abort();
        }
    }

    fn grabber_session_is_open(&self, session: u64) -> bool {
        self.main.get_grabber_open() && self.grabber_session_id == session
    }

    fn scan_site_grabber(&mut self) {
        let Some(app) = self.app.clone() else { return };
        if !self.main.get_grabber_open()
            || self.main.get_grabber_scanning()
            || self.main.get_grabber_enqueuing()
        {
            return;
        }
        let source = self.main.get_grabber_target_url().trim().to_owned();
        let links = crate::grabber::pasted_links(&source);
        if !links.is_empty() {
            app.receive_grabber_links(links);
            return;
        }
        let request = SiteGrabRequest {
            url: source,
            max_depth: self.main.get_grabber_depth_index().clamp(0, 10) as u8,
            same_origin_only: self.main.get_grabber_same_origin_only(),
            extensions: view_model::split_list(&self.main.get_grabber_extensions()),
            include_pattern: self.main.get_grabber_include_pattern().trim().to_owned(),
            exclude_pattern: self.main.get_grabber_exclude_pattern().trim().to_owned(),
        };
        if request.url.is_empty() {
            return;
        }
        self.main.set_grabber_scanning(true);
        self.main.set_grabber_error_text("".into());
        self.main.set_grabber_scanned_count_text("".into());
        self.grabber_scanned.clear();
        self.refresh_grabber_rows();
        let session = self.grabber_session_id;
        self.grabber_scan = Some(self.runtime.spawn(async move {
            let result = app.grab_site_urls(request).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.grabber_session_is_open(session) {
                        return;
                    }
                    ctrl.grabber_scan = None;
                    ctrl.main.set_grabber_scanning(false);
                    match result {
                        Ok(result) => {
                            ctrl.main.set_grabber_scanned_count_text(
                                format!(
                                    "{} {} scanned · {} links found{}",
                                    result.scanned_pages,
                                    if result.scanned_pages == 1 {
                                        "page"
                                    } else {
                                        "pages"
                                    },
                                    result.items.len(),
                                    if result.truncated {
                                        " (listing truncated)"
                                    } else {
                                        ""
                                    },
                                )
                                .into(),
                            );
                            ctrl.grabber_scanned = result.items;
                            ctrl.refresh_grabber_rows();
                        }
                        Err(error) => ctrl.main.set_grabber_error_text(error.into()),
                    }
                });
            });
        }));
    }

    fn import_grabber_links(&mut self) {
        let Some(app) = self.app.clone() else {
            return;
        };
        let Some(path) = win32::pick_text_import_file(hwnd_of(self.main.window())) else {
            return;
        };
        self.runtime.spawn(async move {
            let imported = tokio::task::spawn_blocking(move || {
                crate::grabber::read_batch_file(Path::new(&path))
                    .map(|text| crate::grabber::import_links(&text, false))
            })
            .await;
            match imported {
                Ok(Ok(links)) if !links.is_empty() => app.receive_grabber_links(links),
                result => {
                    let error = result
                        .ok()
                        .and_then(Result::err)
                        .unwrap_or_else(|| "No supported links found.".into());
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| {
                            ctrl.main.set_grabber_error_text(error.into());
                        })
                    });
                }
            }
        });
    }

    fn refresh_grabber_rows(&mut self) {
        let Some(app) = &self.app else {
            return;
        };
        if !self.main.get_grabber_open() || self.main.get_grabber_enqueuing() {
            return;
        }
        let rows = app
            .grabber_rows()
            .into_iter()
            .chain(self.grabber_scanned.iter().cloned())
            .collect::<Vec<_>>();
        let row_urls: Vec<String> = rows.iter().map(|item| item.url.clone()).collect();
        let mut existing = app.existing_grabber_urls(&row_urls);
        if let Some(batch) = &self.last_batch {
            existing.extend(batch.transfers.iter().map(|item| item.source_url.clone()));
        }
        let prior = self
            .grabber_items_model
            .iter()
            .map(|row| (row.url.to_string(), row.checked))
            .collect::<HashMap<_, _>>();
        let mut rows = crate::grabber::filtered(
            rows,
            &existing,
            self.main.get_grabber_hide_pages(),
            self.main.get_grabber_hide_images(),
        );
        rows.sort_by(|a, b| a.package.cmp(&b.package));
        self.grabber_visible = rows
            .iter()
            .map(|item| (item.url.clone(), item.clone()))
            .collect();
        self.grabber_items_model.set_vec(
            rows.into_iter()
                .map(|item| {
                    let mut row = view_model::site_grab_row(item);
                    row.checked =
                        row.checked && prior.get(row.url.as_str()).copied().unwrap_or(true);
                    row
                })
                .collect::<Vec<_>>(),
        );
        self.update_grabber_selection_count();
    }

    fn update_grabber_selection_count(&self) {
        let count = self
            .grabber_items_model
            .iter()
            .filter(|row| row.checked)
            .count();
        self.main.set_grabber_selected_count(count as i32);
    }

    fn enqueue_grabber_selection(&mut self) {
        let Some(app) = self.app.clone() else { return };
        if !self.main.get_grabber_open()
            || self.main.get_grabber_scanning()
            || self.main.get_grabber_enqueuing()
        {
            return;
        }
        let selected: Vec<_> = self
            .grabber_items_model
            .iter()
            .enumerate()
            .filter(|(_, row)| row.checked)
            .filter_map(|(_, row)| self.grabber_visible.get(row.url.as_str()).cloned())
            .filter(|item| item.kind != "Already in list")
            .collect();
        if selected.is_empty() {
            return;
        }
        self.main.set_grabber_enqueuing(true);
        self.main.set_grabber_error_text("".into());
        let session = self.grabber_session_id;
        self.runtime.spawn(async move {
            let mut queued = Vec::new();
            let mut failed_count = 0usize;
            let mut first_error: Option<String> = None;
            for item in selected {
                let url = item.url.clone();
                match app.queue_grabber_item(item).await {
                    Ok(_) => queued.push(url),
                    Err(error) => {
                        failed_count += 1;
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.grabber_session_is_open(session) {
                        return;
                    }
                    ctrl.main.set_grabber_enqueuing(false);
                    if failed_count > 0 {
                        let detail = first_error.unwrap_or_else(|| "Unknown error".into());
                        ctrl.main.set_grabber_error_text(
                            format!(
                                "Queued {} {}, {} failed: {detail}",
                                queued.len(),
                                if queued.len() == 1 { "file" } else { "files" },
                                failed_count,
                            )
                            .into(),
                        );
                        ctrl.grabber_scanned
                            .retain(|item| !queued.contains(&item.url));
                        ctrl.refresh_grabber_rows();
                    } else {
                        ctrl.show_toast(
                            format!(
                                "Queued {} {} from Link Grabber.",
                                queued.len(),
                                if queued.len() == 1 { "file" } else { "files" },
                            ),
                            false,
                        );
                        ctrl.close_site_grabber();
                    }
                });
            });
        });
    }

    fn queue_picker_request(&mut self, request: PickerRequest) {
        if self.pending_picker_requests.len() < MAX_PENDING_PICKER_REQUESTS {
            self.pending_picker_requests.push_back(request);
            let waiting = self.pending_picker_requests.len();
            self.show_toast(
                format!("Queued download dialog request ({waiting} waiting)"),
                false,
            );
        } else {
            self.show_toast("The download dialog queue is full.", true);
        }
    }

    fn open_batch_text(&mut self, text: String) {
        if self.main.get_add_open() {
            self.show_main_window();
            self.queue_picker_request(PickerRequest::BatchText(text));
            return;
        }
        self.open_add_dialog_with_seed(OpenPickerEvent {
            url: None,
            headers: HashMap::new(),
        });
        self.main.set_add_tab(4);
        self.set_batch_text(text.into());
    }

    fn set_batch_text(&self, text: SharedString) {
        self.main
            .set_add_batch_url_count(batch_url_count(&text) as i32);
        self.main.set_add_batch_text(text);
        self.main.set_add_error_text("".into());
    }

    fn handle_dropped_file(&mut self, path: PathBuf) {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        if extension.eq_ignore_ascii_case("torrent") {
            if let Some(source) = path.to_str() {
                self.open_add_dialog_with_seed(OpenPickerEvent {
                    url: Some(source.to_owned()),
                    headers: HashMap::new(),
                });
            } else {
                self.show_main_window();
                self.show_toast(
                    "The torrent file path contains unsupported characters.",
                    true,
                );
            }
        } else if extension.eq_ignore_ascii_case("url") {
            match crate::transfer_backup::parse_url_shortcut_file(&path) {
                Ok(url) => {
                    self.open_add_dialog_with_seed(OpenPickerEvent {
                        url: Some(url),
                        headers: HashMap::new(),
                    });
                }
                Err(err) => {
                    self.show_main_window();
                    self.show_toast(format!("Invalid .url shortcut: {err}"), true);
                }
            }
        } else if extension.eq_ignore_ascii_case("sspart") {
            let Some(app) = self.app.clone() else { return };
            self.runtime.spawn(async move {
                let res = app.import_transfer_sspart(&path, None).await;
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| match res {
                        Ok(_) => {
                            ctrl.show_toast("Imported unfinished .sspart transfer (paused)", false)
                        }
                        Err(e) => ctrl.show_toast(format!("Could not import .sspart: {e}"), true),
                    });
                });
            });
        } else if extension.eq_ignore_ascii_case("txt") || extension.eq_ignore_ascii_case("ef2") {
            self.import_batch_file(Some(path));
        } else {
            self.show_main_window();
            self.show_toast(
                "Drop a .torrent, .url, .sspart, .txt, or .ef2 file to add downloads.",
                false,
            );
        }
    }

    fn import_batch_file(&self, dropped: Option<PathBuf>) {
        let generation = self.add_state.generation;
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn_blocking(move || {
            let import_into_open_dialog = dropped.is_none();
            let Some(path) =
                dropped.or_else(|| win32::pick_text_import_file(owner).map(PathBuf::from))
            else {
                return;
            };
            let result = crate::grabber::read_batch_file(&path);
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if import_into_open_dialog
                        && (!ctrl.main.get_add_open()
                            || ctrl.main.get_add_submitting()
                            || ctrl.add_state.generation != generation
                            || ctrl.main.get_add_tab() != 4)
                    {
                        return;
                    }
                    match result {
                        Ok(text) if import_into_open_dialog => ctrl.set_batch_text(text.into()),
                        Ok(text) => ctrl.open_batch_text(text),
                        Err(error) => {
                            ctrl.show_main_window();
                            ctrl.show_toast(error, true);
                        }
                    }
                })
            });
        });
    }

    fn category_at(&self, index: i32) -> Option<String> {
        index
            .checked_sub(1)
            .and_then(|index| self.categories.get(index as usize))
            .map(|category| category.id.clone())
    }

    fn submit_batch_urls(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let raw = self.main.get_add_batch_text().to_string();
        if self.main.get_add_batch_url_count() == 0 {
            self.main
                .set_add_error_text("Enter at least one URL or magnet link.".into());
            return;
        }
        let folder = self.main.get_add_batch_save_dir().trim().to_owned();
        let category = self.category_at(self.main.get_add_batch_category_index());
        let paused = self.main.get_add_batch_start_paused();
        let generation = self.add_state.generation;
        self.main.set_add_submitting(true);
        self.main.set_add_error_text("".into());
        self.runtime.spawn(async move {
            let result = app
                .add_batch_urls(
                    &raw,
                    (!folder.is_empty()).then_some(folder),
                    category,
                    paused,
                )
                .await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match result {
                    Ok(summary) => {
                        ctrl.show_toast(
                            format!(
                                "Added {} downloads, skipped {}",
                                summary.added, summary.skipped
                            ),
                            summary.added == 0,
                        );
                        if ctrl.add_state.generation == generation {
                            if summary.added > 0 {
                                ctrl.finish_add_submission(generation, Ok(()));
                            } else {
                                let error = summary
                                    .errors
                                    .into_iter()
                                    .next()
                                    .unwrap_or_else(|| "No downloads were added.".into());
                                ctrl.finish_add_submission(generation, Err(error));
                            }
                        }
                    }
                    Err(error) => ctrl.finish_add_submission(generation, Err(error)),
                })
            });
        });
    }

    fn open_add_dialog_with_seed(&mut self, event: OpenPickerEvent) {
        if self.main.get_add_open() {
            self.show_main_window();
            if event.url.is_some()
                && event.url.as_deref() != Some(self.main.get_add_source_text().as_str())
            {
                self.queue_picker_request(PickerRequest::Source(event));
            }
            return;
        }
        self.close_settings_dialog();
        self.close_site_grabber();
        self.main.set_create_torrent_open(false);
        self.main.set_palette_open(false);
        self.main.set_refresh_open(false);
        self.main.set_verify_open(false);
        self.main.set_remove_confirm_open(false);
        self.main.set_context_menu_open(false);
        self.main.set_speed_popover_open(false);
        self.main.set_add_tab(0);
        self.set_batch_text("".into());
        self.main.set_add_batch_save_dir("".into());
        self.main.set_add_batch_category_index(0);
        self.main.set_add_batch_start_paused(false);
        let default_queue_idx = self
            .queues
            .iter()
            .position(|q| q.id == "default")
            .unwrap_or(0) as i32;
        self.main.set_add_queue_index(default_queue_idx);
        self.main.set_add_torrent_start_paused(false);
        self.main.set_add_filename_override("".into());
        self.main.set_add_expected_sha256("".into());
        self.main.set_add_mirror_urls_text("".into());
        let media_defaults = self
            .app
            .as_ref()
            .map(|app| app.settings().media_power)
            .unwrap_or_default();
        self.main
            .set_add_embed_chapters(media_defaults.embed_chapters);
        self.main
            .set_add_embed_cover(media_defaults.embed_thumbnail);
        self.main.set_add_torrent_prioritize_edges(true);
        self.main.set_add_media_clip_start("".into());
        self.main.set_add_media_clip_end("".into());
        self.main.set_add_media_split_chapters(false);
        self.main.set_add_media_sponsorblock_text("".into());

        if let Some(app) = &self.app {
            let s = app.settings();
            self.main
                .set_add_save_dir(display_path(&s.default_download_dir).into());
            let idx = match s.default_connections {
                24..=32 => 0,
                12..=23 => 1,
                6..=11 => 2,
                _ => 3,
            };
            self.main.set_add_threads_index(idx);
        }

        if let Some(url) = event.url {
            if let Some(origin) = url_origin(&url) {
                self.add_state.seeded_origin = Some(origin);
                self.add_state.seeded_headers = event.headers;
            }
            self.main.set_add_source_text(url.clone().into());
            self.update_add_source_classification(&url);
        } else {
            self.main.set_add_source_text("".into());
            self.update_add_source_classification("");
        }
        self.add_state.source = self.main.get_add_source_text().to_string();
        self.main.set_add_open(true);
        self.show_main_window();
        let source = self.main.get_add_source_text();
        if is_torrent_input(&source) {
            self.trigger_torrent_preview();
        } else if self.add_state.video_in_playlist_urls.is_none() && should_auto_probe(&source) {
            self.trigger_probe(None);
        }
    }

    fn clear_add_probe_ui(&mut self) {
        self.cancel_torrent_preview();
        if let Some(cancel) = self.add_state.media_probe_cancel.take() {
            cancel.cancel();
        }
        self.add_state.torrent_preview = None;
        self.add_state.torrent_preview_token = None;
        self.add_state.checked_preview_files.clear();
        self.main.set_has_torrent_preview(false);
        self.main.set_add_torrent_preview_filter("".into());
        sync_vec_model_by(&self.torrent_preview_files_model, Vec::new(), PartialEq::eq);
        self.add_state.probe = None;
        self.add_state.selected_format_id = None;
        self.add_state.checked_playlist.clear();
        self.add_state.whole_playlist = false;
        self.add_state.playlist_page_start = 1;
        self.add_state.playlist_page_probe = None;
        if let Some(cancel) = self.add_state.playlist_page_cancel.take() {
            cancel.cancel();
        }
        self.main.set_add_whole_playlist(false);
        self.main.set_add_playlist_page_loading(false);
        self.add_state.checked_subtitles.clear();
        self.main.set_add_probing(false);
        self.main.set_add_error_text("".into());
        self.main.set_add_has_probe(false);
        self.main.set_add_has_probe_thumbnail(false);
        self.main.set_add_probe_thumbnail(slint::Image::default());
        self.main.set_add_is_playlist(false);
        self.main.set_add_playlist_quality_index(0);
        self.main.set_add_playlist_filter("".into());
        self.main.set_add_playlist_video_numbers("".into());
        self.main
            .set_add_audio_languages(ModelRc::from(Rc::new(VecModel::from(vec![
                SharedString::from("Default audio"),
            ]))));
        self.main.set_add_audio_language_index(0);
        self.main.set_add_format_options(ModelRc::default());
        self.main.set_add_subtitles(ModelRc::default());
        self.main.set_add_playlist_items(ModelRc::default());
    }

    fn handle_add_source_changed(&mut self, source: &str) {
        if self.add_state.source == source {
            return;
        }
        self.add_state.source = source.to_owned();
        self.main.set_add_force_direct_http(false);
        self.add_state.generation = self.add_state.generation.wrapping_add(1);
        self.clear_add_probe_ui();
        if should_clear_seeded_headers(self.add_state.seeded_origin.as_deref(), source) {
            self.add_state.seeded_headers.clear();
            self.add_state.seeded_origin = None;
        }
        self.update_add_source_classification(source);
        if should_auto_preview(source) {
            self.trigger_torrent_preview();
        }
    }

    fn update_add_source_classification(&mut self, source: &str) {
        self.add_state.video_in_playlist_urls =
            slipstream_media::classify_video_in_playlist_url(source);
        self.main
            .set_add_video_in_playlist_prompt(self.add_state.video_in_playlist_urls.is_some());
        self.main
            .set_add_can_load_playlist(can_load_full_playlist(source));
        self.main
            .set_add_can_preview_zip(view_model::is_remote_zip(source));
        let torrent = is_torrent_input(source);
        if torrent {
            self.main.set_add_tab(3);
        } else if self.main.get_add_is_torrent_input() {
            self.main.set_add_tab(0);
        }
        self.main.set_add_is_torrent_input(torrent);
        let batch_n = wildcard_batch(source).map_or(0, |urls| urls.len());
        self.main.set_add_batch_preview_count(batch_n as i32);
        let direct = !torrent && batch_n == 0 && looks_like_direct_file_url(source);
        self.main.set_add_is_direct_http(direct);
        let hint = if torrent {
            "BitTorrent engine"
        } else if batch_n > 0 {
            "Wildcard parallel batch"
        } else if direct {
            "Direct HTTP · 16 threads"
        } else {
            "16 HTTP threads"
        };
        self.main.set_add_footer_hint(hint.into());
    }

    fn choose_video_in_playlist(&mut self, whole_playlist: bool) {
        let Some((single_url, playlist_url)) = self.add_state.video_in_playlist_urls.take() else {
            return;
        };
        let chosen = if whole_playlist {
            playlist_url
        } else {
            single_url
        };
        self.main.set_add_video_in_playlist_prompt(false);
        self.add_state.source = chosen.clone();
        self.add_state.generation = self.add_state.generation.wrapping_add(1);
        self.main.set_add_source_text(chosen.clone().into());
        self.clear_add_probe_ui();
        self.update_add_source_classification(&chosen);
        self.add_state.video_in_playlist_urls = None;
        self.main.set_add_video_in_playlist_prompt(false);
        self.trigger_probe(Some(whole_playlist));
    }

    fn open_confirm_dialog(&mut self, pending_id: &str) {
        let Some(app) = &self.app else { return };
        let Ok(preview) = app.get_pending_download(pending_id) else {
            return;
        };
        let settings = app.settings();
        if let Some(existing) = self.confirm_windows.get(pending_id) {
            let win = existing.window.clone_strong();
            let cascade = existing.cascade;
            if win.window().is_visible() {
                activate_existing_dialog(win.window());
            } else {
                let saved = self.saved_dialog_position("confirm");
                let _ = win.show();
                foreground_dialog_at(win.window(), saved, cascade);
            }
            return;
        }
        let Ok(win) = DownloadConfirmWindow::new() else {
            return;
        };
        set_win_theme!(&win, self.is_light, self.is_mono);
        if self.confirm_windows.is_empty() {
            self.confirm_cascade_counter = 0;
        }
        let cascade = self.confirm_cascade_counter;
        self.confirm_cascade_counter = self.confirm_cascade_counter.wrapping_add(1);

        let cat_idx = settings
            .categories
            .iter()
            .position(|c| c.id == preview.suggested_category_id)
            .unwrap_or(0);
        let cat_id = settings
            .categories
            .get(cat_idx)
            .map(|c| c.id.clone())
            .unwrap_or_else(|| "general".into());
        let save_dir = preview.suggested_save_dir.clone();
        let filename = preview.filename.clone();
        let zip_url = app
            .get_pending_download_url(pending_id)
            .unwrap_or_else(|_| preview.url.clone());
        win.set_can_preview_zip(view_model::is_remote_zip(&zip_url));
        win.on_preview_zip_clicked(move || {
            with_controller(|ctrl| ctrl.preview_remote_zip(zip_url.clone()));
        });
        populate_confirm_preview(&win, &preview, &settings, &save_dir, &filename, cat_idx);

        let pid = pending_id.to_owned();
        let w_weak = win.as_weak();
        let drag_armed = Arc::new(AtomicBool::new(false));
        let drag_armed_cb = drag_armed.clone();
        win.on_start_drag(move || {
            if let Some(w) = w_weak.upgrade() {
                drag_armed_cb.store(true, Ordering::Relaxed);
                drag_slint_window(w.window());
            }
        });
        wire_remember_moved_position(&win, "confirm", cascade, drag_armed, false);

        let w_weak = win.as_weak();
        win.on_minimize_window(move || {
            if let Some(w) = w_weak.upgrade() {
                w.window().with_winit_window(|ww| ww.set_minimized(true));
            }
        });

        let pid_cancel = pid.clone();
        win.on_cancel_clicked(move || {
            with_controller(|ctrl| {
                if let Some(app) = &ctrl.app {
                    app.cancel_pending_download(&pid_cancel);
                } else {
                    ctrl.close_confirm_dialog(&pid_cancel);
                }
            });
        });

        let pid_close = pid.clone();
        win.window().on_close_requested(move || {
            let mut keep_open = false;
            with_controller(|ctrl| {
                if ctrl
                    .confirm_windows
                    .get(&pid_close)
                    .is_some_and(|e| e.submitting)
                {
                    keep_open = true;
                    return;
                }
                if let Some(app) = &ctrl.app {
                    app.cancel_pending_download(&pid_close);
                }
                if let Some(entry) = ctrl.confirm_windows.remove(&pid_close) {
                    ctrl.remember_dialog_position("confirm", entry.window.window(), entry.cascade);
                }
            });
            if keep_open {
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                slint::CloseRequestResponse::HideWindow
            }
        });

        let pid_dup = pid.clone();
        win.on_duplicate_ok_clicked(move || {
            with_controller(|ctrl| ctrl.handle_duplicate_ok(&pid_dup));
        });

        let pid_cat = pid.clone();
        win.on_category_selected(move |idx| {
            with_controller(|ctrl| ctrl.handle_confirm_category_changed(&pid_cat, idx as usize));
        });

        let pid_add = pid.clone();
        win.on_add_category_toggled(move || {
            with_controller(|ctrl| {
                if let Some(entry) = ctrl.confirm_windows.get(&pid_add) {
                    let cur = entry.window.get_creating_category();
                    entry.window.set_creating_category(!cur);
                }
            });
        });

        let pid_new_cat = pid.clone();
        win.on_save_new_category_clicked(move |name, exts| {
            with_controller(|ctrl| {
                ctrl.handle_create_category(&pid_new_cat, name.into(), exts.into())
            });
        });

        let pid_browse = pid.clone();
        win.on_browse_dir_clicked(move || {
            let mut owner_opt = None;
            let mut cur_opt = None;
            with_controller(|ctrl| {
                if let Some(entry) = ctrl.confirm_windows.get(&pid_browse) {
                    owner_opt = Some(hwnd_of(entry.window.window()));
                    cur_opt = Some(entry.window.get_save_dir().to_string());
                }
            });
            if let (Some(owner), Some(cur)) = (owner_opt, cur_opt) {
                let pid_back = pid_browse.clone();
                std::thread::spawn(move || {
                    if let Ok(Some(chosen)) = win32::pick_download_folder(owner, Some(cur)) {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_controller(|ctrl| {
                                if let Some(entry) = ctrl.confirm_windows.get(&pid_back) {
                                    let chosen = display_path(&chosen);
                                    entry.window.set_save_dir(chosen.clone().into());
                                    entry.window.set_resolved_dir_hint(chosen.into());
                                }
                            });
                        });
                    }
                });
            }
        });

        let pid_later = pid.clone();
        win.on_download_later_clicked(move || {
            with_controller(|ctrl| ctrl.submit_confirm(&pid_later, false));
        });

        let pid_start = pid.clone();
        win.on_start_download_clicked(move || {
            with_controller(|ctrl| ctrl.submit_confirm(&pid_start, true));
        });

        let saved = self.saved_dialog_position("confirm");
        let _ = win.show();
        foreground_dialog_at(win.window(), saved, cascade);

        self.confirm_windows.insert(
            pending_id.to_owned(),
            ConfirmWindowState {
                window: win,
                cascade,
                selected_category_id: cat_id,
                overwrite_existing: false,
                submitting: false,
            },
        );
    }

    fn close_confirm_dialog(&mut self, pending_id: &str) {
        if let Some(entry) = self.confirm_windows.remove(pending_id) {
            self.remember_dialog_position("confirm", entry.window.window(), entry.cascade);
            let _ = entry.window.hide();
        }
    }

    fn handle_duplicate_ok(&mut self, pending_id: &str) {
        let Some(entry) = self.confirm_windows.get_mut(pending_id) else {
            return;
        };
        let choice = entry.window.get_duplicate_choice();
        match choice {
            0 => {
                // Numbered filename
                let dir = PathBuf::from(entry.window.get_save_dir().to_string());
                let cur_name = entry.window.get_filename().to_string();
                let next_name = next_numbered_filename(&dir, &cur_name);
                entry.overwrite_existing = false;
                entry.window.set_filename(next_name.into());
                entry.window.set_is_duplicate_view(false);
            }
            1 => {
                // Overwrite
                entry.overwrite_existing = true;
                entry.window.set_is_duplicate_view(false);
            }
            _ => {
                // Resume or show complete dialog
                let Some(app) = &self.app else { return };
                entry.submitting = true;
                entry.window.set_submitting(true);
                entry.window.set_error_text("".into());
                let app_c = app.clone();
                let pid = pending_id.to_owned();
                self.runtime.spawn(async move {
                    let res = app_c.resolve_duplicate_existing(&pid).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| match res {
                            Ok(_) => {
                                if let Some(e) = ctrl.confirm_windows.get_mut(&pid) {
                                    e.submitting = false;
                                }
                                ctrl.close_confirm_dialog(&pid);
                            }
                            Err(err) => {
                                if let Some(e) = ctrl.confirm_windows.get_mut(&pid) {
                                    e.submitting = false;
                                    e.window.set_submitting(false);
                                    e.window.set_error_text(err.into());
                                }
                            }
                        });
                    });
                });
            }
        }
    }

    fn handle_confirm_category_changed(&mut self, pending_id: &str, idx: usize) {
        let Some(app) = &self.app else { return };
        let settings = app.settings();
        if let Some(cat) = settings.categories.get(idx) {
            let resolved = resolve_category_dir(&settings, &cat.id);
            let dir_str = display_path(&resolved.to_string_lossy());
            if let Some(entry) = self.confirm_windows.get_mut(pending_id) {
                entry.selected_category_id = cat.id.clone();
                entry.window.set_category_index(idx as i32);
                entry.window.set_category_label(cat.name.clone().into());
                entry.window.set_save_dir(dir_str.clone().into());
                entry.window.set_resolved_dir_hint(dir_str.into());
            }
        }
    }

    fn handle_create_category(&mut self, pending_id: &str, name: String, exts_raw: String) {
        let Some(app) = &self.app else { return };
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            if let Some(e) = self.confirm_windows.get(pending_id) {
                e.window.set_error_text("Enter a category name.".into());
            }
            return;
        }
        let exts: Vec<String> = exts_raw
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let save_dir = self
            .confirm_windows
            .get(pending_id)
            .map(|e| e.window.get_save_dir().to_string())
            .filter(|s| !s.trim().is_empty());

        let app_c = app.clone();
        let pid = pending_id.to_owned();
        self.runtime.spawn(async move {
            let res = app_c.add_download_category(trimmed, exts, save_dir).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(cat) => {
                        let settings = ctrl.app.as_ref().map(|a| a.settings()).unwrap_or_default();
                        let cat_idx = settings
                            .categories
                            .iter()
                            .position(|c| c.id == cat.id)
                            .unwrap_or(0);
                        let cat_names: Vec<SharedString> = settings
                            .categories
                            .iter()
                            .map(|c| c.name.clone().into())
                            .collect();
                        if let Some(entry) = ctrl.confirm_windows.get_mut(&pid) {
                            entry.selected_category_id = cat.id;
                            entry.window.set_category_names(ModelRc::from(Rc::new(
                                VecModel::from(cat_names),
                            )));
                            entry.window.set_category_index(cat_idx as i32);
                            entry.window.set_category_label(cat.name.into());
                            entry.window.set_creating_category(false);
                            entry.window.set_new_category_name("".into());
                            entry.window.set_new_category_extensions("".into());
                            entry.window.set_error_text("".into());
                        }
                    }
                    Err(err) => {
                        if let Some(entry) = ctrl.confirm_windows.get(&pid) {
                            entry.window.set_error_text(err.into());
                        }
                    }
                });
            });
        });
    }

    fn submit_confirm(&mut self, pending_id: &str, start_immediately: bool) {
        let Some(app) = &self.app else { return };
        let Some(entry) = self.confirm_windows.get_mut(pending_id) else {
            return;
        };
        let req = ConfirmPendingDownloadRequest {
            pending_id: pending_id.to_owned(),
            filename: entry.window.get_filename().to_string(),
            save_dir: entry.window.get_save_dir().to_string(),
            category_id: entry.selected_category_id.clone(),
            remember_category_path: entry.window.get_remember_category(),
            start_immediately,
            overwrite_existing: entry.overwrite_existing,
            description: {
                let d = entry.window.get_description().to_string();
                let trimmed = d.trim().to_owned();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            },
        };
        entry.submitting = true;
        entry.window.set_submitting(true);
        entry.window.set_error_text("".into());
        let app_c = app.clone();
        let pid = pending_id.to_owned();
        self.runtime.spawn(async move {
            let res = app_c.confirm_pending_download(req).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(_) => {
                        if let Some(entry) = ctrl.confirm_windows.get_mut(&pid) {
                            entry.submitting = false;
                        }
                        ctrl.close_confirm_dialog(&pid);
                    }
                    Err(err) => {
                        if let Some(entry) = ctrl.confirm_windows.get_mut(&pid) {
                            entry.submitting = false;
                            entry.window.set_submitting(false);
                            entry.window.set_error_text(err.into());
                        }
                    }
                });
            });
        });
    }

    fn open_transfer_dialog(&mut self, transfer_id: &str, dialog: TransferDialog) {
        match dialog {
            TransferDialog::Progress => {
                if let Some(entry) = self.progress_windows.get(transfer_id) {
                    let _ = entry.window.show();
                    activate_existing_dialog(entry.window.window());
                    return;
                }
            }
            TransferDialog::Complete => {
                if let Some(entry) = self.complete_windows.get(transfer_id) {
                    let _ = entry.window.show();
                    activate_existing_dialog(entry.window.window());
                    return;
                }
            }
            TransferDialog::AutomaticProgress => {}
        }
        if dialog == TransferDialog::Progress {
            if let Some(transfer) = self
                .last_batch
                .as_ref()
                .and_then(|batch| batch.transfers.iter().find(|t| t.id == transfer_id))
                .cloned()
            {
                self.show_transfer_dialog(dialog, transfer);
                return;
            }
        }
        let Some(app) = self.app.clone() else { return };
        let id = transfer_id.to_owned();
        if !self.pending_transfer_dialogs.insert((id.clone(), dialog)) {
            return;
        }
        self.runtime.spawn(async move {
            let result = app.get_transfer_snapshot(&id).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.pending_transfer_dialogs.remove(&(id.clone(), dialog)) {
                        return;
                    }
                    match result {
                        Ok(snapshot) => {
                            let cached = ctrl
                                .last_batch
                                .as_ref()
                                .and_then(|batch| batch.transfers.iter().find(|t| t.id == id));
                            if dialog == TransferDialog::AutomaticProgress {
                                let auto_close = app.completion_options(&id).auto_close_progress;
                                if dialog.skip_completed(
                                    snapshot.status,
                                    cached.map(|item| item.status),
                                    auto_close,
                                ) {
                                    return;
                                }
                            }
                            ctrl.show_transfer_dialog(dialog, snapshot);
                        }
                        Err(error) => {
                            ctrl.show_toast(format!("Could not load transfer: {error}"), true)
                        }
                    }
                });
            });
        });
    }

    fn show_transfer_dialog(&mut self, dialog: TransferDialog, transfer: TransferSnapshot) {
        match dialog {
            TransferDialog::Progress | TransferDialog::AutomaticProgress => {
                self.show_progress_dialog(transfer)
            }
            TransferDialog::Complete => self.show_complete_dialog(transfer),
        }
    }

    fn open_progress_dialog(&mut self, transfer_id: &str) {
        self.open_transfer_dialog(transfer_id, TransferDialog::Progress);
    }

    fn show_progress_dialog(&mut self, transfer: TransferSnapshot) {
        let transfer_id = transfer.id.as_str();
        if let Some(entry) = self.progress_windows.get_mut(transfer_id) {
            populate_progress_window_with_unit(
                &entry.models,
                &entry.window,
                &transfer,
                !entry.speed_dirty,
                self.speed_unit_bits,
            );
            entry.snapshot = transfer;
            let win = entry.window.clone_strong();
            let cascade = entry.cascade;
            if win.window().is_visible() {
                activate_existing_dialog(win.window());
            } else {
                let saved = self.saved_dialog_position("progress");
                let _ = win.show();
                foreground_dialog_at(win.window(), saved, cascade);
            }
            return;
        }
        let Ok(win) = DownloadProgressWindow::new() else {
            return;
        };
        set_win_theme!(&win, self.is_light, self.is_mono);
        if self.progress_windows.is_empty() {
            self.progress_cascade_counter = 0;
        }
        let cascade = self.progress_cascade_counter;
        self.progress_cascade_counter = self.progress_cascade_counter.wrapping_add(1);

        let models = ProgressModels::default();
        models.attach(&win);
        populate_progress_window_with_unit(&models, &win, &transfer, true, self.speed_unit_bits);
        win.set_peers_summary_text(format!("Live: {}", transfer.active_peers).into());
        if let Some(summary) = self.torrent_peers.get(transfer_id) {
            models.update_peers_with_unit(&win, summary, self.speed_unit_bits);
        }

        let tid = transfer_id.to_owned();
        let w_weak = win.as_weak();
        let drag_armed = Arc::new(AtomicBool::new(false));
        let drag_armed_cb = drag_armed.clone();
        win.on_start_drag(move || {
            if let Some(w) = w_weak.upgrade() {
                drag_armed_cb.store(true, Ordering::Relaxed);
                drag_slint_window(w.window());
            }
        });
        wire_remember_moved_position(&win, "progress", cascade, drag_armed, false);
        let w_weak = win.as_weak();
        win.on_minimize_window(move || {
            if let Some(w) = w_weak.upgrade() {
                w.window().with_winit_window(|ww| ww.set_minimized(true));
            }
        });
        let tid_close = tid.clone();
        win.on_close_clicked(move || {
            with_controller(|ctrl| ctrl.close_progress_dialog(&tid_close));
        });
        let tid_close2 = tid.clone();
        win.window().on_close_requested(move || {
            with_controller(|ctrl| {
                if let Some(entry) = ctrl.progress_windows.remove(&tid_close2) {
                    ctrl.remember_dialog_position("progress", entry.window.window(), entry.cascade);
                }
            });
            slint::CloseRequestResponse::HideWindow
        });
        let tid_toggle = tid.clone();
        win.on_toggle_pause_clicked(move || {
            with_controller(|ctrl| {
                let paused = ctrl
                    .progress_windows
                    .get(&tid_toggle)
                    .is_some_and(|e| e.window.get_is_paused() || e.window.get_is_failed());
                ctrl.toggle_transfer_pause(&tid_toggle, paused);
            });
        });
        let tid_stop = tid.clone();
        win.on_stop_transfer_clicked(move || {
            with_controller(|ctrl| ctrl.stop_transfer(&tid_stop));
        });
        let tid_keep = tid.clone();
        win.on_keep_stream_clicked(move || {
            with_controller(|ctrl| {
                let Some(app) = ctrl.app.clone() else { return };
                let id = tid_keep.clone();
                ctrl.dispatch_transfer_action("keep the stream", true, async move {
                    app.stop_and_keep_stream(&id).await
                });
            });
        });
        let tid_cancel = tid.clone();
        win.on_cancel_transfer_clicked(move || {
            with_controller(|ctrl| ctrl.request_remove_transfer(&tid_cancel));
        });
        let tid_det = tid.clone();
        win.on_toggle_details_clicked(move || {
            with_controller(|ctrl| {
                if let Some(e) = ctrl.progress_windows.get(&tid_det) {
                    let cur = e.window.get_show_details();
                    e.window.set_show_details(!cur);
                }
            });
        });
        let tid_dirty = tid.clone();
        win.on_speed_input_dirty(move || {
            with_controller(|ctrl| {
                if let Some(e) = ctrl.progress_windows.get_mut(&tid_dirty) {
                    e.speed_dirty = true;
                    e.speed_edit_revision = e.speed_edit_revision.wrapping_add(1);
                }
            });
        });
        let tid_spd = tid.clone();
        win.on_apply_speed_limit(move |enabled, val, unit| {
            with_controller(|ctrl| {
                let Some(app) = ctrl.app.clone() else { return };
                let limit = if !enabled {
                    Ok(None)
                } else {
                    parse_speed_limit_bps(&val, unit == 1)
                };
                let bps = match limit {
                    Ok(bps) => bps,
                    Err(error) => {
                        ctrl.show_main_window();
                        ctrl.show_toast(error, true);
                        return;
                    }
                };
                let Some(entry) = ctrl.progress_windows.get(&tid_spd) else {
                    return;
                };
                let revision = entry.speed_edit_revision;
                let id = tid_spd.clone();
                ctrl.runtime.spawn(async move {
                    let result = app.set_transfer_speed_limit(&id, bps).await;
                    let batch = if result.is_ok() {
                        Some(app.snapshot().await)
                    } else {
                        None
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| match result {
                            Ok(()) => {
                                if let Some(entry) = ctrl.progress_windows.get_mut(&id) {
                                    if entry.speed_edit_revision == revision {
                                        entry.speed_dirty = false;
                                    }
                                }
                                if let Some(batch) = batch {
                                    ctrl.apply_telemetry(batch);
                                }
                            }
                            Err(error) => {
                                ctrl.show_main_window();
                                ctrl.show_toast(
                                    format!("Could not set speed limit: {error}"),
                                    true,
                                );
                            }
                        });
                    });
                });
            });
        });
        let tid_opt = tid.clone();
        win.on_completion_options_changed(move |show_c, auto_c, open_f| {
            with_controller(|ctrl| {
                let Some(app) = ctrl.app.clone() else { return };
                let app_c = app.clone();
                let id_c = tid_opt.clone();
                let opts = TransferCompletionOptions {
                    show_complete_dialog: show_c,
                    auto_close_progress: auto_c,
                    open_folder_on_complete: open_f,
                };
                ctrl.runtime.spawn(async move {
                    let _ = app_c.set_transfer_completion_options(&id_c, opts).await;
                });
            });
        });
        let tid_open = tid.clone();
        win.on_open_file_clicked(move || {
            with_controller(|ctrl| ctrl.open_completed_file(&tid_open));
        });
        let tid_folder = tid.clone();
        win.on_open_folder_clicked(move || {
            with_controller(|ctrl| ctrl.reveal_in_explorer(&tid_folder));
        });
        let tid_conn = tid.clone();
        win.on_change_connections(move |delta| {
            with_controller(|ctrl| ctrl.change_transfer_connections(&tid_conn, delta));
        });
        let tid_preview = tid.clone();
        win.on_preview_clicked(move || {
            with_controller(|ctrl| ctrl.preview_transfer(&tid_preview));
        });

        if let Some(app) = &self.app {
            let opts = app.completion_options(transfer_id);
            win.set_opt_show_complete(opts.show_complete_dialog);
            win.set_opt_auto_close(opts.auto_close_progress);
            win.set_opt_open_folder(opts.open_folder_on_complete);
            win.set_options_loading(false);
        }

        let saved = self.saved_dialog_position("progress");
        let _ = win.show();
        foreground_dialog_at(win.window(), saved, cascade);

        self.progress_windows.insert(
            transfer_id.to_owned(),
            ProgressWindowState {
                window: win,
                cascade,
                models,
                snapshot: transfer,
                speed_edit_revision: 0,
                speed_dirty: false,
            },
        );
    }

    fn close_progress_dialog(&mut self, transfer_id: &str) {
        self.pending_transfer_dialogs
            .remove(&(transfer_id.to_owned(), TransferDialog::Progress));
        self.pending_transfer_dialogs
            .remove(&(transfer_id.to_owned(), TransferDialog::AutomaticProgress));
        if let Some(entry) = self.progress_windows.remove(transfer_id) {
            self.remember_dialog_position("progress", entry.window.window(), entry.cascade);
            let _ = entry.window.hide();
        }
    }

    fn open_complete_dialog(&mut self, transfer_id: &str) {
        self.open_transfer_dialog(transfer_id, TransferDialog::Complete);
    }

    fn show_complete_dialog(&mut self, transfer: TransferSnapshot) {
        let transfer_id = transfer.id.as_str();
        if let Some(entry) = self.complete_windows.get_mut(transfer_id) {
            populate_complete_window(&entry.window, &transfer);
            entry.snapshot = transfer;
            let win = entry.window.clone_strong();
            let cascade = entry.cascade;
            if win.window().is_visible() {
                activate_existing_dialog(win.window());
            } else {
                let saved = self.saved_dialog_position("complete");
                let _ = win.show();
                foreground_dialog_at(win.window(), saved, cascade);
            }
            return;
        }
        let Ok(win) = DownloadCompleteWindow::new() else {
            return;
        };
        set_win_theme!(&win, self.is_light, self.is_mono);
        populate_complete_window(&win, &transfer);
        if self.complete_windows.is_empty() {
            self.complete_cascade_counter = 0;
        }
        let cascade = self.complete_cascade_counter;
        self.complete_cascade_counter = self.complete_cascade_counter.wrapping_add(1);

        let tid = transfer_id.to_owned();
        let w_weak = win.as_weak();
        let drag_armed = Arc::new(AtomicBool::new(false));
        let drag_armed_cb = drag_armed.clone();
        win.on_start_drag(move || {
            if let Some(w) = w_weak.upgrade() {
                drag_armed_cb.store(true, Ordering::Relaxed);
                drag_slint_window(w.window());
            }
        });
        wire_remember_moved_position(&win, "complete", cascade, drag_armed, false);
        let tid_open = tid.clone();
        win.on_open_clicked(move || {
            with_controller(|ctrl| ctrl.open_completed_file(&tid_open));
        });
        let tid_with = tid.clone();
        win.on_open_with_clicked(move || {
            with_controller(|ctrl| ctrl.open_completed_file_with(&tid_with));
        });
        let tid_dir = tid.clone();
        win.on_open_folder_clicked(move || {
            with_controller(|ctrl| ctrl.reveal_in_explorer(&tid_dir));
        });
        let tid_close = tid.clone();
        win.on_close_clicked(move || {
            with_controller(|ctrl| {
                if let Some(entry) = ctrl.complete_windows.remove(&tid_close) {
                    ctrl.remember_dialog_position("complete", entry.window.window(), entry.cascade);
                    let _ = entry.window.hide();
                }
            });
        });
        let tid_x = tid.clone();
        win.window().on_close_requested(move || {
            with_controller(|ctrl| {
                if let Some(entry) = ctrl.complete_windows.remove(&tid_x) {
                    ctrl.remember_dialog_position("complete", entry.window.window(), entry.cascade);
                }
            });
            slint::CloseRequestResponse::HideWindow
        });

        let saved = self.saved_dialog_position("complete");
        let _ = win.show();
        foreground_dialog_at(win.window(), saved, cascade);
        self.complete_windows.insert(
            transfer_id.to_owned(),
            CompleteWindowState {
                window: win,
                cascade,
                snapshot: transfer,
            },
        );
    }

    fn dispatch_transfer_action(
        &self,
        action: &'static str,
        refresh: bool,
        work: impl Future<Output = Result<(), String>> + Send + 'static,
    ) {
        let app = self.app.clone();
        self.runtime.spawn(async move {
            let result = work.await;
            let batch = match app {
                Some(app) if refresh && result.is_ok() => Some(app.snapshot().await),
                _ => None,
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match result {
                    Ok(()) => {
                        if let Some(batch) = batch {
                            ctrl.apply_telemetry(batch);
                        }
                    }
                    Err(error) => {
                        ctrl.show_main_window();
                        ctrl.show_toast(format!("Could not {action}: {error}"), true);
                    }
                });
            });
        });
    }

    fn run_torrent_power_action(&mut self, id: String, action: TorrentPowerAction) {
        let Some(app) = self.app.clone() else { return };
        let Some(transfer) = self
            .transfer(&id)
            .filter(|t| t.kind == TransferKind::Torrent)
        else {
            return;
        };
        let picker = matches!(action, TorrentPowerAction::MoveStorage)
            .then(|| (hwnd_of(self.main.window()), transfer.save_dir.clone()));
        if !self.torrent_actions_pending.insert(id.clone()) {
            return;
        }
        self.main.set_torrent_action_pending(true);
        self.runtime.spawn(async move {
            let (verb, result) = match &action {
                TorrentPowerAction::Recheck => (
                    "recheck the torrent",
                    app.force_recheck_torrent(&id)
                        .await
                        .map(|()| Some("Torrent recheck requested")),
                ),
                TorrentPowerAction::MoveStorage => {
                    let (owner, initial) = picker.expect("move action has a folder picker");
                    let picked = tokio::task::spawn_blocking(move || {
                        win32::pick_folder(
                            owner,
                            Some(initial),
                            "Select the torrent destination folder",
                        )
                    })
                    .await;
                    let result = match picked {
                        Ok(Ok(Some(path))) => app
                            .move_torrent_storage(&id, Path::new(&path))
                            .await
                            .map(|()| Some("Torrent storage moved")),
                        Ok(Ok(None)) => Ok(None),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(error) => Err(error.to_string()),
                    };
                    ("move torrent storage", result)
                }
                TorrentPowerAction::AddTrackers(trackers) => (
                    "add the trackers",
                    app.add_torrent_trackers(&id, trackers.clone())
                        .await
                        .map(|()| Some("Trackers added")),
                ),
                TorrentPowerAction::Reannounce => (
                    "reannounce the torrent",
                    app.reannounce_torrent(&id)
                        .await
                        .map(|()| Some("Torrent reannounced")),
                ),
                TorrentPowerAction::UploadLimit(rate) => (
                    "set the upload limit",
                    app.set_torrent_upload_limit(&id, *rate)
                        .await
                        .map(|()| Some("Upload limit updated")),
                ),
            };
            let batch = if matches!(result, Ok(Some(_))) {
                Some(app.snapshot().await)
            } else {
                None
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    ctrl.torrent_actions_pending.remove(&id);
                    let selected = ctrl.selection.selected_id.as_deref() == Some(&id);
                    if selected {
                        ctrl.main.set_torrent_action_pending(false);
                    }
                    match result {
                        Ok(Some(notice)) => {
                            if selected {
                                match action {
                                    TorrentPowerAction::AddTrackers(_) => {
                                        ctrl.main.set_add_tracker_input("".into())
                                    }
                                    TorrentPowerAction::UploadLimit(rate) => {
                                        ctrl.main.set_torrent_upload_limit_input(
                                            format_upload_kib(rate),
                                        );
                                        ctrl.main.set_torrent_upload_limit_loaded(true);
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(batch) = batch {
                                ctrl.apply_telemetry(batch);
                            }
                            ctrl.show_toast(notice, false);
                        }
                        Ok(None) => {}
                        Err(error) => ctrl.show_toast(format!("Could not {verb}: {error}"), true),
                    }
                });
            });
        });
    }

    fn set_all_paused(&self, pause: bool) {
        let Some(app) = self.app.clone() else { return };
        self.dispatch_transfer_action("change transfer state", true, async move {
            app.change_all(pause).await;
            Ok(())
        });
    }

    fn toggle_transfer_pause(&mut self, id: &str, currently_paused: bool) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        let action = if currently_paused {
            "resume transfer"
        } else {
            "pause transfer"
        };
        self.dispatch_transfer_action(action, true, async move {
            if currently_paused {
                app.resume_transfer(&id).await
            } else {
                app.pause_transfer(&id).await
            }
        });
    }

    fn stop_transfer(&mut self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        self.dispatch_transfer_action("stop transfer", true, async move {
            app.stop_transfer(&id).await
        });
    }

    fn export_selected_urls(&self) {
        let Some(app) = self.app.clone() else { return };
        let ids = self.selection.ordered_ids();
        if ids.is_empty() {
            return;
        }
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn(async move {
            let path = tokio::task::spawn_blocking(move || {
                win32::pick_text_export_file(owner, "slipstream-urls.txt")
            })
            .await;
            if let Ok(Some(path)) = path {
                let result = app.export_transfer_urls(&ids, &path).await;
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| match result {
                        Ok(count) => ctrl.show_toast(format!("Exported {count} URLs"), false),
                        Err(error) => {
                            ctrl.show_toast(format!("Could not export URLs: {error}"), true)
                        }
                    })
                });
            }
        });
    }

    fn dispatch_bulk_action(&self, ids: Vec<String>, action: BulkAction) {
        let Some(app) = self.app.clone() else { return };
        let requested = ids.len();
        let runtime = self.runtime.clone();
        self.runtime.spawn_blocking(move || {
            // Batch 1's bulk futures use borrowing async closures. Drive them on this worker.
            let removing = matches!(action, BulkAction::Remove { .. });
            let (result, batch) = runtime.block_on(async {
                let result = bulk_operation(&app, &ids, action).await;
                (result, app.snapshot().await)
            });
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if removing {
                        let remaining: HashSet<_> =
                            batch.transfers.iter().map(|row| row.id.as_str()).collect();
                        for id in &ids {
                            if !remaining.contains(id.as_str()) {
                                ctrl.close_progress_dialog(id);
                                ctrl.pending_transfer_dialogs
                                    .remove(&(id.clone(), TransferDialog::Complete));
                                if let Some(entry) = ctrl.complete_windows.remove(id) {
                                    let _ = entry.window.hide();
                                }
                            }
                        }
                    }
                    ctrl.apply_telemetry(batch);
                    match result {
                        Ok(count) => ctrl.show_toast(
                            format!("Updated {count} of {requested} transfers"),
                            count == 0,
                        ),
                        Err(error) => ctrl.show_toast(error, true),
                    }
                })
            });
        });
    }

    fn handle_bulk_action(&mut self, action: &str, value: &str) {
        if action == "Export URLs" {
            self.export_selected_urls();
            return;
        }
        let ids = self.selection.ordered_ids();
        if ids.len() < 2 {
            return;
        }
        let operation = match action {
            "Pause" => BulkAction::Pause,
            "Resume" => BulkAction::Resume,
            "Stop" => BulkAction::Stop,
            "Remove…" => {
                self.main.set_remove_confirm_id("".into());
                self.main.set_remove_confirm_filename(
                    format!("{} selected transfers", ids.len()).into(),
                );
                self.main.set_remove_confirm_permanent(
                    self.app
                        .as_ref()
                        .is_some_and(|app| !app.settings().delete_to_recycle_bin),
                );
                self.pending_bulk_remove = ids;
                self.main.set_remove_confirm_open(true);
                self.main.invoke_focus_remove_confirm();
                return;
            }
            "Limit" => match parse_speed_limit_slider_mbps(value) {
                Ok(limit) => {
                    self.main.set_bulk_editor(0);
                    self.main.set_bulk_limit("".into());
                    BulkAction::Limit(limit)
                }
                Err(error) => {
                    self.show_toast(error, true);
                    return;
                }
            },
            _ => return,
        };
        self.dispatch_bulk_action(ids, operation);
    }

    fn save_inspector_metadata(&mut self) {
        let (Some(app), Some(id)) = (self.app.clone(), self.selection.selected_id.clone()) else {
            return;
        };
        if self.main.get_inspector_metadata_saving() {
            return;
        }
        let category = self.category_at(self.main.get_inspector_category_index());
        let tags: Vec<_> = self
            .main
            .get_inspector_tags()
            .split(',')
            .map(str::trim)
            .map(str::to_owned)
            .collect();
        let change_category = category.as_deref()
            != self
                .transfer(&id)
                .and_then(|transfer| transfer.category_id.as_deref());
        self.main.set_inspector_metadata_saving(true);
        self.runtime.spawn(async move {
            let ids = [id];
            let result = async {
                if change_category {
                    app.set_transfers_category(&ids, category).await?;
                }
                app.set_transfers_tags(&ids, tags).await
            }
            .await;
            let batch = app.snapshot().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    ctrl.main.set_inspector_metadata_saving(false);
                    ctrl.apply_telemetry(batch);
                    match result {
                        Ok(1) => {
                            if ctrl.selection.selected_id.as_deref() == Some(ids[0].as_str()) {
                                let inspector = ctrl.main.get_inspector();
                                ctrl.main.set_inspector_tags(inspector.tags_summary);
                                let index = ctrl.categories.iter().position(|category| {
                                    category.id == inspector.category_id.as_str()
                                });
                                ctrl.main.set_inspector_category_index(
                                    index.map_or(0, |index| index as i32 + 1),
                                );
                            }
                            ctrl.show_toast("Category and tags saved", false);
                        }
                        Ok(_) => ctrl.show_toast("The transfer is no longer available.", true),
                        Err(error) => ctrl
                            .show_toast(format!("Could not save category and tags: {error}"), true),
                    }
                })
            });
        });
    }

    fn request_remove_transfer(&mut self, id: &str) {
        let Some(transfer) = self.transfer(id) else {
            return;
        };
        self.main
            .set_remove_confirm_filename(transfer.filename.clone().into());
        self.main.set_remove_confirm_id(id.into());
        self.main.set_context_menu_open(false);
        self.main.set_remove_confirm_permanent(
            self.app
                .as_ref()
                .is_some_and(|app| !app.settings().delete_to_recycle_bin),
        );
        self.main.set_remove_confirm_open(true);
        self.show_main_window();
        self.main.invoke_focus_remove_confirm();
    }

    fn confirm_remove_transfer(&mut self, id: String, delete_files: bool) {
        let permanent = self.main.get_remove_confirm_permanent();
        if id.is_empty() {
            self.main.set_remove_confirm_open(false);
            let ids = std::mem::take(&mut self.pending_bulk_remove);
            if !ids.is_empty() {
                self.dispatch_bulk_action(
                    ids,
                    BulkAction::Remove {
                        delete_files,
                        permanent,
                    },
                );
            }
            return;
        }
        if !self.main.get_remove_confirm_open() || self.main.get_remove_confirm_id() != id.as_str()
        {
            return;
        }
        self.main.set_remove_confirm_open(false);
        let Some(app) = self.app.clone() else { return };
        self.runtime.spawn(async move {
            let result = match app
                .cancel_transfer_with_policy(&id, delete_files, permanent)
                .await
            {
                Ok(()) => Ok(app.snapshot().await),
                Err(error) => Err(error),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match result {
                    Ok(batch) => {
                        ctrl.close_progress_dialog(&id);
                        ctrl.pending_transfer_dialogs
                            .remove(&(id.clone(), TransferDialog::Complete));
                        if let Some(entry) = ctrl.complete_windows.remove(&id) {
                            let _ = entry.window.hide();
                        }
                        ctrl.apply_telemetry(batch);
                        ctrl.show_toast("Transfer removed", false);
                    }
                    Err(error) => {
                        ctrl.show_toast(format!("Could not remove transfer: {error}"), true)
                    }
                });
            });
        });
    }

    fn copy_transfer_url(&mut self, id: &str) {
        let Some(transfer) = self.transfer(id) else {
            return;
        };
        let http = self
            .app
            .as_ref()
            .and_then(|app| app.engine.snapshot(id).ok());
        let source = http
            .as_ref()
            .map_or(transfer.source_url.as_str(), |item| &item.source_url);
        match win32::copy_to_clipboard(source) {
            Ok(()) => {
                self.last_clipboard_seq = win32::clipboard_sequence_number();
                self.show_toast("Link copied to clipboard", false);
            }
            Err(error) => self.show_toast(format!("Could not copy link: {error}"), true),
        }
    }

    fn open_completed_file(&mut self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        self.dispatch_transfer_action("open file", false, async move {
            app.open_completed_file(&id).await
        });
    }

    fn open_completed_file_with(&mut self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        self.dispatch_transfer_action("open file with another app", false, async move {
            app.open_completed_file_with(&id).await
        });
    }

    fn reveal_in_explorer(&mut self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        self.dispatch_transfer_action("open folder", false, async move {
            app.reveal_in_explorer(&id).await
        });
    }

    fn cancel_torrent_preview(&mut self) {
        if let Some(token) = self.add_state.torrent_preview_cancel.take() {
            token.cancel();
        }
        self.main.set_add_torrent_probing(false);
    }

    fn trigger_torrent_preview(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let source = self.main.get_add_source_text().trim().to_owned();
        if !is_torrent_input(&source)
            || self.main.get_add_torrent_probing()
            || self.main.get_add_submitting()
        {
            return;
        }
        let save_dir = self.main.get_add_save_dir().trim().to_owned();
        let expected_gen = self.add_state.generation;
        let cancel = CancellationToken::new();
        self.add_state.torrent_preview_cancel = Some(cancel.clone());
        self.main.set_add_torrent_probing(true);
        self.main.set_add_error_text("".into());
        self.runtime.spawn(async move {
            let dir = (!save_dir.is_empty()).then_some(save_dir.as_str());
            let result = app.preview_torrent(&source, dir, cancel.clone()).await;
            let magnet_selection = result
                .as_ref()
                .ok()
                .filter(|preview| preview.is_magnet)
                .and_then(|_| slipstream_torrent::normalize_torrent_source(&source).ok())
                .and_then(|normalized| parse_magnet_uri(&normalized).ok())
                .and_then(|magnet| magnet.select_only)
                .map(|indices| indices.into_iter().collect::<HashSet<_>>());
            let disk_free = if result.is_ok() {
                let path = dir
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(app.settings().default_download_dir));
                win32::disk_space_info(&path).map(|(free, _)| free)
            } else {
                None
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if cancel.is_cancelled() || expected_gen != ctrl.add_state.generation {
                        return;
                    }
                    ctrl.add_state.torrent_preview_cancel = None;
                    ctrl.main.set_add_torrent_probing(false);
                    match result {
                        Ok(mut preview) => {
                            // Hide BEP 47 padding files while keeping globally excluded files visible (unchecked).
                            preview.files.retain(|file| {
                                let normalized = file.relative_path.replace('\\', "/");
                                !normalized.starts_with(".pad/") && !normalized.contains("/.pad/")
                            });
                            let same_torrent = ctrl
                                .add_state
                                .torrent_preview
                                .as_ref()
                                .is_some_and(|previous| previous.info_hash == preview.info_hash);
                            ctrl.add_state.checked_preview_files = preview
                                .files
                                .iter()
                                .filter(|file| {
                                    if same_torrent {
                                        return ctrl
                                            .add_state
                                            .checked_preview_files
                                            .contains(&file.index);
                                    }
                                    file.selected
                                        && magnet_selection
                                            .as_ref()
                                            .is_none_or(|indices| indices.contains(&file.index))
                                })
                                .map(|file| file.index)
                                .collect();
                            ctrl.add_state.torrent_preview_token = preview.preview_token.clone();
                            ctrl.add_state.preview_disk_free = disk_free;
                            ctrl.main
                                .set_add_torrent_preview_name(preview.name.clone().into());
                            ctrl.main
                                .set_add_torrent_preview_trackers(preview.trackers.len() as i32);
                            ctrl.add_state.torrent_preview = Some(preview);
                            ctrl.refresh_torrent_preview();
                            ctrl.main.set_has_torrent_preview(true);
                        }
                        Err(error) => ctrl.main.set_add_error_text(
                            format!("Could not inspect torrent: {error}").into(),
                        ),
                    }
                });
            });
        });
    }

    fn refresh_torrent_preview(&self) {
        let Some(preview) = &self.add_state.torrent_preview else {
            return;
        };
        let filter = self
            .main
            .get_add_torrent_preview_filter()
            .trim()
            .to_lowercase();
        let checked = &self.add_state.checked_preview_files;
        let selected: u64 = preview
            .files
            .iter()
            .filter(|file| checked.contains(&file.index))
            .map(|file| file.size_bytes)
            .sum();
        let free = self
            .add_state
            .preview_disk_free
            .map(|free| format!(" • {} free", format_bytes(free)))
            .unwrap_or_default();
        self.main.set_add_torrent_preview_meta(
            format!(
                "{} • {} files • {} / {} selected{free}",
                preview.version,
                preview.files.len(),
                format_bytes(selected),
                format_bytes(preview.total_bytes),
            )
            .into(),
        );
        let rows = preview
            .files
            .iter()
            .filter(|file| filter.is_empty() || file.relative_path.to_lowercase().contains(&filter))
            .map(|file| TorrentPreviewFileModel {
                index: file.index as i32,
                relative_path: file.relative_path.clone().into(),
                size_text: format_bytes(file.size_bytes).into(),
                checked: checked.contains(&file.index),
            })
            .collect();
        sync_vec_model_by(&self.torrent_preview_files_model, rows, PartialEq::eq);
    }

    fn select_preview_files(&mut self, selected: bool) {
        self.add_state.checked_preview_files.clear();
        if selected {
            if let Some(preview) = &self.add_state.torrent_preview {
                self.add_state
                    .checked_preview_files
                    .extend(preview.files.iter().map(|file| file.index));
            }
        }
        self.refresh_torrent_preview();
    }

    fn trigger_probe(&mut self, playlist: Option<bool>) {
        let Some(app) = &self.app else { return };
        let source = self.main.get_add_source_text().to_string();
        let trimmed = source.trim().to_owned();
        if trimmed.is_empty()
            || is_torrent_input(&trimmed)
            || self.main.get_add_probing()
            || self.main.get_add_submitting()
        {
            return;
        }
        if !looks_like_http_url(&trimmed) {
            self.main
                .set_add_error_text("Enter a valid http:// or https:// URL.".into());
            return;
        }
        if should_clear_seeded_headers(self.add_state.seeded_origin.as_deref(), &trimmed) {
            self.add_state.seeded_headers.clear();
            self.add_state.seeded_origin = None;
        }
        let expected_gen = self.add_state.generation;
        let check_direct_http = self.main.get_add_tab() == 0
            && playlist != Some(true)
            && !self.main.get_add_force_direct_http();
        self.add_state.video_in_playlist_urls = None;
        self.main.set_add_video_in_playlist_prompt(false);
        self.main.set_add_probing(true);
        self.main.set_add_error_text("".into());
        let headers = self.add_state.seeded_headers.clone();
        let cookies_path = self.main.get_add_cookies_file_path().to_string();
        let app_c = app.clone();
        let cancel = CancellationToken::new();
        self.add_state.media_probe_cancel = Some(cancel.clone());
        self.runtime.spawn(async move {
            if check_direct_http {
                let is_direct = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    direct = app_c.should_route_as_direct_http(&trimmed, &headers) => direct,
                };
                if is_direct {
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| ctrl.apply_direct_http_detected(expected_gen));
                    });
                    return;
                }
            }
            let res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                result = app_c.probe_media_request(ProbeMediaRequest {
                    url: trimmed.clone(),
                    playlist,
                    headers: headers.clone(),
                    cookies_file: optional_text(&cookies_path),
                }) => result,
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| ctrl.apply_probe_result(expected_gen, res));
            });
        });
    }

    fn apply_direct_http_detected(&mut self, expected_gen: u64) {
        if expected_gen != self.add_state.generation || !self.main.get_add_open() {
            return;
        }
        self.add_state.media_probe_cancel = None;
        self.main.set_add_probing(false);
        self.main.set_add_has_probe(false);
        self.main.set_add_has_probe_thumbnail(false);
        self.main.set_add_probe_thumbnail(slint::Image::default());
        self.main.set_add_error_text("".into());
        self.main.set_add_is_direct_http(true);
        self.main
            .set_add_footer_hint("Direct HTTP file detected · Multi-connection".into());
    }

    fn apply_probe_result(&mut self, expected_gen: u64, res: Result<MediaProbeResult, String>) {
        if expected_gen != self.add_state.generation || !self.main.get_add_open() {
            return;
        }
        self.add_state.media_probe_cancel = None;
        self.main.set_add_probing(false);
        self.main.set_add_has_probe_thumbnail(false);
        self.main.set_add_probe_thumbnail(slint::Image::default());
        if self.main.get_add_tab() == 0 && self.main.get_add_force_direct_http() {
            return;
        }
        match res {
            Ok(probe) => {
                let thumb_url = probe
                    .thumbnail_url
                    .clone()
                    .filter(|url| !url.trim().is_empty());
                let audio_languages = view_model::audio_languages(&probe);
                let labels = std::iter::once(SharedString::from("Default audio"))
                    .chain(
                        audio_languages
                            .iter()
                            .map(|language| SharedString::from(language.as_str())),
                    )
                    .collect::<Vec<_>>();
                self.main
                    .set_add_audio_languages(ModelRc::from(Rc::new(VecModel::from(labels))));
                self.main.set_add_audio_language_index(0);
                let video_opts = video_format_options(&probe);
                let default_fmt = video_opts.first().map(|f| f.format_id.clone());
                self.add_state.selected_format_id = default_fmt.clone();
                let fmt_models: Vec<FormatOptionModel> = video_opts
                    .iter()
                    .map(|f| FormatOptionModel {
                        format_id: f.format_id.clone().into(),
                        title: f.label.clone().into(),
                        detail: format_option_detail(f).into(),
                        selected: default_fmt.as_deref() == Some(f.format_id.as_str()),
                    })
                    .collect();

                self.add_state.checked_subtitles.clear();
                let sub_models: Vec<SubtitleItemModel> = probe
                    .subtitles
                    .iter()
                    .map(|s| SubtitleItemModel {
                        lang: s.lang.clone().into(),
                        label: format!("{} ({})", s.name, s.lang).into(),
                        is_auto: s.is_auto,
                        checked: false,
                    })
                    .collect();

                self.add_state.checked_playlist.clear();
                self.add_state.whole_playlist = probe.is_playlist;

                let dur = format_duration(probe.duration_seconds);
                let meta = if dur.is_empty() {
                    probe.extractor.clone()
                } else {
                    format!("{} • {}", probe.extractor, dur)
                };
                self.main.set_add_has_probe(true);
                self.main.set_add_is_direct_http(false);
                self.main.set_add_probe_title(probe.title.clone().into());
                self.main.set_add_probe_meta(meta.into());
                self.main.set_add_is_playlist(probe.is_playlist);
                self.main
                    .set_add_playlist_folder_name(probe.title.clone().into());
                self.main
                    .set_add_format_options(ModelRc::from(Rc::new(VecModel::from(fmt_models))));
                self.main
                    .set_add_subtitles(ModelRc::from(Rc::new(VecModel::from(sub_models))));
                self.add_state.probe = Some(probe);
                self.refresh_playlist_items_ui();

                if let (Some(app), Some(thumb_url)) = (self.app.clone(), thumb_url) {
                    self.runtime.spawn(async move {
                        let Some((width, height, rgba)) =
                            fetch_probe_thumbnail_rgba(&app, &thumb_url).await
                        else {
                            return;
                        };
                        let _ = slint::invoke_from_event_loop(move || {
                            with_controller(|ctrl| {
                                if expected_gen != ctrl.add_state.generation
                                    || !ctrl.main.get_add_open()
                                    || !ctrl.main.get_add_has_probe()
                                {
                                    return;
                                }
                                let buffer =
                                    slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                        &rgba, width, height,
                                    );
                                ctrl.main
                                    .set_add_probe_thumbnail(slint::Image::from_rgba8(buffer));
                                ctrl.main.set_add_has_probe_thumbnail(true);
                            });
                        });
                    });
                }
            }
            Err(err) => {
                self.main
                    .set_add_error_text(view_model::display_message(&err).into());
            }
        }
    }

    fn refresh_playlist_items_ui(&mut self) {
        let Some(probe) = &self.add_state.probe else {
            return;
        };
        let filter = self
            .main
            .get_add_playlist_filter()
            .to_string()
            .to_ascii_lowercase();
        let models: Vec<PlaylistItemModel> = self
            .add_state
            .playlist_page_items()
            .filter(|item| filter.is_empty() || item.title.to_ascii_lowercase().contains(&filter))
            .map(|item| PlaylistItemModel {
                index: item.index as i32,
                title: item.title.clone().into(),
                duration_text: format_duration(item.duration_seconds).into(),
                checked: self.add_state.whole_playlist
                    || self.add_state.checked_playlist.contains_key(&item.index),
            })
            .collect();
        let loaded = probe.playlist_items.len() as i32;
        self.main.set_add_playlist_count(
            probe
                .playlist_count
                .map_or(loaded, |count| i32::try_from(count).unwrap_or(i32::MAX)),
        );
        let first = self.add_state.page_start();
        let total = probe.playlist_count.unwrap_or(loaded as u32);
        let last = first.saturating_add(PLAYLIST_PAGE_SIZE - 1).min(total);
        self.main.set_add_playlist_page_text(if total == 0 {
            "No playlist entries found".into()
        } else {
            format!("Videos {first}–{last} of {total}").into()
        });
        self.main.set_add_playlist_has_previous_page(first > 1);
        self.main.set_add_playlist_has_next_page(last < total);
        self.main
            .set_add_whole_playlist(self.add_state.whole_playlist);
        self.main
            .set_add_playlist_selected_count(self.add_state.checked_playlist.len() as i32);
        self.main
            .set_add_playlist_items(ModelRc::from(Rc::new(VecModel::from(models))));
    }

    fn change_playlist_page(&mut self, next: bool) {
        if self.main.get_add_playlist_page_loading() || self.main.get_add_submitting() {
            return;
        }
        let (Some(probe), Some(app)) = (self.add_state.probe.as_ref(), self.app.clone()) else {
            return;
        };
        let current = self.add_state.page_start();
        let first = if next {
            current.saturating_add(PLAYLIST_PAGE_SIZE)
        } else {
            current.saturating_sub(PLAYLIST_PAGE_SIZE).max(1)
        };
        let cached_end = probe.playlist_items.last().map_or(0, |item| item.index);
        let total = probe.playlist_count.unwrap_or(cached_end);
        if first == current || first > total || !probe.is_playlist {
            return;
        }
        self.main.set_add_error_text("".into());
        let last = first.saturating_add(PLAYLIST_PAGE_SIZE - 1).min(total);
        if first == 1 || last <= cached_end {
            self.add_state.playlist_page_start = first;
            self.add_state.playlist_page_probe = None;
            self.refresh_playlist_items_ui();
            return;
        }
        let expected_gen = self.add_state.generation;
        let source = self.add_state.source.clone();
        let headers = self.add_state.seeded_headers.clone();
        let cancel = CancellationToken::new();
        self.add_state.playlist_page_cancel = Some(cancel.clone());
        self.main.set_add_playlist_page_loading(true);
        self.runtime.spawn(async move {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                result = app.probe_playlist_page(&source, first, &headers) => result,
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if ctrl.add_state.generation != expected_gen || !ctrl.main.get_add_open() {
                        return;
                    }
                    ctrl.add_state.playlist_page_cancel = None;
                    ctrl.main.set_add_playlist_page_loading(false);
                    match result {
                        Ok(probe) if probe.is_playlist => {
                            ctrl.add_state.playlist_page_start = first;
                            ctrl.add_state.playlist_page_probe = Some(probe);
                            ctrl.refresh_playlist_items_ui();
                        }
                        Ok(_) => ctrl
                            .main
                            .set_add_error_text("Could not load this playlist page.".into()),
                        Err(error) => ctrl
                            .main
                            .set_add_error_text(view_model::display_message(&error).into()),
                    }
                });
            });
        });
    }

    fn submit_add_download(&mut self) {
        if self.main.get_add_submitting() {
            return;
        }
        if self.main.get_add_tab() == 4 {
            self.submit_batch_urls();
            return;
        }
        if self.main.get_add_probing()
            && (self.main.get_add_tab() != 0 || !self.main.get_add_force_direct_http())
        {
            return;
        }
        let Some(app) = &self.app else { return };
        let source = self
            .main
            .get_add_source_text()
            .to_string()
            .trim()
            .to_owned();
        if source.is_empty() {
            self.main
                .set_add_error_text("Enter a URL, magnet link, or .torrent path.".into());
            return;
        }
        let tab = self.main.get_add_tab();
        let torrent = tab == 3 || is_torrent_input(&source);
        if torrent && self.main.get_add_torrent_probing() {
            self.main
                .set_add_error_text("Wait for torrent inspection to finish or cancel it.".into());
            return;
        }
        let save_dir = {
            let s = self.main.get_add_save_dir().to_string().trim().to_owned();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        };
        let max_conn = match self.main.get_add_threads_index() {
            0 => 32,
            2 => 8,
            3 => 4,
            _ => 16,
        };
        let filename = {
            let f = self
                .main
                .get_add_filename_override()
                .to_string()
                .trim()
                .to_owned();
            if f.is_empty() {
                None
            } else {
                Some(f)
            }
        };
        let sha = {
            let s = self
                .main
                .get_add_expected_sha256()
                .to_string()
                .trim()
                .to_owned();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        };
        if should_clear_seeded_headers(self.add_state.seeded_origin.as_deref(), &source) {
            self.add_state.seeded_headers.clear();
            self.add_state.seeded_origin = None;
        }
        let headers = self.add_state.seeded_headers.clone();
        let expected_gen = self.add_state.generation;

        self.main.set_add_submitting(true);
        self.main.set_add_error_text("".into());
        let selected_queue_id = self
            .queues
            .get(self.main.get_add_queue_index().max(0) as usize)
            .map(|q| q.id.clone());
        let app_c = app.clone();

        if torrent {
            let selected_file_indices = if self.add_state.torrent_preview.is_none() {
                None
            } else {
                let mut indices: Vec<_> = self
                    .add_state
                    .checked_preview_files
                    .iter()
                    .copied()
                    .collect();
                if indices.is_empty() {
                    self.main.set_add_submitting(false);
                    self.main
                        .set_add_error_text("Select at least one file to download.".into());
                    return;
                }
                indices.sort_unstable();
                Some(indices)
            };
            let token = self.add_state.torrent_preview_token.clone();
            let request = AddTorrentRequest {
                source,
                save_dir,
                selected_file_indices,
                first_and_last_pieces_first: Some(
                    self.main.get_add_torrent_sequential()
                        && self.main.get_add_torrent_prioritize_edges(),
                ),
                sequential: self.main.get_add_torrent_sequential(),
                start_paused: self.main.get_add_torrent_start_paused(),
                ..Default::default()
            };
            self.runtime.spawn(async move {
                let res = app_c.add_torrent_with_preview(request, token).await;
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.finish_add_submission(expected_gen, res.map(|_| ()))
                    });
                });
            });
            return;
        }

        if let Some(urls) = wildcard_batch(&source) {
            self.runtime.spawn(async move {
                let mut err_msg = None;
                for url in urls {
                    if let Err(e) = app_c
                        .add_http_download(AddHttpDownloadRequest {
                            url,
                            filename: None,
                            save_dir: save_dir.clone(),
                            max_connections: Some(max_conn),
                            queue_id: selected_queue_id.clone(),
                            headers: headers.clone(),
                            referrer: None,
                            expected_sha256: None,
                            expected_size_bytes: None,
                            start_paused: false,
                            overwrite_existing: false,
                            ..AddHttpDownloadRequest::default()
                        })
                        .await
                    {
                        err_msg = Some(e);
                        break;
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.finish_add_submission(expected_gen, err_msg.map_or(Ok(()), Err));
                    });
                });
            });
            return;
        }

        let mirror_urls = if tab == 0 {
            view_model::split_list(&self.main.get_add_mirror_urls_text())
        } else {
            Vec::new()
        };
        let use_media = self.add_state.probe.is_some()
            || tab == 1
            || tab == 2
            || !looks_like_direct_file_url(&source);

        let direct_file = tab == 0
            && (self.main.get_add_is_direct_http() || self.main.get_add_force_direct_http());
        if use_media && !direct_file && mirror_urls.is_empty() {
            let (clip_start_seconds, clip_end_seconds) = match view_model::parse_clip_range(
                &self.main.get_add_media_clip_start(),
                &self.main.get_add_media_clip_end(),
            ) {
                Ok(Some((start, end))) => (Some(start), Some(end)),
                Ok(None) => (None, None),
                Err(error) => {
                    self.finish_add_submission(expected_gen, Err(error.into()));
                    return;
                }
            };
            let sponsorblock_categories =
                view_model::split_list(&self.main.get_add_media_sponsorblock_text());
            if sponsorblock_categories.iter().any(|category| {
                !slipstream_media::args::SPONSORBLOCK_CATEGORIES.contains(&category.as_str())
            }) {
                self.finish_add_submission(
                    expected_gen,
                    Err("Unknown SponsorBlock category.".into()),
                );
                return;
            }
            let format_id = if tab == 0 && !self.main.get_add_is_playlist() {
                self.add_state.probe.as_ref().and_then(|probe| {
                    let sel = self.add_state.selected_format_id.as_deref()?;
                    let opt = probe.formats.iter().find(|f| f.format_id == sel)?;
                    Some(pair_video_with_best_audio(opt, &probe.formats))
                })
            } else {
                None
            };
            let audio_only_preset = if tab == 1 {
                Some(match self.main.get_add_audio_preset_index() {
                    1 => AudioPreset::M4aAac,
                    2 => AudioPreset::Opus,
                    3 => AudioPreset::Flac,
                    4 => AudioPreset::Wav,
                    5 => AudioPreset::Original,
                    _ => AudioPreset::Mp3_320,
                })
            } else {
                None
            };
            let target_container = if tab == 0 && self.add_state.probe.is_some() {
                Some(match self.main.get_add_container_index() {
                    1 => MediaContainer::Mkv,
                    2 => MediaContainer::Webm,
                    _ => MediaContainer::Mp4,
                })
            } else {
                None
            };
            let embed_subtitles_langs: Vec<String> = if self.main.get_add_embed_subtitles() {
                self.add_state.checked_subtitles.iter().cloned().collect()
            } else {
                Vec::new()
            };
            let playlist = self
                .add_state
                .probe
                .as_ref()
                .filter(|probe| probe.is_playlist);
            let download_playlist = playlist.is_some();
            let playlist_items = playlist.and_then(|_| {
                let numbers = self.main.get_add_playlist_video_numbers();
                (!numbers.trim().is_empty()).then(|| numbers.trim().to_owned())
            });
            let selected_entries = playlist
                .filter(|_| !self.add_state.whole_playlist && playlist_items.is_none())
                .map(|_| self.add_state.checked_playlist.values().cloned().collect());
            let playlist_folder_name = playlist.and_then(|_| {
                let folder = self.main.get_add_playlist_folder_name().to_string();
                (!folder.trim().is_empty()).then_some(folder)
            });

            let check_direct_on_submit = tab == 0 && self.add_state.probe.is_none();
            let http_fallback_req = check_direct_on_submit.then(|| AddHttpDownloadRequest {
                url: source.clone(),
                filename: filename.clone(),
                save_dir: save_dir.clone(),
                max_connections: Some(max_conn),
                queue_id: selected_queue_id.clone(),
                headers: headers.clone(),
                referrer: None,
                expected_sha256: sha.clone(),
                expected_size_bytes: None,
                start_paused: false,
                overwrite_existing: false,
                mirror_urls: Vec::new(),
                ..AddHttpDownloadRequest::default()
            });
            let req = AddMediaDownloadRequest {
                url: source,
                format_id,
                audio_only_preset,
                target_container,
                embed_subtitles_langs,
                lossless_remux: self.main.get_add_lossless_remux(),
                normalize_audio: self.main.get_add_normalize_audio(),
                save_dir,
                filename,
                playlist_items,
                download_playlist,
                max_height: if tab == 0 && download_playlist {
                    playlist_max_height(self.main.get_add_playlist_quality_index())
                } else {
                    None
                },
                selected_entries,
                playlist_folder_name,
                headers,
                clip_start_seconds,
                clip_end_seconds,
                audio_language: self.add_state.probe.as_ref().and_then(|probe| {
                    let index = usize::try_from(self.main.get_add_audio_language_index())
                        .ok()?
                        .checked_sub(1)?;
                    view_model::audio_languages(probe).into_iter().nth(index)
                }),
                embed_chapters: self.main.get_add_embed_chapters(),
                override_embed_preferences: true,
                embed_thumbnail: self.main.get_add_embed_cover(),
                split_chapters: self.main.get_add_media_split_chapters(),
                sponsorblock_categories,
                cookies_file: optional_text(&self.main.get_add_cookies_file_path()),
                ..Default::default()
            };
            self.runtime.spawn(async move {
                let res = if let Some(http_req) = http_fallback_req {
                    if app_c
                        .should_route_as_direct_http(&http_req.url, &http_req.headers)
                        .await
                    {
                        app_c.add_http_download(http_req).await
                    } else {
                        app_c.add_media_download(req).await
                    }
                } else {
                    app_c.add_media_download(req).await
                };
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.finish_add_submission(expected_gen, res.map(|_| ()))
                    });
                });
            });
            return;
        }

        let req = AddHttpDownloadRequest {
            url: source,
            filename,
            save_dir,
            max_connections: Some(max_conn),
            queue_id: selected_queue_id,
            headers,
            referrer: None,
            expected_sha256: sha,
            expected_size_bytes: None,
            start_paused: false,
            overwrite_existing: false,
            mirror_urls,
            ..AddHttpDownloadRequest::default()
        };
        self.runtime.spawn(async move {
            let res = app_c.add_http_download(req).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| ctrl.finish_add_submission(expected_gen, res.map(|_| ())));
            });
        });
    }

    fn submit_quick_media_mode(&mut self, mode: &'static str) {
        let Some(app) = &self.app else { return };
        if self.main.get_add_submitting() || self.main.get_add_probing() {
            return;
        }
        let source = self
            .main
            .get_add_source_text()
            .to_string()
            .trim()
            .to_owned();
        if source.is_empty() || !looks_like_http_url(&source) {
            self.main
                .set_add_error_text("Enter a valid http:// or https:// URL.".into());
            return;
        }
        let save_dir = optional_text(&self.main.get_add_save_dir());
        let filename = optional_text(&self.main.get_add_filename_override());
        if should_clear_seeded_headers(self.add_state.seeded_origin.as_deref(), &source) {
            self.add_state.seeded_headers.clear();
            self.add_state.seeded_origin = None;
        }
        let headers = self.add_state.seeded_headers.clone();
        let expected_gen = self.add_state.generation;
        let embed_subtitles_langs = if mode == "subtitles_only" {
            self.add_state.checked_subtitles.iter().cloned().collect()
        } else {
            Vec::new()
        };
        let playlist = self
            .add_state
            .probe
            .as_ref()
            .filter(|probe| probe.is_playlist && mode == "subtitles_only");
        let download_playlist = playlist.is_some();
        let playlist_items = playlist.and_then(|_| {
            let numbers = self.main.get_add_playlist_video_numbers();
            (!numbers.trim().is_empty()).then(|| numbers.trim().to_owned())
        });
        let selected_entries = playlist
            .filter(|_| !self.add_state.whole_playlist && playlist_items.is_none())
            .map(|_| self.add_state.checked_playlist.values().cloned().collect());
        let playlist_folder_name = playlist.and_then(|_| {
            let folder = self.main.get_add_playlist_folder_name().to_string();
            (!folder.trim().is_empty()).then_some(folder)
        });
        let req = AddMediaDownloadRequest {
            url: source,
            mode: Some(mode.to_owned()),
            embed_subtitles_langs,
            save_dir,
            filename,
            playlist_items,
            download_playlist,
            selected_entries,
            playlist_folder_name,
            headers,
            cookies_file: optional_text(&self.main.get_add_cookies_file_path()),
            ..Default::default()
        };
        self.main.set_add_submitting(true);
        self.main.set_add_error_text("".into());
        let app_c = app.clone();
        self.runtime.spawn(async move {
            let res = app_c.add_media_download(req).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| ctrl.finish_add_submission(expected_gen, res.map(|_| ())));
            });
        });
    }

    fn finish_add_submission(&mut self, expected_gen: u64, res: Result<(), String>) {
        if expected_gen != self.add_state.generation {
            return;
        }
        self.main.set_add_submitting(false);
        match res {
            Ok(()) => self.close_add_dialog(),
            Err(err) => {
                self.main.set_add_error_text(err.into());
            }
        }
    }

    fn settings_session_is_open(&self, session: u64) -> bool {
        self.main.get_settings_open() && self.settings_session_id == session
    }

    fn close_settings_dialog(&self) {
        self.main.set_settings_open(false);
        self.main.set_set_speed_unit_bits(self.speed_unit_bits);
        self.main.set_set_proxy_password("".into());
        self.main.set_set_debrid_user("".into());
        self.main.set_set_debrid_secret("".into());
        self.main.set_set_pair_code("".into());
        self.main.set_set_site_login_password("".into());
        self.main.invoke_focus_shortcuts();
    }

    fn sync_network_secrets(&self, settings: &AppSettings) {
        self.main
            .set_set_proxy_has_password(settings.proxy.has_password);
        let rows = settings
            .site_logins
            .iter()
            .map(view_model::site_login_row)
            .collect();
        sync_vec_model_by(&self.site_logins_model, rows, PartialEq::eq);
    }

    fn load_network_settings(&self, settings: &AppSettings) {
        let proxy = &settings.proxy;
        self.main.set_set_proxy_mode_index(match proxy.mode {
            ProxyMode::Direct => 0,
            ProxyMode::System => 1,
            ProxyMode::Manual => 2,
        });
        self.main
            .set_set_proxy_url(proxy.url.as_deref().unwrap_or_default().into());
        self.main
            .set_set_proxy_username(proxy.username.as_deref().unwrap_or_default().into());
        self.main
            .set_set_proxy_bypass_hosts(proxy.bypass_hosts.join(", ").into());
        self.main.set_set_proxy_apply_to_media(proxy.apply_to_media);
        self.main.set_set_proxy_password("".into());
        self.reset_site_login_form();
        self.main.set_set_network_editing(false);
        self.sync_network_secrets(settings);
        self.main
            .set_set_site_logins(self.site_logins_model.clone().into());

        let cookies = &settings.cookie_passthrough;
        self.main.set_set_cookies_enabled(cookies.enabled);
        let browser = NETWORK_COOKIE_BROWSERS
            .iter()
            .position(|&browser| browser == cookies.browser);
        self.main
            .set_set_cookies_browser_index(browser.unwrap_or(0) as i32);
        self.main
            .set_set_cookies_allowed_hosts(cookies.allowed_hosts.join(", ").into());
        self.main
            .set_set_auto_discover_checksums(settings.auto_discover_checksums);
        self.main
            .set_set_delete_to_recycle_bin(settings.delete_to_recycle_bin);
        self.main
            .set_set_speed_unit_bits(settings.speed_unit == "bits");
        self.main.set_set_stats_enabled(settings.stats_enabled);
        self.main.set_set_default_cookies_file(
            settings
                .default_cookies_file
                .as_deref()
                .unwrap_or_default()
                .into(),
        );
        self.main
            .set_set_defer_helper_updates_on_metered(settings.defer_helper_updates_on_metered);

        let media = &settings.media_power;
        self.main.set_set_media_embed_metadata(media.embed_metadata);
        self.main
            .set_set_media_embed_thumbnail(media.embed_thumbnail);
        self.main.set_set_media_embed_chapters(media.embed_chapters);
        self.main.set_set_media_split_chapters(media.split_chapters);
        self.main
            .set_set_media_filename_template(media.filename_template.as_str().into());
        self.main
            .set_set_media_sponsorblock_text(media.sponsorblock_remove.join(", ").into());
    }

    fn read_network_settings(&self, settings: &mut AppSettings) -> Result<(), String> {
        let proxy = &mut settings.proxy;
        proxy.mode = match self.main.get_set_proxy_mode_index() {
            1 => ProxyMode::System,
            2 => ProxyMode::Manual,
            _ => ProxyMode::Direct,
        };
        proxy.url = optional_text(&self.main.get_set_proxy_url());
        proxy.username = optional_text(&self.main.get_set_proxy_username());
        proxy.bypass_hosts = view_model::split_list(&self.main.get_set_proxy_bypass_hosts());
        proxy.apply_to_media = self.main.get_set_proxy_apply_to_media();

        let cookies = &mut settings.cookie_passthrough;
        cookies.enabled = self.main.get_set_cookies_enabled();
        cookies.browser = NETWORK_COOKIE_BROWSERS
            [self.main.get_set_cookies_browser_index().clamp(0, 3) as usize]
            .into();
        cookies.allowed_hosts = view_model::split_list(&self.main.get_set_cookies_allowed_hosts());
        settings.auto_discover_checksums = self.main.get_set_auto_discover_checksums();
        settings.delete_to_recycle_bin = self.main.get_set_delete_to_recycle_bin();
        settings.speed_unit = if self.main.get_set_speed_unit_bits() {
            "bits".into()
        } else {
            "bytes".into()
        };
        settings.stats_enabled = self.main.get_set_stats_enabled();
        settings.default_cookies_file = optional_text(&self.main.get_set_default_cookies_file());
        settings.defer_helper_updates_on_metered =
            self.main.get_set_defer_helper_updates_on_metered();

        let media = &mut settings.media_power;
        media.embed_metadata = self.main.get_set_media_embed_metadata();
        media.embed_thumbnail = self.main.get_set_media_embed_thumbnail();
        media.embed_chapters = self.main.get_set_media_embed_chapters();
        media.split_chapters = self.main.get_set_media_split_chapters();
        media.filename_template = self
            .main
            .get_set_media_filename_template()
            .trim()
            .to_owned();
        media.sponsorblock_remove =
            view_model::split_list(&self.main.get_set_media_sponsorblock_text());
        crate::settings::normalize_phase4_network_and_media(settings)
            .map_err(|error| error.to_string())
    }

    fn reset_site_login_form(&self) {
        self.main.set_set_site_login_host("".into());
        self.main.set_set_site_login_scheme_index(0);
        self.main.set_set_site_login_username("".into());
        self.main.set_set_site_login_password("".into());
    }

    fn edit_network_secrets<F>(
        &mut self,
        operation: impl FnOnce(Arc<AppState>) -> F + Send + 'static,
        reset_login: bool,
    ) where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        if self.app.is_none()
            || !self.main.get_settings_open()
            || self.main.get_set_saving()
            || self.main.get_set_network_editing()
            || self.main.get_set_power_busy()
        {
            return;
        }
        self.main.set_set_network_editing(true);
        self.main.set_set_error_text("".into());
        let session = self.settings_session_id;
        self.queue_settings_operation(operation, move |ctrl, result| {
            if !ctrl.settings_session_is_open(session) {
                return;
            }
            ctrl.main.set_set_network_editing(false);
            match result {
                Ok(()) => {
                    if let Some(app) = &ctrl.app {
                        ctrl.sync_network_secrets(&app.settings());
                    }
                    if reset_login {
                        ctrl.reset_site_login_form();
                    }
                }
                Err(error) => ctrl.main.set_set_error_text(error.into()),
            }
        });
    }

    fn load_bittorrent_settings(&self, settings: &AppSettings) {
        let network = &settings.torrent_network;
        let seeding = &settings.torrent_seeding;
        self.main
            .set_set_bt_listen_port_start(network.listen_port_start.to_string().into());
        self.main
            .set_set_bt_listen_port_end(network.listen_port_end.to_string().into());
        self.main.set_set_bt_enable_dht(network.enable_dht);
        self.main.set_set_bt_enable_upnp(network.enable_upnp);
        self.main
            .set_set_bt_global_upload_kbps(format_upload_kib(network.global_upload_limit_bps));
        self.main.set_set_bt_socks5_proxy(
            network
                .socks5_proxy_url
                .as_deref()
                .unwrap_or_default()
                .into(),
        );
        self.main.set_set_bt_blocklist_path(
            network.blocklist_path.as_deref().unwrap_or_default().into(),
        );
        self.main
            .set_set_bt_vpn_kill_switch(network.vpn_kill_switch_enabled);
        self.main.set_set_bt_vpn_adapter_options(
            Rc::new(VecModel::from(vec![SharedString::from(CUSTOM_VPN_ADAPTER)])).into(),
        );
        self.main.set_set_bt_vpn_adapter_index(0);
        self.main.set_set_bt_vpn_adapter_custom(
            network
                .vpn_adapter_name
                .as_deref()
                .unwrap_or_default()
                .into(),
        );
        self.main.set_set_bt_adapters_refreshing(false);
        self.main.set_set_bt_max_seed_ratio(
            view_model::format_seed_ratio_hundredths(seeding.max_seed_ratio_hundredths).into(),
        );
        self.main.set_set_bt_max_seed_minutes(
            seeding
                .max_seed_minutes
                .map(|minutes| minutes.to_string())
                .unwrap_or_default()
                .into(),
        );
        self.main.set_set_bt_max_other_seeds(
            seeding
                .max_other_seeds
                .map(|seeds| seeds.to_string())
                .unwrap_or_default()
                .into(),
        );
        self.main
            .set_set_bt_stop_seeding_on_limit(seeding.stop_seeding_on_limit);
        self.main
            .set_set_bt_excluded_patterns(settings.torrent_excluded_patterns.join("\n").into());
        self.main
            .set_set_rss_feeds(self.rss_feeds_model.clone().into());
        self.sync_rss_feeds(&settings.rss_feeds);
        self.reset_new_rss_feed();
        self.main.set_set_rss_polling(false);
        self.main.set_set_rss_editing(false);
        self.set_rss_notice("", false);
    }

    fn selected_vpn_adapter(&self) -> SharedString {
        let index = self.main.get_set_bt_vpn_adapter_index();
        if index > 0 {
            if let Some(adapter) = self
                .main
                .get_set_bt_vpn_adapter_options()
                .row_data(index as usize)
            {
                return adapter;
            }
        }
        self.main.get_set_bt_vpn_adapter_custom()
    }

    fn refresh_vpn_adapters(&self) {
        let Some(app) = self.app.clone() else { return };
        if self.main.get_set_bt_adapters_refreshing() {
            return;
        }
        self.main.set_set_bt_adapters_refreshing(true);
        let session = self.settings_session_id;
        self.runtime.spawn(async move {
            let adapters = app.list_network_adapters().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.settings_session_is_open(session) {
                        return;
                    }
                    let selected = ctrl.selected_vpn_adapter();
                    let index = adapters.iter().position(|name| name == selected.as_str());
                    let options: Vec<SharedString> =
                        std::iter::once(SharedString::from(CUSTOM_VPN_ADAPTER))
                            .chain(adapters.into_iter().map(SharedString::from))
                            .collect();
                    if index.is_none() {
                        ctrl.main.set_set_bt_vpn_adapter_custom(selected);
                    }
                    ctrl.main
                        .set_set_bt_vpn_adapter_options(Rc::new(VecModel::from(options)).into());
                    ctrl.main
                        .set_set_bt_vpn_adapter_index(index.map_or(0, |index| index as i32 + 1));
                    ctrl.main.set_set_bt_adapters_refreshing(false);
                });
            });
        });
    }

    fn browse_blocklist(&self) {
        let owner = hwnd_of(self.main.window());
        let session = self.settings_session_id;
        std::thread::spawn(move || {
            if let Some(path) = win32::pick_blocklist_file(owner) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        if ctrl.settings_session_is_open(session) {
                            ctrl.main.set_set_bt_blocklist_path(path.into());
                        }
                    });
                });
            }
        });
    }

    fn read_bittorrent_settings(&self, settings: &mut AppSettings) -> Result<(), &'static str> {
        let network = &mut settings.torrent_network;
        network.listen_port_start = self
            .main
            .get_set_bt_listen_port_start()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port == 0 || (1024..u16::MAX).contains(port))
            .ok_or("Enter 0 to disable listening or a start port from 1024 to 65534.")?;
        network.listen_port_end = if network.listen_port_start == 0 {
            0
        } else {
            self.main
                .get_set_bt_listen_port_end()
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|&port| port >= network.listen_port_start)
                .ok_or("Enter an end port at or above the start port, up to 65535.")?
        };
        network.enable_dht = self.main.get_set_bt_enable_dht();
        network.enable_upnp = self.main.get_set_bt_enable_upnp();
        let upload = self.main.get_set_bt_global_upload_kbps();
        if upload != format_upload_kib(network.global_upload_limit_bps) {
            network.global_upload_limit_bps = parse_upload_kib(&upload)?;
        }
        network.socks5_proxy_url = optional_text(&self.main.get_set_bt_socks5_proxy());
        network.blocklist_path = optional_text(&self.main.get_set_bt_blocklist_path());
        network.vpn_kill_switch_enabled = self.main.get_set_bt_vpn_kill_switch();
        network.vpn_adapter_name = optional_text(&self.selected_vpn_adapter());

        let seeding = &mut settings.torrent_seeding;
        seeding.max_seed_ratio_hundredths =
            view_model::parse_seed_ratio_hundredths(&self.main.get_set_bt_max_seed_ratio())?;
        seeding.max_seed_minutes = optional_text(&self.main.get_set_bt_max_seed_minutes())
            .map(|raw| {
                raw.parse::<u32>()
                    .ok()
                    .filter(|&minutes| minutes <= 525_600)
                    .ok_or("Enter a whole seeding duration up to 525600 minutes.")
            })
            .transpose()?
            .filter(|&minutes| minutes != 0);
        seeding.max_other_seeds = optional_text(&self.main.get_set_bt_max_other_seeds())
            .map(|raw| {
                raw.parse::<u32>()
                    .ok()
                    .filter(|&seeds| seeds <= 10_000)
                    .ok_or("Enter a whole seed count up to 10000.")
            })
            .transpose()?
            .filter(|&seeds| seeds != 0);
        seeding.stop_seeding_on_limit = self.main.get_set_bt_stop_seeding_on_limit();
        settings.torrent_excluded_patterns =
            slipstream_torrent::ExcludedFilePatterns::from_multiline(
                &self.main.get_set_bt_excluded_patterns(),
            )
            .patterns()
            .to_vec();
        Ok(())
    }

    fn set_rss_notice(&self, message: impl Into<SharedString>, error: bool) {
        self.main.set_set_rss_notice(message.into());
        self.main.set_set_rss_notice_error(error);
    }

    fn reset_new_rss_feed(&self) {
        self.main.set_set_new_rss_name("".into());
        self.main.set_set_new_rss_url("".into());
        self.main.set_set_new_rss_include("".into());
        self.main.set_set_new_rss_exclude("".into());
        self.main.set_set_new_rss_interval("30".into());
    }

    fn add_rss_feed(&mut self) {
        let Some(name) = optional_text(&self.main.get_set_new_rss_name()) else {
            self.set_rss_notice("Enter a feed name.", true);
            return;
        };
        let Some(feed_url) = optional_text(&self.main.get_set_new_rss_url()) else {
            self.set_rss_notice("Enter a feed URL.", true);
            return;
        };
        let interval = self.main.get_set_new_rss_interval();
        let Ok(poll_interval_minutes @ 5..=1440) = interval.trim().parse::<u16>() else {
            self.set_rss_notice("Enter a polling interval from 5 to 1440 minutes.", true);
            return;
        };
        let rule = RssFeedRule {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            feed_url,
            include_pattern: self.main.get_set_new_rss_include().trim().to_owned(),
            exclude_pattern: self.main.get_set_new_rss_exclude().trim().to_owned(),
            save_dir: None,
            poll_interval_minutes,
            enabled: true,
            auto_start: true,
            last_checked_at: None,
            last_error: None,
            ..Default::default()
        };
        self.edit_rss_feeds(move |rules| rules.push(rule), true);
    }

    fn rss_busy(&self) -> bool {
        self.main.get_set_saving()
            || self.main.get_set_rss_polling()
            || self.main.get_set_rss_editing()
    }

    fn edit_rss_feeds(
        &mut self,
        edit: impl FnOnce(&mut Vec<RssFeedRule>) + Send + 'static,
        added: bool,
    ) {
        if self.app.is_none() || self.rss_busy() {
            return;
        }
        let session = self.settings_session_id;
        self.main.set_set_rss_editing(true);
        self.set_rss_notice("", false);
        self.queue_settings_save(
            move |settings| edit(&mut settings.rss_feeds),
            move |ctrl, result| {
                if !ctrl.settings_session_is_open(session) {
                    return;
                }
                ctrl.main.set_set_rss_editing(false);
                match result {
                    Ok(()) => {
                        if added {
                            ctrl.reset_new_rss_feed();
                        }
                        if let Some(app) = &ctrl.app {
                            ctrl.sync_rss_feeds(&app.settings().rss_feeds);
                        }
                    }
                    Err(error) => ctrl.set_rss_notice(error, true),
                }
            },
        );
    }

    fn poll_rss_now(&self) {
        let Some(app) = self.app.clone() else { return };
        if self.rss_busy() {
            return;
        }
        let session = self.settings_session_id;
        self.main.set_set_rss_polling(true);
        self.set_rss_notice("", false);
        self.runtime.spawn(async move {
            let result = app.poll_rss_feeds_now().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.settings_session_is_open(session) {
                        return;
                    }
                    ctrl.main.set_set_rss_polling(false);
                    ctrl.sync_rss_feeds(&app.settings().rss_feeds);
                    match result {
                        Ok(1) => ctrl.set_rss_notice("Added 1 torrent.", false),
                        Ok(count) => ctrl.set_rss_notice(format!("Added {count} torrents."), false),
                        Err(error) => ctrl.set_rss_notice(error, true),
                    }
                });
            });
        });
    }

    fn open_create_torrent(&mut self) {
        if self.app.is_none() || self.main.get_create_torrent_open() {
            return;
        }
        self.create_torrent_session_id = self.create_torrent_session_id.wrapping_add(1);
        self.main.set_create_torrent_source_path("".into());
        self.main.set_create_torrent_output_path("".into());
        self.main.set_create_torrent_trackers_text("".into());
        self.main
            .set_create_torrent_piece_size_index(view_model::piece_length_index_from_kib(0));
        self.main.set_create_torrent_private_torrent(false);
        self.main.set_create_torrent_comment("".into());
        self.main.set_create_torrent_error_text("".into());
        self.main.set_create_torrent_success_text("".into());
        self.main.set_create_torrent_creating(false);
        self.main.set_create_torrent_open(true);
    }

    fn create_torrent_session_is_open(&self, session: u64) -> bool {
        self.main.get_create_torrent_open() && self.create_torrent_session_id == session
    }

    fn browse_create_torrent(&self, picker: CreateTorrentPicker) {
        if self.main.get_create_torrent_creating() {
            return;
        }
        let session = self.create_torrent_session_id;
        let owner = hwnd_of(self.main.window());
        let source = self.main.get_create_torrent_source_path().to_string();
        std::thread::spawn(move || {
            let result = match picker {
                CreateTorrentPicker::SourceFile => Ok(win32::pick_torrent_source_file(owner)),
                CreateTorrentPicker::SourceFolder => win32::pick_folder(
                    owner,
                    optional_text(&source),
                    "Select the torrent source folder",
                ),
                CreateTorrentPicker::Output => {
                    let name = Path::new(source.trim())
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("download");
                    Ok(win32::pick_save_torrent_file(
                        owner,
                        &format!("{name}.torrent"),
                    ))
                }
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.create_torrent_session_is_open(session) {
                        return;
                    }
                    match result {
                        Ok(Some(path)) => {
                            match picker {
                                CreateTorrentPicker::SourceFile
                                | CreateTorrentPicker::SourceFolder => {
                                    ctrl.main.set_create_torrent_source_path(path.into());
                                }
                                CreateTorrentPicker::Output => {
                                    ctrl.main.set_create_torrent_output_path(path.into());
                                    ctrl.main.set_create_torrent_success_text("".into());
                                }
                            }
                            ctrl.main.set_create_torrent_error_text("".into());
                        }
                        Ok(None) => {}
                        Err(error) => ctrl
                            .main
                            .set_create_torrent_error_text(error.to_string().into()),
                    }
                });
            });
        });
    }

    fn create_torrent(&self) {
        let Some(app) = self.app.clone() else { return };
        if self.main.get_create_torrent_creating()
            || !self.main.get_create_torrent_success_text().is_empty()
        {
            return;
        }
        let request = CreateTorrentRequest {
            source_path: self.main.get_create_torrent_source_path().trim().to_owned(),
            output_path: self.main.get_create_torrent_output_path().trim().to_owned(),
            trackers: self
                .main
                .get_create_torrent_trackers_text()
                .split(['\n', ';', ','])
                .filter_map(optional_text)
                .collect(),
            piece_length_kib: view_model::piece_length_kib_from_index(
                self.main.get_create_torrent_piece_size_index(),
            ),
            private: self.main.get_create_torrent_private_torrent(),
            comment: optional_text(&self.main.get_create_torrent_comment()),
        };
        if request.source_path.is_empty() || request.output_path.is_empty() {
            self.main
                .set_create_torrent_error_text("Choose a source and an output file.".into());
            return;
        }
        let session = self.create_torrent_session_id;
        self.main.set_create_torrent_creating(true);
        self.main.set_create_torrent_error_text("".into());
        self.runtime.spawn(async move {
            let result = app.create_torrent_file(request).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.create_torrent_session_is_open(session) {
                        return;
                    }
                    ctrl.main.set_create_torrent_creating(false);
                    match result {
                        Ok(torrent) => ctrl.main.set_create_torrent_success_text(
                            format!(
                                "Created {} ({} files, {} pieces).",
                                torrent.output_path, torrent.file_count, torrent.piece_count
                            )
                            .into(),
                        ),
                        Err(error) => ctrl.main.set_create_torrent_error_text(error.into()),
                    }
                });
            });
        });
    }

    fn populate_settings_dialog_fields(&mut self, s: AppSettings) {
        self.load_bittorrent_settings(&s);
        self.load_power_settings(&s);
        self.load_network_settings(&s);
        self.main.set_set_theme_index(match s.theme {
            ThemeMode::System => 0,
            ThemeMode::Dark => 1,
            ThemeMode::Light => 2,
        });
        self.main.set_set_accent_index(match s.accent {
            AccentMode::Blue => 0,
            AccentMode::Mono => 1,
        });
        self.main
            .set_set_default_download_dir(display_path(&s.default_download_dir).into());
        self.main
            .set_set_default_connections(s.default_connections.to_string().into());
        self.main
            .set_set_max_concurrent(s.max_concurrent_downloads.to_string().into());
        self.main.set_set_speed_limit_mbps(
            s.global_speed_limit_bps
                .map(|bps| {
                    format!("{:.2}", bps as f64 / 1_048_576.0)
                        .trim_end_matches('0')
                        .trim_end_matches('.')
                        .to_owned()
                })
                .unwrap_or_default()
                .into(),
        );
        self.main.set_set_close_to_tray(s.close_to_tray_hibernate);
        self.main.set_set_hide_tray_icon(s.hide_tray_icon);
        self.main.set_set_show_row_numbers(s.show_row_numbers);
        self.main.set_set_show_seeds_column(s.show_seeds_column);
        self.main.set_set_auto_defender_scan(s.auto_defender_scan);
        self.main.set_set_monitor_clipboard(s.monitor_clipboard);
        self.main
            .set_set_click_n_load_enabled(s.click_n_load_active());
        self.main.set_set_launch_on_startup(s.launch_on_startup);
        self.main.set_set_launch_minimized(s.launch_minimized);
        self.main.set_set_notify_on_complete(s.notify_on_complete);
        self.main.set_set_sound_on_complete(s.sound_on_complete);
        self.main.set_set_show_drop_basket(s.show_drop_basket);
        self.main
            .set_set_show_download_dialog(s.show_download_dialog);
        self.main
            .set_set_show_progress_dialog(s.show_progress_dialog);
        self.main
            .set_set_auto_close_progress_dialog(s.auto_close_progress_dialog);
        self.main
            .set_set_show_complete_dialog(s.show_complete_dialog);
        self.main.set_set_update_mode_index(match s.update_mode {
            UpdateMode::Auto => 0,
            UpdateMode::Manual => 1,
        });
        self.main
            .set_set_ytdlp_override(s.ytdlp_path.unwrap_or_default().into());
        self.main
            .set_set_ffmpeg_override(s.ffmpeg_path.unwrap_or_default().into());

        // Automation tab fields
        self.main.set_set_alt_speed_enabled(s.alt_speed_enabled);
        self.main.set_set_alt_speed_kbps(
            (s.alt_speed_limit_bps.unwrap_or(512 * 1024) / 1024)
                .max(16)
                .to_string()
                .into(),
        );
        self.main
            .set_set_schedule_mode_index(match s.schedule.mode {
                ScheduleMode::Disabled => 0,
                ScheduleMode::OffPeakWindow => 1,
                ScheduleMode::SnailWindow => 2,
            });
        self.main
            .set_set_schedule_start(format_minute_of_day(s.schedule.start_minute_of_day).into());
        self.main
            .set_set_schedule_end(format_minute_of_day(s.schedule.end_minute_of_day).into());
        self.main
            .set_set_schedule_weekdays(s.schedule.weekdays_only);
        self.main.set_set_schedule_limit_kbps(
            (s.schedule.window_speed_limit_bps.unwrap_or(512 * 1024) / 1024)
                .max(16)
                .to_string()
                .into(),
        );
        self.main
            .set_set_schedule_pause_outside(s.schedule.post_window_pause);
        self.main
            .set_set_schedule_stop_torrents(s.schedule.stop_torrents_at_end);
        self.main.set_set_guard_enabled(s.bandwidth_guard.enabled);
        self.main
            .set_set_guard_fullscreen(s.bandwidth_guard.throttle_on_fullscreen);
        self.main
            .set_set_guard_pause(s.bandwidth_guard.pause_instead_of_throttle);
        self.main.set_set_guard_limit_kbps(
            (s.bandwidth_guard.guard_speed_limit_bps / 1024)
                .max(16)
                .to_string()
                .into(),
        );
        self.main
            .set_set_guard_processes(s.bandwidth_guard.watched_processes.join(", ").into());
        self.settings_initial_alt_speed = s.alt_speed_enabled;
        self.draft_queues = s.queues;
        self.draft_watch_folders = s.watch_folders;
        self.sync_settings_automation_models();
        self.main.set_set_new_queue_name("".into());
        self.main.set_set_new_queue_concurrent("2".into());
        self.main.set_set_new_queue_post_action(0);
        self.main.set_set_watch_delete_after_add(false);
        self.main
            .set_set_watch_post_action_index(match s.torrent_watch_post_action.as_str() {
                "rename" => 1,
                "recycle" => 2,
                _ => 0,
            });
        self.main.set_set_watch_save_dir(
            s.torrent_watch_save_dir
                .as_deref()
                .map(display_path)
                .unwrap_or_default()
                .into(),
        );
        let watch_queue_idx = s
            .torrent_watch_queue
            .as_deref()
            .and_then(|qid| self.draft_queues.iter().position(|q| q.id == qid))
            .map_or(0, |idx| idx as i32 + 1);
        self.main.set_set_watch_queue_index(watch_queue_idx);
        self.main
            .set_set_auto_extract_enabled(s.auto_extract.enabled);
        self.main
            .set_set_auto_extract_subfolder(s.auto_extract.create_subfolder);
        self.main
            .set_set_auto_extract_overwrite(s.auto_extract.overwrite_existing);
        self.main
            .set_set_auto_extract_delete(s.auto_extract.delete_archive_after_extract);
    }

    fn open_settings_dialog(&mut self) {
        if let Some(app) = &self.app {
            let s = app.settings();
            self.populate_settings_dialog_fields(s);
            self.main
                .set_set_show_drop_basket(self.main.get_show_drop_basket());
            self.settings_session_id = self.settings_session_id.wrapping_add(1);
            self.main.set_set_saving(false);
            self.main.set_set_backup_notice("".into());
            self.main.set_set_error_text("".into());
            self.refresh_toolchain_and_browsers();
        }
        self.main.set_settings_open(true);
        self.main.invoke_focus_settings();
        self.refresh_media_helpers();
        self.refresh_vpn_adapters();
    }

    fn refresh_toolchain_and_browsers(&mut self) {
        let Some(app) = &self.app else { return };
        let browsers = list_browsers(app.registry_base_key(), app.resource_dir());
        let b_models: Vec<BrowserCardModel> = browsers
            .into_iter()
            .map(|b| BrowserCardModel {
                id: match b.id {
                    BrowserKind::Chrome => "chrome",
                    BrowserKind::Edge => "edge",
                    BrowserKind::Brave => "brave",
                    BrowserKind::Firefox => "firefox",
                }
                .into(),
                name: b.name.into(),
                installed: b.installed,
                native_host_registered: b.native_host_registered,
                extension_id: b.extension_id.into(),
                bundled_extension_dir: b.bundled_extension_dir.unwrap_or_default().into(),
            })
            .collect();
        self.main
            .set_set_browsers(ModelRc::from(Rc::new(VecModel::from(b_models))));

        let app_c = app.clone();
        let session = self.settings_session_id;
        self.runtime.spawn(async move {
            let status = app_c.get_toolchain_status().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if ctrl.settings_session_is_open(session) {
                        ctrl.apply_toolchain_status(status);
                    }
                });
            });
        });
    }

    fn apply_toolchain_status(&mut self, st: ToolchainStatus) {
        let map_src = |src: ToolSource| -> (&'static str, i32) {
            match src {
                ToolSource::Missing => ("Missing", 3),
                ToolSource::Custom => ("Custom", 1),
                ToolSource::Managed => ("Managed", 2),
                ToolSource::Bundled => ("Bundled", 2),
                ToolSource::SystemPath => ("System", 0),
            }
        };
        let (y_l, y_t) = map_src(st.ytdlp_source);
        self.main.set_set_ytdlp_status_label(y_l.into());
        self.main.set_set_ytdlp_status_tone(y_t);
        self.main
            .set_set_ytdlp_version(st.ytdlp_version.unwrap_or_default().into());
        self.main
            .set_set_ytdlp_path(st.ytdlp_path.unwrap_or_default().into());

        let (f_l, f_t) = map_src(st.ffmpeg_source);
        self.main.set_set_ffmpeg_status_label(f_l.into());
        self.main.set_set_ffmpeg_status_tone(f_t);
        self.main
            .set_set_ffmpeg_version(st.ffmpeg_version.unwrap_or_default().into());
        self.main
            .set_set_ffmpeg_path(st.ffmpeg_path.unwrap_or_default().into());

        let (p_l, p_t) = map_src(st.ffprobe_source);
        self.main.set_set_ffprobe_status_label(p_l.into());
        self.main.set_set_ffprobe_status_tone(p_t);
        self.main
            .set_set_ffprobe_path(st.ffprobe_path.unwrap_or_default().into());
    }

    fn save_settings(&mut self) {
        let Some(app) = &self.app else { return };
        if self.main.get_set_saving()
            || self.main.get_set_rss_editing()
            || self.main.get_set_network_editing()
        {
            return;
        }
        let mut s = app.settings();
        if let Err(error) = self.read_bittorrent_settings(&mut s) {
            self.main.set_set_settings_tab(2);
            self.main.set_set_error_text(error.into());
            return;
        }
        if let Err(error) = self.read_network_settings(&mut s) {
            self.main.set_set_settings_tab(3);
            self.main.set_set_error_text(error.into());
            return;
        }
        if let Err(error) = self.read_power_settings(&mut s) {
            self.main.set_set_settings_tab(4);
            self.main.set_set_error_text(error.into());
            return;
        }
        s.theme = match self.main.get_set_theme_index() {
            0 => ThemeMode::System,
            2 => ThemeMode::Light,
            _ => ThemeMode::Dark,
        };
        s.accent = if self.main.get_set_accent_index() == 1 {
            AccentMode::Mono
        } else {
            AccentMode::Blue
        };
        s.default_download_dir = self.main.get_set_default_download_dir().to_string();
        s.default_connections = self
            .main
            .get_set_default_connections()
            .to_string()
            .trim()
            .parse::<u8>()
            .unwrap_or(16)
            .clamp(1, 32);
        s.max_concurrent_downloads = self
            .main
            .get_set_max_concurrent()
            .to_string()
            .trim()
            .parse::<u8>()
            .unwrap_or(4)
            .clamp(1, 32);
        s.global_speed_limit_bps =
            match parse_speed_limit_slider_mbps(&self.main.get_set_speed_limit_mbps()) {
                Ok(bps) => bps,
                Err(msg) => {
                    self.main.set_set_error_text(msg.into());
                    return;
                }
            };
        s.close_to_tray_hibernate = self.main.get_set_close_to_tray();
        s.hide_tray_icon = self.main.get_set_hide_tray_icon();
        s.show_row_numbers = self.main.get_set_show_row_numbers();
        s.show_seeds_column = self.main.get_set_show_seeds_column();
        s.auto_defender_scan = self.main.get_set_auto_defender_scan();
        s.monitor_clipboard = self.main.get_set_monitor_clipboard();
        s.click_n_load_enabled = self.main.get_set_click_n_load_enabled();
        s.cnl.enabled = s.click_n_load_enabled;
        s.launch_on_startup = self.main.get_set_launch_on_startup();
        s.launch_minimized = self.main.get_set_launch_minimized();
        s.notify_on_complete = self.main.get_set_notify_on_complete();
        s.sound_on_complete = self.main.get_set_sound_on_complete();
        s.show_drop_basket = self.main.get_set_show_drop_basket();
        s.show_download_dialog = self.main.get_set_show_download_dialog();
        s.show_progress_dialog = self.main.get_set_show_progress_dialog();
        s.auto_close_progress_dialog = self.main.get_set_auto_close_progress_dialog();
        s.show_complete_dialog = self.main.get_set_show_complete_dialog();
        s.update_mode = if self.main.get_set_update_mode_index() == 1 {
            UpdateMode::Manual
        } else {
            UpdateMode::Auto
        };
        let y_ov = self.main.get_set_ytdlp_override().to_string();
        s.ytdlp_path = if y_ov.trim().is_empty() {
            None
        } else {
            Some(y_ov)
        };
        let f_ov = self.main.get_set_ffmpeg_override().to_string();
        s.ffmpeg_path = if f_ov.trim().is_empty() {
            None
        } else {
            Some(f_ov)
        };

        let parse_kbps = |raw: &str, fallback: u64| -> Result<u64, String> {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(fallback);
            }
            let val: u64 = trimmed
                .parse()
                .map_err(|_| "Speed limits in KiB/s must be whole numbers.".to_owned())?;
            if val == 0 {
                return Err("Speed limits in KiB/s must be at least 16 KiB/s.".into());
            }
            Ok((val.clamp(16, 4_194_303)) * 1024)
        };
        let alt_bps = match parse_kbps(&self.main.get_set_alt_speed_kbps(), 512 * 1024) {
            Ok(v) => v,
            Err(msg) => {
                self.main.set_set_error_text(msg.into());
                return;
            }
        };
        let sched_start = match parse_minute_of_day(&self.main.get_set_schedule_start()) {
            Ok(m) => m,
            Err(msg) => {
                self.main.set_set_error_text(msg.into());
                return;
            }
        };
        let sched_end = match parse_minute_of_day(&self.main.get_set_schedule_end()) {
            Ok(m) => m,
            Err(msg) => {
                self.main.set_set_error_text(msg.into());
                return;
            }
        };
        let sched_bps = match parse_kbps(&self.main.get_set_schedule_limit_kbps(), 512 * 1024) {
            Ok(v) => v,
            Err(msg) => {
                self.main.set_set_error_text(msg.into());
                return;
            }
        };
        let guard_bps = match parse_kbps(&self.main.get_set_guard_limit_kbps(), 256 * 1024) {
            Ok(v) => v,
            Err(msg) => {
                self.main.set_set_error_text(msg.into());
                return;
            }
        };

        s.alt_speed_enabled = self.main.get_set_alt_speed_enabled();
        s.alt_speed_limit_bps = Some(alt_bps);
        s.schedule.mode = match self.main.get_set_schedule_mode_index() {
            1 => ScheduleMode::OffPeakWindow,
            2 => ScheduleMode::SnailWindow,
            _ => ScheduleMode::Disabled,
        };
        s.schedule.start_minute_of_day = sched_start;
        s.schedule.end_minute_of_day = sched_end;
        s.schedule.weekdays_only = self.main.get_set_schedule_weekdays();
        s.schedule.window_speed_limit_bps = Some(sched_bps);
        s.schedule.post_window_pause = self.main.get_set_schedule_pause_outside();
        s.schedule.stop_torrents_at_end = self.main.get_set_schedule_stop_torrents();
        s.bandwidth_guard.enabled = self.main.get_set_guard_enabled();
        s.bandwidth_guard.throttle_on_fullscreen = self.main.get_set_guard_fullscreen();
        s.bandwidth_guard.pause_instead_of_throttle = self.main.get_set_guard_pause();
        s.bandwidth_guard.guard_speed_limit_bps = guard_bps;
        s.bandwidth_guard.watched_processes = self
            .main
            .get_set_guard_processes()
            .split(',')
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
        s.queues = self.draft_queues.clone();
        s.watch_folders = self.draft_watch_folders.clone();
        s.torrent_watch_post_action = match self.main.get_set_watch_post_action_index() {
            1 => "rename",
            2 => "recycle",
            _ => "keep",
        }
        .into();
        s.torrent_watch_save_dir = optional_text(&self.main.get_set_watch_save_dir());
        s.torrent_watch_queue = usize::try_from(self.main.get_set_watch_queue_index())
            .ok()
            .and_then(|idx| idx.checked_sub(1))
            .and_then(|idx| self.draft_queues.get(idx))
            .map(|q| q.id.clone());
        s.auto_extract = slipstream_protocol::AutoExtractSettings {
            enabled: self.main.get_set_auto_extract_enabled(),
            create_subfolder: self.main.get_set_auto_extract_subfolder(),
            delete_archive_after_extract: self.main.get_set_auto_extract_delete(),
            overwrite_existing: self.main.get_set_auto_extract_overwrite(),
        };

        if s.monitor_clipboard {
            self.last_clipboard_seq = win32::clipboard_sequence_number();
        }

        self.main.set_set_saving(true);
        self.main.set_set_error_text("".into());
        let session = self.settings_session_id;
        let alt_speed_changed = s.alt_speed_enabled != self.settings_initial_alt_speed;
        let password = self.main.get_set_proxy_password();
        let password = (!password.is_empty()).then(|| Some(password.to_string()));
        self.queue_settings_operation(
            move |app| async move {
                app.update_settings_with_proxy_password(password, move |settings| {
                    s.compact_table_view = settings.compact_table_view;
                    s.sort_column.clone_from(&settings.sort_column);
                    s.sort_ascending = settings.sort_ascending;
                    s.categories.clone_from(&settings.categories);
                    s.rss_feeds = std::mem::take(&mut settings.rss_feeds);
                    s.debrid_accounts = std::mem::take(&mut settings.debrid_accounts);
                    s.site_rules = std::mem::take(&mut settings.site_rules);
                    s.aria2.secret_key.clone_from(&settings.aria2.secret_key);
                    s.site_logins = std::mem::take(&mut settings.site_logins);
                    s.dialog_positions = std::mem::take(&mut settings.dialog_positions);
                    if !alt_speed_changed {
                        s.alt_speed_enabled = settings.alt_speed_enabled;
                    }
                    for q in &mut s.queues {
                        if let Some(live) = settings.queues.iter().find(|live| live.id == q.id) {
                            q.paused = live.paused;
                        }
                    }
                    *settings = s;
                })
                .await
            },
            move |ctrl, result| {
                if !ctrl.settings_session_is_open(session) {
                    return;
                }
                ctrl.main.set_set_saving(false);
                match result {
                    Ok(()) => {
                        ctrl.close_settings_dialog();
                        ctrl.refresh_theme_from_settings();
                    }
                    Err(error) => ctrl.main.set_set_error_text(error.into()),
                }
            },
        );
    }

    fn check_updates(&mut self, startup: bool) {
        let Some(app) = &self.app else { return };
        let portable = slipstream_native_host::token::portable_data_directory().is_some();
        self.main.set_set_update_portable(portable);
        self.main.set_set_update_checking(true);
        self.main.set_set_update_error("".into());
        if !startup {
            self.main
                .set_set_update_status_text("Checking GitHub releases...".into());
        }
        let app_c = app.clone();
        self.runtime.spawn(async move {
            let res = updater::check_for_updates(crate::desktop_version(), startup, &app_c).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    ctrl.main.set_set_update_checking(false);
                    match res {
                        Ok(Some(status)) => {
                            ctrl.main.set_set_update_available(status.available);
                            if status.available {
                                let v = status.version.unwrap_or_default();
                                ctrl.main
                                    .set_set_update_version_label(format!("v{v}").into());
                                ctrl.main
                                    .set_set_update_notes(status.notes.unwrap_or_default().into());
                                let action = if portable {
                                    "download as a ZIP"
                                } else {
                                    "install"
                                };
                                ctrl.main.set_set_update_status_text(
                                    format!("SlipStream v{v} is ready to {action}.").into(),
                                );
                            } else if !startup {
                                ctrl.main.set_set_update_status_text(
                                    format!(
                                        "SlipStream v{} is up to date.",
                                        status.current_version
                                    )
                                    .into(),
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            if !startup {
                                ctrl.main.set_set_update_error(
                                    friendly_updater_error("check for updates", err).into(),
                                );
                            }
                        }
                    }
                });
            });
        });
    }

    fn install_update(&mut self) {
        let Some(app) = &self.app else { return };
        self.main.set_set_update_error("".into());
        if slipstream_native_host::token::portable_data_directory().is_some() {
            let release_page =
                Path::new("https://github.com/CipherVaults/SlipStream/releases/latest");
            if win32::open_file(release_page).is_err() {
                self.main.set_set_update_error(
                    "Could not open GitHub. Get the portable ZIP from the SlipStream release page."
                        .into(),
                );
            } else {
                self.main.set_set_update_status_text(
                    "Close SlipStream before replacing the portable app files. Keep SlipStreamData in place."
                        .into(),
                );
            }
            return;
        }
        self.main.set_set_update_installing(true);
        let app_c = app.clone();
        self.runtime.spawn(async move {
            let res = updater::install_update(
                app_c.clone(),
                crate::desktop_version(),
                |prog: UpdateProgress| {
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| {
                            let pct = match prog.total_bytes {
                                Some(tot) if tot > 0 => {
                                    (prog.downloaded_bytes as f32 / tot as f32).clamp(0.0, 1.0)
                                }
                                _ => 0.0,
                            };
                            let stage_label = match prog.stage {
                                UpdateProgressStage::Downloading => "Downloading installer",
                                UpdateProgressStage::Verifying => "Verifying Minisign signature",
                                UpdateProgressStage::Installing => "Launching silent installer",
                            };
                            ctrl.main.set_set_update_progress_percent(pct);
                            ctrl.main.set_set_update_progress_text(
                                format!("{stage_label}: {}", format_bytes(prog.downloaded_bytes))
                                    .into(),
                            );
                        });
                    });
                },
            )
            .await;
            match res {
                Ok(true) => {
                    app_c.quit().await;
                }
                Ok(false) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| ctrl.main.set_set_update_installing(false));
                    });
                }
                Err(err) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| {
                            ctrl.main.set_set_update_installing(false);
                            ctrl.main.set_set_update_error(err.into());
                        });
                    });
                }
            }
        });
    }

    fn update_palette_actions(&mut self) {
        let q = self
            .main
            .get_palette_query()
            .to_string()
            .to_ascii_lowercase();
        let all = [
            ("add", "Add Download", "Ctrl+N"),
            ("pause_all", "Pause / Resume All Transfers", ""),
            ("toggle_theme", "Toggle Light / Dark Theme", ""),
            ("settings", "Open Settings", ""),
            ("export_urls", "Export URLs", ""),
            ("check_updates", "Check for Updates", ""),
            ("about", "About SlipStream", ""),
            ("hibernate", "Hibernate to System Tray", ""),
        ];
        let models: Vec<PaletteActionModel> = all
            .into_iter()
            .filter(|(id, label, _)| {
                (*id != "export_urls" || !self.selection.selected_ids.is_empty())
                    && (q.is_empty() || label.to_ascii_lowercase().contains(&q))
            })
            .map(|(id, lbl, hint)| PaletteActionModel {
                id: id.into(),
                label: lbl.into(),
                hint: hint.into(),
            })
            .collect();
        self.main
            .set_palette_actions(ModelRc::from(Rc::new(VecModel::from(models))));
        self.main.set_palette_selected_index(0);
    }
    fn start_exit_countdown(&mut self) {
        self.exit_countdown_remaining = 10;
        self.main.set_exit_countdown_seconds(10);
        self.main.set_exit_countdown_active(true);
        self.show_main_window();
        self.exit_countdown_timer
            .start(TimerMode::Repeated, Duration::from_secs(1), || {
                with_controller(|ctrl| {
                    if !ctrl.main.get_exit_countdown_active() {
                        ctrl.exit_countdown_timer.stop();
                        return;
                    }
                    ctrl.exit_countdown_remaining -= 1;
                    if ctrl.exit_countdown_remaining <= 0 {
                        ctrl.exit_countdown_timer.stop();
                        ctrl.exit_countdown_remaining = 0;
                        ctrl.main.set_exit_countdown_active(false);
                        if let Some(app) = ctrl.app.clone() {
                            ctrl.runtime.spawn(async move {
                                if app.has_active_work().await {
                                    let _ = slint::invoke_from_event_loop(|| {
                                        with_controller(|ctrl| {
                                            ctrl.show_toast(
                                                "Automatic exit canceled — active work in progress",
                                                false,
                                            );
                                        });
                                    });
                                } else {
                                    app.quit().await;
                                    let _ = slint::invoke_from_event_loop(|| {
                                        let _ = slint::quit_event_loop();
                                    });
                                }
                            });
                        } else {
                            let _ = slint::quit_event_loop();
                        }
                    } else {
                        ctrl.main
                            .set_exit_countdown_seconds(ctrl.exit_countdown_remaining);
                    }
                });
            });
    }

    fn cancel_exit_countdown(&mut self) {
        self.exit_countdown_timer.stop();
        self.exit_countdown_remaining = 0;
        self.main.set_exit_countdown_active(false);
        self.show_toast("Automatic exit canceled", false);
    }

    fn toggle_mini_mode(&mut self) {
        if let Some(mini) = self.mini_mode.as_ref().map(|m| m.clone_strong()) {
            if mini.window().is_visible() {
                self.remember_dialog_position("mini", mini.window(), 0);
                let _ = mini.hide();
                self.show_main_window();
                return;
            }
        } else {
            let Ok(mini) = MiniModeWindow::new() else {
                return;
            };
            let weak = mini.as_weak();
            let drag_armed = Arc::new(AtomicBool::new(false));
            let drag_armed_cb = drag_armed.clone();
            mini.on_start_drag(move || {
                if let Some(win) = weak.upgrade() {
                    drag_armed_cb.store(true, Ordering::Relaxed);
                    drag_slint_window(win.window());
                }
            });
            wire_remember_moved_position(&mini, "mini", 0, drag_armed, false);
            mini.window().on_close_requested(|| {
                with_controller(|ctrl| {
                    if let Some(m) = ctrl.mini_mode.as_ref().map(|m| m.clone_strong()) {
                        ctrl.remember_dialog_position("mini", m.window(), 0);
                    }
                });
                let _ = slint::invoke_from_event_loop(|| {
                    with_controller(ControllerState::show_main_window);
                });
                slint::CloseRequestResponse::HideWindow
            });
            mini.on_restore_clicked(|| {
                with_controller(|ctrl| {
                    if let Some(m) = ctrl.mini_mode.as_ref().map(|m| m.clone_strong()) {
                        ctrl.remember_dialog_position("mini", m.window(), 0);
                        let _ = m.hide();
                    }
                    ctrl.show_main_window();
                });
            });
            mini.on_close_clicked(|| {
                with_controller(|ctrl| {
                    if let Some(m) = ctrl.mini_mode.as_ref().map(|m| m.clone_strong()) {
                        ctrl.remember_dialog_position("mini", m.window(), 0);
                        let _ = m.hide();
                    }
                    ctrl.show_main_window();
                });
            });
            mini.on_pause_all_clicked(|| {
                with_controller(|ctrl| ctrl.set_all_paused(true));
            });
            mini.on_resume_all_clicked(|| {
                with_controller(|ctrl| ctrl.set_all_paused(false));
            });
            mini.set_items(self.mini_mode_items_model.clone().into());
            self.mini_mode = Some(mini);
        }
        let saved = self.saved_dialog_position("mini");
        if let Some(mini) = &self.mini_mode {
            set_win_theme!(mini, self.is_light, self.is_mono);
            let _ = mini.show();
            apply_native_window_chrome(mini.window());
            win32::position_window_at(hwnd_of(mini.window()), saved, 0);
            let _ = self.main.hide();
        }
        self.sync_mini_mode();
    }

    fn sync_mini_mode(&mut self) {
        let Some(mini) = &self.mini_mode else { return };
        if !mini.window().is_visible() {
            return;
        }
        let Some(batch) = &self.last_batch else {
            return;
        };
        let speed_bits = self.speed_unit_bits;
        mini.set_speed_text(format_speed_with_unit(batch.aggregate_down_bps, speed_bits).into());
        mini.set_active_count(batch.active_count as i32);

        let mut total_downloaded = 0u64;
        let mut total_bytes = 0u64;
        let mut rows = Vec::new();
        for t in &batch.transfers {
            if matches!(
                t.status,
                TransferStatus::Active
                    | TransferStatus::Probing
                    | TransferStatus::Remuxing
                    | TransferStatus::Paused
                    | TransferStatus::Queued
            ) {
                total_downloaded = total_downloaded.saturating_add(t.downloaded_bytes);
                if let Some(tb) = t.total_bytes {
                    total_bytes = total_bytes.saturating_add(tb);
                }
                if rows.len() < 4 {
                    let (pct, _) = format_transfer_percent(t);
                    rows.push(MiniTransferRowModel {
                        id: t.id.clone().into(),
                        filename: t.filename.clone().into(),
                        percent: pct,
                        speed_text: format_speed_with_unit(t.download_speed_bps, speed_bits).into(),
                        is_paused: t.status == TransferStatus::Paused,
                    });
                }
            }
        }
        let overall = if total_bytes > 0 {
            ((total_downloaded as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };
        mini.set_overall_percent(overall);
        sync_vec_model_by(&self.mini_mode_items_model, rows, PartialEq::eq);
    }

    fn open_stats_dialog(&mut self) {
        let Some(app) = &self.app else {
            self.main.set_stats_open(true);
            return;
        };
        let speed_bits = app.settings().speed_unit == "bits";
        self.main.set_stats_enabled(app.settings().stats_enabled);
        match app.get_statistics() {
            Ok(summary) => {
                self.main.set_stats_total_downloaded(
                    format_bytes(summary.total_downloaded_bytes).into(),
                );
                self.main
                    .set_stats_total_uploaded(format_bytes(summary.total_uploaded_bytes).into());
                self.main
                    .set_stats_completed_count(summary.completed_count.to_string().into());
                self.main
                    .set_stats_failed_count(summary.failed_count.to_string().into());
                self.main.set_stats_peak_speed(
                    format_speed_with_unit(summary.peak_download_bps, speed_bits).into(),
                );
                let host_rows: Vec<HostStatRowModel> = summary
                    .top_hosts
                    .into_iter()
                    .map(|h| HostStatRowModel {
                        host: h.host.into(),
                        downloaded_text: format_bytes(h.downloaded_bytes).into(),
                        completed_text: h.completed_count.to_string().into(),
                        failed_text: h.failed_count.to_string().into(),
                        reliability_text: format!("{:.0}%", h.reliability_pct).into(),
                    })
                    .collect();
                self.main
                    .set_stats_top_hosts(ModelRc::new(VecModel::from(host_rows)));
            }
            Err(err) => {
                self.show_toast(format!("Could not load statistics: {err}"), true);
            }
        }
        self.main.set_stats_open(true);
    }

    fn stats_toggle_enabled(&mut self, enabled: bool) {
        if self.app.is_none() {
            return;
        }
        self.main.set_stats_enabled(enabled);
        self.main.set_set_stats_enabled(enabled);
        self.queue_settings_save(
            move |settings| {
                settings.stats_enabled = enabled;
            },
            move |ctrl, result| {
                if let Err(error) = result {
                    let actual = ctrl
                        .app
                        .as_ref()
                        .map_or(!enabled, |app| app.settings().stats_enabled);
                    ctrl.main.set_stats_enabled(actual);
                    ctrl.main.set_set_stats_enabled(actual);
                    ctrl.show_toast(
                        format!("Could not update statistics setting: {error}"),
                        true,
                    );
                }
            },
        );
    }

    fn stats_reset(&mut self) {
        let Some(app) = &self.app else { return };
        match app.reset_statistics() {
            Ok(()) => {
                self.open_stats_dialog();
                self.show_toast("Download statistics reset", false);
            }
            Err(err) => self.show_toast(format!("Could not reset statistics: {err}"), true),
        }
    }

    fn remove_missing_completed(&mut self) {
        let Some(app) = self.app.clone() else { return };
        self.runtime.spawn(async move {
            let removed = app.remove_missing_completed().await;
            let batch = app.snapshot().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    ctrl.apply_telemetry(batch);
                    ctrl.show_toast(
                        format!("Removed {removed} missing completed transfer(s)"),
                        false,
                    );
                });
            });
        });
    }

    fn change_transfer_connections(&mut self, id: &str, delta: i32) {
        let Some(app) = self.app.clone() else { return };
        if let Some(t) = self.transfer(id) {
            if t.kind != TransferKind::Http
                || matches!(
                    t.status,
                    TransferStatus::Completed | TransferStatus::Canceled
                )
            {
                return;
            }
        }
        let target = self
            .transfer(id)
            .map(|t| compute_next_connections(t, delta))
            .unwrap_or_else(|| (1 + delta).clamp(1, 32) as u8);
        let id = id.to_owned();
        self.runtime.spawn(async move {
            let id_for_call = id.clone();
            let res = tokio::task::spawn_blocking(move || {
                app.set_transfer_connections(&id_for_call, target)
            })
            .await
            .map_err(|err| format!("Connection update task failed: {err}"))
            .and_then(|inner| inner);
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(applied) => {
                        if let Some(batch) = ctrl.last_batch.as_mut() {
                            if let Some(t) = batch.transfers.iter_mut().find(|t| t.id == id) {
                                t.max_connections = applied;
                            }
                        }
                        if let Some(entry) = ctrl.progress_windows.get_mut(&id) {
                            entry.snapshot.max_connections = applied;
                            entry.window.set_connections_count(i32::from(applied));
                        }
                        ctrl.refresh_views();
                        ctrl.show_toast(format!("Connections adjusted to {applied}"), false);
                    }
                    Err(err) => {
                        ctrl.show_toast(format!("Could not adjust connections: {err}"), true);
                    }
                });
            });
        });
    }

    fn preview_transfer(&mut self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        self.runtime.spawn(async move {
            let res = app.preview_transfer(&id).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(slipstream_media::PreviewReadiness::Ready { .. }) => {
                        ctrl.show_toast("Opened preview in default player", false);
                    }
                    Ok(slipstream_media::PreviewReadiness::Buffering {
                        available_bytes,
                        required_bytes,
                    }) => {
                        ctrl.show_toast(
                            format!(
                                "Preview buffering: {} / {} downloaded",
                                format_bytes(available_bytes),
                                format_bytes(required_bytes)
                            ),
                            false,
                        );
                    }
                    Ok(slipstream_media::PreviewReadiness::Unavailable { reason }) => {
                        ctrl.show_toast(format!("Preview unavailable: {reason}"), true);
                    }
                    Err(err) => ctrl.show_toast(format!("Preview failed: {err}"), true),
                });
            });
        });
    }

    fn browse_add_cookies(&mut self) {
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn_blocking(move || {
            if let Some(path) = win32::pick_cookies_file(owner) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| ctrl.main.set_add_cookies_file_path(path.into()));
                });
            }
        });
    }

    fn browse_default_cookies(&mut self) {
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn_blocking(move || {
            if let Some(path) = win32::pick_cookies_file(owner) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| ctrl.main.set_set_default_cookies_file(path.into()));
                });
            }
        });
    }

    fn run_diagnostics(&mut self) {
        let Some(app) = self.app.clone() else { return };
        self.main.set_set_diagnostics_running(true);
        self.runtime.spawn(async move {
            let report = app.run_diagnostics().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    ctrl.main.set_set_diagnostics_running(false);
                    let rows: Vec<DiagnosticCheckRowModel> = report
                        .checks
                        .into_iter()
                        .map(|c| DiagnosticCheckRowModel {
                            name: c.name.into(),
                            status: c.status.into(),
                            detail: c.detail.into(),
                            ok: c.ok,
                        })
                        .collect();
                    ctrl.main
                        .set_set_diagnostics_checks(ModelRc::new(VecModel::from(rows)));
                    ctrl.show_toast(
                        if report.all_ok {
                            "Health self-check passed"
                        } else {
                            "Health self-check found items needing attention"
                        },
                        !report.all_ok,
                    );
                });
            });
        });
    }

    fn export_transfer_sspart(&mut self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        let default_name = self
            .transfer(&id)
            .map(|t| format!("{}.sspart", t.filename))
            .unwrap_or_else(|| "transfer.sspart".into());
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn(async move {
            let picked = tokio::task::spawn_blocking(move || {
                win32::pick_sspart_file(true, Some(&default_name), owner)
            })
            .await
            .ok()
            .flatten();
            let Some(path) = picked else { return };
            let res = app.export_transfer_sspart(&id, Path::new(&path)).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(m) => ctrl.show_toast(
                        format!(
                            "Exported {} ({})",
                            m.filename,
                            format_bytes(m.part_size_bytes)
                        ),
                        false,
                    ),
                    Err(e) => ctrl.show_toast(format!("Could not export .sspart: {e}"), true),
                });
            });
        });
    }

    fn import_transfer_sspart(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn(async move {
            let picked =
                tokio::task::spawn_blocking(move || win32::pick_sspart_file(false, None, owner))
                    .await
                    .ok()
                    .flatten();
            let Some(path) = picked else { return };
            let res = app.import_transfer_sspart(Path::new(&path), None).await;
            let batch = app.snapshot().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    ctrl.apply_telemetry(batch);
                    match res {
                        Ok(_) => ctrl.show_toast("Imported .sspart transfer (paused)", false),
                        Err(e) => ctrl.show_toast(format!("Could not import .sspart: {e}"), true),
                    }
                });
            });
        });
    }

    fn export_download_list(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn(async move {
            let picked = tokio::task::spawn_blocking(move || {
                win32::pick_json_backup_file(true, Some("slipstream-downloads.json"), owner)
            })
            .await
            .ok()
            .flatten();
            let Some(path) = picked else { return };
            let res = app.export_download_list_backup(Path::new(&path)).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(count) => ctrl.show_toast(format!("Exported {count} downloads"), false),
                    Err(e) => ctrl.show_toast(format!("Export failed: {e}"), true),
                });
            });
        });
    }

    fn import_download_list(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn(async move {
            let picked = tokio::task::spawn_blocking(move || {
                win32::pick_json_backup_file(false, None, owner)
            })
            .await
            .ok()
            .flatten();
            let Some(path) = picked else { return };
            let res = app
                .import_download_list_backup_detailed(Path::new(&path))
                .await;
            let batch = app.snapshot().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    ctrl.apply_telemetry(batch);
                    match res {
                        Ok(summary) if summary.added > 0 && summary.skipped > 0 => {
                            ctrl.show_toast(
                                format!(
                                    "Imported {} downloads (paused), skipped {}",
                                    summary.added, summary.skipped
                                ),
                                false,
                            );
                        }
                        Ok(summary) if summary.added > 0 => {
                            ctrl.show_toast(
                                format!(
                                    "Imported {} downloads from backup (paused)",
                                    summary.added
                                ),
                                false,
                            );
                        }
                        Ok(summary) if summary.skipped > 0 => {
                            let reason = summary
                                .errors
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "All backup entries were skipped.".into());
                            ctrl.show_toast(
                                format!("Skipped {} backup entries: {reason}", summary.skipped),
                                true,
                            );
                        }
                        Ok(_) => ctrl.show_toast("No downloads found in backup", false),
                        Err(e) => ctrl.show_toast(format!("Import failed: {e}"), true),
                    }
                });
            });
        });
    }

    fn preview_granular_settings(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn_blocking(move || {
            let Some(path) = win32::pick_json_backup_file(false, None, owner) else {
                return;
            };
            let res = app.preview_settings_backup(Path::new(&path));
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(preview) => {
                        ctrl.main.set_set_granular_backup_path(path.into());
                        ctrl.main.set_set_granular_backup_summary(
                            format!(
                                "Backup v{} — {}",
                                preview.app_version,
                                preview.summary_lines.join(" | ")
                            )
                            .into(),
                        );
                    }
                    Err(e) => ctrl.show_toast(format!("Could not read backup: {e}"), true),
                });
            });
        });
    }

    fn apply_granular_settings(&mut self) {
        let Some(app) = self.app.clone() else { return };
        if self.main.get_set_saving() {
            return;
        }
        let path = self.main.get_set_granular_backup_path().to_string();
        if path.is_empty() {
            return;
        }
        use crate::transfer_backup::SettingsSection;
        let mut sections = Vec::new();
        if self.main.get_set_import_sec_general() {
            sections.push(SettingsSection::General);
        }
        if self.main.get_set_import_sec_appearance() {
            sections.push(SettingsSection::Appearance);
        }
        if self.main.get_set_import_sec_network() {
            sections.push(SettingsSection::Network);
        }
        if self.main.get_set_import_sec_torrent() {
            sections.push(SettingsSection::Torrent);
        }
        if self.main.get_set_import_sec_media() {
            sections.push(SettingsSection::Media);
        }
        if self.main.get_set_import_sec_automation() {
            sections.push(SettingsSection::Automation);
        }
        if self.main.get_set_import_sec_categories() {
            sections.push(SettingsSection::Categories);
        }
        if self.main.get_set_import_sec_queues() {
            sections.push(SettingsSection::Queues);
        }
        let session = self.settings_session_id;
        let current_tab = self.main.get_set_settings_tab();
        self.runtime.spawn(async move {
            let res = app
                .import_settings_sections(Path::new(&path), &sections)
                .await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(updated) => {
                        ctrl.load_preferences(&updated);
                        ctrl.refresh_theme_from_settings();
                        if ctrl.settings_session_is_open(session) {
                            ctrl.populate_settings_dialog_fields(updated);
                            ctrl.main.set_set_settings_tab(current_tab);
                            ctrl.main.set_set_granular_backup_path("".into());
                            ctrl.main.set_set_granular_backup_summary("".into());
                            ctrl.main.invoke_focus_settings();
                        }
                        ctrl.show_toast("Imported selected settings sections", false);
                    }
                    Err(e) => ctrl.show_toast(format!("Granular import failed: {e}"), true),
                });
            });
        });
    }

    fn torrent_file_filter_changed(&mut self, filter: String) {
        self.torrent_file_filter = filter.trim().to_ascii_lowercase();
        self.refresh_inspector_files();
    }

    fn torrent_cycle_file_priority(&mut self, id: &str, index: i32, current: i32) {
        let Some(app) = self.app.clone() else { return };
        let Ok(file_index) = usize::try_from(index) else {
            return;
        };
        let next = match (current + 1) % 4 {
            0 => slipstream_torrent::FilePriority::Skip,
            1 => slipstream_torrent::FilePriority::Normal,
            2 => slipstream_torrent::FilePriority::High,
            _ => slipstream_torrent::FilePriority::Maximum,
        };
        let id = id.to_owned();
        self.runtime.spawn(async move {
            let res = app.set_torrent_file_priority(&id, file_index, next).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(()) => {
                        ctrl.torrent_file_priorities
                            .entry(id.clone())
                            .or_default()
                            .insert(file_index, next);
                        let selected = next != slipstream_torrent::FilePriority::Skip;
                        if let Some(files) = ctrl.torrent_files.get_mut(&id) {
                            if let Some(file) = files.iter_mut().find(|f| f.index == file_index) {
                                file.selected = selected;
                            }
                        }
                        if let Some(selection) = ctrl.torrent_file_selections.get_mut(&id) {
                            if selected {
                                selection.insert(file_index);
                            } else {
                                selection.remove(&file_index);
                            }
                        }
                        if ctrl.selection.selected_id.as_deref() == Some(&id) {
                            ctrl.refresh_inspector_files();
                        }
                        ctrl.poll_torrent_files(id);
                        ctrl.show_toast(format!("File priority set to {next:?}"), false);
                    }
                    Err(e) => ctrl.show_toast(format!("Could not set priority: {e}"), true),
                });
            });
        });
    }

    fn torrent_rename_entry(&mut self, id: &str, old_path: &str, new_path: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        let old_p = old_path.trim().to_owned();
        let new_p = new_path.trim().to_owned();
        self.runtime.spawn(async move {
            let res = app.rename_torrent_entry(&id, &old_p, &new_p).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(()) => {
                        ctrl.main.set_torrent_rename_old("".into());
                        ctrl.main.set_torrent_rename_new("".into());
                        ctrl.poll_torrent_files(id);
                        ctrl.show_toast("Torrent entry renamed", false);
                    }
                    Err(e) => ctrl.show_toast(format!("Rename failed: {e}"), true),
                });
            });
        });
    }

    fn torrent_add_peer(&mut self, id: &str, addr: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        let addr = addr.trim().to_owned();
        self.runtime.spawn(async move {
            let res = app.add_torrent_peer(&id, &addr).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(sock) => {
                        ctrl.main.set_torrent_add_peer_input("".into());
                        ctrl.show_toast(format!("Added peer {sock}"), false);
                    }
                    Err(e) => ctrl.show_toast(format!("Could not add peer: {e}"), true),
                });
            });
        });
    }

    fn torrent_ban_peer(&mut self, ip: &str) {
        let Some(app) = self.app.clone() else { return };
        let ip = ip.trim().to_owned();
        self.runtime.spawn(async move {
            let res = app.ban_torrent_peer(&ip).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(()) => {
                        ctrl.main.set_torrent_ban_peer_input("".into());
                        ctrl.show_toast(format!("Banned peer {ip}"), false);
                    }
                    Err(e) => ctrl.show_toast(format!("Could not ban peer: {e}"), true),
                });
            });
        });
    }

    fn torrent_save_file_as(&mut self, id: &str) {
        let Some(app) = self.app.clone() else { return };
        let id = id.to_owned();
        let default_name = self
            .transfer(&id)
            .map(|t| sanitize_torrent_export_filename(&t.filename))
            .unwrap_or_else(|| "export.torrent".into());
        let owner = hwnd_of(self.main.window());
        self.runtime.spawn(async move {
            if let Err(err) = app.can_export_torrent_file(&id).await {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.show_toast(format!("Could not save .torrent: {err}"), true);
                    });
                });
                return;
            }
            let picked = tokio::task::spawn_blocking(move || {
                win32::pick_save_torrent_file(owner, &default_name)
            })
            .await
            .ok()
            .flatten();
            let Some(path) = picked else { return };
            let res = app.save_torrent_file_as(&id, Path::new(&path)).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(bytes) => ctrl.show_toast(format!("Saved .torrent ({bytes} bytes)"), false),
                    Err(e) => ctrl.show_toast(format!("Could not save .torrent: {e}"), true),
                });
            });
        });
    }

    fn torrent_set_max_seeds(&mut self, id: &str, text: &str) {
        let Some(app) = self.app.clone() else { return };
        let parsed = if text.trim().is_empty() {
            Ok(None)
        } else {
            text.trim()
                .parse::<u32>()
                .ok()
                .filter(|&seeds| seeds <= 10_000)
                .map(|seeds| (seeds != 0).then_some(seeds))
                .ok_or_else(|| {
                    "Enter a whole seed count up to 10000, or 0 / blank for global".to_owned()
                })
        };
        let value = match parsed {
            Ok(v) => v,
            Err(e) => {
                self.show_toast(e, true);
                return;
            }
        };
        let id = id.to_owned();
        self.runtime.spawn(async move {
            let res = app.set_torrent_max_other_seeds(&id, value).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| match res {
                    Ok(()) => ctrl.show_toast("Updated torrent max other seeds", false),
                    Err(e) => ctrl.show_toast(format!("Could not update seed cap: {e}"), true),
                });
            });
        });
    }
}

fn sanitize_torrent_export_filename(name: &str) -> String {
    let trimmed = name.trim();
    let without_ext = trimmed
        .len()
        .checked_sub(8)
        .filter(|&i| trimmed.is_char_boundary(i) && trimmed[i..].eq_ignore_ascii_case(".torrent"))
        .map_or(trimmed, |i| &trimmed[..i]);
    let mut sanitized = String::with_capacity(without_ext.len());
    for ch in without_ext.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            sanitized.push('_');
        } else {
            sanitized.push(ch);
        }
    }
    let stem = sanitized.trim().trim_end_matches(['.', ' ']);
    if stem.is_empty() {
        "export.torrent".into()
    } else {
        format!("{stem}.torrent")
    }
}

async fn fetch_probe_thumbnail_rgba(app: &AppState, raw_url: &str) -> Option<(u32, u32, Vec<u8>)> {
    const MAX_THUMBNAIL_BYTES: usize = 2 * 1024 * 1024;
    const MAX_REDIRECTS: usize = 3;

    let mut candidates = vec![raw_url.trim().to_owned()];
    if let Ok(parsed) = url::Url::parse(raw_url.trim()) {
        if let Some(host) = parsed.host_str() {
            let lower_host = host.to_ascii_lowercase();
            let path = parsed.path();
            if (lower_host == "i.ytimg.com" || lower_host.ends_with(".ytimg.com"))
                && path.contains("/vi_webp/")
                && path.to_ascii_lowercase().ends_with(".webp")
            {
                let mut jpg_url = parsed.clone();
                let replaced = path.replacen("/vi_webp/", "/vi/", 1);
                let jpg_path = format!("{}.jpg", &replaced[..replaced.len() - 5]);
                jpg_url.set_path(&jpg_path);
                candidates.push(jpg_url.into());
            }
        }
    }

    let proxy = app.http_proxy_config().ok();
    let client = slipstream_engine::listing_client_with_proxy(proxy.as_ref(), false).ok()?;

    for candidate in candidates {
        let mut current = match slipstream_protocol::validate_http_url(&candidate) {
            Ok(url) if url.username().is_empty() && url.password().is_none() => url,
            _ => continue,
        };
        let mut body: Option<Vec<u8>> = None;
        for _hop in 0..=MAX_REDIRECTS {
            if crate::rss::check_http_host(&current, false).await.is_err() {
                break;
            }
            let Ok(mut resp) = client
                .get(current.clone())
                .timeout(Duration::from_secs(4))
                .send()
                .await
            else {
                break;
            };
            if resp.status().is_redirection() {
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    break;
                };
                let Ok(joined) = current.join(loc) else {
                    break;
                };
                let Ok(next) = slipstream_protocol::validate_http_url(joined.as_str()) else {
                    break;
                };
                if !next.username().is_empty() || next.password().is_some() {
                    break;
                }
                current = next;
                continue;
            }
            if !resp.status().is_success() {
                break;
            }
            if resp
                .content_length()
                .is_some_and(|len| len > MAX_THUMBNAIL_BYTES as u64)
            {
                break;
            }
            let mut buf = Vec::new();
            let mut ok = true;
            while let Ok(Some(chunk)) = resp.chunk().await {
                if buf.len().saturating_add(chunk.len()) > MAX_THUMBNAIL_BYTES {
                    ok = false;
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            if ok && !buf.is_empty() {
                body = Some(buf);
            }
            break;
        }
        let Some(bytes) = body else {
            continue;
        };
        let decoded = tokio::task::spawn_blocking(move || {
            let img = image::load_from_memory(&bytes).ok()?;
            let resized = img.thumbnail(192, 104).into_rgba8();
            let (w, h) = resized.dimensions();
            (w > 0 && h > 0).then(|| (w, h, resized.into_raw()))
        })
        .await
        .ok()
        .flatten();
        if decoded.is_some() {
            return decoded;
        }
    }
    None
}

fn wire_main_callbacks(main: &MainWindow) {
    power_settings::wire(main);
    let m = main.as_weak();
    main.on_start_drag(move || {
        if let Some(win) = m.upgrade() {
            drag_slint_window(win.window());
        }
    });

    let m = main.as_weak();
    main.on_start_resize(move |direction| {
        let direction = match direction {
            0 => ResizeDirection::North,
            1 => ResizeDirection::South,
            2 => ResizeDirection::West,
            3 => ResizeDirection::East,
            4 => ResizeDirection::NorthWest,
            5 => ResizeDirection::NorthEast,
            6 => ResizeDirection::SouthWest,
            7 => ResizeDirection::SouthEast,
            _ => return,
        };
        if let Some(win) = m.upgrade() {
            win.window().with_winit_window(|w| {
                if let Err(error) = w.drag_resize_window(direction) {
                    tracing::debug!(%error, "window resize could not start");
                }
            });
        }
    });

    let m = main.as_weak();
    main.on_minimize_window(move || {
        if let Some(win) = m.upgrade() {
            win.window().with_winit_window(|w| w.set_minimized(true));
        }
    });

    let m = main.as_weak();
    main.on_toggle_maximize_window(move || {
        with_controller(|ctrl| {
            if let Some(win) = m.upgrade() {
                ctrl.is_maximized = toggle_maximize_slint_window(win.window(), ctrl.is_maximized);
                ctrl.main.set_is_maximized(ctrl.is_maximized);
            }
        });
    });

    main.on_close_window(|| {
        with_controller(|ctrl| {
            let hibernate = ctrl
                .app
                .as_ref()
                .is_some_and(|a| a.settings().close_to_tray_hibernate);
            if hibernate && !ctrl.demo_mode && ctrl._tray_icon.is_some() {
                let _ = ctrl.main.hide();
            } else if let Some(app) = &ctrl.app {
                let app_c = app.clone();
                ctrl.runtime.spawn(async move {
                    app_c.quit().await;
                });
            } else {
                let _ = slint::quit_event_loop();
            }
        });
    });

    main.window().on_close_requested(|| {
        let mut hide = false;
        let mut demo_quit = false;
        with_controller(|ctrl| {
            if let Some(app) = &ctrl.app {
                if app.settings().close_to_tray_hibernate
                    && ctrl._tray_icon.is_some()
                    && !app.is_quitting()
                {
                    hide = true;
                } else {
                    let app_c = app.clone();
                    ctrl.runtime.spawn(async move {
                        app_c.quit().await;
                    });
                }
            } else {
                demo_quit = true;
            }
        });
        if demo_quit {
            let _ = slint::quit_event_loop();
        }
        let _ = hide;
        slint::CloseRequestResponse::HideWindow
    });

    main.on_nav_selected(|nav| {
        with_controller(|ctrl| {
            ctrl.main.set_active_nav(nav);
            ctrl.refresh_views();
        });
    });

    main.on_search_changed(|_| {
        with_controller(|ctrl| {
            ctrl.refresh_views();
        });
    });

    main.on_table_view_changed(|compact| {
        with_controller(|ctrl| {
            if ctrl.main.get_compact_table_view() != compact {
                ctrl.main.set_compact_table_view(compact);
                ctrl.refresh_views();
                ctrl.persist_preferences();
            }
        })
    });
    main.on_sort_changed(|column| {
        with_controller(|ctrl| {
            let column = view_model::transfer_sort_column(&column);
            let ascending = if ctrl.main.get_sort_column() == column {
                !ctrl.main.get_sort_ascending()
            } else {
                matches!(column, "name" | "eta" | "status" | "category")
            };
            ctrl.main.set_sort_column(column.into());
            ctrl.main.set_sort_ascending(ascending);
            ctrl.refresh_views();
            ctrl.persist_preferences();
        })
    });
    main.on_category_filter_changed(|category| {
        with_controller(|ctrl| {
            let next = if ctrl.main.get_active_category_filter() == category {
                "".into()
            } else {
                category
            };
            ctrl.main.set_active_category_filter(next);
            ctrl.refresh_views();
        })
    });
    main.on_tag_filter_changed(|tag| {
        with_controller(|ctrl| {
            let next = if ctrl.main.get_active_tag_filter() == tag {
                "".into()
            } else {
                tag
            };
            ctrl.main.set_active_tag_filter(next);
            ctrl.refresh_views();
        })
    });
    main.on_select_all_visible(|| {
        with_controller(|ctrl| {
            ctrl.selection.select_all();
            ctrl.refresh_views();
        })
    });
    main.on_clear_selection(|| {
        with_controller(|ctrl| {
            ctrl.selection.clear();
            ctrl.refresh_views();
        })
    });
    main.on_bulk_action(|action, value| {
        with_controller(|ctrl| ctrl.handle_bulk_action(&action, &value))
    });
    main.on_bulk_category(|index| {
        with_controller(|ctrl| {
            let ids = ctrl.selection.ordered_ids();
            if ids.len() > 1 {
                ctrl.main.set_bulk_editor(0);
                ctrl.dispatch_bulk_action(ids, BulkAction::Category(ctrl.category_at(index)));
            }
        })
    });
    main.on_apply_inspector_metadata(|| with_controller(ControllerState::save_inspector_metadata));
    main.on_toggle_drop_basket(|| with_controller(ControllerState::toggle_drop_basket));
    main.on_studio_mode_changed(|mode| {
        with_controller(|ctrl| {
            ctrl.main.set_studio_mode(mode);
            match mode {
                1 => ctrl.refresh_speed_graph(),
                2 => ctrl.refresh_logs(),
                _ => {}
            }
        })
    });
    main.on_graph_window_changed(|seconds| {
        with_controller(|ctrl| {
            ctrl.main.set_graph_window_seconds(seconds);
            ctrl.refresh_speed_graph();
        })
    });
    main.on_log_filter_changed(|level| {
        with_controller(|ctrl| {
            ctrl.main.set_log_level(level);
            ctrl.refresh_logs();
            ctrl.update_log_rows();
        })
    });
    main.on_log_action(|action| with_controller(|ctrl| ctrl.log_action(&action)));

    main.on_toggle_theme_clicked(|| {
        with_controller(|ctrl| {
            let next_light = !ctrl.is_light;
            ctrl.apply_theme(next_light, ctrl.is_mono);
            ctrl.queue_settings_save(
                move |settings| {
                    settings.theme = if next_light {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    }
                },
                |ctrl, result| {
                    if let Err(error) = result {
                        ctrl.refresh_theme_from_settings();
                        ctrl.show_toast(format!("Could not save the theme: {error}"), true);
                    }
                },
            );
        });
    });

    main.on_toggle_pause_all_clicked(|| {
        with_controller(|ctrl| ctrl.set_all_paused(!ctrl.main.get_all_paused()));
    });

    main.on_open_add_dialog_clicked(|| {
        with_controller(|ctrl| {
            ctrl.open_add_dialog_with_seed(OpenPickerEvent {
                url: None,
                headers: HashMap::new(),
            });
        });
    });

    main.on_open_settings_clicked(|| {
        with_controller(|ctrl| ctrl.open_settings_dialog());
    });
    main.on_open_grabber_clicked(|| with_controller(ControllerState::open_site_grabber));
    main.on_grabber_close_requested(|| with_controller(ControllerState::close_site_grabber));
    main.on_grabber_scan_clicked(|| with_controller(ControllerState::scan_site_grabber));
    main.on_grabber_import_clicked(|| with_controller(ControllerState::import_grabber_links));
    main.on_grabber_filters_changed(|| with_controller(ControllerState::refresh_grabber_rows));
    main.on_grabber_enqueue_selected_clicked(|| {
        with_controller(ControllerState::enqueue_grabber_selection)
    });
    main.on_grabber_select_all_clicked(|checked| {
        with_controller(|ctrl| {
            for (index, mut row) in ctrl.grabber_items_model.iter().enumerate() {
                if row.kind != "Already in list" && row.checked != checked {
                    row.checked = checked;
                    ctrl.grabber_items_model.set_row_data(index, row);
                }
            }
            ctrl.update_grabber_selection_count();
        });
    });
    main.on_grabber_clear_inbox_clicked(|| with_controller(ControllerState::clear_site_grabber));
    main.on_grabber_toggle_item_clicked(|index| {
        with_controller(|ctrl| {
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            if let Some(mut row) = ctrl.grabber_items_model.row_data(index) {
                if row.kind == "Already in list" {
                    return;
                }
                row.checked = !row.checked;
                ctrl.grabber_items_model.set_row_data(index, row);
                ctrl.update_grabber_selection_count();
            }
        });
    });

    main.on_open_palette_clicked(|| {
        with_controller(|ctrl| {
            ctrl.main.set_palette_query("".into());
            ctrl.update_palette_actions();
            ctrl.main.set_palette_open(true);
        });
    });

    main.on_apply_speed_limit_clicked(|raw| {
        with_controller(|ctrl| {
            let Some(app) = ctrl.app.clone() else { return };
            match parse_speed_limit_slider_mbps(&raw) {
                Ok(bps) => {
                    ctrl.dispatch_transfer_action("set global speed limit", true, async move {
                        app.set_speed_limit(bps).await
                    })
                }
                Err(error) => ctrl.show_toast(error, true),
            }
        });
    });

    main.on_select_transfer(|id| {
        with_controller(|ctrl| {
            ctrl.selection
                .click(&id, win32::is_ctrl_pressed(), win32::is_shift_pressed());
            ctrl.main.set_context_menu_open(false);
            ctrl.refresh_views();
        });
    });

    main.on_toggle_transfer_pause(|id, paused| {
        with_controller(|ctrl| ctrl.toggle_transfer_pause(&id, paused));
    });

    main.on_open_floating_progress(|id| {
        with_controller(|ctrl| ctrl.open_progress_dialog(&id));
    });

    main.on_open_context_menu(|id, x, y| {
        with_controller(|ctrl| {
            if ctrl.selection.selected_ids.contains(id.as_str()) {
                ctrl.selection.selected_id = Some(id.to_string());
            } else {
                ctrl.selection.select_only(&id);
            }
            ctrl.refresh_views();
            if ctrl.main.get_selected_id() == id {
                ctrl.main.set_context_menu_x(x);
                ctrl.main.set_context_menu_y(y);
                ctrl.main.set_context_menu_open(true);
            }
        });
    });

    main.on_stop_transfer(|id| {
        with_controller(|ctrl| ctrl.stop_transfer(&id));
    });

    main.on_request_remove_transfer(|id| {
        with_controller(|ctrl| ctrl.request_remove_transfer(&id));
    });

    main.on_confirm_remove_transfer(|id, delete_files| {
        with_controller(|ctrl| ctrl.confirm_remove_transfer(id.into(), delete_files));
    });

    main.on_open_stats_clicked(|| {
        with_controller(|ctrl| ctrl.open_stats_dialog());
    });
    main.on_stats_toggle_enabled(|enabled| {
        with_controller(|ctrl| ctrl.stats_toggle_enabled(enabled));
    });
    main.on_stats_reset_clicked(|| {
        with_controller(|ctrl| ctrl.stats_reset());
    });
    main.on_toggle_mini_mode_clicked(|| {
        with_controller(|ctrl| ctrl.toggle_mini_mode());
    });
    main.on_remove_missing_completed_clicked(|| {
        with_controller(|ctrl| ctrl.remove_missing_completed());
    });
    main.on_cancel_exit_countdown_clicked(|| {
        with_controller(|ctrl| ctrl.cancel_exit_countdown());
    });
    main.on_add_browse_cookies_clicked(|| {
        with_controller(|ctrl| ctrl.browse_add_cookies());
    });
    main.on_set_browse_default_cookies_clicked(|| {
        with_controller(|ctrl| ctrl.browse_default_cookies());
    });
    main.on_set_run_diagnostics_clicked(|| {
        with_controller(|ctrl| ctrl.run_diagnostics());
    });
    main.on_set_export_download_list_clicked(|| {
        with_controller(|ctrl| ctrl.export_download_list());
    });
    main.on_set_import_download_list_clicked(|| {
        with_controller(|ctrl| ctrl.import_download_list());
    });
    main.on_set_import_sspart_clicked(|| {
        with_controller(|ctrl| ctrl.import_transfer_sspart());
    });
    main.on_set_preview_granular_settings_clicked(|| {
        with_controller(|ctrl| ctrl.preview_granular_settings());
    });
    main.on_set_apply_granular_settings_clicked(|| {
        with_controller(|ctrl| ctrl.apply_granular_settings());
    });
    main.on_inspector_change_connections(|id, delta| {
        with_controller(|ctrl| ctrl.change_transfer_connections(&id, delta));
    });
    main.on_inspector_preview_transfer(|id| {
        with_controller(|ctrl| ctrl.preview_transfer(&id));
    });
    main.on_inspector_export_sspart(|id| {
        with_controller(|ctrl| ctrl.export_transfer_sspart(&id));
    });
    main.on_torrent_file_filter_changed(|text| {
        with_controller(|ctrl| ctrl.torrent_file_filter_changed(text.into()));
    });
    main.on_torrent_cycle_file_priority(|id, index, current| {
        with_controller(|ctrl| ctrl.torrent_cycle_file_priority(&id, index, current));
    });
    main.on_torrent_rename_entry(|id, old_path, new_path| {
        with_controller(|ctrl| ctrl.torrent_rename_entry(&id, &old_path, &new_path));
    });
    main.on_torrent_add_peer(|id, addr| {
        with_controller(|ctrl| ctrl.torrent_add_peer(&id, &addr));
    });
    main.on_torrent_ban_peer(|ip| {
        with_controller(|ctrl| ctrl.torrent_ban_peer(&ip));
    });
    main.on_torrent_save_file_as(|id| {
        with_controller(|ctrl| ctrl.torrent_save_file_as(&id));
    });
    main.on_torrent_set_max_seeds(|id, text| {
        with_controller(|ctrl| ctrl.torrent_set_max_seeds(&id, &text));
    });

    main.on_copy_transfer_url(|id| {
        with_controller(|ctrl| ctrl.copy_transfer_url(&id));
    });

    main.on_open_completed_file(|id| {
        with_controller(|ctrl| ctrl.open_completed_file(&id));
    });

    main.on_reveal_in_explorer(|id| {
        with_controller(|ctrl| ctrl.reveal_in_explorer(&id));
    });

    main.on_open_refresh_dialog(|id| {
        with_controller(|ctrl| {
            let tid = id.to_string();
            let filename = ctrl
                .last_batch
                .as_ref()
                .and_then(|b| b.transfers.iter().find(|t| t.id == tid))
                .map(|t| t.filename.clone())
                .unwrap_or_default();
            ctrl.refresh_target_id = Some(tid);
            ctrl.main.set_refresh_filename(filename.into());
            ctrl.main.set_refresh_url("".into());
            ctrl.main.set_refresh_error("".into());
            ctrl.main.set_refresh_open(true);
        });
    });

    main.on_open_verify_dialog(|id| {
        with_controller(|ctrl| {
            let tid = id.to_string();
            let filename = ctrl
                .last_batch
                .as_ref()
                .and_then(|b| b.transfers.iter().find(|t| t.id == tid))
                .map(|t| t.filename.clone())
                .unwrap_or_default();
            ctrl.verify_target_id = Some(tid);
            ctrl.main.set_verify_filename(filename.into());
            ctrl.main.set_verify_sha("".into());
            ctrl.main.set_verify_error("".into());
            ctrl.main.set_verify_open(true);
        });
    });

    main.on_toggle_playlist_expand(|pid| {
        with_controller(|ctrl| {
            let p = pid.to_string();
            if !ctrl.expanded_playlists.remove(&p) {
                ctrl.expanded_playlists.insert(p);
            }
            ctrl.refresh_views();
        });
    });

    main.on_toggle_playlist_pause(|pid, paused| {
        with_controller(|ctrl| {
            let Some(app) = ctrl.app.clone() else { return };
            let id = pid.to_string();
            let action = if paused {
                "resume playlist"
            } else {
                "pause playlist"
            };
            ctrl.dispatch_transfer_action(action, true, async move {
                if paused {
                    app.resume_playlist(&id).await
                } else {
                    app.pause_playlist(&id).await
                }
            });
        });
    });

    main.on_reveal_playlist_folder(|pid| {
        with_controller(|ctrl| {
            if let Some(app) = &ctrl.app {
                if let Err(error) = app.reveal_playlist_folder(&pid) {
                    ctrl.show_toast(format!("Could not open playlist folder: {error}"), true);
                }
            }
        });
    });

    main.on_toggle_torrent_file(|idx| {
        with_controller(|ctrl| {
            let Some(id) = ctrl.selection.selected_id.clone() else {
                return;
            };
            let Some(files) = ctrl.torrent_files.get(&id) else {
                return;
            };
            if idx < 0 || ctrl.torrent_file_apply_pending.contains(&id) {
                return;
            }
            let indices = ctrl.torrent_file_selections.entry(id).or_insert_with(|| {
                files
                    .iter()
                    .filter(|file| file.selected)
                    .map(|file| file.index)
                    .collect()
            });
            let index = idx as usize;
            if !indices.remove(&index) {
                indices.insert(index);
            }
            ctrl.refresh_inspector_files();
        });
    });

    main.on_select_torrent_files(|selected| {
        with_controller(|ctrl| {
            let Some(id) = ctrl.selection.selected_id.clone() else {
                return;
            };
            let Some(files) = ctrl.torrent_files.get(&id) else {
                return;
            };
            if !ctrl.torrent_file_apply_pending.contains(&id) {
                ctrl.torrent_file_selections.insert(
                    id,
                    files
                        .iter()
                        .filter(|_| selected)
                        .map(|file| file.index)
                        .collect(),
                );
                ctrl.refresh_inspector_files();
            }
        });
    });

    main.on_apply_torrent_files(|id| {
        with_controller(|ctrl| {
            let Some(app) = ctrl.app.clone() else { return };
            let Some(selection) = ctrl.torrent_file_selections.get(id.as_str()) else {
                return;
            };
            if selection.is_empty() {
                ctrl.show_toast("Select at least one torrent file to download.", true);
                return;
            }
            let mut indices: Vec<_> = selection.iter().copied().collect();
            indices.sort_unstable();
            let id = id.to_string();
            if !ctrl.torrent_file_apply_pending.insert(id.clone()) {
                return;
            }
            ctrl.torrent_files_pending.remove(&id);
            ctrl.refresh_inspector_files();
            ctrl.runtime.spawn(async move {
                let mut padding = HashSet::new();
                let result = loop {
                    if indices.is_empty() {
                        break Err("Select at least one downloadable torrent file.".into());
                    }
                    match app.set_torrent_files(&id, indices.clone()).await {
                        Ok(()) => break Ok(()),
                        Err(error) => {
                            // The file-list API reports selection without a padding flag.
                            // The daemon validates the entire selection before changing it.
                            let Some(position) = rejected_padding_file(&error)
                                .and_then(|index| indices.binary_search(&index).ok())
                            else {
                                break Err(error);
                            };
                            padding.insert(indices.remove(position));
                        }
                    }
                };
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.torrent_file_apply_pending.remove(&id);
                        if !padding.is_empty() {
                            if let Some(files) = ctrl.torrent_files.get_mut(&id) {
                                files.retain(|file| !padding.contains(&file.index));
                                ctrl.torrent_padding_files
                                    .entry(id.clone())
                                    .or_default()
                                    .extend(&padding);
                            }
                            if let Some(selection) = ctrl.torrent_file_selections.get_mut(&id) {
                                selection.retain(|index| !padding.contains(index));
                            }
                        }
                        match result {
                            Ok(()) => {
                                if let Some(files) = ctrl.torrent_files.get_mut(&id) {
                                    for file in files {
                                        file.selected = indices.binary_search(&file.index).is_ok();
                                    }
                                }
                                ctrl.torrent_file_selections.remove(&id);
                                ctrl.show_toast("Torrent file selection updated", false);
                            }
                            Err(error) => ctrl.show_toast(
                                format!("Could not apply torrent files: {error}"),
                                true,
                            ),
                        }
                        ctrl.refresh_inspector_files();
                    });
                });
            });
        });
    });

    main.on_force_recheck_torrent(|id| {
        with_controller(|ctrl| {
            ctrl.run_torrent_power_action(id.to_string(), TorrentPowerAction::Recheck)
        });
    });
    main.on_move_torrent_storage(|id| {
        with_controller(|ctrl| {
            ctrl.run_torrent_power_action(id.to_string(), TorrentPowerAction::MoveStorage)
        });
    });
    main.on_add_torrent_tracker(|id, tracker| {
        let trackers = view_model::split_list(&tracker);
        if !trackers.is_empty() {
            with_controller(|ctrl| {
                ctrl.run_torrent_power_action(
                    id.to_string(),
                    TorrentPowerAction::AddTrackers(trackers),
                )
            });
        }
    });
    main.on_reannounce_torrent(|id| {
        with_controller(|ctrl| {
            ctrl.run_torrent_power_action(id.to_string(), TorrentPowerAction::Reannounce)
        });
    });
    main.on_apply_torrent_upload_limit(|id, raw| {
        with_controller(|ctrl| {
            if !ctrl.main.get_torrent_upload_limit_loaded() {
                return;
            }
            match parse_upload_kib(&raw) {
                Ok(limit) => ctrl.run_torrent_power_action(
                    id.to_string(),
                    TorrentPowerAction::UploadLimit(limit),
                ),
                Err(error) => ctrl.show_toast(error, true),
            }
        });
    });

    main.on_add_close_requested(|| with_controller(ControllerState::close_add_dialog));

    main.on_add_batch_edited(|| {
        with_controller(|ctrl| ctrl.set_batch_text(ctrl.main.get_add_batch_text()))
    });
    main.on_add_batch_import(|| with_controller(|ctrl| ctrl.import_batch_file(None)));
    main.on_add_import_metalink_clicked(|| with_controller(|ctrl| ctrl.import_metalink()));

    main.on_add_source_edited(|txt| {
        with_controller(|ctrl| {
            let s = txt.to_string();
            ctrl.handle_add_source_changed(&s);
        });
    });

    main.on_add_preview_zip(|| {
        with_controller(|ctrl| {
            ctrl.preview_remote_zip(ctrl.main.get_add_source_text().trim().to_owned());
        })
    });
    remote_zip::wire_callbacks(main);
    main.on_add_probe_clicked(|| {
        with_controller(|ctrl| {
            if ctrl.main.get_add_is_torrent_input() {
                ctrl.trigger_torrent_preview();
            } else {
                ctrl.trigger_probe(None);
            }
        });
    });

    main.on_add_load_playlist_clicked(|| {
        with_controller(|ctrl| ctrl.trigger_probe(Some(true)));
    });

    main.on_add_choose_single_video_clicked(|| {
        with_controller(|ctrl| ctrl.choose_video_in_playlist(false));
    });

    main.on_add_choose_whole_playlist_clicked(|| {
        with_controller(|ctrl| ctrl.choose_video_in_playlist(true));
    });

    main.on_add_download_subtitles_only_clicked(|| {
        with_controller(|ctrl| ctrl.submit_quick_media_mode("subtitles_only"));
    });

    main.on_add_download_thumbnail_only_clicked(|| {
        with_controller(|ctrl| ctrl.submit_quick_media_mode("thumbnail_only"));
    });

    main.on_add_cancel_torrent_preview_clicked(|| {
        with_controller(|ctrl| {
            ctrl.cancel_torrent_preview();
            ctrl.main.set_add_error_text("".into());
        });
    });

    main.on_torrent_preview_file_toggled(|index| {
        with_controller(|ctrl| {
            if index >= 0 {
                let index = index as usize;
                let checked = &mut ctrl.add_state.checked_preview_files;
                if !checked.remove(&index) {
                    checked.insert(index);
                }
                ctrl.refresh_torrent_preview();
            }
        });
    });
    main.on_torrent_preview_select_all(|| with_controller(|ctrl| ctrl.select_preview_files(true)));
    main.on_torrent_preview_select_none(|| {
        with_controller(|ctrl| ctrl.select_preview_files(false))
    });
    main.on_torrent_preview_filter_edited(|_| {
        with_controller(|ctrl| ctrl.refresh_torrent_preview())
    });

    main.on_add_browse_torrent_clicked(|| {
        let mut owner = 0_isize;
        let mut initial = None;
        let mut generation = 0;
        with_controller(|ctrl| {
            owner = hwnd_of(ctrl.main.window());
            initial = ctrl.app.as_ref().map(|a| a.settings().default_download_dir);
            generation = ctrl.add_state.generation;
        });
        std::thread::spawn(move || {
            let picked = win32::pick_torrent_file(owner, initial);
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.main.get_add_open() || ctrl.add_state.generation != generation {
                        return;
                    }
                    match picked {
                        Ok(Some(path)) => {
                            ctrl.main.set_add_source_text(path.clone().into());
                            ctrl.handle_add_source_changed(&path);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            ctrl.main.set_add_error_text(err.to_string().into());
                        }
                    }
                });
            });
        });
    });

    main.on_add_browse_save_dir_clicked(|| {
        let mut owner = 0_isize;
        let mut initial = String::new();
        let mut generation = 0;
        let mut batch = false;
        with_controller(|ctrl| {
            owner = hwnd_of(ctrl.main.window());
            batch = ctrl.main.get_add_tab() == 4;
            initial = if batch {
                let current = ctrl.main.get_add_batch_save_dir();
                if current.trim().is_empty() {
                    ctrl.app.as_ref().map_or_else(String::new, |app| {
                        let settings = app.settings();
                        ctrl.category_at(ctrl.main.get_add_batch_category_index())
                            .map_or_else(
                                || settings.default_download_dir.clone(),
                                |id| {
                                    resolve_category_dir(&settings, &id)
                                        .to_string_lossy()
                                        .into_owned()
                                },
                            )
                    })
                } else {
                    current.to_string()
                }
            } else {
                ctrl.main.get_add_save_dir().to_string()
            };
            generation = ctrl.add_state.generation;
        });
        std::thread::spawn(move || {
            if let Ok(Some(path)) = win32::pick_download_folder(owner, Some(initial)) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        if ctrl.main.get_add_open() && ctrl.add_state.generation == generation {
                            let path = display_path(&path);
                            if batch {
                                ctrl.main.set_add_batch_save_dir(path.into());
                            } else {
                                ctrl.main.set_add_save_dir(path.into());
                            }
                        }
                    });
                });
            }
        });
    });

    main.on_add_format_selected(|fmt_id| {
        with_controller(|ctrl| {
            let sel = fmt_id.to_string();
            ctrl.add_state.selected_format_id = Some(sel.clone());
            if let Some(probe) = &ctrl.add_state.probe {
                let models: Vec<FormatOptionModel> = video_format_options(probe)
                    .iter()
                    .map(|f| FormatOptionModel {
                        format_id: f.format_id.clone().into(),
                        title: f.label.clone().into(),
                        detail: format_option_detail(f).into(),
                        selected: f.format_id == sel,
                    })
                    .collect();
                ctrl.main
                    .set_add_format_options(ModelRc::from(Rc::new(VecModel::from(models))));
            }
        });
    });

    main.on_add_playlist_item_toggled(|idx| {
        with_controller(|ctrl| {
            ctrl.main.set_add_playlist_video_numbers("".into());
            let key = idx as u32;
            let changed = ctrl
                .add_state
                .playlist_page_items()
                .find(|item| item.index == key)
                .map(select_playlist_entry);
            let Some(changed) = changed else {
                return;
            };
            if ctrl.add_state.whole_playlist {
                let selected = ctrl
                    .add_state
                    .playlist_page_items()
                    .map(|item| (item.index, select_playlist_entry(item)))
                    .collect();
                ctrl.add_state.checked_playlist = selected;
                ctrl.add_state.whole_playlist = false;
            }
            if ctrl.add_state.checked_playlist.remove(&key).is_none() {
                if ctrl.add_state.checked_playlist.len()
                    >= slipstream_media::probe::MAX_PLAYLIST_PREVIEW_ENTRIES
                {
                    ctrl.main.set_add_error_text(
                        "Use video numbers or Entire playlist to select more than 512 videos."
                            .into(),
                    );
                    return;
                }
                ctrl.add_state.checked_playlist.insert(key, changed);
            }
            ctrl.main.set_add_error_text("".into());
            ctrl.refresh_playlist_items_ui();
        });
    });

    main.on_add_playlist_select_all(|| {
        with_controller(|ctrl| {
            ctrl.main.set_add_playlist_video_numbers("".into());
            ctrl.add_state.whole_playlist = ctrl.add_state.probe.is_some();
            ctrl.add_state.checked_playlist.clear();
            ctrl.refresh_playlist_items_ui();
        });
    });

    main.on_add_playlist_page(|next| {
        with_controller(|ctrl| ctrl.change_playlist_page(next));
    });

    main.on_add_playlist_clear(|| {
        with_controller(|ctrl| {
            ctrl.main.set_add_playlist_video_numbers("".into());
            ctrl.add_state.whole_playlist = false;
            ctrl.add_state.checked_playlist.clear();
            ctrl.refresh_playlist_items_ui();
        });
    });

    main.on_add_subtitle_toggled(|lang| {
        with_controller(|ctrl| {
            let l = lang.to_string();
            if !ctrl.add_state.checked_subtitles.remove(&l) {
                ctrl.add_state.checked_subtitles.insert(l);
            }
            if let Some(probe) = &ctrl.add_state.probe {
                let sub_models: Vec<SubtitleItemModel> = probe
                    .subtitles
                    .iter()
                    .map(|s| SubtitleItemModel {
                        lang: s.lang.clone().into(),
                        label: format!("{} ({})", s.name, s.lang).into(),
                        is_auto: s.is_auto,
                        checked: ctrl.add_state.checked_subtitles.contains(&s.lang),
                    })
                    .collect();
                ctrl.main
                    .set_add_subtitles(ModelRc::from(Rc::new(VecModel::from(sub_models))));
            }
        });
    });

    main.on_add_submit_clicked(|| {
        with_controller(|ctrl| ctrl.submit_add_download());
    });

    // Settings Callbacks
    main.on_settings_close_requested(|| {
        with_controller(|ctrl| {
            if !ctrl.main.get_set_saving() {
                ctrl.close_settings_dialog();
            }
        });
    });

    main.on_settings_save_clicked(|| {
        with_controller(|ctrl| ctrl.save_settings());
    });
    main.on_settings_clear_proxy_password_clicked(|| {
        with_controller(|ctrl| {
            ctrl.main.set_set_proxy_password("".into());
            if ctrl.main.get_set_proxy_has_password() {
                ctrl.edit_network_secrets(
                    |app| async move { app.set_proxy_password(None).await },
                    false,
                );
            }
        });
    });
    main.on_settings_add_site_login_clicked(|| {
        with_controller(|ctrl| {
            let host_pattern = ctrl.main.get_set_site_login_host().trim().to_owned();
            let password = ctrl.main.get_set_site_login_password();
            if host_pattern.is_empty() || password.is_empty() {
                return;
            }
            let entry = SiteLoginEntry {
                host_pattern,
                username: ctrl.main.get_set_site_login_username().trim().to_owned(),
                auth_scheme: if ctrl.main.get_set_site_login_scheme_index() == 1 {
                    SiteAuthScheme::Bearer
                } else {
                    SiteAuthScheme::Basic
                },
                ..Default::default()
            };
            let password = password.to_string();
            ctrl.edit_network_secrets(
                move |app| async move { app.upsert_site_login(entry, Some(password)).await },
                true,
            );
        });
    });
    main.on_settings_delete_site_login_clicked(|id| {
        with_controller(|ctrl| {
            let id = id.to_string();
            ctrl.edit_network_secrets(
                move |app| async move { app.delete_site_login(&id).await },
                false,
            );
        });
    });

    main.on_settings_browse_blocklist_clicked(|| with_controller(|ctrl| ctrl.browse_blocklist()));
    main.on_settings_refresh_vpn_adapters_clicked(|| {
        with_controller(|ctrl| ctrl.refresh_vpn_adapters());
    });
    main.on_settings_add_rss_feed_clicked(|| with_controller(ControllerState::add_rss_feed));
    main.on_settings_remove_rss_feed_clicked(|id| {
        let id = id.to_string();
        with_controller(|ctrl| {
            ctrl.edit_rss_feeds(move |rules| rules.retain(|rule| rule.id != id), false)
        });
    });
    main.on_settings_toggle_rss_feed_clicked(|id| {
        let id = id.to_string();
        with_controller(|ctrl| {
            ctrl.edit_rss_feeds(
                move |rules| {
                    if let Some(rule) = rules.iter_mut().find(|rule| rule.id == id) {
                        rule.enabled = !rule.enabled;
                    }
                },
                false,
            );
        });
    });
    main.on_settings_poll_rss_now_clicked(|| with_controller(|ctrl| ctrl.poll_rss_now()));
    main.on_settings_open_create_torrent_clicked(|| {
        with_controller(ControllerState::open_create_torrent)
    });
    main.on_create_torrent_browse_source_file_clicked(|| {
        with_controller(|ctrl| ctrl.browse_create_torrent(CreateTorrentPicker::SourceFile));
    });
    main.on_create_torrent_browse_source_folder_clicked(|| {
        with_controller(|ctrl| ctrl.browse_create_torrent(CreateTorrentPicker::SourceFolder));
    });
    main.on_create_torrent_browse_output_clicked(|| {
        with_controller(|ctrl| ctrl.browse_create_torrent(CreateTorrentPicker::Output));
    });
    main.on_create_torrent_create_clicked(|| with_controller(|ctrl| ctrl.create_torrent()));
    main.on_create_torrent_close_requested(|| {
        with_controller(|ctrl| {
            if !ctrl.main.get_create_torrent_creating() {
                ctrl.main.set_create_torrent_open(false);
            }
        });
    });

    main.on_settings_browse_download_dir(|| {
        let mut owner = 0_isize;
        let mut cur = String::new();
        with_controller(|ctrl| {
            owner = hwnd_of(ctrl.main.window());
            cur = ctrl.main.get_set_default_download_dir().to_string();
        });
        std::thread::spawn(move || {
            if let Ok(Some(chosen)) = win32::pick_download_folder(owner, Some(cur)) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.main
                            .set_set_default_download_dir(display_path(&chosen).into());
                    });
                });
            }
        });
    });

    main.on_open_about_clicked(|| {
        with_controller(|ctrl| {
            ctrl.main.set_about_open(true);
        });
    });

    main.on_settings_browse_watch_save_dir_clicked(|| {
        let mut owner = 0_isize;
        let mut cur = String::new();
        with_controller(|ctrl| {
            owner = hwnd_of(ctrl.main.window());
            cur = ctrl.main.get_set_watch_save_dir().to_string();
        });
        std::thread::spawn(move || {
            if let Ok(Some(chosen)) = win32::pick_download_folder(owner, Some(cur)) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.main
                            .set_set_watch_save_dir(display_path(&chosen).into());
                    });
                });
            }
        });
    });

    main.on_settings_load_recommended_exclusions_clicked(|| {
        with_controller(|ctrl| {
            let mut merged = slipstream_torrent::ExcludedFilePatterns::from_multiline(
                &ctrl.main.get_set_bt_excluded_patterns(),
            )
            .patterns()
            .to_vec();
            for pattern in slipstream_torrent::RECOMMENDED_EXCLUDED_PATTERNS {
                if !merged
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(pattern))
                {
                    merged.push((*pattern).to_owned());
                }
            }
            ctrl.main
                .set_set_bt_excluded_patterns(merged.join("\n").into());
        });
    });

    main.on_settings_hibernate_now(|| {
        with_controller(|ctrl| {
            if ctrl._tray_icon.is_some() {
                ctrl.close_settings_dialog();
                let _ = ctrl.main.hide();
            } else {
                ctrl.show_toast(
                    "System tray icon is hidden — enable tray icon to hibernate.",
                    true,
                );
            }
        });
    });

    main.on_settings_refresh_toolchain(|| {
        with_controller(|ctrl| ctrl.refresh_toolchain_and_browsers());
    });

    main.on_settings_update_ytdlp(|| {
        with_controller(|ctrl| {
            let Some(app) = &ctrl.app else { return };
            ctrl.main.set_set_ytdlp_updating(true);
            ctrl.main.set_set_ytdlp_notice("".into());
            ctrl.main.set_set_ytdlp_error("".into());
            let app_c = app.clone();
            ctrl.runtime.spawn(async move {
                let res = update_ytdlp_managed().await;
                if res.is_ok() {
                    app_c.invalidate_toolchain_cache().await;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.main.set_set_ytdlp_updating(false);
                        match res {
                            Ok((_path, version)) => {
                                ctrl.main.set_set_ytdlp_notice(
                                    format!("Updated yt-dlp to {version}.").into(),
                                );
                                ctrl.refresh_toolchain_and_browsers();
                            }
                            Err(err) => ctrl.main.set_set_ytdlp_error(err.into()),
                        }
                    });
                });
            });
        });
    });

    main.on_settings_setup_browser(|id| {
        with_controller(|ctrl| {
            let Some(app) = &ctrl.app else { return };
            let kind = match id.as_str() {
                "edge" => BrowserKind::Edge,
                "brave" => BrowserKind::Brave,
                "firefox" => BrowserKind::Firefox,
                _ => BrowserKind::Chrome,
            };
            let manifests = app.data_dir().join("native-host");
            match open_browser_extension_setup(
                app.registry_base_key(),
                &manifests,
                app.resource_dir(),
                kind,
                None,
            ) {
                Ok(res) => {
                    ctrl.main.set_set_browser_notice(res.instructions.into());
                    ctrl.main.set_set_browser_error("".into());
                    ctrl.refresh_toolchain_and_browsers();
                }
                Err(err) => {
                    ctrl.main.set_set_browser_error(err.to_string().into());
                }
            }
        });
    });

    main.on_settings_copy_text(|txt| {
        let _ = win32::copy_to_clipboard(&txt);
    });

    main.on_settings_check_updates(|| {
        with_controller(|ctrl| ctrl.check_updates(false));
    });

    main.on_settings_install_update(|| {
        with_controller(|ctrl| ctrl.install_update());
    });

    main.on_toggle_alt_speed_clicked(|| {
        with_controller(|ctrl| {
            let Some(app) = ctrl.app.clone() else { return };
            ctrl.runtime.spawn(async move {
                let res = app.toggle_alt_speed().await;
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| match res {
                        Ok(enabled) => {
                            ctrl.refresh_theme_from_settings();
                            ctrl.show_toast(
                                if enabled {
                                    "Snail / Alt Speed enabled"
                                } else {
                                    "Snail / Alt Speed disabled"
                                },
                                false,
                            );
                        }
                        Err(err) => ctrl.show_toast(format!("Alt Speed error: {err}"), true),
                    });
                });
            });
        });
    });

    main.on_queue_filter_changed(|queue_id| {
        with_controller(|ctrl| {
            let next = if ctrl.main.get_active_queue_filter() == queue_id {
                "".into()
            } else {
                queue_id
            };
            ctrl.main.set_active_queue_filter(next);
            ctrl.refresh_views();
        });
    });

    main.on_toggle_queue_paused(|queue_id, pause| {
        with_controller(|ctrl| {
            let Some(app) = ctrl.app.clone() else { return };
            let qid = queue_id.to_string();
            ctrl.runtime.spawn(async move {
                let res = if pause {
                    app.pause_queue(&qid).await
                } else {
                    app.start_queue(&qid).await
                };
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| match res {
                        Ok(()) => ctrl.refresh_theme_from_settings(),
                        Err(err) => ctrl.show_toast(format!("Queue update failed: {err}"), true),
                    });
                });
            });
        });
    });

    main.on_bulk_queue(|index| {
        with_controller(|ctrl| {
            let ids = ctrl.selection.ordered_ids();
            let qid = ctrl.queues.get(index.max(0) as usize).map(|q| q.id.clone());
            if ids.len() > 1 {
                if let Some(queue_id) = qid {
                    ctrl.main.set_bulk_editor(0);
                    ctrl.dispatch_bulk_action(ids, BulkAction::Queue(queue_id));
                }
            }
        });
    });

    main.on_settings_add_queue(|name, concurrent_raw, action_idx| {
        with_controller(|ctrl| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                ctrl.main
                    .set_set_error_text("Enter a queue name before adding.".into());
                return;
            }
            let mut base_id = crate::settings::category_id(trimmed);
            if base_id.is_empty() {
                base_id = "queue".into();
            }
            base_id.truncate(28);
            let mut id = base_id.clone();
            let mut suffix = 2usize;
            while ctrl.draft_queues.iter().any(|q| q.id == id) {
                id = format!("{base_id}-{suffix}");
                suffix += 1;
            }
            let max_concurrent = concurrent_raw
                .trim()
                .parse::<usize>()
                .unwrap_or(2)
                .clamp(1, 16);
            ctrl.draft_queues.push(DownloadQueueSpec {
                id,
                name: trimmed.to_owned(),
                max_concurrent,
                speed_limit_bps: None,
                post_action: post_action_from_index(action_idx),
                paused: false,
            });
            ctrl.main.set_set_new_queue_name("".into());
            ctrl.main.set_set_error_text("".into());
            ctrl.sync_settings_automation_models();
        });
    });

    main.on_settings_remove_queue(|queue_id| {
        with_controller(|ctrl| {
            if queue_id.as_str() == "default" {
                return;
            }
            ctrl.draft_queues.retain(|q| q.id != queue_id.as_str());
            ctrl.sync_settings_automation_models();
        });
    });

    main.on_settings_add_watch_folder(|delete_after_add| {
        let mut owner = 0_isize;
        let mut expected_session = 0_u64;
        with_controller(|ctrl| {
            owner = hwnd_of(ctrl.main.window());
            expected_session = ctrl.settings_session_id;
        });
        std::thread::spawn(move || {
            if let Ok(Some(folder)) = win32::pick_download_folder(owner, None) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        if !ctrl.main.get_settings_open()
                            || ctrl.settings_session_id != expected_session
                        {
                            return;
                        }
                        let base = Path::new(&folder)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(crate::settings::category_id)
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "watch".into());
                        let mut id = base.clone();
                        let mut suffix = 2usize;
                        while ctrl.draft_watch_folders.iter().any(|w| w.id == id) {
                            id = format!("{base}-{suffix}");
                            suffix += 1;
                        }
                        ctrl.draft_watch_folders.push(WatchFolderRule {
                            id,
                            folder,
                            target_save_dir: None,
                            queue_id: None,
                            category_id: None,
                            enabled: true,
                            delete_torrent_after_add: delete_after_add,
                            start_paused: false,
                        });
                        ctrl.sync_settings_automation_models();
                    });
                });
            }
        });
    });

    main.on_settings_remove_watch_folder(|rule_id| {
        with_controller(|ctrl| {
            ctrl.draft_watch_folders
                .retain(|w| w.id != rule_id.as_str());
            ctrl.sync_settings_automation_models();
        });
    });

    main.on_settings_export_backup(|| {
        let mut owner = 0_isize;
        let mut expected_session = 0_u64;
        with_controller(|ctrl| {
            owner = hwnd_of(ctrl.main.window());
            expected_session = ctrl.settings_session_id;
        });
        std::thread::spawn(move || {
            if let Some(chosen) =
                win32::pick_json_backup_file(true, Some("slipstream-settings-backup.json"), owner)
            {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        if !ctrl.main.get_settings_open()
                            || ctrl.settings_session_id != expected_session
                        {
                            return;
                        }
                        let Some(app) = ctrl.app.clone() else { return };
                        let path = PathBuf::from(&chosen);
                        ctrl.runtime.spawn(async move {
                            let res = app.export_settings_backup(&path).await;
                            let _ = slint::invoke_from_event_loop(move || {
                                with_controller(|ctrl| {
                                    if !ctrl.main.get_settings_open()
                                        || ctrl.settings_session_id != expected_session
                                    {
                                        return;
                                    }
                                    match res {
                                        Ok(()) => {
                                            ctrl.main.set_set_backup_notice(
                                                format!("Exported backup to {chosen}").into(),
                                            );
                                            ctrl.main.set_set_error_text("".into());
                                        }
                                        Err(err) => ctrl.main.set_set_error_text(err.into()),
                                    }
                                });
                            });
                        });
                    });
                });
            }
        });
    });

    main.on_settings_import_backup(|| {
        let mut owner = 0_isize;
        let mut expected_session = 0_u64;
        with_controller(|ctrl| {
            owner = hwnd_of(ctrl.main.window());
            expected_session = ctrl.settings_session_id;
        });
        std::thread::spawn(move || {
            if let Some(chosen) = win32::pick_json_backup_file(false, None, owner) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        if !ctrl.main.get_settings_open()
                            || ctrl.settings_session_id != expected_session
                        {
                            return;
                        }
                        let Some(app) = ctrl.app.clone() else { return };
                        let path = PathBuf::from(&chosen);
                        ctrl.runtime.spawn(async move {
                            let res = app.import_settings_backup(&path).await;
                            let _ = slint::invoke_from_event_loop(move || {
                                with_controller(|ctrl| {
                                    if !ctrl.main.get_settings_open()
                                        || ctrl.settings_session_id != expected_session
                                    {
                                        return;
                                    }
                                    match res {
                                        Ok(_) => {
                                            ctrl.refresh_theme_from_settings();
                                            ctrl.open_settings_dialog();
                                            ctrl.main.set_set_settings_tab(1);
                                            ctrl.main.set_set_backup_notice(
                                                format!("Imported settings backup from {chosen}")
                                                    .into(),
                                            );
                                        }
                                        Err(err) => ctrl.main.set_set_error_text(err.into()),
                                    }
                                });
                            });
                        });
                    });
                });
            }
        });
    });

    // Palette, Refresh, Verify callbacks
    main.on_palette_query_edited(|_| {
        with_controller(|ctrl| ctrl.update_palette_actions());
    });

    main.on_palette_action_triggered(|id| {
        with_controller(|ctrl| {
            ctrl.main.set_palette_open(false);
            match id.as_str() {
                "add" => ctrl.open_add_dialog_with_seed(OpenPickerEvent {
                    url: None,
                    headers: HashMap::new(),
                }),
                "pause_all" => ctrl.set_all_paused(!ctrl.main.get_all_paused()),
                "toggle_theme" => {
                    let next_light = !ctrl.is_light;
                    ctrl.apply_theme(next_light, ctrl.is_mono);
                }
                "settings" => ctrl.open_settings_dialog(),
                "export_urls" => ctrl.export_selected_urls(),
                "check_updates" => {
                    ctrl.open_settings_dialog();
                    ctrl.check_updates(false);
                }
                "about" => {
                    ctrl.main.set_about_open(true);
                }
                "hibernate" => {
                    if ctrl._tray_icon.is_some() {
                        let _ = ctrl.main.hide();
                    } else {
                        ctrl.show_toast(
                            "System tray icon is hidden — enable tray icon to hibernate.",
                            true,
                        );
                    }
                }
                _ => {}
            }
        });
    });

    main.on_refresh_submit_clicked(|| {
        with_controller(|ctrl| {
            let (Some(app), Some(tid)) = (&ctrl.app, ctrl.refresh_target_id.clone()) else {
                return;
            };
            let new_url = ctrl.main.get_refresh_url().to_string().trim().to_owned();
            if !looks_like_http_url(&new_url) {
                ctrl.main
                    .set_refresh_error("Enter a valid http:// or https:// URL.".into());
                return;
            }
            ctrl.main.set_refresh_submitting(true);
            ctrl.main.set_refresh_error("".into());
            let app_c = app.clone();
            ctrl.runtime.spawn(async move {
                let res = app_c
                    .refresh_download_url(RefreshDownloadUrlRequest {
                        transfer_id: tid,
                        new_url,
                        headers: HashMap::new(),
                        referrer: None,
                    })
                    .await;
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.main.set_refresh_submitting(false);
                        match res {
                            Ok(()) => ctrl.main.set_refresh_open(false),
                            Err(err) => ctrl.main.set_refresh_error(err.into()),
                        }
                    });
                });
            });
        });
    });

    main.on_verify_submit_clicked(|| {
        with_controller(|ctrl| {
            let (Some(app), Some(tid)) = (&ctrl.app, ctrl.verify_target_id.clone()) else {
                return;
            };
            let expected = ctrl.main.get_verify_sha().to_string().trim().to_owned();
            ctrl.main.set_verify_submitting(true);
            ctrl.main.set_verify_error("".into());
            let app_c = app.clone();
            ctrl.runtime.spawn(async move {
                let res = app_c.verify_transfer_checksum(&tid, &expected).await;
                let _ = slint::invoke_from_event_loop(move || {
                    with_controller(|ctrl| {
                        ctrl.main.set_verify_submitting(false);
                        match res {
                            Ok(true) => ctrl.main.set_verify_open(false),
                            Ok(false) => ctrl
                                .main
                                .set_verify_error("SHA-256 digest mismatch!".into()),
                            Err(err) => ctrl.main.set_verify_error(err.into()),
                        }
                    });
                });
            });
        });
    });
}

pub fn run_app(demo_mode: bool) -> Result<(), String> {
    run_app_with_options(demo_mode, DaemonOptions::default())
}

pub fn run_app_with_options(demo_mode: bool, mut options: DaemonOptions) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to initialize Tokio runtime: {e}"))?;

    let main = MainWindow::new().map_err(|e| format!("Failed to create Slint MainWindow: {e}"))?;
    main.set_version_label(crate::desktop_version().into());
    main.set_demo_mode(demo_mode);
    wire_main_callbacks(&main);
    wire_file_drop(main.window());

    let (app, is_light, is_mono) = if demo_mode {
        (None, false, false)
    } else {
        let slots = Arc::new(SharedBridgeSlots::default());
        let ui: Arc<dyn UiBridge> = Arc::new(NativeUi::new(slots.clone()));
        if options.resource_dir.is_none() {
            options.resource_dir = default_resource_dir();
        }
        let app_state = runtime.block_on(AppState::start(default_data_dir(), ui, options))?;
        *slots.app.lock().unwrap() = Some(app_state.clone());

        let settings = app_state.settings();
        let (light, mono) = resolve_theme_flags(&settings);
        app_state.window_loading();
        (Some(app_state), light, mono)
    };

    let hide_tray = app
        .as_ref()
        .is_some_and(|app_state| app_state.settings().hide_tray_icon);
    let (tray_icon, tray_menu_ids) = if demo_mode || hide_tray {
        (None, TrayMenuIds::default())
    } else {
        build_tray_icon()
            .map(|(t, ids)| (Some(t), ids))
            .unwrap_or_default()
    };

    let controller = Rc::new(RefCell::new(ControllerState {
        main: main.clone_strong(),
        runtime: runtime.handle().clone(),
        app: app.clone(),
        demo_mode,
        is_light,
        is_mono,
        is_maximized: false,
        speed_unit_bits: app
            .as_ref()
            .is_some_and(|app| app.settings().speed_unit == "bits"),
        confirm_cascade_counter: 0,
        progress_cascade_counter: 0,
        complete_cascade_counter: 0,
        position_save_timers: HashMap::new(),
        last_batch: None,
        speed_history: VecDeque::with_capacity(MAX_SPEED_SAMPLES),
        expanded_playlists: HashSet::new(),
        selection: TransferSelection::default(),
        categories: app
            .as_ref()
            .map_or_else(view_model::demo_categories, |app| app.settings().categories),
        queues: app
            .as_ref()
            .map_or_else(default_download_queues, |app| app.settings().queues),
        draft_queues: Vec::new(),
        draft_watch_folders: Vec::new(),
        zip_preview_revision: 0,
        zip_preview: None,
        zip_extract_cancel: None,
        settings_session_id: 0,
        create_torrent_session_id: 0,
        settings_initial_alt_speed: false,
        rss_feeds_model: Rc::default(),
        site_logins_model: Rc::default(),
        grabber_items_model: Rc::default(),
        grabber_scanned: Vec::new(),
        grabber_visible: HashMap::new(),
        grabber_session_id: 0,
        grabber_scan: None,
        pending_bulk_remove: Vec::new(),
        drop_basket: None,
        mini_mode: None,
        mini_mode_items_model: Rc::default(),
        exit_countdown_timer: Timer::default(),
        exit_countdown_remaining: 0,
        torrent_file_priorities: HashMap::new(),
        torrent_file_filter: String::new(),
        completion_banner: None,
        completion_timer: Timer::default(),
        settings_task: None,
        preference_revision: 0,
        saved_preference_revision: 0,
        logs: Vec::new(),
        models: DesktopModels::default(),
        last_disk_check: None,
        disk_space: None,
        torrent_files: HashMap::new(),
        torrent_file_selections: HashMap::new(),
        torrent_padding_files: HashMap::new(),
        torrent_files_pending: HashMap::new(),
        torrent_file_apply_pending: HashSet::new(),
        torrent_peers: HashMap::new(),
        torrent_peers_pending: HashSet::new(),
        torrent_actions_pending: HashSet::new(),
        pending_transfer_dialogs: HashSet::new(),
        torrent_preview_files_model: Rc::default(),
        toast_timer: Timer::default(),
        confirm_windows: HashMap::new(),
        progress_windows: HashMap::new(),
        complete_windows: HashMap::new(),
        add_state: AddDialogRuntime::default(),
        pending_picker_requests: VecDeque::new(),
        refresh_target_id: None,
        verify_target_id: None,
        last_clipboard_seq: win32::clipboard_sequence_number(),
        clipboard_in_flight: Arc::new(AtomicBool::new(false)),
        theme_poll_counter: 0,
        _tray_icon: tray_icon,
        tray_menu_ids,
    }));

    CONTROLLER.with(|cell| {
        *cell.borrow_mut() = Some(controller.clone());
    });

    {
        let mut ctrl = controller.borrow_mut();
        ctrl.models.attach(&ctrl.main);
        ctrl.main
            .set_torrent_preview_files(ctrl.torrent_preview_files_model.clone().into());
        ctrl.apply_theme(is_light, is_mono);
        if demo_mode {
            ctrl.show_main_window();
            let demo = demo_telemetry_batch();
            push_speed_sample(&mut ctrl.speed_history, speed_sample(&demo));
            ctrl.apply_telemetry(demo);
        } else if let Some(app_state) = &app {
            let settings = app_state.settings();
            let minimized = crate::start_minimized() || settings.launch_minimized;
            if !minimized || ctrl._tray_icon.is_none() {
                ctrl.show_main_window();
            }
            ctrl.load_preferences(&settings);
            let initial = runtime.block_on(app_state.snapshot());
            push_speed_sample(&mut ctrl.speed_history, speed_sample(&initial));
            ctrl.apply_telemetry(initial);
            ctrl.check_updates(true);

            // Portable copies register browser hosts only through explicit browser setup.
            let app_bg = app_state.clone();
            runtime.spawn_blocking(move || {
                updater::cleanup_stale_update_dirs(app_bg.data_dir());
                if slipstream_native_host::token::portable_data_directory().is_some() {
                    return;
                }
                if let Ok(exe) = native_host_executable(app_bg.resource_dir()) {
                    let manifests = app_bg.data_dir().join("native-host");
                    if let Err(err) = install_browser_hosts_into(
                        app_bg.registry_base_key(),
                        &manifests,
                        &exe,
                        None,
                        None,
                        None,
                    ) {
                        tracing::warn!(%err, "startup browser native host sync failed");
                    }
                }
            });
        }
    }

    if let Some(app) = &app {
        if let Err(error) = app.window_ready(app.window_generation()) {
            tracing::warn!(%error, "could not deliver startup download dialogs");
        }
        let mut alerts = app.subscribe_completion_alerts();
        runtime.spawn(async move {
            loop {
                match alerts.recv().await {
                    Ok(alert) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_controller(|ctrl| ctrl.completion_alert(alert));
                        });
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    if let Some(source) = crate::take_initial_picker_source() {
        with_controller(|ctrl| {
            ctrl.open_add_dialog_with_seed(OpenPickerEvent {
                url: Some(source),
                headers: HashMap::new(),
            });
        });
    }

    let peer_timer = Timer::default();
    if !demo_mode {
        peer_timer.start(TimerMode::Repeated, Duration::from_millis(1000), || {
            with_controller(ControllerState::poll_torrent_details);
        });
    }

    // 80ms Tray + Menu event pump (only when tray active)
    let tray_timer = Timer::default();
    if !demo_mode {
        tray_timer.start(TimerMode::Repeated, Duration::from_millis(80), || {
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                if restores_main_window(&ev) {
                    with_controller(|ctrl| ctrl.show_main_window());
                }
            }
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                let mut action = None;
                with_controller(|ctrl| {
                    let ids = &ctrl.tray_menu_ids;
                    if ids.show.as_ref() == Some(&ev.id) {
                        action = Some("show");
                    } else if ids.add.as_ref() == Some(&ev.id) {
                        action = Some("add");
                    } else if ids.pause_all.as_ref() == Some(&ev.id) {
                        action = Some("pause_all");
                    } else if ids.resume_all.as_ref() == Some(&ev.id) {
                        action = Some("resume_all");
                    } else if ids
                        .drop_basket
                        .as_ref()
                        .is_some_and(|item| item.id() == &ev.id)
                    {
                        action = Some("drop_basket");
                    } else if ids.quit.as_ref() == Some(&ev.id) {
                        action = Some("quit");
                    }
                });
                match action {
                    Some("show") => with_controller(|ctrl| ctrl.show_main_window()),
                    Some("add") => with_controller(|ctrl| {
                        ctrl.open_add_dialog_with_seed(OpenPickerEvent {
                            url: None,
                            headers: HashMap::new(),
                        });
                    }),
                    Some("pause_all") => with_controller(|ctrl| ctrl.set_all_paused(true)),
                    Some("resume_all") => with_controller(|ctrl| ctrl.set_all_paused(false)),
                    Some("drop_basket") => with_controller(ControllerState::toggle_drop_basket),
                    Some("quit") => with_controller(|ctrl| {
                        if let Some(basket) = ctrl.drop_basket.as_ref().map(|b| b.clone_strong()) {
                            if basket.window().is_visible() {
                                ctrl.remember_dialog_position("drop_basket", basket.window(), 0);
                            }
                        }
                        if let Some(mini) = ctrl.mini_mode.as_ref().map(|m| m.clone_strong()) {
                            if mini.window().is_visible() {
                                ctrl.remember_dialog_position("mini", mini.window(), 0);
                            }
                        }
                        if let Some(a) = &ctrl.app {
                            let ac = a.clone();
                            ctrl.runtime.spawn(async move { ac.quit().await });
                        } else {
                            let _ = slint::quit_event_loop();
                        }
                    }),
                    _ => {}
                }
            }
        });
    }

    // 900ms sequence-tracked clipboard monitor + live Windows System theme watcher
    let clip_timer = Timer::default();
    if !demo_mode {
        clip_timer.start(TimerMode::Repeated, Duration::from_millis(900), || {
            let mut dispatch_check: Option<(Arc<AppState>, Arc<AtomicBool>)> = None;
            with_controller(|ctrl| {
                let Some(app) = ctrl.app.clone() else { return };
                let settings = app.settings();
                ctrl.sync_automation_status();

                ctrl.sync_pairing_status(&app);

                // Poll Windows Personalize theme when System theme mode is active (~1.8s cadence)
                ctrl.theme_poll_counter = ctrl.theme_poll_counter.wrapping_add(1);
                if settings.theme == ThemeMode::System && ctrl.theme_poll_counter % 2 == 0 {
                    let sys_light = win32::is_system_light_theme();
                    if sys_light != ctrl.is_light {
                        ctrl.apply_theme(sys_light, ctrl.is_mono);
                    }
                }

                let seq = win32::clipboard_sequence_number();
                if seq != ctrl.last_clipboard_seq {
                    ctrl.last_clipboard_seq = seq;
                    if settings.monitor_clipboard
                        && !ctrl.clipboard_in_flight.swap(true, Ordering::AcqRel)
                    {
                        dispatch_check = Some((app.clone(), ctrl.clipboard_in_flight.clone()));
                    }
                }
            });

            if let Some((app_c, flag)) = dispatch_check {
                let handle = with_runtime();
                std::thread::spawn(move || {
                    let text = win32::read_clipboard_text();
                    flag.store(false, Ordering::Release);
                    if let Some(raw) = text {
                        if let Some(source) = view_model::extract_clipboard_download_source(&raw) {
                            if let Some(h) = handle {
                                h.spawn(async move {
                                    let _ = app_c.open_picker(Some(source)).await;
                                });
                            }
                        }
                    }
                });
            }
        });
    }

    let event_loop_result = slint::run_event_loop_until_quit();

    tray_timer.stop();
    clip_timer.stop();
    peer_timer.stop();
    with_controller(ControllerState::cancel_torrent_preview);
    if let Some(app_state) = app {
        if !app_state.is_quitting() {
            runtime.block_on(app_state.shutdown())?;
        }
        app_state.shutdown_result()?;
    }
    event_loop_result.map_err(|error| format!("SlipStream's window event loop failed: {error}"))
}

fn with_runtime() -> Option<tokio::runtime::Handle> {
    CONTROLLER.with(|cell| cell.borrow().as_ref().map(|rc| rc.borrow().runtime.clone()))
}

pub(crate) fn effective_connections_count(t: &TransferSnapshot) -> u8 {
    if t.max_connections > 0 {
        t.max_connections.clamp(1, 32)
    } else {
        u8::try_from(t.active_connections)
            .unwrap_or(32)
            .clamp(1, 32)
    }
}

pub(crate) fn compute_next_connections(t: &TransferSnapshot, delta: i32) -> u8 {
    (i32::from(effective_connections_count(t)) + delta).clamp(1, 32) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_downloads_skip_only_automatic_progress_with_auto_close() {
        use TransferStatus::{Active, Completed, Failed, Seeding};

        let automatic = TransferDialog::AutomaticProgress;
        assert!(automatic.skip_completed(Completed, Some(Active), true));
        assert!(automatic.skip_completed(Active, Some(Completed), true));
        assert!(automatic.skip_completed(Seeding, Some(Active), true));
        assert!(automatic.skip_completed(Active, Some(Seeding), true));
        assert!(!automatic.skip_completed(Seeding, None, false));
        assert!(!automatic.skip_completed(Active, None, true));
        assert!(!automatic.skip_completed(Completed, None, false));
        assert!(!automatic.skip_completed(Failed, None, true));
        assert!(!TransferDialog::Progress.skip_completed(Completed, None, true));
        assert!(!TransferDialog::Progress.skip_completed(Seeding, None, true));
    }

    #[tokio::test]
    async fn native_ui_reports_scheduler_failure_for_window_picker_and_prompt() {
        let mut ui = NativeUi::new(Arc::default());
        ui.schedule = Arc::new(|_| Err("fixture event loop unavailable".into()));
        let error = "fixture event loop unavailable";
        assert_eq!(ui.show_main_window().await.unwrap_err(), error);
        let event = OpenPickerEvent {
            url: None,
            headers: HashMap::new(),
        };
        assert_eq!(ui.emit_open_picker(&event).unwrap_err(), error);
        assert_eq!(ui.defer_picker_delivery(1).unwrap().unwrap_err(), error);
        assert!(matches!(
            ui.prompt_cnl(None, 0).await,
            crate::cnl::Decision::NotNow
        ));
    }

    #[test]
    fn telemetry_scheduling_failure_resets_the_flag_and_recovers() {
        let slots = Arc::new(SharedBridgeSlots::default());
        let mut ui = NativeUi::new(slots.clone());
        let mut batch = demo_telemetry_batch();
        ui.schedule = Arc::new(|_| Err("fixture event loop unavailable".into()));
        assert!(ui.emit_telemetry(&batch).is_err());
        assert!(!slots.telemetry_scheduled.load(Ordering::Acquire));
        let accepted = Arc::new(Mutex::new(Vec::<UiTask>::new()));
        let tasks = accepted.clone();
        ui.schedule = Arc::new(move |task| {
            tasks.lock().unwrap().push(task);
            Ok(())
        });
        batch.timestamp += chrono::Duration::milliseconds(1);
        ui.emit_telemetry(&batch).unwrap();
        assert!(slots.telemetry_scheduled.load(Ordering::Acquire));
        assert_eq!(slots.pending_telemetry.lock().unwrap().speeds.len(), 2);
        let task = accepted.lock().unwrap().pop().unwrap();
        task();
        assert!(!slots.telemetry_scheduled.load(Ordering::Acquire));
        assert!(slots.pending_telemetry.lock().unwrap().batch.is_none());
    }

    #[test]
    fn concurrent_telemetry_coalesces_to_one_task_and_deduplicates_timestamps() {
        let slots = Arc::new(SharedBridgeSlots::default());
        let mut ui = NativeUi::new(slots.clone());
        let accepted = Arc::new(Mutex::new(Vec::<UiTask>::new()));
        let tasks = accepted.clone();
        ui.schedule = Arc::new(move |task| {
            tasks.lock().unwrap().push(task);
            Ok(())
        });
        let barrier = std::sync::Barrier::new(4);
        let batch = demo_telemetry_batch();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let (ui, barrier, batch) = (&ui, &barrier, &batch);
                scope.spawn(move || {
                    barrier.wait();
                    ui.emit_telemetry(batch).unwrap();
                });
            }
        });
        assert_eq!(accepted.lock().unwrap().len(), 1);
        {
            let pending = slots.pending_telemetry.lock().unwrap();
            assert_eq!(pending.speeds.len(), 1);
            assert_eq!(pending.speeds.front(), Some(&speed_sample(&batch)));
            assert!(pending.batch.is_some());
        }
        let task = accepted.lock().unwrap().pop().unwrap();
        task();
        assert!(!slots.telemetry_scheduled.load(Ordering::Acquire));
    }

    pub(super) fn use_headless_slint() {
        use slint::platform::{
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
            Platform, PlatformError, WindowAdapter,
        };

        struct HeadlessPlatform;
        impl Platform for HeadlessPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        assert!(slint::platform::set_platform(Box::new(HeadlessPlatform)).is_ok());
    }

    #[test]
    fn reports_a_failed_window_event_loop_after_cleanup() {
        use_headless_slint();

        let error = run_app(true).unwrap_err();

        assert!(error.contains("window event loop failed"), "{error}");
        assert!(error.contains(&slint::PlatformError::NoEventLoopProvider.to_string()));
    }

    #[test]
    fn standard_widgets_follow_the_main_window_theme() {
        use_headless_slint();
        let main = MainWindow::new().unwrap();
        let palette = main.global::<crate::Palette<'_>>();
        let dark = palette.get_color_scheme();
        assert!(palette.get_foreground().color().red() > 150);

        main.set_theme_light(true);
        slint::platform::update_timers_and_animations();
        assert_ne!(palette.get_color_scheme(), dark);
        assert!(palette.get_foreground().color().red() < 110);

        main.set_theme_light(false);
        slint::platform::update_timers_and_animations();
        assert_eq!(palette.get_color_scheme(), dark);
    }

    #[test]
    fn add_and_settings_dialogs_size_scroll_content_to_overflowing_rows() {
        use i_slint_core::{item_tree::ItemRc, items::Flickable, window::WindowInner};
        use std::ops::ControlFlow;

        fn widest_scroll(window: &slint::Window) -> (f32, f32, f32) {
            let mut biggest = None;
            let root = ItemRc::new_root(WindowInner::from_pub(window).component());
            let _ = root.visit_descendants::<()>(|item| {
                if let Some(flick) = item.downcast::<Flickable>() {
                    let area = item.geometry();
                    if biggest.is_none_or(|(width, _, _)| area.size.width > width) {
                        biggest = Some((
                            area.size.width,
                            area.size.height,
                            Flickable::FIELD_OFFSETS
                                .content_height()
                                .apply_pin(flick.as_pin_ref())
                                .get()
                                .0,
                        ));
                    }
                }
                ControlFlow::Continue(())
            });
            biggest.expect("dialog scroll view")
        }

        use_headless_slint();
        let main = MainWindow::new().unwrap();
        main.window()
            .set_size(slint::LogicalSize::new(1024.0, 640.0));
        main.show().unwrap();
        main.set_add_open(true);
        main.set_add_has_probe(true);
        main.set_add_format_options(ModelRc::from(Rc::new(VecModel::from(vec![
            FormatOptionModel {
                title: "2160p60".into(),
                format_id: "313".into(),
                ..Default::default()
            };
            40
        ]))));
        let (width, viewport, content) = widest_scroll(main.window());
        assert!(
            width > 550.0 && viewport > 0.0 && content > viewport,
            "Add Download: {width}, {viewport}, {content}"
        );

        main.set_add_tab(4);
        let (_, viewport, content) = widest_scroll(main.window());
        assert!(
            viewport > 0.0 && (content - viewport).abs() < 1.0,
            "Batch URLs: {viewport}, {content}"
        );

        main.set_add_open(false);
        main.set_settings_open(true);
        let mut expected_viewport: Option<f32> = None;
        for tab in [0, 1, 2, 3, 4] {
            main.set_set_settings_tab(tab);
            let (width, viewport, content) = widest_scroll(main.window());
            assert!(
                width > 550.0 && viewport > 0.0 && content >= viewport,
                "Settings tab {tab}: {width}, {viewport}, {content}"
            );
            if let Some(prev) = expected_viewport {
                assert!(
                    (viewport - prev).abs() < 1.0,
                    "Settings tab {tab} viewport height jumped: {viewport} vs {prev}"
                );
            } else {
                expected_viewport = Some(viewport);
            }
            if tab == 0 {
                assert!(content > viewport, "General settings should overflow");
            }
        }
    }

    #[test]
    fn playlist_group_can_resume_with_queued_siblings_and_progress_shows_entry_errors() {
        use crate::media_jobs::{MediaJob, PlaylistJobMeta};

        use_headless_slint();
        let main = MainWindow::new().unwrap();
        main.set_compact_table_view(false);
        let mut models = DesktopModels::default();
        models.attach(&main);
        let snapshot = |index, status| {
            let mut snapshot = MediaJob::new(
                AddMediaDownloadRequest {
                    url: "https://example.com/video".into(),
                    ..Default::default()
                },
                PathBuf::new(),
                Some(PlaylistJobMeta {
                    id: "playlist".into(),
                    title: "Playlist".into(),
                    index: Some(index),
                    total: Some(2),
                }),
            )
            .unwrap()
            .snapshot();
            snapshot.status = status;
            snapshot.playlist_paused = Some(true);
            snapshot
        };
        let mut batch = TelemetryBatch {
            transfers: vec![
                snapshot(1, TransferStatus::Paused),
                snapshot(2, TransferStatus::Queued),
            ],
            aggregate_down_bps: 0,
            aggregate_up_bps: 0,
            active_count: 0,
            active_threads: 0,
            speed_limit_bps: None,
            timestamp: chrono::Utc::now(),
        };
        let mut selection = TransferSelection::default();
        models.apply_telemetry_snapshot(&main, &batch, &[], &HashSet::new(), &mut selection, &[]);
        let group = main.get_playlist_groups().row_data(0).unwrap();
        assert!(group.is_paused && group.has_resume_items && !group.has_pause_items);

        let progress = DownloadProgressWindow::new().unwrap();
        let progress_models = ProgressModels::default();
        progress_models.attach(&progress);
        populate_progress_window(&progress_models, &progress, &batch.transfers[0], true);
        assert!(progress.get_is_paused() && progress.get_can_pause_resume());
        assert_eq!(
            progress.get_playlist_position().as_str(),
            "Playlist item 1 of 2"
        );

        batch.transfers[0].status = TransferStatus::Failed;
        batch.transfers[0].error_message = Some("The video is unavailable.".into());
        batch.transfers[1].status = TransferStatus::Completed;
        for transfer in &mut batch.transfers {
            transfer.playlist_paused = Some(false);
        }
        models.apply_telemetry_snapshot(&main, &batch, &[], &HashSet::new(), &mut selection, &[]);
        let group = main.get_playlist_groups().row_data(0).unwrap();
        assert!(
            group.summary_line.contains("1/2 completed") && group.summary_line.contains("1 failed")
        );
        assert!(!group.has_pause_items && !group.has_resume_items);
        populate_progress_window(&progress_models, &progress, &batch.transfers[0], true);
        assert!(
            progress.get_is_failed() && progress.get_can_pause_resume() && !progress.get_can_stop()
        );
        assert_eq!(
            progress.get_error_text().as_str(),
            "The video is unavailable."
        );
    }

    #[test]
    fn playlist_shortcut_and_quality_follow_the_selected_video() {
        for source in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PL_fixture",
            "https://youtu.be/jNQXAC9IVRw?list=PL_fixture",
        ] {
            assert!(can_load_full_playlist(source), "{source}");
        }
        for source in [
            "https://www.youtube.com/playlist?list=PL_fixture",
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=",
            "https://youtube.com.example.com/watch?v=fixture&list=PL_fixture",
        ] {
            assert!(!can_load_full_playlist(source), "{source}");
        }
        assert_eq!(
            (0..7).map(playlist_max_height).collect::<Vec<_>>(),
            [
                None,
                Some(2160),
                Some(1440),
                Some(1080),
                Some(720),
                Some(480),
                Some(360)
            ]
        );
        assert_eq!(playlist_max_height(-1), None);
        assert_eq!(playlist_max_height(7), None);
    }

    #[test]
    fn tray_restores_the_main_window_only_on_left_button_release() {
        for (button, state, restore) in [
            (MouseButton::Left, MouseButtonState::Up, true),
            (MouseButton::Left, MouseButtonState::Down, false),
            (MouseButton::Right, MouseButtonState::Up, false),
            (MouseButton::Right, MouseButtonState::Down, false),
            (MouseButton::Middle, MouseButtonState::Up, false),
        ] {
            let event = TrayIconEvent::Click {
                id: tray_icon::TrayIconId::new("slipstream-tray-test"),
                position: tray_icon::dpi::PhysicalPosition::new(100.0, 100.0),
                rect: tray_icon::Rect::default(),
                button,
                button_state: state,
            };
            assert_eq!(restores_main_window(&event), restore);
        }
    }

    #[test]
    fn sync_vec_model_by_preserves_unchanged_rows_and_updates_the_tail() {
        let first = Rc::new(10);
        let changed = Rc::new(30);
        let model = VecModel::from(vec![first.clone(), Rc::new(20), Rc::new(40)]);
        sync_vec_model_by(&model, vec![Rc::new(10), changed.clone()], PartialEq::eq);

        assert_eq!(model.row_count(), 2);
        assert!(Rc::ptr_eq(&model.row_data(0).unwrap(), &first));
        assert!(Rc::ptr_eq(&model.row_data(1).unwrap(), &changed));

        sync_vec_model_by(
            &model,
            vec![Rc::new(10), Rc::new(30), Rc::new(50)],
            PartialEq::eq,
        );
        assert_eq!(model.row_count(), 3);
        assert!(Rc::ptr_eq(&model.row_data(0).unwrap(), &first));
        assert!(Rc::ptr_eq(&model.row_data(1).unwrap(), &changed));
        assert_eq!(*model.row_data(2).unwrap(), 50);
    }

    #[test]
    fn reconcile_vec_model_removes_the_vanished_transfer_at_its_index() {
        use slint::private_unstable_api::re_exports::{
            ModelChangeListener, ModelChangeListenerContainer,
        };

        #[derive(Default)]
        struct RowChanges(RefCell<Vec<(&'static str, usize, usize)>>);

        impl ModelChangeListener for RowChanges {
            fn row_changed(self: Pin<&Self>, index: usize) {
                self.0.borrow_mut().push(("changed", index, 1));
            }

            fn row_added(self: Pin<&Self>, index: usize, count: usize) {
                self.0.borrow_mut().push(("added", index, count));
            }

            fn row_removed(self: Pin<&Self>, index: usize, count: usize) {
                self.0.borrow_mut().push(("removed", index, count));
            }

            fn reset(self: Pin<&Self>) {
                self.0.borrow_mut().push(("reset", 0, 0));
            }
        }

        let changes = Box::pin(ModelChangeListenerContainer::<RowChanges>::default());
        let surviving = Rc::new(String::from("B"));
        let rows = VecModel::from(vec![Rc::new(String::from("A")), surviving.clone()]);
        rows.model_tracker()
            .attach_peer(changes.as_ref().model_peer());

        reconcile_vec_model_by_key(
            &rows,
            vec![Rc::new(String::from("B"))],
            |row| row.as_str(),
            PartialEq::eq,
        );

        assert_eq!(*changes.0.borrow(), [("removed", 0, 1)]);
        assert_eq!(rows.row_count(), 1);
        assert!(Rc::ptr_eq(&rows.row_data(0).unwrap(), &surviving));
    }

    #[test]
    fn transfer_rows_keep_the_same_segment_model_when_only_a_segment_changes() {
        let mut transfer = demo_telemetry_batch().transfers.remove(0);
        let mut segment_models = HashMap::new();
        let before = transfer_to_row(&transfer, false, 1, false, false, &mut segment_models);
        let rows = VecModel::from(vec![before.clone()]);
        transfer.ui_segments[15] = 0.5;
        let after = transfer_to_row(&transfer, false, 1, false, false, &mut segment_models);

        assert!(same_transfer_row(&before, &after));
        assert_eq!(before.row_number_text.as_str(), "1");
        assert_eq!(before.seeds_text.as_str(), "18");
        assert_eq!(before.segments, after.segments);
        reconcile_vec_model_by_key(&rows, vec![after], |row| row.id.as_str(), same_transfer_row);
        assert_eq!(rows.row_data(0).unwrap().segments.row_count(), 16);
        assert_eq!(rows.row_data(0).unwrap().segments.row_data(15), Some(0.5));
    }

    #[test]
    fn range_selection_uses_visible_order_and_keeps_the_anchor() {
        let mut selection = TransferSelection::default();
        selection.update_visible(["one", "three", "two", "four"].map(str::to_owned).to_vec());
        selection.click("three", false, false);
        selection.click("four", false, true);
        assert_eq!(selection.ordered_ids(), ["three", "two", "four"]);
        assert_eq!(selection.selected_id.as_deref(), Some("four"));

        selection.click("two", false, true);
        assert_eq!(selection.ordered_ids(), ["three", "two"]);
        selection.click("two", true, false);
        assert_eq!(selection.selected_id.as_deref(), Some("three"));
        selection.update_visible(vec!["four".into()]);
        assert!(selection.ordered_ids().is_empty());
        selection.select_all();
        assert_eq!(selection.ordered_ids(), ["four"]);
        selection.clear();
        selection.update_visible(vec!["four".into()]);
        assert!(selection.selected_id.is_none());
    }

    #[test]
    fn batch_hint_counts_unique_urls_and_supports_ef2_blocks() {
        let text = "\u{feff}# List\n<\nhttps://example.org/file.zip#one\nReferer: https://example.net\nhttps://ignored.example/test\n>\nhttps://example.org/file.zip#two\nnot a URL\nhttps://example.org/other.zip";
        assert_eq!(batch_url_count(text), 2);

        assert_eq!(
            batch_url_count("https://example.org/part-[001..004].bin"),
            4
        );
        assert_eq!(batch_url_count("https://example.org/part-[001-004].bin"), 4);
        let hex40 = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(batch_url_count(&format!("btih:{hex40}")), 1);
        assert_eq!(batch_url_count(&format!("urn:btih:{hex40}")), 1);
        assert_eq!(
            wildcard_batch("https://example.org/part-[001..004].bin").map(|urls| urls.len()),
            Some(4)
        );
    }

    #[test]
    fn seeded_urls_auto_probe_only_when_media_detection_is_needed() {
        assert!(should_auto_probe(" https://www.youtube.com/watch?v=demo "));
        assert!(!should_auto_probe("https://example.org/installer.exe"));
        assert!(!should_auto_probe("https://example.org/watch[07-09]"));
        assert!(!should_auto_probe(
            "https://example.org/part-[001..004].bin"
        ));
        assert!(!should_auto_probe("https://example.org/content.torrent"));
        assert!(!should_auto_probe("file:///C:/downloads/movie.mp4"));
        assert!(!should_auto_probe(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
        ));
    }

    #[test]
    fn format_pills_sanitize_raw_media_tags_and_torrent_export_filenames() {
        assert_eq!(clean_format_tag("Mp3_320").as_deref(), Some("MP3 320k"));
        assert_eq!(clean_format_tag("M4aAac").as_deref(), Some("M4A AAC"));
        assert_eq!(clean_format_tag("Opus").as_deref(), Some("OPUS"));
        assert_eq!(clean_format_tag("0"), None);
        assert_eq!(clean_format_tag("18"), None);
        assert_eq!(clean_format_tag("137+251"), None);
        assert_eq!(clean_format_tag("2160p").as_deref(), Some("2160p"));

        let mut media = demo_telemetry_batch().transfers.remove(1);
        media.format_tags = vec!["0".into()];
        media.filename = "Apollo_15.webm".into();
        let mut segs = HashMap::new();
        let row = transfer_to_row(&media, false, 1, false, true, &mut segs);
        assert_eq!(row.format_summary.as_str(), "");
        assert_eq!(row.tag_text.as_str(), "WEBM");
        assert!(row.speed_text.contains("Mbit/s"), "{}", row.speed_text);

        assert_eq!(
            sanitize_torrent_export_filename("ubuntu.iso.torrent"),
            "ubuntu.iso.torrent"
        );
        assert_eq!(
            sanitize_torrent_export_filename("Movie: Part 1? * /test... "),
            "Movie_ Part 1_ _ _test.torrent"
        );
        assert_eq!(sanitize_torrent_export_filename("   "), "export.torrent");
    }

    #[test]
    fn progress_window_with_unit_hides_media_speed_tab_and_formats_bits() {
        use_headless_slint();
        let mut media = demo_telemetry_batch().transfers.remove(1);
        media.download_speed_bps = 12_500_000;
        let win = DownloadProgressWindow::new().unwrap();
        let models = ProgressModels::default();
        models.attach(&win);
        win.set_active_tab(1);
        populate_progress_window_with_unit(&models, &win, &media, true, true);
        assert_eq!(win.get_kind().as_str(), "media");
        assert_eq!(win.get_status().as_str(), "active");
        assert_eq!(win.get_active_tab(), 0);
        assert_eq!(win.get_speed_text().as_str(), "100.0 Mbit/s");
    }

    #[test]
    fn torrent_edits_auto_inspect_paths_and_complete_magnets() {
        assert!(should_auto_preview(r" C:DownloadsLinux.TORRENT "));
        assert!(should_auto_preview(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
        ));
        assert!(!should_auto_preview("magnet:?xt=urn:btih:01234567"));
        assert!(!should_auto_preview("https://example.org/movie.mp4"));
    }

    #[test]
    fn live_connections_delta_uses_max_connections_when_ramping_or_paused() {
        let mut transfer = demo_telemetry_batch()
            .transfers
            .into_iter()
            .find(|t| t.kind == TransferKind::Http)
            .unwrap();
        // Ramp-up / tail: active_connections (2) < max_connections (8).
        transfer.active_connections = 2;
        transfer.max_connections = 8;
        assert_eq!(effective_connections_count(&transfer), 8);
        assert_eq!(compute_next_connections(&transfer, 1), 9);
        assert_eq!(compute_next_connections(&transfer, -1), 7);

        // Paused: active_connections == 0, max_connections == 8.
        transfer.status = TransferStatus::Paused;
        transfer.active_connections = 0;
        transfer.max_connections = 8;
        assert_eq!(effective_connections_count(&transfer), 8);
        assert_eq!(compute_next_connections(&transfer, 1), 9);
        assert_eq!(compute_next_connections(&transfer, -1), 7);

        // Clamping at boundaries 1..=32.
        transfer.max_connections = 1;
        assert_eq!(compute_next_connections(&transfer, -1), 1);
        transfer.max_connections = 32;
        assert_eq!(compute_next_connections(&transfer, 1), 32);
    }

    #[test]
    fn sanitize_torrent_export_filename_handles_multibyte_utf8_without_panicking() {
        assert_eq!(
            sanitize_torrent_export_filename("日本語abc"),
            "日本語abc.torrent"
        );
        assert_eq!(
            sanitize_torrent_export_filename("日本語abc.TORRENT"),
            "日本語abc.torrent"
        );
        assert_eq!(
            sanitize_torrent_export_filename("foo:bar?.torrent"),
            "foo_bar_.torrent"
        );
    }
}
