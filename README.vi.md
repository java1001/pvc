# pvc — peer version control

Công cụ quản lý source code tự host, gọn nhẹ: một binary, một key. Không cần Git, SSH hay VPN.

> **Trạng thái: thử nghiệm.** Dự án chưa được audit độc lập, nên hãy backup những gì quan trọng. Xem [SECURITY.md](SECURITY.md).

[English](README.md)

## Cài đặt

**Binary build sẵn** (macOS Apple Silicon / Intel, Linux x86_64 / ARM64), không cần cài Rust. Chọn dòng hợp với máy của bạn:

```bash
# macOS, Apple Silicon (M1–M4)
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-aarch64-apple-darwin.tar.gz | tar xz pvc
# macOS, Intel
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-x86_64-apple-darwin.tar.gz | tar xz pvc
# Linux x86_64
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-x86_64-unknown-linux-gnu.tar.gz | tar xz pvc
# Linux ARM64
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-aarch64-unknown-linux-gnu.tar.gz | tar xz pvc

sudo install -m 755 pvc /usr/local/bin/pvc && rm pvc
pvc --version
```

Mỗi bản release có file `SHA256SUMS` để kiểm tra file tải về. Binary macOS chưa được ký: nếu tải bằng trình duyệt thay vì `curl`, macOS có thể chặn không cho chạy. Khi đó chạy `xattr -d com.apple.quarantine pvc` một lần là được.

**Build từ source** (cần Rust 1.91 trở lên và trình biên dịch C cho zstd):

```bash
# macOS: xcode-select --install     Ubuntu/Debian: sudo apt install -y build-essential
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh    # nếu chưa có Rust
cargo install --git https://github.com/java1001/pvc
```

## Dùng nhanh

### A. Code đang nằm trên server

```bash
# trên server
cd /srv/myapp
pvc init                      # in ra KEY
pvc commit -m "initial"
pvc serve --port 7777

# trên laptop
mkdir myapp && cd myapp
PVC_KEY=<KEY> pvc connect --addr <IP_SERVER>:7777
pvc pull
```

### B. Code đang nằm ở laptop, thư mục trên server còn trống (hoặc chỉ có file riêng của server như `.env`)

```bash
# trên server: chỉ init, KHÔNG commit
mkdir -p /srv/myapp && cd /srv/myapp
pvc init                      # in ra KEY
pvc serve --port 7777

# trên laptop: ngay trong thư mục source có sẵn
cd ~/code/myapp
PVC_KEY=<KEY> pvc connect --addr <IP_SERVER>:7777
pvc status                    # kiểm tra những file sẽ được đẩy lên
pvc commit -m "initial import"
pvc push
```

`--addr` là tùy chọn. Nếu bỏ, pvc tìm server qua discovery/relay công cộng của iroh, cách này chạy được cả khi hai máy đều nằm sau NAT.

## Bỏ qua file (.pvcignore)

pvc đọc `.gitignore` và `.pvcignore` (cú pháp giống `.gitignore`) trong mọi thư mục. `.git/` và `.pvc/` luôn bị bỏ qua.

```gitignore
# .pvcignore
node_modules/
vendor/
dist/
*.log
.env
!.env.example
```

- Tạo file này **trước lần commit đầu tiên** rồi kiểm tra bằng `pvc status`.
- `.pvcignore` cũng được commit và đồng bộ, nên hai máy dùng chung một bộ quy tắc.
- File bị ignore trên server (ví dụ `.env` riêng của server) không bao giờ bị pvc ghi đè hay xóa: nếu một lần push định thay file đó bằng nội dung khác, push sẽ bị từ chối.
- ⚠️ **Nếu một file đã được commit rồi mới cho vào ignore, commit tiếp theo sẽ không còn file đó và lần push sau sẽ XÓA nó trên máy nhận.** Với những file như `.env`, hãy backup trước khi push.

## Chạy trên server Linux (Ubuntu/Debian)

**1. Cài đặt** (bằng user sở hữu thư mục project):

