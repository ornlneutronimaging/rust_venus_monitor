# VENUS Monitor

Rust GUI to display the beam-monitor signal of one or more VENUS NeXus event
files, with export of the histogrammed data to CSV. Port of the
`venus_monitor_hdf5.ipynb` Jupyter notebook.

## What it does

- Loads the first non-empty `/entry/monitor*` group of each NeXus file
  (`event_time_offset`, `total_counts`).
- Can instead load the first non-empty detector bank (`/entry/bank*_events`,
  e.g. `bank100_events` — the Timepix detector on VENUS): pick **Detector
  bank** as the source in the GUI, or pass `--bank` in headless mode. Bank
  groups hold up to tens of billions of events, so they are streamed once
  into fine 0.1 µs TOF bins (both all events and the zero-charge-filtered
  histogram) instead of being kept in RAM; in the GUI this runs on a
  background thread with a progress bar (~10 s per 6 GB, a few minutes for
  the largest runs). Bin-size changes then rebin the fine histogram, snapped
  to 0.1 µs multiples. `event_id` (pixel IDs) is not read.
- Histograms the event time offsets (stored in **microseconds**) with a
  configurable bin size.
- Displays two plots for all loaded files at once:
  - Counts vs TOF (µs), log-y by default
  - Counts vs wavelength λ (Å), with `λ = 0.3954 × TOF(µs) / distance(cm)`
- Shows, per loaded file, the acquisition date/time (`/entry/start_time`),
  the IPTS, monitor group, total counts, total proton charge and the source
  pulse frequency of the run (`/entry/DASlogs/frequency`), plus a **🔍**
  button that opens the file in the NeXus Viewer tool
  (`/SNS/VENUS/shared/software/git/rust_nexus_viewer`).
- Reads the proton charge of the run (total and per pulse) and offers two
  normalizations via the **Normalize** setting:
  - **Proton charge**: counts divided by the total proton charge of the run —
    both plots show counts/C, letting runs of different length/beam power be
    compared directly.
  - **banktools**: the count-rate normalization of Matt Frost's
    `banktools.py` (ORNL-NTD) — events from pulses with zero proton charge
    are dropped and the plots show
    - TOF plot: instantaneous count rate in counts/(s·pulse)
      (`instantCountrate`)
    - λ plot: normalized spectral count rate in counts/(MW·s·Å), assuming
      59.9 pulses/s at 1.4 MW (`spectrumCountRate`; this app uses its own
      λ = 0.3954 factor rather than banktools' 3.956)
- Exports one CSV per file: `tof (µs), lambda (Å), counts` with the settings,
  acquisition time and frequency recorded in `#` header lines. When the file
  has proton-charge data the CSV also gets `counts/C`,
  `rate (counts/s/pulse)` and `spectral (counts/MW/s/Å)` columns plus the
  total proton charge and good-pulse count in the header. Bank exports are
  named `<run>_bank<N>_data_<timestamp>.csv`.

The ORNL Neutron Imaging logo (`assets/imaging_logo.png`, a resized copy of
`/SNS/VENUS/shared/software/logos/ImagingLogo.png`) is embedded in the binary
and used as the window icon and panel header.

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
- **Recent NeXus files…**: dropdown listing the last 15 NeXus files opened
  (any way: dialog, run number, command line) — click one to reload it.
  The list is persisted in `~/.config/venus_monitor/recent_files.txt`;
  files that no longer exist are dropped, and already-loaded ones are greyed
  out. `Clear recent list` empties it.
- **Run(s)**: type one or more run numbers (`23600, 23610-23612`) and press
  Load — each run is located automatically across all VENUS IPTS folders and
  loaded; the IPTS where it was found is shown in the message log and next to
  the file in the loaded-files list.
- Adjust the settings (bin size, max TOF, distance source–monitor, monitor
  offset, log axis), then `Export CSV…` and pick an output folder. One CSV
  per loaded file is written, named `<run>_monitor_data_<timestamp>.csv`.
- **Monitor offset**: by default (`From file` ticked) each file uses its own
  beam monitor trigger delay, the DAS log `BL10:Det:TH:BM1:TrigDelay`
  (`/entry/DASlogs/BL10:Det:TH:BM1:TrigDelay/average_value`, µs), added to
  the recorded event time. The value used is shown under each loaded file
  and in the CSV header. Untick `From file` to apply one manual offset to
  every file; files without that log always use the manual value.

### Headless CSV export (no GUI)

```bash
target/release/venus_monitor --export <output_dir> [options] [nexus_file | run_number ...]
  --runs <list>      run numbers, e.g. "23600,23610-23612"
  --bin-size <us>    bin size in µs           (default 100)
  --distance <m>     source–monitor distance  (default 23.726)
  --offset <us>      manual monitor offset in µs for every file; default is each
                     file's own trigger delay (DASlogs/BL10:Det:TH:BM1:TrigDelay)
  --max-tof <us>     histogram upper bound    (default 49998 = 3 SNS frames)
```

## Notes on units

`event_time_offset` carries a `units="microsecond"` attribute in the VENUS
NeXus files, so all TOF axes here are in µs directly. (The original notebook
labeled its bin slider "100ns" and divided the exported TOF by 10; that
conversion does not match the stored data and was dropped.)

## Log

Every session (GUI or `--export`) appends to
`/SNS/VENUS/shared/log/venus_monitor_<user>.log`, with the same naming and
line format as the other VENUS tools so the **Log Browser** shows it: the
command line, every file or run loaded (group, total counts, trigger delay),
the source / normalization / offset switches, the slider values once a drag
ends, every CSV export with its settings, and every error of the message
list — plus a `PANIC` line should the program crash.

## Building

Requires the system HDF5 library (present on the analysis machines) and a
Rust toolchain:

```bash
cargo build --release
```
