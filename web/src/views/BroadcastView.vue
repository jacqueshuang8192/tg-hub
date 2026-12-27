<script setup lang="ts">
/**
 * 批量群发视图：支持纯文本/富文本、多图轮询（copy_media 复用）、隐藏来源转发、多号并发、静默窗口、定时计划与草稿暂存。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { AlertTriangle, ArrowRightLeft, Bookmark, CalendarClock, ChevronDown, ChevronUp, Copy, Eye, FileUp, FolderOpen, ImagePlus, RotateCcw, Send, ShieldCheck, SlidersHorizontal, Sparkles, X } from 'lucide-vue-next'
import {
  accountLabel,
  adjustQuizCorrectOnRemove,
  api,
  buildStandbyTagOptions,
  canResumeTask,
  canRetryFailedTask,
  checkTelegramHtmlTagBalance,
  countStandbyReserveAccounts,
  isAccountUnavailable,
  isTaskRunning,
  remapQuizCorrectOption,
  statusBadgeClass,
  type BroadcastPrecheckResult,
  type BroadcastTarget,
  type ForumTopicInfo,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import MessageTemplateBar from '../components/MessageTemplateBar.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import {
  createDraftController,
  readSessionDraft,
  removeSessionDraft,
  writeSessionDraft,
} from '../composables/useSessionDraft'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshPresets, refreshSchedules, store, toast } from '../stores/app'

const emit = defineEmits<{
  (e: 'navigate', tab: string): void
}>()

const DRAFT_KEY = 'tg_panel_draft_broadcast'
const draftCtrl = createDraftController()
const initialDraft = readSessionDraft(DRAFT_KEY)

const pickerOpen = ref(false)
const targets = ref<BroadcastTarget[]>(Array.isArray(initialDraft.targets) ? initialDraft.targets : [])
const taskName = ref<string>(typeof initialDraft.taskName === 'string' ? initialDraft.taskName : '')
const mode = ref<'text' | 'photo' | 'document' | 'forward' | 'poll'>(
  initialDraft.mode === 'photo' ||
    initialDraft.mode === 'document' ||
    initialDraft.mode === 'forward' ||
    initialDraft.mode === 'poll'
    ? initialDraft.mode
    : 'text',
)
const parseMode = ref<'plain' | 'markdown' | 'html'>(
  initialDraft.parseMode === 'markdown' || initialDraft.parseMode === 'html'
    ? initialDraft.parseMode
    : 'plain',
)
const dropAuthor = ref<boolean>(Boolean(initialDraft.dropAuthor))
const noWebpage = ref<boolean>(Boolean(initialDraft.noWebpage))
const silent = ref<boolean>(Boolean(initialDraft.silent))
const sendAsAlbum = ref<boolean>(Boolean(initialDraft.sendAsAlbum))
const mediaSpoiler = ref<boolean>(Boolean(initialDraft.mediaSpoiler))
const text = ref<string>(typeof initialDraft.text === 'string' ? initialDraft.text : '')
const link = ref<string>(typeof initialDraft.link === 'string' ? initialDraft.link : '')
const pollQuestion = ref<string>(typeof initialDraft.pollQuestion === 'string' ? initialDraft.pollQuestion : '')
const pollOptions = ref<string[]>(
  Array.isArray(initialDraft.pollOptions) && initialDraft.pollOptions.length >= 2
    ? initialDraft.pollOptions.map((s: any) => String(s ?? ''))
    : ['', ''],
)
const pollPublicVoters = ref<boolean>(Boolean(initialDraft.pollPublicVoters))
const pollMultipleChoice = ref<boolean>(Boolean(initialDraft.pollMultipleChoice))
const pollQuiz = ref<boolean>(Boolean(initialDraft.pollQuiz))
const pollCorrectOption = ref<number>(
  typeof initialDraft.pollCorrectOption === 'number' ? initialDraft.pollCorrectOption : 0,
)
const pollSolution = ref<string>(typeof initialDraft.pollSolution === 'string' ? initialDraft.pollSolution : '')

function addPollOption() {
  if (pollOptions.value.length >= 10) return
  pollOptions.value.push('')
}

function removePollOption(idx: number) {
  if (pollOptions.value.length <= 2) return
  pollOptions.value.splice(idx, 1)
  pollCorrectOption.value = adjustQuizCorrectOnRemove(
    pollCorrectOption.value,
    idx,
    pollOptions.value.length,
  )
}

watch(pollQuiz, (isQuiz) => {
  if (isQuiz) pollMultipleChoice.value = false
})
const uploadedImages = ref<{ path: string; preview: string }[]>([])
const uploadingImg = ref(false)
const uploadedMedia = ref<{ path: string; filename: string; size: number; is_video: boolean } | null>(
  null,
)
const uploadingMedia = ref(false)

const rounds = ref<number>(
  typeof initialDraft.rounds === 'number' ? initialDraft.rounds : (store.settings?.send_rounds ?? 1),
)
const roundInterval = ref<number>(
  typeof initialDraft.roundInterval === 'number'
    ? initialDraft.roundInterval
    : (store.settings?.round_interval ?? 60),
)
const sendInterval = ref<number>(
  typeof initialDraft.sendInterval === 'number'
    ? initialDraft.sendInterval
    : (store.settings?.send_interval ?? 10),
)
const sendIntervalMax = ref<number | string>(
  initialDraft.sendIntervalMax !== undefined
    ? initialDraft.sendIntervalMax
    : (store.settings?.send_interval_max ?? ''),
)
const concurrency = ref<number>(
  typeof initialDraft.concurrency === 'number' ? initialDraft.concurrency : 1,
)
const activeStart = ref<string>(typeof initialDraft.activeStart === 'string' ? initialDraft.activeStart : '')
const activeEnd = ref<string>(typeof initialDraft.activeEnd === 'string' ? initialDraft.activeEnd : '')
const autoLeave = ref<boolean>(
  typeof initialDraft.autoLeave === 'boolean'
    ? initialDraft.autoLeave
    : (store.settings?.broadcast_auto_leave ?? false),
)
const slowmodeSkipSecs = ref<number>(
  typeof initialDraft.slowmodeSkipSecs === 'number' ? initialDraft.slowmodeSkipSecs : 60,
)
const shuffleTargets = ref<boolean>(Boolean(initialDraft.shuffleTargets))
const deletePrevious = ref<boolean>(Boolean(initialDraft.deletePrevious))
const pinAfterSend = ref<boolean>(Boolean(initialDraft.pinAfterSend))
const dedupGroupAcrossAccounts = ref<boolean>(Boolean(initialDraft.dedupGroupAcrossAccounts))
const autoDeleteAfterSecs = ref<number>(
  typeof initialDraft.autoDeleteAfterSecs === 'number' ? initialDraft.autoDeleteAfterSecs : 0,
)
const dailyLimitPerAccount = ref<number>(
  typeof initialDraft.dailyLimitPerAccount === 'number' ? initialDraft.dailyLimitPerAccount : 0,
)
const standbyTag = ref<string>(
  typeof initialDraft.standbyTag === 'string' ? initialDraft.standbyTag : '',
)
const standbyTagOptions = computed(() =>
  buildStandbyTagOptions(store.accounts, store.role, store.allowedTags, '不启用热备接管'),
)
const broadcastStandbyReserve = computed(() =>
  countStandbyReserveAccounts(
    store.accounts,
    standbyTag.value,
    targets.value.map((t) => t.account_id),
  ),
)
watch(
  standbyTagOptions,
  (opts) => {
    if (store.accounts.length === 0 && !store.dashboard) return
    if (standbyTag.value && !opts.some((o) => o.value === standbyTag.value)) {
      standbyTag.value = ''
    }
  },
  { immediate: true },
)
const altTextsRaw = ref<string>(
  typeof initialDraft.altTextsRaw === 'string' ? initialDraft.altTextsRaw : '',
)
const showAltTexts = ref<boolean>(Boolean(altTextsRaw.value.trim()))
const aiGeneratingVariants = ref(false)
const showTopicEditor = ref<boolean>(false)
const showQuickSavePreset = ref<boolean>(false)
const quickPresetName = ref<string>('')
const savingQuickPreset = ref<boolean>(false)
const showAdvancedStrategy = ref<boolean>(false)
const handoffMenuOpen = ref<boolean>(false)

function handoffBroadcastTargets(
  dest: 'relay_targets' | 'relay_sources' | 'role_engager' | 'role_collector',
) {
  handoffMenuOpen.value = false
  if (targets.value.length === 0) return
  const cloned = targets.value.map((t) => ({ ...t }))
  if (dest === 'relay_targets') {
    store.relayDraftTargets = cloned
    toast(`已将当前 ${cloned.length} 个净目标一键转交至「7×24 频道搬运 · 发布目标」`, 'success')
    emit('navigate', 'channel_relay')
  } else if (dest === 'relay_sources') {
    store.relayDraftSources = cloned
    toast(`已将当前 ${cloned.length} 个目标一键转交至「7×24 频道搬运 · 监听源」`, 'success')
    emit('navigate', 'channel_relay')
  } else if (dest === 'role_engager') {
    store.rolesDraftTargetGroups = { roleType: 'engager', targets: cloned }
    toast(`已将当前 ${cloned.length} 个目标群一键转交至「账号角色矩阵 · 气氛活跃员」`, 'success')
    emit('navigate', 'roles')
  } else {
    store.rolesDraftTargetGroups = { roleType: 'collector', targets: cloned }
    toast(`已将当前 ${cloned.length} 个目标群一键转交至「账号角色矩阵 · 每日信息收集员」`, 'success')
    emit('navigate', 'roles')
  }
}

function openQuickPresetBar() {
  if (showQuickSavePreset.value) {
    showQuickSavePreset.value = false
    return
  }
  const day = new Date().toISOString().slice(0, 10)
  quickPresetName.value = taskName.value.trim() || `精选群发组 (${targets.value.length}群 · ${day})`
  showQuickSavePreset.value = true
}

async function submitQuickSavePreset() {
  if (savingQuickPreset.value || targets.value.length === 0) return
  const name = quickPresetName.value.trim()
  if (!name) return toast('请输入目标组预设方案名称', 'error')
  savingQuickPreset.value = true
  try {
    const saved = await api.savePreset({
      name,
      targets: targets.value,
    })
    await refreshPresets()
    if (isUnmounted) return
    showQuickSavePreset.value = false
    toast(`已将当前 ${targets.value.length} 个目标保存为预设方案「${saved.name}」`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存目标组预设失败', 'error')
  } finally {
    if (!isUnmounted) savingQuickPreset.value = false
  }
}
const forumTopicsCache = ref<Record<string, { is_forum: boolean; topics: ForumTopicInfo[] }>>({})
const loadingTopicsKey = ref<string>('')

function topicCacheKey(t: BroadcastTarget): string {
  return `${t.account_id}:${t.group_id}`
}

async function fetchTopicsForTarget(t: BroadcastTarget) {
  const key = topicCacheKey(t)
  if (loadingTopicsKey.value === key) return
  loadingTopicsKey.value = key
  try {
    const res = await api.listForumTopics(t.account_id, t.group_id, {
      access_hash: t.access_hash,
      limit: 100,
    })
    if (isUnmounted) return
    forumTopicsCache.value = {
      ...forumTopicsCache.value,
      [key]: { is_forum: res.is_forum, topics: res.topics || [] },
    }
    if (!res.is_forum) {
      toast(`「${t.group_title}」不是话题超级群（普通群无需填写子话题 ID）`, 'info')
    } else if (res.topics.length === 0) {
      toast(`「${t.group_title}」未读取到可用子话题`, 'info')
    } else {
      toast(`已读取「${t.group_title}」${res.topics.length} 个子话题，可直接下拉选择`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '读取群子话题失败', 'error')
  } finally {
    if (!isUnmounted && loadingTopicsKey.value === key) loadingTopicsKey.value = ''
  }
}

function forumTopicOptionsFor(t: BroadcastTarget) {
  const entry = forumTopicsCache.value[topicCacheKey(t)]
  if (!entry || !entry.is_forum) return []
  return [
    { value: '', label: '默认通用区（不指定话题）' },
    ...entry.topics.map((tp) => ({
      value: String(tp.id),
      label: `${tp.pinned ? '📌 ' : ''}${tp.closed ? '🔒 ' : ''}#${tp.id} ${tp.title}${tp.closed ? ' (已关闭)' : ''}`,
    })),
  ]
}
let isUnmounted = false
let draftResetSeq = 0

onBeforeUnmount(() => {
  isUnmounted = true
})

const activeStrategySummaryChips = computed(() => {
  const chips: string[] = []
  if (shuffleTargets.value) chips.push('随机乱序')
  if (deletePrevious.value) chips.push('发新删旧')
  if (pinAfterSend.value) chips.push('发后置顶')
  if (dedupGroupAcrossAccounts.value) chips.push('跨号防撞车')
  if (autoDeleteAfterSecs.value > 0) chips.push(`自毁 ${formatAutoDeleteLabel(autoDeleteAfterSecs.value)}`)
  if (autoLeave.value) chips.push('禁言自动退群')
  if (noWebpage.value) chips.push('无链接预览')
  if (silent.value) chips.push('静默推送')
  if (mode.value === 'photo' && sendAsAlbum.value && uploadedImages.value.length >= 2) {
    chips.push(`相册组 (${Math.min(10, uploadedImages.value.length)}张)`)
  }
  if ((mode.value === 'photo' || mode.value === 'document') && mediaSpoiler.value) {
    chips.push('剧透遮罩')
  }
  const dailyCap = Math.min(10000, Math.max(0, Math.floor(Number(dailyLimitPerAccount.value) || 0)))
  if (dailyCap > 0) {
    chips.push(`日上限 ${dailyCap}`)
  }
  if (standbyTag.value) chips.push(`热备 #${standbyTag.value}`)
  const slowSecs = Math.min(86400, Math.max(0, Math.floor(Number(slowmodeSkipSecs.value) || 0)))
  if (slowSecs > 0) chips.push(`慢速跳过 >${slowSecs}s`)
  return chips
})

async function generateAiAltVariants() {
  if (aiGeneratingVariants.value || creatingTask.value || uploadingImg.value || uploadingMedia.value) return
  if (!text.value.trim()) return toast('请先在主文案框输入原始文案，再点击 AI 扩写变体', 'error')
  const gen = draftResetSeq
  aiGeneratingVariants.value = true
  try {
    const res = await api.generateAiVariants(text.value, 3, 'broadcast')
    if (isUnmounted || gen !== draftResetSeq) return
    showAltTexts.value = true
    const existing = altTextsRaw.value.trim()
    const appended = res.variants.join('\n---\n')
    altTextsRaw.value = existing ? `${existing}\n---\n${appended}` : appended
    toast(`AI 已生成 ${res.count} 套防重群发变体并填入轮播池`, 'success')
  } catch (e: any) {
    if (!isUnmounted && gen === draftResetSeq) {
      toast(e?.message || 'AI 扩写失败', 'error')
    }
  } finally {
    if (!isUnmounted) aiGeneratingVariants.value = false
  }
}

const parsedAltTexts = computed(() =>
  altTextsRaw.value
    .split(/^\s*---\s*$/m)
    .map((s) => s.trim())
    .filter(Boolean),
)

// Telegram 消息/配文长度实时监测（JS string.length 即精确 UTF-16 代码单元数）
const textUtf16Limit = computed(() => (mode.value === 'photo' || mode.value === 'document' ? 1024 : 4096))
const textUtf16Len = computed(() => text.value.length)
const overLimitAltCount = computed(
  () => parsedAltTexts.value.filter((t) => t.length > textUtf16Limit.value).length,
)
const textCounterClass = computed(() => {
  if (textUtf16Len.value > textUtf16Limit.value) return 'font-semibold text-rose-600 dark:text-rose-400'
  if (textUtf16Len.value >= Math.floor(textUtf16Limit.value * 0.9)) {
    return 'font-medium text-amber-700 dark:text-amber-300'
  }
  return 'text-[var(--muted)]'
})

// 实时群发预计总条数与耗时估算（按账号并发数、单条平均间隔与轮次间隔粗估）
const broadcastEstimateSummary = computed(() => {
  if (targets.value.length === 0) return ''
  const r = Math.max(0, Number(rounds.value) || 0)
  const baseIv = Math.max(1, Number(sendInterval.value) || 1)
  const maxIvRaw =
    sendIntervalMax.value === '' || sendIntervalMax.value === null
      ? baseIv
      : Number(sendIntervalMax.value)
  const avgIv =
    Number.isFinite(maxIvRaw) && maxIvRaw > baseIv ? (baseIv + maxIvRaw) / 2 : baseIv
  const effConc = Math.max(1, Math.min(5, Number(concurrency.value) || 1, targetAccountsCount.value || 1))
  const perRoundSecs = Math.ceil((targets.value.length / effConc) * avgIv)
  const fmtSecs = (s: number) => {
    if (s < 60) return `${s} 秒`
    const m = Math.round(s / 60)
    if (m < 60) return `${m} 分钟`
    const h = Math.floor(m / 60)
    const rm = m % 60
    return rm > 0 ? `${h} 小时 ${rm} 分` : `${h} 小时`
  }
  if (r === 0) {
    return `循环模式 · 每轮 ${targets.value.length} 群，单轮约 ${fmtSecs(perRoundSecs)}`
  }
  const totalMsgs = targets.value.length * r
  const totalSecs = perRoundSecs * r + Math.max(0, r - 1) * Math.max(0, Number(roundInterval.value) || 0)
  return `预计共发 ${totalMsgs} 条（${r} 轮）· 约 ${fmtSecs(totalSecs)}`
})

function clearBroadcastDraft() {
  if (isComposerBusy.value) return
  draftResetSeq += 1
  draftCtrl.runSilently(() => {
    removeSessionDraft(DRAFT_KEY)
    taskName.value = ''
    mode.value = 'text'
    parseMode.value = 'plain'
    dropAuthor.value = false
    text.value = ''
    altTextsRaw.value = ''
    showAltTexts.value = false
    link.value = ''
    pollQuestion.value = ''
    pollOptions.value = ['', '']
    pollPublicVoters.value = false
    pollMultipleChoice.value = false
    pollQuiz.value = false
    pollCorrectOption.value = 0
    pollSolution.value = ''
    targets.value = []
    uploadedImages.value = []
    uploadedMedia.value = null
    activeStart.value = ''
    activeEnd.value = ''
    noWebpage.value = false
    silent.value = false
    sendAsAlbum.value = false
    mediaSpoiler.value = false
    shuffleTargets.value = false
    deletePrevious.value = false
    pinAfterSend.value = false
    dedupGroupAcrossAccounts.value = false
    autoDeleteAfterSecs.value = 0
    dailyLimitPerAccount.value = 0
    standbyTag.value = ''
  })
}

function consumeBroadcastDraftTargets() {
  if (store.broadcastDraftTargets.length > 0) {
    targets.value = [...store.broadcastDraftTargets]
    store.broadcastDraftTargets = []
    dedupGroupAcrossAccounts.value = true
    toast(`已带入 ${targets.value.length} 个群发目标`, 'info')
  }
  if (store.broadcastDraftText) {
    const txt = store.broadcastDraftText
    const pm = store.broadcastDraftParseMode
    store.broadcastDraftText = ''
    store.broadcastDraftParseMode = ''
    mode.value = 'text'
    text.value = txt
    if (pm === 'plain' || pm === 'markdown' || pm === 'html') {
      parseMode.value = pm
    }
    toast('已复用收集员简报正文至批量群发工作台，可自由调整群组后发送', 'success')
  }
  if (store.broadcastForwardDraftLink) {
    const url = store.broadcastForwardDraftLink
    store.broadcastForwardDraftLink = ''
    mode.value = 'forward'
    link.value = url
    toast('已带入帖子链接并切换至「转发帖子」群发模式', 'info')
  }
}

function consumeBroadcastTaskEditLoad() {
  const loaded = store.taskEditLoad
  if (!loaded || loaded.kind !== 'broadcast') return
  store.taskEditLoad = null
  const c = loaded.config || {}
  const validAccIds = new Set(store.accounts.map((a) => a.id))
  const rawTargets: BroadcastTarget[] = Array.isArray(c.targets) ? c.targets : []
  targets.value =
    validAccIds.size > 0 || store.authenticated
      ? rawTargets.filter((t) => validAccIds.has(t.account_id))
      : [...rawTargets]
  taskName.value = loaded.name ? `${loaded.name} (修订)` : ''
  const content = c.content || {}
  mode.value =
    content.kind === 'photo' ||
    content.kind === 'document' ||
    content.kind === 'forward' ||
    content.kind === 'poll'
      ? content.kind
      : 'text'
  if (content.poll && typeof content.poll === 'object') {
    pollQuestion.value = typeof content.poll.question === 'string' ? content.poll.question : ''
    pollOptions.value =
      Array.isArray(content.poll.options) && content.poll.options.length >= 2
        ? content.poll.options.map((s: any) => String(s ?? ''))
        : ['', '']
    pollPublicVoters.value = Boolean(content.poll.public_voters)
    pollMultipleChoice.value = Boolean(content.poll.multiple_choice)
    pollQuiz.value = Boolean(content.poll.quiz)
    pollCorrectOption.value =
      typeof content.poll.correct_option === 'number' ? content.poll.correct_option : 0
    pollSolution.value = typeof content.poll.solution === 'string' ? content.poll.solution : ''
  }
  parseMode.value =
    content.parse_mode === 'markdown' || content.parse_mode === 'html' ? content.parse_mode : 'plain'
  text.value = typeof content.text === 'string' ? content.text : ''
  link.value = typeof content.link === 'string' ? content.link : ''
  dropAuthor.value = Boolean(content.drop_author)
  noWebpage.value = Boolean(content.no_webpage)
  silent.value = Boolean(content.silent)
  sendAsAlbum.value = Boolean(content.send_as_album)
  mediaSpoiler.value = Boolean(content.spoiler)
  uploadedImages.value = []
  uploadedMedia.value = null
  altTextsRaw.value = Array.isArray(c.alt_texts) ? c.alt_texts.join('\n---\n') : ''
  showAltTexts.value = Boolean(altTextsRaw.value.trim())
  rounds.value = typeof c.rounds === 'number' ? c.rounds : 1
  roundInterval.value = typeof c.round_interval === 'number' ? c.round_interval : 60
  sendInterval.value = typeof c.interval === 'number' ? c.interval : 10
  sendIntervalMax.value = c.interval_max != null ? Number(c.interval_max) : ''
  concurrency.value = typeof c.concurrency === 'number' ? Math.max(1, Math.min(5, c.concurrency)) : 1
  activeStart.value = typeof c.active_start === 'string' ? c.active_start : ''
  activeEnd.value = typeof c.active_end === 'string' ? c.active_end : ''
  autoLeave.value = Boolean(c.auto_leave)
  slowmodeSkipSecs.value = typeof c.slowmode_skip_secs === 'number' ? c.slowmode_skip_secs : 60
  shuffleTargets.value = Boolean(c.shuffle_targets)
  deletePrevious.value = Boolean(c.delete_previous)
  pinAfterSend.value = Boolean(c.pin_after_send)
  dedupGroupAcrossAccounts.value = Boolean(c.dedup_group_across_accounts)
  autoDeleteAfterSecs.value = typeof c.auto_delete_after_secs === 'number' ? c.auto_delete_after_secs : 0
  dailyLimitPerAccount.value = typeof c.daily_limit_per_account === 'number' ? c.daily_limit_per_account : 0
  standbyTag.value = typeof c.standby_tag === 'string' ? c.standby_tag : ''
  const mediaHint =
    mode.value === 'photo' || mode.value === 'document'
      ? '（图片/附件需重新选择本地文件上传）'
      : ''
  toast(`已载入群发任务「${loaded.name}」的全部参数，微调后即可启动${mediaHint}`, 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

onMounted(() => {
  consumeBroadcastDraftTargets()
  consumeBroadcastTaskEditLoad()
  loadBroadcastWriteBlockMap()
})

watch(
  () =>
    [
      store.broadcastDraftTargets.length,
      store.broadcastDraftText,
      store.broadcastForwardDraftLink,
    ] as const,
  ([len, txt, fwd]) => {
    if (len > 0 || txt || fwd) consumeBroadcastDraftTargets()
  },
)

watch(
  () => store.taskEditLoad,
  (val) => {
    if (val?.kind === 'broadcast') consumeBroadcastTaskEditLoad()
  },
)

watch(
  [
    targets,
    taskName,
    mode,
    parseMode,
    dropAuthor,
    noWebpage,
    silent,
    sendAsAlbum,
    mediaSpoiler,
    text,
    altTextsRaw,
    link,
    pollQuestion,
    pollOptions,
    pollPublicVoters,
    pollMultipleChoice,
    pollQuiz,
    pollCorrectOption,
    pollSolution,
    rounds,
    roundInterval,
    sendInterval,
    sendIntervalMax,
    concurrency,
    activeStart,
    activeEnd,
    autoLeave,
    slowmodeSkipSecs,
    shuffleTargets,
    deletePrevious,
    pinAfterSend,
    dedupGroupAcrossAccounts,
    autoDeleteAfterSecs,
    dailyLimitPerAccount,
    standbyTag,
  ],
  () => {
    if (draftCtrl.isSuppressed()) return
    writeSessionDraft(DRAFT_KEY, {
      targets: targets.value.slice(0, 500),
      taskName: taskName.value,
      mode: mode.value,
      parseMode: parseMode.value,
      dropAuthor: dropAuthor.value,
      noWebpage: noWebpage.value,
      silent: silent.value,
      sendAsAlbum: sendAsAlbum.value,
      mediaSpoiler: mediaSpoiler.value,
      text: text.value,
      altTextsRaw: altTextsRaw.value,
      link: link.value,
      pollQuestion: pollQuestion.value,
      pollOptions: [...pollOptions.value],
      pollPublicVoters: pollPublicVoters.value,
      pollMultipleChoice: pollMultipleChoice.value,
      pollQuiz: pollQuiz.value,
      pollCorrectOption: pollCorrectOption.value,
      pollSolution: pollSolution.value,
      rounds: rounds.value,
      roundInterval: roundInterval.value,
      sendInterval: sendInterval.value,
      sendIntervalMax: sendIntervalMax.value,
      concurrency: concurrency.value,
      activeStart: activeStart.value,
      activeEnd: activeEnd.value,
      autoLeave: autoLeave.value,
      slowmodeSkipSecs: slowmodeSkipSecs.value,
      shuffleTargets: shuffleTargets.value,
      deletePrevious: deletePrevious.value,
      pinAfterSend: pinAfterSend.value,
      dedupGroupAcrossAccounts: dedupGroupAcrossAccounts.value,
      autoDeleteAfterSecs: autoDeleteAfterSecs.value,
      dailyLimitPerAccount: dailyLimitPerAccount.value,
      standbyTag: standbyTag.value,
    })
  },
  { deep: true },
)

const hasDraftContent = computed(
  () =>
    Boolean(
      taskName.value.trim() ||
        text.value.trim() ||
        link.value.trim() ||
        pollQuestion.value.trim() ||
        targets.value.length > 0,
    ),
)

// Schedule modal state
const showSchedule = ref(false)
const schedKind = ref<'once' | 'daily'>('once')
const schedRunAt = ref('')
const schedDailyTime = ref('09:00')
const schedJitter = ref(10)
const schedWeekdays = ref<number[]>([])
const schedName = ref('')
const schedBusy = ref(false)

function toggleSchedWeekday(d: number) {
  const idx = schedWeekdays.value.indexOf(d)
  if (idx >= 0) schedWeekdays.value.splice(idx, 1)
  else schedWeekdays.value.push(d)
  schedWeekdays.value.sort((a, b) => a - b)
}
// 防连点提交锁，避免连续点击触发重复群发任务
const creatingTask = ref(false)
const isComposerBusy = computed(
  () => uploadingImg.value || uploadingMedia.value || aiGeneratingVariants.value || creatingTask.value,
)

// Rename modal state
const renameTarget = ref<{ id: string; name: string } | null>(null)

// 收藏夹试投预览弹窗状态
const showTestSend = ref(false)
const testSendAccountId = ref('')
const testSending = ref(false)
const healthyAccounts = computed(() => store.accounts.filter((a) => !isAccountUnavailable(a.status)))

watch(healthyAccounts, (list) => {
  if (testSendAccountId.value && !list.some((a) => a.id === testSendAccountId.value)) {
    testSendAccountId.value = list[0]?.id || ''
  }
})

useEscapeKey(
  () => Boolean(handoffMenuOpen.value || renameTarget.value || showTestSend.value || showSchedule.value),
  () => {
    if (handoffMenuOpen.value) handoffMenuOpen.value = false
    else if (renameTarget.value && !renamingTask.value) renameTarget.value = null
    else if (showTestSend.value && !testSending.value) showTestSend.value = false
    else if (showSchedule.value && !schedBusy.value) showSchedule.value = false
  },
)

function openTestSendModal() {
  if (isComposerBusy.value) {
    return toast('当前正在上传附件、扩写文案或提交任务，请稍候完成后再预览', 'info')
  }
  const contentErr = validateBroadcastContentClient()
  if (contentErr) return toast(contentErr, 'error')
  if (!testSendAccountId.value || !healthyAccounts.value.some((a) => a.id === testSendAccountId.value)) {
    const healthySet = new Set(healthyAccounts.value.map((a) => a.id))
    testSendAccountId.value =
      targets.value.find((t) => healthySet.has(t.account_id))?.account_id ||
      healthyAccounts.value[0]?.id ||
      ''
  }
  showTestSend.value = true
}

async function submitTestSend() {
  if (testSending.value) return
  if (uploadingImg.value || uploadingMedia.value) {
    return toast('配图或附件正在上传中，请稍候完成后再预览', 'info')
  }
  const contentErr = validateBroadcastContentClient()
  if (contentErr) return toast(contentErr, 'error')
  if (!testSendAccountId.value) return toast('请先选择用于接收预览的账号', 'error')
  testSending.value = true
  try {
    const payload = buildBroadcastPayload()
    const res = await api.testSendBroadcast({
      account_id: testSendAccountId.value,
      content: payload.content,
      sample_group_title: targets.value[0]?.group_title || '示例群组',
    })
    if (isUnmounted) return
    showTestSend.value = false
    toast(res.message || '预览消息已发往收藏夹', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '收藏夹预览发送失败', 'error')
  } finally {
    if (!isUnmounted) testSending.value = false
  }
}

const targetAccountsCount = computed(() => new Set(targets.value.map((t) => t.account_id)).size)

/** 近 7 日跨模块禁言/拒发账本索引 (`account_id:group_id` -> 拒发原因)，载入预设或草稿时即刻透视禁言目标。 */
const writeBlockedTargetMap = ref<Map<string, string>>(new Map())

