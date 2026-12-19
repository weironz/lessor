// 后端接口。开发时由 Vite 转发到本地的 lessord，
// 打包后前端由 lessord 自己提供，同源，不需要配置地址。

const TOKEN_STORAGE_KEY = 'lessor_api_token'
let cachedToken = null
let unauthorizedHandler = null

export function getAuthToken() {
  if (cachedToken !== null) return cachedToken
  try {
    cachedToken = sessionStorage.getItem(TOKEN_STORAGE_KEY) ?? ''
  } catch {
    cachedToken = ''
  }
  return cachedToken
}

export function setAuthToken(token) {
  cachedToken = (token ?? '').trim()
  try {
    if (cachedToken) sessionStorage.setItem(TOKEN_STORAGE_KEY, cachedToken)
    else sessionStorage.removeItem(TOKEN_STORAGE_KEY)
  } catch {
    // 隐私模式或受限环境仅保留在内存
  }
}

export function clearAuthToken() {
  setAuthToken('')
}

export function setUnauthorizedHandler(fn) {
  unauthorizedHandler = fn
}

async function json(path, init) {
  const headers = { ...(init?.headers ?? {}) }
  if (init?.body !== undefined && !('content-type' in headers) && !('Content-Type' in headers)) {
    headers['content-type'] = 'application/json'
  }
  const token = getAuthToken()
  if (token && !('authorization' in headers) && !('Authorization' in headers)) {
    headers.authorization = `Bearer ${token}`
  }
  const res = await fetch(path, {
    ...init,
    headers,
  })
  if (!res.ok) {
    if (res.status === 401) {
      unauthorizedHandler?.()
    }
    let detail = ''
    const text = await res.text().catch(() => '')
    if (text) {
      try {
        const body = JSON.parse(text)
        detail = body?.error ?? ''
      } catch {
        detail = text.trim()
      }
    }
    throw new Error(detail || `${res.status} ${res.statusText}`)
  }
  return res.status === 204 ? null : res.json()
}

export const getState = () => json('/api/state')
export const getLeases = () => json('/api/leases')
export const getInterfaces = () => json('/api/interfaces')

export const getLogs = ({ mac, scopeId, limit } = {}) => {
  const query = new URLSearchParams()
  if (mac) query.set('mac', mac)
  if (scopeId !== undefined && scopeId !== null) query.set('scopeId', scopeId)
  if (limit !== undefined && limit !== null) query.set('limit', limit)
  const suffix = query.size ? `?${query}` : ''
  return json(`/api/logs${suffix}`)
}

export const getAudit = ({ role, method, path, limit } = {}) => {
  const query = new URLSearchParams()
  if (role) query.set('role', role)
  if (method) query.set('method', method)
  if (path) query.set('path', path)
  if (limit !== undefined && limit !== null) query.set('limit', limit)
  const suffix = query.size ? `?${query}` : ''
  return json(`/api/audit${suffix}`)
}

export const revokeLease = (scopeId, ip) =>
  json(`/api/leases/${scopeId}/${ip}`, { method: 'DELETE' })

export const clearLeases = ({ scopeId, offlineOnly = false } = {}) => {
  const query = new URLSearchParams()
  if (scopeId !== undefined && scopeId !== null) query.set('scopeId', scopeId)
  if (offlineOnly) query.set('offlineOnly', 'true')
  const suffix = query.size ? `?${query}` : ''
  return json(`/api/leases${suffix}`, { method: 'DELETE' })
}

export const probeLeases = ({ scopeId, timeoutMs } = {}) => {
  const body = {}
  if (scopeId !== undefined && scopeId !== null) body.scopeId = scopeId
  if (timeoutMs !== undefined && timeoutMs !== null) body.timeoutMs = timeoutMs
  return json('/api/leases/probe', { method: 'POST', body: JSON.stringify(body) })
}

export const createScope = (body) =>
  json('/api/scopes', { method: 'POST', body: JSON.stringify(body) })

