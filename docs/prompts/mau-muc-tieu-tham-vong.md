# Mẫu prompt: mục tiêu tham vọng

Dùng cho mọi việc. Thay phần trong `[...]`, xoá dòng không cần. Dựa trên bốn kiểu tham vọng trong bài
[How to be more ambitious](https://felixrieseberg.com/how-to-be-more-ambitious-a-tutorial-for-humans-with-models/)
của Felix Rieseberg. Ví dụ đã điền: [saint-x200.md](saint-x200.md).

| Kiểu     | Câu hỏi                                            | Hợp khi                             |
| -------- | -------------------------------------------------- | ----------------------------------- |
| Speed    | Cùng việc này, làm sao xong sớm hơn nhiều?         | Việc đã rõ, lặp lại                 |
| Altitude | Tôi muốn điều gì xảy ra sau đó?                    | Có một kết quả cuối cùng rõ ràng    |
| Depth    | Người giỏi nhất bắt đầu từ dữ liệu và công cụ nào? | Cần đúng, cần hiểu nguyên nhân      |
| Range    | Nghề khác giải bài này bằng cách nào?              | Bí ý, hoặc kết quả phải thuyết phục |

## Mẫu đầy đủ

```text
MỤC TIÊU
[Kết quả tôi muốn], đạt [con số vô lý, ví dụ 200 ms thay vì 5 s]. Mục tiêu này hợp lý và giải được.
Nếu một hướng không thể đi tới đó, đổi hướng thay vì tối ưu từng chút.

MỐC XUẤT PHÁT
[Chỉ số] hiện là [số đo thật], đo bằng [cách đo]. Đo lại trước khi làm; lệch thì dùng số mới.

ALTITUDE
Việc này để [điều sẽ xảy ra sau đó, ai quyết định gì]. Có cách nào tốt hơn hẳn việc tôi đang nhờ không?
Nếu có, chứng minh bằng [dữ liệu cũ, trường hợp thật].

DEPTH
- Bắt đầu từ dữ liệu thô: [nguồn], không phải từ bản tóm tắt của tôi.
- Dùng đúng phương pháp và công cụ người giỏi nhất trong [lĩnh vực] dùng, không chỉ dùng từ ngữ của họ.
- Chúng tôi tin rằng [giả thuyết]. Hãy thử bác bỏ nó.

SPEED
Tìm bước chậm nhất trên đường găng. Bỏ, gộp hoặc chạy song song trước khi làm nó nhanh hơn.

RANGE
Mô tả việc này bằng động từ: [ví dụ "giúp người bận tin và quyết định", không phải "làm slide"].
Rồi làm điều [2–3 nghề khác, trong đó một người cố phá kết quả] sẽ làm. Đừng nói giọng của họ.

GIÁM KHẢO BÊN NGOÀI
Không tự chấm. Kết quả đúng khi [test, công cụ đo, dữ liệu chưa từng thấy, một phiên mới không biết
bạn đã làm gì] xác nhận.

RÀNG BUỘC
- Có quyền dùng: [máy, thư mục, công cụ, dữ liệu].
- Không được: [điều cấm]. Hỏi tôi trước khi [tốn tiền, xoá, gửi đi, công bố].
- Đã có, không làm lại: [danh sách].

BÁO CÁO
Bảng trước / sau / số lần cải thiện, cách kiểm chứng, và điều gì chặn phần chưa đạt. Báo số thật.
```

## Mẫu ngắn: nâng cấp một yêu cầu có sẵn

```text
Đây là yêu cầu của tôi: [yêu cầu].

Tôi muốn nó sâu hơn, không phải dài hơn. Trước khi làm, trả lời:
1. Người giỏi nhất trong nghề này sẽ làm gì mà tôi chưa hỏi?
2. Họ bắt đầu từ dữ liệu thô nào?
3. Họ dùng phương pháp và công cụ cụ thể nào?
4. Ngoài bạn và tôi, điều gì chứng minh được kết quả là đúng?
Rồi viết lại yêu cầu của tôi theo các câu trả lời đó và chờ tôi đồng ý.
```

## Khi nào không nên dùng

- Việc nhỏ, rõ ràng: cứ nhờ thẳng.
- Agent không có máy, dữ liệu hoặc công cụ để tự kiểm chứng: cấp những thứ đó trước.
- Mục tiêu quá mơ hồ như "hãy kiếm tiền": cần một kết quả đo được.
