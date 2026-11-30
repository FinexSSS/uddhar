//! Find photos and videos in a raw image by their structure.
//!
//! Cameras and phones write files to whole clusters, so a file starts at a sector boundary.
//! At each boundary the carver checks for a file header and, if one is found, walks the
//! format's structure to find where the file really ends: JPEG segments and markers, PNG
//! chunks, GIF blocks, ISO-BMFF boxes (MP4, MOV, HEIC, AVIF, 3GP, CR3) and RIFF chunks (AVI,
//! WAV, WebP). Walking the structure, instead of searching for an end marker, gets the length
//! right when a file contains other files, like the thumbnail inside a JPEG's EXIF data.
//!
//! Files are assumed to be stored in one piece. That holds for most cards, which are filled
//! in order and rarely fragmented; a fragmented file comes back with other data after the
//! first fragment.

use std::fs::File;
use std::io;

/// Where the carver reads from: an image file or bytes in memory.
pub trait ImageBytes {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Read up to `buf.len()` bytes at `pos`; fewer only at the end.
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize>;
}

impl ImageBytes for [u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        let start = (pos as usize).min(<[u8]>::len(self));
        let n = buf.len().min(<[u8]>::len(self) - start);
        buf[..n].copy_from_slice(&self[start..start + n]);
        Ok(n)
    }
}

impl ImageBytes for File {
    fn len(&self) -> u64 {
        self.metadata().map(|m| m.len()).unwrap_or(0)
    }
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_read(self, &mut buf[done..], pos + done as u64)?;
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::read_at(self, &mut buf[done..], pos + done as u64)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Jpeg,
    Png,
    Gif,
    Mp4,
    Mov,
    Heic,
    Avif,
    ThreeGp,
    M4a,
    Cr3,
    Avi,
    Wav,
    Webp,
}

impl Kind {
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Jpeg => "jpg",
            Kind::Png => "png",
            Kind::Gif => "gif",
            Kind::Mp4 => "mp4",
            Kind::Mov => "mov",
            Kind::Heic => "heic",
            Kind::Avif => "avif",
            Kind::ThreeGp => "3gp",
            Kind::M4a => "m4a",
            Kind::Cr3 => "cr3",
            Kind::Avi => "avi",
            Kind::Wav => "wav",
            Kind::Webp => "webp",
        }
    }
}

/// A file found in the image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub offset: u64,
    pub len: u64,
    pub kind: Kind,
    /// The structure ended where the format says it should. `false`: the file breaks off
    /// (damaged or cut by the end of the image) and only the part before the break is kept.
    pub complete: bool,
}

/// Limits that stop a damaged header from claiming the rest of the card.
const MAX_IMAGE: u64 = 256 << 20;
const MAX_MEDIA: u64 = 1 << 40;

/// Scan `src` for files starting at multiples of `align` bytes. `progress` is told the
/// position every 64 MiB.
pub fn scan<S: ImageBytes + ?Sized>(
    src: &S,
    align: u64,
    mut on_found: impl FnMut(Found) -> io::Result<()>,
    mut progress: impl FnMut(u64),
) -> io::Result<()> {
    let mut w = Window::new(src);
    let total = src.len();
    let mut pos = 0;
    let mut next_report = 0;
    while pos < total {
        if pos >= next_report {
            progress(pos);
            next_report = pos + (64 << 20);
        }
        if let Some(found) = identify(&mut w, pos)? {
            on_found(found)?;
            pos = (found.offset + found.len).div_ceil(align) * align;
            pos = pos.max(found.offset + align);
        } else {
            pos += align;
        }
    }
    progress(total);
    Ok(())
}

/// Scan and collect everything found.
pub fn scan_all<S: ImageBytes + ?Sized>(src: &S, align: u64) -> io::Result<Vec<Found>> {
    let mut all = Vec::new();
    scan(
        src,
        align,
        |f| {
            all.push(f);
            Ok(())
        },
        |_| {},
    )?;
    Ok(all)
}

fn identify<S: ImageBytes + ?Sized>(w: &mut Window<S>, pos: u64) -> io::Result<Option<Found>> {
    let Some(head) = w.bytes(pos, 16)? else { return Ok(None) };
    let head: [u8; 16] = head.try_into().unwrap();
    let parsed = if head[..3] == [0xFF, 0xD8, 0xFF] && head[3] >= 0xC0 {
        jpeg(w, pos)?.map(|(len, complete)| (Kind::Jpeg, len, complete))
    } else if head[..8] == *b"\x89PNG\r\n\x1a\n" {
        png(w, pos)?.map(|(len, complete)| (Kind::Png, len, complete))
    } else if &head[..6] == b"GIF87a" || &head[..6] == b"GIF89a" {
        gif(w, pos)?.map(|(len, complete)| (Kind::Gif, len, complete))
    } else if &head[4..8] == b"ftyp" {
        bmff(w, pos)?
    } else if &head[..4] == b"RIFF" {
        riff(w, pos)?
    } else {
        None
    };
    Ok(parsed.map(|(kind, len, complete)| Found { offset: pos, len, kind, complete }))
}

