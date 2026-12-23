import { Download, LoaderCircle, RefreshCw } from 'lucide-react'
import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { toast } from 'sonner'
import type { BrowserUpdateStatus } from '@shared/schemas/browser'
import { appSettingsSchema, DEFAULT_SETTINGS } from '@shared/schemas/settings'
import { Button } from '@renderer/components/ui/button'
import { Input } from '@renderer/components/ui/input'
import { Switch } from '@renderer/components/ui/switch'
import { useIpcEvent } from '@renderer/hooks/use-ipc-event'
import { formatDateTime } from '@renderer/lib/format'
import { invoke, toastError } from '@renderer/lib/ipc'
import { useBrowser, useSettingsStore } from '@renderer/stores/settings.store'
import { BrowserBadge, browserVersion } from './BrowserBadge'
import { Field } from './Field'

/** Página que os perfis abrem quando não têm URLs iniciais nem abas a restaurar. */
function StartPageField() {
  const { t } = useTranslation()
  const current = useSettingsStore((s) => s.settings.startPage)
  const apply = useSettingsStore((s) => s.apply)
  const [draft, setDraft] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const parsed = appSettingsSchema.shape.startPage.safeParse(draft ?? current)
  const error = draft !== null && !parsed.success ? parsed.error.issues[0]?.message : undefined
  const changed = parsed.success && parsed.data !== current
  const save = async (value: string): Promise<void> => {
    setSaving(true)
    try {
      apply(await invoke('settings.update', { startPage: value }))
      setDraft(null)
      toast.success(t('settings.startPageSaved'))
    } catch (failure) {
      toastError(failure)
    } finally {
      setSaving(false)
    }
  }
  return (
    <Field
      label={t('settings.startPage')}
      htmlFor="settings-start-page"
      hint={t('settings.startPageHint')}
      error={error}
    >
      <form
        className="flex max-w-xl flex-wrap gap-2"
        onSubmit={(event) => {
          event.preventDefault()
          if (parsed.success && changed) void save(parsed.data)
        }}
      >
        <Input
          id="settings-start-page"
          data-testid="settings-start-page"
          className="min-w-64 flex-1"
          inputMode="url"
          autoComplete="off"
          spellCheck={false}
          placeholder="about:blank"
          value={draft ?? current}
          onChange={(event) => setDraft(event.target.value)}
          aria-invalid={error ? true : undefined}
          disabled={saving}
        />
        <Button
          type="submit"
          variant="outline"
          disabled={saving || !changed}
          data-testid="settings-start-page-save"
        >
          {saving && <LoaderCircle className="animate-spin" />}
          {t('common.save')}
        </Button>
        {current !== DEFAULT_SETTINGS.startPage && (
          <Button
            type="button"
            variant="ghost"
            disabled={saving}
            onClick={() => void save(DEFAULT_SETTINGS.startPage)}
          >
            {t('settings.startPageDefault')}
          </Button>
        )}
      </form>
    </Field>
  )
}

