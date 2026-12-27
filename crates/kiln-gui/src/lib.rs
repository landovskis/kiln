//! The Kiln GUI: a Leptos client-side page compiled to WebAssembly.
//!
//! Layout (vertical slices): `shared` is the shell (router, theme, polling, text), and each screen
//! is a folder (`overview`, later `line`, `issue`, ...) with its own `vm` (DOM-free, tested natively)
//! and `view` (thin Leptos functions over the view-model that decide nothing).

pub mod activity;
pub mod attention;
pub mod issue;

pub mod health;
pub mod pipeline;
pub mod run;

pub mod overview;
pub mod shared;

use wasm_bindgen::prelude::wasm_bindgen;

/// Starts the page: the only entry point trunk's generated glue calls.
#[wasm_bindgen(start)]
pub fn mount() {
    shared::browser::mount();
}
