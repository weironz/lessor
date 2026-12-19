<script>
  // 静态保留：把某个客户端钉死到固定地址，并支持单机级网络引导覆盖。
  import {
    addReservation,
    deleteReservation,
    exportReservationsCsv,
    getReservations,
    importReservationsCsv,
    patchReservation,
  } from './api.js'
  import {
    DEFAULT_RESERVATION_IDENTIFIERS,
    classifyReservationClient,
    formatReservationClient,
  } from './dhcpOptions.js'

  let { scope, onchange } = $props()

  let items = $state([])
  let loaded = $state(false)
  let loading = $state(false)
  let listSeq = 0
  let clientKind = $state('mac')
  let client = $state('')
  let ip = $state('')
  let hostname = $state('')
  let bootMode = $state('inherit')
  let bootHttpUrl = $state('')
  let busy = $state(false)
  let err = $state(null)
  let csvOpen = $state(false)
  let csvText = $state('')
  let csvReplace = $state(false)
  let csvMsg = $state(null)

  const CLIENT_PLACEHOLDER = {
    mac: 'MAC，如 ac:1f:6b:8e:00:99',
    circuit: '交换机端口 Circuit-ID，如 Ethernet1/17 或 0x010203',
    remote: '交换机 Remote-ID，如 sw-rack01 或 0x001122334455',
    opt61: 'Option 61 十六进制，如 01ac1f6b8e0099',
  }

  const missingOpt82Id = $derived.by(() => {
    const ids = scope?.reservationIdentifiers ?? DEFAULT_RESERVATION_IDENTIFIERS
    if (clientKind === 'circuit' && !ids.includes('circuit-id')) return 'circuit-id'
    if (clientKind === 'remote' && !ids.includes('remote-id')) return 'remote-id'
    return null
  })

  function bootOverrideLabel(boot) {
    if (!boot) return null
    const target = boot.httpUrl ?? boot.ipxeUrl ?? boot.filename ?? boot.nextServer ?? boot.serverName
    if (boot.disabled) {
      return {
        label: '禁网启',
        warn: true,
        title: target
          ? `已显式禁用网启选项下发（恢复后保留：${target}）`
          : '已显式禁用网启选项下发',
      }
    }
    if (!target) return null
    return {
      label: boot.httpUrl ? '自定义URL' : '自定义引导',
      warn: false,
      title: target,
    }
  }

  async function refreshList() {
    const seq = ++listSeq
    loading = true
    try {
      const next = await getReservations(scope.id)
      if (seq !== listSeq) return
      items = next
      loaded = true
      err = null
    } catch (e) {
      if (seq === listSeq) err = e.message
    } finally {
      if (seq === listSeq) loading = false
    }
  }

  $effect(() => {
    void scope.id
    void scope.reservations
    void refreshList()
  })

  async function add(e) {
    e.preventDefault()
    busy = true
    err = null
    try {
      const formattedClient = formatReservationClient(clientKind, client)
      const body = {
        client: formattedClient,
        ip: ip.trim(),
        hostname: hostname.trim(),
      }
      if (bootMode === 'disabled') {
        body.boot = { disabled: true }
      } else if (bootMode === 'httpUrl' && bootHttpUrl.trim()) {
        body.boot = { httpUrl: bootHttpUrl.trim() }
      }
      await addReservation(scope.id, body)
      client = ''
      ip = ''
      hostname = ''
      bootMode = 'inherit'
      bootHttpUrl = ''
      await refreshList()
      onchange?.()
    } catch (e2) {
      err = e2.message
    } finally {
      busy = false
    }
  }

  async function toggleBoot(item) {
    busy = true
    err = null
    try {
      const prev = item.boot ?? {}
      const nextDisabled = !prev.disabled
      // 仅翻转 disabled 标志，保留原先配置好的 httpUrl / ipxeUrl / filename 等单机覆写字段
      const candidate = { ...prev, disabled: nextDisabled }
      const hasOther = Boolean(
        candidate.httpUrl ||
          candidate.ipxeUrl ||
          candidate.filename ||
          candidate.nextServer ||
          candidate.serverName,
      )
      const nextBoot = nextDisabled || hasOther ? candidate : null
      await patchReservation(scope.id, item.client, { boot: nextBoot })
      await refreshList()
      onchange?.()
    } catch (e2) {
      err = e2.message
    } finally {
      busy = false
    }
  }

  async function remove(target = formatReservationClient(clientKind, client)) {
    if (!target) return
    busy = true
    err = null
    try {
      await deleteReservation(scope.id, target)
      if (target === formatReservationClient(clientKind, client)) client = ''
      await refreshList()
      onchange?.()
    } catch (e2) {
      err = e2.message
    } finally {
      busy = false
    }
  }

  async function downloadCsv() {
    err = null
    try {
      const text = await exportReservationsCsv(scope.id)
      const blob = new Blob([text], { type: 'text/csv;charset=utf-8' })
      const url = URL.createObjectURL(blob)
      const a = document.createElement('a')
      a.href = url
      a.download = `scope-${scope.id}-reservations.csv`
      a.click()
      URL.revokeObjectURL(url)
    } catch (e2) {
      err = e2.message
    }
  }

  function onCsvFile(e) {
    const file = e.target.files?.[0]
    if (!file) return
    file.text().then((t) => {
      csvText = t
      csvMsg = null
    })
  }

  async function runCsvImport(dryRun) {
    if (!csvText.trim()) return
    busy = true
    err = null
    csvMsg = null
    try {
      const res = await importReservationsCsv(scope.id, {
        csv: csvText,
        replace: csvReplace,
        dryRun,
      })
      csvMsg = dryRun
        ? `校验通过：共 ${res.imported} 条可导入`
        : `已导入 ${res.imported} 条保留${res.replaced ? '（已覆盖原列表）' : ''}`
      if (!dryRun) {
        csvText = ''
        await refreshList()
        onchange?.()
      }
    } catch (e2) {
      err = e2.message
    } finally {
      busy = false
    }
  }