export const patchScope = (id, body) =>
  json(`/api/scopes/${id}`, { method: 'PATCH', body: JSON.stringify(body) })

export const deleteScope = (id) => json(`/api/scopes/${id}`, { method: 'DELETE' })

export const getReservations = (id) => json(`/api/scopes/${id}/reservations`)

export const addReservation = (id, body) =>
  json(`/api/scopes/${id}/reservations`, { method: 'POST', body: JSON.stringify(body) })

export const patchReservation = (id, client, body) =>
  json(`/api/scopes/${id}/reservations/${encodeURIComponent(client)}`, {
    method: 'PATCH',
    body: JSON.stringify(body),
  })

export const deleteReservation = (id, client) =>
  json(`/api/scopes/${id}/reservations/${encodeURIComponent(client)}`, { method: 'DELETE' })

// 作用域发现不接受浏览器传入的本机地址：服务端从作用域绑定的监听器取得
// 目标，避免“DHCP 在 A 网卡、扫描却跑到 B 网卡”的错配。
export const discoverScope = (id, { sweep = true, waitMs = 1000 } = {}) =>
  json(`/api/v1/scopes/${id}/discover`, {
    method: 'POST',
    body: JSON.stringify({ sweep, waitMs }),
  })

// 聚合读取所有已扫描作用域的缓存；这是纯 GET，不会触发任何网络探测。
export const getDevices = ({ kind, scopeId } = {}) => {
  const query = new URLSearchParams()
  if (kind) query.set('kind', kind)
  if (scopeId !== undefined && scopeId !== null) query.set('scopeId', scopeId)
  const suffix = query.size ? `?${query}` : ''
  return json(`/api/v1/devices${suffix}`)
}

export const patchSettings = (body) =>
  json('/api/settings', { method: 'PATCH', body: JSON.stringify(body) })

export const testDdns = (body) =>
  json('/api/ddns/test', {
    method: 'POST',
    body: body ? JSON.stringify(body) : undefined,
  })

export const testWebhook = (body) =>
  json('/api/webhooks/test', { method: 'POST', body: JSON.stringify(body) })

export const getScopes6 = () => json('/api/v6/scopes')
export const createScope6 = (body) =>
  json('/api/v6/scopes', { method: 'POST', body: JSON.stringify(body) })
export const deleteScope6 = (id) => json(`/api/v6/scopes/${id}`, { method: 'DELETE' })
export const getLeases6 = () => json('/api/v6/leases')

export const importReservationsCsv = (id, body) =>
  json(`/api/scopes/${id}/reservations/import`, {
    method: 'POST',
    body: JSON.stringify(body),
  })

async function downloadText(path) {
  const headers = {}
  const token = getAuthToken()
  if (token) headers.authorization = `Bearer ${token}`
  const res = await fetch(path, { headers })
  if (!res.ok) {
    if (res.status === 401) unauthorizedHandler?.()
    throw new Error(`${res.status} ${res.statusText}`)
  }
  return res.text()
}

export const exportReservationsCsv = (id) =>
  downloadText(`/api/scopes/${id}/reservations.csv`)

export const exportConfigJson = () => downloadText('/api/config/export')

export const importConfigJson = (cfg) =>
  json('/api/config/import', { method: 'POST', body: JSON.stringify(cfg) })

/// 连事件流。断开后自动重连 —— 服务重启不该让界面变成死的。
export function connectEvents({ onEvent, onStatus }) {
  let ws = null
  let timer = null
  let closed = false

  const open = () => {
    if (closed) return
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
    const tok = getAuthToken()
    const qs = tok ? `?token=${encodeURIComponent(tok)}` : ''
    ws = new WebSocket(`${proto}//${location.host}/api/events${qs}`)

    ws.onopen = () => onStatus('online')
    ws.onmessage = (e) => {
      try {
        onEvent(JSON.parse(e.data))
      } catch {
        // 收到非 JSON 就跳过，不该让整个连接挂掉
      }
    }
    ws.onclose = () => {
      if (closed) return
      onStatus('offline')
      timer = setTimeout(open, 2000)
    }
    ws.onerror = () => ws?.close()
  }

  open()
  return () => {
    closed = true
    clearTimeout(timer)
    ws?.close()
  }
}

