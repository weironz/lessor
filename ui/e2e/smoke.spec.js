import { expect, test } from '@playwright/test'

const MOCK_URL = process.env.LESSOR_MOCK_URL || 'http://127.0.0.1:18089'
const IS_LIVE_BACKEND = Boolean(process.env.LESSOR_E2E_URL)
const ADMIN_TOKEN = 'e2e-admin-secret'

async function resetMock(request, options = {}) {
  if (IS_LIVE_BACKEND) return false
  const res = await request.post(`${MOCK_URL}/__test/reset`, { data: options })
  expect(res.ok()).toBeTruthy()
  return true
}

function trackPageErrors(page) {
  const consoleErrors = []
  const pageErrors = []
  page.on('console', (msg) => {
    if (msg.type() === 'error') {
      consoleErrors.push(msg.text())
    }
  })
  page.on('pageerror', (err) => {
    pageErrors.push(String(err))
  })
  return { consoleErrors, pageErrors }
}

test.describe('Lessor UI Smoke E2E', () => {
  test.beforeEach(async ({ request }) => {
    await resetMock(request)
  })

  test('1. initial load and navigation across all tabs with zero console/page errors', async ({ page }) => {
    const { consoleErrors, pageErrors } = trackPageErrors(page)

    await page.goto('/')
    await expect(page.locator('header h1')).toHaveText('lessor')
    await expect(page.locator('header .pill.ok')).toHaveText('已连接')
    await expect(page.getByRole('heading', { name: 'rack-mgmt' })).toBeVisible()

    // Navigate across every primary tab
    await page.locator('nav button', { hasText: '租约' }).click()
    await expect(page.getByText('192.168.88.101')).toBeVisible()

    await page.locator('nav button', { hasText: '实时日志' }).click()
    await expect(page.getByRole('button', { name: 'DHCP 报文日志' })).toBeVisible()
    await page.getByRole('button', { name: '操作审计日志' }).click()
    await expect(page.getByText('/api/scopes')).toBeVisible()

    await page.locator('nav button', { hasText: '发现设备' }).click()
    await expect(page.getByRole('button', { name: '刷新发现' })).toBeVisible()
    await expect(page.getByText('ac:1f:6b:11:22:33')).toBeVisible()

    await page.locator('nav button', { hasText: '设置' }).click()
    await expect(page.getByRole('heading', { name: 'DDNS 动态更新（RFC 2136 / Webhook）' })).toBeVisible()

    await page.locator('nav button', { hasText: '作用域' }).click()
    await expect(page.getByRole('heading', { name: 'rack-mgmt' })).toBeVisible()

    expect(consoleErrors).toEqual([])
    expect(pageErrors).toEqual([])
  })

  test('2. IPv4 scope create, edit with advanced DHCP options & boot config, toggle, delete', async ({ page }) => {
    const { consoleErrors, pageErrors } = trackPageErrors(page)

    await page.goto('/')
    await page.getByRole('button', { name: '新增作用域' }).click()

    // Select eth1 (10.2.40.1/24)
    await page.locator('#iface').selectOption({ index: 2 })
    await expect(page.locator('#from')).toHaveValue('10.2.40.2')

    // Expand advanced DHCP options in create form
    await page.locator('summary', { hasText: '高级 DHCP 选项' }).click()
    await page.getByLabel('Option 82 端口 (circuit-id)').check()
    await page.getByLabel('NTP 服务器（Option 42，逗号分隔）').fill('10.2.40.1, 10.2.40.2')
    await page.getByLabel('DNS 搜索域（Option 119，逗号分隔）').fill('lab.internal, prod.local')

    await page.getByRole('button', { name: '+ 添加路由' }).click()
    await page.getByLabel('静态路由 1 目标网段').fill('172.20.0.0')
    await page.getByLabel('静态路由 1 前缀长度').fill('16')
    await page.getByLabel('静态路由 1 网关').fill('10.2.40.254')

    await page.getByRole('button', { name: '+ 添加 Option' }).click()
    await page.getByLabel('自定义 Option 1 编号').fill('224')
    await page.getByLabel('自定义 Option 1 类型').selectOption('string')
    await page.getByLabel('自定义 Option 1 值').fill('pxe-lab')

    await page.getByRole('button', { name: '开始' }).click()

    // Direct scope creation transitions to Discover tab; return to Scopes tab
    await page.locator('nav button', { hasText: '作用域' }).click()

    const card = page.locator('section.card', { has: page.locator('h2', { hasText: 'eth1' }) })
    await expect(card).toBeVisible()
    await expect(card.locator('.opt-badges')).toContainText('Option 82 端口绑定')
    await expect(card.locator('.opt-badges')).toContainText('NTP ×2')
    await expect(card.locator('.opt-badges')).toContainText('搜索域 ×2')
    await expect(card.locator('.opt-badges')).toContainText('静态路由 ×1')
    await expect(card.locator('.opt-badges')).toContainText('自定义 Opt ×1')

    // Edit scope: rename, boot config, update NTP & add second custom option
    await card.getByRole('button', { name: '编辑' }).click()
    await card.locator('label', { hasText: '名称' }).locator('input').fill('eth1-edited')
    await card.locator('summary', { hasText: '网络引导参数' }).click()
    await card.locator('label', { hasText: 'UEFI HTTP Boot URL' }).locator('input').fill('http://10.2.40.1:8081/os.efi')
    await card.locator('label', { hasText: 'PXE 引导文件名' }).locator('input').fill('ipxe.efi')

    await card.locator('summary', { hasText: '高级 DHCP 选项' }).click()
    await card.getByLabel('NTP 服务器（Option 42，逗号分隔）').fill('10.2.40.10')
    await card.getByRole('button', { name: '+ 添加 Option' }).click()
    await card.getByLabel('自定义 Option 2 编号').fill('43')
    await card.getByLabel('自定义 Option 2 类型').selectOption('hex')
    await card.getByLabel('自定义 Option 2 值').fill('01040a022801')

    await card.getByRole('button', { name: '保存修改' }).click()

    const editedCard = page.locator('section.card', {
      has: page.locator('h2', { hasText: 'eth1-edited' }),
    })
    await expect(editedCard).toBeVisible()
    await expect(editedCard.locator('dd.boot')).toHaveText('http://10.2.40.1:8081/os.efi')
    await expect(editedCard.locator('.opt-badges')).toContainText('NTP 10.2.40.10')
    await expect(editedCard.locator('.opt-badges')).toContainText('自定义 Opt ×2')

    // Disable then re-enable scope
    await editedCard.locator('.head button.pill').click()
    await expect(editedCard.locator('.head button.pill')).toHaveText('已禁用')
    await editedCard.locator('.head button.pill').click()
    await expect(editedCard.locator('.head button.pill')).toHaveText('启用')

    // Delete scope
    await editedCard.locator('.acts').getByRole('button', { name: '删除' }).click()
    await editedCard.locator('.confirm').getByRole('button', { name: '删除' }).click()
    await expect(editedCard).toHaveCount(0)

    expect(consoleErrors).toEqual([])
    expect(pageErrors).toEqual([])
  })

  test('3. DHCPv6 scope create, list, and delete', async ({ page }) => {
    const { consoleErrors, pageErrors } = trackPageErrors(page)

    await page.goto('/')
    await page.getByRole('button', { name: '新增 DHCPv6 作用域' }).click()

    const v6Form = page.locator('form.v6-form')
    await v6Form.getByLabel('名称', { exact: true }).fill('rack-v6-e2e')
    await v6Form.getByLabel('子网前缀', { exact: true }).fill('fd00:200::')
    await v6Form.getByLabel('前缀长度', { exact: true }).fill('64')
    await v6Form.getByLabel('地址池起始', { exact: true }).fill('fd00:200::100')
    await v6Form.getByLabel('地址池结束', { exact: true }).fill('fd00:200::1ff')
    await v6Form
      .locator('label', { hasText: 'UEFI HTTPv6 引导 URL' })
      .locator('input')
      .fill('http://[fd00:200::1]:8081/bootx64.efi')

    await v6Form.getByRole('button', { name: '创建 DHCPv6 作用域' }).click()

    const row = page.locator('tbody tr', { hasText: 'rack-v6-e2e' })
    await expect(row).toBeVisible()
    await expect(row).toContainText('fd00:200::/64')
    await expect(row).toContainText('http://[fd00:200::1]:8081/bootx64.efi')

    await row.getByRole('button', { name: '删除' }).click()
    await expect(row).toHaveCount(0)

    expect(consoleErrors).toEqual([])
    expect(pageErrors).toEqual([])
  })

  test('4. static reservations: MAC + Option 82 circuit/remote, boot toggle, CSV dry-run & import, delete', async ({ page }) => {
    const { consoleErrors, pageErrors } = trackPageErrors(page)

    await page.goto('/')
    const card = page.locator('section.card', { has: page.locator('h2', { hasText: 'rack-mgmt' }) })
    await card.getByRole('button', { name: '静态保留' }).click()

    // Add MAC reservation
    await card.getByLabel('匹配方式').selectOption('mac')
    await card.getByLabel('客户端').fill('00:11:22:33:44:55')
    await card.getByLabel('固定地址').fill('192.168.88.55')
    await card.getByLabel('主机名').fill('node-mac')
    await card.getByRole('button', { name: '添加', exact: true }).click()
    await expect(card.locator('.list li', { hasText: '00:11:22:33:44:55' })).toBeVisible()

    // Add Option 82 Circuit-ID reservation
    await card.getByLabel('匹配方式').selectOption('circuit')
    await card.getByLabel('客户端').fill('Ethernet1/17')
    await card.getByLabel('固定地址').fill('192.168.88.61')
    await card.getByLabel('主机名').fill('rack1-u17')
    await card.getByRole('button', { name: '添加', exact: true }).click()

    const circuitRow = card.locator('.list li', { hasText: 'circuit:Ethernet1/17' })
    await expect(circuitRow).toBeVisible()
    await expect(circuitRow).toContainText('Opt82 端口')

    // Add Option 82 Remote-ID reservation
    await card.getByLabel('匹配方式').selectOption('remote')
    await card.getByLabel('客户端').fill('sw-rack01')
    await card.getByLabel('固定地址').fill('192.168.88.62')
    await card.getByLabel('主机名').fill('rack1-sw')
    await card.getByRole('button', { name: '添加', exact: true }).click()

    const remoteRow = card.locator('.list li', { hasText: 'remote:sw-rack01' })
    await expect(remoteRow).toBeVisible()
    await expect(remoteRow).toContainText('Opt82 交换机')

    // Toggle boot override on circuit-id reservation
    await circuitRow.getByRole('button', { name: '禁网启' }).click()
    await expect(circuitRow.locator('.tag.warn')).toHaveText('禁网启')
    await circuitRow.getByRole('button', { name: '恢复网启' }).click()
    await expect(circuitRow.locator('.tag.warn')).toHaveCount(0)

    // CSV bulk import dry-run and commit
    await card.getByRole('button', { name: '批量导入 CSV' }).click()
    await card
      .locator('.csv-panel textarea')
      .fill('00:11:22:33:44:71,192.168.88.71,csv-node-1\ncircuit:Ethernet1/18,192.168.88.72,csv-port-18,,true')
    await card.getByRole('button', { name: '先校验（试跑）' }).click()
    await expect(card.locator('.ok-msg')).toContainText('校验通过：共 2 条可导入')

    await card.getByRole('button', { name: '确认导入' }).click()
    await expect(card.locator('.ok-msg')).toContainText('已导入 2 条保留')
    await expect(card.locator('.list li', { hasText: 'circuit:Ethernet1/18' })).toBeVisible()

    // Delete remote-id reservation
    await remoteRow.getByRole('button', { name: '删除' }).click()
    await expect(remoteRow).toHaveCount(0)

    expect(consoleErrors).toEqual([])
    expect(pageErrors).toEqual([])
  })

  test('5. leases view (IPv4 + IPv6 + vendorClass + pin) and logs view (filters + Option 82)', async ({ page }) => {
    const { consoleErrors, pageErrors } = trackPageErrors(page)

    await page.goto('/')
    await page.locator('nav button', { hasText: '租约' }).click()

    // IPv4 lease with vendorClass and stage pill
    const leaseRow = page.locator('tbody tr', { hasText: '192.168.88.101' })
    await expect(leaseRow).toBeVisible()
    await expect(leaseRow).toContainText('UEFI HTTP Boot')
    await expect(leaseRow).toContainText('HTTPClient:Arch:00016:UNDI:003001')

    // IPv6 lease section
    await expect(page.getByRole('heading', { name: /DHCPv6 租约/ })).toBeVisible()
    await expect(page.locator('tbody tr', { hasText: 'fd00:88::101' })).toBeVisible()

    // Pin lease to static reservation
    await leaseRow.getByRole('button', { name: '固定 IP' }).click()
    await expect(page.locator('.notice')).toContainText('已将 ac:1f:6b:11:22:33 固定为 192.168.88.101')
    await expect(leaseRow.getByRole('button', { name: '已固定' })).toBeVisible()

    // Online-only filter hides offline lease
    await expect(page.locator('tbody tr', { hasText: '192.168.88.102' })).toBeVisible()
    await page.getByLabel('仅看在线').check()
    await expect(page.locator('tbody tr', { hasText: '192.168.88.102' })).toHaveCount(0)
    await expect(leaseRow).toBeVisible()

    // Logs view: Option 82 display + result & keyword filters
    await page.locator('nav button', { hasText: '实时日志' }).click()
    const ackRow = page.locator('tbody tr', { hasText: '192.168.88.101' })
    await expect(ackRow).toBeVisible()
    await expect(ackRow).toContainText('端口 Ethernet1/17')
    await expect(ackRow).toContainText('交换机 sw-tor-rack01')

    await page.getByLabel('按结果筛选').selectOption('NAK')
    await expect(page.locator('tbody tr')).toHaveCount(1)
    await expect(page.locator('tbody tr').first()).toContainText('端口 Ethernet1/24')

    await page.getByLabel('按结果筛选').selectOption('')
    await page.getByLabel('筛选报文日志').fill('Ethernet1/17')
    await expect(page.locator('tbody tr')).toHaveCount(1)
    await expect(page.locator('tbody tr').first()).toContainText('192.168.88.101')

    expect(consoleErrors).toEqual([])
    expect(pageErrors).toEqual([])
  })

  test('6. settings view: DDNS edit & test, Webhook edit & test, Config export/import, Audit log', async ({ page }) => {
    const { consoleErrors, pageErrors } = trackPageErrors(page)

    await page.goto('/')
    await page.locator('nav button', { hasText: '设置' }).click()

    // DDNS save & connectivity test
    await page.getByLabel('启用 DDNS 自动联动').check()
    await page.locator('#ddns-srv').fill('192.168.88.53:53')
    await page.locator('#ddns-zone').fill('e2e.internal.')
    await page.getByRole('button', { name: '保存 DDNS' }).click()
    await expect(page.getByText('DDNS 配置已保存并实时生效')).toBeVisible()

    await page.getByRole('button', { name: '测试连通性' }).click()
    await expect(page.getByText(/测试成功：/)).toBeVisible()

    // Webhook add, test, and save
    await page.getByRole('button', { name: '+ 添加订阅' }).click()
    await page.getByLabel('Webhook URL', { exact: true }).fill('https://hooks.internal/dhcp')
    await page.getByRole('button', { name: '测试推送' }).click()
    await expect(page.getByText('Webhook 测试送达（HTTP 200）')).toBeVisible()

    await page.getByRole('button', { name: '保存 Webhook' }).click()
    await expect(page.getByText('已保存 1 条 Webhook 订阅')).toBeVisible()

    // Config JSON export
    const downloadPromise = page.waitForEvent('download')
    await page.getByRole('button', { name: '导出 lessor-config.json' }).click()
    const download = await downloadPromise
    expect(download.suggestedFilename()).toBe('lessor-config.json')
    await expect(page.getByText('已导出 lessor-config.json')).toBeVisible()

    // Config JSON import
    const importPayload = JSON.stringify({
      scopes: [
        {
          id: 1,
          name: 'imported-scope',
          enabled: true,
          subnet: '192.168.88.0',
          prefix: 24,
          capacity: 100,
          used: 0,
          reservations: 0,
          reservationIdentifiers: ['circuit-id', 'hw-address'],
          poolStart: '192.168.88.100',
          poolEnd: '192.168.88.199',
          router: '192.168.88.1',
          dns: [],
          ntpServers: ['192.168.88.1'],
          domainSearch: [],
          staticRoutes: [],
          customOptions: [],
          leaseSecs: 86400,
          serverIp: '192.168.88.1',
          listenerPresent: true,
          viaRelay: false,
          bootPolicy: 'all',
        },
      ],
      scopes6: [],
      listeners: [{ serverIp: '192.168.88.1', iface: 'eth0' }],
    })
    await page.locator('textarea[placeholder*="lessor-config.json"]').fill(importPayload)
    await page.getByRole('button', { name: '校验并导入配置' }).click()
    await expect(page.getByText(/配置导入成功：IPv4 作用域 1 个/)).toBeVisible()

    // Verify audit log recorded our settings & config import operations
    await page.locator('nav button', { hasText: '实时日志' }).click()
    await page.getByRole('button', { name: '操作审计日志' }).click()
    await expect(page.locator('tbody tr', { hasText: '/api/config/import' }).first()).toBeVisible()
    await expect(page.locator('tbody tr', { hasText: '/api/settings' }).first()).toBeVisible()

    expect(consoleErrors).toEqual([])
    expect(pageErrors).toEqual([])
  })

  test('7. auth token prompt flow: authRequired -> 401 modal -> submit token -> write succeeds', async ({
    page,
    request,
  }) => {
    const canToggleAuth = await resetMock(request, { authRequired: true })
    test.skip(!canToggleAuth, 'Auth prompt toggle requires mock server control endpoint')

    const { pageErrors } = trackPageErrors(page)

    await page.goto('/')
    await expect(page.locator('header button.token-btn')).toHaveText('输入令牌')

    // Triggering a write without token returns 401 and opens the token modal automatically
    const card = page.locator('section.card', { has: page.locator('h2', { hasText: 'rack-mgmt' }) })
    await card.locator('.head button.pill').click()

    const dialog = page.getByRole('dialog', { name: '配置管理接口令牌' })
    await expect(dialog).toBeVisible()

    await dialog.getByLabel('访问令牌').fill(ADMIN_TOKEN)
    await dialog.getByRole('button', { name: '保存' }).click()

    await expect(dialog).toHaveCount(0)
    await expect(page.locator('header button.token-btn')).toHaveText('令牌：管理员')

    // Retrying the same write now succeeds with the stored Bearer token
    await card.locator('.head button.pill').click()
    await expect(card.locator('.head button.pill')).toHaveText('已禁用')

    expect(pageErrors).toEqual([])
  })
})
