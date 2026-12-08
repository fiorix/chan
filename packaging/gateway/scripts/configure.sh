#!/usr/bin/env bash
# Generate /etc/chan-gateway/{domain,migrate,profile,identity,
# devserver-control,devserver-proxy,admin}.env on a host where the .debs are already
# installed, and wireguard-agent.env when that package is installed too.
#
# Usage:
#   sudo ./configure.sh
#
# Prompts for the values that aren't safely defaultable (Postgres
# password, public origins, OAuth and OpenID Connect credentials) and, to
# offer WireGuard enrollment, for the ingress list and the address pool.
# Generates the shared secrets (PROFILE_AUTH_TOKEN, IDENTITY_INTERNAL_TOKEN,
# admission/entry keypairs, the proxy credential, the WireGuard agent's
# bearer, and distinct profile, identity, controller-operator, and
# controller-client tokens)
# and threads them across the files where they must
# match. Backs up any existing env files before overwriting: every run
# writes each file whole from that run's answers. The values it takes from
# a file it replaces are the default of the address pool question, the
# defaults of the four OpenID Connect questions, and the CA bundle
# identity.env names (SSL_CERT_FILE, SSL_CERT_DIR), written again as set.

set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd -P)

if [[ $EUID -ne 0 ]]; then
    echo "error: run as root (sudo $0)" >&2
    exit 1
fi

SERVICE_USERS=(
    chan-gateway-profile
    chan-gateway-identity
    chan-gateway-migrate
    chan-gateway-devserver-control
    chan-gateway-devserver-proxy
)
for service_user in "${SERVICE_USERS[@]}"; do
    if ! getent passwd "$service_user" >/dev/null; then
        echo "error: $service_user is missing. Install all service .debs first." >&2
        exit 1
    fi
done
# The WireGuard agent runs on a proxy host that terminates kernel
# WireGuard, which in production is often a host of its own: its env file
# is written only when its package is installed here.
AGENT_INSTALLED=false
if getent passwd chan-gateway-wireguard-agent >/dev/null; then
    AGENT_INSTALLED=true
fi

# Every existing env file this run reads, or copies to a backup before it
# replaces it, is read before the first question. A file found unreadable
# later would end the run after its answers were typed, and at the backup
# after database roles were prepared for files it never writes.
EXISTING_ENV_FILES=(domain migrate profile identity devserver-control devserver-proxy admin)
if [[ $AGENT_INSTALLED == true ]]; then
    EXISTING_ENV_FILES+=(wireguard-agent)
fi
for env_name in "${EXISTING_ENV_FILES[@]}"; do
    env_file=/etc/chan-gateway/$env_name.env
    if [[ -f $env_file ]] && ! cat -- "$env_file" > /dev/null 2>&1; then
        echo "error: cannot read $env_file" >&2
        exit 1
    fi
done

# Prints the lines of an existing env file that set one of the named
# variables to a value, indented for the notices below; nothing for a file
# that does not exist, a commented line or an empty value. The names are an
# extended regular expression.
set_lines() {
    local file=$1 names=$2
    [[ -f $file ]] || return 0
    # sed fails only when it cannot read the file, which must not pass for a
    # file that sets none of them.
    sed -n -E "s/^[[:space:]]*((${names})=[[:space:]]*[^[:space:]].*)\$/    \\1/p" "$file" \
        && return
    echo "error: cannot read $file" >&2
    return 1
}

# Prints NAME=value for each named variable an existing env file sets to a
# value, as systemd and the service read it: the last line that assigns the
# name, its value less the whitespace and one pair of quotes around it;
# nothing for a file that does not exist, a commented line or an empty
# value. Only the names asked for are printed, into the caller's command
# substitution. The one secret asked for is OIDC_CLIENT_SECRET, which no
# caller shows.
env_settings() {
    python3 - "$@" <<'PYTHON'
import sys

path, names = sys.argv[1], sys.argv[2:]
try:
    with open(path, "rb") as file:
        lines = file.read().decode("utf-8", "replace").splitlines()
except FileNotFoundError:
    sys.exit(0)
except OSError:
    print(f"error: cannot read {path}", file=sys.stderr)
    sys.exit(1)
values = {}
for line in lines:
    name, equals, value = line.partition("=")
    name, value = name.strip(), value.strip()
    if equals and name in names:
        if len(value) > 1 and value[0] == value[-1] and value[0] in "\"'":
            value = value[1:-1].strip()
        values[name] = value
for name in names:
    if values.get(name):
        print(f"{name}={values[name]}")
PYTHON
}

