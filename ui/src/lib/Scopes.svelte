<script>
  import {
    LINK_LABEL,
    createScope6,
    deleteScope,
    deleteScope6,
    fmtDuration,
    getInterfaces,
    patchScope,
    suggestPool,
  } from './api.js'
  import Reservations from './Reservations.svelte'
  import NewScope from './NewScope.svelte'
  import DhcpOptionsEditor from './DhcpOptionsEditor.svelte'
  import {
    DEFAULT_RESERVATION_IDENTIFIERS,
    buildAdvancedPayload,
    createAdvancedDraft,
    scopeAdvancedBadges,
  } from './dhcpOptions.js'

  let { scopes = [], scopes6 = [], listeners = [], onchange, oncreated = null } = $props()

  let addingV6 = $state(false)
  let v6Busy = $state(false)
  let v6Err = $state(null)
  let v6Draft = $state({
    name: '',
    prefix: 'fd00:100::',
    prefixLen: '64',
    poolStart: 'fd00:100::100',
    poolEnd: 'fd00:100::1ff',
    dns: '',
    bootfileUrl: '',
    pdPrefix: '',
    pdPrefixLen: '48',
    pdDelegatedLen: '56',
    statelessOnly: false,
  })

  async function saveNewV6(e) {
    e.preventDefault()
    v6Busy = true
    v6Err = null
    try {
      const body = {
        name: v6Draft.name.trim() || 'v6',
        prefix: v6Draft.prefix.trim(),
        prefixLen: Number.parseInt(v6Draft.prefixLen, 10) || 64,
        pools:
          !v6Draft.statelessOnly && v6Draft.poolStart.trim() && v6Draft.poolEnd.trim()
            ? [{ start: v6Draft.poolStart.trim(), end: v6Draft.poolEnd.trim() }]
            : [],
        dns: v6Draft.dns
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean),
        bootfileUrl: v6Draft.bootfileUrl.trim() || null,
        statelessOnly: v6Draft.statelessOnly,
      }
      if (v6Draft.pdPrefix.trim()) {
        body.pdPrefix = v6Draft.pdPrefix.trim()
        body.pdPrefixLen = Number.parseInt(v6Draft.pdPrefixLen, 10) || 48
        body.pdDelegatedLen = Number.parseInt(v6Draft.pdDelegatedLen, 10) || 56
      }
      await createScope6(body)
      addingV6 = false
      v6Draft = { ...v6Draft, name: '', bootfileUrl: '', pdPrefix: '' }
      onchange?.()
    } catch (e2) {
      v6Err = e2.message
    } finally {
      v6Busy = false
    }
  }

  async function removeV6(id) {
    v6Busy = true
    v6Err = null
    try {
      await deleteScope6(id)
      onchange?.()
    } catch (e2) {
      v6Err = e2.message
    } finally {
      v6Busy = false
    }
  }

  let busy = $state(null)
  let err = $state(null)
  let confirming = $state(null)
  let managing = $state(null)
  let adding = $state(false)
  let editing = $state(null)
  let localAddrs = $state([])
  let draft = $state({
    name: '',
    serverKey: '',
    poolStart: '',
    poolEnd: '',
    router: '',
    leaseSecs: '',
    bootPolicy: 'all',
    bootHttpUrl: '',
    bootIpxeUrl: '',
    bootFilename: '',
    bootNextServer: '',
    bootServerName: '',
  })
  let advDraft = $state(createAdvancedDraft())

  const BOOT_POLICY_LABEL = {
    all: 'PXE + HTTP Boot',
    httpOnly: '仅 HTTP Boot（忽略 PXE）',
    suppressPxeBoot: 'PXE 仅发 IP（仅 HTTP 引导）',
  }

  const pct = (s) => (s.capacity === 0 ? 0 : Math.round((s.used / s.capacity) * 100))

  // 引导配置只读展示。改它要写四个字段（文件名、next-server、HTTP URL、
  // iPXE 脚本），随手一个输入框改不完整，容易改出"地址拿到了机器不动"。
  const bootSummary = (b) => b?.ipxeUrl ?? b?.httpUrl ?? b?.filename ?? '未配置'

  async function run(id, fn) {
    busy = id
    err = null
    try {
      await fn()
      onchange?.()
    } catch (e) {
      err = e.message
    } finally {
      busy = null
      confirming = null
    }
  }

  const toggle = (s) => run(s.id, () => patchScope(s.id, { enabled: !s.enabled }))
  const remove = (s) => run(s.id, () => deleteScope(s.id))

  async function loadLocalAddrs() {
    try {
      const list = await getInterfaces()
      localAddrs = list
        .filter((i) => !i.isLoopback && i.ipv4.length > 0)
        .flatMap((i) =>
          i.ipv4.map((cidr) => ({
            key: `${cidr.addr}/${cidr.prefix}`,
            name: i.name,
            addr: cidr.addr,
            prefix: cidr.prefix,
            linkLabel: LINK_LABEL[i.linkState] ?? '',
          })),
        )
    } catch {
      localAddrs = []
    }
  }

  function beginEdit(s) {
    err = null
    managing = null
    editing = s.id
    draft = {
      name: s.name,
      serverKey: s.serverIp ? `${s.serverIp}/${s.prefix}` : '',
      poolStart: s.poolStart ?? '',
      poolEnd: s.poolEnd ?? '',
      router: s.router ?? '',
      leaseSecs: String(s.leaseSecs ?? ''),
      bootPolicy: s.bootPolicy ?? 'all',
      bootHttpUrl: s.boot?.httpUrl ?? '',
      bootIpxeUrl: s.boot?.ipxeUrl ?? '',
      bootFilename: s.boot?.filename ?? '',
      bootNextServer: s.boot?.nextServer ?? '',
      bootServerName: s.boot?.serverName ?? '',
    }
    advDraft = createAdvancedDraft(s)
    if (!s.viaRelay) void loadLocalAddrs()
  }

  function clearBootDraft() {
    draft.bootHttpUrl = ''
    draft.bootIpxeUrl = ''
    draft.bootFilename = ''
    draft.bootNextServer = ''
    draft.bootServerName = ''
  }

  function onServerChange(s) {
    const picked = localAddrs.find((a) => a.key === draft.serverKey)
    if (!picked) return
    const suggested = suggestPool(picked.addr, picked.prefix, draft.poolStart, draft.poolEnd)
    if (suggested) {
      draft.poolStart = suggested.start
      draft.poolEnd = suggested.end
    }
    if (!draft.router || draft.router === s.serverIp || draft.router.startsWith(`${s.subnet.split('.').slice(0, 3).join('.')}.`)) {
      draft.router = picked.addr
    }
  }

  function saveEdit(s) {
    const name = draft.name.trim()
    const poolStart = draft.poolStart.trim()
    const poolEnd = draft.poolEnd.trim()
    const router = draft.router.trim()
    const leaseSecs = Number(draft.leaseSecs)
    const allowEmptyPool = !poolStart && !poolEnd && !s.poolStart && !s.poolEnd && s.reservations > 0
    if (!name || (!allowEmptyPool && (!poolStart || !poolEnd)) || !Number.isInteger(leaseSecs) || leaseSecs < 30) {
      err = '名称、完整地址池（或仅静态保留作用域）和不少于 30 秒的租期为必填项'
      return
    }
    const advResult = buildAdvancedPayload(advDraft)
    if (!advResult.ok) {
      err = advResult.error
      return
    }
    const adv = advResult.payload
    const body = {
      name,
      // 显式 null 是清空网关；后端用双层 Option 区分它与“不修改”。
      router: router || null,
      leaseSecs,
      bootPolicy: draft.bootPolicy,
    }
    const nextBoot = {}
    if (draft.bootHttpUrl.trim()) nextBoot.httpUrl = draft.bootHttpUrl.trim()
    if (draft.bootIpxeUrl.trim()) nextBoot.ipxeUrl = draft.bootIpxeUrl.trim()
    if (draft.bootFilename.trim()) nextBoot.filename = draft.bootFilename.trim()
    if (draft.bootNextServer.trim()) nextBoot.nextServer = draft.bootNextServer.trim()
    if (draft.bootServerName.trim()) nextBoot.serverName = draft.bootServerName.trim()
    const bootChanged =
      (nextBoot.httpUrl ?? '') !== (s.boot?.httpUrl ?? '') ||
      (nextBoot.ipxeUrl ?? '') !== (s.boot?.ipxeUrl ?? '') ||
      (nextBoot.filename ?? '') !== (s.boot?.filename ?? '') ||
      (nextBoot.nextServer ?? '') !== (s.boot?.nextServer ?? '') ||
      (nextBoot.serverName ?? '') !== (s.boot?.serverName ?? '')
    if (bootChanged) {
      body.boot = Object.keys(nextBoot).length > 0 ? nextBoot : null
    }
    const prevIds =
      Array.isArray(s.reservationIdentifiers) && s.reservationIdentifiers.length > 0
        ? s.reservationIdentifiers
        : DEFAULT_RESERVATION_IDENTIFIERS
    if (JSON.stringify(adv.reservationIdentifiers) !== JSON.stringify(prevIds)) {
      body.reservationIdentifiers = adv.reservationIdentifiers
    }
    if (JSON.stringify(adv.ntpServers) !== JSON.stringify(s.ntpServers ?? [])) {
      body.ntpServers = adv.ntpServers
    }
    if (JSON.stringify(adv.domainSearch) !== JSON.stringify(s.domainSearch ?? [])) {
      body.domainSearch = adv.domainSearch
    }
    if (JSON.stringify(adv.staticRoutes) !== JSON.stringify(s.staticRoutes ?? [])) {
      body.staticRoutes = adv.staticRoutes
    }
    if (JSON.stringify(adv.customOptions) !== JSON.stringify(s.customOptions ?? [])) {
      body.customOptions = adv.customOptions
    }
    if (!s.viaRelay && draft.serverKey) {
      const [addr, prefixText] = draft.serverKey.split('/')
      const prefix = Number(prefixText)
      if (addr && Number.isInteger(prefix) && (addr !== s.serverIp || prefix !== s.prefix)) {
        body.serverIp = addr
        body.prefix = prefix
      }
    }
    // 仅在地址池确实修改或切网段时下发 poolStart/poolEnd，避免修改其他字段时悄悄覆盖多地址池配置
    const poolChanged = poolStart !== (s.poolStart ?? '') || poolEnd !== (s.poolEnd ?? '')
    if (!allowEmptyPool && (poolChanged || body.serverIp !== undefined)) {
      body.poolStart = poolStart
      body.poolEnd = poolEnd
    }
    run(s.id, async () => {
      await patchScope(s.id, body)
      editing = null
    })
  }
