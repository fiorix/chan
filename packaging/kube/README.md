# kube

Kubernetes manifests for the gateway stack you run yourself, plus the local sdme validation path. Images come from `packaging/docker/` (see `packaging/docker/README.md`).

## Two shapes

- **Cluster manifests** (`config.yaml`, `secret.example.yaml`, `database-roles.yaml`, `database-prepare.yaml`, `migrate.yaml`, `database-reconcile.yaml`, `network-policy.yaml`, `postgres.yaml`, `profile.yaml`, `identity.yaml`, `devserver-proxy.yaml`, `devserver-control.yaml`, `caddy.yaml`): separate Deployments and Services plus three ordered database Jobs and the canonical Caddy TLS edge. Services reach each other by Service DNS name (`chan-gateway-profile:7001`, and so on). Identity deliberately has separate public `chan-gateway-identity:7000` and internal `chan-gateway-identity-internal:7004` Services, and devserver-proxy separates its public data-plane Service (`7002`, `7100`) from its internal `chan-gateway-devserver-proxy-tls-ask:7005` Service. This is what you apply to a real cluster. The four service Deployments and the owner-only migration Job pull the published images from Docker Hub as `fiorix/<service>:<version>`; `<version>` must be the immutable release tag being deployed.
- **sdme validation pod** (`sdme/gateway-pod.yaml`): the whole stack as one Pod, including Caddy (`local_certs`) for local HTTPS over `*.localtest.me`. sdme runs a multi-container Pod as a single systemd-nspawn container sharing a network namespace via localhost, so there is no Service DNS; the manifest wires the inter-service URLs to `127.0.0.1`. This is a local functional-validation shape, not a production credential-isolation boundary. Do not treat its per-container Secret projections as protection from a sibling process inside the same nspawn container.

For a single-host production deployment without Kubernetes, use the all-in-one Docker Compose + Caddy stack in [`packaging/compose/`](../compose/README.md); it shares the exact same `Caddyfile` as `caddy.yaml`.

The service env-var contract is `gateway/crates/*/packaging/*.env` and `gateway/README.md`. The inter-service trust model (which token each service shares) is in `.agents/gateway.md`, "Service-to-service bearers".

The manifests carry no WireGuard agent: it needs a proxy host's own kernel WireGuard interface and `CAP_NET_ADMIN` in that host's network namespace, so it runs on the host from its deb, outside the cluster, and reaches identity's internal listener the way a proxy node does. The manifests also set no `WIREGUARD_*` variable, neither identity's ingress list and agent bearer nor profile's pool, so a cluster deployment offers no WireGuard enrollment as shipped; the variables are in [`gateway/README.md`](../../gateway/README.md#wireguard-ingress).

## Inter-service wiring

| Edge                                     | Variable                            | Carried by |
|------------------------------------------|-------------------------------------|------------|
| identity -> profile (service API)        | `PROFILE_AUTH_TOKEN`                | Secret     |
| identity -> profile (admin policy)       | `PROFILE_ADMIN_TOKEN`               | Secret     |
| proxy -> identity (PAT validate)         | `IDENTITY_INTERNAL_TOKEN`           | Secret     |
| account -> identity (session lookup)     | `IDENTITY_SESSION_INTERNAL_TOKEN`   | Secret     |
| account -> identity (account composites) | `IDENTITY_ACCOUNT_ADMIN_TOKEN`      | Secret     |
| identity mint / proxy verify (entry)     | `DEVSERVER_ENTRY_*_KEY(S)`          | Secrets    |
| identity -> control admission proof      | `DEVSERVER_ADMISSION_*_KEY`         | Secrets    |
| operator / identity / profile -> control | scoped `DEVSERVER_*_ADMIN_TOKEN(S)` | Secrets    |
| proxy -> control session                 | `DEVSERVER_PROXY_TOKEN`             | Secret     |
| database Jobs -> Postgres owner          | `DATABASE_URL`                      | Secret     |
| profile + identity -> Postgres app roles | distinct `DATABASE_URL`             | Secrets    |
| public origins (`BASE_URL`, `DEVSERVER_*`) | (see config.yaml)                 | ConfigMap  |

