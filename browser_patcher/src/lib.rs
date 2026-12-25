//! Makes running Chromium browsers show SDR content with a gamma curve while
//! Windows HDR is on.
//!
//! A browser converts SDR content to HDR by itself while HDR or wide gamut
//! content is visible, and hands Windows an sRGB picture otherwise. The
//! correction has two halves, as in Browser Gamma Fix:
//!
//! - GPU process: the curve of that conversion becomes a gamma curve
//!   (`analysis`).
//! - Main process: plain SDR pages use the HDR output too (`output`), so that
//!   the picture is never converted by DWM or, through Multi-Plane Overlay, by
//!   the GPU. The look then no longer changes with the content of a page or
//!   with the way Windows shows the window.
//!
//! Only the memory of these processes is changed, never a file on disk.
//!
//! Chromium has a switch of its own for the first half,
//! `gfx::DisplayColorSpaces::srgb_is_gamma22`, which would need one byte in
//! the main process and no change to the GPU process. It does not work here:
//! only Chromium's own compositor acts on it, and on Windows the picture is
//! handed to Windows layer by layer (delegated compositing). Measured on the
//! screen with Chrome and Edge 159: with the switch set the curve stayed the
//! original one. Chrome followed it when started with
//! `--disable-features=DelegatedCompositing`, Edge not even then.

mod analysis;
mod output;
mod patch;
mod process;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use tracing::{debug, info, warn};

pub use analysis::{Plan, analyze};
pub use output::OutputPlan;
use process::Process;

const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// A starting process may not have loaded the browser DLL yet.
const MAX_ATTEMPTS: u32 = 20;
/// How long restoring goes on for browsers that are busy, before the app
/// exits without them.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(3);
const SETTLE_INTERVAL: Duration = Duration::from_millis(50);
/// The DLL of a browser has a few hundred MB.
const MAX_DLL_SIZE: u64 = 1 << 30;

/// Executable, DLL and display name of the supported browsers.
const BROWSERS: [(&str, &str, &str); 4] = [
    ("msedge.exe", "msedge.dll", "Edge"),
    ("chrome.exe", "chrome.dll", "Chrome"),
    ("brave.exe", "chrome.dll", "Brave"),
    ("vivaldi.exe", "vivaldi.dll", "Vivaldi"),
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("this browser version is not supported: {0}")]
    Unsupported(String),
    #[error("unexpected contents: {0}")]
    Mismatch(String),
    #[error("{0} is not loaded")]
    ModuleNotLoaded(String),
    #[error("the browser is running the code that has to change")]
    Busy,
    #[error("gamma {0} is not a number above zero")]
    Gamma(f32),
    #[error("NT API call failed with status {0:#X}")]
    NtApi(i32),
    #[error(transparent)]
    Windows(#[from] windows::core::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    fn unsupported(reason: &str) -> Self {
        Self::Unsupported(reason.into())
    }

    /// Whether trying again with the same process cannot help.
    fn is_final(&self) -> bool {
        matches!(
            self,
            Self::Unsupported(_) | Self::Mismatch(_) | Self::Gamma(_)
        )
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// What [`apply`] or [`apply_output`] did to a process.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// It already was in the wanted state.
    Unchanged,
    /// The curve changed, with the number of existing color spaces that were
    /// switched over.
    Changed { color_spaces: usize },
    /// The output of SDR pages changed, with the number of windows that were
    /// told to read the display settings again.
    Redirected { windows: usize },
}

/// Sets the SDR curve of one GPU process; `None` restores the original.
pub fn apply(pid: u32, dll: &str, plans: &mut Plans, gamma: Option<f32>) -> Result<Outcome> {
    // A curve that cannot be read back could never be taken out again.
    if let Some(gamma) = gamma
        && analysis::parse_pure_gamma(&analysis::pure_gamma(gamma)) != Some(gamma)
    {
        return Err(Error::Gamma(gamma));
    }

    let module = process::find_module(pid, dll)?;
    let plan = plans.get(&module.path)?;
    let process = Process::open_for_patching(pid)?;

    let key = (pid, process.created()?);
    let mut changes = patch::prepare(&process, module.base, &plan, gamma)?;
    let suspended = if changes.is_empty() {
        None
    } else {
        let guard = process.suspend()?;
        changes = patch::prepare(&process, module.base, &plan, gamma)?;
        let ranges: Vec<(u64, u64)> = plan
            .code_ranges()
            .into_iter()
            .map(|(start, end)| (module.base + u64::from(start), module.base + u64::from(end)))
            .collect();
        if process.is_executing(&ranges)? {
            return Err(Error::Busy);
        }
        patch::commit(&process, &changes)?;
        Some(guard)
    };

    plans.finish(key, &changes, |stale| {
        if let Some(guard) = suspended {
            process.flush_code()?;
            // Resume before scanning for existing color spaces.
            drop(guard);
        }
        process.update_color_spaces(stale, &changes.target)
    })
}

