<script>
  import { onMount } from 'svelte'
  import {
    addReservation,
    clearLeases,
    fmtAgo,
    fmtClock,
    fmtDuration,
    probeLeases,
    revokeLease,
  } from './api.js'

  let { leases = [], leases6 = [], observing = false, onchange } = $props()
  const AUTO_PROBE_STALE_SECS = 30
  let busy = $state(null)
  let pinning = $state(null)
  let pinned = $state(new Set())
  let notice = $state(null)
  let probing = $state(false)
  let clearing = $state(false)
  let confirmingClearAll = $state(false)
  let onlineOnly = $state(false)
  let err = $state(null)
  let nowSec = $state(Math.floor(Date.now() / 1000))

  const STATE_STYLE = {
    bound: 'ok',
    offered: 'accent',
    declined: 'danger',
    free: '',
  }

  function ipToNum(ip) {
    return ip.split('.').reduce((acc, part) => (acc << 8) + Number(part), 0) >>> 0
  }

  function statusRank(lease) {
    const r = lease.reachability
    if (!r) return 1
    if (r.online) return r.isBmc ? 0 : 0.5
    return 2
  }

  const sortedLeases = $derived(
    [...leases].sort((a, b) => {
      const rankDiff = statusRank(a) - statusRank(b)
      if (rankDiff !== 0) return rankDiff
      const seenDiff = (b.lastSeen ?? 0) - (a.lastSeen ?? 0)
      if (seenDiff !== 0) return seenDiff
      return ipToNum(a.ip) - ipToNum(b.ip)
    }),
  )

  const onlineCount = $derived(leases.filter((l) => l.reachability?.online === true).length)
  const offlineCount = $derived(leases.filter((l) => l.reachability?.online === false).length)
  const visibleLeases = $derived(
    onlineOnly ? sortedLeases.filter((l) => l.reachability?.online === true) : sortedLeases,
  )

  function needsAutoProbe() {
    if (observing || leases.length === 0) return false
    const now = Math.floor(Date.now() / 1000)
    return leases.some((l) => {
      if (l.state === 'free' || l.state === 'declined') return false
      const checkedAt = l.reachability?.checkedAt
      return !checkedAt || now - checkedAt >= AUTO_PROBE_STALE_SECS
    })
  }

  async function runProbe() {
    if (observing || probing || leases.length === 0) return
    probing = true
    err = null
    try {
      await probeLeases()
      onchange?.()
    } catch (e) {
      err = e.message
    } finally {
      probing = false
    }
  }

  function reservationClientFor(l) {
    if (l.mac) return l.mac
    if (l.client?.kind === 'mac') return l.client.value
    if (l.client?.value) return `opt61:${l.client.value}`
    return ''
  }

  async function pinLease(l) {
    const client = reservationClientFor(l)
    if (!client) return
    const key = `${l.scopeId}/${l.ip}`
    pinning = key
    err = null
    notice = null
    try {
      await addReservation(l.scopeId, {
        client,
        ip: l.ip,
        hostname: l.hostname || undefined,
      })
      pinned = new Set([...pinned, key])
      notice = `已将 ${client} 固定为 ${l.ip}`
      onchange?.()
    } catch (e) {
      err = e.message
    } finally {
      pinning = null
    }
  }

  async function revoke(l) {
    busy = `${l.scopeId}/${l.ip}`
    err = null
    try {
      await revokeLease(l.scopeId, l.ip)
      onchange?.()
    } catch (e) {
      err = e.message
    } finally {
      busy = null
    }
  }

  async function clear(offlineOnlyFlag) {
    clearing = true
    confirmingClearAll = false
    err = null
    try {
      await clearLeases({ offlineOnly: offlineOnlyFlag })
      onchange?.()
    } catch (e) {
      err = e.message
    } finally {
      clearing = false
    }
  }

  function decodePrintableAscii(hex) {
    if (!hex || hex.length % 2 !== 0) return null
    let text = ''
    for (let i = 0; i < hex.length; i += 2) {
      const code = Number.parseInt(hex.slice(i, i + 2), 16)
      if (Number.isNaN(code) || code < 0x20 || code > 0x7e) return null
      text += String.fromCharCode(code)
    }
    return text
  }

  function clientDisplay(lease) {
    if (lease.client?.kind === 'mac') {
      return { primary: lease.client.value, secondary: null, title: lease.client.value }
    }
    const raw = lease.client?.value ?? ''
    const ascii = decodePrintableAscii(raw)
    const idLabel = ascii ?? `id:${raw}`
    if (lease.mac) {
      return {
        primary: lease.mac,
        secondary: idLabel,
        title: `MAC: ${lease.mac}\nOption 61: ${idLabel}`,
      }
    }
    return {
      primary: idLabel,
      secondary: null,
      title: idLabel,
    }
  }

  function probeDetail(r) {
    if (!r || !r.online) return ''
    const parts = []
    if (r.via === 'rmcp') parts.push('IPMI')
    else if (r.via === 'tcp') parts.push(r.port ? `TCP ${r.port}` : 'TCP')
    else if (r.via === 'icmp') parts.push('ICMP')
    else parts.push('刚获租约')
    if (r.via === 'rmcp' && r.port) parts.push(`TCP ${r.port}`)
    if (typeof r.rttMs === 'number') parts.push(`${r.rttMs}ms`)
    return parts.join(' · ')
  }

  function vendorStage(vc) {
    if (!vc) return null
    if (vc.startsWith('HTTPClient')) return { label: 'UEFI HTTP Boot', tone: 'accent' }
    if (vc.startsWith('PXEClient')) return { label: 'UEFI PXE', tone: 'warn' }
    if (/klibc|initramfs|ipconfig|anaconda|dracut|udhcp/i.test(vc)) {
      return { label: 'initramfs', tone: 'warn' }
    }
    if (/systemd|networkmanager|dhclient|dhcpcd|msft/i.test(vc)) {
      return { label: 'OS / Live', tone: 'ok' }
    }
    return null
  }

  onMount(() => {
    // 仅当存在未探测或探测结果已超过 30 秒的活跃租约时自动探测，避免频繁切 Tab 重复全网发包。
    if (needsAutoProbe()) void runProbe()
    const timer = setInterval(() => {
      nowSec = Math.floor(Date.now() / 1000)
    }, 5_000)
    return () => clearInterval(timer)
  })
