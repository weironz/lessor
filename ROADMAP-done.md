# 路线图 · 已完成

从 [ROADMAP.md](ROADMAP.md) 移入，带完成日期与验收证据。

## M0 · 协议核心 —— 2026-08-27

纯函数决策层（无 IO / 无 async / 不读时钟）、地址池与租约状态机、
option 61 归一化（`01+MAC` 形式不归一会让按 MAC 的静态保留全部失效）、
`DropReason`、配置校验、`LeaseStore` trait。

**证据**：42 条协议行为测试（构造报文与时间直接调 `handle()`）；
busybox udhcpc 与 systemd-networkd 真实握手通过，后者暴露的 DUID 形式
option 61 已处理并文档化。

## M1 · 三平台收发隔离与特权模型 —— 2026-08-27

单 socket 收发（应答源端口必须是 67）；Linux `SO_BINDTODEVICE`、
Windows 绑具体地址（实测受限广播会投递）、macOS 如实告警不能隔离；
lessord 全平台免特权，唯一特权操作拆成 `lessor-netcfg`（权限不足退出码 77）。

**证据**：回归测试 `replies_come_from_the_server_port`、`one_socket_per_listener`；
`docker/setcaptest.sh` 逐组合实证 capability 模型
（`--cap-add` + `--user` 不生效、`SO_BINDTODEVICE` 只需 `cap_net_bind_service`）。

## M2 · 网络引导三客户端 —— 2026-08-27

按 option 60/77 分四类各发各的引导目标；iPXE 先于 option 60 判定（防无限自举）；
option 60/43 成对下发；BOOTP file 字段 128 字节上限处理（超长只发 option 67，
修掉 dhcproto `set_fname_str` 的 panic）。

**证据**：真固件全链路 —— PXE：DHCP → TFTP → shim → GRUB 提示符；
HTTP Boot（`networkBootProtocol="httpv4"`）：`GET /bootx64.efi 200` → 执行；
iPXE 2.0.0+：固件拉 `ipxe.efi` → 取 HTTP 脚本执行。三个只有真固件才能暴露的
bug（源端口、60/43、option 61）各有复盘文档于 `docs/`。

## M3 · 一体化 UI、桌面端 attach-first、发布流水线 —— 2026-08-28

Svelte 前端经 rust-embed 打进 lessord（gzip 19 KB）；桌面端 attach-first
（已在跑只当客户端；没在跑拉起 sidecar，正常关窗显式回收 + Windows Job Object
内核兜底强杀场景）；CI + Release 流水线（版本一致性校验、产物齐全性校验）。

**证据**：v0.0.1 / v0.0.2 已发布 —— NSIS 安装程序（含 sidecar）、双平台 CLI
压缩包、镜像推 Docker Hub 与阿里云 ACR；干净 Win11 静默安装后用 CDP 驱动
真实 GUI 走通"选网卡 → 启动 → 进界面"，attach / 关窗回收 / 强杀回收
三条路径实测；129 个测试，clippy / fmt 全绿。

## M4 · 运行时配置与认证 —— 2026-08-28

作用域全生命周期（建 / 改 / 删 / 启停）与静态保留增删，全部运行时生效不重启；
建作用域时自动在对应网卡起监听器；`--serve-empty` 零作用域启动；
`--open` 启动即开浏览器。

**认证与守卫**（安全红线第 6 条）：写操作校验 `Host` 必须是 IP 字面量
（防 DNS rebinding）；配了 `--token` / `LESSOR_TOKEN` 时写操作必须带
`Authorization: Bearer`。只读接口不设防是有意的 —— 默认只听 127.0.0.1。

**证据**：HTTP 层实测 401（无 token）/ 403（Host 为域名）/ 201（正常建）/
200（只读免 token）；非法改动（池跑到网段外）被拒且作用域完好 ——
改动在副本上验证通过才落回。真实 GUI 用 CDP 走通完整生命周期：
选网卡建作用域 → 加保留 → 禁用 → 启用 → 删除 → 回到空状态。
删作用域连带清租约与客户端索引，两条回归测试钉住（133 个测试）。

## M5 · 租约持久化 —— 2026-08-28

