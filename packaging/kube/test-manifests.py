#!/usr/bin/env python3
"""Validate the security boundaries encoded by the gateway manifests."""

from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import re

import yaml


ROOT = Path(__file__).resolve().parents[2]
KUBE = ROOT / "packaging" / "kube"
COMPOSE = ROOT / "packaging" / "compose"


def load_documents(path: Path) -> list[dict[str, Any]]:
    with path.open(encoding="utf-8") as stream:
        return [doc for doc in yaml.safe_load_all(stream) if doc]


def one(path: Path, kind: str) -> dict[str, Any]:
    matches = [doc for doc in load_documents(path) if doc.get("kind") == kind]
    assert len(matches) == 1, f"{path}: expected one {kind}, found {len(matches)}"
    return matches[0]


def projected_secrets(
    deployment: dict[str, Any], *, require_gateway_config: bool = True
) -> dict[str, tuple[str, str]]:
    pod = deployment["spec"]["template"]["spec"]
    assert pod.get("automountServiceAccountToken") is False
    container = pod["containers"][0]
    config_maps = {
        source["configMapRef"]["name"]
        for source in container.get("envFrom", [])
        if "configMapRef" in source
    }
    if require_gateway_config:
        assert config_maps == {"chan-gateway-config"}
    for source in container.get("envFrom", []):
        assert "secretRef" not in source, "whole-Secret envFrom is forbidden"
    result = {}
    for item in container.get("env", []):
        ref = item.get("valueFrom", {}).get("secretKeyRef")
        if ref:
            result[item["name"]] = (ref["name"], ref["key"])
    return result


def container_env(container: dict[str, Any]) -> dict[str, dict[str, Any]]:
    return {item["name"]: item for item in container.get("env", [])}


def secret_refs(container: dict[str, Any]) -> dict[str, tuple[str, str]]:
    result = {}
    for name, item in container_env(container).items():
        ref = item.get("valueFrom", {}).get("secretKeyRef")
        if ref:
            result[name] = (ref["name"], ref["key"])
    return result


def optional_secret_refs(container: dict[str, Any]) -> set[str]:
    """The variables whose Secret key may be absent, `optional: true`."""
    result = set()
    for name, item in container_env(container).items():
        ref = item.get("valueFrom", {}).get("secretKeyRef")
        if ref and "optional" in ref:
            assert ref["optional"] is True, f"{name}: optional must be true or left out"
            result.add(name)
    return result


# A cluster signs in through GitHub, OpenID Connect, or both, so each
# provider key is optional and the Secret carries only the ones in use.
# Every other projected key stays required.
SIGN_IN_KEYS = {
    "GITHUB_CLIENT_ID",
    "GITHUB_CLIENT_SECRET",
    "OIDC_ISSUER",
    "OIDC_CLIENT_ID",
    "OIDC_CLIENT_SECRET",
    "OIDC_LABEL",
}


expected = {
    "profile": {
        "DATABASE_URL",
        "PROFILE_AUTH_TOKEN",
        "PROFILE_ADMIN_TOKEN",
        "DEVSERVER_PROFILE_ADMIN_TOKEN",
    },
    "identity": {
        "DATABASE_URL",
        "PROFILE_AUTH_TOKEN",
        "PROFILE_ADMIN_TOKEN",
        "IDENTITY_INTERNAL_TOKEN",
        "IDENTITY_SESSION_INTERNAL_TOKEN",
        "DEVSERVER_ADMISSION_SIGNING_KEY",
        "DEVSERVER_ADMISSION_VERIFYING_KEYS",
        "DEVSERVER_ENTRY_SIGNING_KEY",
        "IDENTITY_ADMIN_TOKEN",
        "IDENTITY_ACCOUNT_ADMIN_TOKEN",
        "DEVSERVER_IDENTITY_ADMIN_TOKEN",
        *SIGN_IN_KEYS,
    },
    "devserver-control": {
        "DEVSERVER_OPERATOR_ADMIN_TOKENS",
        "DEVSERVER_IDENTITY_ADMIN_TOKENS",
        "DEVSERVER_PROFILE_ADMIN_TOKENS",
        "DEVSERVER_PROXY_CREDENTIALS",
        "DEVSERVER_ADMISSION_VERIFYING_KEYS",
    },
    "devserver-proxy": {
        "IDENTITY_INTERNAL_TOKEN",
        "DEVSERVER_ENTRY_VERIFYING_KEYS",
        "DEVSERVER_ADMISSION_VERIFYING_KEYS",
        "DEVSERVER_PROXY_TOKEN",
    },
}

