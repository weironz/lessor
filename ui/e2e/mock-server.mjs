import fs from 'node:fs'
import path from 'node:path'
import http from 'node:http'
import crypto from 'node:crypto'
import { execSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const UI_ROOT = path.resolve(__dirname, '..')
const DIST_DIR = path.join(UI_ROOT, 'dist')

const MIME_TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.mjs': 'application/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.ico': 'image/x-icon',
  '.woff2': 'font/woff2',
}

function ensureBuiltDist() {
  const indexHtml = path.join(DIST_DIR, 'index.html')
  if (!fs.existsSync(indexHtml)) {
    console.log('[lessor-e2e-mock] dist/ not found, building UI...')
    execSync('bun run build', { cwd: UI_ROOT, stdio: 'inherit' })
  }
}

function serveStatic(res, pathname) {
  const rel = pathname === '/' ? 'index.html' : pathname.replace(/^\/+/, '')
  const candidate = path.resolve(DIST_DIR, rel)
  const safeCandidate = candidate.startsWith(DIST_DIR) ? candidate : path.join(DIST_DIR, 'index.html')
  const filePath = fs.existsSync(safeCandidate) && fs.statSync(safeCandidate).isFile()
    ? safeCandidate
    : path.join(DIST_DIR, 'index.html')
  const ext = path.extname(filePath).toLowerCase()
  const contentType = MIME_TYPES[ext] || 'application/octet-stream'
  const data = fs.readFileSync(filePath)
  res.writeHead(200, { 'content-type': contentType, 'cache-control': 'no-store' })
  res.end(data)
}

const PORT = Number(process.env.LESSOR_MOCK_PORT || 18089)
const HOST = process.env.LESSOR_MOCK_HOST || '127.0.0.1'

const DEFAULT_ADMIN_TOKEN = 'e2e-admin-secret'
const DEFAULT_VIEWER_TOKEN = 'e2e-viewer-secret'

function nowSecs() {
  return Math.floor(Date.now() / 1000)
}

function ipv4ToInt(ip) {
  const parts = String(ip).trim().split('.').map(Number)
  if (parts.length !== 4 || parts.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) {
    return null
  }
  return (((parts[0] << 24) | (parts[1] << 16) | (parts[2] << 8) | parts[3]) >>> 0)
}

function intToIpv4(num) {
  return `${(num >>> 24) & 255}.${(num >>> 16) & 255}.${(num >>> 8) & 255}.${num & 255}`
}

function subnetOf(ip, prefix) {
  const n = ipv4ToInt(ip)
  if (n === null) return ip
  const mask = prefix === 0 ? 0 : (0xffffffff << (32 - prefix)) >>> 0
  return intToIpv4((n & mask) >>> 0)
}

function poolCapacity(start, end) {
  const s = ipv4ToInt(start)
  const e = ipv4ToInt(end)
  if (s === null || e === null || e < s) return 0
  return e - s + 1
}

