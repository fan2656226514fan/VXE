//! 罗技 G HUB 本地 WebSocket 只读桥接。
//!
//! G HUB 代理（`lghub_agent.exe`）在本机 `127.0.0.1:9010` 暴露内部 JSON WebSocket。
//! 这里只发送 `GET` / `SUBSCRIBE` 读取设备列表和电量，在原生 HID++ 接口被 G HUB
//! 占用（共享冲突）时提供兜底读数。G HUB 未运行时后台静默退避重试，不阻塞刷新。

use std::collections::{HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use vxe_core::battery::DeviceSpec;
use vxe_core::ui_logic::{display_label, friendly_name};

use crate::hidpp::HidppDevice;
use crate::util::clean_device_label;

const HOST: &str = "127.0.0.1";
const PORT: u16 = 9010;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const RETRY_INITIAL: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(5);
const READ_SLICE: Duration = Duration::from_secs(5);
const FRAME_MAX: usize = 4 * 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

const GENERIC_ASCII: &[&str] = &[
    "logitech",
    "wireless",
    "lightspeed",
    "mouse",
    "gaming",
    "keyboard",
    "headset",
    "earbuds",
    "receiver",
    "wired",
    "hidpp",
    "hid",
    "usb",
    "bluetooth",
    "2.4g",
    "2.4ghz",
];

const GENERIC_CJK: &[&str] = &[
    "无线游戏耳机",
    "无线机械键盘",
    "无线键盘",
    "无线鼠标",
    "游戏耳机",
    "无线耳机",
    "游戏鼠标",
    "蓝牙耳机",
    "蓝牙键盘",
    "蓝牙鼠标",
    "耳机",
    "鼠标",
    "键盘",
    "接收器",
    "设备",
    "无线",
    "有线",
    "蓝牙",
    "罗技",
];

/// G HUB 电量读数（仅保留 VXE 需要的百分比与充电状态）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GhubReading {
    pub level: u8,
    pub charging: bool,
    /// G HUB 显示名（用于默认标签「罗技设备 N」补名）。
    pub name: String,
}

/// 一台 G HUB 设备的只读快照。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GhubDevice {
    pub id: String,
    pub has_battery: bool,
    /// `deviceUnitId` 十进制串转成 u32，与 HID++ 0x0003 的 4 字节 unit ID（大端）对应。
    pub unit: Option<u32>,
    pub model: String,
    pub display_name: String,
    pub extended_name: String,
    pub device_type: String,
    pub state: String,
    pub connection: String,
    pub percentage: Option<u8>,
    pub charging: bool,
    pub fully_charged: bool,
    /// `activeInterfaces[].path` 里的 (VID, PID) 对（无线鼠标对应接收器 PID）。
    pub interface_ids: Vec<(u16, u16)>,
    /// USB 实例段（如 `7&bc9e7fe&0&0002`），用于与 VXE 的 HID 接口路径对齐。
    pub instance_tokens: Vec<String>,
}

struct HubState {
    devices: Vec<GhubDevice>,
    first_attempt_done: bool,
    desired: bool,
}

static HUB: OnceLock<(Mutex<HubState>, Condvar)> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();

fn hub() -> &'static (Mutex<HubState>, Condvar) {
    HUB.get_or_init(|| {
        (
            Mutex::new(HubState {
                devices: Vec::new(),
                first_attempt_done: false,
                desired: false,
            }),
            Condvar::new(),
        )
    })
}

fn lock_state() -> MutexGuard<'static, HubState> {
    hub().0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn is_desired() -> bool {
    lock_state().desired
}

/// 按需启动后台只读桥接线程；重复调用只唤醒/保持运行。
pub fn start() {
    let (lock, cv) = hub();
    {
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.desired {
            guard.first_attempt_done = false;
        }
        guard.desired = true;
        cv.notify_all();
    }
    STARTED.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("vxe-ghub".to_string())
            .spawn(worker_loop);
        if spawned.is_err() {
            mark_first_attempt_done();
        }
    });
}

/// 停止轮询与重连：没有 HID++ 设备时不再常驻请求 G HUB，状态立即清空。
pub fn stop() {
    let (lock, cv) = hub();
    let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.desired = false;
    guard.devices.clear();
    guard.first_attempt_done = true;
    cv.notify_all();
}

/// 读取当前快照；首次尝试尚未结束时最多等待 `timeout`。
///
/// G HUB 未运行时连接会被立刻拒绝，等待通常不足 1ms。
pub fn snapshot_wait(timeout: Duration) -> Vec<GhubDevice> {
    start();
    if timeout.is_zero() {
        return snapshot();
    }
    let (_, cv) = hub();
    let guard = lock_state();
    let (guard, _) = cv
        .wait_timeout_while(guard, timeout, |state| !state.first_attempt_done)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.devices.clone()
}

/// 读取当前快照（不触碰网络、不等待）。
pub fn snapshot() -> Vec<GhubDevice> {
    lock_state().devices.clone()
}

/// 用全局 G HUB 快照匹配指定 HID++ 设备。
pub fn reading_for(spec: &DeviceSpec, runtime: Option<&HidppDevice>) -> Option<GhubReading> {
    reading_for_devices(spec, runtime, &snapshot())
}

/// 用给定 G HUB 快照匹配并返回可用的电量读数。
pub fn reading_for_devices(
    spec: &DeviceSpec,
    runtime: Option<&HidppDevice>,
    devices: &[GhubDevice],
) -> Option<GhubReading> {
    if devices.is_empty() {
        return None;
    }
    let query = MatchQuery::from(spec, runtime);
    let index = pick_match(&query, devices)?;
    reading_of(&devices[index])
}

fn mark_first_attempt_done() {
    let (lock, cv) = hub();
    let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.desired {
        guard.first_attempt_done = true;
    }
    cv.notify_all();
}

fn publish_devices(devices: Vec<GhubDevice>) {
    let (lock, cv) = hub();
    let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.desired {
        return;
    }
    guard.devices = devices;
    guard.first_attempt_done = true;
    cv.notify_all();
}

