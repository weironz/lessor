export const RESERVATION_IDENTIFIERS = [
  {
    id: 'client-id',
    label: 'Option 61 (client-id)',
    short: 'Opt61',
  },
  {
    id: 'hw-address',
    label: 'MAC 地址 (hw-address)',
    short: 'MAC',
  },
  {
    id: 'circuit-id',
    label: 'Option 82 端口 (circuit-id)',
    short: 'Opt82 端口',
  },
  {
    id: 'remote-id',
    label: 'Option 82 交换机 (remote-id)',
    short: 'Opt82 交换机',
  },
]

export const DEFAULT_RESERVATION_IDENTIFIERS = [
  'client-id',
  'hw-address',
  'circuit-id',
  'remote-id',
]

const VALID_IDENTIFIER_SET = new Set(RESERVATION_IDENTIFIERS.map((item) => item.id))

export const CUSTOM_OPTION_KINDS = [
  { id: 'string', label: 'string（文本）', placeholder: '例如 corp-pxe-profile' },
  { id: 'hex', label: 'hex（十六进制）', placeholder: '例如 01020a0b' },
  { id: 'ip', label: 'ip（单个 IPv4）', placeholder: '例如 192.168.88.10' },
  { id: 'ips', label: 'ips（多个 IPv4）', placeholder: '例如 192.168.88.10,192.168.88.11' },
  { id: 'u8', label: 'u8（0–255）', placeholder: '例如 1' },
  { id: 'u16', label: 'u16（0–65535）', placeholder: '例如 1500' },
  { id: 'u32', label: 'u32（32位无符号）', placeholder: '例如 3600' },
]

const VALID_KIND_SET = new Set(CUSTOM_OPTION_KINDS.map((item) => item.id))

export function isValidIpv4(value) {
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(value?.trim() ?? '')
  if (!m) return false
  return m.slice(1).every((part) => {
    const n = Number(part)
    return n >= 0 && n <= 255 && String(n) === part
  })
}

export function createAdvancedDraft(scope = null) {
  const ids =
    Array.isArray(scope?.reservationIdentifiers) && scope.reservationIdentifiers.length > 0
      ? scope.reservationIdentifiers.filter((id) => VALID_IDENTIFIER_SET.has(id))
      : [...DEFAULT_RESERVATION_IDENTIFIERS]

  return {
    reservationIdentifiers: ids.length > 0 ? ids : [...DEFAULT_RESERVATION_IDENTIFIERS],
    ntpServersText: (scope?.ntpServers ?? []).join(', '),
    domainSearchText: (scope?.domainSearch ?? []).join(', '),
    staticRoutes: (scope?.staticRoutes ?? []).map((r) => ({
      destination: r.destination ?? '',
      prefix: String(r.prefix ?? 24),
      gateway: r.gateway ?? '',
    })),
    customOptions: (scope?.customOptions ?? []).map((o) => ({
      code: String(o.code ?? ''),
      kind: VALID_KIND_SET.has(o.kind) ? o.kind : 'string',
      value: o.value ?? '',
    })),
  }
}

