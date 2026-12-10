//! Puts the program's icon into ainitShot.exe, so that whatever asks the file for its icon gets
//! it: Explorer, a taskbar that shows the icon of the program a window belongs to, as the user's
//! own does, and Windows' when it groups a program's windows. The windows get theirs at the scale
//! of their monitor as they are made (`win::tray::give_icon`), and their classes this one.
//!
//! The icon of `installer/ainitShot.ico` becomes a resource file of its images and their group,
//! which the linker takes as it is: no resource compiler is needed, on Windows or on the Linux of
//! the release's build.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=installer/ainitShot.ico");
    println!("cargo:rerun-if-changed=build.rs");
    let windows = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    if !windows || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let icon = fs::read("installer/ainitShot.ico").expect("installer/ainitShot.ico");
    let path = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("ainitShot.res");
    fs::write(&path, resource_file(&icon)).expect("the resource file");
    println!("cargo:rustc-link-arg={}", path.display());
}

/// The resource file of an icon: the empty resource every 32-bit resource file begins with, then
/// each image of the icon as a resource of its own (RT_ICON, numbered from 1), then their group
/// (RT_GROUP_ICON 1), which lists them as the icon file's directory does.
fn resource_file(icon: &[u8]) -> Vec<u8> {
    let word = |at: usize| u16::from_le_bytes([icon[at], icon[at + 1]]);
    let dword = |at: usize| u32::from_le_bytes([icon[at], icon[at + 1], icon[at + 2], icon[at + 3]]);
    assert_eq!((word(0), word(2)), (0, 1), "not an icon file");
    let count = word(4);
    let mut file = Vec::new();
    resource(&mut file, 0, 0, 0, &[]);
    let mut group = [0u16.to_le_bytes(), 1u16.to_le_bytes(), count.to_le_bytes()].concat();
    for n in 0..count {
        let entry = 6 + 16 * n as usize;
        let (size, offset) = (dword(entry + 8) as usize, dword(entry + 12) as usize);
        resource(&mut file, 3, n + 1, 0x1010, &icon[offset..offset + size]);
        // Width, height, colours, a reserved byte, planes, bits a pixel and size, as in the file;
        // the number of the image's resource in place of where the image lies.
        group.extend_from_slice(&icon[entry..entry + 12]);
        group.extend_from_slice(&(n + 1).to_le_bytes());
    }
    resource(&mut file, 14, 1, 0x1030, &group);
    file
}

/// A resource of the numbered type `kind` and name `name`, neutral in language, with its data,
/// padded to four bytes.
fn resource(file: &mut Vec<u8>, kind: u16, name: u16, flags: u16, data: &[u8]) {
    file.extend_from_slice(&(data.len() as u32).to_le_bytes());
    // The header's size: its two sizes, the type and the name as numbers, and the fields after.
    file.extend_from_slice(&32u32.to_le_bytes());
    for number in [kind, name] {
        file.extend_from_slice(&0xFFFFu16.to_le_bytes());
        file.extend_from_slice(&number.to_le_bytes());
    }
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(&flags.to_le_bytes());
    file.extend_from_slice(&0u16.to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(data);
    while !file.len().is_multiple_of(4) {
        file.push(0);
    }
}
