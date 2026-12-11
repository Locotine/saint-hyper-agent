import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import * as NodeHttpServer from "@effect/platform-node/NodeHttpServer";
import * as NodeServices from "@effect/platform-node/NodeServices";
import { AuthSessionId } from "@saint/contracts";
import {
  ATTACHMENT_CANCEL_ROUTE_PATH,
  ATTACHMENT_UPLOAD_ROUTE_PATH,
  LIBRARY_UPLOAD_ROUTE_PATH,
  VOICE_TRANSCRIPTION_UPLOAD_ROUTE_PATH,
  WORKSPACE_DOWNLOAD_ROUTE_PATH,
  WORKSPACE_UPLOAD_ROUTE_PATH,
} from "@saint/shared/binaryTransfer";
import { DateTime, Effect, Exit, Layer, Option, Scope } from "effect";
import { HttpRouter } from "effect/unstable/http";
import { describe, expect, it, vi } from "vitest";

import { AuthError, ServerAuth, type ServerAuthShape } from "./auth/Services/ServerAuth";
import { ProjectId } from "@saint/contracts";
import {
  SessionCredentialService,
  type SessionCredentialServiceShape,
} from "./auth/Services/SessionCredentialService";
import { ServerConfig, type ServerConfigShape } from "./config";
import { GitCore, type GitCoreShape } from "./git/Services/GitCore";
import { OrchestrationEngineService } from "./orchestration/Services/OrchestrationEngine";
import {
  ProjectionSnapshotQuery,
  type ProjectionSnapshotQueryShape,
} from "./orchestration/Services/ProjectionSnapshotQuery";
import { ManagedAttachmentRepositoryLive } from "./persistence/Layers/ManagedAttachments";
import { SqlitePersistenceMemory } from "./persistence/Layers/Sqlite";
import {
  ProjectAgentRepository,
  type ProjectAgentRepositoryShape,
} from "./persistence/Services/ProjectAgentRepository";
import { LOCAL_IMAGE_ROUTE_PATH } from "@saint/shared/localPreviewFiles";
import {
  AUTH_JSON_BODY_MAX_BYTES,
  authEffectRouteLayer,
  binaryUploadEffectRouteLayer,
  localImageEffectRouteLayer,
  workspaceDownloadEffectRouteLayer,
} from "./http";
import {
  ProviderAdapterRegistry,
  type ProviderAdapterRegistryShape,
} from "./provider/Services/ProviderAdapterRegistry";
import { ServerSettingsService } from "./serverSettings";
import { WorkspaceEntriesLive } from "./workspace/Layers/WorkspaceEntries";
import { WorkspaceFileSystemLive } from "./workspace/Layers/WorkspaceFileSystem";
import { WorkspacePathsLive } from "./workspace/Layers/WorkspacePaths";

const currentSessionId = AuthSessionId.makeUnsafe("11111111-1111-4111-8111-111111111111");
const otherSessionId = AuthSessionId.makeUnsafe("22222222-2222-4222-8222-222222222222");

function makeSessionCredentialService(): SessionCredentialServiceShape {
  return {
    cookieName: "saint_session",
  } as SessionCredentialServiceShape;
}

function makeServerAuth(sideEffects: { count: number }): ServerAuthShape {
  const expiresAt = DateTime.toUtc(Effect.runSync(DateTime.now));
  const descriptor = {
    policy: "remote-reachable" as const,
    bootstrapMethods: ["one-time-token" as const],
    sessionMethods: ["browser-session-cookie" as const, "bearer-session-token" as const],
    sessionCookieName: "saint_session",
  };
  const mutate = <A>(value: A) =>
    Effect.sync(() => {
      sideEffects.count += 1;
      return value;
    });
  return {
    getDescriptor: () => Effect.succeed(descriptor),
    getSessionState: () => Effect.succeed({ authenticated: false, auth: descriptor }),
    exchangeBootstrapCredential: () =>
      mutate({
        response: {
          authenticated: true,
          role: "owner",
          sessionMethod: "browser-session-cookie",
          expiresAt,
        },
        sessionToken: "cookie-token",
      }),
    exchangeBootstrapCredentialForBearerSession: () =>
      mutate({
        authenticated: true,
        role: "owner",
        sessionMethod: "bearer-session-token",
        expiresAt,
        sessionToken: "bearer-token",
      }),
    issuePairingCredential: () =>
      mutate({ id: "pairing-id", credential: "PAIRINGTOKEN", expiresAt }),
    listPairingLinks: () => Effect.succeed([]),
    revokePairingLink: () => mutate(true),
    listClientSessions: () => Effect.succeed([]),
    revokeClientSession: () => mutate(true),
    revokeOtherClientSessions: () => mutate(1),
    logoutSession: () => mutate(true),
    authenticateHttpRequest: (request) => {
      const bearer = request.headers.authorization === "Bearer bearer-token";
      const cookie = request.cookies.saint_session === "cookie-token";
      if (!bearer && !cookie) {
        return Effect.fail(new AuthError({ message: "Authentication required.", status: 401 }));
      }
      return Effect.succeed({
        sessionId: currentSessionId,
        subject: "owner",
        method: bearer ? "bearer-session-token" : "browser-session-cookie",
        role: "owner",
        expiresAt,
        credentialSource: bearer ? "bearer" : "cookie",
      });
    },
    authenticateWebSocketUpgrade: () =>
      Effect.fail(new AuthError({ message: "Not used in auth route tests.", status: 401 })),
    issueWebSocketToken: () => mutate({ token: "ws-token", expiresAt }),
    issueStartupPairingUrl: () =>
      Effect.succeed("https://saint.example.test/pair#token=PAIRINGTOKEN"),
  } satisfies ServerAuthShape;
}

