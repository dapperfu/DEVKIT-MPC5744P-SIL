//! DEVKIT-MPC5744P board window. D7 follows Hello_World_FreeRTOS on the
//! e200 QEMU harness (docs/system/ppc/e200-sil.rst in the qemu tree).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod capture;
mod config;
mod dbc;
mod hostcan;
mod link;
mod plot;
mod record;
mod serve;
#[cfg(windows)]
mod win;
mod xcp;
use config::{Config, Format};
use link::{Endpoint, Stream};
use record::{CalEvent, Recording, Sample};

/// The e200 fork's emulator. The fork builds the DEVKIT boards into the
/// e200-softmmu target only, and the installed toolchain's qemu-system-ppc
/// predates its XOSC, PLLDIG and MC_ME models. It is looked up on PATH, then
/// beside this program; E200_QEMU overrides it with an explicit path.
const QEMU_DEFAULT: &str = if cfg!(windows) { "qemu-system-e200.exe" } else { "qemu-system-e200" };

fn qemu_path() -> PathBuf {
    if let Some(p) = std::env::var_os("E200_QEMU") {
        return PathBuf::from(p);
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .chain(std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)))
        .map(|d| d.join(QEMU_DEFAULT))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(QEMU_DEFAULT))
}
const BOARD_JPEG: &[u8] = include_bytes!("../assets/devkit-mpc5744p.jpg");

/// Center of D7 on the photograph, as a fraction of the image width and height.
/// The RGB LED sits on the right half of the board, between the potentiometer
/// and the user switches.
const D7_X: f32 = 0.884;
const D7_Y: f32 = 0.501;

/// LEDs plugged into header J1 (Rev E), as in the Blink5 example: anode on
/// J1-04..J1-12, cathode on J1-16 (PB6). Each entry is the pad's net, the
/// pin, the pad's center on the photograph (fractions of width and height)
/// and the LED colour. J1 is the 2x8 header at the top middle; the even pins
/// run along its top row, J1-02 on the right and J1-16 on the left, 15.7 px
/// apart on the 746 px photograph, so the LEDs sit one per pad, side by side.
const J1_LEDS: [(&str, &str, f32, f32, [u8; 3]); 5] = [
    ("PA4", "J1-04", 430.3 / 746.0, 41.0 / 405.0, [220, 30, 30]),
    ("PA5", "J1-06", 414.6 / 746.0, 41.0 / 405.0, [255, 140, 0]),
    ("PA6", "J1-08", 398.9 / 746.0, 41.0 / 405.0, [240, 210, 0]),
    ("PA7", "J1-10", 383.2 / 746.0, 41.0 / 405.0, [30, 200, 50]),
    ("PA8", "J1-12", 367.5 / 746.0, 41.0 / 405.0, [40, 90, 230]),
];
/// The common return of the J1 LEDs, J1-16.
const J1_RETURN: &str = "PB6";

/// Lines the CAN window keeps before it drops the oldest.
const CAN_LINES: usize = 5000;

/// Samples kept for the plot: 60 s at one per 1 ms SYNC.
const HIST: usize = 60_000;

/// Where the board's CAN bus is bridged on the host (see hostcan.rs).
/// `candump <iface>`, or `vcanctl dump <iface>` on Windows, then sees the
/// frames, and an XCP master on the same interface can calibrate the target.
#[derive(Clone, PartialEq, Eq, Debug)]
enum CanBind {
    Off,
    /// can0 if a real adapter is present, otherwise vcan0.
    Auto,
    Iface(String),
}

impl CanBind {
    fn parse(arg: &str) -> Self {
        match arg {
            "off" | "none" => CanBind::Off,
            "auto" => CanBind::Auto,
            iface => CanBind::Iface(iface.to_string()),
        }
    }

    /// The host interface to open, or why there is none.
    fn resolve(&self) -> Result<Option<String>, String> {
        match self {
            CanBind::Off => Ok(None),
            CanBind::Iface(name) => hostcan::check(name).map(|()| Some(name.clone())),
            CanBind::Auto => ["can0", "vcan0"]
                .into_iter()
                .find(|n| hostcan::check(n).is_ok())
                .map_or_else(|| hostcan::check("vcan0").map(|()| "vcan0"), Ok)
                .map(|n| Some(n.to_string())),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Channel {
    Red,
    Green,
    Blue,
}

#[derive(Default)]
struct Board {
    red: bool,
    green: bool,
    blue: bool,
    /// J1 LED pads high, in J1_LEDS order, and PB6 driven low.
    j1: [bool; 5],
    j1_return_low: bool,
    status: String,
    /// What the CAN bus of the running QEMU is bridged to, or why it is not.
    can_host: Option<Result<Option<String>, String>>,
    /// Virtual time of the last SYNC, in ns.
    t: u64,
    /// CAN frames in the `candump -ta` display format.
    can: Vec<String>,
    /// Frames not yet handed to the DBC decoder.
    frames: Vec<dbc::Frame>,
    /// Inputs as last driven, for the recorder.
    sw: [bool; 2],
    rv1: u16,
    /// Samples taken at each SYNC while recording.
    rec: Option<Recording>,
    /// The last HIST samples, for the plot.
    hist: VecDeque<Sample>,
    /// Calibration reads and changes seen this session.
    cal: Vec<CalEvent>,
    /// Virtual time over wall time, measured over the last half second.
    speedup: f64,
}

/// Run control for one QEMU session, shared by the window and the harness thread.
struct Ctrl {
    state: Mutex<CtrlState>,
    cv: Condvar,
    child: Mutex<Option<Child>>,
    /// The sil socket and the next harness `seq`, once HELLO has gone out.
    sil: Mutex<Option<(Stream, i64)>>,
}

struct CtrlState {
    running: bool,
    /// Quanta still to run while stopped.
    steps: u32,
    quit: bool,
    /// Multiple of real time; ignored when `max`.
    speed: f64,
    max: bool,
    /// Bumped when the speed changes, so pacing starts over.
    pace_gen: u64,
    /// Hold at the first SYNC at or after this virtual time (ns) until the
    /// window has captured it.
    hold_at: Option<u64>,
}

impl Ctrl {
    fn new() -> Self {
        Self {
            state: Mutex::new(CtrlState {
                running: true,
                steps: 0,
                quit: false,
                speed: 1.0,
                max: false,
                pace_gen: 0,
                hold_at: None,
            }),
            cv: Condvar::new(),
            child: Mutex::new(None),
            sil: Mutex::new(None),
        }
    }

    /// Sends one harness message, giving it the next `seq`.
    fn send(&self, mut msg: Value) -> Result<(), String> {
        let mut sil = self.sil.lock().expect("sil lock");
        let (stream, seq) = sil.as_mut().ok_or("harness not connected")?;
        msg["v"] = json!(2);
        msg["seq"] = json!(*seq);
        *seq += 1;
        send_line(stream, &msg)
    }

    /// DRIVE on a board part: `part:SW1` 0/1, `part:RV1` 0..4095.
    fn drive(&self, id: &str, value: u32) {
        let _ = self.send(json!({"type": "DRIVE", "id": id, "value": value}));
    }

    fn update(&self, f: impl FnOnce(&mut CtrlState)) {
        f(&mut self.state.lock().expect("ctrl lock"));
        self.cv.notify_all();
    }

    fn running(&self) -> bool {
        self.state.lock().expect("ctrl lock").running
    }

    /// Ends the session: QEMU is killed, which closes the sil socket.
    fn shutdown(&self) {
        self.update(|s| s.quit = true);
        self.kill();
    }

    fn kill(&self) {
        if let Some(mut child) = self.child.lock().expect("child lock").take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn quitting(&self) -> bool {
        self.state.lock().expect("ctrl lock").quit
    }

    /// (speed, max, pace_gen)
    fn pace(&self) -> (f64, bool, u64) {
        let s = self.state.lock().expect("ctrl lock");
        (s.speed, s.max, s.pace_gen)
    }

    /// Blocks at the SYNC at virtual time `t` until the machine may run one
    /// more quantum. Returns None on quit, otherwise whether it had to wait.
    fn wait_turn(&self, t: u64) -> Option<bool> {
        let mut state = self.state.lock().expect("ctrl lock");
        let mut waited = false;
        loop {
            if state.quit {
                return None;
            }
            let held = state.hold_at.is_some_and(|h| t >= h);
            if !held && state.running {
                return Some(waited);
            }
            if !held && state.steps > 0 {
                state.steps -= 1;
                return Some(waited);
            }
            waited = true;
            state = self
                .cv
                .wait_timeout(state, Duration::from_millis(100))
                .expect("ctrl lock")
                .0;
        }
    }
}

/// Ends QEMU before the directory with its files is removed: Windows does
/// not delete files that are open.
struct Sim<'a> {
    ctrl: &'a Ctrl,
    _dir: tempfile_dir::Dir,
}

impl Drop for Sim<'_> {
    fn drop(&mut self) {
        self.ctrl.kill();
    }
}

mod tempfile_dir {
    use std::fs;
    use std::path::PathBuf;

    pub struct Dir(pub PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

const USAGE: &str = "usage: devkit-mpc5744p-sil [CONFIG.toml | PROGRAM.elf]

Every setting (ELFs, CAN, speed, recording, plot, images, video) is in the
TOML file; see examples/ in the source tree. With no file, the
Hello_World_FreeRTOS demo runs on CAN auto; an ELF alone runs with the
default settings.";

/// Set on the processes started for the second and further ELFs: which
/// ELF of the config this process runs.
const BOARD_ENV: &str = "DEVKIT_SIL_BOARD";

/// An ELF given in place of a config runs with the default settings.
fn is_elf(p: &std::path::Path) -> bool {
    use std::io::Read;
    let mut m = [0u8; 4];
    std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut m)).is_ok() && m == *b"\x7fELF"
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    if args.len() > 1 || args.iter().any(|a| a.starts_with('-')) {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
    let path = args.first().map(PathBuf::from);
    let mut cfg = match &path {
        Some(p) if is_elf(p) => {
            let mut c = Config::default();
            c.sim.elf.push(std::path::absolute(p).unwrap_or_else(|_| p.clone()));
            c
        }
        Some(p) => Config::load(p).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(2);
        }),
        None => Config::default(),
    };
    if cfg.sim.elf.is_empty() {
        cfg.sim.elf.push(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf"));
    }
    let n = cfg.sim.elf.len();
    if n > 1 && cfg.serve.is_some() {
        eprintln!("[serve] takes one ELF; run one bridge per ELF on its own address");
        std::process::exit(2);
    }
    // One board per ELF: each further ELF runs as its own process (own
    // window, own QEMU) from the same config, told which ELF is its own.
    let mut children = Vec::new();
    let k = match std::env::var(BOARD_ENV).ok().and_then(|v| v.parse::<usize>().ok()) {
        Some(k) if k < n => k,
        _ => {
            if let (true, Some(p)) = (n > 1, &path) {
                let exe = std::env::current_exe().expect("current exe");
                for k in 1..n {
                    match Command::new(&exe).arg(p).env(BOARD_ENV, k.to_string()).spawn() {
                        Ok(c) => children.push(c),
                        Err(e) => eprintln!("{}: {e}", cfg.sim.elf[k].display()),
                    }
                }
            }
            0
        }
    };
    let peers: Vec<PathBuf> = cfg
        .sim
        .elf
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != k)
        .map(|(_, e)| e.clone())
        .collect();
    let cfg = cfg.for_board(k);
    let elf = cfg.sim.elf[0].clone();
    if let Some(serve) = &cfg.serve {
        let can = CanBind::parse(&cfg.sim.can);
        if let Err(e) = serve::serve(&serve.addr, elf, can) {
            eprintln!("[serve] {}: {e}", serve.addr);
            std::process::exit(1);
        }
        return Ok(());
    }
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1400.0, 820.0]),
        ..Default::default()
    };
    #[cfg(windows)]
    win::close_own_console();
    let title = format!(
        "devkit-sil: {}",
        elf.file_name().unwrap_or_default().to_string_lossy()
    );
    let result = eframe::run_native(
        &title,
        native,
        Box::new(|cc| Ok(Box::new(View::new(cc, cfg, peers)))),
    );
    for mut c in children {
        let _ = c.wait();
    }
    result
}

