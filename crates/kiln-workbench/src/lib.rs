//! The Kiln workbench: a read-only view of the coordinator's store.
//!
//! `ui` is a Leptos client-side page compiled to WebAssembly. Its layout is vertical slices: `shared` is the shell
//! (router, theme, polling, text), and each screen is a folder with its own `vm` (DOM-free, tested natively) and
//! `view` (thin Leptos functions over the view-model that decide nothing). `server` answers the browser from the
//! store, and `command` is what the `kiln-workbench` program runs. Neither of the two is in the wasm build.

#[cfg(not(target_arch = "wasm32"))]
pub mod command;
#[cfg(not(target_arch = "wasm32"))]
pub mod server;
pub mod ui;

use wasm_bindgen::prelude::wasm_bindgen;

/// Starts the page: the only entry point trunk's generated glue calls.
#[wasm_bindgen(start)]
pub fn mount() {
    ui::shared::browser::mount();
}