for manifest_name in (
    "secret.example.yaml",
    "identity.yaml",
    "profile.yaml",
    "devserver-control.yaml",
    "devserver-proxy.yaml",
):
    manifest_text = (KUBE / manifest_name).read_text(encoding="utf-8")
    assert "DEVSERVER_ADMIN_TOKEN" not in manifest_text
    assert "CHAN_ADMIN_TOKEN" not in manifest_text

for workload, keys in expected.items():
    deployment = one(KUBE / f"{workload}.yaml", "Deployment")
    refs = projected_secrets(deployment)
    assert set(refs) == keys, f"{workload}: unexpected projected keys {set(refs) ^ keys}"
    for variable, (secret, key) in refs.items():
        assert secret == f"chan-gateway-{workload}", f"{workload}: {variable} uses {secret}"
        assert variable == key, f"{workload}: {variable} projects key {key}"
    optional = optional_secret_refs(deployment["spec"]["template"]["spec"]["containers"][0])
    want_optional = SIGN_IN_KEYS if workload == "identity" else set()
    assert optional == want_optional, f"{workload}: optional keys {optional ^ want_optional}"

    if workload in {"identity", "profile"}:
        pod = deployment["spec"]["template"]["spec"]
        app_env = container_env(pod["containers"][0])
        assert app_env["CHAN_GATEWAY_MIGRATIONS"]["value"] == "external"
        assert len(pod.get("initContainers", [])) == 1
        wait_refs = secret_refs(pod["initContainers"][0])
        assert wait_refs == {
            "DATABASE_URL": (f"chan-gateway-{workload}", "DATABASE_URL")
        }
        assert "chan-gateway-migrate" not in str(deployment), (
            f"{workload}: database-owner Secret leaked into app workload"
        )
        wait_env = container_env(pod["initContainers"][0])
        for variable in ("EXPECTED_SQLX_MIGRATION", "DATABASE_ROLE_POLICY_VERSION"):
            assert wait_env[variable]["valueFrom"]["configMapKeyRef"] == {
                "name": "chan-gateway-config",
                "key": variable,
            }
        wait_command = "\n".join(pod["initContainers"][0]["command"])
        assert "chan_gateway_deployment_state" in wait_command
        assert "to_regclass" not in wait_command

identity_deployment = one(KUBE / "identity.yaml", "Deployment")
identity_container = identity_deployment["spec"]["template"]["spec"]["containers"][0]
identity_env = container_env(identity_container)
assert identity_env["INTERNAL_BIND_ADDR"]["value"] == "0.0.0.0:7004"
assert {
    port["name"]: port["containerPort"] for port in identity_container["ports"]
} == {"public": 7000, "internal": 7004}

identity_services = {
    document["metadata"]["name"]: document
    for document in load_documents(KUBE / "identity.yaml")
    if document["kind"] == "Service"
}
assert set(identity_services) == {
    "chan-gateway-identity",
    "chan-gateway-identity-internal",
}
assert identity_services["chan-gateway-identity"]["spec"]["ports"] == [
    {"name": "public", "port": 7000, "targetPort": 7000}
]
assert identity_services["chan-gateway-identity-internal"]["spec"]["ports"] == [
    {"name": "internal", "port": 7004, "targetPort": 7004}
]

proxy_deployment = one(KUBE / "devserver-proxy.yaml", "Deployment")
proxy_container = proxy_deployment["spec"]["template"]["spec"]["containers"][0]
proxy_env = container_env(proxy_container)
assert proxy_env["TLS_ASK_BIND_ADDR"]["value"] == "0.0.0.0:7005"
assert {
    port["name"]: port["containerPort"] for port in proxy_container["ports"]
} == {"http": 7002, "tunnel": 7100, "tls-ask": 7005}

