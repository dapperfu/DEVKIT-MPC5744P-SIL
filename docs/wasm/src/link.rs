//! Links to a program and what to show of it: `?view=Both&can=signals#Fault_Manager`.

use crate::sim::{Program, PROGRAMS};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Board,
    Xcp,
    Both,
}

impl View {
    pub const ALL: [(View, &'static str, &'static str); 3] = [
        (View::Board, "Board", "The board and its CAN bus"),
        (View::Xcp, "XCP", "Measure and calibrate the program over vcan0"),
        (View::Both, "Both", "Board and XCP side by side"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|v| v.0 == self).map_or("", |v| v.1)
    }
}

/// The tab of the `vcan0` panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CanView {
    Frames,
    Signals,
}

/// What a link asks for. Upper and lower case are the same.
#[derive(Default)]
pub struct Link {
    pub view: Option<View>,
    pub can: Option<CanView>,
    pub program: Option<&'static Program>,
    /// A program, view or tab that the page does not have.
    pub unknown: Option<String>,
}

impl Link {
    /// From the query and the anchor of an address, with their `?` and `#`. The
    /// query may also follow the anchor, where the browser takes it as part of it.
    pub fn parse(search: &str, hash: &str) -> Self {
        let mut link = Self::default();
        let hash = hash.trim_start_matches('#');
        let (name, late) = hash.split_once('?').unwrap_or((hash, ""));
        for pair in search.trim_start_matches('?').split('&').chain(late.split('&')) {
            let Some((key, value)) = pair.split_once('=') else { continue };
            if key.eq_ignore_ascii_case("view") {
                match View::ALL.iter().find(|v| v.1.eq_ignore_ascii_case(value)) {
                    Some(v) => link.view = Some(v.0),
                    None => link.unknown = Some(format!("there is no view \"{value}\", only Board, XCP and Both")),
                }
            } else if key.eq_ignore_ascii_case("can") {
                match value.to_ascii_lowercase().as_str() {
                    "frames" => link.can = Some(CanView::Frames),
                    "signals" => link.can = Some(CanView::Signals),
                    _ => link.unknown = Some(format!("vcan0 has no \"{value}\", only frames and signals")),
                }
            }
        }
        if !name.is_empty() {
            link.program = PROGRAMS.iter().find(|p| p.name.eq_ignore_ascii_case(name));
            if link.program.is_none() {
                link.unknown = Some(format!("there is no program \"{name}\" in this page"));
            }
        }
        link
    }
}

/// The query and the anchor that lead to `view`, `can` and the program `name`.
/// What the page starts with anyway is left out. A file
/// of the user's own has no anchor: a link cannot bring it along.
pub fn address(view: View, can: CanView, name: &str) -> (String, String) {
    let mut query = Vec::new();
    if view != View::Board {
        query.push(format!("view={}", view.name()));
    }
    if can == CanView::Signals {
        query.push("can=signals".into());
    }
    let search = if query.is_empty() { String::new() } else { format!("?{}", query.join("&")) };
    let hash = if PROGRAMS.iter().any(|p| p.name == name) { format!("#{name}") } else { String::new() };
    (search, hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(search: &str, hash: &str) -> (Option<View>, Option<&'static str>, bool) {
        let l = Link::parse(search, hash);
        (l.view, l.program.map(|p| p.name), l.unknown.is_some())
    }

    #[test]
    fn links() {
        assert_eq!(read("", ""), (None, None, false));
        assert_eq!(read("", "#Fault_Manager"), (None, Some("Fault_Manager"), false));
        assert_eq!(read("?a=1&view=both", "#blink5"), (Some(View::Both), Some("Blink5"), false));
        assert_eq!(read("", "#Turn_Signal?view=XCP"), (Some(View::Xcp), Some("Turn_Signal"), false));
        assert_eq!(read("?view=plot", ""), (None, None, true));
        assert_eq!(read("", "#Nothing"), (None, None, true));
    }

    #[test]
    fn can_tabs() {
        let can = |search, hash| Link::parse(search, hash).can;
        assert_eq!(can("?can=Signals", ""), Some(CanView::Signals));
        assert_eq!(can("?view=Both&can=frames", "#Blink5"), Some(CanView::Frames));
        assert_eq!(can("", "#Turn_Signal?view=both&can=signals"), Some(CanView::Signals));
        assert_eq!(can("?view=both", ""), None);
        assert!(Link::parse("?can=bits", "").unknown.is_some());
        assert_eq!(address(View::Both, CanView::Signals, "Blink5"), ("?view=Both&can=signals".into(), "#Blink5".into()));
    }

    #[test]
    fn every_address_leads_back() {
        for p in &PROGRAMS {
            for (view, ..) in View::ALL {
                for can in [CanView::Frames, CanView::Signals] {
                    let (search, hash) = address(view, can, p.name);
                    let l = Link::parse(&search, &hash);
                    assert_eq!(l.view.unwrap_or(View::Board), view);
                    assert_eq!(l.can.unwrap_or(CanView::Frames), can);
                    assert_eq!(l.program.map(|p| p.name), Some(p.name));
                    assert!(l.unknown.is_none());
                }
            }
        }
        assert_eq!(address(View::Board, CanView::Frames, "mine.elf"), (String::new(), String::new()));
    }
}
