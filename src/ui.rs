use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui::{
    self, Color32, Frame, Margin, Pos2, Rect, RichText, Rounding, Stroke, Vec2,
};

use crate::config::{
    apply_theme, config_file_path, downloads_dir, load_config, save_config, total_cpu_threads,
    AppConfig, ArchiveFormat, CompressionLevel, OutputLocation, Palette, SplitPreset, ThemeMode,
};
use crate::engine::{
    all_belong_to_same_split_archive, cleanup_compress_artifacts, compute_paths_total_size,
    detect_batch_archives, detect_single_root_folder, format_bytes, format_eta,
    inspect_archive_candidate, list_archive_contents, parse_volume_path, resolve_unique_path,
    run_compress, run_extract, run_verify, sanitize_name, strip_archive_ext, ArchiveEntryInfo,
    ExtractOptions, InspectedArchive,
};
use crate::updater::{
    download_installer_exe, fetch_latest_release, DownloadError, ReleaseInfo, UpdateEvent,
};
use crate::win::{open_in_explorer, win_native, win_shell};
use crate::{
    BAD_PASSWORD_MARKER, CANCELLED_MARKER, CURRENT_VERSION, PASSWORD_REQUIRED_MARKER,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppMode {
    Compress,
    Extract,
    Verify,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PasswordTarget {
    Extract,
    Verify,
    Preview,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveView {
    Main,
    Settings,
}

#[derive(Clone)]
pub(crate) struct VerifyReport {
    pub(crate) title: String,
    pub(crate) headline: String,
    pub(crate) archive_name: String,
    pub(crate) format_label: String,
    pub(crate) parts_count: usize,
    pub(crate) entries_count: usize,
    pub(crate) checked_bytes: u64,
    pub(crate) elapsed_secs: f64,
}

pub(crate) enum WorkerMessage {
    Progress {
        fraction: Option<f32>,
        bytes_done: u64,
        total_bytes: u64,
        speed_mbps: f64,
        eta_secs: Option<f64>,
        status: String,
    },
    Done {
        summary: String,
        result_path: Option<PathBuf>,
        verify_report: Option<VerifyReport>,
        prune_missing_inputs: bool,
    },
    PasswordRequired {
        bad_password: bool,
    },
    Cancelled,
    Error(String),
}

struct PendingArchive {
    base_path: PathBuf,
    volumes: Vec<PathBuf>,
    format: ArchiveFormat,
    encrypted: bool,
}

struct PreviewTarget {
    base_path: PathBuf,
    volumes: Vec<PathBuf>,
    format: ArchiveFormat,
    encrypted: bool,
}

#[derive(Clone)]
struct BatchArchiveItem {
    base_path: PathBuf,
    volumes: Vec<PathBuf>,
    format: ArchiveFormat,
    encrypted: bool,
}

impl From<InspectedArchive> for BatchArchiveItem {
    fn from(value: InspectedArchive) -> Self {
        Self {
            base_path: value.base_path,
            volumes: value.volumes,
            format: value.format,
            encrypted: value.encrypted,
        }
    }
}

impl BatchArchiveItem {
    fn display_name(&self) -> String {
        self.base_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.base_path.display().to_string())
    }
}

struct BatchRunState {
    mode: AppMode,
    items: Vec<BatchArchiveItem>,
    current_idx: usize,
    started_at: Instant,
    ok_count: usize,
    skipped: Vec<String>,
    failed: Vec<(String, String)>,
}

#[derive(Clone)]
struct UpdateWarningModal {
    message: String,
    release_url: String,
}

struct PasswordPrompt {
    archive_name: String,
    target: PasswordTarget,
    preview_target: Option<PreviewTarget>,
    can_skip: bool,
    password: String,
    show_password: bool,
    error_message: Option<String>,
    just_opened: bool,
}

struct CompressPasswordPrompt {
    archive_name: String,
    password: String,
    confirm_password: String,
    show_password: bool,
    error_message: Option<String>,
    just_opened: bool,
}

struct PreviewEntryRow {
    info: ArchiveEntryInfo,
    selected: bool,
}

struct ArchivePreviewState {
    archive_name: String,
    base_path: PathBuf,
    volumes: Vec<PathBuf>,
    format: ArchiveFormat,
    encrypted: bool,
    loading: bool,
    error: Option<String>,
    entries: Vec<PreviewEntryRow>,
    search_query: String,
    detected_single_root: Option<String>,
    total_unpacked: u64,
    total_files: usize,
    total_dirs: usize,
    selection_tree: PreviewSelectionTree,
    cancel_flag: Arc<AtomicBool>,
    rx: Option<Receiver<Result<Vec<ArchiveEntryInfo>, String>>>,
}

struct FirstRunIntroAnim {
    started_at: Instant,
    collapsing_from: Option<(Instant, Rect)>,
    last_card_rect: Option<Rect>,
    hovered: bool,
    saved_hint: bool,
}

pub(crate) struct ArchiverApp {
    config: AppConfig,
    view: ActiveView,
    total_cores: usize,

    inputs: Vec<PathBuf>,
    inputs_total_size: Option<u64>,
    size_calc_gen: u64,
    size_calc_shared_gen: Arc<AtomicU64>,
    size_rx: Option<Receiver<(u64, u64)>>,

    mode: AppMode,
    format: ArchiveFormat,
    level: CompressionLevel,
    split_preset: SplitPreset,
    custom_split_input: String,
    output_name: String,
    compress_with_password: bool,
    current_archive_encrypted: bool,
    active_password: Option<String>,
    pending_selected_paths: Option<HashSet<String>>,

    pending_archive: Option<PendingArchive>,
    pending_batch_archives: Option<Vec<BatchArchiveItem>>,
    batch_candidates: Vec<BatchArchiveItem>,
    active_batch: Option<BatchRunState>,
    password_prompt: Option<PasswordPrompt>,
    compress_password_prompt: Option<CompressPasswordPrompt>,
    preview_modal: Option<ArchivePreviewState>,
    confirm_delete_source_modal: bool,
    verify_result_modal: Option<VerifyReport>,
    update_warning_modal: Option<UpdateWarningModal>,

    first_run_anim: Option<FirstRunIntroAnim>,
    settings_btn_rect: Option<Rect>,
    settings_pulse_until: Option<Instant>,

    // Интеграция с Windows
    context_menu_enabled: bool,
    context_menu_needs_update: bool,
    assoc_main_enabled: bool,
    assoc_7z_enabled: bool,
    assoc_rar_enabled: bool,
    assoc_tar_enabled: bool,
    assoc_needs_update: bool,
    shell_notice: Option<(String, bool)>,

    // Обновления с GitHub
    is_installed_app: bool,
    update_rx: Option<Receiver<UpdateEvent>>,
    update_checking: bool,
    update_downloading: bool,
    available_update: Option<ReleaseInfo>,
    update_notice: Option<(String, bool)>,
    update_warning_url: Option<String>,

    // Выполнение задачи
    is_busy: bool,
    cancel_flag: Option<Arc<AtomicBool>>,
    progress: Option<f32>,
    bytes_done: u64,
    total_bytes: u64,
    speed_mbps: f64,
    eta_secs: Option<f64>,
    status_text: String,
    is_error: bool,
    last_task_succeeded: bool,
    last_result_path: Option<PathBuf>,

    rx: Option<Receiver<WorkerMessage>>,
}

impl ArchiverApp {
    pub(crate) fn new(cc: &eframe::CreationContext<'_>, initial_paths: Vec<PathBuf>) -> Self {
        let config = load_config();
        apply_theme(&cc.egui_ctx, config.theme);

        let context_menu_enabled = win_shell::is_context_menu_enabled();
        let context_menu_needs_update =
            context_menu_enabled && win_shell::context_menu_needs_update();
        let assoc_main_enabled = win_shell::is_assoc_main_enabled();
        let assoc_7z_enabled = win_shell::is_assoc_7z_enabled();
        let assoc_rar_enabled = win_shell::is_assoc_rar_enabled();
        let assoc_tar_enabled = win_shell::is_assoc_tar_enabled();
        let assoc_needs_update = win_shell::assoc_needs_update();
        let is_installed_app = win_shell::is_installed_version();

        let check_on_start = config.check_updates_on_start;
        let show_intro = !config.first_run_hint_shown && initial_paths.is_empty();

        let mut app = Self {
            format: config.default_format,
            level: config.default_level,
            custom_split_input: config.custom_split_mb.to_string(),
            config,
            view: ActiveView::Main,
            total_cores: total_cpu_threads(),
            inputs: Vec::new(),
            inputs_total_size: None,
            size_calc_gen: 0,
            size_calc_shared_gen: Arc::new(AtomicU64::new(0)),
            size_rx: None,
            mode: AppMode::Compress,
            split_preset: SplitPreset::None,
            output_name: String::new(),
            compress_with_password: false,
            current_archive_encrypted: false,
            active_password: None,
            pending_selected_paths: None,
            pending_archive: None,
            pending_batch_archives: None,
            batch_candidates: Vec::new(),
            active_batch: None,
            password_prompt: None,
            compress_password_prompt: None,
            preview_modal: None,
            confirm_delete_source_modal: false,
            verify_result_modal: None,
            update_warning_modal: None,
            first_run_anim: if show_intro {
                Some(FirstRunIntroAnim {
                    started_at: Instant::now(),
                    collapsing_from: None,
                    last_card_rect: None,
                    hovered: false,
                    saved_hint: false,
                })
            } else {
                None
            },
            settings_btn_rect: None,
            settings_pulse_until: None,
            context_menu_enabled,
            context_menu_needs_update,
            assoc_main_enabled,
            assoc_7z_enabled,
            assoc_rar_enabled,
            assoc_tar_enabled,
            assoc_needs_update,
            shell_notice: None,
            is_installed_app,
            update_rx: None,
            update_checking: false,
            update_downloading: false,
            available_update: None,
            update_notice: None,
            update_warning_url: None,
            is_busy: false,
            cancel_flag: None,
            progress: None,
            bytes_done: 0,
            total_bytes: 0,
            speed_mbps: 0.0,
            eta_secs: None,
            status_text: "Готов к работе. Перетащи файлы, папку или архив.".to_string(),
            is_error: false,
            last_task_succeeded: false,
            last_result_path: None,
            rx: None,
        };

        if !initial_paths.is_empty() {
            app.add_paths(initial_paths, true, &cc.egui_ctx);
        }

        if check_on_start {
            app.trigger_update_check(false, &cc.egui_ctx);
        }

        app
    }

    fn effective_threads(&self) -> usize {
        if self.config.max_threads == 0 {
            self.total_cores
        } else {
            self.config.max_threads.clamp(1, self.total_cores)
        }
    }

    fn refresh_shell_status(&mut self) {
        self.context_menu_enabled = win_shell::is_context_menu_enabled();
        self.context_menu_needs_update =
            self.context_menu_enabled && win_shell::context_menu_needs_update();
        self.assoc_main_enabled = win_shell::is_assoc_main_enabled();
        self.assoc_7z_enabled = win_shell::is_assoc_7z_enabled();
        self.assoc_rar_enabled = win_shell::is_assoc_rar_enabled();
        self.assoc_tar_enabled = win_shell::is_assoc_tar_enabled();
        self.assoc_needs_update = win_shell::assoc_needs_update();
    }

    fn trigger_update_check(&mut self, manual: bool, ctx: &egui::Context) {
        if self.update_checking || self.update_downloading {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.update_rx = Some(rx);
        self.update_checking = true;
        self.update_warning_url = None;
        if manual {
            self.update_notice = Some(("Проверка обновлений на GitHub...".to_string(), false));
        }

        let ctx_clone = ctx.clone();
        thread::spawn(move || {
            let result = fetch_latest_release();
            let _ = tx.send(UpdateEvent::CheckFinished { manual, result });
            ctx_clone.request_repaint();
        });
    }

    fn trigger_update_install(&mut self, ctx: &egui::Context) {
        let Some(info) = self.available_update.clone() else {
            return;
        };

        if self.is_installed_app {
            if let Some(url) = info.setup_download_url {
                if self.update_downloading {
                    return;
                }
                let (tx, rx) = mpsc::channel();
                self.update_rx = Some(rx);
                self.update_downloading = true;
                self.update_warning_url = None;
                self.update_notice =
                    Some((format!("Скачиваю установщик {}...", info.tag), false));
                let tag = info.tag.clone();
                let expected_sha256 = info.setup_sha256.clone();
                let release_url = info.html_url.clone();
                let ctx_clone = ctx.clone();
                thread::spawn(move || {
                    let res = download_installer_exe(
                        &url,
                        &tag,
                        expected_sha256.as_deref(),
                        &release_url,
                    );
                    let _ = tx.send(UpdateEvent::DownloadFinished(res));
                    ctx_clone.request_repaint();
                });
                return;
            }
        }

        win_native::open_url(&info.html_url);
    }

    fn poll_updates(&mut self) {
        let mut clear_rx = false;
        if let Some(rx) = &self.update_rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    UpdateEvent::CheckFinished { manual, result } => {
                        self.update_checking = false;
                        clear_rx = true;
                        match result {
                            Ok(Some(info)) => {
                                let tag = info.tag.clone();
                                self.available_update = Some(info);
                                if manual {
                                    self.update_notice = Some((
                                        format!("Доступна новая версия {tag}!"),
                                        false,
                                    ));
                                }
                            }
                            Ok(None) => {
                                self.available_update = None;
                                if manual {
                                    self.update_notice = Some((
                                        format!("У тебя актуальная версия (v{CURRENT_VERSION})."),
                                        false,
                                    ));
                                }
                            }
                            Err(err) => {
                                if manual {
                                    self.update_notice = Some((err, true));
                                }
                            }
                        }
                    }
                    UpdateEvent::DownloadFinished(result) => {
                        self.update_downloading = false;
                        clear_rx = true;
                        match result {
                            Ok(setup_path) => match Command::new(&setup_path).spawn() {
                                Ok(_) => {
                                    self.update_warning_url = None;
                                    self.update_notice = Some((
                                        "SHA-256 подтверждён. Установщик запущен — обновление заменит текущую версию."
                                            .to_string(),
                                        false,
                                    ));
                                    self.status_text =
                                        "Запущен проверенный установщик новой версии RustArch."
                                            .to_string();
                                }
                                Err(err) => {
                                    self.update_notice = Some((
                                        format!("Скачано и проверено, но не удалось запустить: {err}"),
                                        true,
                                    ));
                                }
                            },
                            Err(DownloadError::Network(err)) => {
                                self.update_warning_url = None;
                                self.update_notice = Some((err, true));
                            }
                            Err(DownloadError::ChecksumMissing { release_url }) => {
                                let short_msg = "GitHub не передал SHA-256 установщика — обновление не запущено. Скачайте последний релиз с GitHub автора:";
                                self.update_warning_url = Some(release_url.clone());
                                self.update_notice = Some((short_msg.to_string(), true));
                                self.is_error = true;
                                self.status_text =
                                    "Обновление остановлено: не найден эталонный SHA-256."
                                        .to_string();
                                self.update_warning_modal = Some(UpdateWarningModal {
                                    message: short_msg.to_string(),
                                    release_url,
                                });
                            }
                            Err(DownloadError::ChecksumMismatch {
                                expected,
                                actual,
                                release_url,
                            }) => {
                                let short_msg = "SHA-256 установщика не совпал с оригиналом — файл удалён и не запущен. Скачайте последний релиз с GitHub автора:";
                                self.update_warning_url = Some(release_url.clone());
                                self.update_notice = Some((short_msg.to_string(), true));
                                self.is_error = true;
                                self.status_text =
                                    "Обновление отклонено: SHA-256 установщика не совпал с оригиналом."
                                        .to_string();
                                self.update_warning_modal = Some(UpdateWarningModal {
                                    message: format!(
                                        "{short_msg}\n\nОжидался: {expected}\nПолучен: {actual}"
                                    ),
                                    release_url,
                                });
                            }
                        }
                    }
                }
            }
        }
        if clear_rx {
            self.update_rx = None;
        }
    }

    fn split_limit_bytes(&self) -> Option<u64> {
        const MB_DECIMAL: u64 = 1_000_000;
        match self.split_preset {
            SplitPreset::None => None,
            SplitPreset::Discord19 => Some(19 * MB_DECIMAL),
            SplitPreset::Mb50 => Some(50 * MB_DECIMAL),
            SplitPreset::Mb100 => Some(100 * MB_DECIMAL),
            SplitPreset::Custom => parse_custom_split_mb(&self.custom_split_input)
                .map(|mb| mb.saturating_mul(MB_DECIMAL)),
        }
    }

    fn split_limit_label(&self) -> Option<String> {
        match self.split_preset {
            SplitPreset::None => None,
            SplitPreset::Discord19 => Some("19 МБ".to_string()),
            SplitPreset::Mb50 => Some("50 МБ".to_string()),
            SplitPreset::Mb100 => Some("100 МБ".to_string()),
            SplitPreset::Custom => {
                parse_custom_split_mb(&self.custom_split_input).map(|mb| format!("{mb} МБ"))
            }
        }
    }

    fn current_archive_display_name(&self) -> String {
        if let Some(first) = self.inputs.first() {
            let base = parse_volume_path(first)
                .map(|v| v.base_path)
                .unwrap_or_else(|| first.clone());
            base.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| base.display().to_string())
        } else {
            "archive".to_string()
        }
    }

    fn open_password_prompt(&mut self, error_message: Option<String>) {
        if let Some(batch) = &self.active_batch {
            let target = if batch.mode == AppMode::Verify {
                PasswordTarget::Verify
            } else {
                PasswordTarget::Extract
            };
            let archive_name = batch
                .items
                .get(batch.current_idx)
                .map(BatchArchiveItem::display_name)
                .unwrap_or_else(|| "archive".to_string());
            self.password_prompt = Some(PasswordPrompt {
                archive_name,
                target,
                preview_target: None,
                can_skip: true,
                password: String::new(),
                show_password: true,
                error_message,
                just_opened: true,
            });
            return;
        }

        let target = if self.mode == AppMode::Verify {
            PasswordTarget::Verify
        } else {
            PasswordTarget::Extract
        };
        self.password_prompt = Some(PasswordPrompt {
            archive_name: self.current_archive_display_name(),
            target,
            preview_target: None,
            can_skip: false,
            password: String::new(),
            show_password: true,
            error_message,
            just_opened: true,
        });
    }

    fn open_preview_password_prompt(
        &mut self,
        preview_target: PreviewTarget,
        error_message: Option<String>,
    ) {
        let archive_name = preview_target
            .base_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| preview_target.base_path.display().to_string());
        self.password_prompt = Some(PasswordPrompt {
            archive_name,
            target: PasswordTarget::Preview,
            preview_target: Some(preview_target),
            can_skip: false,
            password: String::new(),
            show_password: true,
            error_message,
            just_opened: true,
        });
    }

    fn open_archive_preview(
        &mut self,
        base_path: PathBuf,
        volumes: Vec<PathBuf>,
        format: ArchiveFormat,
        encrypted: bool,
        ctx: &egui::Context,
    ) {
        if let Some(prev) = self.preview_modal.take() {
            prev.cancel_flag.store(true, Ordering::Relaxed);
        }

        if encrypted && self.active_password.is_none() {
            self.open_preview_password_prompt(
                PreviewTarget {
                    base_path,
                    volumes,
                    format,
                    encrypted,
                },
                None,
            );
            return;
        }

        let archive_name = base_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| base_path.display().to_string());

        let (tx, rx) = mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel_flag);
        let volumes_clone = volumes.clone();
        let password_clone = self.active_password.clone();
        let ctx_clone = ctx.clone();

        thread::spawn(move || {
            let res = list_archive_contents(
                &volumes_clone,
                format,
                password_clone.as_deref(),
                &cancel_clone,
            );
            let _ = tx.send(res);
            ctx_clone.request_repaint();
        });

        self.preview_modal = Some(ArchivePreviewState {
            archive_name,
            base_path,
            volumes,
            format,
            encrypted,
            loading: true,
            error: None,
            entries: Vec::new(),
            search_query: String::new(),
            detected_single_root: None,
            total_unpacked: 0,
            total_files: 0,
            total_dirs: 0,
            selection_tree: PreviewSelectionTree::default(),
            cancel_flag,
            rx: Some(rx),
        });
    }

    fn poll_archive_preview(&mut self) {
        let Some(state) = self.preview_modal.as_mut() else {
            return;
        };
        let mut received: Option<Result<Vec<ArchiveEntryInfo>, String>> = None;
        if let Some(rx) = &state.rx {
            if let Ok(res) = rx.try_recv() {
                received = Some(res);
            }
        }
        let Some(res) = received else {
            return;
        };

        state.loading = false;
        state.rx = None;

        match res {
            Ok(entries) => {
                let single_root = detect_single_root_folder(
                    entries.iter().map(|e| (e.path.as_str(), e.is_dir)),
                );
                let mut total_unpacked = 0u64;
                let mut total_files = 0usize;
                let mut total_dirs = 0usize;
                let mut rows = Vec::with_capacity(entries.len());
                for info in entries {
                    if info.is_dir {
                        total_dirs += 1;
                    } else {
                        total_files += 1;
                        total_unpacked = total_unpacked.saturating_add(info.unpacked_size);
                    }
                    rows.push(PreviewEntryRow {
                        info,
                        selected: true,
                    });
                }
                state.detected_single_root = single_root;
                state.total_unpacked = total_unpacked;
                state.total_files = total_files;
                state.total_dirs = total_dirs;
                state.selection_tree = PreviewSelectionTree::build(&rows);
                state.entries = rows;
            }
            Err(err) if err.contains(CANCELLED_MARKER) => {}
            Err(err)
                if err.contains(BAD_PASSWORD_MARKER)
                    || err.contains(PASSWORD_REQUIRED_MARKER) =>
            {
                let bad_pw = err.contains(BAD_PASSWORD_MARKER);
                let target = PreviewTarget {
                    base_path: state.base_path.clone(),
                    volumes: state.volumes.clone(),
                    format: state.format,
                    encrypted: true,
                };
                self.active_password = None;
                self.preview_modal = None;
                let err_msg = if bad_pw {
                    Some("Неверный пароль. Проверь раскладку и попробуй ещё раз.".to_string())
                } else {
                    None
                };
                self.open_preview_password_prompt(target, err_msg);
            }
            Err(err) => {
                state.error = Some(err);
            }
        }
    }

    fn open_compress_password_prompt(&mut self) {
        let clean_name = sanitize_name(&self.output_name);
        let ext = self.format.extension();
        let archive_name = if clean_name.to_lowercase().ends_with(ext) {
            clean_name
        } else {
            format!("{clean_name}{ext}")
        };
        self.compress_password_prompt = Some(CompressPasswordPrompt {
            archive_name,
            password: String::new(),
            confirm_password: String::new(),
            show_password: true,
            error_message: None,
            just_opened: true,
        });
    }

    fn trigger_size_recalc(&mut self, ctx: &egui::Context) {
        self.size_calc_gen = self.size_calc_gen.wrapping_add(1);
        let gen = self.size_calc_gen;
        self.size_calc_shared_gen.store(gen, Ordering::Relaxed);
        self.inputs_total_size = None;

        if self.inputs.is_empty() {
            self.size_rx = None;
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.size_rx = Some(rx);
        let paths = self.inputs.clone();
        let shared_gen = Arc::clone(&self.size_calc_shared_gen);
        let ctx_clone = ctx.clone();

        thread::spawn(move || {
            if let Some(total) = compute_paths_total_size(&paths, gen, &shared_gen) {
                if shared_gen.load(Ordering::Relaxed) == gen {
                    let _ = tx.send((gen, total));
                    ctx_clone.request_repaint();
                }
            }
        });
    }

    fn poll_size_calc(&mut self) {
        let mut finished = false;
        if let Some(rx) = &self.size_rx {
            while let Ok((gen, total)) = rx.try_recv() {
                if gen == self.size_calc_gen {
                    self.inputs_total_size = Some(total);
                    finished = true;
                }
            }
        }
        if finished {
            self.size_rx = None;
        }
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>, from_drop: bool, ctx: &egui::Context) {
        if paths.is_empty() || self.is_busy {
            return;
        }

        let single_archive_candidate = if paths.len() == 1 {
            Some(paths[0].clone())
        } else if all_belong_to_same_split_archive(&paths) {
            Some(paths[0].clone())
        } else {
            None
        };

        if let Some(candidate) = single_archive_candidate {
            match inspect_archive_candidate(&candidate) {
                Ok(Some(inspected)) => {
                    if from_drop
                        && self.config.auto_extract_without_confirm
                        && self.inputs.is_empty()
                    {
                        self.setup_extract_and_start(
                            inspected.base_path,
                            inspected.volumes,
                            inspected.format,
                            inspected.encrypted,
                            ctx,
                        );
                    } else {
                        self.pending_archive = Some(PendingArchive {
                            base_path: inspected.base_path,
                            volumes: inspected.volumes,
                            format: inspected.format,
                            encrypted: inspected.encrypted,
                        });
                    }
                    return;
                }
                Err(missing_err) => {
                    self.is_error = true;
                    self.last_task_succeeded = false;
                    self.status_text = format!("Ошибка: {missing_err}");
                    return;
                }
                Ok(None) => {}
            }
        } else if paths.len() >= 2 {
            match detect_batch_archives(&paths) {
                Ok(Some(found)) => {
                    let items: Vec<BatchArchiveItem> =
                        found.into_iter().map(BatchArchiveItem::from).collect();
                    if from_drop
                        && self.config.auto_extract_without_confirm
                        && self.inputs.is_empty()
                    {
                        self.setup_batch_and_start(items, AppMode::Extract, ctx);
                    } else {
                        self.pending_batch_archives = Some(items);
                    }
                    return;
                }
                Err(missing_err) => {
                    self.is_error = true;
                    self.last_task_succeeded = false;
                    self.status_text = format!("Ошибка: {missing_err}");
                    return;
                }
                Ok(None) => {}
            }
        }

        self.append_for_compress(paths, ctx);
    }

    fn refresh_batch_candidates(&mut self) {
        if self.inputs.len() >= 2 && !all_belong_to_same_split_archive(&self.inputs) {
            if let Ok(Some(found)) = detect_batch_archives(&self.inputs) {
                self.batch_candidates = found.into_iter().map(BatchArchiveItem::from).collect();
                return;
            }
        }
        self.batch_candidates.clear();
    }

    fn setup_batch_and_start(
        &mut self,
        items: Vec<BatchArchiveItem>,
        mode: AppMode,
        ctx: &egui::Context,
    ) {
        let mut flat_inputs = Vec::new();
        for item in &items {
            flat_inputs.extend(item.volumes.iter().cloned());
        }
        self.inputs = flat_inputs;
        self.batch_candidates = items.clone();
        self.mode = mode;
        self.compress_with_password = false;
        self.active_password = None;
        self.pending_selected_paths = None;
        self.current_archive_encrypted = items.iter().any(|i| i.encrypted);
        self.output_name.clear();
        self.is_error = false;
        self.last_task_succeeded = false;
        self.last_result_path = None;
        self.view = ActiveView::Main;
        self.trigger_size_recalc(ctx);

        self.active_batch = Some(BatchRunState {
            mode,
            items,
            current_idx: 0,
            started_at: Instant::now(),
            ok_count: 0,
            skipped: Vec::new(),
            failed: Vec::new(),
        });
        self.start_next_batch_item(ctx);
    }

    fn start_next_batch_item(&mut self, ctx: &egui::Context) {
        loop {
            let (mode, idx, total, item) = {
                let Some(batch) = self.active_batch.as_ref() else {
                    return;
                };
                if batch.current_idx >= batch.items.len() {
                    break;
                }
                (
                    batch.mode,
                    batch.current_idx,
                    batch.items.len(),
                    batch.items[batch.current_idx].clone(),
                )
            };

            let name = item.display_name();
            self.format = item.format;
            self.current_archive_encrypted = item.encrypted;

            if item.encrypted && self.active_password.is_none() {
                self.is_busy = false;
                self.is_error = false;
                self.progress = None;
                self.eta_secs = None;
                self.status_text = format!(
                    "[{}/{}] {} — архив защищён паролем. Введи пароль или нажми «Пропустить».",
                    idx + 1,
                    total,
                    name
                );
                self.open_password_prompt(None);
                return;
            }

            let target_opt = if mode == AppMode::Verify {
                None
            } else {
                let Some(dir) = self.resolve_output_dir(item.volumes.first().map(|p| p.as_path()))
                else {
                    if let Some(batch) = self.active_batch.as_mut() {
                        batch
                            .failed
                            .push((name, "Не удалось определить папку назначения.".to_string()));
                        batch.current_idx += 1;
                    }
                    self.active_password = None;
                    continue;
                };
                let raw_target = dir.join(strip_archive_ext(&item.base_path));
                let target = if self.config.overwrite_existing {
                    raw_target
                } else {
                    resolve_unique_path(&raw_target, true, false)
                };
                if let Some(parent) = target.parent() {
                    if let Err(err) = fs::create_dir_all(parent) {
                        if let Some(batch) = self.active_batch.as_mut() {
                            batch.failed.push((
                                name,
                                format!("Не удалось создать папку назначения: {err}"),
                            ));
                            batch.current_idx += 1;
                        }
                        self.active_password = None;
                        continue;
                    }
                }
                Some(target)
            };

            self.spawn_archive_worker(item.base_path, item.volumes, item.format, mode, target_opt, ctx);
            self.status_text = format!("[{}/{}] {} — подготовка...", idx + 1, total, name);
            return;
        }

        self.finish_batch(ctx, false);
    }

    fn finish_batch(&mut self, ctx: &egui::Context, cancelled: bool) {
        let Some(batch) = self.active_batch.take() else {
            return;
        };

        let secs = batch.started_at.elapsed().as_secs_f64();
        let total = batch.items.len();
        let verb = if batch.mode == AppMode::Verify {
            "Проверено"
        } else {
            "Распаковано"
        };

        let mut parts = vec![format!("{verb}: {}/{}", batch.ok_count, total)];
        if !batch.skipped.is_empty() {
            parts.push(format!(
                "пропущено: {} ({})",
                batch.skipped.len(),
                batch.skipped.join(", ")
            ));
        }
        if !batch.failed.is_empty() {
            let err_names: Vec<String> = batch
                .failed
                .iter()
                .map(|(name, err)| format!("{name}: {err}"))
                .collect();
            parts.push(format!(
                "ошибок: {} ({})",
                batch.failed.len(),
                err_names.join("; ")
            ));
        }

        self.is_busy = false;
        self.progress = None;
        self.eta_secs = None;
        self.active_password = None;
        self.pending_selected_paths = None;
        self.rx = None;
        self.cancel_flag = None;

        if cancelled {
            self.is_error = false;
            self.last_task_succeeded = false;
            self.status_text = format!("Пакетная операция отменена • {}", parts.join(" • "));
        } else {
            self.is_error = !batch.failed.is_empty();
            self.last_task_succeeded = batch.ok_count > 0 && batch.failed.is_empty();
            self.status_text = format!("Готово за {:.2} с • {}", secs, parts.join(" • "));
            if self.config.notify_on_complete {
                win_native::play_done_sound();
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
            }
        }

        if batch.mode == AppMode::Extract && self.config.delete_source_after_extract {
            self.inputs.retain(|p| p.exists());
            self.refresh_batch_candidates();
            if self.inputs.is_empty() {
                self.output_name.clear();
                self.mode = AppMode::Compress;
                self.current_archive_encrypted = false;
                self.compress_with_password = false;
                if !self.format.can_compress() {
                    self.format = self.config.default_format;
                }
            }
            self.trigger_size_recalc(ctx);
        }
    }

    fn setup_extract_and_start(
        &mut self,
        base_path: PathBuf,
        volumes: Vec<PathBuf>,
        fmt: ArchiveFormat,
        encrypted: bool,
        ctx: &egui::Context,
    ) {
        self.active_password = None;
        self.pending_selected_paths = None;
        self.active_batch = None;
        self.batch_candidates.clear();
        self.start_extract_task(base_path, volumes, fmt, encrypted, ctx);
    }

    fn start_extract_task(
        &mut self,
        base_path: PathBuf,
        volumes: Vec<PathBuf>,
        fmt: ArchiveFormat,
        encrypted: bool,
        ctx: &egui::Context,
    ) {
        self.inputs = volumes;
        self.batch_candidates.clear();
        self.active_batch = None;
        self.mode = AppMode::Extract;
        self.format = fmt;
        self.compress_with_password = false;
        self.current_archive_encrypted = encrypted;
        self.output_name = strip_archive_ext(&base_path);
        self.is_error = false;
        self.last_task_succeeded = false;
        self.last_result_path = None;
        self.view = ActiveView::Main;
        self.trigger_size_recalc(ctx);
        self.start_task(ctx);
    }

    fn setup_verify_and_start(
        &mut self,
        base_path: PathBuf,
        volumes: Vec<PathBuf>,
        fmt: ArchiveFormat,
        encrypted: bool,
        ctx: &egui::Context,
    ) {
        self.inputs = volumes;
        self.batch_candidates.clear();
        self.active_batch = None;
        self.mode = AppMode::Verify;
        self.format = fmt;
        self.compress_with_password = false;
        self.current_archive_encrypted = encrypted;
        self.active_password = None;
        self.pending_selected_paths = None;
        self.output_name = strip_archive_ext(&base_path);
        self.is_error = false;
        self.last_task_succeeded = false;
        self.last_result_path = None;
        self.view = ActiveView::Main;
        self.trigger_size_recalc(ctx);
        self.start_task(ctx);
    }

    fn append_for_compress(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        if self.mode != AppMode::Compress {
            self.compress_with_password = false;
        }
        self.mode = AppMode::Compress;
        self.active_batch = None;
        self.current_archive_encrypted = false;
        self.active_password = None;
        self.pending_selected_paths = None;
        if !self.format.can_compress() {
            self.format = self.config.default_format;
        }
        if !matches!(self.format, ArchiveFormat::Zip | ArchiveFormat::SevenZ) {
            self.compress_with_password = false;
        }
        for p in paths {
            if !self.inputs.contains(&p) {
                self.inputs.push(p);
            }
        }
        self.refresh_batch_candidates();
        if self.output_name.trim().is_empty() {
            self.suggest_output_name();
        }
        self.is_error = false;
        self.last_task_succeeded = false;
        self.last_result_path = None;
        self.status_text = format!("Выбрано объектов: {}", self.inputs.len());
        self.trigger_size_recalc(ctx);
    }

    fn suggest_output_name(&mut self) {
        if matches!(self.mode, AppMode::Extract | AppMode::Verify) && !self.inputs.is_empty() {
            let base = parse_volume_path(&self.inputs[0])
                .map(|v| v.base_path)
                .unwrap_or_else(|| self.inputs[0].clone());
            self.output_name = strip_archive_ext(&base);
        } else if self.inputs.len() == 1 {
            let p = &self.inputs[0];
            if p.is_dir() {
                self.output_name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "archive".to_string());
            } else {
                self.output_name = p
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "archive".to_string());
            }
        } else if !self.inputs.is_empty() {
            self.output_name = "archive".to_string();
        } else {
            self.output_name.clear();
        }
    }

    fn resolve_output_dir(&self, fallback_source: Option<&Path>) -> Option<PathBuf> {
        let source_parent = fallback_source
            .or_else(|| self.inputs.first().map(|p| p.as_path()))
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf());

        match self.config.output_location {
            OutputLocation::Downloads => downloads_dir().or(source_parent),
            OutputLocation::NextToSource => source_parent.or_else(downloads_dir),
            OutputLocation::Custom => self
                .config
                .custom_output_dir
                .clone()
                .filter(|p| !p.as_os_str().is_empty())
                .or_else(downloads_dir)
                .or(source_parent),
        }
    }

    fn target_path(&self) -> Option<PathBuf> {
        if self.mode == AppMode::Verify {
            return None;
        }
        let dir = self.resolve_output_dir(None)?;
        let clean_name = sanitize_name(&self.output_name);
        if clean_name.is_empty() {
            return None;
        }
        let will_split = self.mode == AppMode::Compress && self.split_limit_bytes().is_some();
        let raw_target = match self.mode {
            AppMode::Compress => {
                let ext = self.format.extension();
                let final_name = if clean_name.to_lowercase().ends_with(ext) {
                    clean_name
                } else {
                    format!("{clean_name}{ext}")
                };
                dir.join(final_name)
            }
            AppMode::Extract => dir.join(clean_name),
            AppMode::Verify => return None,
        };

        if self.config.overwrite_existing {
            Some(raw_target)
        } else {
            Some(resolve_unique_path(
                &raw_target,
                self.mode == AppMode::Extract,
                will_split,
            ))
        }
    }

    fn start_task(&mut self, ctx: &egui::Context) {
        if self.is_busy || self.inputs.is_empty() {
            return;
        }

        if matches!(self.mode, AppMode::Extract | AppMode::Verify)
            && self.batch_candidates.len() >= 2
        {
            let items = self.batch_candidates.clone();
            self.setup_batch_and_start(items, self.mode, ctx);
            return;
        }

        if matches!(self.mode, AppMode::Extract | AppMode::Verify)
            && self.current_archive_encrypted
            && self.active_password.is_none()
        {
            self.is_error = false;
            self.status_text = "Архив защищён паролем — введи пароль для продолжения.".to_string();
            self.open_password_prompt(None);
            return;
        }

        if self.mode == AppMode::Compress {
            if !self.format.can_compress() {
                self.format = self.config.default_format;
            }
            if !matches!(self.format, ArchiveFormat::Zip | ArchiveFormat::SevenZ) {
                self.compress_with_password = false;
                self.active_password = None;
            }
            if self.split_preset == SplitPreset::Custom && self.split_limit_bytes().is_none() {
                self.is_error = true;
                self.last_task_succeeded = false;
                self.active_password = None;
                self.status_text = "Укажи целое число МБ больше 0 для Split Archive.".to_string();
                return;
            }
            if self.compress_with_password
                && matches!(self.format, ArchiveFormat::Zip | ArchiveFormat::SevenZ)
                && self.active_password.is_none()
            {
                if self.target_path().is_none() {
                    self.is_error = true;
                    self.last_task_succeeded = false;
                    self.status_text = "Укажи корректное имя для результата.".to_string();
                    return;
                }
                self.is_error = false;
                self.status_text = "Задай пароль для защиты создаваемого архива.".to_string();
                self.open_compress_password_prompt();
                return;
            }
        }

        let target_opt = if self.mode == AppMode::Verify {
            None
        } else {
            let Some(target) = self.target_path() else {
                self.is_error = true;
                self.last_task_succeeded = false;
                self.active_password = None;
                self.status_text = "Укажи корректное имя для результата.".to_string();
                return;
            };
            if let Some(parent) = target.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    self.is_error = true;
                    self.last_task_succeeded = false;
                    self.active_password = None;
                    self.status_text = format!("Не удалось создать папку назначения: {err}");
                    return;
                }
            }
            Some(target)
        };

        let base_path = parse_volume_path(&self.inputs[0])
            .map(|v| v.base_path)
            .unwrap_or_else(|| self.inputs[0].clone());
        let inputs = self.inputs.clone();
        let mode = self.mode;
        let format = self.format;
        self.spawn_archive_worker(base_path, inputs, format, mode, target_opt, ctx);
    }

    fn spawn_archive_worker(
        &mut self,
        base_path: PathBuf,
        inputs: Vec<PathBuf>,
        format: ArchiveFormat,
        mode: AppMode,
        target_opt: Option<PathBuf>,
        ctx: &egui::Context,
    ) {
        let (tx, rx) = mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.rx = Some(rx);
        self.cancel_flag = Some(Arc::clone(&cancel_flag));
        self.is_busy = true;
        self.is_error = false;
        self.last_task_succeeded = false;
        self.progress = Some(0.0_f32);
        self.bytes_done = 0;
        self.total_bytes = 0;
        self.speed_mbps = 0.0;
        self.eta_secs = None;
        if self.active_batch.is_none() {
            self.last_result_path = None;
        }
        self.status_text = "Подготовка...".to_string();

        let level = self.level;
        let split_bytes = self.split_limit_bytes();
        let smart_skip = self.config.smart_skip_media_zip;
        let verify_after_compress = self.config.verify_integrity_enabled;
        let delete_source_after_extract = self.config.delete_source_after_extract;
        let extract_options = ExtractOptions {
            strip_duplicate_root: self.config.strip_duplicate_root_folder,
            selected_paths: self.pending_selected_paths.clone(),
        };
        let password = self.active_password.clone();
        let compress_with_password = self.compress_with_password;
        let threads = self.effective_threads();
        let ctx_clone = ctx.clone();

        thread::spawn(move || {
            let started = Instant::now();
            match mode {
                AppMode::Compress => {
                    let target = target_opt.expect("target required for compress");
                    let compress_pw = if compress_with_password
                        && matches!(format, ArchiveFormat::Zip | ArchiveFormat::SevenZ)
                    {
                        password.as_deref()
                    } else {
                        None
                    };
                    let result = run_compress(
                        &inputs,
                        &target,
                        format,
                        level,
                        split_bytes,
                        compress_pw,
                        smart_skip,
                        verify_after_compress,
                        threads,
                        Arc::clone(&cancel_flag),
                        tx.clone(),
                        ctx_clone.clone(),
                    );
                    match result {
                        Ok((detail, final_path, verify_report)) => {
                            let secs = started.elapsed().as_secs_f64();
                            let _ = tx.send(WorkerMessage::Done {
                                summary: format!("Готово за {:.2} с • {}", secs, detail),
                                result_path: Some(final_path),
                                verify_report,
                                prune_missing_inputs: false,
                            });
                        }
                        Err(err) if err.contains(CANCELLED_MARKER) => {
                            cleanup_compress_artifacts(&target);
                            let _ = tx.send(WorkerMessage::Cancelled);
                        }
                        Err(err) => {
                            cleanup_compress_artifacts(&target);
                            let _ = tx.send(WorkerMessage::Error(err));
                        }
                    }
                }
                AppMode::Extract => {
                    let target = target_opt.expect("target required for extract");
                    let result = run_extract(
                        &inputs,
                        &target,
                        format,
                        password.as_deref(),
                        delete_source_after_extract,
                        extract_options,
                        threads,
                        Arc::clone(&cancel_flag),
                        tx.clone(),
                        ctx_clone.clone(),
                    );
                    match result {
                        Ok(detail) => {
                            let secs = started.elapsed().as_secs_f64();
                            let _ = tx.send(WorkerMessage::Done {
                                summary: format!("Готово за {:.2} с • {}", secs, detail),
                                result_path: Some(target),
                                verify_report: None,
                                prune_missing_inputs: delete_source_after_extract,
                            });
                        }
                        Err(err) if err.contains(CANCELLED_MARKER) => {
                            let _ = tx.send(WorkerMessage::Cancelled);
                        }
                        Err(err) if err.contains(BAD_PASSWORD_MARKER) => {
                            let _ = tx.send(WorkerMessage::PasswordRequired { bad_password: true });
                        }
                        Err(err) if err.contains(PASSWORD_REQUIRED_MARKER) => {
                            let _ = tx.send(WorkerMessage::PasswordRequired {
                                bad_password: false,
                            });
                        }
                        Err(err) => {
                            let _ = tx.send(WorkerMessage::Error(err));
                        }
                    }
                }
                AppMode::Verify => {
                    let result = run_verify(
                        &inputs,
                        format,
                        password.as_deref(),
                        threads,
                        Arc::clone(&cancel_flag),
                        tx.clone(),
                        ctx_clone.clone(),
                    );
                    match result {
                        Ok((entries_count, checked_bytes)) => {
                            let secs = started.elapsed().as_secs_f64();
                            let archive_name = base_path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| base_path.display().to_string());
                            let report = VerifyReport {
                                title: "Проверка целостности".to_string(),
                                headline: "Архив полностью исправен — нарушений не обнаружено."
                                    .to_string(),
                                archive_name,
                                format_label: format.short_label().to_string(),
                                parts_count: inputs.len(),
                                entries_count,
                                checked_bytes,
                                elapsed_secs: secs,
                            };
                            let _ = tx.send(WorkerMessage::Done {
                                summary: format!(
                                    "Проверка пройдена за {:.2} с • объектов: {} • нарушений не найдено",
                                    secs, entries_count
                                ),
                                result_path: None,
                                verify_report: Some(report),
                                prune_missing_inputs: false,
                            });
                        }
                        Err(err) if err.contains(CANCELLED_MARKER) => {
                            let _ = tx.send(WorkerMessage::Cancelled);
                        }
                        Err(err) if err.contains(BAD_PASSWORD_MARKER) => {
                            let _ = tx.send(WorkerMessage::PasswordRequired { bad_password: true });
                        }
                        Err(err) if err.contains(PASSWORD_REQUIRED_MARKER) => {
                            let _ = tx.send(WorkerMessage::PasswordRequired {
                                bad_password: false,
                            });
                        }
                        Err(err) => {
                            let _ = tx.send(WorkerMessage::Error(err));
                        }
                    }
                }
            }
            ctx_clone.request_repaint();
        });
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let mut finished = false;
        let mut notify_done = false;
        let mut recalc_size = false;
        let mut prompt_password: Option<Option<String>> = None;
        let mut batch_advance = false;
        let mut batch_cancel = false;
        if let Some(rx) = &self.rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMessage::Progress {
                        fraction,
                        bytes_done,
                        total_bytes,
                        speed_mbps,
                        eta_secs,
                        status,
                    } => {
                        self.progress = fraction.map(|f| f.clamp(0.0_f32, 1.0_f32));
                        self.bytes_done = bytes_done;
                        self.total_bytes = total_bytes;
                        self.speed_mbps = speed_mbps;
                        self.eta_secs = eta_secs;
                        self.status_text = if let Some(batch) = &self.active_batch {
                            let total = batch.items.len();
                            let name = batch
                                .items
                                .get(batch.current_idx)
                                .map(BatchArchiveItem::display_name)
                                .unwrap_or_default();
                            format!("[{}/{}] {} — {status}", batch.current_idx + 1, total, name)
                        } else {
                            status
                        };
                    }
                    WorkerMessage::Done {
                        summary,
                        result_path,
                        verify_report,
                        prune_missing_inputs,
                    } => {
                        self.active_password = None;
                        self.pending_selected_paths = None;
                        finished = true;
                        if let Some(batch) = self.active_batch.as_mut() {
                            batch.ok_count += 1;
                            if let Some(rp) = result_path {
                                self.last_result_path = rp.parent().map(|p| p.to_path_buf()).or(Some(rp));
                            }
                            batch.current_idx += 1;
                            batch_advance = true;
                        } else {
                            self.is_busy = false;
                            self.is_error = false;
                            self.last_task_succeeded = true;
                            self.progress = None;
                            self.eta_secs = None;
                            self.status_text = summary;
                            self.last_result_path = result_path;
                            if verify_report.is_some() {
                                self.verify_result_modal = verify_report;
                            }
                            if prune_missing_inputs {
                                let prev_len = self.inputs.len();
                                self.inputs.retain(|p| p.exists());
                                if self.inputs.is_empty() {
                                    self.output_name.clear();
                                    self.mode = AppMode::Compress;
                                    self.current_archive_encrypted = false;
                                    self.compress_with_password = false;
                                    if !self.format.can_compress() {
                                        self.format = self.config.default_format;
                                    }
                                    recalc_size = true;
                                } else if self.inputs.len() != prev_len {
                                    recalc_size = true;
                                }
                            }
                            notify_done = true;
                        }
                    }
                    WorkerMessage::PasswordRequired { bad_password } => {
                        self.is_busy = false;
                        self.is_error = bad_password;
                        self.last_task_succeeded = false;
                        self.progress = None;
                        self.eta_secs = None;
                        self.current_archive_encrypted = true;
                        self.active_password = None;
                        if bad_password {
                            self.status_text =
                                "Неверный пароль — введи пароль заново.".to_string();
                            prompt_password = Some(Some(
                                "Неверный пароль. Проверь раскладку и попробуй ещё раз."
                                    .to_string(),
                            ));
                        } else {
                            self.status_text =
                                "Архив защищён паролем — введи пароль для продолжения."
                                    .to_string();
                            prompt_password = Some(None);
                        }
                        finished = true;
                    }
                    WorkerMessage::Cancelled => {
                        finished = true;
                        if self.active_batch.is_some() {
                            batch_cancel = true;
                        } else {
                            self.is_busy = false;
                            self.is_error = false;
                            self.last_task_succeeded = false;
                            self.progress = None;
                            self.eta_secs = None;
                            self.active_password = None;
                            self.pending_selected_paths = None;
                            self.status_text = "Операция отменена пользователем.".to_string();
                        }
                    }
                    WorkerMessage::Error(err) => {
                        self.active_password = None;
                        self.pending_selected_paths = None;
                        finished = true;
                        if let Some(batch) = self.active_batch.as_mut() {
                            let name = batch
                                .items
                                .get(batch.current_idx)
                                .map(BatchArchiveItem::display_name)
                                .unwrap_or_else(|| "archive".to_string());
                            batch.failed.push((name, err));
                            batch.current_idx += 1;
                            batch_advance = true;
                        } else {
                            self.is_busy = false;
                            self.is_error = true;
                            self.last_task_succeeded = false;
                            self.progress = None;
                            self.eta_secs = None;
                            self.status_text = format!("Ошибка: {err}");
                        }
                    }
                }
            }
        }
        if finished {
            self.rx = None;
            self.cancel_flag = None;
        }
        if batch_cancel {
            self.finish_batch(ctx, true);
        } else if batch_advance {
            self.start_next_batch_item(ctx);
        }
        if recalc_size {
            self.trigger_size_recalc(ctx);
        }
        if let Some(err_msg) = prompt_password {
            self.open_password_prompt(err_msg);
        }
        if notify_done && self.config.notify_on_complete {
            win_native::play_done_sound();
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }
    }

    fn render_top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: Palette) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("RustArch")
                    .size(22.0_f32)
                    .strong()
                    .color(p.text_primary),
            );
            ui.label(
                RichText::new(format!("v{CURRENT_VERSION}"))
                    .size(12.0_f32)
                    .strong()
                    .color(p.accent),
            );
            ui.add_space(6.0_f32);
            let active_threads = self.effective_threads();
            let thread_text = if self.config.max_threads == 0 {
                format!("Потоков CPU: {}  •  mimalloc + zlib-rs", self.total_cores)
            } else {
                format!(
                    "Потоков CPU: {}/{}  •  mimalloc + zlib-rs",
                    active_threads, self.total_cores
                )
            };
            ui.label(RichText::new(thread_text).size(12.0_f32).color(p.text_muted));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (btn_text, next_view) = match self.view {
                    ActiveView::Main => ("Настройки", ActiveView::Settings),
                    ActiveView::Settings => ("← Назад", ActiveView::Main),
                };

                let btn = egui::Button::new(RichText::new(btn_text).size(13.0_f32))
                    .min_size(Vec2::new(96.0_f32, 30.0_f32))
                    .rounding(Rounding::same(6.0_f32));

                let nav_resp = ui.add_enabled(!self.is_busy, btn);
                if self.view == ActiveView::Main {
                    self.settings_btn_rect = Some(nav_resp.rect);
                    if let Some(pulse_start) = self.settings_pulse_until {
                        let dt = pulse_start.elapsed().as_secs_f32();
                        if dt < 0.85_f32 {
                            let progress = (dt / 0.85_f32).clamp(0.0_f32, 1.0_f32);
                            let fade = 1.0_f32 - progress;
                            let expand = 6.0_f32 * progress;
                            let ring_rect = nav_resp.rect.expand(expand);
                            let alpha = (210.0_f32 * fade).round() as u8;
                            ui.painter().rect_stroke(
                                ring_rect,
                                Rounding::same(8.0_f32 + expand * 0.5_f32),
                                Stroke::new(
                                    2.5_f32 * (1.0_f32 - 0.35_f32 * progress),
                                    Color32::from_rgba_unmultiplied(
                                        p.accent.r(),
                                        p.accent.g(),
                                        p.accent.b(),
                                        alpha,
                                    ),
                                ),
                            );
                            ctx.request_repaint();
                        } else {
                            self.settings_pulse_until = None;
                        }
                    }
                }
                if nav_resp.clicked() {
                    if next_view == ActiveView::Settings {
                        self.refresh_shell_status();
                        if self.first_run_anim.take().is_some() && !self.config.first_run_hint_shown
                        {
                            self.config.first_run_hint_shown = true;
                            save_config(&self.config);
                        }
                    }
                    self.view = next_view;
                }

                if let Some(info) = self.available_update.clone() {
                    let upd_label = if self.update_downloading {
                        "Скачивание...".to_string()
                    } else if self.is_installed_app && info.setup_download_url.is_some() {
                        format!("Обновить до {}", info.tag)
                    } else {
                        format!("Доступна {}", info.tag)
                    };

                    let upd_btn = egui::Button::new(
                        RichText::new(upd_label)
                            .size(12.5_f32)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(p.accent)
                    .min_size(Vec2::new(126.0_f32, 30.0_f32))
                    .rounding(Rounding::same(6.0_f32));

                    if ui
                        .add_enabled(!self.is_busy && !self.update_downloading, upd_btn)
                        .clicked()
                    {
                        self.trigger_update_install(ctx);
                    }
                }
            });
        });
    }

    fn render_settings_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: Palette) {
        let mut changed = false;

        if let Some(cfg_path) = config_file_path() {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Файл конфигурации: {}", cfg_path.display()))
                        .size(11.5_f32)
                        .color(p.text_muted),
                )
                .wrap(),
            );
            ui.add_space(4.0_f32);
        }

        ui.label(
            RichText::new("Настройки приложения")
                .size(17.0_f32)
                .strong()
                .color(p.text_primary),
        );
        ui.add_space(2.0_f32);

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(10.0_f32, 10.0_f32);

            // Тема
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Тема оформления").strong().color(p.text_primary));
                ui.add_space(4.0_f32);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_value(&mut self.config.theme, ThemeMode::Dark, "Тёмная (графит)")
                        .changed()
                    {
                        apply_theme(ctx, self.config.theme);
                        changed = true;
                    }
                    if ui
                        .selectable_value(&mut self.config.theme, ThemeMode::Light, "Светлая")
                        .changed()
                    {
                        apply_theme(ctx, self.config.theme);
                        changed = true;
                    }
                });
            });

            // Папка сохранения
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Куда сохранять архивы и распакованные папки")
                        .strong()
                        .color(p.text_primary),
                );
                ui.add_space(4.0_f32);

                let dl_label = match downloads_dir() {
                    Some(d) => format!("В папку «Загрузки» ({})", d.display()),
                    None => "В папку «Загрузки»".to_string(),
                };

                if ui
                    .radio_value(
                        &mut self.config.output_location,
                        OutputLocation::Downloads,
                        dl_label,
                    )
                    .changed()
                {
                    changed = true;
                }

                if ui
                    .radio_value(
                        &mut self.config.output_location,
                        OutputLocation::NextToSource,
                        "Рядом с исходными файлами (в ту же папку)",
                    )
                    .changed()
                {
                    changed = true;
                }

                ui.horizontal(|ui| {
                    if ui
                        .radio_value(
                            &mut self.config.output_location,
                            OutputLocation::Custom,
                            "Своя папка:",
                        )
                        .changed()
                    {
                        changed = true;
                    }

                    let custom_text = self
                        .config
                        .custom_output_dir
                        .as_ref()
                        .map(|d| d.display().to_string())
                        .unwrap_or_else(|| "не выбрана".to_string());
                    ui.label(RichText::new(custom_text).size(12.5_f32).color(p.text_muted));

                    if ui.button("Выбрать...").clicked() {
                        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                            self.config.custom_output_dir = Some(folder);
                            self.config.output_location = OutputLocation::Custom;
                            changed = true;
                        }
                    }
                });
            });

            // Производительность и потоки CPU
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Потоки процессора (CPU)")
                        .strong()
                        .color(p.text_primary),
                );
                ui.add_space(4.0_f32);

                let mut auto_threads = self.config.max_threads == 0;
                if ui
                    .checkbox(
                        &mut auto_threads,
                        format!(
                            "Авто — использовать все доступные потоки ({})",
                            self.total_cores
                        ),
                    )
                    .changed()
                {
                    if auto_threads {
                        self.config.max_threads = 0;
                    } else {
                        self.config.max_threads = (self.total_cores / 2).max(1);
                    }
                    changed = true;
                }

                if !auto_threads {
                    let mut val = self.config.max_threads.clamp(1, self.total_cores);
                    ui.horizontal(|ui| {
                        ui.label("Ограничение потоков:");
                        if ui
                            .add(egui::Slider::new(&mut val, 1..=self.total_cores))
                            .changed()
                        {
                            self.config.max_threads = val;
                            changed = true;
                        }
                        ui.label(
                            RichText::new(format!("из {}", self.total_cores))
                                .size(12.0_f32)
                                .color(p.text_muted),
                        );
                    });
                    ui.label(
                        RichText::new(
                            "Удобно, если хочешь сжимать тяжёлый архив в фоне и спокойно сидеть в браузере или игре без подвисаний. Лимит действует для многопоточных режимов (.7z, .tar.zst, .tar.xz, .tar.gz и файлы ≤ 32 МиБ в .zip без пароля).",
                        )
                        .size(11.5_f32)
                        .color(p.text_muted),
                    );
                }
            });

            // Интеграция с Windows (ПКМ и ассоциации файлов)
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Интеграция с Windows (ПКМ и двойной клик)")
                        .strong()
                        .color(p.text_primary),
                );
                ui.add_space(4.0_f32);

                let mut toggle_menu = self.context_menu_enabled;
                if ui
                    .checkbox(
                        &mut toggle_menu,
                        "Добавить «Открыть в RustArch» в меню правой кнопки мыши (файлы и папки)",
                    )
                    .changed()
                {
                    match win_shell::set_context_menu_enabled(toggle_menu) {
                        Ok(()) => {
                            self.context_menu_enabled = toggle_menu;
                            self.context_menu_needs_update = false;
                            let msg = if toggle_menu {
                                "Пункт «Открыть в RustArch» добавлен в меню ПКМ."
                            } else {
                                "Пункт удалён из меню ПКМ."
                            };
                            self.shell_notice = Some((msg.to_string(), false));
                        }
                        Err(err) => {
                            self.shell_notice =
                                Some((format!("Не удалось обновить реестр: {err}"), true));
                        }
                    }
                }

                let mut toggle_assoc_main = self.assoc_main_enabled;
                if ui
                    .checkbox(
                        &mut toggle_assoc_main,
                        "Открывать двойным кликом: .001 (части Discord), .xz, .zst, .br, .lz4",
                    )
                    .changed()
                {
                    match win_shell::set_assoc_main(toggle_assoc_main) {
                        Ok(()) => {
                            self.assoc_main_enabled = toggle_assoc_main;
                            self.assoc_needs_update = win_shell::assoc_needs_update();
                            let msg = if toggle_assoc_main {
                                "Ассоциации файлов (.001, .xz, .zst, .br, .lz4) включены."
                            } else {
                                "Ассоциации файлов сняты."
                            };
                            self.shell_notice = Some((msg.to_string(), false));
                        }
                        Err(err) => {
                            self.shell_notice =
                                Some((format!("Не удалось обновить ассоциации: {err}"), true));
                        }
                    }
                }

                let mut toggle_assoc_7z = self.assoc_7z_enabled;
                if ui
                    .checkbox(&mut toggle_assoc_7z, "Также открывать двойным кликом .7z")
                    .changed()
                {
                    match win_shell::set_assoc_7z(toggle_assoc_7z) {
                        Ok(()) => {
                            self.assoc_7z_enabled = toggle_assoc_7z;
                            self.assoc_needs_update = win_shell::assoc_needs_update();
                            let msg = if toggle_assoc_7z {
                                "Файлы .7z теперь открываются через RustArch."
                            } else {
                                "Ассоциация .7z снята."
                            };
                            self.shell_notice = Some((msg.to_string(), false));
                        }
                        Err(err) => {
                            self.shell_notice =
                                Some((format!("Не удалось обновить ассоциацию .7z: {err}"), true));
                        }
                    }
                }

                let mut toggle_assoc_rar = self.assoc_rar_enabled;
                if ui
                    .checkbox(&mut toggle_assoc_rar, "Также открывать двойным кликом .rar")
                    .changed()
                {
                    match win_shell::set_assoc_rar(toggle_assoc_rar) {
                        Ok(()) => {
                            self.assoc_rar_enabled = toggle_assoc_rar;
                            self.assoc_needs_update = win_shell::assoc_needs_update();
                            let msg = if toggle_assoc_rar {
                                "Файлы .rar теперь открываются через RustArch."
                            } else {
                                "Ассоциация .rar снята."
                            };
                            self.shell_notice = Some((msg.to_string(), false));
                        }
                        Err(err) => {
                            self.shell_notice =
                                Some((format!("Не удалось обновить ассоциацию .rar: {err}"), true));
                        }
                    }
                }

                let mut toggle_assoc_tar = self.assoc_tar_enabled;
                if ui
                    .checkbox(&mut toggle_assoc_tar, "Также открывать двойным кликом .tar")
                    .changed()
                {
                    match win_shell::set_assoc_tar(toggle_assoc_tar) {
                        Ok(()) => {
                            self.assoc_tar_enabled = toggle_assoc_tar;
                            self.assoc_needs_update = win_shell::assoc_needs_update();
                            let msg = if toggle_assoc_tar {
                                "Файлы .tar теперь открываются через RustArch."
                            } else {
                                "Ассоциация .tar снята."
                            };
                            self.shell_notice = Some((msg.to_string(), false));
                        }
                        Err(err) => {
                            self.shell_notice =
                                Some((format!("Не удалось обновить ассоциацию .tar: {err}"), true));
                        }
                    }
                }

                if self.context_menu_needs_update || self.assoc_needs_update {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Путь к RustArch.exe изменился с момента включения.")
                                .size(12.0_f32)
                                .color(p.accent),
                        );
                        if ui.button("Обновить пути").clicked() {
                            let mut ok = true;
                            if self.context_menu_needs_update {
                                if let Err(e) = win_shell::set_context_menu_enabled(true) {
                                    self.shell_notice = Some((format!("Ошибка ПКМ: {e}"), true));
                                    ok = false;
                                }
                            }
                            if self.assoc_needs_update {
                                if let Err(e) = win_shell::refresh_progid_path() {
                                    self.shell_notice =
                                        Some((format!("Ошибка ассоциаций: {e}"), true));
                                    ok = false;
                                }
                            }
                            if ok {
                                self.refresh_shell_status();
                                self.shell_notice = Some((
                                    "Пути интеграции в реестре обновлены.".to_string(),
                                    false,
                                ));
                            }
                        }
                    });
                }

                if let Some((msg, is_err)) = &self.shell_notice {
                    ui.label(
                        RichText::new(msg)
                            .size(12.0_f32)
                            .color(if *is_err { p.error } else { p.success }),
                    );
                }

                ui.label(
                    RichText::new(
                        "Все записи идут только в ветку текущего пользователя (HKCU) без прав администратора. В Windows 11 пункт ПКМ доступен через Shift + ПКМ или «Показать дополнительные параметры».",
                    )
                    .size(11.5_f32)
                    .color(p.text_muted),
                );
            });

            // Поведение, целостность и уведомления
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Поведение, целостность и уведомления")
                        .strong()
                        .color(p.text_primary),
                );
                ui.add_space(4.0_f32);

                if ui
                    .checkbox(
                        &mut self.config.verify_integrity_enabled,
                        "Проверка целостности архивов (автопроверка после сжатия + кнопка «Проверить» для архивов)",
                    )
                    .changed()
                {
                    if !self.config.verify_integrity_enabled && self.mode == AppMode::Verify {
                        self.mode = AppMode::Extract;
                    }
                    changed = true;
                }

                let mut delete_src = self.config.delete_source_after_extract;
                if ui
                    .checkbox(
                        &mut delete_src,
                        "Автоматически удалять исходный архив после успешной распаковки (включая части .001/.002...)",
                    )
                    .changed()
                {
                    if delete_src {
                        self.confirm_delete_source_modal = true;
                    } else {
                        self.config.delete_source_after_extract = false;
                        changed = true;
                    }
                }

                if ui
                    .checkbox(
                        &mut self.config.auto_extract_without_confirm,
                        "Распаковывать архив сразу при перетаскивании / двойном клике (без окна подтверждения)",
                    )
                    .changed()
                {
                    changed = true;
                }

                if ui
                    .checkbox(
                        &mut self.config.strip_duplicate_root_folder,
                        "Убирать дубликат корневой папки при распаковке (если в архиве одна папка — не создавать обёртку)",
                    )
                    .changed()
                {
                    changed = true;
                }

                if ui
                    .checkbox(
                        &mut self.config.archive_preview_enabled,
                        "Просмотр содержимого архива (показывать кнопку списка файлов и выборочной распаковки)",
                    )
                    .changed()
                {
                    changed = true;
                }

                if ui
                    .checkbox(
                        &mut self.config.overwrite_existing,
                        "Перезаписывать существующие файлы (если выключено — добавит «(1)» к имени)",
                    )
                    .changed()
                {
                    changed = true;
                }

                if ui
                    .checkbox(
                        &mut self.config.smart_skip_media_zip,
                        "Умный пропуск сжатия в .zip для видео, фото и архивов (в разы быстрее без потери качества)",
                    )
                    .changed()
                {
                    changed = true;
                }

                if ui
                    .checkbox(
                        &mut self.config.notify_on_complete,
                        "Системный звук и подсветка на панели задач по завершении операции",
                    )
                    .changed()
                {
                    changed = true;
                }
            });

            // Обновления с GitHub
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let kind_lbl = if self.is_installed_app {
                    "Установленная версия"
                } else {
                    "Portable-версия"
                };
                ui.label(
                    RichText::new(format!(
                        "Обновления (GitHub Releases)  •  v{CURRENT_VERSION} ({kind_lbl})"
                    ))
                    .strong()
                    .color(p.text_primary),
                );
                ui.add_space(4.0_f32);

                if ui
                    .checkbox(
                        &mut self.config.check_updates_on_start,
                        "Автоматически проверять обновления при запуске программы",
                    )
                    .changed()
                {
                    changed = true;
                }

                ui.horizontal(|ui| {
                    let check_btn = egui::Button::new(if self.update_checking {
                        "Проверка..."
                    } else {
                        "Проверить обновления"
                    });
                    if ui
                        .add_enabled(!self.update_checking && !self.update_downloading, check_btn)
                        .clicked()
                    {
                        self.trigger_update_check(true, ctx);
                    }

                    if let Some(info) = self.available_update.clone() {
                        let action_lbl = if self.update_downloading {
                            "Скачивание...".to_string()
                        } else if self.is_installed_app && info.setup_download_url.is_some() {
                            format!("Скачать и установить {}", info.tag)
                        } else {
                            format!("Открыть релиз {}", info.tag)
                        };
                        let btn = egui::Button::new(
                            RichText::new(action_lbl).strong().color(Color32::WHITE),
                        )
                        .fill(p.accent);
                        if ui.add_enabled(!self.update_downloading, btn).clicked() {
                            self.trigger_update_install(ctx);
                        }
                    }
                });

                if let Some((msg, is_err)) = &self.update_notice {
                    ui.add(
                        egui::Label::new(
                            RichText::new(msg)
                                .size(12.0_f32)
                                .color(if *is_err { p.error } else { p.success }),
                        )
                        .wrap(),
                    );
                }

                if let Some(url) = self.update_warning_url.clone() {
                    if ui
                        .link(
                            RichText::new(url.clone())
                                .size(12.0_f32)
                                .color(p.accent),
                        )
                        .clicked()
                    {
                        win_native::open_url(&url);
                    }
                }

                if let Some(info) = self
                    .available_update
                    .as_ref()
                    .filter(|i| !i.changelog.is_empty())
                {
                    ui.add_space(4.0_f32);
                    ui.separator();
                    ui.add_space(4.0_f32);
                    let ver = info.tag.trim_start_matches(['v', 'V']);
                    ui.label(
                        RichText::new(format!("Что нового в v{ver}:"))
                            .strong()
                            .color(p.accent),
                    );
                    ui.add_space(2.0_f32);
                    for line in &info.changelog {
                        ui.add(
                            egui::Label::new(
                                RichText::new(line)
                                    .size(12.5_f32)
                                    .color(p.text_primary),
                            )
                            .wrap(),
                        );
                    }
                }
            });
        });

        if changed {
            save_config(&self.config);
        }
    }

    fn render_main_view(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        p: Palette,
        is_hovering: bool,
    ) {
        let drop_bg = if is_hovering {
            p.drop_hover_bg
        } else {
            p.drop_bg
        };
        let drop_border = if is_hovering { p.accent } else { p.border };

        let drop_resp = Frame::default()
            .fill(drop_bg)
            .rounding(Rounding::same(10.0_f32))
            .inner_margin(Margin::same(15.0_f32))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(120.0_f32);

                ui.vertical_centered(|ui| {
                    ui.add_space(4.0_f32);
                    let title = if is_hovering {
                        "Отпусти, чтобы добавить в RustArch"
                    } else {
                        "Перетащи файлы, папку или архив сюда"
                    };
                    ui.label(
                        RichText::new(title)
                            .size(17.5_f32)
                            .strong()
                            .color(if is_hovering { p.accent } else { p.text_primary }),
                    );
                    ui.add_space(4.0_f32);
                    ui.label(
                        RichText::new(
                            "Сжатие: .zip • .7z • .tar.zst • .tar.xz • .tar.br • .tar.gz • .tar.lz4 • .tar  |  + .tar.bz2, .rar (.part1.rar), .001 и пароли",
                        )
                        .size(12.0_f32)
                        .color(p.text_muted),
                    );
                    ui.add_space(11.0_f32);

                    ui.horizontal(|ui| {
                        let buttons_width = 330.0_f32;
                        let pad = ((ui.available_width() - buttons_width) / 2.0_f32).max(0.0_f32);
                        ui.add_space(pad);

                        if ui
                            .add_enabled(
                                !self.is_busy,
                                egui::Button::new(RichText::new("Выбрать файлы").size(13.5_f32))
                                    .min_size(Vec2::new(160.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                        {
                            if let Some(files) = rfd::FileDialog::new().pick_files() {
                                self.add_paths(files, false, ctx);
                            }
                        }

                        if ui
                            .add_enabled(
                                !self.is_busy,
                                egui::Button::new(RichText::new("Выбрать папку").size(13.5_f32))
                                    .min_size(Vec2::new(160.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                        {
                            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                self.add_paths(vec![folder], false, ctx);
                            }
                        }
                    });
                });
            });

        draw_dashed_rect(
            ui.painter(),
            drop_resp.response.rect,
            Stroke::new(if is_hovering { 2.0_f32 } else { 1.25_f32 }, drop_border),
            8.0_f32,
            5.0_f32,
        );

        // Список выбранных объектов
        if !self.inputs.is_empty() {
            card_frame(p).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let size_tag = match self.inputs_total_size {
                        Some(sz) => format!(" • {}", format_bytes(sz)),
                        None => " • подсчёт...".to_string(),
                    };
                    let lock_tag = if self.current_archive_encrypted
                        && matches!(self.mode, AppMode::Extract | AppMode::Verify)
                    {
                        " • под паролем"
                    } else {
                        ""
                    };
                    let mode_badge = if self.batch_candidates.len() >= 2
                        && self.mode == AppMode::Extract
                    {
                        format!(
                            "Режим: Пакетная распаковка (архивов: {}{size_tag}{lock_tag})",
                            self.batch_candidates.len()
                        )
                    } else if self.batch_candidates.len() >= 2 && self.mode == AppMode::Verify {
                        format!(
                            "Режим: Пакетная проверка (архивов: {}{size_tag}{lock_tag})",
                            self.batch_candidates.len()
                        )
                    } else {
                        match self.mode {
                            AppMode::Compress => {
                                format!("Режим: Упаковка ({}{size_tag})", self.inputs.len())
                            }
                            AppMode::Extract if self.inputs.len() > 1 => {
                                format!(
                                    "Режим: Распаковка (многотомный • частей: {}{size_tag}{lock_tag})",
                                    self.inputs.len()
                                )
                            }
                            AppMode::Extract => {
                                format!("Режим: Распаковка (1{size_tag}{lock_tag})")
                            }
                            AppMode::Verify if self.inputs.len() > 1 => {
                                format!(
                                    "Режим: Проверка целостности (многотомный • частей: {}{size_tag}{lock_tag})",
                                    self.inputs.len()
                                )
                            }
                            AppMode::Verify => {
                                format!("Режим: Проверка целостности (1{size_tag}{lock_tag})")
                            }
                        }
                    };
                    ui.label(RichText::new(mode_badge).strong().color(p.accent));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.is_busy, egui::Button::new("Очистить"))
                            .clicked()
                        {
                            self.inputs.clear();
                            self.batch_candidates.clear();
                            self.active_batch = None;
                            self.output_name.clear();
                            self.mode = AppMode::Compress;
                            self.compress_with_password = false;
                            self.current_archive_encrypted = false;
                            self.active_password = None;
                            self.pending_selected_paths = None;
                            if !self.format.can_compress() {
                                self.format = self.config.default_format;
                            }
                            self.last_result_path = None;
                            self.last_task_succeeded = false;
                            self.status_text = "Список очищен.".to_string();
                            self.trigger_size_recalc(ctx);
                        }
                    });
                });

                ui.separator();

                let mut remove_idx: Option<usize> = None;
                egui::ScrollArea::vertical()
                    .max_height(84.0_f32)
                    .show(ui, |ui| {
                        for (idx, path) in self.inputs.iter().enumerate() {
                            ui.horizontal(|ui| {
                                let kind = if path.is_dir() { "[Папка]" } else { "[Файл]" };
                                ui.label(RichText::new(kind).size(12.0_f32).color(p.text_muted));
                                let name = path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| path.display().to_string());
                                ui.add(egui::Label::new(name).truncate())
                                    .on_hover_text(path.display().to_string());

                                if self.mode == AppMode::Compress {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_enabled(
                                                    !self.is_busy,
                                                    egui::Button::new("×").small(),
                                                )
                                                .clicked()
                                            {
                                                remove_idx = Some(idx);
                                            }
                                        },
                                    );
                                }
                            });
                        }
                    });

                if let Some(idx) = remove_idx {
                    self.inputs.remove(idx);
                    self.pending_selected_paths = None;
                    self.refresh_batch_candidates();
                    if self.inputs.is_empty() {
                        self.output_name.clear();
                        self.mode = AppMode::Compress;
                        self.compress_with_password = false;
                        self.current_archive_encrypted = false;
                        self.active_password = None;
                        if !self.format.can_compress() {
                            self.format = self.config.default_format;
                        }
                    } else {
                        self.suggest_output_name();
                    }
                    self.trigger_size_recalc(ctx);
                }
            });
        }

        // Панель параметров задачи
        card_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());

            let is_single_archive_selection = !self.inputs.is_empty()
                && ((self.inputs.len() == 1
                    && (ArchiveFormat::from_path(&self.inputs[0]).is_some()
                        || parse_volume_path(&self.inputs[0]).is_some()))
                    || all_belong_to_same_split_archive(&self.inputs));
            let is_batch_archive_selection = self.batch_candidates.len() >= 2;
            let is_extractable_selection =
                is_single_archive_selection || is_batch_archive_selection;

            if is_extractable_selection {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Действие:").strong());
                    let old_mode = self.mode;
                    ui.add_enabled_ui(!self.is_busy, |ui| {
                        let extract_lbl = if is_batch_archive_selection {
                            "Распаковать все"
                        } else {
                            "Распаковать"
                        };
                        let verify_lbl = if is_batch_archive_selection {
                            "Проверить все"
                        } else {
                            "Проверить"
                        };
                        ui.selectable_value(&mut self.mode, AppMode::Extract, extract_lbl);
                        if self.config.verify_integrity_enabled {
                            ui.selectable_value(&mut self.mode, AppMode::Verify, verify_lbl);
                        }
                        ui.selectable_value(&mut self.mode, AppMode::Compress, "Переупаковать");
                    });
                    if old_mode != self.mode {
                        self.pending_selected_paths = None;
                        if self.mode == AppMode::Compress {
                            self.active_password = None;
                            self.compress_with_password = false;
                            if !self.format.can_compress() {
                                self.format = self.config.default_format;
                            }
                        }
                        self.suggest_output_name();
                    }

                    if is_single_archive_selection && self.config.archive_preview_enabled {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    !self.is_busy,
                                    egui::Button::new("Содержимое")
                                        .min_size(Vec2::new(104.0_f32, 26.0_f32))
                                        .rounding(Rounding::same(5.0_f32)),
                                )
                                .clicked()
                            {
                                let base_path = parse_volume_path(&self.inputs[0])
                                    .map(|v| v.base_path)
                                    .unwrap_or_else(|| self.inputs[0].clone());
                                let fmt =
                                    ArchiveFormat::from_path(&base_path).unwrap_or(self.format);
                                self.open_archive_preview(
                                    base_path,
                                    self.inputs.clone(),
                                    fmt,
                                    self.current_archive_encrypted,
                                    ctx,
                                );
                            }
                        });
                    }
                });
            }

            if self.mode == AppMode::Compress {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Формат:").strong());
                    let old_fmt = self.format;
                    ui.add_enabled_ui(!self.is_busy, |ui| {
                        for fmt in ArchiveFormat::COMPRESSIBLE {
                            ui.selectable_value(&mut self.format, fmt, fmt.short_label());
                        }
                    });
                    if old_fmt != self.format {
                        if !matches!(self.format, ArchiveFormat::Zip | ArchiveFormat::SevenZ) {
                            self.compress_with_password = false;
                            self.active_password = None;
                        }
                        self.config.default_format = self.format;
                        save_config(&self.config);
                    }
                });

                ui.label(
                    RichText::new(self.format.description())
                        .size(12.0_f32)
                        .color(p.text_muted),
                );

                if !matches!(self.format, ArchiveFormat::TarLz4 | ArchiveFormat::Tar) {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Сжатие:").strong());
                        let old_lvl = self.level;
                        ui.add_enabled_ui(!self.is_busy, |ui| {
                            ui.selectable_value(
                                &mut self.level,
                                CompressionLevel::Fast,
                                CompressionLevel::Fast.label(),
                            );
                            ui.selectable_value(
                                &mut self.level,
                                CompressionLevel::Balanced,
                                CompressionLevel::Balanced.label(),
                            );
                            ui.selectable_value(
                                &mut self.level,
                                CompressionLevel::Maximum,
                                CompressionLevel::Maximum.label(),
                            );
                        });
                        if old_lvl != self.level {
                            self.config.default_level = self.level;
                            save_config(&self.config);
                        }
                    });

                    ui.label(
                        RichText::new(self.level.hint())
                            .size(11.5_f32)
                            .color(p.text_muted),
                    );
                }

                // Split Archive — между «Сжатие» и «Имя архива»
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Split Archive:").strong());
                    ui.add_enabled_ui(!self.is_busy, |ui| {
                        ui.selectable_value(&mut self.split_preset, SplitPreset::None, "Нет");
                        ui.selectable_value(
                            &mut self.split_preset,
                            SplitPreset::Discord19,
                            "19 МБ (Discord)",
                        );
                        ui.selectable_value(&mut self.split_preset, SplitPreset::Mb50, "50 МБ");
                        ui.selectable_value(&mut self.split_preset, SplitPreset::Mb100, "100 МБ");
                        ui.selectable_value(&mut self.split_preset, SplitPreset::Custom, "Свой");

                        if self.split_preset == SplitPreset::Custom {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.custom_split_input)
                                    .hint_text("25")
                                    .desired_width(58.0_f32),
                            );
                            if resp.changed() {
                                if let Some(val) = parse_custom_split_mb(&self.custom_split_input) {
                                    self.config.custom_split_mb = val;
                                    save_config(&self.config);
                                }
                            }
                            ui.label(RichText::new("МБ").color(p.text_muted));
                        }
                    });
                });

                if self.split_preset == SplitPreset::Custom
                    && !self.custom_split_input.trim().is_empty()
                    && parse_custom_split_mb(&self.custom_split_input).is_none()
                {
                    ui.label(
                        RichText::new("Введи целое число МБ больше 0 (без точек, запятых и пробелов).")
                            .size(11.5_f32)
                            .color(p.error),
                    );
                }
            }

            if self.mode == AppMode::Verify {
                ui.label(
                    RichText::new(
                        "Проверка выполняется в памяти без записи файлов на диск — сверяются потоки сжатия, структура и контрольные суммы всех частей.",
                    )
                    .size(12.0_f32)
                    .color(p.text_muted),
                );
                if self.current_archive_encrypted {
                    ui.label(
                        RichText::new(
                            "Есть архивы под паролем — при запуске появится окно ввода пароля.",
                        )
                        .size(11.5_f32)
                        .color(p.accent),
                    );
                }
            } else if self.mode == AppMode::Extract && is_batch_archive_selection {
                let batch_dir_preview = match self.resolve_output_dir(None) {
                    Some(dir) => format!(
                        "Каждый архив ({}) распакуется в отдельную папку внутри: {}",
                        self.batch_candidates.len(),
                        dir.display()
                    ),
                    None => format!(
                        "Каждый архив ({}) распакуется в отдельную папку рядом с исходным файлом.",
                        self.batch_candidates.len()
                    ),
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(batch_dir_preview)
                            .size(12.5_f32)
                            .color(p.text_muted),
                    )
                    .wrap(),
                );
                if self.current_archive_encrypted {
                    ui.label(
                        RichText::new(
                            "В очереди есть архивы под паролем — при необходимости можно ввести пароль или пропустить архив.",
                        )
                        .size(11.5_f32)
                        .color(p.accent),
                    );
                }
                if self.config.delete_source_after_extract {
                    ui.label(
                        RichText::new(
                            "Внимание: успешно распакованные исходные архивы будут удалены (включено в Настройках).",
                        )
                        .size(11.5_f32)
                        .color(p.accent),
                    );
                }
            } else {
                ui.horizontal(|ui| {
                    let name_label = match self.mode {
                        AppMode::Compress => "Имя архива:",
                        AppMode::Extract => "Папка распаковки:",
                        AppMode::Verify => "",
                    };
                    ui.label(RichText::new(name_label).strong());
                    ui.add_enabled(
                        !self.is_busy,
                        egui::TextEdit::singleline(&mut self.output_name)
                            .hint_text("archive")
                            .desired_width(270.0_f32),
                    );
                    if self.mode == AppMode::Compress {
                        let ext_text = if self.split_limit_bytes().is_some() {
                            format!("{}.001", self.format.extension())
                        } else {
                            self.format.extension().to_string()
                        };
                        ui.label(RichText::new(ext_text).strong().color(p.accent));

                        if matches!(self.format, ArchiveFormat::Zip | ArchiveFormat::SevenZ) {
                            ui.add_space(4.0_f32);
                            if ui
                                .add_enabled(
                                    !self.is_busy,
                                    egui::Checkbox::new(
                                        &mut self.compress_with_password,
                                        "С паролем",
                                    ),
                                )
                                .changed()
                                && !self.compress_with_password
                            {
                                self.active_password = None;
                            }
                        }
                    }
                });

                let dest_preview = match self.target_path() {
                    Some(t) => {
                        if self.mode == AppMode::Compress {
                            if let Some(limit_lbl) = self.split_limit_label() {
                                format!(
                                    "Сохранится в: {} (части .001, .002... по {limit_lbl})",
                                    t.display()
                                )
                            } else {
                                format!("Сохранится в: {}", t.display())
                            }
                        } else {
                            format!("Сохранится в: {}", t.display())
                        }
                    }
                    None => match self.resolve_output_dir(None) {
                        Some(dir) => format!("Папка сохранения: {}", dir.display()),
                        None => "Папка сохранения: рядом с исходными файлами".to_string(),
                    },
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(dest_preview)
                            .size(12.0_f32)
                            .color(p.text_muted),
                    )
                    .truncate(),
                );

                if self.mode == AppMode::Compress && self.config.verify_integrity_enabled {
                    ui.label(
                        RichText::new(
                            "После сжатия автоматически запустится проверка целостности архива.",
                        )
                        .size(11.5_f32)
                        .color(p.text_muted),
                    );
                }

                if self.mode == AppMode::Extract && self.current_archive_encrypted {
                    ui.label(
                        RichText::new(
                            "Архив защищён паролем — при запуске появится окно ввода пароля.",
                        )
                        .size(11.5_f32)
                        .color(p.accent),
                    );
                }

                if self.mode == AppMode::Extract && self.config.delete_source_after_extract {
                    ui.label(
                        RichText::new(
                            "Внимание: исходный архив будет удалён после успешной распаковки (включено в Настройках).",
                        )
                        .size(11.5_f32)
                        .color(p.accent),
                    );
                }
            }
        });

        // Кнопки действия
        ui.horizontal(|ui| {
            let split_ok = self.mode != AppMode::Compress
                || self.split_preset != SplitPreset::Custom
                || self.split_limit_bytes().is_some();

            let is_batch_mode = self.batch_candidates.len() >= 2 && self.mode != AppMode::Compress;
            let name_ok = self.mode == AppMode::Verify
                || is_batch_mode
                || !sanitize_name(&self.output_name).is_empty();

            let can_run = !self.is_busy && !self.inputs.is_empty() && name_ok && split_ok;

            if self.is_busy {
                let cancel_btn = egui::Button::new(
                    RichText::new("Отмена")
                        .size(15.0_f32)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(p.error)
                .min_size(Vec2::new(150.0_f32, 40.0_f32))
                .rounding(Rounding::same(6.0_f32));

                if ui.add(cancel_btn).clicked() {
                    if let Some(flag) = &self.cancel_flag {
                        flag.store(true, Ordering::Relaxed);
                        self.status_text = "Отмена операции...".to_string();
                    }
                }
            } else {
                let action_text = match self.mode {
                    AppMode::Compress => "Сжать сейчас".to_string(),
                    AppMode::Extract if is_batch_mode => {
                        format!("Распаковать все ({})", self.batch_candidates.len())
                    }
                    AppMode::Extract => "Распаковать сейчас".to_string(),
                    AppMode::Verify if is_batch_mode => {
                        format!("Проверить все ({})", self.batch_candidates.len())
                    }
                    AppMode::Verify => "Проверить целостность".to_string(),
                };

                let main_btn = egui::Button::new(
                    RichText::new(action_text)
                        .size(15.0_f32)
                        .strong()
                        .color(if can_run { Color32::WHITE } else { p.text_muted }),
                )
                .fill(if can_run { p.accent } else { p.btn_bg })
                .min_size(Vec2::new(205.0_f32, 40.0_f32))
                .rounding(Rounding::same(6.0_f32));

                if ui.add_enabled(can_run, main_btn).clicked() {
                    self.start_task(ctx);
                }
            }

            if let Some(res_path) = &self.last_result_path {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Показать в проводнике").size(13.5_f32))
                            .min_size(Vec2::new(185.0_f32, 40.0_f32))
                            .rounding(Rounding::same(6.0_f32)),
                    )
                    .clicked()
                {
                    open_in_explorer(res_path);
                }
            }
        });

        // Двухстрочный прогресс-бар
        if self.is_busy {
            ui.add_space(4.0_f32);
            draw_slim_progress_bar(ui, self.progress, p);

            ui.add(
                egui::Label::new(
                    RichText::new(&self.status_text)
                        .size(12.5_f32)
                        .color(p.text_primary),
                )
                .truncate(),
            );

            let metrics = if self.total_bytes > 0 {
                let pct = self.progress.unwrap_or(0.0_f32) * 100.0_f32;
                let eta_part = match self.eta_secs {
                    Some(secs) => format!("  •  Осталось {}", format_eta(secs)),
                    None => String::new(),
                };
                format!(
                    "{:.0}%  •  {} / {}  •  {:.1} МиБ/с{}",
                    pct,
                    format_bytes(self.bytes_done),
                    format_bytes(self.total_bytes),
                    self.speed_mbps,
                    eta_part
                )
            } else if self.bytes_done > 0 {
                format!(
                    "{}  •  {:.1} МиБ/с",
                    format_bytes(self.bytes_done),
                    self.speed_mbps
                )
            } else {
                "Вычисление объёма и скорости...".to_string()
            };
            ui.label(RichText::new(metrics).size(12.0_f32).color(p.text_muted));
        } else {
            let status_color = if self.is_error {
                p.error
            } else if self.last_task_succeeded {
                p.success
            } else {
                p.text_muted
            };
            ui.add(
                egui::Label::new(
                    RichText::new(&self.status_text)
                        .size(13.0_f32)
                        .color(status_color),
                )
                .wrap(),
            );
        }
    }

    fn render_archive_confirm_modal(&mut self, ctx: &egui::Context, p: Palette) {
        let Some(pending) = self.pending_archive.as_ref() else {
            return;
        };

        let base_path = pending.base_path.clone();
        let volumes = pending.volumes.clone();
        let archive_fmt = pending.format;
        let encrypted = pending.encrypted;
        let parts_count = volumes.len();
        let file_name = base_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| base_path.display().to_string());
        let extract_preview = self
            .resolve_output_dir(Some(&volumes[0]))
            .map(|d| d.join(strip_archive_ext(&base_path)).display().to_string())
            .unwrap_or_else(|| strip_archive_ext(&base_path));
        let show_verify = self.config.verify_integrity_enabled;
        let show_preview = self.config.archive_preview_enabled;

        let desired_w = if show_preview && show_verify {
            616.0_f32
        } else if show_preview || show_verify {
            540.0_f32
        } else {
            455.0_f32
        };
        let win_w = modal_fixed_width(ctx, desired_w);
        let mut action: Option<u8> = None;

        egui::Window::new("Обнаружен архив")
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .min_width(win_w).max_width(win_w)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(win_w - 16.0_f32);
                ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 9.0_f32);
                let header = if parts_count > 1 {
                    format!(
                        "Найден многотомный архив ({} • частей: {parts_count}):",
                        archive_fmt.short_label()
                    )
                } else {
                    format!("Ты добавил готовый архив ({}):", archive_fmt.short_label())
                };
                ui.label(RichText::new(header).color(p.text_muted));
                ui.add(
                    egui::Label::new(
                        RichText::new(&file_name)
                            .size(15.0_f32)
                            .strong()
                            .color(p.text_primary),
                    )
                    .truncate(),
                )
                .on_hover_text(&file_name);

                if encrypted {
                    ui.label(
                        RichText::new("Архив защищён паролем — при распаковке потребуется пароль")
                            .size(12.5_f32)
                            .strong()
                            .color(p.accent),
                    );
                }

                let extract_line = format!("Распакуется в: {extract_preview}");
                ui.add(
                    egui::Label::new(
                        RichText::new(&extract_line)
                            .size(12.0_f32)
                            .color(p.text_muted),
                    )
                    .truncate(),
                )
                .on_hover_text(&extract_preview);

                ui.add_space(6.0_f32);
                ui.horizontal(|ui| {
                    let extract_btn = egui::Button::new(
                        RichText::new("Распаковать")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(p.accent)
                    .min_size(Vec2::new(110.0_f32, 34.0_f32))
                    .rounding(Rounding::same(6.0_f32));

                    if ui.add(extract_btn).clicked() {
                        action = Some(1);
                    }

                    if show_preview
                        && ui
                            .add(
                                egui::Button::new("Содержимое")
                                    .min_size(Vec2::new(98.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                    {
                        action = Some(5);
                    }

                    if show_verify
                        && ui
                            .add(
                                egui::Button::new("Проверить")
                                    .min_size(Vec2::new(92.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                    {
                        action = Some(4);
                    }

                    if ui
                        .add(
                            egui::Button::new("К упаковке")
                                .min_size(Vec2::new(96.0_f32, 34.0_f32))
                                .rounding(Rounding::same(6.0_f32)),
                        )
                        .clicked()
                    {
                        action = Some(2);
                    }

                    if ui
                        .add(
                            egui::Button::new("Отмена")
                                .min_size(Vec2::new(72.0_f32, 34.0_f32))
                                .rounding(Rounding::same(6.0_f32)),
                        )
                        .clicked()
                    {
                        action = Some(3);
                    }
                });
            });

        match action {
            Some(1) => {
                self.pending_archive = None;
                self.setup_extract_and_start(base_path, volumes, archive_fmt, encrypted, ctx);
            }
            Some(2) => {
                self.pending_archive = None;
                self.append_for_compress(volumes, ctx);
            }
            Some(3) => {
                self.pending_archive = None;
            }
            Some(4) => {
                self.pending_archive = None;
                self.setup_verify_and_start(base_path, volumes, archive_fmt, encrypted, ctx);
            }
            Some(5) => {
                self.pending_archive = None;
                self.inputs = volumes.clone();
                self.mode = AppMode::Extract;
                self.format = archive_fmt;
                self.compress_with_password = false;
                self.current_archive_encrypted = encrypted;
                self.active_password = None;
                self.pending_selected_paths = None;
                self.output_name = strip_archive_ext(&base_path);
                self.trigger_size_recalc(ctx);
                self.open_archive_preview(base_path, volumes, archive_fmt, encrypted, ctx);
            }
            _ => {}
        }
    }

    fn render_batch_confirm_modal(&mut self, ctx: &egui::Context, p: Palette) {
        let Some(items) = self.pending_batch_archives.clone() else {
            return;
        };

        let show_verify = self.config.verify_integrity_enabled;
        let desired_w = if show_verify { 540.0_f32 } else { 460.0_f32 };
        let win_w = modal_fixed_width(ctx, desired_w);
        let count = items.len();
        let encrypted_count = items.iter().filter(|i| i.encrypted).count();
        let dest_preview = self
            .resolve_output_dir(items[0].volumes.first().map(|v| v.as_path()))
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "рядом с исходными файлами".to_string());
        let mut action: Option<u8> = None;

        egui::Window::new(format!("Обнаружено архивов: {count}"))
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .min_width(win_w)
            .max_width(win_w)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(win_w - 16.0_f32);
                ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 9.0_f32);
                ui.label(
                    RichText::new("Выбрано несколько архивов — что с ними сделать?")
                        .color(p.text_muted),
                );

                Frame::default()
                    .fill(p.drop_bg)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .rounding(Rounding::same(6.0_f32))
                    .inner_margin(Margin::symmetric(8.0_f32, 6.0_f32))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(110.0_f32)
                            .show(ui, |ui| {
                                for item in &items {
                                    let parts_tag = if item.volumes.len() > 1 {
                                        format!(" • частей: {}", item.volumes.len())
                                    } else {
                                        String::new()
                                    };
                                    let lock_tag = if item.encrypted {
                                        " • под паролем"
                                    } else {
                                        ""
                                    };
                                    let line = format!(
                                        "{} ({}{parts_tag}{lock_tag})",
                                        item.display_name(),
                                        item.format.short_label()
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(line)
                                                .size(12.5_f32)
                                                .color(p.text_primary),
                                        )
                                        .truncate(),
                                    );
                                }
                            });
                    });

                if encrypted_count > 0 {
                    ui.label(
                        RichText::new(format!(
                            "Защищено паролем: {encrypted_count} — при распаковке можно ввести пароль или пропустить архив."
                        ))
                        .size(12.0_f32)
                        .color(p.accent),
                    );
                }

                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Каждый архив распакуется в отдельную папку внутри: {dest_preview}"
                        ))
                        .size(12.0_f32)
                        .color(p.text_muted),
                    )
                    .wrap(),
                );

                ui.add_space(6.0_f32);
                ui.horizontal(|ui| {
                    let extract_btn = egui::Button::new(
                        RichText::new("Распаковать все")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(p.accent)
                    .min_size(Vec2::new(132.0_f32, 34.0_f32))
                    .rounding(Rounding::same(6.0_f32));
                    if ui.add(extract_btn).clicked() {
                        action = Some(1);
                    }

                    if show_verify
                        && ui
                            .add(
                                egui::Button::new("Проверить все")
                                    .min_size(Vec2::new(112.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                    {
                        action = Some(4);
                    }

                    if ui
                        .add(
                            egui::Button::new("К упаковке")
                                .min_size(Vec2::new(96.0_f32, 34.0_f32))
                                .rounding(Rounding::same(6.0_f32)),
                        )
                        .clicked()
                    {
                        action = Some(2);
                    }

                    if ui
                        .add(
                            egui::Button::new("Отмена")
                                .min_size(Vec2::new(72.0_f32, 34.0_f32))
                                .rounding(Rounding::same(6.0_f32)),
                        )
                        .clicked()
                    {
                        action = Some(3);
                    }
                });
            });

        match action {
            Some(1) => {
                self.pending_batch_archives = None;
                self.setup_batch_and_start(items, AppMode::Extract, ctx);
            }
            Some(2) => {
                self.pending_batch_archives = None;
                let mut flat = Vec::new();
                for item in &items {
                    flat.extend(item.volumes.iter().cloned());
                }
                self.append_for_compress(flat, ctx);
            }
            Some(3) => {
                self.pending_batch_archives = None;
            }
            Some(4) => {
                self.pending_batch_archives = None;
                self.setup_batch_and_start(items, AppMode::Verify, ctx);
            }
            _ => {}
        }
    }

    fn render_update_warning_modal(&mut self, ctx: &egui::Context, p: Palette) {
        let Some(warn) = self.update_warning_modal.clone() else {
            return;
        };

        let win_w = modal_fixed_width(ctx, 500.0_f32);
        let mut close = false;

        egui::Window::new("Предупреждение безопасности (SHA-256)")
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .min_width(win_w)
            .max_width(win_w)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(win_w - 16.0_f32);
                ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 9.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(&warn.message)
                            .size(13.0_f32)
                            .strong()
                            .color(p.error),
                    )
                    .wrap(),
                );
                if ui
                    .link(
                        RichText::new(&warn.release_url)
                            .size(12.5_f32)
                            .color(p.accent),
                    )
                    .clicked()
                {
                    win_native::open_url(&warn.release_url);
                }

                ui.add_space(6.0_f32);
                ui.horizontal(|ui| {
                    let open_btn = egui::Button::new(
                        RichText::new("Открыть GitHub")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(p.accent)
                    .min_size(Vec2::new(140.0_f32, 34.0_f32))
                    .rounding(Rounding::same(6.0_f32));
                    if ui.add(open_btn).clicked() {
                        win_native::open_url(&warn.release_url);
                    }
                    if ui
                        .add(
                            egui::Button::new("Закрыть")
                                .min_size(Vec2::new(96.0_f32, 34.0_f32))
                                .rounding(Rounding::same(6.0_f32)),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                });
            });

        if close {
            self.update_warning_modal = None;
        }
    }

    fn render_password_modal(&mut self, ctx: &egui::Context, p: Palette) {
        if self.password_prompt.is_none() {
            return;
        }

        let win_w = modal_fixed_width(ctx, 460.0_f32);
        let mut submitted: Option<(String, PasswordTarget, Option<PreviewTarget>)> = None;
        let mut skipped = false;
        let mut cancelled = false;

        if let Some(prompt) = self.password_prompt.as_mut() {
            let action_btn_text = match prompt.target {
                PasswordTarget::Verify => "Проверить",
                PasswordTarget::Preview => "Показать",
                PasswordTarget::Extract => "Распаковать",
            };

            egui::Window::new("Архив защищён паролем")
                .collapsible(false)
                .resizable(false)
                .movable(false)
                .min_width(win_w).max_width(win_w)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(win_w - 16.0_f32);
                    ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 9.0_f32);

                    ui.label(
                        RichText::new("Введи пароль для доступа к архиву:")
                            .color(p.text_muted),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&prompt.archive_name)
                                .size(14.5_f32)
                                .strong()
                                .color(p.text_primary),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&prompt.archive_name);

                    let edit_resp = ui.add(
                        egui::TextEdit::singleline(&mut prompt.password)
                            .password(!prompt.show_password)
                            .hint_text("Введи пароль...")
                            .desired_width(ui.available_width()),
                    );

                    if prompt.just_opened {
                        edit_resp.request_focus();
                        prompt.just_opened = false;
                    }

                    if edit_resp.changed() {
                        prompt.error_message = None;
                    }

                    ui.checkbox(&mut prompt.show_password, "Показывать пароль при вводе");

                    if let Some(err) = &prompt.error_message {
                        ui.label(RichText::new(err).size(12.5_f32).strong().color(p.error));
                    }

                    let enter_pressed = edit_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let esc_pressed = ui.input(|i| i.key_pressed(egui::Key::Escape));

                    let can_submit = !prompt.password.is_empty();
                    if enter_pressed && can_submit {
                        submitted = Some((
                            prompt.password.clone(),
                            prompt.target,
                            prompt.preview_target.take(),
                        ));
                    } else if esc_pressed {
                        cancelled = true;
                    }

                    ui.add_space(4.0_f32);
                    ui.horizontal(|ui| {
                        let ok_btn = egui::Button::new(
                            RichText::new(action_btn_text)
                                .strong()
                                .color(if can_submit {
                                    Color32::WHITE
                                } else {
                                    p.text_muted
                                }),
                        )
                        .fill(if can_submit { p.accent } else { p.btn_bg })
                        .min_size(Vec2::new(135.0_f32, 34.0_f32))
                        .rounding(Rounding::same(6.0_f32));

                        if ui.add_enabled(can_submit, ok_btn).clicked() {
                            submitted = Some((
                                prompt.password.clone(),
                                prompt.target,
                                prompt.preview_target.take(),
                            ));
                        }

                        if prompt.can_skip
                            && ui
                                .add(
                                    egui::Button::new("Пропустить")
                                        .min_size(Vec2::new(104.0_f32, 34.0_f32))
                                        .rounding(Rounding::same(6.0_f32)),
                                )
                                .clicked()
                        {
                            skipped = true;
                        }

                        if ui
                            .add(
                                egui::Button::new("Отмена")
                                    .min_size(Vec2::new(96.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                        {
                            cancelled = true;
                        }
                    });
                });
        }

        if let Some((pw, target, preview_target)) = submitted {
            self.password_prompt = None;
            self.active_password = Some(pw);
            match target {
                PasswordTarget::Preview => {
                    if let Some(pt) = preview_target {
                        self.open_archive_preview(
                            pt.base_path,
                            pt.volumes,
                            pt.format,
                            pt.encrypted,
                            ctx,
                        );
                    }
                }
                PasswordTarget::Extract | PasswordTarget::Verify => {
                    if self.active_batch.is_some() {
                        self.start_next_batch_item(ctx);
                    } else {
                        self.start_task(ctx);
                    }
                }
            }
        } else if skipped {
            self.password_prompt = None;
            self.active_password = None;
            if let Some(batch) = self.active_batch.as_mut() {
                if let Some(item) = batch.items.get(batch.current_idx) {
                    batch.skipped.push(item.display_name());
                }
                batch.current_idx += 1;
            }
            self.start_next_batch_item(ctx);
        } else if cancelled {
            self.password_prompt = None;
            self.active_password = None;
            self.pending_selected_paths = None;
            if self.active_batch.is_some() {
                self.finish_batch(ctx, true);
            } else {
                self.is_error = false;
                self.status_text = "Ввод пароля отменён.".to_string();
            }
        }
    }

    fn render_compress_password_modal(&mut self, ctx: &egui::Context, p: Palette) {
        if self.compress_password_prompt.is_none() {
            return;
        }

        let win_w = modal_fixed_width(ctx, 460.0_f32);
        let mut submitted_password: Option<String> = None;
        let mut cancelled = false;

        if let Some(prompt) = self.compress_password_prompt.as_mut() {
            egui::Window::new("Защита архива паролем")
                .collapsible(false)
                .resizable(false)
                .movable(false)
                .min_width(win_w)
                .max_width(win_w)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(win_w - 16.0_f32);
                    ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 9.0_f32);

                    ui.label(
                        RichText::new(
                            "Задай пароль для шифрования создаваемого архива (AES-256):",
                        )
                        .color(p.text_muted),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&prompt.archive_name)
                                .size(14.5_f32)
                                .strong()
                                .color(p.text_primary),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&prompt.archive_name);

                    ui.label(RichText::new("Пароль:").size(12.5_f32).color(p.text_muted));
                    let pw_resp = ui.add(
                        egui::TextEdit::singleline(&mut prompt.password)
                            .password(!prompt.show_password)
                            .hint_text("Введи пароль...")
                            .desired_width(ui.available_width()),
                    );

                    if prompt.just_opened {
                        pw_resp.request_focus();
                        prompt.just_opened = false;
                    }

                    ui.label(
                        RichText::new("Повтори пароль:")
                            .size(12.5_f32)
                            .color(p.text_muted),
                    );
                    let confirm_resp = ui.add(
                        egui::TextEdit::singleline(&mut prompt.confirm_password)
                            .password(!prompt.show_password)
                            .hint_text("Повтори пароль...")
                            .desired_width(ui.available_width()),
                    );

                    if pw_resp.changed() || confirm_resp.changed() {
                        prompt.error_message = None;
                    }

                    ui.checkbox(&mut prompt.show_password, "Показывать пароль при вводе");

                    let live_mismatch = !prompt.confirm_password.is_empty()
                        && prompt.password != prompt.confirm_password;
                    if let Some(err) = &prompt.error_message {
                        ui.label(RichText::new(err).size(12.5_f32).strong().color(p.error));
                    } else if live_mismatch {
                        ui.label(
                            RichText::new("Пароли не совпадают.")
                                .size(12.5_f32)
                                .strong()
                                .color(p.error),
                        );
                    }

                    let enter_pressed = (pw_resp.lost_focus() || confirm_resp.lost_focus())
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let esc_pressed = ui.input(|i| i.key_pressed(egui::Key::Escape));

                    let mut try_submit = false;
                    if esc_pressed {
                        cancelled = true;
                    } else if enter_pressed {
                        if pw_resp.lost_focus()
                            && !prompt.password.is_empty()
                            && prompt.confirm_password.is_empty()
                        {
                            confirm_resp.request_focus();
                        } else {
                            try_submit = true;
                        }
                    }

                    ui.add_space(4.0_f32);
                    ui.horizontal(|ui| {
                        let can_submit = !prompt.password.is_empty()
                            && prompt.password == prompt.confirm_password;
                        let ok_btn = egui::Button::new(
                            RichText::new("Сжать с паролем")
                                .strong()
                                .color(if can_submit {
                                    Color32::WHITE
                                } else {
                                    p.text_muted
                                }),
                        )
                        .fill(if can_submit { p.accent } else { p.btn_bg })
                        .min_size(Vec2::new(150.0_f32, 34.0_f32))
                        .rounding(Rounding::same(6.0_f32));

                        if ui.add(ok_btn).clicked() {
                            try_submit = true;
                        }

                        if ui
                            .add(
                                egui::Button::new("Отмена")
                                    .min_size(Vec2::new(96.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                        {
                            cancelled = true;
                        }
                    });

                    if try_submit && !cancelled {
                        if prompt.password.is_empty() {
                            prompt.error_message =
                                Some("Пароль не может быть пустым.".to_string());
                        } else if prompt.password != prompt.confirm_password {
                            prompt.error_message =
                                Some("Пароли не совпадают — проверь ввод.".to_string());
                        } else {
                            submitted_password = Some(prompt.password.clone());
                        }
                    }
                });
        }

        if let Some(pw) = submitted_password {
            self.compress_password_prompt = None;
            self.active_password = Some(pw);
            self.start_task(ctx);
        } else if cancelled {
            self.compress_password_prompt = None;
            self.active_password = None;
            self.is_error = false;
            self.status_text = "Ввод пароля отменён.".to_string();
        }
    }

    fn render_delete_confirm_modal(&mut self, ctx: &egui::Context, p: Palette) {
        if !self.confirm_delete_source_modal {
            return;
        }

        let win_w = modal_fixed_width(ctx, 460.0_f32);
        let mut decision: Option<bool> = None;

        egui::Window::new("Подтверждение автоудаления")
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .min_width(win_w).max_width(win_w)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(win_w - 16.0_f32);
                ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 10.0_f32);
                ui.label(
                    RichText::new("Вы действительно хотите включить автоудаление исходного архива?")
                        .size(14.5_f32)
                        .strong()
                        .color(p.error),
                );
                ui.label(
                    RichText::new(
                        "После каждой успешной распаковки исходный архив (а для многотомного — сразу все части .001, .002...) будет безвозвратно удалён с диска, минуя Корзину.",
                    )
                    .size(12.5_f32)
                    .color(p.text_primary),
                );
                ui.label(
                    RichText::new(
                        "Это несёт риск случайно потерять нужный файл. Если распаковка прервётся ошибкой или отменой, исходный архив останется нетронутым.",
                    )
                    .size(12.0_f32)
                    .color(p.text_muted),
                );

                ui.add_space(6.0_f32);
                ui.horizontal(|ui| {
                    let confirm_btn = egui::Button::new(
                        RichText::new("Да, включить автоудаление")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(p.error)
                    .min_size(Vec2::new(195.0_f32, 34.0_f32))
                    .rounding(Rounding::same(6.0_f32));

                    if ui.add(confirm_btn).clicked() {
                        decision = Some(true);
                    }

                    if ui
                        .add(
                            egui::Button::new("Отмена")
                                .min_size(Vec2::new(96.0_f32, 34.0_f32))
                                .rounding(Rounding::same(6.0_f32)),
                        )
                        .clicked()
                    {
                        decision = Some(false);
                    }
                });
            });

        if let Some(accepted) = decision {
            self.confirm_delete_source_modal = false;
            if accepted {
                self.config.delete_source_after_extract = true;
                save_config(&self.config);
            }
        }
    }

    fn render_verify_result_modal(&mut self, ctx: &egui::Context, p: Palette) {
        let Some(report) = self.verify_result_modal.clone() else {
            return;
        };

        let win_w = modal_fixed_width(ctx, 460.0_f32);
        let mut close = false;
        let show_explorer_path = self.last_result_path.clone();

        egui::Window::new(&report.title)
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .min_width(win_w).max_width(win_w)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(win_w - 16.0_f32);
                ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 9.0_f32);
                ui.label(
                    RichText::new(&report.headline)
                        .size(14.5_f32)
                        .strong()
                        .color(p.success),
                );

                let parts_note = if report.parts_count > 1 {
                    format!("  •  частей: {}", report.parts_count)
                } else {
                    String::new()
                };
                let archive_line = format!(
                    "Архив: {} ({}{})",
                    report.archive_name, report.format_label, parts_note
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&archive_line)
                            .size(12.5_f32)
                            .color(p.text_primary),
                    )
                    .truncate(),
                )
                .on_hover_text(&report.archive_name);

                ui.label(
                    RichText::new(format!(
                        "Проверено объектов: {}  •  Объём: {}  •  Время: {:.2} с",
                        report.entries_count,
                        format_bytes(report.checked_bytes),
                        report.elapsed_secs
                    ))
                    .size(12.0_f32)
                    .color(p.text_muted),
                );

                ui.add_space(6.0_f32);
                ui.horizontal(|ui| {
                    let ok_btn = egui::Button::new(
                        RichText::new("Отлично")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(p.accent)
                    .min_size(Vec2::new(115.0_f32, 34.0_f32))
                    .rounding(Rounding::same(6.0_f32));

                    if ui.add(ok_btn).clicked() {
                        close = true;
                    }

                    if let Some(res_path) = &show_explorer_path {
                        if ui
                            .add(
                                egui::Button::new("Показать в проводнике")
                                    .min_size(Vec2::new(175.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                        {
                            open_in_explorer(res_path);
                            close = true;
                        }
                    }
                });
            });

        if close {
            self.verify_result_modal = None;
        }
    }

    fn render_archive_preview_modal(&mut self, ctx: &egui::Context, p: Palette) {
        if self.preview_modal.is_none() {
            return;
        }

        let win_w = modal_fixed_width(ctx, 640.0_f32);
        let mut close_modal = false;
        let mut extract_action: Option<(PathBuf, Vec<PathBuf>, ArchiveFormat, bool, Option<HashSet<String>>)> =
            None;

        if let Some(state) = self.preview_modal.as_mut() {
            let esc_pressed = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            if esc_pressed {
                close_modal = true;
            }

            let parts_note = if state.volumes.len() > 1 {
                format!("  •  частей: {}", state.volumes.len())
            } else {
                String::new()
            };

            egui::Window::new(format!("Содержимое: {}", state.archive_name))
                .collapsible(false)
                .resizable(false)
                .movable(false)
                .min_width(win_w).max_width(win_w)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(win_w - 16.0_f32);
                    ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 8.0_f32);

                    let meta_line = format!(
                        "{}{parts_note}{}",
                        state.format.short_label(),
                        if state.encrypted { "  •  под паролем" } else { "" }
                    );
                    ui.label(RichText::new(meta_line).size(12.5_f32).color(p.text_muted));

                    if state.loading {
                        ui.add_space(12.0_f32);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Чтение списка файлов из архива...");
                        });
                        ui.add_space(12.0_f32);
                    } else if let Some(err) = &state.error {
                        ui.label(
                            RichText::new(format!("Не удалось прочитать содержимое: {err}"))
                                .size(13.0_f32)
                                .color(p.error),
                        );
                    } else {
                        ui.label(
                            RichText::new(format!(
                                "Файлов: {}  •  Папок: {}  •  Общий объём: {}",
                                state.total_files,
                                state.total_dirs,
                                format_bytes(state.total_unpacked)
                            ))
                            .size(12.5_f32)
                            .color(p.text_primary),
                        );

                        if self.config.strip_duplicate_root_folder {
                            if let Some(root) = &state.detected_single_root {
                                ui.label(
                                    RichText::new(format!(
                                        "Общая корневая папка «{root}» будет убрана при распаковке."
                                    ))
                                    .size(12.0_f32)
                                    .color(p.accent),
                                );
                            }
                        }

                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut state.search_query)
                                    .hint_text("Поиск по имени или пути...")
                                    .desired_width(240.0_f32),
                            );
                            if !state.search_query.is_empty() && ui.button("×").clicked() {
                                state.search_query.clear();
                            }

                            let has_filter = !state.search_query.trim().is_empty();
                            let clear_label = if has_filter {
                                "Снять видимые"
                            } else {
                                "Снять всё"
                            };
                            let select_label = if has_filter {
                                "Выбрать видимые"
                            } else {
                                "Выбрать всё"
                            };

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button(clear_label).clicked() {
                                    let q_lower = state.search_query.trim().to_lowercase();
                                    for row in &mut state.entries {
                                        if q_lower.is_empty()
                                            || row.info.path.to_lowercase().contains(&q_lower)
                                        {
                                            row.selected = false;
                                        }
                                    }
                                    state.selection_tree.recompute_all(&mut state.entries);
                                }
                                if ui.button(select_label).clicked() {
                                    let q_lower = state.search_query.trim().to_lowercase();
                                    for row in &mut state.entries {
                                        if q_lower.is_empty()
                                            || row.info.path.to_lowercase().contains(&q_lower)
                                        {
                                            row.selected = true;
                                        }
                                    }
                                    state.selection_tree.recompute_all(&mut state.entries);
                                }
                            });
                        });

                        let q_lower = state.search_query.trim().to_lowercase();
                        let has_filter = !q_lower.is_empty();
                        let mut filtered_indices = Vec::new();
                        let mut hidden_selected_rows = 0usize;
                        for (i, row) in state.entries.iter().enumerate() {
                            let visible = !has_filter
                                || row.info.path.to_lowercase().contains(&q_lower);
                            if visible {
                                filtered_indices.push(i);
                            } else if row.selected {
                                hidden_selected_rows += 1;
                            }
                        }

                        if has_filter {
                            let filter_info = format!(
                                "Видимых: {}  •  Выбрано вне фильтра: {}",
                                filtered_indices.len(),
                                hidden_selected_rows
                            );
                            ui.label(
                                RichText::new(filter_info).size(11.5_f32).color(
                                    if hidden_selected_rows > 0 {
                                        p.accent
                                    } else {
                                        p.text_muted
                                    },
                                ),
                            );
                        }

                        let mut toggled: Option<(usize, bool)> = None;
                        let row_h = 22.0_f32;
                        let total_w = ui.available_width();

                        Frame::default()
                            .fill(p.drop_bg)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .rounding(Rounding::same(6.0_f32))
                            .inner_margin(Margin::symmetric(8.0_f32, 6.0_f32))
                            .show(ui, |ui| {
                                ui.set_width(total_w - 16.0_f32);
                                if filtered_indices.is_empty() {
                                    ui.add_space(8.0_f32);
                                    ui.label(
                                        RichText::new("Нет записей по текущему фильтру.")
                                            .size(12.5_f32)
                                            .color(p.text_muted),
                                    );
                                    ui.add_space(8.0_f32);
                                } else {
                                    egui::ScrollArea::vertical()
                                        .max_height(260.0_f32)
                                        .auto_shrink([false, false])
                                        .show_rows(ui, row_h, filtered_indices.len(), |ui, range| {
                                            for row_pos in range {
                                                let entry_idx = filtered_indices[row_pos];
                                                let row = &mut state.entries[entry_idx];
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(ui.available_width(), row_h),
                                                    egui::Layout::left_to_right(egui::Align::Center),
                                                    |ui| {
                                                        if ui.checkbox(&mut row.selected, "").changed() {
                                                            toggled = Some((entry_idx, row.selected));
                                                        }
                                                        let kind_lbl = if row.info.is_dir {
                                                            "[Папка]"
                                                        } else {
                                                            "[Файл]"
                                                        };
                                                        let kind_col = if row.info.is_dir {
                                                            p.accent
                                                        } else {
                                                            p.text_muted
                                                        };
                                                        ui.label(
                                                            RichText::new(kind_lbl)
                                                                .size(11.5_f32)
                                                                .color(kind_col),
                                                        );

                                                        let size_str = if row.info.is_dir {
                                                            "—".to_string()
                                                        } else if row.info.encrypted {
                                                            format!("{} *", format_bytes(row.info.unpacked_size))
                                                        } else {
                                                            format_bytes(row.info.unpacked_size)
                                                        };
                                                        let size_w = 88.0_f32;
                                                        let path_w = (ui.available_width() - size_w - 8.0_f32).max(90.0_f32);
                                                        let hover_info = match row.info.compressed_size {
                                                            Some(csz) if !row.info.is_dir => format!(
                                                                "{}\nРазмер: {} (в архиве: {})",
                                                                row.info.path,
                                                                format_bytes(row.info.unpacked_size),
                                                                format_bytes(csz),
                                                            ),
                                                            _ => row.info.path.clone(),
                                                        };
                                                        ui.add_sized(
                                                            Vec2::new(path_w, row_h),
                                                            egui::Label::new(
                                                                RichText::new(&row.info.path)
                                                                    .size(12.5_f32)
                                                                    .color(p.text_primary),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(hover_info);

                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(egui::Align::Center),
                                                            |ui| {
                                                                ui.label(
                                                                    RichText::new(size_str)
                                                                        .size(11.5_f32)
                                                                        .color(p.text_muted),
                                                                );
                                                            },
                                                        );
                                                    },
                                                );
                                            }
                                        });
                                }
                            });

                        if let Some((changed_idx, new_val)) = toggled {
                            state
                                .selection_tree
                                .apply_toggle(&mut state.entries, changed_idx, new_val);
                        }
                    }

                    let selected_rows = state.entries.iter().filter(|r| r.selected).count();
                    let selected_files = state
                        .entries
                        .iter()
                        .filter(|r| r.selected && !r.info.is_dir)
                        .count();
                    let selected_bytes: u64 = state
                        .entries
                        .iter()
                        .filter(|r| r.selected && !r.info.is_dir)
                        .map(|r| r.info.unpacked_size)
                        .sum();

                    ui.add_space(4.0_f32);
                    ui.horizontal(|ui| {
                        let all_selected =
                            !state.entries.is_empty() && selected_rows == state.entries.len();
                        let can_extract = !state.loading
                            && state.error.is_none()
                            && selected_rows > 0;
                        let btn_text = if state.loading {
                            "Загрузка...".to_string()
                        } else if all_selected {
                            "Распаковать всё".to_string()
                        } else if selected_files > 0 {
                            format!(
                                "Распаковать выбранное ({selected_files} • {})",
                                format_bytes(selected_bytes)
                            )
                        } else {
                            format!("Распаковать выбранное ({selected_rows})")
                        };

                        let extract_btn = egui::Button::new(
                            RichText::new(btn_text)
                                .strong()
                                .color(if can_extract { Color32::WHITE } else { p.text_muted }),
                        )
                        .fill(if can_extract { p.accent } else { p.btn_bg })
                        .min_size(Vec2::new(190.0_f32, 34.0_f32))
                        .rounding(Rounding::same(6.0_f32));

                        if ui.add_enabled(can_extract, extract_btn).clicked() {
                            let selection = if all_selected {
                                None
                            } else {
                                Some(
                                    state
                                        .entries
                                        .iter()
                                        .filter(|r| r.selected)
                                        .map(|r| r.info.path.clone())
                                        .collect(),
                                )
                            };
                            extract_action = Some((
                                state.base_path.clone(),
                                state.volumes.clone(),
                                state.format,
                                state.encrypted,
                                selection,
                            ));
                        }

                        if ui
                            .add(
                                egui::Button::new("Закрыть")
                                    .min_size(Vec2::new(96.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                        {
                            close_modal = true;
                        }
                    });
                });
        }

        if let Some((base_path, volumes, fmt, encrypted, sel)) = extract_action {
            self.preview_modal = None;
            self.pending_selected_paths = sel;
            self.start_extract_task(base_path, volumes, fmt, encrypted, ctx);
        } else if close_modal {
            if let Some(state) = self.preview_modal.take() {
                state.cancel_flag.store(true, Ordering::Relaxed);
            }
        }
    }

    fn render_first_run_anim(&mut self, ctx: &egui::Context, p: Palette) {
        let Some(mut anim) = self.first_run_anim.take() else {
            return;
        };

        if !anim.saved_hint && anim.started_at.elapsed().as_secs_f32() >= 0.6_f32 {
            self.config.first_run_hint_shown = true;
            save_config(&self.config);
            anim.saved_hint = true;
        }

        let screen = ctx.screen_rect();
        let target_rect = self.settings_btn_rect.unwrap_or_else(|| {
            Rect::from_min_size(
                Pos2::new(screen.right() - 112.0_f32, screen.top() + 16.0_f32),
                Vec2::new(96.0_f32, 30.0_f32),
            )
        });
        let card_w = (screen.width() - 56.0_f32).clamp(320.0_f32, 460.0_f32);
        let fallback_card =
            Rect::from_center_size(screen.center(), Vec2::new(card_w, 198.0_f32));

        const FADE_IN_SECS: f32 = 0.45_f32;
        const AUTO_HOLD_UNTIL: f32 = 4.4_f32;
        const COLLAPSE_SECS: f32 = 0.55_f32;

        if anim.collapsing_from.is_none()
            && !anim.hovered
            && anim.started_at.elapsed().as_secs_f32() >= AUTO_HOLD_UNTIL
        {
            let start_rect = anim.last_card_rect.unwrap_or(fallback_card);
            anim.collapsing_from = Some((Instant::now(), start_rect));
        }

        if let Some((collapse_start, start_rect)) = anim.collapsing_from {
            let p_raw = (collapse_start.elapsed().as_secs_f32() / COLLAPSE_SECS).clamp(0.0_f32, 1.0_f32);
            if p_raw >= 1.0_f32 {
                if !self.config.first_run_hint_shown {
                    self.config.first_run_hint_shown = true;
                    save_config(&self.config);
                }
                self.settings_pulse_until = Some(Instant::now());
                return;
            }

            let ease = ease_in_out_cubic(p_raw);
            let card_alpha = if p_raw < 0.72_f32 {
                1.0_f32
            } else {
                ((1.0_f32 - p_raw) / 0.28_f32).clamp(0.0_f32, 1.0_f32)
            };
            let dim_alpha = 1.0_f32 - ease;

            let max_dim = match self.config.theme {
                ThemeMode::Dark => 105.0_f32,
                ThemeMode::Light => 65.0_f32,
            };
            let bg_painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::new("intro_collapse_dim"),
            ));
            bg_painter.rect_filled(
                screen,
                Rounding::ZERO,
                Color32::from_rgba_unmultiplied(0, 0, 0, (max_dim * dim_alpha).round() as u8),
            );

            let cur_center = start_rect.center().lerp(target_rect.center(), ease);
            let cur_size = Vec2::new(
                egui::lerp(start_rect.width()..=target_rect.width(), ease),
                egui::lerp(start_rect.height()..=target_rect.height(), ease),
            );
            let cur_rect = Rect::from_center_size(cur_center, cur_size);
            let cur_round = Rounding::same(egui::lerp(10.0_f32..=6.0_f32, ease));

            let fg = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("intro_collapse_card"),
            ));
            fg.rect_filled(cur_rect, cur_round, color_with_alpha(p.card_bg, 0.96_f32 * card_alpha));
            fg.rect_stroke(
                cur_rect,
                cur_round,
                Stroke::new(1.5_f32, color_with_alpha(p.accent, 0.9_f32 * card_alpha)),
            );

            let halo_alpha = (0.35_f32 + 0.65_f32 * ease).clamp(0.0_f32, 1.0_f32);
            fg.rect_stroke(
                target_rect.expand(3.0_f32),
                Rounding::same(8.0_f32),
                Stroke::new(2.0_f32, color_with_alpha(p.accent, halo_alpha)),
            );

            self.first_run_anim = Some(anim);
            ctx.request_repaint();
            return;
        }

        let elapsed = anim.started_at.elapsed().as_secs_f32();
        let enter = ease_out_cubic((elapsed / FADE_IN_SECS).clamp(0.0_f32, 1.0_f32));
        let max_dim = match self.config.theme {
            ThemeMode::Dark => 110.0_f32,
            ThemeMode::Light => 68.0_f32,
        };

        let mut click_outside = false;
        egui::Area::new(egui::Id::new("intro_backdrop_area"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let resp = ui.allocate_rect(screen, egui::Sense::click());
                ui.painter().rect_filled(
                    screen,
                    Rounding::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, (max_dim * enter).round() as u8),
                );
                if resp.clicked() {
                    click_outside = true;
                }
            });

        let pulse = 0.5_f32 + 0.5_f32 * (elapsed * 4.5_f32).sin();
        let fg_spotlight = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("intro_target_spotlight"),
        ));
        fg_spotlight.rect_filled(
            target_rect.expand(2.0_f32),
            Rounding::same(7.0_f32),
            color_with_alpha(p.accent, (0.14_f32 + 0.14_f32 * pulse) * enter),
        );
        fg_spotlight.rect_stroke(
            target_rect.expand(2.0_f32 + 3.0_f32 * pulse),
            Rounding::same(8.0_f32),
            Stroke::new(
                2.0_f32,
                color_with_alpha(p.accent, (0.55_f32 + 0.45_f32 * pulse) * enter),
            ),
        );

        let mut open_settings_now = false;
        let mut collapse_now = click_outside
            || ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::Enter));

        let y_offset = (1.0_f32 - enter) * 18.0_f32;
        let area_resp = egui::Area::new(egui::Id::new("first_run_intro_card"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::new(0.0_f32, y_offset))
            .show(ctx, |ui| {
                Frame::default()
                    .fill(color_with_alpha(p.card_bg, enter))
                    .stroke(Stroke::new(1.5_f32, color_with_alpha(p.accent, 0.85_f32 * enter)))
                    .rounding(Rounding::same(10.0_f32))
                    .inner_margin(Margin::same(18.0_f32))
                    .show(ui, |ui| {
                        ui.set_width(card_w - 36.0_f32);
                        ui.spacing_mut().item_spacing = Vec2::new(8.0_f32, 10.0_f32);

                        ui.label(
                            RichText::new(format!("RUSTARCH v{CURRENT_VERSION}"))
                                .size(11.0_f32)
                                .strong()
                                .color(color_with_alpha(p.accent, enter)),
                        );
                        ui.label(
                            RichText::new("Здравствуйте!")
                                .size(21.0_f32)
                                .strong()
                                .color(color_with_alpha(p.text_primary, enter)),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Рекомендуем заглянуть в Настройки — там можно включить контекстное меню ПКМ, ассоциации файлов, просмотр содержимого архивов и удаление дубликата корневой папки.",
                                )
                                .size(13.0_f32)
                                .color(color_with_alpha(p.text_primary, 0.92_f32 * enter)),
                            )
                            .wrap(),
                        );

                        let hold_frac = if elapsed <= FADE_IN_SECS {
                            1.0_f32
                        } else {
                            (1.0_f32
                                - (elapsed - FADE_IN_SECS) / (AUTO_HOLD_UNTIL - FADE_IN_SECS))
                                .clamp(0.0_f32, 1.0_f32)
                        };
                        let (bar_rect, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 4.0_f32),
                            egui::Sense::hover(),
                        );
                        ui.painter().rect_filled(
                            bar_rect,
                            Rounding::same(2.0_f32),
                            color_with_alpha(p.bar_track, enter),
                        );
                        let fill_w = (bar_rect.width() * hold_frac).max(0.0_f32);
                        if fill_w > 1.0_f32 {
                            ui.painter().rect_filled(
                                Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, 4.0_f32)),
                                Rounding::same(2.0_f32),
                                color_with_alpha(p.accent, 0.9_f32 * enter),
                            );
                        }

                        ui.add_space(2.0_f32);
                        ui.horizontal(|ui| {
                            let settings_btn = egui::Button::new(
                                RichText::new("Открыть настройки")
                                    .strong()
                                    .color(color_with_alpha(Color32::WHITE, enter)),
                            )
                            .fill(color_with_alpha(p.accent, enter))
                            .min_size(Vec2::new(165.0_f32, 34.0_f32))
                            .rounding(Rounding::same(6.0_f32));

                            if ui.add(settings_btn).clicked() {
                                open_settings_now = true;
                            }

                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Понятно")
                                            .color(color_with_alpha(p.text_primary, enter)),
                                    )
                                    .min_size(Vec2::new(100.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                                )
                                .clicked()
                            {
                                collapse_now = true;
                            }
                        });
                    });
            });

        let card_rect = area_resp.response.rect;
        anim.last_card_rect = Some(card_rect);
        anim.hovered = area_resp.response.hovered();

        let cue_start = Pos2::new(card_rect.right() - 18.0_f32, card_rect.top() + 8.0_f32);
        let cue_end = Pos2::new(target_rect.left() - 6.0_f32, target_rect.center().y);
        if (cue_end - cue_start).length() > 24.0_f32 {
            draw_dashed_line(
                &fg_spotlight,
                cue_start,
                cue_end,
                Stroke::new(
                    1.5_f32,
                    color_with_alpha(p.accent, (0.45_f32 + 0.35_f32 * pulse) * enter),
                ),
                6.0_f32,
                5.0_f32,
            );
        }

        if open_settings_now {
            if !self.config.first_run_hint_shown {
                self.config.first_run_hint_shown = true;
                save_config(&self.config);
            }
            self.refresh_shell_status();
            self.view = ActiveView::Settings;
            self.settings_pulse_until = Some(Instant::now());
            return;
        }

        if collapse_now {
            anim.collapsing_from = Some((Instant::now(), card_rect));
        }

        self.first_run_anim = Some(anim);
        ctx.request_repaint();
    }
}

