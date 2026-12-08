# IDC 网络架构（只读采集快照）

> 采集日期：2026-09-11。本文根据交换机的接口、VLAN、LACP、LLDP、BGP 及既有只读诊断结果整理；**没有执行任何配置修改**。账号密码等认证信息不写入本文。

## 1. 总览

当前网络由两组双机冗余结构组成：

- **业务网汇聚对**：`W6940-TAN-L01` / `W6940-TAN-L02`，为 B300 服务器的两张业务网卡提供双归属接入，并为 VLAN 10、20 提供相同的网关地址。
- **OOB/BMC Spine 对**：`W6510-00B-Spine-01` / `W6510-00B-Spine-02`，为服务器业务、BMC、管理等网段提供共享网关，并分别下联两台 Leaf。
- **OOB/BMC Leaf**：`W6510-00B-Leaf-01` 已完成采集；`W6510-00B-Leaf-02` 可由 Spine 的 LLDP 看到上联，但管理 SSH 当前超时，因此其叶侧 VLAN 端口清单未验证。

```mermaid
flowchart TB
  subgraph BUS[业务网汇聚对]
    L01[W6940-TAN-L01\n172.31.50.3]
    L02[W6940-TAN-L02\n172.31.50.4]
    L01 <-- "PC150：3 × 100G\nVLAN 10 / 20 / 2000" --> L02
  end
  subgraph SPINE[OOB / BMC Spine 对]
    S01[W6510-00B-Spine-01\n172.31.50.5]
    S02[W6510-00B-Spine-02\n172.31.50.6]
    S01 <-- "PC150：3 × 25G\nVLAN 2000 / 3000" --> S02
  end
  subgraph LEAF[OOB / BMC 接入]
    F01[W6510-00B-Leaf-01\n172.31.50.7]
    F02[W6510-00B-Leaf-02\n172.31.50.12\nSSH 未通，待采集]
  end
  B300[B300-01 … B300-32\n双业务网口] --> L01
  B300 --> L02
  L01 --> S01
  L01 --> S02
  L02 --> S01
  L02 --> S02
  S01 --> F01
  S02 --> F01
  S01 --> F02
  S02 --> F02
  F01 --> BMC[BMC / OOB 设备]
  F02 --> BMC
```

图中的双机关系来自共享网关地址、跨两台设备的 LACP，以及三链路 `PortChannel150`。这是冗余对的强证据；具体 MLAG/ICCP 域、角色和 keepalive 状态仍需补采。

## 2. 设备清单

| 层级 | 设备 | 管理 IP | 平台 | 当前采集状态 |
| --- | --- | --- | --- | --- |
| 业务汇聚 | W6940-TAN-L01 | 172.31.50.3 | M2-W6940-128QC，Broadcom | 已采集 |
| 业务汇聚 | W6940-TAN-L02 | 172.31.50.4 | M2-W6940-128QC，Broadcom | 已采集 |
| OOB/BMC Spine | W6510-00B-Spine-01 | 172.31.50.5 | M2-W6510-48V8C，Broadcom | 已采集 |
| OOB/BMC Spine | W6510-00B-Spine-02 | 172.31.50.6 | M2-W6510-48V8C，Broadcom | 已采集 |
| OOB/BMC Leaf | W6510-00B-Leaf-01 | 172.31.50.7 | M2-W6510-48GT4V，Broadcom | 已采集 |
| OOB/BMC Leaf | W6510-00B-Leaf-02 | 172.31.50.12 | 未读取 | 管理 SSH 超时 |

所有已采集设备运行 SONiC / Debian 12；管理地址不等同于业务流量路径。

## 3. 三层网段与网关

### 3.1 业务汇聚对

| VLAN | 网段 / 网关 | 承载位置 |
| --- | --- | --- |
| 10 | 172.16.10.254/24 | B300 下联 PortChannel1–40 为 untagged；两台 6940 的 PC150 为 tagged |
| 20 | 172.16.20.254/24 | 两台 6940 的 PC150 为 tagged |
| 2000 | L01: 172.31.255.253/30；L02: 172.31.255.254/30 | 两台 6940 的 PC150 为 tagged，对端互连三层地址 |

业务汇聚对 Loopback 分别为 `172.31.254.3/32` 与 `172.31.254.4/32`。

