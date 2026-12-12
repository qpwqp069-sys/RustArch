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
    pub(crate) changelog: Vec<String>,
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
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAssetDto>,
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-')
            || trimmed.chars().all(|c| c == '*')
            || trimmed.chars().all(|c| c == '_'))
}

fn clean_markdown_inline(text: &str) -> String {
    text.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .trim()
        .to_string()
}

pub(crate) fn parse_release_notes(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_download_section = false;
    let mut seen_download_content = false;

    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if is_horizontal_rule(trimmed) {
            if skip_download_section && seen_download_content {
                skip_download_section = false;
            }
            continue;
        }

        let is_heading = trimmed.starts_with('#');
        let heading_stripped = trimmed.trim_start_matches('#').trim();
        let normalized_lower = clean_markdown_inline(heading_stripped).to_lowercase();

        if skip_download_section {
            if (is_heading && !normalized_lower.contains("варианты загрузки"))
                || normalized_lower.contains("что нового")
                || normalized_lower.contains("список изменений")
            {
                skip_download_section = false;
            } else {
                seen_download_content = true;
                continue;
            }
        }

        if out.is_empty() && normalized_lower.contains("варианты загрузки") {
            skip_download_section = true;
            seen_download_content = false;
            continue;
        }

        if out.is_empty()
            && (normalized_lower.starts_with("что нового")
                || normalized_lower == "список изменений")
        {
            continue;
        }

        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
        {
            let cleaned = clean_markdown_inline(rest);
            if !cleaned.is_empty() {
                out.push(format!("• {cleaned}"));
            }
        } else {
            let source = if is_heading { heading_stripped } else { trimmed };
            let cleaned = clean_markdown_inline(source);
            if !cleaned.is_empty() {
                out.push(cleaned);
            }
        }
    }

    out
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

        let changelog = dto
            .body
            .as_deref()
            .map(parse_release_notes)
            .unwrap_or_default();

        Ok(Some(ReleaseInfo {
            tag: dto.tag_name,
            html_url: dto.html_url,
            setup_download_url,
            changelog,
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

#[cfg(test)]
mod tests {
    use super::parse_release_notes;

    #[test]
    fn parse_release_notes_strips_download_section_and_markdown() {
        let body = "\
## Варианты загрузки
- `RustArch_Setup_v0.9.0.exe` — установщик Windows
- `RustArch_Portable_v0.9.0.exe` — портативная версия

---

### Что нового в v0.9.0
- Поддержка **RAR4 / RAR5** и многотомников `.part1.rar`
* Перенос __файла конфигурации__ наверх экрана `Настройки`
";
        let notes = parse_release_notes(body);
        assert_eq!(
            notes,
            vec![
                "• Поддержка RAR4 / RAR5 и многотомников .part1.rar",
                "• Перенос файла конфигурации наверх экрана Настройки",
            ]
        );
    }

    #[test]
    fn parse_release_notes_without_download_section() {
        let body = "\
## Исправления
- Исправлена работа **сборки** `v0.9.0`
***
• Обновлён интерфейс
";
        let notes = parse_release_notes(body);
        assert_eq!(
            notes,
            vec![
                "Исправления",
                "• Исправлена работа сборки v0.9.0",
                "• Обновлён интерфейс",
            ]
        );
    }

    #[test]
    fn parse_release_notes_empty_returns_empty() {
        assert!(parse_release_notes("").is_empty());
        assert!(parse_release_notes("   \n---\n***\n  ").is_empty());
    }
}
