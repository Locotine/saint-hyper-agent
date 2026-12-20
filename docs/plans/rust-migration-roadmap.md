# Roadmap chuyển Saint Server từ TypeScript sang Rust

Cập nhật ngày 21/12/2026. Mục tiêu là Rust hỗ trợ toàn bộ hành vi TypeScript mà ứng dụng cần, giữ các tính năng Rust đã có và tuân thủ [hợp đồng hiện tại](../../packages/contracts/src/rpc.ts).

## Bắt đầu phiên tiếp theo

1. Chạy lại bộ đối chiếu bên dưới trên cùng bản TypeScript tham chiếu. Ghi lại commit của hai checkout và trạng thái thay đổi chưa commit. Lần đo trước chưa lưu SHA của bản tham chiếu.
2. Ưu tiên `projectAgent.refreshDigest`. So sánh `focusItems`, `lastError` và các trường bị bỏ qua hoặc trả về `null`. Kiểm tra cùng dữ liệu qua pause, resume, archive, unarchive, restartCoordinator và subscribe. Tìm chỗ tạo dữ liệu dùng chung trước khi sửa từng RPC.
3. Thêm test hồi quy cho trường hợp xác nhận được, chạy lại cùng dữ liệu mẫu và ghi số ca chuyển nhóm. Mục tiêu ngắn hạn là xử lý 4–7 ca nếu xác nhận được sai lệch thực sự.

## Mốc đối chiếu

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
- [ ] **Lỗi RPC** — còn 7 ca khác thông báo và 20 ca khác metadata. Kiểm tra mã lỗi mà client sử dụng. Giữ lỗi có kiểu khi hợp đồng yêu cầu. Không bỏ mã UNSUPPORTED chỉ để tăng điểm.
- [ ] **Computer và Device** — lần rà mã trước ghi nhận 34 RPC luôn trả UNSUPPORTED, có giao với các nhóm bên dưới. Đối chiếu [ma trận CUA](../computer-use-cua/v2-parity-matrix.md), tách backend giả lập khỏi backend thật, kiểm tra quyền và tác dụng thực tế trước khi đánh dấu xong.
- [ ] **Bổ sung độ phủ** — đồng nhất 3 đầu vào, kích hoạt và kiểm tra thứ tự sự kiện cho 6 ca stream. Bổ sung 14 RPC chưa chạy bằng môi trường cô lập. Dùng dữ liệu thử cho thao tác ghi, tránh tiêu credit, cập nhật provider hoặc dừng server đang sử dụng.
- [ ] **Xác minh tích hợp** — kiểm tra reconnect, hủy và khôi phục phiên, OAuth MCP, provider thật và SSH. Lần trước đã kiểm tra gói Linux x64 qua WSL từ giải nén đến khởi động, health, negotiate và dừng. Còn cần xác minh đường SSH thực, mất kết nối và kết nối lại.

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

- Lần cuối qua 281 test Rust, 6 Vitest hợp đồng và 45 E2E. Bỏ qua 2 ca Claude thật. Lint, lint Rust, typecheck, Windows runtime và kiểm tra stub đều qua. `fmt:check` còn báo `docs/plans/super-agent-plan.md`.
- Sau khi sửa code, chạy các kiểm tra theo [AGENTS.md](../../AGENTS.md) và bộ đối chiếu. Ghi rõ ca chưa kiểm chứng, khác biệt chủ ý và bằng chứng cho từng tính năng. Chỉ đánh dấu hoàn tất khi đã kiểm tra cả tác dụng phụ, lỗi, quyền truy cập và vòng đời phiên liên quan.

## Danh sách còn mở theo lần đo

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
