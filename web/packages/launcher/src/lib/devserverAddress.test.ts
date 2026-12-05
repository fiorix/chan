import { describe, expect, it } from "vitest";
import { addressOrigin, parseAddress, phoneAddressRefusal, validPort } from "./devserverAddress";

describe("parseAddress", () => {
  it("reads a bare host:port", () => {
    expect(parseAddress(" 127.0.0.1:8787 ")).toEqual({
      url: "http://127.0.0.1:8787",
      host: "127.0.0.1",
      port: 8787,
    });
  });

  it("reads a full URL, defaults its port by scheme and lifts the token", () => {
    const parsed = parseAddress("https://box.example.com?t=secret");
    expect(parsed?.host).toBe("box.example.com");
    expect(parsed?.port).toBe(443);
    expect(parsed?.token).toBe("secret");
    expect(parsed?.url).toBe("https://box.example.com/");
  });

  it("reads an empty ?t= as a request to clear the token", () => {
    expect(parseAddress("http://box:9000?t=")?.token).toBe("");
  });

  it("keeps a bracketed IPv6 host", () => {
    expect(parseAddress("[::1]:8787")).toMatchObject({ host: "[::1]", port: 8787 });
  });

  it("flags a missing or malformed port for the caller to reject", () => {
    expect(parseAddress("box")?.port).toBeNull();
    expect(parseAddress("box:")?.port).toBeNull();
    expect(parseAddress("box:abc")?.port).toBeNull();
    expect(parseAddress("bad host:80")).toEqual({ url: "", host: "", port: null });
  });

  it("returns null for blank input", () => {
    expect(parseAddress("   ")).toBeNull();
  });
});

describe("validPort", () => {
  it("accepts 1..65535 only", () => {
    expect(validPort(1)).toBe(true);
    expect(validPort(65535)).toBe(true);
    expect(validPort(0)).toBe(false);
    expect(validPort(65536)).toBe(false);
    expect(validPort(null)).toBe(false);
  });
});

describe("the phone's direct address rule", () => {
  it("takes another machine over https", () => {
    for (const raw of ["https://devbox.tail1234.ts.net/?t=tok", "https://100.101.102.103:8443"]) {
      expect(phoneAddressRefusal(parseAddress(raw)!), raw).toBeNull();
    }
  });

  it("refuses plain http with the tailscale serve hint", () => {
    for (const raw of ["http://100.101.102.103:8787", "devbox.tail1234.ts.net:8787", "http://127.example.com:8787"]) {
      const refusal = phoneAddressRefusal(parseAddress(raw)!) ?? "";
      expect(refusal, raw).toContain("over https only");
      expect(refusal, raw).toContain("tailscale serve --bg 8787");
    }
  });

  it("refuses an address that is the phone itself, as the status URL prints", () => {
    for (const raw of [
      "http://127.0.0.1:8787/?t=tok",
      "127.0.0.1:8787",
      "https://127.1.2.3:8787",
      "https://LOCALHOST:8443",
      "https://app.localhost",
      "https://localhost.:8443",
      "https://[::1]:8443",
      "https://0.0.0.0:8443",
      "https://[::]:8443",
      "https://[::ffff:127.0.0.1]:8443",
    ]) {
      const refusal = phoneAddressRefusal(parseAddress(raw)!) ?? "";
      expect(refusal, raw).toContain("is this phone");
      expect(refusal, raw).toContain("chan devserver status --url");
    }
  });

  it("fronts the port a plain-http address names, and the default behind https", () => {
    const hint = (raw: string) => phoneAddressRefusal(parseAddress(raw)!) ?? "";
    expect(hint("http://127.0.0.1:9123/?t=tok")).toContain("tailscale serve --bg 9123”");
    expect(hint("100.101.102.103:9123")).toContain("tailscale serve --bg 9123”");
    expect(hint("https://localhost:8443")).toContain("tailscale serve --bg 8787”");
  });

  it("names the origin an address is dialed at", () => {
    expect(addressOrigin("https://devbox.tail1234.ts.net/")).toBe("https://devbox.tail1234.ts.net");
    expect(addressOrigin("https://devbox.tail1234.ts.net:443/x")).toBe("https://devbox.tail1234.ts.net");
    expect(addressOrigin("http://127.0.0.1:9000")).not.toBe(addressOrigin("http://127.0.0.1:8787"));
    expect(addressOrigin("")).toBeNull();
  });
});
