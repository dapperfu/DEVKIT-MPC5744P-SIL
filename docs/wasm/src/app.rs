//! The page: the board with its inputs and `vcan0`, and the XCP client.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use wasm_bindgen::prelude::Closure;
use wasm_bindgen::JsCast;
use web_time::Instant;
use xcp_client::session::Command;
use xcp_client::ui::XcpApp;

use crate::chip::{self, D7_X, D7_Y, J1_LEDS};
use crate::dbc::Dbc;
use crate::fonts::{self, Font};
use crate::link::{self, CanView, Link, View};
use crate::sim::{Machine, Program, PROGRAMS};
use crate::xcp;

const BOARD_JPEG: &[u8] = include_bytes!("../../../assets/devkit-mpc5744p.jpg");
/// What each program does, for About Demo.
const ABOUT: &str = include_str!("../about.md");
/// Host time for the simulation in each frame of the page.
const BUDGET: Duration = Duration::from_millis(13);
/// Centers of SW1 and SW2 on the photograph, and the size of a button, as
/// fractions of the image width and height.
const BUTTONS: [(f32, f32); 2] = [(676.0 / 746.0, 173.0 / 405.0), (676.0 / 746.0, 208.5 / 405.0)];
const BUTTON_SIZE: (f32, f32) = (32.0 / 746.0, 28.0 / 405.0);
/// Virtual time (ps) that a click on a button lasts at least. The simulation
/// can be slower than real time, and the program must still see the click.
const MIN_PRESS: u64 = 50_000_000_000;

/// Files that the user has picked, once they are read.
type Picked = Rc<RefCell<Vec<(String, Vec<u8>)>>>;

pub struct Web {
    /// Shared with the XCP client's connection. It is locked while the client
    /// talks to the board, so never hold it across [`XcpApp::step`].
    machine: Arc<Mutex<Machine>>,
    client: XcpApp,
    view: View,
    can_view: CanView,
    /// What was wrong with a file, or what came of it.
    notice: Option<String>,
    speed: f64,
    max: bool,
    last: Instant,
    /// Host and virtual time (ps) at the start of the speed measurement.
    meter: (Instant, u64),
    actual: f64,
    picked: Picked,
    frame: String,
    period: u32,
    /// What was wrong with the frame to send.
    refused: Option<String>,
    texture: egui::TextureHandle,
    /// D7 with every combination of its colours, by `chip::d7_index`.
    d7: [egui::TextureHandle; 8],
    /// Quarter turns clockwise of the board view, 0..4.
    rotation: u8,
    /// Virtual time (ps) since when the mouse holds SW1 and SW2 on the photograph.
    pressed: [Option<u64>; 2],
    /// About Demo is open.
    about: bool,
    markdown: CommonMarkCache,
    /// None until the user picks one: then the page has the look of egui.
    font: Option<Font>,
    /// The anchor of the page's address that was last followed or set.
    hash: String,
    /// The view, the tab of vcan0 and the program in the page's address.
    linked: (View, CanView, String),
}