function createInitialState(opts = {}) {
  const now = nowSecs()
  const emptyScopes = Boolean(opts.emptyScopes)

  const scopes = emptyScopes
    ? []
    : [
        {
          id: 1,
          name: 'rack-mgmt',
          enabled: true,
          subnet: '192.168.88.0',
          prefix: 24,
          capacity: 100,
          used: 2,
          reservations: 1,
          reservationIdentifiers: ['circuit-id', 'client-id', 'hw-address'],
          poolStart: '192.168.88.100',
          poolEnd: '192.168.88.199',
          router: '192.168.88.1',
          dns: ['192.168.88.53'],
          ntpServers: ['192.168.88.1'],
          domainSearch: ['rack.internal'],
          staticRoutes: [
            { destination: '10.20.0.0', prefix: 16, gateway: '192.168.88.254' },
          ],
          customOptions: [{ code: 224, kind: 'string', value: 'rack-default' }],
          leaseSecs: 86400,
          serverIp: '192.168.88.1',
          listenerPresent: true,
          viaRelay: false,
          boot: {
            httpUrl: 'http://192.168.88.1:8081/bootx64.efi',
          },
          bootPolicy: 'all',
        },
      ]

  const reservationsByScope = new Map()
  if (!emptyScopes) {
    reservationsByScope.set(1, [
      {
        client: 'ac:1f:6b:00:01:01',
        ip: '192.168.88.51',
        hostname: 'bmc-node-01',
        boot: null,
      },
    ])
  }

  const scopes6 = emptyScopes
    ? []
    : [
        {
          id: 1,
          name: 'rack-v6-init',
          prefix: 'fd00:88::',
          prefixLen: 64,
          pools: [{ start: 'fd00:88::100', end: 'fd00:88::1ff' }],
          dns: ['fd00:88::53'],
          bootfileUrl: 'http://[fd00:88::1]:8081/bootx64.efi',
          statelessOnly: false,
          used: 1,
        },
      ]

  const leases = emptyScopes
    ? []
    : [
        {
          scopeId: 1,
          ip: '192.168.88.101',
          mac: 'ac:1f:6b:11:22:33',
          client: { kind: 'mac', value: 'ac:1f:6b:11:22:33' },
          hostname: 'gpu-node-01',
          state: 'bound',
          lastSeen: now - 45,
          expiresAt: now + 86000,
          vendorClass: 'HTTPClient:Arch:00016:UNDI:003001',
          reachability: {
            online: true,
            isBmc: true,
            via: 'rmcp',
            port: 443,
            rttMs: 2,
            checkedAt: now - 5,
          },
        },
        {
          scopeId: 1,
          ip: '192.168.88.102',
          mac: '52:54:00:aa:bb:cc',
          client: { kind: 'mac', value: '52:54:00:aa:bb:cc' },
          hostname: 'worker-02',
          state: 'bound',
          lastSeen: now - 120,
          expiresAt: now + 82000,
          vendorClass: 'systemd-networkd',
          reachability: {
            online: false,
            isBmc: false,
            via: 'icmp',
            checkedAt: now - 5,
          },
        },
      ]

  const leases6 = emptyScopes
    ? []
    : [
        {
          scopeId: 1,
          ip: 'fd00:88::101',
          prefixLen: 128,
          duid: '000100012c9f0102ac1f6b112233',
          iaid: 1,
          hostname: 'gpu-node-01-v6',
          state: 'bound',
          expiresAt: now + 86000,
        },
      ]

  const logs = [
    {
      at: now - 30,
      scopeId: 1,
      request: 'REQUEST',
      result: 'ACK',
      messageType: 'ACK',
      mac: 'ac:1f:6b:11:22:33',
      clientId: 'ac:1f:6b:11:22:33',
      vendorClass: 'HTTPClient:Arch:00016:UNDI:003001',
      circuitId: 'Ethernet1/17',
      remoteId: 'sw-tor-rack01',
      assignedIp: '192.168.88.101',
      matchedReservation: true,
      reason: '静态保留（Option 82 端口命中）',
    },
    {
      at: now - 20,
      scopeId: 1,
      request: 'DISCOVER',
      result: 'OFFER',
      messageType: 'OFFER',
      mac: '52:54:00:aa:bb:cc',
      clientId: '52:54:00:aa:bb:cc',
      vendorClass: 'PXEClient:Arch:00007:UNDI:003016',
      assignedIp: '192.168.88.102',
      matchedReservation: false,
      reason: '池分配',
    },
    {
      at: now - 10,
      scopeId: 1,
      request: 'REQUEST',
      result: 'NAK',
      messageType: 'NAK',
      mac: 'de:ad:be:ef:00:09',
      clientId: 'de:ad:be:ef:00:09',
      circuitId: 'Ethernet1/24',
      remoteId: 'sw-tor-rack01',
      assignedIp: null,
      matchedReservation: false,
      reason: '请求地址不在当前网段',
    },
  ]

  const audit = [
    {
      at: now - 60,
      role: 'admin',
      method: 'POST',
      path: '/api/scopes',
      status: 201,
      ok: true,
      detail: '初始化作用域 rack-mgmt',
    },
  ]

  const devices = emptyScopes
    ? []
    : [
        {
          scope: {
            id: 1,
            name: 'rack-mgmt',
            subnet: '192.168.88.0',
            prefix: 24,
            serverIp: '192.168.88.1',
          },
          devices: [
            {
              ip: '192.168.88.101',
              mac: 'ac:1f:6b:11:22:33',
              kind: 'bmc',
              sources: ['rmcp', 'neighbor'],
              currentAddress: true,
              activeLease: true,
              lease: { expiresAt: now + 86000 },
              firstSeen: now - 300,
              lastSeen: now - 15,
            },
          ],
        },
      ]

  return {
    startedAt: now - 3600,
    nextScopeId: 2,
    nextScope6Id: 2,
    authRequired: Boolean(opts.authRequired),
    readAuthRequired: Boolean(opts.readAuthRequired),
    adminToken: opts.adminToken ?? DEFAULT_ADMIN_TOKEN,
    viewerToken: opts.viewerToken ?? DEFAULT_VIEWER_TOKEN,
    observing: false,
    interfaces: [
      {
        name: 'eth0',
        isLoopback: false,
        linkState: 'up',
        ipv4: [{ addr: '192.168.88.1', prefix: 24 }],
      },
      {
        name: 'eth1',
        isLoopback: false,
        linkState: 'up',
        ipv4: [{ addr: '10.2.40.1', prefix: 24 }],
      },
    ],
    listeners: [
      { serverIp: '192.168.88.1', iface: 'eth0' },
      { serverIp: '10.2.40.1', iface: 'eth1' },
    ],
    discovery: { mode: 'manual', intervalSecs: 900 },
    ddns: {
      enabled: false,
      server: '192.168.88.53:53',
      zone: 'rack.internal.',
      reverseZone: null,
      ttl: 300,
      tsigKeyName: null,
      tsigSecret: null,
      webhookUrl: null,
      webhookToken: null,
    },
    webhooks: [],
    scopes,
    reservationsByScope,
    scopes6,
    leases,
    leases6,
    logs,
    audit,
    devices,
  }
}

