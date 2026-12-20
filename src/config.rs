use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use directories::{ProjectDirs, UserDirs};
use eframe::egui::{self, Color32, Rounding, Stroke};
use serde::{Deserialize, Serialize};

pub(crate) fn total_cpu_threads() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(1)
}

// ---------- Модели конфигурации и UI ----------

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ThemeMode {
    Dark,
    Light,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum OutputLocation {
    Downloads,
    NextToSource,
    Custom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SplitPreset {
    None,
    Discord19,
    Mb50,
    Mb100,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ArchiveFormat {
    Zip,
    SevenZ,
    TarZst,
    TarXz,
    TarBr,
    TarGz,
    TarLz4,
    Tar,
    TarBz2, // Только распаковка и проверка
    Rar,    // Только распаковка и проверка
}

impl ArchiveFormat {
    pub(crate) const COMPRESSIBLE: [Self; 8] = [
        Self::Zip,
        Self::SevenZ,
        Self::TarZst,
        Self::TarXz,
        Self::TarBr,
        Self::TarGz,
        Self::TarLz4,
        Self::Tar,
    ];

    pub(crate) fn can_compress(self) -> bool {
        !matches!(self, Self::TarBz2 | Self::Rar)
    }

    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Zip => ".zip",
            Self::SevenZ => ".7z",
            Self::TarZst => ".tar.zst",
            Self::TarXz => ".tar.xz",
            Self::TarBr => ".tar.br",
            Self::TarGz => ".tar.gz",
            Self::TarLz4 => ".tar.lz4",
            Self::Tar => ".tar",
            Self::TarBz2 => ".tar.bz2",
            Self::Rar => ".rar",
        }
    }

    pub(crate) fn short_label(self) -> &'static str {
        match self {
            Self::Tar => ".tar (без сжатия)",
            _ => self.extension(),
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Zip => "Универсальный — откроется на любом ПК и телефоне без программ. Пакетно многопоточный для файлов ≤ 32 МиБ без пароля (zlib-rs) + авто-ZIP64.",
            Self::SevenZ => "Мощное сжатие (многопоточный LZMA2 на sevenz-rust2) — компактный вес для проектов, игр и папок.",
            Self::TarZst => "Современный баланс (Zstandard) — жмёт многопоточно на всех ядрах, очень быстрый и компактный.",
            Self::TarXz => "Чемпион по минимальному весу (сплошной многопоточный LZMA2) — жмёт плотнее всех, открывается в Windows 11 и Linux.",
            Self::TarBr => "Алгоритм Brotli от Google — лучше всех сжимает исходный код, тексты, конфиги, JSON и веб-проекты.",
            Self::TarGz => "Классика для Linux, macOS и серверов — многопоточное сжатие на быстром движке zlib-rs.",
            Self::TarLz4 => "Рекордная скорость SSD — мгновенная упаковка огромных папок, когда время важнее веса.",
            Self::Tar => "Без сжатия (чистый контейнер TAR) — мгновенная склейка файлов без нагрузки на CPU. Удобно для быстрой нарезки через Split Archive (Discord и др.) и упаковки уже сжатых видео, фото или архивов.",
            Self::TarBz2 => "Устаревший формат Bzip2 — поддерживается для распаковки и проверки готовых архивов из сети.",
            Self::Rar => "Формат RAR (RAR4 / RAR5) — только распаковка и проверка целостности (включая пароли и многотомники .part1.rar).",
        }
    }

    pub(crate) fn from_name(file_name: &str) -> Option<Self> {
        let lower = file_name.to_lowercase();
        if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
            Some(Self::TarZst)
        } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
            Some(Self::TarXz)
        } else if lower.ends_with(".tar.br") || lower.ends_with(".tbr") {
            Some(Self::TarBr)
        } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            Some(Self::TarGz)
        } else if lower.ends_with(".tar.lz4") || lower.ends_with(".tlz4") {
            Some(Self::TarLz4)
        } else if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") || lower.ends_with(".tbz")
        {
            Some(Self::TarBz2)
        } else if lower.ends_with(".tar") {
            Some(Self::Tar)
        } else if lower.ends_with(".zip") {
            Some(Self::Zip)
        } else if lower.ends_with(".7z") {
            Some(Self::SevenZ)
        } else if lower.ends_with(".rar") {
            Some(Self::Rar)
        } else {
            None
        }
    }

    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy();
        Self::from_name(&name)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CompressionLevel {
    Fast,
    Balanced,
    Maximum,
}