/// Makes the main process of a browser send plain SDR pages out on its HDR
/// path (`enable`), or as SDR again. Has an effect on displays with HDR only.
pub fn apply_output(pid: u32, dll: &str, plans: &mut Plans, enable: bool) -> Result<Outcome> {
    let module = process::find_module(pid, dll)?;
    let plan = plans.get(&module.path)?;
    let output = plan
        .output
        .as_ref()
        .map_err(|reason| Error::unsupported(reason))?;
    let process = Process::open_for_patching(pid)?;

    if patch::prepare_output(&process, module.base, output, enable)?.is_empty() {
        return Ok(Outcome::Unchanged);
    }

    {
        let _suspended = process.suspend()?;
        let changes = patch::prepare_output(&process, module.base, output, enable)?;

        // A thread inside the few instructions that change would go on in the
        // middle of the new ones. That is rare, and a later try is free.
        let ranges: Vec<(u64, u64)> = output
            .code_ranges()
            .into_iter()
            .map(|(start, end)| (module.base + u64::from(start), module.base + u64::from(end)))
            .collect();
        if process.is_executing(&ranges)? {
            return Err(Error::Busy);
        }

        patch::commit(&process, &changes)?;
        process.flush_code()?;
    }

    // The browser decides on its output when it reads the display settings.
    let windows = process::refresh_displays(pid);
    Ok(Outcome::Redirected { windows })
}

/// The curve of a color space: a gamma, the original sRGB curve (`None`), or
/// the numbers of anything else.
pub type Curve = std::result::Result<Option<f32>, String>;

/// What [`inspect`] found in one process.
#[derive(Debug)]
pub struct Inspection {
    pub pid: u32,
    pub browser: &'static str,
    pub details: Details,
}

#[derive(Debug)]
pub enum Details {
    Gpu {
        /// The curve its code uses for new color spaces; `None` is the
        /// original.
        curve: Result<Option<f32>>,
        /// Existing BT.709 color spaces by curve, with how many there are.
        color_spaces: Vec<(Curve, usize)>,
    },
    Main {
        /// Whether plain SDR pages go out on the HDR path.
        hdr_output: Result<bool>,
    },
}

/// What a browser process is, by its command line.
fn role_of(command_line: &str) -> Option<Role> {
    if command_line.contains("--type=gpu-process") {
        Some(Role::Gpu)
    } else if !command_line.contains("--type=") {
        Some(Role::Main)
    } else {
        None
    }
}

/// Looks at the processes of all running browsers. Nothing is written.
pub fn inspect() -> Result<Vec<Inspection>> {
    let mut plans = Plans::default();
    let mut found = Vec::new();
    let own_session = process::own_session()?;

    for (pid, _, exe) in process::list_processes()? {
        let Some((_, dll, browser)) = BROWSERS
            .iter()
            .find(|(name, ..)| exe.eq_ignore_ascii_case(name))
        else {
            continue;
        };
        if process::identity(pid).is_none_or(|(session, _)| session != own_session) {
            continue;
        }

        let details = match process::command_line(pid).map(|line| role_of(&line)) {
            Ok(Some(Role::Gpu)) => {
                let mut tally: Vec<(Curve, usize)> = Vec::new();
                let curve = (|| {
                    let module = process::find_module(pid, dll)?;
                    let plan = plans.get(&module.path)?;
                    let process = Process::open_for_reading(pid)?;

                    process.for_each_color_space(|_, transfer| {
                        let transfer: analysis::Transfer = transfer.try_into().unwrap();
                        if !analysis::is_transfer(&transfer) {
                            return;
                        }
                        let kind = if transfer == analysis::SRGB_TRANSFER {
                            Ok(None)
                        } else if let Some(gamma) = analysis::parse_pure_gamma(&transfer) {
                            Ok(Some(gamma))
                        } else {
                            let numbers: Vec<String> = transfer
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|bytes| f32::from_le_bytes(*bytes).to_string())
                                .collect();
                            Err(numbers.join(" "))
                        };
                        match tally.iter_mut().find(|(known, _)| *known == kind) {
                            Some((_, count)) => *count += 1,
                            None => tally.push((kind, 1)),
                        }
                    });
                    patch::current(&process, module.base, &plan)
                })();
                Details::Gpu {
                    curve,
                    color_spaces: tally,
                }
            }
            Ok(Some(Role::Main)) => Details::Main {
                hdr_output: (|| {
                    let module = process::find_module(pid, dll)?;
                    let plan = plans.get(&module.path)?;
                    let output = plan
                        .output
                        .as_ref()
                        .map_err(|reason| Error::unsupported(reason))?;
                    let process = Process::open_for_reading(pid)?;
                    patch::current_output(&process, module.base, output)
                })(),
            },
            _ => continue,
        };

        found.push(Inspection {
            pid,
            browser,
            details,
        });
    }
    Ok(found)
}

type Stamp = (u64, Option<SystemTime>);

