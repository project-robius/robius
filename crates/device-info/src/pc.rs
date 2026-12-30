//! A PC's firmware has a few texts about its model, which Windows and Linux pass on.
//!
//! The PC's maker fills them in, and each has its own idea of what belongs where. The rules here were tried
//! on the texts of thousands of PCs from <https://github.com/linuxhw/DMI>.

use crate::{
    names::{apple_name, brand_of, is_code, tidy, with_brand},
    DeviceInfo,
};

/// Describes a PC by its firmware's texts about the system: the manufacturer, product name, version, and family.
pub(crate) fn describe(texts: [Option<String>; 4]) -> DeviceInfo {
    let [maker, product, version, family] =
        texts.map(|text| text.and_then(|text| tidy(&text)).filter(|text| !is_placeholder(text)));
    let brand = maker.as_deref().map(brand_of);
    let name = match (brand.as_deref(), product.as_deref()) {
        (Some("Apple"), Some(code)) => apple_name(code).map(str::to_owned),
        // Asus adds the code once more, e.g., "ROG Zephyrus G14 GA402RJ_GA402RJ".
        (Some("ASUS"), Some(product)) => {
            let name = product.rsplit_once('_').filter(|(_, code)| is_code(code)).map_or(product, |(name, _)| name);
            Some(name.replace('_', " "))
        }
        // The product names of these are only codes, and their "Galaxy Book2", "MateBook", or "gram" is in the family.
        (Some("HONOR" | "HUAWEI" | "LG" | "Samsung"), _) => {
            family.filter(|family| family.contains("Book") || family.contains("gram"))
        }
        // So are Lenovo's, and the name is in the version.
        (Some("Lenovo"), _) => version.filter(|version| version != "Lenovo" && !version.starts_with("Rev ")),
        // These are the code names of the one with an LCD screen, and the one with an OLED screen.
        (Some("Valve"), Some("Jupiter" | "Galileo")) => Some("Steam Deck".to_owned()),
        _ => None,
    };
    let name = name.or_else(|| product.clone());
    let model_name = match brand.as_deref() {
        Some(brand) if brand != "Apple" => name.map(|name| with_brand(brand, &name)),
        _ => name,
    };
    DeviceInfo { model_name, model_code: product, manufacturer: brand, ..Default::default() }
}

/// Returns whether nobody has filled in a text, like in many PCs that somebody built from parts.
///
/// These are the placeholders that systemd and neofetch know, and a few more from real PCs.
fn is_placeholder(text: &str) -> bool {
    let text: String = text.chars().filter(|character| character.is_alphanumeric()).collect();
    let text = text.to_lowercase();
    text.starts_with("tobefilled")
        || [
            "", "allseries", "defaultstring", "empty", "invalid", "na", "none", "notapplicable", "notspecified", "oem",
            "productname", "systemmanufacter", "systemmanufacturer", "systemmfg", "systemname", "systemproductname",
            "systemversion", "type1productconfigid", "undefined", "unknow", "unknown", "unknownproduct", "xxxxxx",
        ]
        .contains(&text.as_str())
}
