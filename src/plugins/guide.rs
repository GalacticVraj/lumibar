//! The LumiBar guide: every feature, shortcut, command and setting on one searchable page,
//! built into the app (`guide.html`), plus your own snippets / prompts and your settings as
//! they are right now. Saved as "LumiBar Guide.html" next to LumiBar.exe and in the data folder
//! (refreshed at every start); Win+Space → "guide" refreshes and opens it. The release package
//! (build.ps1 package) ships the plain page too.

use serde_json::Value;

const PAGE: &str = include_str!("guide.html");

/// Settings that are private or not useful to read (secret calendar links, saved places…).
const HIDDEN: [&str; 8] = ["calendars", "places", "workspaces", "pinned", "first_run_done", "corners", "seen_version", "use_for"];

/// The page with `snippets` and `settings` (JSON) filled in, safe inside a <script>.
fn page(snippets: &Value, settings: &Value) -> String {
    let mut s = settings.clone();
    if let Some(o) = s.as_object_mut() {
        o.retain(|k, _| !HIDDEN.contains(&k.as_str()));
    }
    // The Store edition has no Windows tune-up and leaves File Explorer alone.
    let text = if crate::install::store() {
        let kept: Vec<&str> = PAGE.lines().filter(|l| !l.trim_start().starts_with("[\"tune\",")).collect();
        kept.join("\n").replace(", › Productivity › Replace File Explorer", "")
    } else {
        PAGE.to_string()
    };
    let js = |v: &Value| v.to_string().replace("</", "<\\/");
    text.replacen("/*SNIPPETS*/[]", &js(snippets), 1).replacen("/*SETTINGS*/{}", &js(&s), 1)
}

const FILE: &str = "LumiBar Guide.html";

/// Write the guide into the data folder (with today's snippets and settings) and, plain, next to
/// LumiBar.exe, so it can be opened from either folder too. Returns the data-folder copy.
pub fn write() -> Option<std::path::PathBuf> {
    let dir = crate::install::data_root("APPDATA").map(std::path::PathBuf::from).unwrap_or_default().join(crate::DATA_DIR);
    let snippets = std::fs::read_to_string(dir.join("snippets.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Array(Vec::new()));
    let settings = serde_json::to_value(crate::theme::settings()).unwrap_or(Value::Null);
    let html = page(&snippets, &settings);
    if let Some(app_dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
        // Without your snippets and settings: this folder gets copied to other people.
        let _ = std::fs::write(app_dir.join(FILE), page(&Value::Array(Vec::new()), &Value::Object(Default::default())));
    }
    let path = dir.join(FILE);
    let _ = std::fs::remove_file(dir.join("guide.html")); // the old name
    std::fs::write(&path, &html).ok().map(|_| path)
}

pub fn open() {
    if let Some(path) = write() {
        crate::apps::launch(&path.to_string_lossy());
    }
}

/// Keeps the saved copies fresh: written once at every start.
struct Guide;

impl super::Plugin for Guide {
    fn name(&self) -> &'static str {
        "guide"
    }
    fn init(&mut self) {
        let _ = write();
    }
}

pub fn create() -> Box<dyn super::Plugin> {
    Box::new(Guide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_lists_the_meeting_keys() {
        // The meeting-keys card and the guide must agree on the shortcuts.
        for k in ["Right Alt|Right Alt", "Shift|Shift", "Ctrl+Shift+Space"] {
            assert!(PAGE.contains(k), "{k}");
        }
        assert!(PAGE.contains("<title>LumiBar Guide</title>"));
    }

    #[test]
    fn fills_snippets_and_settings_safely() {
        let snippets = serde_json::json!([{ "trigger": ";p", "text": "close </script> tag" }]);
        let settings = serde_json::json!({ "eye_breaks": true, "calendars": ["https://secret.ics"] });
        let p = page(&snippets, &settings);
        assert!(p.contains(r#"var SNIP = [{"#));
        assert!(p.contains(r#"close <\/script> tag"#)); // can't end the page's script early
        assert!(p.contains(r#""eye_breaks":true"#));
        assert!(!p.contains("secret.ics")); // calendar links are secrets
        let plain = page(&Value::Array(Vec::new()), &Value::Object(Default::default()));
        assert!(plain.contains("var SNIP = []") && plain.contains("var MINE = {}"));
    }
}
