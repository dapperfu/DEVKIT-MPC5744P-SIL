//! DEVKIT-MPC5744P board window. D7 follows Hello_World_FreeRTOS on the
//! e200 QEMU harness (docs/system/ppc/e200-sil.rst in the qemu tree).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const QEMU: &str = "/opt/e200-toolchain/bin/qemu-system-ppc";
const BOARD_JPEG: &[u8] = include_bytes!("../assets/devkit-mpc5744p.jpg");

/// Center of D7 on the photograph, as a fraction of the image width and height.
/// The RGB LED sits on the right half of the board, between the potentiometer
/// and the user switches.
const D7_X: f32 = 0.78;
const D7_Y: f32 = 0.50;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Channel {
    Red,
    Green,
    Blue,
}

struct Board {
    red: bool,
    green: bool,
    blue: bool,
    status: String,
}

struct Sim {
    child: Child,
    _dir: tempfile_dir::Dir,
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

fn main() -> eframe::Result {
    let board = Arc::new(Mutex::new(Board {
        red: false,
        green: false,
        blue: false,
        status: "starting QEMU".to_string(),
    }));
    let sim_board = Arc::clone(&board);
    thread::spawn(move || run_qemu(sim_board));

    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1100.0, 720.0]),
        ..Default::default()
    };
    eframe::run_native(
        "DEVKIT-MPC5744P",
        native,
        Box::new(|cc| Ok(Box::new(View::new(cc, board)))),
    )
}

struct View {
    board: Arc<Mutex<Board>>,
    texture: egui::TextureHandle,
}

impl View {
    fn new(cc: &eframe::CreationContext<'_>, board: Arc<Mutex<Board>>) -> Self {
        let image = image::load_from_memory(BOARD_JPEG).expect("board jpeg");
        let rgba = image.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let texture =
            cc.egui_ctx
                .load_texture("devkit-mpc5744p", color, egui::TextureOptions::LINEAR);
        Self { board, texture }
    }
}

impl eframe::App for View {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint();
        let board = self.board.lock().expect("board lock").clone_lights();
        egui::CentralPanel::default().show(ctx, |ui| {
            let available = ui.available_size();
            let image_size = self.texture.size_vec2();
            let scale = (available.x / image_size.x).min(available.y / image_size.y);
            let size = image_size * scale;
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            ui.painter().image(
                self.texture.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
            let center = rect.min + rect.size() * egui::vec2(D7_X, D7_Y);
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
            ui.label(board.status);
        });
    }
}

impl Board {
    fn clone_lights(&self) -> Board {
        Board {
            red: self.red,
            green: self.green,
            blue: self.blue,
            status: self.status.clone(),
        }
    }
}

fn paint_channel(ui: &egui::Ui, center: egui::Pos2, radius: f32, on: bool, color: egui::Color32) {
    let color = if on {
        color
    } else {
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40)
    };
    ui.painter().circle_filled(center, radius, color);
}

fn run_qemu(board: Arc<Mutex<Board>>) {
    let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf");
    if let Err(err) = run_qemu_inner(&board, &elf) {
        set_status(&board, err);
    }
}

