//! The browser glue: `fetch`, the clock, page visibility, the poll timer and the hash listener.
//!
//! No decisions live here. What a result means is `Feed::apply`'s; when a tick fetches is
//! `Schedule`'s; which screen a hash is, is `Route::parse`'s. This file only connects them to the
//! browser and is exercised by loading the page, not by host tests.

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use send_wrapper::SendWrapper;
use serde::de::DeserializeOwned;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{AbortController, Blob, BlobPropertyBag, Headers, Request, RequestCache, RequestInit, Response, Url, VisibilityState};

use crate::ui::shared::api::{Api, ApiFailure, bearer_header};
use crate::ui::shared::brand::stylesheet;
use crate::ui::shared::feed::{FETCH_TIMEOUT_SECS, Feed, POLL_SECS, Schedule, Ticket};
use crate::ui::shared::ports::{Clock, Visibility};
use crate::ui::shared::router::Route;

/// Starts the page.
pub fn mount() {
    install_brand_style();
    leptos::mount::mount_to_body(crate::ui::shared::app::App);
}

/// The Kiln brand of the design system: its stylesheet in a `<style>` of the page and `data-brand` on `<html>`,
/// which scope the tokens and rules (`shared::brand`).
fn install_brand_style() {
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let (Some(root), Ok(style)) = (document.document_element(), document.create_element("style")) else {
        return;
    };
    style.set_text_content(Some(&stylesheet(font_url)));
    let _ = root.set_attribute("data-brand", "kiln");
    let _ = root.append_child(&style);
}

/// An address for a font file the bundle carries. It lives as long as the page does.
fn font_url(_name: &str, bytes: &[u8]) -> Option<String> {
    let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes));
    let kind = BlobPropertyBag::new();
    kind.set_type("font/woff2");
    let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &kind).ok()?;
    Url::create_object_url_with_blob(&blob).ok()
}

/// `fetch` against the page's own origin; never caches.
pub struct BrowserApi;

impl Api for BrowserApi {
    async fn get_json(&self, path: &str) -> Result<String, ApiFailure> {
        fetch_text("GET", path, None, None).await
    }

    async fn get_json_with_bearer(&self, path: &str, token: &str) -> Result<String, ApiFailure> {
        fetch_text("GET", path, Some(token), None).await
    }

    async fn post_json(&self, path: &str, body: &str) -> Result<String, ApiFailure> {
        fetch_text("POST", path, None, Some(body)).await
    }
}

/// An abort timer for one request: cancelled when dropped, so a request that settles in time is
/// never aborted afterwards.
struct AbortTimer {
    window: web_sys::Window,
    handle: i32,
    _callback: Closure<dyn FnMut()>,
}

impl AbortTimer {
    fn start(window: &web_sys::Window, controller: AbortController) -> Result<AbortTimer, ApiFailure> {
        let callback = Closure::<dyn FnMut()>::new(move || controller.abort());
        let handle = window
            .set_timeout_with_callback_and_timeout_and_arguments_0(callback.as_ref().unchecked_ref(), (FETCH_TIMEOUT_SECS * 1000) as i32)
            .map_err(|_| ApiFailure::Unreachable)?;
        Ok(AbortTimer { window: window.clone(), handle, _callback: callback })
    }
}

impl Drop for AbortTimer {
    fn drop(&mut self) {
        self.window.clear_timeout_with_handle(self.handle);
    }
}

