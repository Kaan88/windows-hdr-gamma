//! The color metadata read by capture tools. There is no dependency between the apps.
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, FILETIME},
        System::{
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_BINARY,
                REG_OPTION_VOLATILE, RRF_RT_REG_BINARY, RRF_SUBKEY_WOW6464KEY, RegCloseKey,
                RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
            },
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    },
    core::{PCWSTR, Result, w},
};

const KEY: PCWSTR = w!("SOFTWARE\\DwmEotfRsCaptureV1");
const SIZE: usize = 20;

fn value_name() -> Result<Vec<u16>> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }?;
    Ok(session.to_string().encode_utf16().chain([0]).collect())
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// An atomic little-endian REG_BINARY: PID, creation FILETIME, gamma, brightness.
fn record(pid: u32, created: u64, gamma: f32, brightness: f32) -> [u8; SIZE] {
    let mut data = [0; SIZE];
    data[0..4].copy_from_slice(&pid.to_le_bytes());
    data[4..12].copy_from_slice(&created.to_le_bytes());
    data[12..16].copy_from_slice(&gamma.to_le_bytes());
    data[16..20].copy_from_slice(&brightness.to_le_bytes());
    data
}

pub fn publish(pid: u32, created: u64, gamma: f32, brightness: f32) -> Result<()> {
    let name = value_name()?;
    let data = record(pid, created, gamma, brightness);
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            KEY,
            None,
            PCWSTR::null(),
            REG_OPTION_VOLATILE,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            None,
            &mut key,
            None,
        )
        .ok()?;
        let key = Key(key);
        RegSetValueExW(key.0, PCWSTR(name.as_ptr()), None, REG_BINARY, Some(&data)).ok()
    }
}

pub fn clear_session() -> Result<()> {
    let name = value_name()?;
    let name = PCWSTR(name.as_ptr());
    unsafe {
        let mut key = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            KEY,
            None,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            &mut key,
        );
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status.ok()?;
        let key = Key(key);
        let status = RegDeleteValueW(key.0, name);
        if status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            status.ok()
        }
    }
}

/// Returns the PID of the currently running DWM in this session if it matches
/// the published capture record (for example from an earlier `-c` or crashed run).
pub fn current_patched_pid(dwm_exe: &str) -> Option<u32> {
    let name = value_name().ok()?;
    let mut data = [0u8; SIZE];
    let mut size = SIZE as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            KEY,
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_BINARY | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() || size != SIZE as u32 {
        return None;
    }
    let recorded_pid = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let recorded_created = u64::from_le_bytes(data[4..12].try_into().ok()?);

    let _ = shader_patcher::winapi::obtain_debug_privileges();
    let live_pid = shader_patcher::winapi::pid_by_name(dwm_exe).ok()?;
    if live_pid != recorded_pid {
        return None;
    }
    let live_created = unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, live_pid).ok()?;
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        let times = GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user);
        let _ = CloseHandle(process);
        times.ok()?;
        (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
    };
    (live_created == recorded_created).then_some(live_pid)
}

pub fn clear(pid: u32) -> Result<()> {
    let name = value_name()?;
    let name = PCWSTR(name.as_ptr());
    unsafe {
        let mut data = [0u8; SIZE];
        let mut size = SIZE as u32;
        let status = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            KEY,
            name,
            RRF_RT_REG_BINARY | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        );
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status.ok()?;
        if size != SIZE as u32 || data[..4] != pid.to_le_bytes() {
            // Do not remove a record for a different compositor.
            return Ok(());
        }
        let mut key = HKEY::default();
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            KEY,
            None,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            &mut key,
        )
        .ok()?;
        let key = Key(key);
        let status = RegDeleteValueW(key.0, name);
        if status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            status.ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::record;

    #[test]
    fn wire_layout_is_stable() {
        assert_eq!(
            record(0x1234, 0x0102_0304_0506_0708, 2.2, 1.0),
            [
                0x34, 0x12, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1, 0xcd, 0xcc, 0x0c, 0x40, 0, 0, 0x80, 0x3f
            ]
        );
    }
}
