<script>
  import { onMount } from 'svelte'
  import { connectEvents, getLeases, getLogs, getState, fmtDuration } from './lib/api.js'
  import Scopes from './lib/Scopes.svelte'
  import Leases from './lib/Leases.svelte'
  import Events from './lib/Events.svelte'
  import Discover from './lib/Discover.svelte'
  import Settings from './lib/Settings.svelte'
  import NewScope from './lib/NewScope.svelte'
  import About from './lib/About.svelte'

  let tab = $state('scopes')
  let showAbout = $state(false)
  let status = $state('connecting')
  let state = $state(null)
  let leases = $state([])
  let packets = $state([])
  let devicesVersion = $state(0)
  let error = $state(null)
  // 仅在刚创建作用域后设置；发现页据此锁定监听器而不是重新猜网卡。
  let discoveryTarget = $state(null)
  let nextPacketId = 1
  let refreshSeq = 0
  let refreshInFlight = null
  let refreshPending = false

  const TABS = [
    { id: 'scopes', label: '作用域' },
    { id: 'leases', label: '租约' },
    { id: 'events', label: '实时日志' },
    { id: 'discover', label: '发现设备' },
    { id: 'settings', label: '设置' },
  ]

  async function refresh() {
    if (refreshInFlight) {
      refreshPending = true
      return refreshInFlight
    }
    const runOnce = async () => {
      const seq = ++refreshSeq
      try {
        const [nextState, nextLeases] = await Promise.all([getState(), getLeases()])
        if (seq === refreshSeq) {
          state = nextState
          leases = nextLeases
          error = null
        }
      } catch (e) {
        if (seq === refreshSeq) error = e.message
      }
    }
    refreshInFlight = (async () => {
      try {
        await runOnce()
        while (refreshPending) {
          refreshPending = false
          await runOnce()
        }
      } finally {
        refreshInFlight = null
      }
    })()
    return refreshInFlight
  }

  async function beginDiscovery(target) {
    await refresh()
    // 逐地址发现依赖本地二层 ARP / IPMI 探测，不适用于远端 Relay 网段。
    if (target.viaRelay) {
      discoveryTarget = null
      tab = 'scopes'
      return
    }
    // 新建作用域后只定位到对应的发现视图；是否扫描由设置页决定，默认手动。
    discoveryTarget = target
    tab = 'discover'
  }

  onMount(() => {
    refresh()
    getLogs({ limit: 100 })
      .then((entries) => {
        const seen = new Set(
          packets.map((p) => `${p.at}|${p.client}|${p.request}|${p.result}|${p.ip ?? ''}`),
        )
        const hist = entries
          .map((e) => ({
            _id: nextPacketId++,
            kind: 'packet',
            at: e.at,
            client: e.clientId,
            request: e.request,
            result: e.result,
            ip: e.assignedIp,
            detail: e.reason ?? (e.matchedReservation ? '命中静态保留' : undefined),
            vendorClass: e.vendorClass,
          }))
          .filter(
            (p) => !seen.has(`${p.at}|${p.client}|${p.request}|${p.result}|${p.ip ?? ''}`),
          )
        packets = [...packets, ...hist].slice(0, 300)
      })
      .catch(() => {})
    // 状态里的容量和运行时长不会通过事件推送，定时兜一下
    const tick = setInterval(refresh, 10_000)
    let wasOffline = false
    const stop = connectEvents({
      onStatus: (s) => {
        if (s === 'online' && wasOffline) {
          void refresh()
          devicesVersion += 1
        }
        wasOffline = s === 'offline'
        status = s
      },
      onEvent: (ev) => {
        if (ev.kind === 'packet') {
          // 只留最近 300 条，界面不该无限增长
          packets = [{ ...ev, _id: nextPacketId++ }, ...packets].slice(0, 300)
        } else if (ev.kind === 'devicesChanged') {
          devicesVersion += 1
        } else if (
          ev.kind === 'leasesChanged' ||
          ev.kind === 'reaped' ||
          ev.kind === 'scopesChanged' ||
          ev.kind === 'settingsChanged' ||
          ev.kind === 'lagged'
        ) {
          void refresh()
          if (ev.kind === 'lagged') devicesVersion += 1
        }
      },
    })
    return () => {
      clearInterval(tick)
      stop()
    }
  })

  // 服务起来了但一个作用域都没有 —— 这不是错误状态，是"还没开工"。
  // 此时整个界面就是一张开工表单，不摆一堆空标签页。
  const needsSetup = $derived(state !== null && state.scopes.length === 0)

  const statusLabel = $derived(
    { online: '已连接', offline: '连接中断', connecting: '连接中' }[status] ?? status,
  )
  const hasProbe = $derived(leases.some((l) => l.reachability != null))
  const onlineLeaseCount = $derived(leases.filter((l) => l.reachability?.online === true).length)