struct Session {
    board: Arc<Mutex<Board>>,
    ctrl: Arc<Ctrl>,
}

impl Session {
    fn start(
        elf: PathBuf,
        can: CanBind,
        gdb: Option<u16>,
        snoop: Option<xcp::Snoop>,
        attach: Option<(Endpoint, Endpoint)>,
    ) -> Self {
        let status = if attach.is_some() {
            format!("attaching to {}", elf.display())
        } else {
            format!("starting QEMU with {}", elf.display())
        };
        let board = Arc::new(Mutex::new(Board {
            status,
            ..Default::default()
        }));
        let ctrl = Arc::new(Ctrl::new());
        let (b, c) = (Arc::clone(&board), Arc::clone(&ctrl));
        thread::spawn(move || run_qemu(b, c, elf, can, gdb, snoop, attach));
        Self { board, ctrl }
    }

    /// A session with no QEMU behind it, for a window opened with QEMU stopped.
    fn stopped() -> Self {
        let ctrl = Arc::new(Ctrl::new());
        ctrl.update(|s| s.quit = true);
        let board = Arc::new(Mutex::new(Board {
            status: "QEMU stopped".into(),
            ..Default::default()
        }));
        Self { board, ctrl }
    }
}

/// A video being captured: from the config, or started from the toolbar.
struct Clip {
    file: PathBuf,
    /// Virtual ns; `stop` is u64::MAX for a toolbar video until it is stopped.
    start: u64,
    stop: u64,
    fps: u32,
    /// Frames on virtual time (plays at 1x whatever the run speed), not wall time.
    scaled: bool,
    video: Option<capture::Video>,
    /// Virtual time of the next frame, for a scaled clip.
    next: u64,
    /// Wall clock at the first frame, for an unscaled clip.
    wall0: Option<Instant>,
    done: bool,
}

impl Clip {
    fn period(&self) -> u64 {
        1_000_000_000 / u64::from(self.fps.max(1))
    }
}

/// What a screenshot was taken for, carried through egui's screenshot event.
enum Shot {
    /// Scheduled images and video frames, at this virtual time.
    Sync(u64),
    /// The toolbar's screenshot button.
    Manual(PathBuf),
}

struct View {
    session: Session,
    pot: u32,
    sent_pot: Option<u32>,
    switches: [bool; 2],
    elf: PathBuf,
    can_bind: CanBind,
    /// Text of the custom interface field in Settings.
    can_custom: String,
    texture: egui::TextureHandle,
    show_can: bool,
    /// The CAN view floats in its own window instead of sitting under the board.
    can_popped: bool,
    /// Quarter turns clockwise of the board view, 0..4.
    rotation: u8,
    /// The loaded DBC; the CAN view shows its signals in a table.
    decoder: Option<dbc::Decoder>,
    /// Show the scrolling dump even with a DBC loaded.
    can_raw: bool,
    /// Highlight changed values in amber for a second.
    can_diff: bool,
    /// `[record]`: recording starts with each session and is saved on exit.
    record: Option<config::Record>,
    /// The other ELFs started with this one (their boards run in child processes).
    peers: Vec<PathBuf>,
    /// QEMU is started with its gdbstub on `gdb_port`.
    gdb: bool,
    gdb_port: u16,
    /// `[sim] attach` and `[sim] qmp`: connect to a machine already running.
    attach: Option<(Endpoint, Endpoint)>,
    /// Run speed, a multiple of real time, and run-as-fast-as-possible.
    speed: f64,
    max: bool,
    /// `[calibration]`: where the A2L is and the XCP CAN ids.
    cal_cfg: config::Calibration,
    /// Scheduled images: (virtual ns, file), soonest first.
    shots: Vec<(u64, PathBuf)>,
    clips: Vec<Clip>,
    /// Toolbar videos are scaled to virtual time.
    scaled: bool,
    /// A screenshot has been asked for and not yet delivered.
    in_flight: bool,
    /// The hold last given to the harness.
    hold: Option<u64>,
    stop_at: Option<u64>,
    stopped_at_end: bool,
    /// Close the window once everything scheduled is done.
    exit: bool,
    exiting: bool,
    /// Videos still being finished by ffmpeg.
    finishing: Vec<thread::JoinHandle<()>>,
    plot: plot::Plot,
    show_plot: bool,
}

impl View {
    /// The .a2l files next to this window's ELF and its peers, in order.
    fn a2l_files(&self) -> Vec<PathBuf> {
        std::iter::once(&self.elf)
            .chain(&self.peers)
            .map(|e| e.with_extension("a2l"))
            .filter(|a| a.is_file())
            .collect()
    }

    /// Start xcp-client with one server connection per A2L.
    fn launch_xcp(&self, a2ls: &[PathBuf]) {
        let exe = std::env::var("XCP_CLIENT").unwrap_or_else(|_| "xcp-client".into());
        let mut cmd = std::process::Command::new(&exe);
        for a in a2ls {
            cmd.arg("--a2l").arg(a);
        }
        #[cfg(windows)]
        win::quiet(&mut cmd);
        // Point xcp-client at the CAN interface this board is bound to.
        if let Ok(Some(iface)) = self.can_bind.resolve() {
            let session = std::env::temp_dir()
                .join(format!("devkit-sil-xcp-{}.toml", std::process::id()));
            let text = format!("[connection]\ntransport = \"socketcan\"\ntarget = \"{iface}\"\n");
            if std::fs::write(&session, text).is_ok() {
                cmd.arg("--config").arg(&session);
            }
        }
        if let Err(e) = cmd.spawn() {
            self.session.board.lock().expect("board lock").status = format!("{exe}: {e}");
        }
    }

