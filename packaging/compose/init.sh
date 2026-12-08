#!/usr/bin/env bash
# Generate least-privilege per-service secret files under .secrets/ for the
# all-in-one Docker Compose chan-gateway stack.
#
# Idempotent: creates .secrets/master.env once (never rotates existing keys or
# passwords unless --rotate-secrets is passed) and re-renders each service's
# scoped env file from .env + .secrets/master.env.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENV_FILE="${SCRIPT_DIR}/.env"
SECRETS_DIR="${SCRIPT_DIR}/.secrets"
MASTER_FILE="${SECRETS_DIR}/master.env"
KEYGEN_SCRIPT="${SCRIPT_DIR}/../gateway/scripts/generate-admission-keypair.py"

EXPECTED_SQLX_MIGRATION="19"
DATABASE_ROLE_POLICY_VERSION="2"

ROTATE=0

die() { printf 'error: %s\n' "$*" >&2; exit 1; }
log() { printf '>> %s\n' "$*" >&2; }

while [ $# -gt 0 ]; do
    case "$1" in
        --rotate-secrets) ROTATE=1; shift ;;
        -h|--help)
            cat <<'EOF'
Usage: ./init.sh [--rotate-secrets]

Reads .env in this directory, tightens .env to mode 0600, generates missing
internal secrets in .secrets/master.env (mode 0600), and renders scoped
per-service env files under .secrets/ for compose.yaml.

--rotate-secrets regenerates all bearers, Ed25519 signing keys, and database
passwords (hard cutover: existing Postgres volumes need manual ALTER ROLE for
chan_gateway_migrate and active browser sessions/tunnels will reconnect).
EOF
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
done

command -v openssl >/dev/null 2>&1 || die "openssl is required"
command -v python3 >/dev/null 2>&1 || die "python3 is required"
[ -f "${KEYGEN_SCRIPT}" ] || die "missing ${KEYGEN_SCRIPT}"
[ -f "${ENV_FILE}" ] || die "missing ${ENV_FILE}; copy .env.example to .env and fill in your domain, email, and sign-in provider credentials first"

