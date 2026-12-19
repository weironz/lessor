# 企业级高可用（Active-Active HA）与可观测性部署指南

本文介绍如何使用仓库自带的 Docker Compose 模板部署**双活 `lessord` 集群 + TLS 加密 PostgreSQL 16 + Prometheus + Grafana**，覆盖证书签发、RBAC 与审计日志、双节点配置热同步验证、租约故障切换以及 Linux `network_mode: host` 与 DHCP 中继（Relay）拓扑排查。

---

## 1. 架构概览

```text
                      ┌────────────────────────────┐
                      │   客户端 / 交换机 DHCP Relay  │
                      └───────┬────────────┬───────┘
                              │ UDP 67     │ UDP 67
                              ▼            ▼
                 ┌─────────────────┐  ┌─────────────────┐
                 │    lessord-1    │  │    lessord-2    │
                 │ host network    │  │ host network    │
                 │ HTTP :8080      │  │ HTTP :8081      │
                 │ /metrics /readyz│  │ /metrics /readyz│
                 └────────┬────────┘  └────────┬────────┘
                          │ TLS (sslmode=require)
                          │ --lease-pg + --pg-shared-config
                          ▼                    ▼
                 ┌──────────────────────────────────────┐
                 │         PostgreSQL 16 (TLS)          │
                 │  leases / leases6 / lessor_config    │
                 └──────────────────────────────────────┘

                 ┌─────────────┐      ┌─────────────────┐
                 │ Prometheus  │─────►│     Grafana     │
                 │ :9090       │      │ :3000           │
                 │ 抓取两节点   │      │ Lessor Overview │
                 └─────────────┘      └─────────────────┘
```

核心设计机制（与 `lessord` 实现一一对应）：

- **无状态双活 + 行锁串行化**：两个 `lessord` 通过 `--lease-pg`（在 `compose.ha.yml` 中使用等价环境变量 `LESSOR_LEASE_PG`，避免数据库密码出现在宿主机 `ps` / `/proc/*/cmdline` 中）写透同一个 PostgreSQL 16 实例，不做进程内租约缓存。并发抢占地址由单条条件 `INSERT ... ON CONFLICT ... DO UPDATE ... WHERE ...` 语句在 PostgreSQL 行锁下串行化，绝不出现双节点发重 IP。
- **Fail-stop 安全红线**：当 PostgreSQL 不可达或不可写时，节点静默丢弃 DHCP 请求（`lessor_lease_storage_errors_total` 递增），同时 `/readyz` 返回 HTTP `503`（`writable: false`），绝不盲发冲突地址。
- **配置跨节点热同步**：启用 `--pg-shared-config`（或环境变量 `LESSOR_PG_SHARED_CONFIG=true`）后，任意节点通过 Web UI 或 API 修改作用域、静态保留、DDNS/Webhook/全局设置时，会递增 `lessor_config` 表版本号；另一节点后台每 2 秒轮询检测版本推进并热加载，同时**保留各节点自身的本地 `listeners` / `listeners6`** 以适配多网卡/多主机监听。
- **三级 RBAC + 审计日志**：通过 `LESSOR_TOKEN`（admin）、`LESSOR_OPERATOR_TOKEN`（operator）、`LESSOR_READONLY_TOKEN`（viewer）分层鉴权；`--audit-log` 以 `0600` 权限只追加记录所有 `/api/*` 写操作（含 401/403 拒绝）到 JSONL 文件。`/healthz`、`/readyz` 与 `/metrics` 不在 `/api/*` 下，供健康检查与 Prometheus 直接抓取。

---

## 2. 相关文件清单

| 文件 | 作用 |
| --- | --- |
| `docker/compose.ha.yml` | 双活 `lessord-1` / `lessord-2` + TLS `postgres` + `prometheus` + `grafana` 编排 |
| `docker/gen-pg-certs.sh` | POSIX `sh` 脚本，签发自签名根 CA 与带 SAN 的 PostgreSQL 服务端证书 |
| `docker/ha.env.example` | 环境变量模板（数据库密码、RBAC 三级令牌、监听端口与 Grafana 凭据） |
| `docker/prometheus.ha.yml` | Prometheus 抓取配置（抓取双节点 `/metrics`） |
| `docker/grafana/provisioning/datasources/prometheus.yml` | Grafana 自动预置 Prometheus 数据源（UID: `lessor-prometheus`） |
| `docker/grafana/provisioning/dashboards/lessor.yml` | Grafana 仪表盘目录自动加载配置 |
| `docker/grafana/dashboards/lessor-overview.json` | 预置的 Lessor DHCP HA Overview 监控面板 |

---

## 3. 分步部署

### 第 1 步：生成 PostgreSQL TLS 证书

