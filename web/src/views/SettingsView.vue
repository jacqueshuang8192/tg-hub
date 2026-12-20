<script setup lang="ts">
/**
 * 系统设置视图：涵盖全局代理与测速、任务默认参数、告警通知测试、管理员在线改密、MySQL 连通/迁移、缓存清理及 ZIP 备份/跨库恢复。
 */
import { computed, onMounted, ref, watch } from 'vue'
import {
  Activity,
  ArrowRightLeft,
  Bell,
  BellOff,
  CheckCircle2,
  Code2,
  Copy,
  Database,
  Download,
  Globe,
  HardDrive,
  History,
  KeyRound,
  Link2,
  Plus,
  Power,
  RefreshCw,
  RotateCcw,
  Save,
  Send,
  Server,
  ShieldAlert,
  ShieldCheck,
  SlidersHorizontal,
  Trash2,
  Upload,
  UserPlus,
  Users,
} from 'lucide-vue-next'
import {
  api,
  roleLabel,
  type ApiKeyRecord,
  type AppSettings,
  type LocalBackupInfo,
  type MysqlTestResult,
  type PanelUser,
  type ProxyTestResult,
  type StorageUsageStats,
  type SystemMetricsSnapshot,
  type UserRole,
  type WebhookDeliveryRecord,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import { askConfirm, refreshAll, refreshPanelUsers, store, toast } from '../stores/app'

const draft = ref<AppSettings>({
  proxy_mode: 'direct',
  proxy_type: 'socks5',
  proxy_host: '127.0.0.1',
  proxy_port: 1080,
  proxy_user: '',
  proxy_pass: '',
  save_proxy_password: true,
  account_interval: 3,
  group_interval: 10,
  group_interval_max: null,
  send_interval: 10,
  send_interval_max: null,
  send_rounds: 1,
  round_interval: 60,
  broadcast_auto_leave: false,
  username_prefix: '',
  username_length: 10,
  username_suffix: 'digits',
  archive_exclusions: [],
  notify_enabled: false,
  notify_webhook_url: '',
  notify_tg_bot_token: '',
  notify_tg_chat_id: '',
  notify_events: ['account_error', 'rate_limit', 'task_done', 'keyword_hit'],
  media_cache_max_mb: 500,
  media_cache_max_days: 7,
  auto_resume_resident_tasks: true,
  auto_backup_enabled: false,
  auto_backup_time: '03:30',
  auto_backup_keep: 7,
  translate_enabled: false,
  translate_provider: 'openai',
  translate_api_url: 'https://api.openai.com/v1/chat/completions',
  translate_api_key: '',
  translate_model: 'gpt-4o-mini',
  translate_default_target: 'zh-CN',
  global_daily_direct_limit: 0,
  global_daily_broadcast_limit: 0,
  global_daily_join_limit: 0,
  global_daily_invite_limit: 0,
  new_account_protect_days: 0,
  new_account_quota_percent: 40,
  daily_digest_enabled: false,
  daily_digest_time: '21:30',
  event_webhook_url: '',
  event_webhook_secret: '',
  event_webhook_events: ['inbound_dm', 'lead_created', 'lead_status_changed', 'task_finished', 'account_error', 'follow_up_due'],
})
const exclText = ref('')
const saving = ref(false)
const testingNotify = ref(false)
const testingEventWebhook = ref(false)
const sendingDigest = ref(false)
const digestPreview = ref('')
const testingTranslate = ref(false)
const translateTestOutput = ref('')
const storageStats = ref<StorageUsageStats | null>(null)
const localBackups = ref<LocalBackupInfo[]>([])
const runningLocalBackup = ref(false)
const busyBackupName = ref('')
const cleaningCache = ref(false)
const restoringBackup = ref(false)
const restoreInputRef = ref<HTMLInputElement | null>(null)

const NOTIFY_EVENT_OPTIONS = [
  { key: 'account_error', label: '账号掉线 / 连接异常' },
  { key: 'rate_limit', label: '触发限流停止' },
  { key: 'task_done', label: '任务执行完成' },
  { key: 'keyword_hit', label: '关键词命中目标客户' },
]

const EVENT_WEBHOOK_OPTIONS = [
  { key: 'inbound_dm', label: '客户私信入站 (inbound_dm)' },
  { key: 'lead_created', label: '新线索入池 (lead_created)' },
  { key: 'lead_status_changed', label: 'CRM 状态变更 (lead_status_changed)' },
  { key: 'task_finished', label: '任务执行完结 (task_finished)' },
  { key: 'account_error', label: '账号异常熔断 (account_error)' },
  { key: 'follow_up_due', label: '客服回访提醒到期 (follow_up_due)' },
]

function toggleEventWebhookType(key: string) {
  const cur = new Set(draft.value.event_webhook_events || [])
  if (cur.has(key)) cur.delete(key)
  else cur.add(key)
  draft.value.event_webhook_events = Array.from(cur)
}

// 出站 JSON Webhook 投递流水 & 开放 API 接入文档状态
const webhookLogs = ref<WebhookDeliveryRecord[]>([])
const showWebhookLogs = ref(false)
const loadingWebhookLogs = ref(false)
const replayingWebhookId = ref('')
const showApiDocsModal = ref(false)
const apiDocsTab = ref<'curl' | 'webhook'>('curl')

const apiBaseOrigin = computed(() =>
  typeof window !== 'undefined' && window.location?.origin
    ? window.location.origin
    : 'http://127.0.0.1:8080',
)

const apiCurlGuide = computed(() => {
  const base = apiBaseOrigin.value
  return `# 1. 查询号池列表（受 API Key 角色与标签范围隔离约束）
curl -s "${base}/api/accounts" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 2. 外部表单 / n8n 写入潜在客户至 CRM 线索池
curl -s -X POST "${base}/api/direct/leads/import" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"text":"@alice_vip\\n@bob_trader","tag":"官网表单","note":"来自广告落地页"}'

# 3. 触发 AI 企业知识库在线检索与拟稿
curl -s -X POST "${base}/api/kb/test" \\
  -H "Content-Type: application/json" \\
  -H "X-API-Key: tghub_YOUR_API_KEY" \\
  -d '{"query":"你们套餐怎么收费，支持USDT吗？","with_ai":true}'

# 4. 查询跨账号群组资产库（自动受标签隔离约束）
curl -s "${base}/api/groups/directory" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 5. Prometheus / Grafana / Uptime Kuma 监控指标抓取
curl -s "${base}/api/system/metrics?format=prometheus" \\
  -H "X-API-Key: tghub_YOUR_API_KEY"

# 6. 通过 Bearer 令牌订阅 SSE 实时事件流
curl -N "${base}/api/events" \\
  -H "Authorization: Bearer tghub_YOUR_API_KEY"`
})

const webhookVerifyGuide = `# 支持的全部 6 类出站 JSON 业务事件：
# inbound_dm | lead_created | lead_status_changed | task_finished | account_error | follow_up_due

# Node.js (Express / n8n Code Node) 校验 X-TGHub-Signature-256
const crypto = require('crypto');

function verifyTgHubSignature(rawBodyBuffer, signatureHeader, secret) {
  const expected = 'sha256=' + crypto
    .createHmac('sha256', secret)
    .update(rawBodyBuffer)
    .digest('hex');
  return crypto.timingSafeEqual(
    Buffer.from(expected),
    Buffer.from(signatureHeader || '')
  );
}

# Python (FastAPI / Flask) 校验 X-TGHub-Signature-256
import hmac, hashlib

def verify_tghub_signature(raw_body: bytes, signature_header: str, secret: str) -> bool:
    expected = "sha256=" + hmac.new(secret.encode(), raw_body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, signature_header or "")`

async function copyDocSnippet(text: string, label: string) {
  try {
    await navigator.clipboard.writeText(text)
    toast(`已复制${label}到剪贴板`, 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

async function loadWebhookLogs(silent = false) {
  loadingWebhookLogs.value = true
  try {
    webhookLogs.value = await api.listEventWebhookLogs()
  } catch (e: any) {
    if (!silent) toast(e.message || '加载 Webhook 投递流水失败', 'error')
  } finally {
    loadingWebhookLogs.value = false
  }
}

async function replayWebhookLog(id: string) {
  replayingWebhookId.value = id
  try {
    const res = await api.replayEventWebhookLog(id)
    toast(res.message || '已重新投递该事件', 'success')
    await loadWebhookLogs(true)
  } catch (e: any) {
    toast(e.message || '重试投递失败', 'error')
    await loadWebhookLogs(true)
  } finally {
    replayingWebhookId.value = ''
  }
}

async function sendTestEventWebhook() {
  testingEventWebhook.value = true
  try {
    const res = await api.testEventWebhook({
      event_webhook_url: draft.value.event_webhook_url,
      event_webhook_secret: draft.value.event_webhook_secret,
    })
    toast(res.message || '出站 JSON 事件 Webhook 测试成功', 'success')
    await loadWebhookLogs(true)
  } catch (e: any) {
    toast(e.message || '事件 Webhook 测试失败', 'error')
    await loadWebhookLogs(true)
  } finally {
    testingEventWebhook.value = false
  }
}

// 开放 API Key（Personal Access Token）管理状态
const apiKeys = ref<ApiKeyRecord[]>([])
const newKeyName = ref('')
const newKeyRole = ref<UserRole>('operator')
const newKeyTagsText = ref('')
const creatingApiKey = ref(false)
const revealedPlaintextKey = ref('')
const revealedKeyName = ref('')

async function loadApiKeys() {
  try {
    apiKeys.value = await api.listApiKeys()
  } catch {
    // ignore
  }
}

async function submitCreateApiKey() {
  if (!newKeyName.value.trim()) return toast('请填写 API Key 备注名称', 'error')
  creatingApiKey.value = true
  try {
    const allowed_tags = newKeyRole.value === 'admin' ? [] : parseTagsCsv(newKeyTagsText.value)
    const res = await api.createApiKey({
      name: newKeyName.value.trim(),
      role: newKeyRole.value,
      allowed_tags,
    })
    revealedPlaintextKey.value = res.plaintext_key
    revealedKeyName.value = res.record.name
    newKeyName.value = ''
    newKeyTagsText.value = ''
    await loadApiKeys()
    toast(`API Key「${res.record.name}」已生成，请立即复制妥善保存（明文仅展示一次）`, 'success')
  } catch (e: any) {
    toast(e.message || '创建 API Key 失败', 'error')
  } finally {
    creatingApiKey.value = false
  }
}

async function copyRevealedApiKey() {
  if (!revealedPlaintextKey.value) return
  try {
    await navigator.clipboard.writeText(revealedPlaintextKey.value)
    toast('已复制 API Key 明文到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动全选复制', 'error')
  }
}

async function toggleApiKeyStatus(k: ApiKeyRecord) {
  try {
    await api.toggleApiKey(k.id, !k.enabled)
    await loadApiKeys()
    toast(`API Key「${k.name}」已${!k.enabled ? '启用' : '停用'}`, 'info')
  } catch (e: any) {
    toast(e.message || '操作失败', 'error')
  }
}

async function removeApiKey(k: ApiKeyRecord) {
  const ok = await askConfirm({
    title: `撤销并删除 API Key「${k.name}」`,
    message: '删除后使用该 Key 调用 API 的外部脚本或系统（如 n8n / Zapier / CRM）将立即鉴权失败。确认删除？',
    confirmText: '确认撤销',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteApiKey(k.id)
    await loadApiKeys()
    toast('API Key 已撤销删除', 'success')
  } catch (e: any) {
    toast(e.message || '删除失败', 'error')
  }
}

function toggleNotifyEvent(key: string) {
  const cur = new Set(draft.value.notify_events || [])
  if (cur.has(key)) cur.delete(key)
  else cur.add(key)
  draft.value.notify_events = Array.from(cur)
}

function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`
  return `${bytes} B`
}

async function loadStorageStats() {
  try {
    storageStats.value = await api.getStorageStats()
  } catch {
    // ignore
  }
}

async function loadLocalBackups() {
  try {
    localBackups.value = await api.listLocalBackups()
  } catch {
    // ignore
  }
}

async function createLocalBackupNow() {
  runningLocalBackup.value = true
  try {
    const res = await api.runLocalBackup()
    toast(
      `已生成服务端快照 ${res.filename}（${formatBytes(res.size_bytes)}${res.pruned_count > 0 ? `，清理 ${res.pruned_count} 份旧备份` : ''}）`,
      'success',
    )
    await loadLocalBackups()
  } catch (e: any) {
    toast(e.message || '生成本地快照失败', 'error')
  } finally {
    runningLocalBackup.value = false
  }
}

function downloadLocalBackupFile(filename: string) {
  window.open(`/api/system/backups/${encodeURIComponent(filename)}`, '_blank', 'noopener,noreferrer')
}

async function restoreLocalBackupFile(filename: string) {
  const ok = await askConfirm({
    title: '从本地快照恢复数据',
    message: `确定从服务端备份「${filename}」恢复全局设置、模板、目标组、定时计划、防重账本、线索池、会话备注与代理池？不会删除现有账号文件。`,
    confirmText: '确认恢复',
  })
  if (!ok) return
  busyBackupName.value = filename
  try {
    const res = await api.restoreLocalBackup(filename)
    toast(res.message || '恢复完成', 'success')
    await refreshAll()
    await loadStorageStats()
  } catch (e: any) {
    toast(e.message || '恢复失败', 'error')
  } finally {
    busyBackupName.value = ''
  }
}

async function deleteLocalBackupFile(filename: string) {
  const ok = await askConfirm({
    title: '删除本地备份快照',
    message: `确定永久删除服务端备份文件「${filename}」？`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  busyBackupName.value = filename
  try {
    await api.deleteLocalBackup(filename)
    toast('已删除本地备份快照', 'success')
    await loadLocalBackups()
  } catch (e: any) {
    toast(e.message || '删除失败', 'error')
  } finally {
    busyBackupName.value = ''
  }
}

async function runCleanStorage(clearAllMedia: boolean) {
  if (clearAllMedia) {
    const ok = await askConfirm({
      title: '清空全部媒体缓存',
      message: '清空 data/media_cache 下的全部历史图片与媒体缓存？下次查看图片时会重新从 Telegram 下载，不会影响账号或聊天记录。',
      confirmText: '确认清空',
    })
    if (!ok) return
  }
  cleaningCache.value = true
  try {
    const res = await api.cleanStorage(clearAllMedia, false)
    storageStats.value = res.stats
    toast(`清理完成：释放 ${res.removed_files} 个文件（${formatBytes(res.freed_bytes)}）`, 'success')
  } catch (e: any) {
    toast(e.message || '清理失败', 'error')
  } finally {
    cleaningCache.value = false
  }
}

function downloadBackup() {
  window.open('/api/system/backup', '_blank', 'noopener,noreferrer')
}

function triggerRestoreUpload() {
  restoreInputRef.value?.click()
}

async function onRestoreFileSelected(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  if (!file) return
  const ok = await askConfirm({
    title: '上传备份 ZIP 恢复配置与数据',
    message: `将从「${file.name}」恢复全局设置、话术模板、目标组方案、定时计划与私信防重账本（自动兼容 SQLite 备份包与 MySQL 快照包，不影响现有账号文件与运行中任务）。确认继续？`,
    confirmText: '开始恢复',
  })
  if (!ok) return
  restoringBackup.value = true
  try {
    const res = await api.restoreBackupZip(file)
    toast(res.message || '恢复完成', 'success')
    await refreshAll()
    await loadStorageStats()
  } catch (err: any) {
    toast(err.message || '恢复备份失败', 'error')
  } finally {
    restoringBackup.value = false
  }
}

async function sendTestNotify() {
  testingNotify.value = true
  try {
    const res = await api.testNotification({
      notify_webhook_url: draft.value.notify_webhook_url,
      notify_tg_bot_token: draft.value.notify_tg_bot_token,
      notify_tg_chat_id: draft.value.notify_tg_chat_id,
    })
    toast(res.message, 'success')
  } catch (e: any) {
    toast(e.message || '测试推送失败', 'error')
  } finally {
    testingNotify.value = false
  }
}

async function sendDailyDigestNow() {
  sendingDigest.value = true
  digestPreview.value = ''
  try {
    const res = await api.sendDailyDigest({
      notify_webhook_url: draft.value.notify_webhook_url,
      notify_tg_bot_token: draft.value.notify_tg_bot_token,
      notify_tg_chat_id: draft.value.notify_tg_chat_id,
    })
    digestPreview.value = `${res.title}\n${res.preview}`
    toast(res.message || '每日运营战报已推送', 'success')
  } catch (e: any) {
    toast(e.message || '推送运营战报失败', 'error')
  } finally {
    sendingDigest.value = false
  }
}

async function runTranslateTest() {
  testingTranslate.value = true
  translateTestOutput.value = ''
  try {
    const res = await api.testTranslate({
      translate_provider: draft.value.translate_provider,
      translate_api_url: draft.value.translate_api_url,
      translate_api_key: draft.value.translate_api_key,
      translate_model: draft.value.translate_model,
      target_lang: draft.value.translate_default_target || 'zh-CN',
    })
    translateTestOutput.value = res.translated
    toast(res.message || '翻译测试成功', 'success')
  } catch (e: any) {
    toast(e.message || '翻译测试失败', 'error')
  } finally {
    testingTranslate.value = false
  }
}

// 运行时监控遥测与 Prometheus 采集配置（仅 admin 可见）
const systemMetrics = ref<SystemMetricsSnapshot | null>(null)
const loadingMetrics = ref(false)

async function loadSystemMetrics(silent = false) {
  loadingMetrics.value = true
  try {
    systemMetrics.value = await api.getSystemMetrics()
  } catch (e: any) {
    if (!silent) toast(e.message || '加载系统运行遥测失败', 'error')
  } finally {
    loadingMetrics.value = false
  }
}

function formatUptime(secs: number): string {
  const s = Math.max(0, Math.floor(secs || 0))
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  if (d > 0) return `${d} 天 ${h} 小时`
  if (h > 0) return `${h} 小时 ${m} 分`
  if (m > 0) return `${m} 分 ${s % 60} 秒`
  return `${s} 秒`
}

async function copyPrometheusSnippet() {
  const origin = window.location.origin
  const snippet = `# prometheus.yml scrape_configs 示例（先在上方签发 admin 角色 API Key）
- job_name: 'tg-hub'
  metrics_path: '/api/system/metrics'
  params:
    format: ['prometheus']
  static_configs:
    - targets: ['${origin.replace(/^https?:\/\//, '')}']
  authorization:
    type: 'Bearer'
    credentials: 'tghub_YOUR_ADMIN_API_KEY'`
  try {
    await navigator.clipboard.writeText(snippet)
    toast('已复制 Prometheus 抓取配置片段到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动查看 /api/system/metrics?format=prometheus', 'info')
  }
}

onMounted(() => {
  if (store.role === 'admin') {
    loadStorageStats()
    loadLocalBackups()
    loadSystemMetrics(true)
    refreshPanelUsers()
    loadApiKeys()
    loadWebhookLogs(true)
  }
})

// RBAC 团队子账号管理状态（仅 admin 可见与操作）
const isAdmin = computed(() => store.role === 'admin')
const allKnownAccountTags = computed(() => {
  const set = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      const clean = t.trim()
      if (clean) set.add(clean)
    }
  }
  return Array.from(set).sort()
})
const newUserForm = ref<{
  username: string
  password: string
  role: UserRole
  remark: string
  allowedTagsText: string
}>({
  username: '',
  password: '',
  role: 'operator',
  remark: '',
  allowedTagsText: '',
})
const creatingUser = ref(false)
const updatingUserId = ref<string | null>(null)
const resetPassTargetId = ref<string | null>(null)
const resetPassValue = ref('')
const editScopeTargetId = ref<string | null>(null)
const editScopeTagsText = ref('')

function parseTagsCsv(raw: string): string[] {
  return Array.from(
    new Set(
      raw
        .split(/[,，;；\n]+/)
        .map((s) => s.trim().replace(/^#/, ''))
        .filter(Boolean),
    ),
  )
}

function appendTagToInput(current: string, tag: string): string {
  const list = parseTagsCsv(current)
  const idx = list.findIndex((x) => x.toLowerCase() === tag.toLowerCase())
  if (idx >= 0) list.splice(idx, 1)
  else list.push(tag)
  return list.join(', ')
}

async function submitCreateUser() {
  const uname = newUserForm.value.username.trim()
  if (uname.length < 2) return toast('子账号用户名至少 2 位', 'error')
  if (newUserForm.value.password.trim().length < 6) return toast('子账号密码至少 6 位', 'error')
  creatingUser.value = true
  try {
    const allowed_tags =
      newUserForm.value.role === 'admin' ? [] : parseTagsCsv(newUserForm.value.allowedTagsText)
    await api.createUser({
      username: uname,
      password: newUserForm.value.password.trim(),
      role: newUserForm.value.role,
      remark: newUserForm.value.remark.trim(),
      allowed_tags,
    })
    toast(`已创建子账号 ${uname}（${roleLabel(newUserForm.value.role)}）`, 'success')
    newUserForm.value = { username: '', password: '', role: 'operator', remark: '', allowedTagsText: '' }
    await refreshPanelUsers()
  } catch (e: any) {
    toast(e.message || '创建子账号失败', 'error')
  } finally {
    creatingUser.value = false
  }
}

async function submitEditSubUserScope(u: PanelUser) {
  updatingUserId.value = u.id
  try {
    const allowed_tags = u.role === 'admin' ? [] : parseTagsCsv(editScopeTagsText.value)
    await api.updateUser(u.id, { allowed_tags })
    toast(
      allowed_tags.length > 0
        ? `已将 ${u.username} 权限隔离至标签 [${allowed_tags.join(' / ')}]`
        : `已解除 ${u.username} 的账号分组限制（可访问全部账号）`,
      'success',
    )
    editScopeTargetId.value = null
    editScopeTagsText.value = ''
    await refreshPanelUsers()
  } catch (e: any) {
    toast(e.message || '更新账号范围失败', 'error')
  } finally {
    updatingUserId.value = null
  }
}

async function toggleSubUserEnabled(u: PanelUser) {
  updatingUserId.value = u.id
  try {
    await api.updateUser(u.id, { enabled: !u.enabled })
    toast(`${u.username} 已${!u.enabled ? '启用' : '禁用并强制下线'}`, 'success')
    await refreshPanelUsers()
  } catch (e: any) {
    toast(e.message || '更新失败', 'error')
  } finally {
    updatingUserId.value = null
  }
}

async function changeSubUserRole(u: PanelUser, role: UserRole) {
  if (u.role === role) return
  updatingUserId.value = u.id
  try {
    await api.updateUser(u.id, { role })
    toast(`${u.username} 角色已更新为 ${roleLabel(role)}`, 'success')
    await refreshPanelUsers()
  } catch (e: any) {
    toast(e.message || '更新角色失败', 'error')
  } finally {
    updatingUserId.value = null
  }
}

async function submitResetSubUserPassword(u: PanelUser) {
  if (resetPassValue.value.trim().length < 6) {
    return toast('重置密码长度至少 6 位', 'error')
  }
  updatingUserId.value = u.id
  try {
    await api.updateUser(u.id, { password: resetPassValue.value.trim() })
    toast(`已重置 ${u.username} 密码并作废其旧会话`, 'success')
    resetPassTargetId.value = null
    resetPassValue.value = ''
  } catch (e: any) {
    toast(e.message || '重置密码失败', 'error')
  } finally {
    updatingUserId.value = null
  }
}

async function removeSubUser(u: PanelUser) {
  const ok = await askConfirm({
    title: `删除子账号「${u.username}」`,
    message: '删除后该成员将立即无法登录控制台，此操作不可撤销。确认删除？',
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteUser(u.id)
    toast(`已删除子账号 ${u.username}`, 'success')
    await refreshPanelUsers()
  } catch (e: any) {
    toast(e.message || '删除失败', 'error')
  }
}

// Proxy test state
const testingProxy = ref(false)
const testResult = ref<ProxyTestResult | null>(null)

// MySQL connectivity tester & SQLite migration state
const mysqlInputMode = ref<'fields' | 'dsn'>('fields')
const mysqlHost = ref('127.0.0.1')
const mysqlPort = ref(3306)
const mysqlUser = ref('tgpanel')
const mysqlPass = ref('')
const mysqlDb = ref('tg_panel')
const mysqlDsn = ref('')
const testingMysql = ref(false)
const mysqlTestResult = ref<MysqlTestResult | null>(null)
const migratingSqlite = ref(false)

const isMysqlBackend = computed(() => store.dashboard?.db_backend === 'mysql')

function buildMysqlEnvString(): string {
  if (mysqlInputMode.value === 'dsn') {
    return mysqlDsn.value.trim()
  }
  const host = mysqlHost.value.trim() || '127.0.0.1'
  const port = Number(mysqlPort.value) || 3306
  const user = encodeURIComponent(mysqlUser.value.trim() || 'root')
  const pass = mysqlPass.value ? `:${encodeURIComponent(mysqlPass.value)}` : ''
  const db = mysqlDb.value.trim().replace(/^\/+/, '')
  const hostFmt = host.includes(':') && !host.startsWith('[') ? `[${host}]` : host
  return db ? `mysql://${user}${pass}@${hostFmt}:${port}/${db}` : `mysql://${user}${pass}@${hostFmt}:${port}`
}

async function runMysqlTest() {
  testingMysql.value = true
  mysqlTestResult.value = null
  try {
    mysqlTestResult.value =
      mysqlInputMode.value === 'dsn'
        ? await api.testMysql({ dsn: mysqlDsn.value.trim() })
        : await api.testMysql({
            host: mysqlHost.value.trim(),
            port: Number(mysqlPort.value) || 3306,
            user: mysqlUser.value.trim(),
            password: mysqlPass.value,
            database: mysqlDb.value.trim(),
          })
  } catch (e: any) {
    mysqlTestResult.value = {
      ok: false,
      latency_ms: 0,
      server_version: '',
      database: '',
      message: e.message || 'MySQL 连通测试失败',
    }
  } finally {
    testingMysql.value = false
  }
}

async function copyMysqlEnv() {
  const url = buildMysqlEnvString()
  if (!url) return toast('请先填写 MySQL 连接信息', 'error')
  try {
    await navigator.clipboard.writeText(`DATABASE_URL=${url}`)
    toast('已复制 DATABASE_URL 环境变量配置到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动复制连接地址', 'error')
  }
}

async function copyCreateDbSql() {
  const db = (mysqlDb.value.trim().replace(/[^a-zA-Z0-9_]/g, '') || 'tg_panel')
  const sql = `CREATE DATABASE IF NOT EXISTS \`${db}\` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;`
  try {
    await navigator.clipboard.writeText(sql)
    toast('已复制建库 SQL 到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动创建 utf8mb4 数据库', 'error')
  }
}

async function runSqliteMigration() {
  const ok = await askConfirm({
    title: '从本地 SQLite 导入到当前 MySQL',
    message:
      '将只读读取数据目录中现有的 SQLite 数据库与日志文件，并幂等写入当前连接的 MySQL（已存在的防重与日志会自动去重，不会删除本地 SQLite 文件）。确认继续？',
    confirmText: '开始导入',
  })
  if (!ok) return
  migratingSqlite.value = true
  try {
    const res = await api.migrateFromSqlite()
    toast(res.message || '迁移完成', 'success')
    await refreshAll()
    await loadStorageStats()
  } catch (e: any) {
    toast(e.message || '迁移失败', 'error')
  } finally {
    migratingSqlite.value = false
  }
}

// Change admin password state
const curPass = ref('')
const newPass = ref('')
const confirmPass = ref('')
const changingPass = ref(false)

watch(
  () => store.settings,
  (s) => {
    if (s) {
      draft.value = { ...s }
      exclText.value = (s.archive_exclusions || []).join('\n')
    }
  },
  { immediate: true },
)

function parseOptionalNum(v: unknown): number | null {
  if (v === '' || v === null || v === undefined) return null
  const n = Number(v)
  return Number.isFinite(n) && n > 0 ? Math.floor(n) : null
}

async function save() {
  saving.value = true
  try {
    const payload: AppSettings = {
      ...draft.value,
      group_interval_max: parseOptionalNum(draft.value.group_interval_max),
      send_interval_max: parseOptionalNum(draft.value.send_interval_max),
      archive_exclusions: exclText.value
        .split('\n')
        .map((x) => x.trim())
        .filter(Boolean),
    }
    const saved = await api.saveSettings(payload)
    store.settings = saved
    toast('全局设置已保存，对下一次启动的任务生效', 'success')
  } catch (e: any) {
    toast(e.message || '保存失败', 'error')
  } finally {
    saving.value = false
  }
}

async function runProxyTest() {
  testingProxy.value = true
  testResult.value = null
  try {
    testResult.value = await api.testProxy({
      mode: draft.value.proxy_mode === 'proxy' ? 'proxy' : 'direct',
      proxy_type: draft.value.proxy_type,
      addr: draft.value.proxy_host,
      port: Number(draft.value.proxy_port),
      username: draft.value.proxy_user,
      password: draft.value.proxy_pass,
    })
  } catch (e: any) {
    testResult.value = {
      ok: false,
      latency_ms: 0,
      target: 'Telegram DC2',
      message: e.message || '测速失败',
    }
  } finally {
    testingProxy.value = false
  }
}

async function submitPasswordChange() {
  if (!curPass.value) return toast('请输入当前密码', 'error')
  if (newPass.value.trim().length < 6) return toast('新密码长度至少 6 位', 'error')
  if (newPass.value !== confirmPass.value) return toast('两次输入的新密码不一致', 'error')
  changingPass.value = true
  try {
    const res = await api.changePassword(curPass.value, newPass.value.trim())
    store.isDefaultPassword = res.is_default_password
    curPass.value = ''
    newPass.value = ''
    confirmPass.value = ''
    toast('后台登录密码已更新并立即生效（无需重启容器）', 'success')
  } catch (e: any) {
    toast(e.message || '修改密码失败', 'error')
  } finally {
    changingPass.value = false
  }
}
</script>

<template>
  <div v-if="!isAdmin" class="mx-auto max-w-xl space-y-2">
    <div class="card space-y-3 p-5">
      <div class="flex items-start gap-2.5">
        <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
          <ShieldCheck class="h-4 w-4" />
        </div>
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
            个人账号与权限说明 · {{ store.username }}（{{ roleLabel(store.role) }}）
          </h3>
          <p class="mt-1 text-xs leading-relaxed text-[var(--muted)]">
            全局代理、MySQL 数据库、磁盘备份及团队子账号管理仅限超级管理员操作。您可以在下方修改当前登录密码。
          </p>
        </div>
      </div>
    </div>

    <div class="card space-y-3.5 p-5">
      <div class="flex items-start gap-2.5">
        <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
          <KeyRound class="h-4 w-4" />
        </div>
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">修改我的登录密码</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">提交后立即生效，其他设备的旧会话将自动退出。</p>
        </div>
      </div>
      <form class="space-y-2.5" @submit.prevent="submitPasswordChange">
        <input v-model="curPass" type="password" class="input" autocomplete="current-password" placeholder="当前登录密码" />
        <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
          <input v-model="newPass" type="password" class="input" autocomplete="new-password" placeholder="新密码（至少 6 位）" />
          <input v-model="confirmPass" type="password" class="input" autocomplete="new-password" placeholder="确认新密码" />
        </div>
        <div class="flex justify-end pt-1">
          <button type="submit" class="btn btn-primary btn-sm" :disabled="changingPass">
            {{ changingPass ? '提交中…' : '更新登录密码' }}
          </button>
        </div>
      </form>
    </div>
  </div>

  <div v-else class="grid grid-cols-1 items-start gap-3.5 xl:grid-cols-12">
    <div class="min-w-0 space-y-3.5 xl:col-span-7">
    <div class="card space-y-5 p-5">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div class="flex items-start gap-3">
          <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <Globe class="h-4.5 w-4.5" />
          </div>
          <div>
            <h3 class="text-[14.5px] font-semibold text-slate-900">全局网络与代理设置</h3>
            <p class="mt-0.5 text-xs text-slate-500">
              未配置独立代理的账号将继承此设置。Docker 容器访问宿主机代理请填写宿主机 IP 或
              <code class="mono rounded bg-slate-100 px-1 py-0.5 text-[11px] text-slate-700">host.docker.internal</code>。
            </p>
          </div>
        </div>
        <button class="btn btn-sm" :disabled="testingProxy" @click="runProxyTest">
          <Activity class="h-3.5 w-3.5" :class="{ 'animate-pulse text-[#1e56d9]': testingProxy }" />
          {{ testingProxy ? '测速中…' : '测试连通性' }}
        </button>
      </div>

      <div
        v-if="testResult"
        class="flex items-center justify-between gap-3 rounded-[6px] px-3.5 py-2.5 text-xs"
        :class="
          testResult.ok
            ? 'bg-[#dcf2e7] text-[#0a6b48] dark:bg-emerald-500/15 dark:text-emerald-200'
            : 'bg-[#fae2e4] text-[#b4222f] dark:bg-rose-500/15 dark:text-rose-200'
        "
      >
        <div class="flex items-center gap-2">
          <CheckCircle2 v-if="testResult.ok" class="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
          <ShieldAlert v-else class="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
          <span>{{ testResult.message }}</span>
        </div>
        <span v-if="testResult.latency_ms > 0" class="mono tabular-nums shrink-0 font-semibold">
          {{ testResult.latency_ms }} ms
        </span>
      </div>

      <div class="flex flex-wrap items-end gap-5">
        <div>
          <label class="mb-1.5 block text-xs font-medium text-slate-600">连接方式</label>
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': draft.proxy_mode === 'direct' }"
              @click="
                () => {
                  draft.proxy_mode = 'direct'
                  testResult = null
                }
              "
            >
              直连（不使用代理）
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': draft.proxy_mode === 'proxy' }"
              @click="
                () => {
                  draft.proxy_mode = 'proxy'
                  testResult = null
                }
              "
            >
              使用全局代理
            </button>
          </div>
        </div>

        <div v-if="draft.proxy_mode === 'proxy'">
          <label class="mb-1.5 block text-xs font-medium text-slate-600">代理协议</label>
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': draft.proxy_type === 'socks5' }"
              @click="draft.proxy_type = 'socks5'"
            >
              SOCKS5 直通
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': draft.proxy_type === 'http' }"
              @click="draft.proxy_type = 'http'"
            >
              HTTP CONNECT
            </button>
          </div>
        </div>
      </div>

      <div v-if="draft.proxy_mode === 'proxy'" class="surface-muted grid grid-cols-1 gap-3.5 p-4 md:grid-cols-2">
        <div>
          <label class="mb-1.5 block text-xs font-medium text-slate-600">代理地址（IP 或域名）</label>
          <input v-model="draft.proxy_host" class="input mono" placeholder="127.0.0.1" />
        </div>
        <div>
          <label class="mb-1.5 block text-xs font-medium text-slate-600">代理端口</label>
          <input v-model.number="draft.proxy_port" type="number" min="1" max="65535" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1.5 block text-xs font-medium text-slate-600">代理用户名（可选）</label>
          <input v-model="draft.proxy_user" class="input" placeholder="无认证留空" />
        </div>
        <div>
          <label class="mb-1.5 block text-xs font-medium text-slate-600">代理密码（可选）</label>
          <input v-model="draft.proxy_pass" type="password" class="input" placeholder="无认证留空" />
        </div>
        <label class="col-span-full flex cursor-pointer items-center gap-2 pt-0.5 text-xs text-slate-600">
          <input type="checkbox" v-model="draft.save_proxy_password" />
          <span>持久化保存代理密码到服务器数据卷（方便容器无人值守重启后自动恢复任务）</span>
        </label>
      </div>

      <div class="border-t border-[var(--line-subtle)] pt-5">
        <div class="mb-3.5 flex items-center gap-2">
          <SlidersHorizontal class="h-4 w-4 text-slate-400" />
          <h4 class="text-[13.5px] font-semibold text-slate-800">默认执行间隔与随机抖动上限</h4>
        </div>
        <div class="grid grid-cols-2 gap-3.5 md:grid-cols-3">
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">账号间隔（秒）</label>
            <input v-model.number="draft.account_interval" type="number" min="0" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">加群间隔（秒）</label>
            <input v-model.number="draft.group_interval" type="number" min="0" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">加群随机上限（选填）</label>
            <input
              v-model="draft.group_interval_max"
              type="number"
              min="0"
              class="input tabular-nums"
              placeholder="留空为固定间隔"
            />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">群发单条间隔（秒）</label>
            <input v-model.number="draft.send_interval" type="number" min="1" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">群发随机上限（选填）</label>
            <input
              v-model="draft.send_interval_max"
              type="number"
              min="1"
              class="input tabular-nums"
              placeholder="留空为固定间隔"
            />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">群发默认轮数</label>
            <input v-model.number="draft.send_rounds" type="number" min="0" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">群发轮次间隔（秒）</label>
            <input v-model.number="draft.round_interval" type="number" min="0" class="input tabular-nums" />
          </div>
        </div>
      </div>

      <!-- 账号级全局安全日配额护栏 & 新号孵化保护 -->
      <div class="border-t border-[var(--line-subtle)] pt-5">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-2">
            <ShieldCheck class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <h4 class="text-[13.5px] font-semibold text-slate-800">账号级全局安全日配额护栏与新号保护</h4>
              <p class="text-[11px] text-slate-500">
                跨任务统一生效（`0` = 不限）；建任务未填上限或超限时自动取较严格值，防多任务并发超发封号。
              </p>
            </div>
          </div>
        </div>
        <div class="surface-muted grid grid-cols-2 gap-3 p-4 md:grid-cols-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">全局单号日私信上限</label>
            <input
              v-model.number="draft.global_daily_direct_limit"
              type="number"
              min="0"
              max="100000"
              class="input tabular-nums !bg-[var(--surface)]"
              placeholder="0=不限，建议 30"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">全局单号日群发上限</label>
            <input
              v-model.number="draft.global_daily_broadcast_limit"
              type="number"
              min="0"
              max="100000"
              class="input tabular-nums !bg-[var(--surface)]"
              placeholder="0=不限，建议 120"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">全局单号日加群上限</label>
            <input
              v-model.number="draft.global_daily_join_limit"
              type="number"
              min="0"
              max="10000"
              class="input tabular-nums !bg-[var(--surface)]"
              placeholder="0=不限，建议 10"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">全局单号日拉人上限</label>
            <input
              v-model.number="draft.global_daily_invite_limit"
              type="number"
              min="0"
              max="10000"
              class="input tabular-nums !bg-[var(--surface)]"
              placeholder="0=不限，建议 15"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">新号孵化保护期（天）</label>
            <input
              v-model.number="draft.new_account_protect_days"
              type="number"
              min="0"
              max="365"
              class="input tabular-nums !bg-[var(--surface)]"
              placeholder="0=关闭，建议 7"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">
              新号配额折算（%）
              <span class="font-normal text-slate-400">· 新号自动打折</span>
            </label>
            <input
              v-model.number="draft.new_account_quota_percent"
              type="number"
              min="10"
              max="100"
              class="input tabular-nums !bg-[var(--surface)]"
            />
          </div>
        </div>
      </div>

      <div class="border-t border-[var(--line-subtle)] pt-5">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-2">
            <Bell class="h-4 w-4 text-[var(--accent)]" />
            <h4 class="text-[13.5px] font-semibold text-slate-800">远程告警推送（Webhook / 飞书 / 钉钉 / 企业微信 / Telegram Bot）</h4>
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs font-medium text-slate-700">
            <input type="checkbox" v-model="draft.notify_enabled" />
            <span>启用自动推送</span>
          </label>
        </div>
        <div class="surface-muted space-y-3 p-4">
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">Webhook URL（自动识别飞书 / 钉钉 / 企微 / Discord / 通用 JSON）</label>
            <input
              v-model="draft.notify_webhook_url"
              class="input mono !bg-[var(--surface)]"
              placeholder="https://open.feishu.cn/open-apis/bot/v2/hook/..."
            />
          </div>
          <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
            <div>
              <label class="mb-1 block text-xs font-medium text-slate-600">Telegram Bot Token（可选，自动走全局代理）</label>
              <input
                v-model="draft.notify_tg_bot_token"
                type="password"
                class="input mono !bg-[var(--surface)]"
                placeholder="123456:ABC-DEF..."
              />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-slate-600">接收通知 Chat ID（可选，同事件 30 秒冷却防刷屏）</label>
              <input
                v-model="draft.notify_tg_chat_id"
                class="input mono !bg-[var(--surface)]"
                placeholder="例如 123456789 或 -100..."
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
            <div class="flex flex-wrap items-center gap-3 text-xs text-slate-600">
              <label
                v-for="ev in NOTIFY_EVENT_OPTIONS"
                :key="ev.key"
                class="flex cursor-pointer items-center gap-1.5"
              >
                <input
                  type="checkbox"
                  :checked="(draft.notify_events || []).includes(ev.key)"
                  @change="toggleNotifyEvent(ev.key)"
                />
                <span>{{ ev.label }}</span>
              </label>
            </div>
            <div class="flex flex-wrap items-center gap-1.5">
              <button type="button" class="btn btn-xs" :disabled="testingNotify" @click="sendTestNotify">
                <Send class="h-3 w-3" />
                {{ testingNotify ? '推送中…' : '发送测试通知' }}
              </button>
              <button
                type="button"
                class="btn btn-xs !border-[var(--accent-ring)] !text-[var(--accent)]"
                :disabled="sendingDigest"
                @click="sendDailyDigestNow"
              >
                <Activity class="h-3 w-3" />
                {{ sendingDigest ? '生成中…' : '立即试发今日战报' }}
              </button>
            </div>
          </div>

          <!-- 每日定时运营战报 -->
          <div class="mt-2 flex flex-wrap items-center justify-between gap-2.5 border-t border-[var(--line-subtle)] pt-3 text-xs">
            <label class="flex cursor-pointer items-center gap-2 font-medium text-[var(--ink)]">
              <input type="checkbox" v-model="draft.daily_digest_enabled" />
              <span>开启每日定时运营战报（汇总群发/私信成效、CRM 漏斗、异常号与代理风控）</span>
            </label>
            <div class="flex items-center gap-1.5">
              <span class="text-[var(--muted)]">每日推送时间</span>
              <input
                v-model="draft.daily_digest_time"
                type="time"
                class="input !h-7 !w-28 !bg-[var(--surface)] !py-0 !text-xs mono"
              />
            </div>
          </div>
          <pre
            v-if="digestPreview"
            class="mt-2 max-h-48 overflow-auto whitespace-pre-wrap rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3 text-[11px] leading-relaxed text-[var(--ink-secondary)] mono"
          >{{ digestPreview }}</pre>
        </div>
      </div>

      <!-- 出站结构化 JSON 业务事件 Webhook（HMAC-SHA256 签名，对接 n8n / Zapier / 自建 CRM） -->
      <div class="border-t border-[var(--line-subtle)] pt-5">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-2">
            <Link2 class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <h4 class="text-[13.5px] font-semibold text-slate-800">出站 JSON 业务事件 Webhook（HMAC-SHA256）</h4>
              <p class="text-[11px] text-slate-500">
                实时推送标准 JSON 事件流至 n8n / Zapier / 自建 CRM，携带 <code>X-TGHub-Event</code> 与 <code>X-TGHub-Signature-256</code> 验签头。
              </p>
            </div>
          </div>
          <div class="flex shrink-0 items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              @click="
                () => {
                  showWebhookLogs = !showWebhookLogs
                  if (showWebhookLogs) loadWebhookLogs(true)
                }
              "
            >
              <History class="h-3 w-3" />
              投递流水 ({{ webhookLogs.length }})
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="testingEventWebhook || !draft.event_webhook_url?.trim()"
              @click="sendTestEventWebhook"
            >
              <Send class="h-3 w-3" />
              {{ testingEventWebhook ? '推送中…' : '发送测试 JSON' }}
            </button>
          </div>
        </div>
        <div class="surface-muted space-y-3 p-4 text-xs">
          <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
            <div>
              <label class="mb-1 block font-medium text-slate-600">事件接收 URL（留空关闭）</label>
              <input
                v-model="draft.event_webhook_url"
                class="input mono !bg-[var(--surface)]"
                placeholder="https://crm.example.com/webhooks/tg-hub"
              />
            </div>
            <div>
              <label class="mb-1 block font-medium text-slate-600">HMAC-SHA256 签名密钥（可选）</label>
              <input
                v-model="draft.event_webhook_secret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                placeholder="填写后请求头附带 X-TGHub-Signature-256: sha256=..."
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-3 text-slate-600">
            <label
              v-for="ev in EVENT_WEBHOOK_OPTIONS"
              :key="ev.key"
              class="flex cursor-pointer items-center gap-1.5"
            >
              <input
                type="checkbox"
                :checked="(draft.event_webhook_events || []).includes(ev.key)"
                @change="toggleEventWebhookType(ev.key)"
              />
              <span>{{ ev.label }}</span>
            </label>
          </div>
          <div v-if="showWebhookLogs" class="space-y-2 border-t border-[var(--line-subtle)] pt-3">
            <div class="flex items-center justify-between">
              <span class="font-semibold text-[var(--ink)]">
                最近投递记录（最多保留 50 条，支持失败事件一键重放）
              </span>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="loadingWebhookLogs"
                @click="loadWebhookLogs(false)"
              >
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingWebhookLogs }" />
                刷新
              </button>
            </div>
            <div
              v-if="webhookLogs.length === 0"
              class="rounded bg-[var(--surface)] px-3 py-4 text-center text-[11.5px] text-[var(--muted)]"
            >
              暂无出站 JSON 事件投递记录（触发业务事件或点击「发送测试 JSON」后在此查看状态码与耗时）。
            </div>
            <div v-else class="max-h-56 space-y-1.5 overflow-y-auto pr-0.5">
              <div
                v-for="wl in webhookLogs"
                :key="wl.id"
                class="flex flex-wrap items-center justify-between gap-2 rounded bg-[var(--surface)] px-2.5 py-2 text-[11.5px]"
              >
                <div class="min-w-0 flex-1">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span class="badge" :class="wl.ok ? 'badge-green' : 'badge-red'">
                      {{ wl.http_status ? `HTTP ${wl.http_status}` : wl.ok ? '成功' : '网络异常' }}
                    </span>
                    <code class="mono font-semibold text-[var(--ink)]">{{ wl.event }}</code>
                    <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ wl.latency_ms }} ms</span>
                    <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ wl.time }}</span>
                  </div>
                  <div v-if="wl.error" class="mt-0.5 truncate text-[11px] text-rose-600 dark:text-rose-300" :title="wl.error">
                    {{ wl.error }}
                  </div>
                </div>
                <button
                  type="button"
                  class="btn btn-xs shrink-0"
                  :disabled="replayingWebhookId === wl.id"
                  @click="replayWebhookLog(wl.id)"
                >
                  <RotateCcw class="h-3 w-3" />
                  {{ replayingWebhookId === wl.id ? '重放中…' : '重放' }}
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>

      <!-- AI 大模型与多语翻译引擎（OpenAI 兼容 / DeepL） -->
      <div class="border-t border-[var(--line-subtle)] pt-5">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-2">
            <Globe class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <h4 class="text-[13.5px] font-semibold text-slate-800">AI 大模型与多语翻译引擎</h4>
              <p class="text-[11px] text-slate-500">
                开启后统一驱动：收件箱多语翻译、AI 客服拟稿建议、AI 拟人自动回复以及群发/私发多变体防重改写；API Key 仅由服务端保管不暴露前端。
              </p>
            </div>
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs font-medium text-slate-700">
            <input v-model="draft.translate_enabled" type="checkbox" class="rounded" />
            <span>启用 AI / 翻译引擎</span>
          </label>
        </div>

        <div v-if="draft.translate_enabled" class="surface-muted space-y-3 p-4 text-xs">
          <div class="grid grid-cols-1 gap-3 md:grid-cols-3">
            <div>
              <label class="mb-1 block font-medium text-slate-600">接口协议</label>
              <AppSelect
                v-model="draft.translate_provider"
                :options="[
                  { value: 'openai', label: 'OpenAI 兼容（OpenAI / DeepSeek / OpenRouter / OneAPI）' },
                  { value: 'deepl', label: 'DeepL API（Free / Pro）' },
                ]"
                surface="card"
                @change="
                  () => {
                    if (draft.translate_provider === 'deepl' && (!draft.translate_api_url || draft.translate_api_url.includes('openai'))) {
                      draft.translate_api_url = 'https://api-free.deepl.com/v2/translate'
                    } else if (draft.translate_provider === 'openai' && draft.translate_api_url?.includes('deepl')) {
                      draft.translate_api_url = 'https://api.openai.com/v1/chat/completions'
                    }
                  }
                "
              />
            </div>
            <div v-if="draft.translate_provider !== 'deepl'">
              <label class="mb-1 block font-medium text-slate-600">模型名称</label>
              <input
                v-model="draft.translate_model"
                class="input mono !bg-[var(--surface)]"
                placeholder="gpt-4o-mini / deepseek-chat"
              />
            </div>
            <div>
              <label class="mb-1 block font-medium text-slate-600">收件箱默认译入语种</label>
              <AppSelect
                v-model="draft.translate_default_target"
                :options="[
                  { value: 'zh-CN', label: '简体中文 (zh-CN)' },
                  { value: 'zh-TW', label: '繁體中文 (zh-TW)' },
                  { value: 'en', label: 'English (en)' },
                  { value: 'ru', label: 'Русский (ru)' },
                  { value: 'es', label: 'Español (es)' },
                  { value: 'ja', label: '日本語 (ja)' },
                ]"
                surface="card"
              />
            </div>
          </div>
          <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
            <div>
              <label class="mb-1 block font-medium text-slate-600">API 请求地址</label>
              <input
                v-model="draft.translate_api_url"
                class="input mono !bg-[var(--surface)]"
                placeholder="https://api.openai.com/v1/chat/completions"
              />
            </div>
            <div>
              <label class="mb-1 block font-medium text-slate-600">API Key</label>
              <input
                v-model="draft.translate_api_key"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                placeholder="sk-... 或 DeepL Auth Key"
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
            <span v-if="translateTestOutput" class="text-[11.5px] font-medium text-emerald-700 dark:text-emerald-300">
              测试译文：{{ translateTestOutput }}
            </span>
            <span v-else class="text-[11px] text-slate-400">
              自动遵守上方全局代理配置（国内服务器访问海外 API 可直走全局代理）
            </span>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="testingTranslate"
              @click="runTranslateTest"
            >
              <Send class="h-3 w-3" />
              {{ testingTranslate ? '测试中…' : '测试翻译接口' }}
            </button>
          </div>
        </div>
      </div>

      <div class="flex items-center justify-between border-t border-[var(--line-subtle)] pt-4">
        <span class="text-xs text-slate-400">修改后对下一次新创建的任务生效</span>
        <button class="btn btn-primary" :disabled="saving" @click="save">
          <Save class="h-3.5 w-3.5" />
          {{ saving ? '保存中…' : '保存全部设置' }}
        </button>
      </div>
    </div>

      <!-- Live System Telemetry & Prometheus Monitoring (Admin only, wide column) -->
      <div v-if="isAdmin" class="card min-w-0 space-y-3.5 p-5">
        <div class="flex flex-wrap items-start justify-between gap-2.5">
          <div class="flex min-w-0 flex-1 items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Activity class="h-4 w-4" />
            </div>
            <div class="min-w-0 flex-1">
              <h3 class="text-[14.5px] font-semibold text-slate-900">实时运行遥测与 Prometheus 监控</h3>
              <p class="mt-0.5 text-xs text-slate-500">
                支持 1Panel / Uptime Kuma / Grafana 通过
                <code class="mono text-[11px] text-slate-700">/api/system/metrics?format=prometheus</code>
                采集运行时指标。
              </p>
            </div>
          </div>
          <div class="flex shrink-0 items-center gap-1.5">
            <button
              class="btn btn-xs"
              title="复制 Prometheus scrape_configs 配置片段"
              @click="copyPrometheusSnippet"
            >
              <Copy class="h-3 w-3" />
              Prometheus 配置
            </button>
            <button class="btn btn-xs" :disabled="loadingMetrics" @click="loadSystemMetrics(false)">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingMetrics }" />
              刷新遥测
            </button>
          </div>
        </div>

        <div
          v-if="systemMetrics"
          class="grid grid-cols-2 gap-2.5 sm:grid-cols-3"
        >
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">运行时长 · 引擎</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              {{ formatUptime(systemMetrics.uptime_seconds) }}
            </div>
            <div class="mt-0.5 text-[11px] text-[var(--muted)]">
              v{{ systemMetrics.version }} · {{ systemMetrics.db_backend.toUpperCase() }}
            </div>
          </div>
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">MTProto 连接池水位</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              {{ systemMetrics.pool_connections }} 连接 · {{ systemMetrics.pool_active_leases }} 租约
            </div>
            <div class="mt-0.5 text-[11px] text-[var(--muted)]">
              运行中任务 {{ systemMetrics.tasks_running }} · 定时 {{ systemMetrics.schedules_enabled }}
            </div>
          </div>
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">账号矩阵健康分布</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-emerald-700 dark:text-emerald-400">
              可用 {{ systemMetrics.accounts_valid }} / {{ systemMetrics.accounts_total }}
            </div>
            <div class="mt-0.5 tabular-nums text-[11px] text-[var(--muted)]">
              受限 {{ systemMetrics.accounts_restricted }} · 异常 {{ systemMetrics.accounts_invalid }}
            </div>
          </div>
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">代理资产池健康</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              健康 {{ systemMetrics.proxies_ok }} / {{ systemMetrics.proxies_total }}
            </div>
            <div class="mt-0.5 tabular-nums text-[11px]" :class="systemMetrics.proxies_failed > 0 ? 'text-rose-600' : 'text-[var(--muted)]'">
              已失效 {{ systemMetrics.proxies_failed }} 条
            </div>
          </div>
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">CRM 线索与防重账本</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              线索 {{ systemMetrics.leads_total }} · 转化 {{ systemMetrics.leads_converted }}
            </div>
            <div class="mt-0.5 tabular-nums text-[11px] text-[var(--muted)]">
              防重已发 {{ systemMetrics.dedup_sent }} · 已回复 {{ systemMetrics.leads_replied }}
            </div>
          </div>
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">近 50 次 Webhook 投递</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              成功 {{ systemMetrics.webhook_recent_ok }} · 失败 {{ systemMetrics.webhook_recent_failed }}
            </div>
            <div class="mt-0.5 text-[11px] text-[var(--muted)]">
              历史任务总计 {{ systemMetrics.tasks_total }} 条
            </div>
          </div>
        </div>
        <div v-else class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-4 text-center text-xs text-[var(--muted)]">
          {{ loadingMetrics ? '正在读取服务端运行指标…' : '暂无遥测数据，点击右上角「刷新遥测」' }}
        </div>
      </div>
    </div>

    <div class="min-w-0 space-y-2 xl:col-span-5">
      <!-- Online Password Change Card -->
      <div class="card space-y-3.5 p-5">
        <div class="flex items-start justify-between gap-2">
          <div class="flex items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <KeyRound class="h-4 w-4" />
            </div>
            <div>
              <h3 class="text-[14.5px] font-semibold text-slate-900">管理后台密码安全</h3>
              <p class="mt-0.5 text-xs text-slate-500">
                在线改密（100,000 轮 PBKDF2-HMAC-SHA256 加盐拉伸哈希），提交后立即生效并自动作废其他设备的旧登录会话。
              </p>
            </div>
          </div>
          <span v-if="store.isDefaultPassword" class="badge badge-amber shrink-0">默认密码</span>
          <span v-else class="badge badge-green shrink-0">已自定义</span>
        </div>

        <form class="space-y-2.5" @submit.prevent="submitPasswordChange">
          <input
            v-model="curPass"
            type="password"
            class="input"
            autocomplete="current-password"
            placeholder="当前登录密码"
          />
          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <input
              v-model="newPass"
              type="password"
              class="input"
              autocomplete="new-password"
              placeholder="新密码（至少 6 位）"
            />
            <input
              v-model="confirmPass"
              type="password"
              class="input"
              autocomplete="new-password"
              placeholder="确认新密码"
            />
          </div>
          <div class="flex justify-end pt-1">
            <button type="submit" class="btn btn-primary btn-sm" :disabled="changingPass">
              {{ changingPass ? '提交中…' : '更新后台密码' }}
            </button>
          </div>
        </form>
      </div>

      <!-- 团队多角色子账号管理（RBAC） -->
      <div class="card space-y-3.5 p-5">
        <div class="flex items-start justify-between gap-2">
          <div class="flex items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Users class="h-4 w-4" />
            </div>
            <div>
              <h3 class="text-[14.5px] font-semibold text-slate-900">团队多角色子账号（RBAC）</h3>
              <p class="mt-0.5 text-xs text-slate-500">
                支持 <span class="font-medium text-slate-700">运营员</span>（日常群发/采集/养号，禁导出协议号与改系统库）与
                <span class="font-medium text-slate-700">仅客服回复</span>（仅聚合收件箱、聊天回复与自动回复）。
              </p>
            </div>
          </div>
          <span class="badge badge-blue shrink-0 tabular-nums">{{ store.panelUsers.length }} 位成员</span>
        </div>

        <form class="surface-muted grid grid-cols-1 gap-2.5 p-3 sm:grid-cols-2" @submit.prevent="submitCreateUser">
          <input
            v-model="newUserForm.username"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="用户名（字母/数字/_/-）"
          />
          <input
            v-model="newUserForm.password"
            type="password"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="初始密码（至少 6 位）"
          />
          <AppSelect
            v-model="newUserForm.role"
            :options="[
              { value: 'operator', label: '运营员（禁导出与系统设置）' },
              { value: 'support', label: '仅客服回复（仅收件箱与回复）' },
              { value: 'admin', label: '超级管理员（全部权限）' },
            ]"
            surface="card"
          />
          <input
            v-model="newUserForm.remark"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="备注（如：白班客服 / 推广组）"
          />
          <div v-if="newUserForm.role !== 'admin'" class="sm:col-span-2 space-y-1.5">
            <input
              v-model="newUserForm.allowedTagsText"
              class="input !bg-[var(--surface)] text-xs"
              placeholder="可访问账号分组标签（逗号分隔，留空 = 全部账号，如：欧美线, VIP）"
            />
            <div v-if="allKnownAccountTags.length > 0" class="flex flex-wrap items-center gap-1">
              <span class="text-[10.5px] text-[var(--muted)]">快捷点选标签：</span>
              <button
                v-for="tg in allKnownAccountTags"
                :key="tg"
                type="button"
                class="rounded-full border px-2 py-0.5 text-[10.5px] transition"
                :class="
                  parseTagsCsv(newUserForm.allowedTagsText).some((x) => x.toLowerCase() === tg.toLowerCase())
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
                "
                @click="newUserForm.allowedTagsText = appendTagToInput(newUserForm.allowedTagsText, tg)"
              >
                #{{ tg }}
              </button>
            </div>
          </div>
          <div class="sm:col-span-2 flex justify-end">
            <button type="submit" class="btn btn-primary btn-xs" :disabled="creatingUser">
              <UserPlus class="h-3.5 w-3.5" />
              {{ creatingUser ? '创建中…' : '新增子账号' }}
            </button>
          </div>
        </form>

        <div
          v-if="store.panelUsers.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] px-3.5 py-4 text-center text-xs text-[var(--muted)]"
        >
          暂未创建子账号，当前仅主管理员 <code class="mono">{{ store.username }}</code> 可登录。
        </div>
        <div v-else class="space-y-2">
          <div
            v-for="u in store.panelUsers"
            :key="u.id"
            class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2.5 text-xs"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="min-w-0">
                <div class="flex items-center gap-1.5">
                  <span class="mono font-semibold text-[var(--ink)]">{{ u.username }}</span>
                  <span class="badge" :class="u.enabled ? 'badge-green' : 'badge-red'">
                    {{ u.enabled ? '启用' : '已禁用' }}
                  </span>
                  <span v-if="u.remark" class="truncate text-[11px] text-[var(--muted)]">
                    · {{ u.remark }}
                  </span>
                </div>
                <div v-if="u.role !== 'admin'" class="mt-1 flex flex-wrap items-center gap-1">
                  <span
                    v-if="!u.allowed_tags || u.allowed_tags.length === 0"
                    class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10px] text-[var(--muted)]"
                  >
                    账号范围：全部分组
                  </span>
                  <span
                    v-for="tg in u.allowed_tags || []"
                    :key="tg"
                    class="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)]"
                  >
                    限 #{{ tg }}
                  </span>
                </div>
              </div>
              <div class="flex flex-wrap items-center gap-1.5">
                <AppSelect
                  :model-value="u.role"
                  :options="[
                    { value: 'operator', label: '运营员' },
                    { value: 'support', label: '仅客服回复' },
                    { value: 'admin', label: '超级管理员' },
                  ]"
                  size="xs"
                  fit
                  align="right"
                  :disabled="updatingUserId === u.id"
                  @update:model-value="changeSubUserRole(u, $event)"
                />
                <button
                  v-if="u.role !== 'admin'"
                  type="button"
                  class="btn btn-xs"
                  @click="
                    () => {
                      if (editScopeTargetId === u.id) {
                        editScopeTargetId = null
                      } else {
                        editScopeTargetId = u.id
                        editScopeTagsText = (u.allowed_tags || []).join(', ')
                      }
                    }
                  "
                >
                  分组范围
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="updatingUserId === u.id"
                  @click="toggleSubUserEnabled(u)"
                >
                  {{ u.enabled ? '禁用' : '启用' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  @click="
                    () => {
                      resetPassTargetId = resetPassTargetId === u.id ? null : u.id
                      resetPassValue = ''
                    }
                  "
                >
                  改密
                </button>
                <button type="button" class="btn btn-danger btn-xs" @click="removeSubUser(u)">
                  <Trash2 class="h-3 w-3" />
                </button>
              </div>
            </div>
            <div v-if="editScopeTargetId === u.id" class="mt-2 space-y-1.5 rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2">
              <div class="flex items-center gap-1.5">
                <input
                  v-model="editScopeTagsText"
                  class="input !h-7 flex-1 !bg-[var(--field-bg)] text-xs"
                  placeholder="逗号分隔允许访问的标签（留空 = 不限制全量可见）"
                />
                <button
                  type="button"
                  class="btn btn-primary btn-xs shrink-0"
                  :disabled="updatingUserId === u.id"
                  @click="submitEditSubUserScope(u)"
                >
                  保存范围
                </button>
              </div>
              <div v-if="allKnownAccountTags.length > 0" class="flex flex-wrap gap-1">
                <button
                  v-for="tg in allKnownAccountTags"
                  :key="tg"
                  type="button"
                  class="rounded-full border px-2 py-0.5 text-[10px] transition"
                  :class="
                    parseTagsCsv(editScopeTagsText).some((x) => x.toLowerCase() === tg.toLowerCase())
                      ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                      : 'border-[var(--line-subtle)] text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="editScopeTagsText = appendTagToInput(editScopeTagsText, tg)"
                >
                  #{{ tg }}
                </button>
              </div>
            </div>
            <div v-if="resetPassTargetId === u.id" class="mt-2 flex items-center gap-1.5">
              <input
                v-model="resetPassValue"
                type="password"
                class="input !h-7 !bg-[var(--surface)] text-xs"
                placeholder="输入新密码（至少 6 位）"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs shrink-0"
                :disabled="updatingUserId === u.id"
                @click="submitResetSubUserPassword(u)"
              >
                保存
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- 开放 API Key（Personal Access Token）管理 -->
      <div class="card space-y-3.5 p-5">
        <div class="flex items-start justify-between gap-2">
          <div class="flex items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <KeyRound class="h-4 w-4" />
            </div>
            <div>
              <h3 class="text-[14.5px] font-semibold text-slate-900">开放 API Key（自动化集成令牌）</h3>
              <p class="mt-0.5 text-xs text-slate-500">
                支持外部脚本 / n8n / ERP 通过 <code>X-API-Key</code> 或 <code>Authorization: Bearer tghub_...</code> 直接调用本系统全部 REST API，受角色与标签隔离约束。
              </p>
            </div>
          </div>
          <div class="flex shrink-0 items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              @click="
                () => {
                  apiDocsTab = 'curl'
                  showApiDocsModal = true
                }
              "
            >
              <Code2 class="h-3 w-3 text-[var(--accent)]" />
              接入文档
            </button>
            <span class="badge badge-blue tabular-nums">{{ apiKeys.length }} 个密钥</span>
          </div>
        </div>

        <div
          v-if="revealedPlaintextKey"
          class="space-y-2 rounded-[8px] border border-emerald-400/60 bg-emerald-50/80 p-3 text-xs text-emerald-900 dark:border-emerald-500/40 dark:bg-emerald-500/15 dark:text-emerald-100"
        >
          <div class="flex items-center justify-between gap-2 font-semibold">
            <span>新生成的 API Key「{{ revealedKeyName }}」（明文仅展示此一次，请立即保存）：</span>
            <button type="button" class="text-[11px] underline" @click="revealedPlaintextKey = ''">关闭提示</button>
          </div>
          <div class="flex items-center gap-2">
            <code class="mono flex-1 break-all rounded bg-white/80 px-2 py-1 text-[11.5px] text-slate-900 dark:bg-black/30 dark:text-emerald-100">
              {{ revealedPlaintextKey }}
            </code>
            <button type="button" class="btn btn-primary btn-xs shrink-0" @click="copyRevealedApiKey">
              <Copy class="h-3 w-3" />
              复制
            </button>
          </div>
        </div>

        <form class="surface-muted grid grid-cols-1 gap-2.5 p-3 sm:grid-cols-2" @submit.prevent="submitCreateApiKey">
          <input
            v-model="newKeyName"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="密钥名称（如：n8n 线索同步）"
          />
          <AppSelect
            v-model="newKeyRole"
            :options="[
              { value: 'operator', label: '运营员权限' },
              { value: 'support', label: '仅客服权限' },
              { value: 'admin', label: '超级管理员' },
            ]"
            surface="card"
          />
          <input
            v-if="newKeyRole !== 'admin'"
            v-model="newKeyTagsText"
            class="input !bg-[var(--surface)] text-xs sm:col-span-2"
            placeholder="限定可访问账号标签（逗号分隔，留空=全部账号）"
          />
          <div class="flex justify-end sm:col-span-2">
            <button type="submit" class="btn btn-primary btn-xs" :disabled="creatingApiKey">
              <Plus class="h-3.5 w-3.5" />
              {{ creatingApiKey ? '生成中…' : '签发新 API Key' }}
            </button>
          </div>
        </form>

        <div
          v-if="apiKeys.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] px-3.5 py-4 text-center text-xs text-[var(--muted)]"
        >
          暂无已签发的开放 API Key。服务端仅保存 SHA-256 哈希，安全防泄露。
        </div>
        <div v-else class="space-y-2">
          <div
            v-for="k in apiKeys"
            :key="k.id"
            class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2.5 text-xs"
            :class="!k.enabled ? 'opacity-60' : ''"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="font-semibold text-[var(--ink)]">{{ k.name }}</span>
                  <code class="mono rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)]">
                    {{ k.key_prefix }}…
                  </code>
                  <span class="badge badge-blue">{{ roleLabel(k.role) }}</span>
                  <span class="badge" :class="k.enabled ? 'badge-green' : 'badge-red'">
                    {{ k.enabled ? '启用' : '停用' }}
                  </span>
                </div>
                <div class="mt-1 flex flex-wrap items-center gap-2 text-[10.5px] text-[var(--muted)]">
                  <span>创建：{{ k.created_at }}</span>
                  <span>最近调用：{{ k.last_used_at || '尚未使用' }}</span>
                  <span v-if="k.allowed_tags && k.allowed_tags.length > 0" class="text-[var(--accent)]">
                    限 {{ k.allowed_tags.map((t) => `#${t}`).join(' ') }}
                  </span>
                </div>
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button type="button" class="btn btn-xs" @click="toggleApiKeyStatus(k)">
                  <Power class="h-3 w-3" />
                  {{ k.enabled ? '停用' : '启用' }}
                </button>
                <button type="button" class="btn btn-danger btn-xs" @click="removeApiKey(k)">
                  <Trash2 class="h-3 w-3" />
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>

      <div class="card space-y-3.5 p-5">
        <div class="flex items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <BellOff class="h-4 w-4" />
          </div>
          <div>
            <h3 class="text-[14.5px] font-semibold text-slate-900">静音归档 · 不归档白名单</h3>
            <p class="mt-0.5 text-xs text-slate-500">
              执行“全部静音并归档”时，下列群组/频道仍会被静音，但保留在主对话列表中（每行一个）。
            </p>
          </div>
        </div>
        <textarea
          v-model="exclText"
          rows="4"
          class="textarea mono text-xs"
          placeholder="@group_username&#10;https://t.me/+invite_hash"
        ></textarea>
      </div>

      <!-- MySQL / MariaDB Database Support -->
      <div class="card min-w-0 space-y-3.5 overflow-hidden p-5">
        <div class="flex items-start justify-between gap-2">
          <div class="flex min-w-0 flex-1 items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Database class="h-4 w-4" />
            </div>
            <div class="min-w-0 flex-1">
              <h3 class="text-[14.5px] font-semibold text-slate-900">MySQL / MariaDB 数据库支持</h3>
              <p class="mt-0.5 truncate text-xs text-slate-500" :title="store.dashboard?.db_label || 'SQLite'">
                当前存储：{{ store.dashboard?.db_label || 'SQLite（内置）' }}
              </p>
            </div>
          </div>
          <span v-if="isMysqlBackend" class="badge badge-green shrink-0">MySQL 运行中</span>
          <span v-else class="badge badge-slate shrink-0">SQLite 默认</span>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': mysqlInputMode === 'fields' }"
              @click="mysqlInputMode = 'fields'"
            >
              分项参数
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': mysqlInputMode === 'dsn' }"
              @click="mysqlInputMode = 'dsn'"
            >
              完整 DSN
            </button>
          </div>
          <div class="flex flex-wrap items-center gap-1.5">
            <button type="button" class="btn btn-xs" title="复制 utf8mb4 建库语句" @click="copyCreateDbSql">
              建库 SQL
            </button>
            <button type="button" class="btn btn-xs" @click="copyMysqlEnv">
              <Copy class="h-3 w-3" />
              复制 DSN
            </button>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="testingMysql"
              @click="runMysqlTest"
            >
              <Activity class="h-3 w-3" :class="{ 'animate-pulse': testingMysql }" />
              {{ testingMysql ? '测试中…' : '测试连通性' }}
            </button>
          </div>
        </div>

        <div v-if="mysqlInputMode === 'fields'" class="surface-muted grid grid-cols-2 gap-2.5 p-3">
          <div>
            <label class="mb-1 block text-[11px] font-medium text-slate-600">主机地址</label>
            <input v-model="mysqlHost" class="input mono text-xs" placeholder="127.0.0.1" />
          </div>
          <div>
            <label class="mb-1 block text-[11px] font-medium text-slate-600">端口</label>
            <input v-model.number="mysqlPort" type="number" min="1" max="65535" class="input tabular-nums text-xs" />
          </div>
          <div>
            <label class="mb-1 block text-[11px] font-medium text-slate-600">用户名</label>
            <input v-model="mysqlUser" class="input mono text-xs" placeholder="tgpanel" />
          </div>
          <div>
            <label class="mb-1 block text-[11px] font-medium text-slate-600">密码</label>
            <input v-model="mysqlPass" type="password" class="input text-xs" placeholder="数据库密码" />
          </div>
          <div class="col-span-2">
            <label class="mb-1 block text-[11px] font-medium text-slate-600">数据库名（需预先建库）</label>
            <input v-model="mysqlDb" class="input mono text-xs" placeholder="tg_panel" />
          </div>
        </div>
        <div v-else class="surface-muted p-3">
          <label class="mb-1 block text-[11px] font-medium text-slate-600">MySQL / MariaDB 连接地址</label>
          <input
            v-model="mysqlDsn"
            class="input mono text-xs"
            placeholder="mysql://tgpanel:password@127.0.0.1:3306/tg_panel"
          />
        </div>

        <div
          v-if="mysqlTestResult"
          class="flex items-center justify-between gap-2.5 rounded-[6px] px-3 py-2 text-xs"
          :class="
            mysqlTestResult.ok
              ? 'bg-[#dcf2e7] text-[#0a6b48] dark:bg-emerald-500/15 dark:text-emerald-200'
              : 'bg-[#fae2e4] text-[#b4222f] dark:bg-rose-500/15 dark:text-rose-200'
          "
        >
          <div class="flex items-center gap-2 min-w-0">
            <CheckCircle2 v-if="mysqlTestResult.ok" class="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
            <ShieldAlert v-else class="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
            <span class="break-all">{{ mysqlTestResult.message }}</span>
          </div>
          <span v-if="mysqlTestResult.latency_ms > 0" class="mono tabular-nums shrink-0 font-semibold">
            {{ mysqlTestResult.latency_ms }} ms
          </span>
        </div>

        <div
          v-if="isMysqlBackend && store.dashboard?.has_local_sqlite"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] bg-[var(--accent-soft)] px-3 py-2.5 text-xs"
        >
          <span class="text-[var(--ink)]">检测到数据目录存在旧版 SQLite 数据，可一键无损迁移到当前 MySQL。</span>
          <button
            type="button"
            class="btn btn-primary btn-xs shrink-0"
            :disabled="migratingSqlite"
            @click="runSqliteMigration"
          >
            <ArrowRightLeft class="h-3 w-3" />
            {{ migratingSqlite ? '导入中…' : '从 SQLite 一键导入' }}
          </button>
        </div>

        <p v-else class="text-[11.5px] leading-relaxed text-slate-500">
          在 <code class="mono text-slate-700">.env</code> 设置
          <code class="mono text-slate-700">DATABASE_URL=mysql://...</code>
          重启即可自动建表并切换，或使用
          <code class="mono text-slate-700">docker compose -f docker-compose.yml -f docker-compose.mysql.yml up -d</code>
          一键启动内置 MySQL 8.4。
        </p>
      </div>

      <!-- Storage Cache Maintenance & Full Database Backup -->
      <div class="card min-w-0 space-y-3.5 p-5">
        <div class="flex flex-wrap items-start justify-between gap-2">
          <div class="flex min-w-0 flex-1 items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <HardDrive class="h-4 w-4" />
            </div>
            <div class="min-w-0 flex-1">
              <h3 class="text-[14.5px] font-semibold text-slate-900">磁盘缓存维护与整库备份</h3>
              <p class="mt-0.5 text-xs text-slate-500">
                支持下载 {{ isMysqlBackend ? 'MySQL 全量快照' : 'SQLite 数据库' }}备份，或上传备份 ZIP 跨库恢复设置、模板、计划与防重账本。
              </p>
            </div>
          </div>
          <div class="flex shrink-0 items-center gap-1.5">
            <input
              ref="restoreInputRef"
              type="file"
              accept=".zip"
              class="hidden"
              @change="onRestoreFileSelected"
            />
            <button
              class="btn btn-xs"
              :disabled="restoringBackup"
              title="上传本系统导出的 SQLite 或 MySQL 备份 ZIP 进行一键恢复"
              @click="triggerRestoreUpload"
            >
              <Upload class="h-3 w-3" />
              {{ restoringBackup ? '恢复中…' : '上传恢复' }}
            </button>
            <button class="btn btn-primary btn-xs" @click="downloadBackup">
              <Download class="h-3 w-3" />
              下载备份
            </button>
          </div>
        </div>

        <div v-if="storageStats" class="surface-muted grid grid-cols-3 gap-2 p-3 text-center text-xs">
          <div>
            <div class="text-[11px] text-slate-500">媒体缓存</div>
            <div class="tabular-nums mt-0.5 font-semibold text-slate-900">
              {{ formatBytes(storageStats.media_cache_bytes) }}
            </div>
            <div class="tabular-nums text-[10.5px] text-slate-400">{{ storageStats.media_cache_files }} 文件</div>
          </div>
          <div>
            <div class="text-[11px] text-slate-500">上传资源</div>
            <div class="tabular-nums mt-0.5 font-semibold text-slate-900">
              {{ formatBytes(storageStats.uploads_bytes) }}
            </div>
            <div class="tabular-nums text-[10.5px] text-slate-400">{{ storageStats.uploads_files }} 文件</div>
          </div>
          <div>
            <div class="text-[11px] text-slate-500">数据库与日志</div>
            <div class="tabular-nums mt-0.5 font-semibold text-slate-900">
              {{ formatBytes(storageStats.db_bytes) }}
            </div>
            <div class="tabular-nums text-[10.5px] text-slate-400">
              {{ isMysqlBackend ? 'MySQL InnoDB' : 'SQLite + JSONL' }}
            </div>
          </div>
        </div>

        <div class="grid grid-cols-2 gap-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">缓存上限（MB）</label>
            <input v-model.number="draft.media_cache_max_mb" type="number" min="20" max="20480" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-slate-600">自动保留天数</label>
            <input v-model.number="draft.media_cache_max_days" type="number" min="1" max="365" class="input tabular-nums" />
          </div>
        </div>

        <!-- 7x24 高可用：容器重启自动续跑 & 每日滚动本地快照 -->
        <div class="surface-muted space-y-3 rounded-[6px] p-3 text-xs">
          <label class="flex cursor-pointer items-center justify-between gap-2">
            <div>
              <div class="font-semibold text-slate-800">容器重启 / 镜像升级自动续跑常驻任务</div>
              <div class="text-[11px] text-slate-500">
                优雅停机时自动登记运行中的私聊自动回复、群监控私信及无限循环群发，重启后 4 秒错峰恢复并告警
              </div>
            </div>
            <input v-model="draft.auto_resume_resident_tasks" type="checkbox" class="rounded" />
          </label>
          <div class="border-t border-[var(--line-subtle)] pt-2.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <label class="flex cursor-pointer items-center gap-2 font-semibold text-slate-800">
                <input v-model="draft.auto_backup_enabled" type="checkbox" class="rounded" />
                开启每日本地滚动自动备份
              </label>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="runningLocalBackup"
                @click="createLocalBackupNow"
              >
                {{ runningLocalBackup ? '生成中…' : '立即生成服务端快照' }}
              </button>
            </div>
            <div class="mt-2 grid grid-cols-2 gap-2.5">
              <div>
                <label class="mb-1 block text-[11px] text-slate-500">每日自动备份时刻</label>
                <input v-model="draft.auto_backup_time" type="time" class="input !h-8 !bg-[var(--surface)] text-xs" />
              </div>
              <div>
                <label class="mb-1 block text-[11px] text-slate-500">最多保留份数（1–30）</label>
                <input
                  v-model.number="draft.auto_backup_keep"
                  type="number"
                  min="1"
                  max="30"
                  class="input !h-8 !bg-[var(--surface)] text-xs tabular-nums"
                />
              </div>
            </div>
            <div v-if="localBackups.length > 0" class="mt-2.5 space-y-1.5 border-t border-[var(--line-subtle)] pt-2">
              <div class="text-[11px] font-medium text-slate-500">
                服务端本地快照（DATA_DIR/backups · {{ localBackups.length }} 份）
              </div>
              <div
                v-for="bak in localBackups"
                :key="bak.filename"
                class="flex flex-wrap items-center justify-between gap-2 rounded bg-[var(--surface)] px-2.5 py-1.5 text-[11.5px]"
              >
                <div class="min-w-0 flex-1">
                  <div class="mono truncate font-medium text-slate-800">{{ bak.filename }}</div>
                  <div class="tabular-nums text-[10.5px] text-slate-400">
                    {{ bak.created_at }} · {{ formatBytes(bak.size_bytes) }}
                  </div>
                </div>
                <div class="flex shrink-0 items-center gap-1">
                  <button type="button" class="btn btn-xs" @click="downloadLocalBackupFile(bak.filename)">下载</button>
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="busyBackupName === bak.filename"
                    @click="restoreLocalBackupFile(bak.filename)"
                  >
                    恢复
                  </button>
                  <button
                    type="button"
                    class="btn btn-danger btn-xs"
                    :disabled="busyBackupName === bak.filename"
                    @click="deleteLocalBackupFile(bak.filename)"
                  >
                    删
                  </button>
                </div>
              </div>
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-end gap-2">
          <button class="btn btn-xs" :disabled="cleaningCache" @click="runCleanStorage(false)">
            按策略清理过期缓存
          </button>
          <button class="btn btn-danger btn-xs" :disabled="cleaningCache" @click="runCleanStorage(true)">
            <Trash2 class="h-3 w-3" />
            清空全部媒体缓存
          </button>
        </div>
      </div>

      <div class="card space-y-3 p-5">
        <div class="flex items-center gap-2">
          <Server class="h-4 w-4 text-slate-400" />
          <h3 class="text-[14.5px] font-semibold text-slate-900">服务端运行信息</h3>
        </div>
        <div class="surface-muted divide-y divide-[var(--line-subtle)] px-3.5 text-xs">
          <div class="flex items-center justify-between py-2.5">
            <span class="text-slate-500">服务引擎版本</span>
            <span class="font-medium text-slate-800">v{{ store.dashboard?.version || '0.5.0' }} · Rust / Axum</span>
          </div>
          <div class="flex items-center justify-between gap-4 py-2.5">
            <span class="shrink-0 text-slate-500">存储引擎</span>
            <code
              class="mono truncate rounded bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]"
              :title="store.dashboard?.db_label || 'SQLite'"
            >
              {{ store.dashboard?.db_label || 'SQLite' }}
            </code>
          </div>
          <div class="flex items-center justify-between gap-4 py-2.5">
            <span class="shrink-0 text-slate-500">数据持久化目录</span>
            <code class="mono truncate rounded bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]">
              {{ store.dashboard?.data_dir || '/data' }}
            </code>
          </div>
          <div class="flex items-center justify-between py-2.5">
            <span class="text-slate-500">当前管理账号</span>
            <span class="font-medium text-slate-800">{{ store.username }}</span>
          </div>
        </div>
        <p class="text-[11.5px] leading-relaxed text-slate-400">
          运行任务期间请勿使用其他程序同时操作相同的
          <code class="mono text-slate-500">.session</code>
          文件，以免触发 Telegram <code class="mono text-slate-500">AUTH_KEY_DUPLICATED</code> 强制掉线。
        </p>
      </div>
    </div>

    <!-- 开放 API 与 Webhook HMAC 验签接入文档弹窗 -->
    <div
      v-if="showApiDocsModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="showApiDocsModal = false"
    >
      <div class="modal-panel max-h-[88dvh] w-full max-w-2xl space-y-4 overflow-y-auto p-6">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="flex items-center gap-1.5 text-[15.5px] font-semibold text-[var(--ink)]">
              <Code2 class="h-4.5 w-4.5 text-[var(--accent)]" />
              TG-Hub 开放 API 与 Webhook 自动化接入指南
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              支持通过 <code>X-API-Key</code> 或 <code>Authorization: Bearer</code> 从 n8n / Zapier / Python / ERP 自动化调度全站接口。
            </p>
          </div>
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': apiDocsTab === 'curl' }"
              @click="apiDocsTab = 'curl'"
            >
              REST API (cURL)
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': apiDocsTab === 'webhook' }"
              @click="apiDocsTab = 'webhook'"
            >
              Webhook HMAC 验签
            </button>
          </div>
        </div>

        <div v-if="apiDocsTab === 'curl'" class="space-y-2.5 text-xs">
          <div class="flex items-center justify-between">
            <span class="font-medium text-[var(--ink-secondary)]">常用自动化 cURL 调用示例（跨源调用已自动放行 CSRF 校验）：</span>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              @click="copyDocSnippet(apiCurlGuide, 'cURL 示例')"
            >
              <Copy class="h-3 w-3" />
              复制全部示例
            </button>
          </div>
          <pre class="mono overflow-x-auto whitespace-pre rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-[11.5px] leading-relaxed text-[var(--ink)]">{{ apiCurlGuide }}</pre>
        </div>

        <div v-else class="space-y-2.5 text-xs">
          <div class="flex items-center justify-between">
            <span class="font-medium text-[var(--ink-secondary)]">出站 JSON 事件请求头：<code>X-TGHub-Event</code> 与 <code>X-TGHub-Signature-256</code></span>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              @click="copyDocSnippet(webhookVerifyGuide, 'HMAC 验签代码')"
            >
              <Copy class="h-3 w-3" />
              复制验签代码
            </button>
          </div>
          <pre class="mono overflow-x-auto whitespace-pre rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-[11.5px] leading-relaxed text-[var(--ink)]">{{ webhookVerifyGuide }}</pre>
        </div>

        <div class="flex justify-end pt-1">
          <button type="button" class="btn" @click="showApiDocsModal = false">关闭</button>
        </div>
      </div>
    </div>
  </div>
</template>
