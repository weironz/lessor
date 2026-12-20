# Changelog

本文件按版本记录变化，面向使用者，格式遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [SemVer](https://semver.org/lang/zh-CN/)。

分工：这里写"某个版本变了什么"；里程碑级的验收证据（怎么证明做完了）在
[ROADMAP-done.md](ROADMAP-done.md)；未来计划在 [ROADMAP.md](ROADMAP.md)。

## [Unreleased]

## [0.1.0] - 2026-12-20

面向企业常驻 HA 与大规模裸金属编排的里程碑版本：共享 PostgreSQL 租约与配置同步、三级 RBAC 与审计、DHCPv6（含中继与 IA_PD）、DDNS 与 Event Webhook 联动、Option 82 端口绑定、自定义高级 DHCPv4 选项、Playwright 前端回归测试与企业 HA 部署模板。

### Added

- **多实例共享 PostgreSQL HA 与配置同步**：新增 `--lease-pg` / `LESSOR_LEASE_PG` 租约持久化后端，通过单条条件 `INSERT ... ON CONFLICT ... DO UPDATE ... WHERE ...` 事务仲裁跨实例抢租与同 MAC / Option 82 静态保留接管；内置纯 Rust `rustls` TLS（`sslmode=disable|prefer|require` 与 `--lease-pg-ca <PEM>`）；新增 `--pg-shared-config` / `LESSOR_PG_SHARED_CONFIG`，依托 `lessor_config` 表版本号与 `pg_notify` 在多实例间自动同步作用域、静态保留与设置（保留各节点本机 `listeners`/`listeners6`）。
- **三级 RBAC 令牌与操作审计日志**：在向后兼容 `--token`（`admin`）的基础上新增 `--operator-token`（`operator`）与 `--readonly-token`（`viewer`，配置后同时保护只读 `/api/*` 与 `/api/events`）；全部管理写操作（含 401/403 拒绝）记入内存环形缓冲与可选 `--audit-log <JSONL路径>`，暴露 `GET /api/audit` 与前端「操作审计日志」面板。
- **DHCPv6（RFC 8415 + RFC 5970）完整栈**：`lessor-core::dhcp6` 支持有状态 IA_NA（四步握手 + Rapid Commit + Renew/Rebind/Confirm/Release/Decline）、无状态 `InformationRequest`（DNS Option 23 + UEFI HTTPv6 Boot Option 59）、嵌套 `Relay-Forw`/`Relay-Repl`（透传 `Interface-Id` 回中继 547 端口）与 `IA_PD`/`IA_Prefix` 前缀委派；`leases6` 自动复用 SQLite / PostgreSQL 持久化后端，前端与 `/api/v6/*` 完整打通。
- **Option 82 交换机端口绑定（RFC 3046）**：`ClientId` 与 `ReservationIdentifier` 扩展 `circuit-id` / `remote-id`（默认 `["client-id", "hw-address", "circuit-id", "remote-id"]`），支持 `circuit:<ascii|0xhex>` / `remote:<ascii|0xhex>` 静态保留、换机/换主板自动接管旧租约、RFC 3046 §2.2 原样回显 Option 82，并在事务日志与实时事件中展示 `circuitId`/`remoteId`。
- **自定义与高级 DHCPv4 选项**：作用域新增 `ntpServers`（Option 42）、`domainSearch`（Option 119，RFC 3397 DNS 线缆编码）、`staticRoutes`（Option 121，RFC 3442 紧凑前缀编码）与 `customOptions`（`hex`/`string`/`ip`/`ips`/`u8`/`u16`/`u32`，严格校验并拒绝危险协议保留码），完整接入 API、配置校验与 Web UI 折叠编辑器。
- **异步非阻塞 DDNS 与 Event Webhook 联动**：DDNS 支持 RFC 2136 UDP 动态更新（`A`/`AAAA`/`PTR`，含 HMAC-SHA256 TSIG 签名）与 HTTP Webhook；Event Webhook 推送 `lease.bound`、`pool.exhausted`、`ip.declined`（支持 HMAC-SHA256 `X-Lessor-Signature`）；两者均支持通过 `PATCH /api/settings` 运行时热更新（密钥脱敏展示）、在线连通性测试（`POST /api/ddns/test`、`POST /api/webhooks/test`）并暴露 Prometheus 指标。
- **配置导入导出、CSV 批量保留与前端/CLI 便利功能**：新增 `GET /api/config/export`、`POST /api/config/import`、`GET /api/scopes/{id}/reservations.csv`、`POST /api/scopes/{id}/reservations/import`（支持 dry-run 预检与原子写入）；租约页新增一键「固定 IP」，作用域页新增折叠式引导参数编辑器；`lessorctl` 补齐 `logs`、`audit`、`reservations`、`v6` 与 `config` 子命令。
- **企业 HA 部署模板与 Playwright 前端冒烟测试**：新增 [docker/compose.ha.yml](docker/compose.ha.yml)（双活 `lessord` + PostgreSQL 16 TLS + `gen-pg-certs.sh` + Prometheus + Grafana 15 面板监控大盘）及 [docs/ha-deployment.md](docs/ha-deployment.md)；`ui/` 新增 Playwright 冒烟回归测试套件（`bun run test:e2e`）；沉淀 M9 真机多机型验收手册 [docs/m9-bmc-verification.md](docs/m9-bmc-verification.md)。

### Changed

- **依赖安全升级与 MSRV**：升级 `rusqlite`（0.41）与加密相关传递依赖解决 `cargo-deny` 全部安全公告，移除未使用的 workspace `ipnet` 依赖，工作区 MSRV 提升至 Rust `1.89`。

## [0.0.14] - 2026-12-10

智能租期管理与界面减负：默认 24 小时安全长租期 + PXE 动态短租期自适应 + 地址池紧张自动回收离线租约。

### Added

- **地址池高水位 / 耗尽自动回收离线租约**：直连作用域地址池水位 ≥ 85%（后台巡检）或发生 `PoolExhausted`（15 秒作用域冷却，不阻塞握手）时，自动并发探测并回收确认已离线的动态租约；严格保护在线设备（含 initramfs 下载镜像节点）、静态保留、`Declined` 隔离记录、中继作用域及 120 秒宽限期内租约，并遵守 `--no-probe` / `--observe`。
- **动态 `PXEClient` 短租期自适应**：无静态保留的动态 `PXEClient` 自动收敛为最高 10 分钟（`600` 秒）租期，避免多网口固件遍历长期占池；`HTTPClient` / `iPXE` / `initramfs` / 正式 OS 与静态保留仍使用完整作用域租期。

### Changed

- **默认租期统一为 24 小时并精简界面**：作用域默认租期（`Scope::new`、CLI `--lease-secs` 与前端表单）提升为 `86400` 秒；新建作用域页去掉 7 档场景下拉，将租期收入折叠的「高级选项」；编辑页快捷租期精简为 `1时` / `24时(默认)`。

## [0.0.13] - 2026-12-10

恢复桌面端应用内自动更新签名与 `latest.json` 清单发布。

**升级说明**：本版本轮换了 Tauri 更新签名密钥对（新公钥已内置到桌面端）。`v0.0.12` 及更早的桌面端请先手工下载安装一次 `lessor_0.0.13_x64-setup.exe`，从 `v0.0.13` 起后续版本均可在「关于 → 检查更新」中一键在线升级。

### Changed

- **轮换桌面端自动更新签名密钥**：更新 `ui/src-tauri/tauri.conf.json` 内置公钥，并同步发布签名文件（`.exe.sig`）与 `latest.json`。
- **本地发版自动加载本机签名私钥**：`scripts/local-release.sh` 与 `just release` 在未显式设置 `TAURI_SIGNING_PRIVATE_KEY` 时自动读取本机 `~/.tauri/lessor.key`（或 `TAURI_SIGNING_PRIVATE_KEY_PATH`），本地发版自动完成更新包签名。

## [0.0.12] - 2026-12-10

面向 NVIDIA HGX B200 / ZeroRack 裸金属装机场景的集中增强与全仓稳定性加固。

### Added

- **静态保留 MAC 回退匹配与同 MAC 租约平滑接管**：静态保留查询默认按 `["client-id", "hw-address"]` 依次匹配（可按作用域配置 `reservationIdentifiers`），同一网卡在 UEFI HTTPClient → Linux ipconfig → Ubuntu systemd-networkd（RFC 4361 Option 61）阶段切换客户端标识时，平滑接管同一静态保留 IP 并回收旧租约，避免同 MAC 并发占用多个地址。
- **REST API 读写一致性补齐**：开放 `GET /api/scopes`、`GET /api/scopes/{id}`、`GET /api/scopes/{id}/reservations`（返回扁平 `client` 字段兼容 ZeroRack 契约）、`GET/PATCH /api/scopes/{id}/boot/http-url`（支持 `expected` CAS 校验与 `409 Conflict`）；所有未匹配的 `/api/*` 路径统一返回 JSON `404`，不再落入前端 SPA fallback。
- **按 `vendorClass` 区分引导策略 & 单机保留级网启覆盖**：作用域新增 `bootPolicy`（`all` / `http-only` / `pxe-only`），支持 HTTP-only 模式下忽略 `PXEClient` 请求加速进入 `HTTPClient`；静态保留条目支持 `PATCH /api/scopes/{id}/reservations/{client}` 与单机 `boot` 覆盖（覆写 `httpUrl` 或显式 `disabled` 禁用网启）。
- **结构化 DHCP 事务日志与可观测性增强**：新增 `GET /api/logs`（内存环形缓冲，支持 `mac`、`scopeId`、`limit` 过滤）；前端租约表新增 `vendorClass` 展示列，支持按阶段一眼区分 UEFI / initramfs / Live / OS；支持秒级租约在线探测、链路热插拔监听与直连作用域原地切换网段。
- **Web UI 管理令牌支持与诊断横幅**：支持 `--token`（`authRequired`）会话级令牌输入与 401 自动弹窗提示；界面展示 `quietNote` / `quietHint` 排查横幅、`observing` 只看不答状态标签与首屏加载态。
- **本地发版流水线**：在 `justfile` 与 `scripts/local-release.sh` 沉淀 `just release`（及分步 `release-check` / `release-windows` / `release-linux` / `release-sbom` / `release-docker` / `release-publish`），不依赖 GitHub Actions 额度即可本地完成跨平台构建、SBOM 生成、镜像推送与 GitHub Release 发布。

### Changed

- **静态保留与动态池隔离 + 大镜像租期保障**：允许静态保留 IP 位于动态池外（只要在作用域子网内且合法），动态分配强制避开所有静态保留 IP 与监听地址；优化装机场景推荐租期并在配置校验与前端表单给出大镜像短租期提醒。
- **静态保留 Option 12 下发与续租元数据保留**：命中静态保留时将 `Reservation.hostname` 作为 Option 12 下发并在租约中兜底；客户端续租未携带 Option 12/60 时保留原 `hostname` 与 `vendorClass`。
- **内置引导文件服务流式化**：HTTP 静态文件改为 64 KiB 分块流式传输并附带 `Content-Length` 与 `HEAD` 支持；TFTP 改为按 `blksize` 流式读取、64 并发信号量限流并统一标准 NetASCII 错误文案。
- **Windows `--install-service` 明确提示**：由于 `lessord` 未实现 Windows SCM 控制协议、直接 `sc.exe` 注册必然触发 Error 1053，现快速失败并给出 NSSM / WinSW / 任务计划程序托管指引（保留 `--uninstall-service` 清理旧残留项）。

### Fixed

- **所有 `/api/*` 与 `/readyz` JSON 响应显式附带 `charset=utf-8`**，修复 Windows PowerShell 5.1 下中文网卡名乱码。
- **多直连作用域 `ciaddr` 路由修正**：将 `select_scope` 的 `ciaddr` 优先匹配仅限 `via_relay` 作用域，避免直连客户端跨网段带着旧 `ciaddr` 命中错误作用域。
- **守护进程信号、时钟与写锁加固**：Unix 支持 `SIGTERM` 优雅退出；`--idle-exit` / `uptimeSecs` / `quietNote` 改用单调时钟免疫 NTP 跳变；无绑定监听器时抑制 `quietNote` 误报；配置持久化通过独立 `config_edit_lock` + `spawn_blocking` 在锁外 `fsync` 不阻塞 DHCP 握手；`--observe` 模式下禁止主动探测 API（返回 `409`）；`guard` 放行 `HEAD`。
- **桌面壳与前端细节修复**：桌面壳 `is_up` 改为 HTTP 探测 `/api/state` 特征避免误 attach 到 8080 端口上的其他程序；关闭 `withGlobalTauri` 并在远程 `LESSOR_URL` 下隐藏自动更新入口；租约页切 Tab 自动探测改为 30 秒 `checkedAt` 节流；保留项「禁网启 / 恢复网启」切换不再清空已配置的自定义 `httpUrl`。
- **发现与 CLI 加固**：大网段 / `!sweep` RMCP 响应后补查邻居表回填 MAC；`dhcp_discover` 零填充至 300 字节；Windows ICMP 探测限流 64 并发；`lessorctl` 对回环地址关闭代理并复用 `POST /discover` 响应。

## [0.0.11] - 2026-12-02

### Added

- **`--boot-dir`：内置只读 TFTP 与 HTTP 引导文件服务。** 之前必须另搭
  dnsmasq / MAAS / 一个 Python 脚本才能装机，现场"带一台笔记本插上网线就
  开机装"就不成立。现在一条命令起 DHCP + TFTP(69) + HTTP(8081)，按目录里
  实际存在的 `ipxe.efi` / `undionly.kpxe` / `bootx64.efi` / `boot.ipxe`
  推导引导目标，只填进还没配引导的作用域。配套 `--boot-http` /
  `--tftp-port` / `--tftp-bind`。见 [docs/boot-server.md](docs/boot-server.md)
- **网络引导参数可以在运行时改。** `POST /api/scopes` 与
  `PATCH /api/scopes` 都接受 `boot`（`serverName` / `filename` /
  `nextServer` / `httpUrl` / `ipxeUrl`），PATCH 显式传 `null` 清空。
  之前只能启动时给 CLI 或手写配置文件。`GET /api/state` 一并回显
- **B300 批量 PXE 装机示例。** 按主机 PXE 网卡 MAC 匹配安装配置和目标盘序列号，
  写盘前核对硬件并领取一次性任务，避免重复安装。见 [B300 装机手册](docs/b300-pxe.md)。
- **DHCP 就绪检查。** `/readyz` 检查 UDP 监听器和租约存储，生产 Compose 用它判断
  就绪状态。指标单独记录实际应答发送、发送错误与存储错误。

### Fixed

- 重复 DISCOVER 保留已确认租约的到期时间。被拒绝的 REQUEST 不再占用另一个地址，
  固定保留不会覆盖其他客户端的有效租约。SQLite 写入失败时等待客户端重试。
- 使用 `--config` 时，作用域、静态保留和发现设置先保存再应用。保存失败返回
  HTTP 500，继续使用原配置和租约。
- Linux 监听器核对网卡与监听地址的归属，无法确定时暂停监听并重试。配置文件和管理
  API 会拒绝同时启用重叠的 Relay 作用域。

- **引导文件服务端口被占时会把整个服务带停。** 那个任务挂在 `JoinSet` 里，
  出错返回后被当成"服务不完整"，连 DHCP 一起退出 —— 和"发地址不该被装机
  功能拖累"正好相反。现在记完错误就留在原地，日志也打完整因果链，
  "端口被占"这种真因不再被外层文案盖住

### Changed

- 引导配置的校验收进 `lessor-core`：`httpUrl` / `ipxeUrl` 必须是完整 URL
  （固件拿到裸文件名会当 URL 解析然后什么都不做，现象是"地址拿到了、
  机器不动"）；配了 iPXE 二进制却没配脚本会告警无限自举。启动加载与
  运行时改配置走同一份校验

## [0.0.10] - 2026-09-14

### Fixed

- 发现页把「DHCP 租约」与「地址发现」拆成两列：租约有效只表示地址仍被
  DHCP 保留，不代表设备在线或仍走 DHCP；发现地址另标证据来源（IPMI 应答、
  地址探测、邻居表或已保存记录），不再把历史地址误读成当前状态
- 发布流水线给 NSIS 下载加失败重试，减少偶发网络抖动把发版打断

### Changed

- 「关于」对话框去掉项目主页与更新日志外链；未配置更新公钥时的提示
  不再指向项目主页

## [0.0.9] - 2026-09-10

### Added

- 经 DHCP Relay 服务的作用域可在界面中创建，并可编辑名称、地址池、网关与租期；
  Relay 的远端网段和 `giaddr` 匹配关系保持不可变，避免修改中误服务其他 VLAN
- `GET /api/v1/lease-candidates`：仅返回已启用 Relay 作用域中未过期的 Bound
  租约（作用域、IP、MAC 与时间），供 BMC Provisioner 在 Redfish 验证前取得候选地址
- `docker/Dockerfile.build`：在 Linux Docker 主机上直接构建 lessord，便于现场验证

## [0.0.8] - 2026-09-10

### Fixed

- 发现设备以 MAC 追踪同一台 BMC 的地址变化：当前 DHCP 地址与历史地址明确区分，
  重启后也不会把历史记录误判为当前地址
- 桌面端创建的作用域、租约与发现状态会持久化；重启客户端后可继续查看和使用
- DHCP 状态列改为“当前发现 / 历史发现”，避免把已切为静态 IP 的 BMC 误解为丢失租约

## [0.0.7] - 2026-09-08

### Added

- 发现设置：默认仅手动发现；可改为 5 分钟至 24 小时的低频轻量刷新，或完全禁用。
  完整 IP 段扫描只在用户或 API 明确触发时执行
- 发现设备按类型筛选，BMC 查询可直接读取已确认的缓存结果
- Linux `curl` 与 Windows PowerShell `irm` CLI 安装脚本，安装包包含
  `lessord`、`lessor-netcfg` 与 `lessorctl`

- `justfile`：本地开发编排。`just dev` 构建整套（前端 → lessord → sidecar →
  桌面壳，顺序是硬性的），`just app` 拉起桌面端（已在跑的先杀掉），
  另有 `serve` / `check` / `linux` / `deny` / `e2e` / `service` / `load`。
  每条 recipe 的注释里写了为什么那么做 —— 多数是踩过的坑
- **生产部署 compose**（[docker/compose.prod.yml](docker/compose.prod.yml)）
  和配套的 `.env.example`。之前只在 release 说明里写了句"要 --network host"，
  没有可以直接用的编排

### Changed

- 开发/验证用的容器统一收进 [docker/compose.dev.yml](docker/compose.dev.yml)
  （按 profile 分组），不再散落在 `docker run` 命令里

### Fixed

- **`--config` 指向不存在的文件时直接启动失败**，导致容器部署没法自举 ——
  数据卷第一次挂上来是空的，`docker compose up` 必然第一次就失败，人得先
  手工造一个 JSON。现在文件不存在就按空配置起（零作用域不应答任何请求，
  安全），界面上建好之后写进去。**目录**不存在仍然报错，那多半是路径写错了

## [0.0.6] - 2026-09-06

### Added

- 新建作用域按**地址**（而非网卡名）选择监听点：一张网卡同时有普通地址和
  APIPA 地址时不再选错；也不再自动选第一块网卡 —— 虚拟网卡、VPN 常排在
  物理网卡之前，误选后看似服务已启动，实际收不到直连设备的广播
- 界面标出「监听地址已不在本机」：网卡被换走或地址被改掉时，配置会保留，
  但不再让人对着一个收不到包的作用域发愣

### Fixed

- 配置校验拒绝「地址池包含监听地址」，默认地址池也避开它 —— 客户端拿到
  服务端自己的地址会触发 ARP 冲突，Windows 会把本机地址标成 Duplicate，
  服务端随即失去正常通信能力
- 多地址网卡的发现结果优先归属 DHCP 正在监听的那个地址；没有作用域时
  才退回第一个地址。Windows 会把 APIPA 排在手工地址之前，只取第一个 IPv4
  会让发现结果挂到错的地址上
- 为 `stop_local_server` 补 Tauri 权限定义：自定义命令不在任何插件下，
  原来被 ACL 拦下时报 "Plugin not found"（听着像命令没注册），自动更新
  因此装不下去。停服务发生在下载之前，失败时本机 lessord 不受影响

`justfile`、生产部署 compose 与 `--config` 空文件自举那批改动也随本版进入
代码，但当时留在 `[Unreleased]` 没归版，发 0.0.7 时被一并归进了下面的
0.0.7 条目 —— 按代码归属它们属于这一版，此处保留原记录不改。

## [0.0.5] - 2026-08-29

桌面端从这一版起可以自动更新。

**注意：0.0.4 及更早的桌面端里没有更新功能**，升不到这一版 —— 需要手工装一次。
从 0.0.5 往后才能在"关于"里点更新。

### Added

- **桌面端"关于"与自动更新**：点右上角版本号打开，里面能检查更新、
  确认后自动下载安装并重启。更新包带 minisign 签名，桌面端用内置公钥
  校验，验不过就拒装 —— 没有这道校验，谁能替换发布物谁就能在客户机器上
  执行代码。**确认更新会先停掉本机 lessord**（Windows 上文件被占用装不上去），
  但只停桌面端自己拉起的那个；界面连的是外部实例时不会去动它。
  首次启用需要仓库管理员生成密钥对，见 [docs/desktop-update.md](docs/desktop-update.md)
- 浏览器里打开同一个界面时，"关于"照常可看，只是没有检查更新 ——
  那里没有"程序"可更新

### Fixed

- **改了前端却不会触发 lessord 重新编译。** 界面是 rust-embed 在编译期打进
  二进制的，但 cargo 只盯 `.rs` 文件 —— `ui/dist` 变了而没有 Rust 代码变动时，
  它认为不用重编，二进制里还是上一次的界面。症状很误导：`cargo build` 明明
  跑了几十秒（时间花在依赖上），起来的还是旧界面。补了 `build.rs` 声明依赖。
  CI 每次干净构建所以没暴露，只有本地开发会中招

## [0.0.4] - 2026-08-29

这一版把服务从"能放着不管"推到"敢放进企业网里"：跨网段（DHCP 中继）、
服务降权不再以 root 运行、依赖漏洞进 CI 闸门。

仍是 0.0.x —— `v0.1` 的门槛是真机 BMC 验证（ROADMAP 的 M9），还没过。
现有客户端矩阵是 VMware 固件 + Linux 客户端 + 真 iPXE，一台真 BMC 都没有。

### 升级注意（只影响用 `--install-service` 的 Linux 部署）

**systemd 服务现在以 `lessord` 用户运行，不再是 root。** 相应地，
`--config` / `--lease-db` / `--capture` 必须放在 `/var/lib/lessord/` 下 ——
配置写回是"同目录建临时文件再改名"，需要父目录的写权限，服务只在那个目录里
有。重新注册时如果路径不在那儿，**会在注册前就拒绝**并告诉你怎么放：

```bash
sudo mkdir -p /var/lib/lessord && sudo cp <你的配置> /var/lib/lessord/
lessord --install-service --config /var/lib/lessord/lessor.json ...
```

已经装好的服务不受影响（unit 文件只在重新注册时才重写）。

### Added

- 实时报文日志带上客户端自报的 option 60（设备类型）—— 现场一屏 MAC
  谁也认不出哪台是哪台。**未应答的事件也带**，那正是要排查的那一台
- 租约表里的地址可以点开，直接打开该设备的 Web 界面（`https://<地址>/`）——
  上架时拿到地址的下一步几乎总是"点进去看看"
- **跨网段服务（DHCP 中继）**：作用域标上 `viaRelay` 就能服务一个本机没有
  地址的网段 —— 由路由器上的 `ip helper-address` 把请求转过来。企业里多网段
  DHCP 基本都这么跑。配置示例与坑见 [docs/dhcp-relay.md](docs/dhcp-relay.md)
- 界面上经中继的作用域，"本机地址"一栏显示"经 DHCP 中继"而不是空值
- 应答原样带回 option 82（中继代理信息，RFC 3046 的 MUST）。交换机靠它把
  应答送回客户端所在的物理端口，不带回去有的中继代理会直接丢掉 ——
  现象是"服务端一行行已应答、客户端一个都收不到"，且只在真交换机上出现

- CI 增加依赖树策略检查（`cargo-deny`）：已知漏洞、许可证、依赖来源。
  策略在 [deny.toml](deny.toml)，每条都写了理由
- 发布物增加 SBOM（SPDX，含 Rust 与前端两侧依赖），供客户的安全扫描使用

- **systemd 服务不再以 root 运行**：专用 `lessord` 用户 + 只保留
  `CAP_NET_BIND_SERVICE` + 一组 systemd 沙箱。租约库与配置文件放
  `/var/lib/lessord`（由 systemd 建好并归属给服务用户）——
  配置写回需要父目录写权限，所以这些文件必须在服务自己拥有的目录里；
  不在的话注册时会明确拒绝并说清怎么放

### Fixed

- **`--install-service` 带相对路径必然坏掉。** 服务的工作目录不是你注册时
  那个目录，`--config ./lessor.json` 装完立刻找不到文件然后反复重启。
  现在 `--config` / `--lease-db` / `--capture` 会在注册时展开成绝对路径
- **`--install-service` 会报假的成功。** 启动命令成功不等于服务在跑 ——
  进程被拉起后立刻退出也算成功，于是打印"已注册并启动"而服务正在崩溃循环里。
  现在装完会确认服务真的活着，没活成就返回非零并给出排查指引
- **升级 `dhcproto` 0.14 → 0.15，修掉一个已知漏洞**：0.14 传递依赖的
  `hickory-proto` 0.25.2 存在 RUSTSEC-2026-0119（DNS 名字压缩的 O(n²) 导致
  CPU 耗尽）。0.15 带的是修复版 0.26.1。这是 CI 接入 `cargo-deny` 后
  第一次扫描就查出来的 —— 此前三个版本对依赖漏洞状况完全无感
- **经中继网段的客户端续租会被误 NAK。** 续租是客户端直接单播给服务器的，
  不经过中继，报文里没有 `giaddr` 只有 `ciaddr`；原来判断客户端在哪个网段时
  漏了 `ciaddr` 这一层，会退回用收包监听器的地址 —— 那在另一个网段里，
  于是选错作用域并回 NAK，把一个正在正常工作的客户端逼得丢掉租约重来
- 配置校验原来拒绝一切"没有本机地址"的作用域，导致跨网段配置根本写不出来。
  现在认 `viaRelay`；不标仍然拒绝（忘配监听器是最常见的配置错误），
  但报错会指出中继这条路

## [0.0.3] - 2026-08-28

这一版把服务从"能发地址"推到"能放着不管"：运行时改配置、租约落盘、
注册成系统服务、不发别人占着的地址、现场出问题时自己说清楚该查什么。

仍是 0.0.x —— `v0.1` 的门槛是真机 BMC 验证（ROADMAP 的 M9），还没过。
现有的客户端矩阵是 VMware 固件 + Linux 客户端 + 真 iPXE，没有任何一台真 BMC。

### Added

- 界面上新建作用域（`POST /api/scopes`），建完自动在对应网卡起监听器 ——
  不必带 `--listen/--pool` 启动，服务先跑起来、配置在应用里做
- `--serve-empty`：不带作用域启动（零作用域时不应答任何 DHCP 请求）
- 写操作守卫：`Host` 必须是 IP 字面量（防 DNS rebinding）；
  配了 `--token`（或 `LESSOR_TOKEN`）时写操作需带 `Authorization: Bearer`
- 作用域改名 / 改池 / 启停 / 删除（`PATCH`、`DELETE /api/scopes/{id}`），
  删除时连带清掉该作用域的租约
- 静态保留增删（`/api/scopes/{id}/reservations`）—— 现场把 BMC 钉死到
  规划地址靠它；加保留时会顶掉压在该地址上的他人动态租约
- `--open`：启动后自动打开浏览器指向本机控制台
- `--lease-db <路径>`：租约落到 sqlite 文件，重启不丢。不给则仍只在内存里
  （现场临时用正合适）。损坏的库文件会明确报错拒绝，不会被静默清空
- `--install-service` / `--uninstall-service`：注册成 systemd 单元或 Windows
  服务，开机自启、崩溃自拉起。非特权身份下给出可操作的报错
- 给了 `--config` 时，界面上的配置改动会写回文件（先写临时文件再原子改名），
  常驻服务重启后配置还在
- `/metrics`：Prometheus 文本格式，含报文/OFFER/ACK/NAK/丢弃计数、
  运行时长、各作用域的容量与占用
- **地址冲突探测**：后台持续扫描地址池，被别人静态占用的地址不再发出去。
  探测不在握手路径上（走缓存，不拖慢分配），也不需要特权。
  `--no-probe` 可关（给禁止主动探测的网络）
- **同网段其他 DHCP 服务器告警**：启动时探一次，发现了就告警而不是闷头
  抢答 —— 旁挂到 MAAS 装机网段上时这条能救命。检查做不成时会明说
  "没能进行"，不会伪装成"未发现"
- 池满的事件会说清是谁占着（"地址池已耗尽（探测到 6 个地址被静态占用：
  192.168.73.5 被 00:0c:29:… 占用 …）"）—— 池满经常是配置问题不是容量问题
- **"监听中但一个请求都没收到"会主动报出来**，日志和界面上都给按可能性
  排好序的排查清单（Windows 上第一条是防火墙），每条都带能直接照抄的命令
- **网卡热插拔自动恢复**：网卡被拔掉或禁用时停止应答并说明原因，插回来后
  3 秒内自动重新监听，不用重启服务
- `--idle-exit <秒>`：闲置这么久就自行退出，给"装完机走人"用。
  常驻部署不要开
- 现场 runbook（[docs/field-runbook.md](docs/field-runbook.md)）—— 从插网线
  到走人，含需要管理员的三处分别是什么，以及远程（Tailscale/VPN）该怎么做
- `--capture <路径>`：把收到的每个报文原样存成 JSONL（含原始字节）。
  捕获发生在解码之前 —— 解不出来的包最值钱。不需要抓包驱动，也不需要特权
- `--replay <路径>`：离线重放捕获文件，走真正的决策层逐条给出结论，
  无法解码的单独列出并带上原始字节
- `--observe`：只看不答。收包、记录、界面上显示"本来会怎么答"，但一个字节
  都不发。挂在已经有 DHCP 的生产网段上取证时必须开

### Changed

- 地址分配改为**原子占位**（`LeaseStore::try_claim`）：挑中即占、占不到换
  下一个候选。原来"先判断再写入"之间的窗口在多实例共享存储下会把同一个 IP
  发给两台机器 —— 这是后续多实例高可用的前提
- **桌面端双击直接进界面** —— 不再先显示"连不上 lessord"的表单页。
  没有作用域时由界面自己用"开始发地址"的空状态卡片处理

### Fixed

- 自己发出去的"同网段还有没有别的 DHCP"探测包会广播回自己的监听器，
  被当成一个真客户端应答 —— 每次启动白占池里一个地址直到 OFFER 过期，
  界面上还多一条根本不存在的客户端记录
- 几处报错文案中间夹着一长串空格（多行字符串少了续行符），读起来像断了：
  没给 `--listen` / `--pool` 时的提示、以及绑定端口失败时的提示
- 收包出错时只是记一条日志然后接着循环 —— socket 已经废了却停不下来，
  会变成刷屏的死循环。同时不再把 Windows 的 `WSAECONNRESET` 当成致命错误
  （网段上有机器没开 DHCP 客户端就会触发它，和本次收包无关）
- 任务提前结束时退出码是 0，systemd 的 `Restart=on-failure` 和 Windows
  服务的失败重启都因此不会拉起它。现在返回非零
- 收到无法解析的报文只在 debug 级留一行且不带原始字节 —— 那恰恰是最需要
  看见的东西。改为 warn 并带上完整的十六进制

进行中的工作见 [ROADMAP.md](ROADMAP.md)。

## [0.0.2] - 2026-08-28

### Added

- 桌面端 attach-first：启动先探测 lessord，已在跑就只当客户端；
  没在跑时回退页给出"启动本机实例"表单 —— 选网卡、自动建议地址池、
  一键拉起随包自带的 lessord（Tauri sidecar），就绪后自动进入界面
- 强杀外壳（任务管理器/崩溃）时子进程由 Windows Job Object 兜底回收，
  不留无人管的 DHCP 服务器
- NSIS 安装程序随包自带 `lessord.exe`，装完即用，无需先手工起服务

### Fixed

- 正常关窗时子进程残留：只监听 `Exit` 不够，关最后一个窗口先到的是
  `ExitRequested`，两个都处理后实测归零
- 回退页脚本因缺失 `#cmdline` 元素抛异常整段静默失效（表单不显示）；
  补元素并加缺失即报错的守卫
- 回退页轮询探测在桌面壳里永不成功：管理接口刻意不发 CORS 头，
  探测改为 `no-cors` 模式（只判连通，跳转不受 CORS 约束）

## [0.0.1] - 2026-08-28

首个发布。

### Added

- **DHCPv4 服务端**：作用域 / 地址池 / 排除区间 / 静态保留 / 租约状态机，
  RFC 2131 决策层为纯函数（42 条协议行为测试）；option 61 的 `01+MAC`
  形式归一化，按 MAC 配的保留对真实客户端生效
- **三平台收发**：Linux `SO_BINDTODEVICE`、Windows 绑具体网卡地址
  （实测受限广播会投递）、macOS 无法隔离时如实告警；应答源端口恒为 67
  （PXE 固件的硬性要求）；收发共用单 socket
- **免特权运行**：Windows 直接跑；Linux `setcap cap_net_bind_service+ep`
  一次后普通用户运行。唯一需要特权的改网卡地址操作拆成独立的
  `lessor-netcfg`（权限不足退出码 77，与参数错误 2 区分）
- **网络引导**：按 option 60/77 区分 PXE 固件 / UEFI HTTP Boot / iPXE /
  普通客户端，各发各的引导目标（`--boot-file` / `--http-boot-url` /
  `--ipxe-url`）；iPXE 先于 option 60 判定，杜绝无限自举；
  option 60 与 43 成对下发
- **内嵌 Web 界面**（rust-embed，单二进制）：作用域、租约（可撤销）、
  实时报文日志（WebSocket，含未应答原因）、设备发现
- **设备发现**：RMCP Presence Ping（UDP 623）+ 邻居表，找已配静态 IP、
  不来要地址的机器；解析与系统语言无关
- **桌面端**：Tauri 2 外壳加载同一份界面（本版本为纯客户端，
  `LESSOR_URL` 可指向远程实例）
- **发布渠道**：Docker Hub（`willdockerhub/lessord`）与阿里云 ACR
  （`registry.cn-shenzhen.aliyuncs.com/willspace/lessord`）镜像；
  NSIS 桌面安装程序；Linux / Windows 命令行压缩包

[Unreleased]: https://github.com/weironz/lessor/compare/v0.0.14...HEAD
[0.0.14]: https://github.com/weironz/lessor/compare/v0.0.13...v0.0.14
[0.0.13]: https://github.com/weironz/lessor/compare/v0.0.12...v0.0.13
[0.0.12]: https://github.com/weironz/lessor/compare/v0.0.11...v0.0.12
[0.0.11]: https://github.com/weironz/lessor/compare/v0.0.10...v0.0.11
[0.0.10]: https://github.com/weironz/lessor/compare/v0.0.9...v0.0.10
[0.0.9]: https://github.com/weironz/lessor/compare/v0.0.8...v0.0.9
[0.0.8]: https://github.com/weironz/lessor/compare/v0.0.7...v0.0.8
[0.0.7]: https://github.com/weironz/lessor/compare/v0.0.6...v0.0.7
[0.0.6]: https://github.com/weironz/lessor/compare/v0.0.5...v0.0.6
[0.0.5]: https://github.com/weironz/lessor/compare/v0.0.4...v0.0.5
[0.0.4]: https://github.com/weironz/lessor/compare/v0.0.3...v0.0.4
[0.0.3]: https://github.com/weironz/lessor/compare/v0.0.2...v0.0.3
[0.0.2]: https://github.com/weironz/lessor/compare/v0.0.1...v0.0.2
[0.0.1]: https://github.com/weironz/lessor/releases/tag/v0.0.1
