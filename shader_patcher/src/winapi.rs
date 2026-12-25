#[link(name = "ntdll")]
unsafe extern "system" {
    pub unsafe fn NtSuspendProcess(ProcessHandle: *mut std::ffi::c_void) -> std::ffi::c_long;
    pub unsafe fn NtResumeProcess(ProcessHandle: *mut std::ffi::c_void) -> std::ffi::c_long;
}

use std::{
    thread::sleep,
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{FILETIME, HANDLE},
    System::{
        Memory::{PAGE_PROTECTION_FLAGS, PAGE_READONLY, VirtualProtectEx},
        RemoteDesktop::ProcessIdToSessionId,
        Threading::GetProcessTimes,
    },
};
use winsafe::{
    DisabPriv, GetCurrentProcessId, GetSystemDirectory, HPROCESS, HPROCESSLIST,
    LUID_AND_ATTRIBUTES, LookupPrivilegeValue, MEMORY_BASIC_INFORMATION, TOKEN_PRIVILEGES,
    co::{PROCESS, PROCESS_NAME, SE_PRIV, SE_PRIV_ATTR, TH32CS, TOKEN},
    guard::CloseHandleGuard,
};

use crate::error::{Error, Result};

/// How long a restarted process may take to appear and to load its modules,
/// both together.
pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
/// A new process has to be caught as early as possible, so there is no pause
/// between two looks at first. Later one core should not stay busy for it.
const BUSY_WAIT: Duration = Duration::from_secs(2);

pub fn suspend_process(hprocess: &HPROCESS) -> Result<()> {
    match unsafe { NtSuspendProcess(hprocess.ptr()) } {
        0 => Ok(()),
        ntstatus => Err(Error::NtApi(ntstatus)),
    }
}

pub fn resume_process(hprocess: &HPROCESS) -> Result<()> {
    match unsafe { NtResumeProcess(hprocess.ptr()) } {
        0 => Ok(()),
        ntstatus => Err(Error::NtApi(ntstatus)),
    }
}

pub fn obtain_debug_privileges() -> Result<()> {
    let this_proc = HPROCESS::GetCurrentProcess();
    let htoken = this_proc.OpenProcessToken(TOKEN::ADJUST_PRIVILEGES | TOKEN::QUERY)?;
    let privelege = LUID_AND_ATTRIBUTES::new(
        LookupPrivilegeValue(None, SE_PRIV::DEBUG_NAME)?,
        SE_PRIV_ATTR::ENABLED,
    );
    let privs = TOKEN_PRIVILEGES::new(&[privelege])?;
    Ok(htoken.AdjustTokenPrivileges(DisabPriv::Privs(&privs))?)
}

/// Repeats `attempt` until it succeeds, and gives up with its last error
/// after `timeout`. Also returns how many attempts it took.
pub(crate) fn retry<T>(timeout: Duration, attempt: impl FnMut() -> Result<T>) -> Result<(T, u32)> {
    retry_until(Instant::now() + timeout, attempt)
}

/// Like [`retry`], for waits that share one time limit. There is always at
/// least one attempt.
pub(crate) fn retry_until<T>(
    deadline: Instant,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<(T, u32)> {
    let start = Instant::now();
    let mut attempts = 0;

    loop {
        attempts += 1;
        match attempt() {
            Ok(value) => return Ok((value, attempts)),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) if start.elapsed() >= BUSY_WAIT => sleep(Duration::from_millis(5)),
            Err(_) => (),
        }
    }
}

fn session_of(pid: u32) -> Option<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(pid, &mut session) }
        .ok()
        .map(|()| session)
}

fn image_path(pid: u32) -> Option<String> {
    HPROCESS::OpenProcess(PROCESS::QUERY_LIMITED_INFORMATION, false, pid)
        .ok()?
        .QueryFullProcessImageName(PROCESS_NAME::WIN32)
        .ok()
}

/// Full path of a file in the system folder, like `dwm.exe`.
pub fn system_path(file: &str) -> Result<String> {
    Ok(format!("{}\\{}", GetSystemDirectory()?, file))
}