fn mark_disconnected() {
    let (lock, cv) = hub();
    let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.desired {
        return;
    }
    guard.devices.clear();
    guard.first_attempt_done = true;
    cv.notify_all();
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RequestError {
    Timeout(String),
    Connection(String),
    Protocol(String),
}

fn worker_loop() {
    let mut backoff = RETRY_INITIAL;
    loop {
        {
            let (lock, cv) = hub();
            let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !guard.desired {
                guard = cv.wait(guard).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        if !is_desired() {
            continue;
        }
        let started = Instant::now();
        if let Err(error) = serve_session() {
            match error {
                RequestError::Connection(_) => mark_disconnected(),
                // 非连接级错误保留上次快照，避免单次超时/异常清空全部读数。
                RequestError::Timeout(_) | RequestError::Protocol(_) => {}
            }
        }
        if !is_desired() {
            backoff = RETRY_INITIAL;
            continue;
        }
        if started.elapsed() >= Duration::from_secs(60) {
            backoff = RETRY_INITIAL;
        }
        // 退避期间可被 stop() 立即唤醒；停止后不再重连。
        let (lock, cv) = hub();
        let guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, backoff, |state| state.desired)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.desired {
            drop(guard);
            backoff = RETRY_INITIAL;
            continue;
        }
        drop(guard);
        backoff = (backoff * 2).min(RETRY_MAX);
    }
}

fn serve_session() -> Result<(), RequestError> {
    if !is_desired() {
        return Ok(());
    }
    let mut ws = WsClient::connect(HOST, PORT).map_err(RequestError::Connection)?;
    ws.subscribe("/devices/state/changed")
        .map_err(RequestError::Connection)?;
    ws.subscribe("/battery/state/changed")
        .map_err(RequestError::Connection)?;
    let mut devices: Vec<GhubDevice> = Vec::new();
    let mut next_poll = Instant::now();
    loop {
        if !is_desired() {
            return Ok(());
        }
        if Instant::now() >= next_poll {
            match fetch_snapshot(&mut ws) {
                Ok(fresh) => {
                    devices = fresh;
                    publish_devices(devices.clone());
                    // 部分 G HUB 版本的订阅只生效一次，顺带周期性补订阅。
                    let _ = ws.subscribe("/devices/state/changed");
                    let _ = ws.subscribe("/battery/state/changed");
                    next_poll = Instant::now() + POLL_INTERVAL;
                }
                Err(RequestError::Connection(error)) => return Err(RequestError::Connection(error)),
                Err(error) => {
                    eprintln!("[ghub] 刷新快照失败，保留上次快照: {error:?}");
                    next_poll = Instant::now() + Duration::from_secs(5);
                }
            }
        }
        let remaining = next_poll.saturating_duration_since(Instant::now());
        let wait = remaining
            .min(READ_SLICE)
            .min(Duration::from_secs(1));
        if wait.is_zero() {
            continue;
        }
        let Some(message) = ws
            .next_message(wait)
            .map_err(RequestError::Connection)?
        else {
            continue;
        };
        match handle_event(&mut devices, &message) {
            EventAction::None => {}
            EventAction::Changed => publish_devices(devices.clone()),
            EventAction::Refresh => next_poll = Instant::now(),
        }
        if message
            .get("verb")
            .and_then(Value::as_str)
            .is_some_and(|verb| verb.eq_ignore_ascii_case("BROADCAST"))
        {
            let _ = ws.subscribe("/devices/state/changed");
            let _ = ws.subscribe("/battery/state/changed");
        }
    }
}

fn fetch_snapshot(ws: &mut WsClient) -> Result<Vec<GhubDevice>, RequestError> {
    fetch_snapshot_with_timeout(ws, REQUEST_TIMEOUT)
}

fn fetch_snapshot_with_timeout(
    ws: &mut WsClient,
    timeout: Duration,
) -> Result<Vec<GhubDevice>, RequestError> {
    let response = ws.request("/devices/list", timeout)?;
    if !response_ok(&response) {
        return Err(RequestError::Protocol(format!(
            "/devices/list 返回 {}",
            response_code(&response)
        )));
    }
    let infos = response
        .pointer("/payload/deviceInfos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut devices = parse_device_infos(&infos);
    for device in &mut devices {
        let path = format!("/battery/{}/state", device.id);
        let response = match ws.request(&path, timeout) {
            Ok(response) => response,
            Err(RequestError::Connection(error)) => {
                return Err(RequestError::Connection(error));
            }
            // 单台超时/非成功响应跳过该设备，保留其它设备快照。
            Err(RequestError::Timeout(_)) | Err(RequestError::Protocol(_)) => continue,
        };
        if response_ok(&response)
            && let Some(payload) = response.get("payload")
        {
            apply_battery_full(device, payload);
        }
    }
    devices.retain(|device| !device.id.is_empty() && (device.has_battery || device.percentage.is_some()));
    Ok(devices)
}

fn parse_device_infos(infos: &[Value]) -> Vec<GhubDevice> {
    let mut out = Vec::new();
    for info in infos {
        let has_battery = info
            .pointer("/capabilities/hasBatteryStatus")
            .and_then(Value::as_bool);
        if has_battery != Some(true) {
            continue;
        }
        let id = text_field(info, "id");
        if id.is_empty() {
            continue;
        }
        let connection = [
            text_field(info, "connectionType"),
            text_field(info, "displayConnectionType"),
        ]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        let mut interface_ids = Vec::new();
        let mut instance_tokens = Vec::new();
        if let Some(interfaces) = info.get("activeInterfaces").and_then(Value::as_array) {
            for interface in interfaces {
                if let Some(path) = interface.get("path").and_then(Value::as_str) {
                    parse_path_metadata(path, &mut interface_ids, &mut instance_tokens);
                }
            }
        }
        if let Some(path) = info.get("path").and_then(Value::as_str) {
            parse_path_metadata(path, &mut interface_ids, &mut instance_tokens);
        }
        interface_ids.sort_unstable();
        interface_ids.dedup();
        instance_tokens.sort_unstable();
        instance_tokens.dedup();
        out.push(GhubDevice {
            id,
            has_battery: has_battery == Some(true),
            unit: info.get("deviceUnitId").and_then(parse_unit_id),
            model: text_field(info, "deviceModel"),
            display_name: text_field(info, "displayName"),
            extended_name: text_field(info, "extendedDisplayName"),
            device_type: text_field(info, "deviceType"),
            state: text_field(info, "state"),
            connection,
            percentage: None,
            charging: false,
            fully_charged: false,
            interface_ids,
            instance_tokens,
        });
    }
    out
}

fn text_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn parse_unit_id(value: &Value) -> Option<u32> {
    let raw = match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.as_u64()?.to_string(),
        _ => return None,
    };
    if raw.is_empty() {
        return None;
    }
    if let Ok(number) = raw.parse::<u64>()
        && let Ok(unit) = u32::try_from(number)
    {
        return Some(unit);
    }
    let hex = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")).unwrap_or(&raw);
    u32::from_str_radix(hex, 16).ok()
}

fn parse_percentage(value: &Value) -> Option<u8> {
    value
        .as_f64()
        .filter(|number| number.is_finite() && (0.0..=100.0).contains(number))
        .map(|number| number.round() as u8)
}

fn apply_battery_full(device: &mut GhubDevice, payload: &Value) {
    if let Some(id) = payload.get("deviceId").and_then(Value::as_str)
        && !id.is_empty()
        && id != device.id
    {
        return;
    }
    let removed = payload
        .get("isBatteryRemoved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let unsupported = payload
        .get("batteryStateOfChargeSupport")
        .and_then(Value::as_str)
        .is_some_and(|flag| flag.eq_ignore_ascii_case("STATE_OF_CHARGE_UNSUPPORTED"));
    device.charging = payload
        .get("charging")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    device.fully_charged = payload
        .get("fullyCharged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if removed || unsupported {
        device.percentage = None;
        device.charging = false;
        device.fully_charged = false;
    } else {
        device.percentage = payload.get("percentage").and_then(parse_percentage);
    }
}

fn apply_battery_event(device: &mut GhubDevice, payload: &Value) {
    if payload
        .get("isBatteryRemoved")
        .and_then(Value::as_bool)
        == Some(true)
        || payload
            .get("batteryStateOfChargeSupport")
            .and_then(Value::as_str)
            .is_some_and(|flag| flag.eq_ignore_ascii_case("STATE_OF_CHARGE_UNSUPPORTED"))
    {
        device.percentage = None;
        device.charging = false;
        device.fully_charged = false;
        return;
    }
    if let Some(value) = payload.get("percentage") {
        device.percentage = parse_percentage(value);
    }
    if let Some(value) = payload.get("charging").and_then(Value::as_bool) {
        device.charging = value;
    }
    if let Some(value) = payload.get("fullyCharged").and_then(Value::as_bool) {
        device.fully_charged = value;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventAction {
    None,
    Changed,
    Refresh,
}

fn handle_event(devices: &mut [GhubDevice], message: &Value) -> EventAction {
    let path = message.get("path").and_then(Value::as_str).unwrap_or("");
    let verb = message.get("verb").and_then(Value::as_str).unwrap_or("");
    if path == "/devices/state/changed" && !verb.eq_ignore_ascii_case("GET") {
        return EventAction::Refresh;
    }
    let battery_path = path == "/battery/state/changed"
        || (path.starts_with("/battery/")
            && path.ends_with("/state")
            && verb.eq_ignore_ascii_case("BROADCAST"));
    if !battery_path {
        return EventAction::None;
    }
    let Some(payload) = message.get("payload") else {
        return EventAction::Refresh;
    };
    let mut device_id = payload
        .get("deviceId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if device_id.is_empty()
        && let Some(rest) = path
            .strip_prefix("/battery/")
            .and_then(|rest| rest.strip_suffix("/state"))
        && !rest.is_empty()
        && rest != "state"
    {
        device_id = rest.to_owned();
    }
    if device_id.is_empty() {
        return EventAction::Refresh;
    }
    let Some(device) = devices.iter_mut().find(|device| device.id == device_id) else {
        return EventAction::Refresh;
    };
    let mut updated = device.clone();
    apply_battery_event(&mut updated, payload);
    if updated == *device {
        EventAction::None
    } else {
        *device = updated;
        EventAction::Changed
    }
}

fn reading_of(device: &GhubDevice) -> Option<GhubReading> {
    if !device.state.is_empty() && !device.state.eq_ignore_ascii_case("ACTIVE") {
        return None;
    }
    let level = device.percentage.filter(|level| *level <= 100)?;
    let raw_name = if !device.display_name.trim().is_empty() {
        device.display_name.trim()
    } else {
        device.extended_name.trim()
    };
    Some(GhubReading {
        level,
        charging: device.charging || device.fully_charged,
        name: clean_device_label(raw_name, ""),
    })
}

struct MatchQuery {
    unit: Option<u32>,
    instance_tokens: HashSet<String>,
    interfaces: HashSet<(u16, u16)>,
    cores: HashSet<String>,
}

impl MatchQuery {
    fn from(spec: &DeviceSpec, runtime: Option<&HidppDevice>) -> Self {
        let mut instance_tokens = HashSet::new();
        let mut interfaces = HashSet::new();
        extend_path_metadata(&spec.instance, &mut instance_tokens, &mut interfaces);
        let spec_vid = parse_hex16(&spec.vid);
        let runtime_vid = runtime.and_then(|runtime| parse_hex16(&runtime.vid)).or(spec_vid);
        if let Some(pid) = parse_hex16(&spec.pid)
            && let Some(vid) = spec_vid
        {
            interfaces.insert((vid, pid));
        }
        if let Some(pid) = parse_hex16(&spec.wired_pid) {
            let vid = parse_hex16(&spec.wired_vid).or(spec_vid);
            if let Some(vid) = vid {
                interfaces.insert((vid, pid));
            }
        }
        let mut labels: Vec<&str> = vec![spec.label.as_str(), spec.model.as_str()];
        if let Some(runtime) = runtime {
            extend_path_metadata(&runtime.addr, &mut instance_tokens, &mut interfaces);
            if let Some(pid) = parse_hex16(&runtime.pid)
                && let Some(vid) = parse_hex16(&runtime.vid).or(runtime_vid)
            {
                interfaces.insert((vid, pid));
            }
            labels.push(runtime.label.as_str());
        }
        let mut cores = HashSet::new();
        for label in labels {
            if is_default_label(label) {
                continue;
            }
            for core in name_cores(label) {
                cores.insert(core);
            }
        }
        Self {
            unit: runtime.and_then(|runtime| runtime.unit).map(u32::from_be_bytes),
            instance_tokens,
            interfaces,
            cores,
        }
    }
}

fn extend_path_metadata(
    path: &str,
    instance_tokens: &mut HashSet<String>,
    interfaces: &mut HashSet<(u16, u16)>,
) {
    let lower = path.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return;
    }
    if let (Some(vid), Some(pid)) = (hex_after(&lower, "vid_"), hex_after(&lower, "pid_")) {
        interfaces.insert((vid, pid));
    }
    for part in lower.split(|c: char| !(c.is_ascii_alphanumeric() || c == '&')) {
        if part.len() >= 5
            && part.matches('&').count() >= 2
            && part.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            instance_tokens.insert(part.to_string());
        }
    }
}

fn parse_path_metadata(path: &str, ids: &mut Vec<(u16, u16)>, tokens: &mut Vec<String>) {
    let mut id_set = HashSet::new();
    let mut token_set = HashSet::new();
    for pair in ids.iter().copied() {
        id_set.insert(pair);
    }
    for token in tokens.iter() {
        token_set.insert(token.clone());
    }
    extend_path_metadata(path, &mut token_set, &mut id_set);
    *ids = id_set.into_iter().collect();
    *tokens = token_set.into_iter().collect();
}

fn parse_hex16(raw: &str) -> Option<u16> {
    let text = raw.trim();
    let text = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    u16::from_str_radix(text, 16).ok()
}

fn hex_after(text: &str, key: &str) -> Option<u16> {
    let start = text.find(key)? + key.len();
    let digits: String = text[start..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .take(4)
        .collect();
    (digits.len() == 4)
        .then(|| u16::from_str_radix(&digits, 16).ok())
        .flatten()
}

fn is_default_label(label: &str) -> bool {
    let Some(rest) = label.trim().strip_prefix("罗技设备 ") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
}

fn pick_match(query: &MatchQuery, devices: &[GhubDevice]) -> Option<usize> {
    if let Some(unit) = query.unit {
        let matches: Vec<usize> = devices
            .iter()
            .enumerate()
            .filter(|(_, device)| device.unit == Some(unit))
            .map(|(index, _)| index)
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }
    if !query.instance_tokens.is_empty() {
        let matches: Vec<usize> = devices
            .iter()
            .enumerate()
            .filter(|(_, device)| {
                device
                    .instance_tokens
                    .iter()
                    .any(|token| query.instance_tokens.contains(token))
            })
            .map(|(index, _)| index)
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }
    if !query.cores.is_empty() {
        let matches: Vec<usize> = devices
            .iter()
            .enumerate()
            .filter(|(_, device)| {
                let core_set = hub_cores(device);
                core_set.iter().any(|core| query.cores.contains(core))
            })
            .map(|(index, _)| index)
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }
    if !query.interfaces.is_empty() {
        let matches: Vec<usize> = devices
            .iter()
            .enumerate()
            .filter(|(_, device)| {
                device
                    .interface_ids
                    .iter()
                    .any(|pair| query.interfaces.contains(pair))
            })
            .map(|(index, _)| index)
            .collect();
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }
    None
}

fn hub_cores(device: &GhubDevice) -> HashSet<String> {
    let mut out = HashSet::new();
    for raw in [&device.display_name, &device.extended_name, &device.model] {
        for core in name_cores(raw) {
            out.insert(core);
        }
    }
    out
}

fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
    )
}

fn strip_generic_cjk(token: &str) -> String {
    let mut text = token.to_owned();
    loop {
        let mut changed = false;
        for word in GENERIC_CJK {
            if text.contains(*word) {
                text = text.replace(*word, "");
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    text
}

fn name_cores(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut variants: Vec<String> = Vec::new();
    let push_variant = |value: &str, variants: &mut Vec<String>| {
        let text = value.trim();
        if !text.is_empty() && !variants.iter().any(|existing| existing == text) {
            variants.push(text.to_owned());
        }
    };
    push_variant(trimmed, &mut variants);
    if let Some(name) = friendly_name(trimmed) {
        push_variant(name, &mut variants);
    }
    let mapped = display_label(trimmed);
    if mapped != trimmed {
        push_variant(&mapped, &mut variants);
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["罗技 logitech ", "logitech ", "罗技 "] {
        if lower.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim();
            push_variant(rest, &mut variants);
            if let Some(name) = friendly_name(rest) {
                push_variant(name, &mut variants);
            }
            break;
        }
    }
    let mut cores = Vec::new();
    for variant in &variants {
        let mut tokens = Vec::new();
        for piece in variant.split(|c: char| !(c.is_ascii_alphanumeric() || is_cjk(c))) {
            if piece.is_empty() {
                continue;
            }
            let lower = piece.to_ascii_lowercase();
            let stripped = strip_generic_cjk(&lower);
            if stripped.is_empty() || GENERIC_ASCII.contains(&stripped.as_str()) {
                continue;
            }
            tokens.push(stripped);
        }
        let core = tokens.concat();
        if core.chars().count() >= 3 && !cores.contains(&core) {
            cores.push(core);
        }
    }
    cores.sort();
    cores
}

fn response_ok(value: &Value) -> bool {
    value
        .pointer("/result/code")
        .and_then(Value::as_str)
        .is_some_and(|code| code.eq_ignore_ascii_case("SUCCESS"))
}

fn response_code(value: &Value) -> &str {
    value
        .pointer("/result/code")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
}

fn response_matches(value: &Value, msg_id: &str, path: &str) -> bool {
    if value
        .get("verb")
        .and_then(Value::as_str)
        .is_some_and(|verb| verb.eq_ignore_ascii_case("BROADCAST"))
    {
        return false;
    }
    let id = value
        .get("msgId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !id.is_empty() {
        return id == msg_id;
    }
    value.get("path").and_then(Value::as_str) == Some(path)
        && (value.get("result").is_some() || value.get("payload").is_some())
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
}

// ---------------------------------------------------------------------------
// Minimal RFC 6455 WebSocket client (ws:// loopback only)
// ---------------------------------------------------------------------------

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    fragments: Vec<u8>,
    fragment_opcode: Option<u8>,
    next_id: u64,
    /// 等待请求响应期间收到的广播/事件，稍后按顺序交给事件循环处理。
    pending: VecDeque<Value>,
}

impl WsClient {
    fn connect(host: &str, port: u16) -> Result<Self, String> {
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(|error| format!("解析 G HUB 地址失败：{error}"))?
            .collect();
        let Some(addr) = addrs.first().copied() else {
            return Err("解析 G HUB 地址失败".to_string());
        };
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|error| format!("无法连接 {host}:{port}：{error}"))?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
            .map_err(|error| format!("设置 G HUB 读取超时失败：{error}"))?;
        stream
            .set_write_timeout(Some(HANDSHAKE_TIMEOUT))
            .map_err(|error| format!("设置 G HUB 写入超时失败：{error}"))?;
        let key = base64_encode(&random_bytes());
        let request = format!(
            "GET / HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: json\r\nOrigin: file://\r\nPragma: no-cache\r\nCache-Control: no-cache\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("发送 G HUB 握手失败：{error}"))?;
        let mut raw = Vec::new();
        let header_end = loop {
            if let Some(position) = find_header_end(&raw) {
                break position;
            }
            if raw.len() > 65536 {
                return Err("G HUB 握手响应过大".to_string());
            }
            let mut chunk = [0u8; 1024];
            match stream.read(&mut chunk) {
                Ok(0) => return Err("G HUB 在握手完成前关闭了连接".to_string()),
                Ok(count) => raw.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Err("等待 G HUB 握手响应超时".to_string());
                }
                Err(error) => return Err(format!("读取 G HUB 握手响应失败：{error}")),
            }
        };
        let head = String::from_utf8_lossy(&raw[..header_end]);
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or_default();
        if !status.starts_with("HTTP/1.1 101") {
            return Err(format!("G HUB WebSocket 握手失败：{status}"));
        }
        let mut headers = Vec::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
            }
        }
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let expected = base64_encode(&sha1(format!("{key}{WS_GUID}").as_bytes()));
        match header("sec-websocket-accept") {
            None => {
                return Err(
                    "G HUB WebSocket 握手校验失败（缺少 Sec-WebSocket-Accept）".to_string(),
                );
            }
            Some(accept) if accept != expected => {
                return Err(
                    "G HUB WebSocket 握手校验失败（Sec-WebSocket-Accept 不匹配）".to_string(),
                );
            }
            Some(_) => {}
        }
        if header("sec-websocket-extensions").is_some() {
            return Err("G HUB 使用了未请求的 WebSocket 扩展".to_string());
        }
        Ok(Self {
            stream,
            buf: raw[header_end + 4..].to_vec(),
            fragments: Vec::new(),
            fragment_opcode: None,
            next_id: 0,
            pending: VecDeque::new(),
        })
    }

    fn send_json(&mut self, value: &Value) -> Result<(), String> {
        let text = serde_json::to_string(value)
            .map_err(|error| format!("序列化 G HUB 请求失败：{error}"))?;
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask = random_bytes();
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= usize::from(u16::MAX) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask[..4]);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index & 3]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|error| format!("发送到 G HUB 失败：{error}"))
    }

    fn subscribe(&mut self, path: &str) -> Result<(), String> {
        self.send_json(&json!({
            "msgId": "",
            "verb": "SUBSCRIBE",
            "path": path,
        }))
    }

    fn request(&mut self, path: &str, timeout: Duration) -> Result<Value, RequestError> {
        self.next_id = self.next_id.wrapping_add(1);
        let msg_id = format!("vxe-{}", self.next_id);
        self.send_json(&json!({
            "msgId": msg_id,
            "verb": "GET",
            "path": path,
        }))
        .map_err(RequestError::Connection)?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RequestError::Timeout(format!(
                    "等待 G HUB {path} 响应超时"
                )));
            }
            let Some(message) = self
                .next_wire_message(remaining)
                .map_err(RequestError::Connection)?
            else {
                continue;
            };
            if response_matches(&message, &msg_id, path) {
                return Ok(message);
            }
            // 等响应期间到达的广播/事件不能丢，先排队给事件循环。
            self.pending.push_back(message);
        }
    }

    fn next_message(&mut self, timeout: Duration) -> Result<Option<Value>, String> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(Some(message));
        }
        self.next_wire_message(timeout)
    }

    fn next_wire_message(&mut self, timeout: Duration) -> Result<Option<Value>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(message) = self.parse_buffered()? {
                return Ok(Some(message));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            self.stream
                .set_read_timeout(Some(remaining))
                .map_err(|error| format!("设置 G HUB 读取超时失败：{error}"))?;
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("G HUB 关闭了连接".to_string()),
                Ok(count) => self.buf.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(format!("读取 G HUB 响应失败：{error}")),
            }
        }
    }

    fn parse_buffered(&mut self) -> Result<Option<Value>, String> {
        loop {
            if self.buf.len() < 2 {
                return Ok(None);
            }
            let first = self.buf[0];
            let second = self.buf[1];
            let fin = first & 0x80 != 0;
            let opcode = first & 0x0f;
            let masked = second & 0x80 != 0;
            let (offset, length) = match second & 0x7f {
                126 => {
                    if self.buf.len() < 4 {
                        return Ok(None);
                    }
                    (4, u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize)
                }
                127 => {
                    if self.buf.len() < 10 {
                        return Ok(None);
                    }
                    let bytes = self.buf[2..10].try_into().unwrap_or([0u8; 8]);
                    let length = u64::from_be_bytes(bytes);
                    if length > FRAME_MAX as u64 {
                        return Err("G HUB 响应帧过大".to_string());
                    }
                    (10, length as usize)
                }
                length => (2, usize::from(length)),
            };
            let mask_len = if masked { 4 } else { 0 };
            let total = offset + mask_len + length;
            if self.buf.len() < total {
                return Ok(None);
            }
            let payload_raw = self.buf[offset + mask_len..total].to_vec();
            let mask = masked.then(|| self.buf[offset..offset + 4].to_vec());
            self.buf.drain(..total);
            let payload: Vec<u8> = if let Some(mask) = mask {
                payload_raw
                    .iter()
                    .enumerate()
                    .map(|(index, byte)| byte ^ mask[index & 3])
                    .collect()
            } else {
                payload_raw
            };
            match opcode {
                0x0 => {
                    let Some(fragment_opcode) = self.fragment_opcode else {
                        continue;
                    };
                    self.fragments.extend_from_slice(&payload);
                    if self.fragments.len() > FRAME_MAX {
                        return Err("G HUB 响应过大".to_string());
                    }
                    if fin {
                        let full = std::mem::take(&mut self.fragments);
                        self.fragment_opcode = None;
                        if fragment_opcode == 0x1
                            && let Ok(value) = serde_json::from_slice::<Value>(&full)
                        {
                            return Ok(Some(value));
                        }
                    }
                }
                0x1 => {
                    if fin {
                        if let Ok(value) = serde_json::from_slice::<Value>(&payload) {
                            return Ok(Some(value));
                        }
                    } else {
                        self.fragment_opcode = Some(0x1);
                        self.fragments = payload;
                    }
                }
                0x2 => {
                    if fin {
                        // Binary messages carry no G HUB JSON updates.
                    } else {
                        self.fragment_opcode = Some(0x2);
                        self.fragments = payload;
                    }
                }
                0x8 => return Err("G HUB 关闭了连接".to_string()),
                0x9 => self.send_frame(0xA, &payload)?,
                0xA => {}
                _ => {}
            }
        }
    }
}

