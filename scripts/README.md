# 手工验证脚本

`scripts/` 提供一组真实 UDP/HTTP/TFTP/中继辅助脚本（`fake_client.py`、`fake_relay.py`、`e2e_check.py`、`boot_matrix.py`、`load_test.py`、`tftpd.py`、`vm_console.py` 以及 `install.sh` / `install.ps1`），用于在改动后对真实端口快速做端到端核验。测试脚本默认都用高位端口 —— 不是因为低位端口需要提权
（Windows 上不需要，Linux 上给 `lessord` 设了 `cap_net_bind_service`
之后也不需要），而是为了不和机器上已有的 DHCP 服务撞车。

先起服务：

```bash
cargo run -p lessord -- \
  --listen 192.168.73.1 --prefix 24 --pool 192.168.73.210-192.168.73.220 \
  --router 192.168.73.1 --dns 223.5.5.5 \
  --reservation "ac:1f:6b:8e:00:99=192.168.73.219=bmc-99" \
  --dhcp-port 6767 --client-port 6768 --http 127.0.0.1:8099
```

`--listen` 要换成本机真实存在的一个地址 —— 发送 socket 要绑在它上面。
`lessor-netcfg list` 能列出本机网卡，不需要特权。

## 环境变量

`fake_client.py`、`e2e_check.py`、`boot_matrix.py` 等脚本的默认值对应上面那条命令。换子网或换端口跑的时候用环境变量覆盖，
不要改脚本里的常量：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `LESSOR_SERVER` | `127.0.0.1` | 服务端地址，**必须和 `--listen` 一致** |
| `LESSOR_DHCP_PORT` | `6767` | 对应 `--dhcp-port` |
| `LESSOR_CLIENT_PORT` | `6768` | 对应 `--client-port` |
| `LESSOR_API` | `http://127.0.0.1:8099` | 对应 `--http` |
| `LESSOR_EXPECT_IP` | `192.168.73.219` | `e2e_check.py` 期望保留到的地址 |

`LESSOR_SERVER` 不能省成 `127.0.0.1`：Windows 上 `lessord` 只绑 `--listen`
给的那个地址（见 `crates/lessord/src/dhcp.rs` 里按平台绑定的那段），
发给环回口的包内核会直接回 ICMP 不可达，脚本会看到 `ConnectionResetError`。

## fake_client.py

模拟一台 BMC 走完整握手 DISCOVER→OFFER→REQUEST→ACK，
打印拿到的地址、掩码、网关、DNS、租期。

```bash
LESSOR_SERVER=192.168.73.1 python scripts/fake_client.py
```

## e2e_check.py

连上 WebSocket 看事件流，验证静态保留、租约记录、撤销租约、
以及撤销不存在的租约返回 404。

```bash
LESSOR_SERVER=192.168.73.1 uv run --with websockets python scripts/e2e_check.py
```

Windows 控制台若报编码错误，加 `PYTHONIOENCODING=utf-8`。

## boot_matrix.py

四种引导客户端各自拿到什么，走真实 UDP socket 打一遍。单元测试是拿
dhcproto 的结构体断言的，这个脚本覆盖编解码那一层：option 77 的两种
线上格式、option 60 的前缀匹配、应答里 option 60 / 67 / BOOTP file
字段的实际字节。

```bash
LESSOR_SERVER=192.168.88.1 python scripts/boot_matrix.py
```

服务端要把三个引导目标都配上，脚本开头的注释里有完整命令。

## vm_console.py

抓一帧虚拟机控制台存成 PNG。固件 / PXE 阶段 guest 里没有 VMware Tools，
`vmrun captureScreen` 用不了，只能走 VNC。先在 .vmx 里开：

```
RemoteDisplay.vnc.enabled = "TRUE"
RemoteDisplay.vnc.port = "5902"
```

```bash
python scripts/vm_console.py 5902 shot.png
```

固件屏幕上那几句话是判断它走到哪一步的唯一现场，
对照表见 [docs/debugging-pxe.md](../docs/debugging-pxe.md)。

## tftpd.py

临时 TFTP 服务器，只读，只实现 RRQ。**lessord 现在自带只读 TFTP**
（`--boot-dir`，见 [docs/boot-server.md](../docs/boot-server.md)），
这个脚本留着是为了"只想单独验 TFTP 一层"时不碰 lessord 的配置 ——
比如在已有服务旁边起一个，看它到底发了哪个文件名。

```bash
python scripts/tftpd.py ./tftproot 192.168.88.1
```

没有访问控制，别在生产环境用。

## load_test.py

并发压测。N 个客户端同时握手，验证**没有一个地址被发给两台机器** ——
这是 DHCP 服务器的头号正确性属性，也是 `LeaseStore::try_claim` 原子占位
存在的全部理由。单元测试钉的是契约，这个脚本钉的是真并发下的结果。

```bash
LESSOR_SERVER=192.168.233.1 python scripts/load_test.py 500
```

默认要求所有客户端均收到 ACK，且地址各不相同。故意测试小池耗尽时，例如有 20 个可用地址，使用 `python scripts/load_test.py 48 --expect-acks 20`。脚本会报告各类超时，实际 ACK 数偏离预期时以非零状态退出。

两个设计点，都是踩过才知道的：

- **收包用一个共享 socket，不是每客户端一个。** DHCP 服务器把应答发给
  客户端端口，完全不看请求从哪个端口来 —— 每个客户端绑临时端口就一个
  应答都收不到（同一个坑见 [dhcp-conflict-detection.md](../docs/dhcp-conflict-detection.md)）。
- **必须重传。** 500 个 DISCOVER 同时打出去，UDP 一定丢一部分，真实客户端
  靠 RFC 2131 的退避重传扛过去。不重传的话测出来的是"这条链路一次能塞下
  多少包"，而不是服务端行不行 —— 实测第一版没重传时只有 253 个成功，
  而服务端 `drops_total` 是 0、收到多少答了多少，丢的全在链路上。

判断结果时**对照服务端的 `/metrics`**：`drops_total` 才是服务端主动丢的，
客户端这边的 `no-offer` 可能只是包没到。

## 更接近真实的那一档

`fake_client.py` 和 `e2e_check.py` 发的是自己拼的报文，覆盖不到真实客户端
的怪癖（比如 option 61 写成 `01+MAC`）。`docker/` 下有一套用 busybox
`udhcpc` 的回归，跑真实客户端 + Linux 的 `SO_BINDTODEVICE` 隔离路径：

```bash
just e2e
```
