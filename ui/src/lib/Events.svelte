<script>
  import { fmtClock, getAudit } from './api.js'

  let { packets = [], onclear } = $props()

  let view = $state('dhcp') // 'dhcp' | 'audit'
  let keyword = $state('')
  let resultFilter = $state('')
  let audit = $state([])
  let auditLoading = $state(false)
  let auditError = $state(null)

  const filteredPackets = $derived.by(() => {
    const q = keyword.trim().toLowerCase()
    return packets.filter((p) => {
      if (resultFilter && p.result !== resultFilter) return false
      if (!q) return true
      return [p.client, p.ip, p.request, p.result, p.detail, p.vendorClass, p.circuitId, p.remoteId]
        .filter(Boolean)
        .some((v) => String(v).toLowerCase().includes(q))
    })
  })

  const RESULT_STYLE = {
    OFFER: 'accent',
    ACK: 'ok',
    NAK: 'warn',
    DROP: 'danger',
    HANDLED: '',
  }

  const ROLE_LABEL = {
    admin: '管理员',
    operator: '运维',
    viewer: '只读',
    anonymous: '未鉴权',
  }

  async function loadAudit() {
    auditLoading = true
    auditError = null
    try {
      audit = await getAudit({ limit: 200 })
    } catch (e) {
      auditError = e.message
    } finally {
      auditLoading = false
    }
  }

  function switchView(next) {
    view = next
    if (next === 'audit') {
      void loadAudit()
    }
  }
</script>

<div class="bar">
  <div class="seg">
    <button
      type="button"
      class:active={view === 'dhcp'}
      onclick={() => switchView('dhcp')}
    >
      DHCP 报文日志
    </button>
    <button
      type="button"
      class:active={view === 'audit'}
      onclick={() => switchView('audit')}
    >
      操作审计日志
    </button>
  </div>
  {#if view === 'dhcp'}
    <button onclick={onclear} disabled={packets.length === 0}>清空</button>
  {:else}
    <button onclick={loadAudit} disabled={auditLoading}>
      {auditLoading ? '刷新中…' : '刷新'}
    </button>
  {/if}
</div>

{#if view === 'dhcp'}
  <div class="filters">
    <input
      type="search"
      bind:value={keyword}
      placeholder="筛选客户端 / IP / vendorClass / Option 82…"
      aria-label="筛选报文日志"
    />
    <select bind:value={resultFilter} aria-label="按结果筛选">
      <option value="">全部结果</option>
      <option value="OFFER">OFFER</option>
      <option value="ACK">ACK</option>
      <option value="NAK">NAK</option>
      <option value="DROP">DROP</option>
      <option value="HANDLED">HANDLED</option>
    </select>
    {#if keyword.trim() || resultFilter}
      <span class="muted filter-cnt">匹配 {filteredPackets.length} / {packets.length} 条</span>
    {/if}
  </div>
  <p class="hint muted">实时显示每个 DHCP 报文的处理结果。最多保留最近 300 条。</p>
  {#if packets.length === 0}
    <div class="empty">还没有报文。设备接上网线后这里会实时滚动。</div>
  {:else if filteredPackets.length === 0}
    <div class="empty">没有符合当前筛选条件的报文。</div>
  {:else}
    <div class="tablewrap">
      <table>
        <thead>
          <tr>
            <th>时间</th>
            <th>客户端</th>
            <th>请求</th>
            <th>结果</th>
            <th>地址</th>
            <th>说明</th>
          </tr>
        </thead>
        <tbody>
          {#each filteredPackets as p, i (p._id ?? `${p.at}-${i}-${p.client}`)}
            <tr>
              <td class="mono muted">{fmtClock(p.at)}</td>
              <!--
                option 60 跟着客户端一起显示，不单开一列：它常常很长
                （PXEClient:Arch:00007:UNDI:003016），单开一列会把别的信息挤掉。
                现场一屏 MAC 谁也认不出哪台是哪台，这行字才是认设备用的。
              -->
              <td class="mono">
                {p.client}
                {#if p.vendorClass}<span class="vc" title={p.vendorClass}>{p.vendorClass}</span>{/if}
                {#if p.circuitId || p.remoteId}
                  <span class="opt82">
                    {#if p.circuitId}
                      <span class="opt82-tag" title={`Option 82 Circuit-ID: ${p.circuitId}`}>
                        端口 {p.circuitId}
                      </span>
                    {/if}
                    {#if p.remoteId}
                      <span class="opt82-tag" title={`Option 82 Remote-ID: ${p.remoteId}`}>
                        交换机 {p.remoteId}
                      </span>
                    {/if}
                  </span>
                {/if}
              </td>
              <td class="mono">{p.request}</td>
              <td>
                <span class="pill {RESULT_STYLE[p.result] ?? ''}">{p.result}</span>
              </td>
              <td class="mono">{p.ip ?? '—'}</td>
              <td class="muted">{p.detail ?? ''}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
{:else}
  <p class="hint muted">记录所有管理接口写操作（含 401/403 拒绝记录），便于变更追溯。</p>
  {#if auditError}
    <p class="err">{auditError}</p>
  {/if}
  {#if audit.length === 0 && !auditLoading}
    <div class="empty">暂无管理操作审计记录。</div>
  {:else}
    <div class="tablewrap">
      <table>
        <thead>
          <tr>
            <th>时间</th>
            <th>角色</th>
            <th>方法</th>
            <th>路径</th>
            <th>状态</th>
            <th>说明</th>
          </tr>
        </thead>
        <tbody>
          {#each audit as a, i (`${a.at}-${i}-${a.method}-${a.path}`)}
            <tr>
              <td class="mono muted">{fmtClock(a.at)}</td>
              <td>
                <span class="pill {a.role === 'admin' ? 'accent' : a.role === 'operator' ? 'ok' : 'warn'}">
                  {ROLE_LABEL[a.role] ?? a.role}
                </span>
              </td>
              <td class="mono">{a.method}</td>
              <td class="mono">{a.path}</td>
              <td>
                <span class="pill {a.ok ? 'ok' : a.status === 401 || a.status === 403 ? 'danger' : 'warn'}">
                  {a.status}
                </span>
              </td>
              <td class="muted">{a.detail ?? ''}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
{/if}

<style>
  .bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 8px;
    font-size: 13px;
  }
  .seg {
    display: flex;
    gap: 6px;
  }
  .seg button.active {
    background: var(--accent-bg);
    border-color: var(--accent);
    color: var(--accent);
  }
  .filters {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    margin-bottom: 8px;
  }
  .filters input {
    min-width: 260px;
    flex: 1;
    max-width: 420px;
  }
  .filter-cnt {
    font-size: 12px;
  }
  .hint {
    margin: 0 0 12px;
    font-size: 12px;
  }
  .err {
    color: var(--danger);
    font-size: 12px;
    margin: 0 0 10px;
  }
  /* option 60 是辅助信息，不能盖过 MAC。太长的截断，鼠标悬停看全文 */
  .vc {
    display: block;
    max-width: 28ch;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--muted);
    font-size: 11px;
  }
  .opt82 {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin-top: 2px;
  }
  .opt82-tag {
    display: inline-block;
    max-width: 28ch;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    padding: 0 5px;
    border-radius: 3px;
    font-size: 10.5px;
    background: var(--accent-bg);
    color: var(--accent);
  }
</style>
