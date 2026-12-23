import { spawn, type ChildProcess } from 'node:child_process'
import { cpSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { mkdir, stat } from 'node:fs/promises'
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http'
import { join, resolve } from 'node:path'
import { chromium, expect, test as base } from '@playwright/test'
import type { Browser, BrowserContext, Page } from '@playwright/test'
import type { FacetBridge } from '../../src/shared/ipc/contract'

interface Desktop {
  page: Page
  userData: string
  restart: (extraEnv?: Record<string, string>) => Promise<Page>
}

interface RunningServer {
  url: string
  close: () => Promise<void>
}

function facetTestServerBin(): string {
  return resolve(
    'target',
    'debug',
    process.platform === 'win32' ? 'facet-test-server.exe' : 'facet-test-server',
  )
}

let offlineFacet: string | null = null
function offlineFacetDir(): string {
  if (offlineFacet) return offlineFacet
  const directory = resolve('.tmp-e2e', 'facet-offline')
  rmSync(directory, { recursive: true, force: true })
  cpSync(resolve('resources', 'facet-extension'), directory, { recursive: true })
  const file = join(directory, 'core.js')
  const source = readFileSync(file, 'utf8')
  const patched = source
    .replace('https://www.cloudflare.com/cdn-cgi/trace', 'http://127.0.0.1:9/cdn-cgi/trace')
    .replace('https://speed.cloudflare.com/__down?bytes=', 'http://127.0.0.1:9/__down?bytes=')
  if ((patched.match(/127\.0\.0\.1:9/g) ?? []).length !== 2) {
    throw new Error('Endereços da Facet não encontrados')
  }
  writeFileSync(file, patched)
  offlineFacet = directory
  return directory
}

async function stopChild(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) return
  await new Promise<void>((done) => {
    const timer = setTimeout(() => {
      if (child.exitCode === null) child.kill('SIGKILL')
    }, 5000)
    child.once('exit', () => {
      clearTimeout(timer)
      done()
    })
    child.kill('SIGTERM')
  })
}

async function startFacetServer(
  userData: string,
  extraEnv: Record<string, string> = {},
): Promise<RunningServer> {
  const bin = facetTestServerBin()
  const dist = resolve('out', 'renderer')
  const child = spawn(bin, ['--port', '0', '--dist', dist, '--user-data', userData], {
    stdio: ['ignore', 'pipe', 'pipe'],
    env: {
      ...process.env,
      FACET_TEST_SECRETS: '1',
      FACET_TEST_BUNDLED_BROWSER: 'none',
      FACET_TEST_BUILTIN_EXTENSION_DIR: offlineFacetDir(),
      ...extraEnv,
    },
  })

  let stderr = ''
  let stdout = ''
  child.stderr.on('data', (chunk: Buffer) => {
    stderr += chunk.toString('utf8')
  })

  const url = await new Promise<string>((resolveUrl, rejectUrl) => {
    const timeout = setTimeout(() => {
      void stopChild(child)
      rejectUrl(new Error(`Timeout aguardando facet-test-server.\nstdout:\n${stdout}\nstderr:\n${stderr}`))
    }, 30_000)

    const onExit = (code: number | null, signal: NodeJS.Signals | null) => {
      clearTimeout(timeout)
      rejectUrl(
        new Error(
          `facet-test-server encerrou prematuramente (code=${code}, signal=${signal}).\nstdout:\n${stdout}\nstderr:\n${stderr}`,
        ),
      )
    }

    child.once('exit', onExit)
    child.stdout.on('data', (chunk: Buffer) => {
      stdout += chunk.toString('utf8')
      const match = /^FACET_TEST_SERVER_READY=(http:\/\/127\.0\.0\.1:\d+)$/m.exec(stdout)
      if (match?.[1]) {
        clearTimeout(timeout)
        child.removeListener('exit', onExit)
        resolveUrl(match[1])
      }
    })
  })

  return {
    url,
    close: () => stopChild(child),
  }
}

interface MockS3Server {
  endpoint: string
  objects: Map<string, Buffer>
  close: () => Promise<void>
}

function xmlEscape(value: string): string {
  return value
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&apos;')
}

async function readBody(req: IncomingMessage): Promise<Buffer> {
  const chunks: Buffer[] = []
  for await (const chunk of req) {
    chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
  }
  return Buffer.concat(chunks)
}

