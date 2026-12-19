<script>
  import { CUSTOM_OPTION_KINDS, RESERVATION_IDENTIFIERS } from './dhcpOptions.js'

  let { draft = $bindable(), open = false } = $props()

  function toggleIdentifier(id) {
    const current = draft.reservationIdentifiers ?? []
    if (current.includes(id)) {
      draft.reservationIdentifiers = current.filter((item) => item !== id)
    } else {
      draft.reservationIdentifiers = [...current, id]
    }
  }

  function moveIdentifier(id, delta) {
    const current = [...(draft.reservationIdentifiers ?? [])]
    const idx = current.indexOf(id)
    const nextIdx = idx + delta
    if (idx < 0 || nextIdx < 0 || nextIdx >= current.length) return
    const [item] = current.splice(idx, 1)
    current.splice(nextIdx, 0, item)
    draft.reservationIdentifiers = current
  }

  function addStaticRoute() {
    draft.staticRoutes = [
      ...(draft.staticRoutes ?? []),
      { destination: '', prefix: '24', gateway: '' },
    ]
  }

  function removeStaticRoute(index) {
    draft.staticRoutes = (draft.staticRoutes ?? []).filter((_, i) => i !== index)
  }

  function addCustomOption() {
    draft.customOptions = [
      ...(draft.customOptions ?? []),
      { code: '', kind: 'string', value: '' },
    ]
  }

  function removeCustomOption(index) {
    draft.customOptions = (draft.customOptions ?? []).filter((_, i) => i !== index)
  }

  function kindPlaceholder(kind) {
    return CUSTOM_OPTION_KINDS.find((k) => k.id === kind)?.placeholder ?? '选项值'
  }
</script>

