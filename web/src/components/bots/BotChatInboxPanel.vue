<script setup lang="ts">
/**
 * 托管 Bot 持久化双向客服对话台（跨重启留存消息，支持单 Bot / 全矩阵切换、未读标已读、快捷话术、AI 拟稿与 CRM 入池）。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  AlertTriangle,
  BookText,
  Bot,
  CheckCheck,
  Clock,
  Download,
  ExternalLink,
  History,
  Image as ImageIcon,
  Languages,
  MessageSquare,
  Paperclip,
  RefreshCw,
  Reply,
  Search,
  Send,
  Sparkles,
  Trash2,
  UserCheck,
  UserPlus,
  Users,
  WandSparkles,
  X,
} from 'lucide-vue-next'
import {
  api,
  type AiPolishStyle,
  type BotChatMessageRecord,
  type BotChatThreadSummary,
  type BotSubscriberRecord,
  type CustomerCrossTouchpoints,
  type LeadCrmStatus,
  type LeadPoolEntry,
} from '../../api/client'
import AppSelect from '../AppSelect.vue'
import EntityAvatar from '../EntityAvatar.vue'
import { askConfirm, refreshDashboard, store, toast } from '../../stores/app'
import { checkTelegramHtmlTagBalance } from '../../api/formatters'
import { timelineEventMeta } from '../../utils/chatFormat'

const props = defineProps<{
  botId: string
  botName?: string
  allUnreadTrigger?: number
  targetChatId?: number | null
  targetChatTrigger?: number
}>()

const emit = defineEmits<{
  (e: 'unread-change', totalUnread: number): void
  (e: 'navigate', tab: string): void
}>()

let isUnmounted = false
let pollTimer: ReturnType<typeof setInterval> | null = null
let msgLoadSeq = 0

const scopeAllBots = ref(false)
const unreadOnly = ref(false)
const search = ref('')
const loadingThreads = ref(false)
const threads = ref<BotChatThreadSummary[]>([])
const totalUnread = ref(0)

const activeThread = ref<BotChatThreadSummary | null>(null)
const loadingMessages = ref(false)
const messages = ref<BotChatMessageRecord[]>([])
const activeSubscriber = ref<BotSubscriberRecord | null>(null)
const activeCrmLead = ref<LeadPoolEntry | null>(null)
const activeCrossTouchpoints = ref<CustomerCrossTouchpoints | null>(null)
const chatScrollEl = ref<HTMLElement | null>(null)

const replyText = ref('')
const replyParseMode = ref<'html' | 'plain'>('html')
const replyPhotoUrl = ref('')
const replyToMsg = ref<BotChatMessageRecord | null>(null)
const fileUploadInput = ref<HTMLInputElement | null>(null)
const uploadingAttachment = ref(false)
const showPhotoInput = ref(false)
const showTplMenu = ref(false)
const tplSearch = ref('')
const slashActiveIdx = ref(0)
/** 按 `${bot_id}:${chat_id}` 暂存未发送草稿，切换查看其他客户会话时不丢半成品回复 */
const threadDrafts = new Map<string, string>()

const botReplyUtf16Limit = computed(() => (replyPhotoUrl.value.trim() ? 1024 : 4096))
const botReplyUtf16Len = computed(() => replyText.value.trim().length)
const botReplyOverLimit = computed(() => botReplyUtf16Len.value > botReplyUtf16Limit.value)
const showBotReplyCounter = computed(
  () => botReplyUtf16Len.value > (replyPhotoUrl.value.trim() ? 700 : 3200) || botReplyOverLimit.value,
)
const botReplyHtmlWarning = computed(() => {
  if (replyParseMode.value !== 'html' || !replyText.value.trim()) return ''
  return checkTelegramHtmlTagBalance(replyText.value)
})

const filteredBotTemplates = computed(() => {
  const q = tplSearch.value.trim().toLowerCase()
  const list = !q
    ? store.templates
    : store.templates.filter(
        (t) => t.name.toLowerCase().includes(q) || t.content.toLowerCase().includes(q),
      )
  return list.slice(0, 30)
})

const slashQuery = computed<string | null>(() => {
  if (!replyText.value.startsWith('/')) return null
  if (replyText.value.includes('\n')) return null
  return replyText.value.slice(1).trim().toLowerCase()
})

const slashMatches = computed(() => {
  if (slashQuery.value === null) return []
  const q = slashQuery.value
  return store.templates
    .filter((t) => !q || t.name.toLowerCase().includes(q) || t.content.toLowerCase().includes(q))
    .slice(0, 8)
})

const showSlashMenu = computed(() => slashQuery.value !== null && slashMatches.value.length > 0)

watch(slashMatches, () => {
  slashActiveIdx.value = 0
})

function threadDraftKey(t: BotChatThreadSummary | null): string {
  return t ? `${t.bot_id}:${t.chat_id}` : ''
}

watch(replyText, (val) => {
  const key = threadDraftKey(activeThread.value)
  if (!key) return
  if (val.trim()) threadDrafts.set(key, val)
  else threadDrafts.delete(key)
})
const sending = ref(false)
const draftingAi = ref(false)
const polishingAi = ref(false)
const showPolishMenu = ref(false)
const markingRead = ref(false)
const markingAllRead = ref(false)
const deletingThread = ref(false)
const syncingCrm = ref(false)
const updatingCrmStage = ref(false)
const showRecentTimeline = ref(false)

const otherUnreadThreadsCount = computed(() => {
  const cur = activeThread.value
  return threads.value.filter(
    (t) =>
      t.unread_count > 0 &&
      (!cur || t.bot_id !== cur.bot_id || t.chat_id !== cur.chat_id),
  ).length
})

function stepNextUnreadThread() {
  const cur = activeThread.value
  const unreadList = threads.value.filter(
    (t) =>
      t.unread_count > 0 &&
      (!cur || t.bot_id !== cur.bot_id || t.chat_id !== cur.chat_id),
  )
  if (unreadList.length === 0) {
    toast('当前列表已无其他未读 Bot 客服会话', 'info')
    return
  }
  void selectThread(unreadList[0])
}

const hasBotCrossCollisions = computed(() => {
  const ct = activeCrossTouchpoints.value
  if (!ct) return false
  return (
    (ct.other_accounts?.length || 0) > 0 ||
    (ct.other_bots?.length || 0) > 0 ||
    ct.dm_dedup_status === 'sent'
  )
})

function jumpToAccountFromBotInbox(accountId: string) {
  const t = activeThread.value
  if (!t) return
  store.historyJumpTarget = {
    accountId,
    dialogId: t.chat_id,
    username: t.username || activeSubscriber.value?.username || '',
  }
  emit('navigate', 'history')
}

async function jumpToOtherBotThread(botId: string, botName: string) {
  const t = activeThread.value
  if (!t) return
  scopeAllBots.value = true
  unreadOnly.value = false
  await loadThreads(false)
  if (isUnmounted) return
  const existing = threads.value.find((x) => x.bot_id === botId && x.chat_id === t.chat_id)
  if (existing) {
    await selectThread(existing)
    return
  }
  await selectThread({
    bot_id: botId,
    bot_name: botName,
    chat_id: t.chat_id,
    chat_title: t.chat_title,
    username: t.username,
    unread_count: 0,
    total_messages: 0,
    last_message_text: '',
    last_direction: 'in',
    last_event_kind: 'message',
    last_message_at: '',
    blocked: false,
    tags: [],
  })
}

async function openTargetBotChat(chatId: number) {
  unreadOnly.value = false
  await loadThreads(false)
  if (isUnmounted) return
  const found = threads.value.find(
    (x) => x.chat_id === chatId && (scopeAllBots.value || x.bot_id === props.botId),
  )
  if (found) {
    await selectThread(found)
    return
  }
  await selectThread({
    bot_id: props.botId,
    bot_name: props.botName || props.botId,
    chat_id: chatId,
    chat_title: `客户 ${chatId}`,
    username: '',
    unread_count: 0,
    total_messages: 0,
    last_message_text: '',
    last_direction: 'in',
    last_event_kind: 'message',
    last_message_at: '',
    blocked: false,
    tags: [],
  })
}

function openBotCustomerInCrm() {
  const t = activeThread.value
  if (!t) return
  const q = t.username ? `@${t.username.replace(/^@+/, '')}` : String(t.chat_id)
  store.leadsPresetFilter = { tab: 'pool', search: q }
  emit('navigate', 'leads')
}

