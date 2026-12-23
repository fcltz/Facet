import { describe, expect, it } from 'vitest'
import { DESKTOP_OS_LIST, OS_LIST } from '@shared/constants'
import { MOBILE_DEVICES } from '@shared/data/mobile-devices'
import {
  buildUaBrands,
  createDefaultFingerprint,
  DEVICE_MEMORY_PRESETS,
  fingerprintKey,
  fingerprintSchema,
  fingerprintV2Schema,
  HARDWARE_CONCURRENCY_PRESETS,
  plausibleHardware,
  SCREEN_PRESETS,
  screenKey,
  type FingerprintCapabilities,
} from '@shared/schemas/fingerprint'

const cap: FingerprintCapabilities = {
  engineMajor: 158,
  product: 'Chrome/158.0.8127.92',
  hostOs: 'windows',
  browser: 'ungoogled',
  nativeUserAgent:
    'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36',
  uaSuffix: '',
  nativeNoise: true,
}

const base = () => createDefaultFingerprint({ os: 'windows', engineMajor: 158, timezone: 'UTC' })

describe('fingerprint v2', () => {
  it('lê v1 como emulação preservando os valores, sem modificar o objeto original', () => {
    const { mode: _mode, ...rest } = base()
    const legacy = { ...rest, version: 1 }
    const parsed = fingerprintSchema.parse(legacy)
    expect(parsed).toEqual({ ...rest, version: 2, mode: 'emulated' })
    expect(legacy.version).toBe(1)
  })

  it('recusa fuso, idioma, coordenadas e área útil incoerentes', () => {
    const invalid = [
      { ...base(), timezone: { mode: 'manual', id: 'Mars/Olympus' } },
      { ...base(), languages: { mode: 'manual', list: ['not a language'] } },
      { ...base(), geolocation: { ...base().geolocation, mode: 'manual' } },
      { ...base(), screen: { ...base().screen, availWidth: 7000 } },
      { ...base(), noise: { canvas: 'off', webgl: 'brave', audio: 'brave' } },
    ]
    for (const value of invalid) expect(fingerprintV2Schema.safeParse(value).success).toBe(false)
  })

  it.each(DESKTOP_OS_LIST)(
    'telas de %s sem repetição e todas comportam a janela padrão (1280 × 800)',
    (os) => {
      const screens = SCREEN_PRESETS[os]
      expect(new Set(screens.map(screenKey)).size).toBe(screens.length)
      for (const screen of screens) {
        expect(screen.availWidth, screenKey(screen)).toBeGreaterThanOrEqual(1280)
        expect(screen.availHeight, screenKey(screen)).toBeGreaterThanOrEqual(720)
      }
      for (const cores of HARDWARE_CONCURRENCY_PRESETS[os]) {
        for (const memory of DEVICE_MEMORY_PRESETS) {
          if (plausibleHardware(cores, memory)) {
            expect(memory === 4 && cores > 8).toBe(false)
          }
        }
      }
    },
  )

  it('chave do hardware: emulação (e v1) tem chave; nativo não', () => {
    const emulated = createDefaultFingerprint({
      mode: 'emulated',
      os: 'linux',
      engineMajor: 158,
      timezone: 'UTC',
      hardwareConcurrency: 8,
    })
    expect(fingerprintKey(emulated)).toBe(
      `linux|${emulated.screen.width}x${emulated.screen.height}|${emulated.screen.availWidth}x${emulated.screen.availHeight}|24|${emulated.screen.pixelRatio}|8|brave|0`,
    )
    expect(fingerprintKey({ ...emulated, mode: 'native' })).toBeNull()
    const { mode: _mode, ...legacy } = emulated
    expect(fingerprintKey(legacy)).toBe(fingerprintKey(emulated))
  })
})

describe('Ungoogled Chromium: marcas das Client Hints e User-Agent', () => {
  it('buildUaBrands sem marca própria gera GREASE + Chromium', () => {
    expect(buildUaBrands(158, '158.0.8127.36', null)).toEqual({
      brands: [
        { brand: 'Not.A/Brand', version: '24' },
        { brand: 'Chromium', version: '158' },
      ],
      fullVersionList: [
        { brand: 'Not.A/Brand', version: '24.0.0.0' },
        { brand: 'Chromium', version: '158.0.8127.36' },
      ],
    })
  })

  it('createDefaultFingerprint usa as marcas sondadas do Ungoogled Chromium quando fornecidas', () => {
    const ungoogledCaps: FingerprintCapabilities = {
      ...cap,
      ...buildUaBrands(158, '158.0.8127.92', null),
    }
    const next = createDefaultFingerprint({
      mode: 'emulated',
      os: 'linux',
      engineMajor: 158,
      timezone: 'UTC',
      browser: ungoogledCaps,
    })
    expect(next.uaData.brands).toEqual(ungoogledCaps.brands)
    expect(next.uaData.fullVersionList).toEqual(ungoogledCaps.fullVersionList)
  })
})

