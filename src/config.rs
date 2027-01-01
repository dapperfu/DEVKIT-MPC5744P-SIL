//! The run configuration, read from a TOML file given as the only argument.
//! Relative paths are taken from the directory the file is in. See examples/.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer};

use crate::link::Endpoint;

/// One table (`[image]`) or an array of tables (`[[image]]`).
fn one_or_many<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        One(T),
        Many(Vec<T>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(v) => vec![v],
        OneOrMany::Many(v) => v,
    })
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub sim: Sim,
    pub record: Option<Record>,
    pub calibration: Calibration,
    pub plot: Plot,
    pub panes: Panes,
    #[serde(deserialize_with = "one_or_many")]
    pub image: Vec<Image>,
    #[serde(deserialize_with = "one_or_many")]
    pub video: Vec<Video>,
    pub serve: Option<Serve>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Sim {
    /// One ELF, or several: one board (window and simulation) per ELF.
    #[serde(deserialize_with = "one_or_many")]
    pub elf: Vec<PathBuf>,
    /// "auto" (can0, else vcan0), "off", or an interface name.
    pub can: String,
    /// GDB server port on 127.0.0.1; each further board gets the next port.
    pub gdb: Option<u16>,
    /// Start the simulation when the window opens.
    pub start: bool,
    /// Run speed as a multiple of real time (2.0 = twice as fast).
    pub speed: f64,
    /// Run as fast as the host allows; `speed` is then ignored.
    pub max: bool,
    /// Stop the simulation at this virtual time, in seconds.
    pub stop_at: Option<f64>,
    /// Close the window once `stop_at` is reached and every image and video
    /// is written (the recording is saved first).
    pub exit: bool,
    /// A DBC to load into the CAN view.
    pub dbc: Option<PathBuf>,
    /// A running `e200-sim serve`, a Unix socket or tcp:HOST:PORT. When set,
    /// the GUI controls that simulation instead of starting its own.
    pub attach: Option<Endpoint>,
}

impl Default for Sim {
    fn default() -> Self {
        Self {
            elf: Vec::new(),
            can: "auto".into(),
            gdb: None,
            start: true,
            speed: 1.0,
            max: false,
            stop_at: None,
            exit: false,
            dbc: None,
            attach: None,
        }
    }
}

#[derive(Deserialize, Copy, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Mf4,
    H5,
}

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Mf4 => "mf4",
            Format::H5 => "h5",
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// Output path without extension; each format adds its own.
    pub file: PathBuf,
    #[serde(default = "both_formats")]
    pub formats: Vec<Format>,
    /// Record XCP calibration reads and changes alongside the signals.
    #[serde(default = "yes")]
    pub calibrations: bool,
}