impl Web {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let rgba = image::load_from_memory(BOARD_JPEG).expect("board jpeg").to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let d7 = chip::d7_states().map(|on| {
            let color = egui::ColorImage::from_rgba_unmultiplied([chip::D7_PIXELS; 2], &chip::d7_image(on));
            cc.egui_ctx.load_texture("d7", color, egui::TextureOptions::LINEAR)
        });
        let machine = Arc::new(Mutex::new(Machine::new()));
        let (module, _) = xcp::module_of(PROGRAMS[0].name, PROGRAMS[0].elf);
        let session = xcp::session(&machine, PROGRAMS[0].name, module);
        let mut web = Self {
            machine,
            client: XcpApp::new(vec![session], false),
            view: View::Board,
            can_view: CanView::Frames,
            notice: None,
            speed: 1.0,
            max: false,
            last: Instant::now(),
            meter: (Instant::now(), 0),
            actual: 0.0,
            picked: Picked::default(),
            frame: "7E0#FF00".into(),
            period: 100,
            refused: None,
            texture: cc.egui_ctx.load_texture("board", color, egui::TextureOptions::LINEAR),
            d7,
            rotation: chip::START_ROTATION,
            pressed: [None; 2],
            about: false,
            markdown: CommonMarkCache::default(),
            font: None,
            hash: String::new(),
            linked: (View::Board, CanView::Frames, String::new()),
        };
        fonts::install(&cc.egui_ctx, None);
        let (search, hash) = location();
        web.follow(Link::parse(&search, &hash));
        web.hash = hash;
        web.linked = web.shown();
        web
    }

    /// Opens what a link asks for.
    fn follow(&mut self, link: Link) {
        self.notice = None;
        if let Some(v) = link.view {
            self.view = v;
        }
        if let Some(c) = link.can {
            self.can_view = c;
        }
        if let Some(p) = link.program {
            self.load_program(p);
        }
        if link.unknown.is_some() {
            self.notice = link.unknown;
        }
    }

    fn shown(&self) -> (View, CanView, String) {
        (self.view, self.can_view, self.machine.lock().unwrap().name.clone())
    }

    /// Follows a new anchor in the address.
    fn read_address(&mut self) {
        let (_, hash) = location();
        if hash != self.hash {
            self.follow(Link::parse("", &hash));
            self.hash = hash;
        }
    }

    /// Keeps the address a link to what the page shows.
    fn write_address(&mut self) {
        let shown = self.shown();
        if shown != self.linked {
            let (search, hash) = link::address(shown.0, shown.1, &shown.2);
            set_location(&search, &hash);
            // As the browser has it: it may refuse the change.
            self.hash = location().1;
            self.linked = shown;
        }
    }

    fn simulate(&mut self) {
        let now = Instant::now();
        // A page in the background gets no frames. That time does not count.
        let wall = (now - self.last).as_secs_f64().min(0.1);
        self.last = now;
        let speed = (!self.max).then_some(self.speed);
        self.machine.lock().unwrap().tick(wall, speed, || now.elapsed() >= BUDGET);
        self.client.step();
        let m = self.machine.lock().unwrap();
        let (since, from) = self.meter;
        let (wall, t) = (since.elapsed().as_secs_f64(), m.now().0);
        if t < from || !m.running {
            self.meter = (now, t);
            self.actual = 0.0;
        } else if wall >= 0.5 {
            self.actual = (t - from) as f64 / 1e12 / wall;
            self.meter = (now, t);
        }
    }

    /// Runs an ELF file. Its variables describe it to the XCP client.
    fn load_elf(&mut self, name: &str, elf: Vec<u8>) {
        let (module, warnings) = xcp::module_of(name, &elf);
        let mut m = self.machine.lock().unwrap();
        m.load(name, elf);
        m.vcan.dbc = None;
        drop(m);
        let s = &mut self.client.sessions[0];
        xcp::describe(s, name, module);
        let mut g = s.shared.lock().unwrap();
        for w in warnings {
            g.log(w);
        }
    }

    fn load_program(&mut self, p: &Program) {
        self.load_elf(p.name, p.elf.to_vec());
        if let Some((name, dbc)) = p.dbc {
            self.load_dbc(name, dbc);
        }
    }

    fn load_dbc(&mut self, name: &str, dbc: &[u8]) {
        match Dbc::parse(name, dbc) {
            Ok(d) => self.machine.lock().unwrap().vcan.dbc = Some(d),
            Err(e) => self.notice = Some(format!("{name}: {e}")),
        }
    }

    fn load_a2l(&mut self, name: &str, a2l: &[u8]) {
        match xcp_a2l::Module::parse(&String::from_utf8_lossy(a2l)) {
            Ok(m) if m.measurements.is_empty() && m.characteristics.is_empty() => {
                self.notice = Some(format!("{name}: there is no measurement or characteristic in this file"));
            }
            Ok(m) => xcp::describe(&mut self.client.sessions[0], name, m),
            Err(e) => self.notice = Some(format!("{name}: {e}")),
        }
    }

    fn take_files(&mut self, ctx: &egui::Context) {
        let mut files = std::mem::take(&mut *self.picked.borrow_mut());
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() {
            let (ctx, picked) = (ctx.clone(), Rc::clone(&self.picked));
            wasm_bindgen_futures::spawn_local(async move {
                let mut read = Vec::new();
                for f in dropped {
                    let name = f.path().file_name().unwrap_or_default().to_string_lossy().into_owned();
                    if let Ok(bytes) = f.bytes_async().await {
                        read.push((name, bytes));
                    }
                }
                picked.borrow_mut().extend(read);
                ctx.request_repaint();
            });
        }
        if files.is_empty() {
            return;
        }
        self.notice = None;
        let kind = |name: &str| name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        // The program first: the others describe it.
        files.sort_by_key(|(name, _)| matches!(kind(name).as_str(), "dbc" | "a2l"));
        for (name, bytes) in files {
            match kind(&name).as_str() {
                "dbc" => self.load_dbc(&name, &bytes),
                "a2l" => self.load_a2l(&name, &bytes),
                _ => self.load_elf(&name, bytes),
            }
        }
    }

    fn tool_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("tools").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (view, name, about) in View::ALL {
                    ui.selectable_value(&mut self.view, view, egui::RichText::new(name).strong()).on_hover_text(about);
                }
                ui.separator();
                let name = self.machine.lock().unwrap().name.clone();
                let mut chosen = None;
                egui::ComboBox::from_id_salt("program").width(170.0).selected_text(&name).show_ui(ui, |ui| {
                    for p in &PROGRAMS {
                        if ui.selectable_label(name == p.name, p.name).on_hover_text(p.about).clicked() {
                            chosen = Some(p);
                        }
                    }
                });
                if let Some(p) = chosen {
                    self.notice = None;
                    self.load_program(p);
                }
                let load = ui.button("Load file…").on_hover_text(
                    "A program (.elf), and what describes it: .dbc for its CAN frames, .a2l for XCP. Or drop the files on the page. They stay in this browser.",
                );
                if load.clicked() {
                    pick(ui.ctx().clone(), Rc::clone(&self.picked));
                }
                let about = ui.add(egui::Button::new("About Demo").selected(self.about));
                if about.on_hover_text("What each program does, and what to try").clicked() {
                    self.about = !self.about;
                }
                ui.separator();
                let mut m = self.machine.lock().unwrap();
                let (ready, running) = (m.loaded(), m.running);
                if ui.add_enabled(ready && !running, egui::Button::new("▶ Run")).clicked() {
                    m.running = true;
                    m.status = "running".into();
                }
                if ui.add_enabled(running, egui::Button::new("⏹ Stop")).clicked() {
                    m.running = false;
                    m.status = "stopped".into();
                }
                let step = ui.add_enabled(ready && !running, egui::Button::new("⏭ Step"));
                if step.on_hover_text("Run 1 ms").clicked() {
                    m.step();
                }
                if ui.add_enabled(ready, egui::Button::new("⟲ Reset")).on_hover_text("Power-on reset. Calibrations go back to those in the program").clicked() {
                    m.reset();
                    let _ = self.client.sessions[0].tx.send(Command::Lost);
                }
                ui.separator();
                ui.label("Speed");
                let speed = egui::DragValue::new(&mut self.speed).range(0.01..=1000.0).speed(0.05).max_decimals(2).suffix("×");
                ui.add_enabled(!self.max, speed).on_hover_text("Multiple of real time");
                ui.checkbox(&mut self.max, "max").on_hover_text("As fast as this browser allows");
                ui.monospace(format!("{:>6.2}× actual", self.actual)).on_hover_text("Virtual time over wall time, last 0.5 s");
                ui.separator();
                let t = format!("t = {:>9.3} s", m.now().0 as f64 / 1e12);
                ui.add(egui::Label::new(egui::RichText::new(t).monospace()).extend());
                drop(m);
                ui.separator();
                self.font_list(ui);
                theme_button(ui);
            });
        });
    }

    fn font_list(&mut self, ui: &mut egui::Ui) {
        let before = self.font;
        let shown = before.map_or("Font".into(), Font::name);
        let list = egui::ComboBox::from_id_salt("font").width(110.0).height(400.0).selected_text(shown).show_ui(ui, |ui| {
            for font in Font::all() {
                ui.selectable_value(&mut self.font, Some(font), font.sample());
            }
        });
        list.response.on_hover_text("Font and size");
        if let Some(f) = self.font.filter(|_| self.font != before) {
            f.apply(ui.ctx());
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        let room = ctx.content_rect().size();
        egui::Window::new("About Demo")
            .open(&mut self.about)
            .collapsible(false)
            .default_size([760.0_f32.min(room.x - 40.0), 960.0_f32.min(room.y - 80.0)])
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    CommonMarkViewer::new().show(ui, &mut self.markdown, ABOUT);
                });
            });
    }

    fn inputs(&mut self, ui: &mut egui::Ui) {
        let mut m = self.machine.lock().unwrap();
        egui::Panel::top("inputs").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("RV1");
                let mut pot = m.pot;
                if ui.add(egui::Slider::new(&mut pot, 0..=4095).text("travel")).changed() {
                    m.set_pot(pot);
                }
                ui.separator();
                for i in 0..2 {
                    let mut on = m.switches[i];
                    ui.toggle_value(&mut on, format!("SW{}", i + 1))
                        .on_hover_text("Click to press and hold; click again to release");
                    if on != m.switches[i] {
                        m.set_switch(i, on);
                    }
                }
                ui.separator();
                if ui.button("⟳ Rotate").on_hover_text("Rotate the board 90° clockwise").clicked() {
                    self.rotation = (self.rotation + 1) % 4;
                }
            });
        });
    }

    fn can_panel(&mut self, ui: &mut egui::Ui) {
        let machine = Arc::clone(&self.machine);
        let mut m = machine.lock().unwrap();
        egui::Panel::bottom("can").resizable(true).default_size(240.0).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("vcan0").on_hover_text("A CAN bus inside this page. It is not connected to anything outside.");
                ui.selectable_value(&mut self.can_view, CanView::Frames, "Frames");
                ui.selectable_value(&mut self.can_view, CanView::Signals, "Signals").on_hover_text("The latest values, by the DBC file");
                ui.separator();
                match &m.vcan.dbc {
                    Some(d) => ui.label(&d.name).on_hover_text(format!("{} messages", d.len())),
                    None => ui.weak("no DBC").on_hover_text("Load file… takes a .dbc for this program"),
                };
                ui.separator();
                ui.label(format!("{} from the board, {} from the page", m.vcan.from_board, m.vcan.from_page));
                if ui.button("Clear").clicked() {
                    m.vcan.log.clear();
                    m.vcan.latest.clear();
                }
            });
            ui.horizontal_wrapped(|ui| {
                let edit = egui::TextEdit::singleline(&mut self.frame).font(egui::TextStyle::Monospace).desired_width(210.0);
                let edit = ui.add(edit).on_hover_text("As for cansend: 123#11223344, 8 digits for an extended ID, 123#R4 for a remote frame");
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Send").clicked() || enter {
                    self.refused = m.send(&self.frame).err();
                }
                if ui.button("Repeat").on_hover_text("Send it again and again").clicked() {
                    let now = m.now();
                    self.refused = m.vcan.repeat(&self.frame, self.period, now).err();
                }
                ui.add(egui::DragValue::new(&mut self.period).range(1..=60_000).prefix("every ").suffix(" ms"));
                if let Some(e) = &self.refused {
                    ui.colored_label(ui.visuals().warn_fg_color, e);
                }
            });
            let mut end = None;
            if !m.vcan.repeats.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for (i, r) in m.vcan.repeats.iter().enumerate() {
                        if ui.button(format!("✖ {} / {} ms", r.text, r.period_ms)).on_hover_text("Stop sending it").clicked() {
                            end = Some(i);
                        }
                    }
                });
            }
            if let Some(i) = end {
                m.vcan.repeats.remove(i);
            }
            ui.separator();
            match self.can_view {
                CanView::Frames => frames(ui, &m),
                CanView::Signals => signals(ui, &m),
            }
        });
    }

    /// Lets go of the buttons on the photograph once the mouse button is up.
    fn release_buttons(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.pointer.primary_down()) {
            return;
        }
        let mut m = self.machine.lock().unwrap();
        for (i, pressed) in self.pressed.iter_mut().enumerate() {
            // A reset sets the time back.
            if pressed.is_some_and(|since| !m.running || m.now().0.abs_diff(since) >= MIN_PRESS) {
                *pressed = None;
                m.set_switch(i, false);
            }
        }
    }

    fn board(&mut self, ui: &mut egui::Ui) {
        let mut m = self.machine.lock().unwrap();
        let avail = ui.available_size();
        let sideways = self.rotation % 2 == 1;
        let mut img = self.texture.resolution_vec2();
        if sideways {
            img = egui::vec2(img.y, img.x);
        }
        let size = img * (avail.x / img.x).min(avail.y / img.y);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        // Image fraction (x, y) to a point on screen, turned with the board.
        let at = |mut x: f32, mut y: f32| {
            for _ in 0..self.rotation {
                (x, y) = (1.0 - y, x);
            }
            rect.min + rect.size() * egui::vec2(x, y)
        };
        let mut mesh = egui::Mesh::with_texture(self.texture.id());
        for (x, y) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            mesh.vertices.push(egui::epaint::Vertex { pos: at(x, y), uv: egui::pos2(x, y), color: egui::Color32::WHITE });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(egui::Shape::mesh(mesh));
        for (i, (x, y)) in BUTTONS.into_iter().enumerate() {
            let (w, h) = BUTTON_SIZE;
            let area = egui::Rect::from_two_pos(at(x - w / 2.0, y - h / 2.0), at(x + w / 2.0, y + h / 2.0));
            let button = ui
                .interact(area, ui.scope_id().with(("button", i)), egui::Sense::click_and_drag())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let down = button.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_pressed());
            // A switch that the toggle holds stays on.
            if (down || button.clicked()) && !m.switches[i] {
                m.set_switch(i, true);
                self.pressed[i] = Some(m.now().0);
            }
            let line = if m.switches[i] {
                ui.painter().rect_filled(area, 3.0, egui::Color32::from_rgba_unmultiplied(90, 190, 255, 110));
                egui::Stroke::new(2.0, egui::Color32::from_rgb(90, 190, 255))
            } else if button.hovered() {
                egui::Stroke::new(1.5, egui::Color32::WHITE)
            } else {
                continue;
            };
            ui.painter().rect_stroke(area, 3.0, line, egui::StrokeKind::Inside);
        }
        let lamp = |center: egui::Pos2, r: f32, on: bool, [cr, cg, cb]: [u8; 3]| {
            let c = egui::Color32::from_rgba_unmultiplied(cr, cg, cb, if on { 255 } else { 40 });
            ui.painter().circle_filled(center, r, c);
        };
        let l = &m.lights;
        let mut mesh = egui::Mesh::with_texture(self.d7[chip::d7_index(l.d7)].id());
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            let (x, y) = (D7_X + (2.0 * u - 1.0) * chip::D7_HALF.0, D7_Y + (2.0 * v - 1.0) * chip::D7_HALF.1);
            mesh.vertices.push(egui::epaint::Vertex { pos: at(x, y), uv: egui::pos2(u, v), color: egui::Color32::WHITE });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(egui::Shape::mesh(mesh));
        // The LEDs on J1 show only with a program that uses them.
        if l.j1_return_low {
            let board_width = if sideways { rect.height() } else { rect.width() };
            for ((_, _, x, y, color), high) in J1_LEDS.into_iter().zip(l.j1) {
                lamp(at(x, y), board_width * 7.0 / 746.0, high, color);
            }
        }
    }
}

