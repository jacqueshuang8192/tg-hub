<script setup lang="ts">
/**
 * 任务实时进度明细弹窗：通过 SSE 订阅逐条子项状态、支持在线改名、按状态筛选、停止/恢复/克隆及过滤导出 CSV。
 */
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue'
import {
  AlertTriangle,
  ArrowUpRight,
  Check,
  ClipboardCopy,
  Code2,
  Copy,
  Download,
  FileSpreadsheet,
  Pencil,
  Play,
  RefreshCw,
  RotateCcw,
  Search,
  Send,
  ShieldAlert,
  SlidersHorizontal,
  Square,
  SquarePen,
  X,
} from 'lucide-vue-next'
import {
  api,
  canResumeTask,
  canRetryFailedTask,
  isRetryableTaskItemState,
  isTaskRunning,
  statusBadgeClass,
  taskKindName,
  type TaskItemRecord,
} from '../api/client'
import { useEscapeKey } from '../composables/useEscapeKey'
import { onTaskItemEvent, store, toast } from '../stores/app'
import AppSelect from './AppSelect.vue'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const items = ref<TaskItemRecord[]>([])
const loading = ref(false)
const query = ref('')
const stateFilter = ref('全部')
const page = ref(1)
const pageSize = ref(15)
const pageSizeOptions = [
  { value: 15, label: '15 条/页' },
  { value: 50, label: '50 条/页' },
  { value: 100, label: '100 条/页' },
]

const hasActiveItemFilter = computed(() => Boolean(query.value.trim()) || stateFilter.value !== '全部')

function resetItemFilters() {
  query.value = ''
  stateFilter.value = '全部'
  page.value = 1
}

function quickFilterAccount(label: string) {
  const clean = (label || '').trim()
  if (!clean || clean === '-') return
  query.value = query.value === clean ? '' : clean
  page.value = 1
}

// Inline task rename & config inspector state
const editingName = ref(false)
const nameDraft = ref('')
const nameInputRef = ref<HTMLInputElement | null>(null)
const savingName = ref(false)
const actionBusy = ref(false)
const showConfig = ref(false)
const showRawConfig = ref(false)

const task = computed(() => store.tasks.find((t) => t.id === store.detailTaskId) || null)

useEscapeKey(
  () => Boolean(store.detailTaskId && task.value),
  () => {
    if (editingName.value) {
      if (!savingName.value) editingName.value = false
    } else if (!actionBusy.value && !savingName.value) {
      store.detailTaskId = null
    }
  },
)
/** 资源级 RBAC：仅客服（support）角色只允许启停/重命名「私聊自动回复」任务，其他任务仅只读查看明细。 */
const canMutateTask = computed(
  () => Boolean(task.value) && (store.role !== 'support' || task.value?.kind === 'auto_reply'),
)

let loadItemsSeq = 0
let inFlightSseItems = new Map<string, TaskItemRecord>()
let isUnmounted = false

function upsertTaskInStore(record: typeof store.tasks[number]) {
  const idx = store.tasks.findIndex((t) => t.id === record.id)
  if (idx >= 0) store.tasks[idx] = record
  else store.tasks.unshift(record)
}

async function loadItems(id: string) {
  const seq = ++loadItemsSeq
  inFlightSseItems = new Map()
  loading.value = true
  try {
    const [latestTask, res] = await Promise.all([
      api.getTask(id).catch(() => null),
      api.getTaskItems(id),
    ])
    // 防止快速切换不同任务或连点刷新时旧请求的慢响应覆盖当前任务明细
    if (seq !== loadItemsSeq || store.detailTaskId !== id) return
    if (latestTask) {
      upsertTaskInStore(latestTask)
    } else if (!task.value) {
      store.detailTaskId = null
      return
    }
    if (inFlightSseItems.size > 0) {
      const merged = [...res]
      for (const [k, liveItem] of inFlightSseItems.entries()) {
        const idx = merged.findIndex((x) => x.item_key === k)
        if (idx >= 0) merged[idx] = liveItem
        else merged.push(liveItem)
      }
      items.value = merged
    } else {
      items.value = res
    }
    page.value = 1
  } catch (e: any) {
    if (!isUnmounted && seq === loadItemsSeq && store.detailTaskId === id) {
      toast(e?.message || '加载明细失败', 'error')
      if (!task.value) {
        store.detailTaskId = null
      }
    }
  } finally {
    if (seq === loadItemsSeq) {
      inFlightSseItems.clear()
      if (!isUnmounted) loading.value = false
    }
  }
}

watch(
  () => store.detailTaskId,
  (id) => {
    loadItemsSeq += 1
    query.value = ''
    stateFilter.value = '全部'
    editingName.value = false
    showConfig.value = false
    showRawConfig.value = false
    items.value = []
    page.value = 1
    if (id) {
      loadItems(id)
    } else {
      loading.value = false
    }
  },
  { immediate: true },
)

const SENSITIVE_CFG_KEYS = new Set([
  'twofa_secret_id',
  'password',
  'current_twofa_password',
  'new_twofa_password',
  'api_hash',
  'proxy_pass',
  'translate_api_key',
  'notify_tg_bot_token',
  'event_webhook_secret',
  'token',
  'bot_token',
  'webhook_secret',
  'database_url',
  'mysql_url',
])

function sanitizeConfigObject(val: unknown): unknown {
  if (Array.isArray(val)) return val.map(sanitizeConfigObject)
  if (val && typeof val === 'object') {
    const out: Record<string, unknown> = {}
    for (const [k, v] of Object.entries(val as Record<string, unknown>)) {
      if (SENSITIVE_CFG_KEYS.has(k.toLowerCase())) {
        if (v) out[k] = '***'
        continue
      }
      out[k] = sanitizeConfigObject(v)
    }
    return out
  }
  return val
}

const sanitizedConfig = computed<Record<string, any>>(() => {
  const raw = task.value?.config
  if (!raw || typeof raw !== 'object') return {}
  return sanitizeConfigObject(raw) as Record<string, any>
})

