<script setup lang="ts">
/**
 * 任务恢复与定时计划视图：管理断点续跑、克隆、仅重跑失败项、一键清理已结束任务以及定时调度（含立即试跑）。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Activity, ArrowUpRight, CalendarClock, ChevronDown, ChevronUp, Copy, Download, History, Pause, Pencil, Play, Plus, RotateCcw, Search, Square, Trash2, Upload, X } from 'lucide-vue-next'
import {
  api,
  canResumeTask,
  canRetryFailedTask,
  checkTelegramHtmlTagBalance,
  countStandbyReserveAccounts,
  isTaskRunning,
  statusBadgeClass,
  taskKindName,
  type ScheduledJob,
  type TaskKind,
  type TaskRecord,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshSchedules, store, toast } from '../stores/app'

const emit = defineEmits<{
  (e: 'navigate', tab: string): void
}>()

const activeSection = ref<'tasks' | 'schedules'>('tasks')
const enabledSchedulesTotal = computed(() => store.schedules.filter((j) => j.enabled).length)
const kindFilter = ref<'all' | TaskKind>('all')
const statusFilter = ref<'all' | 'running' | 'recoverable' | 'with_failures' | 'finished'>('all')
const search = ref('')
const schedSearch = ref('')
const openTaskRowMenuId = ref<string | null>(null)
const taskRowMenuPos = ref<{ top: number; right: number; openUp: boolean }>({
  top: 0,
  right: 24,
  openUp: false,
})

function toggleTaskRowMenu(taskId: string, ev: MouseEvent) {
  if (openTaskRowMenuId.value === taskId) {
    openTaskRowMenuId.value = null
    return
  }
  const el = ev.currentTarget as HTMLElement | null
  if (el) {
    const rect = el.getBoundingClientRect()
    const spaceBelow = window.innerHeight - rect.bottom
    const openUp = spaceBelow < 180 && rect.top > 180
    taskRowMenuPos.value = {
      top: openUp ? rect.top - 6 : rect.bottom + 6,
      right: Math.max(12, window.innerWidth - rect.right),
      openUp,
    }
  }
  openTaskRowMenuId.value = taskId
}

watch(
  () => [store.tasksOpenSection, store.tasksSchedSearch, store.tasksSchedStatus] as const,
  ([section, q, status]) => {
    if (section) {
      activeSection.value = section
      store.tasksOpenSection = ''
    }
    if (q) {
      schedSearch.value = q
      store.tasksSchedSearch = ''
    }
    if (status) {
      activeSection.value = 'schedules'
      schedStatusFilter.value = status
      store.tasksSchedStatus = ''
    }
  },
  { immediate: true },
)
const schedStatusFilter = ref<'all' | 'enabled' | 'paused' | 'failed' | 'circuit_broken'>('all')

function isScheduleCircuitBroken(j: ScheduledJob): boolean {
  return (
    !j.enabled &&
    ((j.last_status || '').includes('自动熔断暂停') || (j.consecutive_failures || 0) >= 3)
  )
}

const circuitBrokenSchedules = computed(() =>
  store.schedules.filter((j) => isScheduleCircuitBroken(j)),
)

/** 与后端 is_scheduled_job_last_status_failed 对齐：精确识别真实失败/异常（自动排除「失败 0」「异常 0」健康摘要）。 */
function isScheduleLastFailed(lastStatus?: string): boolean {
  const s = (lastStatus || '').trim()
  if (!s) return false
  for (const kw of ['失败', '异常']) {
    let idx = 0
    while ((idx = s.indexOf(kw, idx)) !== -1) {
      const after = s.slice(idx + kw.length).replace(/^[\s:：=]+/, '')
      const m = after.match(/^(\d+)/)
      if (m) {
        if (Number(m[1]) > 0) return true
      } else {
        return true
      }
      idx += kw.length
    }
  }
  return false
}

const failedSchedulesCount = computed(
  () =>
    store.schedules.filter(
      (j) => isScheduleLastFailed(j.last_status) || (j.consecutive_failures || 0) > 0,
    ).length,
)
const schedTypeFilter = ref<'all' | ScheduledJob['job_type']>('all')
const batchToggleSchedBusy = ref(false)
const batchDeleteSchedBusy = ref(false)
const selectedScheduleIds = ref<Set<string>>(new Set())
const togglingSchedId = ref('')
const cloningSchedId = ref('')
const deletingSchedId = ref('')
const taskActionBusyId = ref('')
const selectedTaskIds = ref<Set<string>>(new Set())
const batchTaskBusy = ref(false)
const taskPage = ref(1)
const taskPageSize = ref(20)
const stoppingAll = ref(false)
const purgingFinished = ref(false)
const runningSchedId = ref('')
const nowTick = ref(Date.now())
let tickTimer: ReturnType<typeof setInterval> | null = null

function canMutateTask(t: TaskRecord): boolean {
  return store.role !== 'support' || t.kind === 'auto_reply'
}