impl CompressionLevel {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Fast => "Быстро",
            Self::Balanced => "Баланс",
            Self::Maximum => "Максимум",
        }
    }

    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::Fast => "Отвечает за степень сжатия: минимальная плотность — упакует быстрее, но файл весит больше.",
            Self::Balanced => "Отвечает за степень сжатия: золотая середина между минимальным весом и временем упаковки.",
            Self::Maximum => "Отвечает за степень сжатия: максимальная плотность — минимальный вес архива, но жмёт дольше.",
        }
    }

    pub(crate) fn zip_level(self) -> i64 {
        match self {
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::Maximum => 9,
        }
    }

    pub(crate) fn sevenz_level(self) -> u32 {
        match self {
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::Maximum => 9,
        }
    }

    pub(crate) fn xz_level(self) -> u32 {
        match self {
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::Maximum => 9,
        }
    }

    pub(crate) fn brotli_level(self) -> u32 {
        match self {
            Self::Fast => 2,
            Self::Balanced => 6,
            Self::Maximum => 9,
        }
    }

    pub(crate) fn zstd_level(self) -> i32 {
        match self {
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::Maximum => 19,
        }
    }

    pub(crate) fn gzip_level(self) -> u32 {
        match self {
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::Maximum => 9,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AppConfig {
    pub(crate) theme: ThemeMode,
    pub(crate) output_location: OutputLocation,
    pub(crate) custom_output_dir: Option<PathBuf>,
    pub(crate) default_format: ArchiveFormat,
    pub(crate) default_level: CompressionLevel,
    pub(crate) custom_split_mb: u64,
    /// 0 = Авто (все доступные потоки CPU), 1..=N = заданный лимит потоков
    pub(crate) max_threads: usize,
    pub(crate) overwrite_existing: bool,
    pub(crate) auto_extract_without_confirm: bool,
    pub(crate) delete_source_after_extract: bool,
    pub(crate) verify_integrity_enabled: bool,
    pub(crate) strip_duplicate_root_folder: bool,
    pub(crate) archive_preview_enabled: bool,
    pub(crate) first_run_hint_shown: bool,
    pub(crate) smart_skip_media_zip: bool,
    pub(crate) notify_on_complete: bool,
    pub(crate) check_updates_on_start: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            output_location: OutputLocation::Downloads,
            custom_output_dir: None,
            default_format: ArchiveFormat::TarZst,
            default_level: CompressionLevel::Balanced,
            custom_split_mb: 25,
            max_threads: 0,
            overwrite_existing: false,
            auto_extract_without_confirm: false,
            delete_source_after_extract: false,
            verify_integrity_enabled: false,
            strip_duplicate_root_folder: false,
            archive_preview_enabled: false,
            first_run_hint_shown: false,
            smart_skip_media_zip: true,
            notify_on_complete: true,
            check_updates_on_start: true,
        }
    }
}

pub(crate) fn config_file_path() -> Option<PathBuf> {
    ProjectDirs::from("", "", "RustArch").map(|p| p.config_dir().join("config.json"))
}

pub(crate) fn load_config() -> AppConfig {
    let Some(path) = config_file_path() else {
        return AppConfig::default();
    };
    let mut cfg: AppConfig = fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    if !cfg.default_format.can_compress() {
        cfg.default_format = ArchiveFormat::TarZst;
    }
    if cfg.custom_split_mb == 0 {
        cfg.custom_split_mb = 25;
    }
    let total = total_cpu_threads();
    if cfg.max_threads > total {
        cfg.max_threads = 0;
    }
    cfg
}

pub(crate) fn save_config(cfg: &AppConfig) {
    let Some(path) = config_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = fs::write(path, json);
    }
}

