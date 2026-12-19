use std::{
    fs,
    io::{self, Read, Write},
    mem::size_of,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU16, Ordering},
};

// On-disk bit positions. Only the panel writes, native windows read on demand.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    Lens = 1,
    Dimensions = 2,
    LightMask = 4,
    Rgb = 8,
    HidePanel = 16,
    Tips = 32,
    Contrast = 64,
    Compact = 128,
    SnipF2 = 256,
    PinF4 = 512,
    FineZoom = 1024,
    BlueInk = 2048,
    WideInk = 4096,
    Compress = 8192,
    AutoStart = 16384,
}
const STARTUP_CONFIGURED: u16 = 32768;
const DEFAULTS: u16 =
    Flag::Lens as u16 | Flag::Dimensions as u16 | Flag::HidePanel as u16 | Flag::Tips as u16;
static FLAGS: AtomicU16 = AtomicU16::new(DEFAULTS);

pub fn get(flag: Flag) -> bool {
    let flags = FLAGS.load(Ordering::Relaxed);
    if flag == Flag::AutoStart {
        flags & flag as u16 == 0
    } else {
        flags & flag as u16 != 0
    }
}

fn path() -> io::Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("找不到本地应用目录"))?;
    Ok(root.join("Prism").join("settings-v1"))
}
fn read(path: &Path) -> io::Result<u16> {
    let file = match fs::File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DEFAULTS),
        file => file?,
    };
    let mut data = String::new();
    file.take(6).read_to_string(&mut data)?;
    data.parse::<u16>()
        .ok()
        .filter(|_| data.len() <= 5)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "设置文件无效"))
}
fn save(path: &Path, value: u16) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("设置路径无效"))?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    write!(tmp, "{value}")?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND},
        System::Registry::{
            RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
            RRF_RT_REG_SZ,
        },
    };
    if std::env::var("PRISM_TEST_NO_AUTOSTART").as_deref() == Ok("1") {
        return Ok(());
    }
    let run = std::ffi::OsStr::new("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = std::ffi::OsStr::new("Prism");
    let run: Vec<u16> = run.encode_wide().chain(Some(0)).collect();
    let name: Vec<u16> = name.encode_wide().chain(Some(0)).collect();
    let mut size = 0;
    let error = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            run.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    let current = if error == 0 || error == windows_sys::Win32::Foundation::ERROR_MORE_DATA {
        let mut value = vec![0u16; size as usize / 2];
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                run.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                value.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if read != 0 {
            return Err(io::Error::from_raw_os_error(read as i32));
        }
        value.truncate(size as usize / 2);
        Some(
            String::from_utf16_lossy(&value)
                .trim_end_matches('\0')
                .to_owned(),
        )
    } else if error == ERROR_FILE_NOT_FOUND || error == ERROR_PATH_NOT_FOUND {
        None
    } else {
        return Err(io::Error::from_raw_os_error(error as i32));
    };
    let exe = std::env::current_exe()?;
    let command = format!("\"{}\" --tray", exe.display());
    let current_is_prism = |value: &str| {
        value
            .strip_prefix('"')
            .and_then(|value| value.split_once('"'))
            .is_some_and(|(path, args)| {
                args == " --tray"
                    && Path::new(path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.to_ascii_lowercase().starts_with("prism")
                                && name.to_ascii_lowercase().ends_with(".exe")
                        })
            })
    };
    if enabled {
        if current
            .as_ref()
            .is_some_and(|value| value != &command && !current_is_prism(value))
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "开机自启动名称 Prism 已被其他程序占用",
            ));
        }
        let command: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
        let error = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                run.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * size_of::<u16>()) as u32,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
    } else if current
        .as_deref()
        .is_some_and(|value| value == command || current_is_prism(value))
    {
        let error = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, run.as_ptr(), name.as_ptr()) };
        if error != 0 && error != ERROR_FILE_NOT_FOUND && error != ERROR_PATH_NOT_FOUND {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
    } else if current.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "开机自启动名称 Prism 已被其他程序占用",
        ));
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn set_autostart(_: bool) -> io::Result<()> {
    Err(io::Error::other("仅支持 Windows"))
}

fn startup(value: u16) -> (bool, u16) {
    (
        value & STARTUP_CONFIGURED == 0 || value & Flag::AutoStart as u16 == 0,
        value | STARTUP_CONFIGURED,
    )
}
#[cfg(windows)]
pub fn init_startup() -> io::Result<()> {
    let path = path()?;
    let old = read(&path)?;
    let (enabled, value) = startup(old);
    if value != old {
        save(&path, value)?;
    }
    FLAGS.store(value, Ordering::Relaxed);
    set_autostart(enabled)
}
#[cfg(not(windows))]
pub fn init_startup() -> io::Result<()> {
    Ok(())
}

pub fn load() -> io::Result<()> {
    FLAGS.store(read(&path()?)?, Ordering::Relaxed);
    Ok(())
}
pub fn toggle(flag: Flag) -> io::Result<()> {
    let mut value = FLAGS.load(Ordering::Relaxed) ^ flag as u16;
    if flag == Flag::AutoStart {
        set_autostart(value & flag as u16 == 0)?;
        value |= STARTUP_CONFIGURED;
    }
    save(&path()?, value)?;
    FLAGS.store(value, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_defaults_and_atomic_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("prefs");
        assert_eq!(read(&file).unwrap(), 51);
        for value in [
            0,
            DEFAULTS ^ Flag::Lens as u16,
            16384,
            49152 | DEFAULTS,
            65535,
        ] {
            save(&file, value).unwrap();
            assert_eq!(read(&file).unwrap(), value);
        }
        for bad in ["", "-1", "65536", "0000000", "51a"] {
            fs::write(&file, bad).unwrap();
            assert!(read(&file).is_err());
        }
        assert!(save(&file.join("nested"), 1).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "51a");
    }
    #[test]
    fn recognize_prism_launchers_but_not_other_run_entries() {
        let current_is_prism = |value: &str| {
            value
                .strip_prefix('"')
                .and_then(|value| value.split_once('"'))
                .is_some_and(|(path, args)| {
                    args == " --tray"
                        && Path::new(path)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.to_ascii_lowercase().starts_with("prism")
                                    && name.to_ascii_lowercase().ends_with(".exe")
                            })
                })
        };
        assert!(current_is_prism(
            "\"C:\\Program Files\\Prism\\Prism-0.3.1.exe\" --tray"
        ));
        assert!(current_is_prism("\"C:\\Prism\\Prism.exe\" --tray"));
        assert!(!current_is_prism("\"C:\\Other\\Other.exe\" --tray"));
        assert!(!current_is_prism("\"C:\\Prism\\Prism.exe\""));
    }
    #[test]
    fn legacy_startup_defaults_on_and_remembers_opt_out() {
        let (enabled, saved) = startup(DEFAULTS);
        assert!(enabled);
        assert_eq!(saved, DEFAULTS | STARTUP_CONFIGURED);
        let (enabled, saved) = startup(saved | Flag::AutoStart as u16);
        assert!(!enabled);
        assert_eq!(
            saved,
            DEFAULTS | STARTUP_CONFIGURED | Flag::AutoStart as u16
        );
        let (enabled, _) = startup(saved);
        assert!(!enabled);
    }
}