async function withAuthEffectServer(
  config: ServerConfigShape,
  serverAuth: ServerAuthShape,
  run: (origin: string) => Promise<void>,
  routeLayer:
    | typeof authEffectRouteLayer
    | typeof binaryUploadEffectRouteLayer
    | typeof localImageEffectRouteLayer
    | typeof workspaceDownloadEffectRouteLayer = authEffectRouteLayer,
  overrides?: {
    readonly providerAdapterRegistry?: ProviderAdapterRegistryShape;
    readonly serverSettingsLayer?: Layer.Layer<ServerSettingsService, unknown>;
    readonly projectAgentRepository?: ProjectAgentRepositoryShape;
    readonly snapshotQuery?: ProjectionSnapshotQueryShape;
    readonly readModel?: unknown;
  },
): Promise<void> {
  const scope = await Effect.runPromise(Scope.make("sequential"));
  let nodeServer: http.Server | null = null;
  try {
    const services = await Effect.runPromise(
      Layer.buildWithScope(
        Layer.mergeAll(
          Layer.succeed(ServerConfig, config),
          Layer.succeed(ServerAuth, serverAuth),
          ...(overrides?.readModel === undefined
            ? []
            : [
                Layer.succeed(OrchestrationEngineService, {
                  getReadModel: () => Effect.succeed(overrides.readModel),
                } as never),
              ]),
          Layer.succeed(SessionCredentialService, makeSessionCredentialService()),
          Layer.succeed(
            ProviderAdapterRegistry,
            overrides?.providerAdapterRegistry ?? {
              getByProvider: () => Effect.die("voice adapter not used in this test"),
              listProviders: () => Effect.succeed([]),
            },
          ),
          overrides?.serverSettingsLayer ?? ServerSettingsService.layerTest(),
          Layer.succeed(GitCore, {
            execute: () => Effect.die("git is not used in this test"),
          } as unknown as GitCoreShape),
          Layer.succeed(
            ProjectAgentRepository,
            overrides?.projectAgentRepository ??
              ({
                getConfig: () => Effect.die("project agent repository is not used in this test"),
              } as unknown as ProjectAgentRepositoryShape),
          ),
          Layer.succeed(
            ProjectionSnapshotQuery,
            overrides?.snapshotQuery ??
              ({
                getProjectShellById: () =>
                  Effect.die("projection snapshot query is not used in this test"),
              } as unknown as ProjectionSnapshotQueryShape),
          ),
          ManagedAttachmentRepositoryLive.pipe(Layer.provideMerge(SqlitePersistenceMemory)),
          WorkspaceFileSystemLive.pipe(
            Layer.provide(WorkspacePathsLive),
            Layer.provide(WorkspaceEntriesLive),
            Layer.provide(NodeServices.layer),
          ),
          NodeServices.layer,
        ),
        scope,
      ),
    );
    await Effect.runPromise(
      Scope.provide(
        Effect.gen(function* () {
          const httpServer = yield* NodeHttpServer.make(
            () => {
              nodeServer = http.createServer();
              return nodeServer;
            },
            { port: 0, host: "127.0.0.1" },
          );
          if (routeLayer === authEffectRouteLayer) {
            yield* httpServer.serve(yield* HttpRouter.toHttpEffect(authEffectRouteLayer));
          } else if (routeLayer === localImageEffectRouteLayer) {
            yield* httpServer.serve(yield* HttpRouter.toHttpEffect(localImageEffectRouteLayer));
          } else if (routeLayer === workspaceDownloadEffectRouteLayer) {
            yield* httpServer.serve(
              yield* HttpRouter.toHttpEffect(workspaceDownloadEffectRouteLayer),
            );
          } else {
            yield* httpServer.serve(yield* HttpRouter.toHttpEffect(binaryUploadEffectRouteLayer));
          }
        }).pipe(Effect.provideServices(services)),
        scope,
      ),
    );
    const address = (nodeServer as http.Server | null)?.address();
    if (!address || typeof address !== "object") throw new Error("Expected server address");
    await run(`http://127.0.0.1:${address.port}`);
  } finally {
    await Effect.runPromise(Scope.close(scope, Exit.void));
  }
}

const mutationRoutes: ReadonlyArray<{ readonly path: string; readonly body?: unknown }> = [
  { path: "/api/auth/ws-token" },
  { path: "/api/auth/pairing-token" },
  { path: "/api/auth/pairing-links/revoke", body: { id: "pairing-id" } },
  { path: "/api/auth/clients/revoke", body: { sessionId: otherSessionId } },
  { path: "/api/auth/clients/revoke-others" },
  { path: "/api/auth/logout" },
] as const;

