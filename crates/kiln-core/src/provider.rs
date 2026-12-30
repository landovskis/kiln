//! The provider interface the workflow compiles against, and the check that a
//! provider may serve a station. Running a station is phase 2; this only
//! declares what an adapter must answer.

use std::collections::BTreeSet;

/// What a provider's adapter can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    /// Runs without a person at the keyboard.
    Unattended,
    /// Signs in safely inside the isolation rules.
    SafeSignIn,
    /// Permissions can be enforced, not only requested.
    EnforceablePermissions,
    /// Failures can be detected, never trusting the exit status alone.
    DetectableFailures,
    /// A guard refuses guarded edits.
    Guard,
    /// Optional: results follow a schema natively.
    NativeSchema,
    /// Optional: limit errors carry a reset time.
    ResetTimes,
    /// Optional: reports model and usage.
    Usage,
}

/// The set of capabilities an adapter declares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities(BTreeSet<Capability>);

impl Capabilities {
    pub fn new(caps: impl IntoIterator<Item = Capability>) -> Capabilities {
        Capabilities(caps.into_iter().collect())
    }

    pub fn contains(&self, c: &Capability) -> bool {
        self.0.contains(c)
    }
}

/// The stations of the workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Station {
    Triage,
    Planner,
    TestWriter,
    Implement,
    Writer,
    Reviewer,
    Capture,
    EvidenceCheck,
    Merge,
    ProductOwner,
    Ideate,
    /// Writes the guided walkthrough of a PR; read-only.
    Walkthrough,
    /// Asks, writes and revises a feature's PRD and specification; read-only.
    Feature,
    /// Reviews a feature's PRD, specification or breakdown; read-only.
    FeatureReview,
    /// Splits an approved specification into tasks; read-only.
    Breakdown,
    /// Tries the running app through the browser driver and proposes candidate bugs; reads, and runs the app beside it.
    Explore,
    /// Says whether a reproduced candidate bug repeats a known one; read-only.
    Dedupe,
}

/// How a provider's run ended. A gate failure is the workflow's to judge, not
/// the provider's, so it has no variant here: `Failed` is a provider-side
/// failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    /// A usage or rate limit, with the reset time (epoch seconds) if given.
    LimitReached {
        reset_at: Option<i64>,
    },
    LoginError,
    Failed {
        reason: String,
    },
}

/// The adapter interface. Only a limit may switch provider; a login error or
/// any other failure hands back.
pub trait Provider {
    fn id(&self) -> &str;
    fn capabilities(&self) -> Capabilities;
    fn check_sign_in(&self) -> bool;
    fn classify(&self, exit_code: i32, output: &str) -> Outcome;
}

/// The capabilities a provider needs to serve `station`: the four every
/// station needs, and a guard for `Implement`, the only one that writes code. The feature stations only read, like the
/// reviewer and ideate, so they need no guard.
pub fn required_for(station: Station) -> Vec<Capability> {
    let mut required = vec![Capability::Unattended, Capability::SafeSignIn, Capability::EnforceablePermissions, Capability::DetectableFailures];
    if station == Station::Implement {
        required.push(Capability::Guard);
    }
    required
}

/// Whether `p` may serve `s`; otherwise the missing capabilities, in the order
/// of `required_for`.
pub fn qualifies(p: &dyn Provider, s: Station) -> Result<(), Vec<Capability>> {
    let have = p.capabilities();
    let missing: Vec<Capability> = required_for(s).into_iter().filter(|c| !have.contains(c)).collect();
    if missing.is_empty() { Ok(()) } else { Err(missing) }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProvider {
        id: String,
        capabilities: Capabilities,
        limit_text: String,
    }

    impl FakeProvider {
        fn new(caps: impl IntoIterator<Item = Capability>, limit_text: &str) -> FakeProvider {
            FakeProvider { id: "fake".into(), capabilities: Capabilities::new(caps), limit_text: limit_text.into() }
        }
    }

    impl Provider for FakeProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn capabilities(&self) -> Capabilities {
            self.capabilities.clone()
        }
        fn check_sign_in(&self) -> bool {
            true
        }
        fn classify(&self, exit_code: i32, output: &str) -> Outcome {
            if output.contains(&self.limit_text) {
                Outcome::LimitReached { reset_at: None }
            } else if exit_code == 0 {
                Outcome::Succeeded
            } else {
                Outcome::Failed { reason: output.to_string() }
            }
        }
    }

    const REQUIRED: [Capability; 4] = [Capability::Unattended, Capability::SafeSignIn, Capability::EnforceablePermissions, Capability::DetectableFailures];

    #[test]
    fn a_provider_without_a_guard_does_not_qualify_for_implement() {
        let p = FakeProvider::new(REQUIRED, "limit");
        assert_eq!(qualifies(&p, Station::Implement), Err(vec![Capability::Guard]));
    }

    #[test]
    fn the_same_provider_qualifies_for_reviewer() {
        let p = FakeProvider::new(REQUIRED, "limit");
        assert_eq!(qualifies(&p, Station::Reviewer), Ok(()));
    }

    #[test]
    fn a_fake_third_provider_is_accepted_with_no_other_code_changed() {
        let p = FakeProvider::new(REQUIRED.into_iter().chain([Capability::Guard]), "limit");
        for s in [
            Station::Triage,
            Station::Planner,
            Station::TestWriter,
            Station::Implement,
            Station::Writer,
            Station::Reviewer,
            Station::Capture,
            Station::EvidenceCheck,
            Station::Merge,
            Station::ProductOwner,
            Station::Ideate,
            Station::Walkthrough,
            Station::Feature,
            Station::FeatureReview,
            Station::Breakdown,
            Station::Explore,
            Station::Dedupe,
        ] {
            assert_eq!(qualifies(&p, s), Ok(()), "{s:?}");
        }
    }

    #[test]
    fn missing_capabilities_come_in_required_order_without_duplicates() {
        let p = FakeProvider::new([Capability::SafeSignIn, Capability::Usage], "limit");
        assert_eq!(
            qualifies(&p, Station::Implement),
            Err(vec![Capability::Unattended, Capability::EnforceablePermissions, Capability::DetectableFailures, Capability::Guard])
        );
    }

    #[test]
    fn only_implement_requires_a_guard() {
        assert!(required_for(Station::Implement).contains(&Capability::Guard));
        assert!(!required_for(Station::Merge).contains(&Capability::Guard));
        assert_eq!(required_for(Station::Merge), REQUIRED.to_vec());
    }

    #[test]
    fn the_feature_stations_and_the_explorers_only_read_so_they_need_no_guard() {
        for station in [Station::Feature, Station::FeatureReview, Station::Breakdown, Station::Explore, Station::Dedupe] {
            assert_eq!(required_for(station), REQUIRED.to_vec(), "{station:?}");
            assert_eq!(qualifies(&FakeProvider::new(REQUIRED, "limit"), station), Ok(()), "{station:?}");
        }
    }

    #[test]
    fn a_limit_is_never_a_gate_failure() {
        let p = FakeProvider::new(REQUIRED, "usage limit reached");
        assert_eq!(p.classify(1, "usage limit reached"), Outcome::LimitReached { reset_at: None });
        assert_eq!(p.classify(1, "gate failed: tests red"), Outcome::Failed { reason: "gate failed: tests red".into() });
    }
}
