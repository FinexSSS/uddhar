//! A simulated failing card, for tests and for measuring the rescue without real hardware.
//!
//! It fails the way worn flash does: some sectors never read, some read only after a few
//! tries, and reads that touch a bad sector are slow because the card retries internally
//! before giving up. Every read is counted, so a rescue can be judged on how much it wore
//! the card and how long it would have taken, not only on what it recovered.

use std::collections::HashMap;
use std::time::Duration;

use crate::device::{ReadError, Source};

/// Simulated cost of reads, roughly like a cheap SD card in a USB reader.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Fixed cost of any read command.
    pub per_read: Duration,
    /// Transfer rate for good data, bytes per second.
    pub bytes_per_sec: u64,
    /// Extra time a read spends when it hits a bad sector before the card reports failure.
    pub per_error: Duration,
    /// How long a hanging read blocks before the caller's timeout cancels it.
    pub hang: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            per_read: Duration::from_micros(500),
            bytes_per_sec: 20_000_000,
            per_error: Duration::from_millis(400),
            hang: Duration::from_secs(5),
        }
    }
}

pub struct SimulatedCard {
    data: Vec<u8>,
    sector: u32,
    /// Sectors that always fail.
    bad: Vec<(u64, u64)>,
    /// Sectors that fail this many more times, then read.
    weak: HashMap<u64, u32>,
    /// Sectors where a read hangs instead of failing.
    hanging: Vec<(u64, u64)>,
    /// Reads attempted on each sector so far.
    attempts: HashMap<u64, u32>,
    timing: Timing,
    pub elapsed: Duration,
    pub reads: u64,
    pub failed_reads: u64,
}

impl SimulatedCard {
    pub fn new(data: Vec<u8>, sector: u32) -> Self {
        assert!(data.len() % sector as usize == 0, "card size must be whole sectors");
        SimulatedCard {
            data,
            sector,
            bad: Vec::new(),
            weak: HashMap::new(),
            hanging: Vec::new(),
            attempts: HashMap::new(),
            timing: Timing::default(),
            elapsed: Duration::ZERO,
            reads: 0,
            failed_reads: 0,
        }
    }

    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    /// Sectors `first..first + count` never read.
    pub fn bad_sectors(mut self, first: u64, count: u64) -> Self {
        self.bad.push((first, first + count));
        self
    }

    /// Sector `s` fails `times` times, then reads normally.
    pub fn weak_sector(mut self, s: u64, times: u32) -> Self {
        self.weak.insert(s, times);
        self
    }

    /// Reads touching sectors `first..first + count` hang until the caller gives up.
    pub fn hanging_sectors(mut self, first: u64, count: u64) -> Self {
        self.hanging.push((first, first + count));
        self
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Whether sector `s` can never be read.
    pub fn is_bad(&self, s: u64) -> bool {
        self.bad.iter().chain(&self.hanging).any(|&(a, b)| (a..b).contains(&s))
    }

    /// The most times any single sector was read.
    pub fn max_attempts_on_one_sector(&self) -> u32 {
        self.attempts.values().copied().max().unwrap_or(0)
    }

    /// Reads attempted on sectors that can never be read.
    pub fn attempts_on_bad_sectors(&self) -> u64 {
        self.attempts.iter().filter(|(s, _)| self.is_bad(**s)).map(|(_, &n)| n as u64).sum()
    }
}

impl Source for SimulatedCard {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let sector = self.sector as u64;
        let first = pos / sector;
        let last = (pos + buf.len() as u64).div_ceil(sector);
        self.reads += 1;
        self.elapsed += self.timing.per_read;

        for s in first..last {
            *self.attempts.entry(s).or_default() += 1;
        }
        let hangs = (first..last).any(|s| self.hanging.iter().any(|&(a, b)| (a..b).contains(&s)));
        let bad = (first..last).any(|s| self.bad.iter().any(|&(a, b)| (a..b).contains(&s)));
        let mut weak = false;
        for s in first..last {
            if let Some(left) = self.weak.get_mut(&s) {
                if *left > 0 {
                    *left -= 1;
                    weak = true;
                }
            }
        }

        if hangs {
            self.failed_reads += 1;
            self.elapsed += self.timing.hang;
            return Err(ReadError::Timeout);
        }
        if bad || weak {
            self.failed_reads += 1;
            self.elapsed += self.timing.per_error;
            return Err(ReadError::Bad);
        }
        let start = pos as usize;
        buf.copy_from_slice(&self.data[start..start + buf.len()]);
        self.elapsed += Duration::from_secs_f64(buf.len() as f64 / self.timing.bytes_per_sec as f64);
        Ok(())
    }
}
