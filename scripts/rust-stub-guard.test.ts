import { describe, expect, it } from "vitest";

import { findStubs } from "./rust-stub-guard.ts";

const kinds = (source: string) => findStubs("x.rs", source).map((f) => `${f.kind}:${f.id}`);

describe("rust-stub-guard", () => {
  it("flags constant empty success arms, one finding per method", () => {
    const source = `
      match method {
        "a.list" => RpcOutcome::Unary(Ok(json!({ "items": [], "nextCursor": Value::Null }))),
        "a.ok" | "a.done" => {
            RpcOutcome::Unary(Ok(json!({ "ok": true })))
        }
        "a.flag" => Ok(json!({ "available": false })),
      }`;
    expect(kinds(source)).toEqual([
      "empty-success:x.rs::a.list",
      "empty-success:x.rs::a.ok",
      "empty-success:x.rs::a.done",
      "empty-success:x.rs::a.flag",
    ]);
  });

  it("flags wildcard success arms and panic stubs", () => {
    const source = `
      match method {
        m if m.starts_with("hub.") => RpcOutcome::Unary(Ok(json!({ "ok": true }))),
        _ => Ok(Value::Null),
      }
      fn later() { todo!() }`;
    expect(findStubs("x.rs", source).map((f) => f.kind)).toEqual([
      "wildcard-success",
      "wildcard-success",
      "panic-stub",
    ]);
  });

  it("accepts real data, early guard returns, typed errors and test modules", () => {
    const source = `
      match method {
        "a.list" => RpcOutcome::Unary(Ok(json!({ "items": rows }))),
        "a.get" => {
            let Some(db) = db else { return Ok(json!({ "items": [] })) };
            Ok(json!({ "items": db.items()? }))
        }
        m if m.starts_with("b.") => RpcOutcome::Unary(Err(RpcError::with_code(m, "METHOD_NOT_FOUND"))),
      }
      #[cfg(test)]
      mod tests { fn t() { let _ = json!({ "ok": true }); todo!() } }`;
    expect(findStubs("x.rs", source)).toEqual([]);
  });
});
