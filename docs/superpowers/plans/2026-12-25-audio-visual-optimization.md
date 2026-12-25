# fft-plug 音频处理与视觉质感优化 Implementation Plan

> **For agentic workers:** 实施前需由用户确认要推进的阶段与开关策略；每个阶段独立验证并遵守 `AGENTS.md` 中的实时线程、纯 DSP 隔离与文档同步约束。步骤使用复选框（`- [ ]`）追踪。

**Goal:** 在保持现有 `PipeWire callback → PcmRing → DSP worker → latest snapshot → GTK/OpenGL` 架构与低开销的前提下，系统性提升 `fft-plug` 在真实音乐场景下的频谱均衡度、低频分辨力、动态范围利用率、节拍联动感与色彩质感。

**Architecture:**
- 保持 `src/audio/mod.rs` 的 PipeWire process callback 极简、无锁、零堆分配、不执行 DSP。
- 将频谱感知优化（DC Blocker、补零/多尺度低频细化、功率和与 Pink Tilt 补偿、慢速 AGC、Spectral Flux 瞬态特征）收敛在纯 Rust 的 `src/dsp/mod.rs`（必要时扩展 `SpectrumSnapshot` 字段），让 `Area` / `Bars` / `Curve` 共用一致的信号语义。
- 将视觉表达优化（移除 `Area` 专用的补偿补丁、用瞬态/低频驱动光效、Oklch 均匀色相、完善 `Curve` 模式、可选 `--max-fps` 节能上限）局限在 `src/render/` 与 `src/shell/`。

**Tech Stack:** Rust stable、`realfft` / `rustfft`、PipeWire Rust bindings、GTK 4、`gtk4-layer-shell`、`GtkGLArea`、OpenGL 3.3 / GLSL。

**Spec:** `AGENTS.md`、`README.md`、`audio_generate_test/audio_test.py`。

---

## Global Constraints

- **实时路径红线**：`src/audio/mod.rs` 的 `process_buffer` 不得引入 FFT、动态分配、互斥锁、文件/终端 I/O 或逐块日志。
- **纯 DSP 边界**：`src/dsp/mod.rs` 不得依赖 GTK、Wayland、PipeWire、OpenGL 或读取系统时钟/环境变量；所有平滑与包络均以 `sample_rate` 与样本/帧间隔推进。
- **默认测试不依赖桌面环境**：纯 DSP 与颜色测试必须能在无 PipeWire、无 Wayland 会话下通过 `cargo test --no-default-features` 与 `cargo test --all-targets --all-features`。
- **增量可对照**：影响信号语义（如 `BandAggregation`、AGC、Tilt）的改动需保留对照手段或清晰默认值，避免一次改多处导致无法用 `audio_generate_test/fft_test_wavs` 判断主观退步。
- **文档同步**：若改变默认 `fft_size` / `hop_size`、CLI 参数或用户可见行为，必须在同一轮同步更新 `README.md` 与 `AGENTS.md`。

---

## Current Baseline（2026-12-25 已核实源码基线）

- `src/dsp/mod.rs`：
  - `DEFAULT_FFT_SIZE = 4096`，`DEFAULT_HOP_SIZE = 512`，`DEFAULT_BAND_COUNT = 64`，`DEFAULT_MIN_FREQUENCY = 20.0`，`DEFAULT_MAX_FREQUENCY = 20_000.0`，`DEFAULT_MIN_DB = -60.0`。
  - 默认 Hann 窗；`DynamicsProfile::Balanced`（`attack = 0.025 s`，`release = 0.15 s`）。
  - `BandAggregation::Rms` 当前对频段内 bin 求功率**均值**（除以 `bin_count`）再开方，导致宽频段内的稀疏高频峰值被压低（单元测试中 750 Hz 单音在单频段下约 `-30.6 dB`）。
  - `Analyzer::process` 使用 `VecDeque` 逐样本入队并在每次分析后 `pop_front` 512 次；`analyze_window` 每帧通过 `.collect()` 新建 `Vec<FrequencyBand>`。
- `src/pipeline/mod.rs`：
  - `SilenceTracker` 基于原始时域峰值（`QUIET_THRESHOLD = 0.0008`，`WAKE_THRESHOLD = 0.0012`）切换 `Active -> Decaying -> Sleeping`，无直流偏置过滤。
- `src/render/mod.rs` & `src/render/color.rs`：
  - `RenderMode::{Area, Bars, Curve}`，默认 `Area`（双层波纹、5 点平滑、单调 Hermite 插值、`bass_pulse` 联动 `center_hz <= 160.0`），并内置 `AREA_EQ`（16 kHz 最高 `+12 dB`）与 `-54 ~ -42 dB` gate 补偿高频。
  - `Bars` 使用 `1:12:1` 三点平滑，未共享 `AREA_EQ`；`Curve` 仍为 1 px 固定配色 `gl::LINE_STRIP`。
  - `color.rs` 使用 HSL 色环（`RAINBOW_SATURATION = 0.72`，`RAINBOW_LIGHTNESS = 0.62`）。

