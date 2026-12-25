use std::{
    mem::MaybeUninit,
    sync::{OnceLock, mpsc::Sender},
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM},
        System::Threading::{
            OpenMutexW, OpenProcess, PROCESS_SYNCHRONIZE, SYNCHRONIZATION_ACCESS_RIGHTS,
            WaitForSingleObject,
        },
        UI::WindowsAndMessaging::{
            CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageA, FindWindowW,
            GetMessageA, GetWindowThreadProcessId, RegisterClassW, RegisterWindowMessageW,
            SMTO_ABORTIFHUNG, SendMessageTimeoutW, TranslateMessage, WM_DISPLAYCHANGE,
            WNDCLASS_STYLES, WNDCLASSW, WS_EX_LTRREADING, WS_OVERLAPPEDWINDOW,
        },
    },
    core::{PCWSTR, w},
};

use crate::tray::{Event, single_instance_mutex_name};

static TX: OnceLock<Sender<Event>> = OnceLock::new();

const CLASS_NAME: PCWSTR = w!("dwm_eotf_listener");
const WINDOW_NAME: &str = "dwm_eotf_listener_window";
/// What the window answers to a restore request that it took.
const RESTORE_TAKEN: isize = 0x6477_6D65;
/// What the window answers to an exit request that it took.
const EXIT_TAKEN: isize = 0x6477_6D78;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExitOutcome {
    /// No running tray instance was found in this session.
    NotRunning,
    /// A running tray instance accepted the exit request and terminated.
    Exited,
    /// A tray instance is running, but did not answer (for example an older
    /// build) or did not exit within the timeout.
    Busy,
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The message of `windows-hdr-gamma restore` to a running tray app.
fn restore_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("dwm_eotf_rs.restore")) })
}

/// The message of `windows-hdr-gamma quit` to a running tray app.
fn exit_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("dwm_eotf_rs.exit")) })
}

#[allow(unused)]
unsafe extern "system" fn winproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DISPLAYCHANGE {
        if let Some(tx) = TX.get() {
            let _ = tx.send(Event::DisplayChange);
        }
        return LRESULT(0);
    }
    if msg == restore_message() && msg != 0 {
        let taken = TX.get().is_some_and(|tx| tx.send(Event::Restore).is_ok());
        return LRESULT(if taken { RESTORE_TAKEN } else { 0 });
    }
    if msg == exit_message() && msg != 0 {
        let taken = TX.get().is_some_and(|tx| tx.send(Event::Exit).is_ok());
        return LRESULT(if taken { EXIT_TAKEN } else { 0 });
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Asks the tray app of this session to switch to sRGB, which restores DWM
/// and the web browsers. `false` if none is running or it did not answer.
///
/// The tray app does that after this returns.
pub fn request_restore() -> bool {
    request_restore_from(WINDOW_NAME)
}

/// Asks the tray app of this session to exit cleanly and waits up to
/// `wait_timeout` for its process to terminate.
pub fn request_exit(wait_timeout: Duration) -> ExitOutcome {
    let mutex_name = single_instance_mutex_name().ok();
    request_exit_from(WINDOW_NAME, mutex_name.as_deref(), wait_timeout)
}

fn wide(text: &str) -> Vec<u16> {
    // PCWSTR needs the terminating zero.
    text.encode_utf16().chain([0]).collect()
}

fn find_listener(window_name: &str) -> Option<HWND> {
    let window_name = wide(window_name);
    unsafe { FindWindowW(CLASS_NAME, PCWSTR::from_raw(window_name.as_ptr())) }.ok()
}

fn is_mutex_present(name: &str) -> bool {
    let wide = wide(name);
    match unsafe {
        OpenMutexW(
            SYNCHRONIZATION_ACCESS_RIGHTS(PROCESS_SYNCHRONIZE.0),
            false,
            PCWSTR::from_raw(wide.as_ptr()),
        )
    } {
        Ok(handle) => {
            drop(OwnedHandle(handle));
            true
        }
        Err(_) => false,
    }
}

fn request_restore_from(window_name: &str) -> bool {
    let Some(window) = find_listener(window_name) else {
        return false;
    };

    let mut answer = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            window,
            restore_message(),
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            5000,
            Some(&mut answer),
        )
    };
    sent.0 != 0 && answer as isize == RESTORE_TAKEN
}

