//! `engine.*` for The Hub's Studio: the page API's command methods over PdfCraft's automation tools
//! (`pdfcraft-automation`), run on the documents open in this window.
//!
//! The window's control channel (`ui.*`) runs registry commands by id only, so it can't read a page's
//! text, add a comment or fill a form. The automation tools can, over a [`Session`]. Each call here
//! lends the window's session to a fresh [`Automation`], runs one tool and takes the session back,
//! so edits land in the open document with the window's own undo, and the canvas redraws from the
//! changed bytes. Answered synchronously, outside any frame, so a hidden tab answers too.
//!
//! - `engine.commands`: the tools that work here (no file paths: a page has no file system), then the
//!   window's registry commands (`file.save`, `edit.undo`, …), which run through `ui.command`.
//! - `engine.execute {command, params}`: a tool by name, with `doc` defaulting to the active
//!   document; a registry id is left to the control channel ([`Routed::Channel`]).
//! - `document.inspect`: the open documents and `doc_info` of the active one.

use pdfcraft_automation::{Automation, Content, ToolDef, ToolError};
use pdfcraft_engine::{DocId, Session};
use serde_json::{Map, Value, json};

/// Argument names that read or write files. The web build has no file system: a tool that needs one
/// isn't listed, and a call that passes one is refused.
const FILE_KEYS: [&str; 9] = ["path", "paths", "out", "out_dir", "folder", "file", "files", "output", "directories"];

/// Tools that open, close or create documents by themselves, or run other tools: the window keeps a tab
/// for each document it shows, so those go through its own commands instead.
const WINDOW_ONLY: [&str; 13] = [
    "doc_open",
    "doc_close",
    "doc_create",
    "doc_create_multiple",
    "doc_combine",
    "doc_split",
    "doc_open_revision",
    "doc_batch",
    "doc_bates_multi",
    "doc_save",
    "doc_rename",
    "command_run",
    "command_batch",
];

/// What the page API does with a request.
pub enum Routed {
    /// Answered here: the protocol's `{ok, result}` or `{ok: false, error}`.
    Answered(Value),
    /// For the window's control channel, as this method and params.
    Channel(String, Value),
}

/// The window's side of a call: its session and what it knows about tabs.
pub trait Window {
    fn session(&mut self) -> &mut Session;
    /// The document of the active tab.
    fn active(&self) -> Option<DocId>;
    /// The window's registry commands (`{commands: [...]}`, as `ui.commands` lists them).
    fn registry(&self) -> Value;
    /// Shows a document a tool created as a tab of its own.
    fn adopt(&mut self, name: String, bytes: Vec<u8>) -> Result<(), String>;
}

pub fn route(window: &mut dyn Window, method: &str, params: Value) -> Routed {
    match method {
        "engine.commands" => Routed::Answered(ok(commands(window))),
        "document.inspect" => Routed::Answered(reply(inspect(window, &params))),
        "engine.execute" => {
            let command = params.get("command").and_then(Value::as_str).unwrap_or_default().to_string();
            let args = params.get("params").cloned().unwrap_or(Value::Null);
            match listed(&command) {
                Some(def) => Routed::Answered(reply(run(window, &def, args))),
                None if pdfcraft_automation::tools().iter().any(|t| t.name == command) => Routed::Answered(json!({
                    "ok": false,
                    "error": format!("{command} works on files, and PdfCraft in Studio has none. Use the window's commands instead: file.save saves the open document back to its file.")
                })),
                // A registry id (`file.save`) or anything else: the window's `ui.command` answers, unknown ids included.
                None => Routed::Channel("ui.command".into(), json!({"id": command, "params": args})),
            }
        }
        // Hosts ask `{data: true}` for an inline PNG; this build's screenshot inlines one whenever `path` is left out
        // (as `base64`) and refuses fields it doesn't know.
        "ui.screenshot" => {
            let mut params = params;
            if let Some(p) = params.as_object_mut() {
                p.remove("data");
            }
            Routed::Channel(method.into(), params)
        }
        other => Routed::Channel(other.into(), params),
    }
}

/// A screenshot while the page draws no frames (a hidden Studio tab): the window has nothing to capture, so
/// this is page 1 of the active document, rendered by the automation tools, with a note saying so.
pub fn page_look(window: &mut dyn Window) -> Value {
    let Some(id) = window.active() else {
        return json!({"ok": false, "error": "PdfCraft draws nothing while its Studio tab is hidden and has no document open. Show the tab to take a screenshot."});
    };
    let rendered = lend(window.session(), |a| a.call("page_render", &json!({"doc": id.0, "page": 1, "dpi": 96})));
    match rendered.map(content) {
        Ok(Value::Object(mut image)) if image.contains_key("pngBase64") => {
            image.insert(
                "note".into(),
                json!("PdfCraft draws no frames while its Studio tab is hidden, so this is page 1 of the active document, not the window. Render another page with page_render."),
            );
            ok(Value::Object(image))
        }
        Ok(Value::Array(parts)) => match parts.into_iter().find(|p| p.get("pngBase64").is_some()) {
            Some(mut image) => {
                image["note"] = json!("PdfCraft draws no frames while its Studio tab is hidden, so this is page 1 of the active document, not the window. The render has warnings: call page_render to see them.");
                ok(image)
            }
            None => json!({"ok": false, "error": "page_render returned no image"}),
        },
        Ok(_) => json!({"ok": false, "error": "page_render returned no image"}),
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    }
}

