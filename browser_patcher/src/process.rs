//! Access to running browser processes.

use std::{
    ffi::c_void,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf, Prefix},
    time::{Duration, Instant},
};

use memchr::memmem;
use windows::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, WPARAM},
    Storage::FileSystem::GetDriveTypeW,
    System::{
        Diagnostics::{
            Debug::{
                CONTEXT, CONTEXT_CONTROL_AMD64, FlushInstructionCache, GetThreadContext,
                ReadProcessMemory, WriteProcessMemory,
            },
            ToolHelp::{
                CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW,
                PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPMODULE,
                TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
            },
        },
        Memory::{
            MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ,
            PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_PROTECTION_FLAGS, PAGE_READWRITE,
            VirtualProtectEx, VirtualQueryEx,
        },
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{
            GetCurrentProcessId, GetProcessTimes, OpenProcess, OpenThread, PROCESS_ACCESS_RIGHTS,
            PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SUSPEND_RESUME,
            PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE, THREAD_GET_CONTEXT,
            THREAD_QUERY_INFORMATION,
        },
    },
    UI::WindowsAndMessaging::{
        FindWindowExW, GetWindowThreadProcessId, HWND_MESSAGE, SMTO_ABORTIFHUNG,
        SendMessageTimeoutW, SendNotifyMessageW, WM_DISPLAYCHANGE,
    },
};
use windows::core::PCWSTR;

use crate::{
    Error, Result,
    analysis::{GAMUT_LEN, SRGB_GAMUT, TRANSFER_LEN, Transfer},
    patch::Memory,
};

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(process: *mut c_void) -> i32;
    fn NtResumeProcess(process: *mut c_void) -> i32;
    fn NtQueryInformationProcess(
        process: *mut c_void,
        class: u32,
        buffer: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
}

const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_RAMDISK: u32 = 6;
/// How long [`refresh_displays`] waits for answers, for all windows together
/// and for one of them.
const REFRESH_BUDGET: Duration = Duration::from_secs(2);
const REFRESH_WINDOW_MS: u32 = 500;
const SCAN_CHUNK: usize = 4 * 1024 * 1024;
/// A color space as Skia stores it: transfer function, then gamut.
const PAIR: usize = TRANSFER_LEN + GAMUT_LEN;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

/// IDs, parent IDs and executable names of all running processes.
pub fn list_processes() -> Result<Vec<(u32, u32, String)>> {
    let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut found = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while more.is_ok() {
        found.push((
            entry.th32ProcessID,
            entry.th32ParentProcessID,
            wide_to_string(&entry.szExeFile),
        ));
        more = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    Ok(found)
}

fn session_of(pid: u32) -> Option<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(pid, &mut session) }
        .ok()
        .map(|()| session)
}

/// The session of this app. Every logged-in user has one.
pub fn own_session() -> Result<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }?;
    Ok(session)
}

/// Session and start time of a process, if they can be read.
///
/// Windows gives the ID of a process that ended to a later one. The start
/// time tells the two apart.
pub fn identity(pid: u32) -> Option<(u32, u64)> {
    let session = session_of(pid)?;
    let process = Process::open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;

    Some((session, process.created().ok()?))
}

/// Whether the path is a plain path on a drive of this computer, like
/// `C:\Program Files\...`. Network shares and device paths are not.
pub fn is_local_file(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return false;
    };
    if !path.has_root() {
        return false;
    }

    let root: Vec<u16> = Path::new(&format!("{}:\\", char::from(letter)))
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let kind = unsafe { GetDriveTypeW(PCWSTR::from_raw(root.as_ptr())) };
    matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK)
}

pub struct Module {
    pub base: u64,
    pub path: PathBuf,
}