/// JPEG: segments with lengths, then entropy-coded data after each start-of-scan until the
/// next marker, until end-of-image. Returns `(length, complete)`.
fn jpeg<S: ImageBytes + ?Sized>(w: &mut Window<S>, start: u64) -> io::Result<Option<(u64, bool)>> {
    let mut pos = start + 2;
    let mut seen_scan = false;
    // Returned when the structure breaks: keep what was read if it got as far as image data.
    let broken = |at: u64, seen_scan: bool| if seen_scan { Some((at - start, false)) } else { None };
    loop {
        if pos - start > MAX_IMAGE {
            return Ok(broken(pos, seen_scan));
        }
        match w.byte(pos)? {
            Some(0xFF) => {}
            Some(_) => return Ok(broken(pos, seen_scan)),
            None => return Ok(broken(pos, seen_scan)),
        }
        while w.byte(pos)? == Some(0xFF) {
            pos += 1;
        }
        let Some(marker) = w.byte(pos)? else { return Ok(broken(pos, seen_scan)) };
        pos += 1;
        match marker {
            0xD9 => return Ok(if seen_scan { Some((pos - start, true)) } else { None }),
            0xD0..=0xD7 | 0x01 => continue,
            0xC0..=0xFE => {}
            _ => return Ok(broken(pos - 2, seen_scan)),
        }
        let Some(seg_len) = w.be_u16(pos)? else { return Ok(broken(pos, seen_scan)) };
        if seg_len < 2 {
            return Ok(broken(pos - 2, seen_scan));
        }
        pos += seg_len as u64;
        if marker == 0xDA {
            seen_scan = true;
            // Entropy-coded data: 0xFF is followed by 0x00 (a stuffed byte) or a restart
            // marker; anything else is the next marker.
            loop {
                match w.byte(pos)? {
                    None => return Ok(broken(pos, true)),
                    Some(0xFF) => match w.byte(pos + 1)? {
                        Some(0x00 | 0xD0..=0xD7) => pos += 2,
                        Some(_) => break,
                        None => return Ok(broken(pos, true)),
                    },
                    Some(_) => pos += 1,
                }
                if pos - start > MAX_IMAGE {
                    return Ok(broken(pos, true));
                }
            }
        }
    }
}

/// PNG: chunks (length, type, data, CRC) until IEND.
fn png<S: ImageBytes + ?Sized>(w: &mut Window<S>, start: u64) -> io::Result<Option<(u64, bool)>> {
    let mut pos = start + 8;
    let mut first = true;
    loop {
        let (Some(len), Some(kind)) = (w.be_u32(pos)?, w.array::<4>(pos + 4)?) else {
            return Ok((!first).then_some((pos - start, false)));
        };
        let valid_type = kind.iter().all(u8::is_ascii_alphabetic);
        if first && (&kind != b"IHDR" || len != 13) {
            return Ok(None);
        }
        if !valid_type || len > (1 << 31) {
            return Ok(Some((pos - start, false)));
        }
        first = false;
        pos += 12 + len as u64;
        if &kind == b"IEND" {
            let total = w.total();
            return Ok(Some((pos.min(total) - start, pos <= total)));
        }
        if pos - start > MAX_IMAGE {
            return Ok(Some((MAX_IMAGE, false)));
        }
    }
}

/// GIF: screen descriptor and colour table, then images and extensions until the trailer.
fn gif<S: ImageBytes + ?Sized>(w: &mut Window<S>, start: u64) -> io::Result<Option<(u64, bool)>> {
    let Some(flags) = w.byte(start + 10)? else { return Ok(None) };
    let mut pos = start + 13;
    if flags & 0x80 != 0 {
        pos += 3 << ((flags & 7) + 1);
    }
    let mut images = 0;
    loop {
        if pos - start > MAX_IMAGE {
            return Ok((images > 0).then_some((pos - start, false)));
        }
        match w.byte(pos)? {
            Some(0x3B) => return Ok((images > 0).then_some((pos + 1 - start, true))),
            Some(0x21) => {
                pos += 2;
                match skip_sub_blocks(w, pos)? {
                    Some(p) => pos = p,
                    None => return Ok((images > 0).then_some((pos - start, false))),
                }
            }
            Some(0x2C) => {
                let Some(local) = w.byte(pos + 9)? else { return Ok((images > 0).then_some((pos - start, false))) };
                pos += 10;
                if local & 0x80 != 0 {
                    pos += 3 << ((local & 7) + 1);
                }
                pos += 1; // LZW minimum code size
                match skip_sub_blocks(w, pos)? {
                    Some(p) => pos = p,
                    None => return Ok((images > 0).then_some((pos - start, false))),
                }
                images += 1;
            }
            _ => return Ok((images > 0).then_some((pos - start, false))),
        }
    }
}