### 3.2 OOB/BMC Spine 对

两台 Spine 都呈现相同的用户网关地址；`.254` 不是单台设备独占地址。

| VLAN | 网段 / 网关 | Leaf-01 的已验证承载方式 |
| --- | --- | --- |
| 30 | 172.16.30.254/24 | 上联 PC1 tagged；Ethernet48 untagged |
| 40 | 172.16.40.254/24 | BMC 网段；Ethernet1–37 untagged，上联 PC1 tagged |
| 50 | 172.16.50.254/24 | 上联 PC1 tagged；Leaf-01 自身为 172.16.50.253/24 |
| 51 | 172.31.50.254/24 | Ethernet38–47 untagged，上联 PC1 tagged |
| 60 | 172.16.60.254/24 | 上联 PC1 tagged |
| 2000 | Spine-01: 172.31.255.249/30；Spine-02: 172.31.255.250/30 | 两台 Spine 的 PC150 tagged |
| 3000 | 172.31.255.18/29 | PC47、PC48 untagged，PC150 tagged |

Spine Loopback 分别为 `172.31.254.1/32`（Spine-01）及 `172.31.254.4/32`（Spine-02）。

## 4. 已确认的物理与聚合链路

### 4.1 B300 到业务汇聚

LLDP 证实 B300-01 至 B300-32 的两张业务网口分别双归属到两台 6940：

- L01 的 `PortChannel1–40` 分别由单根端口组成，接入 B300 的 `enp144s0f1np1`。
- L02 的同编号 `PortChannel1–40` 也为单根端口，接入同一批 B300 的 `enp144s0f0np0`。
- 服务器端是否把两条链路配置为 bond，需从服务器侧另行核实。

L01/L02 的 `PortChannel150` 由 `Ethernet497`、`Ethernet501`、`Ethernet505` 三条链路组成，LLDP 对端均为另一台 6940 的 Eth125–127。

### 4.2 业务汇聚到 Spine

| 业务汇聚侧 | 对端 Spine 侧 | 本端三层地址 | 状态 |
| --- | --- | --- | --- |
| L01 Ethernet489 | Spine-01 Ethernet49 | 172.31.255.6/30 | up/up |
| L01 Ethernet493 | Spine-02 Ethernet49 | 172.31.255.10/30 | up/up |
| L02 Ethernet489 | Spine-01 Ethernet53 | 172.31.255.242/30 | up/up |
| L02 Ethernet493 | Spine-02 Ethernet53 | 172.31.255.246/30 | up/up |

这些是四条独立三层链路，不是跨四台设备的 LACP。

### 4.3 Spine 对与 Leaf

| 链路角色 | Spine-01 | Spine-02 | 对端 |
| --- | --- | --- | --- |
| Spine 对等互连 | Ethernet42/43/44，PC150 | Ethernet42/43/44，PC150 | 彼此相连，三条 25G 均已选中 |
| Leaf-01 上联 | Ethernet5，PC3 | Ethernet5，PC3 | Leaf-01 Ethernet49 / Ethernet50，组成 PC1 |
| Leaf-02 上联 | Ethernet6，PC4 | Ethernet6，PC4 | Leaf-02 Ethernet49 / Ethernet50（LLDP 已证实） |

Leaf-01 的 `PortChannel1` 由 Ethernet49 与 Ethernet50 组成，均为 LACP selected，承载 VLAN30、40、50、51、60 的 tagged 流量。

### 4.4 防火墙与服务器接入

- Spine-01 Ethernet47 / Ethernet48 分别连接 `3DStor-FW01` / `3DStor-FW02` 的 `x1`；Spine-02 的对应端口连接两台防火墙的 `x2`。Spine 上显示 PC47、PC48 为 10G LACP，属于 VLAN3000 相关承载。
- Spine 对还存在若干服务器 LACP，例如 PC1 使用 Ethernet3、PC2 使用 Ethernet4。未逐台采集主机端配置，因此本文不强行映射到具体业务服务。

### 4.5 动态路由：四条 eBGP 会话与 ECMP

BGP 只部署在两台 6940 与两台 Spine 之间；Leaf-01 没有 BGP 实例。它使用跨两个自治系统的 eBGP：

