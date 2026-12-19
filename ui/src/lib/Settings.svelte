<script>
  import {
    exportConfigJson,
    importConfigJson,
    patchSettings,
    testDdns,
    testWebhook,
  } from './api.js'

  let { settings = null, ddns = null, webhooks = [], onchange = null } = $props()

  // 设备发现
  let mode = $state('manual')
  let intervalMins = $state(15)
  let busy = $state(false)
  let err = $state(null)
  let synced = ''

  // DDNS
  let ddnsEnabled = $state(false)
  let ddnsServer = $state('')
  let ddnsZone = $state('')
  let ddnsReverseZone = $state('')
  let ddnsTtl = $state('300')
  let ddnsTsigKey = $state('')
  let ddnsTsigSecret = $state('')
  let ddnsWebhookUrl = $state('')
  let ddnsWebhookToken = $state('')
  let ddnsBusy = $state(false)
  let ddnsMsg = $state(null)
  let ddnsErr = $state(null)
  let ddnsSynced = ''

  // 事件 Webhook
  let hooks = $state([])
  let whBusy = $state(false)
  let whMsg = $state(null)
  let whErr = $state(null)
  let whSynced = ''

  // 配置备份恢复
  let cfgText = $state('')
  let cfgBusy = $state(false)
  let cfgMsg = $state(null)
  let cfgErr = $state(null)

  const ALL_EVENTS = [
    { id: 'lease.bound', label: '租约绑定 (ACK)' },
    { id: 'pool.exhausted', label: '地址池耗尽' },
    { id: 'ip.declined', label: '地址冲突 (DECLINE)' },
  ]

  $effect(() => {
    const key = JSON.stringify(settings ?? {})
    if (!busy && key !== synced) {
      mode = settings?.mode ?? 'manual'
      intervalMins = Math.max(5, Math.round((settings?.intervalSecs ?? 900) / 60))
      synced = key
    }
  })

  $effect(() => {
    const key = JSON.stringify(ddns ?? {})
    if (!ddnsBusy && key !== ddnsSynced) {
      ddnsEnabled = Boolean(ddns?.enabled)
      ddnsServer = ddns?.server ?? ''
      ddnsZone = ddns?.zone ?? ''
      ddnsReverseZone = ddns?.reverseZone ?? ''
      ddnsTtl = String(ddns?.ttl ?? 300)
      ddnsTsigKey = ddns?.tsigKeyName ?? ''
      ddnsTsigSecret = ddns?.tsigSecret ?? ''
      ddnsWebhookUrl = ddns?.webhookUrl ?? ''
      ddnsWebhookToken = ddns?.webhookToken ?? ''
      ddnsSynced = key
    }
  })

  $effect(() => {
    const key = JSON.stringify(webhooks ?? [])
    if (!whBusy && key !== whSynced) {
      hooks = (webhooks ?? []).map((w) => ({
        enabled: w.enabled ?? true,
        url: w.url ?? '',
        secret: w.secret ?? '',
        events: [...(w.events ?? [])],
      }))
      whSynced = key
    }
  })

  const validInterval = $derived(
    Number.isInteger(Number(intervalMins)) &&
      Number(intervalMins) >= 5 &&
      Number(intervalMins) <= 1440,
  )

  async function saveDiscovery() {
    busy = true
    err = null
    try {
      const body = { discoveryMode: mode }
      if (mode === 'periodic') {
        body.discoveryIntervalSecs = Number(intervalMins) * 60
      }
      await patchSettings(body)
      onchange?.()
    } catch (e) {
      err = e.message
    } finally {
      busy = false
    }
  }

  function buildDdnsBody() {
    return {
      enabled: ddnsEnabled,
      server: ddnsServer.trim() || null,
      zone: ddnsZone.trim() || null,
      reverseZone: ddnsReverseZone.trim() || null,
      ttl: Number.parseInt(ddnsTtl, 10) || 300,
      tsigKeyName: ddnsTsigKey.trim() || null,
      tsigSecret: ddnsTsigSecret.trim() || null,
      webhookUrl: ddnsWebhookUrl.trim() || null,
      webhookToken: ddnsWebhookToken.trim() || null,
    }
  }

  async function saveDdns() {
    ddnsBusy = true
    ddnsErr = null
    ddnsMsg = null
    try {
      const payload = buildDdnsBody()
      await patchSettings({ ddns: payload })
      ddnsMsg = 'DDNS 配置已保存并实时生效'
      onchange?.()
    } catch (e) {
      ddnsErr = e.message
    } finally {
      ddnsBusy = false
    }
  }

  async function runDdnsTest() {
    ddnsBusy = true
    ddnsErr = null
    ddnsMsg = null
    try {
      const res = await testDdns(buildDdnsBody())
      ddnsMsg = `测试成功：${res.detail}`
    } catch (e) {
      ddnsErr = e.message
    } finally {
      ddnsBusy = false
    }
  }

  function addHook() {
    hooks = [...hooks, { enabled: true, url: '', secret: '', events: ['lease.bound', 'pool.exhausted'] }]
  }

  function removeHook(index) {
    hooks = hooks.filter((_, i) => i !== index)
  }

  function toggleHookEvent(index, evId) {
    hooks = hooks.map((h, i) => {
      if (i !== index) return h
      const exists = h.events.includes(evId)
      return {
        ...h,
        events: exists ? h.events.filter((x) => x !== evId) : [...h.events, evId],
      }
    })
  }

  async function saveWebhooks() {
    whBusy = true
    whErr = null
    whMsg = null
    try {
      const payload = hooks
        .filter((h) => h.url.trim())
        .map((h) => ({
          enabled: h.enabled,
          url: h.url.trim(),
          secret: h.secret.trim() || null,
          events: h.events,
        }))
      await patchSettings({ webhooks: payload })
      whMsg = `已保存 ${payload.length} 条 Webhook 订阅`
      onchange?.()
    } catch (e) {
      whErr = e.message
    } finally {
      whBusy = false
    }
  }

  async function runHookTest(h) {
    whBusy = true
    whErr = null
    whMsg = null
    try {
      const res = await testWebhook({
        enabled: true,
        url: h.url.trim(),
        secret: h.secret.trim() || null,
        events: [],
      })
      whMsg = `Webhook 测试送达（HTTP ${res.status}）`
    } catch (e) {
      whErr = e.message
    } finally {
      whBusy = false
    }
  }

  async function downloadConfig() {
    cfgErr = null
    cfgMsg = null
    try {
      const text = await exportConfigJson()
      const blob = new Blob([text], { type: 'application/json;charset=utf-8' })
      const url = URL.createObjectURL(blob)
      const a = document.createElement('a')
      a.href = url
      a.download = 'lessor-config.json'
      a.click()
      URL.revokeObjectURL(url)
      cfgMsg = '已导出 lessor-config.json'
    } catch (e) {
      cfgErr = e.message
    }
  }

  function onConfigFile(e) {
    const file = e.target.files?.[0]
    if (!file) return
    file.text().then((t) => {
      cfgText = t
      cfgMsg = null
      cfgErr = null
    })
  }

  async function runConfigImport() {
    if (!cfgText.trim()) return
    cfgBusy = true
    cfgErr = null
    cfgMsg = null
    try {
      const parsed = JSON.parse(cfgText)
      const res = await importConfigJson(parsed)
      cfgMsg = `配置导入成功：IPv4 作用域 ${res.scopes} 个，IPv6 作用域 ${res.scopes6} 个，监听器 ${res.listeners} 个`
      cfgText = ''
      onchange?.()
    } catch (e) {
      cfgErr = e.message
    } finally {
      cfgBusy = false
    }
  }
