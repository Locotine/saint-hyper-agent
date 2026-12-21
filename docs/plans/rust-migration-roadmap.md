# Roadmap chuyển Saint Server từ TypeScript sang Rust

Cập nhật ngày 21/12/2026. Mục tiêu là Rust hỗ trợ toàn bộ hành vi TypeScript mà ứng dụng cần, giữ các tính năng Rust đã có và tuân thủ [hợp đồng hiện tại](../../packages/contracts/src/rpc.ts).

## Đối chiếu Linux sau đợt Flow, Provider, Config và Git ngày 21/12/2026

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

## Remote SSH và khôi phục Flow ngày 21/12/2026

- Shim GitLab Rust lọc thư mục shim Saint kế thừa, bỏ qua runner Node cũ và chặn vòng lặp `exec` trong cùng PID. Kiểm tra trên Linux với `git`, `glab`, `gitlab-login`, đường dẫn có khoảng trắng, alias và trường hợp thiếu chương trình thật.
- Nếu wrapper ngoài tạo PID mới, shim Rust giới hạn chuỗi ở 8 lần gọi lồng nhau và thoát mã 126 trước khi truy vấn token. Nếu không có binary thật, shim thoát mã 127. Chưa kiểm tra trên Remote SSH thực tế.
- Khi khởi động, Rust đối soát node còn chạy của Flow đã kết thúc nếu lượt cuối đã có kết quả. Kiểm tra đọc lại `flow.get` và `flow.list` sau lần đối soát thứ hai. Trong phép đo trước sửa, TypeScript nhận 20.247 token ngữ cảnh khi huỷ, Rust không nhận usage và revision tương ứng là 5 và 4. Chưa đạt tương đương ở tình huống này.
- Khi huỷ lượt Claude, Rust gửi control request `get_context_usage` (`detail: "summary"`) qua stdin đang mở, chờ tối đa 1 giây như `CLAUDE_CONTEXT_USAGE_TIMEOUT_MS`, ghi `context-window.updated` với `usedTokens` rồi mới dừng tiến trình. Flow tính usage từ activity này. Test đơn vị kiểm tra phản hồi khớp, bỏ qua dòng khác, lỗi và timeout. Đã xác nhận Claude CLI thật trả lời request này khi chưa có prompt. Lần đo 318 ca sau đó xác nhận revision và usage của Flow khớp. Lượt hoàn tất bình thường vẫn chỉ dùng `result.usage`, chưa đọc context usage như TypeScript.

## Bắt đầu phiên tiếp theo

1. Dùng checkout TypeScript `5061638e784b2e0ffceea2946bc30e7baaf32e84` (ngay trước khi xóa `apps/server`) để tái hiện mốc Linux. Ghi lại SHA và thay đổi chưa commit của cả hai checkout. Mốc Windows cũ chưa lưu SHA tham chiếu.
2. Khi so sánh restart, ghi riêng snapshot RPC và overview sau khi reactor xử lý hai sự kiện dừng phiên. Khi có quyền dùng provider thật, kiểm tra lượt cũ kết thúc và heartbeat mới chạy đúng một lần.
3. Đối chiếu số phiên và định dạng các cửa sổ token của Codex, Claude và Antigravity. Kiểm tra thời điểm stream config nhận trạng thái provider đầu tiên. Kiểm tra đổi tài khoản qua keychain và khi tệp đăng nhập giữ nguyên metadata. Khi được phép dùng quota, xác minh digest với provider thật.
4. Trên macOS có Xcode, kiểm tra `device.screenshot` với simulator đang chạy và đã tắt, cả khi lưu ảnh và khi chỉ lấy dữ liệu.
5. Đối chiếu phép đo RAM khi máy chịu tải, đặc biệt khác biệt giữa `MemAvailable` trên Linux và `os.freemem()` của bản TypeScript. Kiểm tra nhiều Flow cùng giành chỗ với các phiên provider thật.

## Điều kiện khởi chạy bước Flow

Đo lại trên Linux với cùng hai SHA và backend giả lập như mục bên dưới, bổ sung thay đổi chưa commit về Flow, Economy và E2E. Kết quả giữ nguyên 166/318 ca khớp, 18 cùng lỗi, 106 khác dữ liệu hoặc lỗi, 19 khác loại kết quả, 6 thiếu sự kiện và 3 khác đầu vào. Không có phản hồi Rust sai schema. Cả hai server đều cho bước đầu chạy trong lần đo này. `flow.get` và `flow.list` vẫn khác dữ liệu.

