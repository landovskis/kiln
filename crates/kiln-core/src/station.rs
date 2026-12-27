//! What a model station's run came to.

use crate::task::Stop;

/// What a station run came to. `Bad` is a reply that failed its validator (the runner words it `invalid result: ...` or `no
/// structured result`): asked once more, then handed back. `Failed` says nothing about the issue (no sandbox, Claude's own
/// error): nothing is written. `Wasted` is a run in which Claude worked and nothing usable came out (a timeout, refused or
/// unreadable commits): several in a row hand the issue back. `Stop` ends the pass (sign-in, limit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply<T> {
    Done(T),
    Bad(String),
    Failed(String),
    Wasted(String),
    Stop(Stop),
}
