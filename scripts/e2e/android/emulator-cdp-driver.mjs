// Zero-dependency Node 22+ Chrome DevTools Protocol driver for Android WebView
// over `adb forward tcp:<port> localabstract:webview_devtools_remote_<pid>`.
import { pathToFileURL } from "node:url";

async function fetchJson(url, timeoutMs = 5_000) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
        const res = await fetch(url, { signal: controller.signal });
        if (!res.ok) {
            throw new Error(`HTTP ${res.status} fetching ${url}`);
        }
        return await res.json();
    } finally {
        clearTimeout(timer);
    }
}

export async function waitForCdpTarget({
    port,
    host = "127.0.0.1",
    urlIncludes = null,
    timeoutMs = 20_000,
    pollMs = 250,
} = {}) {
    const deadline = Date.now() + timeoutMs;
    let lastErr = null;
    while (Date.now() < deadline) {
        try {
            const targets = await fetchJson(`http://${host}:${port}/json/list`, 3_000);
            if (Array.isArray(targets)) {
                const pages = targets.filter(
                    (t) => t && t.type === "page" && typeof t.webSocketDebuggerUrl === "string",
                );
                const match = urlIncludes
                    ? pages.find((t) => typeof t.url === "string" && t.url.includes(urlIncludes))
                    : pages[0];
                if (match) return match;
                lastErr = new Error(
                    `no matching page target (urlIncludes=${urlIncludes ?? "*"}; found=${JSON.stringify(pages.map((p) => p.url))})`,
                );
            }
        } catch (err) {
            lastErr = err;
        }
        await new Promise((r) => setTimeout(r, pollMs));
    }
    throw new Error(`timed out waiting for CDP target on ${host}:${port}: ${lastErr?.message ?? "unknown"}`);
}

export class CdpClient {
    constructor(wsUrl, { defaultTimeoutMs = 15_000 } = {}) {
        this.wsUrl = wsUrl;
        this.defaultTimeoutMs = defaultTimeoutMs;
        this.ws = null;
        this.nextId = 1;
        this.pending = new Map();
        this.eventListeners = new Map();
    }

    async connect(timeoutMs = this.defaultTimeoutMs) {
        return await new Promise((resolve, reject) => {
            const ws = new WebSocket(this.wsUrl);
            this.ws = ws;
            const timer = setTimeout(() => {
                try {
                    ws.close();
                } catch {}
                reject(new Error(`CDP WebSocket connect timeout (${this.wsUrl})`));
            }, timeoutMs);

            ws.addEventListener("open", () => {
                clearTimeout(timer);
                resolve(this);
            });
            ws.addEventListener("error", (ev) => {
                clearTimeout(timer);
                reject(new Error(`CDP WebSocket error: ${ev?.message ?? "connection failed"}`));
            });
            ws.addEventListener("close", () => {
                for (const [id, item] of this.pending.entries()) {
                    clearTimeout(item.timer);
                    item.reject(new Error(`CDP WebSocket closed before response to id=${id}`));
                }
                this.pending.clear();
            });
            ws.addEventListener("message", (ev) => {
                let msg;
                try {
                    msg = JSON.parse(String(ev.data));
                } catch {
                    return;
                }
                if (typeof msg.id === "number") {
                    const item = this.pending.get(msg.id);
                    if (!item) return;
                    this.pending.delete(msg.id);
                    clearTimeout(item.timer);
                    if (msg.error) {
                        item.reject(new Error(`CDP ${item.method}: ${msg.error.message ?? JSON.stringify(msg.error)}`));
                    } else {
                        item.resolve(msg.result ?? {});
                    }
                    return;
                }
                if (typeof msg.method === "string") {
                    const set = this.eventListeners.get(msg.method);
                    if (set) {
                        for (const fn of [...set]) {
                            try {
                                fn(msg.params ?? {});
                            } catch {}
                        }
                    }
                }
            });
        });
    }

    on(method, fn) {
        let set = this.eventListeners.get(method);
        if (!set) {
            set = new Set();
            this.eventListeners.set(method, set);
        }
        set.add(fn);
        return () => set.delete(fn);
    }

