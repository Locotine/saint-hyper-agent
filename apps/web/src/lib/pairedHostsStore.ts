// FILE: pairedHostsStore.ts
// Purpose: Persists multiple paired Tailscale/LAN hosts and direct Saint web servers so a
//          single phone, tablet, or PWA can check reachability and switch between hosts.
// Layer: Web multi-host connection store

import { create } from "zustand";
import { isElectron } from "~/env";

export const PAIRED_HOSTS_STORAGE_KEY = "saint:paired-hosts:v1";

export type SavedSaintHostKind = "tailscale" | "lan" | "direct";

export interface SavedSaintHost {
  readonly id: string;
  readonly name: string;
  readonly url: string;
  readonly kind: SavedSaintHostKind;
  readonly isHttps: boolean;
  readonly addedAt: string;
  readonly lastConnectedAt: string;
}

export type HostReachabilityStatus = "unknown" | "checking" | "online" | "offline";

export function classifyHostKind(hostname: string): SavedSaintHostKind {
  const lower = hostname.trim().toLowerCase();
  if (lower.endsWith(".ts.net")) return "tailscale";
  const parts = lower.split(".").map((n) => Number.parseInt(n, 10));
  if (parts.length === 4 && parts.every((n) => Number.isInteger(n) && n >= 0 && n <= 255)) {
    const [a, b] = parts as [number, number, number, number];
    if (a === 100 && b >= 64 && b <= 127) return "tailscale";
    if (a === 192 && b === 168) return "lan";
    if (a === 10) return "lan";
    if (a === 172 && b >= 16 && b <= 31) return "lan";
  }
  return "direct";
}

export function normalizeSaintHostInput(rawInput: string): {
  readonly origin: string;
  readonly navigationUrl: string;
  readonly hostname: string;
  readonly kind: SavedSaintHostKind;
  readonly isHttps: boolean;
} | null {
  const trimmed = rawInput.trim();
  if (!trimmed) return null;

  let candidate = trimmed;
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(candidate)) {
    const lower = candidate.toLowerCase();
    const prefersHttps = lower.includes(".ts.net");
    candidate = `${prefersHttps ? "https" : "http"}://${candidate}`;
  }

  let parsed: URL;
  try {
    parsed = new URL(candidate);
  } catch {
    return null;
  }

  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return null;
  }
  if (!parsed.hostname) return null;

  const origin = parsed.origin;
  const hasPairingFragment =
    parsed.pathname === "/pair" &&
    (parsed.hash.includes("token=") || parsed.search.includes("token="));
  const navigationUrl = hasPairingFragment ? parsed.toString() : `${origin}/`;

  return {
    origin,
    navigationUrl,
    hostname: parsed.hostname,
    kind: classifyHostKind(parsed.hostname),
    isHttps: parsed.protocol === "https:",
  };
}

function readStoredHosts(): SavedSaintHost[] {
  if (typeof window === "undefined") return [];
  try {
    const raw = window.localStorage.getItem(PAIRED_HOSTS_STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const valid: SavedSaintHost[] = [];
    for (const item of parsed) {
      if (!item || typeof item !== "object") continue;
      const rec = item as Record<string, unknown>;
      if (typeof rec.url !== "string" || typeof rec.name !== "string") continue;
      const normalized = normalizeSaintHostInput(rec.url);
      if (!normalized) continue;
      valid.push({
        id: typeof rec.id === "string" && rec.id.length > 0 ? rec.id : normalized.origin,
        name: rec.name.trim() || normalized.hostname,
        url: normalized.origin,
        kind:
          rec.kind === "tailscale" || rec.kind === "lan" || rec.kind === "direct"
            ? rec.kind
            : normalized.kind,
        isHttps: normalized.isHttps,
        addedAt: typeof rec.addedAt === "string" ? rec.addedAt : new Date().toISOString(),
        lastConnectedAt:
          typeof rec.lastConnectedAt === "string" ? rec.lastConnectedAt : new Date().toISOString(),
      });
    }
    return valid;
  } catch {
    return [];
  }
}

function writeStoredHosts(hosts: readonly SavedSaintHost[]): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(PAIRED_HOSTS_STORAGE_KEY, JSON.stringify(hosts));
  } catch {
    // Ignore storage quota errors.
  }
}

