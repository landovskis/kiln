//! The shared limits row (Overview): plain strings from the API's `Limits`, and its markup.

use kiln_api::{Counted, Limits, ProductLimits};
use kiln_ui::{FactItem, FactList, StatusTag};
use leptos::prelude::*;

use crate::shared::text::show;

pub const NOT_RECORDED: &str = "Not recorded yet";

#[derive(Debug, Clone, PartialEq)]
pub struct LimitsVm {
    pub products: Vec<ProductLimitsVm>,
    /// "Held", "Clear" or "Not recorded yet".
    pub merging: &'static str,
    pub merging_reason: String,
    pub heavy_builds: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProductLimitsVm {
    pub product: String,
    /// "2/5".
    pub in_flight: String,
    pub prs_awaiting: String,
}

fn ratio(c: Counted) -> String {
    format!("{}/{}", c.used, c.of)
}

pub fn limits_vm(limits: &Limits) -> LimitsVm {
    let (merging, merging_reason) = match &limits.merging {
        Some(note) => (if note.held { "Held" } else { "Clear" }, note.reason.clone()),
        None => (NOT_RECORDED, String::new()),
    };
    let product = |p: &ProductLimits| ProductLimitsVm { product: p.product.clone(), in_flight: ratio(p.in_flight), prs_awaiting: ratio(p.prs_awaiting) };
    LimitsVm {
        products: limits.products.iter().map(product).collect(),
        merging,
        merging_reason,
        heavy_builds: limits.heavy_builds.map_or_else(|| NOT_RECORDED.to_string(), ratio),
    }
}

#[component]
pub fn LimitsRow(limits: LimitsVm) -> impl IntoView {
    let reason = (!limits.merging_reason.is_empty()).then(|| view! { <span class="detail">{show(&limits.merging_reason)}</span> });
    let product = |p: ProductLimitsVm| {
        view! {
            <div class="card">
                <h3>{show(&p.product)}</h3>
                <FactList>
                    <FactItem label="In flight">
                        <span class="mono">{p.in_flight}</span>
                    </FactItem>
                    <FactItem label="PRs awaiting">
                        <span class="mono">{p.prs_awaiting}</span>
                    </FactItem>
                </FactList>
            </div>
        }
    };
    view! {
        <div class="cards">
            {limits.products.into_iter().map(product).collect_view()}
            <div class="card">
                <FactList>
                    <FactItem label="Merging">
                        <StatusTag>{limits.merging}</StatusTag>
                        " "
                        {reason}
                    </FactItem>
                    <FactItem label="Heavy builds">
                        <span class="mono">{limits.heavy_builds}</span>
                    </FactItem>
                </FactList>
            </div>
        </div>
    }
}
