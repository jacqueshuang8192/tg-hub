<script setup lang="ts">
/**
 * 7×24 频道 / 群组实时搬运与 AI 洗稿转发工作台视图。
 *
 * 监听源频道/源群新帖（高水位持久化不重复搬运历史旧帖），支持关键词白名单、广告屏蔽词、
 * 顺序文本替换（如替换 @handle）、自动剥离外链水印、无痕复制转发、追加自有尾部文案以及 AI 自动洗稿。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Activity, AlertTriangle, Bookmark, Bot, ChevronDown, CopyPlus, Download, FlaskConical, FolderOpen, Pencil, Play, Plus, RefreshCw, Repeat, Save, Sparkles, Square, Trash2, Upload, X } from 'lucide-vue-next'
import {
  api,
  buildStandbyTagOptions,
  canResumeTask,
  countStandbyReserveAccounts,
  extractTelegramUsername,
  isTaskRunning,
  statusBadgeClass,
  type BotInlineButton,
  type BotSubscriberRecord,
  type BroadcastTarget,
  type ForumTopicInfo,
  type ManagedBotView,
  type RelayPreset,
  type RelaySourceHealthItem,
  type TaskRecord,
  type TextReplacementRule,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const taskName = ref('')
const sourcePickerOpen = ref(false)
const targetPickerOpen = ref(false)
const sources = ref<BroadcastTarget[]>([])
const targets = ref<BroadcastTarget[]>([])

const pollIntervalSecs = ref(15)
const sendInterval = ref(3)
const sendIntervalMax = ref<number | string>(6)
const backfillCount = ref(0)
const activeStart = ref('')
const activeEnd = ref('')

const includeKeywordsText = ref('')
const excludeKeywordsText = ref('广告\n赞助\n博彩')
const replacementsText = ref('')
const stripLinks = ref(false)
const showBotPublishPanel = ref(false)
const showFilterRulesPanel = ref(false)
const showRewriteOptionsPanel = ref(false)
const skipForwarded = ref(false)
const skipMediaOnly = ref(false)
const requireMedia = ref(false)
const dropAuthor = ref(true)
const noWebpage = ref(false)
const silent = ref(false)
const prependHeader = ref('')
const appendFooter = ref('')
const dedupWindowMins = ref(0)
const minTextLen = ref(0)

const DEDUP_WINDOW_OPTIONS = [
  { value: 0, label: '关闭跨源去重' },
  { value: 30, label: '30 分钟内防重' },
  { value: 120, label: '2 小时内防重' },
  { value: 360, label: '6 小时内防重' },
  { value: 1440, label: '24 小时内防重' },
  { value: 4320, label: '3 天内防重' },
]

const aiRewrite = ref(false)
const aiPrompt = ref('')
const standbyTag = ref('')
const launching = ref(false)
const deletingPreset = ref(false)

// 托管 Bot 官方通道协同发布（MTProto 抓取洗稿 + Managed Bot 带 CTA 按钮与防转发保护发帖）
const availableBots = computed<ManagedBotView[]>(() => store.managedBots)
const publishBotId = ref('')
const publishBotTargetsText = ref('')
const publishBotButtons = ref<BotInlineButton[][]>([])
const publishBotProtectContent = ref(false)
const publishBotPinAfterSend = ref(false)
const publishBotAutoDeleteMins = ref(0)
const selectedBotGroups = ref<BotSubscriberRecord[]>([])
const loadingBotGroups = ref(false)

const publishBotOptions = computed(() => [
  { value: '', label: '不启用（仅个人号发布）' },
  ...availableBots.value.map((b) => ({
    value: b.id,
    label: `${b.username ? '@' + b.username : b.name} · ${b.status}${b.remark ? ' · ' + b.remark : ''}`,
  })),
])

function parsePublishBotTargets(): string[] {
  return publishBotTargetsText.value
    .split(/[\n,，;；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

const selectedPublishBot = computed(
  () => availableBots.value.find((b) => b.id === publishBotId.value) || null,
)

function isValidBotRelayTarget(raw: string): boolean {
  const s = raw.trim()
  if (!s) return false
  // 剥离可选论坛话题后缀 `#topic_id`
  let base = s
  const hashIdx = s.lastIndexOf('#')
  if (hashIdx > 0) {
    const suffix = s.slice(hashIdx + 1).trim()
    if (!/^\d{1,10}$/.test(suffix) || Number(suffix) <= 0) return false
    base = s.slice(0, hashIdx).trim()
  }
  if (!base) return false
  // 1) 显式数字 chat_id（支持 -100... 超级群/频道与普通群 ID）
  if (/^-?\d{5,18}$/.test(base) && Number(base) !== 0) return true
  // 2) 私有超级群/频道链接 https://t.me/c/<bare_id>[/<msg>]
  if (/^(?:https?:\/\/)?(?:www\.)?(?:t\.me|telegram\.me|telegram\.dog)\/c\/\d{5,16}(?:\/\d+)?\/?$/i.test(base)) {
    return true
  }
  // 3) 显式 @username 或 Telegram 公开链接（t.me/chan、t.me/s/chan、chan.t.me；自动拒绝保留路径与 +invite）
  if (
    base.startsWith('@') ||
    /(?:^|\/\/|\.)(?:t\.me|telegram\.me|telegram\.dog)(?:\/|$)/i.test(base)
  ) {
    return Boolean(extractTelegramUsername(base))
  }
  return false
}

const publishBotDiagnostics = computed(() => {
  const items = parsePublishBotTargets()
  const seen = new Set<string>()
  const valid: string[] = []
  const invalid: string[] = []
  let duplicates = 0
  for (const raw of items) {
    const k = raw.toLowerCase()
    if (seen.has(k)) {
      duplicates += 1
      continue
    }
    seen.add(k)
    if (isValidBotRelayTarget(raw)) valid.push(raw)
    else invalid.push(raw)
  }
  let incompleteButtons = 0
  for (const row of publishBotButtons.value) {
    for (const btn of row) {
      const hasText = Boolean(btn.text?.trim())
      const val = relayBtnValue(btn).trim()
      if ((hasText && !val) || (!hasText && val)) incompleteButtons += 1
    }
  }
  const botAbnormal = Boolean(
    selectedPublishBot.value && selectedPublishBot.value.status !== '正常',
  )
  return {
    validCount: valid.length,
    invalid,
    duplicates,
    incompleteButtons,
    botAbnormal,
    botStatus: selectedPublishBot.value?.status || '',
  }
})

function cleanPublishBotTargets() {
  const seen = new Set<string>()
  const cleaned: string[] = []
  for (const raw of parsePublishBotTargets()) {
    const k = raw.toLowerCase()
    if (seen.has(k)) continue
    if (!isValidBotRelayTarget(raw)) continue
    seen.add(k)
    cleaned.push(raw)
  }
  publishBotTargetsText.value = cleaned.join('\n')
  toast(`已清洗去重并保留 ${cleaned.length} 个有效 Bot 发布目标`, 'success')
}

let botsLoaded = false
async function loadAvailableBots() {
  try {
    const res = await api.listBots()
    if (isUnmounted) return
    botsLoaded = true
    store.managedBots = res.bots || []
    if (publishBotId.value && !store.managedBots.some((b) => b.id === publishBotId.value)) {
      publishBotId.value = ''
    }
  } catch {
    // 保留已有 store.managedBots 缓存，避免瞬时网络抖动清空下拉列表
  }
}

/** 若所选协同发布 Bot 在 Bot 矩阵页被删除，自动清空 publishBotId 避免提交 404。 */
watch(availableBots, (bots) => {
  if (bots.length === 0 && !store.authenticated) return
  if (publishBotId.value && !bots.some((b) => b.id === publishBotId.value)) {
    publishBotId.value = ''
  }
})

let isUnmounted = false
let botGroupsSeq = 0
watch(publishBotId, async (id) => {
  const seq = ++botGroupsSeq
  selectedBotGroups.value = []
  if (!id) {
    loadingBotGroups.value = false
    return
  }
  loadingBotGroups.value = true
  try {
    const res = await api.listBotSubscribers(id)
    if (isUnmounted || seq !== botGroupsSeq) return
    selectedBotGroups.value = (res.subscribers || []).filter(
      (s) => !s.blocked && s.chat_type !== 'private',
    )
  } catch {
    if (isUnmounted || seq !== botGroupsSeq) return
    selectedBotGroups.value = []
  } finally {
    if (!isUnmounted && seq === botGroupsSeq) loadingBotGroups.value = false
  }
})

function appendBotTargetLine(target: string) {
  const existing = parsePublishBotTargets()
  if (existing.some((x) => x.toLowerCase() === target.toLowerCase())) return
  publishBotTargetsText.value = [...existing, target].join('\n')
}

type RelayBotBtnKind = 'url' | 'callback' | 'web_app' | 'copy_text'
const relayBtnKindOverride = new WeakMap<BotInlineButton, RelayBotBtnKind>()
const relayBtnUiTick = ref(0)
const RELAY_BOT_BTN_KIND_OPTIONS: { value: RelayBotBtnKind; label: string }[] = [
  { value: 'url', label: '外链 URL' },
  { value: 'callback', label: '回调触发' },
  { value: 'web_app', label: 'Mini App' },
  { value: 'copy_text', label: '一键复制' },
]

function relayBtnKind(btn: BotInlineButton): RelayBotBtnKind {
  void relayBtnUiTick.value
  if (btn.web_app_url?.trim()) return 'web_app'
  if (btn.copy_text?.trim()) return 'copy_text'
  if (btn.callback_data?.trim()) return 'callback'
  if (btn.url?.trim()) return 'url'
  return relayBtnKindOverride.get(btn) || 'url'
}