/// Every frame, with what it says if there is a DBC file.
fn frames(ui: &mut egui::Ui, m: &Machine) {
    let row = ui.text_style_height(&egui::TextStyle::Monospace);
    let log = &m.vcan.log;
    egui::ScrollArea::both().id_salt("frames").stick_to_bottom(true).auto_shrink(false).show_rows(ui, row, log.len(), |ui, range| {
        for (line, f) in &log[range] {
            let text = match m.vcan.meaning(f) {
                Some(t) => format!("{line:<60}  {t}"),
                None => line.clone(),
            };
            ui.add(egui::Label::new(egui::RichText::new(text).monospace()).extend());
        }
    });
}

/// The signals in the latest frame of each message.
fn signals(ui: &mut egui::Ui, m: &Machine) {
    let Some(dbc) = &m.vcan.dbc else {
        ui.label("Load the .dbc file of this program to see its signals here.");
        return;
    };
    egui::ScrollArea::both().id_salt("signals").auto_shrink(false).show(ui, |ui| {
        egui::Grid::new("signals").num_columns(5).striped(true).spacing([24.0, 2.0]).show(ui, |ui| {
            for h in ["ID", "Message", "Signal", "Value", "Unit"] {
                ui.strong(h);
            }
            ui.end_row();
            for ((id, extended), f) in &m.vcan.latest {
                let Some(message) = dbc.message_of(*id, *extended) else { continue };
                for (s, value) in message.decode(&f.data) {
                    ui.monospace(if *extended { format!("{id:08X}") } else { format!("{id:03X}") });
                    let name = ui.label(&message.name);
                    if !message.comment.is_empty() {
                        name.on_hover_text(&message.comment);
                    }
                    let name = ui.label(&s.name);
                    if !s.comment.is_empty() {
                        name.on_hover_text(&s.comment);
                    }
                    ui.monospace(value);
                    ui.label(&s.unit);
                    ui.end_row();
                }
            }
        });
    });
}

