# Roadmap chuyển Saint Server từ TypeScript sang Rust

Cập nhật ngày 21/12/2026. Mục tiêu là Rust hỗ trợ toàn bộ hành vi TypeScript mà ứng dụng cần, giữ các tính năng Rust đã có và tuân thủ [hợp đồng hiện tại](../../packages/contracts/src/rpc.ts).

## Bắt đầu phiên tiếp theo

1. Dùng checkout TypeScript `5061638e784b2e0ffceea2946bc30e7baaf32e84` (ngay trước khi xóa `apps/server`) để tái hiện mốc Linux. Ghi lại SHA và thay đổi chưa commit của cả hai checkout. Mốc Windows cũ chưa lưu SHA tham chiếu.
2. Kiểm tra ngắt WebSocket thật trong lúc dừng nhiều worker, bao gồm lượt đang chờ. Đối chiếu thứ tự sự kiện khi đọc `recentOutcomes` ngay sau `restartCoordinator` riêng với tổng sự kiện sau `stopGoal`.
3. Tiếp tục so sánh dữ liệu archive có token và nhiều phiên, giới hạn Codex, TTL khi đổi tài khoản và sự kiện config. Khi được phép dùng quota, xác minh digest với provider thật.
4. Trên macOS có Xcode, kiểm tra `device.screenshot` với simulator đang chạy và đã tắt, cả khi lưu ảnh và khi chỉ lấy dữ liệu.

## Project Agent ngày 21/12/2026

- **Đối chiếu Linux.** Rust `c5d9b14bb90a60e3383f3df964716c1142f1228f` kèm các sửa đổi chưa commit, gồm hai thay đổi dưới đây. Checkout TypeScript ở mục trên chỉ bổ sung `revision` vào `RETURNING` của `updateTask` và ghi ba số để chẩn đoán, giữ nguyên điều kiện xử lý. Với backend Computer giả lập, phân nhóm 318 ca giữ nguyên như lần đo 160 ca khớp ngay dưới. TypeScript nhận `expectedRevision = 1`, SQLite trả `revision = 2` và `changed = 0` ngay trong câu UPDATE. Bản tham chiếu báo nhầm xung đột vì dựa vào `changes()`. Danh sách activity sau đó thiếu đúng một mục `task-updated` so với Rust. Không suy ra giao dịch TypeScript đã commit từ hàng RETURNING. Subscription ghi 5 lần `wake-skipped` bên TypeScript và 4 bên Rust.
- **Cập nhật task.** Rust kiểm tra số hàng SQLite đã cập nhật và ghi task, phụ thuộc, activity cùng biên nhận trong một giao dịch. Chỉ phát sự kiện sau commit. Test ép SQLite bỏ qua UPDATE hoặc từ chối ghi activity và biên nhận, rồi kiểm tra rollback, revision cũ, gửi lại cùng yêu cầu và dùng lại request ID ở project khác.
- **Dừng goal.** Server tiếp tục xử lý `stopGoal` khi tác vụ RPC bị huỷ. Test giữ khoá trước bước huỷ lượt, đợi trạng thái goal đổi rồi huỷ tác vụ gọi. Coordinator và hai worker nhận tín hiệu, phiên rảnh, task đã xong và phiên không liên quan không có sự kiện ngắt. Gửi lại yêu cầu không tạo thêm activity. Đây là test trong tiến trình với kênh huỷ, chưa kiểm chứng provider thật hay khôi phục sau khi tiến trình server chết.
- **Wake.** Trong `ProjectAgentService.ts` ở SHA tham chiếu, `updateGoalStatus` gửi lệnh ngắt coordinator ngay cả khi phiên rảnh. Đây là một nguồn chênh lệch một sự kiện sau `stopGoal`. Test Rust `stop_goal_audits_only_real_coordinator_interrupts_even_on_replay` chuyển các sự kiện thực từ hai lần gọi cùng request ID qua reactor theo thứ tự. Coordinator rảnh không có lệnh ngắt hay `wake-skipped`. Coordinator có lượt đang chạy nhận đúng một lệnh ngắt và một `wake-skipped`. Giữ hành vi này để tránh ghi trạng thái interrupted cho phiên rảnh. Test không đo thứ tự chạy bất đồng bộ của reactor khi restart.

## Cập nhật sau đợt P0–P5 ngày 21/12/2026

