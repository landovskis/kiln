//! The Kiln workbench server: answers the browser from the coordinator store. It writes `project_pauses` there and nothing
//! else, bar rolling back the journal a killed writer left (`reader::Reader`).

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
pub mod writer;
