// Stands in for the desktop app's Computer host, so observation replies can be checked without a
// desktop session. It only answers with fixed data; nothing here sees or touches the real screen.
import crypto from "node:crypto";
import net from "node:net";
import path from "node:path";

const PIXEL =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const WINDOW = { pid: 4242, window_id: 7 };
/** How the server names the only window the host reports. */
export const FAKE_WINDOW_ID = `cua:${WINDOW.pid}:${WINDOW.window_id}`;

const ANSWERS: Record<string, unknown> = {
  check_permissions: {
    structuredContent: { accessibility: true, atspi: true, screen_recording: true },
  },
  get_screen_size: { structuredContent: { width: 1280, height: 720, scale_factor: 1 } },
  list_windows: {
    structuredContent: {
      windows: [
        {
          ...WINDOW,
          title: "Conformance window",
          app_name: "Fixture",
          bounds: { x: 0, y: 0, width: 640, height: 480 },
          z_index: 1,
          is_on_screen: true,
          on_current_space: true,
        },
      ],
    },
  },
  get_window_state: {
    content: [{ type: "image", data: PIXEL }],
    structuredContent: {
      ...WINDOW,
      elements_complete: true,
      elements: [{ role: "Button", label: "Save", frame: { x: 1, y: 2, width: 30, height: 10 } }],
    },
  },
  get_desktop_state: { content: [{ type: "image", data: PIXEL }] },
};

/** Listens where the server expects the desktop app, and returns the environment that says so. */
export async function startFakeDesktopHost(root: string) {
  const capability = crypto.randomBytes(24).toString("hex");
  const socketPath =
    process.platform === "win32"
      ? `\\\\.\\pipe\\saint-cua-host-${crypto.randomUUID()}`
      : path.join(root, "cua.sock");
  const server = net.createServer((socket) => {
    let received = "";
    socket.on("error", () => socket.destroy());
    socket.on("data", (chunk) => {
      received += String(chunk);
      const end = received.indexOf("\n");
      if (end < 0) return;
      const request = JSON.parse(received.slice(0, end)) as Record<string, unknown>;
      const answer =
        request.capability === capability && request.method === "call"
          ? ANSWERS[String(request.name)]
          : undefined;
      socket.end(`${JSON.stringify(answer ? { ok: true, result: answer } : { ok: false })}\n`);
    });
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(socketPath, resolve);
  });
  return {
    env: { SAINT_CUA_HOST_SOCKET: socketPath, SAINT_BROWSER_HOST_CAPABILITY: capability },
    close: () => server.close(),
  };
}