/// Sends the exit message to `window_name` and returns `(accepted, process_handle)`.
fn send_exit_to(window_name: &str) -> Option<(bool, Option<OwnedHandle>)> {
    let window = find_listener(window_name)?;
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    let process = (pid != 0)
        .then(|| {
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
                .ok()
                .map(OwnedHandle)
        })
        .flatten();

    let mut answer = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            window,
            exit_message(),
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            5000,
            Some(&mut answer),
        )
    };
    Some((sent.0 != 0 && answer as isize == EXIT_TAKEN, process))
}

fn wait_until_gone(window_name: &str, mutex_name: Option<&str>, deadline: Instant) -> bool {
    loop {
        let still_there =
            find_listener(window_name).is_some() || mutex_name.is_some_and(is_mutex_present);
        if !still_there {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn request_exit_from(
    window_name: &str,
    mutex_name: Option<&str>,
    wait_timeout: Duration,
) -> ExitOutcome {
    let deadline = Instant::now() + wait_timeout;

    // If the mutex is held while the listener window is still starting up (or
    // already tearing down), wait briefly for either the window or the exit.
    let mut sent = send_exit_to(window_name);
    if sent.is_none() {
        let Some(mutex) = mutex_name else {
            return ExitOutcome::NotRunning;
        };
        if !is_mutex_present(mutex) {
            return ExitOutcome::NotRunning;
        }
        let startup_deadline = deadline.min(Instant::now() + Duration::from_secs(3));
        while Instant::now() < startup_deadline {
            if let Some(found) = send_exit_to(window_name) {
                sent = Some(found);
                break;
            }
            if !is_mutex_present(mutex) {
                return ExitOutcome::NotRunning;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if sent.is_none() {
            return if is_mutex_present(mutex) {
                ExitOutcome::Busy
            } else {
                ExitOutcome::NotRunning
            };
        }
    }

    let Some((accepted, process)) = sent else {
        return ExitOutcome::NotRunning;
    };
    if !accepted {
        return if wait_until_gone(window_name, mutex_name, Instant::now()) {
            ExitOutcome::Exited
        } else {
            ExitOutcome::Busy
        };
    }

    if let Some(handle) = process {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u32::MAX as u128) as u32;
        let wait = unsafe { WaitForSingleObject(handle.0, remaining_ms) };
        if wait == WAIT_OBJECT_0 {
            return ExitOutcome::Exited;
        }
        return ExitOutcome::Busy;
    }

    if wait_until_gone(window_name, mutex_name, deadline) {
        ExitOutcome::Exited
    } else {
        ExitOutcome::Busy
    }
}

pub fn run_watcher_window(tx: Sender<Event>) {
    run_window(tx, WINDOW_NAME)
}

fn run_window(tx: Sender<Event>, window_name: &str) {
    let window_name = wide(window_name);
    TX.set(tx).unwrap();
    // Registered before the first message can arrive.
    restore_message();
    exit_message();

    let wnd_class = WNDCLASSW {
        style: WNDCLASS_STYLES(0),
        lpfnWndProc: Some(winproc),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };

    unsafe { RegisterClassW(&wnd_class) };

    let _ = unsafe {
        CreateWindowExW(
            WS_EX_LTRREADING,
            CLASS_NAME,
            PCWSTR::from_raw(window_name.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    };

    let mut lpmsg = MaybeUninit::uninit();

    unsafe {
        while GetMessageA(lpmsg.as_mut_ptr(), None, 0, 0).0 > 0 {
            let _ = TranslateMessage(lpmsg.as_ptr());
            DispatchMessageA(lpmsg.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    #[test]
    fn restore_and_exit_requests_reach_the_tray_app() {
        // A name of its own, so that a tray app that really runs is left alone.
        let name = format!("dwm_eotf_listener_test_{}", std::process::id());
        let mutex = format!("Local\\DwmEotfRsListenerTest_{}", std::process::id());
        assert!(!request_restore_from(&name), "nothing runs yet");
        assert_eq!(
            request_exit_from(&name, Some(&mutex), Duration::from_millis(50)),
            ExitOutcome::NotRunning
        );

        let (tx, rx) = mpsc::channel();
        let window = name.clone();
        thread::spawn(move || run_window(tx, &window));

        let start = Instant::now();
        while !request_restore_from(&name) {
            assert!(start.elapsed() < Duration::from_secs(10), "no answer");
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Event::Restore));
        assert!(rx.try_recv().is_err(), "asked once");

        let (accepted, process) = send_exit_to(&name).expect("listener window is running");
        assert!(accepted, "listener should accept exit request");
        assert!(process.is_some(), "should open owning process handle");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Event::Exit));
        assert!(rx.try_recv().is_err(), "exit asked once");
    }
}