function defaultLocalRunAt(offsetMinutes = 30): string {
  const dt = new Date(Date.now() + offsetMinutes * 60 * 1000)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${dt.getFullYear()}-${pad(dt.getMonth() + 1)}-${pad(dt.getDate())}T${pad(dt.getHours())}:${pad(dt.getMinutes())}`
}

const DEFAULT_SCHED_NAMES: Record<
  'login_check' | 'restriction_check' | 'proxy_check' | 'sync_groups' | 'bot_sync',
  string
> = {
  login_check: '每日全号登录体检',
  restriction_check: '每日全号双向体检',
  proxy_check: '每日代理池巡检自愈',
  sync_groups: '每日全号同步群缓存',
  bot_sync: '每日多 Bot 矩阵健康巡检',
}

// Create scheduled health-check modal
const showNewSched = ref(false)
const newSchedName = ref(DEFAULT_SCHED_NAMES.login_check)
const newSchedJobType = ref<'login_check' | 'restriction_check' | 'proxy_check' | 'sync_groups' | 'bot_sync'>('login_check')
const newSchedKind = ref<'daily' | 'once'>('daily')
const newSchedDailyTime = ref('08:30')
const newSchedRunAt = ref('')
const newSchedJitter = ref(10)
const newSchedWeekdays = ref<number[]>([])
const newSchedConcurrency = ref(3)
const newSchedTags = ref<Set<string>>(new Set())
const newSchedProxyAutoReplace = ref(true)
const newSchedBotSyncAlert = ref(true)
const newSchedBotSyncPrune = ref(false)
const savingSched = ref(false)

watch(newSchedJobType, (nextType, prevType) => {
  const cur = newSchedName.value.trim()
  if (!cur || (prevType && cur === DEFAULT_SCHED_NAMES[prevType])) {
    newSchedName.value = DEFAULT_SCHED_NAMES[nextType]
  }
})

watch(newSchedKind, (kind) => {
  if (kind === 'once' && !newSchedRunAt.value.trim()) {
    newSchedRunAt.value = defaultLocalRunAt(30)
  }
})

// 在线编辑既有定时计划弹窗状态（保留原 payload 业务参数，支持调整名称、周期、时间、抖动、星期与动态标签）
const editingSched = ref<ScheduledJob | null>(null)
const editSchedName = ref('')
const editSchedKind = ref<'daily' | 'once'>('daily')
const editSchedDailyTime = ref('08:30')
const editSchedRunAt = ref('')
const editSchedJitter = ref(0)
const editSchedWeekdays = ref<number[]>([])
const editSchedTags = ref<Set<string>>(new Set())
const editSchedActiveStart = ref('')
const editSchedActiveEnd = ref('')
const editSchedEnabled = ref(true)
const editSchedFuSilentHours = ref(48)
const editSchedFuMaxFollowups = ref(1)
const editSchedFuMaxLeads = ref(80)
const editSchedFuTagFilter = ref('')
const editSchedFuMinIntent = ref(0)
const editSchedFuSortBy = ref<'oldest' | 'intent_desc'>('oldest')
const editSchedFuIncludeReplied = ref(false)
const editSchedFuText = ref('')
const editSchedFuStepTexts = ref<string[]>(['', '', '', ''])
const editSchedStandbyTag = ref('')

const editSchedStandbyReserve = computed(() => {
  const job = editingSched.value
  const tag = editSchedStandbyTag.value.trim()
  if (!job || !tag) {
    return { tag: '', totalHealthy: 0, unassignedHealthy: 0, depleted: false }
  }
  const activeIds = new Set<string>()
  const pl = (job.payload || {}) as Record<string, any>
  if (Array.isArray(pl.targets)) {
    for (const t of pl.targets) {
      if (typeof t?.account_id === 'string' && t.account_id) activeIds.add(t.account_id)
    }
  }
  if (Array.isArray(pl.sender_account_ids)) {
    for (const id of pl.sender_account_ids) {
      if (typeof id === 'string' && id) activeIds.add(id)
    }
  }
  if (editSchedTags.value.size > 0) {
    const tagSetLower = new Set(
      Array.from(editSchedTags.value).map((t) => t.trim().replace(/^#+/, '').trim().toLowerCase()),
    )
    for (const a of store.accounts) {
      if ((a.tags || []).some((t) => tagSetLower.has(t.trim().replace(/^#+/, '').trim().toLowerCase()))) {
        activeIds.add(a.id)
      }
    }
  }
  return countStandbyReserveAccounts(store.accounts, tag, activeIds)
})
// Bot 定时广播专属在线编辑器状态
const editSchedBotScope = ref<'all' | 'private' | 'groups'>('all')
const editSchedBotCampaign = ref('')
const editSchedBotTag = ref('')
const editSchedBotParseMode = ref<'html' | 'markdown' | 'plain'>('html')
const editSchedBotPhotoUrl = ref('')
const editSchedBotText = ref('')
const editSchedBotProtect = ref(false)
const editSchedBotHasSpoiler = ref(false)
const editSchedBotMessageEffectId = ref('')
const editSchedBotPin = ref(false)
const editSchedBotDedup = ref(false)
const editSchedBotAutoDelMins = ref(0)
const editSchedBotDelayMs = ref(80)
const editSchedBotMaxTargets = ref(200)
const editSchedBotKeyboardMode = ref<'none' | 'persistent' | 'remove'>('none')
const editSchedBotSyncAlert = ref(true)
const editSchedBotSyncPrune = ref(false)
const editSchedProxyAutoReplace = ref(true)
const editSchedProxyNotify = ref(true)
const savingEditSched = ref(false)
const scheduleMutating = computed(
  () =>
    Boolean(runningSchedId.value) ||
    Boolean(cloningSchedId.value) ||
    Boolean(togglingSchedId.value) ||
    Boolean(deletingSchedId.value) ||
    savingEditSched.value ||
    savingSched.value ||
    batchToggleSchedBusy.value ||
    batchDeleteSchedBusy.value,
)
const taskMutating = computed(
  () => Boolean(taskActionBusyId.value) || batchTaskBusy.value || stoppingAll.value || purgingFinished.value,
)

function supportsActiveWindow(jobType: ScheduledJob['job_type']) {
  return jobType === 'broadcast' || jobType === 'lead_followup'
}

function openEditSchedule(job: ScheduledJob) {
  if (scheduleMutating.value) return
  if (isBotTagScheduleType(job.job_type)) ensureManagedBotsLoaded()
  editingSched.value = job
  editSchedName.value = job.name
  editSchedKind.value = job.schedule_kind === 'once' ? 'once' : 'daily'
  editSchedDailyTime.value = job.daily_time || '08:30'
  editSchedRunAt.value = job.run_at ? job.run_at.replace(' ', 'T').slice(0, 16) : ''
  editSchedJitter.value = Number(job.payload?.jitter_minutes || 0)
  editSchedWeekdays.value = Array.isArray(job.payload?.weekdays)
    ? [...job.payload.weekdays].map(Number).filter((d) => d >= 1 && d <= 7)
    : []
  const isBotTaggedJob = job.job_type === 'bot_sync' || job.job_type === 'bot_broadcast'
  const rawTags = isBotTaggedJob ? job.payload?.bot_tags : job.payload?.account_tags
  editSchedTags.value = new Set(Array.isArray(rawTags) ? rawTags.map(String) : [])
  editSchedActiveStart.value = typeof job.payload?.active_start === 'string' ? job.payload.active_start.trim() : ''
  editSchedActiveEnd.value = typeof job.payload?.active_end === 'string' ? job.payload.active_end.trim() : ''
  editSchedEnabled.value = Boolean(job.enabled)
  editSchedStandbyTag.value = typeof job.payload?.standby_tag === 'string' ? job.payload.standby_tag.trim() : ''
  if (job.job_type === 'lead_followup') {
    editSchedFuSilentHours.value = Math.max(1, Number(job.payload?.silent_hours || 48))
    editSchedFuMaxFollowups.value = Math.max(0, Number(job.payload?.max_followups ?? 1))
    editSchedFuMaxLeads.value = Math.max(1, Number(job.payload?.max_leads_per_run || 80))
    editSchedFuTagFilter.value = typeof job.payload?.tag_filter === 'string' ? job.payload.tag_filter : ''
    editSchedFuMinIntent.value = Math.max(0, Math.min(100, Number(job.payload?.min_intent_score || 0)))
    editSchedFuSortBy.value = job.payload?.sort_by === 'intent_desc' ? 'intent_desc' : 'oldest'
    editSchedFuIncludeReplied.value = Boolean(job.payload?.include_replied)
    editSchedFuText.value = typeof job.payload?.content?.text === 'string' ? job.payload.content.text : ''
    const rawSteps = Array.isArray(job.payload?.followup_step_texts) ? job.payload.followup_step_texts : []
    editSchedFuStepTexts.value = [0, 1, 2, 3].map((i) => (typeof rawSteps[i] === 'string' ? rawSteps[i] : ''))
  }
  if (job.job_type === 'bot_broadcast') {
    const sc = String(job.payload?.scope || 'all').toLowerCase()
    editSchedBotScope.value = sc === 'private' || sc === 'groups' ? sc : 'all'
    editSchedBotCampaign.value = typeof job.payload?.campaign_filter === 'string' ? job.payload.campaign_filter : ''
    editSchedBotTag.value = typeof job.payload?.tag_filter === 'string' ? job.payload.tag_filter : ''
    const pm = String(job.payload?.parse_mode || 'html').toLowerCase()
    editSchedBotParseMode.value = pm === 'markdown' || pm === 'plain' ? pm : 'html'
    editSchedBotPhotoUrl.value = typeof job.payload?.photo_url === 'string' ? job.payload.photo_url : ''
    editSchedBotText.value = typeof job.payload?.text === 'string' ? job.payload.text : ''
    editSchedBotProtect.value = Boolean(job.payload?.protect_content)
    editSchedBotHasSpoiler.value = Boolean(job.payload?.has_spoiler)
    editSchedBotMessageEffectId.value =
      typeof job.payload?.message_effect_id === 'string' ? job.payload.message_effect_id : ''
    editSchedBotPin.value = Boolean(job.payload?.pin_after_send)
    editSchedBotDedup.value = Boolean(job.payload?.dedup_across_bots)
    editSchedBotAutoDelMins.value = Math.max(0, Math.min(1440, Number(job.payload?.auto_delete_after_mins || 0)))
    editSchedBotDelayMs.value = Math.max(50, Math.min(5000, Number(job.payload?.delay_ms || 80)))
    editSchedBotMaxTargets.value = Math.max(1, Math.min(5000, Number(job.payload?.max_targets_per_bot || 200)))
    const kbm = String(job.payload?.keyboard_mode || 'none').toLowerCase()
    editSchedBotKeyboardMode.value = kbm === 'persistent' || kbm === 'remove' ? kbm : 'none'
  }
  if (job.job_type === 'bot_sync') {
    editSchedBotSyncAlert.value = job.payload?.alert_on_error !== false
    editSchedBotSyncPrune.value = Boolean(job.payload?.prune_blocked_subscribers)
  }
  if (job.job_type === 'proxy_check') {
    editSchedProxyAutoReplace.value = job.payload?.auto_replace !== false
    editSchedProxyNotify.value = job.payload?.notify !== false
  }
}

watch([editSchedKind, editSchedRunAt], () => {
  if (editSchedKind.value === 'once' && !editSchedRunAt.value.trim()) {
    editSchedRunAt.value = defaultLocalRunAt(30)
  }
  const job = editingSched.value
  if (!job || editSchedEnabled.value) return
  const prevNormRunAt = job.run_at ? job.run_at.replace(' ', 'T').slice(0, 16) : ''
  if (
    job.schedule_kind === 'once' &&
    Boolean(job.last_run_at) &&
    (editSchedKind.value !== job.schedule_kind || editSchedRunAt.value !== prevNormRunAt)
  ) {
    editSchedEnabled.value = true
  }
})

function toggleEditSchedWeekday(d: number) {
  const idx = editSchedWeekdays.value.indexOf(d)
  if (idx >= 0) editSchedWeekdays.value.splice(idx, 1)
  else editSchedWeekdays.value.push(d)
  editSchedWeekdays.value.sort((a, b) => a - b)
}

function toggleEditSchedTag(t: string) {
  const next = new Set(editSchedTags.value)
  if (next.has(t)) next.delete(t)
  else next.add(t)
  editSchedTags.value = next
}

function isBotTagScheduleType(jobType: ScheduledJob['job_type']) {
  return jobType === 'bot_sync' || jobType === 'bot_broadcast'
}

function supportsDynamicTags(jobType: ScheduledJob['job_type']) {
  return [
    'login_check',
    'restriction_check',
    'sync_groups',
    'warmup',
    'join_groups',
    'lead_followup',
    'bot_sync',
    'bot_broadcast',
  ].includes(jobType)
}

async function saveEditedSchedule() {
  const job = editingSched.value
  if (!job || savingEditSched.value) return
  if (!editSchedName.value.trim()) return toast('请填写计划名称', 'error')
  if (editSchedKind.value === 'once') {
    if (!editSchedRunAt.value.trim()) {
      return toast('请选择单次执行时间', 'error')
    }
    if (editSchedEnabled.value) {
      const runTs = new Date(editSchedRunAt.value).getTime()
      if (!Number.isFinite(runTs) || runTs <= Date.now()) {
        return toast('启用中的单次计划执行时间需晚于当前时间', 'error')
      }
    }
  }
  if (editSchedKind.value === 'daily' && !editSchedDailyTime.value.trim()) {
    return toast('请选择每日触发时间', 'error')
  }
  const hasExplicitScopeIds = isBotTagScheduleType(job.job_type)
    ? Array.isArray(job.payload?.bot_ids) && job.payload.bot_ids.length > 0
    : (Array.isArray(job.payload?.account_ids) && job.payload.account_ids.length > 0) ||
      (Array.isArray(job.payload?.sender_account_ids) && job.payload.sender_account_ids.length > 0)
  if (
    isAccountScoped.value &&
    supportsDynamicTags(job.job_type) &&
    !hasExplicitScopeIds &&
    editSchedTags.value.size === 0
  ) {
    return toast('受限子账号至少需要保留 1 个授权分组标签', 'error')
  }
  const aStart = editSchedActiveStart.value.trim()
  const aEnd = editSchedActiveEnd.value.trim()
  if (supportsActiveWindow(job.job_type) && ((aStart && !aEnd) || (!aStart && aEnd))) {
    return toast('活跃发送窗口需同时填写开始和结束时间（或同时留空）', 'error')
  }
  savingEditSched.value = true
  try {
    const jitter =
      editSchedKind.value === 'daily'
        ? Math.max(0, Math.min(180, Math.floor(Number(editSchedJitter.value) || 0)))
        : 0
    const nextPayload: Record<string, any> = {
      ...(job.payload || {}),
      jitter_minutes: jitter,
      weekdays: editSchedKind.value === 'daily' ? [...editSchedWeekdays.value] : [],
    }
    if (supportsDynamicTags(job.job_type)) {
      if (isBotTagScheduleType(job.job_type)) {
        nextPayload.bot_tags = Array.from(editSchedTags.value)
      } else {
        nextPayload.account_tags = Array.from(editSchedTags.value)
      }
    }
    if (supportsActiveWindow(job.job_type)) {
      const rawStandby = editSchedStandbyTag.value.trim()
      const cleanStandby = rawStandby.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
      if (rawStandby && !cleanStandby) {
        savingEditSched.value = false
        return toast('热备标签格式无效（请勿仅包含 # 或控制字符；不启用请留空）', 'error')
      }
      nextPayload.active_start = aStart || null
      nextPayload.active_end = aEnd || null
      nextPayload.standby_tag = cleanStandby
    }
    if (job.job_type === 'lead_followup') {
      const baseText = editSchedFuText.value.trim()
      if (!baseText && (!job.payload?.content?.kind || job.payload.content.kind === 'text')) {
        savingEditSched.value = false
        return toast('请填写沉默追单默认唤醒话术', 'error')
      }
      const rawFuTag = editSchedFuTagFilter.value.trim()
      const cleanFuTag = rawFuTag.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
      if (rawFuTag && !cleanFuTag) {
        savingEditSched.value = false
        return toast('线索标签筛选格式无效（请勿仅包含 # 或控制字符；不筛选请留空）', 'error')
      }
      nextPayload.silent_hours = Math.max(1, Math.min(2160, Math.floor(Number(editSchedFuSilentHours.value) || 48)))
      nextPayload.max_followups = Math.max(0, Math.min(100, Math.floor(Number(editSchedFuMaxFollowups.value) || 0)))
      nextPayload.max_leads_per_run = Math.max(1, Math.min(1000, Math.floor(Number(editSchedFuMaxLeads.value) || 80)))
      nextPayload.tag_filter = cleanFuTag
      nextPayload.min_intent_score = Math.max(0, Math.min(100, Math.floor(Number(editSchedFuMinIntent.value) || 0)))
      nextPayload.sort_by = editSchedFuSortBy.value
      nextPayload.include_replied = Boolean(editSchedFuIncludeReplied.value)
      nextPayload.content = {
        ...(job.payload?.content || { kind: 'text', parse_mode: 'plain', link: '' }),
        text: baseText,
      }
      const stepCount = Math.min(4, Math.max(1, nextPayload.max_followups + 1))
      const steps = editSchedFuStepTexts.value.slice(0, stepCount).map((s) => s.trim())
      while (steps.length > 0 && !steps[steps.length - 1]) steps.pop()
      nextPayload.followup_step_texts = steps
    }
    if (job.job_type === 'bot_broadcast') {
      const txt = editSchedBotText.value.trim()
      const purl = editSchedBotPhotoUrl.value.trim()
      if (!txt && !purl) {
        savingEditSched.value = false
        return toast('请填写定时 Bot 广播文案或配图 URL', 'error')
      }
      if (purl.length > 2048) {
        savingEditSched.value = false
        return toast('配图 URL 长度不能超过 2048 个字符', 'error')
      }
      const botTextLimit = purl ? 1024 : 4096
      if (txt.length > botTextLimit) {
        savingEditSched.value = false
        return toast(
          `${purl ? '配图附言' : '广播正文'}长度 (${txt.length}) 超过 Telegram 上限（${botTextLimit} UTF-16 字符单位）`,
          'error',
        )
      }
      if (txt && editSchedBotParseMode.value === 'html') {
        const htmlWarn = checkTelegramHtmlTagBalance(txt)
        if (htmlWarn) {
          savingEditSched.value = false
          return toast(`广播文案 HTML 排版存在异常（${htmlWarn}），请修正或切换纯文本`, 'error')
        }
      }
      const rawBotTag = editSchedBotTag.value.trim()
      const cleanBotTag = rawBotTag.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
      if (rawBotTag && !cleanBotTag) {
        savingEditSched.value = false
        return toast('订阅者标签筛选格式无效（请勿仅包含 # 或控制字符；不筛选请留空）', 'error')
      }
      nextPayload.scope = editSchedBotScope.value
      nextPayload.campaign_filter = editSchedBotCampaign.value.trim() || null
      nextPayload.tag_filter = cleanBotTag || null
      nextPayload.parse_mode = editSchedBotParseMode.value
      nextPayload.photo_url = purl || null
      nextPayload.text = editSchedBotText.value
      nextPayload.protect_content = editSchedBotProtect.value
      nextPayload.has_spoiler = purl ? editSchedBotHasSpoiler.value : false
      nextPayload.message_effect_id = editSchedBotMessageEffectId.value || null
      nextPayload.pin_after_send = editSchedBotPin.value
      nextPayload.dedup_across_bots = editSchedBotDedup.value
      const autoDelMins = Math.floor(Number(editSchedBotAutoDelMins.value) || 0)
      nextPayload.auto_delete_after_mins = autoDelMins > 0 ? Math.min(1440, autoDelMins) : null
      nextPayload.delay_ms = Math.max(50, Math.min(5000, Math.floor(Number(editSchedBotDelayMs.value) || 80)))
      nextPayload.max_targets_per_bot = Math.max(
        1,
        Math.min(5000, Math.floor(Number(editSchedBotMaxTargets.value) || 200)),
      )
      nextPayload.keyboard_mode = editSchedBotKeyboardMode.value !== 'none' ? editSchedBotKeyboardMode.value : ''
      if (editSchedBotKeyboardMode.value !== 'none') {
        nextPayload.inline_buttons = []
      }
    }
    if (job.job_type === 'bot_sync') {
      nextPayload.alert_on_error = editSchedBotSyncAlert.value
      nextPayload.prune_blocked_subscribers = editSchedBotSyncPrune.value
    }
    if (job.job_type === 'proxy_check') {
      nextPayload.auto_replace = editSchedProxyAutoReplace.value
      nextPayload.notify = editSchedProxyNotify.value
    }
    const nextRunAt = editSchedKind.value === 'once' ? editSchedRunAt.value.replace('T', ' ') : ''
    const saved = await api.saveSchedule({
      id: job.id,
      name: editSchedName.value.trim(),
      job_type: job.job_type,
      schedule_kind: editSchedKind.value,
      daily_time: editSchedKind.value === 'daily' ? editSchedDailyTime.value : '',
      run_at: nextRunAt,
      enabled: editSchedEnabled.value,
      payload: nextPayload,
    })
    await refreshSchedules()
    if (isUnmounted) return
    editingSched.value = null
    const wasReset = Boolean(job.last_run_at) && !saved.last_run_at
    const nextHint = saved.next_run_at ? `（下次触发：${saved.next_run_at}）` : ''
    toast(
      wasReset
        ? `定时计划已按新排期重置${nextHint}`
        : `定时计划已更新${nextHint || '（原执行记录已保留）'}`,
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存定时计划失败', 'error')
  } finally {
    if (!isUnmounted) savingEditSched.value = false
  }
}

const WEEKDAY_LABELS: Record<number, string> = { 1: '一', 2: '二', 3: '三', 4: '四', 5: '五', 6: '六', 7: '日' }
const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)
const newSchedTypeOptions = computed(() => {
  const base: { value: 'login_check' | 'restriction_check' | 'proxy_check' | 'sync_groups' | 'bot_sync'; label: string }[] = [
    { value: 'login_check', label: '全号登录检测' },
    { value: 'restriction_check', label: '全号 @SpamBot 双向检测' },
    { value: 'sync_groups', label: '全号同步已加群缓存' },
    { value: 'bot_sync', label: '多 Bot 矩阵在线体检 + Webhook 告警' },
  ]
  if (!isAccountScoped.value) {
    base.push({ value: 'proxy_check', label: '代理池巡检 + 自动切坏代理' })
  }
  return base
})
const availableSchedTags = computed(() => {
  if (isAccountScoped.value) {
    return [...store.allowedTags].sort()
  }
  const s = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) s.add(t)
  }
  return Array.from(s).sort()
})
const availableBotSchedTags = computed(() => {
  if (isAccountScoped.value) {
    return [...store.allowedTags].sort()
  }
  const s = new Set<string>()
  for (const b of store.managedBots) {
    for (const t of b.tags || []) s.add(t)
  }
  for (const t of availableSchedTags.value) s.add(t)
  return Array.from(s).sort()
})
const activeNewSchedTagOptions = computed(() =>
  newSchedJobType.value === 'bot_sync' ? availableBotSchedTags.value : availableSchedTags.value,
)
const editSchedTagOptions = computed(() => {
  const base =
    editingSched.value && isBotTagScheduleType(editingSched.value.job_type)
      ? availableBotSchedTags.value
      : availableSchedTags.value
  const knownSet = new Set(base)
  const merged = [...base]
  for (const tg of editSchedTags.value) {
    if (!knownSet.has(tg)) merged.push(tg)
  }
  return merged.map((tg) => ({ tag: tg, orphan: !knownSet.has(tg) }))
})

const schedImportInputRef = ref<HTMLInputElement | null>(null)
const importingSchedules = ref(false)
let isUnmounted = false

async function onImportSchedulesJsonFile(ev: Event) {
  const input = ev.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  if (!file || importingSchedules.value) return
  if (file.size > 2 * 1024 * 1024) {
    return toast('导入文件过大（上限 2 MB）', 'error')
  }
  importingSchedules.value = true
  try {
    const text = await file.text()
    if (isUnmounted) return
    const raw = JSON.parse(text)
    const items: any[] = Array.isArray(raw) ? raw : Array.isArray(raw?.schedules) ? raw.schedules : []
    if (items.length === 0) {
      return toast('JSON 文件中未找到可导入的定时计划数组', 'error')
    }
    const capped = items.slice(0, 50)
    let okCount = 0
    let failCount = 0
    for (const item of capped) {
      if (isUnmounted) break
      if (!item || typeof item !== 'object') {
        failCount += 1
        continue
      }
      const name = String(item.name || '').trim()
      const jobType = String(item.job_type || '').trim()
      const schedKind = item.schedule_kind === 'once' ? 'once' : 'daily'
      if (!name || !jobType || !item.payload || typeof item.payload !== 'object') {
        failCount += 1
        continue
      }
      try {
        await api.saveSchedule({
          name: `${name} (导入)`,
          job_type: jobType as ScheduledJob['job_type'],
          schedule_kind: schedKind,
          run_at: schedKind === 'once' ? String(item.run_at || '') : '',
          daily_time: schedKind === 'daily' ? String(item.daily_time || '09:00') : '',
          enabled: false,
          payload: item.payload,
        })
        okCount += 1
      } catch {
        failCount += 1
      }
    }
    if (okCount > 0) await refreshSchedules()
    if (!isUnmounted) {
      toast(
        `已导入 ${okCount} 条定时计划（默认暂停，请核对后启用）${failCount > 0 ? `，跳过失败 ${failCount} 条` : ''}`,
        okCount > 0 ? 'success' : 'error',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '解析定时计划 JSON 失败', 'error')
  } finally {
    if (!isUnmounted) importingSchedules.value = false
  }
}

function exportVisibleSchedulesJson() {
  const list = filteredSchedules.value
  if (list.length === 0) return toast('当前没有可导出的定时计划', 'info')
  const payload = list.map((j) => ({
    name: j.name,
    job_type: j.job_type,
    schedule_kind: j.schedule_kind,
    run_at: j.run_at,
    daily_time: j.daily_time,
    enabled: j.enabled,
    payload: j.payload,
  }))
  const blob = new Blob([JSON.stringify(payload, null, 2) + '\n'], {
    type: 'application/json;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `asp-schedules-${new Date().toISOString().slice(0, 10).replace(/-/g, '')}.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${payload.length} 条定时计划配置 JSON`, 'success')
}

function ensureManagedBotsLoaded() {
  if (store.role !== 'support' && store.managedBots.length === 0) {
    api
      .listBots()
      .then((res) => {
        if (store.authenticated && res?.bots) {
          store.managedBots = res.bots
        }
      })
      .catch(() => {})
  }
}

function openNewSchedModal() {
  if (scheduleMutating.value) return
  ensureManagedBotsLoaded()
  if (isAccountScoped.value) {
    if (newSchedJobType.value === 'proxy_check') newSchedJobType.value = 'login_check'
    if (newSchedTags.value.size === 0 && store.allowedTags.length > 0) {
      newSchedTags.value = new Set(store.allowedTags)
    }
  }
  if (!newSchedRunAt.value.trim()) {
    newSchedRunAt.value = defaultLocalRunAt(30)
  }
  showNewSched.value = true
}

function toggleNewSchedWeekday(d: number) {
  const idx = newSchedWeekdays.value.indexOf(d)
  if (idx >= 0) newSchedWeekdays.value.splice(idx, 1)
  else newSchedWeekdays.value.push(d)
  newSchedWeekdays.value.sort((a, b) => a - b)
}

function toggleNewSchedTag(t: string) {
  const next = new Set(newSchedTags.value)
  if (next.has(t)) next.delete(t)
  else next.add(t)
  newSchedTags.value = next
}

function formatScheduleCycle(j: ScheduledJob): string {
  if (j.schedule_kind !== 'daily') return `单次 ${j.run_at}`
  const jitter = Number(j.payload?.jitter_minutes || 0)
  const wds: number[] = Array.isArray(j.payload?.weekdays) ? j.payload.weekdays : []
  const wdText = wds.length > 0 ? ` 周${wds.map((d) => WEEKDAY_LABELS[d] || d).join('')}` : ''
  const jText = jitter > 0 ? ` (±${jitter}分)` : ''
  return `每日 ${j.daily_time}${jText}${wdText}`
}

function formatNextRunCountdown(nextRunAt?: string): string {
  if (!nextRunAt) return ''
  const normalized = nextRunAt.replace(' ', 'T')
  const targetMs = Date.parse(normalized)
  if (Number.isNaN(targetMs)) return ''
  const diffMins = Math.round((targetMs - nowTick.value) / 60000)
  if (diffMins <= 0) return '即将触发'
  if (diffMins < 60) return `${diffMins} 分钟后`
  const hours = Math.floor(diffMins / 60)
  const mins = diffMins % 60
  if (hours < 24) return mins > 0 ? `${hours} 小时 ${mins} 分后` : `${hours} 小时后`
  const days = Math.floor(hours / 24)
  const remH = hours % 24
  return remH > 0 ? `${days} 天 ${remH} 小时后` : `${days} 天后`
}

function isFinishedStatus(status: string): boolean {
  return !['执行中', '正在停止', '已中断，待继续'].includes(status)
}

const runningCount = computed(
  () => store.tasks.filter((t) => ['执行中', '正在停止'].includes(t.status)).length,
)
const recoverableCount = computed(
  () => store.tasks.filter((t) => canResumeTask(t)).length,
)
const finishedCount = computed(
  () => store.tasks.filter((t) => isFinishedStatus(t.status)).length,
)
const withFailuresCount = computed(
  () =>
    store.tasks.filter(
      (t) => t.failed > 0 || t.status === '异常结束' || t.status === '完成（有失败）',
    ).length,
)

function taskOriginRoleName(t: TaskRecord): string {
  const rid = typeof t.config?.role_id === 'string' ? t.config.role_id.trim() : ''
  if (rid) {
    const found = store.accountRoles.find((r) => r.id === rid)
    if (found) return found.name
  }
  return typeof t.config?.role_name === 'string' ? t.config.role_name.trim() : ''
}

function jumpToTaskRole(t: TaskRecord) {
  const rName = taskOriginRoleName(t)
  if (!rName || store.role === 'support') return
  store.rolesPresetSearch = rName
  emit('navigate', 'roles')
}

function taskOriginSchedule(t: TaskRecord): ScheduledJob | null {
  const sid = typeof t.config?._scheduled_job_id === 'string' ? t.config._scheduled_job_id.trim() : ''
  if (!sid) return null
  return store.schedules.find((j) => j.id === sid) || null
}

function jumpToTaskSchedule(t: TaskRecord) {
  const job = taskOriginSchedule(t)
  if (!job) return
  activeSection.value = 'schedules'
  schedStatusFilter.value = 'all'
  schedTypeFilter.value = 'all'
  schedSearch.value = job.name
}

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  return store.tasks.filter((t) => {
    if (kindFilter.value !== 'all' && t.kind !== kindFilter.value) return false
    if (statusFilter.value === 'running' && !['执行中', '正在停止'].includes(t.status)) return false
    if (statusFilter.value === 'recoverable' && !canResumeTask(t)) return false
    if (
      statusFilter.value === 'with_failures' &&
      !(t.failed > 0 || t.status === '异常结束' || t.status === '完成（有失败）')
    ) {
      return false
    }
    if (statusFilter.value === 'finished' && !isFinishedStatus(t.status)) return false
    if (!q) return true
    const roleName = taskOriginRoleName(t).toLowerCase()
    const schedName = (taskOriginSchedule(t)?.name || '').toLowerCase()
    return (
      t.name.toLowerCase().includes(q) ||
      t.status.toLowerCase().includes(q) ||
      t.summary.toLowerCase().includes(q) ||
      roleName.includes(q) ||
      schedName.includes(q)
    )
  })
})

function escapeCsvCell(val: string | number | undefined | null): string {
  const raw = String(val ?? '').replace(/\r?\n/g, ' ')
  const safe = /^[\s\uFEFF]*[=+\-@]/.test(raw) ? `'${raw}` : raw
  if (/[",]/.test(safe)) return `"${safe.replace(/"/g, '""')}"`
  return safe
}

function exportFilteredTasksCsv() {
  const rows = selectedTasksList.value.length > 0 ? selectedTasksList.value : filtered.value
  if (rows.length === 0) return toast('当前筛选下没有可导出的任务记录', 'info')
  const header = [
    'id',
    'name',
    'kind_label',
    'status',
    'origin_source',
    'total',
    'succeeded',
    'skipped',
    'failed',
    'summary',
    'created_at',
    'updated_at',
  ]
  const lines = [header.join(',')]
  for (const t of rows) {
    const rName = taskOriginRoleName(t)
    const sJob = taskOriginSchedule(t)
    const origin = rName ? `角色:${rName}` : sJob ? `定时:${sJob.name}` : '手动发起'
    lines.push(
      [
        t.id,
        t.name,
        taskKindName(t.kind),
        t.status,
        origin,
        t.total,
        t.succeeded,
        t.skipped,
        t.failed,
        t.summary,
        t.created_at,
        t.updated_at || '',
      ]
        .map(escapeCsvCell)
        .join(','),
    )
  }
  const blob = new Blob(['\uFEFF' + lines.join('\r\n') + '\r\n'], {
    type: 'text/csv;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tasks-ledger-${new Date().toISOString().slice(0, 10)}.csv`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(
    `已导出 ${rows.length} 条任务执行台账 CSV${selectedTasksList.value.length > 0 ? '（仅所选任务）' : ''}`,
    'success',
  )
}

const taskTotalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / taskPageSize.value)))
watch([activeSection, taskPage, () => store.detailTaskId], () => {
  openTaskRowMenuId.value = null
})

watch([kindFilter, statusFilter, search], () => {
  taskPage.value = 1
  openTaskRowMenuId.value = null
})
watch(taskTotalPages, (tp) => {
  if (taskPage.value > tp) taskPage.value = tp
})
const taskPageRows = computed(() => {
  const start = (taskPage.value - 1) * taskPageSize.value
  return filtered.value.slice(start, start + taskPageSize.value)
})

// 任务多选与精准批量操作状态（自动剔除已被删除或不可操作的任务 ID）
watch(
  () => store.tasks.map((t) => t.id),
  (ids) => {
    const valid = new Set(ids)
    let changed = false
    const next = new Set<string>()
    for (const id of selectedTaskIds.value) {
      if (valid.has(id)) next.add(id)
      else changed = true
    }
    if (changed) selectedTaskIds.value = next
  },
)

const selectableFilteredTasks = computed(() => filtered.value.filter((t) => canMutateTask(t)))
const selectablePageRows = computed(() => taskPageRows.value.filter((t) => canMutateTask(t)))
const allPageTasksSelected = computed(
  () =>
    selectablePageRows.value.length > 0 &&
    selectablePageRows.value.every((t) => selectedTaskIds.value.has(t.id)),
)
const selectedTasksList = computed(() =>
  filtered.value.filter((t) => selectedTaskIds.value.has(t.id) && canMutateTask(t)),
)
const selectedRunningIds = computed(() =>
  selectedTasksList.value.filter((t) => ['执行中', '正在停止'].includes(t.status)).map((t) => t.id),
)
const selectedResumableIds = computed(() =>
  selectedTasksList.value.filter((t) => canResumeTask(t)).map((t) => t.id),
)
const selectedRetryableFailedIds = computed(() =>
  selectedTasksList.value.filter((t) => canRetryFailedTask(t)).map((t) => t.id),
)
const selectedDeletableIds = computed(() =>
  selectedTasksList.value.filter((t) => !['执行中', '正在停止'].includes(t.status)).map((t) => t.id),
)

function toggleTaskRow(id: string) {
  const next = new Set(selectedTaskIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedTaskIds.value = next
}

function toggleCurrentTaskPage() {
  const next = new Set(selectedTaskIds.value)
  if (allPageTasksSelected.value) {
    for (const t of selectablePageRows.value) next.delete(t.id)
  } else {
    for (const t of selectablePageRows.value) next.add(t.id)
  }
  selectedTaskIds.value = next
}

function selectAllFilteredTasks() {
  selectedTaskIds.value = new Set(selectableFilteredTasks.value.map((t) => t.id))
}

async function batchStopSelectedTasks() {
  const ids = selectedRunningIds.value
  if (ids.length === 0 || taskMutating.value) return
  batchTaskBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量停止 ${ids.length} 个运行中任务`,
      message: '仅向当前勾选的运行中任务发送安全停止信号，其余常驻监听与群发任务不受影响。确认停止？',
      confirmText: '确认批量停止',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchTasks('stop', ids)
    if (isUnmounted) return
    toast(
      `已向 ${res.succeeded} 个勾选任务发送停止指令${res.skipped > 0 ? `（跳过非运行 ${res.skipped} 项）` : ''}`,
      'info',
    )
    selectedTaskIds.value = new Set()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量停止任务失败', 'error')
  } finally {
    if (!isUnmounted) batchTaskBusy.value = false
  }
}

async function batchResumeSelectedTasks() {
  const ids = selectedResumableIds.value
  if (ids.length === 0 || taskMutating.value) return
  batchTaskBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量恢复 ${ids.length} 条可续跑任务`,
      message: '将对已勾选的已中断/已停止/含失败任务执行断点续跑（自动跳过已完成和结果未知项，已完成任务不会被重复执行）。确认恢复？',
      confirmText: `确认批量恢复 (${ids.length})`,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchTasks('resume', ids)
    if (isUnmounted) return
    toast(
      `已恢复执行 ${res.succeeded} 条勾选任务${res.skipped > 0 ? `（跳过不可恢复/运行中 ${res.skipped} 项）` : ''}`,
      res.succeeded > 0 ? 'success' : 'info',
    )
    selectedTaskIds.value = new Set()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量恢复任务失败', 'error')
  } finally {
    if (!isUnmounted) batchTaskBusy.value = false
  }
}

async function batchRetryFailedSelectedTasks() {
  const ids = selectedRetryableFailedIds.value.slice(0, 20)
  if (ids.length === 0 || taskMutating.value) return
  batchTaskBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量仅重跑 ${ids.length} 条任务的失败项`,
      message:
        '将对所选已完结且含明确失败项的任务启动「仅重跑失败项」（自动跳过已成功与结果未知项，单批上限 20 条）。确认执行？',
      confirmText: `确认重跑 (${ids.length})`,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchTasks('retry_failed', ids)
    if (isUnmounted) return
    toast(
      `已对 ${res.succeeded} 条任务启动仅重跑失败项${res.skipped > 0 ? `（跳过无明确可重跑项 ${res.skipped} 条）` : ''}`,
      res.succeeded > 0 ? 'success' : 'info',
    )
    selectedTaskIds.value = new Set()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量重跑失败项失败', 'error')
  } finally {
    if (!isUnmounted) batchTaskBusy.value = false
  }
}

async function batchDeleteSelectedTasks() {
  const ids = selectedDeletableIds.value
  if (ids.length === 0 || taskMutating.value) return
  const runningSkipped = selectedRunningIds.value.length
  batchTaskBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${ids.length} 条任务记录`,
      message: `将永久删除所选 ${ids.length} 条已结束/待恢复任务及其断点明细（已执行的 Telegram 操作不会撤回）${
        runningSkipped > 0 ? `；另有 ${runningSkipped} 个运行中任务将自动跳过保留` : ''
      }。确认删除？`,
      confirmText: '确认批量删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchTasks('delete', ids)
    if (isUnmounted) return
    toast(
      `已删除 ${res.succeeded} 条勾选任务记录${res.skipped > 0 ? `（跳过运行中 ${res.skipped} 项）` : ''}`,
      'success',
    )
    const next = new Set(selectedTaskIds.value)
    for (const id of ids) next.delete(id)
    selectedTaskIds.value = next
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除任务失败', 'error')
  } finally {
    if (!isUnmounted) batchTaskBusy.value = false
  }
}
const hasTaskFilters = computed(
  () => Boolean(kindFilter.value !== 'all' || statusFilter.value !== 'all' || search.value.trim()),
)
function resetTaskFilters() {
  kindFilter.value = 'all'
  statusFilter.value = 'all'
  search.value = ''
  taskPage.value = 1
}

