import fs from 'node:fs'
import { chromium, defineConfig, devices } from '@playwright/test'

const liveUrl = process.env.LESSOR_E2E_URL?.trim()
const mockPort = Number(process.env.LESSOR_MOCK_PORT || 18089)
const mockUrl = `http://127.0.0.1:${mockPort}`
const baseURL = liveUrl || mockUrl

function detectChromiumChannel() {
  if (process.env.PLAYWRIGHT_CHANNEL) return process.env.PLAYWRIGHT_CHANNEL
  try {
    if (fs.existsSync(chromium.executablePath())) return undefined
  } catch {
    // fall through to system browser detection
  }
  const chromeCandidates = [
    'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/usr/bin/google-chrome',
    '/usr/bin/google-chrome-stable',
  ]
  if (chromeCandidates.some((p) => fs.existsSync(p))) return 'chrome'
  const edgeCandidates = [
    'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
    'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
  ]
  if (edgeCandidates.some((p) => fs.existsSync(p))) return 'msedge'
  return undefined
}

const channel = detectChromiumChannel()

export default defineConfig({
  testDir: './e2e',
  fullyParallel: false,
  workers: 1,
  retries: process.env.CI ? 1 : 0,
  timeout: 30_000,
  expect: { timeout: 8_000 },
  reporter: [['list']],
  use: {
    baseURL,
    trace: 'on-first-retry',
  },
  projects: [
    {
      name: 'chromium',
      use: {
        ...devices['Desktop Chrome'],
        ...(channel ? { channel } : {}),
      },
    },
  ],
  ...(liveUrl
    ? {}
    : {
        webServer: {
          command: 'node e2e/mock-server.mjs',
          url: `${mockUrl}/healthz`,
          reuseExistingServer: !process.env.CI,
          timeout: 60_000,
          env: {
            ...process.env,
            LESSOR_MOCK_PORT: String(mockPort),
          },
        },
      }),
})