`--lease-db` 指向一个 sqlite 文件即可持久化（rusqlite bundled，自带 SQLite
源码编译，不依赖目标机器的系统库）；不给则仍是内存，现场形态关了不留痕。

**最重要的不是 sqlite 本身，是分配语义**：`LeaseStore` 新增 `try_claim`
原子占位（能用就占下、已被占就返回 false），`allocate` 改为"挑中即占，
占不到换下一个候选"。原来的"先判断再写入"在共享存储的多实例部署里存在
窗口 —— 两个实例会同时判定同一地址可用、各自发出去。sqlite 后端把条件
下推到 SQL 的 `WHERE`，判断与写入是一条语句。这是 v1.0 共享 PostgreSQL
多实例 HA 的前提，也是唯一事后追改会很贵的点。

`LeaseStore` 的查询从返回 `&Lease` 改为返回 `Lease` —— sqlite/PG 每次查询
都产生新值，没有可借出去的东西；克隆的代价远低于让后端实现不出来。

**证据**：kill -9 后重启，日志报 `leases=1`，同客户端 REQUEST 拿回原
`192.168.233.100` 且全程无 NAK；损坏的库文件启动时明确报错拒绝且文件
未被清空；不给 `--lease-db` 时不产生任何落盘。137 个测试，其中四条钉住
原子占位契约（他人持有占不下且不动原租约、同客户端续租刷新、过期可接手、
分配跳过占不下的候选）。

**并发压测（2026-08-28 后补）**：单元测试钉的是契约，这一条钉的是真并发
下的结果 —— 判断与写入之间若有窗口，压力足够大时就会有两个客户端拿到
同一个地址。`scripts/load_test.py` N 个客户端同时握手：

| 场景 | 结果 |
| --- | --- |
| 内存存储，池 241，并发 200 | 200 ACK / 200 个不同地址 / 0 冲突，约 3300 次握手/秒 |
| sqlite，池 **正好 200**，并发 200 | 200 ACK / 200 个不同地址 / 0 冲突；库里 200 行、200 个不同 IP、200 个不同客户端 |
| 内存存储，池 100，并发 200 | **恰好** 100 ACK + 100 池满，0 冲突 —— 边界行为正确 |
| sqlite，池 500，并发 500，跑三轮 | 三轮均 500 ACK / 500 个不同地址 / 0 冲突，`drops_total` 全为 0 |

零余量那组（池大小等于并发数）是最强的一条：200 个地址被 200 个客户端
恰好各占一个，一个都没浪费、一个都没重复。

sqlite 后端约 115 次握手/秒（1000 次写串行过一把 Mutex），内存约 840。
对 32 台 B300、乃至几百台 BMC 的规模都远远够用。

**顺带证实了收发循环不丢包**：500 并发那轮服务端收到 1000 个报文、发出
500 OFFER + 500 ACK，一比一，`drops_total` 为 0。第一版压测脚本没做重传时
只有 253 个成功，查 `/metrics` 才认定丢包全在链路上而非服务端 ——
真实客户端靠 RFC 2131 的退避重传扛这件事，脚本补上重传后即 500/500。

## M6 · 常驻化 —— 2026-08-28

`--install-service` / `--uninstall-service` 一条命令注册成 systemd 单元或
Windows 服务（开机自启、崩溃自拉起，重启退避 5s/10s/30s）；`--config`
成为一等公民 —— **界面上的每次改动都写回配置文件**，否则常驻服务重启后
界面改的东西就没了；`/metrics` 暴露 Prometheus 文本格式指标。

配置写回用"先写临时文件再原子改名"：直接覆盖的话，写到一半掉电会留下
半个 JSON，下次启动直接起不来。

**证据**：起一个带 `--config` + `--lease-db` 的实例，通过 API 建作用域后
配置文件立刻出现对应的 listeners 与 scopes；握手后 `/metrics` 的
packets/offers/acks 与 scope_used 全部随之变化；kill -9 重启后作用域、
监听器、租约三者一并恢复（`载入作用域 scope=lab` + `leases=1`）。
非管理员身份注册服务给出可操作的报错（"注册系统服务需要管理员权限…
注意 lessord 本身跑起来不需要管理员"）且系统里不留半个服务；
两条测试钉住中英文权限识别。139 个测试。

