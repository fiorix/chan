#!/usr/bin/env bash
# Drives a scratch copy of init.sh through its sign-in refusals and accepts
# without Docker: each refusal must leave .env and .secrets/ untouched and
# never print the client secret, and each accept must render the values
# identity.env carries. Needs bash, openssl and python3, as init.sh does.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
mkdir -p "${WORK}/compose" "${WORK}/gateway/scripts"
cp "${HERE}/init.sh" "${WORK}/compose/"
cp "${HERE}/../gateway/scripts/generate-admission-keypair.py" "${WORK}/gateway/scripts/"

base=$'CHAN_DOMAIN=example.test\nCHAN_GATEWAY_VERSION=0.139.0\nACME_EMAIL=ops@example.test\n'
secret=oidc-secret-c0ffee
failures=0

fail() { echo "FAIL $*"; failures=$((failures + 1)); }

reset() {
    rm -rf "${WORK}/compose/.secrets"
    printf '%s%s' "${base}" "$1" > "${WORK}/compose/.env"
    chmod 0644 "${WORK}/compose/.env"
}

run_init() { (cd "${WORK}/compose" && ./init.sh) > "${WORK}/out" 2> "${WORK}/err"; }

printed_secret() { grep -Fq -- "${secret}" "${WORK}/out" "${WORK}/err"; }

refuse() {
    local name=$1 env=$2 message=$3
    reset "${env}"
    if run_init; then
        fail "${name}: accepted"; return
    fi
    if ! grep -Fq -- "${message}" "${WORK}/err"; then
        fail "${name}: wrong error: $(cat "${WORK}/err")"; return
    fi
    if [[ -e "${WORK}/compose/.secrets" || $(stat -c %a "${WORK}/compose/.env") != 644 ]]; then
        fail "${name}: wrote before refusing"; return
    fi
    if printed_secret; then
        fail "${name}: printed the secret"; return
    fi
    echo "PASS refused before writes: ${name}"
}

accept() {
    local name=$1 env=$2
    reset "${env}"
    if ! run_init; then
        fail "${name}: refused: $(cat "${WORK}/err")"; return 1
    fi
    if printed_secret; then
        fail "${name}: printed the secret"; return 1
    fi
    echo "PASS accepted: ${name}"
}

require_line() {
    grep -Fqx -- "$1" "${WORK}/compose/.secrets/identity.env" || fail "identity.env lacks: $1"
}

oidc_with() {
    printf 'OIDC_ISSUER=%s\nOIDC_CLIENT_ID=%s\nOIDC_CLIENT_SECRET=%s\nOIDC_LABEL=%s\n' "$1" "$2" "$3" "$4"
}

issuer=https://sso.example.test/realms/main/
missing='OIDC_ISSUER, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET and OIDC_LABEL are set together or not at all; missing:'

refuse 'no provider' '' 'configure at least one sign-in provider'
refuse 'issuer alone' $'OIDC_ISSUER=https://sso.example.test\n' \
    "${missing} OIDC_CLIENT_ID OIDC_CLIENT_SECRET OIDC_LABEL"
refuse 'no secret' $'OIDC_ISSUER=https://sso.example.test\nOIDC_CLIENT_ID=x\nOIDC_LABEL=SSO\n' \
    "${missing} OIDC_CLIENT_SECRET"
refuse 'blank label' "$(oidc_with "${issuer}" chan-gateway "${secret}" '   ')"$'\n' "${missing} OIDC_LABEL"
refuse 'label alone' $'OIDC_LABEL=SSO\nGITHUB_CLIENT_ID=gh\nGITHUB_CLIENT_SECRET=ghs\n' \
    "${missing} OIDC_ISSUER OIDC_CLIENT_ID OIDC_CLIENT_SECRET"
refuse 'http issuer' "$(oidc_with http://sso.example.test chan-gateway "${secret}" SSO)"$'\n' \
    'OIDC_ISSUER must be an https URL'