    send(method, params = {}, timeoutMs = this.defaultTimeoutMs) {
        if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
            return Promise.reject(new Error(`CDP socket not open for ${method}`));
        }
        const id = this.nextId++;
        return new Promise((resolve, reject) => {
            const timer = setTimeout(() => {
                this.pending.delete(id);
                reject(new Error(`CDP ${method} timed out after ${timeoutMs}ms`));
            }, timeoutMs);
            this.pending.set(id, { method, resolve, reject, timer });
            this.ws.send(JSON.stringify({ id, method, params }));
        });
    }

    async evalJson(expression, { awaitPromise = true, timeoutMs = this.defaultTimeoutMs } = {}) {
        const res = await this.send(
            "Runtime.evaluate",
            {
                expression,
                returnByValue: true,
                awaitPromise,
                userGesture: true,
            },
            timeoutMs,
        );
        if (res.exceptionDetails) {
            const detail =
                res.exceptionDetails.exception?.description ||
                res.exceptionDetails.text ||
                JSON.stringify(res.exceptionDetails);
            throw new Error(`Runtime.evaluate exception: ${detail}`);
        }
        return res.result?.value;
    }

    async waitForCondition(expression, { timeoutMs = 15_000, pollMs = 150, label = "condition" } = {}) {
        const deadline = Date.now() + timeoutMs;
        let lastVal = undefined;
        let lastErr = null;
        while (Date.now() < deadline) {
            try {
                lastVal = await this.evalJson(expression, { timeoutMs: Math.min(5_000, timeoutMs) });
                if (lastVal) return lastVal;
                lastErr = null;
            } catch (err) {
                lastErr = err;
            }
            await new Promise((r) => setTimeout(r, pollMs));
        }
        throw new Error(
            `timed out waiting for ${label} (lastVal=${JSON.stringify(lastVal)}, lastErr=${lastErr?.message ?? "none"})`,
        );
    }

    async getNavigationHistory() {
        return await this.send("Page.getNavigationHistory");
    }

    async navigate(url, timeoutMs = 20_000) {
        await this.send("Page.enable");
        const loaded = new Promise((resolve) => {
            const off = this.on("Page.loadEventFired", () => {
                off();
                resolve();
            });
            setTimeout(() => {
                off();
                resolve();
            }, timeoutMs);
        });
        await this.send("Page.navigate", { url });
        await loaded;
    }

    async captureScreenshotPngBase64() {
        const res = await this.send("Page.captureScreenshot", { format: "png" });
        return res.data;
    }

    async imeSetComposition(text, selectionStart = text.length, selectionEnd = text.length) {
        await this.send("Input.imeSetComposition", { text, selectionStart, selectionEnd });
    }

    async insertText(text) {
        await this.send("Input.insertText", { text });
    }

    async dispatchKeyEvent(params) {
        await this.send("Input.dispatchKeyEvent", params);
    }

    async clickPoint(x, y) {
        await this.send("Input.dispatchMouseEvent", { type: "mousePressed", x, y, button: "left", clickCount: 1 });
        await this.send("Input.dispatchMouseEvent", { type: "mouseReleased", x, y, button: "left", clickCount: 1 });
    }

    close() {
        if (this.ws) {
            try {
                this.ws.close();
            } catch {}
            this.ws = null;
        }
    }
}

export async function connectToCdp(options) {
    const target = await waitForCdpTarget(options);
    const client = new CdpClient(target.webSocketDebuggerUrl, {
        defaultTimeoutMs: options?.defaultTimeoutMs ?? 15_000,
    });
    await client.connect();
    return { client, target };
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
    const [cmd, portStr, arg1] = process.argv.slice(2);
    const port = Number(portStr);
    if (!cmd || !Number.isInteger(port) || port <= 0) {
        console.error("usage: emulator-cdp-driver.mjs list|eval|history|screenshot PORT [EXPR]");
        process.exit(2);
    }
    try {
        if (cmd === "list") {
            const targets = await fetchJson(`http://127.0.0.1:${port}/json/list`, 5_000);
            console.log(JSON.stringify(targets, null, 2));
        } else {
            const { client } = await connectToCdp({ port });
            try {
                if (cmd === "eval") {
                    const value = await client.evalJson(arg1 ?? "location.href");
                    console.log(JSON.stringify(value));
                } else if (cmd === "history") {
                    const history = await client.getNavigationHistory();
                    console.log(JSON.stringify(history));
                } else if (cmd === "screenshot") {
                    const b64 = await client.captureScreenshotPngBase64();
                    console.log(b64);
                } else {
                    console.error(`unknown command: ${cmd}`);
                    process.exitCode = 2;
                }
            } finally {
                client.close();
            }
        }
    } catch (err) {
        console.error(`emulator-cdp-driver: ${err.message}`);
        process.exitCode = 1;
    }
}
