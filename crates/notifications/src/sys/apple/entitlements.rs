//! Reads this process's own entitlements, which no public API on iOS reports: from the code
//! signature of its executable, or on the simulator, from the section the linker put them in.

use std::{
    ffi::{c_char, c_ulong},
    mem::size_of,
    ptr, slice,
};

use objc2_foundation::{
    NSData, NSDictionary, NSNumber, NSPropertyListMutabilityOptions, NSPropertyListSerialization,
    NSString,
};

#[repr(C)]
struct MachHeader64 {
    magic: u32,
    cpu_type: i32,
    cpu_subtype: i32,
    file_type: u32,
    command_count: u32,
    commands_size: u32,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
struct LoadCommand {
    command: u32,
    size: u32,
}

#[repr(C)]
struct SegmentCommand64 {
    command: u32,
    size: u32,
    name: [u8; 16],
    vm_address: u64,
    vm_size: u64,
    file_offset: u64,
    file_size: u64,
    max_protection: i32,
    initial_protection: i32,
    section_count: u32,
    flags: u32,
}

#[repr(C)]
struct LinkeditDataCommand {
    command: u32,
    size: u32,
    data_offset: u32,
    data_size: u32,
}

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;
/// The code signature's superblob, which indexes its blobs.
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
/// The blob with the entitlements as an XML plist.
const CSMAGIC_EMBEDDED_ENTITLEMENTS: u32 = 0xfade_7171;
const CSSLOT_ENTITLEMENTS: u32 = 5;

extern "C" {
    fn _NSGetMachExecuteHeader() -> *const MachHeader64;
    fn getsectiondata(
        header: *const MachHeader64,
        segment_name: *const c_char,
        section_name: *const c_char,
        size: *mut c_ulong,
    ) -> *mut u8;
}

/// Whether this process has entitlement `key` set to true.
pub(super) fn is_set(key: &str) -> bool {
    let Some(plist) = get_entitlements_plist() else {
        return false;
    };
    let data = NSData::with_bytes(plist);
    // SAFETY: a null format pointer is allowed.
    let entitlements = unsafe {
        NSPropertyListSerialization::propertyListWithData_options_format_error(
            &data,
            NSPropertyListMutabilityOptions::Immutable,
            ptr::null_mut(),
        )
    }
    .ok()
    .and_then(|plist| plist.downcast::<NSDictionary>().ok());
    entitlements
        .and_then(|entitlements| entitlements.objectForKey(&NSString::from_str(key)))
        .and_then(|value| value.downcast::<NSNumber>().ok())
        .is_some_and(|value| value.boolValue())
}

/// The executable's entitlements as an XML plist: the simulator reads them from the
/// `__TEXT,__entitlements` section, and devices and macOS from the code signature.
fn get_entitlements_plist() -> Option<&'static [u8]> {
    // SAFETY: the main executable stays mapped for as long as the process runs.
    let header = unsafe { _NSGetMachExecuteHeader() };
    if header.is_null() || unsafe { (*header).magic } != MH_MAGIC_64 {
        return None;
    }
    let mut size: c_ulong = 0;
    // SAFETY: the names are NUL-terminated, and the header is the executable's.
    let section = unsafe {
        getsectiondata(
            header,
            c"__TEXT".as_ptr(),
            c"__entitlements".as_ptr(),
            &mut size,
        )
    };
    if !section.is_null() && size > 0 {
        // SAFETY: the section is `size` bytes of the mapped executable.
        return Some(unsafe { slice::from_raw_parts(section, usize::try_from(size).ok()?) });
    }
    // SAFETY: as above, and the load commands follow the header.
    unsafe { get_signed_entitlements(header) }
}

/// The entitlements blob of the executable's code signature, which `__LINKEDIT` maps.
///
/// # Safety
///
/// `header` must be the mapped executable's.
unsafe fn get_signed_entitlements(header: *const MachHeader64) -> Option<&'static [u8]> {
    let base = header.cast::<u8>();
    let (mut text_address, mut linkedit, mut signature) = (None, None, None);
    let mut offset = size_of::<MachHeader64>();
    let end = offset + usize::try_from((*header).commands_size).ok()?;
    for _ in 0..(*header).command_count {
        if offset + size_of::<LoadCommand>() > end {
            return None;
        }
        let command = base.add(offset).cast::<LoadCommand>().read_unaligned();
        match command.command {
            LC_SEGMENT_64 => {
                let segment = base.add(offset).cast::<SegmentCommand64>().read_unaligned();
                if segment.name.starts_with(b"__TEXT\0") {
                    text_address = Some(segment.vm_address);
                } else if segment.name.starts_with(b"__LINKEDIT\0") {
                    linkedit = Some((segment.vm_address, segment.file_offset, segment.file_size));
                }
            }
            LC_CODE_SIGNATURE => {
                let data = base
                    .add(offset)
                    .cast::<LinkeditDataCommand>()
                    .read_unaligned();
                signature = Some((u64::from(data.data_offset), u64::from(data.data_size)));
            }
            _ => {}
        }
        offset += usize::try_from(command.size)
            .ok()
            .filter(|size| *size > 0)?;
    }
    let (linkedit_address, linkedit_offset, linkedit_size) = linkedit?;
    let (signature_offset, signature_size) = signature?;
    // The signature must lie within `__LINKEDIT`, which is mapped where `__TEXT` was slid to.
    let start = signature_offset.checked_sub(linkedit_offset)?;
    if start.checked_add(signature_size)? > linkedit_size {
        return None;
    }
    let slide = (base as u64).wrapping_sub(text_address?);
    let address = linkedit_address.wrapping_add(slide).wrapping_add(start);
    let signature = slice::from_raw_parts(
        address as usize as *const u8,
        usize::try_from(signature_size).ok()?,
    );
    find_entitlements_blob(signature)
}

/// The XML entitlements in a code signature's superblob, whose fields are big-endian.
fn find_entitlements_blob(signature: &[u8]) -> Option<&[u8]> {
    let read = |at: usize| -> Option<u32> {
        let bytes = signature.get(at..at.checked_add(4)?)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    };
    if read(0)? != CSMAGIC_EMBEDDED_SIGNATURE {
        return None;
    }
    let count = usize::try_from(read(8)?).ok()?;
    for index in 0..count {
        let entry = 12 + index * 8;
        if read(entry)? != CSSLOT_ENTITLEMENTS {
            continue;
        }
        let blob = usize::try_from(read(entry + 4)?).ok()?;
        if read(blob)? != CSMAGIC_EMBEDDED_ENTITLEMENTS {
            return None;
        }
        let length = usize::try_from(read(blob + 4)?).ok()?;
        return signature.get(blob.checked_add(8)?..blob.checked_add(length)?);
    }
    None
}