fn run_qemu_inner(board: &Arc<Mutex<Board>>, elf: &Path) -> Result<(), String> {
    if !Path::new(QEMU).is_file() {
        return Err(format!("QEMU is not at {QEMU}"));
    }
    if !elf.is_file() {
        return Err(format!("ELF is not at {}", elf.display()));
    }
    let dir = std::env::temp_dir().join(format!("devkit-sil-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let sil_path = dir.join("sil.sock");
    let qmp_path = dir.join("qmp.sock");
    let mut child = Command::new(QEMU)
        .args([
            "-display",
            "none",
            "-M",
            "devkit-mpc5744p,sil=sil,sil-strict=on",
            "-chardev",
            &format!(
                "socket,id=sil,path={},server=on,wait=off",
                sil_path.display()
            ),
            "-qmp",
            &format!("unix:{},server=on,wait=off", qmp_path.display()),
            "-icount",
            "shift=4,sleep=off",
            "-kernel",
        ])
        .arg(elf)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start {QEMU}: {e}"))?;

    let stderr = child.stderr.take();
    let qemu_log = Arc::new(Mutex::new(String::new()));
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

    let mut held = Some(Sim {
        child,
        _dir: tempfile_dir::Dir(dir),
    });

    let qmp = connect_unix(&qmp_path).map_err(|err| qemu_failure(&mut held, &qemu_log, err))?;
    let hash = map_hash(qmp)?;
    let mut sil = connect_unix(&sil_path)?;
    send_line(
        &mut sil,
        &json!({
            "v": 2,
            "seq": 0,
            "type": "HELLO",
            "version": 2,
            "board": "DEVKIT-MPC5744P",
            "rev": "E1",
            "soc": "MPC5744P",
            "map_hash": hash,
            "mode": "lockstep",
            "quantum_ns": 1_000_000,
            "observe": "events"
        }),
    )?;

    let mut seq_out: i64 = 1;
    let mut origin: Option<(u64, Instant)> = None;
    let reader = BufReader::new(sil.try_clone().map_err(|e| e.to_string())?);
    for line in reader.lines() {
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
                }
            }
            Some("SYNC") => {
                let t = msg.get("t").and_then(Value::as_u64).unwrap_or(0);
                let start = *origin.get_or_insert((t, Instant::now()));
                let due = start.1 + Duration::from_nanos(t.saturating_sub(start.0));
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    thread::sleep(wait);
                }
                let sync_seq = msg.get("seq").and_then(Value::as_i64).unwrap_or(0);
                send_line(
                    &mut sil,
                    &json!({
                        "v": 2,
                        "seq": seq_out,
                        "type": "CONTINUE",
                        "ref": sync_seq
                    }),
                )?;
                seq_out += 1;
            }
            Some("ERROR") => {
                let code = msg.get("code").and_then(Value::as_str).unwrap_or("error");
                let message = msg.get("message").and_then(Value::as_str).unwrap_or("");
                set_status(board, format!("{code} {message}"));
            }
            Some("READY") => set_status(board, "harness ready"),
            _ => {}
        }
        if held
            .as_mut()
            .is_some_and(|sim| matches!(sim.child.try_wait(), Ok(Some(_))))
        {
            break;
        }
    }
    if let Some(sim) = held.as_mut() {
        let _ = sim.child.kill();
        let _ = sim.child.wait();
    }
    Ok(())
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

fn map_hash(mut qmp: UnixStream) -> Result<String, String> {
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

fn send_line(stream: &mut UnixStream, value: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    stream.write_all(&bytes).map_err(|e| e.to_string())
}

fn connect_unix(path: &Path) -> Result<UnixStream, String> {
    let start = Instant::now();
    let mut last = String::from("socket not ready");
    while start.elapsed() < Duration::from_secs(5) {
        match UnixStream::connect(path) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                last = err.to_string();
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    Err(format!("{}: {last}", path.display()))
}

fn qemu_failure(held: &mut Option<Sim>, log: &Mutex<String>, err: String) -> String {
    thread::sleep(Duration::from_millis(150));
    let line = log.lock().expect("qemu log").clone();
    let dead = held
        .as_mut()
        .and_then(|sim| sim.child.try_wait().ok().flatten())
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
    fn observe_on_and_off() {
        let on = serde_json::json!({"type":"OBSERVE","id":"led:D7-red","value":"on"});
        let off = serde_json::json!({"type":"OBSERVE","id":"led:D7-blue","value":"off"});
        assert_eq!(led_from_observe(&on), Some((Channel::Red, true)));
        assert_eq!(led_from_observe(&off), Some((Channel::Blue, false)));
        let net = serde_json::json!({"type":"OBSERVE","id":"net:PA0","value":"high"});
        assert_eq!(led_from_observe(&net), None);
    }
}