export function buildAdvancedPayload(draft) {
  const reservationIdentifiers = (draft.reservationIdentifiers ?? []).filter((id) =>
    VALID_IDENTIFIER_SET.has(id),
  )
  if (reservationIdentifiers.length === 0) {
    return { ok: false, error: '至少需要勾选一种静态保留匹配标识' }
  }

  const ntpServers = (draft.ntpServersText ?? '')
    .split(/[\s,;，；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
  for (const ip of ntpServers) {
    if (!isValidIpv4(ip)) {
      return { ok: false, error: `NTP 服务器地址无效：${ip}` }
    }
  }

  const domainSearch = (draft.domainSearchText ?? '')
    .split(/[\s,;，；]+/)
    .map((s) => s.trim())
    .filter(Boolean)

  const staticRoutes = []
  for (const row of draft.staticRoutes ?? []) {
    const rawDest = (row.destination ?? '').trim()
    const rawPrefix = String(row.prefix ?? '').trim()
    const gateway = (row.gateway ?? '').trim()
    if (!rawDest && !gateway) continue

    let destination = rawDest
    let prefixText = rawPrefix
    if (rawDest.includes('/')) {
      const [addr, cidrPrefix] = rawDest.split('/')
      destination = addr.trim()
      if (cidrPrefix?.trim()) prefixText = cidrPrefix.trim()
    }
    const prefix = Number(prefixText)
    if (!isValidIpv4(destination) || !Number.isInteger(prefix) || prefix < 0 || prefix > 32) {
      return { ok: false, error: `静态路由目标网段无效：${rawDest || '（空）'}/${prefixText || '（空）'}` }
    }
    if (!isValidIpv4(gateway)) {
      return { ok: false, error: `静态路由网关无效：${gateway || '（空）'}` }
    }
    staticRoutes.push({ destination, prefix, gateway })
  }

  const customOptions = []
  for (const row of draft.customOptions ?? []) {
    const codeText = String(row.code ?? '').trim()
    const kind = row.kind ?? 'string'
    const value = String(row.value ?? '').trim()
    if (!codeText && !value) continue

    const code = Number(codeText)
    if (!Number.isInteger(code) || code < 1 || code > 254) {
      return { ok: false, error: `自定义 Option 编号必须在 1–254 之间（当前：${codeText || '空'}）` }
    }
    if (!VALID_KIND_SET.has(kind)) {
      return { ok: false, error: `自定义 Option 类型无效：${kind}` }
    }
    if (!value) {
      return { ok: false, error: `自定义 Option ${code} 的值不能为空` }
    }
    customOptions.push({ code, kind, value })
  }

  return {
    ok: true,
    payload: {
      reservationIdentifiers,
      ntpServers,
      domainSearch,
      staticRoutes,
      customOptions,
    },
  }
}

export function scopeAdvancedBadges(scope) {
  if (!scope) return []
  const badges = []
  const ids = scope.reservationIdentifiers ?? []
  const opt82Ids = ids.filter((id) => id === 'circuit-id' || id === 'remote-id')
  if (opt82Ids.length > 0) {
    badges.push({
      label: 'Option 82 端口绑定',
      tone: 'accent',
      title: `保留匹配顺序：${ids.join(' → ')}`,
    })
  }
  if (scope.ntpServers?.length) {
    badges.push({
      label: scope.ntpServers.length === 1 ? `NTP ${scope.ntpServers[0]}` : `NTP ×${scope.ntpServers.length}`,
      tone: '',
      title: `Option 42 NTP：${scope.ntpServers.join(', ')}`,
    })
  }
  if (scope.domainSearch?.length) {
    badges.push({
      label:
        scope.domainSearch.length === 1
          ? `搜索域 ${scope.domainSearch[0]}`
          : `搜索域 ×${scope.domainSearch.length}`,
      tone: '',
      title: `Option 119 DNS 搜索域：${scope.domainSearch.join(', ')}`,
    })
  }
  if (scope.staticRoutes?.length) {
    badges.push({
      label: `静态路由 ×${scope.staticRoutes.length}`,
      tone: '',
      title: scope.staticRoutes
        .map((r) => `${r.destination}/${r.prefix} via ${r.gateway}`)
        .join('\n'),
    })
  }
  if (scope.customOptions?.length) {
    badges.push({
      label: `自定义 Opt ×${scope.customOptions.length}`,
      tone: '',
      title: scope.customOptions.map((o) => `Opt ${o.code} (${o.kind}): ${o.value}`).join('\n'),
    })
  }
  return badges
}

export function classifyReservationClient(client) {
  const value = (client ?? '').trim()
  if (value.startsWith('circuit:')) {
    return { kind: 'circuit', badge: 'Opt82 端口', display: value.slice('circuit:'.length), tone: 'accent' }
  }
  if (value.startsWith('remote:')) {
    return { kind: 'remote', badge: 'Opt82 交换机', display: value.slice('remote:'.length), tone: 'accent' }
  }
  if (value.startsWith('opt61:')) {
    return { kind: 'opt61', badge: 'Opt61', display: value.slice('opt61:'.length), tone: '' }
  }
  if (value.startsWith('id:')) {
    return { kind: 'opt61', badge: 'Opt61', display: value.slice('id:'.length), tone: '' }
  }
  return { kind: 'mac', badge: 'MAC', display: value, tone: '' }
}

export function formatReservationClient(kind, rawInput) {
  const trimmed = (rawInput ?? '').trim()
  if (!trimmed) return ''
  if (
    trimmed.startsWith('circuit:') ||
    trimmed.startsWith('remote:') ||
    trimmed.startsWith('id:') ||
    trimmed.startsWith('opt61:')
  ) {
    return trimmed
  }
  if (kind === 'circuit') return `circuit:${trimmed}`
  if (kind === 'remote') return `remote:${trimmed}`
  if (kind === 'opt61') return `id:${trimmed}`
  return trimmed
}