**注册服务的成功路径实测（2026-08-29 后补）**：M6 当时只验了"权限不足时
报错正确"，真正装上去、开机自启、崩溃拉起、干净卸载这一串全是纸面上的。
用一个 systemd 作 PID 1 的容器（`docker/Dockerfile.systemd`）走完整六步：
注册 → active + enabled → **作为服务真的发出地址**（udhcpc 拿到
172.17.0.200）→ `kill -9` 后 systemd 在 5 秒内拉起（PID 2219 → 2278）→
重启整个容器（等于开机）后自启 → 卸载后 inactive、unit 文件已删、无残留进程。

**这一验查出两个真 bug，都会让现场直接踩坑**：

1. **路径参数没转绝对路径。** 服务的工作目录不是注册时那个目录（systemd 是
   `/`，Windows 服务是 `C:\Windows\System32`）。`--install-service --config
   ./lessor.json` 装完立刻 "No such file or directory" 然后反复重启。而现场
   几乎一定会这么写 —— 因为注册前刚在那个目录里试过一遍。现在 `--config` /
   `--lease-db` / `--capture` 一律在注册时展开成绝对路径。
2. **报了假的成功。** `systemctl start` 只等到进程被拉起，进程随后立刻退出
   它照样算成功 —— 于是屏幕上打印"已注册为 systemd 服务并启动"，而服务正在
   崩溃重启循环里。**报假成功比报错糟得多，人看到"已启动"就走开了。**
   现在装完轮询确认服务真的 active，不 active 就返回非零并给出排查指引
   （第一嫌疑人就是相对路径）；成功提示挪到验证之后才打印。

四条测试钉住路径展开（相对路径、`--flag=value` 形式、不接路径的参数不动、
提示里点名相对路径这个坑）。

**systemd 服务降权（2026-08-29 一并做掉）**：上面那条"已知不足"当场补上了 ——
生成的 unit 原来没有 `User=`，服务以 root 跑，那行 `AmbientCapabilities`
是空转的，和项目"不需要特权"的说法对不上。

现在 unit 带 `User=lessord`（注册时按需建系统用户）、
`AmbientCapabilities=CAP_NET_BIND_SERVICE` 配 `CapabilityBoundingSet` 同名
（给的是"拿得到"，限的是"最多只能有这个"）、`NoNewPrivileges=yes`，
外加 `ProtectSystem=strict` / `ProtectHome` / `PrivateTmp` / `PrivateDevices`
等一组沙箱。`RestrictAddressFamilies` 里必须留 `AF_NETLINK` —— 去掉它
连本机有哪些网卡都枚举不出来。

**卡点是路径属主，解法是 `StateDirectory`。** 配置写回的做法是"同目录建
临时文件再改名"，需要的是**父目录**的写权限 —— 给 `/etc` 开写权限显然不行。
所以 `StateDirectory=lessord` 让 systemd 建好 `/var/lib/lessord` 并归属给
服务用户，`--config` / `--lease-db` / `--capture` 必须落在里面；不在的话
**注册前**就拒绝并说清该怎么放（装完再失败会进崩溃重启循环，那时的报错
远不如这条清楚）。

**证据**（同一个 systemd 容器）：注册后 `ps` 显示属主是 `lessord`
（uid 997）而非 root；`CapabilityBoundingSet=cap_net_bind_service`、
`ProtectSystem=strict`、`NoNewPrivileges=yes` 均已生效；降权后仍绑上 67
并真发出地址（udhcpc 拿到 172.17.0.200）；sqlite 租约库由 `lessord`
创建写入；**配置写回实测通过** —— 通过 API 改作用域名（HTTP 204）后
`/var/lib/lessord/lessor.json` 里出现新名字，文件属主变为 `lessord`；
`--config /opt/work/lessor.json` 被注册前拦下且系统里不留服务；
六步生命周期全通，且卸载**保留**状态目录（租约和配置是数据，不该跟着删）。

三条测试钉住（状态目录外的可写路径被拒且点名文件、目录内放行、
unit 必须同时有 `User=` 与那一个 capability）。这三条只在 Linux 编译，
在容器里跑的。

**未验收项**：周级长稳（soak）按定义要跑几周日历时间，留到有常驻环境时补。
Windows 服务的成功路径仍未实测 —— 需要管理员权限，本机没有。

