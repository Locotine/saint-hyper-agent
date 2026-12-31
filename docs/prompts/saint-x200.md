# Prompt: Saint nhanh hơn và tốn ít token hơn 200 lần

Dán phần trong khung vào một chat mới, mở tại thư mục gốc của repo này. Bốn kiểu tham vọng (Speed,
Altitude, Depth, Range) lấy từ bài
[How to be more ambitious](https://felixrieseberg.com/how-to-be-more-ambitious-a-tutorial-for-humans-with-models/)
của Felix Rieseberg. Mẫu trống cho việc khác: [mau-muc-tieu-tham-vong.md](mau-muc-tieu-tham-vong.md).

x200 là đích để buộc phải đổi cách làm, không phải lời hứa. Prompt yêu cầu báo đúng con số đạt được.

```text
MỤC TIÊU
Làm Saint Hyper Agent nhanh hơn 200 lần và tốn ít hơn 200 lần token cho cùng một kết quả đúng.
Mục tiêu này hợp lý và giải được. Tối ưu 10–20% là chưa đủ: nếu một hướng không thể đi tới x200,
hãy bỏ bước đó đi thay vì làm nó nhanh hơn.

MỐC XUẤT PHÁT (đo ngày 31/12/2026, dữ liệu thật từ bản 2.0.0, 118 lượt Claude có ghi chi phí)
| Chỉ số                                   | Hiện tại        | Đích x200   |
| ---------------------------------------- | --------------- | ----------- |
| Token xử lý mỗi lượt (trung bình)        | ~2,9 triệu      | ~15 nghìn   |
| Trong đó đọc lại từ cache                | 94%             | gần 0       |
| Số lần gọi model mỗi lượt                | 12,9 (trung vị 5) | 1         |
| Ngữ cảnh mỗi lần gọi (trung vị / p90)    | 196k / 334k     | 1k / 2k phần mới |
| Chi phí mỗi lượt (trung vị)              | 0,34 USD        | 0,002 USD   |
| Thời gian một lượt (trung vị / p90)      | 54 s / 1.081 s  | 0,3 s / 5 s |
| Mở chat nặng nhất: dữ liệu gửi / server  | 16,4 MB / 0,5 s | 82 KB / 3 ms |
Đo lại các số này trước khi sửa. Nếu lệch, dùng số mới và nói rõ.

1. ALTITUDE: hỏi kết quả, đừng hỏi từng việc
Người dùng không cần "một lượt chat nhanh". Họ cần thay đổi đúng trong code, đã kiểm chứng, và biết
điều đó sớm nhất. Trả lời trước khi sửa:
- Việc nào hiện phải gọi model mà lẽ ra không cần gọi (tra cứu, chạy kiểm tra, đọc lại file, chờ lệnh)?
- Ba quyết định nào nếu đổi sẽ xoá hẳn phần lớn 2,9 triệu token, thay vì nén nó?
- Có cách làm nào tốt hơn "gửi lại cả cuộc trò chuyện ở mỗi bước" không? Chứng minh trên chính các
  chat cũ rằng cách mới vẫn ra kết quả đúng.

2. DEPTH: đi xuống tận dữ liệu và công cụ
- Bắt đầu từ dữ liệu thô: các bảng projection_thread_activities (turn.completed,
  context-window.updated, tool.*), projection_turns, orchestration_events. Chỉ đọc bản sao trong
  thư mục riêng; không ghi vào ~/.saint, không gửi nội dung chat đi đâu.
- Với mỗi lượt, tính từng token đi đâu: chỉ dẫn, mô tả công cụ, lịch sử, kết quả công cụ, suy nghĩ,
  câu trả lời. Xếp hạng theo tổng token = kích thước × số lần gọi lại sau đó.
- Dựng mô phỏng phát lại các lượt cũ. Mô phỏng phải tái tạo tổng token thật với sai số dưới 5% rồi
  mới được dùng để dự đoán một thay đổi.
- Chúng tôi tin "đọc lại cache" là phần tốn nhất. Hãy thử bác bỏ điều đó bằng tiền và bằng thời gian.
- Dùng công cụ của người làm hiệu năng: flame graph, EXPLAIN QUERY PLAN, trace của trình duyệt, đo
  p50/p95/p99. Không đoán từ việc đọc code.

3. SPEED: cùng việc, ít thời gian hơn
- Vẽ đường găng của một lượt: khởi động CLI, chờ token đầu, công cụ, chờ giữa các bước, ghi DB, vẽ
  màn hình. Chỉ sửa thứ nằm trên đường găng.
- Gộp vòng: mục tiêu là một lần gọi model cho việc đơn giản, chạy công cụ song song ở mọi chỗ độc lập.
- Mở chat chỉ gửi phần đang nhìn thấy; phần còn lại tải khi cuộn tới.
- Không để một phản hồi lớn chặn các RPC khác trên cùng kết nối.

4. RANGE: làm việc của nhiều nghề, không phải nói giọng của họ
- Kỹ sư cơ sở dữ liệu: coi ngữ cảnh như một truy vấn. Cái gì nên là chỉ mục, cái gì nên là view?
- Người làm nén video: gửi khung chính và phần thay đổi. Áp dụng cho lịch sử chat và cho giao diện.
- Người vận hành kho: hàng nào nên để sẵn trước khi có đơn (nạp trước, cache, chuẩn bị phiên)?
- Người bán khống: tìm mọi cách chứng minh con số x200 là giả. Cache còn ấm? Việc quá dễ? Bỏ bước
  kiểm tra? Câu trả lời kém hơn?

ĐÃ CÓ, KHÔNG LÀM LẠI (đọc code trước; chỉ mở rộng khi số đo cho thấy còn hụt)
| Phần                                   | Ở đâu |
| -------------------------------------- | ----- |
| Đọc/sửa/tìm file theo lô, đọc lại chỉ trả phần đổi | crates/saint-fast-tools, crates/saint-server/src/fast_tools_mcp.rs |
| Cắt bớt đầu ra shell dài               | crates/saint-server/src/rpc/orchestration/shell_output.rs |
| Rút gọn log kiểm tra                   | crates/saint-server/src/agent_gateway/check_log.rs |
| Chạy nhiều bước bằng một đoạn mã       | crates/saint-server/src/agent_gateway/code_mode |
| Chỉ lộ công cụ khi cần                 | crates/saint-server/src/agent_gateway/tool_disclosure.rs |
| Tự chọn mức suy nghĩ                   | crates/saint-server/src/rpc/orchestration/effort_router.rs, subagent_effort.rs |
| Nén khi rảnh, hỏi trước khi nạp lại chat lớn | crates/saint-server/src/rpc/orchestration/idle_compaction.rs, cache_review.rs |
| Gửi 2.000 hoạt động gần nhất, bỏ đầu ra lặp | crates/saint-sqlite/src/repo.rs (CLIENT_ACTIVITY_WINDOW) |
| Chỉ gửi phần thiếu khi mở lại chat     | thread_gap_after trong crates/saint-server/src/rpc/orchestration.rs |

GIÁM KHẢO BÊN NGOÀI (không tự chấm mình)
- Token, chi phí, tỉ lệ làm đúng: scripts/benchmark-saint.ts, cùng model và effort, --repeat 5 trở lên,
  so bằng --compare. Hỏi tôi trước khi chạy với model thật, kèm mức --max-cost-usd dự kiến.
- Độ trễ RPC và giao diện: bản sao dữ liệu thật trong sandbox không mạng, đo trước và sau trên cùng máy.
- Đúng đắn: toàn bộ test, scripts/rust-contract-conformance.ts, và một phiên mới không biết bạn đã
  làm gì để đọc diff và tìm lỗi.
- Tỉ lệ làm đúng giảm thì thay đổi đó bị loại, dù nhanh đến đâu.

RÀNG BUỘC
- Theo AGENTS.md. Không đổi giao diện khi chưa được tôi đồng ý. Migration chỉ thêm.
- Không đổi model, không hạ effort, không bỏ kiểm tra để lấy số đẹp.
- Không đụng server hay dữ liệu đang chạy của tôi. Không commit hay push khi chưa được yêu cầu.

CÁCH LÀM
1. Đo lại mốc và lập bảng token đi đâu, thời gian đi đâu.
2. Đưa ra ba hướng có thể tới x200, mỗi hướng kèm con số mô phỏng và cách nó có thể sai.
3. Làm hướng mạnh nhất tới khi chạy được trong Saint. Mỗi thay đổi có một kiểm tra hỏng trước khi sửa.
4. Đo lại. Chưa tới đích thì tìm nút thắt mới và lặp lại; bí thì đổi hướng, đừng dừng ở "không thể".
5. Kết thúc bằng bảng trước / sau / số lần cải thiện, con số thật kể cả khi chỉ là x3, và điều gì
   chặn phần còn lại.
```