    /// The calibration watcher for this ELF, if it has an A2L with
    /// scalar calibrations.
    fn snoop(&self) -> Option<xcp::Snoop> {
        let path = self.cal_cfg.a2l.clone().unwrap_or_else(|| self.elf.with_extension("a2l"));
        let a2l = xcp::A2l::load(&path).ok()?;
        (!a2l.chars.is_empty()).then(|| xcp::Snoop::new(a2l, self.cal_cfg.cmd_id, self.cal_cfg.res_id))
    }

    fn start_session(&mut self) {
        self.session = Session::start(
            self.elf.clone(),
            self.can_bind.clone(),
            self.gdb.then_some(self.gdb_port),
            self.snoop(),
            self.attach.clone(),
        );
        self.push_pace();
        self.hold = None;
    }

    fn load(&mut self, elf: PathBuf) {
        self.session.ctrl.shutdown();
        self.elf = elf;
        self.save_cfg_recording();
        self.start_session();
        self.sent_pot = None;
        self.switches = [false; 2];
        if self.record.is_some() {
            self.start_recording();
        }
    }

    fn stop_qemu(&mut self) {
        self.session.ctrl.shutdown();
        self.save_cfg_recording();
        set_status(&self.session.board, "QEMU stopped");
    }

    /// Hands the speed to the harness; pacing starts over from here.
    fn push_pace(&self) {
        let (speed, max) = (self.speed, self.max);
        self.session.ctrl.update(|s| {
            s.speed = speed;
            s.max = max;
            s.pace_gen += 1;
        });
    }

    fn start_recording(&self) {
        let mut board = self.session.board.lock().expect("board lock");
        board.rec = Some(Recording::new(self.elf.display().to_string()));
        board.status = "recording".into();
    }

    /// Stops recording and returns what was recorded.
    fn take_recording(&self) -> Option<Recording> {
        self.session.board.lock().expect("board lock").rec.take()
    }

    fn save_recording(&self, rec: &Recording, base: &Path, formats: &[Format]) {
        let status = match rec.save_all(base, formats) {
            Ok(files) => format!(
                "saved {} samples, {} calibration events to {}",
                rec.samples.len(),
                rec.cal.len(),
                files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")
            ),
            Err(e) => format!("could not save recording: {e}"),
        };
        eprintln!("{status}");
        set_status(&self.session.board, status);
    }

    fn save_cfg_recording(&self) {
        if let (Some(r), Some(mut rec)) = (&self.record, self.take_recording()) {
            if !r.calibrations {
                rec.cal.clear();
            }
            self.save_recording(&rec, &r.file, &r.formats);
        }
    }