fn ok(result: Value) -> Value {
    json!({"ok": true, "result": result})
}

fn reply(result: Result<Value, String>) -> Value {
    match result {
        Ok(result) => ok(result),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

fn properties(def: &ToolDef) -> Option<&Map<String, Value>> {
    def.input_schema.get("properties").and_then(Value::as_object)
}

fn required(def: &ToolDef) -> impl Iterator<Item = &str> {
    def.input_schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

/// A tool that works in the window: it changes no tab and needs no file.
fn usable(def: &ToolDef) -> bool {
    !WINDOW_ONLY.contains(&def.name) && !required(def).any(|key| FILE_KEYS.contains(&key))
}

fn listed(name: &str) -> Option<ToolDef> {
    pdfcraft_automation::tools().into_iter().find(|t| t.name == name && usable(t))
}

/// The tools first, each with its parameters (`doc` may be left out), then the window's commands.
fn commands(window: &dyn Window) -> Value {
    let mut list: Vec<Value> = pdfcraft_automation::tools()
        .iter()
        .filter(|def| usable(def))
        .map(|def| {
            let mut params = properties(def).cloned().unwrap_or_default();
            params.remove("doc");
            for key in FILE_KEYS {
                params.remove(key);
            }
            let required: Vec<&str> = required(def).filter(|key| *key != "doc").collect();
            json!({
                "id": def.name,
                "label": def.title,
                "menu": "Document",
                "description": def.description,
                "params": {"properties": params, "required": required},
                "readOnly": def.read_only,
            })
        })
        .collect();
    if let Some(registry) = window.registry().get("commands").and_then(Value::as_array) {
        list.extend(registry.iter().cloned());
    }
    json!({"commands": list})
}

fn active(window: &dyn Window) -> Result<DocId, String> {
    window.active().ok_or_else(|| "No document is open in PdfCraft. Open a PDF first (studio_open_app with its path).".to_string())
}

/// Runs `def` on the window's session, with `doc` set to the active document when left out.
fn run(window: &mut dyn Window, def: &ToolDef, args: Value) -> Result<Value, String> {
    let mut args = match args {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => return Err(format!("{}: params must be an object", def.name)),
    };
    if let Some(key) = FILE_KEYS.iter().find(|key| args.contains_key(**key)) {
        return Err(format!("{}: PdfCraft in Studio has no file system, so leave out {key}. Save the open document with file.save.", def.name));
    }
    if properties(def).is_some_and(|p| p.contains_key("doc")) && !args.contains_key("doc") {
        args.insert("doc".into(), json!(active(window)?.0));
    }
    let before: Vec<DocId> = window.session().docs().iter().map(|d| d.id).collect();
    let out = lend(window.session(), |automation| automation.call(def.name, &Value::Object(args)));
    adopt_new(window, &before)?;
    out.map(content).map_err(|e| match e {
        ToolError::InvalidArgs(m) => format!("{}: {m}", def.name),
        other => other.to_string(),
    })
}

/// Runs `f` on an [`Automation`] that holds the window's session for the call.
fn lend<T>(session: &mut Session, f: impl FnOnce(&mut Automation) -> T) -> T {
    let mut automation = Automation::new();
    std::mem::swap(automation.session_mut(), session);
    let out = f(&mut automation);
    std::mem::swap(automation.session_mut(), session);
    out
}

/// A tool that made a document without a file (an `out` left out) leaves it in the session with no tab:
/// it moves to a tab of its own, as an unsaved document.
fn adopt_new(window: &mut dyn Window, before: &[DocId]) -> Result<(), String> {
    let made: Vec<(DocId, String, Vec<u8>)> = window
        .session()
        .docs()
        .iter()
        .filter(|d| !before.contains(&d.id))
        .map(|d| {
            let name = d.path.as_deref().and_then(|p| p.rsplit(['/', '\\']).next()).filter(|n| !n.trim().is_empty());
            (d.id, name.unwrap_or("Untitled.pdf").to_string(), d.bytes.to_vec())
        })
        .collect();
    for (id, name, bytes) in made {
        window.session().close(id);
        let name = if name.to_lowercase().ends_with(".pdf") { name } else { format!("{name}.pdf") };
        window.adopt(name, bytes)?;
    }
    Ok(())
}

/// One result: the JSON as it is, a PNG as base64 the Hub shows as an image.
fn content(parts: Vec<Content>) -> Value {
    let mut values: Vec<Value> = parts
        .into_iter()
        .map(|part| match part {
            Content::Json(value) => value,
            Content::Png { data, width, height } => json!({"pngBase64": base64(&data), "width": width, "height": height}),
        })
        .collect();
    if values.len() == 1 { values.remove(0) } else { Value::Array(values) }
}

fn inspect(window: &mut dyn Window, params: &Value) -> Result<Value, String> {
    let documents = lend(window.session(), |a| a.call("doc_list", &json!({}))).map(content).map_err(|e| e.to_string())?;
    let Some(id) = window.active() else {
        return Ok(json!({"active": null, "documents": documents["documents"].clone()}));
    };
    let mut args = params.as_object().cloned().unwrap_or_default();
    args.insert("doc".into(), json!(id.0));
    let info = lend(window.session(), |a| a.call("doc_info", &Value::Object(args))).map(content).map_err(|e| e.to_string())?;
    Ok(json!({"active": id.0, "documents": documents["documents"].clone(), "document": info}))
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    struct Fake {
        session: Session,
        active: Option<DocId>,
        adopted: Vec<String>,
    }

    impl Window for Fake {
        fn session(&mut self) -> &mut Session {
            &mut self.session
        }
        fn active(&self) -> Option<DocId> {
            self.active
        }
        fn registry(&self) -> Value {
            json!({"commands": [{"id": "file.save", "label": "Save"}]})
        }
        fn adopt(&mut self, name: String, _bytes: Vec<u8>) -> Result<(), String> {
            self.adopted.push(name);
            Ok(())
        }
    }

    fn window_with_blank_page() -> Fake {
        let mut session = Session::new();
        let bytes = session.create_blank(200.0, 300.0, 1).unwrap();
        let id = session.open_new("a.pdf", bytes).unwrap();
        Fake { session, active: Some(id), adopted: Vec::new() }
    }

    fn answered(routed: Routed) -> Value {
        match routed {
            Routed::Answered(v) => v,
            Routed::Channel(m, _) => panic!("went to the channel as {m}"),
        }
    }

    #[test]
    fn commands_list_tools_without_file_tools_then_the_window_commands() {
        let mut w = window_with_blank_page();
        let list = answered(route(&mut w, "engine.commands", json!({})));
        let ids: Vec<&str> = list["result"]["commands"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
        for id in ["text_extract", "comment_add", "form_fill", "edit_undo", "file.save"] {
            assert!(ids.contains(&id), "{id} listed");
        }
        for id in ["doc_open", "doc_save", "doc_combine"] {
            assert!(!ids.contains(&id), "{id} not listed");
        }
    }

    #[test]
    fn a_registry_id_goes_to_ui_command() {
        let mut w = window_with_blank_page();
        match route(&mut w, "engine.execute", json!({"command": "file.save"})) {
            Routed::Channel(method, params) => assert_eq!((method.as_str(), &params["id"]), ("ui.command", &json!("file.save"))),
            Routed::Answered(v) => panic!("answered {v}"),
        }
    }

    #[test]
    fn a_tool_runs_on_the_active_document_and_edits_it() {
        let mut w = window_with_blank_page();
        let id = w.active.unwrap();
        let before = w.session.get(id).unwrap().bytes.clone();
        let added = answered(route(
            &mut w,
            "engine.execute",
            json!({"command": "comment_add", "params": {"page": 1, "type": "note", "at": [20, 20], "contents": "Checked"}}),
        ));
        assert_eq!(added["ok"], json!(true), "{added}");
        assert!(!std::sync::Arc::ptr_eq(&before, &w.session.get(id).unwrap().bytes), "the window's document changed");
        let listed = answered(route(&mut w, "engine.execute", json!({"command": "comment_list"})));
        assert!(listed.to_string().contains("Checked"), "{listed}");
    }

    #[test]
    fn a_screenshot_leaves_out_data() {
        let mut w = window_with_blank_page();
        match route(&mut w, "ui.screenshot", json!({"data": true, "region": [0, 0, 10, 10]})) {
            Routed::Channel(method, params) => assert_eq!((method.as_str(), params), ("ui.screenshot", json!({"region": [0, 0, 10, 10]}))),
            Routed::Answered(v) => panic!("answered {v}"),
        }
    }

    #[test]
    fn a_hidden_look_renders_page_one() {
        let mut w = window_with_blank_page();
        let look = page_look(&mut w);
        assert_eq!(look["ok"], json!(true), "{look}");
        assert!(look["result"]["pngBase64"].as_str().is_some_and(|png| png.starts_with("iVBOR")), "{look}");
        assert!(look["result"]["note"].as_str().unwrap().contains("hidden"));
    }

    #[test]
    fn a_file_argument_is_refused() {
        let mut w = window_with_blank_page();
        let refused = answered(route(&mut w, "engine.execute", json!({"command": "page_render", "params": {"page": 1, "path": "x.png"}})));
        assert_eq!(refused["ok"], json!(false));
        assert!(refused["error"].as_str().unwrap().contains("no file system"));
    }

    #[test]
    fn inspect_reports_the_active_document() {
        let mut w = window_with_blank_page();
        let inspected = answered(route(&mut w, "document.inspect", json!({})));
        assert_eq!(inspected["result"]["active"], json!(w.active.unwrap().0));
        assert!(inspected["result"]["document"].is_object());
    }
}