/// Finds a process in the session of the caller, other than `except`.
///
/// `name` is the name of its executable, or the full path of it. With a path,
/// another program that only has the same name is not found.
///
/// Every logged-in user has processes like `dwm.exe` of their own, and those
/// of other users have to be left alone. A process whose session cannot be
/// read may be one of them, so it is not found either. Reading it can need
/// [`obtain_debug_privileges`].
fn find_pid(name: &str, except: Option<u32>) -> Result<u32> {
    let own_session =
        session_of(GetCurrentProcessId()).ok_or_else(|| Error::ProcessNotFound(name.into()))?;
    let (file, path) = match name.rsplit_once(['\\', '/']) {
        Some((_, file)) => (file, Some(name)),
        None => (name, None),
    };

    for mp in HPROCESSLIST::CreateToolhelp32Snapshot(TH32CS::SNAPPROCESS, None)?.iter_processes() {
        let Ok(p) = mp else { continue };
        let pid = p.th32ProcessID;

        if !p.szExeFile().eq_ignore_ascii_case(file) || Some(pid) == except {
            continue;
        }
        if session_of(pid) != Some(own_session) {
            continue;
        }
        if let Some(path) = path
            && !image_path(pid).is_some_and(|image| image.eq_ignore_ascii_case(path))
        {
            continue;
        }
        return Ok(pid);
    }

    Err(Error::ProcessNotFound(name.into()))
}

pub fn wait_pid_by_name(name: &str) -> Result<u32> {
    Ok(retry(WAIT_TIMEOUT, || pid_by_name(name))?.0)
}

/// Waits for a process that is not `old_pid`, which has ended or is about to.
pub fn wait_new_pid_by_name(name: &str, old_pid: u32) -> Result<u32> {
    wait_new_pid_until(name, old_pid, Instant::now() + WAIT_TIMEOUT)
}

pub(crate) fn wait_new_pid_until(name: &str, old_pid: u32, deadline: Instant) -> Result<u32> {
    Ok(retry_until(deadline, || find_pid(name, Some(old_pid)))?.0)
}

pub fn pid_by_name(name: &str) -> Result<u32> {
    find_pid(name, None)
}

pub fn kill_process_by_name(name: &str) -> Result<u32> {
    Ok(kill_process_holding_handle(name)?.0)
}

/// Keeps the handle open so Windows cannot reuse the killed PID before its
/// replacement has been found.
pub(crate) fn kill_process_holding_handle(name: &str) -> Result<(u32, CloseHandleGuard<HPROCESS>)> {
    let pid = pid_by_name(name)?;
    let process = HPROCESS::OpenProcess(PROCESS::TERMINATE, false, pid)?;
    process.TerminateProcess(0)?;
    Ok((pid, process))
}

