import type { CSSProperties } from 'react'
import { BROWSER_NAMES, type BrowserKind } from '@shared/constants'
import type { BrowserInfo } from '@shared/schemas/browser'
import { cn } from '@renderer/lib/utils'

/** Marca simples nas cores do navegador (não é o logotipo). */
const MARKS: Record<BrowserKind, CSSProperties> = {
  ungoogled: {
    background:
      'radial-gradient(circle, #e2e8f0 0 28%, transparent 30%), conic-gradient(from 20deg, #1e3a8a, #3b82f6, #93c5fd, #1e3a8a)',
  },
}

export function BrowserMark({ kind, className }: { kind: BrowserKind; className?: string }) {
  return (
    <span
      aria-hidden
      className={cn('inline-block size-3.5 shrink-0 rounded-full', className)}
      style={MARKS[kind]}
    />
  )
}

export function BrowserBadge({ kind, className }: { kind: BrowserKind; className?: string }) {
  return (
    <span className={cn('inline-flex min-w-0 items-center gap-1.5 text-sm', className)}>
      <BrowserMark kind={kind} />
      <span className="truncate">{BROWSER_NAMES[kind]}</span>
    </span>
  )
}

/** "158.0.8127.36" a partir de "Chrome/158.0.8127.36". */
export function browserVersion(info: Pick<BrowserInfo, 'product'> | null | undefined): string | null {
  return /\/([\d.]+)/.exec(info?.product ?? '')?.[1] ?? null
}
