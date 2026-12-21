use std::error::Error;

use clap::{Parser, ValueEnum};
#[cfg(feature = "desktop")]
use fft_plug::dsp::DspConfig;
use fft_plug::dsp::{BandAggregation, DynamicsProfile};

#[cfg(feature = "desktop")]
mod audio;
#[cfg(feature = "desktop")]
mod render;
#[cfg(feature = "desktop")]
mod shell;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Mode {
    // Debug: 2026-12-12 19:43 - 默认显示填充频谱
    Area,
    Bars,
    Curve,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DynamicsArg {
    Soft,
    Balanced,
    Punchy,
}

// AI Fix - 2026-12-01 11:16 - 增加频段聚合方式对照参数
#[derive(Clone, Copy, Debug, ValueEnum)]
enum AggregationArg {
    Max,
    Rms,
}

impl From<AggregationArg> for BandAggregation {
    fn from(value: AggregationArg) -> Self {
        match value {
            AggregationArg::Max => Self::Max,
            AggregationArg::Rms => Self::Rms,
        }
    }
}

impl From<DynamicsArg> for DynamicsProfile {
    fn from(value: DynamicsArg) -> Self {
        match value {
            DynamicsArg::Soft => Self::Soft,
            DynamicsArg::Balanced => Self::Balanced,
            DynamicsArg::Punchy => Self::Punchy,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "fft-plug",
    version,
    about = "PipeWire default-output spectrum visualizer for niri"
)]
struct Cli {
    #[arg(long, value_enum, default_value = "area")]
    mode: Mode,

    /// Choose the DSP attack/release response profile.
    // AI Fix - 2026-12-01 11:24 - 默认使用较平缓的动态响应
    #[arg(long, value_enum, default_value = "balanced")]
    dynamics: DynamicsArg,

    /// Choose how FFT bins are combined within each frequency band.
    #[arg(long, value_enum, default_value = "max")]
    aggregation: AggregationArg,

    /// Print one low-frequency diagnostic snapshot per second.
    #[arg(long)]
    debug: bool,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("fft-plug: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();

    #[cfg(feature = "desktop")]
    {
        let config = DspConfig::default().with_dynamics(cli.dynamics.into());
        let pipeline =
            fft_plug::pipeline::Pipeline::start_with_aggregation(config, cli.aggregation.into())?;
        let status = std::sync::Arc::new(audio::AudioStatus::new());
        let mut capture =
            match audio::AudioCapture::start(pipeline.ring(), std::sync::Arc::clone(&status)) {
                Ok(capture) => capture,
                Err(error) => {
                    pipeline.shutdown();
                    return Err(error.into());
                }
            };
        let mode = match cli.mode {
            Mode::Area => render::RenderMode::Area,
            Mode::Bars => render::RenderMode::Bars,
            Mode::Curve => render::RenderMode::Curve,
        };
        let shell_result = shell::run(mode, std::sync::Arc::clone(&pipeline), status, cli.debug);
        let capture_result = capture.stop();
        pipeline.shutdown();
        shell_result?;
        capture_result?;
        Ok(())
    }

    #[cfg(not(feature = "desktop"))]
    {
        let _ = cli;
        Err("fft-plug was built without the desktop feature".into())
    }
}
