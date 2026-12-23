// Ungoogled Chromium gerenciado pelo Facet (navegador exclusivo dos perfis).
// Suporta Windows (.zip de ungoogled-chromium-windows) e Linux (.tar.xz de ungoogled-chromium-portablelinux).
// Consulta a release mais recente no GitHub (com fallback para versão fixada), valida o SHA-256
// oficial e extrai em vendor/ungoogled-chromium. Sai na hora quando a versão já está extraída.
//
// uso: node scripts/fetch-ungoogled-chromium.mjs [--archive <arquivo> | --zip <arquivo>] [--pinned]
import { execFile } from 'node:child_process'
import { createHash, randomUUID } from 'node:crypto'
import { createReadStream, createWriteStream, existsSync } from 'node:fs'
import fs from 'node:fs/promises'
import path from 'node:path'
import { pipeline } from 'node:stream/promises'
import { Readable } from 'node:stream'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { createInflateRaw } from 'node:zlib'

const execFileAsync = promisify(execFile)

export const PINNED_RELEASES = {
  win32: {
    version: '158.0.8127.36-1.1',
    file: 'ungoogled-chromium_158.0.8127.36-1.1_windows_x64.zip',
    url: 'https://github.com/ungoogled-software/ungoogled-chromium-windows/releases/download/158.0.8127.36-1.1/ungoogled-chromium_158.0.8127.36-1.1_windows_x64.zip',
    sha256: 'bc78b9590881f8ca99aca29288d1b347ffdd689ca8a57384bb0bc113ef687b6b',
    size: 204306715,
  },
  linux: {
    version: '158.0.8127.88-1',
    file: 'ungoogled-chromium-158.0.8127.88-1-x86_64_linux.tar.xz',
    url: 'https://github.com/ungoogled-software/ungoogled-chromium-portablelinux/releases/download/158.0.8127.88-1/ungoogled-chromium-158.0.8127.88-1-x86_64_linux.tar.xz',
    sha256: '96e14c5b5d89fb64730b7d1a42f5df7c9c1f5f863661a97c5db3a84c6d1c4dc6',
    size: 0,
  },
}

export const UNGOOGLED = PINNED_RELEASES.win32

const PLATFORM_CONFIG = {
  win32: {
    repo: 'ungoogled-software/ungoogled-chromium-windows',
    binary: 'chrome.exe',
    matchAsset: (name, arch) => {
      if (!name.endsWith('.zip')) return false
      if (arch === 'arm64') return /arm64/i.test(name)
      return /x64|win64/i.test(name) && !/arm64|x86\.zip$/i.test(name)
    },
  },
  linux: {
    repo: 'ungoogled-software/ungoogled-chromium-portablelinux',
    binary: 'chrome',
    matchAsset: (name, arch) => {
      if (!name.endsWith('.tar.xz')) return false
      if (arch === 'arm64') return /aarch64|arm64/i.test(name)
      return /x86_64|amd64|linux/i.test(name) && !/aarch64|arm64/i.test(name)
    },
  },
}

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), '..')
const vendor = path.join(root, 'vendor')
const target = path.join(vendor, 'ungoogled-chromium')
const marker = path.join(target, 'facet-browser.json')

function argValue(flag) {
  const index = process.argv.indexOf(flag)
  return index !== -1 ? process.argv[index + 1] ?? null : null
}

function escapeRegExp(value) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

async function resolveAssetSha256(release, asset) {
  if (typeof asset.digest === 'string' && /^sha256:[0-9a-f]{64}$/i.test(asset.digest)) {
    return asset.digest.slice('sha256:'.length).toLowerCase()
  }

  const assets = Array.isArray(release.assets) ? release.assets : []
  const shaAsset = assets.find(
    (item) =>
      item.name === `${asset.name}.sha256` ||
      item.name === `${asset.name}.sha256sum` ||
      /sha256sums?/i.test(item.name ?? ''),
  )
  if (shaAsset?.browser_download_url) {
    const res = await fetch(shaAsset.browser_download_url, {
      headers: { 'User-Agent': 'facet-fetch-ungoogled-chromium' },
      signal: AbortSignal.timeout(15_000),
    })
    if (res.ok) {
      const text = await res.text()
      const lineMatch =
        new RegExp(`([0-9a-f]{64})\\s+\\*?${escapeRegExp(asset.name)}`, 'i').exec(text) ??
        /^([0-9a-f]{64})\b/im.exec(text.trim())
      if (lineMatch?.[1]) return lineMatch[1].toLowerCase()
    }
  }

  if (typeof release.body === 'string' && release.body.length > 0) {
    const body = release.body
    const escaped = escapeRegExp(asset.name)
    const match =
      new RegExp(`${escaped}[\\s\\S]{0,400}?\\b([0-9a-f]{64})\\b`, 'i').exec(body) ??
      new RegExp(`\\b([0-9a-f]{64})\\b\\s+\\*?${escaped}`, 'i').exec(body)
    if (match?.[1]) return match[1].toLowerCase()
  }

  return null
}