async function startMockS3Server(): Promise<MockS3Server> {
  const objects = new Map<string, Buffer>()
  const server = createServer((req: IncomingMessage, res: ServerResponse) => {
    void (async () => {
      const url = new URL(req.url ?? '/', 'http://127.0.0.1')
      const segments = url.pathname.split('/').filter(Boolean)
      const bucket = segments[0] ?? ''
      const key = segments.slice(1).map(decodeURIComponent).join('/')
      const method = req.method ?? 'GET'

      if (!bucket) {
        res.writeHead(404).end()
        return
      }

      if (!key) {
        if (method === 'HEAD') {
          res.writeHead(200).end()
          return
        }
        if (method === 'GET') {
          const prefix = url.searchParams.get('prefix') ?? ''
          const bucketPrefix = `${bucket}/`
          let contents = ''
          for (const [fullKey, data] of objects.entries()) {
            if (!fullKey.startsWith(bucketPrefix)) continue
            const objKey = fullKey.slice(bucketPrefix.length)
            if (!objKey.startsWith(prefix)) continue
            contents += `<Contents><Key>${xmlEscape(objKey)}</Key><LastModified>2026-12-15T00:00:00Z</LastModified><ETag>&quot;mock&quot;</ETag><Size>${data.length}</Size></Contents>`
          }
          const xml = `<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><Name>${xmlEscape(bucket)}</Name><IsTruncated>false</IsTruncated>${contents}</ListBucketResult>`
          res.writeHead(200, { 'content-type': 'application/xml' }).end(xml)
          return
        }
      }

      const fullKey = `${bucket}/${key}`
      if (method === 'PUT') {
        const body = await readBody(req)
        objects.set(fullKey, body)
        res.writeHead(200, { etag: '"mock-etag"' }).end()
        return
      }
      if (method === 'GET') {
        const data = objects.get(fullKey)
        if (!data) {
          res.writeHead(404).end()
          return
        }
        res.writeHead(200, { 'content-length': data.length }).end(data)
        return
      }
      if (method === 'HEAD') {
        const data = objects.get(fullKey)
        if (!data) {
          res.writeHead(404).end()
          return
        }
        res.writeHead(200, { 'content-length': data.length }).end()
        return
      }
      if (method === 'DELETE') {
        objects.delete(fullKey)
        res.writeHead(204).end()
        return
      }
      res.writeHead(405).end()
    })()
  })

  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done))
  const address = server.address()
  if (!address || typeof address === 'string') throw new Error('Porta S3 indisponível')

  return {
    endpoint: `http://127.0.0.1:${address.port}`,
    objects,
    close: () =>
      new Promise<void>((done, fail) => {
        server.closeAllConnections()
        server.close((err) => (err ? fail(err) : done()))
      }),
  }
}

const test = base.extend<{ desktop: Desktop; showWelcome: boolean }>({
  showWelcome: [false, { option: true }],
  desktop: async ({ showWelcome }, use, testInfo) => {
    const userData = testInfo.outputPath('user-data')
    await mkdir(userData, { recursive: true })
    const rendererErrors: string[] = []
    let browser: Browser | undefined
    let context: BrowserContext | undefined
    let server: RunningServer | undefined
    let page: Page | undefined
    let firstLaunch = true

    const launch = async (extraEnv: Record<string, string> = {}): Promise<Page> => {
      server = await startFacetServer(userData, extraEnv)
      browser ??= await chromium.launch()
      context = await browser.newContext({ viewport: { width: 1280, height: 820 } })
      page = await context.newPage()
      page.on('pageerror', (error) => rendererErrors.push(error.message))
      page.on('console', (message) => {
        if (message.type() === 'error') rendererErrors.push(message.text())
      })
      await page.goto(server.url, { waitUntil: 'domcontentloaded' })
      await expect(page.getByTestId('welcome').or(page.getByTestId('sidebar'))).toBeVisible()

      if (!showWelcome) {
        if (firstLaunch) {
          await page.getByTestId('welcome-language-pt-BR').click()
          await page.getByTestId('welcome-next').click()
          await page.getByTestId('welcome-next').click()
          await page.getByTestId('welcome-finish').click()
        }
        await expect(page.getByTestId('sidebar')).toBeVisible()
        await expect(page.getByTestId('new-profile')).toBeVisible()
      }
      if (firstLaunch) {
        firstLaunch = false
        const updated = await page.evaluate(() =>
          (Reflect.get(globalThis, 'api') as FacetBridge).invoke('settings.update', { startPage: '' }),
        )
        expect(updated.ok, JSON.stringify(updated)).toBe(true)
      }
      return page
    }

    const teardownSession = async (): Promise<void> => {
      await context?.close().catch(() => undefined)
      context = undefined
      page = undefined
      await server?.close().catch(() => undefined)
      server = undefined
    }

    try {
      await use({
        page: await launch(),
        userData,
        restart: async (extraEnv) => {
          await teardownSession()
          return launch(extraEnv)
        },
      })
    } finally {
      if (page && !page.isClosed()) {
        await page.screenshot({ path: testInfo.outputPath('last-screen.png') }).catch(() => undefined)
      }
      await teardownSession()
      await browser?.close().catch(() => undefined)
    }
    expect(rendererErrors, 'O renderer não deve registrar erros').toEqual([])
  },
})