</script>

{#if err}<p class="err">{err}</p>{/if}
{#if notice}<p class="notice">{notice}</p>{/if}

{#if leases.length === 0 && leases6.length === 0}
  <div class="empty">还没有租约。设备接上并发出 DHCP 请求后会出现在这里。</div>
{:else}
  <div class="toolbar">
    <div class="summary">
      {#if onlineCount > 0}
        <span class="pill ok">当前在线 {onlineCount}</span>
      {:else if offlineCount > 0}
        <span class="pill">当前在线 0</span>
      {:else}
        <span class="muted">共 {leases.length} 条租约</span>
      {/if}
      {#if offlineCount > 0}
        <span class="muted">离线 {offlineCount}</span>
      {/if}
    </div>

    <div class="actions">
      <label class="toggle">
        <input type="checkbox" bind:checked={onlineOnly} />
        仅看在线
      </label>
      <button
        class="primary"
        disabled={observing || probing || clearing}
        title={observing ? '只看不答模式下禁止主动探测' : '并发检测所有租约当前是否在线'}
        onclick={runProbe}
      >
        {probing ? '检测中…' : '检测在线'}
      </button>
      {#if offlineCount > 0}
        <button disabled={probing || clearing} onclick={() => clear(true)}>
          清理离线（{offlineCount}）
        </button>
      {/if}
      {#if confirmingClearAll}
        <span class="confirm">
          清空全部 {leases.length} 条？
          <button class="danger" disabled={clearing} onclick={() => clear(false)}>确认</button>
          <button onclick={() => (confirmingClearAll = false)}>取消</button>
        </span>
      {:else}
        <button
          class="danger"
          disabled={probing || clearing}
          onclick={() => (confirmingClearAll = true)}
        >清空全部</button>
      {/if}
    </div>
  </div>

  {#if visibleLeases.length === 0}
    <div class="empty">
      当前没有在线设备。
      <button class="inline-btn" onclick={() => (onlineOnly = false)}>显示全部 {leases.length} 条租约</button>
    </div>
  {:else}
    <div class="tablewrap">
      <table>
        <thead>
          <tr>
            <th>在线</th>
            <th>地址</th>
            <th>客户端 / MAC</th>
            <th>主机名</th>
            <th>状态</th>
            <th>最近活跃</th>
            <th>剩余</th>
            <th>设备类型 / vendorClass</th>
            <th></th>
          </tr>
        </thead>
        <tbody>
          {#each visibleLeases as l (`${l.scopeId}/${l.ip}`)}
            {@const cli = clientDisplay(l)}
            {@const stage = vendorStage(l.vendorClass)}
            {@const r = l.reachability}
            {@const isOffline = r?.online === false}
            <tr class:online={r?.online === true} class:offline={isOffline}>
              <td>
                {#if r?.online === true}
                  <span class="pill ok">{r.isBmc ? '在线 · BMC' : '在线'}</span>
                  {#if probeDetail(r)}
                    <span class="sub mono">{probeDetail(r)}</span>
                  {/if}
                {:else if isOffline}
                  <span class="pill">离线</span>
                {:else}
                  <span class="muted">未检测</span>
                {/if}
              </td>
              <!--
                地址本身就是入口。上架时拿到地址的下一步几乎总是"点进去看看"，
                而 BMC 的 Web 界面走 https —— 和设备发现那边保持一致。
                不是每个客户端都有 Web 界面，点开打不开也没什么损失。
              -->
              <td class="mono">
                <a href={`https://${l.ip}/`} target="_blank" rel="noreferrer" title="在浏览器里打开 https://{l.ip}/">
                  {l.ip}
                </a>
              </td>
              <td class="mono client" title={cli.title}>
                <span class="client-primary">{cli.primary}</span>
                {#if cli.secondary}
                  <span class="sub client-secondary">{cli.secondary}</span>
                {/if}
              </td>
              <td>{l.hostname ?? '—'}</td>
              <td><span class="pill {STATE_STYLE[l.state] ?? ''}">{l.state}</span></td>
              <td class="muted" title={l.lastSeen ? fmtClock(l.lastSeen) : ''}>
                {fmtAgo(l.lastSeen, nowSec)}
              </td>
              <td class="mono">{fmtDuration(l.expiresAt - nowSec)}</td>
              <td class="vendor" title={l.vendorClass ?? ''}>
                {#if stage}
                  <span class="pill {stage.tone}">{stage.label}</span>
                {/if}
                {#if l.vendorClass}
                  <span class:sub={Boolean(stage)} class="mono vendor-raw muted">{l.vendorClass}</span>
                {:else}
                  <span class="muted">—</span>
                {/if}
              </td>
              <td class="row-acts">
                {#if l.state !== 'declined' && l.state !== 'free' && reservationClientFor(l)}
                  {@const key = `${l.scopeId}/${l.ip}`}
                  <button
                    disabled={pinning === key || busy === key || clearing}
                    title="将该租约的 MAC 与 IP 一键保存为静态保留"
                    onclick={() => pinLease(l)}
                  >{pinning === key ? '固定中…' : pinned.has(key) ? '已固定' : '固定 IP'}</button>
                {/if}
                <button
                  class="danger"
                  disabled={busy === `${l.scopeId}/${l.ip}` || clearing}
                  onclick={() => revoke(l)}
                >撤销</button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}

  {#if leases6.length > 0}
    <h3 class="sub-v6">DHCPv6 租约（{leases6.length}）</h3>
    <div class="tablewrap">
      <table>
        <thead>
          <tr>
            <th>IPv6 地址 / 前缀</th>
            <th>DUID / IAID</th>
            <th>主机名</th>
            <th>状态</th>
            <th>剩余</th>
          </tr>
        </thead>
        <tbody>
          {#each leases6 as l6 (`${l6.scopeId}-${l6.ip}`)}
            <tr>
              <td class="mono">{l6.ip}{l6.prefixLen && l6.prefixLen < 128 ? `/${l6.prefixLen}` : ''}</td>
              <td class="mono">{l6.duid} <span class="muted">#{l6.iaid}</span></td>
              <td>{l6.hostname ?? '—'}</td>
              <td><span class="pill {STATE_STYLE[l6.state] ?? ''}">{l6.state}</span></td>
              <td class="mono">{fmtDuration(l6.expiresAt - nowSec)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
{/if}

<style>
  .err {
    margin: 0 0 12px;
    padding: 8px 12px;
    background: var(--danger-bg);
    color: var(--danger);
    border-radius: var(--radius);
    font-size: 13px;
  }
  .sub-v6 {
    margin: 20px 0 8px;
    font-size: 13px;
    color: var(--muted);
  }
  .notice {
    margin: 0 0 12px;
    padding: 8px 12px;
    background: var(--ok-bg);
    color: var(--ok);
    border-radius: var(--radius);
    font-size: 13px;
  }
  .row-acts {
    display: flex;
    gap: 6px;
    white-space: nowrap;
  }
  .toolbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 10px;
    margin-bottom: 12px;
    font-size: 13px;
  }
  .summary,
  .actions {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
  }
  .toggle {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    color: var(--ink-2);
    cursor: pointer;
    user-select: none;
  }
  .confirm {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    color: var(--danger);
  }
  .inline-btn {
    margin-left: 8px;
  }
  tr.online td:first-child {
    box-shadow: inset 3px 0 0 var(--ok);
  }
  tr.offline td {
    opacity: 0.52;
  }
  tr.offline:hover td {
    opacity: 0.85;
  }
  .sub {
    display: block;
    margin-top: 2px;
    font-size: 11px;
    color: var(--muted);
  }
  .client {
    max-width: 240px;
  }
  .client-primary,
  .client-secondary {
    display: block;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .vendor {
    max-width: 240px;
  }
  .vendor-raw {
    display: block;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
</style>