proxy_services = {
    document["metadata"]["name"]: document
    for document in load_documents(KUBE / "devserver-proxy.yaml")
    if document["kind"] == "Service"
}
assert set(proxy_services) == {
    "chan-gateway-devserver-proxy",
    "chan-gateway-devserver-proxy-tls-ask",
}
assert proxy_services["chan-gateway-devserver-proxy"]["spec"]["ports"] == [
    {"name": "http", "port": 7002, "targetPort": 7002},
    {"name": "tunnel", "port": 7100, "targetPort": 7100},
]
assert proxy_services["chan-gateway-devserver-proxy-tls-ask"]["spec"]["ports"] == [
    {"name": "tls-ask", "port": 7005, "targetPort": 7005},
]

caddy_config = one(KUBE / "caddy.yaml", "ConfigMap")
compose_caddyfile = (COMPOSE / "Caddyfile").read_text(encoding="utf-8")
assert caddy_config["data"]["Caddyfile"] == compose_caddyfile
caddy_deployment = one(KUBE / "caddy.yaml", "Deployment")
caddy_pod_meta = caddy_deployment["spec"]["template"]["metadata"]
assert caddy_pod_meta["labels"]["networking.chan.app/edge"] == "true"
caddy_pod_spec = caddy_deployment["spec"]["template"]["spec"]
assert caddy_pod_spec.get("automountServiceAccountToken") is False
assert caddy_pod_spec["securityContext"]["runAsNonRoot"] is True
assert caddy_pod_spec["securityContext"]["runAsUser"] == 10001
assert caddy_pod_spec["securityContext"]["seccompProfile"] == {"type": "RuntimeDefault"}
assert projected_secrets(caddy_deployment, require_gateway_config=False) == {}
caddy_container = caddy_pod_spec["containers"][0]
assert caddy_container["image"] == "caddy:2.11.9-alpine"
assert caddy_container["securityContext"]["allowPrivilegeEscalation"] is False
assert caddy_container["securityContext"]["readOnlyRootFilesystem"] is True
assert caddy_container["securityContext"]["capabilities"] == {"drop": ["ALL"]}
assert {port["name"]: port["containerPort"] for port in caddy_container["ports"]} == {
    "http": 8080,
    "https": 8443,
}
caddy_env = container_env(caddy_container)
assert caddy_env["CHAN_IDENTITY_UPSTREAM"]["value"] == "chan-gateway-identity:7000"
assert caddy_env["CHAN_PROXY_UPSTREAM"]["value"] == "chan-gateway-devserver-proxy:7002"
assert caddy_env["CHAN_TUNNEL_UPSTREAM"]["value"] == "chan-gateway-devserver-proxy:7100"
assert (
    caddy_env["CHAN_TLS_ASK_UPSTREAM"]["value"]
    == "chan-gateway-devserver-proxy-tls-ask:7005"
)

postgres_refs = projected_secrets(
    one(KUBE / "postgres.yaml", "Deployment"), require_gateway_config=False
)
assert postgres_refs == {
    "POSTGRES_PASSWORD": ("chan-gateway-postgres", "POSTGRES_PASSWORD"),
}

postgres = one(KUBE / "postgres.yaml", "Deployment")["spec"]["template"]["spec"]
assert {volume["name"] for volume in postgres.get("volumes", [])} == {"data"}, (
    "Postgres must not receive app-role scripts or secrets"
)