impl eframe::App for ArchiverApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker(ctx);
        self.poll_updates();
        self.poll_size_calc();
        self.poll_archive_preview();

        let p = Palette::for_theme(self.config.theme);
        let modal_open = self.pending_archive.is_some()
            || self.pending_batch_archives.is_some()
            || self.password_prompt.is_some()
            || self.compress_password_prompt.is_some()
            || self.preview_modal.is_some()
            || self.confirm_delete_source_modal
            || self.verify_result_modal.is_some()
            || self.update_warning_modal.is_some();

        let dropped_paths: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped_paths.is_empty() && !modal_open {
            if self.first_run_anim.take().is_some() && !self.config.first_run_hint_shown {
                self.config.first_run_hint_shown = true;
                save_config(&self.config);
            }
            self.view = ActiveView::Main;
            self.add_paths(dropped_paths, true, ctx);
        }

        if modal_open && self.first_run_anim.is_some() {
            self.first_run_anim = None;
            if !self.config.first_run_hint_shown {
                self.config.first_run_hint_shown = true;
                save_config(&self.config);
            }
        }

        let intro_blocking = self
            .first_run_anim
            .as_ref()
            .is_some_and(|a| a.collapsing_from.is_none());
        let is_hovering =
            !modal_open && !intro_blocking && ctx.input(|i| !i.raw.hovered_files.is_empty());

        egui::CentralPanel::default()
            .frame(Frame::default().fill(p.bg).inner_margin(Margin::same(16.0_f32)))
            .show(ctx, |ui| {
                ui.add_enabled_ui(!modal_open && !intro_blocking, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(10.0_f32, 9.0_f32);
                    self.render_top_bar(ui, ctx, p);
                    ui.add_space(2.0_f32);

                    match self.view {
                        ActiveView::Main => self.render_main_view(ui, ctx, p, is_hovering),
                        ActiveView::Settings => self.render_settings_view(ui, ctx, p),
                    }
                });
            });

        self.render_archive_confirm_modal(ctx, p);
        self.render_batch_confirm_modal(ctx, p);
        self.render_password_modal(ctx, p);
        self.render_compress_password_modal(ctx, p);
        self.render_archive_preview_modal(ctx, p);
        self.render_delete_confirm_modal(ctx, p);
        self.render_verify_result_modal(ctx, p);
        self.render_update_warning_modal(ctx, p);
        self.render_first_run_anim(ctx, p);
    }
}

