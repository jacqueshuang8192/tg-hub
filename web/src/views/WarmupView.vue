<script setup lang="ts">
/**
 * 自动化养号 / 账号保活工作台视图。
 *
 * 支持多账号按标签快速勾选、模拟真实人类浏览公开频道并标记已读、随机发送正向 Emoji 表情互动、
 * 向自身收藏夹发送 Spintax 日常备忘保活，以及一键保存为每日定时养号计划。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import {
  AlertTriangle,
  CalendarClock,
  CheckCircle2,
  ChevronDown,
  Copy,
  Flame,
  Megaphone,
  Pencil,
  Play,
  Power,
  RotateCcw,
  Sparkles,
  Square,
  Trash2,
  Upload,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  canResumeTask,
  canRetryFailedTask,
  extractTelegramUsername,
  isAccountUnavailable,
  isTaskRunning,
  isValidTelegramPostLink,
  matchesAccountQuery,
  statusBadgeClass,
  type ScheduledJob,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import { askConfirm, refreshAll, refreshSchedules, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

function jumpToNurtureLogs() {
  store.logsPresetFilter = { quickPreset: 'nurture', autoQuery: true }
  emit('navigate', 'logs')
}

const initialWarmupTab = store.warmupOpenTab || 'warmup'
if (store.warmupOpenTab) store.warmupOpenTab = ''
const activeTab = ref<'warmup' | 'engage'>(initialWarmupTab)

watch(
  () => store.warmupOpenTab,
  (tab) => {
    if (!tab) return
    activeTab.value = tab
    store.warmupOpenTab = ''
  },
)

// 定向帖子氛围组状态 (PostEngage)
const engageTaskName = ref('')
const engageSelectedIds = ref<Set<string>>(new Set())
const engageAccountSearch = ref('')
const filteredEngageAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, engageAccountSearch.value)),
)
const engagePostLink = ref('')

function consumeWarmupEngageDraftLink() {
  const url = store.warmupEngageDraftLink.trim()
  if (!url) return
  store.warmupEngageDraftLink = ''
  activeTab.value = 'engage'
  const existing = engagePostLink.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  if (!existing.some((x) => x.toLowerCase() === url.toLowerCase())) {
    existing.push(url)
    engagePostLink.value = existing.join('\n')
  }
  toast('已带入帖子链接到「帖子氛围组」，勾选账号即可启动互动', 'info')
}

consumeWarmupEngageDraftLink()
watch(
  () => store.warmupEngageDraftLink,
  (v) => {
    if (v) consumeWarmupEngageDraftLink()
  },
)
const parsedEngagePostLinks = computed(() => {
  const seen = new Set<string>()
  const out: string[] = []
  for (const raw of engagePostLink.value.split(/[\n,，;；]+/)) {
    const t = raw.trim()
    if (!t) continue
    const k = t.toLowerCase()
    if (!seen.has(k)) {
      seen.add(k)
      out.push(t)
    }
  }
  return out
})

const invalidEngagePostLinks = computed(() =>
  parsedEngagePostLinks.value.filter((l) => !isValidTelegramPostLink(l)),
)

function pruneInvalidEngagePostLinks() {
  const valid = parsedEngagePostLinks.value.filter((l) => isValidTelegramPostLink(l))
  const removed = parsedEngagePostLinks.value.length - valid.length
  engagePostLink.value = valid.join('\n')
  toast(
    removed > 0 ? `已剔除 ${removed} 条格式无效的帖子链接（保留 ${valid.length} 条）` : '全部帖子链接格式有效',
    removed > 0 ? 'success' : 'info',
  )
}

const engageCommentTplPickId = ref('')
const engageCommentTplOptions = computed(() => [
  { value: '', label: '从话术库导入…' },
  ...store.templates.map((t) => ({
    value: t.id,
    label: `${t.name} (${t.content.split(/\r?\n/).filter((l) => l.trim()).length}行)`,
  })),
])

function importEngageCommentsFromTemplate(tplId: string) {
  engageCommentTplPickId.value = ''
  if (!tplId) return
  const tpl = store.templates.find((t) => t.id === tplId)
  if (!tpl) return
  const incoming = tpl.content
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean)
  if (incoming.length === 0) return toast('所选话术模板内容为空', 'info')
  const existing = engageCommentsText.value
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean)
  const seen = new Set(existing.map((s) => s.toLowerCase()))
  let added = 0
  for (const line of incoming) {
    if (seen.has(line.toLowerCase())) continue
    seen.add(line.toLowerCase())
    existing.push(line)
    added += 1
  }
  engageCommentsText.value = existing.join('\n')
  toast(
    added > 0
      ? `已从话术模板「${tpl.name}」导入 ${added} 条讨论区热评话术`
      : `模板「${tpl.name}」内容已全部存在于评论池`,
    added > 0 ? 'success' : 'info',
  )
}
const engageIncrementView = ref(true)
const engageSendReaction = ref(true)
const engageEmojisText = ref('👍 ❤️ 🔥 👏 🎉')
const engageReactionProb = ref(80)
const engageVoteOption = ref<string>('')
const engageEnableComment = ref(false)
const engageCommentsText = ref(
  '{太赞了|很有帮助|干货满满}！\n{支持一下|前排围观|收藏了} 👍\n{说得很透彻|值得学习|期待后续更新}',
)
const engageInterval = ref(6)
const engageIntervalMax = ref<number | string>(15)
const startingEngage = ref(false)

const engageTasks = computed(() => store.tasks.filter((t) => t.kind === 'post_engage'))

function toggleEngageAccount(id: string) {
  const next = new Set(engageSelectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  engageSelectedIds.value = next
}

async function startEngageNow() {
  if (startingEngage.value) return
  const ids = Array.from(engageSelectedIds.value)
  if (ids.length === 0) return toast('请至少勾选一个参与互动的账号', 'error')
  if (parsedEngagePostLinks.value.length === 0) {
    return toast('请输入至少一条目标频道帖子链接（如 https://t.me/channel/123）', 'error')
  }
  if (parsedEngagePostLinks.value.length > 20) {
    return toast('单次批量帖子互动最多支持 20 条帖子链接', 'error')
  }
  const voteIdx =
    engageVoteOption.value !== '' && engageVoteOption.value !== null
      ? Number(engageVoteOption.value)
      : null
  let reactionProb = 0
  if (engageSendReaction.value) {
    const rawProbVal = engageReactionProb.value as number | string
    if (rawProbVal === '' || rawProbVal === null || rawProbVal === undefined) {
      return toast('开启表情点赞时请填写点赞触发概率（0–100%）', 'error')
    }
    const parsedProb = Number(rawProbVal)
    if (!Number.isFinite(parsedProb) || parsedProb < 0 || parsedProb > 100) {
      return toast('表情点赞触发概率需在 0–100% 之间', 'error')
    }
    reactionProb = Math.floor(parsedProb)
  }
  const effectiveReaction = engageSendReaction.value && reactionProb > 0
  if (
    !engageIncrementView.value &&
    !effectiveReaction &&
    voteIdx === null &&
    !engageEnableComment.value
  ) {
    return toast(
      engageSendReaction.value && reactionProb === 0
        ? '仅开启表情点赞时，点赞概率必须大于 0%'
        : '请至少勾选一项互动动作（浏览量 / 表情点赞 / 投票 / 讨论区评论）',
      'error',
    )
  }
  const comment_texts = engageEnableComment.value
    ? engageCommentsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  if (engageEnableComment.value && comment_texts.length === 0) {
    return toast('开启讨论区评论时请至少填写一条评论话术', 'error')
  }
  if (engageEnableComment.value && comment_texts.some((s) => s.length > 4096)) {
    return toast('讨论区评论话术单条不能超过 4096 个 UTF-16 字符单位', 'error')
  }
  const reaction_emojis = engageSendReaction.value
    ? engageEmojisText.value
        .split(/[\s,，]+/)
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  const rawIvVal = engageInterval.value as number | string
  if (rawIvVal === '' || rawIvVal === null || rawIvVal === undefined) {
    return toast('请填写互动基础间隔（1–3600 秒）', 'error')
  }
  const rawIv = Number(rawIvVal)
  if (!Number.isFinite(rawIv) || rawIv < 1 || rawIv > 3600) {
    return toast('互动基础间隔需在 1–3600 秒之间', 'error')
  }
  const baseIv = Math.floor(rawIv)
  const maxVal =
    engageIntervalMax.value === '' || engageIntervalMax.value === null
      ? null
      : Number(engageIntervalMax.value)
  if (maxVal !== null) {
    if (!Number.isFinite(maxVal) || maxVal < 0 || maxVal > 3600) {
      return toast('互动间隔随机上限需在 0–3600 秒之间（留空表示固定间隔）', 'error')
    }
    if (maxVal > 0 && Math.floor(maxVal) < baseIv) {
      return toast('互动间隔随机上限不能小于基础间隔', 'error')
    }
  }
  startingEngage.value = true
  try {
    const task = await api.startEngageTask({
      name: engageTaskName.value.trim() || undefined,
      account_ids: ids,
      post_link: parsedEngagePostLinks.value[0],
      post_links: parsedEngagePostLinks.value,
      increment_view: engageIncrementView.value,
      send_reaction: engageSendReaction.value,
      reaction_emojis: engageSendReaction.value
        ? reaction_emojis.length > 0
          ? reaction_emojis
          : ['👍', '❤️', '🔥']
        : [],
      reaction_probability: engageSendReaction.value ? reactionProb : 0,
      vote_option_index:
        voteIdx !== null && Number.isFinite(voteIdx) && voteIdx >= 0 ? Math.floor(voteIdx) : null,
      enable_comment: engageEnableComment.value,
      comment_texts,
      interval: baseIv,
      interval_max: maxVal !== null && maxVal > 0 ? Math.floor(maxVal) : null,
    })
    if (isUnmounted) return
    engageTaskName.value = ''
    toast(`已启动定向帖子氛围组互动（${ids.length} 个账号）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动帖子互动失败', 'error')
  } finally {
    if (!isUnmounted) startingEngage.value = false
  }
}

const selectedIds = ref<Set<string>>(new Set())

function consumePreselectedWarmupAccounts() {
  const handoff = store.preselectedAccounts
  if (!handoff || handoff.target !== 'warmup') return
  store.preselectedAccounts = null
  const valid = new Set(store.accounts.map((a) => a.id))
  const picked = handoff.ids.filter((id) => valid.has(id))
  if (picked.length > 0) {
    selectedIds.value = new Set(picked)
    activeTab.value = 'warmup'
    toast(`已从账号管理带入 ${picked.length} 个账号`, 'success')
  }
}
consumePreselectedWarmupAccounts()
watch(
  () => store.preselectedAccounts,
  () => consumePreselectedWarmupAccounts(),
)
const warmupAccountSearch = ref('')
const filteredWarmupAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, warmupAccountSearch.value)),
)
const neverWarmedHealthyIds = computed(() =>
  filteredWarmupAccounts.value
    .filter((a) => !isAccountUnavailable(a.status) && (a.warmup_runs || 0) === 0)
    .map((a) => a.id),
)
const lowWarmupHealthyIds = computed(() =>
  filteredWarmupAccounts.value
    .filter((a) => !isAccountUnavailable(a.status) && (a.warmup_runs || 0) < 3)
    .map((a) => a.id),
)

function selectWarmupCohort(kind: 'never' | 'low') {
  const ids = kind === 'never' ? neverWarmedHealthyIds.value : lowWarmupHealthyIds.value
  if (ids.length === 0) {
    return toast(
      kind === 'never' ? '当前筛选下没有从未养过的可用账号' : '当前筛选下所有可用账号养号次数均已达 3 次以上',
      'info',
    )
  }
  selectedIds.value = new Set(ids)
  toast(
    kind === 'never'
      ? `已勾选 ${ids.length} 个从未养过（×0）的健康可用账号`
      : `已勾选 ${ids.length} 个累计养号少于 3 次的健康可用账号`,
    'success',
  )
}

// 新号渐进式自动孵化与满天毕业流水线概览
const runningNurtureCheck = ref(false)
const nurtureTag = computed(
  () => (store.settings?.auto_nurture_tag || '孵化中').trim().replace(/^#+/, '') || '孵化中',
)
const nurtureGraduateDays = computed(() =>
  Math.max(1, Math.floor(Number(store.settings?.auto_nurture_graduate_days) || 7)),
)
const nurtureGraduateTag = computed(() =>
  (store.settings?.auto_nurture_graduate_tag || '主力号').trim().replace(/^#+/, ''),
)
const nurturePipeline = computed(() => {
  const tagLower = nurtureTag.value.toLowerCase()
  const gradDays = nurtureGraduateDays.value
  const nowMs = Date.now()
  let silentCount = 0
  let lightCount = 0
  let readyCount = 0
  const allIds: string[] = []
  const healthyIds: string[] = []
  for (const a of store.accounts) {
    const hasTag = (a.tags || []).some((t) => t.trim().replace(/^#+/, '').toLowerCase() === tagLower)
    if (!hasTag) continue
    allIds.push(a.id)
    if (!isAccountUnavailable(a.status)) healthyIds.push(a.id)
    const ts = Date.parse((a.created_at || '').trim().replace(' ', 'T'))
    const ageDays = Number.isFinite(ts) ? Math.max(0, Math.floor((nowMs - ts) / 86400000)) : 0
    if (ageDays >= gradDays) readyCount += 1
    else if (ageDays <= 2) silentCount += 1
    else lightCount += 1
  }
  return {
    total: allIds.length,
    healthyIds,
    silentCount,
    lightCount,
    readyCount,
  }
})

function selectNurtureAccountsOnly() {
  if (nurturePipeline.value.healthyIds.length === 0) {
    return toast(`当前没有可用的 #${nurtureTag.value} 账号`, 'info')
  }
  selectedIds.value = new Set(nurturePipeline.value.healthyIds)
  toast(`已勾选 ${nurturePipeline.value.healthyIds.length} 个 #${nurtureTag.value} 孵化期账号`, 'success')
}

async function runNurtureGraduationNow() {
  if (runningNurtureCheck.value) return
  runningNurtureCheck.value = true
  try {
    const res = await api.runAccountNurtureCheck(false)
    if (isUnmounted) return
    await refreshAll()
    if (res.graduated_count > 0) {
      toast(
        `已为 ${res.graduated_count} 个满 ${res.graduate_days} 天健康新号自动毕业转正${res.graduate_tag ? `（换标 #${res.graduate_tag}）` : ''}`,
        'success',
      )
    } else {
      toast(
        `巡检完成：暂无满 ${res.graduate_days} 天且健康无受限的待转正账号（剩余孵化中 ${res.remaining_nurture_count} 号）`,
        'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '执行孵化转正验收失败', 'error')
  } finally {
    if (!isUnmounted) runningNurtureCheck.value = false
  }
}
const channelsText = ref('@telegram\n@durov\n@tginfoen')
const channelsPerRun = ref(0)
const readMessages = ref(true)
const sendReactions = ref(true)
const reactionProbability = ref(65)
const emojisText = ref('👍 ❤️ 🔥 👏 🎉')
const browseJoinedGroups = ref(true)
const saveNoteToSelf = ref(false)
const selfNotesText = ref(
  '{早安|今日记录|打卡}：整理待办清单\n{学习笔记|备忘}：保持节奏，稳步推进\n{日常记录|状态}：一切正常',
)
const enableP2pChat = ref(false)
const p2pMessagesText = ref(
  '{你好呀|哈喽|嗨}，{最近怎么样|今天忙不忙}？\n{挺好的|还可以|刚忙完}，{你那边呢|最近还好吗}？\n{一切顺利|都挺稳的}，{有空常联系|回聊}！',
)
const concurrency = ref(2)
const actionMin = ref(4)
const actionMax = ref(12)
const accountInterval = ref(5)
const graduateAfterRuns = ref(0)
const showGraduateBox = ref(false)
const graduateRemoveTag = ref('新号')
const graduateAddTag = ref('主力')
const dailyTime = ref('09:30')
const scheduleName = ref('')
const scheduleJitter = ref(15)
const scheduleWeekdays = ref<number[]>([])
const scheduleTags = ref<Set<string>>(new Set())
const editingScheduleId = ref('')
const editingScheduleName = ref('')
const editingScheduleEnabled = ref(true)
const launching = ref(false)
const savingSchedule = ref(false)

const WEEKDAY_OPTS = [
  { d: 1, l: '一' },
  { d: 2, l: '二' },
  { d: 3, l: '三' },
  { d: 4, l: '四' },
  { d: 5, l: '五' },
  { d: 6, l: '六' },
  { d: 7, l: '日' },
]

const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)

const availableAccountTags = computed(() => {
  if (isAccountScoped.value) {
    return [...store.allowedTags].sort()
  }
  const s = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) s.add(t)
  }
  return Array.from(s).sort()
})

watch(
  [isAccountScoped, () => store.allowedTags],
  ([scoped, allowed]) => {
    if (!scoped || allowed.length === 0) return
    if (
      !graduateAddTag.value.trim() ||
      !allowed.some((t) => t.toLowerCase() === graduateAddTag.value.trim().toLowerCase())
    ) {
      graduateAddTag.value = allowed[0]
    }
    const allowedLower = new Set(allowed.map((t) => t.toLowerCase()))
    let changed = false
    const next = new Set<string>()
    for (const tg of scheduleTags.value) {
      if (allowedLower.has(tg.toLowerCase())) next.add(tg)
      else changed = true
    }
    if (changed) scheduleTags.value = next
  },
  { immediate: true },
)

function validateScopedGraduation(payload: {
  graduate_after_runs: number
  graduate_remove_tag: string
  graduate_add_tag: string
}): string | null {
  if (payload.graduate_after_runs <= 0) return null
  const clean = (s: string) => s.trim().replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  const rawRm = payload.graduate_remove_tag.trim()
  const rawAdd = payload.graduate_add_tag.trim()
  const rmTag = clean(rawRm)
  const addTag = clean(rawAdd)
  if (rawRm && !rmTag) {
    return '毕业移除旧标签格式无效（请勿仅包含 # 或控制字符；不移除请留空）'
  }
  if (rawAdd && !addTag) {
    return '毕业晋升新标签格式无效（请勿仅包含 # 或控制字符；不添加请留空）'
  }
  if (rmTag && addTag && rmTag.toLowerCase() === addTag.toLowerCase()) {
    return '毕业移除旧标签与晋升新标签不能相同（移除并晋升同一标签会形成无效自循环）'
  }
  if (!isAccountScoped.value) return null
  const allowedLowers = store.allowedTags.map((t) => clean(t).toLowerCase()).filter(Boolean)
  if (addTag && !allowedLowers.includes(addTag.toLowerCase())) {
    return `当前角色受账号分组隔离约束，晋升新标签仅限授权标签（${store.allowedTags.map((t) => `#${t}`).join(' / ')}）`
  }
  if (rmTag && !addTag) {
    return '分组隔离角色在毕业移除旧标签时，必须同时填写一个已授权的晋升新标签'
  }
  return null
}

function toggleScheduleWeekday(d: number) {
  const idx = scheduleWeekdays.value.indexOf(d)
  if (idx >= 0) scheduleWeekdays.value.splice(idx, 1)
  else scheduleWeekdays.value.push(d)
  scheduleWeekdays.value.sort((a, b) => a - b)
}

function toggleScheduleTag(t: string) {
  const next = new Set(scheduleTags.value)
  if (next.has(t)) next.delete(t)
  else next.add(t)
  scheduleTags.value = next
}

const warmupTasks = computed(() => store.tasks.filter((t) => t.kind === 'warmup'))
const warmupSchedules = computed(() => store.schedules.filter((s) => s.job_type === 'warmup'))

watch(warmupSchedules, (list) => {
  if (editingScheduleId.value && !list.some((s) => s.id === editingScheduleId.value)) {
    editingScheduleId.value = ''
    editingScheduleName.value = ''
    editingScheduleEnabled.value = true
  }
})

function cancelEditSchedule() {
  editingScheduleId.value = ''
  editingScheduleName.value = ''
  editingScheduleEnabled.value = true
  scheduleName.value = ''
}

function normalizeWarmupPublicChannel(raw: string): string | null {
  const u = extractTelegramUsername(raw, { strictNoTrailingUnderscore: true })
  return u ? `@${u}` : null
}

const warmupChannelAudit = computed(() => {
  const seen = new Set<string>()
  const valid: string[] = []
  let duplicates = 0
  let invalid = 0
  for (const line of channelsText.value.split(/[\n,，;；]+/)) {
    const trimmed = line.trim()
    if (!trimmed) continue
    const norm = normalizeWarmupPublicChannel(trimmed)
    if (!norm) {
      invalid += 1
      continue
    }
    const key = norm.toLowerCase()
    if (seen.has(key)) {
      duplicates += 1
    } else {
      seen.add(key)
      valid.push(norm)
    }
  }
  return { valid, duplicates, invalid }
})

const parsedChannelLinksCount = computed(() => warmupChannelAudit.value.valid.length)

function cleanWarmupChannels() {
  const removed = warmupChannelAudit.value.duplicates + warmupChannelAudit.value.invalid
  channelsText.value = warmupChannelAudit.value.valid.join('\n')
  toast(
    removed > 0
      ? `已规范清洗并保留 ${warmupChannelAudit.value.valid.length} 个公开频道（移除 ${removed} 条重复/私密或无效链接）`
      : '全部公开频道链接均已规范有效',
    removed > 0 ? 'success' : 'info',
  )
}

const selectedWithUsernameCount = computed(() => {
  let count = 0
  for (const a of store.accounts) {
    if (selectedIds.value.has(a.id) && !isAccountUnavailable(a.status) && a.username?.trim()) {
      count++
    }
  }
  return count
})

const WEEKDAY_NAMES = ['', '一', '二', '三', '四', '五', '六', '日']
function formatScheduleWeekdays(wds: unknown): string {
  if (!Array.isArray(wds) || wds.length === 0 || wds.length >= 7) return '每天'
  return `周${wds.map((d) => WEEKDAY_NAMES[Number(d)] || '').filter(Boolean).join('·')}`
}

function loadWarmupFromSchedule(s: ScheduledJob) {
  const p = (s.payload || {}) as Record<string, any>
  const validIds = new Set(store.accounts.map((a) => a.id))
  const normTag = (t: string) => t.trim().replace(/^#+/, '').trim().toLowerCase()
  const allowedClean = store.allowedTags.map((t) => t.trim().replace(/^#+/, '').trim()).filter(Boolean)
  const allowedLowers = new Set(allowedClean.map((t) => t.toLowerCase()))

  // 先重置为干净默认值，防止旧表单残留选中号/毕业规则/互聊配置串味
  selectedIds.value =
    Array.isArray(p.account_ids) && p.account_ids.length > 0
      ? new Set(p.account_ids.filter((id: string) => validIds.has(id)))
      : new Set()
  const rawTags = Array.isArray(p.account_tags)
    ? p.account_tags.map((t: unknown) => String(t ?? '').trim().replace(/^#+/, '').trim()).filter(Boolean)
    : []
  scheduleTags.value = new Set(
    isAccountScoped.value ? rawTags.filter((t) => allowedLowers.has(t.toLowerCase())) : rawTags,
  )
  channelsText.value = Array.isArray(p.channel_links) ? p.channel_links.join('\n') : ''
  channelsPerRun.value = typeof p.channels_per_run === 'number' ? p.channels_per_run : 0
  readMessages.value = typeof p.read_messages === 'boolean' ? p.read_messages : false
  sendReactions.value = typeof p.send_reactions === 'boolean' ? p.send_reactions : false
  reactionProbability.value = typeof p.reaction_probability === 'number' ? p.reaction_probability : 65
  emojisText.value =
    Array.isArray(p.reaction_emojis) && p.reaction_emojis.length > 0
      ? p.reaction_emojis.join(' ')
      : '👍 ❤️ 🔥 👏 🎉'
  browseJoinedGroups.value = typeof p.browse_joined_groups === 'boolean' ? p.browse_joined_groups : false
  saveNoteToSelf.value = typeof p.save_note_to_self === 'boolean' ? p.save_note_to_self : false
  selfNotesText.value =
    Array.isArray(p.self_messages) && p.self_messages.length > 0
      ? p.self_messages.join('\n')
      : '{早安|今日记录|打卡}：整理待办清单\n{学习笔记|备忘}：保持节奏，稳步推进\n{日常记录|状态}：一切正常'
  enableP2pChat.value = typeof p.enable_p2p_chat === 'boolean' ? p.enable_p2p_chat : false
  p2pMessagesText.value =
    Array.isArray(p.p2p_messages) && p.p2p_messages.length > 0
      ? p.p2p_messages.join('\n')
      : '{你好呀|哈喽|嗨}，{最近怎么样|今天忙不忙}？\n{挺好的|还可以|刚忙完}，{你那边呢|最近还好吗}？\n{一切顺利|都挺稳的}，{有空常联系|回聊}！'
  concurrency.value = typeof p.concurrency === 'number' ? p.concurrency : 2
  actionMin.value = typeof p.action_interval_min === 'number' ? p.action_interval_min : 4
  actionMax.value = typeof p.action_interval_max === 'number' ? p.action_interval_max : 12
  accountInterval.value = typeof p.account_interval === 'number' ? p.account_interval : 5
  graduateAfterRuns.value = typeof p.graduate_after_runs === 'number' ? p.graduate_after_runs : 0
  graduateRemoveTag.value = typeof p.graduate_remove_tag === 'string' ? p.graduate_remove_tag : ''
  const nextAddTag = typeof p.graduate_add_tag === 'string' ? p.graduate_add_tag : ''
  if (isAccountScoped.value && allowedClean.length > 0) {
    graduateAddTag.value =
      nextAddTag.trim() && allowedLowers.has(normTag(nextAddTag)) ? nextAddTag : allowedClean[0]
  } else {
    graduateAddTag.value = nextAddTag
  }
  dailyTime.value = s.daily_time || '09:30'
  scheduleJitter.value = typeof p.jitter_minutes === 'number' ? p.jitter_minutes : 0
  scheduleWeekdays.value = Array.isArray(p.weekdays) ? [...p.weekdays] : []
  scheduleName.value = s.name
  editingScheduleId.value = s.id
  editingScheduleName.value = s.name
  editingScheduleEnabled.value = Boolean(s.enabled)
  if (graduateAfterRuns.value > 0) showGraduateBox.value = true
  toast(`已载入养号计划「${s.name}」进入编辑模式，修改后可原位更新或另存为新计划`, 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

/** 若有账号被删除，同步清理常规养号与定向帖子氛围组中的已选账号集合。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    const valid = new Set(accs.map((a) => a.id))
    if (selectedIds.value.size > 0) {
      const next = new Set(Array.from(selectedIds.value).filter((id) => valid.has(id)))
      if (next.size !== selectedIds.value.size) selectedIds.value = next
    }
    if (engageSelectedIds.value.size > 0) {
      const next = new Set(Array.from(engageSelectedIds.value).filter((id) => valid.has(id)))
      if (next.size !== engageSelectedIds.value.size) engageSelectedIds.value = next
    }
  },
)

function toggleAccount(id: string) {
  const next = new Set(selectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedIds.value = next
}

function buildPayload() {
  const account_ids = Array.from(selectedIds.value)
  const channel_links = channelsText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  const reaction_emojis = sendReactions.value
    ? emojisText.value
        .split(/[\s,，]+/)
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  const self_messages = saveNoteToSelf.value
    ? selfNotesText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  const p2p_messages = enableP2pChat.value
    ? p2pMessagesText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  const minIv = Math.max(1, Math.min(300, Math.floor(Number(actionMin.value) || 4)))
  const maxIv = Math.max(minIv, Math.min(600, Math.floor(Number(actionMax.value) || 12)))
  const rawAccIv = Number(accountInterval.value)
  const safeAccIv = Number.isFinite(rawAccIv) ? Math.max(0, Math.min(600, Math.floor(rawAccIv))) : 5
  const safeGradRuns = Math.max(0, Math.min(365, Math.floor(Number(graduateAfterRuns.value) || 0)))
  const safeProb = sendReactions.value
    ? Math.max(0, Math.min(100, Math.floor(Number(reactionProbability.value) || 0)))
    : 0
  return {
    account_ids,
    channel_links,
    channels_per_run: Math.max(0, Math.min(50, Math.floor(Number(channelsPerRun.value) || 0))),
    read_messages: readMessages.value,
    send_reactions: sendReactions.value,
    reaction_probability: safeProb,
    reaction_emojis: sendReactions.value
      ? reaction_emojis.length > 0
        ? reaction_emojis
        : ['👍', '❤️', '🔥']
      : [],
    browse_joined_groups: browseJoinedGroups.value,
    save_note_to_self: saveNoteToSelf.value,
    self_messages,
    enable_p2p_chat: enableP2pChat.value,
    p2p_messages,
    concurrency: Math.max(1, Math.min(5, Math.floor(Number(concurrency.value) || 1))),
    action_interval_min: minIv,
    action_interval_max: maxIv,
    account_interval: safeAccIv,
    graduate_after_runs: safeGradRuns,
    graduate_remove_tag: safeGradRuns > 0 ? graduateRemoveTag.value.trim() : '',
    graduate_add_tag: safeGradRuns > 0 ? graduateAddTag.value.trim() : '',
  }
}

let isUnmounted = false
const activeReaders = new Set<FileReader>()

onBeforeUnmount(() => {
  isUnmounted = true
  for (const r of activeReaders) {
    try {
      r.abort()
    } catch {
      /* ignore */
    }
  }
  activeReaders.clear()
})

