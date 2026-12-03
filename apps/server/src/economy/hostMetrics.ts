// FILE: hostMetrics.ts
// Purpose: Reads host memory, memory pressure and the RSS/CPU of every process under the Saint
//          server, plus the pure rules built on them: pressure level, idle threshold, admission,
//          the sample ring and MCP Hub grouping.
// Layer: Server economy

import { readFile, readdir } from "node:fs/promises";
import os from "node:os";

import type {
  EconomyLevel,
  EconomyProcess,
  EconomySample,
  EconomySettings,
  McpHubServer,
} from "@saint/contracts";

import { hubServerName } from "./mcpHub.ts";
import { powershellExecutablePath } from "../platform/windowsProcessSnapshot.ts";
import { runProcess } from "../processRunner.ts";

const MB = 1024 * 1024;
/** One sample a minute for eight hours. */
export const SAMPLE_RING_SIZE = 8 * 60;
/** PSI `some avg10` at which memory stalls start to hurt, and at which they are severe. */
const STALL_WARN_PCT = 10;
const STALL_CRITICAL_PCT = 40;
const LINUX_CLOCK_TICKS = 100;
const LABEL_CHARS = 160;
export const LINUX_PROC_READ_CONCURRENCY = 32;

export const DEFAULT_ECONOMY_SETTINGS: EconomySettings = {
  idleMinutes: 10,
  warnUsedPct: 85,
  criticalUsedPct: 95,
  seatCap: null,
  hubShared: [],
};

export interface RawProcess {
  readonly pid: number;
  readonly ppid: number;
  readonly rssKb: number;
  /** Cumulative CPU ticks (Linux) or an instant percentage (ps). */
  readonly cpu: number;
  readonly label: string;
}

/** `some avg10=1.23 …` from /proc/pressure/memory. */
export function parsePsi(text: string): number | null {
  const match = /^some\s+avg10=([\d.]+)/m.exec(text);
  return match ? Number(match[1]) : null;
}

/** `System-wide memory free percentage: 63%` from macOS `memory_pressure`. */
export function parseMacFreePct(text: string): number | null {
  const match = /free percentage:\s*(\d+)%/i.exec(text);
  return match ? Number(match[1]) : null;
}

/** One /proc/<pid>/stat line; the command name may hold spaces and parentheses. */
export function parseProcStat(text: string): Omit<RawProcess, "label"> | null {
  const close = text.lastIndexOf(")");
  if (close < 0) return null;
  const pid = Number.parseInt(text, 10);
  // Fields after the name start at field 3 (state); ppid is 4, utime 14, stime 15, rss 24.
  const rest = text
    .slice(close + 2)
    .trim()
    .split(/\s+/);
  const field = (n: number) => Number(rest[n - 3]);
  if (!Number.isFinite(pid) || rest.length < 22) return null;
  return {
    pid,
    ppid: field(4),
    rssKb: field(24) * 4,
    cpu: field(14) + field(15),
  };
}

/** `ps -axo pid=,ppid=,rss=,pcpu=,command=` rows. */
export function parsePs(text: string): RawProcess[] {
  return text.split("\n").flatMap((line) => {
    const match = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+([\d.]+)\s+(.*)$/.exec(line);
    return match
      ? [
          {
            pid: Number(match[1]),
            ppid: Number(match[2]),
            rssKb: Number(match[3]),
            cpu: Number(match[4]),
            label: match[5]!.slice(0, LABEL_CHARS),
          },
        ]
      : [];
  });
}

// One row per process; the command line is base64 so tabs in it cannot split the row.
const WINDOWS_PROCESS_SCRIPT = `
$ErrorActionPreference = 'Stop'
Get-CimInstance Win32_Process | ForEach-Object {
  $command = if ($_.CommandLine) { [string]$_.CommandLine } else { [string]$_.Name }
  $encoded = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($command))
  [Console]::Out.WriteLine(("{0}\t{1}\t{2}\t{3}\t{4}" -f $_.ProcessId, $_.ParentProcessId, $_.WorkingSetSize, ($_.KernelModeTime + $_.UserModeTime), $encoded))
}
`.trim();

/** Win32_Process rows: pid, ppid, working set bytes, CPU time in 100 ns units, base64 command. */
export function parseWindowsProcesses(text: string): RawProcess[] {
  return text.split(/\r?\n/).flatMap((line) => {
    const [pid, ppid, workingSet, cpu100ns, encoded] = line.split("\t");
    if (encoded === undefined || !/^\d+$/.test(pid ?? "")) return [];
    return [
      {
        pid: Number(pid),
        ppid: Number(ppid),
        rssKb: Math.round(Number(workingSet) / 1024),
        // As Linux clock ticks (1/100 s), so cpuPercents treats both alike.
        cpu: Math.round(Number(cpu100ns) / 100_000),
        label: Buffer.from(encoded, "base64").toString("utf8").trim().slice(0, LABEL_CHARS),
      },
    ];
  });
}