let db = createInitialState()
const wsClients = new Set()

function wsEncodeTextFrame(text) {
  const payload = Buffer.from(text, 'utf8')
  const len = payload.length
  let header
  if (len < 126) {
    header = Buffer.from([0x81, len])
  } else if (len < 65536) {
    header = Buffer.alloc(4)
    header[0] = 0x81
    header[1] = 126
    header.writeUInt16BE(len, 2)
  } else {
    header = Buffer.alloc(10)
    header[0] = 0x81
    header[1] = 127
    header.writeBigUInt64BE(BigInt(len), 2)
  }
  return Buffer.concat([header, payload])
}

function broadcast(event) {
  const frame = wsEncodeTextFrame(JSON.stringify(event))
  for (const sock of wsClients) {
    if (!sock.destroyed && sock.writable) {
      try {
        sock.write(frame)
      } catch {
        wsClients.delete(sock)
      }
    } else {
      wsClients.delete(sock)
    }
  }
}

function sendJson(res, status, data) {
  const body = JSON.stringify(data)
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'cache-control': 'no-store',
  })
  res.end(body)
}

function sendText(res, status, text, contentType = 'text/plain; charset=utf-8') {
  res.writeHead(status, {
    'content-type': contentType,
    'cache-control': 'no-store',
  })
  res.end(text)
}

async function readBody(req) {
  const chunks = []
  for await (const chunk of req) {
    chunks.push(chunk)
  }
  return Buffer.concat(chunks).toString('utf8')
}

async function readJson(req) {
  const raw = await readBody(req)
  if (!raw.trim()) return {}
  return JSON.parse(raw)
}

function extractToken(req, url) {
  const auth = req.headers.authorization
  if (typeof auth === 'string' && auth.startsWith('Bearer ')) {
    return auth.slice('Bearer '.length).trim()
  }
  const qTok = url.searchParams.get('token')
  return qTok ? qTok.trim() : null
}

function resolveRole(token) {
  if (!db.authRequired && !db.readAuthRequired) return null
  if (!token) return null
  if (token === db.adminToken) return 'admin'
  if (token === db.viewerToken) return 'viewer'
  return null
}

function recordAudit(role, method, pathname, status, detail = null) {
  db.audit.unshift({
    at: nowSecs(),
    role: role ?? 'anonymous',
    method,
    path: pathname,
    status,
    ok: status >= 200 && status < 300,
    detail,
  })
  if (db.audit.length > 500) db.audit.length = 500
}

function checkAuth(req, res, url, isWrite) {
  const token = extractToken(req, url)
  const role = resolveRole(token)
  if (!isWrite) {
    if (db.readAuthRequired && !role) {
      sendJson(res, 401, { error: '需要 Authorization: Bearer <token>' })
      return { ok: false, role: null }
    }
    return { ok: true, role }
  }
  if (!db.authRequired) {
    return { ok: true, role: role ?? 'admin' }
  }
  if (!role) {
    recordAudit('anonymous', req.method, url.pathname, 401, '缺少或无效的访问令牌')
    sendJson(res, 401, { error: '需要 Authorization: Bearer <token>' })
    return { ok: false, role: null }
  }
  if (role === 'viewer') {
    const msg = '当前角色 viewer 无权执行此操作，需要 admin 权限'
    recordAudit(role, req.method, url.pathname, 403, msg)
    sendJson(res, 403, { error: msg })
    return { ok: false, role }
  }
  return { ok: true, role }
}

