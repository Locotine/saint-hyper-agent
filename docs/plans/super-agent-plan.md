# Plan: Super Hub (phương án A) cho Saint

## Context

Mục tiêu: học cách DeepSeek làm "super agent" (dsh-superagent-prototype) để Hub của Saint tự nhận việc từ GitHub và GitLab. Người được phép @/gọi agent trên issue hoặc PR/MR thì Hub mở task, worker làm trong worktree riêng rồi trả lời ngay tại issue/PR. Người dùng chỉ phải để ý khi thật sự cần.

Đã chốt với user:

- Chọn phương án A, chia giai đoạn.
- Source: cả GitHub và GitLab.
- Được phép thay đổi UI.
- Ship thẳng lên **Stable**, không cho vào `BETA_ONLY_FEATURES`. Công tắc thật là cấu hình của từng Hub: Source mặc định tắt, accept mode mặc định `observe`.

**Phát hiện quan trọng khi dò code:** Rust server chưa có các tool gateway mà playbook của Hub nói tới (`saint_create_thread(s)`, `saint_send_message`, `saint_hub_list_work`, `saint_wait_for_threads`, `saint_project_remember`; xem `harness_policy.rs:5-7`). Rust cũng chưa có chỗ nào ghi `assigned_thread_id`, `work_items` hay `managed_workers`, và các event `worker.*` chưa được phát. Vì vậy phải làm **P0 (gateway)** trước, vì mọi giai đoạn sau đều dựa vào nó.

## Ánh xạ khái niệm DeepSeek sang Saint

| DeepSeek                     | Saint                                                                    |
| ---------------------------- | ------------------------------------------------------------------------ |
| Main Session (orchestrator)  | Coordinator thread của Hub                                               |
| Executor Session + thư mục   | Worker thread + worktree (đã có, qua `createDetachedWorktree`)           |
| Ticket / Assignment          | `project_agent_tasks` + `work_items` / `managed_workers`                 |
| Source / Trigger / Thread    | Bảng mới `hub_source_*` (poller), trong đó một issue/PR/MR là một thread |
| Policy / Mandate / Eval gate | Bảng mới `hub_policies`, `hub_mandates`; gate là code Rust tất định      |
| Subscription                 | Bảng mới `hub_subscriptions` (task ↔ issue/PR)                           |
| Report / Attention           | Cột và bảng mới, cùng tool `saint_hub_report`                            |
| Outbox / Channel             | Bảng mới `hub_outbox`, gửi qua `gh` / `glab api`                         |

---

## P0: Rust Hub gateway

Mục tiêu: coordinator và worker gọi được tool thật.

- Thêm module mới `crates/saint-server/src/hub_gateway_mcp.rs`, mount cạnh `fast_tools_mcp.rs` (route kiểu `/mcp/hub`, token theo thread).
  - Tool của coordinator: `saint_create_threads`, `saint_send_message`, `saint_hub_list_work`, `saint_wait_for_threads`, `saint_project_remember`.
  - Tool của worker: `saint_hub_report` (P1).
  - Schema lấy từ `packages/contracts/src/agentGateway.ts`; text playbook trong `project_agent_playbook.rs` giữ nguyên.
- `saint_create_threads` cần:
  - Tạo worker thread (dùng lại `apply_thread_create` trong `rpc/orchestration.rs`) và worktree (dùng lại logic `createDetachedWorktree` trong `rpc/projects_and_git.rs`).
  - Ghi `work_items`, `work_requests` (idempotent), `managed_workers` và `project_agent_tasks.assigned_thread_id`.
  - Tuân giới hạn worker song song của Hub.
- Hàm ghi mới trong `repo_project_agent.rs` (hiện chỉ có hàm đọc): `insert_work_item`, `update_work_item_state`, `upsert_managed_worker`, `assign_task_thread`.
- Phát event `worker.completed`, `worker.error`, `worker.needs-you` từ `provider_runtime.rs` khi turn settle, để `project_agent_wake.rs` (`WORKER_WAKE_EVENT_TYPES`) thực sự đánh thức coordinator.
- Đăng ký gateway vào MCP config của provider cho thread trong Hub (Claude/Codex), xem `harness_policy.rs` và `external_mcp_bridge.rs`. Cập nhật lại comment "no gateway" cho đúng.

