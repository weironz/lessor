<script>
  // 空状态下的开工表单：服务已经起来了，只是还没有作用域。
  // 直连作用域由本机网卡推导；经中继的远端网段则显式填写。
  import { onMount } from 'svelte'
  import { LINK_LABEL, createScope, getInterfaces, suggestPool } from './api.js'
  import DhcpOptionsEditor from './DhcpOptionsEditor.svelte'
  import {
    DEFAULT_RESERVATION_IDENTIFIERS,
    buildAdvancedPayload,
    createAdvancedDraft,
  } from './dhcpOptions.js'

  let { oncreated, oncancel = null, compact = false } = $props()

  let ifaces = $state([])
  let loading = $state(true)
  let mode = $state('direct')
  let picked = $state('')
  let relayListener = $state('')
  let relayName = $state('')
  let relaySubnet = $state('')
  let relayPrefix = $state('24')
  let relayRouter = $state('')
  let poolStart = $state('')
  let poolEnd = $state('')
  // 默认 24 小时（86400 秒）：同时覆盖 18+ GiB 大镜像装机与常驻场景；
  // 动态 PXE 引导自动收敛为 10 分钟，且地址池紧张时服务端会自动探测并回收已离线旧租约。
  let leaseSecs = $state('86400')
  let advDraft = $state(createAdvancedDraft())
  let busy = $state(false)
  let err = $state(null)

  // 一张网卡可能同时有普通地址和 APIPA 地址。地址而非网卡名才是
  // DHCP 的监听点，因此必须让用户明确选择哪一个。
  const addresses = $derived(
    ifaces.flatMap((i) => i.ipv4.map((cidr) => ({
      key: `${i.name}\u0000${cidr.addr}/${cidr.prefix}`,
      name: i.name,
      linkLabel: LINK_LABEL[i.linkState] ?? '',
      cidr,
    }))),
  )
  const current = $derived(addresses.find((i) => i.key === picked))
  const currentRelayListener = $derived(addresses.find((i) => i.key === relayListener))

  onMount(async () => {
    try {
      const list = await getInterfaces()
      ifaces = list.filter((i) => !i.isLoopback && i.ipv4.length > 0)
      // 不自动选第一块网卡：虚拟网卡、VPN 往往排在物理网卡之前，
      // 误选后看似服务已启动，实际却永远收不到直连设备的广播。
      picked = ''
      relayListener = ''
    } catch (e) {
      err = e.message
    } finally {
      loading = false
    }
  })

  function switchMode(next) {
    if (mode === next) return
    mode = next
    poolStart = ''
    poolEnd = ''
    err = null
    if (next === 'direct') suggest()
    else suggestRelay()
  }

  // 按真实子网边界推荐一段避开监听地址的默认地址池。
  function suggest() {
    const c = current?.cidr
    if (!c) return
    const range = suggestPool(c.addr, c.prefix)
    poolStart = range ? range.start : ''
    poolEnd = range ? range.end : ''
  }

  function suggestRelay() {
    const sub = relaySubnet.trim()
    const prefix = Number(relayPrefix.trim())
    if (prefix !== 24 || !/^\d{1,3}(?:\.\d{1,3}){3}$/.test(sub)) return
    const base = sub.split('.').slice(0, 3).join('.')
    poolStart = `${base}.100`
    poolEnd = `${base}.199`
  }

  async function submit(e) {
    e.preventDefault()
    const c = current?.cidr
    const listener = currentRelayListener?.cidr
    if (mode === 'direct' && !c) return
    if (mode === 'relay' && !listener) return
    const start = poolStart.trim()
    const end = poolEnd.trim()
    const sub = relaySubnet.trim()
    const prefixNum = Number(relayPrefix.trim())
    const router = relayRouter.trim()
    const rName = relayName.trim()
    const advResult = buildAdvancedPayload(advDraft)
    if (!advResult.ok) {
      err = advResult.error
      return
    }
    const adv = advResult.payload
    busy = true
    err = null
    try {
      const body = mode === 'relay'
        ? {
            name: rName || `${sub}/${prefixNum}（经中继）`,
            serverIp: listener.addr,
            subnet: sub,
            prefix: prefixNum,
            poolStart: start,
            poolEnd: end,
            router,
            leaseSecs: Number(leaseSecs),
            viaRelay: true,
          }
        : {
            name: current.name,
            serverIp: c.addr,
            prefix: c.prefix,
            poolStart: start,
            poolEnd: end,
            router: c.addr,
            leaseSecs: Number(leaseSecs),
          }
      if (JSON.stringify(adv.reservationIdentifiers) !== JSON.stringify(DEFAULT_RESERVATION_IDENTIFIERS)) {
        body.reservationIdentifiers = adv.reservationIdentifiers
      }
      if (adv.ntpServers.length > 0) body.ntpServers = adv.ntpServers
      if (adv.domainSearch.length > 0) body.domainSearch = adv.domainSearch
      if (adv.staticRoutes.length > 0) body.staticRoutes = adv.staticRoutes
      if (adv.customOptions.length > 0) body.customOptions = adv.customOptions
      const created = await createScope(body)
      oncreated?.({
        scopeId: created.id,
        viaRelay: mode === 'relay',
      })
    } catch (e2) {
      err = e2.message
    } finally {
      busy = false
    }
  }
