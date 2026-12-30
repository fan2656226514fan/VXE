//! 硬件同一性判定与卡面识别码。

/// 一台设备（已有配置项或新发现项）的硬件标识字段。
///
/// 合并了 TS 的 `DeviceConfig` / `DiscoveredDevice` 里参与判定与展示的字段：
/// 蓝牙地址、设备实例、型号、VID/PID（含有线 PID）、以及兜底的 id/key。
#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HardwareRefs {
    pub id: String,
    pub key: String,
    pub vid: String,
    pub pid: String,
    pub wired_pid: String,
    pub bt_addr: String,
    pub instance: String,
    pub model: String,
}

/// TS `norm`：`(value ?? '').trim().toLowerCase()`。
#[cfg(test)]
fn norm(value: &str) -> String {
    value.trim().to_lowercase()
}

/// 是否同一台硬件：HID 看 vid + pid/wired_pid，蓝牙看地址。
///
/// 优先级与 TS 一致：蓝牙地址 → (实例, 型号) → 型号 → VID/PID → id/key 兜底。
/// 有硬件标识时不用 id 兜底，避免不同设备恰好同 id 被误判。
#[cfg(test)]
pub fn is_same_device(existing: &HardwareRefs, candidate: &HardwareRefs) -> bool {
    let addr = norm(&candidate.bt_addr);
    if !addr.is_empty() {
        return norm(&existing.bt_addr) == addr;
    }

    let instance = norm(&candidate.instance);
    let model = norm(&candidate.model);
    let existing_instance = norm(&existing.instance);
    let existing_model = norm(&existing.model);
    if !instance.is_empty() && !existing_instance.is_empty() {
        if instance != existing_instance {
            return false;
        }
        if !model.is_empty() && !existing_model.is_empty() && model != existing_model {
            return false;
        }
        return true;
    }
    if !model.is_empty() && !existing_model.is_empty() && model != existing_model {
        return false;
    }

    let vid = norm(&candidate.vid);
    let pids: Vec<String> = [norm(&candidate.pid), norm(&candidate.wired_pid)]
        .into_iter()
        .filter(|pid| !pid.is_empty())
        .collect();
    if !vid.is_empty() && !pids.is_empty() {
        if norm(&existing.vid) != vid {
            return false;
        }
        let existing_pids: Vec<String> = [norm(&existing.pid), norm(&existing.wired_pid)]
            .into_iter()
            .filter(|pid| !pid.is_empty())
            .collect();
        return pids.iter().any(|pid| existing_pids.contains(pid));
    }

    let id = norm(&candidate.id);
    !id.is_empty() && (norm(&existing.id) == id || norm(&existing.key) == id)
}

