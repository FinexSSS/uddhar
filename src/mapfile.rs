//! The rescue map: which parts of the source have been read, which failed and how.
//!
//! The text format is GNU ddrescue's mapfile, so a map written here can be opened by
//! `ddrescue`, `ddrescuelog` and `ddrescueview`, and a ddrescue map can be resumed here.

use std::fmt::Write as _;

use anyhow::{Context, Result, bail};

/// State of one block of the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// Not read yet.
    NonTried,
    /// A large read covering this block failed; its edges have not been read sector by sector.
    NonTrimmed,
    /// Edges trimmed; the middle still has to be read sector by sector.
    NonScraped,
    /// Read sector by sector and failed.
    BadSector,
    /// Read successfully.
    Finished,
}

impl Status {
    pub fn to_char(self) -> char {
        match self {
            Status::NonTried => '?',
            Status::NonTrimmed => '*',
            Status::NonScraped => '/',
            Status::BadSector => '-',
            Status::Finished => '+',
        }
    }

    fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => Status::NonTried,
            '*' => Status::NonTrimmed,
            '/' => Status::NonScraped,
            '-' => Status::BadSector,
            '+' => Status::Finished,
            _ => return None,
        })
    }
}

/// What the rescue was doing when the map was saved.
/// Phases run in this order, so they compare by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    Copying,
    Trimming,
    Sweeping,
    Scraping,
    Retrying,
    Finished,
}

impl Phase {
    pub fn to_char(self) -> char {
        match self {
            Phase::Copying => '?',
            Phase::Trimming => '*',
            Phase::Sweeping => '%',
            Phase::Scraping => '/',
            Phase::Retrying => '-',
            Phase::Finished => '+',
        }
    }

    fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => Phase::Copying,
            '*' => Phase::Trimming,
            '%' => Phase::Sweeping,
            '/' => Phase::Scraping,
            '-' => Phase::Retrying,
            '+' => Phase::Finished,
            // Fill and generate modes are ddrescue-only; treat them as a fresh start.
            'F' | 'G' => Phase::Copying,
            _ => return None,
        })
    }

    pub fn describe(self) -> &'static str {
        match self {
            Phase::Copying => "Copying non-tried blocks",
            Phase::Trimming => "Trimming failed blocks",
            Phase::Sweeping => "Sweeping skipped blocks",
            Phase::Scraping => "Scraping failed blocks",
            Phase::Retrying => "Retrying bad sectors",
            Phase::Finished => "Finished",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub pos: u64,
    pub size: u64,
    pub status: Status,
}

impl Block {
    pub fn end(&self) -> u64 {
        self.pos + self.size
    }
}

/// A list of contiguous, non-overlapping blocks covering `0..size`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Map {
    pub current_pos: u64,
    pub phase: Phase,
    pub pass: u32,
    blocks: Vec<Block>,
}

impl Map {
    /// A map of `size` bytes, all non-tried.
    pub fn new(size: u64) -> Self {
        let blocks = if size == 0 { Vec::new() } else { vec![Block { pos: 0, size, status: Status::NonTried }] };
        Map { current_pos: 0, phase: Phase::Copying, pass: 1, blocks }
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub fn size(&self) -> u64 {
        self.blocks.last().map_or(0, Block::end)
    }

    /// Total bytes in blocks with this status.
    pub fn total(&self, status: Status) -> u64 {
        self.blocks.iter().filter(|b| b.status == status).map(|b| b.size).sum()
    }

    /// Number of separate blocks with this status.
    pub fn count(&self, status: Status) -> usize {
        self.blocks.iter().filter(|b| b.status == status).count()
    }

    /// Index of the block containing `pos`.
    fn index_of(&self, pos: u64) -> Option<usize> {
        let i = self.blocks.partition_point(|b| b.end() <= pos);
        (i < self.blocks.len() && self.blocks[i].pos <= pos).then_some(i)
    }

    /// The block containing `pos`.
    pub fn block_at(&self, pos: u64) -> Option<Block> {
        self.index_of(pos).map(|i| self.blocks[i])
    }

    /// Status of every byte in `pos..pos + size` is `Finished`.
    pub fn is_finished(&self, pos: u64, size: u64) -> bool {
        self.statuses_in(pos, size).all(|s| s == Status::Finished)
    }

    /// Bytes in `pos..pos + size` that were not read successfully.
    pub fn unfinished_in(&self, pos: u64, size: u64) -> u64 {
        let end = (pos + size).min(self.size());
        let start = self.index_of(pos).unwrap_or(self.blocks.len());
        self.blocks[start..]
            .iter()
            .take_while(|b| b.pos < end)
            .filter(|b| b.status != Status::Finished)
            .map(|b| b.end().min(end) - b.pos.max(pos))
            .sum()
    }

    /// The statuses of the blocks overlapping `pos..pos + size`.
    pub fn statuses_in(&self, pos: u64, size: u64) -> impl Iterator<Item = Status> + '_ {
        let end = (pos + size).min(self.size());
        let start = self.index_of(pos).unwrap_or(self.blocks.len());
        self.blocks[start..].iter().take_while(move |b| b.pos < end).map(|b| b.status)
    }