/// Light or Dark, whichever is not on, at the right end of the toolbar.
fn theme_button(ui: &mut egui::Ui) {
    let (text, theme) = if ui.visuals().dark_mode {
        ("☀ Light", egui::ThemePreference::Light)
    } else {
        ("🌙 Dark", egui::ThemePreference::Dark)
    };
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text_width = ui.painter().layout_no_wrap(text.into(), font, egui::Color32::WHITE).size().x;
    let width = text_width + 2.0 * ui.spacing().button_padding.x;
    // Without room in this row, the button goes to the start of the next.
    let free = ui.available_size_before_wrap().x - width;
    if free > 0.0 {
        ui.add_space(free);
    }
    if ui.button(text).on_hover_text("Change the colours of the page").clicked() {
        ui.ctx().set_theme(theme);
    }
}

/// The query and the anchor of the page's address.
fn location() -> (String, String) {
    let Some(l) = web_sys::window().map(|w| w.location()) else { return Default::default() };
    (l.search().unwrap_or_default(), l.hash().unwrap_or_default())
}

/// Changes them without loading the page again or adding to its history.
fn set_location(search: &str, hash: &str) {
    let Some(w) = web_sys::window() else { return };
    let (Ok(path), Ok(history)) = (w.location().pathname(), w.history()) else { return };
    // A browser may refuse this for a page from disk. Then the address stays as it is.
    let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&format!("{path}{search}{hash}")));
}