/// Analysis results and unfinished curve changes. Reuse this across retries.
#[derive(Default)]
pub struct Plans {
    files: HashMap<PathBuf, (Stamp, std::result::Result<Arc<Plan>, String>)>,
    stale: HashMap<(u32, u64), Vec<analysis::Transfer>>,
}

impl Plans {
    // Once the code changes, the old gamma can no longer be read from it.
    fn finish(
        &mut self,
        key: (u32, u64),
        changes: &patch::Changes,
        update: impl FnOnce(&[analysis::Transfer]) -> Result<usize>,
    ) -> Result<Outcome> {
        let stale = self.stale.entry(key).or_default();
        stale.retain(|old| *old != changes.target);
        for old in &changes.stale {
            if !stale.contains(old) {
                stale.push(*old);
            }
        }
        let color_spaces = update(stale)?;
        self.stale.remove(&key);
        if changes.is_empty() && color_spaces == 0 {
            Ok(Outcome::Unchanged)
        } else {
            Ok(Outcome::Changed { color_spaces })
        }
    }

    fn get(&mut self, path: &Path) -> Result<Arc<Plan>> {
        // The path is that of a process that has the name of a browser, which
        // any program can have, and the app may have more rights than it.
        if !process::is_local_file(path) {
            return Err(Error::unsupported("its DLL is not on a local drive"));
        }
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() || metadata.len() > MAX_DLL_SIZE {
            return Err(Error::unsupported("its DLL is not a file of a usual size"));
        }
        let stamp = (metadata.len(), metadata.modified().ok());

        if let Some((known, result)) = self.files.get(path)
            && *known == stamp
        {
            return result.clone().map_err(Error::Unsupported);
        }

        debug!("Analyzing `{}`...", path.display());
        // The file can have grown since its size was read.
        let mut image = Vec::with_capacity(metadata.len() as usize);
        fs::File::open(path)?
            .take(MAX_DLL_SIZE + 1)
            .read_to_end(&mut image)?;
        if image.len() as u64 > MAX_DLL_SIZE {
            return Err(Error::unsupported("its DLL is not a file of a usual size"));
        }

        let result = match analyze(&image) {
            Ok(plan) => {
                info!(
                    "`{}` is supported ({} places to patch, output: {})",
                    path.display(),
                    plan.sites.len(),
                    match &plan.output {
                        Ok(_) => "supported",
                        Err(reason) => reason,
                    }
                );
                Ok(Arc::new(plan))
            }
            Err(Error::Unsupported(reason)) => Err(reason),
            Err(error) => return Err(error),
        };
        self.files.insert(path.into(), (stamp, result.clone()));
        result.map_err(Error::Unsupported)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Role {
    /// Converts SDR content to HDR; gets the curve.
    Gpu,
    /// Decides how pages are sent out; gets the output detour.
    Main,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    /// Neither GPU nor main process; never touched.
    Ignored,
    /// Not done yet, with the number of failed attempts.
    Pending(u32),
    /// Is set to this curve. For a main process any curve means that SDR
    /// pages use the HDR output.
    Done(Option<f32>),
    /// Could not be set to this curve.
    Failed(Option<f32>),
}

#[derive(Debug, Clone, Copy)]
struct Tracked {
    /// Index into [`BROWSERS`].
    browser: usize,
    /// When the process started, see [`process::identity`].
    created: u64,
    parent: u32,
    /// Not known before the command line could be read.
    role: Option<Role>,
    state: State,
}

#[derive(Default)]
struct Watcher {
    /// Only touch browsers with this text in their command line (for tests).
    only: Option<String>,
    plans: Plans,
    processes: HashMap<u32, Tracked>,
}

impl Watcher {
    /// Brings all running browsers to the wanted state.
    fn poll(&mut self, gamma: Option<f32>) -> Result<()> {
        // Other users have browsers of their own, which are theirs to change.
        // A process whose session cannot be read may be one of them.
        let own_session = process::own_session()?;
        let running = process::list_processes()?
            .into_iter()
            .filter_map(|(pid, parent, exe)| {
                let browser = BROWSERS
                    .iter()
                    .position(|(name, ..)| exe.eq_ignore_ascii_case(name))?;
                let (session, created) = process::identity(pid)?;
                (session == own_session).then_some((pid, (browser, created, parent)))
            })
            .collect();
        self.track(running);

        let new = self.find_roles();

        // SDR pages must not reach the HDR output before the curve is in
        // place, or stay there after it is gone.
        let order = match gamma {
            Some(_) => [Role::Gpu, Role::Main],
            None => [Role::Main, Role::Gpu],
        };
        for role in order {
            let pids: Vec<u32> = self.pids_with(role).collect();
            for pid in pids {
                let tracked = self.processes[&pid];
                let wanted = match role {
                    Role::Gpu => gamma,
                    Role::Main => match self.output_wanted(pid, gamma) {
                        // A browser starts a short-lived process of this kind
                        // for every link that another app opens.
                        Some(Some(_)) if new.contains(&pid) => continue,
                        Some(wanted) => wanted,
                        None => continue,
                    },
                };
                let attempts = match tracked.state {
                    State::Ignored => continue,
                    State::Done(current) | State::Failed(current) if current == wanted => continue,
                    State::Pending(attempts) => attempts,
                    _ => 0,
                };

                let state = self.update(pid, tracked.browser, role, attempts, wanted);
                if let Some(tracked) = self.processes.get_mut(&pid) {
                    tracked.state = state;
                }
            }
        }
        Ok(())
    }

    /// Takes over the processes that run now, as (browser, start time, parent) by ID.
    ///
    /// What is known about a process that ended must not pass to the next
    /// one that gets its ID.
    fn track(&mut self, running: HashMap<u32, (usize, u64, u32)>) {
        self.plans.stale.retain(|(pid, created), _| {
            running
                .get(pid)
                .is_some_and(|(_, start, _)| start == created)
        });
        self.processes.retain(|pid, tracked| {
            running.get(pid) == Some(&(tracked.browser, tracked.created, tracked.parent))
        });
        for (pid, (browser, created, parent)) in running {
            self.processes.entry(pid).or_insert(Tracked {
                browser,
                created,
                parent,
                role: None,
                state: State::Pending(0),
            });
        }
    }

    /// The number of GPU and main processes that are not in the wanted state
    /// yet and will be tried again.
    fn unsettled(&self) -> usize {
        let waiting = |tracked: &&Tracked| {
            tracked.role.is_some() && matches!(tracked.state, State::Pending(_))
        };
        self.processes.values().filter(waiting).count()
    }

    /// Like [`Self::poll`], until no process is left to change. A browser
    /// that is busy at the first look is not left as it is that way.
    fn settle(&mut self, gamma: Option<f32>, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            self.poll(gamma)?;
            match self.unsettled() {
                0 => return Ok(()),
                left if Instant::now() >= deadline => {
                    warn!("{left} browser processes could not be changed in time");
                    return Ok(());
                }
                _ => thread::sleep(SETTLE_INTERVAL),
            }
        }
    }

    fn pids_with(&self, role: Role) -> impl Iterator<Item = u32> {
        let with_role =
            move |(pid, tracked): (&u32, &Tracked)| (tracked.role == Some(role)).then_some(*pid);
        self.processes.iter().filter_map(with_role)
    }

    /// Reads the command line of the processes that are new. Returns those
    /// that turned out to be GPU or main processes.
    fn find_roles(&mut self) -> HashSet<u32> {
        let mut found = HashSet::new();

        for (pid, tracked) in &mut self.processes {
            let State::Pending(attempts) = tracked.state else {
                continue;
            };
            if tracked.role.is_some() {
                continue;
            }

            let only = |line: &String| self.only.as_ref().is_none_or(|only| line.contains(only));
            let role =
                process::command_line(*pid).map(|line| role_of(&line).filter(|_| only(&line)));

            match role {
                Ok(Some(role)) => {
                    tracked.role = Some(role);
                    tracked.state = State::Pending(0);
                    found.insert(*pid);
                }
                Ok(None) => tracked.state = State::Ignored,
                Err(_) if attempts + 1 < MAX_ATTEMPTS => {
                    tracked.state = State::Pending(attempts + 1)
                }
                Err(_) => tracked.state = State::Ignored,
            }
        }
        found
    }

    fn gpus(&self, pid: u32) -> impl Iterator<Item = &Tracked> {
        let main = &self.processes[&pid];
        self.processes.values().filter(move |gpu| {
            gpu.role == Some(Role::Gpu)
                && gpu.browser == main.browser
                && gpu.parent == pid
                // The parent ID may have been reused.
                && gpu.created >= main.created
        })
    }

    /// Whether this main process should send SDR pages out as
    /// HDR (any curve) or as SDR. `None` if that cannot be said yet.
    ///
    /// On the HDR path the picture is only right with the curve of the GPU
    /// process. Without it, the path through a patched DWM is the better one.
    fn output_wanted(&self, pid: u32, gamma: Option<f32>) -> Option<Option<f32>> {
        let Some(gamma) = gamma else {
            return Some(None);
        };

        let mut ready = false;
        for tracked in self.gpus(pid) {
            match tracked.state {
                State::Failed(_) => return Some(None),
                State::Done(Some(current)) if current == gamma => ready = true,
                _ => (),
            }
        }
        ready.then_some(Some(gamma))
    }

    fn update(
        &mut self,
        pid: u32,
        browser: usize,
        role: Role,
        attempts: u32,
        wanted: Option<f32>,
    ) -> State {
        let (_, dll, name) = BROWSERS[browser];

        let result = match role {
            Role::Gpu => apply(pid, dll, &mut self.plans, wanted),
            Role::Main => apply_output(pid, dll, &mut self.plans, wanted.is_some()),
        };

        match result {
            Ok(outcome) => {
                match (outcome, wanted) {
                    (Outcome::Unchanged, _) => (),
                    (Outcome::Changed { color_spaces }, Some(gamma)) => {
                        info!("{name} (PID {pid}) now uses gamma {gamma:.3}");
                        debug!("Switched {color_spaces} existing color spaces");
                    }
                    (Outcome::Changed { color_spaces }, None) => {
                        info!("{name} (PID {pid}) uses its original curve again");
                        debug!("Switched {color_spaces} existing color spaces");
                    }
                    (Outcome::Redirected { windows }, Some(_)) => {
                        info!("{name} (PID {pid}) now sends SDR pages out as HDR");
                        debug!("Told {windows} windows to read the display settings");
                    }
                    (Outcome::Redirected { windows }, None) => {
                        info!("{name} (PID {pid}) sends SDR pages out as SDR again");
                        debug!("Told {windows} windows to read the display settings");
                    }
                }
                State::Done(wanted)
            }
            Err(error) if error.is_final() || attempts + 1 >= MAX_ATTEMPTS => {
                if wanted.is_some() {
                    warn!("{name} (PID {pid}) was left unchanged: {error}");
                } else {
                    debug!("{name} (PID {pid}) was left unchanged: {error}");
                }
                State::Failed(wanted)
            }
            Err(error) => {
                debug!("{name} (PID {pid}) is not ready: {error}");
                State::Pending(attempts + 1)
            }
        }
    }

    fn status(&self) -> Status {
        let mut status = Status::default();

        for (browser, (.., name)) in BROWSERS.iter().enumerate() {
            let instances: BTreeSet<_> = self
                .pids_with(Role::Main)
                .filter(|pid| {
                    self.processes[pid].browser == browser && self.gpus(*pid).next().is_some()
                })
                .collect();
            for &pid in &instances {
                let label = if instances.len() > 1 {
                    format!("{name} (PID {pid})")
                } else {
                    name.to_string()
                };
                if self
                    .gpus(pid)
                    .any(|gpu| matches!(gpu.state, State::Failed(Some(_))))
                {
                    status.failed.push(label);
                } else if self
                    .gpus(pid)
                    .any(|gpu| matches!(gpu.state, State::Done(Some(_))))
                {
                    match self.processes[&pid].state {
                        State::Done(Some(_)) => status.active.push(label),
                        State::Failed(Some(_)) => status.partial.push(label),
                        _ => (),
                    }
                }
            }
        }
        status
    }
}

/// Names of the running browsers, by how far they are corrected.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Status {
    /// Corrected for all pages.
    pub active: Vec<String>,
    /// Corrected only while HDR or wide gamut content is visible. Plain SDR
    /// pages are left to DWM.
    pub partial: Vec<String>,
    /// Not corrected.
    pub failed: Vec<String>,
}

