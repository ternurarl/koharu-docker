//! Command line arguments for the `koharu` binary.

use crate::panic;

#[derive(Debug, clap::Parser)]
#[command(version, about)]
pub struct Cli {
    /// Run the headless HTTP server instead of the desktop GUI.
    #[arg(long)]
    pub headless: bool,

    /// Bind address for the headless server.
    ///
    /// The default is loopback: the server has no authentication, so an
    /// unconfigured start must not answer the local network. The container
    /// image passes 0.0.0.0 explicitly because its port mapping needs it.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Bind port for the headless server.
    #[arg(long, default_value_t = 4000)]
    pub port: u16,

    /// Persistent data directory (projects + model packages).
    #[arg(long)]
    pub data: Option<std::path::PathBuf>,

    /// CPU-only mode: initialize only Torch (skip llama.cpp / stable-diffusion),
    /// for remote-provider translation without a GPU.
    #[arg(long, conflicts_with = "gpu")]
    pub cpu: bool,

    /// Initialize Torch + stable-diffusion for iGPU inpainting, skipping
    /// llama.cpp (remote-provider translation).
    #[arg(long)]
    pub gpu: bool,
}

impl Cli {
    /// How the process reacts to a panic. The desktop app closes on one; the
    /// headless server keeps serving the other requests and tasks.
    pub fn panic_mode(&self) -> panic::Mode {
        if self.headless {
            panic::Mode::Headless
        } else {
            panic::Mode::Desktop
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn headless_defaults_to_loopback() {
        let cli = Cli::try_parse_from(["koharu", "--headless"]).expect("headless parses");
        assert_eq!(cli.host, "127.0.0.1");
        assert_eq!(cli.port, 4000);
        assert!(cli.data.is_none());
        assert!(!cli.cpu);
        assert!(!cli.gpu);
    }

    #[test]
    fn explicit_host_still_overrides_the_default() {
        // The container CMD relies on this to expose the mapped port.
        let cli = Cli::try_parse_from(["koharu", "--headless", "--host", "0.0.0.0"])
            .expect("explicit host parses");
        assert_eq!(cli.host, "0.0.0.0");
    }

    #[test]
    fn cpu_and_gpu_are_rejected_together() {
        let error = Cli::try_parse_from(["koharu", "--headless", "--cpu", "--gpu"])
            .expect_err("--cpu and --gpu must not be accepted together");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn each_mode_flag_is_accepted_alone() {
        let cpu = Cli::try_parse_from(["koharu", "--headless", "--cpu"]).expect("--cpu parses");
        assert!(cpu.cpu && !cpu.gpu);
        let gpu = Cli::try_parse_from(["koharu", "--headless", "--gpu"]).expect("--gpu parses");
        assert!(gpu.gpu && !gpu.cpu);
    }

    #[test]
    fn headless_selects_the_headless_panic_mode() {
        let cli = Cli::try_parse_from(["koharu", "--headless"]).expect("headless parses");
        assert_eq!(cli.panic_mode(), panic::Mode::Headless);
    }

    #[test]
    fn the_desktop_default_selects_the_desktop_panic_mode() {
        let cli = Cli::try_parse_from(["koharu"]).expect("no arguments parse");
        assert_eq!(cli.panic_mode(), panic::Mode::Desktop);
    }
}
