//! Which container a request comes from, named by its source address alone.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

use kiln_core::sandbox::{Caller, CallerRole};
use serde::{Deserialize, Serialize};

/// What network a container is allowed to use right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum State {
    Registries,
    Provider,
    ProviderAndCrates,
    None,
}

/// `Caller` as it travels in JSON (kiln-core has no serde).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CallerWire {
    pub work_item: Option<String>,
    pub role: RoleWire,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RoleWire {
    Gate,
    Station,
}

impl From<&Caller> for CallerWire {
    fn from(c: &Caller) -> CallerWire {
        CallerWire {
            work_item: c.work_item.clone(),
            role: match c.role {
                CallerRole::Gate => RoleWire::Gate,
                CallerRole::Station => RoleWire::Station,
            },
            name: c.name.clone(),
        }
    }
}

impl From<CallerWire> for Caller {
    fn from(c: CallerWire) -> Caller {
        Caller {
            work_item: c.work_item,
            role: match c.role {
                RoleWire::Gate => CallerRole::Gate,
                RoleWire::Station => CallerRole::Station,
            },
            name: c.name,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RegistrationWire {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    registries: Vec<String>,
    container: String,
    addresses: Vec<IpAddr>,
    caller: CallerWire,
    state: State,
}

/// A running container, the addresses it has on the networks the proxy serves, and who it is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RegistrationWire", into = "RegistrationWire")]
pub(crate) struct Registration {
    pub registries: Vec<String>,
    pub container: String,
    pub addresses: Vec<IpAddr>,
    pub caller: Caller,
    pub state: State,
}

impl Registration {
    pub fn allows_host(&self, host: &str) -> bool {
        self.state != State::Registries || self.registries.iter().any(|h| h.eq_ignore_ascii_case(host))
    }
}

impl From<RegistrationWire> for Registration {
    fn from(w: RegistrationWire) -> Registration {
        Registration { registries: w.registries, container: w.container, addresses: w.addresses, caller: w.caller.into(), state: w.state }
    }
}

impl From<Registration> for RegistrationWire {
    fn from(r: Registration) -> RegistrationWire {
        RegistrationWire { registries: r.registries, container: r.container, addresses: r.addresses, caller: (&r.caller).into(), state: r.state }
    }
}

/// Whether `r` lists any of `addresses`, an IPv4-mapped IPv6 address counting as its IPv4 address.
fn shares_address(r: &Registration, addresses: &[IpAddr]) -> bool {
    r.addresses.iter().any(|a| addresses.iter().any(|b| a.to_canonical() == b.to_canonical()))
}

/// The one registration listing `ip`; none when no registration or more than one does.
fn only_at(containers: &HashMap<String, Registration>, ip: IpAddr) -> Option<&Registration> {
    let mut matches = containers.values().filter(|r| shares_address(r, &[ip]));
    let found = matches.next()?;
    if matches.next().is_some() { None } else { Some(found) }
}

#[derive(Default)]
pub(crate) struct Registry {
    containers: Mutex<HashMap<String, Registration>>,
}

impl Registry {
    pub fn new() -> Registry {
        Registry::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Registration>> {
        self.containers.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers a container, replacing any earlier registration of the same name and
    /// evicting any other that lists one of its addresses (a reused address belongs to the newest).
    pub fn put(&self, r: Registration) {
        let mut containers = self.lock();
        containers.retain(|name, other| *name == r.container || !shares_address(other, &r.addresses));
        containers.insert(r.container.clone(), r);
    }

    /// False when the container is not registered.
    pub fn set_state(&self, container: &str, s: State, registries: &[String]) -> bool {
        match self.lock().get_mut(container) {
            Some(r) => {
                r.state = s;
                r.registries = registries.to_vec();
                true
            }
            None => false,
        }
    }

    pub fn remove(&self, container: &str) {
        self.lock().remove(container);
    }

    /// The one registration listing `ip`; none when no registration or more than one does.
    pub fn by_address(&self, ip: IpAddr) -> Option<Registration> {
        only_at(&self.lock(), ip).cloned()
    }

    /// A narrower product host list also closes an existing tunnel.
    pub fn tunnel_allowed(&self, ip: IpAddr, previous: &Registration, host: &str) -> bool {
        only_at(&self.lock(), ip).is_some_and(|r| r.container == previous.container && r.state == previous.state && r.allows_host(host))
    }

    pub fn all(&self) -> Vec<Registration> {
        let mut all: Vec<Registration> = self.lock().values().cloned().collect();
        all.sort_by(|a, b| a.container.cmp(&b.container));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(container: &str, ip: &str, state: State) -> Registration {
        Registration { registries: vec![], container: container.into(), addresses: vec![ip.parse().unwrap()], caller: Caller::gate("WI-12", "red"), state }
    }

    #[test]
    fn a_request_is_named_by_its_source_address_only() {
        let registry = Registry::new();
        registry.put(reg("kiln-gate-x", "172.20.0.5", State::Registries));
        registry.put(reg("kiln-station-y", "172.20.0.6", State::Provider));
        let found = registry.by_address("172.20.0.6".parse().unwrap()).unwrap();
        assert_eq!(found.container, "kiln-station-y");
        assert_eq!(found.state, State::Provider);
        assert!(registry.set_state("kiln-station-y", State::None, &[]));
        assert_eq!(registry.by_address("172.20.0.6".parse().unwrap()).unwrap().state, State::None);
        assert!(!registry.set_state("kiln-nobody", State::None, &[]));
    }

    #[test]
    fn an_unregistered_address_is_nobody() {
        let registry = Registry::new();
        registry.put(reg("kiln-gate-x", "172.20.0.5", State::Registries));
        assert_eq!(registry.by_address("172.20.0.9".parse().unwrap()), None);
    }

    #[test]
    fn a_removed_container_is_nobody() {
        let registry = Registry::new();
        registry.put(reg("kiln-gate-x", "172.20.0.5", State::Registries));
        registry.remove("kiln-gate-x");
        assert_eq!(registry.by_address("172.20.0.5".parse().unwrap()), None);
        assert!(registry.all().is_empty());
    }

    #[test]
    fn a_new_registration_evicts_another_on_the_same_address() {
        let registry = Registry::new();
        registry.put(reg("kiln-gate-old", "172.20.0.5", State::Registries));
        registry.put(reg("kiln-station-new", "172.20.0.5", State::Provider));
        let found = registry.by_address("172.20.0.5".parse().unwrap()).unwrap();
        assert_eq!(found.container, "kiln-station-new");
        assert_eq!(registry.all().len(), 1);
    }

    #[test]
    fn an_address_listed_twice_is_nobody() {
        // Two entries sharing an address can only arise past `put`; the lookup must still refuse to guess.
        let registry = Registry::new();
        registry.put(reg("kiln-gate-a", "172.20.0.5", State::Registries));
        registry.put(reg("kiln-gate-b", "172.20.0.6", State::Registries));
        registry.containers.lock().unwrap().get_mut("kiln-gate-b").unwrap().addresses = vec!["172.20.0.5".parse().unwrap()];
        assert_eq!(registry.by_address("172.20.0.5".parse().unwrap()), None);
    }

    #[test]
    fn a_mapped_ipv4_address_is_the_same_address() {
        let registry = Registry::new();
        registry.put(reg("kiln-gate-x", "172.20.0.5", State::Registries));
        let found = registry.by_address("::ffff:172.20.0.5".parse().unwrap()).unwrap();
        assert_eq!(found.container, "kiln-gate-x");
        registry.put(reg("kiln-gate-y", "::ffff:172.20.0.5", State::None));
        assert_eq!(registry.all().len(), 1);
    }

    #[test]
    fn a_registration_travels_as_json_with_a_lowercase_role() {
        let r = reg("kiln-gate-x", "172.20.0.5", State::Registries);
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "container": "kiln-gate-x",
                "addresses": ["172.20.0.5"],
                "caller": {"work_item": "WI-12", "role": "gate", "name": "red"},
                "state": "Registries",
            })
        );
        assert_eq!(serde_json::from_value::<Registration>(json).unwrap(), r);
    }
}
