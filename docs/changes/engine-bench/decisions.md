# Decision ledger — engine-bench (Bước 1: benchmark engine bằng replay)

| ID | Câu hỏi | Người nêu | Ai quyết | Chặn | Trạng thái | Trả lời |
|---|---|---|---|---|---|---|
| D1 | Harness viết bằng gì: crate Rust gọi thẳng `cw-core` hay Python điều khiển CLI `cw`? | Claude | user | toàn bộ plan | đã chốt | Crate Rust `cw-bench` gọi thẳng `cw-core`, không phát hành |
| D2 | Kho git nào để replay (corpus)? | Claude | user | bước sinh sự kiện | đã chốt | ripgrep + Rydex, clone lúc chạy |
| D3 | Đáp án (ground truth) cho recall@k lấy từ đâu: cài lỗi tổng hợp có seed lên dòng edit thật, hay chạy test thật ở từng commit? | Claude | user | bước đo recall | đã chốt | Cài lỗi tổng hợp có seed trên dòng edit thật; ghi rõ là cài sẵn |
| D4 | Quy mô và ngân sách thời gian: mức nhanh 10^5 (vài phút) + mức đầy đủ 10^6 chạy tay? | Claude | user | bước đo hiệu năng | đã chốt | Hai mức: nhanh ~10^5, đầy đủ ~10^6 chạy tay |
| A1 | Giả định: benchmark chỉ đọc/ghi trong thư mục dữ liệu tạm, không đụng `%LOCALAPPDATA%\ChronoWeave` thật | Claude | Claude | — | đã chốt | Siết thành AC-SAFE-01…12 sau doubt review vòng 1 |
| A2 | Giả định: kết quả chưa đưa lên README; dùng làm baseline nội bộ cho các bước tối ưu sau | Claude | user | — | đã chốt | User đã bỏ cập nhật README (2026-12-07) |
| Q1 | Bench được phép gọi `git` (đọc corpus, `git status` trong checkpoint) nhưng không spawn `cw`? | architect | Claude | slice 1 | đã chốt (mặc định kỹ thuật) | Cho phép `git`, cấm `cw` |
| Q2 | Rydex là repo riêng: baseline commit vào repo chỉ chứa số tổng hợp (không path/nội dung); `ground_truth.json` chỉ ở `runs/` bị gitignore? | architect | user | slice 6 | đã chốt | Chỉ số tổng hợp |
| Q3 | Pin ripgrep ở tag nào? Rydex mặc định HEAD và ghi SHA | architect | Claude | slice 5 | đã chốt (mặc định) | ripgrep tag `14.1.1`, ghi SHA cả hai corpus vào kết quả |
| Q4 | Tỉ lệ edit qua đường hook (có session) vs daemon (session None)? | architect | Claude | slice 5 | đã chốt (mặc định) | Slice 1–4 chỉ hook; slice 5 thêm daemon theo tỉ lệ cấu hình, ghi vào báo cáo |
| Q5 | Ngân sách thời gian cho tier full (~1e6) trên Windows? | architect | user | slice 6 | đã chốt | Tối đa 2 giờ (`--max-minutes 120`), hết giờ vẫn ghi kết quả từng phần |
| D5 | Decile/target khi corpus hết history sớm (Rydex chỉ ~5k event): hạ target smoke, hay đếm trước số event có sẵn rồi dùng `planned = min(target, estimate)`? | architect | user | slice 2 | đã chốt | Cách 2: đếm trước, `planned = min(target, estimate)` (2026-12-07) |
| S1 | Đơn giản hoá: không đặt env `CW_DATA_DIR`; truyền đường dẫn tường minh (lưu ý: `Config::load_default` CÓ gọi `data_dir()` — bench dùng defaults cố định) | Claude | Claude | slice 1 | đã chốt | |
| Q6 | Bước 1 (sửa bench trước cw-core): probe "có ngữ cảnh" ghép câu lỗi chung với gì — file stem (riêng từng episode), scope thư mục (chung nhiều episode), hay cả hai? | Claude | user | sub-plan bench-fix | đã chốt | Cả hai: "phrase + tên file có đuôi" (stem trần `__cwb_ep1` là chuỗi con của `__cwb_ep10`..) và "phrase + scope dir" (2026-12-08) |
| Q7 | Xử lý noise pass ngẫu nhiên "giải" lỗi planted qua prefix: chỉ thêm chỉ số recall đã loại ca noise (giữ nguyên event stream), hay sửa noise cho nhất quán với nội dung (đổi stream, mất so sánh với slice 3)? | Claude | user | sub-plan bench-fix | đã chốt | Giữ stream; thêm FIXED_BY recall đã loại ca noise giải (2026-12-08) |
| Q8 | Sửa FTS (bước 2): áp RRF(bm25, recency) khi nào — mọi query, chỉ khi ≥2 term, hay chỉ ở nhánh OR fallback (AND giữ recency thuần)? Ngưỡng latency `probe_fts` p95 ≤ 1.5× bench-fix? | architect + Claude | user | sub-plan fts-split slice 2 | đã chốt | AND giữ recency thuần; nhánh OR fallback xếp theo số term khớp giảm dần rồi recency (bỏ RRF: k=60 làm RRF gần như recency — dòng khớp 2/2 term chỉ thắng khi chính nó mới nhất). Ngưỡng `probe_fts` p95 ≤ 1.5× bench-fix (2026-12-08) |
