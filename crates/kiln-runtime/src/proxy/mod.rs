//! The credential proxy's core pieces: who a request comes from, how much they have used, and whether policy lets it through.
// The proxy server (Task 7) uses all of this; until it lands nothing here is called outside the tests.
#![allow(dead_code)]

pub(crate) mod decide;
pub(crate) mod forward;
pub(crate) mod http;
pub(crate) mod registry;
pub(crate) mod tunnel;
pub(crate) mod usage;