# The settings env_settings reads, by name.
declare -A REPLACED=()
read_replaced() {
    local file=$1 settings setting
    shift
    settings=$(env_settings "$file" "$@") || exit 1
    while IFS= read -r setting; do
        [[ -z $setting ]] || REPLACED[${setting%%=*}]=${setting#*=}
    done <<< "$settings"
}

# What the replaced files set for WireGuard, shown before the WireGuard
# prompt below. Identity refuses to start while one of the four variables
# that describe a single ingress is set. The list and the pool are this
# run's answers. Every other WireGuard setting is one the run never writes:
# REPLACED_ONLY names them, by the file that carries them. None is a secret.
SINGLE_INGRESS_LINES=$(set_lines /etc/chan-gateway/identity.env \
    'WIREGUARD_(HOST_ID|ENDPOINT|PUBLIC_KEY|HOSTS)') || exit 1
declare -A REPLACED_ONLY=(
    [identity]='WIREGUARD_INGRESS_ADDRESSES WIREGUARD_ALLOWED_IPS WIREGUARD_PERSISTENT_KEEPALIVE'
    [profile]='WIREGUARD_POOL_V6 WIREGUARD_POOL_RESERVED WIREGUARD_RELEASE_GRACE_MINUTES'
    [wireguard-agent]='WIREGUARD_AGENT_POLL_SECS WIREGUARD_WG_BIN'
)
# shellcheck disable=SC2086  # the name lists split into words on purpose
read_replaced /etc/chan-gateway/identity.env WIREGUARD_INGRESSES ${REPLACED_ONLY[identity]}
# shellcheck disable=SC2086
read_replaced /etc/chan-gateway/profile.env WIREGUARD_POOL_V4 ${REPLACED_ONLY[profile]}
if [[ $AGENT_INSTALLED == true ]]; then
    # shellcheck disable=SC2086
    read_replaced /etc/chan-gateway/wireguard-agent.env ${REPLACED_ONLY[wireguard-agent]}
fi
REPLACED_INGRESSES=${REPLACED[WIREGUARD_INGRESSES]:-}
REPLACED_POOL_V4=${REPLACED[WIREGUARD_POOL_V4]:-}
# The OpenID Connect settings are the defaults of their questions: the
# issuer must match the issuer's discovery document byte for byte, and a
# retyped one that differs by a trailing slash fails every sign-in. The CA
# bundle identity trusts an issuer's certificate through is written again
# as the replaced file sets it: no question asks for it, and dropping it
# would fail every sign-in through an issuer under a private CA.
read_replaced /etc/chan-gateway/identity.env \
    OIDC_ISSUER OIDC_CLIENT_ID OIDC_CLIENT_SECRET OIDC_LABEL SSL_CERT_FILE SSL_CERT_DIR

# Read the primary key of an existing valid WIREGUARD_PSK_KEYS ring in
# profile.env so a rerun rotates to new;old without orphaning encrypted peer
# rows in Postgres. Never printed to stdout.
existing_wireguard_psk_primary() {
    python3 - "$1" <<'PYTHON'
import base64
import binascii
import re
import sys

try:
    with open(sys.argv[1], "rb") as file:
        lines = file.read().decode("utf-8", "replace").splitlines()
except OSError:
    sys.exit(0)
raw = ""
for line in lines:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        continue
    name, equals, value = stripped.partition("=")
    if equals and name.strip() == "WIREGUARD_PSK_KEYS":
        value = value.strip()
        if len(value) > 1 and value[0] == value[-1] and value[0] in "\"'":
            value = value[1:-1].strip()
        raw = value
if not raw:
    sys.exit(0)
parts = [p.strip() for p in raw.split(";")]
if not (1 <= len(parts) <= 2) or any(not p for p in parts):
    sys.exit(0)
decoded = []
for part in parts:
    if re.fullmatch(r"[0-9a-fA-F]{64}", part):
        decoded.append(bytes.fromhex(part))
    elif len(part) == 44:
        try:
            key = base64.b64decode(part, validate=True)
        except (binascii.Error, ValueError):
            sys.exit(0)
        if len(key) != 32 or base64.b64encode(key).decode() != part:
            sys.exit(0)
        decoded.append(key)
    else:
        sys.exit(0)
if len(decoded) == 2 and decoded[0] == decoded[1]:
    sys.exit(0)
print(parts[0])
PYTHON
}
EXISTING_WIREGUARD_PSK_KEY=$(existing_wireguard_psk_primary /etc/chan-gateway/profile.env) || EXISTING_WIREGUARD_PSK_KEY=

read -rp "Postgres user [chan]: " PG_USER
PG_USER=${PG_USER:-chan}

read -rsp "Postgres password for ${PG_USER}: " PG_PASS; echo
[[ -n "$PG_PASS" ]] || { echo "password required" >&2; exit 1; }

read -rp "Postgres database [chan_gateway]: " PG_DB
PG_DB=${PG_DB:-chan_gateway}

# Origins are concatenated into callback, dashboard and node URLs. Reject
# extra URL components before preparing database roles or writing files.
require_origin() {
    local name=$1 value=$2
    [[ -n "$value" ]] || { echo "error: $name is required" >&2; exit 1; }
    if ! python3 - "$value" <<'PYTHON'
import re
import sys
from urllib.parse import urlsplit

label = r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?"
host = rf"(?:{label}(?:\.{label})*\.?|\[[0-9A-Fa-f:.]+\])"
value = sys.argv[1]
if not re.fullmatch(rf"https?://{host}(?::[0-9]+)?", value):
    sys.exit(1)
try:
    urlsplit(value).port
except ValueError:
    sys.exit(1)
PYTHON
    then
        echo "error: $name must be an http(s) origin with a host and optional port, without credentials, path, trailing slash, query or fragment" >&2
        exit 1
    fi
}

origin_host() {
    python3 -c 'import sys; from urllib.parse import urlsplit; print(urlsplit(sys.argv[1]).hostname)' "$1"
}

# Checks an answer by the rules the services apply to it at startup and
# prints it as it is written, so a value a service would refuse stops this
# run before database roles are prepared or a file is written. It is one
# program so that the node id and the ids in the ingress list are held to
# one rule, ProxyId's (devserver-control-proto), which devserver-proxy,
# devserver-control, identity and the agent each parse the id with.
#
#   check_answer node-id ID
#     Prints the id.
#   check_answer ingresses LIST PROXY_HOST IDENTITY_HOST
#     Prints two lines: the list as it is written, one id=public_key@endpoint
#     per node with no spaces, and the ids. Identity builds each node's
#     tenant names from the id and the proxy namespace host and keeps its own
#     host out of them, so both origins take part in the check.
#   check_answer pool POOL
#     Prints four lines: the pool in canonical form; its first host address,
#     which profile never allocates and every ingress interface answers on;
#     that address as the /32 a desktop routes into its tunnels; and that
#     address with the pool's prefix, as an interface carries it. A pool
#     narrower than /30 has no address left to allocate. Profile and identity
#     take any IPv4 network, so the other bounds are the script's own: a pool
#     wider than /8, or one that reaches into a block no tunnel address can
#     come from, would put that block on every node's interface.
check_answer() {
    python3 - "$@" <<'PYTHON'
import base64
import binascii
import ipaddress
import re
import sys

SHAPE = "WireGuard ingresses must be id=public_key@endpoint entries with ';' between them"


def refuse(message):
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def label(value):
    return re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", value) is not None


def node_id(value):
    if not label(value):
        refuse(
            "This proxy node id must be one lowercase DNS label, of letters a to z,"
            " digits and inner hyphens and at most 63 long, such as p1"
        )
    print(value)


def canonical_key(value):
    if len(value) != 44:
        return False
    try:
        raw = base64.b64decode(value, validate=True)
    except (binascii.Error, ValueError):
        return False
    return len(raw) == 32 and base64.b64encode(raw).decode() == value


def endpoint(value):
    if value.startswith("["):
        host, closed, tail = value[1:].partition("]")
        if not closed or not tail.startswith(":"):
            return False
        if not re.fullmatch(r"[0-9A-Fa-f:.]+", host):
            return False
        try:
            ipaddress.IPv6Address(host)
        except ValueError:
            return False
        port = tail[1:]
    else:
        host, colon, port = value.rpartition(":")
        if not colon or len(host) > 253:
            return False
        if not all(label(part) for part in host.lower().split(".")):
            return False
    return re.fullmatch(r"[0-9]{1,5}", port) is not None and 0 < int(port) < 65536


def ingress_list(answer, proxy_host, identity_host):
    # Every part of an entry is ASCII, and lowercasing below must not fold
    # another script's letter into one.
    if not answer.isascii():
        refuse(SHAPE)
    # A host that ends in a number is an address to identity, with no names
    # below it.
    labels = proxy_host.split(".")
    if not all(label(part) for part in labels) or re.fullmatch(
        r"[0-9]+|0x[0-9a-f]*", labels[-1]
    ):
        refuse("Proxy namespace origin needs a DNS name as its host to offer WireGuard enrollment")

    entries = []
    for number, entry in enumerate(answer.split(";"), start=1):
        ingress_id, equals, peer = entry.partition("=")
        key, at, target = peer.partition("@")
        if not equals or not at:
            refuse(SHAPE)
        ingress_id, key, target = ingress_id.strip(), key.strip(), target.strip()
        where = f"WireGuard ingress entry {number}"
        if not label(ingress_id):
            refuse(f"{where}: the id must be a proxy node id, one lowercase DNS label")
        if not canonical_key(key):
            refuse(f"{where}: the public key must be padded base64 for 32 bytes")
        if not endpoint(target):
            refuse(f"{where}: the endpoint must be host:port or [IPv6]:port with a port from 1 to 65535")
        if any(ingress_id == listed for listed, _, _ in entries):
            refuse(f"{where}: the id {ingress_id} is listed twice")
        node = f"{ingress_id}.{proxy_host}"
        if len(node) > 253:
            refuse(f"{where}: the id does not form a DNS name under the proxy namespace host")
        if identity_host == node or identity_host.endswith(f".{node}"):
            refuse(f"{where}: Gateway public origin's host must not be the node's name or a name below it")
        entries.append((ingress_id, key, target))

    print(";".join(f"{ingress_id}={key}@{target}" for ingress_id, key, target in entries))
    print(" ".join(ingress_id for ingress_id, _, _ in entries))


# The blocks where ipaddress's is_loopback, is_link_local, is_multicast and
# is_reserved hold, and 0.0.0.0/8, which holds the unspecified address. A
# pool is refused when it overlaps one, which a network's own predicates
# miss: they hold only when the whole network is inside the block.
UNUSABLE = (
    ("0.0.0.0/8", "this network and the unspecified address"),
    ("127.0.0.0/8", "the loopback addresses"),
    ("169.254.0.0/16", "the link-local addresses"),
    ("224.0.0.0/4", "the multicast addresses"),
    ("240.0.0.0/4", "the reserved addresses and the broadcast address"),
)


def address_pool(answer):
    try:
        if not re.fullmatch(r"[0-9]{1,3}(?:\.[0-9]{1,3}){3}/[0-9]{1,2}", answer):
            raise ValueError(answer)
        pool = ipaddress.IPv4Network(answer)
        if not 8 <= pool.prefixlen <= 30:
            raise ValueError(answer)
    except ValueError:
        refuse(
            "WireGuard address pool must be an IPv4 network from /8 to /30"
            " with no host bits set, such as 10.7.0.0/24"
        )
    for block, holds in UNUSABLE:
        if pool.overlaps(ipaddress.IPv4Network(block)):
            refuse(f"WireGuard address pool must not overlap {block}, {holds}")
    address = pool.network_address + 1
    print(pool)
    print(address)
    print(f"{address}/32")
    print(f"{address}/{pool.prefixlen}")


MODES = {"node-id": node_id, "ingresses": ingress_list, "pool": address_pool}
MODES[sys.argv[1]](*sys.argv[2:])
PYTHON
}

read -rp "Gateway public origin (e.g. https://gw.example.com): " ID_URL || true
require_origin "Gateway public origin" "$ID_URL"
read -rp "Proxy namespace origin (e.g. https://proxy.example.com): " PROXY_ORIGIN || true
require_origin "Proxy namespace origin" "$PROXY_ORIGIN"
echo "The tunnel ingress host needs a DNS record and certificate. Its TLS edge"
echo "routes /v1/tunnel to 127.0.0.1:7100 as h2c (nginx grpc_pass), and / to"
echo "127.0.0.1:7002, where /healthz and /readyz answer only for that host."
read -rp "Tunnel ingress origin [$PROXY_ORIGIN]: " TUNNEL_ORIGIN || true
TUNNEL_ORIGIN=${TUNNEL_ORIGIN:-$PROXY_ORIGIN}
require_origin "Tunnel ingress origin" "$TUNNEL_ORIGIN"
read -rp "This proxy node id [p1]: " PROXY_ID
PROXY_ID=${PROXY_ID:-p1}
check_answer node-id "$PROXY_ID" > /dev/null || exit 1
# The node origin must match the controller's template expansion for the
# id, so the default prepends it to the namespace host.
PROXY_BASE_URL_DEFAULT="${PROXY_ORIGIN%%://*}://${PROXY_ID}.${PROXY_ORIGIN#*://}"
echo "The node origin's wildcard needs a DNS record, a wildcard certificate,"
echo "and a TLS edge route to 127.0.0.1:7002 for tenant HTTP and WebSockets."
read -rp "This proxy node origin [$PROXY_BASE_URL_DEFAULT]: " PROXY_BASE_URL || true
PROXY_BASE_URL=${PROXY_BASE_URL:-$PROXY_BASE_URL_DEFAULT}
require_origin "This proxy node origin" "$PROXY_BASE_URL"
PROXY_BASE_URL_TEMPLATE="${PROXY_ORIGIN%%://*}://{proxy_id}.${PROXY_ORIGIN#*://}"
if [[ $AGENT_INSTALLED == true ]]; then
    read -rp "Kernel WireGuard interface for the agent [wg0]: " WG_INTERFACE
    WG_INTERFACE=${WG_INTERFACE:-wg0}
fi

# Every run replaces identity.env whole, so none of the four single-ingress
# variables outlives a run; an existing file that sets one is shown before
# the prompt, where the same ingress can still be given in the list's form.
if [[ -n $SINGLE_INGRESS_LINES ]]; then
    echo
    echo "/etc/chan-gateway/identity.env configures WireGuard enrollment for one ingress:"
    printf '%s\n' "$SINGLE_INGRESS_LINES"
    echo "Identity does not start with these variables set, and this run writes none"
    echo "of them. To keep enrollment, list that ingress below as"
    echo "<its node's proxy id>=<WIREGUARD_PUBLIC_KEY>@<WIREGUARD_ENDPOINT>."
fi

# The pool is not retired with a node. Profile keeps every address it has
# allocated, and moves none of them when the pool changes. The default is
# the pool the replaced profile.env sets, also when identity.env has no
# list: an earlier enrollment's rows may still hold addresses in it. A first
# run offers the stock pool. A replaced pool this script would refuse is no
# default at all: Enter then stops the run rather than write it, or move the
# gateway to the stock pool unseen.
WG_POOL_DEFAULT=10.7.0.0/24
if [[ -n $REPLACED_POOL_V4 ]]; then
    WG_POOL_DEFAULT=
    if WG_ANSWER=$(check_answer pool "$REPLACED_POOL_V4" 2> /dev/null); then
        WG_POOL_DEFAULT=${WG_ANSWER%%$'\n'*}
    fi
fi

# The list is this run's answer like every other value, so an empty answer
# below turns enrollment off where the replaced files have it on. It is no
# default, since a default would keep a node the operator is retiring:
# it is shown first, as the list check writes it, so that the line shown is
# an answer the check takes.
if [[ -n $REPLACED_INGRESSES ]]; then
    echo
    if WG_ANSWER=$(check_answer ingresses "$REPLACED_INGRESSES" \
        "$(origin_host "$PROXY_ORIGIN")" "$(origin_host "$ID_URL")" 2>&1); then
        echo "The configuration this run replaces has WireGuard enrollment on. An empty"
        echo "answer to the list below turns it off. To keep it, answer with this line:"
        echo "    ${WG_ANSWER%%$'\n'*}"
    else
        echo "The configuration this run replaces has WireGuard enrollment on, with a list"
        echo "this run refuses (${WG_ANSWER#error: }):"
        echo "    $REPLACED_INGRESSES"
        echo "An empty answer to the list below turns enrollment off. To keep it, answer"
        echo "with the list corrected."
    fi
    if [[ -n $REPLACED_POOL_V4 && -n $WG_POOL_DEFAULT ]]; then
        echo "The pool question offers the pool profile.env sets, $WG_POOL_DEFAULT."
    fi
fi

# A WireGuard setting this run never writes survives only in the backup of
# its file, so each one the replaced files set is named here. The tunnel
# address and the allowed networks are written, but only as the pool's
# first host address and its /32: a value the default pool would not give,
# such as an IPv6 address added by hand, is named too, and so is any value
# when there is no default pool to compare with.
WG_DERIVED_ADDRESS=
if [[ -n $WG_POOL_DEFAULT ]]; then
    mapfile -t WG_POOL < <(check_answer pool "$WG_POOL_DEFAULT")
    WG_DERIVED_ADDRESS=${WG_POOL[1]:-}
fi
REPLACED_ONLY_LINES=()
for env_name in identity profile wireguard-agent; do
    # shellcheck disable=SC2086
    for setting in ${REPLACED_ONLY[$env_name]}; do
        value=${REPLACED[$setting]:-}
        case $setting in
            WIREGUARD_INGRESS_ADDRESSES) [[ $value != "$WG_DERIVED_ADDRESS" ]] || value= ;;
            WIREGUARD_ALLOWED_IPS) [[ $value != "$WG_DERIVED_ADDRESS/32" ]] || value= ;;
        esac
        [[ -z $value ]] || REPLACED_ONLY_LINES+=("    $env_name.env: $setting=$value")
    done