/// Sets the curve of all browsers that are running right now.
pub fn apply_to_running(gamma: Option<f32>) -> Result<()> {
    Watcher::default().settle(gamma, SETTLE_TIMEOUT)
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Request {
    gamma: Option<f32>,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    request: Mutex<Request>,
    changed: Condvar,
}

impl Shared {
    fn request(&self) -> MutexGuard<'_, Request> {
        self.request.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Background thread that keeps running and future browsers on one curve.
///
/// Dropping it restores the original curve, as nothing would do that anymore
/// when HDR is turned off, and waits until that is done.
pub struct BrowserWatcher {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl BrowserWatcher {
    /// Starts with the original curve. `on_status` is called on changes.
    pub fn start(on_status: impl Fn(Status) + Send + 'static) -> Self {
        Self::start_with(Watcher::default(), on_status)
    }

    /// Like [`Self::start`], for browsers that have `text` in their command
    /// line only. For trying things on a browser with a profile of its own.
    pub fn start_only(text: &str, on_status: impl Fn(Status) + Send + 'static) -> Self {
        let watcher = Watcher {
            only: Some(text.into()),
            ..Default::default()
        };
        Self::start_with(watcher, on_status)
    }

    fn start_with(mut watcher: Watcher, on_status: impl Fn(Status) + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let thread_shared = shared.clone();

        let thread = thread::spawn(move || {
            let mut last_status = Status::default();
            loop {
                let request = *thread_shared.request();
                if request.stop {
                    if let Err(error) = watcher.settle(None, SETTLE_TIMEOUT) {
                        warn!("Failed to restore browsers: {error}");
                    }
                    break;
                }
                if let Err(error) = watcher.poll(request.gamma) {
                    warn!("Failed to look for browsers: {error}");
                }

                let status = watcher.status();
                if status != last_status {
                    on_status(status.clone());
                    last_status = status;
                }

                let guard = thread_shared.request();
                if *guard == request {
                    let _ = thread_shared.changed.wait_timeout(guard, POLL_INTERVAL);
                }
            }
        });

        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// Changes the curve; `None` restores the original. Returns immediately.
    pub fn set_gamma(&self, gamma: Option<f32>) {
        self.shared.request().gamma = gamma;
        self.shared.changed.notify_all();
    }
}

impl Drop for BrowserWatcher {
    fn drop(&mut self) {
        self.shared.request().stop = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        process::{Child, Command, Stdio},
        sync::mpsc,
        time::Instant,
    };

    use super::*;

    fn tracked(browser: usize, role: Role, state: State) -> Tracked {
        Tracked {
            browser,
            created: 0,
            parent: 2,
            role: Some(role),
            state,
        }
    }

    #[test]
    fn a_new_process_with_an_old_id_starts_over() {
        let done = State::Done(Some(2.2));
        let mut watcher = watcher(&[
            tracked(0, Role::Gpu, done),
            tracked(0, Role::Main, done),
            tracked(1, Role::Gpu, done),
        ]);

        // PID 1 is the same process, 2 another one of the same browser, 3
        // one of another browser, and 4 is new.
        watcher.track(HashMap::from([
            (1, (0, 0, 2)),
            (2, (0, 7, 2)),
            (3, (0, 0, 2)),
            (4, (1, 0, 2)),
        ]));
        let state = |pid: u32| {
            let tracked = watcher.processes[&pid];
            (tracked.role, tracked.state, tracked.created)
        };
        assert_eq!(state(1), (Some(Role::Gpu), done, 0));
        assert_eq!(state(2), (None, State::Pending(0), 7));
        assert_eq!(state(3), (None, State::Pending(0), 0));
        assert_eq!(state(4), (None, State::Pending(0), 0));
        assert_eq!(watcher.processes[&3].browser, 0);

        // A process that ended is forgotten.
        watcher.track(HashMap::new());
        assert!(watcher.processes.is_empty());
    }

    #[test]
    fn only_processes_that_will_be_tried_again_are_waited_for() {
        let unsettled = |processes: &[Tracked]| watcher(processes).unsettled();
        assert_eq!(unsettled(&[]), 0);
        assert_eq!(
            unsettled(&[
                tracked(0, Role::Gpu, State::Done(None)),
                tracked(0, Role::Main, State::Failed(None)),
                tracked(0, Role::Main, State::Ignored),
            ]),
            0
        );
        assert_eq!(
            unsettled(&[
                tracked(0, Role::Gpu, State::Pending(3)),
                tracked(0, Role::Main, State::Pending(0)),
                tracked(0, Role::Main, State::Done(None)),
            ]),
            2
        );
        // What a process is, is not known yet: it was never changed.
        let unknown = Tracked {
            role: None,
            ..tracked(0, Role::Gpu, State::Pending(1))
        };
        assert_eq!(unsettled(&[unknown]), 0);
    }

    #[test]
    fn refuses_a_gamma_that_could_not_be_taken_out_again() {
        for gamma in [0.0, -2.2, f32::NAN, f32::INFINITY] {
            let result = apply(
                std::process::id(),
                "x.dll",
                &mut Plans::default(),
                Some(gamma),
            );
            assert!(matches!(result, Err(Error::Gamma(_))), "{gamma}");
            assert!(result.unwrap_err().is_final());
        }
    }

    #[test]
    fn reads_only_local_files_of_a_usual_size() {
        let mut plans = Plans::default();
        for path in [r"\\localhost\C$\Windows\explorer.exe", r"\\.\NUL", "x.dll"] {
            let result = plans.get(Path::new(path));
            assert!(matches!(result, Err(Error::Unsupported(_))), "{path}");
        }
        let folder = std::env::var("SystemRoot").unwrap();
        assert!(matches!(
            plans.get(Path::new(&folder)),
            Err(Error::Unsupported(_))
        ));
        assert!(plans.files.is_empty());
    }

    fn watcher(processes: &[Tracked]) -> Watcher {
        Watcher {
            processes: (1..).zip(processes.iter().copied()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn sdr_pages_use_the_hdr_output_only_with_the_curve() {
        let gpu = |state| tracked(0, Role::Gpu, state);
        let on = Some(Some(2.2));
        let off = Some(None);
        let wanted = |processes: &[Tracked], gamma| {
            let mut watcher = watcher(processes);
            watcher
                .processes
                .insert(0, tracked(0, Role::Main, State::Pending(0)));
            for gpu in watcher.processes.values_mut() {
                gpu.parent = 0;
            }
            watcher.output_wanted(0, gamma)
        };

        assert_eq!(wanted(&[gpu(State::Done(Some(2.2)))], Some(2.2)), on);
        assert_eq!(wanted(&[gpu(State::Done(Some(2.2)))], None), off);
        assert_eq!(wanted(&[], None), off);

        // Not yet: no GPU process, or one that still has another curve.
        assert_eq!(wanted(&[], Some(2.2)), None);
        assert_eq!(wanted(&[gpu(State::Pending(3))], Some(2.2)), None);
        assert_eq!(wanted(&[gpu(State::Done(Some(2.4)))], Some(2.2)), None);
        assert_eq!(wanted(&[gpu(State::Done(None))], Some(2.2)), None);

        // A GPU process without the curve would show the HDR output as it was.
        let mixed = [gpu(State::Done(Some(2.2))), gpu(State::Failed(Some(2.2)))];
        assert_eq!(wanted(&mixed, Some(2.2)), off);

        // Other browsers do not count.
        let other = [tracked(1, Role::Gpu, State::Done(Some(2.2)))];
        assert_eq!(wanted(&other, Some(2.2)), None);
    }

    #[test]
    fn each_browser_instance_follows_its_own_gpu() {
        let gamma = Some(2.2);
        let done = State::Done(gamma);
        let failed = State::Failed(gamma);
        let mut watcher = watcher(&[
            tracked(0, Role::Gpu, done),
            tracked(0, Role::Main, done),
            Tracked {
                parent: 4,
                ..tracked(0, Role::Gpu, failed)
            },
            tracked(0, Role::Main, State::Done(None)),
        ]);
        assert_eq!(watcher.output_wanted(2, gamma), Some(gamma));
        assert_eq!(watcher.output_wanted(4, gamma), Some(None));
        assert_eq!(watcher.status().active, ["Edge (PID 2)"]);
        assert_eq!(watcher.status().failed, ["Edge (PID 4)"]);

        watcher.processes.get_mut(&3).unwrap().state = done;
        watcher.processes.get_mut(&4).unwrap().state = failed;
        assert_eq!(watcher.status().active, ["Edge (PID 2)"]);
        assert_eq!(watcher.status().partial, ["Edge (PID 4)"]);

        watcher.processes.get_mut(&4).unwrap().created = 1;
        assert_eq!(watcher.output_wanted(4, gamma), None);
        assert_eq!(watcher.output_wanted(4, None), Some(None));
        assert!(watcher.status().partial.is_empty());
    }

    #[test]
    fn status_tells_how_far_a_browser_is_corrected() {
        let done = State::Done(Some(2.2));
        let failed = State::Failed(Some(2.2));
        let status = |processes: &[Tracked]| {
            let status = watcher(processes).status();
            (status.active, status.partial, status.failed)
        };
        let (edge, none) = (vec!["Edge".to_string()], vec![]);

        assert_eq!(status(&[]), (none.clone(), none.clone(), none.clone()));
        assert_eq!(
            status(&[tracked(0, Role::Gpu, done)]),
            (none.clone(), none.clone(), none.clone())
        );
        assert_eq!(
            status(&[tracked(0, Role::Gpu, done), tracked(0, Role::Main, done)]),
            (edge.clone(), none.clone(), none.clone())
        );
        assert_eq!(
            status(&[tracked(0, Role::Gpu, done), tracked(0, Role::Main, failed)]),
            (none.clone(), edge.clone(), none.clone())
        );
        // A helper cannot stand in for the GPU process's parent.
        assert_eq!(
            status(&[
                tracked(0, Role::Gpu, done),
                tracked(0, Role::Main, failed),
                tracked(0, Role::Main, done)
            ]),
            (none.clone(), edge.clone(), none.clone())
        );
        assert_eq!(
            status(&[tracked(0, Role::Gpu, failed), tracked(0, Role::Main, done)]),
            (none.clone(), none.clone(), edge)
        );
        assert_eq!(
            status(&[tracked(1, Role::Gpu, State::Done(None))]),
            (none.clone(), none.clone(), none)
        );
    }

    /// A browser with a profile folder of its own, named by a tag.
    struct Browser {
        child: Child,
        exe: &'static str,
        tag: String,
        profile: PathBuf,
    }

    impl Browser {
        fn process(&self, role: Role) -> Option<u32> {
            let processes = process::list_processes().unwrap();
            processes.into_iter().find_map(|(pid, _, name)| {
                let line = (name == self.exe).then(|| process::command_line(pid).ok())??;
                (line.contains(&self.tag) && role_of(&line) == Some(role)).then_some(pid)
            })
        }
    }

    impl Drop for Browser {
        fn drop(&mut self) {
            // Edge starts itself again in some environments, so the main
            // process is not always the one that was started.
            while let Some(pid) = self.process(Role::Main) {
                let _ = Command::new("taskkill")
                    .args(["/F", "/PID", &pid.to_string()])
                    .output();
                thread::sleep(Duration::from_millis(200));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
            thread::sleep(Duration::from_secs(2));
            let _ = fs::remove_dir_all(&self.profile);
        }
    }

    fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "timeout: {what}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn has_curve(pid: u32, dll: &str, plans: &mut Plans, gamma: Option<f32>) -> bool {
        let mut check = || -> Result<bool> {
            let module = process::find_module(pid, dll)?;
            let plan = plans.get(&module.path)?;
            let process = Process::open_for_reading(pid)?;
            Ok(patch::current(&process, module.base, &plan)? == gamma)
        };
        check().unwrap_or(false)
    }

    fn has_hdr_output(pid: u32, dll: &str, plans: &mut Plans, on: bool) -> bool {
        let mut check = || -> Result<bool> {
            let module = process::find_module(pid, dll)?;
            let plan = plans.get(&module.path)?;
            let output = plan.output.as_ref().expect("output is not supported");
            let process = Process::open_for_reading(pid)?;
            Ok(patch::current_output(&process, module.base, output)? == on)
        };
        check().unwrap_or(false)
    }

    fn follow(index: usize, exe: &str) {
        let (name, dll, label) = BROWSERS[index];
        if !Path::new(exe).exists() {
            println!("{label} is not installed, skipping");
            return;
        }

        // Shows what the watcher did when a test fails.
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_test_writer()
            .try_init();

        let tag = format!("browser_patcher_test_{}_{index}", std::process::id());
        let profile = std::env::temp_dir().join(&tag);
        let plans = &mut Plans::default();

        let (tx, rx) = mpsc::channel();
        let watcher = BrowserWatcher::start_only(&tag, move |status| drop(tx.send(status)));
        watcher.set_gamma(Some(2.2));

        // A browser that starts after the watcher.
        let child = Command::new(exe)
            .arg(format!("--user-data-dir={}", profile.display()))
            .args(["--headless=new", "--no-first-run", "about:blank"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let browser = Browser {
            child,
            exe: name,
            tag: tag.clone(),
            profile,
        };
        let gpu = wait_for("GPU process", || browser.process(Role::Gpu));
        let main = browser.process(Role::Main).unwrap();
        wait_for("patch", || {
            has_curve(gpu, dll, plans, Some(2.2)).then_some(())
        });
        let status = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(status.active, [label]);
        assert!(status.failed.is_empty());
        wait_for("HDR output", || {
            has_hdr_output(main, dll, plans, true).then_some(())
        });

        watcher.set_gamma(Some(2.4));
        wait_for("new gamma", || {
            has_curve(gpu, dll, plans, Some(2.4)).then_some(())
        });
        assert!(has_hdr_output(main, dll, plans, true));

        // Browsers replace a crashed GPU process.
        let killed = Command::new("taskkill")
            .args(["/F", "/PID", &gpu.to_string()])
            .output()
            .unwrap();
        assert!(killed.status.success());
        let gpu = wait_for("new GPU process", || {
            browser.process(Role::Gpu).filter(|pid| *pid != gpu)
        });
        wait_for("patch after a crash", || {
            has_curve(gpu, dll, plans, Some(2.4)).then_some(())
        });
        assert!(has_hdr_output(main, dll, plans, true));

        watcher.set_gamma(None);
        wait_for("restore", || has_curve(gpu, dll, plans, None).then_some(()));
        assert!(has_hdr_output(main, dll, plans, false), "SDR output first");

        // Stopping restores the browser and keeps it running.
        watcher.set_gamma(Some(2.2));
        wait_for("patch", || {
            has_curve(gpu, dll, plans, Some(2.2)).then_some(())
        });
        wait_for("HDR output", || {
            has_hdr_output(main, dll, plans, true).then_some(())
        });
        drop(watcher);
        assert!(has_curve(gpu, dll, plans, None));
        assert!(has_hdr_output(main, dll, plans, false));
        assert_eq!(browser.process(Role::Gpu), Some(gpu));
        assert_eq!(browser.process(Role::Main), Some(main));
        assert!(rx.try_iter().all(|status| status.partial.is_empty()));

        // A change that ended after the code, before the existing color
        // spaces were switched, is completed by the next try.
        let change_code_only = |plans: &mut Plans, gamma: Option<f32>| {
            let module = process::find_module(gpu, dll).unwrap();
            let plan = plans.get(&module.path).unwrap();
            let process = Process::open_for_patching(gpu).unwrap();
            let _suspended = process.suspend().unwrap();
            let changes = patch::prepare(&process, module.base, &plan, gamma).unwrap();
            assert!(!changes.is_empty());
            patch::commit(&process, &changes).unwrap();
            process.flush_code().unwrap();
        };
        for gamma in [Some(2.2), None] {
            change_code_only(plans, gamma);
            let completed = apply(gpu, dll, plans, gamma).unwrap();
            assert!(
                matches!(completed, Outcome::Changed { color_spaces } if color_spaces > 0),
                "{gamma:?}: {completed:?}"
            );
            assert_eq!(apply(gpu, dll, plans, gamma).unwrap(), Outcome::Unchanged);
        }
    }

    #[test]
    #[ignore = "starts the installed browser with a temporary profile"]
    fn follows_edge() {
        follow(
            0,
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        );
    }

    #[test]
    #[ignore = "starts the installed browser with a temporary profile"]
    fn follows_chrome() {
        follow(1, r"C:\Program Files\Google\Chrome\Application\chrome.exe");
    }
}
