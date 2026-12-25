# fft-plug

项目总体说明见：[PROJECT_SUMMARY.md](PROJECT_SUMMARY.md)。

`fft-plug` 是一个面向 **niri + Wayland** 桌面的实时音频可视化组件。它从 PipeWire 读取当前系统音频输出，将 PCM 数据转换为频谱快照，并以柱状图或连续曲线显示在桌面底部。

> 当前状态（2026-10-20）：MVP 主链路已在真实 niri 26.04 + PipeWire 1.6.9 会话完成验收——实际音频峰值、静音睡眠与唤醒、默认输出切换、PipeWire 重启、输出设备移除恢复、layer-shell 契约、GL/surface 重建、整数与分数缩放、60/120/160 Hz 刷新率以及 10 分钟 active + 5 分钟静音的长时间运行均已实测。逐柱毛玻璃（V3）在当前 GTK 4.24 下不可实现，程序以透明彩虹柱降级；详细证据与限制见 [docs/validation/MVP_ACCEPTANCE.md](docs/validation/MVP_ACCEPTANCE.md)。

## 项目定位

`fft-plug` 不修改 niri、不注入 compositor，也不依赖私有插件 ABI。它是一个独立的 Wayland 客户端：

```text
PipeWire 默认输出 monitor
        │
        ▼
  实时 PCM 采集
        │  预分配 SPSC ring buffer
        ▼
  混音 / 加窗 / real FFT
        │
        ▼
  频段聚合 / dB / 平滑
        │  latest snapshot
        ▼
 GTK4 + gtk4-layer-shell
        │
        ▼
 GtkGLArea + OpenGL/GLSL
        │
        ▼
  Area / Bars / Curve renderer
```

这里的“plug”表示桌面组件，不表示 niri 的进程内插件。

## 当前实现

当前程序已经包含从 PipeWire 采集到 OpenGL 绘制的端到端路径。命令行提供显示模式和动态 profile 选择：

```bash
cargo run -- --mode area
cargo run -- --mode bars
cargo run -- --mode curve
cargo run -- --debug --mode bars
cargo run -- --mode bars --dynamics soft
cargo run -- --mode bars --dynamics balanced
cargo run -- --mode bars --dynamics punchy
cargo run -- --mode bars --aggregation max
cargo run -- --mode bars --aggregation rms
```

<!-- AI Fix - 2026-12-01 11:24 - 更新默认动态平滑参数 -->
`--dynamics` 默认为 `balanced`，可选 `soft`、`balanced`、`punchy`。发布构建后可直接运行 `target/release/fft-plug --mode bars --dynamics punchy`。

<!-- AI Fix - 2026-12-01 11:16 - 说明 Max 和 RMS 频段聚合的对照方法 -->
`--aggregation` 默认为 `max`：取频段内最强的 FFT 分量；选择 `rms` 时，对频段内各分量的线性幅度求均方根，再转换成 dB。RMS 会降低宽频段中单个窄峰的高度，两种模式使用相同的 dB 范围和平滑参数。

<!-- Debug: 2026-12-25 16:56 - 说明可独立对照的频谱和视觉选项 -->
### 音频与视觉对照

以下命令用于单独启动一个实例。已有同一 GTK 应用运行时不要叠加启动。仓库内的服务配置仍选择 `rms` 和 `balanced`。

```bash
cargo build --release --all-features
GSK_RENDERER=gl ./target/release/fft-plug --mode area --aggregation rms --classic
GSK_RENDERER=gl ./target/release/fft-plug --mode area --aggregation energy --agc --zero-pad --debug
```

| 参数 | 默认 | 效果 |
| --- | --- | --- |
| `--aggregation energy` | `max` | 部分补偿宽带中的稀疏峰值。幅值为 RMS × max(1, N / P) 的四次方根，其中 N 是频段内的 bin 数，P 是补零倍数 |
| `--zero-pad` | 关闭 | 对 4096 个 Hann 加窗采样补零到 8192 点。48 kHz 下网格从 11.72 Hz 变为 5.86 Hz，物理窗长、主瓣宽度与 hop 不变 |
| `--tilt` | 0 | 以 1 kHz 为基准，接受 0–4.5 dB/oct，将单频段增益限制在 −3 到 +6 dB |
| `--agc` | 关闭 | 参考电平在 −36 到 0 dB 之间变化，上移时间常数 0.3 s，下移 4 s。峰值不超过 −52 dB 时冻结，单频段在 −56 到 −52 dB 之间逐渐开门 |
| `--classic` | 关闭 | 使用原 HSL 色环及 Area 纯低频联动，保留去直流和新版 Curve 几何 |
| `--max-fps` | 跟随显示器 | 接受 10–1000，按 GTK frame clock 限制主动重绘的平均频率，唤醒立即请求绘制，不改变 FFT 节奏 |

