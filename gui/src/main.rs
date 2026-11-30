//! uddhar's desktop app: pick the card, pick a folder, watch the rescue, get the files back.
//!
//! The work runs on a background thread through the same library as the command line; the
//! window only draws the shared state. `--demo` starts a rescue of a simulated failing card, so
//! the app can be tried (and screenshotted in CI) without one.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("The uddhar desktop app is Windows-only; use the uddhar command line elsewhere.");
}

#[cfg(windows)]
fn main() -> eframe::Result {
    let demo = std::env::args().any(|a| a == "--demo");
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("uddhar: rescue photos and videos from a failing card")
            .with_inner_size([980.0, 700.0])
            .with_min_inner_size([760.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native("uddhar", options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, demo)))))
}

#[cfg(windows)]
mod app {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use eframe::egui::{self, Color32, RichText, Sense, Vec2};
    use uddhar::device::{ReadError, Source};
    use uddhar::mapfile::{Map, Status};
    use uddhar::recover::{self, Recovered};
    use uddhar::rescue::{self, Control, Event, Observer, Options, Outcome};
    use uddhar::session::{self, Opened, human};
    use uddhar::sim::{SimulatedCard, Timing};
    use uddhar::windows::{Drive, free_space, list_drives};

    const GREEN: Color32 = Color32::from_rgb(0x2f, 0x9e, 0x78);
    const RED: Color32 = Color32::from_rgb(0xd0, 0x55, 0x3d);
    const AMBER: Color32 = Color32::from_rgb(0xe0, 0xa3, 0x2a);

    /// What the background thread reports.
    #[derive(Default)]
    struct Shared {
        map: Option<Map>,
        bytes_read: u64,
        errors: u64,
        outcome: Option<Result<Outcome, String>>,
        carve_progress: Option<f64>,
        carved: Option<Result<Vec<Recovered>, String>>,
    }

    #[derive(PartialEq)]
    enum Screen {
        Choose,
        Working,
    }

    struct Job {
        label: String,
        size: u64,
        folder: PathBuf,
        demo: bool,
        started: Instant,
        shared: Arc<Mutex<Shared>>,
        stop: Arc<AtomicBool>,
    }

    pub struct App {
        screen: Screen,
        drives: Vec<Drive>,
        show_all: bool,
        selected: Option<u32>,
        folder: String,
        retries: u32,
        timeout: u64,
        error: Option<String>,
        job: Option<Job>,
    }

    impl App {
        pub fn new(cc: &eframe::CreationContext<'_>, demo: bool) -> Self {
            cc.egui_ctx.set_zoom_factor(1.1);
            cc.egui_ctx.all_styles_mut(|style| {
                style.visuals.selection.bg_fill = AMBER.gamma_multiply(0.55);
                style.spacing.item_spacing = Vec2::new(10.0, 8.0);
            });
            let mut app = App {
                screen: Screen::Choose,
                drives: list_drives(),
                show_all: false,
                selected: None,
                folder: default_folder(),
                retries: 1,
                timeout: 10,
                error: None,
                job: None,
            };
            app.selected = app.drives.iter().find(|d| d.is_likely_card() && d.size.is_some()).map(|d| d.number);
            if demo {
                app.start_demo(&cc.egui_ctx);
            }
            app
        }

        fn start(&mut self, ctx: &egui::Context) {
            self.error = None;
            let Some(number) = self.selected else {
                self.error = Some("Choose the card to rescue.".into());
                return;
            };
            let folder = PathBuf::from(self.folder.trim());
            if let Err(e) = std::fs::create_dir_all(&folder) {
                self.error = Some(format!("Cannot use {}: {e}", folder.display()));
                return;
            }
            let opened = match session::open_drive(number, Duration::from_secs(self.timeout.max(1))) {
                Ok(o) => o,
                Err(e) => {
                    self.error = Some(format!("{e:#}"));
                    return;
                }
            };
            if let Err(e) = session::check_not_same_drive(&opened, &folder.join("card.img")) {
                self.error = Some(format!("{e:#}"));
                return;
            }
            self.launch(ctx, opened, folder, false);
        }

