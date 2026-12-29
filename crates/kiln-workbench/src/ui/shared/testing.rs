//! Helpers for the tests: draw a view to HTML on the host and read it, plus fakes for the ports.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use leptos::prelude::*;
use leptos::tachys::view::RenderHtml;

use crate::ui::shared::api::{Api, ApiFailure, bearer_header};
use crate::ui::shared::ports::{Clock, Visibility};

/// A view drawn to an HTML string.
pub fn html(view: impl FnOnce() -> AnyView) -> String {
    let owner = Owner::new();
    owner.set();
    view().to_html()
}

/// The opening tags of every element `name` in `h`, in order.
pub fn tags<'a>(h: &'a str, name: &str) -> Vec<&'a str> {
    h.match_indices(&format!("<{name}"))
        .map(|(at, open)| (at, at + open.len()))
        .filter(|(_, end)| h[*end..].starts_with([' ', '>', '/']))
        .map(|(at, _)| &h[at..=at + h[at..].find('>').unwrap()])
        .collect()
}

/// The value of attribute `name` of an opening tag.
pub fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let open = format!(" {name}=\"");
    let from = tag.find(&open)? + open.len();
    Some(&tag[from..from + tag[from..].find('"').unwrap()])
}

/// What `h` says once its tags are taken out.
pub fn said(h: &str) -> String {
    h.split('<').map(|part| part.split_once('>').map_or(part, |(_, text)| text)).collect::<String>().trim().to_string()
}

/// Runs a future that never waits (every fake answers at once).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut future = pin!(future);
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("a fake future was not ready"),
    }
}

/// An `Api` that answers from a queue and remembers the paths asked.
#[derive(Default)]
pub struct FakeApi {
    pub answers: RefCell<VecDeque<Result<String, ApiFailure>>>,
    pub asked: RefCell<Vec<String>>,
    /// Test only: the path and the `Authorization` value of each bearer call, in order.
    pub bearer_calls: RefCell<Vec<(String, String)>>,
    /// Test only: the path and body of each POST, in order.
    pub posted: RefCell<Vec<(String, String)>>,
    /// Test only: what happened, in order ("request sent", plus whatever a test pushes).
    pub events: RefCell<Vec<String>>,
    /// While true a bearer call does not answer (its future stays pending).
    pub hold: Rc<Cell<bool>>,
}

impl Api for FakeApi {
    fn post_json(&self, path: &str, body: &str) -> impl Future<Output = Result<String, ApiFailure>> {
        self.posted.borrow_mut().push((path.to_string(), body.to_string()));
        let answer = self.answers.borrow_mut().pop_front().unwrap_or(Err(ApiFailure::Unreachable));
        std::future::ready(answer)
    }

    fn get_json(&self, path: &str) -> impl Future<Output = Result<String, ApiFailure>> {
        self.asked.borrow_mut().push(path.to_string());
        let answer = self.answers.borrow_mut().pop_front().unwrap_or(Err(ApiFailure::Unreachable));
        std::future::ready(answer)
    }

    fn get_json_with_bearer(&self, path: &str, token: &str) -> impl Future<Output = Result<String, ApiFailure>> {
        self.asked.borrow_mut().push(path.to_string());
        self.bearer_calls.borrow_mut().push((path.to_string(), bearer_header(token)));
        self.events.borrow_mut().push("request sent".to_string());
        let mut answer = Some(self.answers.borrow_mut().pop_front().unwrap_or(Err(ApiFailure::Unreachable)));
        let hold = self.hold.clone();
        std::future::poll_fn(move |_| if hold.get() { Poll::Pending } else { Poll::Ready(answer.take().expect("polled after it answered")) })
    }
}

/// A page that is, or is not, on screen.
pub struct FakePage(pub bool);

impl Visibility for FakePage {
    fn is_visible(&self) -> bool {
        self.0
    }
}

/// A clock that stands still.
pub struct FakeClock(pub i64);

impl Clock for FakeClock {
    fn now_secs(&self) -> i64 {
        self.0
    }
}
