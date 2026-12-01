//! VENUS monitor viewer: load one or more NeXus files, histogram the monitor
//! events and display counts vs TOF (µs) and vs wavelength (Å).
//! Rust port of the venus_monitor_hdf5.ipynb notebook.

mod logger;
mod nexus;
mod zoom;

use anyhow::Result;
use eframe::egui;
use egui_plot::{log_grid_spacer, HoverPosition, Legend, Line, Plot, PlotPoints};
use nexus::{EventData, MonitorData};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};

/// lambda(A) = LAMBDA_FACTOR * TOF(us) / distance(cm)
const LAMBDA_FACTOR: f64 = 0.3954;

const SNS_FRAME_US: f64 = 16_666.0; // one 60 Hz accelerator frame

// Constants used by the banktools.py (Matt Frost, ORNL-NTD) spectral
// count-rate normalization: 59.9 pulses/s at 1.4 MW beam power.
const BANKTOOLS_PULSES_PER_S: f64 = 59.9;
const BANKTOOLS_BEAM_MW: f64 = 1.4;

const VENUS_ROOT: &str = "/SNS/VENUS";

/// NeXus Viewer launcher (rebuilds the viewer if its sources changed).
const NEXUS_VIEWER_LAUNCHER: &str =
    "/SNS/VENUS/shared/software/git/rust_nexus_viewer/launch_nexus_viewer.sh";

/// Acquisition start time for display: "2026-06-12 18:06:16" from the ISO
/// string stored in /entry/start_time (shown raw if it doesn't parse).
fn format_start_time(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|_| iso.to_owned())
}

/// ORNL Neutron Imaging team logo (resized copy of
/// /SNS/VENUS/shared/software/logos/ImagingLogo.png), embedded in the binary.
const LOGO_PNG: &[u8] = include_bytes!("../assets/imaging_logo.png");

fn decode_logo() -> Option<image::RgbaImage> {
    image::load_from_memory(LOGO_PNG)
        .ok()
        .map(|img| img.into_rgba8())
}

const MAX_RECENT: usize = 15;

fn recent_files_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("venus_monitor")
            .join("recent_files.txt")
    })
}

/// Recently used NeXus files, most recent first; missing files are dropped.
fn load_recent_files() -> Vec<PathBuf> {
    recent_files_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .take(MAX_RECENT)
                .collect()
        })
        .unwrap_or_default()
}

fn save_recent_files(recent: &[PathBuf]) {
    let Some(path) = recent_files_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text: String = recent
        .iter()
        .filter_map(|p| p.to_str())
        .map(|s| format!("{s}\n"))
        .collect();
    if let Err(e) = std::fs::write(&path, text) {
        logger::warn(format!("Recent list not saved to {}: {e}", path.display()));
    }
}

/// All IPTS numbers found under /SNS/VENUS, newest (highest) first.
fn scan_ipts_list() -> Vec<u32> {
    let mut list: Vec<u32> = std::fs::read_dir(VENUS_ROOT)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| {
                    e.file_name()
                        .to_str()?
                        .strip_prefix("IPTS-")?
                        .parse::<u32>()
                        .ok()
                })
                .collect()
        })
        .unwrap_or_default();
    list.sort_unstable_by(|a, b| b.cmp(a));
    list
}

fn ipts_nexus_dir(ipts: u32) -> PathBuf {
    let root = PathBuf::from(format!("{VENUS_ROOT}/IPTS-{ipts}"));
    let nexus = root.join("nexus");
    if nexus.is_dir() { nexus } else { root }
}

/// Locate the NeXus file of a run by searching every VENUS IPTS folder.
fn find_run(ipts_list: &[u32], run: u32) -> Option<(PathBuf, u32)> {
    for &ipts in ipts_list {
        let path = PathBuf::from(format!(
            "{VENUS_ROOT}/IPTS-{ipts}/nexus/VENUS_{run}.nxs.h5"
        ));
        if path.is_file() {
            return Some((path, ipts));
        }
    }
    None
}

/// Parse run numbers: comma/space separated, ranges allowed ("23600, 23610-23612").
fn parse_runs(input: &str) -> Result<Vec<u32>> {
    use anyhow::{bail, Context};
    let mut runs = Vec::new();
    for token in input
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|s| !s.is_empty())
    {
        if let Some((a, b)) = token.split_once('-') {
            let a: u32 = a.trim().parse().with_context(|| format!("bad run '{token}'"))?;
            let b: u32 = b.trim().parse().with_context(|| format!("bad run '{token}'"))?;
            if b < a || b - a > 1000 {
                bail!("bad run range '{token}'");
            }
            runs.extend(a..=b);
        } else {
            runs.push(token.parse().with_context(|| format!("bad run '{token}'"))?);
        }
    }
    Ok(runs)
}

/// "IPTS-xxxxx" component of a path, if any.
fn ipts_of_path(path: &Path) -> Option<String> {
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .find(|c| c.starts_with("IPTS-"))
        .map(str::to_owned)
}

const USAGE: &str = "Usage: venus_monitor [nexus_file | run_number ...]
       venus_monitor --export <output_dir> [nexus_file ...] [--runs <list>]   (headless CSV export)

Run numbers are located automatically in /SNS/VENUS/IPTS-*/nexus/.

Options for --export mode:
  --runs <list>      run numbers, e.g. \"23600,23610-23612\"
  --bank             load the first non-empty detector bank (bank*_events)
                     instead of the beam monitor (streamed; minutes for large runs)
  --bin-size <us>    histogram bin size in microseconds (default 100)
  --distance <m>     distance source-monitor in meters (default 23.726)
  --offset <us>      monitor offset in microseconds, added to the recorded
                     event time. Default: the trigger delay stored in each
                     file (DASlogs/BL10:Det:TH:BM1:TrigDelay); giving --offset
                     uses that value for every file instead
  --max-tof <us>     histogram upper bound in microseconds (default 49998)";