function jobTypeLabel(t: ScheduledJob['job_type']) {
  if (t === 'broadcast') return '定时群发'
  if (t === 'bot_broadcast') return 'Bot 定时广播'
  if (t === 'bot_sync') return 'Bot 矩阵巡检'
  if (t === 'login_check') return '登录体检'
  if (t === 'warmup') return '自动养号'
  if (t === 'join_groups') return '定时加群'
  if (t === 'proxy_check') return '代理池巡检'
  if (t === 'lead_followup') return 'CRM 沉默追单'
  if (t === 'sync_groups') return '同步群缓存'
  return '双向体检'
}

const filteredSchedules = computed(() => {
  const q = schedSearch.value.trim().toLowerCase()
  return store.schedules.filter((j) => {
    if (schedStatusFilter.value === 'enabled' && !j.enabled) return false
    if (schedStatusFilter.value === 'paused' && j.enabled) return false
    if (
      schedStatusFilter.value === 'failed' &&
      !isScheduleLastFailed(j.last_status) &&
      (j.consecutive_failures || 0) === 0
    ) {
      return false
    }
    if (schedStatusFilter.value === 'circuit_broken' && !isScheduleCircuitBroken(j)) return false
    if (schedTypeFilter.value !== 'all' && j.job_type !== schedTypeFilter.value) return false
    if (!q) return true
    const accTags = Array.isArray(j.payload?.account_tags) ? j.payload.account_tags.join(' ') : ''
    const botTags = Array.isArray(j.payload?.bot_tags) ? j.payload.bot_tags.join(' ') : ''
    const tags = `${accTags} ${botTags}`.trim()
    return (
      j.name.toLowerCase().includes(q) ||
      jobTypeLabel(j.job_type).toLowerCase().includes(q) ||
      tags.toLowerCase().includes(q) ||
      (j.last_status || '').toLowerCase().includes(q)
    )
  })
})