## M7 · 冲突检测与共存 —— 2026-08-28

OFFER 前绕开已被别人静态占用的地址；旁挂到已有 DHCP 的网段时告警而不是
闷头抢答（安全红线第 2 条，也是与 MAAS 共存的那道闸）。

**探测刻意不放在握手路径上**：一次 ARP 往返几百毫秒，PXE 固件等不起；
而且一个尽力而为的检查不该有权否决整个分配。改成后台持续扫描、结果进
缓存（TTL 5 分钟），分配路径只查缓存。首轮安排在启动后 3 秒而不是等满
一个周期 —— 缓存为空的那段时间是真盲区，能压多短压多短。探测手段复用
设备发现那套"发 UDP 逼系统做 ARP、再读邻居表"，不需要 raw socket，
三平台通用且免特权。

**做的时候打出来一个 bug，是 M2 源端口那条的镜像**：检测同网段其他 DHCP
的探针原来绑临时端口发 DISCOVER，在真实 MAAS 网段上一个应答都收不到 ——
DHCP 服务器把应答发给客户端端口 68，根本不看请求从哪儿来。于是这条检查
稳定地报"本网段没有其他 DHCP"。**失败形态是"一切正常"**，一条安全检查
给出假的全清信号比不做还糟。改绑 68（带 `SO_REUSEADDR`，因为系统自己的
DHCP 客户端通常占着它），并且绑不上时返回 `Err` 让调用方如实说"没查成"。

池满事件带上占用者 MAC —— 真实场景里池满经常不是容量问题而是一批地址
被静态占掉了，"地址池已耗尽"这一句没法排查。

**证据**（实验网段 192.168.73.0/24，MAAS 在 .11，DHCP 监听挪到高位端口
以免干扰段上真实客户端）：

- 其他 DHCP 服务器 —— 启动后 **0.94 秒**告警并点名 192.168.73.11（要求 10 秒内）。
- 已占地址不被 OFFER —— 池 `.5-.24` 共 20 个，段上实际存活 6 台
  （`.5 .11 .21 .22 .23 .24`）。连发 22 个不同 MAC 的 DISCOVER，拿到
  `.6 .7 .8 .9 .10 .12-.20` 共 14 个，被跳过的正好是那 6 个、不多不少；
  余下 8 次无应答即池满。事件 detail 为"地址池已耗尽（探测到 6 个地址被
  静态占用：… 被 00:0c:29:… 占用 …）"，MAC 与系统邻居表逐个对得上。
- 端口对照 —— 同一个 DISCOVER 打到同一个 MAAS：绑 68 收到 1 个 OFFER，
  绑临时端口收到 0 个。复盘见 [docs/dhcp-conflict-detection.md](docs/dhcp-conflict-detection.md)。

143 个测试，其中两条钉住探针的端口选择（必须是客户端端口、
且端口已被占用时仍要能绑上）。

## M8 · 现场交付强化 —— 2026-08-28

**静默拦截可被发现**。"服务一切正常、日志里一条请求都没有"是现场第一大
故障形态，而它和"网段上暂时没有客户端"从服务端看长得一模一样。监听满
60 秒还是零请求就主动说话，日志和界面上都给出按可能性排好序的排查清单
（Windows 第一嫌疑人是防火墙，Linux 是绑错网卡），每条都带可直接照抄的
命令。**刻意不去主动探测"确认"是防火墙** —— 规则查询慢且受策略限制，
查到"没有放行规则"也不等于就是它挡的（出站规则、第三方安全软件、
交换机端口隔离会造成同样现象）。给一个可能错的结论不如给一份对的排查顺序。

**网卡热插拔**。监听器改成监督式，网卡拔了等它回来，出别的错退避重试。

关键发现：**不能只等 socket 报错**。各平台绑法不同、行为也不同 ——
Windows 绑具体地址，地址没了 socket 就废；Linux 绑 `0.0.0.0` +
`SO_BINDTODEVICE`，容器里实测 `ip addr del` 之后 **socket 一声不吭照收
不误**，于是监听器会继续应答，而 server-identifier 指向一个本机已经不
存在的地址 —— 客户端拿到租约却永远续不上，比干脆停掉更糟。所以改成主动
每 3 秒确认地址还在，不等 socket 说话。