fn main() -> eframe::Result {
    // Shared VENUS log (venus_monitor_<user>.log), so what a user did and
    // where it failed can be read back in the log browser.
    if let Err(e) = logger::init() {
        eprintln!("Warning: logging disabled — {e}");
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    logger::log(format!(
        "Command line: venus_monitor {}",
        if args.is_empty() { "(no arguments)".to_owned() } else { args.join(" ") }
    ));
    if let Ok(cwd) = std::env::current_dir() {
        logger::log(format!("Working directory: {}", cwd.display()));
    }
    // A crash (panic) is the error users report most often without being
    // able to say what happened: record it before the default hook prints
    // it to the terminal nobody is looking at.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        logger::error(format!("PANIC: {info}"));
        default_hook(info);
    }));

    if args.iter().any(|a| a == "-h" || a == "--help") {
        logger::log("--help requested, exiting");
        println!("{USAGE}");
        return Ok(());
    }

    if args.iter().any(|a| a == "--export") {
        logger::log("Headless CSV export mode");
        match headless_export(&args) {
            Ok(()) => logger::log("Headless export done"),
            Err(e) => {
                logger::error(format!("Headless export failed: {e:#}"));
                eprintln!("Error: {e:#}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    let files: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1250.0, 850.0])
        .with_title("VENUS Monitor");
    if let Some(logo) = decode_logo() {
        let (width, height) = logo.dimensions();
        viewport = viewport.with_icon(egui::IconData {
            rgba: logo.into_raw(),
            width,
            height,
        });
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let result = eframe::run_native(
        "VENUS Monitor",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_zoom_factor(zoom::load());
            Ok(Box::new(App::new(&files)))
        }),
    );
    match &result {
        Ok(()) => logger::log("Application closed"),
        Err(e) => logger::error(format!("Application failed: {e}")),
    }
    result
}

fn headless_export(args: &[String]) -> Result<()> {
    use anyhow::{bail, Context};

    let mut settings = Settings::default();
    let mut output_dir: Option<PathBuf> = None;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut runs: Vec<u32> = Vec::new();
    let mut bank = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .with_context(|| format!("{name} requires a value"))
        };
        match arg.as_str() {
            "--export" => output_dir = Some(PathBuf::from(value("--export")?)),
            "--runs" => runs.extend(parse_runs(value("--runs")?)?),
            "--bank" => bank = true,
            "--bin-size" => settings.bin_size_us = value("--bin-size")?.parse()?,
            "--distance" => settings.distance_source_monitor_m = value("--distance")?.parse()?,
            "--offset" => {
                settings.monitor_offset_us = value("--offset")?.parse()?;
                settings.offset_from_file = false;
            }
            "--max-tof" => settings.max_tof_us = value("--max-tof")?.parse()?,
            other if other.starts_with("--") => bail!("unknown option {other}\n{USAGE}"),
            other => match other.parse::<u32>() {
                Ok(run) => runs.push(run),
                Err(_) => files.push(PathBuf::from(other)),
            },
        }
    }

    let output_dir = output_dir.context("missing --export <output_dir>")?;

    if !runs.is_empty() {
        let ipts_list = scan_ipts_list();
        for run in runs {
            let (path, ipts) =
                find_run(&ipts_list, run).with_context(|| format!("run {run} not found in any VENUS IPTS"))?;
            println!("Run {run}: found in IPTS-{ipts}");
            logger::log(format!("Run {run}: found in IPTS-{ipts} ({})", path.display()));
            files.push(path);
        }
    }
    if files.is_empty() {
        bail!("no NeXus file or run number given\n{USAGE}");
    }
    std::fs::create_dir_all(&output_dir)?;
    logger::log(format!(
        "Headless export of {} file(s) to {} (source: {}; {})",
        files.len(),
        output_dir.display(),
        if bank { "detector bank" } else { "monitor" },
        settings.summary()
    ));

    for path in &files {
        logger::log(format!("Loading {} ({})", path.display(), if bank { "detector bank" } else { "monitor" }));
        let data = if bank {
            load_bank_with_progress(path)?
        } else {
            nexus::load_monitor(path)?
        };
        let series = histogram(&data, &settings);
        let loaded = LoadedFile { data, series };
        let out = export_csv(&output_dir, &loaded, &settings)?;
        logger::log(format!(
            "{} ({}, total counts {}) -> {}",
            loaded.data.file_name,
            loaded.data.monitor_group,
            loaded.data.total_counts,
            out.display()
        ));
        println!(
            "{} ({}, total counts {}) -> {}",
            loaded.data.file_name,
            loaded.data.monitor_group,
            loaded.data.total_counts,
            out.display()
        );
    }
    Ok(())
}

/// Stream a detector bank in the calling terminal, printing progress.
fn load_bank_with_progress(path: &Path) -> Result<MonitorData> {
    let progress = nexus::LoadProgress::default();
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| nexus::load_bank(path, &progress));
        while !handle.is_finished() {
            std::thread::sleep(std::time::Duration::from_secs(2));
            if let Some(f) = progress.fraction() {
                eprint!("\r{}: {:.0}%   ", path.display(), f * 100.0);
            }
        }
        eprintln!();
        handle.join().expect("bank loader thread panicked")
    })
}

/// Which normalization the plots display.
#[derive(Clone, Copy, PartialEq)]
enum Normalization {
    /// Raw counts.
    None,
    /// Counts / total proton charge of the run (counts/C).
    ProtonCharge,
    /// banktools.py count-rate normalization (drop zero-charge pulses,
    /// counts/(s·pulse) vs TOF and counts/(MW·s·Å) vs lambda).
    Banktools,
}

#[derive(Clone, PartialEq)]
struct Settings {
    bin_size_us: f64,
    distance_source_monitor_m: f64,
    /// Use each file's own trigger delay (DAS log BL10:Det:TH:BM1:TrigDelay)
    /// as the monitor offset; `monitor_offset_us` is the manual fallback.
    offset_from_file: bool,
    /// Manual monitor offset in µs, used when `offset_from_file` is off or
    /// the file has no trigger-delay log.
    monitor_offset_us: f64,
    max_tof_us: f64,
    log_y: bool,
    normalize: Normalization,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bin_size_us: 100.0,
            distance_source_monitor_m: 23.726,
            offset_from_file: true,
            monitor_offset_us: 0.0,
            max_tof_us: 3.0 * SNS_FRAME_US,
            log_y: true,
            normalize: Normalization::None,
        }
    }
}

/// Where the monitor offset applied to a file came from.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum OffsetSource {
    /// The file's own DAS log BL10:Det:TH:BM1:TrigDelay.
    #[default]
    File,
    /// The manual value of `Settings::monitor_offset_us`.
    Manual,
}

impl Settings {
    /// One line for the log: every setting the histograms depend on.
    fn summary(&self) -> String {
        format!(
            "bin size {} µs, max TOF {} µs, distance {} m, offset {}, normalize {}, log y {}",
            self.bin_size_us,
            self.max_tof_us,
            self.distance_source_monitor_m,
            if self.offset_from_file {
                "from file".to_owned()
            } else {
                format!("manual {} µs", self.monitor_offset_us)
            },
            match self.normalize {
                Normalization::None => "none",
                Normalization::ProtonCharge => "proton charge",
                Normalization::Banktools => "banktools",
            },
            self.log_y
        )
    }

