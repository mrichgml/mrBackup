//! Builds the rescue stick from this PC's own Windows Recovery Environment:
//! copy winre.wim, add mrbackup.exe and a start script with DISM, then lay
//! out UEFI boot files and a BCD store on a FAT32 partition (or a folder).

use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{human, volumes};

const LABEL: &str = "MRBRESCUE";

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("running {cmd}"))?;
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!("{cmd} {} failed:\n{}", args.join(" "), text.trim());
    }
    Ok(text)
}

fn windir() -> PathBuf {
    PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()))
}

/// The folder holding this PC's winre.wim (and usually boot.sdi).
fn winre_folder() -> Result<PathBuf> {
    let info = run("reagentc", &["/info"]).unwrap_or_default();
    // The location line is localized; the path itself is not.
    for line in info.lines() {
        if let Some(i) = line.find(r"\\?\GLOBALROOT") {
            let p = PathBuf::from(line[i..].trim());
            if p.join("Winre.wim").exists() {
                return Ok(p);
            }
        }
    }
    // Windows RE disabled: the image is kept in the Windows folder.
    let p = windir().join(r"System32\Recovery");
    if p.join("Winre.wim").exists() {
        return Ok(p);
    }
    bail!(
        "this PC has no Windows Recovery Environment image (reagentc /info shows none and {} has no Winre.wim)",
        p.display()
    )
}

/// UEFI boot manager: the one this PC boots with is known to pass its Secure Boot.
fn boot_manager() -> Result<PathBuf> {
    let mut candidates = Vec::new();
    // The EFI System partition of the disk Windows runs from.
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    if let (Ok(sys), Ok(vols)) = (volumes::resolve(&drive), volumes::list()) {
        let sys_disks: Vec<u32> = vols
            .iter()
            .filter(|v| v.guid_path.eq_ignore_ascii_case(&sys))
            .flat_map(|v| v.extents.iter().map(|e| e.disk))
            .collect();
        for v in vols {
            if v.file_system.to_ascii_uppercase().starts_with("FAT")
                && v.extents.iter().any(|e| sys_disks.contains(&e.disk))
            {
                candidates
                    .push(PathBuf::from(&v.guid_path).join(r"EFI\Microsoft\Boot\bootmgfw.efi"));
            }
        }
    }
    candidates.push(windir().join(r"Boot\EFI\bootmgfw.efi"));
    candidates
        .into_iter()
        .find(|p| p.exists())
        .context("could not find the UEFI boot manager (bootmgfw.efi)")
}