/// Finds a loaded module by file name.
pub fn find_module(pid: u32, name: &str) -> Result<Module> {
    let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid) }?);
    let mut entry = MODULEENTRY32W {
        dwSize: size_of::<MODULEENTRY32W>() as u32,
        ..Default::default()
    };

    let mut more = unsafe { Module32FirstW(snapshot.0, &mut entry) };
    while more.is_ok() {
        if wide_to_string(&entry.szModule).eq_ignore_ascii_case(name) {
            return Ok(Module {
                base: entry.modBaseAddr as u64,
                path: wide_to_string(&entry.szExePath).into(),
            });
        }
        more = unsafe { Module32NextW(snapshot.0, &mut entry) };
    }
    Err(Error::ModuleNotLoaded(name.into()))
}

pub fn command_line(pid: u32) -> Result<String> {
    let process = Process::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;

    let mut needed = 0;
    let query = |buffer: *mut c_void, len: u32, needed: &mut u32| unsafe {
        NtQueryInformationProcess(
            process.handle.0.0,
            PROCESS_COMMAND_LINE_INFORMATION,
            buffer,
            len,
            needed,
        )
    };
    query(std::ptr::null_mut(), 0, &mut needed);

    // The buffer starts with a UNICODE_STRING { u16 len, u16 max, *u16 } that
    // points behind itself; u64 elements keep it aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(2)];
    let size = (buffer.len() * 8) as u32;
    let status = query(buffer.as_mut_ptr().cast(), size, &mut needed);
    if status < 0 {
        return Err(Error::NtApi(status));
    }

    let bytes: Vec<u8> = buffer.iter().flat_map(|word| word.to_le_bytes()).collect();
    let len = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let start = (buffer[1] as usize).wrapping_sub(buffer.as_ptr() as usize);
    let text = start
        .checked_add(len)
        .and_then(|end| bytes.get(start..end))
        .ok_or_else(|| Error::Mismatch("command line".into()))?;
    let wide: Vec<u16> = text
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Ok(String::from_utf16_lossy(&wide))
}

pub struct Process {
    pid: u32,
    handle: OwnedHandle,
}

/// `CONTEXT` has to be aligned to 16 bytes.
#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

/// Makes the browser process read the display settings again, as after a
/// change of resolution. Returns the number of windows that took the message.
///
/// The window Chromium listens with takes no part in broadcasts, so every
/// window of the process gets the message, also those without a desktop.
///
/// A browser answers within milliseconds. One that does not must not hold up
/// the others: once the time is used up, the remaining windows get the
/// message without a wait for their answer.
pub fn refresh_displays(pid: u32) -> usize {
    let deadline = Instant::now() + REFRESH_BUDGET;
    let mut delivered = 0;

    for parent in [None, Some(HWND_MESSAGE)] {
        let mut window = None;
        // The limit is for a window list that changes while it is read.
        for _ in 0..100_000 {
            let Ok(next) = (unsafe { FindWindowExW(parent, window, None, None) }) else {
                break;
            };
            if next.is_invalid() {
                break;
            }
            window = Some(next);

            let mut owner = 0;
            unsafe { GetWindowThreadProcessId(next, Some(&mut owner)) };
            if owner == pid && send_display_change(next, deadline) {
                delivered += 1;
            }
        }
    }
    delivered
}

fn send_display_change(window: HWND, deadline: Instant) -> bool {
    let left = deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u32;
    if left == 0 {
        return unsafe { SendNotifyMessageW(window, WM_DISPLAYCHANGE, WPARAM(0), LPARAM(0)) }
            .is_ok();
    }

    let sent = unsafe {
        SendMessageTimeoutW(
            window,
            WM_DISPLAYCHANGE,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            left.min(REFRESH_WINDOW_MS),
            None,
        )
    };
    sent.0 != 0
}

/// Resumes the process when dropped, so that no error can leave it frozen.
pub struct Suspended<'a>(&'a Process);

impl Drop for Suspended<'_> {
    fn drop(&mut self) {
        let status = unsafe { NtResumeProcess(self.0.handle.0.0) };
        if status < 0 {
            tracing::error!("Failed to resume the browser process: {status:#X}");
        }
    }
}

