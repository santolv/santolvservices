//! What every editor shows of the others and of the document's saving, drawn the same way in all
//! four: other people's carets, selections and outlines in their colour with a name tag that shows
//! while they act and fades a few seconds later, and the save status beside the editor's own Save
//! button.
//!
//! Where each person is comes from the page (`<app>:collab-peers`, the presence the server stamps
//! with each member's identity and colour); what each editor publishes and how it maps it onto its
//! own view is the editor's (its adapter). Presence is never part of the document.

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Stroke, Ui, vec2};

/// How long a name tag stays after its person last moved or typed, and its fade.
const LABEL_MS: f64 = 3000.0;
const FADE_MS: f64 = 400.0;

/// Someone else editing the same document.
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    /// Their connection (two tabs of one person are two peers with the same `user`).
    pub connection: String,
    pub user: String,
    pub name: String,
    pub color: Color32,
    /// What their editor published: where they are, in the editor's own terms.
    pub state: serde_json::Value,
    /// When `state` last changed (ms since the epoch).
    pub since: f64,
}

/// Where a peer is on screen this frame, worked out by the editor.
#[derive(Debug, Clone, Default)]
pub struct Mark {
    /// The caret: its top and height.
    pub caret: Option<(Pos2, f32)>,
    /// Selected text or cells, tinted.
    pub fill: Vec<Rect>,
    /// Selected objects or the cell being edited, outlined.
    pub outline: Vec<Rect>,
    /// Their pointer (where they are on a page, when the editor has no caret to show).
    pub pointer: Option<Pos2>,
}

impl Mark {
    pub fn is_empty(&self) -> bool {
        self.caret.is_none() && self.fill.is_empty() && self.outline.is_empty() && self.pointer.is_none()
    }
}

/// Parse the page's peer list, keeping when each state last changed.
pub fn parse_peers(json: &str, old: &[Peer], now: f64) -> Vec<Peer> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(json) else {
        return old.to_vec();
    };
    items
        .iter()
        .filter_map(|item| {
            let text = |key: &str| item.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let connection = text("connection");
            if connection.is_empty() {
                return None;
            }
            let state = item.get("state").cloned().unwrap_or(serde_json::Value::Null);
            let since = old
                .iter()
                .find(|p| p.connection == connection)
                .filter(|p| p.state == state)
                .map_or(now, |p| p.since);
            Some(Peer {
                connection,
                user: text("user"),
                name: text("name"),
                color: parse_color(&text("color")),
                state,
                since,
            })
        })
        .collect()
}

/// `#rrggbb`; anything else is the suite's blue.
pub fn parse_color(text: &str) -> Color32 {
    let hex = text.trim_start_matches('#');
    if hex.len() == 6
        && let Ok(v) = u32::from_str_radix(hex, 16)
    {
        return Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
    }
    Color32::from_rgb(0x1a, 0x73, 0xe8)
}

/// How visible a peer's name tag is now (1 while they act, fading to 0), and when to look again.
fn label_alpha(peer: &Peer, now: f64) -> (f32, Option<f64>) {
    let age = now - peer.since;
    if age < LABEL_MS {
        (1.0, Some(LABEL_MS - age))
    } else if age < LABEL_MS + FADE_MS {
        (1.0 - ((age - LABEL_MS) / FADE_MS) as f32, Some(16.0))
    } else {
        (0.0, None)
    }
}

