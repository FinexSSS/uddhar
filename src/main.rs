use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use uddhar::mapfile::{Map, Status};
use uddhar::recover::{self, Recovered};
use uddhar::rescue::{self, Control, Event, Observer, Options, Outcome};
use uddhar::session::{self, check_not_same_drive, human, open_source};

/// Rescue photos and videos from failing SD cards and USB drives.
///
/// Typical use: `uddhar list` to find the card, then `uddhar rescue E: D:\rescue` from an
/// administrator terminal. The card is only ever read.
#[derive(Parser)]
#[command(name = "uddhar", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List drives; cards and USB drives are marked.
    List,
    /// Copy everything readable from a drive into an image file, good areas first.
    Image {
        /// Drive letter (E:), physical drive (PhysicalDrive2), or an image file.
        source: String,
        /// Image file to write. Must not be on the drive being rescued.
        image: PathBuf,
        #[command(flatten)]
        rescue: RescueArgs,
    },
    /// Find photos and videos in an image and save them.
    Carve {
        image: PathBuf,
        /// Folder for the recovered files.
        out: PathBuf,
        /// The rescue's map, to flag files that include unreadable sectors. Default: next to the image.
        #[arg(long)]
        map: Option<PathBuf>,
    },
    /// Image the drive into a folder, then recover photos and videos from the image.
    Rescue {
        /// Drive letter (E:), physical drive (PhysicalDrive2), or an image file.
        source: String,
        /// Folder for card.img, card.map and the recovered files. Must not be on the drive being rescued.
        out: PathBuf,
        #[command(flatten)]
        rescue: RescueArgs,
    },
}

#[derive(clap::Args)]
struct RescueArgs {
    /// Map file recording progress. Default: the image name with .map.
    #[arg(long)]
    map: Option<PathBuf>,
    /// Extra passes over bad sectors at the end.
    #[arg(long, default_value_t = 1)]
    retries: u32,
    /// Seconds before a read the card does not answer is cancelled.
    #[arg(long, default_value_t = 10)]
    timeout: u64,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::List => list(),
        Command::Image { source, image, rescue } => {
            let map = rescue.map.clone().unwrap_or_else(|| image.with_extension("map"));
            image_drive(&source, &image, &map, &rescue)?;
            Ok(())
        }
        Command::Carve { image, out, map } => {
            let map = map.unwrap_or_else(|| image.with_extension("map"));
            carve(&image, map.exists().then_some(map.as_path()), &out)
        }
        Command::Rescue { source, out, rescue } => {
            fs::create_dir_all(&out).with_context(|| format!("cannot create {}", out.display()))?;
            let image = out.join("card.img");
            let map = rescue.map.clone().unwrap_or_else(|| out.join("card.map"));
            if image_drive(&source, &image, &map, &rescue)? != Outcome::Completed {
                return Ok(());
            }
            println!();
            carve(&image, Some(&map), &out.join("recovered"))
        }
    }
}

#[cfg(windows)]
fn list() -> Result<()> {
    let drives = uddhar::windows::list_drives();
    if drives.is_empty() {
        bail!("no drives found");
    }
    println!("{:<16} {:>10}  {:<8} {:<28} volumes", "drive", "size", "bus", "model");
    for d in drives {
        let size = d.size.map_or_else(|| "no media".to_string(), human);
        let volumes: Vec<String> = d
            .volumes
            .iter()
            .map(|(c, label)| if label.is_empty() { format!("{c}:") } else { format!("{c}: ({label})") })
            .collect();
        let mark = if d.is_likely_card() { "  <- card or USB drive" } else { "" };
        println!(
            "{:<16} {:>10}  {:<8} {:<28} {}{mark}",
            format!("PhysicalDrive{}", d.number),
            size,
            d.bus,
            truncate(&d.model, 28),
            volumes.join(" ")
        );
    }
    println!("\nRescue a whole card with its letter (uddhar rescue E: D:\\rescue) or its drive (PhysicalDrive2).");
    Ok(())
}

#[cfg(not(windows))]
fn list() -> Result<()> {
    bail!("listing drives is Windows-only for now; on Linux use `lsblk` and pass the device, like /dev/sdb")
}

#[cfg(windows)]
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n - 1).chain(Some('…')).collect() }
}

