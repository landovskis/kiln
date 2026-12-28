//! The implement loop: the pass, its stations on the host, the import of their commits and the evidence.

pub(crate) mod accept;
pub(crate) mod accept_record;
pub(crate) mod accept_verdict;
pub(crate) mod answers;
pub(crate) mod cmd;
pub(crate) mod code_answers;
pub(crate) mod evidence;
pub(crate) mod evidence_app;
pub(crate) mod gh;
pub(crate) mod hooks;
pub(crate) mod import;
pub(crate) mod import_check;
pub(crate) mod import_modes;
#[cfg(test)]
mod import_properties;
pub(crate) mod import_rules;
pub(crate) mod pass;
pub(crate) mod pr_text;
pub(crate) mod real;
pub(crate) mod rules;
pub(crate) mod rust_text;
pub(crate) mod starlark_text;
pub(crate) mod text;
pub(crate) mod workspace;
