//! Copy everything readable from a failing source into an image, good areas first.
//!
//! This follows GNU ddrescue's algorithm (see its manual, chapter "Algorithm"):
//!
//! 1. **Copying.** Read the untried parts in large blocks. Pass 1 goes forwards and, after an
//!    error, jumps ahead by a skip size that doubles with every error, so a bad area is left
//!    quickly. Pass 2 goes backwards and stops a block at its first error, so bad areas are
//!    delimited from both sides.
//! 2. **Trimming.** Read the edges of failed blocks one sector at a time, from the good side,
//!    until the first bad sector.
//! 3. **Sweeping.** Read the areas skipped in pass 1, without skipping.
//! 4. **Scraping.** Read what is left of the failed blocks one sector at a time.
//! 5. **Retrying.** Optionally read the bad sectors again.
//!
//! Before retrying, no sector is read more than twice: once in a large read and once alone.
//! On a dying card every extra read can be the last one, so the good data comes first and
//! time spent inside bad areas is kept short.

use crate::device::{ReadError, Sink, Source};
use crate::mapfile::{Block, Map, Phase, Status};

/// Tuning. The defaults suit SD cards and USB sticks.
#[derive(Clone, Debug)]
pub struct Options {
    /// Bytes per read while copying and sweeping.
    pub cluster: u64,
    /// Skip after the first read error in pass 1. `None`: size / 32768, at least 64 KiB.
    pub skip_initial: Option<u64>,
    /// Largest skip. `None`: 1% of the size.
    pub skip_max: Option<u64>,
    /// Passes over the bad sectors at the end.
    pub retry_passes: u32,
}

impl Default for Options {
    fn default() -> Self {
        Options { cluster: 64 * 1024, skip_initial: None, skip_max: None, retry_passes: 0 }
    }
}

/// One read the rescue made.
#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub pos: u64,
    pub len: u64,
    pub result: Result<(), ReadError>,
}

/// Whether to keep going after an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Continue,
    Stop,
}

/// Told about every read; used for progress output, saving the map and stopping.
pub trait Observer {
    fn update(&mut self, map: &Map, event: &Event) -> Control;
}

/// An observer that does nothing.
pub struct Quiet;

impl Observer for Quiet {
    fn update(&mut self, _: &Map, _: &Event) -> Control {
        Control::Continue
    }
}

impl<F: FnMut(&Map, &Event) -> Control> Observer for F {
    fn update(&mut self, map: &Map, event: &Event) -> Control {
        self(map, event)
    }
}

/// How a rescue ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every phase ran. Whatever is not finished in the map could not be read.
    Completed,
    /// The observer asked to stop. Run again with the same map to continue.
    Stopped,
    /// The device disappeared. Reconnect it and run again with the same map.
    DeviceGone,
}

#[derive(Debug)]
pub enum Error {
    /// Writing the image failed.
    Io(std::io::Error),
    /// The map does not describe a source of this size.
    SizeMismatch { map: u64, source: u64 },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "writing the image failed: {e}"),
            Error::SizeMismatch { map, source } => {
                write!(f, "the map covers {map} bytes but the source has {source} bytes")
            }
        }
    }
}

impl std::error::Error for Error {}

enum Halt {
    Stopped,
    Gone,
    Io(std::io::Error),
}

struct Engine<'a> {
    src: &'a mut dyn Source,
    sink: &'a mut dyn Sink,
    map: &'a mut Map,
    observer: &'a mut dyn Observer,
    sector: u64,
    buf: Vec<u8>,
}