- Khi bộ lập lịch chọn bước để chạy, Rust dùng cùng ngưỡng với `economy.status`. Mặc định cảnh báo ở 85% RAM và mức nghiêm trọng ở 95%. Trên Linux, chỉ số chờ bộ nhớ PSI `some avg10` từ 10% hoặc 40% cũng kích hoạt hai mức này. Mỗi lần lập lịch chỉ lấy một mẫu RAM khi có bước cần chạy.
- Khi RAM chịu áp lực hoặc đã đạt `seatCap`, bước giữ trạng thái `ready` và lý do chờ. Không tạo worktree, thread hay tăng số lần thử. Đồng hồ Flow hiện có xét lại mỗi phút đối với run đang chạy. Nếu lý do chờ không đổi, server giữ nguyên revision của bước. Luồng này áp dụng cho quyết định `Spawn` tự động.
- Server kiểm tra lại chỗ trống giữa các bước. Một thread chỉ tính một lần dù có mặt trong runtime và SQLite. Phiên idle còn gắn với provider vẫn giữ chỗ. Hibernate hoặc dừng phiên giải phóng chỗ. `seatCap: 0` chặn mọi bước mới, `null` bỏ giới hạn số chỗ.
- Test Rust dùng mẫu RAM kiểm soát được, gọi trực tiếp bộ lập lịch sau khi tài nguyên phục hồi và kiểm tra bước chỉ khởi chạy một lần. Test WebSocket trên server độc lập đặt giới hạn 0, xác nhận bước chưa tạo thread, huỷ Flow rồi khôi phục giới hạn ban đầu. Chưa kiểm tra áp lực RAM thật kéo dài qua một chu kỳ đồng hồ.

## Đối chiếu Flow và config trên Linux ngày 21/12/2026

Rust ở `7abc1d987` kèm các thay đổi chưa commit về Project Agent, usage, config và script đối chiếu. Checkout TypeScript nêu trên sạch. Mỗi lần chạy dùng `SAINT_COMPUTER_BACKEND=fake`, 318 ca trên 264/278 RPC. Không dùng kết quả này để xác nhận provider thật.

Trước sửa có 160 ca khớp. Hai lần cuối cùng có 166 ca khớp, 18 cùng lỗi, 106 khác dữ liệu hoặc lỗi, 19 khác loại kết quả, 6 thiếu sự kiện và 3 khác đầu vào. Lần cuối chạy riêng, Rust có 267 ca thành công, 51 lỗi RPC và 0 ca sai hợp đồng. Lệnh so sánh trả mã 1 khi còn sai lệch hoặc RPC chưa kiểm thử.

- **Flow.** Hai server sinh UUID riêng cho mỗi run. Script chỉ chuẩn hoá `threadId` khi ID khớp công thức của run, node và số lần thử trong phản hồi gốc. Test giữ lại ID sai, tham chiếu nhầm run, sai node, sai số lần thử và giá trị null. Khi cùng khởi chạy bước đầu, bốn ca start, pause, resume và cancel khớp nhờ thay đổi cách đo. `flow.get` và `flow.list` vẫn có thể lệch revision và usage.
- **Áp lực bộ nhớ.** Lần chạy song song với bộ kiểm tra repo ghi nhận 158 ca khớp. TypeScript để bước `reproduce` ở trạng thái `ready` vì áp lực RAM, Rust chuyển sang `running`. `tick_flow` lúc đó chưa kiểm tra điều kiện tài nguyên tương ứng với `currentFlowAdmission` trước khi khởi chạy. Lần sau khi tải giảm có 166 ca khớp, gồm hai ca Project Agent từng dao động.
- **Config.** Khi chỉ đổi keybinding, Rust giữ cảnh báo hợp lệ và không gọi CLI để lấy trạng thái provider. Sự kiện `configUpdated` có danh sách thay đổi provider rỗng như TypeScript. Snapshot ban đầu vẫn khác nội dung cảnh báo và thời điểm có dữ liệu provider. Trong lần đo thứ hai, TypeScript phát thêm `providerStatuses` sau snapshot.

## Archive Claude, Antigravity và cập nhật cấu hình

- **Transcript.** Rust đọc từng dòng JSONL tối đa 1 MiB, bỏ qua dòng lỗi và giữ timestamp tới mili giây. Trong mỗi tệp, Claude loại bản ghi lặp theo phiên, loại mẫu và ID, tính cả `toolUseResult`. Antigravity phân biệt conversation và step, tính token cache và suy luận, dùng thư mục tuỳ chọn cho archive. Test dùng transcript tổng hợp, không đọc lịch sử tài khoản thật.
- **Quota.** Cache live của Claude, Codex và Antigravity kiểm tra metadata các tệp đăng nhập trước khi dùng lại kết quả. Thay đổi đường dẫn, kích thước, thời điểm sửa hoặc tạo, hay inode trên Unix sẽ làm mất hiệu lực kết quả cũ. Nếu không đọc được metadata vì lỗi quyền, không dùng lại cache. Test kiểm tra thay đổi và xoá tệp trong TTL. Chưa xác minh keychain, thay đổi giữ nguyên metadata hoặc quota qua mạng.
- **Cấu hình.** Khi bật hoặc tắt provider qua `server.updateProvider`, lỗi lưu trả về client và không phát cập nhật. Sau khi lưu, server làm mất hiệu lực cache, gửi settings đã lọc thông tin nhạy cảm và cập nhật trạng thái provider. `server.updateSettings` dùng chung đường phát sự kiện này. Không phát danh sách rỗng khi tác vụ kiểm tra trạng thái lỗi.

## Archive Codex và restart khi đang chạy

