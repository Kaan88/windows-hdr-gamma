//! Makes running Chromium browsers decode SDR content with a gamma curve.
//!
//! While HDR or wide gamut content is visible, a browser converts SDR content
//! to HDR by itself and DWM (patched or not) never sees the SDR original. This
//! crate changes the curve that the browser's GPU process uses for that. Plain
//! SDR windows are still composed by DWM and are not affected.
//!
//! Only the memory of the GPU process is changed, never a file on disk.

mod analysis;
mod patch;
mod process;

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};

use tracing::{debug, info, warn};

pub use analysis::{Plan, analyze};
use process::Process;

const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// A starting process may not have loaded the browser DLL yet.
const MAX_ATTEMPTS: u32 = 20;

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
        matches!(self, Self::Unsupported(_) | Self::Mismatch(_))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// What [`apply`] did to a process.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// It already was in the wanted state.
    Unchanged,
    /// Number of existing color spaces that were switched over.
    Changed { color_spaces: usize },
}

/// Sets the SDR curve of one GPU process; `None` restores the original.
pub fn apply(pid: u32, dll: &str, plans: &mut Plans, gamma: Option<f32>) -> Result<Outcome> {
    let module = process::find_module(pid, dll)?;
    let plan = plans.get(&module.path)?;
    let process = Process::open_for_patching(pid)?;

    if patch::prepare(&process, module.base, &plan, gamma)?.is_empty() {
        return Ok(Outcome::Unchanged);
    }

    let changes = {
        // Suspended only for the code changes, which takes a few milliseconds.
        let _suspended = process.suspend()?;
        let changes = patch::prepare(&process, module.base, &plan, gamma)?;
        patch::commit(&process, &changes)?;
        process.flush_code()?;
        changes
    };

    let color_spaces = process.update_color_spaces(&changes.stale, &changes.target)?;
    Ok(Outcome::Changed { color_spaces })
}

/// What [`inspect`] found in one GPU process.
#[derive(Debug)]
pub struct Inspection {
    pub pid: u32,
    pub browser: &'static str,
    /// The curve its code uses for new color spaces; `None` is the original.
    pub curve: Result<Option<f32>>,
    /// Existing BT.709 color spaces by curve (`None` is the original sRGB
    /// one, text is anything else), with how many there are.
    pub color_spaces: Vec<(std::result::Result<Option<f32>, String>, usize)>,
}