| 发起侧 | 本端 AS / Router ID | 对端 | 对端 AS | 当前状态 |
| --- | --- | --- | --- | --- |
| L01 | AS 65501 / 172.31.254.3 | Spine-01 `172.31.255.5` | AS 65502 | Established |
| L01 | AS 65501 / 172.31.254.3 | Spine-02 `172.31.255.9` | AS 65502 | Established |
| L02 | AS 65501 / 172.31.254.4 | Spine-01 `172.31.255.241` | AS 65502 | Established |
| L02 | AS 65501 / 172.31.254.4 | Spine-02 `172.31.255.245` | AS 65502 | Established |

四条会话均已建立约 3–4 天，收发队列为 0。路由表显示双下一跳 ECMP：

- L01 / L02 从两台 Spine 学习 `172.16.30.0/24`、`172.16.40.0/24`、`172.16.50.0/24`、`172.16.60.0/24`、`172.31.50.0/24` 和默认路由。
- Spine-01 / Spine-02 从两台 6940 学习 `172.16.10.0/24` 与 `172.16.20.0/24`。

业务网与 BMC 网的跨网段流量可从 6940 到两台 Spine 做 ECMP；而 VLAN40 从 Spine 到 Leaf 的二层/聚合回程选择不由 BGP 决定。

## 5. BMC / VLAN40 的流量路径

以已定位的 BMC `172.16.40.36`（MAC `a0:42:3f:4f:52:96`）为例：

```text
三层客户端
  → Spine-01 或 Spine-02 的 VLAN40 共享网关 172.16.40.254
  → 对应 Spine 的 PC3
  → Leaf-01 PC1（Ethernet49/50，按哈希择路）
  → Leaf-01 VLAN40 access port
  → BMC 172.16.40.36
```

VLAN40 是“上联带标签、BMC 接入口不带标签”的模型。DHCP relay 或静态地址排障至少要区分 BMC 接入端口、Leaf 上联聚合、Spine 共享网关，以及回程 ECMP/LAG 哈希；不能只通过某台 Spine 自身的 `ping` 判断端到端可达性。

此前只读测试发现：从 `172.16.30.34` 访问该 BMC 时，按五元组计算回程从 Leaf-01 选中 Spine-01 的三组 HTTPS 请求成功，选中 Spine-02 的四组超时。该结果将问题范围收敛到 Spine-02 方向的回程分支，但不是现场抓包，不能单独作为故障根因结论。

## 6. 当前风险与待补信息

1. **Leaf-02 管理不可达**：`172.31.50.12:22` 从当前管理路径超时。Spine LLDP 显示其上联存在，但无法确认其 VLAN 成员、软件版本和控制面状态。
2. **VLAN40 共享网关的硬件下发一致性**：此前检查中，Spine-02 的 VLAN40 软件态共享网关 MAC 与部分 ASIC per-VLAN 表项不一致。尚未做任何修复；应设计最小修复与回退后验证。
3. **Router ID / Loopback 地址重复**：L02 与 Spine-02 都使用 `172.31.254.4` 作为 BGP Router ID，分别位于 AS 65501 与 AS 65502。四条 eBGP 会话当前正常，因此这不是 BMC 不通的直接证据；但 Router ID 应在可见路由域中保持唯一，后续扩展 iBGP、路由反射或监控前应消除歧义。
4. **管理面与业务面分离**：交换机管理使用 `172.31.50.0/24`，而 VLAN51 的用户侧网关也是 `172.31.50.254/24`。当前可访问不代表二者必在同一安全域；仍需补充物理 OOB、VRF、ACL 与防火墙边界。

## 7. 后续只读采集建议

- 恢复 Leaf-02 管理 SSH 后，与 Leaf-01 并排采集 VLAN、PC1、LLDP、接口状态和系统版本。
- 从两组冗余对采集 MLAG/ICCP 域、peer-link、keepalive、系统 MAC / 虚拟 MAC 和角色状态。
- 导出 VRF、静态路由 / BGP 邻居、ACL 和防火墙策略摘要，建立管理网、业务网到 BMC 网的完整三层边界图。
- 将 B300 业务 NIC、BMC MAC、机柜位置和交换机端口维护为独立资产清单；拓扑文档仅保存稳定的链路与网段关系。