const nav = (page: Page, destination: string) =>
  page.locator(`[data-testid="nav-item"][data-page="${destination}"]`)

async function seed(page: Page, count = 1, namePrefix = 'Teste'): Promise<void> {
  const result = await page.evaluate(
    async ({ count: n, namePrefix: prefix }) => {
      const bridge = Reflect.get(globalThis, 'api') as FacetBridge
      return bridge.invoke('profiles.bulkCreate', {
        count: n,
        namePrefix: prefix,
        os: 'windows',
        groupId: null,
        proxyId: null,
        tagIds: [],
      })
    },
    { count, namePrefix },
  )
  expect(result.ok).toBe(true)
  await expect(page.getByTestId('profile-row').first()).toBeVisible()
}

test.describe('boas-vindas', () => {
  test.use({ showWelcome: true })

  test('três idiomas, dois temas, Ungoogled Chromium exclusivo e persistência após reiniciar', async ({
    desktop,
  }) => {
    test.setTimeout(90_000)
    let page = desktop.page
    await expect(page.getByTestId('welcome')).toBeVisible()
    await expect(page.getByTestId('sidebar')).toHaveCount(0)
    await page.keyboard.press('Control+n')
    await page.keyboard.press('Control+,')
    await expect(page.getByTestId('profile-drawer')).toHaveCount(0)

    for (const [language, title] of [
      ['pt-BR', 'Bem-vindo ao Facet'],
      ['en', 'Welcome to Facet'],
      ['es', 'Bienvenido a Facet'],
    ] as const) {
      await page.getByTestId(`welcome-language-${language}`).click()
      await expect(page.locator('html')).toHaveAttribute('lang', language)
      await expect(page.locator('#welcome-title')).toHaveText(title)
    }

    await page.getByTestId('welcome-next').click()
    await page.getByTestId('welcome-theme-light').click()
    await expect(page.locator('html')).not.toHaveClass(/dark/)
    await page.getByTestId('welcome-theme-dark').click()
    await expect(page.locator('html')).toHaveClass(/dark/)

    await page.getByTestId('welcome-next').click()
    await expect(page.getByTestId('welcome-browser-ungoogled')).toBeVisible()
    await expect(page.getByTestId('welcome-browser-brave')).toHaveCount(0)
    await expect(page.getByTestId('welcome-browser-chrome')).toHaveCount(0)
    await expect(page.getByTestId('welcome-browser-opera')).toHaveCount(0)

    await page.getByTestId('welcome-detect').click()
    await expect(page.getByTestId('welcome-browser-ungoogled-status')).not.toContainText(
      /Verificando|Checking|Comprobando/,
      { timeout: 30_000 },
    )

    await page.getByTestId('welcome-finish').click()
    await expect(page.getByTestId('sidebar')).toBeVisible()
    await expect(page.getByTestId('welcome')).toHaveCount(0)

    page = await desktop.restart()
    await expect(page.getByTestId('welcome')).toHaveCount(0)
    await expect(page.getByTestId('new-profile')).toHaveText('Nuevo perfil')
    await expect(page.locator('html')).toHaveClass(/dark/)
    const settings = await page.evaluate(() =>
      (Reflect.get(globalThis, 'api') as FacetBridge).invoke('settings.get'),
    )
    expect(settings).toMatchObject({
      ok: true,
      data: {
        language: 'es',
        theme: 'dark',
        defaultBrowser: 'ungoogled',
        onboardingCompleted: true,
      },
    })
  })

  test('abertura interrompida mantém idioma e tema e continua exigindo a conclusão', async ({ desktop }) => {
    let page = desktop.page
    await page.getByTestId('welcome-language-es').click()
    await page.getByTestId('welcome-next').click()
    await page.getByTestId('welcome-theme-light').click()
    await expect(page.locator('html')).not.toHaveClass(/dark/)

    page = await desktop.restart()
    await expect(page.getByTestId('welcome')).toBeVisible()
    await expect(page.getByTestId('welcome-language-es')).toHaveAttribute('aria-checked', 'true')
    await expect(page.locator('html')).toHaveAttribute('lang', 'es')
    await expect(page.locator('html')).not.toHaveClass(/dark/)
    await page.getByTestId('welcome-next').click()
    await expect(page.getByTestId('welcome-theme-light')).toHaveAttribute('aria-checked', 'true')

    const settings = await page.evaluate(() =>
      (Reflect.get(globalThis, 'api') as FacetBridge).invoke('settings.get'),
    )
    expect(settings).toMatchObject({ ok: true, data: { onboardingCompleted: false } })
  })
})