/// Rescue `src` into `sink`, recording progress in `map`.
///
/// `map` can be fresh (`Map::new(src.size())`) or loaded from an earlier, interrupted run;
/// the rescue then continues where it stopped.
pub fn run(
    src: &mut dyn Source,
    sink: &mut dyn Sink,
    map: &mut Map,
    options: &Options,
    observer: &mut dyn Observer,
) -> Result<Outcome, Error> {
    if map.size() != src.size() {
        return Err(Error::SizeMismatch { map: map.size(), source: src.size() });
    }
    let sector = src.sector_size() as u64;
    let cluster = round_up(options.cluster.max(sector), sector);
    let mut engine = Engine { src, sink, map, observer, sector, buf: vec![0; cluster as usize] };
    let result = engine.all_phases(options, cluster);
    let flushed = engine.sink.flush();
    match result {
        Ok(()) => {
            flushed.map_err(Error::Io)?;
            Ok(Outcome::Completed)
        }
        Err(Halt::Stopped) => flushed.map(|_| Outcome::Stopped).map_err(Error::Io),
        Err(Halt::Gone) => flushed.map(|_| Outcome::DeviceGone).map_err(Error::Io),
        Err(Halt::Io(e)) => Err(Error::Io(e)),
    }
}

fn round_up(v: u64, to: u64) -> u64 {
    v.div_ceil(to) * to
}