在仓库根目录执行：

```sh
sh docker/gen-pg-certs.sh
```

脚本会在 `docker/certs/` 下生成：
- `ca.crt` / `ca.key`：内部根 CA 证书与私钥（`ca.key` 权限 `0600`，无需挂载进容器，请离线妥善保存）；
- `server.crt` / `server.key`：PostgreSQL 服务端证书与私钥，默认 SAN 为 `DNS:postgres,DNS:localhost,IP:127.0.0.1`。

> **多主机生产部署**：如果 PostgreSQL 部署在独立主机（例如 `10.0.0.10` / `pg-ha.internal`），请在签发时通过 `EXTRA_SANS` 追加对应 IP/域名：
>
> ```sh
> EXTRA_SANS="IP:10.0.0.10,DNS:pg-ha.internal" sh docker/gen-pg-certs.sh --force
> ```

`postgres:16-alpine` 容器内 PostgreSQL 进程运行在 `uid=70, gid=70`（`postgres` 用户），要求私钥文件权限严格为 `0600` 且属主为 `70:70`。若运行脚本时不是 `root`，请按脚本提示执行：

```sh
sudo chown 70:70 docker/certs/server.key && sudo chmod 0600 docker/certs/server.key
```

### 第 2 步：准备环境变量文件 `docker/ha.env`

复制模板并生成随机强密码与 RBAC 令牌（切勿将含真实密钥的 `ha.env` 提交到 Git）：

```sh
cp docker/ha.env.example docker/ha.env
```

可用 `openssl rand -hex 32` 生成各密钥并填入 `docker/ha.env`：

- `POSTGRES_PASSWORD`：PostgreSQL 强密码（避免未编码的 URL 特殊字符 `@` `:` `/` `?` `#`）；
- `LESSOR_TOKEN`：管理员令牌（`admin`，必填）；
- `LESSOR_OPERATOR_TOKEN`：运维令牌（`operator`，可选但推荐，用于静态保留/租约操作/设备发现）；
- `LESSOR_READONLY_TOKEN`：只读令牌（`viewer`，配置后所有 `/api/*` 只读接口与 `/api/events` WebSocket 均要求令牌）；
- `GRAFANA_ADMIN_PASSWORD`：Grafana 管理员密码（必填）。

### 第 3 步：校验配置并启动 HA 堆栈

先校验 Compose 展开结果无误：

```sh
docker compose -f docker/compose.ha.yml --env-file docker/ha.env config >/dev/null
```

启动所有服务：

```sh
docker compose -f docker/compose.ha.yml --env-file docker/ha.env up -d
```

查看容器状态：

```sh
docker compose -f docker/compose.ha.yml --env-file docker/ha.env ps
```

> **首次启动说明**：在创建并启用第一个 DHCP 作用域之前，两个 `lessord` 节点的 `/healthz` 为 `200 ok`，而 `/readyz` 会返回 `503`（`enabledScopes: 0`）。这是零作用域安全保护机制，防止未配置时误发地址。

---

## 4. 验证双活配置同步与租约故障切换

### 4.1 验证 TLS 数据库连接与只读状态

检查 `lessord-1` 与 `lessord-2` 日志，确认均已通过 TLS 连接到 PostgreSQL 且启用了共享配置：

```sh
docker compose -f docker/compose.ha.yml --env-file docker/ha.env logs lessord-1 lessord-2 | grep -E "PostgreSQL|集群配置"
```

检查 `/readyz` 返回中的 `"leaseStore": "postgres"` 与 `"writable": true`：

```sh
curl -s http://127.0.0.1:8080/readyz
curl -s http://127.0.0.1:8081/readyz
```

### 4.2 验证跨节点配置热同步（`--pg-shared-config`）

1. 使用管理员令牌在 `lessord-1`（`http://<管理IP>:8080`）的 Web 界面或 API 新建一个作用域（例如经中继作用域 `viaRelay: true`）并添加一条静态保留：

   ```sh
   curl -fsS -X POST http://127.0.0.1:8080/api/scopes \
     -H "Authorization: Bearer ${LESSOR_TOKEN}" \
     -H "Content-Type: application/json" \
     -d '{
       "name": "bmc-relay",
       "serverIp": "10.0.0.11",
       "subnet": "10.20.30.0",
       "prefix": 24,
       "poolStart": "10.20.30.100",
       "poolEnd": "10.20.30.200",
       "router": "10.20.30.1",
       "dns": ["10.0.0.53"],
       "viaRelay": true
     }'
   ```

   > 注意：管理接口写操作校验 HTTP `Host` 头必须为 IP 字面量（防 DNS rebinding），请始终通过 IP（如 `127.0.0.1:8080` 或管理 IP）调用写接口。

