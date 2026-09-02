//! Loading of monitor and detector-bank event data from SNS/VENUS NeXus
//! (HDF5) files.

use anyhow::{bail, Context, Result};
use hdf5_metno as hdf5;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Width of the fine pre-binning used for streamed detector banks.
pub const FINE_BIN_US: f64 = 0.1;
/// Upper TOF bound of the fine pre-binning: 5 SNS frames, the GUI slider max.
pub const FINE_MAX_US: f64 = 83_330.0;
const FINE_N_BINS: usize = (FINE_MAX_US / FINE_BIN_US) as usize;

/// Events read per HDF5 slab while streaming a bank (8M × f32 = 32 MB).
const STREAM_CHUNK: usize = 1 << 23;

/// Event data of one monitor or bank group.
pub enum EventData {
    /// All event TOFs in memory (monitors: small enough to re-histogram).
    Raw(Vec<f32>),
    /// Pre-binned at [`FINE_BIN_US`] (banks: billions of events, streamed once).
    Fine {
        /// Histogram of all events.
        all: Vec<f64>,
        /// Histogram of the events of pulses with proton charge > 0.
        good: Vec<f64>,
        /// Number of pulses with proton charge > 0; 0 = no pulse-charge data.
        good_pulses: usize,
    },
}

/// Progress of a streaming bank load, in events.
#[derive(Default)]
pub struct LoadProgress {
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl LoadProgress {
    /// Fraction done in 0..=1, or None before the total is known.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        (total > 0).then(|| self.done.load(Ordering::Relaxed) as f32 / total as f32)
    }
}

/// Event data read from one NeXus file (monitor or detector bank).
pub struct MonitorData {
    pub path: PathBuf,
    pub file_name: String,
    /// Name of the group used, e.g. "monitor1" or "bank100_events".
    pub monitor_group: String,
    /// Acquisition start time (/entry/start_time), ISO-8601 with offset.
    pub start_time: Option<String>,
    /// Source pulse frequency of the run in Hz
    /// (/entry/DASlogs/frequency/average_value).
    pub frequency_hz: Option<f64>,
    /// Beam monitor trigger delay in µs from the DAS log [`TRIG_DELAY_PV`]
    /// (/entry/DASlogs/BL10:Det:TH:BM1:TrigDelay/average_value); the offset to
    /// add to the recorded event time. None if the file has no such log.
    pub trig_delay_us: Option<f64>,
    pub events: EventData,
    pub total_counts: u64,
    /// Total proton charge of the run in Coulombs (/entry/proton_charge, pC).
    pub total_pcharge_c: Option<f64>,
    /// Proton charge of each pulse in Coulombs (DASlogs, pC); empty if absent
    /// or already folded into `EventData::Fine`.
    pub pulse_charge_c: Vec<f64>,
    /// Index of the first event of each pulse (event_index); empty if absent
    /// or already folded into `EventData::Fine`.
    pub event_index: Vec<u64>,
}

/// EPICS PV of the beam monitor trigger delay, stored under /entry/DASlogs.
pub const TRIG_DELAY_PV: &str = "BL10:Det:TH:BM1:TrigDelay";

/// First finite value of a DAS log, preferring `average_value` over `value`.
fn read_daslog(entry: &hdf5::Group, log: &str) -> Option<f64> {
    let group = entry.group("DASlogs").and_then(|g| g.group(log)).ok()?;
    for name in ["average_value", "value"] {
        if let Some(&v) = group
            .dataset(name)
            .and_then(|d| d.read_raw::<f64>())
            .ok()
            .as_ref()
            .and_then(|v| v.first())
        {
            if v.is_finite() {
                return Some(v);
            }
        }
    }
    None
}

fn read_trig_delay(entry: &hdf5::Group) -> Option<f64> {
    read_daslog(entry, TRIG_DELAY_PV)
}

fn read_total_pcharge(entry: &hdf5::Group) -> Option<f64> {
    entry
        .dataset("proton_charge")
        .and_then(|d| d.read_raw::<f64>())
        .ok()
        .and_then(|v| v.first().map(|&pc| pc / 1e12))
}

