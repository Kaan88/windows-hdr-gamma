mod args;
mod capture_state;
mod patcher;
mod registry;
mod startup;
mod tray;
mod winapi;

use std::{path::Path, process::exit, time::Duration};

use anyhow::{Ok, Result, anyhow};
use clap::Parser as _;
use shader_patcher::{
    ShaderPatcher,
    winapi::{ExitWaiter, kill_process_by_name, obtain_debug_privileges, system_path},
};
use tracing::{debug, error, info, level_filters::LevelFilter, warn};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};
use windows::Win32::{
    System::Console::GetConsoleWindow,
    UI::WindowsAndMessaging::{SW_HIDE, ShowWindow},
};

use crate::{
    args::{Args, Commands},
    patcher::{SimplePatcher, build_aho_corasick},
    registry::set_mpo_state,
    startup::{register_startup, unregister_startup},
    tray::{ExitOutcome, request_exit, request_restore, run_in_tray},
};

const DWM_DLL: &str = "dwmcore.dll";

/// The DWM of Windows, not any program that is called `dwm.exe`.
fn dwm_exe() -> Result<String> {
    Ok(system_path("dwm.exe")?)
}

pub fn run() {
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    if let Err(err) = execute(Args::parse()) {
        error!("{}", err);
        exit(1);
    }
}

fn execute(args: Args) -> Result<()> {
    debug!("{:?}", args);

    if let Some(cmd) = &args.command {
        return match cmd {
            Commands::Restore => {
                info!("Enabling MPO (Multi-Plane Overlay)...");
                set_mpo_state(true)?;

                // A running tray app would patch the new DWM again, and would
                // not know that its browsers were restored. It has to do it.
                if request_restore() {
                    info!("The running tray app restores DWM and the web browsers");
                    return Ok(());
                }

                let _ = obtain_debug_privileges();
                info!("Restoring web browsers...");
                if let Err(err) = browser_patcher::apply_to_running(None) {
                    warn!("Failed to restore web browsers: {}", err);
                }

                kill_dwm()?;
                Ok(())
            }
            Commands::Quit { setup } => match request_exit(Duration::from_secs(20)) {
                ExitOutcome::NotRunning => {
                    info!("Windows HDR Gamma is not running in this session.");
                    Ok(())
                }
                ExitOutcome::Exited => {
                    info!("Windows HDR Gamma exited.");
                    if *setup {
                        exit(10);
                    }
                    Ok(())
                }
                ExitOutcome::Busy => Err(anyhow!(
                    "Windows HDR Gamma is still running and did not exit cleanly."
                )),
            },
            Commands::Schedule => register_startup(&args),
            Commands::Unschedule { all, if_present } => unregister_startup(*all, *if_present),
            Commands::Dump {
                big_shaders,
                output_dir,
            } => dump_shaders(output_dir, *big_shaders),
        };
    }

    if let Some(mpo) = args.mpo_state {
        info!(
            "{} Multi-Plane Overlay (MPO)...",
            if mpo { "Enabling" } else { "Disabling" }
        );
        set_mpo_state(mpo)?;
    }

    if args.compatibility_mode {
        let brightness = get_brightness_factor(args.nits, args.brightness)?;

        info!(
            "Patching DWM EOTF to use gamma {:.3} and brightness factor {:.3}...",
            args.gamma, brightness
        );

        patch_dwm(
            &SimplePatcher::new(
                &build_aho_corasick()?,
                args.gamma,
                brightness,
                args.ignore_whitelist,
                args.no_alpha_fix,
            ),
            None,
        )?;
        Ok(())
    } else {
        hide_cmd();
        run_in_tray(args)
    }
}

fn hide_cmd() {
    let _ = unsafe { ShowWindow(GetConsoleWindow(), SW_HIDE) };
}

fn dump_shaders(path: &Path, only_big: bool) -> Result<()> {
    debug!("Obtaining debugging privileges...");
    obtain_debug_privileges()?;

    info!("Dumping shaders to `{}`...", path.to_string_lossy());
    let mut dwm = ShaderPatcher::open_restarted(&dwm_exe()?, DWM_DLL)?;
    if let Err(err) = capture_state::clear_session() {
        warn!("Could not clear capture state: {err}");
    }
    let n = dwm.execute_shader_dump(path, only_big)?;
    info!("{} shaders were dumped", n);
    Ok(())
}

fn kill_dwm() -> Result<()> {
    // Also needed to tell the DWM of this session from those of other users.
    obtain_debug_privileges()?;
    let exe = dwm_exe()?;
    let pid = kill_process_by_name(&exe)?;
    info!("Killed `{}` process with PID {}", exe, pid);
    if let Err(err) = capture_state::clear(pid) {
        warn!("Could not clear capture state: {err}");
    }
    Ok(())
}

/// Patches DWM and returns the means to notice when that DWM ends.
///
/// DWM is restarted for that, unless `successor_of` is the PID of a DWM that
/// has just ended by itself.
fn patch_dwm(patcher: &SimplePatcher, successor_of: Option<u32>) -> Result<ExitWaiter> {
    info!("Obtaining/renewing debugging privileges...");
    obtain_debug_privileges()?;

    let exe = dwm_exe()?;
    let mut dwm = match successor_of {
        Some(old_pid) => {
            let dwm = ShaderPatcher::open_successor(&exe, DWM_DLL, old_pid)?;
            if dwm.is_fresh() {
                dwm
            } else {
                // Only a DWM that is caught while it starts is known to take the patch.
                info!("The new DWM is running already, restarting it...");
                drop(dwm);
                ShaderPatcher::open_restarted(&exe, DWM_DLL)?
            }
        }
        None => ShaderPatcher::open_restarted(&exe, DWM_DLL)?,
    };
    if let Err(err) = capture_state::clear_session() {
        warn!("Could not clear previous capture state: {err}");
    }

    match dwm.execute_patching(patcher)? {
        0 => Err(anyhow!("No shaders were patched!")),
        n => {
            info!("DWM patched, {} shaders affected", n);
            let Some((gamma, brightness)) = patcher.capture_curve() else {
                return Err(anyhow!("No SDR transfer constants were patched!"));
            };
            match dwm.created() {
                std::result::Result::Ok(created) => {
                    if let Err(err) = capture_state::publish(dwm.pid(), created, gamma, brightness)
                    {
                        warn!("Could not publish capture state: {err}");
                    }
                }
                Err(err) => warn!("Could not read DWM creation time for capture state: {err}"),
            }
            Ok(dwm.exit_waiter()?)
        }
    }
}

fn get_brightness_factor(target_nits: Option<f32>, fallback: Option<f32>) -> Result<f32> {
    if let Some(target_nits) = target_nits
        && let Some(reported_nits) = winapi::get_sdr_white_level()?
    {
        let factor = target_nits / reported_nits;
        info!(
            "Assuming SDR white level is {:.1} nits, brightness factor is {:.3}",
            reported_nits, factor
        );
        return Ok(factor);
    }

    // dwm_eotf compatible multiplier
    Ok(fallback.unwrap_or(1.0).sqrt())
}