secret_docs = {
    doc["metadata"]["name"]: set(doc.get("stringData", {}))
    for doc in load_documents(KUBE / "secret.example.yaml")
}
expected_secrets = {f"chan-gateway-{name}": keys for name, keys in expected.items()}
expected_secrets["chan-gateway-postgres"] = {"POSTGRES_PASSWORD"}
expected_secrets["chan-gateway-migrate"] = {
    "DATABASE_URL",
    "IDENTITY_DATABASE_PASSWORD",
    "PROFILE_DATABASE_PASSWORD",
}
expected_secrets["chan-gateway-operator"] = {
    "CHAN_ADMIN_PROFILE_TOKEN",
    "CHAN_ADMIN_IDENTITY_TOKEN",
    "CHAN_ADMIN_OPERATOR_TOKEN",
}
# The example carries the required keys exactly. Sign-in keys may be
# present or commented out, as the operator picks providers.
assert secret_docs.keys() == expected_secrets.keys()
for name, keys in secret_docs.items():
    want = expected_secrets[name]
    missing, unknown = want - SIGN_IN_KEYS - keys, keys - want
    assert not missing and not unknown, f"{name}: missing {sorted(missing)}, unknown {sorted(unknown)}"

secret_data = {
    doc["metadata"]["name"]: doc.get("stringData", {})
    for doc in load_documents(KUBE / "secret.example.yaml")
}
assert urlsplit(secret_data["chan-gateway-migrate"]["DATABASE_URL"]).username == (
    "chan_gateway_migrate"
)
assert urlsplit(secret_data["chan-gateway-identity"]["DATABASE_URL"]).username == (
    "chan_gateway_identity"
)
assert urlsplit(secret_data["chan-gateway-profile"]["DATABASE_URL"]).username == (
    "chan_gateway_profile"
)

control_secret = secret_data["chan-gateway-devserver-control"]
admission_ring = control_secret["DEVSERVER_ADMISSION_VERIFYING_KEYS"].split(";")
assert 1 <= len(admission_ring) <= 2
assert len(admission_ring) == len(set(admission_ring))
assert secret_data["chan-gateway-identity"]["DEVSERVER_ADMISSION_VERIFYING_KEYS"].split(
    ";"
) == admission_ring
control_rings = {
    scope: control_secret[f"DEVSERVER_{scope}_ADMIN_TOKENS"].split(";")
    for scope in ("OPERATOR", "IDENTITY", "PROFILE")
}
assert all(1 <= len(ring) <= 2 and len(ring) == len(set(ring)) for ring in control_rings.values())
assert len({token for ring in control_rings.values() for token in ring}) == sum(
    len(ring) for ring in control_rings.values()
)
assert secret_data["chan-gateway-identity"]["DEVSERVER_IDENTITY_ADMIN_TOKEN"] in control_rings[
    "IDENTITY"
]
assert secret_data["chan-gateway-profile"]["DEVSERVER_PROFILE_ADMIN_TOKEN"] in control_rings[
    "PROFILE"
]
operator_secret = secret_data["chan-gateway-operator"]
assert operator_secret["CHAN_ADMIN_OPERATOR_TOKEN"] in control_rings["OPERATOR"]
assert operator_secret["CHAN_ADMIN_PROFILE_TOKEN"] == secret_data["chan-gateway-profile"][
    "PROFILE_ADMIN_TOKEN"
]
assert operator_secret["CHAN_ADMIN_IDENTITY_TOKEN"] == secret_data["chan-gateway-identity"][
    "IDENTITY_ADMIN_TOKEN"
]
identity_auth_tokens = [
    secret_data["chan-gateway-identity"][name]
    for name in (
        "IDENTITY_INTERNAL_TOKEN",
        "IDENTITY_SESSION_INTERNAL_TOKEN",
        "IDENTITY_ADMIN_TOKEN",
        "IDENTITY_ACCOUNT_ADMIN_TOKEN",
    )
]
assert len(identity_auth_tokens) == len(set(identity_auth_tokens))

migration_jobs = {
    job["metadata"]["name"]: job
    for job in (
        one(KUBE / "database-prepare.yaml", "Job"),
        one(KUBE / "migrate.yaml", "Job"),
        one(KUBE / "database-reconcile.yaml", "Job"),
    )
}
assert set(migration_jobs) == {
    "chan-gateway-database-prepare",
    "chan-gateway-database-migrate",
    "chan-gateway-database-reconcile",
}
for job in migration_jobs.values():
    pod = job["spec"]["template"]["spec"]
    assert pod["automountServiceAccountToken"] is False
    assert pod["restartPolicy"] == "OnFailure"