---

## File Map

- Modify: `src/dsp/mod.rs` — DC Blocker、连续切片环形/移位缓冲与复用的输出构建、功率积分/Tilt 频段聚合、Zero-Padding 或双尺度 FFT、慢速 AGC、Spectral Flux 计算。
- Modify: `src/pipeline/mod.rs` — 可选去直流后的静音阈值判定、向 UI 传递瞬态/节拍特征或复用 snapshot 缓冲。
- Modify: `src/render/color.rs` — Oklch / Oklab 感知均匀色相转换与边界测试。
- Modify: `src/render/mod.rs` — 移除或下调 `AREA_EQ` 补丁、接入 Spectral Flux 脉冲、升级 `Curve` 抗锯齿丝带/彩色几何。
- Modify: `src/shell/mod.rs` & `src/main.rs` — 若新增 CLI 选项（如 `--agc`、`--max-fps` 或 `--tilt`），同步 `Cli` 与 frame tick 节流逻辑。
- Modify: `README.md`、`AGENTS.md` — 按实际落地项同步基线说明与参数表。

---

## Phase 1: DSP 信号清洁与高频能量一致性（最高优先级）

> 解决“底噪/直流干扰睡眠”、“高频天生偏矮需要靠 `Area` 渲染层打 +12 dB 补丁”、“`Area`/`Bars`/`Curve` 频谱平衡不一致”三个核心问题。

### Task 1: 引入一阶 DC Blocker 与连续内存滑窗

**Files:**
- Modify: `src/dsp/mod.rs`

- [ ] **Step 1: 在 `Analyzer` 中加入一阶 DC Blocker 状态**
  - 实现标准高通差分方程：$y[n] = x[n] - x[n-1] + R \cdot y[n-1]$，取 $R \approx 0.995$（48 kHz 下截止频率约 `38 Hz` 极窄或 $R = 0.9985$ 截止约 `11 Hz`，建议用 `R = 0.9985` 以免削弱 20–40 Hz 超低音）。
  - 在 `Analyzer::reset()` 中同步清零 `dc_prev_x` 与 `dc_prev_y`，防止 discontinuity 后残留瞬态。
  - 若需避免纯直流偏置阻碍静音休眠，评估在 `pipeline/mod.rs` 进入 `SilenceTracker` 前同步使用轻量一阶 DC 消除或高通。

- [ ] **Step 2: 将 `VecDeque<f32>` 替换为定长线性滑窗缓冲**
  - 在 `Analyzer` 中持有连续 `Vec<f32>`（容量 `fft_size`）与写入游标；每凑满 `hop_size` 新样本，通过 `fft_input[i] = buf[..] * window[i]` 连续读取并使用 `copy_within(hop_size.., 0)` 移位，替代 `512` 次 `pop_front`。
  - 复用 `Analyzer` 内部复数与频段缓冲，降低 `analyze_window` 逐帧内存分配压力（或评估由 `SnapshotStore` 双缓冲复用）。

- [ ] **Step 3: 编写单元测试验证直流抑制与平滑连续性**
  - 在 `src/dsp/mod.rs` 增加测试：输入纯直流偏置 `0.1`（或叠加 440 Hz 正弦波），验证 DC Blocker 收敛后 `20–40 Hz` 最低频段回到 display floor，且 `440 Hz` 峰值不衰减。

### Task 2: 统一频段能量积分与 Pink Tilt 听觉补偿

**Files:**
- Modify: `src/dsp/mod.rs`
- Modify: `src/render/mod.rs`

- [ ] **Step 1: 修正 `BandAggregation::Rms` 的宽带能量压低问题**
  - 对比两种聚合公式在 `01_log_sweep_20_20k.wav` 与真实音乐下的表现：
    - **方案 A（能量密度守恒）**：频段内使用功率和 `squared_sum.sqrt()`，再对宽频段做适度带宽补偿（或直接使用 `squared_sum / (bin_count as f64).powf(p)`，其中 `p ∈ [0.35, 0.5]`，避免高频几十上百个 bin 把单音完全淹没，同时避免白噪声高频一路冲顶）。
    - **方案 B（Pink Tilt + Power Sum）**：采用功率和（或对 Hann 窗 ENBW 归一化），再按对数中心频率施加倾斜增益 `tilt_db = tilt_db_per_octave * (center_hz / 1000.0).log2()`（典型音乐场景约为 `+3.0 ~ +4.5 dB/oct`，并可设 `-3 dB` 下限保护超低频不过载）。
  - 保留原有 `Max` 与更新后的 `Rms`（或新增/明确文档定义），并同步更新 `dsp::tests::rms_aggregation_reduces_a_sparse_tone_in_a_wide_band` 的断言与注释。

