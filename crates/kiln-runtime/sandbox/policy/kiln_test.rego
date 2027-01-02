package kiln_test

import data.kiln

# The default policy's data, as in data.json (the tests load it too).
fetch(host) := {
	"caller": {"work_item": "WI-12", "role": "gate", "name": "verify", "container": "kiln-wi-12-verify"},
	"request": {"state": "Registries", "host": host, "port": 443, "method": "CONNECT", "path": ""},
	"usage": {
		"container": {"requests_hour": 3, "tokens_day": 0},
		"work_item": {"requests_hour": 9, "tokens_day": 1000},
	},
}

provider(role, method, path) := {
	"caller": {"work_item": "WI-12", "role": role, "name": "implement", "container": "kiln-wi-12-implement"},
	"request": {"state": "Provider", "host": "api.anthropic.com", "port": 443, "method": method, "path": path},
	"usage": {
		"container": {"requests_hour": 3, "tokens_day": 500},
		"work_item": {"requests_hour": 9, "tokens_day": 1000},
	},
}

test_registry_allowed_while_fetching if {
	d := kiln.decision with input as fetch("index.crates.io")
	d == {"allow": true, "reason": "allowed"}
}

# CityLoom's Cargo.lock has a git dependency on gitlab.com.
test_git_hosts_allowed_while_fetching if {
	every host in ["github.com", "gitlab.com"] {
		d := kiln.decision with input as fetch(host)
		d == {"allow": true, "reason": "allowed"}
	}
}

test_unlisted_host_refused_while_fetching if {
	d := kiln.decision with input as fetch("example.invalid")
	d == {"allow": false, "reason": "host not in registries"}
}

test_registry_refused_in_provider_state if {
	i := object.union(provider("station", "CONNECT", ""), {"request": {"host": "index.crates.io"}})
	d := kiln.decision with input as i
	not d.allow
	d.reason == "host not allowed for the provider state"
}