/// First element of a string dataset, whatever its HDF5 string flavor.
fn read_string(entry: &hdf5::Group, name: &str) -> Option<String> {
    use hdf5::types::{FixedAscii, FixedUnicode, VarLenAscii, VarLenUnicode};
    let dataset = entry.dataset(name).ok()?;
    if let Ok(v) = dataset.read_raw::<FixedAscii<256>>() {
        return v.first().map(|s| s.to_string());
    }
    if let Ok(v) = dataset.read_raw::<FixedUnicode<256>>() {
        return v.first().map(|s| s.to_string());
    }
    if let Ok(v) = dataset.read_raw::<VarLenAscii>() {
        return v.first().map(|s| s.to_string());
    }
    if let Ok(v) = dataset.read_raw::<VarLenUnicode>() {
        return v.first().map(|s| s.to_string());
    }
    None
}

fn read_start_time(entry: &hdf5::Group) -> Option<String> {
    read_string(entry, "start_time").filter(|s| !s.is_empty())
}

fn read_frequency(entry: &hdf5::Group) -> Option<f64> {
    let group = entry.group("DASlogs").and_then(|g| g.group("frequency")).ok()?;
    for name in ["average_value", "value"] {
        if let Some(&f) = group
            .dataset(name)
            .and_then(|d| d.read_raw::<f64>())
            .ok()
            .as_ref()
            .and_then(|v| v.first())
        {
            if f > 0.0 {
                return Some(f);
            }
        }
    }
    None
}

fn read_pulse_charge(entry: &hdf5::Group) -> Vec<f64> {
    entry
        .group("DASlogs")
        .and_then(|g| g.group("proton_charge"))
        .and_then(|g| g.dataset("value"))
        .and_then(|d| d.read_raw::<f64>())
        .map(|v| v.into_iter().map(|pc| pc / 1e12).collect())
        .unwrap_or_default()
}

