//! What the command line and the desktop app share: turning what the user picked into a source,
//! refusing unsafe destinations, and loading, creating and saving the map.

use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::device::{FileSource, Source};
use crate::mapfile::{Map, Status};

/// A source ready to be rescued.
pub struct Opened {
    pub source: Box<dyn Source + Send>,
    /// How to name it to the user: `PhysicalDrive2`, or the path of an image file.
    pub label: String,
    /// Physical drive number, when the source is a drive.
    pub drive: Option<u32>,
}

/// Open a drive letter (`E:`), a physical drive (`PhysicalDrive2`, `disk2`) or an image file.
/// Reads that take longer than `timeout` are cancelled.
#[cfg(windows)]
pub fn open_source(spec: &str, timeout: Duration) -> Result<Opened> {
    use crate::windows::drive_of_letter;
    let s = spec.trim().trim_start_matches(r"\\.\");
    let letter = match s.as_bytes() {
        [c] | [c, b':'] | [c, b':', b'\\'] if c.is_ascii_alphabetic() => Some(c.to_ascii_uppercase() as char),
        _ => None,
    };
    let number = if let Some(letter) = letter {
        Some(drive_of_letter(letter).with_context(|| format!("no drive {letter}:"))?)
    } else {
        let lower = s.to_ascii_lowercase();
        lower.strip_prefix("physicaldrive").or_else(|| lower.strip_prefix("disk")).and_then(|n| n.parse().ok())
    };
    match number {
        Some(n) => open_drive(n, timeout),
        None => open_file(spec),
    }
}

#[cfg(not(windows))]
pub fn open_source(spec: &str, _timeout: Duration) -> Result<Opened> {
    open_file(spec)
}

/// Open `\\.\PhysicalDriveN` for reading.
#[cfg(windows)]
pub fn open_drive(n: u32, timeout: Duration) -> Result<Opened> {
    let path = format!(r"\\.\PhysicalDrive{n}");
    let dev = crate::windows::RawDevice::open(&path, timeout).map_err(|e| {
        if e.raw_os_error() == Some(5) {
            anyhow::anyhow!(
                "reading a drive directly needs administrator rights \
                 (right-click and choose \"Run as administrator\")"
            )
        } else {
            anyhow::Error::new(e).context(format!("cannot open {path}"))
        }
    })?;
    Ok(Opened { source: Box::new(dev), label: format!("PhysicalDrive{n}"), drive: Some(n) })
}

/// Open an image file (or, on Linux, a block device).
pub fn open_file(spec: &str) -> Result<Opened> {
    let src = FileSource::open(Path::new(spec)).with_context(|| format!("cannot open {spec}"))?;
    Ok(Opened { source: Box::new(src), label: spec.to_string(), drive: None })
}

/// Refuse to write the image onto the drive being rescued.
#[cfg(windows)]
pub fn check_not_same_drive(opened: &Opened, image: &Path) -> Result<()> {
    let Some(source) = opened.drive else { return Ok(()) };
    let dir = image.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let full = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let text = full.to_string_lossy();
    let letter = text.trim_start_matches(r"\\?\").chars().next().filter(char::is_ascii_alphabetic);
    if let Some(letter) = letter {
        if crate::windows::drive_of_letter(letter).ok() == Some(source) {
            bail!("{} is on the drive being rescued; save the image to another drive", image.display());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn check_not_same_drive(_: &Opened, _: &Path) -> Result<()> {
    Ok(())
}

/// The map to continue from, or a new one. A new map is refused if the image already exists,
/// because that image would then be overwritten without knowing what it holds.
pub fn load_or_new_map(map_path: &Path, image: &Path, size: u64, label: &str) -> Result<(Map, bool)> {
    if map_path.exists() {
        let text = fs::read_to_string(map_path).with_context(|| format!("cannot read {}", map_path.display()))?;
        let map = Map::parse(&text).with_context(|| format!("{} is not a valid map", map_path.display()))?;
        if map.size() != size {
            bail!("{} describes {} but {label} is {}", map_path.display(), human(map.size()), human(size));
        }
        return Ok((map, true));
    }
    if image.exists() {
        bail!(
            "{} exists but its map {} does not; move the image away or pass --map",
            image.display(),
            map_path.display()
        );
    }
    Ok((Map::new(size), false))
}

/// Open or create the image file and make it `size` bytes long.
pub fn open_image(image: &Path, size: u64) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(image)
        .with_context(|| format!("cannot create {}", image.display()))?;
    if file.metadata()?.len() < size {
        file.set_len(size).with_context(|| {
            format!("cannot make {} {} long (is there enough space?)", image.display(), human(size))
        })?;
    }
    Ok(file)
}

/// Write the map atomically: a crash mid-write must not lose the previous one.
pub fn save_map(path: &Path, map: &Map, header: &[String]) -> Result<()> {
    let mut lines = header.to_vec();
    lines.push(format!("Status: {} (pass {})", map.phase.describe(), map.pass));
    let tmp = path.with_extension("map.tmp");
    fs::write(&tmp, map.to_text(&lines)).with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

/// The heading comments of a map written by uddhar.
pub fn map_header(how: &str) -> Vec<String> {
    vec![format!("Mapfile. Created by uddhar {}", env!("CARGO_PKG_VERSION")), format!("Command line: {how}")]
}

/// Share of the source read so far.
pub fn rescued_share(map: &Map) -> f64 {
    map.total(Status::Finished) as f64 / map.size().max(1) as f64
}

/// Decimal units, like file managers show.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[unit]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_like_a_file_manager() {
        assert_eq!(human(999), "999 B");
        assert_eq!(human(1_500), "1.5 kB");
        assert_eq!(human(31_914_983_424), "31.9 GB");
    }

    #[test]
    fn a_map_is_saved_atomically_and_loads_back() {
        let dir = std::env::temp_dir().join(format!("uddhar-session-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (image, map_path) = (dir.join("card.img"), dir.join("card.map"));
        let (mut map, resumed) = load_or_new_map(&map_path, &image, 4096, "test").unwrap();
        assert!(!resumed);
        map.set(0, 1024, Status::Finished);
        save_map(&map_path, &map, &map_header("test")).unwrap();
        assert!(!dir.join("card.map.tmp").exists());
        let (again, resumed) = load_or_new_map(&map_path, &image, 4096, "test").unwrap();
        assert!(resumed);
        assert_eq!(again.blocks(), map.blocks());
        assert!(load_or_new_map(&map_path, &image, 8192, "test").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