`secret.example.yaml` defines one Secret per workload plus a root or operator-only CLI Secret. Shared values are duplicated only across their intended endpoints: identity and profile share `PROFILE_AUTH_TOKEN`; identity and proxy share only `IDENTITY_INTERNAL_TOKEN`; the account caller receives only `IDENTITY_SESSION_INTERNAL_TOKEN` and `IDENTITY_ACCOUNT_ADMIN_TOKEN`; identity holds the private admission and entry signing keys while consumers receive only the matching public-key rings; control's three admin verifier rings are scope-specific and each caller receives only its singular current bearer; control's `DEVSERVER_PROXY_CREDENTIALS` contains the allowlisted token for each proxy id while each proxy receives only its own `DEVSERVER_PROXY_TOKEN`. Browser sessions are proxy-local opaque identifiers, so no session-signing secret crosses services. No identity or control bearer may be reused across scopes. The duplicated endpoint values must match or startup, handoff, or control authentication fails. identity refuses to start with no sign-in provider. Its Secret lists the GitHub pair and the four OpenID Connect keys, which `identity.yaml` projects as optional: keep at least one provider and delete the keys of each one you do not use (see [OpenID Connect sign-in](#openid-connect-sign-in)).

Admission signing-key rotation is overlap-first: set control's `DEVSERVER_ADMISSION_VERIFYING_KEYS` to `old;new`, switch identity's signer and local verifier to `new`, wait at least 330 seconds (the maximum lease TTL plus clock skew) and confirm old leases have drained, then set control to `new` only. The ring accepts at most two distinct keys; never switch the signer before the new verifier is live.

The database owner URL exists only in `chan-gateway-migrate`. The prepare Job creates or rotates the `chan_gateway_identity` and `chan_gateway_profile` login roles, removes role membership and administrative attributes, revokes runtime access, and invalidates the rollout marker. The pinned identity migration Job then runs all DDL as the owner. Finally, the reconcile Job requires the exact successful sqlx migration and known table and sequence inventory, refuses views and materialized views in `public` and `tower_sessions`, installs an explicit per-object ACL matrix with no positive default grants, keeps `_sqlx_migrations` owner-only, and publishes the app-readable migration and policy marker. The app Deployments receive only their own role URL, set `CHAN_GATEWAY_MIGRATIONS=external`, and wait for that exact marker.

## Cluster network contract

The services use HTTP and h2c inside the cluster. The cluster manifests are production-supported only when the pod network supplies authenticated encryption, such as a WireGuard-backed CNI configured with preshared keys for post-quantum resistance or an equivalently authenticated encrypted overlay. Kubernetes NetworkPolicy constrains reachability but does not encrypt packets. `CHAN_GATEWAY_INTERNAL_TRANSPORT=protected-overlay` is the explicit deployment assertion that this protection exists; services refuse non-loopback plaintext internal URLs without that exact value. Do not set it on an ordinary plaintext pod network. Plaintext without an opt-in is supported only for the loopback-only systemd and sdme shapes.

`network-policy.yaml` applies default-deny ingress and egress plus the required service edges. Before applying it:

- Deploy into a dedicated `chan-gateway` namespace (never `default` or a multi-app namespace) and label the TLS edge namespace (and its edge pods; `caddy.yaml` already sets `networking.chan.app/edge=true`) with `networking.chan.app/edge=true`. For strict namespace isolation between the edge and backend pods, deploy `caddy.yaml` into a separate `chan-gateway-edge` namespace labeled `networking.chan.app/edge=true` and qualify its upstream env vars as `<service>.chan-gateway.svc.cluster.local:<port>`. Only edge-labeled pods may reach identity's public `:7000` listener and proxy `:7002` and `:7100`; only the `caddy` pod (`app.kubernetes.io/name=caddy` + `networking.chan.app/edge=true`) may reach proxy `:7005` (`/tls-ask`). Edge-labeled pods cannot reach identity's internal `:7004` listener, profile `:7001`, devserver-control `:7003`/`:7101`, or Postgres `:5432`.
- If an in-cluster admin client is used, label its namespace and pod with `networking.chan.app/operator=true`. Only those two-sided labeled clients may reach identity internal `:7004`, profile `:7001`, and control admin `:7003` outside the application edges. Devserver-proxy also reaches identity `:7004` for token validation.
- Confirm the cluster DNS pods use `k8s-app=kube-dns` in the `kube-system` namespace, or adapt the DNS selectors before apply.
- Restrict who may set the edge and operator namespace/pod labels through cluster RBAC or admission policy.
- If identity signs in through an OpenID Connect issuer on a private address, or on a port other than 443, uncomment the issuer rule at the end of the `chan-gateway-identity` policy and set the issuer's address block and port, or a namespace and pod selector for an issuer that runs in the cluster. The public HTTPS rule does not reach it.

Identity (OAuth and OpenID Connect) and Caddy (ACME certificate issuance) may reach public IPv4 HTTPS (`:443`). Private, loopback, link-local, multicast, RFC 1918, and all IPv6 destinations remain denied. Use an egress gateway or CNI FQDN policy for provider-specific allowlisting where available; add a reviewed IPv6 egress rule if an OAuth provider, the OpenID Connect issuer, or the ACME CA cannot be reached over IPv4.

## OpenID Connect sign-in

Identity signs in through one OpenID Connect issuer of your choice beside, or instead of, GitHub. Uncomment the four keys in the `chan-gateway-identity` Secret and set them together: `OIDC_ISSUER`, exactly as the issuer's discovery document states it (a trailing slash counts), `OIDC_CLIENT_ID`, `OIDC_CLIENT_SECRET`, and `OIDC_LABEL`, the sign-in button's text of 1 to 64 characters. Register `https://<gw host>/auth/oidc/callback` as the client's redirect URI. Microsoft is not offered as a provider because its tenant admins can mint accounts whose verified email nobody outside the tenant can check; the issuer here is one you choose, so you vouch for every email it marks verified.

Identity checks the issuer's certificate against the image's system CA bundle beside the Mozilla roots it carries, read once when the container starts. For an issuer under a private CA, put the CA certificate in a ConfigMap (it is not secret; a Secret works the same way), mount it into the identity container, and point `SSL_CERT_FILE` at it:

```sh
kubectl -n chan-gateway create configmap chan-gateway-issuer-ca --from-file=issuer-ca.pem=/path/to/issuer-ca.pem
```

```yaml
# In identity.yaml, under the Deployment's pod template spec:
      containers:
        - name: identity
          env:
            - { name: SSL_CERT_FILE, value: /etc/chan-gateway/issuer-ca/issuer-ca.pem }
          volumeMounts:
            - { name: issuer-ca, mountPath: /etc/chan-gateway/issuer-ca, readOnly: true }
      volumes:
        - name: issuer-ca
          configMap: { name: chan-gateway-issuer-ca }
```

The file then replaces the system bundle, and public CAs, GitHub's included, still verify through the carried roots. After changing the bundle, run `kubectl rollout restart deployment/chan-gateway-identity`.

## Making the images available to sdme

`sdme kube` resolves a short `image:` name through `default_kube_registry` (default `docker.io`). Locally built images are not in a registry, so make them reachable first. The registry-backed path:

```sh
# 1. Build + export the images (privileged build host; needs a container engine).
packaging/docker/build.sh -t dev

# 2. Run a registry sdme can reach, push the images, point sdme at it:
#    sudo sdme config set default_kube_registry <registry-host>:5000
#    then docker push <registry-host>:5000/chan-gateway-identity:dev  (etc.)
```

The exact bridge from a locally built OCI image to `sdme kube apply` (a local registry, `sdme fs import --oci-mode app`, or the OCI blob cache) is not pinned here; confirm the resolution path on a privileged host and record it in this section. This local-build path applies the sdme and test pods (`sdme/gateway-pod.yaml`, `test/upload-pod.yaml`), which stay on bare `:dev` image names plus `imagePullPolicy: IfNotPresent`, so they are registry-agnostic; the four cluster service manifests instead pull `fiorix/<service>:<version>` from Docker Hub.

## Bring the stack up under sdme and prove it healthy

All `sdme` commands need root; `<base>` is a systemd-capable base rootfs (`sudo sdme fs import docker.io/ubuntu --name ubuntu --install-packages=yes`, or set `default_base_fs`).

```sh
# Secrets as an sdme kube secret (loopback DATABASE_URL for the single pod):
mapfile -t admission_keys < <(packaging/gateway/scripts/generate-admission-keypair.py)
admission_signing_key=${admission_keys[0]}
admission_verifying_key=${admission_keys[1]}
mapfile -t entry_keys < <(packaging/gateway/scripts/generate-admission-keypair.py)
entry_signing_key=${entry_keys[0]}
entry_verifying_key=${entry_keys[1]}
proxy_token=$(openssl rand -hex 32)
operator_token=$(openssl rand -hex 32)
identity_control_token=$(openssl rand -hex 32)
profile_control_token=$(openssl rand -hex 32)

sudo sdme kube secret create gateway-secrets \
    --from-literal=DATABASE_URL=postgres://chan:chan@127.0.0.1:5432/chan_gateway \
    --from-literal=POSTGRES_PASSWORD=chan \
    --from-literal=PROFILE_AUTH_TOKEN=$(openssl rand -hex 32) \
    --from-literal=PROFILE_ADMIN_TOKEN=$(openssl rand -hex 32) \
    --from-literal=IDENTITY_ADMIN_TOKEN=$(openssl rand -hex 32) \
    --from-literal=IDENTITY_INTERNAL_TOKEN=$(openssl rand -hex 32) \
    --from-literal=IDENTITY_SESSION_INTERNAL_TOKEN=$(openssl rand -hex 32) \
    --from-literal=IDENTITY_ACCOUNT_ADMIN_TOKEN=$(openssl rand -hex 32) \
    --from-literal=DEVSERVER_ADMISSION_SIGNING_KEY="$admission_signing_key" \
    --from-literal=DEVSERVER_ADMISSION_VERIFYING_KEYS="$admission_verifying_key" \
    --from-literal=DEVSERVER_ENTRY_SIGNING_KEY="$entry_signing_key" \
    --from-literal=DEVSERVER_ENTRY_VERIFYING_KEYS="$entry_verifying_key" \
    --from-literal=DEVSERVER_OPERATOR_ADMIN_TOKENS="$operator_token" \
    --from-literal=DEVSERVER_IDENTITY_ADMIN_TOKEN="$identity_control_token" \
    --from-literal=DEVSERVER_IDENTITY_ADMIN_TOKENS="$identity_control_token" \
    --from-literal=DEVSERVER_PROFILE_ADMIN_TOKEN="$profile_control_token" \
    --from-literal=DEVSERVER_PROFILE_ADMIN_TOKENS="$profile_control_token" \
    --from-literal=DEVSERVER_PROXY_CREDENTIALS="p1=$proxy_token" \
    --from-literal=DEVSERVER_PROXY_TOKEN="$proxy_token" \
    --from-literal=GITHUB_CLIENT_ID=dev-placeholder \
    --from-literal=GITHUB_CLIENT_SECRET=dev-placeholder \
    --from-literal=OIDC_ISSUER= \
    --from-literal=OIDC_CLIENT_ID= \
    --from-literal=OIDC_CLIENT_SECRET= \
    --from-literal=OIDC_LABEL=

sudo sdme kube apply -f packaging/kube/sdme/gateway-pod.yaml --base-fs <base>

# Health: /healthz on each service, from inside the pod's shared netns.
# devserver-proxy (7002) gates health on the apex Host, so its probe
# sends the DEVSERVER_TUNNEL_ORIGIN host explicitly.
sudo sdme exec chan-gateway --oci -- sh -c '
  for p in 7000 7001 7003; do
    printf "port %s: " "$p"; curl -fsS "http://127.0.0.1:$p/healthz" && echo;
  done
  printf "port 7002: "; curl -fsS -H "Host: proxy.localtest.me" "http://127.0.0.1:7002/healthz" && echo;'

# Service-to-service proof: identity reaching profile is exercised by a sign-in;
# for a non-interactive check, confirm devserver-proxy validates against identity
# by watching logs while hitting the apex admin/healthz surface.
sudo sdme logs chan-gateway --oci

sudo sdme kube delete chan-gateway        # teardown
```

A healthy stack answers `ok` on all four public `/healthz` ports. The identity container first runs the same binary in `CHAN_GATEWAY_MIGRATIONS=only` mode, then execs the long-running `external` mode; profile never applies DDL.

## Headless-Chrome browser upload

Proves a browser is not subject to chan-desktop's Tauri upload ACL. See `test/upload-pod.yaml`.

```sh
sudo sdme kube apply -f packaging/kube/test/upload-pod.yaml --base-fs <base>
sudo sdme logs chan-upload-test --oci      # upload-tester prints PASS: ...
sudo sdme kube delete chan-upload-test
```

The `upload-tester` container drives a real headless Chromium that POSTs a file to `/api/fs/upload` from the chan page's origin, then stats the landed file on the shared `/workspace` volume.

## Apply to a real cluster

```sh
# Replace every REPLACE value, delete the keys of each sign-in provider
# you do not use, and uncomment the OIDC_ keys to sign in through
# OpenID Connect. Do not commit secret.yaml.
cp packaging/kube/secret.example.yaml packaging/kube/secret.yaml

# Pin the four service manifests and migration Job to the release you are deploying
# ('latest' for the newest GA; see packaging/docker/README.md):
ver=X.Y.Z
sed -i "s|<version>|$ver|" packaging/kube/profile.yaml \
    packaging/kube/identity.yaml packaging/kube/devserver-proxy.yaml \
    packaging/kube/devserver-control.yaml packaging/kube/migrate.yaml

# 1. Create a dedicated namespace (never share default or multi-app namespaces
# when labeling networking.chan.app/edge=true) and start Postgres.
kubectl create namespace chan-gateway
kubectl config set-context --current --namespace=chan-gateway
kubectl apply -f packaging/kube/config.yaml -f packaging/kube/secret.yaml \
    -f packaging/kube/database-roles.yaml \
    -f packaging/kube/network-policy.yaml -f packaging/kube/postgres.yaml
kubectl rollout status deployment/chan-gateway-postgres

# 2. Stop old DB clients before prepare revokes their ACLs. On a first install
# the Deployments do not exist, so the guarded scale is a no-op.
if kubectl get deployment chan-gateway-profile chan-gateway-identity >/dev/null 2>&1; then
    kubectl scale deployment/chan-gateway-profile deployment/chan-gateway-identity --replicas=0
fi

# 3. Job templates are immutable. Delete previous completed Jobs, then apply
# and wait each phase in order. Never apply all three Jobs concurrently.
kubectl delete job chan-gateway-database-prepare \
    chan-gateway-database-migrate chan-gateway-database-reconcile \
    --ignore-not-found
kubectl apply -f packaging/kube/database-prepare.yaml
kubectl wait --for=condition=complete --timeout=5m job/chan-gateway-database-prepare
kubectl apply -f packaging/kube/migrate.yaml
kubectl wait --for=condition=complete --timeout=5m job/chan-gateway-database-migrate
kubectl apply -f packaging/kube/database-reconcile.yaml
kubectl wait --for=condition=complete --timeout=5m job/chan-gateway-database-reconcile

# 4. Only now start app workloads and the Caddy TLS edge. The app init containers
# independently require the exact EXPECTED_SQLX_MIGRATION and
# DATABASE_ROLE_POLICY_VERSION marker.
kubectl label namespace chan-gateway networking.chan.app/edge=true --overwrite
kubectl apply -f packaging/kube/profile.yaml -f packaging/kube/identity.yaml \
    -f packaging/kube/devserver-control.yaml -f packaging/kube/devserver-proxy.yaml \
    -f packaging/kube/caddy.yaml
```

`caddy.yaml` deploys the canonical Caddy TLS edge (`caddy:2.11.9-alpine`, running non-root UID 10001 on unprivileged ports `8080`/`8443` with zero capabilities and a read-only root filesystem, sharing the exact `Caddyfile` in `packaging/compose/Caddyfile`): TLS 1.3 with post-quantum hybrid key exchange (`x25519mlkem768`) preferred over `x25519` / `secp384r1` / `secp256r1` fallback, ECDSA P-384 leaf certificates (`key_type p384`), deferred HSTS (`>Strict-Transport-Security`), and On-Demand TLS for `*.<CHAN_PROXY_BASE_HOST>` gated by `chan-gateway-devserver-proxy-tls-ask:7005/tls-ask`. For multi-user clusters (where Let's Encrypt's 50 certs/registered-domain/week quota or CT-log visibility matters), swap the `chan-gateway-caddy` ConfigMap to the DNS-01 wildcard layout in `packaging/compose/Caddyfile.dns01.example`. Set `externalTrafficPolicy: Local` on the `chan-gateway-caddy` `LoadBalancer` Service when your cloud LB supports it so client source IPs are preserved in `X-Forwarded-For`. It routes the identity origin (`BASE_URL`) to `chan-gateway-identity:7000`, the tunnel apex (`DEVSERVER_TUNNEL_ORIGIN`) and tenant wildcard to `chan-gateway-devserver-proxy:7002`, and `POST /v1/tunnel` over h2c to `:7100`. Never route or publish `chan-gateway-identity-internal:7004`; only devserver-proxy and two-sided operator-labeled clients use it. The devserver-control ports (`:7003` admin, `:7101` proxy control) also stay internal. Keep `COOKIE_SECURE=true` and the public origins on `https`. The edge, NetworkPolicy, and authenticated pod network requirements above are part of the supported deployment, not optional hardening.