describe('celulares emulados (Android e iOS)', () => {
  it('Android: User-Agent reduzido do Chromium, Client Hints, tela, toque e hardware do aparelho', () => {
    const ungoogledCaps = buildUaBrands(158, '158.0.8127.92', null)
    const device = MOBILE_DEVICES.android[0]!
    const next = createDefaultFingerprint({
      os: 'android',
      engineMajor: 158,
      timezone: 'UTC',
      device: device.id,
      browser: ungoogledCaps,
    })
    expect(fingerprintV2Schema.safeParse(next).success).toBe(true)
    expect(next).toMatchObject({ mode: 'emulated', os: 'android', device: device.id })
    expect(next.userAgent).toBe(
      'Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Mobile Safari/537.36',
    )
    expect(next.uaData).toMatchObject({
      platform: 'Android',
      platformVersion: device.osVersion,
      model: device.model,
      mobile: true,
      architecture: '',
      bitness: '',
    })
    expect(next.uaData.brands).toEqual(ungoogledCaps.brands)
    expect(next.navigator).toEqual({
      platform: 'Linux armv81',
      hardwareConcurrency: device.cores,
      deviceMemory: device.memory,
      maxTouchPoints: 5,
    })
    expect(next.screen).toEqual({
      width: device.screen.width,
      height: device.screen.height,
      availWidth: device.screen.width,
      availHeight: device.screen.height,
      colorDepth: 24,
      pixelRatio: device.screen.pixelRatio,
    })
    expect(fingerprintKey(next)).toMatch(new RegExp(`\\|5\\|${device.id}$`))
  })

  it('iOS: User-Agent do Safari, sem deviceMemory, 4 núcleos e plataforma iPhone', () => {
    const device = MOBILE_DEVICES.ios[0]!
    const next = createDefaultFingerprint({
      os: 'ios',
      engineMajor: 158,
      timezone: 'UTC',
      device: device.id,
    })
    const version = device.osVersion
    expect(next.userAgent).toBe(
      `Mozilla/5.0 (iPhone; CPU iPhone OS ${version.replaceAll('.', '_')} like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/${version} Mobile/15E148 Safari/604.1`,
    )
    expect(next.navigator).toEqual({
      platform: 'iPhone',
      hardwareConcurrency: 4,
      deviceMemory: null,
      maxTouchPoints: 5,
    })
    expect(next.uaData.mobile).toBe(true)
  })

  it('recusa celular sem aparelho válido', () => {
    const android = createDefaultFingerprint({ os: 'android', engineMajor: 158, timezone: 'UTC' })
    const result = fingerprintV2Schema.safeParse({ ...android, device: 'nao-existe' })
    expect(result.success).toBe(false)
    expect(result.error?.issues[0]).toMatchObject({ path: ['device'], message: 'invalidDevice' })
    expect(fingerprintV2Schema.safeParse({ ...android, device: MOBILE_DEVICES.ios[0]!.id }).success).toBe(
      false,
    )
  })

  it('aparelhos do catálogo e OS_LIST: ids únicos e valores coerentes', () => {
    expect(OS_LIST).toEqual(['windows', 'macos', 'linux', 'android', 'ios'])
    for (const os of ['android', 'ios'] as const) {
      const ids = MOBILE_DEVICES[os].map((device) => device.id)
      expect(new Set(ids).size).toBe(ids.length)
      for (const device of MOBILE_DEVICES[os]) {
        expect(device.screen.width).toBeGreaterThanOrEqual(360)
        expect(device.screen.width).toBeLessThanOrEqual(440)
        expect(device.viewportHeight).toBeLessThan(device.screen.height)
        expect(device.memory === null).toBe(os === 'ios')
        expect(device.model === '').toBe(os === 'ios')
      }
    }
  })
})