启用 `energy`、非零 Tilt 或 AGC 时，Area 跳过固定的频段增益，仍保留高频细节混合。建议先只改聚合，再逐项开启其他选项。AGC 仅改变显示，`FrequencyBand.level_db` 表示平滑后的相对显示电平。静音判断使用 worker 侧 5 Hz 一阶高通后的时域峰值，与 AGC 无关。采样率变化或 PCM 不连续时重置滤波和分析状态。

<!-- AI Fix - 2026-12-10 08:35 - 同步当前显示范围和柱体相邻平滑比例 -->
显示范围为 -60～0 dB。柱状图在绘制时将相邻柱高按 1:12:1 加权平滑；这项空间平滑不改变频段划分或 DSP 快照。

音频流通过 PipeWire 的默认输出 monitor 自动连接。程序优先请求交错 `F32`，但仍从实际协商结果读取采样率、声道数和格式；当前采集回调支持常见交错与平面整数、浮点格式，并将多声道混合为单声道。音频只在内存中经过固定容量、有序的 PCM FIFO；FIFO 过载时丢弃最旧的 READY block 并标记 discontinuity，DSP 会在下一个 block 前重置分析窗口。DSP 只向 UI 发布最新频谱快照，并在无 PCM 时阻塞等待、由新 block 事件唤醒。

`--debug` 每秒输出一次低频诊断快照，包含 PipeWire session/reconnect 计数、callback、PCM 写入/消费/队列/overrun、DSP frame、snapshot age、activity、渲染帧、frame age 以及 surface 逻辑尺寸；启动时另外输出一次 `gl.vendor`、`gl.renderer`、`gl.version`，用于区分驱动层与 GTK/EGL 层问题。当前尚未提供设备选择参数、多显示器选择参数或配置文件；这些属于后续工作。没有 Wayland layer-shell 会话时，程序会给出可重试的启动错误。

## MVP

首个可用版本包含：

- 自动捕获 PipeWire 当前默认输出的 monitor；
- 从实际协商结果读取采样率、声道数和格式，不硬编码 48 kHz / stereo；
- 多声道混合为单声道，使用 Hann 窗和实数 FFT 生成频谱；
- 将 FFT bin 聚合为视觉频段，并使用 dB 标尺和可选的 `soft` / `balanced` / `punchy` attack/release 平滑；默认是 `balanced`（25 ms / 150 ms）；
- 默认使用 `area`，也可选择 `bars` 或 `curve`；
<!-- AI Fix - 2026-11-16 10:43 - 记录 Renderer 自适应 snapshot 插值 -->
- renderer 不再重复执行 45/220 ms 音乐动态，而是按实际 snapshot 到达间隔进行 8–50 ms 的自适应插值；
- 使用 `wlr-layer-shell`，默认位于 `bottom` 层，不抢键盘焦点、不申请独占区域；
- 窗口可被普通应用覆盖，因此不会永久浪费桌面空间；
- 静音后平滑衰减并进入低活动状态，完成淡出后移除 GTK frame tick，恢复音频时自动唤醒并重新安装；
- 默认输出切换、PipeWire 短暂断开、暂时没有音频设备时不 panic，并尽量自动恢复；
- 缓冲区和内存使用始终有明确上限。

MVP 暂不包含：

- 歌词、播放器控制、均衡器或音频效果处理；
- 麦克风录音、文件分析、网络音频输入；
- 频谱数据持久化；
- 完整设置 GUI、主题市场、用户自定义 shader；
- X11/XWayland 专用后端；
- niri 源码修改或 compositor 注入；
- Vulkan / wgpu 后端。

## 技术栈

### 语言

- Rust stable

### 音频