```bash
# binary build sẵn (hoặc build từ source, xem phần Cài đặt)
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-x86_64-unknown-linux-gnu.tar.gz | tar xz pvc
sudo install -m 755 pvc /usr/local/bin/pvc && rm pvc
```

**2. Mở cổng.** QUIC chạy trên **UDP**:

```bash
sudo ufw allow 7777/udp
```

Nếu nhà cung cấp VPS có firewall riêng (Security Group của AWS, firewall của DigitalOcean/Vultr/Hetzner), mở thêm **UDP 7777** ở đó.

**3. Chạy dạng service** để tự bật lại khi server khởi động lại. Lưu nội dung sau vào `/etc/systemd/system/pvc-myapp.service`, thay `deploy` bằng user của bạn và `/srv/myapp` bằng đường dẫn project:

```ini
[Unit]
Description=pvc serve for myapp
After=network-online.target
Wants=network-online.target

[Service]
User=deploy
WorkingDirectory=/srv/myapp
ExecStart=/usr/local/bin/pvc serve --port 7777
Restart=always
# chỉ cho pvc ghi vào thư mục project
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/srv/myapp
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

Sau đó:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now pvc-myapp
sudo systemctl status pvc-myapp      # phải thấy "Waiting for connections..."
journalctl -u pvc-myapp -f           # xem các lần push đến
```

- **Nhiều project:** mỗi project một service, một thư mục và một cổng riêng (7777, 7778, ...).
- **Quên key:** chạy `pvc key list` trong thư mục project trên server.
- **Gặp lỗi "would overwrite or delete local changes in: ...":** lần push sẽ ghi đè lên file vừa được sửa trực tiếp trên server, nên pvc từ chối để giữ lại bản sửa đó. Vào server chạy `pvc commit -m "server edits"`, rồi trên laptop chạy `pvc pull` (tự merge) và `pvc push`. File lạ mà push không đụng tới thì không bao giờ chặn push.
- pvc chỉ ghi file. Nếu app cần build hay restart sau khi nhận push, anh chạy các bước đó riêng.

## Deploy khi push (post-push hook)

Cho server tự build và restart app sau mỗi lần push. Trên server, tạo file `.pvc/hooks/post-push` trong thư mục project. File này có thể là bất kỳ chương trình nào chạy được, và nó chạy nền sau mỗi lần push thành công, nên `pvc push` không phải chờ build xong.

```bash
# trên server, bằng user đang chạy pvc (ví dụ: sudo -u pvc -s)
cd /srv/myapp
mkdir -p .pvc/hooks
cat > .pvc/hooks/post-push <<'EOF'
#!/bin/bash
set -e
# chỉ deploy khi main thay đổi
[ "$PVC_BRANCH" = "main" ] || exit 0
exec /opt/deploy/myapp.sh
EOF
chmod +x .pvc/hooks/post-push
pvc hook status          # phải thấy "Hook ready"
pvc hook run             # chạy thử ngay, không cần push
```

Ví dụ `/opt/deploy/myapp.sh` cho một app Python (đổi các bước build cho hợp với stack của bạn):

```bash
#!/bin/bash
set -e
cd /srv/myapp
./venv/bin/pip install -q -r requirements.txt
sudo systemctl restart myapp
echo "deployed $PVC_NEW"
```

**Biến môi trường** truyền vào hook:

| Biến | Giá trị |
|---|---|
| `PVC_EVENT` | `push` (branch) hoặc `tag` |
| `PVC_BRANCH` / `PVC_TAG` | branch hoặc tag vừa được push (biến còn lại để trống) |
| `PVC_OLD` / `PVC_NEW` | commit trước / sau khi push (`PVC_OLD` trống nếu là branch hoặc tag mới) |
| `PVC_CHECKED_OUT` | `1` nếu file trong thư mục đã được cập nhật (branch được push đang là branch hiện tại) |
| `PVC_KEY_NAME`, `PVC_NODE` | ai đã push |
| `PVC_REPO` | thư mục project (cũng là thư mục làm việc của hook) |