</script>

<header>
  <div class="brand">
    <h1>lessor</h1>
    <!-- 版本号本身就是"关于"的入口：想看版本的人和想查更新的人是同一批 -->
    {#if state}
      <button class="ver mono" onclick={() => (showAbout = true)} title="关于 / 检查更新">
        v{state.version}
      </button>
    {/if}
  </div>

  <div class="meta">
    {#if state}
      <span class="muted">已运行 {fmtDuration(state.uptimeSecs)}</span>
    {/if}
    <span class="pill {status === 'online' ? 'ok' : 'danger'}">{statusLabel}</span>
  </div>
</header>

{#if showAbout}
  <About version={state?.version ?? ''} onclose={() => (showAbout = false)} />
{/if}

{#if error}
  <p class="err">接口出错：{error}</p>
{/if}

{#if needsSetup}
  <NewScope oncreated={beginDiscovery} />
{:else}
<nav>
  {#each TABS as t (t.id)}
    <button class:active={tab === t.id} onclick={() => (tab = t.id)}>
      {t.label}
      {#if t.id === 'leases' && leases.length}
        <span class="count" class:online={hasProbe && onlineLeaseCount > 0}>
          {hasProbe ? `${onlineLeaseCount}/${leases.length}` : leases.length}
        </span>
      {/if}
    </button>
  {/each}
</nav>

<main>
  {#if tab === 'scopes'}
    <Scopes
      scopes={state?.scopes ?? []}
      listeners={state?.listeners ?? []}
      onchange={refresh}
      oncreated={beginDiscovery}
    />
  {:else if tab === 'leases'}
    <Leases {leases} onchange={refresh} />
  {:else if tab === 'events'}
    <Events {packets} onclear={() => (packets = [])} />
  {:else if tab === 'settings'}
    <Settings settings={state?.discovery} onchange={refresh} />
  {:else}
    <Discover
      scopes={state?.scopes ?? []}
      target={discoveryTarget}
      settings={state?.discovery}
      {devicesVersion}
    />
  {/if}
</main>
{/if}

<style>
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    padding: 14px 20px;
    border-bottom: 1px solid var(--line);
    background: var(--panel);
  }
  .brand {
    display: flex;
    align-items: baseline;
    gap: 8px;
  }
  h1 {
    font-size: 18px;
    letter-spacing: -0.01em;
  }
  .ver {
    font-size: 12px;
    color: var(--muted);
    /* 长得像文字，行为是按钮 */
    padding: 2px 6px;
    background: none;
    border: 1px solid transparent;
    border-radius: 5px;
    cursor: pointer;
  }
  .ver:hover {
    color: var(--ink);
    border-color: var(--line);
  }
  .meta {
    display: flex;
    align-items: center;
    gap: 12px;
    font-size: 13px;
  }
  .err {
    margin: 0;
    padding: 8px 20px;
    background: var(--danger-bg);
    color: var(--danger);
    border-bottom: 1px solid var(--danger);
    font-size: 13px;
  }
  nav {
    display: flex;
    gap: 2px;
    padding: 0 16px;
    border-bottom: 1px solid var(--line);
    background: var(--panel);
  }
  nav button {
    border: 0;
    border-bottom: 2px solid transparent;
    border-radius: 0;
    background: transparent;
    color: var(--muted);
    padding: 9px 12px;
  }
  nav button:hover {
    color: var(--ink);
  }
  nav button.active {
    color: var(--accent);
    border-bottom-color: var(--accent);
  }
  .count {
    display: inline-block;
    margin-left: 5px;
    padding: 0 6px;
    border-radius: 20px;
    background: var(--panel-2);
    font-family: var(--mono);
    font-size: 11px;
  }
  main {
    padding: 20px;
    max-width: 1400px;
  }
  .count.online {
    background: var(--ok-bg);
    color: var(--ok);
  }
</style>