fn boot_sdi(winre: &Path) -> Result<PathBuf> {
    [
        winre.join("boot.sdi"),
        windir().join(r"Boot\DVD\EFI\boot.sdi"),
        windir().join(r"Boot\DVD\PCAT\boot.sdi"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .context("could not find boot.sdi")
}

/// `0809:00000809` for the first keyboard layout of the current user.
fn keyboard_layout() -> Option<String> {
    let out = run(
        "reg",
        &["query", r"HKCU\Keyboard Layout\Preload", "/v", "1"],
    )
    .ok()?;
    let klid = out.split_whitespace().last()?.to_string();
    if klid.len() != 8 || !klid.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("{}:{klid}", &klid[4..]))
}

fn start_script(keyboard: Option<&str>) -> String {
    let kb = keyboard
        .map(|k| format!("wpeutil SetKeyboardLayout {k} >nul 2>&1\r\n"))
        .unwrap_or_default();
    format!(
        "@echo off\r\n\
         title mrBackup rescue\r\n\
         {kb}\
         echo.\r\n\
         echo   mrBackup rescue\r\n\
         echo   ===============\r\n\
         echo.\r\n\
         mrbackup disks\r\n\
         echo.\r\n\
         mrbackup volumes\r\n\
         echo.\r\n\
         echo   Find your backup drive above, then for example:\r\n\
         echo     mrbackup list --repo D:\\mrBackup\r\n\
         echo     mrbackup restore latest --repo D:\\mrBackup --to disk0\r\n\
         echo     mrbackup compare latest --repo D:\\mrBackup --image disk0\r\n\
         echo   wpeutil reboot restarts the PC, wpeutil shutdown turns it off.\r\n\
         echo.\r\n"
    )
}

/// Copies winre.wim to `work`, adds mrbackup.exe, the start script and
/// optional drivers, and returns the path of the finished image.
fn build_image(work: &Path, drivers: Option<&Path>) -> Result<PathBuf> {
    let winre = winre_folder()?;
    eprintln!("Windows RE image: {}", winre.join("Winre.wim").display());
    fs::create_dir_all(work)?;
    let wim = work.join("boot.wim");
    if wim.exists() {
        fs::remove_file(&wim)?;
    }
    fs::copy(winre.join("Winre.wim"), &wim).context("copying Winre.wim")?;
    fs::copy(boot_sdi(&winre)?, work.join("boot.sdi")).context("copying boot.sdi")?;

    let mount = work.join("mount");
    if mount.exists() {
        // A previous run may have left an image mounted here.
        let _ = run(
            "dism",
            &[
                "/Unmount-Image",
                &format!("/MountDir:{}", mount.display()),
                "/Discard",
            ],
        );
        let _ = fs::remove_dir_all(&mount);
    }
    fs::create_dir_all(&mount)?;
    eprintln!("Mounting the image (DISM) ...");
    run(
        "dism",
        &[
            "/Mount-Image",
            &format!("/ImageFile:{}", wim.display()),
            "/Index:1",
            &format!("/MountDir:{}", mount.display()),
        ],
    )?;
    let result = (|| -> Result<()> {
        let sys32 = mount.join(r"Windows\System32");
        let exe = std::env::current_exe()?;
        fs::copy(&exe, sys32.join("mrbackup.exe")).context("adding mrbackup.exe")?;
        fs::write(
            sys32.join("mrbackup-start.cmd"),
            start_script(keyboard_layout().as_deref()),
        )?;
        fs::write(
            sys32.join("winpeshl.ini"),
            "[LaunchApps]\r\n\
             %SYSTEMROOT%\\System32\\wpeinit.exe\r\n\
             %SYSTEMROOT%\\System32\\cmd.exe, /k %SYSTEMROOT%\\System32\\mrbackup-start.cmd\r\n",
        )?;
        if let Some(d) = drivers {
            eprintln!("Adding drivers from {} ...", d.display());
            run(
                "dism",
                &[
                    &format!("/Image:{}", mount.display()),
                    "/Add-Driver",
                    &format!("/Driver:{}", d.display()),
                    "/Recurse",
                ],
            )?;
        }
        Ok(())
    })();
    eprintln!("Saving the image (DISM) ...");
    let commit = if result.is_ok() {
        "/Commit"
    } else {
        "/Discard"
    };
    run(
        "dism",
        &[
            "/Unmount-Image",
            &format!("/MountDir:{}", mount.display()),
            commit,
        ],
    )?;
    result?;
    let _ = fs::remove_dir_all(&mount);
    Ok(wim)
}

/// Lays out a bootable UEFI tree under `root` (a FAT32 drive or a folder).
fn write_media(root: &Path, work: &Path, wim: &Path) -> Result<()> {
    let p = |rel: &str| root.join(rel);
    for d in [r"EFI\Boot", r"EFI\Microsoft\Boot", "boot", "sources"] {
        fs::create_dir_all(p(d))?;
    }
    fs::copy(boot_manager()?, p(r"EFI\Boot\bootx64.efi")).context("copying the boot manager")?;
    fs::copy(work.join("boot.sdi"), p(r"boot\boot.sdi"))?;
    eprintln!(
        "Copying the rescue image ({}) ...",
        human(fs::metadata(wim)?.len())
    );
    fs::copy(wim, p(r"sources\boot.wim")).context("copying boot.wim")?;

    let bcd = p(r"EFI\Microsoft\Boot\BCD");
    if bcd.exists() {
        fs::remove_file(&bcd)?;
    }
    let store = bcd.display().to_string();
    let bcdedit = |args: &[&str]| -> Result<String> {
        let mut a = vec!["/store", store.as_str()];
        a.extend_from_slice(args);
        run("bcdedit", &a)
    };
    run("bcdedit", &["/createstore", &store])?;
    bcdedit(&["/create", "{bootmgr}", "/d", "Windows Boot Manager"])?;
    bcdedit(&["/set", "{bootmgr}", "device", "boot"])?;
    bcdedit(&["/set", "{bootmgr}", "timeout", "0"])?;
    bcdedit(&["/create", "{ramdiskoptions}", "/d", "mrBackup rescue"])?;
    bcdedit(&["/set", "{ramdiskoptions}", "ramdisksdidevice", "boot"])?;
    bcdedit(&[
        "/set",
        "{ramdiskoptions}",
        "ramdisksdipath",
        r"\boot\boot.sdi",
    ])?;
    let out = bcdedit(&[
        "/create",
        "/d",
        "mrBackup rescue",
        "/application",
        "osloader",
    ])?;
    let id = out
        .find('{')
        .and_then(|a| out[a..].find('}').map(|b| out[a..a + b + 1].to_string()))
        .context("bcdedit did not report the new entry's id")?;
    let ramdisk = r"ramdisk=[boot]\sources\boot.wim,{ramdiskoptions}";
    for (k, v) in [
        ("device", ramdisk),
        ("osdevice", ramdisk),
        ("path", r"\windows\system32\boot\winload.efi"),
        ("systemroot", r"\windows"),
        ("winpe", "yes"),
        ("detecthal", "yes"),
    ] {
        bcdedit(&["/set", &id, k, v])?;
    }
    bcdedit(&["/displayorder", &id, "/addlast"])?;
    bcdedit(&["/default", &id])?;
    Ok(())
}

/// Whether a disk is attached over USB.
fn is_usb(number: u32) -> Result<bool> {
    use windows::Win32::Storage::FileSystem::{BusTypeUsb, FILE_FLAGS_AND_ATTRIBUTES};
    use windows::Win32::System::Ioctl::{
        IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR,
        STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
    };
    let h = super::open_device(
        &super::diskbackup::device(number),
        FILE_FLAGS_AND_ATTRIBUTES(0),
    )?;
    let q = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let input = unsafe {
        std::slice::from_raw_parts(
            (&q as *const STORAGE_PROPERTY_QUERY).cast::<u8>(),
            size_of::<STORAGE_PROPERTY_QUERY>(),
        )
    };
    let mut out = [0u8; 1024];
    match super::ioctl_raw(&h, IOCTL_STORAGE_QUERY_PROPERTY, Some(input), &mut out)? {
        super::Ioctl::Complete(n) if n >= size_of::<STORAGE_DEVICE_DESCRIPTOR>() => {
            let d: STORAGE_DEVICE_DESCRIPTOR = unsafe { super::read_struct(&out, 0) };
            Ok(d.BusType == BusTypeUsb)
        }
        _ => Ok(false),
    }
}

/// Wipes USB disk `number` and makes a 4 GiB FAT32 rescue partition, plus an
/// exFAT data partition with the rest on sticks of 8 GiB and more. Returns the
/// rescue partition's root (`G:\`).
fn prepare_usb(number: u32, size: u64) -> Result<PathBuf> {
    let data = if size >= 8 << 30 {
        "create partition primary\r\nformat fs=exfat quick label=MRBDATA\r\nassign\r\n"
    } else {
        ""
    };
    let size_arg = if data.is_empty() { "" } else { " size=4096" };
    let script = format!(
        "select disk {number}\r\nclean\r\nconvert mbr\r\n\
         create partition primary{size_arg}\r\nformat fs=fat32 quick label={LABEL}\r\nactive\r\nassign\r\n\
         {data}exit\r\n"
    );
    let path = std::env::temp_dir().join("mrbackup-diskpart.txt");
    fs::write(&path, script)?;
    eprintln!("Partitioning disk {number} (diskpart) ...");
    let r = run("diskpart", &["/s", &path.display().to_string()]);
    let _ = fs::remove_file(&path);
    r?;
    for _ in 0..20 {
        for v in volumes::list()? {
            if v.extents.iter().any(|e| e.disk == number)
                && v.label.eq_ignore_ascii_case(LABEL)
                && let Some(mp) = v.mount_points.first()
            {
                return Ok(PathBuf::from(mp));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    bail!("the new rescue partition did not get a drive letter")
}

pub enum Dest {
    Usb(u32),
    Folder(PathBuf),
}

pub fn build(dest: Dest, drivers: Option<&Path>, confirm: Option<&str>) -> Result<()> {
    let root = match &dest {
        Dest::Folder(p) => {
            fs::create_dir_all(p)?;
            None
        }
        Dest::Usb(n) => {
            let n = *n;
            let Some(d) = super::disks::read_disk(n)? else {
                bail!("there is no disk {n}; run `mrbackup disks` to see them");
            };
            if !is_usb(n)? {
                bail!("disk {n} is not a USB drive; the rescue stick must be on a USB drive");
            }
            if d.size < 1 << 30 {
                bail!("disk {n} is too small (needs at least 1 GiB)");
            }
            super::disks::print(std::slice::from_ref(&d));
            for v in volumes::list()? {
                if v.extents.iter().any(|e| e.disk == n) {
                    println!(
                        "  volume {} {} \"{}\" {}",
                        v.mount_points.join(" "),
                        v.file_system,
                        v.label,
                        human(v.size())
                    );
                }
            }
            println!("This will ERASE EVERYTHING on disk {n} to make the rescue stick.");
            let typed = match confirm {
                Some(c) => c.to_string(),
                None => {
                    eprint!("Type DISK {n} to continue: ");
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            let t = typed.trim().to_ascii_lowercase().replace(' ', "");
            if t != format!("disk{n}") {
                bail!("not confirmed; nothing was written");
            }
            Some(d.size)
        }
    };

    let work = std::env::temp_dir().join("mrbackup-rescue");
    let wim = build_image(&work, drivers)?;
    let target = match (&dest, root) {
        (Dest::Folder(p), _) => p.clone(),
        (Dest::Usb(n), Some(size)) => prepare_usb(*n, size)?,
        _ => unreachable!(),
    };
    write_media(&target, &work, &wim)?;
    let _ = fs::remove_dir_all(&work);
    println!("Rescue media written to {}.", target.display());
    if matches!(dest, Dest::Usb(_)) {
        println!(
            "To use it: plug it in, turn the PC on and open the boot menu (often F12, F11 or Esc), pick the USB stick."
        );
        println!(
            "The rest of the stick (MRBDATA, if it was large enough) can hold a backup repository."
        );
    }
    Ok(())
}
