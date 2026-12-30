//! 被动监听：只读 Input Report 的设备由常驻线程收帧，刷新直接读缓存。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::hid;
use vxe_core::battery::profiles::{self, Profile, Transport};
use vxe_core::battery::{BatteryState, DeviceSpec, ReadResult};

const MAX_LISTENERS: usize = 32;
const READ_SLICE_MS: u32 = 500;
const REOPEN_AFTER_S: u64 = 5;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ListenerKey {
    path: String,
    profile_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheState {
    Waiting,
    Heard,
    Gone,
}

struct Cache {
    state: CacheState,
    level: Option<u8>,
    charging: bool,
    seen_at: Option<Instant>,
    first_frame_at: Option<Instant>,
    waited: bool,
    cable_present: bool,
    unplugged_at: Option<Instant>,
    pending_reading: Option<(Option<u8>, bool)>,
    last_frame_at: Option<Instant>,
}

struct Listener {
    cache: Arc<(Mutex<Cache>, Condvar)>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    instance: String,
}

/// 进程级被动监听管理器；由 `AppState` 持有。
pub struct Hub {
    inner: Mutex<HashMap<ListenerKey, Listener>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按当前配置差异启动/停止监听；每轮刷新调用一次。
    pub fn sync(&self, devices: &[DeviceSpec], table: &HashMap<String, Profile>) {
        let mut desired: HashMap<ListenerKey, (DeviceSpec, Profile)> = HashMap::new();
        for dev in devices {
            let Some(profile) = profiles::for_device(dev, table) else {
                continue;
            };
            if profile.request.transport != Transport::Passive {
                continue;
            }
            let Some((path, _)) = hid::passive_path(dev, profile) else {
                continue;
            };
            desired.insert(
                ListenerKey {
                    path,
                    profile_id: profile.id.clone(),
                },
                (dev.clone(), profile.clone()),
            );
        }

        let switch_instances: Vec<String> = devices
            .iter()
            .filter(|dev| {
                profiles::for_device(dev, table)
                    .is_some_and(|profile| profile.id == "nintendo-switch-pro-passive")
            })
            .map(|dev| dev.instance.clone())
            .collect();
        let mut stale_listeners = Vec::new();
        {
            let Ok(mut listeners) = self.inner.lock() else {
                return;
            };
            let stale: Vec<ListenerKey> = listeners
                .keys()
                .filter(|key| {
                    if desired.contains_key(*key) {
                        return false;
                    }
                    if key.profile_id == "nintendo-switch-pro-passive"
                        && let Some(listener) = listeners.get(*key)
                    {
                        return !switch_instances
                            .iter()
                            .any(|instance| listener.instance.eq_ignore_ascii_case(instance));
                    }
                    true
                })
                .cloned()
                .collect();
            for key in stale {
                if let Some(listener) = listeners.remove(&key) {
                    listener.stop.store(true, Ordering::Relaxed);
                    stale_listeners.push(listener);
                }
            }

            for (key, (dev, profile)) in desired {
                if listeners.contains_key(&key) {
                    continue;
                }
                if listeners.len() >= MAX_LISTENERS {
                    eprintln!("[passive] 超过 {MAX_LISTENERS} 个监听，跳过 {}", key.path);
                    continue;
                }
                if let Some(listener) = spawn_listener(key.clone(), dev, profile) {
                    listeners.insert(key, listener);
                }
            }
        }
        // 停止标记已全部发出；在锁外等待 worker 退出，避免阻塞 read/下一轮 sync。
        for mut listener in stale_listeners {
            if let Some(worker) = listener.worker.take() {
                let _ = worker.join();
            }
        }
    }

    pub fn read(&self, dev: &DeviceSpec, profile: &Profile) -> ReadResult {
        let passive_path = hid::passive_path(dev, profile);
        let key = passive_path.as_ref().map(|(path, _)| ListenerKey {
            path: path.clone(),
            profile_id: profile.id.clone(),
        });
        // Clone the shared cache handle and drop the map guard before waiting:
        // the wait can last up to 2.5 s and must not block other devices/sync.
        let cache = {
            let Ok(listeners) = self.inner.lock() else {
                return absent();
            };
            if let Some(key) = key.as_ref() {
                listeners.get(key).map(|listener| Arc::clone(&listener.cache))
            } else if profile.id == "nintendo-switch-pro-passive" {
                listeners
                    .iter()
                    .find(|(key, listener)| {
                        key.profile_id == profile.id
                            && listener.instance.eq_ignore_ascii_case(&dev.instance)
                    })
                    .map(|(_, listener)| Arc::clone(&listener.cache))
            } else {
                None
            }
        };
        let Some(cache) = cache else {
            return absent();
        };
        let (lock, signal) = &*cache;
        let Ok(mut cache) = lock.lock() else {
            return absent();
        };

        if cache.first_frame_at.is_none() && !cache.waited {
            let wait_ms = profile
                .passive
                .map(|passive| passive.initial_wait_ms)
                .unwrap_or(2500);
            let (guard, _) = signal
                .wait_timeout(cache, Duration::from_millis(wait_ms))
                .unwrap_or_else(|poison| poison.into_inner());
            cache = guard;
            cache.waited = true;
        }

        let stale_after_s = profile
            .passive
            .map(|passive| passive.stale_after_s)
            .unwrap_or(15.0);
        let fresh = cache
            .seen_at
            .is_some_and(|seen| still_fresh(stale_after_s, seen.elapsed()));

        if profile.id == "glorious-model-i2-passive" {
            let cable = hid::present_usb_device("093A", "821A");
            if cable {
                cache.cable_present = true;
                cache.unplugged_at = None;
                return ReadResult {
                    state: if cache.level.is_some() {
                        BatteryState::Ok
                    } else {
                        BatteryState::Sleep
                    },
                    level: cache.level,
                    charging: true,
                };
            }
            if cache.cable_present {
                cache.cable_present = false;
                cache.unplugged_at = Some(Instant::now());
            }
            if let Some(unplugged) = cache.unplugged_at {
                let new_frame = cache.seen_at.is_some_and(|seen| seen > unplugged);
                if new_frame {
                    cache.unplugged_at = None;
                } else if unplugged.elapsed() <= Duration::from_secs(390) {
                    return ReadResult {
                        state: BatteryState::Sleep,
                        level: None,
                        charging: false,
                    };
                } else {
                    return absent();
                }
            }
            let age = cache.seen_at.map(|seen| seen.elapsed());
            if fresh {
                return ReadResult {
                    state: BatteryState::Ok,
                    level: cache.level,
                    charging: false,
                };
            }
            return match age {
                Some(age) if age <= Duration::from_secs(390) => ReadResult {
                    state: BatteryState::Sleep,
                    level: cache.level,
                    charging: false,
                },
                Some(_) => absent(),
                None => ReadResult {
                    state: BatteryState::Sleep,
                    level: None,
                    charging: false,
                },
            };
        }

        if profile.id == "delux-inphic-passive" {
            if let Some(seen) = cache.seen_at
                && still_fresh(stale_after_s, seen.elapsed())
            {
                return ReadResult {
                    state: BatteryState::Ok,
                    level: cache.level,
                    charging: cache.charging,
                };
            }
            if cache
                .last_frame_at
                .is_some_and(|seen| seen.elapsed() <= Duration::from_secs(15))
            {
                return ReadResult {
                    state: BatteryState::Sleep,
                    level: cache.level,
                    charging: cache.charging,
                };
            }
            if cache.last_frame_at.is_some() || cache.seen_at.is_some() {
                return absent();
            }
        }

        match cache.state {
            CacheState::Heard => {
                if fresh {
                    ReadResult {
                        state: BatteryState::Ok,
                        level: cache.level,
                        charging: cache.charging,
                    }
                } else if profile.id == "nintendo-switch-pro-passive" {
                    match cache.seen_at {
                        Some(seen) if seen.elapsed() <= Duration::from_secs(300) => ReadResult {
                            state: BatteryState::Sleep,
                            level: cache.level,
                            charging: cache.charging,
                        },
                        Some(_) => absent(),
                        None => ReadResult {
                            state: BatteryState::Sleep,
                            level: cache.level,
                            charging: cache.charging,
                        },
                    }
                } else {
                    ReadResult {
                        state: BatteryState::Sleep,
                        level: None,
                        charging: cache.charging,
                    }
                }
            }
            CacheState::Gone if cache.seen_at.is_some() => ReadResult {
                state: BatteryState::Sleep,
                level: if profile.id == "nintendo-switch-pro-passive" {
                    cache.level
                } else {
                    None
                },
                charging: cache.charging,
            },
            CacheState::Waiting => ReadResult {
                state: BatteryState::Sleep,
                level: None,
                charging: false,
            },
            CacheState::Gone => absent(),
        }
    }
}

fn absent() -> ReadResult {
    ReadResult {
        state: BatteryState::Absent,
        level: None,
        charging: false,
    }
}

/// 缓存帧是否仍算新鲜；`stale_after_s == 0` 关掉过期判断（旧实现同样放行）。
fn still_fresh(stale_after_s: f64, age: Duration) -> bool {
    stale_after_s == 0.0 || age.as_secs_f64() <= stale_after_s
}

fn spawn_listener(key: ListenerKey, dev: DeviceSpec, profile: Profile) -> Option<Listener> {
    let cache = Arc::new((
        Mutex::new(Cache {
            state: CacheState::Waiting,
            level: None,
            charging: false,
            seen_at: None,
            first_frame_at: None,
            waited: false,
            cable_present: false,
            unplugged_at: None,
            pending_reading: None,
            last_frame_at: None,
        }),
        Condvar::new(),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let worker_cache = Arc::clone(&cache);
    let worker_stop = Arc::clone(&stop);
    let instance = dev.instance.clone();
    let path = key.path.clone();
    let worker = thread::Builder::new()
        .name("vxe-passive".to_string())
        .spawn(move || run_listener(key, dev, profile, worker_cache, worker_stop))
        .map_err(|error| {
            eprintln!("[passive] 启动监听线程失败 {path}: {error}");
        })
        .ok()?;
    Some(Listener {
        cache,
        stop,
        worker: Some(worker),
        instance,
    })
}

fn run_listener(
    key: ListenerKey,
    dev: DeviceSpec,
    profile: Profile,
    cache: Arc<(Mutex<Cache>, Condvar)>,
    stop: Arc<AtomicBool>,
) {
    let mut path = key.path;
    let mut in_len = profile.request.in_len.unwrap_or(64);
    let mut reader: Option<hid::PassiveReader> = None;
    let mut last_frame = Instant::now();
    let mut backoff = Duration::from_secs(1);

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if reader.is_none() {
            if let Some((new_path, new_len)) = hid::passive_path(&dev, &profile) {
                path = new_path;
                in_len = new_len;
            }
            reader = hid::PassiveReader::open(&path, &dev.pid);
            if reader.is_none() {
                mark_gone(&cache);
                if !sleep_stop(&stop, backoff) {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(10));
                continue;
            }
            backoff = Duration::from_secs(1);
        }

        let Some(active) = reader.as_ref() else {
            continue;
        };
        if let Some((level, charging)) =
            active.read(usize::from(in_len).min(1024), READ_SLICE_MS, &profile)
        {
            let (lock, signal) = &*cache;
            if let Ok(mut cache) = lock.lock() {
                let now = Instant::now();
                if profile.id == "delux-inphic-passive" {
                    cache.last_frame_at = Some(now);
                    let sample = (level, charging);
                    let confirmed = delux_reading_confirmed(cache.pending_reading, sample);
                    cache.pending_reading = Some(sample);
                    if confirmed {
                        cache.state = CacheState::Heard;
                        cache.level = level;
                        cache.charging = charging;
                        cache.seen_at = Some(now);
                        if cache.first_frame_at.is_none() {
                            cache.first_frame_at = Some(now);
                        }
                        signal.notify_all();
                    }
                } else {
                    cache.state = CacheState::Heard;
                    cache.level = level;
                    cache.charging = charging;
                    cache.seen_at = Some(now);
                    if cache.first_frame_at.is_none() {
                        cache.first_frame_at = Some(now);
                    }
                    signal.notify_all();
                }
            }
            last_frame = Instant::now();
        } else if last_frame.elapsed() >= Duration::from_secs(REOPEN_AFTER_S) {
            reader = None;
            last_frame = Instant::now();
        }
    }
}

fn delux_reading_confirmed(
    previous: Option<(Option<u8>, bool)>,
    current: (Option<u8>, bool),
) -> bool {
    previous == Some(current)
}

fn mark_gone(cache: &Arc<(Mutex<Cache>, Condvar)>) {
    let (lock, signal) = &**cache;
    if let Ok(mut cache) = lock.lock() {
        cache.state = CacheState::Gone;
        signal.notify_all();
    }
}

fn sleep_stop(stop: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{delux_reading_confirmed, still_fresh};
    use std::time::Duration;

    #[test]
    fn delux_readings_need_two_consecutive_agreements() {
        let fake_full = (Some(100), false);
        let real = (Some(60), true);
        assert!(!delux_reading_confirmed(None, fake_full));
        assert!(!delux_reading_confirmed(Some(fake_full), real));
        assert!(delux_reading_confirmed(Some(real), real));
        assert!(!delux_reading_confirmed(Some(real), (Some(95), false)));
    }

    #[test]
    fn stale_window_matches_profile_rule() {
        // 15 秒窗口：刚收到的帧算新鲜，超时后判休眠。
        assert!(still_fresh(15.0, Duration::from_millis(0)));
        assert!(still_fresh(15.0, Duration::from_secs(15)));
        assert!(!still_fresh(15.0, Duration::from_millis(15_001)));
        // 0 = 关闭过期判断，和旧实现的 `stale_after_s == 0.0` 分支一致。
        assert!(still_fresh(0.0, Duration::from_secs(86_400)));
    }
}
