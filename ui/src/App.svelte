<script>
  import { onMount } from 'svelte'
  import {
    clearAuthToken,
    connectEvents,
    fmtDuration,
    getAuthToken,
    getLeases,
    getLeases6,
    getLogs,
    getScopes6,
    getState,
    setAuthToken,
    setUnauthorizedHandler,
  } from './lib/api.js'
  import Scopes from './lib/Scopes.svelte'
  import Leases from './lib/Leases.svelte'
  import Events from './lib/Events.svelte'
  import Discover from './lib/Discover.svelte'
  import Settings from './lib/Settings.svelte'
  import NewScope from './lib/NewScope.svelte'
  import About from './lib/About.svelte'

  let tab = $state('scopes')
  let showAbout = $state(false)
  let showTokenModal = $state(false)
  let tokenInput = $state('')
  let hasToken = $state(Boolean(getAuthToken()))
  let status = $state('connecting')
  let state = $state(null)
  let leases = $state([])
  let scopes6 = $state([])
  let leases6 = $state([])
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
        const [nextState, nextLeases, nextScopes6, nextLeases6] = await Promise.all([
          getState(),
          getLeases(),
          getScopes6().catch(() => []),
          getLeases6().catch(() => []),
        ])
        if (seq === refreshSeq) {
          state = nextState
          leases = nextLeases
          scopes6 = nextScopes6
          leases6 = nextLeases6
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

  function openTokenModal() {
    tokenInput = getAuthToken()
    showTokenModal = true
  }

  function saveToken(e) {
    e.preventDefault()
    setAuthToken(tokenInput)
    hasToken = Boolean(getAuthToken())
    showTokenModal = false
    error = null
    void refresh()
  }

  function removeToken() {
    clearAuthToken()
    tokenInput = ''
    hasToken = false
    showTokenModal = false
  }

  onMount(() => {
    setUnauthorizedHandler(() => {
      tokenInput = getAuthToken()
      showTokenModal = true
    })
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
            circuitId: e.circuitId,
            remoteId: e.remoteId,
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
      setUnauthorizedHandler(null)
      clearInterval(tick)
      stop()
    }
  })

  // 服务起来了但一个作用域都没有 —— 这不是错误状态，是"还没开工"。
  // 此时整个界面就是一张开工表单，不摆一堆空标签页。
  const needsSetup = $derived(state !== null && state.scopes.length === 0 && scopes6.length === 0)

  const statusLabel = $derived(
    { online: '已连接', offline: '连接中断', connecting: '连接中' }[status] ?? status,
  )
  const roleLabel = $derived(
    { admin: '管理员', operator: '运维', viewer: '只读' }[state?.role] ?? null,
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
    {#if state?.observing}
      <span class="pill warn" title="只看不答模式：收包并记录，但不会向网络发送任何 DHCP 应答或主动探测">只看不答</span>
    {/if}
    {#if state?.authRequired}
      <button
        type="button"
        class="token-btn"
        class:configured={hasToken}
        onclick={openTokenModal}
        title="服务端已启用令牌鉴权（支持管理员/运维/只读分级），点击配置访问令牌（仅保存在当前会话）"
      >
        {hasToken ? (roleLabel ? `令牌：${roleLabel}` : '已配令牌') : '输入令牌'}
      </button>
    {/if}
    <span class="pill {status === 'online' ? 'ok' : 'danger'}">{statusLabel}</span>
  </div>
</header>

{#if showAbout}
  <About version={state?.version ?? ''} onclose={() => (showAbout = false)} />
{/if}

{#if showTokenModal}
  <div
    class="scrim"
    role="button"
    tabindex="0"
    aria-label="关闭令牌弹窗"
    onclick={() => (showTokenModal = false)}
    onkeydown={(e) => (e.key === 'Enter' || e.key === ' ') && (showTokenModal = false)}
  ></div>
  <div class="token-modal" role="dialog" aria-label="配置管理接口令牌">
    <h2>管理接口访问令牌</h2>
    <p class="muted small">
      服务端启用了 <code>--token</code>，写操作需要附带 <code>Authorization: Bearer &lt;token&gt;</code>。令牌仅保存在当前浏览器标签页会话（<code>sessionStorage</code>）中。
    </p>
    <form onsubmit={saveToken}>
      <input
        type="password"
        bind:value={tokenInput}
        placeholder="输入 lessord 启动时配置的令牌"
        autocomplete="off"
        aria-label="访问令牌"
      />
      <div class="token-acts">
        <button type="submit" class="primary">保存</button>
        {#if hasToken}
          <button type="button" class="danger" onclick={removeToken}>清除令牌</button>
        {/if}
        <button type="button" onclick={() => (showTokenModal = false)}>取消</button>
      </div>
    </form>
  </div>
{/if}

{#if error}
  <p class="err">接口出错：{error}</p>
{/if}

{#if state?.quietNote}
  <div class="quiet">
    <p class="quiet-msg">{state.quietNote}</p>
    {#if state.quietHint}
      <details>
        <summary>查看排查顺序</summary>
        <pre class="quiet-hint">{state.quietHint}</pre>
      </details>
    {/if}
  </div>
{/if}

{#if state === null && !error}
  <div class="loading">正在连接 lessord…</div>
{:else if needsSetup}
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
      {scopes6}
      listeners={state?.listeners ?? []}
      onchange={refresh}
      oncreated={beginDiscovery}
    />
  {:else if tab === 'leases'}
    <Leases {leases} {leases6} observing={state?.observing ?? false} onchange={refresh} />
  {:else if tab === 'events'}
    <Events {packets} onclear={() => (packets = [])} />
  {:else if tab === 'settings'}
    <Settings
      settings={state?.discovery}
      ddns={state?.ddns ?? null}
      webhooks={state?.webhooks ?? []}
      onchange={refresh}
    />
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
  .token-btn {
    font-size: 12px;
    padding: 3px 9px;
    border-radius: 999px;
    border: 1px solid var(--warn);
    background: var(--warn-bg);
    color: var(--warn);
    cursor: pointer;
  }
  .token-btn.configured {
    border-color: var(--line);
    background: var(--panel-2);
    color: var(--ink-2);
  }
  .quiet {
    padding: 10px 20px;
    background: var(--warn-bg);
    color: var(--warn);
    border-bottom: 1px solid var(--warn);
    font-size: 13px;
  }
  .quiet-msg {
    margin: 0;
  }
  .quiet details {
    margin-top: 6px;
  }
  .quiet summary {
    cursor: pointer;
    font-size: 12px;
    user-select: none;
  }
  .quiet-hint {
    margin: 6px 0 0;
    padding: 8px 10px;
    background: var(--panel);
    color: var(--ink);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    font-family: var(--mono);
    font-size: 12px;
    white-space: pre-wrap;
    overflow-x: auto;
  }
  .loading {
    padding: 48px 20px;
    text-align: center;
    color: var(--muted);
    font-size: 14px;
  }
  .scrim {
    position: fixed;
    inset: 0;
    background: rgb(0 0 0 / 0.35);
    z-index: 20;
  }
  .token-modal {
    position: fixed;
    z-index: 21;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    width: min(420px, calc(100vw - 32px));
    padding: 18px 20px;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 10px;
    box-shadow: 0 12px 40px rgb(0 0 0 / 0.25);
  }
  .token-modal h2 {
    margin: 0 0 8px;
    font-size: 16px;
  }
  .token-modal .small {
    margin: 0 0 12px;
    font-size: 12px;
    line-height: 1.5;
  }
  .token-modal input {
    width: 100%;
    padding: 7px 10px;
    margin-bottom: 12px;
    font: inherit;
    font-size: 13px;
    color: var(--ink);
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: var(--radius);
  }
  .token-acts {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }
</style>
