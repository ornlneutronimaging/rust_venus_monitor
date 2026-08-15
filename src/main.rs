//! VENUS monitor viewer: load one or more NeXus files, histogram the monitor
//! events and display counts vs TOF (µs) and vs wavelength (Å).
//! Rust port of the venus_monitor_hdf5.ipynb notebook.

mod nexus;

use anyhow::Result;
use eframe::egui;
use egui_plot::{log_grid_spacer, HoverPosition, Legend, Line, Plot, PlotPoints};
use nexus::MonitorData;
use std::path::{Path, PathBuf};

/// lambda(A) = LAMBDA_FACTOR * TOF(us) / distance(cm)
const LAMBDA_FACTOR: f64 = 0.3954;

const SNS_FRAME_US: f64 = 16_666.0; // one 60 Hz accelerator frame

// Constants used by the banktools.py (Matt Frost, ORNL-NTD) spectral
// count-rate normalization: 59.9 pulses/s at 1.4 MW beam power.
const BANKTOOLS_PULSES_PER_S: f64 = 59.9;
const BANKTOOLS_BEAM_MW: f64 = 1.4;

const VENUS_ROOT: &str = "/SNS/VENUS";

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
    let _ = std::fs::write(path, text);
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
  --bin-size <us>    histogram bin size in microseconds (default 100)
  --distance <m>     distance source-monitor in meters (default 25)
  --offset <us>      monitor offset in microseconds (default 0)
  --max-tof <us>     histogram upper bound in microseconds (default 49998)";

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    if args.iter().any(|a| a == "--export") {
        if let Err(e) = headless_export(&args) {
            eprintln!("Error: {e:#}");
            std::process::exit(1);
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
    eframe::run_native(
        "VENUS Monitor",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(&files)))),
    )
}

fn headless_export(args: &[String]) -> Result<()> {
    use anyhow::{bail, Context};

    let mut settings = Settings::default();
    let mut output_dir: Option<PathBuf> = None;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut runs: Vec<u32> = Vec::new();

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .with_context(|| format!("{name} requires a value"))
        };
        match arg.as_str() {
            "--export" => output_dir = Some(PathBuf::from(value("--export")?)),
            "--runs" => runs.extend(parse_runs(value("--runs")?)?),
            "--bin-size" => settings.bin_size_us = value("--bin-size")?.parse()?,
            "--distance" => settings.distance_source_monitor_m = value("--distance")?.parse()?,
            "--offset" => settings.monitor_offset_us = value("--offset")?.parse()?,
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
            files.push(path);
        }
    }
    if files.is_empty() {
        bail!("no NeXus file or run number given\n{USAGE}");
    }
    std::fs::create_dir_all(&output_dir)?;

    for path in &files {
        let data = nexus::load_monitor(path)?;
        let series = histogram(&data, &settings);
        let loaded = LoadedFile { data, series };
        let out = export_csv(&output_dir, &loaded, &settings)?;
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

#[derive(Clone, PartialEq)]
struct Settings {
    bin_size_us: f64,
    distance_source_monitor_m: f64,
    monitor_offset_us: f64,
    max_tof_us: f64,
    log_y: bool,
    /// banktools.py count-rate normalization (drop zero-charge pulses,
    /// counts/(s·pulse) vs TOF and counts/(MW·s·Å) vs lambda).
    normalize: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bin_size_us: 100.0,
            distance_source_monitor_m: 25.0,
            monitor_offset_us: 0.0,
            max_tof_us: 3.0 * SNS_FRAME_US,
            log_y: true,
            normalize: false,
        }
    }
}

/// Histogrammed data derived from one file with the current settings.
#[derive(Default, Clone)]
struct Series {
    /// Left bin edges in µs, monitor offset already subtracted.
    tof_us: Vec<f64>,
    lambda_angstroms: Vec<f64>,
    counts: Vec<f64>,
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

    fn load_run(&mut self, run: u32) {
        match find_run(&self.ipts_list, run) {
            Some((path, ipts)) => {
                self.messages
                    .push(format!("Run {run}: found in IPTS-{ipts}"));
                self.load_file(&path);
            }
            None => self
                .messages
                .push(format!("Error: run {run} not found in any VENUS IPTS")),
        }
    }

    fn load_runs(&mut self) {
        match parse_runs(&self.run_input) {
            Ok(runs) => {
                for run in runs {
                    self.load_run(run);
                }
            }
            Err(e) => self.messages.push(format!("Error: {e:#}")),
        }
    }

