use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::engine::sanitize_name;
use crate::{CURRENT_VERSION, GITHUB_LATEST_API, GITHUB_RELEASES_URL};

// ---------- Проверка и скачивание обновлений с GitHub Releases (WinHTTP + потоковый SHA-256) ----------

const MAX_API_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 200 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct ReleaseInfo {
    pub(crate) tag: String,
    pub(crate) html_url: String,
    pub(crate) setup_download_url: Option<String>,
    pub(crate) setup_sha256: Option<String>,
    pub(crate) changelog: Vec<String>,
}

pub(crate) enum DownloadError {
    Network(String),
    ChecksumMissing {
        release_url: String,
    },
    ChecksumMismatch {
        expected: String,
        actual: String,
        release_url: String,
    },
}

pub(crate) enum UpdateEvent {
    CheckFinished {
        manual: bool,
        result: Result<Option<ReleaseInfo>, String>,
    },
    DownloadFinished(Result<PathBuf, DownloadError>),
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

#[derive(Deserialize)]
struct GitHubAssetDto {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

pub(crate) fn safe_github_release_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://github.com/qpwqp069-sys/RustArch/") {
        trimmed.to_string()
    } else {
        GITHUB_RELEASES_URL.to_string()
    }
}

pub(crate) fn parse_sha256_digest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex_part.to_ascii_lowercase())
}

fn bytes_to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn parse_https_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| "Поддерживаются только защищённые ссылки HTTPS.".to_string())?;
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match no_frag.find('/') {
        Some(idx) => (&no_frag[..idx], &no_frag[idx..]),
        None => (no_frag, "/"),
    };
    if authority.is_empty() {
        return Err("Некорректный адрес сервера.".to_string());
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| "Некорректный IPv6-адрес сервера.".to_string())?;
        let host = &stripped[..end];
        let after = &stripped[end + 1..];
        let port = if after.is_empty() {
            443u16
        } else if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| "Некорректный порт сервера.".to_string())?
        } else {
            return Err("Некорректный адрес сервера.".to_string());
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| "Некорректный порт сервера.".to_string())?;
        (h, port)
    } else {
        (authority, 443u16)
    };
    if host.is_empty() || host.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
        return Err("Некорректное имя сервера.".to_string());
    }
    Ok((host.to_string(), port, path_and_query.to_string()))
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

#[cfg(windows)]
mod winhttp_client {
    use std::ffi::c_void;

    use super::parse_https_url;
    use crate::CURRENT_VERSION;

    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
    const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
    const WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP: u32 = 1;