## P1: Report và Attention có cấu trúc, cùng Inbox "Cần bạn"

- Tool `saint_hub_report`, với input:
  - `state`: progress | waiting | ready | blocked | failed | dropped.
  - `summary`.
  - `prUrl?`.
  - `attention?`: một câu hỏi cấu trúc `{question, options[]}`.
- Thêm cột vào `managed_workers`, theo danh sách ALTER trong `crates/saint-sqlite/src/lib.rs::run_migrations()`: `report_state`, `report_summary`, `report_at`, `pr_url`.
- Thêm bảng `project_agent_attention` vào `schema.sql`, theo thứ tự alphabet, `CREATE TABLE IF NOT EXISTS`.
- Stage của task tính theo thứ tự ưu tiên như DeepSeek: undelivered → answer → review(ready) → blocked/failed → queued → idle → working.
- RPC mới:
  - `projectAgent.listAttention`.
  - `projectAgent.answerAttention`: câu trả lời gửi vào worker dưới dạng message, rồi xoá attention.
  - Contracts thêm vào `projectAgent.ts`, `ws.ts`, `rpc.ts`; quyền truy cập trong `client_access.rs`.
- Web (đã được duyệt):
  - Thêm kind `hub-attention` đứng đầu `NEEDS_YOU_ORDER` trong `components/inbox/inbox.logic.ts`.
  - Render trong `InboxTaskList.tsx` với nút trả lời nhanh.
  - `HubWorkItemCard.tsx` hiện stage và report; dùng lại `TaskProgressSteps`.
  - Chữ dùng token `text-ui*`; hiệu ứng dùng `disclosureMotion.ts`.
- Prompt: thêm vào playbook phần cho worker: "báo cáo qua `saint_hub_report`, im lặng khi đang làm, mỗi lần chỉ hỏi một câu". Đây là phần nối thêm có version, không sửa đoạn text TS cũ.

## P2: Source GitHub và GitLab, Policy và Gate, Outbox

- Module mới:
  - `crates/saint-server/src/hub_sources/mod.rs`.
  - `github.rs`: dùng `gh api`, chạy qua `no_window_tokio_cmd` giống `pr_auto_fix.rs`.
  - `gitlab.rs`: dùng `glab api` với auth riêng của glab; nếu chưa đăng nhập thì Source báo "cần đăng nhập" như một attention, không chạy ngầm khi thiếu auth.
- `spawn_hub_source_poller` chạy trong `main.rs`, cạnh `spawn_pr_auto_fix_watcher`.
  - Poll mỗi 60 giây, có backoff khi lỗi hoặc bị rate limit.
  - Mỗi Source có cursor riêng, nên khởi động lại không replay.
- Nội dung nghe:
  - Issue và PR/MR mới.
  - Comment, gồm cả review comment, trên repo đã gắn với Hub.
  - CI trên PR/MR mà task đang theo dõi.
- Bảng mới trong `schema.sql`:
  - `hub_sources`: hub, kind, repo, enabled, receive_all, cursor, health.
  - `hub_triggers`: id ngoài là unique để idempotent; thread_key `repo#num`; actor; is_bot; addressed; body; disposition.
  - `hub_policies`: hub, version, accept_mode `off|observe|auto`, allowlist theo Source, bot list, admission table, rules.
  - `hub_mandates`: task, policy_version, strength `explicit|inferred`, basis, actor, source scope. Không sửa sau khi tạo.
  - `hub_outbox`: task, channel, body, status, attempts.
- **Nhận diện việc "gọi agent":** `gh`/`glab` đăng nhập bằng tài khoản của chính user, nên agent không có bot account riêng. Do đó:
  - Trigger là một cụm từ cấu hình được, mặc định `@saint`, hoặc một label như `saint`.
  - Mọi reply của agent gắn marker ẩn `<!-- saint-hub:{task} -->`, và Source bỏ qua mọi comment có marker này, để không tự kích hoạt lại chính mình.