2. 等待约 2 秒（后台同步周期），查询 `lessord-2`（`:8081`）的作用域列表：

   ```sh
   curl -fsS http://127.0.0.1:8081/api/scopes \
     -H "Authorization: Bearer ${LESSOR_READONLY_TOKEN}"
   ```

   应当看到刚刚在 `lessord-1` 创建的 `bmc-relay` 作用域已自动热同步到 `lessord-2`，且 `lessord-2` 日志中出现 `已从共享 PostgreSQL 热同步配置变更`。

3. 检查审计日志是否按节点落盘：

   ```sh
   docker compose -f docker/compose.ha.yml --env-file docker/ha.env exec lessord-1 tail -n 5 /var/lib/lessord/audit.jsonl
   ```

### 4.3 验证租约持久化与节点故障切换

1. 客户端（或中继客户端）获取租约后，在 `lessord-1` 和 `lessord-2` 的 `/api/leases` 中均应看到同一条租约记录。
2. 停止其中一个节点模拟故障：

   ```sh
   docker compose -f docker/compose.ha.yml --env-file docker/ha.env stop lessord-1
   ```

3. 观察 `lessord-2` 继续应答客户端的 `DISCOVER` / `REQUEST` / `RENEW`：已有客户端续租保持原 IP 不中断，新客户端从共享池中分配剩余地址。
4. 恢复 `lessord-1` 后（`docker compose ... start lessord-1`），两节点自动恢复双活状态。
5. （可选）测试 Fail-stop：临时暂停 `postgres` 容器后，两个节点的 `/readyz` 会在探测周期内翻红 `503`（`writable: false`），且 Prometheus 中 `lessor_lease_storage_errors_total` 在收到请求时递增而不会发出冲突租约。

---

## 5. 访问 Prometheus 与 Grafana 监控面板

1. 打开 Prometheus（默认 `http://127.0.0.1:9090/targets`），确认 `job="lessord"` 下的 `lessord-1` 与 `lessord-2` 两个目标状态均为 `UP`。
2. 打开 Grafana（默认 `http://127.0.0.1:3000`），使用 `docker/ha.env` 中配置的 `GRAFANA_ADMIN_USER` / `GRAFANA_ADMIN_PASSWORD` 登录。
3. 登录后默认主页即打开预置的 **Lessor DHCP HA Overview** 仪表盘（位于 `Lessor DHCP` 目录，数据源 UID 为 `lessor-prometheus`）。

仪表盘全部基于 `lessord` `/metrics` 实际暴露的 15 个指标与 Prometheus `up` 指标构建：

- **集群状态与容量**：`up`、`lessor_uptime_seconds`、`lessor_scope_used`、`lessor_scope_capacity`（使用 `max by (scope_id, scope)` 跨节点去重，避免共享 PostgreSQL 租约数被双倍计算）。
- **DHCP 报文与决策速率**：`lessor_packets_total`、`lessor_offers_total`、`lessor_acks_total`、`lessor_naks_total`、`lessor_drops_total`、`lessor_replies_sent_total`。
- **故障与异常**：`lessor_lease_storage_errors_total`（PostgreSQL Fail-stop 关键告警指标）、`lessor_reply_errors_total`。
- **异步联动**：`lessor_ddns_updates_total` / `lessor_ddns_errors_total`、`lessor_webhook_deliveries_total` / `lessor_webhook_errors_total`。

---

## 6. Linux `network_mode: host` 与 DHCP 中继拓扑说明

### 为什么必须使用 `network_mode: host`

1. **受限广播无法穿越 Docker NAT**：客户端首次 `DISCOVER` 目标地址为 `255.255.255.255`，桥接网络加 `ports: ["67:67/udp"]` 收不到物理网段的二层广播，且回包源 IP 会被 NAT 改写导致客户端拒收。
2. **Linux 网卡隔离机制**：`lessord` 在 Linux 上绑定 `0.0.0.0:67` 并配合 `SO_BINDTODEVICE` 将 socket 钉在目标网卡上，确保只接收指定网卡的流量而不变成其他网段的流氓 DHCP。容器必须位于宿主机网络命名空间才能绑定宿主机物理/VLAN 网卡。

### 推荐生产拓扑：双物理机 / 双虚拟机 + DHCP Relay

真正的硬件级高可用应将 `lessord-1` 与 `lessord-2` 分别部署在两台独立的 Linux 宿主机（例如 `10.0.0.11` 与 `10.0.0.12`），共用同一套高可用 PostgreSQL（如 Patroni/主备 VIP `10.0.0.10`）：

