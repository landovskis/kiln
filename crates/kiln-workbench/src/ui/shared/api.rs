//! The port to the workbench server: GETs that return the JSON body, and the one POST that changes something.

use std::future::Future;

/// Why a request gave no usable body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiFailure {
    /// The request never completed (server down, network).
    Unreachable,
    /// The server answered 503 "store busy".
    Busy,
    /// Any other non-success status.
    Status(u16),
    /// A success status whose body was not the expected JSON.
    Malformed,
}

impl ApiFailure {
    /// The failure for a non-success HTTP status.
    pub fn from_status(status: u16) -> ApiFailure {
        match status {
            503 => ApiFailure::Busy,
            other => ApiFailure::Status(other),
        }
    }
}

/// Access to the API. The browser implementation uses `fetch` (which is asynchronous, so
/// the port is too); tests use a fake that answers at once.
pub trait Api {
    fn get_json(&self, path: &str) -> impl Future<Output = Result<String, ApiFailure>>;

    /// The same GET with the secret presented as `Authorization: Bearer <token>` (see
    /// `bearer_header`). The token is only this call's argument: implementations must not keep it,
    /// log it or put it in the URL.
    fn get_json_with_bearer(&self, path: &str, token: &str) -> impl Future<Output = Result<String, ApiFailure>>;

    /// A POST of the JSON `body`, returning the answer's body.
    fn post_json(&self, path: &str, body: &str) -> impl Future<Output = Result<String, ApiFailure>>;
}

/// The value of the `Authorization` header that presents `token`.
pub fn bearer_header(token: &str) -> String {
    format!("Bearer {token}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bearer_header_is_the_scheme_a_space_and_the_token() {
        assert_eq!(bearer_header("abc 123"), "Bearer abc 123");
    }
}