/// `Number(value)` 的简化版：空串 / 空白 → 0，无法解析 → `NaN`。
fn js_number(value: &str) -> f64 {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// `String(Number)` 的简化版：整数值不带 `.0`，`NaN` 输出 `NaN`。
fn js_number_string(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value == 0.0 {
        "0".to_owned()
    } else if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// 卡面副标题的「代码」：蓝牙显地址、XInput 显槽位、其余 `VID:PID`。
pub fn device_ident(vid: &str, pid: &str, bt_addr: &str) -> String {
    let addr = bt_addr.trim();
    if !addr.is_empty() {
        return addr.to_uppercase();
    }
    let vid = vid.trim();
    let pid = pid.trim();
    if vid.to_uppercase() == "XINPUT" {
        return format!("XInput {} 号位", js_number_string(js_number(pid) + 1.0));
    }
    format!("{vid}:{pid}")
}

/// 卡面「设备标识」：有 VID/PID 时沿用 [`device_ident`]；HID++ / USB 串口 / HID 电池等
/// 通用通道配置缺 VID/PID 时从 id（接口路径）兜底解析，不外露 Windows 原始设备路径；
/// WGI 手柄显示槽位，GATT / BLE 广播 / RFCOMM / 经典蓝牙显示 12 位蓝牙地址。
pub fn card_ident_text(profile: &str, vid: &str, pid: &str, id: &str) -> String {
    let profile = profile.trim().to_ascii_lowercase();
    let vid = vid.trim();
    let pid = pid.trim();
    let id = id.trim();
    if profile == "wgi" {
        let slot = if pid.is_empty() {
            id.strip_prefix("wgi:").unwrap_or("")
        } else {
            pid
        };
        let number = js_number(slot);
        if number.is_finite() {
            return format!("手柄 {} 号位", js_number_string(number + 1.0));
        }
        return "—".to_owned();
    }
    if !vid.is_empty() || !pid.is_empty() {
        return device_ident(vid, pid, "");
    }
    if id.is_empty() {
        return "—".to_owned();
    }
    if let Some((vid, pid)) = vid_pid_from_text(id) {
        return format!("{vid}:{pid}");
    }
    if let Some(mac) = bluetooth_mac_from_id(&profile, id) {
        return mac;
    }
    if looks_like_raw_device_path(id) {
        return "—".to_owned();
    }
    id.to_owned()
}

fn hex_run_after(text: &str, tag: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find(tag)? + tag.len();
    let bytes = lower.as_bytes();
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
        end += 1;
    }
    (end > start).then(|| lower[start..end].to_owned())
}

fn vid_pid_from_text(text: &str) -> Option<(String, String)> {
    let vid = hex_run_after(text, "vid_")
        .filter(|run| run.len() >= 4)
        .map(|run| run[..4].to_ascii_uppercase())
        .or_else(|| {
            hex_run_after(text, "vid&")
                .filter(|run| run.len() >= 8)
                .map(|run| run[4..8].to_ascii_uppercase())
        })?;
    let pid = hex_run_after(text, "pid_")
        .filter(|run| run.len() >= 4)
        .map(|run| run[..4].to_ascii_uppercase())
        .or_else(|| {
            hex_run_after(text, "pid&")
                .filter(|run| run.len() >= 4)
                .map(|run| {
                    let end = run.len().min(8);
                    run[end - 4..end].to_ascii_uppercase()
                })
        })?;
    Some((vid, pid))
}

fn bluetooth_mac_from_id(profile: &str, id: &str) -> Option<String> {
    let lower = id.to_ascii_lowercase();
    let rest = if let Some(rest) = lower.strip_prefix("gatt:") {
        rest
    } else if let Some(rest) = lower.strip_prefix("bleadv:") {
        rest
    } else if let Some(rest) = lower.strip_prefix("rfcomm:") {
        rest
    } else if (profile.is_empty() || profile == "bt-audio") && lower.starts_with("bt") {
        &lower[2..]
    } else {
        return None;
    };
    let compact: String = rest
        .chars()
        .filter(|ch| *ch != ':' && *ch != '-')
        .collect();
    (compact.len() == 12 && compact.chars().all(|ch| ch.is_ascii_hexdigit()))
        .then(|| compact.to_ascii_uppercase())
}

fn looks_like_raw_device_path(id: &str) -> bool {
    id.starts_with("\\\\?\\") || id.starts_with("\\??\\") || (id.contains('#') && id.contains('&'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs() -> HardwareRefs {
        HardwareRefs::default()
    }

    #[test]
    fn bt_address_takes_precedence() {
        let existing = HardwareRefs {
            bt_addr: "AA:BB:CC:DD:EE:FF".to_owned(),
            id: "dev-1".to_owned(),
            ..refs()
        };
        let matched = HardwareRefs {
            bt_addr: "  aa:bb:cc:dd:ee:ff ".to_owned(),
            id: "other-id".to_owned(),
            ..refs()
        };
        assert!(is_same_device(&existing, &matched));

        let mismatched = HardwareRefs {
            bt_addr: "aa:bb:cc:dd:ee:00".to_owned(),
            ..refs()
        };
        assert!(!is_same_device(&existing, &mismatched));

        // 候选有地址时不再回落到 id 兜底
        let no_addr_existing = HardwareRefs {
            id: "dev-1".to_owned(),
            ..refs()
        };
        assert!(!is_same_device(&no_addr_existing, &mismatched));
    }

    #[test]
    fn instance_and_model_precedence() {
        let existing = HardwareRefs {
            instance: "USB\\VID_046D".to_owned(),
            model: "gpro-x".to_owned(),
            key: "dev-1".to_owned(),
            ..refs()
        };
        // 实例 + 型号都一致
        let same = HardwareRefs {
            instance: "usb\\vid_046d".to_owned(),
            model: "GPRO-X".to_owned(),
            ..refs()
        };
        assert!(is_same_device(&existing, &same));

        // 实例一致、型号为空 → 不看型号
        let no_model = HardwareRefs {
            instance: "usb\\vid_046d".to_owned(),
            ..refs()
        };
        assert!(is_same_device(&existing, &no_model));

        // 实例一致但型号不同 → 否
        let other_model = HardwareRefs {
            instance: "usb\\vid_046d".to_owned(),
            model: "g502".to_owned(),
            ..refs()
        };
        assert!(!is_same_device(&existing, &other_model));

        // 实例不同 → 立刻否（不再看 vid）
        let other_instance = HardwareRefs {
            instance: "usb\\vid_046d&pid_0001".to_owned(),
            vid: "046d".to_owned(),
            pid: "c52b".to_owned(),
            ..refs()
        };
        let existing_with_vid = HardwareRefs {
            instance: "USB\\VID_046D".to_owned(),
            vid: "046d".to_owned(),
            pid: "c52b".to_owned(),
            ..refs()
        };
        assert!(!is_same_device(&existing_with_vid, &other_instance));
    }

    #[test]
    fn model_only_mismatch_rejects() {
        let existing = HardwareRefs {
            model: "gpro-x".to_owned(),
            vid: "046d".to_owned(),
            pid: "c52b".to_owned(),
            ..refs()
        };
        let different_model = HardwareRefs {
            model: "g502".to_owned(),
            vid: "046d".to_owned(),
            pid: "c52b".to_owned(),
            ..refs()
        };
        assert!(!is_same_device(&existing, &different_model));

        // 实例缺失时，型号只在一侧有 → 不影响判定
        let only_model = HardwareRefs {
            model: "gpro-x".to_owned(),
            vid: "046d".to_owned(),
            pid: "c52b".to_owned(),
            ..refs()
        };
        let no_model = HardwareRefs {
            vid: "046d".to_owned(),
            pid: "c52b".to_owned(),
            ..refs()
        };
        assert!(is_same_device(&only_model, &no_model));
    }

    #[test]
    fn vid_pid_matching() {
        let existing = HardwareRefs {
            vid: "046D".to_owned(),
            pid: "c52b".to_owned(),
            wired_pid: "c534".to_owned(),
            ..refs()
        };
        // 无线 pid 命中
        let wireless = HardwareRefs {
            vid: "046d".to_owned(),
            pid: "C52B".to_owned(),
            ..refs()
        };
        assert!(is_same_device(&existing, &wireless));

        // 有线 pid 命中（候选 pid 与 existing wired_pid 交换）
        let wired = HardwareRefs {
            vid: "046d".to_owned(),
            pid: "c534".to_owned(),
            ..refs()
        };
        assert!(is_same_device(&existing, &wired));

        // vid 不同 → 否
        let other_vid = HardwareRefs {
            vid: "05ac".to_owned(),
            pid: "c52b".to_owned(),
            ..refs()
        };
        assert!(!is_same_device(&existing, &other_vid));

        // pid 都不在 existing 里 → 否
        let other_pid = HardwareRefs {
            vid: "046d".to_owned(),
            pid: "1111".to_owned(),
            wired_pid: "2222".to_owned(),
            ..refs()
        };
        assert!(!is_same_device(&existing, &other_pid));

        // 候选只有 vid 没有 pid → 不进入 VID 分支，回落 id 兜底
        let vid_only = HardwareRefs {
            vid: "zzzz".to_owned(),
            id: "key-9".to_owned(),
            ..refs()
        };
        let existing_id = HardwareRefs {
            id: "key-9".to_owned(),
            ..refs()
        };
        assert!(is_same_device(&existing_id, &vid_only));
    }

    #[test]
    fn id_and_key_fallback() {
        let existing = HardwareRefs {
            id: "Keyboard-1".to_owned(),
            key: "KBD-9".to_owned(),
            ..refs()
        };
        assert!(is_same_device(
            &existing,
            &HardwareRefs {
                id: "keyboard-1".to_owned(),
                ..refs()
            }
        ));
        assert!(is_same_device(
            &existing,
            &HardwareRefs {
                id: "kbd-9".to_owned(),
                ..refs()
            }
        ));
        assert!(!is_same_device(
            &existing,
            &HardwareRefs {
                id: "keyboard-2".to_owned(),
                ..refs()
            }
        ));
        // 候选 id 为空 → 永不匹配
        assert!(!is_same_device(&existing, &refs()));
        // 两边都空 → 不匹配
        assert!(!is_same_device(&refs(), &refs()));
    }

    #[test]
    fn device_ident_table() {
        let cases = [
            ("05ac", "024f", "", "05ac:024f"),
            ("", "", "aa:bb:cc", "AA:BB:CC"),
            // 地址前后空白被裁掉，走 VID:PID
            ("05ac", "024f", "  ", "05ac:024f"),
            ("xinput", "0", "", "XInput 1 号位"),
            ("xinput", "3", "", "XInput 4 号位"),
            ("XINPUT", "", "", "XInput 1 号位"),
            ("xinput", "2.5", "", "XInput 3.5 号位"),
            ("", "", "", ":"),
        ];
        for (vid, pid, bt, want) in cases {
            assert_eq!(device_ident(vid, pid, bt), want, "{vid}/{pid}/{bt}");
        }
    }

    #[test]
    fn card_ident_text_falls_back_for_generic_channels() {
        // HID++ 路径：G304 接收器
        assert_eq!(
            card_ident_text(
                "hidpp",
                "",
                "",
                r"\\?\hid#vid_046d&pid_c53f&mi_02&col01#7&6d889bd&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}#1"
            ),
            "046D:C53F"
        );
        // USB 串口 / HID 电池路径
        assert_eq!(
            card_ident_text(
                "serial",
                "",
                "",
                r"\\?\usb#vid_373b&pid_11cb#5&1c2e4a3&0&12#{86e0d1e0-8089-11d0-9ce4-08003e301f73}"
            ),
            "373B:11CB"
        );
        assert_eq!(
            card_ident_text("hidbatt", "", "", r"\\?\hid#vid_3654&pid_4a55#8&1a2b3c&0&0000"),
            "3654:4A55"
        );
        // 蓝牙 HID 路径的 vid&/pid& 标签
        assert_eq!(
            card_ident_text(
                "hidpp",
                "",
                "",
                r"bthledevice\{00001812-0000-1000-8000-00805f9b34fb}_vid&0002045e_pid&02fd"
            ),
            "045E:02FD"
        );
        // WGI 手柄按槽位显示
        assert_eq!(card_ident_text("wgi", "", "0", "wgi:0"), "手柄 1 号位");
        assert_eq!(card_ident_text("wgi", "", "2", "wgi:2"), "手柄 3 号位");
        assert_eq!(card_ident_text("wgi", "", "", "wgi:1"), "手柄 2 号位");
        // 蓝牙通道按地址显示
        assert_eq!(
            card_ident_text("rfcomm", "", "", "rfcomm:001122aabbcc"),
            "001122AABBCC"
        );
        assert_eq!(
            card_ident_text("bleadv", "", "", "bleadv:001122aabbcc"),
            "001122AABBCC"
        );
        assert_eq!(
            card_ident_text("gatt", "", "", "gatt:001122aabbcc"),
            "001122AABBCC"
        );
        assert_eq!(
            card_ident_text("bt-audio", "", "", "bt001122aabbcc"),
            "001122AABBCC"
        );
        // 常规值与无法解析的原始路径
        assert_eq!(
            card_ident_text("hidpp", "046D", "C53F", "whatever"),
            "046D:C53F"
        );
        assert_eq!(
            card_ident_text("xinput", "XINPUT", "2", "xinput2"),
            "XInput 3 号位"
        );
        assert_eq!(
            card_ident_text("", "", "", r"\\?\hid#nonsense"),
            "—"
        );
        assert_eq!(card_ident_text("", "", "", "自定义 id"), "自定义 id");
    }

    #[test]
    fn number_helpers_match_js() {
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("   "), 0.0);
        assert_eq!(js_number("3"), 3.0);
        assert_eq!(js_number(" 2.5 "), 2.5);
        assert_eq!(js_number("0x10"), 16.0);
        assert!(js_number("abc").is_nan());
        assert_eq!(js_number_string(4.0), "4");
        assert_eq!(js_number_string(3.5), "3.5");
        assert_eq!(js_number_string(f64::NAN), "NaN");
        assert_eq!(js_number_string(0.0), "0");
    }
}