const expandedScheduleHistoryId = ref<string | null>(null)
const tasksByScheduleId = computed(() => {
  const map = new Map<string, TaskRecord[]>()
  for (const t of store.tasks) {
    const sid = typeof t.config?._scheduled_job_id === 'string' ? t.config._scheduled_job_id : ''
    if (!sid) continue
    const arr = map.get(sid)
    if (arr) arr.push(t)
    else map.set(sid, [t])
  }
  for (const arr of map.values()) {
    arr.sort((a, b) => (b.created_at || '').localeCompare(a.created_at || ''))
  }
  return map
})

function toggleScheduleHistory(schedId: string) {
  expandedScheduleHistoryId.value = expandedScheduleHistoryId.value === schedId ? null : schedId
}

function scheduleDripStepCount(j: ScheduledJob): number {
  const steps = j.payload?.followup_step_texts
  if (!Array.isArray(steps)) return 0
  return steps.filter((s: unknown) => typeof s === 'string' && s.trim().length > 0).length
}

const enabledVisibleSchedules = computed(() => filteredSchedules.value.filter((j) => j.enabled))
const pausedVisibleSchedules = computed(() => filteredSchedules.value.filter((j) => !j.enabled))

watch(
  () => store.schedules.map((j) => j.id),
  (ids) => {
    const valid = new Set(ids)
    let changed = false
    const next = new Set<string>()
    for (const id of selectedScheduleIds.value) {
      if (valid.has(id)) next.add(id)
      else changed = true
    }
    if (changed) selectedScheduleIds.value = next
    if (editingSched.value && !valid.has(editingSched.value.id) && !savingEditSched.value) {
      editingSched.value = null
    }
    if (expandedScheduleHistoryId.value && !valid.has(expandedScheduleHistoryId.value)) {
      expandedScheduleHistoryId.value = null
    }
  },
)

const selectedVisibleSchedules = computed(() =>
  filteredSchedules.value.filter((j) => selectedScheduleIds.value.has(j.id)),
)
const allVisibleSchedulesSelected = computed(
  () =>
    filteredSchedules.value.length > 0 &&
    filteredSchedules.value.every((j) => selectedScheduleIds.value.has(j.id)),
)
const selectedEnabledScheduleIds = computed(() =>
  selectedVisibleSchedules.value.filter((j) => j.enabled).map((j) => j.id),
)
const selectedPausedScheduleIds = computed(() =>
  selectedVisibleSchedules.value.filter((j) => !j.enabled).map((j) => j.id),
)