function setRelayBtnKind(btn: BotInlineButton, kind: RelayBotBtnKind) {
  const prev = relayBtnValue(btn)
  btn.url = ''
  btn.callback_data = ''
  btn.web_app_url = ''
  btn.copy_text = ''
  relayBtnKindOverride.set(btn, kind)
  if (kind === 'url' && /^https?:\/\/|^tg:\/\//i.test(prev)) btn.url = prev
  else if (kind === 'web_app' && /^https:\/\//i.test(prev)) btn.web_app_url = prev
  relayBtnUiTick.value += 1
}

function relayBtnValue(btn: BotInlineButton): string {
  const k = relayBtnKind(btn)
  if (k === 'web_app') return btn.web_app_url || ''
  if (k === 'copy_text') return btn.copy_text || ''
  if (k === 'callback') return btn.callback_data || ''
  return btn.url || ''
}

function setRelayBtnValue(btn: BotInlineButton, val: string) {
  const k = relayBtnKind(btn)
  btn.url = ''
  btn.callback_data = ''
  btn.web_app_url = ''
  btn.copy_text = ''
  if (k === 'web_app') btn.web_app_url = val
  else if (k === 'copy_text') btn.copy_text = val
  else if (k === 'callback') btn.callback_data = val
  else btn.url = val
}

function relayBtnPlaceholder(btn: BotInlineButton): string {
  const k = relayBtnKind(btn)
  if (k === 'web_app') return 'Mini App 链接 https://...'
  if (k === 'copy_text') return '点击一键复制的文本（如邀请码 / 优惠码）'
  if (k === 'callback') return '回调 ID'
  return 'https:// 跳转链接（推荐）'
}

function addRelayBotButtonRow() {
  if (publishBotButtons.value.length >= 8) return
  publishBotButtons.value.push([{ text: '', url: '', callback_data: '', web_app_url: '', copy_text: '' }])
}

function fillSampleRelayBotButtons() {
  publishBotButtons.value = [
    [
      { text: '🚀 访问官方平台', url: 'https://t.me/', callback_data: '' },
      { text: '💬 加入交流社区', url: 'https://t.me/', callback_data: '' },
    ],
  ]
}

/** 若某账号被删除，自动从监听源与目标发布列表中清理对应条目，避免提交失效账号。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    const valid = new Set(accs.map((a) => a.id))
    if (sources.value.length > 0) {
      const nextSrc = sources.value.filter((s) => valid.has(s.account_id))
      if (nextSrc.length !== sources.value.length) sources.value = nextSrc
    }
    if (targets.value.length > 0) {
      const nextTgt = targets.value.filter((t) => valid.has(t.account_id))
      if (nextTgt.length !== targets.value.length) targets.value = nextTgt
    }
  },
)

const standbyTagOptions = computed(() =>
  buildStandbyTagOptions(store.accounts, store.role, store.allowedTags, '不启用热备接管'),
)
const relayStandbyReserve = computed(() =>
  countStandbyReserveAccounts(store.accounts, standbyTag.value, [
    ...sources.value.map((s) => s.account_id),
    ...targets.value.map((t) => t.account_id),
  ]),
)
watch(
  standbyTagOptions,
  (opts) => {
    if (store.accounts.length === 0 && !store.authenticated) return
    if (standbyTag.value && !opts.some((o) => o.value === standbyTag.value)) {
      standbyTag.value = ''
    }
  },
  { immediate: true },
)

// 可复用搬运方案预设
const presets = ref<RelayPreset[]>([])
const selectedPresetId = ref('')
const presetNameDraft = ref('')
const savingPreset = ref(false)
const importingPresets = ref(false)
const presetImportInput = ref<HTMLInputElement | null>(null)
const isAccountScoped = computed(() => store.role !== 'admin' && store.allowedTags.length > 0)
const presetBusy = computed(
  () => savingPreset.value || deletingPreset.value || importingPresets.value,
)

let relayPresetsSeq = 0
let previewSeq = 0

// 7×24 频道搬运监听源运行健康度与断更诊断
const sourceHealthOpen = ref(false)
const sourceHealthLoading = ref(false)
const sourceHealthClearing = ref(false)
const sourceHealthItems = ref<RelaySourceHealthItem[]>([])
const relayErrorSourceCount = ref(0)
const relaySilentSourceCount = ref(0)

useEscapeKey(
  () => sourceHealthOpen.value,
  () => {
    sourceHealthOpen.value = false
  },
)

async function loadRelaySourceHealth(silent = false) {
  if (!silent) sourceHealthLoading.value = true
  try {
    const res = await api.listRelaySourceHealth()
    if (isUnmounted) return
    sourceHealthItems.value = Array.isArray(res.items) ? res.items : []
    relayErrorSourceCount.value = res.error_sources || 0
    relaySilentSourceCount.value = res.silent_24h_sources || 0
  } catch (e: any) {
    if (!silent && !isUnmounted) toast(e?.message || '读取搬运监听源健康度失败', 'error')
  } finally {
    if (!silent && !isUnmounted) sourceHealthLoading.value = false
  }
}

function openRelaySourceHealthModal() {
  sourceHealthOpen.value = true
  void loadRelaySourceHealth(false)
}

function relayComposerSourceMatchesHealth(src: BroadcastTarget, item: RelaySourceHealthItem): boolean {
  const srcTopic = src.topic_id && Number(src.topic_id) > 0 ? Math.floor(Number(src.topic_id)) : 0
  const itemTopic = item.topic_id && Number(item.topic_id) > 0 ? Math.floor(Number(item.topic_id)) : 0
  return src.group_id === item.group_id && srcTopic === itemTopic
}

function isHealthSourceInComposer(item: RelaySourceHealthItem): boolean {
  return sources.value.some((s) => relayComposerSourceMatchesHealth(s, item))
}

function removeHealthSourceFromComposer(item: RelaySourceHealthItem) {
  const before = sources.value.length
  sources.value = sources.value.filter((s) => !relayComposerSourceMatchesHealth(s, item))
  if (sources.value.length < before) {
    toast(`已从当前搬运表单移除监听源「${item.group_title || item.group_id}」`, 'info')
  }
}

const faultySourcesInComposerCount = computed(() => {
  const faultyItems = sourceHealthItems.value.filter(
    (it) => it.consecutive_errors >= 2 || (it.silent_hours != null && it.silent_hours >= 72),
  )
  if (faultyItems.length === 0 || sources.value.length === 0) return 0
  return sources.value.filter((s) =>
    faultyItems.some((it) => relayComposerSourceMatchesHealth(s, it)),
  ).length
})

function pruneFaultySourcesFromComposer() {
  const faultyItems = sourceHealthItems.value.filter(
    (it) => it.consecutive_errors >= 2 || (it.silent_hours != null && it.silent_hours >= 72),
  )
  if (faultyItems.length === 0) return
  const before = sources.value.length
  sources.value = sources.value.filter(
    (s) => !faultyItems.some((it) => relayComposerSourceMatchesHealth(s, it)),
  )
  const removed = before - sources.value.length
  if (removed > 0) {
    toast(`已从当前搬运表单一键剔除 ${removed} 个连续报错/长期断更监听源`, 'success')
  }
}

async function dismissRelaySourceHealth(sourceKey: string) {
  try {
    await api.clearRelaySourceHealth(sourceKey)
    if (isUnmounted) return
    await loadRelaySourceHealth(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除监听源健康记录失败', 'error')
  }
}

async function clearAllRelaySourceHealth() {
  if (sourceHealthClearing.value || sourceHealthItems.value.length === 0) return
  sourceHealthClearing.value = true
  try {
    const ok = await askConfirm({
      title: '清空监听源健康历史',
      message: `确定清空全部 ${sourceHealthItems.value.length} 个搬运监听源的累计产出与巡检记录？在跑任务将在下一轮轮询自动重新建档。`,
      confirmText: '确认清空',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.clearRelaySourceHealth()
    if (isUnmounted) return
    sourceHealthItems.value = []
    relayErrorSourceCount.value = 0
    relaySilentSourceCount.value = 0
    toast('已清空搬运监听源健康台账', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空失败', 'error')
  } finally {
    if (!isUnmounted) sourceHealthClearing.value = false
  }
}

async function loadRelayPresets(silent = true) {
  const seq = ++relayPresetsSeq
  try {
    const list = await api.listRelayPresets()
    if (isUnmounted || seq !== relayPresetsSeq) return
    presets.value = list
    if (selectedPresetId.value && !list.some((p) => p.id === selectedPresetId.value)) {
      selectedPresetId.value = ''
    }
  } catch (e: any) {
    if (!isUnmounted && seq === relayPresetsSeq && !silent) {
      toast(e?.message || '加载搬运预设失败', 'error')
    }
  }
}

function consumeRelayTaskEditLoad() {
  const loaded = store.taskEditLoad
  if (!loaded || loaded.kind !== 'channel_relay') return
  store.taskEditLoad = null
  selectedPresetId.value = ''
  presetNameDraft.value = loaded.name
  applyRelayConfigObject(loaded.config || {}, loaded.name ? `${loaded.name} (修订)` : '')
  toast(`已将搬运任务「${loaded.name}」的参数载入编辑器，可微调后启动`, 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

function consumeRelayDraftHandoffs() {
  const relayTargetKey = (t: BroadcastTarget) => `${t.account_id}:${t.group_id}:${t.topic_id || 0}`
  if (store.relayDraftSources.length > 0) {
    const incoming = [...store.relayDraftSources]
    store.relayDraftSources = []
    const seen = new Set(sources.value.map(relayTargetKey))
    let added = 0
    for (const item of incoming) {
      const k = relayTargetKey(item)
      if (!seen.has(k)) {
        seen.add(k)
        sources.value.push(item)
        added += 1
      }
    }
    if (added > 0) toast(`已从群组资产库带入 ${added} 个搬运监听源`, 'success')
  }
  if (store.relayDraftTargets.length > 0) {
    const incoming = [...store.relayDraftTargets]
    store.relayDraftTargets = []
    const seen = new Set(targets.value.map(relayTargetKey))
    let added = 0
    for (const item of incoming) {
      const k = relayTargetKey(item)
      if (!seen.has(k)) {
        seen.add(k)
        targets.value.push(item)
        added += 1
      }
    }
    if (added > 0) toast(`已从群组资产库带入 ${added} 个搬运发布目标`, 'success')
  }
}

function consumeRelaySourceHealthTrigger() {
  if (!store.relayOpenSourceHealth) return
  store.relayOpenSourceHealth = false
  openRelaySourceHealthModal()
}

watch(
  () => store.relayOpenSourceHealth,
  (val) => {
    if (val) consumeRelaySourceHealthTrigger()
  },
)

onMounted(() => {
  loadRelayPresets(true)
  loadAvailableBots()
  loadRelayWriteBlockMap()
  if (store.relayOpenSourceHealth) {
    consumeRelaySourceHealthTrigger()
  } else {
    void loadRelaySourceHealth(true)
  }
  consumeRelayTaskEditLoad()
  consumeRelayDraftHandoffs()
})

onBeforeUnmount(() => {
  isUnmounted = true
  botGroupsSeq += 1
  relayPresetsSeq += 1
  previewSeq += 1
})

watch(
  () => [store.relayDraftSources.length, store.relayDraftTargets.length],
  ([sLen, tLen]) => {
    if (sLen > 0 || tLen > 0) consumeRelayDraftHandoffs()
  },
)

watch(
  () => store.taskEditLoad,
  (val) => {
    if (val?.kind === 'channel_relay') consumeRelayTaskEditLoad()
  },
)

function applyRelayConfigObject(cfg: Partial<RelayPreset>, nameHint?: string) {
  if (nameHint) taskName.value = nameHint
  const validAccIds = new Set(store.accounts.map((a) => a.id))
  const rawSources = Array.isArray(cfg.sources) ? cfg.sources : []
  const rawTargets = Array.isArray(cfg.targets) ? cfg.targets : []
  sources.value =
    validAccIds.size > 0 || store.authenticated
      ? rawSources.filter((s) => validAccIds.has(s.account_id))
      : [...rawSources]
  targets.value =
    validAccIds.size > 0 || store.authenticated
      ? rawTargets.filter((t) => validAccIds.has(t.account_id))
      : [...rawTargets]
  pollIntervalSecs.value = Math.max(5, Math.min(3600, Math.floor(Number(cfg.poll_interval_secs || 15))))
  sendInterval.value = Math.max(0, Math.min(3600, Math.floor(Number(cfg.send_interval ?? 3))))
  sendIntervalMax.value =
    cfg.send_interval_max != null ? Math.max(0, Math.min(3600, Math.floor(Number(cfg.send_interval_max)))) : ''
  includeKeywordsText.value = Array.isArray(cfg.include_keywords) ? cfg.include_keywords.join('\n') : ''
  excludeKeywordsText.value = Array.isArray(cfg.exclude_keywords) ? cfg.exclude_keywords.join('\n') : ''
  replacementsText.value = Array.isArray(cfg.replacements)
    ? cfg.replacements
        .map((r) => `${r.is_regex ? 'regex:' : ''}${r.find} => ${r.replace}`)
        .join('\n')
    : ''
  stripLinks.value = Boolean(cfg.strip_links)
  prependHeader.value = cfg.prepend_header || ''
  appendFooter.value = cfg.append_footer || ''
  dropAuthor.value = cfg.drop_author !== false
  aiRewrite.value = Boolean(cfg.ai_rewrite)
  aiPrompt.value = cfg.ai_prompt || ''
  noWebpage.value = Boolean(cfg.no_webpage)
  silent.value = Boolean(cfg.silent)
  activeStart.value = cfg.active_start || ''
  activeEnd.value = cfg.active_end || ''
  const nextStandby = cfg.standby_tag || ''
  standbyTag.value = standbyTagOptions.value.some((o) => o.value === nextStandby) ? nextStandby : ''
  backfillCount.value = Math.max(0, Math.min(30, Math.floor(Number(cfg.backfill_count || 0))))
  skipForwarded.value = Boolean(cfg.skip_forwarded)
  skipMediaOnly.value = Boolean(cfg.skip_media_only)
  requireMedia.value = Boolean(cfg.require_media)
  dedupWindowMins.value = Math.max(0, Math.min(10080, Math.floor(Number(cfg.dedup_window_mins || 0))))
  minTextLen.value = Math.max(0, Math.min(2000, Math.floor(Number(cfg.min_text_len || 0))))
  const nextBotId = cfg.publish_bot_id || ''
  publishBotId.value =
    nextBotId && (botsLoaded || availableBots.value.length > 0) && !availableBots.value.some((b) => b.id === nextBotId)
      ? ''
      : nextBotId
  publishBotTargetsText.value = Array.isArray(cfg.publish_bot_targets)
    ? cfg.publish_bot_targets.join('\n')
    : ''
  publishBotButtons.value = Array.isArray(cfg.publish_bot_buttons)
    ? cfg.publish_bot_buttons.map((row) => row.map((b) => ({ ...b })))
    : []
  publishBotProtectContent.value = Boolean(cfg.publish_bot_protect_content)
  publishBotPinAfterSend.value = Boolean(cfg.publish_bot_pin_after_send)
  publishBotAutoDeleteMins.value = Math.max(
    0,
    Math.min(1440, Math.floor(Number(cfg.publish_bot_auto_delete_after_mins || 0))),
  )
  ++previewSeq
  previewBusy.value = false
  previewResult.value = null
}

function onSelectPreset(id: string) {
  selectedPresetId.value = id
  const found = presets.value.find((p) => p.id === id)
  if (!found) {
    presetNameDraft.value = ''
    return
  }
  presetNameDraft.value = found.name
  applyRelayConfigObject(found, found.name)
  toast(`已载入搬运预设「${found.name}」`, 'info')
}

function loadFromRelayTask(t: TaskRecord) {
  const cfg = (t.config || {}) as Partial<RelayPreset>
  selectedPresetId.value = ''
  presetNameDraft.value = t.name
  applyRelayConfigObject(cfg, t.name)
  toast(`已将任务「${t.name}」的全部搬运规则载入编辑器`, 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

function validateRelayTiming(): string | null {
  const aStart = activeStart.value.trim()
  const aEnd = activeEnd.value.trim()
  if ((aStart && !aEnd) || (!aStart && aEnd)) {
    return '活跃搬运时段需同时填写开始与结束时间（或同时留空表示全天 7×24）'
  }
  const poll = Number(pollIntervalSecs.value)
  if (!Number.isFinite(poll) || poll < 5 || poll > 3600) {
    return '监听轮询间隔需在 5–3600 秒之间'
  }
  const rawIv = sendInterval.value as number | string
  if (rawIv !== '' && rawIv !== null && rawIv !== undefined) {
    const parsedIv = Number(rawIv)
    if (!Number.isFinite(parsedIv) || parsedIv < 0 || parsedIv > 3600) {
      return '多目标发布间隔需在 0–3600 秒之间'
    }
  }
  const iv = resolveRelaySendInterval()
  if (sendIntervalMax.value !== '' && sendIntervalMax.value !== null) {
    const mx = Number(sendIntervalMax.value)
    if (!Number.isFinite(mx) || mx < 0 || mx > 3600) {
      return '多目标随机间隔上限需在 0–3600 秒之间'
    }
    if (mx > 0 && Math.floor(mx) < iv) {
      return `多目标随机间隔上限 (${Math.floor(mx)}s) 不能小于最小间隔 (${iv}s)`
    }
  }
  return null
}

function resolveRelaySendInterval(): number {
  const raw = sendInterval.value as number | string
  if (raw === '' || raw === null || raw === undefined) return 3
  const n = Number(raw)
  return Number.isFinite(n) && n >= 0 ? Math.min(3600, Math.floor(n)) : 3
}

function sanitizeRelayTargets(list: BroadcastTarget[]): BroadcastTarget[] {
  return list.map((t) => ({
    ...t,
    topic_id: t.topic_id && Number(t.topic_id) > 0 ? Math.floor(Number(t.topic_id)) : null,
  }))
}

async function saveCurrentAsPreset(asCopy = false) {
  if (presetBusy.value) return
  const baseName = presetNameDraft.value.trim() || taskName.value.trim()
  if (!baseName) return toast('请先填写预设名称（或任务名称）', 'error')
  if (
    isAccountScoped.value &&
    sources.value.length === 0 &&
    targets.value.length === 0 &&
    !standbyTag.value.trim() &&
    !publishBotId.value.trim()
  ) {
    return toast(
      '当前角色受账号分组隔离约束，保存搬运预设至少需绑定 1 个源/目标频道、授权 Bot 或授权热备标签',
      'error',
    )
  }
  if (selfRelayOverlaps.value.length > 0) {
    const names = selfRelayOverlaps.value.slice(0, 3).map((x) => `「${x.group_title}」`).join('、')
    return toast(`监听源与发布目标存在相同频道/群组（${names}），请先移除冲突目标再保存预设`, 'error')
  }
  const name =
    asCopy && selectedPresetId.value && baseName === presets.value.find((p) => p.id === selectedPresetId.value)?.name
      ? `${baseName} (副本)`
      : baseName
  const timingErr = validateRelayTiming()
  if (timingErr) return toast(timingErr, 'error')
  const wasOverwrite = !asCopy && Boolean(selectedPresetId.value)
  savingPreset.value = true
  try {
    const saved = await api.saveRelayPreset({
      id: wasOverwrite ? selectedPresetId.value : undefined,
      name,
      sources: sanitizeRelayTargets(sources.value),
      targets: sanitizeRelayTargets(targets.value),
      poll_interval_secs: Math.max(5, Math.min(3600, Math.floor(Number(pollIntervalSecs.value) || 15))),
      send_interval: resolveRelaySendInterval(),
      send_interval_max:
        sendIntervalMax.value !== '' && Number(sendIntervalMax.value) > 0
          ? Math.max(1, Math.min(3600, Math.floor(Number(sendIntervalMax.value))))
          : null,
      include_keywords: includeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      exclude_keywords: excludeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      replacements: parseReplacements(),
      strip_links: stripLinks.value,
      prepend_header: prependHeader.value.trim(),
      append_footer: appendFooter.value.trim(),
      drop_author: dropAuthor.value,
      ai_rewrite: aiRewrite.value,
      ai_prompt: aiPrompt.value.trim(),
      no_webpage: noWebpage.value,
      silent: silent.value,
      active_start: activeStart.value.trim() || null,
      active_end: activeEnd.value.trim() || null,
      standby_tag: standbyTag.value,
      backfill_count: Math.max(0, Math.min(30, Math.floor(Number(backfillCount.value) || 0))),
      skip_forwarded: skipForwarded.value,
      skip_media_only: skipMediaOnly.value,
      require_media: requireMedia.value,
      dedup_window_mins: Math.max(0, Math.min(10080, Math.floor(Number(dedupWindowMins.value) || 0))),
      min_text_len: Math.max(0, Math.min(2000, Math.floor(Number(minTextLen.value) || 0))),
      publish_bot_id: publishBotId.value.trim(),
      publish_bot_targets: parsePublishBotTargets(),
      publish_bot_buttons: publishBotButtons.value,
      publish_bot_protect_content: publishBotProtectContent.value,
      publish_bot_pin_after_send: publishBotPinAfterSend.value,
      publish_bot_auto_delete_after_mins: Math.max(
        0,
        Math.min(1440, Math.floor(Number(publishBotAutoDeleteMins.value) || 0)),
      ),
    })
    await loadRelayPresets(true)
    if (isUnmounted) return
    selectedPresetId.value = presets.value.some((p) => p.id === saved.id) ? saved.id : ''
    presetNameDraft.value = saved.name
    toast(wasOverwrite ? `搬运预设「${saved.name}」已更新` : `搬运预设「${saved.name}」已保存`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存搬运预设失败', 'error')
  } finally {
    if (!isUnmounted) savingPreset.value = false
  }
}

async function removeSelectedPreset() {
  if (presetBusy.value) return
  const found = presets.value.find((p) => p.id === selectedPresetId.value)
  if (!found) return
  deletingPreset.value = true
  try {
    const ok = await askConfirm({
      title: '删除搬运预设方案',
      message: `确定删除搬运预设「${found.name}」？不影响正在运行的搬运任务。`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteRelayPreset(found.id)
    if (isUnmounted) return
    selectedPresetId.value = ''
    presetNameDraft.value = ''
    await loadRelayPresets(true)
    if (!isUnmounted) toast(`已删除搬运预设「${found.name}」`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除搬运预设失败', 'error')
  } finally {
    if (!isUnmounted) deletingPreset.value = false
  }
}

function exportRelayPresetsJson() {
  if (presets.value.length === 0) return toast('当前暂无可导出的搬运方案预设', 'info')
  const payload = presets.value.map((p) => ({
    name: p.name,
    sources: p.sources,
    targets: p.targets,
    poll_interval_secs: p.poll_interval_secs,
    send_interval: p.send_interval,
    send_interval_max: p.send_interval_max ?? null,
    include_keywords: p.include_keywords,
    exclude_keywords: p.exclude_keywords,
    replacements: p.replacements,
    strip_links: p.strip_links,
    prepend_header: p.prepend_header || '',
    append_footer: p.append_footer,
    drop_author: p.drop_author,
    ai_rewrite: p.ai_rewrite,
    ai_prompt: p.ai_prompt,
    no_webpage: p.no_webpage,
    silent: p.silent,
    active_start: p.active_start ?? null,
    active_end: p.active_end ?? null,
    standby_tag: p.standby_tag || '',
    backfill_count: p.backfill_count || 0,
    skip_forwarded: Boolean(p.skip_forwarded),
    skip_media_only: Boolean(p.skip_media_only),
    require_media: Boolean(p.require_media),
    dedup_window_mins: p.dedup_window_mins || 0,
    min_text_len: p.min_text_len || 0,
    publish_bot_id: p.publish_bot_id || '',
    publish_bot_targets: p.publish_bot_targets || [],
    publish_bot_buttons: p.publish_bot_buttons || [],
    publish_bot_protect_content: Boolean(p.publish_bot_protect_content),
    publish_bot_pin_after_send: Boolean(p.publish_bot_pin_after_send),
    publish_bot_auto_delete_after_mins: p.publish_bot_auto_delete_after_mins || 0,
  }))
  const blob = new Blob([JSON.stringify(payload, null, 2) + '\n'], {
    type: 'application/json;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-relay-presets-${new Date().toISOString().slice(0, 10).replace(/-/g, '')}.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${payload.length} 套频道搬运预设 JSON`, 'success')
}

async function onImportRelayPresetsJson(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  if (!file || presetBusy.value) {
    input.value = ''
    return
  }
  if (file.size > 1024 * 1024) {
    toast('搬运预设 JSON 文件请勿超过 1MB', 'error')
    input.value = ''
    return
  }
  importingPresets.value = true
  try {
    const raw = await file.text()
    if (isUnmounted) return
    const parsed = JSON.parse(raw)
    const rows = Array.isArray(parsed) ? parsed : parsed && typeof parsed === 'object' ? [parsed] : null
    if (!rows) {
      throw new Error('JSON 格式无效：应为搬运预设对象或数组')
    }
    if (availableBots.value.length === 0) {
      await loadAvailableBots()
      if (isUnmounted) return
    }
    const localAccIds = new Set(store.accounts.map((a) => a.id))
    const localBotIds = new Set(availableBots.value.map((b) => b.id))
    const isScoped = isAccountScoped.value
    const allowedTagsClean = store.allowedTags
      .map((t) => t.trim().replace(/^#+/, '').trim())
      .filter(Boolean)
    const allowedTagLowers = new Set(allowedTagsClean.map((t) => t.toLowerCase()))
    const defaultScopedStandby = allowedTagsClean[0] || ''
    let imported = 0
    let skipped = 0
    let failed = 0
    let firstErr = ''
    let strippedForeign = 0
    let strippedForeignBots = 0
    for (const row of rows.slice(0, 50)) {
      if (isUnmounted) break
      const name = String(row?.name ?? '').trim().slice(0, 80)
      if (!name) {
        skipped++
        continue
      }
      const rawSources: BroadcastTarget[] = Array.isArray(row?.sources) ? row.sources : []
      const rawTargets: BroadcastTarget[] = Array.isArray(row?.targets) ? row.targets : []
      const validSources = rawSources.filter((s) => s && typeof s.account_id === 'string' && localAccIds.has(s.account_id))
      const validTargets = rawTargets.filter((t) => t && typeof t.account_id === 'string' && localAccIds.has(t.account_id))
      strippedForeign += (rawSources.length - validSources.length) + (rawTargets.length - validTargets.length)
      let rawPubBotId = typeof row?.publish_bot_id === 'string' ? row.publish_bot_id.trim() : ''
      if (rawPubBotId && !localBotIds.has(rawPubBotId)) {
        rawPubBotId = ''
        strippedForeignBots++
      }
      let standby = typeof row?.standby_tag === 'string' ? row.standby_tag.trim().replace(/^#+/, '').trim() : ''
      if (isScoped && standby && !allowedTagLowers.has(standby.toLowerCase())) {
        standby = ''
      }
      if (isScoped && validSources.length === 0 && validTargets.length === 0 && !rawPubBotId && !standby) {
        if (defaultScopedStandby) {
          standby = defaultScopedStandby
        } else {
          skipped++
          continue
        }
      }
      const replacements: TextReplacementRule[] = Array.isArray(row?.replacements)
        ? row.replacements
            .filter((r: any) => r && typeof r.find === 'string' && r.find.trim())
            .map((r: any) => ({
              find: String(r.find),
              replace: String(r.replace ?? ''),
              is_regex: Boolean(r.is_regex),
            }))
        : []
      const safePoll = Math.max(5, Math.min(3600, Math.floor(Number(row?.poll_interval_secs) || 15)))
      const rawIv = Number(row?.send_interval ?? 3)
      const safeSendIv = Number.isFinite(rawIv) ? Math.max(0, Math.min(3600, Math.floor(rawIv))) : 3
      const rawIvMax = row?.send_interval_max != null ? Number(row.send_interval_max) : 0
      const safeSendIvMax =
        Number.isFinite(rawIvMax) && rawIvMax > 0
          ? Math.max(safeSendIv, Math.min(3600, Math.floor(rawIvMax)))
          : null
      try {
        await api.saveRelayPreset({
          name,
          sources: validSources,
          targets: validTargets,
          poll_interval_secs: safePoll,
          send_interval: safeSendIv,
          send_interval_max: safeSendIvMax,
          include_keywords: Array.isArray(row?.include_keywords) ? row.include_keywords.map(String) : [],
          exclude_keywords: Array.isArray(row?.exclude_keywords) ? row.exclude_keywords.map(String) : [],
          replacements,
          strip_links: Boolean(row?.strip_links),
          prepend_header: typeof row?.prepend_header === 'string' ? row.prepend_header : '',
          append_footer: typeof row?.append_footer === 'string' ? row.append_footer : '',
          drop_author: row?.drop_author !== false,
          ai_rewrite: Boolean(row?.ai_rewrite),
          ai_prompt: typeof row?.ai_prompt === 'string' ? row.ai_prompt : '',
          no_webpage: Boolean(row?.no_webpage),
          silent: Boolean(row?.silent),
          active_start: typeof row?.active_start === 'string' && row.active_start.trim() ? row.active_start.trim() : null,
          active_end: typeof row?.active_end === 'string' && row.active_end.trim() ? row.active_end.trim() : null,
          standby_tag: standby,
          backfill_count: Math.max(0, Math.min(30, Math.floor(Number(row?.backfill_count || 0)))),
          skip_forwarded: Boolean(row?.skip_forwarded),
          skip_media_only: Boolean(row?.skip_media_only),
          require_media: Boolean(row?.require_media),
          dedup_window_mins: Math.max(0, Math.min(10080, Math.floor(Number(row?.dedup_window_mins || 0)))),
          min_text_len: Math.max(0, Math.min(2000, Math.floor(Number(row?.min_text_len || 0)))),
          publish_bot_id: rawPubBotId,
          publish_bot_targets: Array.isArray(row?.publish_bot_targets) ? row.publish_bot_targets.map(String) : [],
          publish_bot_buttons: Array.isArray(row?.publish_bot_buttons) ? row.publish_bot_buttons : [],
          publish_bot_protect_content: Boolean(row?.publish_bot_protect_content),
          publish_bot_pin_after_send: Boolean(row?.publish_bot_pin_after_send),
          publish_bot_auto_delete_after_mins: Math.max(
            0,
            Math.min(1440, Math.floor(Number(row?.publish_bot_auto_delete_after_mins || 0))),
          ),
        })
        imported++
      } catch (rowErr: any) {
        failed++
        if (!firstErr) firstErr = rowErr?.message || '服务端校验未通过'
      }
    }
    if (imported > 0) {
      await loadRelayPresets(true)
    }
    if (!isUnmounted) {
      const notes: string[] = []
      if (skipped > 0) notes.push(`跳过无效 ${skipped} 条`)
      if (failed > 0) notes.push(`失败 ${failed} 条${firstErr ? `：${firstErr}` : ''}`)
      if (strippedForeign > 0) {
        notes.push(`已剥离 ${strippedForeign} 条跨实例失效频道绑定，载入后重选本地频道即可`)
      }
      if (strippedForeignBots > 0) {
        notes.push(`已解绑 ${strippedForeignBots} 条本实例不存在的协同 Bot`)
      }
      const suffix = notes.length > 0 ? `（${notes.join('；')}）` : ''
      toast(
        `已导入 ${imported} 套搬运方案预设${suffix}`,
        imported > 0 ? 'success' : failed > 0 ? 'error' : 'info',
      )
    }
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '导入搬运预设 JSON 失败', 'error')
  } finally {
    if (!isUnmounted) importingPresets.value = false
    input.value = ''
  }
}

// 在线洗稿与过滤规则试跑预览状态
const showPreviewBox = ref(false)
const sampleText = ref('')
const sampleIsForwarded = ref(false)
const sampleHasMedia = ref(false)
const previewBusy = ref(false)
const previewResult = ref<{
  passed: boolean
  modified: boolean
  output_text: string
  utf16_len: number
  max_utf16_len: number
  truncated: boolean
  ai_used: boolean
  ai_error: string | null
  reason: string
} | null>(null)

async function runRelayPreview() {
  if (previewBusy.value) return
  if (!sampleText.value.trim() && !sampleHasMedia.value) {
    return toast('请先粘贴一条源频道示例消息（或勾选「含媒体附件」）', 'error')
  }
  const seq = ++previewSeq
  previewBusy.value = true
  try {
    const res = await api.previewRelayPipeline({
      sample_text: sampleText.value,
      source_title: sources.value[0]?.group_title || '示例源频道',
      include_keywords: includeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      exclude_keywords: excludeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      replacements: parseReplacements(),
      strip_links: stripLinks.value,
      prepend_header: prependHeader.value.trim(),
      append_footer: appendFooter.value.trim(),
      ai_rewrite: aiRewrite.value,
      ai_prompt: aiPrompt.value.trim(),
      skip_forwarded: skipForwarded.value,
      skip_media_only: skipMediaOnly.value,
      require_media: requireMedia.value,
      min_text_len: Math.max(0, Math.min(2000, Math.floor(Number(minTextLen.value) || 0))),
      sample_is_forwarded: sampleIsForwarded.value,
      sample_has_media: sampleHasMedia.value,
    })
    if (isUnmounted || seq !== previewSeq) return
    previewResult.value = res
  } catch (e: any) {
    if (!isUnmounted && seq === previewSeq) toast(e?.message || '预览洗稿规则失败', 'error')
  } finally {
    if (!isUnmounted && seq === previewSeq) previewBusy.value = false
  }
}

const relayTasks = computed(() => store.tasks.filter((t) => t.kind === 'channel_relay'))

/** 近 7 日跨模块禁言/拒发账本索引 (`account_id:group_id` -> 拒发原因)，实时透视已选发布目标风险。 */
const writeBlockedTargetMap = ref<Map<string, string>>(new Map())

function loadRelayWriteBlockMap() {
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

function relayTargetWriteBlockReason(t: BroadcastTarget): string {
  return writeBlockedTargetMap.value.get(`${t.account_id}:${t.group_id}`) || ''
}

const writeBlockedRelayTargets = computed(() =>
  targets.value.filter((t) => Boolean(relayTargetWriteBlockReason(t))),
)

function removeWriteBlockedRelayTargets() {
  const before = targets.value.length
  targets.value = targets.value.filter((t) => !relayTargetWriteBlockReason(t))
  const removed = before - targets.value.length
  if (removed > 0) {
    toast(`已剔除 ${removed} 个命中近 7 日禁言/拒发账本的发布目标`, 'success')
  }
}

function jumpToWriteBlockedDirectory() {
  store.groupDirPresetFilter = { scope: 'write_blocked' }
  emit('navigate', 'group_directory')
}

/** 检测监听源与发布目标是否存在同 group_id 重叠（防止 7×24 死循环自转发）。 */
const sourceGroupIdSet = computed(() => new Set(sources.value.map((s) => s.group_id)))
const selfRelayOverlaps = computed(() => {
  const seen = new Set<number>()
  const list: { group_id: number; group_title: string }[] = []
  for (const t of targets.value) {
    if (sourceGroupIdSet.value.has(t.group_id) && !seen.has(t.group_id)) {
      seen.add(t.group_id)
      list.push({ group_id: t.group_id, group_title: t.group_title || String(t.group_id) })
    }
  }
  return list
})

function removeOverlappingTargets() {
  const srcSet = sourceGroupIdSet.value
  const before = targets.value.length
  targets.value = targets.value.filter((t) => !srcSet.has(t.group_id))
  const removed = before - targets.value.length
  if (removed > 0) {
    toast(`已从发布目标中移除 ${removed} 个与监听源冲突的频道/群组`, 'success')
  }
}

function removeSourceAt(idx: number) {
  sources.value.splice(idx, 1)
}

const showRelayTopicEditor = ref(false)
const showRelaySourceTopicEditor = ref(false)
const relayTopicsCache = ref<Record<string, { is_forum: boolean; topics: ForumTopicInfo[] }>>({})
const loadingRelayTopicKey = ref('')

function relayTopicKey(t: BroadcastTarget): string {
  return `${t.account_id}:${t.group_id}`
}

async function fetchRelayTopicsForTarget(t: BroadcastTarget) {
  const key = relayTopicKey(t)
  if (loadingRelayTopicKey.value === key) return
  loadingRelayTopicKey.value = key
  try {
    const res = await api.listForumTopics(t.account_id, t.group_id, {
      access_hash: t.access_hash,
      limit: 100,
    })
    if (isUnmounted) return
    relayTopicsCache.value = {
      ...relayTopicsCache.value,
      [key]: { is_forum: res.is_forum, topics: res.topics || [] },
    }
    if (!res.is_forum) {
      toast(`「${t.group_title}」不是话题超级群（无需指定子话题）`, 'info')
    } else if (res.topics.length === 0) {
      toast(`「${t.group_title}」未读取到可用子话题`, 'info')
    } else {
      toast(`已读取「${t.group_title}」${res.topics.length} 个子话题`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '读取群子话题失败', 'error')
  } finally {
    if (!isUnmounted && loadingRelayTopicKey.value === key) loadingRelayTopicKey.value = ''
  }
}

function relayTopicOptionsFor(t: BroadcastTarget, emptyLabel = '默认通用区') {
  const entry = relayTopicsCache.value[relayTopicKey(t)]
  if (!entry || !entry.is_forum) return []
  return [
    { value: '', label: emptyLabel },
    ...entry.topics.map((tp) => ({
      value: String(tp.id),
      label: `${tp.pinned ? '📌 ' : ''}${tp.closed ? '🔒 ' : ''}#${tp.id} ${tp.title}`,
    })),
  ]
}

function removeTargetAt(idx: number) {
  targets.value.splice(idx, 1)
}

function onPickSources(list: BroadcastTarget[]) {
  if (list.length === 0) {
    sources.value = []
    return
  }
  const primaryAcc = list[0].account_id
  const sameAcc = list.filter((g) => g.account_id === primaryAcc)
  if (sameAcc.length < list.length) {
    toast('多源实时监听需使用同一个读取账号，已自动保留首账号下的监听源', 'info')
  }
  sources.value = sameAcc.slice(0, 20)
}

function onPickTargets(list: BroadcastTarget[]) {
  targets.value = list.slice(0, 50)
}

function parseReplacements(): TextReplacementRule[] {
  const rules: TextReplacementRule[] = []
  for (const line of replacementsText.value.split('\n')) {
    const t = line.trim()
    if (!t) continue
    let rawFind = ''
    let replace = ''
    const idx = t.indexOf('=>')
    if (idx > 0) {
      rawFind = t.slice(0, idx).trim()
      replace = t.slice(idx + 2).trim()
    } else if (t.includes('->')) {
      const j = t.indexOf('->')
      rawFind = t.slice(0, j).trim()
      replace = t.slice(j + 2).trim()
    }
    if (!rawFind) continue
    if (/^regex:/i.test(rawFind)) {
      const pattern = rawFind.slice(6).trim()
      if (pattern) rules.push({ find: pattern, replace, is_regex: true })
    } else {
      rules.push({ find: rawFind, replace, is_regex: false })
    }
  }
  return rules
}

async function startRelay() {
  if (launching.value) return
  if (sources.value.length === 0) return toast('请先选择至少一个监听源频道或群组', 'error')
  const botTargets = parsePublishBotTargets()
  const hasBotPublish = Boolean(publishBotId.value.trim()) && botTargets.length > 0
  if (publishBotId.value.trim() && botTargets.length === 0) {
    return toast('已选择协同发布 Bot，请至少填写 1 个 Bot 发布目标（@频道名 或 -100...）', 'error')
  }
  if (targets.value.length === 0 && !hasBotPublish) {
    return toast('请先选择个人号发布目标，或启用下方「托管 Bot 官方通道发布」并填写目标频道', 'error')
  }
  if (selfRelayOverlaps.value.length > 0) {
    const names = selfRelayOverlaps.value.slice(0, 3).map((x) => `「${x.group_title}」`).join('、')
    return toast(`监听源与发布目标存在相同频道/群组（${names}），请先移除冲突目标以防死循环自转发`, 'error')
  }
  const timingErr = validateRelayTiming()
  if (timingErr) return toast(timingErr, 'error')
  launching.value = true
  try {
    const task = await api.createRelayTask({
      name: taskName.value.trim() || undefined,
      sources: sanitizeRelayTargets(sources.value),
      targets: sanitizeRelayTargets(targets.value),
      poll_interval_secs: Math.max(5, Math.min(3600, Math.floor(Number(pollIntervalSecs.value) || 15))),
      send_interval: resolveRelaySendInterval(),
      send_interval_max:
        sendIntervalMax.value !== '' && Number(sendIntervalMax.value) > 0
          ? Math.max(1, Math.min(3600, Math.floor(Number(sendIntervalMax.value))))
          : null,
      include_keywords: includeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      exclude_keywords: excludeKeywordsText.value
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean),
      replacements: parseReplacements(),
      strip_links: stripLinks.value,
      prepend_header: prependHeader.value.trim(),
      append_footer: appendFooter.value.trim(),
      drop_author: dropAuthor.value,
      ai_rewrite: aiRewrite.value,
      ai_prompt: aiPrompt.value.trim(),
      no_webpage: noWebpage.value,
      silent: silent.value,
      active_start: activeStart.value.trim() || null,
      active_end: activeEnd.value.trim() || null,
      standby_tag: standbyTag.value,
      backfill_count: Math.max(0, Math.min(30, Math.floor(Number(backfillCount.value) || 0))),
      skip_forwarded: skipForwarded.value,
      skip_media_only: skipMediaOnly.value,
      require_media: requireMedia.value,
      dedup_window_mins: Math.max(0, Math.min(10080, Math.floor(Number(dedupWindowMins.value) || 0))),
      min_text_len: Math.max(0, Math.min(2000, Math.floor(Number(minTextLen.value) || 0))),
      publish_bot_id: publishBotId.value.trim(),
      publish_bot_targets: botTargets,
      publish_bot_buttons: publishBotButtons.value,
      publish_bot_protect_content: publishBotProtectContent.value,
      publish_bot_pin_after_send: publishBotPinAfterSend.value,
      publish_bot_auto_delete_after_mins: Math.max(
        0,
        Math.min(1440, Math.floor(Number(publishBotAutoDeleteMins.value) || 0)),
      ),
    })
    if (isUnmounted) return
    const bf = Math.max(0, Math.min(30, Math.floor(Number(backfillCount.value) || 0)))
    toast(
      bf > 0
        ? `7×24 频道实时搬运任务已启动（冷启动回溯最近 ${bf} 条历史帖）`
        : '7×24 频道实时搬运任务已启动（已记录最新水位）',
      'success',
    )
    store.detailTaskId = task.id
    taskName.value = ''
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动频道搬运失败', 'error')
  } finally {
    if (!isUnmounted) launching.value = false
  }
}

const taskActionBusy = ref(false)
async function stop(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.stopTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止搬运任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function resume(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.resumeTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复搬运任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function del(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const ok = await askConfirm({
      title: '删除频道搬运任务',
      message: '确定删除该搬运任务记录？不会撤回已搬运发布的消息。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除搬运任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <div class="card space-y-4 p-5">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2">
            <Repeat class="h-4 w-4 text-[var(--accent)]" />
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">7×24 频道 / 群组实时搬运与 AI 洗稿</h3>
          </div>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            持续监听源频道/源群新帖（支持多图相册组与跨号媒体直传）；容器重启自动断点续传，支持无痕复制、外链剥离、品牌词替换与大模型自动洗稿翻译。
          </p>
        </div>
        <div class="flex shrink-0 flex-wrap items-center gap-2">
          <button
            type="button"
            class="btn"
            title="查看各监听源频道的累计搬运产出、连续拉取报错与 >24h 断更静默状态"
            @click="openRelaySourceHealthModal"
          >
            <Activity
              class="h-3.5 w-3.5"
              :class="
                relayErrorSourceCount > 0
                  ? 'text-rose-500'
                  : relaySilentSourceCount > 0
                    ? 'text-amber-500'
                    : 'text-emerald-600 dark:text-emerald-400'
              "
            />
            监听源健康诊断
            <span v-if="relayErrorSourceCount > 0" class="badge badge-red tabular-nums">
              异常 {{ relayErrorSourceCount }}
            </span>
            <span v-else-if="relaySilentSourceCount > 0" class="badge badge-amber tabular-nums">
              断更 {{ relaySilentSourceCount }}
            </span>
            <span v-else-if="sourceHealthItems.length > 0" class="badge badge-gray tabular-nums">
              {{ sourceHealthItems.length }}
            </span>
          </button>
          <button type="button" class="btn" @click="showPreviewBox = !showPreviewBox">
            <FlaskConical class="h-3.5 w-3.5 text-[var(--accent)]" />
            {{ showPreviewBox ? '收起规则预览' : '测试过滤与洗稿' }}
          </button>
          <button class="btn btn-primary" :disabled="launching" @click="startRelay">
            <Play class="h-3.5 w-3.5" />
            {{ launching ? '启动中…' : '启动实时搬运' }}
          </button>
        </div>
      </div>

      <!-- 可复用搬运方案预设栏 -->
      <div class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs">
        <div class="flex flex-wrap items-center gap-2">
          <span class="inline-flex items-center gap-1 font-medium text-[var(--ink-secondary)]">
            <Bookmark class="h-3.5 w-3.5 text-[var(--accent)]" />
            搬运方案预设
          </span>
          <AppSelect
            :model-value="selectedPresetId"
            :options="[
              { value: '', label: presets.length > 0 ? `选择已存预设 (${presets.length})…` : '暂无已存搬运预设' },
              ...presets.map((p) => ({ value: p.id, label: p.name })),
            ]"
            size="xs"
            surface="card"
            fit
            :disabled="presetBusy"
            :menu-min-width="200"
            @update:model-value="onSelectPreset($event)"
          />
          <button
            v-if="selectedPresetId"
            type="button"
            class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
            :disabled="presetBusy"
            title="删除当前选中的搬运预设"
            @click="removeSelectedPreset"
          >
            <Trash2 class="h-3 w-3" />
            删除预设
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <input
            v-model="presetNameDraft"
            :disabled="presetBusy"
            class="input !w-52 !bg-[var(--surface)] !py-1 !text-xs"
            placeholder="方案名称（如：币圈快讯洗稿）"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229 && !presetBusy) { e.preventDefault(); saveCurrentAsPreset(false) } }"
          />
          <button
            type="button"
            class="btn btn-xs"
            :disabled="presetBusy"
            @click="saveCurrentAsPreset(false)"
          >
            <Save class="h-3 w-3" />
            {{ savingPreset ? '保存中…' : selectedPresetId ? '更新预设' : '存为预设' }}
          </button>
          <button
            v-if="selectedPresetId"
            type="button"
            class="btn btn-xs"
            :disabled="presetBusy"
            title="保留原预设，将当前配置另存为一份独立的新预设方案"
            @click="saveCurrentAsPreset(true)"
          >
            <CopyPlus class="h-3 w-3" />
            另存为
          </button>
          <input
            ref="presetImportInput"
            type="file"
            accept=".json,application/json"
            class="hidden"
            @change="onImportRelayPresetsJson"
          />
          <button
            type="button"
            class="btn btn-xs"
            :disabled="presetBusy"
            title="从团队共享或跨实例导出的 JSON 文件批量导入搬运过滤与洗稿预设"
            @click="presetImportInput?.click()"
          >
            <Upload class="h-3 w-3" />
            {{ importingPresets ? '导入中…' : '导入 JSON' }}
          </button>
          <button
            v-if="presets.length > 0"
            type="button"
            class="btn btn-xs"
            title="将全部搬运方案预设导出为 JSON 便于跨实例迁移或备份"
            @click="exportRelayPresetsJson"
          >
            <Download class="h-3 w-3" />
            导出 JSON
          </button>
        </div>
      </div>

      <!-- 源与目标选择 -->
      <div class="grid grid-cols-1 gap-3 md:grid-cols-12">
        <div class="md:col-span-4">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（选填）</label>
          <input v-model="taskName" class="input" placeholder="例如：行情快讯频道自动搬运" />
        </div>
        <div class="md:col-span-4">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            监听源频道 / 源群（同号最多 20 个）
          </label>
          <button type="button" class="btn w-full justify-between" @click="sourcePickerOpen = true">
            <span class="flex min-w-0 items-center gap-1.5 truncate">
              <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
              <span class="truncate" :class="sources.length ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                {{
                  sources.length === 0
                    ? '点击选择监听源频道…'
                    : sources.length === 1
                      ? `${sources[0].account_label} · ${sources[0].group_title}`
                      : `${sources[0].account_label} · 已选 ${sources.length} 个源`
                }}
              </span>
            </span>
            <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
          </button>
        </div>
        <div class="md:col-span-4">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
            发布目标频道 / 群组（支持多号多目标）
          </label>
          <button type="button" class="btn w-full justify-between" @click="targetPickerOpen = true">
            <span class="flex min-w-0 items-center gap-1.5 truncate">
              <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
              <span class="truncate" :class="targets.length ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                {{
                  targets.length === 0
                    ? '点击选择目标频道 / 群组…'
                    : targets.length === 1
                      ? `${targets[0].account_label} · ${targets[0].group_title}`
                      : `已选 ${targets.length} 个目标`
                }}
              </span>
            </span>
            <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
          </button>
        </div>
      </div>

      <!-- 托管 Bot 官方通道协同发布（按需折叠，启用时自动展示徽标与编辑区） -->
      <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/60 text-xs">
        <button
          type="button"
          class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-left"
          @click="showBotPublishPanel = !showBotPublishPanel"
        >
          <div class="flex flex-wrap items-center gap-2">
            <Bot class="h-4 w-4 text-[var(--accent)]" />
            <span class="font-semibold text-[var(--ink)]">托管 Bot 官方通道协同发布（选填）</span>
            <span v-if="publishBotId" class="badge badge-blue !py-0 !text-[10.5px]">
              已启用双引擎（CTA 按钮 / 防转发 / 自毁）
            </span>
            <span v-else class="text-[11px] text-[var(--muted)]">MTProto 无痕读源 + Bot 官方频道发帖</span>
          </div>
          <ChevronDown
            class="h-3.5 w-3.5 shrink-0 text-[var(--muted)] transition-transform"
            :class="showBotPublishPanel || publishBotId ? '' : '-rotate-90'"
          />
        </button>
        <div
          v-if="showBotPublishPanel || publishBotId"
          class="space-y-3 border-t border-[var(--line-subtle)] p-3.5"
        >
        <div class="grid gap-3 md:grid-cols-12">
          <div class="md:col-span-5">
            <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
              选择用于发帖的托管 Bot（需先设为目标频道管理员）
            </label>
            <AppSelect v-model="publishBotId" :options="publishBotOptions" size="sm" />
          </div>
          <div v-if="publishBotId" class="md:col-span-7">
            <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
              Bot 发布目标频道 / 群组（每行一个 <code class="mono">@channel</code>、<code class="mono">-100...</code> 或话题群 <code class="mono">-100...#话题ID</code>）
            </label>
            <textarea
              v-model="publishBotTargetsText"
              rows="2"
              class="textarea mono !bg-[var(--surface)] text-xs"
              placeholder="@my_official_channel&#10;-1001987654321&#10;-1001987654321#42"
            ></textarea>
            <div
              v-if="
                publishBotDiagnostics.botAbnormal ||
                publishBotDiagnostics.invalid.length > 0 ||
                publishBotDiagnostics.duplicates > 0 ||
                publishBotDiagnostics.incompleteButtons > 0
              "
              class="mt-1.5 flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-amber-300/75 bg-amber-50/80 px-2.5 py-1.5 text-[11px] text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200"
            >
              <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5">
                <span v-if="publishBotDiagnostics.botAbnormal" class="font-medium text-rose-600 dark:text-rose-400">
                  所选 Bot 状态异常（{{ publishBotDiagnostics.botStatus }}）
                </span>
                <span v-if="publishBotDiagnostics.invalid.length > 0">
                  无效目标 {{ publishBotDiagnostics.invalid.length }} 条（需 @频道名 或 -100…）
                </span>
                <span v-if="publishBotDiagnostics.duplicates > 0">
                  重复目标 {{ publishBotDiagnostics.duplicates }} 条
                </span>
                <span v-if="publishBotDiagnostics.incompleteButtons > 0">
                  {{ publishBotDiagnostics.incompleteButtons }} 个 CTA 按钮缺少文字或跳转值
                </span>
              </div>
              <button
                v-if="publishBotDiagnostics.invalid.length > 0 || publishBotDiagnostics.duplicates > 0"
                type="button"
                class="btn btn-xs !py-0.5 !text-[10.5px]"
                @click="cleanPublishBotTargets"
              >
                一键清洗去重
              </button>
            </div>
            <div v-if="loadingBotGroups" class="mt-1 text-[11px] text-[var(--muted)]">
              正在读取该 Bot 已收录的群组/频道…
            </div>
            <div v-else-if="selectedBotGroups.length > 0" class="mt-1.5 flex flex-wrap items-center gap-1">
              <span class="text-[11px] text-[var(--muted)]">快速点选已收录目标：</span>
              <button
                v-for="g in selectedBotGroups.slice(0, 10)"
                :key="g.chat_id"
                type="button"
                class="badge badge-gray cursor-pointer hover:border-[var(--accent)] !py-0.5 !text-[10.5px]"
                @click="appendBotTargetLine(g.username ? `@${g.username}` : String(g.chat_id))"
              >
                + {{ g.title || g.chat_id }}
              </button>
            </div>
          </div>
        </div>
        <div v-if="publishBotId" class="space-y-2 border-t border-[var(--line-subtle)] pt-2.5">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex flex-wrap items-center gap-3 text-[11.5px] text-[var(--ink-secondary)]">
              <label class="inline-flex cursor-pointer items-center gap-1.5">
                <input v-model="publishBotProtectContent" type="checkbox" class="rounded" />
                <span>防转发/保存（<code class="mono">protect_content</code>）</span>
              </label>
              <label class="inline-flex cursor-pointer items-center gap-1.5">
                <input v-model="publishBotPinAfterSend" type="checkbox" class="rounded" />
                <span>发后静默置顶（<code class="mono">pinChatMessage</code>）</span>
              </label>
              <label class="inline-flex items-center gap-1.5" title="搬运帖发出后持久化定时自动撤回（0 = 不删，1–1440 分钟，相册整组清理）">
                <span class="text-[var(--muted)]">发后自毁(分):</span>
                <input
                  v-model.number="publishBotAutoDeleteMins"
                  type="number"
                  min="0"
                  max="1440"
                  class="input !w-20 !py-0.5 text-center tabular-nums text-xs"
                  placeholder="0"
                />
              </label>
            </div>
            <div class="flex items-center gap-1.5">
              <button type="button" class="btn btn-xs" @click="fillSampleRelayBotButtons">
                填入双按钮模板
              </button>
              <button type="button" class="btn btn-xs" @click="addRelayBotButtonRow">
                <Plus class="h-3 w-3" />
                添加 CTA 按钮行
              </button>
            </div>
          </div>
          <div v-if="publishBotButtons.length > 0" class="space-y-1.5">
            <div
              v-for="(row, rIdx) in publishBotButtons"
              :key="rIdx"
              class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface)] p-2"
            >
              <div class="flex items-center justify-between text-[10.5px] text-[var(--muted)]">
                <span>第 {{ rIdx + 1 }} 行贴底按钮</span>
                <div class="flex items-center gap-2">
                  <button
                    type="button"
                    class="text-[var(--accent)] hover:underline"
                    @click="row.length < 4 && row.push({ text: '', url: '', callback_data: '', web_app_url: '', copy_text: '' })"
                  >
                    + 同行加按钮
                  </button>
                  <button
                    type="button"
                    class="text-rose-500 hover:underline"
                    @click="publishBotButtons.splice(rIdx, 1)"
                  >
                    删整行
                  </button>
                </div>
              </div>
              <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-12 gap-1.5">
                <input v-model="btn.text" class="input col-span-3 !py-0.5 text-[11.5px]" placeholder="按钮文字（如：🚀 立即体验）" />
                <select
                  :value="relayBtnKind(btn)"
                  class="input col-span-3 !py-0.5 text-[11.5px]"
                  @change="setRelayBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                >
                  <option v-for="opt in RELAY_BOT_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                    {{ opt.label }}
                  </option>
                </select>
                <input
                  :value="relayBtnValue(btn)"
                  class="input mono col-span-5 !py-0.5 text-[11.5px]"
                  :placeholder="relayBtnPlaceholder(btn)"
                  @input="setRelayBtnValue(btn, ($event.target as HTMLInputElement).value)"
                />
                <button type="button" class="btn btn-ghost btn-xs col-span-1 text-rose-500" @click="row.splice(bIdx, 1)">
                  <X class="h-3 w-3" />
                </button>
              </div>
            </div>
          </div>
        </div>
        </div>
      </div>

      <!-- 近 7 日禁言/拒发发布目标风险提醒 -->
      <div
        v-if="writeBlockedRelayTargets.length > 0"
        class="flex flex-wrap items-center justify-between gap-2.5 rounded-[8px] border border-amber-300/80 bg-amber-50/85 px-3.5 py-2.5 text-xs text-amber-900 dark:border-amber-500/40 dark:bg-amber-500/15 dark:text-amber-200"
      >
        <div class="flex min-w-0 items-center gap-2">
          <AlertTriangle class="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
          <span>
            检测到 <strong>{{ writeBlockedRelayTargets.length }}</strong> 个已选发布目标命中近 7 日禁言/拒发账本，7×24 搬运时将自动零网络跳过以防风控。
          </span>
        </div>
        <div class="flex shrink-0 flex-wrap items-center gap-1.5">
          <button
            type="button"
            class="btn btn-xs"
            @click="removeWriteBlockedRelayTargets"
          >
            一键剔除禁言目标 ({{ writeBlockedRelayTargets.length }})
          </button>
          <button
            type="button"
            class="btn btn-xs"
            @click="jumpToWriteBlockedDirectory"
          >
            去群组资产库解除 →
          </button>
        </div>
      </div>

      <!-- 自转发死循环冲突告警 -->
      <div
        v-if="selfRelayOverlaps.length > 0"
        class="flex flex-wrap items-center justify-between gap-2.5 rounded-[8px] border border-rose-300/80 bg-rose-50/85 px-3.5 py-2.5 text-xs text-rose-800 dark:border-rose-500/40 dark:bg-rose-500/15 dark:text-rose-200"
      >
        <div class="flex min-w-0 items-center gap-2">
          <AlertTriangle class="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
          <span>
            检测到监听源与发布目标包含相同频道/群组（{{
              selfRelayOverlaps
                .slice(0, 3)
                .map((x) => `「${x.group_title}」`)
                .join('、')
            }}{{ selfRelayOverlaps.length > 3 ? ` 等 ${selfRelayOverlaps.length} 个` : '' }}），直接启动将触发 7×24 死循环自转发。
          </span>
        </div>
        <button
          type="button"
          class="btn btn-danger btn-xs shrink-0"
          @click="removeOverlappingTargets"
        >
          一键剔除冲突目标
        </button>
      </div>

      <!-- 已选源与目标芯片预览（支持快速单个移除，载入预设/任务时一目了然） -->
      <div
        v-if="sources.length > 0 || targets.length > 0"
        class="surface-muted space-y-2 rounded-[8px] px-3.5 py-2.5 text-xs"
      >
        <div v-if="sources.length > 0" class="flex flex-wrap items-center gap-1.5">
          <span class="shrink-0 font-medium text-[var(--ink-secondary)]">
            监听源 ({{ sources.length }})：
          </span>
          <span
            v-for="(s, idx) in sources.slice(0, 12)"
            :key="`src-${s.account_id}-${s.group_id}-${s.topic_id || 0}-${idx}`"
            class="badge badge-blue inline-flex items-center gap-1"
          >
            <span class="max-w-[200px] truncate">
              {{ s.group_title || s.group_id }}{{ s.topic_id ? ` #${s.topic_id}` : '' }}
            </span>
            <button
              type="button"
              class="ml-0.5 rounded-full p-0.5 hover:bg-black/10 dark:hover:bg-white/15"
              title="移除该监听源"
              @click="removeSourceAt(idx)"
            >
              <X class="h-2.5 w-2.5" />
            </button>
          </span>
          <span v-if="sources.length > 12" class="text-[11px] text-[var(--muted)]">
            …共 {{ sources.length }} 个
          </span>
          <button
            type="button"
            class="ml-auto text-[11.5px] font-medium text-[var(--accent)] hover:underline"
            @click="showRelaySourceTopicEditor = !showRelaySourceTopicEditor"
          >
            {{ showRelaySourceTopicEditor ? '收起源子话题' : '源 Forum 子话题' }}
          </button>
        </div>
        <div
          v-if="showRelaySourceTopicEditor && sources.length > 0"
          class="grid max-h-48 grid-cols-1 gap-1.5 overflow-y-auto border-t border-[var(--line-subtle)] pt-2 sm:grid-cols-2"
        >
          <div
            v-for="(s, idx) in sources"
            :key="`rs-${s.account_id}-${s.group_id}-${idx}`"
            class="flex flex-wrap items-center justify-between gap-1.5 rounded bg-[var(--surface)] px-2.5 py-1.5"
          >
            <span class="min-w-0 flex-1 truncate text-[var(--ink)]">
              源：{{ s.group_title || s.group_id }}
            </span>
            <div class="flex shrink-0 items-center gap-1.5">
              <AppSelect
                v-if="relayTopicsCache[relayTopicKey(s)]?.is_forum && relayTopicsCache[relayTopicKey(s)].topics.length > 0"
                :model-value="s.topic_id && Number(s.topic_id) > 0 ? String(Math.floor(Number(s.topic_id))) : ''"
                :options="relayTopicOptionsFor(s, '全部话题（整群）')"
                size="xs"
                fit
                :menu-min-width="180"
                @update:model-value="(val) => { s.topic_id = val ? Number(val) : null }"
              />
              <span
                v-else-if="relayTopicsCache[relayTopicKey(s)] && !relayTopicsCache[relayTopicKey(s)].is_forum"
                class="text-[10.5px] text-[var(--muted)]"
              >
                普通频道/群
              </span>
              <input
                v-else
                v-model.number="s.topic_id"
                type="number"
                min="1"
                class="input tabular-nums !w-20 !py-0.5 !text-xs"
                placeholder="全部话题"
              />
              <button
                type="button"
                class="btn btn-xs !px-2 !py-0.5 !text-[10.5px]"
                :disabled="loadingRelayTopicKey === relayTopicKey(s)"
                @click="fetchRelayTopicsForTarget(s)"
              >
                {{ loadingRelayTopicKey === relayTopicKey(s) ? '读取中…' : '读取话题' }}
              </button>
            </div>
          </div>
        </div>
        <div v-if="targets.length > 0" class="flex flex-wrap items-center gap-1.5">
          <span class="shrink-0 font-medium text-[var(--ink-secondary)]">
            发布目标 ({{ targets.length }})：
          </span>
          <span
            v-for="(t, idx) in targets.slice(0, 12)"
            :key="`tgt-${t.account_id}-${t.group_id}-${t.topic_id || 0}`"
            class="badge inline-flex items-center gap-1"
            :class="
              sourceGroupIdSet.has(t.group_id)
                ? 'badge-red'
                : relayTargetWriteBlockReason(t)
                  ? 'badge-amber'
                  : 'badge-green'
            "
            :title="
              sourceGroupIdSet.has(t.group_id)
                ? '与监听源重叠（存在死循环自转发风险）'
                : relayTargetWriteBlockReason(t)
                  ? `近 7 日禁言/拒发跳过（${relayTargetWriteBlockReason(t)}）`
                  : `${t.account_label} → ${t.group_title}`
            "
          >
            <span class="max-w-[220px] truncate">
              {{ t.account_label }} → {{ t.group_title || t.group_id
              }}{{ t.topic_id ? ` #${t.topic_id}` : '' }}{{ relayTargetWriteBlockReason(t) ? ' [禁言]' : '' }}
            </span>
            <button
              type="button"
              class="ml-0.5 rounded-full p-0.5 hover:bg-black/10 dark:hover:bg-white/15"
              title="移除该发布目标"
              @click="removeTargetAt(idx)"
            >
              <X class="h-2.5 w-2.5" />
            </button>
          </span>
          <span v-if="targets.length > 12" class="text-[11px] text-[var(--muted)]">
            …共 {{ targets.length }} 个
          </span>
          <button
            type="button"
            class="ml-auto text-[11.5px] font-medium text-[var(--accent)] hover:underline"
            @click="showRelayTopicEditor = !showRelayTopicEditor"
          >
            {{ showRelayTopicEditor ? '收起子话题配置' : 'Forum 子话题配置' }}
          </button>
        </div>
        <div
          v-if="showRelayTopicEditor && targets.length > 0"
          class="grid max-h-48 grid-cols-1 gap-1.5 overflow-y-auto border-t border-[var(--line-subtle)] pt-2 sm:grid-cols-2"
        >
          <div
            v-for="(t, idx) in targets"
            :key="`rt-${t.account_id}-${t.group_id}-${idx}`"
            class="flex flex-wrap items-center justify-between gap-1.5 rounded bg-[var(--surface)] px-2.5 py-1.5"
          >
            <span class="min-w-0 flex-1 truncate text-[var(--ink)]">
              {{ t.account_label }} → {{ t.group_title || t.group_id }}
            </span>
            <div class="flex shrink-0 items-center gap-1.5">
              <AppSelect
                v-if="relayTopicsCache[relayTopicKey(t)]?.is_forum && relayTopicsCache[relayTopicKey(t)].topics.length > 0"
                :model-value="t.topic_id && Number(t.topic_id) > 0 ? String(Math.floor(Number(t.topic_id))) : ''"
                :options="relayTopicOptionsFor(t)"
                size="xs"
                fit
                :menu-min-width="180"
                @update:model-value="(val) => { t.topic_id = val ? Number(val) : null }"
              />
              <span
                v-else-if="relayTopicsCache[relayTopicKey(t)] && !relayTopicsCache[relayTopicKey(t)].is_forum"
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
              />
              <button
                type="button"
                class="btn btn-xs !px-2 !py-0.5 !text-[10.5px]"
                :disabled="loadingRelayTopicKey === relayTopicKey(t)"
                @click="fetchRelayTopicsForTarget(t)"
              >
                {{ loadingRelayTopicKey === relayTopicKey(t) ? '读取中…' : '读取话题' }}
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- 节奏与值守窗口 -->
      <div class="grid grid-cols-2 gap-3 md:grid-cols-6">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">轮询间隔（秒）</label>
          <input v-model.number="pollIntervalSecs" type="number" min="5" max="3600" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">多目标发送间隔（秒）</label>
          <input v-model.number="sendInterval" type="number" min="0" max="3600" class="input tabular-nums" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机上限（秒）</label>
          <input v-model="sendIntervalMax" type="number" min="0" max="3600" class="input tabular-nums" placeholder="固定" />
        </div>
        <div>
          <label
            class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]"
            title="新开频道首次启动时，自动搬运源频道最近 N 条历史帖（0 表示跳过历史，最大 30）"
          >
            冷启动回溯（条）
          </label>
          <input v-model.number="backfillCount" type="number" min="0" max="30" class="input tabular-nums" placeholder="0" />
        </div>
        <div class="col-span-2">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">活跃搬运时段（留空 7×24 全天）</label>
          <div class="flex items-center gap-1.5">
            <input v-model="activeStart" type="time" class="input !text-xs" />
            <span class="text-xs text-[var(--muted)]">~</span>
            <input v-model="activeEnd" type="time" class="input !text-xs" />
          </div>
        </div>
      </div>

      <!-- 关键词过滤 & 清洗替换规则（可折叠手风琴） -->
      <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 text-xs">
        <button
          type="button"
          class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-left"
          @click="showFilterRulesPanel = !showFilterRulesPanel"
        >
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-semibold text-[var(--ink)]">关键词过滤、广告屏蔽词与正则文本替换</span>
            <span v-if="includeKeywordsText.trim()" class="badge badge-blue !py-0 !text-[10px]">含白名单</span>
            <span v-if="excludeKeywordsText.trim()" class="badge badge-amber !py-0 !text-[10px]">已设屏蔽词</span>
            <span v-if="replacementsText.trim()" class="badge badge-green !py-0 !text-[10px]">已设清洗替换</span>
          </div>
          <ChevronDown
            class="h-3.5 w-3.5 shrink-0 text-[var(--muted)] transition-transform"
            :class="showFilterRulesPanel ? '' : '-rotate-90'"
          />
        </button>
        <div
          v-if="showFilterRulesPanel"
          class="grid grid-cols-1 gap-3 border-t border-[var(--line-subtle)] bg-[var(--surface)] p-3.5 md:grid-cols-3"
        >
        <div class="flex flex-col">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            关键词白名单（留空全搬，每行一个）
          </label>
          <textarea v-model="includeKeywordsText" rows="3" class="textarea mt-auto text-xs" placeholder="例如：&#10;BTC&#10;快讯"></textarea>
        </div>
        <div class="flex flex-col">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            广告 / 排除词（命中跳过，每行一个）
          </label>
          <textarea v-model="excludeKeywordsText" rows="3" class="textarea mt-auto text-xs" placeholder="广告&#10;赞助&#10;博彩"></textarea>
        </div>
        <div class="flex flex-col">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            顺序文本替换（<code>旧词 => 新词</code>，正则请加 <code>regex:</code> 前缀）
          </label>
          <textarea
            v-model="replacementsText"
            rows="3"
            class="textarea mono mt-auto text-xs"
            placeholder="@old_channel => @my_brand&#10;regex:来源[:：]\s*\S+ => "
          ></textarea>
        </div>
        </div>
      </div>

      <!-- 洗稿与发布选项（可折叠高级策略区，折叠态显示已启用开关徽标） -->
      <div class="surface-muted rounded-[8px] text-xs">
        <button
          type="button"
          class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-left"
          @click="showRewriteOptionsPanel = !showRewriteOptionsPanel"
        >
          <div class="flex flex-wrap items-center gap-1.5">
            <Sparkles class="h-3.5 w-3.5 text-[var(--accent)]" />
            <span class="font-semibold text-[var(--ink)]">洗稿、过滤、品牌前后缀与热备策略</span>
            <span v-if="dropAuthor" class="badge badge-blue !py-0 !text-[10px]">无痕转发</span>
            <span v-if="stripLinks" class="badge badge-amber !py-0 !text-[10px]">去外链</span>
            <span v-if="aiRewrite" class="badge badge-green !py-0 !text-[10px]">AI 洗稿</span>
            <span v-if="dedupWindowMins > 0" class="badge badge-gray !py-0 !text-[10px]">跨源去重</span>
            <span v-if="standbyTag" class="badge badge-blue !py-0 !text-[10px]">热备 #{{ standbyTag }}</span>
          </div>
          <ChevronDown
            class="h-3.5 w-3.5 shrink-0 text-[var(--muted)] transition-transform"
            :class="showRewriteOptionsPanel ? '' : '-rotate-90'"
          />
        </button>
        <div
          v-if="showRewriteOptionsPanel"
          class="space-y-3 border-t border-[var(--line-subtle)] p-3.5"
        >
        <div class="flex flex-wrap items-center gap-x-5 gap-y-2">
          <label class="flex cursor-pointer items-center gap-1.5 font-medium text-[var(--ink)]">
            <input v-model="dropAuthor" type="checkbox" />
            <span>无痕复制转发（隐藏原频道来源）</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="stripLinks" type="checkbox" />
            <span>自动剥离原文外链与 @引流号</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="skipForwarded" type="checkbox" />
            <span>跳过二手转发帖</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="skipMediaOnly" type="checkbox" />
            <span>跳过纯媒体无文案帖</span>
          </label>
          <label
            class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]"
            title="仅搬运包含图片、视频或文档附件的帖子，跳过纯文字水贴"
          >
            <input v-model="requireMedia" type="checkbox" />
            <span>仅搬运含媒体帖</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="noWebpage" type="checkbox" />
            <span>关闭网页卡片预览</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
            <input v-model="silent" type="checkbox" />
            <span>静默无提示音发送</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 font-semibold text-[var(--accent)]">
            <input v-model="aiRewrite" type="checkbox" />
            <Sparkles class="h-3.5 w-3.5" />
            <span>启用 AI 自动洗稿 / 跨语翻译</span>
          </label>
        </div>

        <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
          <div>
            <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
              顶部统一前缀（选填，支持 Spintax 与 <code v-pre>{{group_title}}</code>）
            </label>
            <input
              v-model="prependHeader"
              maxlength="500"
              class="input !bg-[var(--surface)] text-xs"
              placeholder="例如：🔥 【快讯】来源：{{group_title}}"
            />
          </div>
          <div>
            <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
              底部追加自有品牌/引流尾部（选填，支持 Spintax 与 <code v-pre>{{group_title}}</code>）
            </label>
            <input
              v-model="appendFooter"
              maxlength="1000"
              class="input !bg-[var(--surface)] text-xs"
              placeholder="例如：👇 商务合作请联系 @my_support"
            />
          </div>
        </div>

        <div v-if="aiRewrite">
          <label class="mb-1 block text-[11.5px] font-medium text-[var(--accent)]">
            AI 洗稿 / 翻译指令（留空按默认频道编辑风格改写）
          </label>
          <input
            v-model="aiPrompt"
            class="input !bg-[var(--surface)] text-xs"
            placeholder="例如：将英文快讯精准翻译为简练中文财经播报，保留所有数字和币种符号"
          />
        </div>

        <div class="grid grid-cols-1 gap-3 border-t border-[var(--line-subtle)]/70 pt-2.5 md:grid-cols-3">
          <div>
            <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
              跨源内容指纹去重（多源快讯防重复搬运）
            </label>
            <AppSelect
              v-model="dedupWindowMins"
              :options="DEDUP_WINDOW_OPTIONS"
              size="xs"
              surface="card"
            />
          </div>
          <div>
            <label
              class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]"
              title="清洗替换后正文少于该字符数则自动跳过（0 表示不限）"
            >
              最短正文字数门槛（0 = 不限）
            </label>
            <input
              v-model.number="minTextLen"
              type="number"
              min="0"
              max="2000"
              class="input !bg-[var(--surface)] !py-1 tabular-nums text-xs"
              placeholder="0"
            />
          </div>
          <div>
            <label class="mb-1 flex flex-wrap items-center justify-between gap-1 text-[11px] font-medium text-[var(--ink-secondary)]">
              <span>7×24 异常掉线热备替补标签池</span>
              <span
                v-if="relayStandbyReserve.tag"
                class="badge !px-1.5 !py-0 !text-[10px] tabular-nums"
                :class="relayStandbyReserve.depleted ? 'badge-red' : 'badge-green'"
              >
                {{
                  relayStandbyReserve.depleted
                    ? '0 可替补（已枯竭）'
                    : `余 ${relayStandbyReserve.unassignedHealthy} 号`
                }}
              </span>
            </label>
            <AppSelect
              v-model="standbyTag"
              :options="standbyTagOptions"
              size="xs"
              surface="card"
            />
          </div>
        </div>
        </div>
      </div>

      <!-- 在线过滤与洗稿规则模拟器 -->
      <div
        v-if="showPreviewBox"
        class="space-y-3 rounded-[8px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/35 p-4 text-xs"
      >
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
            <FlaskConical class="h-3.5 w-3.5 text-[var(--accent)]" />
            <span>在线试跑过滤、替换与 AI 洗稿效果（不触发真实发送）</span>
          </div>
          <button
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="previewBusy || (!sampleText.trim() && !sampleHasMedia)"
            @click="runRelayPreview"
          >
            <Play class="h-3 w-3" />
            {{ previewBusy ? '试跑中…' : '运行模拟测试' }}
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-4 text-[11.5px] text-[var(--ink-secondary)]">
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="sampleIsForwarded" type="checkbox" />
            <span>模拟为二手转发帖</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="sampleHasMedia" type="checkbox" />
            <span>模拟包含图片/视频/贴纸媒体</span>
          </label>
        </div>
        <textarea
          v-model="sampleText"
          rows="3"
          class="textarea !bg-[var(--surface)] text-xs"
          placeholder="粘贴一条源频道原始消息，例如：BTC 突破 100000 美元！更多快讯关注 @old_channel https://t.me/old_channel"
        ></textarea>
        <div
          v-if="previewResult"
          class="space-y-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3"
        >
          <div class="flex flex-wrap items-center gap-2">
            <span class="badge" :class="previewResult.passed ? 'badge-green' : 'badge-amber'">
              {{ previewResult.passed ? '允许搬运' : '已拦截跳过' }}
            </span>
            <span v-if="previewResult.ai_used" class="badge badge-blue">已应用 AI 洗稿</span>
            <span
              v-if="previewResult.passed"
              class="badge tabular-nums"
              :class="previewResult.truncated ? 'badge-amber' : 'badge-gray'"
              title="按 Telegram MTProto UTF-16 码元计量（媒体配文限 1024，纯文本限 4096）"
            >
              {{ previewResult.utf16_len }} / {{ previewResult.max_utf16_len }} UTF-16
            </span>
            <span v-if="previewResult.truncated" class="badge badge-amber">已自动保尾裁剪</span>
            <span class="text-[11.5px] text-[var(--muted)]">{{ previewResult.reason }}</span>
          </div>
          <div
            v-if="previewResult.ai_error"
            class="rounded bg-amber-50 px-2.5 py-1.5 text-[11px] text-amber-800 dark:bg-amber-500/15 dark:text-amber-200"
          >
            AI 洗稿未生效（已自动降级为规则洗稿输出）：{{ previewResult.ai_error }}
          </div>
          <pre
            v-if="previewResult.passed"
            class="max-h-48 overflow-y-auto whitespace-pre-wrap rounded bg-[var(--surface-alt)] p-2.5 text-xs text-[var(--ink)]"
          >{{ previewResult.output_text }}</pre>
        </div>
      </div>
    </div>

    <!-- 搬运任务列表 -->
    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          实时搬运任务 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ relayTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>成功 / 失败 / 跳过</th>
              <th>倒计时 / 摘要</th>
              <th class="w-52 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="relayTasks.length === 0">
              <td colspan="5" class="py-10 text-center text-xs text-[var(--muted)]">
                暂无频道搬运任务，选择源频道与目标频道后点击「启动实时搬运」。
              </td>
            </tr>
            <tr v-for="t in relayTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span>{{ t.name }}</span>
                  <span
                    v-if="(t.config as any)?.publish_bot_id"
                    class="badge badge-blue !py-0 !text-[10px]"
                    title="由托管 Bot 官方通道协同发布（支持贴底 CTA 按钮与防转发保护）"
                  >
                    Bot协同
                  </span>
                </div>
              </td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-600 dark:text-rose-400">{{ t.failed }}</span> /
                <span class="text-amber-600 dark:text-amber-400">{{ t.skipped }}</span>
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="ml-1 tabular-nums font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="text-right">
                <div class="inline-flex items-center gap-1.5">
                  <button
                    class="btn btn-xs"
                    title="将该任务的源/目标、替换规则与 AI 提示词载入上方编辑器复用或微调"
                    @click="loadFromRelayTask(t)"
                  >
                    <Pencil class="h-3 w-3" />
                    载入编辑
                  </button>
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="isTaskRunning(t.status)"
                    class="btn btn-danger btn-xs"
                    :disabled="taskActionBusy"
                    @click="stop(t.id)"
                  >
                    <Square class="h-3 w-3" />
                    停止
                  </button>
                  <button v-else-if="canResumeTask(t)" class="btn btn-primary btn-xs" :disabled="taskActionBusy" @click="resume(t.id)">恢复</button>
                  <button
                    v-if="!isTaskRunning(t.status)"
                    class="btn btn-ghost btn-xs"
                    :disabled="taskActionBusy"
                    @click="del(t.id)"
                  >
                    <Trash2 class="h-3 w-3" />
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <TargetPickerModal
      :open="sourcePickerOpen"
      :single="false"
      :groups-only="false"
      :initial-targets="sources"
      title="选择监听源频道 / 群组（支持多选同号源）"
      @close="sourcePickerOpen = false"
      @confirm="onPickSources"
    />
    <TargetPickerModal
      :open="targetPickerOpen"
      :single="false"
      :groups-only="false"
      :initial-targets="targets"
      title="选择搬运发布的目标频道 / 群组（可跨账号多选）"
      @close="targetPickerOpen = false"
      @confirm="onPickTargets"
    />

    <!-- 7×24 频道搬运监听源健康度与断更诊断弹窗 -->
    <div
      v-if="sourceHealthOpen"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-xs"
      @click.self="sourceHealthOpen = false"
    >
      <div class="card flex max-h-[82vh] w-full max-w-3xl flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div>
            <h4 class="text-sm font-semibold text-[var(--ink)]">
              监听源健康度与断更诊断（共 {{ sourceHealthItems.length }} 个监听源）
            </h4>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              实时追踪各上游源频道的成功搬运产出、过滤跳过量、失联报错与超过 24 小时断更静默状态，及时剔除死源或更换读取号。
            </p>
          </div>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="faultySourcesInComposerCount > 0"
              type="button"
              class="btn btn-primary btn-xs"
              title="将连续报错 ≥2 次或断更 ≥72 小时的异常监听源从当前搬运表单中一键剔除"
              @click="pruneFaultySourcesFromComposer"
            >
              表单剔除异常源 ({{ faultySourcesInComposerCount }})
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="sourceHealthLoading"
              @click="loadRelaySourceHealth(false)"
            >
              <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': sourceHealthLoading }" />
              刷新
            </button>
            <button
              v-if="sourceHealthItems.length > 0"
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="sourceHealthClearing"
              @click="clearAllRelaySourceHealth"
            >
              <Trash2 class="h-3.5 w-3.5" />
              清空记录
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="sourceHealthOpen = false">
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div class="flex-1 divide-y divide-[var(--line-subtle)] overflow-y-auto px-5 py-2 text-xs">
          <div v-if="sourceHealthLoading && sourceHealthItems.length === 0" class="py-12 text-center text-[var(--muted)]">
            正在读取监听源运行指标…
          </div>
          <div v-else-if="sourceHealthItems.length === 0" class="py-12 text-center text-[var(--muted)]">
            暂无监听源巡检记录，启动 7×24 实时搬运任务后将自动采集各源产出与健康度。
          </div>
          <div
            v-for="item in sourceHealthItems"
            :key="item.source_key"
            class="flex flex-wrap items-center justify-between gap-3 py-2.5"
          >
            <div class="min-w-0 flex-1 space-y-1">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="font-semibold text-[var(--ink)]">
                  {{ item.group_title || `频道 ${item.group_id}` }}
                  <template v-if="item.topic_id"> #{{ item.topic_id }}</template>
                </span>
                <span v-if="item.consecutive_errors >= 2" class="badge badge-red tabular-nums">
                  连续报错 {{ item.consecutive_errors }} 次
                </span>
                <span
                  v-else-if="item.silent_hours != null && item.silent_hours >= 24"
                  class="badge badge-amber tabular-nums"
                >
                  断更静默 {{ item.silent_hours }}h
                </span>
                <span v-else class="badge badge-green">监听正常</span>
                <span v-if="item.account_label" class="badge badge-gray">
                  读取号: {{ item.account_label }}
                </span>
              </div>
              <div class="flex flex-wrap items-center gap-3 tabular-nums text-[11px] text-[var(--muted)]">
                <span>已搬运 <strong class="text-emerald-700 dark:text-emerald-400">{{ item.relayed_count }}</strong> 帖</span>
                <span>过滤跳过 {{ item.skipped_count }} 帖</span>
                <span v-if="item.last_post_at">最近出帖: {{ item.last_post_at }}</span>
                <span v-if="item.last_checked_at">最近巡检: {{ item.last_checked_at }}</span>
              </div>
              <p v-if="item.last_error" class="text-[11px] text-rose-600 dark:text-rose-400">
                最近报错：{{ item.last_error }}
              </p>
            </div>
            <div class="flex shrink-0 items-center gap-1.5">
              <button
                v-if="isHealthSourceInComposer(item)"
                type="button"
                class="btn btn-xs"
                title="将该监听源从上方当前搬运表单中移除"
                @click="removeHealthSourceFromComposer(item)"
              >
                从表单移除
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-xs text-[var(--muted)]"
                title="移除此条历史记录"
                @click="dismissRelaySourceHealth(item.source_key)"
              >
                移除记录
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
