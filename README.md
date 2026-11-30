# uddhar (উদ্ধার)

Rescue photos and videos from a failing SD card or USB drive. A Windows command-line tool in
Rust. *Uddhar* is Bangla for "rescue".

It works in two steps:

1. **Image the card.** Everything readable is copied into an image file, good areas first,
   using GNU ddrescue's algorithm. The card is only ever read. Progress is kept in a
   ddrescue-compatible map, so a rescue can be stopped and continued, and the map opens in
   `ddrescueview`.
2. **Recover the files.** Photos and videos are found in the image by their structure, without
   needing the card's file system, which is often the first thing to break. A report says
   which recovered files include sectors that could not be read.

![The uddhar app rescuing a simulated failing card: a block map fills green as sectors are read, red where they cannot be](docs/app-rescue.png)

*The desktop app halfway through a rescue: green is read, amber failed in a large read and
waits to be read sector by sector, red is unreadable. Screenshot taken by CI on a Windows
runner, rescuing a simulated card.*

## Results on a simulated failing card

The same worn card rescued four ways. It is 93 MB with 234 JPEG photos and 6 MP4 videos laid
out the way a camera writes them, then damaged: 4.85% of sectors unreadable (a 4 MiB dead zone
plus 61 scattered bad areas), 30 sectors that only read on a second or third try, and a spot
where reads hang.

| Method | Data rescued | Photos intact / damaged / lost | Videos intact / damaged / lost | 99% of its data after | Finished after | Reads of bad sectors |
| --- | ---: | :---: | :---: | ---: | ---: | ---: |
| Copy that stops at the first error | 1.63% | 2 / 0 / 232 | 0 / 0 / 6 | 0 s | 0 s | 8 |
| Copy that retries every bad sector 3 times | 95.15% | 196 / 21 / 17 | 0 / 6 / 0 | 3 h 0 min | 3 h 0 min | 35,068 |
| **uddhar** | 95.14% | 195 / 22 / 17 | 0 / 6 / 0 | **1 min 43 s** | 1 h 1 min | **17,534** |
| uddhar, 1 retry pass | 95.15% | 196 / 21 / 17 | 0 / 6 / 0 | 1 min 43 s | 2 h 0 min | 26,301 |

- A plain copy gives up at the first bad sector, which on this card comes after 1.6% of it.
- Retrying every bad sector ends with the same data as uddhar, but it reaches the photos behind
  the dead zone only after grinding through it: 3 hours before 99% of its data is safe.
  uddhar has 99% of its final result after 1 min 43 s. A dying card can stop working at any
  moment, so the order matters as much as the total.
- uddhar reads each bad sector at most twice (once in a large read, once on its own) before
  any retry pass; the retrying copy reads each one four times. Every read of a bad area wears
  the card further.
- "Damaged" files were found but include unreadable sectors; they usually open with a grey or
  garbled band. "Lost" files had their header in an unreadable area.

Times come from a model of a cheap card in a USB reader: 20 MB/s for good data, 0.4 s for a
read that hits a bad sector, 5 s for a read that hangs until it is cancelled
([`src/sim.rs`](src/sim.rs)). Run it yourself with
`cargo run --release --example failing_card`; CI runs it on every push and prints the table in
the job summary.

## Use

### Desktop app

`uddhar-app.exe` does the whole rescue in one window, for people who would rather not use a
terminal:

1. **Choose the card.** Cards and USB drives are listed with their size, bus and drive letters;
   other disks are hidden unless you ask for them.
2. **Choose a folder** on another drive. The app shows how much space the copy needs and how much
   is free, and refuses the card itself.
3. **Start.** A block map fills in as the card is read, with what has been rescued, what is
   unreadable and the current phase. Stop at any time and start again to continue.
4. When the imaging ends, the app looks for photos and videos and opens the folder with them.

Windows asks for administrator rights when it starts, because reading a disk directly needs
them. `uddhar-app.exe --demo` (or the button on the first screen) rescues a simulated failing
card instead, to see how it works without one.

| Choose | Finished |
| --- | --- |
| ![The first screen: choose the card and the folder](docs/app-choose.png) | ![A finished rescue of the simulated card](docs/app-done.png) |

### Command line

Find the card (example output):

```
> uddhar list
drive                  size  bus      model                        volumes
PhysicalDrive0       512.1 GB  NVMe     Samsung SSD 980              C:
PhysicalDrive2        31.9 GB  USB      Generic STORAGE DEVICE       E: (CANON)  <- card or USB drive
```

