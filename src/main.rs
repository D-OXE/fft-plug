use std::error::Error;

use clap::{Parser, ValueEnum};
#[cfg(feature = "desktop")]
use fft_plug::dsp::{AnalysisOptions, DspConfig};
use fft_plug::dsp::{BandAggregation, DynamicsProfile};

#[cfg(feature = "desktop")]
mod audio;
#[cfg(feature = "desktop")]
mod render;
// Debug: 2026-12-25 16:53 - 无 desktop 时也运行独立颜色测试
#[cfg(all(test, not(feature = "desktop")))]
#[path = "render/color.rs"]
mod color;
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
    // Debug: 2026-12-25 16:53 - 单独选择带宽补偿
    Energy,
}

impl From<AggregationArg> for BandAggregation {
    fn from(value: AggregationArg) -> Self {
        match value {
            AggregationArg::Max => Self::Max,
            AggregationArg::Rms => Self::Rms,
            AggregationArg::Energy => Self::Energy,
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

    // Debug: 2026-12-25 16:53 - 独立启用分析实验与节能上限
    /// Use slow automatic gain with an absolute noise gate.
    #[arg(long)]
    agc: bool,

    /// Double the FFT grid without lengthening the physical window.
    #[arg(long)]
    zero_pad: bool,

    /// Spectral tilt in dB/octave around 1 kHz (0 to 4.5).
    #[arg(long, default_value = "0", value_parser = parse_tilt)]
    tilt: f32,

    /// Use the original HSL palette and bass-only Area pulse.
    #[arg(long)]
    classic: bool,

    /// Limit active redraws on the GTK frame clock (10 to 1000).
    #[arg(long, value_parser = clap::value_parser!(u32).range(10..=1000))]
    max_fps: Option<u32>,

    /// Print one low-frequency diagnostic snapshot per second.
    #[arg(long)]
    debug: bool,
}

fn parse_tilt(input: &str) -> Result<f32, &'static str> {
    input
        .parse::<f32>()
        .ok()
        .filter(|v| (0.0..=4.5).contains(v))
        .ok_or("expected 0..=4.5 dB/oct")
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
        // Debug: 2026-12-25 16:53 - 新聚合、Tilt 或动态量程启用时跳过固定 Area 增益
        let options = AnalysisOptions {
            aggregation: cli.aggregation.into(),
            agc: cli.agc,
            zero_pad: cli.zero_pad,
            tilt_db_per_octave: cli.tilt,
        };
        let pipeline = fft_plug::pipeline::Pipeline::start_with_options(config, options)?;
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
        let visual = render::VisualOptions {
            classic: cli.classic,
            area_eq: options.aggregation != BandAggregation::Energy && !cli.agc && cli.tilt == 0.0,
        };
        let shell_result = shell::run(
            mode,
            visual,
            cli.max_fps,
            std::sync::Arc::clone(&pipeline),
            status,
            cli.debug,
        );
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

// Debug: 2026-12-25 16:56 - 校验实验开关独立性与数值边界
#[test]
fn cli_preserves_defaults_and_rejects_invalid_limits() {
    let cli = Cli::try_parse_from(["fft-plug"]).expect("defaults");
    assert!(matches!(cli.aggregation, AggregationArg::Max));
    assert!(!cli.agc && !cli.zero_pad && !cli.classic && cli.max_fps.is_none());
    assert_eq!(cli.tilt, 0.0);
    let cli = Cli::try_parse_from([
        "fft-plug",
        "--aggregation",
        "energy",
        "--zero-pad",
        "--agc",
        "--tilt",
        "1.5",
        "--max-fps",
        "60",
    ])
    .expect("preview");
    assert!(matches!(cli.aggregation, AggregationArg::Energy));
    assert!(cli.agc && cli.zero_pad);
    assert_eq!(cli.max_fps, Some(60));
    assert_eq!(cli.tilt, 1.5);
    for (arg, value) in [("--tilt", "NaN"), ("--tilt", "4.6"), ("--max-fps", "0")] {
        assert!(Cli::try_parse_from(["fft-plug", arg, value]).is_err());
    }
}