- [ ] **Step 2: 清理 `src/render/mod.rs` 中的 `AREA_EQ` 硬编码补丁**
  - 当 DSP 层的频段平衡在 `01_log_sweep_20_20k.wav` 与 `02_tone_steps.wav`（`30, 100, 1000, 8000, 16000, 19000 Hz`）上已经自然均衡后，移除或显著收窄 `AREA_EQ`（保留必要的纯视觉门限/高频细节混合 `area_detail` 即可）。
  - 验证 `--mode area`、`--mode bars`、`--mode curve` 在同一首曲目下三频比例保持一致。

- [ ] **Step 3: 运行无设备检查与人工扫频对照**
  - 执行 `cargo test --all-targets --all-features`，并用 `audio_generate_test/fft_test_wavs/01_log_sweep_20_20k.wav` 播放实测全频段高度曲线是否平顺。

---

## Phase 2: 低频分辨率与瞬态响应提升

> 解决 4096 点 FFT 在 48 kHz 下 `bin_width = 11.72 Hz` 导致的低频阶梯感、对数失真与 85 ms 窗口瞬态偏软问题。

### Task 3: Zero-Padding 补零细化（优先低风险验证）

**Files:**
- Modify: `src/dsp/mod.rs`

- [ ] **Step 1: 分离 `window_size`（物理分析窗长）与 `fft_size`（补零后变换点数）**
  - 保持默认物理窗长 `4096`（时间分辨率不变、Hann 窗主瓣与窗增益按 `window_size` 计算），将 `fft_size` 设为 `8192` 或 `16384`（窗后样本填 `0.0`）。
  - `build_band_ranges` 基于 `sample_rate / fft_size` 计算精细网格（16384 点 @ 48 kHz 下 `bin_width ≈ 2.93 Hz`，20–100 Hz 区间从 ~7 个 bin 扩展到 ~27 个 bin，大幅缓解最低十几个 band 被迫线性 1-bin-per-band 排列的问题）。
  - 注意：`Analyzer::new` 的时间平滑与 `hop_size` 节奏保持不变；测试 `amplitude_normalization_is_stable_when_window_size_changes` 需覆盖补零前后幅值一致性（窗增益只累加非零 Hann 窗本身）。

- [ ] **Step 2: 测量 CPU 与频谱表现，必要时评估双尺度 FFT（Multi-Resolution）**
  - 用 `02_tone_steps.wav`（`30 Hz` / `100 Hz`）和 `03_extreme_switch.wav`（`40 Hz` + 高频脉冲）对比补零前后低频柱分离度与 `--debug` CPU 占用。
  - 若仍觉得 `4096` 物理窗在高频瞬态上偏软（如快速 Hi-Hat/军鼓不够利落），再评估**双尺度 FFT**方案：
    - 低频支路（`< 300 Hz`）：`4096` 或 `8192` 点长窗；
    - 中高频支路（`>= 300 Hz`）：`1024` 或 `2048` 点短窗，与长窗中心对齐后合并写入同一个 `SpectrumSnapshot`。
    - 若更改默认窗口参数，需同步更新 `README.md` 与 `AGENTS.md` 中的基线说明。

---

## Phase 3: 响度自适应（AGC）与节拍/瞬态感知

> 让可视化脱离绝对系统音量和单曲母带响度差异，同时让视觉光效从“只看低频音量”升级为“响应真实音乐节拍”。

### Task 4: 慢速自适应归一化（Slow AGC）

**Files:**
- Modify: `src/dsp/mod.rs`
- Modify: `src/main.rs`（如需开关或灵敏度 profile）

- [ ] **Step 1: 设计带噪声门限的慢速峰值跟踪器**
  - 在 `Analyzer` 中维护一个单标量 `agc_reference_db`（初始值 `-12.0` 或 `0.0 dB`，允许范围限定在例如 `[-36.0, 0.0] dB`）：
    - 当当前帧全频段最大电平高于 `agc_reference_db` 时，以较快但平滑的时间常数上移（如 `attack ≈ 0.3 s`），防止突然爆音长期削顶；
    - 当音频处于活跃态（高于噪声门限如 `-52 dB`）且低于参考线时，以极慢的时间常数释放（如 `release ≈ 4.0 s`）；
    - 当整帧接近静音（低于门限）时**冻结** `agc_reference_db`，绝不把底噪放大到满屏。
  - 将有效显示区间动态锚定在 `[agc_reference_db - dynamic_range_db, agc_reference_db]`（例如保持 `dynamic_range_db = 50 ~ 60 dB`）。