pub(crate) fn downloads_dir() -> Option<PathBuf> {
    UserDirs::new().and_then(|u| u.download_dir().map(|p| p.to_path_buf()))
}

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub(crate) bg: Color32,
    pub(crate) card_bg: Color32,
    pub(crate) drop_bg: Color32,
    pub(crate) drop_hover_bg: Color32,
    pub(crate) border: Color32,
    pub(crate) accent: Color32,
    pub(crate) accent_hover: Color32,
    pub(crate) text_primary: Color32,
    pub(crate) text_muted: Color32,
    pub(crate) success: Color32,
    pub(crate) error: Color32,
    pub(crate) bar_track: Color32,
    pub(crate) btn_bg: Color32,
    pub(crate) btn_hover: Color32,
}

impl Palette {
    pub(crate) fn for_theme(theme: ThemeMode) -> Self {
        match theme {
            ThemeMode::Dark => Self {
                bg: Color32::from_rgb(20, 21, 23),
                card_bg: Color32::from_rgb(28, 30, 34),
                drop_bg: Color32::from_rgb(24, 26, 30),
                drop_hover_bg: Color32::from_rgb(41, 31, 25),
                border: Color32::from_rgb(48, 52, 60),
                accent: Color32::from_rgb(217, 107, 39),
                accent_hover: Color32::from_rgb(232, 122, 53),
                text_primary: Color32::from_rgb(236, 238, 242),
                text_muted: Color32::from_rgb(142, 149, 163),
                success: Color32::from_rgb(74, 222, 128),
                error: Color32::from_rgb(248, 113, 113),
                bar_track: Color32::from_rgb(40, 43, 50),
                btn_bg: Color32::from_rgb(38, 41, 48),
                btn_hover: Color32::from_rgb(52, 56, 66),
            },
            ThemeMode::Light => Self {
                bg: Color32::from_rgb(243, 244, 246),
                card_bg: Color32::from_rgb(255, 255, 255),
                drop_bg: Color32::from_rgb(250, 250, 251),
                drop_hover_bg: Color32::from_rgb(255, 244, 236),
                border: Color32::from_rgb(214, 218, 226),
                accent: Color32::from_rgb(200, 90, 23),
                accent_hover: Color32::from_rgb(217, 107, 39),
                text_primary: Color32::from_rgb(24, 26, 31),
                text_muted: Color32::from_rgb(95, 103, 117),
                success: Color32::from_rgb(21, 128, 61),
                error: Color32::from_rgb(220, 38, 38),
                bar_track: Color32::from_rgb(226, 229, 235),
                btn_bg: Color32::from_rgb(236, 238, 242),
                btn_hover: Color32::from_rgb(224, 227, 234),
            },
        }
    }
}

pub(crate) fn apply_theme(ctx: &egui::Context, theme: ThemeMode) {
    let p = Palette::for_theme(theme);
    let mut visuals = match theme {
        ThemeMode::Dark => egui::Visuals::dark(),
        ThemeMode::Light => egui::Visuals::light(),
    };

    visuals.panel_fill = p.bg;
    visuals.window_fill = p.card_bg;
    visuals.window_stroke = Stroke::new(1.0_f32, p.border);
    visuals.window_rounding = Rounding::same(8.0_f32);
    visuals.extreme_bg_color = match theme {
        ThemeMode::Dark => Color32::from_rgb(15, 16, 18),
        ThemeMode::Light => Color32::from_rgb(246, 247, 249),
    };
    visuals.override_text_color = Some(p.text_primary);

    visuals.widgets.inactive.bg_fill = p.btn_bg;
    visuals.widgets.inactive.weak_bg_fill = p.btn_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.rounding = Rounding::same(6.0_f32);

    visuals.widgets.hovered.bg_fill = p.btn_hover;
    visuals.widgets.hovered.weak_bg_fill = p.btn_hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.hovered.rounding = Rounding::same(6.0_f32);

    visuals.widgets.active.bg_fill = p.accent;
    visuals.widgets.active.weak_bg_fill = p.accent;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent_hover);
    visuals.widgets.active.rounding = Rounding::same(6.0_f32);

    visuals.selection.bg_fill = p.accent;
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);

    ctx.set_visuals(visuals);
}