export async function probeHostReachability(
  origin: string,
  timeoutMs = 3_000,
): Promise<"online" | "offline"> {
  if (typeof fetch === "undefined") return "offline";
  const currentOrigin = typeof window !== "undefined" ? window.location.origin : "";
  const isSameOrigin = currentOrigin === origin;

  const tryFetch = async (url: string, mode: RequestMode): Promise<boolean> => {
    const controller = new AbortController();
    const timer = window.setTimeout(() => controller.abort(), timeoutMs);
    try {
      const response = await fetch(url, {
        method: "GET",
        mode,
        cache: "no-store",
        signal: controller.signal,
      });
      // In "no-cors" mode an opaque response still proves TCP + HTTP responded.
      return response.type === "opaque" || response.ok || response.status === 401;
    } catch {
      return false;
    } finally {
      window.clearTimeout(timer);
    }
  };

  // First try the CORS-enabled LAN relay health endpoint.
  if (await tryFetch(`${origin}/api/lan-relay/health`, "cors")) {
    return "online";
  }
  // Direct saint-server (non-relay) web hosts expose /health or /; fallback for same-origin or no-cors ping.
  if (isSameOrigin && (await tryFetch(`${origin}/health`, "same-origin"))) {
    return "online";
  }
  if (await tryFetch(`${origin}/api/lan-relay/health`, "no-cors")) {
    return "online";
  }
  return "offline";
}

interface PairedHostsStoreState {
  readonly hosts: readonly SavedSaintHost[];
  readonly hubOpen: boolean;
  readonly statusByUrl: Readonly<Record<string, HostReachabilityStatus>>;
  openHub: () => void;
  closeHub: () => void;
  upsertHost: (input: {
    readonly url: string;
    readonly name?: string | undefined;
    readonly touchLastConnected?: boolean | undefined;
  }) => SavedSaintHost | null;
  renameHost: (url: string, name: string) => void;
  removeHost: (url: string) => void;
  refreshStatuses: () => Promise<void>;
}

export const usePairedHostsStore = create<PairedHostsStoreState>((set, get) => ({
  hosts: readStoredHosts(),
  hubOpen: false,
  statusByUrl: {},
  openHub: () => {
    set({ hubOpen: true });
    void get().refreshStatuses();
  },
  closeHub: () => set({ hubOpen: false }),
  upsertHost: (input) => {
    const normalized = normalizeSaintHostInput(input.url);
    if (!normalized) return null;
    const now = new Date().toISOString();
    const current = get().hosts;
    const existing = current.find((h) => h.url === normalized.origin);
    const nextEntry: SavedSaintHost = {
      id: existing?.id ?? normalized.origin,
      name:
        input.name?.trim() ||
        existing?.name ||
        (normalized.hostname === "localhost" || normalized.hostname === "127.0.0.1"
          ? "Local Saint Server"
          : normalized.hostname.replace(/\.ts\.net$/i, "")),
      url: normalized.origin,
      kind: normalized.kind,
      isHttps: normalized.isHttps,
      addedAt: existing?.addedAt ?? now,
      lastConnectedAt: input.touchLastConnected ? now : (existing?.lastConnectedAt ?? now),
    };
    const nextHosts = [nextEntry, ...current.filter((h) => h.url !== normalized.origin)].sort(
      (a, b) => b.lastConnectedAt.localeCompare(a.lastConnectedAt),
    );
    writeStoredHosts(nextHosts);
    set({ hosts: nextHosts });
    return nextEntry;
  },
  renameHost: (url, name) => {
    const trimmed = name.trim();
    if (!trimmed) return;
    const nextHosts = get().hosts.map((host) =>
      host.url === url ? { ...host, name: trimmed.slice(0, 64) } : host,
    );
    writeStoredHosts(nextHosts);
    set({ hosts: nextHosts });
  },
  removeHost: (url) => {
    const nextHosts = get().hosts.filter((host) => host.url !== url);
    writeStoredHosts(nextHosts);
    set((state) => {
      const nextStatus = { ...state.statusByUrl };
      delete nextStatus[url];
      return { hosts: nextHosts, statusByUrl: nextStatus };
    });
  },
  refreshStatuses: async () => {
    const hosts = get().hosts;
    if (hosts.length === 0) return;
    set((state) => {
      const checking: Record<string, HostReachabilityStatus> = { ...state.statusByUrl };
      for (const host of hosts) checking[host.url] = "checking";
      return { statusByUrl: checking };
    });
    await Promise.all(
      hosts.map(async (host) => {
        const status = await probeHostReachability(host.url);
        set((state) => ({
          statusByUrl: {
            ...state.statusByUrl,
            [host.url]: status,
          },
        }));
      }),
    );
  },
}));

/** Records the current web/PWA origin in the saved host list when a session connects. */
export function recordCurrentWebHostConnection(): void {
  if (isElectron || typeof window === "undefined") return;
  const origin = window.location.origin;
  if (!origin.startsWith("http://") && !origin.startsWith("https://")) return;

  // Record immediately with hostname, then enrich with the desktop host's display name if behind LAN relay.
  usePairedHostsStore.getState().upsertHost({
    url: origin,
    touchLastConnected: true,
  });

  void fetch("/api/lan-relay/session", {
    method: "GET",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  })
    .then((res) => (res.ok ? (res.json() as Promise<{ hostName?: string }>) : null))
    .then((data) => {
      const hostName = data?.hostName?.trim();
      if (hostName) {
        usePairedHostsStore.getState().upsertHost({
          url: origin,
          name: hostName,
          touchLastConnected: true,
        });
      }
    })
    .catch(() => undefined);
}
