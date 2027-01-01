//! Signal plot. A channel table picks, for each channel, any of four Y axes:
//! Left1, Left2, Right1, Right2. Each axis scales itself to the channels on
//! it, so two signals of very different range can be watched together. An
//! axis with no channel is not drawn.

use std::collections::VecDeque;

use egui::{Align2, Color32, FontId, Pos2, Rect, Stroke};

use crate::record::{CalEvent, Sample, SIGNALS, UNITS};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Axis {
    L1,
    L2,
    R1,
    R2,
}

pub const AXES: [Axis; 4] = [Axis::L1, Axis::L2, Axis::R1, Axis::R2];

impl Axis {
    pub fn parse(s: &str) -> Option<Axis> {
        Some(match s.to_ascii_uppercase().as_str() {
            "L1" | "LEFT1" => Axis::L1,
            "L2" | "LEFT2" => Axis::L2,
            "R1" | "RIGHT1" => Axis::R1,
            "R2" | "RIGHT2" => Axis::R2,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Axis::L1 => "L1",
            Axis::L2 => "L2",
            Axis::R1 => "R1",
            Axis::R2 => "R2",
        }
    }
}

/// Where a channel's data comes from.
#[derive(Clone, PartialEq, Debug)]
pub enum Source {
    /// Index into SIGNALS.
    Board(usize),
    /// A calibration, by name.
    Cal(String),
}

pub struct Chan {
    pub name: String,
    pub unit: String,
    pub source: Source,
    pub on: [bool; 4],
    pub color: Color32,
}

const PALETTE: [Color32; 10] = [
    Color32::from_rgb(230, 70, 60),
    Color32::from_rgb(60, 180, 80),
    Color32::from_rgb(70, 120, 230),
    Color32::from_rgb(240, 170, 30),
    Color32::from_rgb(170, 90, 220),
    Color32::from_rgb(30, 190, 190),
    Color32::from_rgb(230, 100, 170),
    Color32::from_rgb(140, 160, 40),
    Color32::from_rgb(150, 110, 70),
    Color32::from_rgb(120, 120, 120),
];

pub struct Plot {
    pub chans: Vec<Chan>,
    /// Seconds across the plot.
    pub window: f64,
}

impl Plot {
    pub fn new(window: f64) -> Plot {
        let mut p = Plot { chans: Vec::new(), window };
        for (i, name) in SIGNALS.iter().enumerate() {
            p.add(name, UNITS[i], Source::Board(i));
        }
        p
    }

    fn add(&mut self, name: &str, unit: &str, source: Source) {
        let color = PALETTE[self.chans.len() % PALETTE.len()];
        self.chans.push(Chan {
            name: name.into(),
            unit: unit.into(),
            source,
            on: [false; 4],
            color,
        });
    }

    /// Puts channel `name` on `axis`; a calibration not seen yet is added.
    pub fn set(&mut self, name: &str, axis: Axis) {
        if !self.chans.iter().any(|c| c.name == name) {
            self.add(name, "", Source::Cal(name.into()));
        }
        let k = AXES.iter().position(|a| *a == axis).expect("axis");
        if let Some(c) = self.chans.iter_mut().find(|c| c.name == name) {
            c.on[k] = true;
        }
    }

    /// Adds a channel for each calibration in the log.
    pub fn learn(&mut self, cal: &[CalEvent]) {
        for e in cal {
            match self.chans.iter_mut().find(|c| c.name == e.name) {
                Some(c) => {
                    if c.unit.is_empty() {
                        c.unit = e.unit.clone();
                    }
                }
                None => self.add(&e.name, &e.unit, Source::Cal(e.name.clone())),
            }
        }
    }

    fn latest(&self, c: &Chan, hist: &VecDeque<Sample>, cal: &[CalEvent]) -> Option<f64> {
        match &c.source {
            Source::Board(i) => hist.back().map(|s| s.get(*i)),
            Source::Cal(n) => cal.iter().rev().find(|e| &e.name == n).map(|e| e.value),
        }
    }

    /// (t s, value) points from t0 to t1; calibrations are drawn as steps.
    fn series(c: &Chan, hist: &VecDeque<Sample>, cal: &[CalEvent], t0: f64, t1: f64) -> Vec<[f64; 2]> {
        match &c.source {
            Source::Board(i) => {
                let start = hist.partition_point(|s| (s.t as f64 / 1e9) < t0);
                hist.range(start..).map(|s| [s.t as f64 / 1e9, s.get(*i)]).collect()
            }
            Source::Cal(n) => {
                let mut out = Vec::new();
                let mut last: Option<f64> = None;
                for e in cal.iter().filter(|e| &e.name == n) {
                    let t = e.t as f64 / 1e9;
                    if t < t0 {
                        last = Some(e.value);
                        continue;
                    }
                    if let Some(v) = last {
                        out.push([t.max(t0), v]);
                    } else {
                        out.push([t, e.value]);
                    }
                    out.push([t, e.value]);
                    last = Some(e.value);
                }
                if let Some(v) = last {
                    if out.is_empty() {
                        out.push([t0, v]);
                    }
                    out.push([t1, v]);
                }
                out
            }
        }
    }

