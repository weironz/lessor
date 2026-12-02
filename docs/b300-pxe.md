# 按 MAC 为 B300 批量 PXE 安装 Ubuntu Server

本例面向 B300 的 x86-64 UEFI IPv4 PXE 网卡。lessord 下发地址和启动文件，TFTP 供应 Ubuntu 签名 shim、网络版 GRUB、内核及 initrd，Nginx 供应同一份 Ubuntu Server 24.04 LTS amd64 ISO 和每台主机的 NoCloud 配置。首轮在 `machines` 中只列一台已确认可重装的服务器。名单内的机器从指定网口选择 PXE 后，GRUB 默认等待 5 秒，再执行无人值守安装。该流程会清空清单指定的整块磁盘。[Ubuntu 的 amd64 网络安装说明](https://ubuntu.com/server/docs/how-to/installation/how-to-netboot-the-server-installer-on-amd64/)

## 1. 填装机清单和测试 VLAN

在装有 Docker Compose v2、Python 3、Rust 和 Bun 的 Linux 主机上，从仓库根目录开始。在同一个 Bash 会话里先编译本次要验收的 lessord，并将其加入该会话的搜索路径。Ubuntu 24.04 amd64 主机准备镜像最方便。

```bash
set -euo pipefail
(cd ui && bun install --frozen-lockfile && bun run build)
cargo build --locked --release -p lessord
export PATH="$(realpath "${CARGO_TARGET_DIR:-target}/release"):$PATH"
lessord --version
EXAMPLE="$PWD/examples/b300-pxe"
WORK=$(mktemp -d)
export PXE_STAGE="$WORK/stage"
cp "$EXAMPLE/"*.example.json "$WORK/"
cp "$WORK/site.example.json" "$WORK/site.json"
${EDITOR:-vi} "$WORK/site.json"
${EDITOR:-vi} "$WORK/b300-01.example.json"
python3 "$EXAMPLE/render.py" "$WORK/site.json" "$PXE_STAGE"
cat "$PXE_STAGE/lessor.json" "$PXE_STAGE/tftp/grub/grub.cfg"
```

[现场参数样例](../examples/b300-pxe/site.example.json)中的两个子网是文档地址，上线前逐项替换。

| site.json 字段 | 填写值 |
| --- | --- |
| `server`、`interface` | Linux 服务主机已有的可达 IPv4 和接收 DHCP 的接口名，用 `ip -br -4 addr` 核对。示例让 DHCP、TFTP、HTTP 共用这个 IP |
| `subnet`、`gateway` | B300 **主机装机网口**所在的 VLAN 网段与网关。BMC 管理地址用于看远程控制台 |
| `poolStart`、`poolEnd` | 测试 VLAN 专用空闲地址池。建议按每台两个地址预留，48 台可预留 96 个，因为固件和安装器可能使用不同 DHCP Client ID |
| `machines[].mac` | **服务器 PXE 网卡**的 MAC，从 UEFI 网络启动项或现有系统核对。同一个 MAC 只能出现一次 |
| `machines[].diskSerial` | 目标盘完整的 udev `ID_SERIAL`。在该机的现有 Linux 或 Live 系统中，用 `lsblk -d -o NAME,SIZE,MODEL,SERIAL` 辨认盘，再按设备运行下方命令。填等号后面的值 |
| `machines[].config` | 相对 `site.json` 的每机 JSON 文件，内容为 `version: 1` 的 autoinstall 配置对象。可设置主机名、账户、网络和软件包，存储布局由工具根据目标盘生成 |
| `viaRelay` | 跨 VLAN 用 `true`，该装机 VLAN 的 Relay 应将请求送到 `server`，`giaddr` 落在 `subnet`。直连同网段用 `false` |
| `dns` | 安装器要用的 DNS IPv4 数组。镜像和引导使用 IP 地址，访问域名软件源时需填写 |

```bash
udevadm info --query=property --name /dev/nvme0n1 | grep '^ID_SERIAL='
```

模板中的账户密码已锁定。请给每机配置填写实际的 `ssh.authorized-keys`，并把样例 MAC 和盘序列号换成现场值。生成器使用 Ubuntu `direct` 整盘布局，按 `ID_SERIAL` 精确匹配。安装器也会先确认预期的 MAC 存在，且恰好一块整盘匹配。该示例的镜像、配置及状态回调走装机 VLAN 上的 HTTP，工作目录和访问日志按安装配置保管。[Subiquity 存储配置](https://canonical-subiquity.readthedocs-hosted.com/en/latest/reference/autoinstall-reference.html#storage)

GRUB 用 `net_default_mac` 选择配置，没有匹配项时返回固件。DHCP 作用域仍会向其覆盖范围内的客户端发租约，因此请选择专用装机池，并确认现场发址方。复用已有 lessord 时，将测试作用域用唯一的 `id` 合入原配置，复用合适的监听器。[GRUB 网络启动变量](https://www.gnu.org/software/grub/manual/grub/html_node/Network.html) · [lessor Relay 配置](dhcp-relay.md)

## 2. 准备镜像和签名启动文件

在 Ubuntu amd64 上准备 `curl`、`gpgv`、`ubuntu-keyring`、`libarchive-tools`（提供 `bsdtar`），并确认 APT 已配置 Ubuntu 官方软件源。可以用官方 ISO，也可以从机房缓存取同版本文件。下例固定 24.04.5，先用受信任的系统密钥环验证发行签名，再核对该 ISO 的 SHA-256。[Ubuntu 镜像与校验文件](https://releases.ubuntu.com/24.04/) · [Ubuntu 下载校验说明](https://ubuntu.com/tutorials/how-to-verify-ubuntu)

```bash
mkdir "$WORK/media"
cd "$WORK/media"
ISO=ubuntu-24.04.5-live-server-amd64.iso
RELEASE=https://releases.ubuntu.com/24.04
for f in SHA256SUMS SHA256SUMS.gpg "$ISO"; do
  curl -fL --retry 3 -O "$RELEASE/$f"
done
gpgv --keyring /usr/share/keyrings/ubuntu-archive-keyring.gpg SHA256SUMS.gpg SHA256SUMS
awk -v name="*$ISO" '$2 == name {print; found=1} END {exit !found}' SHA256SUMS | sha256sum -c -

apt-get download shim-signed grub-efi-amd64-signed
mkdir packages
for deb in ./*.deb; do dpkg-deb -x "$deb" packages; done
install -m 0644 packages/usr/lib/shim/shimx64.efi.signed.latest "$PXE_STAGE/tftp/bootx64.efi"
install -m 0644 packages/usr/lib/grub/x86_64-efi-signed/grubnetx64.efi.signed "$PXE_STAGE/tftp/grubx64.efi"
bsdtar -xOf "$ISO" casper/vmlinuz > "$PXE_STAGE/tftp/vmlinuz"
bsdtar -xOf "$ISO" casper/initrd  > "$PXE_STAGE/tftp/initrd"
cp --reflink=auto "$ISO" "$PXE_STAGE/http/ubuntu.iso"
chmod 0755 "$PXE_STAGE/tftp" "$PXE_STAGE/tftp/grub" "$PXE_STAGE/http"
chmod 0644 "$PXE_STAGE/tftp/"{vmlinuz,initrd,grub/grub.cfg} "$PXE_STAGE/http/ubuntu.iso"
for f in bootx64.efi grubx64.efi grub/grub.cfg vmlinuz initrd; do test -s "$PXE_STAGE/tftp/$f"; done
```

上述 24.04.5 ISO 在 Ubuntu 签名清单中的 SHA-256 为 `97f3d7ffb032c3eb3b23d2c8be9cc76e60c2c1f2c0146ba5ba9fe01cafae0fd8`。用 `grubnetx64.efi.signed` 提供网络启动版 GRUB，用 ISO 自带的 `casper/vmlinuz` 与 `casper/initrd` 保持内核和安装介质一致。Secure Boot 可沿用目标机现有策略，能否接受这套签名链应在目标固件上验收。[Ubuntu 24.04 镜像校验清单](https://releases.ubuntu.com/24.04/SHA256SUMS) · [shim 包内路径](https://packages.ubuntu.com/noble/amd64/shim-signed/filelist) · [GRUB 包内路径](https://packages.ubuntu.com/noble/amd64/grub-efi-amd64-signed/filelist)

## 3. 启动文件服务和测试 DHCP

Compose 提供 TFTP、HTTP 和安装任务状态。可以从装机 VLAN 已联网的主机验证文件，再启动 DHCP。Relay 转发 DHCP 广播，后续 TFTP 和 HTTP 由客户端直接访问 `server`。确认双向路由允许 UDP 67 到 lessord、UDP 69 与 TFTP 传输端口 40000–40031 到文件主机，以及 TCP 8081 到镜像和任务接口。直连客户端用 UDP 68 接收 DHCP 应答。

```bash
cd "$EXAMPLE"
set -a
. "$PXE_STAGE/.env"
set +a
docker compose --env-file "$PXE_STAGE/.env" config --quiet
docker compose --env-file "$PXE_STAGE/.env" up -d --build
curl -fsSI "http://$PXE_SERVER:8081/ubuntu.iso"
curl -fsS "tftp://$PXE_SERVER/grub/grub.cfg" | diff - "$PXE_STAGE/tftp/grub/grub.cfg"
```

在有 `lessord` 的 Linux 主机上，先用空捕获文件验证它能加载整份配置，再检查端口归属。重放只解析配置和捕获文件。输出「共 0 条」或「没有记录」代表空输入已读完。

```bash
: > "$WORK/empty.jsonl"
lessord --config "$PXE_STAGE/lessor.json" --replay "$WORK/empty.jsonl"
ss -lunp 'sport = :67'
ss -ltn 'sport = :18080'
```

在只服务此次测试的新主机上，确认 UDP 67 与 TCP 18080 空闲、网卡配置正确后，用前台进程运行。可执行文件需要 Linux 的 `CAP_NET_BIND_SERVICE`，部署时可用 `sudo setcap cap_net_bind_service=ep "$(command -v lessord)"` 授予。管理页面位于服务主机的 `http://127.0.0.1:18080`，租约保存在本次工作目录。

```bash
lessord --config "$PXE_STAGE/lessor.json" --lease-db "$PXE_STAGE/leases.db" --http 127.0.0.1:18080
```

在服务主机另开终端检查。`/readyz` 应返回 HTTP 200 和 `"ready":true`，启用的作用域、绑定监听器及可写租约存储会体现在 JSON 中。收到 503 时查看响应里的 `listeners`、`enabledScopes` 与 `writable`，先排除网卡地址、端口占用或数据目录权限问题，再启动目标机。

```bash
curl -sS -w '\nHTTP %{http_code}\n' http://127.0.0.1:18080/readyz
```

## 4. 验收并收尾

| 在哪儿看 | 预期结果 | 停在这里时先查 |
| --- | --- | --- |
| B300 远程控制台 | 通过启动菜单选指定业务网卡的一次性 `UEFI PXE IPv4` | BMC 管理口和主机装机口属于不同网络。原生 UEFI HTTP Boot 和 iPXE 需要另一套引导配置 |
| lessor 实时日志 | 收到该网卡请求，OFFER、REQUEST、ACK 对应测试作用域 | Relay 的 `giaddr`、监听接口和 DHCP 请求是否已到达服务主机 |
| GRUB 菜单 | 清单内、尚未领取的 MAC 会显示对应的安装项，5 秒后自动执行。可在倒计时内选择返回固件 | 对照 `echo $net_default_mac` 与清单中的 `mac`，检查该机任务状态 |
| 安装器 | Nginx 日志出现 ISO 与该机 seed 请求，硬件校验通过后领取任务并按目标盘执行安装 | 核对安装器看到的 MAC、`ID_SERIAL`、DHCP 和路由 |
| 安装后 | 安装器最后一条 `late-command` 确认完成。重新选 PXE 时直接返回固件，再按本地盘顺序启动 | 持久启动顺序保持本地盘优先，核对启动系统、主机名与磁盘 |

每台任务都保存在 `$PXE_STAGE/tftp/grub/jobs/<不含冒号的 MAC>.cfg`。用下列命令查看：

```bash
for f in "$PXE_STAGE/tftp/grub/jobs/"*.cfg; do
  printf '%s ' "$(basename "$f")"
  head -n 1 "$f"
done
```

- `pending` 表示还未进入写盘阶段，可通过 PXE 开始。
- `running` 表示硬件校验和领取已通过。服务在允许安装前就关掉该 MAC 的安装菜单。重复领取返回 HTTP 409，安装器停止，避免并发安装或中断后再次自动写盘。
- `completed` 表示安装器的最后一条命令已确认完成。任务文件在容器重启后继续生效，仍需验收该机已从目标盘启动。

安装中断且任务停在 `running` 时，先从控制台确认原安装进程已经退出，并检查是否已经写盘。确实需要返工时，在原批次结束后为获准返工的机器生成新目录中的新批次。原目录保留作为任务记录。生成器会拒绝覆盖已有目录，防止批次被原地重置。[Subiquity 安装命令执行时序](https://canonical-subiquity.readthedocs-hosted.com/en/latest/reference/autoinstall-reference.html#late-commands)

测试后用 Ctrl+C 结束本次前台 lessord。在 `$EXAMPLE` 目录、设置了相同 `PXE_STAGE` 的 shell 中导出文件访问记录，再停止本次文件服务。

```bash
docker compose --env-file "$PXE_STAGE/.env" logs --no-color http > "$WORK/http.log"
docker compose --env-file "$PXE_STAGE/.env" down
```

复用现有 DHCP 服务时，仅移除本次增加的测试配置。结束验收前，从临时工作目录归档 `lessor.json`、租约库、引导文件校验值与 Nginx 访问记录，标记最后通过的步骤。