test('inicia vazio, mantém o isolamento do renderer e filtra 120 perfis persistentes', async ({
  desktop,
}) => {
  const { page } = desktop
  await expect(page.getByTestId('nav-item')).toHaveCount(6)
  await expect(page.getByTestId('profile-row')).toHaveCount(0)

  const isolation = await page.evaluate(async () => {
    const api = Reflect.get(globalThis, 'api') as {
      invoke: (channel: string, input?: unknown) => Promise<unknown>
    }
    const unknown = await api.invoke('canal.desconhecido')
    return {
      require: typeof Reflect.get(globalThis, 'require'),
      process: typeof Reflect.get(globalThis, 'process'),
      tauri: typeof Reflect.get(globalThis, '__TAURI__'),
      frozen: Object.isFrozen(api),
      unknown,
    }
  })
  expect(isolation).toEqual({
    require: 'undefined',
    process: 'undefined',
    tauri: 'undefined',
    frozen: true,
    unknown: {
      ok: false,
      error: expect.objectContaining({ code: 'UNKNOWN_CHANNEL' }),
    },
  })

  await seed(page, 120)
  await expect(page.getByRole('table')).toHaveAttribute('aria-rowcount', '120')

  const name = await page.getByTestId('profile-name').first().innerText()
  await page.getByTestId('profiles-search').fill(name)
  await expect(page.getByTestId('profile-row')).toHaveCount(1)
  await expect(page.getByTestId('profile-name')).toHaveText(name)

  await page.getByTestId('profiles-search').fill('sem-resultado-e2e-9c15')
  await expect(page.getByText('Nada encontrado', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: 'Limpar busca e filtros', exact: true }).click()
  await expect(page.getByRole('table')).toHaveAttribute('aria-rowcount', '120')

  const restarted = await desktop.restart()
  await expect(restarted.getByRole('table')).toHaveAttribute('aria-rowcount', '120')
})