    /// The channel table: L1 L2 R1 R2 checkboxes, name, value, unit.
    pub fn table(&mut self, ui: &mut egui::Ui, hist: &VecDeque<Sample>, cal: &[CalEvent]) {
        use egui_extras::{Column, TableBuilder};
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let values: Vec<Option<f64>> = self.chans.iter().map(|c| self.latest(c, hist, cal)).collect();
        // In a narrow panel the plot still gets the larger part, and a unit
        // is cut off instead of wrapped after each letter.
        let height = (ui.available_height() * 0.4).clamp(3.0 * row_h, 220.0);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        TableBuilder::new(ui)
            .id_salt("plot-chans")
            .striped(true)
            .auto_shrink([false, true])
            .min_scrolled_height(0.0)
            .max_scroll_height(height)
            .columns(Column::exact(24.0), 4)
            .column(Column::auto().at_least(120.0).resizable(true))
            .column(Column::auto().at_least(70.0))
            .column(Column::remainder())
            .header(row_h, |mut h| {
                for a in AXES {
                    h.col(|ui| {
                        ui.strong(a.label()).on_hover_text(match a {
                            Axis::L1 => "Left1 Y axis",
                            Axis::L2 => "Left2 Y axis",
                            Axis::R1 => "Right1 Y axis",
                            Axis::R2 => "Right2 Y axis",
                        });
                    });
                }
                for t in ["Channel", "Value", "Unit"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, self.chans.len(), |mut row| {
                    let i = row.index();
                    let c = &mut self.chans[i];
                    for k in 0..4 {
                        row.col(|ui| {
                            ui.checkbox(&mut c.on[k], "");
                        });
                    }
                    row.col(|ui| {
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().rect_filled(r, 2.0, c.color);
                            let label = if matches!(c.source, Source::Cal(_)) {
                                format!("{} (cal)", c.name)
                            } else {
                                c.name.clone()
                            };
                            ui.add(egui::Label::new(label).truncate());
                        });
                    });
                    row.col(|ui| {
                        ui.monospace(values[i].map_or("—".into(), fmt_num));
                    });
                    row.col(|ui| {
                        ui.weak(&c.unit);
                    });
                });
            });
    }

    /// The plot over the last `window` seconds ending at `t_now`.
    pub fn draw(&self, ui: &mut egui::Ui, hist: &VecDeque<Sample>, cal: &[CalEvent], t_now: f64) {
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let vis = ui.visuals();
        painter.rect_filled(rect, 2.0, vis.extreme_bg_color);
        let font = FontId::monospace(10.0);
        let text = vis.text_color();
        let grid = vis.widgets.noninteractive.bg_stroke.color;
        let t1 = t_now.max(self.window);
        let t0 = t1 - self.window;

        // Data and range per axis.
        let mut per_axis: Vec<(Axis, Vec<(&Chan, Vec<[f64; 2]>)>, f64, f64)> = Vec::new();
        for (k, a) in AXES.iter().enumerate() {
            let mut lines = Vec::new();
            let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
            for c in self.chans.iter().filter(|c| c.on[k]) {
                let pts = Self::series(c, hist, cal, t0, t1);
                for p in &pts {
                    lo = lo.min(p[1]);
                    hi = hi.max(p[1]);
                }
                lines.push((c, pts));
            }
            if lines.is_empty() {
                continue;
            }
            if !lo.is_finite() {
                (lo, hi) = (0.0, 1.0);
            }
            if hi - lo < 1e-12 {
                (lo, hi) = (lo - 0.5, hi + 0.5);
            }
            let pad = (hi - lo) * 0.05;
            per_axis.push((*a, lines, lo - pad, hi + pad));
        }

        // Each drawn axis takes a 52 px gutter on its side.
        let gutter = 52.0;
        let n_left = per_axis.iter().filter(|a| matches!(a.0, Axis::L1 | Axis::L2)).count() as f32;
        let n_right = per_axis.len() as f32 - n_left;
        let area = Rect::from_min_max(
            rect.min + egui::vec2(gutter * n_left.max(0.3), 8.0),
            rect.max - egui::vec2(gutter * n_right.max(0.3), 18.0),
        );
        if area.width() < 20.0 || area.height() < 20.0 {
            return;
        }
        let x_of = |t: f64| area.left() + ((t - t0) / (t1 - t0)) as f32 * area.width();

        // Time grid.
        let step = nice_step(self.window / 6.0);
        let mut t = (t0 / step).ceil() * step;
        while t <= t1 {
            let x = x_of(t);
            painter.line_segment([Pos2::new(x, area.top()), Pos2::new(x, area.bottom())], Stroke::new(0.5_f32, grid));
            painter.text(Pos2::new(x, area.bottom() + 2.0), Align2::CENTER_TOP, format!("{t:.2}s"), font.clone(), text);
            t += step;
        }
        painter.rect_stroke(area, 0.0, Stroke::new(1.0_f32, grid), egui::StrokeKind::Inside);
        if per_axis.is_empty() {
            painter.text(area.center(), Align2::CENTER_CENTER, "Tick L1/L2/R1/R2 for a channel to plot it", font, text);
            return;
        }

        let (mut li, mut ri) = (0.0f32, 0.0f32);
        for (a, lines, lo, hi) in &per_axis {
            let y_of = |v: f64| area.bottom() - ((v - lo) / (hi - lo)) as f32 * area.height();
            // Axis line and ticks, colored by its first channel.
            let color = lines[0].0.color;
            let left = matches!(a, Axis::L1 | Axis::L2);
            let x = if left {
                li += 1.0;
                area.left() - gutter * (li - 1.0)
            } else {
                ri += 1.0;
                area.right() + gutter * (ri - 1.0)
            };
            painter.line_segment([Pos2::new(x, area.top()), Pos2::new(x, area.bottom())], Stroke::new(1.0_f32, color));
            let vstep = nice_step((hi - lo) / 5.0);
            let mut v = (lo / vstep).ceil() * vstep;
            while v <= *hi {
                let y = y_of(v);
                let (tx, align) = if left {
                    (x - 4.0, Align2::RIGHT_CENTER)
                } else {
                    (x + 4.0, Align2::LEFT_CENTER)
                };
                painter.line_segment([Pos2::new(x - 2.0, y), Pos2::new(x + 2.0, y)], Stroke::new(1.0_f32, color));
                painter.text(Pos2::new(tx, y), align, fmt_num(v), font.clone(), color);
                v += vstep;
            }
            let ax = if left { x - 4.0 } else { x + 4.0 };
            let align = if left { Align2::RIGHT_TOP } else { Align2::LEFT_TOP };
            painter.text(Pos2::new(ax, rect.top()), align, a.label(), font.clone(), color);

            for (c, pts) in lines {
                let pts = decimate(pts, area.width() as usize, t0, t1);
                let line: Vec<Pos2> = pts.iter().map(|p| Pos2::new(x_of(p[0]), y_of(p[1]))).collect();
                if line.len() >= 2 {
                    painter.add(egui::Shape::line(line, Stroke::new(1.5_f32, c.color)));
                }
            }
        }
    }
}

