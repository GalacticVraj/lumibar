//! The new Settings board: one page that holds every LumiBar setting plus the daily
//! hub (Today, Laptop, Abilities, Look & feel, System). The page is
//! `assets/board/index.html`, served on 127.0.0.1 by `api` (token-protected) and shown
//! in a window by `host`, which opens it when the island is clicked.
//! Interfaces between the parts: `docs/board-contract.md`.

pub mod api;
pub mod host;

pub fn create() -> Box<dyn super::Plugin> {
    host::create()
}