done
if [[ ${#REPLACED_ONLY_LINES[@]} -gt 0 ]]; then
    echo
    echo "The files this run replaces set these WireGuard settings, which it does not"
    echo "carry over. Set them again by hand from the backup it keeps of each file,"
    echo "<file>.bak.<date>-<time> in /etc/chan-gateway:"
    printf '%s\n' "${REPLACED_ONLY_LINES[@]}"
fi

echo
echo "WireGuard enrollment is optional. To offer it, list every proxy node that"
echo "terminates WireGuard as id=public_key@endpoint, with ';' between nodes. The"
echo "id is the node's proxy id, the key is what 'wg show <interface> public-key'"
echo "prints on that node, and the endpoint is the host:port desktops reach its"
echo "interface on. This node's entry is:"
echo "    ${PROXY_ID}=<public key>@$(origin_host "$PROXY_BASE_URL"):51820"
read -rp "WireGuard ingresses (empty to leave enrollment off): " WG_INGRESSES || true
# WireGuard enrollment is identity's ingress list and profile's address
# pool, written together or not at all: identity refuses a partial set, and
# a list without a pool fails every desktop sign-in that enrolls a key.
if [[ -n $WG_INGRESSES ]]; then
    WG_ANSWER=$(check_answer ingresses "$WG_INGRESSES" \
        "$(origin_host "$PROXY_ORIGIN")" "$(origin_host "$ID_URL")") || exit 1
    mapfile -t WG_LIST <<< "$WG_ANSWER"
    [[ ${#WG_LIST[@]} -eq 2 ]] || { echo "WireGuard ingress check failed" >&2; exit 1; }
    WG_INGRESSES=${WG_LIST[0]}
    WG_INGRESS_IDS=${WG_LIST[1]}
    echo "Enrolled desktops take their tunnel addresses from one IPv4 pool. Every"
    echo "ingress interface answers on the pool's first host address, which is"
    echo "never handed out."
    if [[ -n $WG_POOL_DEFAULT ]]; then
        read -rp "WireGuard address pool [$WG_POOL_DEFAULT]: " WG_POOL_V4 || true
    else
        echo "profile.env sets the pool $REPLACED_POOL_V4, which this run does not write:"
        check_answer pool "$REPLACED_POOL_V4" 2>&1 | sed 's/^error: /    /' || true
        echo "This question has no default; an empty answer stops the run."
        read -rp "WireGuard address pool: " WG_POOL_V4 || true
    fi
    WG_ANSWER=$(check_answer pool "${WG_POOL_V4:-$WG_POOL_DEFAULT}") || exit 1
    mapfile -t WG_POOL <<< "$WG_ANSWER"
    [[ ${#WG_POOL[@]} -eq 4 ]] || { echo "WireGuard address pool check failed" >&2; exit 1; }
    WG_POOL_V4=${WG_POOL[0]}
    WG_INGRESS_ADDRESS=${WG_POOL[1]}
    WG_ALLOWED_IPS=${WG_POOL[2]}
    WG_INTERFACE_ADDRESS=${WG_POOL[3]}
    # Profile allocates from the pool only for a key it has no row for; a key
    # that signs in again keeps its row and its address.
    if [[ -n $REPLACED_POOL_V4 && $WG_POOL_V4 != "$REPLACED_POOL_V4" ]]; then
        echo "The pool changes from $REPLACED_POOL_V4 to $WG_POOL_V4. Enrolled keys keep their addresses:"
        echo "nothing moves them into the new pool. Each node's interface takes the Address printed at the end."
    fi
fi

echo
echo "Configure at least one sign-in provider: GitHub, Google, GitLab or an"
echo "OpenID Connect issuer. Press Enter to skip any."
echo

# shellcheck disable=SC2034  # namerefs: the writes land in the caller's vars
prompt_provider() {
    # bash 4.3+ namerefs; safer than `eval` because the value never
    # passes through the shell parser.
    local name=$1
    local -n out_id=$2
    local -n out_secret=$3
    local id="" secret=""
    read -rp "$name OAuth Client ID (empty to skip): " id
    if [[ -n "$id" ]]; then
        read -rsp "$name OAuth Client Secret: " secret; echo
        if [[ -z "$secret" ]]; then
            echo "  -> ${name} secret was empty; skipping ${name}"
            id=""
        fi
    fi
    out_id="$id"
    out_secret="$secret"
}

prompt_provider "GitHub"     GH_ID  GH_SECRET
prompt_provider "Google"     GOOG_ID GOOG_SECRET
prompt_provider "GitLab"     GL_ID  GL_SECRET

# Checks the four OpenID Connect values by the rules identity applies at
# startup, plus what identity.env can carry: systemd reads a quote in a
# value as quoting and a backslash as an escape, so a value holding either
# would reach identity changed. The values come in the environment, which
# only this user can read, never as arguments. A refusal names variables
# and never prints a value.
check_oidc() {
    python3 - <<'PYTHON'
import os
import re
import sys
import unicodedata
from urllib.parse import urlsplit

NAMES = ("OIDC_ISSUER", "OIDC_CLIENT_ID", "OIDC_CLIENT_SECRET", "OIDC_LABEL")


def refuse(message):
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


values = {name: os.environ.get(name, "").strip() for name in NAMES}
missing = [name for name in NAMES if not values[name]]
if len(missing) == len(NAMES):
    sys.exit(0)
if missing:
    refuse(
        "OpenID Connect takes all four of OIDC_ISSUER, OIDC_CLIENT_ID,"
        " OIDC_CLIENT_SECRET and OIDC_LABEL, or none; missing: " + ", ".join(missing)
    )
for name in NAMES:
    if any(c in "\"'\\" for c in values[name]):
        refuse(f"{name} must not contain a quote or a backslash, which identity.env cannot carry as typed")

issuer = values["OIDC_ISSUER"]
ISSUER_RULE = (
    "OIDC_ISSUER must be an https URL of ASCII, at most 512 bytes, with a host"
    " of letters, digits, dots and hyphens, an IPv4 address of four parts 0 to"
    " 255, or a bracketed IPv6 address, and without whitespace, '@', query or"
    " fragment"
)
if (
    not issuer.isascii()
    or len(issuer) > 512
    or not issuer.startswith("https://")
    or any(c.isspace() or ord(c) < 0x20 or ord(c) == 0x7F for c in issuer)
    or "?" in issuer
    or "#" in issuer
    or "@" in issuer
):
    refuse(ISSUER_RULE)
try:
    parts = urlsplit(issuer)
    parts.port
except ValueError:
    refuse(ISSUER_RULE)
# urlsplit takes any character in a host; identity's URL parser refuses
# most of them at startup, so only a plain name or an IPv6 literal passes.
HOST = re.compile(r"(?:[A-Za-z0-9.-]+|\[[0-9A-Fa-f:.]+\])(?::[0-9]+)?")
if not parts.hostname or not HOST.fullmatch(parts.netloc):
    refuse(ISSUER_RULE)
# A host whose last label is a number (all digits, or 0x and hex digits) is
# an IPv4 address to identity's URL parser, which refuses it unless it reads
# as one and rewrites octal, hex and short forms, so such a host must be
# four decimal parts of 0 to 255, as written.
NUMBER = re.compile(r"[0-9]+|0[xX][0-9A-Fa-f]*")
OCTET = r"(?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])"
IPV4 = re.compile(rf"{OCTET}(?:\.{OCTET}){{3}}")
if not parts.netloc.startswith("["):
    labels = parts.hostname.split(".")
    last = labels[-2] if labels[-1] == "" and len(labels) > 1 else labels[-1]
    if NUMBER.fullmatch(last) and not IPV4.fullmatch(parts.hostname):
        refuse(ISSUER_RULE)

# Identity drops the zero-width characters and the bidi controls from names
# it shows, for they hide or reorder text; a label holding one is refused.
INVISIBLE = {0x200B, 0x200C, 0x200D, 0xFEFF, *range(0x202A, 0x202F), *range(0x2066, 0x206A)}
label = values["OIDC_LABEL"]
if not 1 <= len(label) <= 64 or any(
    unicodedata.category(c) == "Cc" or ord(c) in INVISIBLE for c in label
):
    refuse("OIDC_LABEL must be 1 to 64 characters with no control or invisible character")
PYTHON
}

# One OpenID Connect issuer per gateway. A rerun offers the replaced
# file's values as the defaults, the secret too without showing it, so
# Enter keeps the issuer as it is; '-' turns it off.
REPLACED_OIDC_ISSUER=${REPLACED[OIDC_ISSUER]:-}
REPLACED_OIDC_CLIENT_ID=${REPLACED[OIDC_CLIENT_ID]:-}
REPLACED_OIDC_CLIENT_SECRET=${REPLACED[OIDC_CLIENT_SECRET]:-}
REPLACED_OIDC_LABEL=${REPLACED[OIDC_LABEL]:-}
TRUST_LINES=()
for name in SSL_CERT_FILE SSL_CERT_DIR; do
    [[ -z ${REPLACED[$name]:-} ]] || TRUST_LINES+=("$name=${REPLACED[$name]}")
done
echo
echo "OpenID Connect signs in through one issuer you choose, such as your"
echo "organization's single sign-on. You vouch for every email it marks verified."
if [[ ${#TRUST_LINES[@]} -gt 0 ]]; then
    echo "identity.env sets the CA bundle identity trusts, which this run keeps:"
    printf '    %s\n' "${TRUST_LINES[@]}"
fi
OIDC_ISSUER="" OIDC_CLIENT_ID="" OIDC_CLIENT_SECRET="" OIDC_LABEL=""
if [[ -n $REPLACED_OIDC_ISSUER ]]; then
    echo "The configuration this run replaces signs in through the issuer offered below."
    echo "Enter keeps each value, the secret included; '-' turns OpenID Connect off."
    read -rp "OpenID Connect issuer URL [$REPLACED_OIDC_ISSUER]: " OIDC_ISSUER || true
    OIDC_ISSUER=${OIDC_ISSUER:-$REPLACED_OIDC_ISSUER}
else
    read -rp "OpenID Connect issuer URL (empty to skip): " OIDC_ISSUER || true
fi
[[ $OIDC_ISSUER != - ]] || OIDC_ISSUER=""
if [[ -n $OIDC_ISSUER ]]; then
    if [[ -n $REPLACED_OIDC_CLIENT_ID ]]; then
        read -rp "OpenID Connect client ID [$REPLACED_OIDC_CLIENT_ID]: " OIDC_CLIENT_ID || true
    else
        read -rp "OpenID Connect client ID: " OIDC_CLIENT_ID || true
    fi
    OIDC_CLIENT_ID=${OIDC_CLIENT_ID:-$REPLACED_OIDC_CLIENT_ID}
    if [[ -n $REPLACED_OIDC_CLIENT_SECRET ]]; then
        read -rsp "OpenID Connect client secret (Enter keeps the current one): " OIDC_CLIENT_SECRET || true
    else
        read -rsp "OpenID Connect client secret: " OIDC_CLIENT_SECRET || true
    fi
    echo
    OIDC_CLIENT_SECRET=${OIDC_CLIENT_SECRET:-$REPLACED_OIDC_CLIENT_SECRET}
    if [[ -n $REPLACED_OIDC_LABEL ]]; then
        read -rp "Sign-in button label [$REPLACED_OIDC_LABEL]: " OIDC_LABEL || true
    else
        read -rp "Sign-in button label (e.g. Example SSO): " OIDC_LABEL || true
    fi
    OIDC_LABEL=${OIDC_LABEL:-$REPLACED_OIDC_LABEL}
fi
OIDC_ISSUER=$OIDC_ISSUER OIDC_CLIENT_ID=$OIDC_CLIENT_ID \
OIDC_CLIENT_SECRET=$OIDC_CLIENT_SECRET OIDC_LABEL=$OIDC_LABEL \
    check_oidc || exit 1

if [[ -z "$GH_ID" && -z "$GOOG_ID" && -z "$GL_ID" && -z "$OIDC_ISSUER" ]]; then
    echo "error: at least one provider is required (GitHub, Google, GitLab or OpenID Connect)" >&2
    exit 1
fi

emit_provider_env() {
    local prefix=$1 id=$2 secret=$3
    if [[ -n "$id" ]]; then
        printf '%s_CLIENT_ID=%s\n%s_CLIENT_SECRET=%s\n' \
            "$prefix" "$id" "$prefix" "$secret"
    fi
}

# URL-encode the password so special characters don't break DATABASE_URL.
PG_PASS_ENC=$(python3 -c 'import sys,urllib.parse; print(urllib.parse.quote(sys.argv[1], safe=""))' "$PG_PASS")
MIGRATION_DATABASE_URL="postgres://${PG_USER}:${PG_PASS_ENC}@127.0.0.1/${PG_DB}"

# Runtime services receive separate, randomly generated login roles that have
# DML access but cannot create database objects. The owner URL is written only
# to migrate.env and used here to create/rotate the application roles.
IDENTITY_DATABASE_PASSWORD=$(openssl rand -hex 32)
PROFILE_DATABASE_PASSWORD=$(openssl rand -hex 32)
IDENTITY_DATABASE_URL="postgres://chan_gateway_identity:${IDENTITY_DATABASE_PASSWORD}@127.0.0.1/${PG_DB}"
PROFILE_DATABASE_URL="postgres://chan_gateway_profile:${PROFILE_DATABASE_PASSWORD}@127.0.0.1/${PG_DB}"
DATABASE_URL=$MIGRATION_DATABASE_URL \
IDENTITY_DATABASE_PASSWORD=$IDENTITY_DATABASE_PASSWORD \
PROFILE_DATABASE_PASSWORD=$PROFILE_DATABASE_PASSWORD \
    "$SCRIPT_DIR/prepare-database-roles.sh"

# IDENTITY_INTERNAL_TOKEN is shared only by identity and devserver-proxy.
# DEVSERVER_PROXY_TOKEN authenticates this
# proxy node; the controller stores it only under the provisioned proxy id.
PROFILE_AUTH_TOKEN=$(openssl rand -hex 32)
IDENTITY_INTERNAL_TOKEN=$(openssl rand -hex 32)
DEVSERVER_PROXY_TOKEN=$(openssl rand -hex 32)

# Never reuse a bearer across an inbound API or controller authorization scope.
GENERATED_BEARER_TOKENS=("$IDENTITY_INTERNAL_TOKEN")
generate_unique_bearer_token() {
    local candidate existing collision
    while :; do
        candidate=$(openssl rand -hex 32)
        collision=false
        for existing in "${GENERATED_BEARER_TOKENS[@]:-}"; do
            if [[ $candidate == "$existing" ]]; then
                collision=true
                break
            fi
        done
        [[ $collision == false ]] || continue
        GENERATED_BEARER_TOKENS+=("$candidate")
        UNIQUE_BEARER_TOKEN=$candidate
        return
    done
}
generate_unique_bearer_token; IDENTITY_SESSION_INTERNAL_TOKEN=$UNIQUE_BEARER_TOKEN
generate_unique_bearer_token; WIREGUARD_AGENT_TOKEN=$UNIQUE_BEARER_TOKEN
generate_unique_bearer_token; IDENTITY_ACCOUNT_ADMIN_TOKEN=$UNIQUE_BEARER_TOKEN
generate_unique_bearer_token; PROFILE_ADMIN_TOKEN=$UNIQUE_BEARER_TOKEN
generate_unique_bearer_token; IDENTITY_ADMIN_TOKEN=$UNIQUE_BEARER_TOKEN
generate_unique_bearer_token; DEVSERVER_OPERATOR_ADMIN_TOKEN=$UNIQUE_BEARER_TOKEN
generate_unique_bearer_token; DEVSERVER_IDENTITY_ADMIN_TOKEN=$UNIQUE_BEARER_TOKEN
generate_unique_bearer_token; DEVSERVER_PROFILE_ADMIN_TOKEN=$UNIQUE_BEARER_TOKEN
if [[ -n $WG_INGRESSES ]]; then
    generate_unique_bearer_token; WIREGUARD_PSK_KEY=$UNIQUE_BEARER_TOKEN
    if [[ -n $EXISTING_WIREGUARD_PSK_KEY && $EXISTING_WIREGUARD_PSK_KEY != "$WIREGUARD_PSK_KEY" ]]; then
        WIREGUARD_PSK_KEYS="${WIREGUARD_PSK_KEY};${EXISTING_WIREGUARD_PSK_KEY}"
    else
        WIREGUARD_PSK_KEYS="${WIREGUARD_PSK_KEY}"
    fi
fi

mapfile -t ADMISSION_KEYS < <("$SCRIPT_DIR/generate-admission-keypair.py")
[[ ${#ADMISSION_KEYS[@]} -eq 2 ]] || { echo "admission key generation failed" >&2; exit 1; }
DEVSERVER_ADMISSION_SIGNING_KEY=${ADMISSION_KEYS[0]}
DEVSERVER_ADMISSION_VERIFYING_KEY=${ADMISSION_KEYS[1]}
mapfile -t ENTRY_KEYS < <("$SCRIPT_DIR/generate-admission-keypair.py")
[[ ${#ENTRY_KEYS[@]} -eq 2 ]] || { echo "entry key generation failed" >&2; exit 1; }
DEVSERVER_ENTRY_SIGNING_KEY=${ENTRY_KEYS[0]}
DEVSERVER_ENTRY_VERIFYING_KEYS=${ENTRY_KEYS[1]}

install -d -m 0751 -o root -g root /etc/chan-gateway

write_env() {
    local path=$1 owner=$2 mode=$3 content=$4 backup
    if [[ -f "$path" ]]; then
        backup="${path}.bak.$(date +%Y%m%d-%H%M%S)"
        cp -p "$path" "$backup"
        chown root:root "$backup"
        chmod 0600 "$backup"
        echo "backed up $path -> $backup"
    fi
    # Write via a redirect, not `install /dev/stdin`: GNU install fails
    # with "No such file or directory" reading the here-string fd when
    # the destination already exists (and the .debs ship these as
    # conf-files, so it always does). Set owner/mode explicitly after.
    printf '%s\n' "$content" > "$path"
    chown "root:$owner" "$path"
    chmod "$mode" "$path"
    echo "wrote $path"
}

write_env /etc/chan-gateway/domain.env root 0644 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
# Explicit public origins. No service derives deployment hostnames.
BASE_URL=${ID_URL}
DEVSERVER_PROXY_ORIGIN=${PROXY_ORIGIN}
DEVSERVER_TUNNEL_ORIGIN=${TUNNEL_ORIGIN}
DEVSERVER_PROXY_BASE_URL=${PROXY_BASE_URL}
DASHBOARD_URL=${ID_URL}/workspaces
EOF
)"

write_env /etc/chan-gateway/migrate.env chan-gateway-migrate 0640 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
# Database-owner credentials belong only to this one-shot service.
DATABASE_URL=${MIGRATION_DATABASE_URL}
IDENTITY_DATABASE_PASSWORD=${IDENTITY_DATABASE_PASSWORD}
PROFILE_DATABASE_PASSWORD=${PROFILE_DATABASE_PASSWORD}
CHAN_GATEWAY_MIGRATIONS=only
EXPECTED_SQLX_MIGRATION=19
DATABASE_ROLE_POLICY_VERSION=2
EOF
)"

# Identity's enrollment values and profile's pool are one answer, so both
# files carry them or both carry the commented examples.
if [[ -n $WG_INGRESSES ]]; then
    IDENTITY_WIREGUARD_ENV=$(cat <<EOF
# Every listed node's interface answers on WIREGUARD_INGRESS_ADDRESSES, the
# first host address of profile's WIREGUARD_POOL_V4.
WIREGUARD_INGRESSES=${WG_INGRESSES}
WIREGUARD_INGRESS_ADDRESSES=${WG_INGRESS_ADDRESS}
WIREGUARD_ALLOWED_IPS=${WG_ALLOWED_IPS}
EOF
)
    PROFILE_WIREGUARD_ENV=$(cat <<EOF
# Enrollment pool and preshared-key ring. The pool's first host address is
# never allocated: every ingress interface answers on it (identity's
# WIREGUARD_INGRESS_ADDRESSES).
WIREGUARD_POOL_V4=${WG_POOL_V4}
WIREGUARD_PSK_KEYS=${WIREGUARD_PSK_KEYS}
EOF
)
else
    IDENTITY_WIREGUARD_ENV=$(cat <<EOF
# WireGuard enrollment is off. To offer it, set the three values below
# together with WIREGUARD_POOL_V4 and WIREGUARD_PSK_KEYS in profile.env,
# after the kernel interface of every listed node is up.
# WIREGUARD_INGRESSES=${PROXY_ID}=<interface-public-key>@$(origin_host "$PROXY_BASE_URL"):51820
# WIREGUARD_INGRESS_ADDRESSES=10.7.0.1
# WIREGUARD_ALLOWED_IPS=10.7.0.1/32
EOF
)
    PROFILE_WIREGUARD_ENV=$(cat <<EOF
# Enrollment pool and preshared-key ring; enable together with identity's enrollment values.
# WIREGUARD_POOL_V4=10.7.0.0/24
# WIREGUARD_PSK_KEYS=
EOF
)
fi

write_env /etc/chan-gateway/profile.env chan-gateway-profile 0640 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
BIND_ADDR=127.0.0.1:7001
DATABASE_URL=${PROFILE_DATABASE_URL}
CHAN_GATEWAY_MIGRATIONS=external
EXPECTED_SQLX_MIGRATION=19
DATABASE_ROLE_POLICY_VERSION=2
PROFILE_AUTH_TOKEN=${PROFILE_AUTH_TOKEN}
PROFILE_ADMIN_TOKEN=${PROFILE_ADMIN_TOKEN}
DEVSERVER_ADMIN_URL=http://127.0.0.1:7003
DEVSERVER_PROFILE_ADMIN_TOKEN=${DEVSERVER_PROFILE_ADMIN_TOKEN}
${PROFILE_WIREGUARD_ENV}
# WIREGUARD_POOL_V6=fd00:7::/64
# WIREGUARD_POOL_RESERVED=10.7.0.10,fd00:7::10
# WIREGUARD_RELEASE_GRACE_MINUTES=5
EOF
)"

emit_oidc_env() {
    if [[ -n "$OIDC_ISSUER" ]]; then
        printf 'OIDC_ISSUER=%s\nOIDC_CLIENT_ID=%s\nOIDC_CLIENT_SECRET=%s\nOIDC_LABEL=%s\n' \
            "$OIDC_ISSUER" "$OIDC_CLIENT_ID" "$OIDC_CLIENT_SECRET" "$OIDC_LABEL"
    fi
}

# Identity reads the system CA bundle, or the one these name in its place,
# once at start, beside the Mozilla roots it carries.
emit_trust_env() {
    if [[ ${#TRUST_LINES[@]} -gt 0 ]]; then
        printf '%s\n' "${TRUST_LINES[@]}"
    fi
}

PROVIDER_ENV=$(
    {
        emit_provider_env GITHUB    "$GH_ID"   "$GH_SECRET"
        emit_provider_env GOOGLE    "$GOOG_ID" "$GOOG_SECRET"
        emit_provider_env GITLAB    "$GL_ID"   "$GL_SECRET"
        emit_oidc_env
        emit_trust_env
    }
)

write_env /etc/chan-gateway/identity.env chan-gateway-identity 0640 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
BIND_ADDR=127.0.0.1:7000
INTERNAL_BIND_ADDR=127.0.0.1:7004
DATABASE_URL=${IDENTITY_DATABASE_URL}
CHAN_GATEWAY_MIGRATIONS=external
EXPECTED_SQLX_MIGRATION=19
DATABASE_ROLE_POLICY_VERSION=2
COOKIE_SECURE=true
PROFILE_SERVICE_URL=http://127.0.0.1:7001
PROFILE_AUTH_TOKEN=${PROFILE_AUTH_TOKEN}
PROFILE_ADMIN_TOKEN=${PROFILE_ADMIN_TOKEN}
DEVSERVER_POLICY_REQUIRED=false
IDENTITY_INTERNAL_TOKEN=${IDENTITY_INTERNAL_TOKEN}
IDENTITY_SESSION_INTERNAL_TOKEN=${IDENTITY_SESSION_INTERNAL_TOKEN}
WIREGUARD_AGENT_TOKEN=${WIREGUARD_AGENT_TOKEN}
${IDENTITY_WIREGUARD_ENV}
# WIREGUARD_PERSISTENT_KEEPALIVE=25
DEVSERVER_ADMISSION_SIGNING_KEY=${DEVSERVER_ADMISSION_SIGNING_KEY}
DEVSERVER_ADMISSION_VERIFYING_KEYS=${DEVSERVER_ADMISSION_VERIFYING_KEY}
DEVSERVER_ENTRY_SIGNING_KEY=${DEVSERVER_ENTRY_SIGNING_KEY}
IDENTITY_ADMIN_TOKEN=${IDENTITY_ADMIN_TOKEN}
IDENTITY_ACCOUNT_ADMIN_TOKEN=${IDENTITY_ACCOUNT_ADMIN_TOKEN}
DEVSERVER_ADMIN_URL=http://127.0.0.1:7003
DEVSERVER_IDENTITY_ADMIN_TOKEN=${DEVSERVER_IDENTITY_ADMIN_TOKEN}
${PROVIDER_ENV}
EOF
)"

write_env /etc/chan-gateway/devserver-control.env chan-gateway-devserver-control 0640 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
BIND_ADDR=127.0.0.1:7003
PROXY_BIND_ADDR=127.0.0.1:7101
DEVSERVER_OPERATOR_ADMIN_TOKENS=${DEVSERVER_OPERATOR_ADMIN_TOKEN}
DEVSERVER_IDENTITY_ADMIN_TOKENS=${DEVSERVER_IDENTITY_ADMIN_TOKEN}
DEVSERVER_PROFILE_ADMIN_TOKENS=${DEVSERVER_PROFILE_ADMIN_TOKEN}
DEVSERVER_PROXY_CREDENTIALS=${PROXY_ID}=${DEVSERVER_PROXY_TOKEN}
DEVSERVER_ADMISSION_VERIFYING_KEYS=${DEVSERVER_ADMISSION_VERIFYING_KEY}
DEVSERVER_PROXY_BASE_URL_TEMPLATE=${PROXY_BASE_URL_TEMPLATE}
MAX_DEVSERVERS_PER_USER=100
EOF
)"

write_env /etc/chan-gateway/devserver-proxy.env chan-gateway-devserver-proxy 0640 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
# devserver-proxy holds no database; DEVSERVER_PROXY_BASE_URL comes from
# domain.env.
BIND_ADDR=127.0.0.1:7002
TUNNEL_BIND_ADDR=127.0.0.1:7100
IDENTITY_URL=http://127.0.0.1:7004
IDENTITY_INTERNAL_TOKEN=${IDENTITY_INTERNAL_TOKEN}
DEVSERVER_ENTRY_VERIFYING_KEYS=${DEVSERVER_ENTRY_VERIFYING_KEYS}
DEVSERVER_ADMISSION_VERIFYING_KEYS=${DEVSERVER_ADMISSION_VERIFYING_KEY}
IDENTITY_PUBLIC_ORIGIN=${ID_URL}
DEVSERVER_CONTROL_URL=http://127.0.0.1:7101
DEVSERVER_PROXY_TOKEN=${DEVSERVER_PROXY_TOKEN}
DEVSERVER_PROXY_ID=${PROXY_ID}
EOF
)"

if [[ $AGENT_INSTALLED == true ]]; then
    write_env /etc/chan-gateway/wireguard-agent.env chan-gateway-wireguard-agent 0640 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
IDENTITY_URL=http://127.0.0.1:7004
WIREGUARD_AGENT_TOKEN=${WIREGUARD_AGENT_TOKEN}
WIREGUARD_AGENT_HOST_ID=${PROXY_ID}
WIREGUARD_INTERFACE=${WG_INTERFACE}
EOF
)"
else
    echo "chan-gateway-wireguard-agent is not installed here: on each proxy host"
    echo "that runs it, set WIREGUARD_AGENT_TOKEN in wireguard-agent.env to the"
    echo "value written to /etc/chan-gateway/identity.env, and"
    echo "WIREGUARD_AGENT_HOST_ID to that node's id in WIREGUARD_INGRESSES."
fi

write_env /etc/chan-gateway/admin.env root 0600 "$(cat <<EOF
# Generated by configure.sh on $(date -Iseconds).
CHAN_ADMIN_PROFILE_URL=http://127.0.0.1:7001
CHAN_ADMIN_IDENTITY_URL=http://127.0.0.1:7004
CHAN_ADMIN_WORKSPACE_URL=http://127.0.0.1:7003
CHAN_ADMIN_PROFILE_TOKEN=${PROFILE_ADMIN_TOKEN}
CHAN_ADMIN_IDENTITY_TOKEN=${IDENTITY_ADMIN_TOKEN}
CHAN_ADMIN_OPERATOR_TOKEN=${DEVSERVER_OPERATOR_ADMIN_TOKEN}
EOF
)"

echo
echo "Done. Verify each enabled OAuth app's Authorization callback URL (the"
echo "OpenID Connect client's redirect URI) is:"
[[ -n "$GH_ID"   ]] && echo "    ${ID_URL}/auth/github/callback"
[[ -n "$GOOG_ID" ]] && echo "    ${ID_URL}/auth/google/callback"
[[ -n "$GL_ID"   ]] && echo "    ${ID_URL}/auth/gitlab/callback"
[[ -n "$OIDC_ISSUER" ]] && echo "    ${ID_URL}/auth/oidc/callback"
if [[ -n "$OIDC_ISSUER" && ${#TRUST_LINES[@]} -eq 0 ]]; then
    echo "For an issuer under a private CA, install the CA in the system store"
    echo "(update-ca-certificates), or add SSL_CERT_FILE=<a PEM bundle holding it>"
    echo "to identity.env, which a rerun keeps; then restart chan-gateway-identity."
fi
echo
echo "DNS records and certificate names for these origins:"
echo "    $(origin_host "$ID_URL") (identity public origin)"
echo "    $(origin_host "$TUNNEL_ORIGIN") (tunnel ingress and proxy health)"
echo "    *.$(origin_host "$PROXY_BASE_URL") (this node's tenant wildcard)"
echo
echo "Then stop database clients, run the owner-only migration/reconcile unit,"
echo "and enable + start the services:"
echo "    systemctl stop chan-gateway-identity chan-gateway-profile"
echo "    systemctl restart chan-gateway-migrate"
echo "    systemctl enable --now chan-gateway-profile"
echo "    systemctl enable --now chan-gateway-identity"
echo "    systemctl enable --now chan-gateway-devserver-control"
echo "    systemctl enable --now chan-gateway-devserver-proxy"
if [[ $AGENT_INSTALLED == true ]]; then
    echo "and, once the WireGuard interface ${WG_INTERFACE} is up:"
    echo "    systemctl enable --now chan-gateway-wireguard-agent"
fi
if [[ -n $WG_INGRESSES ]]; then
    echo
    echo "WireGuard enrollment is on for these nodes: ${WG_INGRESS_IDS}"
    echo "Each needs its interface up with the listed key, reachable at the listed"
    echo "endpoint, with Address = ${WG_INTERFACE_ADDRESS}, and its agent running with the"
    echo "node's id as WIREGUARD_AGENT_HOST_ID and the WIREGUARD_AGENT_TOKEN written"
    echo "to /etc/chan-gateway/identity.env."
    if [[ $AGENT_INSTALLED == true && " $WG_INGRESS_IDS " != *" $PROXY_ID "* ]]; then
        echo "This node's id, ${PROXY_ID}, is not one of them: identity answers 404 to its"
        echo "agent, which then applies no peer list."
    fi
fi
echo
echo "Tail logs while bringing them up:"
echo "    journalctl -u 'chan-gateway-*' -f"
