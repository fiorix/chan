// Stub OpenID Connect issuer for the gateway-zone e2e. identity's generic
// OIDC provider points at this origin through OIDC_ISSUER; the stub answers
// discovery, the JWKS, the authorize bounce, the token endpoint and userinfo.
//
//   node stub-oidc.mjs <port> <cert> <key> <client-id> <client-secret> <redirect-uri> <email> [subject]
//
// It serves https with <cert> and <key> (a leaf the harness CA signed for
// 127.0.0.1), because identity's OIDC client has no plain-http switch and
// trusts the issuer only through its certificate store (SSL_CERT_FILE names
// the harness CA). The issuer is https://127.0.0.1:<port>, written exactly as
// identity's OIDC_ISSUER so discovery's `issuer` compares equal.
//
// Unlike stub-oauth.mjs it checks what identity sends, so a green run proves
// the relying-party side: the authorize parameters (code flow, S256, the
// fixed scopes, a nonce, the redirect URI equal to the registered
// <redirect-uri> as a real issuer compares it), the token request (form body, Basic credentials
// form-encoded before base64, the redirect URI, the PKCE verifier against the
// challenge, a one-use code, Accept: application/json) and the userinfo
// bearer. A refusal answers the OAuth error a real issuer would and logs one
// line naming the check, so a failed run says which side broke.
//
// The ID token is EdDSA (Ed25519), signed with a key made at start; its
// claims carry the nonce the authorize request sent, the client id as `aud`,
// and a verified email, so identity attaches by email without a userinfo
// call. Userinfo answers the same identity for completeness.
import crypto from "node:crypto";
import fs from "node:fs";
import https from "node:https";

const [
    port,
    certFile,
    keyFile,
    clientId,
    clientSecret,
    registeredRedirectUri,
    email,
    subject = "oidc-e2e-subject",
] = process.argv.slice(2);
const required = [port, certFile, keyFile, clientId, clientSecret, registeredRedirectUri, email];
if (required.some((value) => !value)) {
    console.error(
        "usage: stub-oidc.mjs <port> <cert> <key> <client-id> <client-secret> <redirect-uri> <email> [subject]",
    );
    process.exit(2);
}

const issuer = `https://127.0.0.1:${port}`;
const kid = "e2e-ed25519";
const { publicKey, privateKey } = crypto.generateKeyPairSync("ed25519");
const jwk = { ...publicKey.export({ format: "jwk" }), kid, use: "sig", alg: "EdDSA" };
const NAME = "E2E OIDC User";
const SCOPES = ["openid", "email", "profile"];

// code -> what the authorize request bound it to; deleted on first use.
const codes = new Map();
// access token -> subject, for userinfo.
const accessTokens = new Map();

const b64url = (bytes) => Buffer.from(bytes).toString("base64url");

function signIdToken(nonce) {
    const now = Math.floor(Date.now() / 1000);
    const header = { alg: "EdDSA", kid, typ: "JWT" };
    const claims = {
        iss: issuer,
        sub: subject,
        aud: clientId,
        exp: now + 300,
        iat: now,
        nonce,
        email,
        email_verified: true,
        name: NAME,
    };
    const input = `${b64url(JSON.stringify(header))}.${b64url(JSON.stringify(claims))}`;
    const signature = crypto.sign(null, Buffer.from(input), privateKey);
    return `${input}.${b64url(signature)}`;
}

function json(res, status, body) {
    res.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" });
    res.end(JSON.stringify(body));
}

function refuse(res, status, error, why) {
    console.log(`stub-oidc: refused (${error}): ${why}`);
    json(res, status, { error });
}

// application/x-www-form-urlencoded decoding of one Basic credential half
// (RFC 6749 section 2.3.1): `+` is a space, then percent-decoding.
function formDecode(value) {
    return decodeURIComponent(value.replace(/\+/g, " "));
}

function basicCredentials(header) {
    const match = /^Basic ([A-Za-z0-9+/=]+)$/.exec(header ?? "");
    if (!match) return null;
    const decoded = Buffer.from(match[1], "base64").toString("utf8");
    const colon = decoded.indexOf(":");
    if (colon < 0) return null;
    try {
        return { id: formDecode(decoded.slice(0, colon)), secret: formDecode(decoded.slice(colon + 1)) };
    } catch {
        return null;
    }
}

function readBody(req) {
    return new Promise((resolve, reject) => {
        let body = "";
        req.setEncoding("utf8");
        req.on("data", (chunk) => {
            body += chunk;
            if (body.length > 64 * 1024) reject(new Error("body too large"));
        });
        req.on("end", () => resolve(body));
        req.on("error", reject);
    });
}

