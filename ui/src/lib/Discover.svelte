<script>
  import { onMount } from 'svelte'
  import { discoverScope, fmtTime, getDevices } from './api.js'

  let { scopes = [], target = null, settings = null, devicesVersion = 0 } = $props()

  let collections = $state([])
  let selectedScope = $state('')
  let appliedTargetId = null
  let reqSeq = 0
  let typeFilter = $state('')
  let runningScope = $state(null)
  let err = $state(null)

  const directScopes = $derived(
    scopes.filter((scope) => scope.enabled && !scope.viaRelay && scope.listenerPresent),
  )
  const relayScopes = $derived(scopes.filter((scope) => scope.enabled && scope.viaRelay))
  const discoveryDisabled = $derived(settings?.mode === 'disabled')
  const visibleCollections = $derived(
    selectedScope
      ? collections.filter((collection) => String(collection.scope.id) === selectedScope)
      : collections,
  )
  const rows = $derived(
    visibleCollections.flatMap((collection) =>
      collection.devices.map((device) => ({ ...device, scope: collection.scope })),
    ),
  )
  const cachedScopeIds = $derived(new Set(collections.map((collection) => String(collection.scope.id))))
  const unscannedScopes = $derived(directScopes.filter((scope) => !cachedScopeIds.has(String(scope.id))))

  // 仅在收到新 target 且该作用域仍存在时选中一次；若所选作用域已被删除/停用则自动重置
  $effect(() => {
    const validIds = new Set(directScopes.map((s) => String(s.id)))
    if (selectedScope && !validIds.has(selectedScope)) {
      selectedScope = ''
    }
    const targetId = target?.scopeId ? String(target.scopeId) : null
    if (targetId && targetId !== appliedTargetId && validIds.has(targetId)) {
      selectedScope = targetId
      appliedTargetId = targetId
    }
  })

  async function loadCached() {
    const seq = ++reqSeq
    try {
      const cached = await getDevices({ kind: typeFilter || undefined })
      if (seq !== reqSeq) return
      collections = cached.data ?? []
      err = null
    } catch (e) {
      if (seq === reqSeq) err = e.message
    }
  }

  $effect(() => {
    void devicesVersion
    void loadCached()
  })

  onMount(() => {
    // 平时靠 WebSocket devicesChanged 驱动刷新，30 秒定时兜底；绝不触发网络扫描
    const timer = setInterval(() => void loadCached(), 30_000)
    return () => clearInterval(timer)
  })

  async function scan(scopeId) {
    if (discoveryDisabled) return
    runningScope = scopeId
    err = null
    try {
      // 全范围探测只发生在用户明确点击这个按钮时。
      await discoverScope(scopeId, { sweep: true, waitMs: 1000 })
      await loadCached()
    } catch (e) {
      err = e.message
    } finally {
      if (runningScope === scopeId) runningScope = null
    }
  }

  function refreshSelected() {
    if (!selectedScope) return
    void scan(Number(selectedScope))
  }

  const VIA = { rmcp: 'IPMI 应答', probed: '探测发现', neighbor: '邻居表' }

  function discoveryEvidence(device) {
    if (device.sources.includes('rmcp')) return '曾收到 IPMI 响应'
    if (device.sources.includes('probed')) return '地址探测发现'
    if (device.sources.includes('neighbor')) return '来自邻居表；未验证在线'
    return '已保存的发现记录'
  }
</script>

<p class="intro">
  DHCP 租约与设备发现是两类独立记录：租约有效仅表示地址仍被 DHCP 保留，不代表设备在线或仍使用 DHCP；发现地址则来自 IPMI、探测或邻居表。进入本页只读取缓存；逐地址探测只能由你选择作用域后手动触发。
