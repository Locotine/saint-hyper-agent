//! The Code Mode world of [`saint_script`]: `api.*`, with TypeScript accepted.

use std::borrow::Cow;

use saint_script::Host;

use super::strip_types::{strip_types, STACK_BYTES};

pub(super) const HOST: Host = Host {
    bootstrap: Cow::Borrowed(include_str!("bootstrap.js")),
    prepare: strip_types,
    stack_bytes: STACK_BYTES,
};

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use saint_script::{execute, Failure, Limits, Outcome, MAX_CODE_BYTES};
    use serde_json::{json, Value};

    use super::*;

    async fn run(code: &str, limits: Limits) -> Outcome {
        execute(HOST, code.to_string(), limits, |request| async move {
            Ok(Some(
                json!({ "method": request.method, "args": request.args }),
            ))
        })
        .await
    }

    async fn value(code: &str) -> Value {
        let outcome = run(code, Limits::default()).await;
        outcome.result.unwrap().unwrap_or(Value::Null)
    }

    async fn failed(code: &str, limits: Limits) -> Failure {
        run(code, limits).await.result.unwrap_err()
    }

    #[tokio::test]
    async fn waves_run_concurrently_and_host_globals_are_absent() {
        let running = AtomicUsizePair::default();
        let outcome = execute(
            HOST,
            r#"
            const names = ["fetch", "process", "Bun", "require", "WebSocket", "setTimeout",
              "std", "os", "SharedArrayBuffer", "__saintHostRpc", "__saintHostLog"];
            const globals = names.filter((name) => typeof globalThis[name] !== "undefined");
            const list = await api.saint.threads.list({ limit: 3 });
            const details = await Promise.all(
              list.items.map((item) => api.saint.diagnostics.detail({ id: item.id })),
            );
            console.log("fetched", details.length);
            console.warn({ a: 1 });
            return { globals, details };
            "#
            .to_string(),
            Limits::default(),
            |request| {
                let running = &running;
                async move {
                    running.enter();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    running.leave();
                    Ok(Some(if request.method == "list" {
                        json!({ "items": [{ "id": "t-1" }, { "id": "t-2" }, { "id": "t-3" }] })
                    } else {
                        json!({ "id": request.args["id"], "ok": true })
                    }))
                }
            },
        )
        .await;
        assert_eq!(
            outcome.result,
            Ok(Some(json!({
                "globals": [],
                "details": [
                    { "id": "t-1", "ok": true },
                    { "id": "t-2", "ok": true },
                    { "id": "t-3", "ok": true },
                ],
            })))
        );
        assert_eq!(outcome.rpc_calls, 4);
        assert_eq!(outcome.logs, ["fetched 3", "[warn] {\"a\":1}"]);
        assert!(running.peak() >= 2);
    }

    #[derive(Default)]
    struct AtomicUsizePair {
        now: AtomicUsize,
        peak: AtomicUsize,
    }

    impl AtomicUsizePair {
        fn enter(&self) {
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
        }
        fn leave(&self) {
            self.now.fetch_sub(1, Ordering::SeqCst);
        }
        fn peak(&self) -> usize {
            self.peak.load(Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn expressions_functions_and_bodies_return_their_value() {
        for code in [
            "({ answer: 42 }); // trailing; comment",
            "({ answer: 42 })",
            "async (api, console) => { return { answer: 42 }; } // trailing comment",
            "(async () => ({ answer: 42 }));",
            "async function main(api) { return { answer: 42 }; }",
            "const answer = 42;\nreturn { answer };",
            "/* lead */ Promise.resolve({ answer: 42 })",
        ] {
            assert_eq!(value(code).await, json!({ "answer": 42 }), "{code}");
        }
        assert_eq!(value("const a = 1;").await, Value::Null);
        assert_eq!(value("undefined").await, Value::Null);
        assert_eq!(
            value("await api.saint.call(\"saint_x\", { a: 1 })").await,
            json!({ "method": "saint_x", "args": { "a": 1 } })
        );
        assert_eq!(
            value("api.saint.saint_context()").await["method"],
            "saint_context"
        );
    }

    #[tokio::test]
    async fn api_errors_are_catchable() {
        let outcome = execute(
            HOST,
            "try { await api.connectors.ok.read({}); } catch (error) { return [error instanceof Error, error.message]; }".to_string(),
            Limits::default(),
            |request| async move {
                assert!(request.connectors);
                Err("Record not found".to_string())
            },
        )
        .await;
        assert_eq!(outcome.result, Ok(Some(json!([true, "Record not found"]))));
        let error = failed(
            "return await api.saint.threads.list([1]);",
            Limits::default(),
        )
        .await;
        assert_eq!(error.code, "runtime_error");
        assert_eq!(
            error.message,
            "TypeError: API arguments must be an object (or omitted)."
        );
        assert_eq!(
            failed("throw 'plain'", Limits::default()).await.message,
            "plain"
        );
    }

    #[tokio::test]
    async fn limits_stop_the_snippet() {
        let quick = Limits {
            cpu_slice_ms: 120,
            timeout_ms: 2_000,
            ..Limits::default()
        };
        for code in [
            "while (true) {}",
            "for (;;) await null;",
            "try { while (true) {} } catch { return 1; } finally { while (true) {} }",
            "return { toJSON() { while (true) {} } };",
            "await api.saint.a.b(); while (true) {}",
        ] {
            assert_eq!(
                failed(code, quick).await.code,
                "cpu_limit_exceeded",
                "{code}"
            );
        }
        let short = Limits {
            timeout_ms: 100,
            ..Limits::default()
        };
        assert_eq!(
            failed("while (true) {}", short).await.code,
            "execution_timeout"
        );
        let slow = execute(
            HOST,
            "return await api.saint.a.b();".to_string(),
            short,
            |_| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(None)
            },
        )
        .await;
        assert_eq!(slow.result.unwrap_err().code, "execution_timeout");
        assert!(slow.duration_ms < 5_000);

        let small = Limits {
            memory_bytes: 8 * 1024 * 1024,
            ..Limits::default()
        };
        for code in [
            "const c = []; for (let i = 0; i < 64; i++) c.push(new Uint8Array(1024 * 1024)); return c.length;",
            "return new ArrayBuffer(1e9).byteLength;",
            "let s = 'x'; for (;;) s += s;",
        ] {
            let error = failed(code, small).await;
            assert_eq!(error.code, "runtime_error", "{code}: {error:?}");
        }
        // Queued arguments are capped too, and slow built-ins cannot outlast the deadline.
        let flood = "const a = 'x'.repeat(1e5); for (;;) api.saint.a.b({ a });";
        let started = Instant::now();
        let code = failed(flood, short).await.code;
        assert!(matches!(code, "cpu_limit_exceeded" | "execution_timeout"));
        assert!(started.elapsed() < Duration::from_secs(5));
        let deep = failed("const f = () => f() + 1; return f();", Limits::default()).await;
        assert_eq!(deep.code, "runtime_error", "{deep:?}");

        let error = failed("return await new Promise(() => {});", Limits::default()).await;
        assert_eq!(error.code, "deadlocked_promise");
        let few = Limits {
            max_rpc_calls: 5,
            ..Limits::default()
        };
        let calls = "return await Promise.all(Array.from({ length: 12 }, (_, idx) => api.saint.threads.ping({ idx })));";
        let error = failed(calls, few).await;
        assert_eq!(error.code, "rpc_budget_exceeded");
        assert!(error.message.contains("queued 12 API calls"));

        let error = failed("const a = 1;\nconst b: = a;", Limits::default()).await;
        assert_eq!(error.code, "code_invalid");
        assert!(
            error.message.ends_with("at line 2: const b: = a;"),
            "{error:?}"
        );
        // Nesting that would overflow a normal thread fails without taking the server down. A slow
        // computer needs more than the usual two seconds to read that far.
        let patient = Limits {
            cpu_slice_ms: 60_000,
            timeout_ms: 60_000,
            ..Limits::default()
        };
        let error = failed(&"[".repeat(MAX_CODE_BYTES), patient).await;
        assert_eq!(error.code, "code_invalid", "{error:?}");
        let error = failed(&" ".repeat(MAX_CODE_BYTES + 1), Limits::default()).await;
        assert_eq!(error.code, "code_too_large");
    }
}