    /// Mark `pos..pos + size` with `status`, splitting and merging blocks as needed.
    pub fn set(&mut self, pos: u64, size: u64, status: Status) {
        let end = (pos + size).min(self.size());
        if pos >= end {
            return;
        }
        let first = self.index_of(pos).expect("pos inside the map");
        let last = self.index_of(end - 1).expect("end inside the map");

        let mut replacement = Vec::with_capacity(3);
        let head = self.blocks[first];
        if head.pos < pos {
            replacement.push(Block { pos: head.pos, size: pos - head.pos, status: head.status });
        }
        replacement.push(Block { pos, size: end - pos, status });
        let tail = self.blocks[last];
        if tail.end() > end {
            replacement.push(Block { pos: end, size: tail.end() - end, status: tail.status });
        }
        self.blocks.splice(first..=last, replacement);

        // Merge with neighbours of the same status, around the changed range only.
        let lo = first.saturating_sub(1);
        let hi = (first + 3).min(self.blocks.len());
        let mut merged: Vec<Block> = Vec::with_capacity(hi - lo);
        for b in self.blocks.drain(lo..hi) {
            match merged.last_mut() {
                Some(prev) if prev.status == b.status => prev.size += b.size,
                _ => merged.push(b),
            }
        }
        self.blocks.splice(lo..lo, merged);
    }

    /// The map squeezed into `cells` equal parts, each showing the worst status inside it (bad,
    /// then failed but not finished, then not tried, then read). For drawing a block map.
    pub fn overview(&self, cells: usize) -> Vec<Status> {
        let rank = |s: Status| match s {
            Status::Finished => 0,
            Status::NonTried => 1,
            Status::NonTrimmed | Status::NonScraped => 2,
            Status::BadSector => 3,
        };
        let size = self.size();
        let mut out = vec![Status::Finished; cells];
        if size == 0 || cells == 0 {
            return out;
        }
        let cell_of = |pos: u64| ((pos as u128 * cells as u128) / size as u128) as usize;
        for b in &self.blocks {
            if b.status == Status::Finished {
                continue;
            }
            for slot in &mut out[cell_of(b.pos)..=cell_of(b.end() - 1)] {
                if rank(b.status) > rank(*slot) {
                    *slot = b.status;
                }
            }
        }
        out
    }

    /// Blocks with `status`, in order. A snapshot: changing the map does not affect it.
    pub fn blocks_with(&self, status: Status) -> Vec<Block> {
        self.blocks.iter().copied().filter(|b| b.status == status).collect()
    }

