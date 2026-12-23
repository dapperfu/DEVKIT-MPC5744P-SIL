//! The SIL board view for the browser.
//!
//! QEMU and the harness lockstep run on a host under `devkit-mpc5744p-sil --serve ADDR`.
//! This page connects to that bridge over WebSocket, draws D7, and drives SW1, SW2 and RV1.
//! The bridge address comes from `?bridge=ws://host:port`, default `ws://localhost:8765`.

#[cfg(target_arch = "wasm32")]
fn main() {
    use eframe::wasm_bindgen::JsCast;
    let canvas = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("sil"))
        .and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok())
        .expect("canvas#sil");
    wasm_bindgen_futures::spawn_local(async move {
        eframe::WebRunner::new()
            .start(
                canvas,
                eframe::WebOptions::default(),
                Box::new(|cc| Ok(Box::new(app::Web::new(cc, app::bridge_from_url())))),
            )
            .await
            .expect("start eframe");
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("build for the web: trunk build --release (see README)");
}

#[cfg(target_arch = "wasm32")]
mod app {
    use serde_json::{json, Value};

    const BOARD_JPEG: &[u8] = include_bytes!("../../../assets/devkit-mpc5744p.jpg");
    /// Same D7 position as the native window.
    const D7_X: f32 = 0.884;
    const D7_Y: f32 = 0.501;
    const CAN_KEEP: usize = 2000;

    pub fn bridge_from_url() -> String {
        let search = web_sys::window()
            .and_then(|w| w.location().search().ok())
            .unwrap_or_default();
        search
            .trim_start_matches('?')
            .split('&')
            .find_map(|kv| kv.strip_prefix("bridge="))
            .map(|v| v.replace("%3A", ":").replace("%2F", "/"))
            .unwrap_or_else(|| "ws://localhost:8765".into())
    }

    #[derive(Default)]
    struct State {
        red: bool,
        green: bool,
        blue: bool,
        t: u64,
        status: String,
        running: bool,
    }

    pub struct Web {
        url: String,
        url_edit: String,
        link: Option<(ewebsock::WsSender, ewebsock::WsReceiver)>,
        connected: bool,
        error: Option<String>,
        state: State,
        can: Vec<String>,
        switches: [bool; 2],
        pot: u32,
        sent_pot: Option<u32>,
        texture: egui::TextureHandle,
    }

    impl Web {
        pub fn new(cc: &eframe::CreationContext<'_>, url: String) -> Self {
            let rgba = image::load_from_memory(BOARD_JPEG).expect("board jpeg").to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            let texture = cc.egui_ctx.load_texture("board", color, egui::TextureOptions::LINEAR);
            let mut web = Self {
                url_edit: url.clone(),
                url,
                link: None,
                connected: false,
                error: None,
                state: State::default(),
                can: Vec::new(),
                switches: [false; 2],
                pot: 2048,
                sent_pot: None,
                texture,
            };
            web.connect(&cc.egui_ctx);
            web
        }

        fn connect(&mut self, ctx: &egui::Context) {
            let ctx = ctx.clone();
            self.connected = false;
            self.sent_pot = None;
            self.error = None;
            match ewebsock::connect_with_wakeup(&self.url, Default::default(), move || {
                ctx.request_repaint()
            }) {
                Ok(link) => self.link = Some(link),
                Err(e) => {
                    self.link = None;
                    self.error = Some(e);
                }
            }
        }

        fn send(&mut self, msg: Value) {
            if let (true, Some((tx, _))) = (self.connected, self.link.as_mut()) {
                tx.send(ewebsock::WsMessage::Text(msg.to_string()));
            }
        }

        fn poll(&mut self) {
            let Some((_, rx)) = self.link.as_ref() else { return };
            let mut events = Vec::new();
            while let Some(ev) = rx.try_recv() {
                events.push(ev);
            }
            for ev in events {
                match ev {
                    ewebsock::WsEvent::Opened => {
                        self.connected = true;
                        // Bring the bridge in line with the page's inputs.
                        for i in 0..2 {
                            let v = u32::from(self.switches[i]);
                            self.send(json!({"drive": format!("part:SW{}", i + 1), "value": v}));
                        }
                    }
                    ewebsock::WsEvent::Message(ewebsock::WsMessage::Text(t)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            self.apply(&v);
                        }
                    }
                    ewebsock::WsEvent::Message(_) => {}
                    ewebsock::WsEvent::Error(e) => {
                        self.error = Some(e);
                        self.connected = false;
                    }
                    ewebsock::WsEvent::Closed => {
                        self.connected = false;
                        self.error.get_or_insert_with(|| "bridge closed the connection".into());
                    }
                }
            }
        }

        fn apply(&mut self, v: &Value) {
            let b = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
            self.state = State {
                red: b("red"),
                green: b("green"),
                blue: b("blue"),
                running: b("running"),
                t: v.get("t").and_then(Value::as_u64).unwrap_or(0),
                status: v.get("status").and_then(Value::as_str).unwrap_or("").into(),
            };
            if let Some(lines) = v.get("can").and_then(Value::as_array) {
                self.can.extend(lines.iter().filter_map(Value::as_str).map(String::from));
                let extra = self.can.len().saturating_sub(CAN_KEEP);
                self.can.drain(..extra);
            }
        }
    }

    impl eframe::App for Web {
        fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            self.poll();
            egui::TopBottomPanel::top("bridge").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Bridge");
                    ui.add(egui::TextEdit::singleline(&mut self.url_edit).desired_width(240.0));
                    if ui.button(if self.connected { "Reconnect" } else { "Connect" }).clicked() {
                        self.url = self.url_edit.clone();
                        self.connect(ctx);
                    }
                    ui.separator();
                    let running = self.state.running;
                    if ui.add_enabled(self.connected && !running, egui::Button::new("▶ Run")).clicked() {
                        self.send(json!({"cmd": "run"}));
                    }
                    if ui.add_enabled(self.connected && running, egui::Button::new("⏹ Stop")).clicked() {
                        self.send(json!({"cmd": "stop"}));
                    }
                    if ui.add_enabled(self.connected && !running, egui::Button::new("⏭ Step")).clicked() {
                        self.send(json!({"cmd": "step"}));
                    }
                    ui.separator();
                    ui.monospace(format!("t = {:.3} s", self.state.t as f64 * 1e-9));
                });
            });
            egui::TopBottomPanel::top("inputs").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("RV1");
                    ui.add(egui::Slider::new(&mut self.pot, 0..=4095).text("travel"));
                    ui.separator();
                    for i in 0..2 {
                        let mut on = self.switches[i];
                        ui.toggle_value(&mut on, format!("SW{}", i + 1))
                            .on_hover_text("Click to press and hold; click again to release");
                        if on != self.switches[i] {
                            self.switches[i] = on;
                            self.send(json!({"drive": format!("part:SW{}", i + 1), "value": u32::from(on)}));
                        }
                    }
                });
            });
            if self.connected && self.sent_pot != Some(self.pot) {
                self.send(json!({"drive": "part:RV1", "value": self.pot}));
                self.sent_pot = Some(self.pot);
            }
            egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
                let text = match (&self.error, self.connected) {
                    (_, true) => self.state.status.clone(),
                    (Some(e), false) => format!(
                        "not connected to {}: {e} — start the bridge with `devkit-mpc5744p-sil --serve 127.0.0.1:8765`",
                        self.url
                    ),
                    (None, false) => format!("connecting to {}…", self.url),
                };
                ui.label(text);
            });
            egui::TopBottomPanel::bottom("can")
                .resizable(true)
                .default_height(160.0)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("CAN");
                        if ui.button("Clear").clicked() {
                            self.can.clear();
                        }
                    });
                    let row = ui.text_style_height(&egui::TextStyle::Monospace);
                    egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show_rows(
                        ui,
                        row,
                        self.can.len(),
                        |ui, range| {
                            for line in &self.can[range] {
                                ui.monospace(line);
                            }
                        },
                    );
                });
            egui::CentralPanel::default().show(ctx, |ui| {
                let avail = ui.available_size();
                let img = self.texture.size_vec2();
                let size = img * (avail.x / img.x).min(avail.y / img.y);
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                ui.painter().image(self.texture.id(), rect, uv, egui::Color32::WHITE);
                let center = rect.min + rect.size() * egui::vec2(D7_X, D7_Y);
                let r = (rect.width().min(rect.height()) * 0.012).max(6.0);
                let s = &self.state;
                for (dx, on, (cr, cg, cb)) in [
                    (-0.7, s.red, (220, 30, 30)),
                    (0.0, s.green, (30, 200, 50)),
                    (0.7, s.blue, (40, 80, 230)),
                ] {
                    let a = if on { 255 } else { 40 };
                    let c = egui::Color32::from_rgba_unmultiplied(cr, cg, cb, a);
                    ui.painter().circle_filled(center + egui::vec2(r * dx, 0.0), r, c);
                }
            });
        }
    }
}
