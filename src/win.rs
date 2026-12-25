use std::path::Path;
use std::process::Command;

// ---------- Системные вызовы Windows (звук, обновление иконок, URL) ----------

#[cfg(windows)]
pub(crate) mod win_native {
    use std::ffi::c_void;

    #[link(name = "user32")]
    extern "system" {
        fn MessageBeep(u_type: u32) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            w_event_id: i32,
            u_flags: u32,
            dw_item1: *const c_void,
            dw_item2: *const c_void,
        );
        fn ShellExecuteW(
            hwnd: *mut c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    pub fn play_done_sound() {
        unsafe {
            MessageBeep(0x0000_0040); // MB_ICONASTERISK
        }
    }

    pub fn notify_shell_assoc_changed() {
        const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
        const SHCNF_IDLIST: u32 = 0x0000;
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }

    pub fn open_url(url: &str) {
        let lower = url.to_ascii_lowercase();
        if (!lower.starts_with("https://") && !lower.starts_with("http://"))
            || url.as_bytes().contains(&0)
        {
            return;
        }
        const SW_SHOWNORMAL: i32 = 1;
        let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
}

#[cfg(not(windows))]
pub(crate) mod win_native {
    pub fn play_done_sound() {}
    pub fn notify_shell_assoc_changed() {}
    pub fn open_url(_url: &str) {}
}

// ---------- Интеграция с Windows: контекстное меню ПКМ и ассоциации файлов ----------

#[cfg(windows)]
pub(crate) mod win_shell {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;

    const MENU_KEYS: [&str; 2] = [
        r"Software\Classes\*\shell\RustArch",
        r"Software\Classes\Directory\shell\RustArch",
    ];
    const PROGID: &str = "RustArch.Archive";
    const PROGID_KEY: &str = r"Software\Classes\RustArch.Archive";
    const MAIN_EXTS: [&str; 5] = [".001", ".xz", ".zst", ".br", ".lz4"];

    pub fn is_installed_version() -> bool {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("unins000.exe").exists()))
            .unwrap_or(false)
    }

    pub fn is_context_menu_enabled() -> bool {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        hkcu.open_subkey_with_flags(MENU_KEYS[0], KEY_READ).is_ok()
    }

