# pvc — peer version control

Công cụ quản lý source code tự host, gọn nhẹ: một binary, một key. Không cần Git, SSH hay VPN.

> **Trạng thái: thử nghiệm.** Dự án chưa được audit độc lập, nên hãy backup những gì quan trọng. Xem [SECURITY.md](SECURITY.md).

[English](README.md)

## Cài đặt

Cần Rust 1.91 trở lên.

```bash
git clone https://github.com/java1001/pvc && cd pvc
cargo install --path .
```

## Dùng nhanh: laptop ↔ VPS

**Trên VPS**

```bash
cd /srv/myapp
pvc init                     # in ra KEY đọc + ghi, giữ bí mật
pvc commit -m "initial"
pvc serve --port 7777        # mở cổng UDP 7777: ufw allow 7777/udp
```

**Trên laptop**

```bash
mkdir myapp && cd myapp
pvc connect --key=<KEY> --addr <IP_VPS>:7777
pvc pull
pvc commit -m "thêm tính năng"
pvc push
```

`--addr` là tùy chọn. Nếu không có, pvc tìm máy chủ qua dịch vụ discovery/relay công cộng của iroh, cách này chạy được cả khi hai máy đều nằm sau NAT. Muốn key không bị lưu trong lịch sử shell thì dùng `PVC_KEY=<KEY> pvc connect`.

## Các lệnh

| Lệnh | Việc |
|---|---|
| `pvc init` | Tạo repo và in KEY đọc + ghi |
| `pvc serve [--port N]` | Cho máy có key pull/push vào |
| `pvc connect --key=K [--addr ip:port]` | Kết nối thư mục hiện tại tới máy kia |
| `pvc pull [branch]` | Lấy code về, tự merge nếu hai bên cùng sửa |
| `pvc push [branch]` | Đẩy commit lên (chỉ fast-forward) |
| `pvc commit -m MSG` | Snapshot toàn bộ thư mục |
| `pvc status` / `pvc log` | Xem thay đổi / lịch sử kèm ngày giờ |
| `pvc diff [A] [B]` | So sánh working tree, commit, branch, `HEAD~N` |
| `pvc diff --remote` | So sánh với máy kia, không sửa gì local |
| `pvc switch <branch>` | Đổi branch (tạo mới nếu chưa có) |
| `pvc merge <branch>` / `--abort` | Merge branch / hủy merge dở |
| `pvc key add [--ro]` / `list` / `revoke <prefix>` | Quản lý key (`--ro` = chỉ được pull) |

## Merge

- Hai bên sửa khác chỗ: tự gộp, sau đó `pvc push`.
- Sửa cùng chỗ: file có dấu `<<<<<<< local / ======= / >>>>>>> remote/main`. Sửa tay rồi `pvc commit`, hoặc `pvc merge --abort` để hủy.
- Một bên xóa, một bên sửa: giữ bản sửa và báo conflict.
- File nhị phân bị sửa cả hai bên: giữ bản local và báo conflict.

## Hiệu năng

So với Git 2.43 trên source thật: commit lần đầu, clone và push nhanh hơn git; dung lượng clone nhỏ hơn git ở tokio và cargo; `status` và `log` ngang git. Bảng chi tiết xem [README.md](README.md#performance).

## Bảo mật

Đường truyền mã hóa end-to-end, key xác thực luôn danh tính máy chủ, mọi file nhận về đều được kiểm tra hash và đường dẫn, pvc không bao giờ ghi qua symlink, có key read-only và thu hồi key ngay lập tức. **Ai có key đọc + ghi thì push được code vào máy anh**, nên hãy giữ key đó như giữ SSH key. Chi tiết xem [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE)