test('valida, cria e edita um perfil pelo drawer (desktop e mobile fingerprint)', async ({ desktop }) => {
  const { page } = desktop
  await seed(page, 3)

  await page.getByTestId('new-profile').click()
  await expect(page.getByTestId('profile-drawer').getByRole('tab')).toHaveCount(6)
  await page.getByTestId('drawer-submit').click()
  await expect(page.getByTestId('profile-name-input')).toHaveAttribute('aria-invalid', 'true')
  await page.getByTestId('profile-name-input').fill('Perfil E2E')

  await page.getByTestId('drawer-tab-fingerprint').click()
  await expect(page.getByTestId('fingerprint-tab')).toBeVisible()
  await expect(page.getByTestId('fingerprint-mode')).toHaveText('Emulação')
  await expect(page.getByTestId('fingerprint-generate')).toBeEnabled()
  await expect(page.getByTestId('fp-memory')).toHaveText(/^[48] GB$/)
  await page.getByTestId('fingerprint-generate').click()
  await expect(page.getByTestId('fingerprint-generate')).toBeEnabled()

  await page.getByTestId('drawer-submit').click()
  await expect(page.getByTestId('profile-drawer')).toBeHidden()

  await page.getByTestId('profiles-search').fill('Perfil E2E')
  await expect(page.getByTestId('profile-name')).toHaveText('Perfil E2E')

  // Edita nome e alterna para Android para validar fingerprint mobile
  await page.getByTestId('profile-name').click()
  await page.getByTestId('profile-name-input').fill('Perfil E2E editado')
  await page.getByTestId('os-android').click()
  await page.getByTestId('drawer-tab-fingerprint').click()
  await expect(page.getByTestId('fp-device')).toBeVisible()
  await expect(page.getByTestId('fp-device-summary')).toBeVisible()
  await page.getByTestId('fingerprint-generate').click()
  await expect(page.getByTestId('fingerprint-generate')).toBeEnabled()

  await page.getByTestId('drawer-submit').click()
  await expect(page.getByTestId('profile-drawer')).toBeHidden()
  await expect(page.getByTestId('profile-name')).toHaveText('Perfil E2E editado')
})

test('perfis editáveis: tags, grupo e abas com filtros e persistência', async ({ desktop }) => {
  test.setTimeout(90_000)
  const { page } = desktop
  await seed(page, 3)

  const ids = await page.evaluate(async () => {
    const api = Reflect.get(globalThis, 'api') as FacetBridge
    const list = await api.invoke('profiles.list', { scope: 'active' })
    const a = await api.invoke('groups.create', { name: 'Clientes A', color: '#5B5BF7' })
    const b = await api.invoke('groups.create', { name: 'Clientes B', color: '#5B5BF7' })
    await api.invoke('groups.create', { name: 'Grupo vazio', color: '#5B5BF7' })
    const tag = await api.invoke('tags.create', { name: 'QA existente', color: '#5B5BF7' })
    if (!list.ok || !a.ok || !b.ok || !tag.ok) throw new Error('Não criou os dados do teste')
    const [first, second] = list.data
    if (!first || !second) throw new Error('Perfis ausentes')
    await api.invoke('profiles.update', {
      id: first.id,
      patch: { groupId: a.data.id, tagIds: [tag.data.id] },
    })
    await api.invoke('profiles.update', { id: second.id, patch: { groupId: b.data.id } })
    return { first: first.id }
  })

  const row = page.locator(`[data-profile-id="${ids.first}"]`)
  await expect(page.getByTestId('group-tab')).toHaveCount(2)
  await row.getByTestId('inline-tags').click()
  const popup = page.locator('[data-slot="popover-content"]')
  await popup.getByRole('combobox').fill('Nova inline')
  await popup.getByRole('option').filter({ hasText: 'Nova inline' }).click()
  await expect(row.getByTestId('inline-tags')).toHaveAttribute('title', /Nova inline/)
  await expect(popup.getByRole('combobox')).toBeEnabled()
  await popup.getByRole('combobox').fill('QA existente')
  await popup.getByRole('option').filter({ hasText: 'QA existente' }).click()
  await expect(row.getByTestId('inline-tags')).not.toHaveAttribute('title', /QA existente/)
  await page.keyboard.press('Escape')

  await row.getByTestId('inline-group').click()
  await expect(page.getByRole('listbox').locator('input')).toHaveCount(0)
  await page.getByRole('option', { name: 'Clientes B', exact: true }).click()
  await expect(row.getByTestId('inline-group')).toContainText('Clientes B')
  await expect(page.getByTestId('group-tab')).toHaveCount(1)
  await page.getByTestId('group-tab').click()
  await expect(page.getByTestId('profile-row')).toHaveCount(2)

  await row.getByTestId('inline-group').click()
  await page.getByRole('option', { name: 'Sem grupo', exact: true }).click()
  await expect(page.getByTestId('profile-row')).toHaveCount(1)
  await page.getByTestId('inline-group').click()
  await page.getByRole('option', { name: 'Sem grupo', exact: true }).click()
  await expect(page.getByTestId('group-tab-all')).toHaveAttribute('aria-pressed', 'true')
  await expect(page.getByTestId('profile-row')).toHaveCount(3)

  const reopened = await desktop.restart()
  const saved = reopened.locator(`[data-profile-id="${ids.first}"]`)
  await expect(saved.getByTestId('inline-tags')).toContainText('Nova inline')
  await expect(saved.getByTestId('inline-group')).toContainText('Sem grupo')
})

