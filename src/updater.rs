use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde::Deserialize;

use crate::engine::sanitize_name;
use crate::win::win_native;
use crate::{CURRENT_VERSION, GITHUB_LATEST_API};

// ---------- Проверка и скачивание обновлений с GitHub Releases ----------

#[derive(Clone)]
pub(crate) struct ReleaseInfo {
    pub(crate) tag: String,
    pub(crate) html_url: String,
    pub(crate) setup_download_url: Option<String>,
}

pub(crate) enum UpdateEvent {
    CheckFinished {
        manual: bool,
        result: Result<Option<ReleaseInfo>, String>,
    },
    DownloadFinished(Result<PathBuf, String>),
}

#[derive(Deserialize)]
struct GitHubReleaseDto {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<GitHubAssetDto>,
}

#[derive(Deserialize)]
struct GitHubAssetDto {
    name: String,
    browser_download_url: String,
}

pub(crate) fn parse_semver(raw: &str) -> (u32, u32, u32) {
    let clean = raw.trim().trim_start_matches(['v', 'V']);
    let mut parts = clean.split('.').map(|part| {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u32>().unwrap_or(0)
    });
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    (major, minor, patch)
}

pub(crate) fn fetch_latest_release() -> Result<Option<ReleaseInfo>, String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-sSL",
        "--fail",
        "--max-time",
        "8",
        "-H",
        "User-Agent: RustArch",
        "-H",
        "Accept: application/vnd.github+json",
        GITHUB_LATEST_API,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(win_native::CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("Не удалось запустить curl.exe: {e}"))?;
    if !output.status.success() {
        return Err("Не удалось подключиться к GitHub (проверь интернет).".to_string());
    }

    let dto: GitHubReleaseDto = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Некорректный ответ от GitHub API.".to_string())?;

    if parse_semver(&dto.tag_name) > parse_semver(CURRENT_VERSION) {
        let setup_download_url = dto
            .assets
            .iter()
            .find(|a| {
                let lower = a.name.to_ascii_lowercase();
                lower.contains("setup") && lower.ends_with(".exe")
            })
            .map(|a| a.browser_download_url.clone());

        Ok(Some(ReleaseInfo {
            tag: dto.tag_name,
            html_url: dto.html_url,
            setup_download_url,
        }))
    } else {
        Ok(None)
    }
}

pub(crate) fn download_installer_exe(url: &str, tag: &str) -> Result<PathBuf, String> {
    let clean_tag = sanitize_name(tag);
    let dest = std::env::temp_dir().join(format!("RustArch_Setup_{clean_tag}.exe"));
    let _ = fs::remove_file(&dest);

    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-sSL",
        "--fail",
        "--max-time",
        "120",
        "-H",
        "User-Agent: RustArch",
        "-o",
    ]);
    cmd.arg(&dest);
    cmd.arg(url);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(win_native::CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("Не удалось запустить загрузку: {e}"))?;
    if !output.status.success() || !dest.exists() {
        return Err("Ошибка при скачивании установщика с GitHub.".to_string());
    }

    Ok(dest)
}
