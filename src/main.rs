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

const VENUS_ROOT: &str = "/SNS/VENUS";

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

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1250.0, 850.0])
            .with_title("VENUS Monitor"),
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
        let series = histogram(&data.event_time_offset_us, &settings);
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bin_size_us: 100.0,
            distance_source_monitor_m: 25.0,
            monitor_offset_us: 0.0,
            max_tof_us: 3.0 * SNS_FRAME_US,
            log_y: true,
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
            }
            Err(e) => self.messages.push(format!("Error: {e:#}")),
        }
    }

    fn recompute_if_needed(&mut self) {
        if self.computed_with.as_ref() == Some(&self.settings) {
            return;
        }
        for file in &mut self.files {
            file.series = histogram(&file.data.event_time_offset_us, &self.settings);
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

fn histogram(events_us: &[f32], settings: &Settings) -> Series {
    let bin = settings.bin_size_us.max(0.001);
    let n_bins = (settings.max_tof_us / bin).floor() as usize;
    let mut counts = vec![0.0_f64; n_bins];
    for &e in events_us {
        let e = e as f64;
        if e >= 0.0 {
            let idx = (e / bin) as usize;
            if idx < n_bins {
                counts[idx] += 1.0;
            }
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
    Series {
        tof_us,
        lambda_angstroms,
        counts,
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

    let mut out = String::new();
    out.push_str("# tof (us), lambda (Angstroms), Counts\n");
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
    for ((t, l), c) in file
        .series
        .tof_us
        .iter()
        .zip(&file.series.lambda_angstroms)
        .zip(&file.series.counts)
    {
        out.push_str(&format!("{t},{l:.6},{c:.0}\n"));
    }
    std::fs::write(&out_path, out)?;
    Ok(out_path)
}

/// y value shown on a log plot: log10(counts), zeros clamped to 0.5 counts.
fn log_display(c: f64) -> f64 {
    c.max(0.5).log10()
}

fn format_log_tick(value: f64) -> String {
    let v = 10f64.powf(value);
    if v >= 1.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

/// Draw one counts-vs-x plot for all files, with an optional log counts axis.
fn counts_plot<'a>(
    id: &str,
    x_label: &str,
    height: f32,
    log_y: bool,
    ui: &mut egui::Ui,
    series: impl Iterator<Item = (&'a String, &'a Vec<f64>, &'a Vec<f64>)>,
) {
    let mut plot = Plot::new(id)
        .legend(Legend::default())
        .height(height)
        .x_axis_label(x_label)
        .y_axis_label(if log_y { "Counts (log)" } else { "Counts" });
    if log_y {
        let x_label = x_label.to_owned();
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
                let counts = 10f64.powf(point.y);
                let line = format!("{x_label} = {:.4}\ncounts = {:.1}", point.x, counts);
                Some(if name.is_empty() {
                    line
                } else {
                    format!("{name}\n{line}")
                })
            });
    }
    plot.show(ui, |plot_ui| {
        for (name, xs, counts) in series {
            let points: PlotPoints = xs
                .iter()
                .zip(counts)
                .map(|(&x, &c)| [x, if log_y { log_display(c) } else { c }])
                .collect();
            plot_ui.line(Line::new(name, points));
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
                ui.horizontal(|ui| {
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
                    });

                ui.add_space(8.0);
                ui.separator();
                ui.label(egui::RichText::new("Loaded files").strong());
                ui.add_space(4.0);

                let mut to_remove = None;
                for (i, file) in self.files.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.small_button("✕").clicked() {
                            to_remove = Some(i);
                        }
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new(&file.data.file_name).strong());
                            let ipts = ipts_of_path(&file.data.path)
                                .unwrap_or_else(|| "IPTS ?".to_owned());
                            ui.label(format!(
                                "{ipts} — {} — total counts: {}",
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

            counts_plot(
                "tof_plot",
                "TOF (µs)",
                plot_height,
                log_y,
                ui,
                self.files
                    .iter()
                    .map(|f| (&f.data.file_name, &f.series.tof_us, &f.series.counts)),
            );

            ui.add_space(8.0);

            let lambda_height = ui.available_height();
            counts_plot(
                "lambda_plot",
                "Lambda (Å)",
                lambda_height,
                log_y,
                ui,
                self.files.iter().map(|f| {
                    (
                        &f.data.file_name,
                        &f.series.lambda_angstroms,
                        &f.series.counts,
                    )
                }),
            );
        });
    }
}
