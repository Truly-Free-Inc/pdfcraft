//! `window.pdfcraft`: the page command API (`craft-web-api`, storytold/craft-libs#413), opt-in with
//! `?control`.
//!
//! The crate owns the JavaScript side (`request`, `execute`, `commands`, `docInspect`, `uiInspect`,
//! `screenshot`, as promises with a timeout). This module is PdfCraft's part, with the desktop
//! control-server method names every Craft web build shares: `engine.commands`, `engine.execute` and
//! `document.inspect` run PdfCraft's automation tools on the open documents (`crate::engine`), and the
//! UI control channel (`craft::automation::ControlChannel`) answers `ui.*`, registry commands included
//! (`engine.execute` of `file.save` is `ui.command`).
//!
//! The channel keeps the accessibility tree of every frame, so it is off unless the page asks for it
//! (`?control`), as FigCraft's is. A call that gets no reply in `REPLY_DEADLINE` is withdrawn through
//! its `Dispatch`: one still queued is dropped, and one the app already started may still apply, which
//! the error says.

use serde_json::{Value, json};

/// The params of `ui.command`. `execute(command, params)` sends `{command, params}`; `ui.command`
/// takes `{id}` (and `params` for `ui.panel`). A request that already names an `id` is the page's own
/// `request("ui.command", {id})` and goes through unchanged.
fn command_params(params: Value) -> Value {
    match params.get("command").and_then(Value::as_str) {
        Some(command) if params.get("id").is_none() => json!({"id": command, "params": params.get("params").cloned().unwrap_or(Value::Null)}),
        _ => params,
    }
}