    /// Monitor offset in µs to add to the recorded event time of `data`,
    /// and where it came from.
    fn monitor_offset_for(&self, data: &MonitorData) -> (f64, OffsetSource) {
        match data.trig_delay_us {
            Some(delay) if self.offset_from_file => (delay, OffsetSource::File),
            _ => (self.monitor_offset_us, OffsetSource::Manual),
        }
    }
}

/// Histogrammed data derived from one file with the current settings.
#[derive(Default, Clone)]
struct Series {
    /// Monitor offset in µs that was added to the recorded times, and its source.
    offset_us: f64,
    offset_source: OffsetSource,
    /// Left bin edges in µs, monitor offset already added (recorded time + offset).
    tof_us: Vec<f64>,
    lambda_angstroms: Vec<f64>,
    counts: Vec<f64>,
    /// Counts divided by the total proton charge of the run, in counts/C.
    /// None if the file has no /entry/proton_charge.
    per_charge: Option<Vec<f64>>,
    /// Instantaneous count rate in counts/(s·pulse), banktools instantCountrate.
    /// None if the file has no per-pulse proton charge / event_index data.
    rate: Option<Vec<f64>>,
    /// Normalized spectral count rate in counts/(MW·s·Å), banktools spectrumCountRate.
    spectral: Option<Vec<f64>>,
    /// Number of pulses with proton charge > 0 used for the normalization.
    good_pulses: Option<usize>,
}

struct LoadedFile {
    data: MonitorData,
    series: Series,
}

struct App {
    files: Vec<LoadedFile>,
    settings: Settings,
    /// Settings the current Series were computed with.
    computed_with: Option<Settings>,
    messages: Vec<String>,
    last_dir: Option<PathBuf>,
    ipts_list: Vec<u32>,
    /// IPTS number typed or picked by the user; empty = any.
    ipts_input: String,
    run_input: String,
    /// Recently used NeXus files, most recent first (persisted on disk).
    recent: Vec<PathBuf>,
    logo: Option<egui::TextureHandle>,
    /// Load detector banks (bank*_events) instead of beam monitors.
    source_bank: bool,
    /// Bank files waiting for the background loader.
    pending_banks: VecDeque<PathBuf>,
    /// Bank load currently running on a background thread.
    loading: Option<LoadJob>,
}

struct LoadJob {
    path: PathBuf,
    file_name: String,
    rx: mpsc::Receiver<anyhow::Result<MonitorData>>,
    progress: Arc<nexus::LoadProgress>,
}

impl App {
    fn new(paths: &[PathBuf]) -> Self {
        let mut app = Self {
            files: Vec::new(),
            settings: Settings::default(),
            computed_with: None,
            messages: Vec::new(),
            last_dir: None,
            ipts_list: scan_ipts_list(),
            ipts_input: String::new(),
            run_input: String::new(),
            recent: load_recent_files(),
            logo: None,
            source_bank: false,
            pending_banks: VecDeque::new(),
            loading: None,
        };
        for p in paths {
            // A bare number on the command line is a run number, not a path.
            match p.to_str().and_then(|s| s.parse::<u32>().ok()) {
                Some(run) => app.load_run(run),
                None => app.load_file(p),
            }
        }
        app
    }

    fn current_ipts(&self) -> Option<u32> {
        self.ipts_input.trim().parse().ok()
    }

    /// Show `msg` in the message list of the settings panel and write it to
    /// the application log (as an error when the panel shows it as one).
    fn message(&mut self, msg: String) {
        if msg.starts_with("Error") || msg.contains("error") {
            logger::error(&msg);
        } else {
            logger::log(&msg);
        }
        self.messages.push(msg);
    }

    fn load_run(&mut self, run: u32) {
        match find_run(&self.ipts_list, run) {
            Some((path, ipts)) => {
                self.message(format!("Run {run}: found in IPTS-{ipts}"));
                self.load_file(&path);
            }
            None => self.message(format!("Error: run {run} not found in any VENUS IPTS")),
        }
    }

    fn load_runs(&mut self) {
        logger::log(format!("Load run(s): '{}'", self.run_input.trim()));
        match parse_runs(&self.run_input) {
            Ok(runs) => {
                for run in runs {
                    self.load_run(run);
                }
            }
            Err(e) => self.message(format!("Error: {e:#}")),
        }
    }

    /// Is this file already loaded as a bank (true) / monitor (false)?
    fn is_loaded(&self, path: &Path, bank: bool) -> bool {
        self.files
            .iter()
            .any(|f| f.data.path == path && f.data.monitor_group.starts_with("bank") == bank)
    }

    fn load_file(&mut self, path: &Path) {
        if self.source_bank {
            let queued = self.pending_banks.iter().any(|p| p == path)
                || self.loading.as_ref().is_some_and(|j| j.path == path);
            if self.is_loaded(path, true) || queued {
                logger::log(format!("{} already loaded or queued as a detector bank", path.display()));
                return;
            }
            logger::log(format!("Queued detector bank load of {}", path.display()));
            self.pending_banks.push_back(path.to_path_buf());
            return;
        }
        if self.is_loaded(path, false) {
            logger::log(format!("{} already loaded (monitor)", path.display()));
            return;
        }
        logger::log(format!("Loading monitor data from {}", path.display()));
        match nexus::load_monitor(path) {
            Ok(data) => {
                logger::log(format!(
                    "Loaded {} ({}, total counts {}, trigger delay {})",
                    data.file_name,
                    data.monitor_group,
                    data.total_counts,
                    data.trig_delay_us.map(|d| format!("{d} µs")).unwrap_or_else(|| "none".to_owned())
                ));
                self.add_loaded(data)
            }
            Err(e) => self.message(format!("Error: {e:#}")),
        }
    }

    fn add_loaded(&mut self, data: MonitorData) {
        // Remember the nexus/ folder of this file's IPTS for the next dialog.
        self.last_dir = ipts_of_path(&data.path)
            .and_then(|s| s.strip_prefix("IPTS-")?.parse().ok())
            .map(ipts_nexus_dir)
            .or_else(|| data.path.parent().map(Path::to_path_buf));
        self.recent.retain(|p| *p != data.path);
        self.recent.insert(0, data.path.clone());
        self.recent.truncate(MAX_RECENT);
        save_recent_files(&self.recent);
        self.files.push(LoadedFile {
            data,
            series: Series::default(),
        });
        self.computed_with = None;
    }