function exportCurrentThreadTxt() {
  const t = activeThread.value
  if (!t || messages.value.length === 0) {
    return toast('当前会话暂无可导出的消息记录', 'info')
  }
  const header = [
    `# Asp Bot 客服对话导出`,
    `# 客户: ${t.chat_title}${t.username ? ` (@${t.username})` : ''} [ID: ${t.chat_id}]`,
    `# 接待 Bot: ${t.bot_name || props.botName || t.bot_id}`,
    `# 导出时间: ${new Date().toISOString()}`,
    '',
  ]
  const body = messages.value.map((m) => {
    const who = m.direction === 'out' ? `我方(${m.sender_name || 'Bot'})` : m.sender_name || t.chat_title
    const media = m.media_label ? `[${m.media_label}] ` : ''
    return `[${m.created_at}] ${who}: ${media}${m.text || ''}`
  })
  const blob = new Blob([[...header, ...body].join('\n') + '\n'], {
    type: 'text/plain;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `bot-chat-${t.chat_id}-${Date.now()}.txt`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${messages.value.length} 条客服对话记录`, 'success')
}

async function deleteCurrentThread() {
  const t = activeThread.value
  if (!t || deletingThread.value) return
  const ok = await askConfirm({
    title: '清理该客户持久化对话记录',
    message: `确定从控制台清理与「${t.chat_title}」(${t.chat_id}) 的本地持久化 Bot 客服对话记录？（不会删除 Telegram 客户端侧消息或订阅者档案）`,
    confirmText: '确认清理',
    danger: true,
  })
  if (!ok || isUnmounted) return
  deletingThread.value = true
  try {
    const res = await api.deleteBotInboxThread(t.bot_id, t.chat_id)
    if (isUnmounted) return
    activeThread.value = null
    messages.value = []
    activeCrmLead.value = null
    showRecentTimeline.value = false
    await loadThreads(false)
    void refreshDashboard(store.dashboardDays, true)
    toast(`已清理该会话 ${res.removed} 条消息记录`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清理会话失败', 'error')
  } finally {
    if (!isUnmounted) deletingThread.value = false
  }
}

const BOT_CRM_STAGE_OPTIONS: { value: LeadCrmStatus; label: string }[] = [
  { value: 'new', label: 'CRM: 未触达' },
  { value: 'contacted', label: 'CRM: 已私信' },
  { value: 'replied', label: 'CRM: 已回复' },
  { value: 'converted', label: 'CRM: 已转化' },
  { value: 'ignored', label: 'CRM: 忽略' },
]

function botIntentBadgeClass(score?: number): string {
  const s = score ?? 0
  if (s >= 75) return 'badge-green'
  if (s >= 50) return 'badge-blue'
  if (s >= 30) return 'badge-amber'
  return 'badge-gray'
}

async function updateActiveBotCrmStatus(nextStatus: string) {
  const lead = activeCrmLead.value
  const st = nextStatus as LeadCrmStatus
  if (!lead || updatingCrmStage.value || lead.status === st) return
  const prev = lead.status
  updatingCrmStage.value = true
  lead.status = st
  try {
    await api.updateLeadPoolItem(lead.user_id, { status: st })
    if (!isUnmounted) {
      toast('已同步更新客户 CRM 转化阶段', 'success')
      await loadMessages(true)
    }
  } catch (e: any) {
    if (!isUnmounted) {
      lead.status = prev
      toast(e?.message || '更新 CRM 阶段失败', 'error')
    }
  } finally {
    if (!isUnmounted) updatingCrmStage.value = false
  }
}

function handoffBotCustomerToRoleInviter() {
  const t = activeThread.value
  const cleanUname = (t?.username || activeCrmLead.value?.username || '').trim().replace(/^@+/, '')
  const phoneRaw = (activeCrmLead.value?.phone || '').trim()
  const target = cleanUname
    ? `@${cleanUname}`
    : phoneRaw
      ? phoneRaw.startsWith('+')
        ? phoneRaw
        : `+${phoneRaw}`
      : t && t.chat_id > 0
        ? String(t.chat_id)
        : ''
  if (!target) return toast('当前会话不是可拉入的个人客户目标', 'info')
  store.rolesDraftInvite = {
    targets: [target],
    leadTag: (activeCrmLead.value?.tag || '').trim() || undefined,
  }
  emit('navigate', 'roles')
}

const BOT_POLISH_STYLES: { key: AiPolishStyle; label: string }[] = [
  { key: 'professional', label: '商务得体' },
  { key: 'persuasive', label: '高转化促单' },
  { key: 'concise', label: '精简干练' },
  { key: 'polite_decline', label: '礼貌婉拒' },
]

async function polishBotReplyDraft(style: AiPolishStyle) {
  const raw = replyText.value.trim()
  if (!raw || polishingAi.value) return
  showPolishMenu.value = false
  polishingAi.value = true
  try {
    const res = await api.aiPolishInboxDraft(raw, style)
    if (isUnmounted) return
    if (res.polished) {
      replyText.value = res.polished
      toast('已完成 AI 客服草稿润色，请确认后发送', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || 'AI 润色失败', 'error')
  } finally {
    if (!isUnmounted) polishingAi.value = false
  }
}

const sortMode = ref<'newest' | 'sla_wait'>('newest')
const slaCriticalOnly = ref(false)
const slaNowMs = ref(Date.now())
let slaTickTimer: ReturnType<typeof setInterval> | null = null

function parseBotTimeMs(raw?: string): number {
  const s = (raw || '').trim()
  if (!s) return 0
  const ms = Date.parse(s.includes('T') ? s : s.replace(' ', 'T'))
  return Number.isFinite(ms) ? ms : 0
}

function botSlaWaitInfo(t: BotChatThreadSummary): {
  level: 'none' | 'warn' | 'critical'
  mins: number
  label: string
} {
  if ((t.unread_count || 0) <= 0) return { level: 'none', mins: 0, label: '' }
  const ts = parseBotTimeMs(t.last_at)
  if (!ts) return { level: 'none', mins: 0, label: '' }
  const mins = Math.max(0, Math.floor((slaNowMs.value - ts) / 60000))
  if (mins < 10) return { level: 'none', mins, label: '' }
  const label =
    mins >= 1440
      ? `${Math.floor(mins / 1440)}d`
      : mins >= 60
        ? `${Math.floor(mins / 60)}h${mins % 60 > 0 ? `${mins % 60}m` : ''}`
        : `${mins}m`
  return { level: mins >= 30 ? 'critical' : 'warn', mins, label }
}

const slaCriticalCount = computed(() =>
  threads.value.filter((t) => botSlaWaitInfo(t).level === 'critical').length,
)

const displayedThreads = computed(() => {
  let list = threads.value
  if (slaCriticalOnly.value) {
    list = list.filter((t) => botSlaWaitInfo(t).level === 'critical')
  }
  if (sortMode.value !== 'sla_wait') return list
  return [...list].sort((a, b) => {
    const aUnread = (a.unread_count || 0) > 0 ? 1 : 0
    const bUnread = (b.unread_count || 0) > 0 ? 1 : 0
    if (aUnread !== bUnread) return bUnread - aUnread
    const aTs = parseBotTimeMs(a.last_at)
    const bTs = parseBotTimeMs(b.last_at)
    // 未读客户按等待最久（时间更早）优先置顶；已读会话仍按最新在前
    if (aUnread === 1) return (aTs || Number.MAX_SAFE_INTEGER) - (bTs || Number.MAX_SAFE_INTEGER)
    return bTs - aTs
  })
})

const canSaveKbFaq = computed(
  () => store.role === 'admin' || (store.role === 'operator' && store.allowedTags.length === 0),
)
const kbModalOpen = ref(false)
const kbSaving = ref(false)
const kbTitle = ref('')
const kbCategory = ref('Bot客服实战')
const kbKeywordsText = ref('')
const kbContent = ref('')

function openSaveBotReplyToKb(m: BotChatMessageRecord) {
  if (!canSaveKbFaq.value) return
  const answer = (m.text || '').trim()
  if (answer.length < 4) return
  const idx = messages.value.findIndex((x) => x.id === m.id)
  let prevQ = ''
  if (idx > 0) {
    for (let i = idx - 1; i >= 0; i--) {
      if (messages.value[i].direction === 'in' && (messages.value[i].text || '').trim()) {
        prevQ = messages.value[i].text.trim()
        break
      }
    }
  }
  const cleanQ = prevQ.replace(/\s+/g, ' ').slice(0, 60)
  kbTitle.value = cleanQ || `常见问题：${answer.replace(/\s+/g, ' ').slice(0, 24)}`
  kbCategory.value = 'Bot客服实战'
  const kwTokens = cleanQ
    .split(/[\s,，。？！?!、；;:：/]+/)
    .map((s) => s.trim())
    .filter((s) => s.length >= 2)
    .slice(0, 5)
  kbKeywordsText.value = Array.from(new Set(kwTokens)).join(', ')
  kbContent.value = answer
  kbModalOpen.value = true
}

async function submitBotReplyToKb() {
  if (kbSaving.value) return
  const title = kbTitle.value.trim()
  const content = kbContent.value.trim()
  if (!title || !content) return toast('请填写 FAQ 标题与标准解答内容', 'error')
  const keywords = kbKeywordsText.value
    .split(/[,，\n;；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
    .slice(0, 20)
  kbSaving.value = true
  try {
    await api.saveKb({
      title,
      category: kbCategory.value.trim() || 'Bot客服实战',
      keywords,
      content,
      enabled: true,
    })
    if (isUnmounted) return
    kbModalOpen.value = false
    toast('已将此问答沉淀至 AI 企业知识库，全渠道 AI 客服将自动学习复用', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '沉淀至 AI 知识库失败', 'error')
  } finally {
    if (!isUnmounted) kbSaving.value = false
  }
}

const canUseAi = computed(() =>
  Boolean(store.settings?.translate_enabled && store.settings?.translate_api_key_set),
)
const translateEnabled = computed(() => Boolean(store.settings?.translate_enabled))
const botTranslateTargetLang = ref('en')
const BOT_TRANSLATE_LANG_OPTIONS = [
  { value: 'en', label: '译为 EN' },
  { value: 'zh-CN', label: '译为中文' },
  { value: 'ru', label: '译为 RU' },
  { value: 'es', label: '译为 ES' },
  { value: 'vi', label: '译为 VI' },
  { value: 'id', label: '译为 ID' },
  { value: 'th', label: '译为 TH' },
  { value: 'ja', label: '译为 JA' },
  { value: 'ko', label: '译为 KO' },
  { value: 'ar', label: '译为 AR' },
]
const translatedBotMsgMap = ref<Record<string, string>>({})
const translatingBotMsgIds = ref<Set<string>>(new Set())
const translatingBotDraft = ref(false)
let botTranslateDraftSeq = 0

async function toggleTranslateBotMsg(m: BotChatMessageRecord) {
  const txt = (m.text || '').trim()
  if (!txt || !translateEnabled.value) return
  if (translatedBotMsgMap.value[m.id]) {
    const next = { ...translatedBotMsgMap.value }
    delete next[m.id]
    translatedBotMsgMap.value = next
    return
  }
  if (translatingBotMsgIds.value.has(m.id)) return
  const nextBusy = new Set(translatingBotMsgIds.value)
  nextBusy.add(m.id)
  translatingBotMsgIds.value = nextBusy
  try {
    const targetLang = store.settings?.translate_default_target || 'zh-CN'
    const res = await api.translateInboxText(txt, targetLang)
    if (isUnmounted) return
    translatedBotMsgMap.value = {
      ...translatedBotMsgMap.value,
      [m.id]: res.translated,
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '翻译消息失败', 'error')
  } finally {
    if (!isUnmounted) {
      const done = new Set(translatingBotMsgIds.value)
      done.delete(m.id)
      translatingBotMsgIds.value = done
    }
  }
}

async function translateBotReplyDraft() {
  const raw = replyText.value.trim()
  const t = activeThread.value
  if (!raw || !t || !translateEnabled.value || translatingBotDraft.value) return
  const seq = ++botTranslateDraftSeq
  const reqKey = threadDraftKey(t)
  translatingBotDraft.value = true
  try {
    const res = await api.translateInboxText(raw, botTranslateTargetLang.value)
    if (isUnmounted || seq !== botTranslateDraftSeq || threadDraftKey(activeThread.value) !== reqKey) {
      return
    }
    replyText.value = res.translated
    toast(`已将回复草稿译为 ${res.target_lang}`, 'success')
  } catch (e: any) {
    if (!isUnmounted && seq === botTranslateDraftSeq && threadDraftKey(activeThread.value) === reqKey) {
      toast(e?.message || '翻译回复草稿失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === botTranslateDraftSeq) translatingBotDraft.value = false
  }
}

async function loadThreads(silent = false) {
  if (!silent) loadingThreads.value = true
  try {
    const res = await api.listBotInboxThreads({
      bot_id: scopeAllBots.value ? undefined : props.botId,
      unread_only: unreadOnly.value,
      q: search.value.trim() || undefined,
      limit: 120,
    })
    if (isUnmounted) return
    threads.value = res.threads || []
    totalUnread.value = res.total_unread || 0
    emit('unread-change', totalUnread.value)

    if (activeThread.value) {
      const updated = threads.value.find(
        (t) =>
          t.bot_id === activeThread.value!.bot_id &&
          t.chat_id === activeThread.value!.chat_id,
      )
      if (updated) activeThread.value = updated
    } else if (threads.value.length > 0) {
      void selectThread(threads.value[0])
    }
  } catch (e: any) {
    if (!silent && !isUnmounted) toast(e?.message || '加载 Bot 客服会话失败', 'error')
  } finally {
    if (!silent && !isUnmounted) loadingThreads.value = false
  }
}

async function selectThread(t: BotChatThreadSummary) {
  const prevKey = threadDraftKey(activeThread.value)
  if (prevKey) {
    if (replyText.value.trim()) threadDrafts.set(prevKey, replyText.value)
    else threadDrafts.delete(prevKey)
  }
  activeThread.value = t
  replyText.value = threadDrafts.get(threadDraftKey(t)) || ''
  replyToMsg.value = null
  showRecentTimeline.value = false
  showTplMenu.value = false
  botTranslateDraftSeq += 1
  translatingBotDraft.value = false
  activeCrossTouchpoints.value = null
  await loadMessages(false)
}

async function loadMessages(silent = false) {
  const t = activeThread.value
  if (!t) return
  const seq = ++msgLoadSeq
  if (!silent) loadingMessages.value = true
  try {
    const res = await api.listBotInboxMessages(t.bot_id, t.chat_id, 120)
    if (isUnmounted || seq !== msgLoadSeq) return
    const prevLen = messages.value.length
    messages.value = res.messages || []
    activeSubscriber.value = res.subscriber || null
    activeCrmLead.value = res.crm_lead || null
    activeCrossTouchpoints.value = res.cross_touchpoints || null
    if (!silent || messages.value.length > prevLen) {
      await nextTick()
      if (chatScrollEl.value) {
        chatScrollEl.value.scrollTop = chatScrollEl.value.scrollHeight
      }
    }
  } catch (e: any) {
    if (!silent && !isUnmounted) toast(e?.message || '读取对话气泡失败', 'error')
  } finally {
    if (!silent && !isUnmounted && seq === msgLoadSeq) loadingMessages.value = false
  }
}

async function markCurrentRead() {
  const t = activeThread.value
  if (!t || markingRead.value) return
  markingRead.value = true
  try {
    const res = await api.markBotInboxRead(t.bot_id, t.chat_id)
    if (isUnmounted) return
    messages.value = messages.value.map((m) => (m.direction === 'in' ? { ...m, read: true } : m))
    t.unread_count = 0
    await loadThreads(true)
    void refreshDashboard(store.dashboardDays, true)
    if (res.marked > 0) toast(`已将 ${res.marked} 条未读消息标记为已读`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '标记已读失败', 'error')
  } finally {
    if (!isUnmounted) markingRead.value = false
  }
}

async function markAllVisibleRead() {
  if (markingAllRead.value || totalUnread.value <= 0) return
  markingAllRead.value = true
  try {
    const res = await api.markAllBotInboxRead(scopeAllBots.value ? undefined : props.botId)
    if (isUnmounted) return
    messages.value = messages.value.map((m) => (m.direction === 'in' ? { ...m, read: true } : m))
    if (activeThread.value) activeThread.value.unread_count = 0
    await loadThreads(true)
    void refreshDashboard(store.dashboardDays, true)
    toast(
      res.marked > 0
        ? `已将 ${res.threads_cleared} 个会话共 ${res.marked} 条未读消息全部标为已读`
        : '当前已无未读消息',
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量标为已读失败', 'error')
  } finally {
    if (!isUnmounted) markingAllRead.value = false
  }
}

async function sendReply() {
  const t = activeThread.value
  if (!t || sending.value) return
  const txt = replyText.value.trim()
  const photo = replyPhotoUrl.value.trim()
  if (!txt && !photo) return toast('请输入回复正文或填写图片链接', 'error')
  if (botReplyOverLimit.value) {
    return toast(`回复正文超出 Telegram ${botReplyUtf16Limit.value} 字符单位上限，请先精简`, 'error')
  }
  sending.value = true
  try {
    const oldDraftKey = threadDraftKey(t)
    const res = await api.replyBotInbox(t.bot_id, t.chat_id, {
      text: txt,
      parse_mode: replyParseMode.value,
      reply_to_message_id: replyToMsg.value?.tg_message_id || undefined,
      photo_url: photo || undefined,
    })
    if (isUnmounted) return
    if (res.migrated && res.effective_chat_id && res.effective_chat_id !== t.chat_id) {
      t.chat_id = res.effective_chat_id
      threadDrafts.delete(oldDraftKey)
      toast(`该普通群已升级为超级群（${res.effective_chat_id}），消息已自动迁移重投`, 'info')
    }
    replyText.value = ''
    replyPhotoUrl.value = ''
    replyToMsg.value = null
    showPhotoInput.value = false
    t.unread_count = 0
    messages.value = [
      ...messages.value.map((m) => (m.direction === 'in' ? { ...m, read: true } : m)),
      res.message,
    ]
    await nextTick()
    if (chatScrollEl.value) {
      chatScrollEl.value.scrollTop = chatScrollEl.value.scrollHeight
    }
    void loadThreads(true)
    void refreshDashboard(store.dashboardDays, true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '发送 Bot 客服回复失败', 'error')
  } finally {
    if (!isUnmounted) sending.value = false
  }
}

async function uploadLocalAttachmentFile(f: File) {
  const t = activeThread.value
  if (!t || uploadingAttachment.value || sending.value) return
  const isImage = /^image\/(jpeg|png|webp|gif)$/i.test(f.type)
  // 与后端 send_bot_local_photo_handler (10MB) / send_bot_document_handler (25MB) 严格同口径
  if (isImage && f.size > 10 * 1024 * 1024) {
    return toast('本地图片大小不能超过 10MB', 'error')
  }
  if (!isImage && f.size > 25 * 1024 * 1024) {
    return toast('本地文档附件大小不能超过 25MB', 'error')
  }
  const caption = replyText.value.trim() || undefined
  if (caption && caption.length > 1024) {
    return toast(
      `当前输入框文字（${caption.length}）超出 Telegram 附图/文件配文 1024 字符上限，请精简后再上传`,
      'error',
    )
  }
  if (caption && replyParseMode.value === 'html') {
    const htmlWarn = checkTelegramHtmlTagBalance(caption)
    if (htmlWarn) {
      return toast(`配文 HTML 排版存在异常（${htmlWarn}），请修正或切换纯文本后再上传`, 'error')
    }
  }
  uploadingAttachment.value = true
  try {
    if (isImage) {
      await api.sendBotLocalPhoto(t.bot_id, f, {
        mode: 'single',
        chat_id: String(t.chat_id),
        text: caption,
        parse_mode: replyParseMode.value,
      })
    } else {
      await api.sendBotDocument(t.bot_id, f, {
        mode: 'single',
        chat_id: String(t.chat_id),
        text: caption,
        parse_mode: replyParseMode.value,
      })
    }
    if (isUnmounted) return
    replyText.value = ''
    threadDrafts.delete(threadDraftKey(t))
    replyToMsg.value = null
    t.unread_count = 0
    toast(`已发送${isImage ? '图片' : '文件'}「${f.name || '剪贴板截图.png'}」`, 'success')
    await loadMessages(true)
    void loadThreads(true)
    void refreshDashboard(store.dashboardDays, true)
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '发送本地附件失败', 'error')
  } finally {
    if (!isUnmounted) uploadingAttachment.value = false
  }
}

async function onUploadLocalAttachment(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (f) await uploadLocalAttachmentFile(f)
}

function onReplyPaste(e: ClipboardEvent) {
  const items = e.clipboardData?.items
  if (!items || uploadingAttachment.value || sending.value) return
  for (let i = 0; i < items.length; i++) {
    const item = items[i]
    if (item.kind === 'file' && item.type.startsWith('image/')) {
      const f = item.getAsFile()
      if (f) {
        e.preventDefault()
        void uploadLocalAttachmentFile(f)
        return
      }
    }
  }
}

async function generateAiDraft() {
  const t = activeThread.value
  if (!t || draftingAi.value) return
  draftingAi.value = true
  try {
    const res = await api.aiDraftBotInbox(t.bot_id, t.chat_id, replyText.value.trim())
    if (isUnmounted) return
    if (res.draft) {
      replyText.value = res.draft
      toast('已生成 AI 回复草稿，请确认后发送', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || 'AI 拟稿失败', 'error')
  } finally {
    if (!isUnmounted) draftingAi.value = false
  }
}

async function syncActiveCustomerToCrm() {
  const t = activeThread.value
  if (!t || t.chat_id <= 0 || syncingCrm.value) return
  syncingCrm.value = true
  try {
    await api.saveLeadPool(
      [
        {
          user_id: t.chat_id,
          username: t.username || '',
          name: t.chat_title || `User ${t.chat_id}`,
          phone: '',
          is_admin: false,
          source: 'bot_inbox',
          last_seen_label: '在线',
          is_premium: false,
          source_group: t.bot_username ? `@${t.bot_username}` : t.bot_name,
        },
      ],
      t.bot_username ? `bot:${t.bot_username}` : 'Bot客服',
    )
    if (isUnmounted) return
    toast('已录入统一 CRM 线索池', 'success')
    await loadMessages(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '录入 CRM 失败', 'error')
  } finally {
    if (!isUnmounted) syncingCrm.value = false
  }
}

/**
 * 安全渲染 Bot 快捷话术：先展开 `{{rand4/6/8}}`，再用私用区哨兵保护变量占位符后展开 Spintax `{A|B}`，
 * 最后单遍替换客户昵称/用户名/日期时间，杜绝客户昵称含 `{`/`|` 触发二次 Spintax 注入。
 */
function hydrateBotTemplate(raw: string): string {
  const t = activeThread.value
  const now = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  const dateStr = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`
  const timeStr = `${pad(now.getHours())}:${pad(now.getMinutes())}`
  const nameVal = (t?.chat_title || '朋友').trim()
  const firstName = nameVal.split(/\s+/)[0] || nameVal
  const unameRaw = (t?.username || '').trim().replace(/^@+/, '')
  const unameVal = unameRaw ? `@${unameRaw}` : ''

  const genRand = (len: number) => {
    const chars = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789'
    let out = ''
    for (let i = 0; i < len; i++) out += chars[Math.floor(Math.random() * chars.length)]
    return out
  }

  let s = raw
    .replace(/\{\{rand4\}\}/g, () => genRand(4))
    .replace(/\{\{rand6\}\}/g, () => genRand(6))
    .replace(/\{\{rand8\}\}/g, () => genRand(8))

  const vars: Record<string, string> = {
    '\uE000NAME\uE001': nameVal,
    '\uE000FIRST\uE001': firstName,
    '\uE000UNAME\uE001': unameVal,
    '\uE000DATE\uE001': dateStr,
    '\uE000TIME\uE001': timeStr,
  }
  s = s
    .replace(/\{\{name\}\}|\{name\}/g, '\uE000NAME\uE001')
    .replace(/\{\{first_name\}\}|\{first_name\}/g, '\uE000FIRST\uE001')
    .replace(/\{\{username\}\}|\{username\}/g, '\uE000UNAME\uE001')
    .replace(/\{\{date\}\}|\{date\}/g, '\uE000DATE\uE001')
    .replace(/\{\{time\}\}|\{time\}/g, '\uE000TIME\uE001')

  // 从内向外安全展开最多 8 层 Spintax
  for (let pass = 0; pass < 8; pass++) {
    const next = s.replace(/\{([^{}]+)\}/g, (match, inner: string) => {
      if (!inner.includes('|')) return match
      const opts = inner.split('|')
      return opts[Math.floor(Math.random() * opts.length)] ?? ''
    })
    if (next === s) break
    s = next
  }

  return s.replace(/\uE000(?:NAME|FIRST|UNAME|DATE|TIME)\uE001/g, (m) => vars[m] ?? '')
}

function insertTemplate(text: string) {
  const hydrated = hydrateBotTemplate(text)
  replyText.value = replyText.value ? `${replyText.value}\n${hydrated}` : hydrated
  showTplMenu.value = false
  tplSearch.value = ''
}

function pickSlashTemplate(content: string) {
  replyText.value = hydrateBotTemplate(content)
  slashActiveIdx.value = 0
}

function onReplyKeydown(e: KeyboardEvent) {
  if (e.isComposing || e.keyCode === 229) return
  if (showSlashMenu.value) {
    if (e.key === 'ArrowDown') {
      e.preventDefault()
      slashActiveIdx.value = (slashActiveIdx.value + 1) % slashMatches.value.length
      return
    }
    if (e.key === 'ArrowUp') {
      e.preventDefault()
      slashActiveIdx.value =
        (slashActiveIdx.value - 1 + slashMatches.value.length) % slashMatches.value.length
      return
    }
    if ((e.key === 'Enter' || e.key === 'Tab') && !e.shiftKey) {
      e.preventDefault()
      const picked = slashMatches.value[slashActiveIdx.value]
      if (picked) pickSlashTemplate(picked.content)
      return
    }
    if (e.key === 'Escape') {
      e.preventDefault()
      replyText.value = ''
      return
    }
  }
  if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
    e.preventDefault()
    void sendReply()
  }
}

function kindTag(kind: string): string {
  switch (kind) {
    case 'ai_reply':
      return 'AI 回复'
    case 'auto_reply':
      return '自动回复'
    case 'agent_reply':
      return '人工客服'
    case 'callback':
      return '按钮回调'
    case 'payment':
      return 'Stars 支付'
    case 'join_request':
      return '入群申请'
    default:
      return ''
  }
}

watch(
  () => props.botId,
  () => {
    if (!scopeAllBots.value) {
      activeThread.value = null
      messages.value = []
      void loadThreads()
    }
  },
)

watch(
  () => props.allUnreadTrigger,
  (val) => {
    if (val && val > 0) {
      scopeAllBots.value = true
      unreadOnly.value = true
      activeThread.value = null
      void loadThreads()
    }
  },
  { immediate: true },
)

watch(
  () => props.targetChatTrigger,
  (val) => {
    if (val && val > 0 && props.targetChatId && props.targetChatId > 0) {
      scopeAllBots.value = false
      void openTargetBotChat(props.targetChatId)
    }
  },
  { immediate: true },
)

watch([scopeAllBots, unreadOnly], () => {
  void loadThreads()
})

onMounted(() => {
  void loadThreads()
  pollTimer = setInterval(() => {
    if (document.visibilityState === 'visible') {
      void loadThreads(true)
      if (activeThread.value) void loadMessages(true)
    }
  }, 12000)
  slaTickTimer = setInterval(() => {
    slaNowMs.value = Date.now()
  }, 30000)
})

onBeforeUnmount(() => {
  isUnmounted = true
  if (pollTimer) {
    clearInterval(pollTimer)
    pollTimer = null
  }
  if (slaTickTimer) {
    clearInterval(slaTickTimer)
    slaTickTimer = null
  }
})
</script>

<template>
  <div class="grid h-[640px] grid-cols-1 overflow-hidden text-xs md:grid-cols-12">
    <!-- 左侧会话列表 -->
    <div class="flex flex-col overflow-hidden border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 md:col-span-4 md:border-r md:border-b-0">
      <div class="space-y-2 border-b border-[var(--line-subtle)] p-3">
        <div class="flex items-center justify-between gap-2">
          <div class="flex items-center gap-1 rounded-[6px] bg-[var(--surface)] p-0.5">
            <button
              type="button"
              class="cursor-pointer rounded-[4px] px-2 py-1 text-[11px] font-medium transition"
              :class="!scopeAllBots ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]' : 'text-[var(--muted)]'"
              @click="scopeAllBots = false"
            >
              当前 Bot
            </button>
            <button
              type="button"
              class="cursor-pointer rounded-[4px] px-2 py-1 text-[11px] font-medium transition"
              :class="scopeAllBots ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]' : 'text-[var(--muted)]'"
              @click="scopeAllBots = true"
            >
              全矩阵 Bot
            </button>
          </div>
          <div class="flex items-center gap-1">
            <button
              type="button"
              class="cursor-pointer rounded px-2 py-1 text-[11px] font-medium transition"
              :class="
                unreadOnly
                  ? 'bg-amber-500/20 text-amber-800 dark:text-amber-200'
                  : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="unreadOnly = !unreadOnly"
            >
              仅未读 ({{ totalUnread }})
            </button>
            <button
              v-if="totalUnread > 0"
              type="button"
              class="btn btn-xs"
              :disabled="markingAllRead"
              :title="scopeAllBots ? '将全矩阵所有授权 Bot 的未读来信一键清零' : '将当前 Bot 的全部未读来信一键标为已读'"
              @click="markAllVisibleRead"
            >
              <CheckCheck class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
              {{ markingAllRead ? '处理中…' : '全标已读' }}
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="loadingThreads"
              title="刷新会话列表"
              @click="loadThreads()"
            >
              <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': loadingThreads }" />
            </button>
          </div>
        </div>

        <div class="relative">
          <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
          <input
            v-model="search"
            class="input !h-8 w-full !pl-8 !pr-7 text-xs"
            placeholder="搜索客户名 / @用户名 / 消息关键词…"
            @keydown.enter="loadThreads()"
          />
          <button
            v-if="search"
            type="button"
            class="absolute right-2 top-1/2 -translate-y-1/2 text-[var(--muted)] hover:text-[var(--ink)]"
            @click="search = ''; loadThreads()"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </div>

        <!-- SLA 等待优先排序 & 超时待回筛选 -->
        <div class="flex flex-wrap items-center justify-between gap-1.5">
          <button
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded px-2 py-0.5 text-[11px] font-medium transition"
            :class="
              sortMode === 'sla_wait'
                ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
            "
            title="开启后将等待最久的未读客户自动置顶（SLA 超时优先响应）"
            @click="sortMode = sortMode === 'sla_wait' ? 'newest' : 'sla_wait'"
          >
            <Clock class="h-3 w-3" />
            {{ sortMode === 'sla_wait' ? '等待最久优先' : '最新消息排序' }}
          </button>
          <button
            v-if="slaCriticalCount > 0 || slaCriticalOnly"
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded px-2 py-0.5 text-[11px] font-semibold transition"
            :class="
              slaCriticalOnly
                ? 'bg-rose-600 text-white'
                : 'bg-rose-500/15 text-rose-700 hover:bg-rose-500/25 dark:text-rose-300'
            "
            title="仅筛选客户未读等待已满 30 分钟的 SLA 超时紧急会话，并自动按等待最久置顶"
            @click="
              slaCriticalOnly = !slaCriticalOnly;
              if (slaCriticalOnly) sortMode = 'sla_wait'
            "
          >
            超时待回 ({{ slaCriticalCount }})
          </button>
        </div>
      </div>

      <div class="flex-1 divide-y divide-[var(--line-subtle)] overflow-y-auto">
        <div
          v-if="loadingThreads && threads.length === 0"
          class="py-12 text-center text-[var(--muted)]"
        >
          正在加载持久化对话会话…
        </div>
        <div
          v-else-if="displayedThreads.length === 0"
          class="px-4 py-12 text-center text-[var(--muted)]"
        >
          <MessageSquare class="mx-auto mb-2 h-6 w-6 opacity-40" />
          <div>{{ slaCriticalOnly ? '当前无等待超 30 分钟的超时会话' : '暂无持久化 Bot 客服会话' }}</div>
          <div class="mt-1 text-[11px]">
            {{ slaCriticalOnly ? '所有未读来信均在健康响应时效内' : '开启长轮询或 Webhook 后，所有客户互动将跨重启永久留存' }}
          </div>
        </div>
        <button
          v-for="t in displayedThreads"
          :key="`${t.bot_id}_${t.chat_id}`"
          type="button"
          class="flex w-full cursor-pointer flex-col gap-1 border-l-2 px-3 py-2.5 text-left transition hover:bg-[var(--surface-hover)]/65"
          :class="[
            activeThread && activeThread.bot_id === t.bot_id && activeThread.chat_id === t.chat_id
              ? 'bg-[var(--accent-soft)]'
              : '',
            botSlaWaitInfo(t).level === 'critical'
              ? 'border-l-rose-500'
              : botSlaWaitInfo(t).level === 'warn'
                ? 'border-l-amber-400'
                : 'border-l-transparent',
          ]"
          @click="selectThread(t)"
        >
          <div class="flex items-center justify-between gap-2">
            <div class="flex min-w-0 items-center gap-2">
              <EntityAvatar
                kind="user"
                :seed="t.chat_id"
                :alt="t.chat_title"
                size="sm"
                shape="circle"
              />
              <span class="truncate font-semibold text-[var(--ink)]">{{ t.chat_title }}</span>
              <span v-if="t.username" class="truncate text-[10.5px] text-[var(--accent)]">@{{ t.username }}</span>
            </div>
            <div class="flex shrink-0 items-center gap-1">
              <span
                v-if="botSlaWaitInfo(t).level !== 'none'"
                class="rounded px-1.5 py-0.5 text-[10px] font-semibold tabular-nums"
                :class="
                  botSlaWaitInfo(t).level === 'critical'
                    ? 'bg-rose-500/15 text-rose-700 dark:text-rose-300'
                    : 'bg-amber-500/15 text-amber-800 dark:text-amber-300'
                "
                :title="`客户未读消息已等待 ${botSlaWaitInfo(t).mins} 分钟`"
              >
                等 {{ botSlaWaitInfo(t).label }}
              </span>
              <span
                v-if="t.unread_count > 0"
                class="rounded-full bg-amber-500 px-1.5 py-0.5 text-[10px] font-bold tabular-nums text-white"
              >
                {{ t.unread_count }}
              </span>
              <span v-else-if="t.last_at" class="tabular-nums text-[10px] text-[var(--muted)]">
                {{ t.last_at.slice(5, 16) }}
              </span>
            </div>
          </div>
          <div class="flex items-center justify-between gap-2 text-[11px] text-[var(--muted)]">
            <span class="truncate">
              <template v-if="t.last_direction === 'out'">我方：</template>{{ t.last_message || '暂无对话，可主动发起联系' }}
            </span>
            <span v-if="scopeAllBots" class="shrink-0 rounded bg-[var(--surface)] px-1 text-[10px]">
              @{{ t.bot_username || t.bot_name }}
            </span>
          </div>
        </button>
      </div>
    </div>

    <!-- 右侧聊天主区 -->
    <div class="flex flex-col overflow-hidden md:col-span-8">
      <div
        v-if="!activeThread"
        class="flex flex-1 flex-col items-center justify-center p-6 text-center text-[var(--muted)]"
      >
        <div class="mb-3 flex items-center -space-x-2">
          <EntityAvatar kind="user" seed="bot-chat-empty-u" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
          <EntityAvatar kind="bot" :seed="props.botId || 'bot'" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-md" />
        </div>
        <div class="text-sm font-medium text-[var(--ink)]">选择一个客户会话开始双向对话</div>
        <p class="mt-1 max-w-sm text-xs">
          支持跨重启持久化查看客户与 Bot 的全部历史记录、手动标已读、一键 AI 拟稿及直录 CRM 线索池。
        </p>
      </div>

      <template v-else>
        <!-- 对话顶栏 -->
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface)] px-4 py-2.5">
          <div class="flex min-w-0 items-center gap-2.5">
            <EntityAvatar
              kind="user"
              :seed="activeThread.chat_id"
              :alt="activeThread.chat_title"
              size="md"
              shape="circle"
            />
            <div class="min-w-0">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="font-semibold text-[var(--ink)]">{{ activeThread.chat_title }}</span>
              <span v-if="activeThread.username" class="mono text-[11px] text-[var(--accent)]">
                @{{ activeThread.username }}
              </span>
              <span class="mono rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)]">
                ID: {{ activeThread.chat_id }}
              </span>
              <span v-if="activeThread.blocked" class="badge badge-red">已拉黑 Bot</span>
              <span
                v-if="activeCrmLead && typeof activeCrmLead.intent_score === 'number'"
                class="badge tabular-nums"
                :class="botIntentBadgeClass(activeCrmLead.intent_score)"
                :title="`客户综合意向评分 ${activeCrmLead.intent_score}/100（轨迹 ${activeCrmLead.timeline_count ?? 0} 条）`"
              >
                意向分 {{ activeCrmLead.intent_score }}
              </span>
              <AppSelect
                v-if="activeCrmLead"
                :model-value="activeCrmLead.status"
                :options="BOT_CRM_STAGE_OPTIONS"
                size="xs"
                fit
                :disabled="updatingCrmStage"
                @update:model-value="updateActiveBotCrmStatus"
              />
              <button
                v-if="activeCrmLead && (activeCrmLead.recent_timeline?.length || 0) > 0"
                type="button"
                class="inline-flex cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 text-[10.5px] font-medium transition"
                :class="
                  showRecentTimeline
                    ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                    : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:text-[var(--ink)]'
                "
                title="展开查看该客户跨私信/Bot/拉群的最近跟进时间线"
                @click="showRecentTimeline = !showRecentTimeline"
              >
                <History class="h-3 w-3" />
                轨迹 ({{ activeCrmLead.timeline_count ?? activeCrmLead.recent_timeline!.length }})
              </button>
              <button
                v-if="activeCrmLead && store.role !== 'support'"
                type="button"
                class="inline-flex cursor-pointer items-center gap-0.5 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:text-[var(--accent)]"
                title="跳转至 CRM 线索池查看该客户完整档案"
                @click="openBotCustomerInCrm"
              >
                <ExternalLink class="h-2.5 w-2.5" />
                线索池
              </button>
            </div>
            <div class="mt-0.5 flex flex-wrap items-center gap-1.5 text-[10.5px] text-[var(--muted)]">
              <span>接待 Bot：{{ activeThread.bot_name || botName }}</span>
              <span
                v-for="tg in (activeSubscriber?.tags || activeThread.tags || []).slice(0, 4)"
                :key="tg"
                class="rounded bg-[var(--surface-alt)] px-1 text-[var(--accent)]"
              >
                #{{ tg }}
              </span>
            </div>
            </div>
          </div>

          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="activeThread.unread_count > 0"
              type="button"
              class="btn btn-xs"
              :disabled="markingRead"
              @click="markCurrentRead"
            >
              <CheckCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
              标为已读
            </button>
            <button
              v-if="otherUnreadThreadsCount > 0"
              type="button"
              class="btn btn-xs !border-[var(--accent-ring)] !bg-[var(--accent-soft)] !text-[var(--accent)]"
              title="一键切换到下一条未读客户会话"
              @click="stepNextUnreadThread"
            >
              <span class="h-1.5 w-1.5 rounded-full bg-[var(--accent)]"></span>
              <span class="tabular-nums">下一未读 ({{ otherUnreadThreadsCount }})</span>
            </button>
            <button
              v-if="activeThread.chat_id > 0 && !activeCrmLead"
              type="button"
              class="btn btn-xs"
              :disabled="syncingCrm"
              @click="syncActiveCustomerToCrm"
            >
              <UserPlus class="h-3.5 w-3.5 text-[var(--accent)]" />
              {{ syncingCrm ? '录入中…' : '录入 CRM' }}
            </button>
            <button
              v-if="activeThread.chat_id > 0 && store.role !== 'support'"
              type="button"
              class="btn btn-xs"
              title="将该高意向客户（@用户名 / +手机号 / TG UID）一键转交「账号角色矩阵 · 拉群专员」邀入核心群"
              @click="handoffBotCustomerToRoleInviter"
            >
              <UserCheck class="h-3.5 w-3.5 text-blue-500" />
              转交拉群
            </button>
            <button
              v-if="messages.length > 0"
              type="button"
              class="btn btn-ghost btn-xs"
              title="导出当前会话完整对话记录 (.txt)"
              @click="exportCurrentThreadTxt"
            >
              <Download class="h-3.5 w-3.5" />
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
              :disabled="deletingThread"
              title="从本地收件箱清理该客户的持久化聊天记录"
              @click="deleteCurrentThread"
            >
              <Trash2 class="h-3.5 w-3.5" />
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="loadingMessages"
              @click="loadMessages()"
            >
              <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': loadingMessages }" />
            </button>
          </div>
        </div>

        <!-- 跨号 / 跨 Bot 防撞单触达预警条 -->
        <div
          v-if="hasBotCrossCollisions && activeCrossTouchpoints"
          class="flex flex-wrap items-center gap-1.5 border-b border-amber-500/25 bg-amber-500/8 px-4 py-1.5 text-[11px] text-amber-900 dark:text-amber-200"
        >
          <span class="inline-flex shrink-0 items-center gap-1 font-semibold text-amber-700 dark:text-amber-300">
            <AlertTriangle class="h-3 w-3" />
            防撞单 · 多渠道触达
          </span>
          <button
            v-for="oa in activeCrossTouchpoints.other_accounts"
            :key="`boa_${oa.account_id}`"
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded bg-amber-500/15 px-1.5 py-0.5 text-[10.5px] font-medium text-amber-900 transition hover:bg-amber-500/25 dark:text-amber-100"
            :title="`个人号已跟进此客户：${oa.account_label}${oa.assignee ? ` (${oa.assignee})` : ''}${oa.note_preview ? ` · ${oa.note_preview}` : ''}，点击跳转聚合收件箱查看`"
            @click="jumpToAccountFromBotInbox(oa.account_id)"
          >
            <Users class="h-2.5 w-2.5" />
            {{ oa.account_label }}
            <span class="opacity-80">· 个人号{{ oa.assignee ? `(${oa.assignee})` : '' }}</span>
          </button>
          <button
            v-for="ob in activeCrossTouchpoints.other_bots"
            :key="`bob_${ob.bot_id}`"
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded bg-blue-500/14 px-1.5 py-0.5 text-[10.5px] font-medium text-blue-800 transition hover:bg-blue-500/24 dark:text-blue-200"
            :title="`其他托管 Bot 也触达了此客户：${ob.bot_name} · 消息 ${ob.message_count} 条，点击切换查看`"
            @click="jumpToOtherBotThread(ob.bot_id, ob.bot_name)"
          >
            <Bot class="h-2.5 w-2.5" />
            {{ ob.bot_name }}
            <span v-if="ob.unread_count > 0" class="rounded bg-rose-500 px-1 text-[9.5px] font-bold text-white tabular-nums">
              {{ ob.unread_count }} 未读
            </span>
            <span v-else-if="ob.message_count > 0" class="opacity-80 tabular-nums">· {{ ob.message_count }}条</span>
            <span v-else class="opacity-80">· 已订阅</span>
          </button>
          <span
            v-if="activeCrossTouchpoints.dm_dedup_status === 'sent'"
            class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)]"
          >
            曾发过批量私信
          </span>
        </div>

        <!-- 客户跨渠道最近跟进时间线速览条 -->
        <div
          v-if="activeCrmLead && showRecentTimeline && (activeCrmLead.recent_timeline?.length || 0) > 0"
          class="space-y-1 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/85 px-4 py-2 text-[11px]"
        >
          <div class="flex items-center justify-between gap-2 text-[10.5px] font-medium text-[var(--muted)]">
            <span>
              最近 {{ activeCrmLead.recent_timeline!.length }} 条全渠道触达轨迹（共 {{ activeCrmLead.timeline_count ?? activeCrmLead.recent_timeline!.length }} 条）
            </span>
            <button
              type="button"
              class="cursor-pointer hover:text-[var(--ink)]"
              @click="showRecentTimeline = false"
            >
              收起
            </button>
          </div>
          <div class="divide-y divide-[var(--line-subtle)]/60">
            <div
              v-for="ev in activeCrmLead.recent_timeline"
              :key="ev.id"
              class="flex flex-wrap items-baseline justify-between gap-2 py-1"
            >
              <div class="min-w-0 flex-1">
                <span
                  class="mr-1.5 inline-block rounded px-1.5 py-0 text-[9.5px] font-semibold"
                  :class="timelineEventMeta(ev.event_type).badgeClass"
                >
                  {{ timelineEventMeta(ev.event_type).label }}
                </span>
                <span class="font-semibold text-[var(--ink)]">{{ ev.title }}</span>
                <span v-if="ev.detail" class="ml-1.5 text-[var(--ink-secondary)]">· {{ ev.detail }}</span>
              </div>
              <span class="shrink-0 tabular-nums text-[10px] text-[var(--muted)]">
                {{ ev.actor ? `@${ev.actor} · ` : '' }}{{ ev.created_at.slice(5, 16) }}
              </span>
            </div>
          </div>
        </div>

        <!-- 气泡消息流 -->
        <div
          ref="chatScrollEl"
          class="flex-1 space-y-2.5 overflow-y-auto bg-[var(--surface-alt)]/25 px-4 py-3.5"
        >
          <div v-if="loadingMessages && messages.length === 0" class="py-10 text-center text-[var(--muted)]">
            正在加载对话记录…
          </div>
          <div v-else-if="messages.length === 0" class="py-10 text-center text-[var(--muted)]">
            该客户暂未产生持久化消息记录，可直接在下方主动发消息破冰。
          </div>
          <div
            v-for="m in messages"
            :key="m.id"
            class="flex"
            :class="m.direction === 'out' ? 'justify-end' : 'justify-start'"
          >
            <div
              class="max-w-[78%] rounded-[11px] px-3 py-2 shadow-xs"
              :class="
                m.direction === 'out'
                  ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                  : 'border border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink)]'
              "
            >
              <div
                class="mb-1 flex items-center justify-between gap-3 text-[10px]"
                :class="m.direction === 'out' ? 'opacity-85' : 'text-[var(--muted)]'"
              >
                <span class="font-medium">
                  {{ m.sender_name || (m.direction === 'out' ? '我方' : activeThread.chat_title) }}
                  <template v-if="kindTag(m.kind)"> · {{ kindTag(m.kind) }}</template>
                </span>
                <span class="inline-flex items-center gap-1.5">
                  <button
                    v-if="m.direction === 'in' && translateEnabled && (m.text || '').trim().length > 0"
                    type="button"
                    class="cursor-pointer rounded px-1 py-0.2 opacity-75 transition hover:opacity-100"
                    :disabled="translatingBotMsgIds.has(m.id)"
                    :title="translatedBotMsgMap[m.id] ? '收起译文' : '将客户外语消息一键翻译为客服工作语言'"
                    @click="toggleTranslateBotMsg(m)"
                  >
                    <Languages class="inline h-2.5 w-2.5" />
                    {{ translatingBotMsgIds.has(m.id) ? '译…' : translatedBotMsgMap[m.id] ? '收起' : '译' }}
                  </button>
                  <button
                    v-if="m.direction === 'out' && canSaveKbFaq && (m.text || '').trim().length >= 4"
                    type="button"
                    class="cursor-pointer rounded px-1 py-0.2 opacity-75 transition hover:opacity-100"
                    title="将客户上条提问与本条我方回复一键沉淀为 AI 企业知识库 FAQ"
                    @click="openSaveBotReplyToKb(m)"
                  >
                    <BookText class="inline h-2.5 w-2.5" />
                    存FAQ
                  </button>
                  <button
                    v-if="m.tg_message_id"
                    type="button"
                    class="cursor-pointer rounded px-1 py-0.2 opacity-70 transition hover:opacity-100"
                    title="引用回复此消息"
                    @click="replyToMsg = m"
                  >
                    <Reply class="inline h-2.5 w-2.5" />
                    引用
                  </button>
                  <span class="tabular-nums">{{ m.created_at.slice(5, 19) }}</span>
                </span>
              </div>
              <div v-if="m.media_label" class="mb-1 text-[11px] font-medium opacity-90">
                [{{ m.media_label }}]
              </div>
              <div class="whitespace-pre-wrap break-words text-[12.5px] leading-relaxed">
                {{ m.text || '（非文本交互）' }}
              </div>
              <div
                v-if="translatedBotMsgMap[m.id]"
                class="mt-1.5 border-t border-[var(--line-subtle)] pt-1.5 text-[11.5px] leading-relaxed text-[var(--ink-secondary)]"
              >
                <span class="mr-1 rounded bg-[var(--accent-soft)] px-1 py-0.2 text-[9.5px] font-semibold text-[var(--accent)]">译</span>
                <span class="whitespace-pre-wrap break-words">{{ translatedBotMsgMap[m.id] }}</span>
              </div>
            </div>
          </div>
        </div>

        <!-- 底部回复输入栏 -->
        <div class="space-y-2 border-t border-[var(--line-subtle)] bg-[var(--surface)] p-3">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="relative flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                class="btn btn-xs"
                @click="showTplMenu = !showTplMenu"
              >
                <BookText class="h-3 w-3" />
                快捷话术 ({{ store.templates.length }})
              </button>
              <button
                type="button"
                class="btn btn-xs"
                @click="showPhotoInput = !showPhotoInput"
              >
                <ImageIcon class="h-3 w-3" />
                附图链接
              </button>
              <input
                ref="fileUploadInput"
                type="file"
                class="hidden"
                @change="onUploadLocalAttachment"
              />
              <button
                type="button"
                class="btn btn-xs"
                :disabled="uploadingAttachment || sending"
                title="直传本地图片或文档附件发送给当前客户（同步持久化写入对话流）"
                @click="fileUploadInput?.click()"
              >
                <Paperclip class="h-3 w-3" />
                {{ uploadingAttachment ? '上传发送中…' : '上传图片/文件' }}
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="draftingAi || !canUseAi"
                :title="canUseAi ? '基于当前多轮对话与企业知识库一键生成 AI 回复草稿' : '请先在系统设置配置 AI 引擎'"
                @click="generateAiDraft"
              >
                <Sparkles class="h-3 w-3 text-amber-500" />
                {{ draftingAi ? 'AI 拟稿中…' : 'AI 拟稿' }}
              </button>
              <div class="relative">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="polishingAi || !canUseAi || !replyText.trim()"
                  :title="canUseAi ? '将下方已输入草稿一键润色为商务/促单/精简/婉拒语气' : '请先在系统设置配置 AI 引擎'"
                  @click="showPolishMenu = !showPolishMenu"
                >
                  <WandSparkles class="h-3 w-3 text-violet-500" />
                  {{ polishingAi ? '润色中…' : 'AI 润色' }}
                </button>
                <div
                  v-if="showPolishMenu"
                  class="absolute bottom-8 left-0 z-30 w-40 rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 shadow-xl"
                >
                  <button
                    v-for="st in BOT_POLISH_STYLES"
                    :key="st.key"
                    type="button"
                    class="flex w-full cursor-pointer rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                    @click="polishBotReplyDraft(st.key)"
                  >
                    {{ st.label }}
                  </button>
                </div>
              </div>
              <div v-if="translateEnabled" class="inline-flex items-center gap-1">
                <AppSelect
                  v-model="botTranslateTargetLang"
                  :options="BOT_TRANSLATE_LANG_OPTIONS"
                  size="xs"
                  fit
                />
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="translatingBotDraft || !replyText.trim()"
                  title="将当前回复草稿直接翻译为目标外语后发送给客户"
                  @click="translateBotReplyDraft"
                >
                  <Languages class="h-3 w-3 text-sky-600 dark:text-sky-400" />
                  {{ translatingBotDraft ? '翻译中…' : '翻译草稿' }}
                </button>
              </div>
              <button
                type="button"
                class="btn btn-xs"
                :class="replyParseMode === 'plain' ? 'border-amber-500/40 bg-amber-500/10 text-amber-700 dark:text-amber-300' : ''"
                :title="replyParseMode === 'html' ? '当前为 HTML 富文本模式（支持 <b>/<a>/<code>），点击切换纯文本避免尖括号报错' : '当前为纯文本模式（原样发送尖括号与符号），点击切回 HTML 富文本'"
                @click="replyParseMode = replyParseMode === 'html' ? 'plain' : 'html'"
              >
                {{ replyParseMode === 'html' ? 'HTML' : '纯文本' }}
              </button>

              <div
                v-if="showTplMenu"
                class="absolute bottom-8 left-0 z-30 flex max-h-64 w-76 flex-col rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1.5 shadow-xl"
              >
                <div v-if="store.templates.length > 4" class="mb-1.5">
                  <input
                    v-model="tplSearch"
                    class="input !h-7 w-full !px-2 !text-[11px]"
                    placeholder="搜索快捷话术名称或正文…"
                  />
                </div>
                <div class="overflow-y-auto">
                  <div v-if="filteredBotTemplates.length === 0" class="px-2 py-3 text-center text-[11px] text-[var(--muted)]">
                    {{ store.templates.length === 0 ? '暂无快捷话术模板' : '未匹配到相关话术' }}
                  </div>
                  <button
                    v-for="tpl in filteredBotTemplates"
                    :key="tpl.id"
                    type="button"
                    class="flex w-full cursor-pointer flex-col rounded-[6px] px-2.5 py-1.5 text-left hover:bg-[var(--surface-alt)]"
                    @click="insertTemplate(tpl.content)"
                  >
                    <span class="truncate font-medium text-[var(--ink)]">{{ tpl.name }}</span>
                    <span class="truncate text-[10.5px] text-[var(--muted)]">{{ tpl.content }}</span>
                  </button>
                </div>
              </div>
            </div>
            <span class="text-[10.5px] text-[var(--muted)]">/ 唤出快捷话术 · Ctrl+V 贴图 · ⌘/Ctrl+Enter 发送</span>
          </div>

          <div
            v-if="replyToMsg"
            class="flex items-center justify-between gap-2 rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1.5 text-[11px]"
          >
            <div class="min-w-0 flex-1 truncate text-[var(--ink-secondary)]">
              <Reply class="mr-1 inline h-3 w-3 text-[var(--accent)]" />
              <span class="font-medium text-[var(--ink)]">
                引用 #{{ replyToMsg.tg_message_id }} ({{ replyToMsg.sender_name || '客户' }})：
              </span>
              <span>{{ replyToMsg.text || replyToMsg.media_label || '消息' }}</span>
            </div>
            <button
              type="button"
              class="shrink-0 text-[var(--muted)] hover:text-[var(--ink)]"
              title="取消引用"
              @click="replyToMsg = null"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>

          <input
            v-if="showPhotoInput"
            v-model="replyPhotoUrl"
            class="input mono !h-8 w-full text-xs"
            placeholder="可选：公网 HTTPS 配图 URL（如 https://example.com/product.jpg）"
          />

          <div class="relative flex items-end gap-2">
            <!-- `/` 斜杠快捷话术浮动命令菜单 -->
            <div
              v-if="showSlashMenu"
              class="absolute bottom-full left-0 right-20 z-30 mb-1.5 max-h-52 overflow-y-auto rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 shadow-xl"
            >
              <div class="flex items-center justify-between px-2 py-1 text-[10px] text-[var(--muted)]">
                <span>快捷话术（自动展开变量与 Spintax）</span>
                <span>↑↓ 选择 · Enter / Tab 插入 · Esc 关闭</span>
              </div>
              <button
                v-for="(tpl, idx) in slashMatches"
                :key="tpl.id"
                type="button"
                class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs transition"
                :class="
                  idx === slashActiveIdx
                    ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                    : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
                "
                @mousedown.prevent="pickSlashTemplate(tpl.content)"
              >
                <span class="shrink-0 font-semibold">/{{ tpl.name }}</span>
                <span class="min-w-0 flex-1 truncate text-[11px] opacity-80">{{ tpl.content }}</span>
              </button>
            </div>
            <textarea
              v-model="replyText"
              rows="2"
              class="input flex-1 resize-none text-xs"
              :placeholder="
                replyParseMode === 'html'
                  ? '输入回复消息（输入 / 唤出快捷话术，支持 Ctrl+V 粘贴截图及 HTML 标签如 <b>加粗</b>）…'
                  : '输入纯文本回复消息（尖括号等符号原样发送，输入 / 唤出快捷话术，支持 Ctrl+V 贴图）…'
              "
              @keydown="onReplyKeydown"
              @paste="onReplyPaste"
            ></textarea>
            <button
              type="button"
              class="btn btn-primary h-10 shrink-0 px-4"
              :disabled="sending || botReplyOverLimit || (!replyText.trim() && !replyPhotoUrl.trim())"
              @click="sendReply"
            >
              <Send class="h-3.5 w-3.5" />
              {{ sending ? '发送中' : '发送' }}
            </button>
          </div>
          <div
            v-if="botReplyHtmlWarning"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-amber-500/35 bg-amber-500/10 px-2.5 py-1 text-[10.5px] text-amber-800 dark:text-amber-300"
          >
            <span class="flex items-center gap-1.5">
              <AlertTriangle class="h-3.5 w-3.5 shrink-0" />
              <span>{{ botReplyHtmlWarning }}</span>
            </span>
            <button
              type="button"
              class="shrink-0 cursor-pointer rounded bg-amber-500/20 px-1.5 py-0.5 text-[10px] font-medium hover:bg-amber-500/30"
              @click="replyParseMode = 'plain'"
            >
              改用纯文本发送
            </button>
          </div>
          <div
            v-if="showBotReplyCounter"
            class="flex items-center justify-end gap-2 text-[10.5px] tabular-nums"
            :class="botReplyOverLimit ? 'font-semibold text-rose-600 dark:text-rose-400' : 'text-amber-600 dark:text-amber-400'"
          >
            <span v-if="botReplyOverLimit">
              已超出 Telegram {{ replyPhotoUrl.trim() ? '附图配文' : '单条消息' }}上限（{{ botReplyUtf16Limit }} UTF-16 单位）
            </span>
            <span>{{ botReplyUtf16Len }} / {{ botReplyUtf16Limit }}</span>
          </div>
        </div>
      </template>
    </div>

    <!-- 一键沉淀优质回复至 AI 企业知识库弹窗 -->
    <div
      v-if="kbModalOpen"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
      @click.self="!kbSaving && (kbModalOpen = false)"
    >
      <div class="w-full max-w-lg space-y-3 rounded-[12px] border border-[var(--line)] bg-[var(--surface)] p-5 text-xs shadow-2xl">
        <div class="flex items-center justify-between">
          <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
            <BookText class="h-4 w-4 text-[var(--accent)]" />
            <span>沉淀实战问答至 AI 企业知识库</span>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" :disabled="kbSaving" @click="kbModalOpen = false">
            <X class="h-3.5 w-3.5" />
          </button>
        </div>
        <div>
          <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">FAQ 标题 / 典型客户提问</label>
          <input v-model="kbTitle" maxlength="120" class="input text-xs" placeholder="例如：如何开通 VIP 会员及收费标准？" />
        </div>
        <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
          <div>
            <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">知识库分类</label>
            <input v-model="kbCategory" maxlength="40" class="input text-xs" placeholder="Bot客服实战" />
          </div>
          <div>
            <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">检索关键词（逗号分隔）</label>
            <input v-model="kbKeywordsText" class="input text-xs" placeholder="价格, 会员, 怎么买" />
          </div>
        </div>
        <div>
          <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">标准解答正文</label>
          <textarea v-model="kbContent" rows="5" class="textarea text-xs" placeholder="供 AI 客服复用的标准回答…"></textarea>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button type="button" class="btn btn-sm" :disabled="kbSaving" @click="kbModalOpen = false">取消</button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="kbSaving" @click="submitBotReplyToKb">
            <Sparkles class="h-3.5 w-3.5" />
            {{ kbSaving ? '保存中…' : '存入 AI 知识库' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
