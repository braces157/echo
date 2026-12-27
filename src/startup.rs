//! Manages launching Echo automatically when the current Windows user signs in, via
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "Echo";

/// Sync Windows launch-at-startup for the current executable.
pub fn sync(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("Can't locate Echo executable: {e}"))?;
        let command = quote_command(&exe);
        set_value(RUN_SUBKEY, VALUE_NAME, &command)
    } else {
        delete_value(RUN_SUBKEY, VALUE_NAME)
    }
}

/// Whether the Windows Run entry for Echo currently exists.
#[allow(dead_code)]
pub fn is_enabled() -> bool {
    read_value(RUN_SUBKEY, VALUE_NAME).is_some()
}

fn quote_command(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_value(subkey: &str, name: &str, value: &str) -> Result<(), String> {
    let subkey_w = wide(subkey);
    let name_w = wide(name);
    let value_w = wide(value);
    let bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(value_w.as_ptr().cast::<u8>(), value_w.len() * size_of::<u16>())
    };

    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("Can't open Windows startup key (error {})", status.0));
    }

    let write_status = unsafe { RegSetValueExW(key, PCWSTR(name_w.as_ptr()), None, REG_SZ, Some(bytes)) };
    let _ = unsafe { RegCloseKey(key) };
    if write_status != ERROR_SUCCESS {
        return Err(format!("Can't save Windows startup setting (error {})", write_status.0));
    }
    Ok(())
}

fn delete_value(subkey: &str, name: &str) -> Result<(), String> {
    let subkey_w = wide(subkey);
    let name_w = wide(name);

    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(format!("Can't open Windows startup key (error {})", status.0));
    }

    let del_status = unsafe { RegDeleteValueW(key, PCWSTR(name_w.as_ptr())) };
    let _ = unsafe { RegCloseKey(key) };
    if del_status == ERROR_SUCCESS || del_status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("Can't remove Windows startup setting (error {})", del_status.0))
    }
}

fn read_value(subkey: &str, name: &str) -> Option<String> {
    let subkey_w = wide(subkey);
    let name_w = wide(name);
    let mut size: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(name_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(name_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let text = String::from_utf16_lossy(&buf[..end]);
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::RegDeleteKeyW;

    #[test]
    fn quotes_executable_path_cleanly() {
        assert_eq!(quote_command(Path::new(r"D:\Echo\target\release\echo.exe")), "\"D:\\Echo\\target\\release\\echo.exe\"");
        assert_eq!(quote_command(Path::new(r"C:\Program Files\Echo\echo.exe")), "\"C:\\Program Files\\Echo\\echo.exe\"");
    }

    #[test]
    fn enables_updates_and_disables_idempotently_in_isolated_registry_key() {
        let subkey = format!("Software\\EchoStartupUnitTest_{}", std::process::id());
        let name = "Echo";

        // Removing when absent is a clean no-op.
        delete_value(&subkey, name).unwrap();
        assert_eq!(read_value(&subkey, name), None);

        set_value(&subkey, name, "\"D:\\Echo\\echo.exe\"").unwrap();
        assert_eq!(read_value(&subkey, name).as_deref(), Some("\"D:\\Echo\\echo.exe\""));

        // Re-enabling updates the path cleanly.
        set_value(&subkey, name, "\"C:\\Apps\\Echo\\echo.exe\"").unwrap();
        assert_eq!(read_value(&subkey, name).as_deref(), Some("\"C:\\Apps\\Echo\\echo.exe\""));

        // Disabling removes the value and is idempotent.
        delete_value(&subkey, name).unwrap();
        assert_eq!(read_value(&subkey, name), None);
        delete_value(&subkey, name).unwrap();

        let subkey_w = wide(&subkey);
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr())) };
    }
}