impl Process {
    pub fn created(&self) -> Result<u64> {
        let mut created = FILETIME::default();
        let mut unused = [FILETIME::default(); 3];
        let [exited, kernel, user] = &mut unused;
        unsafe { GetProcessTimes(self.handle.0, &mut created, exited, kernel, user) }?;
        Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Result<Self> {
        let handle = OwnedHandle(unsafe { OpenProcess(access, false, pid) }?);
        Ok(Self { pid, handle })
    }

    /// Whether a thread is executing code in one of these address ranges.
    /// Only reliable while the process is suspended.
    pub fn is_executing(&self, ranges: &[(u64, u64)]) -> Result<bool> {
        let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }?);
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };

        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) };
        while more.is_ok() {
            if entry.th32OwnerProcessID == self.pid {
                let access = THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION;
                let thread = OwnedHandle(unsafe { OpenThread(access, false, entry.th32ThreadID) }?);

                let mut context = AlignedContext(CONTEXT {
                    ContextFlags: CONTEXT_CONTROL_AMD64,
                    ..Default::default()
                });
                unsafe { GetThreadContext(thread.0, &mut context.0) }?;

                let rip = context.0.Rip;
                if ranges
                    .iter()
                    .any(|(start, end)| (*start..*end).contains(&rip))
                {
                    return Ok(true);
                }
            }
            more = unsafe { Thread32Next(snapshot.0, &mut entry) };
        }
        Ok(false)
    }

    pub fn open_for_patching(pid: u32) -> Result<Self> {
        Self::open(
            pid,
            PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_READ
                | PROCESS_VM_WRITE
                | PROCESS_SUSPEND_RESUME,
        )
    }

    pub fn suspend(&self) -> Result<Suspended<'_>> {
        match unsafe { NtSuspendProcess(self.handle.0.0) } {
            status if status < 0 => Err(Error::NtApi(status)),
            _ => Ok(Suspended(self)),
        }
    }

    pub fn flush_code(&self) -> Result<()> {
        Ok(unsafe { FlushInstructionCache(self.handle.0, None, 0) }?)
    }

    fn query(&self, address: u64) -> Option<MEMORY_BASIC_INFORMATION> {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        let len = unsafe {
            VirtualQueryEx(
                self.handle.0,
                Some(address as *const c_void),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        (len != 0).then_some(info)
    }

    pub fn open_for_reading(pid: u32) -> Result<Self> {
        Self::open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)
    }

    /// Calls `visit` with the address and the transfer function of every
    /// BT.709 color space in private writable memory.
    ///
    /// Skia keeps the transfer function and the gamut of a color space next to
    /// each other. Only this complete pair is matched, so other data is not
    /// taken for a color space.
    pub fn for_each_color_space(&self, mut visit: impl FnMut(u64, &[u8])) {
        let finder = memmem::Finder::new(&SRGB_GAMUT);
        let mut buffer = vec![0u8; SCAN_CHUNK];
        let mut address = 0u64;

        while let Some(region) = self.query(address) {
            let base = region.BaseAddress as u64;
            let end = base + region.RegionSize as u64;
            if end <= address {
                break;
            }
            address = end;

            let writable = region.Protect == PAGE_READWRITE;
            if region.State != MEM_COMMIT || region.Type != MEM_PRIVATE || !writable {
                continue;
            }

            scan_region(
                base,
                end,
                &finder,
                &mut buffer,
                |at, slice| self.read(at, slice).is_ok(),
                &mut visit,
            );
        }
    }

    /// Switches color spaces that were created before the patch to `target`.
    pub fn update_color_spaces(&self, stale: &[Transfer], target: &Transfer) -> Result<usize> {
        if stale.is_empty() {
            return Ok(0);
        }

        let mut found = Vec::new();
        self.for_each_color_space(|address, transfer| {
            if stale.iter().any(|old| transfer == &old[..]) {
                found.push(address);
            }
        });
        if found.is_empty() {
            return Ok(0);
        }

        // The search is slow and runs next to the browser, which may have
        // reused the memory since. Suspended, a second look is reliable.
        let _suspended = self.suspend()?;
        let mut updated = 0;
        for address in found {
            let mut pair = [0; PAIR];
            if self.read(address, &mut pair).is_ok()
                && pair[TRANSFER_LEN..] == SRGB_GAMUT
                && stale.iter().any(|old| pair[..TRANSFER_LEN] == old[..])
            {
                self.write(address, target)?;
                updated += 1;
            }
        }
        Ok(updated)
    }
}