# Parse simple KEY=VALUE files without executing arbitrary shell syntax.
load_kv_file() {
    local file="$1"
    local prefix="$2"
    local line key val
    while IFS= read -r line || [ -n "${line}" ]; do
        line="${line%$'\r'}"
        case "${line}" in
            ''|'#'*) continue ;;
        esac
        if [[ "${line}" != *=* ]]; then
            die "${file}: malformed line (expected KEY=VALUE)"
        fi
        key="${line%%=*}"
        val="${line#*=}"
        if [[ ! "${key}" =~ ^[A-Z][A-Z0-9_]*$ ]]; then
            die "${file}: invalid variable name '${key}'"
        fi
        if [[ "${val}" == \"*\" && "${val}" == *\" && ${#val} -ge 2 ]]; then
            val="${val:1:${#val}-2}"
        elif [[ "${val}" == \'*\' && "${val}" == *\' && ${#val} -ge 2 ]]; then
            val="${val:1:${#val}-2}"
        fi
        printf -v "${prefix}${key}" '%s' "${val}"
    done < "${file}"
}

CFG_CHAN_DOMAIN=""
CFG_CHAN_GW_HOST=""
CFG_CHAN_PROXY_ID="p1"
CFG_CHAN_PROXY_ORIGIN=""
CFG_CHAN_TUNNEL_HOST=""
CFG_CHAN_PROXY_BASE_HOST=""
CFG_CHAN_GATEWAY_VERSION=""
CFG_ACME_EMAIL=""
CFG_GITHUB_CLIENT_ID=""
CFG_GITHUB_CLIENT_SECRET=""
CFG_GOOGLE_CLIENT_ID=""
CFG_GOOGLE_CLIENT_SECRET=""
CFG_GITLAB_CLIENT_ID=""
CFG_GITLAB_CLIENT_SECRET=""
CFG_OIDC_ISSUER=""
CFG_OIDC_CLIENT_ID=""
CFG_OIDC_CLIENT_SECRET=""
CFG_OIDC_LABEL=""
CFG_MAX_DEVSERVERS_PER_USER="100"

load_kv_file "${ENV_FILE}" "CFG_"

require_hostname() {
    local name="$1"
    local value="$2"
    [ -n "${value}" ] || die "${name} must not be empty"
    if [[ ! "${value}" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)+$ ]]; then
        die "${name} must be a lowercase multi-label DNS hostname (got '${value}')"
    fi
}

require_hostname "CHAN_DOMAIN" "${CFG_CHAN_DOMAIN}"
if [ "${CFG_CHAN_DOMAIN}" = "example.com" ]; then
    die "set CHAN_DOMAIN in .env to your real domain before running init.sh"
fi

if [[ ! "${CFG_CHAN_PROXY_ID}" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]]; then
    die "CHAN_PROXY_ID must be one lowercase DNS label (got '${CFG_CHAN_PROXY_ID}')"
fi

CHAN_GW_HOST="${CFG_CHAN_GW_HOST:-gw.${CFG_CHAN_DOMAIN}}"
CHAN_PROXY_ORIGIN="${CFG_CHAN_PROXY_ORIGIN:-${CFG_CHAN_DOMAIN}}"
CHAN_PROXY_BASE_HOST="${CFG_CHAN_PROXY_BASE_HOST:-${CFG_CHAN_PROXY_ID}.${CHAN_PROXY_ORIGIN}}"
CHAN_TUNNEL_HOST="${CFG_CHAN_TUNNEL_HOST:-${CHAN_PROXY_BASE_HOST}}"

require_hostname "CHAN_GW_HOST" "${CHAN_GW_HOST}"
require_hostname "CHAN_PROXY_ORIGIN" "${CHAN_PROXY_ORIGIN}"
require_hostname "CHAN_PROXY_BASE_HOST" "${CHAN_PROXY_BASE_HOST}"
require_hostname "CHAN_TUNNEL_HOST" "${CHAN_TUNNEL_HOST}"

if [ "${CHAN_PROXY_BASE_HOST}" != "${CFG_CHAN_PROXY_ID}.${CHAN_PROXY_ORIGIN}" ]; then
    die "CHAN_PROXY_BASE_HOST (${CHAN_PROXY_BASE_HOST}) must equal <CHAN_PROXY_ID>.<CHAN_PROXY_ORIGIN> (${CFG_CHAN_PROXY_ID}.${CHAN_PROXY_ORIGIN})"
fi
if [ "${CHAN_GW_HOST}" = "${CHAN_PROXY_ORIGIN}" ] \
    || [ "${CHAN_GW_HOST}" = "${CHAN_TUNNEL_HOST}" ] \
    || [ "${CHAN_GW_HOST}" = "${CHAN_PROXY_BASE_HOST}" ]; then
    die "CHAN_GW_HOST must be distinct from CHAN_PROXY_ORIGIN, CHAN_TUNNEL_HOST, and CHAN_PROXY_BASE_HOST"
fi
case "${CHAN_GW_HOST}" in
    *."${CHAN_PROXY_BASE_HOST}")
        die "CHAN_GW_HOST (${CHAN_GW_HOST}) must not sit under *.${CHAN_PROXY_BASE_HOST}" ;;
esac

[ -n "${CFG_CHAN_GATEWAY_VERSION}" ] || die "CHAN_GATEWAY_VERSION must not be empty in .env"
if [[ ! "${CFG_CHAN_GATEWAY_VERSION}" =~ ^[A-Za-z0-9._-]+$ ]]; then
    die "CHAN_GATEWAY_VERSION contains invalid characters"
fi
[ -n "${CFG_ACME_EMAIL}" ] || die "ACME_EMAIL must not be empty in .env"
if [ "${CFG_ACME_EMAIL}" = "you@example.com" ]; then
    die "set ACME_EMAIL in .env to your real email address"
fi
if [[ ! "${CFG_ACME_EMAIL}" =~ ^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$ ]]; then
    die "ACME_EMAIL must be a plain email address without whitespace or Caddyfile syntax characters"
fi

if [[ ! "${CFG_MAX_DEVSERVERS_PER_USER}" =~ ^[1-9][0-9]*$ ]]; then
    die "MAX_DEVSERVERS_PER_USER must be a positive integer"
fi

check_oauth_pair() {
    local provider="$1" id="$2" secret="$3"
    if [ -n "${id}" ] && [ -z "${secret}" ]; then
        die "${provider}_CLIENT_ID is set without ${provider}_CLIENT_SECRET"
    fi
    if [ -z "${id}" ] && [ -n "${secret}" ]; then
        die "${provider}_CLIENT_SECRET is set without ${provider}_CLIENT_ID"
    fi
    case "${secret}" in
        *'$$'*)
            log "warning: ${provider}_CLIENT_SECRET contains '\$\$'; init.sh reads .env literally without Compose dollar-escaping" ;;
    esac
}

