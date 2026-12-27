//! What a model station's run came to.

use crate::task::Stop;

/// What a station run came to. `Bad` is a reply that failed its validator (the runner words it `invalid result: ...` or `no
/// structured result`). `Failed` says nothing about the issue (no sandbox, Claude's own error): nothing is written. `Wasted`
/// is a run in which Claude worked and nothing usable came out (a timeout, refused or unreadable commits). `Stop` ends the
/// pass (sign-in, limit).
///
/// What a loop does with `Bad` and `Wasted` is its own: the implement loop asks once more after a `Bad` reply and then hands
/// the issue back, and hands it back after several `Wasted` in a row; intake, plan and ideate treat both as `Failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply<T> {
    Done(T),
    Bad(String),
    Failed(String),
    Wasted(String),
    Stop(Stop),
}