- **Đối chiếu Linux.** Cùng SHA và backend giả lập như đợt dưới, Rust có thêm thay đổi chưa commit cho restart và screenshot. Hai lần đo sau sửa đều có 160/318 ca khớp, 18 cùng lỗi, 111 khác dữ liệu, 20 khác kết quả, 6 không có sự kiện và 3 khác đầu vào. So với 162 ca khớp ngay trước sửa, hai ca đổi nhóm là `projectAgent.updateTask` và `projectAgent.listActivity`. Độ phủ vẫn là 264/278 RPC.
- **Revision.** Hai server đều đọc revision 1 trước khi cập nhật nhưng TypeScript báo xung đột. Bản tham chiếu trong `ProjectAgentRepository.ts` dùng `UPDATE … RETURNING changes() AS changed` và yêu cầu `changed === 1`. Thử trên Bun SQLite với bảng một hàng, nếu lệnh trước cập nhật 0 hàng thì lệnh tăng revision từ 1 lên 2 trả `changed = 0` dù `SELECT changes()` ngay sau đó trả 1. Đây là một cách tái hiện báo lỗi sai. Chưa đo trực tiếp câu lệnh trước trên kết nối của server tham chiếu.
- **Project Agent.** Khi SQLite không xoá được trạng thái phiên provider, `thread.session.stop` vẫn kết thúc lượt đã huỷ và trả lỗi. `restartCoordinator` không ghi nhận thành công hay chạy heartbeat tiếp. Test dùng trigger SQLite để tái hiện lỗi. Khi dừng goal, TypeScript có thể gửi cả lệnh ngắt phiên rảnh. Rust chỉ ngắt khi có việc đang chạy hoặc chờ. Cần tách ảnh hưởng của khác biệt này khỏi thứ tự xử lý sự kiện bất đồng bộ khi so sánh `wake-skipped`.
- **Device.** Chủ phiên có thể yêu cầu `device.screenshot` qua `xcrun simctl` với UDID cụ thể trên macOS. Chỉ giữ tệp khi có `save: true`. Linux trả `UNSUPPORTED_PLATFORM`. Test Linux dùng CLI giả lập để kiểm tra tham số, kích thước PNG, quyền tệp và dọn ảnh tạm. Chưa xác minh trên simulator thật.

## Đợt P0–P5 trên Linux ngày 21/12/2026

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

## Đợt tích hợp provider cho digest trên Linux

Cùng hai SHA ở dưới, tiếp tục trên thay đổi chưa commit của đợt đầu. Rust dùng lại `rpc/text_generation.rs` với cấu hình hiện hành. Chỉ gửi tóm tắt hoạt động, tham chiếu task và thread, số liệu bao phủ, tóm tắt trước và tiêu đề đã ghim. Không gửi nội dung tài liệu.

- Đối chiếu cuối trên Linux vẫn có 160 ca khớp, 17 cùng lỗi, 93 khác dữ liệu hoặc lỗi, 5 khác loại kết quả, 6 chưa có sự kiện và 3 khác đầu vào. Trong 7 ca overview ở đợt đầu, chỉ còn `digest.lastError` khác. TypeScript báo Codex chưa đăng nhập, Rust yêu cầu đăng nhập qua tệp cho môi trường cô lập. Chưa có ca nào trong 7 ca khớp hoàn toàn.
- Stream backfill rồi refresh đã giảm từ 2 xuống 1 `digest-upserted`, bằng TypeScript. Cả hai có 17 `activity-appended`. Rust có 4 `goal-upserted`, TypeScript có 3. Một số lần chạy trung gian còn lệch `recentOutcomes` ở restartCoordinator.
- Mỗi hub xử lý từng yêu cầu tạo digest một. Khi đầu vào và cấu hình không đổi, dùng lại kết quả trong bộ nhớ. Nếu thất bại, yêu cầu mới sau 30 giây có thể thử lại. Không giữ khóa SQLite lúc chờ CLI. Nếu dữ liệu hoặc cấu hình provider đã thay đổi khi nhận kết quả, trả `CONFLICT` để lần refresh sau dùng dữ liệu mới.
- Lỗi giữ bản tốt gần nhất và thời gian tạo. Khi chưa có bản tốt, Rust vẫn tạo tóm tắt cục bộ và ghi trạng thái `failed`. Không lưu trạng thái `running` trung gian như TypeScript.
- Test dùng CLI giả lập trên Unix cho kết quả thành công, lọc nguồn không tồn tại và từ chối kết quả cũ. Test SQLite kiểm tra giữ bản tốt khi lỗi và khôi phục sau lỗi. Chưa xác minh bằng tài khoản thật.

## Đối chiếu Linux đợt đầu ngày 21/12/2026

Rust trước sửa ở `c5d9b14bb90a60e3383f3df964716c1142f1228f`, sau sửa dùng cùng SHA với thay đổi chưa commit ở `project_agent.rs` và `repo_project_agent.rs`. Cả hai checkout sạch trước khi sửa. Bộ đối chiếu chạy 284 ca trên 230/278 RPC. Ở đợt đầu script chỉ chạy thêm 34 RPC Computer và Device trên Windows.