/// Asks for files. They arrive in `picked` once the user has chosen some.
fn pick(ctx: egui::Context, picked: Picked) {
    let input = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.create_element("input").ok())
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok());
    let Some(input) = input else { return };
    input.set_type("file");
    input.set_accept(".elf,.dbc,.a2l");
    input.set_multiple(true);
    let source = input.clone();
    let chosen = Closure::once_into_js(move || {
        let Some(files) = source.files() else { return };
        wasm_bindgen_futures::spawn_local(async move {
            // All together, so that a program does not displace its own DBC file.
            let mut read = Vec::new();
            for file in (0..files.length()).filter_map(|i| files.get(i)) {
                if let Ok(data) = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
                    read.push((file.name(), js_sys::Uint8Array::new(&data).to_vec()));
                }
            }
            picked.borrow_mut().extend(read);
            ctx.request_repaint();
        });
    });
    input.set_onchange(Some(chosen.unchecked_ref()));
    input.click();
}

impl eframe::App for Web {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.read_address();
        self.take_files(ui.ctx());
        self.release_buttons(ui.ctx());
        self.simulate();
        self.tool_bar(ui);
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(&self.machine.lock().unwrap().status);
                if let Some(n) = &self.notice {
                    ui.separator();
                    ui.colored_label(ui.visuals().warn_fg_color, n);
                }
            });
        });
        if self.view == View::Both {
            let half = ui.available_width() / 2.0;
            egui::Panel::right("xcp").resizable(true).default_size(half).show(ui, |ui| self.client.show(ui));
        }
        if self.view != View::Xcp {
            self.inputs(ui);
            self.can_panel(ui);
        }
        egui::CentralPanel::default().show(ui, |ui| match self.view {
            View::Xcp => self.client.show(ui),
            _ => self.board(ui),
        });
        self.about_window(ui.ctx());
        self.write_address();
        if self.machine.lock().unwrap().running {
            ui.ctx().request_repaint();
        }
    }
}