- **跨网段中继（最推荐）**：在各业务网段的汇聚交换机/路由器上配置**两条**中继目标，同时将客户端 DHCP 报文单播转发给两个节点（详见 [DHCP 中继](dhcp-relay.md)）：
  - Cisco/Arista：`ip helper-address 10.0.0.11` + `ip helper-address 10.0.0.12`
  - 华为/华三：在 `dhcp relay server-group` 中同时加入 `10.0.0.11` 与 `10.0.0.12`
  - 两个节点各听本机网卡 IP（`serverIp` 分别为 `10.0.0.11` 与 `10.0.0.12`），作用域标记 `viaRelay: true` 并通过 `--pg-shared-config` 保持一致；两节点收到同一请求时由 PostgreSQL 行锁保证分配一致。
- **同二层直连双活**：两台宿主机各自拥有同网段独立 IP（如 `192.168.10.2` 与 `192.168.10.3`），各自监听本机地址；注意启动时 `lessord` 的同网段异构 DHCP 自检会提示发现另一台服务器（即对端 HA 节点），确认其为本集群对端 IP 即可。
- **Prometheus 目标调整**：双主机部署时，将 `docker/prometheus.ha.yml` 中的 `host.docker.internal:8080` / `8081` 改为 `10.0.0.11:8080` 与 `10.0.0.12:8080`。

### 单机运行 `compose.ha.yml` 的注意事项

在单台 Linux 宿主机上同时运行 `lessord-1` 和 `lessord-2`（验证/演示或双网卡部署）时：

- **HTTP 端口隔离**：两个容器共享宿主机网络，默认分别监听 `8080` 和 `8081`（可通过 `ha.env` 改为不同管理 IP）。
- **UDP 67 端口与网卡隔离**：`lessord` 在创建 UDP 67 socket 时启用了 `SO_REUSEADDR`，因此在 Linux 上两个进程绑定同一块网卡的 `0.0.0.0:67` 不会直接报端口冲突，但**单播报文（DHCP Relay 转发包与客户端 `RENEW` 续租单播）只会被内核投递给其中一个 socket**，导致另一节点收不到单播而出现行为不对称。因此单机同时运行两节点时，必须为两节点分别配置**不同的物理/VLAN 网卡**（由 `SO_BINDTODEVICE` 按网卡隔离），或在纯实验室验证时将 `LESSOR_NODE2_DHCP_PORT` 改为高位测试端口（如 `1067`）；正式 HA 生产环境请将两个节点部署在两台独立 Linux 宿主机上。

---

## 7. 常见故障排查

| 现象 | 排查要点 |
| --- | --- |
| `postgres` 启动报错 `private key file ... has group or world access` 或 `Permission denied` | 检查 `docker/certs/server.key` 权限必须为 `0600`，且在 `postgres:16-alpine` 下属主为 `70:70`（`sudo chown 70:70 docker/certs/server.key && sudo chmod 0600 docker/certs/server.key`）。 |
| `lessord` 启动报错连接 PostgreSQL TLS 校验失败 | 检查 `--lease-pg-ca=/certs/ca.crt` 挂载的 CA 与签发 `server.crt` 的 CA 一致，且 `PG_HOST`（如 `127.0.0.1` 或内网 IP）在 `server.crt` 的 SAN 列表中（用 `openssl x509 -in docker/certs/server.crt -noout -text \| grep -A1 "Subject Alternative Name"` 核对）。 |
| `/readyz` 持续返回 `503` | 直接 `curl http://127.0.0.1:8080/readyz` 查看 JSON 字段：`enabledScopes == 0` 表示尚未建立启用作用域；`writable == false` 表示 PostgreSQL 不可写；`listeners[].bound == false` 表示指定网卡或 UDP 67 绑定失败（检查 `ip -4 addr`、端口占用或防火墙 `nft list ruleset`）。 |
| Prometheus 目标 `host.docker.internal:8080` 显示 `DOWN` | 确认 `LESSOR_NODE1_HTTP_BIND` 不是仅限 `127.0.0.1`（Docker 桥接网段经 `host-gateway` 访问宿主机网关 IP，需监听 `0.0.0.0` 或宿主机 Docker 网桥/管理 IP，并在防火墙放行来自 `docker0`/Compose 网桥到 `8080`/`8081` 的 TCP 流量）。 |
| API 写请求返回 `403 Host 必须是 IP 字面量` | `lessord` 写操作守卫会拦截非 IP 字面量的 `Host` 头以防止 DNS rebinding，请使用 IP 地址（如 `http://10.0.0.11:8080`）访问写接口，或在反向代理中正确处理。 |
| 节点 2 未同步节点 1 的新配置 | 检查两节点均配置了 `--pg-shared-config`（或 `LESSOR_PG_SHARED_CONFIG=true`）且连接的是同一个数据库与库名，并查看 `docker compose logs lessord-2` 是否存在数据库重连告警。 |