check_oauth_pair "GITHUB" "${CFG_GITHUB_CLIENT_ID}" "${CFG_GITHUB_CLIENT_SECRET}"
check_oauth_pair "GOOGLE" "${CFG_GOOGLE_CLIENT_ID}" "${CFG_GOOGLE_CLIENT_SECRET}"
check_oauth_pair "GITLAB" "${CFG_GITLAB_CLIENT_ID}" "${CFG_GITLAB_CLIENT_SECRET}"

# OpenID Connect takes all four values or none, as identity does, which
# counts a value of only whitespace as unset. The issuer, client id and
# label go into .secrets/identity.env unquoted, where Compose reads `$` as
# interpolation, ` #` as the start of a comment, and quotes and
# backslashes as quoting, so a value holding one would reach identity
# changed; none needs one. The secret is the issuer's to choose, so it is
# written single-quoted, which Compose's env-file parser
# (compose-go dotenv, extractVarValue) reads literally except that a
# backslash before a quote escapes it: the secret may hold anything but a
# single quote and a final backslash. An issuer holding '@' is refused
# here as identity refuses it, for user info can hide the host the URL
# names. Identity checks the rest of each value's rule at startup.
check_oidc() {
    local name value present=() missing=()
    for name in OIDC_ISSUER OIDC_CLIENT_ID OIDC_CLIENT_SECRET OIDC_LABEL; do
        value="CFG_${name}"
        value="${!value}"
        if [ -n "${value//[[:space:]]/}" ]; then
            present+=("${name}")
        else
            missing+=("${name}")
        fi
    done
    [ "${#present[@]}" -gt 0 ] || return 0
    if [ "${#missing[@]}" -gt 0 ]; then
        die "OIDC_ISSUER, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET and OIDC_LABEL are set together or not at all; missing: ${missing[*]}"
    fi
    case "${CFG_OIDC_ISSUER}" in
        https://*) ;;
        *) die "OIDC_ISSUER must be an https URL" ;;
    esac
    case "${CFG_OIDC_ISSUER}" in
        *[[:space:]\$\"\'\\]*)
            die "OIDC_ISSUER must not contain whitespace, '\$', quotes or backslashes" ;;
        *@*) die "OIDC_ISSUER must not contain '@'" ;;
    esac
    case "${CFG_OIDC_CLIENT_ID}" in
        *[[:space:]\$#\"\'\\]*)
            die "OIDC_CLIENT_ID must not contain whitespace, '\$', '#', quotes or backslashes" ;;
    esac
    case "${CFG_OIDC_LABEL}" in
        *[\$#\"\'\\]*)
            die "OIDC_LABEL must not contain '\$', '#', quotes or backslashes" ;;
    esac
    case "${CFG_OIDC_CLIENT_SECRET}" in
        *\'*) die "OIDC_CLIENT_SECRET must not contain a single quote" ;;
        *\\) die "OIDC_CLIENT_SECRET must not end with a backslash" ;;
    esac
    case "${CFG_OIDC_CLIENT_SECRET}" in
        *'$$'*)
            log "warning: OIDC_CLIENT_SECRET contains '\$\$'; init.sh reads .env literally without Compose dollar-escaping" ;;
    esac
}

check_oidc