fn parse_custom_split_mb(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok().filter(|&mb| mb > 0)
}

#[derive(Default)]
struct PreviewSelectionTree {
    parent_dir: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
    selected_children: Vec<usize>,
    node_counted: Vec<bool>,
    dir_order_bottom_up: Vec<usize>,
}

impl PreviewSelectionTree {
    fn build(entries: &[PreviewEntryRow]) -> Self {
        let len = entries.len();
        let mut dir_index_map: HashMap<&str, usize> = HashMap::new();
        let mut dir_order_bottom_up = Vec::new();
        for (idx, row) in entries.iter().enumerate() {
            if row.info.is_dir {
                dir_index_map
                    .entry(row.info.path.as_str())
                    .or_insert(idx);
                dir_order_bottom_up.push(idx);
            }
        }
        dir_order_bottom_up
            .sort_by(|&a, &b| entries[b].info.path.len().cmp(&entries[a].info.path.len()));

        let mut parent_dir = vec![None; len];
        let mut children = vec![Vec::new(); len];
        let mut selected_children = vec![0usize; len];
        let mut node_counted = Vec::with_capacity(len);

        for (idx, row) in entries.iter().enumerate() {
            node_counted.push(row.selected);
            let mut cursor = row.info.path.as_str();
            while let Some((parent_path, _)) = cursor.rsplit_once('/') {
                if let Some(&p_idx) = dir_index_map.get(parent_path) {
                    if p_idx != idx {
                        parent_dir[idx] = Some(p_idx);
                        children[p_idx].push(idx);
                        if row.selected {
                            selected_children[p_idx] += 1;
                        }
                        break;
                    }
                }
                cursor = parent_path;
            }
        }

        Self {
            parent_dir,
            children,
            selected_children,
            node_counted,
            dir_order_bottom_up,
        }
    }

