// Android Tier 4 mock gateway + dual-listener WireGuard/direct tenant TLS servers.
// Identity endpoints listen over HTTPS on localhost:<idPort> (reversed via adb reverse).
// Tenant traffic is split across two TLS listeners using the same server certificate:
// - tenantWgServer listens on an unreversed host port reachable only via wg-peer
//   (--forward <tenantPort>=127.0.0.1:<tenantWgPort>), proving tunnel traversal.
// - tenantDirectServer listens on <tenantPort> (reversed via adb reverse) so any
//   direct non-WireGuard dial from the guest lands here and increments tenantDirectHits
//   strictly by arrival socket, while public.localtest.me /_probe/direct-control
//   proves the direct path itself is live.
import { spawn } from "node:child_process";
import { createHash, generateKeyPairSync, randomBytes } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { pathToFileURL } from "node:url";

const DEFAULT_USER_ID = "11111111-1111-4111-8111-111111111111";
const DEFAULT_DEVSERVER_ID = "0123456789abcdef0001";
const DEFAULT_LIBRARY_ID = "lib-e2e001";

function sha256Base64Url(input) {
    return createHash("sha256").update(String(input)).digest("base64url");
}

function validWgPublicKey(raw) {
    if (typeof raw !== "string" || !/^[A-Za-z0-9+/]{43}=$/.test(raw)) return false;
    const buf = Buffer.from(raw, "base64");
    return buf.length === 32 && buf.toString("base64") === raw;
}

function parseCookies(headerValue) {
    const out = Object.create(null);
    if (!headerValue) return out;
    for (const part of String(headerValue).split(";")) {
        const eq = part.indexOf("=");
        if (eq === -1) continue;
        const k = part.slice(0, eq).trim();
        const v = part.slice(eq + 1).trim();
        if (k) out[k] = v;
    }
    return out;
}

function randomPlaceholderPubKey() {
    const { publicKey } = generateKeyPairSync("x25519");
    return publicKey.export({ type: "spki", format: "der" }).subarray(-32).toString("base64");
}

function json(res, status, body) {
    res.writeHead(status, { "content-type": "application/json; charset=utf-8", "cache-control": "no-store" });
    res.end(JSON.stringify(body));
}