fn image_drive(spec: &str, image: &Path, map_path: &Path, args: &RescueArgs) -> Result<Outcome> {
    let mut opened = open_source(spec, Duration::from_secs(args.timeout.max(1)))?;
    check_not_same_drive(&opened, image)?;
    let size = opened.source.size();
    if size == 0 {
        bail!("{} is empty or has no card in it", opened.label);
    }

    let (mut map, resumed) = session::load_or_new_map(map_path, image, size, &opened.label)?;
    if resumed {
        println!("Continuing from {} ({} rescued so far).", map_path.display(), human(map.total(Status::Finished)));
    }
    let mut file = session::open_image(image, size)?;

    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst));
    }
    println!(
        "Rescuing {} ({}) into {}. Ctrl-C stops safely; run the same command to continue.",
        opened.label,
        human(size),
        image.display()
    );

    let header = session::map_header(&std::env::args().collect::<Vec<_>>().join(" "));
    let mut progress = Progress::new(map_path, header, stop);
    let options = Options { retry_passes: args.retries, ..Options::default() };
    let outcome = rescue::run(opened.source.as_mut(), &mut file, &mut map, &options, &mut progress)?;
    progress.save(&map)?;
    eprintln!();

    let rescued = map.total(Status::Finished);
    let bad = map.total(Status::BadSector);
    println!(
        "Rescued {} of {} ({:.2}%). Unreadable: {} in {} areas. Took {}.",
        human(rescued),
        human(size),
        rescued as f64 * 100.0 / size as f64,
        human(size - rescued),
        map.count(Status::BadSector),
        clock(progress.started.elapsed())
    );
    match outcome {
        Outcome::Completed if bad == 0 && rescued == size => println!("Every sector was read."),
        Outcome::Completed => {}
        Outcome::Stopped => println!("Stopped. Run the same command again to continue where it left off."),
        Outcome::DeviceGone => {
            println!("The drive stopped responding or was removed. Reconnect it and run the same command to continue.")
        }
    }
    Ok(outcome)
}

/// Prints progress, saves the map every few seconds and handles Ctrl-C.
struct Progress {
    map_path: PathBuf,
    header: Vec<String>,
    stop: Arc<AtomicBool>,
    started: Instant,
    last_print: Instant,
    last_save: Instant,
    bytes_read: u64,
    errors: u64,
}

impl Progress {
    fn new(map_path: &Path, header: Vec<String>, stop: Arc<AtomicBool>) -> Self {
        let now = Instant::now();
        Progress {
            map_path: map_path.to_path_buf(),
            header,
            stop,
            started: now,
            last_print: now,
            last_save: now,
            bytes_read: 0,
            errors: 0,
        }
    }

    fn save(&mut self, map: &Map) -> Result<()> {
        session::save_map(&self.map_path, map, &self.header)?;
        self.last_save = Instant::now();
        Ok(())
    }
}

impl Observer for Progress {
    fn update(&mut self, map: &Map, event: &Event) -> Control {
        match event.result {
            Ok(()) => self.bytes_read += event.len,
            Err(_) => self.errors += 1,
        }
        if self.last_save.elapsed() >= Duration::from_secs(5) {
            if let Err(e) = self.save(map) {
                eprintln!("\nwarning: {e:#}");
            }
        }
        if self.last_print.elapsed() >= Duration::from_millis(250) {
            self.last_print = Instant::now();
            let size = map.size().max(1);
            let rescued = map.total(Status::Finished);
            let rate = self.bytes_read as f64 / self.started.elapsed().as_secs_f64().max(0.001);
            eprint!(
                "\r{:<26} {:>6.2}%  rescued {:>9}  unreadable {:>9}  {:>9}/s  errors {:<6}",
                format!("{} (pass {})", map.phase.describe(), map.pass),
                rescued as f64 * 100.0 / size as f64,
                human(rescued),
                human(map.total(Status::BadSector)),
                human(rate as u64),
                self.errors
            );
            let _ = std::io::stderr().flush();
        }
        if self.stop.load(Ordering::SeqCst) { Control::Stop } else { Control::Continue }
    }
}

fn carve(image: &Path, map_path: Option<&Path>, out: &Path) -> Result<()> {
    let map = match map_path {
        Some(p) => {
            Some(Map::parse(&fs::read_to_string(p)?).with_context(|| format!("{} is not a valid map", p.display()))?)
        }
        None => None,
    };
    let total = fs::metadata(image).with_context(|| format!("cannot open {}", image.display()))?.len().max(1);
    println!("Looking for photos and videos in {} ...", image.display());
    let saved = recover::recover(image, map.as_ref(), out, |pos| {
        eprint!("\r  scanned {:>5.1}%", pos as f64 * 100.0 / total as f64);
        let _ = std::io::stderr().flush();
    })?;
    eprintln!();
    summarize(&saved, out, map.is_some());
    Ok(())
}

fn summarize(saved: &[Recovered], out: &Path, have_map: bool) {
    if saved.is_empty() {
        println!("No photos or videos found.");
        return;
    }
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for r in saved {
        let ext = r.found.kind.extension();
        match counts.iter_mut().find(|(e, _)| *e == ext) {
            Some((_, n)) => *n += 1,
            None => counts.push((ext, 1)),
        }
    }
    let list: Vec<String> = counts.iter().map(|(e, n)| format!("{n} {e}")).collect();
    let bytes: u64 = saved.iter().map(|r| r.found.len).sum();
    println!("Recovered {} files ({}): {}.", saved.len(), human(bytes), list.join(", "));
    let damaged = saved.iter().filter(|r| !r.is_intact()).count();
    if damaged > 0 {
        let why = if have_map { "include unreadable sectors or are cut short" } else { "are cut short" };
        println!("{damaged} of them {why} and may show grey or missing parts; see report.csv.");
    }
    println!("Saved in {}", out.display());
}

fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 { format!("{}h {:02}m", s / 3600, s / 60 % 60) } else { format!("{}m {:02}s", s / 60, s % 60) }
}