        fn start_demo(&mut self, ctx: &egui::Context) {
            let folder = std::env::temp_dir().join("uddhar-demo");
            let _ = std::fs::remove_dir_all(&folder);
            let _ = std::fs::create_dir_all(&folder);
            let source = Paced::demo_card();
            let opened = Opened { source: Box::new(source), label: "a simulated failing card".into(), drive: None };
            self.launch(ctx, opened, folder, true);
        }

        fn launch(&mut self, ctx: &egui::Context, mut opened: Opened, folder: PathBuf, demo: bool) {
            let size = opened.source.size();
            let shared = Arc::new(Mutex::new(Shared::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let job = Job {
                label: opened.label.clone(),
                size,
                folder: folder.clone(),
                demo,
                started: Instant::now(),
                shared: shared.clone(),
                stop: stop.clone(),
            };
            let options = Options { retry_passes: if demo { 0 } else { self.retries }, ..Options::default() };
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let (image, map_path) = (folder.join("card.img"), folder.join("card.map"));
                let result = (|| -> anyhow::Result<Outcome> {
                    let (mut map, _) = session::load_or_new_map(&map_path, &image, size, &opened.label)?;
                    let mut file = session::open_image(&image, size)?;
                    let mut watch = Watch {
                        shared: shared.clone(),
                        stop,
                        ctx: ctx.clone(),
                        map_path: map_path.clone(),
                        header: session::map_header(&format!("uddhar app, {}", opened.label)),
                        last_share: Instant::now(),
                        last_save: Instant::now(),
                    };
                    let outcome = rescue::run(opened.source.as_mut(), &mut file, &mut map, &options, &mut watch)?;
                    session::save_map(&map_path, &map, &watch.header)?;
                    shared.lock().unwrap().map = Some(map);
                    Ok(outcome)
                })();
                let completed = matches!(result, Ok(Outcome::Completed));
                shared.lock().unwrap().outcome = Some(result.map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
                if completed && !demo {
                    carve(&shared, &ctx, &image, &map_path, &folder.join("recovered"));
                }
            });
            self.job = Some(job);
            self.screen = Screen::Working;
        }
    }

    fn carve(shared: &Arc<Mutex<Shared>>, ctx: &egui::Context, image: &Path, map_path: &Path, out: &Path) {
        let map = std::fs::read_to_string(map_path).ok().and_then(|t| Map::parse(&t).ok());
        let total = std::fs::metadata(image).map(|m| m.len()).unwrap_or(1).max(1);
        let result = recover::recover(image, map.as_ref(), out, |pos| {
            shared.lock().unwrap().carve_progress = Some(pos as f64 / total as f64);
            ctx.request_repaint();
        });
        shared.lock().unwrap().carved = Some(result.map_err(|e| e.to_string()));
        ctx.request_repaint();
    }

    fn default_folder() -> String {
        let base = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\"));
        base.join("Desktop").join("uddhar-rescue").to_string_lossy().into_owned()
    }

    /// Shares the map with the window ten times a second and saves it every five seconds.
    struct Watch {
        shared: Arc<Mutex<Shared>>,
        stop: Arc<AtomicBool>,
        ctx: egui::Context,
        map_path: PathBuf,
        header: Vec<String>,
        last_share: Instant,
        last_save: Instant,
    }

    impl Observer for Watch {
        fn update(&mut self, map: &Map, event: &Event) -> Control {
            {
                let mut s = self.shared.lock().unwrap();
                match event.result {
                    Ok(()) => s.bytes_read += event.len,
                    Err(_) => s.errors += 1,
                }
                if self.last_share.elapsed() >= Duration::from_millis(100) {
                    s.map = Some(map.clone());
                    self.last_share = Instant::now();
                    self.ctx.request_repaint();
                }
            }
            if self.last_save.elapsed() >= Duration::from_secs(5) {
                let _ = session::save_map(&self.map_path, map, &self.header);
                self.last_save = Instant::now();
            }
            if self.stop.load(Ordering::SeqCst) { Control::Stop } else { Control::Continue }
        }
    }