    /// Parse a ddrescue mapfile.
    pub fn parse(text: &str) -> Result<Map> {
        let mut lines =
            text.lines().enumerate().map(|(i, l)| (i + 1, strip_comment(l).trim())).filter(|(_, l)| !l.is_empty());

        let (n, status_line) = lines.next().context("the mapfile has no status line")?;
        let fields: Vec<&str> = status_line.split_whitespace().collect();
        if fields.len() < 2 {
            bail!("line {n}: expected 'position status [pass]'");
        }
        let current_pos = parse_int(fields[0]).with_context(|| format!("line {n}: bad position"))?;
        let phase = single_char(fields[1])
            .and_then(Phase::from_char)
            .with_context(|| format!("line {n}: unknown status '{}'", fields[1]))?;
        let pass = match fields.get(2) {
            Some(p) => p.parse().with_context(|| format!("line {n}: bad pass number"))?,
            None => 1,
        };

        let mut blocks: Vec<Block> = Vec::new();
        for (n, line) in lines {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() != 3 {
                bail!("line {n}: expected 'position size status'");
            }
            let pos = parse_int(f[0]).with_context(|| format!("line {n}: bad position"))?;
            let size = parse_int(f[1]).with_context(|| format!("line {n}: bad size"))?;
            let status = single_char(f[2])
                .and_then(Status::from_char)
                .with_context(|| format!("line {n}: unknown block status '{}'", f[2]))?;
            let expected = blocks.last().map_or(0, Block::end);
            if pos != expected {
                bail!("line {n}: blocks must be contiguous (expected position {expected:#x})");
            }
            if size == 0 {
                continue;
            }
            match blocks.last_mut() {
                Some(prev) if prev.status == status => prev.size += size,
                _ => blocks.push(Block { pos, size, status }),
            }
        }
        Ok(Map { current_pos, phase, pass, blocks })
    }

    /// Write the map in ddrescue's format, with `comments` as heading lines.
    pub fn to_text(&self, comments: &[String]) -> String {
        let mut out = String::new();
        for c in comments {
            let _ = writeln!(out, "# {c}");
        }
        let _ = writeln!(out, "# current_pos  current_status  current_pass");
        let _ = writeln!(out, "0x{:08X}     {}               {}", self.current_pos, self.phase.to_char(), self.pass);
        let _ = writeln!(out, "#      pos        size  status");
        for b in &self.blocks {
            let _ = writeln!(out, "0x{:08X}  0x{:08X}  {}", b.pos, b.size, b.status.to_char());
        }
        out
    }
}

/// `#` starts a comment at the start of a line or after whitespace.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

fn single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let c = chars.next()?;
    chars.next().is_none().then_some(c)
}