function toggleScheduleRow(id: string) {
  const next = new Set(selectedScheduleIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedScheduleIds.value = next
}

function toggleAllVisibleSchedules() {
  const next = new Set(selectedScheduleIds.value)
  if (allVisibleSchedulesSelected.value) {
    for (const j of filteredSchedules.value) next.delete(j.id)
  } else {
    for (const j of filteredSchedules.value) next.add(j.id)
  }
  selectedScheduleIds.value = next
}

async function recoverAllCircuitBrokenSchedules() {
  if (scheduleMutating.value || store.role === 'support') return
  const targets = circuitBrokenSchedules.value
  if (targets.length === 0) return
  const ok = await askConfirm({
    title: `一键解除熔断并重启 ${targets.length} 条定时计划`,
    message: `确认重新启用已自动熔断暂停的 ${targets.length} 条定时计划？恢复后将自动清零连败计数并按原定周期继续自动调度，请先确认对应代理或账号已恢复健康。`,
    confirmText: `确认恢复 (${targets.length})`,
  })
  if (!ok || isUnmounted) return
  batchToggleSchedBusy.value = true
  try {
    const res = await api.batchToggleSchedules(
      true,
      targets.map((j) => j.id),
    )
    if (isUnmounted) return
    if (schedStatusFilter.value === 'circuit_broken') schedStatusFilter.value = 'all'
    await refreshSchedules()
    if (!isUnmounted) {
      toast(`已解除熔断并恢复启用 ${res.updated} 条定时计划（连败计数已清零）`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量恢复熔断计划失败', 'error')
  } finally {
    if (!isUnmounted) batchToggleSchedBusy.value = false
  }
}

async function batchToggleSelectedSchedules(enable: boolean) {
  if (scheduleMutating.value) return
  const ids = enable ? selectedPausedScheduleIds.value : selectedEnabledScheduleIds.value
  if (ids.length === 0) {
    return toast(enable ? '所选定时计划均已处于启用状态' : '所选定时计划均已处于暂停状态', 'info')
  }
  batchToggleSchedBusy.value = true
  try {
    const res = await api.batchToggleSchedules(enable, ids)
    if (isUnmounted) return
    await refreshSchedules()
    if (!isUnmounted) {
      toast(
        `已${enable ? '启用' : '暂停'} ${res.updated} 条所选定时计划`,
        res.updated > 0 ? 'success' : 'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量切换所选定时计划失败', 'error')
  } finally {
    batchToggleSchedBusy.value = false
  }
}

async function batchDeleteSelectedSchedules() {
  if (scheduleMutating.value) return
  const targets = selectedVisibleSchedules.value
  if (targets.length === 0) return
  batchDeleteSchedBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${targets.length} 条定时计划`,
      message: `确定永久删除已勾选的 ${targets.length} 条定时计划？删除后不再自动触发，但不影响已启动的历史任务记录。`,
      confirmText: `确认删除 (${targets.length})`,
      danger: true,
    })
    if (!ok || isUnmounted) return
    const ids = targets.map((j) => j.id)
    const res = await api.batchDeleteSchedules(ids)
    if (isUnmounted) return
    const next = new Set(selectedScheduleIds.value)
    for (const id of ids) next.delete(id)
    selectedScheduleIds.value = next
    if (editingSched.value && ids.includes(editingSched.value.id)) {
      editingSched.value = null
    }
    await refreshSchedules()
    if (!isUnmounted) {
      toast(`已批量删除 ${res.deleted} 条定时计划`, res.deleted > 0 ? 'success' : 'info')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除定时计划失败', 'error')
  } finally {
    if (!isUnmounted) batchDeleteSchedBusy.value = false
  }
}

async function batchToggleVisibleSchedules(enable: boolean) {
  if (scheduleMutating.value) return
  const targets = enable ? pausedVisibleSchedules.value : enabledVisibleSchedules.value
  if (targets.length === 0) return
  const hasFilter =
    Boolean(schedSearch.value.trim()) ||
    schedStatusFilter.value !== 'all' ||
    schedTypeFilter.value !== 'all'
  batchToggleSchedBusy.value = true
  try {
    const ok = await askConfirm({
      title: enable ? `批量启用 ${targets.length} 条定时计划` : `批量暂停 ${targets.length} 条定时计划`,
      message: enable
        ? `确定立即启用当前${hasFilter ? '筛选范围内的' : '全部已暂停的'} ${targets.length} 条定时计划？恢复后将按各自周期自动触发。`
        : `确定立即暂停当前${hasFilter ? '筛选范围内的' : '全部启用中的'} ${targets.length} 条定时计划？（适用于代理切换、维护窗口或紧急止损，可随时一键恢复）`,
      confirmText: enable ? '确认全部启用' : '确认全部暂停',
      danger: !enable,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchToggleSchedules(
      enable,
      hasFilter ? targets.map((j) => j.id) : [],
    )
    if (isUnmounted) return
    await refreshSchedules()
    if (!isUnmounted) {
      toast(
        `已${enable ? '启用' : '暂停'} ${res.updated} 条定时计划`,
        res.updated > 0 ? 'success' : 'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量切换定时计划失败', 'error')
  } finally {
    if (!isUnmounted) batchToggleSchedBusy.value = false
  }
}

async function createHealthSchedule() {
  if (savingSched.value) return
  if (!newSchedName.value.trim()) return toast('请填写计划名称', 'error')
  if (newSchedKind.value === 'once') {
    if (!newSchedRunAt.value.trim()) {
      return toast('请选择单次执行时间', 'error')
    }
    const runTs = new Date(newSchedRunAt.value).getTime()
    if (!Number.isFinite(runTs) || runTs <= Date.now()) {
      return toast('单次执行时间必须晚于当前时间', 'error')
    }
  }
  if (newSchedKind.value === 'daily' && !newSchedDailyTime.value.trim()) {
    return toast('请选择每日触发时间', 'error')
  }
  if (isAccountScoped.value && newSchedJobType.value !== 'proxy_check' && newSchedTags.value.size === 0) {
    return toast('受限子账号请至少选择 1 个授权分组标签', 'error')
  }
  savingSched.value = true
  try {
    const jitter =
      newSchedKind.value === 'daily'
        ? Math.max(0, Math.min(180, Math.floor(Number(newSchedJitter.value) || 0)))
        : 0
    const weekdays = newSchedKind.value === 'daily' ? [...newSchedWeekdays.value] : []
    const payload =
      newSchedJobType.value === 'proxy_check'
        ? {
            auto_replace: newSchedProxyAutoReplace.value,
            notify: true,
            jitter_minutes: jitter,
            weekdays,
          }
        : newSchedJobType.value === 'bot_sync'
          ? {
              bot_ids: [],
              bot_tags: Array.from(newSchedTags.value),
              alert_on_error: newSchedBotSyncAlert.value,
              prune_blocked_subscribers: newSchedBotSyncPrune.value,
              jitter_minutes: jitter,
              weekdays,
            }
          : {
              account_ids: [],
              account_tags: Array.from(newSchedTags.value),
              interval: 3,
              concurrency: newSchedConcurrency.value,
              jitter_minutes: jitter,
              weekdays,
            }
    await api.saveSchedule({
      name: newSchedName.value.trim(),
      job_type: newSchedJobType.value,
      schedule_kind: newSchedKind.value,
      daily_time: newSchedKind.value === 'daily' ? newSchedDailyTime.value : '',
      run_at: newSchedKind.value === 'once' ? newSchedRunAt.value.replace('T', ' ') : '',
      enabled: true,
      payload,
    })
    if (isUnmounted) return
    await refreshSchedules()
    if (isUnmounted) return
    showNewSched.value = false
    toast('定时巡检计划已创建', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建计划失败', 'error')
  } finally {
    if (!isUnmounted) savingSched.value = false
  }
}

async function toggleSchedule(job: ScheduledJob) {
  if (scheduleMutating.value) return
  togglingSchedId.value = job.id
  try {
    await api.toggleSchedule(job.id, !job.enabled)
    if (isUnmounted) return
    await refreshSchedules()
    if (!isUnmounted) toast(job.enabled ? '已暂停该定时计划' : '已启用该定时计划', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换定时计划状态失败', 'error')
  } finally {
    togglingSchedId.value = ''
  }
}

async function cloneSchedule(job: ScheduledJob) {
  if (scheduleMutating.value) return
  cloningSchedId.value = job.id
  try {
    const copyName = `${job.name} (副本)`.slice(0, 76)
    const created = await api.saveSchedule({
      name: copyName,
      job_type: job.job_type,
      schedule_kind: job.schedule_kind,
      daily_time: job.daily_time,
      run_at: job.run_at,
      enabled: false,
      payload: JSON.parse(JSON.stringify(job.payload || {})),
    })
    if (isUnmounted) return
    await refreshSchedules()
    if (isUnmounted) return
    cloningSchedId.value = ''
    openEditSchedule(created)
    toast(`已克隆定时计划「${copyName}」（默认暂停态，修改时间/标签后即可启用）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '克隆定时计划失败', 'error')
  } finally {
    cloningSchedId.value = ''
  }
}

async function removeSchedule(job: ScheduledJob) {
  if (scheduleMutating.value) return
  deletingSchedId.value = job.id
  try {
    const ok = await askConfirm({
      title: '删除定时计划',
      message: `确定删除定时计划「${job.name}」？`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteSchedule(job.id)
    if (isUnmounted) return
    if (editingSched.value?.id === job.id) editingSched.value = null
    await refreshSchedules()
    if (!isUnmounted) toast('定时计划已删除', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除定时计划失败', 'error')
  } finally {
    if (!isUnmounted) deletingSchedId.value = ''
  }
}

async function runScheduleNow(job: ScheduledJob) {
  if (scheduleMutating.value) return
  runningSchedId.value = job.id
  try {
    const ok = await askConfirm({
      title: '立即触发定时计划',
      message: `立即手动执行一次定时计划「${job.name}」？不会改变该计划原本的启用状态与周期。`,
      confirmText: '立即执行',
    })
    if (!ok || isUnmounted) return
    const res = await api.runScheduleNow(job.id)
    if (isUnmounted) return
    await refreshSchedules()
    if (!isUnmounted) toast(res.message || '已触发执行', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '触发失败', 'error')
  } finally {
    if (!isUnmounted) runningSchedId.value = ''
  }
}

async function purgeFinished() {
  if (taskMutating.value) return
  if (finishedCount.value === 0) return toast('当前没有可清理的已结束任务', 'info')
  const scopeHint = isAccountScoped.value ? '本组 ' : ''
  purgingFinished.value = true
  try {
    const ok = await askConfirm({
      title: '一键清理已结束任务',
      message: `将永久清理 ${scopeHint}${finishedCount.value} 条已结束（含已完成、已停止、完成有失败及异常结束）任务记录及其明细，运行中与待恢复断点任务完全保留。确认继续？`,
      confirmText: '确认清理',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.purgeFinishedTasks()
    if (!isUnmounted) toast(`已清理 ${res.deleted} 条已结束任务记录`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清理失败', 'error')
  } finally {
    if (!isUnmounted) purgingFinished.value = false
  }
}

async function stop(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    await api.stopTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止任务失败', 'error')
  } finally {
    taskActionBusyId.value = ''
  }
}
async function resume(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    await api.resumeTask(id)
    if (!isUnmounted) toast('任务已恢复执行（自动跳过已完成和结果未知项）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复任务失败', 'error')
  } finally {
    taskActionBusyId.value = ''
  }
}
async function cloneTask(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.cloneTask(id)
    if (isUnmounted) return
    toast('已一键复刻任务配置并启动', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '复刻任务失败', 'error')
  } finally {
    taskActionBusyId.value = ''
  }
}
async function retryFailed(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.retryFailedTask(id)
    if (isUnmounted) return
    toast('已仅重跑明确失败的目标项', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重跑失败项失败', 'error')
  } finally {
    taskActionBusyId.value = ''
  }
}
async function del(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    const ok = await askConfirm({
      title: '删除任务与断点记录',
      message: '确定删除此任务及其保存的恢复进度？已执行的操作不会撤回。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}
async function stopAll() {
  if (taskMutating.value) return
  if (runningCount.value === 0) return toast('当前没有正在运行的任务', 'info')
  const scopeHint = isAccountScoped.value ? '本组 ' : ''
  stoppingAll.value = true
  try {
    const ok = await askConfirm({
      title: '停止全部运行中任务',
      message: `将向当前 ${scopeHint}${runningCount.value} 个运行中任务发送安全停止信号，完成后可在列表随时断点恢复。`,
      confirmText: '停止全部任务',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.stopAllTasks()
    if (!isUnmounted) toast(`已向 ${res.stopping} 个运行中任务发送停止信号`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止全部任务失败', 'error')
  } finally {
    if (!isUnmounted) stoppingAll.value = false
  }
}

useEscapeKey(
  () => Boolean(!store.detailTaskId && (openTaskRowMenuId.value || editingSched.value || showNewSched.value)),
  () => {
    if (openTaskRowMenuId.value) openTaskRowMenuId.value = null
    else if (editingSched.value && !savingEditSched.value) editingSched.value = null
    else if (showNewSched.value && !savingSched.value) showNewSched.value = false
  },
)

onMounted(() => {
  tickTimer = setInterval(() => {
    nowTick.value = Date.now()
  }, 30000)
})

onBeforeUnmount(() => {
  isUnmounted = true
  if (tickTimer) {
    clearInterval(tickTimer)
    tickTimer = null
  }
})
</script>

<template>
  <div class="space-y-4">
    <!-- 顶部分区导航条：任务与断点恢复 vs 定时计划任务 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-4 py-2.5">
      <div class="flex flex-wrap items-center gap-1">
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] px-3 py-1.5 text-xs font-medium transition-colors"
          :class="
            activeSection === 'tasks'
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="activeSection = 'tasks'"
        >
          <Activity class="h-3.5 w-3.5" />
          <span>任务与断点恢复</span>
          <span
            v-if="runningCount > 0"
            class="rounded-full bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10px] font-semibold leading-none text-[var(--accent)] tabular-nums"
          >
            {{ runningCount }} 运行中
          </span>
          <span
            v-else-if="recoverableCount > 0"
            class="rounded-full bg-amber-500/15 px-1.5 py-0.5 text-[10px] font-semibold leading-none text-amber-700 tabular-nums dark:text-amber-300"
          >
            {{ recoverableCount }} 待恢复
          </span>
          <span
            v-else
            class="rounded-full bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10px] leading-none text-[var(--muted)] tabular-nums"
          >
            {{ store.tasks.length }}
          </span>
        </button>
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] px-3 py-1.5 text-xs font-medium transition-colors"
          :class="
            activeSection === 'schedules'
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="activeSection = 'schedules'"
        >
          <CalendarClock class="h-3.5 w-3.5" />
          <span>定时计划任务</span>
          <span class="rounded-full bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10px] leading-none text-[var(--muted)] tabular-nums">
            {{ enabledSchedulesTotal }}/{{ store.schedules.length }}
          </span>
        </button>
      </div>
      <div class="flex flex-wrap items-center gap-3 text-[11.5px] text-[var(--muted)] tabular-nums">
        <span>运行中 <strong class="text-[var(--ink)]">{{ runningCount }}</strong></span>
        <span>·</span>
        <span>待恢复 <strong :class="recoverableCount > 0 ? 'text-amber-600 dark:text-amber-400' : 'text-[var(--ink)]'">{{ recoverableCount }}</strong></span>
        <span>·</span>
        <span>启用定时 <strong class="text-[var(--accent)]">{{ enabledSchedulesTotal }}</strong></span>
      </div>
    </div>

    <!-- Scheduled Jobs Panel (Unattended Automation) -->
    <div v-show="activeSection === 'schedules'" class="card overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3.5">
        <div class="flex items-center gap-2">
          <CalendarClock class="h-4 w-4 text-[var(--accent)]" />
          <div>
            <h3 class="text-[14px] font-semibold text-[var(--ink)]">
              定时计划任务 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ store.schedules.length }})</span>
            </h3>
            <p class="text-[11.5px] text-[var(--muted)]">
              支持服务端每日定时全号体检，以及在「批量群发」中一键加入的单次/每日定时群发计划。
            </p>
          </div>
        </div>
        <div v-if="store.role !== 'support'" class="flex flex-wrap items-center gap-1.5">
          <button
            v-if="enabledVisibleSchedules.length > 0"
            type="button"
            class="btn btn-xs"
            :disabled="scheduleMutating"
            title="紧急维护窗口一键暂停全部当前可见的启用定时计划"
            @click="batchToggleVisibleSchedules(false)"
          >
            <Pause class="h-3 w-3 text-amber-600 dark:text-amber-400" />
            全部暂停 ({{ enabledVisibleSchedules.length }})
          </button>
          <button
            v-if="pausedVisibleSchedules.length > 0"
            type="button"
            class="btn btn-xs"
            :disabled="scheduleMutating"
            title="一键恢复启用全部当前可见的暂停定时计划"
            @click="batchToggleVisibleSchedules(true)"
          >
            <Play class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
            全部启用 ({{ pausedVisibleSchedules.length }})
          </button>
          <button
            v-if="filteredSchedules.length > 0"
            class="btn btn-xs"
            title="将当前可见的定时计划配置导出为 JSON 备份"
            @click="exportVisibleSchedulesJson"
          >
            <Download class="h-3 w-3" />
            导出 JSON
          </button>
          <input
            ref="schedImportInputRef"
            type="file"
            accept=".json,application/json"
            class="hidden"
            @change="onImportSchedulesJsonFile"
          />
          <button
            v-if="store.role !== 'support'"
            class="btn btn-xs"
            :disabled="scheduleMutating || importingSchedules"
            title="从导出的定时计划 JSON 批量导入（导入后默认暂停，核对无误再启用）"
            @click="schedImportInputRef?.click()"
          >
            <Upload class="h-3 w-3" />
            {{ importingSchedules ? '导入中…' : '导入 JSON' }}
          </button>
          <button class="btn btn-primary btn-xs" :disabled="scheduleMutating" @click="openNewSchedModal">
            <Plus class="h-3.5 w-3.5" />
            新建定时体检
          </button>
        </div>
      </div>
      <div
        v-if="store.schedules.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 px-5 py-2.5"
      >
        <div class="flex flex-wrap items-center gap-2">
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': schedStatusFilter === 'all' }"
              @click="schedStatusFilter = 'all'"
            >
              全部
            </button>
            <button
              type="button"
              class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': schedStatusFilter === 'enabled' }"
              @click="schedStatusFilter = 'enabled'"
            >
              已启用
            </button>
            <button
              type="button"
              class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': schedStatusFilter === 'paused' }"
              @click="schedStatusFilter = 'paused'"
            >
              已暂停
            </button>
            <button
              v-if="circuitBrokenSchedules.length > 0 || schedStatusFilter === 'circuit_broken'"
              type="button"
              class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': schedStatusFilter === 'circuit_broken' }"
              title="筛选因连续失败达到阈值而被系统自动熔断暂停的定时计划"
              @click="schedStatusFilter = 'circuit_broken'"
            >
              已熔断
              <span class="ml-1 rounded bg-rose-700 px-1 py-0 text-[10px] font-bold text-white tabular-nums">
                {{ circuitBrokenSchedules.length }}
              </span>
            </button>
            <button
              v-if="failedSchedulesCount > 0 || schedStatusFilter === 'failed'"
              type="button"
              class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': schedStatusFilter === 'failed' }"
              title="筛选最近一次自动或手动执行结果包含失败/异常的定时计划"
              @click="schedStatusFilter = 'failed'"
            >
              上次异常
              <span class="ml-1 rounded bg-rose-600 px-1 py-0 text-[10px] font-bold text-white tabular-nums">
                {{ failedSchedulesCount }}
              </span>
            </button>
          </div>
          <div class="relative w-52">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="schedSearch"
              class="input !py-1 !pl-8 !pr-7 !text-xs"
              placeholder="搜计划名 / #标签 / 状态…"
            />
            <button
              v-if="schedSearch"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="schedSearch = ''"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <AppSelect
            v-model="schedTypeFilter"
            :options="[
              { value: 'all', label: '全部计划类型' },
              { value: 'broadcast', label: '定时群发' },
              { value: 'bot_broadcast', label: 'Bot 定时广播' },
              { value: 'bot_sync', label: 'Bot 矩阵巡检' },
              { value: 'warmup', label: '自动养号' },
              { value: 'join_groups', label: '定时加群' },
              { value: 'lead_followup', label: 'CRM 沉默追单' },
              { value: 'login_check', label: '登录体检' },
              { value: 'restriction_check', label: '双向体检' },
              { value: 'sync_groups', label: '同步群缓存' },
              { value: 'proxy_check', label: '代理池巡检' },
            ]"
            size="xs"
            fit
          />
        </div>
        <span class="tabular-nums text-xs text-[var(--muted)]">
          展示 {{ filteredSchedules.length }} / {{ store.schedules.length }} 条
        </span>
      </div>
      <div
        v-if="circuitBrokenSchedules.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-rose-500/25 bg-rose-50/75 px-5 py-2.5 text-xs text-rose-900 dark:bg-rose-500/10 dark:text-rose-200"
      >
        <div class="flex flex-wrap items-center gap-2">
          <span class="badge badge-red">熔断告警</span>
          <span>
            当前有 <strong class="tabular-nums">{{ circuitBrokenSchedules.length }}</strong> 条定时计划因连续 3 次自动触发失败已被系统熔断暂停，避免持续空跑损耗。
          </span>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            class="btn btn-xs"
            @click="schedStatusFilter = schedStatusFilter === 'circuit_broken' ? 'all' : 'circuit_broken'"
          >
            {{ schedStatusFilter === 'circuit_broken' ? '显示全部计划' : '仅看熔断计划' }}
          </button>
          <button
            v-if="store.role !== 'support'"
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="scheduleMutating"
            @click="recoverAllCircuitBrokenSchedules"
          >
            <Play class="h-3 w-3" />
            全部解除熔断并重启 ({{ circuitBrokenSchedules.length }})
          </button>
        </div>
      </div>
      <div
        v-if="store.role !== 'support' && selectedVisibleSchedules.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--accent-soft)] px-5 py-2 text-xs"
      >
        <span class="font-semibold text-[var(--accent)] tabular-nums">
          已勾选 {{ selectedVisibleSchedules.length }} 条定时计划
        </span>
        <div class="flex flex-wrap items-center gap-1.5">
          <button
            v-if="selectedPausedScheduleIds.length > 0"
            type="button"
            class="btn btn-xs"
            :disabled="scheduleMutating"
            @click="batchToggleSelectedSchedules(true)"
          >
            <Play class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
            批量启用 ({{ selectedPausedScheduleIds.length }})
          </button>
          <button
            v-if="selectedEnabledScheduleIds.length > 0"
            type="button"
            class="btn btn-xs"
            :disabled="scheduleMutating"
            @click="batchToggleSelectedSchedules(false)"
          >
            <Pause class="h-3 w-3 text-amber-600 dark:text-amber-400" />
            批量暂停 ({{ selectedEnabledScheduleIds.length }})
          </button>
          <button
            type="button"
            class="btn btn-danger btn-xs"
            :disabled="scheduleMutating"
            @click="batchDeleteSelectedSchedules"
          >
            <Trash2 class="h-3 w-3" />
            {{ batchDeleteSchedBusy ? '删除中…' : `批量删除 (${selectedVisibleSchedules.length})` }}
          </button>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="batchDeleteSchedBusy"
            @click="selectedScheduleIds = new Set()"
          >
            取消勾选
          </button>
        </div>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th v-if="store.role !== 'support'" class="w-9">
                <input
                  type="checkbox"
                  :checked="allVisibleSchedulesSelected"
                  :disabled="filteredSchedules.length === 0"
                  title="全选/取消全选当前列表"
                  @change="toggleAllVisibleSchedules"
                />
              </th>
              <th>计划名称</th>
              <th>类型</th>
              <th>执行周期</th>
              <th>状态</th>
              <th>最近触发结果</th>
              <th class="w-40 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="store.schedules.length === 0">
              <td :colspan="store.role !== 'support' ? 7 : 6" class="py-8 text-center text-xs text-[var(--muted)]">
                暂无定时计划，点击右上角「新建定时体检」或在「批量群发」点击「加入定时计划」
              </td>
            </tr>
            <tr v-else-if="filteredSchedules.length === 0">
              <td :colspan="store.role !== 'support' ? 7 : 6" class="py-8 text-center text-xs text-[var(--muted)]">
                <span>当前筛选条件下没有匹配的定时计划</span>
                <button
                  type="button"
                  class="ml-2 cursor-pointer font-medium text-[var(--accent)] hover:underline"
                  @click="schedSearch = ''; schedStatusFilter = 'all'; schedTypeFilter = 'all'"
                >
                  重置筛选
                </button>
              </td>
            </tr>
            <template v-for="j in filteredSchedules" :key="j.id">
            <tr>
              <td v-if="store.role !== 'support'">
                <input
                  type="checkbox"
                  :checked="selectedScheduleIds.has(j.id)"
                  @change="toggleScheduleRow(j.id)"
                />
              </td>
              <td class="font-medium text-[var(--ink)]">{{ j.name }}</td>
              <td>
                <div class="flex flex-wrap items-center gap-1">
                  <span class="badge badge-blue">{{ jobTypeLabel(j.job_type) }}</span>
                  <span
                    v-if="j.job_type === 'lead_followup' && scheduleDripStepCount(j) > 0"
                    class="badge badge-amber tabular-nums"
                    title="已启用多步递进追单话术（Drip 序列）"
                  >
                    递进 ×{{ scheduleDripStepCount(j) }}
                  </span>
                  <span
                    v-if="j.job_type === 'lead_followup' && Number(j.payload?.min_intent_score || 0) > 0"
                    class="badge badge-green tabular-nums"
                    title="仅向达到该意向分阈值的沉默客户投递追单"
                  >
                    意向≥{{ j.payload?.min_intent_score }}
                  </span>
                  <span
                    v-if="j.job_type === 'lead_followup' && j.payload?.sort_by === 'intent_desc'"
                    class="badge badge-gray"
                    title="每日配额优先投递高意向客户"
                  >
                    高意向优先
                  </span>
                  <span
                    v-if="j.job_type === 'lead_followup' && j.payload?.include_replied"
                    class="badge badge-amber"
                    title="同时唤醒已回复但沉默超阈值、尚未成交的升温客户"
                  >
                    含已回复
                  </span>
                </div>
              </td>
              <td class="mono text-xs text-[var(--ink-secondary)]">
                <div>{{ formatScheduleCycle(j) }}</div>
                <div
                  v-if="j.enabled && j.next_run_at"
                  class="mt-0.5 flex flex-wrap items-center gap-1.5 font-sans text-[11px] text-[var(--muted)]"
                >
                  <span class="whitespace-nowrap tabular-nums">下次：{{ j.next_run_at }}</span>
                  <span
                    v-if="formatNextRunCountdown(j.next_run_at)"
                    class="inline-block whitespace-nowrap rounded bg-[var(--accent-soft)] px-1.5 py-0 text-[10.5px] font-medium text-[var(--accent)] tabular-nums"
                  >
                    {{ formatNextRunCountdown(j.next_run_at) }}
                  </span>
                </div>
                <div
                  v-if="Array.isArray(j.payload?.account_tags) && j.payload.account_tags.length > 0"
                  class="mt-0.5 font-sans text-[11px] text-[var(--accent)]"
                >
                  动态标签：{{ j.payload.account_tags.map((t: string) => `#${t}`).join(' ') }}
                </div>
                <div
                  v-if="Array.isArray(j.payload?.bot_tags) && j.payload.bot_tags.length > 0"
                  class="mt-0.5 font-sans text-[11px] text-indigo-600 dark:text-indigo-400"
                >
                  Bot 分组：{{ j.payload.bot_tags.map((t: string) => `#${t}`).join(' ') }}
                </div>
                <div
                  v-if="j.payload?.active_start && j.payload?.active_end"
                  class="mt-0.5 font-sans text-[11px] text-[var(--muted)] tabular-nums"
                >
                  活跃窗口：{{ j.payload.active_start }}–{{ j.payload.active_end }}
                </div>
              </td>
              <td>
                <div class="flex flex-col items-start gap-1">
                  <span
                    class="badge"
                    :class="
                      j.enabled
                        ? 'badge-green'
                        : (j.last_status || '').includes('自动熔断暂停')
                          ? 'badge-red'
                          : 'badge-gray'
                    "
                  >
                    {{
                      j.enabled
                        ? '已启用'
                        : (j.last_status || '').includes('自动熔断暂停')
                          ? '已熔断暂停'
                          : '已暂停'
                    }}
                  </span>
                  <span
                    v-if="(j.consecutive_failures || 0) > 0"
                    class="rounded bg-rose-500/15 px-1.5 py-0.5 text-[10px] font-semibold tabular-nums text-rose-700 dark:text-rose-300"
                    title="连续自动触发失败次数（每日计划连败 3 次将自动熔断暂停；编辑保存或重新启用后自动清零）"
                  >
                    连败 {{ j.consecutive_failures }} 次
                  </span>
                </div>
              </td>
              <td class="text-xs text-[var(--muted)]">
                <div :class="isScheduleLastFailed(j.last_status) ? 'font-medium text-rose-600 dark:text-rose-400' : ''">
                  <span v-if="j.last_run_at">{{ j.last_run_at }} · {{ j.last_status }}</span>
                  <span v-else-if="j.last_status">{{ j.last_status }}</span>
                  <span v-else>等待首次触发</span>
                </div>
                <button
                  v-if="(tasksByScheduleId.get(j.id)?.length || 0) > 0"
                  type="button"
                  class="mt-1 inline-flex items-center gap-1 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[11px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)]"
                  @click="toggleScheduleHistory(j.id)"
                >
                  <History class="h-3 w-3" />
                  <span class="tabular-nums">执行历史 ({{ tasksByScheduleId.get(j.id)?.length }})</span>
                  <ChevronUp v-if="expandedScheduleHistoryId === j.id" class="h-3 w-3" />
                  <ChevronDown v-else class="h-3 w-3" />
                </button>
              </td>
              <td class="text-right">
                <div v-if="store.role !== 'support'" class="inline-flex gap-1.5">
                  <button
                    class="btn btn-primary btn-xs"
                    title="立即手动触发执行一次"
                    :disabled="scheduleMutating"
                    @click="runScheduleNow(j)"
                  >
                    <Play class="h-3 w-3" />
                    {{ runningSchedId === j.id ? '触发中…' : '立即执行' }}
                  </button>
                  <button class="btn btn-xs" :disabled="scheduleMutating" title="在线编辑计划时间、抖动与动态标签" @click="openEditSchedule(j)">
                    <Pencil class="h-3 w-3" />
                  </button>
                  <button class="btn btn-xs" :disabled="scheduleMutating" title="克隆为新计划副本（默认暂停，便于微调时段或分组标签）" @click="cloneSchedule(j)">
                    <Copy class="h-3 w-3" />
                  </button>
                  <button class="btn btn-xs" :disabled="scheduleMutating" @click="toggleSchedule(j)">
                    {{ j.enabled ? '暂停' : '启用' }}
                  </button>
                  <button class="btn btn-ghost btn-xs" :disabled="scheduleMutating" @click="removeSchedule(j)">
                    <Trash2 class="h-3 w-3" />
                  </button>
                </div>
              </td>
            </tr>
            <tr
              v-if="expandedScheduleHistoryId === j.id && (tasksByScheduleId.get(j.id)?.length || 0) > 0"
              class="!bg-[var(--surface-alt)]/75"
            >
              <td :colspan="store.role !== 'support' ? 7 : 6" class="!px-6 !py-2.5">
                <div class="space-y-1.5">
                  <div class="flex items-center justify-between text-[11px] font-medium text-[var(--ink-secondary)]">
                    <span>最近派生的定时执行任务（最多展示最近 8 次）</span>
                    <span class="tabular-nums text-[var(--muted)]">共 {{ tasksByScheduleId.get(j.id)?.length }} 次记录</span>
                  </div>
                  <div class="divide-y divide-[var(--line-subtle)] rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)]">
                    <div
                      v-for="rt in (tasksByScheduleId.get(j.id) || []).slice(0, 8)"
                      :key="rt.id"
                      class="flex flex-wrap items-center justify-between gap-2 px-3 py-1.5 text-xs"
                    >
                      <div class="flex min-w-0 flex-wrap items-center gap-2">
                        <span class="mono text-[11px] text-[var(--muted)] tabular-nums">{{ rt.created_at }}</span>
                        <span class="badge" :class="statusBadgeClass(rt.status)">{{ rt.status }}</span>
                        <span class="truncate text-[var(--ink)]">{{ rt.name }}</span>
                      </div>
                      <div class="flex shrink-0 items-center gap-2.5 text-[11px] tabular-nums">
                        <span class="text-emerald-600 dark:text-emerald-400">成功 {{ rt.succeeded }}</span>
                        <span v-if="rt.failed > 0" class="text-rose-600 dark:text-rose-400">失败 {{ rt.failed }}</span>
                        <span v-if="rt.skipped > 0" class="text-[var(--muted)]">跳过 {{ rt.skipped }}</span>
                        <button
                          type="button"
                          class="btn btn-xs"
                          @click="store.detailTaskId = rt.id"
                        >
                          查看明细
                        </button>
                      </div>
                    </div>
                  </div>
                </div>
              </td>
            </tr>
            </template>
          </tbody>
        </table>
      </div>
    </div>

    <!-- Task Recovery Toolbar + Table -->
    <div v-show="activeSection === 'tasks'" class="space-y-3.5">
    <div class="card space-y-3.5 p-5">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">任务管理与断点恢复中心</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            所有任务进度实时持久化至 SQLite / MySQL；支持断点继续、一键克隆复用参数，以及仅重跑明确失败项（结果未知项永不误重发）。
          </p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            v-if="filtered.length > 0"
            type="button"
            class="btn btn-sm"
            :title="
              selectedTasksList.length > 0
                ? `导出已勾选的 ${selectedTasksList.length} 条任务执行台账 CSV`
                : `导出当前筛选下的 ${filtered.length} 条任务执行台账 CSV`
            "
            @click="exportFilteredTasksCsv"
          >
            <Download class="h-3.5 w-3.5" />
            导出台账 CSV（<span class="tabular-nums">{{ selectedTasksList.length > 0 ? selectedTasksList.length : filtered.length }}</span>）
          </button>
          <button
            v-if="store.role !== 'support'"
            class="btn btn-sm"
            :disabled="finishedCount === 0 || taskMutating"
            :title="
              isAccountScoped
                ? '清理本授权分组下已完成或已停止的历史任务，保留运行中与待恢复任务'
                : '清理已完成或已停止的历史任务，保留运行中与待恢复任务'
            "
            @click="purgeFinished"
          >
            <Trash2 class="h-3.5 w-3.5" />
            清理已结束（<span class="tabular-nums">{{ finishedCount }}</span>）
          </button>
          <button
            v-if="store.role !== 'support'"
            class="btn btn-danger btn-sm"
            :disabled="runningCount === 0 || taskMutating"
            :title="isAccountScoped ? '仅停止本授权分组下的运行中任务' : '停止全部运行中任务'"
            @click="stopAll"
          >
            <Square class="h-3 w-3 fill-current" />
            {{ stoppingAll ? '正在停止…' : '停止全部运行中' }}（<span class="tabular-nums">{{ runningCount }}</span>）
          </button>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2.5 border-t border-[var(--line-subtle)] pt-3">
        <div class="flex flex-wrap items-center gap-2">
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': statusFilter === 'all' }"
              @click="statusFilter = 'all'"
            >
              全部
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': statusFilter === 'running' }"
              @click="statusFilter = 'running'"
            >
              运行中 <span v-if="runningCount > 0" class="ml-0.5 tabular-nums opacity-80">({{ runningCount }})</span>
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': statusFilter === 'recoverable' }"
              @click="statusFilter = 'recoverable'"
            >
              待恢复 <span v-if="recoverableCount > 0" class="ml-0.5 tabular-nums opacity-80">({{ recoverableCount }})</span>
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': statusFilter === 'with_failures' }"
              @click="statusFilter = 'with_failures'"
            >
              含失败 <span v-if="withFailuresCount > 0" class="ml-0.5 tabular-nums opacity-80">({{ withFailuresCount }})</span>
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="{ 'segmented-btn-active': statusFilter === 'finished' }"
              @click="statusFilter = 'finished'"
            >
              已结束 <span v-if="finishedCount > 0" class="ml-0.5 tabular-nums opacity-80">({{ finishedCount }})</span>
            </button>
          </div>
          <div class="relative w-60">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="search"
              class="input !pl-8 !pr-7"
              placeholder="搜索任务名称 / 状态 / 摘要…"
            />
            <button
              v-if="search"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="search = ''"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <AppSelect
            v-model="kindFilter"
            :options="[
              { value: 'all', label: '全部任务类型' },
              { value: 'broadcast', label: '批量群发' },
              { value: 'channel_relay', label: '频道搬运' },
              { value: 'join_groups', label: '批量加群' },
              { value: 'invite_group', label: '批量拉人进群' },
              { value: 'phone_resolve', label: '手机号转 TG UID' },
              { value: 'leave_groups', label: '批量退群' },
              { value: 'direct_batch', label: '批量单发' },
              { value: 'direct_watch', label: '检测私发' },
              { value: 'direct_keyword', label: '关键词检测' },
              { value: 'direct_list', label: '名单私发' },
              { value: 'auto_reply', label: '私聊自动回复' },
              { value: 'role_engage', label: '角色气氛活跃' },
              { value: 'role_digest', label: '每日信息收集' },
              { value: 'warmup', label: '自动养号' },
              { value: 'post_engage', label: '帖子互动氛围' },
              { value: 'profile_edit', label: '批量修改资料' },
              { value: 'login_check', label: '登录检测' },
              { value: 'restriction_check', label: '双向检测' },
              { value: 'username_check', label: '用户名检测' },
              { value: 'spam_appeal', label: '受限申诉' },
              { value: 'clean_dialogs', label: '批量清会话' },
              { value: 'proxy_check', label: '代理池巡检' },
              { value: 'sync_groups', label: '同步群缓存' },
              { value: 'security_harden', label: '安全加固' },
              { value: 'mute_archive', label: '静音归档' },
            ]"
            class="!w-44"
          />
          <button v-if="hasTaskFilters" class="btn btn-ghost btn-xs" @click="resetTaskFilters">
            重置筛选
          </button>
        </div>
        <span class="tabular-nums text-xs text-[var(--muted)]">共 {{ filtered.length }} 条任务</span>
      </div>

      <!-- 勾选批量操作条 -->
      <div
        v-if="selectedTasksList.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] bg-[var(--accent-soft)] px-3.5 py-2 text-xs"
      >
        <div class="flex flex-wrap items-center gap-2">
          <span class="font-semibold text-[var(--accent)] tabular-nums">
            已勾选 {{ selectedTasksList.length }} 条任务
          </span>
          <span class="text-[11px] text-[var(--ink-secondary)] tabular-nums">
            （运行中 {{ selectedRunningIds.length }} · 可续跑 {{ selectedResumableIds.length }} · 可删除 {{ selectedDeletableIds.length }}）
          </span>
          <button
            v-if="selectableFilteredTasks.length > selectedTasksList.length"
            type="button"
            class="cursor-pointer font-medium text-[var(--accent)] hover:underline"
            @click="selectAllFilteredTasks"
          >
            全选当前筛选 ({{ selectableFilteredTasks.length }})
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <button
            v-if="selectedResumableIds.length > 0"
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="taskMutating"
            @click="batchResumeSelectedTasks"
          >
            <Play class="h-3 w-3" />
            批量恢复 ({{ selectedResumableIds.length }})
          </button>
          <button
            v-if="selectedRetryableFailedIds.length > 0"
            type="button"
            class="btn btn-xs"
            :disabled="taskMutating"
            title="对所选已完结任务批量重跑明确失败的目标项（上限 20 条）"
            @click="batchRetryFailedSelectedTasks"
          >
            <RotateCcw class="h-3 w-3 text-amber-600 dark:text-amber-400" />
            批量重跑失败 ({{ Math.min(20, selectedRetryableFailedIds.length) }})
          </button>
          <button
            v-if="selectedRunningIds.length > 0"
            type="button"
            class="btn btn-danger btn-xs"
            :disabled="taskMutating"
            @click="batchStopSelectedTasks"
          >
            <Square class="h-3 w-3 fill-current" />
            批量停止 ({{ selectedRunningIds.length }})
          </button>
          <button
            v-if="selectedDeletableIds.length > 0"
            type="button"
            class="btn btn-danger btn-xs"
            :disabled="taskMutating"
            @click="batchDeleteSelectedTasks"
          >
            <Trash2 class="h-3 w-3" />
            批量删除 ({{ selectedDeletableIds.length }})
          </button>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="taskMutating"
            @click="selectedTaskIds = new Set()"
          >
            取消勾选
          </button>
        </div>
      </div>
    </div>

    <div class="card overflow-hidden">
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th class="w-9">
                <input
                  type="checkbox"
                  :checked="allPageTasksSelected"
                  :disabled="selectablePageRows.length === 0"
                  title="全选当前页可操作任务"
                  @change="toggleCurrentTaskPage"
                />
              </th>
              <th>任务名称</th>
              <th>类型</th>
              <th>状态</th>
              <th>成功 / 跳过 / 失败</th>
              <th>进度与说明</th>
              <th>创建时间</th>
              <th class="w-48 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="filtered.length === 0">
              <td colspan="8" class="py-12 text-center text-xs text-[var(--muted)]">
                <span>暂无匹配的任务记录</span>
                <button
                  v-if="hasTaskFilters"
                  type="button"
                  class="ml-2 cursor-pointer font-medium text-[var(--accent)] hover:underline"
                  @click="resetTaskFilters"
                >
                  重置筛选
                </button>
              </td>
            </tr>
            <tr
              v-for="t in taskPageRows"
              :key="t.id"
              :class="selectedTaskIds.has(t.id) ? 'bg-[var(--accent-soft)]/50' : ''"
            >
              <td>
                <input
                  type="checkbox"
                  :checked="selectedTaskIds.has(t.id)"
                  :disabled="!canMutateTask(t)"
                  :title="canMutateTask(t) ? '勾选参与批量操作' : '当前角色无权操作此类型任务'"
                  @change="toggleTaskRow(t.id)"
                />
              </td>
              <td class="font-medium text-[var(--ink)]">
                <div>{{ t.name }}</div>
                <div
                  v-if="(store.role !== 'support' && taskOriginRoleName(t)) || taskOriginSchedule(t)"
                  class="mt-1 flex flex-wrap items-center gap-1"
                >
                  <button
                    v-if="store.role !== 'support' && taskOriginRoleName(t)"
                    type="button"
                    class="inline-flex cursor-pointer items-center gap-0.5 rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--accent)] transition hover:opacity-85"
                    :title="`直达账号角色方案「${taskOriginRoleName(t)}」`"
                    @click="jumpToTaskRole(t)"
                  >
                    <span>角色：{{ taskOriginRoleName(t) }}</span>
                    <ArrowUpRight class="h-2.5 w-2.5" />
                  </button>
                  <button
                    v-if="taskOriginSchedule(t)"
                    type="button"
                    class="inline-flex cursor-pointer items-center gap-0.5 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--ink-secondary)] transition hover:text-[var(--accent)]"
                    :title="`定位至来源定时计划「${taskOriginSchedule(t)?.name}」`"
                    @click="jumpToTaskSchedule(t)"
                  >
                    <span>定时：{{ taskOriginSchedule(t)?.name }}</span>
                    <ArrowUpRight class="h-2.5 w-2.5" />
                  </button>
                </div>
              </td>
              <td><span class="badge badge-gray">{{ taskKindName(t.kind) }}</span></td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-medium text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span>
                <span class="mx-1 text-[var(--muted)] opacity-50">/</span>
                <span class="text-amber-700 dark:text-amber-400">{{ t.skipped }}</span>
                <span class="mx-1 text-[var(--muted)] opacity-50">/</span>
                <span class="font-medium text-rose-600 dark:text-rose-400">{{ t.failed }}</span>
              </td>
              <td class="max-w-md text-xs text-[var(--ink-secondary)]">
                <span>{{ t.summary }}</span>
                <span v-if="t.countdown" class="ml-1.5 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ t.created_at }}</td>
              <td class="whitespace-nowrap text-right">
                <div class="inline-flex items-center justify-end gap-1">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="canMutateTask(t) && isTaskRunning(t.status)"
                    class="btn btn-danger btn-xs"
                    :disabled="taskMutating"
                    @click="stop(t.id)"
                  >
                    停止
                  </button>
                  <button
                    v-else-if="canMutateTask(t) && canResumeTask(t)"
                    class="btn btn-primary btn-xs"
                    :disabled="taskMutating"
                    @click="resume(t.id)"
                  >
                    继续
                  </button>
                  <div v-if="canMutateTask(t) && (store.role !== 'support' || !isTaskRunning(t.status))" class="relative">
                    <button
                      type="button"
                      class="btn btn-xs"
                      :class="openTaskRowMenuId === t.id ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
                      :disabled="taskMutating"
                      @click.stop="toggleTaskRowMenu(t.id, $event)"
                    >
                      <span>更多</span>
                      <ChevronDown class="h-3 w-3 opacity-65" />
                    </button>
                    <div
                      v-if="openTaskRowMenuId === t.id"
                      class="fixed inset-0 z-30"
                      @click="openTaskRowMenuId = null"
                    ></div>
                    <div
                      v-if="openTaskRowMenuId === t.id"
                      class="fixed z-40 w-40 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-left text-xs shadow-xl"
                      :style="{
                        top: `${taskRowMenuPos.top}px`,
                        right: `${taskRowMenuPos.right}px`,
                        transform: taskRowMenuPos.openUp ? 'translateY(-100%)' : 'none',
                      }"
                    >
                      <button
                        v-if="store.role !== 'support'"
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                        @click="openTaskRowMenuId = null; cloneTask(t.id)"
                      >
                        <Copy class="h-3.5 w-3.5 text-[var(--muted)]" />
                        <span>克隆任务参数</span>
                      </button>
                      <button
                        v-if="store.role !== 'support' && canRetryFailedTask(t)"
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                        @click="openTaskRowMenuId = null; retryFailed(t.id)"
                      >
                        <RotateCcw class="h-3.5 w-3.5 text-[var(--accent)]" />
                        <span>仅重跑失败项</span>
                      </button>
                      <button
                        v-if="!isTaskRunning(t.status)"
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-500/10"
                        @click="openTaskRowMenuId = null; del(t.id)"
                      >
                        <Trash2 class="h-3.5 w-3.5" />
                        <span>删除记录</span>
                      </button>
                    </div>
                  </div>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <div
        v-if="filtered.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3 text-xs text-[var(--muted)]"
      >
        <div class="flex items-center gap-2.5">
          <span class="tabular-nums">第 {{ taskPage }} / {{ taskTotalPages }} 页 · 共 {{ filtered.length }} 项</span>
          <AppSelect
            v-model="taskPageSize"
            :options="[
              { value: 20, label: '20 条/页' },
              { value: 50, label: '50 条/页' },
              { value: 100, label: '100 条/页' },
            ]"
            size="xs"
            fit
            align="right"
            tabular
            @change="taskPage = 1"
          />
        </div>
        <div class="flex gap-2">
          <button class="btn btn-xs" :disabled="taskPage <= 1" @click="taskPage--">上一页</button>
          <button class="btn btn-xs" :disabled="taskPage >= taskTotalPages" @click="taskPage++">下一页</button>
        </div>
      </div>
    </div>
    </div>

    <!-- New Scheduled Health Check Modal -->
    <div v-if="showNewSched" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!savingSched && (showNewSched = false)">
      <div class="modal-panel w-full max-w-md space-y-4 p-6">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">新建定时巡检计划</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">支持全号登录体检、@SpamBot 双向体检、代理池测速自愈与定时同步已加群缓存。</p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">计划名称</label>
          <input v-model="newSchedName" class="input" />
        </div>
        <div class="grid grid-cols-2 gap-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">巡检类型</label>
            <AppSelect
              v-model="newSchedJobType"
              :options="newSchedTypeOptions"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">执行方式</label>
            <AppSelect
              v-model="newSchedKind"
              :options="[
                { value: 'daily', label: '每日定时' },
                { value: 'once', label: '单次执行' },
              ]"
            />
          </div>
        </div>
        <div v-if="newSchedKind === 'daily'" class="space-y-2.5">
          <div :class="newSchedJobType !== 'proxy_check' && newSchedJobType !== 'bot_sync' ? 'grid grid-cols-3 gap-2.5' : 'grid grid-cols-2 gap-3'">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每日时刻</label>
              <input v-model="newSchedDailyTime" type="time" class="input tabular-nums" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">抖动(±分)</label>
              <input v-model.number="newSchedJitter" type="number" min="0" max="180" class="input tabular-nums" />
            </div>
            <div v-if="newSchedJobType !== 'proxy_check' && newSchedJobType !== 'bot_sync'">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">并发数</label>
              <AppSelect
                v-model="newSchedConcurrency"
                :options="[
                  { value: 1, label: '1' },
                  { value: 2, label: '2' },
                  { value: 3, label: '3' },
                  { value: 5, label: '5' },
                ]"
                tabular
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-1.5 text-xs">
            <span class="text-[var(--muted)]">星期（不选=每天）：</span>
            <button
              v-for="d in [1, 2, 3, 4, 5, 6, 7]"
              :key="d"
              type="button"
              class="btn btn-xs !px-2"
              :class="newSchedWeekdays.includes(d) ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]' : ''"
              @click="toggleNewSchedWeekday(d)"
            >
              {{ WEEKDAY_LABELS[d] }}
            </button>
          </div>
        </div>
        <div v-else :class="newSchedJobType !== 'proxy_check' && newSchedJobType !== 'bot_sync' ? 'grid grid-cols-3 gap-2.5' : ''">
          <div :class="newSchedJobType !== 'proxy_check' && newSchedJobType !== 'bot_sync' ? 'col-span-2' : ''">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次执行时间</label>
            <input v-model="newSchedRunAt" type="datetime-local" class="input tabular-nums" />
          </div>
          <div v-if="newSchedJobType !== 'proxy_check' && newSchedJobType !== 'bot_sync'">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">并发数</label>
            <AppSelect
              v-model="newSchedConcurrency"
              :options="[
                { value: 1, label: '1' },
                { value: 2, label: '2' },
                { value: 3, label: '3' },
                { value: 5, label: '5' },
              ]"
              tabular
            />
          </div>
        </div>
        <div v-if="newSchedJobType === 'proxy_check'" class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2.5 text-xs">
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="newSchedProxyAutoReplace" type="checkbox" class="rounded" />
            发现失效代理节点时，自动将受影响账号无缝切换至池内最轻负载健康代理
          </label>
        </div>
        <div v-if="newSchedJobType === 'bot_sync'" class="space-y-2 rounded-[6px] bg-[var(--surface-alt)] px-3 py-2.5 text-xs">
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="newSchedBotSyncAlert" type="checkbox" class="rounded" />
            发现 Token 失效、Webhook 报错或堆积 >20 条时，立即推送告警与 <code class="mono">bot_health_alert</code> Webhook
          </label>
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="newSchedBotSyncPrune" type="checkbox" class="rounded" />
            巡检时顺便清理各 Bot 下已拉黑/移出（403）的失效订阅者记录
          </label>
        </div>
        <div v-if="newSchedJobType !== 'proxy_check' && activeNewSchedTagOptions.length > 0" class="space-y-1">
          <label class="block text-xs font-medium text-[var(--ink-secondary)]">
            {{
              newSchedJobType === 'bot_sync'
                ? isAccountScoped
                  ? '按授权分组标签动态筛选 Bot（至少选 1 个）'
                  : '按分组标签动态筛选 Bot（不选=巡检全部托管 Bot）'
                : isAccountScoped
                  ? '按授权分组标签动态筛选账号（至少选 1 个）'
                  : '按分组标签动态筛选账号（不选=全部账号）'
            }}
          </label>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="tg in activeNewSchedTagOptions"
              :key="tg"
              type="button"
              class="btn btn-xs"
              :class="newSchedTags.has(tg) ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
              @click="toggleNewSchedTag(tg)"
            >
              #{{ tg }}
            </button>
          </div>
        </div>
        <div class="flex justify-end gap-2 pt-2">
          <button class="btn" :disabled="savingSched" @click="showNewSched = false">取消</button>
          <button class="btn btn-primary" :disabled="savingSched" @click="createHealthSchedule">
            {{ savingSched ? '保存中…' : '保存计划' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 在线编辑既有定时计划弹窗 -->
    <div
      v-if="editingSched"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!savingEditSched && (editingSched = null)"
    >
      <div class="modal-panel max-h-[90dvh] w-full max-w-lg space-y-3.5 overflow-y-auto p-6">
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">编辑定时计划</h3>
          <span class="badge badge-blue">{{ jobTypeLabel(editingSched.job_type) }}</span>
        </div>
        <p class="text-xs text-[var(--muted)]">
          保留今日已执行记录，支持在线调整名称、触发排期、抖动、活跃窗口、动态标签及 CRM 追单话术序列。
        </p>
        <!-- 定时群发内容只读速览卡 -->
        <div
          v-if="editingSched.job_type === 'broadcast'"
          class="rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs space-y-1"
        >
          <div class="flex flex-wrap items-center gap-1.5 font-medium text-[var(--ink)]">
            <span>目标数：{{ Array.isArray(editingSched.payload?.targets) ? editingSched.payload.targets.length : 0 }} 群</span>
            <span>·</span>
            <span>模式：{{ editingSched.payload?.content?.kind || 'text' }}</span>
            <span v-if="editingSched.payload?.content?.send_as_album" class="badge badge-blue !py-0 !text-[10px]">相册组</span>
            <span v-if="editingSched.payload?.content?.spoiler" class="badge badge-amber !py-0 !text-[10px]">剧透遮罩</span>
            <span v-if="editingSched.payload?.auto_delete_after_secs > 0" class="badge badge-amber !py-0 !text-[10px]">
              自毁 {{ editingSched.payload.auto_delete_after_secs }}s
            </span>
          </div>
          <p v-if="editingSched.payload?.content?.text" class="line-clamp-2 text-[11.5px] text-[var(--muted)]">
            {{ editingSched.payload.content.text }}
          </p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">计划名称</label>
          <input v-model="editSchedName" class="input" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">调度方式</label>
          <AppSelect
            v-model="editSchedKind"
            :options="[
              { value: 'daily', label: '每日定时循环' },
              { value: 'once', label: '单次定时执行' },
            ]"
          />
        </div>
        <div v-if="editSchedKind === 'daily'" class="space-y-2.5">
          <div class="grid grid-cols-2 gap-3">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每日触发时间</label>
              <input v-model="editSchedDailyTime" type="time" class="input tabular-nums" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机抖动（±分）</label>
              <input v-model.number="editSchedJitter" type="number" min="0" max="180" class="input tabular-nums" />
            </div>
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">执行星期（不选=每天）</label>
            <div class="flex flex-wrap gap-1.5">
              <button
                v-for="d in [1, 2, 3, 4, 5, 6, 7]"
                :key="d"
                type="button"
                class="btn btn-xs"
                :class="editSchedWeekdays.includes(d) ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
                @click="toggleEditSchedWeekday(d)"
              >
                周{{ WEEKDAY_LABELS[d] }}
              </button>
            </div>
          </div>
        </div>
        <div v-else>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次执行时间</label>
          <input v-model="editSchedRunAt" type="datetime-local" class="input tabular-nums" />
        </div>
        <div
          v-if="supportsActiveWindow(editingSched.job_type)"
          class="grid grid-cols-2 gap-3"
        >
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">活跃窗口开始（可选）</label>
            <input v-model="editSchedActiveStart" type="time" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">活跃窗口结束（可选）</label>
            <input v-model="editSchedActiveEnd" type="time" class="input tabular-nums" />
          </div>
        </div>
        <div
          v-if="supportsDynamicTags(editingSched.job_type) && editSchedTagOptions.length > 0"
          class="space-y-1"
        >
          <label class="block text-xs font-medium text-[var(--ink-secondary)]">
            {{
              isBotTagScheduleType(editingSched.job_type)
                ? isAccountScoped
                  ? '动态 Bot 分组标签（受限子账号至少保留 1 个）'
                  : '动态 Bot 分组标签（不选=保留原 Bot 范围）'
                : isAccountScoped
                  ? '动态分组标签（受限子账号至少保留 1 个）'
                  : '动态分组标签（不选=保留原账号范围）'
            }}
          </label>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="item in editSchedTagOptions"
              :key="item.tag"
              type="button"
              class="btn btn-xs"
              :class="editSchedTags.has(item.tag) ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
              :title="
                item.orphan
                  ? isBotTagScheduleType(editingSched.job_type)
                    ? '该标签下当前已无任何在线 Bot，点击可取消绑定'
                    : '该标签下当前已无任何在线账号，点击可取消绑定'
                  : undefined
              "
              @click="toggleEditSchedTag(item.tag)"
            >
              #{{ item.tag }}<span v-if="item.orphan" class="ml-0.5 opacity-75">({{ isBotTagScheduleType(editingSched.job_type) ? '无Bot' : '无账号' }})</span>
            </button>
          </div>
        </div>
        <div
          v-if="supportsActiveWindow(editingSched.job_type) && availableSchedTags.length > 0"
          class="flex flex-wrap items-center justify-between gap-2 text-xs"
        >
          <div class="flex flex-wrap items-center gap-1.5">
            <span class="font-medium text-[var(--ink-secondary)]">掉号热备替补标签池</span>
            <span
              v-if="editSchedStandbyReserve.tag"
              class="badge !px-1.5 !py-0 !text-[10px] tabular-nums"
              :class="editSchedStandbyReserve.depleted ? 'badge-red' : 'badge-green'"
            >
              {{
                editSchedStandbyReserve.depleted
                  ? '0 可替补（已枯竭）'
                  : `余 ${editSchedStandbyReserve.unassignedHealthy} 号可替补`
              }}
            </span>
          </div>
          <AppSelect
            v-model="editSchedStandbyTag"
            :options="[
              { value: '', label: '不启用热备接管' },
              ...availableSchedTags.map((tg) => ({ value: tg, label: `#${tg}` })),
            ]"
            size="xs"
            fit
            align="right"
            :menu-min-width="160"
          />
        </div>
        <!-- CRM 沉默追单专属在线内容与多步 Drip 话术编辑器 -->
        <div
          v-if="editingSched.job_type === 'lead_followup'"
          class="space-y-2.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/65 p-3 text-xs"
        >
          <div class="font-semibold text-[var(--ink)]">CRM 沉默追单筛选与多步递进话术（Drip）</div>
          <div class="grid grid-cols-2 gap-2 sm:grid-cols-4">
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">沉默小时</label>
              <input v-model.number="editSchedFuSilentHours" type="number" min="1" max="2160" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">允许已追次数</label>
              <input v-model.number="editSchedFuMaxFollowups" type="number" min="0" max="100" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">单次上限人数</label>
              <input v-model.number="editSchedFuMaxLeads" type="number" min="1" max="1000" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">线索标签过滤</label>
              <input v-model="editSchedFuTagFilter" maxlength="40" class="input !h-8 !bg-[var(--surface)] text-xs" placeholder="留空不限" />
            </div>
          </div>
          <div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">最低意向分 (0–100)</label>
              <input v-model.number="editSchedFuMinIntent" type="number" min="0" max="100" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">追单优先排序</label>
              <AppSelect
                v-model="editSchedFuSortBy"
                :options="[
                  { value: 'intent_desc', label: '高意向分优先' },
                  { value: 'oldest', label: '最久未跟进优先' },
                ]"
                size="xs"
              />
            </div>
            <label class="flex cursor-pointer items-center gap-1.5 self-end pb-1 text-xs text-[var(--ink)]">
              <input v-model="editSchedFuIncludeReplied" type="checkbox" />
              <span>同时唤醒已回复沉默客户</span>
            </label>
          </div>
          <div>
            <label class="mb-0.5 block text-[11px] text-[var(--muted)]">默认兜底追单话术</label>
            <textarea v-model="editSchedFuText" rows="2" class="textarea !bg-[var(--surface)] text-xs"></textarea>
          </div>
          <div class="space-y-1.5">
            <div class="text-[11px] font-medium text-[var(--ink-secondary)]">
              按已追次数递进话术（留空自动回退默认话术）
            </div>
            <div v-for="idx in Math.min(4, Math.max(1, Math.floor(Number(editSchedFuMaxFollowups) || 0) + 1))" :key="idx">
              <label class="mb-0.5 block text-[10.5px] text-[var(--muted)]">第 {{ idx }} 次追单话术（已追 {{ idx - 1 }} 次时发送）</label>
              <textarea
                v-model="editSchedFuStepTexts[idx - 1]"
                rows="2"
                class="textarea !bg-[var(--surface)] text-xs"
                :placeholder="`留空则回退默认追单话术`"
              ></textarea>
            </div>
          </div>
        </div>
        <!-- Bot 定时广播专属在线内容与参数编辑器 -->
        <div
          v-if="editingSched.job_type === 'bot_broadcast'"
          class="space-y-2.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/65 p-3 text-xs"
        >
          <div class="font-semibold text-[var(--ink)]">Bot 定时广播文案、分群渠道与防护参数</div>
          <div class="grid grid-cols-2 gap-2 sm:grid-cols-4">
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">目标范围</label>
              <AppSelect
                v-model="editSchedBotScope"
                :options="[
                  { value: 'all', label: '全部活跃' },
                  { value: 'private', label: '仅私聊' },
                  { value: 'groups', label: '仅群/频道' },
                ]"
                size="sm"
              />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">深链渠道筛选</label>
              <input v-model="editSchedBotCampaign" maxlength="64" class="input mono !h-8 !bg-[var(--surface)] text-xs" placeholder="留空全推 / __direct__" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">标签分群筛选</label>
              <input v-model="editSchedBotTag" maxlength="24" class="input !h-8 !bg-[var(--surface)] text-xs" placeholder="如 Stars付费 / VIP询盘" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">间隔(ms)</label>
              <input v-model.number="editSchedBotDelayMs" type="number" min="50" max="5000" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">发后自毁(分钟)</label>
              <input v-model.number="editSchedBotAutoDelMins" type="number" min="0" max="1440" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" placeholder="0=不自毁" />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">单 Bot 目标上限</label>
              <input v-model.number="editSchedBotMaxTargets" type="number" min="1" max="5000" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
            </div>
            <div class="col-span-2">
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">底部常驻键盘控制（与内联按钮互斥）</label>
              <AppSelect
                v-model="editSchedBotKeyboardMode"
                :options="[
                  { value: 'none', label: '不变更键盘（保留内联 CTA 按钮）' },
                  { value: 'persistent', label: '附带各 Bot 常驻菜单键盘（跳过频道）' },
                  { value: 'remove', label: '移除用户旧底部键盘（跳过频道）' },
                ]"
                size="sm"
              />
            </div>
          </div>
          <div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
            <div class="sm:col-span-2">
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">可选配图 URL</label>
              <input v-model="editSchedBotPhotoUrl" class="input mono !h-8 !bg-[var(--surface)] text-xs" placeholder="https://..." />
            </div>
            <div>
              <label class="mb-0.5 block text-[11px] text-[var(--muted)]">排版格式</label>
              <AppSelect
                v-model="editSchedBotParseMode"
                :options="[
                  { value: 'html', label: 'HTML' },
                  { value: 'markdown', label: 'Markdown' },
                  { value: 'plain', label: '纯文本' },
                ]"
                size="sm"
              />
            </div>
          </div>
          <div>
            <div class="mb-0.5 flex items-center justify-between gap-2 text-[11px]">
              <label class="text-[var(--muted)]">广播文案（支持 {first_name} / {username} / {bot_name}）</label>
              <span
                class="tabular-nums"
                :class="
                  editSchedBotText.trim().length > (editSchedBotPhotoUrl.trim() ? 1024 : 4096)
                    ? 'font-semibold text-rose-600 dark:text-rose-400'
                    : 'text-[var(--muted)]'
                "
              >
                {{ editSchedBotText.trim().length }} / {{ editSchedBotPhotoUrl.trim() ? 1024 : 4096 }}
              </span>
            </div>
            <textarea v-model="editSchedBotText" rows="3" class="textarea !bg-[var(--surface)] text-xs"></textarea>
            <div
              v-if="editSchedBotParseMode === 'html' && checkTelegramHtmlTagBalance(editSchedBotText)"
              class="mt-1.5 flex items-center justify-between gap-2 rounded-lg border border-amber-300/70 bg-amber-50/90 px-2.5 py-1.5 text-[11px] text-amber-800 dark:border-amber-700/60 dark:bg-amber-950/35 dark:text-amber-300"
            >
              <span>HTML 排版提示：{{ checkTelegramHtmlTagBalance(editSchedBotText) }}</span>
              <button
                type="button"
                class="shrink-0 font-medium underline hover:opacity-80"
                @click="editSchedBotParseMode = 'plain'"
              >
                改用纯文本
              </button>
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-4 text-[11.5px] text-[var(--ink-secondary)]">
            <label class="inline-flex cursor-pointer items-center gap-1.5">
              <input v-model="editSchedBotProtect" type="checkbox" class="rounded" />
              <span>禁止转发/保存</span>
            </label>
            <label
              v-if="editSchedBotPhotoUrl.trim()"
              class="inline-flex cursor-pointer items-center gap-1.5"
              title="为配图启用 Telegram 原生剧透模糊遮罩（has_spoiler）"
            >
              <input v-model="editSchedBotHasSpoiler" type="checkbox" class="rounded" />
              <span>图片剧透遮罩</span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-1.5">
              <input v-model="editSchedBotPin" type="checkbox" class="rounded" />
              <span>群/频道发后自动置顶</span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-1.5">
              <input v-model="editSchedBotDedup" type="checkbox" class="rounded" />
              <span>跨 Bot 受众去重（403 自动补发）</span>
            </label>
            <div class="inline-flex items-center gap-1.5" title="Telegram Bot API 7.4+ 私聊全屏动效（群/频道自动忽略）">
              <span class="text-[var(--muted)]">私聊动效:</span>
              <div class="w-32">
                <AppSelect
                  v-model="editSchedBotMessageEffectId"
                  :options="[
                    { value: '', label: '无私聊动效' },
                    { value: '5104841245755180586', label: '🔥 火焰动效' },
                    { value: '5046509860389126442', label: '🎉 礼花动效' },
                    { value: '5159385139981059251', label: '❤️ 爱心动效' },
                    { value: '5107584321108051014', label: '👍 点赞动效' },
                  ]"
                  size="sm"
                />
              </div>
            </div>
          </div>
        </div>
        <!-- Bot 定时健康巡检专属参数编辑器 -->
        <div
          v-if="editingSched.job_type === 'bot_sync'"
          class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/65 p-3 text-xs"
        >
          <div class="font-semibold text-[var(--ink)]">多 Bot 矩阵定时在线体检策略</div>
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="editSchedBotSyncAlert" type="checkbox" class="rounded" />
            <span>Token 失效或 Webhook 报错/堆积时主动推送告警与 <code class="mono">bot_health_alert</code> 事件</span>
          </label>
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="editSchedBotSyncPrune" type="checkbox" class="rounded" />
            <span>巡检时顺便清理各 Bot 下已拉黑/移出的失效订阅者记录</span>
          </label>
        </div>
        <!-- 代理池定时巡检专属参数编辑器 -->
        <div
          v-if="editingSched.job_type === 'proxy_check'"
          class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/65 p-3 text-xs"
        >
          <div class="font-semibold text-[var(--ink)]">代理池定时巡检与自愈策略</div>
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="editSchedProxyAutoReplace" type="checkbox" class="rounded" />
            <span>检测到代理节点故障时，自动将受影响账号平滑迁移至负载最轻的健康备用代理</span>
          </label>
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="editSchedProxyNotify" type="checkbox" class="rounded" />
            <span>巡检发现失效代理或完成故障迁移后，向系统告警渠道推送通知</span>
          </label>
        </div>
        <label class="flex cursor-pointer items-center gap-2 rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs text-[var(--ink-secondary)]">
          <input v-model="editSchedEnabled" type="checkbox" class="rounded" />
          <span>保存后保持启用状态（修改单次计划执行时间或切换调度方式时自动重置触发排期）</span>
        </label>
        <div class="flex justify-end gap-2 pt-2">
          <button class="btn" :disabled="savingEditSched" @click="editingSched = null">取消</button>
          <button class="btn btn-primary" :disabled="savingEditSched" @click="saveEditedSchedule">
            {{ savingEditSched ? '保存中…' : '保存修改' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
