# M9 · 真机 BMC 多机型验收操作手册

本文档把 [ROADMAP.md](../ROADMAP.md#m9--真机-bmc-验证现场形态发布-gate) 中 M9 的两半验收项（**M9a 远程抓包取证与离线重放**、**M9b 现场闭环与干净 Win11 整机走查**）拆成可直接执行的步骤与验收记录表，待具备机房环境/维护窗口时直接照做并填表归档。

> 为什么拆成两半：M9a 走 `--observe` 只收不发，**不碰生产网络，随时可做**；M9b 需要独占测试网段或维护窗口，等窗口到了再做。两半全部通过才算完成 M9 发布 gate。

---

## 一、M9a · 远程抓包取证与离线重放（零生产风险）

### 目标与验收标准

- 采集 **≥3 款真机 BMC（含 B300，如 B300 / Dell iDRAC / HPE iLO / Supermicro）** 的真实 DHCP 报文；
- 将捕获文件带回本地 `--replay`，逐条过真实决策层；
- **验收判据**：重放报告中**无法解码的条目为 0**，或每条非标准编码/厂商怪癖都已固化为 `crates/lessor-core/tests/decision.rs` 回归测试并补齐文档。

### 操作步骤

#### 1. 选择接入方式（二选一，全程 `--observe` 绝不发包抢答）

- **路线 A：同二层（推荐，免路由器变更）**
  在机房找一台和目标 BMC 位于同一 VLAN / 二层的跳板机，直接监听它在该 VLAN 的 IP：

  ```bash
  lessord --listen <本机在BMC网段的IP> \
          --pool <同网段任意一段占位池，如 192.168.88.100-192.168.88.200> \
          --observe \
          --capture bmc-capture.jsonl
  ```

- **路线 B：经路由器中继（无需在目标网段部署机器）**
  1. 在网关路由器 / 三层交换机的 BMC VLAN 接口上**追加一条** `ip helper-address <lessord所在IP>`（保留原有生产 DHCP 的 helper 不动）；
  2. 准备一份带 `viaRelay: true` 的配置（参考 [dhcp-relay.md](dhcp-relay.md)），然后以只观察模式启动：

     ```bash
     lessord --config observe-relay.json --observe --capture bmc-capture.jsonl
     ```

#### 2. 攒够真实握手样本

- 挂着进程等待各机型 BMC 自然续租，或在非生产/测试机上触发握手（例如 `ipmitool mc reset cold` 重启 BMC、或拔插 BMC 网线）；
- 尽量覆盖每款机型的 `DISCOVER`、`REQUEST`（以及可能发出的 `INFORM` / `DECLINE` / `RELEASE`）；
- 同步登记每台样本机的**厂商与型号、BMC 固件版本、MAC 地址**，便于事后对照厂商特有选项（如 Option 61 / Option 60 / Option 43 / BOOTP flags）。

#### 3. 带回本地离线重放

把 `bmc-capture.jsonl` 拷贝到本地，走真实决策层逐条重放：

```bash
lessord --replay bmc-capture.jsonl \
        --listen 192.168.88.1 \
        --pool 192.168.88.100-192.168.88.200
```

#### 4. 排查与固化

- 重点查看输出中是否出现**无法解码的报文**（工具会打印原始 hex 字节）或**预期外的丢弃 / NAK**；
- 每发现一类真机怪癖：
  1. 把原始报文字节抽成回归用例加入 `crates/lessor-core/tests/decision.rs`；
  2. 在 `docs/` 中记录复盘；
  3. 重新运行 `--replay` 确认已通过。

---

## 二、M9b · 现场闭环与干净 Win11 整机走查（需独占网段 / 维护窗口）

### 目标与验收标准

- **≥3 款真机 BMC（含 B300）**：插线即可拿到租约（若出厂关闭 DHCP，则经 `discovery` RMCP + 邻居表兜底找到），界面上的 **MAC ↔ IP 与机箱/托盘物理标签逐一对得上**；
- **干净 Win11 整机走查**（补齐 M8 遗留项）：干净 Win11 + **非管理员账户** + **默认开启防火墙** + **USB 网卡**，按 [field-runbook.md](field-runbook.md) 从零走通，并验证 **USB 网卡热插拔可自动恢复**；
- BMC Web 跳转为附带能力，不设强制验收。

### 操作步骤

#### 1. 环境准备（严格模拟现场交付条件）

- 准备一台**未安装开发环境、保持 Windows Defender 防火墙默认开启**的 Win11 笔记本；
- 使用**普通标准用户（非管理员）**登录，接上一块 **USB 网卡**，连入与生产隔离的测试交换机（下挂 ≥3 款待测服务器 BMC，含 B300）；
- 下载未签名的 `lessor` 桌面安装包（或 `lessor-*-x86_64-windows.zip`）：
  - 若使用安装包，确认 SmartScreen 弹窗可通过「更多信息 → 仍要运行」正常完成安装与启动。

#### 2. 按权限边界分步启动（核对 [field-runbook.md](field-runbook.md#需要管理员的地方一共三处)）

1. **第 1 处（需管理员）—— 给 USB 网卡配测试网段静态 IP**：
   ```powershell
   New-NetIPAddress -InterfaceAlias "<USB网卡名>" -IPAddress 192.168.88.1 -PrefixLength 24
   ```
   （也可验证随包 `lessor-netcfg` 的提权与报错提示是否清晰。）
2. **以普通用户直接启动 `lessord` / 桌面端（不要提权）**：
   ```powershell
   lessord.exe --listen 192.168.88.1 --pool 192.168.88.100-192.168.88.200 --open
   ```
   确认服务正常绑上 UDP 67 并打印 `开始监听 server_ip=192.168.88.1`。
3. **验证默认防火墙静默告警 + 第 2 处（需管理员）放行入站 UDP 67**：
   - 先**不**放行防火墙，保持无请求满 **60 秒**，确认 Web UI 顶部自动出现黄色静默排查提示并给出放行命令；
   - 照提示以管理员执行放行命令：
     ```powershell
     New-NetFirewallRule -DisplayName lessord -Direction Inbound -Protocol UDP -LocalPort 67 -Action Allow
     ```
   - 确认收到首条 DHCP 报文后，顶部黄色静默提示自动消失。

#### 3. 三款真机 BMC 插线闭环

逐台将 ≥3 款机器（含 B300）的 BMC 口接入测试交换机并上电或重置：

- **默认启用 DHCP 的机型**：
  - 在「实时日志」页观察 `DISCOVER → OFFER → REQUEST → ACK`；
  - 在「租约」页确认已分配地址。
- **出厂关闭 DHCP / 预设静态 IP 的机型（重点观察 B300）**：
  - 切换到「发现设备」页触发扫描，确认通过 RMCP + 邻居表兜底识别到设备 IP 与 MAC。
- **物理标签核对**：
  - 将 Web UI 中每台设备的 **MAC ↔ IP** 与机器机箱/托盘物理标签逐条核对并记入下表。

#### 4. USB 网卡热插拔恢复验证

1. 服务正常运行期间，直接**拔掉 USB 网卡**：
   - 确认 `lessord` 进程**不退出、不刷屏**；
   - 日志打印监听地址失效与退避重试提示，且停止对外应答（不拿已失效 IP 继续发租约）。
2. **重新插回 USB 网卡**（等待系统恢复静态地址）：
   - 确认**无需重启 `lessord`**，监听器自动重新绑定并打印 `开始监听`；
   - 重新接入或重启一台 BMC，确认可以正常拿到租约。

---

## 三、验收记录表（现场执行后填写）

### M9a 抓包与重放记录

| 序号 | 机型 / 厂商 | BMC 固件版本 | 采集方式（同二层 / Relay） | 捕获报文数 | 无法解码条数 | 发现的怪癖与对应测试/文档 |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | B300 | | | | | |
| 2 | | | | | | |
| 3 | | | | | | |

### M9b 现场闭环与 Win11 走查记录

| 检查项 | 实测结果（通过 / 异常说明） | 备注（标签 MAC ↔ IP / 日志摘要） |
| --- | --- | --- |
| 干净 Win11 + 非管理员启动 `lessord` | | |
| 默认防火墙静默 60s 告警 → 放行 UDP 67 后恢复 | | |
| 机型 1（B300）插线拿租约或 `discovery` 兜底 + 标签一致 | | |
| 机型 2 插线拿租约或 `discovery` 兜底 + 标签一致 | | |
| 机型 3 插线拿租约或 `discovery` 兜底 + 标签一致 | | |
| USB 网卡热拔出停答不崩 + 插回自动恢复发地址 | | |

### 收尾归档

两张表全部勾选通过后，将实测摘要迁入 [ROADMAP-done.md](../ROADMAP-done.md) 并更新 [ROADMAP.md](../ROADMAP.md) 完结 M9。