    /// Stops the recording and asks where to save it: the name chosen is
    /// written as both .mf4 and .h5.
    fn save_recording_as(&self) {
        let Some(rec) = self.take_recording() else {
            return;
        };
        let stem = self
            .elf
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "recording".into());
        let path = rfd::FileDialog::new()
            .set_title("Save recording (writes .mf4 and .h5)")
            .set_file_name(&stem)
            .save_file();
        match path {
            Some(path) => self.save_recording(&rec, &path, &[Format::Mf4, Format::H5]),
            // Cancelled: keep the samples so they can be saved later.
            None => self.session.board.lock().expect("board lock").rec = Some(rec),
        }
    }

    fn recording(&self) -> Option<usize> {
        let board = self.session.board.lock().expect("board lock");
        board.rec.as_ref().map(|r| r.samples.len())
    }

    /// `<elf>_<t>s.<ext>` in the working directory, for toolbar captures.
    fn capture_name(&self, t: u64, ext: &str) -> PathBuf {
        let stem = self.elf.file_stem().unwrap_or_default().to_string_lossy();
        PathBuf::from(format!("{stem}_{:.3}s.{ext}", t as f64 / 1e9))
    }

    /// The toolbar video, if one is running.
    fn manual_clip(&mut self) -> Option<&mut Clip> {
        self.clips.iter_mut().find(|c| !c.done && c.stop == u64::MAX)
    }

    /// Ends a clip and finishes its file in the background.
    fn finish_clip(&mut self, i: usize) {
        self.clips[i].done = true;
        if let Some(v) = self.clips[i].video.take() {
            let board = Arc::clone(&self.session.board);
            self.finishing.push(thread::spawn(move || {
                let status = v.finish().unwrap_or_else(|e| e);
                eprintln!("{status}");
                set_status(&board, status);
            }));
        } else {
            set_status(&self.session.board, format!("{}: no frames captured", self.clips[i].file.display()));
        }
    }

    /// Where the harness must hold next so the window can capture: the
    /// next image, the next frame of a scaled video, and `stop_at`.
    fn next_hold(&self) -> Option<u64> {
        let shots = self.shots.iter().map(|s| s.0);
        let clips = self
            .clips
            .iter()
            .filter(|c| !c.done && c.scaled)
            .map(|c| c.next.max(c.start));
        let stop = self.stop_at.filter(|_| !self.stopped_at_end);
        shots.chain(clips).chain(stop).min()
    }

    /// Takes a captured frame at virtual time `t`: saves the images due and
    /// feeds the videos.
    fn on_frame(&mut self, t: u64, img: &egui::ColorImage) {
        let (due, later): (Vec<_>, Vec<_>) = self.shots.drain(..).partition(|s| s.0 <= t);
        self.shots = later;
        for (_, file) in due {
            let status = match capture::save_image(img, &file) {
                Ok(()) => format!("saved {} at t = {:.3} s", file.display(), t as f64 / 1e9),
                Err(e) => e,
            };
            eprintln!("{status}");
            set_status(&self.session.board, status);
        }
        for i in 0..self.clips.len() {
            let c = &mut self.clips[i];
            if c.done || t < c.start {
                continue;
            }
            let count = if c.scaled {
                let mut n = 0;
                while c.next <= t && c.next < c.stop {
                    n += 1;
                    c.next += c.period();
                }
                n
            } else if t < c.stop {
                let wall0 = *c.wall0.get_or_insert_with(Instant::now);
                let due = (wall0.elapsed().as_secs_f64() * f64::from(c.fps)) as u64 + 1;
                due.saturating_sub(c.video.as_ref().map_or(0, |v| v.frames)) as u32
            } else {
                0
            };
            if count > 0 {
                match &mut c.video {
                    Some(v) => v.push(img, count),
                    None => match capture::Video::start(&c.file, c.fps, img) {
                        Ok(mut v) => {
                            v.push(img, count - 1);
                            c.video = Some(v);
                        }
                        Err(e) => {
                            c.done = true;
                            eprintln!("{e}");
                            set_status(&self.session.board, e);
                            continue;
                        }
                    },
                }
            }
            if (c.scaled && c.next >= c.stop) || (!c.scaled && t >= c.stop) {
                self.finish_clip(i);
            }
        }
    }

    /// Before drawing: takes delivered screenshots and moves the hold on.
    fn capture_begin(&mut self, ctx: &egui::Context, t: u64) {
        let shots: Vec<(egui::UserData, Arc<egui::ColorImage>)> = ctx.input(|i| {
            i.raw
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Screenshot { user_data, image, .. } => Some((user_data.clone(), Arc::clone(image))),
                    _ => None,
                })
                .collect()
        });
        for (data, img) in shots {
            match data.data.as_ref().and_then(|d| d.downcast_ref::<Shot>()) {
                Some(Shot::Sync(t)) => {
                    self.in_flight = false;
                    self.on_frame(*t, &img);
                }
                Some(Shot::Manual(path)) => {
                    let status = match capture::save_image(&img, path) {
                        Ok(()) => format!("saved {}", path.display()),
                        Err(e) => e,
                    };
                    set_status(&self.session.board, status);
                }
                None => {}
            }
        }
        // Unscaled videos past their end get no more frames.
        for i in 0..self.clips.len() {
            if !self.clips[i].done && !self.clips[i].scaled && t >= self.clips[i].stop {
                self.finish_clip(i);
            }
        }
        if let Some(stop) = self.stop_at {
            if !self.stopped_at_end && t >= stop {
                self.stopped_at_end = true;
                self.stop();
                set_status(&self.session.board, format!("stopped at t = {:.3} s", t as f64 / 1e9));
            }
        }
        let hold = self.next_hold();
        if hold != self.hold {
            self.hold = hold;
            self.session.ctrl.update(|s| s.hold_at = hold);
        }
    }

    /// After drawing: asks for a screenshot of this frame when one is due,
    /// and closes the window when a `[sim] exit` run is done.
    fn capture_end(&mut self, ctx: &egui::Context, t: u64) {
        let alive = !self.session.ctrl.quitting();
        let held = self.hold.is_some_and(|h| t >= h);
        let wall = self.clips.iter().any(|c| !c.done && !c.scaled && t >= c.start && t < c.stop);
        if alive && !self.in_flight && (held || wall) {
            self.in_flight = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(Shot::Sync(t))));
        }
        let pending = !self.shots.is_empty() || self.clips.iter().any(|c| !c.done);
        let at_end = self.stop_at.is_none() || self.stopped_at_end;
        if self.exit && !self.exiting && !pending && at_end && !self.in_flight {
            self.exiting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// RV1 and the user switches SW1/SW2, driven through the harness.
    fn input_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("inputs").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("RV1");
                ui.add(egui::Slider::new(&mut self.pot, 0..=4095).text("travel"));
                ui.separator();
                for (i, pressed) in self.switches.iter_mut().enumerate() {
                    let mut now = *pressed;
                    ui.toggle_value(&mut now, format!("SW{}", i + 1))
                        .on_hover_text("Click to press and hold; click again to release");
                    if now != *pressed {
                        *pressed = now;
                        self.session.board.lock().expect("board lock").sw[i] = now;
                        self.session
                            .ctrl
                            .drive(&format!("part:SW{}", i + 1), u32::from(now));
                    }
                }
            });
        });
        let connected = self.session.ctrl.sil.lock().expect("sil lock").is_some();
        if connected && self.sent_pot != Some(self.pot) {
            self.session.ctrl.drive("part:RV1", self.pot);
            self.session.board.lock().expect("board lock").rv1 = self.pot as u16;
            self.sent_pot = Some(self.pot);
        }
    }

    fn menu_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Load ELF…").clicked() {
                        ui.close();
                        let start = self.elf.parent().map(Path::to_path_buf);
                        let mut dialog = rfd::FileDialog::new()
                            .set_title("Load ELF")
                            .add_filter("ELF", &["elf"])
                            .add_filter("All files", &["*"]);
                        if let Some(dir) = start {
                            dialog = dialog.set_directory(dir);
                        }
                        if let Some(path) = dialog.pick_file() {
                            self.load(path);
                        }
                    }
                    if ui.button("Reload").clicked() {
                        ui.close();
                        self.load(self.elf.clone());
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("Simulation", |ui| {
                    let running = self.session.ctrl.running();
                    if ui.add_enabled(!running, egui::Button::new("Run")).clicked() {
                        self.run();
                        ui.close();
                    }
                    if ui.add_enabled(running, egui::Button::new("Stop")).clicked() {
                        self.stop();
                        ui.close();
                    }
                    if ui
                        .add_enabled(!running, egui::Button::new("Step"))
                        .clicked()
                    {
                        self.step();
                        ui.close();
                    }
                    let a2ls = self.a2l_files();
                    if !a2ls.is_empty() {
                        ui.separator();
                        let label = format!("Launch XCP client ({} A2L)", a2ls.len());
                        if ui.button(label).on_hover_text(
                            a2ls.iter().map(|a| a.display().to_string()).collect::<Vec<_>>().join("\n"),
                        ).clicked() {
                            self.launch_xcp(&a2ls);
                            ui.close();
                        }
                    }
                });
                ui.menu_button("Record", |ui| {
                    let rec = self.recording();
                    if ui
                        .add_enabled(rec.is_none(), egui::Button::new("Start recording"))
                        .on_hover_text("Sample D7, SW1, SW2 and RV1 at every 1 ms SYNC, and XCP calibrations")
                        .clicked()
                    {
                        self.start_recording();
                        ui.close();
                    }
                    if ui
                        .add_enabled(rec.is_some(), egui::Button::new("Stop and save…"))
                        .on_hover_text("Save as both .mf4 (MDF4) and .h5 (HDF5)")
                        .clicked()
                    {
                        ui.close();
                        self.save_recording_as();
                    }
                    if ui
                        .add_enabled(rec.is_some(), egui::Button::new("Discard"))
                        .clicked()
                    {
                        self.take_recording();
                        ui.close();
                    }
                });
                ui.menu_button("Settings", |ui| {
                    ui.label(format!("CAN bus on the host ({})", hostcan::KIND));
                    let before = self.can_bind.clone();
                    let mut bind = before.clone();
                    ui.radio_value(&mut bind, CanBind::Auto, "Auto: can0 if present, else vcan0");
                    ui.radio_value(&mut bind, CanBind::Iface("vcan0".into()), "vcan0");
                    ui.radio_value(&mut bind, CanBind::Iface("can0".into()), "can0");
                    ui.horizontal(|ui| {
                        let custom = CanBind::Iface(self.can_custom.clone());
                        ui.radio_value(&mut bind, custom, "Other:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.can_custom).desired_width(80.0),
                        );
                    });
                    ui.radio_value(&mut bind, CanBind::Off, "Off (log only)");
                    match before.resolve() {
                        Ok(Some(i)) => ui.weak(format!("bound to {i}")),
                        Ok(None) => ui.weak("not bound"),
                        Err(e) => ui.weak("interface missing").on_hover_text(e),
                    };
                    if bind != before {
                        self.can_bind = bind;
                        ui.close();
                        // A stopped QEMU takes the new bus when it is started.
                        if !self.session.ctrl.quitting() {
                            self.load(self.elf.clone());
                        }
                    }
                });
                ui.menu_button("View", |ui| {
                    ui.checkbox(&mut self.show_plot, "Plot");
                    ui.checkbox(&mut self.show_can, "CAN Frames");
                    ui.add_enabled(
                        self.show_can,
                        egui::Checkbox::new(&mut self.can_popped, "Pop out CAN Frames"),
                    );
                    ui.separator();
                    if ui.button("⟳ Rotate board").clicked() {
                        self.rotation = (self.rotation + 1) % 4;
                    }
                });
            });
        });
    }

    /// Two rows. Top: running the simulation (run control, speed, time,
    /// QEMU). Bottom: getting data out (screenshot, video, recording) and
    /// the connections (GDB, CAN).
    fn tool_bar(&mut self, ctx: &egui::Context, t: u64, speedup: f64) {
        egui::TopBottomPanel::top("tools").show(ctx, |ui| {
            let running = self.session.ctrl.running();
            let alive = !self.session.ctrl.quitting();
            ui.horizontal(|ui| {
                if ui.add_enabled(!running, egui::Button::new("▶ Run")).clicked() {
                    self.run();
                }
                if ui.add_enabled(running, egui::Button::new("⏹ Stop")).clicked() {
                    self.stop();
                }
                if ui
                    .add_enabled(!running, egui::Button::new("⏭ Step"))
                    .on_hover_text("Run one 1 ms lockstep quantum")
                    .clicked()
                {
                    self.step();
                }
                ui.separator();
                ui.label("Speed");
                let sp = ui
                    .add_enabled(
                        !self.max,
                        egui::DragValue::new(&mut self.speed)
                            .range(0.01..=1000.0)
                            .speed(0.05)
                            .max_decimals(2)
                            .suffix("×"),
                    )
                    .on_hover_text("Multiple of real time: 2 runs twice as fast, 0.5 half as fast");
                let mx = ui
                    .checkbox(&mut self.max, "max")
                    .on_hover_text("Run as fast as the host allows");
                if sp.changed() || mx.changed() {
                    self.push_pace();
                }
                let actual = if running && alive {
                    format!("{speedup:>6.2}× actual")
                } else {
                    "     —× actual".into()
                };
                ui.monospace(actual).on_hover_text("Virtual time over wall time, last 0.5 s");
                ui.separator();
                ui.monospace(format!("t = {:>10.3} s", t as f64 / 1e9));
                ui.separator();
                if alive {
                    if ui.button("⏏ Stop QEMU").on_hover_text("Kill QEMU").clicked() {
                        self.stop_qemu();
                    }
                } else if ui.button("⏻ Start QEMU").on_hover_text("Start QEMU with the loaded ELF").clicked() {
                    self.load(self.elf.clone());
                }
                let name = self
                    .elf
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.label(name).on_hover_text(self.elf.display().to_string());
            });
            ui.horizontal(|ui| {
                if ui
                    .button("⟳ Rotate")
                    .on_hover_text("Rotate the board 90° clockwise")
                    .clicked()
                {
                    self.rotation = (self.rotation + 1) % 4;
                }
                ui.separator();
                if ui
                    .button("📷 Screenshot")
                    .on_hover_text("Save the window as PNG in the working directory")
                    .clicked()
                {
                    let path = self.capture_name(t, "png");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(Shot::Manual(path))));
                }
                let recording_video = self.manual_clip().map(|c| c.video.as_ref().map_or(0.0, |v| v.seconds()));
                match recording_video {
                    Some(secs) => {
                        if ui
                            .button(egui::RichText::new(format!("⏹ Video {secs:.1} s")).color(egui::Color32::from_rgb(220, 40, 40)))
                            .clicked()
                        {
                            if let Some(i) = self.clips.iter().position(|c| !c.done && c.stop == u64::MAX) {
                                self.finish_clip(i);
                            }
                        }
                    }
                    None => {
                        if ui
                            .add_enabled(alive, egui::Button::new("⏺ Video"))
                            .on_hover_text("Record the window as WebM (VP9) in the working directory")
                            .clicked()
                        {
                            let file = self.capture_name(t, "webm");
                            self.clips.push(Clip {
                                file,
                                start: t,
                                stop: u64::MAX,
                                fps: 30,
                                scaled: self.scaled,
                                video: None,
                                next: t,
                                wall0: None,
                                done: false,
                            });
                        }
                    }
                }
                ui.checkbox(&mut self.scaled, "scaled").on_hover_text(
                    "Take frames on virtual time, so the video plays at 1× whatever the run speed",
                );
                ui.separator();
                match self.recording() {
                    Some(n) => {
                        ui.colored_label(egui::Color32::from_rgb(220, 40, 40), format!("● REC {n}"));
                        if ui.button("Save…").on_hover_text("Stop and save as .mf4 and .h5").clicked() {
                            self.save_recording_as();
                        }
                    }
                    None => {
                        if ui
                            .button("● Record")
                            .on_hover_text("Sample D7, SW1, SW2, RV1 at every 1 ms SYNC, and XCP calibrations")
                            .clicked()
                        {
                            self.start_recording();
                        }
                    }
                }
                ui.separator();
                let gdb_toggled = ui
                    .checkbox(&mut self.gdb, "GDB server")
                    .on_hover_text(format!("Start QEMU with its gdbstub: target remote :{}", self.gdb_port))
                    .changed();
                ui.add_enabled(!self.gdb, egui::DragValue::new(&mut self.gdb_port).range(1024..=65535));
                // The gdbstub is a QEMU option: a running QEMU restarts to take it.
                if gdb_toggled && alive {
                    self.load(self.elf.clone());
                }
                ui.separator();
                if !alive {
                    // QEMU is stopped: the bus can be changed before it starts.
                    self.can_picker(ui);
                } else {
                    let host = self.session.board.lock().expect("board lock").can_host.clone();
                    match host.unwrap_or_else(|| self.can_bind.resolve()) {
                        Ok(Some(i)) => ui.label(format!("CAN ⇄ {i}")).on_hover_text("Stop QEMU to change the CAN bus"),
                        Ok(None) => ui.weak("CAN not bound"),
                        Err(e) => ui
                            .colored_label(ui.visuals().warn_fg_color, "CAN not connected")
                            .on_hover_text(e),
                    };
                }
            });
        });
    }

    /// The toolbar's CAN bus editor, shown while QEMU is stopped.
    fn can_picker(&mut self, ui: &mut egui::Ui) {
        ui.label("CAN ⇄");
        let mut bind = self.can_bind.clone();
        let text = match &bind {
            CanBind::Off => "off".to_string(),
            CanBind::Auto => "auto".to_string(),
            CanBind::Iface(n) => n.clone(),
        };
        egui::ComboBox::from_id_salt("can_bind")
            .selected_text(text)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut bind, CanBind::Auto, "auto (can0, else vcan0)");
                for name in hostcan::ifaces() {
                    let iface = CanBind::Iface(name.clone());
                    ui.selectable_value(&mut bind, iface, name);
                }
                ui.selectable_value(&mut bind, CanBind::Off, "off (log only)");
            });
        let edit = ui
            .add(
                egui::TextEdit::singleline(&mut self.can_custom)
                    .hint_text("other, e.g. vcan1")
                    .desired_width(80.0),
            )
            .on_hover_text("Type an interface name and press Enter");
        if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            let name = self.can_custom.trim();
            if !name.is_empty() {
                bind = CanBind::parse(name);
            }
        }
        self.can_bind = bind;
        if let Err(e) = self.can_bind.resolve() {
            ui.colored_label(ui.visuals().warn_fg_color, "missing").on_hover_text(e);
        }
    }

    fn run(&self) {
        self.session.ctrl.update(|s| s.running = true);
    }

    fn stop(&self) {
        self.session.ctrl.update(|s| {
            s.running = false;
            s.steps = 0;
        });
    }

    fn step(&self) {
        self.session.ctrl.update(|s| s.steps += 1);
    }

    /// The floating CAN window, when it is popped out.
    fn can_window(&mut self, ctx: &egui::Context) {
        if !self.show_can || !self.can_popped {
            return;
        }
        let mut open = true;
        egui::Window::new("CAN Frames")
            .open(&mut open)
            .default_size([560.0, 320.0])
            .show(ctx, |ui| self.can_contents(ui));
        self.show_can = open;
    }

    /// Frame count, Clear, Dock/Pop out, and the frames in `candump -ta` form.
    fn can_contents(&mut self, ui: &mut egui::Ui) {
        let mut board = self.session.board.lock().expect("board lock");
        ui.horizontal(|ui| {
            if !self.can_popped {
                ui.strong("CAN Frames");
            }
            ui.label(format!("{} frames", board.can.len()));
            if ui.button("Clear").clicked() {
                board.can.clear();
            }
            let label = if self.can_popped { "Dock" } else { "Pop out" };
            if ui.button(label).clicked() {
                self.can_popped = !self.can_popped;
            }
            if !self.can_popped && ui.button("✕").on_hover_text("Close (reopen from View)").clicked() {
                self.show_can = false;
            }
            ui.separator();
            if ui.button("Load DBC…").clicked() {
                let mut dialog = rfd::FileDialog::new()
                    .set_title("Load DBC")
                    .add_filter("CAN database", &["dbc", "DBC"]);
                if let Some(dir) = self.elf.parent() {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(path) = dialog.pick_file()
                {
                    match std::fs::read(&path)
                        .map_err(|e| e.to_string())
                        .and_then(|b| dbc::Dbc::parse(&String::from_utf8_lossy(&b)))
                    {
                        Ok(d) => {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            self.decoder = Some(dbc::Decoder::new(d, name.into_owned()));
                        }
                        Err(e) => board.status = format!("DBC {}: {e}", path.display()),
                    }
                }
            }
            if let Some(d) = &self.decoder {
                ui.weak(&d.name);
                if ui.small_button("✕").on_hover_text("Unload the DBC").clicked() {
                    self.decoder = None;
                }
            }
            if self.decoder.is_some() {
                ui.checkbox(&mut self.can_diff, "diff")
                    .on_hover_text("Highlight a changed value in amber for 1 s");
                ui.checkbox(&mut self.can_raw, "Raw dump");
            }
        });
        ui.separator();
        if let (Some(d), false) = (&self.decoder, self.can_raw) {
            drop(board);
            signal_table(ui, d, self.can_diff);
            return;
        }
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::both()
            .id_salt("can")
            .stick_to_bottom(true)
            .auto_shrink(false)
            .show_rows(ui, row, board.can.len(), |ui, range| {
                for line in &board.can[range] {
                    ui.monospace(line);
                }
            });
    }

    fn new(cc: &eframe::CreationContext<'_>, cfg: Config, peers: Vec<PathBuf>) -> Self {
        let image = image::load_from_memory(BOARD_JPEG).expect("board jpeg");
        let rgba = image.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let texture =
            cc.egui_ctx
                .load_texture("devkit-mpc5744p", color, egui::TextureOptions::LINEAR);
        let can = CanBind::parse(&cfg.sim.can);
        let mut plot = plot::Plot::new(cfg.plot.window.clamp(0.01, HIST as f64 / 1000.0));
        for s in &cfg.plot.signals {
            for a in s.axis.iter().filter_map(|a| plot::Axis::parse(a)) {
                plot.set(&s.name, a);
            }
        }
        let mut status = None;
        let decoder = cfg.sim.dbc.as_ref().and_then(|p| {
            match std::fs::read(p).map_err(|e| e.to_string()).and_then(|b| dbc::Dbc::parse(&String::from_utf8_lossy(&b))) {
                Ok(d) => Some(dbc::Decoder::new(d, p.file_name().unwrap_or_default().to_string_lossy().into_owned())),
                Err(e) => {
                    status = Some(format!("DBC {}: {e}", p.display()));
                    None
                }
            }
        });
        let mut shots: Vec<(u64, PathBuf)> = cfg.image.iter().map(|i| (i.at_ns(), i.file.clone())).collect();
        shots.sort_by_key(|s| s.0);
        let clips = cfg
            .video
            .iter()
            .map(|v| Clip {
                file: v.file.clone(),
                start: config::secs_ns(v.start),
                stop: config::secs_ns(v.stop),
                fps: v.fps.clamp(1, 120),
                scaled: v.scaled,
                video: None,
                next: config::secs_ns(v.start),
                wall0: None,
                done: false,
            })
            .collect();
        let mut view = Self {
            session: Session::stopped(),
            elf: cfg.sim.elf[0].clone(),
            can_custom: match &can {
                CanBind::Iface(i) => i.clone(),
                _ => "slcan0".into(),
            },
            can_bind: can,
            texture,
            show_can: true,
            can_popped: true,
            rotation: 0,
            decoder,
            can_raw: false,
            can_diff: false,
            pot: 2048,
            sent_pot: None,
            switches: [false; 2],
            record: cfg.record,
            peers,
            gdb: cfg.sim.gdb.is_some(),
            gdb_port: cfg.sim.gdb.unwrap_or(1234),
            attach: match (cfg.sim.attach.clone(), cfg.sim.qmp.clone()) {
                (Some(sil), Some(qmp)) => Some((sil, qmp)),
                _ => None,
            },
            speed: cfg.sim.speed,
            max: cfg.sim.max,
            cal_cfg: cfg.calibration,
            shots,
            clips,
            scaled: true,
            in_flight: false,
            hold: None,
            stop_at: cfg.sim.stop_at.map(config::secs_ns),
            stopped_at_end: false,
            exit: cfg.sim.exit,
            exiting: false,
            finishing: Vec::new(),
            plot,
            show_plot: cfg.plot.show,
        };
        if cfg.sim.start {
            // Hold at the first capture before the first quantum runs.
            let hold = view.next_hold();
            view.start_session();
            view.hold = hold;
            view.session.ctrl.update(|s| s.hold_at = hold);
            if view.record.is_some() {
                view.start_recording();
            }
        }
        if let Some(s) = status {
            set_status(&view.session.board, s);
        }
        view
    }
}