fn skip_sub_blocks<S: ImageBytes + ?Sized>(w: &mut Window<S>, mut pos: u64) -> io::Result<Option<u64>> {
    loop {
        let Some(n) = w.byte(pos)? else { return Ok(None) };
        pos += 1 + n as u64;
        if n == 0 {
            return Ok(Some(pos));
        }
    }
}

/// Top-level boxes that appear in MP4, MOV, HEIC and related files.
const TOP_LEVEL_BOXES: &[&[u8; 4]] = &[
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"uuid", b"meta", b"moof", b"mfra", b"styp", b"sidx",
    b"ssix", b"pdin", b"udta", b"prft", b"emsg", b"meco", b"pnot", b"junk",
];

/// ISO base media (MP4, MOV, HEIC, ...): a chain of top-level boxes, each with its size.
fn bmff<S: ImageBytes + ?Sized>(w: &mut Window<S>, start: u64) -> io::Result<Option<(Kind, u64, bool)>> {
    let Some(ftyp_size) = w.be_u32(start)? else { return Ok(None) };
    if !(16..=4096).contains(&ftyp_size) {
        return Ok(None);
    }
    let Some(brand) = w.array::<4>(start + 8)? else { return Ok(None) };
    let kind = match &brand {
        b"qt  " => Kind::Mov,
        b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"mif1" | b"msf1" => Kind::Heic,
        b"avif" | b"avis" => Kind::Avif,
        b"3gp4" | b"3gp5" | b"3gp6" | b"3g2a" => Kind::ThreeGp,
        b"M4A " => Kind::M4a,
        b"crx " => Kind::Cr3,
        _ => Kind::Mp4,
    };
    let total = w.total();
    let mut pos = start;
    let (mut has_media, mut has_index) = (false, false);
    while let (Some(size32), Some(kind4)) = (w.be_u32(pos)?, w.array::<4>(pos + 4)?) {
        if !TOP_LEVEL_BOXES.contains(&&kind4) {
            break;
        }
        let size = match size32 {
            1 => match w.be_u64(pos + 8)? {
                Some(s) => s,
                None => break,
            },
            // Size 0: the box runs to the end of the file, which we cannot know here.
            0 => total - pos,
            s => s as u64,
        };
        if size < 8 {
            break;
        }
        match &kind4 {
            b"mdat" => has_media = true,
            b"moov" | b"meta" | b"moof" => has_index = true,
            _ => {}
        }
        pos += size;
        if pos >= total || pos - start > MAX_MEDIA {
            break;
        }
    }
    if !(has_media || has_index) {
        return Ok(None);
    }
    let len = pos.min(total) - start;
    let complete = pos <= total && has_media && has_index;
    Ok(Some((kind, len, complete)))
}

/// RIFF (AVI, WAV, WebP): one chunk with its size; large AVIs continue in AVIX chunks.
fn riff<S: ImageBytes + ?Sized>(w: &mut Window<S>, start: u64) -> io::Result<Option<(Kind, u64, bool)>> {
    let (Some(size), Some(form)) = (w.le_u32(start + 4)?, w.array::<4>(start + 8)?) else { return Ok(None) };
    let kind = match &form {
        b"AVI " => Kind::Avi,
        b"WAVE" => Kind::Wav,
        b"WEBP" => Kind::Webp,
        _ => return Ok(None),
    };
    if size < 12 {
        return Ok(None);
    }
    let mut end = start + 8 + size as u64 + (size & 1) as u64;
    if kind == Kind::Avi {
        while let (Some(b"RIFF"), Some(next), Some(b"AVIX")) =
            (w.array::<4>(end)?.as_ref(), w.le_u32(end + 4)?, w.array::<4>(end + 8)?.as_ref())
        {
            end += 8 + next as u64 + (next & 1) as u64;
        }
    }
    let total = w.total();
    Ok(Some((kind, end.min(total) - start, end <= total)))
}

