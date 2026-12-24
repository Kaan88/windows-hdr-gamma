//! Checks and tests browser support without touching DWM.
//!
//! ```text
//! browser_curve status                       which curve do running browsers use?
//! browser_curve check <dll>...               is this browser version supported?
//! browser_curve set <pid> <dll name> <gamma|off>   change one GPU process
//! browser_curve watch <gamma> <seconds>      change all browsers, then restore
//! ```

use std::{thread::sleep, time::Duration};

use browser_patcher::{BrowserWatcher, Plans, analyze, apply};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    match args.as_slice() {
        ["check", dlls @ ..] if !dlls.is_empty() => {
            let mut failed = false;
            for dll in dlls {
                let start = std::time::Instant::now();
                match analyze(&std::fs::read(dll)?) {
                    Ok(plan) => println!(
                        "supported: {dll}\n  {} places to patch, {} left alone, sRGB at {:#X}, \
                         curve at {:#X}, {:.1?}",
                        plan.sites.len(),
                        plan.unpaired,
                        plan.srgb_rva,
                        plan.slack_rva,
                        start.elapsed()
                    ),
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
            for gpu in found {
                match &gpu.curve {
                    Ok(curve) => println!("{} (PID {}): {}", gpu.browser, gpu.pid, describe(curve)),
                    Err(error) => println!("{} (PID {}): {error}", gpu.browser, gpu.pid),
                }
                for (kind, count) in &gpu.color_spaces {
                    match kind {
                        Ok(curve) => println!("  {count} color spaces with {}", describe(curve)),
                        Err(other) => println!("  {count} color spaces with [{other}]"),
                    }
                }
            }
        }
        ["watch", gamma, seconds] => {
            let watcher = BrowserWatcher::start(|status| println!("{status:?}"));
            watcher.set_gamma(Some(gamma.parse()?));
            sleep(Duration::from_secs(seconds.parse()?));
            drop(watcher);
            println!("restored");
        }
        _ => println!(
            "usage: browser_curve status | check <dll>... | set <pid> <dll name> <gamma|off> | \
             watch <gamma> <seconds>"
        ),
    }
    Ok(())
}