prepare_container = migration_jobs["chan-gateway-database-prepare"]["spec"]["template"][
    "spec"
]["containers"][0]
assert secret_refs(prepare_container) == {
    "DATABASE_URL": ("chan-gateway-migrate", "DATABASE_URL"),
    "IDENTITY_DATABASE_PASSWORD": (
        "chan-gateway-migrate",
        "IDENTITY_DATABASE_PASSWORD",
    ),
    "PROFILE_DATABASE_PASSWORD": (
        "chan-gateway-migrate",
        "PROFILE_DATABASE_PASSWORD",
    ),
}
migration_container = migration_jobs["chan-gateway-database-migrate"]["spec"]["template"][
    "spec"
]["containers"][0]
migration_main_env = container_env(migration_container)
assert secret_refs(migration_container) == {
    "DATABASE_URL": ("chan-gateway-migrate", "DATABASE_URL")
}
assert migration_main_env["CHAN_GATEWAY_MIGRATIONS"]["value"] == "only"
assert set(migration_main_env) == {"DATABASE_URL", "CHAN_GATEWAY_MIGRATIONS"}

reconcile_container = migration_jobs["chan-gateway-database-reconcile"]["spec"][
    "template"
]["spec"]["containers"][0]
assert secret_refs(reconcile_container) == {
    "DATABASE_URL": ("chan-gateway-migrate", "DATABASE_URL")
}
reconcile_env = container_env(reconcile_container)
for variable in ("EXPECTED_SQLX_MIGRATION", "DATABASE_ROLE_POLICY_VERSION"):
    assert reconcile_env[variable]["valueFrom"]["configMapKeyRef"] == {
        "name": "chan-gateway-config",
        "key": variable,
    }

roles_config = one(KUBE / "database-roles.yaml", "ConfigMap")
for script_name in ("prepare-database-roles.sh", "reconcile-database-roles.sh"):
    script = (
        ROOT / "packaging" / "gateway" / "scripts" / script_name
    ).read_text(encoding="utf-8")
    assert roles_config["data"][script_name] == script

config = one(KUBE / "config.yaml", "ConfigMap")["data"]
assert int(config["MAX_DEVSERVERS_PER_USER"]) > 0
assert config["COOKIE_SECURE"] == "true"
assert config["CHAN_GATEWAY_INTERNAL_TRANSPORT"] == "protected-overlay"
assert config["IDENTITY_URL"] == "http://chan-gateway-identity-internal:7004"
assert config["IDENTITY_PUBLIC_ORIGIN"] == config["BASE_URL"]
assert config["POSTGRES_USER"] == "chan_gateway_migrate"
latest_migration = max(
    int(path.name.split("_", 1)[0]) for path in (ROOT / "gateway" / "migrations").glob("*.sql")
)
assert int(config["EXPECTED_SQLX_MIGRATION"]) == latest_migration
assert config["DATABASE_ROLE_POLICY_VERSION"] == "2"
for name in (
    "BASE_URL",
    "DEVSERVER_PROXY_ORIGIN",
    "DEVSERVER_TUNNEL_ORIGIN",
    "DEVSERVER_PROXY_BASE_URL",
    "DASHBOARD_URL",
):
    assert config[name].startswith("https://"), f"{name} must be an HTTPS origin"

policies = {
    doc["metadata"]["name"]: doc["spec"]
    for doc in load_documents(KUBE / "network-policy.yaml")
}
assert set(policies) == {
    "chan-gateway-default-deny",
    "chan-gateway-identity",
    "chan-gateway-profile",
    "chan-gateway-devserver-control",
    "chan-gateway-devserver-proxy",
    "chan-gateway-postgres",
    "chan-gateway-database-migrate",
    "chan-gateway-caddy",
}
default_deny = policies["chan-gateway-default-deny"]
assert default_deny["policyTypes"] == ["Ingress", "Egress"]
assert "ingress" not in default_deny and "egress" not in default_deny