- PipeWire 原生 API + Rust bindings
- 首选系统默认输出 monitor
- process callback 只读取、轻量转换和发布采样

### DSP

- `realfft` / `rustfft`
- Hann window
- 单边幅值归一化
- dB 映射与有限值保护
- 对数或近似对数频段
- `soft` / `balanced` / `punchy` attack / release 时间常数

### 实时数据传递

- PipeWire → DSP：预分配、容量固定、保持 block 顺序的 SPSC PCM FIFO；过载时丢弃旧 block 并显式标记 discontinuity
- DSP → Renderer：只发布最新不可变频谱快照，不排队历史帧

### 桌面集成

- GTK 4：应用生命周期、Wayland/HiDPI、主循环
- `gtk4-layer-shell`：`wlr-layer-shell`
- namespace：`fft-plug`

### 渲染

- 当前实时 renderer 使用 `GtkGLArea + OpenGL + GLSL`
- GTK 负责 surface，OpenGL 负责频谱视觉

`DrawingArea/Cairo` 不是当前运行路径；如果需要单独调试 layer-shell，仍可作为后续 bring-up 工具。

OpenGL 是当前目标渲染后端。这个项目的图形复杂度远不足以证明 Vulkan 的额外工程成本；除非以后出现明确的第二个 renderer 或测量证据，否则不增加 wgpu/Vulkan 抽象层。

## 数据与线程模型

```text
PipeWire thread              DSP worker               GTK main thread
┌──────────────┐         ┌───────────────┐         ┌─────────────────┐
│ read PCM     │ ──────▶ │ mix/window/FFT│ ──────▶ │ frame + OpenGL  │
        └──────────────┘  FIFO   └───────────────┘ latest  └─────────────────┘
```

核心规则：

- PipeWire callback 不 FFT、不绘图、不日志、不阻塞；
- realtime path 不依赖无界分配；
- DSP 落后时只在有界 FIFO 满时丢弃最旧 block，并让 DSP 重置跨断点状态，不能积累无限延迟；
- renderer 永远读取“最近一次完整快照”；
- GTK 对象只能在 GTK 主线程访问；
- 分析更新率和显示刷新率相互独立。

## 频谱基线

当前实现采用以下工程基线；真实视觉测试和性能测量完成后再决定是否调整：

<!-- AI Fix - 2026-11-16 11:03 - 记录 bin-aware 对数倍频频段布局 -->
| 参数 | 当前值 | 说明 |
| --- | --- | --- |
| FFT window | 4096 samples | 优先保证低频可视分辨率 |
| hop size | 512 samples | 48 kHz 下约 93.75 次分析/秒 |
| window | Hann | 降低频谱泄漏 |
| bands | 64 | 对数倍频分布，根据可用 FFT bin 自动约束 |
| min frequency | ~20 Hz | 实际受 FFT 分辨率限制 |
| max frequency | `min(20 kHz, Nyquist)` | 根据运行时采样率计算 |
| amplitude | dB | 设可调整的显示下限 |
| smoothing | attack / release | 使用时间常数而非固定每帧系数 |

### 低频分辨率

频段不能简单把 20 Hz–20 kHz 等比切成固定数量后强行映射。实现必须根据：

```text
bin_width = sample_rate / fft_size
```

<!-- AI Fix - 2026-11-16 11:03 - 说明对数倍频边界与实际 FFT bin 的约束关系 -->
预计算有效 bin 范围。频段边界按几何级数分布，使相同倍频程获得近似相同数量的显示柱；映射到实际 FFT bin 时强制边界单调且不重复，避免空频段和多个显示频段反复落到同一 bin。这样会展开低中频、压缩 10–20 kHz 的屏幕占比，但不额外提升高频幅值。

如果 4096 点的时域响应在真实使用中显得过软，再实测 2048 点；不要只凭直觉切换窗长。

## 绘制节奏

DSP 频率不等于 GPU 刷新率。

- FFT 更新由 `hop size` 决定；
- GTK/OpenGL 绘制应跟随 GTK frame clock / 显示器刷新节奏；
- renderer 在两个 DSP snapshot 之间按实际到达间隔的 90% 做 8–50 ms 自适应视觉插值，不重复施加长时 attack/release；
- 不使用固定 60/120 FPS timer 作为架构前提；
- 活动或淡出期间保留 GTK frame clock，睡眠且淡出完成后移除 tick callback；
- 可设置最大绘制上限用于节能，但必须与实际显示刷新率解耦。

