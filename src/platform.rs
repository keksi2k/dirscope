//! OS-specific helpers: drive list, network detection, elevation, opening the file manager.

use std::path::{Path, PathBuf};

pub struct Drive {
    pub path: PathBuf,
    pub label: String,
}

#[cfg(windows)]
pub fn drives() -> Vec<Drive> {
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetLogicalDrives};
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| {
            let letter = (b'A' + i) as char;
            let root = format!("{letter}:\\");
            let label = if is_remote_drive(letter) {
                // Asking a network drive for its free space can block for a long time
                // when the server is unreachable, so show where it points instead.
                match remote_name(letter) {
                    Some(target) => format!("{root}   {target}"),
                    None => root.clone(),
                }
            } else {
                let wide: Vec<u16> = format!("{root}\0").encode_utf16().collect();
                let (mut free, mut total) = (0u64, 0u64);
                let ok =
                    unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), std::ptr::null_mut(), &mut total, &mut free) };
                if ok != 0 && total > 0 {
                    format!("{root}   {} / {}", crate::fmt::size(total - free), crate::fmt::size(total))
                } else {
                    root.clone()
                }
            };
            Drive { path: PathBuf::from(root), label }
        })
        .collect()
}

#[cfg(windows)]
fn is_remote_drive(letter: char) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // From Win32_System_WindowsProgramming; not worth pulling in the whole module.
    const DRIVE_REMOTE: u32 = 4;
    let wide: Vec<u16> = format!("{letter}:\\\0").encode_utf16().collect();
    unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_REMOTE }
}

/// UNC target of a mapped network drive, e.g. `\\server\share`.
#[cfg(windows)]
fn remote_name(letter: char) -> Option<String> {
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    let local: Vec<u16> = format!("{letter}:\0").encode_utf16().collect();
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let r = unsafe { WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len) };
    if r != 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// True for UNC paths and mapped network drives.
#[cfg(windows)]
pub fn is_network_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            Prefix::Disk(l) | Prefix::VerbatimDisk(l) => is_remote_drive(l as char),
            _ => false,
        },
        _ => false,
    }
}

/// True if the path lies on an NFS, SMB or SSHFS mount.
#[cfg(unix)]
pub fn is_network_path(path: &Path) -> bool {
    const NET_FS: &[&str] = &["nfs", "nfs4", "cifs", "smb3", "smbfs", "fuse.sshfs", "9p", "afs", "ceph", "glusterfs"];
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else { return false };
    mounts
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (_dev, mnt, fs) = (it.next()?, it.next()?, it.next()?);
            let mnt = PathBuf::from(mnt.replace("\\040", " "));
            path.starts_with(&mnt).then_some((mnt.components().count(), fs.to_string()))
        })
        .max_by_key(|(depth, _)| *depth)
        .is_some_and(|(_, fs)| NET_FS.contains(&fs.as_str()))
}

#[cfg(unix)]
pub fn drives() -> Vec<Drive> {
    const REAL_FS: &[&str] = &[
        "ext2", "ext3", "ext4", "xfs", "btrfs", "zfs", "f2fs", "vfat", "exfat", "ntfs", "ntfs3", "fuseblk", "hfs",
        "apfs", "jfs", "reiserfs", "nfs", "nfs4", "cifs", "smb3",
    ];
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return vec![Drive { path: "/".into(), label: "/".into() }];
    };
    let mut out: Vec<Drive> = mounts
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (_dev, mnt, fs) = (it.next()?, it.next()?, it.next()?);
            REAL_FS.contains(&fs).then(|| {
                let mnt = mnt.replace("\\040", " ");
                Drive { label: format!("{mnt}   ({fs})"), path: mnt.into() }
            })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.dedup_by(|a, b| a.path == b.path);
    out
}

#[cfg(windows)]
pub fn is_elevated() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    true
}

/// Relaunches the program elevated (UAC prompt). Returns true if the new process started.
#[cfg(windows)]
pub fn restart_as_admin(args: &str) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let Ok(exe) = std::env::current_exe() else { return false };
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (verb, exe, args) = (w("runas"), w(&exe.to_string_lossy()), w(args));
    let r = unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), exe.as_ptr(), args.as_ptr(), std::ptr::null(), SW_SHOWNORMAL)
    };
    r as isize > 32
}

#[cfg(not(windows))]
pub fn restart_as_admin(_args: &str) -> bool {
    false
}

pub fn open_in_file_manager(path: &Path, is_dir: bool) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer");
        if is_dir {
            cmd.arg(path);
        } else {
            cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        }
        let _ = cmd.spawn();
    }
    #[cfg(not(windows))]
    {
        let target = if is_dir { path } else { path.parent().unwrap_or(path) };
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = std::process::Command::new(opener).arg(target).spawn();
    }
}

/// Lets console output from `--cli` reach the terminal despite the GUI subsystem.
pub fn attach_console() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}