impl eframe::App for View {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint();
        let board = self
            .session
            .board
            .lock()
            .expect("board lock")
            .clone_lights();
        self.capture_begin(ctx, board.t);
        self.menu_bar(ctx);
        self.tool_bar(ctx, board.t, board.speedup);
        self.input_bar(ctx);
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.label(&board.status);
        });
        let frames = std::mem::take(&mut self.session.board.lock().expect("board lock").frames);
        if let Some(d) = &mut self.decoder {
            frames.iter().for_each(|f| d.feed(f));
        }
        self.can_window(ctx);
        if self.show_plot {
            egui::SidePanel::right("plot")
                .resizable(true)
                .default_width(ctx.content_rect().width() * 0.38)
                .min_width(260.0)
                .show(ctx, |ui| {
                    let b = self.session.board.lock().expect("board lock");
                    self.plot.learn(&b.cal);
                    ui.horizontal(|ui| {
                        ui.strong("Channels");
                        ui.add(
                            egui::DragValue::new(&mut self.plot.window)
                                .range(0.01..=HIST as f64 / 1000.0)
                                .speed(0.1)
                                .suffix(" s"),
                        )
                        .on_hover_text("Time across the plot");
                    });
                    self.plot.table(ui, &b.hist, &b.cal);
                    ui.separator();
                    self.plot.draw(ui, &b.hist, &b.cal, b.t as f64 / 1e9);
                });
        }
        if self.show_can && !self.can_popped {
            // Docked under the board; drag the top edge to resize it.
            egui::TopBottomPanel::bottom("can")
                .resizable(true)
                .default_height(220.0)
                .min_height(80.0)
                .max_height(ctx.content_rect().height() * 0.8)
                .show(ctx, |ui| self.can_contents(ui));
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let available = ui.available_size();
            let rot = self.rotation;
            let mut image_size = self.texture.size_vec2();
            if rot % 2 == 1 {
                image_size = egui::vec2(image_size.y, image_size.x);
            }
            let scale = (available.x / image_size.x).min(available.y / image_size.y);
            let size = image_size * scale;
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            // Image fraction (x, y) to a point on screen, turned `rot`
            // quarter turns clockwise.
            let at = |v: egui::Vec2| {
                let (mut x, mut y) = (v.x, v.y);
                for _ in 0..rot {
                    (x, y) = (1.0 - y, x);
                }
                rect.min + rect.size() * egui::vec2(x, y)
            };
            let mut mesh = egui::Mesh::with_texture(self.texture.id());
            for (x, y) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: at(egui::vec2(x, y)),
                    uv: egui::pos2(x, y),
                    color: egui::Color32::WHITE,
                });
            }
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            ui.painter().add(egui::Shape::mesh(mesh));
            let center = at(egui::vec2(D7_X, D7_Y));
            let radius = (rect.width().min(rect.height()) * 0.012).max(6.0);
            paint_channel(
                ui,
                center + egui::vec2(-radius * 0.7, 0.0),
                radius,
                board.red,
                egui::Color32::from_rgb(220, 30, 30),
            );
            paint_channel(
                ui,
                center,
                radius,
                board.green,
                egui::Color32::from_rgb(30, 200, 50),
            );
            paint_channel(
                ui,
                center + egui::vec2(radius * 0.7, 0.0),
                radius,
                board.blue,
                egui::Color32::from_rgb(40, 80, 230),
            );
            // One LED per J1 pad, a little under half the pin pitch wide so
            // neighbours never overlap. Lit when its pad is high and PB6 low.
            let board_w = if rot % 2 == 1 { rect.height() } else { rect.width() };
            let pitch = board_w * 15.7 / 746.0;
            for (i, (_, _, x, y, c)) in J1_LEDS.iter().enumerate() {
                let center = at(egui::vec2(*x, *y));
                let on = board.j1[i] && board.j1_return_low;
                ui.painter().circle_stroke(
                    center,
                    pitch * 0.45,
                    egui::Stroke::new(1.0, egui::Color32::WHITE),
                );
                paint_channel(
                    ui,
                    center,
                    pitch * 0.42,
                    on,
                    egui::Color32::from_rgb(c[0], c[1], c[2]),
                );
                if on {
                    ui.painter().circle_filled(
                        center,
                        pitch * 0.7,
                        egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], 60),
                    );
                }
            }
        });
        self.capture_end(ctx, board.t);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.session.ctrl.shutdown();
        self.save_cfg_recording();
        for i in 0..self.clips.len() {
            if !self.clips[i].done {
                self.finish_clip(i);
            }
        }
        for h in self.finishing.drain(..) {
            let _ = h.join();
        }
    }
}

