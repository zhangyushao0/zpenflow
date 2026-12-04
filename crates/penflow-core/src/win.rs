//! Small Win32 helpers shared by the crates and the GUI.
//!
//! (`penflow-transport` keeps its own `CREATE_NO_WINDOW`: it does not
//! depend on this crate.)

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::Command;

/// `CREATE_NO_WINDOW`: the GUI has no console, so a console child (adb,
/// devcon, schtasks, the media worker) would otherwise flash a window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Run `cmd` without a console window.
pub fn hidden(cmd: &mut Command) -> &mut Command {
    cmd.creation_flags(CREATE_NO_WINDOW)
}

/// `s` as a NUL-terminated UTF-16 string for Win32 calls.
pub fn wide_z(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}
