// The devserver form's Address field, parsed into the host/port/token the
// bridge stores. One field accepts EITHER a bare `host:port` (the local
// ssh-forward case) OR a full `http(s)://host:port?t=…` URL (the
// gateway/devserver-proxy case carrying a fixed token; port optional),
// mirroring what `chan devserver register <url>` accepts so the form and the
// CLI stay consistent. No wire change: the token rides write-only, and on an
// edit a full URL with an empty `?t=` explicitly clears the stored one.

export interface ParsedAddress {
  url: string;
  host: string;
  port: number | null;
  token?: string;
}

/** Parse the polymorphic Address:
 *   - `http(s)://host:port?t=…` → host + port (defaulted by scheme when
 *     absent) + the `t` query param (`?t=` clears on edit);
 *   - bare `host:port`          → host + port, no token.
 * Returns null only for blank input; an invalid port surfaces as
 * `port: null` for the caller to reject with a single message. */
export function parseAddress(raw: string): ParsedAddress | null {
  const s = raw.trim();
  if (!s) return null;
  if (/^https?:\/\//i.test(s)) {
    try {
      const u = new URL(s);
      const host = u.hostname;
      const port = u.port ? Number(u.port) : u.protocol === "https:" ? 443 : 80;
      const token = u.searchParams.get("t");
      u.searchParams.delete("t");
      u.hash = "";
      return {
        url: u.toString(),
        host,
        port: Number.isInteger(port) ? port : null,
        token: token ?? undefined,
      };
    } catch {
      return { url: "", host: "", port: null };
    }
  }
  const idx = s.lastIndexOf(":");
  if (idx <= 0 || idx === s.length - 1) {
    return { url: "", host: s, port: null };
  }
  const host = s.slice(0, idx).trim();
  const port = Number(s.slice(idx + 1).trim());
  // Reject a malformed host -- whitespace, or a leftover colon from a typo'd
  // double colon / scheme fragment. A bracketed [::1] IPv6 literal ends in "]",
  // not ":", so it survives.
  if (!host || /\s/.test(host) || host.endsWith(":")) {
    return { url: "", host: "", port: null };
  }
  return {
    url: Number.isInteger(port) ? `http://${host}:${port}` : "",
    host,
    port: Number.isInteger(port) ? port : null,
  };
}

export function validPort(p: number | null): p is number {
  return p !== null && Number.isInteger(p) && p >= 1 && p <= 65535;
}

/** What the phone app asks for in place of a direct address it will not use.
 * A plain-http address carries the devserver's own port, as its status URL
 * prints it; an https one names a front's port, so the hint falls back to the
 * devserver's default. */
function tailscaleServeHint(parsed: ParsedAddress): string {
  const port = /^https:/i.test(parsed.url) ? 8787 : parsed.port;
  return `on the machine with the devserver run “tailscale serve --bg ${port}”, then paste https://<machine>.<tailnet>.ts.net/?t=<token> with the token “chan devserver status --url” prints`;
}

/** Whether a URL host names the device it is dialed from: `localhost` or a
 * name under it, a loopback or unspecified address, an IPv4-mapped one
 * included. Takes the host as `URL.hostname` spells it. */
export function isThisDeviceHost(host: string): boolean {
  const h = host.replace(/^\[|\]$/g, "").replace(/\.+$/, "").toLowerCase();
  if (h === "localhost" || h.endsWith(".localhost")) return true;
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(h);
  if (v4) {
    const octets = v4.slice(1).map(Number);
    return octets[0] === 127 || octets.every((o) => o === 0);
  }
  if (h === "::1" || h === "::") return true;
  const mapped = /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(h);
  if (mapped) {
    const high = parseInt(mapped[1], 16);
    const low = parseInt(mapped[2], 16);
    return high >> 8 === 127 || (high === 0 && low === 0);
  }
  return false;
}

/** Why the phone app will not connect to a direct devserver at this address,
 * or null: it must name another machine, over https. Mirrors the phone's
 * connect, which is the check that holds; this one answers at save. */
export function phoneAddressRefusal(parsed: ParsedAddress): string | null {
  if (isThisDeviceHost(parsed.host)) {
    return `${parsed.host} is this phone, not the machine with the devserver: ${tailscaleServeHint(parsed)}.`;
  }
  if (!/^https:/i.test(parsed.url)) {
    return `A phone reaches a devserver over https only: ${tailscaleServeHint(parsed)}.`;
  }
  return null;
}

/** The origin an address is dialed at, or null when it does not parse. */
export function addressOrigin(url: string): string | null {
  try {
    return new URL(url).origin;
  } catch {
    return null;
  }
}
