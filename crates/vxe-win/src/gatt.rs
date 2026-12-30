//! GATT Battery Service（`0x180F` / `0x2A19`）直读通道。
//!
//! Windows 只在设备主动上报时才会把电量复制到 PnP 属性；很多 BLE 鼠标/手柄有标准
//! 电池服务但从不上报，只有直读 GATT 才拿得到。
//!
//! GATT 连接建立慢（秒级），不适合放进「每次刷新现读」的路径，所以做成后台常驻
//! 组件：自己按 15 秒轮询、缓存结果，刷新只读缓存。
//!
//! 只读：只发 `ReadValue`，**不订阅 Notify**（订阅会让设备持续推包，更耗电）。
//!
//! 阻塞等待用轮询 `IAsyncOperation::Status()` 实现——`windows-future` 0.3.2 没有
//! 公开阻塞 `get()`，提供 `set_completed` 的 `Async` trait 也没 `pub use`，
//! 但 `Status()` / `GetResults()` 是 `IAsyncOperation` 上的公开方法，够用了。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Devices::Bluetooth::BluetoothCacheMode;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCommunicationStatus, GattDeviceService,
};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Storage::Streams::DataReader;
use windows::core::{GUID, HSTRING};
use windows_future::{AsyncStatus, IAsyncOperation};

pub const PROFILE_ID: &str = "gatt";
pub const LINK: &str = "蓝牙";
pub const LABEL: &str = "GATT 电池服务电量";

/// Battery Service `0x180F`。
const BATTERY_SERVICE: GUID = GUID::from_u128(0x0000180F_0000_1000_8000_00805F9B34FB);
/// Battery Level Characteristic `0x2A19`。
const BATTERY_LEVEL: GUID = GUID::from_u128(0x00002A19_0000_1000_8000_00805F9B34FB);
/// Battery Level Status Characteristic `0x2BED`（含充电状态位）。
const BATTERY_LEVEL_STATUS: GUID = GUID::from_u128(0x00002BED_0000_1000_8000_00805F9B34FB);
/// 后台轮询间隔；电量变化慢，15 秒足够，比 3 秒省电得多。
const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// 缓存超过这个时间没更新就丢弃（设备走开或断开）。
const STALE_AFTER: Duration = Duration::from_secs(120);
/// 单次 WinRT 操作最多等 5 秒（GATT 读单次超时按惯例 5s）。
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
/// 轮询间隔；太短会白烧 CPU，太长会拖慢读取。
const POLL_TICK: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GattDevice {
    /// 蓝牙 MAC（12 位十六进制），作为稳定身份键。
    pub addr: String,
    pub label: String,
    pub level: u8,
    pub charging: bool,
}

struct Entry {
    level: u8,
    charging: bool,
    label: String,
    at: Instant,
}

static CACHE: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, Entry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_cache() -> std::sync::MutexGuard<'static, HashMap<String, Entry>> {
    cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 蓝牙地址 → 12 位十六进制 MAC。短地址必须补零，否则去重键会撞。
fn mac_of(address: u64) -> String {
    format!("{address:012X}")
}

/// 阻塞等一个 WinRT 异步操作完成；超时、取消或出错都返回 `None`。
fn block_on<T: windows::core::RuntimeType + 'static>(op: &IAsyncOperation<T>) -> Option<T> {
    block_on_timeout(op, OPERATION_TIMEOUT)
}

fn block_on_timeout<T: windows::core::RuntimeType + 'static>(
    op: &IAsyncOperation<T>,
    timeout: Duration,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        match op.Status().ok()? {
            AsyncStatus::Completed => return op.GetResults().ok(),
            AsyncStatus::Started => {
                if Instant::now() >= deadline {
                    // 超时后主动取消，避免操作挂在后台占着连接。
                    let _ = op.Cancel();
                    return None;
                }
                std::thread::sleep(POLL_TICK);
            }
            // Canceled / Error
            _ => return None,
        }
    }
}