expected_ports = {
    "chan-gateway-identity": ({7000, 7004}, {53, 443, 5432, 7001, 7003}),
    "chan-gateway-profile": ({7001}, {53, 5432, 7003}),
    "chan-gateway-devserver-control": ({7003, 7101}, set()),
    "chan-gateway-devserver-proxy": ({7002, 7100, 7005}, {53, 7004, 7101}),
    "chan-gateway-postgres": ({5432}, set()),
    "chan-gateway-database-migrate": (set(), {53, 5432}),
    "chan-gateway-caddy": ({8080, 8443}, {53, 443, 7000, 7002, 7100, 7005}),
}
for name, (ingress_ports, egress_ports) in expected_ports.items():
    policy = policies[name]
    assert set(policy["policyTypes"]) == {"Ingress", "Egress"}
    actual_ingress = {
        port["port"] for rule in policy.get("ingress", []) for port in rule.get("ports", [])
    }
    actual_egress = {
        port["port"] for rule in policy.get("egress", []) for port in rule.get("ports", [])
    }
    assert actual_ingress == ingress_ports, f"{name}: ingress ports {actual_ingress}"
    assert actual_egress == egress_ports, f"{name}: egress ports {actual_egress}"

identity_ingress = policies["chan-gateway-identity"]["ingress"]
public_rule = next(
    rule for rule in identity_ingress if {port["port"] for port in rule["ports"]} == {7000}
)
assert public_rule["from"] == [
    {
        "namespaceSelector": {
            "matchLabels": {"networking.chan.app/edge": "true"}
        },
        "podSelector": {"matchLabels": {"networking.chan.app/edge": "true"}},
    }
]
internal_rule = next(
    rule for rule in identity_ingress if {port["port"] for port in rule["ports"]} == {7004}
)
assert internal_rule["from"] == [
    {"podSelector": {"matchLabels": {"app.kubernetes.io/name": "devserver-proxy"}}},
    {
        "namespaceSelector": {
            "matchLabels": {"networking.chan.app/operator": "true"}
        },
        "podSelector": {
            "matchLabels": {"networking.chan.app/operator": "true"}
        },
    },
]
assert all(
    source.get("namespaceSelector", {}).get("matchLabels", {}).get(
        "networking.chan.app/edge"
    )
    is None
    for source in internal_rule["from"]
)
caddy_egress_targets = {
    peer["podSelector"]["matchLabels"]["app.kubernetes.io/name"]
    for rule in policies["chan-gateway-caddy"]["egress"]
    for peer in rule.get("to", [])
    if "podSelector" in peer and "app.kubernetes.io/name" in peer["podSelector"]["matchLabels"]
}
assert caddy_egress_targets == {"identity", "devserver-proxy"}

sdme = one(KUBE / "sdme" / "gateway-pod.yaml", "Pod")["spec"]
assert sdme.get("automountServiceAccountToken") is False
for container in sdme["containers"]:
    for source in container.get("envFrom", []):
        assert "secretRef" not in source, f"sdme {container['name']} imports the whole Secret"
control = next(container for container in sdme["containers"] if container["name"] == "devserver-control")
cap = next(item["value"] for item in control["env"] if item["name"] == "MAX_DEVSERVERS_PER_USER")
assert int(cap) > 0
sdme_containers = {container["name"]: container for container in sdme["containers"]}
for workload in ("profile", "identity"):
    assert container_env(sdme_containers[workload])["CHAN_GATEWAY_MIGRATIONS"]["value"] == (
        "external"
    )
sdme_identity = sdme_containers["identity"]
assert container_env(sdme_identity)["INTERNAL_BIND_ADDR"]["value"] == "127.0.0.1:7004"
assert container_env(sdme_identity)["COOKIE_SECURE"]["value"] == "true"
for name in ("BASE_URL", "DEVSERVER_PROXY_ORIGIN", "DEVSERVER_TUNNEL_ORIGIN"):
    assert container_env(sdme_identity)[name]["value"].startswith("https://")
for name in ("IDENTITY_SESSION_INTERNAL_TOKEN", "IDENTITY_ACCOUNT_ADMIN_TOKEN", *SIGN_IN_KEYS):
    assert secret_refs(sdme_identity)[name] == ("gateway-secrets", name)
