# Connection and stream recovery

A missed pong cannot distinguish a busy server from a failed network path. The
client keeps an open socket during ordinary server stalls and retains the existing
session-owned RPC buffering, acknowledgement and cancellation behavior.

The socket sends keepalives every 5 seconds. **Any incoming server frame** refreshes
liveness, including responses and subscription chunks; a pong queued behind a large
snapshot therefore does not cause a reconnect. **180 seconds of complete silence**
starts the existing coalesced reconnect ladder. This exceeds the observed 45–60
second stalls and bounds half-open connections used by paired remote clients.
When an active unary RPC hits its deadline after **45 seconds or more of complete
silence** (zero inbound frames or keepalive pongs), the transport starts that same
coalesced reconnect immediately so dead sockets recover without waiting the rest
of the 180-second idle silence window and turn settlement runs on the replacement
socket. Socket errors and closures still start recovery immediately. A monotonic clock
measures silence; background timer throttling can delay detection.
Network-online and visibility changes do not shorten that bound: neither proves
that the server has stopped responding, and a short wake-up timeout would also
replace connections during ordinary server stalls.

WebSocket upgrades allow 90 seconds before recovery. The feature-socket readiness
probe allows 180 seconds even if keepalive pongs arrive without its RPC response.
Disposal cancels both waits. These budgets do not remove ordinary RPC deadlines or
automatically retry mutations. Reconnect restores each thread from its last
successfully applied `afterSequence`, rather than replaying its original input.

## A message that did not arrive

A sent message stays in the saved draft until the server has it. When the
connection or the app ends before that, the message and its attachments come back
in the composer, in front of anything typed since. It is never sent again by
itself: the server may have received it, so the user decides.

## Bounded stream overflow

`ORCHESTRATION_STREAM_OVERFLOW_CODE` is exported by `@saint/contracts`. The server
stream-budget change emits the existing `WsRpcError` shape with that code and
`retryable: true`. It does not send a new cursor. Servers without this error continue
to use the existing recovery behavior.

Every subscription that begins with a snapshot (configuration, settings, provider statuses,
automations, dev servers) uses the same code when it falls behind and loses events, so the client
opens it again and gets a fresh snapshot instead of keeping old data.

Only the failed subscription restarts, preserving its last applied cursor and all
other subscriptions on the socket. Retry delays are 250 ms, 500 ms, 1 s, 2 s, 4 s,
8 s, 16 s and 16 s, for **eight retries maximum**. A stream that remains alive for
10 seconds earns a fresh retry budget; an initial snapshot alone does not reset it.
Unsubscribe, disposal and session replacement cancel keyed retries.

After exhaustion, the client stops automatic retries and surfaces a failed thread
synchronization state and a compact thread/workspace-updates toast, including when
cached messages remain visible. **Retry updates** reopens only the affected stream;
thread retries retain their cursor and event fence and run through the same
subscription queue as other thread synchronization operations. Shell retries reset
the shell snapshot fence. Thread notices have stable identities and route-scoped
thread context; retry closes the notice, and an applied event from the recovered
subscription clears the failed state. A catch-up poll can recover missing events
without reviving an exhausted stream, so replay alone keeps the failed state and
retry notice visible. Retry rejections use separate stable notice identities.
Delivery from a recovered shell subscription also dismisses its paused notice; a
query fallback alone does not prove the stream recovered.
Exhaustion does not clear thread cursors or reconnect the whole transport. The
server owns its bounded event buffers and resume/snapshot policy; this client
change does not edit server handlers or their buffering hooks.

A thread of a connected host has one stream, shared by every view of it
(`holdHostThreadDetail` in `apps/web/src/hosts/hostThreadDetail.ts`). Opening it again
on the same connection sends the last applied sequence, so the host replies with only
the gap. The sequence counts only while the store still holds the messages it was
recorded with; after an eviction, a stream failure or a reconnect the thread starts
over with a snapshot. `useThreadPrewarmIntent` loads the one thread the pointer rests
on, local or remote, and drops it after ten seconds if it is not opened.

## Large messages

One reply holds up every other reply on its connection until it is sent. A turn diff over 20 MB is
therefore refused with an error, and the full snapshot is not requested while the server lists
threads. A client may send messages of up to 64 MB; a longer one closes the connection.

## Failed requests in the log

The server log has a line for each request that failed or took 5 seconds or longer, with the
method, the time and the error code. It never holds the payload or the error message.