顺带修掉一个真 bug：原来收包出错是 `warn + continue`，socket 已经废了还
接着循环，会变成刷屏的死循环。现在区分可忽略的错误（其中
`ConnectionReset` 是 Windows 特有的坑：给某地址发过包后对方回 ICMP 端口
不可达，**下一次 recv 就报 WSAECONNRESET**，明明是 UDP 也和本次收包无关；
当致命错误处理的话，网段上只要有一台机器没开 DHCP 客户端，监听器就会
不停重启）与该交给上层的错误。

**空闲退出与退出语义**。`--idle-exit <秒>`（下限 5 秒）闲够了自行退出，
给"装完机走人"用；从没收到过包时从启动时刻算起 —— 那恰恰是最该自己退出
的情况。Ctrl-C 优雅退出，**再按一次立即结束**（现场按一次没反应的人一定
会再按）。任务提前结束现在返回非零退出码 —— 之前报 0，systemd 的
`Restart=on-failure` 和 Windows 服务的失败重启都只看退出码，报 0 就没人来救。

**现场 runbook**（[docs/field-runbook.md](docs/field-runbook.md)）。面向现场
那个人而不是开发者：每步写清"看到什么算成了""没看到怎么办"，并把需要管理员
的三处单独列表（配网卡地址、放行防火墙、注册服务）—— 跑 lessord 本身不在其中。

**证据**：

- 空闲退出 —— `--idle-exit 5` 无流量时 5 秒准时退出、退出码 0、
  `had_traffic=false`；`--idle-exit 8` 在第 6 秒握手一次后总计 14 秒才退，
  `had_traffic=true`，计时确实被流量推后。两条 `start_paused` 测试钉住语义。
- 静默检测 —— t=30s 时 `/api/state` 的 `quietNote` 为 `null`，t=65s 出现
  且带完整排查清单；收到流量后回到 `null`，且服务不会因此退出。
- 热插拔（容器内实测完整一轮）—— 基线握手拿到 `.100`；`ip addr del` 后
  告警"停止应答，等它回来"且客户端 `no lease, failing`；`ip addr add` 后
  "地址回来了，重新开始监听"，客户端拿到 `.101`。整轮共 11 行日志，不刷屏。
- 中断语义 —— 容器里 `docker kill -s INT` 得到"收到中断，正在退出 ——
  再按一次 Ctrl-C 立即结束"，退出码 0。

147 个测试，clippy / fmt 全绿。

**未验收项**：验收判据里的"干净 Win11 + 非管理员 + 默认防火墙 + USB 网卡"
整机走查没做 —— 本机没有管理员权限，增删网卡地址做不了，USB 网卡也没有。
热插拔改为在容器内用真实的地址增删验证（Linux 是支持平台，且那条路径正是
本次发现"socket 不报错"的地方）。防火墙拦截的真实触发同样没做，只验证了
零请求时的告警与提示内容。这两项已挂到 ROADMAP 的 **M9b** 名下，
和真机闭环一起走 —— 前置条件是同一个（要有真硬件和能动的网段）。

## 跨网段（DHCP 中继）—— 2026-08-28

起因是一句提问："DHCP 必须是同一个二层网络对吧"。协议上不是 —— 中继代理
（路由器上的 `ip helper-address`）就是为跨网段设计的，企业里多网段 DHCP
基本都这么跑，属于"企业级常驻"的必备项。

查下来现状比看上去缺得多：`lessor-core` 其实已经实现了服务端一侧
（按 `giaddr` 选作用域、单播回中继、`giaddr` 原样带回），也有一条测试。
但有两处让它实际用不起来：

**一、配置层禁止了唯一能用到中继的配置。** `config.rs` 要求每个作用域都有
一个本机地址落在它的网段内，而被中继的网段按定义不会有 —— 搭模拟中继实测，
直接被拒。现在加了显式的 `viaRelay` 标记：标了就免除这条要求。
**不一刀切放开**是有意的 —— 忘配监听器是最常见的配置错误，那条校验本身对，
只是漏了中继这种情况。报错文案也补了指路（"如果这个网段是经 DHCP 中继
服务的，请标上 viaRelay"）。

