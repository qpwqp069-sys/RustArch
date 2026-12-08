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
    format_bytes, format_eta, inspect_archive_candidate, parse_volume_path, resolve_unique_path,
    run_compress, run_extract, run_verify, sanitize_name, strip_archive_ext,
};
use crate::updater::{download_installer_exe, fetch_latest_release, ReleaseInfo, UpdateEvent};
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

struct PasswordPrompt {
    archive_name: String,
    target_mode: AppMode,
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

    pending_archive: Option<PendingArchive>,
    password_prompt: Option<PasswordPrompt>,
    compress_password_prompt: Option<CompressPasswordPrompt>,
    confirm_delete_source_modal: bool,
    verify_result_modal: Option<VerifyReport>,

    // Интеграция с Windows
    context_menu_enabled: bool,
    context_menu_needs_update: bool,
    assoc_main_enabled: bool,
    assoc_7z_enabled: bool,
    assoc_needs_update: bool,
    shell_notice: Option<(String, bool)>,

    // Обновления с GitHub
    is_installed_app: bool,
    update_rx: Option<Receiver<UpdateEvent>>,
    update_checking: bool,
    update_downloading: bool,
    available_update: Option<ReleaseInfo>,
    update_notice: Option<(String, bool)>,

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
        let assoc_needs_update = win_shell::assoc_needs_update();
        let is_installed_app = win_shell::is_installed_version();

