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
        startLogin: vi.fn(async () => {
          currentStatus = {
            ...currentStatus,
            pendingFlow: {
              verificationUrl: "https://gitlab.devops.systematicfunctions.com/oauth/device",
              userCode: "ABCD-1234",
              rawOutput: "Mở link và nhập mã: ABCD-1234",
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
      'button[aria-label="Đăng nhập GitLab trên devbox"]',
    );
    expect(btn).not.toBeNull();
    return btn!;
  });

  // 2) Open dialog and start login -> device code + link + phishing warning shown.
  trigger.click();
  const startButton = await vi.waitFor(() => {
    const btn = [...document.querySelectorAll("button")].find((el) =>
      el.textContent?.includes("Đăng nhập GitLab"),
    );
    expect(btn).toBeDefined();
    return btn!;
  });
  startButton.click();

  await vi.waitFor(() => {
    expect(document.body.textContent).toContain("ABCD-1234");
    expect(document.body.textContent).toContain("Mở trang xác thực GitLab");
    expect(document.body.textContent).toContain("Chỉ bấm Authorize khi mã trên trình duyệt khớp");
  });

  // 3) Simulate user approving in browser -> next poll resolves authenticated state.
  currentStatus = {
    available: true,
    authenticated: true,
    expired: false,
    expiresAt: new Date(Date.now() + 2 * 60 * 60 * 1000).toISOString(),
    statusText: "✓ Đã đăng nhập GitLab (Nam Bui)",
    pendingFlow: null,
    lastError: null,
  };

  await vi.waitFor(
    () => {
      expect(document.body.textContent).toContain("Đã đăng nhập GitLab");
      expect(document.body.textContent).toContain("Đăng xuất ngay");
    },
    { timeout: 4000 },
  );

  // 4) Simulate expiry -> reopen refreshes to expired warning + re-login button.
  currentStatus = {
    available: true,
    authenticated: false,
    expired: true,
    expiresAt: null,
    statusText: "Phiên GitLab đã hết hạn.",
    pendingFlow: null,
    lastError: null,
  };
  trigger.click();

  const reloginButton = await vi.waitFor(() => {
    expect(document.body.textContent).toContain("Phiên GitLab đã hết hạn");
    const btn = [...document.querySelectorAll("button")].find((el) =>
      el.textContent?.includes("Đăng nhập lại GitLab"),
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
    statusText: "✓ Đã đăng nhập GitLab (Nam Bui)",
    pendingFlow: null,
    lastError: null,
  };

  const logoutButton = await vi.waitFor(
    () => {
      const btn = [...document.querySelectorAll("button")].find((el) =>
        el.textContent?.includes("Đăng xuất ngay"),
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
    expect(document.body.textContent).toContain("Đăng nhập GitLab");
  });
});