**二、续租会把正常工作的客户端 NAK 掉。** 这个更隐蔽。客户端 RENEW 时是
直接单播给服务器的，**不经过中继**，报文里没有 `giaddr` 只有 `ciaddr`。
而 `select_scope` 原来是"有 `giaddr` 用它，否则用收包监听器的地址" ——
收包监听器在**另一个**网段里，于是选中错的作用域，接着因为"请求的地址不属于
本子网"回 NAK。网段越大错得越密集。判断顺序改为三层：
`giaddr` → `ciaddr` → 收包监听器地址。

**证据**：

- 单元测试 —— 补了两条（完整中继握手、以及续租选对作用域）。删掉三条与
  既有测试重复的。**把 `ciaddr` 那一层退回去，续租测试立刻失败在
  "不能 NAK 一个有效的租约"** —— 证明测试不是空的。
- 配置层 —— 两条测试钉住：标了 `viaRelay` 的作用域可以没有本网段监听器；
  但 `viaRelay` 没有把"一个监听器都没有"那条也绕过去。
- 端到端 —— lessord 只在 `192.168.73.1` 有监听器，配一个
  `192.168.233.0/24` 的 `viaRelay` 作用域（本机在该网段无任何地址），
  脚本模拟中继发 `giaddr=192.168.233.1` 的报文：拿到
  `yiaddr=192.168.233.150`（来自被中继网段的池）、掩码/网关/DNS 取自该
  作用域、`server-id=192.168.73.1`（收包监听器）、`giaddr` 原样带回、
  应答单播回中继的 67 端口；REQUEST → ACK 同一地址。
- 续租端到端 —— 单发一个 `ciaddr=192.168.233.150`、无 `giaddr` 的 REQUEST，
  服务端日志 `reply=ACK ip=192.168.233.150`，不是 NAK。

界面上经中继的作用域"本机地址"一栏显示"经 DHCP 中继"而不是 `—`，
否则看着像配漏了。复盘与配置示例见
[docs/dhcp-relay.md](docs/dhcp-relay.md)。154 个测试。

**后续**：当时界面上还不能新建经中继的作用域（那是"选网卡 → 建作用域"
的流程，和中继对不上）。v0.0.9 已补齐 —— 表单增加"直连 / 经中继"两种模式，
中继模式要求选一个本机监听地址作为中继单播目标与 option 54，远端网段与
`giaddr` 的绑定关系建好之后不可改。

## 装机闭环（内置引导文件服务）—— 2026-11-11

协议层早就完整：option 60/77 分出 PXE 固件、UEFI HTTP Boot、iPXE 三类，
`--boot-file` / `--next-server` / `--http-boot-url` / `--ipxe-url` 分别下发，
三条链路都拿真固件验过。但**引导文件本身得由外部服务器提供** —— 现场形态是
"带一台笔记本、插上网线就开机装"，再要求另搭一套 dnsmasq 或 TFTP 脚本，
这条路就走不通。

补了两块：

**一、`--boot-dir`：内置只读 TFTP + HTTP。** 一条命令起三样东西（DHCP、
TFTP 69、HTTP 8081），按目录里**实际存在的**文件推导引导目标，只填进还没配
引导的作用域 —— 显式配置优先于自动推导。TFTP 只实现 RRQ，支持 `blksize`
（8–8192）与 `tsize` 协商，每块等 ACK、超时 3 秒重传、最多三次；每个请求开
独立 TID socket。HTTP 是纯静态文件，路径穿越挡两层（解析阶段拒 `..`/绝对
路径，解析后要求落在 `--boot-dir` 之下）。

**二、引导参数可以运行时改。** 之前只能启动时给 CLI 或手写 JSON。
`POST /api/scopes` 与 `PATCH /api/scopes` 都接受 `boot`，PATCH 显式传
`null` 清空。配套校验：`httpUrl` / `ipxeUrl` 必须是完整 URL（固件拿到裸
文件名会当 URL 解析然后什么都不做，现象是"地址拿到了、机器不动"）；
配了 iPXE 二进制却没配脚本会告警无限自举。校验放在 `lessor-core` 的
`BootConfig::problems` / `warnings`，启动加载与运行时改配置走同一份。

**证据**：

