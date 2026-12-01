// Zero-dependency Node 22+ loopback HTTP/HTTPS + RFC 6455 WebSocket mock server
// for Android Emulator Tier 4 live WebView 124 IME PTY byte capture and
// Chrome-on-Android devserver launcher verification.
import { createHash } from "node:crypto";
import { appendFileSync, existsSync, readFileSync, statSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { extname, join, normalize, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

const MIME_TYPES = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".mjs": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".json": "application/json; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".ico": "image/x-icon",
    ".woff2": "font/woff2",
    ".woff": "font/woff",
    ".ttf": "font/ttf",
    ".wasm": "application/wasm",
    ".txt": "text/plain; charset=utf-8",
};

function encodeWsFrame(opcode, payloadBuf) {
    const payload = Buffer.isBuffer(payloadBuf) ? payloadBuf : Buffer.from(payloadBuf);
    const len = payload.length;
    let header;
    if (len < 126) {
        header = Buffer.alloc(2);
        header[0] = 0x80 | opcode;
        header[1] = len;
    } else if (len < 65536) {
        header = Buffer.alloc(4);
        header[0] = 0x80 | opcode;
        header[1] = 126;
        header.writeUInt16BE(len, 2);
    } else {
        header = Buffer.alloc(10);
        header[0] = 0x80 | opcode;
        header[1] = 127;
        header.writeBigUInt64BE(BigInt(len), 2);
    }
    return Buffer.concat([header, payload]);
}

function sendWsText(socket, text) {
    if (!socket.destroyed) socket.write(encodeWsFrame(0x1, Buffer.from(text, "utf8")));
}

function sendWsBinary(socket, buf) {
    if (!socket.destroyed) socket.write(encodeWsFrame(0x2, buf));
}

function sendWsPong(socket, buf) {
    if (!socket.destroyed) socket.write(encodeWsFrame(0xa, buf));
}

function attachWsDecoder(socket, onFrame) {
    let buf = Buffer.alloc(0);
    socket.on("data", (chunk) => {
        buf = Buffer.concat([buf, chunk]);
        while (buf.length >= 2) {
            const b0 = buf[0];
            const b1 = buf[1];
            const opcode = b0 & 0x0f;
            const masked = (b1 & 0x80) !== 0;
            let payloadLen = b1 & 0x7f;
            let offset = 2;
            if (payloadLen === 126) {
                if (buf.length < 4) return;
                payloadLen = buf.readUInt16BE(2);
                offset = 4;
            } else if (payloadLen === 127) {
                if (buf.length < 10) return;
                payloadLen = Number(buf.readBigUInt64BE(2));
                offset = 10;
            }
            const maskLen = masked ? 4 : 0;
            const totalLen = offset + maskLen + payloadLen;
            if (buf.length < totalLen) return;
            const maskKey = masked ? buf.subarray(offset, offset + 4) : null;
            const payload = Buffer.from(buf.subarray(offset + maskLen, totalLen));
            if (maskKey) {
                for (let i = 0; i < payload.length; i += 1) {
                    payload[i] ^= maskKey[i & 3];
                }
            }
            buf = buf.subarray(totalLen);
            if (opcode === 0x8) {
                socket.end(encodeWsFrame(0x8, Buffer.alloc(0)));
                return;
            }
            if (opcode === 0x9) {
                sendWsPong(socket, payload);
                continue;
            }
            if (opcode === 0x1 || opcode === 0x2) {
                onFrame(opcode, payload);
            }
        }
    });
}

function upgradeWebSocket(req, socket) {
    const key = req.headers["sec-websocket-key"];
    if (!key) {
        socket.write("HTTP/1.1 400 Bad Request\r\n\r\n");
        socket.destroy();
        return false;
    }
    const accept = createHash("sha1").update(String(key) + WS_GUID).digest("base64");
    socket.write(
        "HTTP/1.1 101 Switching Protocols\r\n" +
            "Upgrade: websocket\r\n" +
            "Connection: Upgrade\r\n" +
            `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    return true;
}

function serveStaticFile(distDir, pathname, res, { injectHeadHtml = "" } = {}) {
    const rel = pathname === "/" ? "/index.html" : pathname;
    const resolvedDist = resolve(distDir);
    const full = resolve(resolvedDist, normalize(rel).replace(/^[/\\]+/, ""));
    if (!full.startsWith(resolvedDist)) {
        res.writeHead(403);
        res.end("forbidden");
        return;
    }
    let target = full;
    if (!existsSync(target) || statSync(target).isDirectory()) {
        target = join(resolvedDist, "index.html");
    }
    if (!existsSync(target)) {
        res.writeHead(404);
        res.end("not found");
        return;
    }
    const ext = extname(target).toLowerCase();
    res.writeHead(200, {
        "content-type": MIME_TYPES[ext] ?? "application/octet-stream",
        "cache-control": "no-store",
    });
    if (injectHeadHtml && ext === ".html") {
        const raw = readFileSync(target, "utf8");
        const injected = raw.includes("</head>") ? raw.replace("</head>", `${injectHeadHtml}\n  </head>`) : raw;
        res.end(injected);
        return;
    }
    res.end(readFileSync(target));
}

function json(res, status, body) {
    res.writeHead(status, {
        "content-type": "application/json; charset=utf-8",
        "cache-control": "no-store",
    });
    res.end(JSON.stringify(body));
}

export function createMockTerminalServer({
    distDir,
    ptyLogFile = null,
    tls = null,
    surface = "terminal",
} = {}) {
    const state = {
        currentCase: "unmarked",
        nextSessionNum: 1,
        nextNameNum: 1,
        captured: [],
        sessionLayout: null,
        wsCount: 0,
    };

    function recordInput(sessionId, data, binary) {
        const buf = binary ? Buffer.from(data, "latin1") : Buffer.from(data, "utf8");
        const entry = {
            ts: new Date().toISOString(),
            case: state.currentCase,
            sessionId,
            hex: buf.toString("hex"),
            data,
            binary: Boolean(binary),
        };
        state.captured.push(entry);
        if (ptyLogFile) {
            appendFileSync(ptyLogFile, JSON.stringify(entry) + "\n");
        }
        return buf;
    }

    function handleRequest(req, res) {
        const url = new URL(req.url ?? "/", "http://localhost");
        const method = req.method ?? "GET";
        const path = url.pathname;

        let body = "";
        req.on("data", (c) => {
            body += c;
        });
        req.on("end", () => {
            if (method === "POST" && path === "/_test/marker") {
                try {
                    const parsed = JSON.parse(body || "{}");
                    state.currentCase = String(parsed.case ?? "unmarked");
                    return json(res, 200, { ok: true, case: state.currentCase });
                } catch (err) {
                    return json(res, 400, { error: err.message });
                }
            }
            if (method === "GET" && path === "/_test/pty-bytes") {
                return json(res, 200, {
                    case: state.currentCase,
                    wsCount: state.wsCount,
                    entries: state.captured,
                });
            }
            if (method === "POST" && path === "/_test/clear") {
                state.captured = [];
                return json(res, 200, { ok: true });
            }

            if (surface === "devserver") {
                if (path === "/api/library/windows" && method === "GET") {
                    return json(res, 200, []);
                }
                if (path === "/api/library/workspaces" && method === "GET") {
                    return json(res, 200, [
                        {
                            workspace_id: "notes-local",
                            path: "/srv/notes",
                            label: "notes",
                            on: true,
                            library_id: "local",
                            devserver_id: null,
                            prefix: "notes-local",
                            status: "running",
                        },
                    ]);
                }
                if (
                    method === "GET" &&
                    (path === "/api/library/devservers" ||
                        path === "/api/library/gateways" ||
                        path === "/api/library/tmux")
                ) {
                    return json(res, 200, []);
                }
                if (path === "/api/library/local-color" || path === "/api/local-color") {
                    return json(res, 200, { color: "#3b82f6" });
                }
                if (path === "/api/library/version" || path === "/api/info") {
                    return json(res, 200, { version: "0.136.0", surface: "devserver" });
                }
                if (path === "/api/preferences" && method === "GET") {
                    return json(res, 200, { theme: "dark" });
                }
                return serveStaticFile(distDir, path, res, {
                    injectHeadHtml:
                        '    <meta name="chan-launcher-surface" content="devserver" />\n    <meta name="chan-launcher-host-os" content="linux" />',
                });
            }

            if (path === "/api/info" && method === "GET") {
                return json(res, 200, { version: "0.136.0", name: "chan-u10", surface: "devserver" });
            }
            if (path === "/api/preferences") {
                if (method === "GET") {
                    return json(res, 200, {
                        theme: "dark",
                        terminal: { program_status: true, font_size: 14 },
                    });
                }
                res.writeHead(204);
                return res.end();
            }
            if (path === "/api/session") {
                if (method === "GET") {
                    return json(res, 200, state.sessionLayout ?? {});
                }
                try {
                    state.sessionLayout = JSON.parse(body || "{}");
                } catch {}
                res.writeHead(204);
                return res.end();
            }
            if (path === "/api/terminal/shells" && method === "GET") {
                return json(res, 200, {
                    shells: [{ id: "sh", label: "sh", default: true }],
                    default_shell: "sh",
                });
            }
            if (path === "/api/terminal/next-name" && method === "GET") {
                res.writeHead(200, { "content-type": "text/plain; charset=utf-8" });
                return res.end(`shell-${state.nextNameNum++}`);
            }
            if (path === "/api/terminal/roster" && method === "GET") {
                return json(res, 200, { sessions: [] });
            }
            if (path === "/api/local-color" && method === "GET") {
                return json(res, 200, { color: "#3b82f6" });
            }
            if (path === "/api/local-theme" && method === "GET") {
                return json(res, 200, { theme: "dark" });
            }
            if (path.startsWith("/api/")) {
                return json(res, 200, {});
            }

            return serveStaticFile(distDir, path, res);
        });
    }

    function handleUpgrade(req, socket) {
        const url = new URL(req.url ?? "/", "http://localhost");
        const path = url.pathname;
        if (!upgradeWebSocket(req, socket)) return;
        state.wsCount += 1;

        if (path === "/api/library/windows/watch") {
            sendWsText(
                socket,
                JSON.stringify({
                    surface: "devserver",
                    windows: [],
                    workspaces: [],
                    devservers: [],
                    gateways: [],
                }),
            );
            attachWsDecoder(socket, () => {});
            return;
        }

        if (path === "/ws") {
            attachWsDecoder(socket, (opcode, payload) => {
                if (opcode !== 0x1) return;
                try {
                    const msg = JSON.parse(payload.toString("utf8"));
                    if (msg.type === "ping") sendWsText(socket, JSON.stringify({ type: "pong" }));
                } catch {}
            });
            return;
        }

        if (path.endsWith("/api/terminal/ws")) {
            const sessionId = url.searchParams.get("session") || `pty-u10-${state.nextSessionNum++}`;
            const prompt = Buffer.from("chan-u10$ ", "utf8");
            sendWsText(
                socket,
                JSON.stringify({
                    type: "session",
                    id: sessionId,
                    generation: 1,
                    seq: prompt.length,
                    replay_bytes: prompt.length,
                    missed_bytes: 0,
                    cols: 80,
                    rows: 24,
                    cwd: "/tmp",
                    cwd_rel: ".",
                }),
            );
            sendWsBinary(socket, prompt);
            sendWsText(
                socket,
                JSON.stringify({
                    type: "ready",
                    cols: 80,
                    rows: 24,
                    cwd: "/tmp",
                    cwd_rel: ".",
                }),
            );
            attachWsDecoder(socket, (opcode, payload) => {
                if (opcode !== 0x1) return;
                let msg;
                try {
                    msg = JSON.parse(payload.toString("utf8"));
                } catch {
                    return;
                }
                if (msg.type === "ping") {
                    sendWsText(socket, JSON.stringify({ type: "pong" }));
                    return;
                }
                if (msg.type === "input" && typeof msg.data === "string") {
                    const raw = recordInput(sessionId, msg.data, msg.binary === true);
                    if (raw.length > 0) {
                        const visible = msg.data.replace(/\r/g, "\r\nchan-u10$ ");
                        sendWsBinary(socket, Buffer.from(visible, "utf8"));
                    }
                }
            });
            return;
        }

        attachWsDecoder(socket, () => {});
    }

    const server = tls
        ? https.createServer({ key: tls.key, cert: tls.cert }, handleRequest)
        : http.createServer(handleRequest);
    server.on("upgrade", handleUpgrade);

    return { server, state };
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
    const args = process.argv.slice(2);
    let port = 0;
    let distDir = null;
    let ptyLogFile = null;
    let tlsCert = null;
    let tlsKey = null;
    let surface = "terminal";

    for (let i = 0; i < args.length; i += 1) {
        const a = args[i];
        if (a === "--port") port = Number(args[++i]);
        else if (a === "--dist") distDir = args[++i];
        else if (a === "--pty-log") ptyLogFile = args[++i];
        else if (a === "--tls-cert") tlsCert = args[++i];
        else if (a === "--tls-key") tlsKey = args[++i];
        else if (a === "--surface") surface = args[++i];
        else {
            console.error(`unknown option: ${a}`);
            process.exit(2);
        }
    }
    if (!distDir || !existsSync(distDir)) {
        console.error(`--dist directory missing: ${distDir ?? "(unset)"}`);
        process.exit(2);
    }
    const tls = tlsCert && tlsKey ? { cert: readFileSync(tlsCert), key: readFileSync(tlsKey) } : null;
    const { server } = createMockTerminalServer({ distDir, ptyLogFile, tls, surface });
    server.listen(port, "127.0.0.1", () => {
        const bound = server.address();
        const proto = tls ? "https" : "http";
        console.log(`mock-terminal-server: ready origin=${proto}://localhost:${bound.port} surface=${surface}`);
    });
}