const configSummaryChips = computed<{ label: string; value: string; tone?: 'accent' | 'amber' | 'default' }[]>(() => {
  const c = sanitizedConfig.value
  const chips: { label: string; value: string; tone?: 'accent' | 'amber' | 'default' }[] = []
  if (typeof c.role_id === 'string' && c.role_id.trim()) {
    const matchedRole = store.accountRoles.find((r) => r.id === c.role_id)
    chips.push({
      label: '账号角色',
      value: matchedRole ? matchedRole.name : c.role_id.slice(0, 8),
      tone: 'accent',
    })
    if (c.trigger === 'schedule') {
      chips.push({ label: '触发来源', value: '每日定时排班', tone: 'accent' })
    } else if (c.trigger === 'manual') {
      chips.push({ label: '触发来源', value: '手动立即运行' })
    }
  }
  if (Array.isArray(c.account_ids) && c.account_ids.length > 0) {
    chips.push({ label: '账号数', value: `${c.account_ids.length} 个` })
  }
  if (Array.isArray(c.sender_account_ids) && c.sender_account_ids.length > 0) {
    chips.push({ label: '发送号池', value: `${c.sender_account_ids.length} 个` })
  }
  if (Array.isArray(c.targets) && c.targets.length > 0) {
    chips.push({ label: '目标数', value: `${c.targets.length} 个` })
  }
  if (Array.isArray(c.sources) && c.sources.length > 0) {
    chips.push({ label: '监听源', value: `${c.sources.length} 个` })
  }
  if (Array.isArray(c.group_targets) && c.group_targets.length > 0) {
    chips.push({ label: '答疑群', value: `${c.group_targets.length} 群` })
  }
  if (Array.isArray(c.custom_targets) && c.custom_targets.length > 0) {
    chips.push({ label: '指定名单', value: `${c.custom_targets.length} 人` })
  }
  if (Array.isArray(c.post_links) && c.post_links.length > 1) {
    chips.push({ label: '多帖队列', value: `${c.post_links.length} 帖`, tone: 'accent' })
  }
  if (typeof c.dedup_window_mins === 'number' && c.dedup_window_mins > 0) {
    const label =
      c.dedup_window_mins >= 60 && c.dedup_window_mins % 60 === 0
        ? `${c.dedup_window_mins / 60} 小时`
        : `${c.dedup_window_mins} 分钟`
    chips.push({ label: '跨源去重', value: label, tone: 'accent' })
  }
  if (typeof c.min_text_len === 'number' && c.min_text_len > 0) {
    chips.push({ label: '最短正文', value: `≥${c.min_text_len} 字` })
  }
  if (c.require_media) {
    chips.push({ label: '内容过滤', value: '仅搬运含媒体帖' })
  }
  if (c.content?.kind === 'poll' && c.content?.poll) {
    const optCnt = Array.isArray(c.content.poll.options) ? c.content.poll.options.length : 0
    chips.push({
      label: c.content.poll.quiz ? '知识问答 (Quiz)' : '原生投票',
      value: `${optCnt} 选项`,
      tone: 'accent',
    })
  }
  if (Array.isArray(c.followup_step_texts)) {
    const stepCnt = c.followup_step_texts.filter(
      (s: unknown) => typeof s === 'string' && s.trim().length > 0,
    ).length
    if (stepCnt > 0) {
      chips.push({ label: '递进追单', value: `${stepCnt} 阶话术`, tone: 'amber' })
    }
  }
  if (typeof c.interval === 'number') {
    const maxIv = typeof c.interval_max === 'number' && c.interval_max > c.interval ? `–${c.interval_max}` : ''
    chips.push({ label: '间隔', value: `${c.interval}${maxIv} 秒` })
  } else if (typeof c.group_interval === 'number') {
    const maxIv =
      typeof c.group_interval_max === 'number' && c.group_interval_max > c.group_interval
        ? `–${c.group_interval_max}`
        : ''
    chips.push({ label: '加群间隔', value: `${c.group_interval}${maxIv} 秒` })
  } else if (typeof c.action_interval_min === 'number') {
    const maxIv =
      typeof c.action_interval_max === 'number' && c.action_interval_max > c.action_interval_min
        ? `–${c.action_interval_max}`
        : ''
    chips.push({ label: '动作间隔', value: `${c.action_interval_min}${maxIv} 秒` })
  } else if (typeof c.poll_interval_secs === 'number') {
    chips.push({ label: '轮询周期', value: `${c.poll_interval_secs} 秒` })
  }
  if (typeof c.concurrency === 'number' && c.concurrency > 1) {
    chips.push({ label: '并发数', value: `${c.concurrency} 并发`, tone: 'accent' })
  }
  if (typeof c.rounds === 'number') {
    chips.push({
      label: '群发轮数',
      value: c.rounds === 0 ? '无限循环' : `${c.rounds} 轮`,
    })
  }
  if (c.active_start && c.active_end) {
    chips.push({ label: '活跃窗口', value: `${c.active_start}–${c.active_end}`, tone: 'accent' })
  }
  if (typeof c.standby_tag === 'string' && c.standby_tag.trim()) {
    chips.push({ label: '热备池', value: `#${c.standby_tag.trim()}`, tone: 'accent' })
  }
  if (typeof c.daily_limit_per_account === 'number' && c.daily_limit_per_account > 0) {
    chips.push({ label: '单号日限', value: `${c.daily_limit_per_account} 次/日` })
  }
  if (typeof c.auto_delete_after_secs === 'number' && c.auto_delete_after_secs > 0) {
    chips.push({ label: '定时自毁', value: `${c.auto_delete_after_secs} 秒`, tone: 'amber' })
  }
  const flags: string[] = []
  if (c.dedup_group_across_accounts) flags.push('跨号防撞车')
  if (c.delete_previous) flags.push('发新删旧')
  if (c.pin_after_send) flags.push('发后置顶')
  if (c.auto_leave) flags.push('失败退群')
  if (c.shuffle_targets) flags.push('随机乱序')
  if (c.auto_mute_archive) flags.push('自动静音归档')
  if (c.capture_only) flags.push('仅入池不冷发')
  if (c.followup_mode) flags.push(c.followup_include_replied ? '沉默追单(含已回复)' : '沉默追单')
  if (c.simulate_typing) flags.push('模拟输入')
  if (c.ai_rewrite) flags.push('AI洗稿')
  if (typeof c.prepend_header === 'string' && c.prepend_header.trim()) flags.push('头部前缀')
  if (c.content?.send_as_album) flags.push('相册组')
  if (c.content?.spoiler) flags.push('剧透遮罩')
  if (c.enable_p2p_chat) flags.push('P2P互聊')
  if (c.set_twofa) flags.push('2FA加固')
  if (c.kick_other_devices) flags.push('踢旧设备')
  if (flags.length > 0) {
    chips.push({ label: '启用策略', value: flags.join(' · ') })
  }
  return chips
})

