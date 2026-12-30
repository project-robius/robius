//! What Android calls the model, `ro.product.model`, is often only a code, e.g., "SM-S931B". It has no common place
//! for the name that people know, but many makers keep that somewhere on their devices, each in a place of its own.
//!
//! Most of these places are from <https://github.com/SERDUN/device_profile>
//! and <https://github.com/getActivity/DeviceCompat>, which found them on real devices.

use std::ffi::{c_char, c_int, CStr};

use jni::{
    objects::{JObject, JString},
    JNIEnv,
};

use crate::{
    names::{brand_of, has_brand, is_code, tidy, with_brand},
    DeviceInfo,
};

/// Where a maker keeps the names of its devices.
struct Maker {
    /// What the names can start with, in lowercase letters: the brands that the maker sells its devices under.
    brands: &'static [&'static str],
    /// The system properties for this. Which ones a device has depends on its age and on where it was sold.
    properties: &'static [&'static CStr],
    /// The global setting for this, if the properties aren't enough.
    setting: Option<&'static str>,
}

/// vivo hides most of its properties from apps, but a device's hotspot is usually called like the device.
const VIVO_HOTSPOT: &str = "wifi_hotspot_default_name";

const MAKERS: &[Maker] = &[
    Maker { brands: &["samsung"], properties: &[], setting: Some("default_device_name") },
    Maker { brands: &["huawei", "honor"], properties: &[c"ro.config.marketing_name"], setting: None },
    Maker {
        brands: &["xiaomi", "redmi", "poco"],
        properties: &[c"ro.product.marketname", c"ro.product.odm.marketname", c"ro.product.vendor.marketname"],
        setting: None,
    },
    Maker {
        brands: &["oppo", "realme", "oneplus"],
        properties: &[
            c"ro.vendor.oplus.market.enname",
            c"ro.vendor.oplus.market.name",
            c"ro.vendor.oppo.market.name",
            c"ro.oppo.market.enname",
            c"ro.oppo.market.name",
            c"ro.display.series",
        ],
        setting: None,
    },
    Maker {
        brands: &["vivo", "iqoo"],
        properties: &[c"ro.vivo.internet.name", c"ro.vivo.market.name", c"ro.vivo.product.release.name"],
        setting: Some(VIVO_HOTSPOT),
    },
    Maker {
        brands: &["zte", "nubia", "redmagic"],
        properties: &[c"ro.vendor.product.ztename", c"ro.product.ztename"],
        setting: None,
    },
    Maker {
        brands: &["tecno", "infinix", "itel"],
        properties: &[
            c"ro.vendor.tran.device.name",
            c"ro.product.tran.device.name",
            c"ro.product.product.tran.device.name.default",
            c"ro.product.system_ext.tran.device.name.default",
            c"ro.transsion.device.name",
        ],
        setting: None,
    },
    Maker {
        brands: &["lenovo"],
        properties: &[
            c"ro.vendor.config.lgsi.en.market_name",
            c"ro.odm.lenovo.series",
            c"ro.lenovo.series",
            c"ro.product.en.display",
        ],
        setting: None,
    },
    Maker {
        brands: &["motorola", "moto"],
        properties: &[c"ro.vendor.product.display", c"ro.product.display"],
        setting: None,
    },
    Maker { brands: &["sony"], properties: &[c"ro.semc.product.name"], setting: None },
    Maker {
        brands: &["asus"],
        properties: &[c"ro.asus.product.mkt_name", c"ro.vendor.asus.product.mkt_name"],
        setting: None,
    },
    Maker { brands: &["lge", "lg"], properties: &[c"ro.lge.petname"], setting: None },
];

pub(crate) fn get() -> DeviceInfo {
    let manufacturer = property(c"ro.product.manufacturer");
    let brand = property(c"ro.product.brand").or_else(|| manufacturer.clone());
    let model_code = property(c"ro.product.model");
    DeviceInfo {
        model_name: model_name(brand.as_deref(), manufacturer.as_deref(), model_code.as_deref()),
        model_code,
        manufacturer: manufacturer.as_deref().map(brand_of),
        os_name: Some("Android".to_owned()),
        os_version: property(c"ro.build.version.release"),
    }
}

