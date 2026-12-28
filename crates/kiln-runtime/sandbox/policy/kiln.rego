# The default sandbox policy: what the credential proxy may let a sandbox do.
#
# The proxy asks for `data.kiln.decision` once per outbound request and gets back
# {"allow": bool, "reason": string}. The lists and quotas live in data.json.
#
# Input: {
#   caller:  {work_item, role ("gate" | "station"), name, container},
#   request: {state ("Registries" | "Provider" | "ProviderAndCrates" | "None"), host, port, method, path},
#   usage:   {container: {requests_hour, tokens_day}, work_item: {requests_hour, tokens_day}},
# }
# `work_item` is null, absent or empty for a caller with no work item; only the container's usage is then judged.
# Usage that is missing or not a number is refused ("usage unavailable"): the policy fails closed.
package kiln

default decision := {"allow": false, "reason": "not allowed"}

decision := {"allow": true, "reason": "allowed"} if {
	not refusal
	permitted
}

decision := {"allow": false, "reason": refusal} if refusal

# A caller has a work item only when it names one; null, absent and "" are none.
has_work_item if {
	is_string(input.caller.work_item)
	input.caller.work_item != ""
}

# The usage counts, null when missing: a call on an undefined reference would be undefined, and `not` of it would not hold.
container_requests_hour := object.get(input, ["usage", "container", "requests_hour"], null)

work_item_tokens_day := object.get(input, ["usage", "work_item", "tokens_day"], null)

# The registry hosts of this caller. The warm image's build (Kiln's own caller, which runs main's code alone) also reaches
# where Bazel, its modules and Rust come from; a gate or a station never does.
registry_host if input.request.host in data.registries

registry_host if {
	input.caller.role == "gate"
	input.caller.name == "warm-image"
	not has_work_item
	input.request.host in data.warm_image_hosts
}

# What the request's state lets through.
permitted if {
	input.request.state == "Registries"
	input.request.method == "CONNECT"
	input.request.port == 443
	registry_host
}

# The implementer's run may add a crate. Both hosts only serve downloads.
permitted if {
	input.request.state == "ProviderAndCrates"
	input.caller.role == "station"
	input.request.method == "CONNECT"
	input.request.port == 443
	input.request.host in data.crate_hosts
}

provider_states := {"Provider", "ProviderAndCrates"}

permitted if {
	input.request.state in provider_states
	input.caller.role == "station"
	input.request.host == data.provider_host
	input.request.port == 443
	sprintf("%s %s", [input.request.method, input.request.path]) in data.provider_paths
}

crate_download if {
	input.request.state == "ProviderAndCrates"
	input.request.method == "CONNECT"
	input.request.host in data.crate_hosts
}

# The first reason that applies: quotas, then the state's own rules. None when the request is not refused for a specific cause.
refusal := "usage unavailable" if {
	not is_number(container_requests_hour)
} else := "usage unavailable" if {
	has_work_item
	not is_number(work_item_tokens_day)
} else := "container over its hourly requests" if {
	container_requests_hour >= data.requests_hour_per_container
} else := "work item over its daily tokens" if {
	has_work_item
	work_item_tokens_day >= data.tokens_day_per_work_item
} else := "no network in this state" if {
	input.request.state == "None"
} else := "host not in registries" if {
	input.request.state == "Registries"
	not registry_host
} else := "registry request must be a CONNECT to port 443" if {
	input.request.state == "Registries"
	not permitted
} else := "host not in registries" if {
	input.request.state == "ProviderAndCrates"
	input.request.method == "CONNECT"
	not input.request.host in data.crate_hosts
} else := "provider not allowed for a gate" if {
	input.request.state in provider_states
	input.caller.role == "gate"
} else := "host not allowed for the provider state" if {
	input.request.state in provider_states
	input.request.host != data.provider_host
	not crate_download
} else := "provider request not allowed" if {
	input.request.state in provider_states
	not permitted
} else := "not allowed" if {
	not permitted
}
