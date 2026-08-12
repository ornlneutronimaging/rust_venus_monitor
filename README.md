# VENUS Monitor

Rust GUI to display the beam-monitor signal of one or more VENUS NeXus event
files, with export of the histogrammed data to CSV. Port of the
`venus_monitor_hdf5.ipynb` Jupyter notebook.

## What it does

- Loads the first non-empty `/entry/monitor*` group of each NeXus file
  (`event_time_offset`, `total_counts`).
- Histograms the event time offsets (stored in **microseconds**) with a
  configurable bin size.
- Displays two plots for all loaded files at once:
  - Counts vs TOF (µs), log-y by default
  - Counts vs wavelength λ (Å), with `λ = 0.3954 × TOF(µs) / distance(cm)`
- Exports one CSV per file: `tof (µs), lambda (Å), counts` with the settings
  recorded in `#` header lines.

## Usage

```bash
./launch_venus_monitor.sh                          # open the GUI (needs a display, e.g. ThinLinc)
./launch_venus_monitor.sh /SNS/VENUS/IPTS-xxxx/nexus/VENUS_1234.nxs.h5 ...   # pre-load files
./launch_venus_monitor.sh 23600 23601              # pre-load by run number
```

Inside the GUI:

- **IPTS** (optional): type an IPTS number directly, or pick one from the
  `▼` dropdown (all `/SNS/VENUS/IPTS-*` folders, newest first) — the file
  dialog then opens directly in that IPTS's `nexus/` folder. A typed number
  that matches no VENUS IPTS is flagged "not found".
- **Theme**: the sun/moon button at the top right switches between dark and
  light mode.
- **Run(s)**: type one or more run numbers (`23600, 23610-23612`) and press
  Load — each run is located automatically across all VENUS IPTS folders and
  loaded; the IPTS where it was found is shown in the message log and next to
  the file in the loaded-files list.
- Adjust the settings (bin size, max TOF, distance source–monitor, monitor
  offset, log axis), then `Export CSV…` and pick an output folder. One CSV
  per loaded file is written, named `<run>_monitor_data_<timestamp>.csv`.

### Headless CSV export (no GUI)

```bash
target/release/venus_monitor --export <output_dir> [options] [nexus_file | run_number ...]
  --runs <list>      run numbers, e.g. "23600,23610-23612"
  --bin-size <us>    bin size in µs           (default 100)
  --distance <m>     source–monitor distance  (default 25)
  --offset <us>      monitor offset in µs     (default 0)
  --max-tof <us>     histogram upper bound    (default 49998 = 3 SNS frames)
```

## Notes on units

`event_time_offset` carries a `units="microsecond"` attribute in the VENUS
NeXus files, so all TOF axes here are in µs directly. (The original notebook
labeled its bin slider "100ns" and divided the exported TOF by 10; that
conversion does not match the stored data and was dropped.)

## Building

Requires the system HDF5 library (present on the analysis machines) and a
Rust toolchain:

```bash
cargo build --release
```
