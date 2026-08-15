//! Loading of monitor event data from SNS/VENUS NeXus (HDF5) files.

use anyhow::{bail, Context, Result};
use hdf5_metno as hdf5;
use std::path::{Path, PathBuf};

/// Raw monitor event data read from one NeXus file.
pub struct MonitorData {
    pub path: PathBuf,
    pub file_name: String,
    /// Name of the monitor group used, e.g. "monitor1".
    pub monitor_group: String,
    /// Event time-of-flight offsets in microseconds (units attribute: "microsecond").
    pub event_time_offset_us: Vec<f32>,
    pub total_counts: u64,
    /// Total proton charge of the run in Coulombs (/entry/proton_charge, pC).
    pub total_pcharge_c: Option<f64>,
    /// Proton charge of each pulse in Coulombs (DASlogs, pC); empty if absent.
    pub pulse_charge_c: Vec<f64>,
    /// Index of the first event of each pulse (event_index); empty if absent.
    pub event_index: Vec<u64>,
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
        let total_pcharge_c = entry
            .dataset("proton_charge")
            .and_then(|d| d.read_raw::<f64>())
            .ok()
            .and_then(|v| v.first().map(|&pc| pc / 1e12));
        let pulse_charge_c: Vec<f64> = entry
            .group("DASlogs")
            .and_then(|g| g.group("proton_charge"))
            .and_then(|g| g.dataset("value"))
            .and_then(|d| d.read_raw::<f64>())
            .map(|v| v.into_iter().map(|pc| pc / 1e12).collect())
            .unwrap_or_default();
        let event_index: Vec<u64> = group
            .dataset("event_index")
            .and_then(|d| d.read_raw::<u64>())
            .unwrap_or_default();

        return Ok(MonitorData {
            path: path.to_path_buf(),
            file_name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            monitor_group: name.clone(),
            event_time_offset_us: events,
            total_counts,
            total_pcharge_c,
            pulse_charge_c,
            event_index,
        });
    }

    bail!(
        "all monitor groups ({}) are empty in {}",
        monitors.join(", "),
        path.display()
    );
}