- **Gate:** hàm thuần trong Rust, có unit test.
  - Người trong allowlist gọi agent thì là `explicit`.
  - Bot trong bot list, hoặc ô admission đặt là inferred, thì là `inferred`.
  - Còn lại thì `ignore`.
  - Mode `observe` ghi lại "would accept" nhưng không làm gì. Mode `off` bỏ toàn bộ inferred.
- **Assessment** (chỉ cho inferred): coordinator nhận một "card" và tự quyết định. Tool mới `saint_hub_route` cho phép accept / attach / stop / ignore, mỗi quyết định ghi lại thành Decision.
  - Explicit được accept tất định: tạo task, Mandate và worker luôn, không cần chờ model.
- **Outbox:**
  - Ack ngắn khi nhận việc. Kết quả (PR) gửi khi report là `ready`, `blocked` hoặc `failed`.
  - Dùng lại đường comment sẵn có: `handle_github_issue_comment` / `handle_pull_request_comment` trong `rpc/projects_and_git.rs`. GitLab dùng `glab api .../notes`.
  - Retry có backoff; khi Source tắt thì giữ lại, khi repo bị gỡ khỏi Source thì bỏ.
- Hub settings: thêm section "Nguồn & quyền" vào `GroupSettingsDialog.tsx` (repo, cụm từ gọi agent, allowlist, accept mode, bot list), cùng RPC `projectAgent.getSources/setSources/getPolicy/setPolicy`.

## P3: Subscription, follow-up, resume, stop

- Thêm bảng `hub_subscriptions` (task ↔ thread_key).
- Comment mới trên issue/PR của task đi thẳng vào worker qua `saint_send_message`, không qua gate.
- Task đã xong mà có người comment thì resume, sau khi kiểm tra lại Mandate với policy hiện tại.
- Người nói "stop" thì đi qua gate và coordinator quyết định. Nút Stop trên UI là lệnh trực tiếp.
- Đổi policy làm tăng version, gửi thông báo cho task đang chạy, nhưng không huỷ chúng.
- Worker có tool `saint_hub_handback` để trả lại message nằm ngoài scope.

## P4: Rule chủ động và review quyết định

- Thêm rule kiểu "tự sửa issue có label X" vào policy.
- Màn review các Decision "would accept" ở mode observe, có nút chuyển sang `auto`.
- Thêm health entry cho Source vào runtime monitor.

---

## Ràng buộc

- Stable: thêm hằng `SUPER_HUB_FEATURE` cho nhất quán nhưng **không** đưa vào `BETA_ONLY_FEATURES`.
- Migration chỉ thêm (schema.sql và ALTER list); không đụng `legacy.sql`.
- Không có handler stub. Method chưa hỗ trợ thì trả lỗi rõ ràng.
- Nội dung từ issue/comment là dữ liệu không tin cậy: chỉ đưa vào prompt như context có trích dẫn, không được cấp quyền. Quyền chỉ đến từ Mandate.
- Không log token. Không thêm nơi lưu token mới: dùng auth của `gh` và `glab`.
- Rustfmt chỉ chạy trên file mới hoặc file đã sửa, không chạy `cargo fmt --all`. Không commit khi user chưa yêu cầu.
- Mỗi giai đoạn là một batch review riêng (P0 → P1 → P2 → P3 → P4).

## Kiểm tra

- Unit test Rust:
  - Gate và strength, theo bảng trong 002-authorization.
  - Dedupe trigger và cursor.
  - Lọc marker.
  - Revalidate Mandate.
  - Thứ tự ưu tiên stage.
  - Outbox retry.
  - `run_migrations()` chạy 2 lần vẫn idempotent.
- Integration (`bun run test:rust:e2e`): Hub gateway tạo worker thread, report, rồi đánh thức coordinator.
- Vitest: `inbox.logic` (kind mới), thẻ attention, dialog Sources.
- Bộ chạy cuối: `bun run fmt:check`, `lint`, `lint:rust`, `typecheck`, `test:rust`, `bun run test`, `migrations:check`.
- Live (cần user cho phép, trên repo test riêng):
  - Instance Saint cô lập (home và port riêng).
  - Bật Source trên một repo GitHub test, comment `@saint …`, kiểm tra ack → task → PR → reply.
  - Lặp lại với một project GitLab test.
  - Bật observe mode và xác nhận không có hành động nào.
- Conformance script không bị hồi quy.