impl Board {
    fn clone_lights(&self) -> Board {
        Board {
            red: self.red,
            green: self.green,
            blue: self.blue,
            j1: self.j1,
            j1_return_low: self.j1_return_low,
            status: self.status.clone(),
            t: self.t,
            speedup: self.speedup,
            ..Default::default()
        }
    }
}

/// Message, signal, rate and value for every signal in the DBC, one row each,
/// updated in place.
fn signal_table(ui: &mut egui::Ui, d: &dbc::Decoder, diff: bool) {
    use egui_extras::{Column, TableBuilder};
    let amber = egui::Color32::from_rgb(255, 176, 0);
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace) + 4.0;
    let rows: Vec<(&dbc::Message, &dbc::Signal)> = d
        .dbc
        .messages
        .values()
        .flat_map(|m| m.signals.iter().map(move |s| (m, s)))
        .collect();
    TableBuilder::new(ui)
        .id_salt("can-signals")
        .striped(true)
        .resizable(true)
        .auto_shrink(false)
        .column(Column::auto().at_least(140.0))
        .column(Column::auto().at_least(160.0))
        .column(Column::auto().at_least(80.0))
        .column(Column::remainder())
        .header(row_h, |mut h| {
            for t in ["Message", "Signal", "Rate", "Value"] {
                h.col(|ui| {
                    ui.strong(t);
                });
            }
        })
        .body(|body| {
            body.rows(row_h, rows.len(), |mut row| {
                let (m, s) = rows[row.index()];
                let st = d.state.get(&m.id);
                let id = m.id & !dbc::EXT_FLAG;
                row.col(|ui| {
                    ui.monospace(format!("{id:03X} {}", m.name));
                });
                row.col(|ui| {
                    ui.monospace(&s.name);
                });
                row.col(|ui| {
                    let rate = st.and_then(|st| st.rate());
                    ui.monospace(rate.map_or("—".into(), |r| format!("{r:.1} Hz")));
                });
                row.col(|ui| match st.and_then(|st| st.last.get(&s.name)) {
                    Some((v, changed)) => {
                        let mut text = egui::RichText::new(v).monospace();
                        if diff && changed.elapsed() < Duration::from_secs(1) {
                            text = text.background_color(amber).color(egui::Color32::BLACK);
                        }
                        ui.label(text);
                    }
                    None => {
                        ui.weak("—");
                    }
                });
            });
        });
}

fn paint_channel(ui: &egui::Ui, center: egui::Pos2, radius: f32, on: bool, color: egui::Color32) {
    let color = if on {
        color
    } else {
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40)
    };
    ui.painter().circle_filled(center, radius, color);
}