    #[link(name = "winhttp")]
    extern "system" {
        fn WinHttpOpen(
            psz_agent_w: *const u16,
            dw_access_type: u32,
            psz_proxy_w: *const u16,
            psz_proxy_bypass_w: *const u16,
            dw_flags: u32,
        ) -> *mut c_void;
        fn WinHttpCloseHandle(h_internet: *mut c_void) -> i32;
        fn WinHttpSetTimeouts(
            h_internet: *mut c_void,
            n_resolve_timeout: i32,
            n_connect_timeout: i32,
            n_send_timeout: i32,
            n_receive_timeout: i32,
        ) -> i32;
        fn WinHttpConnect(
            h_session: *mut c_void,
            pswz_server_name: *const u16,
            n_server_port: u16,
            dw_reserved: u32,
        ) -> *mut c_void;
        fn WinHttpOpenRequest(
            h_connect: *mut c_void,
            pwsz_verb: *const u16,
            pwsz_object_name: *const u16,
            pwsz_version: *const u16,
            pwsz_referrer: *const u16,
            ppwsz_accept_types: *const *const u16,
            dw_flags: u32,
        ) -> *mut c_void;
        fn WinHttpAddRequestHeaders(
            h_request: *mut c_void,
            lpsz_headers: *const u16,
            dw_headers_length: u32,
            dw_modifiers: u32,
        ) -> i32;
        fn WinHttpSendRequest(
            h_request: *mut c_void,
            lpsz_headers: *const u16,
            dw_headers_length: u32,
            lp_optional: *mut c_void,
            dw_optional_length: u32,
            dw_total_length: u32,
            dw_context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(h_request: *mut c_void, lp_reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(
            h_request: *mut c_void,
            dw_info_level: u32,
            pwsz_name: *const u16,
            lp_buffer: *mut c_void,
            lpdw_buffer_length: *mut u32,
            lpdw_index: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            h_request: *mut c_void,
            lp_buffer: *mut c_void,
            dw_number_of_bytes_to_read: u32,
            lpdw_number_of_bytes_read: *mut u32,
        ) -> i32;
        fn WinHttpSetOption(
            h_internet: *mut c_void,
            dw_option: u32,
            lp_buffer: *const c_void,
            dw_buffer_length: u32,
        ) -> i32;
    }

    struct WinHttpHandle(*mut c_void);

    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn get_stream<F>(
        url: &str,
        extra_headers: Option<&str>,
        timeout_ms: i32,
        mut on_chunk: F,
    ) -> Result<(), String>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let (host, port, path_and_query) = parse_https_url(url)?;
        let agent = to_wide_null(&format!("RustArch/{CURRENT_VERSION}"));
        let session = unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        };
        if session.is_null() {
            return Err("Не удалось инициализировать WinHTTP.".to_string());
        }
        let session = WinHttpHandle(session);

        unsafe {
            let _ = WinHttpSetTimeouts(
                session.0,
                timeout_ms,
                timeout_ms,
                timeout_ms,
                timeout_ms,
            );
            let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
            let _ = WinHttpSetOption(
                session.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                &policy as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }

        let wide_host = to_wide_null(&host);
        let conn = unsafe { WinHttpConnect(session.0, wide_host.as_ptr(), port, 0) };
        if conn.is_null() {
            return Err("Не удалось подключиться к GitHub (проверь интернет).".to_string());
        }
        let conn = WinHttpHandle(conn);

        let verb = to_wide_null("GET");
        let wide_path = to_wide_null(&path_and_query);
        let req = unsafe {
            WinHttpOpenRequest(
                conn.0,
                verb.as_ptr(),
                wide_path.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        if req.is_null() {
            return Err("Не удалось создать HTTPS-запрос.".to_string());
        }
        let req = WinHttpHandle(req);

        if let Some(hdrs) = extra_headers {
            let wide_hdrs = to_wide_null(hdrs);
            let ok = unsafe {
                WinHttpAddRequestHeaders(
                    req.0,
                    wide_hdrs.as_ptr(),
                    u32::MAX,
                    WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                )
            };
            if ok == 0 {
                return Err("Не удалось добавить заголовки HTTPS-запроса.".to_string());
            }
        }

        let sent = unsafe {
            WinHttpSendRequest(req.0, std::ptr::null(), 0, std::ptr::null_mut(), 0, 0, 0)
        };
        if sent == 0 {
            return Err("Не удалось отправить запрос к GitHub (проверь интернет).".to_string());
        }

        let received = unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) };
        if received == 0 {
            return Err("Нет ответа от сервера GitHub (проверь интернет).".to_string());
        }

        let mut status_code: u32 = 0;
        let mut status_size: u32 = std::mem::size_of::<u32>() as u32;
        let queried = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                std::ptr::null(),
                &mut status_code as *mut u32 as *mut c_void,
                &mut status_size,
                std::ptr::null_mut(),
            )
        };
        if queried == 0 {
            return Err("Не удалось прочитать статус ответа GitHub.".to_string());
        }
        if !(200..=299).contains(&status_code) {
            return Err(format!("GitHub вернул ошибку HTTP {status_code}."));
        }

        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut read_bytes: u32 = 0;
            let ok = unsafe {
                WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read_bytes,
                )
            };
            if ok == 0 {
                return Err("Ошибка чтения ответа при загрузке с GitHub.".to_string());
            }
            if read_bytes == 0 {
                break;
            }
            on_chunk(&buf[..read_bytes as usize])?;
        }

        Ok(())
    }
}

#[cfg(not(windows))]
mod winhttp_client {
    pub(super) fn get_stream<F>(
        _url: &str,
        _extra_headers: Option<&str>,
        _timeout_ms: i32,
        _on_chunk: F,
    ) -> Result<(), String>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        Err("Проверка обновлений через WinHTTP доступна только в Windows.".to_string())
    }
}