fn model_name(brand: Option<&str>, manufacturer: Option<&str>, model_code: Option<&str>) -> Option<String> {
    let maker = [brand, manufacturer].into_iter().flatten().find_map(|name| {
        let name = name.to_lowercase();
        MAKERS.iter().find(|maker| maker.brands.contains(&name.as_str()))
    });
    let brands = maker.map_or(&[][..], |maker| maker.brands);
    let has_brand = |name: &str| brands.iter().any(|brand| has_brand(name, brand));

    let codes = [model_code.map(str::to_owned), property(c"ro.product.device"), property(c"ro.product.name")];
    // Some properties only repeat one of the codes, or nobody has filled them in yet: "serenity_eea_TBD".
    let is_name = |name: &String| {
        !is_code(name)
            && !name.contains('_')
            && !name.contains("TBD")
            && !codes.iter().flatten().any(|code| code.eq_ignore_ascii_case(name))
    };
    let own_name = maker.and_then(|maker| {
        maker.properties.iter().filter_map(|name| property(name)).find(is_name).or_else(|| {
            let setting = maker.setting?;
            // Some vivo devices have a hotspot that isn't called like the device, but "AndroidAP" or "vivo hotspot".
            global_setting(setting).filter(is_name).filter(|name| {
                setting != VIVO_HOTSPOT || has_brand(name) && name.contains(|digit: char| digit.is_ascii_digit())
            })
        })
    });
    let name = match &own_name {
        // Motorola can add the code, e.g., "moto g stylus - 2026 (XT2619V)", and vivo the Chinese word for "version".
        Some(name) => name.split(" (XT").next()?.trim_end_matches('版'),
        None => model_code?,
    };

    // Names in Chinese have the brand in Chinese, too, e.g., "一加 12" for the OnePlus 12.
    match brand {
        Some(brand) if name.starts_with(|first: char| first.is_ascii()) && !has_brand(name) => {
            Some(with_brand(&brand_of(brand), name))
        }
        _ => Some(name.to_owned()),
    }
}

/// Reads a system property. One that isn't set, or that apps may not read, is empty.
fn property(name: &CStr) -> Option<String> {
    /// `PROP_VALUE_MAX`
    const MAX_SIZE: usize = 92;
    extern "C" {
        fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
    }

    let mut value = [0_u8; MAX_SIZE];
    // SAFETY: the system writes at most `MAX_SIZE` bytes, and returns how many of them come before the null character.
    let length = unsafe { __system_property_get(name.as_ptr(), value.as_mut_ptr().cast()) };
    tidy(&String::from_utf8_lossy(value.get(..length.try_into().ok()?)?))
}

/// Reads a global setting that a maker added to Android. `None` if there isn't one, or if apps may not read it.
fn global_setting(name: &str) -> Option<String> {
    robius_android_env::with_application_context(|env, context| {
        // A thread that native code attached keeps its local references until it detaches, so this frees them.
        let value = env.with_local_frame(8, |env| read_global_setting(env, context, name));
        // Don't leave a Java exception pending, as this thread may make more JNI calls.
        if matches!(env.exception_check(), Ok(true)) {
            let _ = env.exception_clear();
        }
        value.ok().flatten()
    })
    .ok()?
}

fn read_global_setting(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    name: &str,
) -> jni::errors::Result<Option<String>> {
    let resolver = env.call_method(context, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
    let name = env.new_string(name)?;
    let value: JString = env
        .call_static_method(
            "android/provider/Settings$Global",
            "getString",
            "(Landroid/content/ContentResolver;Ljava/lang/String;)Ljava/lang/String;",
            &[(&resolver).into(), (&name).into()],
        )?
        .l()?
        .into();
    if value.is_null() {
        return Ok(None);
    }
    let value = String::from(env.get_string(&value)?);
    Ok(tidy(&value))
}