fn both_formats() -> Vec<Format> {
    vec![Format::Mf4, Format::H5]
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Calibration {
    /// The A2L naming the calibrations; default: the ELF with `.a2l`.
    pub a2l: Option<PathBuf>,
    /// XCP on CAN identifiers: master to slave, and slave to master.
    pub cmd_id: u32,
    pub res_id: u32,
}

impl Default for Calibration {
    fn default() -> Self {
        Self {
            a2l: None,
            cmd_id: 0x7E0,
            res_id: 0x7E1,
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Plot {
    pub show: bool,
    /// Time scale: seconds of virtual time across the plot, and across that of the XCP pane.
    pub window: f64,
    pub signals: Vec<PlotSignal>,
}

impl Default for Plot {
    fn default() -> Self {
        Self {
            show: true,
            window: 1.0,
            signals: Vec::new(),
        }
    }
}

/// What is open at the start: the board view and the debugging tools.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Panes {
    /// The board with its plot.
    pub board: bool,
    pub xcp: bool,
    pub debugger: bool,
}

impl Default for Panes {
    fn default() -> Self {
        Self { board: true, xcp: false, debugger: false }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct PlotSignal {
    pub name: String,
    /// "L1", "L2", "R1" or "R2", or a list of them.
    #[serde(deserialize_with = "one_or_many")]
    pub axis: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Image {
    /// .png or .jpg
    pub file: PathBuf,
    /// Virtual time in seconds; the first 1 ms step at or after it is taken.
    pub time: Option<f64>,
    /// Or a step number (1 ms quanta from reset).
    pub step: Option<u64>,
}

impl Image {
    pub fn at_ns(&self) -> u64 {
        match (self.time, self.step) {
            (Some(t), _) => secs_ns(t),
            (None, Some(s)) => s * 1_000_000,
            (None, None) => 0,
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Video {
    /// .webm (VP9) or .mp4 (H.264)
    pub file: PathBuf,
    /// Virtual seconds.
    #[serde(default)]
    pub start: f64,
    pub stop: f64,
    #[serde(default = "thirty")]
    pub fps: u32,
    /// Frames are taken on virtual time, so the video plays at 1x whatever
    /// speed the simulation runs at. Off: frames follow the wall clock.
    #[serde(default = "yes")]
    pub scaled: bool,
}

fn thirty() -> u32 {
    30
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Serve {
    /// Run with no window as a WebSocket bridge on this address.
    pub addr: String,
}

pub fn secs_ns(s: f64) -> u64 {
    (s.max(0.0) * 1e9).round() as u64
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        cfg.resolve(base);
        cfg.check()?;
        Ok(cfg)
    }

    /// Makes every relative path relative to `base`.
    pub fn resolve(&mut self, base: &Path) {
        let fix = |p: &mut PathBuf| {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        };
        self.sim.elf.iter_mut().for_each(fix);
        self.sim.dbc.iter_mut().for_each(fix);
        if let Some(Endpoint::Unix(p)) = &mut self.sim.attach {
            fix(p);
        }
        self.calibration.a2l.iter_mut().for_each(fix);
        if let Some(r) = &mut self.record {
            fix(&mut r.file);
        }
        self.image.iter_mut().for_each(|i| fix(&mut i.file));
        self.video.iter_mut().for_each(|v| fix(&mut v.file));
    }

    fn check(&self) -> Result<(), String> {
        for i in &self.image {
            if i.time.is_none() && i.step.is_none() {
                return Err(format!("[image] {}: give time or step", i.file.display()));
            }
        }
        for v in &self.video {
            if v.stop <= v.start {
                return Err(format!("[video] {}: stop must be after start", v.file.display()));
            }
        }
        for s in &self.plot.signals {
            for a in &s.axis {
                if crate::plot::Axis::parse(a).is_none() {
                    return Err(format!("[plot] {}: axis {a} is not L1, L2, R1 or R2", s.name));
                }
            }
        }
        if !(self.sim.speed > 0.0) {
            return Err("[sim] speed must be above 0".into());
        }
        if self.sim.attach.is_some() && self.sim.gdb.is_some() {
            return Err("[sim] gdb does not work with [sim] attach".into());
        }
        if self.panes.debugger && !cfg!(target_os = "linux") {
            return Err("[panes] debugger is only there on Linux".into());
        }
        if self.sim.attach.is_some() && self.panes.debugger {
            return Err("[panes] debugger does not work with [sim] attach".into());
        }
        Ok(())
    }

    /// The settings for board `k` of several: its own ELF, gdb port, and
    /// output files tagged with the ELF name (run.h5 -> run_ECM2.h5).
    pub fn for_board(mut self, k: usize) -> Config {
        if self.sim.elf.len() <= 1 {
            return self;
        }
        let elf = self.sim.elf[k].clone();
        let tag = |p: &mut PathBuf| *p = tagged(p, &elf);
        if let Some(r) = &mut self.record {
            tag(&mut r.file);
        }
        self.image.iter_mut().for_each(|i| tag(&mut i.file));
        self.video.iter_mut().for_each(|v| tag(&mut v.file));
        self.sim.gdb = self.sim.gdb.map(|p| p + k as u16);
        self.sim.elf = vec![elf];
        self
    }
}

/// run.mf4 + ECM1.elf -> run_ECM1.mf4
pub fn tagged(path: &Path, elf: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let tag = elf.file_stem().unwrap_or_default().to_string_lossy();
    let mut name = format!("{stem}_{tag}");
    if let Some(ext) = path.extension() {
        name = format!("{name}.{}", ext.to_string_lossy());
    }
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_parse() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let mut n = 0;
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            if e.path().extension().is_some_and(|x| x == "toml") {
                Config::load(&e.path()).unwrap();
                n += 1;
            }
        }
        assert!(n > 0);
    }

    #[test]
    fn one_table_or_many() {
        let c: Config = toml::from_str(
            "[image]\nfile='a.png'\ntime=1.0\n[[video]]\nfile='v.webm'\nstop=2.0\n[[video]]\nfile='w.mp4'\nstart=1\nstop=3.0\n",
        )
        .unwrap();
        assert_eq!(c.image.len(), 1);
        assert_eq!(c.video.len(), 2);
        assert_eq!(c.image[0].at_ns(), 1_000_000_000);
    }

    /// Verifies: SRS106
    #[test]
    fn attach_names_a_server() {
        let c: Config = toml::from_str("[sim]\nattach='/tmp/sil.sock'\n").unwrap();
        c.check().unwrap();
        assert_eq!(c.sim.attach, Some(Endpoint::Unix("/tmp/sil.sock".into())));
        let c: Config = toml::from_str("[sim]\nattach='tcp:127.0.0.1:5000'\ngdb=1234\n").unwrap();
        assert_eq!(c.sim.attach, Some(Endpoint::Tcp("127.0.0.1:5000".into())));
        assert!(c.check().unwrap_err().contains("gdb"));
    }
}
