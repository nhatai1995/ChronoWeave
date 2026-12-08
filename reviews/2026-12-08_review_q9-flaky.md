# Review — Q9: sửa rồi revert hết → resolved_flaky (2026-12-08)

Phạm vi: `cw-core/src/graph.rs` (`resolve_prior_failures`), `cw-bench/src/quality.rs` (`score_edges`, `status_of`), `cw-core/tests/edge_quality.rs`. Review inline (diff < 50 dòng, logic thuần).

## Đã kiểm
- `net_effective_revs` đã bỏ rev `excluded`, nên `effective.is_empty()` bao trọn điều kiện cũ "mọi rev bị excluded". Không còn nhánh nào bị mất.
- Hash không rõ (`None`) không bao giờ được coi là "quay về", nên ca file thành binary/quá lớn vẫn `resolved`. Test `an_edit_to_unknown_content_still_counts_as_a_fix`.
- Scorer: chỉ noise pass mới đánh flaky được lỗi planted (pass planted luôn sau H2 ≠ H0; fingerprint episode khác không khớp prefix vì `LIKE "<fp> %"` cần dấu cách).

## Important (đã sửa trong cùng thay đổi)
- Bench không nhận ra lỗi planted bị noise "cướp" khi đường cướp là đánh flaky (không cạnh) → test `noise_pass_with_a_prefix_fingerprint_steals_the_planted_failure` đỏ. Sửa: scorer đọc thêm `status`.

## Nit (có từ trước, không sửa)
- Nhánh flaky chỉ đánh dấu lỗi gần nhất; các lỗi cũ hơn cùng fingerprint vẫn `failed`.

## Kiểm chứng
- `cargo test --workspace` 162 pass; clippy `-D warnings` sạch.
- Smoke `q9-flaky-a` trùng `fail-path-a`.
