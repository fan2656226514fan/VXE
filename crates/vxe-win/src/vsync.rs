//! 显示器刷新率查询：动画 ticker 按屏幕实际刷新间隔定时，而不是固定 60 Hz（16 ms）。
//!
//! 用 DWM 的合成时序拿到实际刷新周期；拿不到时回退到 60 Hz。
//! 每 2 秒重新采样一次，切换显示器刷新率（如 60↔144 Hz）后会自动跟上。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};

const FALLBACK: Duration = Duration::from_micros(16_667);
const MIN_INTERVAL: Duration = Duration::from_millis(2);
const MAX_INTERVAL: Duration = Duration::from_millis(33);

static CACHED: Mutex<Option<(Duration, Instant)>> = Mutex::new(None);

/// 当前显示器的帧间隔（60 Hz → 16.7 ms，144 Hz → 6.94 ms，165 Hz → 6.06 ms）。
pub fn frame_interval() -> Duration {
    let mut guard = CACHED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    if let Some((interval, sampled_at)) = *guard
        && now.saturating_duration_since(sampled_at) < Duration::from_secs(2)
    {
        return interval;
    }
    let interval = query_interval();
    *guard = Some((interval, now));
    interval
}

fn query_interval() -> Duration {
    let mut info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    if unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.is_ok() {
        let numerator = info.rateRefresh.uiNumerator;
        let denominator = info.rateRefresh.uiDenominator;
        if numerator > 0 && denominator > 0 {
            // rateRefresh = uiNumerator / uiDenominator Hz → period = denominator / numerator 秒。
            let secs = f64::from(denominator) / f64::from(numerator);
            if secs.is_finite() {
                let interval = Duration::from_secs_f64(secs);
                if (MIN_INTERVAL..=MAX_INTERVAL).contains(&interval) {
                    return interval;
                }
            }
        }
    }
    FALLBACK
}

/// 阻塞到下一次垂直同步（备用；动画主循环用 [`frame_interval`] 定时）。
pub fn wait() {
    use windows::Win32::Graphics::Dwm::DwmFlush;
    if unsafe { DwmFlush() }.is_err() {
        std::thread::sleep(frame_interval());
    }
}
