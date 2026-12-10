import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  PAIRED_HOSTS_STORAGE_KEY,
  classifyHostKind,
  normalizeSaintHostInput,
  usePairedHostsStore,
} from "./pairedHostsStore";

function createMemoryStorage(): Storage {
  const store = new Map<string, string>();
  return {
    get length() {
      return store.size;
    },
    clear: () => store.clear(),
    getItem: (key) => store.get(key) ?? null,
    key: (index) => [...store.keys()][index] ?? null,
    removeItem: (key) => {
      store.delete(key);
    },
    setItem: (key, value) => {
      store.set(key, String(value));
    },
  };
}

describe("pairedHostsStore", () => {
  beforeEach(() => {
    vi.stubGlobal("window", { localStorage: createMemoryStorage() });
    usePairedHostsStore.setState({ hosts: [], hubOpen: false, statusByUrl: {} });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("classifies Tailscale MagicDNS, Tailscale CGNAT IPs, LAN IPs, and direct web hosts", () => {
    expect(classifyHostKind("workstation.tail1234.ts.net")).toBe("tailscale");
    expect(classifyHostKind("100.94.243.39")).toBe("tailscale");
    expect(classifyHostKind("192.168.1.50")).toBe("lan");
    expect(classifyHostKind("10.0.0.8")).toBe("lan");
    expect(classifyHostKind("172.16.4.2")).toBe("lan");
    expect(classifyHostKind("localhost")).toBe("direct");
    expect(classifyHostKind("saint.example.com")).toBe("direct");
  });

  it("normalizes Tailscale hostnames, LAN IPs, QR pairing URLs, and direct web URLs", () => {
    expect(normalizeSaintHostInput("my-pc.tailabc.ts.net")).toMatchObject({
      origin: "https://my-pc.tailabc.ts.net",
      navigationUrl: "https://my-pc.tailabc.ts.net/",
      kind: "tailscale",
      isHttps: true,
    });

    expect(normalizeSaintHostInput("100.94.243.39:3883")).toMatchObject({
      origin: "http://100.94.243.39:3883",
      navigationUrl: "http://100.94.243.39:3883/",
      kind: "tailscale",
      isHttps: false,
    });

    expect(
      normalizeSaintHostInput("https://my-pc.tailabc.ts.net/pair#token=ABCDEF123456"),
    ).toMatchObject({
      origin: "https://my-pc.tailabc.ts.net",
      navigationUrl: "https://my-pc.tailabc.ts.net/pair#token=ABCDEF123456",
      kind: "tailscale",
      isHttps: true,
    });

    expect(normalizeSaintHostInput("http://localhost:3773")).toMatchObject({
      origin: "http://localhost:3773",
      navigationUrl: "http://localhost:3773/",
      kind: "direct",
      isHttps: false,
    });

    expect(normalizeSaintHostInput("ftp://example.com")).toBeNull();
    expect(normalizeSaintHostInput("   ")).toBeNull();
  });

  it("persists multiple hosts, supports rename, and removes hosts cleanly", () => {
    const store = usePairedHostsStore.getState();
    store.upsertHost({ url: "https://home-pc.tail1.ts.net", name: "Home PC" });
    store.upsertHost({ url: "http://100.94.243.39:3883", name: "Work PC" });
    store.upsertHost({ url: "http://localhost:3773", name: "Direct Web" });

    expect(usePairedHostsStore.getState().hosts).toHaveLength(3);

    usePairedHostsStore.getState().renameHost("http://100.94.243.39:3883", "Office Desktop");
    expect(
      usePairedHostsStore.getState().hosts.find((h) => h.url === "http://100.94.243.39:3883")?.name,
    ).toBe("Office Desktop");

    usePairedHostsStore.getState().removeHost("http://localhost:3773");
    expect(usePairedHostsStore.getState().hosts).toHaveLength(2);
    const persisted = JSON.parse(
      window.localStorage.getItem(PAIRED_HOSTS_STORAGE_KEY) ?? "[]",
    ) as Array<{ url: string }>;
    expect(persisted).toHaveLength(2);
  });
});