function onLoadChannelsFile(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (!f || launching.value || savingSchedule.value) return
  if (f.size > 1024 * 1024) {
    return toast('频道列表文件不能超过 1 MB', 'error')
  }
  const reader = new FileReader()
  activeReaders.add(reader)
  reader.onload = () => {
    activeReaders.delete(reader)
    if (isUnmounted) return
    const content = typeof reader.result === 'string' ? reader.result : ''
    channelsText.value = channelsText.value.trim()
      ? `${channelsText.value.trim()}\n${content}`
      : content
    toast(`已载入频道列表文件 ${f.name}`, 'info')
  }
  reader.onerror = () => {
    activeReaders.delete(reader)
    if (!isUnmounted) toast(`读取频道列表文件「${f.name}」失败，请确认文件可读`, 'error')
  }
  reader.onabort = () => {
    activeReaders.delete(reader)
  }
  reader.readAsText(f)
}

function validateWarmupIntervals(): string | null {
  const rawMinVal = actionMin.value as number | string
  if (rawMinVal === '' || rawMinVal === null || rawMinVal === undefined) {
    return '请填写单步动作最小间隔（1–300 秒）'
  }
  const rawMin = Number(rawMinVal)
  if (!Number.isFinite(rawMin) || rawMin < 1 || rawMin > 300) {
    return '单步动作最小间隔需在 1–300 秒之间'
  }
  const rawMaxVal = actionMax.value as number | string
  if (rawMaxVal === '' || rawMaxVal === null || rawMaxVal === undefined) {
    return '请填写单步动作最大间隔（1–600 秒）'
  }
  const rawMax = Number(rawMaxVal)
  if (!Number.isFinite(rawMax) || rawMax < 1 || rawMax > 600) {
    return '单步动作最大间隔需在 1–600 秒之间'
  }
  if (Math.floor(rawMax) < Math.floor(rawMin)) {
    return '单步动作最大间隔不能小于最小间隔'
  }
  const rawAccVal = accountInterval.value as number | string
  if (rawAccVal === '' || rawAccVal === null || rawAccVal === undefined) {
    return '请填写切换账号等待时间（0–600 秒）'
  }
  const rawAcc = Number(rawAccVal)
  if (!Number.isFinite(rawAcc) || rawAcc < 0 || rawAcc > 600) {
    return '切换账号等待时间需在 0–600 秒之间'
  }
  if (sendReactions.value) {
    const rawProbVal = reactionProbability.value as number | string
    if (rawProbVal === '' || rawProbVal === null || rawProbVal === undefined) {
      return '开启表情点赞时请填写点赞概率（0–100%）'
    }
    const rawProb = Number(rawProbVal)
    if (!Number.isFinite(rawProb) || rawProb < 0 || rawProb > 100) {
      return '表情点赞概率需在 0–100% 之间'
    }
  }
  return null
}

