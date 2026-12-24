use std::{
    mem::MaybeUninit,
    sync::{OnceLock, mpsc::Sender},
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::{
            CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageA, FindWindowW,
            GetMessageA, RegisterClassW, RegisterWindowMessageW, SMTO_ABORTIFHUNG,
            SendMessageTimeoutW, TranslateMessage, WM_DISPLAYCHANGE, WNDCLASS_STYLES, WNDCLASSW,
            WS_EX_LTRREADING, WS_OVERLAPPEDWINDOW,
        },
    },
    core::{PCWSTR, w},
};

use crate::tray::Event;

static TX: OnceLock<Sender<Event>> = OnceLock::new();

const CLASS_NAME: PCWSTR = w!("dwm_eotf_listener");
const WINDOW_NAME: &str = "dwm_eotf_listener_window";
/// What the window answers to a restore request that it took.
const RESTORE_TAKEN: isize = 0x6477_6D65;

/// The message of `dwm_eotf_rs restore` to a running tray app.
fn restore_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("dwm_eotf_rs.restore")) })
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
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Asks the tray app of this session to switch to sRGB, which restores DWM
/// and the web browsers. `false` if none is running or it did not answer.
///
/// The tray app does that after this returns.
pub fn request_restore() -> bool {
    request_restore_from(WINDOW_NAME)
}

fn wide(text: &str) -> Vec<u16> {
    // PCWSTR needs the terminating zero.
    text.encode_utf16().chain([0]).collect()
}

fn request_restore_from(window_name: &str) -> bool {
    let window_name = wide(window_name);
    let found = unsafe { FindWindowW(CLASS_NAME, PCWSTR::from_raw(window_name.as_ptr())) };
    let Ok(window) = found else {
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

pub fn run_watcher_window(tx: Sender<Event>) {
    run_window(tx, WINDOW_NAME)
}

fn run_window(tx: Sender<Event>, window_name: &str) {
    let window_name = wide(window_name);
    TX.set(tx).unwrap();
    // Registered before the first message can arrive.
    restore_message();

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
    fn a_restore_request_reaches_the_tray_app() {
        // A name of its own, so that a tray app that really runs is left alone.
        let name = format!("dwm_eotf_listener_test_{}", std::process::id());
        assert!(!request_restore_from(&name), "nothing runs yet");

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
    }
}
