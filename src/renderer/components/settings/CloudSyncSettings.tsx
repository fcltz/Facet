import {
  CheckCircle2,
  Cloud,
  CloudDownload,
  CloudUpload,
  Eye,
  EyeOff,
  LoaderCircle,
  RefreshCw,
  Trash2,
  XCircle,
} from 'lucide-react'
import { useCallback, useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { toast } from 'sonner'
import {
  cloudConfigureSchema,
  type CloudStatus,
  type CloudSyncConfig,
  type CloudTestResult,
  type RemoteCloudProfile,
} from '@shared/schemas/cloud'
import type { PasswordChange } from '@shared/schemas/proxy'
import { Field, Notice } from '@renderer/components/common/Field'
import { JobProgress } from '@renderer/components/transfer/JobProgress'
import { Button } from '@renderer/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@renderer/components/ui/dialog'
import { Input } from '@renderer/components/ui/input'
import { Switch } from '@renderer/components/ui/switch'
import { useIpcEvent } from '@renderer/hooks/use-ipc-event'
import { tr } from '@renderer/i18n'
import { pullProfilesFromCloud, pushProfilesToCloud } from '@renderer/lib/cloud'
import { formatBytes, formatDateTime } from '@renderer/lib/format'
import { invoke, toastError } from '@renderer/lib/ipc'
import { useJobsStore } from '@renderer/stores/jobs.store'
import { useSettingsStore } from '@renderer/stores/settings.store'

type SecretAction = 'keep' | 'set' | 'clear'

function toPasswordChange(action: SecretAction, value: string): PasswordChange {
  if (action === 'clear') return { mode: 'clear' }
  if (action === 'set' && value.length > 0) return { mode: 'set', value }
  return { mode: 'keep' }
}

function SecretField({
  id,
  label,
  hint,
  saved,
  action,
  value,
  disabled,
  testId,
  onChange,
  onClear,
}: {
  id: string
  label: string
  hint?: string
  saved: boolean
  action: SecretAction
  value: string
  disabled: boolean
  testId: string
  onChange: (nextValue: string) => void
  onClear: () => void
}) {
  const { t } = useTranslation()
  const [visible, setVisible] = useState(false)
  const resolvedHint =
    action === 'clear'
      ? t('cloudSettings.secretWillClear')
      : saved && action === 'keep'
        ? t('cloudSettings.secretSavedHint')
        : hint

  return (
    <Field label={label} htmlFor={id} hint={resolvedHint}>
      <div className="flex gap-2">
        <div className="relative flex-1">
          <Input
            id={id}
            type={visible ? 'text' : 'password'}
            autoComplete="off"
            spellCheck={false}
            disabled={disabled}
            value={value}
            placeholder={
              saved && action === 'keep'
                ? t('cloudSettings.secretSavedPlaceholder')
                : t('cloudSettings.secretPlaceholder')
            }
            onChange={(event) => onChange(event.target.value)}
            className="pr-9"
            data-testid={testId}
          />
          <button
            type="button"
            aria-label={t(visible ? 'proxyForm.hidePassword' : 'proxyForm.showPassword')}
            onClick={() => setVisible((prev) => !prev)}
            className="absolute inset-y-0 right-2 flex items-center text-muted-foreground hover:text-foreground"
            tabIndex={-1}
          >
            {visible ? <EyeOff className="size-4" /> : <Eye className="size-4" />}
          </button>
        </div>
        {saved && action !== 'clear' && (
          <Button type="button" variant="outline" size="sm" disabled={disabled} onClick={onClear}>
            {t('common.clear')}
          </Button>
        )}
      </div>
    </Field>
  )
}

export function CloudSyncSettings() {
  const { t } = useTranslation()
  const storeCloud = useSettingsStore((s) => s.settings.cloud)
  const applySettings = useSettingsStore((s) => s.apply)
  const busy = useJobsStore((s) => s.current !== null)

  const [status, setStatus] = useState<CloudStatus | null>(null)
  const [draft, setDraft] = useState<CloudSyncConfig>(storeCloud)
  const [dirty, setDirty] = useState(false)
  const [expanded, setExpanded] = useState(storeCloud.enabled)
  const [secretValue, setSecretValue] = useState('')
  const [secretAction, setSecretAction] = useState<SecretAction>('keep')
  const [encValue, setEncValue] = useState('')
  const [encAction, setEncAction] = useState<SecretAction>('keep')
  const [endpointError, setEndpointError] = useState<string | undefined>(undefined)

  const [saving, setSaving] = useState(false)
  const [testing, setTesting] = useState(false)
  const [testResult, setTestResult] = useState<CloudTestResult | null>(null)

  const [remoteOpen, setRemoteOpen] = useState(false)
  const [remoteLoading, setRemoteLoading] = useState(false)
  const [remoteProfiles, setRemoteProfiles] = useState<RemoteCloudProfile[]>([])
  const [deletingId, setDeletingId] = useState<string | null>(null)

  const applyStatus = useCallback(
    (next: CloudStatus, forceReset = false) => {
      setStatus(next)
      if (!dirty || forceReset) {
        setDraft(next.config)
        setDirty(false)
        setSecretValue('')
        setSecretAction('keep')
        setEncValue('')
        setEncAction('keep')
      }
    },
    [dirty],
  )

  useEffect(() => {
    let alive = true
    void invoke('cloud.getStatus')
      .then((next) => {
        if (alive) applyStatus(next, true)
      })
      .catch(() => undefined)
    return () => {
      alive = false
    }
  }, []) // eslint-disable-line react-hooks/exhaustive-deps

  useIpcEvent('cloud.changed', (next) => applyStatus(next))

  const updateDraft = (patch: Partial<CloudSyncConfig>): void => {
    setDraft((prev) => ({ ...prev, ...patch }))
    setDirty(true)
    setTestResult(null)
    if (patch.endpoint !== undefined) setEndpointError(undefined)
  }

  const saveConfig = async (override?: CloudSyncConfig): Promise<CloudStatus | null> => {
    const configToSave = override ?? draft
    const payload = {
      config: configToSave,
      secretAccessKey: toPasswordChange(secretAction, secretValue),
      encryptionPassword: toPasswordChange(encAction, encValue),
    }
    const parsed = cloudConfigureSchema.safeParse(payload)
    if (!parsed.success) {
      const endpointIssue = parsed.error.issues.find((issue) => issue.path.includes('endpoint'))
      if (endpointIssue) setEndpointError(endpointIssue.message)
      else {
        const msg = parsed.error.issues[0]?.message ?? 'required'
        toast.error(tr(`validation.${msg}`, msg))
      }
      return null
    }
    setSaving(true)
    try {
      const next = await invoke('cloud.configure', parsed.data)
      applyStatus(next, true)
      applySettings({ ...useSettingsStore.getState().settings, cloud: next.config })
      toast.success(t('cloudSettings.saved'))
      return next
    } catch (error) {
      toastError(error)
      return null
    } finally {
      setSaving(false)
    }
  }

  const runTest = async (): Promise<void> => {
    if (dirty) {
      const saved = await saveConfig()
      if (!saved) return
    }
    setTesting(true)
    setTestResult(null)
    try {
      const result = await invoke('cloud.test')
      setTestResult(result)
      if (result.ok) toast.success(t('cloudSettings.testOk'))
      else toast.error(result.message ?? t('cloudSettings.testFailed'))
    } catch (error) {
      toastError(error)
    } finally {
      setTesting(false)
    }
  }

  const loadRemote = async (): Promise<void> => {
    setRemoteLoading(true)
    try {
      setRemoteProfiles(await invoke('cloud.listRemote'))
    } catch (error) {
      toastError(error)
    } finally {
      setRemoteLoading(false)
    }
  }

  const openRemoteDialog = (): void => {
    setRemoteOpen(true)
    void loadRemote()
  }

  const pushAll = async (): Promise<void> => {
    if (dirty) {
      const saved = await saveConfig()
      if (!saved) return
    }
    const res = await pushProfilesToCloud()
    if (res) {
      void invoke('cloud.getStatus')
        .then((next) => applyStatus(next))
        .catch(() => undefined)
    }
  }

  const pullProfiles = async (ids?: string[]): Promise<void> => {
    const res = await pullProfilesFromCloud(ids)
    if (res) {
      void loadRemote()
      void invoke('cloud.getStatus')
        .then((next) => applyStatus(next))
        .catch(() => undefined)
    }
  }

  const deleteRemote = async (profileId: string): Promise<void> => {
    setDeletingId(profileId)
    try {
      await invoke('cloud.deleteRemote', { ids: [profileId] })
      setRemoteProfiles((prev) => prev.filter((item) => item.profileId !== profileId))
      toast.success(t('cloudSettings.remoteDeleted'))
    } catch (error) {
      toastError(error)
    } finally {
      setDeletingId(null)
    }
  }

  const disabled = busy || saving || testing
  const showConfig = draft.enabled || expanded || Boolean(draft.endpoint || draft.bucket)
  const hasSecretKey = status?.hasSecretKey ?? false
  const hasEncryptionPassword = status?.hasEncryptionPassword ?? false
  const syncedProfiles = status?.profiles ?? []
  const lastSyncedAt = syncedProfiles.reduce<number | null>(
    (latest, item) => (latest === null || item.lastSyncedAt > latest ? item.lastSyncedAt : latest),
    null,
  )

  return (
    <>
      <Notice>{t('cloudSettings.scope')}</Notice>

      <div className="flex flex-wrap items-start justify-between gap-3">
        <label className="flex flex-1 items-start gap-3 text-sm">
          <Switch
            checked={draft.enabled}
            disabled={disabled}
            data-testid="cloud-enabled"
            onCheckedChange={(enabled) => {
              updateDraft({ enabled })
              if (enabled) setExpanded(true)
            }}
          />
          <span>
            {t('cloudSettings.enabled')}
            <span className="mt-1 block text-xs text-muted-foreground">{t('cloudSettings.enabledHint')}</span>
          </span>
        </label>
        {!draft.enabled && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => setExpanded((prev) => !prev)}
            data-testid="cloud-toggle-config"
          >
            {t(expanded ? 'cloudSettings.hideConfig' : 'cloudSettings.configure')}
          </Button>
        )}
      </div>

      {showConfig && (
        <div className="grid gap-4 rounded-lg border p-4">
          <Field
            label={t('cloudSettings.endpoint')}
            htmlFor="cloud-endpoint"
            hint={t('cloudSettings.endpointHint')}
            error={endpointError}
          >
            <Input
              id="cloud-endpoint"
              inputMode="url"
              autoComplete="off"
              spellCheck={false}
              disabled={disabled}
              placeholder="https://<account>.r2.cloudflarestorage.com"
              value={draft.endpoint}
              aria-invalid={endpointError ? true : undefined}
              onChange={(event) => updateDraft({ endpoint: event.target.value })}
              data-testid="cloud-endpoint"
            />
          </Field>

          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <Field label={t('cloudSettings.bucket')} htmlFor="cloud-bucket">
              <Input
                id="cloud-bucket"
                autoComplete="off"
                spellCheck={false}
                disabled={disabled}
                placeholder="facet-profiles"
                value={draft.bucket}
                onChange={(event) => updateDraft({ bucket: event.target.value })}
                data-testid="cloud-bucket"
              />
            </Field>
            <Field label={t('cloudSettings.region')} htmlFor="cloud-region">
              <Input
                id="cloud-region"
                autoComplete="off"
                spellCheck={false}
                disabled={disabled}
                placeholder="auto"
                value={draft.region}
                onChange={(event) => updateDraft({ region: event.target.value })}
                data-testid="cloud-region"
              />
            </Field>
          </div>

          <Field
            label={t('cloudSettings.prefix')}
            htmlFor="cloud-prefix"
            optional
            hint={t('cloudSettings.prefixHint')}
          >
            <Input
              id="cloud-prefix"
              autoComplete="off"
              spellCheck={false}
              disabled={disabled}
              placeholder="profiles/"
              value={draft.prefix}
              onChange={(event) => updateDraft({ prefix: event.target.value })}
              data-testid="cloud-prefix"
            />
          </Field>

          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <Field label={t('cloudSettings.accessKeyId')} htmlFor="cloud-access-key">
              <Input
                id="cloud-access-key"
                autoComplete="off"
                spellCheck={false}
                disabled={disabled}
                value={draft.accessKeyId}
                onChange={(event) => updateDraft({ accessKeyId: event.target.value })}
                data-testid="cloud-access-key"
              />
            </Field>
            <SecretField
              id="cloud-secret-key"
              label={t('cloudSettings.secretAccessKey')}
              saved={hasSecretKey}
              action={secretAction}
              value={secretValue}
              disabled={disabled}
              testId="cloud-secret-key"
              onChange={(value) => {
                setSecretValue(value)
                setSecretAction(value ? 'set' : 'keep')
                setDirty(true)
                setTestResult(null)
              }}
              onClear={() => {
                setSecretValue('')
                setSecretAction('clear')
                setDirty(true)
                setTestResult(null)
              }}
            />
          </div>

          <div className="grid gap-3 border-t pt-3">
            <label className="flex items-start gap-3 text-sm">
              <Switch
                checked={draft.encrypt}
                disabled={disabled}
                data-testid="cloud-encrypt"
                onCheckedChange={(encrypt) => updateDraft({ encrypt })}
              />
              <span>
                {t('cloudSettings.encrypt')}
                <span className="mt-1 block text-xs text-muted-foreground">
                  {t('cloudSettings.encryptHint')}
                </span>
              </span>
            </label>

            {draft.encrypt && (
              <SecretField
                id="cloud-encryption-password"
                label={t('cloudSettings.encryptionPassword')}
                hint={t('cloudSettings.encryptionPasswordHint')}
                saved={hasEncryptionPassword}
                action={encAction}
                value={encValue}
                disabled={disabled}
                testId="cloud-encryption-password"
                onChange={(value) => {
                  setEncValue(value)
                  setEncAction(value ? 'set' : 'keep')
                  setDirty(true)
                }}
                onClear={() => {
                  setEncValue('')
                  setEncAction('clear')
                  setDirty(true)
                }}
              />
            )}

            <label className="flex items-start gap-3 text-sm">
              <Switch
                checked={draft.autoSync}
                disabled={disabled}
                data-testid="cloud-auto-sync"
                onCheckedChange={(autoSync) => updateDraft({ autoSync })}
              />
              <span>
                {t('cloudSettings.autoSync')}
                <span className="mt-1 block text-xs text-muted-foreground">
                  {t('cloudSettings.autoSyncHint')}
                </span>
              </span>
            </label>

            <label className="flex items-start gap-3 text-sm">
              <Switch
                checked={draft.syncBrowserData}
                disabled={disabled}
                data-testid="cloud-sync-browser-data"
                onCheckedChange={(syncBrowserData) => updateDraft({ syncBrowserData })}
              />
              <span>
                {t('cloudSettings.syncBrowserData')}
                <span className="mt-1 block text-xs text-muted-foreground">
                  {t('cloudSettings.syncBrowserDataHint')}
                </span>
              </span>
            </label>
          </div>
        </div>
      )}

      <div className="flex flex-wrap gap-2">
        <Button
          disabled={disabled || !dirty}
          onClick={() => void saveConfig()}
          data-testid="cloud-save"
        >
          {saving && <LoaderCircle className="animate-spin" />}
          {t('common.save')}
        </Button>
        <Button
          variant="outline"
          disabled={disabled}
          onClick={() => void runTest()}
          data-testid="cloud-test"
        >
          {testing ? <LoaderCircle className="animate-spin" /> : <Cloud />}
          {t('cloudSettings.test')}
        </Button>
        <Button
          variant="outline"
          disabled={disabled || !draft.enabled}
          onClick={() => void pushAll()}
          data-testid="cloud-push"
        >
          <CloudUpload />
          {t('cloudSettings.pushAll')}
        </Button>
        <Button
          variant="outline"
          disabled={disabled || !draft.enabled}
          onClick={openRemoteDialog}
          data-testid="cloud-manage-remote"
        >
          <CloudDownload />
          {t('cloudSettings.manageRemote')}
        </Button>
      </div>

      {testResult && (
        <div
          role="status"
          className={
            testResult.ok
              ? 'flex items-center gap-2 rounded-lg border border-success/30 bg-success/5 p-3 text-sm'
              : 'flex items-center gap-2 rounded-lg border border-destructive/30 bg-destructive/5 p-3 text-sm'
          }
          data-testid="cloud-test-result"
        >
          {testResult.ok ? (
            <CheckCircle2 className="size-4 shrink-0 text-success" />
          ) : (
            <XCircle className="size-4 shrink-0 text-destructive" />
          )}
          <span className="min-w-0 break-words">
            {testResult.ok
              ? [
                  t('cloudSettings.testOk'),
                  testResult.latencyMs !== null ? `${testResult.latencyMs} ms` : null,
                ]
                  .filter(Boolean)
                  .join(' · ')
              : (testResult.message ?? t('cloudSettings.testFailed'))}
          </span>
        </div>
      )}

      <JobProgress />

      <div className="text-sm text-muted-foreground" data-testid="cloud-state">
        <p>
          {lastSyncedAt
            ? t('cloudSettings.lastSync', {
                date: formatDateTime(lastSyncedAt),
                count: syncedProfiles.length,
              })
            : t('cloudSettings.neverSynced')}
        </p>
      </div>

      <Dialog open={remoteOpen} onOpenChange={setRemoteOpen}>
        <DialogContent className="sm:max-w-xl" data-testid="cloud-remote-dialog">
          <DialogHeader>
            <DialogTitle>{t('cloudSettings.remoteTitle')}</DialogTitle>
            <DialogDescription>{t('cloudSettings.remoteDescription')}</DialogDescription>
          </DialogHeader>

          <div className="grid max-h-80 gap-2 overflow-y-auto">
            {remoteLoading ? (
              <div className="flex items-center justify-center gap-2 py-8 text-sm text-muted-foreground">
                <LoaderCircle className="size-4 animate-spin" />
                {t('common.loading')}
              </div>
            ) : remoteProfiles.length === 0 ? (
              <p className="py-6 text-center text-sm text-muted-foreground">
                {t('cloudSettings.remoteEmpty')}
              </p>
            ) : (
              <ul className="divide-y rounded-lg border">
                {remoteProfiles.map((remote) => (
                  <li
                    key={remote.profileId}
                    className="flex items-center justify-between gap-3 px-3 py-2.5 text-sm"
                  >
                    <div className="min-w-0">
                      <p className="truncate font-medium">{remote.name || remote.profileId}</p>
                      <p className="truncate text-xs text-muted-foreground">
                        {[
                          formatBytes(remote.sizeBytes),
                          remote.encrypted ? t('cloudSettings.encryptedBadge') : null,
                          formatDateTime(remote.updatedAt),
                        ]
                          .filter(Boolean)
                          .join(' · ')}
                      </p>
                    </div>
                    <div className="flex shrink-0 items-center gap-1.5">
                      <Button
                        variant="outline"
                        size="sm"
                        disabled={busy || deletingId === remote.profileId}
                        onClick={() => void pullProfiles([remote.profileId])}
                        data-testid={`cloud-pull-${remote.profileId}`}
                      >
                        <CloudDownload />
                        {t('cloudSettings.pull')}
                      </Button>
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        disabled={busy || deletingId === remote.profileId}
                        onClick={() => void deleteRemote(remote.profileId)}
                        aria-label={t('cloudSettings.deleteRemote')}
                        data-testid={`cloud-delete-${remote.profileId}`}
                      >
                        {deletingId === remote.profileId ? (
                          <LoaderCircle className="animate-spin" />
                        ) : (
                          <Trash2 className="text-destructive" />
                        )}
                      </Button>
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </div>

          <DialogFooter>
            <Button variant="outline" disabled={remoteLoading || busy} onClick={() => void loadRemote()}>
              <RefreshCw className={remoteLoading ? 'animate-spin' : undefined} />
              {t('cloudSettings.refresh')}
            </Button>
            {remoteProfiles.length > 0 && (
              <Button
                variant="outline"
                disabled={remoteLoading || busy}
                onClick={() => void pullProfiles()}
                data-testid="cloud-pull-all"
              >
                <CloudDownload />
                {t('cloudSettings.pullAll')}
              </Button>
            )}
            <Button onClick={() => setRemoteOpen(false)}>{t('common.close')}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  )
}