function loadBroadcastWriteBlockMap() {
  api
    .listGroupDirectory()
    .then((res) => {
      if (isUnmounted) return
      const m = new Map<string, string>()
      for (const e of res.entries || []) {
        for (const c of e.covered_accounts || []) {
          if (c.write_blocked_reason) {
            m.set(`${c.account_id}:${e.group_id}`, c.write_blocked_reason)
          }
        }
      }
      writeBlockedTargetMap.value = m
    })
    .catch(() => {})
}

function broadcastTargetWriteBlockReason(t: BroadcastTarget): string {
  return writeBlockedTargetMap.value.get(`${t.account_id}:${t.group_id}`) || ''
}

const writeBlockedBroadcastTargets = computed(() =>
  targets.value.filter((t) => Boolean(broadcastTargetWriteBlockReason(t))),
)

function removeWriteBlockedBroadcastTargets() {
  const before = targets.value.length
  targets.value = targets.value.filter((t) => !broadcastTargetWriteBlockReason(t))
  const removed = before - targets.value.length
  if (removed > 0) {
    toast(`已一键剔除 ${removed} 个命中近 7 日禁言/拒发账本的群发目标`, 'success')
  }
}

function jumpToWriteBlockedDirectory() {
  store.groupDirPresetFilter = { scope: 'write_blocked' }
  emit('navigate', 'group_directory')
}