/// Draw the peers' marks over the document area `clip` with the editor's root painter, after the
/// editor drew its frame: above its panels and below its menus and dialogs. Nothing here takes
/// input, so the user's own editing is never in the way.
pub fn paint(root: &egui::Painter, clip: Rect, marks: &[(&Peer, Mark)]) {
    let now = crate::now_ms() as f64;
    let ctx = root.ctx().clone();
    let painter = root.with_clip_rect(clip);
    let hover = ctx.pointer_hover_pos();
    let mut next: Option<f64> = None;
    for (peer, mark) in marks {
        let color = peer.color;
        for rect in &mark.fill {
            painter.rect_filled(*rect, 0.0, color.gamma_multiply(0.22));
        }
        for rect in &mark.outline {
            painter.rect_stroke(*rect, 0.0, Stroke::new(2.0, color), egui::StrokeKind::Outside);
        }
        if let Some(p) = mark.pointer {
            let arrow = vec![p, p + vec2(0.0, 15.0), p + vec2(4.0, 11.5), p + vec2(10.5, 11.0)];
            painter.add(egui::Shape::convex_polygon(arrow, color, Stroke::new(1.0, Color32::WHITE)));
        }
        // The tag sits above the caret, beside a pointer, or above the first outlined or selected
        // area.
        let anchor = match (mark.caret, mark.pointer) {
            (None, Some(p)) => Some((Pos2::new(p.x + 9.0, p.y + 33.0), Rect::from_min_size(p, vec2(11.0, 16.0)))),
            (Some((top, height)), _) => {
                let x = top.x.round();
                painter.line_segment([Pos2::new(x, top.y), Pos2::new(x, top.y + height)], Stroke::new(2.0, color));
                painter.rect_filled(Rect::from_center_size(Pos2::new(x, top.y), vec2(6.0, 6.0)), 1.0, color);
                Some((Pos2::new(x - 1.0, top.y - 3.0), Rect::from_min_size(Pos2::new(x - 4.0, top.y - 4.0), vec2(8.0, height + 8.0))))
            }
            (None, None) => mark
                .outline
                .first()
                .or(mark.fill.first())
                .map(|r| (Pos2::new(r.min.x - 1.0, r.min.y - 2.0), *r)),
        };
        let Some((at, area)) = anchor else { continue };
        let (mut alpha, again) = label_alpha(peer, now);
        // Pointing at someone's caret or selection names them, as in other editors.
        if hover.is_some_and(|p| area.expand(4.0).contains(p)) {
            alpha = 1.0;
        }
        if let Some(again) = again {
            next = Some(next.map_or(again, |n| n.min(again)));
        }
        if alpha <= 0.0 || peer.name.is_empty() {
            continue;
        }
        let font = FontId::proportional(11.0);
        let galley = painter.layout_no_wrap(peer.name.clone(), font, Color32::WHITE.gamma_multiply(alpha));
        let size = galley.size() + vec2(10.0, 4.0);
        let mut tag = Rect::from_min_size(Pos2::new(at.x, at.y - size.y), size);
        // Kept inside the document area: below the mark when there is no room above it.
        if tag.min.y < clip.min.y {
            tag = tag.translate(vec2(0.0, area.height() + size.y + 6.0));
        }
        if tag.max.x > clip.max.x {
            tag = tag.translate(vec2(clip.max.x - tag.max.x, 0.0));
        }
        painter.rect_filled(tag, CornerRadius { nw: 3, ne: 3, se: 3, sw: 0 }, color.gamma_multiply(alpha));
        painter.galley(tag.min + vec2(5.0, 2.0), galley, Color32::WHITE);
    }
    if let Some(ms) = next {
        ctx.request_repaint_after(std::time::Duration::from_millis(ms.max(16.0) as u64));
    }
}

/// The document's saving, as the page reports it from the server (never from a timer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SaveState {
    /// Not known yet (connecting) or nothing to say (a document not in Drive).
    #[default]
    Hidden,
    /// Every change is stored.
    Saved,
    /// Changes are on their way to the server or the file is being written.
    Saving,
    /// The connection to the server is lost; changes wait.
    Offline,
    /// Storing failed.
    Error,
    /// The user may only read this document.
    ReadOnly,
}

impl SaveState {
    pub fn parse(text: &str) -> Self {
        match text {
            "saved" => Self::Saved,
            "saving" => Self::Saving,
            "offline" => Self::Offline,
            "error" => Self::Error,
            "readonly" => Self::ReadOnly,
            _ => Self::Hidden,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Hidden => "",
            Self::Saved => "Guardado",
            Self::Saving => "Guardando…",
            Self::Offline => "Sin conexión",
            Self::Error => "Error al guardar",
            Self::ReadOnly => "Solo lectura",
        }
    }

    fn dot(self) -> Option<Color32> {
        match self {
            Self::Hidden | Self::ReadOnly => None,
            Self::Saved => Some(Color32::from_rgb(0x30, 0xd1, 0x58)),
            Self::Saving => Some(Color32::from_rgb(0xff, 0x9f, 0x0a)),
            Self::Offline => Some(Color32::from_rgb(0x8e, 0x8e, 0x93)),
            Self::Error => Some(Color32::from_rgb(0xff, 0x3b, 0x30)),
        }
    }
}

const ALL: [SaveState; 5] = [SaveState::Saved, SaveState::Saving, SaveState::Offline, SaveState::Error, SaveState::ReadOnly];

