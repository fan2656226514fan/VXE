//! 内置实物图片库：按设备型号匹配官方产品图，并支持多个实物颜色变体。
//!
//! 图片来自各品牌官方产品页/官方渲染图，已裁成透明底 PNG 并内嵌到二进制。
//! 配置里用 `card_color` 记录所选颜色变体 id；空值 = 默认第一款。

use serde_json::Value;

pub struct Variant {
    pub id: &'static str,
    pub name: &'static str,
    pub png: &'static [u8],
}

pub struct Product {
    pub key: &'static str,
    pub variants: &'static [Variant],
}

const ATK_X1_ULTIMATE: Product = Product {
    key: "atk-x1-ultimate",
    variants: &[
        Variant {
            id: "white",
            name: "白色",
            png: include_bytes!("../../../../src/assets/products/atk_white.png"),
        },
        Variant {
            id: "black",
            name: "黑色",
            png: include_bytes!("../../../../src/assets/products/atk_black.png"),
        },
        Variant {
            id: "purple",
            name: "紫色",
            png: include_bytes!("../../../../src/assets/products/atk_purple.png"),
        },
        Variant {
            id: "red",
            name: "红色",
            png: include_bytes!("../../../../src/assets/products/atk_red.png"),
        },
    ],
};

const GAMESIR_T4N_LITE: Product = Product {
    key: "gamesir-t4n-lite",
    variants: &[
        Variant {
            id: "white",
            name: "白色",
            png: include_bytes!("../../../../src/assets/products/gamesir_white.png"),
        },
        Variant {
            id: "green",
            name: "绿色",
            png: include_bytes!("../../../../src/assets/products/gamesir_green.png"),
        },
        Variant {
            id: "blue",
            name: "午夜蓝",
            png: include_bytes!("../../../../src/assets/products/gamesir_blue.png"),
        },
        Variant {
            id: "gray",
            name: "灰色",
            png: include_bytes!("../../../../src/assets/products/gamesir_gray.png"),
        },
        Variant {
            id: "black",
            name: "黑色",
            png: include_bytes!("../../../../src/assets/products/gamesir_black.png"),
        },
    ],
};

const LEOBOG_HI75: Product = Product {
    key: "leobog-hi75",
    variants: &[
        Variant {
            id: "astronaut",
            name: "宇航员",
            png: include_bytes!("../../../../src/assets/products/leobog_astronaut.png"),
        },
        Variant {
            id: "white",
            name: "白紫",
            png: include_bytes!("../../../../src/assets/products/leobog_white.png"),
        },
        Variant {
            id: "whiteblue",
            name: "白蓝",
            png: include_bytes!("../../../../src/assets/products/leobog_whiteblue.png"),
        },
        Variant {
            id: "blackpink",
            name: "黑粉",
            png: include_bytes!("../../../../src/assets/products/leobog_blackpink.png"),
        },
        Variant {
            id: "black",
            name: "黑紫",
            png: include_bytes!("../../../../src/assets/products/leobog_black.png"),
        },
    ],
};

const TAIDU_THS318: Product = Product {
    key: "taidu-ths318",
    variants: &[
        Variant {
            id: "red",
            name: "黑红",
            png: include_bytes!("../../../../src/assets/products/taidu_red.png"),
        },
        Variant {
            id: "orange",
            name: "黑橙",
            png: include_bytes!("../../../../src/assets/products/taidu_orange.png"),
        },
        Variant {
            id: "blue",
            name: "冰蓝",
            png: include_bytes!("../../../../src/assets/products/taidu_blue.png"),
        },
        Variant {
            id: "yellow",
            name: "明黄",
            png: include_bytes!("../../../../src/assets/products/taidu_yellow.png"),
        },
        Variant {
            id: "cyan",
            name: "青绿",
            png: include_bytes!("../../../../src/assets/products/taidu_cyan.png"),
        },
    ],
};

const OPPO_ENCO_X3: Product = Product {
    key: "oppo-enco-x3",
    variants: &[
        Variant {
            id: "white",
            name: "米白",
            png: include_bytes!("../../../../src/assets/products/oppo_white.png"),
        },
        Variant {
            id: "black",
            name: "雅黑",
            png: include_bytes!("../../../../src/assets/products/oppo_black.png"),
        },
    ],
};

const PRODUCTS: &[Product] = &[
    ATK_X1_ULTIMATE,
    GAMESIR_T4N_LITE,
    LEOBOG_HI75,
    TAIDU_THS318,
    OPPO_ENCO_X3,
];

fn field<'a>(device: &'a Value, key: &str) -> &'a str {
    device.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 按 `model` / `profile` / 名称识别设备对应的内置实物图产品。
pub fn product_for_device(device: &Value) -> Option<&'static Product> {
    let model = field(device, "model").to_lowercase();
    let profile = field(device, "profile").to_lowercase();
    let id = field(device, "id").to_lowercase();
    let label = field(device, "label").to_lowercase();
    if model == "atk-x1-ultimate"
        || profile == "atk-f1-family"
        || label.contains("x1 ultimate")
    {
        return Some(&ATK_X1_ULTIMATE);
    }
    if model == "gamesir-t4n-lite-a5"
        || profile == "gamesir-t4n-a5"
        || (profile == "gatt"
            && (label.contains("t4n") || label.contains("gamesir") || label.contains("盖世小鸡")))
    {
        return Some(&GAMESIR_T4N_LITE);
    }
    if model == "bytech-wired-keyboard"
        || profile == "bytech-wired-keyboard"
        || label.contains("hi75")
    {
        return Some(&LEOBOG_HI75);
    }
    if model == "taidu-ths318-usb" || profile == "taidu-ths318-usb" || label.contains("ths318") {
        return Some(&TAIDU_THS318);
    }
    if profile == "bt-audio" || id.starts_with("rfcomm:") || label.contains("enco x3") {
        return Some(&OPPO_ENCO_X3);
    }
    None
}

/// 当前选中的颜色变体（`card_color` 无效时回退第一款）。
pub fn selected_variant(device: &Value, product: &Product) -> &'static Variant {
    let want = field(device, "card_color");
    product
        .variants
        .iter()
        .find(|variant| variant.id == want)
        .unwrap_or(&product.variants[0])
}

/// 设备对应的内置实物图字节（不含用户自选图片的覆盖逻辑）。
pub fn builtin_png_for_device(device: &Value) -> Option<(&'static Product, &'static Variant)> {
    let product = product_for_device(device)?;
    Some((product, selected_variant(device, product)))
}

/// 卡片当前颜色的签名，供渲染缓存判断是否需要重新解码。
pub fn picture_signature(device: &Value) -> String {
    match builtin_png_for_device(device) {
        Some((product, variant)) => format!("builtin:{}:{}", product.key, variant.id),
        None => "none".to_owned(),
    }
}
