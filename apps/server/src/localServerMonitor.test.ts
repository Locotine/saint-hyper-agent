// FILE: localServerMonitor.test.ts
// Purpose: Covers localhost listener parsing, dev-server filtering, and page-title enrichment.
// Layer: Server unit tests for localServerMonitor.ts.
// Depends on: Vitest and exported local server monitor helpers.

import { describe, expect, it, vi } from "vitest";

import {
  buildLocalServerProcesses,
  enrichLocalServerProcessesWithPageTitles,
  extractLocalServerPageTitle,
  isIgnoredLocalServerProcess,
  detectDevServerKindFromText,
  parseLinuxSsTcpListenOutput,
  parseProcessInfo,
  parseLsofCwdOutput,
  parseLsofTcpListenOutput,
  parseWindowsNetstatTcpListenOutput,
  parseWindowsProcessInfoJson,
  type LocalServerProcessInfo,
} from "./localServerMonitor";

type FetchInput = Parameters<typeof globalThis.fetch>[0];
type FetchInit = Parameters<typeof globalThis.fetch>[1];

async function withMockedFetch<T>(
  fetchMock: typeof globalThis.fetch,
  run: () => Promise<T>,
): Promise<T> {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = fetchMock;
  try {
    return await run();
  } finally {
    globalThis.fetch = originalFetch;
  }
}

function buildServerForCommand(commandLine: string, port: number) {
  const processInfo = new Map<number, LocalServerProcessInfo>([[123, { ppid: 1, commandLine }]]);
  return buildLocalServerProcesses(
    parseLsofTcpListenOutput(["p123", "cnode", "PTCP", `n127.0.0.1:${port}`].join("\n")),
    processInfo,
  );
}

