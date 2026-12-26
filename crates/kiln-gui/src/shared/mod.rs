//! What every screen shares: the shell, the router, polling, time and the text helper.

pub mod api;
pub mod app;
pub mod banner;
pub mod brand;
pub mod browser;
pub mod feed;
pub mod limits;
pub mod nav;
pub mod ports;
pub mod router;
pub mod rows;
pub mod runs;
pub mod shell;
pub mod strings;
pub mod text;
pub mod time;
pub mod widgets;

#[cfg(test)]
pub mod testing;
#[cfg(test)]
pub mod theme;