</p>
{#if relayScopes.length}
  <p class="relay-note">{relayScopes.map((scope) => scope.name).join('、')} 经 DHCP Relay 服务：远端网段无法进行本机 ARP/IPMI 主动扫描，因此不会出现在下方扫描作用域中。BMC 发起 DHCP 后请在“租约”查看其地址。</p>
{/if}

<div class="controls">
  <label>
    作用域
    <select bind:value={selectedScope} disabled={runningScope !== null}>
      <option value="">全部已扫描作用域</option>
      {#each directScopes as scope (scope.id)}
        <option value={String(scope.id)}>{scope.name} — {scope.subnet}/{scope.prefix}</option>
      {/each}
    </select>
  </label>
  <label>
    类型
    <select bind:value={typeFilter} onchange={() => void loadCached()} disabled={runningScope !== null}>
      <option value="">全部类型</option>
      <option value="bmc">仅 BMC（IPMI/RMCP 已确认）</option>
      <option value="device">其他设备</option>
    </select>
  </label>
  <button class="primary" onclick={refreshSelected} disabled={!selectedScope || runningScope !== null || discoveryDisabled}>
    {runningScope !== null ? '扫描中…' : '刷新发现'}
  </button>
  <button class="secondary" onclick={() => void loadCached()} disabled={runningScope !== null}>刷新列表</button>
</div>

{#if discoveryDisabled}
  <p class="hint">设备发现已禁用；当前仅展示已保存的缓存。可在“设置”页重新启用。</p>
{/if}

{#if unscannedScopes.length}
  <p class="hint">
    尚未扫描：{unscannedScopes.map((scope) => `${scope.name}（${scope.subnet}/${scope.prefix}）`).join('、')}。
    选择一个作用域后点“刷新发现”。
  </p>
{/if}

{#if err}<p class="err">{err}</p>{/if}

{#if rows.length === 0}
  <div class="empty">{collections.length ? '所选作用域暂未发现此类型设备。' : '还没有已保存的发现结果。'}</div>
{:else}
  <div class="tablewrap">
    <table>
      <thead>
        <tr>
          <th>作用域</th>
          <th>网段 / 监听地址</th>
          <th>地址</th>
          <th>MAC</th>
          <th>DHCP 租约</th>
          <th>地址发现</th>
          <th>类型</th>
          <th>发现方式</th>
          <th>最近发现</th>
          <th></th>
        </tr>
      </thead>
      <tbody>
        {#each rows as device (`${device.scope.id}:${device.ip}`)}
          <tr>
            <td>{device.scope.name}<span class="muted mono">#{device.scope.id}</span></td>
            <td class="mono">{device.scope.subnet}/{device.scope.prefix}<br /><span class="muted">{device.scope.serverIp ?? '经中继'}</span></td>
            <td class="mono">{device.ip}</td>
            <td class="mono">{device.mac ?? '—'}</td>
            <td>
              {#if device.activeLease}
                <span class="pill ok">有效至 {fmtTime(device.lease?.expiresAt)}</span>
                <span class="muted">DHCP 已保留；未代表在线</span>
              {:else}
                <span class="muted">无有效 DHCP 租约</span>
              {/if}
            </td>
            <td>
              {#if device.currentAddress}
                <span class="pill ok">最新发现地址</span>
                <span class="muted">{discoveryEvidence(device)}</span>
              {:else if device.kind === 'bmc'}
                <span class="pill warn">历史发现地址</span>
                <span class="muted">当前 MAC 的更新地址见其他行</span>
              {:else}
                <span class="muted">历史发现记录</span>
              {/if}
            </td>
            <td>
              {#if device.kind === 'bmc'}
                <span class="pill accent">BMC</span>
              {:else}
                <span class="muted">设备</span>
              {/if}
            </td>
            <td class="muted">{device.sources.map((source) => VIA[source] ?? source).join('、')}</td>
            <td class="muted" title={`首次：${fmtTime(device.firstSeen)}`}>{fmtTime(device.lastSeen)}</td>
            <td><a href={`https://${device.ip}/`} target="_blank" rel="noreferrer">打开</a></td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
{/if}

<style>
  .intro { margin: 0 0 16px; max-width: 74ch; color: var(--ink-2); font-size: 13px; }
  .relay-note { margin: 0 0 16px; padding: 9px 12px; color: var(--warn); background: var(--warn-bg); border: 1px solid var(--line); border-radius: 5px; font-size: 13px; line-height: 1.5; }
  .controls { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; margin-bottom: 14px; font-size: 13px; }
  label { display: flex; align-items: center; gap: 7px; color: var(--muted); }
  select { min-width: 190px; padding: 7px 9px; font: inherit; color: var(--ink); background: var(--bg); border: 1px solid var(--line); border-radius: 5px; }
  .primary, .secondary { padding: 8px 10px; font: inherit; font-size: 13px; border-radius: 5px; cursor: pointer; }
  .primary { color: #fff; background: var(--accent); border: 1px solid var(--accent); }
  .secondary { color: var(--ink); background: transparent; border: 1px solid var(--line); }
  button:disabled { opacity: .55; cursor: default; }
  .hint { margin: 0 0 12px; padding: 9px 12px; color: var(--muted); background: var(--panel); border: 1px solid var(--line); border-radius: var(--radius); font-size: 13px; }
  .err { margin: 0 0 12px; padding: 8px 12px; background: var(--danger-bg); color: var(--danger); border-radius: var(--radius); font-size: 13px; }
  td .muted { display: block; margin-top: 2px; font-size: 11px; }
</style>