test_registry_refused_in_none_state if {
	i := object.union(fetch("index.crates.io"), {"request": {"state": "None"}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "no network in this state"}
}

test_provider_allowed_for_a_station if {
	d := kiln.decision with input as provider("station", "POST", "/v1/messages")
	d == {"allow": true, "reason": "allowed"}
}

test_provider_count_tokens_and_hello_allowed if {
	a := kiln.decision with input as provider("station", "POST", "/v1/messages/count_tokens")
	b := kiln.decision with input as provider("station", "HEAD", "/api/hello")
	a.allow
	b.allow
}

test_provider_refused_for_a_gate if {
	d := kiln.decision with input as provider("gate", "POST", "/v1/messages")
	d == {"allow": false, "reason": "provider not allowed for a gate"}
}

test_unknown_provider_path_refused if {
	d := kiln.decision with input as provider("station", "POST", "/v1/organizations")
	d == {"allow": false, "reason": "provider request not allowed"}
}

test_wrong_method_on_provider_path_refused if {
	d := kiln.decision with input as provider("station", "GET", "/v1/messages")
	not d.allow
}

test_other_host_refused_in_provider_state if {
	i := object.union(provider("station", "POST", "/v1/messages"), {"request": {"host": "example.invalid"}})
	d := kiln.decision with input as i
	not d.allow
}

test_work_item_over_its_daily_tokens_refused if {
	i := object.union(provider("station", "POST", "/v1/messages"), {"usage": {"work_item": {"tokens_day": 50000000}}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "work item over its daily tokens"}
}

test_work_item_under_its_daily_tokens_allowed if {
	i := object.union(provider("station", "POST", "/v1/messages"), {"usage": {"work_item": {"tokens_day": 49999999}}})
	d := kiln.decision with input as i
	d.allow
}

test_container_over_its_hourly_requests_refused if {
	i := object.union(fetch("index.crates.io"), {"usage": {"container": {"requests_hour": 100000}}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "container over its hourly requests"}
}

test_caller_without_work_item_checked_against_the_container_only if {
	base := provider("station", "POST", "/v1/messages")
	over_wi := {"usage": {"work_item": {"tokens_day": 99000000}}}
	empty := object.union(object.union(base, over_wi), {"caller": {"work_item": ""}})
	null_wi := object.union(object.union(base, over_wi), {"caller": {"work_item": null}})
	gone := object.union({"caller": object.remove(base.caller, ["work_item"])}, {
		"request": base.request,
		"usage": {"container": {"requests_hour": 1, "tokens_day": 9}, "work_item": {"tokens_day": 99000000}},
	})
	every i in [empty, null_wi, gone] {
		d := kiln.decision with input as i
		d == {"allow": true, "reason": "allowed"}
	}
	over := object.union(gone, {"usage": {"container": {"requests_hour": 100000}}})
	e := kiln.decision with input as over
	e.reason == "container over its hourly requests"
}

test_no_usage_is_refused if {
	i := object.remove(provider("station", "POST", "/v1/messages"), ["usage"])
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "usage unavailable"}
}

test_null_count_is_refused if {
	i := object.union(provider("station", "POST", "/v1/messages"), {"usage": {"container": {"requests_hour": null}}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "usage unavailable"}
}

test_work_item_set_but_its_usage_missing_is_refused if {
	base := provider("station", "POST", "/v1/messages")
	i := object.union(base, {"usage": {"work_item": null}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "usage unavailable"}
	j := object.remove(base, ["usage"])
	k := object.union(j, {"usage": {"container": {"requests_hour": 1}}})
	e := kiln.decision with input as k
	e == {"allow": false, "reason": "usage unavailable"}
}

test_gate_allowed_in_registries if {
	i := object.union(fetch("github.com"), {"caller": {"role": "gate"}})
	d := kiln.decision with input as i
	d.allow
	j := object.union(fetch("github.com"), {"caller": {"role": "station"}})
	e := kiln.decision with input as j
	e.allow
}

test_wrong_port_refused if {
	i := object.union(fetch("index.crates.io"), {"request": {"port": 80}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "registry request must be a CONNECT to port 443"}
	j := object.union(provider("station", "POST", "/v1/messages"), {"request": {"port": 80}})
	e := kiln.decision with input as j
	e == {"allow": false, "reason": "provider request not allowed"}
}

test_case_variants_refused if {
	a := kiln.decision with input as fetch("Index.Crates.io")
	a == {"allow": false, "reason": "host not in registries"}
	b := object.union(fetch("index.crates.io"), {"request": {"method": "connect"}})
	d := kiln.decision with input as b
	d == {"allow": false, "reason": "registry request must be a CONNECT to port 443"}
	e := kiln.decision with input as provider("station", "post", "/v1/messages")
	e == {"allow": false, "reason": "provider request not allowed"}
	f := object.union(provider("station", "POST", "/v1/messages"), {"request": {"host": "API.anthropic.com"}})
	g := kiln.decision with input as f
	g == {"allow": false, "reason": "host not allowed for the provider state"}
	h := kiln.decision with input as provider("Station", "POST", "/v1/messages")
	not h.allow
}

test_unknown_state_refused if {
	i := object.union(fetch("index.crates.io"), {"request": {"state": "Bogus"}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "not allowed"}
}

test_path_with_a_query_string_refused if {
	d := kiln.decision with input as provider("station", "POST", "/v1/messages?beta=true")
	d == {"allow": false, "reason": "provider request not allowed"}
}

test_every_refusal_has_its_reason if {
	cases := [
		[fetch("example.invalid"), "host not in registries"],
		[provider("gate", "POST", "/v1/messages"), "provider not allowed for a gate"],
		[provider("station", "GET", "/nope"), "provider request not allowed"],
		[{}, "usage unavailable"],
	]
	every c in cases {
		d := kiln.decision with input as c[0]
		d == {"allow": false, "reason": c[1]}
	}
}

implementer(role, host, method, path) := {
	"caller": {"work_item": "WI-12", "role": role, "name": "implement", "container": "kiln-wi-12-implement"},
	"request": {"state": "ProviderAndCrates", "host": host, "port": 443, "method": method, "path": path},
	"usage": {
		"container": {"requests_hour": 3, "tokens_day": 500},
		"work_item": {"requests_hour": 9, "tokens_day": 1000},
	},
}

test_the_implementer_reaches_the_two_crate_hosts if {
	every host in ["index.crates.io", "static.crates.io"] {
		d := kiln.decision with input as implementer("station", host, "CONNECT", "")
		d == {"allow": true, "reason": "allowed"}
	}
}

# Everything else the fetch step may reach stays closed while a model runs: some of it takes uploads.
test_the_implementer_reaches_no_other_registry_or_git_host if {
	every host in ["crates.io", "registry.npmjs.org", "github.com", "gitlab.com", "api.anthropic.com", "kiln-canary.invalid"] {
		d := kiln.decision with input as implementer("station", host, "CONNECT", "")
		d == {"allow": false, "reason": "host not in registries"}
	}
}

test_the_implementer_still_reaches_the_provider if {
	d := kiln.decision with input as implementer("station", "api.anthropic.com", "POST", "/v1/messages")
	d == {"allow": true, "reason": "allowed"}
}

test_the_implementers_other_provider_paths_are_refused if {
	d := kiln.decision with input as implementer("station", "api.anthropic.com", "GET", "/kiln-proof")
	d == {"allow": false, "reason": "provider request not allowed"}
}

test_a_gate_gets_nothing_in_the_implementers_state if {
	not kiln.decision.allow with input as implementer("gate", "index.crates.io", "CONNECT", "")
	not kiln.decision.allow with input as implementer("gate", "api.anthropic.com", "POST", "/v1/messages")
}

test_no_crate_host_in_the_provider_state if {
	i := implementer("station", "index.crates.io", "CONNECT", "")
	not kiln.decision.allow with input as object.union(i, {"request": object.union(i.request, {"state": "Provider"})})
}

# The warm image's build fetches Bazel, its modules and Rust; no other caller may.
warm_fetch(host) := object.union(fetch(host), {"caller": {"work_item": null, "role": "gate", "name": "warm-image"}})

warm_hosts := [
	"bcr.bazel.build",
	"releases.bazel.build",
	"static.rust-lang.org",
	"github.com",
	"release-assets.githubusercontent.com",
	"objects.githubusercontent.com",
	"cdn.playwright.dev",
]

test_the_warm_build_reaches_its_hosts_and_the_gate_registries if {
	every host in array.concat(warm_hosts, ["index.crates.io", "static.crates.io", "registry.npmjs.org", "gitlab.com"]) {
		d := kiln.decision with input as warm_fetch(host)
		d == {"allow": true, "reason": "allowed"}
	}
}

test_a_gate_is_refused_the_warm_hosts if {
	every host in ["bcr.bazel.build", "releases.bazel.build", "static.rust-lang.org", "release-assets.githubusercontent.com", "objects.githubusercontent.com", "cdn.playwright.dev"] {
		d := kiln.decision with input as fetch(host)
		d == {"allow": false, "reason": "host not in registries"}
	}
}

# The warm build is a gate caller of that name: a station of the same name is not it.
test_a_station_of_that_name_is_refused_the_warm_hosts if {
	i := object.union(warm_fetch("bcr.bazel.build"), {"caller": {"role": "station"}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "host not in registries"}
}

test_the_warm_build_keeps_the_rules_of_a_registry_request if {
	d := kiln.decision with input as warm_fetch("example.invalid")
	d == {"allow": false, "reason": "host not in registries"}
	e := kiln.decision with input as object.union(warm_fetch("bcr.bazel.build"), {"request": {"port": 80}})
	e == {"allow": false, "reason": "registry request must be a CONNECT to port 443"}
	f := kiln.decision with input as object.union(warm_fetch("bcr.bazel.build"), {"request": {"state": "None"}})
	f == {"allow": false, "reason": "no network in this state"}
}

test_a_warm_named_caller_with_a_work_item_is_refused_the_warm_hosts if {
	i := object.union(warm_fetch("bcr.bazel.build"), {"caller": {"work_item": "WI-12"}})
	d := kiln.decision with input as i
	d == {"allow": false, "reason": "host not in registries"}
}
