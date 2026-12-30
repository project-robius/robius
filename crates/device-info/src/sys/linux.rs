//! Linux passes on what the firmware says about the model: a PC's has a few texts,
//! and that of most devices with an ARM chip has a device tree with the model's name.

use std::fs;

use crate::{names::tidy, pc, DeviceInfo};

pub(crate) fn get() -> DeviceInfo {
    let model = match read("/proc/device-tree/model") {
        Some(model) => DeviceInfo {
            // On a Raspberry Pi, its board's revision comes last, as in "Raspberry Pi 5 Model B Rev 1.0".
            model_name: model.split(" Rev ").next().map(str::to_owned),
            model_code: Some(model),
            ..Default::default()
        },
        None => pc::describe(
            ["sys_vendor", "product_name", "product_version", "product_family"]
                .map(|name| read(&format!("/sys/class/dmi/id/{name}"))),
        ),
    };
    // Inside a Flatpak, only the first one is about the user's system. The others are about the Flatpak's runtime.
    let release = ["/run/host/os-release", "/etc/os-release", "/usr/lib/os-release"]
        .into_iter()
        .find_map(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();
    let field = |name: &str| {
        let value = release.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('='))?;
        tidy(value.trim().trim_matches(['"', '\'']))
    };
    DeviceInfo {
        os_name: field("NAME").or_else(|| Some("Linux".to_owned())),
        os_version: field("VERSION_ID"),
        ..model
    }
}

fn read(path: &str) -> Option<String> {
    tidy(&String::from_utf8_lossy(&fs::read(path).ok()?))
}