function mutationRequest(input: {
  readonly origin?: string;
  readonly credential: "bearer" | "cookie";
  readonly body?: unknown;
}): RequestInit {
  return {
    method: "POST",
    headers: {
      ...(input.origin === undefined ? {} : { Origin: input.origin }),
      ...(input.credential === "bearer"
        ? { Authorization: "Bearer bearer-token" }
        : { Cookie: "saint_session=cookie-token" }),
      ...(input.body === undefined ? {} : { "Content-Type": "application/json" }),
    },
    ...(input.body === undefined ? {} : { body: JSON.stringify(input.body) }),
  };
}

describe("authEffectRouteLayer", () => {
  it("rejects declared and chunked oversized bootstrap JSON before auth exchange", async () => {
    const sideEffects = { count: 0 };
    const config = { host: "127.0.0.1", publicUrl: undefined } as ServerConfigShape;
    await withAuthEffectServer(config, makeServerAuth(sideEffects), async (serverOrigin) => {
      const oversizedBody = JSON.stringify({
        credential: "x".repeat(AUTH_JSON_BODY_MAX_BYTES),
      });
      const declaredResponse = await fetch(`${serverOrigin}/api/auth/bootstrap`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: oversizedBody,
      });
      expect(declaredResponse.status).toBe(413);
      expect(sideEffects.count).toBe(0);

      const chunkedStatus = await new Promise<number>((resolve, reject) => {
        const url = new URL("/api/auth/bootstrap", serverOrigin);
        const request = http.request(
          {
            hostname: url.hostname,
            port: url.port,
            path: url.pathname,
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              "Transfer-Encoding": "chunked",
            },
          },
          (response) => {
            response.resume();
            response.once("end", () => resolve(response.statusCode ?? 0));
          },
        );
        request.once("error", reject);
        request.write('{"credential":"');
        request.write("x".repeat(AUTH_JSON_BODY_MAX_BYTES));
        request.end('"}');
      });
      expect(chunkedStatus).toBe(413);
      expect(sideEffects.count).toBe(0);

      const malformedResponse = await fetch(`${serverOrigin}/api/auth/bootstrap`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: "{",
      });
      expect(malformedResponse.status).toBe(400);

      const validResponse = await fetch(`${serverOrigin}/api/auth/bootstrap`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ credential: "PAIRINGTOKEN" }),
      });
      expect(validResponse.status).toBe(200);
      expect(sideEffects.count).toBe(1);
    });
  });

  it("rejects every cookie-authenticated mutation without a trusted origin", async () => {
    const sideEffects = { count: 0 };
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
    } as ServerConfigShape;
    await withAuthEffectServer(config, makeServerAuth(sideEffects), async (serverOrigin) => {
      for (const route of mutationRoutes) {
        for (const origin of [
          undefined,
          "null",
          "not a url",
          "https://evil.example.test",
          "https://cross-site.invalid",
        ]) {
          const response = await fetch(
            `${serverOrigin}${route.path}`,
            mutationRequest({
              ...(origin === undefined ? {} : { origin }),
              credential: "cookie",
              ...(route.body === undefined ? {} : { body: route.body }),
            }),
          );
          expect(response.status, `${route.path} with ${String(origin)}`).toBe(403);
        }
        for (const origin of [
          "null",
          "not a url",
          "https://evil.example.test",
          "https://cross-site.invalid",
        ]) {
          const response = await fetch(
            `${serverOrigin}${route.path}`,
            mutationRequest({
              origin,
              credential: "bearer",
              ...(route.body === undefined ? {} : { body: route.body }),
            }),
          );
          expect(response.status, `${route.path} bearer with ${origin}`).toBe(403);
        }
      }
      expect(sideEffects.count).toBe(0);
    });
  });

  it("allows trusted-origin cookies and originless explicit bearer credentials", async () => {
    const sideEffects = { count: 0 };
    const config = { host: "127.0.0.1", publicUrl: undefined } as ServerConfigShape;
    await withAuthEffectServer(config, makeServerAuth(sideEffects), async (serverOrigin) => {
      for (const route of mutationRoutes) {
        const body = route.body === undefined ? {} : { body: route.body };
        const cookieResponse = await fetch(
          `${serverOrigin}${route.path}`,
          mutationRequest({ origin: serverOrigin, credential: "cookie", ...body }),
        );
        expect(cookieResponse.status, `${route.path} cookie`).toBe(200);

        const bearerResponse = await fetch(
          `${serverOrigin}${route.path}`,
          mutationRequest({ credential: "bearer", ...body }),
        );
        expect(bearerResponse.status, `${route.path} bearer`).toBe(200);
      }
      expect(sideEffects.count).toBe(mutationRoutes.length * 2);
    });
  });

  it("logs out either role and clears the exact cookie with secure public-mode attributes", async () => {
    const sideEffects = { count: 0 };
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
    } as ServerConfigShape;
    await withAuthEffectServer(config, makeServerAuth(sideEffects), async (serverOrigin) => {
      const response = await fetch(
        `${serverOrigin}/api/auth/logout`,
        mutationRequest({
          origin: "https://saint.example.test",
          credential: "cookie",
        }),
      );

      expect(response.status).toBe(200);
      await expect(response.json()).resolves.toEqual({ revoked: true });
      const cookie = response.headers.get("set-cookie") ?? "";
      expect(cookie).toContain("saint_session=");
      expect(cookie).toContain("Expires=Thu, 01 Jan 1970 00:00:00 GMT");
      expect(cookie).toContain("Max-Age=0");
      expect(cookie).toContain("HttpOnly");
      expect(cookie).toContain("Path=/");
      expect(cookie).toContain("SameSite=Lax");
      expect(cookie).toContain("Secure");
      expect(sideEffects.count).toBe(1);
    });
  });
});

