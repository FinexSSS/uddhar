//! Save the files the carver finds, and say which ones may be damaged.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::carve::{self, Found, ImageBytes};
use crate::mapfile::Map;

/// A file written out by [`recover`].
#[derive(Clone, Debug)]
pub struct Recovered {
    pub found: Found,
    /// Path relative to the output folder, like `jpg/0000123456.jpg`.
    pub name: PathBuf,
    /// Bytes of the file that could not be read from the card (zeros in the image).
    pub unreadable: u64,
}

impl Recovered {
    /// The file is whole and every byte of it was read from the card.
    pub fn is_intact(&self) -> bool {
        self.found.complete && self.unreadable == 0
    }
}

/// Carve `image` and write each file found into `out`, one folder per type, plus
/// `report.csv`. With the rescue's `map`, files that include unreadable sectors are flagged.
pub fn recover(image: &Path, map: Option<&Map>, out: &Path, progress: impl FnMut(u64)) -> io::Result<Vec<Recovered>> {
    let file = File::open(image)?;
    recover_from(&file, map, out, progress)
}

pub fn recover_from<S: ImageBytes + ?Sized>(
    src: &S,
    map: Option<&Map>,
    out: &Path,
    progress: impl FnMut(u64),
) -> io::Result<Vec<Recovered>> {
    fs::create_dir_all(out)?;
    let mut saved = Vec::new();
    carve::scan(
        src,
        512,
        |found| {
            let ext = found.kind.extension();
            let name = PathBuf::from(ext).join(format!("{:010}.{ext}", found.offset / 512));
            let path = out.join(&name);
            fs::create_dir_all(path.parent().unwrap())?;
            copy_range(src, found.offset, found.len, &path)?;
            let unreadable = map.map_or(0, |m| m.unfinished_in(found.offset, found.len));
            saved.push(Recovered { found, name, unreadable });
            Ok(())
        },
        progress,
    )?;
    write_report(&out.join("report.csv"), &saved)?;
    Ok(saved)
}

fn copy_range<S: ImageBytes + ?Sized>(src: &S, offset: u64, len: u64, to: &Path) -> io::Result<()> {
    let mut out = BufWriter::new(File::create(to)?);
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0;
    while done < len {
        let want = buf.len().min((len - done) as usize);
        let got = src.read_at(offset + done, &mut buf[..want])?;
        if got == 0 {
            break;
        }
        out.write_all(&buf[..got])?;
        done += got as u64;
    }
    out.flush()
}

fn write_report(path: &Path, files: &[Recovered]) -> io::Result<()> {
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(out, "file,type,offset,bytes,complete,unreadable_bytes")?;
    for r in files {
        writeln!(
            out,
            "{},{},{},{},{},{}",
            r.name.to_string_lossy().replace('\\', "/"),
            r.found.kind.extension(),
            r.found.offset,
            r.found.len,
            r.found.complete,
            r.unreadable
        )?;
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::carve::tests::{card_with, jpeg_photo, mp4_video, png_image};
    use crate::mapfile::Status;

    #[test]
    fn writes_files_by_type_with_a_report_and_flags_damage() {
        let photo = jpeg_photo(160, 120, 2, None);
        let files = vec![photo.clone(), png_image(20, 20), mp4_video(b"isom", 4000)];
        let (card, offsets) = card_with(&files);
        let mut map = Map::new(card.len() as u64);
        map.set(0, card.len() as u64, Status::Finished);
        map.set(offsets[0] + 1024, 512, Status::BadSector);

        let out = std::env::temp_dir().join(format!("uddhar-recover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&out);
        let saved = recover_from(card.as_slice(), Some(&map), &out, |_| {}).unwrap();

        assert_eq!(saved.len(), 3);
        assert_eq!(saved[0].unreadable, 512);
        assert!(!saved[0].is_intact());
        assert!(saved[1].is_intact() && saved[2].is_intact());
        assert_eq!(fs::read(out.join(&saved[0].name)).unwrap(), photo);
        assert_eq!(fs::read(out.join(&saved[2].name)).unwrap(), files[2]);
        assert!(saved[0].name.starts_with("jpg"));
        let report = fs::read_to_string(out.join("report.csv")).unwrap();
        assert_eq!(report.lines().count(), 4);
        assert!(report.lines().nth(1).unwrap().ends_with(",true,512"));
        fs::remove_dir_all(&out).unwrap();
    }
}