const configTextPreview = computed(() => {
  const c = sanitizedConfig.value
  const contentText = typeof c.content?.text === 'string' ? c.content.text.trim() : ''
  const contentLink = typeof c.content?.link === 'string' ? c.content.link.trim() : ''
  const postLink = typeof c.post_link === 'string' ? c.post_link.trim() : ''
  const groupLink = typeof c.group_link === 'string' ? c.group_link.trim() : ''
  const kws: string[] = Array.isArray(c.watch_options?.keywords)
    ? c.watch_options.keywords
    : Array.isArray(c.include_keywords)
      ? c.include_keywords
      : []
  const parts: string[] = []
  if (kws.length > 0) parts.push(`关键词：${kws.slice(0, 8).join(' / ')}${kws.length > 8 ? ` 等 ${kws.length} 个` : ''}`)
  if (contentLink) parts.push(`转发源：${contentLink}`)
  if (postLink) parts.push(`目标帖：${postLink}`)
  if (groupLink) parts.push(`目标群：${groupLink}`)
  if (contentText) parts.push(`文案：${contentText.slice(0, 140)}${contentText.length > 140 ? '…' : ''}`)
  return parts.join(' ｜ ')
})

const hasConfigData = computed(() => Object.keys(sanitizedConfig.value).length > 0)

async function copyConfigJson() {
  try {
    await navigator.clipboard.writeText(JSON.stringify(sanitizedConfig.value, null, 2))
    toast('已复制脱敏任务参数 JSON 到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动展开查看', 'error')
  }
}

