//! Runs the app's frame logic while no frames are drawn, and reaches the app between frames.
//!
//! eframe runs the app from `requestAnimationFrame`, which browsers stop for a background tab and for
//! a hidden or off-screen `<iframe>` (how The Hub keeps an agent's Studio open). Timers there are
//! throttled to once a second, then once a minute. So a host open, a page request or a wake instead
//! schedules a MessageChannel task (not throttled) that runs the app's `logic` without painting
//! (`PdfCraftApp::logic_without_frame`, what eframe runs for a hidden window): opens, control requests,
//! saves and the dirty report. A few ticks follow each kick, for work that takes more than one pass.
//! While frames run, ticks only wake waiting calls: the frames do the work.
//!
//! What needs a painted pass (`ui.screenshot`, `ui.inspect`, injected input) still waits for the
//! page to be shown.

use std::cell::{Cell, RefCell};

use pdfcraft_ui_egui::PdfCraftApp;
use eframe::wasm_bindgen::JsCast as _;
use eframe::wasm_bindgen::closure::Closure;

/// A frame this recent means frames are running.
const FRAMES_RUNNING_S: f64 = 0.1;

/// Ticks run after a kick, one per task.
const TICKS_PER_KICK: u32 = 8;

struct Pump {
    port: web_sys::MessagePort,
    _receiver: web_sys::MessagePort,
    _on_message: Closure<dyn FnMut(web_sys::MessageEvent)>,
}

thread_local! {
    static RUNNER: RefCell<Option<eframe::WebRunner>> = const { RefCell::new(None) };
    static CTX: RefCell<Option<egui::Context>> = const { RefCell::new(None) };
    static PUMP: RefCell<Option<Pump>> = const { RefCell::new(None) };
    static SCHEDULED: Cell<bool> = const { Cell::new(false) };
    static BUDGET: Cell<u32> = const { Cell::new(0) };
    static TICKS: Cell<u64> = const { Cell::new(0) };
    /// Calls waiting for the app's reply, woken after each tick.
    static WAITERS: RefCell<Vec<js_sys::Function>> = const { RefCell::new(Vec::new()) };
}

pub fn set_runner(runner: eframe::WebRunner) {
    RUNNER.with(|r| *r.borrow_mut() = Some(runner));
}

pub fn install(ctx: egui::Context) {
    CTX.with(|c| *c.borrow_mut() = Some(ctx));
    let Ok(channel) = web_sys::MessageChannel::new() else {
        eframe::web_sys::console::warn_1(&"PdfCraft: no MessageChannel; a hidden page answers only when shown".into());
        return;
    };
    let on_message = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(|_| tick());
    channel.port1().set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    PUMP.with(|p| *p.borrow_mut() = Some(Pump { port: channel.port2(), _receiver: channel.port1(), _on_message: on_message }));
}

/// Seconds, on the clock eframe stamps each frame's input with.
pub fn now_s() -> f64 {
    web_sys::window().and_then(|w| w.performance()).map_or(0.0, |p| p.now() / 1000.0)
}

/// The app with its context, between frames. `None` before it started, after a panic, or during a frame.
pub fn with_app<T>(f: impl FnOnce(&mut PdfCraftApp, &egui::Context) -> T) -> Option<T> {
    let runner = RUNNER.with(|r| r.borrow().clone())?;
    let ctx = CTX.with(|c| c.borrow().clone())?;
    let mut app = runner.app_mut::<PdfCraftApp>()?;
    Some(f(&mut app, &ctx))
}

/// Seconds since the last frame began (large when frames have stopped).
pub fn since_frame() -> f64 {
    CTX.with(|c| c.borrow().as_ref().map(|ctx| now_s() - ctx.input(|i| i.time))).unwrap_or(f64::INFINITY)
}

/// Asks for a run of ticks soon (a request, an open or a wake arrived).
pub fn kick() {
    CTX.with(|c| {
        if let Some(ctx) = c.borrow().as_ref() {
            ctx.request_repaint();
        }
    });
    BUDGET.with(|b| b.set(TICKS_PER_KICK));
    schedule();
}

fn schedule() {
    if SCHEDULED.with(|s| s.replace(true)) {
        return;
    }
    let posted = PUMP.with(|p| p.borrow().as_ref().is_some_and(|p| p.port.post_message(&eframe::wasm_bindgen::JsValue::NULL).is_ok()));
    if !posted {
        SCHEDULED.with(|s| s.set(false));
    }
}

/// Registers a waiting call's wake-up; it is called after the next tick.
pub fn on_tick(resolve: js_sys::Function) {
    WAITERS.with(|w| w.borrow_mut().push(resolve));
}

fn tick() {
    SCHEDULED.with(|s| s.set(false));
    TICKS.with(|t| t.set(t.get() + 1));
    if since_frame() >= FRAMES_RUNNING_S {
        let _ = with_app(|app, ctx| app.logic_without_frame(ctx));
    }
    let waiters: Vec<js_sys::Function> = WAITERS.with(|w| std::mem::take(&mut *w.borrow_mut()));
    for resolve in waiters {
        let _ = resolve.call0(&eframe::wasm_bindgen::JsValue::UNDEFINED);
    }
    let left = BUDGET.with(|b| {
        let left = b.get().saturating_sub(1);
        b.set(left);
        left
    });
    if left > 0 {
        schedule();
    }
}

/// Ticks run so far.
pub fn ticks() -> u64 {
    TICKS.with(Cell::get)
}