    fn apply_toggle(&mut self, entries: &mut [PreviewEntryRow], root_idx: usize, new_val: bool) {
        if root_idx >= entries.len() {
            return;
        }
        if entries[root_idx].info.is_dir {
            let mut stack = vec![root_idx];
            while let Some(cur) = stack.pop() {
                entries[cur].selected = new_val;
                if entries[cur].info.is_dir {
                    self.selected_children[cur] = if new_val {
                        self.children[cur].len()
                    } else {
                        0
                    };
                    for &child in &self.children[cur] {
                        self.node_counted[child] = new_val;
                        stack.push(child);
                    }
                }
            }
        } else {
            entries[root_idx].selected = new_val;
        }
        self.propagate_up(entries, root_idx, new_val);
    }

    fn propagate_up(&mut self, entries: &mut [PreviewEntryRow], mut cur: usize, mut new_val: bool) {
        while self.node_counted[cur] != new_val {
            self.node_counted[cur] = new_val;
            let Some(parent) = self.parent_dir[cur] else {
                break;
            };
            if new_val {
                self.selected_children[parent] =
                    self.selected_children[parent].saturating_add(1);
            } else {
                self.selected_children[parent] =
                    self.selected_children[parent].saturating_sub(1);
            }
            let parent_new_val = self.selected_children[parent] == self.children[parent].len();
            entries[parent].selected = parent_new_val;
            cur = parent;
            new_val = parent_new_val;
        }
    }