describe("binaryUploadEffectRouteLayer", () => {
  it.each([
    { origin: "saint-beta://app", authorized: true, status: 500 },
    { origin: "saint-beta://app", authorized: false, status: 401 },
    { origin: "https://untrusted.example.test", authorized: true, status: 403 },
  ])(
    "preserves trusted CORS on failed uploads: $origin / $status",
    async ({ origin, authorized, status }) => {
      const transcribeVoice = vi.fn(() => Effect.fail(new Error("Transcription unavailable.")));
      await withAuthEffectServer(
        {
          host: "0.0.0.0",
          publicUrl: new URL("https://saint.example.test/"),
        } as ServerConfigShape,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const params = new URLSearchParams({
            provider: "codex",
            cwd: "/tmp/project",
            mimeType: "audio/wav",
            sampleRateHz: "16000",
            durationMs: "250",
          });
          const response = await fetch(
            `${serverOrigin}${VOICE_TRANSCRIPTION_UPLOAD_ROUTE_PATH}?${params}`,
            {
              method: "POST",
              headers: {
                Origin: origin,
                ...(authorized ? { Authorization: "Bearer bearer-token" } : {}),
              },
              body: Uint8Array.from([1]),
            },
          );
          expect(response.status).toBe(status);
          expect(response.headers.get("access-control-allow-origin")).toBe(
            status === 403 ? null : origin,
          );
          expect(response.headers.get("access-control-allow-credentials")).toBe(
            status === 403 ? null : "true",
          );
          if (status === 500) {
            await expect(response.json()).resolves.toEqual({ error: "Transcription unavailable." });
            expect(transcribeVoice).toHaveBeenCalledOnce();
          } else {
            expect(transcribeVoice).not.toHaveBeenCalled();
          }
        },
        binaryUploadEffectRouteLayer,
        {
          providerAdapterRegistry: {
            getByProvider: () => Effect.succeed({ provider: "codex", transcribeVoice } as never),
            listProviders: () => Effect.succeed(["codex"]),
          },
        },
      );
    },
  );

  it("routes voice uploads through the requested provider instance", async () => {
    const transcribeVoice = vi.fn(() => Effect.succeed({ text: "hello from work" }));
    await withAuthEffectServer(
      { host: "127.0.0.1", publicUrl: undefined } as ServerConfigShape,
      makeServerAuth({ count: 0 }),
      async (serverOrigin) => {
        const params = new URLSearchParams({
          provider: "codex",
          providerInstanceId: "codex_work",
          cwd: "/tmp/project",
          mimeType: "audio/wav",
          sampleRateHz: "16000",
          durationMs: "250",
        });
        const response = await fetch(
          `${serverOrigin}${VOICE_TRANSCRIPTION_UPLOAD_ROUTE_PATH}?${params.toString()}`,
          {
            method: "POST",
            headers: { Authorization: "Bearer bearer-token" },
            body: Uint8Array.from([1]),
          },
        );

        expect(response.status).toBe(200);
        await expect(response.json()).resolves.toEqual({ text: "hello from work" });
        expect(transcribeVoice).toHaveBeenCalledWith(
          expect.objectContaining({
            provider: "codex",
            providerInstanceId: "codex_work",
            providerOptions: {
              codex: {
                accountId: "codex_work",
                homePath: "/tmp/codex-work",
                environment: { OPENAI_API_KEY: "work-secret" },
              },
            },
          }),
        );
      },
      binaryUploadEffectRouteLayer,
      {
        providerAdapterRegistry: {
          getByProvider: () => Effect.succeed({ provider: "codex", transcribeVoice } as never),
          listProviders: () => Effect.succeed(["codex"]),
        },
        serverSettingsLayer: ServerSettingsService.layerTest({
          providerInstances: {
            codex_work: {
              driver: "codex",
              enabled: true,
              environment: [{ name: "OPENAI_API_KEY", value: "work-secret", sensitive: true }],
              config: { homePath: "/tmp/codex-work" },
            },
          },
        }),
      },
    );
  });

  it("rejects voice uploads before transcription when the provider is disabled", async () => {
    const transcribeVoice = vi.fn(() => Effect.succeed({ text: "unexpected" }));
    await withAuthEffectServer(
      { host: "127.0.0.1", publicUrl: undefined } as ServerConfigShape,
      makeServerAuth({ count: 0 }),
      async (serverOrigin) => {
        const params = new URLSearchParams({
          provider: "codex",
          cwd: "/tmp/project",
          mimeType: "audio/wav",
          sampleRateHz: "16000",
          durationMs: "250",
        });
        const response = await fetch(
          `${serverOrigin}${VOICE_TRANSCRIPTION_UPLOAD_ROUTE_PATH}?${params.toString()}`,
          {
            method: "POST",
            headers: { Authorization: "Bearer bearer-token" },
            body: Uint8Array.from([1]),
          },
        );

        expect(response.status).toBe(409);
        await expect(response.json()).resolves.toEqual({
          error: "Voice transcription provider instance 'codex' is unavailable.",
        });
        expect(transcribeVoice).not.toHaveBeenCalled();
      },
      binaryUploadEffectRouteLayer,
      {
        providerAdapterRegistry: {
          getByProvider: () => Effect.succeed({ provider: "codex", transcribeVoice } as never),
          listProviders: () => Effect.succeed(["codex"]),
        },
        serverSettingsLayer: ServerSettingsService.layerTest({
          providers: { codex: { enabled: false } },
        }),
      },
    );
  });

  it("allows credentialed Canary attachment upload preflights", async () => {
    const config = {
      host: "127.0.0.1",
      attachmentsDir: fs.mkdtempSync(path.join(os.tmpdir(), "saint-upload-cors-")),
    } as ServerConfigShape;
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const response = await fetch(`${serverOrigin}${ATTACHMENT_UPLOAD_ROUTE_PATH}`, {
            method: "OPTIONS",
            headers: {
              Origin: "saint-canary://app",
              "Access-Control-Request-Method": "POST",
              "Access-Control-Request-Headers": "content-type",
            },
          });

          expect(response.status).toBe(204);
          expect(response.headers.get("access-control-allow-origin")).toBe("saint-canary://app");
          expect(response.headers.get("access-control-allow-credentials")).toBe("true");
          expect(response.headers.get("access-control-allow-methods")).toContain("POST");
          expect(response.headers.get("access-control-allow-headers")?.toLowerCase()).toContain(
            "content-type",
          );
        },
        binaryUploadEffectRouteLayer,
      );
    } finally {
      fs.rmSync(config.attachmentsDir, { recursive: true, force: true });
    }
  });

  it("rejects ambient cookie uploads without an origin and accepts explicit bearer auth", async () => {
    const attachmentsDir = fs.mkdtempSync(path.join(os.tmpdir(), "saint-upload-route-"));
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
      attachmentsDir,
    } as ServerConfigShape;
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const params = new URLSearchParams({
            type: "image",
            threadId: "thread-1",
            name: "screen.png",
            mimeType: "image/png",
          });
          const url = `${serverOrigin}${ATTACHMENT_UPLOAD_ROUTE_PATH}?${params.toString()}`;
          const cookieResponse = await fetch(url, {
            method: "POST",
            headers: { Cookie: "saint_session=cookie-token" },
            body: Uint8Array.from([1]),
          });
          expect(cookieResponse.status).toBe(403);
          expect(fs.readdirSync(attachmentsDir)).toEqual([]);

          const oversizedStatus = await new Promise<number>((resolve, reject) => {
            const target = new URL(url);
            const request = http.request(
              {
                hostname: target.hostname,
                port: target.port,
                path: `${target.pathname}${target.search}`,
                method: "POST",
                headers: {
                  Authorization: "Bearer bearer-token",
                  "Content-Length": String(10 * 1024 * 1024 + 1),
                },
              },
              (response) => {
                response.resume();
                response.once("end", () => resolve(response.statusCode ?? 0));
              },
            );
            request.once("error", reject);
            request.end();
          });
          expect(oversizedStatus).toBe(413);
          expect(fs.readdirSync(attachmentsDir)).toEqual([]);

          const bearerResponse = await fetch(url, {
            method: "POST",
            headers: { Authorization: "Bearer bearer-token" },
            body: Uint8Array.from([1]),
          });
          const bearerPayload = (await bearerResponse.json()) as {
            readonly error?: unknown;
            readonly id?: unknown;
          };
          expect(bearerResponse.status, JSON.stringify(bearerPayload)).toBe(201);
          expect(bearerPayload).toEqual(expect.objectContaining({ type: "image", sizeBytes: 1 }));
          expect(
            fs
              .readdirSync(path.join(attachmentsDir, "objects"), { recursive: true })
              .some((entry) => String(entry).endsWith(`${String(bearerPayload.id)}.png`)),
          ).toBe(true);
          expect(fs.readdirSync(path.join(attachmentsDir, ".staging"))).toEqual([]);

          const cancel = () =>
            fetch(`${serverOrigin}${ATTACHMENT_CANCEL_ROUTE_PATH}`, {
              method: "POST",
              headers: {
                Authorization: "Bearer bearer-token",
                "Content-Type": "application/json",
              },
              body: JSON.stringify({ attachmentId: bearerPayload.id }),
            });
          expect((await cancel()).status).toBe(200);
          expect((await cancel()).status).toBe(200);
        },
        binaryUploadEffectRouteLayer,
      );
    } finally {
      fs.rmSync(attachmentsDir, { recursive: true, force: true });
    }
  });

  it("rejects unauthenticated library uploads and oversized declared bodies", async () => {
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
      stateDir: fs.mkdtempSync(path.join(os.tmpdir(), "saint-library-upload-")),
    } as ServerConfigShape;
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const params = new URLSearchParams({
            projectId: "group-1",
            name: "note.md",
            mimeType: "text/markdown",
          });
          const url = `${serverOrigin}${LIBRARY_UPLOAD_ROUTE_PATH}?${params.toString()}`;

          const unauthenticatedResponse = await fetch(url, {
            method: "POST",
            body: Uint8Array.from([1]),
          });
          expect(unauthenticatedResponse.status).toBe(401);

          // Cookie-auth without a trusted origin is rejected before the body
          // is read, same as the attachment upload path.
          const cookieResponse = await fetch(url, {
            method: "POST",
            headers: { Cookie: "saint_session=cookie-token" },
            body: Uint8Array.from([1]),
          });
          expect(cookieResponse.status).toBe(403);

          const oversizedStatus = await new Promise<number>((resolve, reject) => {
            const target = new URL(url);
            const request = http.request(
              {
                hostname: target.hostname,
                port: target.port,
                path: `${target.pathname}${target.search}`,
                method: "POST",
                headers: {
                  Authorization: "Bearer bearer-token",
                  "Content-Length": String(25 * 1024 * 1024 + 1),
                },
              },
              (response) => {
                response.resume();
                response.once("end", () => resolve(response.statusCode ?? 0));
              },
            );
            request.once("error", reject);
            request.end();
          });
          expect(oversizedStatus).toBe(413);

          const missingMetadata = await fetch(`${serverOrigin}${LIBRARY_UPLOAD_ROUTE_PATH}`, {
            method: "POST",
            headers: { Authorization: "Bearer bearer-token" },
            body: Uint8Array.from([1]),
          });
          expect(missingMetadata.status).toBe(400);
        },
        binaryUploadEffectRouteLayer,
      );
    } finally {
      fs.rmSync(config.stateDir, { recursive: true, force: true });
    }
  });

  it("uploads dropped files into a workspace folder without replacing existing ones", async () => {
    const workspace = fs.mkdtempSync(path.join(os.tmpdir(), "saint-workspace-upload-"));
    fs.mkdirSync(path.join(workspace, "docs"));
    fs.writeFileSync(path.join(workspace, "docs", "report.pdf"), "existing");
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
    } as ServerConfigShape;
    const upload = (serverOrigin: string, query: Record<string, string>, body: Uint8Array) =>
      fetch(`${serverOrigin}${WORKSPACE_UPLOAD_ROUTE_PATH}?${new URLSearchParams(query)}`, {
        method: "POST",
        headers: { Authorization: "Bearer bearer-token" },
        body,
      });
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const bytes = Uint8Array.from([0, 255, 1, 254]);
          const first = await upload(
            serverOrigin,
            { cwd: workspace, directory: "docs", name: "report.pdf" },
            bytes,
          );
          expect(first.status).toBe(201);
          expect(await first.json()).toEqual({ relativePath: "docs/report (1).pdf" });
          expect(fs.readFileSync(path.join(workspace, "docs", "report.pdf"), "utf8")).toBe(
            "existing",
          );
          expect([...fs.readFileSync(path.join(workspace, "docs", "report (1).pdf"))]).toEqual([
            ...bytes,
          ]);

          const atRoot = await upload(serverOrigin, { cwd: workspace, name: "a.bin" }, bytes);
          expect(await atRoot.json()).toEqual({ relativePath: "a.bin" });

          const escaping = await upload(
            serverOrigin,
            { cwd: workspace, directory: "../outside", name: "x.txt" },
            bytes,
          );
          expect(escaping.status).toBe(400);
          const pathName = await upload(serverOrigin, { cwd: workspace, name: "a/b.txt" }, bytes);
          expect(pathName.status).toBe(400);
          const relativeCwd = await upload(serverOrigin, { cwd: "docs", name: "x.txt" }, bytes);
          expect(relativeCwd.status).toBe(400);
          const unauthenticated = await fetch(
            `${serverOrigin}${WORKSPACE_UPLOAD_ROUTE_PATH}?${new URLSearchParams({ cwd: workspace, name: "y.txt" })}`,
            { method: "POST", body: bytes },
          );
          expect(unauthenticated.status).toBe(401);
          expect(fs.existsSync(path.join(workspace, "y.txt"))).toBe(false);
        },
        binaryUploadEffectRouteLayer,
      );
    } finally {
      fs.rmSync(workspace, { recursive: true, force: true });
    }
  });

  it("rejects a name containing a slash and keeps CORS headers on error responses", async () => {
    const groupsRoot = fs.mkdtempSync(path.join(os.tmpdir(), "saint-library-groups-"));
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
      stateDir: fs.mkdtempSync(path.join(os.tmpdir(), "saint-library-upload-")),
      groupsWorkspaceRoot: groupsRoot,
      studioWorkspaceRoot: groupsRoot,
    } as ServerConfigShape;
    const projectId = ProjectId.makeUnsafe("group-1");
    const shell = {
      id: projectId,
      kind: "group" as const,
      title: "Alpha",
      workspaceRoot: `${groupsRoot}/alpha`,
      defaultModelSelection: null,
      scripts: [],
      isPinned: false,
      spaceId: null,
      createdAt: "2026-09-20T00:00:00.000Z",
      updatedAt: "2026-09-20T00:00:00.000Z",
      deletedAt: null,
    };
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const params = new URLSearchParams({ projectId, name: "nested/note.md" });
          const response = await fetch(
            `${serverOrigin}${LIBRARY_UPLOAD_ROUTE_PATH}?${params.toString()}`,
            {
              method: "POST",
              headers: {
                Authorization: "Bearer bearer-token",
                Origin: "https://saint.example.test",
              },
              body: Uint8Array.from([1]),
            },
          );
          expect(response.status).toBe(400);
          // Upload errors must keep the trusted-origin CORS headers so the web
          // client can read the rejection instead of a network error.
          expect(response.headers.get("access-control-allow-origin")).toBe(
            "https://saint.example.test",
          );
        },
        binaryUploadEffectRouteLayer,
        {
          projectAgentRepository: {
            getConfig: () => Effect.succeed(Option.none()),
          } as unknown as ProjectAgentRepositoryShape,
          snapshotQuery: {
            getProjectShellById: (id: ProjectId) =>
              Effect.succeed(id === projectId ? Option.some(shell) : Option.none()),
          } as unknown as ProjectionSnapshotQueryShape,
        },
      );
    } finally {
      fs.rmSync(config.stateDir, { recursive: true, force: true });
      fs.rmSync(groupsRoot, { recursive: true, force: true });
    }
  });
});