for name, container in sdme_containers.items():
    optional = optional_secret_refs(container)
    want_optional = SIGN_IN_KEYS if name == "identity" else set()
    assert optional == want_optional, f"sdme {name}: optional keys {optional ^ want_optional}"
# sdme reads no `optional` and fails a container whose key is absent, so
# both bring-up commands create every key the pod reads.
sdme_keys = {key for container in sdme["containers"] for _, key in secret_refs(container).values()}
for doc_name, doc_path in (
    ("sdme/gateway-pod.yaml header", KUBE / "sdme" / "gateway-pod.yaml"),
    ("README.md sdme runbook", KUBE / "README.md"),
):
    literals = set(re.findall(r"--from-literal=([A-Z0-9_]+)=", doc_path.read_text(encoding="utf-8")))
    assert literals == sdme_keys, f"{doc_name}: secret keys differ {literals ^ sdme_keys}"
assert "CHAN_GATEWAY_MIGRATIONS=only /usr/local/bin/chan-gateway-identity" in "\n".join(
    sdme_identity["args"]
)
sdme_proxy = sdme_containers["devserver-proxy"]
assert container_env(sdme_proxy)["IDENTITY_URL"]["value"] == "http://127.0.0.1:7004"
assert container_env(sdme_proxy)["TLS_ASK_BIND_ADDR"]["value"] == "127.0.0.1:7005"
assert container_env(sdme_proxy)["FORWARDED_PROTO"]["value"] == "https"
for workload in ("profile", "identity", "devserver-control", "devserver-proxy"):
    assert container_env(sdme_containers[workload])["BIND_ADDR"]["value"].startswith(
        "127.0.0.1:"
    )
sdme_caddy = sdme_containers["caddy"]
assert sdme_caddy["image"] == "caddy:2.11.9-alpine"
sdme_caddy_args = "\n".join(sdme_caddy["args"])
for needle in (
    "umask 077",
    "admin off",
    "local_certs",
    "key_type p384",
    "grace_period 5s",
    "protocols tls1.3",
    "x25519mlkem768",
    "ask http://127.0.0.1:7005/tls-ask",
    "read_body_idle -1s",
    "read_timeout 1m",
    "read_timeout 0",
    "write_timeout 0",
    'header >Strict-Transport-Security "max-age=31536000"',
    "versions h2c",
    "keepalive off",
    "header_up -Forwarded",
    "respond 404",
):
    assert needle in sdme_caddy_args, f"sdme caddy missing {needle!r}"
assert "read_body_idle 1m" not in sdme_caddy_args

# Compose stack contracts: loopback-only internal mesh, PQC Caddyfile, three-role DB pipeline.
for caddyfile_name in ("Caddyfile", "Caddyfile.dns01.example"):
    text = (COMPOSE / caddyfile_name).read_text(encoding="utf-8")
    for needle in (
        "admin off",
        "http_port 8080",
        "https_port 8443",
        "key_type p384",
        "grace_period 5s",
        "protocols tls1.3",
        "curves x25519mlkem768 x25519 secp384r1 secp256r1",
        "read_body_idle -1s",
        "read_timeout 1m",
        "read_timeout 0",
        "write_timeout 0",
        'header >Strict-Transport-Security "max-age=31536000"',
        "versions h2c",
        "keepalive off",
        "header_up -Forwarded",
        "respond 404",
    ):
        assert needle in text, f"compose/{caddyfile_name} missing {needle!r}"
    assert "read_body_idle 1m" not in text
    assert "chan.app" not in text
assert "ask http://{$CHAN_TLS_ASK_UPSTREAM}/tls-ask" in compose_caddyfile
assert "on_demand" in compose_caddyfile
assert "on_demand_tls" not in (COMPOSE / "Caddyfile.dns01.example").read_text(encoding="utf-8")