async function fetchLatestRelease(platform, arch) {
  const cfg = PLATFORM_CONFIG[platform]
  const url = `https://api.github.com/repos/${cfg.repo}/releases/latest`
  const response = await fetch(url, {
    headers: {
      Accept: 'application/vnd.github+json',
      'User-Agent': 'facet-fetch-ungoogled-chromium',
    },
    signal: AbortSignal.timeout(15_000),
  })
  if (!response.ok) {
    throw new Error(`GitHub API HTTP ${response.status} em ${cfg.repo}`)
  }
  const release = await response.json()
  const assets = Array.isArray(release.assets) ? release.assets : []
  const asset = assets.find((item) => typeof item.name === 'string' && cfg.matchAsset(item.name, arch))
  if (!asset || !asset.browser_download_url) {
    throw new Error(`Nenhum asset compatível encontrado na release ${release.tag_name ?? ''}`)
  }
  const sha = await resolveAssetSha256(release, asset)
  if (!sha) {
    throw new Error(`SHA-256 oficial ausente para ${asset.name}`)
  }
  return {
    version: String(release.tag_name || release.name || '').replace(/^v/i, ''),
    file: asset.name,
    url: asset.browser_download_url,
    sha256: sha,
    size: Number(asset.size) || 0,
  }
}

async function resolveRelease(platform, arch) {
  const fallback = PINNED_RELEASES[platform]
  if (process.argv.includes('--pinned')) return fallback
  try {
    return await fetchLatestRelease(platform, arch)
  } catch (error) {
    if (!fallback) throw error
    const msg = error instanceof Error ? error.message : String(error)
    process.stdout.write(`Aviso: falha ao consultar release mais recente (${msg}); usando versão fixada ${fallback.version}.\n`)
    return fallback
  }
}

async function sha256(file) {
  const hash = createHash('sha256')
  await pipeline(createReadStream(file), hash)
  return hash.digest('hex')
}

async function download(release, destination) {
  const mb = release.size > 0 ? ` (${(release.size / 1024 ** 2).toFixed(0)} MB)` : ''
  process.stdout.write(`Baixando ${release.file}${mb}…\n`)
  const response = await fetch(release.url, {
    redirect: 'follow',
    headers: { 'User-Agent': 'facet-fetch-ungoogled-chromium' },
  })
  if (!response.ok || !response.body) throw new Error(`Download falhou: HTTP ${response.status}`)
  const partial = `${destination}.${randomUUID()}.part`
  await pipeline(Readable.fromWeb(response.body), createWriteStream(partial))
  await fs.rename(partial, destination)
}

function findEocdOffset(tail) {
  for (let i = tail.length - 22; i >= 0; i--) {
    if (tail.readUInt32LE(i) === 0x06054b50) {
      const commentLen = tail.readUInt16LE(i + 20)
      if (i + 22 + commentLen === tail.length) return i
    }
  }
  return -1
}