/// The save status beside the editor's Save button. Its width is the longest status's, so the
/// controls around it never move when it changes.
pub fn save_status(ui: &mut Ui, state: SaveState, font: FontId, text: Color32) -> egui::Response {
    let dot = 7.0;
    let gap = 6.0;
    let widest = ALL
        .iter()
        .map(|s| ui.painter().layout_no_wrap(s.text().into(), font.clone(), text).size().x)
        .fold(0.0_f32, f32::max);
    let height = ui.painter().layout_no_wrap("Guardado".into(), font.clone(), text).size().y;
    let (rect, response) = ui.allocate_exact_size(vec2(dot + gap + widest, height.max(16.0)), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, state.text()));
    if state == SaveState::Hidden || !ui.is_rect_visible(rect) {
        return response;
    }
    let mut x = rect.min.x;
    if let Some(color) = state.dot() {
        ui.painter().circle_filled(Pos2::new(x + dot / 2.0, rect.center().y), dot / 2.0, color);
        x += dot + gap;
    }
    let color = if state == SaveState::Error { Color32::from_rgb(0xff, 0x45, 0x3a) } else { text };
    ui.painter().text(Pos2::new(x, rect.center().y), Align2::LEFT_CENTER, state.text(), font, color);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_keeps_when_it_last_moved_until_its_state_changes() {
        let first = parse_peers(r##"[{"connection":"a","user":"u","name":"Ana","color":"#ff0000","state":{"x":1}}]"##, &[], 100.0);
        assert_eq!(first[0].color, Color32::from_rgb(255, 0, 0));
        assert_eq!(first[0].since, 100.0);
        let same = parse_peers(r##"[{"connection":"a","user":"u","name":"Ana","color":"#ff0000","state":{"x":1}}]"##, &first, 900.0);
        assert_eq!(same[0].since, 100.0);
        let moved = parse_peers(r##"[{"connection":"a","user":"u","name":"Ana","color":"#ff0000","state":{"x":2}}]"##, &same, 1200.0);
        assert_eq!(moved[0].since, 1200.0);
        assert!(parse_peers("[]", &moved, 1300.0).is_empty());
        // A malformed list keeps what was known.
        assert_eq!(parse_peers("{", &moved, 1300.0).len(), 1);
    }

    #[test]
    fn the_name_tag_shows_while_acting_and_fades_out() {
        let peer = Peer { connection: "a".into(), user: "u".into(), name: "Ana".into(), color: Color32::RED, state: serde_json::Value::Null, since: 0.0 };
        assert_eq!(label_alpha(&peer, 1000.0).0, 1.0);
        let (fading, _) = label_alpha(&peer, LABEL_MS + FADE_MS / 2.0);
        assert!(fading > 0.0 && fading < 1.0);
        assert_eq!(label_alpha(&peer, LABEL_MS + FADE_MS + 1.0), (0.0, None));
    }

    #[test]
    fn save_states_read_from_the_page() {
        for state in ALL {
            assert!(!state.text().is_empty());
        }
        assert_eq!(SaveState::parse("saving"), SaveState::Saving);
        assert_eq!(SaveState::parse("connecting"), SaveState::Hidden);
    }
}


/// Space the shared toolbar button uses alongside the editor's own controls.
pub fn share_width(ui: &Ui) -> f32 {
    if !share_available() {
        0.0
    } else if ui.ctx().content_rect().width() < 720.0 {
        30.0
    } else {
        96.0
    }
}

fn share_available() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.document_element())
            .is_some_and(|root| root.has_attribute("data-office-share"))
    }
    #[cfg(not(target_arch = "wasm32"))]
    false
}

/// The same native toolbar control in each Craft. The browser host owns the dialog.
pub fn share_button(ui: &mut Ui) {
    let width = share_width(ui);
    if width == 0.0 {
        return;
    }
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 24.0), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Compartir"));
    let dark = ui.ctx().theme() == egui::Theme::Dark;
    let color = match (dark, response.hovered()) {
        (true, true) => Color32::from_rgb(39, 114, 226),
        (true, false) => Color32::from_rgb(28, 99, 212),
        (false, true) => Color32::from_rgb(0, 100, 214),
        (false, false) => Color32::from_rgb(0, 88, 194),
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 7.0, color);
    if response.has_focus() {
        painter.rect_stroke(rect, 7.0, egui::Stroke::new(1.0, Color32::WHITE), egui::StrokeKind::Inside);
    }
    let center = egui::pos2(rect.left() + 15.0, rect.center().y);
    let at = |x, y| center + egui::vec2(x, y);
    let stroke = egui::Stroke::new(1.35, Color32::WHITE);
    painter.circle_stroke(at(-2.0, -3.0), 2.4, stroke);
    painter.add(egui::Shape::line(vec![at(-6.0, 5.0), at(-5.4, 2.7), at(-3.7, 1.4),
        at(-0.3, 1.4), at(1.4, 2.7), at(2.0, 5.0)], stroke));
    painter.line_segment([at(2.5, -1.5), at(8.5, -1.5)], stroke);
    painter.line_segment([at(5.5, -4.5), at(5.5, 1.5)], stroke);
    if width > 30.0 {
        painter.text(at(13.0, 0.0), Align2::LEFT_CENTER, "Compartir", FontId::proportional(12.0), Color32::WHITE);
    }
    if response.on_hover_text("Compartir").clicked() {
        #[cfg(target_arch = "wasm32")]
        if let (Some(window), Ok(event)) = (web_sys::window(), web_sys::CustomEvent::new("santolv:office-share")) {
            let _ = window.dispatch_event(&event);
        }
    }
}