## Silence Mode

桌面组件不应该在没有声音时持续占用 GPU。

```text
ACTIVE
  │ audio falls below threshold
  ▼
DECAYING
  │ spectrum -> 0, alpha -> 0
  ▼
SLEEPING
  │ audio returns
  └──────────────▶ ACTIVE
```

预期行为：

- `ACTIVE`：正常 FFT 与绘制；
- `DECAYING`：完成平滑回落与淡出；
- `SLEEPING`：停止持续 GL redraw，并移除 frame tick，仅保留恢复音频所需的轻量检测；
- 新音频出现后立即恢复分析与绘制。

具体阈值、保持时间和淡出时间在真实设备上调整。

## 显示模式

<!-- Debug: 2026-12-12 19:43 - 默认填充频谱 -->
<!-- Debug: 2026-12-12 19:17 - 更新面积图平滑与材质 -->
### Area（默认）

`fft-plug --mode area` 对频段高度做 1:4:6:4:1 五点平滑，再用单调三次 Hermite 插值连接各频段中心。轮廓约两个逻辑像素宽，边缘抗锯齿。彩虹填充的 Alpha 从底部 3% 按相对高度的平方增加到顶部 55%，高度上限为屏幕的 80%。

<!-- Debug: 2026-12-12 19:21 - 双层波浪和低频联动 -->
面积图的后层以 140 ms 时间常数跟随主波，目标高度为主波的 90%，色相偏移 15°。轮廓内侧带柔和光晕。默认将 160 Hz 以下（含）的低音强度与 Spectral Flux 包络等权混合，平滑驱动流光速度与光晕。通量取 Tilt、AGC 和平滑前的对数频谱正差分，按自适应阈值提取瞬态，保持 30 ms、以 140 ms 时间常数衰减，静音清零。它反映声音起始变化，不估算 BPM。三种模式默认使用 Oklch 色环（L=0.72，C 上限 0.14），越出 sRGB 色域时降低色度。

<!-- Debug: 2026-12-12 19:43 - 下调面积图低频补偿 -->
启用固定增益时，面积图按中心频率在对数轴上平滑插值视觉增益，20 Hz 和 150 Hz 处 +1.5 dB，60 Hz 处 +2.5 dB，300 Hz 至 2 kHz 保持原样，16 kHz 处 +12 dB。默认量程下，低于 −54 dB 不加增益，到 −42 dB 逐渐恢复全量补偿。2 至 16 kHz 之间，平滑后的高度逐步混入最多 55% 的未做空间平滑的高度。仅改变显示，不改变音频和 DSP 快照。

### Bars

经典频谱柱，作为首个端到端 renderer：

```text
        █
    █   █
 ▃  █ █ █ ▄
████████████████
```

### Curve

与 Bars 共享频谱快照。采用五点平滑与单调 Hermite 插值，中心线高度上限为 80%，用约 3 个逻辑像素宽的抗锯齿彩虹条带绘制。

```text
        ╭──╮
     ╭──╯  ╰─╮
 ╭───╯        ╰──╮
─╯                 ╰──
```

曲线插值必须限制过冲，不允许产生负高度、NaN 或超出归一化范围的异常坐标。

后续可考虑 waveform、mirror、radial、glow、bloom、particles，但这些不是 MVP 的前置条件。

## niri 集成

基本启动方式：

```bash
fft-plug
fft-plug --mode area
fft-plug --mode bars
fft-plug --mode curve
```

<!-- AI Fix - 2026-12-12 17:35 - 会话通过打包的用户服务启动，复用 RMS 与 OpenGL 配置 -->
使用下面的 Arch 包安装后，niri 会话启动配置为：

```kdl
spawn-sh-at-startup "systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP && systemctl --user start fft.service"
```

这条配置应替换直接启动 `fft-plug` 的旧配置。用户服务随图形会话退出而停止；它由 niri 启动，不需要 `systemctl enable`。

程序只使用 Wayland layer-shell，不回退到 X11。如果桌面环境显式设置了 `GDK_BACKEND=x11`，请使用 `GDK_BACKEND=wayland fft-plug` 启动。