impl Engine<'_> {
    fn all_phases(&mut self, options: &Options, cluster: u64) -> Result<(), Halt> {
        let size = self.map.size();
        let skip_initial = round_up(options.skip_initial.unwrap_or((size / 32_768).max(64 * 1024)), self.sector);
        let skip_max = round_up(options.skip_max.unwrap_or(size / 100).max(skip_initial), self.sector);

        // Resume where the map says the last run was.
        let start = self.map.phase;
        let resume_pass = self.map.pass;
        if start == Phase::Copying {
            if resume_pass <= 1 {
                self.begin(Phase::Copying, 1);
                self.copy_forward(cluster, skip_initial, skip_max)?;
            }
            self.begin(Phase::Copying, 2);
            self.copy_backward(cluster)?;
        }
        if start <= Phase::Trimming {
            self.begin(Phase::Trimming, 1);
            self.trim()?;
        }
        if start <= Phase::Sweeping {
            self.begin(Phase::Sweeping, 1);
            self.sweep(cluster)?;
        }
        if start <= Phase::Scraping {
            self.begin(Phase::Scraping, 1);
            self.scrape()?;
        }
        let first_retry = if start == Phase::Retrying { resume_pass } else { 1 };
        for pass in first_retry..=options.retry_passes {
            if self.map.total(Status::BadSector) == 0 {
                break;
            }
            self.begin(Phase::Retrying, pass);
            self.retry(pass % 2 == 0)?;
        }
        self.begin(Phase::Finished, 1);
        Ok(())
    }

    fn begin(&mut self, phase: Phase, pass: u32) {
        self.map.phase = phase;
        self.map.pass = pass;
    }

    /// Read `pos..pos + len`. On success the data is written and the range marked finished;
    /// on failure the range is marked `fail`.
    fn attempt(&mut self, pos: u64, len: u64, fail: Status) -> Result<bool, Halt> {
        let buf = &mut self.buf[..len as usize];
        let result = self.src.read_at(pos, buf);
        match result {
            Ok(()) => {
                self.sink.write_at(pos, buf).map_err(Halt::Io)?;
                self.map.set(pos, len, Status::Finished);
            }
            Err(ReadError::Gone) => return Err(Halt::Gone),
            Err(ReadError::Bad | ReadError::Timeout) => {
                // Never downgrade data that an earlier read already rescued.
                if !self.map.is_finished(pos, len) {
                    self.map.set(pos, len, fail);
                }
            }
        }
        self.map.current_pos = pos;
        let event = Event { pos, len, result };
        if self.observer.update(self.map, &event) == Control::Stop {
            return Err(Halt::Stopped);
        }
        Ok(result.is_ok())
    }

    fn sector_len(&self, pos: u64, end: u64) -> u64 {
        self.sector.min(end - pos)
    }

    /// Pass 1: forwards in large reads; after an error, skip ahead and double the skip.
    fn copy_forward(&mut self, cluster: u64, skip_initial: u64, skip_max: u64) -> Result<(), Halt> {
        let mut skip = skip_initial;
        let mut pos = 0;
        while let Some(b) = next_with(self.map, Status::NonTried, pos) {
            pos = b.pos;
            // Keep reads aligned to the cluster grid, so later passes line up with this one.
            let len = (cluster - pos % cluster).min(b.end() - pos);
            if self.attempt(pos, len, Status::NonTrimmed)? {
                skip = skip_initial;
                pos += len;
            } else {
                pos += len + skip;
                skip = (skip * 2).min(skip_max);
            }
        }
        Ok(())
    }

    /// Pass 2: backwards over what pass 1 skipped; stop each block at its first error.
    fn copy_backward(&mut self, cluster: u64) -> Result<(), Halt> {
        let mut before = self.map.size();
        while let Some(b) = prev_with(self.map, Status::NonTried, before) {
            let mut end = b.end();
            while end > b.pos {
                let start = (end - 1) / cluster * cluster;
                let start = start.max(b.pos);
                if !self.attempt(start, end - start, Status::NonTrimmed)? {
                    break;
                }
                end = start;
            }
            before = b.pos;
        }
        Ok(())
    }

    /// Read the edges of each failed block sector by sector, from the side next to good data.
    fn trim(&mut self) -> Result<(), Halt> {
        let size = self.map.size();
        for b in self.map.blocks_with(Status::NonTrimmed) {
            let (mut lo, mut hi) = (b.pos, b.end());
            let good_before = lo > 0 && self.map.block_at(lo - 1).is_some_and(|p| p.status == Status::Finished);
            let good_after = hi < size && self.map.block_at(hi).is_some_and(|n| n.status == Status::Finished);
            if good_before {
                while lo < hi {
                    let len = self.sector_len(lo, hi);
                    let ok = self.attempt(lo, len, Status::BadSector)?;
                    lo += len;
                    if !ok {
                        break;
                    }
                }
            }
            if good_after {
                while hi > lo {
                    let start = (hi - 1) / self.sector * self.sector;
                    let start = start.max(lo);
                    let ok = self.attempt(start, hi - start, Status::BadSector)?;
                    hi = start;
                    if !ok {
                        break;
                    }
                }
            }
            if lo < hi {
                self.map.set(lo, hi - lo, Status::NonScraped);
            }
        }
        Ok(())
    }

    /// Read the areas pass 1 skipped, in large reads, without skipping.
    fn sweep(&mut self, cluster: u64) -> Result<(), Halt> {
        for b in self.map.blocks_with(Status::NonTried) {
            let mut pos = b.pos;
            while pos < b.end() {
                let len = (cluster - pos % cluster).min(b.end() - pos);
                self.attempt(pos, len, Status::NonScraped)?;
                pos += len;
            }
        }
        Ok(())
    }

    /// Read what is left of the failed blocks, one sector at a time.
    fn scrape(&mut self) -> Result<(), Halt> {
        for b in self.map.blocks_with(Status::NonScraped) {
            self.sectors(b, false)?;
        }
        // Blocks left non-trimmed (both neighbours bad) are scraped too.
        for b in self.map.blocks_with(Status::NonTrimmed) {
            self.sectors(b, false)?;
        }
        Ok(())
    }

    /// Read the bad sectors again, alternating direction between passes.
    fn retry(&mut self, backwards: bool) -> Result<(), Halt> {
        let mut blocks = self.map.blocks_with(Status::BadSector);
        if backwards {
            blocks.reverse();
        }
        for b in blocks {
            self.sectors(b, backwards)?;
        }
        Ok(())
    }

    fn sectors(&mut self, b: Block, backwards: bool) -> Result<(), Halt> {
        let starts: Vec<u64> = (b.pos..b.end()).step_by(self.sector as usize).collect();
        let order: Box<dyn Iterator<Item = &u64>> =
            if backwards { Box::new(starts.iter().rev()) } else { Box::new(starts.iter()) };
        for &pos in order {
            let len = self.sector_len(pos, b.end());
            self.attempt(pos, len, Status::BadSector)?;
        }
        Ok(())
    }
}