    fn recompute_all(&mut self, entries: &mut [PreviewEntryRow]) {
        for &dir_idx in &self.dir_order_bottom_up {
            let mut count = 0usize;
            for &child in &self.children[dir_idx] {
                if entries[child].selected {
                    count += 1;
                }
            }
            self.selected_children[dir_idx] = count;
            if !self.children[dir_idx].is_empty() {
                entries[dir_idx].selected = count == self.children[dir_idx].len();
            }
        }
        for (idx, row) in entries.iter().enumerate() {
            self.node_counted[idx] = row.selected;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, is_dir: bool) -> PreviewEntryRow {
        PreviewEntryRow {
            info: ArchiveEntryInfo {
                path: path.to_string(),
                is_dir,
                unpacked_size: 10,
                compressed_size: None,
                encrypted: false,
            },
            selected: true,
        }
    }

    #[test]
    fn parse_custom_split_mb_rejects_fractions_and_invalid_input() {
        assert_eq!(parse_custom_split_mb("19"), Some(19));
        assert_eq!(parse_custom_split_mb("  250 "), Some(250));
        assert_eq!(parse_custom_split_mb("0"), None);
        assert_eq!(parse_custom_split_mb(""), None);
        assert_eq!(parse_custom_split_mb("1.5"), None);
        assert_eq!(parse_custom_split_mb("1,5"), None);
        assert_eq!(parse_custom_split_mb("10 МБ"), None);
        assert_eq!(parse_custom_split_mb("-5"), None);
    }

    #[test]
    fn preview_selection_tree_handles_nested_and_missing_intermediate_dirs() {
        let mut entries = vec![
            row("root", true),
            row("root/sub", true),
            row("root/sub/a.txt", false),
            row("root/sub/b.jpg", false),
            row("root/missing/deep.txt", false),
            row("root/empty", true),
        ];
        let mut tree = PreviewSelectionTree::build(&entries);

        // Uncheck one file: parent dirs become unchecked
        tree.apply_toggle(&mut entries, 2, false);
        assert!(!entries[2].selected);
        assert!(!entries[1].selected);
        assert!(!entries[0].selected);
        assert!(entries[3].selected);
        assert!(entries[4].selected);

        // Re-check that file: parents become checked again
        tree.apply_toggle(&mut entries, 2, true);
        assert!(entries[1].selected);
        assert!(entries[0].selected);

        // Uncheck missing-intermediate child: root updates directly
        tree.apply_toggle(&mut entries, 4, false);
        assert!(!entries[0].selected);

        // Toggle root dir on: entire subtree turns on
        tree.apply_toggle(&mut entries, 0, true);
        assert!(entries.iter().all(|r| r.selected));

        // Toggle empty dir off: root turns off, siblings stay on
        tree.apply_toggle(&mut entries, 5, false);
        assert!(!entries[5].selected);
        assert!(!entries[0].selected);
        assert!(entries[1].selected);

        // Bulk filtered deselect + recompute_all stays consistent
        entries[2].selected = false;
        tree.recompute_all(&mut entries);
        assert!(!entries[1].selected);
        assert!(!entries[0].selected);
        assert!(entries[3].selected);

        // Subsequent single toggles still work accurately after recompute_all
        tree.apply_toggle(&mut entries, 2, true);
        assert!(entries[1].selected);
        assert!(!entries[0].selected); // empty dir still off
        tree.apply_toggle(&mut entries, 5, true);
        assert!(entries[0].selected);
    }
}

fn ease_out_cubic(x: f32) -> f32 {
    1.0_f32 - (1.0_f32 - x).powi(3)
}

fn ease_in_out_cubic(x: f32) -> f32 {
    if x < 0.5_f32 {
        4.0_f32 * x * x * x
    } else {
        1.0_f32 - (-2.0_f32 * x + 2.0_f32).powi(3) / 2.0_f32
    }
}

fn color_with_alpha(c: Color32, alpha: f32) -> Color32 {
    let a = ((c.a() as f32) * alpha.clamp(0.0_f32, 1.0_f32)).round() as u8;
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn modal_fixed_width(ctx: &egui::Context, desired: f32) -> f32 {
    let max_w = (ctx.screen_rect().width() - 40.0_f32).max(320.0_f32);
    let w = desired.min(max_w);
    (w / 2.0_f32).floor() * 2.0_f32
}

fn card_frame(p: Palette) -> Frame {
    Frame::default()
        .fill(p.card_bg)
        .stroke(Stroke::new(1.0_f32, p.border))
        .rounding(Rounding::same(8.0_f32))
        .inner_margin(Margin::same(12.0_f32))
}

fn draw_dashed_rect(
    painter: &egui::Painter,
    rect: Rect,
    stroke: Stroke,
    dash_len: f32,
    gap_len: f32,
) {
    let inset = 4.0_f32;
    let corners = [
        Pos2::new(rect.left() + inset, rect.top()),
        Pos2::new(rect.right() - inset, rect.top()),
        Pos2::new(rect.right(), rect.top() + inset),
        Pos2::new(rect.right(), rect.bottom() - inset),
        Pos2::new(rect.right() - inset, rect.bottom()),
        Pos2::new(rect.left() + inset, rect.bottom()),
        Pos2::new(rect.left(), rect.bottom() - inset),
        Pos2::new(rect.left(), rect.top() + inset),
    ];

    for pair in corners.chunks_exact(2) {
        draw_dashed_line(painter, pair[0], pair[1], stroke, dash_len, gap_len);
    }
}

fn draw_dashed_line(
    painter: &egui::Painter,
    start: Pos2,
    end: Pos2,
    stroke: Stroke,
    dash_len: f32,
    gap_len: f32,
) {
    let delta = end - start;
    let len = delta.length();
    if len <= 0.1_f32 {
        return;
    }
    let dir = delta / len;
    let mut dist = 0.0_f32;
    while dist < len {
        let seg_end = (dist + dash_len).min(len);
        painter.line_segment([start + dir * dist, start + dir * seg_end], stroke);
        dist += dash_len + gap_len;
    }
}

fn draw_slim_progress_bar(ui: &mut egui::Ui, progress: Option<f32>, p: Palette) {
    let height = 7.0_f32;
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, Rounding::same(3.5_f32), p.bar_track);

    if let Some(frac) = progress {
        let fill_w = (rect.width() * frac.clamp(0.0_f32, 1.0_f32)).max(0.0_f32);
        if fill_w > 1.0_f32 {
            let fill_rect = Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
            painter.rect_filled(fill_rect, Rounding::same(3.5_f32), p.accent);
        }
    } else {
        let t = (ui.input(|i| i.time) % 1.4) as f32 / 1.4_f32;
        let seg_w = rect.width() * 0.28_f32;
        let x = rect.left() + (rect.width() + seg_w) * t - seg_w;
        let left = x.max(rect.left());
        let right = (x + seg_w).min(rect.right());
        if right > left {
            let fill_rect =
                Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom()));
            painter.rect_filled(fill_rect, Rounding::same(3.5_f32), p.accent);
        }
        ui.ctx().request_repaint();
    }
}