/** Extrai .zip tirando a pasta de cima; recusa caminhos que saiam do destino. */
async function extractZip(file, destination) {
  const fh = await fs.open(file, 'r')
  let count = 0
  try {
    const stat = await fh.stat()
    const tailLen = Math.min(stat.size, 65536 + 22)
    const tail = Buffer.allocUnsafe(tailLen)
    await fh.read(tail, 0, tailLen, stat.size - tailLen)
    const eocdRel = findEocdOffset(tail)
    if (eocdRel < 0) throw new Error('Arquivo zip inválido (EOCD não encontrado)')

    const cdSize = tail.readUInt32LE(eocdRel + 12)
    const cdOffset = tail.readUInt32LE(eocdRel + 16)
    const cdBuf = Buffer.allocUnsafe(cdSize)
    await fh.read(cdBuf, 0, cdSize, cdOffset)

    let pos = 0
    while (pos < cdBuf.length) {
      if (cdBuf.readUInt32LE(pos) !== 0x02014b50) break
      const method = cdBuf.readUInt16LE(pos + 10)
      const compressedSize = cdBuf.readUInt32LE(pos + 20)
      const nameLen = cdBuf.readUInt16LE(pos + 28)
      const extraLen = cdBuf.readUInt16LE(pos + 30)
      const commentLen = cdBuf.readUInt16LE(pos + 32)
      const localHeaderOffset = cdBuf.readUInt32LE(pos + 42)
      const entryName = cdBuf.subarray(pos + 46, pos + 46 + nameLen).toString('utf8')
      pos += 46 + nameLen + extraLen + commentLen

      const parts = entryName.split('/').filter(Boolean)
      const relative = parts.slice(1).join('/')
      const output = path.resolve(destination, relative)
      if (!relative || (output !== destination && !output.startsWith(destination + path.sep))) {
        if (relative) throw new Error(`Caminho inválido no zip: ${entryName}`)
        continue
      }
      if (entryName.endsWith('/')) {
        await fs.mkdir(output, { recursive: true })
        continue
      }

      const lfh = Buffer.allocUnsafe(30)
      await fh.read(lfh, 0, 30, localHeaderOffset)
      if (lfh.readUInt32LE(0) !== 0x04034b50) {
        throw new Error(`Cabeçalho local inválido no zip: ${entryName}`)
      }
      const lfhNameLen = lfh.readUInt16LE(26)
      const lfhExtraLen = lfh.readUInt16LE(28)
      const dataStart = localHeaderOffset + 30 + lfhNameLen + lfhExtraLen

      await fs.mkdir(path.dirname(output), { recursive: true })
      if (compressedSize === 0 && method === 0) {
        await fs.writeFile(output, Buffer.alloc(0))
      } else {
        const readStream = createReadStream(file, {
          start: dataStart,
          end: dataStart + compressedSize - 1,
        })
        if (method === 0) {
          await pipeline(readStream, createWriteStream(output))
        } else if (method === 8) {
          await pipeline(readStream, createInflateRaw(), createWriteStream(output))
        } else {
          throw new Error(`Método de compressão não suportado (${method}) para ${entryName}`)
        }
      }
      count++
    }
  } finally {
    await fh.close()
  }
  return count
}

/** Extrai .tar.xz no Linux validando antes todas as entradas contra path traversal. */
async function extractTarXz(file, destination) {
  const { stdout } = await execFileAsync('tar', ['-tf', file], { maxBuffer: 64 * 1024 * 1024 })
  const entries = stdout.split(/\r?\n/).filter(Boolean)
  for (const entry of entries) {
    if (entry.startsWith('/') || entry.split('/').includes('..')) {
      throw new Error(`Caminho inválido no tar.xz: ${entry}`)
    }
  }
  await fs.mkdir(destination, { recursive: true })
  await execFileAsync('tar', ['-xJf', file, '-C', destination, '--strip-components=1'])
  return entries.length
}

async function main() {
  const platform = process.platform
  const arch = process.arch
  const cfg = PLATFORM_CONFIG[platform]
  if (!cfg) {
    process.stdout.write(`Ungoogled Chromium empacotado suporta Windows e Linux (atual: ${platform}); nada a fazer.\n`)
    return
  }

  const release = await resolveRelease(platform, arch)
  const expectedBinary = path.join(target, cfg.binary)

  try {
    const current = JSON.parse(await fs.readFile(marker, 'utf8'))
    if (current.version === release.version && existsSync(expectedBinary)) return
  } catch {
    /* ainda não extraído */
  }

  await fs.mkdir(vendor, { recursive: true })
  const given = argValue('--archive') ?? argValue('--zip')
  const archive = given ? path.resolve(given) : path.join(vendor, release.file)
  if (!existsSync(archive)) await download(release, archive)

  const digest = await sha256(archive)
  if (digest !== release.sha256.toLowerCase()) {
    if (!given) await fs.rm(archive, { force: true })
    throw new Error(`SHA-256 do arquivo não confere (${digest}); nada foi extraído`)
  }

  const staging = path.join(vendor, `.ungoogled-${randomUUID()}`)
  try {
    const count = archive.endsWith('.zip')
      ? await extractZip(archive, staging)
      : await extractTarXz(archive, staging)

    if (!existsSync(path.join(staging, cfg.binary))) {
      throw new Error(`${cfg.binary} ausente no pacote extraído`)
    }

    await fs.writeFile(
      path.join(staging, 'facet-browser.json'),
      JSON.stringify(
        {
          version: release.version,
          sha256: release.sha256,
          source: release.url,
          platform,
          arch,
        },
        null,
        2,
      ),
    )
    await fs.rm(target, { recursive: true, force: true })
    await fs.rename(staging, target)
    process.stdout.write(
      `Ungoogled Chromium ${release.version} (${platform}): ${count} entradas em ${path.relative(root, target)}\n`,
    )
  } finally {
    await fs.rm(staging, { recursive: true, force: true })
  }

  if (!given) await fs.rm(archive, { force: true })
}

main().catch((error) => {
  console.error(
    'Não foi possível preparar o Ungoogled Chromium:',
    error instanceof Error ? error.message : error,
  )
  process.exit(1)
})
