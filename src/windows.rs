//! Raw, read-only access to disks on Windows.
//!
//! A failing card can stop answering in the middle of a read. Reads here are overlapped, so
//! each can be given a deadline: when it passes, the read is cancelled and reported as a
//! timeout instead of freezing the rescue. If the driver will not even cancel it, the device
//! is treated as gone; the rescue then stops and saves its map.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceExW,
    GetLogicalDrives, GetVolumeInformationW, OPEN_EXISTING, ReadFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResultEx, OVERLAPPED};
use windows_sys::Win32::System::Threading::CreateEventW;

use crate::device::{ReadError, Source};

const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;

/// Win32 errors that mean the device went away rather than a sector being bad.
const GONE_ERRORS: &[u32] = &[
    2,    // ERROR_FILE_NOT_FOUND
    21,   // ERROR_NOT_READY
    55,   // ERROR_DEV_NOT_EXIST
    433,  // ERROR_NO_SUCH_DEVICE
    1110, // ERROR_MEDIA_CHANGED
    1112, // ERROR_NO_MEDIA_IN_DRIVE
    1167, // ERROR_DEVICE_NOT_CONNECTED
];

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn open(path: &str, access: u32, flags: u32) -> io::Result<Handle> {
    let name = wide(path);
    let h = unsafe {
        CreateFileW(name.as_ptr(), access, FILE_SHARE_READ | FILE_SHARE_WRITE, null(), OPEN_EXISTING, flags, null_mut())
    };
    if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
}

fn ioctl(h: &Handle, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(returned as usize) }
}

/// Size and sector size of an open disk or volume.
fn geometry(h: &Handle) -> io::Result<(u64, u32)> {
    // DISK_GEOMETRY_EX: DISK_GEOMETRY (24 bytes, BytesPerSector at 20), then DiskSize.
    let mut out = [0u8; 256];
    ioctl(h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut out)?;
    let sector = u32::from_le_bytes(out[20..24].try_into().unwrap());
    let size = u64::from_le_bytes(out[24..32].try_into().unwrap());
    Ok((size, sector.max(512)))
}

/// Physical drive number of a volume (`\\.\E:`).
fn device_number(h: &Handle) -> io::Result<u32> {
    // STORAGE_DEVICE_NUMBER: DeviceType, DeviceNumber, PartitionNumber.
    let mut out = [0u8; 12];
    ioctl(h, IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], &mut out)?;
    Ok(u32::from_le_bytes(out[4..8].try_into().unwrap()))
}

/// A physical disk as Windows sees it.
#[derive(Clone, Debug)]
pub struct Drive {
    pub number: u32,
    pub path: String,
    pub size: Option<u64>,
    pub sector: u32,
    pub model: String,
    pub bus: &'static str,
    pub removable: bool,
    /// Drive letters of its volumes, with their labels.
    pub volumes: Vec<(char, String)>,
}

impl Drive {
    pub fn is_likely_card(&self) -> bool {
        self.removable || matches!(self.bus, "USB" | "SD" | "MMC")
    }
}

fn bus_name(code: u32) -> &'static str {
    match code {
        1 => "SCSI",
        3 => "ATA",
        7 => "USB",
        8 => "RAID",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 | 15 => "Virtual",
        17 => "NVMe",
        _ => "other",
    }
}