compose_spec = yaml.safe_load((COMPOSE / "compose.yaml").read_text(encoding="utf-8"))
compose_services = compose_spec["services"]
assert set(compose_services) == {
    "caddy-init",
    "caddy",
    "postgres",
    "db-prepare",
    "db-migrate",
    "db-reconcile",
    "devserver-control",
    "profile",
    "identity",
    "devserver-proxy",
    "admin",
}
assert compose_services["caddy"]["image"] == "caddy:2.11.9-alpine"
assert compose_services["caddy"]["user"] == "10001:10001"
assert compose_services["caddy"]["read_only"] is True
assert compose_services["caddy"]["cap_drop"] == ["ALL"]
assert "cap_add" not in compose_services["caddy"]
assert compose_services["caddy"]["ports"] == ["80:8080", "443:8443"]
assert compose_services["caddy-init"]["network_mode"] == "none"
assert compose_services["postgres"]["cap_drop"] == ["ALL"]
assert "NET_RAW" not in compose_services["postgres"].get("cap_add", [])
assert "listen_addresses=127.0.0.1" in compose_services["postgres"]["command"]
for name, svc in compose_services.items():
    if name not in {"caddy", "caddy-init"}:
        assert svc.get("network_mode") == "service:caddy", f"compose {name} must share caddy netns"
    assert "CHAN_GATEWAY_INTERNAL_TRANSPORT" not in str(svc)
assert "../gateway/scripts/prepare-database-roles.sh:/scripts/prepare-database-roles.sh:ro" in (
    compose_services["db-prepare"]["volumes"]
)
assert "../gateway/scripts/reconcile-database-roles.sh:/scripts/reconcile-database-roles.sh:ro" in (
    compose_services["db-reconcile"]["volumes"]
)

for ignore_name in ("gateway.Dockerfile.dockerignore", "chan.Dockerfile.dockerignore"):
    ignore_text = (ROOT / "packaging" / "docker" / ignore_name).read_text(encoding="utf-8")
    for needle in ("**/.env", "**/.secrets", "packaging/kube/secret.yaml", "packaging/docker/_out"):
        assert needle in ignore_text, f"{ignore_name} missing {needle!r}"

init_sh = (COMPOSE / "init.sh").read_text(encoding="utf-8")
assert f'EXPECTED_SQLX_MIGRATION="{latest_migration}"' in init_sh
assert 'DATABASE_ROLE_POLICY_VERSION="2"' in init_sh
assert "protected-overlay" not in init_sh
assert "gw.chan.app" not in init_sh
assert "proxy.chan.app" not in init_sh
for needle in (
    "BIND_ADDR=127.0.0.1:7000",
    "INTERNAL_BIND_ADDR=127.0.0.1:7004",
    "BIND_ADDR=127.0.0.1:7001",
    "BIND_ADDR=127.0.0.1:7002",
    "TUNNEL_BIND_ADDR=127.0.0.1:7100",
    "TLS_ASK_BIND_ADDR=127.0.0.1:7005",
    "BIND_ADDR=127.0.0.1:7003",
    "PROXY_BIND_ADDR=127.0.0.1:7101",
    "COOKIE_SECURE=true",
    "FORWARDED_PROTO=https",
    "chan_gateway_migrate",
    "chan_gateway_identity",
    "chan_gateway_profile",
    # init.sh runs under set -u, so each OIDC value has a default, and all
    # four reach identity's env file, the client secret single-quoted so
    # Compose reads it as typed.
    *(f'CFG_{name}=""' for name in sorted(SIGN_IN_KEYS)),
    *(
        f"{name}='${{CFG_{name}}}'" if name == "OIDC_CLIENT_SECRET" else f"{name}=${{CFG_{name}}}"
        for name in sorted(SIGN_IN_KEYS)
    ),
):
    assert needle in init_sh, f"compose/init.sh missing {needle!r}"

readme = (KUBE / "README.md").read_text(encoding="utf-8")
assert "pod network supplies authenticated encryption" in readme
assert "CHAN_GATEWAY_INTERNAL_TRANSPORT=protected-overlay" in readme
assert "networking.chan.app/edge=true" in readme
assert "networking.chan.app/operator=true" in readme
assert "CHAN_GATEWAY_MIGRATIONS=external" in readme
assert "kubectl wait --for=condition=complete" in readme

print("PASS: Kubernetes and Compose secret, database-role, network, TLS, and transport contracts")