#[cfg(target_arch = "wasm32")]
pub use web::install;

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::mpsc::{Receiver, Sender, TryRecvError};

    use craft::automation::protocol::REPLY_DEADLINE;
    use craft::automation::{ControlRequest, ControlResponse, Dispatch};
    use craft_web_api::methods::Methods;
    use craft_web_api::page::{PageApi, Request};
    use pdfcraft_engine::{DocId, Session};
    use pdfcraft_ui_egui::PdfCraftApp;
    use serde_json::{Value, json};
    use wasm_bindgen_futures::JsFuture;

    use super::command_params;
    use crate::engine::{self, Routed};
    use crate::pump;

    /// The app id in `window.<app>`.
    const APP: &str = "pdfcraft";

    /// How often a waiting call looks for the app's reply while frames run, in milliseconds (about a frame).
    const POLL_MS: i32 = 16;

    /// No frame for this long means the page is hidden.
    const HIDDEN_AFTER_S: f64 = 1.0;

    thread_local! {
        static LAST_ANSWERED: Cell<f64> = const { Cell::new(0.0) };
    }

    /// The window as `engine` sees it.
    struct AppWindow<'a> {
        app: &'a mut PdfCraftApp,
        ctx: &'a egui::Context,
    }

    impl engine::Window for AppWindow<'_> {
        fn session(&mut self) -> &mut Session {
            &mut self.app.session
        }
        fn active(&self) -> Option<DocId> {
            self.app.active_ids().map(|(_, id)| id)
        }
        fn registry(&self) -> Value {
            self.app.commands()
        }
        fn adopt(&mut self, name: String, bytes: Vec<u8>) -> Result<(), String> {
            self.app.open_bytes(self.ctx, &name, None, bytes)
        }
    }

    /// Put `window.pdfcraft` on the page: the Hub's methods (`engine.commands`, `engine.execute`,
    /// `document.inspect`, `app.health`) are answered here between frames (`engine`), the rest go to the
    /// app on `requests` (the app holds the other end, `attach_control`). An existing `window.pdfcraft`
    /// keeps the functions it already has.
    pub fn install(requests: Sender<ControlRequest>) {
        let request: Request = Rc::new(move |method: String, params: Value| {
            if method == "app.health" {
                return Box::pin(async move { json!({"ok": true, "result": health()}) });
            }
            // A hidden page draws no frames, so a window capture would wait them out: render the page instead.
            if method == "ui.screenshot" && pump::since_frame() >= HIDDEN_AFTER_S {
                if let Some(reply) = pump::with_app(|app, ctx| engine::page_look(&mut AppWindow { app, ctx })) {
                    return Box::pin(async move { reply });
                }
            }
            let routed = pump::with_app(|app, ctx| {
                let routed = engine::route(&mut AppWindow { app, ctx }, &method, params.clone());
                ctx.request_repaint();
                routed
            });
            let (method, params) = match routed {
                Some(Routed::Answered(reply)) => {
                    // Edits are reported (dirty) by the app's next logic, which a hidden page runs on the pump.
                    pump::kick();
                    LAST_ANSWERED.with(|t| t.set(js_sys::Date::now()));
                    return Box::pin(async move { reply });
                }
                Some(Routed::Channel(method, params)) => (method, params),
                None if engine_method(&method) => {
                    return Box::pin(async move { json!({"ok": false, "error": "PdfCraft is still starting or busy; try again in a moment"}) });
                }
                None => (method, params),
            };
            let params = if method == "ui.command" { command_params(params) } else { params };
            let (control, replies) = ControlRequest::new(method, params);
            let control = control.with_deadline();
            let dispatch = control.dispatch.clone();
            // A send that fails drops the request with its reply sender, so `wait` ends at once
            // with "the app dropped the request".
            if requests.send(control).is_ok() {
                pump::kick();
            }
            Box::pin(wait(replies, dispatch))
        });
        if let Err(e) = Rc::new(PageApi::new(APP, Methods::default(), request)).install() {
            eframe::web_sys::console::warn_1(&format!("PdfCraft: couldn't install window.{APP}: {e:?}").into());
        }
    }

    fn engine_method(method: &str) -> bool {
        matches!(method, "engine.commands" | "engine.execute" | "document.inspect")
    }

    /// `app.health`: answered at once by the page itself, so a host can tell a busy or stuck app from a
    /// missing one. Times are epoch milliseconds (0 = never); `sinceFrameS` is large while no frames draw.
    fn health() -> Value {
        json!({
            "now": js_sys::Date::now(),
            "lastAnsweredAt": LAST_ANSWERED.with(Cell::get),
            "sinceFrameS": pump::since_frame(),
            "pumpTicks": pump::ticks(),
        })
    }

    /// The app's reply (already the protocol's `{ok, result}` object). Looked for about once a frame,
    /// and after each pump tick while no frames draw (a hidden page's timers are throttled). When
    /// [`REPLY_DEADLINE`] passes first, the call gives up through its [`Dispatch`], which says whether
    /// the command may still run.
    async fn wait(replies: Receiver<ControlResponse>, dispatch: Dispatch) -> Value {
        let give_up_at = js_sys::Date::now() + REPLY_DEADLINE.as_millis() as f64;
        loop {
            match replies.try_recv() {
                Ok(reply) => {
                    LAST_ANSWERED.with(|t| t.set(js_sys::Date::now()));
                    return reply;
                }
                Err(TryRecvError::Empty) if js_sys::Date::now() >= give_up_at => return json!({"ok": false, "error": dispatch.give_up()}),
                Err(TryRecvError::Empty) => next_look().await,
                Err(TryRecvError::Disconnected) => return json!({"ok": false, "error": "the app dropped the request"}),
            }
        }
    }

    async fn next_look() {
        let hidden = pump::since_frame() >= 0.1;
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            if let Some(window) = web_sys::window() {
                let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, POLL_MS);
            }
            if hidden {
                pump::on_tick(resolve);
            }
        });
        let _ = JsFuture::from(promise).await;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn execute_becomes_a_ui_command_by_id() {
        assert_eq!(command_params(json!({"command": "file.word_count", "params": {"a": 1}})), json!({"id": "file.word_count", "params": {"a": 1}}));
        assert_eq!(command_params(json!({"command": "file.save", "params": {}})), json!({"id": "file.save", "params": {}}));
    }
}
