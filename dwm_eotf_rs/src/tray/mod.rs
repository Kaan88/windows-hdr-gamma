mod listener;
mod supervisor;

use aho_corasick::AhoCorasick;
use anyhow::Result;
use browser_patcher::{BrowserWatcher, Status};
use std::{
    mem::MaybeUninit,
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};
use tracing::{debug, error, info, warn};
use trayicon::*;
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageA, GetMessageA, TranslateMessage};

use crate::{
    args::Args,
    get_brightness_factor, kill_dwm, patch_dwm,
    patcher::{SimplePatcher, build_aho_corasick},
    registry, startup,
    tray::{
        listener::run_watcher_window,
        supervisor::{Dwm, Supervisor},
    },
    winapi,
};

static ICON_ON: &[u8] = include_bytes!("../../icons/on.ico");
static ICON_OFF: &[u8] = include_bytes!("../../icons/off.ico");

#[derive(Copy, Clone, PartialEq, Debug)]
enum Event {
    RightClick,
    LeftClick,
    SetSRGB,
    SetGamma(f32),
    ToggleStartup,
    ToggleMpo,
    ToggleBrowsers,
    BrowserStatus,
    Exit,
    DisplayChange,
    /// The DWM with this PID ended.
    DwmExited(u32),
    /// A failed change of DWM is due for another try.
    Retry,
}

const TOOLTIP: &str = "dwm_eotf_rs";

/// The running DWM, with everything that is needed to patch it.
struct RealDwm {
    aho: AhoCorasick,
    nits: Option<f32>,
    brightness: Option<f32>,
    ignore_whitelist: bool,
    no_alpha_fix: bool,
    tx: Sender<Event>,
}

impl Dwm for RealDwm {
    fn patch(&mut self, gamma: f32, successor_of: Option<u32>) -> Result<u32> {
        let brightness = get_brightness_factor(self.nits, self.brightness)?;

        info!(
            "Patching DWM EOTF to use gamma {:.3} and brightness factor {:.3}...",
            gamma, brightness
        );

        let patcher = SimplePatcher::new(
            &self.aho,
            gamma,
            brightness,
            self.ignore_whitelist,
            self.no_alpha_fix,
        );
        let exit = patch_dwm(&patcher, successor_of)?;
        let (pid, tx) = (exit.pid(), self.tx.clone());

        // The patch is gone when something else restarts DWM.
        std::thread::spawn(move || match exit.wait() {
            Ok(()) => drop(tx.send(Event::DwmExited(pid))),
            Err(err) => warn!("Cannot notice when DWM is restarted: {}", err),
        });

        Ok(pid)
    }

    fn restore(&mut self) -> Result<()> {
        info!("Restoring DWM EOTF...");
        kill_dwm()
    }
}

#[derive(Debug)]
struct TrayState {
    mode: Event,
    mpo: bool,
    reg: bool,
    sdr: bool,
    args: Args,
    browsers: Arc<Mutex<Status>>,
}

impl TrayState {
    fn browsers_label(&self) -> String {
        let status = self
            .browsers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let active = status.active.iter().map(|name| name.to_string());
        let partial = status.partial.iter().map(|name| format!("{name} partly"));
        let failed = status.failed.iter().map(|name| format!("{name} failed"));

        match active.chain(partial).chain(failed).collect::<Vec<_>>() {
            names if names.is_empty() => "Web Browsers".into(),
            names => format!("Web Browsers ({})", names.join(", ")),
        }
    }

    pub fn build_menu(&self) -> MenuBuilder<Event> {
        let e = self.mode;
        let mut menu = MenuBuilder::new()
            .checkable("sRGB (Disable)", e == Event::SetSRGB, Event::SetSRGB)
            .separator();

        match self.args.gamma {
            2.0 | 2.2 | 2.4 => (),
            _ => {
                menu = menu
                    .checkable(
                        &format!("Custom Gamma ({:.3})", self.args.gamma),
                        e == Event::SetGamma(self.args.gamma),
                        Event::SetGamma(self.args.gamma),
                    )
                    .separator();
            }
        };

        menu.checkable("Gamma 2.0", e == Event::SetGamma(2.0), Event::SetGamma(2.0))
            .checkable("Gamma 2.2", e == Event::SetGamma(2.2), Event::SetGamma(2.2))
            .checkable("Gamma 2.4", e == Event::SetGamma(2.4), Event::SetGamma(2.4))
            .separator()
            .checkable("Multi-Plane Overlay", self.mpo, Event::ToggleMpo)
            .checkable(
                &self.browsers_label(),
                !self.args.no_browsers,
                Event::ToggleBrowsers,
            )
            .separator()
            .checkable("Autostart", self.reg, Event::ToggleStartup)
            .separator()
            .item("Exit", Event::Exit)
    }
}

