//! Real-time collaboration for the ArtCraft editors hosted by Santolv Services.
//!
//! Each editor keeps a Yrs document that mirrors its own model (the adapter, in the editor's web
//! app). This crate is the part they share:
//!
//! - [`Page`]: the bridge to the suite's collaboration client (`frontend/shared/office-collab.js`),
//!   over DOM `CustomEvent`s on the editor's canvas, like the `craft-web-host` contract. The page
//!   owns the WebSocket, operation ids, retries, the offline queue and the status; the editor owns
//!   the Yrs document and applies every change to its own model.
//! - [`splice`]: the smallest single replacement turning one string into another, for mapping a
//!   local edit onto a `Y.Text` without rewriting the whole text (which would lose concurrent
//!   edits and move other people's cursors).
//! - [`LOCAL`]: the transaction origin of local edits, so undo only takes back the user's own
//!   changes and remote changes are told apart.
//! - [`presence`]: other people's carets, selections and pointers drawn the same way in every
//!   editor, and the save status shown beside each editor's Save button.
//!
//! Events from the page (`<app>:collab-…`): `remote` `{bytes}` (an update to integrate), `replace`
//! `{bytes}` (the server's document replaces the local one: another client seeded it first),
//! `save` (write the file now: autosave), `peers` `{json}` (the others present and where they
//! are), `status` `{state}` (the saving state the server confirms). Events to the page: `opened`
//! `{seed, sv}` (a document from the host is ready to collaborate; `seed` is its initial state),
//! `local` `{bytes, sv}` (a local edit), `state` `{sv}` (after integrating), `missing` `{sv}` (an
//! update arrived before one it depends on: ask the server again), `presence` `{json}` (where this
//! user is), `stopped` (another document was opened), `unavailable` (too large to share).

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};

pub mod presence;

pub use presence::{Mark, Peer, SaveState};
pub use yrs;

/// The transaction origin of the user's own edits (and of undo/redo, which are tracked by it).
pub const LOCAL: &str = "santolv-local";

/// A random identifier (24 hex digits) for a block or object created by this client.
pub fn random_id() -> String {
    let mut out = String::with_capacity(24);
    for _ in 0..12 {
        out.push_str(&format!("{:02x}", random_byte()));
    }
    out
}

#[cfg(target_arch = "wasm32")]
fn random_byte() -> u8 {
    (js_sys::Math::random() * 256.0) as u8
}

#[cfg(not(target_arch = "wasm32"))]
fn random_byte() -> u8 {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.finish() as u8
}

/// Milliseconds since the epoch (the browser's clock: std has none on the web).
pub fn now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    return js_sys::Date::now() as u64;
    #[cfg(not(target_arch = "wasm32"))]
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Something the page asked the editor to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    Remote(Vec<u8>),
    Replace(Vec<u8>),
    Save,
}

/// The smallest replacement turning `old` into `new`: `(start, removed, inserted)` in bytes of
/// `old`, on character boundaries. `None` when they are equal.
pub fn splice<'a>(old: &str, new: &'a str) -> Option<(usize, usize, &'a str)> {
    if old == new {
        return None;
    }
    let mut start = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(start) || !new.is_char_boundary(start) {
        start -= 1;
    }
    let max_suffix = old.len().min(new.len()) - start;
    let mut suffix = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix) {
        suffix -= 1;
    }
    Some((
        start,
        old.len() - suffix - start,
        &new[start..new.len() - suffix],
    ))
}

/// The bridge to the page's collaboration client. Outside the browser it does nothing.
pub struct Page {
    #[cfg(target_arch = "wasm32")]
    target: web_sys::EventTarget,
    app: &'static str,
    inbox: Rc<RefCell<VecDeque<Inbound>>>,
    /// The other people on this document and where they are (`<app>:collab-peers`).
    peers: Rc<RefCell<Vec<Peer>>>,
    /// The document's saving, as the page reports it (`<app>:collab-status`).
    status: Rc<Cell<SaveState>>,
    /// The presence last published, so an unchanged one is not sent again.
    published: RefCell<String>,
    #[cfg(target_arch = "wasm32")]
    _listeners: Vec<wasm_bindgen::closure::Closure<dyn FnMut(web_sys::CustomEvent)>>,
}