if [ -z "${CFG_GITHUB_CLIENT_ID}" ] && [ -z "${CFG_GOOGLE_CLIENT_ID}" ] && [ -z "${CFG_GITLAB_CLIENT_ID}" ] \
    && [ -z "${CFG_OIDC_ISSUER//[[:space:]]/}" ]; then
    die "configure at least one sign-in provider (GITHUB, GOOGLE, GITLAB, or the four OIDC_ values) in .env"
fi

umask 077
chmod 0600 "${ENV_FILE}"
mkdir -p "${SECRETS_DIR}"
chmod 0700 "${SECRETS_DIR}"

write_secret_file() {
    local path="$1"
    local tmp="${path}.tmp.$$"
    cat > "${tmp}"
    chmod 0600 "${tmp}"
    mv "${tmp}" "${path}"
}

generate_ed25519_pair() {
    local priv_var="$1" pub_var="$2"
    local out priv pub
    out="$(python3 "${KEYGEN_SCRIPT}")"
    priv="$(printf '%s\n' "${out}" | sed -n '1p')"
    pub="$(printf '%s\n' "${out}" | sed -n '2p')"
    [ -n "${priv}" ] && [ -n "${pub}" ] || die "failed to generate Ed25519 keypair"
    printf -v "${priv_var}" '%s' "${priv}"
    printf -v "${pub_var}" '%s' "${pub}"
}

if [ "${ROTATE}" = "1" ] || [ ! -f "${MASTER_FILE}" ]; then
    if [ -f "${MASTER_FILE}" ]; then
        log "rotating internal secrets in ${MASTER_FILE} (existing Postgres passwords will require a fresh volume or manual ALTER ROLE)"
    else
        log "generating initial internal secrets in ${MASTER_FILE}"
    fi

    SEC_DB_MIGRATE_PASSWORD="$(openssl rand -hex 24)"
    SEC_DB_IDENTITY_PASSWORD="$(openssl rand -hex 24)"
    SEC_DB_PROFILE_PASSWORD="$(openssl rand -hex 24)"
    SEC_PROFILE_AUTH_TOKEN="$(openssl rand -hex 32)"
    SEC_PROFILE_ADMIN_TOKEN="$(openssl rand -hex 32)"
    SEC_IDENTITY_INTERNAL_TOKEN="$(openssl rand -hex 32)"
    SEC_IDENTITY_SESSION_INTERNAL_TOKEN="$(openssl rand -hex 32)"
    SEC_IDENTITY_ADMIN_TOKEN="$(openssl rand -hex 32)"
    SEC_IDENTITY_ACCOUNT_ADMIN_TOKEN="$(openssl rand -hex 32)"
    SEC_DEVSERVER_OPERATOR_ADMIN_TOKEN="$(openssl rand -hex 32)"
    SEC_DEVSERVER_IDENTITY_ADMIN_TOKEN="$(openssl rand -hex 32)"
    SEC_DEVSERVER_PROFILE_ADMIN_TOKEN="$(openssl rand -hex 32)"
    SEC_DEVSERVER_PROXY_TOKEN="$(openssl rand -hex 32)"
    generate_ed25519_pair SEC_ADMISSION_SIGNING_KEY SEC_ADMISSION_VERIFYING_KEY
    generate_ed25519_pair SEC_ENTRY_SIGNING_KEY SEC_ENTRY_VERIFYING_KEY

    write_secret_file "${MASTER_FILE}" <<EOF