    /// The simulated card, slowed down to a fraction of its simulated time so the demo can be
    /// watched: good areas fly by, bad sectors visibly take longer.
    struct Paced {
        card: SimulatedCard,
    }

    impl Paced {
        fn demo_card() -> Self {
            let size = 48 << 20;
            let mut x: u32 = 0x1234_5678;
            let data: Vec<u8> = (0..size)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            let sectors = size as u64 / 512;
            let mut card = SimulatedCard::new(data, 512).with_timing(Timing::default());
            card = card.bad_sectors(sectors * 3 / 10, 600).bad_sectors(sectors * 7 / 10, 40);
            let mut r: u64 = 99;
            for _ in 0..40 {
                r = r.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                card = card.bad_sectors((r >> 33) % (sectors - 8), 1 + (r >> 60));
            }
            Paced { card }
        }
    }

    impl Source for Paced {
        fn size(&self) -> u64 {
            self.card.size()
        }
        fn sector_size(&self) -> u32 {
            self.card.sector_size()
        }
        fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
            let before = self.card.elapsed;
            let result = self.card.read_at(pos, buf);
            std::thread::sleep(((self.card.elapsed - before) / 25).max(Duration::from_micros(900)));
            result
        }
    }

    impl eframe::App for App {
        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.heading(RichText::new("uddhar").strong().size(26.0));
                    ui.label(RichText::new("rescue photos and videos from a failing card").weak().size(16.0));
                });
                ui.separator();
                match self.screen {
                    Screen::Choose => self.choose(ui),
                    Screen::Working => self.working(ui),
                }
            });
        }
    }

    impl App {
        fn choose(&mut self, ui: &mut egui::Ui) {
            ui.add_space(4.0);
            ui.label(RichText::new("1. Choose the card").strong().size(17.0));
            ui.horizontal(|ui| {
                if ui.button("Refresh").clicked() {
                    self.drives = list_drives();
                }
                ui.checkbox(&mut self.show_all, "Show every drive, not only cards and USB drives");
            });
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let mut shown = 0;
                for d in &self.drives {
                    if !self.show_all && !d.is_likely_card() {
                        continue;
                    }
                    shown += 1;
                    let size = d.size.map_or_else(|| "no card in reader".to_string(), human);
                    let volumes: Vec<String> = d
                        .volumes
                        .iter()
                        .map(|(c, l)| if l.is_empty() { format!("{c}:") } else { format!("{c}: {l}") })
                        .collect();
                    let text = format!(
                        "{}   ·   {size}   ·   {}   ·   {}   {}",
                        if volumes.is_empty() { format!("Drive {}", d.number) } else { volumes.join(", ") },
                        d.bus,
                        if d.model.is_empty() { "unknown model" } else { &d.model },
                        if d.is_likely_card() { "" } else { "(not a card: are you sure?)" },
                    );
                    let response = ui
                        .add_enabled(d.size.is_some(), egui::Button::selectable(self.selected == Some(d.number), text));
                    if response.clicked() {
                        self.selected = Some(d.number);
                    }
                }
                if shown == 0 {
                    ui.label("No card or USB drive found. Insert the card, wait a moment and press Refresh.");
                }
            });

            ui.add_space(10.0);
            ui.label(RichText::new("2. Choose where to save what is rescued").strong().size(17.0));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(ui.available_width() - 110.0));
                if ui.button("Browse…").clicked()
                    && let Some(dir) = rfd::FileDialog::new().pick_folder()
                {
                    self.folder = dir.to_string_lossy().into_owned();
                }
            });
            let need = self.selected.and_then(|n| self.drives.iter().find(|d| d.number == n)).and_then(|d| d.size);
            let existing = Path::new(self.folder.trim()).ancestors().find(|p| p.exists()).map(Path::to_path_buf);
            if let (Some(need), Some(dir)) = (need, existing)
                && let Ok(free) = free_space(&dir)
            {
                let enough = free > need + (need / 20);
                let text =
                    format!("Needs about {} (a copy of the whole card). Free there: {}.", human(need), human(free));
                ui.label(if enough { RichText::new(text).weak() } else { RichText::new(text).color(RED) });
            }
            ui.label(RichText::new("Pick a folder on another drive. The card is only read, never written.").weak());

            ui.add_space(10.0);
            egui::CollapsingHeader::new("Options").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Extra passes over bad sectors at the end:");
                    ui.add(egui::DragValue::new(&mut self.retries).range(0..=5));
                });
                ui.horizontal(|ui| {
                    ui.label("Give up on a read the card does not answer after");
                    ui.add(egui::DragValue::new(&mut self.timeout).range(1..=120).suffix(" s"));
                });
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let start =
                    egui::Button::new(RichText::new("Start rescue").size(18.0)).fill(AMBER.gamma_multiply(0.85));
                if ui.add_enabled(self.selected.is_some(), start).clicked() {
                    let ctx = ui.ctx().clone();
                    self.start(&ctx);
                }
                if ui.button("No failing card? Try a simulated one").clicked() {
                    let ctx = ui.ctx().clone();
                    self.start_demo(&ctx);
                }
            });
            if let Some(e) = &self.error {
                ui.colored_label(RED, e);
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "If Windows offers to format or repair the card, say no: that writes to it. \
                     Keep the card out of Explorer and other programs until the rescue is done.",
                )
                .weak(),
            );
        }

        fn working(&mut self, ui: &mut egui::Ui) {
            let Some(job) = &self.job else { return };
            let shared = job.shared.lock().unwrap();
            let running = shared.outcome.is_none();
            if running || (shared.carved.is_none() && shared.carve_progress.is_some()) {
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
            ui.label(RichText::new(format!("Rescuing {} ({})", job.label, human(job.size))).strong().size(18.0));
            ui.label(RichText::new(format!("into {}", job.folder.display())).weak());
            ui.add_space(6.0);

            let map = shared.map.clone().unwrap_or_else(|| Map::new(job.size));
            draw_map(ui, &map);
            ui.horizontal(|ui| {
                legend(ui, GREEN, "read");
                legend(ui, AMBER, "failed, to be retried sector by sector");
                legend(ui, RED, "unreadable");
                legend(ui, ui.visuals().widgets.inactive.bg_fill, "not tried yet");
            });

            let rescued = map.total(Status::Finished);
            let elapsed = job.started.elapsed();
            let share = session::rescued_share(&map);
            // One decimal: rounding 98.98% down to "98%" would under-report what is safe.
            ui.add(egui::ProgressBar::new(share as f32).text(format!("{:.1}% rescued", share * 100.0)));
            egui::Grid::new("stats").num_columns(4).spacing([28.0, 6.0]).show(ui, |ui| {
                stat(ui, "Rescued", human(rescued));
                stat(
                    ui,
                    "Unreadable",
                    format!("{} in {} areas", human(map.total(Status::BadSector)), map.count(Status::BadSector)),
                );
                ui.end_row();
                stat(ui, "Now", format!("{} (pass {})", map.phase.describe(), map.pass));
                stat(
                    ui,
                    "Speed",
                    format!(
                        "{}/s · {} read errors",
                        human((shared.bytes_read as f64 / elapsed.as_secs_f64().max(0.1)) as u64),
                        shared.errors
                    ),
                );
                ui.end_row();
            });
            ui.add_space(8.0);

            let stop = job.stop.clone();
            let folder = job.folder.clone();
            let demo = job.demo;
            match &shared.outcome {
                None => {
                    if ui.button("Stop (the rescue can be continued later)").clicked() {
                        stop.store(true, Ordering::SeqCst);
                    }
                }
                Some(Err(e)) => {
                    ui.colored_label(RED, format!("The rescue failed: {e}"));
                }
                Some(Ok(Outcome::Stopped)) => {
                    ui.label("Stopped. Start again with the same card and folder to continue where it left off.");
                }
                Some(Ok(Outcome::DeviceGone)) => {
                    ui.colored_label(RED, "The card stopped responding or was removed. Reconnect it and start again with the same folder to continue.");
                }
                Some(Ok(Outcome::Completed)) if demo => {
                    ui.label(
                        "Done. Everything readable was copied first, and the bad areas were tried sector by sector \
                         afterwards. This simulated card holds random data, so there are no photos to recover; \
                         on a real card the photos and videos found would be listed here.",
                    );
                }
                Some(Ok(Outcome::Completed)) => match &shared.carved {
                    None => {
                        let p = shared.carve_progress.unwrap_or(0.0) as f32;
                        ui.add(
                            egui::ProgressBar::new(p).text(format!("Looking for photos and videos… {:.0}%", p * 100.0)),
                        );
                    }
                    Some(Err(e)) => {
                        ui.colored_label(RED, format!("Recovering files failed: {e}"));
                    }
                    Some(Ok(files)) => {
                        summary(ui, files);
                        if ui.button("Open the folder").clicked() {
                            let _ = std::process::Command::new("explorer").arg(folder.join("recovered")).spawn();
                        }
                    }
                },
            }
            let done = shared.outcome.is_some()
                && (demo || shared.carved.is_some() || !matches!(shared.outcome, Some(Ok(Outcome::Completed))));
            drop(shared);
            if done && ui.button("Back").clicked() {
                self.screen = Screen::Choose;
                self.job = None;
            }
        }
    }

    fn draw_map(ui: &mut egui::Ui, map: &Map) {
        let width = ui.available_width();
        let cell = 9.0;
        let gap = 2.0;
        let cols = ((width + gap) / (cell + gap)).floor().max(1.0) as usize;
        let rows = 24;
        let (response, painter) = ui.allocate_painter(Vec2::new(width, rows as f32 * (cell + gap)), Sense::hover());
        let origin = response.rect.min;
        let empty = ui.visuals().widgets.inactive.bg_fill;
        for (i, status) in map.overview(cols * rows).into_iter().enumerate() {
            let color = match status {
                Status::Finished => GREEN,
                Status::BadSector => RED,
                Status::NonTrimmed | Status::NonScraped => AMBER,
                Status::NonTried => empty,
            };
            let x = origin.x + (i % cols) as f32 * (cell + gap);
            let y = origin.y + (i / cols) as f32 * (cell + gap);
            painter.rect_filled(egui::Rect::from_min_size(egui::pos2(x, y), Vec2::splat(cell)), 2.0, color);
        }
    }

    fn legend(ui: &mut egui::Ui, color: Color32, text: &str) {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
        ui.painter().rect_filled(rect, 2.0, color);
        ui.label(RichText::new(text).weak());
        ui.add_space(8.0);
    }

    fn stat(ui: &mut egui::Ui, name: &str, value: String) {
        ui.label(RichText::new(name).weak());
        ui.label(RichText::new(value).strong());
    }

    fn summary(ui: &mut egui::Ui, files: &[Recovered]) {
        if files.is_empty() {
            ui.label("No photos or videos were found in what could be read.");
            return;
        }
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for f in files {
            let ext = f.found.kind.extension();
            match counts.iter_mut().find(|(e, _)| *e == ext) {
                Some((_, n)) => *n += 1,
                None => counts.push((ext, 1)),
            }
        }
        let list: Vec<String> = counts.iter().map(|(e, n)| format!("{n} {e}")).collect();
        let bytes: u64 = files.iter().map(|f| f.found.len).sum();
        ui.label(
            RichText::new(format!("Recovered {} files ({}): {}.", files.len(), human(bytes), list.join(", ")))
                .strong()
                .size(17.0),
        );
        let damaged = files.iter().filter(|f| !f.is_intact()).count();
        if damaged > 0 {
            ui.colored_label(
                AMBER,
                format!(
                    "{damaged} of them include unreadable parts and may show grey or garbled areas (see report.csv)."
                ),
            );
        }
    }
}