describe("localServerMonitor", () => {
  it("parses lsof listener records into local endpoints", () => {
    const listeners = parseLsofTcpListenOutput(
      [
        "p123",
        "cnode",
        "f12",
        "PTCP",
        "n127.0.0.1:5173",
        "f13",
        "PTCP",
        "n[::1]:5173",
        "p456",
        "cPython",
        "f9",
        "PTCP",
        "n*:8000",
      ].join("\n"),
    );

    expect(listeners).toEqual([
      { pid: 123, command: "node", protocol: "tcp", host: "127.0.0.1", port: 5173, family: "tcp4" },
      { pid: 123, command: "node", protocol: "tcp", host: "::1", port: 5173, family: "tcp6" },
      { pid: 456, command: "Python", protocol: "tcp", host: "*", port: 8000, family: "tcp" },
    ]);
  });

  it("extracts a readable title from local server HTML", () => {
    expect(
      extractLocalServerPageTitle(`
        <!doctype html>
        <html>
          <head>
            <meta property="og:title" content="Customer &amp; Admin">
            <title>Fallback</title>
          </head>
        </html>
      `),
    ).toBe("Customer & Admin");

    expect(extractLocalServerPageTitle("<title>\n  Vite + React&nbsp;Dashboard\n</title>")).toBe(
      "Vite + React Dashboard",
    );
  });

  it("keeps dev servers and ignores Electron/Saint-style application listeners", () => {
    expect(
      detectDevServerKindFromText({
        command: "node",
        args: "node ./node_modules/.bin/vite --host 127.0.0.1",
        ports: [5173],
      }),
    ).toBe("Vite");
    expect(
      isIgnoredLocalServerProcess({
        command: "Electron",
        args: "/Applications/Saint.app/Contents/MacOS/Saint",
        ports: [61449],
      }),
    ).toBe(true);
    expect(
      isIgnoredLocalServerProcess({
        command: "Saint",
        args: "/Applications/Saint.app/Contents/MacOS/Saint",
        ports: [61449],
      }),
    ).toBe(true);
    expect(
      detectDevServerKindFromText({
        command: "node",
        args: "node /Users/emanueledipietro/Developer/saint/apps/web/node_modules/.bin/vite",
        ports: [5733],
      }),
    ).toBe("Vite");
    expect(
      detectDevServerKindFromText({
        command: "bun",
        args: "bun run electron:dev",
        ports: [5733],
      }),
    ).toBe("Dev Server");
  });

  it("ignores Chromium/Electron app helpers that hold a dev-range port (e.g. Discord on :6463)", () => {
    const discordRenderer = {
      command: "Discord Helper (Renderer)",
      args: "/Applications/Discord.app/Contents/Frameworks/Discord Helper (Renderer).app/Contents/MacOS/Discord Helper (Renderer) --type=renderer --enable-sandbox",
      ports: [6463],
    };
    expect(isIgnoredLocalServerProcess(discordRenderer)).toBe(true);

    // Filtered by the helper name alone, even without the full Chromium arg list.
    expect(
      isIgnoredLocalServerProcess({
        command: "Slack Helper (GPU)",
        args: "Slack Helper (GPU)",
        ports: [6463],
      }),
    ).toBe(true);

    // A real dev server on the same port range stays visible.
    expect(
      detectDevServerKindFromText({
        command: "node",
        args: "node ./node_modules/.bin/vite --port 6006",
        ports: [6006],
      }),
    ).toBe("Vite");
  });

  it("does not promote databases or port-only listeners to local dev servers", () => {
    expect(
      detectDevServerKindFromText({
        command: "mongod",
        args: "mongod --config /opt/homebrew/etc/mongod.conf",
        ports: [27017],
      }),
    ).toBe(null);
    expect(
      detectDevServerKindFromText({
        command: "go",
        args: "go run ./cmd/web",
        ports: [8080],
      }),
    ).toBe("Go");

    const processInfo = new Map<number, LocalServerProcessInfo>([
      [123, { ppid: 1, commandLine: "node server.js" }],
    ]);
    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p123", "cnode", "PTCP", "n127.0.0.1:5733"].join("\n")),
      processInfo,
    );

    expect(servers).toHaveLength(0);
  });

  it("treats custom electron dev scripts as dev context without showing Electron helpers", () => {
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [
        123,
        {
          ppid: 1,
          commandLine: "bun run electron:dev",
        },
      ],
      [
        456,
        {
          ppid: 123,
          commandLine: "Electron Helper (Renderer) --type=renderer",
        },
      ],
    ]);
    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(
        [
          "p123",
          "cbun",
          "PTCP",
          "n127.0.0.1:5733",
          "p456",
          "cElectron Helper (Renderer)",
          "PTCP",
          "n127.0.0.1:6463",
        ].join("\n"),
      ),
      processInfo,
    );

    expect(servers).toHaveLength(1);
    expect(servers[0]).toMatchObject({
      displayName: "Dev Server",
      ports: [5733],
    });
  });

  it("uses parent command lines when a dev-tool child owns the listening port", () => {
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [
        12095,
        {
          ppid: 12094,
          commandLine: "next-server (v16.2.3)",
        },
      ],
      [
        12094,
        {
          ppid: 12064,
          commandLine:
            "node /Users/emanueledipietro/Developer/saint-website/node_modules/.bin/next dev",
        },
      ],
      [
        12064,
        {
          ppid: 10212,
          commandLine: "npm run dev",
        },
      ],
    ]);

    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p12095", "cnode", "PTCP", "n*:3000"].join("\n")),
      processInfo,
    );

    expect(servers).toHaveLength(1);
    expect(servers[0]).toMatchObject({
      pid: 12095,
      ppid: 12094,
      displayName: "Next.js",
      args: "next-server (v16.2.3)",
      ports: [3000],
    });
  });

  it("groups one process with multiple listener addresses into one row", () => {
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [123, { ppid: 1, commandLine: "node ./node_modules/.bin/vite" }],
    ]);

    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(
        ["p123", "cnode", "PTCP", "n127.0.0.1:5173", "PTCP", "n*:5173"].join("\n"),
      ),
      processInfo,
    );

    expect(servers).toHaveLength(1);
    expect(servers[0]?.displayName).toBe("Vite");
    expect(servers[0]?.ports).toEqual([5173]);
    expect(servers[0]?.addresses.map((address) => address.url)).toEqual([
      "http://localhost:5173",
      "http://127.0.0.1:5173",
    ]);
  });

  it.each([
    ["Expo CLI", "node ./node_modules/@expo/cli/build/bin/cli start", "Expo"],
    ["standalone Metro", "node ./node_modules/metro/src/index.js", "Metro"],
    ["React Native CLI", "react-native start", "Metro"],
  ])("keeps %s visible without probing it", async (_case, commandLine, displayName) => {
    const servers = buildServerForCommand(commandLine, 8081);
    const fetchTitle = vi.fn(async () => "Unexpected browser title");

    const enriched = await enrichLocalServerProcessesWithPageTitles(servers, fetchTitle);

    expect(enriched[0]).toMatchObject({
      displayName,
      ports: [8081],
    });
    expect(fetchTitle).not.toHaveBeenCalled();
  });

  it("allows page-title probing when Expo is explicitly started for web", async () => {
    const servers = buildServerForCommand(
      "node ./node_modules/@expo/cli/build/bin/cli start --web",
      8081,
    );
    const fetchTitle = vi.fn(async () => "Expo Web");

    const enriched = await enrichLocalServerProcessesWithPageTitles(servers, fetchTitle);

    expect(enriched[0]).toMatchObject({
      displayName: "Expo",
      pageTitle: "Expo Web",
    });
    expect(fetchTitle).toHaveBeenCalledOnce();
  });

  it("uses parent process arguments to recognize Expo web mode", async () => {
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [123, { ppid: 456, commandLine: "node generic-listener.js" }],
      [456, { ppid: 1, commandLine: "bunx expo start --web" }],
    ]);
    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p123", "cnode", "PTCP", "n127.0.0.1:8081"].join("\n")),
      processInfo,
    );
    const fetchTitle = vi.fn(async () => "Expo Web");

    const enriched = await enrichLocalServerProcessesWithPageTitles(servers, fetchTitle);

    expect(enriched[0]).toMatchObject({ displayName: "Expo", pageTitle: "Expo Web" });
    expect(fetchTitle).toHaveBeenCalledOnce();
  });

  it("classifies from raw lineage context while returning only redacted arguments", () => {
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [123, { ppid: 456, commandLine: "node generic-listener.js" }],
      [
        456,
        {
          ppid: 1,
          commandLine: "sh -c APP_PASSWORD=[redacted]",
          rawCommandLine: "sh -c APP_PASSWORD=secret npm run dev",
        },
      ],
    ]);

    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p123", "cnode", "PTCP", "n127.0.0.1:5173"].join("\n")),
      processInfo,
    );

    expect(servers).toHaveLength(1);
    expect(servers[0]?.args).toBe("node generic-listener.js");
    expect(JSON.stringify(servers[0])).not.toContain("secret");
  });

  it("keeps full raw lineage context beyond the bounded display arguments", () => {
    const secret = "s".repeat(1_100);
    const processInfo = parseProcessInfo(
      ["123 456 node generic-listener.js", `456 1 sh -c AUTH_TOKEN=${secret} npm run dev`].join(
        "\n",
      ),
    );

    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p123", "cnode", "PTCP", "n127.0.0.1:5173"].join("\n")),
      processInfo,
    );

    expect(servers).toHaveLength(1);
    expect(JSON.stringify(servers[0])).not.toContain(secret);
  });

  it("does not classify browser servers from project directory names", async () => {
    const servers = buildServerForCommand(
      "node /projects/expo-app/node_modules/vite/bin/vite.js",
      5173,
    );
    const fetchTitle = vi.fn(async () => "Vite App");

    const enriched = await enrichLocalServerProcessesWithPageTitles(servers, fetchTitle);

    expect(enriched[0]).toMatchObject({ displayName: "Vite", pageTitle: "Vite App" });
    expect(fetchTitle).toHaveBeenCalledOnce();
  });

  it("keeps page-title redirects on local/private hosts", async () => {
    const port = 59173;
    const startUrl = `http://127.0.0.1:${port}`;
    const redirectedUrl = `http://127.0.0.1:${port}/app`;
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [123, { ppid: 1, commandLine: "node ./node_modules/.bin/vite" }],
    ]);
    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p123", "cnode", "PTCP", `n127.0.0.1:${port}`].join("\n")),
      processInfo,
    );
    const fetchedUrls: string[] = [];
    const fetchMock = vi.fn(async (input: FetchInput) => {
      const url = input.toString();
      fetchedUrls.push(url);
      if (url === startUrl) {
        return new Response(null, { status: 302, headers: { location: "/app" } });
      }
      return new Response("<title>Local Redirect</title>", {
        headers: { "content-type": "text/html" },
      });
    }) as unknown as typeof globalThis.fetch;

    const enriched = await withMockedFetch(fetchMock, () =>
      enrichLocalServerProcessesWithPageTitles(servers),
    );

    expect(fetchedUrls).toEqual([startUrl, redirectedUrl]);
    expect(enriched[0]?.pageTitle).toBe("Local Redirect");
  });

  it("does not follow page-title redirects to external hosts", async () => {
    const port = 59174;
    const startUrl = `http://127.0.0.1:${port}`;
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [123, { ppid: 1, commandLine: "node ./node_modules/.bin/vite" }],
    ]);
    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p123", "cnode", "PTCP", `n127.0.0.1:${port}`].join("\n")),
      processInfo,
    );
    const fetchedUrls: string[] = [];
    const fetchMock = vi.fn(async (input: FetchInput, init?: FetchInit) => {
      const url = input.toString();
      fetchedUrls.push(url);
      if (url === startUrl) {
        if (init?.redirect === "follow") {
          fetchedUrls.push("https://example.com/");
          return new Response("<title>External Redirect</title>", {
            headers: { "content-type": "text/html" },
          });
        }
        return new Response(null, {
          status: 302,
          headers: { location: "https://example.com/" },
        });
      }
      return new Response("<title>External Redirect</title>", {
        headers: { "content-type": "text/html" },
      });
    }) as unknown as typeof globalThis.fetch;

    const enriched = await withMockedFetch(fetchMock, () =>
      enrichLocalServerProcessesWithPageTitles(servers),
    );

    expect(fetchedUrls).toEqual([startUrl]);
    expect(enriched[0]?.pageTitle).toBeUndefined();
  });

  it("keeps the first cwd line and ignores malformed records", () => {
    const cwdByPid = parseLsofCwdOutput(
      ["px", "n/ignored", "p789", "n/Users/dev/web", "n/Users/dev/other"].join("\n"),
    );

    expect(cwdByPid.get(789)).toBe("/Users/dev/web");
    expect(cwdByPid.size).toBe(1);
  });

  it("attaches a resolved cwd to the built server row", () => {
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [123, { ppid: 1, commandLine: "vite" }],
    ]);
    const cwdByPid = new Map<number, string>([[123, "/Users/dev/app"]]);
    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p123", "cnode", "PTCP", "n127.0.0.1:5173"].join("\n")),
      processInfo,
      cwdByPid,
    );

    expect(servers).toHaveLength(1);
    expect(servers[0]?.cwd).toBe("/Users/dev/app");
  });

  it("falls back to an ancestor cwd when the listening child has none", () => {
    const processInfo = new Map<number, LocalServerProcessInfo>([
      [456, { ppid: 123, commandLine: "node child" }],
      [123, { ppid: 1, commandLine: "bun run dev" }],
    ]);
    const cwdByPid = new Map<number, string>([[123, "/Users/dev/monorepo"]]);
    const servers = buildLocalServerProcesses(
      parseLsofTcpListenOutput(["p456", "cnode", "PTCP", "n127.0.0.1:5173"].join("\n")),
      processInfo,
      cwdByPid,
    );

    expect(servers).toHaveLength(1);
    expect(servers[0]?.cwd).toBe("/Users/dev/monorepo");
  });

  it("parses Linux `ss -H -l -t -n -p` listeners across IPv4, IPv6, wildcards, and scoped addresses", () => {
    const output = [
      'LISTEN 0 511 127.0.0.1:5173 0.0.0.0:* users:(("node",pid=101,fd=21))',
      'LISTEN 0 511 [::1]:3000 [::]:* users:(("bun",pid=202,fd=18),("bun",pid=203,fd=19))',
      'LISTEN 0 128 *:8080 *:* users:(("python3",pid=303,fd=4))',
      'LISTEN 0 511 127.0.0.53%lo:53 0.0.0.0:* users:(("systemd-resolve",pid=404,fd=13))',
      'ESTAB 0 0 127.0.0.1:5173 127.0.0.1:54321 users:(("node",pid=101,fd=22))',
    ].join("\n");

    expect(parseLinuxSsTcpListenOutput(output)).toEqual([
      { pid: 101, command: "node", protocol: "tcp", host: "127.0.0.1", port: 5173, family: "tcp4" },
      { pid: 202, command: "bun", protocol: "tcp", host: "::1", port: 3000, family: "tcp6" },
      { pid: 203, command: "bun", protocol: "tcp", host: "::1", port: 3000, family: "tcp6" },
      { pid: 303, command: "python3", protocol: "tcp", host: "*", port: 8080, family: "tcp" },
      {
        pid: 404,
        command: "systemd-resolve",
        protocol: "tcp",
        host: "127.0.0.53",
        port: 53,
        family: "tcp4",
      },
    ]);
  });

  it("parses Windows netstat listeners and Win32_Process JSON into dev server rows", () => {
    const netstatOutput = [
      "Active Connections",
      "  Proto  Local Address          Foreign Address        State           PID",
      "  TCP    127.0.0.1:5173         0.0.0.0:0              LISTENING       4100",
      "  TCP    [::1]:3000             [::]:0                 LISTENING       4200",
      "  TCP    127.0.0.1:5173         127.0.0.1:55555        ESTABLISHED     4100",
    ].join("\r\n");

    const listeners = parseWindowsNetstatTcpListenOutput(netstatOutput);
    expect(listeners).toEqual([
      { pid: 4100, command: "", protocol: "tcp", host: "127.0.0.1", port: 5173, family: "tcp4" },
      { pid: 4200, command: "", protocol: "tcp", host: "::1", port: 3000, family: "tcp6" },
    ]);

    const processInfo = parseWindowsProcessInfoJson(
      JSON.stringify([
        {
          ProcessId: 4100,
          ParentProcessId: 1000,
          Name: "node.exe",
          CommandLine: "node.exe ./node_modules/vite/bin/vite.js --port 5173",
        },
        {
          ProcessId: 4200,
          ParentProcessId: 1000,
          Name: "bun.exe",
          CommandLine: "bun.exe run dev --port 3000",
        },
      ]),
    );
    const servers = buildLocalServerProcesses(listeners, processInfo);
    expect(servers).toHaveLength(2);
    expect(servers[0]).toMatchObject({ pid: 4200, command: "bun.exe", ports: [3000] });
    expect(servers[1]).toMatchObject({ pid: 4100, command: "node.exe", ports: [5173] });
  });
});