describe("workspaceDownloadEffectRouteLayer", () => {
  it("streams a workspace file to the owner and refuses folders, escapes, and strangers", async () => {
    const workspace = fs.mkdtempSync(path.join(os.tmpdir(), "saint-workspace-download-"));
    const outside = fs.mkdtempSync(path.join(os.tmpdir(), "saint-workspace-outside-"));
    fs.mkdirSync(path.join(workspace, "docs"));
    const bytes = Uint8Array.from([0, 255, 1, 254, 10]);
    fs.writeFileSync(path.join(workspace, "docs", "báo cáo.pdf"), bytes);
    fs.writeFileSync(path.join(outside, "secret.txt"), "s");
    fs.symlinkSync(
      outside,
      path.join(workspace, "escape"),
      process.platform === "win32" ? "junction" : "dir",
    );
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
    } as ServerConfigShape;
    const download = (serverOrigin: string, query: Record<string, string>, init?: RequestInit) =>
      fetch(`${serverOrigin}${WORKSPACE_DOWNLOAD_ROUTE_PATH}?${new URLSearchParams(query)}`, {
        headers: { Authorization: "Bearer bearer-token" },
        ...init,
      });
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const file = await download(serverOrigin, {
            cwd: workspace,
            path: "docs/báo cáo.pdf",
          });
          expect(file.status).toBe(200);
          expect(file.headers.get("content-type")).toBe("application/octet-stream");
          expect(file.headers.get("content-disposition")).toBe(
            "attachment; filename*=UTF-8''b%C3%A1o%20c%C3%A1o.pdf",
          );
          expect([...new Uint8Array(await file.arrayBuffer())]).toEqual([...bytes]);

          const folder = await download(serverOrigin, { cwd: workspace, path: "docs" });
          expect(folder.status).toBe(200);
          expect(folder.headers.get("content-type")).toBe("application/zip");
          expect(folder.headers.get("content-disposition")).toBe('attachment; filename="docs.zip"');
          const archive = Buffer.from(await folder.arrayBuffer());
          expect(archive.readUInt32LE(0)).toBe(0x04034b50);
          expect(archive.includes(Buffer.from("docs/báo cáo.pdf", "utf8"))).toBe(true);
          const missing = await download(serverOrigin, { cwd: workspace, path: "docs/gone.txt" });
          expect(missing.status).toBe(404);
          const lexical = await download(serverOrigin, { cwd: workspace, path: "../secret.txt" });
          expect(lexical.status).toBe(400);
          const throughLink = await download(serverOrigin, {
            cwd: workspace,
            path: "escape/secret.txt",
          });
          expect(throughLink.status).toBe(400);
          expect(await throughLink.text()).not.toContain('"s"');
          const relativeCwd = await download(serverOrigin, { cwd: "docs", path: "x.txt" });
          expect(relativeCwd.status).toBe(400);
          const unauthenticated = await download(
            serverOrigin,
            { cwd: workspace, path: "docs/báo cáo.pdf" },
            { headers: {} },
          );
          expect(unauthenticated.status).toBe(401);
        },
        workspaceDownloadEffectRouteLayer,
      );
    } finally {
      fs.rmSync(workspace, { recursive: true, force: true });
      fs.rmSync(outside, { recursive: true, force: true });
    }
  });
});

