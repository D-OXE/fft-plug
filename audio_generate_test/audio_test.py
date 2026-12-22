import math
import struct
import wave
from pathlib import Path


def write_wav_24bit(path: Path, samples: list[float], sample_rate: int = 48000) -> None:
    """将 [-1.0, 1.0] 的浮点单声道采样写入 24-bit PCM WAV。"""
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(3)  # 24-bit
        wf.setframerate(sample_rate)

        frames = bytearray()
        max_val = (1 << 23) - 1
        for s in samples:
            clamped = max(-1.0, min(1.0, s))
            val = int(round(clamped * max_val))
            # 打包为小端 24-bit 有符号整数
            b = val.to_bytes(3, byteorder="little", signed=True)
            frames.extend(b)
        wf.writeframes(bytes(frames))


def apply_fade(samples: list[float], fade_samples: int) -> list[float]:
    n = len(samples)
    f = min(fade_samples, n // 2)
    out = samples[:]
    for i in range(f):
        w = 0.5 * (1.0 - math.cos(math.pi * i / f))
        out[i] *= w
        out[n - 1 - i] *= w
    return out


def gen_log_sweep(
    f_start: float = 20.0,
    f_end: float = 20000.0,
    duration: float = 12.0,
    sample_rate: int = 48000,
    amp: float = 0.5,
) -> list[float]:
    """生成相位连续的对数扫频信号。"""
    total = int(duration * sample_rate)
    ratio = f_end / f_start
    ln_ratio = math.log(ratio)
    out = []
    for n in range(total):
        t = n / sample_rate
        phase = 2.0 * math.pi * f_start * duration * ((ratio ** (t / duration)) - 1.0) / ln_ratio
        out.append(amp * math.sin(phase))
    return apply_fade(out, int(0.02 * sample_rate))


def gen_tone_steps(
    freqs: list[float],
    step_duration: float = 1.0,
    sample_rate: int = 48000,
    amp: float = 0.4,
) -> list[float]:
    """按频点依次输出单频正弦波，便于核对刻度与旁瓣泄漏。"""
    out = []
    n_step = int(step_duration * sample_rate)
    fade_n = int(0.015 * sample_rate)
    for f in freqs:
        seg = [amp * math.sin(2.0 * math.pi * f * (i / sample_rate)) for i in range(n_step)]
        out.extend(apply_fade(seg, fade_n))
    return out


def gen_extreme_switch(sample_rate: int = 48000, amp: float = 0.5) -> list[float]:
    """低频脉冲与高频窄带/瞬态切换，测试平滑系数与响应速度。"""
    out = []
    # 1. 40 Hz 低频段
    n_low = int(1.5 * sample_rate)
    seg_low = [amp * math.sin(2.0 * math.pi * 40.0 * (i / sample_rate)) for i in range(n_low)]
    out.extend(apply_fade(seg_low, int(0.01 * sample_rate)))

    # 2. 18 kHz 高频段
    n_high = int(1.5 * sample_rate)
    seg_high = [amp * math.sin(2.0 * math.pi * 18000.0 * (i / sample_rate)) for i in range(n_high)]
    out.extend(apply_fade(seg_high, int(0.01 * sample_rate)))

    # 3. 确定性伪随机高频瞬态脉冲串（用 LCG 避免额外依赖）
    state = 123456789
    n_burst = int(1.5 * sample_rate)
    seg_burst = []
    for i in range(n_burst):
        state = (1103515245 * state + 12345) & 0x7FFFFFFF
        noise = (state / 0x3FFFFFFF) - 1.0
        # 每 0.15s 做一个短促包络
        local = (i / sample_rate) % 0.15
        env = math.exp(-local * 45.0) if local < 0.08 else 0.0
        seg_burst.append(amp * 0.8 * noise * env)
    out.extend(seg_burst)
    return out


def main() -> None:
    sample_rate = 48000  # 如需测 22.05kHz Nyquist 可改 44100
    out_dir = Path("fft_test_wavs")
    out_dir.mkdir(exist_ok=True)

    sweep = gen_log_sweep(20.0, 20000.0, duration=12.0, sample_rate=sample_rate)
    write_wav_24bit(out_dir / "01_log_sweep_20_20k.wav", sweep, sample_rate)

    steps = gen_tone_steps(
        [30.0, 100.0, 1000.0, 8000.0, 16000.0, 19000.0],
        step_duration=1.2,
        sample_rate=sample_rate,
    )
    write_wav_24bit(out_dir / "02_tone_steps.wav", steps, sample_rate)

    switch = gen_extreme_switch(sample_rate=sample_rate)
    write_wav_24bit(out_dir / "03_extreme_switch.wav", switch, sample_rate)

    print(f"已生成测试文件到: {out_dir.resolve()} (sample_rate={sample_rate} Hz)")


if __name__ == "__main__":
    main()