- Trước sửa và lần chạy cuối có cùng phân nhóm cho 284 ca gồm 160 khớp, 17 cùng lỗi, 93 khác dữ liệu hoặc lỗi, 5 khác loại kết quả, 6 chưa có sự kiện và 3 khác đầu vào. Một lần chạy trung gian có 6 ca ngoài Project Agent đổi nhóm.
- `recentOutcomes` khớp ở 6 ca từng lệch gồm refreshDigest, pause, resume, archive, unarchive và restartCoordinator. Refresh không tự ghi hoạt động `digest-updated`. Stream Rust giảm từ 18 xuống 17 sự kiện `activity-appended`.
- Ở đợt đầu, cả 6 ca trên và backfillSummaries khác đúng 4 trường digest gồm `focusItems`, `summary`, `generationState` và `lastError`. Trong môi trường cô lập, Codex của TypeScript chưa đăng nhập. Không có ca Project Agent nào chuyển nhóm. Rust phát 2 `digest-upserted`, TypeScript phát 1. Số sự kiện TypeScript dao động giữa các lần chạy. Lần cuối có 5 hoạt động `wake-skipped` so với 3 ở Rust, cả hai có 4 `goal-upserted`.
- Test hồi quy kiểm tra giữ mục đã ghim, bỏ qua `wake-skipped` khi tính phạm vi, giữ nguyên lịch sử khi refresh và xử lý tối đa 20 thread đang chờ mỗi đợt backfill, trừ thread bị loại.

## Mốc đối chiếu Windows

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

## Các đợt tiếp theo

- [ ] **Provider và thống kê** — kiểm tra nguồn cache, thời điểm refresh, trạng thái đăng nhập và cách cô lập dữ liệu mẫu ở `server.getProviderUsageSnapshot`, `server.listProviderUsage`, `stats.getProfileStats`. So sánh danh sách model, plugin và capability theo từng provider.
- [ ] **Config, MCP và Git** — so sánh snapshot với sự kiện, giá trị mặc định, trường tùy chọn và vòng đời pairing. Giữ trường Git mà hợp đồng hiện tại yêu cầu. Tách khác biệt do đường dẫn, thời gian, UUID và commit sinh riêng giữa hai lần chạy.
- [ ] **Lỗi RPC** — mốc Windows cũ có 7 ca khác thông báo và 20 ca khác metadata. Kiểm tra mã lỗi mà client sử dụng. Giữ lỗi có kiểu khi hợp đồng yêu cầu. Không bỏ mã UNSUPPORTED chỉ để tăng điểm.
- [ ] **Computer và Device** — còn 33 RPC luôn trả UNSUPPORTED (18 Computer, 15 Device), có giao với các nhóm bên dưới. Đối chiếu [ma trận CUA](../computer-use-cua/v2-parity-matrix.md), tách backend giả lập khỏi backend thật, kiểm tra quyền và tác dụng thực tế trước khi đánh dấu xong.
- [ ] **Bổ sung độ phủ** — đồng nhất 3 đầu vào, kích hoạt và kiểm tra thứ tự sự kiện cho 6 ca stream. Bổ sung 14 RPC chưa chạy bằng môi trường cô lập. Dùng dữ liệu thử cho thao tác ghi, tránh tiêu credit, cập nhật provider hoặc dừng server đang sử dụng.
- [ ] **Xác minh tích hợp** — kiểm tra reconnect, hủy và khôi phục phiên, OAuth MCP, provider thật và SSH. Lần trước đã kiểm tra gói Linux x64 qua WSL từ giải nén đến khởi động, health, negotiate và dừng. Còn cần xác minh đường SSH thực, mất kết nối và kết nối lại.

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

## Danh sách còn mở theo lần đo Windows trước đây

Hệ số × là số ca của cùng RPC trong nhóm. Một RPC có thể xuất hiện ở nhiều nhóm.

### Khác cấu trúc hoặc độ dài (48)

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

### Khác giá trị (38)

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

### Khác thông báo lỗi (7)

- `computer.performAction`
- `computer.provision`
- `computer.selectText`
- `computer.setValue`
- `device.describeUi`
- `device.list`
- `git.runStackedAction`

### Khác metadata lỗi (20)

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

### Khác kết quả thành công hoặc thất bại (19)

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

### Chưa nhận sự kiện (6)

- `computer.subscribeEvents`
- `device.subscribeEvents`
- `gitLabAuth.subscribeEvents`
- `orchestration.subscribeDomainEvents`
- `projects.subscribeWorkspaceChange`
- `terminal.subscribeEvents`

### Đầu vào khác nhau (3)

- `orchestration.importProject` × 2
- `projectAgent.library.restore`

### RPC chưa đối chiếu (14)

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