    /// Start the next queued bank load and collect the result of the running one.
    fn poll_bank_loading(&mut self, ctx: &egui::Context) {
        if self.loading.is_none() {
            if let Some(path) = self.pending_banks.pop_front() {
                let progress = Arc::new(nexus::LoadProgress::default());
                let (tx, rx) = mpsc::channel();
                let thread_progress = Arc::clone(&progress);
                let thread_path = path.clone();
                logger::log(format!("Detector bank load started on a background thread: {}", path.display()));
                std::thread::spawn(move || {
                    let _ = tx.send(nexus::load_bank(&thread_path, &thread_progress));
                });
                self.loading = Some(LoadJob {
                    file_name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string()),
                    path,
                    rx,
                    progress,
                });
            }
        }
        if let Some(job) = self.loading.take() {
            match job.rx.try_recv() {
                Ok(Ok(data)) => {
                    self.message(format!(
                        "Loaded {} ({}, total counts {})",
                        data.file_name, data.monitor_group, data.total_counts
                    ));
                    self.add_loaded(data);
                }
                Ok(Err(e)) => self.message(format!("Error: {e:#}")),
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                    self.loading = Some(job);
                }
                Err(mpsc::TryRecvError::Disconnected) => self.message(format!("Error: bank load of {} failed", job.file_name)),
            }
        }
    }

    fn recompute_if_needed(&mut self) {
        if self.computed_with.as_ref() == Some(&self.settings) {
            return;
        }
        for file in &mut self.files {
            file.series = histogram(&file.data, &self.settings);
        }
        self.computed_with = Some(self.settings.clone());
    }

    fn open_files_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("NeXus", &["h5", "nxs", "hdf5"])
            .add_filter("All files", &["*"]);
        let start_dir = self
            .current_ipts()
            .map(ipts_nexus_dir)
            .or_else(|| self.last_dir.clone())
            .unwrap_or_else(|| PathBuf::from(VENUS_ROOT));
        if start_dir.is_dir() {
            dialog = dialog.set_directory(&start_dir);
        }
        if let Some(paths) = dialog.pick_files() {
            logger::log(format!("Open NeXus file(s): {} file(s) picked", paths.len()));
            for p in paths {
                self.load_file(&p);
            }
        } else {
            logger::log("Open NeXus file(s): dialog cancelled");
        }
    }

    /// Open a file in the NeXus Viewer tool (separate app, own window).
    fn open_in_nexus_viewer(&mut self, path: &Path) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        logger::log(format!("Launching {NEXUS_VIEWER_LAUNCHER} {}", path.display()));
        match std::process::Command::new(NEXUS_VIEWER_LAUNCHER)
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                // Reap the child when it exits so it never lingers as a zombie.
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                self.message(format!("Opened {name} in NeXus Viewer"));
            }
            Err(e) => self.message(format!("Error: cannot launch NeXus Viewer: {e}")),
        }
    }

    fn export_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new();
        if let Some(dir) = &self.last_dir {
            dialog = dialog.set_directory(dir);
        }
        let Some(folder) = dialog.pick_folder() else {
            logger::log("Export CSV: dialog cancelled");
            return;
        };
        logger::log(format!(
            "Export CSV of {} file(s) to {} ({})",
            self.files.len(),
            folder.display(),
            self.settings.summary()
        ));
        for file in &self.files {
            match export_csv(&folder, file, &self.settings) {
                Ok(path) => {
                    logger::log(format!("Exported {}", path.display()));
                    self.messages.push(format!("Exported {}", path.display()));
                }
                Err(e) => {
                    logger::error(format!("Export error ({}): {e:#}", file.data.file_name));
                    self.messages.push(format!("Export error: {e:#}"));
                }
            }
        }
    }
}

/// All-events histogram of in-memory monitor events, plus the zero-charge
/// filtered histogram when pulse data is present. Returns (bin, counts,
/// Some((filtered counts, pulses with charge > 0))).
fn histogram_raw(
    events_us: &[f32],
    data: &MonitorData,
    settings: &Settings,
) -> (f64, Vec<f64>, Option<(Vec<f64>, usize)>) {
    let bin = settings.bin_size_us.max(0.001);
    let n_bins = (settings.max_tof_us / bin).floor() as usize;

    let bin_index = |e: f32| {
        let e = e as f64;
        (e >= 0.0)
            .then(|| (e / bin) as usize)
            .filter(|&idx| idx < n_bins)
    };

    let mut counts = vec![0.0_f64; n_bins];
    for &e in events_us {
        if let Some(idx) = bin_index(e) {
            counts[idx] += 1.0;
        }
    }

    // Histogram only the events of pulses with proton charge > 0.
    let mut filtered = None;
    let n_pulses = data.pulse_charge_c.len().min(data.event_index.len());
    if n_pulses > 0 {
        let mut good = vec![0.0_f64; n_bins];
        let mut n_good = 0_usize;
        for i in 0..n_pulses {
            if data.pulse_charge_c[i] <= 0.0 {
                continue;
            }
            n_good += 1;
            let start = (data.event_index[i] as usize).min(events_us.len());
            let end = if i + 1 < n_pulses {
                (data.event_index[i + 1] as usize).min(events_us.len())
            } else {
                events_us.len()
            };
            for &e in &events_us[start..end] {
                if let Some(idx) = bin_index(e) {
                    good[idx] += 1.0;
                }
            }
        }
        if n_good > 0 {
            filtered = Some((good, n_good));
        }
    }
    (bin, counts, filtered)
}

/// Rebin the fine pre-binned histograms of a streamed detector bank. The
/// requested bin size is snapped to a multiple of the fine bin width.
fn histogram_fine(
    all: &[f64],
    good: &[f64],
    good_pulses: usize,
    settings: &Settings,
) -> (f64, Vec<f64>, Option<(Vec<f64>, usize)>) {
    let step = (settings.bin_size_us.max(nexus::FINE_BIN_US) / nexus::FINE_BIN_US).round() as usize;
    let step = step.max(1);
    let bin = step as f64 * nexus::FINE_BIN_US;
    let n_bins = ((settings.max_tof_us / bin).floor() as usize).min(all.len() / step);
    let rebin = |fine: &[f64]| -> Vec<f64> {
        (0..n_bins)
            .map(|i| fine[i * step..(i + 1) * step].iter().sum())
            .collect()
    };
    let counts = rebin(all);
    let filtered = (good_pulses > 0).then(|| (rebin(good), good_pulses));
    (bin, counts, filtered)
}

