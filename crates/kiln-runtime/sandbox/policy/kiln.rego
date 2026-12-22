# The default sandbox policy: what the credential proxy may let a sandbox do.
#
# The proxy asks for `data.kiln.decision` once per outbound request and gets back
# {"allow": bool, "reason": string}. The lists and quotas live in data.json.
#
# Input: {
#   caller:  {work_item, role ("gate" | "station"), name, container},
#   request: {state ("Registries" | "Provider" | "None"), host, port, method, path},
#   usage:   {container: {requests_hour, tokens_day}, work_item: {requests_hour, tokens_day}},
# }
# `work_item` is null or absent for a caller with no work item; only the container's usage is then judged.
package kiln

default decision := {"allow": false, "reason": "not allowed"}

decision := {"allow": true, "reason": "allowed"} if {
	not refusal
	permitted
}

decision := {"allow": false, "reason": refusal} if refusal

# What the request's state lets through.
permitted if {
	input.request.state == "Registries"
	input.request.method == "CONNECT"
	input.request.port == 443
	input.request.host in data.registries
}

permitted if {
	input.request.state == "Provider"
	input.caller.role == "station"
	input.request.host == data.provider_host
	input.request.port == 443
	sprintf("%s %s", [input.request.method, input.request.path]) in data.provider_paths
}

# The first reason that applies: quotas, then the state's own rules. None when the request is not refused for a specific cause.
refusal := "container over its hourly requests" if {
	input.usage.container.requests_hour >= data.requests_hour_per_container
} else := "work item over its daily tokens" if {
	input.caller.work_item
	input.usage.work_item.tokens_day >= data.tokens_day_per_work_item
} else := "no network in this state" if {
	input.request.state == "None"
} else := "host not in registries" if {
	input.request.state == "Registries"
	not input.request.host in data.registries
} else := "registry request must be a CONNECT to port 443" if {
	input.request.state == "Registries"
	not permitted
} else := "provider not allowed for a gate" if {
	input.request.state == "Provider"
	input.caller.role == "gate"
} else := "host not allowed for the provider state" if {
	input.request.state == "Provider"
	input.request.host != data.provider_host
} else := "provider request not allowed" if {
	input.request.state == "Provider"
	not permitted
} else := "not allowed" if {
	not permitted
}
