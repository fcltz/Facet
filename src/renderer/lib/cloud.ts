import { toast } from 'sonner'
import type { CloudSyncResult } from '@shared/schemas/cloud'
import { tr } from '@renderer/i18n'
import { invoke, toastError } from '@renderer/lib/ipc'
import { runJob } from '@renderer/stores/jobs.store'

/** Envia um ou mais perfis (ou todos os pendentes quando `ids` é omitido) para a nuvem S3. */
export async function pushProfilesToCloud(ids?: string[]): Promise<CloudSyncResult | null> {
  try {
    const result = await runJob('cloudPush', (jobId) =>
      invoke('cloud.push', ids ? { jobId, ids } : { jobId }),
    )
    if (result.failed > 0 && result.uploaded === 0) {
      toast.error(tr('cloudSettings.syncFailedCount', undefined, { count: result.failed }))
    } else {
      toast.success(
        tr('cloudSettings.pushSummary', undefined, {
          uploaded: result.uploaded,
          skipped: result.skipped,
          failed: result.failed,
        }),
      )
    }
    return result
  } catch (error) {
    toastError(error)
    return null
  }
}

/** Baixa um ou mais perfis (ou todos os remotos quando `ids` é omitido) da nuvem S3. */
export async function pullProfilesFromCloud(ids?: string[]): Promise<CloudSyncResult | null> {
  try {
    const result = await runJob('cloudPull', (jobId) =>
      invoke('cloud.pull', ids ? { jobId, ids } : { jobId }),
    )
    if (result.failed > 0 && result.downloaded === 0) {
      toast.error(tr('cloudSettings.syncFailedCount', undefined, { count: result.failed }))
    } else {
      toast.success(
        tr('cloudSettings.pullSummary', undefined, {
          downloaded: result.downloaded,
          skipped: result.skipped,
          failed: result.failed,
        }),
      )
    }
    return result
  } catch (error) {
    toastError(error)
    return null
  }
}