</script>

<div class:compact class="wrap">
  <form onsubmit={submit}>
    <h2>{compact ? '新增作用域' : '开始发地址'}</h2>
    <p class="sub">
      {compact
        ? '可新增直连网段，或添加一个由交换机 DHCP Relay 转发的远端网段。'
        : '服务已经在跑了，选择直连网卡或配置一个经 Relay 的远端网段。'}
    </p>

    {#if loading}
      <p class="hint">正在读取本机网卡列表…</p>
    {:else if err && ifaces.length === 0}
      <p class="err">获取网卡列表失败：{err}</p>
    {:else if ifaces.length === 0}
      <p class="err">没有找到可用的网卡（需要已配置 IPv4 地址的非环回网卡）。</p>
    {:else}
      <fieldset class="mode">
        <legend>服务方式</legend>
        <label><input type="radio" name="mode" value="direct" checked={mode === 'direct'} onchange={() => switchMode('direct')} /> 直连 DHCP</label>
        <label><input type="radio" name="mode" value="relay" checked={mode === 'relay'} onchange={() => switchMode('relay')} /> 经 DHCP Relay</label>
      </fieldset>

      {#if mode === 'direct'}
        <label for="iface">网卡</label>
        <select id="iface" bind:value={picked} onchange={suggest}>
          <option value="" disabled>请选择实际连接设备的网卡</option>
          {#each addresses as item (item.key)}
            <option value={item.key}>{item.name} — {item.cidr.addr}/{item.cidr.prefix}{item.linkLabel ? `（${item.linkLabel}）` : ''}</option>
          {/each}
        </select>
      {:else}
        <p class="hint relay-hint">远端 VLAN 不会出现在本机网卡列表。Relay 会将请求单播到下面选定的 lessor 监听地址。</p>
        <label for="relay-listener">lessor 监听地址</label>
        <select id="relay-listener" bind:value={relayListener}>
          <option value="" disabled>请选择 lessor 本机地址</option>
          {#each addresses as item (item.key)}
            <option value={item.key}>{item.name} — {item.cidr.addr}/{item.cidr.prefix}{item.linkLabel ? `（${item.linkLabel}）` : ''}</option>
          {/each}
        </select>
        <label for="relay-name">作用域名称</label>
        <input id="relay-name" bind:value={relayName} placeholder="例如 BMC Vlan40" />
        <div class="split">
          <div>
            <label for="relay-subnet">远端网段</label>
            <input id="relay-subnet" bind:value={relaySubnet} onchange={suggestRelay} placeholder="172.16.40.0" spellcheck="false" />
          </div>
          <div>
            <label for="relay-prefix">前缀</label>
            <input id="relay-prefix" bind:value={relayPrefix} onchange={suggestRelay} inputmode="numeric" spellcheck="false" />
          </div>
        </div>
        <label for="relay-router">网关 / Relay giaddr</label>
        <input id="relay-router" bind:value={relayRouter} placeholder="172.16.40.254" spellcheck="false" />
      {/if}

      <label for="from">地址池</label>
      <div class="range">
        <input id="from" bind:value={poolStart} spellcheck="false" placeholder="起始" />
        <span>→</span>
        <input bind:value={poolEnd} spellcheck="false" placeholder="结束" aria-label="地址池结束" />
      </div>

      <details class="advanced">
        <summary>高级选项（租期自动管理：默认 24 小时）</summary>
        <div class="adv-body">
          <label for="lease-secs">租期（秒）</label>
          <input id="lease-secs" bind:value={leaseSecs} inputmode="numeric" spellcheck="false" />
          <div class="chips">
            <button type="button" class="chip" onclick={() => (leaseSecs = '3600')}>1 小时</button>
            <button type="button" class="chip" onclick={() => (leaseSecs = '86400')}>24 小时（默认）</button>
          </div>
          <p class="lease-tip">
            默认 24 小时可同时覆盖大镜像装机与常驻网段；动态 PXEClient 自动限为 10 分钟，地址池紧张时会自动回收已离线旧租约。
          </p>
          {#if Number(leaseSecs) > 0 && Number(leaseSecs) < 1800}
            <p class="lease-tip warn">
              租期短于 30 分钟时，无后台续租的装机拉镜像阶段可能中途过期。
            </p>
          {/if}
        </div>
      </details>

      <DhcpOptionsEditor bind:draft={advDraft} />

      {#if err}<p class="err">{err}</p>{/if}

      <button type="submit" disabled={busy || !poolStart.trim() || !poolEnd.trim() || !Number.isInteger(Number(leaseSecs)) || Number(leaseSecs) < 30 || (mode === 'direct' ? !picked : !relayListener || !relaySubnet.trim() || !relayPrefix.trim() || !relayRouter.trim())}>
        {busy ? '创建中…' : '开始'}
      </button>
      {#if oncancel}
        <button type="button" class="cancel" onclick={oncancel} disabled={busy}>取消</button>
      {/if}
      <p class="hint">
        {mode === 'direct'
          ? '网段由所选网卡的地址推出。之后可以在这里继续加作用域、配静态保留和网络引导。'
          : 'Relay 地址应是客户端 VLAN 网关的 giaddr，例如 Vlan40 的 172.16.40.254。'}
      </p>
    {/if}
  </form>
</div>

<style>
  .wrap { display: grid; place-items: center; padding: 48px 16px; }
  .wrap.compact { place-items: stretch; padding: 0; margin-bottom: 18px; }
  .compact form { width: auto; padding: 20px; }
  form { width: min(540px, 100%); background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 28px 30px; }
  h2 { margin: 0 0 4px; font-size: 18px; }
  .sub { margin: 0 0 22px; color: var(--muted); font-size: 14px; }
  label { display: block; font-size: 12px; color: var(--muted); margin-bottom: 5px; }
  select, input { width: 100%; padding: 8px 10px; font: inherit; font-size: 14px; color: var(--ink); background: var(--bg); border: 1px solid var(--line); border-radius: 5px; }
  select { margin-bottom: 16px; }
  .mode { display: flex; gap: 18px; margin: 0 0 16px; padding: 0; border: 0; }
  .mode legend { margin-bottom: 7px; font-size: 12px; color: var(--muted); }
  .mode label { display: flex; align-items: center; gap: 6px; margin: 0; color: var(--ink); }
  .mode input { width: auto; }
  .split { display: grid; grid-template-columns: 1fr 100px; gap: 10px; }
  .split input { margin-bottom: 16px; }
  .range { display: flex; align-items: center; gap: 8px; margin-bottom: 18px; }
  .range span { color: var(--muted); }
  button { width: 100%; padding: 9px; font: inherit; font-size: 14px; color: #fff; background: var(--accent); border: 1px solid var(--accent); border-radius: 5px; cursor: pointer; }
  button:disabled { opacity: .55; cursor: default; }
  button.cancel { margin-top: 8px; color: var(--ink); background: transparent; border-color: var(--line); }
  .hint { margin: 14px 0 0; font-size: 12.5px; color: var(--muted); }
  .relay-hint { margin: -2px 0 14px; }
  .advanced { margin: 0 0 16px; }
  .advanced summary { font-size: 12.5px; color: var(--muted); cursor: pointer; user-select: none; }
  .advanced summary:hover { color: var(--ink); }
  .adv-body { margin-top: 10px; padding: 10px 12px; background: var(--bg); border: 1px solid var(--line); border-radius: 5px; }
  .adv-body input { margin-bottom: 8px; }
  .chips { display: flex; gap: 6px; margin-bottom: 8px; }
  .chips .chip {
    width: auto; padding: 3px 8px; font-size: 12px; color: var(--ink);
    background: var(--panel); border: 1px solid var(--line); border-radius: 4px;
  }
  .chips .chip:hover { border-color: var(--accent); color: var(--accent); }
  .lease-tip { margin: 0; font-size: 12px; color: var(--muted); line-height: 1.45; }
  .lease-tip.warn {
    margin-top: 6px;
    padding: 7px 10px;
    color: var(--warn);
    background: var(--warn-bg);
    border: 1px solid var(--line);
    border-radius: 5px;
  }
  .err { margin: 0 0 14px; font-size: 13px; color: var(--danger); }
</style>
