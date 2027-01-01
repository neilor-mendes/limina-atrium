// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva
// Carried over from limina: crates/limina/src/{uplinks,nested_virt}.rs and center/settings.rs
// at b0f2aa44.

//! What this Mac has to offer a VM's settings: its size, its network interfaces, its display's
//! resolutions, and whether a guest can run VMs of its own.

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;

use serde::Serialize;

type Ref = *const c_void;

#[link(name = "vmnet", kind = "framework")]
unsafe extern "C" {
    fn vmnet_copy_shared_interface_list() -> *mut c_void;
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCNetworkInterfaceCopyAll() -> Ref;
    fn SCNetworkInterfaceGetBSDName(interface: Ref) -> Ref;
    fn SCNetworkInterfaceGetLocalizedDisplayName(interface: Ref) -> Ref;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayCopyAllDisplayModes(display: u32, options: Ref) -> Ref;
    fn CGDisplayModeGetWidth(mode: Ref) -> usize;
    fn CGDisplayModeGetHeight(mode: Ref) -> usize;
    fn CGDisplayModeIsUsableForDesktopGUI(mode: Ref) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: Ref) -> isize;
    fn CFArrayGetValueAtIndex(array: Ref, index: isize) -> Ref;
    fn CFStringGetCString(s: Ref, buf: *mut c_char, len: isize, encoding: u32) -> bool;
    fn CFRelease(cf: Ref);
}

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_config_get_el2_supported(el2_supported: *mut bool) -> i32;
}

unsafe extern "C" {
    fn xpc_array_get_count(array: *mut c_void) -> usize;
    fn xpc_array_get_string(array: *mut c_void, index: usize) -> *const c_char;
    fn xpc_release(object: *mut c_void);
}

/// What this Mac has, to choose by.
#[derive(Debug, Serialize)]
pub struct Mac {
    pub cpus: usize,
    pub memory: Option<u64>,
    /// Room on the volume the VM is on.
    pub free: Option<u64>,
    /// The interfaces a bridged VM can join.
    pub uplinks: Vec<Uplink>,
    /// Its main display's, the largest first.
    pub resolutions: Vec<String>,
    /// Whether a guest can run VMs of its own.
    pub nested: bool,
}

#[derive(Debug, Serialize)]
pub struct Uplink {
    /// What `vm.toml` calls it, `en0`.
    pub name: String,
    /// As System Settings does, `Wi-Fi (en0)`.
    pub label: String,
}

impl Mac {
    /// With the room there is where `at` is.
    pub fn now(at: &Path) -> Self {
        Self {
            cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
            memory: memory(),
            free: free_space(at),
            uplinks: uplinks(),
            resolutions: resolutions(),
            nested: nested(),
        }
    }
}

fn string(s: Ref) -> Option<String> {
    const UTF8: u32 = 0x0800_0100;
    if s.is_null() {
        return None;
    }
    let mut buf = [0 as c_char; 256];
    // SAFETY: `s` is a live CFString, and the buffer's length is passed with it. What is read
    // back was NUL-terminated by the call.
    unsafe {
        CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as isize, UTF8)
            .then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    }
}

/// What System Settings calls each interface, by its own name.
fn shown_names() -> Vec<(String, String)> {
    let mut names = Vec::new();
    // SAFETY: the array is copied for us and released here; its elements are borrowed from it.
    unsafe {
        let all = SCNetworkInterfaceCopyAll();
        if all.is_null() {
            return names;
        }
        for i in 0..CFArrayGetCount(all) {
            let interface = CFArrayGetValueAtIndex(all, i);
            let name = string(SCNetworkInterfaceGetBSDName(interface));
            let shown = string(SCNetworkInterfaceGetLocalizedDisplayName(interface));
            names.extend(name.zip(shown));
        }
        CFRelease(all);
    }
    names
}

/// The interfaces macOS would bridge onto now, in its order.
fn uplinks() -> Vec<Uplink> {
    let mut found = Vec::new();
    // SAFETY: the array is copied for us and released here; its strings are read before that.
    unsafe {
        let list = vmnet_copy_shared_interface_list();
        if list.is_null() {
            return Vec::new();
        }
        for i in 0..xpc_array_get_count(list) {
            let name = xpc_array_get_string(list, i);
            if !name.is_null() {
                found.push(CStr::from_ptr(name).to_string_lossy().into_owned());
            }
        }
        xpc_release(list);
    }
    let shown = shown_names();
    let uplink = |name: String| Uplink {
        label: match shown.iter().find(|(n, _)| *n == name) {
            Some((_, shown)) => format!("{shown} ({name})"),
            None => name.clone(),
        },
        name,
    };
    found.into_iter().map(uplink).collect()
}

/// In points, as System Settings lists them.
fn resolutions() -> Vec<String> {
    let mut found: Vec<(usize, usize)> = Vec::new();
    // SAFETY: the array is ours to release, and its modes are borrowed from it.
    unsafe {
        let modes = CGDisplayCopyAllDisplayModes(CGMainDisplayID(), std::ptr::null());
        if !modes.is_null() {
            for i in 0..CFArrayGetCount(modes) {
                let mode = CFArrayGetValueAtIndex(modes, i);
                let size = (CGDisplayModeGetWidth(mode), CGDisplayModeGetHeight(mode));
                if CGDisplayModeIsUsableForDesktopGUI(mode)
                    && size.0.min(size.1) >= 64
                    && !found.contains(&size)
                {
                    found.push(size);
                }
            }
            CFRelease(modes);
        }
    }
    if found.is_empty() {
        // A Mac without a display.
        found = vec![(1920, 1080), (1280, 800)];
    }
    found.sort_by_key(|(w, h)| std::cmp::Reverse(w * h));
    found.iter().map(|(w, h)| format!("{w}x{h}")).collect()
}

pub fn nested() -> bool {
    let mut supported = false;
    // SAFETY: the out-pointer is a live bool for the duration of the call.
    let rc = unsafe { hv_vm_config_get_el2_supported(&mut supported) };
    rc == 0 && supported
}

fn memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = size_of::<u64>();
    // SAFETY: the name is NUL-terminated, and `len` is the size of what is written to.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(bytes)
}

pub fn free_space(path: &Path) -> Option<u64> {
    let st = volume(path)?;
    Some(st.f_bavail.saturating_mul(u64::from(st.f_bsize)))
}

pub fn volume_size(path: &Path) -> Option<u64> {
    let st = volume(path)?;
    Some(st.f_blocks.saturating_mul(u64::from(st.f_bsize)))
}

fn volume(path: &Path) -> Option<libc::statfs> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is NUL-terminated, and `st` is read only after a call that filled it.
    unsafe {
        let mut st = std::mem::zeroed::<libc::statfs>();
        (libc::statfs(path.as_ptr(), &mut st) == 0).then_some(st)
    }
}