<details class="adv-dhcp" {open}>
  <summary>高级 DHCP 选项（NTP / 搜索域 / 静态路由 / 自定义 Option）</summary>
  <div class="adv-panel">
    <div class="section">
      <div class="sec-head">
        <span class="sec-title">静态保留匹配标识（按顺序匹配，支持 Option 82 端口绑定）</span>
      </div>
      <div class="id-checks">
        {#each RESERVATION_IDENTIFIERS as item (item.id)}
          {@const checked = (draft.reservationIdentifiers ?? []).includes(item.id)}
          <label class="chk">
            <input
              type="checkbox"
              {checked}
              onchange={() => toggleIdentifier(item.id)}
            />
            {item.label}
          </label>
        {/each}
      </div>
      {#if (draft.reservationIdentifiers ?? []).length > 0}
        <div class="order-bar">
          <span class="muted">匹配优先级：</span>
          {#each draft.reservationIdentifiers as id, idx (id)}
            <span class="order-chip">
              <span class="mono">{idx + 1}. {id}</span>
              {#if idx > 0}
                <button
                  type="button"
                  class="mini-btn"
                  title="提高优先级"
                  aria-label={`提高 ${id} 优先级`}
                  onclick={() => moveIdentifier(id, -1)}
                >↑</button>
              {/if}
              {#if idx < draft.reservationIdentifiers.length - 1}
                <button
                  type="button"
                  class="mini-btn"
                  title="降低优先级"
                  aria-label={`降低 ${id} 优先级`}
                  onclick={() => moveIdentifier(id, 1)}
                >↓</button>
              {/if}
            </span>
          {/each}
        </div>
      {/if}
    </div>

    <div class="two-col">
      <label>
        NTP 服务器（Option 42，逗号分隔）
        <input
          bind:value={draft.ntpServersText}
          placeholder="192.168.88.1, 192.168.88.2"
          spellcheck="false"
        />
      </label>
      <label>
        DNS 搜索域（Option 119，逗号分隔）
        <input
          bind:value={draft.domainSearchText}
          placeholder="corp.local, lab.internal"
          spellcheck="false"
        />
      </label>
    </div>

    <div class="section">
      <div class="sec-head">
        <span class="sec-title">无类静态路由（Option 121）</span>
        <button type="button" class="add-btn" onclick={addStaticRoute}>+ 添加路由</button>
      </div>
      {#if (draft.staticRoutes ?? []).length === 0}
        <p class="empty-note">未配置静态路由。点击右侧“+ 添加路由”，例如 10.10.0.0 / 16 via 192.168.88.254。</p>
      {:else}
        <div class="rows">
          {#each draft.staticRoutes as route, i (i)}
            <div class="route-row">
              <input
                bind:value={route.destination}
                placeholder="目标网段 10.10.0.0"
                aria-label={`静态路由 ${i + 1} 目标网段`}
                spellcheck="false"
              />
              <span class="sep">/</span>
              <input
                class="prefix-in"
                bind:value={route.prefix}
                placeholder="16"
                inputmode="numeric"
                aria-label={`静态路由 ${i + 1} 前缀长度`}
                spellcheck="false"
              />
              <span class="sep">via</span>
              <input
                bind:value={route.gateway}
                placeholder="网关 192.168.88.254"
                aria-label={`静态路由 ${i + 1} 网关`}
                spellcheck="false"
              />
              <button
                type="button"
                class="rm-btn"
                aria-label={`删除静态路由 ${i + 1}`}
                onclick={() => removeStaticRoute(i)}
              >删</button>
            </div>
          {/each}
        </div>
      {/if}
    </div>

    <div class="section">
      <div class="sec-head">
        <span class="sec-title">自定义 DHCP Option</span>
        <button type="button" class="add-btn" onclick={addCustomOption}>+ 添加 Option</button>
      </div>
      {#if (draft.customOptions ?? []).length === 0}
        <p class="empty-note">可下发任意非保留 DHCPv4 Option（如 Option 224 字符串或 Option 43 十六进制）。</p>
      {:else}
        <div class="rows">
          {#each draft.customOptions as opt, i (i)}
            <div class="opt-row">
              <input
                class="code-in"
                bind:value={opt.code}
                placeholder="编号"
                inputmode="numeric"
                aria-label={`自定义 Option ${i + 1} 编号`}
                spellcheck="false"
              />
              <select
                bind:value={opt.kind}
                aria-label={`自定义 Option ${i + 1} 类型`}
              >
                {#each CUSTOM_OPTION_KINDS as kind (kind.id)}
                  <option value={kind.id}>{kind.label}</option>
                {/each}
              </select>
              <input
                bind:value={opt.value}
                placeholder={kindPlaceholder(opt.kind)}
                aria-label={`自定义 Option ${i + 1} 值`}
                spellcheck="false"
              />
              <button
                type="button"
                class="rm-btn"
                aria-label={`删除自定义 Option ${i + 1}`}
                onclick={() => removeCustomOption(i)}
              >删</button>
            </div>
          {/each}
        </div>
      {/if}
    </div>
  </div>
</details>

<style>
  .adv-dhcp {
    margin: 6px 0 12px;
  }
  .adv-dhcp summary {
    font-size: 12px;
    color: var(--muted);
    cursor: pointer;
    user-select: none;
  }
  .adv-dhcp summary:hover {
    color: var(--ink);
  }
  .adv-panel {
    margin-top: 8px;
    padding: 10px;
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: 5px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .section {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .sec-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .sec-title {
    font-size: 12px;
    color: var(--muted);
  }
  .id-checks {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 12px;
  }
  .chk {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    margin: 0;
    font-size: 12px;
    color: var(--ink);
    cursor: pointer;
  }
  .chk input {
    width: auto;
    margin: 0;
  }
  .order-bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 5px;
    font-size: 11px;
  }
  .order-chip {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    padding: 1px 6px;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 4px;
    color: var(--ink-2);
  }
  .mini-btn {
    padding: 0 3px;
    font-size: 10px;
    line-height: 1.2;
    color: var(--muted);
    background: transparent;
    border: 0;
    cursor: pointer;
    width: auto;
  }
  .mini-btn:hover {
    color: var(--accent);
  }
  .two-col {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 8px;
  }
  label {
    display: block;
    margin: 0;
    font-size: 12px;
    color: var(--muted);
  }
  input,
  select {
    width: 100%;
    box-sizing: border-box;
    margin-top: 3px;
    padding: 5px 7px;
    font: inherit;
    font-size: 12px;
    color: var(--ink);
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 4px;
  }
  .rows {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .route-row {
    display: grid;
    grid-template-columns: minmax(0, 1.2fr) auto 52px auto minmax(0, 1.2fr) auto;
    align-items: center;
    gap: 5px;
  }
  .opt-row {
    display: grid;
    grid-template-columns: 60px 132px minmax(0, 1fr) auto;
    align-items: center;
    gap: 5px;
  }
  .route-row input,
  .opt-row input,
  .opt-row select {
    margin-top: 0;
  }
  .sep {
    font-size: 11.5px;
    color: var(--muted);
    font-family: var(--mono);
  }
  .add-btn,
  .rm-btn {
    width: auto;
    padding: 2px 7px;
    font: inherit;
    font-size: 11.5px;
    color: var(--ink);
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 4px;
    cursor: pointer;
  }
  .add-btn:hover {
    border-color: var(--accent);
    color: var(--accent);
  }
  .rm-btn {
    color: var(--danger);
  }
  .rm-btn:hover {
    border-color: var(--danger);
    color: var(--danger);
  }
  .empty-note {
    margin: 0;
    font-size: 11.5px;
    color: var(--muted);
  }
</style>