/// Model name, bus and removable flag from IOCTL_STORAGE_QUERY_PROPERTY.
fn describe(h: &Handle) -> (String, &'static str, bool) {
    // STORAGE_PROPERTY_QUERY { PropertyId: StorageDeviceProperty, QueryType: PropertyStandardQuery }
    let query = [0u8; 12];
    let mut out = vec![0u8; 1024];
    let Ok(n) = ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut out) else {
        return (String::new(), "other", false);
    };
    let out = &out[..n];
    let u32_at = |i: usize| out.get(i..i + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
    let text_at = |offset: u32| -> String {
        let o = offset as usize;
        if o == 0 || o >= out.len() {
            return String::new();
        }
        let end = out[o..].iter().position(|&b| b == 0).map_or(out.len(), |p| o + p);
        String::from_utf8_lossy(&out[o..end]).trim().to_string()
    };
    // STORAGE_DEVICE_DESCRIPTOR: RemovableMedia at 10, VendorIdOffset 12, ProductIdOffset 16, BusType 28.
    let removable = out.get(10).is_some_and(|&b| b != 0);
    let model =
        [text_at(u32_at(12)), text_at(u32_at(16))].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    (model, bus_name(u32_at(28)), removable)
}

fn volume_label(letter: char) -> String {
    let root = wide(&format!("{letter}:\\"));
    let mut label = [0u16; 261];
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            0,
        )
    };
    if ok == 0 {
        return String::new();
    }
    let end = label.iter().position(|&c| c == 0).unwrap_or(label.len());
    String::from_utf16_lossy(&label[..end])
}

/// Free space, in bytes, on the volume holding `path` (which must exist).
pub fn free_space(path: &std::path::Path) -> io::Result<u64> {
    let name = wide(&path.to_string_lossy());
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &mut free, null_mut(), null_mut()) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(free) }
}

/// The physical drive a drive letter lives on.
pub fn drive_of_letter(letter: char) -> io::Result<u32> {
    let h = open(&format!(r"\\.\{}:", letter.to_ascii_uppercase()), 0, 0)?;
    device_number(&h)
}

/// Every physical drive, with the letters of its volumes. Needs no administrator rights.
pub fn list_drives() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    let letters: Vec<(char, u32)> = (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (char::from(b'A' + i), 0))
        .filter_map(|(c, _)| drive_of_letter(c).ok().map(|n| (c, n)))
        .collect();

    let mut drives = Vec::new();
    for number in 0..64 {
        let path = format!(r"\\.\PhysicalDrive{number}");
        let Ok(h) = open(&path, 0, 0) else { continue };
        let (size, sector) = match geometry(&h) {
            Ok((size, sector)) => (Some(size), sector),
            Err(_) => (None, 512), // a card reader with no card in it
        };
        let (model, bus, removable) = describe(&h);
        let volumes = letters.iter().filter(|(_, n)| *n == number).map(|&(c, _)| (c, volume_label(c))).collect();
        drives.push(Drive { number, path, size, sector, model, bus, removable, volumes });
    }
    drives
}

/// Memory aligned for unbuffered I/O.
struct AlignedBuf {
    ptr: *mut u8,
    layout: std::alloc::Layout,
}

impl AlignedBuf {
    fn new(len: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(len.max(4096), 4096).unwrap();
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory");
        AlignedBuf { ptr, layout }
    }
    fn len(&self) -> usize {
        self.layout.size()
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.ptr, self.layout) };
    }
}

/// One in-flight read: the OVERLAPPED block and the buffer the device writes into. If a read
/// cannot be cancelled, both must stay valid for as long as the driver might use them, so
/// they are leaked instead of reused.
struct Request {
    overlapped: Box<OVERLAPPED>,
    buf: AlignedBuf,
}

/// A disk or volume opened for reading only, without the system cache.
pub struct RawDevice {
    handle: Handle,
    size: u64,
    sector: u32,
    timeout: Duration,
    request: Option<Request>,
    event: Handle,
}

impl RawDevice {
    /// Open `\\.\PhysicalDriveN`, `\\.\E:` or an image file. Disks and volumes need an
    /// administrator terminal.
    pub fn open(path: &str, timeout: Duration) -> io::Result<Self> {
        let handle = open(path, GENERIC_READ, FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED)?;
        let (size, sector) = match geometry(&handle) {
            Ok(g) => g,
            // An image file: size from its metadata.
            Err(_) => (std::fs::metadata(path)?.len(), 512),
        };
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(RawDevice { handle, size, sector, timeout, request: None, event: Handle(event) })
    }