fn histogram(data: &MonitorData, settings: &Settings) -> Series {
    let (bin, counts, filtered) = match &data.events {
        EventData::Raw(events_us) => histogram_raw(events_us, data, settings),
        EventData::Fine {
            all,
            good,
            good_pulses,
        } => histogram_fine(all, good, *good_pulses, settings),
    };

    let distance_cm = settings.distance_source_monitor_m * 100.0;
    let (offset_us, offset_source) = settings.monitor_offset_for(data);
    let tof_us: Vec<f64> = (0..counts.len())
        .map(|i| i as f64 * bin + offset_us)
        .collect();
    let lambda_angstroms: Vec<f64> = tof_us
        .iter()
        .map(|&t| LAMBDA_FACTOR * t / distance_cm)
        .collect();

    // Proton-charge normalization: counts / total charge of the run.
    let per_charge = data
        .total_pcharge_c
        .filter(|&pc| pc > 0.0)
        .map(|pc| counts.iter().map(|&c| c / pc).collect());

    // banktools.py normalization: scale the zero-charge filtered histogram to
    // counts/(s·pulse) (instantCountrate) and counts/(MW·s·Å) (spectrumCountRate).
    let mut rate = None;
    let mut spectral = None;
    let mut good_pulses = None;
    if let Some((good, n_good)) = filtered {
        let per_s_pulse = 1.0 / (bin * 1e-6 * n_good as f64);
        let d_lambda = bin * LAMBDA_FACTOR / distance_cm;
        let per_mw_s_angstrom =
            BANKTOOLS_PULSES_PER_S / BANKTOOLS_BEAM_MW / (d_lambda * n_good as f64);
        rate = Some(good.iter().map(|&c| c * per_s_pulse).collect());
        spectral = Some(good.iter().map(|&c| c * per_mw_s_angstrom).collect());
        good_pulses = Some(n_good);
    }

    Series {
        offset_us,
        offset_source,
        tof_us,
        lambda_angstroms,
        counts,
        per_charge,
        rate,
        spectral,
        good_pulses,
    }
}

fn export_csv(folder: &Path, file: &LoadedFile, settings: &Settings) -> Result<PathBuf> {
    let base = file
        .data
        .file_name
        .split('.')
        .next()
        .unwrap_or(&file.data.file_name);
    let time_stamp = chrono::Local::now().format("%Y-%m-%d_%Hh%Mm%Ss");
    let group = &file.data.monitor_group;
    let label = if group.starts_with("bank") {
        group.trim_end_matches("_events")
    } else {
        "monitor"
    };
    let out_path = folder.join(format!("{base}_{label}_data_{time_stamp}.csv"));

    let per_charge = file.series.per_charge.as_deref();
    let normalized = file.series.rate.as_deref().zip(file.series.spectral.as_deref());

    let mut out = String::new();
    out.push_str("# tof (us), lambda (Angstroms), Counts");
    if per_charge.is_some() {
        out.push_str(", counts/C");
    }
    if normalized.is_some() {
        out.push_str(", rate (counts/s/pulse), spectral (counts/MW/s/Angstrom)");
    }
    out.push('\n');
    out.push_str(&format!("# nexus: {}\n", file.data.file_name));
    if let Some(start) = &file.data.start_time {
        out.push_str(&format!("# acquired: {start}\n"));
    }
    out.push_str(&format!("# monitor group: {}\n", file.data.monitor_group));
    out.push_str(&format!(
        "# distance source-monitor (m): {}\n",
        settings.distance_source_monitor_m
    ));
    out.push_str(&format!("# bin size (us): {}\n", settings.bin_size_us));
    out.push_str(&format!(
        "# monitor offset (us): {} ({})\n",
        file.series.offset_us,
        match file.series.offset_source {
            OffsetSource::File => format!("DASlogs/{}", nexus::TRIG_DELAY_PV),
            OffsetSource::Manual => "manual".to_owned(),
        }
    ));
    out.push_str(&format!("# total counts: {}\n", file.data.total_counts));
    if let Some(pcharge) = file.data.total_pcharge_c {
        out.push_str(&format!("# total proton charge (C): {pcharge}\n"));
    }
    if let Some(freq) = file.data.frequency_hz {
        out.push_str(&format!("# frequency (Hz): {freq}\n"));
    }
    if let Some(n_good) = file.series.good_pulses {
        out.push_str(&format!("# pulses with proton charge > 0: {n_good}\n"));
    }
    for (i, ((t, l), c)) in file
        .series
        .tof_us
        .iter()
        .zip(&file.series.lambda_angstroms)
        .zip(&file.series.counts)
        .enumerate()
    {
        out.push_str(&format!("{t},{l:.6},{c:.0}"));
        if let Some(pc) = per_charge {
            out.push_str(&format!(",{:.6}", pc[i]));
        }
        if let Some((rate, spectral)) = normalized {
            out.push_str(&format!(",{:.6},{:.6}", rate[i], spectral[i]));
        }
        out.push('\n');
    }
    std::fs::write(&out_path, out)?;
    Ok(out_path)
}

/// y value shown on a log plot: log10(y), zeros clamped to `floor`.
fn log_display(y: f64, floor: f64) -> f64 {
    y.max(floor).log10()
}

fn format_log_tick(value: f64) -> String {
    let v = 10f64.powf(value);
    if v >= 1.0 {
        format!("{v:.0}")
    } else if v >= 0.01 {
        format!("{v:.2}")
    } else {
        format!("{v:.0e}")
    }
}

/// Draw one y-vs-x plot for all files, with an optional log y axis.
fn counts_plot(
    id: &str,
    x_label: &str,
    y_label: &str,
    height: f32,
    log_y: bool,
    ui: &mut egui::Ui,
    series: &[(&String, &Vec<f64>, &Vec<f64>)],
) {
    // Log-plot substitute for zero: half the smallest positive value plotted.
    let floor = series
        .iter()
        .flat_map(|(_, _, ys)| ys.iter())
        .filter(|&&y| y > 0.0)
        .fold(f64::INFINITY, |a, &b| a.min(b))
        .min(1.0)
        / 2.0;
    let mut plot = Plot::new(id)
        .legend(Legend::default())
        .height(height)
        .x_axis_label(x_label)
        .y_axis_label(if log_y {
            format!("{y_label} (log)")
        } else {
            y_label.to_owned()
        });
    if log_y {
        let x_label = x_label.to_owned();
        let y_label = y_label.to_owned();
        plot = plot
            .y_grid_spacer(log_grid_spacer(10))
            .y_axis_formatter(|mark, _range| format_log_tick(mark.value))
            .label_formatter(move |pos| {
                let (name, point) = match pos {
                    HoverPosition::NearDataPoint {
                        plot_name,
                        position,
                        ..
                    } => (*plot_name, position),
                    HoverPosition::Elsewhere { position } => ("", position),
                };
                let y = 10f64.powf(point.y);
                let line = format!("{x_label} = {:.4}\n{y_label} = {y:.4}", point.x);
                Some(if name.is_empty() {
                    line
                } else {
                    format!("{name}\n{line}")
                })
            });
    }
    plot.show(ui, |plot_ui| {
        // Only the visible x range is drawn at full detail (see `decimate`).
        let bounds = plot_ui.plot_bounds();
        let (x_min, x_max) = (bounds.min()[0], bounds.max()[0]);
        for (name, xs, ys) in series {
            let points = decimate(xs, ys, x_min, x_max, |y| {
                if log_y { log_display(y, floor) } else { y }
            });
            plot_ui.line(Line::new(*name, PlotPoints::from(points)));
        }
    });
}

