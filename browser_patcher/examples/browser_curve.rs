//! Checks and tests browser support without touching DWM.
//!
//! ```text
//! browser_curve status                       which curve do running browsers use?
//! browser_curve check <dll>...               is this browser version supported?
//! browser_curve set <pid> <dll name> <gamma|off>   change one GPU process
//! browser_curve output <pid> <dll name> <on|off>   change one main process
//! browser_curve watch <gamma> <seconds> [text]   change all browsers (or those with
//!                                            the text in their command line), then restore
//! ```

use std::{thread::sleep, time::Duration};

use browser_patcher::{BrowserWatcher, Details, Plans, analyze, apply, apply_output};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    match args.as_slice() {
        ["check", dlls @ ..] if !dlls.is_empty() => {
            let mut failed = false;
            for dll in dlls {
                let start = std::time::Instant::now();
                match analyze(&std::fs::read(dll)?) {
                    Ok(plan) => {
                        println!(
                            "supported: {dll}\n  {} places to patch, {} left alone, sRGB at \
                             {:#X}, curve at {:#X}, {:.1?}",
                            plan.sites.len(),
                            plan.unpaired,
                            plan.srgb_rva,
                            plan.slack_rva,
                            start.elapsed()
                        );
                        match &plan.output {
                            Ok(output) => {
                                println!(
                                    "  output helper at {:#X}, jump {:02X?}",
                                    output.helper_rva, output.hook
                                );
                                for (rva, bytes) in &output.stub {
                                    println!("  stub at {rva:#X}: {bytes:02X?}");
                                }
                            }
                            Err(reason) => {
                                failed = true;
                                println!("  output is NOT supported: {reason}");
                            }
                        }
                    }
                    Err(error) => {
                        failed = true;
                        println!("NOT supported: {dll}\n  {error}");
                    }
                }
            }
            if failed {
                std::process::exit(1);
            }
        }
        ["set", pid, dll, gamma] => {
            let gamma = match *gamma {
                "off" => None,
                gamma => Some(gamma.parse()?),
            };
            let start = std::time::Instant::now();
            let outcome = apply(pid.parse()?, dll, &mut Plans::default(), gamma)?;
            println!("{outcome:?} in {:.1?}", start.elapsed());
        }
        ["status"] => {
            let describe = |curve: &Option<f32>| match curve {
                Some(gamma) => format!("gamma {gamma}"),
                None => "original sRGB".to_string(),
            };
            let found = browser_patcher::inspect()?;
            if found.is_empty() {
                println!("no supported browser is running");
            }
            for process in found {
                let (browser, pid) = (process.browser, process.pid);
                match &process.details {
                    Details::Main { hdr_output } => match hdr_output {
                        Ok(true) => println!("{browser} (PID {pid}): SDR pages go out as HDR"),
                        Ok(false) => println!("{browser} (PID {pid}): SDR pages go out as SDR"),
                        Err(error) => println!("{browser} (PID {pid}): {error}"),
                    },
                    Details::Gpu {
                        curve,
                        color_spaces,
                    } => {
                        match curve {
                            Ok(curve) => println!("{browser} GPU (PID {pid}): {}", describe(curve)),
                            Err(error) => println!("{browser} GPU (PID {pid}): {error}"),
                        }
                        for (kind, count) in color_spaces {
                            match kind {
                                Ok(curve) => {
                                    println!("  {count} color spaces with {}", describe(curve))
                                }
                                Err(other) => println!("  {count} color spaces with [{other}]"),
                            }
                        }
                    }
                }
            }
        }
        ["output", pid, dll, state @ ("on" | "off")] => {
            let start = std::time::Instant::now();
            let outcome = apply_output(pid.parse()?, dll, &mut Plans::default(), *state == "on")?;
            println!("{outcome:?} in {:.1?}", start.elapsed());
        }
        ["watch", gamma, seconds, only @ ..] => {
            let watcher = match only {
                [text] => BrowserWatcher::start_only(text, |status| println!("{status:?}")),
                _ => BrowserWatcher::start(|status| println!("{status:?}")),
            };
            watcher.set_gamma(Some(gamma.parse()?));
            sleep(Duration::from_secs(seconds.parse()?));
            drop(watcher);
            println!("restored");
        }
        _ => println!(
            "usage: browser_curve status | check <dll>... | set <pid> <dll name> <gamma|off> | \
             output <pid> <dll name> <on|off> | watch <gamma> <seconds> [text]"
        ),
    }
    Ok(())
}