DB_MIGRATE_PASSWORD=${SEC_DB_MIGRATE_PASSWORD}
DB_IDENTITY_PASSWORD=${SEC_DB_IDENTITY_PASSWORD}
DB_PROFILE_PASSWORD=${SEC_DB_PROFILE_PASSWORD}
PROFILE_AUTH_TOKEN=${SEC_PROFILE_AUTH_TOKEN}
PROFILE_ADMIN_TOKEN=${SEC_PROFILE_ADMIN_TOKEN}
IDENTITY_INTERNAL_TOKEN=${SEC_IDENTITY_INTERNAL_TOKEN}
IDENTITY_SESSION_INTERNAL_TOKEN=${SEC_IDENTITY_SESSION_INTERNAL_TOKEN}
IDENTITY_ADMIN_TOKEN=${SEC_IDENTITY_ADMIN_TOKEN}
IDENTITY_ACCOUNT_ADMIN_TOKEN=${SEC_IDENTITY_ACCOUNT_ADMIN_TOKEN}
DEVSERVER_OPERATOR_ADMIN_TOKEN=${SEC_DEVSERVER_OPERATOR_ADMIN_TOKEN}
DEVSERVER_IDENTITY_ADMIN_TOKEN=${SEC_DEVSERVER_IDENTITY_ADMIN_TOKEN}
DEVSERVER_PROFILE_ADMIN_TOKEN=${SEC_DEVSERVER_PROFILE_ADMIN_TOKEN}
DEVSERVER_PROXY_TOKEN=${SEC_DEVSERVER_PROXY_TOKEN}
ADMISSION_SIGNING_KEY=${SEC_ADMISSION_SIGNING_KEY}
ADMISSION_VERIFYING_KEY=${SEC_ADMISSION_VERIFYING_KEY}
ENTRY_SIGNING_KEY=${SEC_ENTRY_SIGNING_KEY}
ENTRY_VERIFYING_KEY=${SEC_ENTRY_VERIFYING_KEY}
EOF
else
    log "reusing existing internal secrets from ${MASTER_FILE}"
fi

load_kv_file "${MASTER_FILE}" "SEC_"

for req in \
    SEC_DB_MIGRATE_PASSWORD SEC_DB_IDENTITY_PASSWORD SEC_DB_PROFILE_PASSWORD \
    SEC_PROFILE_AUTH_TOKEN SEC_PROFILE_ADMIN_TOKEN \
    SEC_IDENTITY_INTERNAL_TOKEN SEC_IDENTITY_SESSION_INTERNAL_TOKEN \
    SEC_IDENTITY_ADMIN_TOKEN SEC_IDENTITY_ACCOUNT_ADMIN_TOKEN \
    SEC_DEVSERVER_OPERATOR_ADMIN_TOKEN SEC_DEVSERVER_IDENTITY_ADMIN_TOKEN \
    SEC_DEVSERVER_PROFILE_ADMIN_TOKEN SEC_DEVSERVER_PROXY_TOKEN \
    SEC_ADMISSION_SIGNING_KEY SEC_ADMISSION_VERIFYING_KEY \
    SEC_ENTRY_SIGNING_KEY SEC_ENTRY_VERIFYING_KEY; do
    [ -n "${!req:-}" ] || die "missing ${req#SEC_} in ${MASTER_FILE}"
done

MIGRATE_DB_URL="postgres://chan_gateway_migrate:${SEC_DB_MIGRATE_PASSWORD}@127.0.0.1:5432/chan_gateway"
IDENTITY_DB_URL="postgres://chan_gateway_identity:${SEC_DB_IDENTITY_PASSWORD}@127.0.0.1:5432/chan_gateway"
PROFILE_DB_URL="postgres://chan_gateway_profile:${SEC_DB_PROFILE_PASSWORD}@127.0.0.1:5432/chan_gateway"

write_secret_file "${SECRETS_DIR}/caddy.env" <<EOF
ACME_EMAIL=${CFG_ACME_EMAIL}
CHAN_GW_HOST=${CHAN_GW_HOST}
CHAN_TUNNEL_HOST=${CHAN_TUNNEL_HOST}
CHAN_PROXY_BASE_HOST=${CHAN_PROXY_BASE_HOST}
CHAN_IDENTITY_UPSTREAM=127.0.0.1:7000
CHAN_PROXY_UPSTREAM=127.0.0.1:7002
CHAN_TUNNEL_UPSTREAM=127.0.0.1:7100
CHAN_TLS_ASK_UPSTREAM=127.0.0.1:7005
EOF

write_secret_file "${SECRETS_DIR}/postgres.env" <<EOF
POSTGRES_USER=chan_gateway_migrate
POSTGRES_DB=chan_gateway
POSTGRES_PASSWORD=${SEC_DB_MIGRATE_PASSWORD}
PGDATA=/var/lib/postgresql/data/pgdata
EOF

