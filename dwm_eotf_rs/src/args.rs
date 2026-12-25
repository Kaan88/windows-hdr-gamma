const DEFAULT_GAMMA: f32 = 2.2;
const DEFAULT_WAIT_TIME: f32 = 5.0;

/// A number above zero. Zero, negative numbers, NaN and infinity make no
/// curve, and a browser that got such a curve could not be restored.
fn positive(text: &str) -> Result<f32, String> {
    match text.parse::<f32>() {
        Ok(value) if value.is_finite() && value > 0.0 => Ok(value),
        Ok(_) => Err("must be a number above zero".into()),
        Err(error) => Err(error.to_string()),
    }
}

/// A time span in seconds: zero or more.
fn seconds(text: &str) -> Result<f32, String> {
    match text.parse::<f32>() {
        Ok(value) if value.is_finite() && value >= 0.0 => Ok(value),
        Ok(_) => Err("must be zero or more".into()),
        Err(error) => Err(error.to_string()),
    }
}

#[derive(Debug, clap::Parser)]
#[command(version, about, long_about = None)]
pub struct Args {
    /// Exponent to use during EOTF patching
    #[arg(default_value_t = DEFAULT_GAMMA, value_parser = positive)]
    pub gamma: f32,

    /// Patch DWM and exit (disables tray mode)
    #[arg(short, long)]
    pub compatibility_mode: bool,

    /// Optional Multi-Plane Overlay toggle (set to false to prevent some apps from bypassing DWM)
    #[arg(short, long)]
    pub mpo_state: Option<bool>,

    /// Optional target SDR brightness in nits (depends on display setup, see ReadMe)
    #[arg(short, long, value_parser = positive)]
    pub nits: Option<f32>,

    /// Patch every shader that contains sRGB EOTF or alpha correction patterns
    #[arg(short, long)]
    pub ignore_whitelist: bool,

    /// Prevent automatic patching on app start (tray mode only)
    #[arg(short, long)]
    pub skip_patching: bool,

    /// Delay (in seconds) before patching on start (tray mode only)
    #[arg(short, long, default_value_t = DEFAULT_WAIT_TIME, value_parser = seconds)]
    pub wait_time: f32,

    /// Optional brightness multiplier (legacy dwm_eotf compatible factor)
    #[arg(long, value_parser = positive)]
    pub brightness: Option<f32>,

    /// Disable alpha correction fix when increasing brightness (see ReadMe)
    #[arg(long)]
    pub no_alpha_fix: bool,

    /// Leave web browsers alone, see ReadMe (tray mode only)
    #[arg(long)]
    pub no_browsers: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, clap::Subcommand)]
pub enum Commands {
    /// Dumps DWM's original shaders as DXBC
    Dump {
        /// Prevents recursive dumping of sub-shaders
        #[arg(short, long)]
        big_shaders: bool,

        /// Target directory for dumped DXBC files
        #[arg(short, long, default_value = "shaders/dumped")]
        output_dir: std::path::PathBuf,
    },

    /// Restores original sRGB EOTF and enables Multi-Plane Overlay
    Restore,

    /// Stops a running tray instance cleanly and restores DWM and browsers
    Quit {
        /// Report whether a running instance was stopped (exit code 10) for installer upgrades
        #[arg(long, hide = true)]
        setup: bool,
    },

    /// Creates a task ('windows-hdr-gamma') that runs the app on user logon
    Schedule,

    /// Removes the startup task from Task Scheduler
    Unschedule {
        /// Remove the task for all users
        #[arg(short, long)]
        all: bool,

        /// Succeed even if no startup task is registered
        #[arg(long)]
        if_present: bool,
    },
}

impl Args {
    pub fn serialize_args(&self) -> String {
        let mut arguments = Vec::with_capacity(6);

        if self.ignore_whitelist {
            arguments.push("-i".to_string());
        }

        if self.skip_patching {
            arguments.push("-s".to_string());
        }

        if self.compatibility_mode {
            arguments.push("-c".to_string());
        }

        if let Some(mpo) = self.mpo_state {
            arguments.push(format!("-m {}", mpo));
        }

        if self.wait_time != DEFAULT_WAIT_TIME {
            arguments.push(format!("-w {:.1}", self.wait_time));
        }

        if let Some(nits) = self.nits {
            arguments.push(format!("-n {:.1}", nits));
        }

        if let Some(brightness) = self.brightness {
            arguments.push(format!("--brightness {:.3}", brightness));
        }

        if self.no_alpha_fix {
            arguments.push("--no-alpha-fix".to_string());
        }

        if self.no_browsers {
            arguments.push("--no-browsers".to_string());
        }

        arguments.push(format!("{:.3}", self.gamma));
        arguments.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    #[test]
    fn rejects_numbers_that_make_no_curve() {
        let parse = |args: &[&str]| Args::try_parse_from([&["dwm_eotf_rs"], args].concat());

        assert_eq!(parse(&[]).unwrap().gamma, DEFAULT_GAMMA);
        assert_eq!(parse(&["2.4"]).unwrap().gamma, 2.4);
        for gamma in ["0", "-0", "NaN", "inf", "1e40", "two"] {
            assert!(parse(&[gamma]).is_err(), "gamma {gamma}");
        }
        assert!(parse(&["--", "-2.2"]).is_err());

        assert_eq!(parse(&["-n", "200"]).unwrap().nits, Some(200.0));
        assert!(parse(&["-n", "0"]).is_err());
        assert!(parse(&["--brightness", "NaN"]).is_err());

        assert_eq!(parse(&["-w", "0"]).unwrap().wait_time, 0.0);
        assert!(parse(&["-w", "NaN"]).is_err());
        assert!(parse(&["-w", "inf"]).is_err());
    }
}
