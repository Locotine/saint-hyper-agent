// FILE: terminalInputQueue.ts
// Purpose: Sends terminal keystrokes to the PTY strictly in order, one request at a time.
//          Input typed while a write is in flight is concatenated into the next write, so an IME's
//          Backspace (`\x7f`) always reaches the PTY before its replacement text even when RPCs
//          could otherwise overlap or be retried out of order.
// Layer: Terminal runtime utility
// Exports: createTerminalInputQueue

export interface TerminalInputQueue {
  /** Queues `data`; `fallbackError` labels the failure message if its write fails. */
  readonly enqueue: (data: string, fallbackError: string) => void;
  /** Keeps the next place in the order for input that is not known yet; call it once with that. */
  readonly reserve: (fallbackError: string) => (data: string) => void;
  /** Drops queued input that has not been sent yet. */
  readonly dispose: () => void;
}

export interface TerminalInputQueueOptions {
  readonly write: (data: string) => Promise<unknown>;
  readonly onError: (error: unknown, fallbackError: string) => void;
}

interface PendingChunk {
  data: string;
  readonly fallbackError: string;
  /** Still to be filled in: nothing behind it is sent and nothing is added to it. */
  reserved?: boolean;
}

export function createTerminalInputQueue(options: TerminalInputQueueOptions): TerminalInputQueue {
  const pending: PendingChunk[] = [];
  let inFlight = false;
  let disposed = false;

  const pump = () => {
    if (inFlight || disposed || pending[0]?.reserved) return;
    const next = pending.shift();
    if (!next) return;
    if (next.data.length === 0) {
      pump();
      return;
    }
    inFlight = true;
    let request: Promise<unknown>;
    try {
      request = options.write(next.data);
    } catch (error) {
      request = Promise.reject(error);
    }
    void request
      .catch((error: unknown) => {
        if (!disposed) options.onError(error, next.fallbackError);
      })
      .finally(() => {
        inFlight = false;
        pump();
      });
  };

  return {
    enqueue: (data, fallbackError) => {
      if (disposed || data.length === 0) return;
      const last = pending.at(-1);
      if (last && !last.reserved && last.fallbackError === fallbackError) {
        last.data += data;
      } else {
        pending.push({ data, fallbackError });
      }
      pump();
    },
    reserve: (fallbackError) => {
      const place: PendingChunk = { data: "", fallbackError, reserved: true };
      if (!disposed) pending.push(place);
      return (data) => {
        place.data = data;
        place.reserved = false;
        pump();
      };
    },
    dispose: () => {
      disposed = true;
      pending.length = 0;
    },
  };
}