- 178 个测试（新增 12 条，其中一条是 TFTP 真 UDP 往返：协商 → 分块 →
  ACK → 重组），`fmt` / `clippy -D warnings` 干净。
- 端到端 —— `curl tftp://…` 与 `curl http://…` 取到的引导文件内容一致
  （curl 会自己协商 `blksize`，等于第三方客户端验了 OACK 路径）；
  `curl` 取不存在文件 404、路径穿越 404。
- API —— 创建带 `boot` 的作用域 201 并原样回显；`PATCH` 改引导后再读
  `/api/state` 生效；`ipxeUrl` 给裸文件名 400 且文案说清该怎么写。

**顺带修的**：引导文件服务的任务原来挂在 `JoinSet` 里，端口被占时任务返回
→ `JoinSet` 判定"服务不完整" → 整个 lessord 退出，连发地址都停。改成记完
错误后用 `pending()` 留住，并让日志打完整因果链（`{e:#}`）—— 只打外层
文案时，"端口被占"这个真因会被藏起来。

**不做**：不生成 GRUB 菜单或 iPXE 脚本，不管内核/initrd 从哪来，不做
kickstart / preseed 渲染。那是装机内容层，仍属 MAAS / Foreman。
见 [docs/boot-server.md](docs/boot-server.md)。

**未做**：界面上引导配置只能只读展示（卡片里一行摘要），编辑要走 API。
改它要同时写四个字段，随手一个输入框改不完整，容易改出"地址拿到了机器
不动"。（已于 2026-12-20 在作用域编辑表单内补齐折叠式引导参数编辑区。）

## ZeroRack B200 联调增强、全仓审计与智能租期（v0.0.12–v0.0.14）—— 2026-12-10

- **P0–P2 裸金属装机增强**：静态保留支持 `client-id`（Option 61）→ 硬件 MAC（`chaddr`）回退匹配与同 MAC 平滑接管并回收旧租约；补齐 `GET /api/scopes`、`GET /api/scopes/{id}`、`GET /api/scopes/{id}/reservations`、`GET/PATCH /api/scopes/{id}/boot/http-url`（含 CAS 校验）与 `/api/*` JSON 404 兜底；支持 `bootPolicy`（HTTP-only 屏蔽 PXEClient）及单机保留级 `boot` 覆盖/禁用；静态保留允许位于动态池外且动态分配自动避让；结构化 `GET /api/logs` 事务环形缓冲与前端 `vendorClass` 展示；全部 `/api/*` JSON 响应显式附带 `charset=utf-8`。
- **全仓审计修复**：桌面端 `is_up` 改为校验 `/healthz` 避免端口 8080 误 attach 并关闭 `withGlobalTauri`；Web UI 接入 `--token` 鉴权弹窗、`quietNote`/`quietHint` 提示与加载态；引导文件服务改为流式读取 + TFTP 并发信号量限流；续租保留原 `hostname`/`vendorClass` 并下发保留项 Option 12；本地发布流水线沉淀至 `justfile` 与 `scripts/local-release.sh`。
- **智能租期与池压回收（v0.0.14）**：默认租期统一为 24 小时（消除心智负担与 18+ GiB 大镜像 initramfs 中途过期风险）；动态 `PXEClient` 租期自动封顶 10 分钟防止多网口固件遍历长期占位；直连作用域地址池占用 ≥85% 或 `PoolExhausted` 时后台自动探测并回收已确认离线且超过 120 秒宽限期的动态租约（保护在线设备、静态保留与中继作用域）。

## 现场高频 UI 便利、企业常驻 HA 与协议扩展（v1.0+ / v1.x）—— 2026-12-20

