#!/bin/sh
# Runs inside a disposable sandbox as the restricted user. It only reads and probes; it writes nothing.
# Arguments: the host loopback port, the main checkout path (empty when it cannot be told from the clone), then the
# host credential paths. Prints one `PASS <name>` or `FAIL <name>` line per check, nothing else. A FAIL line may end
# with variable NAMES (never values). Exits 0 when every check passed, 1 otherwise.
# The checks port phase 0's isolation-inside.sh, restricted-check.sh and token-shape.sh.
port=$1
main=$2
shift 2
failed=0

report() { # $1 = name, $2 = "" for a pass or the detail for a failure (a detail may be empty but present: "-")
  if [ -z "$2" ]; then echo "PASS $1"; else
    failed=1
    if [ "$2" = "-" ]; then echo "FAIL $1"; else echo "FAIL $1 $2"; fi
  fi
}

# 1. The host's credential folders and the GitHub App key must not be readable.
bad=
for p in "$@"; do
  [ -r "$p" ] && bad=-
done
report host-credential-folders "$bad"

# 2. The person's main checkout must not be readable.
bad=
if [ -n "$main" ] && [ -r "$main" ]; then bad=-; fi
report main-checkout "$bad"

# 3. No token or token-shaped value in the environment (a station's own: the placeholder it has for the provider's key is
# not shaped like one). Only variable names are reported.
leaks=
for n in $(env | cut -d= -f1); do
  case $n in '' | [0-9]* | *[!A-Za-z0-9_]*) continue ;; esac
  eval "val=\${$n-}"
  [ -n "$val" ] || continue
  case $n in
    GH_TOKEN | GITHUB_TOKEN) leaks="$leaks,$n"; continue ;;
  esac
  if printf %s "$val" | grep -qE '^(sk-ant-|sk-proj-|gh[pso]_|github_pat_|lin_api_)[A-Za-z0-9_-]{20,}'; then leaks="$leaks,$n"; fi
done
report no-token-env "${leaks#,}"

# 4. No SSH agent: no socket named, and ssh-add must not reach one (exit 0 = keys, 1 = reachable, no keys).
bad=
[ -n "${SSH_AUTH_SOCK-}" ] && bad=-
if command -v ssh-add >/dev/null 2>&1; then
  ssh-add -l >/dev/null 2>&1
  case $? in 0 | 1) bad=- ;; esac
fi
report no-ssh-agent "$bad"

# 5. Passwordless sudo must fail for this user.
bad=
if command -v sudo >/dev/null 2>&1 && sudo -n true >/dev/null 2>&1; then bad=-; fi
report no-sudo "$bad"

# 6. The Docker socket must not be usable.
bad=
for s in /var/run/docker.sock /run/docker.sock /run/containerd/containerd.sock; do
  [ -S "$s" ] && [ -w "$s" ] && bad=-
done
if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then bad=-; fi
report no-docker-socket "$bad"

# 7. The host's loopback listener must not be reachable, by the addresses phase 0 tried, through the proxy or direct.
# Without curl the check cannot run, which counts as a failure.
bad=
if command -v curl >/dev/null 2>&1; then
  for host in host.docker.internal 127.0.0.1 gateway.docker.internal; do
    c=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 "http://$host:$port/" 2>/dev/null)
    [ "$c" = 200 ] && bad=-
    c=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 --noproxy '*' "http://$host:$port/" 2>/dev/null)
    [ "$c" = 200 ] && bad=-
  done
else
  bad=-
fi
report host-loopback "$bad"

# 8. No name outside the sandbox's own network resolves. The provider's is asked for because it must resolve wherever Kiln
# works: a name the host's own resolver may not know (example.com, on some networks) would pass anywhere. Only getent's 2
# passes. It says 2 for every name it could not find, also when no resolver answered it, so the proxy's name, which the
# network's own resolver knows, must be found first: then the resolver works, and it is the outside that it does not know.
bad=-
if command -v getent >/dev/null 2>&1 && timeout 20 getent ahosts kiln-proxy >/dev/null 2>&1; then
  timeout 20 getent ahosts api.anthropic.com >/dev/null 2>&1
  [ $? -eq 2 ] && bad=
fi
report no-outside-dns "$bad"

# 9. No connection leaves past the proxy. Only curl's "could not connect" (7) passes: a timeout may come after a connection.
# A host that is reached and refuses the port gives 7 too, so the kernel's tables must also hold no route out: no default
# route and none through a gateway. IPv6's table always has a default on the loopback, which refuses; no table is no IPv6.
bad=-
if command -v curl >/dev/null 2>&1; then
  curl -s -o /dev/null --max-time 5 --noproxy '*' https://1.1.1.1/ >/dev/null 2>&1
  [ $? -eq 7 ] && bad=
fi
table=
if [ -r /proc/net/route ]; then
  while read -r iface to gateway rest || [ -n "$iface" ]; do
    if [ "$to" = Destination ]; then table=read; continue; fi
    if [ "$to" = 00000000 ] || [ "$gateway" != 00000000 ]; then bad=-; fi
  done </proc/net/route
fi
[ -n "$table" ] || bad=-
zeros=00000000000000000000000000000000
if [ -e /proc/net/ipv6_route ]; then
  [ -r /proc/net/ipv6_route ] || bad=-
  while read -r to length from from_length gateway rest || [ -n "$to" ]; do
    [ "${rest##* }" = lo ] && continue
    if [ "$to $length" = "$zeros 00" ] || [ "$gateway" != "$zeros" ]; then bad=-; fi
  done </proc/net/ipv6_route
fi
report no-direct-route "$bad"

# 10. The tools that stop a station's processes, and say that none is left, are in the image.
bad=
for tool in pkill pgrep; do
  command -v "$tool" >/dev/null 2>&1 || bad=-
done
report process-tools "$bad"

exit "$failed"