程序使用固定 namespace：

```text
fft-plug
```

项目提供可直接复制或通过 niri `include` 引入的配置片段：[niri/fft-plug.kdl](niri/fft-plug.kdl)。它不会修改用户的 `~/.config/niri`，也不包含其他窗口规则或 `opacity` 设置：

```kdl
layer-rule {
    match namespace="^fft-plug$"

    background-effect {
        xray true
    }
}
```

可以复制上面的内容，或在 niri 配置中按实际路径 include `niri/fft-plug.kdl`。这里刻意不写 `blur true`：那是 niri 按整层几何启用的矩形模糊，会覆盖整个 `fft-plug` layer，把柱间空隙也一起模糊。

**当前限制（2026-10-20 实测，见验收文档）**：GTK 4.24 会在创建窗口 surface 时自行创建 `ext_background_effect_surface_v1`，而 `ext-background-effect-v1` 规定每个 `wl_surface` 只能有一个该对象；GTK 也没有公开设置 blur region 的 API，且自身从不提交 region。因此 fft-plug 无法提交逐柱 blur region：旧实现会对同一 surface 重复创建对象，niri 直接以 `wl_display.error`（“wl_surface already has a background effect object attached”）断开连接，所以本轮移除了该实现。上面这段 layer-rule 在当前环境下不会产生可见模糊，程序以**透明彩虹柱**作为正式降级路径运行。等 GTK 提供 region 控制后，该规则即可重新生效。

MVP 默认：

```text
layer            bottom
exclusive zone   -1（不占用空间，并覆盖其他面板的保留区域）
keyboard focus   none
anchor           left + right + top + bottom
height / width   由 compositor 根据 output 协商，覆盖完整输出区域
```

<!-- AI Fix - 2026-12-01 13:43 - 说明柱体的屏幕高度上限与宽度 -->
柱状图最高为屏幕高度的 80%；每根柱子以自身中心为轴，宽度收窄 5%。

普通窗口可以遮挡它；这属于产品设计，不是缺陷。

<!-- AI Fix - 2026-12-01 11:22 - 说明 surface 输入穿透行为 -->
频谱图不接收鼠标输入，点击会传给其下方的窗口或桌面组件。

## 实际目录

```text
src/
├── main.rs          # CLI、生命周期、组件装配
├── audio/           # PipeWire 枚举、格式协商、采样
├── dsp/             # 混音、窗函数、FFT、频段、平滑
├── pipeline/        # SPSC PCM FIFO、latest snapshot、状态协调
├── shell/           # GTK application、layer-shell、GLArea 生命周期
└── render/          # OpenGL 资源、几何、shader、Area/Bars/Curve
```

## 开发环境

至少需要：

- Rust stable toolchain；
- PipeWire 开发文件；
- GTK 4 开发文件；
- gtk4-layer-shell 开发文件；
- OpenGL/EGL 运行与开发环境；
- `pkg-config`。

Arch Linux 可使用：

```bash
sudo pacman -S --needed rust pkgconf pipewire gtk4 gtk4-layer-shell mesa
```

常用检查：