describe("workspaceDownloadEffectRouteLayer on a shared server", () => {
  it("serves a project folder to its own desktop only", async () => {
    const workspace = fs.mkdtempSync(path.join(os.tmpdir(), "saint-scoped-download-"));
    fs.writeFileSync(path.join(workspace, "a.txt"), "a");
    const config = {
      host: "0.0.0.0",
      publicUrl: new URL("https://saint.example.test/"),
      clientScoped: true,
      worktreesDir: path.join(workspace, "..", "no-worktrees"),
    } as ServerConfigShape;
    const readModel = {
      projects: [
        {
          id: "p1",
          workspaceRoot: workspace,
          additionalFolders: [],
          ownerClientId: "alice-00000001",
        },
      ],
      threads: [],
    };
    const download = (serverOrigin: string, client?: string) =>
      fetch(
        `${serverOrigin}${WORKSPACE_DOWNLOAD_ROUTE_PATH}?${new URLSearchParams({ cwd: workspace, path: "a.txt", ...(client ? { client } : {}) })}`,
        { headers: { Authorization: "Bearer bearer-token" } },
      );
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          expect((await download(serverOrigin, "alice-00000001")).status).toBe(200);
          expect((await download(serverOrigin, "bob-00000002")).status).toBe(403);
          expect((await download(serverOrigin)).status).toBe(403);
        },
        workspaceDownloadEffectRouteLayer,
        { readModel },
      );
    } finally {
      fs.rmSync(workspace, { recursive: true, force: true });
    }
  });
});

