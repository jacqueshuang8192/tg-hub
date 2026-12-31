/**
 * 前端业务 API 客户端入口。
 *
 * 为保持现有组件导入路径简洁稳定，本文件统一再导出 `types.ts`、`http.ts` 与 `formatters.ts`。
 */

import { ApiError, notifyUnauthorized, parseContentDispositionFilename, request } from './http'
import type {
  AccountConnection,
  AccountContactItem,
  AccountLiveProfile,
  AccountPrivacySnapshot,
  AccountRecord,
  AccountRoleProfile,
  AccountRolesListResponse,
  ActiveDeviceInfo,
  WebAuthorizationInfo,
  AdminLogEventItem,
  ApiKeyRecord,
  AppSettings,
  AutoReplyRule,
  BackupInspectReport,
  BackupRestoreReport,
  BatchProxyResultRow,
  BlockedPeerItem,
  BotActivityEvent,
  BotAntispamEvalOutcome,
  BotAutoReplyRule,
  BotCampaignStat,
  BotChatActionOutcome,
  BotCommandItem,
  BotCommandScope,
  BotInlineArticle,
  BotInlineButton,
  BotInlineQueryPreviewItem,
  BotDefaultAdminRights,
  BotMenuButtonConfig,
  BotRuleTestOutcome,
  BotAnalyticsSummary,
  BotChatRightsSnapshot,
  BotMatrixAnalyticsReport,
  BotStarsLedgerSummary,
  BotSubscriberRecord,
  BotWebhookProbeResult,
  MatrixBotSubscriberSearchResponse,
  BroadcastContent,
  BroadcastPollConfig,
  BroadcastTarget,
  ChatMessageItem,
  DashboardData,
  DbCompactReport,
  DedupEntry,
  DialogFolderInfo,
  DialogMediaCounts,
  DialogNoteRecord,
  DialogSummary,
  ForumTopicInfo,
  GlobalBotActivityEvent,
  GlobalSearchHit,
  GroupDirectoryEntry,
  GroupFullTelemetry,
  GroupNativeStats,
  InboxAgentInfo,
  InboxSummaryResult,
  InviteTargetsPrecheckResult,
  JoinRequestItem,
  JoinedGroupInfo,
  KnowledgeBaseEntry,
  LeadCrmStatus,
  LeadFunnelStats,
  LeadPoolEntry,
  LinkPrecheckResponse,
  ManagedBotView,
  MatrixBroadcastBotReport,
  LocalBackupInfo,
  LogEntry,
  MessageTemplate,
  MessagesPage,
  MysqlTestResult,
  PanelUser,
  PendingAutoDeleteItem,
  PendingBotAutoDeleteItem,
  PhoneResolvePrecheckResult,
  PhoneResolveResultsResponse,
  ProxyPoolItem,
  ProxyTestResult,
  ProxyType,
  RelayPreset,
  RoleDigestDraft,
  RoleDigestPreviewResult,
  RoleEngagePreviewResult,
  RoleScheduleTimelineResponse,
  SaveAccountRolePayload,
  ScheduledJob,
  ScheduledMessageItem,
  ScrapedLead,
  SupergroupMemberRow,
  ScrapeStats,
  SqliteMigrationReport,
  StorageUsageStats,
  SystemDiagnosticsReport,
  SystemMetricsSnapshot,
  TargetPreset,
  TaskItemRecord,
  TaskKind,
  TaskRecord,
  TextReplacementRule,
  TwoFaStatus,
  UnifiedInboxItem,
  UserRole,
  WebhookDeliveryRecord,
} from './types'

export * from './formatters'
export * from './http'
export * from './types'