/// Looks at the GPU processes of all running browsers. Nothing is written.
pub fn inspect() -> Result<Vec<Inspection>> {
    let mut plans = Plans::default();
    let mut found = Vec::new();

    for (pid, exe) in process::list_processes()? {
        let Some((_, dll, browser)) = BROWSERS
            .iter()
            .find(|(name, ..)| exe.eq_ignore_ascii_case(name))
        else {
            continue;
        };
        if !process::command_line(pid).is_ok_and(|line| line.contains("--type=gpu-process")) {
            continue;
        }

        let mut tally: Vec<(std::result::Result<Option<f32>, String>, usize)> = Vec::new();
        let curve = (|| {
            let module = process::find_module(pid, dll)?;
            let plan = plans.get(&module.path)?;
            let process = Process::open_for_reading(pid)?;

            process.for_each_color_space(|_, transfer| {
                let transfer: analysis::Transfer = transfer.try_into().unwrap();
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

        found.push(Inspection {
            pid,
            browser,
            curve,
            color_spaces: tally,
        });
    }
    Ok(found)
}

type Stamp = (u64, Option<SystemTime>);

/// Analysis results for the DLL files seen so far.
#[derive(Default)]
pub struct Plans(HashMap<PathBuf, (Stamp, std::result::Result<Arc<Plan>, String>)>);

impl Plans {
    fn get(&mut self, path: &Path) -> Result<Arc<Plan>> {
        let metadata = fs::metadata(path)?;
        let stamp = (metadata.len(), metadata.modified().ok());

        if let Some((known, result)) = self.0.get(path)
            && *known == stamp
        {
            return result.clone().map_err(Error::Unsupported);
        }

        debug!("Analyzing `{}`...", path.display());
        let result = match analyze(&fs::read(path)?) {
            Ok(plan) => {
                info!(
                    "`{}` is supported ({} places to patch)",
                    path.display(),
                    plan.sites.len()
                );
                Ok(Arc::new(plan))
            }
            Err(Error::Unsupported(reason)) => Err(reason),
            Err(error) => return Err(error),
        };
        self.0.insert(path.into(), (stamp, result.clone()));
        result.map_err(Error::Unsupported)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    /// Not the GPU process; never touched.
    Ignored,
    /// Not done yet, with the number of failed attempts.
    Pending(u32),
    /// Has this curve.
    Done(Option<f32>),
    /// Could not be set to this curve.
    Failed(Option<f32>),
}

#[derive(Default)]
struct Watcher {
    /// Only touch browsers with this text in their command line (for tests).
    only: Option<String>,
    plans: Plans,
    processes: HashMap<u32, (usize, State)>,
}

impl Watcher {
    /// Brings all running browsers to the wanted state.
    fn poll(&mut self, gamma: Option<f32>) -> Result<()> {
        let running: HashMap<u32, usize> = process::list_processes()?
            .into_iter()
            .filter_map(|(pid, exe)| {
                let browser = BROWSERS
                    .iter()
                    .position(|(name, ..)| exe.eq_ignore_ascii_case(name))?;
                Some((pid, browser))
            })
            .collect();

        self.processes
            .retain(|pid, (browser, _)| running.get(pid) == Some(browser));

        for (pid, browser) in running {
            let state = self
                .processes
                .get(&pid)
                .map_or(State::Pending(0), |(_, state)| *state);
            let state = match state {
                State::Ignored => continue,
                State::Done(current) | State::Failed(current) if current == gamma => continue,
                State::Pending(attempts) => self.update(pid, browser, attempts, gamma),
                _ => self.update(pid, browser, 0, gamma),
            };
            self.processes.insert(pid, (browser, state));
        }
        Ok(())
    }

    fn update(&mut self, pid: u32, browser: usize, attempts: u32, gamma: Option<f32>) -> State {
        let (_, dll, name) = BROWSERS[browser];

        match process::command_line(pid) {
            Ok(line)
                if line.contains("--type=gpu-process")
                    && self.only.as_ref().is_none_or(|only| line.contains(only)) => {}
            Err(_) if attempts + 1 < MAX_ATTEMPTS => return State::Pending(attempts + 1),
            _ => return State::Ignored,
        }

        match apply(pid, dll, &mut self.plans, gamma) {
            Ok(outcome) => {
                if let Outcome::Changed { color_spaces } = outcome {
                    match gamma {
                        Some(gamma) => info!("{name} (PID {pid}) now uses gamma {gamma:.3}"),
                        None => info!("{name} (PID {pid}) uses its original curve again"),
                    }
                    debug!("Switched {color_spaces} existing color spaces");
                }
                State::Done(gamma)
            }
            Err(error) if error.is_final() || attempts + 1 >= MAX_ATTEMPTS => {
                if gamma.is_some() {
                    warn!("{name} (PID {pid}) was left unchanged: {error}");
                } else {
                    debug!("{name} (PID {pid}) was left unchanged: {error}");
                }
                State::Failed(gamma)
            }
            Err(error) => {
                debug!("{name} (PID {pid}) is not ready: {error}");
                State::Pending(attempts + 1)
            }
        }
    }

    /// Names of the browsers that run with a gamma curve, and of those where
    /// that failed.
    fn status(&self) -> Status {
        let mut browsers = BTreeMap::new();
        for (browser, state) in self.processes.values() {
            let failed = match state {
                State::Done(Some(_)) => false,
                State::Failed(Some(_)) => true,
                _ => continue,
            };
            *browsers.entry(BROWSERS[*browser].2).or_insert(false) |= failed;
        }
        let names = |wanted| {
            browsers
                .iter()
                .filter(|(_, failed)| **failed == wanted)
                .map(|(name, _)| *name)
                .collect()
        };
        Status {
            active: names(false),
            failed: names(true),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Status {
    pub active: Vec<&'static str>,
    pub failed: Vec<&'static str>,
}

/// Sets the curve of all browsers that are running right now.
pub fn apply_to_running(gamma: Option<f32>) -> Result<()> {
    Watcher::default().poll(gamma)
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

    fn start_with(mut watcher: Watcher, on_status: impl Fn(Status) + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let thread_shared = shared.clone();

        let thread = thread::spawn(move || {
            let mut last_status = Status::default();
            loop {
                let request = *thread_shared.request();
                if request.stop {
                    if let Err(error) = watcher.poll(None) {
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

    struct Browser(Child, PathBuf);

    impl Drop for Browser {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
            thread::sleep(Duration::from_secs(2));
            let _ = fs::remove_dir_all(&self.1);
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

    fn gpu_process(exe: &str, profile: &str) -> Option<u32> {
        let processes = process::list_processes().unwrap();
        processes.into_iter().find_map(|(pid, name)| {
            let line = (name == exe).then(|| process::command_line(pid).ok())??;
            (line.contains("--type=gpu-process") && line.contains(profile)).then_some(pid)
        })
    }

    fn has_curve(pid: u32, dll: &str, plans: &mut Plans, gamma: Option<f32>) -> bool {
        let mut check = || -> Result<bool> {
            let module = process::find_module(pid, dll)?;
            let plan = plans.get(&module.path)?;
            let process = Process::open_for_patching(pid)?;
            Ok(patch::prepare(&process, module.base, &plan, gamma)?.is_empty())
        };
        check().unwrap_or(false)
    }

    fn follow(index: usize, exe: &str) {
        let (name, dll, label) = BROWSERS[index];
        if !Path::new(exe).exists() {
            println!("{label} is not installed, skipping");
            return;
        }

        let tag = format!("browser_patcher_test_{}_{index}", std::process::id());
        let profile = std::env::temp_dir().join(&tag);
        let plans = &mut Plans::default();

        let (tx, rx) = mpsc::channel();
        let only = Watcher {
            only: Some(tag.clone()),
            ..Default::default()
        };
        let watcher = BrowserWatcher::start_with(only, move |status| tx.send(status).unwrap());
        watcher.set_gamma(Some(2.2));

        // A browser that starts after the watcher.
        let child = Command::new(exe)
            .arg(format!("--user-data-dir={}", profile.display()))
            .args(["--headless=new", "--no-first-run", "about:blank"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _browser = Browser(child, profile);
        let gpu = wait_for("GPU process", || gpu_process(name, &tag));
        wait_for("patch", || {
            has_curve(gpu, dll, plans, Some(2.2)).then_some(())
        });
        let status = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((status.active, status.failed), (vec![label], vec![]));

        watcher.set_gamma(Some(2.4));
        wait_for("new gamma", || {
            has_curve(gpu, dll, plans, Some(2.4)).then_some(())
        });

        // Browsers replace a crashed GPU process.
        let killed = Command::new("taskkill")
            .args(["/F", "/PID", &gpu.to_string()])
            .output()
            .unwrap();
        assert!(killed.status.success());
        let gpu = wait_for("new GPU process", || {
            gpu_process(name, &tag).filter(|pid| *pid != gpu)
        });
        wait_for("patch after a crash", || {
            has_curve(gpu, dll, plans, Some(2.4)).then_some(())
        });

        watcher.set_gamma(None);
        wait_for("restore", || has_curve(gpu, dll, plans, None).then_some(()));

        // Stopping restores the browser and keeps it running.
        watcher.set_gamma(Some(2.2));
        wait_for("patch", || {
            has_curve(gpu, dll, plans, Some(2.2)).then_some(())
        });
        drop(watcher);
        assert!(has_curve(gpu, dll, plans, None));
        assert_eq!(gpu_process(name, &tag), Some(gpu));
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