    pub fn context_menu_needs_update() -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let expected = format!("\"{}\" \"%1\"", exe.display());
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let cmd_key = format!(r"{}\command", MENU_KEYS[0]);
        let Ok(key) = hkcu.open_subkey_with_flags(cmd_key, KEY_READ) else {
            return false;
        };
        let current: String = key.get_value("").unwrap_or_default();
        !current.eq_ignore_ascii_case(&expected)
    }

    pub fn set_context_menu_enabled(enable: bool) -> Result<(), String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if enable {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let exe_str = exe.display().to_string();
            let icon_val = format!("\"{exe_str}\",0");
            let cmd_val = format!("\"{exe_str}\" \"%1\"");

            for base in MENU_KEYS {
                let (key, _) = hkcu.create_subkey(base).map_err(|e| e.to_string())?;
                key.set_value("", &"Открыть в RustArch")
                    .map_err(|e| e.to_string())?;
                key.set_value("Icon", &icon_val)
                    .map_err(|e| e.to_string())?;

                let (cmd_key, _) = key.create_subkey("command").map_err(|e| e.to_string())?;
                cmd_key
                    .set_value("", &cmd_val)
                    .map_err(|e| e.to_string())?;
            }
        } else {
            for base in MENU_KEYS {
                let _ = hkcu.delete_subkey_all(base);
            }
        }
        Ok(())
    }

    fn is_ext_associated(ext: &str) -> bool {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let path = format!(r"Software\Classes\{ext}");
        let Ok(key) = hkcu.open_subkey_with_flags(path, KEY_READ) else {
            return false;
        };
        let val: String = key.get_value("").unwrap_or_default();
        val == PROGID
    }

    pub fn is_assoc_main_enabled() -> bool {
        MAIN_EXTS.iter().all(|ext| is_ext_associated(ext))
    }

    pub fn is_assoc_7z_enabled() -> bool {
        is_ext_associated(".7z")
    }

    pub fn is_assoc_rar_enabled() -> bool {
        is_ext_associated(".rar")
    }

    pub fn is_assoc_tar_enabled() -> bool {
        is_ext_associated(".tar")
    }

    fn any_assoc_enabled() -> bool {
        is_assoc_main_enabled()
            || is_assoc_7z_enabled()
            || is_assoc_rar_enabled()
            || is_assoc_tar_enabled()
    }

    pub fn assoc_needs_update() -> bool {
        if !any_assoc_enabled() {
            return false;
        }
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let expected = format!("\"{}\" \"%1\"", exe.display());
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let cmd_key = format!(r"{PROGID_KEY}\shell\open\command");
        let Ok(key) = hkcu.open_subkey_with_flags(cmd_key, KEY_READ) else {
            return true;
        };
        let current: String = key.get_value("").unwrap_or_default();
        !current.eq_ignore_ascii_case(&expected)
    }

    fn ensure_progid() -> Result<(), String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe_str = exe.display().to_string();
        let icon_val = format!("\"{exe_str}\",0");
        let cmd_val = format!("\"{exe_str}\" \"%1\"");

        let (prog_key, _) = hkcu.create_subkey(PROGID_KEY).map_err(|e| e.to_string())?;
        prog_key
            .set_value("", &"Архив RustArch")
            .map_err(|e| e.to_string())?;

        let (icon_key, _) = prog_key
            .create_subkey("DefaultIcon")
            .map_err(|e| e.to_string())?;
        icon_key
            .set_value("", &icon_val)
            .map_err(|e| e.to_string())?;

        let (cmd_key, _) = prog_key
            .create_subkey(r"shell\open\command")
            .map_err(|e| e.to_string())?;
        cmd_key
            .set_value("", &cmd_val)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn set_exts_enabled(exts: &[&str], enable: bool) -> Result<(), String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if enable {
            ensure_progid()?;
            for ext in exts {
                let path = format!(r"Software\Classes\{ext}");
                let (key, _) = hkcu.create_subkey(path).map_err(|e| e.to_string())?;
                key.set_value("", &PROGID).map_err(|e| e.to_string())?;
            }
        } else {
            for ext in exts {
                if is_ext_associated(ext) {
                    let path = format!(r"Software\Classes\{ext}");
                    let _ = hkcu.delete_subkey_all(path);
                }
            }
            if !any_assoc_enabled() {
                let _ = hkcu.delete_subkey_all(PROGID_KEY);
            }
        }
        super::win_native::notify_shell_assoc_changed();
        Ok(())
    }

    pub fn set_assoc_main(enable: bool) -> Result<(), String> {
        set_exts_enabled(&MAIN_EXTS, enable)
    }

    pub fn set_assoc_7z(enable: bool) -> Result<(), String> {
        set_exts_enabled(&[".7z"], enable)
    }

    pub fn set_assoc_rar(enable: bool) -> Result<(), String> {
        set_exts_enabled(&[".rar"], enable)
    }

    pub fn set_assoc_tar(enable: bool) -> Result<(), String> {
        set_exts_enabled(&[".tar"], enable)
    }

    pub fn refresh_progid_path() -> Result<(), String> {
        ensure_progid()?;
        super::win_native::notify_shell_assoc_changed();
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) mod win_shell {
    pub fn is_installed_version() -> bool {
        false
    }
    pub fn is_context_menu_enabled() -> bool {
        false
    }
    pub fn context_menu_needs_update() -> bool {
        false
    }
    pub fn set_context_menu_enabled(_enable: bool) -> Result<(), String> {
        Err("Доступно только в Windows.".to_string())
    }
    pub fn is_assoc_main_enabled() -> bool {
        false
    }
    pub fn is_assoc_7z_enabled() -> bool {
        false
    }
    pub fn is_assoc_rar_enabled() -> bool {
        false
    }
    pub fn is_assoc_tar_enabled() -> bool {
        false
    }
    pub fn assoc_needs_update() -> bool {
        false
    }
    pub fn set_assoc_main(_enable: bool) -> Result<(), String> {
        Err("Доступно только в Windows.".to_string())
    }
    pub fn set_assoc_7z(_enable: bool) -> Result<(), String> {
        Err("Доступно только в Windows.".to_string())
    }
    pub fn set_assoc_rar(_enable: bool) -> Result<(), String> {
        Err("Доступно только в Windows.".to_string())
    }
    pub fn set_assoc_tar(_enable: bool) -> Result<(), String> {
        Err("Доступно только в Windows.".to_string())
    }
    pub fn refresh_progid_path() -> Result<(), String> {
        Ok(())
    }
}

pub(crate) fn open_in_explorer(path: &Path) {
    if path.is_file() {
        let _ = Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    } else {
        let _ = Command::new("explorer").arg(path).spawn();
    }
}