pub(crate) fn fetch_latest_release() -> Result<Option<ReleaseInfo>, String> {
    let mut body_bytes = Vec::new();
    winhttp_client::get_stream(
        GITHUB_LATEST_API,
        Some("Accept: application/vnd.github+json\r\n"),
        8_000,
        |chunk| {
            if body_bytes.len().saturating_add(chunk.len()) > MAX_API_RESPONSE_BYTES {
                return Err("Ответ GitHub API слишком большой.".to_string());
            }
            body_bytes.extend_from_slice(chunk);
            Ok(())
        },
    )?;

    let dto: GitHubReleaseDto = serde_json::from_slice(&body_bytes)
        .map_err(|_| "Некорректный ответ от GitHub API.".to_string())?;

    if parse_semver(&dto.tag_name) > parse_semver(CURRENT_VERSION) {
        let setup_asset = dto.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.contains("setup") && lower.ends_with(".exe")
        });

        let setup_download_url = setup_asset.map(|a| a.browser_download_url.clone());
        let setup_sha256 = setup_asset
            .and_then(|a| a.digest.as_deref())
            .and_then(parse_sha256_digest);

        let changelog = dto
            .body
            .as_deref()
            .map(parse_release_notes)
            .unwrap_or_default();

        Ok(Some(ReleaseInfo {
            tag: dto.tag_name,
            html_url: safe_github_release_url(&dto.html_url),
            setup_download_url,
            setup_sha256,
            changelog,
        }))
    } else {
        Ok(None)
    }
}

pub(crate) fn download_installer_exe(
    url: &str,
    tag: &str,
    expected_sha256: Option<&str>,
    release_url: &str,
) -> Result<PathBuf, DownloadError> {
    let safe_release_url = safe_github_release_url(release_url);
    let expected = expected_sha256
        .and_then(parse_sha256_digest)
        .ok_or_else(|| DownloadError::ChecksumMissing {
            release_url: safe_release_url.clone(),
        })?;

    let clean_tag = sanitize_name(tag);
    let dest = std::env::temp_dir().join(format!("RustArch_Setup_{clean_tag}.exe"));
    let _ = fs::remove_file(&dest);

    let file = File::create(&dest)
        .map_err(|e| DownloadError::Network(format!("Не удалось создать временный файл: {e}")))?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;

    let stream_res = winhttp_client::get_stream(url, None, 30_000, |chunk| {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_INSTALLER_BYTES {
            return Err("Размер файла установщика превышает допустимый лимит.".to_string());
        }
        hasher.update(chunk);
        writer
            .write_all(chunk)
            .map_err(|e| format!("Ошибка записи установщика на диск: {e}"))
    });

    if let Err(err) = stream_res {
        drop(writer);
        let _ = fs::remove_file(&dest);
        return Err(DownloadError::Network(err));
    }

    if let Err(e) = writer.flush() {
        drop(writer);
        let _ = fs::remove_file(&dest);
        return Err(DownloadError::Network(format!(
            "Ошибка сохранения установщика: {e}"
        )));
    }
    drop(writer);

    let actual = bytes_to_hex_lower(&hasher.finalize());
    if actual != expected {
        let _ = fs::remove_file(&dest);
        return Err(DownloadError::ChecksumMismatch {
            expected,
            actual,
            release_url: safe_release_url,
        });
    }

    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::{
        bytes_to_hex_lower, parse_https_url, parse_release_notes, parse_sha256_digest,
        safe_github_release_url,
    };
    use sha2::{Digest, Sha256};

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

    #[test]
    fn parse_sha256_and_hex_work_correctly() {
        let digest = Sha256::digest(b"RustArch");
        let hex = bytes_to_hex_lower(&digest);
        assert_eq!(hex.len(), 64);
        assert_eq!(
            parse_sha256_digest(&format!("sha256:{}", hex.to_ascii_uppercase())),
            Some(hex.clone())
        );
        assert_eq!(parse_sha256_digest(&hex), Some(hex));
        assert_eq!(parse_sha256_digest("sha256:1234"), None);
        assert_eq!(parse_sha256_digest(""), None);
    }

    #[test]
    fn parse_https_url_and_release_url_validation() {
        assert_eq!(
            parse_https_url("https://api.github.com/repos/qpwqp069-sys/RustArch/releases/latest")
                .expect("valid https url"),
            (
                "api.github.com".to_string(),
                443,
                "/repos/qpwqp069-sys/RustArch/releases/latest".to_string()
            )
        );
        assert!(parse_https_url("http://api.github.com/test").is_err());
        assert_eq!(
            safe_github_release_url("https://github.com/qpwqp069-sys/RustArch/releases/tag/v1.1.0"),
            "https://github.com/qpwqp069-sys/RustArch/releases/tag/v1.1.0"
        );
        assert_eq!(
            safe_github_release_url("https://evil.example/fake"),
            "https://github.com/qpwqp069-sys/RustArch/releases"
        );
    }
}