**Xem output ngay trên laptop:** `pvc push` chờ hook chạy và in output trực tiếp từng dòng, cuối cùng in kết quả. Nếu hook lỗi, `pvc push` kết thúc với mã lỗi.

```
$ pvc push
Push main -> 7eee756d36e3
── server hook output (Ctrl+C stops watching; the hook keeps running) ──
==> building 7eee756d36e3 pushed by laptop-hanh
==> restarting app
==> deployed OK
── server hook ok (2.5s) ──
```

`Ctrl+C` chỉ dừng việc xem log, quá trình deploy trên server vẫn chạy tiếp. Dùng `pvc push --no-wait` nếu không muốn chờ. Chỉ key rw mới xem được output của hook.

**Log:** output và kết quả của mỗi lần chạy (`ok`, `FAILED (exit N)`, hoặc `KILLED` nếu quá thời hạn 1 giờ) được lưu trong `.pvc/hook.log`. Xem bằng `pvc hooklog` trên server, hoặc `pvc hooklog --remote` ngay từ laptop. Các lần chạy cũng hiện trong `journalctl -u pvc-myapp`. Hook chạy lần lượt theo hàng đợi, không bao giờ chạy song song.

**Lưu ý:**

- **Để script deploy ngoài repo** (ví dụ `/opt/deploy/`). Script nằm trong repo thì ai có key rw cũng sửa được chỉ bằng một lần push. Riêng thư mục `.pvc/hooks/` thì không bao giờ push lên được. Tuy vậy, bước build vẫn chạy code vừa được push (`pip install`, `npm install`, `make`…), nên **key rw thực chất là quyền deploy**. Ai chỉ cần pull thì chỉ cấp key ro.
- **Restart app qua systemd service của chính app đó** (`systemctl restart myapp`), đừng dùng `nohup app &`. Tiến trình khởi động từ hook thuộc về service pvc, nên sẽ bị tắt mỗi khi pvc restart.
- **Nếu hook cần `sudo`:** chỉ cho phép đúng một lệnh cần thiết, và bỏ dòng `NoNewPrivileges=true` khỏi service pvc (dòng này chặn sudo):
  ```bash
  sudo visudo -f /etc/sudoers.d/pvc-deploy
  # thêm dòng:  pvc ALL=(root) NOPASSWD: /usr/bin/systemctl restart myapp
  ```
- Với `ProtectSystem=strict`, hook chỉ ghi được vào các đường dẫn khai báo trong `ReadWritePaths=`. Nếu bước build ghi ra chỗ khác (ví dụ `~/.cache`, `~/.npm`), thêm các đường dẫn đó vào.

## Kiểm tra kết nối (NAT traversal)

Chỉ cần một laptop và một VPS Linux là kiểm tra được pvc có kết nối được trong từng tình huống hay không. Lệnh `pvc ping` cho biết kết nối đang đi **thẳng** (UDP trực tiếp giữa hai máy sau khi hole punch qua NAT) hay đi qua **relay** (đường dự phòng, vẫn mã hóa end-to-end, chỉ chậm hơn).

### Test 1: laptop sau NAT, server có IP public