/** Every process below `root`, the root excluded. */
export function descendants<T extends { readonly pid: number; readonly ppid: number }>(
  rows: ReadonlyArray<T>,
  root: number,
): T[] {
  const children = new Map<number, T[]>();
  for (const row of rows) {
    const list = children.get(row.ppid);
    if (list) list.push(row);
    else children.set(row.ppid, [row]);
  }
  const out: T[] = [];
  const queue = [...(children.get(root) ?? [])];
  for (let head = 0; head < queue.length; head += 1) {
    const next = queue[head]!;
    out.push(next);
    const nextChildren = children.get(next.pid);
    if (nextChildren) {
      for (const child of nextChildren) queue.push(child);
    }
  }
  return out;
}

export async function mapWithConcurrency<T, R>(
  items: ReadonlyArray<T>,
  concurrency: number,
  worker: (item: T) => Promise<R>,
): Promise<R[]> {
  if (items.length === 0) return [];
  const results = new Array<R>(items.length);
  let nextIndex = 0;
  const workerCount = Math.max(1, Math.min(concurrency, items.length));
  await Promise.all(
    Array.from({ length: workerCount }, async () => {
      while (nextIndex < items.length) {
        const index = nextIndex;
        nextIndex += 1;
        results[index] = await worker(items[index]!);
      }
    }),
  );
  return results;
}

async function readLinuxDescendantProcesses(rootPid: number): Promise<RawProcess[]> {
  let entries: string[];
  try {
    entries = await readdir("/proc");
  } catch {
    return [];
  }
  const pids = entries.filter((entry) => /^\d+$/.test(entry));
  const stats = await mapWithConcurrency(
    pids,
    LINUX_PROC_READ_CONCURRENCY,
    async (entry): Promise<Omit<RawProcess, "label"> | null> => {
      try {
        const statRaw = await readFile(`/proc/${entry}/stat`, "utf8");
        return parseProcStat(statRaw);
      } catch {
        return null; // The process exited between listing and reading.
      }
    },
  );
  const descendantStats = descendants(
    stats.filter((row): row is Omit<RawProcess, "label"> => row !== null),
    rootPid,
  );
  const results = await mapWithConcurrency(
    descendantStats,
    LINUX_PROC_READ_CONCURRENCY,
    async (stat): Promise<RawProcess | null> => {
      try {
        const cmdlineRaw = await readFile(`/proc/${stat.pid}/cmdline`, "utf8");
        const label = cmdlineRaw.replaceAll("\0", " ").trim().slice(0, LABEL_CHARS);
        return { ...stat, label };
      } catch {
        return null; // The process exited before cmdline could be read.
      }
    },
  );
  return results.filter((row): row is RawProcess => row !== null);
}

export interface HostReading {
  readonly totalMb: number;
  readonly usedMb: number;
  readonly stallPct: number | null;
  readonly processes: ReadonlyArray<RawProcess>;
}

/** Reads the host now. Processes are the descendants of this server. */
export async function readHost(): Promise<HostReading> {
  const totalMb = Math.round(os.totalmem() / MB);
  let usedMb = Math.round((os.totalmem() - os.freemem()) / MB);
  let stallPct: number | null = null;
  let all: RawProcess[] = [];
  if (process.platform === "linux") {
    const [psiRaw, linuxProcesses] = await Promise.all([
      readFile("/proc/pressure/memory", "utf8").catch(() => null),
      readLinuxDescendantProcesses(process.pid),
    ]);
    stallPct = psiRaw !== null ? parsePsi(psiRaw) : null;
    return { totalMb, usedMb, stallPct, processes: linuxProcesses };
  } else if (process.platform === "darwin") {
    // os.freemem() leaves out reclaimable memory on macOS; memory_pressure counts it.
    const pressure = await runProcess("memory_pressure", ["-Q"], {
      timeoutMs: 5_000,
      allowNonZeroExit: true,
    }).catch(() => null);
    const freePct = pressure ? parseMacFreePct(pressure.stdout) : null;
    if (freePct !== null) usedMb = Math.round((totalMb * (100 - freePct)) / 100);
    const ps = await runProcess("ps", ["-axo", "pid=,ppid=,rss=,pcpu=,command="], {
      timeoutMs: 5_000,
      allowNonZeroExit: true,
      maxBufferBytes: 8 * MB,
      outputMode: "truncate",
    }).catch(() => null);
    all = ps ? parsePs(ps.stdout) : [];
  } else if (process.platform === "win32") {
    const cim = await runProcess(
      powershellExecutablePath(),
      [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-EncodedCommand",
        Buffer.from(WINDOWS_PROCESS_SCRIPT, "utf16le").toString("base64"),
      ],
      { timeoutMs: 10_000, allowNonZeroExit: true, maxBufferBytes: 8 * MB, outputMode: "truncate" },
    ).catch(() => null);
    all = cim ? parseWindowsProcesses(cim.stdout) : [];
  }
  return { totalMb, usedMb, stallPct, processes: descendants(all, process.pid) };
}

