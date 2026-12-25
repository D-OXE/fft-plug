use std::error::Error;
use std::fmt;
use std::sync::Arc;

use realfft::{RealFftPlanner, RealToComplex};
use rustfft::num_complex::Complex;

pub const DEFAULT_FFT_SIZE: usize = 4096;
pub const DEFAULT_HOP_SIZE: usize = 512;
pub const DEFAULT_BAND_COUNT: usize = 64;
pub const DEFAULT_MIN_FREQUENCY: f32 = 20.0;
pub const DEFAULT_MAX_FREQUENCY: f32 = 20_000.0;
// AI Fix - 2026-12-02 10:48 - 将默认显示范围收窄到 -60 至 0 dB
pub const DEFAULT_MIN_DB: f32 = -60.0;
// AI Fix - 2026-12-01 11:24 - 默认采用较平缓的上升和下降时间常数
pub const DEFAULT_ATTACK_SECONDS: f32 = 0.025;
pub const DEFAULT_RELEASE_SECONDS: f32 = 0.15;

// AI Fix - 2026-12-01 11:16 - 提供频段峰值与线性幅度 RMS 的可选聚合
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BandAggregation {
    #[default]
    Max,
    Rms,
    // Debug: 2026-12-25 16:51 - 按物理带宽部分补偿宽频带
    Energy,
}

// Debug: 2026-12-25 16:51 - 将实验选项与原有物理窗长和动态配置分开
#[derive(Clone, Copy, Debug, Default)]
pub struct AnalysisOptions {
    pub aggregation: BandAggregation,
    pub zero_pad: bool,
    pub agc: bool,
    pub tilt_db_per_octave: f32,
}

// Debug: 2026-12-25 16:54 - worker 启动前拒绝无效选项
impl AnalysisOptions {
    pub(crate) fn transform_size(self, window_size: usize) -> Result<usize, DspError> {
        if !(0.0..=4.5).contains(&self.tilt_db_per_octave) {
            return Err(DspError::InvalidConfig(
                "tilt must be in 0..=4.5 dB/oct".into(),
            ));
        }
        window_size
            .checked_mul(if self.zero_pad { 2 } else { 1 })
            .ok_or_else(|| DspError::InvalidConfig("FFT size overflow".into()))
    }
}

// Debug: 2026-12-25 16:51 - 在 worker 静音判定与 FFT 之前共用一次 5 Hz 高通
#[derive(Default)]
pub(crate) struct DcBlocker {
    previous_input: f32,
    previous_output: f32,
    pole: f32,
}

impl DcBlocker {
    pub(crate) fn new(rate: u32) -> Self {
        Self {
            pole: (-std::f32::consts::TAU * 5.0 / rate as f32).exp(),
            ..Self::default()
        }
    }

    pub(crate) fn filter(&mut self, input: &[f32], output: &mut [f32]) -> f32 {
        let mut peak = 0.0_f32;
        for (&sample, dest) in input.iter().zip(output) {
            let x = finite_or(sample, 0.0);
            let y = (x - self.previous_input) + self.pole * self.previous_output;
            self.previous_input = x;
            self.previous_output = if y.is_normal() { y } else { 0.0 };
            *dest = self.previous_output;
            peak = peak.max(dest.abs());
        }
        peak
    }
}

// Debug: 2026-12-25 16:51 - 原始对数谱的正差分与短保持包络，允许 UI 跳过快照
#[derive(Default)]
struct Onset {
    previous: Vec<f32>,
    average: f32,
    hold: f32,
    pulse: f32,
}

