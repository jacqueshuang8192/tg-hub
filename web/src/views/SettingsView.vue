<script setup lang="ts">
/**
 * 系统设置视图：涵盖全局代理与测速、任务默认参数、告警通知测试、管理员在线改密、MySQL 连通/迁移、缓存清理及 ZIP 备份/跨库恢复。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  Activity,
  Bell,
  BellOff,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Clock,
  Copy,
  Database,
  Globe,
  History,
  KeyRound,
  Link2,
  RefreshCw,
  RotateCcw,
  Save,
  Send,
  Server,
  ShieldAlert,
  ShieldCheck,
  SlidersHorizontal,
  Sparkles,
  Trash2,
} from 'lucide-vue-next'
import {
  api,
  extractTelegramUsername,
  roleLabel,
  type AppSettings,
  type PendingAutoDeleteItem,
  type ProxyTestResult,
  type SystemMetricsSnapshot,
  type WebhookDeliveryRecord,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import SettingsDbBackupSection from '../components/settings/SettingsDbBackupSection.vue'
import SettingsRbacApiSection from '../components/settings/SettingsRbacApiSection.vue'
import { askConfirm, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

function jumpToOpsTab(
  tab: string,
  opts?: {
    botAllUnread?: boolean
    openRoleDrafts?: boolean
    openRoleDegraded?: boolean
    openUnmatched?: boolean
    openRelayHealth?: boolean
    openWriteBlocked?: boolean
    openCircuitBroken?: boolean
    openQuotaExhausted?: boolean
    openStandbyAccounts?: boolean
    openLeadsPool?: boolean
  },
) {
  if (opts?.botAllUnread) {
    store.botsPresetAction = { openChatInbox: true, chatInboxAllUnread: true }
  }
  if (opts?.openRoleDrafts) {
    store.rolesOpenDrafts = true
  }
  if (opts?.openRoleDegraded) {
    store.rolesPresetStatus = 'degraded'
  }
  if (opts?.openUnmatched) {
    store.autoReplyOpenUnmatched = true
  }
  if (opts?.openRelayHealth) {
    store.relayOpenSourceHealth = true
  }
  if (opts?.openWriteBlocked) {
    store.groupDirPresetFilter = { scope: 'write_blocked' }
  }
  if (opts?.openCircuitBroken) {
    store.tasksOpenSection = 'schedules'
    store.tasksSchedStatus = 'circuit_broken'
  }
  if (opts?.openQuotaExhausted) {
    store.accountsPresetFilter = { status: 'quota_exhausted' }
  }
  if (opts?.openStandbyAccounts) {
    store.accountsPresetFilter = { status: 'valid', sortBy: 'health_desc' }
  }
  if (opts?.openLeadsPool) {
    store.leadsPresetFilter = { tab: 'pool' }
  }
  emit('navigate', tab)
}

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
  auto_nurture_enabled: false,
  auto_nurture_tag: '孵化中',
  auto_nurture_graduate_days: 7,
  auto_nurture_graduate_tag: '已转正',
  auto_nurture_channels: ['@telegram', '@durov'],
  auto_nurture_daily_time: '11:00',
  proxy_auto_patrol_enabled: false,
  proxy_patrol_interval_mins: 60,
  proxy_auto_failover_enabled: false,
  proxy_failover_threshold: 2,
  daily_digest_enabled: false,
  daily_digest_time: '21:30',
  event_webhook_url: '',
  event_webhook_secret: '',
  event_webhook_events: [
    'inbound_dm',
    'lead_created',
    'lead_status_changed',
    'task_finished',
    'account_error',
    'follow_up_due',
    'omni_inbound_message',
    'omni_high_intent',
    'omni_csat_submitted',
    'omni_sla_overdue',
  ],
})
const exclText = ref('')
const nurtureChannelsText = ref('@telegram\n@durov')
const runningNurtureCheck = ref(false)
const runningProxyPatrol = ref(false)
const saving = ref(false)
const showEventWebhookPanel = ref(false)

type SettingsTabKey = 'network' | 'ai_notify' | 'storage' | 'security' | 'monitor'
const activeTab = ref<SettingsTabKey>('network')

function switchSettingsTab(tab: SettingsTabKey) {
  activeTab.value = tab
  if (tab === 'monitor') {
    showAutoDeleteDrawer.value = true
    if (pendingAutoDeletes.value.length === 0 && !loadingAutoDeletes.value) {
      void loadPendingAutoDeletes(true)
    }
  }
}
const testingNotify = ref(false)
const testingEventWebhook = ref(false)
const sendingDigest = ref(false)
const digestPreview = ref('')
const testingTranslate = ref(false)
const translateTestOutput = ref('')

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
  { key: 'proxy_auto_failover', label: '代理池坏代理自动热切换自愈 (proxy_auto_failover)' },
  { key: 'scheduled_job_circuit_breaker', label: '定时计划连败自动熔断暂停 (scheduled_job_circuit_breaker)' },
  { key: 'account_graduated', label: '新号养号毕业转正 (account_graduated)' },
  { key: 'follow_up_due', label: '客服回访提醒到期 (follow_up_due)' },
  { key: 'role_digest_draft_ready', label: '收集员早报待审草稿就绪 (role_digest_draft_ready)' },
  { key: 'role_digest_published', label: '收集员每日早报已发布 (role_digest_published)' },
  { key: 'bot_message', label: 'Bot 收到消息 (bot_message)' },
  { key: 'bot_callback', label: 'Bot 内联按钮回调 (bot_callback)' },
  { key: 'bot_join_request', label: 'Bot 收到入群/频道申请 (bot_join_request)' },
  { key: 'bot_inline_query', label: 'Bot 收到内联卡片查询 (bot_inline_query)' },
  { key: 'bot_antispam', label: 'Bot 群防广告拦截处罚 (bot_antispam)' },
  { key: 'bot_force_sub_verified', label: 'Bot 强制关注验证通过 (bot_force_sub_verified)' },
  { key: 'bot_captcha_verified', label: 'Bot 群新成员真人验证通过 (bot_captcha_verified)' },
  { key: 'bot_health_alert', label: 'Bot 定时巡检 Token/Webhook 异常告警 (bot_health_alert)' },
  { key: 'bot_business_connection', label: 'Bot Telegram Business 企业托管变更 (bot_business_connection)' },
  { key: 'bot_payment', label: 'Bot Telegram Stars 收款成交 (bot_payment)' },
  { key: 'omni_inbound_message', label: '全渠道社媒新来信 (omni_inbound_message)' },
  { key: 'omni_high_intent', label: '全渠道高意向询价/紧急投诉信号 (omni_high_intent)' },
  { key: 'omni_csat_submitted', label: '全渠道访客满意度评价提交 (omni_csat_submitted)' },
  { key: 'omni_sla_overdue', label: '全渠道客服 SLA 超时未回复告警 (omni_sla_overdue)' },
]

function toggleEventWebhookType(key: string) {
  const cur = new Set(draft.value.event_webhook_events || [])
  if (cur.has(key)) cur.delete(key)
  else cur.add(key)
  draft.value.event_webhook_events = Array.from(cur)
}

// 出站 JSON Webhook 投递流水状态与治理（状态/事件筛选、载荷展开复制、批量重放失败与清空）
const webhookLogs = ref<WebhookDeliveryRecord[]>([])
const showWebhookLogs = ref(false)
const loadingWebhookLogs = ref(false)
const replayingWebhookId = ref('')
const replayingFailedWebhooks = ref(false)
const clearingWebhookLogs = ref(false)
const webhookStatusFilter = ref<'all' | 'failed' | 'ok'>('all')
const webhookEventFilter = ref('')
const expandedWebhookId = ref('')

const pendingFailedWebhooksCount = computed(
  () => webhookLogs.value.filter((wl) => !wl.ok && !wl.replayed).length,
)

const webhookEventFilterOptions = computed(() => {
  const known = new Map<string, string>(EVENT_WEBHOOK_OPTIONS.map((o) => [o.key, o.label]))
  known.set('test', '联调测试事件 (test)')
  const extras = new Set<string>()
  for (const wl of webhookLogs.value) {
    if (wl.event && !known.has(wl.event)) extras.add(wl.event)
  }
  return [
    { value: '', label: '全部事件类型' },
    ...Array.from(known.entries()).map(([value, label]) => ({ value, label })),
    ...Array.from(extras).map((value) => ({ value, label: value })),
  ]
})

const filteredWebhookLogs = computed(() =>
  webhookLogs.value.filter((wl) => {
    if (webhookStatusFilter.value === 'failed' && (wl.ok || wl.replayed)) return false
    if (webhookStatusFilter.value === 'ok' && !wl.ok) return false
    if (webhookEventFilter.value && wl.event !== webhookEventFilter.value) return false
    return true
  }),
)

function toggleWebhookPayload(id: string) {
  expandedWebhookId.value = expandedWebhookId.value === id ? '' : id
}

function formatWebhookPayload(data: Record<string, any>): string {
  try {
    return JSON.stringify(data ?? {}, null, 2)
  } catch {
    return String(data ?? '')
  }
}

async function copyWebhookPayload(wl: WebhookDeliveryRecord) {
  try {
    await navigator.clipboard.writeText(formatWebhookPayload(wl.data))
    toast(`已复制事件 ${wl.event} 的 JSON 载荷`, 'success')
  } catch {
    toast('复制失败，请手动展开选中复制', 'error')
  }
}

let isUnmounted = false
let webhookLoadSeq = 0
let autoDeleteLoadSeq = 0
let metricsLoadSeq = 0
let proxyTestSeq = 0
const isWebhookBusy = computed(
  () => Boolean(replayingWebhookId.value) || replayingFailedWebhooks.value || clearingWebhookLogs.value,
)

async function loadWebhookLogs(silent = false) {
  const seq = ++webhookLoadSeq
  loadingWebhookLogs.value = true
  try {
    const rows = await api.listEventWebhookLogs()
    if (isUnmounted || seq !== webhookLoadSeq) return
    webhookLogs.value = rows
  } catch (e: any) {
    if (!isUnmounted && seq === webhookLoadSeq && !silent) {
      toast(e?.message || '加载 Webhook 投递流水失败', 'error')
    }
  } finally {
    if (seq === webhookLoadSeq) loadingWebhookLogs.value = false
  }
}

async function replayWebhookLog(id: string) {
  if (isWebhookBusy.value) return
  replayingWebhookId.value = id
  try {
    const res = await api.replayEventWebhookLog(id)
    if (isUnmounted) return
    toast(res.message || '已重新投递该事件', 'success')
    await loadWebhookLogs(true)
    if (!isUnmounted && isAdmin.value) loadSystemMetrics(true)
  } catch (e: any) {
    if (isUnmounted) return
    toast(e?.message || '重试投递失败', 'error')
    await loadWebhookLogs(true)
    if (!isUnmounted && isAdmin.value) loadSystemMetrics(true)
  } finally {
    replayingWebhookId.value = ''
  }
}

async function replayAllFailedWebhooks() {
  if (isWebhookBusy.value || pendingFailedWebhooksCount.value === 0) return
  const targetIds = webhookEventFilter.value
    ? webhookLogs.value
        .filter((wl) => !wl.ok && !wl.replayed && wl.event === webhookEventFilter.value)
        .map((wl) => wl.id)
    : []
  const count = webhookEventFilter.value ? targetIds.length : pendingFailedWebhooksCount.value
  if (count === 0) {
    toast('当前筛选下没有待补发的失败事件', 'info')
    return
  }
  replayingFailedWebhooks.value = true
  try {
    const ok = await askConfirm({
      title: '批量重放失败 Webhook 事件',
      message: `将按原事件发生顺序（旧 → 新）向当前已保存的 Webhook URL 补发 ${count} 条未恢复的失败记录；若连续失败 3 次将自动熔断停止。确认继续？`,
      confirmText: '开始批量补发',
    })
    if (!ok || isUnmounted) return
    const res = await api.replayFailedEventWebhookLogs(targetIds)
    if (isUnmounted) return
    toast(res.message || `已尝试补发 ${res.attempted} 条`, res.ok ? 'success' : 'error')
    await loadWebhookLogs(true)
    if (!isUnmounted && isAdmin.value) loadSystemMetrics(true)
  } catch (e: any) {
    if (isUnmounted) return
    toast(e?.message || '批量重放失败', 'error')
    await loadWebhookLogs(true)
    if (!isUnmounted && isAdmin.value) loadSystemMetrics(true)
  } finally {
    if (!isUnmounted) replayingFailedWebhooks.value = false
  }
}

async function clearAllWebhookLogs() {
  if (isWebhookBusy.value || webhookLogs.value.length === 0) return
  clearingWebhookLogs.value = true
  try {
    const ok = await askConfirm({
      title: '清空 Webhook 投递流水',
      message: `将清空内存中的全部 ${webhookLogs.value.length} 条出站 JSON 事件投递记录（仅影响流水展示与重放队列，不改动 Webhook 配置）。确认清空？`,
      confirmText: '确认清空',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.clearEventWebhookLogs()
    if (isUnmounted) return
    ++webhookLoadSeq
    loadingWebhookLogs.value = false
    webhookLogs.value = []
    expandedWebhookId.value = ''
    webhookStatusFilter.value = 'all'
    webhookEventFilter.value = ''
    toast(`已清空 ${res.cleared} 条 Webhook 投递流水`, 'success')
    if (isAdmin.value) loadSystemMetrics(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空投递流水失败', 'error')
  } finally {
    if (!isUnmounted) clearingWebhookLogs.value = false
  }
}

async function sendTestEventWebhook() {
  if (testingEventWebhook.value) return
  testingEventWebhook.value = true
  try {
    const res = await api.testEventWebhook({
      event_webhook_url: draft.value.event_webhook_url,
      event_webhook_secret: draft.value.event_webhook_secret,
    })
    if (isUnmounted) return
    toast(res.message || '出站 JSON 事件 Webhook 测试成功', 'success')
    await loadWebhookLogs(true)
  } catch (e: any) {
    if (isUnmounted) return
    toast(e?.message || '事件 Webhook 测试失败', 'error')
    await loadWebhookLogs(true)
  } finally {
    testingEventWebhook.value = false
  }
}

function toggleNotifyEvent(key: string) {
  const cur = new Set(draft.value.notify_events || [])
  if (cur.has(key)) cur.delete(key)
  else cur.add(key)
  draft.value.notify_events = Array.from(cur)
}

async function sendTestNotify() {
  if (testingNotify.value) return
  testingNotify.value = true
  try {
    const res = await api.testNotification({
      notify_webhook_url: draft.value.notify_webhook_url,
      notify_tg_bot_token: draft.value.notify_tg_bot_token,
      notify_tg_chat_id: draft.value.notify_tg_chat_id,
    })
    if (!isUnmounted) toast(res.message, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '测试推送失败', 'error')
  } finally {
    if (!isUnmounted) testingNotify.value = false
  }
}

async function sendDailyDigestNow() {
  if (sendingDigest.value) return
  sendingDigest.value = true
  digestPreview.value = ''
  try {
    const res = await api.sendDailyDigest({
      notify_webhook_url: draft.value.notify_webhook_url,
      notify_tg_bot_token: draft.value.notify_tg_bot_token,
      notify_tg_chat_id: draft.value.notify_tg_chat_id,
    })
    if (isUnmounted) return
    digestPreview.value = `${res.title}\n${res.preview}`
    toast(res.message || '每日运营战报已推送', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '推送运营战报失败', 'error')
  } finally {
    if (!isUnmounted) sendingDigest.value = false
  }
}

async function runTranslateTest() {
  if (testingTranslate.value) return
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
    if (isUnmounted) return
    translateTestOutput.value = res.translated
    toast(res.message || '翻译测试成功', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '翻译测试失败', 'error')
  } finally {
    if (!isUnmounted) testingTranslate.value = false
  }
}

// 运行时监控遥测与 Prometheus 采集配置 + 群发待自毁队列治理（仅 admin 可见）
const systemMetrics = ref<SystemMetricsSnapshot | null>(null)
const loadingMetrics = ref(false)
const showAutoDeleteDrawer = ref(false)
const pendingAutoDeletes = ref<PendingAutoDeleteItem[]>([])
const loadingAutoDeletes = ref(false)
const cancellingAutoDeletes = ref(false)
const selectedAutoDeleteKeys = ref<Set<string>>(new Set())

function autoDeleteKey(it: PendingAutoDeleteItem): string {
  return `${it.account_id}:${it.group_id}:${it.msg_id}`
}

const allAutoDeletesSelected = computed(
  () =>
    pendingAutoDeletes.value.length > 0 &&
    pendingAutoDeletes.value.every((it) => selectedAutoDeleteKeys.value.has(autoDeleteKey(it))),
)

function toggleAutoDeleteSelect(it: PendingAutoDeleteItem) {
  const k = autoDeleteKey(it)
  const next = new Set(selectedAutoDeleteKeys.value)
  if (next.has(k)) next.delete(k)
  else next.add(k)
  selectedAutoDeleteKeys.value = next
}

function toggleSelectAllAutoDeletes() {
  if (allAutoDeletesSelected.value) {
    selectedAutoDeleteKeys.value = new Set()
  } else {
    selectedAutoDeleteKeys.value = new Set(pendingAutoDeletes.value.map(autoDeleteKey))
  }
}

function formatRemainingTime(secs: number): string {
  if (secs <= 0) return '即将撤回'
  const h = Math.floor(secs / 3600)
  const m = Math.floor((secs % 3600) / 60)
  const s = secs % 60
  if (h > 0) return `${h}h ${m}m 后`
  if (m > 0) return `${m}m ${s}s 后`
  return `${s}s 后`
}

async function loadPendingAutoDeletes(silent = false) {
  const seq = ++autoDeleteLoadSeq
  loadingAutoDeletes.value = true
  try {
    const rows = await api.listPendingAutoDeletes()
    if (isUnmounted || seq !== autoDeleteLoadSeq) return
    pendingAutoDeletes.value = rows
    const valid = new Set(pendingAutoDeletes.value.map(autoDeleteKey))
    selectedAutoDeleteKeys.value = new Set(
      Array.from(selectedAutoDeleteKeys.value).filter((k) => valid.has(k)),
    )
    if (systemMetrics.value) {
      systemMetrics.value.pending_auto_deletes = pendingAutoDeletes.value.length
    }
  } catch (e: any) {
    if (!isUnmounted && seq === autoDeleteLoadSeq && !silent) toast(e?.message || '加载待自毁队列失败', 'error')
  } finally {
    if (!isUnmounted && seq === autoDeleteLoadSeq) loadingAutoDeletes.value = false
  }
}

async function cancelSingleAutoDelete(it: PendingAutoDeleteItem) {
  if (cancellingAutoDeletes.value) return
  cancellingAutoDeletes.value = true
  try {
    const res = await api.cancelPendingAutoDeletes({
      items: [{ account_id: it.account_id, group_id: it.group_id, msg_id: it.msg_id }],
    })
    if (isUnmounted) return
    toast(
      res.removed > 0
        ? `已取消「${it.group_title}」#${it.msg_id} 的定时撤回（消息将永久保留）`
        : '该条目已执行或不在队列中',
      'success',
    )
    await loadPendingAutoDeletes(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '取消定时自毁失败', 'error')
  } finally {
    if (!isUnmounted) cancellingAutoDeletes.value = false
  }
}

async function cancelSelectedAutoDeletes() {
  if (cancellingAutoDeletes.value || selectedAutoDeleteKeys.value.size === 0) return
  const targets = pendingAutoDeletes.value.filter((it) =>
    selectedAutoDeleteKeys.value.has(autoDeleteKey(it)),
  )
  if (targets.length === 0) return
  cancellingAutoDeletes.value = true
  try {
    const ok = await askConfirm({
      title: `批量取消 ${targets.length} 条定时自毁`,
      message: `确认取消已勾选的 ${targets.length} 条群发定时自毁计划？取消后这些已发出的群消息将保留在目标群中不被自动撤回。`,
      confirmText: '确认取消自毁',
    })
    if (!ok || isUnmounted) return
    const res = await api.cancelPendingAutoDeletes({
      items: targets.map((it) => ({
        account_id: it.account_id,
        group_id: it.group_id,
        msg_id: it.msg_id,
      })),
    })
    if (isUnmounted) return
    selectedAutoDeleteKeys.value = new Set()
    toast(`已批量取消 ${res.removed} 条定时自毁计划（剩余 ${res.remaining} 条）`, 'success')
    await loadPendingAutoDeletes(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量取消失败', 'error')
  } finally {
    if (!isUnmounted) cancellingAutoDeletes.value = false
  }
}

async function clearAllAutoDeletes() {
  if (cancellingAutoDeletes.value || pendingAutoDeletes.value.length === 0) return
  cancellingAutoDeletes.value = true
  try {
    const ok = await askConfirm({
      title: '清空全部群发待自毁队列',
      message: `确认清空队列中全部 ${pendingAutoDeletes.value.length} 条待撤回消息？清空后所有已发广告消息将保留在群内不再自动撤回。`,
      confirmText: '确认清空队列',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.cancelPendingAutoDeletes({ clear_all: true })
    if (isUnmounted) return
    ++autoDeleteLoadSeq
    loadingAutoDeletes.value = false
    selectedAutoDeleteKeys.value = new Set()
    pendingAutoDeletes.value = []
    if (systemMetrics.value) systemMetrics.value.pending_auto_deletes = 0
    toast(`已清空全部 ${res.removed} 条待自毁记录`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空队列失败', 'error')
  } finally {
    if (!isUnmounted) cancellingAutoDeletes.value = false
  }
}

async function loadSystemMetrics(silent = false) {
  const seq = ++metricsLoadSeq
  loadingMetrics.value = true
  try {
    const res = await api.getSystemMetrics()
    if (isUnmounted || seq !== metricsLoadSeq) return
    systemMetrics.value = res
  } catch (e: any) {
    if (!isUnmounted && seq === metricsLoadSeq && !silent) toast(e?.message || '加载系统运行遥测失败', 'error')
  } finally {
    if (!isUnmounted && seq === metricsLoadSeq) loadingMetrics.value = false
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
- job_name: 'asp'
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

function onGlobalKeydown(e: KeyboardEvent) {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 's') {
    if (store.confirmDialog) return
    if (isAdmin.value && hasUnsavedChanges.value && !saving.value) {
      e.preventDefault()
      void save()
    }
  }
}

const rbacApiSectionRef = ref<InstanceType<typeof SettingsRbacApiSection> | null>(null)

function onDataRestored() {
  if (!isAdmin.value) return
  void loadSystemMetrics(true)
  void loadPendingAutoDeletes(true)
  void loadWebhookLogs(true)
  void rbacApiSectionRef.value?.reloadApiKeys?.()
}

onMounted(() => {
  window.addEventListener('keydown', onGlobalKeydown)
  if (store.role === 'admin') {
    loadSystemMetrics(true)
    loadWebhookLogs(true)
  }
})

onBeforeUnmount(() => {
  isUnmounted = true
  window.removeEventListener('keydown', onGlobalKeydown)
  webhookLoadSeq += 1
  autoDeleteLoadSeq += 1
  metricsLoadSeq += 1
  proxyTestSeq += 1
})

const isAdmin = computed(() => store.role === 'admin')

watch(
  () => store.settingsOpenTab,
  (target) => {
    if (!target) return
    const safeTarget: SettingsTabKey =
      !isAdmin.value && (target === 'storage' || target === 'monitor') ? 'security' : target
    switchSettingsTab(safeTarget)
    store.settingsOpenTab = ''
  },
  { immediate: true },
)

// Proxy test state
const testingProxy = ref(false)
const testResult = ref<ProxyTestResult | null>(null)

// Change admin password state
const curPass = ref('')
const newPass = ref('')
const confirmPass = ref('')
const changingPass = ref(false)

let settingsSyncedOnce = false
let lastSyncedComparable = ''

function cloneSettings(s: AppSettings): AppSettings {
  return {
    ...s,
    archive_exclusions: [...(s.archive_exclusions || [])],
    notify_events: [...(s.notify_events || [])],
    event_webhook_events: [...(s.event_webhook_events || [])],
    auto_nurture_channels: [...(s.auto_nurture_channels || ['@telegram', '@durov'])],
  }
}

function parseOptionalNum(v: unknown): number | null {
  if (v === '' || v === null || v === undefined) return null
  const n = Number(v)
  return Number.isFinite(n) && n > 0 ? Math.floor(n) : null
}

function normalizeSettingsComparable(s: AppSettings, exclusions: string[], nurtureChans?: string[]): string {
  return JSON.stringify({
    ...s,
    group_interval_max: parseOptionalNum(s.group_interval_max),
    send_interval_max: parseOptionalNum(s.send_interval_max),
    notify_events: [...(s.notify_events || [])].sort(),
    event_webhook_events: [...(s.event_webhook_events || [])].sort(),
    archive_exclusions: exclusions,
    auto_nurture_channels: nurtureChans ?? [...(s.auto_nurture_channels || [])],
  })
}

watch(
  () => store.settings,
  (s) => {
    if (!s) return
    if (settingsSyncedOnce && lastSyncedComparable) {
      const curExcl = exclText.value
        .split('\n')
        .map((x) => x.trim())
        .filter(Boolean)
      const curNur = nurtureChannelsText.value
        .split(/\r?\n/)
        .map((x) => x.trim())
        .filter(Boolean)
      const draftHasLocalEdits = normalizeSettingsComparable(draft.value, curExcl, curNur) !== lastSyncedComparable
      if (draftHasLocalEdits) return
    }
    draft.value = cloneSettings(s)
    exclText.value = (s.archive_exclusions || []).join('\n')
    nurtureChannelsText.value = (s.auto_nurture_channels?.length ? s.auto_nurture_channels : ['@telegram', '@durov']).join('\n')
    const baseExcl = (s.archive_exclusions || []).map((x) => x.trim()).filter(Boolean)
    const baseNur = (s.auto_nurture_channels || []).map((x) => x.trim()).filter(Boolean)
    lastSyncedComparable = normalizeSettingsComparable(s, baseExcl, baseNur)
    settingsSyncedOnce = true
  },
  { immediate: true },
)

const hasUnsavedChanges = computed(() => {
  if (!isAdmin.value || !store.settings) return false
  const curExcl = exclText.value
    .split('\n')
    .map((x) => x.trim())
    .filter(Boolean)
  const curNur = nurtureChannelsText.value
    .split(/\r?\n/)
    .map((x) => x.trim())
    .filter(Boolean)
  const baseExcl = (store.settings.archive_exclusions || []).map((x) => x.trim()).filter(Boolean)
  const baseNur = (store.settings.auto_nurture_channels || []).map((x) => x.trim()).filter(Boolean)
  return (
    normalizeSettingsComparable(draft.value, curExcl, curNur) !==
    normalizeSettingsComparable(store.settings, baseExcl, baseNur)
  )
})

function discardChanges() {
  if (!store.settings) return
  draft.value = cloneSettings(store.settings)
  exclText.value = (store.settings.archive_exclusions || []).join('\n')
  nurtureChannelsText.value = (store.settings.auto_nurture_channels?.length ? store.settings.auto_nurture_channels : ['@telegram', '@durov']).join('\n')
  const baseExcl = (store.settings.archive_exclusions || []).map((x) => x.trim()).filter(Boolean)
  const baseNur = (store.settings.auto_nurture_channels || []).map((x) => x.trim()).filter(Boolean)
  lastSyncedComparable = normalizeSettingsComparable(store.settings, baseExcl, baseNur)
  ++proxyTestSeq
  testingProxy.value = false
  testResult.value = null
  toast('已还原为上次保存的配置', 'info')
}

const currentNurtureAccountsCount = computed(() => {
  const ntag = String(draft.value.auto_nurture_tag || '孵化中').trim().replace(/^#/, '').toLowerCase()
  if (!ntag) return 0
  return store.accounts.filter((a) =>
    (a.tags || []).some((t) => t.trim().replace(/^#/, '').toLowerCase() === ntag),
  ).length
})

function normalizeNurturePublicChannel(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed) return null
  const u = extractTelegramUsername(trimmed, { strictNoTrailingUnderscore: true })
  return u ? `@${u}` : null
}

const nurtureChannelAudit = computed(() => {
  const rawLines = nurtureChannelsText.value
    .split(/\r?\n/)
    .map((x) => x.trim())
    .filter(Boolean)
  const seen = new Set<string>()
  let valid = 0
  let duplicates = 0
  const invalid: string[] = []
  for (const line of rawLines) {
    const norm = normalizeNurturePublicChannel(line)
    if (!norm) {
      invalid.push(line)
      continue
    }
    const key = norm.toLowerCase()
    if (seen.has(key)) duplicates += 1
    else {
      seen.add(key)
      valid += 1
    }
  }
  return { total: rawLines.length, valid, duplicates, invalid }
})

function cleanNurtureChannels() {
  const seen = new Set<string>()
  const kept: string[] = []
  for (const raw of nurtureChannelsText.value.split(/\r?\n/)) {
    const norm = normalizeNurturePublicChannel(raw)
    if (!norm) continue
    const key = norm.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    kept.push(norm)
  }
  nurtureChannelsText.value = (kept.length > 0 ? kept : ['@telegram', '@durov']).join('\n')
  toast(`已清洗去重并保留 ${kept.length || 2} 个有效公开频道`, 'success')
}

const nurtureTagConflict = computed(() => {
  const a = String(draft.value.auto_nurture_tag || '').trim().replace(/^#+/, '').trim().toLowerCase()
  const b = String(draft.value.auto_nurture_graduate_tag || '').trim().replace(/^#+/, '').trim().toLowerCase()
  return Boolean(a && b && a === b)
})

async function triggerManualNurtureCheck(triggerWarmup: boolean) {
  if (runningNurtureCheck.value) return
  runningNurtureCheck.value = true
  try {
    const res = await api.runAccountNurtureCheck(triggerWarmup)
    if (isUnmounted) return
    const gradNote = res.graduated_count > 0 ? `已转正毕业 ${res.graduated_count} 个号` : '暂无满天可毕业账号'
    const wuNote = res.warmup_task_id ? `，并启动渐进养号（浏览 ${res.stage_channels} 频道 / 表态 ${res.stage_react_prob}%）` : ''
    toast(`新号孵化验收完成：${gradNote}，当前仍在孵化 ${res.remaining_nurture_count} 个${wuNote}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '触发新号孵化验收失败', 'error')
  } finally {
    if (!isUnmounted) runningNurtureCheck.value = false
  }
}

async function triggerManualProxyPatrol() {
  if (runningProxyPatrol.value) return
  runningProxyPatrol.value = true
  try {
    const res = await api.patrolProxiesNow({
      auto_failover: Boolean(draft.value.proxy_auto_failover_enabled),
      failover_threshold: Math.max(1, Math.min(5, Number(draft.value.proxy_failover_threshold) || 2)),
    })
    if (isUnmounted) return
    const migNote =
      res.migrated_accounts > 0 ? `，已自动热切换 ${res.migrated_accounts} 个受影响账号` : ''
    toast(
      `代理池巡检完成：共 ${res.total} 条（健康 ${res.ok_count} · 失效 ${res.fail_count} · 连续失联达阈值 ${res.tripped_count} 条）${migNote}`,
      res.fail_count > 0 ? 'info' : 'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '触发代理池巡检失败', 'error')
  } finally {
    if (!isUnmounted) runningProxyPatrol.value = false
  }
}

function safeNonNegInt(v: unknown, fallback = 0, max = 100000): number {
  if (v === '' || v === null || v === undefined) return fallback
  if (typeof v === 'string' && !v.trim()) return fallback
  const n = Number(v)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(0, Math.floor(n)))
}

async function save() {
  if (saving.value) return
  const rawPort = Number(draft.value.proxy_port)
  if (draft.value.proxy_mode === 'proxy') {
    if (!String(draft.value.proxy_host || '').trim()) {
      return toast('已启用代理模式，请填写代理主机地址', 'error')
    }
    if (!Number.isInteger(rawPort) || rawPort < 1 || rawPort > 65535) {
      return toast('代理端口需为 1–65535 之间的整数', 'error')
    }
  }
  const safePort = Number.isInteger(rawPort) && rawPort >= 1 && rawPort <= 65535 ? rawPort : 1080
  const sendInterval = Math.floor(Number(draft.value.send_interval))
  if (!Number.isFinite(sendInterval) || sendInterval < 1) {
    return toast('群发单条间隔不能小于 1 秒', 'error')
  }
  const groupInterval = safeNonNegInt(draft.value.group_interval, 10, 86400)
  const groupMax = parseOptionalNum(draft.value.group_interval_max)
  const sendMax = parseOptionalNum(draft.value.send_interval_max)
  if (groupMax !== null && groupMax < groupInterval) {
    return toast('加群随机上限不能小于加群间隔', 'error')
  }
  if (sendMax !== null && sendMax < sendInterval) {
    return toast('群发随机上限不能小于群发单条间隔', 'error')
  }
  const quotaPct = Math.floor(Number(draft.value.new_account_quota_percent))
  if (!Number.isFinite(quotaPct) || quotaPct < 10 || quotaPct > 100) {
    return toast('新号保护配额折算比例需在 10%–100% 之间', 'error')
  }
  const keepBackups = Math.floor(Number(draft.value.auto_backup_keep))
  if (!Number.isFinite(keepBackups) || keepBackups < 1 || keepBackups > 30) {
    return toast('本地滚动备份保留份数需在 1–30 份之间', 'error')
  }
  const cacheMb = Math.floor(Number(draft.value.media_cache_max_mb))
  if (!Number.isFinite(cacheMb) || cacheMb < 20 || cacheMb > 51200) {
    return toast('媒体缓存上限需在 20–51200 MB 之间', 'error')
  }
  const cacheDays = Math.floor(Number(draft.value.media_cache_max_days))
  if (!Number.isFinite(cacheDays) || cacheDays < 1 || cacheDays > 365) {
    return toast('媒体缓存保留天数需在 1–365 天之间', 'error')
  }
  saving.value = true
  try {
    const payload: AppSettings = {
      ...draft.value,
      proxy_host: String(draft.value.proxy_host || '').trim(),
      proxy_port: safePort,
      account_interval: safeNonNegInt(draft.value.account_interval, 3, 86400),
      group_interval: groupInterval,
      group_interval_max: groupMax,
      send_interval: sendInterval,
      send_interval_max: sendMax,
      send_rounds: safeNonNegInt(draft.value.send_rounds, 1, 10000),
      round_interval: safeNonNegInt(draft.value.round_interval, 60, 86400),
      username_length: Math.max(5, Math.min(32, safeNonNegInt(draft.value.username_length, 10, 32))),
      media_cache_max_mb: cacheMb,
      media_cache_max_days: cacheDays,
      auto_backup_keep: keepBackups,
      global_daily_direct_limit: safeNonNegInt(draft.value.global_daily_direct_limit, 0, 100000),
      global_daily_broadcast_limit: safeNonNegInt(draft.value.global_daily_broadcast_limit, 0, 100000),
      global_daily_join_limit: safeNonNegInt(draft.value.global_daily_join_limit, 0, 10000),
      global_daily_invite_limit: safeNonNegInt(draft.value.global_daily_invite_limit, 0, 10000),
      new_account_protect_days: safeNonNegInt(draft.value.new_account_protect_days, 0, 365),
      new_account_quota_percent: quotaPct,
      auto_nurture_enabled: Boolean(draft.value.auto_nurture_enabled),
      auto_nurture_tag: String(draft.value.auto_nurture_tag || '孵化中').trim() || '孵化中',
      auto_nurture_graduate_days: Math.max(1, Math.min(90, safeNonNegInt(draft.value.auto_nurture_graduate_days, 7, 90))),
      auto_nurture_graduate_tag: String(draft.value.auto_nurture_graduate_tag || '').trim(),
      auto_nurture_daily_time: String(draft.value.auto_nurture_daily_time || '11:00').trim() || '11:00',
      auto_nurture_channels: nurtureChannelsText.value
        .split(/\r?\n/)
        .map((x) => x.trim())
        .filter(Boolean),
      proxy_auto_patrol_enabled: Boolean(draft.value.proxy_auto_patrol_enabled),
      proxy_patrol_interval_mins: Math.max(
        15,
        Math.min(1440, safeNonNegInt(draft.value.proxy_patrol_interval_mins, 60, 1440)),
      ),
      proxy_auto_failover_enabled: Boolean(draft.value.proxy_auto_failover_enabled),
      proxy_failover_threshold: Math.max(
        1,
        Math.min(5, safeNonNegInt(draft.value.proxy_failover_threshold, 2, 5)),
      ),
      notify_events: [...(draft.value.notify_events || [])],
      event_webhook_events: [...(draft.value.event_webhook_events || [])],
      archive_exclusions: exclText.value
        .split('\n')
        .map((x) => x.trim())
        .filter(Boolean),
    }
    const saved = await api.saveSettings(payload)
    if (isUnmounted) return
    store.settings = saved
    draft.value = cloneSettings(saved)
    exclText.value = (saved.archive_exclusions || []).join('\n')
    const baseExcl = (saved.archive_exclusions || []).map((x) => x.trim()).filter(Boolean)
    lastSyncedComparable = normalizeSettingsComparable(saved, baseExcl)
    settingsSyncedOnce = true
    toast('全局设置已保存，对下一次启动的任务生效', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存失败', 'error')
  } finally {
    if (!isUnmounted) saving.value = false
  }
}

function setProxyMode(mode: 'direct' | 'proxy') {
  draft.value.proxy_mode = mode
  ++proxyTestSeq
  testingProxy.value = false
  testResult.value = null
}

async function runProxyTest() {
  if (testingProxy.value) return
  const isProxyMode = draft.value.proxy_mode === 'proxy'
  let safePort = 1080
  if (isProxyMode) {
    if (!String(draft.value.proxy_host || '').trim()) {
      return toast('请先填写代理主机地址再测试连通性', 'error')
    }
    const port = Number(draft.value.proxy_port)
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      return toast('代理端口需为 1–65535 之间的整数', 'error')
    }
    safePort = port
  }
  const seq = ++proxyTestSeq
  testingProxy.value = true
  testResult.value = null
  try {
    const res = await api.testProxy({
      mode: isProxyMode ? 'proxy' : 'direct',
      proxy_type: draft.value.proxy_type,
      addr: isProxyMode ? String(draft.value.proxy_host || '').trim() : '',
      port: safePort,
      username: isProxyMode ? draft.value.proxy_user : '',
      password: isProxyMode ? draft.value.proxy_pass : '',
    })
    if (isUnmounted || seq !== proxyTestSeq) return
    testResult.value = res
  } catch (e: any) {
    if (isUnmounted || seq !== proxyTestSeq) return
    testResult.value = {
      ok: false,
      latency_ms: 0,
      target: 'Telegram DC2',
      message: e?.message || '测速失败',
    }
  } finally {
    if (!isUnmounted && seq === proxyTestSeq) testingProxy.value = false
  }
}

async function submitPasswordChange() {
  if (changingPass.value) return
  if (!curPass.value) return toast('请输入当前密码', 'error')
  if (newPass.value.trim().length < 6) return toast('新密码长度至少 6 位', 'error')
  if (newPass.value !== confirmPass.value) return toast('两次输入的新密码不一致', 'error')
  changingPass.value = true
  try {
    const res = await api.changePassword(curPass.value, newPass.value.trim())
    if (isUnmounted) return
    store.isDefaultPassword = res.is_default_password
    curPass.value = ''
    newPass.value = ''
    confirmPass.value = ''
    toast('后台登录密码已更新并立即生效（无需重启容器）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '修改密码失败', 'error')
  } finally {
    if (!isUnmounted) changingPass.value = false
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

  <div v-else class="space-y-4">
    <!-- 顶部粘性设置分区导航栏 + 跨页签全局保存条 -->
    <div
      class="sticky top-2 z-20 flex flex-wrap items-center justify-between gap-2.5 rounded-[12px] border px-3.5 py-2.5 shadow-sm backdrop-blur transition-colors"
      :class="
        hasUnsavedChanges
          ? 'border-amber-400/70 bg-amber-50/95 dark:border-amber-500/40 dark:bg-amber-950/90'
          : 'border-[var(--line-subtle)] bg-[var(--surface-glass)]'
      "
    >
      <div class="flex flex-wrap items-center gap-1">
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] px-3 py-1.5 text-xs font-medium transition-colors"
          :class="
            activeTab === 'network'
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="switchSettingsTab('network')"
        >
          <Globe class="h-3.5 w-3.5" />
          <span>网络与配额</span>
        </button>
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] px-3 py-1.5 text-xs font-medium transition-colors"
          :class="
            activeTab === 'ai_notify'
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="switchSettingsTab('ai_notify')"
        >
          <Sparkles class="h-3.5 w-3.5" />
          <span>AI 与通知</span>
        </button>
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] px-3 py-1.5 text-xs font-medium transition-colors"
          :class="
            activeTab === 'storage'
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="switchSettingsTab('storage')"
        >
          <Database class="h-3.5 w-3.5" />
          <span>存储与备份</span>
        </button>
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] px-3 py-1.5 text-xs font-medium transition-colors"
          :class="
            activeTab === 'security'
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="switchSettingsTab('security')"
        >
          <ShieldCheck class="h-3.5 w-3.5" />
          <span>团队与安全</span>
          <span
            v-if="store.isDefaultPassword"
            class="rounded-full bg-amber-500/20 px-1.5 py-0.5 text-[10px] font-semibold leading-none text-amber-700 dark:text-amber-300"
          >
            默认密码
          </span>
        </button>
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] px-3 py-1.5 text-xs font-medium transition-colors"
          :class="
            activeTab === 'monitor'
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="switchSettingsTab('monitor')"
        >
          <Activity class="h-3.5 w-3.5" />
          <span>监控与队列</span>
          <span
            v-if="(systemMetrics?.pending_auto_deletes ?? pendingAutoDeletes.length) > 0"
            class="rounded-full bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10px] font-semibold leading-none text-[var(--accent)] tabular-nums"
          >
            {{ systemMetrics?.pending_auto_deletes ?? pendingAutoDeletes.length }}
          </span>
        </button>
      </div>

      <div class="flex items-center gap-2">
        <span
          v-if="hasUnsavedChanges"
          class="hidden items-center gap-1.5 text-[11.5px] font-medium text-amber-800 dark:text-amber-200 md:inline-flex"
        >
          <ShieldAlert class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
          未保存变更（<kbd class="mono rounded border border-amber-400/60 px-1 py-0 text-[10px]">Ctrl/⌘+S</kbd>）
        </span>
        <button
          v-if="hasUnsavedChanges"
          type="button"
          class="btn btn-xs"
          :disabled="saving"
          @click="discardChanges"
        >
          <RotateCcw class="h-3 w-3" />
          还原
        </button>
        <button
          type="button"
          class="btn btn-xs"
          :class="hasUnsavedChanges ? 'btn-primary' : ''"
          :disabled="saving"
          @click="save"
        >
          <Save class="h-3 w-3" />
          {{ saving ? '保存中…' : '保存全部设置' }}
        </button>
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 1: 网络与配额（全局代理 / 默认间隔 / 安全日配额 / 归档白名单）  -->
    <!-- ================================================================ -->
    <div v-show="activeTab === 'network'" class="grid grid-cols-1 items-start gap-4 xl:grid-cols-12">
      <div class="min-w-0 space-y-4 xl:col-span-7">
        <div class="card space-y-5 p-5">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div class="flex items-start gap-3">
          <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <Globe class="h-4.5 w-4.5" />
          </div>
          <div>
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">全局网络与代理设置</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              未配置独立代理的账号将继承此设置。Docker 容器访问宿主机代理请填写宿主机 IP 或
              <code class="mono rounded bg-[var(--surface-alt)] px-1 py-0.5 text-[11px] text-[var(--ink)]">host.docker.internal</code>。
            </p>
          </div>
        </div>
        <button class="btn btn-sm" :disabled="testingProxy" @click="runProxyTest">
          <Activity class="h-3.5 w-3.5" :class="{ 'animate-pulse text-[var(--accent)]': testingProxy }" />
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
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">连接方式</label>
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': draft.proxy_mode === 'direct' }"
              @click="setProxyMode('direct')"
            >
              直连（不使用代理）
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': draft.proxy_mode === 'proxy' }"
              @click="setProxyMode('proxy')"
            >
              使用全局代理
            </button>
          </div>
        </div>

        <div v-if="draft.proxy_mode === 'proxy'">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">代理协议</label>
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
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">代理地址（IP 或域名）</label>
          <input v-model="draft.proxy_host" class="input mono" placeholder="127.0.0.1" />
        </div>
        <div>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">代理端口</label>
          <input v-model.number="draft.proxy_port" type="number" min="1" max="65535" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">代理用户名（可选）</label>
          <input v-model="draft.proxy_user" class="input" placeholder="无认证留空" />
        </div>
        <form @submit.prevent>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">代理密码（可选）</label>
          <input v-model="draft.proxy_pass" type="password" autocomplete="new-password" class="input" placeholder="无认证留空" />
        </form>
        <label class="col-span-full flex cursor-pointer items-center gap-2 pt-0.5 text-xs text-[var(--ink-secondary)]">
          <input type="checkbox" v-model="draft.save_proxy_password" />
          <span>持久化保存代理密码到服务器数据卷（方便容器无人值守重启后自动恢复任务）</span>
        </label>
      </div>

      <div class="border-t border-[var(--line-subtle)] pt-5">
        <div class="mb-3.5 flex items-center gap-2">
          <SlidersHorizontal class="h-4 w-4 text-[var(--muted)]" />
          <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">默认执行间隔与随机抖动上限</h4>
        </div>
        <div class="grid grid-cols-2 gap-3.5 md:grid-cols-3">
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">账号间隔（秒）</label>
            <input v-model.number="draft.account_interval" type="number" min="0" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">加群间隔（秒）</label>
            <input v-model.number="draft.group_interval" type="number" min="0" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">加群随机上限（选填）</label>
            <input
              v-model="draft.group_interval_max"
              type="number"
              min="0"
              class="input tabular-nums"
              placeholder="留空为固定间隔"
            />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">群发单条间隔（秒）</label>
            <input v-model.number="draft.send_interval" type="number" min="1" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">群发随机上限（选填）</label>
            <input
              v-model="draft.send_interval_max"
              type="number"
              min="1"
              class="input tabular-nums"
              placeholder="留空为固定间隔"
            />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">群发默认轮数</label>
            <input v-model.number="draft.send_rounds" type="number" min="0" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">群发轮次间隔（秒）</label>
            <input v-model.number="draft.round_interval" type="number" min="0" class="input tabular-nums" />
          </div>
        </div>
      </div>
      </div>
      </div>

      <div class="min-w-0 space-y-4 xl:col-span-5">
      <!-- 账号级全局安全日配额护栏 & 新号孵化保护 -->
      <div class="card space-y-3.5 p-5">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-2">
            <ShieldCheck class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">账号级全局安全日配额护栏与新号保护</h4>
              <p class="text-[11px] text-[var(--muted)]">
                跨任务统一生效（0 = 不限）；建任务未填上限或超限时自动取较严格值，防多任务并发超发封号。
              </p>
            </div>
          </div>
        </div>
        <div class="surface-muted grid grid-cols-2 gap-3 p-4">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">全局单号日私信上限</label>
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
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">全局单号日群发上限</label>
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
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">全局单号日加群上限</label>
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
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">全局单号日拉人上限</label>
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
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">新号孵化保护期（天）</label>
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
            <label
              class="mb-1 block whitespace-nowrap text-xs font-medium text-[var(--ink-secondary)]"
              title="孵化保护期内的低龄新号将按此比例自动折算每日安全配额上限"
            >
              新号配额折算（%）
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

        <!-- 新号渐进式自动孵化与转正毕业流水线 -->
        <div class="mt-3 space-y-3 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3.5 text-xs">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div>
              <div class="flex items-center gap-2 font-semibold text-[var(--ink)]">
                <span>新号渐进式自动孵化与转正流水线</span>
                <span class="badge badge-blue tabular-nums">当前孵化中 {{ currentNurtureAccountsCount }} 号</span>
              </div>
              <p class="mt-0.5 text-[11px] text-[var(--muted)]">
                开启后，新导入/登录账号自动打孵化标签并按龄段渐进养号（0–2天只读 → 3天起轻度表态），满天数且无异常自动转正换标。
              </p>
            </div>
            <label class="flex cursor-pointer items-center gap-2 font-medium text-[var(--ink)]">
              <input v-model="draft.auto_nurture_enabled" type="checkbox" />
              <span>启用自动孵化流水线</span>
            </label>
          </div>

          <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">孵化期标签</label>
              <input v-model="draft.auto_nurture_tag" class="input w-full" placeholder="孵化中" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">健康满天毕业 (1–90)</label>
              <input v-model.number="draft.auto_nurture_graduate_days" type="number" min="1" max="90" class="input w-full tabular-nums" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">转正新标签（可留空）</label>
              <input v-model="draft.auto_nurture_graduate_tag" class="input w-full" placeholder="已转正" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">每日自动执行时间</label>
              <input v-model="draft.auto_nurture_daily_time" class="input mono w-full" placeholder="11:00" />
            </div>
          </div>

          <div
            v-if="nurtureTagConflict"
            class="rounded-[6px] border border-amber-300/75 bg-amber-50/85 px-2.5 py-1.5 text-[11px] text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200"
          >
            注意：「孵化期标签」与「转正新标签」同名，满天验收时标签不会发生变更；建议将转正标签改为不同名称或留空。
          </div>

          <div class="flex flex-wrap items-end justify-between gap-3">
            <div class="min-w-[240px] flex-1">
              <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
                <label class="block text-[11px] font-medium text-[var(--ink-secondary)]">
                  每日渐进养号浏览公开频道（每行一个）
                </label>
                <div
                  v-if="nurtureChannelAudit.total > 0"
                  class="flex flex-wrap items-center gap-1.5 text-[10.5px] tabular-nums"
                >
                  <span class="text-[var(--muted)]">有效 {{ nurtureChannelAudit.valid }}</span>
                  <span
                    v-if="nurtureChannelAudit.duplicates > 0"
                    class="text-amber-700 dark:text-amber-300"
                  >
                    · 重复 {{ nurtureChannelAudit.duplicates }}
                  </span>
                  <span
                    v-if="nurtureChannelAudit.invalid.length > 0"
                    class="font-medium text-rose-600 dark:text-rose-400"
                    :title="`以下为私有链接或无效公开频道名：${nurtureChannelAudit.invalid.slice(0, 5).join('、')}`"
                  >
                    · 无效/私有 {{ nurtureChannelAudit.invalid.length }}
                  </span>
                  <button
                    v-if="nurtureChannelAudit.duplicates > 0 || nurtureChannelAudit.invalid.length > 0"
                    type="button"
                    class="btn btn-xs !px-1.5 !py-0 !text-[10px]"
                    @click="cleanNurtureChannels"
                  >
                    一键清洗
                  </button>
                </div>
              </div>
              <textarea
                v-model="nurtureChannelsText"
                rows="2"
                class="input mono w-full text-xs"
                placeholder="@telegram&#10;@durov"
              ></textarea>
            </div>
            <div class="flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                class="btn btn-xs"
                :disabled="runningNurtureCheck"
                @click="triggerManualNurtureCheck(false)"
              >
                {{ runningNurtureCheck ? '验收中…' : '立即验收转正' }}
              </button>
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="runningNurtureCheck"
                @click="triggerManualNurtureCheck(true)"
              >
                验收并跑渐进养号
              </button>
            </div>
          </div>
        </div>

        <div class="mt-3 space-y-3 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3.5 text-xs">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div>
              <div class="font-semibold text-[var(--ink)]">代理池定时健康巡检与坏代理自动热切换自愈</div>
              <p class="mt-0.5 text-[11px] text-[var(--muted)]">
                后台按周期自动探测代理池连通性；当节点连续失联达到阈值且开启自愈时，优先切换至同供应商备注的健康低载代理，防止夜间断线拖垮 7×24 任务。
              </p>
            </div>
            <label class="flex cursor-pointer items-center gap-2 font-medium text-[var(--ink)]">
              <input v-model="draft.proxy_auto_patrol_enabled" type="checkbox" />
              <span>启用定时巡检</span>
            </label>
          </div>
          <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">巡检周期（分钟，15–1440）</label>
              <input
                v-model.number="draft.proxy_patrol_interval_mins"
                type="number"
                min="15"
                max="1440"
                class="input w-full tabular-nums"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">触发迁移连续失联次数 (1–5)</label>
              <input
                v-model.number="draft.proxy_failover_threshold"
                type="number"
                min="1"
                max="5"
                class="input w-full tabular-nums"
              />
            </div>
            <div class="flex flex-col justify-end gap-2">
              <label class="flex cursor-pointer items-center gap-2 font-medium text-[var(--ink)]">
                <input v-model="draft.proxy_auto_failover_enabled" type="checkbox" />
                <span>达阈值自动热切换迁移</span>
              </label>
              <button
                type="button"
                class="btn btn-xs w-fit"
                :disabled="runningProxyPatrol"
                @click="triggerManualProxyPatrol"
              >
                {{ runningProxyPatrol ? '巡检自愈中…' : '立即执行一次巡检' }}
              </button>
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
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">静音归档 · 不归档白名单</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              执行“全部静音并归档”时，下列群组/频道仍会被静音，但保留在主对话列表中（每行一个）。
            </p>
          </div>
        </div>
        <textarea
          v-model="exclText"
          rows="5"
          class="textarea mono text-xs"
          placeholder="@group_username&#10;https://t.me/+invite_hash"
        ></textarea>
      </div>
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 2: AI 与通知（AI 翻译/大模型 + 远程告警战报 + 出站 JSON Webhook）-->
    <!-- ================================================================ -->
    <div v-show="activeTab === 'ai_notify'" class="space-y-4">
      <div class="card space-y-4 p-5">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-2">
            <Bell class="h-4 w-4 text-[var(--accent)]" />
            <h4 class="text-[14px] font-semibold text-[var(--ink)]">远程告警推送与每日运营战报（飞书 / 钉钉 / 企微 / Telegram Bot）</h4>
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs font-medium text-[var(--ink-secondary)]">
            <input type="checkbox" v-model="draft.notify_enabled" />
            <span>启用自动推送</span>
          </label>
        </div>
        <div class="surface-muted space-y-3 p-4">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">Webhook URL（自动识别飞书 / 钉钉 / 企微 / Discord / 通用 JSON）</label>
            <input
              v-model="draft.notify_webhook_url"
              class="input mono !bg-[var(--surface)]"
              placeholder="https://open.feishu.cn/open-apis/bot/v2/hook/..."
            />
          </div>
          <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
            <form @submit.prevent>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">Telegram Bot Token（可选，自动走全局代理）</label>
              <input
                v-model="draft.notify_tg_bot_token"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                placeholder="123456:ABC-DEF..."
              />
            </form>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">接收通知 Chat ID（可选，支持论坛群 #话题ID，同事件 30 秒冷却）</label>
              <input
                v-model="draft.notify_tg_chat_id"
                class="input mono !bg-[var(--surface)]"
                placeholder="例如 123456789、-100... 或 -100...#话题ID"
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
            <div class="flex flex-wrap items-center gap-3 text-xs text-[var(--ink-secondary)]">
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

      <!-- 出站结构化 JSON 业务事件 Webhook（未启用时默认折叠，保持 AI 与通知页清爽聚焦） -->
      <div class="card space-y-3.5 p-5">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <button
            type="button"
            class="flex cursor-pointer items-center gap-2 text-left"
            @click="showEventWebhookPanel = !showEventWebhookPanel"
          >
            <ChevronDown
              class="h-4 w-4 shrink-0 text-[var(--muted)] transition-transform"
              :class="showEventWebhookPanel || Boolean(draft.event_webhook_url?.trim()) || showWebhookLogs ? '' : '-rotate-90'"
            />
            <Link2 class="h-4 w-4 shrink-0 text-[var(--accent)]" />
            <div>
              <div class="flex flex-wrap items-center gap-2">
                <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">出站 JSON 业务事件 Webhook（HMAC-SHA256）</h4>
                <span
                  class="badge !py-0 !text-[10px]"
                  :class="draft.event_webhook_url?.trim() ? 'badge-green' : 'badge-gray'"
                >
                  {{ draft.event_webhook_url?.trim() ? '已配置' : '未启用（点击展开）' }}
                </span>
              </div>
              <p class="text-[11px] text-[var(--muted)]">
                实时推送标准 JSON 事件流至 n8n / Zapier / 自建 CRM，携带 <code>X-TGHub-Event</code> 与 <code>X-TGHub-Signature-256</code> 验签头。
              </p>
            </div>
          </button>
          <div class="flex shrink-0 items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              @click="
                () => {
                  showWebhookLogs = !showWebhookLogs
                  if (showWebhookLogs) {
                    showEventWebhookPanel = true
                    loadWebhookLogs(true)
                  }
                }
              "
            >
              <History class="h-3 w-3" />
              投递流水 ({{ webhookLogs.length }})
              <span
                v-if="pendingFailedWebhooksCount > 0"
                class="rounded-full bg-rose-500/15 px-1.5 py-0.5 text-[10px] font-semibold tabular-nums text-rose-600 dark:text-rose-300"
              >
                {{ pendingFailedWebhooksCount }} 失败
              </span>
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
        <div
          v-if="showEventWebhookPanel || Boolean(draft.event_webhook_url?.trim()) || showWebhookLogs"
          class="surface-muted space-y-3 p-4 text-xs"
        >
          <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">事件接收 URL（留空关闭）</label>
              <input
                v-model="draft.event_webhook_url"
                class="input mono !bg-[var(--surface)]"
                placeholder="https://crm.example.com/webhooks/asp"
              />
            </div>
            <form @submit.prevent>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">HMAC-SHA256 签名密钥（可选）</label>
              <input
                v-model="draft.event_webhook_secret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                placeholder="填写后请求头附带 X-TGHub-Signature-256: sha256=..."
              />
            </form>
          </div>
          <div class="flex flex-wrap items-center gap-3 text-[var(--ink-secondary)]">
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
          <div v-if="showWebhookLogs" class="space-y-2.5 border-t border-[var(--line-subtle)] pt-3">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :class="webhookStatusFilter === 'all' ? 'btn-primary' : ''"
                  @click="webhookStatusFilter = 'all'"
                >
                  全部 ({{ webhookLogs.length }})
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :class="webhookStatusFilter === 'failed' ? 'btn-primary' : ''"
                  @click="webhookStatusFilter = 'failed'"
                >
                  待补发失败 ({{ pendingFailedWebhooksCount }})
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :class="webhookStatusFilter === 'ok' ? 'btn-primary' : ''"
                  @click="webhookStatusFilter = 'ok'"
                >
                  已成功 ({{ webhookLogs.filter((w) => w.ok).length }})
                </button>
                <div class="w-44">
                  <AppSelect
                    v-model="webhookEventFilter"
                    size="sm"
                    surface="card"
                    :options="webhookEventFilterOptions"
                  />
                </div>
              </div>
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs !border-[var(--accent-ring)] !text-[var(--accent)]"
                  :disabled="replayingFailedWebhooks || pendingFailedWebhooksCount === 0"
                  title="按事件发生顺序批量补发未恢复的失败记录（连续失败 3 次自动熔断）"
                  @click="replayAllFailedWebhooks"
                >
                  <RotateCcw class="h-3 w-3" :class="{ 'animate-spin': replayingFailedWebhooks }" />
                  {{ replayingFailedWebhooks ? '补发中…' : `批量重放失败 (${pendingFailedWebhooksCount})` }}
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-xs"
                  :disabled="clearingWebhookLogs || webhookLogs.length === 0"
                  @click="clearAllWebhookLogs"
                >
                  <Trash2 class="h-3 w-3" />
                  {{ clearingWebhookLogs ? '清空中…' : '清空流水' }}
                </button>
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
            </div>
            <div
              v-if="filteredWebhookLogs.length === 0"
              class="rounded bg-[var(--surface)] px-3 py-4 text-center text-[11.5px] text-[var(--muted)]"
            >
              {{
                webhookLogs.length === 0
                  ? '暂无出站 JSON 事件投递记录（触发业务事件或点击「发送测试 JSON」后在此查看状态码、载荷与耗时）。'
                  : '当前筛选条件下没有匹配的投递记录。'
              }}
            </div>
            <div v-else class="max-h-72 space-y-1.5 overflow-y-auto pr-0.5">
              <div
                v-for="wl in filteredWebhookLogs"
                :key="wl.id"
                class="rounded bg-[var(--surface)] px-2.5 py-2 text-[11.5px]"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="min-w-0 flex-1">
                    <div class="flex flex-wrap items-center gap-1.5">
                      <span class="badge" :class="wl.ok ? 'badge-green' : 'badge-red'">
                        {{ wl.http_status ? `HTTP ${wl.http_status}` : wl.ok ? '成功' : '网络异常' }}
                      </span>
                      <span v-if="!wl.ok && wl.replayed" class="badge badge-blue">已补发</span>
                      <code class="mono font-semibold text-[var(--ink)]">{{ wl.event }}</code>
                      <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ wl.latency_ms }} ms</span>
                      <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ wl.time }}</span>
                    </div>
                    <div v-if="wl.error" class="mt-0.5 truncate text-[11px] text-rose-600 dark:text-rose-300" :title="wl.error">
                      {{ wl.error }}
                    </div>
                  </div>
                  <div class="flex shrink-0 items-center gap-1">
                    <button
                      type="button"
                      class="btn btn-xs"
                      :title="expandedWebhookId === wl.id ? '收起 JSON 载荷' : '展开查看目标 URL 与 JSON 载荷'"
                      @click="toggleWebhookPayload(wl.id)"
                    >
                      <ChevronUp v-if="expandedWebhookId === wl.id" class="h-3 w-3" />
                      <ChevronDown v-else class="h-3 w-3" />
                      载荷
                    </button>
                    <button
                      type="button"
                      class="btn btn-xs shrink-0"
                      :disabled="replayingWebhookId === wl.id || replayingFailedWebhooks"
                      @click="replayWebhookLog(wl.id)"
                    >
                      <RotateCcw class="h-3 w-3" />
                      {{ replayingWebhookId === wl.id ? '重放中…' : '重放' }}
                    </button>
                  </div>
                </div>
                <div
                  v-if="expandedWebhookId === wl.id"
                  class="mt-2 space-y-1.5 border-t border-[var(--line-subtle)] pt-2"
                >
                  <div class="flex flex-wrap items-center justify-between gap-2 text-[10.5px] text-[var(--muted)]">
                    <span class="mono truncate" :title="wl.url">目标：{{ wl.url || '-' }}</span>
                    <button type="button" class="btn btn-xs" @click="copyWebhookPayload(wl)">
                      <Copy class="h-3 w-3" />
                      复制 JSON
                    </button>
                  </div>
                  <pre class="max-h-40 overflow-auto whitespace-pre-wrap break-all rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2 text-[10.5px] leading-relaxed text-[var(--ink-secondary)] mono">{{ formatWebhookPayload(wl.data) }}</pre>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>

      <!-- AI 大模型与多语翻译引擎（OpenAI 兼容 / DeepL） -->
      <div class="card space-y-3.5 p-5">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-2">
            <Globe class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">AI 大模型与多语翻译引擎</h4>
              <p class="text-[11px] text-[var(--muted)]">
                开启后统一驱动：收件箱多语翻译、AI 客服拟稿建议、AI 拟人自动回复以及群发/私发多变体防重改写；API Key 仅由服务端保管不暴露前端。
              </p>
            </div>
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs font-medium text-[var(--ink-secondary)]">
            <input v-model="draft.translate_enabled" type="checkbox" class="rounded" />
            <span>启用 AI / 翻译引擎</span>
          </label>
        </div>

        <div v-if="draft.translate_enabled" class="surface-muted space-y-3 p-4 text-xs">
          <div class="grid grid-cols-1 gap-3 md:grid-cols-3">
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">接口协议</label>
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
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">模型名称</label>
              <input
                v-model="draft.translate_model"
                class="input mono !bg-[var(--surface)]"
                placeholder="gpt-4o-mini / deepseek-chat"
              />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">收件箱默认译入语种</label>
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
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">API 请求地址</label>
              <input
                v-model="draft.translate_api_url"
                class="input mono !bg-[var(--surface)]"
                placeholder="https://api.openai.com/v1/chat/completions"
              />
            </div>
            <form @submit.prevent>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">API Key</label>
              <input
                v-model="draft.translate_api_key"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                placeholder="sk-... 或 DeepL Auth Key"
              />
            </form>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
            <span v-if="translateTestOutput" class="text-[11.5px] font-medium text-emerald-700 dark:text-emerald-300">
              测试译文：{{ translateTestOutput }}
            </span>
            <span v-else class="text-[11px] text-[var(--muted)]">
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
    </div>

    <!-- ================================================================ -->
    <!-- Tab 5: 监控与队列（实时运行遥测与 Prometheus + 持久化待自毁队列）   -->
    <!-- ================================================================ -->
    <div v-show="activeTab === 'monitor'" class="space-y-4">
      <!-- Live System Telemetry & Prometheus Monitoring (Admin only) -->
      <div v-if="isAdmin" class="card min-w-0 space-y-3.5 p-5">
        <div class="flex flex-wrap items-start justify-between gap-2.5">
          <div class="flex min-w-0 flex-1 items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Activity class="h-4 w-4" />
            </div>
            <div class="min-w-0 flex-1">
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">实时运行遥测与 Prometheus 监控</h3>
              <p class="mt-0.5 text-xs text-[var(--muted)]">
                支持 1Panel / Uptime Kuma / Grafana 通过
                <code class="mono text-[11px] text-[var(--ink-secondary)]">/api/system/metrics?format=prometheus</code>
                采集运行时指标。
              </p>
            </div>
          </div>
          <div class="flex flex-wrap shrink-0 items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :class="showAutoDeleteDrawer ? 'btn-primary' : ''"
              title="查看并按需取消群发定时自毁（自动撤回）队列中的消息"
              @click="
                () => {
                  showAutoDeleteDrawer = !showAutoDeleteDrawer
                  if (showAutoDeleteDrawer) loadPendingAutoDeletes(false)
                }
              "
            >
              <Clock class="h-3 w-3" />
              待自毁队列 ({{ systemMetrics?.pending_auto_deletes ?? pendingAutoDeletes.length }})
            </button>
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
          class="grid grid-cols-2 gap-2.5 sm:grid-cols-4"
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
              <span
                v-if="(systemMetrics.accounts_frozen ?? 0) > 0"
                class="font-medium text-rose-600 dark:text-rose-400"
              >
                （冻结 {{ systemMetrics.accounts_frozen }}）
              </span>
            </div>
          </div>
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">代理资产池健康</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              健康 {{ systemMetrics.proxies_ok }} / {{ systemMetrics.proxies_total }}
            </div>
            <div
              class="mt-0.5 tabular-nums text-[11px]"
              :class="systemMetrics.proxies_failed > 0 ? 'text-rose-600 dark:text-rose-400' : 'text-[var(--muted)]'"
            >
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
            <div class="text-[11px] text-[var(--muted)]">自动回复与知识库</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              总命中 {{ systemMetrics.auto_reply_hits_total ?? 0 }} · AI {{ systemMetrics.auto_reply_ai_hits_total ?? 0 }} · 群 {{ systemMetrics.auto_reply_group_hits_total ?? 0 }}
            </div>
            <div class="mt-0.5 tabular-nums text-[11px] text-[var(--muted)]">
              启用规则 {{ systemMetrics.auto_reply_rules_enabled ?? 0 }} · 知识库 {{ systemMetrics.kb_entries_enabled ?? 0 }} · 待回访 {{ systemMetrics.due_follow_ups ?? 0 }}
            </div>
          </div>
          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5">
            <div class="text-[11px] text-[var(--muted)]">养号孵化与资产配置</div>
            <div class="mt-1 tabular-nums text-sm font-semibold text-[var(--ink)]">
              已养 {{ systemMetrics.warmup_warmed_accounts ?? 0 }} 号 · {{ systemMetrics.warmup_runs_total ?? 0 }} 次
            </div>
            <div class="mt-0.5 tabular-nums text-[11px] text-[var(--muted)]">
              搬运预设 {{ systemMetrics.relay_presets_total ?? 0 }} · 群标注 {{ systemMetrics.group_annotations_total ?? 0 }} · 待自毁 {{ systemMetrics.pending_auto_deletes ?? 0 }}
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
          <div class="col-span-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5 sm:col-span-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="text-[11px] font-medium text-[var(--muted)]">Telegram 多 Bot 矩阵遥测</div>
              <div class="flex flex-wrap items-center gap-x-4 gap-y-1 tabular-nums text-xs">
                <span class="font-semibold text-[var(--ink)]">
                  在线 {{ systemMetrics.bots_online ?? 0 }} / {{ systemMetrics.bots_total ?? 0 }} Bot
                </span>
                <span class="text-[var(--muted)]">
                  长轮询 {{ systemMetrics.bots_polling ?? 0 }} · Webhook {{ systemMetrics.bots_webhook_hosted ?? 0 }}
                </span>
                <span class="text-[var(--muted)]">
                  累计订阅 {{ (systemMetrics.bot_subscribers_total ?? 0).toLocaleString() }}
                  <template v-if="(systemMetrics.bot_unique_active_subscribers ?? 0) > 0">
                    （跨 Bot 去重活跃 {{ (systemMetrics.bot_unique_active_subscribers ?? 0).toLocaleString() }}）
                  </template>
                </span>
                <button
                  v-if="(systemMetrics.bot_inbox_unread_total ?? 0) > 0"
                  type="button"
                  class="cursor-pointer font-medium text-amber-700 hover:underline dark:text-amber-300"
                  title="点击跳转至多 Bot 客服收件箱处理未读消息"
                  @click="jumpToOpsTab('bots', { botAllUnread: true })"
                >
                  待回未读 {{ systemMetrics.bot_inbox_unread_total }} 条 →
                </button>
                <span
                  v-if="(systemMetrics.pending_bot_auto_deletes ?? 0) > 0"
                  class="text-amber-700 dark:text-amber-300"
                >
                  Bot 待自毁 {{ systemMetrics.pending_bot_auto_deletes }}
                </span>
                <span
                  v-if="(systemMetrics.bots_high_churn ?? 0) > 0"
                  class="font-medium text-rose-600 dark:text-rose-400"
                >
                  高退订预警 {{ systemMetrics.bots_high_churn }} 个
                </span>
              </div>
            </div>
          </div>
          <div class="col-span-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5 sm:col-span-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="text-[11px] font-medium text-[var(--muted)]">全渠道社媒客服与手机号筛号遥测（Prometheus 已暴露）</div>
              <div class="flex flex-wrap items-center gap-x-4 gap-y-1 tabular-nums text-xs">
                <button
                  type="button"
                  class="cursor-pointer font-semibold text-[var(--ink)] hover:text-[var(--accent)]"
                  @click="emit('navigate', 'omnichannel')"
                >
                  社媒渠道 {{ systemMetrics.omni_inboxes_total ?? 0 }} 个
                  <span
                    v-if="(systemMetrics.omni_inboxes_error ?? 0) > 0"
                    class="text-rose-600 dark:text-rose-400"
                  >
                    （异常 {{ systemMetrics.omni_inboxes_error }}）
                  </span>
                </button>
                <span class="text-[var(--muted)]">
                  待处理 {{ systemMetrics.omni_open_conversations ?? 0 }} · 未认领 {{ systemMetrics.omni_unassigned_conversations ?? 0 }} · 未读 {{ systemMetrics.omni_unread_messages ?? 0 }}
                </span>
                <button
                  type="button"
                  class="cursor-pointer text-[var(--muted)] hover:text-[var(--accent)]"
                  @click="emit('navigate', 'phone_invite')"
                >
                  筛号留存命中 {{ (systemMetrics.phone_resolve_matched_total ?? 0).toLocaleString() }} / {{ (systemMetrics.phone_resolve_checked_total ?? 0).toLocaleString() }} →
                </button>
              </div>
            </div>
          </div>
          <div class="col-span-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2.5 sm:col-span-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="text-[11px] font-medium text-[var(--muted)]">角色矩阵与自动化运维盲区遥测（Prometheus 已暴露）</div>
              <div class="flex flex-wrap items-center gap-x-4 gap-y-1 tabular-nums text-xs">
                <button
                  type="button"
                  class="cursor-pointer font-semibold text-[var(--ink)] hover:text-[var(--accent)]"
                  title="点击进入账号角色矩阵"
                  @click="jumpToOpsTab('roles')"
                >
                  角色编排 {{ systemMetrics.account_roles_total ?? 0 }} 套（定时 {{ systemMetrics.account_roles_scheduled ?? 0 }}）
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.role_pending_drafts_total ?? 0) > 0
                      ? 'font-medium text-amber-700 dark:text-amber-300'
                      : 'text-[var(--muted)]'
                  "
                  title="点击进入账号角色矩阵并打开待审日报草稿箱"
                  @click="
                    jumpToOpsTab('roles', {
                      openRoleDrafts: (systemMetrics.role_pending_drafts_total ?? 0) > 0,
                    })
                  "
                >
                  待审简报草稿 {{ systemMetrics.role_pending_drafts_total ?? 0 }} 份
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.auto_reply_unmatched_queries_total ?? 0) > 0
                      ? 'font-medium text-amber-700 dark:text-amber-300'
                      : 'text-[var(--muted)]'
                  "
                  @click="
                    jumpToOpsTab('auto_reply', {
                      openUnmatched: (systemMetrics.auto_reply_unmatched_queries_total ?? 0) > 0,
                    })
                  "
                >
                  高频未命中盲区 {{ systemMetrics.auto_reply_unmatched_queries_total ?? 0 }} 类
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.relay_broken_sources_total ?? 0) > 0
                      ? 'font-medium text-rose-600 dark:text-rose-400'
                      : 'text-[var(--muted)]'
                  "
                  @click="
                    jumpToOpsTab('channel_relay', {
                      openRelayHealth: (systemMetrics.relay_broken_sources_total ?? 0) > 0,
                    })
                  "
                >
                  连续报错搬运源 {{ systemMetrics.relay_broken_sources_total ?? 0 }} 个
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.write_blocked_groups_total ?? 0) > 0
                      ? 'font-medium text-rose-600 dark:text-rose-400'
                      : 'text-[var(--muted)]'
                  "
                  title="近 7 日触发确定性禁言/拒发被自动跳过保护的独立群数"
                  @click="
                    jumpToOpsTab('group_directory', {
                      openWriteBlocked: (systemMetrics.write_blocked_groups_total ?? 0) > 0,
                    })
                  "
                >
                  近7日禁言群 {{ systemMetrics.write_blocked_groups_total ?? 0 }}
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.schedules_circuit_broken ?? 0) > 0
                      ? 'font-medium text-rose-600 dark:text-rose-400'
                      : 'text-[var(--muted)]'
                  "
                  title="连续失败达阈值自动熔断暂停的定时计划数"
                  @click="
                    jumpToOpsTab('tasks', {
                      openCircuitBroken: (systemMetrics.schedules_circuit_broken ?? 0) > 0,
                    })
                  "
                >
                  熔断定时 {{ systemMetrics.schedules_circuit_broken ?? 0 }}
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.standby_pools_depleted ?? 0) > 0
                      ? 'font-medium text-amber-700 dark:text-amber-300'
                      : 'text-[var(--muted)]'
                  "
                  title="在用任务/搬运/角色引用的热备标签池中当前无健康替补号的数量"
                  @click="
                    jumpToOpsTab('accounts', {
                      openStandbyAccounts: (systemMetrics.standby_pools_depleted ?? 0) > 0,
                    })
                  "
                >
                  枯竭热备池 {{ systemMetrics.standby_pools_depleted ?? 0 }}
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.role_membership_gaps_total ?? 0) > 0
                      ? 'font-medium text-amber-700 dark:text-amber-300'
                      : 'text-[var(--muted)]'
                  "
                  title="角色绑定的执行号尚未加入对应目标群的缺口总数"
                  @click="
                    jumpToOpsTab('roles', {
                      openRoleDegraded: (systemMetrics.role_membership_gaps_total ?? 0) > 0,
                    })
                  "
                >
                  角色缺群 {{ systemMetrics.role_membership_gaps_total ?? 0 }}
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.degraded_role_sources_total ?? 0) > 0
                      ? 'font-medium text-amber-700 dark:text-amber-300'
                      : 'text-[var(--muted)]'
                  "
                  title="每日信息收集员连续抓取失败 ≥2 次的降级信源数"
                  @click="
                    jumpToOpsTab('roles', {
                      openRoleDegraded: (systemMetrics.degraded_role_sources_total ?? 0) > 0,
                    })
                  "
                >
                  角色降级源 {{ systemMetrics.degraded_role_sources_total ?? 0 }}
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.accounts_quota_exhausted ?? 0) > 0
                      ? 'font-medium text-amber-700 dark:text-amber-300'
                      : 'text-[var(--muted)]'
                  "
                  title="今日全局日配额已触顶的可用账号数"
                  @click="
                    jumpToOpsTab('accounts', {
                      openQuotaExhausted: (systemMetrics.accounts_quota_exhausted ?? 0) > 0,
                    })
                  "
                >
                  配额触顶 {{ systemMetrics.accounts_quota_exhausted ?? 0 }}
                </button>
                <button
                  type="button"
                  class="cursor-pointer hover:underline"
                  :class="
                    (systemMetrics.leads_cooling_hot ?? 0) > 0
                      ? 'font-medium text-amber-700 dark:text-amber-300'
                      : 'text-[var(--muted)]'
                  "
                  title="高意向/已回复但沉默超 48h 待唤醒的商机线索数"
                  @click="
                    jumpToOpsTab('leads', {
                      openLeadsPool: true,
                    })
                  "
                >
                  冷却热线索 {{ systemMetrics.leads_cooling_hot ?? 0 }}
                </button>
              </div>
            </div>
          </div>
        </div>
        <div v-else class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-4 text-center text-xs text-[var(--muted)]">
          {{ loadingMetrics ? '正在读取服务端运行指标…' : '暂无遥测数据，点击右上角「刷新遥测」' }}
        </div>

        <!-- 群发定时自毁队列查看与按需取消面板 -->
        <div
          v-if="showAutoDeleteDrawer"
          class="space-y-2 border-t border-[var(--line-subtle)] pt-3 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <label class="flex cursor-pointer items-center gap-1.5 font-semibold text-[var(--ink)]">
              <input
                v-if="pendingAutoDeletes.length > 0"
                type="checkbox"
                :checked="allAutoDeletesSelected"
                @change="toggleSelectAllAutoDeletes"
              />
              <span>持久化待自毁队列（取消后原消息将保留在群内不再自动撤回）</span>
            </label>
            <div class="flex flex-wrap items-center gap-1.5">
              <button
                v-if="selectedAutoDeleteKeys.size > 0"
                type="button"
                class="btn btn-xs !border-[var(--accent-ring)] !text-[var(--accent)]"
                :disabled="cancellingAutoDeletes"
                @click="cancelSelectedAutoDeletes"
              >
                批量取消自毁 ({{ selectedAutoDeleteKeys.size }})
              </button>
              <button
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="cancellingAutoDeletes || pendingAutoDeletes.length === 0"
                @click="clearAllAutoDeletes"
              >
                <Trash2 class="h-3 w-3" />
                清空队列
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="loadingAutoDeletes"
                @click="loadPendingAutoDeletes(false)"
              >
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingAutoDeletes }" />
                刷新
              </button>
            </div>
          </div>
          <div
            v-if="pendingAutoDeletes.length === 0"
            class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-4 text-center text-[11.5px] text-[var(--muted)]"
          >
            当前没有待自动撤回的群发消息（在批量群发开启「发后定时自毁」后，待撤回条目会在此持久化展示）。
          </div>
          <div v-else class="max-h-60 space-y-1.5 overflow-y-auto pr-0.5">
            <div
              v-for="item in pendingAutoDeletes"
              :key="autoDeleteKey(item)"
              class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] bg-[var(--surface-alt)] px-2.5 py-2 text-[11.5px]"
            >
              <div class="flex min-w-0 flex-1 items-center gap-2">
                <input
                  type="checkbox"
                  class="shrink-0"
                  :checked="selectedAutoDeleteKeys.has(autoDeleteKey(item))"
                  @change="toggleAutoDeleteSelect(item)"
                />
                <div class="min-w-0 flex-1">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span class="font-medium text-[var(--ink)]">{{ item.group_title || `群 ${item.group_id}` }}</span>
                    <code class="mono text-[10.5px] text-[var(--muted)]">#{{ item.msg_id }}</code>
                    <span class="badge badge-blue">{{ formatRemainingTime(item.remaining_secs) }}</span>
                    <span v-if="item.retries > 0" class="badge badge-amber">重试 {{ item.retries }}/3</span>
                  </div>
                  <div class="mt-0.5 flex flex-wrap items-center gap-2 text-[10.5px] text-[var(--muted)]">
                    <span>账号：{{ item.account_label }}</span>
                    <span class="tabular-nums">计划撤回：{{ item.delete_at }}（曝光 {{ item.delay_secs }}s）</span>
                  </div>
                </div>
              </div>
              <button
                type="button"
                class="btn btn-xs shrink-0"
                :disabled="cancellingAutoDeletes"
                @click="cancelSingleAutoDelete(item)"
              >
                取消自毁
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 4: 团队与安全（管理后台密码 + 多角色子账号 RBAC + 开放 API Key） -->
    <!-- ================================================================ -->
    <div v-show="activeTab === 'security'" class="grid grid-cols-1 items-start gap-4 xl:grid-cols-12">
      <!-- Online Password Change Card -->
      <div class="card space-y-3.5 p-5 xl:col-span-5">
        <div class="flex items-start justify-between gap-2">
          <div class="flex items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <KeyRound class="h-4 w-4" />
            </div>
            <div>
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">管理后台密码安全</h3>
              <p class="mt-0.5 text-xs text-[var(--muted)]">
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

      <!-- 团队多角色子账号管理（RBAC）与开放 API Key 管理 -->
      <div class="min-w-0 xl:col-span-7">
        <SettingsRbacApiSection ref="rbacApiSectionRef" />
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 3: 存储与备份（MySQL / MariaDB + 磁盘缓存维护 + 整库备份/恢复）  -->
    <!-- ================================================================ -->
    <div v-show="activeTab === 'storage'" class="grid grid-cols-1 items-start gap-4 xl:grid-cols-12">
      <!-- MySQL / MariaDB 数据库支持、磁盘缓存维护与整库备份 -->
      <div class="min-w-0 xl:col-span-7">
        <SettingsDbBackupSection :draft="draft" @restored="onDataRestored" />
      </div>

      <div class="card space-y-3 p-5 xl:col-span-5">
        <div class="flex items-center gap-2">
          <Server class="h-4 w-4 text-[var(--muted)]" />
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">服务端运行信息</h3>
        </div>
        <div class="surface-muted divide-y divide-[var(--line-subtle)] px-3.5 text-xs">
          <div class="flex items-center justify-between py-2.5">
            <span class="text-[var(--muted)]">服务引擎版本</span>
            <span class="font-medium text-[var(--ink)]">v{{ store.dashboard?.version || '0.5.0' }} · Rust / Axum</span>
          </div>
          <div class="flex items-center justify-between gap-4 py-2.5">
            <span class="shrink-0 text-[var(--muted)]">存储引擎</span>
            <code
              class="mono truncate rounded bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]"
              :title="store.dashboard?.db_label || 'SQLite'"
            >
              {{ store.dashboard?.db_label || 'SQLite' }}
            </code>
          </div>
          <div class="flex items-center justify-between gap-4 py-2.5">
            <span class="shrink-0 text-[var(--muted)]">数据持久化目录</span>
            <code class="mono truncate rounded bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]">
              {{ store.dashboard?.data_dir || '/data' }}
            </code>
          </div>
          <div class="flex items-center justify-between py-2.5">
            <span class="text-[var(--muted)]">当前管理账号</span>
            <span class="font-medium text-[var(--ink)]">{{ store.username }}</span>
          </div>
        </div>
        <p class="text-[11.5px] leading-relaxed text-[var(--muted)]">
          运行任务期间请勿使用其他程序同时操作相同的
          <code class="mono text-[var(--ink-secondary)]">.session</code>
          文件，以免触发 Telegram <code class="mono text-[var(--ink-secondary)]">AUTH_KEY_DUPLICATED</code> 强制掉线。
        </p>
      </div>
    </div>
  </div>
</template>
