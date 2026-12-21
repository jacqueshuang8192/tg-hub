/**
 * 前端业务 API 客户端入口。
 *
 * 为保持现有组件导入路径简洁稳定，本文件统一再导出 `types.ts`、`http.ts` 与 `formatters.ts`。
 */

import { ApiError, notifyUnauthorized, parseContentDispositionFilename, request } from './http'
import type {
  AccountConnection,
  AccountRecord,
  ActiveDeviceInfo,
  ApiKeyRecord,
  AppSettings,
  AutoReplyRule,
  BackupInspectReport,
  BackupRestoreReport,
  BatchProxyResultRow,
  BroadcastContent,
  BroadcastTarget,
  ChatMessageItem,
  DashboardData,
  DbCompactReport,
  DedupEntry,
  DialogNoteRecord,
  DialogSummary,
  GroupDirectoryEntry,
  InboxAgentInfo,
  InboxSummaryResult,
  JoinedGroupInfo,
  KnowledgeBaseEntry,
  LeadCrmStatus,
  LeadFunnelStats,
  LeadPoolEntry,
  LinkPrecheckResponse,
  LocalBackupInfo,
  LogEntry,
  MessageTemplate,
  MessagesPage,
  MysqlTestResult,
  PanelUser,
  PendingAutoDeleteItem,
  ProxyPoolItem,
  ProxyTestResult,
  ProxyType,
  RelayPreset,
  ScheduledJob,
  ScrapedLead,
  ScrapeStats,
  SqliteMigrationReport,
  StorageUsageStats,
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
    request<{ ok: boolean; released_dialogs?: number }>(`/api/users/${encodeURIComponent(id)}`, { method: 'DELETE' }),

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
  testKb: (payload: { query: string; with_ai?: boolean; rule_prompt?: string }) =>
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
    request<{ task: TaskRecord; target_count: number; skipped_creators: number }>(
      '/api/presets/leave-dead-groups',
      { method: 'POST', body: JSON.stringify(payload) },
    ),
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
      preset?: 'errors' | 'audit'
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
  batchTasks: (action: 'stop' | 'delete' | 'resume', task_ids: string[]) =>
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
      }[]
      skipped_unavailable?: number
    }>('/api/accounts/batch-refresh-groups', {
      method: 'POST',
      body: JSON.stringify({ account_ids }),
    }),
  listAccountDevices: (id: string) =>
    request<{ devices: ActiveDeviceInfo[] }>(`/api/accounts/${encodeURIComponent(id)}/devices`),
  kickAccountDevices: (id: string, hash?: string | null) =>
    request<{ ok: boolean; message: string }>(`/api/accounts/${encodeURIComponent(id)}/devices/kick`, {
      method: 'POST',
      body: JSON.stringify({ hash: hash || null }),
    }),
  getAccountTwoFa: (id: string) => request<TwoFaStatus>(`/api/accounts/${encodeURIComponent(id)}/2fa`),
  updateAccountTwoFa: (
    id: string,
    payload: { current_password: string; new_password: string; hint: string },
  ) =>
    request<{ ok: boolean; message: string }>(`/api/accounts/${encodeURIComponent(id)}/2fa`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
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
      updated_schedules: number
      updated_relay_presets: number
      updated_users: number
      updated_api_keys: number
      remaining_schedule_refs: number
      remaining_relay_preset_refs: number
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
    request<{ deleted: number }>('/api/accounts/delete', {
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
    request<{ cached: boolean; fetched_at: string; complete: boolean; note: string; groups: JoinedGroupInfo[] }>(
      `/api/accounts/${encodeURIComponent(id)}/joined-groups`,
    ),
  refreshJoinedGroups: (id: string) =>
    request<{ cached: boolean; fetched_at: string; complete: boolean; note: string; groups: JoinedGroupInfo[] }>(
      `/api/accounts/${encodeURIComponent(id)}/joined-groups`,
      { method: 'POST' },
    ),
  startMuteArchive: (id: string, exclusions: string[], save_exclusions: boolean) =>
    request<TaskRecord>(`/api/accounts/${encodeURIComponent(id)}/mute-archive`, {
      method: 'POST',
      body: JSON.stringify({ exclusions, save_exclusions }),
    }),

  // Account Dialogs & Message History + Live Reply + Export + Unified Inbox
  unifiedInbox: (opts?: {
    unread_only?: boolean
    private_only?: boolean
    account_ids?: string[]
    tag?: string
    limit_per_account?: number
  }) => {
    const qs = new URLSearchParams()
    if (opts?.unread_only) qs.set('unread_only', 'true')
    if (opts?.private_only !== undefined) qs.set('private_only', String(opts.private_only))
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
    request<{ ok: boolean; status: LeadCrmStatus; lead?: LeadPoolEntry | null }>('/api/inbox/quick-lead', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  getInboxLead: (user_id: number) =>
    request<{ lead: LeadPoolEntry | null; blacklisted?: boolean }>(`/api/inbox/lead/${user_id}`),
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
      msg_id: number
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
  listAccountMessages: (
    id: string,
    params: {
      dialog_id: number
      access_hash?: string | null
      limit?: number
      offset_id?: number
      min_id?: number
      q?: string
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
    if (params.date_from) qs.set('date_from', String(params.date_from))
    if (params.date_to) qs.set('date_to', String(params.date_to))
    return request<MessagesPage>(`/api/accounts/${encodeURIComponent(id)}/messages?${qs.toString()}`)
  },
  markDialogRead: (id: string, dialog_id: number, access_hash?: string | null) =>
    request<{ ok: boolean }>(`/api/accounts/${encodeURIComponent(id)}/dialogs/read`, {
      method: 'POST',
      body: JSON.stringify({ dialog_id, access_hash: access_hash || null }),
    }),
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
    },
  ) =>
    request<{
      message: ChatMessageItem
      auto_claimed?: DialogNoteRecord | null
      crm_advanced?: boolean
    }>(`/api/accounts/${encodeURIComponent(id)}/messages/send`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  sendAccountMedia: (id: string, form: FormData) =>
    request<{
      message: ChatMessageItem
      auto_claimed?: DialogNoteRecord | null
      crm_advanced?: boolean
    }>(`/api/accounts/${encodeURIComponent(id)}/messages/send-media`, {
      method: 'POST',
      body: form,
    }),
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
      format: 'txt' | 'json'
      limit?: number
      q?: string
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
    if (params.date_from) qs.set('date_from', String(params.date_from))
    if (params.date_to) qs.set('date_to', String(params.date_to))
    if (params.title) qs.set('title', params.title)
    return `/api/accounts/${encodeURIComponent(id)}/messages/export?${qs.toString()}`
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
      }
    }>('/api/groups/directory'),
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
    group_link: string
    targets: string[]
    interval?: number
    interval_max?: number | null
    daily_limit_per_account?: number
  }) =>
    request<TaskRecord>('/api/groups/invite', { method: 'POST', body: JSON.stringify(payload) }),
  startLeaveTask: (payload: {
    name?: string
    targets: BroadcastTarget[]
    interval?: number
    interval_max?: number | null
  }) =>
    request<TaskRecord>('/api/groups/leave', { method: 'POST', body: JSON.stringify(payload) }),
  startEngageTask: (payload: {
    name?: string
    account_ids: string[]
    post_link: string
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
  }) =>
    request<TaskRecord>('/api/relay/tasks', { method: 'POST', body: JSON.stringify(payload) }),
  previewRelayPipeline: (payload: {
    sample_text: string
    source_title?: string
    include_keywords?: string[]
    exclude_keywords?: string[]
    replacements?: TextReplacementRule[]
    strip_links?: boolean
    append_footer?: string
    ai_rewrite?: boolean
    ai_prompt?: string
    skip_forwarded?: boolean
    skip_media_only?: boolean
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
      remaining_rule_refs: number
      remaining_schedule_refs: number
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
  }) =>
    request<{
      matched: boolean
      scene: 'dm' | 'group'
      checked_rules: number
      skipped_any_in_group: boolean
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
    request<{ added: number; resolved_usernames?: number; failed_usernames?: string[] }>(
      '/api/direct/dedup/blacklist',
      {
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
}