/// A read-ahead window over the image, so parsers can ask for single bytes cheaply.
struct Window<'a, S: ?Sized> {
    src: &'a S,
    total: u64,
    start: u64,
    data: Vec<u8>,
}

const WINDOW: usize = 1 << 20;

impl<'a, S: ImageBytes + ?Sized> Window<'a, S> {
    fn new(src: &'a S) -> Self {
        Window { src, total: src.len(), start: 0, data: Vec::new() }
    }

    fn total(&self) -> u64 {
        self.total
    }

    /// `n` bytes at `pos`, or `None` past the end of the image.
    fn bytes(&mut self, pos: u64, n: usize) -> io::Result<Option<&[u8]>> {
        if pos + n as u64 > self.total {
            return Ok(None);
        }
        let end = self.start + self.data.len() as u64;
        if pos < self.start || pos + n as u64 > end {
            self.data.resize(WINDOW.max(n), 0);
            let got = self.src.read_at(pos, &mut self.data)?;
            self.data.truncate(got);
            self.start = pos;
            if got < n {
                return Ok(None);
            }
        }
        let i = (pos - self.start) as usize;
        Ok(Some(&self.data[i..i + n]))
    }

    fn byte(&mut self, pos: u64) -> io::Result<Option<u8>> {
        Ok(self.bytes(pos, 1)?.map(|b| b[0]))
    }

    fn array<const N: usize>(&mut self, pos: u64) -> io::Result<Option<[u8; N]>> {
        Ok(self.bytes(pos, N)?.map(|b| b.try_into().unwrap()))
    }

    fn be_u16(&mut self, pos: u64) -> io::Result<Option<u16>> {
        Ok(self.array(pos)?.map(u16::from_be_bytes))
    }

    fn be_u32(&mut self, pos: u64) -> io::Result<Option<u32>> {
        Ok(self.array(pos)?.map(u32::from_be_bytes))
    }

    fn be_u64(&mut self, pos: u64) -> io::Result<Option<u64>> {
        Ok(self.array(pos)?.map(u64::from_be_bytes))
    }

