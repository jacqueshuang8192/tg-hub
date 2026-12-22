<script setup lang="ts">
/**
 * 任务恢复与定时计划视图：管理断点续跑、克隆、仅重跑失败项、一键清理已结束任务以及定时调度（含立即试跑）。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Activity, CalendarClock, Copy, Pause, Pencil, Play, Plus, RotateCcw, Search, Square, Trash2, X } from 'lucide-vue-next'
import {
  api,
  canResumeTask,
  canRetryFailedTask,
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

const activeSection = ref<'tasks' | 'schedules'>('tasks')
const enabledSchedulesTotal = computed(() => store.schedules.filter((j) => j.enabled).length)
const kindFilter = ref<'all' | TaskKind>('all')
const statusFilter = ref<'all' | 'running' | 'recoverable' | 'finished'>('all')
const search = ref('')
const schedSearch = ref('')

watch(
  () => [store.tasksOpenSection, store.tasksSchedSearch] as const,
  ([section, q]) => {
    if (section) {
      activeSection.value = section
      store.tasksOpenSection = ''
    }
    if (q) {
      schedSearch.value = q
      store.tasksSchedSearch = ''
    }
  },
  { immediate: true },
)
const schedStatusFilter = ref<'all' | 'enabled' | 'paused'>('all')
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
  'login_check' | 'restriction_check' | 'proxy_check' | 'sync_groups',
  string
> = {
  login_check: '每日全号登录体检',
  restriction_check: '每日全号双向体检',
  proxy_check: '每日代理池巡检自愈',
  sync_groups: '每日全号同步群缓存',
}

// Create scheduled health-check modal
const showNewSched = ref(false)
const newSchedName = ref(DEFAULT_SCHED_NAMES.login_check)
const newSchedJobType = ref<'login_check' | 'restriction_check' | 'proxy_check' | 'sync_groups'>('login_check')
const newSchedKind = ref<'daily' | 'once'>('daily')
const newSchedDailyTime = ref('08:30')
const newSchedRunAt = ref('')
const newSchedJitter = ref(10)
const newSchedWeekdays = ref<number[]>([])
const newSchedConcurrency = ref(3)
const newSchedTags = ref<Set<string>>(new Set())
const newSchedProxyAutoReplace = ref(true)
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
  editingSched.value = job
  editSchedName.value = job.name
  editSchedKind.value = job.schedule_kind === 'once' ? 'once' : 'daily'
  editSchedDailyTime.value = job.daily_time || '08:30'
  editSchedRunAt.value = job.run_at ? job.run_at.replace(' ', 'T').slice(0, 16) : ''
  editSchedJitter.value = Number(job.payload?.jitter_minutes || 0)
  editSchedWeekdays.value = Array.isArray(job.payload?.weekdays)
    ? [...job.payload.weekdays].map(Number).filter((d) => d >= 1 && d <= 7)
    : []
  editSchedTags.value = new Set(
    Array.isArray(job.payload?.account_tags) ? job.payload.account_tags.map(String) : [],
  )
  editSchedActiveStart.value = typeof job.payload?.active_start === 'string' ? job.payload.active_start.trim() : ''
  editSchedActiveEnd.value = typeof job.payload?.active_end === 'string' ? job.payload.active_end.trim() : ''
  editSchedEnabled.value = Boolean(job.enabled)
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

function supportsDynamicTags(jobType: ScheduledJob['job_type']) {
  return [
    'login_check',
    'restriction_check',
    'sync_groups',
    'warmup',
    'join_groups',
    'lead_followup',
  ].includes(jobType)
}

async function saveEditedSchedule() {
  const job = editingSched.value
  if (!job || savingEditSched.value) return
  if (!editSchedName.value.trim()) return toast('请填写计划名称', 'error')
  if (editSchedKind.value === 'once' && !editSchedRunAt.value.trim()) {
    return toast('请选择单次执行时间', 'error')
  }
  if (editSchedKind.value === 'daily' && !editSchedDailyTime.value.trim()) {
    return toast('请选择每日触发时间', 'error')
  }
  const hasExplicitAccountIds =
    (Array.isArray(job.payload?.account_ids) && job.payload.account_ids.length > 0) ||
    (Array.isArray(job.payload?.sender_account_ids) && job.payload.sender_account_ids.length > 0)
  if (
    isAccountScoped.value &&
    supportsDynamicTags(job.job_type) &&
    !hasExplicitAccountIds &&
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
      nextPayload.account_tags = Array.from(editSchedTags.value)
    }
    if (supportsActiveWindow(job.job_type)) {
      nextPayload.active_start = aStart || null
      nextPayload.active_end = aEnd || null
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
    toast(e.message || '保存定时计划失败', 'error')
  } finally {
    savingEditSched.value = false
  }
}

const WEEKDAY_LABELS: Record<number, string> = { 1: '一', 2: '二', 3: '三', 4: '四', 5: '五', 6: '六', 7: '日' }
const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)
const newSchedTypeOptions = computed(() => {
  const base: { value: 'login_check' | 'restriction_check' | 'proxy_check' | 'sync_groups'; label: string }[] = [
    { value: 'login_check', label: '全号登录检测' },
    { value: 'restriction_check', label: '全号 @SpamBot 双向检测' },
    { value: 'sync_groups', label: '全号同步已加群缓存' },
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
const editSchedTagOptions = computed(() => {
  const knownSet = new Set(availableSchedTags.value)
  const merged = [...availableSchedTags.value]
  for (const tg of editSchedTags.value) {
    if (!knownSet.has(tg)) merged.push(tg)
  }
  return merged.map((tg) => ({ tag: tg, orphan: !knownSet.has(tg) }))
})

function openNewSchedModal() {
  if (scheduleMutating.value) return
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

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  return store.tasks.filter((t) => {
    if (kindFilter.value !== 'all' && t.kind !== kindFilter.value) return false
    if (statusFilter.value === 'running' && !['执行中', '正在停止'].includes(t.status)) return false
    if (statusFilter.value === 'recoverable' && !canResumeTask(t)) return false
    if (statusFilter.value === 'finished' && !isFinishedStatus(t.status)) return false
    if (!q) return true
    return (
      t.name.toLowerCase().includes(q) ||
      t.status.toLowerCase().includes(q) ||
      t.summary.toLowerCase().includes(q)
    )
  })
})

const taskTotalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / taskPageSize.value)))
watch([kindFilter, statusFilter, search], () => {
  taskPage.value = 1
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
    if (!ok) return
    const res = await api.batchTasks('stop', ids)
    toast(
      `已向 ${res.succeeded} 个勾选任务发送停止指令${res.skipped > 0 ? `（跳过非运行 ${res.skipped} 项）` : ''}`,
      'info',
    )
    selectedTaskIds.value = new Set()
  } catch (e: any) {
    toast(e.message || '批量停止任务失败', 'error')
  } finally {
    batchTaskBusy.value = false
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
    if (!ok) return
    const res = await api.batchTasks('resume', ids)
    toast(
      `已恢复执行 ${res.succeeded} 条勾选任务${res.skipped > 0 ? `（跳过不可恢复/运行中 ${res.skipped} 项）` : ''}`,
      res.succeeded > 0 ? 'success' : 'info',
    )
    selectedTaskIds.value = new Set()
  } catch (e: any) {
    toast(e.message || '批量恢复任务失败', 'error')
  } finally {
    batchTaskBusy.value = false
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
    if (!ok) return
    const res = await api.batchTasks('delete', ids)
    toast(
      `已删除 ${res.succeeded} 条勾选任务记录${res.skipped > 0 ? `（跳过运行中 ${res.skipped} 项）` : ''}`,
      'success',
    )
    const next = new Set(selectedTaskIds.value)
    for (const id of ids) next.delete(id)
    selectedTaskIds.value = next
  } catch (e: any) {
    toast(e.message || '批量删除任务失败', 'error')
  } finally {
    batchTaskBusy.value = false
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
    if (schedTypeFilter.value !== 'all' && j.job_type !== schedTypeFilter.value) return false
    if (!q) return true
    const tags = Array.isArray(j.payload?.account_tags) ? j.payload.account_tags.join(' ') : ''
    return (
      j.name.toLowerCase().includes(q) ||
      jobTypeLabel(j.job_type).toLowerCase().includes(q) ||
      tags.toLowerCase().includes(q) ||
      (j.last_status || '').toLowerCase().includes(q)
    )
  })
})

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

async function batchToggleSelectedSchedules(enable: boolean) {
  if (scheduleMutating.value) return
  const ids = enable ? selectedPausedScheduleIds.value : selectedEnabledScheduleIds.value
  if (ids.length === 0) {
    return toast(enable ? '所选定时计划均已处于启用状态' : '所选定时计划均已处于暂停状态', 'info')
  }
  batchToggleSchedBusy.value = true
  try {
    const res = await api.batchToggleSchedules(enable, ids)
    await refreshSchedules()
    toast(
      `已${enable ? '启用' : '暂停'} ${res.updated} 条所选定时计划`,
      res.updated > 0 ? 'success' : 'info',
    )
  } catch (e: any) {
    toast(e.message || '批量切换所选定时计划失败', 'error')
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
    if (!ok) return
    const ids = targets.map((j) => j.id)
    const res = await api.batchDeleteSchedules(ids)
    const next = new Set(selectedScheduleIds.value)
    for (const id of ids) next.delete(id)
    selectedScheduleIds.value = next
    await refreshSchedules()
    toast(`已批量删除 ${res.deleted} 条定时计划`, res.deleted > 0 ? 'success' : 'info')
  } catch (e: any) {
    toast(e.message || '批量删除定时计划失败', 'error')
  } finally {
    batchDeleteSchedBusy.value = false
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
    if (!ok) return
    const res = await api.batchToggleSchedules(
      enable,
      hasFilter ? targets.map((j) => j.id) : [],
    )
    await refreshSchedules()
    toast(
      `已${enable ? '启用' : '暂停'} ${res.updated} 条定时计划`,
      res.updated > 0 ? 'success' : 'info',
    )
  } catch (e: any) {
    toast(e.message || '批量切换定时计划失败', 'error')
  } finally {
    batchToggleSchedBusy.value = false
  }
}

async function createHealthSchedule() {
  if (savingSched.value) return
  if (!newSchedName.value.trim()) return toast('请填写计划名称', 'error')
  if (newSchedKind.value === 'once' && !newSchedRunAt.value.trim()) {
    return toast('请选择单次执行时间', 'error')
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
    await refreshSchedules()
    showNewSched.value = false
    toast('定时巡检计划已创建', 'success')
  } catch (e: any) {
    toast(e.message || '创建计划失败', 'error')
  } finally {
    savingSched.value = false
  }
}

async function toggleSchedule(job: ScheduledJob) {
  if (scheduleMutating.value) return
  togglingSchedId.value = job.id
  try {
    await api.toggleSchedule(job.id, !job.enabled)
    await refreshSchedules()
    toast(job.enabled ? '已暂停该定时计划' : '已启用该定时计划', 'info')
  } catch (e: any) {
    toast(e.message, 'error')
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
    await refreshSchedules()
    cloningSchedId.value = ''
    openEditSchedule(created)
    toast(`已克隆定时计划「${copyName}」（默认暂停态，修改时间/标签后即可启用）`, 'success')
  } catch (e: any) {
    toast(e.message || '克隆定时计划失败', 'error')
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
    if (!ok) return
    await api.deleteSchedule(job.id)
    await refreshSchedules()
    toast('定时计划已删除', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    deletingSchedId.value = ''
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
    if (!ok) return
    const res = await api.runScheduleNow(job.id)
    await refreshSchedules()
    toast(res.message || '已触发执行', 'success')
  } catch (e: any) {
    toast(e.message || '触发失败', 'error')
  } finally {
    runningSchedId.value = ''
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
    if (!ok) return
    const res = await api.purgeFinishedTasks()
    toast(`已清理 ${res.deleted} 条已结束任务记录`, 'success')
  } catch (e: any) {
    toast(e.message || '清理失败', 'error')
  } finally {
    purgingFinished.value = false
  }
}

async function stop(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    await api.stopTask(id)
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    taskActionBusyId.value = ''
  }
}
async function resume(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    await api.resumeTask(id)
    toast('任务已恢复执行（自动跳过已完成和结果未知项）', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    taskActionBusyId.value = ''
  }
}
async function cloneTask(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.cloneTask(id)
    toast('已一键复刻任务配置并启动', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    taskActionBusyId.value = ''
  }
}
async function retryFailed(id: string) {
  if (taskMutating.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.retryFailedTask(id)
    toast('已仅重跑明确失败的目标项', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    toast(e.message, 'error')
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
    if (!ok) return
    await api.deleteTask(id)
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    taskActionBusyId.value = ''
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
    if (!ok) return
    const res = await api.stopAllTasks()
    toast(`已向 ${res.stopping} 个运行中任务发送停止信号`, 'info')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    stoppingAll.value = false
  }
}

useEscapeKey(
  () => Boolean(!store.detailTaskId && (editingSched.value || showNewSched.value)),
  () => {
    if (editingSched.value && !savingEditSched.value) editingSched.value = null
    else if (showNewSched.value && !savingSched.value) showNewSched.value = false
  },
)

onMounted(() => {
  tickTimer = setInterval(() => {
    nowTick.value = Date.now()
  }, 30000)
})

onBeforeUnmount(() => {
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
            <tr v-for="j in filteredSchedules" :key="j.id">
              <td v-if="store.role !== 'support'">
                <input
                  type="checkbox"
                  :checked="selectedScheduleIds.has(j.id)"
                  @change="toggleScheduleRow(j.id)"
                />
              </td>
              <td class="font-medium text-[var(--ink)]">{{ j.name }}</td>
              <td><span class="badge badge-blue">{{ jobTypeLabel(j.job_type) }}</span></td>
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
                  v-if="j.payload?.active_start && j.payload?.active_end"
                  class="mt-0.5 font-sans text-[11px] text-[var(--muted)] tabular-nums"
                >
                  活跃窗口：{{ j.payload.active_start }}–{{ j.payload.active_end }}
                </div>
              </td>
              <td>
                <span class="badge" :class="j.enabled ? 'badge-green' : 'badge-gray'">
                  {{ j.enabled ? '已启用' : '已暂停' }}
                </span>
              </td>
              <td class="text-xs text-[var(--muted)]">
                <span v-if="j.last_run_at">{{ j.last_run_at }} · {{ j.last_status }}</span>
                <span v-else-if="j.last_status">{{ j.last_status }}</span>
                <span v-else>等待首次触发</span>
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
              { value: 'leave_groups', label: '批量退群' },
              { value: 'direct_batch', label: '批量单发' },
              { value: 'direct_watch', label: '检测私发' },
              { value: 'direct_keyword', label: '关键词检测' },
              { value: 'direct_list', label: '名单私发' },
              { value: 'auto_reply', label: '私聊自动回复' },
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
              <th class="w-80 text-right">操作</th>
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
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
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
              <td>
                <div class="flex flex-wrap justify-end gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="canMutateTask(t) && store.role !== 'support'"
                    class="btn btn-xs"
                    :disabled="taskMutating"
                    title="一键克隆参数重新执行"
                    @click="cloneTask(t.id)"
                  >
                    <Copy class="h-3 w-3" />
                    克隆
                  </button>
                  <button
                    v-if="canMutateTask(t) && store.role !== 'support' && canRetryFailedTask(t)"
                    class="btn btn-xs"
                    :disabled="taskMutating"
                    title="仅重跑明确失败的条目"
                    @click="retryFailed(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    重跑失败
                  </button>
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
                  <button
                    v-if="canMutateTask(t) && !isTaskRunning(t.status)"
                    class="btn btn-ghost btn-xs"
                    :disabled="taskMutating"
                    @click="del(t.id)"
                  >
                    删除
                  </button>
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
          <div :class="newSchedJobType !== 'proxy_check' ? 'grid grid-cols-3 gap-2.5' : 'grid grid-cols-2 gap-3'">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每日时刻</label>
              <input v-model="newSchedDailyTime" type="time" class="input tabular-nums" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">抖动(±分)</label>
              <input v-model.number="newSchedJitter" type="number" min="0" max="180" class="input tabular-nums" />
            </div>
            <div v-if="newSchedJobType !== 'proxy_check'">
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
        <div v-else :class="newSchedJobType !== 'proxy_check' ? 'grid grid-cols-3 gap-2.5' : ''">
          <div :class="newSchedJobType !== 'proxy_check' ? 'col-span-2' : ''">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次执行时间</label>
            <input v-model="newSchedRunAt" type="datetime-local" class="input tabular-nums" />
          </div>
          <div v-if="newSchedJobType !== 'proxy_check'">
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
        <div v-else-if="availableSchedTags.length > 0" class="space-y-1">
          <label class="block text-xs font-medium text-[var(--ink-secondary)]">
            {{ isAccountScoped ? '按授权分组标签动态筛选账号（至少选 1 个）' : '按分组标签动态筛选账号（不选=全部账号）' }}
          </label>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="tg in availableSchedTags"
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
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">编辑定时计划</h3>
          <span class="badge badge-blue">{{ jobTypeLabel(editingSched.job_type) }}</span>
        </div>
        <p class="text-xs text-[var(--muted)]">
          保留原业务参数（如目标群组、话术文案与链接）及今日已执行记录，可随时微调名称、触发时间、抖动与动态标签。
        </p>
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
            {{ isAccountScoped ? '动态分组标签（受限子账号至少保留 1 个）' : '动态分组标签（不选=保留原账号范围）' }}
          </label>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="item in editSchedTagOptions"
              :key="item.tag"
              type="button"
              class="btn btn-xs"
              :class="editSchedTags.has(item.tag) ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
              :title="item.orphan ? '该标签下当前已无任何在线账号，点击可取消绑定' : undefined"
              @click="toggleEditSchedTag(item.tag)"
            >
              #{{ item.tag }}<span v-if="item.orphan" class="ml-0.5 opacity-75">(无账号)</span>
            </button>
          </div>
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