watch(pickerOpen, (open) => {
  if (!open) loadBroadcastWriteBlockMap()
})

// 群发起跑前智能健康与禁言/配额/撞车预检
const prechecking = ref(false)
const precheckResult = ref<BroadcastPrecheckResult | null>(null)
const showPrecheckIssues = ref(false)

watch(
  () => targets.value.map((t) => `${t.account_id}:${t.group_id}:${t.topic_id ?? 0}`).join('|'),
  () => {
    precheckResult.value = null
    showPrecheckIssues.value = false
  },
)

async function runBroadcastPrecheck() {
  if (prechecking.value || targets.value.length === 0) return
  prechecking.value = true
  try {
    const res = await api.precheckBroadcastTargets({
      targets: targets.value,
      dedup_group_across_accounts: dedupGroupAcrossAccounts.value,
      daily_limit_per_account: Math.max(0, Math.floor(Number(dailyLimitPerAccount.value) || 0)),
    })
    if (isUnmounted) return
    precheckResult.value = res
    showPrecheckIssues.value = (res.issues?.length || 0) > 0
    if (res.blocking_count === 0 && res.warning_count === 0) {
      toast(`预检通过：全部 ${res.healthy_ready} 个目标群组状态与配额健康`, 'success')
    } else if (res.blocking_count > 0) {
      toast(
        `预检发现 ${res.blocking_count} 个不可发异常目标，可点击「一键剔除异常目标」净化队列`,
        'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '群发目标预检失败', 'error')
  } finally {
    if (!isUnmounted) prechecking.value = false
  }
}

function pruneBlockedBroadcastTargets() {
  const res = precheckResult.value
  if (!res || res.blocking_count <= 0) return
  const keep = new Set(res.clean_indices || [])
  const before = targets.value.length
  targets.value = targets.value.filter((_, idx) => keep.has(idx))
  const removed = before - targets.value.length
  precheckResult.value = null
  showPrecheckIssues.value = false
  toast(`已一键剔除 ${removed} 个失效/禁言/超配额的异常目标`, 'success')
}

function enableCrossDedupFromPrecheck() {
  dedupGroupAcrossAccounts.value = true
  void runBroadcastPrecheck()
}

async function onUploadPhotos(e: Event) {
  const input = e.target as HTMLInputElement
  const files = Array.from(input.files || [])
  if (files.length === 0 || uploadingImg.value || creatingTask.value) {
    input.value = ''
    return
  }
  const remaining = Math.max(0, 12 - uploadedImages.value.length)
  if (remaining === 0) {
    input.value = ''
    return toast('群发配图池最多支持 12 张图片，请先移除旧图再上传', 'info')
  }
  const oversized = files.find((f) => f.size > 20 * 1024 * 1024)
  if (oversized) {
    input.value = ''
    return toast(`图片「${oversized.name}」超过 20MB 限制`, 'error')
  }
  const batch = files.slice(0, remaining)
  const gen = draftResetSeq
  uploadingImg.value = true
  try {
    let added = 0
    for (const f of batch) {
      const fd = new FormData()
      fd.append('file', f, f.name)
      const res = await api.uploadBroadcastImage(fd)
      if (isUnmounted || gen !== draftResetSeq) return
      uploadedImages.value.push({ path: res.path, preview: res.preview_data_url })
      added += 1
    }
    const clipped = files.length > batch.length ? `（已达 12 张上限，忽略其余 ${files.length - batch.length} 张）` : ''
    toast(`已添加 ${added} 张群发配图${clipped}`, 'success')
  } catch (e: any) {
    if (!isUnmounted && gen === draftResetSeq) toast(e?.message || '上传配图失败', 'error')
  } finally {
    if (!isUnmounted) uploadingImg.value = false
    input.value = ''
  }
}

function removeImage(idx: number) {
  if (uploadingImg.value || creatingTask.value) return
  uploadedImages.value.splice(idx, 1)
}

async function onUploadMedia(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  if (!f || uploadingMedia.value || creatingTask.value) {
    input.value = ''
    return
  }
  if (f.size > 25 * 1024 * 1024) {
    input.value = ''
    return toast('视频或文档附件大小不能超过 25MB', 'error')
  }
  const gen = draftResetSeq
  uploadingMedia.value = true
  try {
    const fd = new FormData()
    fd.append('file', f, f.name)
    const res = await api.uploadBroadcastMedia(fd)
    if (isUnmounted || gen !== draftResetSeq) return
    uploadedMedia.value = res
    toast(`已上传${res.is_video ? '视频' : '文档'}「${res.filename}」`, 'success')
  } catch (err: any) {
    if (!isUnmounted && gen === draftResetSeq) toast(err?.message || '附件上传失败', 'error')
  } finally {
    if (!isUnmounted) uploadingMedia.value = false
    input.value = ''
  }
}

function buildBroadcastPayload() {
  const maxVal =
    sendIntervalMax.value === '' || sendIntervalMax.value === null
      ? null
      : Number(sendIntervalMax.value)
  const cleanTargets = targets.value.map((t) => ({
    ...t,
    topic_id: t.topic_id && Number(t.topic_id) > 0 ? Math.floor(Number(t.topic_id)) : null,
  }))
  return {
    name: taskName.value.trim() || undefined,
    targets: cleanTargets,
    content: {
      kind: mode.value,
      text: text.value,
      image_path: mode.value === 'photo' ? uploadedImages.value[0]?.path || null : null,
      image_paths: mode.value === 'photo' ? uploadedImages.value.map((x) => x.path) : [],
      file_path: mode.value === 'document' ? uploadedMedia.value?.path || null : null,
      file_name: mode.value === 'document' ? uploadedMedia.value?.filename || '' : '',
      link: link.value.trim(),
      parse_mode: parseMode.value,
      drop_author: dropAuthor.value,
      no_webpage: noWebpage.value,
      silent: silent.value,
      send_as_album: mode.value === 'photo' && sendAsAlbum.value && uploadedImages.value.length >= 2,
      spoiler: (mode.value === 'photo' || mode.value === 'document') && mediaSpoiler.value,
      poll:
        mode.value === 'poll'
          ? (() => {
              const remapped = remapQuizCorrectOption(pollOptions.value, pollCorrectOption.value)
              return {
                question: pollQuestion.value.trim(),
                options: remapped.options,
                public_voters: pollPublicVoters.value,
                multiple_choice: pollQuiz.value ? false : pollMultipleChoice.value,
                quiz: pollQuiz.value,
                correct_option: pollQuiz.value ? remapped.correctIndex : null,
                solution: pollQuiz.value ? pollSolution.value.trim() : '',
              }
            })()
          : null,
    },
    interval: Math.max(1, Math.min(86400, Math.floor(Number(sendInterval.value) || 1))),
    interval_max:
      maxVal !== null && Number.isFinite(maxVal) && maxVal > 0
        ? Math.max(1, Math.min(86400, Math.floor(maxVal)))
        : null,
    rounds: Math.max(0, Math.min(10000, Math.floor(Number(rounds.value) || 0))),
    round_interval: Math.max(0, Math.min(86400, Math.floor(Number(roundInterval.value) || 0))),
    auto_leave: autoLeave.value,
    concurrency: Math.max(1, Math.min(5, Math.floor(Number(concurrency.value) || 1))),
    active_start: activeStart.value.trim() || null,
    active_end: activeEnd.value.trim() || null,
    slowmode_skip_secs: Math.max(0, Math.min(86400, Math.floor(Number(slowmodeSkipSecs.value) || 0))),
    shuffle_targets: shuffleTargets.value,
    alt_texts: mode.value === 'forward' || mode.value === 'poll' ? [] : parsedAltTexts.value,
    delete_previous: deletePrevious.value,
    pin_after_send: pinAfterSend.value,
    pin_silent: true,
    dedup_group_across_accounts: dedupGroupAcrossAccounts.value,
    auto_delete_after_secs: Math.max(0, Math.min(86400, Math.floor(Number(autoDeleteAfterSecs.value) || 0))),
    daily_limit_per_account: Math.max(0, Math.min(10000, Math.floor(Number(dailyLimitPerAccount.value) || 0))),
    standby_tag: standbyTag.value,
  }
}

/** 若账号被删除或从会话草稿恢复时失效，自动从待群发目标列表中清理幽灵条目。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.dashboard) return
    if (targets.value.length === 0) return
    const valid = new Set(accs.map((a) => a.id))
    const filtered = targets.value.filter((t) => valid.has(t.account_id))
    if (filtered.length !== targets.value.length) {
      targets.value = filtered
    }
  },
  { immediate: true },
)

function validateBroadcastTiming(): string | null {
  const start = activeStart.value.trim()
  const end = activeEnd.value.trim()
  if ((start && !end) || (!start && end)) {
    return '活跃时段需同时填写开始和结束时间，或全部留空表示全天运行'
  }
  const baseIvRaw = String(sendInterval.value ?? '').trim()
  const baseIv = baseIvRaw === '' ? NaN : Number(baseIvRaw)
  if (!Number.isFinite(baseIv) || baseIv < 1 || baseIv > 86400) {
    return '基础发送间隔需在 1–86400 秒之间'
  }
  const roundsRaw = String(rounds.value ?? '').trim()
  const r = roundsRaw === '' ? NaN : Number(roundsRaw)
  if (!Number.isFinite(r) || r < 0 || r > 10000) {
    return '群发轮数需在 0–10000 之间（明确填 0 表示无限循环，不可留空）'
  }
  const roundIvRaw = String(roundInterval.value ?? '').trim()
  const roundIv = roundIvRaw === '' ? NaN : Number(roundIvRaw)
  if (!Number.isFinite(roundIv) || roundIv < 0 || roundIv > 86400) {
    return '轮次间隔需在 0–86400 秒之间'
  }
  const dailyRaw = String(dailyLimitPerAccount.value ?? '').trim()
  const dailyLim = dailyRaw === '' ? 0 : Number(dailyRaw)
  if (!Number.isFinite(dailyLim) || dailyLim < 0 || dailyLim > 10000) {
    return '单号日上限需在 0–10000 条之间（0 表示不限）'
  }
  const slowRaw = String(slowmodeSkipSecs.value ?? '').trim()
  const slowVal = slowRaw === '' ? 0 : Number(slowRaw)
  if (!Number.isFinite(slowVal) || slowVal < 0 || slowVal > 86400) {
    return '慢速跳过阈值需在 0–86400 秒之间'
  }
  const maxVal =
    sendIntervalMax.value === '' || sendIntervalMax.value === null
      ? null
      : Number(sendIntervalMax.value)
  if (maxVal !== null) {
    if (!Number.isFinite(maxVal) || maxVal < 0 || maxVal > 86400) {
      return '发送间隔随机上限需在 0–86400 秒之间（留空表示固定间隔）'
    }
    if (maxVal > 0 && Math.floor(maxVal) < Math.floor(baseIv)) {
      return '发送间隔随机上限不能小于基础发送间隔'
    }
  }
  return null
}

function validateBroadcastContentClient(): string | null {
  if (mode.value === 'text') {
    if (!text.value.trim()) return '请输入要群发的文字内容'
  } else if (mode.value === 'photo') {
    if (uploadedImages.value.length === 0) return '请先上传至少一张群发配图'
  } else if (mode.value === 'document') {
    if (!uploadedMedia.value) return '请先上传要发送的视频、PDF 或文档附件'
  } else if (mode.value === 'forward') {
    if (!link.value.trim()) return '请输入要转发的频道或群组消息链接'
  } else if (mode.value === 'poll') {
    const q = pollQuestion.value.trim()
    if (!q) return '请填写投票问题标题'
    if (q.length > 255) return '投票问题长度不能超过 255 个字符单位'
    const { options: cleanOpts, correctIndex } = remapQuizCorrectOption(
      pollOptions.value,
      pollCorrectOption.value,
    )
    if (cleanOpts.length < 2) return '原生投票至少需要 2 个非空选项'
    if (cleanOpts.length > 10) return 'Telegram 原生投票最多支持 10 个选项'
    if (cleanOpts.some((o) => o.length > 100)) return '单个投票选项不能超过 100 个字符单位'
    if (new Set(cleanOpts.map((o) => o.toLowerCase())).size !== cleanOpts.length) {
      return '投票选项存在重复内容，请修改后再发送'
    }
    if (pollQuiz.value) {
      if (correctIndex === null || correctIndex < 0 || correctIndex >= cleanOpts.length) {
        return '知识问答模式请先指定一个非空的正确答案选项'
      }
      if (pollSolution.value.trim().length > 200) {
        return '知识问答解析说明不能超过 200 个字符单位'
      }
    }
  }
  if (mode.value !== 'forward' && mode.value !== 'poll') {
    if (textUtf16Len.value > textUtf16Limit.value) {
      return `主文案长度 (${textUtf16Len.value}) 超过 Telegram 上限（${textUtf16Limit.value} UTF-16），请精简后再发`
    }
    if (parseMode.value === 'html' && text.value.trim()) {
      const htmlIssue = checkTelegramHtmlTagBalance(text.value)
      if (htmlIssue) {
        return `主文案 HTML 标签语法异常：${htmlIssue}`
      }
    }
    if (parsedAltTexts.value.length > 50) {
      return `备用轮播文案最多支持 50 条（当前 ${parsedAltTexts.value.length} 条），请精简后再提交`
    }
    if (overLimitAltCount.value > 0) {
      return `有 ${overLimitAltCount.value} 条轮播候选文案超过 ${textUtf16Limit.value} 字符上限，请精简后再发`
    }
    if (parseMode.value === 'html') {
      for (let i = 0; i < parsedAltTexts.value.length; i++) {
        const altIssue = checkTelegramHtmlTagBalance(parsedAltTexts.value[i])
        if (altIssue) {
          return `备用轮播文案第 ${i + 1} 条 HTML 标签语法异常：${altIssue}`
        }
      }
    }
  }
  return null
}

function formatAutoDeleteLabel(secs: number): string {
  if (secs < 60) return `${secs} 秒`
  const m = Math.floor(secs / 60)
  const rem = secs % 60
  return rem === 0 ? `${m} 分钟` : `${m} 分 ${rem} 秒`
}

function removeBroadcastTarget(idx: number) {
  targets.value.splice(idx, 1)
}

async function createTask() {
  if (creatingTask.value) return
  if (uploadingImg.value || uploadingMedia.value || aiGeneratingVariants.value) {
    return toast('配图、附件上传或 AI 扩写尚未完成，请稍候再启动群发', 'info')
  }
  if (targets.value.length === 0) return toast('请先选择发送账号与已加入群组 / 频道', 'error')
  const contentErr = validateBroadcastContentClient()
  if (contentErr) return toast(contentErr, 'error')
  const timingErr = validateBroadcastTiming()
  if (timingErr) return toast(timingErr, 'error')
  const payload = buildBroadcastPayload()
  const roundText =
    payload.rounds === 0
      ? '无限循环，直到手动停止'
      : `${payload.rounds} 轮（共 ${payload.rounds * payload.targets.length} 条）`
  const intervalText =
    payload.interval_max && payload.interval_max > payload.interval
      ? `${payload.interval} ~ ${payload.interval_max} 秒随机`
      : `${payload.interval} 秒`
  const windowText =
    payload.active_start && payload.active_end
      ? `${payload.active_start} ~ ${payload.active_end}`
      : '全天运行'
  const slowText =
    payload.slowmode_skip_secs > 0
      ? `超过 ${payload.slowmode_skip_secs} 秒自动延后/跳过，本轮末尾复查`
      : '原地等待慢速结束'
  const extraFlags: string[] = []
  if (payload.shuffle_targets) extraFlags.push('每轮随机乱序')
  if (payload.delete_previous) extraFlags.push('覆盖发新删旧')
  if (payload.pin_after_send) extraFlags.push('发后静默置顶')
  if (payload.dedup_group_across_accounts) extraFlags.push('跨号同群防撞车轮发')
  if (payload.auto_delete_after_secs > 0) {
    extraFlags.push(`发后 ${formatAutoDeleteLabel(payload.auto_delete_after_secs)}定时自毁`)
  }
  if (payload.daily_limit_per_account > 0) extraFlags.push(`单号日上限 ${payload.daily_limit_per_account} 条`)
  if (payload.standby_tag) extraFlags.push(`热备池 #${payload.standby_tag}`)
  if (payload.alt_texts.length > 0) extraFlags.push(`多文案轮播 ${payload.alt_texts.length + 1} 套`)
  creatingTask.value = true
  try {
    const ok = await askConfirm({
      title: '确认创建并启动批量群发',
      message: `目标：${targetAccountsCount.value} 个账号、${payload.targets.length} 个群组/频道（并发 ${payload.concurrency} 号，单号故障自动隔离）\n轮数：${roundText}\n间隔：单条 ${intervalText} / 轮次 ${payload.round_interval} 秒\n活跃时段：${windowText}\n长慢速群处理：${slowText}\n失败自动退群：${payload.auto_leave ? '开启' : '关闭'}${extraFlags.length ? `\n增强策略：${extraFlags.join(' · ')}` : ''}`,
      confirmText: '立即启动群发',
    })
    if (!ok || isUnmounted) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveTargets = payload.targets.filter((t) => aliveIds.has(t.account_id))
    if (liveTargets.length === 0) {
      toast('所选群发目标对应的账号均已被移除，任务已取消', 'info')
      return
    }
    const task = await api.createBroadcastTask({ ...payload, targets: liveTargets })
    removeSessionDraft(DRAFT_KEY)
    if (isUnmounted) return
    draftCtrl.runSilently(() => {
      taskName.value = ''
    })
    toast('群发任务已创建并在后台运行', 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建群发任务失败', 'error')
  } finally {
    if (!isUnmounted) creatingTask.value = false
  }
}

function openScheduleModal() {
  if (isComposerBusy.value) {
    return toast('当前正在上传附件、扩写文案或提交任务，请稍候完成后再设定定时计划', 'info')
  }
  if (targets.value.length === 0) return toast('请先选择发送目标与文案后再设定定时任务', 'error')
  const contentErr = validateBroadcastContentClient()
  if (contentErr) return toast(contentErr, 'error')
  const timingErr = validateBroadcastTiming()
  if (timingErr) return toast(timingErr, 'error')
  schedName.value = (taskName.value.trim() || `定时群发 (${targets.value.length} 群)`).slice(0, 80)
  const next = new Date(Date.now() + 30 * 60000)
  const pad = (n: number) => String(n).padStart(2, '0')
  schedRunAt.value = `${next.getFullYear()}-${pad(next.getMonth() + 1)}-${pad(next.getDate())}T${pad(next.getHours())}:${pad(next.getMinutes())}`
  showSchedule.value = true
}

async function submitSchedule() {
  if (schedBusy.value) return
  if (uploadingImg.value || uploadingMedia.value || aiGeneratingVariants.value) {
    return toast('配图、附件上传或 AI 扩写尚未完成，请稍候再保存定时计划', 'info')
  }
  if (targets.value.length === 0) {
    return toast('发送目标已清空，请先选择发送目标后再保存定时计划', 'error')
  }
  if (schedKind.value === 'once') {
    if (!schedRunAt.value.trim()) {
      return toast('请选择计划启动时间', 'error')
    }
    const runTs = new Date(schedRunAt.value).getTime()
    if (!Number.isFinite(runTs) || runTs <= Date.now()) {
      return toast('单次计划启动时间需晚于当前时刻，请重新选择', 'error')
    }
  }
  if (schedKind.value === 'daily' && !schedDailyTime.value.trim()) {
    return toast('请选择每日启动时刻', 'error')
  }
  let jitterMins = 0
  if (schedKind.value === 'daily') {
    const rawJit = String(schedJitter.value ?? '').trim()
    const parsedJit = rawJit === '' ? 0 : Number(rawJit)
    if (!Number.isFinite(parsedJit) || parsedJit < 0 || parsedJit > 180) {
      return toast('随机抖动需在 0–180 分钟之间', 'error')
    }
    jitterMins = Math.floor(parsedJit)
  }
  const contentErr = validateBroadcastContentClient()
  if (contentErr) return toast(contentErr, 'error')
  const timingErr = validateBroadcastTiming()
  if (timingErr) return toast(timingErr, 'error')
  schedBusy.value = true
  try {
    const payload = {
      ...buildBroadcastPayload(),
      jitter_minutes: jitterMins,
      weekdays: schedKind.value === 'daily' ? [...schedWeekdays.value] : [],
    }
    await api.saveSchedule({
      name: schedName.value.trim() || '定时群发计划',
      job_type: 'broadcast',
      schedule_kind: schedKind.value,
      run_at: schedKind.value === 'once' ? schedRunAt.value.replace('T', ' ') : '',
      daily_time: schedKind.value === 'daily' ? schedDailyTime.value : '',
      enabled: true,
      payload,
    })
    await refreshSchedules()
    if (isUnmounted) return
    showSchedule.value = false
    toast('定时群发计划已保存，可在「任务恢复与定时」页面管理', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存定时计划失败', 'error')
  } finally {
    if (!isUnmounted) schedBusy.value = false
  }
}

const broadcastTasks = computed(() => store.tasks.filter((t) => t.kind === 'broadcast'))

const renamingTask = ref(false)
const taskActionBusy = ref(false)
const isTaskMutating = computed(() => taskActionBusy.value || renamingTask.value)

watch(
  () => store.tasks,
  (list) => {
    if (renameTarget.value && !list.some((t) => t.id === renameTarget.value?.id)) {
      renameTarget.value = null
    }
  },
)

async function submitRename() {
  if (isTaskMutating.value || !renameTarget.value || !renameTarget.value.name.trim()) return
  const cleanName = renameTarget.value.name.trim()
  if (Array.from(cleanName).length > 120) {
    return toast('任务名称不能超过 120 个字符', 'error')
  }
  renamingTask.value = true
  try {
    await api.renameTask(renameTarget.value.id, cleanName)
    if (isUnmounted) return
    renameTarget.value = null
    toast('任务名称已修改', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重命名失败', 'error')
  } finally {
    if (!isUnmounted) renamingTask.value = false
  }
}

async function stop(id: string) {
  if (isTaskMutating.value) return
  taskActionBusy.value = true
  try {
    await api.stopTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function resume(id: string) {
  if (isTaskMutating.value) return
  taskActionBusy.value = true
  try {
    await api.resumeTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function cloneTask(id: string) {
  if (isTaskMutating.value) return
  taskActionBusy.value = true
  try {
    const t = await api.cloneTask(id)
    if (isUnmounted) return
    toast('已克隆原任务参数并重新启动', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '克隆任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function retryFailed(id: string) {
  if (isTaskMutating.value) return
  taskActionBusy.value = true
  try {
    const t = await api.retryFailedTask(id)
    if (isUnmounted) return
    toast('已启动仅重试失败项（成功项自动跳过）', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重试失败项失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function del(id: string) {
  if (isTaskMutating.value) return
  taskActionBusy.value = true
  try {
    const ok = await askConfirm({
      title: '删除群发任务',
      message: '删除此群发任务记录？已发送的消息不会撤回。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- Composer Card -->
    <div class="card space-y-4 p-5">
      <div class="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">新建批量群发任务</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            单账号异常自动熔断隔离（其余健康账号继续发），支持多号并发、静默时段、富文本、无来源复制转发与多图轮播。
          </p>
        </div>
        <div class="flex items-center gap-2">
          <button class="btn btn-primary" :disabled="creatingTask" @click="pickerOpen = true">
            <FolderOpen class="h-3.5 w-3.5" />
            选择发送目标（已选 {{ targets.length }}）
          </button>
          <button
            v-if="hasDraftContent"
            class="btn btn-ghost btn-sm"
            :disabled="isComposerBusy"
            title="清空当前表单内容与暂存草稿"
            @click="clearBroadcastDraft"
          >
            清空草稿
          </button>
        </div>
      </div>

      <div v-if="targets.length > 0" class="surface-muted space-y-2 p-3 text-xs">
        <div class="flex flex-wrap items-center gap-1.5">
          <span class="tabular-nums font-semibold text-[var(--ink)]">
            已选 {{ targetAccountsCount }} 个账号、{{ targets.length }} 个目标：
          </span>
          <span
            v-for="(t, i) in targets.slice(0, 10)"
            :key="`${t.account_id}_${t.group_id}_${t.topic_id ?? 0}_${i}`"
            class="badge inline-flex items-center gap-1"
            :class="broadcastTargetWriteBlockReason(t) ? 'badge-red' : 'badge-blue'"
            :title="
              broadcastTargetWriteBlockReason(t)
                ? `近7日禁言/拒发：${broadcastTargetWriteBlockReason(t)}`
                : undefined
            "
          >
            <span>
              {{ t.account_label }} → {{ t.group_title }}<template v-if="t.topic_id && Number(t.topic_id) > 0 && Number.isFinite(Number(t.topic_id))"> #{{ Math.floor(Number(t.topic_id)) }}</template>
            </span>
            <span v-if="broadcastTargetWriteBlockReason(t)" class="text-[10px] font-semibold">禁言</span>
            <button
              type="button"
              class="cursor-pointer rounded-full opacity-70 transition-opacity hover:opacity-100"
              title="移除此目标"
              @click="removeBroadcastTarget(i)"
            >
              <X class="h-3 w-3" />
            </button>
          </span>
          <span v-if="targets.length > 10" class="text-[var(--muted)]">…等共 {{ targets.length }} 个</span>
          <div class="ml-auto flex flex-wrap items-center gap-2">
            <div v-if="store.role !== 'support'" class="relative">
              <button
                type="button"
                class="btn btn-xs"
                :disabled="creatingTask"
                title="将当前已挑选/预检好的净目标列表一键转交至 7×24 频道搬运或账号角色矩阵"
                @click.stop="handoffMenuOpen = !handoffMenuOpen"
              >
                <ArrowRightLeft class="h-3.5 w-3.5 text-[var(--accent)]" />
                <span>转交模块</span>
                <ChevronDown class="h-3 w-3 opacity-65" />
              </button>
              <div
                v-if="handoffMenuOpen"
                class="fixed inset-0 z-20"
                @click="handoffMenuOpen = false"
              ></div>
              <div
                v-if="handoffMenuOpen"
                class="absolute right-0 z-30 mt-1 w-52 overflow-hidden rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
              >
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="handoffBroadcastTargets('relay_targets')"
                >
                  <span>转交频道搬运 · 发布群</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="handoffBroadcastTargets('relay_sources')"
                >
                  <span>转交频道搬运 · 监听源</span>
                </button>
                <div class="my-0.5 border-t border-[var(--line-subtle)]"></div>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="handoffBroadcastTargets('role_engager')"
                >
                  <span>转交账号角色 · 气氛活跃群</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="handoffBroadcastTargets('role_collector')"
                >
                  <span>转交账号角色 · 早报发布群</span>
                </button>
              </div>
            </div>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="savingQuickPreset || creatingTask"
              title="将当前（或预检剔除坏群后的）净目标列表一键保存为可复用目标组预设"
              @click="openQuickPresetBar"
            >
              <Bookmark class="h-3.5 w-3.5 text-[var(--accent)]" />
              存为预设
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="prechecking || creatingTask"
              title="秒级检测失效号、单号日配额触顶、缓存禁言群及跨号同群撞车风险"
              @click="runBroadcastPrecheck"
            >
              <ShieldCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
              {{ prechecking ? '预检中…' : '起跑前健康预检' }}
            </button>
            <button
              type="button"
              class="text-xs font-medium text-[var(--accent)] hover:underline"
              @click="showTopicEditor = !showTopicEditor"
            >
              {{ showTopicEditor ? '收起话题 ID 配置' : 'Forum 子话题 ID 配置' }}
            </button>
          </div>
        </div>

        <div
          v-if="writeBlockedBroadcastTargets.length > 0"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-rose-300/75 bg-rose-50/85 px-2.5 py-1.5 text-[11.5px] text-rose-800 dark:border-rose-500/35 dark:bg-rose-500/12 dark:text-rose-200"
        >
          <span class="flex items-center gap-1.5">
            <AlertTriangle class="h-3.5 w-3.5 shrink-0 text-rose-600 dark:text-rose-400" />
            <span>
              检测到 <strong>{{ writeBlockedBroadcastTargets.length }}</strong> 个已选群发目标命中近 7 日禁言/拒发账本，发送极易失败或触发风控。
            </span>
          </span>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs !border-rose-300 !text-rose-700 dark:!border-rose-500/40 dark:!text-rose-300"
              @click="removeWriteBlockedBroadcastTargets"
            >
              一键剔除禁言目标 ({{ writeBlockedBroadcastTargets.length }})
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              @click="jumpToWriteBlockedDirectory"
            >
              排查禁言群 →
            </button>
          </div>
        </div>

        <div
          v-if="showQuickSavePreset"
          class="flex flex-wrap items-center gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-2"
        >
          <span class="text-[11px] font-medium text-[var(--ink-secondary)]">保存为目标组预设：</span>
          <input
            v-model="quickPresetName"
            maxlength="80"
            class="input !h-7 min-w-[200px] flex-1 !py-0.5 text-xs"
            placeholder="例如：Web3 高活净可发群组"
            @keydown.enter.prevent="submitQuickSavePreset"
          />
          <button
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="savingQuickPreset || !quickPresetName.trim()"
            @click="submitQuickSavePreset"
          >
            {{ savingQuickPreset ? '保存中…' : `确认保存 (${targets.length}群)` }}
          </button>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="savingQuickPreset"
            @click="showQuickSavePreset = false"
          >
            取消
          </button>
        </div>

        <div
          v-if="precheckResult"
          class="space-y-2 rounded-[8px] border p-2.5 text-xs"
          :class="
            precheckResult.blocking_count > 0
              ? 'border-rose-300/70 bg-rose-50/70 dark:border-rose-500/35 dark:bg-rose-500/10'
              : precheckResult.warning_count > 0
                ? 'border-amber-300/70 bg-amber-50/70 dark:border-amber-500/35 dark:bg-amber-500/10'
                : 'border-emerald-300/70 bg-emerald-50/70 dark:border-emerald-500/35 dark:bg-emerald-500/10'
          "
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex flex-wrap items-center gap-2">
              <ShieldCheck
                v-if="precheckResult.blocking_count === 0"
                class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400"
              />
              <AlertTriangle v-else class="h-3.5 w-3.5 text-rose-600 dark:text-rose-400" />
              <span class="font-semibold text-[var(--ink)]">
                预检结果：健康可发 {{ precheckResult.healthy_ready }} / {{ precheckResult.total_targets }}
              </span>
              <span v-if="precheckResult.blocking_count > 0" class="badge badge-red tabular-nums">
                阻断异常 {{ precheckResult.blocking_count }}
              </span>
              <span v-if="precheckResult.warning_count > 0" class="badge badge-amber tabular-nums">
                风险提醒 {{ precheckResult.warning_count }}
              </span>
              <button
                v-if="precheckResult.issues.length > 0"
                type="button"
                class="text-[11px] font-medium text-[var(--accent)] underline underline-offset-2"
                @click="showPrecheckIssues = !showPrecheckIssues"
              >
                {{ showPrecheckIssues ? '收起明细' : `查看 ${precheckResult.issues.length} 条明细` }}
              </button>
            </div>
            <div class="flex flex-wrap items-center gap-1.5">
              <button
                v-if="precheckResult.blocking_count > 0"
                type="button"
                class="btn btn-danger btn-xs"
                @click="pruneBlockedBroadcastTargets"
              >
                一键剔除 {{ precheckResult.blocking_count }} 个不可发目标
              </button>
              <button
                v-if="precheckResult.duplicate_collisions > 0 && !dedupGroupAcrossAccounts"
                type="button"
                class="btn btn-xs"
                @click="enableCrossDedupFromPrecheck"
              >
                开启跨号同群防撞车
              </button>
            </div>
          </div>
          <div
            v-if="showPrecheckIssues && precheckResult.issues.length > 0"
            class="max-h-40 divide-y divide-[var(--line-subtle)]/60 overflow-y-auto rounded bg-[var(--surface)] px-2.5 py-1 text-[11px]"
          >
            <div
              v-for="(iss, ii) in precheckResult.issues"
              :key="`${iss.index}_${iss.code}_${ii}`"
              class="flex flex-wrap items-center justify-between gap-2 py-1"
            >
              <div class="min-w-0 flex-1">
                <span
                  class="mr-1.5 inline-block rounded px-1 py-0.2 text-[10px] font-semibold"
                  :class="
                    iss.severity === 'error'
                      ? 'bg-rose-500/15 text-rose-700 dark:text-rose-300'
                      : 'bg-amber-500/15 text-amber-800 dark:text-amber-300'
                  "
                >
                  {{ iss.severity === 'error' ? '阻断' : '提醒' }}
                </span>
                <span class="font-medium text-[var(--ink)]">
                  {{ iss.account_label }} → {{ iss.group_title }}
                </span>
                <span class="ml-1.5 text-[var(--muted)]">· {{ iss.reason }}</span>
              </div>
            </div>
          </div>
        </div>
        <div v-if="showTopicEditor" class="grid max-h-56 grid-cols-1 gap-1.5 overflow-y-auto border-t border-[var(--line-subtle)] pt-2 sm:grid-cols-2">
          <div
            v-for="(t, idx) in targets"
            :key="`${t.account_id}_${t.group_id}_${idx}`"
            class="flex flex-wrap items-center justify-between gap-1.5 rounded bg-[var(--surface)] px-2.5 py-1.5"
          >
            <span class="min-w-0 flex-1 truncate text-[var(--ink)]" :title="`${t.account_label} → ${t.group_title}`">
              {{ t.account_label }} → {{ t.group_title }}
            </span>
            <div class="flex shrink-0 items-center gap-1.5">
              <template v-if="forumTopicsCache[topicCacheKey(t)]?.is_forum && forumTopicsCache[topicCacheKey(t)].topics.length > 0">
                <AppSelect
                  :model-value="t.topic_id && Number(t.topic_id) > 0 ? String(Math.floor(Number(t.topic_id))) : ''"
                  :options="forumTopicOptionsFor(t)"
                  size="xs"
                  fit
                  :menu-min-width="190"
                  @update:model-value="(val) => { t.topic_id = val ? Number(val) : null }"
                />
              </template>
              <span
                v-else-if="forumTopicsCache[topicCacheKey(t)] && !forumTopicsCache[topicCacheKey(t)].is_forum"
                class="text-[10.5px] text-[var(--muted)]"
              >
                普通群
              </span>
              <input
                v-else
                v-model.number="t.topic_id"
                type="number"
                min="1"
                class="input tabular-nums !w-20 !py-0.5 !text-xs"
                placeholder="话题ID"
                title="Telegram 话题群（Forum）的子话题 ID，留空发往默认通用区"
              />
              <button
                type="button"
                class="btn btn-xs !px-2 !py-0.5 !text-[10.5px]"
                :disabled="loadingTopicsKey === topicCacheKey(t)"
                title="从 Telegram 实时拉取该群组的 Forum 子话题列表，免手输数字 ID"
                @click="fetchTopicsForTarget(t)"
              >
                {{ loadingTopicsKey === topicCacheKey(t) ? '读取中…' : '读取话题' }}
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- Segmented Send Mode + Name -->
      <div class="grid grid-cols-1 gap-3.5 md:grid-cols-12">
        <div class="md:col-span-7">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">发送模式</label>
          <div class="segmented w-full overflow-x-auto">
            <button
              v-for="m in [
                { k: 'text', l: '文字 / 富文本' },
                { k: 'forward', l: '转发频道' },
                { k: 'photo', l: '图片配文' },
                { k: 'document', l: '视频 / 文件' },
                { k: 'poll', l: '原生投票' },
              ]"
              :key="m.k"
              type="button"
              :disabled="uploadingImg || uploadingMedia || creatingTask"
              class="segmented-btn flex-1 whitespace-nowrap disabled:opacity-50"
              :class="mode === m.k ? 'segmented-btn-active' : ''"
              @click="mode = m.k as any"
            >
              {{ m.l }}
            </button>
          </div>
        </div>
        <div class="md:col-span-5">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（可选）</label>
          <input v-model="taskName" maxlength="80" class="input" placeholder="留空自动生成，例如：群发任务 12:30:00" />
        </div>
      </div>

      <!-- Timing, Concurrency & Active Time Window -->
      <div class="grid grid-cols-2 gap-3.5 sm:grid-cols-3 lg:grid-cols-6">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单条间隔（秒）</label>
          <input v-model.number="sendInterval" type="number" min="1" max="86400" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机上限（选填）</label>
          <input
            v-model="sendIntervalMax"
            type="number"
            min="1"
            max="86400"
            class="input tabular-nums"
            placeholder="例如 25"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">轮数（0=无限）</label>
          <input v-model.number="rounds" type="number" min="0" max="10000" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">轮次等待（秒）</label>
          <input v-model.number="roundInterval" type="number" min="0" max="86400" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">多号并发数（1–5）</label>
          <AppSelect
            v-model="concurrency"
            :options="[
              { value: 1, label: '1 并发', hint: '串行最稳妥' },
              { value: 2, label: '2 号并发' },
              { value: 3, label: '3 号并发' },
              { value: 4, label: '4 号并发' },
              { value: 5, label: '5 号并发' },
            ]"
            :menu-min-width="148"
            tabular
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">活跃时段（留空全天）</label>
          <div class="flex items-center gap-1">
            <input v-model="activeStart" type="time" class="input !px-1.5 !text-xs" title="开始发送时间" />
            <span class="text-xs text-[var(--muted)]">~</span>
            <input v-model="activeEnd" type="time" class="input !px-1.5 !text-xs" title="停止休眠时间" />
          </div>
        </div>
      </div>

      <!-- Content area -->
      <div v-if="mode === 'text'" class="space-y-2">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <label class="text-xs font-medium text-[var(--ink-secondary)]">
            发送文字（支持 Spintax 与 <code v-pre>{{group_title}}</code> / <code v-pre>{{date}}</code> / <code v-pre>{{time}}</code>）
          </label>
          <div class="flex items-center gap-2 text-xs">
            <button
              type="button"
              class="btn btn-xs text-[var(--accent)]"
              :disabled="isComposerBusy || !text.trim()"
              title="借助大模型将主文案一键扩写为 3 套不同表达的防重变体，自动填入下方轮播池"
              @click="generateAiAltVariants"
            >
              <Sparkles class="h-3 w-3" :class="aiGeneratingVariants ? 'animate-spin' : ''" />
              {{ aiGeneratingVariants ? 'AI 扩写中…' : 'AI 生成防重变体' }}
            </button>
            <button
              type="button"
              class="text-xs text-[var(--accent)] hover:underline"
              @click="showAltTexts = !showAltTexts"
            >
              {{ showAltTexts ? '隐藏多文案轮播池' : `多文案轮播池${parsedAltTexts.length ? ` (+${parsedAltTexts.length})` : ''}` }}
            </button>
            <span class="text-[var(--muted)]">格式：</span>
            <AppSelect
              v-model="parseMode"
              :options="[
                { value: 'plain', label: '纯文本' },
                { value: 'markdown', label: 'Markdown（**加粗** / [链接](url)）' },
                { value: 'html', label: 'HTML（<b>加粗</b> / <a href>）' },
              ]"
              size="xs"
              fit
              align="right"
              :menu-min-width="230"
            />
          </div>
        </div>
        <MessageTemplateBar v-model="text" category="broadcast" :parse-mode="parseMode" />
        <textarea v-model="text" rows="4" class="textarea" placeholder="请输入要群发的公告或消息内容，支持 {词A|词B} 随机化与 {{group_title}} 变量…"></textarea>
        <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums">
          <span v-if="overLimitAltCount > 0" class="font-medium text-rose-600 dark:text-rose-400">
            轮播池中有 {{ overLimitAltCount }} 条备选文案超过 {{ textUtf16Limit }} 字符单位上限
          </span>
          <span v-else class="text-[var(--muted)]">Telegram 单条文字硬上限 4096 UTF-16 单位（部分 Emoji 占 2 单位）</span>
          <span :class="textCounterClass">{{ textUtf16Len }} / {{ textUtf16Limit }}</span>
        </div>
        <div v-if="showAltTexts" class="space-y-1">
          <label class="block text-xs text-[var(--muted)]">
            备用轮播文案池（选填，用单独一行 <code>---</code> 分隔多套文案；发往不同群组/轮次自动轮换防同质化风控）
          </label>
          <textarea
            v-model="altTextsRaw"
            rows="3"
            class="textarea text-xs"
            placeholder="第二套群发文案内容…&#10;---&#10;第三套群发文案内容…"
          ></textarea>
        </div>
      </div>
      <div v-else-if="mode === 'poll'" class="space-y-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-4">
        <div>
          <div class="mb-1 flex items-center justify-between text-xs">
            <label class="font-medium text-[var(--ink-secondary)]">
              投票问题标题（支持 Spintax 与 <code v-pre>{{group_title}}</code> / <code v-pre>{{date}}</code>）
            </label>
            <span
              class="tabular-nums text-[11px]"
              :class="pollQuestion.length > 255 ? 'font-semibold text-rose-600' : 'text-[var(--muted)]'"
            >
              {{ pollQuestion.length }} / 255
            </span>
          </div>
          <input
            v-model="pollQuestion"
            maxlength="255"
            class="input !bg-[var(--surface)]"
            placeholder="例如：大家最期待下期分享哪个主题？"
          />
        </div>

        <div class="space-y-1.5">
          <div class="flex items-center justify-between text-xs">
            <span class="font-medium text-[var(--ink-secondary)]">
              投票选项（2–10 项{{ pollQuiz ? '，请勾选左侧单选框标记正确答案' : '' }}）
            </span>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="pollOptions.length >= 10"
              @click="addPollOption"
            >
              + 添加选项 ({{ pollOptions.length }}/10)
            </button>
          </div>
          <div
            v-for="(_opt, idx) in pollOptions"
            :key="idx"
            class="flex items-center gap-2"
          >
            <input
              v-if="pollQuiz"
              type="radio"
              name="bc_poll_correct"
              :checked="pollCorrectOption === idx"
              title="设为正确答案"
              @change="pollCorrectOption = idx"
            />
            <span class="mono w-5 text-center text-[11px] text-[var(--muted)]">{{ idx + 1 }}.</span>
            <input
              v-model="pollOptions[idx]"
              maxlength="100"
              class="input flex-1 !bg-[var(--surface)] !py-1.5 text-xs"
              :placeholder="`选项 ${idx + 1}（最多 100 字）`"
            />
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="pollOptions.length <= 2"
              title="移除此选项"
              @click="removePollOption(idx)"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
        </div>

        <div class="flex flex-wrap items-center gap-4 pt-1 text-xs text-[var(--ink-secondary)]">
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="pollPublicVoters" type="checkbox" />
            <span>公开投票人（非匿名；广播频道自动匿名）</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5" :class="pollQuiz ? 'opacity-50' : ''">
            <input v-model="pollMultipleChoice" type="checkbox" :disabled="pollQuiz" />
            <span>允许多选</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 font-medium text-[var(--accent)]">
            <input v-model="pollQuiz" type="checkbox" />
            <span>知识问答模式（Quiz）</span>
          </label>
        </div>

        <div v-if="pollQuiz">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            答案解析说明（选填，答题后弹出，最多 200 字）
          </label>
          <input
            v-model="pollSolution"
            maxlength="200"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="例如：正确答案是 A，因为 Telegram 原生投票互动率最高！"
          />
        </div>
      </div>
      <div v-else-if="mode === 'forward'" class="space-y-2.5">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单条频道消息链接</label>
          <input v-model="link" class="input mono" placeholder="https://t.me/channelname/123 或 https://t.me/c/123456789/12" />
          <p class="mt-1 text-xs text-[var(--muted)]">转发保留原消息格式；链接需含消息编号，私有频道需对应账号已加入。</p>
        </div>
        <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink)]">
          <input type="checkbox" v-model="dropAuthor" />
          <span>无来源复制转发（隐藏「转发自 xxx 频道」头部，呈现为原生消息）</span>
        </label>
      </div>
      <div v-else-if="mode === 'document'" class="space-y-3">
        <div class="flex flex-wrap items-center gap-3">
          <div
            v-if="uploadedMedia"
            class="flex items-center gap-2.5 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs"
          >
            <FileUp class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <div class="font-medium text-[var(--ink)]">{{ uploadedMedia.filename }}</div>
              <div class="tabular-nums text-[11px] text-[var(--muted)]">
                {{ (uploadedMedia.size / 1024 / 1024).toFixed(2) }} MB ·
                {{ uploadedMedia.is_video ? '视频内联播放 + copy_media 极速复用' : '文档附件 + copy_media 复用' }}
              </div>
            </div>
            <button
              type="button"
              class="ml-1 inline-flex h-5 w-5 items-center justify-center rounded bg-black/10 text-[var(--ink)] hover:bg-black/20 disabled:opacity-45 dark:bg-white/10 dark:hover:bg-white/20"
              :disabled="uploadingMedia || creatingTask"
              title="移除附件"
              @click="uploadedMedia = null"
            >
              <X class="h-3 w-3" />
            </button>
          </div>
          <label class="dropzone flex min-w-[240px] flex-1 cursor-pointer flex-col justify-center px-4 py-4">
            <span class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
              <FileUp class="h-4 w-4 text-[var(--muted)]" />
              {{
                uploadingMedia
                  ? '附件上传中…'
                  : uploadedMedia
                    ? '点击更换视频 / PDF / 文档附件（最大 25MB）'
                    : '点击上传 MP4 视频、PDF 报价单或压缩包（最大 25MB，多群自动秒复用）'
              }}
            </span>
            <input
              type="file"
              accept="video/*,audio/*,.pdf,.zip,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.txt"
              class="hidden"
              :disabled="uploadingMedia"
              @change="onUploadMedia"
            />
          </label>
        </div>
        <div class="flex flex-wrap items-center justify-between gap-2">
          <MessageTemplateBar v-model="text" category="broadcast" :parse-mode="parseMode" />
          <div class="flex flex-wrap items-center gap-2.5">
            <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
              <input v-model="mediaSpoiler" type="checkbox" />
              <span>剧透模糊遮罩 (Spoiler)</span>
            </label>
            <button
              type="button"
              class="btn btn-xs text-[var(--accent)]"
              :disabled="isComposerBusy || !text.trim()"
              @click="generateAiAltVariants"
            >
              <Sparkles class="h-3 w-3" :class="aiGeneratingVariants ? 'animate-spin' : ''" />
              {{ aiGeneratingVariants ? 'AI 扩写中…' : 'AI 扩写配文' }}
            </button>
            <button
              type="button"
              class="text-xs text-[var(--accent)] hover:underline"
              @click="showAltTexts = !showAltTexts"
            >
              {{ showAltTexts ? '隐藏多配文轮播' : `多配文轮播${parsedAltTexts.length ? ` (+${parsedAltTexts.length})` : ''}` }}
            </button>
            <AppSelect
              v-model="parseMode"
              :options="[
                { value: 'plain', label: '纯文本配文' },
                { value: 'markdown', label: 'Markdown 配文' },
                { value: 'html', label: 'HTML 配文' },
              ]"
              size="xs"
              fit
              align="right"
            />
          </div>
        </div>
        <textarea v-model="text" rows="3" class="textarea" placeholder="视频/文档附带说明文字（选填，最多 1024 字符单位，支持 Spintax 与 {{group_title}}）"></textarea>
        <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums">
          <span v-if="overLimitAltCount > 0" class="font-medium text-rose-600 dark:text-rose-400">
            轮播池中有 {{ overLimitAltCount }} 条备选配文超过 1024 字符单位上限
          </span>
          <span v-else class="text-[var(--muted)]">附件配文上限 1024 UTF-16 单位</span>
          <span :class="textCounterClass">{{ textUtf16Len }} / {{ textUtf16Limit }}</span>
        </div>
        <div v-if="showAltTexts" class="space-y-1">
          <label class="block text-xs text-[var(--muted)]">
            备用配文轮播池（用单独一行 <code>---</code> 分隔多套配文）
          </label>
          <textarea
            v-model="altTextsRaw"
            rows="3"
            class="textarea text-xs"
            placeholder="备用配文 A…&#10;---&#10;备用配文 B…"
          ></textarea>
        </div>
      </div>
      <div v-else class="space-y-3">
        <div class="flex flex-wrap items-center gap-3">
          <div
            v-for="(img, idx) in uploadedImages"
            :key="img.path"
            class="relative h-20 w-20 shrink-0 overflow-hidden rounded-[6px] bg-[var(--surface-alt)]"
          >
            <img :src="img.preview" alt="群发配图预览" class="h-full w-full object-cover" />
            <button
              type="button"
              class="absolute right-1 top-1 inline-flex h-5 w-5 items-center justify-center rounded bg-black/65 text-white hover:bg-black disabled:opacity-45"
              :disabled="uploadingImg || creatingTask"
              title="移除该图"
              @click="removeImage(idx)"
            >
              <X class="h-3 w-3" />
            </button>
          </div>
          <label class="dropzone flex min-w-[240px] flex-1 cursor-pointer flex-col justify-center px-4 py-4">
            <span class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
              <ImagePlus class="h-4 w-4 text-[var(--muted)]" />
              {{ uploadingImg ? '图片上传中…' : '点击选择单张或多张配图（支持单图轮换或合并相册组发送）' }}
            </span>
            <input type="file" multiple accept="image/*" class="hidden" :disabled="uploadingImg" @change="onUploadPhotos" />
          </label>
        </div>
        <div
          v-if="uploadedImages.length > 0"
          class="flex flex-wrap items-center justify-between gap-2.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/65 px-3 py-2 text-xs"
        >
          <div v-if="uploadedImages.length >= 2" class="flex flex-wrap items-center gap-2">
            <span class="font-medium text-[var(--ink-secondary)]">多图发送方式：</span>
            <div class="segmented">
              <button
                type="button"
                class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
                :class="{ 'segmented-btn-active': !sendAsAlbum }"
                @click="sendAsAlbum = false"
              >
                单图轮播防重
              </button>
              <button
                type="button"
                class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
                :class="{ 'segmented-btn-active': sendAsAlbum }"
                @click="sendAsAlbum = true"
              >
                合并为相册组 (一次发 {{ Math.min(10, uploadedImages.length) }} 张)
              </button>
            </div>
          </div>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="mediaSpoiler" type="checkbox" />
            <span>剧透模糊遮罩（Spoiler，点击图片才展开）</span>
          </label>
        </div>
        <div class="flex flex-wrap items-center justify-between gap-2">
          <MessageTemplateBar v-model="text" category="broadcast" :parse-mode="parseMode" />
          <div class="flex items-center gap-2">
            <button
              type="button"
              class="btn btn-xs text-[var(--accent)]"
              :disabled="isComposerBusy || !text.trim()"
              title="借助大模型将配文一键扩写为 3 套不同表达的防重变体"
              @click="generateAiAltVariants"
            >
              <Sparkles class="h-3 w-3" :class="aiGeneratingVariants ? 'animate-spin' : ''" />
              {{ aiGeneratingVariants ? 'AI 扩写中…' : 'AI 扩写配文' }}
            </button>
            <button
              type="button"
              class="text-xs text-[var(--accent)] hover:underline"
              @click="showAltTexts = !showAltTexts"
            >
              {{ showAltTexts ? '隐藏多配文轮播' : `多配文轮播${parsedAltTexts.length ? ` (+${parsedAltTexts.length})` : ''}` }}
            </button>
            <AppSelect
              v-model="parseMode"
              :options="[
                { value: 'plain', label: '纯文本配文' },
                { value: 'markdown', label: 'Markdown 配文' },
                { value: 'html', label: 'HTML 配文' },
              ]"
              size="xs"
              fit
              align="right"
            />
          </div>
        </div>
        <textarea v-model="text" rows="3" class="textarea" placeholder="图片配文（选填，最多 1024 字符单位，支持 {词A|词B} 与 {{group_title}} 变量）"></textarea>
        <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums">
          <span v-if="overLimitAltCount > 0" class="font-medium text-rose-600 dark:text-rose-400">
            轮播池中有 {{ overLimitAltCount }} 条备选配文超过 1024 字符单位上限
          </span>
          <span v-else class="text-[var(--muted)]">
            已上传 {{ uploadedImages.length }} / 12 张配图 · 配文上限 1024 UTF-16 单位
          </span>
          <span :class="textCounterClass">{{ textUtf16Len }} / {{ textUtf16Limit }}</span>
        </div>
        <div v-if="showAltTexts" class="space-y-1">
          <label class="block text-xs text-[var(--muted)]">
            备用配文轮播池（用单独一行 <code>---</code> 分隔多套配文）
          </label>
          <textarea
            v-model="altTextsRaw"
            rows="3"
            class="textarea text-xs"
            placeholder="备用配文 A…&#10;---&#10;备用配文 B…"
          ></textarea>
        </div>
      </div>

      <!-- Collapsible Advanced Anti-Ban & Delivery Strategy Panel -->
      <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/70">
        <button
          type="button"
          class="flex w-full flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-left text-xs transition-colors hover:bg-[var(--surface-hover)]/60"
          @click="showAdvancedStrategy = !showAdvancedStrategy"
        >
          <span class="inline-flex items-center gap-1.5 font-medium text-[var(--ink)]">
            <SlidersHorizontal class="h-3.5 w-3.5 text-[var(--accent)]" />
            <span>高级风控与发送策略</span>
            <span class="tabular-nums text-[11px] font-normal text-[var(--muted)]">
              ({{ activeStrategySummaryChips.length }} 项生效)
            </span>
          </span>
          <div class="flex flex-wrap items-center gap-1.5">
            <span
              v-for="chip in activeStrategySummaryChips.slice(0, 5)"
              :key="chip"
              class="badge badge-gray !text-[10.5px]"
            >
              {{ chip }}
            </span>
            <span v-if="activeStrategySummaryChips.length > 5" class="text-[11px] text-[var(--muted)]">
              +{{ activeStrategySummaryChips.length - 5 }}
            </span>
            <span class="inline-flex items-center gap-0.5 pl-1 text-[11.5px] font-medium text-[var(--accent)]">
              {{ showAdvancedStrategy ? '收起配置' : '展开配置' }}
              <ChevronUp v-if="showAdvancedStrategy" class="h-3.5 w-3.5" />
              <ChevronDown v-else class="h-3.5 w-3.5" />
            </span>
          </div>
        </button>

        <div
          v-if="showAdvancedStrategy"
          class="space-y-3 border-t border-[var(--line-subtle)] px-3.5 py-3 text-xs text-[var(--ink-secondary)]"
        >
          <div class="flex flex-wrap items-center gap-x-4 gap-y-2">
            <label class="flex cursor-pointer items-center gap-1.5">
              <input type="checkbox" v-model="shuffleTargets" />
              <span>每轮随机打乱发群顺序</span>
            </label>
            <label
              class="flex cursor-pointer items-center gap-1.5"
              title="开启后新一轮发送成功后自动撤回本账号上一轮发在该群的旧消息（多图相册自动整组撤回），防止刷屏被踢"
            >
              <input type="checkbox" v-model="deletePrevious" />
              <span>覆盖式群发（发新删旧）</span>
            </label>
            <label
              class="flex cursor-pointer items-center gap-1.5"
              title="在拥有管理员/置顶权限的群组或频道发送成功后，自动静默置顶该条消息（无权限群自动跳过不报错）"
            >
              <input type="checkbox" v-model="pinAfterSend" />
              <span>发后自动置顶</span>
            </label>
            <label
              class="flex cursor-pointer items-center gap-1.5"
              title="开启后同一群组每轮仅由 1 个覆盖健康号发送，多轮时自动轮换下一覆盖号，避免多号同群刷屏招举报"
            >
              <input type="checkbox" v-model="dedupGroupAcrossAccounts" />
              <span>跨号同群防撞车</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input type="checkbox" v-model="autoLeave" />
              <span>失败/禁言自动退群</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5" title="发送包含 URL 的消息时不展开大卡片预览">
              <input type="checkbox" v-model="noWebpage" />
              <span>关闭链接预览</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5" title="以无声通知发送（夜间或敏感群组防打扰）">
              <input type="checkbox" v-model="silent" />
              <span>静默推送</span>
            </label>
          </div>

          <div class="flex flex-wrap items-center gap-x-4 gap-y-2 border-t border-[var(--line-subtle)]/70 pt-2.5">
            <label class="flex items-center gap-1.5" title="广告曝光指定时间后自动异步撤回，不留广告痕迹大幅降低被举报概率">
              <span>定时自毁</span>
              <AppSelect
                v-model="autoDeleteAfterSecs"
                :options="[
                  { value: 0, label: '不自动撤回' },
                  { value: 180, label: '3 分钟后撤回' },
                  { value: 300, label: '5 分钟后撤回' },
                  { value: 600, label: '10 分钟后撤回' },
                  { value: 1800, label: '30 分钟后撤回' },
                  { value: 3600, label: '60 分钟后撤回' },
                ]"
                size="xs"
                fit
              />
            </label>
            <label
              class="flex items-center gap-1.5"
              title="单账号每日群发总条数上限（跨任务持久化计数）；填 0 表示不限制"
            >
              <span>单号日上限</span>
              <input
                v-model.number="dailyLimitPerAccount"
                type="number"
                min="0"
                max="10000"
                class="input tabular-nums !w-20 !py-1 !text-xs"
              />
              <span class="text-[var(--muted)]">条（0=不限）</span>
            </label>
            <label
              class="flex flex-wrap items-center gap-1.5"
              title="多轮/循环群发遇到某账号封禁或受限熔断时，下轮自动从热备标签池拉起未用健康号接管其群组"
            >
              <span>掉号热备池</span>
              <AppSelect v-model="standbyTag" :options="standbyTagOptions" size="xs" fit />
              <span
                v-if="broadcastStandbyReserve.tag"
                class="badge !px-1.5 !py-0 !text-[10px] tabular-nums"
                :class="broadcastStandbyReserve.depleted ? 'badge-red' : 'badge-green'"
                :title="
                  broadcastStandbyReserve.depleted
                    ? '该标签下所有健康号均已在当前群发目标中占用或已失效，掉号时无替补可用'
                    : `除当前已用账号外，该热备池仍有 ${broadcastStandbyReserve.unassignedHealthy} 个可用健康号待命`
                "
              >
                {{
                  broadcastStandbyReserve.depleted
                    ? '0 可替补（已枯竭）'
                    : `余 ${broadcastStandbyReserve.unassignedHealthy} 号可替补`
                }}
              </span>
            </label>
            <label
              class="flex items-center gap-1.5"
              title="单个群组慢速模式等待超过该秒数时先发其余群，本轮末尾自动复查补发；填 0 表示始终原地等待"
            >
              <span>慢速跳过</span>
              <input
                v-model.number="slowmodeSkipSecs"
                type="number"
                min="0"
                max="86400"
                class="input tabular-nums !w-20 !py-1 !text-xs"
              />
              <span class="text-[var(--muted)]">秒</span>
            </label>
          </div>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-3 pt-0.5">
        <div>
          <span
            v-if="broadcastEstimateSummary"
            class="inline-flex items-center rounded-[5px] bg-[var(--surface-alt)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--ink-secondary)] tabular-nums"
          >
            {{ broadcastEstimateSummary }}
          </span>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            class="btn"
            :disabled="healthyAccounts.length === 0 || isComposerBusy"
            title="发 1 条完整渲染效果到自己账号的「收藏夹 (Saved Messages)」，先验排版/配图/视频再批量群发"
            @click="openTestSendModal"
          >
            <Eye class="h-3.5 w-3.5 text-[var(--accent)]" />
            收藏夹预览
          </button>
          <button class="btn" :disabled="targets.length === 0 || isComposerBusy" @click="openScheduleModal">
            <CalendarClock class="h-3.5 w-3.5" />
            加入定时计划
          </button>
          <button
            class="btn btn-primary"
            :disabled="targets.length === 0 || isComposerBusy"
            @click="createTask"
          >
            <Send class="h-3.5 w-3.5" />
            {{ creatingTask ? '创建中…' : '立即启动群发' }}
          </button>
        </div>
      </div>
    </div>

    <!-- Broadcast Tasks Table -->
    <div class="card overflow-hidden">
      <div class="border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          群发任务列表 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ broadcastTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>成功 / 失败 / 跳过</th>
              <th>当前进度与倒计时</th>
              <th>创建时间</th>
              <th class="w-80 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="broadcastTasks.length === 0">
              <td colspan="6" class="py-10 text-center text-xs text-[var(--muted)]">暂无群发任务</td>
            </tr>
            <tr v-for="t in broadcastTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-700 dark:text-rose-400">{{ t.failed }}</span> /
                <span class="text-amber-700 dark:text-amber-400">{{ t.skipped }}</span>
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="tabular-nums ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ t.created_at }}</td>
              <td class="text-right">
                <div class="inline-flex flex-wrap justify-end gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button class="btn btn-xs" :disabled="isTaskMutating" title="一键复刻配置再发一次" @click="cloneTask(t.id)">
                    <Copy class="h-3 w-3" />
                    克隆
                  </button>
                  <button
                    v-if="canRetryFailedTask(t)"
                    class="btn btn-xs"
                    :disabled="isTaskMutating"
                    title="仅重跑明确失败的目标"
                    @click="retryFailed(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    重跑失败
                  </button>
                  <button class="btn btn-xs" :disabled="isTaskMutating" @click="renameTarget = { id: t.id, name: t.name }">改名</button>
                  <button v-if="isTaskRunning(t.status)" class="btn btn-danger btn-xs" :disabled="isTaskMutating" @click="stop(t.id)">停止</button>
                  <button v-else-if="canResumeTask(t)" class="btn btn-primary btn-xs" :disabled="isTaskMutating" @click="resume(t.id)">恢复</button>
                  <button v-if="!isTaskRunning(t.status)" class="btn btn-ghost btn-xs" :disabled="isTaskMutating" @click="del(t.id)">删除</button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <!-- Schedule Modal -->
    <div v-if="showSchedule" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!schedBusy && (showSchedule = false)">
      <div class="modal-panel w-full max-w-md space-y-4 p-6">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">保存为定时群发计划</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">服务端后台守护进程到点自动拉起任务，无需保持浏览器打开。</p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">计划名称</label>
          <input v-model="schedName" maxlength="80" :disabled="schedBusy" class="input" placeholder="例如：每日早间社群公告" />
        </div>
        <div class="segmented w-full">
          <button
            type="button"
            :disabled="schedBusy"
            class="segmented-btn flex-1 disabled:opacity-50"
            :class="schedKind === 'once' ? 'segmented-btn-active' : ''"
            @click="schedKind = 'once'"
          >
            指定日期时间（单次）
          </button>
          <button
            type="button"
            :disabled="schedBusy"
            class="segmented-btn flex-1 disabled:opacity-50"
            :class="schedKind === 'daily' ? 'segmented-btn-active' : ''"
            @click="schedKind = 'daily'"
          >
            每日定时重复
          </button>
        </div>
        <div v-if="schedKind === 'once'">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">计划启动时间（服务器本地时区）</label>
          <input v-model="schedRunAt" :disabled="schedBusy" type="datetime-local" class="input" />
        </div>
        <div v-else class="space-y-2.5">
          <div class="grid grid-cols-2 gap-3">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每日启动时刻（HH:MM）</label>
              <input v-model="schedDailyTime" :disabled="schedBusy" type="time" class="input" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机抖动（±分钟）</label>
              <input v-model.number="schedJitter" :disabled="schedBusy" type="number" min="0" max="180" class="input tabular-nums" />
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-1.5 text-xs">
            <span class="text-[var(--muted)]">星期（不选=每天）：</span>
            <button
              v-for="w in [
                { d: 1, l: '一' },
                { d: 2, l: '二' },
                { d: 3, l: '三' },
                { d: 4, l: '四' },
                { d: 5, l: '五' },
                { d: 6, l: '六' },
                { d: 7, l: '日' },
              ]"
              :key="w.d"
              type="button"
              :disabled="schedBusy"
              class="btn btn-xs !px-2"
              :class="schedWeekdays.includes(w.d) ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]' : ''"
              @click="toggleSchedWeekday(w.d)"
            >
              {{ w.l }}
            </button>
          </div>
        </div>
        <div class="flex justify-end gap-2 pt-2">
          <button class="btn" :disabled="schedBusy" @click="showSchedule = false">取消</button>
          <button class="btn btn-primary" :disabled="schedBusy" @click="submitSchedule">
            {{ schedBusy ? '保存中…' : '确认保存计划' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 收藏夹试投预览弹窗 -->
    <div v-if="showTestSend" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!testSending && (showTestSend = false)">
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-center gap-2">
          <Eye class="h-4.5 w-4.5 text-[var(--accent)]" />
          <h3 class="text-[15px] font-semibold text-[var(--ink)]">发往收藏夹（Saved Messages）预览</h3>
        </div>
        <p class="text-xs text-[var(--muted)]">
          将当前消息（含 Markdown/HTML 排版、Spintax 变量、配图、视频/PDF 或无痕转发效果）试投 1 条至所选账号自己的收藏夹，零群组打扰。
        </p>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">选择预览接收账号</label>
          <AppSelect
            v-model="testSendAccountId"
            :disabled="testSending"
            :options="healthyAccounts.map((a) => ({ value: a.id, label: `${accountLabel(a)} (${a.status})` }))"
            placeholder="请选择健康账号…"
            empty-text="暂无可用账号"
          />
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" :disabled="testSending" @click="showTestSend = false">取消</button>
          <button class="btn btn-primary" :disabled="testSending || !testSendAccountId" @click="submitTestSend">
            <Send class="h-3.5 w-3.5" />
            {{ testSending ? '试投中…' : '立即发往收藏夹' }}
          </button>
        </div>
      </div>
    </div>

    <!-- Rename Modal -->
    <div v-if="renameTarget" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!renamingTask && (renameTarget = null)">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">修改任务名称</h3>
        <input v-model="renameTarget.name" maxlength="120" :disabled="renamingTask" class="input mt-3.5" @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitRename() } }" />
        <div class="mt-5 flex justify-end gap-2">
          <button class="btn" :disabled="renamingTask" @click="renameTarget = null">取消</button>
          <button class="btn btn-primary" :disabled="renamingTask || !renameTarget.name.trim()" @click="submitRename">
            {{ renamingTask ? '保存中…' : '保存' }}
          </button>
        </div>
      </div>
    </div>

    <TargetPickerModal
      :open="pickerOpen"
      title="选择批量群发的账号与目标群组 / 频道"
      :initial-targets="targets"
      @close="pickerOpen = false"
      @confirm="(list) => (targets = list)"
    />
  </div>
</template>
