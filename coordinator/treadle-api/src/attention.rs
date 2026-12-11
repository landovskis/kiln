//! What needs a person: decide, check, or nothing.

use serde::{Deserialize, Serialize};

use crate::Fresh;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attention {
    pub fresh: Fresh,
    pub decide: Vec<AttentionRow>,
    pub check: Vec<AttentionRow>,
    pub no_action: Vec<AttentionRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionRow {
    pub key: Option<String>,
    pub title: String,
    pub detail: String,
    pub link: Link,
}

/// A link inside the app; `href` is a hash route such as `#/issue/CLM-904`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub label: String,
    pub href: String,
}