function parseReservationCsv(csvText) {
  const lines = String(csvText ?? '')
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith('#'))
  const rows = []
  for (const line of lines) {
    const cols = line.split(',').map((c) => c.trim())
    if (cols.length < 2) {
      throw new Error(`CSV 格式错误：${line}`)
    }
    const [client, ip, hostname = '', httpUrl = '', disabledText = ''] = cols
    if (!client || ipv4ToInt(ip) === null) {
      throw new Error(`CSV 行字段无效：${line}`)
    }
    let boot = null
    const disabled = disabledText.toLowerCase() === 'true'
    if (httpUrl || disabled) {
      boot = {}
      if (httpUrl) boot.httpUrl = httpUrl
      if (disabled) boot.disabled = true
    }
    rows.push({
      client,
      ip,
      hostname: hostname || null,
      boot,
    })
  }
  return rows
}

function syncScopeCounts(scope) {
  const resList = db.reservationsByScope.get(scope.id) ?? []
  scope.reservations = resList.length
  scope.used = db.leases.filter((l) => l.scopeId === scope.id).length
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url || '/', `http://${req.headers.host || `${HOST}:${PORT}`}`)
  const { pathname } = url
  const method = req.method || 'GET'

  try {
    // Health checks
    if (method === 'GET' && pathname === '/healthz') {
      return sendText(res, 200, 'ok')
    }
    if (method === 'GET' && pathname === '/readyz') {
      return sendJson(res, 200, { ready: true })
    }

    // E2E test control endpoints
    if (method === 'POST' && pathname === '/__test/reset') {
      const opts = await readJson(req)
      db = createInitialState(opts)
      broadcast({ kind: 'scopesChanged' })
      broadcast({ kind: 'leasesChanged' })
      return sendJson(res, 200, { ok: true })
    }
    if (method === 'POST' && pathname === '/__test/emit-packet') {
      const body = await readJson(req)
      const entry = {
        at: nowSecs(),
        scopeId: body.scopeId ?? 1,
        request: body.request ?? 'REQUEST',
        result: body.result ?? 'ACK',
        messageType: body.result ?? 'ACK',
        mac: body.mac ?? body.client ?? 'aa:bb:cc:dd:ee:ff',
        clientId: body.client ?? 'aa:bb:cc:dd:ee:ff',
        vendorClass: body.vendorClass ?? null,
        circuitId: body.circuitId ?? null,
        remoteId: body.remoteId ?? null,
        assignedIp: body.ip ?? null,
        matchedReservation: Boolean(body.matchedReservation),
        reason: body.detail ?? null,
      }
      db.logs.unshift(entry)
      broadcast({
        kind: 'packet',
        at: entry.at,
        client: entry.clientId,
        request: entry.request,
        result: entry.result,
        scopeId: entry.scopeId,
        ip: entry.assignedIp,
        detail: entry.reason,
        vendorClass: entry.vendorClass,
        circuitId: entry.circuitId,
        remoteId: entry.remoteId,
      })
      return sendJson(res, 200, { ok: true })
    }

    // SSE fallback for GET /api/events
    if (method === 'GET' && pathname === '/api/events') {
      res.writeHead(200, {
        'content-type': 'text/event-stream; charset=utf-8',
        'cache-control': 'no-cache',
        connection: 'keep-alive',
      })
      res.write(': connected\n\n')
      return
    }

    const isApi = pathname === '/api' || pathname.startsWith('/api/')
    const isWrite = method !== 'GET' && method !== 'HEAD'
    let authRole = null
    if (isApi) {
      const auth = checkAuth(req, res, url, isWrite)
      if (!auth.ok) return
      authRole = auth.role
    }

    const finishWrite = (status, data, detail = null) => {
      recordAudit(authRole, method, pathname, status, detail)
      if (status === 204) {
        res.writeHead(204)
        res.end()
      } else {
        sendJson(res, status, data)
      }
    }

    // State & discovery
    if (method === 'GET' && pathname === '/api/state') {
      db.scopes.forEach(syncScopeCounts)
      return sendJson(res, 200, {
        version: '0.0.14-e2e',
        startedAt: db.startedAt,
        uptimeSecs: Math.max(1, nowSecs() - db.startedAt),
        scopes: db.scopes,
        listeners: db.listeners,
        discovery: db.discovery,
        ddns: db.ddns,
        webhooks: db.webhooks,
        authRequired: db.authRequired,
        readAuthRequired: db.readAuthRequired,
        role: resolveRole(extractToken(req, url)),
        observing: db.observing,
        quietNote: null,
        quietHint: null,
      })
    }

    if (method === 'GET' && pathname === '/api/interfaces') {
      return sendJson(res, 200, db.interfaces)
    }

    if (method === 'GET' && pathname === '/api/v1/devices') {
      const kind = url.searchParams.get('kind')
      const data = db.devices
        .map((c) => ({
          ...c,
          devices: kind ? c.devices.filter((d) => d.kind === kind) : c.devices,
        }))
        .filter((c) => c.devices.length > 0)
      return sendJson(res, 200, { data })
    }

    let m = /^\/api\/v1\/scopes\/(\d+)\/discover$/.exec(pathname)
    if (method === 'POST' && m) {
      broadcast({ kind: 'devicesChanged' })
      return finishWrite(200, { ok: true, scopeId: Number(m[1]) })
    }

    // Logs & Audit
    if (method === 'GET' && pathname === '/api/logs') {
      const limit = Number(url.searchParams.get('limit') || 200)
      return sendJson(res, 200, db.logs.slice(0, limit))
    }

    if (method === 'GET' && pathname === '/api/audit') {
      const limit = Number(url.searchParams.get('limit') || 200)
      return sendJson(res, 200, db.audit.slice(0, limit))
    }

    // IPv4 Scopes
    if (method === 'GET' && pathname === '/api/scopes') {
      db.scopes.forEach(syncScopeCounts)
      return sendJson(res, 200, db.scopes)
    }

    if (method === 'POST' && pathname === '/api/scopes') {
      const body = await readJson(req)
      const id = db.nextScopeId++
      const prefix = Number(body.prefix ?? 24)
      const viaRelay = Boolean(body.viaRelay)
      const subnet = viaRelay ? body.subnet : subnetOf(body.serverIp, prefix)
      const scope = {
        id,
        name: body.name?.trim() || `scope-${id}`,
        enabled: true,
        subnet,
        prefix,
        capacity: poolCapacity(body.poolStart, body.poolEnd),
        used: 0,
        reservations: 0,
        reservationIdentifiers:
          Array.isArray(body.reservationIdentifiers) && body.reservationIdentifiers.length > 0
            ? body.reservationIdentifiers
            : ['client-id', 'hw-address', 'circuit-id', 'remote-id'],
        poolStart: body.poolStart || null,
        poolEnd: body.poolEnd || null,
        router: body.router ?? null,
        dns: Array.isArray(body.dns) ? body.dns : [],
        ntpServers: Array.isArray(body.ntpServers) ? body.ntpServers : [],
        domainSearch: Array.isArray(body.domainSearch) ? body.domainSearch : [],
        staticRoutes: Array.isArray(body.staticRoutes) ? body.staticRoutes : [],
        customOptions: Array.isArray(body.customOptions) ? body.customOptions : [],
        leaseSecs: Number(body.leaseSecs ?? 86400),
        serverIp: viaRelay ? null : body.serverIp,
        listenerPresent: true,
        viaRelay,
        boot: body.boot ?? null,
        bootPolicy: body.bootPolicy ?? 'all',
      }
      db.scopes.push(scope)
      db.reservationsByScope.set(id, [])
      broadcast({ kind: 'scopesChanged' })
      return finishWrite(201, { id })
    }

    m = /^\/api\/scopes\/(\d+)$/.exec(pathname)
    if (m) {
      const id = Number(m[1])
      const scope = db.scopes.find((s) => s.id === id)
      if (!scope) return sendJson(res, 404, { error: `没有 ${id} 这个作用域` })

      if (method === 'GET') {
        syncScopeCounts(scope)
        return sendJson(res, 200, scope)
      }
      if (method === 'PATCH') {
        const body = await readJson(req)
        if (body.name !== undefined) scope.name = body.name
        if (body.enabled !== undefined) scope.enabled = Boolean(body.enabled)
        if (body.serverIp !== undefined) {
          scope.serverIp = body.serverIp
          scope.subnet = subnetOf(body.serverIp, body.prefix ?? scope.prefix)
        }
        if (body.prefix !== undefined) scope.prefix = Number(body.prefix)
        if (body.poolStart !== undefined && body.poolEnd !== undefined) {
          scope.poolStart = body.poolStart
          scope.poolEnd = body.poolEnd
          scope.capacity = poolCapacity(body.poolStart, body.poolEnd)
        }
        if ('router' in body) scope.router = body.router
        if (body.dns !== undefined) scope.dns = body.dns
        if (body.leaseSecs !== undefined) scope.leaseSecs = Number(body.leaseSecs)
        if (body.reservationIdentifiers !== undefined) {
          scope.reservationIdentifiers = body.reservationIdentifiers
        }
        if (body.ntpServers !== undefined) scope.ntpServers = body.ntpServers
        if (body.domainSearch !== undefined) scope.domainSearch = body.domainSearch
        if (body.staticRoutes !== undefined) scope.staticRoutes = body.staticRoutes
        if (body.customOptions !== undefined) scope.customOptions = body.customOptions
        if ('boot' in body) scope.boot = body.boot
        if (body.bootPolicy !== undefined) scope.bootPolicy = body.bootPolicy
        broadcast({ kind: 'scopesChanged' })
        return finishWrite(204, null)
      }
      if (method === 'DELETE') {
        db.scopes = db.scopes.filter((s) => s.id !== id)
        db.reservationsByScope.delete(id)
        const before = db.leases.length
        db.leases = db.leases.filter((l) => l.scopeId !== id)
        broadcast({ kind: 'scopesChanged' })
        return finishWrite(200, { droppedLeases: before - db.leases.length })
      }
    }

    // Reservations
    m = /^\/api\/scopes\/(\d+)\/reservations$/.exec(pathname)
    if (m) {
      const id = Number(m[1])
      const scope = db.scopes.find((s) => s.id === id)
      if (!scope) return sendJson(res, 404, { error: `没有 ${id} 这个作用域` })
      const list = db.reservationsByScope.get(id) ?? []

      if (method === 'GET') {
        return sendJson(res, 200, list)
      }
      if (method === 'POST') {
        const body = await readJson(req)
        const client = String(body.client ?? '').trim()
        const ip = String(body.ip ?? '').trim()
        if (!client || ipv4ToInt(ip) === null) {
          return finishWrite(400, { error: '客户端标识或固定 IP 不合法' })
        }
        const next = list.filter((r) => r.client !== client)
        next.push({
          client,
          ip,
          hostname: body.hostname?.trim() || null,
          boot: body.boot ?? null,
        })
        db.reservationsByScope.set(id, next)
        syncScopeCounts(scope)
        broadcast({ kind: 'scopesChanged' })
        return finishWrite(201, { ok: true })
      }
    }

    m = /^\/api\/scopes\/(\d+)\/reservations\/import$/.exec(pathname)
    if (method === 'POST' && m) {
      const id = Number(m[1])
      const scope = db.scopes.find((s) => s.id === id)
      if (!scope) return sendJson(res, 404, { error: `没有 ${id} 这个作用域` })
      const body = await readJson(req)
      let rows
      try {
        rows = parseReservationCsv(body.csv)
      } catch (e) {
        return finishWrite(400, { error: e.message })
      }
      if (!body.dryRun) {
        const current = body.replace ? [] : [...(db.reservationsByScope.get(id) ?? [])]
        const byClient = new Map(current.map((r) => [r.client, r]))
        for (const r of rows) {
          byClient.set(r.client, r)
        }
        db.reservationsByScope.set(id, [...byClient.values()])
        syncScopeCounts(scope)
        broadcast({ kind: 'scopesChanged' })
      }
      return finishWrite(200, { imported: rows.length, replaced: Boolean(body.replace) })
    }

    m = /^\/api\/scopes\/(\d+)\/reservations\.csv$/.exec(pathname)
    if (method === 'GET' && m) {
      const id = Number(m[1])
      const list = db.reservationsByScope.get(id) ?? []
      const lines = list.map((r) =>
        [r.client, r.ip, r.hostname ?? '', r.boot?.httpUrl ?? '', r.boot?.disabled ? 'true' : ''].join(','),
      )
      return sendText(res, 200, lines.join('\n'), 'text/csv; charset=utf-8')
    }

    m = /^\/api\/scopes\/(\d+)\/reservations\/(.+)$/.exec(pathname)
    if (m) {
      const id = Number(m[1])
      const client = decodeURIComponent(m[2])
      const scope = db.scopes.find((s) => s.id === id)
      if (!scope) return sendJson(res, 404, { error: `没有 ${id} 这个作用域` })
      const list = db.reservationsByScope.get(id) ?? []
      const item = list.find((r) => r.client === client)

      if (method === 'PATCH') {
        if (!item) return finishWrite(404, { error: '没有这条保留' })
        const body = await readJson(req)
        if (body.ip !== undefined) item.ip = body.ip
        if ('hostname' in body) item.hostname = body.hostname
        if ('boot' in body) item.boot = body.boot
        broadcast({ kind: 'scopesChanged' })
        return finishWrite(204, null)
      }
      if (method === 'DELETE') {
        if (!item) return finishWrite(404, { error: '没有这条保留' })
        db.reservationsByScope.set(
          id,
          list.filter((r) => r.client !== client),
        )
        syncScopeCounts(scope)
        broadcast({ kind: 'scopesChanged' })
        return finishWrite(204, null)
      }
    }

    // DHCPv6 Scopes & Leases
    if (method === 'GET' && pathname === '/api/v6/scopes') {
      return sendJson(res, 200, db.scopes6)
    }
    if (method === 'POST' && pathname === '/api/v6/scopes') {
      const body = await readJson(req)
      const id = db.nextScope6Id++
      db.scopes6.push({
        id,
        name: body.name || `v6-${id}`,
        prefix: body.prefix,
        prefixLen: Number(body.prefixLen ?? 64),
        pools: Array.isArray(body.pools) ? body.pools : [],
        dns: Array.isArray(body.dns) ? body.dns : [],
        bootfileUrl: body.bootfileUrl || null,
        statelessOnly: Boolean(body.statelessOnly),
        pdPrefix: body.pdPrefix || null,
        pdPrefixLen: body.pdPrefixLen ?? null,
        pdDelegatedLen: body.pdDelegatedLen ?? null,
        used: 0,
      })
      broadcast({ kind: 'scopesChanged' })
      return finishWrite(201, { id })
    }
    m = /^\/api\/v6\/scopes\/(\d+)$/.exec(pathname)
    if (method === 'DELETE' && m) {
      const id = Number(m[1])
      db.scopes6 = db.scopes6.filter((s) => s.id !== id)
      const before = db.leases6.length
      db.leases6 = db.leases6.filter((l) => l.scopeId !== id)
      broadcast({ kind: 'scopesChanged' })
      return finishWrite(200, { droppedLeases: before - db.leases6.length })
    }
    if (method === 'GET' && pathname === '/api/v6/leases') {
      return sendJson(res, 200, db.leases6)
    }

    // Leases
    if (method === 'GET' && pathname === '/api/leases') {
      return sendJson(res, 200, db.leases)
    }
    if (method === 'POST' && pathname === '/api/leases/probe') {
      const now = nowSecs()
      for (const l of db.leases) {
        if (!l.reachability) {
          l.reachability = { online: true, isBmc: false, via: 'icmp', rttMs: 1, checkedAt: now }
        } else {
          l.reachability.checkedAt = now
        }
      }
      broadcast({ kind: 'leasesChanged' })
      return finishWrite(200, { probed: db.leases.length })
    }
    if (method === 'DELETE' && pathname === '/api/leases') {
      const offlineOnly = url.searchParams.get('offlineOnly') === 'true'
      const before = db.leases.length
      if (offlineOnly) {
        db.leases = db.leases.filter((l) => l.reachability?.online !== false)
      } else {
        db.leases = []
      }
      broadcast({ kind: 'leasesChanged' })
      return finishWrite(200, { removed: before - db.leases.length })
    }
    m = /^\/api\/leases\/(\d+)\/([^/]+)$/.exec(pathname)
    if (method === 'DELETE' && m) {
      const scopeId = Number(m[1])
      const ip = decodeURIComponent(m[2])
      db.leases = db.leases.filter((l) => !(l.scopeId === scopeId && l.ip === ip))
      broadcast({ kind: 'leasesChanged' })
      return finishWrite(204, null)
    }

    // Settings, DDNS, Webhooks, Config export/import
    if (method === 'PATCH' && pathname === '/api/settings') {
      const body = await readJson(req)
      if (body.discoveryMode !== undefined) db.discovery.mode = body.discoveryMode
      if (body.discoveryIntervalSecs !== undefined) {
        db.discovery.intervalSecs = Number(body.discoveryIntervalSecs)
      }
      if (body.ddns !== undefined) db.ddns = body.ddns
      if (body.webhooks !== undefined) db.webhooks = body.webhooks
      broadcast({ kind: 'settingsChanged' })
      return finishWrite(204, null)
    }

    if (method === 'POST' && pathname === '/api/ddns/test') {
      const body = await readJson(req)
      if (!body.enabled) {
        return finishWrite(400, { error: '请先启用 DDNS' })
      }
      return finishWrite(200, {
        ok: true,
        detail: `已连通 ${body.server || body.webhookUrl || 'DDNS'} (zone ${body.zone || 'default'})`,
      })
    }

    if (method === 'POST' && pathname === '/api/webhooks/test') {
      const body = await readJson(req)
      if (!body.url) {
        return finishWrite(400, { error: 'Webhook URL 不能为空' })
      }
      return finishWrite(200, { ok: true, status: 200 })
    }

    if (method === 'GET' && pathname === '/api/config/export') {
      const payload = {
        scopes: db.scopes,
        scopes6: db.scopes6,
        listeners: db.listeners,
        discovery: db.discovery,
        ddns: db.ddns,
        webhooks: db.webhooks,
      }
      return sendText(res, 200, JSON.stringify(payload, null, 2), 'application/json; charset=utf-8')
    }

    if (method === 'POST' && pathname === '/api/config/import') {
      const body = await readJson(req)
      if (!body || typeof body !== 'object' || !Array.isArray(body.scopes)) {
        return finishWrite(400, { error: '配置 JSON 缺少 scopes 数组' })
      }
      db.scopes = body.scopes
      if (Array.isArray(body.scopes6)) db.scopes6 = body.scopes6
      if (Array.isArray(body.listeners)) db.listeners = body.listeners
      if (body.discovery) db.discovery = body.discovery
      if (body.ddns !== undefined) db.ddns = body.ddns
      if (Array.isArray(body.webhooks)) db.webhooks = body.webhooks
      broadcast({ kind: 'scopesChanged' })
      broadcast({ kind: 'settingsChanged' })
      return finishWrite(200, {
        scopes: db.scopes.length,
        scopes6: db.scopes6.length,
        listeners: db.listeners.length,
      })
    }

    if (!isApi && (method === 'GET' || method === 'HEAD')) {
      return serveStatic(res, pathname)
    }

    return sendJson(res, 404, { error: '接口不存在' })
  } catch (err) {
    return sendJson(res, 500, { error: err?.message || 'mock server error' })
  }
})