</script>

{#if err}<p class="err">{err}</p>{/if}

{#if adding}
  <NewScope
    compact
    oncreated={(target) => {
      adding = false
      if (oncreated) {
        oncreated(target)
      } else {
        onchange?.()
      }
    }}
    oncancel={() => (adding = false)}
  />
{:else}
  <div class="toolbar">
    <p>直连网卡换网段时可直接点卡片上的“编辑”切换本机地址；需要同时服务多个网段时点右侧新增。</p>
    <button class="link" onclick={() => (adding = true)}>新增作用域</button>
  </div>
{/if}

{#if scopes.length === 0}
  <div class="empty">没有配置作用域</div>
{:else}
  <div class="grid">
    {#each scopes as s (s.id)}
      {@const badges = scopeAdvancedBadges(s)}
      <section class="card">
        <div class="head">
          <h2>{s.name}</h2>
          <button
            class="pill {s.enabled ? 'ok' : 'warn'}"
            disabled={busy === s.id}
            onclick={() => toggle(s)}
            title={s.enabled ? '点击禁用（停止应答，配置保留）' : '点击启用'}
          >
            {s.enabled ? '启用' : '已禁用'}
          </button>
        </div>

        <dl>
          <dt>网段</dt>
          <dd class="mono">{s.subnet}/{s.prefix}</dd>
          <dt>本机地址</dt>
          <!-- 经中继服务的网段本机就没有地址，那是有意的；
               直接显示 '—' 会看起来像配漏了监听器 -->
          <dd class="mono">
            {#if s.viaRelay}经 DHCP 中继{:else}{s.serverIp ?? '—'}{/if}
          </dd>
          <dt>静态保留</dt>
          <dd class="mono">{s.reservations}</dd>
          <dt>地址池</dt>
          <dd class="mono">{s.poolStart && s.poolEnd ? `${s.poolStart} – ${s.poolEnd}` : '仅静态保留'}</dd>
          <dt>网关</dt>
          <dd class="mono">{s.router ?? '—'}</dd>
          <dt>租期</dt>
          <dd class="mono">{fmtDuration(s.leaseSecs)}</dd>
          <dt>网络引导</dt>
          <dd class="mono boot" title={bootSummary(s.boot)}>{bootSummary(s.boot)}</dd>
          {#if s.bootPolicy && s.bootPolicy !== 'all'}
            <dt>引导策略</dt>
            <dd>{BOOT_POLICY_LABEL[s.bootPolicy] ?? s.bootPolicy}</dd>
          {/if}
        </dl>

        {#if badges.length > 0}
          <div class="opt-badges">
            {#each badges as b (b.label)}
              <span class="pill {b.tone}" title={b.title}>{b.label}</span>
            {/each}
          </div>
        {/if}

        {#if !s.viaRelay && s.listenerPresent === false}
          <p class="stale">
            监听地址已不在本机。请点下方“编辑”直接切换本机网卡地址，或停用此作用域。
          </p>
        {/if}

        {#if s.enabled && s.boot && s.leaseSecs < 1800}
          <p class="stale">
            当前租期仅 {fmtDuration(s.leaseSecs)}，装机拉取大镜像阶段无后台续租可能中途过期，建议调至 1 小时以上（默认 24 小时）。
          </p>
        {/if}

        <div class="usage">
          <div class="bar" role="img"
               aria-label="已用 {s.used} / 共 {s.capacity}">
            <div class="fill" style="width:{pct(s)}%"></div>
          </div>
          <span class="mono">{s.used} / {s.capacity}</span>
        </div>

        <div class="acts">
          <button class="link" onclick={() => (editing === s.id ? (editing = null) : beginEdit(s))}>
            {editing === s.id ? '收起编辑' : '编辑'}
          </button>
          <button
            class="link"
            onclick={() => {
              if (managing === s.id) {
                managing = null
              } else {
                editing = null
                managing = s.id
              }
            }}
          >
            {managing === s.id ? '收起保留' : '静态保留'}
          </button>
          {#if confirming === s.id}
            <span class="confirm">
              连同租约一起删？
              <button class="link danger" disabled={busy === s.id} onclick={() => remove(s)}>删除</button>
              <button class="link" onclick={() => (confirming = null)}>取消</button>
            </span>
          {:else}
            <button class="link danger" onclick={() => (confirming = s.id)}>删除</button>
          {/if}
        </div>

        {#if editing === s.id}
          {@const currentKey = s.serverIp ? `${s.serverIp}/${s.prefix}` : ''}
          {@const currentPresent = localAddrs.some((a) => a.key === currentKey)}
          <form class="editor" onsubmit={(e) => { e.preventDefault(); saveEdit(s) }}>
            <label>名称<input bind:value={draft.name} /></label>
            {#if !s.viaRelay}
              <label>
                本机网卡 / 网段
                <select bind:value={draft.serverKey} onchange={() => onServerChange(s)}>
                  {#if currentKey && !currentPresent}
                    <option value={currentKey}>{currentKey}（已不在本机）</option>
                  {/if}
                  {#each localAddrs as item (item.key + item.name)}
                    <option value={item.key}>
                      {item.name} — {item.addr}/{item.prefix}{item.linkLabel ? `（${item.linkLabel}）` : ''}
                    </option>
                  {/each}
                </select>
              </label>
            {/if}
            <div class="edit-row">
              <label>地址池起始<input bind:value={draft.poolStart} spellcheck="false" /></label>
              <label>地址池结束<input bind:value={draft.poolEnd} spellcheck="false" /></label>
            </div>
            <div class="edit-row">
              <label>网关<input bind:value={draft.router} placeholder="可留空" spellcheck="false" /></label>
              <label>租期（秒）<input bind:value={draft.leaseSecs} inputmode="numeric" spellcheck="false" /></label>
            </div>
            <div class="lease-presets">
              <span class="muted">快捷设置：</span>
              {#each [[3600, '1时'], [86400, '24时(默认)']] as [secs, label] (secs)}
                <button
                  type="button"
                  class="chip"
                  onclick={() => (draft.leaseSecs = String(secs))}
                >{label}</button>
              {/each}
            </div>
            {#if Number(draft.leaseSecs) > 0 && Number(draft.leaseSecs) < 1800}
              <p class="hint warn-text">
                提示：短于 30 分钟的租期在无后台续租的装机阶段可能中途过期，建议 ≥ 3600 秒。
              </p>
            {/if}
            <label>
              引导策略
              <select bind:value={draft.bootPolicy}>
                <option value="all">全部客户端（PXE + HTTP Boot）</option>
                <option value="httpOnly">仅 HTTP Boot（忽略 PXEClient，加速多网口进入 HTTP Boot）</option>
                <option value="suppressPxeBoot">PXE 仅发 IP（PXE 不下发引导选项）</option>
              </select>
            </label>
            <details class="boot-edit">
              <summary>网络引导参数（HTTP Boot / iPXE / PXE）</summary>
              <div class="boot-fields">
                <label>UEFI HTTP Boot URL<input bind:value={draft.bootHttpUrl} placeholder="http://10.2.40.1:8081/bootx64.efi" spellcheck="false" /></label>
                <label>iPXE 脚本 URL<input bind:value={draft.bootIpxeUrl} placeholder="http://10.2.40.1:8081/boot.ipxe" spellcheck="false" /></label>
                <label>PXE 引导文件名（Option 67）<input bind:value={draft.bootFilename} placeholder="ipxe.efi / bootx64.efi" spellcheck="false" /></label>
                <div class="edit-row">
                  <label>Next-Server（siaddr）<input bind:value={draft.bootNextServer} placeholder="10.2.40.1" spellcheck="false" /></label>
                  <label>TFTP 服务器名（Option 66）<input bind:value={draft.bootServerName} placeholder="10.2.40.1" spellcheck="false" /></label>
                </div>
                <button type="button" class="chip" onclick={clearBootDraft}>清空全部引导参数</button>
              </div>
            </details>
            <DhcpOptionsEditor bind:draft={advDraft} />
            {#if s.viaRelay}
              <p class="hint">Relay 网段、前缀和服务方式不可原地修改；它们决定 giaddr 匹配规则，需新建作用域后再停用旧作用域。</p>
            {:else}
              <p class="hint">切换本机网卡地址会同步更新网段与指向旧地址的引导参数，并清理旧网段的租约及越界静态保留。</p>
            {/if}
            <button type="submit" disabled={busy === s.id}>保存修改</button>
          </form>
        {/if}

        {#if managing === s.id}
          <Reservations scope={s} {onchange} />
        {/if}
      </section>
    {/each}
  </div>

  {#if listeners.length}
    <h3 class="sub">监听器</h3>
    <div class="tablewrap">
      <table>
        <thead>
          <tr><th>本机地址</th><th>所在网卡</th></tr>
        </thead>
        <tbody>
          {#each listeners as l (l.serverIp)}
            <tr>
              <td class="mono">{l.serverIp}</td>
              <td class="mono muted">{l.iface ?? '未找到'}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}

  <div class="v6-bar">
    <h3 class="sub">DHCPv6 作用域（IA_NA / IA_PD / 无状态）</h3>
    <button class="link" onclick={() => (addingV6 = !addingV6)}>
      {addingV6 ? '收起新建' : '新增 DHCPv6 作用域'}
    </button>
  </div>
  {#if v6Err}<p class="err">{v6Err}</p>{/if}
  {#if addingV6}
    <form class="card v6-form" onsubmit={saveNewV6}>
      <div class="edit-row">
        <label>名称<input bind:value={v6Draft.name} placeholder="rack-v6" /></label>
        <label>子网前缀<input bind:value={v6Draft.prefix} spellcheck="false" /></label>
        <label>前缀长度<input bind:value={v6Draft.prefixLen} inputmode="numeric" /></label>
      </div>
      <label class="chk">
        <input type="checkbox" bind:checked={v6Draft.statelessOnly} />
        仅无状态（只回应 Information-Request，不下发地址）
      </label>
      {#if !v6Draft.statelessOnly}
        <div class="edit-row">
          <label>地址池起始<input bind:value={v6Draft.poolStart} spellcheck="false" /></label>
          <label>地址池结束<input bind:value={v6Draft.poolEnd} spellcheck="false" /></label>
        </div>
      {/if}
      <div class="edit-row">
        <label>DNS（逗号分隔，选填）<input bind:value={v6Draft.dns} placeholder="fd00:100::53" spellcheck="false" /></label>
        <label>UEFI HTTPv6 引导 URL（Option 59，选填）<input bind:value={v6Draft.bootfileUrl} placeholder="http://[fd00:100::1]:8081/bootx64.efi" spellcheck="false" /></label>
      </div>
      <div class="edit-row">
        <label>IA_PD 委派基前缀（选填）<input bind:value={v6Draft.pdPrefix} placeholder="2001:db8:200::" spellcheck="false" /></label>
        <label>IA_PD 基前缀长度<input bind:value={v6Draft.pdPrefixLen} inputmode="numeric" /></label>
        <label>每次委派长度<input bind:value={v6Draft.pdDelegatedLen} inputmode="numeric" /></label>
      </div>
      <button type="submit" disabled={v6Busy}>{v6Busy ? '创建中…' : '创建 DHCPv6 作用域'}</button>
    </form>
  {/if}
  {#if scopes6.length > 0}
    <div class="tablewrap">
      <table>
        <thead>
          <tr>
            <th>名称</th>
            <th>前缀</th>
            <th>地址池 / IA_PD</th>
            <th>已用</th>
            <th>引导 URL</th>
            <th></th>
          </tr>
        </thead>
        <tbody>
          {#each scopes6 as s6 (s6.id)}
            <tr>
              <td>{s6.name}</td>
              <td class="mono">{s6.prefix}/{s6.prefixLen}</td>
              <td class="mono muted">
                {#if s6.statelessOnly}
                  无状态
                {:else}
                  {s6.pools?.[0] ? `${s6.pools[0].start} – ${s6.pools[0].end}` : '—'}
                  {#if s6.pdPrefix} · PD {s6.pdPrefix}/{s6.pdPrefixLen}→/{s6.pdDelegatedLen}{/if}
                {/if}
              </td>
              <td class="mono">{s6.used ?? 0}</td>
              <td class="mono muted">{s6.bootfileUrl ?? '—'}</td>
              <td>
                <button class="link danger" disabled={v6Busy} onclick={() => removeV6(s6.id)}>删除</button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else if !addingV6}
    <p class="muted small">暂未配置 DHCPv6 作用域（按需点击右上角新增，或通过配置文件配置 `scopes6`）。</p>
  {/if}
{/if}

<style>
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(280px, 1fr));
    gap: 14px;
  }
  .v6-bar {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    margin-top: 20px;
  }
  .v6-form {
    margin: 10px 0 14px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    max-width: 760px;
  }
  .v6-form label { display: block; font-size: 12px; color: var(--muted); }
  .v6-form input { width: 100%; box-sizing: border-box; margin-top: 3px; }
  .v6-form .chk { display: inline-flex; align-items: center; gap: 6px; color: var(--ink); }
  .v6-form .chk input { width: auto; margin: 0; }
  .small { font-size: 12.5px; }
  .card {
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 14px 16px;
  }
  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    margin-bottom: 10px;
  }
  h2 { font-size: 15px; }
  dl {
    display: grid;
    grid-template-columns: auto 1fr;
    gap: 2px 12px;
    margin: 0 0 12px;
    font-size: 13px;
  }
  dt { color: var(--muted); }
  dd { margin: 0; text-align: right; }
  /* 引导 URL 往往很长，撑开卡片会把整个列表挤变形 */
  dd.boot { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .opt-badges {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    margin: -4px 0 10px;
  }
  .opt-badges .pill {
    font-size: 11px;
    padding: 1px 6px;
  }
  .usage {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 12px;
  }
  .bar {
    flex: 1;
    height: 6px;
    background: var(--panel-2);
    border-radius: 20px;
    overflow: hidden;
  }
  .fill {
    height: 100%;
    background: var(--accent);
  }
  .acts {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-top: 12px;
    padding-top: 10px;
    border-top: 1px solid var(--line);
    font-size: 12.5px;
  }
  .link {
    font: inherit;
    font-size: 12.5px;
    color: var(--accent);
    background: none;
    border: 0;
    padding: 0;
    cursor: pointer;
  }
  .link:hover { text-decoration: underline; }
  .link.danger { color: var(--danger); }
  .link:disabled { opacity: .5; cursor: default; }
  .confirm { display: flex; align-items: center; gap: 8px; color: var(--muted); }
  .head button.pill {
    font: inherit;
    cursor: pointer;
  }
  .err {
    margin: 0 0 14px;
    padding: 9px 12px;
    font-size: 13px;
    color: var(--danger);
    background: var(--danger-bg);
    border: 1px solid var(--line);
    border-radius: var(--radius);
  }
  .sub {
    margin: 24px 0 10px;
    font-size: 13px;
    color: var(--muted);
  }
  .toolbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin: 0 0 14px;
    font-size: 13px;
  }
  .toolbar p { margin: 0; color: var(--muted); }
  .stale {
    margin: -2px 0 12px;
    padding: 8px 10px;
    color: var(--warn);
    background: var(--warn-bg);
    border: 1px solid var(--line);
    border-radius: 5px;
    font-size: 12.5px;
    line-height: 1.45;
  }
  .editor { margin-top: 12px; padding-top: 12px; border-top: 1px dashed var(--line); }
  .editor label { display: block; margin-bottom: 8px; font-size: 12px; color: var(--muted); }
  .editor input,
  .editor select {
    width: 100%; box-sizing: border-box; margin-top: 4px; padding: 6px 8px;
    font: inherit; font-size: 12.5px; color: var(--ink); background: var(--bg);
    border: 1px solid var(--line); border-radius: 4px;
  }
  .edit-row { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
  .lease-presets { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; margin: -2px 0 8px; font-size: 11.5px; }
  .editor .chip {
    padding: 2px 7px; font-size: 11px; color: var(--ink);
    background: var(--bg); border: 1px solid var(--line); border-radius: 4px; cursor: pointer;
  }
  .editor .chip:hover { border-color: var(--accent); color: var(--accent); }
  .editor .hint { margin: 2px 0 10px; font-size: 11.5px; color: var(--muted); line-height: 1.4; }
  .editor .warn-text { color: var(--warn); }
  .boot-edit { margin: 4px 0 10px; }
  .boot-edit summary { font-size: 12px; color: var(--muted); cursor: pointer; user-select: none; }
  .boot-edit summary:hover { color: var(--ink); }
  .boot-fields { margin-top: 8px; padding: 8px 10px; background: var(--bg); border: 1px solid var(--line); border-radius: 4px; }
  .editor button {
    padding: 6px 10px; font: inherit; font-size: 12.5px; color: #fff;
    background: var(--accent); border: 1px solid var(--accent); border-radius: 4px; cursor: pointer;
  }
</style>