Rescue it, from an **administrator** terminal (reading a drive directly needs it), into a
folder on another drive with enough free space for the whole card:

```
> uddhar rescue E: D:\rescue
```

`D:\rescue` then holds:

- `card.img`: everything that could be read, with zeros where sectors could not
- `card.map`: what was read and what failed, in ddrescue's format
- `recovered\jpg`, `recovered\mp4`, …: the files found, named by their position on the card
- `recovered\report.csv`: each file's type, size, position, whether it is complete, and how
  many of its bytes were unreadable

Ctrl-C stops safely at any point. Run the same command again to continue where it left off.
If the card stops responding or is pulled out, uddhar stops and says so; reconnect it and run
the command again.

The steps can also be run on their own:

```
uddhar image E: D:\rescue\card.img     # image only; the map goes next to the image
uddhar carve D:\rescue\card.img D:\rescue\files
```

Options: `--retries N` for extra passes over bad sectors at the end (default 1), `--timeout S`
for how long a read may hang before it is cancelled (default 10 s), `--map FILE`.

On Linux, pass the device (`uddhar rescue /dev/sdb ~/rescue`); `list` is Windows-only.

### While the card is being rescued

- If Windows offers to format or repair the card, say **no**. Formatting and `chkdsk` write to
  the card.
- Do not open the card in Explorer or other programs until the rescue is done.
- Save the image to a different drive. uddhar refuses to write it onto the card being rescued,
  and refuses to overwrite an existing image that has no map.

## How it works

**Imaging** ([`src/rescue.rs`](src/rescue.rs)) follows the phases in
[ddrescue's manual](https://www.gnu.org/software/ddrescue/manual/ddrescue_manual.html#Algorithm):

1. *Copying*: read the card in 64 KiB blocks. After an error, jump ahead, doubling the jump with
   each further error, so bad areas are left quickly. Then a backwards pass reads what was
   skipped until it meets the bad area from the other side.
2. *Trimming*: read the edges of each failed block one sector at a time, from the good side.
3. *Sweeping*: read the areas skipped in pass 1.
4. *Scraping*: read what is left, one sector at a time.
5. *Retrying*: read the bad sectors again (`--retries`).

The map ([`src/mapfile.rs`](src/mapfile.rs)) is written every 5 seconds, atomically (to a
temporary file, then renamed), so a crash or power cut never leaves a broken map.

**Reading the card** ([`src/windows.rs`](src/windows.rs)) uses unbuffered, overlapped reads on
`\\.\PhysicalDriveN`, opened for reading only. Each read gets a deadline: a failing card can
stop answering mid-read, and without a deadline the whole program would hang. When the
deadline passes, the read is cancelled (`CancelIoEx`) and counted as an error. If the driver
will not cancel it either, the device is treated as gone and the rescue stops with its map
saved; the memory of that read is deliberately leaked, because the driver may still write
into it.

**Carving** ([`src/carve.rs`](src/carve.rs)) checks every sector boundary for a file header and
then walks the format's structure to find where the file really ends: JPEG segments and
markers, PNG chunks, GIF blocks, ISO-BMFF boxes (MP4, MOV, HEIC, AVIF, 3GP, Canon CR3) and RIFF
chunks (AVI including OpenDML AVIX parts, WAV, WebP). Walking the structure, instead of
searching for an end marker, keeps a JPEG whole when its EXIF data holds a thumbnail with its
own end marker.

## Limits

- Files are assumed to be stored in one piece. Cameras fill cards in order, so this usually
  holds; a fragmented file comes back with unrelated data after its first part.
- Formats not listed above (for example Nikon NEF or Sony ARW raw files) are not carved yet.
- Data that was overwritten, or erased by the card itself after a delete, cannot come back.
- A card that is not detected at all usually has a dead controller and needs a recovery lab.
- Tested in CI on Windows and Linux with simulated failing cards and image files, and with the
  real raw-read code path on Windows; CI also runs the desktop app and screenshots it. It has not
  yet been tested on a physically failing card.

## Build

Needs Rust 1.85 or newer.

```
cargo build --release                # target/release/uddhar.exe (command line)
cargo build --release -p uddhar-gui  # target/release/uddhar-app.exe (desktop app, Windows)
cargo test
cargo run --release --example failing_card
```