fn visit_pairs(
    finder: &memmem::Finder<'_>,
    base: u64,
    bytes: &[u8],
    visit: &mut impl FnMut(u64, &[u8]),
) {
    for gamut in finder.find_iter(bytes) {
        if let Some(at) = gamut.checked_sub(TRANSFER_LEN) {
            visit(base + at as u64, &bytes[at..gamut]);
        }
    }
}

/// Scans `[base, end)` in chunks the size of `buffer`, falling back to 4 KiB
/// pages when a page inside a chunk was freed while the live process ran.
fn scan_region(
    base: u64,
    end: u64,
    finder: &memmem::Finder<'_>,
    buffer: &mut [u8],
    mut read: impl FnMut(u64, &mut [u8]) -> bool,
    visit: &mut impl FnMut(u64, &[u8]),
) {
    const PAGE: usize = 4096;
    let chunk_max = buffer.len();
    let mut start = base;

    while start < end {
        let len = chunk_max.min((end - start) as usize);
        if read(start, &mut buffer[..len]) {
            visit_pairs(finder, start, &buffer[..len], visit);
        } else {
            let chunk_end = start + len as u64;
            let mut page_buf = [0u8; PAGE + PAIR - 1];
            let mut carry = 0usize;
            let mut page = start;
            while page < chunk_end {
                let to_page_boundary = PAGE - (page as usize & (PAGE - 1));
                let step = to_page_boundary.min((chunk_end - page) as usize);
                if read(page, &mut page_buf[carry..carry + step]) {
                    let total = carry + step;
                    visit_pairs(finder, page - carry as u64, &page_buf[..total], visit);
                    let next_carry = (PAIR - 1).min(total);
                    page_buf.copy_within(total - next_carry..total, 0);
                    carry = next_carry;
                } else {
                    carry = 0;
                }
                page += step as u64;
            }
        }
        if start + len as u64 >= end {
            break;
        }
        // Overlap, so that a pair on the border is seen in one piece.
        start += (len - (PAIR - 1)) as u64;
    }
}

impl Memory for Process {
    fn read(&self, address: u64, buffer: &mut [u8]) -> Result<()> {
        // Fails unless everything could be read.
        Ok(unsafe {
            ReadProcessMemory(
                self.handle.0,
                address as *const c_void,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                None,
            )
        }?)
    }