export function BrowserSettings() {
  const { t } = useTranslation()
  const info = useBrowser('ungoogled')
  const setBrowser = useSettingsStore((s) => s.setBrowser)
  const setBrowsers = useSettingsStore((s) => s.setBrowsers)
  const autoUpdate = useSettingsStore((s) => s.settings.browserAutoUpdate)
  const update = useSettingsStore((s) => s.update)
  const [busy, setBusy] = useState<'detect' | 'select' | 'check' | 'install' | null>(null)
  const [updateStatus, setUpdateStatus] = useState<BrowserUpdateStatus | null>(null)

  useEffect(() => {
    let alive = true
    void invoke('browser.updateStatus')
      .then((status) => {
        if (alive) setUpdateStatus(status)
      })
      .catch(() => undefined)
    return () => {
      alive = false
    }
  }, [])

  useIpcEvent('browser.updateProgress', (status) => setUpdateStatus(status))

  const act = async (mode: 'detect' | 'select'): Promise<void> => {
    setBusy(mode)
    try {
      const result =
        mode === 'detect'
          ? await invoke('browser.detect', { kind: 'ungoogled' })
          : await invoke('browser.selectExecutable', { kind: 'ungoogled' })
      if (result) {
        setBrowser(result)
        if (!result.available) toast.error(result.error ?? t('browsers.notInstalled'))
      }
    } catch (error) {
      toastError(error)
    } finally {
      setBusy(null)
    }
  }

  const checkUpdate = async (): Promise<void> => {
    setBusy('check')
    try {
      const next = await invoke('browser.checkUpdate')
      setUpdateStatus(next)
      if (!next.updateAvailable && !next.error) {
        toast.success(t('browsers.upToDate'))
      }
    } catch (error) {
      toastError(error)
    } finally {
      setBusy(null)
    }
  }

  const installUpdate = async (): Promise<void> => {
    setBusy('install')
    try {
      const next = await invoke('browser.installUpdate')
      setUpdateStatus(next)
      setBrowsers(await invoke('browser.getInfo'))
      toast.success(t('browsers.updateInstalled'))
    } catch (error) {
      toastError(error)
    } finally {
      setBusy(null)
    }
  }

  const version = browserVersion(info) ?? updateStatus?.installedVersion ?? null
  const updating = Boolean(updateStatus?.updating) || busy === 'install'
  const progressPercent =
    updateStatus?.progress !== null && updateStatus?.progress !== undefined
      ? Math.max(0, Math.min(100, Math.round(updateStatus.progress)))
      : null

  return (
    <div className="grid gap-4">
      <div className="grid gap-4 rounded-lg border p-4" data-testid="browser-ungoogled">
        <div className="grid gap-3 sm:grid-cols-[1fr_auto] sm:items-center">
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-2">
              <BrowserBadge kind="ungoogled" className="font-medium" />
              <span
                className={
                  info?.available && !info.checking
                    ? 'text-xs text-success'
                    : 'text-xs text-muted-foreground'
                }
                data-testid="browser-ungoogled-status"
              >
                {info?.checking
                  ? t('browsers.checking')
                  : info?.available
                    ? [version, info.source ? t(`browsers.source.${info.source}`) : null]
                        .filter(Boolean)
                        .join(' · ')
                    : t('browsers.notInstalled')}
              </span>
            </div>
            {info?.executablePath && (
              <p
                className="mt-1 truncate font-mono text-xs text-muted-foreground"
                title={info.executablePath}
              >
                {info.executablePath}
              </p>
            )}
            {!info?.available && !info?.checking && info?.error && (
              <p className="mt-1 text-xs break-words text-muted-foreground">{info.error}</p>
            )}
          </div>
          <div className="flex flex-wrap gap-2">
            <Button
              variant="outline"
              size="sm"
              disabled={busy !== null || updating}
              onClick={() => void act('detect')}
              data-testid="browser-ungoogled-detect"
            >
              {busy === 'detect' && <LoaderCircle className="animate-spin" />}
              {t('browsers.useBundled')}
            </Button>
            <Button
              variant="outline"
              size="sm"
              disabled={busy !== null || updating}
              onClick={() => void act('select')}
              data-testid="browser-ungoogled-select"
            >
              {busy === 'select' && <LoaderCircle className="animate-spin" />}
              {t('browser.select')}
            </Button>
          </div>
        </div>

        <div className="grid gap-3 border-t pt-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="grid gap-0.5 text-xs">
              <span className="font-medium text-foreground">
                {updating
                  ? progressPercent !== null
                    ? t('browsers.updatingProgress', { percent: progressPercent })
                    : t('browsers.updating')
                  : updateStatus?.updateAvailable && updateStatus.latestVersion
                    ? t('browsers.updateAvailable', { version: updateStatus.latestVersion })
                    : updateStatus?.latestVersion
                      ? t('browsers.upToDateVersion', { version: updateStatus.latestVersion })
                      : t('browsers.updateStatusIdle')}
              </span>
              {updateStatus?.lastCheckedAt && (
                <span className="text-muted-foreground">
                  {t('browsers.lastChecked', { date: formatDateTime(updateStatus.lastCheckedAt) })}
                </span>
              )}
              {updateStatus?.error && <span className="text-destructive">{updateStatus.error}</span>}
            </div>
            <div className="flex flex-wrap gap-2">
              <Button
                variant="outline"
                size="sm"
                disabled={busy !== null || updating}
                onClick={() => void checkUpdate()}
                data-testid="browser-check-update"
              >
                {busy === 'check' ? <LoaderCircle className="animate-spin" /> : <RefreshCw />}
                {t('browsers.checkUpdate')}
              </Button>
              {(updateStatus?.updateAvailable || !info?.available) && (
                <Button
                  size="sm"
                  disabled={busy !== null || updating}
                  onClick={() => void installUpdate()}
                  data-testid="browser-install-update"
                >
                  {updating ? <LoaderCircle className="animate-spin" /> : <Download />}
                  {t(info?.available ? 'browsers.installUpdate' : 'browsers.downloadAndInstall')}
                </Button>
              )}
            </div>
          </div>

          {updating && (
            <progress
              className="h-2 w-full accent-primary"
              max={100}
              value={progressPercent ?? undefined}
              aria-label={t('browsers.updating')}
            />
          )}

          <label className="flex items-start gap-3 text-sm">
            <Switch
              checked={autoUpdate}
              disabled={updating}
              data-testid="settings-browser-auto-update"
              onCheckedChange={(checked) => void update({ browserAutoUpdate: checked })}
            />
            <span>
              {t('browsers.autoUpdate')}
              <span className="mt-1 block text-xs text-muted-foreground">{t('browsers.autoUpdateHint')}</span>
            </span>
          </label>
        </div>
      </div>

      <p className="text-xs text-muted-foreground">{t('browsers.listHint')}</p>
      <StartPageField />
    </div>
  )
}