// RFC 6455 WebSocket upgrade for /api/events
server.on('upgrade', (req, socket) => {
  const url = new URL(req.url || '/', `http://${req.headers.host || `${HOST}:${PORT}`}`)
  if (url.pathname !== '/api/events') {
    socket.destroy()
    return
  }
  const key = req.headers['sec-websocket-key']
  if (!key) {
    socket.destroy()
    return
  }
  const accept = crypto
    .createHash('sha1')
    .update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
    .digest('base64')
  socket.write(
    [
      'HTTP/1.1 101 Switching Protocols',
      'Upgrade: websocket',
      'Connection: Upgrade',
      `Sec-WebSocket-Accept: ${accept}`,
      '',
      '',
    ].join('\r\n'),
  )
  wsClients.add(socket)
  socket.on('close', () => wsClients.delete(socket))
  socket.on('error', () => wsClients.delete(socket))
})

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]
if (isMain) {
  ensureBuiltDist()
  server.keepAliveTimeout = 1000
  server.listen(PORT, HOST, () => {
    console.log(`[lessor-e2e-mock] listening on http://${HOST}:${PORT}`)
  })
  const shutdown = () => {
    for (const sock of wsClients) {
      try {
        sock.destroy()
      } catch {
        // ignore
      }
    }
    wsClients.clear()
    server.close(() => process.exit(0))
    setTimeout(() => process.exit(0), 200).unref()
  }
  process.on('SIGINT', shutdown)
  process.on('SIGTERM', shutdown)
}

export { server }
