import { describe, expect, it } from 'vitest'
import { BROWSER_KINDS, DEFAULT_BROWSER } from '@shared/constants'
import { EVENT_CHANNELS, INVOKE_CHANNELS } from '@shared/ipc/channels'
import { ipcContract } from '@shared/ipc/contract'
import type { BrowserUpdateStatus } from '@shared/schemas/browser'
import {
  cloudConfigureSchema,
  cloudSyncConfigSchema,
  DEFAULT_CLOUD_SYNC_CONFIG,
} from '@shared/schemas/cloud'
import { browserKindSchema } from '@shared/schemas/common'
import { appSettingsSchema, DEFAULT_SETTINGS } from '@shared/schemas/settings'

describe('contrato IPC', () => {
  it('a allowlist do preload é exatamente o conjunto de canais do contrato', () => {
    expect(new Set(Object.keys(ipcContract))).toEqual(new Set(INVOKE_CHANNELS))
    expect(INVOKE_CHANNELS).toHaveLength(Object.keys(ipcContract).length)
  })

  it('todo canal tem schema Zod de entrada', () => {
    for (const channel of INVOKE_CHANNELS) {
      expect(typeof ipcContract[channel].input.safeParse, channel).toBe('function')
    }
  })

  it('canais e eventos não se repetem', () => {
    expect(new Set(INVOKE_CHANNELS).size).toBe(INVOKE_CHANNELS.length)
    expect(new Set(EVENT_CHANNELS).size).toBe(EVENT_CHANNELS.length)
    expect(EVENT_CHANNELS).toContain('browser.updateProgress')
    expect(EVENT_CHANNELS).toContain('cloud.changed')
  })

  it('suporta exclusivamente Ungoogled Chromium nos schemas', () => {
    expect(BROWSER_KINDS).toEqual(['ungoogled'])
    expect(DEFAULT_BROWSER).toBe('ungoogled')
    expect(browserKindSchema.safeParse('ungoogled').success).toBe(true)
    for (const legacy of ['brave', 'chrome', 'opera']) {
      expect(browserKindSchema.safeParse(legacy).success, legacy).toBe(false)
    }
    expect(appSettingsSchema.safeParse(DEFAULT_SETTINGS).success).toBe(true)
    expect(DEFAULT_SETTINGS.browserPaths).toEqual({ ungoogled: '' })
    expect(DEFAULT_SETTINGS.browserAutoUpdate).toBe(true)
  })

  it('IDs de extensão e entrada da Chrome Web Store são validados no contrato', () => {
    const id = 'a'.repeat(32)
    expect(ipcContract['extensions.refresh'].input.safeParse({ id }).success).toBe(true)
    expect(ipcContract['extensions.refresh'].input.safeParse({ id: 'q'.repeat(32) }).success).toBe(false)
    expect(ipcContract['extensions.importWebStore'].input.safeParse({ input: id }).success).toBe(true)
    expect(
      ipcContract['extensions.importWebStore'].input.safeParse({ input: 'https://exemplo.com' }).success,
    ).toBe(false)
    expect(
      ipcContract['extensions.setConfig'].input.safeParse({
        id,
        config: { area: 'local', mode: 'once', json: '[1,2]' },
        reapply: false,
      }).success,
    ).toBe(false)
    expect(
      ipcContract['extensions.assign'].input.safeParse({
        extensionId: id,
        profileIds: 'allActive',
        enabled: true,
      }).success,
    ).toBe(true)
  })

  it('criação em massa aceita páginas iniciais http/https (opcionais) e recusa o resto', () => {
    const base = { count: 2, namePrefix: 'Lote', os: 'windows', groupId: null, proxyId: null, tagIds: [] }
    const input = ipcContract['profiles.bulkCreate'].input
    expect(input.safeParse(base).success).toBe(true)
    expect(input.safeParse({ ...base, startupUrls: [] }).success).toBe(true)
    expect(input.safeParse({ ...base, startupUrls: ['https://browserscan.net/'] }).success).toBe(true)
    for (const url of ['browserscan.net', 'javascript:alert(1)', 'file:///C:/Windows/win.ini'])
      expect(input.safeParse({ ...base, startupUrls: [url] }).success, url).toBe(false)
    expect(ipcContract['fingerprint.generate'].input.safeParse({ os: 'windows', fresh: true }).success).toBe(
      true,
    )
  })

  it('valida opções de abertura e recusa flags reservadas', () => {
    const result = ipcContract['profiles.create'].input.safeParse({
      name: 'Teste',
      os: 'windows',
      groupId: null,
      proxyId: null,
      tagIds: [],
      color: null,
      notes: '',
      launchOptions: {
        startupUrls: [],
        window: null,
        restoreTabs: false,
        extraArgs: ['--proxy-server=1.2.3.4:80'],
      },
    })
    expect(result.success).toBe(false)
    if (!result.success) {
      expect(result.error.issues[0]?.message).toBe('reservedArg')
    }
  })

  it('canais sem entrada aceitam chamada sem argumento', () => {
    for (const channel of [
      'app.getInfo',
      'settings.get',
      'groups.list',
      'proxies.list',
      'proxies.cancelCheck',
      'extensions.list',
      'settings.getGeoIpToken',
      'runtime.statuses',
      'browser.updateStatus',
      'browser.checkUpdate',
      'browser.installUpdate',
      'cloud.getStatus',
      'cloud.test',
      'cloud.listRemote',
    ] as const) {
      expect(ipcContract[channel].input.safeParse(undefined).success, channel).toBe(true)
    }
  })
})

