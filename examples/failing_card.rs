//! Rescue the same simulated failing card three ways and compare what comes back.
//!
//! `cargo run --release --example failing_card`
//!
//! The card holds JPEG photos and MP4 videos laid out the way a camera writes them, in
//! 32 KiB clusters. Then it wears out: a 4 MiB dead zone, scattered bad areas, sectors that
//! only read on a second or third try, and a spot where reads hang until a timeout. Times are
//! simulated from a model of a cheap card in a USB reader (see `uddhar::sim::Timing`): 20 MB/s
//! for good data, 0.4 s for a read that hits a bad sector, 5 s for a read that hangs.

use std::time::Duration;

use uddhar::carve;
use uddhar::device::{ReadError, Source};
use uddhar::mapfile::{Map, Status};
use uddhar::rescue::{self, Options, Quiet};
use uddhar::sim::SimulatedCard;

const SECTOR: u64 = 512;
const CLUSTER: usize = 32 * 1024;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn photo(rng: &mut Rng, width: u16, height: u16) -> Vec<u8> {
    let tint = [rng.below(256) as u8, rng.below(256) as u8, rng.below(256) as u8];
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height as u32 {
        for x in 0..width as u32 {
            let grain = (rng.next() % 24) as u8;
            pixels.push(((x * 255 / width as u32) as u8 / 2).wrapping_add(tint[0] / 2).wrapping_add(grain));
            pixels.push(((y * 255 / height as u32) as u8 / 2).wrapping_add(tint[1] / 2).wrapping_add(grain));
            pixels.push((((x + y) * 128 / (width as u32 + height as u32)) as u8).wrapping_add(tint[2] / 2));
        }
    }
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb).unwrap();
    out
}

fn video(rng: &mut Rng, media: usize) -> Vec<u8> {
    let boxed = |kind: &[u8; 4], body: &[u8]| {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    };
    let mut v = boxed(b"ftyp", b"isom\0\0\x02\0isomiso2avc1mp41");
    let data: Vec<u8> = (0..media).map(|_| rng.next() as u8).collect();
    v.extend(boxed(b"mdat", &data));
    v.extend(boxed(b"moov", &boxed(b"mvhd", &[0; 100])));
    v
}

struct Card {
    data: Vec<u8>,
    /// (offset, bytes, is_video)
    files: Vec<(u64, Vec<u8>, bool)>,
    damage: Damage,
}

#[derive(Default)]
struct Damage {
    bad: Vec<(u64, u64)>,
    weak: Vec<(u64, u32)>,
    hanging: Vec<(u64, u64)>,
}

fn build_card() -> Card {
    let mut rng = Rng(0x5EED_CAFE_F00D_1234);
    let mut data = vec![0u8; 1 << 20]; // partition table and file system area
    let mut files = Vec::new();
    for i in 0..240 {
        let is_video = i % 40 == 39;
        let file = if is_video { video(&mut rng, 6 << 20) } else { photo(&mut rng, 640, 480) };
        // Other, deleted files between ours.
        let gap = rng.below(4) as usize * CLUSTER;
        let noise: Vec<u8> = (0..gap).map(|_| rng.next() as u8).collect();
        data.extend(noise);
        files.push((data.len() as u64, file.clone(), is_video));
        data.extend_from_slice(&file);
        data.resize(data.len().div_ceil(CLUSTER) * CLUSTER, 0);
    }
    data.resize(data.len() + (8 << 20), 0); // free space at the end
    let sectors = data.len() as u64 / SECTOR;

    let mut damage = Damage::default();
    damage.bad.push((sectors * 3 / 10, 8192)); // a 4 MiB dead zone
    for _ in 0..60 {
        let len = if rng.below(4) == 0 { 1 + rng.below(64) } else { 1 + rng.below(8) };
        damage.bad.push((rng.below(sectors - len), len));
    }
    for _ in 0..30 {
        damage.weak.push((rng.below(sectors), 1 + rng.below(2) as u32));
    }
    damage.hanging.push((sectors * 7 / 10, 16));
    Card { data, files, damage }
}

fn simulated(card: &Card) -> SimulatedCard {
    let mut sim = SimulatedCard::new(card.data.clone(), SECTOR as u32);
    for &(s, n) in &card.damage.bad {
        sim = sim.bad_sectors(s, n);
    }
    for &(s, t) in &card.damage.weak {
        sim = sim.weak_sector(s, t);
    }
    for &(s, n) in &card.damage.hanging {
        sim = sim.hanging_sectors(s, n);
    }
    sim
}

/// Records when each successful read finished, in simulated time.
struct Recorder {
    card: SimulatedCard,
    log: Vec<(Duration, u64)>,
}

impl Source for Recorder {
    fn size(&self) -> u64 {
        self.card.size()
    }
    fn sector_size(&self) -> u32 {
        self.card.sector_size()
    }
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let r = self.card.read_at(pos, buf);
        if r.is_ok() {
            self.log.push((self.card.elapsed, buf.len() as u64));
        }
        r
    }
}

struct Run {
    name: &'static str,
    image: Vec<u8>,
    rescued: u64,
    recorder: Recorder,
}