fn run_qemu(
    board: Arc<Mutex<Board>>,
    ctrl: Arc<Ctrl>,
    elf: PathBuf,
    can: CanBind,
    gdb: Option<u16>,
    snoop: Option<xcp::Snoop>,
    attach: Option<(Endpoint, Endpoint)>,
) {
    let result = run_qemu_inner(&board, &ctrl, &elf, &can, gdb, snoop, attach);
    if !ctrl.quitting() {
        match result {
            Err(err) => set_status(&board, err),
            Ok(()) => set_status(&board, "QEMU exited"),
        }
    }
    ctrl.shutdown();
}

/// Purpose: Open the board window on a machine a test already started.
/// Rationale: Pytest owns QEMU; the GUI must not spawn a second process.
/// Assumptions: `[sim] attach` and `[sim] qmp` name sockets that already exist.
/// Constraints: QEMU still accepts one SIL chardev client.
/// Reference: Req: SRS106, plans/20261224_225301_sil-tools-pytest-suite-gaps.md
fn run_qemu_inner(
    board: &Arc<Mutex<Board>>,
    ctrl: &Ctrl,
    elf: &Path,
    can: &CanBind,
    gdb: Option<u16>,
    snoop: Option<xcp::Snoop>,
    attach: Option<(Endpoint, Endpoint)>,
) -> Result<(), String> {
    let qemu_log = Arc::new(Mutex::new(String::new()));
    let (sil_end, qmp_end, _held) = if let Some((sil, qmp)) = attach {
        sil.check().map_err(|e| format!("SIL: {e}"))?;
        qmp.check().map_err(|e| format!("QMP: {e}"))?;
        (sil, qmp, None)
    } else {
        let qemu = qemu_path();
        if !qemu.is_file() {
            return Err(format!("QEMU is not at {} (put it on PATH or set E200_QEMU)", qemu.display()));
        }
        if !elf.is_file() {
            return Err(format!("ELF is not at {}", elf.display()));
        }
        static SESSION: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "devkit-sil-{}-{}",
            std::process::id(),
            SESSION.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let held = Sim {
            ctrl,
            _dir: tempfile_dir::Dir(dir.clone()),
        };
        let (sil_end, qmp_end) = Endpoint::pair(&dir).map_err(|e| e.to_string())?;
        let can_path = dir.join("can0.log");
        // A missing interface is reported but does not stop the simulation.
        let can_host = match can.resolve() {
            Ok(Some(i)) => hostcan::ready(&qemu).map(|()| Some(i)),
            other => other,
        };
        board.lock().expect("board lock").can_host = Some(can_host.clone());
        let (host_if, can_note) = match can_host {
            Ok(Some(i)) => (Some(i.clone()), format!("CAN bridged to {i}")),
            Ok(None) => (None, String::new()),
            Err(e) => {
                eprintln!("CAN is not connected to the host: {e}");
                (None, e)
            }
        };
        let mut cmd = Command::new(&qemu);
        #[cfg(windows)]
        win::quiet(&mut cmd);
        cmd.args(["-object", "can-bus,id=canbus0"]);
        // The host backends must come after the bus they link to.
        if let Some(i) = &host_if {
            cmd.args(["-object", &hostcan::qemu_object(i)]);
        }
        if let Some(port) = gdb {
            cmd.args(["-gdb", &format!("tcp::{port}")]);
        }
        let mut child = cmd
            .args([
                "-display",
                "none",
                "-M",
                "devkit-mpc5744p,sil=sil,sil-strict=on,canbus0=canbus0",
                "-object",
                &format!(
                    "can-host-candump,id=canlog0,file={},if=can0,canbus=canbus0",
                    can_path.display()
                ),
                "-chardev",
                &format!("socket,id=sil,{}", sil_end.chardev()),
                "-chardev",
                &format!("socket,id=qmp,{}", qmp_end.chardev()),
                "-mon",
                "chardev=qmp,mode=control",
                "-icount",
                "shift=4,sleep=off",
                "-kernel",
            ])
            .arg(elf)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", qemu.display()))?;

        let stderr = child.stderr.take();
        let err_board = Arc::clone(board);
        let err_log = Arc::clone(&qemu_log);
        if let Some(stderr) = stderr {
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if !line.is_empty() {
                        *err_log.lock().expect("qemu log") = line.clone();
                        set_status(&err_board, line);
                    }
                }
            });
        }

        *ctrl.child.lock().expect("child lock") = Some(child);
        if !can_note.is_empty() {
            set_status(board, can_note);
        }
        if ctrl.quitting() {
            return Ok(());
        }
        let can_board = Arc::clone(board);
        thread::spawn(move || tail_can(&can_path, &can_board, snoop));
        (sil_end, qmp_end, Some(held))
    };

    let qmp = qmp_end.connect().map_err(|err| qemu_failure(ctrl, &qemu_log, err))?;
    let hash = map_hash(qmp)?;
    let sil = sil_end.connect()?;
    let reader = BufReader::new(sil.try_clone().map_err(|e| e.to_string())?);
    *ctrl.sil.lock().expect("sil lock") = Some((sil, 0));
    let hello = |count: Vec<String>| {
        ctrl.send(json!({
            "type": "HELLO",
            "version": 2,
            "board": "DEVKIT-MPC5744P",
            "rev": "E1",
            "soc": "MPC5744P",
            "map_hash": hash,
            "mode": "lockstep",
            "quantum_ns": 1_000_000,
            "observe": "events",
            "count": count
        }))
    };
    // Pad nets are counted, one COUNT per quantum, instead of one OBSERVE
    // per edge: a 100 kHz PWM pad is 200,000 OBSERVE messages a second and
    // the window reads only the led: events. READY names the pad nets, so
    // the first HELLO counts nothing and the second counts every pad net.
    let mut lines = reader.lines();
    // Each HELLO answers READY and then SYNCs afresh, so everything up to
    // the second READY, the first session's SYNC among it, is dropped.
    let mut until_ready = || -> Result<Value, String> {
        loop {
            let line = lines
                .next()
                .ok_or("harness closed before READY")?
                .map_err(|e| e.to_string())?;
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match msg.get("type").and_then(Value::as_str) {
                Some("READY") => return Ok(msg),
                Some("ERROR") => return Err(format!("HELLO: {line}")),
                _ => {}
            }
        }
    };
    hello(Vec::new())?;
    let ready = until_ready()?;
    // The J1 LED pads and their return are observed, not counted: they
    // change at most 64 times a second.
    hello(
        pad_nets(&ready)
            .into_iter()
            .filter(|n| n != J1_RETURN && !J1_LEDS.iter().any(|l| l.0 == n))
            .collect(),
    )?;
    until_ready()?;
    set_status(board, "harness ready");

    let mut origin: Option<(u64, Instant)> = None;
    let mut pace_gen = u64::MAX;
    // (virtual ns, wall) at the start of the speed measurement.
    let mut meter: Option<(u64, Instant)> = None;
    for line in lines {
        let line = line.map_err(|e| e.to_string())?;
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        match msg.get("type").and_then(Value::as_str) {
            Some("OBSERVE") => {
                if let Some((channel, on)) = led_from_observe(&msg) {
                    let mut board = board.lock().expect("board lock");
                    match channel {
                        Channel::Red => board.red = on,
                        Channel::Green => board.green = on,
                        Channel::Blue => board.blue = on,
                    }
                    board.status = "Hello_World_FreeRTOS".to_string();
                } else if let Some((net, high)) = net_from_observe(&msg) {
                    let mut board = board.lock().expect("board lock");
                    if net == J1_RETURN {
                        board.j1_return_low = !high;
                    } else if let Some(i) = J1_LEDS.iter().position(|l| l.0 == net) {
                        board.j1[i] = high;
                    }
                }
            }
            Some("SYNC") => {
                let t = msg.get("t").and_then(Value::as_u64).unwrap_or(0);
                {
                    let mut b = board.lock().expect("board lock");
                    b.t = t;
                    let sample = Sample {
                        t,
                        red: b.red,
                        green: b.green,
                        blue: b.blue,
                        sw1: b.sw[0],
                        sw2: b.sw[1],
                        rv1: b.rv1,
                    };
                    if let Some(rec) = b.rec.as_mut() {
                        rec.samples.push(sample);
                    }
                    if b.hist.len() >= HIST {
                        b.hist.pop_front();
                    }
                    b.hist.push_back(sample);
                }
                let (speed, max, gen) = ctrl.pace();
                if gen != pace_gen {
                    pace_gen = gen;
                    origin = None;
                    meter = None;
                }
                let before = Instant::now();
                match ctrl.wait_turn(t) {
                    None => break,
                    // Pacing starts over after a stop or a capture hold.
                    Some(true) => {
                        origin = Some((t, Instant::now()));
                        if before.elapsed() > Duration::from_millis(250) {
                            meter = None;
                        }
                    }
                    Some(false) => {}
                }
                if !max {
                    let start = *origin.get_or_insert((t, Instant::now()));
                    let virt = t.saturating_sub(start.0) as f64 / 1e9;
                    let due = start.1 + Duration::from_secs_f64(virt / speed);
                    if let Some(wait) = due.checked_duration_since(Instant::now()) {
                        thread::sleep(wait);
                    }
                }
                let m = *meter.get_or_insert((t, Instant::now()));
                let wall = m.1.elapsed().as_secs_f64();
                if wall >= 0.5 {
                    board.lock().expect("board lock").speedup = t.saturating_sub(m.0) as f64 / 1e9 / wall;
                    meter = Some((t, Instant::now()));
                }
                let sync_seq = msg.get("seq").and_then(Value::as_i64).unwrap_or(0);
                ctrl.send(json!({"type": "CONTINUE", "ref": sync_seq}))?;
            }
            Some("ERROR") => {
                let code = msg.get("code").and_then(Value::as_str).unwrap_or("error");
                let message = msg.get("message").and_then(Value::as_str).unwrap_or("");
                set_status(board, format!("{code} {message}"));
            }
            Some("READY") => set_status(board, "harness ready"),
            _ => {}
        }
        // An attached machine has no child here; its end closes the socket.
        let exited = ctrl
            .child
            .lock()
            .expect("child lock")
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
        if exited || ctrl.quitting() {
            break;
        }
    }
    Ok(())
}

