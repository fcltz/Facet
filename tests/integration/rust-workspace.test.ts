import { execFile } from 'node:child_process'
import { promisify } from 'node:util'
import { describe, expect, it } from 'vitest'

const execFileAsync = promisify(execFile)

describe('Rust workspace suite', () => {
  it(
    'executa cargo test --workspace com FACET_TEST_SECRETS=1',
    async () => {
      const { stdout, stderr } = await execFileAsync('cargo', ['test', '--workspace'], {
        cwd: process.cwd(),
        env: {
          ...process.env,
          FACET_TEST_SECRETS: '1',
        },
        maxBuffer: 20 * 1024 * 1024,
        timeout: 300_000,
      })

      const combined = `${stdout}\n${stderr}`
      expect(combined).toContain('test result: ok.')
    },
    300_000,
  )
})