write_secret_file "${SECRETS_DIR}/db-prepare.env" <<EOF
DATABASE_URL=${MIGRATE_DB_URL}
IDENTITY_DATABASE_PASSWORD=${SEC_DB_IDENTITY_PASSWORD}
PROFILE_DATABASE_PASSWORD=${SEC_DB_PROFILE_PASSWORD}
EOF

write_secret_file "${SECRETS_DIR}/db-migrate.env" <<EOF
DATABASE_URL=${MIGRATE_DB_URL}
CHAN_GATEWAY_MIGRATIONS=only
EOF

write_secret_file "${SECRETS_DIR}/db-reconcile.env" <<EOF
DATABASE_URL=${MIGRATE_DB_URL}
EXPECTED_SQLX_MIGRATION=${EXPECTED_SQLX_MIGRATION}
DATABASE_ROLE_POLICY_VERSION=${DATABASE_ROLE_POLICY_VERSION}
EOF

write_secret_file "${SECRETS_DIR}/profile.env" <<EOF
BIND_ADDR=127.0.0.1:7001
CHAN_GATEWAY_MIGRATIONS=external
DATABASE_URL=${PROFILE_DB_URL}
PROFILE_AUTH_TOKEN=${SEC_PROFILE_AUTH_TOKEN}
PROFILE_ADMIN_TOKEN=${SEC_PROFILE_ADMIN_TOKEN}
DEVSERVER_ADMIN_URL=http://127.0.0.1:7003
DEVSERVER_PROFILE_ADMIN_TOKEN=${SEC_DEVSERVER_PROFILE_ADMIN_TOKEN}
EOF

write_secret_file "${SECRETS_DIR}/identity.env" <<EOF
BIND_ADDR=127.0.0.1:7000
INTERNAL_BIND_ADDR=127.0.0.1:7004
CHAN_GATEWAY_MIGRATIONS=external
DATABASE_URL=${IDENTITY_DB_URL}
BASE_URL=https://${CHAN_GW_HOST}
DEVSERVER_PROXY_ORIGIN=https://${CHAN_PROXY_ORIGIN}
DEVSERVER_TUNNEL_ORIGIN=https://${CHAN_TUNNEL_HOST}
COOKIE_SECURE=true
PROFILE_SERVICE_URL=http://127.0.0.1:7001
PROFILE_AUTH_TOKEN=${SEC_PROFILE_AUTH_TOKEN}
PROFILE_ADMIN_TOKEN=${SEC_PROFILE_ADMIN_TOKEN}
DEVSERVER_POLICY_REQUIRED=false
DEVSERVER_ADMIN_URL=http://127.0.0.1:7003
DEVSERVER_IDENTITY_ADMIN_TOKEN=${SEC_DEVSERVER_IDENTITY_ADMIN_TOKEN}
IDENTITY_INTERNAL_TOKEN=${SEC_IDENTITY_INTERNAL_TOKEN}
IDENTITY_SESSION_INTERNAL_TOKEN=${SEC_IDENTITY_SESSION_INTERNAL_TOKEN}
IDENTITY_ADMIN_TOKEN=${SEC_IDENTITY_ADMIN_TOKEN}
IDENTITY_ACCOUNT_ADMIN_TOKEN=${SEC_IDENTITY_ACCOUNT_ADMIN_TOKEN}
DEVSERVER_ADMISSION_SIGNING_KEY=${SEC_ADMISSION_SIGNING_KEY}
DEVSERVER_ADMISSION_VERIFYING_KEYS=${SEC_ADMISSION_VERIFYING_KEY}
DEVSERVER_ENTRY_SIGNING_KEY=${SEC_ENTRY_SIGNING_KEY}
GITHUB_CLIENT_ID=${CFG_GITHUB_CLIENT_ID}
GITHUB_CLIENT_SECRET=${CFG_GITHUB_CLIENT_SECRET}
GOOGLE_CLIENT_ID=${CFG_GOOGLE_CLIENT_ID}
GOOGLE_CLIENT_SECRET=${CFG_GOOGLE_CLIENT_SECRET}
GITLAB_CLIENT_ID=${CFG_GITLAB_CLIENT_ID}
GITLAB_CLIENT_SECRET=${CFG_GITLAB_CLIENT_SECRET}
OIDC_ISSUER=${CFG_OIDC_ISSUER}
OIDC_CLIENT_ID=${CFG_OIDC_CLIENT_ID}
OIDC_CLIENT_SECRET='${CFG_OIDC_CLIENT_SECRET}'
OIDC_LABEL=${CFG_OIDC_LABEL}
EOF