describe("localImageEffectRouteLayer on a shared server", () => {
  it("serves a client's own workspace images even with deleted or active overlapping parent projects while still blocking symlink escapes to another client", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "saint-scoped-local-image-"));
    const projectsDir = path.join(root, "projects");
    const aliceWorkspace = path.join(projectsDir, "alice", "livepage-viper");
    const aliceAssets = path.join(aliceWorkspace, "srcroot", "livepage-web", "src", "assets");
    const bobWorkspace = path.join(projectsDir, "bob", "livepage-viper");
    const charlieWorkspace = path.join(projectsDir, "charlie", "private");
    fs.mkdirSync(aliceAssets, { recursive: true });
    fs.mkdirSync(bobWorkspace, { recursive: true });
    fs.mkdirSync(charlieWorkspace, { recursive: true });

    const pngBytes = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    const aliceHero = path.join(aliceAssets, "hero.png");
    const charlieSecret = path.join(charlieWorkspace, "secret.png");
    fs.writeFileSync(aliceHero, pngBytes);
    fs.writeFileSync(charlieSecret, pngBytes);
    // Symlink inside Alice's workspace escaping into Charlie's private project must remain blocked.
    let escapeRelPath = "srcroot/livepage-web/src/assets/escape.png";
    try {
      fs.symlinkSync(charlieSecret, path.join(aliceAssets, "escape.png"));
    } catch (error) {
      if (process.platform !== "win32" || (error as NodeJS.ErrnoException).code !== "EPERM") {
        throw error;
      }
      fs.symlinkSync(charlieWorkspace, path.join(aliceAssets, "escape"), "junction");
      escapeRelPath = "srcroot/livepage-web/src/assets/escape/secret.png";
    }

    const config = {
      host: "127.0.0.1",
      authToken: "remote-token",
      clientScoped: true,
      worktreesDir: path.join(root, "no-worktrees"),
    } as ServerConfigShape;
    const readModel = {
      projects: [
        {
          id: "p-alice",
          workspaceRoot: aliceWorkspace,
          additionalFolders: [],
          ownerClientId: "alice-00000001",
          deletedAt: null,
        },
        {
          id: "p-admin-deleted-parent",
          workspaceRoot: projectsDir,
          additionalFolders: [],
          ownerClientId: "admin-60d167ed",
          deletedAt: "2026-12-02T09:19:50.177Z",
        },
        {
          id: "p-bob-active-parent",
          workspaceRoot: projectsDir,
          additionalFolders: [],
          ownerClientId: "bob-00000002",
          deletedAt: null,
        },
        {
          id: "p-charlie",
          workspaceRoot: charlieWorkspace,
          additionalFolders: [],
          ownerClientId: "charlie-00000003",
          deletedAt: null,
        },
      ],
      threads: [],
    };
    const fetchImage = (serverOrigin: string, cwd: string, relPath: string, client: string) =>
      fetch(
        `${serverOrigin}${LOCAL_IMAGE_ROUTE_PATH}?${new URLSearchParams({
          cwd,
          path: relPath,
          token: "remote-token",
          client,
        })}`,
      );
    try {
      await withAuthEffectServer(
        config,
        makeServerAuth({ count: 0 }),
        async (serverOrigin) => {
          const ownImage = await fetchImage(
            serverOrigin,
            aliceWorkspace,
            "srcroot/livepage-web/src/assets/hero.png",
            "alice-00000001",
          );
          expect(ownImage.status).toBe(200);
          expect(Buffer.from(await ownImage.arrayBuffer())).toEqual(pngBytes);

          const escapeImage = await fetchImage(
            serverOrigin,
            aliceWorkspace,
            escapeRelPath,
            "alice-00000001",
          );
          expect(escapeImage.status).toBe(403);

          const charlieImageAsAlice = await fetchImage(
            serverOrigin,
            charlieWorkspace,
            "secret.png",
            "alice-00000001",
          );
          expect(charlieImageAsAlice.status).toBe(403);
        },
        localImageEffectRouteLayer,
        {
          readModel,
          providerAdapterRegistry: {
            getByProvider: () => Effect.fail(new Error("codex adapter disabled in test") as never),
            listProviders: () => Effect.succeed([]),
          },
        },
      );
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});