/// Follows the can-host-candump log and appends each frame to the board.
/// The log is closed when QEMU exits and the temporary directory goes away.
fn tail_can(path: &Path, board: &Arc<Mutex<Board>>, mut snoop: Option<xcp::Snoop>) {
    let start = Instant::now();
    let file = loop {
        match std::fs::File::open(path) {
            Ok(f) => break f,
            Err(_) if start.elapsed() < Duration::from_secs(5) => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(_) => return,
        }
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        match reader.read_line(&mut line) {
            Ok(0) => {
                if !path.exists() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Ok(_) if line.ends_with('\n') => {
                if let Some(text) = candump_display(line.trim_end()) {
                    let mut board = board.lock().expect("board lock");
                    if board.can.len() >= CAN_LINES {
                        board.can.drain(..CAN_LINES / 10);
                    }
                    board.can.push(text);
                    if let Some(f) = dbc::parse_log_frame(line.trim_end()) {
                        // Calibration reads and changes, stamped with virtual time.
                        if let Some(s) = snoop.as_mut() {
                            for mut e in s.feed(&f) {
                                e.t = board.t;
                                if let Some(rec) = board.rec.as_mut() {
                                    rec.cal.push(e.clone());
                                }
                                board.status = format!(
                                    "calibration {} {} = {}",
                                    e.name,
                                    if e.write { "changed" } else { "read" },
                                    e.value
                                );
                                board.cal.push(e);
                            }
                        }
                        if board.frames.len() >= CAN_LINES {
                            board.frames.drain(..CAN_LINES / 10);
                        }
                        board.frames.push(f);
                    }
                }
                line.clear();
            }
            Ok(_) => thread::sleep(Duration::from_millis(5)),
            Err(_) => return,
        }
    }
}

/// Turns a `candump -l` log line, `(1697535023.000000) can0 123#1122`, into
/// the line `candump -ta can0` prints, `(1697535023.000000)  can0  123   [2]  11 22`.
fn candump_display(log: &str) -> Option<String> {
    let mut parts = log.split_whitespace();
    let stamp = parts.next()?;
    let iface = parts.next()?;
    let frame = parts.next()?;
    let (id, rest) = frame.split_once('#')?;
    let id = format!("{id:>3}");
    let id = if id.len() > 3 { format!("{id:>8}") } else { id };
    if let Some(fd) = rest.strip_prefix('#') {
        let data = fd.get(1..).unwrap_or("");
        let bytes = hex_bytes(data)?;
        return Some(format!(
            "{stamp}  {iface}  {id}  [{:02}]  {}",
            bytes.len(),
            bytes.join(" ")
        ));
    }
    if let Some(dlc) = rest.strip_prefix('R') {
        let dlc = dlc.chars().next().and_then(|c| c.to_digit(16)).unwrap_or(0);
        return Some(format!("{stamp}  {iface}  {id}   [{dlc}]  remote request"));
    }
    let bytes = hex_bytes(rest)?;
    Some(format!(
        "{stamp}  {iface}  {id}   [{}]  {}",
        bytes.len(),
        bytes.join(" ")
    ))
}

fn hex_bytes(data: &str) -> Option<Vec<String>> {
    let data: String = data.chars().filter(|c| *c != '.').collect();
    if data.len() % 2 != 0 || !data.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(
        data.as_bytes()
            .chunks(2)
            .map(|c| String::from_utf8_lossy(c).to_uppercase())
            .collect(),
    )
}

fn led_from_observe(msg: &Value) -> Option<(Channel, bool)> {
    let id = msg.get("id").and_then(Value::as_str)?;
    let channel = match id {
        "led:D7-red" => Channel::Red,
        "led:D7-green" => Channel::Green,
        "led:D7-blue" => Channel::Blue,
        _ => return None,
    };
    let on = match msg.get("value").and_then(Value::as_str)? {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    Some((channel, on))
}

/// A net's level from an OBSERVE of `net:NAME`: the name and whether it is high.
fn net_from_observe(msg: &Value) -> Option<(&str, bool)> {
    let net = msg
        .get("id")
        .and_then(Value::as_str)?
        .strip_prefix("net:")?;
    let high = match msg.get("value").and_then(Value::as_str)? {
        "high" => true,
        "low" => false,
        _ => return None,
    };
    Some((net, high))
}

/// The board nets on MCU pads, from READY's `pads` list.
fn pad_nets(ready: &Value) -> Vec<String> {
    ready
        .get("pads")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("net").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn map_hash(mut qmp: Stream) -> Result<String, String> {
    let mut reader = BufReader::new(qmp.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    send_line(&mut qmp, &json!({"execute": "qmp_capabilities"}))?;
    line.clear();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    send_line(
        &mut qmp,
        &json!({
            "execute": "qom-get",
            "arguments": {"path": "/machine/sil-bridge", "property": "map-hash"}
        }),
    )?;
    line.clear();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let msg: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    msg.get("return")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("map-hash: {line}"))
}

fn send_line(stream: &mut Stream, value: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    stream.write_all(&bytes).map_err(|e| e.to_string())
}

fn qemu_failure(ctrl: &Ctrl, log: &Mutex<String>, err: String) -> String {
    thread::sleep(Duration::from_millis(150));
    let line = log.lock().expect("qemu log").clone();
    let dead = ctrl
        .child
        .lock()
        .expect("child lock")
        .as_mut()
        .and_then(|child| child.try_wait().ok().flatten())
        .is_some();
    if dead && !line.is_empty() {
        line
    } else {
        err
    }
}

fn set_status(board: &Arc<Mutex<Board>>, status: impl Into<String>) {
    if let Ok(mut board) = board.lock() {
        board.status = status.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_nets_from_ready() {
        let ready = serde_json::json!({"type":"READY","pads":[
            {"pad":"PA11","net":"PA11"},{"pad":"PC12","net":"D7_RED"},{"pad":"PB0"}]});
        assert_eq!(pad_nets(&ready), vec!["PA11", "D7_RED"]);
        assert!(pad_nets(&serde_json::json!({"type":"READY"})).is_empty());
    }

    #[test]
    fn observe_on_and_off() {
        let on = serde_json::json!({"type":"OBSERVE","id":"led:D7-red","value":"on"});
        let off = serde_json::json!({"type":"OBSERVE","id":"led:D7-blue","value":"off"});
        assert_eq!(led_from_observe(&on), Some((Channel::Red, true)));
        assert_eq!(led_from_observe(&off), Some((Channel::Blue, false)));
        let net = serde_json::json!({"type":"OBSERVE","id":"net:PA0","value":"high"});
        assert_eq!(led_from_observe(&net), None);
        assert_eq!(net_from_observe(&net), Some(("PA0", true)));
        let low = serde_json::json!({"type":"OBSERVE","id":"net:PB6","value":"low"});
        assert_eq!(net_from_observe(&low), Some(("PB6", false)));
        let float = serde_json::json!({"type":"OBSERVE","id":"net:PE7","value":"float"});
        assert_eq!(net_from_observe(&float), None);
    }

    #[test]
    fn candump_lines() {
        assert_eq!(
            candump_display("(1697535023.000000) can0 123#1122334455667788").as_deref(),
            Some("(1697535023.000000)  can0  123   [8]  11 22 33 44 55 66 77 88")
        );
        assert_eq!(
            candump_display("(1.000000) can0 12345678#").as_deref(),
            Some("(1.000000)  can0  12345678   [0]  ")
        );
        assert_eq!(
            candump_display("(1.000000) can0 7FF#R").as_deref(),
            Some("(1.000000)  can0  7FF   [0]  remote request")
        );
        assert_eq!(
            candump_display("(1.000000) can0 100##1aabb").as_deref(),
            Some("(1.000000)  can0  100  [02]  AA BB")
        );
    }
}