    fn request(&mut self, len: usize) -> &mut Request {
        if self.request.as_ref().is_none_or(|r| r.buf.len() < len) {
            // SAFETY: OVERLAPPED is plain data; all-zero is its documented initial state.
            let overlapped = Box::new(unsafe { std::mem::zeroed::<OVERLAPPED>() });
            self.request = Some(Request { overlapped, buf: AlignedBuf::new(len) });
        }
        self.request.as_mut().unwrap()
    }
}

impl Source for RawDevice {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let sector = self.sector as usize;
        let len = buf.len().div_ceil(sector) * sector;
        let (handle, event, timeout_ms) = (self.handle.0, self.event.0, self.timeout.as_millis().min(u32::MAX as u128));
        let req = self.request(len);
        let ov: *mut OVERLAPPED = &mut *req.overlapped;
        unsafe {
            *ov = std::mem::zeroed();
            (*ov).Anonymous.Anonymous.Offset = pos as u32;
            (*ov).Anonymous.Anonymous.OffsetHigh = (pos >> 32) as u32;
            (*ov).hEvent = event;
        }
        let mut got = 0u32;
        let started = unsafe { ReadFile(handle, req.buf.ptr, len as u32, null_mut(), ov) };
        if started == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(classify(err));
            }
        }
        let done = unsafe { GetOverlappedResultEx(handle, ov, &mut got, timeout_ms as u32, 0) };
        if done == 0 {
            let err = unsafe { GetLastError() };
            if err != WAIT_TIMEOUT {
                return Err(classify(err));
            }
            // The device is not answering: cancel, and wait a little for the cancel to land.
            unsafe { CancelIoEx(handle, ov) };
            let cancelled = unsafe { GetOverlappedResultEx(handle, ov, &mut got, 10_000, 0) };
            if cancelled == 0 && unsafe { GetLastError() } == WAIT_TIMEOUT {
                // Still not finished: the driver may yet write into this memory. Leak it.
                if let Some(stuck) = self.request.take() {
                    std::mem::forget(stuck);
                }
                return Err(ReadError::Gone);
            }
            return Err(ReadError::Timeout);
        }
        if (got as usize) < buf.len() {
            return Err(ReadError::Bad);
        }
        let src = unsafe { std::slice::from_raw_parts(req.buf.ptr as *const u8, buf.len()) };
        buf.copy_from_slice(src);
        Ok(())
    }
}

fn classify(err: u32) -> ReadError {
    if GONE_ERRORS.contains(&err) { ReadError::Gone } else { ReadError::Bad }
}

// The OVERLAPPED block and buffer are only touched by the thread that owns the device.
unsafe impl Send for RawDevice {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_image_file_through_the_unbuffered_overlapped_path() {
        let dir = std::env::temp_dir().join(format!("uddhar-raw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("card.img");
        let data: Vec<u8> = (0..1u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let mut dev = RawDevice::open(path.to_str().unwrap(), Duration::from_secs(5)).unwrap();
        assert_eq!(dev.size(), data.len() as u64);
        let mut buf = vec![0u8; 64 * 1024];
        dev.read_at(3 * 65536, &mut buf).unwrap();
        assert_eq!(buf, &data[3 * 65536..4 * 65536]);
        let mut one = vec![0u8; 512];
        dev.read_at(data.len() as u64 - 512, &mut one).unwrap();
        assert_eq!(one, &data[data.len() - 512..]);
        drop(dev);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lists_drives_without_administrator_rights() {
        // CI machines have at least one disk; this checks the queries do not fail or panic.
        let drives = list_drives();
        assert!(!drives.is_empty());
        assert!(drives.iter().any(|d| d.size.is_some_and(|s| s > 0)));
        assert!(free_space(&std::env::temp_dir()).unwrap() > 0);
    }
}
