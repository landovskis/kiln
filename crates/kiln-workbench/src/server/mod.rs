//! The Kiln workbench server: reads the coordinator store and answers the browser.

pub mod catalog;
pub mod daemon;
pub mod hidden;
pub mod http;
pub mod judging;
pub mod reader;
pub mod router;
pub mod runs;
pub mod serve;
pub mod static_files;
#[cfg(any(test, feature = "test-support"))]
pub mod testdb;
pub mod views;