/// `IBuffer` → 字节。
fn buffer_bytes(buffer: &windows::Storage::Streams::IBuffer) -> Option<Vec<u8>> {
    let reader = DataReader::FromBuffer(buffer).ok()?;
    let len = reader.UnconsumedBufferLength().ok()? as usize;
    let mut bytes = vec![0u8; len];
    reader.ReadBytes(&mut bytes).ok()?;
    Some(bytes)
}

/// 解析 Battery Level Status（0x2BED）：返回 (电量, 充电中)。
///
/// 布局：Flags(1, bit1=含电量) + Power State(2 小端；bits5..6=充电状态，1=充电中)
/// + Identifier(可选 2) + Battery Level(可选 1)。
fn parse_level_status(bytes: &[u8]) -> (Option<u8>, bool) {
    let Some(&flags) = bytes.first() else {
        return (None, false);
    };
    if bytes.len() < 3 {
        return (None, false);
    }
    let power = u16::from_le_bytes([bytes[1], bytes[2]]);
    let charging = ((power >> 5) & 0x03) == 1;
    let level = if flags & 0x02 != 0 {
        let offset = 3 + if flags & 0x01 != 0 { 2 } else { 0 };
        bytes
            .get(offset)
            .copied()
            .filter(|level| *level <= 100)
    } else {
        None
    };
    (level, charging)
}

/// GameSir 私有信息服务 `0x8650` 与基础信息特征 `0x865F`（手柄蓝牙模式）。
const GAMESIR_SERVICE: GUID = GUID::from_u128(0x00008650_0000_1000_8000_00805F9B34FB);
const GAMESIR_INFO: GUID = GUID::from_u128(0x0000865F_0000_1000_8000_00805F9B34FB);

/// 解析 GameSir 基础信息通知：19 字节（部分固件前置 `0xC9` 共 20 字节），
/// `byte[18]` 是电量百分比，`0xFF` 表示正在充电。
fn parse_gamesir_base_info(bytes: &[u8]) -> Option<(u8, bool)> {
    let packet = if bytes.len() == 20 && bytes[0] == 0xC9 {
        &bytes[1..]
    } else {
        bytes
    };
    if packet.len() != 19 {
        return None;
    }
    match packet[18] {
        0xFF => Some((100, true)),
        0..=100 => Some((packet[18], false)),
        _ => None,
    }
}