pub struct TrayController {
    state: TrayState,
    tray_icon: TrayIcon<Event>,
    rx: Receiver<Event>,
    dwm: Supervisor<RealDwm>,
    icon_off: Icon,
    icon_on: Icon,
    tooltip: String,
    watcher: BrowserWatcher,
}

impl TrayController {
    /// Browsers follow DWM: they are corrected while DWM is. Without HDR
    /// their original curve is the right one.
    fn update_browsers(&self) {
        self.watcher.set_gamma(match self.state.mode {
            Event::SetGamma(gamma) if self.dwm.is_patched() && !self.state.args.no_browsers => {
                Some(gamma)
            }
            _ => None,
        });
    }

    fn update_view(&mut self) -> Result<()> {
        let icon_variant = if self.dwm.is_patched() {
            &self.icon_on
        } else {
            &self.icon_off
        };
        // The console with the log is hidden, so this is where a problem shows.
        let tooltip = match self.dwm.problem() {
            Some(problem) => format!("{TOOLTIP} failed: {problem}"),
            None => TOOLTIP.into(),
        };

        self.tray_icon.set_menu(&self.state.build_menu())?;
        self.tray_icon.set_icon(icon_variant)?;
        if tooltip != self.tooltip {
            self.tray_icon.set_tooltip(&tooltip)?;
            self.tooltip = tooltip;
        }
        Ok(())
    }

    /// Brings DWM to the selected mode. This restarts DWM in any case.
    fn apply(&mut self) -> Result<()> {
        let gamma = match self.state.mode {
            Event::SetGamma(_) if self.state.sdr => {
                warn!("HDR is disabled, DWM will not be patched!");
                None
            }
            Event::SetGamma(gamma) => Some(gamma),
            _ => None,
        };

        self.dwm.set(gamma, Instant::now())
    }

    fn on_set_srgb(&mut self) -> Result<()> {
        self.state.mode = Event::SetSRGB;
        self.apply()
    }

    fn on_set_gamma(&mut self, gamma: f32) -> Result<()> {
        let old_gamma = self.state.args.gamma;

        // The selection stays also if DWM cannot be patched right now: the
        // menu shows what will be tried again.
        (self.state.mode, self.state.args.gamma) = (Event::SetGamma(gamma), gamma);
        let applied = self.apply();

        if self.state.reg && old_gamma != gamma {
            debug!("Updating startup task...");
            if let Err(err) = startup::register_startup(&self.state.args) {
                error!("Failed to update the startup task: {:#}", err);
            }
        }

        applied
    }

    fn on_toggle_startup(&mut self) -> Result<()> {
        if self.state.reg {
            info!("Removing startup task...");
            startup::unregister_startup(false)?;
        } else {
            info!("Scheduling startup task...");
            startup::register_startup(&self.state.args)?;
        }

        self.state.reg = !self.state.reg;
        Ok(())
    }

    fn on_toggle_mpo(&mut self) -> Result<()> {
        info!(
            "{} Multi-Plane Overlay (MPO)",
            if self.state.mpo {
                "Disabling"
            } else {
                "Enabling"
            }
        );

        registry::set_mpo_state(!self.state.mpo)?;
        self.state.mpo = !self.state.mpo;

        // The setting is read by DWM when it starts.
        self.apply()
    }

    fn on_toggle_browsers(&mut self) -> Result<()> {
        self.state.args.no_browsers = !self.state.args.no_browsers;

        if self.state.reg {
            debug!("Updating startup task...");
            startup::register_startup(&self.state.args)?;
        }

        Ok(())
    }

    fn on_display_change(&mut self) -> Result<()> {
        let sdr = !winapi::is_hdr_active()?;

        if sdr != self.state.sdr {
            debug!("HDR was {}", if sdr { "disabled" } else { "enabled" });
            self.state.sdr = sdr;

            if let Event::SetGamma(_) = self.state.mode {
                self.apply()?;
            }
        }

        Ok(())
    }