    fn le_u32(&mut self, pos: u64) -> io::Result<Option<u32>> {
        Ok(self.array(pos)?.map(u32::from_le_bytes))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn jpeg_photo(width: u16, height: u16, seed: u8, thumbnail: Option<&[u8]>) -> Vec<u8> {
        let pixels: Vec<u8> = (0..width as usize * height as usize * 3)
            .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 13) as u8 ^ seed)
            .collect();
        let mut out = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut out, 85);
        if let Some(thumb) = thumbnail {
            // An EXIF-like APP1 segment that carries a whole JPEG, end marker included.
            let mut app1 = b"Exif\0\0".to_vec();
            app1.extend_from_slice(thumb);
            enc.add_app_segment(1, &app1).unwrap();
        }
        enc.encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    pub fn png_image(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, width, height);
            enc.set_color(png::ColorType::Rgb);
            let mut writer = enc.write_header().unwrap();
            let data: Vec<u8> = (0..width * height * 3).map(|i| (i * 7 % 251) as u8).collect();
            writer.write_image_data(&data).unwrap();
        }
        out
    }

    pub fn gif_image() -> Vec<u8> {
        let mut g = b"GIF89a".to_vec();
        g.extend_from_slice(&[2, 0, 2, 0, 0x80, 0, 0]); // 2x2, global table of 2 colours
        g.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        g.extend_from_slice(&[0x21, 0xF9, 4, 0, 0, 0, 0, 0]); // graphic control extension
        g.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0]); // image descriptor
        g.extend_from_slice(&[2, 2, 0x44, 0x01, 0]); // LZW data
        g.push(0x3B);
        g
    }

    pub fn mp4_video(brand: &[u8; 4], media: usize) -> Vec<u8> {
        let mut v = Vec::new();
        let boxed = |kind: &[u8; 4], body: &[u8]| {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(body);
            b
        };
        let mut ftyp = brand.to_vec();
        ftyp.extend_from_slice(&[0, 0, 2, 0]);
        ftyp.extend_from_slice(b"isomiso2mp41");
        v.extend(boxed(b"ftyp", &ftyp));
        v.extend(boxed(b"mdat", &vec![0x5A; media]));
        v.extend(boxed(b"moov", &boxed(b"mvhd", &[0; 100])));
        v
    }

    pub fn webp_image() -> Vec<u8> {
        let payload = [0x2F, 0, 0, 0, 0x10, 0x07, 0x10, 0x11, 0x11, 0x88, 0x88, 0xFE, 0x07, 0x00];
        let mut chunk = b"VP8L".to_vec();
        chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&payload);
        let mut w = b"RIFF".to_vec();
        w.extend_from_slice(&((chunk.len() + 4) as u32).to_le_bytes());
        w.extend_from_slice(b"WEBP");
        w.extend_from_slice(&chunk);
        w
    }

    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 3) as u8
            })
            .collect()
    }

    /// Lay files out at sector boundaries with noise between them, like a used card.
    pub fn card_with(files: &[Vec<u8>]) -> (Vec<u8>, Vec<u64>) {
        let mut card = noise(64 * 512, 1);
        let mut offsets = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let at = card.len().div_ceil(512) * 512;
            card.resize(at, 0);
            offsets.push(at as u64);
            card.extend_from_slice(f);
            card.extend(noise(512 * (3 + i % 5) + 77, i as u32 + 2));
        }
        card.resize(card.len().div_ceil(512) * 512, 0);
        (card, offsets)
    }

    #[test]
    fn finds_each_format_with_its_exact_length() {
        let files = vec![
            jpeg_photo(64, 48, 1, None),
            png_image(40, 30),
            gif_image(),
            mp4_video(b"isom", 5000),
            mp4_video(b"qt  ", 3000),
            mp4_video(b"heic", 700),
            webp_image(),
        ];
        let (card, offsets) = card_with(&files);
        let found = scan_all(card.as_slice(), 512).unwrap();
        let kinds: Vec<Kind> = found.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, vec![Kind::Jpeg, Kind::Png, Kind::Gif, Kind::Mp4, Kind::Mov, Kind::Heic, Kind::Webp]);
        for ((f, file), &at) in found.iter().zip(&files).zip(&offsets) {
            assert_eq!(f.offset, at, "{:?}", f.kind);
            assert_eq!(f.len, file.len() as u64, "{:?}", f.kind);
            assert!(f.complete, "{:?}", f.kind);
            assert_eq!(&card[at as usize..(at + f.len) as usize], file.as_slice());
        }
    }

    #[test]
    fn the_thumbnail_inside_a_jpeg_does_not_end_it_early() {
        let thumb = jpeg_photo(16, 16, 9, None);
        let photo = jpeg_photo(120, 90, 3, Some(&thumb));
        let (card, offsets) = card_with(std::slice::from_ref(&photo));
        let found = scan_all(card.as_slice(), 512).unwrap();
        assert_eq!(found.len(), 1, "the thumbnail is part of the photo, not a separate file");
        assert_eq!(found[0].offset, offsets[0]);
        assert_eq!(found[0].len, photo.len() as u64);
    }

    #[test]
    fn a_photo_with_an_unreadable_sector_is_still_recovered_whole() {
        let photo = jpeg_photo(200, 150, 5, None);
        let (mut card, offsets) = card_with(std::slice::from_ref(&photo));
        // The rescue writes zeros where a sector could not be read.
        let hole = offsets[0] as usize + photo.len() / 512 / 2 * 512;
        card[hole..hole + 512].fill(0);
        let found = scan_all(card.as_slice(), 512).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].len, photo.len() as u64);
        assert!(found[0].complete);
    }

    #[test]
    fn a_file_cut_off_by_the_end_of_the_image_is_kept_and_marked_incomplete() {
        let photo = jpeg_photo(200, 150, 6, None);
        let (card, offsets) = card_with(std::slice::from_ref(&photo));
        let cut = offsets[0] as usize + photo.len() * 2 / 3;
        let found = scan_all(&card[..cut], 512).unwrap();
        assert_eq!(found.len(), 1);
        assert!(!found[0].complete);
        assert_eq!(found[0].offset + found[0].len, cut as u64);
    }

    #[test]
    fn random_data_produces_no_files() {
        let card = noise(16 << 20, 42);
        assert!(scan_all(card.as_slice(), 512).unwrap().is_empty());
    }

    #[test]
    fn a_large_avi_continues_into_its_avix_chunks() {
        let mut avi = b"RIFF".to_vec();
        avi.extend_from_slice(&1000u32.to_le_bytes());
        avi.extend_from_slice(b"AVI ");
        avi.extend_from_slice(&[7; 996]);
        avi.extend_from_slice(b"RIFF");
        avi.extend_from_slice(&600u32.to_le_bytes());
        avi.extend_from_slice(b"AVIX");
        avi.extend_from_slice(&[8; 596]);
        let (card, _) = card_with(std::slice::from_ref(&avi));
        let found = scan_all(card.as_slice(), 512).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, Kind::Avi);
        assert_eq!(found[0].len, avi.len() as u64);
    }
}