function exportDiagnosticsJson() {
  if (!task.value) return
  const payload = {
    exported_at: new Date().toISOString(),
    task: {
      id: task.value.id,
      name: task.value.name,
      kind: task.value.kind,
      status: task.value.status,
      total: task.value.total,
      processed: task.value.processed,
      succeeded: task.value.succeeded,
      failed: task.value.failed,
      skipped: task.value.skipped,
      summary: task.value.summary,
      created_at: task.value.created_at,
      updated_at: task.value.updated_at,
      stats: task.value.stats,
    },
    config: sanitizedConfig.value,
    failure_breakdown: failureBreakdown.value,
    items: filtered.value,
  }
  const blob = new Blob([JSON.stringify(payload, null, 2) + '\n'], {
    type: 'application/json;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  const safeName = task.value.name.replace(/[\\/:*?"<>|]/g, '_').slice(0, 40)
  a.href = url
  a.download = `${safeName || 'task'}-diagnostics.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出任务诊断报告 JSON（含 ${filtered.value.length} 条明细）`, 'success')
}

function startRename() {
  if (!task.value) return
  nameDraft.value = task.value.name
  editingName.value = true
  nextTick(() => {
    nameInputRef.value?.focus()
    nameInputRef.value?.select()
  })
}

async function saveRename() {
  if (!task.value || savingName.value) return
  const next = nameDraft.value.trim()
  if (!next) return toast('任务名称不能为空', 'error')
  const targetId = task.value.id
  savingName.value = true
  try {
    const updated = await api.renameTask(targetId, next)
    if (isUnmounted) return
    upsertTaskInStore(updated)
    if (store.detailTaskId === targetId) editingName.value = false
    toast('任务名称已更新', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重命名失败', 'error')
  } finally {
    if (!isUnmounted) savingName.value = false
  }
}

function csvCell(v: unknown): string {
  const raw = String(v ?? '')
  // 剥离前导空白（含 NBSP / 全角空格 / 换行，保留 \t 供公式前缀检测），防止 CSV 表格公式注入绕过
  const trimmed = raw.replace(/^[^\S\t]+/u, '')
  let guarded = raw
  if (/^[=@\t\r]/.test(trimmed) || (/^[+-]/.test(trimmed) && !/^[+-]\d*$/.test(trimmed))) {
    guarded = `'${raw}`
  }
  return /[",\r\n]/.test(guarded) ? `"${guarded.replace(/"/g, '""')}"` : guarded
}

function exportFilteredCsv() {
  if (!task.value || filtered.value.length === 0) return toast('当前筛选下没有可导出的明细', 'info')
  const lines = ['\uFEFF序号,账号,目标/项目,状态,结果说明,更新时间']
  for (const it of filtered.value) {
    lines.push(
      [it.seq, it.account_label, it.target_label, it.state, it.note, it.updated_at]
        .map(csvCell)
        .join(','),
    )
  }
  const blob = new Blob([lines.join('\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  const safeName = task.value.name.replace(/[\\/:*?"<>|]/g, '_').slice(0, 40)
  a.href = url
  a.download = `${safeName || 'task'}-items.csv`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

const FAILURE_ITEM_STATES = new Set([
  '失败',
  '结果未知',
  '连接失败',
  '连接超时',
  '检测失败',
  '未通过',
  '未完成',
  '登录失效',
  '疑似冻结',
  '双向受限',
  '永久受限',
  '受限',
  '限时受限',
])

const unsub = onTaskItemEvent((it) => {
  if (it.task_id !== store.detailTaskId) return
  if (loading.value) {
    inFlightSseItems.set(it.item_key, it)
  }
  const idx = items.value.findIndex((x) => x.item_key === it.item_key)
  if (idx >= 0) items.value[idx] = it
  else items.value.push(it)
})
onBeforeUnmount(() => {
  isUnmounted = true
  loadItemsSeq += 1
  unsub()
})

const filtered = computed(() => {
  const q = query.value.trim().toLowerCase()
  return items.value.filter((it) => {
    if (stateFilter.value !== '全部' && it.state !== stateFilter.value) return false
    if (!q) return true
    if (q === '未知原因' && !(it.note || '').trim() && FAILURE_ITEM_STATES.has(it.state)) {
      return true
    }
    return (
      it.account_label.toLowerCase().includes(q) ||
      it.target_label.toLowerCase().includes(q) ||
      it.state.toLowerCase().includes(q) ||
      it.note.toLowerCase().includes(q) ||
      normalizeFailureReason(it.note).toLowerCase() === q
    )
  })
})

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / pageSize.value)))
watch([totalPages, pageSize], ([tp]) => {
  if (page.value > tp) page.value = tp
})
const pageItems = computed(() => {
  const start = (page.value - 1) * pageSize.value
  return filtered.value.slice(start, start + pageSize.value)
})

const distinctStates = computed(() => {
  const s = new Set<string>(['全部'])
  items.value.forEach((it) => {
    if (it.state) s.add(it.state)
  })
  return Array.from(s)
})

const failedItems = computed(() =>
  items.value.filter((it) => FAILURE_ITEM_STATES.has(it.state)),
)

function normalizeFailureReason(note: string | null | undefined): string {
  const raw = (note || '未知原因').trim()
  return (
    raw
      .replace(/\b(FLOOD_WAIT|SLOWMODE_WAIT)_\d+\b/gi, '$1')
      .split(/\r?\n/)[0]
      .trim()
      .slice(0, 42) || '未知原因'
  )
}

const failureBreakdown = computed(() => {
  const counts = new Map<string, number>()
  for (const it of failedItems.value) {
    const norm = normalizeFailureReason(it.note)
    counts.set(norm, (counts.get(norm) || 0) + 1)
  }
  return Array.from(counts.entries())
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .slice(0, 5)
    .map(([reason, count]) => ({ reason, count }))
})

function filterByFailureReason(reason: string) {
  if (query.value === reason) {
    query.value = ''
    stateFilter.value = '全部'
  } else {
    query.value = reason
    const matchedStates = new Set(
      failedItems.value
        .filter((it) => normalizeFailureReason(it.note) === reason)
        .map((it) => it.state),
    )
    if (matchedStates.size === 1) {
      const onlyState = Array.from(matchedStates)[0]
      stateFilter.value = distinctStates.value.includes(onlyState) ? onlyState : '全部'
    } else {
      stateFilter.value = '全部'
    }
  }
  page.value = 1
}

async function copyFailedTargets() {
  const unique = uniqueFailedTargetList.value
  if (unique.length === 0) return toast('当前没有可复制的失败目标', 'info')
  try {
    await navigator.clipboard.writeText(unique.join('\n'))
    toast(`已复制 ${unique.length} 条去重失败目标到剪贴板，可直接粘贴重跑或拉黑`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

const uniqueFailedTargetList = computed(() =>
  Array.from(
    new Set(
      failedItems.value
        .map((it) => it.target_label.trim())
        .filter((s) => s && s !== '-'),
    ),
  ),
)

/** 任务后置根因快跳统计：精准识别禁言拒发、账号双向受限、代理连接失败三类高频故障，提供一键闭环修复入口。 */
const postTaskRemediation = computed(() => {
  if (store.role === 'support') {
    return { writeBlocked: 0, restricted: 0, proxyFailed: 0 }
  }
  let writeBlocked = 0
  let restricted = 0
  let proxyFailed = 0
  for (const it of items.value) {
    const st = (it.state || '').trim()
    const note = (it.note || '').trim()
    if (
      /CHAT_WRITE_FORBIDDEN|USER_BANNED_IN_CHANNEL|CHAT_SEND_PLAIN_FORBIDDEN|CHANNEL_PRIVATE|禁言|无发言权限|被封禁/i.test(
        note,
      )
    ) {
      writeBlocked += 1
    }
    if (st === '双向受限' || st === '限时受限' || st === '受限') {
      restricted += 1
    }
    if (
      st === '连接失败' ||
      st === '连接超时' ||
      /SOCKS|代理|proxy|timed out|connection refused/i.test(note)
    ) {
      proxyFailed += 1
    }
  }
  return { writeBlocked, restricted, proxyFailed }
})

function remediateFromTask(kind: 'write_blocked' | 'restricted' | 'proxy') {
  store.detailTaskId = null
  if (kind === 'write_blocked') {
    store.groupDirPresetFilter = { scope: 'write_blocked' }
    emit('navigate', 'group_directory')
  } else if (kind === 'restricted') {
    store.accountsPresetFilter = { status: 'restricted' }
    emit('navigate', 'accounts')
  } else {
    store.accountsPresetFilter = { openProxyPool: true }
    emit('navigate', 'accounts')
  }
}

const originRole = computed(() => {
  const rid = typeof sanitizedConfig.value.role_id === 'string' ? sanitizedConfig.value.role_id.trim() : ''
  if (!rid) return null
  return store.accountRoles.find((r) => r.id === rid) || null
})

function jumpToOriginRole() {
  const r = originRole.value
  if (!r || store.role === 'support') return
  store.rolesPresetSearch = r.name
  store.detailTaskId = null
  emit('navigate', 'roles')
}

const failedRecoveryAction = computed<{
  label: string
  mode: 'direct_list' | 'invite' | 'join'
} | null>(() => {
  if (!task.value || store.role === 'support' || uniqueFailedTargetList.value.length === 0) return null
  const k = task.value.kind
  if (k === 'direct_list' || k === 'direct_batch' || k === 'direct_keyword' || k === 'direct_watch') {
    return { label: `带入名单私发 (${uniqueFailedTargetList.value.length})`, mode: 'direct_list' }
  }
  if (k === 'invite_group') {
    return { label: `带入批量拉群 (${uniqueFailedTargetList.value.length})`, mode: 'invite' }
  }
  if (k === 'join_groups') {
    return { label: `带入批量加群 (${uniqueFailedTargetList.value.length})`, mode: 'join' }
  }
  return null
})

function recoverFailedTargetsToComposer() {
  const act = failedRecoveryAction.value
  const targets = uniqueFailedTargetList.value
  if (!act || targets.length === 0) return
  if (act.mode === 'direct_list') {
    store.directListDraftTargets = targets.join('\n')
    store.directListDraftFollowup = false
    store.detailTaskId = null
    emit('navigate', 'direct_list')
  } else if (act.mode === 'invite') {
    store.inviteGroupDraftTargets = targets.join('\n')
    store.phoneInviteOpenTab = 'invite'
    store.detailTaskId = null
    emit('navigate', 'phone_invite')
  } else if (act.mode === 'join') {
    store.joinGroupsDraftLinks = targets.join('\n')
    store.joinOpenTab = 'join'
    store.detailTaskId = null
    emit('navigate', 'join')
  }
}

/** 拉群任务中因对方隐私设置（禁止陌生人拉群 / 仅双向联系人可拉）被跳过的去重目标名单，支持一键转私信发送邀请链接救单。 */
const privacySkippedInviteTargets = computed(() => {
  if (!task.value || task.value.kind !== 'invite_group') return []
  const seen = new Set<string>()
  const out: string[] = []
  for (const it of items.value) {
    if (it.state !== '跳过') continue
    const note = (it.note || '').trim()
    const isPrivacy =
      note.includes('禁止被陌生人拉群') ||
      note.includes('仅双向联系人可拉群') ||
      note.includes('USER_PRIVACY_RESTRICTED') ||
      note.includes('USER_NOT_MUTUAL_CONTACT')
    if (!isPrivacy) continue
    const tgt = (it.target_label || '').trim()
    if (!tgt || tgt === '-') continue
    const key = tgt.toLowerCase()
    if (!seen.has(key)) {
      seen.add(key)
      out.push(tgt)
    }
  }
  return out
})

function recoverPrivacySkippedToDm() {
  const targets = privacySkippedInviteTargets.value
  if (targets.length === 0 || store.role === 'support') return
  const rawGroup =
    typeof sanitizedConfig.value.group_link === 'string'
      ? sanitizedConfig.value.group_link.trim()
      : ''
  let inviteLink = rawGroup
  if (inviteLink && !/^https?:\/\//i.test(inviteLink)) {
    const clean = inviteLink.replace(/^@+/, '')
    if (/^[A-Za-z][A-Za-z0-9_]{3,}$/.test(clean)) {
      inviteLink = `https://t.me/${clean}`
    }
  }
  store.directListDraftTargets = targets.join('\n')
  store.directListDraftFollowup = false
  store.directListDraftText = inviteLink
    ? `你好，刚邀请你加入交流群但你的隐私设置限制了直接拉群，点击此链接即可直接加入：${inviteLink}`
    : '你好，刚邀请你加入交流群但你的隐私设置限制了直接拉群，回复我一下发你直达邀请链接～'
  store.detailTaskId = null
  emit('navigate', 'direct_list')
  toast(`已带入 ${targets.length} 位隐私受限客户与邀请话术至「指定名单私信」`, 'success')
}

async function copyPrivacySkippedTargets() {
  const targets = privacySkippedInviteTargets.value
  if (targets.length === 0) return
  try {
    await navigator.clipboard.writeText(targets.join('\n'))
    toast(`已复制 ${targets.length} 位隐私受限拉群潜客名单`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

const isRunning = computed(() => Boolean(task.value && isTaskRunning(task.value.status)))
const hasRetryableLoadedItem = computed(() => {
  if (!task.value || items.value.length === 0) return true
  return items.value.some((it) => {
    if (task.value?.kind === 'profile_edit' && !it.item_key.startsWith('acc:')) return false
    if (it.item_key.includes(':failover:') || it.item_key.includes(':reader-failover:')) return false
    return isRetryableTaskItemState(it.state)
  })
})
const canRetryFailed = computed(
  () =>
    canMutateTask.value &&
    Boolean(task.value) &&
    canRetryFailedTask(task.value!) &&
    hasRetryableLoadedItem.value,
)

async function stop() {
  if (!task.value || actionBusy.value) return
  actionBusy.value = true
  try {
    await api.stopTask(task.value.id)
    if (!isUnmounted) toast('已发送停止指令，等待当前请求结束', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止任务失败', 'error')
  } finally {
    if (!isUnmounted) actionBusy.value = false
  }
}

async function resume() {
  if (!task.value || actionBusy.value) return
  actionBusy.value = true
  try {
    await api.resumeTask(task.value.id)
    if (!isUnmounted) toast('任务已恢复执行（自动跳过已完成与结果未知项）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复任务失败', 'error')
  } finally {
    if (!isUnmounted) actionBusy.value = false
  }
}

const EDITABLE_COMPOSER_TAB: Partial<Record<string, string>> = {
  broadcast: 'broadcast',
  channel_relay: 'channel_relay',
  direct_batch: 'direct_batch',
  direct_watch: 'direct_watch',
  direct_keyword: 'direct_keyword',
  direct_list: 'direct_list',
  phone_resolve: 'phone_invite',
  invite_group: 'phone_invite',
}

const canLoadToComposer = computed(() => {
  if (!task.value || store.role === 'support' || !hasConfigData.value) return false
  return Boolean(EDITABLE_COMPOSER_TAB[task.value.kind])
})

function loadTaskToComposer() {
  if (!task.value) return
  const targetTab = EDITABLE_COMPOSER_TAB[task.value.kind]
  if (!targetTab) return
  store.taskEditLoad = {
    kind: task.value.kind,
    name: task.value.name,
    config: JSON.parse(JSON.stringify(sanitizedConfig.value)),
  }
  store.detailTaskId = null
  emit('navigate', targetTab)
}

async function cloneCurrent() {
  if (!task.value || actionBusy.value) return
  actionBusy.value = true
  try {
    const next = await api.cloneTask(task.value.id)
    if (isUnmounted) return
    upsertTaskInStore(next)
    toast('已复刻当前任务配置并启动新任务', 'success')
    store.detailTaskId = next.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '克隆任务失败', 'error')
  } finally {
    if (!isUnmounted) actionBusy.value = false
  }
}

async function retryFailedCurrent() {
  if (!task.value || actionBusy.value) return
  actionBusy.value = true
  try {
    const next = await api.retryFailedTask(task.value.id)
    if (isUnmounted) return
    upsertTaskInStore(next)
    toast('已启动「仅重跑失败项」任务', 'success')
    store.detailTaskId = next.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重跑失败项失败', 'error')
  } finally {
    if (!isUnmounted) actionBusy.value = false
  }
}
</script>

<template>
  <div
    v-if="store.detailTaskId && task"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!actionBusy && !savingName && (store.detailTaskId = null)"
  >
    <div class="modal-panel flex max-h-[88dvh] w-full max-w-5xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--line-subtle)] px-6 py-4">
        <div class="min-w-0 flex-1">
          <div class="flex flex-wrap items-center gap-2">
            <template v-if="editingName">
              <input
                ref="nameInputRef"
                v-model="nameDraft"
                class="input !h-8 !w-64 text-sm"
                maxlength="120"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); saveRename() } }"
                @keydown.escape.stop="(e) => { if (!e.isComposing && !savingName) editingName = false }"
              />
              <button class="btn btn-primary btn-xs" :disabled="savingName" @click="saveRename">
                <Check class="h-3 w-3" />
                保存
              </button>
              <button class="btn btn-xs" :disabled="savingName" @click="editingName = false">取消</button>
            </template>
            <template v-else>
              <h3 class="truncate text-[15.5px] font-semibold text-[var(--ink)]">{{ task.name }}</h3>
              <button
                v-if="canMutateTask"
                class="btn btn-ghost btn-xs !px-1.5"
                title="重命名任务"
                @click="startRename"
              >
                <Pencil class="h-3 w-3" />
              </button>
            </template>
            <span class="badge badge-gray">{{ taskKindName(task.kind) }}</span>
            <span class="badge" :class="statusBadgeClass(task.status)">{{ task.status }}</span>
            <button
              v-if="originRole && store.role !== 'support'"
              type="button"
              class="badge badge-blue cursor-pointer hover:opacity-85"
              :title="`点击直达所属账号角色「${originRole.name}」`"
              @click="jumpToOriginRole"
            >
              角色：{{ originRole.name }}
              <ArrowUpRight class="ml-0.5 h-3 w-3" />
            </button>
          </div>
          <p class="mt-1 text-xs text-[var(--muted)]">
            {{ task.summary || '—' }}
            <span v-if="task.countdown" class="tabular-nums ml-2 font-medium text-[var(--accent)]">
              · {{ task.countdown }}
            </span>
          </p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            v-if="task.kind === 'phone_resolve' && store.role !== 'support'"
            type="button"
            class="btn btn-primary btn-sm"
            title="打开「筛号与拉群」工作台查看结构化 UID 结果、导出 CSV 或一键拉群"
            @click="
              store.phoneInviteTaskId = task.id;
              store.phoneInviteOpenTab = 'resolve';
              store.detailTaskId = null;
              emit('navigate', 'phone_invite')
            "
          >
            查看筛号明细
          </button>
          <button
            v-if="hasConfigData"
            type="button"
            class="btn btn-sm"
            :class="showConfig ? '!border-[var(--accent)] !text-[var(--accent)]' : ''"
            title="展开/收起该任务的运行参数与脱敏配置 JSON"
            @click="showConfig = !showConfig"
          >
            <SlidersHorizontal class="h-3.5 w-3.5" />
            运行参数
          </button>
          <button
            v-if="canRetryFailed"
            class="btn btn-sm"
            :disabled="actionBusy"
            title="仅针对明确失败的目标项创建重跑任务（自动跳过已完成与结果未知项）"
            @click="retryFailedCurrent"
          >
            <RotateCcw class="h-3.5 w-3.5 text-amber-600 dark:text-amber-400" />
            仅重跑失败
          </button>
          <button
            v-if="canLoadToComposer"
            type="button"
            class="btn btn-sm"
            :disabled="actionBusy"
            title="将此任务的参数载入对应表单页面，微调文案/目标/间隔后重新发起"
            @click="loadTaskToComposer"
          >
            <SquarePen class="h-3.5 w-3.5 text-[var(--accent)]" />
            编辑重发
          </button>
          <button
            v-if="canMutateTask && store.role !== 'support'"
            class="btn btn-sm"
            :disabled="actionBusy"
            title="复用当前任务全部参数启动一次新任务"
            @click="cloneCurrent"
          >
            <Copy class="h-3.5 w-3.5" />
            克隆配置
          </button>
          <button v-if="canMutateTask && isRunning" class="btn btn-danger btn-sm" :disabled="actionBusy" @click="stop">
            <Square class="h-3 w-3 fill-current" />
            停止任务
          </button>
          <button v-else-if="canMutateTask && canResumeTask(task)" class="btn btn-primary btn-sm" :disabled="actionBusy" @click="resume">
            <Play class="h-3 w-3 fill-current" />
            继续 / 恢复
          </button>
          <button class="btn btn-sm" :disabled="loading" @click="loadItems(task.id)">
            <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': loading }" />
          </button>
          <button class="btn btn-ghost btn-sm" :disabled="actionBusy || savingName" @click="store.detailTaskId = null">
            <X class="h-4 w-4" />
          </button>
        </div>
      </div>

      <!-- 折叠运行参数摘要与脱敏配置检视器 -->
      <div
        v-if="showConfig && hasConfigData"
        class="space-y-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3 text-xs"
      >
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-1.5">
            <span
              v-for="chip in configSummaryChips"
              :key="chip.label"
              class="inline-flex items-center gap-1 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2 py-0.5 text-[11px]"
            >
              <span class="text-[var(--muted)]">{{ chip.label }}：</span>
              <span
                class="font-medium tabular-nums"
                :class="
                  chip.tone === 'accent'
                    ? 'text-[var(--accent)]'
                    : chip.tone === 'amber'
                      ? 'text-amber-600 dark:text-amber-400'
                      : 'text-[var(--ink)]'
                "
              >
                {{ chip.value }}
              </span>
            </span>
            <span v-if="configSummaryChips.length === 0" class="text-[11px] text-[var(--muted)]">
              无结构化摘要字段，请展开下方脱敏 JSON 查看完整参数。
            </span>
          </div>
          <div class="flex shrink-0 items-center gap-1.5">
            <button type="button" class="btn btn-xs" @click="showRawConfig = !showRawConfig">
              <Code2 class="h-3 w-3" />
              {{ showRawConfig ? '收起 JSON' : '查看 JSON' }}
            </button>
            <button type="button" class="btn btn-xs" @click="copyConfigJson">
              <ClipboardCopy class="h-3 w-3" />
              复制参数
            </button>
          </div>
        </div>
        <p v-if="configTextPreview" class="break-all text-[11px] leading-relaxed text-[var(--ink-secondary)]">
          {{ configTextPreview }}
        </p>
        <pre
          v-if="showRawConfig"
          class="mono max-h-44 overflow-auto rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5 text-[11px] leading-relaxed text-[var(--ink-secondary)]"
        >{{ JSON.stringify(sanitizedConfig, null, 2) }}</pre>
      </div>

      <div
        v-if="task.stats && Object.keys(task.stats).length > 0 && task.stats.phase"
        class="tabular-nums flex flex-wrap gap-5 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-2.5 text-xs text-[var(--ink-secondary)]"
      >
        <span>阶段：<strong class="text-[var(--ink)]">{{ task.stats.phase }}</strong></span>
        <span>已扫描：<strong class="text-[var(--ink)]">{{ task.stats.scanned ?? 0 }}</strong></span>
        <span>已过滤：<strong class="text-[var(--ink)]">{{ task.stats.filtered ?? 0 }}</strong></span>
        <span>已去重：<strong class="text-[var(--ink)]">{{ task.stats.duplicate ?? 0 }}</strong></span>
        <span>机器人：<strong class="text-[var(--ink)]">{{ task.stats.bots ?? 0 }}</strong></span>
        <span v-if="task.kind === 'direct_keyword'">
          命中：<strong class="text-emerald-600 dark:text-emerald-400">{{ task.stats.matched ?? 0 }}</strong> · 未命中：<strong>{{ task.stats.unmatched ?? 0 }}</strong>
        </span>
      </div>

      <!-- 失败原因归因分布条（点击任意原因胶囊一键过滤明细） -->
      <div
        v-if="failureBreakdown.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-rose-50/60 px-6 py-2 text-xs dark:bg-rose-950/25"
      >
        <div class="flex flex-wrap items-center gap-1.5">
          <span class="inline-flex items-center gap-1 font-medium text-rose-700 dark:text-rose-300">
            <AlertTriangle class="h-3.5 w-3.5" />
            失败原因归因 Top {{ failureBreakdown.length }}：
          </span>
          <button
            v-for="item in failureBreakdown"
            :key="item.reason"
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded-[5px] border px-2 py-0.5 text-[11px] transition"
            :class="
              query === item.reason
                ? 'border-rose-500 bg-rose-600 text-white'
                : 'border-rose-200 bg-[var(--surface)] text-rose-700 hover:border-rose-400 dark:border-rose-800/60 dark:text-rose-300'
            "
            title="点击按此失败原因过滤下方明细"
            @click="filterByFailureReason(item.reason)"
          >
            <span class="max-w-[200px] truncate">{{ item.reason }}</span>
            <span class="tabular-nums font-semibold">×{{ item.count }}</span>
          </button>
        </div>
        <div class="flex shrink-0 flex-wrap items-center gap-1.5">
          <button
            v-if="postTaskRemediation.writeBlocked > 0"
            type="button"
            class="btn btn-xs text-rose-700 dark:text-rose-300"
            title="直达群组资产库筛选近 7 日禁言拒发群，支持一键解除标记或清理退群"
            @click="remediateFromTask('write_blocked')"
          >
            <ArrowUpRight class="h-3 w-3" />
            排查禁言群 ({{ postTaskRemediation.writeBlocked }})
          </button>
          <button
            v-if="postTaskRemediation.restricted > 0"
            type="button"
            class="btn btn-xs text-amber-700 dark:text-amber-300"
            title="直达账号列表筛选全部双向/限时受限号，一键发起 @SpamBot 批量自动申诉"
            @click="remediateFromTask('restricted')"
          >
            <ArrowUpRight class="h-3 w-3" />
            去申诉受限号 ({{ postTaskRemediation.restricted }})
          </button>
          <button
            v-if="postTaskRemediation.proxyFailed > 0"
            type="button"
            class="btn btn-xs"
            title="直达代理资产池一键巡检坏代理并自动热迁移受影响账号"
            @click="remediateFromTask('proxy')"
          >
            <ArrowUpRight class="h-3 w-3" />
            代理池自愈 ({{ postTaskRemediation.proxyFailed }})
          </button>
          <button
            v-if="failedRecoveryAction"
            type="button"
            class="btn btn-primary btn-xs"
            title="将去重后的失败目标直接带入对应发起工作台换号/调参重发"
            @click="recoverFailedTargetsToComposer"
          >
            <ArrowUpRight class="h-3 w-3" />
            {{ failedRecoveryAction.label }}
          </button>
          <button
            type="button"
            class="btn btn-xs"
            title="复制所有失败/未知项的去重目标列表到剪贴板"
            @click="copyFailedTargets"
          >
            <ClipboardCopy class="h-3 w-3" />
            复制失败目标 ({{ uniqueFailedTargetList.length }})
          </button>
        </div>
      </div>

      <!-- 拉群隐私受限潜客救单条（一键转指定名单私信发送进群邀请链接） -->
      <div
        v-if="privacySkippedInviteTargets.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-indigo-50/70 px-6 py-2 text-xs dark:bg-indigo-950/30"
      >
        <div class="flex items-center gap-1.5 text-indigo-800 dark:text-indigo-200">
          <ShieldAlert class="h-3.5 w-3.5 shrink-0" />
          <span>
            拉群隐私拦截救单：有 <strong class="tabular-nums">{{ privacySkippedInviteTargets.length }}</strong> 位目标用户因开启「禁止陌生人拉群 / 仅联系人可拉」被跳过，可直接改发私信邀请链接转化。
          </span>
        </div>
        <div class="flex shrink-0 flex-wrap items-center gap-1.5">
          <button
            v-if="store.role !== 'support'"
            type="button"
            class="btn btn-primary btn-xs"
            title="将这批隐私受限的 @用户名 与自动生成的进群邀请话术一键带入「指定名单私信」"
            @click="recoverPrivacySkippedToDm"
          >
            <Send class="h-3 w-3" />
            一键转私信发邀请链接 ({{ privacySkippedInviteTargets.length }})
          </button>
          <button
            type="button"
            class="btn btn-xs"
            title="复制全部隐私受限目标 @用户名 到剪贴板"
            @click="copyPrivacySkippedTargets"
          >
            <ClipboardCopy class="h-3 w-3" />
            复制名单
          </button>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-3">
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="query"
              class="input !w-64 !pl-8 !pr-7"
              placeholder="搜索账号、目标、状态或说明…"
              @input="page = 1"
            />
            <button
              v-if="query"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="query = ''; page = 1"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <AppSelect
            v-model="stateFilter"
            :options="distinctStates.map((s) => ({ value: s, label: s }))"
            class="!w-36"
            @change="page = 1"
          />
          <button
            v-if="hasActiveItemFilter"
            type="button"
            class="btn btn-xs"
            title="重置搜索词与状态筛选"
            @click="resetItemFilters"
          >
            重置筛选
          </button>
          <button
            class="btn btn-xs"
            :disabled="filtered.length === 0"
            title="按当前筛选条件导出 Excel 可直接打开的 CSV 明细"
            @click="exportFilteredCsv"
          >
            <FileSpreadsheet class="h-3.5 w-3.5" />
            导出 CSV
          </button>
          <button
            class="btn btn-xs"
            title="导出任务摘要、脱敏配置参数、失败归因与明细的完整 JSON 诊断报告"
            @click="exportDiagnosticsJson"
          >
            <Download class="h-3.5 w-3.5" />
            诊断 JSON
          </button>
        </div>
        <div class="tabular-nums text-xs text-[var(--muted)]">
          成功 <strong class="text-emerald-600 dark:text-emerald-400">{{ task.succeeded }}</strong> · 跳过/待审
          <strong class="text-amber-600 dark:text-amber-400">{{ task.skipped }}</strong> · 失败/未知
          <strong class="text-rose-600 dark:text-rose-400">{{ task.failed }}</strong> · 明细共 {{ filtered.length }} 条
        </div>
      </div>

      <div class="table-wrap flex-1 overflow-y-auto px-2 pb-2">
        <div v-if="loading" class="py-14 text-center text-xs text-[var(--muted)]">正在加载任务明细…</div>
        <div v-else-if="pageItems.length === 0" class="py-14 text-center text-xs text-[var(--muted)]">暂无明细记录</div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th class="w-14">#</th>
              <th>账号</th>
              <th>目标 / 项目</th>
              <th class="w-28">状态</th>
              <th>结果说明</th>
              <th class="w-40">更新时间</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="it in pageItems" :key="it.item_key">
              <td class="tabular-nums text-[var(--muted)]">{{ it.seq }}</td>
              <td class="font-medium text-[var(--ink)]">
                <button
                  v-if="it.account_label && it.account_label !== '-'"
                  type="button"
                  class="cursor-pointer text-left hover:text-[var(--accent)] hover:underline"
                  title="点击按此账号过滤任务明细"
                  @click="quickFilterAccount(it.account_label)"
                >
                  {{ it.account_label }}
                </button>
                <span v-else>{{ it.account_label }}</span>
              </td>
              <td class="text-[var(--ink-secondary)]">{{ it.target_label }}</td>
              <td>
                <span class="badge" :class="statusBadgeClass(it.state)">{{ it.state }}</span>
              </td>
              <td class="max-w-md break-all text-xs text-[var(--ink-secondary)]">{{ it.note }}</td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ it.updated_at }}</td>
            </tr>
          </tbody>
        </table>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3 text-xs text-[var(--muted)]">
        <div class="flex items-center gap-2">
          <span class="tabular-nums">第 {{ page }} / {{ totalPages }} 页 · 共 {{ filtered.length }} 条</span>
          <AppSelect
            v-model="pageSize"
            :options="pageSizeOptions"
            size="sm"
            class="!w-28"
            @change="page = 1"
          />
        </div>
        <div class="flex gap-1.5">
          <button class="btn btn-xs" :disabled="page <= 1" @click="page--">上一页</button>
          <button class="btn btn-xs" :disabled="page >= totalPages" @click="page++">下一页</button>
        </div>
      </div>
    </div>
  </div>
</template>