/// Sequential 64 KiB reads that give up at the first error, like a plain copy.
fn stop_at_first_error(card: &Card) -> Run {
    let mut rec = Recorder { card: simulated(card), log: Vec::new() };
    let mut image = vec![0u8; card.data.len()];
    let mut rescued = 0;
    for pos in (0..card.data.len()).step_by(64 * 1024) {
        let end = (pos + 64 * 1024).min(card.data.len());
        if rec.read_at(pos as u64, &mut image[pos..end]).is_err() {
            break;
        }
        rescued += (end - pos) as u64;
    }
    Run { name: "Copy that stops at the first error", image, rescued, recorder: rec }
}

/// Sequential 64 KiB reads; when one fails, read each of its sectors, up to 3 tries each.
fn retry_every_sector(card: &Card) -> Run {
    let mut rec = Recorder { card: simulated(card), log: Vec::new() };
    let mut image = vec![0u8; card.data.len()];
    let mut rescued = 0;
    for pos in (0..card.data.len()).step_by(64 * 1024) {
        let end = (pos + 64 * 1024).min(card.data.len());
        if rec.read_at(pos as u64, &mut image[pos..end]).is_ok() {
            rescued += (end - pos) as u64;
            continue;
        }
        for s in (pos..end).step_by(SECTOR as usize) {
            for _ in 0..3 {
                if rec.read_at(s as u64, &mut image[s..s + SECTOR as usize]).is_ok() {
                    rescued += SECTOR;
                    break;
                }
            }
        }
    }
    Run { name: "Copy that retries every bad sector 3 times", image, rescued, recorder: rec }
}

fn with_uddhar(card: &Card, retries: u32) -> Run {
    let mut rec = Recorder { card: simulated(card), log: Vec::new() };
    let mut image = Vec::new();
    let mut map = Map::new(rec.size());
    let options = Options { retry_passes: retries, ..Options::default() };
    rescue::run(&mut rec, &mut image, &mut map, &options, &mut Quiet).unwrap();
    image.resize(card.data.len(), 0);
    let name = if retries == 0 { "uddhar" } else { "uddhar, 1 retry pass" };
    Run { name, image, rescued: map.total(Status::Finished), recorder: rec }
}

fn time_to_share(log: &[(Duration, u64)], total: u64, share: f64) -> Duration {
    let goal = (total as f64 * share) as u64;
    let mut sum = 0;
    for &(t, n) in log {
        sum += n;
        if sum >= goal {
            return t;
        }
    }
    log.last().map_or(Duration::ZERO, |l| l.0)
}

fn clock(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, s / 60 % 60),
    }
}

fn main() {
    let card = build_card();
    let photos = card.files.iter().filter(|f| !f.2).count();
    let videos = card.files.len() - photos;
    let bad_sectors: u64 = card.damage.bad.iter().map(|b| b.1).sum::<u64>() + 16;
    println!(
        "Simulated card: {:.0} MB, {photos} photos and {videos} videos; {} unreadable sectors \
         ({:.2}%) in {} areas, {} weak sectors, one spot where reads hang.\n",
        card.data.len() as f64 / 1e6,
        bad_sectors,
        bad_sectors as f64 * 100.0 / (card.data.len() as f64 / SECTOR as f64),
        card.damage.bad.len() + 1,
        card.damage.weak.len()
    );
    println!(
        "| Method | Data rescued | Photos intact / damaged / lost | Videos intact / damaged / lost | 99% of its data after | Finished after | Reads of bad sectors |"
    );
    println!("| --- | ---: | :---: | :---: | ---: | ---: | ---: |");

    let runs = [stop_at_first_error(&card), retry_every_sector(&card), with_uddhar(&card, 0), with_uddhar(&card, 1)];
    for r in runs {
        let found = carve::scan_all(r.image.as_slice(), SECTOR).unwrap();
        let (mut intact, mut damaged, mut lost) = (0, 0, 0);
        let (mut v_intact, mut v_damaged, mut v_lost) = (0, 0, 0);
        for (offset, bytes, is_video) in &card.files {
            let got = found.iter().find(|f| f.offset == *offset);
            let same = got.is_some_and(|f| {
                f.len == bytes.len() as u64
                    && &r.image[*offset as usize..*offset as usize + bytes.len()] == bytes.as_slice()
            });
            match (is_video, got.is_some(), same) {
                (true, _, true) => v_intact += 1,
                (true, true, false) => v_damaged += 1,
                (true, false, _) => v_lost += 1,
                (false, _, true) => intact += 1,
                (false, true, false) => damaged += 1,
                (false, false, _) => lost += 1,
            }
        }
        let card_bytes = card.data.len() as u64;
        println!(
            "| {} | {:.2}% | {intact} / {damaged} / {lost} | {v_intact} / {v_damaged} / {v_lost} | {} | {} | {} |",
            r.name,
            r.rescued as f64 * 100.0 / card_bytes as f64,
            clock(time_to_share(&r.recorder.log, r.rescued, 0.99)),
            clock(r.recorder.card.elapsed),
            r.recorder.card.attempts_on_bad_sectors()
        );
    }
}