function html(res, status, body) {
    res.writeHead(status, { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" });
    res.end(body);
}

function renderTenantPage(url) {
    const w = url.searchParams.get("w") ?? "";
    const kind = url.searchParams.get("kind") ?? "workspace";
    const h = url.searchParams.get("h") ?? "";
    return `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Chan Remote Tenant ${w}</title></head>
<body style="font-family:sans-serif;background:#111;color:#eee;padding:16px">
  <h1 id="tenant-heading">Remote Tenant ${w}</h1>
  <div id="tenant-meta" data-w="${w}" data-kind="${kind}" data-h="${h}">connected over wireguard</div>
  <button id="return-computers" type="button" style="padding:12px 16px;margin-top:12px">Computers</button>
  <script>
    document.getElementById("return-computers").addEventListener("click", async () => {
      if (window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === "function") {
        try {
          await window.__TAURI_INTERNALS__.invoke("mobile_back_to_computers");
        } catch (err) {
          window.__returnComputersErr = String(err);
          console.error("return-computers failed", err);
        }
      }
    });
  </script>
</body>
</html>`;
}

export function createAndroidMockGateway({
    tls,
    wgPeerBin = null,
    wgEndpointHost = "10.0.2.2",
    ledgerFile = null,
} = {}) {
    let spawnedWgPeer = null;
    const placeholderPub = randomPlaceholderPubKey();

    const state = {
        codes: new Map(),
        consents: new Map(),
        tokens: new Set(),
        issuedTokens: [],
        entryCreds: new Map(),
        gateSessions: new Map(),
        latestAuthorize: null,
        latestConsentId: null,
        faults: {
            brokenHostCookieDomain: false,
            retireIngress: false,
            ingressMode: "p1-and-p2",
            failEntry: false,
        },
        wg: {
            active: false,
            endpoint: `${wgEndpointHost}:9`,
            server_public_key: placeholderPub,
            udpLocal: null,
        },
        windows: [
            {
                window_id: "w-ctrl",
                library_id: DEFAULT_LIBRARY_ID,
                kind: "terminal",
                title: "Control Terminal",
                ordinal: 1,
                label: "",
                prefix: "/terminal",
                token: "",
                persisted: true,
                connected: false,
                holders: [],
                active_transfer: false,
                control: true,
                hidden: false,
                origin: "native",
                start_terminal: false,
            },
            {
                window_id: "w-hidden-ws",
                library_id: DEFAULT_LIBRARY_ID,
                kind: "workspace",
                title: "chan Window 1",
                ordinal: 1,
                label: "",
                workspace_path: "/srv/notes",
                prefix: "/api/notes-1a2b3c",
                token: "",
                persisted: true,
                connected: false,
                holders: [],
                active_transfer: false,
                control: false,
                hidden: false,
                origin: "native",
                start_terminal: true,
            },
        ],
        workspaces: [
            {
                workspace_id: "notes-1a2b3c",
                path: "/srv/notes",
                label: "notes",
                on: true,
                library_id: DEFAULT_LIBRARY_ID,
                devserver_id: null,
                prefix: "notes-1a2b3c",
                status: "running",
            },
        ],
        ledger: {
            discoveryCalls: [],
            authorizeCalls: [],
            consentActions: [],
            redeemCalls: [],
            entryCalls: [],
            navigations: [],
            tenantWgHits: 0,
            tenantDirectHits: 0,
            directControlHits: 0,
            tenantRequests: [],
        },
    };

    function flushLedger() {
        if (!ledgerFile) return;
        writeFileSync(ledgerFile, JSON.stringify(state.ledger, null, 2) + "\n");
    }

    function stopWgPeer() {
        if (spawnedWgPeer && !spawnedWgPeer.killed) {
            spawnedWgPeer.kill("SIGTERM");
            spawnedWgPeer = null;
        }
        state.wg.active = false;
    }

    const p2Pub = randomPlaceholderPubKey();

    function currentIngresses() {
        const p1 = {
            id: "p1",
            endpoint: state.wg.endpoint,
            public_key: state.wg.server_public_key,
            hosts: [
                { name: "p1.localtest.me", addresses: ["10.7.0.2"] },
                { name: "*.p1.localtest.me", addresses: ["10.7.0.2"] },
            ],
        };
        const p2 = {
            id: "p2",
            endpoint: `${wgEndpointHost}:9`,
            public_key: p2Pub,
            hosts: [
                { name: "p2.localtest.me", addresses: ["10.7.0.2"] },
                { name: "*.p2.localtest.me", addresses: ["10.7.0.2"] },
            ],
        };
        if (state.faults.ingressMode === "p2-only" || state.faults.retireIngress) {
            return [p2];
        }
        if (state.faults.ingressMode === "p1-only") {
            return [p1];
        }
        return [p1, p2];
    }

    function currentWireguardDoc() {
        const ingresses = currentIngresses();
        const first = ingresses[0];
        return {
            mobile_enrollment: true,
            endpoint: first.endpoint,
            public_key: first.public_key,
            allowed_ips: ["10.7.0.2/32"],
            persistent_keepalive: 5,
            ingresses,
        };
    }

    function currentWireguardRedeem() {
        const ingresses = currentIngresses();
        const first = ingresses[0];
        return {
            endpoint: first.endpoint,
            server_public_key: first.public_key,
            addresses: ["10.7.0.1/32"],
            allowed_ips: ["10.7.0.2/32"],
            persistent_keepalive: 5,
            hosts: first.hosts,
            ingresses: ingresses.map((ing) => ({
                id: ing.id,
                endpoint: ing.endpoint,
                server_public_key: ing.public_key,
                hosts: ing.hosts,
            })),
        };
    }

    async function startWgPeer(clientPubKey) {
        if (!wgPeerBin) throw new Error("wgPeerBin not configured");
        if (!validWgPublicKey(clientPubKey)) throw new Error("invalid client_public_key");
        stopWgPeer();
        const tenantPort = tenantDirectServer.address().port;
        const tenantWgPort = tenantWgServer.address().port;
        const child = spawn(
            wgPeerBin,
            ["--client-key", clientPubKey, "--port", "18089", "--forward", `${tenantPort}=127.0.0.1:${tenantWgPort}`],
            { stdio: ["ignore", "pipe", "pipe"] },
        );
        spawnedWgPeer = child;

        const readyLine = await new Promise((resolve, reject) => {
            let out = "";
            const timer = setTimeout(() => reject(new Error("wg-peer ready timeout")), 10_000);
            child.stdout.on("data", (chunk) => {
                out += chunk.toString("utf8");
                for (const line of out.split("\n")) {
                    if (line.startsWith("peer: ready ")) {
                        clearTimeout(timer);
                        resolve(line);
                        return;
                    }
                }
            });
            child.stderr.on("data", (chunk) => {
                out += chunk.toString("utf8");
            });
            child.once("exit", (code) => {
                clearTimeout(timer);
                reject(new Error(`wg-peer exited early with code ${code}: ${out}`));
            });
        });

        const udpMatch = / udp=127\.0\.0\.1:(\d+)(?: |$)/.exec(readyLine);
        const pubMatch = / public_key=([A-Za-z0-9+/]{43}=)(?: |$)/.exec(readyLine);
        if (!udpMatch || !pubMatch) {
            throw new Error(`unexpected wg-peer ready line: ${readyLine}`);
        }
        state.wg = {
            active: true,
            endpoint: `${wgEndpointHost}:${udpMatch[1]}`,
            server_public_key: pubMatch[1],
            udpLocal: `127.0.0.1:${udpMatch[1]}`,
        };
        return { ...state.wg };
    }

    function origins(overrideIdPort = null) {
        const idPort = overrideIdPort ?? identityServer.address().port;
        const tenantPort = tenantDirectServer.address().port;
        const identityOrigin = `https://localhost:${idPort}`;
        const apex = `https://localtest.me:${tenantPort}`;
        const proxyOrigin = `https://alice--${DEFAULT_DEVSERVER_ID.slice(0, 12)}.p1.localtest.me:${tenantPort}`;
        return { identityOrigin, apex, proxyOrigin };
    }

    function bearerToken(req) {
        const auth = req.headers.authorization ?? "";
        return auth.startsWith("Bearer ") ? auth.slice(7).trim() : null;
    }

    function readBody(req) {
        return new Promise((resolve) => {
            let body = "";
            req.on("data", (c) => {
                body += c;
            });
            req.on("end", () => resolve(body));
        });
    }

    function makeIdentityHandler(getPort) {
        return async (req, res) => {
            const { identityOrigin, apex, proxyOrigin } = origins(getPort());
            const url = new URL(req.url ?? "/", identityOrigin);
            const method = req.method ?? "GET";
            const route = `${method} ${url.pathname}`;
            const body = await readBody(req);

        if (route === "GET /.well-known/chan-gateway") {
            const wgDoc = currentWireguardDoc();
            state.ledger.discoveryCalls.push({
                origin: identityOrigin,
                ingressMode: state.faults.ingressMode,
                ingresses: wgDoc.ingresses.map((i) => i.id),
            });
            flushLedger();
            return json(res, 200, {
                kind: "chan-gateway",
                api_version: 1,
                identity_origin: identityOrigin,
                mobile_authorize_url: `${identityOrigin}/mobile/authorize`,
                mobile_entry_url: `${identityOrigin}/mobile/v1/devserver/entry`,
                mobile_roster_url: `${identityOrigin}/mobile/v1/devservers`,
                devserver_proxy_origin: apex,
                devserver_proxy_host_depth: 2,
                wireguard: wgDoc,
            });
        }

        if (route === "GET /mobile/authorize") {
            const p = url.searchParams;
            const redirectUri = p.get("redirect_uri") ?? "";
            const stateNonce = p.get("state") ?? "";
            const label = (p.get("label") ?? "").trim();
            const challenge = p.get("code_challenge") ?? "";
            const methodParam = p.get("code_challenge_method") ?? "";
            const wgKey = p.get("wireguard_public_key");
            state.ledger.authorizeCalls.push({
                redirect_uri: redirectUri,
                state: stateNonce,
                label,
                code_challenge_method: methodParam,
                has_wg_key: wgKey !== null,
            });
            state.latestAuthorize = {
                url: url.toString(),
                redirect_uri: redirectUri,
                state: stateNonce,
                label,
                code_challenge: challenge,
                code_challenge_method: methodParam,
                wireguard_public_key: wgKey,
            };
            if (redirectUri !== "chan://auth/callback" || methodParam !== "S256") {
                flushLedger();
                return json(res, 400, { error: "invalid authorize parameters" });
            }
            const consentId = randomBytes(12).toString("hex");
            const csrf = randomBytes(12).toString("hex");
            state.consents.set(consentId, {
                challenge,
                label,
                stateNonce,
                wireguardKey: wgKey,
                csrf,
            });
            state.latestConsentId = consentId;
            flushLedger();
            res.writeHead(302, { location: `/mobile/authorize/consent?id=${consentId}` });
            return res.end();
        }

        if (route === "GET /mobile/authorize/consent") {
            const consentId = url.searchParams.get("id") ?? "";
            const pending = state.consents.get(consentId);
            if (!pending) return json(res, 400, { error: "no pending authorize" });
            return html(
                res,
                200,
                `<!doctype html><html><body><h1>Chan Gateway Consent</h1><form method="post" action="/mobile/authorize/confirm"><input type="hidden" name="id" value="${consentId}"><input type="hidden" name="csrf" value="${pending.csrf}"><button type="submit" name="action" value="allow">Allow</button><button type="submit" name="action" value="deny">Deny</button></form></body></html>`,
            );
        }

        if (route === "POST /mobile/authorize/confirm") {
            const form = new URLSearchParams(body);
            const consentId = form.get("id") ?? "";
            const csrf = form.get("csrf") ?? "";
            const action = form.get("action") ?? "";
            const pending = state.consents.get(consentId);
            state.consents.delete(consentId);
            if (!pending || csrf !== pending.csrf) return json(res, 400, { error: "invalid consent" });
            if (action === "allow") {
                const code = randomBytes(16).toString("hex");
                state.codes.set(code, {
                    challenge: pending.challenge,
                    label: pending.label,
                    wireguardKey: pending.wireguardKey,
                });
                state.ledger.consentActions.push({ action: "allow" });
                flushLedger();
                const cb = `chan://auth/callback?code=${encodeURIComponent(code)}&state=${encodeURIComponent(pending.stateNonce)}`;
                return html(res, 200, `<!doctype html><html><head><meta http-equiv="refresh" content="0;url=${cb}"></head></html>`);
            }
            state.ledger.consentActions.push({ action: "deny" });
            flushLedger();
            const cb = `chan://auth/callback?error=user_cancelled&state=${encodeURIComponent(pending.stateNonce)}`;
            return html(res, 200, `<!doctype html><html><head><meta http-equiv="refresh" content="0;url=${cb}"></head></html>`);
        }

        if (route === "POST /mobile/authorize/redeem") {
            let reqBody = {};
            try {
                reqBody = JSON.parse(body || "{}");
            } catch {
                return json(res, 400, { error: "invalid json" });
            }
            const code = typeof reqBody.code === "string" ? reqBody.code : "";
            const verifier = typeof reqBody.code_verifier === "string" ? reqBody.code_verifier : "";
            const grant = state.codes.get(code);
            state.codes.delete(code);
            const matched = Boolean(grant && sha256Base64Url(verifier) === grant.challenge);
            state.ledger.redeemCalls.push({ code_present: Boolean(code), matched });
            if (!matched) {
                flushLedger();
                return json(res, 410, { error: "unknown or expired code" });
            }
            const secret = `pat-u10-${randomBytes(18).toString("base64url")}`;
            state.tokens.add(secret);
            state.issuedTokens.push(secret);
            const answer = {
                id: "00000000-0000-4000-8000-000000000099",
                secret,
                label: grant.label,
                expires_at: null,
            };
            if (grant.wireguardKey !== null) {
                answer.wireguard = currentWireguardRedeem();
            }
            flushLedger();
            return json(res, 200, answer);
        }

        if (route === "DELETE /mobile/v1/token") {
            const tok = bearerToken(req);
            if (!tok || !state.tokens.delete(tok)) return json(res, 401, { error: "unauthorized" });
            res.writeHead(204);
            return res.end();
        }

        if (route === "GET /mobile/v1/devservers") {
            const tok = bearerToken(req);
            if (!tok || !state.tokens.has(tok)) return json(res, 401, { error: "unauthorized" });
            return json(res, 200, {
                user_id: DEFAULT_USER_ID,
                username: "alice",
                devservers: [
                    {
                        owner_user_id: DEFAULT_USER_ID,
                        owner: "alice",
                        devserver_id: DEFAULT_DEVSERVER_ID,
                        label: "e2e-box",
                        online: true,
                        proxy_origin: proxyOrigin,
                    },
                ],
            });
        }

        if (route === "POST /mobile/v1/devserver/entry") {
            const tok = bearerToken(req);
            if (!tok || !state.tokens.has(tok)) return json(res, 401, { error: "unauthorized" });
            if (state.faults.failEntry) return json(res, 503, { error: "injected entry failure" });
            const payload = JSON.parse(body || "{}");
            const requestedPath = typeof payload.path === "string" && payload.path.startsWith("/") ? payload.path : "/";
            const dsId = payload.devserver_id ?? DEFAULT_DEVSERVER_ID;
            if (dsId !== DEFAULT_DEVSERVER_ID) return json(res, 404, { error: "devserver not found" });
            const cred = `cred-${randomBytes(16).toString("hex")}`;
            state.entryCreds.set(cred, { requestedPath });
            state.ledger.entryCalls.push({ path: requestedPath, devserver_id: dsId });
            flushLedger();
            return json(res, 200, {
                owner_user_id: DEFAULT_USER_ID,
                username: "alice",
                devserver_id: dsId,
                proxy_origin: proxyOrigin,
                entry_exchange_url: `${proxyOrigin}/_chan/entry`,
                entry_credential: cred,
            });
        }

        res.writeHead(404);
        res.end("unknown identity route");
        };
    }

    const identityServer = https.createServer({ key: tls.key, cert: tls.cert }, makeIdentityHandler(() => identityServer.address().port));
    const identityServer2 = https.createServer({ key: tls.key, cert: tls.cert }, makeIdentityHandler(() => identityServer2.address().port));
    const identityServer3 = https.createServer({ key: tls.key, cert: tls.cert }, makeIdentityHandler(() => identityServer3.address().port));

    function makeTenantHandler(transport) {
        return async (req, res) => {
            const { proxyOrigin } = origins();
            const url = new URL(req.url ?? "/", proxyOrigin);
            const method = req.method ?? "GET";
            const route = `${method} ${url.pathname}`;
            const body = await readBody(req);
            const cookies = parseCookies(req.headers.cookie);
            const rawHost = String(req.headers.host ?? "");
            const hostName = rawHost.replace(/:\d+$/, "").toLowerCase();

            // Unprotected direct-path control endpoint on public.localtest.me: proves
            // the guest can reach tenantDirectServer over adb reverse when not blocked.
            if (transport === "direct" && route === "GET /_probe/direct-control" && hostName === "public.localtest.me") {
                state.ledger.directControlHits += 1;
                flushLedger();
                return json(res, 200, { ok: true, transport, host: hostName });
            }

            if (transport === "wireguard") {
                state.ledger.tenantWgHits += 1;
            } else {
                state.ledger.tenantDirectHits += 1;
            }

            state.ledger.tenantRequests.push({
                transport,
                method,
                path: url.pathname,
                host: rawHost,
                hasHostGateCookie: Boolean(cookies["__Host-devserver_gate"]),
                hasHostCsrfCookie: Boolean(cookies["__Host-devserver_csrf"]),
            });

            if (route === "GET /probe") {
                flushLedger();
                return json(res, 200, { ok: true, transport, host: hostName });
            }

            if (route === "POST /_chan/entry") {
                let cred = "";
                if (String(req.headers["content-type"] ?? "").includes("application/json")) {
                    try {
                        cred = JSON.parse(body || "{}").credential ?? "";
                    } catch {}
                } else {
                    cred = new URLSearchParams(body).get("credential") ?? "";
                }
                const item = state.entryCreds.get(cred);
                state.entryCreds.delete(cred);
                if (!item) return json(res, 401, { error: "invalid entry credential" });
                const gate = `gate-${randomBytes(12).toString("hex")}`;
                const csrf = `csrf-${randomBytes(12).toString("hex")}`;
                state.gateSessions.set(gate, { csrf });
                const cookiesOut = state.faults.brokenHostCookieDomain
                    ? [
                          `devserver_gate=${gate}; Path=/; Domain=localtest.me; HttpOnly; SameSite=Lax; Secure`,
                          `devserver_csrf=${csrf}; Path=/; Domain=localtest.me; SameSite=Lax; Secure`,
                      ]
                    : [
                          `__Host-devserver_gate=${gate}; Path=/; HttpOnly; SameSite=Lax; Secure`,
                          `__Host-devserver_csrf=${csrf}; Path=/; SameSite=Lax; Secure`,
                      ];
                flushLedger();
                res.writeHead(303, {
                    location: item.requestedPath,
                    "set-cookie": cookiesOut,
                });
                return res.end();
            }

            const gateCookie = cookies["__Host-devserver_gate"];
            const csrfCookie = cookies["__Host-devserver_csrf"];
            const tok = bearerToken(req);
            const isMutation = method !== "GET" && method !== "HEAD";
            const hasBearer = Boolean(tok && state.tokens.has(tok));
            const hasCookieSession = Boolean(gateCookie && state.gateSessions.has(gateCookie));
            let hasValidSession = hasBearer || hasCookieSession;
            if (hasValidSession && isMutation && !hasBearer) {
                const csrfHeader = req.headers["x-chan-csrf"];
                const expectedCsrf = state.gateSessions.get(gateCookie)?.csrf;
                if (!csrfHeader || csrfHeader !== expectedCsrf) hasValidSession = false;
            }

            if (route === "GET /") {
                if (!hasValidSession) return json(res, 401, { error: "unauthorized" });
                return html(
                    res,
                    200,
                    '<!doctype html><html><head><meta charset="utf-8"><meta name="chan-launcher-host-os" content="linux"></head><body>Launcher Shell</body></html>',
                );
            }

            if (route === "GET /api/library/local-color" || route === "GET /api/local-color") {
                if (!hasValidSession) return json(res, 401, { error: "unauthorized" });
                return json(res, 200, { color: "#3b82f6" });
            }

            if (route === "GET /api/library/windows") {
                if (!hasValidSession) return json(res, 401, { error: "unauthorized" });
                return json(res, 200, state.windows);
            }

            if (route === "POST /api/library/windows") {
                if (!hasValidSession) return json(res, 401, { error: "unauthorized" });
                const reqBody = JSON.parse(body || "{}");
                const kind = reqBody.kind === "workspace" ? "workspace" : "terminal";
                const ordinal = state.windows.length + 1;
                const win = {
                    window_id: `w-${ordinal}`,
                    library_id: DEFAULT_LIBRARY_ID,
                    kind,
                    title: kind === "workspace" ? `chan Window ${ordinal}` : `Terminal Window ${ordinal}`,
                    ordinal,
                    label: "",
                    workspace_path: kind === "workspace" ? reqBody.workspace_path ?? "/srv/notes" : undefined,
                    prefix: kind === "workspace" ? "/api/notes-1a2b3c" : "/terminal",
                    token: "",
                    persisted: true,
                    connected: false,
                    holders: [],
                    active_transfer: false,
                    control: false,
                    hidden: false,
                    origin: reqBody.origin ?? "native",
                    start_terminal: Boolean(reqBody.start_terminal),
                };
                state.windows.push(win);
                flushLedger();
                return json(res, 200, win);
            }

            if (route === "GET /api/library/workspaces" || route === "GET /api/devserver/workspaces") {
                if (!hasValidSession) return json(res, 401, { error: "unauthorized" });
                return json(res, 200, state.workspaces);
            }

            if (route === "GET /api/library/tmux") {
                if (!hasValidSession) return json(res, 401, { error: "unauthorized" });
                return json(res, 200, []);
            }

            if (method === "GET" && (url.pathname === "/terminal/index.html" || /^\/api\/[^/]+\/index\.html$/.test(url.pathname))) {
                if (!hasValidSession) return json(res, 401, { error: "missing __Host-devserver_gate session cookie" });
                state.ledger.navigations.push({
                    transport,
                    path: url.pathname,
                    url: url.toString(),
                    params: Object.fromEntries(url.searchParams.entries()),
                    hasHostGateCookie: Boolean(gateCookie),
                    hasHostCsrfCookie: Boolean(csrfCookie),
                });
                flushLedger();
                return html(res, 200, renderTenantPage(url));
            }

            flushLedger();
            res.writeHead(404);
            res.end("unknown tenant route");
        };
    }

    const tenantWgServer = https.createServer({ key: tls.key, cert: tls.cert }, makeTenantHandler("wireguard"));
    const tenantDirectServer = https.createServer({ key: tls.key, cert: tls.cert }, makeTenantHandler("direct"));

    const controlServer = http.createServer(async (req, res) => {
        const url = new URL(req.url ?? "/", "http://127.0.0.1");
        const method = req.method ?? "GET";
        const route = `${method} ${url.pathname}`;
        const body = await readBody(req);

        if (route === "GET /_test/state") {
            return json(res, 200, {
                latestAuthorize: state.latestAuthorize,
                latestConsentId: state.latestConsentId,
                issuedTokens: state.issuedTokens,
                wg: state.wg,
                faults: state.faults,
                ledger: state.ledger,
            });
        }

        if (route === "POST /_test/start-wg-peer") {
            try {
                const payload = JSON.parse(body || "{}");
                const info = await startWgPeer(payload.client_public_key);
                return json(res, 200, { ok: true, ...info });
            } catch (err) {
                return json(res, 500, { error: err.message });
            }
        }

        if (route === "POST /_test/stop-wg-peer") {
            stopWgPeer();
            return json(res, 200, { ok: true });
        }

        if (route === "POST /_test/fault") {
            const patch = JSON.parse(body || "{}");
            if (typeof patch.brokenHostCookieDomain === "boolean") {
                state.faults.brokenHostCookieDomain = patch.brokenHostCookieDomain;
            }
            if (typeof patch.retireIngress === "boolean") {
                state.faults.retireIngress = patch.retireIngress;
                state.faults.ingressMode = patch.retireIngress ? "p2-only" : "p1-only";
            }
            if (patch.ingressMode === "p1-and-p2" || patch.ingressMode === "p1-only" || patch.ingressMode === "p2-only") {
                state.faults.ingressMode = patch.ingressMode;
                state.faults.retireIngress = patch.ingressMode === "p2-only";
            }
            if (typeof patch.failEntry === "boolean") {
                state.faults.failEntry = patch.failEntry;
            }
            return json(res, 200, { ok: true, faults: state.faults });
        }

        if (route === "POST /_test/confirm-latest") {
            const consentId = state.latestConsentId;
            const pending = consentId ? state.consents.get(consentId) : null;
            if (!pending) return json(res, 404, { error: "no pending consent" });
            state.consents.delete(consentId);
            state.latestConsentId = null;
            const code = randomBytes(16).toString("hex");
            state.codes.set(code, {
                challenge: pending.challenge,
                label: pending.label,
                wireguardKey: pending.wireguardKey,
            });
            state.ledger.consentActions.push({ action: "allow" });
            flushLedger();
            const callbackUrl = `chan://auth/callback?code=${encodeURIComponent(code)}&state=${encodeURIComponent(pending.stateNonce)}`;
            return json(res, 200, { code, state: pending.stateNonce, callbackUrl });
        }

        res.writeHead(404);
        res.end("unknown control route");
    });

    function closeAll() {
        stopWgPeer();
        identityServer.close();
        identityServer2.close();
        identityServer3.close();
        tenantWgServer.close();
        tenantDirectServer.close();
        controlServer.close();
    }

    return {
        identityServer,
        identityServer2,
        identityServer3,
        tenantWgServer,
        tenantDirectServer,
        tenantServer: tenantDirectServer,
        controlServer,
        state,
        closeAll,
    };
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
    const args = process.argv.slice(2);
    let tlsCert = null;
    let tlsKey = null;
    let wgPeerBin = null;
    let ledgerFile = null;
    let wgEndpointHost = "10.0.2.2";

    for (let i = 0; i < args.length; i += 1) {
        const a = args[i];
        if (a === "--tls-cert") tlsCert = args[++i];
        else if (a === "--tls-key") tlsKey = args[++i];
        else if (a === "--wg-peer-bin") wgPeerBin = args[++i];
        else if (a === "--ledger") ledgerFile = args[++i];
        else if (a === "--wg-endpoint-host") wgEndpointHost = args[++i];
        else {
            console.error(`unknown option: ${a}`);
            process.exit(2);
        }
    }
    if (!tlsCert || !tlsKey) {
        console.error("--tls-cert and --tls-key are required");
        process.exit(2);
    }
    const tls = { cert: readFileSync(tlsCert), key: readFileSync(tlsKey) };
    const gw = createAndroidMockGateway({ tls, wgPeerBin, wgEndpointHost, ledgerFile });

    process.on("SIGTERM", () => {
        gw.closeAll();
        process.exit(0);
    });
    process.on("SIGINT", () => {
        gw.closeAll();
        process.exit(0);
    });
    process.on("exit", () => gw.closeAll());

    gw.identityServer.listen(0, "127.0.0.1", () => {
        const idPort = gw.identityServer.address().port;
        gw.identityServer2.listen(0, "127.0.0.1", () => {
            const idPort2 = gw.identityServer2.address().port;
            gw.identityServer3.listen(0, "127.0.0.1", () => {
                const idPort3 = gw.identityServer3.address().port;
                gw.tenantWgServer.listen(0, "127.0.0.1", () => {
                    const tenantWgPort = gw.tenantWgServer.address().port;
                    gw.tenantDirectServer.listen(0, "127.0.0.1", () => {
                        const tenantPort = gw.tenantDirectServer.address().port;
                        gw.controlServer.listen(0, "127.0.0.1", () => {
                            const ctrlPort = gw.controlServer.address().port;
                            console.log(
                                `android-mock-gateway: ready identity_port=${idPort} identity_port2=${idPort2} identity_port3=${idPort3} tenant_port=${tenantPort} tenant_wg_port=${tenantWgPort} control_port=${ctrlPort}`,
                            );
                        });
                    });
                });
            });
        });
    });
}