- [ ] **Step 2: 编写纯 DSP 边界单元测试**
  - 覆盖：持续 `-30 dB` 小音量正弦波经过数秒后应被抬升到中高区间；突发 `0 dB` 满幅信号能快速回压防止长时间削顶；完全静音或 `-58 dB` 极低幅值不触发增益抬升。

### Task 5: 引入 Spectral Flux 瞬态脉冲驱动视觉

**Files:**
- Modify: `src/dsp/mod.rs`
- Modify: `src/render/mod.rs`

- [ ] **Step 1: 在 `SpectrumSnapshot` 中增加 `onset_flux: f32`（或 `transient: f32`）字段**
  - 基于平滑前（raw）或轻量平滑后的线性/对数频段幅值，计算半波整流频谱通量：
    $$\text{flux}_t = \frac{1}{N} \sum_{i=0}^{N-1} \max(0, L_t[i] - L_{t-1}[i])$$
  - 经自适应门限或归一化映射到 `[0.0, 1.0]`，确保无 `NaN`/`Inf`、静音时为 `0.0`。

- [ ] **Step 2: 在 `GlRenderer::advance_area` 中结合 `bass_pulse` 与 `onset_flux`**
  - 用 `bass_pulse * 0.5 + onset_flux * 0.5`（或可调权重）驱动 `FRAGMENT_SHADER` 的内侧光晕（`area.w`）与彩虹流光加速，使纯人声、军鼓、原声乐器段落也有明显的呼吸/冲击反馈。

---

## Phase 4: 渲染质感与交互细节补齐

> 保持纯展示层低侵入改动，不改变核心架构。

### Task 6: 色彩空间升级（HSL → Oklch 感知均匀色环）

**Files:**
- Modify: `src/render/color.rs`

- [ ] **Step 1: 用 Oklch → Linear sRGB → sRGB 替换 `hue_to_rgb`**
  - 固定视觉友好的感知亮度 $L \approx 0.72$、色度 $C \approx 0.14$（注意：Oklch 转为 sRGB 后需做色域裁剪或选取安全 $C$ 值以保证全色相 `0..1` 都在 `[0, 1]` sRGB 色域内不削波失真）。
  - 保留 `advance_phase`、`wrap_phase`、`hue_at` 及全部现有单元测试契约（有限性、`[0, 1]` 范围、边界连续性、跨刷新率分割等价性）。

### Task 7: 完善 `Curve` 模式并评估可选帧率上限

**Files:**
- Modify: `src/render/mod.rs`
- Modify: `src/shell/mod.rs`（可选）
- Modify: `src/main.rs`（可选）

- [ ] **Step 1: 升级 `build_curve` 几何与着色**
  - 当前 `build_curve` 为固定蓝紫色的 1 px `gl::LINE_STRIP` 且未应用 `BAR_MAX_HEIGHT_FRACTION`（80% 高度上限）。
  - 参考 `Area` 的单调三次 Hermite 插值与三角形条带（或沿法线扩宽的 GPU 抗锯齿丝带），为 `Curve` 补齐 80% 高度上限、彩虹渐变、`lifecycle_alpha` 淡入淡出和抗锯齿粗线效果。

- [ ] **Step 2: 评估 `--max-fps` 节能选项（可选）**
  - 默认继续遵循 `AGENTS.md` 优先跟随 GTK frame clock；若笔记本/高刷场景需要降功耗，可在 `shell/mod.rs` 的 tick callback 中按帧间隔做可选上限节流（仅在明确传入 `--max-fps` 时启用）。

---

## Verification & Sign-off Checklist

每完成一个 Phase 后必须执行完整静态检查与无设备测试：

```bash
cargo fmt --check
cargo check --all-targets --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
cargo test --no-default-features
```

真机桌面验收（release 构建 + `audio_generate_test/fft_test_wavs/*.wav` + 真实音乐播放）：

```bash
cargo build --release --all-features
GSK_RENDERER=gl ./target/release/fft-plug --debug --mode area --aggregation rms --dynamics balanced
```

重点观察与记录：
- [ ] `01_log_sweep_20_20k.wav` 全频段视觉高度曲线是否平滑均衡，无高频塌陷或低频严重阶梯感。
- [ ] `03_extreme_switch.wav` 高频突发脉冲与 `40 Hz` 切换的响应速度、拖尾与 `bass_pulse` / `onset_flux` 联动表现。
- [ ] 低音量、高响度、静音片段切换下 AGC 不抽搐、静音仍能按时进入 `SLEEPING`（`render.frames` 停止增长）。
- [ ] `pcm.overruns == 0`，RSS 稳定，CPU 占用无异常上升。
- [ ] 同步更新 `README.md` 与 `AGENTS.md` 中所有变更的默认参数、CLI 与算法描述。
