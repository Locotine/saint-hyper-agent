# Roadmap chuyển Saint Server từ TypeScript sang Rust

Cập nhật ngày 22/12/2026. Mục tiêu là Rust hỗ trợ toàn bộ hành vi TypeScript mà ứng dụng cần, giữ các tính năng Rust đã có và tuân thủ [hợp đồng hiện tại](../../packages/contracts/src/rpc.ts). Tham chiếu TypeScript là checkout `5061638e784b2e0ffceea2946bc30e7baaf32e84`, ngay trước khi xoá `apps/server`.

**Phần chạy trên Linux đã xong; còn Windows đóng gói và macOS.** Hai môi trường đó cần máy thật: W17, W19 và W33. Bộ đối chiếu 344 ca chỉ đo phản hồi RPC trong môi trường cô lập, nên các luồng người dùng được kiểm riêng bằng app thật (xem [Chạy thật như người dùng](#chạy-thật-như-người-dùng-ngày-22122026)). Mục [Danh sách công việc](#danh-sách-công-việc) là toàn bộ việc còn lại; đánh dấu `[x]` khi đạt tiêu chí xong và ghi bằng chứng.

## Trạng thái hiện tại

| Hạng mục                                       |           TypeScript |               Rust | Ghi chú                                 |
| ---------------------------------------------- | -------------------: | -----------------: | --------------------------------------- |
| Dòng code server (không tính test)             |             ~300.000 |            ~96.000 | `apps/server/src` so với `crates/*/src` |
| RPC trong hợp đồng                             |                  278 |                278 | Tất cả có ca đối chiếu                  |
| Ca đối chiếu khớp hoàn toàn (344 ca)           |                    – |            **228** | Gồm 25 ca cùng một lỗi                  |
| Agent gateway (`apps/server/src/agentGateway`) | 65 tệp, ~30.000 dòng | đủ, trừ `device_*` | Còn `device_*`, chỉ có trên macOS (W33) |

## Danh sách công việc

Ưu tiên: **P0** sai hành vi hoặc an toàn, **P1** tính năng thiếu mà ứng dụng dùng, **P2** độ phủ và đối chiếu, **P3** xác minh môi trường thật. Mỗi việc ghi phạm vi, tệp liên quan và tiêu chí xong. Tệp TypeScript nằm dưới `apps/server/src` của checkout tham chiếu.

### P0. Sai hành vi hoặc an toàn

- [x] **W1. Automation chạy trong worktree riêng.** Xong ngày 21/12/2026. Mỗi lượt có thread riêng (`standalone`, `heartbeat` tạo mới) được cấp worktree tạm `saint/<8 ký tự>` từ HEAD của project, mang theo thay đổi chưa commit. Setup script `runOnWorktreeCreate` chạy trong worktree, giới hạn 10 phút. Chỉ chạy thẳng tại checkout khi có `acknowledgedRisks: ["local-checkout"]`. Worktree chưa gắn thread bị gỡ cùng branch tạm khi huỷ, setup lỗi hoặc tạo thread lỗi.
  - Rust: `rpc/features/automation_environment.rs` (`resolve`, `cleanup`, `run_setup_script`). Phần tạo worktree tách thành `projects_and_git::create_detached_worktree_sync`, dùng chung với `git.createDetachedWorktree`. Lệnh shell dùng lại `flow_gate::gate_command`.
  - Bằng chứng: test `automation_environment_matches_typescript_for_each_worktree_mode` (`worktree`/`auto` ngoài repo, `auto` có và không có xác nhận, huỷ trước worktree, dọn branch), `automation_runs_get_their_own_worktree_and_need_consent_for_the_checkout` (`thread.created` có `envMode: "worktree"`, `associatedWorktree*`, thay đổi chưa commit được mang sang, `local` thiếu xác nhận bị từ chối, setup lỗi không để lại worktree), cùng ba test đơn vị trong module.
  - Khác TypeScript: lỗi Git trả nguyên văn thông báo của git sau tiền tố `Failed to create automation worktree:`, còn TypeScript đi qua `detailedErrorMessage`.

- [x] **W22. Git shim lồng nhau khi máy chưa cài `glab`.** Gốc lỗi đã rõ, bản Rust có test và đã kiểm tra qua SSH thật (22/12/2026).
  - Gốc lỗi, ở TypeScript: shim được cài khi máy có `gitlab-login` (không xét `glab`), và lần nào cũng ghi thêm wrapper `glab`. Thiếu `glab` thật thì `findRealBinary` trong `git-shim.mjs` trả về tên trần `"glab"`. `spawnSync` tra lại PATH, gặp chính wrapper của nó ở đầu PATH, và tự sinh tiến trình mới mãi không dừng.
  - Tái hiện ngày 21/12/2026: chạy `GitLabLoginSessionStore.ensureShimReady()` của bản TS tham chiếu (`5061638e7`) với `gitlab-login` giả trên máy không có `glab`. Lệnh `glab --version` sinh 61 tiến trình lồng nhau trong 3 giây cho tới khi chạm giới hạn luồng, bun crash, lệnh thoát 124 do timeout.
  - Rust (`crates/saint-server/src/gitlab_auth.rs`) không lặp:
    - wrapper bỏ qua mọi thư mục `saint-gitlab-git-shim-*`, thư mục có `git-shim.mjs` và đường dẫn trỏ ngược về chính nó;
    - thiếu binary thật thì in `glab: command not found` và thoát 127;
    - chặn `exec` cùng PID (126) và giới hạn 8 tầng;
    - `shim_path` gỡ các thư mục shim kế thừa khỏi PATH của tiến trình con.
  - Test `glab_without_a_real_binary_fails_fast_instead_of_nesting` dựng bốn cách sắp PATH (shim Rust đứng trước thư mục shim TS cũ, server TS chạy dưới Saint đứng trước shim Rust, shim kiểu mise/asdf đứng trước hoặc sau). Cả bốn trả 127 ngay, shim Rust chạy tối đa 2 lần, và mọi script giả có cầu chì 20 lần gọi. Khi tạm đổi wrapper sang fallback kiểu TS, test fail.
  - Test chập chờn `shim_skips_inherited_runners_and_aliases` là lỗi riêng của test: `ETXTBSY` khi một test khác fork đúng lúc script vừa ghi xong. Đã sửa bằng `output_of`, thử lại khi gặp `ETXTBSY`. Chạy cả bộ saint-server 3 lần liền: 255/255 mỗi lần.
  - Đã kiểm tra trong terminal Saint của một máy SSH có `gitlab-login` mà không có `glab`: lệnh đi qua shim, in `glab: command not found`, thoát 127 sau 0,01 giây, không còn tiến trình `glab` nào. Nếu admin vẫn gặp lỗi, cần biết họ dùng bản app nào: các bản còn server TypeScript vẫn mang lỗi này.

### P1. Tính năng còn thiếu

- [x] **W2. Agent gateway.** Nhóm tool MCP `saint_*` mà agent dùng để điều khiển Saint. Rust có overview, danh sách project, đọc và tìm code, patch, ghi tệp, batch, kiểm tra cú pháp. Các nhóm (`device_*` tách sang W33):
  - [x] W2.1 Automation: `saint_create_automation`, `saint_list_automations`, `saint_view_automation`, `saint_update_automation`, `saint_cancel_automation`, `saint_report_automation_result`, `saint_update_automation_memory` (`automationTools.ts`, `automationAuthoringGuidance.ts`).
    - Bằng chứng: `crates/saint-server/src/agent_gateway/` (định nghĩa tool lấy nguyên từ TypeScript trong `automation_tools.json`, kiểm tra capability và lượt đang chạy, tìm run của lượt gọi theo turn hoặc message, quyền điều khiển thread kể cả hub, `target.rs` kiểm tra provider/model với catalog thật). Endpoint `/api/mcp/fast-tools` liệt kê và gọi các tool này khi token được cấp cho một lượt provider. Kết quả run thành công giữ quyết định đã báo cáo (`succeeded_run_result`). Activity đề xuất được ghi khi tạo và ghi lại khi chấp nhận hoặc bỏ qua (`automation.resolveProposal`). Test: `an_agent_manages_its_automation_and_its_run_reports_back`, `a_succeeded_run_keeps_its_report_and_only_loops_stay_quiet`.
    - Còn lệch, theo dõi ở việc khác: tên MCP server là `saint-fast-tools`, TypeScript là `saint` (W2.8); chưa chạy thử với một lượt provider thật.
  - [x] W2.2 Flow: `flowTools.ts` (gồm `saint_flow_done` mà prompt của node Flow đang yêu cầu gọi).
    - Bằng chứng: `crates/saint-server/src/agent_gateway/flow_tools.rs` phục vụ `saint_flow_templates`, `saint_flow_start`, `saint_flow_status`, `saint_flow_done`, `saint_fork_continue` với định nghĩa lấy nguyên từ TypeScript (`flow_tools.json`). Flow do agent khởi động lưu `startedBy`, `capabilityCeiling`, `nestingDepth`; giới hạn lồng 2 cấp; ceiling áp cho thread của step và mọi thread tạo từ nó (đọc từ DB nên còn sau khi khởi động lại). Handoff lưu vào node và ledger (`handoff.submitted`). Fork & Continue ngoài flow tạo thread `fc-…` (`creationSource: fork_continue`). Test: `an_agent_runs_nested_flows_hands_off_and_forks_like_typescript`, `handoffs_are_trimmed_defaulted_and_bounded_like_typescript`.
    - Còn lệch: lỗi handoff liệt kê từng trường theo cách của Rust, không phải văn bản `Cause.pretty` của Effect; chưa lọc flow theo `projectVisible` của server dùng chung (W2.8); snapshot Fork & Continue không có tóm tắt do model viết (Rust chưa có dịch vụ tạo văn bản cho việc này, như flow hiện có).
  - [x] W2.3 Project Agent và hub: `projectAgentTools.ts`, `hubWorkGateway.ts`, `hubWorkRouting.ts`, `hubWorkSource.ts`, `creationCoordinator.ts`, `creationUtils.ts`, `operationPlan.ts`, `followUpDispatchPolicy.ts`.
    - Xong: `saint_interrupt_thread`, `saint_set_thread_title`, `saint_set_thread_pull_request`, `saint_set_thread_archived`, `saint_set_thread_goal` (`thread_write_tools.rs`), định nghĩa trích từ `AgentGateway.ts`, đứng sau diagnostics như TypeScript. Dùng chung `assert_caller_may_drive_thread`; cwd theo `resolveThreadWorkspaceCwd`; PR qua `projects_and_git::resolve_pull_request`. Test: `an_agent_renames_archives_interrupts_and_sets_goals`, `the_workspace_cwd_follows_typescript`.
    - Xong retention worktree (`managed_worktrees.rs`, port `managedWorktrees.ts`):
      - Worktree của thread đã xoá, và worktree đã lưu trữ ngoài 15 cái lưu trữ gần nhất, được snapshot (diff với HEAD, tệp untracked/`.worktreeinclude`, `snapshot.json`; dựng trong `.tmp-XXXXXX` rồi đổi tên) rồi gỡ. Worktree bẩn, worktree còn chủ đang hoạt động và worktree không thread nào ghi nhận luôn được giữ. Branch tạm `saint/<8 hex>` được thu hồi bằng compare-and-delete. Snapshot hết hạn sau 30 ngày.
      - Chạy khi: `server.listWorktrees` (lỗi retention thì quét thường), sau `thread.archive` (gồm cả `saint_set_thread_archived`), sau `thread.delete`, 5 phút sau khi khởi động, rồi mỗi ngày.
      - `git.removeWorktree` dùng chung `remove_worktree`: đọc `isTemporaryWorktreeBranch` như TypeScript, `worktree prune`, `update-ref -d` theo HEAD đã thấy (trước đây Rust chạy `branch -D` cho mọi `saint/*`).
      - Lệch có chủ ý: snapshot nằm trong data home của app (`~/.saint/worktree-snapshots`) thay vì `~/worktree-snapshots`, để các bản cài có data home riêng không xoá snapshot của nhau. Snapshot TypeScript đã ghi ở `~/worktree-snapshots` không được Rust dọn. Một lượt retention mỗi lần thay cho khoá mutation git theo repo.
      - Test: `prune_snapshots_and_removes_old_worktrees_but_keeps_dirty_ones`, `classification_keeps_active_unowned_and_the_newest_archived`, `temporary_branches_match_typescript`, `snapshot_paths_match_typescript`.
    - Xong W2.3-A (`managed_worktrees::remove_worktree_for_rpc`): `git.removeWorktree` với `archiveCleanup` kiểm tra event `thread.archived` đúng sequence, thread vẫn lưu trữ đúng lúc đó, không có turn đang chạy, đường dẫn nằm trong thư mục worktree managed, có branch (không phải HEAD tách rời), không thread nào khác ghi nhận worktree, rồi đọc lại trạng thái lưu trữ. Gỡ lúc lưu trữ không bao giờ force, không thu hồi branch và giữ snapshot, chỉ dọn thư mục cha rỗng. Gỡ tay một worktree managed thì xoá cả snapshot của nó (`discardManagedWorktreeResidue`). Lời báo lỗi giống TypeScript. Projection nay ghi `archived_at` đúng thời điểm của event, vì trước đây hai giá trị lệch nhau vài micro giây. Test: `archive_cleanup_checks_the_archive_and_explicit_removal_drops_snapshots`.
      - Lệch: TypeScript đòi session `stopped`. Rust chạy một tiến trình provider cho mỗi turn, nên chỉ chặn khi turn đang chạy hoặc session `running`/`starting`. Bước đóng terminal mở trước lúc lưu trữ còn thiếu (xem W2.3-C), vì terminal của Rust không ghi thời điểm mở.
    - Xong một phần W2.3-C (`thread_lifecycle.rs`, port phần terminal của `ThreadDeletionReactor.ts`): khi lưu trữ, đóng terminal của thread và dock terminal mở trước lúc lưu trữ (bỏ qua nếu thread đã được khôi phục); khi xoá, đóng mọi terminal. Sau đó chạy retention worktree. `saint-terminal` nay ghi `last_opened_at` cho mỗi session (cập nhật khi mở lại) và có `close_sessions_opened_at_or_before`. Archive cleanup của `git.removeWorktree` cũng đóng terminal theo mốc đó trước khi gỡ. Test: `archive_closes_older_terminals_and_delete_closes_all`, `archive_cleanup_closes_only_sessions_opened_before_the_cutoff`.
      - Rust chạy phần dọn dẹp ngay sau event, không qua hàng đợi reactor. Session provider: Rust không giữ tiến trình giữa các turn, và `thread.delete` vốn đã huỷ turn đang chạy.
    - Xong bước đầu của W2.3-D: `stats.getProfileStats` theo `profileStats.ts` (`crates/saint-server/src/profile_stats.rs`). Trước đây Rust đếm provider và model theo lựa chọn hiện tại của thread cho mỗi prompt, luôn trả skill rỗng, gọi usage của provider để lấy quota, nuốt lỗi SQL thành số 0 và bỏ qua snapshot `profile_stats_deleted_prompts`/`turns`/`skills`/`threads` (DB chuyển từ TypeScript đã có các bảng này). Nay prompt, lượt (theo `thread.turn-start-requested` với lựa chọn lúc bắt đầu lượt), skill và agent (tham chiếu có cấu trúc cộng token `$`/`/` trong văn bản), dự án làm nhiều nhất và tổng thread đều cộng snapshot của thread đã purge. Top 8 model như TypeScript, quota luôn `unavailable` như TypeScript (web không đọc trường này), lỗi SQL trả lỗi RPC trừ trường hợp DB cũ thiếu cột. `unavailableProviders` của `stats.getProfileTokenStats` nay lấy provider từ cùng truy vấn lượt. Lệch nhỏ: thứ tự tên trùng số lượt dùng so sánh không phân biệt hoa thường thay cho `localeCompare` của ICU.
    - Xong W2.3-D purge thread đã xoá (`crates/saint-server/src/thread_purge.rs`, port `profileStatsArchive.ts` và phần purge của `ThreadDeletionReactor.ts`): sau `thread.delete` thủ công, Rust dừng lượt đang chạy, đóng terminal, thu hồi worktree khi hàng xoá mềm còn ghi đường dẫn, chờ fence (delivery `provider-command-reactor.v1` chưa giải quyết, `queued_turn_promotions` đang chờ, hoặc lượt Rust còn chạy; 20 lần × 100 ms), rồi trong một transaction ghi snapshot `profile_stats_deleted_*` (prompt, lượt theo lựa chọn lúc bắt đầu, skill, token theo đúng truy vấn delta của profile) và xoá cứng mọi hàng của thread như TypeScript (event, message, activity, turn, session, diff blob, runtime, import history, delivery đã xong, operation gateway đã kết thúc; operation đang chạy được che dữ liệu như `redactCreationPlanForPurgedCaller`; task MCP ngoài chuyển `failed`; run automation chưa xong chuyển `interrupted`). Ref checkpoint của thread (kể cả `turn-live`) bị xoá sau khi commit. Lệnh xoá có tiền tố `thread-retention:` không purge. Lượt quét sau khởi động 60 giây purge thread xoá mềm có event `thread.deleted` chứng minh xoá thủ công. Lệch có chủ ý: Rust không chờ event chưa được provider command reactor tiêu thụ vì Rust không có hàng đợi đó; delta token của snapshot tính trên toàn DB rồi lọc theo thread (TypeScript giới hạn truy vấn theo thread). Test: `the_sweep_purges_manual_deletes_and_keeps_the_profile`, `unresolved_deliveries_keep_the_thread`, `a_purged_callers_plan_keeps_only_recovery_fields`.
    - [x] W2.3-E Tách Computer khi thread bị lưu trữ hoặc xoá. Trình duyệt mà thread đã mở được đóng, công tắc và phép duyệt của nó bị xoá. Đã chạy thật cả hai: Chrome của driver tắt trong vài giây.
      - Lỗi tìm thấy khi làm: Rust lưu trữ thread mà không dừng lượt đang chạy, nên agent chạy ngầm. Nay lượt dừng, hàng đợi bị xoá và goal tạm dừng như TypeScript. Test: `archive_cascades_to_subagents_restore_brings_them_back_and_delete_checks_the_thread`.
      - Phần thiết bị iOS của `DeviceManager.handleThreadRemoved` đi cùng W33.
    - Xong W2.3-B (`thread_retention.rs`, port `threadRetention.ts` và `@saint/shared/threadRetention`): 5 phút sau khi khởi động rồi mỗi ngày, lưu trữ thread không dùng quá 7 ngày (lấy mốc mới nhất trong `latestUserMessageAt`, `updatedAt`, `createdAt`). Bỏ qua thread ghim, đang hoãn, đang bận, hoặc là thread mà một automation đang bật tiếp tục. Chỉ lưu trữ gốc khi cả cây con đủ điều kiện. Lệnh mang tiền tố `thread-retention:`, mỗi lô 25 thread, có sự kiện lifecycle `maintenance` (started/progress/completed), và lượt chạy kết thúc bằng retention worktree. Rust coi thêm thread có turn đang chạy là bận. Test: `roots_qualify_only_with_their_whole_subtree`, `the_sweep_archives_inactive_threads_and_reports_progress`.
    - Xong `thread.archive`/`thread.unarchive` theo decider (`rpc/orchestration/thread_archive.rs`): lưu trữ kéo theo cây subagent còn hoạt động, khôi phục mang lại phần đã lưu trữ của cây, thread được lệnh đi cuối để receipt ghi event của nó. Lưu trữ xoá review cache Claude đang chờ (`thread.claude-cache-set` với review null) và xoá hẹn hoãn. Lưu trữ thread đã lưu trữ, hoặc khôi phục thread chưa lưu trữ, trả lỗi invariant như TypeScript (trước đây Rust chấp nhận). Test: `archive_cascades_to_subagents_and_restore_brings_them_back`.
    - Xong kiểm tra `thread.delete` theo decider: xoá thread không tồn tại hoặc đã xoá trả lỗi invariant như TypeScript (trước đây Rust vẫn ghi `thread.deleted`), và review cache Claude đang chờ được xoá bằng `thread.claude-cache-set` trước `thread.deleted`. Không có kiểm tra "checkpoint revert đang chạy" vì Rust revert ngay trong lệnh dispatch, không ghi activity `checkpoint.revert.started`.
    - Xong: resolver đầy đủ (`agent_gateway/target.rs`) theo `targetResolver.ts`: availability theo `loadProviderAvailabilities`, catalog, kiểm tra option khi có và khi không có catalog, effort qua `validateModelSelectionEffort` với capability tĩnh (`model_capabilities.rs`, dữ liệu `model_capabilities.json` sinh từ `@saint/contracts`) ghép descriptor, guidance `targetConstruction`. `deriveProviderInstances` port sang `provider_instances.rs` (gồm tài khoản Codex cũ, `codexAccountInstanceId`). `saint_capabilities` đứng thứ hai sau `saint_context` như TypeScript. Automation dùng chung resolver nên nay cũng kiểm tra option và effort. Test so với vector sinh từ TypeScript: `capabilities_and_effort_rules_match_typescript` (130 model), `options_are_checked_like_typescript`, `codex_account_ids_match_typescript`, `instances_merge_built_ins_accounts_and_explicit_entries`, `capabilities_and_targets_follow_live_provider_state`.
    - Lệch nhỏ còn lại: serde_json sắp xếp khoá, nên instance khai báo trong `providerInstances` theo thứ tự chữ cái thay vì thứ tự trong file settings, và khi một target có nhiều option sai thì lỗi báo về option đứng đầu theo chữ cái.
    - Xong creation saga: `saint_create_threads`, `saint_create_thread` (`agent_gateway/create_threads.rs`, định nghĩa trích từ TypeScript trong `create_thread_tools.json`, đứng giữa diagnostics và thread writes như `AgentGateway.ts`). Decode `SaintCreateThreadsInput`/`ModelSelection` như Effect (`creation_input.rs`, 82 vector sinh từ TypeScript gồm lỗi, `canonicalJson`, `stableGatewayDigest`, id tất định, `promptTitleFallback`). Kho thao tác bền `saint-sqlite/src/repo_agent_gateway.rs` (reserve, dispatching, CAS kế hoạch, completed + `agent_gateway_completions`, compensating, failed). Chứng nhận sở hữu worktree `worktree_ownership.rs` (marker, verify, xoá nhánh khi chưa đổi, fetch PR `#N`/URL). Saga chạy trong `tokio::spawn` với khoá theo lượt gọi: kiểm tra lượt còn chạy, `host_busy` (`spawn_refusal`: bộ nhớ nguy cấp hoặc đủ ghế), replay/`creation_plan_locked`/`idempotency_conflict`, môi trường và runtime mode không vượt quyền người gọi, worktree tạo theo đường dẫn và nhánh `saint/…` tất định, chạy setup script, ghi ownership vào kế hoạch trước khi dispatch, `thread.create` + `thread.turn.start`, recap `saint.threads.created`. Lỗi sau khi claim thì xoá thread đã tạo và gỡ worktree (chỉ khi chứng nhận còn đúng). Khôi phục khi khởi động (`startupRecovery.ts`) chạy trong `spawn_automation_scheduler`. Test: `an_agent_creates_replays_and_compensates_threads`, `the_single_form_returns_its_thread_and_inputs_are_checked`, `a_restart_settles_interrupted_operations`, `pull_request_selectors_follow_typescript`, `creation_plans_decode_like_typescript`, `digests_and_titles_match_typescript`, các test của `repo_agent_gateway` và `worktree_ownership`.
    - Còn lệch của saga: chưa có khoá mutation git theo repo (`withMutation`); `plan_json` sau khi ghi ownership có khoá theo chữ cái; `copy_working_tree_changes` của Rust khác TypeScript (patch, tệp untracked, `.worktreeinclude`); xoá thread trong Rust chưa đặt `caller_purged_at`.
    - Xong giao completion: `agent_gateway/completion_delivery.rs` port `completionDelivery.ts` (mỗi giây đọc lại outbox; kết quả đóng băng theo thứ tự khoá của `JSON.stringify`; activity `saint.task.completed` trên thread tạo ra với `requireUnarchived`, hoặc `saint.task.delivery-unavailable` trên thread con khi thread tạo đã lưu trữ hay bị xoá). Kho `completionRepository.ts` trong `repo_agent_gateway.rs`. Tin nhắn kế tiếp của người dùng tới thread tạo (không phải steer, agent, automation hay lệnh `/`) mang các kết quả đã giao vào input provider, tối đa 16.000 ký tự, đúng một lần (`claimContext`). Test: `a_finished_child_is_reported_once_and_feeds_the_next_message`, `errors_are_cut_in_utf16_units`, `delivered_results_feed_one_send_until_it_settles`.
    - Còn lệch của completion: Rust không ghi `provider_runtime_events` (W8) nên `hasCompletedRun` dựa vào projection khi thread con không có sự kiện runtime nào; Rust khởi động hoặc xếp hàng lượt provider ngay trong lệnh nên kết quả được tính là đã dùng khi gửi, TypeScript chỉ tính khi provider nhận và trả lại khi provider từ chối; lượt xếp hàng lấy kết quả lúc xếp hàng thay vì lúc gửi.
    - Xong hàng đợi Hub (C1–C2): kho `saint-sqlite/src/repo_hub_work.rs` (submit đóng băng scope, `claimNext` theo sức chứa SQL, `reserveWorker`, `save` theo revision, `countRunningWorkers`, `recordManagedWorkerThreads`). `agent_gateway/hub_work.rs`: ba tool `saint_hub_list_work`, `saint_hub_update_progress`, `saint_hub_cancel_work` (định nghĩa trong `hub_work_tools.json`, đứng cuối như TypeScript); coordinator gọi `saint_create_threads` thì thành Hub work (`resolveHubWorkSource` chỉ nhận tin nhắn người thật, `normalizeHubTaskKey`, digest định danh và fingerprint, replay/conflict theo task key, giới hạn mỗi lượt, môi trường mặc định worktree cho repo); vòng quét mỗi giây (`spawn_hub_work_queue`, sau khôi phục saga) đối chiếu `queueReason`, vòng đời worker (`resolveHubWorkLifecycle`), khởi động item qua saga với ngữ cảnh `hub-work` (`CreationContext::HubWork`: `assertWorkAuthority`, runtime mode kế thừa, `sourceTurnId` của lượt giao việc, không báo completion). Saga ghi managed worker, task + attempt khi có goal đang chạy, activity và gắn worker trong cùng giao dịch hoàn tất (`complete_gateway_operation_with`). `authorizeManagedGoalCreation` và `assertCallerMayCreateThreadInProject` (danh sách project được phép). `delegated_attachments.rs` port `cloneDelegatedAttachments` (bản sao `att_v2_` tất định theo dispatch, kiểm tra kích thước và hash). Test: `coordinator_creations_queue_and_start_managed_workers`, `worker_lifecycle_follows_typescript`, `coordinators_and_workers_read_cancel_and_report_hub_work`, `hub_progress_decodes_like_typescript` (18 vector), `copies_are_staged_once_per_dispatch`, test của `repo_hub_work`.
    - Còn lệch của Hub work: lượt đang chờ lấy từ hàng đợi trong bộ nhớ `turn_runtime` thay cho bảng `queued_turn_promotions`; task tạo cho worker không lưu receipt `createTask`.
    - Xong C3: `saint_send_message` (`thread_write_tools.rs`, đứng sau `saint_create_thread` như TypeScript): chế độ `queue`/`steer` chuyển nguyên cho orchestration; follow-up của coordinator mang tin nhắn gốc của người thật, id tất định theo digest nên gửi lại thì `replayed`, sao tệp đính kèm, chiếm slot worker trước khi dispatch (`admitFollowup`), trả slot khi dispatch lỗi (`releaseFailedFollowup`), và khôi phục admission dở khi khởi động (`recoverFollowupAdmissions`, chạy trước vòng quét). Test: phần follow-up trong `coordinator_creations_queue_and_start_managed_workers`, `an_agent_renames_archives_interrupts_and_sets_goals`.
    - Lệch của C3: Rust coi lệnh trùng `commandId` đã được chấp nhận là replay thành công, nên không cần nhánh `OrchestrationCommandIdentityCollisionError` của TypeScript (dispatch lại với `acceptedAt` của receipt).
    - Xong C4a: đủ các loại principal của `resolvePrincipalForThread` (coordinator, worker, group member theo project Hub hoặc thread index, unmanaged kèm project của nó); thành viên Hub đọc được Hub work như TypeScript. Test: phần `member` trong `coordinators_and_workers_read_cancel_and_report_hub_work`.
    - Xong C4b–C4h: đủ 12 tool `projectAgentTools.ts`, đứng trước các tool Hub (gateway nay phục vụ 54 tool). Input decode theo schema contract (`project_agent_input.rs`, 70 vector TypeScript). Phần dịch vụ theo principal nằm ở `project_agent_documents.rs` (tài liệu, memory, báo cáo, context packet) và `project_agent.rs` (`link_project_into_group`, `library_list`, `library_add`). Test: `principals_read_and_write_hub_documents_like_typescript`, `hub_threads_remember_report_and_link_like_typescript`, `hub_threads_add_workspace_files_to_the_library`.
      - RPC `projectAgent.readDocument`/`writeDocument` của người dùng nay đi qua cùng lớp đó: kiểm tra Hub, chuẩn hóa đường dẫn, phát hiện bản Markdown đổi ngoài Saint (`diskHash`, `conflictPending`, `importExternal`), chỉ mục `MEMORY.md` cho `memory/notes/`. RPC `projectAgent.linkProject` kiểm tra Hub và repo thường như TypeScript.
      - Lệch có chủ ý: đường dẫn tài liệu sai trả lỗi miền (TypeScript ném defect); `listGroupThreads` lấy task theo `findTaskByAssignedThread` thay vì task cuối trong `listTasks` khi một thread có nhiều task; push Library chạy nền bằng `tokio::spawn`.
      - Xong một phần C4i (`project_agent_worker_monitor.rs`, gọi từ reactor wake): event settle của worker được theo dõi ghi lại `inbox/<thread>/report.md` (activity `document-written`, evidence `reported` cho task), worker được quản lý đăng một dòng `saint.worker.settled`/`saint.worker.stuck`/`saint.worker.needs-you` vào thread coordinator (id tất định, Hub tạm dừng hoặc lưu trữ thì không đăng), cập nhật hàng worker bằng compare-and-set (`saveManagedWorkerMonitor`), và khi cả batch (kể cả work item cùng scope của Hub) đã kết thúc thì đăng một dòng roll-up `saint.workers.settled`. `thread.turn-start-requested` ghi ai sở hữu turn (`recordWorkerTurnRequest`); lượt xếp hàng khi được đẩy lên nay mang `dispatchOrigin` như TypeScript. Danh sách worker trong overview nay theo `created_at ASC` như TypeScript (trước là DESC). Test: `settled_workers_report_post_rows_and_roll_up_their_batch`, `rows_and_rollups_read_like_typescript`, `settlement_reports_classify_and_truncate_like_typescript`.
      - Xong C4i-2: mốc hoạt động runtime. Rust không có luồng event runtime riêng, nên reactor wake đọc các domain event không có `commandId` (`thread.message-sent` của assistant, `thread.activity-appended` cho tool, reasoning, vòng đời turn, yêu cầu): ghi `lastActivityAt` tối đa mỗi 15 giây mỗi thread, `lastProgressAt` khi event tạo ra việc thật, và bảng `projection_thread_active_tools` (tool bắt đầu, kết thúc, dọn khi turn mới bắt đầu, turn kết thúc hoặc session dừng). Id của tool lấy từ `toolUseId` (Claude), `toolCallId` (ACP) hoặc `id` (Codex). Test: `runtime_events_keep_activity_stamps_and_tools_in_flight`, `runtime_events_map_to_liveness_signals`.
      - Xong C4i-3: `inspectWorkerHealth` chạy mỗi 60 giây cạnh reactor wake: missing, session lỗi, disconnected (90 giây ân hạn; Rust coi thread là sống khi turn runtime đang giữ turn của nó), never-started, chờ quá 5 phút, im lặng 10 phút với thang phục hồi (nhắc qua steer, rồi ngắt và giao lại prompt, tối đa 2 lần, rồi "Waiting on you"), tool quá 45 phút. Mỗi bước được ghi vào hàng worker trước khi dispatch, dispatch lỗi thì hoàn lại; lệnh mang tiền tố `agent-recovery:`; turn do người dùng sở hữu không bao giờ bị nhắc, ngắt hay giao lại. Test: `the_health_loop_flags_silent_unstarted_and_missing_workers`. Chưa có test tự động cho nhánh dispatch nhắc và giao lại, vì nó khởi động một turn provider thật.
      - Không cần C4i-4 (`completedNonGitTurn`): TypeScript cần nhánh này vì `CheckpointReactor` không phát `thread.turn-diff-completed` cho turn ngoài Git. Mọi provider của Rust đều kết thúc trong `run_live_provider_turn`, và hàm này luôn phát event đó (ref `turn-N` khi không có Git). Vì vậy worker không có Git vẫn settle là `completed` qua đường settle thường.
      - Xong C4j (`schedule_digest` trong `project_agent.rs`): mỗi Hub có một bộ hẹn giờ debounce 60 giây; một lần lên lịch đến khi đang tạo digest sẽ xếp thêm một lượt chứ không bị bỏ. Được gọi sau khi gateway tạo worker, `excludeThread`, khi event Hub có hàng inbox mới hoặc report được ghi lại, sau lượt của coordinator, và sau khi dispatch hoặc khôi phục một continuation. Lượt theo lịch dùng chung phần tạo digest với RPC `refreshDigest` (`regenerate_digest`, cùng khóa theo Hub). Test: `scheduled_digests_debounce_a_burst_into_one_generation`.
  - [x] W2.4 Đọc và chẩn đoán thread: `threadReadTools.ts`, `threadSummary.ts`, `threadDiagnosticTools.ts`, `threadDiagnosticSummary.ts`, `diagnosticCursor.ts`, `diagnosticSanitizer.ts`.
    - Đã xong: `saint_context`, `saint_list_projects`, `saint_list_threads`, `saint_read_thread`, `saint_wait_for_threads` (`crates/saint-server/src/agent_gateway/thread_read_tools.rs`, định nghĩa lấy nguyên từ TypeScript). Độ dài và cắt văn bản tính theo đơn vị UTF-16 như JavaScript. Test: `an_agent_sees_its_context_projects_and_matching_threads`, `read_thread_pages_newest_first_and_reads_one_message_losslessly`, `wait_summaries_keep_2000_units_marker_included`.
    - Đã xong: `saint_read_thread_activity`, `saint_read_thread_events`, `saint_read_thread_runtime_events`, `saint_diagnose_thread` (`agent_gateway/diagnostic_tools.rs`). `saint_diagnose_thread` không có phát hiện `agent_gateway_write_authority_retired` vì Rust huỷ credential gateway khi turn kết thúc, nên không credential nào sống quá turn của nó. Cursor mã hoá base64url giữ high-water và gắn với bộ lọc, quét gộp tối đa 10.000 sự kiện, `globalAcceptedEventCap` 512 như TypeScript. Thứ tự tool theo `AgentGateway.ts` (đọc thread, chẩn đoán, automation, flow).
    - Sửa lệch: `server.readThreadDiagnostics` của Rust trước đây dùng cursor số, lọc `eventTypes` sau khi cắt trang, không gộp quét, không chặn high-water, không kiểm tra thread tồn tại và trả nguyên văn lỗi. Nay RPC gọi chung bộ đọc với gateway như `ownerThreadDiagnostics.ts`, `source` bắt buộc theo contract, mọi lỗi khác lỗi lệch option thành "Thread diagnostic request was refused.". Test: `read_thread_diagnostics_defaults_to_summary_and_validates_options`, `activity_pages_are_stable_filtered_and_redacted`, `runtime_pages_report_retention_and_filter_by_turn`, `fingerprints_and_cursors_match_typescript`, `diagnosis_reports_session_errors_incidents_and_retention`.
    - Đã xong: `saint_capabilities` (xem W2.3, resolver đầy đủ).
    - Lỗ hổng phát hiện: Rust không ghi `provider_runtime_events` (TypeScript ghi trong `ProviderRuntimeIngestion`/`ProviderService`, giữ 512 sự kiện được chấp nhận). Bộ đọc runtime trả coverage thật (`retainedForThread: 0`, `sourceComplete: false`) nhưng nguồn trống cho tới khi có bộ ghi (việc này thuộc W8).
    - `saint_context` trả `contextPressure` từ khi có `context_pressure.rs` (W2.8), và `provider_runtime_events` đã được ghi (W8).
  - [x] W2.5 Todo, Kanban, SAP, inline visual: `todoTools.ts`, `kanbanTools.ts`, `sapTools.ts`, `inlineVisualTools.ts`.
    - Đã xong: `saint_create_todo`, `saint_list_todos`, `saint_update_todo` (`agent_gateway/todo_tools.rs`), id từ `sha256(threadId + requestId)` như TypeScript, xem trước ghi chú 500 ký tự, tối đa 200 dòng.
    - Sửa lệch dịch vụ todo: Rust trước đây tạo trùng id thì lỗi SQL thay vì trả to-do đã lưu, không gắn `ownerClientId` và không lọc theo desktop trên server client-scoped, không chặn một chat làm hai to-do mở, không giữ `updatedAt` tăng dần, cập nhật không có kiểm tra lạc quan, `todo.list` sắp mới trước và nuốt lỗi thành danh sách rỗng, `todo.subscribe` đọc snapshot trước khi đăng ký và gửi sự kiện của desktop khác. Nay `todo_service.rs` port `TodoService.ts`/`applyTodoPatch`/schema `todo.ts` và RPC `todo.*` dùng chung với tool. Test: `create_is_idempotent_and_scoped`, `decoding_follows_the_contract`, `one_chat_works_on_one_open_todo`, `an_agent_adds_lists_and_edits_todos`.
    - Phạm vi client của gateway: như `CurrentClientScope`/`clientScopedSnapshotQuery.ts`, mỗi lần gọi tool chạy trong phạm vi của chủ project của thread gọi (khi `SAINT_CLIENT_SCOPED`); thread, project và snapshot của desktop khác coi như không tồn tại với `saint_list_projects`, `saint_list_threads`, `saint_read_thread`, `saint_wait_for_threads`, tool chẩn đoán, automation, flow và todo. Test: `another_desktops_projects_threads_and_todos_do_not_exist`.
    - Đã xong SAP: `saint_ask`, `saint_tell`, `saint_claim`, `saint_reply`, `saint_get` (`agent_gateway/sap_tools.rs`) trên `sap_bus.rs`, port của `SapBus.ts` và `sapResolver.ts`: Saint trả lời ngay các câu hỏi status/gate/handoff/ownership/budget từ bản ghi flow, chặn quá 6 hop và tin lặp lần thứ ba, CLAIM không dẫn handle là chưa xác minh, thư chờ gửi thành một lượt xếp hàng trên thread của bước và gửi tiếp khi bước khởi động. Trước đó Rust không có bên gửi SAP nào. Sửa lệch `sap.list`: thiếu `flowId` nay là lỗi thay vì danh sách rỗng, lỗi đọc không còn bị nuốt, bản ghi hỏng là lỗi thay vì `{}`, thứ tự `created_at, message_id` như TypeScript. Test: `flow_steps_ask_tell_claim_and_receive_mail`, `saint_answers_state_questions_like_typescript`, `a_mailbox_renders_every_message_as_a_glyph`.
    - Đã xong inline visual: `saint_show_visual` (`agent_gateway/inline_visual_tools.rs`, `inline_visual_spec.rs`). Spec được decode như Effect Schema của `inlineVisualSpec.ts` (cắt khoảng trắng, bỏ khoá lạ, khoá theo thứ tự schema, số in như JavaScript), nên `source`, `sha256` và `visualId` trùng với TypeScript; lỗi decode trùng văn bản và đường dẫn của Effect, đã so với bản tham chiếu cho từng loại lỗi. Có kiểm tra chéo trường, trình biên dịch công thức của `inlineVisualFormula.ts`, ước lượng chiều cao, giới hạn 6 visual mỗi lượt, ghi tệp qua tệp tạm, kiểm tra lại lượt còn chạy trước khi thêm activity `visual.shown`, gỡ tệp mới nếu thất bại. `thread.delete` nay gỡ thư mục visual của thread như TypeScript. Test: `failures_read_like_effect`, `decoding_normalizes_like_effect`, `formulas_compile_like_typescript`, `numbers_print_like_javascript`, `drafts_are_checked_like_typescript`, `a_visual_is_stored_shown_once_and_capped_per_turn`.
    - Tệp đính kèm của thread bị xoá, của lượt bị hoàn tác và tệp tải lên mà không gửi nay được dọn (`attachment_cleanup.rs`, xem W8).
    - Đã xong kanban: 8 tool `saint_read_kanban_board`, `saint_read_kanban_card`, `saint_create_kanban_task`, `saint_move_kanban_card`, `saint_create_kanban_draft`, `saint_delete_kanban_card`, `saint_update_kanban_card`, `saint_set_kanban_goal` (`agent_gateway/kanban_tools.rs`, định nghĩa sinh từ bản TypeScript vào `kanban_tools.json`), phục vụ sau SAP và trước to-do như `AgentGateway.ts`. Cột và cờ chú ý port từ `@saint/shared/kanban` (`deriveKanbanColumnV2`, `deriveKanbanAttention`, ngưỡng stuck 20/40 phút, phiên `stopped`/`error` không trả lời được yêu cầu chờ). Giữ nguyên rào ghi: tối đa 4 lệnh ghi đồng thời mỗi caller, khoá `thread:<id>` dùng chung mọi caller, khoá `request:<id>` theo caller, cùng văn bản lỗi; quyền `thread:write` cùng lượt còn chạy; chỉ project của chính caller, project thường (không phải chat/Studio/home chat cũ), thread chưa lưu trữ. Tạo task chạy thẳng creation saga (không qua hàng đợi Hub) với model kế thừa như `buildModelSelection`; draft là `thread.create` local không có lượt, mô tả lưu vào notes; chuyển cột dùng `thread.turn.start` (queue) hoặc `thread.turn.interrupt`; xoá chặn thread còn lượt chạy. Có log audit `agent_gateway.kanban_tool` không chứa nội dung prompt. Lệch có chủ ý: TypeScript tính giới hạn đồng thời theo MCP session, Rust theo thread gọi; provider của caller lấy từ `modelSelection.provider` của thread gọi. Test: `columns_and_attention_follow_the_shared_derivation`, `writes_on_one_card_are_serialized_across_callers`, `the_model_falls_back_to_the_callers_own_then_the_default`, `an_agent_drafts_edits_and_deletes_a_card_on_its_own_board`.
  - [x] W2.6 Computer và browser. `device_*` tách sang W33.
    - `browser_*`: 13 tool chạy trên trình duyệt nhúng của app desktop (`agent_gateway/browser_tools.rs`, `apps/desktop-rust/src/browser.rs`). Ảnh chụp, log, điều hướng, chạy mã và tải tệp lên đều thật. Giới hạn: nhập liệu dùng sự kiện DOM; popup mở thành tab, không có `opener`.
    - `computer_*`: 22 tool (`agent_gateway/computer_tools.rs`, `crates/saint-server/src/computer/`) chạy trên driver CUA thật qua host của app desktop (`apps/desktop-rust/src/cua_host/`).
      - Tool chỉ có trong lượt bật Computer, sau khi người dùng duyệt cho thread đó và khi lượt còn chạy. Mỗi hành động được ghi vào `computer-audit.jsonl`; chữ đã gõ chỉ ghi số ký tự.
      - Escape, Stop, tắt Computer, khoá màn hình và máy ngủ đều chặn hành động tiếp theo. Tiến trình của Saint không bao giờ là đích.
      - Trình duyệt tách riêng theo profile có tên; lượt sau nối lại trình duyệt mà chat đã mở.
    - Bỏ có chủ ý: bấm và gõ thẳng vào ứng dụng desktop (driver chỉ hỗ trợ trên macOS, W33); `computer_kill_app` (driver từ chối mọi tiến trình nó không mở); `computer_get_accessibility_tree` (chỉ lặp lại danh sách cửa sổ); `computerProgressGuard.ts`.
    - Trên phiên Wayland, driver không có trình duyệt tách riêng, giống TypeScript.
    - Test: `agent_gateway/computer_tools_tests.rs`, test của `computer/` và `cua_host/`.
  - [x] W2.7 Editor và tệp workspace: `editorTools.ts`, `fastFileTools.ts`, `workspaceFileEdits.ts`, `delegatedAttachments.ts`.
    - Đã xong fast file tools: `saint_repo_map`, `saint_code_read`, `saint_code_search`, `saint_batch`, `saint_write_file`, `saint_patch_lines`, `saint_patch_symbol`, `saint_replace_in_files`, `saint_patch_json` (`agent_gateway/fast_file_tools.rs`, định nghĩa sinh từ TypeScript vào `fast_file_tools.json`, gồm `_meta` `anthropic/alwaysLoad`), chạy trên engine `saint-fast-tools` (cùng wire với contract). Có đọc lặp theo thread (`unchanged` kèm ghi chú, hoặc delta có anchor như `computeAnchoredDelta`, LRU 64 thread × 64 tệp), gợi ý đường dẫn gần nhất khi `not_found`, cùng văn bản lỗi đối số; sau khi ghi tệp TS/JS: chẩn đoán LSP mới (`snapshotFileDiagnostics`/`diffNewDiagnostics`) và kiểm tra cú pháp bằng parser TypeScript (op `syntax` mới trong `editor_ts_worker.mjs`, thay `checkSyntaxTsFallback`; engine Rust chỉ kiểm tra ngoặc). `saint_batch` gom lệnh đọc liên tiếp thành một đợt song song (6), lệnh ghi chạy tuần tự, mỗi lệnh con kiểm tra capability và lượt còn chạy, `stopOnError` mặc định theo có lệnh ghi hay không.
    - Sửa lệch: Rust trước đây phục vụ fast tools ngoài gateway với tên và schema riêng (`saint_patch_structured`, `saint_syntax_check`, batch 32 lệnh lồng tuỳ ý, lấy cwd từ token), không có `saint_patch_symbol`, không có delta, không kiểm tra lượt còn chạy. Nay `fast_tools_mcp.rs` chỉ phục vụ tool gateway; tên lạ trả JSON-RPC `-32602 Unknown tool` như `mcpTransport.ts`; workspace lấy theo thread như `resolveWorkspaceRoot`. Thêm capability `workspace:write` (TypeScript `agentGatewayCapabilitiesFor`): chỉ phiên full-access được cấp, vẫn chịu trần capability của flow. Lệch có chủ ý: Rust không cấp `workspace:write` cho lượt ở chế độ plan (giữ quy tắc cũ của token ghi), TypeScript chỉ xét `runtimeMode`.
    - Test: `reads_repeat_as_unchanged_or_anchored_deltas_per_thread`, `writes_need_a_full_access_session_and_patch_by_anchor`, `a_batch_runs_reads_together_and_checks_each_write`, `typescript_writes_report_parser_errors_and_new_diagnostics`, `diagnostics_and_suggestions_follow_typescript`.
    - [x] `saint_run_check`: `agent_gateway/check_log.rs` port `logFilter.ts` (vitest, node --test, tsc, cargo, oxlint, generic; độ dài đếm theo UTF-16). Test `check_log.test.json` so 17 case với output TS. Lệnh trong allowlist chạy bằng argv, không qua shell, qua `resolve_binary_path`/`build_spawn_command`/`process_tree`. Timeout dừng cả cây tiến trình. Mỗi stream giữ tối đa 4 MiB. Log đầy đủ lưu vào ledger handle `log:` (`untrusted`).
    - Khác TS: khi hết giờ, Rust dừng ngay cả nhóm tiến trình bằng SIGKILL (dùng chung `kill_gate_tree` của flow gate). TS gửi SIGTERM trước, đợi 1 giây rồi mới SIGKILL.
    - [x] Tool editor: `agent_gateway/editor_tools.rs`, định nghĩa sinh từ TypeScript vào `editor_tools.json`, xếp trước fast file tools như `AgentGateway.ts`. Gồm `saint_lsp_diagnostics`, `saint_lsp_definition`, `saint_lsp_references`, `saint_lsp_symbols`, `saint_lsp_refactor` chạy trên worker TypeScript sẵn có, vị trí đổi theo UTF-16. `apply:true` cần `workspace:write` và ghi qua bản port `workspaceFileEdits.ts`: kiểm tra mọi tệp trước, ghi qua tệp tạm, lỗi giữa chừng thì khôi phục, rồi báo lỗi còn lại trong các tệp đã đổi. Các tool `saint_debug_start`, `saint_debug_control`, `saint_debug_inspect`, `saint_debug_poll` dùng runtime debug riêng cho mỗi thread gọi (như owner `agent-debug:<thread>`), poll chờ tối đa 5 giây theo bước 100 ms.
    - [x] Runtime debug (`rpc/editor_debug.rs`, dùng chung cho UI):
      - `request: "attach"` gắn vào inspector Node trên cổng loopback qua `/json/list` và chỉ nhận target loopback. Ngắt kết nối không dừng chương trình đang chạy. Trước đây nút Attach báo ENOENT.
      - Hỗ trợ `hitCondition` và `logMessage` theo cách js-debug, bằng điều kiện CDP. Hit condition sai thì báo lỗi.
      - Sửa lỗi breakpoint ban đầu bị gắn lại theo scriptId mà bỏ mất `condition`, khiến breakpoint có điều kiện dừng vô điều kiện. Breakpoint đã gắn đúng URL thì giờ không gắn lại nữa, nên mỗi lần chạy qua chỉ đếm một hit.
      - Test: `editor_debug_attaches_and_honors_logpoints_and_hit_conditions`.
    - Test tool: `positions_convert_like_typescript`, `file_edits_apply_all_or_nothing`, `language_tools_read_and_refactor_typescript`, `debugger_sessions_belong_to_the_calling_thread`.
    - Khác TS: runtime debug Rust nói chuyện thẳng với CDP chứ không qua js-debug/DAP. Danh sách `threads` vẫn chỉ có luồng chính.
  - [x] W2.8 (xong ngày 22/12/2026; `approvalGate.ts`, `toolGuidanceCadence.ts` chuyển sang W2.6) Hạ tầng gateway: `approvalGate.ts`, `harnessPolicy.ts`, `mcpInjection.ts`, `mcpTransport.ts`, `httpRoute.ts`, `bearerToken.ts`, `sessionLease.ts`, `inFlightRequestRegistry.ts`, `startupRecovery.ts`, `toolDisclosure.ts`, `toolGuidanceCadence.ts`, `contextPressure.ts`, `completionDelivery.ts`, `completionRepository.ts`, `sanitizeToolInputSchema.ts`, `targetResolver.ts`, `codeMode/`.
    - Đã có từ trước: `startupRecovery.ts` (`create_threads.rs`), `completionDelivery.ts`/`completionRepository.ts` (`completion_delivery.rs`, bảng `agent_gateway_completions`), `targetResolver.ts` (`target.rs`). `sanitizeToolInputSchema.ts`: `schema_sanitize.rs`, áp khi nạp định nghĩa.
    - Còn lại, theo thứ tự làm:
      1. [x] Token MCP lọt vào lệnh shell của model. Đã sửa:
         - Codex (exec và app-server) thêm `-c shell_environment_policy.exclude=[…]`, gộp với danh sách exclude của người dùng trong `config.toml` (TS bỏ qua nếu người dùng tự khai báo bảng này).
         - Bỏ việc gán `SAINT_FAST_TOOLS_MCP_URL`/`TOKEN` vào env của mọi provider. Claude vẫn nhận token qua header của `--mcp-config`.
         - Test: `the_gateway_token_is_excluded_and_user_excludes_are_kept`.
      2. [x] `harness_policy.rs` render các dòng điều khiển gateway khi provider nằm trong `PROVIDERS_WITH_THREAD_SCOPED_SAINT_MCP` và gateway được mount. Dòng workspace dựa vào `workspace:write`, có thêm `saint_patch_symbol`/`saint_run_check`. Đã bỏ gợi ý riêng của Rust cho codex/antigravity.
         - Chỉ khác TS ở các dòng nhắc tới `device_*` (W33). Hướng dẫn Computer nằm ở `agent_gateway/computer_guidance.rs`, chỉ gửi trong lượt có Computer.
      3. [x] Transport MCP (`fast_tools_mcp.rs`) theo `httpRoute.ts`/`mcpTransport.ts`/`protocol.ts`:
         - Batch tối đa 50 thông điệp, chạy đồng thời. Lỗi rỗng, quá 50 hoặc trùng id trả 400.
         - Phân loại thông điệp như `parseMcpMessage`. Thông điệp sai: -32600 "Invalid JSON-RPC message.".
         - `notifications/cancelled` huỷ request đang chạy (cùng batch hoặc POST sau). Lượt kết thúc thì huỷ mọi request của token.
         - Chọn phiên bản giao thức. `serverInfo` `saint`/"Saint App Control"/`1.0.0`, `listChanged:false`, `instructions` (bỏ câu `browser_*`).
         - 401 dạng JSON-RPC: thiếu hoặc sai token, `thread-gone`, `provider-mismatch` (`Grant.provider`).
         - Lỗi -32601 `Method "x" is not supported.`, -32602 "Missing tool name.".
         - Bearer không phân biệt hoa thường. Body tối đa 1 MiB (413), JSON hỏng trả 400 -32700.
         - `onCapabilityDenied`: tool Computer bị từ chối hiện thành activity của thread. Hook Aegis `authorizeToolCall` không có gì để chuyển, vì TypeScript không truyền nó vào.
      4. [x] `contextPressure.ts` (`agent_gateway/context_pressure.rs`):
         - `saint_context.contextPressure`.
         - Gợi ý fork-continue gắn vào kết quả tool thành công: một lần mỗi thread+lượt, nhớ tối đa 512, cần `thread:write`.
         - Đọc 4 activity mới nhất qua `list_recent_context_activities`.
         - Gợi ý gọi `saint_fork_continue` trực tiếp hoặc qua `saint_tool_call` như TS (mục 5).
         - Giống TS, Codex/ACP (`compactsAutomatically`) không bao giờ có pressure. Claude chỉ có khi payload usage được chuẩn hoá (W8); payload thô hiện tại cho `null`.
      5. [x] `toolDisclosure.ts` (`agent_gateway/tool_disclosure.rs`):
         - `tools/list` ẩn 11 nhóm. `flow` hiện cho thread chạy flow step, `hub` cho coordinator/worker/group-member.
         - Khi có tool bị ẩn thì thêm `saint_tools` và `saint_tool_call`. `saint_tool_call` chạy tool bên trong như lệnh gọi trực tiếp.
         - Harness policy có lại dòng "Hidden tool groups".
         - Gợi ý context pressure dùng dạng `saint_tool_call(...)` khi caller không phải Claude và không phải flow step.
      6. Tên server và URL:
         - [x] Mọi provider đăng ký server `saint` tại `/mcp`, nên tool phía Claude tên `mcp__saint__*` khớp nhãn trên web. Token Codex đọc từ `SAINT_AGENT_GATEWAY_TOKEN`. Đã bỏ route `/api/mcp/fast-tools`.
         - [x] ACP chọn transport theo `agentCapabilities.mcpCapabilities.http` như `buildAcpSaintMcpServers`. Agent không hỗ trợ HTTP dùng `saint-server mcp gateway-proxy` (`gateway_stdio_proxy.rs`, port `stdioProxyScript.ts`), URL và token nằm trong env của proxy. Connector chỉ có khi dùng HTTP.
         - [x] Chỉ cấp token gateway cho Claude, Codex và provider ACP (những đường thật sự gửi server). Các CLI khác không có token, nên harness policy nói đúng là không có quyền điều khiển Saint.
         - [x] OpenCode: thêm server qua `POST /mcp` của `opencode serve` (W8). Khi OpenCode hoặc Antigravity rơi về CLI chạy một lần, prompt được dựng lại với policy không có gateway.
         - [x] Route `POST /mcp/bootstrap` không cần chuyển: nó chỉ cấp token cho plugin Antigravity CLI toàn cục và Devin. Rust đưa token cho Antigravity qua ACP, còn Devin đã bỏ.
      7. [x] `sessionLease.ts` và `inFlightRequestRegistry.ts`:
         - Rust chạy một process provider cho mỗi lượt (`kill_on_drop`), nên token theo lượt sống đúng bằng process. TS cần lease theo phiên vì process của nó sống qua nhiều lượt.
         - Lượt kết thúc (kể cả Stop) thì grant bị xoá và mọi request đang chạy của token bị huỷ (`cancel_in_flight_requests`), như cancel-turn barrier của TS.
         - Write vẫn bị chặn theo lượt đang chạy (`assertCallerTurnActive`).
      8. [x] `codeMode/` (`agent_gateway/code_mode/`): `saint_api_search` và `saint_api_execute`, chạy trên `rquickjs` 0.15 (QuickJS-NG native).
         - Giới hạn như TS: heap 32 MiB, stack 512 KiB, 2 s CPU mỗi đoạn đồng bộ, 30 s mặc định (tối đa 120 s), 50 lời gọi API, 8 lời gọi song song. Snippet không có mạng, file, module hay timer.
         - Mỗi lời gọi `api.saint.*` đi qua `agent_gateway::call`, nên quyền và kiểm tra lượt đang chạy giống gọi trực tiếp. Tool connector không phải read-only cần phiên full-access.
         - Connector ghim theo token lúc cấp (`Grant.code_mode_connectors`), dùng chung đường `mcp::forward`. Kết quả trên 8 KiB vào Ledger.
         - Snippet nhận TypeScript: `oxc` 0.164 bỏ kiểu trước khi chạy, không kiểm tra kiểu (như `transpileModule` của TS). Sandbox chạy trên luồng riêng có stack 256 MiB (chỉ chiếm bộ nhớ khi dùng tới) vì parser đệ quy không giới hạn độ sâu.
         - Lệch với TS: QuickJS chạy native trong process server, không bọc WASM như TS. Tham số trong chữ ký xếp theo bảng chữ cái.
         - [x] Code Mode trên gateway ngoài và server stdio của `McpHub`: xem mục 10 và 11.
      9. [x] `approvalGate.ts` có trong `computer/approval.rs`. `toolGuidanceCadence.ts` được thay bằng việc gửi hướng dẫn theo từng lượt có Computer. Hook Aegis `authorizeToolCall` không có gì để chuyển: TypeScript không bao giờ truyền nó vào.
      10. [x] Gateway cho ứng dụng ngoài (`ExternalMcpGateway`, `externalMcpHttp`, `externalMcpRuntime`).
      - Rust: `agent_gateway/external.rs`, `external_input.rs`, `external_tools.json`, `external_mcp_http.rs`, `external_mcp_runtime.rs`, `external_mcp_bridge.rs`, `saint-sqlite/src/repo_external_mcp.rs`.
      - Trước đó chỉ có `saint_overview` và `saint_list_allowed_projects`, đọc thẳng DB, không ghi audit và không giới hạn tốc độ. Nay đủ 7 tool và Code Mode, có audit, giới hạn lệnh gọi mỗi phút, giới hạn task chạy cùng lúc và `requestId` dùng lại được.
      - `mcp serve` chuyển tiếp tới server đang chạy như TypeScript, nên cần mở Saint. Nó kiểm tra server bằng HMAC trước khi gửi thông tin đăng nhập, và tự nối lại khi Saint khởi động lại.
      - Khác TypeScript, có chủ ý: tin nhắn không có `requestId` và snippet Code Mode không được gửi lại khi có thể đã tới server; id trùng trong một batch bị từ chối trước khi chạy; `enableComputerControl` cần quyền `computer:control` và bật Computer cho lượt đầu của task (bản TypeScript nhận yêu cầu này nhưng làm rơi mất), người dùng vẫn duyệt trên từng task; route HTTP quản lý và ghép cặp không chuyển vì RPC và lệnh `mcp pair` đã làm việc đó.
      - Bằng chứng: `agent_gateway/external_tests.rs` đi qua toàn bộ đường stdio → HTTP → tool → DB; chạy binary thật: ghép cặp, gọi tool, tắt Saint rồi mở lại ở cổng khác giữa một lệnh gọi, và tắt hẳn (báo lỗi sau 10 giây).
      - Chưa kiểm: client thật (Codex, Claude Code, Claude Desktop); kiểm tra quyền tệp và tiến trình trên Windows chưa chuyển (W17).
      11. [x] MCP Hub (`mcp_hub.rs`). Trước đó nút chia sẻ trong trang Economy lưu cài đặt nhưng không có tác dụng, và danh sách MCP server luôn trống.
      - Mỗi server stdio được chia sẻ chạy một tiến trình, khởi động ở lần dùng đầu; agent thấy nó như connector `<tên>_hub`, kể cả trong Code Mode.
      - Trang Economy liệt kê mọi tiến trình dưới Saint và các MCP server đang chạy. Cài đặt Economy của bản TypeScript được đọc lại.
      - Khác TypeScript, có chủ ý: id lấy từ hash, vì TypeScript cắt lệnh ở 36 byte nên hai lệnh `npx` có cùng đầu bị coi là một; tên trùng được đánh số; server chết thì được khởi động và `initialize` lại; phiên của lượt đã xong không còn được đếm; trình khởi chạy (`npx`) và server của nó tính là một; dừng cả nhóm tiến trình.
      - Bằng chứng: test trong `mcp_hub.rs` với server Python thật và `a_shared_mcp_server_is_offered_to_agents_and_listed`.
  - Rust: `crates/saint-server/src/external_mcp_bridge.rs`, `fast_tools_mcp.rs`, `harness_policy.rs`.
  - Xong khi (mỗi nhóm): `tools/list` có cùng tên và schema đầu vào như TypeScript; mỗi tool có test thành công, từ chối quyền và lỗi đầu vào; tool ghi dữ liệu đi qua cùng cổng duyệt như TypeScript; một lượt provider thật gọi được tool đó.
- [x] **W3. Envelope cho automation.** Rust đang gửi nguyên prompt của automation. TypeScript bọc prompt bằng envelope gồm tên, ID, lần chạy, vòng lặp, phạm vi lượt, memory và hướng dẫn báo cáo.
  - TypeScript: `automation/runEnvelope.ts`. Rust: `features.rs` (`start_automation`).
  - Phụ thuộc W2.1, vì envelope yêu cầu agent gọi các tool automation. Không gửi envelope trước khi có tool.
  - Bằng chứng: `crates/saint-server/src/rpc/features/automation_envelope.rs`, gọi trong `start_automation` với memory và lần chạy xong gần nhất (`latest_finished_automation_run_at`). Test `automation_run_envelope_matches_typescript_byte_for_byte` so từng byte với output của TypeScript cho cả ba mode; `automation_runs_get_their_own_worktree_and_need_consent_for_the_checkout` kiểm tra lượt thật gửi envelope.
  - Xong khi: tin nhắn người dùng của lượt automation giống TypeScript theo từng chế độ (`standalone`, `dedicated`, `heartbeat`), memory bị cắt ở 8 KiB như TypeScript, và có test.
- [x] **W4. Vòng đời phiên Claude.** Xong ngày 22/12/2026. Mỗi thread giữ một tiến trình Claude sống giữa các lượt và phát cùng chuỗi sự kiện như TypeScript.
  - Rust: `rpc/orchestration/claude_live.rs` (tiến trình, tuỳ chọn, usage, registry), `rpc/orchestration.rs` (`run_live_provider_turn`, `announce_claude_turn`).
  - Sự kiện. Phiên mới: `starting` → `ready` → `context-window.configured` → `ready` → `running` (có turn) → `turn.started`. Phiên đang sẵn sàng: `running` → `running` (có turn); `context-window.configured` chỉ phát lại khi đổi model.
  - Tiến trình. Model, effort, thinking, fast mode và quyền đổi ngay trong tiến trình đang chạy. Đổi `autoCompactWindow`, môi trường hoặc tham số cố định thì mở tiến trình mới với `--resume`. Nhàn rỗi 30 phút thì dừng. Stop, revert, xoá thread, archive và xoá worktree đều dừng tiến trình.
  - Usage. `turn.completed` có `modelUsage`, `mainLoopTokens`, `tokenAccountingVersion` và `totalCostUsd` của riêng lượt đó, nên Stats đếm được token Claude.
  - Bằng chứng: 8 test trong `claude_live_tests.rs` với CLI Claude giả: lượt thường, đổi tuỳ chọn, bị ngắt, tiến trình chết, dừng phiên, hết hạn nhàn rỗi, automation sau khi restart server, xoá thư mục. Chuỗi sự kiện mong đợi lấy từ việc đọc mã TypeScript. Các control request đã thử với CLI Claude 2.1.353 mà không gửi prompt.
  - Chưa kiểm tra: lượt Claude thật (W16) và bộ đối chiếu 318 ca chưa chạy lại (W15).
  - Khác TypeScript, giữ lại: TypeScript phát thêm một `ready` trùng với thứ tự không cố định, Rust gộp; tiến trình còn tác vụ nền thì đóng khi hết lượt thay vì giữ và tự sinh lượt; chờ Claude trả lời lệnh ngắt 3 giây thay vì 10 giây; `result` đầu tiên sau `--resume` chỉ dùng làm mốc, nên lượt đó không có `modelUsage` và `totalCostUsd`.
- [x] **W5. Computer control theo lượt.** Xong ngày 22/12/2026. `/computer-use` bật Computer cho một lượt, cài đặt mặc định bật cho cả chat; `thread.turn-start-requested` ghi `computerControlMode`, `enableComputerControl` và `computerControlGeneration`.
  - `computer.setControlEnabled` lưu công tắc cùng số thế hệ, nên một yêu cầu cũ trong hàng đợi không bật lại Computer đã tắt. Bấm Stop xoá ý định của cả chat.
  - Chưa làm: thread fork không thừa hưởng ý định của chat gốc.
- [x] **W6. Computer.** Quyết định ngày 22/12/2026: không thêm backend giả, kiểm bằng driver thật. Đã chạy qua app desktop với Codex và Claude: cửa sổ, ứng dụng, ảnh chụp, phóng to, cây điều khiển, kiểm trạng thái, chờ, clipboard, trình duyệt (mở, điều hướng, gõ, nhấn phím, tải lên, tải xuống), duyệt, Escape, Stop, lưu trữ, xoá.
  - Lần chạy thật lộ ra các lỗi mà host giả không thấy: chờ ổn định gọi một tool driver không có, danh sách ứng dụng trả mọi tiến trình hệ thống, kiểm nhãn và chờ luôn báo `unavailable` trên Linux, profile đã mở không mở lại được. Đã sửa và chạy lại.
  - Tham chiếu: [ma trận CUA](../computer-use-cua/v2-parity-matrix.md).
- [ ] **W33. iOS Simulator (`device.*` và `device_*`).** Chỉ có trên macOS có Xcode. Rust phục vụ `device.list`, `device.describeUi`, `device.screenshot`; các RPC điều khiển trả `UNSUPPORTED`, và agent chưa có 15 tool `device_*`.
  - TypeScript: `device/` và `agentGateway/deviceTools.ts` (~5.000 dòng) cùng một helper macOS riêng. Không viết khi chưa có máy Mac để chạy, vì mọi hành vi đều phụ thuộc simulator thật.
  - Cùng máy đó: chụp màn hình trình duyệt nhúng và nhập liệu desktop của Computer.
- [x] **W7. Cyber Security.** Xong ngày 22/12/2026. Bản Rust cũ chỉ tìm vài mẫu bí mật trong 400 tệp và không ghi `cyber_security_scanner_runs`. Nay chạy năm scanner thật (gitleaks, hadolint, osv-scanner, trivy, nuclei) song song với Flow audit theo vùng, rồi gộp thành một kết luận.
  - Rust: `crates/saint-server/src/cyber_security/` (`inventory`, `assessment`, `checklists`, `findings`, `parsers`, `registry`, `install`, `sandbox`, `egress`, `runner`, `dynamic`), `saint-sqlite/src/repo_cyber_security.rs`. Bản phát hành và template tải từ github.com theo `scannerPins.json`, kiểm SHA-256 trước khi dùng.
  - Cách ly: bwrap trên Linux, sandbox-exec trên macOS, Windows không có sandbox và phần tóm tắt nói rõ. Dự án chỉ đọc, thông tin đăng nhập và thư mục dữ liệu Saint bị ẩn, mạng bị cắt trừ proxy đúng host của scanner hoặc đúng một cổng localhost của ứng dụng đang quét. Cầu nối trong sandbox là lệnh ẩn `saint-server cyber-security relay`, không cần Node.
  - Khác TypeScript, có chủ ý: chạy một phần (`steps`) chỉ chạy scanner đã chọn; không scanner nào chạy được và không có audit thì kết luận là `error` thay vì `pass`; báo cáo hỏng là `failed` thay vì "0 findings"; quét động chỉ nhắm vào cổng của dev server thuộc dự án; `/run`, `docker.sock` và nhiều tệp đăng nhập hơn bị ẩn.
  - Lỗi tìm thấy khi làm, đã sửa: `server.listLocalServers` chỉ thấy tiến trình do Saint chạy và không có cổng; nút chạy script gửi nội dung script (`vite`) thay vì `bun run dev`; dừng dev server trên Linux/macOS chỉ dừng shell bọc ngoài; dev server, gate của Flow và script chuẩn bị worktree chạy bằng shell đăng nhập nên mất PATH của mise/nvm (`npm: not found`).
  - Bằng chứng: test trong module (có sandbox bwrap thật, báo cáo thật của từng scanner); chạy trực tiếp cả năm scanner với bản phát hành thật trên dự án mẫu ở Linux x64: 22 phát hiện trong 32 giây.
  - Chưa kiểm: Flow audit với model thật (W16), macOS (W19), Windows (W17).
  - TypeScript: `cyberSecurity/` (3.678 dòng). Rust: `features.rs` (`cyberSecurity.*`).
  - Đợt này đã sửa `cyberSecurity.status` trả `scanners: []` khi chưa có đánh giá. Khi có đánh giá, Rust vẫn liệt kê scanner theo PATH với trạng thái `pending` dù không chạy chúng.
  - Xong khi: `start` chạy đúng các scanner, ghi scanner run, `status` đọc từ bảng; có test với scanner giả trong PATH.
- [x] **W8. Provider adapter.** Xong ngày 22/12/2026. Saint chỉ còn hỗ trợ bốn provider: Codex, Claude, Antigravity (Gemini) và OpenCode (quyết định ngày 22/12/2026, xem mục con đầu tiên). Cần đối chiếu `OpenCodeAdapter.ts`, `AntigravityAcpAdapter.ts`, cùng `ProviderRuntimeReconciler.ts` và `ProviderHealth.ts`. Ghi nhật ký `provider_runtime_events` như `ProviderRuntimeIngestion.ts`/`ProviderService.ts` (giữ 512 sự kiện được chấp nhận) để `saint_read_thread_runtime_events` và `server.readThreadDiagnostics` (source `runtime`) có dữ liệu.
  - [x] Gỡ Cursor, Devin, Droid, Grok, Oh My Pi và Pi khỏi contracts, web, server và tài liệu. Dữ liệu cũ: thread và settings trỏ tới provider đã gỡ chuyển sang Codex với model mặc định, tùy chọn cũ bị bỏ, transcript vẫn đọc được; thống kê cũ của chúng tính là `unknown`; agent gọi gateway với provider đã gỡ nhận lỗi nêu bốn provider còn lại. Trình soạn thảo Cursor ("Open in") không phải provider và được giữ.
  - [x] Payload `context-window.updated` theo `ThreadTokenUsageSnapshot` (`token_usage.rs`):
    - Codex `thread/tokenUsage/updated`: `normalizeCodexTokenUsage`, `usageSessionId` là thread Codex.
    - ACP `usage_update`: `tokenUsageSnapshotFromAcpUsageUpdate`, `usageSessionId` là session ACP.
    - Claude `message_start`: snapshot từng lần gọi (`normalizeClaudeTokenUsage`, `tokenAccountingVersion: 1`), đo theo context window lớn nhất mà `result` báo trong process. Vẫn giữ `usage` thô vì flow accounting cộng theo lượt.
    - Claude cuối lượt: đọc `get_context_usage` như TS (trước chỉ đọc khi huỷ). Snapshot có `compactsAutomatically`, token đầu vào/cache/đầu ra và `provider`.
    - Còn lệch: summary vẫn là "Context usage updated"/"Claude usage updated" thay vì "Context window updated" của TS (chữ hiển thị, chưa đổi khi chưa được phép). Claude chưa có `claudeCache` (tỉ lệ cache trong Stats và phần xem cache trên web) và chưa có luồng duyệt `canUseTool`.
  - [x] Yêu cầu duyệt và câu hỏi (`provider_requests.rs`). Xong ngày 22/12/2026.
    - Lỗi đã sửa: `approval.requested` của Codex thiếu `requestKind`/`requestType`, nên web bỏ qua và không có thẻ duyệt; Rust không phát `approval.resolved`, `user-input.resolved`; câu hỏi tự do (không có lựa chọn) không hiện.
    - Elicitation MCP không phải duyệt tool được trả `cancel`; câu hỏi không hiển thị được trả lỗi `-32602`; method lạ trả `-32601`. Trước đó Codex có thể chờ mãi.
    - Bằng chứng: test cả lượt `codex_requests_reach_the_user_and_unrenderable_ones_are_answered` với app-server giả, và 5 test đơn vị.
    - Khác TypeScript: dòng `approval.requested` giữ summary hiện có (lệnh hoặc lý do) thay vì "Command approval requested".
  - [x] Nhật ký `provider_runtime_events` (`runtime_journal.rs`, `repo_runtime_events.rs`). Xong ngày 22/12/2026.
    - `saint_read_thread_runtime_events` và `server.readThreadDiagnostics` có dữ liệu; giữ 512 sự kiện cuối, cộng mọi sự kiện của lượt đang mở; lượt bị bỏ dở do sập được dọn khi khởi động.
    - `turn.completed` được ghi trước khi lượt chuyển trạng thái, vì gateway dựa vào nó để kết luận luồng con đã chạy xong. Trước đây một luồng có sự kiện cũ từ TypeScript không bao giờ được coi là xong ở lượt Rust mới.
    - Khác TypeScript: văn bản trả lời và phần suy nghĩ ghi một lần khi khối kết thúc, không ghi từng mẩu `content.delta`; không lưu `raw`.
    - Luồng con của Codex giờ lưu số token theo dạng của Saint thay vì JSON thô của Codex.
    - Bằng chứng: test cả lượt Claude và Codex với CLI giả; 32/32 sự kiện từ các test đó giải mã được bằng schema `ProviderRuntimeEvent`.
  - [x] Claude xin quyền, đặt câu hỏi và trình kế hoạch (`claude_requests.rs`, `proposed_plans.rs`). Xong ngày 22/12/2026.
    - Trước đó Rust không nhận yêu cầu `can_use_tool`: ở chế độ hỏi trước khi làm, CLI tự từ chối mọi lệnh cần duyệt; `AskUserQuestion` không tới người dùng.
    - Nhiều yêu cầu mở cùng lúc được trả lời theo thứ tự bất kỳ. "Cho phép cả phiên" với lệnh và tệp có hiệu lực tới khi tiến trình Claude kết thúc; với tool MCP chỉ theo gợi ý của chính Claude.
    - `ExitPlanMode` lưu kế hoạch (`thread.proposed-plan-upserted`, `hasActionableProposedPlan`); lượt có `sourceProposedPlan` đánh dấu kế hoạch đã làm. Lượt bị hoàn tác thì xoá kế hoạch của nó.
    - Mọi provider: khi lượt kết thúc hoặc bị dừng, yêu cầu còn mở phát `approval.resolved` (`cancel`), nên thẻ không bị treo.
    - Điều phối viên của nhóm đang chạy không phải duyệt tool Saint của chính nó.
    - Bằng chứng: 5 test cả lượt trong `claude_requests_tests.rs`; CLI 2.1.353 nhận `--permission-prompt-tool stdio`. Chưa chạy lượt Claude thật (W16).
  - [x] Nối tiếp phiên cũ, danh sách việc và chế độ kế hoạch của Codex (`task_lists.rs`, `codex_notices.rs`). Xong ngày 22/12/2026.
    - Con trỏ phiên do TypeScript lưu: Rust từng đọc nhầm `threadId` của Saint làm mã phiên Claude nên luồng cũ mất ngữ cảnh. Nay đọc đúng khoá của từng provider.
    - `turn.tasks.updated` cho Claude (`TodoWrite`, `Task*`, lưu cùng con trỏ phiên) và Codex (`turn/plan/updated`).
    - Codex nhận `collaborationMode`; kế hoạch được lưu; không rơi về `codex exec` khi đang lập kế hoạch vì chế độ đó sẽ thực thi luôn.
    - Codex còn ghi giới hạn tài khoản, đổi model, cảnh báo, thử lại và nén ngữ cảnh. Steer bị Codex từ chối không còn làm hỏng cả lượt.
    - Khác TypeScript, giữ lại: `reasoning_effort` theo cấu hình của người dùng thay vì ép `medium`; "cho phép cả phiên" của Codex chỉ tự trả lời các yêu cầu sau (hết hạn sau 30 phút không dùng, hoặc khi đổi chế độ chạy) chứ không chuyển sandbox sang toàn quyền.
  - [x] Hàng công cụ (`tool_rows.rs`): Claude, Codex và ACP lưu `itemType`, `status`, `title`, `detail`, `data` như TypeScript, gồm kết quả lệnh và `tool.updated` của ACP. Ảnh do Codex tạo được chèn vào câu trả lời cuối lượt.
    - Khác TypeScript, giữ lại: ACP ghi tối đa một `tool.updated` mỗi giây cho mỗi lệnh gọi; tham số có khóa bí mật bị che trong `detail`; ảnh mà Codex không báo đường dẫn thì không đoán đường dẫn.
    - Ảnh tạo trong chat Hub được chép vào `Outbox/Images` của Hub (`hub_outputs.rs`).
  - [x] Claude (`claude_notices.rs`): `task.started`/`progress`/`updated`/`completed`, việc chuyển sang chạy nền, `tool.progress`, `tool.summary`, `auth.status`, nén ngữ cảnh, `api_retry`, hook lỗi, từ chối quyền, đổi model do từ chối, giới hạn tài khoản. Việc của tác tử con nằm trên luồng con của nó.
    - `account.rate-limited` chỉ được ghi khi trạng thái nằm ở cấp ngoài của sự kiện, như TypeScript; Claude hiện đặt nó trong `rate_limit_info` nên hàng này không xuất hiện ở cả hai bản.
  - [x] Claude: workflow (`claude_workflows.rs`: tên, các pha, kế hoạch tác tử, `runId`, tiến độ tác tử đọc từ transcript mỗi 2 giây, kết quả cuối) và sự kiện Monitor (`claude_monitor.rs`).
  - [x] Claude: tác tử con được gọi lại qua `SendMessage` tiếp tục trong đúng luồng con cũ (`ClaudeAgentIds`).
  - [x] Cập nhật nhánh, worktree và PR của thread sau mỗi turn và khi có `vcs_state_changed` (`thread_git_metadata.rs`). PR được hỏi bằng `gh pr view` trên nhánh đang mở, thay cho `gh pr list` theo từng head của TypeScript.
  - [x] Claude: quan sát bộ nhớ đệm (`claude_cache.rs`, trường `claudeCache` trong mức dùng ngữ cảnh và trong cursor), và hỏi trước khi gửi vào hội thoại lớn đã nghỉ trên 70 phút (`cache_review.rs`, mặc định bật, tắt bằng `confirmColdCacheResume`).
    - Khác TypeScript: không đăng ký hook `SessionStart`, nên trạng thái chỉ dựa vào lần gọi cuối Saint thấy. Tin đang chờ nằm trong bộ nhớ: sau khi khởi động lại server chỉ còn huỷ được, tin vẫn nằm trong hội thoại để gửi lại. Khi đang chờ trả lời, lệnh gửi khác nhận lỗi thay vì bị bỏ qua.
  - [x] ACP viết lại thành module riêng (`rpc/orchestration/acp/`), chạy tuần tự: khởi tạo, đăng nhập khi cần, mở phiên, chọn model, chọn chế độ, gửi prompt.
    - Chỉ phục vụ Antigravity. Thiếu chế độ cần dùng thì lượt lỗi thay vì chạy. Kế hoạch lấy từ tệp `plan.md` hoặc câu trả lời cuối.
    - Yêu cầu của agent: quyền và biểu mẫu elicitation. Yêu cầu lạ nhận `-32601`.
    - Quyền: lập kế hoạch thì từ chối, `full-access` thì cho phép, mọi chế độ khác (gồm `auto`) hỏi người dùng.
    - Đăng nhập không mở trình duyệt; biến môi trường của instance áp dụng cho tiến trình; lượt im lặng quá lâu bị dừng (`SAINT_ANTIGRAVITY_TURN_IDLE_TIMEOUT_MS`). Lệnh gạch chéo mà ứng dụng tự xử lý (`/usage`, `/model`…) bị từ chối nếu tới bằng đường khác. `SAINT_ANTIGRAVITY_TRANSPORT=print` dùng kiểu in một lần.
    - Test: `rpc/orchestration/acp/tests.rs` dùng agent giả. Đã thử đặt model, mức suy nghĩ và chế độ với `agy` 1.6.0 thật, không gửi prompt (W16).
    - Khác TypeScript, giữ lại: mỗi lượt là một tiến trình, nên "cho phép cả phiên" chỉ dài hơn một lượt khi agent tự nhớ; CLI không nói ACP chỉ chạy kiểu in một lần khi `full-access`, không lập kế hoạch và chỉ có một thư mục; model Antigravity theo từng mức (`gemini-…-high`) được đặt qua `session/set_model`; chưa có câu hỏi dự phòng cho Antigravity bản cũ không có elicitation.
  - [x] OpenCode chạy qua `opencode serve`, giao thức bản 1 (`rpc/orchestration/opencode/`): nối tiếp phiên, xin quyền, câu hỏi, kế hoạch, danh sách việc, dòng công cụ (kể cả của tác tử con), mức dùng ngữ cảnh, chi phí, dừng lượt, công cụ của Saint, máy chủ ngoài (`serverUrl`).
    - Test: `opencode/tests.rs` với máy chủ giả. Đã chạy OpenCode 1.18.31 thật với máy chủ model giả, ở `approval-required` và `full-access`.
    - Khác TypeScript, giữ lại: mỗi lượt là một tiến trình, phiên nằm trên đĩa nên lượt sau mở lại được; quyền "cho phép cả phiên" được ghi vào phiên để còn sau khi tiến trình tắt.
    - Chặt hơn TypeScript: luật của phiên không áp dụng cho tác tử con, nên trước đây tác tử con chạy lệnh mà không hỏi. Rust đặt thêm `OPENCODE_PERMISSION` cho tiến trình; máy chủ ngoài thì không cho dùng tác tử con, trừ khi `full-access`.
    - Máy chủ ngoài không nhận công cụ của Saint: danh sách MCP là chung cho cả máy chủ, nên mã truy cập sẽ lộ cho người dùng khác của nó.
  - [x] OpenCode: model, tác tử và lệnh lấy từ một `opencode serve` ngắn hạn (`opencode/discovery.rs`), nhớ 10 phút. Lệnh gạch chéo của OpenCode chạy qua API lệnh; TypeScript chỉ gửi như chữ thường nên lệnh không chạy.
  - [x] OpenCode: giao thức bản 2 (`opencode/api.rs`, `opencode/v2.rs`). Saint tự nhận ra phiên bản khi hỏi `/api/info`. Xong ngày 22/12/2026.
    - Test: 5 test cả lượt với máy chủ giả, 3 test đơn vị. Đã chạy 2.0.25 và 2.6.6 thật với máy chủ model giả, ở `full-access` và `approval-required`: trả lời, lệnh gạch chéo, chạy lệnh, tác tử con, câu hỏi, công cụ của Saint, nối tiếp phiên.
    - Khác TypeScript: từ 2.6.6 tác tử con chạy nền, nên lượt chỉ kết thúc khi chúng xong và phiên chính đã đọc kết quả; "cho phép cả phiên" chỉ có hiệu lực trong phiên (TypeScript gửi `always`, OpenCode 2 ghi nhớ cho cả dự án); câu trả lời không hợp với biểu mẫu thì huỷ biểu mẫu và báo cảnh báo; hướng dẫn của Saint nằm trong prompt đầu tiên như bản 1, không qua `instructions`.
    - Bản 2 truyền luật của phiên cho tác tử con, nên máy chủ ngoài bản 2 không bị cấm tác tử con.
    - Giới hạn: lệnh shell chạy nền còn lại khi lượt kết thúc sẽ bị tắt cùng máy chủ, như ở bản 1.
  - [x] Trạng thái và cập nhật provider (`provider_health/`, theo `ProviderHealth.ts`). Xong ngày 22/12/2026.
    - Mỗi tài khoản được kiểm tra bằng đúng CLI, thư mục và biến môi trường mà lượt sẽ dùng, tối đa 10 giây. Lần kiểm tra hết giờ giữ lại trạng thái tốt gần nhất.
    - Lỗi đã sửa: Codex dùng model provider riêng bị coi là chưa đăng nhập; tài khoản Codex phụ đọc nhầm `~/.codex/auth.json`; CLI hỏng vẫn báo sẵn sàng; máy chủ OpenCode ngoài bị chặn khi máy không có CLI; cập nhật bỏ qua tài khoản và cách cài, không có giới hạn thời gian; không báo có bản mới.
    - Khác TypeScript, giữ lại: không rõ đã đăng nhập hay chưa thì vẫn "ready" và không có thông báo; chữ, tên và thứ tự như trước (nhóm E); chỉ hỏi bản mới khi người dùng bấm làm mới; `codex login status` dạng JSON không được đọc.
    - Đã chạy với Codex 0.179.0, Claude 2.1.353 và `agy` 1.6.0 thật. Chưa chạy cập nhật thật.
  - [x] Nén ngữ cảnh và nhập hội thoại có sẵn cho Codex và OpenCode. Xong ngày 22/12/2026.
    - Rust báo Codex không hỗ trợ hai việc này dù server làm được, nên web ẩn chúng. OpenCode chưa có (`opencode/sessions.rs`). Nén thủ công giờ để lại hàng "Context compacted" và chờ tới 5 phút.
    - Tin nhắn nhập vào không còn lộ khối `<saint_host_context>` của Saint.
    - Đã chạy OpenCode 1.18.31 và 2.6.6 thật với máy chủ model giả.
    - Khác TypeScript: từ chối phiên OpenCode thuộc thư mục khác thay vì chuyển thread sang thư mục đó.
  - [x] Chuyển thread sang provider khác (`provider_handoff.rs`). Xong ngày 22/12/2026.
    - Lỗi đã sửa: chuyển đi rồi chuyển về Claude thì Claude mở lại phiên cũ, thiếu phần ở giữa; provider đích chưa cài hoặc đã tắt vẫn báo thành công; chuyển được khi lượt đang chạy hoặc đang chờ duyệt.
    - Khác TypeScript: không mở sẵn phiên của provider đích, chỉ kiểm tra tài khoản đang bật và có CLI.
  - Các loại hoạt động không đưa sang:
    - `provider.event.unmapped`: chỉ hiện tên sự kiện nội bộ mà Saint không hiểu.
    - `provider.*.respond.failed`, `provider.turn.*.failed`, `provider.session.stop.failed`, `provider.task.*.failed`: Rust trả lỗi ngay cho lệnh; yêu cầu còn mở được đóng khi lượt kết thúc hoặc khi khởi động lại.
    - `turn.steered`: TypeScript chỉ hiện khi nhắn cho tác tử con; web không có đường gửi này.
  - Bảng so sánh bốn provider trong bản Rust:
  - [x] Commit, push và tạo PR (`rpc/git_actions/`, `text_generation.rs`). Xong ngày 22/12/2026.
    - Lỗi đã sửa: tin nhắn trống thành "chore: update workspace" thay vì do model viết; PR không có tiêu đề và nội dung do model viết; nối lại với `resume` chạy lại commit/push; chọn tệp để commit vẫn kéo theo tệp đã stage khác; chuyển commit sang nhánh mới vẫn để commit ở nhánh cũ; không chặn push/PR khi còn thay đổi chưa commit; bỏ qua mẫu PR và cài đặt văn phong; không báo tiến độ hook; không khoá theo repository.
    - Khác TypeScript, giữ lại: đặt tên nhánh mà không commit thì không stage; nhánh theo dõi nhánh mặc định của remote dưới tên khác dùng `git push` thường.
    - Còn lại: các RPC git ghi khác chưa dùng chung khoá theo repository; thu hồi quyền của client không dừng thao tác đang chạy.
  - [x] Cài đặt mà bản Rust bỏ qua. Xong ngày 22/12/2026.
    - `lowerProviderProcessPriority`: CLI của provider chạy ở nice 5 (Unix) hoặc `BELOW_NORMAL_PRIORITY_CLASS` (Windows, chưa chạy thử).
    - `githubInboxIncludeUpstreams`: kho của dự án theo thứ tự remote của nhánh, `remote.pushDefault`, `origin`, rồi các remote khác.
    - `backgroundCompactionEnabled` cho Codex (`background_compaction.rs`): `features.async_compaction=true` từ 0.169.0, trừ khi `config.toml` đã chọn.
    - `backgroundCompactionEnabled` cho Claude (`claude_compaction.rs`): nén một bản sao của phiên khi luồng đang nghỉ, lượt sau nối tiếp bản sao. Phiên gốc không bị đụng tới; Claude không mở được bản sao thì lượt quay về phiên gốc.
    - Khác TypeScript: CLI tự tách phiên (`--fork-session`) nên UUID được giữ; bản sao vẫn dùng được sau khi tiến trình Claude đang nghỉ hết hạn.
    - Bằng chứng: 9 test với CLI giả; một lần chạy với CLI Claude 2.1.353 thật và máy chủ model giả. Chưa chạy với model thật (W16).
  - [x] Viết commit, PR, tiêu đề và tóm tắt bằng OpenCode và model tự host (`opencode/sessions.rs`). Đã chạy OpenCode 1.18.31 và 2.6.6 thật với máy chủ model giả.
  - [x] Mục tiêu của thread (`goals.rs`): Rust trước đây chỉ lưu mục tiêu. Nay chạy hết lượt này tới lượt khác tới khi đạt, bị chặn, tạm dừng hoặc lỗi, và chạy tiếp sau khi khởi động lại server. Mục tiêu dài nằm ở tệp trong `thread-goals/`.
    - Khác TypeScript: không thử lại mỗi 500 ms.
  - [x] Mức suy nghĩ "auto" (`effort_router.rs`) được chọn theo từng tin nhắn.
  - [x] Mỗi thread chỉ có một lượt: tin nhắn gửi khi lượt trước đang khởi động hoặc đang lưu từng mở lượt thứ hai chạy song song; nút dừng lúc đó bị bỏ qua.
  - [x] Dừng riêng một tác tử con hoặc một việc nền, và chuyển việc sang chạy nền (`turn_tasks.rs`). Trước đây chỉ đổi trạng thái hiển thị, còn việc vẫn chạy và tốn hạn mức. Đã chạy 7 tình huống với CLI Claude 2.1.353 thật và máy chủ model giả.
    - Khác TypeScript: dừng tác tử con không khoá công cụ Saint của lượt cha. OpenCode không có luồng con nên không áp dụng.
  - [x] Thread kẹt ở trạng thái đang chạy được sửa khi server đang mở (`spawn_stuck_thread_watcher`, thay `ProviderRuntimeReconciler.ts`), sau hai lần kiểm tra cách nhau 15 giây.
  - [x] Câu hỏi không chặn lượt của Codex (`async_questions.rs`): thẻ câu hỏi trong câu trả lời, trả lời một lần kể cả sau khi lượt xong; xoá câu trả lời thì câu hỏi mở lại. Mới thử với app-server giả.
  - [x] Dọn tệp đính kèm (`attachment_cleanup.rs`): khi xoá thread, hoàn tác, sửa rồi gửi lại, và tệp tải lên quá hạn mà chưa gửi. Tệp mà thread khác còn dùng (bản fork) được giữ.
  - [x] Thư mục Studio mới có đủ thư mục con cùng `AGENTS.md`, `CLAUDE.md` (`studio_workspace.rs`); tệp có sẵn không bị ghi đè.
  - Không đưa sang: sao lưu database trước khi nâng cấp và lệnh `restoreMigrationBackup`. Bản Rust nâng cấp trong một transaction, nên lỗi giữa chừng để database nguyên như cũ. `betaImport.ts` và `betaOperationalIssue.ts` cũng không đưa sang vì Beta đã bỏ.

    | Việc                            | Codex                                       | Claude                               | Antigravity                       | OpenCode                                                   |
    | ------------------------------- | ------------------------------------------- | ------------------------------------ | --------------------------------- | ---------------------------------------------------------- |
    | Cách chạy                       | `codex app-server`, mỗi lượt một tiến trình | tiến trình giữ lại giữa các lượt     | ACP, mỗi lượt một tiến trình      | `opencode serve`, mỗi lượt một máy chủ, hoặc máy chủ ngoài |
    | Model                           | danh sách từ CLI                            | danh sách từ CLI                     | danh sách từ CLI                  | danh sách từ CLI, model tự host                            |
    | Mức suy nghĩ                    | có                                          | có                                   | theo từng model                   | theo `variant` của model                                   |
    | Duyệt quyền                     | thẻ duyệt, câu hỏi, kế hoạch                | thẻ duyệt, câu hỏi, kế hoạch         | thẻ duyệt, biểu mẫu, kế hoạch     | thẻ duyệt, câu hỏi, kế hoạch                               |
    | Nhắn thêm khi đang chạy (steer) | gửi thẳng vào lượt                          | gửi thẳng vào lượt                   | dừng lượt rồi gửi, như TypeScript | dừng lượt rồi gửi, như TypeScript                          |
    | Hủy                             | có                                          | có                                   | có                                | có                                                         |
    | Nối tiếp phiên                  | có                                          | có                                   | có                                | có                                                         |
    | Mức dùng                        | token, ngữ cảnh, giới hạn tài khoản         | token, ngữ cảnh, bộ nhớ đệm, chi phí | ngữ cảnh                          | token, ngữ cảnh, chi phí                                   |
    | Nén thủ công                    | có                                          | gửi `/compact`                       | không, như TypeScript             | có                                                         |
    | Nhập hội thoại                  | có                                          | có                                   | không, như TypeScript             | có                                                         |

  - [x] `ProviderRuntimeReconciler.ts` (quét 5 giây một lần để sửa lượt lệch trạng thái) không cần chuyển: trong Rust một tác vụ vừa chạy lượt vừa ghi trạng thái, và `panic = "abort"` khiến server tắt chứ không để lại lượt mồ côi. Phần còn cần là dọn khi khởi động, xem W25.
  - Xong khi: mỗi provider có bảng so sánh model, effort, approval, steer, hủy, resume và usage; khác biệt nào giữ lại thì ghi lý do.

- [x] **W23. Model tự host (Qwen 4).** Người dùng khai báo máy chủ model riêng có API tương thích OpenAI (địa chỉ, khóa, tên model) và dùng nó trong Saint qua OpenCode.
  - Xong khi: khai báo trong Settings, model hiện trong bộ chọn, một lượt chạy tới máy chủ giả đúng địa chỉ, khóa và model; khóa không lộ ra web, log hay tệp cấu hình của người dùng.
  - Đã làm (22/12/2026): `self_hosted_models.rs`, hai ô trong Settings của OpenCode, tài liệu ở `docs/providers.md`. Đã chạy OpenCode 1.18.31 thật với máy chủ giả qua một server Saint cô lập; chưa chạy với Qwen 4 thật.
  - Sửa kèm hai lỗi có sẵn: biến môi trường của từng tài khoản không được áp dụng; sửa một tài khoản OpenCode làm mất mật khẩu đã lưu.
- [x] **W25. Lỗ hổng tìm thấy khi soát lại toàn bộ dịch vụ TypeScript (22/12/2026).**
  - Hoàn tác tệp (`git_checkpoints.rs`, `checkpoint_revert.rs`): Rust bỏ qua `scope: "files"` nên nút Undo của web xoá luôn tin nhắn, để lại tệp mới tạo và ghi đè phần người dùng tự sửa. Nay chỉ gỡ thay đổi của đúng lượt đó, giữ các sửa đổi sau; không gỡ được thì không đổi gì và báo `checkpoint.revert.failed`. Quay lại một checkpoint khôi phục cả thư mục và có bản cứu hộ; thiếu checkpoint thì từ chối thay vì chỉ xoá tin nhắn. Bị chặn khi thread khác đang chạy trong cùng thư mục.
  - Mỗi lượt lưu trạng thái tệp trước khi chạy (`turn-start`, `turn/0`), nên danh sách tệp đã sửa và `getTurnDiff` không còn lẫn sửa đổi của người dùng. `getTurnDiff` báo lỗi khi thiếu checkpoint thay vì trả diff của thư mục hiện tại.
  - Khởi động sau khi server bị tắt đột ngột (`startup_recovery.rs`): đóng lượt, câu trả lời dở, yêu cầu quyền, câu hỏi và tác vụ nền còn treo.
  - Hoãn thread (`thread_snooze.rs`): tới giờ thì thread quay lại; trước đây không bao giờ.
  - Tệp đầu ra của Hub (`hub_outputs.rs`): `studio.listThreadOutputs` luôn trống; nay ghi lại tệp mỗi lượt đã tạo hoặc sửa.
  - Khác TypeScript, giữ lại: không ghi `checkpoint.revert.started`/`succeeded` vì việc hoàn tác xong trong chính lệnh gọi.
- [x] **W9. Text generation không cần đăng nhập bằng tệp** (`rpc/codex_isolation.rs`, theo `codexTextGenerationIsolation.ts`).
  - Lỗi đã sửa: Rust chép nguyên `auth.json`, gồm refresh token chỉ dùng được một lần, nên tiến trình phụ có thể làm người dùng bị đăng xuất khỏi Codex. Nay refresh token bị xoá khỏi bản sao.
  - Dùng được khóa API trong môi trường, nhà cung cấp model riêng trong `config.toml` (chỉ chép từng trường cho phép) và Amazon Bedrock với khóa trực tiếp. Tài khoản thứ hai không dùng ké khóa của tiến trình Saint. Biến proxy và chứng chỉ được chuyển tiếp.
  - Từ chối như TypeScript: tài khoản ChatGPT của tổ chức (cấu hình từ xa có thể bật lại công cụ), token còn dưới 5 phút, cấu hình Codex cấp máy, lệnh lấy khóa. Đăng nhập trong keyring vẫn không dùng được, cả ở TypeScript.
  - Mọi công cụ của Codex bị tắt. Đã chạy Codex 0.179 thật với máy chủ model giả: chỉ còn `message_user`, công cụ chỉ hiện chữ (test `real_codex_is_offered_no_tools`, bỏ qua mặc định).
- [x] **W10. Liên kết tin nhắn người dùng với lượt.** Tin nhắn người dùng có `turnId: null`; lượt nối với tin qua `pending_message_id` (`turn_messages`, `messages_and_turns` trong `repo.rs`). Quay lại checkpoint, rollback, sửa và gửi lại, và lượt check-in của coordinator đọc theo liên kết này, vẫn hiểu dữ liệu cũ có `turnId`. Tin thêm vào giữa một lượt cũng đi theo lượt đó khi bị gỡ.
- [x] **W11. Khởi động sẵn cache khám phá Claude.** Quyết định không làm: cache theo từng thư mục dự án mà lúc khởi động chưa biết, và web hỏi ngay khi mở; nạp sẵn chỉ thêm một tiến trình Claude cho mỗi lần chạy server.

### P2. Độ phủ và đối chiếu

- [x] **W12. 14 RPC chưa có ca đối chiếu.** Xong ngày 22/12/2026: `scripts/lib/forge-comparison.ts` chạy chúng với `gh`, Codex và editor giả. Không ca nào tới được GitHub, tài khoản hay quota.
  - Lỗi đã sửa: nút dùng lượt reset của Codex luôn bị khoá (thiếu `canUse`) và lượt reset có thể hiện cho nhầm tài khoản; clone dự án từ GitHub để lại thư mục dở; Inbox thiếu phần lớn dữ liệu; mở bằng editor chỉ hỗ trợ bốn editor và báo thành công khi thất bại.
- [x] **W13. 6 stream chưa nhận sự kiện.** Bốn stream (`gitLabAuth`, `orchestration`, `projects.subscribeWorkspaceChange`, `terminal`) đã có ca riêng tự kích hoạt sự kiện; chỉ lần mở không có việc gì mới im lặng, ở cả hai server. `computer.subscribeEvents` và `device.subscribeEvents` cần backend thật: xem W6 và W19.
- [x] **W14. 3 ca khác đầu vào.** Khoá nhập và SHA băm từ thư mục tạm và giờ chạy, nên bộ đối chiếu coi chúng là một. Không còn ca nào khác đầu vào.
- [x] **W15. Các ca còn lệch.** 110 ca còn lệch đã phân loại ở mục [Phân loại các ca còn lệch](#phân-loại-các-ca-còn-lệch).
  - Lỗi đã sửa: Claude thoát mà chưa trả kết quả thì lượt bị ghi là hoàn tất, nên mục tiêu và Flow có thể đi tiếp; hoạt động không có số thứ tự, nên xếp sai sau khi tải lại và `saint_read_thread_activity` trả về rỗng; thiếu phần chia ngữ cảnh theo loại; câu chữ hoạt động mục tiêu của Hub.
- [x] **W27. Biểu tượng editor thật.** `editors/icons.rs` lấy biểu tượng của ứng dụng đã cài (tệp `.desktop` và theme trên Linux, gói `.app` trên macOS, tệp `.exe` trên Windows). Không có thì trả 404 và web dùng biểu tượng sẵn của nó. Chưa chạy thử trên macOS và Windows (W17, W19).
- [x] **W28. Ngữ cảnh và MCP trực tiếp.** `claude_inspect.rs` hỏi tiến trình Claude đang sống, cả lúc nghỉ lẫn lúc chạy. Không có tiến trình thì trả cấu hình với `live: false`.
- [x] **W29. Mở PR thành thread.** `git_actions/pull_request_thread.rs`: PR từ fork có nhánh riêng `saint/pr-N/…`, remote và upstream đúng, dùng lại worktree có sẵn, từ chối khi nhánh đang mở ở thư mục chính. Chặt hơn TypeScript: không ghi đè commit chỉ có ở máy này.
  - Lỗi đã sửa: worktree của thread mới và của automation nằm ngay trong thư mục home thay vì thư mục `worktrees` của Saint. Worktree cũ của người dùng không bị di chuyển.

#### Phân loại các ca còn lệch

| Nhóm                                                                                       | Lý do                                                                                |
| ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------ |
| `computer.*`                                                                               | Bộ đối chiếu bật backend giả của TypeScript; Rust chỉ dùng driver thật (W6)          |
| `device.*`                                                                                 | Có mã `UNSUPPORTED` và câu chữ khác; hành vi thật ở W33                              |
| Config, settings, keybinding, usage, `refreshProviders`                                    | Đã bỏ các provider khác, và nhóm E giữ nguyên câu chữ                                |
| `provider.listPlugins`, `readPlugin`, `getComposerCapabilities`, `listModels`              | Rust có thêm khám phá plugin Claude và effort `auto`                                 |
| `projectAgent.updateTask` và số thứ tự hoạt động Hub sau đó                                | Lỗi TypeScript: đọc `changes()` trong `RETURNING` nên từ chối một sửa đổi hợp lệ     |
| Snapshot, `replayEvents`, `subscribeThread`, số thứ tự sự kiện, `lastKnownPr`              | Hai server ghi số lượng sự kiện khác nhau; `computerControl*` ở W5                   |
| Digest Project Agent                                                                       | Khác câu báo khi Codex chưa đăng nhập (W9)                                           |
| `automation.subscribe`, `terminal.subscribeEvents`, `gitLabAuth.subscribeEvents`           | Thứ tự hoặc số sự kiện tức thời; nội dung cuối như nhau                              |
| `economy.*`                                                                                | Số đo tức thời của từng server; xem W26                                              |
| `flow.*`, `ledger.*`, `git.status`, `terminal.open`, chẩn đoán, phiên bản, `searchEntries` | Trường Rust có thêm, hoặc đã ghi ở [Khác biệt đang giữ lại](#khác-biệt-đang-giữ-lại) |

### P3. Xác minh môi trường thật

- [x] **W30. Terminal như bản TypeScript** (`crates/saint-terminal`, `rpc/features/terminals.rs`).
  - Nội dung đã in được lưu ở `logs/terminals` và hiện lại sau khi server khởi động lại; xoá thread thì xoá theo. Trước đây Rust chỉ giữ trong bộ nhớ.
  - Đóng terminal dừng cả cây tiến trình, kể cả chương trình chạy nền bỏ qua tín hiệu dừng. Trước đây chỉ shell bị dừng.
  - Terminal đang bận, agent đang chạy, tên thread theo lệnh đầu tiên, lệnh riêng cho từng tài khoản (`codex-work`, `claude-home`) mà Settings đã hướng dẫn.
  - Đăng nhập tài khoản chạy thẳng CLI bằng đúng tài khoản đó, không gõ vào shell. `bash` không còn chạy `/etc/profile`, vốn dựng lại `PATH` và bỏ mất shim GitLab.
  - Phím gõ của một terminal được ghi đúng thứ tự gửi, dù các yêu cầu chạy song song.
  - Khác TypeScript, có chủ ý: không bọc lệnh `codex` (bản cũ đưa cho Codex một thư mục trống, Codex mới không còn hook đó); trạng thái Codex lấy từ danh sách tiến trình.
  - Chưa kiểm: Windows (W17), macOS (W19), `fish`.
- [x] **W31. Tách đăng nhập giữa các tài khoản cùng provider** (`provider_accounts.rs`).
  - Lỗi đã sửa: tài khoản Claude, Antigravity hoặc OpenCode thứ hai không có thư mục riêng chạy bằng đăng nhập của tài khoản mặc định; tài khoản Codex thứ hai không có thư mục báo "Unknown Codex account"; mức dùng của tài khoản thứ hai hiện số của tài khoản mặc định.
  - Nay lượt chat, kiểm tra trạng thái, mức dùng, nhập hội thoại, tạo văn bản, ghi âm và terminal dùng chung một nơi quyết định. Khóa có sẵn trong môi trường của Saint không lọt sang tài khoản riêng.
  - Thư mục cũ do bản Rust trước dùng trực tiếp (có `.credentials.json` hoặc `projects`) vẫn được nhận.
  - Khác TypeScript: tài khoản mặc định chỉ đặt biến môi trường vẫn dùng đăng nhập mặc định.
- [x] **W32. Tự tắt khi rảnh** (`idle_exit.rs`). Server chạy qua SSH từng tắt giữa lượt đang chạy khi không còn ai kết nối. Nay còn lượt, terminal có việc, dev server hoặc automation có lịch thì server ở lại.
- [x] **W16. Provider thật.** Xong ngày 22/12/2026 với tài khoản thật của Codex, Claude và Antigravity: lượt hoàn chỉnh, ngắt, steer, tiếp tục sau khi khởi động lại, digest Project Agent; usage với Codex và Claude.
  - Lỗi tìm thấy: steer trong lúc Claude chạy lệnh làm lượt treo mãi. Claude trả một `result` chung cho hai tin, còn Rust chờ hai. Nay mỗi tin có `uuid` và số tin đã trả lời lấy từ `user_message_uuids`. Test: `a_steer_ends_the_turn_with_its_own_result_or_with_the_prompts`.
  - OpenCode chưa chạy thật vì máy này không cài.
- [ ] **W17. Windows đóng gói.** Chạy `bun run windows-runtime:check`, bộ đối chiếu trên Windows (mục [Chạy lại trên Windows](#chạy-lại-trên-windows)) và bản cài đã ký. Source test không chứng minh hành vi Windows đóng gói. Ngày 22/12/2026: server từng không biên dịch được cho Windows (`local_servers.rs`), đã sửa; server và app desktop qua `cargo check` cho Windows và macOS từ Linux, CI kiểm việc này cho server.
- [x] **W18. Remote SSH.** Cài gói qua SSH thật, mất kết nối, kết nối lại; shim GitLab qua SSH (W22).
  - 22/12/2026: test `live_ssh_lifecycle` đạt hai lần với `sshd` thật trong container (cài gói, chạy server, chuyển tiếp cổng, mất kết nối, nối lại).
  - Lỗi đã sửa: đường dẫn data home dài làm socket dùng chung kết nối SSH vượt giới hạn độ dài.
- [ ] **W19. macOS.** Đăng nhập Claude trong Keychain: mã đã có (`provider_health` hỏi CLI tài khoản đang dùng, `provider_usage` đọc Keychain), chưa chạy thử; `device.screenshot` với simulator đang chạy và đã tắt.
- [x] **W20. Browser CI.** Đã cài Chromium và chạy đủ bốn nhóm ngày 22/12/2026: `components` 1.263 test, `chat-follow` 31, `chat-projects` 63, `chat-workflows` 161. Bảy test có kỳ vọng cũ (đa số vì còn 4 provider) đã được cập nhật và chạy lại đạt.
- [x] **W21. Tải RAM thật.** Xong ngày 22/12/2026.
  - Cấp phát ~2 GB thật (53% lên 67%, ngưỡng cảnh báo đặt 61%) trong 100 giây: bước `reproduce` giữ `ready`, không đổi revision, không tạo thread. Trả RAM thì bước chạy đúng một lần trong 10 giây.
  - `os.freemem()` của TypeScript và `MemAvailable` cho cùng số trên Linux.
- [x] **W25. Bỏ hẳn Beta (yêu cầu của người dùng, 22/12/2026).**
  - Đã xoá: app và kênh cập nhật Beta, cổng `BETA_ONLY_FEATURES`, chẩn đoán chỉ dành cho Beta, hộp thoại chào mừng và nhãn Beta, editor Pierre dự phòng, script chép dữ liệu, `BETA.md`, `docs/diagnostics.md`.
  - Mọi tính năng từng là Beta (Hub, Inbox, Tasks, Connectors, editor, Auto-fix CI, hình trong câu trả lời, Remote SSH, vệt âm thanh) luôn bật, không còn chỗ nào kiểm tra kênh.
  - Giữ lại có chủ ý: `~/.saint-beta` trong danh sách thư mục nhạy cảm bị che của Cyber Security, `install-saint.sh` gỡ gói `saint-beta` cũ, kiểm tra tag `-beta.N` lịch sử trong `migrations:check`. Không đụng dữ liệu trong `~/.saint-beta`.
- [x] **W26. Phần còn lại của Economy.** `economy.rs`: mẫu mỗi phút trong 8 giờ, `cpuPct`, RAM và CPU theo agent, tự cho agent nhàn rỗi ngủ theo `idleMinutes` (sớm hơn khi thiếu RAM), và đánh thức khi có tin nhắn.
  - Khác TypeScript, có chủ ý: chỉ Claude giữ tiến trình giữa các lượt (tối đa 30 phút), nên chỉ Claude có trạng thái nhàn rỗi để ngủ. Codex, Antigravity và OpenCode chỉ hiện khi lượt đang chạy, và thôi giữ ghế khi lượt xong.
  - Trang Economy hiển thị cả máy này lẫn các remote đang kết nối (yêu cầu của người dùng, 22/12/2026). Không có remote thì trang như cũ.
  - Chưa kiểm: số CPU trên macOS và Windows, và trang với một remote SSH thật (W17–W19).
- [x] **W24. Giao diện subagent, PWA và web, nối lại khi đổi mạng (yêu cầu của người dùng, 22/12/2026).**
  - Dòng subagent: trong khung hẹp, tên và trạng thái nằm ở hai dòng; các nút ẩn không còn chiếm chỗ. Dòng thông tin đầu trang chi tiết subagent xuống dòng khi thiếu chỗ. Dòng agent của trang Economy cũng vậy.
  - Cuộn tới subagent: thẻ ở xa chưa được vẽ thì trước đây chỉ cuộn tới vị trí ước lượng (lệch 95px trong test). Nay thẻ được căn giữa cho tới khi các hàng quanh nó đo xong.
  - Đổi mạng: `online`, đổi loại mạng (Chrome Android) hoặc mở lại app sẽ bỏ lần nối đang treo và nối lại ngay. Trình duyệt không báo gì thì sau 8 giây app hỏi server qua HTTP; server trả lời mà socket vẫn chưa mở thì nối lại. Mạng chậm bình thường vẫn được chờ 90 giây.
  - Đã xem bằng Chromium ở 390px và 1280px với server thật và dữ liệu mẫu. Chưa thử trên iPhone, PWA đã cài và đổi Wi-Fi sang 4G thật.

### Khác biệt đang giữ lại

Không sửa nếu chưa có quyết định mới. Ghi lại để không bị coi là lỗi.

| Khác biệt                                                                                                                                           | Lý do giữ                                                                    |
| --------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| Chữ hiển thị: đăng nhập trong `listProviderUsage`, thông báo và `displayName` trong `refreshProviders`, thông báo issue keybinding, thứ tự provider | Người dùng yêu cầu giữ nguyên (nhóm E)                                       |
| Mã lỗi có kiểu (`code`, `retryable`, `cause`) trên lỗi RPC, gồm `UNSUPPORTED`, `UNSUPPORTED_PLATFORM`                                               | Hợp đồng cho phép; không bỏ mã chỉ để tăng điểm                              |
| `upsertKeybinding`/`editKeybindings` trả issue thực tế                                                                                              | TypeScript gán cứng `issues: []`                                             |
| Effort mặc định `auto`, khám phá plugin Claude (`listPlugins`, `readPlugin`, `supportsPluginDiscovery`)                                             | Tính năng Rust có thêm                                                       |
| `git.status` có thêm `hasOriginRemote`, `isDefaultBranch`, `isRepo`; terminal có `cols`                                                             | Trường bổ sung hợp lệ                                                        |
| `projects.searchEntries` bỏ `parentPath` ở mục gốc                                                                                                  | Hợp đồng là chuỗi không rỗng tuỳ chọn; TypeScript trả `null` là sai hợp đồng |
| `ledger.list` trả payload thật                                                                                                                      | TypeScript trả `payload: null` dù đã lưu (export vẫn có), là lỗi TypeScript  |
| `server.getDiagnostics` báo bộ nhớ heap JS bằng 0                                                                                                   | Rust không có heap JS                                                        |
| `serverVersion`, `serverBuild`                                                                                                                      | Phiên bản khác nhau giữa hai checkout                                        |
| Thứ tự project trong snapshot khi tạo cùng mili-giây                                                                                                | Cả hai server xếp theo ID ngẫu nhiên; script đã cố định thứ tự khi so        |

## Chạy lại trên Linux

Dùng checkout TypeScript tin cậy đã cài dependencies và một thư mục tạm riêng cho kết quả.

```bash
: "${SAINT_TS_REF:?Cần đường dẫn checkout TypeScript}"
run=$(mktemp -d)
cargo build -p saint-server &&
  SAINT_COMPUTER_BACKEND=fake bun scripts/rust-contract-conformance.ts --skip-build \
    --bin "$PWD/target/debug/saint-server" --compare-server "$SAINT_TS_REF/apps/server/src/index.ts" \
    --dump "$run/compare.json" --json >"$run/results.json" 2>"$run/results.err"
```

## Chạy lại trên Windows

Dùng PowerShell từ thư mục gốc. Đặt `SAINT_TS_REF` trỏ tới thư mục gốc của checkout TypeScript tin cậy đã cài dependencies. Bản tham chiếu trước nằm ở `$env:TEMP/claude/s/221060073850/scratchpad/ref` và có thể bị dọn. Chạy trong shell thử nghiệm riêng.

```powershell
if (-not $env:SAINT_TS_REF) { throw "Set SAINT_TS_REF first" }
$ts = Join-Path $env:SAINT_TS_REF "apps/server/src/index.ts"
if (-not (Test-Path -LiteralPath $ts)) { throw "Missing TypeScript reference" }
$run = Join-Path $env:TEMP ("saint-parity-" + [guid]::NewGuid())
$env:SAINT_COMPUTER_BACKEND = "fake"
rtk cargo build -p saint-server
if ($LASTEXITCODE -ne 0) { throw "Build failed" }
rtk proxy bun scripts/rust-contract-conformance.ts --skip-build --bin target/debug/saint-server.exe --compare-server "$ts" --dump "$run-compare.json" --json > "$run-result.json" 2> "$run-result.err"
```

[Script đối chiếu](../../scripts/rust-contract-conformance.ts) có thể trả mã 1 khi còn sai lệch. Kiểm tra stderr và xác nhận JSON đầy đủ trước khi đếm. Ghép theo tên ca và phương thức, giữ thứ tự khi trùng. Phân loại `different-output` bằng cách so sánh lỗi, cấu trúc rồi giá trị trong dump. Không commit dump vì có thể chứa dữ liệu nhạy cảm.

Lần trước dùng các tệp tạm `saint-last-result.json`, `saint-last-compare.json` và `saint-last-audit.md`. Danh sách bên dưới được lưu để tiếp tục ngay cả khi các tệp này mất.

## Kiểm tra trước khi kết thúc

- Linux đợt P0–P5 qua 280 test Rust, 7.808 Vitest và 46 E2E. Bỏ qua 9 Vitest, 2 E2E Claude thật và 1 E2E chỉ chạy trên Windows. Đã kiểm tra gói Linux cục bộ, chưa kiểm tra SSH qua mạng hay Windows đóng gói.

- Mốc Windows trước đây qua 281 test Rust, 6 Vitest hợp đồng và 45 E2E. Bỏ qua 2 ca Claude thật. Lint, lint Rust, typecheck, Windows runtime và kiểm tra stub đều qua. Đã sửa định dạng `docs/plans/super-agent-plan.md` và lỗi Clippy trên Linux trong `pr_auto_fix.rs`. Cả `fmt:check` và `lint:rust` đều qua trên Linux.
- Sau khi sửa code, chạy các kiểm tra theo [AGENTS.md](../../AGENTS.md) và bộ đối chiếu. Ghi rõ ca chưa kiểm chứng, khác biệt chủ ý và bằng chứng cho từng tính năng. Chỉ đánh dấu hoàn tất khi đã kiểm tra cả tác dụng phụ, lỗi, quyền truy cập và vòng đời phiên liên quan.

## Lịch sử đối chiếu

Các đợt đo trước, mới nhất ở trên. Số liệu ở đây là bằng chứng, không phải danh sách việc.

### Chạy thật như người dùng ngày 22/12/2026

App desktop chạy trên X11 ảo và server web chạy trong trình duyệt, với home riêng và tài khoản provider thật.

| Nhóm            | Đã chạy                                                                                                                                                                         |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Chat            | Gửi, hàng đợi, steer, ngắt, plan mode, đính kèm, fork, revert, đổi tên, tiêu đề do AI viết, recap, nén ngữ cảnh, chuyển provider giữa chat, hoãn và nhắc lại, ghim tin, Notepad |
| Git             | Diff, commit do AI viết, worktree và tên branch                                                                                                                                 |
| Automation      | Tạo, chạy ngay, thread riêng và thread dùng lại                                                                                                                                 |
| Hub, flow, task | Tạo hub, giao việc, digest, chạy flow, handoff                                                                                                                                  |
| Tích hợp        | MCP, quét bảo mật, trình duyệt nhúng, chú thích trang, Computer                                                                                                                 |
| Thiết bị        | Bố cục điện thoại, khởi động lại app                                                                                                                                            |

Các tính năng Rust từng thiếu và đã thêm trong đợt này: điều kiện dừng, thời gian tối đa, chờ thread đang bận và khôi phục sau sự cố của automation (kiểm bằng test), tiêu đề và tên branch do AI viết, và các tool browser, Computer.

OpenCode 1.19.6 chạy thật với một máy chủ model tự host trả lời theo kịch bản, vì gói miễn phí đã hết lượt: danh sách model, ghi tệp, hỏi tiếp, dừng, steer, duyệt (một lần, cả phiên, từ chối, huỷ), câu hỏi, plan mode, subagent, tool của Saint, nối lại sau khi khởi động lại server, nén, lỗi 400, 401 và 429, OpenCode đứng 52 giây giữa lượt. Ngày 23/12/2026 chạy thêm với model thật (Big Pickle miễn phí): tạo tệp, duyệt tệp và lệnh, hỏi tiếp, dừng; steer thì gói miễn phí hết lượt trước khi thử xong.

Ứng dụng MCP ngoài chạy thật qua `mcp pair` và `mcp serve`: ghép cặp, mã dùng một lần, tạo task, chờ, đọc, nhắn tiếp, Computer, từ chối quyền thiếu, thu hồi.

Rà mã so với TypeScript ngày 23/12/2026, đã sửa và có test:

- **Giọng nói.** Web gửi ghi âm tới `/api/voice/transcribe`, nơi bản Rust đòi lệnh `whisper`. Nay dùng tài khoản Codex; đã chạy thật với một câu ghi âm.
- **Tải tệp lên.** Kiểm nguồn yêu cầu, không ghi đè tệp trùng tên trong workspace; thư viện hub lưu vào đúng thư mục và có lịch sử.
- **Cài đặt.** Khoá khi ghi, từ chối giá trị sai, cất `settings.json` hỏng sang bên, quyền 0600.
- **Đăng nhập Codex và Gemini.** Token làm mới được lưu với quyền 0600 và giữ liên kết `auth.json`; chưa chạy với tài khoản thật.
- **Xem trước Computer.** Server Rust không phát sự kiện nào và `/ws/computer-frames` trả 404, nên thẻ trong chat không bao giờ mở. Nay đã chạy thật: app desktop trên X11 ảo, Codex nhìn cửa sổ KCalc, thẻ mở rồi đóng theo lượt. Hai chat cùng dùng Computer sẽ thấy chung cửa sổ mới nhất.
- **Ảnh ngoài dự án.** Ảnh ở thư mục tạm, `generated_images` của Codex và brain của Antigravity hiện được trong chat; đã thử thư mục tạm với Codex thật.
- **Tải xuống và xuất chat.** Đọc thẳng từ đĩa, bỏ `.git` và `node_modules`; gói `/export` chỉ có cuộc trò chuyện, không còn dữ liệu nội bộ.
- **Biểu tượng.** Đọc biểu tượng khai trong trang của dự án; biểu tượng trang web chỉ nhận ảnh từ địa chỉ công khai, hỏi thẳng trang đó và không gửi tên miền cho Google hay DuckDuckGo như bản cũ.
- **Đã thử qua giao diện web.** Nút micro, thêm tệp vào thư viện hub, `/export`, tải thư mục từ bảng Files, biểu tượng dự án.
- **Đã thử trong cửa sổ app desktop trên X11 ảo.** Gõ `/computer-use`, thẻ xem trước mở rồi đóng theo lượt; biểu tượng dự án và biểu tượng trang web cạnh liên kết hiện đúng.

Chưa chạy thật: đăng nhập một connector (cần tài khoản và chấp nhận điều khoản của dịch vụ; vòng OAuth có test), OpenCode 2, Windows, macOS.

### Đối chiếu Linux đợt hai ngày 21/12/2026

Rust ở `f112552df` kèm các thay đổi chưa commit của đợt này. Cùng checkout TypeScript, `SAINT_COMPUTER_BACKEND=fake`, 318 ca trên 264/278 RPC.

| Kết quả               | Đầu đợt | Cuối đợt |
| --------------------- | ------: | -------: |
| Khớp hoàn toàn        |     175 |  **189** |
| Cùng lỗi              |      18 |       18 |
| Khác dữ liệu hoặc lỗi |      97 |       83 |
| Khác loại kết quả     |      19 |       19 |
| Thiếu sự kiện         |       6 |        6 |
| Khác đầu vào          |       3 |        3 |

- **Định danh và thời gian.** Event ID và activity ID là UUID trơn như TypeScript, thay cho `ev-<uuid>` và `act-<uuid>`. Mọi thời điểm gửi tới client dùng dạng `toISOString()` (mili-giây, `Z`), gồm phiên đăng nhập, lifecycle, uiSync và các thao tác server. `server.subscribeLifecycle`, `uiSync.seedIfEmpty`, `uiSync.applyOps` khớp.
- **Sự kiện miền.** `thread.created` có `sidechat*` bằng `null`, bỏ `forkSourceMessageId` khi rỗng và điền `instanceId` cho `modelSelection`. `thread.message-sent` có `attachments`, `dispatchOrigin` (mặc định `"user"`), `startsNewTurn`. `thread.turn-start-requested` có `assistantDeliveryMode`, `dispatchOrigin` và `causationEventId` trỏ tới sự kiện tin nhắn. Cuối lượt, thứ tự là `session-set`, `turn.completed`, `turn-diff-completed`, rồi activity `checkpoint.captured` mới thêm.
- **Checkpoint.** Ref checkpoint dùng dạng TypeScript `refs/saint/checkpoints/<thread ID base64url>/turn/<n>`, có test với giá trị lấy từ TypeScript. Ref cũ dạng `<thread>/<n>` được giữ nguyên. Lượt đầu sau nâng cấp so với ref cũ của lượt trước nếu chưa có ref mới, có test cho trường hợp này.
- **Danh sách thread.** Xếp theo `created_at, thread_id` tăng dần như TypeScript, thay cho `updated_at` giảm dần.
- **Chẩn đoán.** `server.getDiagnostics` liệt kê tiến trình con thật qua `ps` (tối đa 80, che tham số nhạy cảm, Windows trả rỗng như TypeScript), thay cho danh sách gán cứng rỗng. `server.getRuntimeStatus` đo thật; Tokio rảnh nên `delayMaxMs` thường bằng 0.
- **Ledger.** `ledger.export` giữ thứ tự khoá của TypeScript.
- **Automation.** Thread theo lượt có tiêu đề `"<tên> - <thời điểm>"` và `creationSource: "automation_run"`; thread `dedicated` giữ tên. Worktree vẫn thiếu (W1).
- **Script.** Thứ tự project tạo cùng mili-giây được cố định; thread Flow `flow-<hex>` được thay nhãn; PID, commit SHA, `mtimeMs`, `timestampMs` và `agentWorkMs` dương được thay nhãn theo loại. Mỗi phép chuẩn hoá có test trong `scripts/`.
- **Còn lệch chính.** Lần đo này trước khi W4 xong: vòng đời phiên Claude (W4) làm lệch số thứ tự sự kiện ở `replayEvents`, `getSnapshot`, `dispatchCommand`, `subscribeDomainEvents` và các snapshot. Computer lệch do thiếu backend giả (W6).

### Đối chiếu Linux sau đợt Flow, Provider, Config và Git ngày 21/12/2026

Rust ở `62d3cccb9` kèm các thay đổi chưa commit dưới đây. Checkout TypeScript `5061638e7` sạch. Mỗi lần chạy dùng `SAINT_COMPUTER_BACKEND=fake`, 318 ca trên 264/278 RPC.

| Kết quả               | Trước đợt | Sau đợt |
| --------------------- | --------: | ------: |
| Khớp hoàn toàn        |       164 | **175** |
| Cùng lỗi              |        18 |      18 |
| Khác dữ liệu hoặc lỗi |       107 |      97 |
| Khác loại kết quả     |        20 |      19 |
| Thiếu sự kiện         |         6 |       6 |
| Khác đầu vào          |         3 |       3 |

Hai lần đo đầu cho cùng kết quả 164 ca khớp, không có ca nào đổi trạng thái. Không còn dữ liệu từng ca của lần đo 166 trước đó để xác định hai ca đã đổi.

- **Flow.** `flow.get` và `flow.list` khớp. Revision là 5 ở cả hai server, usage có khi huỷ. Turn ID là UUID trơn như `TurnId.makeUnsafe(crypto.randomUUID())` của TypeScript, thay cho `turn-<uuid>`. ID cũ trong SQLite vẫn đọc được. Script chỉ thay khoá `tokensByThread` khi khoá khớp công thức thread của node và lần thử trong spec, rồi so số token theo có hoặc không, vì Claude thật trả số khác nhau mỗi lần.
- **Provider.** Khi không có API key hay tệp credentials, Rust đọc `account` từ phản hồi `initialize` của Claude CLI với tham số phiên khám phá (plan mode, không lưu phiên) và phân loại như `claudeAuthStatusFromSessionAccount`. Không gọi `claude auth status`, vì lệnh này có thể dùng mất refresh token một lần. Tài khoản chưa đăng nhập giờ báo `unauthenticated` và `error` như TypeScript. macOS vẫn giả định Keychain đã đăng nhập, chưa kiểm tra. `checkedAt` dùng dạng `toISOString()`.
- **Giữ khác biệt.** Effort mặc định `auto` và khám phá plugin Claude là tính năng Rust có thêm. Mã lỗi có kiểu (`code`, `retryable`) không được client đọc. Phản hồi `upsertKeybinding`/`editKeybindings` trả issue thực tế, còn TypeScript gán cứng `issues: []`.
- **Cần quyết định UI.** Câu thông báo đăng nhập trong `server.listProviderUsage`, thông báo và `displayName` trong `refreshProviders`, thông báo issue keybinding và thứ tự provider khác TypeScript. Đây là chữ hiển thị, chưa đổi.
- **Script.** Repo mẫu dùng ngày commit cố định nên SHA của hai server trùng nhau. Launcher MCP chỉ được thay khi đúng là server đang đo, pairing code được thay bằng nhãn.
- **Chưa xác minh.** `versionAdvisory` cần gọi mạng. `stats.getRecap` và `subscribeProviderStatuses` lệch theo thời điểm đo. Browser CI của `verify:fast-harness` chưa chạy vì máy thiếu Chromium của Playwright.

### Remote SSH và khôi phục Flow ngày 21/12/2026

- Shim GitLab Rust lọc thư mục shim Saint kế thừa, bỏ qua runner Node cũ và chặn vòng lặp `exec` trong cùng PID. Kiểm tra trên Linux với `git`, `glab`, `gitlab-login`, đường dẫn có khoảng trắng, alias và trường hợp thiếu chương trình thật.
- Nếu wrapper ngoài tạo PID mới, shim Rust giới hạn chuỗi ở 8 lần gọi lồng nhau và thoát mã 126 trước khi truy vấn token. Nếu không có binary thật, shim thoát mã 127. Chưa kiểm tra trên Remote SSH thực tế.
- Khi khởi động, Rust đối soát node còn chạy của Flow đã kết thúc nếu lượt cuối đã có kết quả. Kiểm tra đọc lại `flow.get` và `flow.list` sau lần đối soát thứ hai. Trong phép đo trước sửa, TypeScript nhận 20.247 token ngữ cảnh khi huỷ, Rust không nhận usage và revision tương ứng là 5 và 4. Chưa đạt tương đương ở tình huống này.
- Khi huỷ lượt Claude, Rust gửi control request `get_context_usage` (`detail: "summary"`) qua stdin đang mở, chờ tối đa 1 giây như `CLAUDE_CONTEXT_USAGE_TIMEOUT_MS`, ghi `context-window.updated` với `usedTokens` rồi mới dừng tiến trình. Flow tính usage từ activity này. Test đơn vị kiểm tra phản hồi khớp, bỏ qua dòng khác, lỗi và timeout. Đã xác nhận Claude CLI thật trả lời request này khi chưa có prompt. Lần đo 318 ca sau đó xác nhận revision và usage của Flow khớp. Lượt hoàn tất bình thường vẫn chỉ dùng `result.usage`, chưa đọc context usage như TypeScript.

### Điều kiện khởi chạy bước Flow

Đo lại trên Linux với cùng hai SHA và backend giả lập như mục bên dưới, bổ sung thay đổi chưa commit về Flow, Economy và E2E. Kết quả giữ nguyên 166/318 ca khớp, 18 cùng lỗi, 106 khác dữ liệu hoặc lỗi, 19 khác loại kết quả, 6 thiếu sự kiện và 3 khác đầu vào. Không có phản hồi Rust sai schema. Cả hai server đều cho bước đầu chạy trong lần đo này. `flow.get` và `flow.list` vẫn khác dữ liệu.

- Khi bộ lập lịch chọn bước để chạy, Rust dùng cùng ngưỡng với `economy.status`. Mặc định cảnh báo ở 85% RAM và mức nghiêm trọng ở 95%. Trên Linux, chỉ số chờ bộ nhớ PSI `some avg10` từ 10% hoặc 40% cũng kích hoạt hai mức này. Mỗi lần lập lịch chỉ lấy một mẫu RAM khi có bước cần chạy.
- Khi RAM chịu áp lực hoặc đã đạt `seatCap`, bước giữ trạng thái `ready` và lý do chờ. Không tạo worktree, thread hay tăng số lần thử. Đồng hồ Flow hiện có xét lại mỗi phút đối với run đang chạy. Nếu lý do chờ không đổi, server giữ nguyên revision của bước. Luồng này áp dụng cho quyết định `Spawn` tự động.
- Server kiểm tra lại chỗ trống giữa các bước. Một thread chỉ tính một lần dù có mặt trong runtime và SQLite. Phiên idle còn gắn với provider vẫn giữ chỗ. Hibernate hoặc dừng phiên giải phóng chỗ. `seatCap: 0` chặn mọi bước mới, `null` bỏ giới hạn số chỗ.
- Test Rust dùng mẫu RAM kiểm soát được, gọi trực tiếp bộ lập lịch sau khi tài nguyên phục hồi và kiểm tra bước chỉ khởi chạy một lần. Test WebSocket trên server độc lập đặt giới hạn 0, xác nhận bước chưa tạo thread, huỷ Flow rồi khôi phục giới hạn ban đầu. Áp lực RAM thật qua một chu kỳ đồng hồ: xem W21.

### Đối chiếu Flow và config trên Linux ngày 21/12/2026

Rust ở `7abc1d987` kèm các thay đổi chưa commit về Project Agent, usage, config và script đối chiếu. Checkout TypeScript nêu trên sạch. Mỗi lần chạy dùng `SAINT_COMPUTER_BACKEND=fake`, 318 ca trên 264/278 RPC. Không dùng kết quả này để xác nhận provider thật.

Trước sửa có 160 ca khớp. Hai lần cuối cùng có 166 ca khớp, 18 cùng lỗi, 106 khác dữ liệu hoặc lỗi, 19 khác loại kết quả, 6 thiếu sự kiện và 3 khác đầu vào. Lần cuối chạy riêng, Rust có 267 ca thành công, 51 lỗi RPC và 0 ca sai hợp đồng. Lệnh so sánh trả mã 1 khi còn sai lệch hoặc RPC chưa kiểm thử.

- **Flow.** Hai server sinh UUID riêng cho mỗi run. Script chỉ chuẩn hoá `threadId` khi ID khớp công thức của run, node và số lần thử trong phản hồi gốc. Test giữ lại ID sai, tham chiếu nhầm run, sai node, sai số lần thử và giá trị null. Khi cùng khởi chạy bước đầu, bốn ca start, pause, resume và cancel khớp nhờ thay đổi cách đo. `flow.get` và `flow.list` vẫn có thể lệch revision và usage.
- **Áp lực bộ nhớ.** Lần chạy song song với bộ kiểm tra repo ghi nhận 158 ca khớp. TypeScript để bước `reproduce` ở trạng thái `ready` vì áp lực RAM, Rust chuyển sang `running`. `tick_flow` lúc đó chưa kiểm tra điều kiện tài nguyên tương ứng với `currentFlowAdmission` trước khi khởi chạy. Lần sau khi tải giảm có 166 ca khớp, gồm hai ca Project Agent từng dao động.
- **Config.** Khi chỉ đổi keybinding, Rust giữ cảnh báo hợp lệ và không gọi CLI để lấy trạng thái provider. Sự kiện `configUpdated` có danh sách thay đổi provider rỗng như TypeScript. Snapshot ban đầu vẫn khác nội dung cảnh báo và thời điểm có dữ liệu provider. Trong lần đo thứ hai, TypeScript phát thêm `providerStatuses` sau snapshot.

### Archive Claude, Antigravity và cập nhật cấu hình

- **Transcript.** Rust đọc từng dòng JSONL tối đa 1 MiB, bỏ qua dòng lỗi và giữ timestamp tới mili giây. Trong mỗi tệp, Claude loại bản ghi lặp theo phiên, loại mẫu và ID, tính cả `toolUseResult`. Antigravity phân biệt conversation và step, tính token cache và suy luận, dùng thư mục tuỳ chọn cho archive. Test dùng transcript tổng hợp, không đọc lịch sử tài khoản thật.
- **Quota.** Cache live của Claude, Codex và Antigravity kiểm tra metadata các tệp đăng nhập trước khi dùng lại kết quả. Thay đổi đường dẫn, kích thước, thời điểm sửa hoặc tạo, hay inode trên Unix sẽ làm mất hiệu lực kết quả cũ. Nếu không đọc được metadata vì lỗi quyền, không dùng lại cache. Test kiểm tra thay đổi và xoá tệp trong TTL. Chưa xác minh keychain, thay đổi giữ nguyên metadata hoặc quota qua mạng.
- **Cấu hình.** Khi bật hoặc tắt provider qua `server.updateProvider`, lỗi lưu trả về client và không phát cập nhật. Sau khi lưu, server làm mất hiệu lực cache, gửi settings đã lọc thông tin nhạy cảm và cập nhật trạng thái provider. `server.updateSettings` dùng chung đường phát sự kiện này. Không phát danh sách rỗng khi tác vụ kiểm tra trạng thái lỗi.

### Archive Codex và restart khi đang chạy

- **Codex.** Đọc JSONL từ cuối theo khối 64 KiB, bỏ qua dòng quá 1 MiB. Xét tối đa 2.000 tệp JSONL mới sửa trong 30 ngày. Mỗi tệp đóng góp tổng tích luỹ gần nhất và các lượt tăng thêm sau tổng đó. Với log cũ chỉ có `last_token_usage`, Rust vẫn cộng các lượt. Lấy giới hạn 5 giờ và tuần từ phiên có timestamp mới nhất. Không dùng giới hạn archive để thay quota live.
- **Cache.** Test nhiều phiên dùng dữ liệu tổng hợp cho 24 giờ, 7 ngày và 30 ngày, gồm dòng hỏng, dòng quá dài, phiên quá hạn và hai thư mục Codex. Đổi thư mục dùng cache riêng. Sau TTL 30 giây, đọc lại dữ liệu trong thư mục cũ. Chưa kiểm chứng đổi tài khoản live trong cùng thư mục.
- **Coordinator đang chạy.** Test đăng ký lượt trong runtime, gọi restart và kiểm tra tín hiệu huỷ. Chỉ có `thread.session-stop-requested` trước khi provider kết thúc lượt. Không tự phát `thread.session-set`. Gửi lại request ID không phát thêm sự kiện hay tạo thêm heartbeat. Heartbeat được mô phỏng, chưa xác minh thời điểm tiến trình provider thật dừng.

### Project Agent ngày 21/12/2026

- **Đối chiếu Linux.** Rust `c5d9b14bb90a60e3383f3df964716c1142f1228f` kèm các sửa đổi chưa commit, gồm hai thay đổi dưới đây. Checkout TypeScript ở mục trên chỉ bổ sung `revision` vào `RETURNING` của `updateTask` và ghi ba số để chẩn đoán, giữ nguyên điều kiện xử lý. Với backend Computer giả lập, phân nhóm 318 ca giữ nguyên như lần đo 160 ca khớp ngay dưới. TypeScript nhận `expectedRevision = 1`, SQLite trả `revision = 2` và `changed = 0` ngay trong câu UPDATE. Bản tham chiếu báo nhầm xung đột vì dựa vào `changes()`. Danh sách activity sau đó thiếu đúng một mục `task-updated` so với Rust. Không suy ra giao dịch TypeScript đã commit từ hàng RETURNING. Subscription ghi 5 lần `wake-skipped` bên TypeScript và 4 bên Rust.
- **Cập nhật task.** Rust kiểm tra số hàng SQLite đã cập nhật và ghi task, phụ thuộc, activity cùng biên nhận trong một giao dịch. Chỉ phát sự kiện sau commit. Test ép SQLite bỏ qua UPDATE hoặc từ chối ghi activity và biên nhận, rồi kiểm tra rollback, revision cũ, gửi lại cùng yêu cầu và dùng lại request ID ở project khác.
- **Dừng goal khi mất kết nối.** Test `stop_goal_survives_ws_disconnect_and_clears_only_goal_queues` dùng WebSocket thật trên cổng loopback tạm. Test ngắt socket sau khi có activity `goal-stopped`, đợi server xác nhận mất kết nối rồi mới cho phép hoàn tất huỷ lượt. Coordinator và hai worker nhận tín hiệu huỷ. Server xoá bốn lượt chờ ở một worker đang chạy và một worker chỉ có hàng đợi. Hai lượt ngoài goal vẫn giữ nguyên thứ tự. Kết nối lại và gửi cùng request ID trả đúng kết quả đã lưu, không lặp activity hay lệnh ngắt. Đã qua 20/20 lần chạy lặp trên Linux. Test đăng ký lượt trực tiếp trong runtime, chưa kiểm chứng provider thật hoặc khôi phục sau khi tiến trình server chết.
- **Wake.** Trong `ProjectAgentService.ts` ở SHA tham chiếu, `updateGoalStatus` gửi lệnh ngắt coordinator ngay cả khi phiên rảnh. Đây là một nguồn chênh lệch một sự kiện sau `stopGoal`. Test Rust `stop_goal_audits_only_real_coordinator_interrupts_even_on_replay` chuyển các sự kiện thực từ hai lần gọi cùng request ID qua reactor theo thứ tự. Coordinator rảnh không có lệnh ngắt hay `wake-skipped`. Coordinator có lượt đang chạy nhận đúng một lệnh ngắt và một `wake-skipped`. Giữ hành vi này để tránh ghi trạng thái interrupted cho phiên rảnh.
- **Restart khi coordinator rảnh.** Test vòng đời hub chủ động giữ lại sự kiện tới khi RPC trả kết quả, rồi chuyển lần lượt `thread.session-stop-requested` và `thread.session-set` cho reactor. Số `wake-skipped` trong `recentOutcomes` tăng từ 0 lên 1 rồi 2. Gửi lại cùng request ID trả snapshot gốc, không dừng phiên hoặc chạy heartbeat lần nữa. Đây là một lịch xử lý có thể xảy ra. Số mục trong snapshot đầu phụ thuộc thời điểm reactor xử lý sự kiện.

### Cập nhật sau đợt P0–P5 ngày 21/12/2026

- **Đối chiếu Linux.** Cùng SHA và backend giả lập như đợt dưới, Rust có thêm thay đổi chưa commit cho restart và screenshot. Hai lần đo sau sửa đều có 160/318 ca khớp, 18 cùng lỗi, 111 khác dữ liệu, 20 khác kết quả, 6 không có sự kiện và 3 khác đầu vào. So với 162 ca khớp ngay trước sửa, hai ca đổi nhóm là `projectAgent.updateTask` và `projectAgent.listActivity`. Độ phủ vẫn là 264/278 RPC.
- **Revision.** Hai server đều đọc revision 1 trước khi cập nhật nhưng TypeScript báo xung đột. Bản tham chiếu trong `ProjectAgentRepository.ts` dùng `UPDATE … RETURNING changes() AS changed` và yêu cầu `changed === 1`. Thử trên Bun SQLite với bảng một hàng, nếu lệnh trước cập nhật 0 hàng thì lệnh tăng revision từ 1 lên 2 trả `changed = 0` dù `SELECT changes()` ngay sau đó trả 1. Đây là một cách tái hiện báo lỗi sai. Chưa đo trực tiếp câu lệnh trước trên kết nối của server tham chiếu.
- **Project Agent.** Khi SQLite không xoá được trạng thái phiên provider, `thread.session.stop` vẫn kết thúc lượt đã huỷ và trả lỗi. `restartCoordinator` không ghi nhận thành công hay chạy heartbeat tiếp. Test dùng trigger SQLite để tái hiện lỗi. Khi dừng goal, TypeScript có thể gửi cả lệnh ngắt phiên rảnh. Rust chỉ ngắt khi có việc đang chạy hoặc chờ. Cần tách ảnh hưởng của khác biệt này khỏi thứ tự xử lý sự kiện bất đồng bộ khi so sánh `wake-skipped`.
- **Device.** Chủ phiên có thể yêu cầu `device.screenshot` qua `xcrun simctl` với UDID cụ thể trên macOS. Chỉ giữ tệp khi có `save: true`. Linux trả `UNSUPPORTED_PLATFORM`. Test Linux dùng CLI giả lập để kiểm tra tham số, kích thước PNG, quyền tệp và dọn ảnh tạm. Chưa xác minh trên simulator thật.

### Đợt P0–P5 trên Linux ngày 21/12/2026

Rust `c5d9b14bb90a60e3383f3df964716c1142f1228f` có thay đổi chưa commit từ hai đợt digest và đợt này. Checkout TypeScript ở mục trên sạch. Hai lần đo cuối chạy 318 ca trên 264/278 RPC với `SAINT_COMPUTER_BACKEND=fake` và cùng phân nhóm từng ca. Script kiểm tra hợp đồng ghi nhận 0 ca lệch ở Rust, 5 ở TypeScript. Trong 51 lỗi RPC Rust có 34 thao tác điều khiển chưa hỗ trợ.

| Kết quả                       | Trước đợt này | Sau, cùng tập ca | Sau, mở rộng |
| ----------------------------- | ------------: | ---------------: | -----------: |
| Thành công hoặc sự kiện khớp  |           158 |              162 |          162 |
| Cùng lỗi và phản hồi lỗi khớp |            17 |               18 |           18 |
| Khác dữ liệu hoặc lỗi         |            94 |               90 |          110 |
| Khác loại kết quả             |             6 |                5 |           19 |
| Chưa có sự kiện               |             6 |                6 |            6 |
| Khác đầu vào                  |             3 |                3 |            3 |
| Tổng                          |           284 |              284 |          318 |

Trong 5 ca chuyển sang khớp, `projectAgent.updateTask` và `projectAgent.listActivity` từng dao động giữa các lần chạy. Hai ca thống kê và usage được đo lại sau khi cô lập dữ liệu. Không quy cả 5 ca cho sửa lỗi runtime.

- **P0 · Project Agent.** Chờ hoạt động của goal kế tiếp trước khi đóng stream. Cả hai server phát đúng chuỗi revision 2, 3, 4, 5, 1. Dừng goal chặn mở lại và yêu cầu ngắt các lượt đang chạy hoặc chờ của coordinator và worker còn việc. Test xác minh tín hiệu hủy của coordinator. Bảy ca overview vẫn khác thông báo đăng nhập trong `lastError`. Lần cuối restartCoordinator còn lệch lịch sử hoạt động, stream có 5 `wake-skipped` ở TypeScript và 4 ở Rust.
- **P1 · Provider và thống kê.** Cô lập D-Bus của tiến trình thử Linux và dùng cùng tên thư mục home trong hai thư mục tạm riêng. Trước đó cả hai server thấy quota Antigravity dù đã đổi HOME. Không có dữ liệu archive thì trả `null`. Các lần đọc đồng thời dùng chung kết quả theo tài khoản. Snapshot trống và thống kê profile khớp trên mẫu cô lập. Danh sách usage vẫn khác trường `detail` ở 7 provider. Giữ hỗ trợ plugin Claude và lựa chọn effort hiện tại của Rust.
- **P2 · Config và MCP.** Tạo, đổi mã ghép nối và thu hồi integration dùng giao dịch SQLite. Test gây lỗi ghi để kiểm tra rollback. Lệnh stdio phụ thuộc runtime và mã ghép nối sinh riêng. Rust vẫn trả cảnh báo keybinding không hợp lệ sau khi sửa cấu hình, trong khi TypeScript trả mảng rỗng. Không bỏ cảnh báo hay các trường Git mà hợp đồng yêu cầu.
- **P3 · Lỗi RPC.** `git.runStackedAction` đọc trạng thái trước khi bắt đầu phase. Khi thư mục không phải repo, cả hai trả cùng lỗi có nguyên nhân và một sự kiện `action_failed`. Giữ mã lỗi có kiểu cho client ở các RPC còn lại.
- **P4 · Computer và Device.** Linux chạy thêm 16 yêu cầu simulator không tồn tại và 18 thao tác với backend giả lập được chọn tường minh. Rust vẫn từ chối 34 RPC điều khiển. E2E xác minh host chỉ quan sát từ chối click. Chưa xác minh thao tác điều khiển trên máy thật.
- **P5 · Kết nối lại.** Đăng ký nhận sự kiện cùng lúc đọc snapshot dưới khóa SQLite. Khi tràn hàng đợi, gửi lại overview và đăng ký lại. Test kiểm tra lọc theo hub, giải phóng receiver khi mất kết nối, nối lại WebSocket, phát lại request cũ và giữ goal đã dừng. Snapshot chỉ chứa overview. Chưa xác minh tự phục hồi toàn bộ danh sách task và tài liệu sau mất sự kiện.

### Đợt tích hợp provider cho digest trên Linux

Cùng hai SHA ở dưới, tiếp tục trên thay đổi chưa commit của đợt đầu. Rust dùng lại `rpc/text_generation.rs` với cấu hình hiện hành. Chỉ gửi tóm tắt hoạt động, tham chiếu task và thread, số liệu bao phủ, tóm tắt trước và tiêu đề đã ghim. Không gửi nội dung tài liệu.

- Đối chiếu cuối trên Linux vẫn có 160 ca khớp, 17 cùng lỗi, 93 khác dữ liệu hoặc lỗi, 5 khác loại kết quả, 6 chưa có sự kiện và 3 khác đầu vào. Trong 7 ca overview ở đợt đầu, chỉ còn `digest.lastError` khác. TypeScript báo Codex chưa đăng nhập, Rust yêu cầu đăng nhập qua tệp cho môi trường cô lập. Chưa có ca nào trong 7 ca khớp hoàn toàn.
- Stream backfill rồi refresh đã giảm từ 2 xuống 1 `digest-upserted`, bằng TypeScript. Cả hai có 17 `activity-appended`. Rust có 4 `goal-upserted`, TypeScript có 3. Một số lần chạy trung gian còn lệch `recentOutcomes` ở restartCoordinator.
- Mỗi hub xử lý từng yêu cầu tạo digest một. Khi đầu vào và cấu hình không đổi, dùng lại kết quả trong bộ nhớ. Nếu thất bại, yêu cầu mới sau 30 giây có thể thử lại. Không giữ khóa SQLite lúc chờ CLI. Nếu dữ liệu hoặc cấu hình provider đã thay đổi khi nhận kết quả, trả `CONFLICT` để lần refresh sau dùng dữ liệu mới.
- Lỗi giữ bản tốt gần nhất và thời gian tạo. Khi chưa có bản tốt, Rust vẫn tạo tóm tắt cục bộ và ghi trạng thái `failed`. Không lưu trạng thái `running` trung gian như TypeScript.
- Test dùng CLI giả lập trên Unix cho kết quả thành công, lọc nguồn không tồn tại và từ chối kết quả cũ. Test SQLite kiểm tra giữ bản tốt khi lỗi và khôi phục sau lỗi. Chưa xác minh bằng tài khoản thật.

### Đối chiếu Linux đợt đầu ngày 21/12/2026

Rust trước sửa ở `c5d9b14bb90a60e3383f3df964716c1142f1228f`, sau sửa dùng cùng SHA với thay đổi chưa commit ở `project_agent.rs` và `repo_project_agent.rs`. Cả hai checkout sạch trước khi sửa. Bộ đối chiếu chạy 284 ca trên 230/278 RPC. Ở đợt đầu script chỉ chạy thêm 34 RPC Computer và Device trên Windows.

- Trước sửa và lần chạy cuối có cùng phân nhóm cho 284 ca gồm 160 khớp, 17 cùng lỗi, 93 khác dữ liệu hoặc lỗi, 5 khác loại kết quả, 6 chưa có sự kiện và 3 khác đầu vào. Một lần chạy trung gian có 6 ca ngoài Project Agent đổi nhóm.
- `recentOutcomes` khớp ở 6 ca từng lệch gồm refreshDigest, pause, resume, archive, unarchive và restartCoordinator. Refresh không tự ghi hoạt động `digest-updated`. Stream Rust giảm từ 18 xuống 17 sự kiện `activity-appended`.
- Ở đợt đầu, cả 6 ca trên và backfillSummaries khác đúng 4 trường digest gồm `focusItems`, `summary`, `generationState` và `lastError`. Trong môi trường cô lập, Codex của TypeScript chưa đăng nhập. Không có ca Project Agent nào chuyển nhóm. Rust phát 2 `digest-upserted`, TypeScript phát 1. Số sự kiện TypeScript dao động giữa các lần chạy. Lần cuối có 5 hoạt động `wake-skipped` so với 3 ở Rust, cả hai có 4 `goal-upserted`.
- Test hồi quy kiểm tra giữ mục đã ghim, bỏ qua `wake-skipped` khi tính phạm vi, giữ nguyên lịch sử khi refresh và xử lý tối đa 20 thread đang chờ mỗi đợt backfill, trừ thread bị loại.

### Mốc đối chiếu Windows

Đã gọi 264/278 RPC (94,96%). Một RPC có thể có nhiều ca. Độ phủ này chưa đo mức hoàn thiện tính năng.

| Kết quả                                       | Số ca |
| --------------------------------------------- | ----: |
| Thành công hoặc sự kiện khớp sau chuẩn hóa    |   160 |
| Cùng lỗi và phản hồi lỗi khớp                 |    17 |
| Cùng loại kết quả nhưng khác dữ liệu hoặc lỗi |   113 |
| Khác loại kết quả                             |    19 |
| Chưa có sự kiện                               |     6 |
| Đầu vào khác nhau                             |     3 |
| Tổng                                          |   318 |

Trong 263 ca TypeScript thành công hoặc có sự kiện và so sánh được, Rust đáp ứng 246 ca (93,54%). Trong 19 ca khác kết quả có 17 ca Computer và 2 ca Rust đọc được plugin mà TypeScript từ chối. Kiểm tra riêng theo hợp đồng ghi nhận 5 ca không đạt ở TypeScript và 0 ở Rust. Cần phân loại từng khác biệt trước khi thay đổi hành vi.

Hai đợt gần nhất giảm số ca khác dữ liệu hoặc lỗi từ 129 xuống 119 rồi 113. Đã tách debugger theo WebSocket, kiểm tra dọn tiến trình Node và sửa lỗi Git, Voice, Provider, Economy, Cyber Security. Đợt cuối có 6 ca chuyển sang cùng lỗi.

### Danh sách còn mở theo lần đo Windows trước đây

Hệ số × là số ca của cùng RPC trong nhóm. Một RPC có thể xuất hiện ở nhiều nhóm.

#### Khác cấu trúc hoặc độ dài (48)

- `automation.subscribe`
- `computer.getStatus`
- `computer.getThreadState` × 2
- `cyberSecurity.status`
- `economy.status`
- `economy.update`
- `flow.get`
- `flow.list`
- `git.status`
- `gitLabAuth.subscribeEvents`
- `ledger.list`
- `orchestration.getSnapshot`
- `orchestration.listProjectImports` × 2
- `orchestration.repairState`
- `orchestration.replayEvents`
- `projectAgent.archive`
- `projectAgent.backfillSummaries`
- `projectAgent.pause`
- `projectAgent.refreshDigest`
- `projectAgent.restartCoordinator`
- `projectAgent.resume`
- `projectAgent.subscribe`
- `projectAgent.unarchive`
- `projects.searchEntries`
- `provider.listModels`
- `provider.listPlugins`
- `server.createExternalMcpIntegration`
- `server.editKeybindings`
- `server.getConfig` × 2
- `server.getProviderUsageSnapshot`
- `server.getRuntimeStatus`
- `server.listExternalMcpIntegrations`
- `server.listProviderUsage`
- `server.readThreadDiagnostics`
- `server.refreshExternalMcpPairing`
- `server.refreshProviders`
- `server.subscribeConfig` × 2
- `server.subscribeProviderStatuses`
- `server.upsertKeybinding` × 2
- `stats.getProfileStats`
- `terminal.open`
- `terminal.restart`
- `terminal.subscribeEvents`

#### Khác giá trị (38)

- `bootstrap.negotiate`
- `flow.action` × 3
- `flow.start`
- `git.blameLine`
- `git.createDetachedWorktree`
- `git.listRecentCommits`
- `git.readFileAtRev`
- `ledger.export`
- `orchestration.dispatchCommand` × 4
- `orchestration.getShellSnapshot`
- `orchestration.getThreadDetailSnapshot`
- `orchestration.subscribeDomainEvents`
- `orchestration.subscribeShell`
- `orchestration.subscribeThread`
- `projectAgent.library.delete`
- `projectAgent.library.history`
- `projectAgent.library.mkdir` × 2
- `projectAgent.library.rename`
- `projects.runDevServer`
- `projects.subscribeDevServerEvents`
- `projects.subscribeFileChange` × 2
- `projects.subscribeWorkspaceChange`
- `provider.getComposerCapabilities`
- `provider.listAgents`
- `provider.listPlugins`
- `server.getDiagnostics`
- `server.getEnvironment`
- `server.subscribeLifecycle`
- `stats.getRecap`
- `uiSync.applyOps`
- `uiSync.seedIfEmpty`

#### Khác thông báo lỗi (7)

- `computer.performAction`
- `computer.provision`
- `computer.selectText`
- `computer.setValue`
- `device.describeUi`
- `device.list`
- `git.runStackedAction`

#### Khác metadata lỗi (20)

- `device.attach`
- `device.boot`
- `device.detach`
- `device.installApp`
- `device.keyEvent`
- `device.launchApp`
- `device.openUrl`
- `device.pressButton`
- `device.screenshot`
- `device.scrollToElement`
- `device.shutdown`
- `device.startRecording`
- `device.stopRecording`
- `device.swipe`
- `device.tap`
- `device.typeText`
- `orchestration.reconcileProviderDelivery`
- `projectAgent.resolveWorker`
- `pullRequests.setAutoFix`
- `server.editKeybindings`

#### Khác kết quả thành công hoặc thất bại (19)

- `computer.click`
- `computer.doubleClick`
- `computer.drag`
- `computer.getScreenSize`
- `computer.getState`
- `computer.hotkey`
- `computer.input.click`
- `computer.input.key`
- `computer.input.scroll`
- `computer.launchApp`
- `computer.listWindows`
- `computer.moveCursor`
- `computer.pressKey`
- `computer.rightClick`
- `computer.scroll`
- `computer.setControlEnabled`
- `computer.typeText`
- `provider.readPlugin` × 2

#### Chưa nhận sự kiện (6)

- `computer.subscribeEvents`
- `device.subscribeEvents`
- `gitLabAuth.subscribeEvents`
- `orchestration.subscribeDomainEvents`
- `projects.subscribeWorkspaceChange`
- `terminal.subscribeEvents`

#### Đầu vào khác nhau (3)

- `orchestration.importProject` × 2
- `projectAgent.library.restore`

#### RPC chưa đối chiếu (14)

- `git.summarizeDiff`
- `githubInbox.issueComment`
- `githubInbox.issueDetail`
- `projects.provisionFromGitHub`
- `pullRequests.action`
- `pullRequests.comment`
- `pullRequests.detail`
- `pullRequests.diff`
- `server.consumeCodexResetCredit`
- `server.generateAutomationIntent`
- `server.generateThreadRecap`
- `server.stopLocalServer`
- `server.updateProvider`
- `shell.openInEditor`