/// Min/max buckets drawn for the visible x range of a line.
const VISIBLE_BUCKETS: usize = 2048;
/// Min/max buckets drawn for each off-screen side of a line (kept so that
/// auto-bounds / zoom reset still see the full extent of the data).
const HIDDEN_BUCKETS: usize = 256;

/// Reduce a line to at most a few thousand points for display. A fine bin
/// size gives ~10^6 points per line, and several such lines overflow the GPU
/// index buffer (wgpu panics above 256 MB). Each bucket keeps its minimum and
/// maximum, so peaks and dips survive, and zooming in restores full detail
/// because the buckets always span the visible x range. `xs` must be sorted.
fn decimate(
    xs: &[f64],
    ys: &[f64],
    x_min: f64,
    x_max: f64,
    map_y: impl Fn(f64) -> f64,
) -> Vec<[f64; 2]> {
    let n = xs.len().min(ys.len());
    let (xs, ys) = (&xs[..n], &ys[..n]);
    // No usable bounds yet (first frame): treat everything as visible.
    let (lo, hi) = if x_min.is_finite() && x_max.is_finite() && x_min < x_max {
        let lo = xs.partition_point(|&x| x < x_min);
        (lo, xs.partition_point(|&x| x <= x_max).max(lo))
    } else {
        (0, n)
    };

    let mut out = Vec::with_capacity(4 * (VISIBLE_BUCKETS + 2 * HIDDEN_BUCKETS));
    let mut push = |range: std::ops::Range<usize>, buckets: usize| {
        if range.len() <= 2 * buckets {
            out.extend(range.map(|i| [xs[i], map_y(ys[i])]));
            return;
        }
        let size = range.len().div_ceil(buckets);
        let mut start = range.start;
        while start < range.end {
            let end = (start + size).min(range.end);
            let (mut i_min, mut i_max) = (start, start);
            for i in start..end {
                if ys[i] < ys[i_min] {
                    i_min = i;
                }
                if ys[i] > ys[i_max] {
                    i_max = i;
                }
            }
            let (first, second) = (i_min.min(i_max), i_min.max(i_max));
            out.push([xs[first], map_y(ys[first])]);
            if second != first {
                out.push([xs[second], map_y(ys[second])]);
            }
            start = end;
        }
    };
    push(0..lo, HIDDEN_BUCKETS);
    push(lo..hi, VISIBLE_BUCKETS);
    push(hi..n, HIDDEN_BUCKETS);
    out
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_bank_loading(ui.ctx());
        self.recompute_if_needed();

        egui::Panel::left("settings")
            .default_size(330.0)
            .show(ui, |ui| {
                // The settings column can outgrow a short window (or the
                // large-text mode); scroll instead of clipping its bottom.
                egui::ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.settings_content(ui));
            });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.files.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label("Open one or more NeXus files to display the monitor signal");
                });
                return;
            }

// Both plots adapt to the window height; it is measured before
            // entering the scroll area — inside one the available height is
            // unbounded — and the minimum plot heights in the helper are
            // what make the scroll bar appear on short windows.
            let panel_h = ui.available_height();
            egui::ScrollArea::vertical()
                .id_salt("plots_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| self.plots_content(ui, panel_h));
        });
    }
}