test('view dos perfis: ocultar, redimensionar, reabrir e restaurar o padrão', async ({ desktop }) => {
  test.setTimeout(90_000)
  const { page } = desktop
  await seed(page, 3)

  const header = page.locator('[role="columnheader"][data-column="name"]')
  const previous = await header.boundingBox()
  const grip = await page.getByTestId('resize-name').boundingBox()
  if (!previous || !grip) throw new Error('Cabeçalho ausente')

  await page.mouse.move(grip.x + grip.width / 2, grip.y + grip.height / 2)
  await page.mouse.down()
  await page.mouse.move(grip.x + grip.width / 2 + 150, grip.y + grip.height / 2, { steps: 12 })
  await page.mouse.up()
  await expect.poll(async () => (await header.boundingBox())!.width).toBeGreaterThan(previous.width + 140)
  const width = (await header.boundingBox())!.width

  await page.getByTestId('profile-view').click()
  for (const column of ['serial', 'group', 'tags', 'proxy', 'system', 'lastOpened']) {
    await page.getByTestId(`view-${column}`).click()
    await expect(page.locator(`[role="columnheader"][data-column="${column}"]`)).toHaveCount(0)
  }
  await page.keyboard.press('Escape')
  await expect(page.getByRole('columnheader')).toHaveCount(5)

  await expect
    .poll(async () => {
      const result = await page.evaluate(() =>
        (Reflect.get(globalThis, 'api') as FacetBridge).invoke('settings.get'),
      )
      return result.ok ? result.data.profileTable.hidden.length : -1
    })
    .toBe(6)

  const reopened = await desktop.restart()
  await expect(reopened.getByRole('columnheader')).toHaveCount(5)
  const savedHeader = reopened.locator('[role="columnheader"][data-column="name"]')
  expect((await savedHeader.boundingBox())!.width).toBeCloseTo(width, 0)

  await reopened.getByTestId('profile-view').click()
  await reopened.getByTestId('view-reset').click()
  await expect(reopened.getByRole('columnheader')).toHaveCount(11)

  const alignment = await reopened.getByTestId('profiles-table').evaluate((table) => {
    const headers = [...table.querySelectorAll('[role="columnheader"][data-column]')]
    const firstRow = table.querySelector('[data-testid="profile-row"]')!
    return headers.every((colHeader) => {
      const cell = firstRow.querySelector(`[data-column="${colHeader.getAttribute('data-column')}"]`)!
      return Math.abs(colHeader.getBoundingClientRect().width - cell.getBoundingClientRect().width) < 1
    })
  })
  expect(alignment).toBe(true)
})

test('proxies: criação, edição e importação em massa', async ({ desktop }) => {
  const { page } = desktop
  await nav(page, 'proxies').click()
  await expect(page.getByTestId('proxy-row')).toHaveCount(0)

  await page.getByTestId('proxy-add').click()
  await expect(page.getByTestId('proxy-form')).toBeVisible()
  await page.getByTestId('proxy-form-host').fill('127.0.0.1')
  await page.getByTestId('proxy-form-port').fill('18080')
  await page.getByTestId('proxy-form-name').fill('Proxy E2E')
  await page.getByTestId('proxy-form-submit').click()
  await expect(page.getByTestId('proxy-form')).toBeHidden()
  await expect(page.getByTestId('proxy-row')).toHaveCount(1)
  await expect(page.getByTestId('proxy-endpoint')).toHaveText('Proxy E2E')

  await page.getByTestId('proxy-endpoint').click()
  await expect(page.getByTestId('proxy-form')).toBeVisible()
  await page.getByTestId('proxy-form-name').fill('Proxy E2E Editado')
  await page.getByTestId('proxy-form-port').fill('18081')
  await page.getByTestId('proxy-form-submit').click()
  await expect(page.getByTestId('proxy-form')).toBeHidden()
  await expect(page.getByTestId('proxy-endpoint')).toHaveText('Proxy E2E Editado')

  await page.getByTestId('proxy-import').click()
  await expect(page.getByTestId('import-dialog')).toBeVisible()
  await page.locator('#proxy-import-check').uncheck()
  await page
    .getByTestId('import-text')
    .fill('198.51.100.10:8080\nsocks5://user1:pass1@198.51.100.11:1080')
  await expect(page.getByTestId('import-summary')).toContainText('2 válidos')
  await page.getByTestId('import-submit').click()
  await expect(page.getByTestId('import-dialog')).toBeHidden()
  await expect(page.getByTestId('proxy-row')).toHaveCount(3)
})