Chạy `pvc serve` trên VPS như bình thường (xem phần [Dùng nhanh](#dùng-nhanh)). Trên laptop, kết nối **không dùng** `--addr`, để pvc phải tự tìm server qua discovery:

```bash
mkdir /tmp/nat1 && cd /tmp/nat1
PVC_KEY=<KEY> pvc connect
pvc ping -n 10
pvc pull
```

### Test 2: cả hai máy đều sau NAT

Chạy server bên trong một container Docker trên VPS, không mở port nào (không dùng `-p`). Container nằm sau NAT của Docker nên không nhận được kết nối từ ngoài vào. Đây là trường hợp khó.

Trên VPS (Ubuntu; bỏ qua dòng đầu nếu đã có Docker):

```bash
apt update && apt install -y docker.io && systemctl enable --now docker
docker run -d --name pvc-nat -v /usr/local/bin/pvc:/usr/local/bin/pvc:ro ubuntu:24.04 sleep infinity
docker exec pvc-nat bash -c 'apt-get update -qq && apt-get install -y -qq ca-certificates >/dev/null'
docker exec pvc-nat bash -c 'mkdir -p /repo && cd /repo && echo hello > a.txt && pvc init && pvc commit -m init'
docker exec -w /repo pvc-nat pvc key list
docker exec -d -w /repo pvc-nat pvc serve
```

Copy KEY do lệnh `pvc key list` in ra, rồi trên laptop:

```bash
mkdir /tmp/nat2 && cd /tmp/nat2
PVC_KEY=<KEY_TỪ_DOCKER> pvc connect
pvc ping -n 10
pvc pull && cat a.txt
echo test > b.txt && pvc commit -m b && pvc push
```

`cat a.txt` phải in ra `hello`. Để kiểm tra push đã tới server, chạy `docker exec pvc-nat cat /repo/b.txt` trên VPS: phải in ra `test`.

### Test 3: NAT khó (mạng di động)

Cho laptop dùng hotspot 4G/5G của điện thoại, rồi chạy lại `pvc ping -n 10` trong `/tmp/nat2`. Nhà mạng di động thường dùng NAT nhiều lớp (CGNAT), nên hole punching có thể thất bại. Đây là cách kiểm tra đường dự phòng qua relay có hoạt động không.

### Đọc kết quả

Kết quả thật của Test 2 (laptop ở Việt Nam, server ở San Francisco):

```
Connecting to node c7ff1f9c27 using discovery (no --addr)...
Connected in 2158 ms
#1   290 ms   via relay https://usw1-1.relay.n0.iroh.link./ (rtt 770 ms)
#2   184 ms   via direct 203.0.113.10:53681 (rtt 212 ms)
#3   184 ms   via direct 203.0.113.10:53681 (rtt 209 ms)
...
Result: direct connection (no relay in the data path)
```

- **`direct`**: hole punching thành công. Kết nối thường bắt đầu qua relay rồi chuyển sang đi thẳng sau 1–2 giây, nên hãy dùng `-n 10`.
- **`relay` ở mọi dòng**: không đi thẳng được, nhưng đường dự phòng qua relay hoạt động. Mọi thứ vẫn dùng được, chỉ có độ trễ cao hơn.
- **`could not reach the remote`**: đây mới là lỗi thật. Xem output của server (`docker logs pvc-nat` với Test 2). Nếu thấy `warning: relay/discovery unreachable` nghĩa là server chưa đăng ký được với discovery: hãy kết nối bằng `--addr`, hoặc kiểm tra kết nối ra ngoài của server.

Test xong thì dọn bằng `docker rm -f pvc-nat`, và `apt remove -y docker.io` nếu chỉ cài Docker cho bài test này.

## Các lệnh

| Lệnh | Việc |
|---|---|
| `pvc init` | Tạo repo và in KEY đọc + ghi |
| `pvc serve [--port N]` | Cho máy có key pull/push vào |
| `pvc connect --key=K [--addr ip:port]` | Kết nối thư mục hiện tại tới máy kia |
| `pvc pull [branch]` | Lấy code về, tự merge nếu hai bên cùng sửa |
| `pvc push [branch]` | Đẩy commit lên (chỉ fast-forward) |
| `pvc commit -m MSG` | Snapshot toàn bộ thư mục |
| `pvc commit -m MSG a.py src/` | Chỉ commit các file/thư mục này, thay đổi khác giữ nguyên |
| `pvc ping [-n N]` | Kiểm tra kết nối: thời gian round-trip, và đang đi thẳng hay qua relay |
| `pvc status` / `pvc log` | Xem thay đổi / lịch sử kèm ngày giờ |
| `pvc diff [A] [B]` | So sánh working tree, commit, branch, `HEAD~N` |
| `pvc diff --remote` | So sánh với máy kia, không sửa gì local |
| `pvc switch <branch>` | Đổi branch (tạo mới nếu chưa có) |
| `pvc tag [tên [commit]]` / `pvc tag -d tên` | Liệt kê / tạo / xóa tag |
| `pvc push --tags` / `pvc pull --tags` | Đẩy / lấy tag |
| `pvc stash [-m msg]` | Cất tạm thay đổi chưa commit |
| `pvc stash list` / `pop [N]` / `apply [N]` / `drop [N]` | Quản lý stash |
| `pvc merge <branch>` / `--abort` | Merge branch / hủy merge (hoặc revert) dở |
| `pvc revert <commit>` | Hủy một commit, bằng một commit mới |
| `pvc revert --to <commit> [paths]` | Đưa toàn bộ file (hoặc chỉ `paths`) về phiên bản cũ, bằng một commit mới |
| `pvc key add [--name N] [--ro]` | Tạo key mới, có thể đặt tên (`--ro` = chỉ được pull) |
| `pvc key list` / `pvc key revoke <tên>` | Liệt kê / thu hồi key theo tên |
| `pvc pushlog [-n N]` | Trên server: xem ai đã push gì, mới nhất trước |
| `pvc hook status` / `pvc hook run` | Trên server: kiểm tra / chạy thử post-push hook |
| `pvc hooklog [-n N] [--remote]` | Output các lần chạy hook gần đây (`--remote`: lấy từ server đang kết nối) |
| `pvc push --no-wait` | Push mà không chờ output hook của server |

## Key và nhật ký push

Mỗi người hoặc mỗi máy nên dùng một key riêng có tên, để biết ai đã push gì và thu hồi một key mà không ảnh hưởng các key khác. Trên server:

```bash
pvc key add --name laptop-hanh          # đọc + ghi
pvc key add --name ci-server --ro       # chỉ pull
pvc key list                            # tên, quyền, đầu token, key
pvc key revoke laptop-hanh              # có hiệu lực ngay
```

Key tạo bởi `pvc init` có tên `owner`. Mỗi lần pull và push đều được in ra ở output của server (xem bằng `journalctl -u pvc-myapp -f` nếu chạy dạng service):

```
push by laptop-hanh (node f5837c9ae9): main fe44dbb9b12d -> 0c670a331310 (1 commit(s))
```

Các lần push thành công còn được lưu vào `.pvc/pushlog` trên server:

```bash
pvc pushlog            # 20 lần push gần nhất, mới nhất trước
pvc pushlog -n 100
```

Mỗi bản clone ở local có một node ID cố định (`.pvc/client.key`), nên nếu nhiều máy dùng chung một key thì vẫn phân biệt được từng máy. Log ghi lại **key** nào đã push: nếu key bị lộ, log chỉ cho biết tên key, không cho biết người thật đang dùng nó.

## Branch

Làm tính năng mới mà không ảnh hưởng tới code đang chạy trên server:

```bash
pvc switch feature-login        # tạo branch từ commit hiện tại và chuyển sang
# ...sửa code...
pvc commit -m "add login"
pvc push feature-login          # đẩy branch lên server
```

Thư mục code trên server vẫn ở `main`: push một branch khác chỉ lưu branch đó lại, app đang chạy không bị thay đổi.

Trên máy khác:

```bash
pvc pull feature-login
pvc switch feature-login
```

Xong tính năng thì gộp vào `main` rồi deploy:

```bash
pvc switch main
pvc merge feature-login
pvc push                        # lúc này file trên server mới thay đổi
```

- `pvc switch` yêu cầu không có thay đổi chưa commit, nên commit trước khi chuyển branch.
- Tên branch chỉ dùng chữ, số và `-`, `_`, `.` (không dùng `/`): đặt `feature-login`, không đặt `feature/login`.
- `pvc status` hiển thị branch hiện tại ở dòng đầu tiên.

## Merge

- Hai bên sửa khác chỗ: tự gộp, sau đó `pvc push`.
- Sửa cùng chỗ: file có dấu `<<<<<<< local / ======= / >>>>>>> remote/main`. Sửa tay rồi `pvc commit`, hoặc `pvc merge --abort` để hủy.
- Một bên xóa, một bên sửa: giữ bản sửa và báo conflict.
- File nhị phân bị sửa cả hai bên: giữ bản local và báo conflict.

## Tag

Đặt tên cho một phiên bản để sau này dễ tìm lại, so sánh hoặc rollback:

```bash
pvc tag v1.0                     # gắn tag cho commit hiện tại
pvc tag v0.9 a1b2c3              # gắn tag cho một commit cũ
pvc tag                          # liệt kê các tag
pvc push --tags                  # đẩy tag lên server
pvc pull --tags                  # lấy tag từ server về
pvc diff v1.0 HEAD --stat        # chỗ nào nhận commit thì dùng được tên tag
pvc revert --to v1.0 && pvc push # rollback server về v1.0
```

Tag trên server là bất biến: nếu server đã có một tag cùng tên trỏ vào commit khác, lệnh push tag sẽ bị từ chối. `pvc tag -d <tên>` chỉ xóa tag ở local. Mỗi lần push tag đều hiện trong `pvc pushlog`.

## Stash

Cất tạm phần đang làm dở (ví dụ để sửa gấp một lỗi), rồi lấy lại sau:

```bash
pvc stash -m "half-done feature"   # file trở về đúng commit gần nhất
# ...sửa lỗi, commit, push...
pvc stash list
pvc stash pop                      # lấy lại thay đổi (merge lên HEAD mới)
```

`pvc stash apply [N]` áp lại mà không xóa stash, `pvc stash drop [N]` xóa stash. Nếu `pop` bị conflict với commit mới, file sẽ có dấu conflict và stash vẫn được giữ cho tới khi anh `pvc stash drop`. Stash chỉ nằm trên máy anh, không bao giờ bị push lên server.

## Hoàn tác (revert)

`pvc revert` không bao giờ viết lại lịch sử: nó luôn tạo ra **một commit mới**, nên `pvc push` vẫn là fast-forward bình thường và rollback code đang chạy trên server là an toàn.

```bash
pvc revert HEAD                  # hủy commit gần nhất
pvc revert a1b2c3                # hủy một commit cũ, giữ các commit sau nó
pvc revert --to a1b2c3           # đưa toàn bộ file về đúng phiên bản a1b2c3
pvc revert --to HEAD~3 app.py    # chỉ đưa app.py (hoặc một thư mục) về bản 3 commit trước
pvc push                         # cập nhật lên server
```

Tìm commit bằng `pvc log`, xem commit đó đã thay đổi gì bằng `pvc diff <commit>~1 <commit>`.

- `pvc revert <commit>` chỉ hủy thay đổi của đúng commit đó. Nếu các commit sau cũng sửa cùng những dòng ấy, file sẽ có dấu conflict: sửa xong thì `pvc commit -m "..."`, hoặc `pvc merge --abort` để hủy.
- `pvc revert --to <commit>` đưa file về y hệt phiên bản đó (file được thêm sau phiên bản đó sẽ bị xóa). Lệnh sẽ từ chối nếu phải ghi đè lên file anh đang sửa mà chưa commit.

## Hiệu năng

So với Git 2.43 trên source thật: commit lần đầu, clone và push nhanh hơn git; dung lượng clone nhỏ hơn git ở tokio và cargo; `status` và `log` ngang git. Bảng chi tiết xem [README.md](README.md#performance).

## Bảo mật

Đường truyền mã hóa end-to-end, key xác thực luôn danh tính máy chủ, mọi file nhận về đều được kiểm tra hash và đường dẫn, pvc không bao giờ ghi qua symlink, có key read-only và thu hồi key ngay lập tức. **Ai có key đọc + ghi thì push được code vào máy anh**, nên hãy giữ key đó như giữ SSH key. Chi tiết xem [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE)
