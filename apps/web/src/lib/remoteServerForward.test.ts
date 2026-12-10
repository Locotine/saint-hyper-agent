import { afterEach, describe, expect, it, vi } from "vitest";

import {
  isRemoteForwardableLoopbackUrl,
  remoteServerForwarder,
  resetForwardedLocalOriginsForTests,
  resolveRemoteBrowserUrl,
} from "./remoteServerForward";

afterEach(() => {
  resetForwardedLocalOriginsForTests();
});

describe("remoteServerForwarder", () => {
  it("is null without a forwarding bridge and rejects without a host", async () => {
    expect(remoteServerForwarder("devbox", undefined)).toBeNull();
    const forwardPort = vi.fn(async () => "http://127.0.0.1:1/");
    await expect(
      remoteServerForwarder(null, forwardPort)?.("http://localhost:5173"),
    ).rejects.toThrow();
    expect(forwardPort).not.toHaveBeenCalled();
  });

  it("forwards the listed port and opens the same page on the local port", async () => {
    const forwardPort = vi.fn(async () => "http://127.0.0.1:41001/");
    const open = remoteServerForwarder("devbox", forwardPort);
    await expect(open?.("http://localhost:5173")).resolves.toBe("http://127.0.0.1:41001/");
    await expect(open?.("https://[::1]:8443/app?x=1")).resolves.toBe(
      "https://127.0.0.1:41001/app?x=1",
    );
    expect(forwardPort).toHaveBeenNthCalledWith(1, { host: "devbox", remotePort: 5173 });
    expect(forwardPort).toHaveBeenNthCalledWith(2, { host: "devbox", remotePort: 8443 });
  });

  it("preserves LAN relay reverse-proxy forward prefixes for paired phones", async () => {
    const forwardPort = vi.fn(
      async () => "http://192.168.1.5:3883/api/remote-ssh/forward/hk-1/3000/",
    );
    const open = remoteServerForwarder("devbox", forwardPort);
    await expect(open?.("http://localhost:3000/dashboard?tab=1")).resolves.toBe(
      "http://192.168.1.5:3883/api/remote-ssh/forward/hk-1/3000/dashboard?tab=1",
    );
  });

  it("uses the LAN/Tailscale isolated forward listener protocol even when forwarding https localhost", async () => {
    const forwardPort = vi.fn(async () => "http://100.64.0.1:51234/");
    const open = remoteServerForwarder("ac-ubuntu", forwardPort);
    await expect(open?.("https://localhost:3000/app?x=1")).resolves.toBe(
      "http://100.64.0.1:51234/app?x=1",
    );
  });

  it("forwards remote loopback URLs once without re-forwarding already-forwarded local origins", async () => {
    const forwardPort = vi.fn(async () => "http://127.0.0.1:49812/");
    const open = remoteServerForwarder("devbox", forwardPort);

    expect(isRemoteForwardableLoopbackUrl("http://localhost:3000")).toBe(true);
    expect(isRemoteForwardableLoopbackUrl("http://[::1]:5173/demo")).toBe(true);
    expect(isRemoteForwardableLoopbackUrl("http://0.0.0.0:8080")).toBe(true);
    expect(isRemoteForwardableLoopbackUrl("https://example.com")).toBe(false);

    await expect(resolveRemoteBrowserUrl("https://example.com/docs", open)).resolves.toBe(
      "https://example.com/docs",
    );
    expect(forwardPort).not.toHaveBeenCalled();

    const forwarded = await resolveRemoteBrowserUrl("http://localhost:5173/home", open);
    expect(forwarded).toBe("http://127.0.0.1:49812/home");
    expect(forwardPort).toHaveBeenCalledOnce();

    // Navigating to another path on the already-forwarded local origin must not re-forward port 49812.
    expect(isRemoteForwardableLoopbackUrl("http://127.0.0.1:49812/login")).toBe(false);
    await expect(resolveRemoteBrowserUrl("http://127.0.0.1:49812/login", open)).resolves.toBe(
      "http://127.0.0.1:49812/login",
    );
    expect(forwardPort).toHaveBeenCalledOnce();
  });
});
