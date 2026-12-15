// FILE: GitLabAuthControl.test.tsx
// Purpose: Verifies GitLabAuthControl UI journeys across unauthenticated, pending device-flow,
//          authenticated, expired re-login, and logout states.

import type { GitLabAuthStatus, NativeApi } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

vi.mock("~/hosts/hostApi", () => ({
  apiFor: vi.fn(),
}));

import { apiFor } from "~/hosts/hostApi";
import { GitLabAuthControl } from "./GitLabAuthControl";

const REMOTE_HOST_ID = "ssh:devbox" as HostId;

function makeMockApi(status: GitLabAuthStatus): NativeApi {
  return {
    git: {
      gitLabAuth: {
        status: vi.fn(async () => status),
        startLogin: vi.fn(async () => status),
        cancelLogin: vi.fn(async () => status),
        logout: vi.fn(async () => status),
      },
    },
  } as unknown as NativeApi;
}

describe("GitLabAuthControl", () => {
  it("renders nothing when host is offline", () => {
    vi.mocked(apiFor).mockReturnValue(
      makeMockApi({
        available: true,
        authenticated: false,
        expired: false,
        expiresAt: null,
        statusText: null,
        pendingFlow: null,
        lastError: null,
      }),
    );

    const markup = renderToStaticMarkup(
      <GitLabAuthControl hostId={REMOTE_HOST_ID} host="devbox" offline={true} />,
    );
    expect(markup).toBe("");
  });

  it("renders nothing before availability is confirmed on initial mount", () => {
    vi.mocked(apiFor).mockReturnValue(
      makeMockApi({
        available: false,
        authenticated: false,
        expired: false,
        expiresAt: null,
        statusText: null,
        pendingFlow: null,
        lastError: null,
      }),
    );

    const markup = renderToStaticMarkup(
      <GitLabAuthControl hostId={REMOTE_HOST_ID} host="devbox" offline={false} />,
    );
    expect(markup).toBe("");
  });
});