/// The first block with `status` that ends after `from`, starting no earlier than `from`.
fn next_with(map: &Map, status: Status, from: u64) -> Option<Block> {
    let blocks = map.blocks();
    let i = blocks.partition_point(|b| b.end() <= from);
    blocks[i..].iter().find(|b| b.status == status).map(|b| {
        let pos = b.pos.max(from);
        Block { pos, size: b.end() - pos, status }
    })
}

/// The last block with `status` that starts before `before`, ending no later than `before`.
fn prev_with(map: &Map, status: Status, before: u64) -> Option<Block> {
    let blocks = map.blocks();
    let i = blocks.partition_point(|b| b.pos < before);
    blocks[..i].iter().rev().find(|b| b.status == status).map(|b| {
        let end = b.end().min(before);
        Block { pos: b.pos, size: end - b.pos, status }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimulatedCard;

    const SECTOR: u64 = 512;

    fn pattern(size: usize) -> Vec<u8> {
        let mut x: u32 = 0x9E37_79B9;
        (0..size)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    fn rescue(card: &mut SimulatedCard, options: &Options) -> (Vec<u8>, Map, Outcome) {
        let mut image = Vec::new();
        let mut map = Map::new(card.size());
        let outcome = run(card, &mut image, &mut map, options, &mut Quiet).unwrap();
        image.resize(card.size() as usize, 0);
        (image, map, outcome)
    }

    /// Every finished byte matches the card, and unreadable sectors are exactly the bad ones.
    fn check(card: &SimulatedCard, image: &[u8], map: &Map) {
        for b in map.blocks() {
            let range = b.pos as usize..b.end() as usize;
            match b.status {
                Status::Finished => assert_eq!(&image[range.clone()], &card.data()[range], "block {b:?}"),
                Status::BadSector => {
                    for s in (b.pos..b.end()).step_by(SECTOR as usize) {
                        assert!(card.is_bad(s / SECTOR), "sector {} marked bad but is readable", s / SECTOR);
                    }
                }
                other => panic!("block {b:?} left {other:?} after a completed rescue"),
            }
        }
    }

    #[test]
    fn copies_a_healthy_card_in_large_reads() {
        let mut card = SimulatedCard::new(pattern(4 << 20), SECTOR as u32);
        let (image, map, outcome) = rescue(&mut card, &Options::default());
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(image, card.data());
        assert_eq!(map.blocks().len(), 1);
        assert_eq!(map.phase, Phase::Finished);
        assert_eq!(card.reads, (4 << 20) / (64 * 1024));
    }

    #[test]
    fn rescues_everything_around_bad_areas_and_reads_bad_sectors_at_most_twice() {
        let mut card = SimulatedCard::new(pattern(8 << 20), SECTOR as u32)
            .bad_sectors(100, 1)
            .bad_sectors(3000, 40)
            .bad_sectors(9000, 700)
            .bad_sectors(16_383, 1); // the last sector
        let (image, map, outcome) = rescue(&mut card, &Options::default());
        assert_eq!(outcome, Outcome::Completed);
        check(&card, &image, &map);
        assert_eq!(map.total(Status::BadSector), (1 + 40 + 700 + 1) * SECTOR);
        assert!(
            card.max_attempts_on_one_sector() <= 2,
            "a sector was read {} times",
            card.max_attempts_on_one_sector()
        );
    }

    #[test]
    fn retry_passes_recover_weak_sectors() {
        let mut card = SimulatedCard::new(pattern(1 << 20), SECTOR as u32).weak_sector(77, 2).bad_sectors(500, 3);
        let (_, map, _) = rescue(&mut card, &Options::default());
        assert_eq!(map.block_at(77 * SECTOR).unwrap().status, Status::BadSector);

        let mut card = SimulatedCard::new(pattern(1 << 20), SECTOR as u32).weak_sector(77, 2).bad_sectors(500, 3);
        let (image, map, _) = rescue(&mut card, &Options { retry_passes: 2, ..Options::default() });
        assert_eq!(map.block_at(77 * SECTOR).unwrap().status, Status::Finished);
        assert_eq!(map.total(Status::BadSector), 3 * SECTOR);
        check(&card, &image, &map);
    }

    #[test]
    fn hanging_reads_are_treated_as_errors() {
        let mut card = SimulatedCard::new(pattern(2 << 20), SECTOR as u32).hanging_sectors(1000, 16);
        let (image, map, outcome) = rescue(&mut card, &Options::default());
        assert_eq!(outcome, Outcome::Completed);
        check(&card, &image, &map);
        assert_eq!(map.total(Status::BadSector), 16 * SECTOR);
        assert!(card.max_attempts_on_one_sector() <= 2);
    }

    #[test]
    fn an_interrupted_rescue_resumes_from_its_saved_map() {
        let make = || SimulatedCard::new(pattern(4 << 20), SECTOR as u32).bad_sectors(2000, 100).bad_sectors(6000, 5);
        let mut reference = make();
        let (expected_image, expected_map, _) = rescue(&mut reference, &Options::default());

        // Stop after every 7 reads, save the map as text, load it and continue.
        let mut card = make();
        let mut image = Vec::new();
        let mut map = Map::new(card.size());
        let mut runs = 0;
        loop {
            runs += 1;
            let mut reads = 0;
            let mut stop_soon = |_: &Map, _: &Event| {
                reads += 1;
                if reads == 7 { Control::Stop } else { Control::Continue }
            };
            let outcome = run(&mut card, &mut image, &mut map, &Options::default(), &mut stop_soon).unwrap();
            map = Map::parse(&map.to_text(&[])).unwrap();
            if outcome == Outcome::Completed {
                break;
            }
            assert!(runs < 10_000);
        }
        image.resize(card.size() as usize, 0);
        assert!(runs > 10);
        assert_eq!(map.blocks(), expected_map.blocks());
        assert_eq!(image, expected_image);
    }

    #[test]
    fn a_removed_device_stops_the_rescue_without_marking_anything_bad() {
        struct Unplugged {
            card: SimulatedCard,
            reads_left: u32,
        }
        impl Source for Unplugged {
            fn size(&self) -> u64 {
                self.card.size()
            }
            fn sector_size(&self) -> u32 {
                self.card.sector_size()
            }
            fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
                if self.reads_left == 0 {
                    return Err(ReadError::Gone);
                }
                self.reads_left -= 1;
                self.card.read_at(pos, buf)
            }
        }
        let mut src = Unplugged { card: SimulatedCard::new(pattern(1 << 20), SECTOR as u32), reads_left: 5 };
        let mut image = Vec::new();
        let mut map = Map::new(src.size());
        let outcome = run(&mut src, &mut image, &mut map, &Options::default(), &mut Quiet).unwrap();
        assert_eq!(outcome, Outcome::DeviceGone);
        assert_eq!(map.total(Status::Finished), 5 * 64 * 1024);
        assert_eq!(map.total(Status::BadSector) + map.total(Status::NonTrimmed), 0);
    }

    #[test]
    fn a_map_of_another_size_is_refused() {
        let mut card = SimulatedCard::new(pattern(1 << 20), SECTOR as u32);
        let mut map = Map::new(1 << 19);
        let err = run(&mut card, &mut Vec::new(), &mut map, &Options::default(), &mut Quiet).unwrap_err();
        assert!(matches!(err, Error::SizeMismatch { .. }));
    }
}