    fn load_file(&mut self, path: &Path) {
        if self.files.iter().any(|f| f.data.path == path) {
            return;
        }
        match nexus::load_monitor(path) {
            Ok(data) => {
                // Remember the nexus/ folder of this file's IPTS for the next dialog.
                self.last_dir = ipts_of_path(path)
                    .and_then(|s| s.strip_prefix("IPTS-")?.parse().ok())
                    .map(ipts_nexus_dir)
                    .or_else(|| path.parent().map(Path::to_path_buf));
                self.files.push(LoadedFile {
                    data,
                    series: Series::default(),
                });
                self.computed_with = None;
                self.recent.retain(|p| p != path);
                self.recent.insert(0, path.to_path_buf());
                self.recent.truncate(MAX_RECENT);
                save_recent_files(&self.recent);
            }
            Err(e) => self.messages.push(format!("Error: {e:#}")),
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
            for p in paths {
                self.load_file(&p);
            }
        }
    }

    fn export_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new();
        if let Some(dir) = &self.last_dir {
            dialog = dialog.set_directory(dir);
        }
        let Some(folder) = dialog.pick_folder() else {
            return;
        };
        for file in &self.files {
            match export_csv(&folder, file, &self.settings) {
                Ok(path) => self.messages.push(format!("Exported {}", path.display())),
                Err(e) => self.messages.push(format!("Export error: {e:#}")),
            }
        }
    }
}