async function startNow() {
  if (launching.value) return
  const ivErr = validateWarmupIntervals()
  if (ivErr) return toast(ivErr, 'error')
  const payload = buildPayload()
  if (payload.account_ids.length === 0) return toast('请至少勾选一个需要养号的账号', 'error')
  const hasChannelAction =
    payload.channel_links.length > 0 &&
    (payload.read_messages || (payload.send_reactions && payload.reaction_probability > 0))
  if (
    !hasChannelAction &&
    !payload.save_note_to_self &&
    !payload.browse_joined_groups &&
    !payload.enable_p2p_chat
  ) {
    return toast(
      payload.send_reactions && payload.reaction_probability === 0 && !payload.read_messages
        ? '仅开启公开频道表情点赞时，点赞概率必须大于 0%'
        : '请至少启用一项有效的养号动作（公开频道阅读/点赞、浏览已加群、收藏夹备忘或池内互聊）',
      'error',
    )
  }
  const gradErr = validateScopedGraduation(payload)
  if (gradErr) return toast(gradErr, 'error')
  launching.value = true
  try {
    const task = await api.startWarmup(payload)
    if (isUnmounted) return
    toast(`已启动自动养号任务（${payload.account_ids.length} 个账号 · 并发 ${payload.concurrency}）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动养号失败', 'error')
  } finally {
    if (!isUnmounted) launching.value = false
  }
}

async function saveDailySchedule(asNew = false) {
  if (savingSchedule.value) return
  if (!dailyTime.value.trim()) return toast('请选择每日触发时间', 'error')
  const ivErr = validateWarmupIntervals()
  if (ivErr) return toast(ivErr, 'error')
  const base = buildPayload()
  const account_tags = Array.from(scheduleTags.value)
  if (base.account_ids.length === 0 && account_tags.length === 0) {
    return toast('请先勾选定时养号账号，或绑定动态账号分组标签', 'error')
  }
  const hasChannelAction =
    base.channel_links.length > 0 &&
    (base.read_messages || (base.send_reactions && base.reaction_probability > 0))
  if (
    !hasChannelAction &&
    !base.save_note_to_self &&
    !base.browse_joined_groups &&
    !base.enable_p2p_chat
  ) {
    return toast(
      base.send_reactions && base.reaction_probability === 0 && !base.read_messages
        ? '仅开启公开频道表情点赞时，点赞概率必须大于 0%'
        : '请至少启用一项有效的养号动作（公开频道阅读/点赞、浏览已加群、收藏夹备忘或池内互聊）',
      'error',
    )
  }
  const gradErr = validateScopedGraduation(base)
  if (gradErr) return toast(gradErr, 'error')
  const payload = {
    ...base,
    account_ids: account_tags.length > 0 ? [] : base.account_ids,
    account_tags,
    jitter_minutes: Math.max(0, Math.min(180, Math.floor(Number(scheduleJitter.value) || 0))),
    weekdays: [...scheduleWeekdays.value],
  }
  const isUpdating = Boolean(editingScheduleId.value && !asNew)
  savingSchedule.value = true
  try {
    const scopeLabel =
      account_tags.length > 0 ? `标签 #${account_tags.join(',')}` : `${base.account_ids.length}号`
    await api.saveSchedule({
      id: isUpdating ? editingScheduleId.value : undefined,
      name: scheduleName.value.trim() || `每日养号 ${dailyTime.value} (${scopeLabel})`,
      job_type: 'warmup',
      schedule_kind: 'daily',
      daily_time: dailyTime.value,
      enabled: isUpdating ? editingScheduleEnabled.value : true,
      payload,
    })
    if (isUnmounted) return
    editingScheduleId.value = ''
    editingScheduleName.value = ''
    editingScheduleEnabled.value = true
    scheduleName.value = ''
    await refreshSchedules()
    if (isUnmounted) return
    toast(
      isUpdating
        ? `已更新每日 ${dailyTime.value} 自动养号定时计划`
        : `已保存每日 ${dailyTime.value} 自动养号定时计划`,
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存定时计划失败', 'error')
  } finally {
    if (!isUnmounted) savingSchedule.value = false
  }
}

const schedBusyId = ref('')
const taskActionBusyId = ref('')

async function toggleSchedule(s: ScheduledJob) {
  if (schedBusyId.value) return
  schedBusyId.value = s.id
  try {
    await api.toggleSchedule(s.id, !s.enabled)
    if (isUnmounted) return
    await refreshSchedules()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换定时计划失败', 'error')
  } finally {
    if (!isUnmounted) schedBusyId.value = ''
  }
}

async function runScheduleNow(s: ScheduledJob) {
  if (schedBusyId.value) return
  schedBusyId.value = s.id
  try {
    const res = await api.runScheduleNow(s.id)
    if (isUnmounted) return
    toast(res.message || '已触发执行', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '触发定时计划失败', 'error')
  } finally {
    if (!isUnmounted) schedBusyId.value = ''
  }
}

async function deleteSchedule(s: ScheduledJob) {
  if (schedBusyId.value) return
  schedBusyId.value = s.id
  try {
    const ok = await askConfirm({
      title: `删除养号计划「${s.name}」`,
      message: '删除后该每日自动养号计划将不再触发。确认删除？',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteSchedule(s.id)
    if (isUnmounted) return
    if (editingScheduleId.value === s.id) {
      cancelEditSchedule()
    }
    await refreshSchedules()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除养号计划失败', 'error')
  } finally {
    if (!isUnmounted) schedBusyId.value = ''
  }
}

async function stopWarmupTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    await api.stopTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止养号任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function resumeWarmupTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    await api.resumeTask(id)
    if (!isUnmounted) toast('任务已恢复执行（已处理项自动跳过）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复养号任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function cloneWarmupTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.cloneTask(id)
    if (isUnmounted) return
    toast('已复用该任务参数并启动新任务', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '克隆任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function retryFailedWarmupTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    const t = await api.retryFailedTask(id)
    if (isUnmounted) return
    toast('已启动仅重跑失败项任务', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重跑失败项失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function deleteWarmupTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    const ok = await askConfirm({
      title: '删除养号任务记录',
      message: '确定删除此养号任务记录？已完成的互动操作不受影响。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除养号任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- 顶部分段切换：常规养号与互聊 vs 定向帖子氛围组 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-5 py-3.5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">自动养号保活与定向帖子氛围组</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          日常养号支持浏览已读、P2P 互聊与每日定时计划；切换至「定向帖子氛围组」可针对指定频道帖协同增浏览量、表情点赞、投票与讨论区热评。
        </p>
      </div>
      <div class="segmented">
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'warmup' }"
          @click="activeTab = 'warmup'"
        >
          <Flame class="mr-1 inline h-3.5 w-3.5" />
          常规养号与互聊
        </button>
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'engage' }"
          @click="activeTab = 'engage'"
        >
          <Megaphone class="mr-1 inline h-3.5 w-3.5" />
          定向帖子氛围组
          <span v-if="engageTasks.length > 0" class="badge badge-blue ml-1.5 tabular-nums">{{ engageTasks.length }}</span>
        </button>
      </div>
    </div>

    <template v-if="activeTab === 'warmup'">
    <!-- 新号渐进式自动孵化与满天转正流水线横幅（当池内存在 #孵化中 账号或启用了自动孵化时展示） -->
    <div
      v-if="nurturePipeline.total > 0 || store.settings?.auto_nurture_enabled"
      class="card flex flex-wrap items-center justify-between gap-3 border-emerald-400/35 bg-emerald-500/[0.05] px-5 py-3 text-xs"
    >
      <div class="flex flex-wrap items-center gap-2">
        <Sparkles class="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
        <span class="font-semibold text-[var(--ink)]">
          新号渐进孵化流水线（#{{ nurtureTag }} 共 {{ nurturePipeline.total }} 号）
        </span>
        <span class="badge badge-gray tabular-nums" title="导入 0–2 天：仅做静默阅读与收藏夹保活，零点赞防新号风控">
          0–2d 静默期 {{ nurturePipeline.silentCount }}
        </span>
        <span class="badge badge-blue tabular-nums" :title="`导入 3–${Math.max(3, nurtureGraduateDays - 1)} 天：轻度频道阅读 + 低概率正向点赞`">
          成长期 {{ nurturePipeline.lightCount }}
        </span>
        <span
          class="badge tabular-nums"
          :class="nurturePipeline.readyCount > 0 ? 'badge-amber' : 'badge-green'"
          :title="`已满 ${nurtureGraduateDays} 天：校验存活与无双向限制后自动移除 #${nurtureTag}${nurtureGraduateTag ? ` 并晋升为 #${nurtureGraduateTag}` : ''}`"
        >
          满 {{ nurtureGraduateDays }}d 待转正 {{ nurturePipeline.readyCount }}
        </span>
        <span class="text-[11px] text-[var(--muted)]">
          · {{ store.settings?.auto_nurture_enabled ? `每日 ${store.settings?.auto_nurture_daily_time || '10:30'} 自动巡检养号` : '可在系统设置开启每日自动孵化' }}
        </span>
      </div>
      <div class="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="btn btn-xs"
          title="直达审计日志并按「养号孵化流水」检索历史转正与保活记录"
          @click="jumpToNurtureLogs"
        >
          养号/孵化流水
        </button>
        <button
          v-if="nurturePipeline.healthyIds.length > 0"
          type="button"
          class="btn btn-xs"
          @click="selectNurtureAccountsOnly"
        >
          仅勾选孵化中账号 ({{ nurturePipeline.healthyIds.length }})
        </button>
        <button
          type="button"
          class="btn btn-primary btn-xs"
          :disabled="runningNurtureCheck"
          @click="runNurtureGraduationNow"
        >
          <CheckCircle2 class="h-3.5 w-3.5" />
          {{ runningNurtureCheck ? '验收中…' : '立即验收转正' }}
        </button>
      </div>
    </div>

    <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
      <!-- 左 7 列：养号动作与账号选择 -->
      <div class="card space-y-4 p-5 xl:col-span-7">
        <div class="flex items-start justify-between gap-2">
          <div class="flex items-start gap-2.5">
            <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Flame class="h-4.5 w-4.5" />
            </div>
            <div>
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">自动化养号 / 账号保活配置</h3>
              <p class="mt-0.5 text-xs text-[var(--muted)]">
                通过模拟自然人类浏览公开频道、标记已读、随机正向 Emoji 点赞与收藏夹备忘，温和提升新号/协议号活跃度与健康分。
              </p>
            </div>
          </div>
        </div>

        <div class="space-y-2">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              养号目标账号（已选 {{ selectedIds.size }} / {{ store.accounts.length }}）
            </label>
            <div class="flex flex-wrap items-center gap-2">
              <button
                v-if="neverWarmedHealthyIds.length > 0"
                type="button"
                class="text-xs font-medium text-amber-700 hover:underline dark:text-amber-300"
                title="一键仅勾选当前筛选范围内累计养号 0 次的健康新号"
                @click="selectWarmupCohort('never')"
              >
                仅选未养号 ({{ neverWarmedHealthyIds.length }})
              </button>
              <button
                v-if="lowWarmupHealthyIds.length > 0 && lowWarmupHealthyIds.length !== neverWarmedHealthyIds.length"
                type="button"
                class="text-xs text-indigo-600 hover:underline dark:text-indigo-400"
                title="一键仅勾选当前筛选范围内累计养号少于 3 次的薄弱健康账号"
                @click="selectWarmupCohort('low')"
              >
                养号&lt;3次 ({{ lowWarmupHealthyIds.length }})
              </button>
              <button
                type="button"
                class="text-xs text-[var(--accent)] hover:underline"
                @click="selectedIds = new Set(filteredWarmupAccounts.filter((a) => !isAccountUnavailable(a.status)).map((a) => a.id))"
              >
                全选可用
              </button>
              <button
                v-if="selectedIds.size > 0"
                type="button"
                class="text-xs text-[var(--muted)] hover:underline"
                @click="selectedIds = new Set()"
              >
                清空
              </button>
            </div>
          </div>
          <AccountTagQuickSelect
            v-model:search="warmupAccountSearch"
            show-search
            @select-ids="(ids) => (selectedIds = new Set(ids))"
          />
          <div class="flex max-h-36 flex-wrap gap-1.5 overflow-y-auto rounded-[6px] bg-[var(--surface-alt)] p-2.5">
            <span v-if="store.accounts.length === 0" class="text-xs text-[var(--muted)]">
              暂无可用账号，请先前往「账号管理」导入协议号
            </span>
            <span v-else-if="filteredWarmupAccounts.length === 0" class="text-xs text-[var(--muted)]">
              未找到匹配「{{ warmupAccountSearch }}」的账号
            </span>
            <button
              v-for="a in filteredWarmupAccounts"
              :key="a.id"
              type="button"
              class="btn btn-xs"
              :class="[
                selectedIds.has(a.id)
                  ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                  : '!bg-[var(--surface)]',
                isAccountUnavailable(a.status) ? 'opacity-50' : '',
              ]"
              :title="`状态：${a.status} · 累计养号 ${a.warmup_runs || 0} 次${a.restriction_status ? ` · 受限：${a.restriction_status}` : ''}`"
              @click="toggleAccount(a.id)"
            >
              <span>{{ accountLabel(a) }}</span>
              <span
                class="ml-1 rounded px-1 py-0 text-[10px] tabular-nums"
                :class="
                  selectedIds.has(a.id)
                    ? 'bg-white/20 text-inherit'
                    : (a.warmup_runs || 0) === 0
                      ? 'bg-amber-500/15 text-amber-700 dark:text-amber-300'
                      : 'bg-[var(--surface-alt)] text-[var(--muted)]'
                "
              >
                ×{{ a.warmup_runs || 0 }}
              </span>
            </button>
          </div>
        </div>

        <div>
          <div class="mb-1.5 flex flex-wrap items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              浏览互动的公开频道 / 群组列表（每行一个，支持 @username 或 https://t.me/xxx，每次随机打乱顺序）
            </label>
            <div class="flex flex-wrap items-center gap-1.5">
              <span class="badge badge-blue tabular-nums">有效 {{ parsedChannelLinksCount }} 个</span>
              <span v-if="warmupChannelAudit.duplicates > 0" class="badge badge-gray tabular-nums">
                重复 {{ warmupChannelAudit.duplicates }}
              </span>
              <span
                v-if="warmupChannelAudit.invalid > 0"
                class="badge badge-amber tabular-nums"
                title="养号仅支持公开 @username / t.me/username 频道，私密邀请码 (+) 或非公开链接将被跳过"
              >
                无效/私密 {{ warmupChannelAudit.invalid }}
              </span>
              <button
                v-if="warmupChannelAudit.duplicates > 0 || warmupChannelAudit.invalid > 0"
                type="button"
                class="btn btn-xs text-[var(--accent)]"
                @click="cleanWarmupChannels"
              >
                一键清洗去重
              </button>
              <label class="btn btn-xs cursor-pointer" title="从本地 TXT 或 CSV 文件载入公开频道链接">
                <Upload class="h-3 w-3" />
                载入 TXT/CSV
                <input type="file" accept=".txt,.csv,text/plain,text/csv" class="hidden" @change="onLoadChannelsFile" />
              </label>
            </div>
          </div>
          <textarea
            v-model="channelsText"
            rows="3"
            class="textarea mono text-xs"
            placeholder="@telegram&#10;@durov&#10;https://t.me/tginfoen"
          ></textarea>
        </div>

        <div class="surface-muted space-y-3 p-4 text-xs">
          <div class="flex flex-wrap items-center gap-x-4 gap-y-2 text-[var(--ink)]">
            <label class="flex cursor-pointer items-center gap-1.5 font-medium">
              <input v-model="readMessages" type="checkbox" />
              <span>浏览公开频道并标已读</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5 font-medium">
              <input v-model="sendReactions" type="checkbox" />
              <span>概率发送正向 Emoji 点赞</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5 font-medium">
              <input v-model="browseJoinedGroups" type="checkbox" />
              <span>浏览自身已加群(1–3群)</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5 font-medium">
              <input v-model="saveNoteToSelf" type="checkbox" />
              <span>收藏夹日常备忘</span>
            </label>
            <label
              class="flex cursor-pointer items-center gap-1.5 font-medium text-[var(--accent)]"
              title="勾选的养号账号需至少有 2 个设置了公开 @username，自动随机两两配对带打字态互发问候并互相已读回复"
            >
              <input v-model="enableP2pChat" type="checkbox" />
              <span>池内账号互聊养号 (P2P)</span>
            </label>
          </div>

          <div class="flex flex-wrap items-center gap-x-5 gap-y-2.5">
            <label class="flex items-center gap-1.5 whitespace-nowrap text-[var(--muted)]">
              <span>每次抽样频道数</span>
              <input
                v-model.number="channelsPerRun"
                type="number"
                min="0"
                max="50"
                class="input !w-16 !bg-[var(--surface)] !py-1 tabular-nums text-xs"
                title="0 表示浏览全部配置频道；填 2 或 3 表示每次每号随机抽样不同子集"
              />
              <span class="text-[11px]">(0=全部)</span>
            </label>
            <label v-if="sendReactions" class="flex items-center gap-1.5 whitespace-nowrap text-[var(--muted)]">
              <span>点赞概率</span>
              <input
                v-model.number="reactionProbability"
                type="number"
                min="0"
                max="100"
                class="input !w-16 !bg-[var(--surface)] !py-1 tabular-nums text-xs"
              />
              <span>%</span>
            </label>
            <label class="flex items-center gap-1.5 whitespace-nowrap text-[var(--muted)]">
              <span>并发数</span>
              <AppSelect
                v-model="concurrency"
                :options="[
                  { value: 1, label: '1' },
                  { value: 2, label: '2' },
                  { value: 3, label: '3' },
                  { value: 5, label: '5' },
                ]"
                size="xs"
                surface="card"
                fit
                tabular
                :menu-min-width="88"
              />
            </label>
          </div>

          <div v-if="sendReactions" class="grid grid-cols-1 gap-2 sm:grid-cols-12 sm:items-center">
            <label class="text-[var(--muted)] sm:col-span-3">Emoji 候选池</label>
            <input v-model="emojisText" class="input !bg-[var(--surface)] sm:col-span-9" placeholder="👍 ❤️ 🔥 👏 🎉" />
          </div>

          <div v-if="enableP2pChat" class="space-y-1.5">
            <div
              v-if="selectedIds.size > 0 && selectedWithUsernameCount < 2"
              class="flex items-center gap-1.5 rounded bg-amber-50/90 px-2.5 py-1.5 text-[11px] text-amber-800 dark:bg-amber-500/15 dark:text-amber-200"
            >
              <AlertTriangle class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
              <span>
                当前已选账号中仅 {{ selectedWithUsernameCount }} 个健康号设置了公开 @username，P2P 互聊需要至少 2 个具备 @username 的健康号才会自动两两配对。
              </span>
            </div>
            <label class="block text-[var(--muted)]">
              池内互聊日常短句池（每行一条，支持 Spintax；配对账号自动带正在输入态往返互聊）
            </label>
            <textarea v-model="p2pMessagesText" rows="2" class="textarea !bg-[var(--surface)] text-xs"></textarea>
          </div>

          <div v-if="saveNoteToSelf">
            <label class="mb-1 block text-[var(--muted)]">收藏夹日常备忘文案池（每行一条，支持 Spintax）</label>
            <textarea v-model="selfNotesText" rows="2" class="textarea !bg-[var(--surface)] text-xs"></textarea>
          </div>
        </div>

        <!-- 新号自动毕业晋升（默认折叠，开启次数 > 0 时自动展开显示徽标） -->
        <div class="surface-muted rounded-[8px] text-xs">
          <button
            type="button"
            class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-left"
            @click="showGraduateBox = !showGraduateBox"
          >
            <div class="flex flex-wrap items-center gap-2">
              <span class="font-semibold text-[var(--ink)]">新号自动毕业晋升（可选）</span>
              <span
                class="badge !py-0 !text-[10px]"
                :class="graduateAfterRuns > 0 ? 'badge-green' : 'badge-gray'"
              >
                {{
                  graduateAfterRuns > 0
                    ? `满 ${graduateAfterRuns} 次自动流转标签`
                    : '未启用'
                }}
              </span>
            </div>
            <ChevronDown
              class="h-3.5 w-3.5 shrink-0 text-[var(--muted)] transition-transform"
              :class="showGraduateBox || graduateAfterRuns > 0 ? '' : '-rotate-90'"
            />
          </button>
          <div
            v-if="showGraduateBox || graduateAfterRuns > 0"
            class="space-y-2.5 border-t border-[var(--line-subtle)] p-3.5"
          >
            <p class="text-[11px] text-[var(--muted)]">
              累计养号成功满指定次数后自动流转账号标签，配合每日定时养号实现无人值守孵化。
            </p>
          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                满几次成功自动毕业（0=关闭）
              </label>
              <input
                v-model.number="graduateAfterRuns"
                type="number"
                min="0"
                max="365"
                class="input !bg-[var(--surface)] tabular-nums text-xs"
                placeholder="0"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                毕业时移除旧标签
              </label>
              <input
                v-model="graduateRemoveTag"
                :disabled="graduateAfterRuns <= 0"
                class="input !bg-[var(--surface)] text-xs"
                placeholder="如：新号"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                毕业时晋升新标签
              </label>
              <input
                v-model="graduateAddTag"
                :disabled="graduateAfterRuns <= 0"
                class="input !bg-[var(--surface)] text-xs"
                :placeholder="isAccountScoped ? '请选择下方授权标签' : '如：群发主力'"
              />
            </div>
          </div>
          <div
            v-if="isAccountScoped && graduateAfterRuns > 0 && store.allowedTags.length > 0"
            class="flex flex-wrap items-center gap-1.5 text-[11px] text-[var(--muted)]"
          >
            <span>当前分组隔离角色晋升标签仅限授权范围：</span>
            <button
              v-for="tg in store.allowedTags"
              :key="tg"
              type="button"
              class="btn btn-xs"
              :class="
                graduateAddTag.trim().replace(/^#+/, '').trim().toLowerCase() === tg.toLowerCase()
                  ? '!bg-[var(--accent)] !text-[var(--accent-ink)]'
                  : '!bg-[var(--surface)]'
              "
              @click="graduateAddTag = tg"
            >
              #{{ tg }}
            </button>
          </div>
          </div>
        </div>

        <div class="grid grid-cols-3 gap-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单频道间隔下限(秒)</label>
            <input v-model.number="actionMin" type="number" min="1" max="300" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单频道间隔上限(秒)</label>
            <input v-model.number="actionMax" type="number" min="1" max="600" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">切换账号等待(秒)</label>
            <input v-model.number="accountInterval" type="number" min="0" max="600" class="input tabular-nums" />
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-end gap-2 border-t border-[var(--line-subtle)] pt-3">
          <button
            type="button"
            class="btn btn-primary"
            :disabled="launching || selectedIds.size === 0"
            @click="startNow"
          >
            <Play class="h-3.5 w-3.5" />
            {{ launching ? '正在启动…' : `立即开始养号 (${selectedIds.size} 号)` }}
          </button>
        </div>
      </div>

      <!-- 右 5 列：每日定时养号计划 -->
      <div class="card space-y-4 p-5 xl:col-span-5">
        <div class="flex items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <CalendarClock class="h-4 w-4" />
          </div>
          <div>
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">每日无人值守定时养号</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              将左侧当前勾选的账号与养号动作保存为每日定时任务，服务端按时自动触发（关闭浏览器也照常执行）。
            </p>
          </div>
        </div>

        <div class="surface-muted space-y-2.5 p-3.5 text-xs">
          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-12">
            <div class="sm:col-span-5">
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">计划名称（选填）</label>
              <input v-model="scheduleName" class="input !bg-[var(--surface)] text-xs" placeholder="如：新号池早间养号" />
            </div>
            <div class="sm:col-span-4">
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">每日触发时间</label>
              <input v-model="dailyTime" type="time" class="input !bg-[var(--surface)] text-xs tabular-nums" />
            </div>
            <div class="sm:col-span-3">
              <label
                class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]"
                title="每日在设定时刻前后随机偏移 ±N 分钟执行，消除整点上线机械特征"
              >
                抖动(±分)
              </label>
              <input v-model.number="scheduleJitter" type="number" min="0" max="180" class="input !bg-[var(--surface)] text-xs tabular-nums" />
            </div>
          </div>

          <div class="space-y-1.5">
            <div class="text-[11px] text-[var(--muted)]">星期（不选 = 每天）：</div>
            <div class="flex flex-wrap items-center gap-1.5">
              <button
                v-for="w in WEEKDAY_OPTS"
                :key="w.d"
                type="button"
                class="btn btn-xs !px-2.5"
                :class="
                  scheduleWeekdays.includes(w.d)
                    ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                    : '!bg-[var(--surface)]'
                "
                @click="toggleScheduleWeekday(w.d)"
              >
                {{ w.l }}
              </button>
            </div>
          </div>

          <div v-if="availableAccountTags.length > 0" class="space-y-1">
            <div class="text-[11px] text-[var(--muted)]">
              动态绑定账号标签（勾选后每日自动拉取该标签下全部健康号，新号打标即纳管）：
            </div>
            <div class="flex flex-wrap gap-1">
              <button
                v-for="tg in availableAccountTags"
                :key="tg"
                type="button"
                class="btn btn-xs"
                :class="
                  scheduleTags.has(tg)
                    ? '!bg-[var(--accent)] !text-[var(--accent-ink)]'
                    : '!bg-[var(--surface)]'
                "
                @click="toggleScheduleTag(tg)"
              >
                #{{ tg }}
              </button>
            </div>
          </div>

          <div
            v-if="editingScheduleId"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/50 px-2.5 py-1.5 text-[11px] text-[var(--accent)]"
          >
            <span class="truncate font-medium">正在编辑计划「{{ editingScheduleName }}」</span>
            <button
              type="button"
              class="inline-flex cursor-pointer items-center gap-0.5 text-[11px] hover:underline"
              @click="cancelEditSchedule"
            >
              <X class="h-3 w-3" />
              取消编辑
            </button>
          </div>

          <div class="flex flex-wrap items-center justify-end gap-1.5">
            <button
              v-if="editingScheduleId"
              type="button"
              class="btn btn-xs"
              :disabled="savingSchedule || (selectedIds.size === 0 && scheduleTags.size === 0)"
              @click="saveDailySchedule(true)"
            >
              另存为新计划
            </button>
            <button
              type="button"
              class="btn btn-accent btn-xs"
              :disabled="savingSchedule || (selectedIds.size === 0 && scheduleTags.size === 0)"
              @click="saveDailySchedule(false)"
            >
              <CalendarClock class="h-3.5 w-3.5" />
              {{
                savingSchedule
                  ? '保存中…'
                  : editingScheduleId
                    ? '更新当前计划'
                    : '保存为每日养号计划'
              }}
            </button>
          </div>
        </div>

        <div class="space-y-2">
          <div class="text-xs font-semibold text-[var(--ink)]">
            已配置定时养号计划 ({{ warmupSchedules.length }})
          </div>
          <div
            v-if="warmupSchedules.length === 0"
            class="rounded-[6px] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
          >
            暂无定时养号计划
          </div>
          <div
            v-for="s in warmupSchedules"
            :key="s.id"
            class="rounded-[6px] bg-[var(--surface-alt)] p-3 text-xs transition-shadow"
            :class="editingScheduleId === s.id ? 'ring-1 ring-[var(--accent)]' : ''"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="truncate font-semibold text-[var(--ink)]">{{ s.name }}</span>
                  <span
                    v-for="tg in (Array.isArray(s.payload?.account_tags) ? s.payload.account_tags : []).slice(0, 3)"
                    :key="tg"
                    class="badge badge-blue !py-0 !text-[10px]"
                  >
                    #{{ tg }}
                  </span>
                </div>
                <div class="mt-0.5 tabular-nums text-[11px] text-[var(--muted)]">
                  {{ formatScheduleWeekdays(s.payload?.weekdays) }} {{ s.daily_time
                  }}<template v-if="Number(s.payload?.jitter_minutes) > 0"> (±{{ s.payload.jitter_minutes }}分)</template>
                  · {{ s.next_run_at ? `下次 ${s.next_run_at}` : s.last_run_at ? `上次 ${s.last_run_at}` : '尚未触发' }}
                </div>
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button
                  type="button"
                  class="btn btn-xs"
                  title="将该计划的养号参数载入左侧表单以便复用或查看"
                  @click="loadWarmupFromSchedule(s)"
                >
                  <Pencil class="h-3 w-3" />
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="schedBusyId === s.id"
                  :class="s.enabled ? '!bg-[#dcf2e7] !text-[#0a6b48] dark:!bg-emerald-500/20 dark:!text-emerald-300' : ''"
                  @click="toggleSchedule(s)"
                >
                  <Power class="h-3 w-3" />
                </button>
                <button type="button" class="btn btn-xs" :disabled="schedBusyId === s.id" title="立即执行一次" @click="runScheduleNow(s)">
                  <Play class="h-3 w-3" />
                </button>
                <button type="button" class="btn btn-danger btn-xs" :disabled="schedBusyId === s.id" @click="deleteSchedule(s)">
                  <Trash2 class="h-3 w-3" />
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- 养号任务表 -->
    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          养号执行记录 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ warmupTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>进度（成功 / 失败）</th>
              <th>摘要</th>
              <th class="w-52 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="warmupTasks.length === 0">
              <td colspan="5" class="py-8 text-center text-xs text-[var(--muted)]">暂无养号执行记录</td>
            </tr>
            <tr v-for="t in warmupTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-600 dark:text-rose-400">{{ t.failed }}</span>
                <span class="text-[var(--muted)]"> / 共 {{ t.total }}</span>
              </td>
              <td class="text-xs text-[var(--muted)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="text-right">
                <div class="inline-flex flex-wrap items-center justify-end gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    class="btn btn-xs"
                    :disabled="taskActionBusyId === t.id"
                    title="复用该养号参数再跑一轮"
                    @click="cloneWarmupTask(t.id)"
                  >
                    <Copy class="h-3 w-3" />
                    克隆
                  </button>
                  <button
                    v-if="canRetryFailedTask(t)"
                    class="btn btn-xs"
                    :disabled="taskActionBusyId === t.id"
                    title="仅重跑明确失败的账号"
                    @click="retryFailedWarmupTask(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    重跑失败
                  </button>
                  <button
                    v-if="isTaskRunning(t.status)"
                    class="btn btn-danger btn-xs"
                    :disabled="taskActionBusyId === t.id"
                    @click="stopWarmupTask(t.id)"
                  >
                    <Square class="h-3 w-3" />
                    停止
                  </button>
                  <button
                    v-else-if="canResumeTask(t)"
                    class="btn btn-primary btn-xs"
                    :disabled="taskActionBusyId === t.id"
                    @click="resumeWarmupTask(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    恢复
                  </button>
                  <button
                    v-if="!isTaskRunning(t.status)"
                    class="btn btn-ghost btn-xs"
                    :disabled="taskActionBusyId === t.id"
                    @click="deleteWarmupTask(t.id)"
                  >
                    删除
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
    </template>

    <!-- Tab 2: 定向频道帖子氛围组 (PostEngage) -->
    <template v-else>
      <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
        <!-- 左 5 列：互动号池 -->
        <div class="card space-y-3 p-5 xl:col-span-5">
          <div class="flex items-center justify-between gap-2">
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
              氛围组互动号池 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">（已选 {{ engageSelectedIds.size }} / {{ store.accounts.length }}）</span>
            </h3>
            <div class="flex gap-2 text-xs">
              <button
                type="button"
                class="text-[var(--accent)] hover:underline"
                @click="engageSelectedIds = new Set(filteredEngageAccounts.filter((a) => !isAccountUnavailable(a.status)).map((a) => a.id))"
              >
                全选健康号
              </button>
              <button
                v-if="engageSelectedIds.size > 0"
                type="button"
                class="text-[var(--muted)] hover:underline"
                @click="engageSelectedIds = new Set()"
              >
                清空
              </button>
            </div>
          </div>
          <AccountTagQuickSelect
            v-model:search="engageAccountSearch"
            show-search
            @select-ids="(ids) => (engageSelectedIds = new Set(ids))"
          />
          <div class="flex max-h-72 flex-wrap gap-1.5 overflow-y-auto rounded-[6px] bg-[var(--surface-alt)] p-2.5">
            <span v-if="store.accounts.length === 0" class="text-xs text-[var(--muted)]">
              暂无可用账号，请先前往「账号管理」导入协议号
            </span>
            <span v-else-if="filteredEngageAccounts.length === 0" class="text-xs text-[var(--muted)]">
              未找到匹配「{{ engageAccountSearch }}」的账号
            </span>
            <button
              v-for="a in filteredEngageAccounts"
              :key="a.id"
              type="button"
              class="btn btn-xs"
              :class="[
                engageSelectedIds.has(a.id)
                  ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                  : '!bg-[var(--surface)]',
                isAccountUnavailable(a.status) ? 'opacity-50' : '',
              ]"
              :title="isAccountUnavailable(a.status) ? `状态：${a.status}` : undefined"
              @click="toggleEngageAccount(a.id)"
            >
              {{ accountLabel(a) }}
            </button>
          </div>
        </div>

        <!-- 右 7 列：帖子链接与互动策略 -->
        <div class="card space-y-3.5 p-5 xl:col-span-7">
          <div class="flex items-start gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
              <Megaphone class="h-4 w-4" />
            </div>
            <div>
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">定向频道帖子互动与热评配置</h3>
              <p class="mt-0.5 text-xs text-[var(--muted)]">
                粘贴单条或多条频道消息链接（每行一条，最多 20 帖），多号按随机时间间隔自然执行浏览量计数、随机 Emoji 表态、投票支持及讨论区 Spintax 热评。
              </p>
            </div>
          </div>

          <div class="grid grid-cols-1 gap-3 sm:grid-cols-12">
            <div class="sm:col-span-8">
              <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
                <label class="text-xs font-medium text-[var(--ink-secondary)]">目标频道帖子链接（必填，支持每行一条批量多帖，最多 20 帖）</label>
                <div class="flex items-center gap-1.5">
                  <span v-if="parsedEngagePostLinks.length > 0" class="badge badge-blue tabular-nums">
                    已识别 {{ parsedEngagePostLinks.length }} 帖
                  </span>
                  <button
                    v-if="invalidEngagePostLinks.length > 0"
                    type="button"
                    class="cursor-pointer rounded bg-amber-500/15 px-2 py-0.5 text-[11px] font-semibold text-amber-800 hover:bg-amber-500/25 dark:text-amber-200"
                    title="帖子链接需包含具体消息编号，例如 https://t.me/channel/123 或 https://t.me/c/123456/78"
                    @click="pruneInvalidEngagePostLinks"
                  >
                    剔除无效链接 ({{ invalidEngagePostLinks.length }})
                  </button>
                </div>
              </div>
              <textarea
                v-model="engagePostLink"
                rows="2"
                class="textarea mono text-xs"
                placeholder="https://t.me/channel_name/123&#10;https://t.me/channel_name/124"
              ></textarea>
            </div>
            <div class="sm:col-span-4">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（选填）</label>
              <input v-model="engageTaskName" class="input text-xs" placeholder="留空自动生成" />
            </div>
          </div>

          <div class="surface-muted space-y-3 p-4 text-xs">
            <div class="flex flex-wrap items-center gap-x-4 gap-y-2 text-[var(--ink)]">
              <label class="flex cursor-pointer items-center gap-1.5 font-medium">
                <input v-model="engageIncrementView" type="checkbox" />
                <span>上报帖子浏览量 (+Views)</span>
              </label>
              <label class="flex cursor-pointer items-center gap-1.5 font-medium">
                <input v-model="engageSendReaction" type="checkbox" />
                <span>表情点赞表态</span>
              </label>
              <label class="flex cursor-pointer items-center gap-1.5 font-medium text-[var(--accent)]">
                <input v-model="engageEnableComment" type="checkbox" />
                <span>关联讨论区发评论</span>
              </label>
            </div>

            <div v-if="engageSendReaction" class="grid grid-cols-1 gap-2.5 sm:grid-cols-12">
              <div class="sm:col-span-8">
                <label class="mb-1 block text-[11px] text-[var(--muted)]">候选正向 Emoji（空格分隔，随机抽取）</label>
                <input v-model="engageEmojisText" class="input !bg-[var(--surface)] text-xs" placeholder="👍 ❤️ 🔥 👏 🎉" />
              </div>
              <div class="sm:col-span-4">
                <label class="mb-1 block text-[11px] text-[var(--muted)]">点赞触发概率（%）</label>
                <input v-model.number="engageReactionProb" type="number" min="0" max="100" class="input !bg-[var(--surface)] tabular-nums text-xs" />
              </div>
            </div>

            <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
              <div>
                <label class="mb-1 block text-[11px] text-[var(--muted)]">投票选项序号（留空不投）</label>
                <AppSelect
                  v-model="engageVoteOption"
                  :options="[
                    { value: '', label: '不参与投票' },
                    { value: '0', label: '选项 1（索引 0）' },
                    { value: '1', label: '选项 2（索引 1）' },
                    { value: '2', label: '选项 3（索引 2）' },
                    { value: '3', label: '选项 4（索引 3）' },
                    { value: '4', label: '选项 5（索引 4）' },
                  ]"
                  surface="card"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11px] text-[var(--muted)]">账号间隔下限（秒）</label>
                <input v-model.number="engageInterval" type="number" min="1" max="3600" class="input !bg-[var(--surface)] tabular-nums text-xs" />
              </div>
              <div>
                <label class="mb-1 block text-[11px] text-[var(--muted)]">随机间隔上限（秒）</label>
                <input v-model="engageIntervalMax" type="number" min="0" max="3600" class="input !bg-[var(--surface)] tabular-nums text-xs" placeholder="15" />
              </div>
            </div>

            <div v-if="engageEnableComment">
              <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
                <label class="text-[11px] text-[var(--muted)]">
                  讨论区评论话术池（每行一条，支持 Spintax；各账号轮换/随机发送，仅对开启评论区的频道有效）
                </label>
                <AppSelect
                  v-if="store.templates.length > 0"
                  :model-value="engageCommentTplPickId"
                  :options="engageCommentTplOptions"
                  size="xs"
                  fit
                  @update:model-value="importEngageCommentsFromTemplate(String($event || ''))"
                />
              </div>
              <textarea v-model="engageCommentsText" rows="3" class="textarea !bg-[var(--surface)] text-xs"></textarea>
            </div>
          </div>

          <div class="flex justify-end border-t border-[var(--line-subtle)] pt-3">
            <button
              type="button"
              class="btn btn-primary"
              :disabled="startingEngage || engageSelectedIds.size === 0 || parsedEngagePostLinks.length === 0"
              @click="startEngageNow"
            >
              <Play class="h-3.5 w-3.5" />
              {{
                startingEngage
                  ? '启动中…'
                  : parsedEngagePostLinks.length > 1
                    ? `启动氛围组互动 (${engageSelectedIds.size} 号 × ${parsedEngagePostLinks.length} 帖)`
                    : `启动氛围组互动 (${engageSelectedIds.size} 号)`
              }}
            </button>
          </div>
        </div>
      </div>

      <!-- 帖子互动任务表 -->
      <div class="card overflow-hidden">
        <div class="border-b border-[var(--line-subtle)] px-5 py-3.5">
          <h3 class="text-[14px] font-semibold text-[var(--ink)]">
            帖子氛围组任务记录 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ engageTasks.length }})</span>
          </h3>
        </div>
        <div class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th>任务名称</th>
                <th>状态</th>
                <th>进度（成功 / 失败）</th>
                <th>摘要</th>
                <th class="w-48 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="engageTasks.length === 0">
                <td colspan="5" class="py-8 text-center text-xs text-[var(--muted)]">暂无定向帖子互动任务</td>
              </tr>
              <tr v-for="t in engageTasks" :key="t.id">
                <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
                <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
                <td class="tabular-nums text-xs">
                  <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                  <span class="font-semibold text-rose-600 dark:text-rose-400">{{ t.failed }}</span>
                  <span class="text-[var(--muted)]"> / 共 {{ t.total }}</span>
                </td>
                <td class="text-xs text-[var(--muted)]">
                  {{ t.summary }}
                  <span v-if="t.countdown" class="ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
                </td>
                <td class="text-right">
                  <div class="inline-flex flex-wrap items-center justify-end gap-1.5">
                    <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                    <button
                      class="btn btn-xs"
                      :disabled="taskActionBusyId === t.id"
                      title="复用该帖子互动配置再跑一次"
                      @click="cloneWarmupTask(t.id)"
                    >
                      <Copy class="h-3 w-3" />
                      克隆
                    </button>
                    <button
                      v-if="canRetryFailedTask(t)"
                      class="btn btn-xs"
                      :disabled="taskActionBusyId === t.id"
                      title="仅重跑明确失败的互动账号"
                      @click="retryFailedWarmupTask(t.id)"
                    >
                      <RotateCcw class="h-3 w-3" />
                      重跑失败
                    </button>
                    <button v-if="isTaskRunning(t.status)" class="btn btn-danger btn-xs" :disabled="taskActionBusyId === t.id" @click="stopWarmupTask(t.id)">停止</button>
                    <button v-else-if="canResumeTask(t)" class="btn btn-primary btn-xs" :disabled="taskActionBusyId === t.id" @click="resumeWarmupTask(t.id)">恢复</button>
                    <button v-if="!isTaskRunning(t.status)" class="btn btn-ghost btn-xs" :disabled="taskActionBusyId === t.id" @click="deleteWarmupTask(t.id)">删除</button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>
  </div>
</template>