impl Onset {
    fn advance(&mut self, levels: &[f32], dt: f32) {
        const FLOOR: f32 = -52.0;
        debug_assert_eq!(self.previous.len(), levels.len());
        let mut sum = 0.0;
        let mut active = false;
        for (prev, &level) in self.previous.iter_mut().zip(levels) {
            let db = level.max(FLOOR);
            active |= db > FLOOR;
            sum += (db - *prev).max(0.0);
            *prev = db;
        }
        let flux = sum / levels.len().max(1) as f32;
        let target = ((flux - 1.5 * self.average - 0.02) / 1.5).clamp(0.0, 1.0);
        self.average += (flux - self.average) * (1.0 - (-dt / 0.25).exp());
        if !active {
            self.pulse = 0.0;
            self.hold = 0.0;
        } else if target >= self.pulse {
            self.pulse = target;
            self.hold = 0.03;
        } else {
            self.pulse *= (-(dt - self.hold).max(0.0) / 0.14).exp();
            self.hold = (self.hold - dt).max(0.0);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DynamicsProfile {
    Soft,
    #[default]
    Balanced,
    Punchy,
}

impl DynamicsProfile {
    pub const fn attack_seconds(self) -> f32 {
        match self {
            Self::Soft => 0.045,
            Self::Balanced => 0.025,
            Self::Punchy => 0.015,
        }
    }

    pub const fn release_seconds(self) -> f32 {
        match self {
            Self::Soft => 0.22,
            Self::Balanced => 0.15,
            Self::Punchy => 0.12,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DspConfig {
    pub fft_size: usize,
    pub hop_size: usize,
    pub band_count: usize,
    pub min_frequency: f32,
    pub max_frequency: f32,
    pub min_db: f32,
    pub attack_seconds: f32,
    pub release_seconds: f32,
}

impl Default for DspConfig {
    fn default() -> Self {
        Self {
            fft_size: DEFAULT_FFT_SIZE,
            hop_size: DEFAULT_HOP_SIZE,
            band_count: DEFAULT_BAND_COUNT,
            min_frequency: DEFAULT_MIN_FREQUENCY,
            max_frequency: DEFAULT_MAX_FREQUENCY,
            min_db: DEFAULT_MIN_DB,
            attack_seconds: DEFAULT_ATTACK_SECONDS,
            release_seconds: DEFAULT_RELEASE_SECONDS,
        }
    }
}

impl DspConfig {
    pub fn with_dynamics(mut self, profile: DynamicsProfile) -> Self {
        self.attack_seconds = profile.attack_seconds();
        self.release_seconds = profile.release_seconds();
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DspError {
    InvalidConfig(String),
    InvalidSampleRate,
    InvalidChannelCount,
    Fft(String),
}

impl fmt::Display for DspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(f, "invalid DSP configuration: {message}"),
            Self::InvalidSampleRate => f.write_str("sample rate must be greater than zero"),
            Self::InvalidChannelCount => f.write_str("channel count must be greater than zero"),
            Self::Fft(message) => write!(f, "FFT processing failed: {message}"),
        }
    }
}

impl Error for DspError {}

#[derive(Clone, Debug, PartialEq)]
pub struct FrequencyBand {
    pub center_hz: f32,
    pub level_db: f32,
    pub normalized_level: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpectrumSnapshot {
    pub sample_rate: u32,
    pub frame_index: u64,
    // Debug: 2026-12-25 16:51 - 传递 AGC 之前的瞬态包络
    pub onset_flux: f32,
    pub bands: Vec<FrequencyBand>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BandRange {
    pub start_bin: usize,
    pub end_bin: usize,
    pub center_hz: f32,
}

impl BandRange {
    pub fn bin_count(&self) -> usize {
        self.end_bin.saturating_sub(self.start_bin) + 1
    }
}

#[derive(Clone, Debug)]
pub struct AttackRelease {
    value: f32,
    attack_seconds: f32,
    release_seconds: f32,
}

impl AttackRelease {
    pub fn new(attack_seconds: f32, release_seconds: f32) -> Result<Self, DspError> {
        if !attack_seconds.is_finite()
            || !release_seconds.is_finite()
            || attack_seconds <= 0.0
            || release_seconds <= 0.0
        {
            return Err(DspError::InvalidConfig(
                "attack and release times must be finite and positive".to_string(),
            ));
        }

        Ok(Self {
            value: 0.0,
            attack_seconds,
            release_seconds,
        })
    }

    pub fn value(&self) -> f32 {
        self.value
    }

    pub fn advance(&mut self, target: f32, elapsed_seconds: f32) -> f32 {
        let target = if target.is_finite() {
            target.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let elapsed_seconds = if elapsed_seconds.is_finite() {
            elapsed_seconds.max(0.0)
        } else {
            0.0
        };
        let time_constant = if target >= self.value {
            self.attack_seconds
        } else {
            self.release_seconds
        };
        let alpha = 1.0 - (-elapsed_seconds / time_constant).exp();
        self.value += (target - self.value) * alpha.clamp(0.0, 1.0);
        self.value = self.value.clamp(0.0, 1.0);
        self.value
    }
}

pub fn mix_interleaved_to_mono(
    input: &[f32],
    channels: usize,
    output: &mut Vec<f32>,
) -> Result<usize, DspError> {
    if channels == 0 {
        return Err(DspError::InvalidChannelCount);
    }

    let frame_count = input.len() / channels;
    output.clear();
    output.resize(frame_count, 0.0);

    for (frame_index, output_sample) in output.iter_mut().enumerate() {
        let start = frame_index * channels;
        let sum = input[start..start + channels]
            .iter()
            .map(|sample| if sample.is_finite() { *sample } else { 0.0 })
            .sum::<f32>();
        *output_sample = (sum / channels as f32).clamp(-1.0, 1.0);
    }

    Ok(frame_count)
}

pub struct Analyzer {
    config: DspConfig,
    // Debug: 2026-12-25 16:51 - 预分配 FFT 工作区与频段校正系数
    options: AnalysisOptions,
    scratch: Vec<Complex<f32>>,
    band_scale: Vec<(f64, f32)>,
    onset: Onset,
    reference_db: f32,
    sample_rate: u32,
    fft: Arc<dyn RealToComplex<f32>>,
    fft_input: Vec<f32>,
    fft_output: Vec<Complex<f32>>,
    window: Vec<f32>,
    window_gain: f32,
    samples: Vec<f32>,
    band_ranges: Vec<BandRange>,
    raw_band_levels: Vec<f32>,
    smoothers: Vec<AttackRelease>,
    frame_index: u64,
}

impl Analyzer {
    pub fn new(sample_rate: u32, config: DspConfig) -> Result<Self, DspError> {
        Self::new_with_aggregation(sample_rate, config, BandAggregation::Max)
    }

    // AI Fix - 2026-12-01 11:16 - 保持原构造器的 Max 默认值并允许选择 RMS
    pub fn new_with_aggregation(
        sample_rate: u32,
        config: DspConfig,
        aggregation: BandAggregation,
    ) -> Result<Self, DspError> {
        Self::with_options(
            sample_rate,
            config,
            AnalysisOptions {
                aggregation,
                ..Default::default()
            },
        )
    }

    // Debug: 2026-12-25 16:51 - 补零仅增加变换点数，Hann 窗增益和 hop 保持原样
    pub fn with_options(
        sample_rate: u32,
        config: DspConfig,
        options: AnalysisOptions,
    ) -> Result<Self, DspError> {
        validate_config(sample_rate, &config)?;
        let fft_size = options.transform_size(config.fft_size)?;
        let padding = fft_size / config.fft_size;
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(fft_size);
        let scratch = fft.make_scratch_vec();
        let fft_input = fft.make_input_vec();
        let fft_output = fft.make_output_vec();

        let window = hann_window(config.fft_size);
        let window_gain = window.iter().sum::<f32>();
        if window_gain <= f32::EPSILON || !window_gain.is_finite() {
            return Err(DspError::InvalidConfig(
                "FFT window has no usable coherent gain".to_string(),
            ));
        }

        let band_ranges = build_band_ranges(
            sample_rate,
            fft_size,
            config.min_frequency,
            config.max_frequency,
            config.band_count,
        );
        // Debug: 2026-12-25 16:51 - 以未补零的等效 bin 数计算能量补偿，避免重复计算插值点
        let band_scale = band_ranges
            .iter()
            .map(|range| {
                let n = range.bin_count() as f64;
                let weight = match options.aggregation {
                    BandAggregation::Max => 1.0,
                    BandAggregation::Rms => 1.0 / n,
                    BandAggregation::Energy => (n / padding as f64).max(1.0).sqrt() / n,
                };
                let tilt = (options.tilt_db_per_octave * (range.center_hz / 1000.0).log2())
                    .clamp(-3.0, 6.0);
                (weight, tilt)
            })
            .collect();
        let smoothers = (0..band_ranges.len())
            .map(|_| AttackRelease::new(config.attack_seconds, config.release_seconds))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            raw_band_levels: vec![config.min_db; band_ranges.len()],
            samples: Vec::with_capacity(config.fft_size),
            config,
            options,
            scratch,
            band_scale,
            onset: Onset {
                previous: vec![-52.0; band_ranges.len()],
                ..Default::default()
            },
            reference_db: 0.0,
            sample_rate,
            fft,
            fft_input,
            fft_output,
            window,
            window_gain,
            band_ranges,
            smoothers,
            frame_index: 0,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn config(&self) -> &DspConfig {
        &self.config
    }

    pub fn band_ranges(&self) -> &[BandRange] {
        &self.band_ranges
    }

    /// Discard samples and smoothing state after a discontinuity in the PCM stream.
    pub fn reset(&mut self) {
        // Debug: 2026-12-25 16:51 - 流中断时清空通量历史与增益
        self.onset.previous.fill(-52.0);
        self.onset.average = 0.0;
        self.onset.hold = 0.0;
        self.onset.pulse = 0.0;
        self.reference_db = 0.0;
        self.samples.clear();
        self.raw_band_levels.fill(self.config.min_db);
        for smoother in &mut self.smoothers {
            smoother.value = 0.0;
        }
    }

    // Debug: 2026-12-25 16:51 - 连续滑窗，仅为本次调用的最后一帧构造不可变快照
    pub fn process(
        &mut self,
        mut mono_samples: &[f32],
    ) -> Result<Option<SpectrumSnapshot>, DspError> {
        let mut complete = false;
        while !mono_samples.is_empty() {
            let take = mono_samples
                .len()
                .min(self.config.fft_size - self.samples.len());
            self.samples
                .extend(mono_samples[..take].iter().map(|&x| finite_or(x, 0.0)));
            mono_samples = &mono_samples[take..];
            if self.samples.len() == self.config.fft_size {
                self.analyze_window()?;
                self.samples.copy_within(self.config.hop_size.., 0);
                self.samples
                    .truncate(self.config.fft_size - self.config.hop_size);
                complete = true;
            }
        }
        Ok(complete.then(|| SpectrumSnapshot {
            sample_rate: self.sample_rate,
            frame_index: self.frame_index,
            onset_flux: self.onset.pulse,
            bands: self
                .band_ranges
                .iter()
                .zip(&self.smoothers)
                .map(|(range, smoother)| {
                    let normalized_level = smoother.value();
                    FrequencyBand {
                        center_hz: range.center_hz,
                        level_db: self.config.min_db * (1.0 - normalized_level),
                        normalized_level,
                    }
                })
                .collect(),
        }))
    }

    fn analyze_window(&mut self) -> Result<(), DspError> {
        for (index, sample) in self.samples.iter().enumerate() {
            self.fft_input[index] = *sample * self.window[index];
        }
        self.fft_input[self.window.len()..].fill(0.0);
        self.fft
            .process_with_scratch(&mut self.fft_input, &mut self.fft_output, &mut self.scratch)
            .map_err(|error| DspError::Fft(error.to_string()))?;

        // Debug: 2026-12-25 16:51 - 单边功率域聚合，每频段仅转换一次 dB
        let gain_squared = f64::from(self.window_gain).powi(2);
        for (i, range) in self.band_ranges.iter().enumerate() {
            let mut power = 0.0_f64;
            for bin in range.start_bin..=range.end_bin {
                let value = self.fft_output[bin];
                let scale = if bin == 0 || bin * 2 == self.fft_input.len() {
                    1.0
                } else {
                    4.0
                };
                let p = (f64::from(value.re).powi(2) + f64::from(value.im).powi(2)) * scale;
                if p.is_finite() {
                    if self.options.aggregation == BandAggregation::Max {
                        power = power.max(p);
                    } else {
                        power += p;
                    }
                }
            }
            let db = 10.0
                * (power * self.band_scale[i].0 / gain_squared)
                    .max(f64::MIN_POSITIVE)
                    .log10();
            self.raw_band_levels[i] = (db as f32).min(0.0);
        }

        // Debug: 2026-12-25 16:51 - 先提取瞬态，再跟踪参考电平，绝对门限阻止增益抬高底噪
        let dt = self.config.hop_size as f32 / self.sample_rate as f32;
        self.onset.advance(&self.raw_band_levels, dt);
        if self.options.agc {
            let peak = self
                .raw_band_levels
                .iter()
                .copied()
                .fold(f32::NEG_INFINITY, f32::max);
            if peak > -52.0 {
                let time = if peak > self.reference_db { 0.3 } else { 4.0 };
                self.reference_db +=
                    (peak.max(-36.0) - self.reference_db) * (1.0 - (-dt / time).exp());
            }
        }
        for (i, &db) in self.raw_band_levels.iter().enumerate() {
            let gate = if self.options.agc {
                ((db + 56.0) / 4.0).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let target = normalize_db(
                db + self.band_scale[i].1 - self.reference_db,
                self.config.min_db,
            );
            self.smoothers[i].advance(gate * target, dt);
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(())
    }
}

fn validate_config(sample_rate: u32, config: &DspConfig) -> Result<(), DspError> {
    if sample_rate == 0 {
        return Err(DspError::InvalidSampleRate);
    }
    if config.fft_size < 4 {
        return Err(DspError::InvalidConfig(
            "FFT size must be at least four samples".to_string(),
        ));
    }
    if config.hop_size == 0 || config.hop_size > config.fft_size {
        return Err(DspError::InvalidConfig(
            "hop size must be between one and the FFT size".to_string(),
        ));
    }
    if config.band_count == 0 {
        return Err(DspError::InvalidConfig(
            "band count must be greater than zero".to_string(),
        ));
    }
    if !config.min_frequency.is_finite()
        || !config.max_frequency.is_finite()
        || config.min_frequency <= 0.0
        || config.max_frequency <= config.min_frequency
    {
        return Err(DspError::InvalidConfig(
            "frequency range must be finite, positive, and increasing".to_string(),
        ));
    }
    if !config.min_db.is_finite() || config.min_db >= 0.0 {
        return Err(DspError::InvalidConfig(
            "minimum dB must be finite and below zero".to_string(),
        ));
    }
    if !config.attack_seconds.is_finite()
        || !config.release_seconds.is_finite()
        || config.attack_seconds <= 0.0
        || config.release_seconds <= 0.0
    {
        return Err(DspError::InvalidConfig(
            "attack and release times must be finite and positive".to_string(),
        ));
    }
    Ok(())
}

fn hann_window(size: usize) -> Vec<f32> {
    let denominator = (size - 1) as f32;
    (0..size)
        .map(|index| 0.5 * (1.0 - (2.0 * std::f32::consts::PI * index as f32 / denominator).cos()))
        .collect()
}

fn build_band_ranges(
    sample_rate: u32,
    fft_size: usize,
    min_frequency: f32,
    max_frequency: f32,
    requested_count: usize,
) -> Vec<BandRange> {
    let bin_width = sample_rate as f32 / fft_size as f32;
    let nyquist_bin = fft_size / 2;
    let nyquist = sample_rate as f32 / 2.0;
    let effective_min = min_frequency.min(nyquist).max(bin_width);
    let effective_max = max_frequency.min(nyquist).max(effective_min);

    let mut active_bins = (1..=nyquist_bin)
        .filter(|bin| {
            let frequency = *bin as f32 * bin_width;
            frequency >= effective_min && frequency <= effective_max
        })
        .collect::<Vec<_>>();

    if active_bins.is_empty() {
        active_bins.push(nyquist_bin.max(1));
    }

    let band_count = requested_count.min(active_bins.len()).max(1);
    let mut boundaries = Vec::with_capacity(band_count + 1);
    boundaries.push(0);
    // AI Fix - 2026-11-16 11:03 - 以几何频率边界生成 bin-aware 对数倍频频段
    let frequency_ratio = effective_max / effective_min;
    for band_index in 1..band_count {
        let position = band_index as f32 / band_count as f32;
        let target_frequency = effective_min * frequency_ratio.powf(position);
        let raw = active_bins.partition_point(|bin| *bin as f32 * bin_width < target_frequency);
        let minimum = boundaries[band_index - 1] + 1;
        let maximum = active_bins.len() - (band_count - band_index);
        boundaries.push(raw.clamp(minimum, maximum));
    }
    boundaries.push(active_bins.len());

    boundaries
        .windows(2)
        .map(|bounds| {
            let start = active_bins[bounds[0]];
            let end = active_bins[bounds[1] - 1];
            let start_frequency = start as f32 * bin_width;
            let end_frequency = end as f32 * bin_width;
            let center_hz = (start_frequency * end_frequency).sqrt();
            BandRange {
                start_bin: start,
                end_bin: end,
                center_hz: finite_or(center_hz, start_frequency),
            }
        })
        .collect()
}

fn normalize_db(level_db: f32, min_db: f32) -> f32 {
    if !level_db.is_finite() {
        return 0.0;
    }
    ((level_db - min_db) / -min_db).clamp(0.0, 1.0)
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> DspConfig {
        DspConfig {
            fft_size: 4096,
            hop_size: 512,
            band_count: 32,
            ..DspConfig::default()
        }
    }

    fn sine_wave(sample_rate: u32, frequency: f32, count: usize) -> Vec<f32> {
        (0..count)
            .map(|index| {
                (2.0 * std::f32::consts::PI * frequency * index as f32 / sample_rate as f32).sin()
            })
            .collect()
    }

    fn peak_band(snapshot: &SpectrumSnapshot) -> &FrequencyBand {
        snapshot
            .bands
            .iter()
            .max_by(|left, right| {
                left.normalized_level
                    .partial_cmp(&right.normalized_level)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("bands are not empty")
    }

    // AI Fix - 2026-12-02 10:48 - 验证默认 dB 下限和中间电平的高度映射
    #[test]
    fn default_level_mapping_uses_sixty_db_range() {
        let floor = DspConfig::default().min_db;
        assert_eq!(floor, -60.0);
        assert_eq!(normalize_db(-60.0, floor), 0.0);
        assert!((normalize_db(-40.0, floor) - 1.0 / 3.0).abs() < 0.000_01);
        assert_eq!(normalize_db(0.0, floor), 1.0);
    }

    // AI Fix - 2026-12-01 11:16 - 验证单频在宽频段内按线性幅度求均方根
    #[test]
    fn rms_aggregation_reduces_a_sparse_tone_in_a_wide_band() {
        let config = DspConfig {
            band_count: 1,
            ..test_config()
        };
        let mut analyzer =
            Analyzer::new_with_aggregation(48_000, config.clone(), BandAggregation::Rms)
                .expect("valid analyzer");
        let tone = sine_wave(48_000, 750.0, 4096 * 8);
        let snapshot = analyzer
            .process(&tone)
            .expect("tone should process")
            .expect("complete window");
        // 750 Hz is FFT-bin aligned; the Hann window spreads its power over roughly
        // three bins. RMS over the approximately 1705 bins gives about -30.6 dB.
        assert!((-32.0..=-29.0).contains(&snapshot.bands[0].level_db));

        let mut max_analyzer = Analyzer::new(48_000, config).expect("valid analyzer");
        let max = max_analyzer
            .process(&tone)
            .expect("valid tone")
            .expect("window");
        assert!(max.bands[0].level_db > -2.0);
    }

    // AI Fix - 2026-12-01 11:16 - 验证 RMS 静音和非有限输入始终输出有限值
    #[test]
    fn rms_aggregation_handles_silence_and_non_finite_samples() {
        let mut analyzer =
            Analyzer::new_with_aggregation(48_000, test_config(), BandAggregation::Rms)
                .expect("valid analyzer");
        let mut samples = vec![0.0; 4096];
        samples[0] = f32::NAN;
        samples[1] = f32::INFINITY;
        let snapshot = analyzer
            .process(&samples)
            .expect("valid samples")
            .expect("window");
        assert!(
            snapshot
                .bands
                .iter()
                .all(|band| { band.level_db == -60.0 && band.normalized_level == 0.0 })
        );
    }

    #[test]
    fn silence_is_finite_and_at_display_floor() {
        let mut analyzer = Analyzer::new(48_000, test_config()).expect("valid analyzer");
        let snapshot = analyzer
            .process(&vec![0.0; 4096])
            .expect("silence should process")
            .expect("a complete window should produce a snapshot");

        assert!(snapshot.bands.iter().all(|band| {
            band.level_db.is_finite()
                && band.normalized_level.is_finite()
                && band.level_db == -60.0
                && band.normalized_level == 0.0
        }));
    }

    #[test]
    fn very_low_amplitude_is_finite_and_at_display_floor() {
        let mut analyzer = Analyzer::new(48_000, test_config()).expect("valid analyzer");
        let input = sine_wave(48_000, 440.0, 4096)
            .into_iter()
            .map(|sample| sample * 1.0e-8)
            .collect::<Vec<_>>();
        let snapshot = analyzer
            .process(&input)
            .expect("low amplitude should process")
            .expect("complete window");

        assert!(snapshot.bands.iter().all(|band| {
            band.level_db.is_finite()
                && band.normalized_level.is_finite()
                && band.level_db == -60.0
                && band.normalized_level == 0.0
        }));
    }

    #[test]
    fn aligned_sine_peak_maps_to_expected_band() {
        let mut analyzer = Analyzer::new(48_000, test_config()).expect("valid analyzer");
        let frequency = 440.0;
        let snapshot = analyzer
            .process(&sine_wave(48_000, frequency, 4096 * 4))
            .expect("sine should process")
            .expect("a complete window should produce a snapshot");
        let peak = peak_band(&snapshot);

        assert!((300.0..=650.0).contains(&peak.center_hz));
        assert!(peak.normalized_level > 0.5);
    }

    #[test]
    fn multiple_tones_remain_visible_in_separate_bands() {
        let sample_rate = 48_000;
        let mut analyzer = Analyzer::new(sample_rate, test_config()).expect("valid analyzer");
        let input = (0..4096 * 4)
            .map(|index| {
                let time = index as f32 / sample_rate as f32;
                let low = (2.0 * std::f32::consts::PI * 220.0 * time).sin();
                let high = 0.5 * (2.0 * std::f32::consts::PI * 4_000.0 * time).sin();
                low + high
            })
            .collect::<Vec<_>>();
        let snapshot = analyzer
            .process(&input)
            .expect("multiple tones should process")
            .expect("complete window");

        let low_level = snapshot
            .bands
            .iter()
            .filter(|band| (150.0..=350.0).contains(&band.center_hz))
            .map(|band| band.normalized_level)
            .fold(0.0, f32::max);
        let high_level = snapshot
            .bands
            .iter()
            .filter(|band| (3_000.0..=5_000.0).contains(&band.center_hz))
            .map(|band| band.normalized_level)
            .fold(0.0, f32::max);

        assert!(low_level > 0.5);
        assert!(high_level > 0.3);
    }

    #[test]
    fn stereo_samples_are_averaged_to_mono() {
        let input = [1.0, -1.0, 0.25, 0.75, 0.0, 0.5];
        let mut output = Vec::new();

        let frames = mix_interleaved_to_mono(&input, 2, &mut output).expect("valid channels");

        assert_eq!(frames, 3);
        assert_eq!(output, vec![0.0, 0.5, 0.25]);
    }

    #[test]
    fn sample_rate_mapping_works_at_44k_48k_and_96k() {
        for sample_rate in [44_100, 48_000, 96_000] {
            let mut analyzer = Analyzer::new(sample_rate, test_config()).expect("valid analyzer");
            let snapshot = analyzer
                .process(&sine_wave(sample_rate, 1_000.0, 4096 * 4))
                .expect("sine should process")
                .expect("complete window");
            let peak = peak_band(&snapshot);

            assert!((700.0..=1_400.0).contains(&peak.center_hz));
        }
    }

    #[test]
    fn band_ranges_are_non_empty_and_do_not_repeat_a_bin() {
        for sample_rate in [44_100, 48_000, 96_000] {
            let analyzer = Analyzer::new(sample_rate, test_config()).expect("valid analyzer");
            let ranges = analyzer.band_ranges();

            assert!(
                ranges
                    .iter()
                    .all(|range| { range.start_bin <= range.end_bin && range.bin_count() > 0 })
            );
            assert!(
                ranges
                    .windows(2)
                    .all(|pair| pair[0].end_bin < pair[1].start_bin)
            );
        }
    }

    // AI Fix - 2026-11-16 11:03 - 锁定对数倍频布局的低频展开与高频压缩行为
    #[test]
    fn logarithmic_band_mapping_expands_lows_and_compresses_highs() {
        let analyzer = Analyzer::new(48_000, DspConfig::default()).expect("valid analyzer");
        let ranges = analyzer.band_ranges();
        let low_band_count = ranges
            .iter()
            .filter(|range| range.center_hz < 2_000.0)
            .count();
        let high_band_count = ranges
            .iter()
            .filter(|range| range.center_hz >= 10_000.0)
            .count();

        assert_eq!(ranges.len(), 64);
        assert!((40..=46).contains(&low_band_count));
        assert!((5..=8).contains(&high_band_count));
    }

    #[test]
    fn amplitude_normalization_is_stable_when_window_size_changes() {
        let sample_rate = 48_000;
        let mut levels = Vec::new();
        for fft_size in [2048, 4096] {
            let config = DspConfig {
                fft_size,
                hop_size: fft_size,
                band_count: 32,
                ..DspConfig::default()
            };
            let mut analyzer = Analyzer::new(sample_rate, config).expect("valid analyzer");
            let frequency = sample_rate as f32 * 32.0 / fft_size as f32;
            let snapshot = analyzer
                .process(&sine_wave(sample_rate, frequency, fft_size * 4))
                .expect("sine should process")
                .expect("complete window");
            levels.push(peak_band(&snapshot).normalized_level);
        }

        assert!(levels.iter().all(|level| *level > 0.9));
        assert!((levels[0] - levels[1]).abs() < 0.03);
    }

    #[test]
    fn incomplete_and_very_small_windows_wait_for_more_samples() {
        let mut analyzer = Analyzer::new(48_000, test_config()).expect("valid analyzer");
        assert!(
            analyzer
                .process(&[0.0; 3])
                .expect("small input should be accepted")
                .is_none()
        );
        assert!(
            analyzer
                .process(&vec![0.0; 4093])
                .expect("partial input should be accepted")
                .is_some()
        );
    }

    #[test]
    fn analyzer_reset_discards_samples_from_before_a_discontinuity() {
        let mut analyzer = Analyzer::new(48_000, test_config()).expect("valid analyzer");
        assert!(
            analyzer
                .process(&vec![0.0; 2048])
                .expect("partial input")
                .is_none()
        );

        analyzer.reset();

        assert!(
            analyzer
                .process(&vec![0.0; 2048])
                .expect("reset input")
                .is_none()
        );
        assert!(
            analyzer
                .process(&vec![0.0; 2048])
                .expect("complete post-reset input")
                .is_some()
        );
    }

    #[test]
    fn non_finite_input_never_reaches_the_snapshot() {
        let mut analyzer = Analyzer::new(48_000, test_config()).expect("valid analyzer");
        let input = vec![f32::NAN; 4096];
        let snapshot = analyzer
            .process(&input)
            .expect("non-finite samples should be sanitized")
            .expect("complete window");

        assert!(
            snapshot
                .bands
                .iter()
                .all(|band| band.level_db.is_finite() && band.normalized_level.is_finite())
        );
    }

    #[test]
    fn attack_and_release_follow_their_expected_directions() {
        let mut smoother = AttackRelease::new(0.05, 0.2).expect("valid smoother");
        let rising = smoother.advance(1.0, 0.05);
        let falling = smoother.advance(0.0, 0.05);

        assert!(rising > 0.0);
        assert!(falling < rising);
        assert!(falling > 0.0);
    }

    #[test]
    fn dynamics_profiles_provide_the_documented_time_constants() {
        assert_eq!(DynamicsProfile::Soft.attack_seconds(), 0.045);
        assert_eq!(DynamicsProfile::Soft.release_seconds(), 0.22);
        assert_eq!(DynamicsProfile::Balanced.attack_seconds(), 0.025);
        assert_eq!(DynamicsProfile::Balanced.release_seconds(), 0.15);
        assert_eq!(DynamicsProfile::Punchy.attack_seconds(), 0.015);
        assert_eq!(DynamicsProfile::Punchy.release_seconds(), 0.12);
        // AI Fix - 2026-12-01 11:24 - 验证默认动态响应与 balanced 一致
        assert_eq!(DspConfig::default().attack_seconds, 0.025);
        assert_eq!(DspConfig::default().release_seconds, 0.15);
        assert_eq!(DynamicsProfile::default(), DynamicsProfile::Balanced);

        let balanced = DspConfig::default().with_dynamics(DynamicsProfile::Balanced);
        assert_eq!(balanced.attack_seconds, 0.025);
        assert_eq!(balanced.release_seconds, 0.15);
    }

    #[test]
    fn smoothing_uses_elapsed_time_not_renderer_frame_count() {
        let mut one_step = AttackRelease::new(0.05, 0.2).expect("valid smoother");
        let mut ten_steps = AttackRelease::new(0.05, 0.2).expect("valid smoother");
        let one_step_value = one_step.advance(1.0, 0.1);
        for _ in 0..10 {
            let _ = ten_steps.advance(1.0, 0.01);
        }

        assert!((one_step_value - ten_steps.value()).abs() < 0.01);
    }

    #[test]
    fn analyzer_can_be_rebuilt_for_a_new_format() {
        let mut analyzer = Analyzer::new(48_000, test_config()).expect("valid analyzer");
        let _ = analyzer.process(&vec![0.0; 4096]);
        analyzer = Analyzer::new(44_100, analyzer.config().clone()).expect("new format");

        assert_eq!(analyzer.sample_rate(), 44_100);
        assert!(analyzer.process(&vec![0.0; 4096]).is_ok());
    }

    // Debug: 2026-12-25 16:54 - 检查采样率变化下的 DC 抑制和通带幅度
    #[test]
    fn dc_blocker_preserves_tone_and_removes_bias() {
        for rate in [44100, 48000, 96000] {
            let mut filter = DcBlocker::new(rate);
            let mut output = vec![0.0; rate as usize];
            let bias = vec![0.1; output.len()];
            filter.filter(&bias, &mut output);
            assert!(filter.filter(&bias, &mut output) < 1e-6);
            let input: Vec<_> = sine_wave(rate, 440.0, output.len())
                .iter()
                .map(|x| x * 0.5 + 0.1)
                .collect();
            filter.filter(&input, &mut output);
            let power = output[output.len() / 2..]
                .iter()
                .map(|x| x * x)
                .sum::<f32>()
                * 2.0
                / output.len() as f32;
            assert!((power - 0.125).abs() < 0.001);
        }
    }

    #[test]
    fn padding_keeps_window_cadence_and_wide_band_amplitude() {
        let tone = sine_wave(48000, 750.0, 32768);
        let mut levels = Vec::new();
        for aggregation in [
            BandAggregation::Max,
            BandAggregation::Energy,
            BandAggregation::Rms,
        ] {
            for zero_pad in [false, true] {
                let mut a = Analyzer::with_options(
                    48000,
                    DspConfig {
                        band_count: 1,
                        ..test_config()
                    },
                    AnalysisOptions {
                        aggregation,
                        zero_pad,
                        ..Default::default()
                    },
                )
                .expect("config");
                assert_eq!(a.fft_input.len(), if zero_pad { 8192 } else { 4096 });
                let s = a.process(&tone).expect("process").expect("frame");
                assert_eq!(s.frame_index, 57);
                levels.push(s.bands[0].level_db);
            }
        }
        for pair in levels.chunks_exact(2) {
            assert!((pair[0] - pair[1]).abs() < 0.02);
        }
        assert!(levels[0] > levels[2] && levels[2] > levels[4]);
        assert!((levels[2] - levels[4] - 5.0 * 1705_f32.log10()).abs() < 0.02);
    }

    #[test]
    fn agc_releases_recovers_and_gates_noise_after_quiet_passage() {
        let mut a = Analyzer::with_options(
            48000,
            DspConfig {
                fft_size: 1024,
                ..test_config()
            },
            AnalysisOptions {
                agc: true,
                ..Default::default()
            },
        )
        .expect("config");
        let tone = sine_wave(48000, 750.0, 48000);
        let quiet: Vec<_> = tone.iter().map(|x| x * 0.03162278).collect();
        let noise: Vec<_> = tone.iter().map(|x| x * 0.0012589).collect();
        for _ in 0..6 {
            a.process(&quiet).expect("process");
        }
        assert!((-25.0..-22.0).contains(&a.reference_db));
        assert!(a.smoothers.iter().any(|s| s.value() > 0.8));
        a.process(&noise).expect("noise");
        let frozen = a.reference_db;
        let frame = a.process(&noise).expect("noise").expect("frame");
        assert_eq!(frozen, a.reference_db);
        assert!(peak_band(&frame).normalized_level < 0.001);
        assert_eq!(frame.onset_flux, 0.0);
        a.process(&tone).expect("loud");
        assert!(a.reference_db > -1.0);
        a.reset();
        assert_eq!(a.reference_db, 0.0);
        assert_eq!(a.onset.pulse, 0.0);
    }

    #[test]
    fn onset_survives_skipped_frames_then_decays_without_agc_feedback() {
        let mut a = Analyzer::with_options(
            48000,
            test_config(),
            AnalysisOptions {
                agc: true,
                zero_pad: true,
                tilt_db_per_octave: 4.5,
                ..Default::default()
            },
        )
        .expect("config");
        let tone = sine_wave(48000, 750.0, 48000);
        let first = a.process(&tone[..5120]).expect("initial").expect("frame");
        assert!(first.onset_flux > 0.5 && first.onset_flux <= 1.0);
        let last = a.process(&tone[5120..]).expect("continued").expect("frame");
        assert!(last.onset_flux < 0.01);
        assert!(
            a.band_scale
                .iter()
                .all(|&(_, tilt)| (-3.0..=6.0).contains(&tilt))
        );
        let silent = a
            .process(&[f32::NAN; 8192])
            .expect("silence")
            .expect("frame");
        assert_eq!(silent.onset_flux, 0.0);
    }

    #[test]
    fn arbitrary_input_chunks_match_one_continuous_stream() {
        let options = AnalysisOptions {
            zero_pad: true,
            agc: true,
            aggregation: BandAggregation::Energy,
            tilt_db_per_octave: 1.5,
        };
        let mut whole = Analyzer::with_options(44100, test_config(), options).expect("whole");
        let mut split = Analyzer::with_options(44100, test_config(), options).expect("split");
        let input = sine_wave(44100, 440.0, 24576);
        let expected = whole.process(&input).expect("whole");
        let mut last = None;
        for chunk in input.chunks(357) {
            if let Some(s) = split.process(chunk).expect("chunk") {
                last = Some(s);
            }
        }
        assert_eq!(last, expected);
    }
}