    fn write(&self, address: u64, data: &[u8]) -> Result<()> {
        let target = address as *mut c_void;
        let info = self
            .query(address)
            .ok_or_else(|| Error::Mismatch("memory map".into()))?;

        const EXECUTABLE: PAGE_PROTECTION_FLAGS = PAGE_PROTECTION_FLAGS(
            PAGE_EXECUTE.0
                | PAGE_EXECUTE_READ.0
                | PAGE_EXECUTE_READWRITE.0
                | PAGE_EXECUTE_WRITECOPY.0,
        );
        let wanted = if info.Protect.0 & EXECUTABLE.0 != 0 {
            PAGE_EXECUTE_READWRITE
        } else {
            PAGE_READWRITE
        };

        let mut old = PAGE_PROTECTION_FLAGS(0);
        let changed = info.Protect != wanted;
        if changed {
            unsafe { VirtualProtectEx(self.handle.0, target, data.len(), wanted, &mut old) }?;
        }

        let result = unsafe {
            WriteProcessMemory(
                self.handle.0,
                target,
                data.as_ptr().cast(),
                data.len(),
                None,
            )
        };

        if changed {
            let mut ignored = PAGE_PROTECTION_FLAGS(0);
            unsafe { VirtualProtectEx(self.handle.0, target, data.len(), old, &mut ignored) }?;
        }
        Ok(result?)
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn tells_processes_with_the_same_id_apart() {
        let own = identity(std::process::id()).unwrap();
        assert_eq!(own.0, own_session().unwrap());
        assert_eq!(identity(std::process::id()), Some(own), "stays the same");

        let mut child = Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let other = identity(child.id()).unwrap();
        assert_eq!(other.0, own.0, "same session");
        assert!(other.1 > own.1, "started later");
        child.kill().unwrap();
        child.wait().unwrap();

        // No process has this ID: IDs are multiples of four.
        assert_eq!(identity(0xFFFF_FFF3), None);
    }

    #[test]
    fn only_plain_paths_on_local_drives_are_local() {
        let system = std::env::var("SystemRoot").unwrap();
        assert!(is_local_file(
            Path::new(&system).join("explorer.exe").as_path()
        ));

        for path in [
            r"\\server\share\chrome.dll",
            r"\\?\C:\Windows\explorer.exe",
            r"\\.\PhysicalDrive0",
            r"\\?\UNC\server\share\chrome.dll",
            r"C:chrome.dll",
            r"chrome.dll",
            r"\Windows\explorer.exe",
            "",
        ] {
            assert!(!is_local_file(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn freed_page_inside_a_chunk_does_not_hide_remaining_color_spaces() {
        use crate::analysis::SRGB_TRANSFER;

        let mut memory = vec![0u8; 4 * 4096];
        let put_pair = |mem: &mut [u8], at: usize| {
            mem[at..at + TRANSFER_LEN].copy_from_slice(&SRGB_TRANSFER);
            mem[at + TRANSFER_LEN..at + PAIR].copy_from_slice(&SRGB_GAMUT);
        };
        // Before the freed page (page 0), straddling pages 2..3, and near the end of page 3.
        let expected = [128usize, 3 * 4096 - 20, 4 * 4096 - PAIR];
        for at in expected {
            put_pair(&mut memory, at);
        }
        // Also place a pair inside page 1, which will simulate a freed page.
        put_pair(&mut memory, 4096 + 64);

        // Use a 2-page chunk buffer so the second chunk starts unaligned (overlap = PAIR - 1)
        // and still aligns its fallback steps to real 4 KiB page boundaries.
        let finder = memmem::Finder::new(&SRGB_GAMUT);
        let mut buffer = vec![0u8; 2 * 4096];
        let base = 0x1000_0000u64;
        // Free page 2 (inside the second, unaligned chunk).
        let freed_start = base + 2 * 4096;
        let freed_end = freed_start + 4096;

        // Place expected pairs in page 0, page 1, and page 3; and one inside freed page 2.
        memory.fill(0);
        let expected = [128usize, 4096 + 200, 3 * 4096 + 100, 4 * 4096 - PAIR];
        for at in expected {
            put_pair(&mut memory, at);
        }
        put_pair(&mut memory, 2 * 4096 + 64);

        let mut found = Vec::new();
        scan_region(
            base,
            base + memory.len() as u64,
            &finder,
            &mut buffer,
            |at, out| {
                let end = at + out.len() as u64;
                if at < freed_end && end > freed_start {
                    return false;
                }
                let offset = (at - base) as usize;
                out.copy_from_slice(&memory[offset..offset + out.len()]);
                true
            },
            &mut |at, transfer| {
                assert_eq!(transfer, SRGB_TRANSFER);
                found.push((at - base) as usize);
            },
        );
        assert_eq!(found, expected);
    }
}
