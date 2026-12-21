//! The optical drive: tray status, disc label/UUID/size, model, eject. (owner: capture worker)
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::util;

/// A dual-layer DVD holds 8.5 GB; anything larger is a Blu-ray.
pub const DVD_MAX_BYTES: u64 = 9_000_000_000;
const CDROM_DRIVE_STATUS: libc::c_ulong = 0x5326;
const CDROM_LOCKDOOR: libc::c_ulong = 0x5329;
const CDROMEJECT: libc::c_ulong = 0x5309;
const CDSL_CURRENT: libc::c_int = 0x7FFF_FFFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dvd,
    Bluray,
    None,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Dvd => "dvd",
            Kind::Bluray => "bluray",
            Kind::None => "none",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscInfo {
    pub label: String,
    pub uuid: Option<String>,
    pub fs: Option<String>,
    pub bytes: Option<u64>,
    pub kind: Kind,
}

/// The device opened read-only and non-blocking (no disc needed), closed on drop.
struct Fd(libc::c_int);

impl Fd {
    fn open(dev: &str) -> Option<Fd> {
        let c = CString::new(dev).ok()?;
        // SAFETY: a valid NUL-terminated path; the descriptor is owned by Fd and closed on drop.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        (fd >= 0).then_some(Fd(fd))
    }
}

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: we own the descriptor.
        unsafe { libc::close(self.0) };
    }
}

/// "no_info" | "no_disc" | "tray_open" | "not_ready" | "disc_ok" | "no_device" | "unknown"
pub fn status(dev: &str) -> &'static str {
    let Some(fd) = Fd::open(dev) else { return "no_device" };
    // SAFETY: CDROM_DRIVE_STATUS takes an integer slot argument and returns the status as the result.
    let r = unsafe { libc::ioctl(fd.0, CDROM_DRIVE_STATUS as _, CDSL_CURRENT) };
    match r {
        0 => "no_info",
        1 => "no_disc",
        2 => "tray_open",
        3 => "not_ready",
        4 => "disc_ok",
        _ => "unknown",
    }
}

/// The device's size in bytes (lseek to the end), None without a readable disc.
pub fn device_bytes(dev: &str) -> Option<u64> {
    let fd = Fd::open(dev)?;
    // SAFETY: lseek on an owned descriptor.
    let n = unsafe { libc::lseek(fd.0, 0, libc::SEEK_END) };
    (n > 0).then_some(n as u64)
}

/// Parse `blkid -o export` output into its KEY=VALUE pairs.
pub fn parse_blkid(out: &str) -> HashMap<String, String> {
    out.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

pub fn kind_for(bytes: Option<u64>) -> Kind {
    match bytes {
        Some(b) if b > DVD_MAX_BYTES => Kind::Bluray,
        Some(_) => Kind::Dvd,
        None => Kind::None,
    }
}

/// Label, UUID and filesystem from blkid (probing the disc itself, no udev), size and kind.
pub fn disc_info(dev: &str) -> DiscInfo {
    let out = util::run(Command::new("blkid").args(["-p", "-o", "export", dev]), Some(Duration::from_secs(60)))
        .map(|o| util::lossy(&o.stdout))
        .unwrap_or_default();
    let mut props = parse_blkid(&out);
    let bytes = device_bytes(dev);
    DiscInfo {
        label: props.remove("LABEL").unwrap_or_default(),
        uuid: props.remove("UUID"),
        fs: props.remove("TYPE"),
        bytes,
        kind: kind_for(bytes),
    }
}

pub fn model(dev: &str) -> String {
    let name = Path::new(dev).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    std::fs::read_to_string(format!("/sys/block/{name}/device/model"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "?".into())
}

/// Unlock the tray (CDROM_LOCKDOOR 0) and eject (CDROMEJECT) with the ioctls themselves: eject(1) needs udev,
/// which the LXC/Docker setup lacks ("eject: udev: not found mountpoint or device").
pub fn try_eject(dev: &str) -> std::io::Result<()> {
    let fd = Fd::open(dev).ok_or_else(std::io::Error::last_os_error)?;
    // SAFETY: both ioctls take an integer argument on an owned descriptor.
    unsafe {
        if libc::ioctl(fd.0, CDROM_LOCKDOOR as _, 0 as libc::c_int) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::ioctl(fd.0, CDROMEJECT as _, 0 as libc::c_int) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Eject the disc; a failure is logged to stderr (use `try_eject` to handle it).
pub fn eject(dev: &str) {
    if let Err(e) = try_eject(dev) {
        eprintln!("disc-ripper: eject {dev}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blkid_and_kind() {
        let p = parse_blkid("UUID=371c960100000000\nLABEL=PRINCESS_BRIDE_CE\nTYPE=udf\nUSAGE=filesystem\n");
        assert_eq!(p["LABEL"], "PRINCESS_BRIDE_CE");
        assert_eq!(p["TYPE"], "udf");
        assert_eq!(kind_for(Some(7_211_563_008)), Kind::Dvd);
        assert_eq!(kind_for(Some(47_735_177_216)), Kind::Bluray);
        assert_eq!(kind_for(None), Kind::None);
    }
}
