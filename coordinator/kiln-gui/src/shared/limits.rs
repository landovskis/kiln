//! The shared limits row (Overview and Morning): plain strings from the API's `Limits`, and its markup.

use kiln_api::{Counted, Limits};
use leptos::prelude::*;

use crate::shared::text::show;

pub const NOT_RECORDED: &str = "Not recorded yet";

#[derive(Debug, Clone, PartialEq)]
pub struct LimitsVm {
    pub in_flight: String,
    pub prs_awaiting: String,
    /// "Held", "Clear" or "Not recorded yet".
    pub merging: &'static str,
    pub merging_reason: String,
    pub heavy_builds: String,
}

fn ratio(c: Counted) -> String {
    format!("{}/{}", c.used, c.of)
}

pub fn limits_vm(limits: &Limits) -> LimitsVm {
    let (merging, merging_reason) = match &limits.merging {
        Some(note) => (
            if note.held { "Held" } else { "Clear" },
            note.reason.clone(),
        ),
        None => (NOT_RECORDED, String::new()),
    };
    LimitsVm {
        in_flight: ratio(limits.in_flight),
        prs_awaiting: ratio(limits.prs_awaiting),
        merging,
        merging_reason,
        heavy_builds: limits
            .heavy_builds
            .map_or_else(|| NOT_RECORDED.to_string(), ratio),
    }
}

#[component]
pub fn LimitsRow(limits: LimitsVm) -> impl IntoView {
    let reason = (!limits.merging_reason.is_empty())
        .then(|| view! { <span class="detail">{show(&limits.merging_reason)}</span> });
    view! {
        <dl class="limits card">
            <dt>"In flight"</dt>
            <dd class="mono">{limits.in_flight}</dd>
            <dt>"PRs awaiting"</dt>
            <dd class="mono">{limits.prs_awaiting}</dd>
            <dt>"Merging"</dt>
            <dd>
                <span class="chip mono">{limits.merging}</span>
                {reason}
            </dd>
            <dt>"Heavy builds"</dt>
            <dd class="mono">{limits.heavy_builds}</dd>
        </dl>
    }
}