export function fmtDuration(secs) {
  if (secs < 0) return '已过期'
  if (secs < 60) return `${secs} 秒`
  if (secs < 3600) return `${Math.floor(secs / 60)} 分`
  if (secs < 86400) return `${Math.floor(secs / 3600)} 时`
  return `${Math.floor(secs / 86400)} 天`
}

export function fmtAgo(unix, nowSec = Math.floor(Date.now() / 1000)) {
  if (!unix) return '—'
  const diff = Math.max(0, nowSec - unix)
  if (diff < 10) return '刚刚'
  if (diff < 60) return `${diff} 秒前`
  if (diff < 3600) return `${Math.floor(diff / 60)} 分钟前`
  if (diff < 86400) return `${Math.floor(diff / 3600)} 小时前`
  return `${Math.floor(diff / 86400)} 天前`
}

export function fmtClock(unix) {
  return new Date(unix * 1000).toLocaleTimeString('zh-CN', { hour12: false })
}

export function fmtTime(unix) {
  if (!unix) return '—'
  return new Date(unix * 1000).toLocaleString('zh-CN', { hour12: false })
}

export const LINK_LABEL = { up: '已连接', down: '未插线' }

function parseIpv4(ip) {
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(ip?.trim() ?? '')
  if (!m) return null
  const parts = m.slice(1).map(Number)
  if (parts.some((n) => n > 255)) return null
  return (((parts[0] << 24) | (parts[1] << 16) | (parts[2] << 8) | parts[3]) >>> 0)
}

function formatIpv4(num) {
  return `${(num >>> 24) & 255}.${(num >>> 16) & 255}.${(num >>> 8) & 255}.${num & 255}`
}

/**
 * 按真实子网边界推荐一段避开服务端地址的默认地址池。
 * 仅对 /24–/30 推荐；更大的网段（</24）和点对点（/31–/32）返回 null 由用户显式填写。
 */
export function suggestPool(addr, prefix, prevStart = '', prevEnd = '') {
  const ip = parseIpv4(addr)
  if (ip === null || !Number.isInteger(prefix) || prefix < 24 || prefix > 30) return null
  const mask = (0xffffffff << (32 - prefix)) >>> 0
  const net = (ip & mask) >>> 0
  const bcast = (net | (~mask >>> 0)) >>> 0
  const firstHost = net + 1
  const lastHost = bcast - 1
  if (firstHost > lastHost) return null

  if (prefix === 24) {
    const ps = parseIpv4(prevStart)
    const pe = parseIpv4(prevEnd)
    if (ps !== null && pe !== null) {
      const prevS = ps & 255
      const prevE = pe & 255
      const start = net + prevS
      const end = net + prevE
      if (start >= firstHost && end <= lastHost && start <= end && (ip < start || ip > end)) {
        return { start: formatIpv4(start), end: formatIpv4(end) }
      }
    }
    const host = ip & 255
    const range = [
      [2, 99],
      [101, 199],
      [200, 254],
    ].find(([s, e]) => host < s || host > e)
    return range ? { start: formatIpv4(net + range[0]), end: formatIpv4(net + range[1]) } : null
  }

  // /25–/30：在避开服务端地址的左右两个合法主机区间里取更宽的一段
  const candidates = []
  if (ip > firstHost) candidates.push([firstHost, ip - 1])
  if (ip < lastHost) candidates.push([ip + 1, lastHost])
  if (candidates.length === 0) return null
  candidates.sort((a, b) => b[1] - b[0] - (a[1] - a[0]))
  const [start, end] = candidates[0]
  return { start: formatIpv4(start), end: formatIpv4(end) }
}