</script>

<div class="settings-grid">
  <section class="card">
    <h2>设备发现</h2>
    <p class="sub">DHCP 发地址与设备发现相互独立。默认不主动扫描，避免在陌生网段产生扫描流量。</p>

    <label for="mode">自动发现</label>
    <select id="mode" bind:value={mode} disabled={busy}>
      <option value="manual">仅手动触发（默认）</option>
      <option value="periodic">按固定间隔轻量刷新</option>
      <option value="disabled">禁用设备发现</option>
    </select>

    {#if mode === 'periodic'}
      <label for="interval">刷新间隔（分钟）</label>
      <input id="interval" type="number" min="5" max="1440" step="1" bind:value={intervalMins} disabled={busy} />
      <p class="hint">周期刷新只发送 RMCP 广播并读取邻居表，不会逐个扫描地址；最短 5 分钟。</p>
    {:else if mode === 'manual'}
      <p class="hint">新建作用域后不会自动扫描。在“发现设备”选择作用域后，手动点“刷新发现”。</p>
    {:else}
      <p class="hint">已禁用时，界面和 API 都不会发起设备发现；现有缓存仍可查看。</p>
    {/if}

    {#if err}<p class="err">{err}</p>{/if}
    <button onclick={saveDiscovery} disabled={busy || (mode === 'periodic' && !validInterval)}>
      {busy ? '保存中…' : '保存设置'}
    </button>
  </section>

  <section class="card">
    <h2>DDNS 动态更新（RFC 2136 / Webhook）</h2>
    <p class="sub">租约 ACK / RELEASE / 撤销时通过异步队列更新 DNS，绝不阻塞 DHCP 握手。</p>

    <label class="chk">
      <input type="checkbox" bind:checked={ddnsEnabled} disabled={ddnsBusy} />
      启用 DDNS 自动联动
    </label>

    <div class="two">
      <div>
        <label for="ddns-srv">RFC 2136 服务器（IP:端口）</label>
        <input id="ddns-srv" bind:value={ddnsServer} placeholder="10.0.0.53:53" spellcheck="false" disabled={ddnsBusy} />
      </div>
      <div>
        <label for="ddns-ttl">记录 TTL（秒）</label>
        <input id="ddns-ttl" bind:value={ddnsTtl} inputmode="numeric" disabled={ddnsBusy} />
      </div>
    </div>

    <div class="two">
      <div>
        <label for="ddns-zone">正向区域（Zone）</label>
        <input id="ddns-zone" bind:value={ddnsZone} placeholder="rack.internal." spellcheck="false" disabled={ddnsBusy} />
      </div>
      <div>
        <label for="ddns-rzone">反向区域（PTR，选填）</label>
        <input id="ddns-rzone" bind:value={ddnsReverseZone} placeholder="2.10.in-addr.arpa." spellcheck="false" disabled={ddnsBusy} />
      </div>
    </div>

    <div class="two">
      <div>
        <label for="ddns-tkey">TSIG 密钥名（选填）</label>
        <input id="ddns-tkey" bind:value={ddnsTsigKey} placeholder="lessor-ddns." spellcheck="false" disabled={ddnsBusy} />
      </div>
      <div>
        <label for="ddns-tsec">TSIG Secret（Base64，选填）</label>
        <input id="ddns-tsec" type="password" bind:value={ddnsTsigSecret} placeholder="保留 *** 表示不修改" autocomplete="off" disabled={ddnsBusy} />
      </div>
    </div>

    <div class="two">
      <div>
        <label for="ddns-wh">DDNS HTTP Webhook URL（选填）</label>
        <input id="ddns-wh" bind:value={ddnsWebhookUrl} placeholder="https://dns-gw.internal/ddns" spellcheck="false" disabled={ddnsBusy} />
      </div>
      <div>
        <label for="ddns-tok">Webhook Bearer Token（选填）</label>
        <input id="ddns-tok" type="password" bind:value={ddnsWebhookToken} placeholder="保留 *** 表示不修改" autocomplete="off" disabled={ddnsBusy} />
      </div>
    </div>

    {#if ddnsErr}<p class="err">{ddnsErr}</p>{/if}
    {#if ddnsMsg}<p class="ok">{ddnsMsg}</p>{/if}
    <div class="btn-row">
      <button onclick={saveDdns} disabled={ddnsBusy}>{ddnsBusy ? '保存中…' : '保存 DDNS'}</button>
      <button type="button" class="ghost" onclick={runDdnsTest} disabled={ddnsBusy || !ddnsEnabled}>测试连通性</button>
    </div>
  </section>

  <section class="card">
    <div class="card-head">
      <div>
        <h2>事件 Webhook 推送</h2>
        <p class="sub">把租约绑定、地址池耗尽与地址冲突实时推送到 ZeroRack 或飞书/钉钉/企微网关。</p>
      </div>
      <button type="button" class="ghost" onclick={addHook} disabled={whBusy}>+ 添加订阅</button>
    </div>

    {#if hooks.length === 0}
      <p class="hint">尚未配置事件 Webhook。点击右上角“+ 添加订阅”。</p>
    {:else}
      {#each hooks as h, i (i)}
        <div class="hook-item">
          <div class="two">
            <input bind:value={h.url} placeholder="https://example.internal/webhook" spellcheck="false" aria-label="Webhook URL" />
            <input type="password" bind:value={h.secret} placeholder="HMAC 签名密钥（选填，*** 保持不变）" autocomplete="off" aria-label="HMAC Secret" />
          </div>
          <div class="ev-checks">
            <label class="chk"><input type="checkbox" bind:checked={h.enabled} /> 启用</label>
            {#each ALL_EVENTS as ev (ev.id)}
              <label class="chk">
                <input type="checkbox" checked={h.events.includes(ev.id)} onchange={() => toggleHookEvent(i, ev.id)} />
                {ev.label}
              </label>
            {/each}
          </div>
          <div class="btn-row">
            <button type="button" class="ghost small" onclick={() => runHookTest(h)} disabled={whBusy || !h.url.trim()}>测试推送</button>
            <button type="button" class="ghost small danger" onclick={() => removeHook(i)} disabled={whBusy}>删除</button>
          </div>
        </div>
      {/each}
    {/if}

    {#if whErr}<p class="err">{whErr}</p>{/if}
    {#if whMsg}<p class="ok">{whMsg}</p>{/if}
    <button onclick={saveWebhooks} disabled={whBusy}>{whBusy ? '保存中…' : '保存 Webhook'}</button>
  </section>

  <section class="card">
    <h2>配置备份与恢复</h2>
    <p class="sub">导出完整 JSON 配置（作用域、静态保留、DHCPv6、DDNS、Webhook），或校验后整份导入恢复。</p>
    <div class="btn-row">
      <button type="button" class="ghost" onclick={downloadConfig}>导出 lessor-config.json</button>
    </div>
    <label for="cfg-file">导入 JSON 配置文件（或直接粘贴）</label>
    <input id="cfg-file" type="file" accept=".json,application/json" onchange={onConfigFile} />
    <textarea rows="4" bind:value={cfgText} spellcheck="false" placeholder="粘贴 lessor-config.json 内容…"></textarea>
    {#if cfgErr}<p class="err">{cfgErr}</p>{/if}
    {#if cfgMsg}<p class="ok">{cfgMsg}</p>{/if}
    <button onclick={runConfigImport} disabled={cfgBusy || !cfgText.trim()}>
      {cfgBusy ? '导入中…' : '校验并导入配置'}
    </button>
  </section>
</div>

<style>
  .settings-grid { display: flex; flex-direction: column; gap: 16px; max-width: 780px; }
  .card { padding: 18px 20px; background: var(--panel); border: 1px solid var(--line); border-radius: var(--radius); }
  .card-head { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; }
  h2 { margin: 0 0 6px; font-size: 16px; }
  .sub, .hint { color: var(--muted); font-size: 13px; line-height: 1.55; }
  .sub { margin: 0 0 14px; }
  label { display: block; margin: 12px 0 4px; color: var(--muted); font-size: 12px; }
  .chk { display: inline-flex; align-items: center; gap: 6px; margin: 6px 12px 6px 0; color: var(--ink); font-size: 13px; }
  .chk input { width: auto; }
  .two { display: grid; grid-template-columns: 1fr 1fr; gap: 10px; }
  select, input, textarea { box-sizing: border-box; width: 100%; padding: 7px 10px; font: inherit; font-size: 13px; color: var(--ink); background: var(--bg); border: 1px solid var(--line); border-radius: 5px; }
  textarea { margin-top: 8px; font-family: var(--mono); font-size: 12px; }
  button { margin-top: 10px; padding: 7px 12px; font: inherit; font-size: 13px; color: #fff; background: var(--accent); border: 1px solid var(--accent); border-radius: 5px; cursor: pointer; }
  button.ghost { color: var(--ink); background: var(--bg); border-color: var(--line); }
  button.small { padding: 4px 8px; font-size: 12px; margin-top: 4px; }
  button.danger { color: var(--danger); border-color: var(--danger); }
  button:disabled { opacity: .55; cursor: default; }
  .btn-row { display: flex; gap: 8px; flex-wrap: wrap; }
  .hook-item { padding: 10px; margin-bottom: 10px; background: var(--bg); border: 1px solid var(--line); border-radius: 5px; }
  .ev-checks { display: flex; flex-wrap: wrap; margin-top: 4px; }
  .err { color: var(--danger); font-size: 13px; margin: 8px 0 0; }
  .ok { color: var(--ok); font-size: 13px; margin: 8px 0 0; }
</style>