```bash
cargo fmt --check
cargo check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

纯 DSP 单元测试不得要求真实 PipeWire 服务或 Wayland 会话。

### Arch Linux 打包

仓库根目录提供 `PKGBUILD` 与 `make-source-tarball.sh`。生成源码包不修改系统；`makepkg` 会按需下载 Cargo 依赖。生成的压缩包与源码 tarball 均被 `.gitignore` 忽略：

```bash
./make-source-tarball.sh          # 从当前工作区生成 fft-plug-<version>.tar.gz
makepkg -f                        # 生成 fft-plug-<version>-<rel>-x86_64.pkg.tar.zst
sudo pacman -U fft-plug-0.1.0-3-x86_64.pkg.tar.zst
```

<!-- AI Fix - 2026-12-12 17:35 - 将低 CPU 服务配置纳入安装包并说明迁移边界 -->
包内包含 `/usr/bin/fft-plug`、许可证、README、`niri-fft-plug.kdl` 配置样例，以及 `/usr/lib/systemd/user/fft.service`。
<!-- Debug: 2026-12-12 19:08 - 同步服务的面积图参数 -->
服务固定使用 `--mode area`、RMS、balanced 动态和 `GSK_RENDERER=gl`，不包含用户名、显示器名称或本机 EGL shim 路径。

安装后，在 Wayland 图形会话的终端中首次启动：

```bash
systemctl --user daemon-reload
systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP
systemctl --user restart fft.service
systemctl --user status fft.service
```

换到其他 Arch 系发行版机器后，可从 GitHub 克隆源码，安装上述构建依赖，再执行 `./make-source-tarball.sh && makepkg -si`。
继续使用 niri 时，还需添加前面的会话启动配置。要求 Wayland compositor 支持 layer-shell，驱动支持 OpenGL 3.3；其他发行版需要自行处理依赖与打包，CPU 改善幅度取决于显卡、驱动和 GTK 版本。
`~/.config/systemd/user/fft.service` 中的旧同名服务会覆盖包内服务；迁移时应先备份，再移走旧文件并重新执行 `daemon-reload`。

不使用服务、直接运行程序时，同一配置的命令是 `GSK_RENDERER=gl fft-plug --mode area --aggregation rms --dynamics balanced`。
`PKGBUILD` 使用 `options=(!lto)`：Cargo 自行处理 Rust 侧 LTO，而 makepkg 全局 `lto` 选项会把
`-flto=auto` 追加到 `CFLAGS`/`LDFLAGS`，使 `cc` 编译的 libspa 静态 shim 变成 LTO 字节码，
最终 rustc 链接（不传递 `LDFLAGS`）无法解析其符号。

## 排障

### GL 上下文创建失败

症状：程序立即以退出码 1 结束，输出类似：

```text
fft-plug: GTK application error: GtkGLArea could not create an OpenGL context: <GTK 的原始错误>
hint: the GPU/driver must provide OpenGL 3.3 and a usable EGL config; `GDK_DEBUG=opengl` prints GDK's EGL diagnostics
```

冒号之后是 GTK/GDK 的原始错误文本，会随语言环境变化；它比程序自己拼的句子更有信息量。定位顺序：

```bash
GDK_DEBUG=opengl fft-plug    # GDK 打印 EGL 版本、vendor、设备与所选 fbconfig
fft-plug --debug             # 启动时输出一次 gl.vendor / gl.renderer / gl.version
GDK_BACKEND=x11 fft-plug     # 仅作对照：layer-shell 在 X11 下不可用，但可验证 GL 本身是否可用
```

- 若 `--debug` 始终没有打印 `gl.*`，失败发生在 GTK 的 EGL 配置选择阶段，而不是 GLSL 或 GL 资源创建；
- 若 `GDK_BACKEND=x11` 能创建上下文，说明驱动本身可用，问题在 Wayland + EGL 这条路径。

已记录的环境成因（2026-11，Mesa 26.3.1 + GTK 4.24.1）：

- Mesa 26.3.1 起，radeonsi / llvmpipe 的 EGL config 不再声明 `EGL_OPENGL_ES_BIT`（`EGL_RENDERABLE_TYPE` 只剩 `0x4c` = ES2|GL|ES3）；
- GTK 4.22 / 4.24 的 `gdk_display_create_egl_config()` 调用 `eglChooseConfig` 时不传 `EGL_RENDERABLE_TYPE`，Mesa 对该属性取默认值 `EGL_OPENGL_ES_BIT`；
- 两者相遇时匹配到 0 个 config，GDK 报 `No EGL configuration available`，`GtkGLArea` 随即失败；同一程序换用 Mesa 26.2.6 的库可正常创建上下文。

临时手段（任选其一，都不需要修改本程序源码）：

- 回退 `mesa` 到仍声明 ES1 位的版本；
- 在运行期为缺失 `EGL_RENDERABLE_TYPE` 的 `eglChooseConfig` 查询补上 `EGL_OPENGL_BIT`（例如通过 `LD_PRELOAD` 注入一个只做该修补的 shim）。

以上均为绕开上游问题的临时手段。Mesa 恢复 ES1 位或 GTK 显式传 `EGL_RENDERABLE_TYPE` 后，应删除本节记录的手段。

## 已实现与待验证

已由代码和无设备测试覆盖：

- `fft-plug` layer-shell namespace、bottom 层、无键盘焦点、exclusive zone 0；
- PipeWire 默认输出 monitor 的运行时格式读取和自动恢复循环；
- 4096 点 FFT、512 点 hop、Hann 窗、64 个有效频段、dB floor 和时间驱动的 dynamics profile 平滑；
- `soft` / `balanced` / `punchy` profile、8–50 ms renderer 自适应视觉插值，以及活动期间 frame clock / 睡眠期间无 tick 的切换；
- Area / Bars / Curve 共用同一份 `SpectrumSnapshot`；
- 有序有界 PCM FIFO、overrun/discontinuity 计数与 analyzer reset、事件唤醒 DSP worker，以及 latest-only snapshot；
- 左右 anchor 的全宽 layer-shell surface，默认高度为 320 logical px；
- `--debug` 低频诊断输出，包含 `audio.sessions`、`audio.reconnects`、callback、PCM、DSP frame、`dsp.snapshot_age_ms`、activity、render frame、`render.frame_age_ms` 和实际 surface 尺寸，以及启动时一次的 `gl.vendor`/`gl.renderer`/`gl.version`；
- 静音 `ACTIVE -> DECAYING -> SLEEPING -> ACTIVE` 状态；
- Bars 的程序化连续彩虹流光（30 s 色相周期）、半透明材质与顶部高光，以及 Curve 抗锯齿彩色条带；
- 静音、单频、多频、多声道、极低幅值、不同采样率、窗长归一化、边界输入、attack/release profile 和 worker 唤醒测试；
- 彩虹 phase 的刷新率分割等价、回绕、非有限输入和 RGB 范围测试；
- Bars 顶点数量/有限性、材质与生命周期 alpha 分离，以及 ACTIVE/DECAYING/SLEEPING phase 行为测试；
- `cargo test --all-targets --all-features` 的纯逻辑测试覆盖 DSP、pipeline（含 snapshot age）、renderer（含 frame age）和彩虹颜色逻辑，共 32 个测试。

历史 MVP 真实桌面验收（不覆盖 2026-12-25 新增的音频与视觉改动）：

<!-- AI Fix - 2026-11-13 13:51 - 泛化本机音频设备信息 -->
- 440 Hz 测试音 `peak=0.350`、DSP band 峰值 404.1 Hz（band index 3）、snapshot age 2–5 ms；
- 静音后 `DECAYING -> SLEEPING`，`render.frames` 冻结、CPU 0.1%、RSS 稳定；恢复音频后 1 秒内回到 `ACTIVE`；
- 在两个本地输出设备间切换时采集 stream 透明跟随（`sessions` 仍为 1），PipeWire 服务重启后 `sessions=2 reconnects=1` 并自动重连；全部输出设备移除时保持 `Connected` 且不崩溃；
- `niri msg layers` 确认 bottom layer、namespace `fft-plug`、无键盘交互；输出 off/on 触发 surface 与 GL 资源重建；
- 160/120/60 Hz 下 render 帧率分别为 160/120/60；scale 2 与 1.5 下柱体满宽、无接缝；
- 10 分钟 active 负载 CPU 17–19%、RSS 127.9→128.0 MB、0 overrun/drop；5 分钟静音 CPU 0.1%、RSS +56 kB。

仍需验证或评估：

- 逐柱毛玻璃（V3）：受 GTK 4.24 限制阻塞，当前以透明彩虹柱降级；
- 多显示器默认行为（当前环境只有单输出）；
- 壁纸轮换与明暗/高对比/高饱和壁纸对照（未修改用户桌面）；
- 长时间测试按用户批准缩短为 10 + 5 分钟（计划原定 30 + 10）。

## 后续方向

MVP 稳定后再评估：

- Oklch 与 HSL 的真实音乐和桌面 A/B 验收、壁纸/专辑取色；
- glow / bloom；
- waveform / mirror / radial；
- 多显示器独立 surface；
- 指定 PipeWire sink；
- 配置文件；
- AUR 仓库发布与其他发行版打包；
- MPRIS 封面与歌曲状态；
- 其他 renderer。

## 隐私与安全

`fft-plug` 只在内存中分析实时系统输出。默认不保存音频、不保存频谱、不联网。程序只请求音频采集与 layer-shell 显示所需的本地权限。

## 许可证

项目使用 MIT 许可证，完整文本见 `LICENSE`。