/// Keeps the first, min, max and last point of each pixel column.
fn decimate(pts: &[[f64; 2]], width: usize, t0: f64, t1: f64) -> Vec<[f64; 2]> {
    if pts.len() <= width * 4 || width == 0 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(width * 4);
    let col = |t: f64| (((t - t0) / (t1 - t0)) * width as f64) as i64;
    let mut i = 0;
    while i < pts.len() {
        let c = col(pts[i][0]);
        let mut j = i;
        let (mut lo, mut hi) = (i, i);
        while j < pts.len() && col(pts[j][0]) == c {
            if pts[j][1] < pts[lo][1] {
                lo = j;
            }
            if pts[j][1] > pts[hi][1] {
                hi = j;
            }
            j += 1;
        }
        let mut idx = [i, lo, hi, j - 1];
        idx.sort_unstable();
        let mut prev = usize::MAX;
        for k in idx {
            if k != prev {
                out.push(pts[k]);
                prev = k;
            }
        }
        i = j;
    }
    out
}

fn nice_step(raw: f64) -> f64 {
    if !(raw > 0.0) {
        return 1.0;
    }
    let p = 10f64.powf(raw.log10().floor());
    let m = raw / p;
    p * if m < 1.5 {
        1.0
    } else if m < 3.5 {
        2.0
    } else if m < 7.5 {
        5.0
    } else {
        10.0
    }
}

fn fmt_num(v: f64) -> String {
    // No "-0".
    let v = if v.abs() < 1e-12 { 0.0 } else { v };
    if v == v.trunc() && v.abs() < 1e9 {
        format!("{v:.0}")
    } else if v.abs() >= 100.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.3}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps() {
        assert_eq!(nice_step(0.9), 1.0);
        assert_eq!(nice_step(2.6), 2.0);
        assert_eq!(nice_step(380.0), 500.0);
    }

    #[test]
    fn decimate_keeps_extremes() {
        let pts: Vec<[f64; 2]> = (0..10_000).map(|i| [i as f64 / 1000.0, if i == 5000 { 9.0 } else { 0.0 }]).collect();
        let d = decimate(&pts, 100, 0.0, 10.0);
        assert!(d.len() < 500);
        assert!(d.iter().any(|p| p[1] == 9.0));
    }
}
