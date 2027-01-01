//! The DEVKIT-MPC5744P simulator as a web page. Everything runs in the page:
//! the chip and board (e200-rs), the programs and the CAN bus. It opens no
//! connection; `make web` packs it into one HTML file that also works from disk.

#[path = "../../../src/chip.rs"]
#[allow(dead_code)]
mod chip;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod dbc;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod link;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod sim;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod vcan;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod xcp;

#[cfg(target_arch = "wasm32")]
mod app;
#[cfg(target_arch = "wasm32")]
mod fonts;

#[cfg(target_arch = "wasm32")]
fn main() {
    use wasm_bindgen::JsCast;
    let canvas = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("sil"))
        .and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok())
        .expect("canvas#sil");
    wasm_bindgen_futures::spawn_local(async move {
        eframe::WebRunner::new()
            .start(canvas, eframe::WebOptions::default(), Box::new(|cc| Ok(Box::new(app::Web::new(cc)))))
            .await
            .expect("start eframe");
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("build for the web: make web (see README)");
}