</script>

<div class="box">
  <div class="box-head">
    <p class="cnt">已有 {loaded ? items.length : scope.reservations} 条保留</p>
    <div class="csv-acts">
      <button type="button" class="ghost small" onclick={() => (csvOpen = !csvOpen)}>
        {csvOpen ? '收起批量导入' : '批量导入 CSV'}
      </button>
      {#if (loaded ? items.length : scope.reservations) > 0}
        <button type="button" class="ghost small" onclick={downloadCsv}>导出 CSV</button>
      {/if}
    </div>
  </div>
  {#if csvOpen}
    <div class="csv-panel">
      <p class="hint">每行格式：<code>MAC / id: / circuit: / remote:,IP,主机名,自定义httpUrl,禁网启(true/false)</code>（后三列可选）。</p>
      <input type="file" accept=".csv,text/csv,text/plain" onchange={onCsvFile} />
      <textarea
        rows="4"
        bind:value={csvText}
        spellcheck="false"
        placeholder="00:11:22:33:44:01,10.2.40.11,b200-01&#10;circuit:Ethernet1/17,10.2.40.17,rack1-u17"
      ></textarea>
      <label class="chk">
        <input type="checkbox" bind:checked={csvReplace} />
        覆盖当前作用域已有全部保留（不勾则按 MAC 增量合并）
      </label>
      {#if csvMsg}<p class="ok-msg">{csvMsg}</p>{/if}
      <div class="row">
        <button type="button" class="ghost" disabled={busy || !csvText.trim()} onclick={() => runCsvImport(true)}>
          先校验（试跑）
        </button>
        <button type="button" disabled={busy || !csvText.trim()} onclick={() => runCsvImport(false)}>
          确认导入
        </button>
      </div>
    </div>
  {/if}
  {#if loading && !loaded}
    <p class="hint">加载保留列表中…</p>
  {:else if items.length > 0}
    <ul class="list">
      {#each items as item (`${item.client}-${item.ip}`)}
        {@const bootBadge = bootOverrideLabel(item.boot)}
        {@const cliMeta = classifyReservationClient(item.client)}
        <li>
          <span class="mono client-cell" title={item.client}>
            <span class="tag" class:accent={cliMeta.tone === 'accent'}>{cliMeta.badge}</span>
            {item.client}
          </span>
          <span class="mono">{item.ip}</span>
          <span class="host" title={bootBadge?.title ?? ''}>
            {item.hostname ?? '—'}
            {#if bootBadge}
              <span class="tag" class:warn={bootBadge.warn}>{bootBadge.label}</span>
            {/if}
          </span>
          <div class="item-acts">
            <button
              type="button"
              class="ghost small"
              disabled={busy}
              onclick={() => toggleBoot(item)}
              title={item.boot?.disabled
                ? '恢复网启（保留已配单机覆盖或继承作用域配置）'
                : '显式禁用该 MAC 网启选项下发（保留原自定义引导参数）'}
            >{item.boot?.disabled ? '恢复网启' : '禁网启'}</button>
            <button
              type="button"
              class="ghost small"
              disabled={busy}
              onclick={() => remove(item.client)}
            >删除</button>
          </div>
        </li>
      {/each}
    </ul>
  {/if}

  <form onsubmit={add}>
    <div class="row client-row">
      <select class="kind-sel" bind:value={clientKind} aria-label="匹配方式">
        <option value="mac">MAC 地址</option>
        <option value="circuit">Option 82 端口 (Circuit-ID)</option>
        <option value="remote">Option 82 交换机 (Remote-ID)</option>
        <option value="opt61">Option 61 (Client-ID)</option>
      </select>
      <input
        bind:value={client}
        spellcheck="false"
        placeholder={CLIENT_PLACEHOLDER[clientKind]}
        aria-label="客户端"
      />
    </div>
    {#if missingOpt82Id}
      <p class="opt82-warn">
        提示：当前作用域尚未在“编辑 → 高级 DHCP 选项”中勾选 <code>{missingOpt82Id}</code>，勾选后交换机端口绑定才会按 Option 82 命中。
      </p>
    {/if}
    <div class="row">
      <input bind:value={ip} spellcheck="false" placeholder="固定地址" aria-label="固定地址" />
      <input bind:value={hostname} spellcheck="false" placeholder="主机名（选填）" aria-label="主机名" />
    </div>
    <select bind:value={bootMode} aria-label="单机网启覆盖">
      <option value="inherit">单机网启：跟随作用域</option>
      <option value="disabled">单机网启：显式禁用（装完落盘后本地启动）</option>
      <option value="httpUrl">单机网启：覆写 httpUrl</option>
    </select>
    {#if bootMode === 'httpUrl'}
      <input bind:value={bootHttpUrl} spellcheck="false" placeholder="http://.../custom-boot.efi" aria-label="自定义 httpUrl" />
    {/if}
    {#if err}<p class="err">{err}</p>{/if}
    <div class="row">
      <button
        type="submit"
        disabled={busy || !client.trim() || !ip.trim() || (bootMode === 'httpUrl' && !bootHttpUrl.trim())}
      >添加</button>
      <button type="button" class="ghost" disabled={busy || !client.trim()} onclick={() => remove()}>
        按标识删除
      </button>
    </div>
    <p class="hint">
      支持裸 MAC、<code>id:&lt;hex&gt;</code>（Option 61）、<code>circuit:&lt;端口或0x十六进制&gt;</code>（Option 82 Circuit-ID）与 <code>remote:&lt;交换机或0x十六进制&gt;</code>（Option 82 Remote-ID）。静态保留 IP 可设在动态池外，动态分配会自动避开。
    </p>
  </form>
</div>

<style>
  .box {
    margin-top: 12px;
    padding-top: 12px;
    border-top: 1px dashed var(--line);
  }
  .cnt { margin: 0 0 8px; font-size: 12.5px; color: var(--muted); }
  .box-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    margin-bottom: 8px;
  }
  .box-head .cnt { margin: 0; }
  .csv-acts { display: flex; gap: 6px; }
  .csv-panel {
    margin-bottom: 12px;
    padding: 10px;
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: 5px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .csv-panel textarea {
    width: 100%;
    box-sizing: border-box;
    padding: 6px 8px;
    font-family: var(--mono);
    font-size: 11.5px;
    color: var(--ink);
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 4px;
  }
  .chk { display: flex; align-items: center; gap: 6px; font-size: 12px; color: var(--muted); }
  .ok-msg { margin: 0; font-size: 12px; color: var(--ok); }
  .list {
    list-style: none;
    margin: 0 0 10px;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .list li {
    display: grid;
    grid-template-columns: minmax(0, 1.3fr) auto minmax(0, 1fr) auto;
    align-items: center;
    gap: 8px;
    padding: 5px 8px;
    font-size: 12px;
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: 4px;
  }
  .list .mono {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .host {
    color: var(--muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .item-acts {
    display: flex;
    gap: 4px;
  }
  .tag {
    display: inline-block;
    margin-left: 4px;
    padding: 0 5px;
    border-radius: 3px;
    font-size: 10.5px;
    background: var(--panel-2);
    color: var(--ink);
  }
  .tag.warn {
    background: var(--warn-bg);
    color: var(--warn);
  }
  .tag.accent {
    background: var(--accent-bg);
    color: var(--accent);
  }
  .client-cell {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    min-width: 0;
  }
  .client-cell .tag {
    margin-left: 0;
    flex-shrink: 0;
  }
  .client-row .kind-sel {
    width: 195px;
    flex-shrink: 0;
  }
  .opt82-warn {
    margin: -2px 0 8px;
    padding: 6px 8px;
    font-size: 11.5px;
    color: var(--warn);
    background: var(--warn-bg);
    border: 1px solid var(--line);
    border-radius: 4px;
  }
  input,
  select {
    width: 100%;
    padding: 6px 9px;
    margin-bottom: 8px;
    font: inherit;
    font-size: 13px;
    color: var(--ink);
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: 4px;
  }
  .row { display: flex; gap: 8px; }
  .row input { margin-bottom: 8px; }
  button {
    font: inherit;
    font-size: 12.5px;
    padding: 6px 12px;
    color: #fff;
    background: var(--accent);
    border: 1px solid var(--accent);
    border-radius: 4px;
    cursor: pointer;
  }
  button.ghost { color: var(--muted); background: none; border-color: var(--line); }
  button.small { padding: 3px 8px; font-size: 11.5px; }
  button:disabled { opacity: .5; cursor: default; }
  .hint { margin: 8px 0 0; font-size: 11.5px; color: var(--muted); }
  .hint code { font-size: 11px; }
  .err { margin: 0 0 8px; font-size: 12.5px; color: var(--danger); }
</style>