describe('schemas de Cloud Sync e Browser Updater', () => {
  it('cloudSyncConfigSchema valida configuração padrão, URLs http/https e recusa endpoints inválidos', () => {
    expect(cloudSyncConfigSchema.parse(DEFAULT_CLOUD_SYNC_CONFIG)).toEqual(DEFAULT_CLOUD_SYNC_CONFIG)
    expect(
      cloudSyncConfigSchema.parse({
        ...DEFAULT_CLOUD_SYNC_CONFIG,
        enabled: true,
        endpoint: '  http://127.0.0.1:9000  ',
        bucket: ' facet-bucket ',
        region: ' us-east-1 ',
        prefix: ' team-a ',
        accessKeyId: ' AKIA ',
      }),
    ).toMatchObject({
      enabled: true,
      endpoint: 'http://127.0.0.1:9000',
      bucket: 'facet-bucket',
      region: 'us-east-1',
      prefix: 'team-a',
      accessKeyId: 'AKIA',
    })
    for (const bad of ['ftp://s3.example.com', 's3.example.com', 'javascript:alert(1)']) {
      expect(
        cloudSyncConfigSchema.safeParse({ ...DEFAULT_CLOUD_SYNC_CONFIG, endpoint: bad }).success,
        bad,
      ).toBe(false)
    }
  })

  it('cloudConfigureSchema e canais cloud.* validam segredos, jobId e IDs', () => {
    const validPayload = {
      config: {
        ...DEFAULT_CLOUD_SYNC_CONFIG,
        enabled: true,
        endpoint: 'https://account.r2.cloudflarestorage.com',
        bucket: 'facet',
        accessKeyId: 'key',
      },
      secretAccessKey: { mode: 'set' as const, value: 'secret' },
      encryptionPassword: { mode: 'keep' as const },
    }
    expect(cloudConfigureSchema.safeParse(validPayload).success).toBe(true)
    expect(ipcContract['cloud.configure'].input.safeParse(validPayload).success).toBe(true)
    expect(
      cloudConfigureSchema.safeParse({
        ...validPayload,
        secretAccessKey: { mode: 'set', value: '' },
      }).success,
    ).toBe(false)

    const jobId = '7f1c2a4e-1b2c-4d3e-8f90-123456789abc'
    const profileId = '9a1c2a4e-1b2c-4d3e-8f90-123456789def'
    expect(ipcContract['cloud.push'].input.safeParse({ jobId }).success).toBe(true)
    expect(ipcContract['cloud.pull'].input.safeParse({ jobId, ids: [profileId] }).success).toBe(true)
    expect(ipcContract['cloud.deleteRemote'].input.safeParse({ ids: [profileId] }).success).toBe(true)
    expect(ipcContract['cloud.deleteRemote'].input.safeParse({ ids: [] }).success).toBe(false)
  })

  it('BrowserUpdateStatus reflete o contrato do atualizador do navegador', () => {
    const status: BrowserUpdateStatus = {
      installedVersion: '158.0.8127.92',
      latestVersion: '159.0.8200.10',
      updateAvailable: true,
      updating: false,
      progress: null,
      autoUpdate: true,
      lastCheckedAt: 1_700_000_000_000,
      error: null,
    }
    expect(status.updateAvailable).toBe(true)
    expect(status.autoUpdate).toBe(true)
    expect(ipcContract['browser.updateStatus'].input.safeParse(undefined).success).toBe(true)
    expect(ipcContract['browser.checkUpdate'].input.safeParse(undefined).success).toBe(true)
    expect(ipcContract['browser.installUpdate'].input.safeParse(undefined).success).toBe(true)
  })
})