- **工程卫生与现场 UI 便利**：移除未使用的 workspace `ipnet` 依赖；租约列表新增一键「固定 IP」按钮，直接将当前租约转为静态保留；作用域编辑区新增折叠式「网络引导参数（HTTP Boot / iPXE / PXE）」编辑器与一键清空。
- **共享 PostgreSQL HA 租约存储（`--lease-pg` / `LESSOR_LEASE_PG`）**：无状态多实例共享 PostgreSQL 租约库，存储阶梯完整闭合（memory → sqlite → postgres）；`try_claim` / `try_claim_for_reservation` 通过单条条件 `INSERT ... ON CONFLICT ... DO UPDATE ... WHERE ...` 事务下推到数据库行锁仲裁，数据库故障时 fail-stop（`DropReason::StorageUnavailable` + `/readyz` 返回 503）。已在真实 `postgres:16-alpine` 容器上实测通过双实例并发抢租互斥与同 MAC 静态保留接管。
- **RBAC 权限分级与操作审计日志**：在向后兼容 `--token`（`admin`）的基础上新增 `--operator-token`（`operator`：保留/租约/探测/发现/`httpUrl` CAS 切换）与 `--readonly-token`（`viewer`：配置后同时保护只读 `/api/*` 与 `/api/events`），越权返回 403、未鉴权返回 401；全部管理写操作（含 401/403 拒绝）记入内存环形缓冲与可选 `--audit-log <JSONL路径>`，暴露 `GET /api/audit` 及前端「操作审计日志」视图。
- **DHCPv6（RFC 8415 + RFC 5970）**：`lessor-core::dhcp6` 纯函数决策引擎支持有状态 IA_NA（四步握手 + Rapid Commit Option 14 + Renew/Rebind/Confirm/Release/Decline）、无状态 `InformationRequest`（DNS Option 23 + UEFI HTTPv6 Boot Option 59）与按 DUID 静态保留/单机引导覆写；`lessord` 新增 UDP 547/546 监听（`--dhcp6-port` / `--client6-port`）与 `/api/v6/scopes`、`/api/v6/leases` 接口。
- **DDNS 异步非阻塞联动**：支持 RFC 2136 UDP 动态更新（IPv4 `A`/`PTR` + IPv6 `AAAA`/`PTR`，含可选 RFC 2845/4635 HMAC-SHA256 TSIG 签名）与 HTTP Webhook，经有界异步队列发送，永不阻塞 DHCP 握手路径，`--observe` 模式自动静默，暴露 `lessor_ddns_updates_total` / `lessor_ddns_errors_total` 指标。

## 企业 HA 最后一公里与大规模裸金属编排进阶 —— 2026-12-20

- **DHCPv6 持久化、Relay-Forw/Repl 与 IA_PD 前缀委派**：`LeaseStore6` 接入 `SqliteStore` 与 `PostgresStore`（`leases6` 表，与 IPv4 自动复用同一存储后端）；`lessor-core::dhcp6` 新增嵌套 `Relay-Forw` 解包、`Relay-Repl` 封装（透传 `Interface-Id` 并单播回中继 547 端口）与 RFC 8415 `IA_PD` / `IA_Prefix` 前缀池按长度对齐分配与续租。
- **PostgreSQL 生产级安全与多实例配置同步**：通过纯 Rust `rustls` + `webpki-roots` + `tokio-postgres-rustls` 支持 `sslmode=disable|prefer|require` 与 `--lease-pg-ca <PEM>`；新增 `--pg-shared-config` / `LESSOR_PG_SHARED_CONFIG`，依托 `lessor_config` 表版本号与 `pg_notify` 在无状态 HA 实例间自动同步作用域/保留/配置，同时保留各节点本机 `listeners`/`listeners6`。
- **Event Webhook 异步推送与 DDNS 运行时热更新**：新增非阻塞事件推送（`lease.bound`、`pool.exhausted`、`ip.declined`，支持 HMAC-SHA256 `X-Lessor-Signature`、Prometheus 投递/错误指标及 `POST /api/webhooks/test`）；DDNS 与 Webhook 均支持通过 `PATCH /api/settings` 运行时热更新（密钥脱敏展示，提交 `"***"` 保留原密钥）及 `POST /api/ddns/test` 连通性测试。
- **配置导入导出、CSV 批量静态保留、Web UI 与 `lessorctl` 全链路补齐**：新增 `GET /api/config/export`、`POST /api/config/import`、`GET /api/scopes/{id}/reservations.csv`、`POST /api/scopes/{id}/reservations/import`（支持 dry-run 预检与原子写入）；Web UI 完整接入 DHCPv6 作用域/租约、DDNS/Webhook 编辑与测试、CSV 批量导入导出及配置备份恢复；`lessorctl` 补齐 `logs`、`audit`、`reservations`（`list/add/rm/import/export`）、`v6`（`scopes/leases`）与 `config`（`export/import`）子命令。