        let check_on_start = config.check_updates_on_start;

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
            pending_archive: None,
            password_prompt: None,
            compress_password_prompt: None,
            confirm_delete_source_modal: false,
            verify_result_modal: None,
            context_menu_enabled,
            context_menu_needs_update,
            assoc_main_enabled,
            assoc_7z_enabled,
            assoc_needs_update,
            shell_notice: None,
            is_installed_app,
            update_rx: None,
            update_checking: false,
            update_downloading: false,
            available_update: None,
            update_notice: None,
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
        self.assoc_needs_update = win_shell::assoc_needs_update();
    }

    fn trigger_update_check(&mut self, manual: bool, ctx: &egui::Context) {
        if self.update_checking || self.update_downloading {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.update_rx = Some(rx);
        self.update_checking = true;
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
                self.update_notice =
                    Some((format!("Скачиваю установщик {}...", info.tag), false));
                let tag = info.tag.clone();
                let ctx_clone = ctx.clone();
                thread::spawn(move || {
                    let res = download_installer_exe(&url, &tag);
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
                                    self.update_notice = Some((
                                        "Установщик запущен — обновление заменит текущую версию."
                                            .to_string(),
                                        false,
                                    ));
                                    self.status_text =
                                        "Запущен установщик новой версии RustArch.".to_string();
                                }
                                Err(err) => {
                                    self.update_notice = Some((
                                        format!("Скачано, но не удалось запустить: {err}"),
                                        true,
                                    ));
                                }
                            },
                            Err(err) => {
                                self.update_notice = Some((err, true));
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
        const MB: u64 = 1024 * 1024;
        match self.split_preset {
            SplitPreset::None => None,
            SplitPreset::Discord19 => Some(19 * MB),
            SplitPreset::Mb50 => Some(50 * MB),
            SplitPreset::Mb100 => Some(100 * MB),
            SplitPreset::Custom => self
                .custom_split_input
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|&mb| mb > 0)
                .map(|mb| mb.saturating_mul(MB)),
        }
    }

    fn split_limit_label(&self) -> Option<String> {
        match self.split_preset {
            SplitPreset::None => None,
            SplitPreset::Discord19 => Some("19 МБ".to_string()),
            SplitPreset::Mb50 => Some("50 МБ".to_string()),
            SplitPreset::Mb100 => Some("100 МБ".to_string()),
            SplitPreset::Custom => self
                .custom_split_input
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|&mb| mb > 0)
                .map(|mb| format!("{mb} МБ")),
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
        self.password_prompt = Some(PasswordPrompt {
            archive_name: self.current_archive_display_name(),
            target_mode: self.mode,
            password: String::new(),
            show_password: true,
            error_message,
            just_opened: true,
        });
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
        }

        self.append_for_compress(paths, ctx);
    }

    fn setup_extract_and_start(
        &mut self,
        base_path: PathBuf,
        volumes: Vec<PathBuf>,
        fmt: ArchiveFormat,
        encrypted: bool,
        ctx: &egui::Context,
    ) {
        self.inputs = volumes;
        self.mode = AppMode::Extract;
        self.format = fmt;
        self.compress_with_password = false;
        self.current_archive_encrypted = encrypted;
        self.active_password = None;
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
        self.mode = AppMode::Verify;
        self.format = fmt;
        self.compress_with_password = false;
        self.current_archive_encrypted = encrypted;
        self.active_password = None;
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
        self.current_archive_encrypted = false;
        self.active_password = None;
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
                self.status_text = "Укажи размер части больше 0 МБ для Split Archive.".to_string();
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
        self.last_result_path = None;
        self.status_text = "Подготовка...".to_string();

        let inputs = self.inputs.clone();
        let mode = self.mode;
        let format = self.format;
        let level = self.level;
        let split_bytes = self.split_limit_bytes();
        let smart_skip = self.config.smart_skip_media_zip;
        let verify_after_compress = self.config.verify_integrity_enabled;
        let delete_source_after_extract = self.config.delete_source_after_extract;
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
                            let base = parse_volume_path(&inputs[0])
                                .map(|v| v.base_path)
                                .unwrap_or_else(|| inputs[0].clone());
                            let archive_name = base
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| base.display().to_string());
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
                        self.status_text = status;
                    }
                    WorkerMessage::Done {
                        summary,
                        result_path,
                        verify_report,
                        prune_missing_inputs,
                    } => {
                        self.is_busy = false;
                        self.is_error = false;
                        self.last_task_succeeded = true;
                        self.progress = None;
                        self.eta_secs = None;
                        self.active_password = None;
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
                        finished = true;
                        notify_done = true;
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
                        self.is_busy = false;
                        self.is_error = false;
                        self.last_task_succeeded = false;
                        self.progress = None;
                        self.eta_secs = None;
                        self.active_password = None;
                        self.status_text = "Операция отменена пользователем.".to_string();
                        finished = true;
                    }
                    WorkerMessage::Error(err) => {
                        self.is_busy = false;
                        self.is_error = true;
                        self.last_task_succeeded = false;
                        self.progress = None;
                        self.eta_secs = None;
                        self.active_password = None;
                        self.status_text = format!("Ошибка: {err}");
                        finished = true;
                    }
                }
            }
        }
        if finished {
            self.rx = None;
            self.cancel_flag = None;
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

                if ui.add_enabled(!self.is_busy, btn).clicked() {
                    if next_view == ActiveView::Settings {
                        self.refresh_shell_status();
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
                            "Удобно, если хочешь сжимать тяжёлый архив в фоне и спокойно сидеть в браузере или игре без подвисаний.",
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
                    ui.label(
                        RichText::new(msg)
                            .size(12.0_f32)
                            .color(if *is_err { p.error } else { p.success }),
                    );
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
                            "Сжатие: .zip • .7z • .tar.zst • .tar.xz • .tar.br • .tar.gz • .tar.lz4  |  + пароли (.zip/.7z), .tar.bz2 и части .001",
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
                    let mode_badge = match self.mode {
                        AppMode::Compress => {
                            format!("Режим: Упаковка ({}{size_tag})", self.inputs.len())
                        }
                        AppMode::Extract if self.inputs.len() > 1 => {
                            format!(
                                "Режим: Распаковка (многотомный • частей: {}{size_tag}{lock_tag})",
                                self.inputs.len()
                            )
                        }
                        AppMode::Extract => format!("Режим: Распаковка (1{size_tag}{lock_tag})"),
                        AppMode::Verify if self.inputs.len() > 1 => {
                            format!(
                                "Режим: Проверка целостности (многотомный • частей: {}{size_tag}{lock_tag})",
                                self.inputs.len()
                            )
                        }
                        AppMode::Verify => {
                            format!("Режим: Проверка целостности (1{size_tag}{lock_tag})")
                        }
                    };
                    ui.label(RichText::new(mode_badge).strong().color(p.accent));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.is_busy, egui::Button::new("Очистить"))
                            .clicked()
                        {
                            self.inputs.clear();
                            self.output_name.clear();
                            self.mode = AppMode::Compress;
                            self.compress_with_password = false;
                            self.current_archive_encrypted = false;
                            self.active_password = None;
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

            let is_extractable_selection = !self.inputs.is_empty()
                && ((self.inputs.len() == 1
                    && (ArchiveFormat::from_path(&self.inputs[0]).is_some()
                        || parse_volume_path(&self.inputs[0]).is_some()))
                    || all_belong_to_same_split_archive(&self.inputs));

            if is_extractable_selection {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Действие:").strong());
                    let old_mode = self.mode;
                    ui.add_enabled_ui(!self.is_busy, |ui| {
                        ui.selectable_value(&mut self.mode, AppMode::Extract, "Распаковать");
                        if self.config.verify_integrity_enabled {
                            ui.selectable_value(&mut self.mode, AppMode::Verify, "Проверить");
                        }
                        ui.selectable_value(&mut self.mode, AppMode::Compress, "Переупаковать");
                    });
                    if old_mode != self.mode {
                        if self.mode == AppMode::Compress {
                            self.active_password = None;
                            self.compress_with_password = false;
                            if !self.format.can_compress() {
                                self.format = self.config.default_format;
                            }
                        }
                        self.suggest_output_name();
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
                                self.custom_split_input.retain(|c| c.is_ascii_digit());
                                if let Ok(val) = self.custom_split_input.parse::<u64>() {
                                    if val > 0 {
                                        self.config.custom_split_mb = val;
                                        save_config(&self.config);
                                    }
                                }
                            }
                            ui.label(RichText::new("МБ").color(p.text_muted));
                        }
                    });
                });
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
                            "Архив защищён паролем — при запуске появится окно ввода пароля.",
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

            let name_ok =
                self.mode == AppMode::Verify || !sanitize_name(&self.output_name).is_empty();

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
                    AppMode::Compress => "Сжать сейчас",
                    AppMode::Extract => "Распаковать сейчас",
                    AppMode::Verify => "Проверить целостность",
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
                    "{:.0}%  •  {} / {}  •  {:.1} МБ/с{}",
                    pct,
                    format_bytes(self.bytes_done),
                    format_bytes(self.total_bytes),
                    self.speed_mbps,
                    eta_part
                )
            } else if self.bytes_done > 0 {
                format!(
                    "{}  •  {:.1} МБ/с",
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
            ui.label(
                RichText::new(&self.status_text)
                    .size(13.0_f32)
                    .color(status_color),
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

        let win_w = modal_fixed_width(ctx, 540.0_f32);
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
                    .min_size(Vec2::new(118.0_f32, 34.0_f32))
                    .rounding(Rounding::same(6.0_f32));

                    if ui.add(extract_btn).clicked() {
                        action = Some(1);
                    }

                    if show_verify
                        && ui
                            .add(
                                egui::Button::new("Проверить")
                                    .min_size(Vec2::new(98.0_f32, 34.0_f32))
                                    .rounding(Rounding::same(6.0_f32)),
                            )
                            .clicked()
                    {
                        action = Some(4);
                    }

                    if ui
                        .add(
                            egui::Button::new("Добавить к упаковке")
                                .min_size(Vec2::new(156.0_f32, 34.0_f32))
                                .rounding(Rounding::same(6.0_f32)),
                        )
                        .clicked()
                    {
                        action = Some(2);
                    }

                    if ui
                        .add(
                            egui::Button::new("Отмена")
                                .min_size(Vec2::new(78.0_f32, 34.0_f32))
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
            _ => {}
        }
    }

    fn render_password_modal(&mut self, ctx: &egui::Context, p: Palette) {
        if self.password_prompt.is_none() {
            return;
        }

        let win_w = modal_fixed_width(ctx, 460.0_f32);
        let mut submitted_password: Option<String> = None;
        let mut cancelled = false;

        if let Some(prompt) = self.password_prompt.as_mut() {
            let action_btn_text = match prompt.target_mode {
                AppMode::Verify => "Проверить",
                _ => "Распаковать",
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
                        submitted_password = Some(prompt.password.clone());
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
                            submitted_password = Some(prompt.password.clone());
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

        if let Some(pw) = submitted_password {
            self.password_prompt = None;
            self.active_password = Some(pw);
            self.start_task(ctx);
        } else if cancelled {
            self.password_prompt = None;
            self.active_password = None;
            self.is_error = false;
            self.status_text = "Ввод пароля отменён.".to_string();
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
}

impl eframe::App for ArchiverApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker(ctx);
        self.poll_updates();
        self.poll_size_calc();

        let p = Palette::for_theme(self.config.theme);
        let modal_open = self.pending_archive.is_some()
            || self.password_prompt.is_some()
            || self.compress_password_prompt.is_some()
            || self.confirm_delete_source_modal
            || self.verify_result_modal.is_some();

        let is_hovering = !modal_open && ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped_paths: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped_paths.is_empty() && !modal_open {
            self.view = ActiveView::Main;
            self.add_paths(dropped_paths, true, ctx);
        }

        egui::CentralPanel::default()
            .frame(Frame::default().fill(p.bg).inner_margin(Margin::same(16.0_f32)))
            .show(ctx, |ui| {
                ui.add_enabled_ui(!modal_open, |ui| {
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
        self.render_password_modal(ctx, p);
        self.render_compress_password_modal(ctx, p);
        self.render_delete_confirm_modal(ctx, p);
        self.render_verify_result_modal(ctx, p);
    }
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