fn histogram(data: &MonitorData, settings: &Settings) -> Series {
    let events_us = &data.event_time_offset_us;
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
    let distance_cm = settings.distance_source_monitor_m * 100.0;
    let tof_us: Vec<f64> = (0..n_bins)
        .map(|i| i as f64 * bin - settings.monitor_offset_us)
        .collect();
    let lambda_angstroms: Vec<f64> = tof_us
        .iter()
        .map(|&t| LAMBDA_FACTOR * t / distance_cm)
        .collect();

    // banktools.py normalization: histogram only the events of pulses with
    // proton charge > 0, then scale to counts/(s·pulse) (instantCountrate)
    // and counts/(MW·s·Å) (spectrumCountRate).
    let mut rate = None;
    let mut spectral = None;
    let mut good_pulses = None;
    let n_pulses = data.pulse_charge_c.len().min(data.event_index.len());
    if n_pulses > 0 {
        let mut filtered = vec![0.0_f64; n_bins];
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
                    filtered[idx] += 1.0;
                }
            }
        }
        if n_good > 0 {
            let per_s_pulse = 1.0 / (bin * 1e-6 * n_good as f64);
            let d_lambda = bin * LAMBDA_FACTOR / distance_cm;
            let per_mw_s_angstrom =
                BANKTOOLS_PULSES_PER_S / BANKTOOLS_BEAM_MW / (d_lambda * n_good as f64);
            rate = Some(filtered.iter().map(|&c| c * per_s_pulse).collect());
            spectral = Some(filtered.iter().map(|&c| c * per_mw_s_angstrom).collect());
            good_pulses = Some(n_good);
        }
    }

    Series {
        tof_us,
        lambda_angstroms,
        counts,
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
    let out_path = folder.join(format!("{base}_monitor_data_{time_stamp}.csv"));

    let normalized = file.series.rate.as_deref().zip(file.series.spectral.as_deref());

    let mut out = String::new();
    if normalized.is_some() {
        out.push_str(
            "# tof (us), lambda (Angstroms), Counts, \
             rate (counts/s/pulse), spectral (counts/MW/s/Angstrom)\n",
        );
    } else {
        out.push_str("# tof (us), lambda (Angstroms), Counts\n");
    }
    out.push_str(&format!("# nexus: {}\n", file.data.file_name));
    out.push_str(&format!("# monitor group: {}\n", file.data.monitor_group));
    out.push_str(&format!(
        "# distance source-monitor (m): {}\n",
        settings.distance_source_monitor_m
    ));
    out.push_str(&format!("# bin size (us): {}\n", settings.bin_size_us));
    out.push_str(&format!(
        "# monitor offset (us): {}\n",
        settings.monitor_offset_us
    ));
    out.push_str(&format!("# total counts: {}\n", file.data.total_counts));
    if let Some(pcharge) = file.data.total_pcharge_c {
        out.push_str(&format!("# total proton charge (C): {pcharge}\n"));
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
        match normalized {
            Some((rate, spectral)) => out.push_str(&format!(
                "{t},{l:.6},{c:.0},{:.6},{:.6}\n",
                rate[i], spectral[i]
            )),
            None => out.push_str(&format!("{t},{l:.6},{c:.0}\n")),
        }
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
        for (name, xs, ys) in series {
            let points: PlotPoints = xs
                .iter()
                .zip(ys.iter())
                .map(|(&x, &y)| [x, if log_y { log_display(y, floor) } else { y }])
                .collect();
            plot_ui.line(Line::new(*name, points));
        }
    });
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.recompute_if_needed();

        egui::Panel::left("settings")
            .default_size(330.0)
            .show(ui, |ui| {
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
                                self.ipts_input.clear();
                            }
                            for &ipts in &self.ipts_list {
                                let selected = self.current_ipts() == Some(ipts);
                                if ui
                                    .selectable_label(selected, format!("IPTS-{ipts}"))
                                    .clicked()
                                {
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
                if ui.button("📂 Open NeXus file(s)…").clicked() {
                    self.open_files_dialog();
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
                        self.load_file(&path);
                    }
                    if clear_recent {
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
                        ui.add(
                            egui::Slider::new(&mut self.settings.bin_size_us, 1.0..=10_000.0)
                                .logarithmic(true),
                        );
                        ui.end_row();

                        ui.label("Max TOF (µs)");
                        ui.add(egui::Slider::new(
                            &mut self.settings.max_tof_us,
                            SNS_FRAME_US..=5.0 * SNS_FRAME_US,
                        ));
                        ui.end_row();

                        ui.label("Distance source–monitor (m)");
                        ui.add(
                            egui::DragValue::new(&mut self.settings.distance_source_monitor_m)
                                .speed(0.01)
                                .range(0.1..=100.0),
                        );
                        ui.end_row();

                        ui.label("Monitor offset (µs)");
                        ui.add(
                            egui::DragValue::new(&mut self.settings.monitor_offset_us).speed(1.0),
                        );
                        ui.end_row();

                        ui.label("Log counts axis");
                        ui.checkbox(&mut self.settings.log_y, "");
                        ui.end_row();

                        ui.label("Normalize (banktools)").on_hover_text(
                            "Count-rate normalization after Matt Frost's banktools.py:\n\
                             events from pulses with zero proton charge are dropped;\n\
                             TOF plot shows counts/(s·pulse), lambda plot shows\n\
                             counts/(MW·s·Å) assuming 59.9 pulses/s at 1.4 MW.",
                        );
                        ui.checkbox(&mut self.settings.normalize, "");
                        ui.end_row();
                    });
                if self.settings.normalize {
                    for file in &self.files {
                        if file.series.good_pulses.is_none() {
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
                }

                ui.add_space(8.0);
                ui.separator();
                ui.label(egui::RichText::new("Loaded files").strong());
                ui.add_space(4.0);

                let mut to_remove = None;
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
                            ui.label(egui::RichText::new(&file.data.file_name).strong());
                            let ipts = ipts_of_path(&file.data.path)
                                .unwrap_or_else(|| "IPTS ?".to_owned());
                            let pcharge = file
                                .data
                                .total_pcharge_c
                                .map(|c| format!(" — {c:.3} C"))
                                .unwrap_or_default();
                            ui.label(format!(
                                "{ipts} — {} — total counts: {}{pcharge}",
                                file.data.monitor_group, file.data.total_counts
                            ));
                        });
                    });
                }
                if let Some(i) = to_remove {
                    self.files.remove(i);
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
                    egui::ScrollArea::vertical().show(ui, |ui| {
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
            });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.files.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label("Open one or more NeXus files to display the monitor signal");
                });
                return;
            }

            let plot_height = (ui.available_height() - 12.0) / 2.0;
            let log_y = self.settings.log_y;
            let normalize = self.settings.normalize;

            // With normalization on, files without proton charge data fall
            // back to raw counts (flagged in the settings panel).
            let tof_series: Vec<_> = self
                .files
                .iter()
                .map(|f| {
                    let ys = if normalize {
                        f.series.rate.as_ref().unwrap_or(&f.series.counts)
                    } else {
                        &f.series.counts
                    };
                    (&f.data.file_name, &f.series.tof_us, ys)
                })
                .collect();
            counts_plot(
                "tof_plot",
                "TOF (µs)",
                if normalize { "Counts/(s·pulse)" } else { "Counts" },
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
                    let ys = if normalize {
                        f.series.spectral.as_ref().unwrap_or(&f.series.counts)
                    } else {
                        &f.series.counts
                    };
                    (&f.data.file_name, &f.series.lambda_angstroms, ys)
                })
                .collect();
            let lambda_height = ui.available_height();
            counts_plot(
                "lambda_plot",
                "Lambda (Å)",
                if normalize {
                    "Counts/(MW·s·Å)"
                } else {
                    "Counts"
                },
                lambda_height,
                log_y,
                ui,
                &lambda_series,
            );
        });
    }
}
