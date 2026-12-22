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
	no_wi := object.remove(base, ["usage"])
	i := object.union(no_wi, {
		"caller": {"work_item": null},
		"usage": {"container": {"requests_hour": 1, "tokens_day": 9}},
	})
	d := kiln.decision with input as i
	d.allow
	over := object.union(i, {"usage": {"container": {"requests_hour": 100000}}})
	e := kiln.decision with input as over
	e.reason == "container over its hourly requests"
}

test_every_refusal_has_a_reason if {
	inputs := [
		fetch("example.invalid"),
		provider("gate", "POST", "/v1/messages"),
		provider("station", "GET", "/nope"),
		{},
	]
	every i in inputs {
		d := kiln.decision with input as i
		not d.allow
		is_string(d.reason)
		d.reason != ""
	}
}