/** The owning thread of each process: its own, or that of its nearest owned ancestor. */
export function attributeOwners(
  rows: ReadonlyArray<RawProcess>,
  owners: ReadonlyMap<number, string>,
): Map<number, string> {
  const parent = new Map(rows.map((row) => [row.pid, row.ppid]));
  const out = new Map<number, string>();
  for (const row of rows) {
    const seen = new Set<number>();
    for (let pid: number | undefined = row.pid; pid !== undefined && !seen.has(pid); ) {
      seen.add(pid);
      const owner = owners.get(pid);
      if (owner) {
        out.set(row.pid, owner);
        break;
      }
      pid = parent.get(pid);
    }
  }
  return out;
}

/** CPU percent per pid: Linux and Windows times are cumulative, so compare with the previous reading. */
export function cpuPercents(
  current: ReadonlyArray<RawProcess>,
  previous: ReadonlyMap<number, number>,
  elapsedMs: number,
): Map<number, number> {
  const out = new Map<number, number>();
  for (const row of current) {
    // ps reports an instant percentage; Linux and Windows report cumulative time.
    if (process.platform === "darwin") {
      out.set(row.pid, row.cpu);
      continue;
    }
    const before = previous.get(row.pid);
    const seconds = elapsedMs / 1000;
    out.set(
      row.pid,
      before === undefined || seconds <= 0
        ? 0
        : Math.round(((row.cpu - before) / LINUX_CLOCK_TICKS / seconds) * 1000) / 10,
    );
  }
  return out;
}

export function economyLevel(
  usedPct: number,
  stallPct: number | null,
  settings: EconomySettings,
): EconomyLevel {
  const stall = stallPct ?? 0;
  if (usedPct >= settings.criticalUsedPct || stall >= STALL_CRITICAL_PCT) return "critical";
  if (usedPct >= settings.warnUsedPct || stall >= STALL_WARN_PCT) return "warn";
  return "ok";
}

/** Idle time before an agent is hibernated; shorter as pressure rises. */
export function idleThresholdMs(settings: EconomySettings, level: EconomyLevel): number {
  const base = settings.idleMinutes * 60_000;
  if (level === "critical") return Math.min(base, 60_000);
  if (level === "warn") return base / 2;
  return base;
}

/** Why a new flow step must wait, or null to start it now. */
export function admissionReason(
  level: EconomyLevel,
  seatsUsed: number,
  seatCap: number | null,
): string | null {
  if (level === "critical") {
    return "Host memory is critical; new flow steps are refused until it recovers.";
  }
  if (seatCap !== null && seatsUsed >= seatCap) {
    return `All ${seatCap} agent seats are in use; this step starts when one frees up.`;
  }
  if (level === "warn") return "Host memory is under pressure; this step is queued.";
  return null;
}

/** Critical memory and a full seat cap refuse; pressure alone only queues. */
export function admissionRefuses(
  level: EconomyLevel,
  seatsUsed: number,
  seatCap: number | null,
): boolean {
  return level === "critical" || (seatCap !== null && seatsUsed >= seatCap);
}

export function pushSample(ring: EconomySample[], sample: EconomySample): void {
  ring.push(sample);
  if (ring.length > SAMPLE_RING_SIZE) ring.splice(0, ring.length - SAMPLE_RING_SIZE);
}

/** MCP server processes under agents, one row per command line. */
export function hubServers(
  processes: ReadonlyArray<EconomyProcess>,
  shared: ReadonlyArray<string>,
  sessionsOf: (command: string) => number = () => 0,
): McpHubServer[] {
  const byCommand = new Map<string, { instances: number; rssMb: number }>();
  for (const row of processes) {
    if (!/\bmcp\b|mcp-server|server-[\w-]+mcp|-mcp\b/i.test(row.label)) continue;
    const entry = byCommand.get(row.label) ?? { instances: 0, rssMb: 0 };
    byCommand.set(row.label, { instances: entry.instances + 1, rssMb: entry.rssMb + row.rssMb });
  }
  // Shared servers are listed before their first use too.
  for (const command of shared) {
    if (!byCommand.has(command)) byCommand.set(command, { instances: 0, rssMb: 0 });
  }
  return [...byCommand]
    .map(([command, entry]) => ({
      command,
      name: hubServerName(command),
      ...entry,
      shared: shared.includes(command),
      sessions: sessionsOf(command),
    }))
    .toSorted((a, b) => b.rssMb - a.rssMb);
}