static RANDOM_COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

fn random_bytes() -> [u8; 16] {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let counter = RANDOM_COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let mut state = time ^ pid.rotate_left(32) ^ counter;
    let mut out = [0u8; 16];
    for chunk in out.chunks_mut(8) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^= value >> 31;
        chunk.copy_from_slice(&value.to_le_bytes()[..chunk.len()]);
    }
    out
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (index, chunk) in block.as_slice().as_chunks::<4>().0.iter().enumerate() {
            words[index] = u32::from_be_bytes(*chunk);
        }
        for index in 16..80 {
            words[index] = (words[index - 3]
                ^ words[index - 8]
                ^ words[index - 14]
                ^ words[index - 16])
                .rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) =
            (state[0], state[1], state[2], state[3], state[4]);
        for (index, word) in words.iter().enumerate() {
            let (mixing, constant) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(mixing)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let number = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((number >> 18) & 63) as usize] as char);
        out.push(TABLE[((number >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((number >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(number & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use serde_json::json;

    const CAPTURED_INFO: &str = r#"{
        "id": "dev00000000",
        "pid": 16573,
        "deviceUnitId": "818673862",
        "deviceModel": "pro_x_2_superstrike_wireless_mouse",
        "displayName": "PRO X2 SUPERSTRIKE",
        "extendedDisplayName": "PRO X2 SUPERSTRIKE Wireless Mouse",
        "deviceType": "MOUSE",
        "state": "ACTIVE",
        "connectionType": "WIRELESS",
        "displayConnectionType": "LIGHTSPEED",
        "deviceSignature": "MOUSE.pro_x_2_superstrike_wireless_mouse.0.818673862",
        "capabilities": {
            "hasBatteryStatus": true
        },
        "activeInterfaces": [
            {
                "type": "DEVIO",
                "pid": 16573,
                "path": "usb\\vid_046d&pid_c54d&mi_02\\7&bc9e7fe&0&0002:0",
                "deviceType": "MOUSE",
                "deviceName": "PRO X2 SUPERSTRIKE",
                "connectionType": "WIRELESS"
            }
        ]
    }"#;

    const CAPTURED_BATTERY: &str = r#"{
        "@type": "type.googleapis.com/logi.protocol.wireless.Battery",
        "deviceId": "dev00000000",
        "percentage": 66,
        "mileage": 60.8665352,
        "maxLifeSpan": 92.222023,
        "charging": false,
        "batteryStateOfChargeSupport": "STATE_OF_CHARGE_SUPPORTED",
        "criticalLevel": false,
        "chargingError": false,
        "fullyCharged": false,
        "isBatteryRemoved": false
    }"#;

    fn captured_device() -> GhubDevice {
        let info: Value = serde_json::from_str(CAPTURED_INFO).unwrap();
        let mut devices = parse_device_infos(&[info]);
        assert_eq!(devices.len(), 1);
        let battery: Value = serde_json::from_str(CAPTURED_BATTERY).unwrap();
        apply_battery_full(&mut devices[0], &battery);
        devices.remove(0)
    }

    fn spec(label: &str) -> DeviceSpec {
        DeviceSpec {
            label: label.to_string(),
            profile: "hidpp".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn sha1_and_base64_match_rfc_vectors() {
        let digest = sha1(b"abc");
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let accept = base64_encode(&sha1(format!("{key}{WS_GUID}").as_bytes()));
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn parses_captured_gpw5_fields() {
        let device = captured_device();
        assert_eq!(device.id, "dev00000000");
        assert!(device.has_battery);
        assert_eq!(device.unit, Some(0x30CB_F8C6));
        assert_eq!(device.display_name, "PRO X2 SUPERSTRIKE");
        assert_eq!(device.model, "pro_x_2_superstrike_wireless_mouse");
        assert_eq!(device.state, "ACTIVE");
        assert_eq!(device.percentage, Some(66));
        assert!(!device.charging);
        assert!(device.interface_ids.contains(&(0x046D, 0xC54D)));
        assert!(device.instance_tokens.contains(&"7&bc9e7fe&0&0002".to_string()));
        assert_eq!(reading_of(&device).unwrap().name, "PRO X2 SUPERSTRIKE");
    }

    #[test]
    fn matches_gpw5_by_display_name_and_catalog_mapping() {
        let hub = [captured_device()];
        let reading = reading_for_devices(&spec("罗技 Logitech GPW5 雪豹 鼠标"), None, &hub)
            .expect("catalog label should match");
        assert_eq!(reading.level, 66);

        let runtime = HidppDevice {
            addr: "path#1".to_string(),
            label: "PRO X2 SUPERSTRIKE".to_string(),
            kind: None,
            unit: None,
            wired: false,
            level: None,
            charging: false,
            blocked: Some(crate::hidpp::BlockedReason::OpenFailed { win32: 32 }),
            vid: "046D".to_string(),
            pid: "C54D".to_string(),
        };
        let reading = reading_for_devices(&spec("罗技设备 1"), Some(&runtime), &hub)
            .expect("runtime firmware name should match");
        assert_eq!(reading.level, 66);
        assert_eq!(reading.name, "PRO X2 SUPERSTRIKE");
    }

    #[test]
    fn matches_by_unit_id_before_ambiguous_names() {
        let mut first = captured_device();
        first.id = "dev00000001".to_string();
        first.percentage = Some(80);
        let mut second = captured_device();
        second.id = "dev00000002".to_string();
        second.unit = Some(0x1234_5678);
        second.percentage = Some(30);
        let hub = [first, second];

        let mut blocked = HidppDevice {
            addr: "path#1".to_string(),
            label: "罗技设备 1".to_string(),
            kind: None,
            unit: Some([0x12, 0x34, 0x56, 0x78]),
            wired: false,
            level: None,
            charging: false,
            blocked: Some(crate::hidpp::BlockedReason::OpenFailed { win32: 32 }),
            vid: "046D".to_string(),
            pid: "C54D".to_string(),
        };
        let reading = reading_for_devices(&spec(""), Some(&blocked), &hub).unwrap();
        assert_eq!(reading.level, 30, "unit ID resolves duplicate display names");

        blocked.unit = None;
        assert!(reading_for_devices(&spec("PRO X2 SUPERSTRIKE"), Some(&blocked), &hub).is_none());
    }

    #[test]
    fn matches_custom_label_by_usb_instance_or_receiver_pid() {
        let hub = [captured_device()];
        let mut custom = spec("我的鼠标");
        custom.instance =
            r"\\?\hid#vid_046d&pid_c54d&mi_02&col02#7&bc9e7fe&0&0002#{4d1e55b2-f16f-11cf-88cb-001111000030}#1".to_string();
        assert_eq!(
            reading_for_devices(&custom, None, &hub).unwrap().level,
            66,
            "USB instance token"
        );

        let mut by_pid = spec("自定义名称");
        by_pid.vid = "046D".to_string();
        by_pid.pid = "C54D".to_string();
        assert_eq!(
            reading_for_devices(&by_pid, None, &hub).unwrap().level,
            66,
            "unique receiver PID"
        );
    }

    #[test]
    fn inactive_or_removed_battery_is_not_used() {
        let mut hub = vec![captured_device()];
        let mut payload: Value = serde_json::from_str(CAPTURED_BATTERY).unwrap();
        payload["deviceId"] = json!("dev99999999");
        payload["percentage"] = json!(55);
        payload["charging"] = json!(true);
        assert_eq!(
            handle_event(
                &mut hub,
                &json!({"path": "/battery/state/changed", "payload": payload})
            ),
            EventAction::Refresh,
            "unknown device triggers refresh"
        );

        let mut device = captured_device();
        apply_battery_event(&mut device, &payload);
        assert_eq!(device.percentage, Some(55));
        assert!(device.charging);

        let removed = json!({"deviceId": "dev00000000", "isBatteryRemoved": true});
        apply_battery_event(&mut device, &removed);
        assert_eq!(device.percentage, None);
        assert!(reading_of(&device).is_none());

        let mut inactive = captured_device();
        inactive.state = "NOT_CONNECTED".to_string();
        assert!(reading_of(&inactive).is_none());

        let mut unsupported = captured_device();
        unsupported.percentage = Some(200);
        assert!(reading_of(&unsupported).is_none());
    }

    #[test]
    fn event_updates_known_device_and_unknown_requests_refresh() {
        let mut devices = vec![captured_device()];
        let event = json!({
            "msgId": "",
            "verb": "BROADCAST",
            "path": "/battery/state/changed",
            "payload": {
                "deviceId": "dev00000000",
                "percentage": 64,
                "charging": true,
                "fullyCharged": false
            }
        });
        assert_eq!(handle_event(&mut devices, &event), EventAction::Changed);
        assert_eq!(devices[0].percentage, Some(64));
        assert!(devices[0].charging);
        assert_eq!(reading_of(&devices[0]).unwrap().charging, true);

        let unknown = json!({
            "verb": "BROADCAST",
            "path": "/battery/state/changed",
            "payload": {"deviceId": "dev99999999", "percentage": 50}
        });
        assert_eq!(handle_event(&mut devices, &unknown), EventAction::Refresh);

        let state_changed = json!({
            "verb": "BROADCAST",
            "path": "/devices/state/changed",
            "payload": {}
        });
        assert_eq!(
            handle_event(&mut devices, &state_changed),
            EventAction::Refresh
        );
    }

    fn read_c_http_request(stream: &mut TcpStream) -> String {
        let mut raw = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            raw.push(byte[0]);
            if raw.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn read_client_message(stream: &mut TcpStream) -> Option<String> {
        let mut header = [0u8; 2];
        stream.read_exact(&mut header).ok()?;
        assert_eq!(header[0] & 0x80, 0x80, "client frames must be FIN");
        assert_eq!(header[1] & 0x80, 0x80, "client frames must be masked");
        let opcode = header[0] & 0x0f;
        let mut length = usize::from(header[1] & 0x7f);
        if length == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).ok()?;
            length = usize::from(u16::from_be_bytes(ext));
        } else if length == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).ok()?;
            length = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).ok()?;
        let mut payload = vec![0u8; length];
        stream.read_exact(&mut payload).ok()?;
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index & 3];
        }
        match opcode {
            0x1 => Some(String::from_utf8(payload).ok()?),
            0x8 => None,
            0xA => Some(String::new()),
            _ => Some(String::new()),
        }
    }

    fn write_server_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8], fin: bool) {
        let mut frame = Vec::new();
        frame.push(if fin { 0x80 | opcode } else { opcode });
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else if payload.len() <= usize::from(u16::MAX) {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        stream.write_all(&frame).unwrap();
    }

    fn write_server_json(stream: &mut TcpStream, value: &Value) {
        let text = serde_json::to_string(value).unwrap();
        write_server_frame(stream, 0x1, text.as_bytes(), true);
    }

    fn mock_ghub_server(listener: TcpListener, stop: Arc<AtomicBool>) {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let request = read_c_http_request(&mut stream);
        let key = request
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
                    .map(|(_, value)| value.trim().to_owned())
            })
            .expect("client key");
        assert!(request.starts_with("GET / HTTP/1.1"));
        assert!(request.to_ascii_lowercase().contains("sec-websocket-protocol: json"));
        let accept = base64_encode(&sha1(format!("{key}{WS_GUID}").as_bytes()));
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: json\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).unwrap();
        // G HUB greets with an OPTIONS message before request responses.
        write_server_json(
            &mut stream,
            &json!({"msgId": "", "verb": "OPTIONS", "path": "/", "origin": "backend"}),
        );
        let info: Value = serde_json::from_str(CAPTURED_INFO).unwrap();
        let battery: Value = serde_json::from_str(CAPTURED_BATTERY).unwrap();
        while !stop.load(Ordering::Relaxed) {
            let Some(text) = read_client_message(&mut stream) else {
                break;
            };
            if text.is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(&text).unwrap();
            let path = message.get("path").and_then(Value::as_str).unwrap_or("");
            let verb = message.get("verb").and_then(Value::as_str).unwrap_or("");
            let msg_id = message.get("msgId").and_then(Value::as_str).unwrap_or("");
            if verb == "GET" && path == "/devices/list" {
                write_server_json(
                    &mut stream,
                    &json!({
                        "msgId": msg_id,
                        "verb": "GET",
                        "path": "/devices/list",
                        "origin": "backend",
                        "result": {"code": "SUCCESS", "what": ""},
                        "payload": {
                            "@type": "type.googleapis.com/logi.protocol.devices.Device.Info.List",
                            "deviceInfos": [info.clone()]
                        }
                    }),
                );
            } else if verb == "GET" && path == "/battery/dev00000000/state" {
                write_server_json(
                    &mut stream,
                    &json!({
                        "msgId": msg_id,
                        "verb": "GET",
                        "path": "/battery/dev00000000/state",
                        "origin": "backend",
                        "result": {"code": "SUCCESS", "what": ""},
                        "payload": battery.clone()
                    }),
                );
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn websocket_handshake_requires_accept_header() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = read_c_http_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            );
        });
        let error = match WsClient::connect("127.0.0.1", port) {
            Ok(_) => panic!("缺少 Sec-WebSocket-Accept 必须失败"),
            Err(error) => error,
        };
        server.join().unwrap();
        assert!(error.contains("缺少 Sec-WebSocket-Accept"), "{error}");
    }

    #[test]
    fn single_device_timeout_keeps_others_and_queues_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
            let request = read_c_http_request(&mut stream);
            let key = request
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
                        .map(|(_, value)| value.trim().to_owned())
                })
                .unwrap();
            let accept = base64_encode(&sha1(format!("{key}{WS_GUID}").as_bytes()));
            write!(
                stream,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: json\r\n\r\n"
            )
            .unwrap();
            // 两次 SUBSCRIBE 直接读取丢弃。
            let _ = read_client_message(&mut stream);
            let _ = read_client_message(&mut stream);
            let mut device_two: Value = serde_json::from_str(CAPTURED_INFO).unwrap();
            device_two["id"] = json!("dev11111111");
            let replied = loop {
                let Some(text) = read_client_message(&mut stream) else {
                    break false;
                };
                let Ok(message) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let path = message.get("path").and_then(Value::as_str).unwrap_or("");
                let msg_id = message.get("msgId").and_then(Value::as_str).unwrap_or("");
                if path == "/devices/list" {
                    let info: Value = serde_json::from_str(CAPTURED_INFO).unwrap();
                    write_server_json(
                        &mut stream,
                        &json!({
                            "msgId": msg_id,
                            "verb": "GET",
                            "path": "/devices/list",
                            "result": {"code": "SUCCESS", "what": ""},
                            "payload": {"deviceInfos": [info, device_two.clone()]}
                        }),
                    );
                } else if path == "/battery/dev00000000/state" {
                    // 等待该设备响应时先插入一条广播事件；并故意不回复让单设备超时。
                    write_server_json(
                        &mut stream,
                        &json!({
                            "verb": "BROADCAST",
                            "path": "/battery/state/changed",
                            "payload": {
                                "deviceId": "dev11111111",
                                "percentage": 44,
                                "charging": false
                            }
                        }),
                    );
                } else if path == "/battery/dev11111111/state" {
                    write_server_json(
                        &mut stream,
                        &json!({
                            "msgId": msg_id,
                            "verb": "GET",
                            "path": "/battery/dev11111111/state",
                            "result": {"code": "SUCCESS", "what": ""},
                            "payload": {
                                "deviceId": "dev11111111",
                                "percentage": 77,
                                "charging": false,
                                "batteryStateOfChargeSupport": "STATE_OF_CHARGE_SUPPORTED"
                            }
                        }),
                    );
                    break true;
                }
            };
            assert!(replied, "server should reply to second device");
        });

        let mut ws = WsClient::connect("127.0.0.1", port).expect("handshake");
        ws.subscribe("/devices/state/changed").unwrap();
        ws.subscribe("/battery/state/changed").unwrap();
        let devices = fetch_snapshot_with_timeout(&mut ws, Duration::from_millis(80))
            .expect("snapshot keeps going after one timeout");
        assert_eq!(devices.len(), 2);
        let first = devices
            .iter()
            .find(|device| device.id == "dev00000000")
            .unwrap();
        assert_eq!(first.percentage, None);
        let second = devices
            .iter()
            .find(|device| device.id == "dev11111111")
            .unwrap();
        assert_eq!(second.percentage, Some(77));

        let queued = ws
            .next_message(Duration::from_millis(50))
            .unwrap()
            .expect("broadcast during request must be queued");
        assert_eq!(queued["path"], json!("/battery/state/changed"));
        assert_eq!(queued["payload"]["deviceId"], json!("dev11111111"));
        drop(ws);
        server.join().unwrap();
    }

    #[test]
    fn websocket_mock_fetches_device_and_battery() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server = std::thread::spawn(move || mock_ghub_server(listener, server_stop));

        let mut ws = WsClient::connect("127.0.0.1", port).expect("handshake");
        ws.subscribe("/devices/state/changed").unwrap();
        ws.subscribe("/battery/state/changed").unwrap();
        let devices = fetch_snapshot(&mut ws).expect("snapshot");
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();

        assert_eq!(devices.len(), 1);
        let device = &devices[0];
        assert_eq!(device.id, "dev00000000");
        assert_eq!(device.display_name, "PRO X2 SUPERSTRIKE");
        assert_eq!(device.unit, Some(0x30CB_F8C6));
        assert_eq!(device.percentage, Some(66));
        assert!(!device.charging);
        assert_eq!(device.state, "ACTIVE");
    }
}