/// Read the first non-empty `/entry/monitor*` group of the file.
pub fn load_monitor(path: &Path) -> Result<MonitorData> {
    let file = hdf5::File::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let entry = file.group("entry").context("no /entry group")?;

    let mut monitors: Vec<String> = entry
        .member_names()
        .context("cannot list /entry members")?
        .into_iter()
        .filter(|n| n.starts_with("monitor"))
        .collect();
    monitors.sort();

    if monitors.is_empty() {
        bail!("no /entry/monitor* group in {}", path.display());
    }

    for name in &monitors {
        let group = entry.group(name)?;
        let dataset = match group.dataset("event_time_offset") {
            Ok(d) => d,
            Err(_) => continue,
        };
        if dataset.size() == 0 {
            continue;
        }

        // event_time_offset is normally stored as native f32 (microseconds)
        let events: Vec<f32> = match dataset.read_raw::<f32>() {
            Ok(v) => v,
            Err(_) => dataset
                .read_raw::<f64>()
                .context("event_time_offset has unexpected dtype")?
                .into_iter()
                .map(|v| v as f32)
                .collect(),
        };

        let total_counts = group
            .dataset("total_counts")
            .and_then(|d| d.read_raw::<u64>())
            .ok()
            .and_then(|v| v.first().copied())
            .unwrap_or(events.len() as u64);

        // Proton charge and pulse structure (used for count-rate normalization,
        // after Matt Frost's banktools.py). All optional: older files may lack them.
        let event_index: Vec<u64> = group
            .dataset("event_index")
            .and_then(|d| d.read_raw::<u64>())
            .unwrap_or_default();

        return Ok(MonitorData {
            path: path.to_path_buf(),
            file_name: file_name_of(path),
            monitor_group: name.clone(),
            start_time: read_start_time(&entry),
            frequency_hz: read_frequency(&entry),
            trig_delay_us: read_trig_delay(&entry),
            events: EventData::Raw(events),
            total_counts,
            total_pcharge_c: read_total_pcharge(&entry),
            pulse_charge_c: read_pulse_charge(&entry),
            event_index,
        });
    }

    bail!(
        "all monitor groups ({}) are empty in {}",
        monitors.join(", "),
        path.display()
    );
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Read the first non-empty `/entry/bank<N>_events` group of the file,
/// streaming the events into the fine histograms of [`EventData::Fine`]
/// (bank groups can hold billions of events — far too many to keep in RAM).
/// `progress` is updated as the events are read.
pub fn load_bank(path: &Path, progress: &LoadProgress) -> Result<MonitorData> {
    let file = hdf5::File::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let entry = file.group("entry").context("no /entry group")?;

    // bank<N>_events only: bank_error_events / bank_unmapped_events hold junk.
    let mut banks: Vec<String> = entry
        .member_names()
        .context("cannot list /entry members")?
        .into_iter()
        .filter(|n| {
            n.strip_prefix("bank")
                .and_then(|r| r.chars().next())
                .is_some_and(|c| c.is_ascii_digit())
        })
        .collect();
    banks.sort();

    if banks.is_empty() {
        bail!("no /entry/bank*_events group in {}", path.display());
    }

    for name in &banks {
        let group = entry.group(name)?;
        let dataset = match group.dataset("event_time_offset") {
            Ok(d) => d,
            Err(_) => continue,
        };
        let n_events = dataset.size();
        if n_events == 0 {
            continue;
        }

        let pulse_charge_c = read_pulse_charge(&entry);
        let event_index: Vec<u64> = group
            .dataset("event_index")
            .and_then(|d| d.read_raw::<u64>())
            .unwrap_or_default();
        let n_pulses = pulse_charge_c.len().min(event_index.len());

        // Event-index ranges of the zero-charge pulses, merged when adjacent.
        let mut bad_ranges: Vec<(u64, u64)> = Vec::new();
        let mut good_pulses = 0_usize;
        for i in 0..n_pulses {
            if pulse_charge_c[i] > 0.0 {
                good_pulses += 1;
                continue;
            }
            let start = event_index[i];
            let end = if i + 1 < n_pulses {
                event_index[i + 1]
            } else {
                n_events as u64
            };
            match bad_ranges.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => bad_ranges.push((start, end)),
            }
        }

        progress.total.store(n_events as u64, Ordering::Relaxed);

        let mut all = vec![0.0_f64; FINE_N_BINS];
        let mut good = vec![0.0_f64; FINE_N_BINS];
        let mut bad_j = 0_usize;
        let mut start = 0_usize;
        while start < n_events {
            let end = (start + STREAM_CHUNK).min(n_events);
            let slab = dataset
                .read_slice_1d::<f32, _>(start..end)
                .with_context(|| format!("reading {name} events {start}..{end}"))?;
            for (k, &e) in slab.iter().enumerate() {
                let gi = (start + k) as u64;
                while bad_j < bad_ranges.len() && bad_ranges[bad_j].1 <= gi {
                    bad_j += 1;
                }
                let is_bad = bad_j < bad_ranges.len() && gi >= bad_ranges[bad_j].0;
                let e = e as f64;
                if e >= 0.0 {
                    let idx = (e / FINE_BIN_US) as usize;
                    if idx < FINE_N_BINS {
                        all[idx] += 1.0;
                        if !is_bad {
                            good[idx] += 1.0;
                        }
                    }
                }
            }
            progress.done.store(end as u64, Ordering::Relaxed);
            start = end;
        }

        let total_counts = group
            .dataset("total_counts")
            .and_then(|d| d.read_raw::<u64>())
            .ok()
            .and_then(|v| v.first().copied())
            .unwrap_or(n_events as u64);

        return Ok(MonitorData {
            path: path.to_path_buf(),
            file_name: file_name_of(path),
            monitor_group: name.clone(),
            start_time: read_start_time(&entry),
            frequency_hz: read_frequency(&entry),
            trig_delay_us: read_trig_delay(&entry),
            events: EventData::Fine {
                all,
                good,
                good_pulses: if n_pulses > 0 { good_pulses } else { 0 },
            },
            total_counts,
            total_pcharge_c: read_total_pcharge(&entry),
            pulse_charge_c: Vec::new(),
            event_index: Vec::new(),
        });
    }

    bail!(
        "all bank groups ({}) are empty in {}",
        banks.join(", "),
        path.display()
    );
}
