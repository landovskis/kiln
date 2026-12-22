//! The credential proxy (`kiln-runtime proxy`): who a request comes from, how much they have used, whether policy lets
//! it through, the registry tunnel, the provider forwarder, and the admin API the daemon drives it with.

pub(crate) mod admin;
pub(crate) mod client;
pub(crate) mod decide;
pub(crate) mod forward;
pub(crate) mod http;
pub(crate) mod registry;
pub(crate) mod server;
pub(crate) mod tunnel;
pub(crate) mod usage;

/// The commit this binary was built from (see `build.rs`). The proxy reports it on `GET /health`, its image is tagged
/// with it, and the daemon expects a proxy of its own commit.
pub(crate) const PROXY_VERSION: &str = env!("KILN_PROXY_VERSION");

/// The ports the proxy serves the sandboxes on unless told otherwise: the registry tunnel and the provider forwarder. The
/// sandboxes reach them as `kiln-proxy:<port>` on their work item's network.
pub(crate) const DEFAULT_TUNNEL_PORT: u16 = 3128;
pub(crate) const DEFAULT_PROVIDER_PORT: u16 = 3129;