function authorize(url, res) {
    const q = url.searchParams;
    const redirectUri = q.get("redirect_uri");
    const checks = [
        [q.get("response_type") === "code", "response_type is not code"],
        [q.get("client_id") === clientId, "client_id differs"],
        [q.get("code_challenge_method") === "S256", "code_challenge_method is not S256"],
        [Boolean(q.get("code_challenge")), "no code_challenge"],
        [Boolean(q.get("state")), "no state"],
        [Boolean(q.get("nonce")), "no nonce"],
        [
            (q.get("scope") ?? "").split(" ").sort().join(" ") === [...SCOPES].sort().join(" "),
            `scope is not exactly "${SCOPES.join(" ")}"`,
        ],
        [redirectUri === registeredRedirectUri, "redirect_uri is not the registered one"],
    ];
    const failed = checks.find(([ok]) => !ok);
    if (failed) {
        console.log(`stub-oidc: authorize refused: ${failed[1]}`);
        res.writeHead(400, { "content-type": "text/plain" });
        res.end(`stub-oidc: authorize refused: ${failed[1]}`);
        return;
    }
    const code = crypto.randomBytes(16).toString("base64url");
    codes.set(code, {
        redirectUri,
        challenge: q.get("code_challenge"),
        nonce: q.get("nonce"),
    });
    const redirect = new URL(redirectUri);
    redirect.searchParams.set("code", code);
    redirect.searchParams.set("state", q.get("state"));
    console.log("stub-oidc: authorize bounced to the redirect_uri");
    res.writeHead(302, { location: redirect.toString() });
    res.end();
}

async function token(req, res) {
    if (!(req.headers["content-type"] ?? "").startsWith("application/x-www-form-urlencoded")) {
        return refuse(res, 400, "invalid_request", "token request is not form-encoded");
    }
    if (!(req.headers.accept ?? "").includes("application/json")) {
        return refuse(res, 400, "invalid_request", "token request does not accept application/json");
    }
    const credentials = basicCredentials(req.headers.authorization);
    if (!credentials || credentials.id !== clientId || credentials.secret !== clientSecret) {
        return refuse(res, 401, "invalid_client", "Basic credentials missing or wrong");
    }
    const form = new URLSearchParams(await readBody(req));
    if (form.get("grant_type") !== "authorization_code") {
        return refuse(res, 400, "unsupported_grant_type", "grant_type is not authorization_code");
    }
    if (form.has("client_secret")) {
        return refuse(res, 400, "invalid_request", "client_secret in the body beside Basic");
    }
    const bound = codes.get(form.get("code") ?? "");
    // One use, whatever the outcome: a replayed code is refused.
    codes.delete(form.get("code") ?? "");
    if (!bound) {
        return refuse(res, 400, "invalid_grant", "unknown or used code");
    }
    if (form.get("redirect_uri") !== bound.redirectUri) {
        return refuse(res, 400, "invalid_grant", "redirect_uri differs from the authorize request");
    }
    const verifier = form.get("code_verifier") ?? "";
    const challenge = crypto.createHash("sha256").update(verifier).digest("base64url");
    if (!verifier || challenge !== bound.challenge) {
        return refuse(res, 400, "invalid_grant", "code_verifier does not match the S256 challenge");
    }
    const accessToken = crypto.randomBytes(24).toString("base64url");
    accessTokens.set(accessToken, subject);
    console.log("stub-oidc: token issued");
    json(res, 200, {
        access_token: accessToken,
        token_type: "Bearer",
        expires_in: 300,
        id_token: signIdToken(bound.nonce),
    });
}

function userinfo(req, res) {
    const match = /^Bearer (.+)$/.exec(req.headers.authorization ?? "");
    if (!match || !accessTokens.has(match[1])) {
        res.writeHead(401, { "www-authenticate": 'Bearer error="invalid_token"' });
        res.end();
        console.log("stub-oidc: userinfo refused: unknown bearer");
        return;
    }
    console.log("stub-oidc: userinfo answered");
    json(res, 200, { sub: subject, email, email_verified: true, name: NAME });
}

const server = https.createServer(
    { cert: fs.readFileSync(certFile), key: fs.readFileSync(keyFile) },
    (req, res) => {
        const url = new URL(req.url, issuer);
        const route = `${req.method} ${url.pathname}`;
        if (route === "GET /.well-known/openid-configuration") {
            return json(res, 200, {
                issuer,
                authorization_endpoint: `${issuer}/authorize`,
                token_endpoint: `${issuer}/token`,
                jwks_uri: `${issuer}/jwks`,
                userinfo_endpoint: `${issuer}/userinfo`,
                response_types_supported: ["code"],
                subject_types_supported: ["public"],
                id_token_signing_alg_values_supported: ["EdDSA"],
                scopes_supported: SCOPES,
                token_endpoint_auth_methods_supported: ["client_secret_basic"],
                code_challenge_methods_supported: ["S256"],
            });
        }
        if (route === "GET /jwks") {
            return json(res, 200, { keys: [jwk] });
        }
        if (route === "GET /authorize") {
            return authorize(url, res);
        }
        if (route === "POST /token") {
            return token(req, res).catch((error) =>
                refuse(res, 400, "invalid_request", `token request unreadable: ${error.message}`),
            );
        }
        if (route === "GET /userinfo") {
            return userinfo(req, res);
        }
        res.writeHead(404, { "content-type": "text/plain" });
        res.end("stub-oidc: unknown path");
    },
);

server.listen(Number(port), "127.0.0.1", () => {
    console.log(`stub-oidc listening at ${issuer} as ${email} (${subject})`);
});
