# robius-device-info

Get the name of the device that your app runs on, e.g., "iPhone 17 Pro" or "Lenovo ThinkPad X1 Carbon Gen 11",
and the name and version of its operating system.

This is meant for apps that tell people which device something is about, e.g., a chat app that lists all of the devices you're logged in on.

```rust
let device = robius_device_info::get();
let model = device.model_name.or(device.os_name).unwrap_or("unknown device".to_owned());
println!("Logged in on: {model}");
```

* You get the name that people know, and not just a code like "iPhone18,1", "SM-S931B", or "21HMCTO1WW". If you do need the code, that's there, too.
* Each part is optional, because some devices don't tell what they are. For example, a PC that somebody built from parts has no model, but you still get its operating system.
* It doesn't get anything that identifies one particular device or its owner, like a serial number, or a name like "Alex's iPhone".
* It needs no permissions, and doesn't depend on any particular UI toolkit.

Any thread can call `get()`, including the one that runs your UI. It takes less than a millisecond, except for the first call on iOS, which can take a few dozen.

## Platforms

| Platform | Uses | Requirements |
| --- | --- | --- |
| macOS | ✅ the I/O Registry's `product-name`, or `hw.model` on Intel Macs | macOS 10.12+ |
| iOS | ✅ `hw.machine`, and the system's own list of Apple's devices (`UTTypeCopyDescription`) | iOS 10+ |
| Android | ✅ system properties (`ro.product.model`, and those that each maker adds), and `Settings.Global` | API 19+, or API 21+ since Rust 1.82, as Rust's Android targets require |
| Windows | ✅ the registry (`HARDWARE\DESCRIPTION\System\BIOS`), and `RtlGetVersion` | Windows 7+, or Windows 10+ since Rust 1.78, as Rust's Windows targets require |
| Linux | ✅ `/sys/class/dmi/id` or `/proc/device-tree/model`, and `os-release` | |

On other platforms, this crate builds, but all parts are `None`.

How good the name is depends on what the device knows about itself:

* **Apple devices** have full names, e.g., "MacBook Pro (14-inch, M5 Pro)" or "iPad (10th generation)". The exception is Intel Macs, which only know what kind of Mac they are, e.g., "MacBook Pro".
* **Android devices** from most of the big makers know their name, e.g., "Samsung Galaxy S25" or "Google Pixel 9". For all others, you get the brand and the code, e.g., "Nothing A065".
* **PCs** with Windows or Linux know what their maker wrote into the firmware, which nearly always has the name if it's a laptop, e.g., "Dell XPS 13 9340". Many desktop PCs don't have any.

On Android, only Samsung devices and some from vivo need [`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits) to get their name.
Makepad apps need no setup for that, and other apps have to set it up as described there. If you don't, you get "Samsung SM-S931B" instead of "Samsung Galaxy S25".

## How does this compare to other crates?

There are some great crates around this topic, and one of them might suit your app better than ours!
Here's how they looked to us in December 2026:

| Crate | Pick it if you want... | Good to know |
| --- | --- | --- |
| [`sysinfo`](https://crates.io/crates/sysinfo) 0.40 | to know what the system is doing, too: its processes, CPUs, memory, disks, networks, temperatures, and so on. | Its model is the raw text from the firmware, e.g., "Mac17,9" or "21HMCTO1WW", and it doesn't know the model of an Android phone. |
| [`whoami`](https://crates.io/crates/whoami) 2.1 | the user's name and languages, or the name that they gave their device. | It doesn't get the model. Android support is still planned, and iOS is untested. |
| [`os_info`](https://crates.io/crates/os_info) 3.15 | to know more about the operating system, like the edition of Windows, or whether it's a 64-bit one. It also knows a lot more operating systems than ours. | It doesn't get the model. |
| [`device-info`](https://crates.io/crates/device-info) 0.1 | to know if it's a phone, tablet, laptop, desktop, or headset, or the name that the user gave it. | Its model is the raw text, too, e.g., "iPhone18,1" or "SM-S931B". On Android, you have to pass it the Java VM first, and it takes tablets for phones. |
| [`tauri-plugin-device-info`](https://crates.io/crates/tauri-plugin-device-info) 1.3 | the battery, network, storage, and display, too, and your app uses Tauri. | It only works with Tauri, and the models of phones and tablets are the same codes as above. |

So why did we make another one?
We wanted a chat app to show you which of your logins is which, on all five platforms.
But who knows that their phone is an "SM-S931B"?

The good news is that most devices do know their own name. The bad news is that every maker keeps it somewhere else.
So this crate knows where to look, and you don't need to ship a list of every device in the world and update it for each new phone.

The downside is that a few devices don't know their name.
If you need the names of those, too, look up the `model_code` in [Google's list of all Android devices](https://storage.googleapis.com/play_public/supported_devices.html).