pub(crate) fn process_created(hprocess: &HPROCESS) -> Result<u64> {
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    unsafe {
        GetProcessTimes(
            HANDLE(hprocess.ptr()),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

pub fn wait_module_by_name_and_pid(name: &str, pid: u32) -> Result<(*mut std::ffi::c_void, u32)> {
    Ok(wait_module_fresh(name, pid, Instant::now() + WAIT_TIMEOUT)?.0)
}

/// Like [`wait_module_by_name_and_pid`], and tells whether the process was
/// seen without the module first. If not, the module was loaded at some
/// unknown earlier time.
///
/// Only a module list that could be read and did not have the module counts.
/// Reading the list of a process that runs for long fails now and then.
pub(crate) fn wait_module_fresh(
    name: &str,
    pid: u32,
    deadline: Instant,
) -> Result<((*mut std::ffi::c_void, u32), bool)> {
    let mut seen_without = false;
    let (module, _) = retry_until(deadline, || {
        module_by_name_and_pid(name, pid)
            .inspect_err(|error| seen_without |= matches!(error, Error::ModuleNotFound(..)))
    })?;
    Ok((module, seen_without))
}

pub fn module_by_name_and_pid(name: &str, pid: u32) -> Result<(*mut std::ffi::c_void, u32)> {
    let mut snap = HPROCESSLIST::CreateToolhelp32Snapshot(TH32CS::SNAPMODULE, Some(pid))?;
    for mm in snap.iter_modules() {
        // A list that ends with an error says nothing about the module.
        let m = mm?;
        if m.szModule() == name {
            return Ok((m.modBaseAddr, m.modBaseSize));
        }
    }

    Err(Error::ModuleNotFound(name.into(), pid))
}

pub fn set_memprotect(
    hprocess: &HPROCESS,
    mbi: &MEMORY_BASIC_INFORMATION,
    new_protect: PAGE_PROTECTION_FLAGS,
) -> Result<PAGE_PROTECTION_FLAGS> {
    let mut old_protect = PAGE_READONLY;

    unsafe {
        VirtualProtectEx(
            HANDLE(hprocess.ptr()),
            mbi.BaseAddress,
            mbi.RegionSize,
            new_protect,
            &mut old_protect,
        )
    }?;

    Ok(old_protect)
}

/// Lets a thread wait for the end of a process.
pub struct ExitWaiter {
    pid: u32,
    hprocess: CloseHandleGuard<HPROCESS>,
}

impl ExitWaiter {
    pub fn open(pid: u32) -> Result<Self> {
        Ok(Self {
            pid,
            hprocess: HPROCESS::OpenProcess(PROCESS::SYNCHRONIZE, false, pid)?,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Returns when the process has ended.
    pub fn wait(self) -> Result<()> {
        self.hprocess.WaitForSingleObject(None)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    fn own_name() -> String {
        let exe = std::env::current_exe().unwrap();
        exe.file_name().unwrap().to_str().unwrap().to_owned()
    }

    #[test]
    fn finds_a_process_and_skips_the_old_one() {
        let (name, own_pid) = (own_name(), std::process::id());

        assert_eq!(pid_by_name(&name).unwrap(), own_pid);
        assert!(matches!(
            find_pid(&name, Some(own_pid)),
            Err(Error::ProcessNotFound(_))
        ));
        assert!(pid_by_name("no such process.exe").is_err());
    }

    #[test]
    fn a_path_finds_only_that_executable() {
        let own_pid = std::process::id();
        let path = std::env::current_exe().unwrap();
        let path = path.to_str().unwrap();

        assert_eq!(pid_by_name(path).unwrap(), own_pid);
        assert_eq!(pid_by_name(&path.to_uppercase()).unwrap(), own_pid);

        // The same name in another folder is another program.
        let elsewhere = system_path(&own_name()).unwrap();
        assert!(matches!(
            pid_by_name(&elsewhere),
            Err(Error::ProcessNotFound(_))
        ));
    }

    #[test]
    fn a_module_counts_as_fresh_only_if_it_was_seen_missing() {
        let pid = std::process::id();
        let soon = || Instant::now() + Duration::from_secs(5);

        // Loaded long ago.
        let (module, fresh) = wait_module_fresh("ntdll.dll", pid, soon()).unwrap();
        assert!(!module.0.is_null() && module.1 > 0);
        assert!(!fresh);

        // A list that can be read and has no such module.
        assert!(matches!(
            module_by_name_and_pid("no such module.dll", pid),
            Err(Error::ModuleNotFound(..))
        ));
        let missing = wait_module_fresh("no such module.dll", pid, Instant::now());
        assert!(matches!(missing, Err(Error::ModuleNotFound(..))));

        // A list that cannot be read is no sign of a new process.
        let (mut left, mut seen_without) = (3, false);
        let result = retry_until(soon(), || {
            left -= 1;
            let look = if left == 0 {
                Ok(())
            } else {
                Err(Error::AddressBeyondModule)
            };
            look.inspect_err(|error| seen_without |= matches!(error, Error::ModuleNotFound(..)))
        });
        assert!(result.is_ok() && !seen_without);
    }

    #[test]
    fn waiting_ends_with_the_last_error() {
        let start = Instant::now();
        let result = retry(Duration::from_millis(200), || {
            find_pid("no such process.exe", None)
        });

        assert!(matches!(result, Err(Error::ProcessNotFound(_))));
        assert!(start.elapsed() >= Duration::from_millis(200));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn waiting_counts_the_attempts() {
        let mut left = 3;
        let result = retry(Duration::from_secs(5), || {
            left -= 1;
            match left {
                0 => Ok("done"),
                _ => Err(Error::AddressBeyondModule),
            }
        });
        assert_eq!(result.unwrap(), ("done", 3));
    }

    #[test]
    fn notices_the_end_of_a_process() {
        let mut child = Command::new("cmd")
            .args(["/c", "ping -n 2 127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let waiter = ExitWaiter::open(child.id()).unwrap();
        assert_eq!(waiter.pid(), child.id());
        assert!(child.try_wait().unwrap().is_none(), "ended too early");

        std::thread::spawn(move || waiter.wait().unwrap())
            .join()
            .unwrap();
        assert!(child.try_wait().unwrap().is_some());
    }
}
