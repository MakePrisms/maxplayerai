//! `skill_show` (docs/specs/versioned-docs.md §3.6): the docs of the installed version, for an agent
//! that has this server but no shell. The CLI twin is `maxplayer skill show`.
//!
//! It answers from the compiled-in pages in this process: no daemon, network, wallet or key. Its
//! errors are results it returns itself, so they skip `live_tool_error`: a mistyped page name is
//! nothing to keep for a report, and must not ask the relay about maintenance because the name
//! happens to contain a word like "relay".

use serde_json::{Value, json};

use crate::skill::{SHOW_TOOL, pages};

pub(super) fn tool() -> Value {
    json!({
        "name": SHOW_TOOL,
        "description": "Read the Maxplayer docs of the installed version: how to set up, buy, sell, run teams and swarms, and debug. Start with name overview. Without a name it lists the pages. A link in a page to another page (/.well-known/skills/<dir>/skill.md) works as the name. Same as `maxplayer skill show <name>`.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Page name, e.g. overview, buyer-operate or debug-buying, or a link to a page. Omit it to list the pages." }
            },
            "additionalProperties": false
        }
    })
}

pub(super) fn call(arguments: &Value) -> Value {
    match answer(arguments) {
        Ok(text) => result(&text, false),
        Err(message) => {
            let names: Vec<_> = pages::all().iter().map(pages::Page::short_name).collect();
            result(
                &format!("{SHOW_TOOL}: {message}\nPages: {}", names.join(", ")),
                true,
            )
        }
    }
}

fn answer(arguments: &Value) -> Result<String, String> {
    if !arguments.is_null() && !arguments.is_object() {
        return Err("arguments must be an object".to_owned());
    }
    if let Some(unknown) = arguments
        .as_object()
        .and_then(|map| map.keys().find(|key| *key != "name"))
    {
        return Err(format!("unknown argument {unknown}"));
    }
    match arguments.get("name") {
        None | Some(Value::Null) => Ok(list()),
        Some(Value::String(name)) => pages::find(name)
            .map(|page| page.text.to_owned())
            .ok_or_else(|| format!("no page {name:?} in this maxplayer")),
        Some(_) => Err("name must be a string".to_owned()),
    }
}

fn list() -> String {
    let mut text = format!(
        "Docs of maxplayer {}. Call {SHOW_TOOL} with one of these names; start with overview.\n",
        maxplayer_core::version()
    );
    for page in pages::all() {
        text.push_str(&format!(
            "\n{}\n    {}\n",
            page.short_name(),
            page.description
        ));
    }
    text
}

/// Text only: a copy in `structuredContent` would send a 50 KB page twice.
fn result(text: &str, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}
