// FILE: runningChatsQuitConfirmation.ts
// Purpose: Lists in-progress chats and builds the desktop quit confirmation copy.
// Layer: UI logic helper
// Depends on: Sidebar-equivalent "working" signals (running/connecting/live tail).

export interface RunningChatQuitCandidate {
  readonly id: string;
  readonly title: string;
  readonly parentThreadId?: string | null | undefined;
  readonly hasLiveTailWork?: boolean | undefined;
  readonly session?: { readonly status?: string | null } | null | undefined;
}

export interface RunningChatQuitSummary {
  readonly id: string;
  readonly title: string;
  /** The remote host the chat runs on (multi-host); absent for this computer's chats. */
  readonly host?: string;
}

export interface RunningChatsQuitCopy {
  readonly title: string;
  readonly description: string;
  readonly resumeLabel: string;
  readonly stayLabel: string;
  readonly quitLabel: string;
}

/** Bounded wait for the server to record the resume intent; quit must stay snappy. */
export const QUIT_RESUME_PREPARE_TIMEOUT_MS = 1500;

export interface RunningChatsQuitStoreSlice {
  readonly sidebarThreadSummaryById: Readonly<Record<string, RunningChatQuitCandidate>>;
  readonly threadSessionById?: Readonly<
    Record<string, { readonly status?: string | null } | null | undefined>
  >;
  readonly threadShellById?: Readonly<
    Record<
      string,
      { readonly title?: string; readonly parentThreadId?: string | null | undefined } | undefined
    >
  >;
}

const UNTITLED_CHAT_TITLE = "Untitled thread";

function runningChatDisplayTitle(title: string | null | undefined): string {
  const trimmed = title?.trim();
  return trimmed && trimmed.length > 0 ? trimmed : UNTITLED_CHAT_TITLE;
}

export function isRunningChatForQuit(thread: {
  readonly hasLiveTailWork?: boolean | undefined;
  readonly session?: { readonly status?: string | null } | null | undefined;
}): boolean {
  if (thread.hasLiveTailWork === true) {
    return true;
  }
  const status = thread.session?.status;
  return status === "running" || status === "connecting";
}

export function listRunningChatsForQuit(
  threads: ReadonlyArray<RunningChatQuitCandidate>,
): ReadonlyArray<RunningChatQuitSummary> {
  const threadById = new Map(threads.map((thread) => [thread.id, thread] as const));
  const seen = new Set<string>();
  const chats: RunningChatQuitSummary[] = [];
  for (const thread of threads) {
    if (!isRunningChatForQuit(thread)) {
      continue;
    }
    // A subagent is work of the chat that launched it, and only that chat can resume.
    const chat = (thread.parentThreadId && threadById.get(thread.parentThreadId)) || thread;
    if (seen.has(chat.id)) {
      continue;
    }
    seen.add(chat.id);
    chats.push({ id: chat.id, title: runningChatDisplayTitle(chat.title) });
  }
  return chats.sort(compareRunningChatSummaries);
}

export function listRunningChatsFromDesktopStore(
  state: RunningChatsQuitStoreSlice,
): ReadonlyArray<RunningChatQuitSummary> {
  const candidates: RunningChatQuitCandidate[] = Object.values(state.sidebarThreadSummaryById);
  const listedIds = new Set(candidates.map((thread) => thread.id));

  for (const [id, session] of Object.entries(state.threadSessionById ?? {})) {
    if (listedIds.has(id)) {
      continue;
    }
    candidates.push({
      id,
      title: state.threadShellById?.[id]?.title ?? "",
      parentThreadId: state.threadShellById?.[id]?.parentThreadId,
      session,
    });
  }

  return listRunningChatsForQuit(candidates);
}

/** Only this computer's chats stop on quit: a remote host's server keeps its chats running. */
export function localRunningChats(
  chats: ReadonlyArray<RunningChatQuitSummary>,
): ReadonlyArray<RunningChatQuitSummary> {
  return chats.filter((chat) => chat.host === undefined);
}

const REMOTE_KEEP_RUNNING = "Chats on remote hosts keep running there.";