/// 通过 GameSir 私有特征查询电量/充电位（`01 01` → 通知基础信息包）。
///
/// 标准 Battery Service（0x2A19）只有一个百分比，没有充电标志；手柄蓝牙模式
/// 下只能靠这个私有通道拿到充电状态。设备未连接/不支持时安静返回 `None`。
fn read_gamesir_vendor(service: &GattDeviceService) -> Option<(u8, bool)> {
    use std::sync::{Arc, Mutex};

    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue as Cccd,
        GattValueChangedEventArgs,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::Storage::Streams::DataWriter;
    use windows::core::Ref;

    let info = service
        .GetAllCharacteristics()
        .ok()?
        .into_iter()
        .find(|c| c.Uuid().ok() == Some(GAMESIR_INFO))?;
    let slot: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&slot);
    let handler = TypedEventHandler::new(
        move |_sender: Ref<'_, GattCharacteristic>, args: Ref<'_, GattValueChangedEventArgs>| {
            if let Ok(args) = args.ok()
                && let Ok(buffer) = args.CharacteristicValue()
                && let Some(bytes) = buffer_bytes(&buffer)
                && let Ok(mut guard) = sink.lock()
            {
                *guard = Some(bytes);
            }
            Ok(())
        },
    );
    let token = info.ValueChanged(&handler).ok()?;
    let mut result = None;
    if let Ok(op) = info.WriteClientCharacteristicConfigurationDescriptorAsync(Cccd::Notify)
        && block_on(&op) == Some(GattCommunicationStatus::Success)
        && let Ok(writer) = DataWriter::new()
    {
        let _ = writer.WriteBytes(&[0x01, 0x01]);
        if let Ok(buffer) = writer.DetachBuffer()
            && let Ok(op) = info.WriteValueWithResultAsync(&buffer)
            && let Some(write) = block_on(&op)
            && write.Status().ok() == Some(GattCommunicationStatus::Success)
        {
            let deadline = Instant::now() + Duration::from_millis(800);
            loop {
                let seen = slot.lock().ok().and_then(|guard| guard.clone());
                if let Some(bytes) = seen {
                    if let Some(parsed) = parse_gamesir_base_info(&bytes) {
                        result = Some(parsed);
                        break;
                    }
                    if let Ok(mut guard) = slot.lock() {
                        *guard = None;
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    if let Ok(op) = info.WriteClientCharacteristicConfigurationDescriptorAsync(Cccd::None) {
        let _ = block_on(&op);
    }
    let _ = info.RemoveValueChanged(token);
    result
}

/// 读一只已打开的 BLE 设备电池电量/充电状态；没有电池服务或读失败返回 `None`。
fn read_ledevice(
    device: &windows::Devices::Bluetooth::BluetoothLEDevice,
) -> Option<(u64, u8, bool, String)> {
    use windows::Devices::Bluetooth::BluetoothConnectionStatus;

    let address = device.BluetoothAddress().ok()?;
    // Windows 的 GATT 缓存即使设备已断开也会继续返回旧电量：必须先确认设备真的连着。
    // （实测连接中为 Connected(1)，关机/断开后为 Disconnected(0)。）
    if device.ConnectionStatus().ok() != Some(BluetoothConnectionStatus::Connected) {
        return None;
    }
    let label = device
        .Name()
        .ok()
        .map(|name| name.to_string())
        .unwrap_or_default();

    // Cached 先读：Windows 的 GATT 缓存由设备通知保持更新，读取即时返回；
    // 部分设备（如 Xbox 模式手柄）Uncached 每次会卡到 5s 超时，只在缓存读不到时
    // 再退到 Uncached 直读。
    for cache in [BluetoothCacheMode::Cached, BluetoothCacheMode::Uncached] {
        // 不用 GetGattServicesForUuidAsync：部分 Xbox 模式手柄/耳机在它上面返回空，
        // 列全部服务后再按 UUID 过滤。
        let Ok(services_op) = device.GetGattServicesWithCacheModeAsync(cache) else {
            continue;
        };
        let Some(services) = block_on(&services_op) else {
            continue;
        };
        let Ok(service_list) = services.Services() else {
            continue;
        };
        let mut level: Option<u8> = None;
        let mut charging = false;
        let mut vendor_service: Option<GattDeviceService> = None;
        for service in service_list.into_iter() {
            let Ok(uuid) = service.Uuid() else {
                continue;
            };
            if uuid == GAMESIR_SERVICE {
                vendor_service = Some(service);
                continue;
            }
            if uuid != BATTERY_SERVICE {
                continue;
            }
            let Ok(characteristics) = service.GetAllCharacteristics() else {
                continue;
            };
            for characteristic in characteristics.into_iter() {
                let Ok(uuid) = characteristic.Uuid() else {
                    continue;
                };
                if uuid != BATTERY_LEVEL && uuid != BATTERY_LEVEL_STATUS {
                    continue;
                }
                let Ok(read_op) = characteristic.ReadValueWithCacheModeAsync(cache) else {
                    continue;
                };
                let Some(result) = block_on(&read_op) else {
                    continue;
                };
                if result.Status().ok() != Some(GattCommunicationStatus::Success) {
                    continue;
                }
                let Some(bytes) = result.Value().ok().and_then(|value| buffer_bytes(&value))
                else {
                    continue;
                };
                if uuid == BATTERY_LEVEL {
                    if let Some(value) = bytes.first().copied().filter(|value| *value <= 100) {
                        level = Some(value);
                    }
                } else {
                    let (status_level, status_charging) = parse_level_status(&bytes);
                    if status_level.is_some() {
                        level = level.or(status_level);
                    }
                    charging |= status_charging;
                }
            }
        }
        if let Some(service) = vendor_service.as_ref()
            && let Some((vendor_level, vendor_charging)) = read_gamesir_vendor(service)
        {
            if vendor_charging {
                charging = true;
                level = Some(vendor_level);
            } else if level.is_none() {
                level = Some(vendor_level);
            }
        }
        if let Some(level) = level {
            return Some((address, level, charging, label));
        }
    }
    None
}

/// 按 Windows 设备实例 ID 读一只 BLE 设备的电池电量/充电状态。
fn read_device(device_id: &HSTRING) -> Option<(u64, u8, bool, String)> {
    use windows::Devices::Bluetooth::BluetoothLEDevice;

    let from_id = BluetoothLEDevice::FromIdAsync(device_id).ok()?;
    let device = block_on(&from_id)?;
    read_ledevice(&device)
}

fn read_address(address: u64) -> Option<(u64, u8, bool, String)> {
    use windows::Devices::Bluetooth::BluetoothLEDevice;

    let from_addr = BluetoothLEDevice::FromBluetoothAddressAsync(address).ok()?;
    let device = block_on_timeout(&from_addr, Duration::from_secs(3))?;
    read_ledevice(&device)
}

/// One endpoint may be reachable through several Windows enumeration surfaces.
#[derive(Default)]
struct CandidateIds {
    addresses: Vec<u64>,
    address_keys: HashSet<u64>,
    ids: Vec<HSTRING>,
    id_keys: HashSet<String>,
}

#[allow(dead_code)]
impl CandidateIds {
    fn push_address(&mut self, address: u64) -> bool {
        if self.address_keys.insert(address) {
            self.addresses.push(address);
            true
        } else {
            false
        }
    }

    fn push_id(&mut self, id: impl Into<HSTRING>) -> bool {
        let id = id.into();
        if self.id_keys.insert(id.to_string().to_lowercase()) {
            self.ids.push(id);
            true
        } else {
            false
        }
    }
}

const ENUM_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_GATT_CANDIDATES: usize = 24;

/// Merge device IDs from the PnP/known-device and BLE endpoint/interface surfaces.
fn candidate_ids() -> CandidateIds {
    use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothLEDevice};

    let mut found = CandidateIds::default();
    for (addr, _) in crate::bt::present_addrs() {
        if found.addresses.len() >= MAX_GATT_CANDIDATES {
            break;
        }
        if let Ok(address) = u64::from_str_radix(&addr, 16) {
            found.push_address(address);
        }
    }
    let mut selectors: Vec<(HSTRING, bool)> = [
        BluetoothLEDevice::GetDeviceSelector().ok(),
        BluetoothLEDevice::GetDeviceSelectorFromPairingState(true).ok(),
        BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(
            BluetoothConnectionStatus::Connected,
        )
        .ok(),
    ]
    .into_iter()
    .flatten()
    .map(|selector| (selector, false))
    .collect();
    // Interface GUIDs select the BLE device interface class directly; DeviceClass has no
    // DeviceInterface variant in WinRT.
    selectors.push((
        HSTRING::from(
            "System.Devices.InterfaceClassGuid:=\"{781aee18-7733-4ce4-add0-91f41c67b592}\" AND System.Devices.InterfaceEnabled:=System.StructuredQueryType.Boolean#True",
        ),
        true,
    ));
    let per_selector = std::thread::scope(|scope| {
        let handles: Vec<_> = selectors
            .into_iter()
            .map(|(selector, interface_only)| {
                scope.spawn(move || -> Vec<HSTRING> {
                    let mut ids = Vec::new();
                    let Ok(operation) = DeviceInformation::FindAllAsyncAqsFilter(&selector) else {
                        return ids;
                    };
                    let Some(infos) = block_on_timeout(&operation, ENUM_TIMEOUT) else {
                        return ids;
                    };
                    for info in infos.into_iter() {
                        let Ok(id) = info.Id() else { continue };
                        if interface_only {
                            let text = id.to_string();
                            if !text.contains("BTHLEDevice") && !text.contains("{0000180f-") {
                                continue;
                            }
                        }
                        ids.push(id);
                    }
                    ids
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_default())
            .collect::<Vec<_>>()
    });
    for ids in per_selector {
        for id in ids {
            if found.ids.len() >= MAX_GATT_CANDIDATES {
                break;
            }
            found.push_id(id);
        }
    }
    found
}

/// Read each discovered device once per polling round, keyed by its Bluetooth MAC.
///
/// 每个地址单独一个线程读取并立刻写缓存：慢设备（手机/未连接设备）的 GATT 超时
/// 不会拖住手柄/耳机读数的可用时间。
fn scan_once() {
    let mut candidates = candidate_ids();
    let addresses: Vec<u64> = candidates.addresses.drain(..).take(MAX_GATT_CANDIDATES).collect();
    let ids: Vec<HSTRING> = candidates.ids.drain(..).take(MAX_GATT_CANDIDATES).collect();
    let results = std::thread::scope(|scope| {
        let mut tasks = Vec::new();
        for address in addresses {
            tasks.push(scope.spawn(move || read_address(address)));
        }
        for id in ids {
            tasks.push(scope.spawn(move || read_device(&id)));
        }
        tasks
            .into_iter()
            .filter_map(|task| task.join().ok().flatten())
            .collect::<Vec<_>>()
    });
    let now = Instant::now();
    let mut seen = HashSet::new();
    for (address, level, charging, label) in results {
        if seen.insert(address) {
            lock_cache().insert(
                mac_of(address),
                Entry { level, charging, label, at: now },
            );
        }
    }
}

static POLLER: crate::poller::Poller = crate::poller::Poller::new();

/// 起后台轮询线程；重复调用是幂等的。
pub fn start() {
    POLLER.start("gatt-poll", POLL_INTERVAL, scan_once);
}

/// 停止后台轮询线程（配置不再需要 GATT 时调用）；之后可被 [`start`] 重新拉起。
pub fn stop() {
    POLLER.stop();
}

/// 延长轮询保留期：期间 `stop()` 不会立刻杀线程，到期后自动退出。
pub fn retain(duration: std::time::Duration) {
    POLLER.retain(duration);
}

/// 缓存里未过期的 GATT 电量读数。
pub fn read_all() -> Vec<GattDevice> {
    let mut guard = lock_cache();
    let now = Instant::now();
    guard.retain(|_, entry| now.duration_since(entry.at) < STALE_AFTER);
    guard
        .iter()
        .map(|(addr, entry)| GattDevice {
            addr: addr.clone(),
            label: entry.label.clone(),
            level: entry.level,
            charging: entry.charging,
        })
        .collect()
}

/// 诊断用：只读取后台 GATT 轮询缓存中的目标 MAC 结果（系统通道不伪造帧）。
pub fn diagnose_target(addr: &str) -> crate::diag::TargetProbe {
    use crate::diag::TargetProbe;
    let want: String = addr
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_uppercase();
    if want.is_empty() {
        return TargetProbe::offline("配置缺少蓝牙地址（bt_addr）");
    }
    if let Some(device) = read_all()
        .into_iter()
        .find(|device| device.addr.eq_ignore_ascii_case(&want))
    {
        return TargetProbe::present(
            Ok(Some((device.level, false))),
            format!(
                "GATT 后台轮询缓存（15 s）命中：电量 {}%（{}）；直读 ReadValue，无原始收发帧记录",
                device.level, device.label
            ),
        );
    }
    TargetProbe::offline(
        "GATT 后台轮询缓存未命中该 MAC（缓存 120 s 过期；可能设备离线/未连接/蓝牙栈尚未刷新）",
    )
}

#[cfg(test)]
mod tests {
    use super::{
        BATTERY_LEVEL, BATTERY_LEVEL_STATUS, BATTERY_SERVICE, CandidateIds, POLL_INTERVAL,
        PROFILE_ID, STALE_AFTER, mac_of, parse_gamesir_base_info, parse_level_status,
    };
    use std::time::Duration;

    #[test]
    fn discovery_deduplicates_addresses_and_endpoint_ids_independently() {
        let mut found = CandidateIds::default();
        assert!(found.push_address(0xAABBCCDDEEFF));
        assert!(!found.push_address(0xAABBCCDDEEFF));
        assert!(found.push_id("BLE\\DEV_AABBCCDDEEFF"));
        assert!(!found.push_id("ble\\dev_aabbccddeeff"));
        assert!(found.push_id("BLE\\DEV_112233445566"));
        assert_eq!(found.addresses, vec![0xAABBCCDDEEFF]);
        assert_eq!(found.ids.len(), 2);
    }

    #[test]
    fn profile_id_matches_the_core_constant_contract() {
        assert_eq!(PROFILE_ID, "gatt");
    }

    #[test]
    fn battery_uuids_match_the_bluetooth_sig_base() {
        // 16 位 UUID 嵌在 Bluetooth Base UUID（0000xxxx-0000-1000-8000-00805F9B34FB）里。
        assert_eq!(
            BATTERY_SERVICE.to_u128(),
            0x0000180F_0000_1000_8000_00805F9B34FB
        );
        assert_eq!(
            BATTERY_LEVEL.to_u128(),
            0x00002A19_0000_1000_8000_00805F9B34FB
        );
        assert_eq!(
            BATTERY_LEVEL_STATUS.to_u128(),
            0x00002BED_0000_1000_8000_00805F9B34FB
        );
    }

    #[test]
    fn mac_is_twelve_hex_digits() {
        assert_eq!(mac_of(0xAABBCCDDEEFF), "AABBCCDDEEFF");
        // 小地址也要补满 12 位，否则去重键会撞。
        assert_eq!(mac_of(0x1), "000000000001");
    }

    #[test]
    fn gamesir_base_info_decodes_battery_and_charging() {
        let mut packet = [0u8; 19];
        packet[18] = 92;
        assert_eq!(parse_gamesir_base_info(&packet), Some((92, false)));
        packet[18] = 0xFF;
        assert_eq!(parse_gamesir_base_info(&packet), Some((100, true)));
        let mut prefixed = [0u8; 20];
        prefixed[0] = 0xC9;
        prefixed[19] = 0xFF;
        assert_eq!(parse_gamesir_base_info(&prefixed), Some((100, true)));
        assert_eq!(parse_gamesir_base_info(&packet[..18]), None);
        let mut bad = [0u8; 19];
        bad[18] = 0xFE;
        assert_eq!(parse_gamesir_base_info(&bad), None);
    }

    #[test]
    fn battery_level_status_parses_charge_state_and_level() {
        // Flags=0x02 (level present), PowerState=0x0021 (charge state bits5..6 = 1 charging).
        assert_eq!(parse_level_status(&[0x02, 0x21, 0x00, 0x5C]), (Some(92), true));
        // Discharging active: power state 0x0041 -> bits 5..6 = 2.
        assert_eq!(parse_level_status(&[0x02, 0x41, 0x00, 0x50]), (Some(80), false));
        // Identifier present (flags 0x03) shifts level to offset 5.
        assert_eq!(parse_level_status(&[0x03, 0x21, 0x00, 0x00, 0x00, 0x64]), (Some(100), true));
        assert_eq!(parse_level_status(&[]), (None, false));
    }

    #[test]
    fn poll_interval_stays_well_above_the_three_second_floor() {
        // 3 秒是协议允许的下限，但每次读都会唤醒设备；15 秒是省电与时效的折中。
        assert!(POLL_INTERVAL >= Duration::from_secs(15));
        assert!(STALE_AFTER > POLL_INTERVAL);
    }
}