write_secret_file "${SECRETS_DIR}/devserver-control.env" <<EOF
BIND_ADDR=127.0.0.1:7003
PROXY_BIND_ADDR=127.0.0.1:7101
DEVSERVER_OPERATOR_ADMIN_TOKENS=${SEC_DEVSERVER_OPERATOR_ADMIN_TOKEN}
DEVSERVER_IDENTITY_ADMIN_TOKENS=${SEC_DEVSERVER_IDENTITY_ADMIN_TOKEN}
DEVSERVER_PROFILE_ADMIN_TOKENS=${SEC_DEVSERVER_PROFILE_ADMIN_TOKEN}
DEVSERVER_PROXY_CREDENTIALS=${CFG_CHAN_PROXY_ID}=${SEC_DEVSERVER_PROXY_TOKEN}
DEVSERVER_ADMISSION_VERIFYING_KEYS=${SEC_ADMISSION_VERIFYING_KEY}
DEVSERVER_PROXY_BASE_URL_TEMPLATE=https://{proxy_id}.${CHAN_PROXY_ORIGIN}
MAX_DEVSERVERS_PER_USER=${CFG_MAX_DEVSERVERS_PER_USER}
EOF

write_secret_file "${SECRETS_DIR}/devserver-proxy.env" <<EOF
BIND_ADDR=127.0.0.1:7002
TUNNEL_BIND_ADDR=127.0.0.1:7100
TLS_ASK_BIND_ADDR=127.0.0.1:7005
IDENTITY_URL=http://127.0.0.1:7004
IDENTITY_INTERNAL_TOKEN=${SEC_IDENTITY_INTERNAL_TOKEN}
IDENTITY_PUBLIC_ORIGIN=https://${CHAN_GW_HOST}
DASHBOARD_URL=https://${CHAN_GW_HOST}/workspaces
DEVSERVER_TUNNEL_ORIGIN=https://${CHAN_TUNNEL_HOST}
DEVSERVER_PROXY_ID=${CFG_CHAN_PROXY_ID}
DEVSERVER_PROXY_BASE_URL=https://${CHAN_PROXY_BASE_HOST}
DEVSERVER_CONTROL_URL=http://127.0.0.1:7101
DEVSERVER_PROXY_TOKEN=${SEC_DEVSERVER_PROXY_TOKEN}
DEVSERVER_ENTRY_VERIFYING_KEYS=${SEC_ENTRY_VERIFYING_KEY}
DEVSERVER_ADMISSION_VERIFYING_KEYS=${SEC_ADMISSION_VERIFYING_KEY}
FORWARDED_PROTO=https
EOF

write_secret_file "${SECRETS_DIR}/admin.env" <<EOF
CHAN_ADMIN_PROFILE_URL=http://127.0.0.1:7001
CHAN_ADMIN_WORKSPACE_URL=http://127.0.0.1:7003
CHAN_ADMIN_IDENTITY_URL=http://127.0.0.1:7004
CHAN_ADMIN_PROFILE_TOKEN=${SEC_PROFILE_ADMIN_TOKEN}
CHAN_ADMIN_OPERATOR_TOKEN=${SEC_DEVSERVER_OPERATOR_ADMIN_TOKEN}
CHAN_ADMIN_IDENTITY_TOKEN=${SEC_IDENTITY_ADMIN_TOKEN}
EOF

log "rendered scoped env files under ${SECRETS_DIR}"
log "  dashboard:     https://${CHAN_GW_HOST}"
log "  tunnel origin: https://${CHAN_TUNNEL_HOST}/v1/tunnel"
log "  tenants:       https://<owner>--<disc>.${CHAN_PROXY_BASE_HOST}"
log "next: docker compose up -d"