impl Page {
    /// Listen on the canvas with id `canvas` for the page's `<app>:collab-…` events; `wake` asks
    /// the editor for a frame (it handles what arrived on its next one). `None` when the canvas is
    /// missing.
    #[cfg(target_arch = "wasm32")]
    pub fn connect(app: &'static str, canvas: &str, wake: impl Fn() + 'static) -> Option<Self> {
        use wasm_bindgen::{JsCast, closure::Closure};
        let target: web_sys::EventTarget = web_sys::window()?
            .document()?
            .get_element_by_id(canvas)?
            .unchecked_into();
        let inbox: Rc<RefCell<VecDeque<Inbound>>> = Rc::default();
        let peers: Rc<RefCell<Vec<Peer>>> = Rc::default();
        let status: Rc<Cell<SaveState>> = Rc::default();
        let wake = Rc::new(wake);
        let mut listeners = Vec::new();
        for kind in ["remote", "replace", "save", "peers", "status", "share"] {
            let inbox = inbox.clone();
            let wake = wake.clone();
            let peers = peers.clone();
            let status = status.clone();
            let listener = Closure::<dyn FnMut(web_sys::CustomEvent)>::new(
                move |event: web_sys::CustomEvent| {
                    let text = |key: &str| {
                        js_sys::Reflect::get(&event.detail(), &key.into())
                            .ok()
                            .and_then(|v| v.as_string())
                            .unwrap_or_default()
                    };
                    if kind == "peers" {
                        let parsed = presence::parse_peers(&text("json"), &peers.borrow(), now_ms() as f64);
                        *peers.borrow_mut() = parsed;
                        wake();
                        return;
                    }
                    if kind == "share" {
                        wake();
                        return;
                    }
                    if kind == "status" {
                        status.set(SaveState::parse(&text("state")));
                        wake();
                        return;
                    }
                    let bytes = || {
                        js_sys::Reflect::get(&event.detail(), &"bytes".into())
                            .ok()
                            .and_then(|v| v.dyn_into::<js_sys::Uint8Array>().ok())
                            .map(|a| a.to_vec())
                    };
                    let message = match kind {
                        "remote" => bytes().map(Inbound::Remote),
                        "replace" => bytes().map(Inbound::Replace),
                        _ => Some(Inbound::Save),
                    };
                    if let Some(message) = message {
                        inbox.borrow_mut().push_back(message);
                        wake();
                    }
                },
            );
            target
                .add_event_listener_with_callback(
                    &format!("{app}:collab-{kind}"),
                    listener.as_ref().unchecked_ref(),
                )
                .ok()?;
            listeners.push(listener);
        }
        Some(Self {
            target,
            app,
            inbox,
            peers,
            status,
            published: RefCell::default(),
            _listeners: listeners,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn connect(app: &'static str, _canvas: &str, _wake: impl Fn() + 'static) -> Option<Self> {
        let _ = app;
        None
    }

    /// What the page sent since the last call, in order.
    pub fn take(&self) -> Vec<Inbound> {
        self.inbox.borrow_mut().drain(..).collect()
    }

    /// The other people on this document now.
    pub fn peers(&self) -> Vec<Peer> {
        self.peers.borrow().clone()
    }

    /// The document's saving, as the page last reported it.
    pub fn status(&self) -> SaveState {
        self.status.get()
    }

    /// Publish where this user is (the editor's own terms; `null` when nowhere to show). Sent
    /// only when it changed; the page limits how often it goes to the server.
    pub fn publish(&self, state: &serde_json::Value) {
        let json = state.to_string();
        if *self.published.borrow() == json {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let detail = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&detail, &"json".into(), &json.as_str().into());
            let init = web_sys::CustomEventInit::new();
            init.set_detail(&detail);
            if let Ok(event) = web_sys::CustomEvent::new_with_event_init_dict(
                &format!("{}:collab-presence", self.app),
                &init,
            ) {
                let _ = self.target.dispatch_event(&event);
            }
        }
        *self.published.borrow_mut() = json;
    }

    /// Tell the page `<app>:collab-<kind>` with binary fields (`bytes`, `seed`, `sv`).
    pub fn post(&self, kind: &str, fields: &[(&str, &[u8])]) {
        #[cfg(target_arch = "wasm32")]
        {
            let detail = js_sys::Object::new();
            for (name, bytes) in fields {
                let _ = js_sys::Reflect::set(
                    &detail,
                    &(*name).into(),
                    &js_sys::Uint8Array::from(*bytes),
                );
            }
            let init = web_sys::CustomEventInit::new();
            init.set_detail(&detail);
            if let Ok(event) = web_sys::CustomEvent::new_with_event_init_dict(
                &format!("{}:collab-{kind}", self.app),
                &init,
            ) {
                let _ = self.target.dispatch_event(&event);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (kind, fields, self.app);
    }
}

#[cfg(test)]
mod tests {
    use super::splice;

    #[test]
    fn splice_finds_the_smallest_change_on_char_boundaries() {
        assert_eq!(splice("hola", "hola"), None);
        assert_eq!(splice("hola", "hola!"), Some((4, 0, "!")));
        assert_eq!(splice("hola", "hla"), Some((1, 1, "")));
        assert_eq!(splice("año", "años"), Some((4, 0, "s")));
        // "ñ" and "n" share no bytes; a common lead byte of two different characters is not
        // split.
        assert_eq!(splice("añ", "aé"), Some((1, 2, "é")));
        assert_eq!(splice("aaa", "aa"), Some((2, 1, "")));
        assert_eq!(splice("", "x"), Some((0, 0, "x")));
    }
}