/// One request; a secret goes only in the `Authorization` request header, never in the URL. A `body` is sent as JSON; the
/// browser adds `Origin` itself. The request
/// (including reading the body) is aborted after `FETCH_TIMEOUT_SECS`; an abort is `Unreachable`.
async fn fetch_text(method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> Result<String, ApiFailure> {
    let window = web_sys::window().ok_or(ApiFailure::Unreachable)?;
    let controller = AbortController::new().map_err(|_| ApiFailure::Unreachable)?;
    let init = RequestInit::new();
    init.set_method(method);
    init.set_cache(RequestCache::NoStore);
    init.set_signal(Some(&controller.signal()));
    let headers = Headers::new().map_err(|_| ApiFailure::Unreachable)?;
    if let Some(token) = token {
        headers.set("Authorization", &bearer_header(token)).map_err(|_| ApiFailure::Unreachable)?;
    }
    if let Some(body) = body {
        headers.set("Content-Type", "application/json").map_err(|_| ApiFailure::Unreachable)?;
        init.set_body(&JsValue::from_str(body));
    }
    init.set_headers(&headers);
    let request = Request::new_with_str_and_init(path, &init).map_err(|_| ApiFailure::Unreachable)?;
    let _timer = AbortTimer::start(&window, controller)?;
    let response = JsFuture::from(window.fetch_with_request(&request)).await.map_err(|_| ApiFailure::Unreachable)?;
    let response: Response = response.dyn_into().map_err(|_| ApiFailure::Malformed)?;
    if !response.ok() {
        return Err(ApiFailure::from_status(response.status()));
    }
    let body = JsFuture::from(response.text().map_err(|_| ApiFailure::Malformed)?).await.map_err(|_| ApiFailure::Unreachable)?;
    body.as_string().ok_or(ApiFailure::Malformed)
}

pub struct BrowserClock;

impl Clock for BrowserClock {
    fn now_secs(&self) -> i64 {
        (js_sys::Date::now() / 1000.0).floor() as i64
    }
}

pub struct BrowserPage;

impl Visibility for BrowserPage {
    fn is_visible(&self) -> bool {
        web_sys::window().and_then(|w| w.document()).is_some_and(|d| d.visibility_state() == VisibilityState::Visible)
    }
}

/// The current route, kept in step with `location.hash`.
pub fn use_route() -> RwSignal<Route> {
    let window = web_sys::window().expect("a browser window");
    let read = {
        let window = window.clone();
        move || Route::parse(&window.location().hash().unwrap_or_default())
    };
    let route = RwSignal::new(read());
    let on_change = Closure::<dyn FnMut()>::new(move || route.set(read()));
    let _ = window.add_event_listener_with_callback("hashchange", on_change.as_ref().unchecked_ref());
    // The listener lives as long as the page does.
    on_change.forget();
    route
}

/// Polls `path` every `POLL_SECS` while the page is visible, and at once when it becomes visible.
/// The timer and listener stop when the calling screen is torn down.
pub fn use_feed<T>(path: impl Into<String>) -> RwSignal<Feed<T>>
where
    T: DeserializeOwned + Send + Sync + 'static,
{
    use_feed_with_refresh(path).0
}

/// `use_feed`, and a function that fetches at once, for a screen that has just changed something.
pub fn use_feed_with_refresh<T>(path: impl Into<String>) -> (RwSignal<Feed<T>>, impl Fn() + Clone)
where
    T: DeserializeOwned + Send + Sync + 'static,
{
    let path: String = path.into();
    let feed = RwSignal::new(Feed::<T>::default());
    let schedule = Rc::new(RefCell::new(Schedule::default()));

    let fetch = {
        let schedule = schedule.clone();
        Rc::new(move |ticket: Ticket| {
            let schedule = schedule.clone();
            let path = path.clone();
            spawn_local(async move {
                let body = BrowserApi.get_json(&path).await;
                // An abandoned fetch answering late is ignored. The screen may also have gone while the
                // request ran: then there is nowhere to put it.
                if schedule.borrow_mut().finished(ticket) {
                    let _ = feed.try_update(|f| f.apply(body, BrowserClock.now_secs()));
                }
            });
        })
    };

    let first = schedule.borrow_mut().on_visible(&BrowserPage, BrowserClock.now_secs());
    if let Some(ticket) = first {
        fetch(ticket);
    }

    let window = web_sys::window().expect("a browser window");
    let tick = {
        let (schedule, fetch) = (schedule.clone(), fetch.clone());
        Closure::<dyn FnMut()>::new(move || {
            let now = BrowserClock.now_secs();
            // The page goes stale by itself when polls stop succeeding.
            if feed.try_with_untracked(|f| f.is_aged_at(now) != f.aged()).unwrap_or(false) {
                let _ = feed.try_update(|f| f.age(now));
            }
            let started = schedule.borrow_mut().on_tick(&BrowserPage, now);
            if let Some(ticket) = started {
                fetch(ticket);
            }
        })
    };
    let interval = window.set_interval_with_callback_and_timeout_and_arguments_0(tick.as_ref().unchecked_ref(), (POLL_SECS * 1000) as i32).expect("a timer");

    let document = window.document().expect("a document");
    let refresh = {
        let (schedule, fetch) = (schedule.clone(), fetch.clone());
        move || {
            let ticket = schedule.borrow_mut().refresh(BrowserClock.now_secs());
            fetch(ticket);
        }
    };
    let visible_again = {
        let (schedule, fetch) = (schedule, fetch);
        Closure::<dyn FnMut()>::new(move || {
            let started = schedule.borrow_mut().on_visible(&BrowserPage, BrowserClock.now_secs());
            if let Some(ticket) = started {
                fetch(ticket);
            }
        })
    };
    let _ = document.add_event_listener_with_callback("visibilitychange", visible_again.as_ref().unchecked_ref());

    let held = SendWrapper::new((window, document, interval, tick, visible_again));
    on_cleanup(move || {
        let (window, document, interval, tick, visible_again) = held.take();
        window.clear_interval_with_handle(interval);
        let _ = document.remove_event_listener_with_callback("visibilitychange", visible_again.as_ref().unchecked_ref());
        drop(tick);
    });

    (feed, refresh)
}
