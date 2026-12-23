import { z } from 'zod'
import { idSchema, idsInputSchema } from './common'
import { jobIdSchema } from './jobs'
import { isHttpUrl, passwordChangeSchema } from './proxy'

export const cloudSyncConfigSchema = z.object({
  enabled: z.boolean(),
  endpoint: z
    .string()
    .trim()
    .max(2048, 'tooLong')
    .refine((value) => value === '' || isHttpUrl(value), 'invalidUrl'),
  bucket: z.string().trim().max(255, 'tooLong'),
  region: z.string().trim().max(128, 'tooLong'),
  prefix: z.string().trim().max(512, 'tooLong'),
  accessKeyId: z.string().trim().max(256, 'tooLong'),
  autoSync: z.boolean(),
  syncBrowserData: z.boolean(),
  encrypt: z.boolean(),
})
export type CloudSyncConfig = z.infer<typeof cloudSyncConfigSchema>

export const DEFAULT_CLOUD_SYNC_CONFIG: CloudSyncConfig = {
  enabled: false,
  endpoint: '',
  bucket: '',
  region: 'auto',
  prefix: '',
  accessKeyId: '',
  autoSync: false,
  syncBrowserData: true,
  encrypt: true,
}

export interface CloudProfileRecord {
  profileId: string
  remoteKey: string
  contentSha256: string
  sizeBytes: number
  encrypted: boolean
  lastSyncedAt: number
  remoteUpdatedAt: number
}

export interface CloudStatus {
  config: CloudSyncConfig
  hasSecretKey: boolean
  hasEncryptionPassword: boolean
  profiles: CloudProfileRecord[]
}

export const cloudConfigureSchema = z.object({
  config: cloudSyncConfigSchema,
  secretAccessKey: passwordChangeSchema,
  encryptionPassword: passwordChangeSchema,
})
export type CloudConfigureInput = z.infer<typeof cloudConfigureSchema>

export interface CloudTestResult {
  ok: boolean
  message: string | null
  latencyMs: number | null
}

export interface CloudSyncResult {
  uploaded: number
  downloaded: number
  skipped: number
  failed: number
}

export interface RemoteCloudProfile {
  profileId: string
  name: string | null
  remoteKey: string
  sizeBytes: number
  encrypted: boolean
  updatedAt: number
  localSyncedAt: number | null
}

export const cloudIdsOptionalSchema = z.object({
  jobId: jobIdSchema,
  ids: z.array(idSchema).optional(),
})
export type CloudIdsOptionalInput = z.infer<typeof cloudIdsOptionalSchema>

export const cloudDeleteRemoteSchema = idsInputSchema
export type CloudDeleteRemoteInput = z.infer<typeof cloudDeleteRemoteSchema>