impl App {
    /// The settings column (the whole left panel body); its own method so
    /// the panel can wrap it in a scroll area.
    fn settings_content(&mut self, ui: &mut egui::Ui) {
                ui.add_space(4.0);
                let logo = self
                    .logo
                    .get_or_insert_with(|| {
                        let img = decode_logo().map_or_else(
                            || egui::ColorImage::example(),
                            |img| {
                                let (w, h) = img.dimensions();
                                egui::ColorImage::from_rgba_unmultiplied(
                                    [w as usize, h as usize],
                                    img.as_raw(),
                                )
                            },
                        );
                        ui.ctx().load_texture("imaging_logo", img, Default::default())
                    })
                    .clone();
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Image::new(&logo).fit_to_exact_size(egui::vec2(42.0, 42.0)),
                    )
                    .on_hover_text("ORNL Neutron Imaging");
                    ui.heading("VENUS Monitor");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        egui::global_theme_preference_switch(ui);
                        zoom::toggle_button(ui);
                    });
                });
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("IPTS");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.ipts_input)
                            .hint_text("(any)")
                            .desired_width(70.0),
                    );
                    egui::ComboBox::from_id_salt("ipts_combo")
                        .selected_text("")
                        .width(24.0)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(self.ipts_input.is_empty(), "(any)").clicked()
                            {
                                logger::log("IPTS: any");
                                self.ipts_input.clear();
                            }
                            for &ipts in &self.ipts_list {
                                let selected = self.current_ipts() == Some(ipts);
                                if ui
                                    .selectable_label(selected, format!("IPTS-{ipts}"))
                                    .clicked()
                                {
                                    logger::log(format!("IPTS: IPTS-{ipts}"));
                                    self.ipts_input = ipts.to_string();
                                }
                            }
                        });
                    match self.current_ipts() {
                        Some(ipts) if !self.ipts_list.contains(&ipts) => {
                            ui.label(
                                egui::RichText::new("not found")
                                    .color(ui.visuals().error_fg_color)
                                    .small(),
                            );
                        }
                        None if !self.ipts_input.trim().is_empty() => {
                            ui.label(
                                egui::RichText::new("bad number")
                                    .color(ui.visuals().error_fg_color)
                                    .small(),
                            );
                        }
                        _ => {}
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Source");
                    let before = self.source_bank;
                    ui.selectable_value(&mut self.source_bank, false, "Monitor");
                    ui.selectable_value(&mut self.source_bank, true, "Detector bank")
                        .on_hover_text(
                            "First non-empty /entry/bank*_events group.\n\
                             Bank files can hold billions of events: they are\n\
                             streamed once into 0.1 µs bins on a background\n\
                             thread (minutes for large runs).",
                        );
                    if self.source_bank != before {
                        logger::log(format!(
                            "Source: {}",
                            if self.source_bank { "detector bank" } else { "monitor" }
                        ));
                    }
                });

                ui.add_space(4.0);
                if ui.button("📂 Open NeXus file(s)…").clicked() {
                    self.open_files_dialog();
                }

                if let Some(job) = &self.loading {
                    ui.add_space(4.0);
                    let fraction = job.progress.fraction();
                    let text = match fraction {
                        Some(f) => format!("Loading {} — {:.0}%", job.file_name, f * 100.0),
                        None => format!("Loading {}…", job.file_name),
                    };
                    ui.add(egui::ProgressBar::new(fraction.unwrap_or(0.0)).text(text));
                    if !self.pending_banks.is_empty() {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} more bank load(s) queued",
                                self.pending_banks.len()
                            ))
                            .weak()
                            .small(),
                        );
                    }
                }

                if !self.recent.is_empty() {
                    ui.add_space(4.0);
                    let mut picked: Option<PathBuf> = None;
                    let mut clear_recent = false;
                    egui::ComboBox::from_id_salt("recent_combo")
                        .selected_text("🕘 Recent NeXus files…")
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for path in &self.recent {
                                let name = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("?");
                                let label = match ipts_of_path(path) {
                                    Some(ipts) => format!("{name}  ({ipts})"),
                                    None => name.to_owned(),
                                };
                                let already = self.files.iter().any(|f| f.data.path == *path);
                                if ui
                                    .add_enabled(
                                        !already,
                                        egui::Button::selectable(already, label),
                                    )
                                    .on_hover_text(path.display().to_string())
                                    .clicked()
                                {
                                    picked = Some(path.clone());
                                }
                            }
                            ui.separator();
                            if ui.selectable_label(false, "Clear recent list").clicked() {
                                clear_recent = true;
                            }
                        });
                    if let Some(path) = picked {
                        logger::log(format!("Recent: picked {}", path.display()));
                        self.load_file(&path);
                    }
                    if clear_recent {
                        logger::log("Recent list cleared");
                        self.recent.clear();
                        save_recent_files(&self.recent);
                    }
                }

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Run(s)");
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.run_input)
                            .hint_text("e.g. 23600, 23610-23612")
                            .desired_width(160.0),
                    );
                    let submitted =
                        edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button("Load").clicked() || submitted) && !self.run_input.is_empty() {
                        self.load_runs();
                    }
                });

                ui.add_space(4.0);
                if !self.files.is_empty() && ui.button("Clear all").clicked() {
                    logger::log(format!("Clear all: {} file(s) removed", self.files.len()));
                    self.files.clear();
                    self.computed_with = None;
                }

                ui.add_space(8.0);
                ui.separator();
                ui.label(egui::RichText::new("Settings").strong());
                ui.add_space(4.0);

                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Bin size (µs)");
                        let bin = ui.add(
                            egui::Slider::new(&mut self.settings.bin_size_us, 0.1..=10_000.0)
                                .logarithmic(true),
                        );
                        if bin.drag_stopped() || bin.lost_focus() {
                            logger::log(format!("Bin size: {} µs", self.settings.bin_size_us));
                        }
                        ui.end_row();

                        ui.label("Max TOF (µs)");
                        let max_tof = ui.add(egui::Slider::new(
                            &mut self.settings.max_tof_us,
                            SNS_FRAME_US..=5.0 * SNS_FRAME_US,
                        ));
                        if max_tof.drag_stopped() || max_tof.lost_focus() {
                            logger::log(format!("Max TOF: {} µs", self.settings.max_tof_us));
                        }
                        ui.end_row();

                        ui.label("Distance source–monitor (m)");
                        let distance = ui.add(
                            egui::DragValue::new(&mut self.settings.distance_source_monitor_m)
                                .speed(0.01)
                                .range(0.1..=100.0),
                        );
                        if distance.drag_stopped() || distance.lost_focus() {
                            logger::log(format!(
                                "Distance source-monitor: {} m",
                                self.settings.distance_source_monitor_m
                            ));
                        }
                        ui.end_row();

                        ui.label("Monitor offset (µs)");
                        ui.vertical(|ui| {
                            if ui
                                .checkbox(&mut self.settings.offset_from_file, "From file")
                                .on_hover_text(format!(
                                    "Use each file's own beam monitor trigger delay\n\
                                     (DAS log {}) as the offset added to the\n\
                                     recorded event time. Files without that log\n\
                                     fall back to the manual value below.",
                                    nexus::TRIG_DELAY_PV
                                ))
                                .changed()
                            {
                                logger::log(format!(
                                    "Monitor offset from file: {}",
                                    self.settings.offset_from_file
                                ));
                            }
                            let offset = ui
                                .add_enabled(
                                    !self.settings.offset_from_file,
                                    egui::DragValue::new(&mut self.settings.monitor_offset_us)
                                        .speed(1.0),
                                )
                                .on_hover_text(
                                    "Manual offset added to the recorded event time before\n\
                                     computing TOF and lambda (frame delay, e.g. 11394 µs).\n\
                                     Untick \"From file\" to edit.",
                                );
                            if offset.drag_stopped() || offset.lost_focus() {
                                logger::log(format!(
                                    "Manual monitor offset: {} µs",
                                    self.settings.monitor_offset_us
                                ));
                            }
                        });
                        ui.end_row();

                        ui.label("Log counts axis");
                        if ui.checkbox(&mut self.settings.log_y, "").changed() {
                            logger::log(format!("Log counts axis: {}", self.settings.log_y));
                        }
                        ui.end_row();

                        ui.label("Normalize");
                        ui.vertical(|ui| {
                            let before = self.settings.normalize;
                            ui.selectable_value(
                                &mut self.settings.normalize,
                                Normalization::None,
                                "None",
                            );
                            ui.selectable_value(
                                &mut self.settings.normalize,
                                Normalization::ProtonCharge,
                                "Proton charge",
                            )
                            .on_hover_text(
                                "Divide the counts by the total proton charge of\n\
                                 the run (/entry/proton_charge): plots show counts/C.",
                            );
                            ui.selectable_value(
                                &mut self.settings.normalize,
                                Normalization::Banktools,
                                "banktools",
                            )
                            .on_hover_text(
                                "Count-rate normalization after Matt Frost's banktools.py:\n\
                                 events from pulses with zero proton charge are dropped;\n\
                                 TOF plot shows counts/(s·pulse), lambda plot shows\n\
                                 counts/(MW·s·Å) assuming 59.9 pulses/s at 1.4 MW.",
                            );
                            if self.settings.normalize != before {
                                logger::log(format!("Normalize: {}", match self.settings.normalize {
                                    Normalization::None => "none",
                                    Normalization::ProtonCharge => "proton charge",
                                    Normalization::Banktools => "banktools",
                                }));
                            }
                        });
                        ui.end_row();
                    });
                for file in &self.files {
                    let missing = match self.settings.normalize {
                        Normalization::None => false,
                        Normalization::ProtonCharge => file.series.per_charge.is_none(),
                        Normalization::Banktools => file.series.good_pulses.is_none(),
                    };
                    if missing {
                        ui.label(
                            egui::RichText::new(format!(
                                "{}: no proton charge data, showing raw counts",
                                file.data.file_name
                            ))
                            .color(ui.visuals().warn_fg_color)
                            .small(),
                        );
                    }
                }

                ui.add_space(8.0);
                ui.separator();
                ui.label(egui::RichText::new("Loaded files").strong());
                ui.add_space(4.0);

                let mut to_remove = None;
                let mut to_view: Option<PathBuf> = None;
                for (i, file) in self.files.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let trash =
                            egui::RichText::new("🗑").color(ui.visuals().error_fg_color);
                        if ui
                            .small_button(trash)
                            .on_hover_text("Remove this file")
                            .clicked()
                        {
                            to_remove = Some(i);
                        }
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(&file.data.file_name).strong());
                                if ui
                                    .small_button("🔍")
                                    .on_hover_text("Open this file in the NeXus Viewer tool")
                                    .clicked()
                                {
                                    to_view = Some(file.data.path.clone());
                                }
                            });
                            if let Some(start) = &file.data.start_time {
                                ui.label(format!("Acquired: {}", format_start_time(start)))
                                    .on_hover_text(start);
                            }
                            let ipts = ipts_of_path(&file.data.path)
                                .unwrap_or_else(|| "IPTS ?".to_owned());
                            let pcharge = file
                                .data
                                .total_pcharge_c
                                .map(|c| format!(" — {c:.3} C"))
                                .unwrap_or_default();
                            let freq = file
                                .data
                                .frequency_hz
                                .map(|f| format!(" — {f:.1} Hz"))
                                .unwrap_or_default();
                            ui.label(format!(
                                "{ipts} — {} — total counts: {}{pcharge}{freq}",
                                file.data.monitor_group, file.data.total_counts
                            ));
                            let offset = match file.series.offset_source {
                                OffsetSource::File => format!(
                                    "Trigger delay: {:.2} µs (from file, used as offset)",
                                    file.series.offset_us
                                ),
                                OffsetSource::Manual => match file.data.trig_delay_us {
                                    Some(delay) => format!(
                                        "Trigger delay: {delay:.2} µs (file) — manual offset {} µs used",
                                        file.series.offset_us
                                    ),
                                    None => format!(
                                        "No trigger delay in file — manual offset {} µs used",
                                        file.series.offset_us
                                    ),
                                },
                            };
                            ui.label(offset)
                                .on_hover_text(format!("DAS log {}", nexus::TRIG_DELAY_PV));
                        });
                    });
                }
                if let Some(i) = to_remove {
                    let removed = self.files.remove(i);
                    logger::log(format!("Removed {} ({})", removed.data.path.display(), removed.data.monitor_group));
                }
                if let Some(path) = to_view {
                    self.open_in_nexus_viewer(&path);
                }
                if self.files.is_empty() {
                    ui.label(egui::RichText::new("No file loaded").weak());
                }

                ui.add_space(8.0);
                ui.separator();
                if ui
                    .add_enabled(
                        !self.files.is_empty(),
                        egui::Button::new("💾 Export CSV…"),
                    )
                    .clicked()
                {
                    self.export_dialog();
                }

                if !self.messages.is_empty() {
                    ui.add_space(8.0);
                    ui.separator();
                    egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                        for msg in self.messages.iter().rev() {
                            let color = if msg.starts_with("Error") || msg.contains("error") {
                                ui.visuals().error_fg_color
                            } else {
                                ui.visuals().weak_text_color()
                            };
                            ui.label(egui::RichText::new(msg).color(color).small());
                        }
                    });
                }
    }

    /// The TOF and lambda plots, splitting the measured panel height.
    fn plots_content(&mut self, ui: &mut egui::Ui, panel_h: f32) {
            let plot_height = ((panel_h - 12.0) / 2.0).max(140.0);
            let log_y = self.settings.log_y;
            let normalize = self.settings.normalize;

            // With normalization on, files without proton charge data fall
            // back to raw counts (flagged in the settings panel).
            let tof_series: Vec<_> = self
                .files
                .iter()
                .map(|f| {
                    let ys = match normalize {
                        Normalization::None => &f.series.counts,
                        Normalization::ProtonCharge => {
                            f.series.per_charge.as_ref().unwrap_or(&f.series.counts)
                        }
                        Normalization::Banktools => {
                            f.series.rate.as_ref().unwrap_or(&f.series.counts)
                        }
                    };
                    (&f.data.file_name, &f.series.tof_us, ys)
                })
                .collect();
            counts_plot(
                "tof_plot",
                "TOF (µs)",
                match normalize {
                    Normalization::None => "Counts",
                    Normalization::ProtonCharge => "Counts/C",
                    Normalization::Banktools => "Counts/(s·pulse)",
                },
                plot_height,
                log_y,
                ui,
                &tof_series,
            );

            ui.add_space(8.0);

            let lambda_series: Vec<_> = self
                .files
                .iter()
                .map(|f| {
                    let ys = match normalize {
                        Normalization::None => &f.series.counts,
                        Normalization::ProtonCharge => {
                            f.series.per_charge.as_ref().unwrap_or(&f.series.counts)
                        }
                        Normalization::Banktools => {
                            f.series.spectral.as_ref().unwrap_or(&f.series.counts)
                        }
                    };
                    (&f.data.file_name, &f.series.lambda_angstroms, ys)
                })
                .collect();
            let lambda_height = (panel_h
                - ui.min_rect().height()
                - ui.spacing().item_spacing.y)
                .max(140.0);
            counts_plot(
                "lambda_plot",
                "Lambda (Å)",
                match normalize {
                    Normalization::None => "Counts",
                    Normalization::ProtonCharge => "Counts/C",
                    Normalization::Banktools => "Counts/(MW·s·Å)",
                },
                lambda_height,
                log_y,
                ui,
                &lambda_series,
            );
    }
}