- **Codex.** Đọc JSONL từ cuối theo khối 64 KiB, bỏ qua dòng quá 1 MiB. Xét tối đa 2.000 tệp JSONL mới sửa trong 30 ngày. Mỗi tệp đóng góp tổng tích luỹ gần nhất và các lượt tăng thêm sau tổng đó. Với log cũ chỉ có `last_token_usage`, Rust vẫn cộng các lượt. Lấy giới hạn 5 giờ và tuần từ phiên có timestamp mới nhất. Không dùng giới hạn archive để thay quota live.
- **Cache.** Test nhiều phiên dùng dữ liệu tổng hợp cho 24 giờ, 7 ngày và 30 ngày, gồm dòng hỏng, dòng quá dài, phiên quá hạn và hai thư mục Codex. Đổi thư mục dùng cache riêng. Sau TTL 30 giây, đọc lại dữ liệu trong thư mục cũ. Chưa kiểm chứng đổi tài khoản live trong cùng thư mục.
- **Coordinator đang chạy.** Test đăng ký lượt trong runtime, gọi restart và kiểm tra tín hiệu huỷ. Chỉ có `thread.session-stop-requested` trước khi provider kết thúc lượt. Không tự phát `thread.session-set`. Gửi lại request ID không phát thêm sự kiện hay tạo thêm heartbeat. Heartbeat được mô phỏng, chưa xác minh thời điểm tiến trình provider thật dừng.

## Project Agent ngày 21/12/2026

- **Đối chiếu Linux.** Rust `c5d9b14bb90a60e3383f3df964716c1142f1228f` kèm các sửa đổi chưa commit, gồm hai thay đổi dưới đây. Checkout TypeScript ở mục trên chỉ bổ sung `revision` vào `RETURNING` của `updateTask` và ghi ba số để chẩn đoán, giữ nguyên điều kiện xử lý. Với backend Computer giả lập, phân nhóm 318 ca giữ nguyên như lần đo 160 ca khớp ngay dưới. TypeScript nhận `expectedRevision = 1`, SQLite trả `revision = 2` và `changed = 0` ngay trong câu UPDATE. Bản tham chiếu báo nhầm xung đột vì dựa vào `changes()`. Danh sách activity sau đó thiếu đúng một mục `task-updated` so với Rust. Không suy ra giao dịch TypeScript đã commit từ hàng RETURNING. Subscription ghi 5 lần `wake-skipped` bên TypeScript và 4 bên Rust.
- **Cập nhật task.** Rust kiểm tra số hàng SQLite đã cập nhật và ghi task, phụ thuộc, activity cùng biên nhận trong một giao dịch. Chỉ phát sự kiện sau commit. Test ép SQLite bỏ qua UPDATE hoặc từ chối ghi activity và biên nhận, rồi kiểm tra rollback, revision cũ, gửi lại cùng yêu cầu và dùng lại request ID ở project khác.
- **Dừng goal khi mất kết nối.** Test `stop_goal_survives_ws_disconnect_and_clears_only_goal_queues` dùng WebSocket thật trên cổng loopback tạm. Test ngắt socket sau khi có activity `goal-stopped`, đợi server xác nhận mất kết nối rồi mới cho phép hoàn tất huỷ lượt. Coordinator và hai worker nhận tín hiệu huỷ. Server xoá bốn lượt chờ ở một worker đang chạy và một worker chỉ có hàng đợi. Hai lượt ngoài goal vẫn giữ nguyên thứ tự. Kết nối lại và gửi cùng request ID trả đúng kết quả đã lưu, không lặp activity hay lệnh ngắt. Đã qua 20/20 lần chạy lặp trên Linux. Test đăng ký lượt trực tiếp trong runtime, chưa kiểm chứng provider thật hoặc khôi phục sau khi tiến trình server chết.
- **Wake.** Trong `ProjectAgentService.ts` ở SHA tham chiếu, `updateGoalStatus` gửi lệnh ngắt coordinator ngay cả khi phiên rảnh. Đây là một nguồn chênh lệch một sự kiện sau `stopGoal`. Test Rust `stop_goal_audits_only_real_coordinator_interrupts_even_on_replay` chuyển các sự kiện thực từ hai lần gọi cùng request ID qua reactor theo thứ tự. Coordinator rảnh không có lệnh ngắt hay `wake-skipped`. Coordinator có lượt đang chạy nhận đúng một lệnh ngắt và một `wake-skipped`. Giữ hành vi này để tránh ghi trạng thái interrupted cho phiên rảnh.
- **Restart khi coordinator rảnh.** Test vòng đời hub chủ động giữ lại sự kiện tới khi RPC trả kết quả, rồi chuyển lần lượt `thread.session-stop-requested` và `thread.session-set` cho reactor. Số `wake-skipped` trong `recentOutcomes` tăng từ 0 lên 1 rồi 2. Gửi lại cùng request ID trả snapshot gốc, không dừng phiên hoặc chạy heartbeat lần nữa. Đây là một lịch xử lý có thể xảy ra. Số mục trong snapshot đầu phụ thuộc thời điểm reactor xử lý sự kiện.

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