/// An integer written like a C++ constant: decimal, `0x` hex or leading-zero octal.
fn parse_int(s: &str) -> Result<u64> {
    let v = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)?
    } else if s.len() > 1 && s.starts_with('0') {
        u64::from_str_radix(&s[1..], 8)?
    } else {
        s.parse()?
    };
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = "\
# Mapfile. Created by GNU ddrescue version 1.30
# Command line: ddrescue -d -c18 /dev/fd0 fdimage mapfile
# Start time:   2015-07-21 09:37:44
# Current time: 2015-07-21 09:38:19
# Copying non-tried blocks... Pass 1 (forwards)
# current_pos  current_status  current_pass
0x00120000     ?               1
#      pos        size  status
0x00000000  0x00117000  +
0x00117000  0x00000200  -
0x00117200  0x00001000  /
0x00118200  0x00007E00  *
0x00120000  0x00048000  ?
";

    #[test]
    fn parses_the_example_from_the_ddrescue_manual() {
        let map = Map::parse(EXAMPLE).unwrap();
        assert_eq!(map.current_pos, 0x120000);
        assert_eq!(map.phase, Phase::Copying);
        assert_eq!(map.pass, 1);
        assert_eq!(map.blocks().len(), 5);
        assert_eq!(map.size(), 0x168000);
        assert_eq!(map.total(Status::Finished), 0x117000);
        assert_eq!(map.total(Status::BadSector), 0x200);
        assert_eq!(map.blocks()[3], Block { pos: 0x118200, size: 0x7E00, status: Status::NonTrimmed });
    }

    #[test]
    fn writes_what_it_reads() {
        let map = Map::parse(EXAMPLE).unwrap();
        let again = Map::parse(&map.to_text(&["test".into()])).unwrap();
        assert_eq!(map, again);
        assert!(map.to_text(&[]).contains("0x00117000  0x00000200  -"));
    }

    #[test]
    fn accepts_decimal_and_octal_and_trailing_comments() {
        let map = Map::parse("100 + 1\n0 010 + # eight bytes\n8 92 -\n").unwrap();
        assert_eq!(map.current_pos, 100);
        assert_eq!(map.phase, Phase::Finished);
        assert_eq!(
            map.blocks(),
            &[
                Block { pos: 0, size: 8, status: Status::Finished },
                Block { pos: 8, size: 92, status: Status::BadSector },
            ]
        );
    }

    #[test]
    fn rejects_gaps_and_unknown_statuses() {
        assert!(Map::parse("0 ? 1\n0 10 +\n20 10 +\n").is_err());
        assert!(Map::parse("0 ? 1\n0 10 x\n").is_err());
        assert!(Map::parse("# only a comment\n").is_err());
    }

    #[test]
    fn set_splits_and_merges() {
        let mut map = Map::new(100);
        map.set(10, 20, Status::Finished);
        map.set(50, 10, Status::BadSector);
        assert_eq!(map.blocks().len(), 5);
        map.set(30, 20, Status::Finished);
        assert_eq!(map.blocks()[1], Block { pos: 10, size: 40, status: Status::Finished });
        map.set(0, 100, Status::Finished);
        assert_eq!(map.blocks(), &[Block { pos: 0, size: 100, status: Status::Finished }]);
        assert_eq!(map.total(Status::Finished), 100);
    }

    #[test]
    fn set_is_clamped_to_the_map() {
        let mut map = Map::new(10);
        map.set(5, 100, Status::Finished);
        assert_eq!(map.size(), 10);
        assert_eq!(map.total(Status::Finished), 5);
        map.set(20, 5, Status::BadSector);
        assert_eq!(map.blocks().len(), 2);
    }

    #[test]
    fn finished_check_and_lookup() {
        let mut map = Map::new(1000);
        map.set(0, 500, Status::Finished);
        map.set(600, 100, Status::BadSector);
        assert!(map.is_finished(0, 500));
        assert!(!map.is_finished(400, 200));
        assert_eq!(map.block_at(650).unwrap().status, Status::BadSector);
        assert_eq!(map.unfinished_in(450, 200), 150);
        assert_eq!(map.unfinished_in(0, 500), 0);
        assert_eq!(map.unfinished_in(650, 10_000), 350);
        assert!(map.block_at(1000).is_none());
        assert_eq!(
            map.statuses_in(450, 200).collect::<Vec<_>>(),
            vec![Status::Finished, Status::NonTried, Status::BadSector]
        );
    }

    #[test]
    fn the_overview_shows_the_worst_status_in_each_cell() {
        let mut map = Map::new(1000);
        map.set(0, 600, Status::Finished);
        map.set(150, 1, Status::BadSector); // one bad byte still marks its whole cell
        map.set(600, 100, Status::NonScraped);
        let cells = map.overview(10);
        assert_eq!(cells[0], Status::Finished);
        assert_eq!(cells[1], Status::BadSector);
        assert_eq!(cells[6], Status::NonScraped);
        assert_eq!(cells[9], Status::NonTried);
        assert_eq!(Map::new(0).overview(4), vec![Status::Finished; 4]);
    }

    #[test]
    fn many_scattered_marks_stay_consistent() {
        let mut map = Map::new(1 << 20);
        for i in 0..2000u64 {
            let pos = (i * 7919 * 512) % (1 << 20);
            let status = if i % 3 == 0 { Status::BadSector } else { Status::Finished };
            map.set(pos, 512, status);
        }
        let mut expected = 0;
        for b in map.blocks() {
            assert_eq!(b.pos, expected);
            assert!(b.size > 0);
            expected = b.end();
        }
        assert_eq!(expected, 1 << 20);
        for w in map.blocks().windows(2) {
            assert_ne!(w[0].status, w[1].status, "neighbours with the same status are merged");
        }
    }
}
