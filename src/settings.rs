use std::{
    fs,
    io::{self, Read, Write},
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
}
const DEFAULTS: u16 =
    Flag::Lens as u16 | Flag::Dimensions as u16 | Flag::HidePanel as u16 | Flag::Tips as u16;
static FLAGS: AtomicU16 = AtomicU16::new(DEFAULTS);

pub fn get(flag: Flag) -> bool {
    FLAGS.load(Ordering::Relaxed) & flag as u16 != 0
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
        .filter(|&v| v < 16384 && data.len() <= 5)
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
pub fn load() -> io::Result<()> {
    FLAGS.store(read(&path()?)?, Ordering::Relaxed);
    Ok(())
}
pub fn toggle(flag: Flag) -> io::Result<()> {
    let value = FLAGS.load(Ordering::Relaxed) ^ flag as u16;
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
        for value in [0, DEFAULTS ^ Flag::Lens as u16, 16383] {
            save(&file, value).unwrap();
            assert_eq!(read(&file).unwrap(), value);
        }
        for bad in ["", "-1", "16384", "0000000", "51a"] {
            fs::write(&file, bad).unwrap();
            assert!(read(&file).is_err());
        }
        assert!(save(&file.join("nested"), 1).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "51a");
    }
}
