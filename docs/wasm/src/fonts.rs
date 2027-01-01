//! The fonts and sizes that the page offers. The licences of OpenDyslexic and
//! Liberation Mono are in `docs/wasm/fonts`; Hack comes with egui.

use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily, FontId, TextStyle};

/// The name of each font, and the one for columns of numbers, which need digits of one width.
const FONTS: [(&str, &str); 3] =
    [("OpenDyslexic", "OpenDyslexicMono"), ("Hack", "Hack"), ("Liberation Mono", "Liberation Mono")];
/// In typographic points.
const SIZES: [u8; 3] = [8, 10, 12];

/// A font and its size.
#[derive(Clone, Copy, PartialEq)]
pub struct Font {
    index: usize,
    pt: u8,
}

impl Font {
    pub fn all() -> impl Iterator<Item = Font> {
        (0..FONTS.len()).flat_map(|index| SIZES.map(|pt| Font { index, pt }))
    }

    /// What the list shows: the font and its size, drawn in both.
    pub fn sample(self) -> egui::RichText {
        let family = FontFamily::Name(FONTS[self.index].0.into());
        egui::RichText::new(self.name()).font(FontId::new(self.size(), family))
    }

    pub fn name(self) -> String {
        format!("{} {} pt", FONTS[self.index].0, self.pt)
    }

    /// In the units of egui, which are CSS pixels: 96 to the inch, not 72.
    fn size(self) -> f32 {
        f32::from(self.pt) * 96.0 / 72.0
    }

    /// Uses this font and size for all text.
    pub fn apply(self, ctx: &egui::Context) {
        install(ctx, Some(self));
        let size = self.size();
        ctx.all_styles_mut(|style| {
            for (kind, font) in &mut style.text_styles {
                font.size = match kind {
                    TextStyle::Small => size * 0.8,
                    TextStyle::Heading => size * 1.4,
                    _ => size,
                };
            }
        });
    }
}

/// Makes the fonts known, and `chosen` the one for all text. Without it that is
/// egui's own.
pub fn install(ctx: &egui::Context, chosen: Option<Font>) {
    let mut fonts = FontDefinitions::default();
    for (name, data) in [
        ("OpenDyslexic", &include_bytes!("../fonts/OpenDyslexic-Regular.otf")[..]),
        ("OpenDyslexicMono", &include_bytes!("../fonts/OpenDyslexicMono-Regular.otf")[..]),
        ("Liberation Mono", &include_bytes!("../fonts/LiberationMono-Regular.ttf")[..]),
    ] {
        fonts.font_data.insert(name.into(), Arc::new(FontData::from_static(data)));
    }
    // The fonts of egui stay behind each, for the symbols it lacks.
    let behind = fonts.families[&FontFamily::Proportional].clone();
    for (name, _) in FONTS {
        let family = std::iter::once(name.to_owned()).chain(behind.iter().cloned()).collect();
        fonts.families.insert(FontFamily::Name(name.into()), family);
    }
    if let Some(f) = chosen {
        let (text, numbers) = FONTS[f.index];
        for (family, name) in [(FontFamily::Proportional, text), (FontFamily::Monospace, numbers)] {
            fonts.families.entry(family).or_default().insert(0, name.into());
        }
    }
    ctx.set_fonts(fonts);
}
