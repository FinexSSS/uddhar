//! What the rescue reads from and writes to.

use std::fs::File;
use std::io;

/// Why a read failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The device reported an error for some sector in the range.
    Bad,
    /// The device did not answer in time and the read was cancelled.
    Timeout,
    /// The device is gone (card pulled out, USB reset). Nothing more can be read.
    Gone,
}

/// A device or image to rescue from. Reads are positioned and never write.
pub trait Source {
    /// Size in bytes.
    fn size(&self) -> u64;
    /// Smallest unit the device can read, in bytes (usually 512 or 4096).
    fn sector_size(&self) -> u32;
    /// Fill `buf` from `pos`. `pos` is a multiple of the sector size and so is `buf.len()`,
    /// except that the last read may stop at the end of the source.
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError>;
}

/// Where rescued data goes: an image file the size of the source.
pub trait Sink {
    fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Sink for Vec<u8> {
    fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()> {
        let end = pos as usize + data.len();
        if self.len() < end {
            self.resize(end, 0);
        }
        self[pos as usize..end].copy_from_slice(data);
        Ok(())
    }
}

impl Sink for File {
    fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()> {
        write_all_at(self, pos, data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.sync_data()
    }
}

/// An image file, or on Linux a block device, read with ordinary positioned reads.
pub struct FileSource {
    file: File,
    size: u64,
    sector: u32,
}

impl FileSource {
    /// Open an image file, or a block device such as `/dev/sdb` on Linux.
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        use std::io::{Seek, SeekFrom};
        let mut file = File::open(path)?;
        // Seeking to the end gives the size of block devices too, where metadata says 0.
        let size = file.seek(SeekFrom::End(0))?;
        Ok(FileSource { file, size, sector: 512 })
    }
}

impl Source for FileSource {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        self.sector
    }
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        read_exact_at(&self.file, pos, buf).map_err(|e| classify(&e))
    }
}

/// Tell a device that went away from a sector that could not be read.
fn classify(e: &io::Error) -> ReadError {
    // Linux: ENXIO, ENODEV, ENOMEDIUM. Windows: not ready, device gone, media changed or removed.
    const GONE: &[i32] = if cfg!(windows) { &[21, 55, 433, 1110, 1112, 1167] } else { &[6, 19, 123] };
    match e.raw_os_error() {
        Some(code) if GONE.contains(&code) => ReadError::Gone,
        _ => ReadError::Bad,
    }
}

/// Positioned read of exactly `buf.len()` bytes.
pub fn read_exact_at(file: &File, mut pos: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, pos)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, buf, pos)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        pos += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Positioned write of all of `data`.
pub fn write_all_at(file: &File, mut pos: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, data, pos)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, data, pos)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        pos += n as u64;
        data = &data[n..];
    }
    Ok(())
}