export function runningChatsQuitCopy(
  chats: ReadonlyArray<RunningChatQuitSummary>,
  appName = "Saint",
): RunningChatsQuitCopy {
  const local = localRunningChats(chats);
  const remoteCount = chats.length - local.length;
  if (remoteCount > 0) {
    return {
      title: chats.length === 1 ? "A chat is still running" : "Chats are still running",
      description:
        local.length === 0
          ? `${REMOTE_KEEP_RUNNING} Closing ${appName} does not stop them.`
          : `Work in progress on this computer will stop when ${appName} is closed. ${REMOTE_KEEP_RUNNING}`,
      resumeLabel: local.length === 1 ? "Resume chat automatically" : "Resume chats automatically",
      stayLabel: "Cancel",
      quitLabel: "Quit",
    };
  }
  return {
    title:
      chats.length === 0
        ? `Quit ${appName}?`
        : chats.length === 1
          ? "A chat is still running"
          : "Chats are still running",
    description:
      chats.length === 0
        ? "Are you sure you want to quit?"
        : `Work in progress will stop when ${appName} is closed.`,
    resumeLabel: chats.length === 1 ? "Resume chat automatically" : "Resume chats automatically",
    stayLabel: "Cancel",
    quitLabel: "Quit",
  };
}

/** The ordinary user turn dispatched on each remembered chat at the next launch. */
export function quitResumeContinuationPrompt(appName = "Saint"): string {
  return `${appName} was closed while this chat was still running. Continue where you left off.`;
}

export interface StopRunningChatsForQuitInput {
  readonly chats: ReadonlyArray<Pick<RunningChatQuitSummary, "id">>;
  readonly dispatchInterrupt: (threadId: string) => Promise<unknown> | unknown;
  /**
   * When set, ask the server to durably record the chats for resume (it also
   * interrupts them) and wait — bounded — for that ack. On failure or timeout
   * fall back to plain interrupts so quit never hangs and never double-resumes.
   */
  readonly resume?: {
    readonly prepare: (threadIds: ReadonlyArray<string>) => Promise<unknown>;
    readonly timeoutMs?: number;
  };
}

export interface StopRunningChatsForQuitResult {
  /** True when the server acknowledged the resume record (and owns the interrupts). */
  readonly resumeRecorded: boolean;
}

export async function stopRunningChatsForQuit(
  input: StopRunningChatsForQuitInput,
): Promise<StopRunningChatsForQuitResult> {
  if (input.chats.length === 0) {
    return { resumeRecorded: false };
  }
  const threadIds = input.chats.map((chat) => chat.id);

  if (input.resume) {
    const recorded = await withBoundedWait(
      () => input.resume!.prepare(threadIds),
      input.resume.timeoutMs ?? QUIT_RESUME_PREPARE_TIMEOUT_MS,
    );
    if (recorded) {
      return { resumeRecorded: true };
    }
  }

  // Fire-and-forget: the window must close as soon as the outcome is known, and an
  // interrupt RPC against an unresponsive server could otherwise hold quit for its
  // full transport timeout.
  for (const threadId of threadIds) {
    void new Promise((resolve) => resolve(input.dispatchInterrupt(threadId))).catch(() => {});
  }
  return { resumeRecorded: false };
}

/** Resolves true only when `run` settles successfully within `timeoutMs`. */
async function withBoundedWait(run: () => Promise<unknown>, timeoutMs: number): Promise<boolean> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<false>((resolve) => {
    timer = setTimeout(() => resolve(false), timeoutMs);
  });
  try {
    return await Promise.race([
      Promise.resolve()
        .then(run)
        .then(
          () => true,
          () => false,
        ),
      timeout,
    ]);
  } finally {
    clearTimeout(timer);
  }
}

function compareRunningChatSummaries(
  left: RunningChatQuitSummary,
  right: RunningChatQuitSummary,
): number {
  const byTitle = left.title.localeCompare(right.title);
  if (byTitle !== 0) {
    return byTitle;
  }
  return left.id.localeCompare(right.id);
}