export const api = {
  // Auth
  me: () =>
    request<{
      authenticated: boolean
      username: string | null
      role?: UserRole | null
      allowed_tags?: string[]
      is_default_password: boolean
    }>('/api/auth/me'),
  login: (username: string, password: string) =>
    request<{
      username: string
      role?: UserRole
      allowed_tags?: string[]
      token: string
      expires_at: number
      is_default_password: boolean
    }>('/api/auth/login', {
      method: 'POST',
      body: JSON.stringify({ username, password }),
    }),
  logout: () => request<{ ok: boolean }>('/api/auth/logout', { method: 'POST' }),
  changePassword: (current_password: string, new_password: string) =>
    request<{ ok: boolean; is_default_password: boolean }>('/api/auth/password', {
      method: 'POST',
      body: JSON.stringify({ current_password, new_password }),
    }),

  // RBAC Team Sub-Users (Admin only)
  listUsers: () => request<PanelUser[]>('/api/users'),
  createUser: (payload: {
    username: string
    password: string
    role: UserRole
    remark?: string
    allowed_tags?: string[]
  }) => request<PanelUser>('/api/users', { method: 'POST', body: JSON.stringify(payload) }),
  updateUser: (
    id: string,
    payload: {
      role?: UserRole
      enabled?: boolean
      remark?: string
      password?: string
      allowed_tags?: string[]
    },
  ) => request<PanelUser>(`/api/users/${encodeURIComponent(id)}`, { method: 'PATCH', body: JSON.stringify(payload) }),
  deleteUser: (id: string) =>
    request<{ ok: boolean; released_dialogs?: number; reassigned_rules?: number }>(
      `/api/users/${encodeURIComponent(id)}`,
      { method: 'DELETE' },
    ),

  // Dashboard & System
  dashboard: (days = 7) => request<DashboardData>(`/api/dashboard?days=${days}`),
  getSettings: () => request<AppSettings>('/api/settings'),
  saveSettings: (s: AppSettings) =>
    request<AppSettings>('/api/settings', { method: 'PUT', body: JSON.stringify(s) }),
  testProxy: (payload: {
    mode: 'direct' | 'proxy' | 'global'
    proxy_type?: ProxyType
    addr?: string
    port?: number
    username?: string
    password?: string
    proxy_id?: string
  }) => request<ProxyTestResult>('/api/proxy/test', { method: 'POST', body: JSON.stringify(payload) }),
  listProxies: () =>
    request<{
      proxies: ProxyPoolItem[]
      last_patrol?: {
        checked_at: string
        total: number
        ok_count: number
        fail_count: number
        tripped_count: number
        migrated_accounts: number
        auto_failover: boolean
        failover_threshold: number
      } | null
      summary: {
        total: number
        ok: number
        failed: number
        untested: number
        untracked_account_proxies?: number
      }
    }>('/api/proxies'),
  importProxies: (payload: {
    proxy_lines: string
    default_proxy_type?: ProxyType
    note?: string
  }) =>
    request<{
      added: number
      updated?: number
      synced_accounts?: number
      skipped: number
      total: number
    }>('/api/proxies/import', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchUpdateProxyNote: (ids: string[], note: string) =>
    request<{ ok: boolean; updated: number; note: string }>('/api/proxies/batch-note', {
      method: 'POST',
      body: JSON.stringify({ ids, note }),
    }),
  batchDeleteProxies: (ids: string[], skip_bound = true) =>
    request<{ ok: boolean; removed: number; skipped_bound: number }>('/api/proxies/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ ids, skip_bound }),
    }),
  updateProxy: (id: string, payload: { name?: string; note?: string }) =>
    request<{ ok: boolean; id: string; name: string; note: string; updated_at: string }>(
      `/api/proxies/${encodeURIComponent(id)}`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  deleteProxy: (id: string) =>
    request<{ ok: boolean }>(`/api/proxies/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  testProxies: (ids: string[] = []) =>
    request<{
      total: number
      ok_count: number
      fail_count: number
      results: { id: string; endpoint: string; ok: boolean; status: string; latency_ms: number; message: string }[]
    }>('/api/proxies/test', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  probeProxyExitIps: (ids: string[] = []) =>
    request<{
      probed: number
      succeeded: number
      failed: number
      results: {
        id: string
        endpoint: string
        ok: boolean
        exit_ip: string | null
        latency_ms: number
        error: string
      }[]
      duplicate_groups: {
        exit_ip: string
        count: number
        proxy_ids: string[]
        endpoints: string[]
      }[]
      duplicate_ip_count: number
    }>('/api/proxies/probe-exit-ips', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  assignProxiesFromPool: (
    account_ids: string[],
    prefer_healthy = true,
    proxy_ids?: string[],
  ) =>
    request<{ updated: number }>('/api/proxies/assign', {
      method: 'POST',
      body: JSON.stringify({
        account_ids,
        prefer_healthy,
        ...(proxy_ids && proxy_ids.length > 0 ? { proxy_ids } : {}),
      }),
    }),
  replaceFailedProxies: (dead_proxy_id?: string) =>
    request<{
      replaced: number
      details: { account_id: string; phone: string; from: string; to: string }[]
    }>('/api/proxies/replace-failed', {
      method: 'POST',
      body: JSON.stringify({ dead_proxy_id }),
    }),
  migrateProxiesBatch: (proxy_ids: string[], exclude_proxy_ids?: string[]) =>
    request<{
      replaced: number
      details: { account_id: string; phone: string; from: string; to: string }[]
    }>('/api/proxies/migrate-batch', {
      method: 'POST',
      body: JSON.stringify({
        proxy_ids,
        ...(exclude_proxy_ids && exclude_proxy_ids.length > 0 ? { exclude_proxy_ids } : {}),
      }),
    }),
  patrolProxiesNow: (payload?: { auto_failover?: boolean; failover_threshold?: number }) =>
    request<{
      ok: boolean
      checked_at: string
      total: number
      ok_count: number
      fail_count: number
      tripped_count: number
      migrated_accounts: number
      auto_failover: boolean
      failover_threshold?: number
      details: { account_id: string; phone: string; from: string; to: string; same_batch?: boolean }[]
    }>('/api/proxies/patrol-now', {
      method: 'POST',
      body: JSON.stringify(payload || {}),
    }),
  rebalanceOverloadedProxies: (max_per_proxy = 4) =>
    request<{
      rebalanced: number
      remaining_overloaded: number
      max_per_proxy: number
      details: { account_id: string; phone: string; from: string; to: string }[]
    }>('/api/proxies/rebalance', {
      method: 'POST',
      body: JSON.stringify({ max_per_proxy }),
    }),
  syncProxiesFromAccounts: () =>
    request<{ added: number; updated: number; skipped: number; total: number }>(
      '/api/proxies/sync-from-accounts',
      { method: 'POST' },
    ),
  pruneFailedProxies: () =>
    request<{ removed: number; skipped_bound: number }>('/api/proxies/prune-failed', {
      method: 'POST',
    }),
  listTemplates: () => request<MessageTemplate[]>('/api/templates'),
  saveTemplate: (payload: { id?: string; name: string; category: string; content: string }) =>
    request<MessageTemplate>('/api/templates', { method: 'POST', body: JSON.stringify(payload) }),
  deleteTemplate: (id: string) =>
    request<{ ok: boolean }>(`/api/templates/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  batchDeleteTemplates: (ids: string[]) =>
    request<{ ok: boolean; deleted: number }>('/api/templates/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  previewSpintax: (text: string, count = 3) =>
    request<{ samples: string[] }>('/api/templates/preview', {
      method: 'POST',
      body: JSON.stringify({ text, count }),
    }),
  generateAiVariants: (text: string, count = 3, scene: 'broadcast' | 'direct' = 'broadcast') =>
    request<{ variants: string[]; count: number; model: string }>('/api/templates/ai-variants', {
      method: 'POST',
      body: JSON.stringify({ text, count, scene }),
    }),
  testNotification: (payload: {
    notify_webhook_url?: string
    notify_tg_bot_token?: string
    notify_tg_chat_id?: string
  }) =>
    request<{ ok: boolean; message: string }>('/api/notifications/test', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  sendDailyDigest: (payload: {
    notify_webhook_url?: string
    notify_tg_bot_token?: string
    notify_tg_chat_id?: string
  }) =>
    request<{ ok: boolean; message: string; title: string; preview: string }>(
      '/api/notifications/daily-digest',
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  testEventWebhook: (payload: { event_webhook_url?: string; event_webhook_secret?: string }) =>
    request<{ ok: boolean; message: string }>('/api/notifications/event-webhook-test', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  listEventWebhookLogs: () => request<WebhookDeliveryRecord[]>('/api/notifications/event-webhook-logs'),
  replayEventWebhookLog: (id: string) =>
    request<{ ok: boolean; message: string }>(
      `/api/notifications/event-webhook-logs/${encodeURIComponent(id)}/replay`,
      { method: 'POST' },
    ),
  replayFailedEventWebhookLogs: (ids: string[] = []) =>
    request<{
      ok: boolean
      attempted: number
      succeeded: number
      failed: number
      aborted: boolean
      remaining: number
      message: string
    }>('/api/notifications/event-webhook-logs/replay-failed', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  clearEventWebhookLogs: () =>
    request<{ ok: boolean; cleared: number }>('/api/notifications/event-webhook-logs', {
      method: 'DELETE',
    }),
  // AI Knowledge Base (FAQ)
  listKb: () => request<KnowledgeBaseEntry[]>('/api/kb'),
  importKb: (payload: { raw_text: string; default_category?: string }) =>
    request<{ imported: number; entries: KnowledgeBaseEntry[] }>('/api/kb/import', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  aiExtractKb: (payload: { raw_text: string; default_category?: string; max_count?: number }) =>
    request<{
      count: number
      items: { title: string; category: string; keywords: string[]; content: string }[]
    }>('/api/kb/ai-extract', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchToggleKb: (enabled: boolean, ids: string[] = []) =>
    request<{ ok: boolean; enabled: boolean; updated: number; skipped: number }>(
      '/api/kb/batch-toggle',
      {
        method: 'POST',
        body: JSON.stringify({ enabled, ids }),
      },
    ),
  batchDeleteKb: (ids: string[]) =>
    request<{ ok: boolean; deleted: number }>('/api/kb/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  manageKbCategory: (payload: {
    action: 'rename' | 'delete'
    from_category: string
    to_category?: string
  }) =>
    request<{
      action: string
      from_category: string
      to_category: string
      updated: number
      updated_rules?: number
      updated_bots?: number
    }>('/api/kb/categories/manage', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  saveKb: (payload: {
    id?: string
    title: string
    category?: string
    keywords: string[]
    content: string
    always_include?: boolean
    enabled?: boolean
    priority?: number
  }) =>
    request<KnowledgeBaseEntry>('/api/kb', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  deleteKb: (id: string) => request<{ ok: boolean }>(`/api/kb/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  testKb: (payload: { query: string; with_ai?: boolean; rule_prompt?: string; categories?: string[] }) =>
    request<{ matched: KnowledgeBaseEntry[]; context: string; ai_reply: string | null }>(
      '/api/kb/test',
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  // Open API Keys
  listApiKeys: () => request<ApiKeyRecord[]>('/api/api-keys'),
  createApiKey: (payload: { name: string; role: UserRole; allowed_tags?: string[] }) =>
    request<{ record: ApiKeyRecord; plaintext_key: string }>('/api/api-keys', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  updateApiKey: (
    id: string,
    payload: { name?: string; role?: UserRole; allowed_tags?: string[]; enabled?: boolean },
  ) =>
    request<ApiKeyRecord>(`/api/api-keys/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(payload),
    }),
  rotateApiKey: (id: string) =>
    request<{ record: ApiKeyRecord; plaintext_key: string }>(`/api/api-keys/${encodeURIComponent(id)}/rotate`, {
      method: 'POST',
    }),
  toggleApiKey: (id: string, enabled: boolean) =>
    request<ApiKeyRecord>(`/api/api-keys/${encodeURIComponent(id)}/toggle`, {
      method: 'PATCH',
      body: JSON.stringify({ enabled }),
    }),
  deleteApiKey: (id: string) =>
    request<{ ok: boolean }>(`/api/api-keys/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  testTranslate: (payload: {
    translate_provider?: string
    translate_api_url?: string
    translate_api_key?: string
    translate_model?: string
    target_lang?: string
    sample_text?: string
  }) =>
    request<{ ok: boolean; translated: string; message: string }>('/api/settings/translate-test', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  translateInboxText: (text: string, target_lang?: string) =>
    request<{ translated: string; target_lang: string; provider: string }>('/api/inbox/translate', {
      method: 'POST',
      body: JSON.stringify({ text, target_lang: target_lang || '' }),
    }),
  aiDraftInboxReply: (payload: {
    account_id: string
    dialog_id: number
    access_hash?: string | null
    sender_name?: string
    rule_id?: string | null
    custom_prompt?: string
    recent_messages?: { outgoing: boolean; text: string }[]
  }) =>
    request<{ draft: string; model: string; matched_kb_titles?: string[] }>('/api/inbox/ai-draft', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  summarizeInboxDialog: (payload: {
    account_id: string
    dialog_id: number
    access_hash?: string | null
    sender_name?: string
    recent_messages?: { outgoing: boolean; text: string }[]
  }) =>
    request<InboxSummaryResult>('/api/inbox/summarize', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  getSystemMetrics: () => request<SystemMetricsSnapshot>('/api/system/metrics'),
  getSystemDiagnostics: () => request<SystemDiagnosticsReport>('/api/system/diagnostics'),
  listPendingAutoDeletes: () => request<PendingAutoDeleteItem[]>('/api/system/auto-deletes'),
  cancelPendingAutoDeletes: (payload: {
    items?: { account_id: string; group_id: number; msg_id: number }[]
    clear_all?: boolean
  }) =>
    request<{ ok: boolean; removed: number; remaining: number }>('/api/system/auto-deletes/cancel', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  getStorageStats: () => request<StorageUsageStats>('/api/system/storage'),
  cleanStorage: (clear_all_media: boolean, clear_uploads = false) =>
    request<{ removed_files: number; freed_bytes: number; stats: StorageUsageStats }>(
      '/api/system/storage/clean',
      { method: 'POST', body: JSON.stringify({ clear_all_media, clear_uploads }) },
    ),
  compactStorageDb: () =>
    request<{ ok: boolean; report: DbCompactReport; stats: StorageUsageStats }>(
      '/api/system/storage/compact',
      { method: 'POST' },
    ),
  listLocalBackups: () => request<LocalBackupInfo[]>('/api/system/backups'),
  runLocalBackup: () =>
    request<{ filename: string; size_bytes: number; pruned_count: number }>('/api/system/backups/run', {
      method: 'POST',
    }),
  deleteLocalBackup: (filename: string) =>
    request<{ ok: boolean }>(`/api/system/backups/${encodeURIComponent(filename)}`, {
      method: 'DELETE',
    }),
  batchDeleteLocalBackups: (filenames: string[]) =>
    request<{ ok: boolean; deleted: number; skipped: number }>('/api/system/backups/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ filenames }),
    }),
  inspectLocalBackup: (filename: string) =>
    request<BackupInspectReport>(`/api/system/backups/${encodeURIComponent(filename)}/inspect`),
  restoreLocalBackup: (filename: string) =>
    request<{ ok: boolean; message: string }>(
      `/api/system/backups/${encodeURIComponent(filename)}/restore`,
      { method: 'POST' },
    ),
  testMysql: (payload: {
    dsn?: string
    host?: string
    port?: number
    user?: string
    password?: string
    database?: string
  }) =>
    request<MysqlTestResult>('/api/system/mysql/test', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  migrateFromSqlite: () =>
    request<{ ok: boolean; report: SqliteMigrationReport; message: string }>(
      '/api/system/mysql/migrate-from-sqlite',
      { method: 'POST' },
    ),
  inspectBackupZip: (file: File) => {
    const fd = new FormData()
    fd.append('file', file)
    return request<BackupInspectReport>('/api/system/backup/inspect', {
      method: 'POST',
      body: fd,
    })
  },
  restoreBackupZip: (file: File) => {
    const fd = new FormData()
    fd.append('file', file)
    return request<{ ok: boolean; report: BackupRestoreReport; message: string }>(
      '/api/system/backup/restore',
      { method: 'POST', body: fd },
    )
  },
  listPresets: () => request<TargetPreset[]>('/api/presets'),
  savePreset: (payload: { id?: string; name: string; targets: BroadcastTarget[] }) =>
    request<TargetPreset>('/api/presets', { method: 'POST', body: JSON.stringify(payload) }),
  deletePreset: (id: string) =>
    request<{ ok: boolean }>(`/api/presets/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  batchDeletePresets: (ids: string[]) =>
    request<{ ok: boolean; deleted: number }>('/api/presets/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  cleanDeadGroupsFromPresets: (payload: { group_ids?: number[]; group_titles?: string[] }) =>
    request<{ ok: boolean; updated_presets: number; deleted_presets?: number; removed_targets: number }>(
      '/api/presets/clean-dead-groups',
      { method: 'POST', body: JSON.stringify(payload) },
    ),
  leaveDeadGroups: (payload: {
    group_ids?: number[]
    group_titles?: string[]
    interval?: number
    interval_max?: number | null
  }) =>
    request<{
      task: TaskRecord
      target_count: number
      skipped_creators: number
      skipped_protected?: number
    }>('/api/presets/leave-dead-groups', { method: 'POST', body: JSON.stringify(payload) }),
  listSchedules: () => request<ScheduledJob[]>('/api/schedules'),
  saveSchedule: (payload: {
    id?: string
    name: string
    job_type:
      | 'broadcast'
      | 'login_check'
      | 'restriction_check'
      | 'warmup'
      | 'join_groups'
      | 'proxy_check'
      | 'lead_followup'
      | 'sync_groups'
      | 'bot_broadcast'
      | 'bot_sync'
    schedule_kind: 'once' | 'daily'
    run_at?: string
    daily_time?: string
    enabled?: boolean
    payload: Record<string, any>
  }) => request<ScheduledJob>('/api/schedules', { method: 'POST', body: JSON.stringify(payload) }),
  toggleSchedule: (id: string, enabled: boolean) =>
    request<ScheduledJob>(`/api/schedules/${encodeURIComponent(id)}/toggle`, {
      method: 'PATCH',
      body: JSON.stringify({ enabled }),
    }),
  batchToggleSchedules: (enabled: boolean, ids: string[] = []) =>
    request<{ updated: number; skipped_unchanged: number; enabled: boolean }>(
      '/api/schedules/batch-toggle',
      {
        method: 'POST',
        body: JSON.stringify({ enabled, ids }),
      },
    ),
  deleteSchedule: (id: string) =>
    request<{ ok: boolean }>(`/api/schedules/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  batchDeleteSchedules: (ids: string[]) =>
    request<{ ok: boolean; deleted: number }>('/api/schedules/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  runScheduleNow: (id: string) =>
    request<{ ok: boolean; message: string }>(`/api/schedules/${encodeURIComponent(id)}/run-now`, { method: 'POST' }),
  listLogs: (
    limit = 500,
    filters?: {
      phone?: string
      state?: string
      operator?: string
      preset?: 'errors' | 'audit' | 'bot' | 'roles' | 'nurture'
      date_from?: string
      date_to?: string
      q?: string
    },
  ) => {
    const qs = new URLSearchParams()
    qs.set('limit', String(limit))
    if (filters?.phone) qs.set('phone', filters.phone)
    if (filters?.state) qs.set('state', filters.state)
    if (filters?.operator) qs.set('operator', filters.operator)
    if (filters?.preset) qs.set('preset', filters.preset)
    if (filters?.date_from) qs.set('date_from', filters.date_from)
    if (filters?.date_to) qs.set('date_to', filters.date_to)
    if (filters?.q) qs.set('q', filters.q)
    return request<LogEntry[]>(`/api/logs?${qs.toString()}`)
  },
  clearLogs: () => request<{ ok: boolean }>('/api/logs', { method: 'DELETE' }),

  // Tasks
  listTasks: (kinds?: TaskKind[]) =>
    request<TaskRecord[]>(kinds?.length ? `/api/tasks?kind=${kinds.join(',')}` : '/api/tasks'),
  getTask: (id: string) => request<TaskRecord>(`/api/tasks/${encodeURIComponent(id)}`),
  getTaskItems: (id: string) => request<TaskItemRecord[]>(`/api/tasks/${encodeURIComponent(id)}/items`),
  renameTask: (id: string, name: string) =>
    request<TaskRecord>(`/api/tasks/${encodeURIComponent(id)}`, { method: 'PATCH', body: JSON.stringify({ name }) }),
  stopTask: (id: string) => request<{ stopped: boolean }>(`/api/tasks/${encodeURIComponent(id)}/stop`, { method: 'POST' }),
  resumeTask: (id: string) => request<TaskRecord>(`/api/tasks/${encodeURIComponent(id)}/resume`, { method: 'POST' }),
  cloneTask: (id: string) => request<TaskRecord>(`/api/tasks/${encodeURIComponent(id)}/clone`, { method: 'POST' }),
  retryFailedTask: (id: string) =>
    request<TaskRecord>(`/api/tasks/${encodeURIComponent(id)}/retry-failed`, { method: 'POST' }),
  deleteTask: (id: string) => request<{ ok: boolean }>(`/api/tasks/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  batchTasks: (action: 'stop' | 'delete' | 'resume' | 'retry_failed', task_ids: string[]) =>
    request<{ action: string; succeeded: number; skipped: number; not_found: number }>('/api/tasks/batch', {
      method: 'POST',
      body: JSON.stringify({ action, task_ids }),
    }),
  stopAllTasks: () => request<{ stopping: number }>('/api/tasks/stop-all', { method: 'POST' }),
  purgeFinishedTasks: () =>
    request<{ deleted: number }>('/api/tasks/purge-finished', { method: 'POST' }),

  // Accounts
  listAccounts: () => request<AccountRecord[]>('/api/accounts'),
  importAccounts: (form: FormData) =>
    request<{
      added: number
      skipped: number
      errors: string[]
      accounts: AccountRecord[]
      auto_assigned_proxies?: number
    }>('/api/accounts/import', { method: 'POST', body: form }),
  importStringSessions: (payload: {
    sessions_text: string
    api_id?: number | null
    api_hash?: string
    remark?: string
    tags?: string[]
    connection?: AccountConnection
    auto_assign_proxy?: boolean
  }) =>
    request<{
      added: number
      skipped: number
      errors: string[]
      accounts: AccountRecord[]
      auto_assigned_proxies?: number
    }>('/api/accounts/import-string', { method: 'POST', body: JSON.stringify(payload) }),
  exportStringSessions: (ids: string[]) =>
    request<{
      count: number
      items: { id: string; phone: string; remark: string; string_session: string }[]
      text: string
    }>('/api/accounts/export-string', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  startBatchSecurityHarden: (payload: {
    account_ids: string[]
    hide_phone: boolean
    restrict_group_invite: boolean
    hide_last_seen: boolean
    hide_forwards?: boolean
    archive_stranger_dms?: boolean
    hide_read_marks?: boolean
    default_ttl_days?: number | null
    account_ttl_days?: number | null
    enable_sensitive_content?: boolean
    disable_contact_signup_notify?: boolean
    kick_other_devices: boolean
    set_twofa: boolean
    current_twofa_password?: string
    new_twofa_password?: string
    twofa_hint?: string
    interval?: number
    concurrency?: number
  }) =>
    request<TaskRecord>('/api/accounts/batch-security', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchTestProxy: (account_ids: string[]) =>
    request<{ total: number; ok_count: number; fail_count: number; results: BatchProxyResultRow[] }>(
      '/api/accounts/batch-test-proxy',
      { method: 'POST', body: JSON.stringify({ account_ids }) },
    ),
  batchRefreshGroups: (account_ids: string[]) =>
    request<{
      results: {
        account_id: string
        ok: boolean
        count: number
        fetched_at?: string
        complete?: boolean
        note: string
        groups: JoinedGroupInfo[]
        write_blocks?: Record<string, string>
      }[]
      skipped_unavailable?: number
    }>('/api/accounts/batch-refresh-groups', {
      method: 'POST',
      body: JSON.stringify({ account_ids }),
    }),
  listAccountDevices: (id: string) =>
    request<{ devices: ActiveDeviceInfo[]; authorization_ttl_days?: number }>(
      `/api/accounts/${encodeURIComponent(id)}/devices`,
    ),
  kickAccountDevices: (id: string, hash?: string | null) =>
    request<{ ok: boolean; message: string }>(`/api/accounts/${encodeURIComponent(id)}/devices/kick`, {
      method: 'POST',
      body: JSON.stringify({ hash: hash || null }),
    }),
  setAccountDeviceTtl: (id: string, ttl_days: number) =>
    request<{ ok: boolean; authorization_ttl_days: number; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/devices/ttl`,
      {
        method: 'POST',
        body: JSON.stringify({ ttl_days }),
      },
    ),
  listAccountWebSessions: (id: string) =>
    request<{ web_sessions: WebAuthorizationInfo[] }>(
      `/api/accounts/${encodeURIComponent(id)}/web-sessions`,
    ),
  kickAccountWebSessions: (id: string, hash?: string | null) =>
    request<{ ok: boolean; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/web-sessions/kick`,
      {
        method: 'POST',
        body: JSON.stringify({ hash: hash || null }),
      },
    ),
  getAccountTwoFa: (id: string) => request<TwoFaStatus>(`/api/accounts/${encodeURIComponent(id)}/2fa`),
  updateAccountTwoFa: (
    id: string,
    payload: { current_password: string; new_password: string; hint: string },
  ) =>
    request<{ ok: boolean; message: string }>(`/api/accounts/${encodeURIComponent(id)}/2fa`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  declineAccountTwoFaReset: (id: string) =>
    request<{ ok: boolean; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/2fa/decline-reset`,
      { method: 'POST' },
    ),
  clearAccountDrafts: (id: string) =>
    request<{ ok: boolean; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/drafts/clear`,
      { method: 'POST' },
    ),
  listAccountBlocked: (id: string, limit = 50) =>
    request<{ account_id: string; total: number; items: BlockedPeerItem[] }>(
      `/api/accounts/${encodeURIComponent(id)}/blocked?limit=${encodeURIComponent(String(limit))}`,
    ),
  unblockAccountPeer: (
    id: string,
    payload: { peer_id: number; peer_kind?: string; access_hash?: string | null },
  ) =>
    request<{ ok: boolean; peer_id: number; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/blocked/unblock`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  getAccountPrivacy: (id: string) =>
    request<AccountPrivacySnapshot>(`/api/accounts/${encodeURIComponent(id)}/privacy`),
  getAccountLiveProfile: (id: string) =>
    request<AccountLiveProfile>(`/api/accounts/${encodeURIComponent(id)}/profile/live`),
  updateAccountLiveProfile: (
    id: string,
    payload: {
      first_name?: string
      last_name?: string
      about?: string
      username?: string
      birthday?: { clear?: boolean; day?: number; month?: number; year?: number | null }
    },
  ) =>
    request<{ ok: boolean; updated: string[]; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/profile/live`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  updateAccountAvatar: (
    id: string,
    file: File | null,
    opts?: { remove?: boolean; clear_old?: boolean },
  ) => {
    const q = new URLSearchParams()
    if (opts?.remove) q.set('remove', 'true')
    if (opts?.clear_old) q.set('clear_old', 'true')
    const qs = q.toString() ? `?${q.toString()}` : ''
    if (opts?.remove || !file) {
      return request<{ ok: boolean; deleted_count: number; uploaded: boolean; message: string }>(
        `/api/accounts/${encodeURIComponent(id)}/profile/avatar${qs}`,
        { method: 'POST' },
      )
    }
    const fd = new FormData()
    if (opts?.clear_old) fd.append('clear_old', 'true')
    fd.append('file', file)
    return request<{ ok: boolean; deleted_count: number; uploaded: boolean; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/profile/avatar${qs}`,
      { method: 'POST', body: fd },
    )
  },
  setAccountPersonalChannel: (
    id: string,
    payload: { channel_id?: number | null; access_hash?: string | null },
  ) =>
    request<{ ok: boolean; bound: boolean; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/profile/personal-channel`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  updateAccountPrivacy: (id: string, payload: Partial<AccountPrivacySnapshot>) =>
    request<{ ok: boolean; updated: string[]; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/privacy`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  listAccountContacts: (id: string) =>
    request<{
      account_id: string
      account_label: string
      count: number
      contacts: AccountContactItem[]
    }>(`/api/accounts/${encodeURIComponent(id)}/contacts`),
  addAccountContact: (
    id: string,
    payload: { phone: string; first_name: string; last_name?: string },
  ) =>
    request<{ ok: boolean; matched: boolean; contact: AccountContactItem | null }>(
      `/api/accounts/${encodeURIComponent(id)}/contacts/add`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  deleteAccountContact: (
    id: string,
    payload: { user_id: number; access_hash?: string | null },
  ) =>
    request<{ ok: boolean; user_id: number; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/contacts/delete`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  getAccountOtp: (id: string, limit = 5) =>
    request<{
      account_id: string
      account_label: string
      phone: string
      latest_code: string | null
      latest_date: string | null
      messages: { id: number; date: string; date_ts: number; code: string | null; text: string }[]
    }>(`/api/accounts/${encodeURIComponent(id)}/otp?limit=${limit}`),
  exportAccounts: async (ids: string[]) => {
    const resp = await fetch('/api/accounts/export', {
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ ids }),
    })
    if (!resp.ok) {
      if (resp.status === 401) {
        notifyUnauthorized()
      }
      let msg = `导出失败 (${resp.status})`
      try {
        const d = await resp.json()
        if (d?.error) msg = d.error
      } catch {
        // ignore
      }
      throw new ApiError(resp.status, msg)
    }
    const blob = await resp.blob()
    const filename = parseContentDispositionFilename(
      resp.headers.get('content-disposition'),
      'tg-accounts-export.zip',
    )
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = filename
    document.body.appendChild(a)
    a.click()
    a.remove()
    // 延迟释放 ObjectURL，兼容 Safari 等浏览器异步接管下载
    setTimeout(() => URL.revokeObjectURL(url), 1000)
  },
  batchUpdateConnection: (payload: {
    account_ids: string[]
    mode: 'single' | 'pool'
    connection?: AccountConnection
    proxy_lines?: string
    default_proxy_type?: ProxyType
    cycle?: boolean
  }) =>
    request<{ updated: number; accounts: AccountRecord[] }>('/api/accounts/batch-connection', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchUpdateRemark: (account_ids: string[], remark: string) =>
    request<{ updated: number }>('/api/accounts/batch-remark', {
      method: 'POST',
      body: JSON.stringify({ account_ids, remark }),
    }),
  updateAccountTags: (id: string, tags: string[]) =>
    request<AccountRecord>(`/api/accounts/${encodeURIComponent(id)}/tags`, {
      method: 'PATCH',
      body: JSON.stringify({ tags }),
    }),
  batchUpdateTags: (
    account_ids: string[],
    mode: 'set' | 'add' | 'remove' | 'replace',
    tags: string[],
    remove_tags?: string[],
  ) =>
    request<{ updated: number }>('/api/accounts/batch-tags', {
      method: 'POST',
      body: JSON.stringify({ account_ids, mode, tags, remove_tags: remove_tags || [] }),
    }),
  manageAccountTag: (payload: {
    action: 'rename' | 'delete'
    from_tag: string
    to_tag?: string
    sync_references?: boolean
  }) =>
    request<{
      action: string
      from_tag: string
      to_tag: string
      updated_accounts: number
      updated_bots?: number
      updated_rules?: number
      updated_schedules: number
      updated_relay_presets: number
      updated_roles?: number
      updated_settings_nurture?: number
      updated_users: number
      updated_api_keys: number
      remaining_bot_refs?: number
      remaining_rule_refs?: number
      remaining_schedule_refs: number
      remaining_relay_preset_refs: number
      remaining_role_refs?: number
      remaining_settings_refs?: number
      remaining_user_refs: number
      remaining_api_key_refs: number
    }>('/api/accounts/tags/manage', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  startWarmup: (payload: {
    account_ids: string[]
    account_tags?: string[]
    channel_links: string[]
    channels_per_run?: number
    read_messages: boolean
    send_reactions: boolean
    reaction_probability?: number
    reaction_emojis?: string[]
    browse_joined_groups?: boolean
    save_note_to_self: boolean
    self_messages?: string[]
    enable_p2p_chat?: boolean
    p2p_messages?: string[]
    concurrency?: number
    action_interval_min: number
    action_interval_max: number
    account_interval: number
    graduate_after_runs?: number
    graduate_remove_tag?: string
    graduate_add_tag?: string
  }) =>
    request<TaskRecord>('/api/accounts/warmup', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  deleteAccounts: (ids: string[], remove_files: boolean) =>
    request<{
      deleted: number
      updated_presets?: number
      deleted_presets?: number
      cleaned_relay_presets?: number
      updated_schedules?: number
      paused_schedules?: number
    }>('/api/accounts/delete', {
      method: 'POST',
      body: JSON.stringify({ ids, remove_files }),
    }),
  updateRemark: (id: string, remark: string) =>
    request<AccountRecord>(`/api/accounts/${encodeURIComponent(id)}/remark`, {
      method: 'PATCH',
      body: JSON.stringify({ remark }),
    }),
  updateConnection: (id: string, conn: AccountConnection) =>
    request<AccountRecord>(`/api/accounts/${encodeURIComponent(id)}/connection`, {
      method: 'PATCH',
      body: JSON.stringify(conn),
    }),
  checkLogin: (account_ids: string[], interval?: number, concurrency?: number) =>
    request<TaskRecord>('/api/accounts/check-login', {
      method: 'POST',
      body: JSON.stringify({ account_ids, interval, concurrency }),
    }),
  checkRestrictions: (account_ids: string[], interval?: number, concurrency?: number) =>
    request<TaskRecord>('/api/accounts/check-restrictions', {
      method: 'POST',
      body: JSON.stringify({ account_ids, interval, concurrency }),
    }),
  getApiDefaults: () => request<{ api_id: number | null; api_hash: string }>('/api/accounts/api-defaults'),
  phoneLoginStart: (
    phone: string,
    api_id: number,
    api_hash: string,
    connection?: AccountConnection,
    proxy_id?: string,
  ) =>
    request<{ login_id: string; stage: string; note: string; hint?: string | null; account?: AccountRecord | null }>(
      '/api/accounts/phone-login/start',
      { method: 'POST', body: JSON.stringify({ phone, api_id, api_hash, connection, proxy_id }) },
    ),
  phoneLoginSubmit: (login_id: string, secret: string, remark: string, tags?: string[]) =>
    request<{ login_id: string; stage: string; note: string; hint?: string | null; account?: AccountRecord | null }>(
      '/api/accounts/phone-login/submit',
      { method: 'POST', body: JSON.stringify({ login_id, secret, remark, tags }) },
    ),
  phoneLoginCancel: (login_id: string) =>
    request<{ ok: boolean }>(`/api/accounts/phone-login/${encodeURIComponent(login_id)}`, { method: 'DELETE' }),
  qrLoginStart: (
    api_id: number,
    api_hash: string,
    connection?: AccountConnection,
    proxy_id?: string,
  ) =>
    request<{
      login_id: string
      stage: string
      qr_url?: string | null
      expires_at?: number | null
      note: string
      hint?: string | null
      account?: AccountRecord | null
    }>('/api/accounts/qr-login/start', {
      method: 'POST',
      body: JSON.stringify({ api_id, api_hash, connection, proxy_id }),
    }),
  qrLoginPoll: (login_id: string, remark: string, tags?: string[]) =>
    request<{
      login_id: string
      stage: string
      qr_url?: string | null
      expires_at?: number | null
      note: string
      hint?: string | null
      account?: AccountRecord | null
    }>('/api/accounts/qr-login/poll', {
      method: 'POST',
      body: JSON.stringify({ login_id, remark, tags }),
    }),
  qrLoginPassword: (login_id: string, password: string, remark: string, tags?: string[]) =>
    request<{
      login_id: string
      stage: string
      qr_url?: string | null
      expires_at?: number | null
      note: string
      hint?: string | null
      account?: AccountRecord | null
    }>('/api/accounts/qr-login/password', {
      method: 'POST',
      body: JSON.stringify({ login_id, password, remark, tags }),
    }),
  qrLoginCancel: (login_id: string) =>
    request<{ ok: boolean }>(`/api/accounts/qr-login/${encodeURIComponent(login_id)}`, { method: 'DELETE' }),
  getJoinedGroups: (id: string) =>
    request<{
      cached: boolean
      fetched_at: string
      complete: boolean
      note: string
      groups: JoinedGroupInfo[]
      write_blocks?: Record<string, string>
    }>(`/api/accounts/${encodeURIComponent(id)}/joined-groups`),
  listForumTopics: (
    accountId: string,
    groupId: number,
    opts?: { access_hash?: string | number | null; q?: string; limit?: number },
  ) => {
    const qs = new URLSearchParams()
    if (opts?.access_hash != null && String(opts.access_hash).trim() !== '') {
      qs.set('access_hash', String(opts.access_hash))
    }
    if (opts?.q?.trim()) qs.set('q', opts.q.trim())
    if (opts?.limit) qs.set('limit', String(opts.limit))
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      account_id: string
      group_id: number
      is_forum: boolean
      topics: ForumTopicInfo[]
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/topics${suffix}`,
    )
  },
  createForumTopic: (
    accountId: string,
    groupId: number,
    payload: { access_hash?: string | null; title: string; icon_color?: number },
  ) =>
    request<{ account_id: string; group_id: number; topic: ForumTopicInfo }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/topics`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  editForumTopic: (
    accountId: string,
    groupId: number,
    topicId: number,
    payload: { access_hash?: string | null; title?: string; closed?: boolean },
  ) =>
    request<{ ok: boolean; topic_id: number; title?: string; closed?: boolean }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/topics/${topicId}`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  editTelegramGroupInfo: (
    accountId: string,
    groupId: number,
    payload: {
      access_hash?: string | null
      title?: string
      about?: string
      slowmode_seconds?: number
      username?: string
    },
  ) =>
    request<{ ok: boolean; group_id: number; updated: string[] }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/info`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  updateGroupPhoto: (
    accountId: string,
    groupId: number,
    file: File | null,
    opts?: { access_hash?: string | null; remove?: boolean },
  ) => {
    const qs = new URLSearchParams()
    if (opts?.access_hash) qs.set('access_hash', opts.access_hash)
    if (opts?.remove) qs.set('remove', 'true')
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    const url = `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/photo${suffix}`
    if (opts?.remove || !file) {
      return request<{ ok: boolean; label: string }>(url, { method: 'POST' })
    }
    const fd = new FormData()
    fd.append('file', file)
    if (opts?.access_hash) fd.append('access_hash', opts.access_hash)
    return request<{ ok: boolean; label: string }>(url, {
      method: 'POST',
      body: fd,
    })
  },
  setChannelDiscussionGroup: (
    accountId: string,
    groupId: number,
    payload: {
      access_hash?: string | null
      discussion_group_id?: number | null
      discussion_access_hash?: string | null
    },
  ) =>
    request<{ ok: boolean; linked: boolean; discussion_group_id: number | null; message: string }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/discussion`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  createTelegramGroup: (
    accountId: string,
    payload: { kind: 'supergroup' | 'forum' | 'channel'; title: string; about?: string; username?: string },
  ) =>
    request<{
      account_id: string
      group: JoinedGroupInfo
      username_warning?: string | null
    }>(`/api/accounts/${encodeURIComponent(accountId)}/groups/create`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  exportShareFolder: (
    accountId: string,
    payload: {
      title: string
      groups: { group_id: number; access_hash?: string | null }[]
    },
  ) =>
    request<{
      ok: boolean
      account_id: string
      folder: { filter_id: number; title: string; url: string; peer_count: number }
    }>(`/api/accounts/${encodeURIComponent(accountId)}/groups/share-folder`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  searchPublicGroups: (accountId: string, q: string, limit = 30) => {
    const qs = new URLSearchParams({ q: q.trim(), limit: String(limit) })
    return request<{
      account_id: string
      account_label: string
      query: string
      count: number
      items: {
        id: number
        title: string
        username: string
        link: string
        entity_type: string
        participants_count: number | null
        is_broadcast: boolean
        is_forum: boolean
        already_joined: boolean
        verified: boolean
      }[]
    }>(`/api/accounts/${encodeURIComponent(accountId)}/groups/search?${qs.toString()}`)
  },
  getChannelRecommendations: (
    accountId: string,
    params?: { group_id?: number; access_hash?: string | null; username?: string },
  ) => {
    const qs = new URLSearchParams()
    if (params?.group_id) qs.set('group_id', String(params.group_id))
    if (params?.access_hash) qs.set('access_hash', params.access_hash)
    if (params?.username?.trim()) qs.set('username', params.username.trim())
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      account_id: string
      account_label: string
      count: number
      items: {
        id: number
        title: string
        username: string
        link: string
        entity_type: string
        participants_count: number | null
        is_broadcast: boolean
        is_forum: boolean
        already_joined: boolean
        verified: boolean
      }[]
    }>(`/api/accounts/${encodeURIComponent(accountId)}/groups/recommendations${suffix}`)
  },
  moderateGroupMember: (
    accountId: string,
    groupId: number,
    payload: {
      access_hash?: string | null
      user_id: number
      user_access_hash?: string | null
      username?: string
      msg_id?: number
      action: 'ban' | 'mute_24h' | 'mute_forever' | 'unban'
    },
  ) =>
    request<{ ok: boolean; action: string; label: string }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/moderate`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  listGroupMembers: (
    accountId: string,
    groupId: number,
    params?: { access_hash?: string | null; kind?: 'admins' | 'kicked' | 'banned'; limit?: number },
  ) => {
    const qs = new URLSearchParams()
    if (params?.access_hash) qs.set('access_hash', params.access_hash)
    if (params?.kind) qs.set('kind', params.kind)
    if (params?.limit) qs.set('limit', String(params.limit))
    return request<{
      account_id: string
      group_id: number
      kind: 'admins' | 'kicked' | 'banned'
      total: number
      members: SupergroupMemberRow[]
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/members?${qs.toString()}`,
    )
  },
  listGroupAdminLog: (
    accountId: string,
    groupId: number,
    params?: { access_hash?: string | null; q?: string; limit?: number },
  ) => {
    const qs = new URLSearchParams()
    if (params?.access_hash) qs.set('access_hash', params.access_hash)
    if (params?.q) qs.set('q', params.q)
    if (params?.limit) qs.set('limit', String(params.limit))
    return request<{
      account_id: string
      group_id: number
      count: number
      events: AdminLogEventItem[]
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/admin-log?${qs.toString()}`,
    )
  },
  setGroupPermissions: (
    accountId: string,
    groupId: number,
    payload: { access_hash?: string | null; preset: 'lockdown' | 'text_only' | 'open' },
  ) =>
    request<{ ok: boolean; preset: string; label: string }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/permissions`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  toggleGroupSecurity: (
    accountId: string,
    groupId: number,
    payload: {
      access_hash?: string | null
      setting:
        | 'noforwards'
        | 'participants_hidden'
        | 'antispam'
        | 'hidden_prehistory'
        | 'forum'
        | 'signatures'
        | 'signature_profiles'
        | 'join_to_send'
        | 'join_request'
      enabled: boolean
    },
  ) =>
    request<{ ok: boolean; setting: string; enabled: boolean; label: string }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/toggles`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  editGroupAdmin: (
    accountId: string,
    groupId: number,
    payload: {
      access_hash?: string | null
      user_id?: number
      user_access_hash?: string | null
      username?: string
      role: 'poster' | 'moderator' | 'full' | 'demote'
      rank?: string
    },
  ) =>
    request<{ ok: boolean; role: string; label: string }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/admins`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  getGroupFullInfo: (accountId: string, groupId: number, params?: { access_hash?: string | null }) => {
    const qs = new URLSearchParams()
    if (params?.access_hash) qs.set('access_hash', params.access_hash)
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      account_id: string
      account_label: string
      group_id: number
      telemetry: GroupFullTelemetry
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/full-info${suffix}`,
    )
  },
  getGroupStats: (
    accountId: string,
    groupId: number,
    params?: { access_hash?: string | null; is_broadcast?: boolean },
  ) => {
    const qs = new URLSearchParams()
    if (params?.access_hash) qs.set('access_hash', params.access_hash)
    if (typeof params?.is_broadcast === 'boolean') {
      qs.set('is_broadcast', params.is_broadcast ? 'true' : 'false')
    }
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      account_id: string
      account_label: string
      group_id: number
      stats: GroupNativeStats
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/stats${suffix}`,
    )
  },
  exportGroupInviteLink: (
    accountId: string,
    groupId: number,
    payload: {
      access_hash?: string | null
      title?: string
      expire_hours?: number
      usage_limit?: number
      request_needed?: boolean
      subscription_stars?: number
    },
  ) =>
    request<{
      account_id: string
      group_id: number
      invite: {
        link: string
        title: string
        expire_date: number | null
        usage_limit: number | null
        usage: number
        requested: number
        request_needed: boolean
        permanent: boolean
        revoked: boolean
        subscription_stars?: number | null
        subscription_period?: number | null
      }
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/invite-link`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  listGroupInviteLinks: (
    accountId: string,
    groupId: number,
    opts?: { access_hash?: string | null; revoked?: boolean; limit?: number },
  ) => {
    const qs = new URLSearchParams()
    if (opts?.access_hash) qs.set('access_hash', opts.access_hash)
    if (opts?.revoked) qs.set('revoked', 'true')
    if (opts?.limit) qs.set('limit', String(opts.limit))
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      account_id: string
      group_id: number
      invites: {
        link: string
        title: string
        expire_date: number | null
        usage_limit: number | null
        usage: number
        requested: number
        request_needed: boolean
        permanent: boolean
        revoked: boolean
        subscription_stars?: number | null
        subscription_period?: number | null
      }[]
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/invite-links${suffix}`,
    )
  },
  revokeGroupInviteLink: (
    accountId: string,
    groupId: number,
    payload: { access_hash?: string | null; link: string },
  ) =>
    request<{ ok: boolean; revoked_link: string }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/invite-link/revoke`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  resolveGroupJoinRequests: (
    accountId: string,
    groupId: number,
    payload: { access_hash?: string | null; approved: boolean; link?: string },
  ) =>
    request<{ ok: boolean; approved: boolean; group_id: number }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/join-requests/resolve`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  listGroupJoinRequests: (
    accountId: string,
    groupId: number,
    params?: { access_hash?: string | null; link?: string; limit?: number },
  ) => {
    const qs = new URLSearchParams()
    if (params?.access_hash) qs.set('access_hash', params.access_hash)
    if (params?.link) qs.set('link', params.link)
    if (params?.limit) qs.set('limit', String(params.limit))
    return request<{
      account_id: string
      group_id: number
      total: number
      requests: JoinRequestItem[]
    }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/join-requests?${qs.toString()}`,
    )
  },
  resolveOneGroupJoinRequest: (
    accountId: string,
    groupId: number,
    payload: {
      access_hash?: string | null
      user_id: number
      user_access_hash?: string | null
      approved: boolean
    },
  ) =>
    request<{ ok: boolean; approved: boolean; user_id: number }>(
      `/api/accounts/${encodeURIComponent(accountId)}/groups/${encodeURIComponent(String(groupId))}/join-requests/one`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  refreshJoinedGroups: (id: string) =>
    request<{
      cached: boolean
      fetched_at: string
      complete: boolean
      note: string
      groups: JoinedGroupInfo[]
      write_blocks?: Record<string, string>
    }>(`/api/accounts/${encodeURIComponent(id)}/joined-groups`, { method: 'POST' }),
  startMuteArchive: (id: string, exclusions: string[], save_exclusions: boolean) =>
    request<TaskRecord>(`/api/accounts/${encodeURIComponent(id)}/mute-archive`, {
      method: 'POST',
      body: JSON.stringify({ exclusions, save_exclusions }),
    }),
  startBatchMuteArchive: (payload: {
    account_ids: string[]
    exclusions?: string[]
    save_exclusions?: boolean
    concurrency?: number
  }) =>
    request<TaskRecord>('/api/accounts/batch-mute-archive', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  // Account Dialogs & Message History + Live Reply + Export + Unified Inbox
  unifiedInbox: (opts?: {
    unread_only?: boolean
    private_only?: boolean
    include_archived?: boolean
    account_ids?: string[]
    tag?: string
    limit_per_account?: number
  }) => {
    const qs = new URLSearchParams()
    if (opts?.unread_only) qs.set('unread_only', 'true')
    if (opts?.private_only !== undefined) qs.set('private_only', String(opts.private_only))
    if (opts?.include_archived) qs.set('include_archived', 'true')
    if (opts?.account_ids?.length) qs.set('account_ids', opts.account_ids.join(','))
    if (opts?.tag?.trim()) qs.set('tag', opts.tag.trim())
    if (opts?.limit_per_account) qs.set('limit_per_account', String(opts.limit_per_account))
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      items: UnifiedInboxItem[]
      scanned_accounts: number
      total_eligible_accounts?: number
      failed_accounts: { phone: string; error: string }[]
      total_unread: number
    }>(`/api/inbox${suffix}`)
  },
  listInboxNotes: (account_id?: string) => {
    const suffix = account_id ? `?account_id=${encodeURIComponent(account_id)}` : ''
    return request<DialogNoteRecord[]>(`/api/inbox/notes${suffix}`)
  },
  saveInboxNote: (payload: {
    account_id: string
    dialog_id: number
    assignee: string
    note: string
    status?: 'open' | 'following' | 'resolved'
    follow_up_at?: string
  }) =>
    request<DialogNoteRecord>('/api/inbox/notes', {
      method: 'PUT',
      body: JSON.stringify(payload),
    }),
  autoAssignInbox: (payload: {
    items: { account_id: string; dialog_id: number }[]
    agent_usernames?: string[]
  }) =>
    request<{
      assigned: number
      skipped: number
      updated_notes: DialogNoteRecord[]
      breakdown: Record<string, number>
    }>('/api/inbox/auto-assign', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  handoverInbox: (payload: {
    from_assignee: string
    mode?: 'transfer' | 'resolve'
    to_assignee?: string
    include_resolved?: boolean
    account_ids?: string[]
  }) =>
    request<{
      count: number
      skipped_out_of_scope?: number
      mode: 'transfer' | 'resolve'
      from_assignee: string
      to_assignee: string
      updated_notes: DialogNoteRecord[]
    }>('/api/inbox/handover', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchInboxAction: (payload: {
    action:
      | 'mark_read'
      | 'mark_unread'
      | 'claim'
      | 'resolve'
      | 'archive'
      | 'unarchive'
      | 'mute'
      | 'unmute'
      | 'pin'
      | 'unpin'
      | 'reply'
    items: {
      account_id: string
      dialog_id: number
      access_hash?: string | null
      max_id?: number
      title?: string
      username?: string
    }[]
    text?: string
    parse_mode?: 'plain' | 'markdown' | 'html'
    silent?: boolean
    no_webpage?: boolean
    auto_mark_read?: boolean
  }) =>
    request<{
      action:
        | 'mark_read'
        | 'mark_unread'
        | 'claim'
        | 'resolve'
        | 'archive'
        | 'unarchive'
        | 'mute'
        | 'unmute'
        | 'pin'
        | 'unpin'
        | 'reply'
      succeeded: number
      failed: number
      succeeded_items?: { account_id: string; dialog_id: number }[]
      errors?: { account_id: string; dialog_id: number; error: string }[]
      updated_notes: DialogNoteRecord[]
      crm_advanced_count?: number
    }>('/api/inbox/batch-action', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  deleteInboxNote: (account_id: string, dialog_id: number) =>
    request<{ removed: boolean }>(
      `/api/inbox/notes?account_id=${encodeURIComponent(account_id)}&dialog_id=${dialog_id}`,
      { method: 'DELETE' },
    ),
  quickSaveInboxLead: (payload: {
    user_id: number
    username?: string
    name?: string
    phone?: string
    tag?: string
    status?: LeadCrmStatus
    note?: string
    clear_tag?: boolean
    clear_note?: boolean
  }) =>
    request<{
      ok: boolean
      status: LeadCrmStatus
      lead?: LeadPoolEntry | null
      intent_score?: number
      timeline_count?: number
      recent_timeline?: import('./types').LeadTimelineEvent[]
    }>('/api/inbox/quick-lead', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  getInboxLead: (user_id: number, account_id?: string) => {
    const qs = account_id ? `?account_id=${encodeURIComponent(account_id)}` : ''
    return request<{
      lead: LeadPoolEntry | null
      blacklisted?: boolean
      intent_score?: number
      timeline_count?: number
      recent_timeline?: import('./types').LeadTimelineEvent[]
      cross_touchpoints?: import('./types').CustomerCrossTouchpoints | null
    }>(`/api/inbox/lead/${user_id}${qs}`)
  },
  listInboxAgents: () => request<{ agents: InboxAgentInfo[] }>('/api/inbox/agents'),
  quickBlacklistInboxUser: (user_id: number, title = '') =>
    request<{ ok: boolean; blacklisted?: boolean; lead?: LeadPoolEntry | null }>(
      '/api/inbox/quick-blacklist',
      {
        method: 'POST',
        body: JSON.stringify({ user_id, title }),
      },
    ),
  quickUnblacklistInboxUser: (user_id: number) =>
    request<{ ok: boolean; removed: boolean; blacklisted: boolean; lead?: LeadPoolEntry | null }>(
      `/api/inbox/quick-blacklist/${user_id}`,
      { method: 'DELETE' },
    ),
  editAccountMessage: (
    id: string,
    msgId: number,
    payload: {
      dialog_id: number
      access_hash?: string | null
      text: string
      dialog_title?: string
      parse_mode?: 'plain' | 'markdown' | 'html'
    },
  ) =>
    request<{ ok: boolean; text: string }>(`/api/accounts/${encodeURIComponent(id)}/messages/${msgId}`, {
      method: 'PATCH',
      body: JSON.stringify(payload),
    }),
  forwardAccountMessage: (
    id: string,
    payload: {
      from_dialog_id: number
      from_access_hash?: string | null
      msg_id?: number
      msg_ids?: number[]
      to_dialog_id: number
      to_access_hash?: string | null
      drop_author?: boolean
      silent?: boolean
      to_title?: string
    },
  ) =>
    request<{ ok: boolean; sent_msg_id: number | null }>(`/api/accounts/${encodeURIComponent(id)}/messages/forward`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  reactChatMessage: (
    id: string,
    payload: {
      dialog_id: number
      access_hash?: string | null
      msg_id: number
      emoji: string
      dialog_title?: string
    },
  ) =>
    request<{ ok: boolean; msg_id: number; emoji: string }>(`/api/accounts/${encodeURIComponent(id)}/messages/react`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  pinChatMessage: (
    id: string,
    payload: {
      dialog_id: number
      access_hash?: string | null
      msg_id: number
      unpin?: boolean
      silent?: boolean
      pm_oneside?: boolean
      dialog_title?: string
    },
  ) =>
    request<{ ok: boolean; msg_id: number; pinned: boolean }>(`/api/accounts/${encodeURIComponent(id)}/messages/pin`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  unpinAllAccountMessages: (
    id: string,
    payload: { dialog_id: number; access_hash?: string | null },
  ) =>
    request<{ ok: boolean }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/unpin-all`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  batchDeleteAccountMessages: (
    id: string,
    payload: { dialog_id: number; access_hash?: string | null; msg_ids: number[] },
  ) =>
    request<{ ok: boolean; deleted: number; msg_ids: number[] }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/batch-delete`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  listAccountDialogs: (id: string, opts?: { limit?: number; reconnect?: boolean }) => {
    const qs = new URLSearchParams()
    if (opts?.limit) qs.set('limit', String(opts.limit))
    if (opts?.reconnect) qs.set('reconnect', 'true')
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      account_id: string
      account_phone: string
      dialogs: DialogSummary[]
      counts: { all: number; private: number; group: number; channel: number; bot: number }
    }>(`/api/accounts/${encodeURIComponent(id)}/dialogs${suffix}`)
  },
  listAccountDialogFolders: (id: string) =>
    request<{ account_id: string; folders: DialogFolderInfo[] }>(
      `/api/accounts/${encodeURIComponent(id)}/dialogs/folders`,
    ),
  saveAccountDialogFolder: (
    id: string,
    payload: {
      id?: number
      title: string
      emoticon?: string
      contacts?: boolean
      non_contacts?: boolean
      groups?: boolean
      broadcasts?: boolean
      bots?: boolean
      exclude_muted?: boolean
      exclude_read?: boolean
      exclude_archived?: boolean
    },
  ) =>
    request<{ ok: boolean; filter_id: number; folders: DialogFolderInfo[]; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/dialogs/folders`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  deleteAccountDialogFolder: (id: string, filterId: number) =>
    request<{ ok: boolean; filter_id: number; folders: DialogFolderInfo[]; message: string }>(
      `/api/accounts/${encodeURIComponent(id)}/dialogs/folders/${encodeURIComponent(String(filterId))}`,
      { method: 'DELETE' },
    ),
  searchAccountMessagesGlobal: (
    id: string,
    params: { q: string; scope?: 'all' | 'private' | 'group' | 'channel'; limit?: number },
  ) => {
    const qs = new URLSearchParams({ q: params.q })
    if (params.scope && params.scope !== 'all') qs.set('scope', params.scope)
    if (params.limit) qs.set('limit', String(params.limit))
    return request<{ account_id: string; query: string; count: number; hits: GlobalSearchHit[] }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/search-global?${qs.toString()}`,
    )
  },
  listAccountMessages: (
    id: string,
    params: {
      dialog_id: number
      access_hash?: string | null
      limit?: number
      offset_id?: number
      min_id?: number
      q?: string
      media_filter?: string
      date_from?: number | null
      date_to?: number | null
    },
  ) => {
    const qs = new URLSearchParams()
    qs.set('dialog_id', String(params.dialog_id))
    if (params.access_hash) {
      qs.set('access_hash', params.access_hash)
    }
    if (params.limit) qs.set('limit', String(params.limit))
    if (params.offset_id) qs.set('offset_id', String(params.offset_id))
    if (params.min_id) qs.set('min_id', String(params.min_id))
    if (params.q?.trim()) qs.set('q', params.q.trim())
    if (params.media_filter && params.media_filter !== 'all') {
      qs.set('media_filter', params.media_filter)
    }
    if (params.date_from) qs.set('date_from', String(params.date_from))
    if (params.date_to) qs.set('date_to', String(params.date_to))
    return request<MessagesPage>(`/api/accounts/${encodeURIComponent(id)}/messages?${qs.toString()}`)
  },
  markDialogRead: (id: string, dialog_id: number, access_hash?: string | null, max_id?: number) =>
    request<{ ok: boolean }>(`/api/accounts/${encodeURIComponent(id)}/dialogs/read`, {
      method: 'POST',
      body: JSON.stringify({
        dialog_id,
        access_hash: access_hash || null,
        max_id: max_id && max_id > 0 ? max_id : undefined,
      }),
    }),
  markAllDialogsRead: (
    id: string,
    payload: { scope?: 'all' | 'private' | 'group' | 'channel' | 'bot'; limit?: number } = {},
  ) =>
    request<{
      ok: boolean
      scope: string
      total_unread_found: number
      marked_count: number
      failed_count: number
      marked_dialog_ids: number[]
      message: string
    }>(`/api/accounts/${encodeURIComponent(id)}/dialogs/read-all`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  performDialogAction: (
    id: string,
    payload: {
      dialog_id: number
      access_hash?: string | null
      action:
        | 'archive'
        | 'unarchive'
        | 'mute'
        | 'unmute'
        | 'pin'
        | 'unpin'
        | 'mark_unread'
        | 'mark_read'
        | 'clear_mentions_reactions'
        | 'block'
        | 'unblock'
        | 'ttl_off'
        | 'ttl_1d'
        | 'ttl_7d'
        | 'ttl_30d'
      dialog_title?: string
      max_id?: number
    },
  ) =>
    request<{ ok: boolean; action: string; label: string }>(
      `/api/accounts/${encodeURIComponent(id)}/dialogs/action`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  resolveAccountDialog: (id: string, username: string) =>
    request<{ dialog: DialogSummary }>(`/api/accounts/${encodeURIComponent(id)}/dialogs/resolve`, {
      method: 'POST',
      body: JSON.stringify({ username }),
    }),
  deleteAccountMessage: (
    id: string,
    msgId: number,
    dialogId: number,
    accessHash?: string | null,
  ) => {
    const qs = new URLSearchParams()
    qs.set('dialog_id', String(dialogId))
    if (accessHash) qs.set('access_hash', accessHash)
    return request<{ deleted: number }>(`/api/accounts/${encodeURIComponent(id)}/messages/${msgId}?${qs.toString()}`, {
      method: 'DELETE',
    })
  },
  sendAccountReply: (
    id: string,
    payload: {
      dialog_id: number
      access_hash?: string | null
      text: string
      reply_to_id?: number | null
      dialog_title?: string
      schedule_date?: number | null
      silent?: boolean
      no_webpage?: boolean
      parse_mode?: 'plain' | 'markdown' | 'html'
    },
  ) =>
    request<{
      message: ChatMessageItem
      scheduled?: boolean
      schedule_date?: number | null
      auto_claimed?: DialogNoteRecord | null
      crm_advanced?: boolean
    }>(`/api/accounts/${encodeURIComponent(id)}/messages/send`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  sendAccountMedia: (id: string, form: FormData) =>
    request<{
      message: ChatMessageItem
      scheduled?: boolean
      schedule_date?: number | null
      auto_claimed?: DialogNoteRecord | null
      crm_advanced?: boolean
    }>(`/api/accounts/${encodeURIComponent(id)}/messages/send-media`, {
      method: 'POST',
      body: form,
    }),
  listScheduledMessages: (id: string, dialogId: number, accessHash?: string | null) => {
    const qs = new URLSearchParams({ dialog_id: String(dialogId) })
    if (accessHash) qs.set('access_hash', accessHash)
    return request<{ messages: ScheduledMessageItem[] }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/scheduled?${qs.toString()}`,
    )
  },
  deleteScheduledMessage: (
    id: string,
    msgId: number,
    dialogId: number,
    accessHash?: string | null,
  ) => {
    const qs = new URLSearchParams({ dialog_id: String(dialogId) })
    if (accessHash) qs.set('access_hash', accessHash)
    return request<{ deleted: number }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/scheduled/${msgId}?${qs.toString()}`,
      { method: 'DELETE' },
    )
  },
  sendScheduledMessageNow: (
    id: string,
    msgId: number,
    dialogId: number,
    accessHash?: string | null,
  ) => {
    const qs = new URLSearchParams({ dialog_id: String(dialogId) })
    if (accessHash) qs.set('access_hash', accessHash)
    return request<{ sent: number }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/scheduled/${msgId}/send?${qs.toString()}`,
      { method: 'POST' },
    )
  },
  sendChatPoll: (
    id: string,
    payload: {
      dialog_id: number
      access_hash?: string | null
      poll: BroadcastPollConfig
      is_broadcast?: boolean
      silent?: boolean
      schedule_date?: number | null
      dialog_title?: string
    },
  ) =>
    request<{ ok: boolean; msg_id: number; scheduled: boolean }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/send-poll`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  votePollMessage: (
    id: string,
    payload: {
      dialog_id: number
      access_hash?: string | null
      msg_id: number
      options: string[]
    },
  ) =>
    request<{ ok: boolean; poll?: import('./types').MessagePollInfo | null }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/vote`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  getPostComments: (
    id: string,
    params: { dialog_id: number; msg_id: number; access_hash?: string | null; limit?: number },
  ) => {
    const qs = new URLSearchParams()
    qs.set('dialog_id', String(params.dialog_id))
    qs.set('msg_id', String(params.msg_id))
    if (params.access_hash) qs.set('access_hash', params.access_hash)
    if (params.limit) qs.set('limit', String(params.limit))
    return request<{ ok: boolean; thread: import('./types').PostCommentsThread }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/comments?${qs.toString()}`,
    )
  },
  sendPostComment: (
    id: string,
    payload: {
      dialog_id: number
      access_hash?: string | null
      msg_id: number
      text: string
      reply_to_comment_id?: number | null
    },
  ) =>
    request<{ ok: boolean; comment: import('./types').PostCommentItem }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/comments`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  buildMessageMediaUrl: (
    id: string,
    msgId: number,
    dialogId: number,
    accessHash?: string | null,
    download = false,
  ) => {
    const qs = new URLSearchParams()
    qs.set('dialog_id', String(dialogId))
    if (accessHash) {
      qs.set('access_hash', accessHash)
    }
    if (download) qs.set('download', '1')
    return `/api/accounts/${encodeURIComponent(id)}/messages/${msgId}/media?${qs.toString()}`
  },
  buildExportMessagesUrl: (
    id: string,
    params: {
      dialog_id: number
      access_hash?: string | null
      format: 'txt' | 'md' | 'csv' | 'json'
      limit?: number
      q?: string
      media_filter?: string
      date_from?: number | null
      date_to?: number | null
      title?: string
    },
  ) => {
    const qs = new URLSearchParams()
    qs.set('dialog_id', String(params.dialog_id))
    qs.set('format', params.format)
    if (params.access_hash) {
      qs.set('access_hash', params.access_hash)
    }
    if (params.limit) qs.set('limit', String(params.limit))
    if (params.q?.trim()) qs.set('q', params.q.trim())
    if (params.media_filter && params.media_filter !== 'all') {
      qs.set('media_filter', params.media_filter)
    }
    if (params.date_from) qs.set('date_from', String(params.date_from))
    if (params.date_to) qs.set('date_to', String(params.date_to))
    if (params.title) qs.set('title', params.title)
    return `/api/accounts/${encodeURIComponent(id)}/messages/export?${qs.toString()}`
  },
  getAccountDialogMediaCounts: (id: string, dialogId: number, accessHash?: string | null) => {
    const qs = new URLSearchParams()
    qs.set('dialog_id', String(dialogId))
    if (accessHash) qs.set('access_hash', accessHash)
    return request<{ ok: boolean; counts: DialogMediaCounts }>(
      `/api/accounts/${encodeURIComponent(id)}/messages/media-counts?${qs.toString()}`,
    )
  },

  // Profile
  uploadAvatar: (form: FormData) =>
    request<{ path: string; preview_data_url: string; size: number }>('/api/profile/avatar', {
      method: 'POST',
      body: form,
    }),
  generateUsernames: (account_ids: string[], rule: { prefix: string; length: number; suffix_mode: string }) =>
    request<{ candidates: Record<string, string> }>('/api/profile/usernames/generate', {
      method: 'POST',
      body: JSON.stringify({ account_ids, rule }),
    }),
  checkUsernames: (
    account_ids: string[],
    candidates: Record<string, string>,
    rule: { prefix: string; length: number; suffix_mode: string } | null,
  ) =>
    request<TaskRecord>('/api/profile/usernames/check', {
      method: 'POST',
      body: JSON.stringify({ account_ids, candidates, rule }),
    }),
  generateAiPersonas: (payload: {
    style?: string
    language?: string
    count?: number
    instruction?: string
  }) =>
    request<{
      count: number
      personas: { first_name: string; last_name: string; about: string }[]
      name_lines: string[]
      about_lines: string[]
    }>('/api/profile/ai-personas', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  applyProfile: (account_ids: string[], plan: Record<string, any>, interval?: number, name?: string) =>
    request<TaskRecord>('/api/profile/apply', {
      method: 'POST',
      body: JSON.stringify({ account_ids, plan, interval, name }),
    }),

  // Groups
  listGroupDirectory: () =>
    request<{
      entries: GroupDirectoryEntry[]
      summary: {
        total_groups: number
        postable_groups: number
        overlapping_groups: number
        low_health_groups: number
        tagged_groups: number
        write_blocked_groups?: number
      }
    }>('/api/groups/directory'),
  clearGroupWriteBlocks: (group_id: number, account_id?: string) =>
    request<{ ok: boolean; group_id: number; account_id: string; cleared: number }>(
      '/api/groups/directory/write-blocks',
      {
        method: 'DELETE',
        body: JSON.stringify({ group_id, account_id: account_id || '' }),
      },
    ),
  saveGroupMeta: (groupId: number, payload: { tags: string[]; note: string }) =>
    request<{ group_id: number; tags: string[]; note: string; updated_at: string }>(
      `/api/groups/directory/${groupId}/meta`,
      { method: 'PUT', body: JSON.stringify(payload) },
    ),
  batchUpdateGroupTags: (payload: {
    group_ids: number[]
    mode: 'add' | 'set' | 'remove'
    tags: string[]
  }) =>
    request<{ updated: number }>('/api/groups/directory/batch-tags', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchGroupSecurity: (payload: {
    targets: {
      account_id: string
      group_id: number
      access_hash?: string | null
      title?: string
    }[]
    setting:
      | 'noforwards'
      | 'participants_hidden'
      | 'antispam'
      | 'hidden_prehistory'
      | 'forum'
      | 'signatures'
      | 'join_to_send'
      | 'join_request'
      | 'slowmode'
    enabled?: boolean
    slowmode_seconds?: number
  }) =>
    request<{
      ok: boolean
      setting: string
      label: string
      total: number
      succeeded: number
      failed: number
      results: { group_id: number; title: string; ok: boolean; message: string }[]
    }>('/api/groups/directory/batch-security', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  manageGroupTag: (payload: { action: 'rename' | 'delete'; from_tag: string; to_tag?: string }) =>
    request<{
      action: string
      from_tag: string
      to_tag: string
      updated_groups: number
    }>('/api/groups/directory/tags/manage', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  parseLinks: (text: string) =>
    request<{ targets: any[]; formatted: string; count: number; folder_count: number }>(
      '/api/groups/parse',
      { method: 'POST', body: JSON.stringify({ text }) },
    ),
  precheckGroupLinks: (account_id: string, text: string) =>
    request<LinkPrecheckResponse>('/api/groups/precheck', {
      method: 'POST',
      body: JSON.stringify({ account_id, text }),
    }),
  syncFromMaster: (account_id: string, include_channels: boolean) =>
    request<{ master_account_id: string; syncable_count: number; skipped_no_link: number; formatted: string }>(
      `/api/groups/sync/${encodeURIComponent(account_id)}?include_channels=${include_channels}`,
    ),
  startJoinTask: (payload: {
    name?: string
    account_ids: string[]
    text: string
    group_interval?: number
    group_interval_max?: number | null
    account_interval?: number
    concurrency?: number
    daily_limit_per_account?: number
    shuffle_targets?: boolean
    auto_mute_archive?: boolean
  }) =>
    request<TaskRecord>('/api/groups/join', { method: 'POST', body: JSON.stringify(payload) }),
  startInviteTask: (payload: {
    name?: string
    account_ids: string[]
    group_link?: string
    group_links?: string[]
    targets: string[]
    interval?: number
    interval_max?: number | null
    daily_limit_per_account?: number
    standby_tag?: string
    cleanup_imported_contacts?: boolean
    fallback_dm_text?: string
  }) =>
    request<TaskRecord>('/api/groups/invite', { method: 'POST', body: JSON.stringify(payload) }),
  precheckInviteTargets: (payload: { targets: string[] }) =>
    request<InviteTargetsPrecheckResult>('/api/growth/invite/precheck', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  precheckPhoneResolve: (payload: { phones: string[]; default_country_code?: string }) =>
    request<PhoneResolvePrecheckResult>('/api/growth/phone-resolve/precheck', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  startPhoneResolveTask: (payload: {
    name?: string
    account_ids: string[]
    phones: string[]
    default_country_code?: string
    batch_size?: number
    interval?: number
    interval_max?: number | null
    daily_limit_per_account?: number
    lookup_mode?: 'import_contacts' | 'resolve_phone'
    cleanup_contacts?: boolean
    reset_saved_contacts?: boolean
    auto_save_leads?: boolean
    lead_tag?: string
    standby_tag?: string
  }) =>
    request<TaskRecord>('/api/growth/phone-resolve', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  getPhoneResolveResults: (taskId: string) =>
    request<PhoneResolveResultsResponse>(
      `/api/growth/phone-resolve/${encodeURIComponent(taskId)}/results`,
    ),
  searchPhoneResolveDirectory: (q = '', filter = 'all') => {
    const qs = new URLSearchParams()
    if (q.trim()) qs.set('q', q.trim())
    if (filter && filter !== 'all') qs.set('filter', filter)
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<PhoneResolveResultsResponse>(`/api/growth/phone-resolve/search${suffix}`)
  },
  exportPhoneResolveUrl: (
    taskId: string,
    format: 'csv' | 'uids' = 'csv',
    filter = 'all',
    q = '',
  ) => {
    const qs = new URLSearchParams({ format, filter })
    if (q.trim()) qs.set('q', q.trim())
    return `/api/growth/phone-resolve/${encodeURIComponent(taskId)}/export?${qs.toString()}`
  },
  savePhoneResolveToLeads: (
    taskId: string,
    payload: { tag?: string; phones?: string[] },
  ) =>
    request<{ ok: boolean; saved: number; tag: string }>(
      `/api/growth/phone-resolve/${encodeURIComponent(taskId)}/save-leads`,
      { method: 'POST', body: JSON.stringify(payload) },
    ),
  startLeaveTask: (payload: {
    name?: string
    targets: BroadcastTarget[]
    interval?: number
    interval_max?: number | null
    force_leave_bound?: boolean
  }) =>
    request<TaskRecord>('/api/groups/leave', { method: 'POST', body: JSON.stringify(payload) }),
  startEngageTask: (payload: {
    name?: string
    account_ids: string[]
    post_link: string
    post_links?: string[]
    increment_view?: boolean
    send_reaction?: boolean
    reaction_emojis?: string[]
    reaction_probability?: number
    vote_option_index?: number | null
    enable_comment?: boolean
    comment_texts?: string[]
    interval?: number
    interval_max?: number | null
  }) =>
    request<TaskRecord>('/api/accounts/engage', { method: 'POST', body: JSON.stringify(payload) }),
  startSpamAppealTask: (payload: {
    account_ids: string[]
    appeal_text?: string
    interval?: number
  }) =>
    request<TaskRecord>('/api/accounts/appeal-restriction', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  startCleanDialogsTask: (payload: {
    account_ids: string[]
    scope: 'deleted_users' | 'bots_only' | 'private_all'
    revoke?: boolean
    max_per_account?: number
  }) =>
    request<TaskRecord>('/api/accounts/clean-dialogs', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  // Broadcast & Channel Relay
  uploadBroadcastImage: (form: FormData) =>
    request<{ path: string; preview_data_url: string; size: number }>('/api/broadcast/image', {
      method: 'POST',
      body: form,
    }),
  uploadBroadcastMedia: (form: FormData) =>
    request<{ path: string; filename: string; size: number; is_video: boolean }>(
      '/api/broadcast/media',
      {
        method: 'POST',
        body: form,
      },
    ),
  listRelayPresets: () => request<RelayPreset[]>('/api/relay/presets'),
  saveRelayPreset: (payload: {
    id?: string
    name: string
    sources: BroadcastTarget[]
    targets: BroadcastTarget[]
    poll_interval_secs?: number
    send_interval?: number
    send_interval_max?: number | null
    include_keywords?: string[]
    exclude_keywords?: string[]
    replacements?: TextReplacementRule[]
    strip_links?: boolean
    prepend_header?: string
    append_footer?: string
    drop_author?: boolean
    ai_rewrite?: boolean
    ai_prompt?: string
    no_webpage?: boolean
    silent?: boolean
    active_start?: string | null
    active_end?: string | null
    standby_tag?: string
    backfill_count?: number
    skip_forwarded?: boolean
    skip_media_only?: boolean
    require_media?: boolean
    dedup_window_mins?: number
    min_text_len?: number
    publish_bot_id?: string
    publish_bot_targets?: string[]
    publish_bot_buttons?: BotInlineButton[][]
    publish_bot_protect_content?: boolean
    publish_bot_pin_after_send?: boolean
    publish_bot_auto_delete_after_mins?: number
  }) => request<RelayPreset>('/api/relay/presets', { method: 'POST', body: JSON.stringify(payload) }),
  deleteRelayPreset: (id: string) =>
    request<{ ok: boolean }>(`/api/relay/presets/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  createRelayTask: (payload: {
    name?: string
    sources: BroadcastTarget[]
    targets: BroadcastTarget[]
    poll_interval_secs?: number
    send_interval?: number
    send_interval_max?: number | null
    include_keywords?: string[]
    exclude_keywords?: string[]
    replacements?: TextReplacementRule[]
    strip_links?: boolean
    prepend_header?: string
    append_footer?: string
    drop_author?: boolean
    ai_rewrite?: boolean
    ai_prompt?: string
    no_webpage?: boolean
    silent?: boolean
    active_start?: string | null
    active_end?: string | null
    standby_tag?: string
    backfill_count?: number
    skip_forwarded?: boolean
    skip_media_only?: boolean
    require_media?: boolean
    dedup_window_mins?: number
    min_text_len?: number
    publish_bot_id?: string
    publish_bot_targets?: string[]
    publish_bot_buttons?: BotInlineButton[][]
    publish_bot_protect_content?: boolean
    publish_bot_pin_after_send?: boolean
    publish_bot_auto_delete_after_mins?: number
  }) =>
    request<TaskRecord>('/api/relay/tasks', { method: 'POST', body: JSON.stringify(payload) }),
  previewRelayPipeline: (payload: {
    sample_text: string
    source_title?: string
    include_keywords?: string[]
    exclude_keywords?: string[]
    replacements?: TextReplacementRule[]
    strip_links?: boolean
    prepend_header?: string
    append_footer?: string
    ai_rewrite?: boolean
    ai_prompt?: string
    skip_forwarded?: boolean
    skip_media_only?: boolean
    require_media?: boolean
    min_text_len?: number
    sample_is_forwarded?: boolean
    sample_has_media?: boolean
  }) =>
    request<{
      passed: boolean
      modified: boolean
      output_text: string
      utf16_len: number
      max_utf16_len: number
      truncated: boolean
      ai_used: boolean
      ai_error: string | null
      reason: string
    }>('/api/relay/preview', { method: 'POST', body: JSON.stringify(payload) }),
  testSendBroadcast: (payload: {
    account_id: string
    content: BroadcastContent
    sample_group_title?: string
    sample_name?: string
    sample_username?: string
  }) =>
    request<{
      ok: boolean
      account_label: string
      rendered_preview: string
      message: string
    }>('/api/broadcast/test-send', { method: 'POST', body: JSON.stringify(payload) }),
  createBroadcastTask: (payload: {
    name?: string
    targets: BroadcastTarget[]
    content: BroadcastContent
    interval?: number
    interval_max?: number | null
    rounds?: number
    round_interval?: number
    auto_leave: boolean
    concurrency?: number
    active_start?: string | null
    active_end?: string | null
    slowmode_skip_secs?: number
    shuffle_targets?: boolean
    alt_texts?: string[]
    delete_previous?: boolean
    dedup_group_across_accounts?: boolean
    auto_delete_after_secs?: number
    daily_limit_per_account?: number
    standby_tag?: string
    pin_after_send?: boolean
    pin_silent?: boolean
  }) =>
    request<TaskRecord>('/api/broadcast/tasks', { method: 'POST', body: JSON.stringify(payload) }),

  // Direct, Lead Scraping & Auto-Reply
  testDirectKeywords: (payload: {
    sample_text: string
    keywords: string[]
    exclude_keywords: string[]
    match_mode: 'contains' | 'regex'
  }) =>
    request<{
      valid: boolean
      error: string | null
      matched: boolean
      matched_keyword: string
      blocked_by_exclude: string
    }>('/api/direct/keyword-test', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  createDirectTask: (payload: {
    mode: 'batch' | 'watch' | 'keyword' | 'list'
    name: string
    reader_account_id: string
    sender_account_id: string
    sender_account_ids?: string[]
    daily_limit_per_account?: number
    group_id: number
    group_title: string
    extra_groups?: { group_id: number; group_title: string }[]
    custom_targets?: string[]
    content: BroadcastContent
    interval: number
    interval_max?: number | null
    history_scope?: string
    keywords?: string[]
    exclude_keywords?: string[]
    match_mode?: 'contains' | 'regex'
    consent_confirmed: boolean
    use_dedup_ledger?: boolean
    active_start?: string | null
    active_end?: string | null
    alt_texts?: string[]
    save_to_lead_pool?: boolean
    lead_tag?: string
    capture_only?: boolean
    simulate_typing?: boolean
    followup_mode?: boolean
    followup_include_replied?: boolean
    standby_tag?: string
  }) =>
    request<TaskRecord>('/api/direct/tasks', { method: 'POST', body: JSON.stringify(payload) }),
  scrapeLeads: (payload: {
    account_id: string
    group_id?: number
    group_ids?: number[]
    source: 'members' | 'active_senders'
    limit: number
    require_username: boolean
    exclude_bots: boolean
    exclude_admins: boolean
    exclude_dedup: boolean
    activity_filter?: 'all' | 'online_or_recently' | 'within_week' | 'within_month'
    premium_only?: boolean
    save_to_pool?: boolean
    pool_tag?: string
  }) =>
    request<{
      group_id: number
      group_title: string
      groups_scraped?: number
      group_errors?: string[]
      saved_to_pool?: number
      leads: ScrapedLead[]
      stats: ScrapeStats
    }>('/api/direct/scrape', { method: 'POST', body: JSON.stringify(payload) }),
  listLeadPool: (params?: {
    tag?: string
    status?: string
    q?: string
    limit?: number
    exclude_dedup?: boolean
    silent_hours?: number
    max_followups?: number
    premium_only?: boolean
    require_username?: boolean
  }) => {
    const qs = new URLSearchParams()
    if (params?.tag?.trim()) qs.set('tag', params.tag.trim())
    if (params?.status?.trim() && params.status !== 'all') qs.set('status', params.status.trim())
    if (params?.q?.trim()) qs.set('q', params.q.trim())
    if (params?.limit) qs.set('limit', String(params.limit))
    if (params?.exclude_dedup) qs.set('exclude_dedup', 'true')
    if (params?.silent_hours && params.silent_hours > 0) {
      qs.set('silent_hours', String(params.silent_hours))
    }
    if (params?.max_followups !== undefined && params.max_followups >= 0) {
      qs.set('max_followups', String(params.max_followups))
    }
    if (params?.premium_only) qs.set('premium_only', 'true')
    if (params?.require_username) qs.set('require_username', 'true')
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      entries: LeadPoolEntry[]
      total: number
      funnel: LeadFunnelStats
      tag_counts?: { tag: string; count: number }[]
    }>(`/api/direct/leads${suffix}`)
  },
  manageLeadTag: (payload: {
    action: 'rename' | 'delete'
    from_tag: string
    to_tag?: string
    sync_references?: boolean
  }) =>
    request<{
      action: string
      from_tag: string
      to_tag: string
      updated_leads: number
      updated_rules: number
      updated_schedules: number
      updated_roles?: number
      remaining_rule_refs: number
      remaining_schedule_refs: number
      remaining_role_refs?: number
      tag_counts: { tag: string; count: number }[]
    }>('/api/direct/leads/tags/manage', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  saveLeadPool: (leads: ScrapedLead[], tag = '') =>
    request<{ saved: number; total: number; funnel?: LeadFunnelStats }>('/api/direct/leads', {
      method: 'POST',
      body: JSON.stringify({ leads, tag }),
    }),
  importLeadPool: (payload: {
    text: string
    account_id?: string
    tag?: string
    note?: string
    status?: LeadCrmStatus
  }) =>
    request<{
      imported: number
      direct_ids: number
      resolved_usernames: number
      failed_usernames: string[]
      total: number
      funnel?: LeadFunnelStats
    }>('/api/direct/leads/import', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  updateLeadPoolItem: (
    user_id: number,
    payload: { status?: LeadCrmStatus; tag?: string; note?: string },
  ) =>
    request<{ ok: boolean; funnel: LeadFunnelStats }>(`/api/direct/leads/${user_id}`, {
      method: 'PATCH',
      body: JSON.stringify(payload),
    }),
  batchUpdateLeadPool: (payload: {
    user_ids: number[]
    status?: LeadCrmStatus | ''
    tag?: string
    note?: string
    note_mode?: 'append' | 'replace'
  }) =>
    request<{ updated: number; funnel: LeadFunnelStats }>('/api/direct/leads/batch', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  deleteLeadPool: (user_ids: number[]) =>
    request<{ removed: number; total: number }>('/api/direct/leads/delete', {
      method: 'POST',
      body: JSON.stringify({ user_ids }),
    }),
  runLeadPoolHygiene: (payload: {
    dry_run: boolean
    merge_duplicates?: boolean
    sync_blacklisted?: boolean
    archive_exhausted?: boolean
    exhausted_min_followups?: number
    exhausted_stale_days?: number
  }) =>
    request<{
      ok: boolean
      dry_run: boolean
      total_scanned: number
      duplicate_groups_count: number
      duplicate_extra_rows: number
      duplicate_samples: {
        username: string
        winner_id: number
        winner_status: string
        loser_ids: number[]
        count: number
      }[]
      blacklisted_unsynced_count: number
      exhausted_cold_count: number
      exhausted_min_followups: number
      exhausted_stale_days: number
      merged_rows: number
      synced_blacklisted: number
      archived_exhausted: number
      total_after: number
    }>('/api/direct/leads/hygiene', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  clearLeadPool: () => request<{ cleared: number }>('/api/direct/leads', { method: 'DELETE' }),
  buildLeadPoolExportUrl: (params?: {
    tag?: string
    status?: string
    q?: string
    exclude_dedup?: boolean
    silent_hours?: number
    max_followups?: number
    premium_only?: boolean
    require_username?: boolean
  }) => {
    const qs = new URLSearchParams()
    if (params?.tag?.trim()) qs.set('tag', params.tag.trim())
    if (params?.status?.trim() && params.status !== 'all') qs.set('status', params.status.trim())
    if (params?.q?.trim()) qs.set('q', params.q.trim())
    if (params?.exclude_dedup) qs.set('exclude_dedup', 'true')
    if (params?.silent_hours && params.silent_hours > 0) qs.set('silent_hours', String(params.silent_hours))
    if (params?.max_followups !== undefined && params.max_followups >= 0) {
      qs.set('max_followups', String(params.max_followups))
    }
    if (params?.premium_only) qs.set('premium_only', 'true')
    if (params?.require_username) qs.set('require_username', 'true')
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return `/api/direct/leads/export${suffix}`
  },
  listAutoReplyRules: () => request<AutoReplyRule[]>('/api/auto-reply/rules'),
  saveAutoReplyRule: (payload: {
    id?: string
    name: string
    enabled: boolean
    priority: number
    match_mode: 'contains' | 'regex' | 'any'
    keywords: string[]
    exclude_keywords: string[]
    reply_text: string
    parse_mode?: 'plain' | 'markdown' | 'html'
    image_path?: string | null
    file_path?: string | null
    no_webpage?: boolean
    notify_on_hit: boolean
    cooldown_minutes: number
    ai_enabled?: boolean
    ai_prompt?: string
    auto_lead_tag?: string
    auto_lead_status?: string
    auto_assign_to?: string
    scene?: 'all' | 'dm' | 'group'
    account_tags?: string[]
    kb_categories?: string[]
  }) =>
    request<AutoReplyRule>('/api/auto-reply/rules', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  toggleAutoReplyRule: (id: string, enabled: boolean) =>
    request<AutoReplyRule>(`/api/auto-reply/rules/${encodeURIComponent(id)}/toggle`, {
      method: 'PATCH',
      body: JSON.stringify({ enabled }),
    }),
  batchToggleAutoReplyRules: (enabled: boolean, ids: string[] = []) =>
    request<{ ok: boolean; enabled: boolean; updated: number; skipped: number }>(
      '/api/auto-reply/rules/batch-toggle',
      {
        method: 'POST',
        body: JSON.stringify({ enabled, ids }),
      },
    ),
  deleteAutoReplyRule: (id: string) =>
    request<{ ok: boolean }>(`/api/auto-reply/rules/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  batchDeleteAutoReplyRules: (ids: string[]) =>
    request<{ ok: boolean; deleted: number }>('/api/auto-reply/rules/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ ids }),
    }),
  resetAutoReplyRuleStats: (rule_id?: string) =>
    request<{ ok: boolean; cleared: number }>('/api/auto-reply/rules/reset-stats', {
      method: 'POST',
      body: JSON.stringify({ rule_id: rule_id || null }),
    }),
  testAutoReplyRules: (payload: {
    text: string
    scene?: 'dm' | 'group'
    sender_name?: string
    group_title?: string
    rule_ids?: string[]
    account_tags?: string[]
  }) =>
    request<{
      matched: boolean
      scene: 'dm' | 'group'
      checked_rules: number
      skipped_any_in_group: boolean
      skipped_by_scope?: number
      rule: AutoReplyRule | null
      matched_keyword: string
      rendered_preview: string
      kb_titles: string[]
      crm_actions: string[]
    }>('/api/auto-reply/rules/test', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  startAutoReplyTask: (payload: {
    name?: string
    account_ids: string[]
    rule_ids?: string[]
    poll_interval_secs?: number
    reply_delay_secs?: number
    reply_delay_max?: number | null
    skip_bots?: boolean
    auto_save_lead?: boolean
    lead_tag?: string
    active_start?: string | null
    active_end?: string | null
    simulate_typing?: boolean
    standby_tag?: string
    group_targets?: BroadcastTarget[]
    off_hours_reply_text?: string
    off_hours_cooldown_mins?: number
  }) =>
    request<TaskRecord>('/api/auto-reply/tasks', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  dedupStats: () => request<{ sent: number; pending: number; total: number }>('/api/direct/dedup'),
  dedupClear: () => request<{ cleared: number }>('/api/direct/dedup', { method: 'DELETE' }),
  dedupList: (q?: string, limit = 200, status?: string) => {
    const qs = new URLSearchParams()
    if (q?.trim()) qs.set('q', q.trim())
    if (status?.trim() && status !== 'all') qs.set('status', status.trim())
    qs.set('limit', String(limit))
    return request<{ entries: DedupEntry[]; sent: number; pending: number; total: number }>(
      `/api/direct/dedup/list?${qs.toString()}`,
    )
  },
  dedupAddBlacklist: (user_ids_text: string, account_id?: string) =>
    request<{
      added: number
      crm_ignored?: number
      resolved_usernames?: number
      failed_usernames?: string[]
    }>('/api/direct/dedup/blacklist', {
        method: 'POST',
        body: JSON.stringify({ user_ids_text, account_id }),
      },
    ),
  dedupRemove: (user_id: number) =>
    request<{ removed: boolean }>(`/api/direct/dedup/${user_id}`, { method: 'DELETE' }),
  dedupBatchRemove: (user_ids: number[]) =>
    request<{ removed: number }>('/api/direct/dedup/batch-remove', {
      method: 'POST',
      body: JSON.stringify({ user_ids }),
    }),
  // Multi-Bot Management Matrix
  listBots: () =>
    request<{
      bots: ManagedBotView[]
      summary: { total: number; online: number; polling: number; total_subscribers: number }
    }>('/api/bots'),
  createBot: (payload: {
    token: string
    remark?: string
    tags?: string[]
    polling_enabled?: boolean
  }) =>
    request<{ ok: boolean; bot: ManagedBotView }>('/api/bots', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchImportBots: (payload: {
    raw_text: string
    default_tags?: string[]
    polling_enabled?: boolean
  }) =>
    request<{
      ok: boolean
      added_count: number
      skipped_count: number
      failed_count: number
      added: ManagedBotView[]
      errors: { token_masked: string; error: string }[]
    }>('/api/bots/import', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  syncAllBots: () =>
    request<{ ok: boolean; ok_count: number; fail_count: number }>('/api/bots/sync-all', {
      method: 'POST',
    }),
  updateBot: (
    id: string,
    payload: {
      token?: string
      remark?: string
      tags?: string[]
      auto_replies?: BotAutoReplyRule[]
      ai_fallback_enabled?: boolean
      ai_prompt?: string
      kb_categories?: string[]
      auto_approve_join_requests?: boolean
      join_request_welcome_text?: string
      join_request_welcome_photo_url?: string
      join_request_welcome_buttons?: BotInlineButton[][]
      join_request_auto_crm?: boolean
      group_welcome_enabled?: boolean
      group_welcome_text?: string
      group_welcome_photo_url?: string
      group_welcome_buttons?: BotInlineButton[][]
      group_welcome_auto_delete_mins?: number
      group_delete_service_messages?: boolean
      inline_articles?: BotInlineArticle[]
      group_antispam_enabled?: boolean
      group_antispam_block_links?: boolean
      group_antispam_whitelist_domains?: string[]
      group_antispam_block_forwards?: boolean
      group_antispam_keywords?: string[]
      group_antispam_action?: string
      group_antispam_warn_text?: string
      group_antispam_warn_auto_delete_mins?: number
      group_antiflood_max_msgs?: number
      group_captcha_enabled?: boolean
      group_captcha_timeout_mins?: number
      group_captcha_prompt?: string
      force_sub_enabled?: boolean
      force_sub_chat_id?: string
      force_sub_invite_url?: string
      force_sub_prompt?: string
      stars_fulfillment_text?: string
      stars_fulfillment_buttons?: BotInlineButton[][]
      stars_auto_crm?: boolean
      admin_forward_chat_id?: string
      admin_forward_mode?: 'off' | 'unmatched' | 'all'
      persistent_keyboard?: string[][]
      persistent_keyboard_placeholder?: string
      channel_auto_buttons_enabled?: boolean
      channel_auto_buttons?: BotInlineButton[][]
      channel_auto_react_emoji?: string
      duty_active_start?: string
      duty_active_end?: string
      off_hours_reply_text?: string
      off_hours_cooldown_mins?: number
    },
  ) =>
    request<{ ok: boolean; bot: ManagedBotView }>(`/api/bots/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(payload),
    }),
  deleteBot: (id: string) =>
    request<{
      ok: boolean
      id: string
      cleaned_relay_presets?: number
      updated_schedules?: number
      paused_schedules?: number
    }>(`/api/bots/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    }),
  syncBot: (id: string) =>
    request<{ ok: boolean; bot: ManagedBotView }>(`/api/bots/${encodeURIComponent(id)}/sync`, {
      method: 'POST',
    }),
  getBotProfile: (id: string, language_code = '') => {
    const qs = language_code ? `?language_code=${encodeURIComponent(language_code)}` : ''
    return request<{
      ok: boolean
      language_code: string
      name: string
      short_description: string
      description: string
    }>(`/api/bots/${encodeURIComponent(id)}/profile${qs}`)
  },
  updateBotProfile: (
    id: string,
    payload: {
      name?: string
      short_description?: string
      description?: string
      language_code?: string
    },
  ) =>
    request<{ ok: boolean; language_code?: string; updated: string[]; bot: ManagedBotView; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/profile`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  getBotCommands: (id: string, scope: BotCommandScope = 'default', language_code = '') => {
    const qs = new URLSearchParams({ scope })
    if (language_code) qs.set('language_code', language_code)
    return request<{ ok: boolean; scope: BotCommandScope; language_code?: string; commands: BotCommandItem[] }>(
      `/api/bots/${encodeURIComponent(id)}/commands?${qs.toString()}`,
    )
  },
  setBotCommands: (
    id: string,
    commands: BotCommandItem[],
    scope: BotCommandScope = 'default',
    language_code = '',
  ) =>
    request<{
      ok: boolean
      scope?: BotCommandScope
      language_code?: string
      count: number
      commands?: BotCommandItem[]
      bot: ManagedBotView
      message: string
    }>(
      `/api/bots/${encodeURIComponent(id)}/commands`,
      {
        method: 'PUT',
        body: JSON.stringify({
          commands,
          scope,
          language_code: language_code || undefined,
        }),
      },
    ),
  setBotWebhook: (
    id: string,
    payload: {
      url: string
      secret_token?: string
      max_connections?: number
      drop_pending_updates?: boolean
    },
  ) =>
    request<{ ok: boolean; bot: ManagedBotView; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/webhook`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  deleteBotWebhook: (id: string, dropPending = false) =>
    request<{ ok: boolean; bot: ManagedBotView; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/webhook?drop_pending_updates=${dropPending ? 'true' : 'false'}`,
      { method: 'DELETE' },
    ),
  testBotWebhook: (
    id: string,
    payload: { url?: string; secret_token?: string } = {},
  ) =>
    request<{ ok: boolean; probe: BotWebhookProbeResult }>(
      `/api/bots/${encodeURIComponent(id)}/webhook/test`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  toggleBotPolling: (id: string, enabled: boolean, dropWebhook = false) =>
    request<{ ok: boolean; bot: ManagedBotView; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/polling`,
      {
        method: 'POST',
        body: JSON.stringify({ enabled, drop_webhook: dropWebhook }),
      },
    ),
  sendBotMessage: (
    id: string,
    payload: {
      chat_id: string
      text: string
      parse_mode?: string
      photo_url?: string
      inline_buttons?: BotInlineButton[][]
      keyboard_mode?: 'none' | 'persistent' | 'remove'
      disable_web_page_preview?: boolean
      disable_notification?: boolean
      protect_content?: boolean
      pin_after_send?: boolean
      auto_delete_after_mins?: number
      reply_to_message_id?: number
      has_spoiler?: boolean
      message_effect_id?: string
      business_connection_id?: string
    },
  ) =>
    request<{ ok: boolean; message_id: number; pinned?: boolean; auto_delete_after_mins?: number }>(
      `/api/bots/${encodeURIComponent(id)}/send`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  broadcastBot: (
    id: string,
    payload: {
      scope?: 'all' | 'private' | 'groups'
      campaign_filter?: string
      tag_filter?: string
      chat_ids?: number[]
      text: string
      parse_mode?: string
      photo_url?: string
      inline_buttons?: BotInlineButton[][]
      keyboard_mode?: 'none' | 'persistent' | 'remove'
      disable_web_page_preview?: boolean
      disable_notification?: boolean
      protect_content?: boolean
      pin_after_send?: boolean
      auto_delete_after_mins?: number
      delay_ms?: number
      has_spoiler?: boolean
      message_effect_id?: string
    },
  ) =>
    request<{
      ok: boolean
      total: number
      sent: number
      failed: number
      blocked_newly: number
      failed_chat_ids?: number[]
      errors: string[]
    }>(`/api/bots/${encodeURIComponent(id)}/broadcast`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  listBotSubscribers: (id: string) =>
    request<{
      total: number
      active: number
      subscribers: BotSubscriberRecord[]
      campaigns?: BotCampaignStat[]
    }>(`/api/bots/${encodeURIComponent(id)}/subscribers`),
  batchUpdateBotTags: (payload: {
    bot_ids: string[]
    mode: 'add' | 'remove' | 'set'
    tags: string[]
  }) =>
    request<{ ok: boolean; updated: number; skipped: number }>('/api/bots/batch-tags', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  batchDeleteBots: (bot_ids: string[]) =>
    request<{
      ok: boolean
      deleted: number
      skipped: number
      cleaned_relay_presets?: number
      updated_schedules?: number
      paused_schedules?: number
    }>('/api/bots/batch-delete', {
      method: 'POST',
      body: JSON.stringify({ bot_ids }),
    }),
  batchConfigureBotWebhook: (payload: {
    bot_ids: string[]
    mode: 'self_hosted' | 'delete'
    base_url?: string
    max_connections?: number
    drop_pending_updates?: boolean
  }) =>
    request<{
      ok: boolean
      mode: string
      total: number
      succeeded: number
      failed: number
      results: { bot_id: string; bot_label: string; ok: boolean; webhook_url: string; message: string }[]
    }>('/api/bots/batch-webhook', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  addBotSubscriber: (id: string, chat_id: string) =>
    request<{ ok: boolean; subscriber: BotSubscriberRecord }>(
      `/api/bots/${encodeURIComponent(id)}/subscribers`,
      {
        method: 'POST',
        body: JSON.stringify({ chat_id }),
      },
    ),
  deleteBotSubscriber: (id: string, chatId: number) =>
    request<{ ok: boolean; removed: boolean; chat_id: number }>(
      `/api/bots/${encodeURIComponent(id)}/subscribers/${encodeURIComponent(String(chatId))}`,
      { method: 'DELETE' },
    ),
  updateBotSubscriberMeta: (
    id: string,
    chatId: number,
    payload: { tags?: string[]; note?: string },
  ) =>
    request<{ ok: boolean; subscriber: BotSubscriberRecord }>(
      `/api/bots/${encodeURIComponent(id)}/subscribers/${encodeURIComponent(String(chatId))}`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  batchUpdateBotSubscriberTags: (
    id: string,
    payload: { chat_ids: number[]; mode: 'add' | 'remove' | 'set'; tags: string[] },
  ) =>
    request<{ ok: boolean; updated: number }>(
      `/api/bots/${encodeURIComponent(id)}/subscribers/batch-tags`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  importBotSubscribers: (
    id: string,
    payload: { lines: string; default_tags?: string[]; default_campaign?: string },
  ) =>
    request<{
      ok: boolean
      imported: number
      added: number
      updated: number
      skipped: number
      total_subscribers: number
      errors: string[]
      message: string
    }>(`/api/bots/${encodeURIComponent(id)}/subscribers/import`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  auditBotGroups: (id: string) =>
    request<{
      ok: boolean
      total: number
      admin_ok: number
      non_admin: number
      removed_newly: number
      failed: number
      total_members: number
      items: {
        chat_id: number
        title: string
        username: string
        chat_type: string
        ok: boolean
        removed: boolean
        status_label: string
        member_count: number | null
        rights: BotChatRightsSnapshot | null
        error: string
      }[]
    }>(`/api/bots/${encodeURIComponent(id)}/groups/audit`, { method: 'POST' }),
  pruneBlockedBotSubscribers: (
    id: string,
    scope: 'all' | 'private' | 'groups' = 'all',
  ) =>
    request<{
      ok: boolean
      scope: string
      pruned_count: number
      remaining_count: number
      message: string
    }>(`/api/bots/${encodeURIComponent(id)}/subscribers/prune-blocked`, {
      method: 'POST',
      body: JSON.stringify({ scope }),
    }),
  sendBotMediaGroup: (
    id: string,
    payload: {
      mode: 'single' | 'broadcast'
      chat_id?: string
      scope?: 'all' | 'private' | 'groups'
      campaign_filter?: string
      tag_filter?: string
      chat_ids?: number[]
      photo_urls: string[]
      caption?: string
      parse_mode?: 'html' | 'markdown' | 'plain'
      disable_notification?: boolean
      protect_content?: boolean
      has_spoiler?: boolean
      auto_delete_after_mins?: number
      delay_ms?: number
    },
  ) =>
    request<{
      ok: boolean
      mode: 'single' | 'broadcast'
      photo_count: number
      message_id?: number
      message_ids?: number[]
      reused_file_ids?: boolean
      total?: number
      sent?: number
      failed?: number
      blocked_newly?: number
      failed_chat_ids?: number[]
      errors?: string[]
    }>(`/api/bots/${encodeURIComponent(id)}/send-media-group`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  relayBotMessage: (
    id: string,
    payload: {
      mode: 'single' | 'broadcast'
      chat_id?: string
      post_link?: string
      from_chat_id?: string
      message_id?: number
      drop_author: boolean
      inline_buttons?: BotInlineButton[][]
      scope?: 'all' | 'private' | 'groups'
      campaign_filter?: string
      tag_filter?: string
      chat_ids?: number[]
      disable_notification?: boolean
      protect_content?: boolean
      pin_after_send?: boolean
      auto_delete_after_mins?: number
      delay_ms?: number
    },
  ) =>
    request<{
      ok: boolean
      mode: 'single' | 'broadcast'
      from_chat_id: string
      source_message_id: number
      message_id?: number
      pinned?: boolean
      total?: number
      sent?: number
      failed?: number
      blocked_newly?: number
      failed_chat_ids?: number[]
      errors?: string[]
    }>(`/api/bots/${encodeURIComponent(id)}/relay-message`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  getBotAnalytics: (id: string) =>
    request<{ ok: boolean; analytics: BotAnalyticsSummary }>(
      `/api/bots/${encodeURIComponent(id)}/analytics`,
    ),
  getBotMatrixAnalytics: () =>
    request<{ ok: boolean; matrix: BotMatrixAnalyticsReport }>('/api/bots/analytics/matrix'),
  setAlertBot: (id: string, chat_id?: string) =>
    request<{ ok: boolean; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/set-alert-bot`,
      {
        method: 'POST',
        body: JSON.stringify({ chat_id: chat_id || undefined }),
      },
    ),
  batchToggleBotPolling: (payload: {
    enabled: boolean
    bot_ids?: string[]
    drop_webhook?: boolean
  }) =>
    request<{
      ok: boolean
      updated_count: number
      skipped_webhook: number
      errors: string[]
    }>('/api/bots/batch-polling', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  cloneBotConfig: (
    sourceId: string,
    payload: {
      target_bot_ids: string[]
      copy_auto_replies?: boolean
      copy_ai_config?: boolean
      copy_commands?: boolean
    },
  ) =>
    request<{ ok: boolean; cloned_count: number; warnings: string[]; message: string }>(
      `/api/bots/${encodeURIComponent(sourceId)}/clone-config`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  getBotMenuButton: (id: string) =>
    request<{ ok: boolean; menu_button: BotMenuButtonConfig }>(
      `/api/bots/${encodeURIComponent(id)}/menu-button`,
    ),
  setBotMenuButton: (id: string, payload: BotMenuButtonConfig) =>
    request<{ ok: boolean; menu_button: BotMenuButtonConfig; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/menu-button`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  getBotDefaultAdminRights: (id: string, forChannels = false) =>
    request<{ ok: boolean; rights: BotDefaultAdminRights }>(
      `/api/bots/${encodeURIComponent(id)}/default-admin-rights?for_channels=${forChannels ? 'true' : 'false'}`,
    ),
  setBotDefaultAdminRights: (id: string, payload: BotDefaultAdminRights) =>
    request<{ ok: boolean; rights: BotDefaultAdminRights; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/default-admin-rights`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  listBotEvents: (id: string) =>
    request<{ total: number; events: BotActivityEvent[] }>(
      `/api/bots/${encodeURIComponent(id)}/events`,
    ),
  clearBotEvents: (id: string) =>
    request<{ ok: boolean }>(`/api/bots/${encodeURIComponent(id)}/events`, {
      method: 'DELETE',
    }),
  listAllBotEvents: (params?: {
    kind?: string
    direction?: string
    q?: string
    limit?: number
  }) => {
    const sp = new URLSearchParams()
    if (params?.kind && params.kind !== 'all') sp.set('kind', params.kind)
    if (params?.direction && params.direction !== 'all') sp.set('direction', params.direction)
    if (params?.q?.trim()) sp.set('q', params.q.trim())
    if (params?.limit) sp.set('limit', String(params.limit))
    const qs = sp.toString() ? `?${sp.toString()}` : ''
    return request<{
      total: number
      bots_covered: number
      counts: {
        inbound: number
        antispam: number
        join_request: number
        force_sub: number
      }
      events: GlobalBotActivityEvent[]
    }>(`/api/bots/events/all${qs}`)
  },
  listBotAutoDeletes: (id: string) =>
    request<{ total: number; items: PendingBotAutoDeleteItem[] }>(
      `/api/bots/${encodeURIComponent(id)}/auto-deletes`,
    ),
  cancelBotAutoDeletes: (
    id: string,
    opts?: { chat_target?: string; message_id?: number },
  ) => {
    const sp = new URLSearchParams()
    if (opts?.chat_target) sp.set('chat_target', opts.chat_target)
    if (opts?.message_id) sp.set('message_id', String(opts.message_id))
    const qs = sp.toString() ? `?${sp.toString()}` : ''
    return request<{ ok: boolean; removed: number }>(
      `/api/bots/${encodeURIComponent(id)}/auto-deletes${qs}`,
      { method: 'DELETE' },
    )
  },
  sendBotLocalPhoto: (
    id: string,
    file: File,
    opts: {
      mode: 'single' | 'broadcast'
      chat_id?: string
      scope?: 'all' | 'private' | 'groups'
      campaign_filter?: string
      tag_filter?: string
      chat_ids?: number[]
      text?: string
      parse_mode?: string
      inline_buttons?: BotInlineButton[][]
      disable_notification?: boolean
      protect_content?: boolean
      pin_after_send?: boolean
      has_spoiler?: boolean
      auto_delete_after_mins?: number
      delay_ms?: number
    },
  ) => {
    const fd = new FormData()
    fd.append('file', file)
    fd.append('mode', opts.mode)
    if (opts.chat_id) fd.append('chat_id', opts.chat_id)
    if (opts.scope) fd.append('scope', opts.scope)
    if (opts.campaign_filter) fd.append('campaign_filter', opts.campaign_filter)
    if (opts.tag_filter) fd.append('tag_filter', opts.tag_filter)
    if (opts.chat_ids?.length) fd.append('chat_ids', JSON.stringify(opts.chat_ids))
    if (opts.text) fd.append('text', opts.text)
    if (opts.parse_mode) fd.append('parse_mode', opts.parse_mode)
    if (opts.inline_buttons?.length) {
      fd.append('inline_buttons', JSON.stringify(opts.inline_buttons))
    }
    if (opts.disable_notification) fd.append('disable_notification', 'true')
    if (opts.protect_content) fd.append('protect_content', 'true')
    if (opts.pin_after_send) fd.append('pin_after_send', 'true')
    if (opts.has_spoiler) fd.append('has_spoiler', 'true')
    if (opts.auto_delete_after_mins) fd.append('auto_delete_after_mins', String(opts.auto_delete_after_mins))
    if (opts.delay_ms) fd.append('delay_ms', String(opts.delay_ms))
    return request<{
      ok: boolean
      mode: string
      message_id?: number
      pinned?: boolean
      auto_delete_after_mins?: number
      total?: number
      sent?: number
      failed?: number
      blocked_newly?: number
      failed_chat_ids?: number[]
      reused_file_id?: boolean
      errors?: string[]
    }>(`/api/bots/${encodeURIComponent(id)}/send-photo`, {
      method: 'POST',
      body: fd,
    })
  },
  searchMatrixBotSubscribers: (params: {
    q?: string
    chat_type?: 'all' | 'private' | 'group' | 'channel'
    tag?: string
    campaign?: string
    status?: 'all' | 'active' | 'blocked'
    limit?: number
  } = {}) => {
    const qs = new URLSearchParams()
    if (params.q?.trim()) qs.set('q', params.q.trim())
    if (params.chat_type && params.chat_type !== 'all') qs.set('chat_type', params.chat_type)
    if (params.tag?.trim()) qs.set('tag', params.tag.trim())
    if (params.campaign?.trim()) qs.set('campaign', params.campaign.trim())
    if (params.status && params.status !== 'all') qs.set('status', params.status)
    if (params.limit) qs.set('limit', String(params.limit))
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<MatrixBotSubscriberSearchResponse>(`/api/bots/subscribers/search${suffix}`)
  },
  matrixBroadcastBots: (payload: {
    bot_ids: string[]
    bot_tags?: string[]
    scope?: 'all' | 'private' | 'groups'
    campaign_filter?: string
    tag_filter?: string
    text: string
    parse_mode?: string
    photo_url?: string
    inline_buttons?: BotInlineButton[][]
    keyboard_mode?: 'none' | 'persistent' | 'remove'
    disable_web_page_preview?: boolean
    disable_notification?: boolean
    protect_content?: boolean
    has_spoiler?: boolean
    message_effect_id?: string
    pin_after_send?: boolean
    auto_delete_after_mins?: number
    delay_ms?: number
    max_targets_per_bot?: number
    dedup_across_bots?: boolean
  }) =>
    request<{
      ok: boolean
      bots_targeted: number
      bots_with_targets: number
      total_targets: number
      sent: number
      failed: number
      blocked_newly: number
      dedup_skipped?: number
      per_bot: MatrixBroadcastBotReport[]
    }>('/api/bots/matrix-broadcast', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  sendBotPoll: (
    id: string,
    payload: {
      mode: 'single' | 'broadcast'
      chat_id?: string
      scope?: 'all' | 'private' | 'groups'
      campaign_filter?: string
      tag_filter?: string
      chat_ids?: number[]
      delay_ms?: number
      question: string
      options: string[]
      is_anonymous?: boolean
      poll_type?: 'regular' | 'quiz'
      allows_multiple_answers?: boolean
      correct_option_id?: number
      explanation?: string
      disable_notification?: boolean
      protect_content?: boolean
    },
  ) =>
    request<{
      ok: boolean
      mode: string
      message_id?: number
      total?: number
      sent?: number
      failed?: number
      blocked_newly?: number
      failed_chat_ids?: number[]
      errors?: string[]
    }>(`/api/bots/${encodeURIComponent(id)}/send-poll`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  createOrSendBotStarsInvoice: (
    id: string,
    payload: {
      mode: 'link' | 'send'
      chat_id?: string
      title: string
      description: string
      payload?: string
      price_label?: string
      amount: number
      photo_url?: string
      protect_content?: boolean
      disable_notification?: boolean
    },
  ) =>
    request<{
      ok: boolean
      mode: 'link' | 'send'
      invoice_link?: string
      message_id?: number
      message: string
    }>(`/api/bots/${encodeURIComponent(id)}/stars/invoice`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  listBotStarTransactions: (id: string, offset = 0, limit = 50) =>
    request<{ ok: boolean; ledger: BotStarsLedgerSummary }>(
      `/api/bots/${encodeURIComponent(id)}/stars/transactions?offset=${encodeURIComponent(String(offset))}&limit=${encodeURIComponent(String(limit))}`,
    ),
  refundBotStarPayment: (
    id: string,
    payload: { user_id: number; telegram_payment_charge_id: string },
  ) =>
    request<{ ok: boolean; user_id: number; telegram_payment_charge_id: string; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/stars/refund`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  performBotChatAction: (
    id: string,
    payload: {
      chat_id: number
      action:
        | 'member_count'
        | 'create_invite'
        | 'create_subscription_invite'
        | 'revoke_invite'
        | 'leave'
        | 'refresh'
        | 'check_rights'
        | 'list_admins'
        | 'unpin_all'
        | 'delete_photo'
        | 'create_forum_topic'
        | 'close_forum_topic'
        | 'reopen_forum_topic'
        | 'delete_forum_topic'
        | 'set_title'
        | 'set_description'
        | 'set_permissions'
        | 'mute_1h'
        | 'mute_24h'
        | 'unmute_member'
        | 'ban_member'
        | 'unban_member'
        | 'approve_join_request'
        | 'decline_join_request'
      invite_name?: string
      member_limit?: number
      creates_join_request?: boolean
      expire_seconds?: number
      remove_record?: boolean
      user_id?: number
      title?: string
      description?: string
      subscription_price?: number
      subscription_period?: number
      invite_link?: string
      topic_name?: string
      icon_color?: number
      message_thread_id?: number
      permissions_preset?: 'mute_all' | 'text_only' | 'allow_all'
    },
  ) =>
    request<{ ok: boolean; result: BotChatActionOutcome }>(
      `/api/bots/${encodeURIComponent(id)}/chat-action`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  setBotChatPhoto: (id: string, chatId: number, file: File) => {
    const fd = new FormData()
    fd.append('chat_id', String(chatId))
    fd.append('file', file)
    return request<{ ok: boolean; chat_id: number; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/chat-photo`,
      {
        method: 'POST',
        body: fd,
      },
    )
  },
  performBotMessageAction: (
    id: string,
    payload: {
      chat_id: string
      message_id: number
      action: 'edit' | 'delete' | 'pin' | 'unpin'
      text?: string
      parse_mode?: string
      inline_buttons?: BotInlineButton[][]
      disable_web_page_preview?: boolean
    },
  ) =>
    request<{ ok: boolean; action: string; message_id: number; message: string }>(
      `/api/bots/${encodeURIComponent(id)}/message-action`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  syncBotSubscribersToCrm: (
    id: string,
    payload: {
      tag?: string
      initial_status?: 'new' | 'contacted' | 'replied'
      only_with_username?: boolean
      chat_ids?: number[]
      campaign_filter?: string
      tag_filter?: string
    } = {},
  ) =>
    request<{
      ok: boolean
      synced: number
      total_candidates: number
      skipped_non_private: number
      skipped_blocked: number
      tag: string
      status: string
    }>(`/api/bots/${encodeURIComponent(id)}/subscribers/sync-crm`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  testBotRule: (
    id: string,
    payload: {
      text: string
      is_callback?: boolean
      is_inline_query?: boolean
      is_antispam?: boolean
      is_forwarded?: boolean
      rules_override?: BotAutoReplyRule[]
      inline_articles_override?: BotInlineArticle[]
      antispam_enabled_override?: boolean
      antispam_block_links_override?: boolean
      antispam_whitelist_domains_override?: string[]
      antispam_block_forwards_override?: boolean
      antispam_keywords_override?: string[]
      antispam_action_override?: string
      antispam_warn_text_override?: string
      ai_fallback_override?: boolean
      chat_type?: 'private' | 'group'
      first_name?: string
      username?: string
    },
  ) =>
    request<{
      ok: boolean
      mode?: string
      supports_inline_queries?: boolean
      count?: number
      inline_results?: BotInlineQueryPreviewItem[]
      antispam_result?: BotAntispamEvalOutcome
      result?: BotRuleTestOutcome
    }>(
      `/api/bots/${encodeURIComponent(id)}/test-rule`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  sendBotDocument: (
    id: string,
    file: File,
    opts: {
      mode: 'single' | 'broadcast'
      chat_id?: string
      scope?: 'all' | 'private' | 'groups'
      campaign_filter?: string
      tag_filter?: string
      chat_ids?: number[]
      text?: string
      parse_mode?: string
      inline_buttons?: BotInlineButton[][]
      disable_notification?: boolean
      protect_content?: boolean
      pin_after_send?: boolean
      auto_delete_after_mins?: number
      delay_ms?: number
    },
  ) => {
    const fd = new FormData()
    fd.append('file', file)
    fd.append('mode', opts.mode)
    if (opts.chat_id) fd.append('chat_id', opts.chat_id)
    if (opts.scope) fd.append('scope', opts.scope)
    if (opts.campaign_filter) fd.append('campaign_filter', opts.campaign_filter)
    if (opts.tag_filter) fd.append('tag_filter', opts.tag_filter)
    if (opts.chat_ids?.length) fd.append('chat_ids', JSON.stringify(opts.chat_ids))
    if (opts.text) fd.append('text', opts.text)
    if (opts.parse_mode) fd.append('parse_mode', opts.parse_mode)
    if (opts.inline_buttons?.length) {
      fd.append('inline_buttons', JSON.stringify(opts.inline_buttons))
    }
    if (opts.disable_notification) fd.append('disable_notification', 'true')
    if (opts.protect_content) fd.append('protect_content', 'true')
    if (opts.pin_after_send) fd.append('pin_after_send', 'true')
    if (opts.auto_delete_after_mins) fd.append('auto_delete_after_mins', String(opts.auto_delete_after_mins))
    if (opts.delay_ms) fd.append('delay_ms', String(opts.delay_ms))
    return request<{
      ok: boolean
      mode: string
      message_id?: number
      pinned?: boolean
      total?: number
      sent?: number
      failed?: number
      blocked_newly?: number
      failed_chat_ids?: number[]
      reused_file_id?: boolean
      errors?: string[]
    }>(`/api/bots/${encodeURIComponent(id)}/send-document`, {
      method: 'POST',
      body: fd,
    })
  },
  sendBotMediaGroupUpload: (
    id: string,
    files: File[],
    opts: {
      mode: 'single' | 'broadcast'
      chat_id?: string
      scope?: 'all' | 'private' | 'groups'
      campaign_filter?: string
      tag_filter?: string
      chat_ids?: number[]
      caption?: string
      parse_mode?: string
      disable_notification?: boolean
      protect_content?: boolean
      has_spoiler?: boolean
      auto_delete_after_mins?: number
      delay_ms?: number
    },
  ) => {
    const fd = new FormData()
    for (const f of files) fd.append('files', f)
    fd.append('mode', opts.mode)
    if (opts.chat_id) fd.append('chat_id', opts.chat_id)
    if (opts.scope) fd.append('scope', opts.scope)
    if (opts.campaign_filter) fd.append('campaign_filter', opts.campaign_filter)
    if (opts.tag_filter) fd.append('tag_filter', opts.tag_filter)
    if (opts.chat_ids?.length) fd.append('chat_ids', JSON.stringify(opts.chat_ids))
    if (opts.caption) fd.append('caption', opts.caption)
    if (opts.parse_mode) fd.append('parse_mode', opts.parse_mode)
    if (opts.disable_notification) fd.append('disable_notification', 'true')
    if (opts.protect_content) fd.append('protect_content', 'true')
    if (opts.has_spoiler) fd.append('has_spoiler', 'true')
    if (opts.auto_delete_after_mins) {
      fd.append('auto_delete_after_mins', String(opts.auto_delete_after_mins))
    }
    if (opts.delay_ms) fd.append('delay_ms', String(opts.delay_ms))
    return request<{
      ok: boolean
      mode: string
      photo_count: number
      message_ids?: number[]
      message_id?: number
      total?: number
      sent?: number
      failed?: number
      blocked_newly?: number
      failed_chat_ids?: number[]
      reused_file_ids?: boolean
      errors?: string[]
    }>(`/api/bots/${encodeURIComponent(id)}/send-media-group-upload`, {
      method: 'POST',
      body: fd,
    })
  },

  // Account Roles Matrix
  listAccountRoles: () => request<AccountRolesListResponse>('/api/roles'),
  saveAccountRole: (payload: SaveAccountRolePayload) =>
    request<{ ok: boolean; role: AccountRoleProfile }>('/api/roles', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  deleteAccountRole: (id: string) =>
    request<{ ok: boolean; deleted: boolean }>(`/api/roles/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    }),
  toggleAccountRole: (id: string, payload: { enabled?: boolean; schedule_enabled?: boolean }) =>
    request<{ ok: boolean; role: AccountRoleProfile }>(
      `/api/roles/${encodeURIComponent(id)}/toggle`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  runAccountRole: (id: string) =>
    request<{ ok: boolean; task: TaskRecord }>(`/api/roles/${encodeURIComponent(id)}/run`, {
      method: 'POST',
    }),
  previewRoleDigest: (id: string) =>
    request<RoleDigestPreviewResult>(
      `/api/roles/${encodeURIComponent(id)}/preview-digest`,
      {
        method: 'POST',
      },
    ),
  previewRoleEngage: (id: string, payload?: { group_title?: string; sample_messages?: string[] }) =>
    request<RoleEngagePreviewResult>(
      `/api/roles/${encodeURIComponent(id)}/preview-engage`,
      {
        method: 'POST',
        body: JSON.stringify(payload || {}),
      },
    ),
  generateRoleEngageScripts: (payload: {
    persona?: string
    existing_scripts?: string[]
    count?: number
  }) =>
    request<{ ok: boolean; count: number; scripts: string[] }>('/api/roles/ai-scripts', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  getRoleScheduleTimeline: () =>
    request<RoleScheduleTimelineResponse>('/api/roles/schedule-timeline'),
  searchRoleIntel: (params?: {
    q?: string
    role_id?: string
    source_kind?: string
    topic_group?: string
    days?: number
    limit?: number
  }) => {
    const qs = new URLSearchParams()
    if (params?.q?.trim()) qs.set('q', params.q.trim())
    if (params?.role_id?.trim()) qs.set('role_id', params.role_id.trim())
    if (params?.source_kind?.trim() && params.source_kind !== 'all') qs.set('source_kind', params.source_kind.trim())
    if (params?.topic_group?.trim() && params.topic_group !== 'all') qs.set('topic_group', params.topic_group.trim())
    if (params?.days) qs.set('days', String(params.days))
    if (params?.limit) qs.set('limit', String(params.limit))
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<import('./types').RoleIntelSearchResponse>(`/api/roles/intel/search${suffix}`)
  },
  summarizeRoleIntel: (payload: {
    q?: string
    role_id?: string
    source_kind?: string
    topic_group?: string
    days?: number
    parse_mode?: string
    custom_prompt?: string
    save_as_draft_role_id?: string
  }) =>
    request<import('./types').RoleIntelSummarizeResponse>('/api/roles/intel/summarize', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  clearRoleWriteBlocks: (id: string) =>
    request<{ ok: boolean; cleared: number }>(
      `/api/roles/${encodeURIComponent(id)}/write-blocks`,
      {
        method: 'DELETE',
      },
    ),
  clearRoleEngageMemory: (id: string) =>
    request<{ ok: boolean; cleared: number }>(
      `/api/roles/${encodeURIComponent(id)}/engage-memory`,
      {
        method: 'DELETE',
      },
    ),
  clearRoleDigestSeen: (id: string) =>
    request<{ ok: boolean; cleared: number }>(
      `/api/roles/${encodeURIComponent(id)}/seen-digest`,
      {
        method: 'DELETE',
      },
    ),
  batchToggleAccountRoles: (payload: {
    ids: string[]
    enabled?: boolean
    schedule_enabled?: boolean
  }) =>
    request<{ ok: boolean; updated: number; skipped_no_schedule: number }>(
      '/api/roles/batch-toggle',
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  clearRoleInviteLedger: (id: string) =>
    request<{ ok: boolean; cleared: number }>(
      `/api/roles/${encodeURIComponent(id)}/invite-ledger`,
      {
        method: 'DELETE',
      },
    ),
  listRoleDigestDrafts: () =>
    request<{ ok: boolean; drafts: RoleDigestDraft[] }>('/api/roles/drafts'),
  publishRoleDigestDraft: (draftId: string, digest_text?: string) =>
    request<{ ok: boolean; task: TaskRecord }>(
      `/api/roles/drafts/${encodeURIComponent(draftId)}/publish`,
      {
        method: 'POST',
        body: JSON.stringify(digest_text !== undefined ? { digest_text } : {}),
      },
    ),
  deleteRoleDigestDraft: (draftId: string) =>
    request<{ ok: boolean; deleted: boolean }>(
      `/api/roles/drafts/${encodeURIComponent(draftId)}`,
      {
        method: 'DELETE',
      },
    ),
  clearProcessedRoleDigestDrafts: () =>
    request<{ ok: boolean; cleared: number }>('/api/roles/drafts/clear-processed', {
      method: 'POST',
    }),
  exportAccountRoles: () =>
    request<{ ok: boolean; exported_at: string; count: number; roles: AccountRoleProfile[] }>(
      '/api/roles/export',
    ),
  importAccountRoles: (roles: SaveAccountRolePayload[], fallback_account_ids?: string[]) =>
    request<{ ok: boolean; imported: number; skipped: number; errors: string[] }>(
      '/api/roles/import',
      {
        method: 'POST',
        body: JSON.stringify({ roles, fallback_account_ids }),
      },
    ),
  // Persistent Bot Live Chat Inbox
  listBotInboxThreads: (params?: {
    bot_id?: string
    unread_only?: boolean
    q?: string
    limit?: number
  }) => {
    const qs = new URLSearchParams()
    if (params?.bot_id) qs.set('bot_id', params.bot_id)
    if (params?.unread_only) qs.set('unread_only', 'true')
    if (params?.q) qs.set('q', params.q)
    if (params?.limit) qs.set('limit', String(params.limit))
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<import('./types').BotInboxThreadsResponse>(`/api/bots/inbox/threads${suffix}`)
  },
  listBotInboxMessages: (botId: string, chatId: number, limit = 100) =>
    request<import('./types').BotInboxMessagesResponse>(
      `/api/bots/${encodeURIComponent(botId)}/inbox/${encodeURIComponent(String(chatId))}/messages?limit=${limit}`,
    ),
  markBotInboxRead: (botId: string, chatId: number) =>
    request<{ ok: boolean; marked: number }>(
      `/api/bots/${encodeURIComponent(botId)}/inbox/${encodeURIComponent(String(chatId))}/read`,
      { method: 'POST' },
    ),
  deleteBotInboxThread: (botId: string, chatId: number) =>
    request<{ ok: boolean; removed: number }>(
      `/api/bots/${encodeURIComponent(botId)}/inbox/${encodeURIComponent(String(chatId))}`,
      { method: 'DELETE' },
    ),
  markAllBotInboxRead: (botId?: string) =>
    request<{ ok: boolean; marked: number; threads_cleared: number }>('/api/bots/inbox/read-all', {
      method: 'POST',
      body: JSON.stringify({ bot_id: botId || undefined }),
    }),
  replyBotInbox: (
    botId: string,
    chatId: number,
    payload: { text: string; parse_mode?: string; reply_to_message_id?: number; photo_url?: string },
  ) =>
    request<{
      ok: boolean
      message_id: number
      effective_chat_id?: number
      migrated?: boolean
      message: import('./types').BotChatMessageRecord
    }>(
      `/api/bots/${encodeURIComponent(botId)}/inbox/${encodeURIComponent(String(chatId))}/reply`,
      { method: 'POST', body: JSON.stringify(payload) },
    ),
  aiDraftBotInbox: (botId: string, chatId: number, hint = '') =>
    request<{ ok: boolean; draft: string }>(
      `/api/bots/${encodeURIComponent(botId)}/inbox/${encodeURIComponent(String(chatId))}/ai-draft`,
      { method: 'POST', body: JSON.stringify({ hint }) },
    ),
  // CRM Lead Timeline
  listLeadTimeline: (userId: number) =>
    request<import('./types').LeadTimelineResponse>(
      `/api/direct/leads/${encodeURIComponent(String(userId))}/timeline`,
    ),
  addLeadTimelineNote: (
    userId: number,
    payload: { detail: string; title?: string; sync_note?: boolean },
  ) =>
    request<{ ok: boolean; event: import('./types').LeadTimelineEvent }>(
      `/api/direct/leads/${encodeURIComponent(String(userId))}/timeline`,
      { method: 'POST', body: JSON.stringify(payload) },
    ),
  // Progressive New-Account Auto-Nurture & Auto-Graduation
  runAccountNurtureCheck: (trigger_warmup = false) =>
    request<import('./types').NurtureRunResult>('/api/accounts/nurture/run-check', {
      method: 'POST',
      body: JSON.stringify({ trigger_warmup }),
    }),
  // Risk Attribution & Executive Report Export
  getSystemRiskReport: (days = 7) =>
    request<import('./types').RiskAttributionReport>(`/api/system/risk-report?days=${days}`),
  exportExecutiveReportUrl: (days = 7, format: 'md' | 'csv' = 'md') =>
    `/api/system/report/export?days=${days}&format=${format}`,
  // Auto-Reply Unmatched Query Radar
  listAutoReplyUnmatched: () =>
    request<import('./types').AutoReplyUnmatchedListResponse>('/api/auto-reply/unmatched'),
  clearAutoReplyUnmatched: (normKey?: string) => {
    const qs = normKey ? `?norm_key=${encodeURIComponent(normKey)}` : ''
    return request<{ ok: boolean; removed: number }>(`/api/auto-reply/unmatched${qs}`, {
      method: 'DELETE',
    })
  },
  // Broadcast Pre-flight Health Precheck
  precheckBroadcastTargets: (payload: {
    targets: BroadcastTarget[]
    dedup_group_across_accounts?: boolean
    daily_limit_per_account?: number
  }) =>
    request<import('./types').BroadcastPrecheckResult>('/api/broadcast/precheck', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  // Direct List Pre-flight Dedup / Blacklist / CRM / Quota Precheck
  precheckDirectListTargets: (payload: {
    targets: string[]
    sender_account_ids?: string[]
    use_dedup_ledger?: boolean
    followup_mode?: boolean
    followup_include_replied?: boolean
    daily_limit_per_account?: number
  }) =>
    request<import('./types').DirectListPrecheckResult>('/api/direct/list-precheck', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  // Inbox & Bot Live Chat AI Draft Tone Polish
  aiPolishInboxDraft: (text: string, style: import('./types').AiPolishStyle = 'professional') =>
    request<{ ok: boolean; style: string; polished: string }>('/api/inbox/ai-polish', {
      method: 'POST',
      body: JSON.stringify({ text, style }),
    }),
  // 7x24 Channel Relay Upstream Source Health & Silence Diagnostics
  listRelaySourceHealth: () =>
    request<import('./types').RelaySourceHealthResponse>('/api/relay/source-health'),
  clearRelaySourceHealth: (sourceKey?: string) => {
    const qs = sourceKey ? `?source_key=${encodeURIComponent(sourceKey)}` : ''
    return request<{ ok: boolean; removed: number }>(`/api/relay/source-health${qs}`, {
      method: 'DELETE',
    })
  },
  // Omnichannel Social Media Hub & Unified Inbox (Chatwoot-inspired)
  listOmniInboxes: () =>
    request<{
      inboxes: import('./types').OmniInboxView[]
      total_unread: number
      total_open: number
    }>('/api/omni/inboxes'),
  createOmniInbox: (payload: Record<string, unknown>) =>
    request<{
      ok: boolean
      inbox: import('./types').OmniInboxView
      generated_verify_token?: string
    }>('/api/omni/inboxes', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  updateOmniInbox: (id: string, payload: Record<string, unknown>) =>
    request<{ ok: boolean; inbox: import('./types').OmniInboxView }>(
      `/api/omni/inboxes/${encodeURIComponent(id)}`,
      {
        method: 'PUT',
        body: JSON.stringify(payload),
      },
    ),
  deleteOmniInbox: (id: string) =>
    request<{ ok: boolean }>(`/api/omni/inboxes/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    }),
  testOmniInbox: (id: string) =>
    request<{ ok: boolean; message: string }>(
      `/api/omni/inboxes/${encodeURIComponent(id)}/test`,
      { method: 'POST' },
    ),
  simulateOmniInbound: (
    id: string,
    payload: {
      source_id?: string
      sender_name?: string
      content: string
      phone?: string
      email?: string
    },
  ) =>
    request<{ ok: boolean; accepted: number; conversation_id: string | null }>(
      `/api/omni/inboxes/${encodeURIComponent(id)}/simulate`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  broadcastOmniInbox: (id: string, payload: { content: string; source_ids?: string[] }) =>
    request<{
      ok: boolean
      succeeded: number
      failed: number
      timeline_logged?: number
      errors: string[]
    }>(
      `/api/omni/inboxes/${encodeURIComponent(id)}/broadcast`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  listOmniConversations: (params?: {
    channel_type?: string
    inbox_id?: string
    status?: string
    assignee_scope?: string
    priority?: string
    label?: string
    unread_only?: boolean
    search?: string
  }) => {
    const qs = new URLSearchParams()
    if (params?.channel_type && params.channel_type !== 'all') qs.set('channel_type', params.channel_type)
    if (params?.inbox_id) qs.set('inbox_id', params.inbox_id)
    if (params?.status) qs.set('status', params.status)
    if (params?.assignee_scope) qs.set('assignee_scope', params.assignee_scope)
    if (params?.priority && params.priority !== 'all') qs.set('priority', params.priority)
    if (params?.label) qs.set('label', params.label)
    if (params?.unread_only) qs.set('unread_only', 'true')
    if (params?.search) qs.set('search', params.search)
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      conversations: import('./types').OmniConversationRow[]
      available_labels?: string[]
      summary: import('./types').OmniConversationsSummary
    }>(`/api/omni/conversations${suffix}`)
  },
  getOmniConversationMessages: (id: string) =>
    request<{
      conversation: import('./types').OmniConversation
      inbox: import('./types').OmniInboxView
      contact: import('./types').OmniContact | null
      contact_inboxes: import('./types').OmniContactInbox[]
      messages: import('./types').OmniMessage[]
      linked_tg_profile?: {
        user_id: number
        access_hash?: string
        username: string
        name: string
        phone: string
        is_premium: boolean
        last_seen_label: string
        resolved_by_account_id?: string
        crm_status?: string
        crm_tag?: string
        source: 'phone_resolve' | 'crm_lead' | 'both'
      } | null
    }>(`/api/omni/conversations/${encodeURIComponent(id)}/messages`),
  sendOmniMessage: (
    id: string,
    payload: {
      content: string
      private_note?: boolean
      attachments?: import('./types').OmniAttachment[]
    },
  ) =>
    request<{ ok: boolean; message: import('./types').OmniMessage; error?: string | null }>(
      `/api/omni/conversations/${encodeURIComponent(id)}/messages`,
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),
  retryOmniMessage: (convId: string, msgId: string) =>
    request<{ ok: boolean; message: import('./types').OmniMessage; error?: string | null }>(
      `/api/omni/conversations/${encodeURIComponent(convId)}/messages/${encodeURIComponent(msgId)}/retry`,
      {
        method: 'POST',
      },
    ),
  updateOmniConversation: (
    id: string,
    payload: {
      status?: string
      priority?: string
      assignee?: string
      labels?: string[]
      snooze_until?: string
      mark_read?: boolean
      csat_rating?: number
      csat_feedback?: string
    },
  ) =>
    request<{ ok: boolean; conversation: import('./types').OmniConversation }>(
      `/api/omni/conversations/${encodeURIComponent(id)}`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  deleteOmniConversation: (id: string) =>
    request<{ ok: boolean }>(`/api/omni/conversations/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    }),
  omniAiDraft: (id: string, hint = '') =>
    request<{ ok: boolean; draft: string; kb_matched: number }>(
      `/api/omni/conversations/${encodeURIComponent(id)}/ai-draft`,
      {
        method: 'POST',
        body: JSON.stringify({ hint }),
      },
    ),
  omniAiSummarize: (id: string, save_as_note = false) =>
    request<import('./types').OmniAiSummaryResult>(
      `/api/omni/conversations/${encodeURIComponent(id)}/summarize`,
      {
        method: 'POST',
        body: JSON.stringify({ save_as_note }),
      },
    ),
  batchUpdateOmniConversations: (payload: {
    ids: string[]
    action:
      | 'resolve'
      | 'reopen'
      | 'pending'
      | 'mark_read'
      | 'mark_unread'
      | 'assign'
      | 'add_label'
      | 'set_priority'
      | 'delete'
    value?: string
  }) =>
    request<{ ok: boolean; updated: number; skipped: number }>('/api/omni/conversations/batch', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  omniTranslate: (id: string, text: string, target_lang = 'zh-CN') =>
    request<{ ok: boolean; translated: string }>(
      `/api/omni/conversations/${encodeURIComponent(id)}/translate`,
      {
        method: 'POST',
        body: JSON.stringify({ text, target_lang }),
      },
    ),
  runOmniMacro: (id: string, macro_id: string) =>
    request<{
      ok: boolean
      conversation: import('./types').OmniConversation
      executed_steps: number
    }>(`/api/omni/conversations/${encodeURIComponent(id)}/run-macro`, {
      method: 'POST',
      body: JSON.stringify({ macro_id }),
    }),
  listOmniContacts: (search = '', crmStatus = '') => {
    const qs = new URLSearchParams()
    if (search.trim()) qs.set('search', search.trim())
    if (crmStatus && crmStatus !== 'all') qs.set('crm_status', crmStatus)
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return request<{
      contacts: {
        contact: import('./types').OmniContact
        contact_inboxes: import('./types').OmniContactInbox[]
        latest_conversation_id?: string | null
      }[]
    }>(`/api/omni/contacts${suffix}`)
  },
  exportOmniContactsUrl: (params?: { search?: string; crm_status?: string }) => {
    const qs = new URLSearchParams()
    if (params?.search?.trim()) qs.set('search', params.search.trim())
    if (params?.crm_status && params.crm_status !== 'all') qs.set('crm_status', params.crm_status)
    const suffix = qs.toString() ? `?${qs.toString()}` : ''
    return `/api/omni/contacts/export${suffix}`
  },
  updateOmniContact: (
    id: string,
    payload: {
      name?: string
      email?: string
      phone?: string
      company?: string
      tags?: string[]
      note?: string
      crm_status?: string
      custom_attributes?: Record<string, string>
    },
  ) =>
    request<{ ok: boolean; contact: import('./types').OmniContact }>(
      `/api/omni/contacts/${encodeURIComponent(id)}`,
      {
        method: 'PATCH',
        body: JSON.stringify(payload),
      },
    ),
  deleteOmniContact: (id: string) =>
    request<{ ok: boolean }>(`/api/omni/contacts/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    }),
  mergeOmniContacts: (base_id: string, mergee_id: string) =>
    request<{ ok: boolean; contact: import('./types').OmniContact }>('/api/omni/contacts/merge', {
      method: 'POST',
      body: JSON.stringify({ base_id, mergee_id }),
    }),
  listOmniMacros: () =>
    request<{ macros: import('./types').OmniMacro[] }>('/api/omni/macros'),
  saveOmniMacro: (payload: {
    id?: string
    name: string
    description?: string
    visibility?: string
    actions: import('./types').OmniMacroAction[]
  }) =>
    request<{ ok: boolean; macro: import('./types').OmniMacro }>('/api/omni/macros', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  deleteOmniMacro: (id: string) =>
    request<{ ok: boolean }>(`/api/omni/macros/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    }),
  getOmniAnalytics: () =>
    request<{
      ok: boolean
      summary: {
        inboxes_total: number
        total_conversations: number
        open_conversations: number
        pending_conversations: number
        snoozed_conversations: number
        resolved_conversations: number
        unassigned_open: number
        sla_overdue_count: number
        total_unread: number
        resolution_rate_pct: number
        avg_first_reply_secs: number | null
        avg_csat: number | null
        csat_count: number
        total_received: number
        total_sent: number
      }
      channels: {
        channel_type: string
        label: string
        inboxes: number
        conversations: number
        open: number
        resolved: number
        unread: number
        avg_csat: number | null
        avg_first_reply_secs: number | null
      }[]
      agents: {
        agent: string
        open: number
        resolved: number
        total: number
        unread: number
        avg_csat: number | null
        avg_first_reply_secs: number | null
      }[]
    }>('/api/omni/analytics'),
}

