import { realpath } from "node:fs/promises";

import { Deferred, Effect, Layer, PubSub, Ref, Stream } from "effect";
import type {
  GitStatusLocalResult,
  GitStatusRemoteResult,
  GitStatusResult,
  GitStatusStreamEvent,
} from "@saint/contracts";
import { mergeGitStatusParts } from "@saint/shared/git";

import type { GitManagerServiceError } from "../Errors";
import { GitCore } from "../Services/GitCore";
import { GitManager } from "../Services/GitManager";
import {
  GitStatusBroadcaster,
  type GitStatusBroadcasterShape,
} from "../Services/GitStatusBroadcaster";
import {
  canReuseCachedRemoteStatus,
  type CachedGitStatus,
  isCachedRemoteStatusFresh,
  makeCachedStatusValue,
  setCachedGitStatus,
  splitLocalStatus,
  splitLocalStatusDetails,
  splitRemoteStatus,
  splitRemoteStatusDetails,
} from "../gitStatusCache";

interface GitStatusChange {
  readonly cwd: string;
  readonly event: GitStatusStreamEvent;
}

const NORMALIZED_CWD_CACHE_MAX_ENTRIES = 256;
const NORMALIZED_CWD_CACHE_TTL_MS = 30_000;

export const GitStatusBroadcasterLive = Layer.effect(
  GitStatusBroadcaster,
  Effect.gen(function* () {
    const gitCore = yield* GitCore;
    const gitManager = yield* GitManager;
    const changesPubSub = yield* Effect.acquireRelease(
      PubSub.unbounded<GitStatusChange>(),
      (pubsub) => PubSub.shutdown(pubsub),
    );
    const cacheRef = yield* Ref.make(new Map<string, CachedGitStatus>());
    const normalizedCwdCache = new Map<
      string,
      { readonly resolved: string; readonly at: number }
    >();
    const inFlightGetStatus = new Map<
      string,
      Deferred.Deferred<GitStatusResult, GitManagerServiceError>
    >();
    const inFlightRefreshStatus = new Map<
      string,
      Deferred.Deferred<GitStatusResult, GitManagerServiceError>
    >();

    const normalizeCwd = (cwd: string): Effect.Effect<string> =>
      Effect.suspend(() => {
        const now = Date.now();
        const cached = normalizedCwdCache.get(cwd);
        if (cached !== undefined && now - cached.at < NORMALIZED_CWD_CACHE_TTL_MS) {
          normalizedCwdCache.delete(cwd);
          normalizedCwdCache.set(cwd, cached);
          return Effect.succeed(cached.resolved);
        }
        return Effect.promise(async () => {
          let resolved: string;
          try {
            resolved = await realpath(cwd);
          } catch {
            resolved = cwd;
          }
          normalizedCwdCache.set(cwd, { resolved, at: Date.now() });
          while (normalizedCwdCache.size > NORMALIZED_CWD_CACHE_MAX_ENTRIES) {
            const oldestKey = normalizedCwdCache.keys().next().value;
            if (oldestKey === undefined) break;
            normalizedCwdCache.delete(oldestKey);
          }
          return resolved;
        });
      });

    const singleFlightStatus = (
      inFlightMap: Map<string, Deferred.Deferred<GitStatusResult, GitManagerServiceError>>,
      key: string,
      run: () => Effect.Effect<GitStatusResult, GitManagerServiceError>,
    ): Effect.Effect<GitStatusResult, GitManagerServiceError> =>
      Effect.suspend(() => {
        const existing = inFlightMap.get(key);
        if (existing !== undefined) {
          return Deferred.await(existing);
        }
        return Effect.uninterruptible(
          Effect.gen(function* () {
            const deferred = yield* Deferred.make<GitStatusResult, GitManagerServiceError>();
            inFlightMap.set(key, deferred);
            const exit = yield* Effect.exit(run()).pipe(
              Effect.ensuring(
                Effect.sync(() => {
                  if (inFlightMap.get(key) === deferred) {
                    inFlightMap.delete(key);
                  }
                }),
              ),
            );
            yield* Deferred.done(deferred, exit);
            return yield* exit;
          }),
        );
      });

    const getCachedStatus = (cwd: string) =>
      Ref.get(cacheRef).pipe(Effect.map((cache) => cache.get(cwd) ?? null));

    const updateCachedLocalStatus = (
      cwd: string,
      local: GitStatusLocalResult,
      options?: { readonly publish?: boolean },
    ) =>
      Effect.gen(function* () {
        const nextLocal = makeCachedStatusValue(local);
        const shouldPublish = yield* Ref.modify(cacheRef, (cache) => {
          const previous = cache.get(cwd) ?? { local: null, remote: null };
          const nextCache = setCachedGitStatus(cache, cwd, { ...previous, local: nextLocal });
          return [previous.local?.fingerprint !== nextLocal.fingerprint, nextCache] as const;
        });

        if (options?.publish && shouldPublish) {
          yield* PubSub.publish(changesPubSub, {
            cwd,
            event: { _tag: "localUpdated", local },
          });
        }

        return local;
      });

    const updateCachedRemoteStatus = (
      cwd: string,
      remote: GitStatusRemoteResult | null,
      options?: { readonly publish?: boolean },
    ) =>
      Effect.gen(function* () {
        const nextRemote = makeCachedStatusValue(remote);
        const shouldPublish = yield* Ref.modify(cacheRef, (cache) => {
          const previous = cache.get(cwd) ?? { local: null, remote: null };
          const nextCache = setCachedGitStatus(cache, cwd, { ...previous, remote: nextRemote });
          return [previous.remote?.fingerprint !== nextRemote.fingerprint, nextCache] as const;
        });

        if (options?.publish && shouldPublish) {
          yield* PubSub.publish(changesPubSub, {
            cwd,
            event: { _tag: "remoteUpdated", remote },
          });
        }

        return remote;
      });

    const loadStatus = (cwd: string, options?: { readonly publish?: boolean }) =>
      Effect.gen(function* () {
        const status = yield* gitManager.status({ cwd });
        const local = yield* updateCachedLocalStatus(cwd, splitLocalStatus(status), options);
        const remote = yield* updateCachedRemoteStatus(cwd, splitRemoteStatus(status), options);
        return mergeGitStatusParts(local, remote) as GitStatusResult;
      });

    const getStatus: GitStatusBroadcasterShape["getStatus"] = (input) =>
      Effect.gen(function* () {
        const normalizedCwd = yield* normalizeCwd(input.cwd);
        return yield* singleFlightStatus(inFlightGetStatus, normalizedCwd, () =>
          Effect.gen(function* () {
            const cached = yield* getCachedStatus(normalizedCwd);
            // Only probe git for details when the cached remote metadata could still be
            // reused. `statusDetails` spawns several git subprocesses, and a full status
            // load runs it again, so probing against expired cache state would double the
            // git work on every poll (the sidebar polls at 60 s against a 30 s TTL, so the
            // reuse check could never pass on that path).
            if (cached?.remote && isCachedRemoteStatusFresh({ cached })) {
              const details = yield* gitCore.statusDetails(normalizedCwd);
              if (canReuseCachedRemoteStatus({ cached, details })) {
                const local = yield* updateCachedLocalStatus(
                  normalizedCwd,
                  splitLocalStatusDetails(details),
                );
                const remote = splitRemoteStatusDetails(details, cached.remote.value);
                return mergeGitStatusParts(local, remote) as GitStatusResult;
              }
            }
            return yield* loadStatus(normalizedCwd);
          }),
        );
      });

    const refreshStatus: GitStatusBroadcasterShape["refreshStatus"] = (cwd) =>
      Effect.gen(function* () {
        const normalizedCwd = yield* normalizeCwd(cwd);
        return yield* singleFlightStatus(inFlightRefreshStatus, normalizedCwd, () =>
          loadStatus(normalizedCwd, { publish: true }),
        );
      });

    const refreshLocalStatus: GitStatusBroadcasterShape["refreshLocalStatus"] = (cwd) =>
      refreshStatus(cwd).pipe(Effect.map(splitLocalStatus));

    const streamStatus: GitStatusBroadcasterShape["streamStatus"] = (input) =>
      Stream.unwrap(
        Effect.gen(function* () {
          const normalizedCwd = yield* normalizeCwd(input.cwd);
          const subscription = yield* PubSub.subscribe(changesPubSub);
          const status = yield* getStatus({ cwd: normalizedCwd });
          const snapshot: GitStatusStreamEvent = {
            _tag: "snapshot",
            local: splitLocalStatus(status),
            remote: splitRemoteStatus(status),
          };

          return Stream.concat(
            Stream.make(snapshot),
            Stream.fromSubscription(subscription).pipe(
              Stream.filter((change) => change.cwd === normalizedCwd),
              Stream.map((change) => change.event),
            ),
          );
        }),
      );

    return {
      getStatus,
      refreshLocalStatus,
      refreshStatus,
      streamStatus,
    } satisfies GitStatusBroadcasterShape;
  }),
);