    /// The next event, which is a retry once a failed change is due for one.
    fn next_event(&self) -> Option<Event> {
        let Some(retry_at) = self.dwm.retry_at() else {
            return self.rx.recv().ok();
        };

        match self
            .rx
            .recv_timeout(retry_at.saturating_duration_since(Instant::now()))
        {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => Some(Event::Retry),
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    pub fn run(&mut self) {
        std::thread::sleep(Duration::from_secs_f32(self.state.args.wait_time));

        while let Some(event) = self.next_event() {
            debug!("Processing event `{:?}`", event);

            let result = match event {
                Event::SetSRGB => self.on_set_srgb(),
                Event::SetGamma(g) => self.on_set_gamma(g),
                Event::ToggleStartup => self.on_toggle_startup(),
                Event::ToggleMpo => self.on_toggle_mpo(),
                Event::ToggleBrowsers => self.on_toggle_browsers(),
                Event::BrowserStatus => Ok(()),
                Event::RightClick | Event::LeftClick => {
                    self.tray_icon.show_menu().map_err(Into::into)
                }
                Event::DisplayChange => self.on_display_change(),
                Event::DwmExited(pid) => self.dwm.on_exit(pid, Instant::now()),
                Event::Retry => self.dwm.retry(Instant::now()),
                Event::Exit => break,
            };

            // The app has to outlive a failure: without it nothing patches DWM
            // again or restores the browsers.
            if let Err(err) = result {
                error!("{:#}", err);
            }

            self.update_browsers();
            if let Err(err) = self.update_view() {
                warn!("Failed to update the tray icon: {}", err);
            }
        }
    }
}

pub fn run_in_tray(args: Args) -> Result<()> {
    info!("Launching in Tray Mode...");

    let (tx, rx) = mpsc::channel::<Event>();
    let watcher_tx = tx.clone();
    let browsers_tx = tx.clone();
    let dwm_tx = tx.clone();

    if !args.skip_patching {
        tx.send(Event::SetGamma(args.gamma))?;
    }

    // Order makes sure initial SetGamma gets processed before any DisplayChange
    std::thread::spawn(move || run_watcher_window(watcher_tx));

    let browsers = Arc::new(Mutex::new(Status::default()));
    let browsers_shared = browsers.clone();

    let dwm = RealDwm {
        aho: build_aho_corasick()?,
        nits: args.nits,
        brightness: args.brightness,
        ignore_whitelist: args.ignore_whitelist,
        no_alpha_fix: args.no_alpha_fix,
        tx: dwm_tx,
    };

    let tray_state = TrayState {
        mode: Event::SetSRGB,
        mpo: registry::is_mpo_enabled()?,
        reg: startup::is_registered()?,
        sdr: !winapi::is_hdr_active()?,
        args,
        browsers,
    };

    let tray_icon = TrayIconBuilder::new()
        .sender(move |&e: &Event| {
            tx.send(e).ok();
        })
        .icon_from_buffer(ICON_OFF)
        .tooltip(TOOLTIP)
        .on_right_click(Event::RightClick)
        .on_click(Event::LeftClick)
        .menu(tray_state.build_menu())
        .build()?;

    let mut tray_controller = TrayController {
        state: tray_state,
        tray_icon,
        rx,
        dwm: Supervisor::new(dwm),
        icon_off: Icon::from_buffer(ICON_OFF, None, None)?,
        icon_on: Icon::from_buffer(ICON_ON, None, None)?,
        tooltip: TOOLTIP.into(),
        watcher: BrowserWatcher::start(move |status| {
            *browsers_shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = status;
            browsers_tx.send(Event::BrowserStatus).ok();
        }),
    };

    let thread_jh = std::thread::spawn(move || tray_controller.run());

    let mut lpmsg = MaybeUninit::uninit();

    unsafe {
        while GetMessageA(lpmsg.as_mut_ptr(), None, 0, 0).0 > 0 {
            let _ = TranslateMessage(lpmsg.as_ptr());
            DispatchMessageA(lpmsg.as_ptr());

            if thread_jh.is_finished() {
                break;
            }
        }
    }

    thread_jh.join().expect("failed to join tray thread");
    Ok(())
}
