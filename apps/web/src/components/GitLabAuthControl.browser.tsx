// FILE: GitLabAuthControl.browser.tsx
// Purpose: Browser E2E test for remote-host GitLab ephemeral auth: login device flow,
//          authenticated state, expiry transition, seamless re-login, and logout.

import type { GitLabAuthStatus, NativeApi } from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

vi.mock("~/hosts/hostApi", () => ({
  apiFor: vi.fn(),
}));

import { apiFor } from "~/hosts/hostApi";
import { GitLabAuthControl } from "./GitLabAuthControl";

const REMOTE_HOST_ID = sshHostId("a1b2c3d4");

afterEach(() => {
  document.body.innerHTML = "";
  vi.clearAllMocks();
});

it("walks through login, device-code approval, expiry, seamless re-login, and logout", async () => {
  let currentStatus: GitLabAuthStatus = {
    available: true,
    authenticated: false,
    expired: false,
    expiresAt: null,
    statusText: null,
    pendingFlow: null,
    lastError: null,
  };

  const mockApi = {
    git: {
      gitLabAuth: {
        status: vi.fn(async () => currentStatus),
        startLogin: vi.fn(async (input?: { gitlabUrl?: string | null }) => {
          currentStatus = {
            ...currentStatus,
            gitlabUrl: input?.gitlabUrl ?? "https://gitlab.devops.systematicfunctions.com",
            pendingFlow: {
              verificationUrl: `${input?.gitlabUrl ?? "https://gitlab.devops.systematicfunctions.com"}/oauth/device`,
              userCode: "ABCD-1234",
              rawOutput: "Open link and enter code: ABCD-1234",
              startedAt: new Date().toISOString(),
            },
            lastError: null,
          };
          return currentStatus;
        }),
        cancelLogin: vi.fn(async () => {
          currentStatus = { ...currentStatus, pendingFlow: null };
          return currentStatus;
        }),
        logout: vi.fn(async () => {
          currentStatus = {
            available: true,
            authenticated: false,
            expired: false,
            expiresAt: null,
            statusText: null,
            pendingFlow: null,
            lastError: null,
          };
          return currentStatus;
        }),
      },
    },
  } as unknown as NativeApi;

  vi.mocked(apiFor).mockReturnValue(mockApi);

  await render(<GitLabAuthControl hostId={REMOTE_HOST_ID} host="devbox" offline={false} />);

  // 1) Key icon appears once availability is confirmed.
  const trigger = await vi.waitFor(() => {
    const btn = document.querySelector<HTMLButtonElement>(
      'button[aria-label="Sign in to GitLab on devbox"]',
    );
    expect(btn).not.toBeNull();
    return btn!;
  });

  // 2) Open dialog, enter a self-hosted GitLab URL, and start login -> device code + link + phishing warning shown.
  trigger.click();
  const urlInput = await vi.waitFor(() => {
    const input = document.querySelector<HTMLInputElement>('input[type="url"]');
    expect(input).not.toBeNull();
    return input!;
  });
  const nativeSetter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value",
  )?.set;
  nativeSetter?.call(urlInput, "https://gitlab.selfhosted.internal");
  urlInput.dispatchEvent(new Event("input", { bubbles: true }));

  const startButton = await vi.waitFor(() => {
    const btn = [...document.querySelectorAll("button")].find((el) =>
      el.textContent?.includes("Sign in to GitLab"),
    );
    expect(btn).toBeDefined();
    return btn!;
  });
  startButton.click();

  await vi.waitFor(() => {
    expect(mockApi.git.gitLabAuth?.startLogin).toHaveBeenCalledWith({
      gitlabUrl: "https://gitlab.selfhosted.internal",
    });
    expect(document.body.textContent).toContain("ABCD-1234");
    expect(document.body.textContent).toContain("Open GitLab authorization page");
    expect(document.body.textContent).toContain(
      "Only click Authorize if the code in your browser matches the code shown above.",
    );
  });

  // 3) Simulate user approving in browser -> next poll resolves authenticated state.
  currentStatus = {
    available: true,
    authenticated: true,
    expired: false,
    expiresAt: new Date(Date.now() + 2 * 60 * 60 * 1000).toISOString(),
    gitlabUrl: "https://gitlab.selfhosted.internal",
    statusText: "gitlab.selfhosted.internal · in-memory token only",
    pendingFlow: null,
    lastError: null,
  };

  await vi.waitFor(
    () => {
      expect(document.body.textContent).toContain("Signed in to GitLab");
      expect(document.body.textContent).toContain("Sign out");
    },
    { timeout: 4000 },
  );

  // 4) Simulate expiry -> reopen refreshes to expired warning + re-login button.
  currentStatus = {
    available: true,
    authenticated: false,
    expired: true,
    expiresAt: null,
    gitlabUrl: "https://gitlab.selfhosted.internal",
    statusText: "GitLab session has expired.",
    pendingFlow: null,
    lastError: null,
  };
  trigger.click();

  const reloginButton = await vi.waitFor(() => {
    expect(document.body.textContent).toContain("GitLab session expired");
    const btn = [...document.querySelectorAll("button")].find((el) =>
      el.textContent?.includes("Sign in again"),
    );
    expect(btn).toBeDefined();
    return btn!;
  });

  // 5) Click re-login -> pending flow starts cleanly, then completes with fresh token.
  reloginButton.click();
  await vi.waitFor(() => {
    expect(document.body.textContent).toContain("ABCD-1234");
  });

  currentStatus = {
    available: true,
    authenticated: true,
    expired: false,
    expiresAt: new Date(Date.now() + 2 * 60 * 60 * 1000).toISOString(),
    gitlabUrl: "https://gitlab.selfhosted.internal",
    statusText: "gitlab.selfhosted.internal · in-memory token only",
    pendingFlow: null,
    lastError: null,
  };

  const logoutButton = await vi.waitFor(
    () => {
      const btn = [...document.querySelectorAll("button")].find((el) =>
        el.textContent?.includes("Sign out"),
      );
      expect(btn).toBeDefined();
      return btn!;
    },
    { timeout: 4000 },
  );

  // 6) Logout returns cleanly to unauthenticated state.
  logoutButton.click();
  await vi.waitFor(() => {
    expect(mockApi.git.gitLabAuth?.logout).toHaveBeenCalledTimes(1);
    expect(document.body.textContent).toContain("Sign in to GitLab");
  });
});