for value in 'https://sso.example.test/$realm' 'https://sso.example.test/a b' 'https://sso.example.test/"main"' \
    'https://sso.example.test/\main'; do
    refuse "issuer [${value}]" "$(oidc_with "${value}" chan-gateway "${secret}" SSO)"$'\n' \
        "OIDC_ISSUER must not contain whitespace, '\$', quotes or backslashes"
done
for value in https://admin@sso.example.test https://sso.example.test/@chan; do
    refuse "issuer [${value}]" "$(oidc_with "${value}" chan-gateway "${secret}" SSO)"$'\n' \
        "OIDC_ISSUER must not contain '@'"
done
for value in 'chan$gateway' 'chan#gateway' 'chan gateway' 'chan"gateway' "chan'gateway" 'chan\gateway'; do
    refuse "client id [${value}]" "$(oidc_with "${issuer}" "${value}" "${secret}" SSO)"$'\n' \
        "OIDC_CLIENT_ID must not contain whitespace, '\$', '#', quotes or backslashes"
done
refuse 'a single quote in the secret' "$(oidc_with "${issuer}" chan-gateway "${secret}'x" SSO)"$'\n' \
    'OIDC_CLIENT_SECRET must not contain a single quote'
refuse 'a secret ending in a backslash' "$(oidc_with "${issuer}" chan-gateway "${secret}\\" SSO)"$'\n' \
    'OIDC_CLIENT_SECRET must not end with a backslash'
for value in 'Example $SSO' 'Example #1' 'Example "SSO"' "Bob's SSO" 'Example\SSO'; do
    refuse "label [${value}]" "$(oidc_with "${issuer}" chan-gateway "${secret}" "${value}")"$'\n' \
        "OIDC_LABEL must not contain '\$', '#', quotes or backslashes"
done

if accept 'OIDC alone, the label in double quotes' \
    "$(oidc_with "${issuer}" chan-gateway "${secret}" '"Example SSO"')"$'\n'; then
    require_line "OIDC_ISSUER=${issuer}"
    require_line 'OIDC_CLIENT_ID=chan-gateway'
    require_line "OIDC_CLIENT_SECRET='${secret}'"
    require_line 'OIDC_LABEL=Example SSO'
    require_line 'GITHUB_CLIENT_ID='
    [[ $(stat -c %a "${WORK}/compose/.secrets/identity.env") == 600 ]] || fail 'identity.env mode'
fi
# The secret holds every character Compose would rewrite unquoted; in
# single quotes they reach identity as typed.
odd_secret="a\$\$b \${c} #d \"e\" f\\g\\\\h${secret}"
if accept 'OIDC beside GitHub, with a secret Compose would rewrite unquoted' \
    $'GITHUB_CLIENT_ID=gh\nGITHUB_CLIENT_SECRET=ghs\n'"$(oidc_with https://sso.example.test chan-gateway "'${odd_secret}'" $'Soci\xc3\xa9t\xc3\xa9 SSO')"$'\n'; then
    require_line 'GITHUB_CLIENT_ID=gh'
    require_line "OIDC_CLIENT_SECRET='${odd_secret}'"
    require_line $'OIDC_LABEL=Soci\xc3\xa9t\xc3\xa9 SSO'
    grep -Fq "warning: OIDC_CLIENT_SECRET contains '\$\$'" "${WORK}/err" || fail "no \$\$ warning: $(cat "${WORK}/err")"
fi
if accept 'GitHub alone leaves OIDC empty' $'GITHUB_CLIENT_ID=gh\nGITHUB_CLIENT_SECRET=ghs\n'; then
    require_line 'OIDC_ISSUER='
    require_line "OIDC_CLIENT_SECRET=''"
    require_line 'OIDC_LABEL='
fi

echo "failures=${failures}"
[[ ${failures} -eq 0 ]]