test('cloud sync S3 opcional pela UI: configurar, testar conexão, enviar e listar remotos', async ({
  desktop,
}) => {
  test.setTimeout(120_000)
  const { page } = desktop
  const s3 = await startMockS3Server()
  try {
    await seed(page, 1, 'Cloud UI')
    await nav(page, 'settings').click()

    await page.getByTestId('cloud-enabled').click()
    await page.getByTestId('cloud-endpoint').fill(s3.endpoint)
    await page.getByTestId('cloud-bucket').fill('facet-e2e')
    await page.getByTestId('cloud-region').fill('us-east-1')
    await page.getByTestId('cloud-prefix').fill('ui-e2e')
    await page.getByTestId('cloud-access-key').fill('AKIA_UI_E2E')
    await page.getByTestId('cloud-secret-key').fill('secret-ui-e2e')
    await page.getByTestId('cloud-encrypt').click()

    await page.getByTestId('cloud-save').click()
    await expect(page.getByTestId('cloud-save')).toBeDisabled()

    await page.getByTestId('cloud-test').click()
    await expect(page.getByTestId('cloud-test-result')).toContainText(/Conexão S3 verificada.*ms/)

    await page.getByTestId('cloud-push').click()
    await expect(page.getByTestId('cloud-state')).toContainText('1 perfil(is) sincronizado(s)', {
      timeout: 30_000,
    })
    expect(s3.objects.size).toBeGreaterThanOrEqual(2)

    await page.getByTestId('cloud-manage-remote').click()
    const dialog = page.getByTestId('cloud-remote-dialog')
    await expect(dialog).toBeVisible()
    await expect(dialog).toContainText('Cloud UI 01')
    await dialog.getByRole('button', { name: 'Fechar', exact: true }).click()
    await expect(dialog).toBeHidden()
  } finally {
    await s3.close()
  }
})

test('backup: restaura após reiniciar via FACET_TEST_DIALOG_PATH e preserva o estado anterior', async ({
  desktop,
}) => {
  test.setTimeout(90_000)
  let page = desktop.page
  await seed(page)
  await nav(page, 'settings').click()
  await page.getByTestId('backup-run').click()
  await expect(page.getByTestId('backup-state')).toContainText('Último backup:', { timeout: 30_000 })

  const state = await page.evaluate(() =>
    (Reflect.get(globalThis, 'api') as FacetBridge).invoke('settings.get'),
  )
  if (!state.ok || !state.data.backupState.lastFile) throw new Error('Backup ausente')
  const backupFile = join(desktop.userData, 'backups', state.data.backupState.lastFile)

  await page.evaluate(async () => {
    const bridge = Reflect.get(globalThis, 'api') as FacetBridge
    const list = await bridge.invoke('profiles.list', { scope: 'active' })
    if (list.ok) {
      await bridge.invoke('profiles.update', {
        id: list.data[0]!.id,
        patch: { name: 'Depois do backup' },
      })
    }
  })

  // Reinicia com FACET_TEST_DIALOG_PATH apontando para o .zip do backup para acionar backup.pickRestore pela UI
  page = await desktop.restart({ FACET_TEST_DIALOG_PATH: backupFile })
  await expect(page.getByTestId('profile-name')).toHaveText('Depois do backup')

  await nav(page, 'settings').click()
  await page.getByTestId('backup-restore-pick').click()
  await expect(page.getByTestId('backup-restore-dialog')).toBeVisible()
  await page.getByTestId('backup-restore-confirm').click()
  await expect(page.getByTestId('backup-restore-dialog').getByRole('status')).toBeVisible()

  const restarted = await desktop.restart()
  await expect(restarted.getByTestId('profile-name')).not.toContainText('Depois do backup')
  await expect(restarted.getByTestId('profile-row')).toHaveCount(1)
  expect((await stat(join(desktop.userData, 'pre-restore', 'data', 'facet.sqlite'))).size).toBeGreaterThan(0)
})
