<script setup lang="ts">
/**
 * 账号对话与历史消息实时控制台视图。
 *
 * 支持：五分类对话筛选、6 秒增量轮询（600 条内存上限 + 切对话防串线保护）、
 * 777000 官方验证码提取、按 @用户名发起新私聊、图片/视频/语音流式预览、
 * 剪贴板粘贴/拖拽发图发文件、引用回复、撤回自己消息及 TXT/JSON 历史导出。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  ArrowDown,
  Bookmark,
  ChevronUp,
  Clock,
  Copy,
  CornerUpLeft,
  Database,
  Download,
  FileText,
  Filter,
  Forward,
  KeyRound,
  Languages,
  MessageSquare,
  Pencil,
  Pin,
  PinOff,
  Radio,
  RefreshCw,
  Search,
  Shield,
  SmilePlus,
  Sparkles,
  Trash2,
  UserCheck,
  X,
  ZoomIn,
} from 'lucide-vue-next'
import { downloadAuthenticatedFile } from '../api/http'
import {
  accountLabel,
  api,
  type ChatMessageItem,
  type DialogNoteRecord,
  type DialogSummary,
  type InboxAgentInfo,
  type InboxSummaryResult,
  type LeadPoolEntry,
  type UnifiedInboxItem,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import ChatComposer from '../components/history/ChatComposer.vue'
import DialogCrmPanel from '../components/history/DialogCrmPanel.vue'
import DialogListSidebar from '../components/history/DialogListSidebar.vue'
import MediaLightbox, { type LightboxPayload } from '../components/history/MediaLightbox.vue'
import MessageForwardModal from '../components/history/MessageForwardModal.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, store, toast } from '../stores/app'
import {
  avatarTone,
  dialogAvatarClass,
  dialogTypeLabel,
  extractOtpCode as extractOtpFromMsg,
  formatDayDivider,
  initialsOf,
  msgClock,
} from '../utils/chatFormat'

type TimePreset = 'all' | '24h' | '7d' | '30d' | 'custom'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const initialOpenInbox = store.historyOpenInbox
if (initialOpenInbox) {
  store.historyOpenInbox = false
}
const sidebarMode = ref<'single' | 'inbox'>(initialOpenInbox ? 'inbox' : 'single')
const inboxTriggerSeq = ref(0)
let loadedDialogsAccountId = ''

const sidebarRef = ref<{ stepDialog: (delta: -1 | 1) => boolean } | null>(null)
const deletingMsgId = ref<number | null>(null)
const downloadingMsgId = ref<number | null>(null)
const selectedAccountId = ref('')
const dialogs = ref<DialogSummary[]>([])
const dialogCounts = ref({ all: 0, private: 0, group: 0, channel: 0, bot: 0 })
const loadingDialogs = ref(false)
const dialogError = ref('')

const activeDialog = ref<DialogSummary | null>(null)
const messages = ref<ChatMessageItem[]>([])
const oldestId = ref<number | null>(null)
const hasMore = ref(false)
const loadingMessages = ref(false)
const loadingOlder = ref(false)
const messageError = ref('')

// 可折叠搜索与时间区间筛选
const showFilterBar = ref(false)
const msgQuery = ref('')
const timePreset = ref<TimePreset>('all')
const customFrom = ref('')
const customTo = ref('')

// 媒体加载状态与全屏灯箱
const imageLoaded = ref<Record<number, boolean>>({})
const imageError = ref<Record<number, boolean>>({})
const imageRetry = ref<Record<number, number>>({})
const lightbox = ref<LightboxPayload | null>(null)

// 引用回复目标、消息滚动容器与置顶/回底交互状态
const replyTarget = ref<ChatMessageItem | null>(null)
const scrollBox = ref<HTMLElement | null>(null)
const showJumpToBottom = ref(false)
const unreadBelowCount = ref(0)
const activePinnedIdx = ref(0)

const pinnedMessages = computed(() =>
  [...messages.value].filter((m) => m.pinned).reverse(),
)
const activePinnedMsg = computed<ChatMessageItem | null>(() => {
  if (pinnedMessages.value.length === 0) return null
  const idx = activePinnedIdx.value % pinnedMessages.value.length
  return pinnedMessages.value[idx] || pinnedMessages.value[0]
})

function cycleAndJumpPinned() {
  const list = pinnedMessages.value
  if (list.length === 0) return
  const idx = activePinnedIdx.value % list.length
  const target = list[idx]
  if (target) {
    jumpToMessage(target.id)
  }
  if (list.length > 1) {
    activePinnedIdx.value = (idx + 1) % list.length
  }
}

function onChatScroll() {
  const el = scrollBox.value
  if (!el) return
  const dist = el.scrollHeight - el.scrollTop - el.clientHeight
  showJumpToBottom.value = dist > 260
  if (dist < 120) {
    unreadBelowCount.value = 0
  }
}

// 客服协同（会话认领备注、转派同事、CRM 客户档案直显与黑名单状态）与编辑已发消息
const dialogNotesMap = ref<Record<string, DialogNoteRecord>>({})
const inboxAgents = ref<InboxAgentInfo[]>([])
const activeLead = ref<LeadPoolEntry | null>(null)
const activeLeadBlacklisted = ref(false)
const loadingActiveLead = ref(false)
const showCrmBar = ref(false)
const crmSaving = ref(false)
const crmPanelSaving = ref(false)
const isCrmNoteBusy = computed(() => crmSaving.value || crmPanelSaving.value)
const editingMsg = ref<ChatMessageItem | null>(null)
const editingMsgText = ref('')
const editingMsgBusy = ref(false)
const forwardingMsg = ref<ChatMessageItem | null>(null)

const handoffAgentOptions = computed(() => {
  const meLower = (store.username || '').trim().toLowerCase()
  return [
    { value: '', label: '未指派（待认领）' },
    ...inboxAgents.value.map((a) => ({
      value: a.username,
      label:
        meLower && a.username.trim().toLowerCase() === meLower
          ? `${a.username} (我)`
          : a.username,
      hint: a.allowed_tags?.length ? `${a.role_label} · #${a.allowed_tags.join(' #')}` : a.role_label,
    })),
  ]
})

const activeDialogNote = computed<DialogNoteRecord | null>(() => {
  if (!selectedAccountId.value || !activeDialog.value) return null
  return dialogNotesMap.value[`${selectedAccountId.value}:${activeDialog.value.dialog_id}`] || null
})

const activeAssigneeOptionValue = computed(() => {
  const raw = (activeDialogNote.value?.assignee || '').trim()
  if (!raw) return ''
  const rawLower = raw.toLowerCase()
  const matched = handoffAgentOptions.value.find(
    (opt) => opt.value && opt.value.trim().toLowerCase() === rawLower,
  )
  return matched ? matched.value : raw
})

const isPrivateCustomerDialog = computed(
  () =>
    Boolean(activeDialog.value) &&
    activeDialog.value?.dialog_type === 'private' &&
    !activeDialog.value?.is_official &&
    !activeDialog.value?.is_self &&
    (activeDialog.value?.dialog_id ?? 0) > 0,
)

let isUnmounted = false
let notesLoadSeq = 0

async function loadDialogNotes() {
  const reqSeq = ++notesLoadSeq
  try {
    const list = await api.listInboxNotes()
    if (isUnmounted || reqSeq !== notesLoadSeq) return
    const next: Record<string, DialogNoteRecord> = {}
    for (const r of list) {
      next[`${r.account_id}:${r.dialog_id}`] = r
    }
    dialogNotesMap.value = next
  } catch {
    // non-fatal
  }
}

async function loadInboxAgents() {
  try {
    const res = await api.listInboxAgents()
    if (isUnmounted) return
    inboxAgents.value = res.agents || []
  } catch {
    // non-fatal
  }
}

let leadLoadSeq = 0

async function loadActiveLead(userId: number | null) {
  const reqSeq = ++leadLoadSeq
  activeLead.value = null
  activeLeadBlacklisted.value = false
  if (!userId || userId <= 0) {
    loadingActiveLead.value = false
    return
  }
  loadingActiveLead.value = true
  try {
    const res = await api.getInboxLead(userId)
    if (!isUnmounted && reqSeq === leadLoadSeq && activeDialog.value?.dialog_id === userId) {
      activeLead.value = res.lead || null
      activeLeadBlacklisted.value = Boolean(res.blacklisted)
    }
  } catch {
    if (!isUnmounted && reqSeq === leadLoadSeq && activeDialog.value?.dialog_id === userId) {
      activeLead.value = null
      activeLeadBlacklisted.value = false
    }
  } finally {
    if (!isUnmounted && reqSeq === leadLoadSeq) {
      loadingActiveLead.value = false
    }
  }
}

function openActiveLeadInCrm() {
  if (!activeDialog.value || store.role === 'support') return
  const keyword =
    activeLead.value?.username?.trim() ||
    activeDialog.value.username?.trim() ||
    String(activeDialog.value.dialog_id)
  store.leadsPresetFilter = { tab: 'pool', search: keyword }
  emit('navigate', 'leads')
}

function onNotesUpdated(notes: DialogNoteRecord[]) {
  notesLoadSeq += 1
  const next = { ...dialogNotesMap.value }
  for (const r of notes) {
    next[`${r.account_id}:${r.dialog_id}`] = r
  }
  dialogNotesMap.value = next
}

function isFollowUpOverdue(raw?: string): boolean {
  const s = (raw || '').trim()
  if (!s) return false
  const ms = Date.parse(s.includes('T') ? s : s.replace(' ', 'T'))
  return !Number.isNaN(ms) && ms <= Date.now()
}

function onCrmNoteSaved(saved: DialogNoteRecord) {
  notesLoadSeq += 1
  dialogNotesMap.value[`${saved.account_id}:${saved.dialog_id}`] = saved
}

function onCrmNoteCleared(payload: { accountId: string; dialogId: number }) {
  notesLoadSeq += 1
  delete dialogNotesMap.value[`${payload.accountId}:${payload.dialogId}`]
}

watch(
  () => `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}`,
  () => {
    if (isPrivateCustomerDialog.value && activeDialog.value) {
      loadActiveLead(activeDialog.value.dialog_id)
    } else {
      loadActiveLead(null)
    }
  },
)

async function assignDialogToAgent(targetAssignee: string) {
  if (!selectedAccountId.value || !activeDialog.value || isCrmNoteBusy.value) return
  crmSaving.value = true
  try {
    const cur = activeDialogNote.value
    const saved = await api.saveInboxNote({
      account_id: selectedAccountId.value,
      dialog_id: activeDialog.value.dialog_id,
      assignee: targetAssignee,
      note: cur?.note || '',
      status: targetAssignee ? 'following' : 'open',
      follow_up_at: cur?.follow_up_at || undefined,
    })
    notesLoadSeq += 1
    dialogNotesMap.value[`${saved.account_id}:${saved.dialog_id}`] = saved
    toast(
      targetAssignee
        ? `已将对话转派给「${saved.assignee}」跟进`
        : '已取消认领，对话恢复为待认领',
      'success',
    )
  } catch (e: any) {
    toast(e.message || '转派失败', 'error')
  } finally {
    crmSaving.value = false
  }
}

async function toggleClaimDialog() {
  if (!selectedAccountId.value || !activeDialog.value || isCrmNoteBusy.value) return
  crmSaving.value = true
  try {
    const cur = activeDialogNote.value
    const meLower = (store.username || '').trim().toLowerCase()
    const alreadyMine =
      Boolean(meLower) &&
      Boolean(cur?.assignee) &&
      (cur?.assignee || '').trim().toLowerCase() === meLower
    const saved = await api.saveInboxNote({
      account_id: selectedAccountId.value,
      dialog_id: activeDialog.value.dialog_id,
      assignee: alreadyMine ? '' : '__self__',
      note: cur?.note || '',
      status: alreadyMine ? 'open' : 'following',
      follow_up_at: cur?.follow_up_at || undefined,
    })
    notesLoadSeq += 1
    dialogNotesMap.value[`${saved.account_id}:${saved.dialog_id}`] = saved
    toast(alreadyMine ? '已取消认领该对话' : `已认领该对话（跟进人：${saved.assignee}）`, 'success')
  } catch (e: any) {
    toast(e.message || '操作失败', 'error')
  } finally {
    crmSaving.value = false
  }
}

function openEditOwnMessage(m: ChatMessageItem) {
  if (deletingMsgId.value === m.id) return
  editingMsg.value = m
  editingMsgText.value = m.text || ''
}

async function submitEditOwnMessage() {
  if (editingMsgBusy.value) return
  if (!selectedAccountId.value || !activeDialog.value || !editingMsg.value) return
  const trimmed = editingMsgText.value.trim()
  if (!trimmed) return toast('消息内容不能为空', 'error')
  if (trimmed.length > 4096) {
    return toast(`编辑后的消息长度 (${trimmed.length}) 超过 Telegram 上限 (4096 UTF-16 字符单位)`, 'error')
  }
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const reqHash = activeDialog.value.access_hash
  const reqTitle = activeDialog.value.title
  const targetMsg = editingMsg.value
  editingMsgBusy.value = true
  try {
    await api.editAccountMessage(reqAccId, targetMsg.id, {
      dialog_id: reqDialogId,
      access_hash: reqHash,
      text: trimmed,
      dialog_title: reqTitle,
    })
    if (selectedAccountId.value === reqAccId && activeDialog.value?.dialog_id === reqDialogId) {
      const liveMsg = messages.value.find((x) => x.id === targetMsg.id) || targetMsg
      liveMsg.text = trimmed
      liveMsg.edited = true
      if (translatedMap.value[targetMsg.id]) {
        const nextMap = { ...translatedMap.value }
        delete nextMap[targetMsg.id]
        translatedMap.value = nextMap
      }
      if (editingMsg.value?.id === targetMsg.id) {
        editingMsg.value = null
      }
    }
    toast('消息已修改', 'success')
  } catch (e: any) {
    toast(e.message || '编辑消息失败', 'error')
  } finally {
    editingMsgBusy.value = false
  }
}

// 实时增量轮询（600 条内存上限）与引用跳转高亮
const MAX_LIVE_MESSAGES = 600
const livePoll = ref(true)
let pollTimer: ReturnType<typeof setInterval> | null = null
let highlightTimer: ReturnType<typeof setTimeout> | null = null
let pollingInFlight = false
let dialogsLoadSeq = 0
let messagesLoadSeq = 0
const highlightedMsgId = ref<number | null>(null)

function extractOtpCode(m: ChatMessageItem): string | null {
  return extractOtpFromMsg(m, activeDialog.value)
}

function jumpToMessage(msgId: number) {
  const el = document.getElementById(`chat-msg-${msgId}`)
  if (!el) {
    toast('原消息不在当前已加载范围内，可点击上方“加载更早的历史消息”', 'info')
    return
  }
  el.scrollIntoView({ behavior: 'smooth', block: 'center' })
  highlightedMsgId.value = msgId
  if (highlightTimer) clearTimeout(highlightTimer)
  highlightTimer = setTimeout(() => {
    if (highlightedMsgId.value === msgId) highlightedMsgId.value = null
    highlightTimer = null
  }, 1800)
}

async function onDialogResolved(found: DialogSummary) {
  const existsIdx = dialogs.value.findIndex((d) => d.dialog_id === found.dialog_id)
  if (existsIdx >= 0) {
    await openDialog(dialogs.value[existsIdx])
  } else {
    dialogs.value.unshift(found)
    dialogCounts.value.all += 1
    await openDialog(found)
  }
}

async function deleteOwnMessage(m: ChatMessageItem) {
  if (!selectedAccountId.value || !activeDialog.value || deletingMsgId.value !== null) return
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const reqHash = activeDialog.value.access_hash
  const ok = await askConfirm({
    title: '撤回 / 删除此消息',
    message: `确定从 Telegram 删除消息 #${m.id}？删除后无法恢复。`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok || deletingMsgId.value !== null) return
  if (selectedAccountId.value !== reqAccId || activeDialog.value?.dialog_id !== reqDialogId) return
  deletingMsgId.value = m.id
  try {
    await api.deleteAccountMessage(reqAccId, m.id, reqDialogId, reqHash)
    if (selectedAccountId.value === reqAccId && activeDialog.value?.dialog_id === reqDialogId) {
      messages.value = messages.value.filter((x) => x.id !== m.id)
      if (replyTarget.value?.id === m.id) replyTarget.value = null
      if (editingMsg.value?.id === m.id) {
        editingMsg.value = null
        editingMsgText.value = ''
      }
      if (forwardingMsg.value?.id === m.id) forwardingMsg.value = null
      if (reactPickerMsgId.value === m.id) reactPickerMsgId.value = null
      if (translatedMap.value[m.id]) {
        const nextMap = { ...translatedMap.value }
        delete nextMap[m.id]
        translatedMap.value = nextMap
      }
    }
    toast('消息已删除', 'success')
  } catch (e: any) {
    toast(e.message || '删除消息失败', 'error')
  } finally {
    if (deletingMsgId.value === m.id) deletingMsgId.value = null
  }
}

const QUICK_REACTIONS = ['👍', '❤️', '🔥', '👌', '🎉', '😂']
const reactPickerMsgId = ref<number | null>(null)
const reactingMsgIds = ref<Set<number>>(new Set())
const pinningMsgIds = ref<Set<number>>(new Set())

function setMsgBusyFlag(setRef: { value: Set<number> }, id: number, busy: boolean) {
  const next = new Set(setRef.value)
  if (busy) next.add(id)
  else next.delete(id)
  setRef.value = next
}

async function reactToMessage(m: ChatMessageItem, emoji: string) {
  if (
    !selectedAccountId.value ||
    !activeDialog.value ||
    reactingMsgIds.value.has(m.id) ||
    deletingMsgId.value === m.id
  ) {
    return
  }
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const reqKey = `${reqAccId}:${reqDialogId}`
  const reqHash = activeDialog.value.access_hash
  const reqTitle = activeDialog.value.title
  const prev = (m.reactions || []).map((r) => ({ ...r }))
  const alreadyChosen = prev.find((r) => r.chosen && r.emoji === emoji)
  const targetEmoji = alreadyChosen ? '' : emoji
  reactPickerMsgId.value = null
  setMsgBusyFlag(reactingMsgIds, m.id, true)

  // 乐观更新本地气泡表态列表
  const next = prev
    .map((r) => (r.chosen ? { ...r, chosen: false, count: Math.max(0, r.count - 1) } : r))
    .filter((r) => r.count > 0)
  if (targetEmoji) {
    const hit = next.find((r) => r.emoji === targetEmoji)
    if (hit) {
      hit.count += 1
      hit.chosen = true
    } else {
      next.push({ emoji: targetEmoji, count: 1, chosen: true })
    }
  }
  m.reactions = next

  try {
    await api.reactChatMessage(reqAccId, {
      dialog_id: reqDialogId,
      access_hash: reqHash,
      msg_id: m.id,
      emoji: targetEmoji,
      dialog_title: reqTitle,
    })
  } catch (e: any) {
    if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      const liveMsg = messages.value.find((x) => x.id === m.id) || m
      liveMsg.reactions = prev
      toast(e.message || '发送表态失败', 'error')
    }
  } finally {
    if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      setMsgBusyFlag(reactingMsgIds, m.id, false)
    }
  }
}

async function togglePinMessage(m: ChatMessageItem) {
  if (
    !selectedAccountId.value ||
    !activeDialog.value ||
    pinningMsgIds.value.has(m.id) ||
    deletingMsgId.value === m.id
  ) {
    return
  }
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const reqKey = `${reqAccId}:${reqDialogId}`
  const reqHash = activeDialog.value.access_hash
  const reqTitle = activeDialog.value.title
  const wantUnpin = Boolean(m.pinned)
  setMsgBusyFlag(pinningMsgIds, m.id, true)
  try {
    await api.pinChatMessage(reqAccId, {
      dialog_id: reqDialogId,
      access_hash: reqHash,
      msg_id: m.id,
      unpin: wantUnpin,
      silent: true,
      dialog_title: reqTitle,
    })
    if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      const liveMsg = messages.value.find((x) => x.id === m.id) || m
      liveMsg.pinned = !wantUnpin
    }
    toast(wantUnpin ? '已取消置顶该条消息' : '已静默置顶该条消息', 'success')
  } catch (e: any) {
    if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      toast(e.message || (wantUnpin ? '取消置顶失败' : '置顶消息失败（可能无管理员权限）'), 'error')
    }
  } finally {
    if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      setMsgBusyFlag(pinningMsgIds, m.id, false)
    }
  }
}

async function pollNewMessages() {
  if (
    isUnmounted ||
    !livePoll.value ||
    pollingInFlight ||
    loadingMessages.value ||
    !selectedAccountId.value ||
    !activeDialog.value ||
    hasActiveMsgFilter.value ||
    document.hidden
  ) {
    return
  }
  const pollAccountId = selectedAccountId.value
  const pollDialogId = activeDialog.value.dialog_id
  const pollSeq = messagesLoadSeq
  const maxId = messages.value.reduce((max, m) => Math.max(max, m.id), 0)
  if (maxId <= 0) return
  pollingInFlight = true
  try {
    const page = await api.listAccountMessages(pollAccountId, {
      dialog_id: pollDialogId,
      access_hash: activeDialog.value.access_hash,
      limit: 30,
      min_id: maxId,
    })
    if (
      isUnmounted ||
      pollSeq !== messagesLoadSeq ||
      hasActiveMsgFilter.value ||
      loadingMessages.value ||
      selectedAccountId.value !== pollAccountId ||
      activeDialog.value?.dialog_id !== pollDialogId
    ) {
      return
    }
    if (page.messages.length > 0) {
      const existing = new Set(messages.value.map((m) => m.id))
      const fresh = page.messages.filter((m) => !existing.has(m.id))
      if (fresh.length > 0) {
        const wasNearBottom =
          !scrollBox.value ||
          scrollBox.value.scrollHeight - scrollBox.value.scrollTop - scrollBox.value.clientHeight < 140
        messages.value.push(...fresh)
        if (!hasActiveMsgFilter.value && messages.value.length > MAX_LIVE_MESSAGES) {
          messages.value = messages.value.slice(-MAX_LIVE_MESSAGES)
          oldestId.value = messages.value[0]?.id ?? oldestId.value
          hasMore.value = true
        }
        const latest = fresh[fresh.length - 1]
        activeDialog.value.last_message_text = latest.text
          ? latest.text.slice(0, 120)
          : latest.media_label || ''
        activeDialog.value.last_message_time = latest.date
        activeDialog.value.last_message_ts = latest.date_ts
        if (wasNearBottom) {
          await scrollToBottom()
        } else {
          unreadBelowCount.value += fresh.length
          showJumpToBottom.value = true
        }
        api
          .markDialogRead(
            pollAccountId,
            pollDialogId,
            activeDialog.value.access_hash,
          )
          .catch(() => {})
      }
    }
  } catch {
    // quiet background poll
  } finally {
    pollingInFlight = false
  }
}

const hasActiveMsgFilter = computed(() => Boolean(msgQuery.value.trim()) || timePreset.value !== 'all')

interface GroupedMessage {
  msg: ChatMessageItem
  dateDivider: string | null
  showSender: boolean
  isFirstInGroup: boolean
}

const groupedMessages = computed<GroupedMessage[]>(() => {
  const out: GroupedMessage[] = []
  let prevDay = ''
  let prevSenderKey = ''

  for (const m of messages.value) {
    const day = m.date.slice(0, 10)
    const dateDivider = day !== prevDay ? formatDayDivider(day) : null
    const senderKey = m.outgoing ? '__me__' : `${m.sender_id ?? m.sender_name}`
    const isFirstInGroup = Boolean(dateDivider) || senderKey !== prevSenderKey
    const showSender = !m.outgoing && isFirstInGroup

    out.push({ msg: m, dateDivider, showSender, isFirstInGroup })
    prevDay = day
    prevSenderKey = senderKey
  }
  return out
})

function resolveTimeBounds(): { date_from: number | null; date_to: number | null } {
  const nowSec = Math.floor(Date.now() / 1000)
  if (timePreset.value === '24h') return { date_from: nowSec - 86400, date_to: null }
  if (timePreset.value === '7d') return { date_from: nowSec - 7 * 86400, date_to: null }
  if (timePreset.value === '30d') return { date_from: nowSec - 30 * 86400, date_to: null }
  if (timePreset.value === 'custom') {
    const f = customFrom.value ? Math.floor(new Date(customFrom.value).getTime() / 1000) : null
    const t = customTo.value ? Math.floor(new Date(customTo.value).getTime() / 1000) : null
    return {
      date_from: f && Number.isFinite(f) ? f : null,
      date_to: t && Number.isFinite(t) ? t : null,
    }
  }
  return { date_from: null, date_to: null }
}

function mediaUrl(m: ChatMessageItem, download = false): string {
  if (!selectedAccountId.value || !activeDialog.value) return ''
  const base = api.buildMessageMediaUrl(
    selectedAccountId.value,
    m.id,
    activeDialog.value.dialog_id,
    activeDialog.value.access_hash,
    download,
  )
  const retry = imageRetry.value[m.id] || 0
  return retry > 0 ? `${base}&r=${retry}` : base
}

function openLightbox(m: ChatMessageItem) {
  lightbox.value = {
    url: mediaUrl(m, false),
    downloadUrl: mediaUrl(m, true),
    title: m.media_filename || `photo_${m.id}.jpg`,
    caption: m.text || '',
    time: `${m.outgoing ? '我' : m.sender_name} · ${m.date}`,
  }
}

function retryImage(msgId: number) {
  imageError.value[msgId] = false
  imageLoaded.value[msgId] = false
  imageRetry.value[msgId] = (imageRetry.value[msgId] || 0) + 1
}

async function downloadAttachment(m: ChatMessageItem) {
  if (downloadingMsgId.value !== null) return
  const url = mediaUrl(m, true)
  if (!url) return
  downloadingMsgId.value = m.id
  try {
    const fallbackName = (m.media_filename || `attachment_${m.id}.bin`).replace(/[\\/:*?"<>|]/g, '_')
    const res = await downloadAuthenticatedFile(url, fallbackName)
    toast(`已下载附件 ${res.filename}`, 'success')
  } catch (e: any) {
    toast(e?.message || '下载附件失败', 'error')
  } finally {
    if (downloadingMsgId.value === m.id) downloadingMsgId.value = null
  }
}

async function copyText(text: string) {
  if (!text) return
  try {
    await navigator.clipboard.writeText(text)
    toast('已复制到剪贴板', 'info')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

async function scrollToBottom(smooth = false) {
  await nextTick()
  if (scrollBox.value) {
    if (smooth) {
      scrollBox.value.scrollTo({ top: scrollBox.value.scrollHeight, behavior: 'smooth' })
    } else {
      scrollBox.value.scrollTop = scrollBox.value.scrollHeight
    }
  }
  showJumpToBottom.value = false
  unreadBelowCount.value = 0
}

async function loadDialogs(reconnect = false) {
  if (!selectedAccountId.value) return
  const reqAccId = selectedAccountId.value
  // 递增会话列表请求序号，防止切号或连点刷新时过期请求覆写加载态或误报旧账号错误
  const reqSeq = ++dialogsLoadSeq
  loadingDialogs.value = true
  dialogError.value = ''
  try {
    const res = await api.listAccountDialogs(reqAccId, { limit: 300, reconnect })
    if (reqSeq !== dialogsLoadSeq || selectedAccountId.value !== reqAccId) return
    dialogs.value = res.dialogs
    dialogCounts.value = res.counts
    loadedDialogsAccountId = reqAccId
    if (activeDialog.value) {
      const updated = res.dialogs.find((d) => d.dialog_id === activeDialog.value?.dialog_id)
      if (updated) activeDialog.value = updated
    }
  } catch (e: any) {
    if (reqSeq !== dialogsLoadSeq || selectedAccountId.value !== reqAccId) return
    dialogError.value = e.message || '读取对话列表失败'
    toast(dialogError.value, 'error')
  } finally {
    if (reqSeq === dialogsLoadSeq) {
      loadingDialogs.value = false
    }
  }
}

async function openDialog(d: DialogSummary): Promise<boolean> {
  const targetAccountId = selectedAccountId.value
  messagesLoadSeq += 1
  loadingMessages.value = false
  loadingOlder.value = false
  activeDialog.value = d
  messages.value = []
  oldestId.value = null
  hasMore.value = false
  messageError.value = ''
  activePinnedIdx.value = 0
  showJumpToBottom.value = false
  unreadBelowCount.value = 0
  replyTarget.value = null
  editingMsg.value = null
  editingMsgText.value = ''
  reactPickerMsgId.value = null
  forwardingMsg.value = null
  lightbox.value = null
  highlightedMsgId.value = null
  imageLoaded.value = {}
  imageError.value = {}
  imageRetry.value = {}
  const loaded = await loadMessages(true)
  // 仅当消息真正拉取成功且用户仍停留在当前对话时才标记已读，避免拉取失败或快速切换时误消未读红点
  if (
    loaded &&
    d.unread_count > 0 &&
    targetAccountId &&
    selectedAccountId.value === targetAccountId &&
    activeDialog.value?.dialog_id === d.dialog_id
  ) {
    d.unread_count = 0
    api.markDialogRead(targetAccountId, d.dialog_id, d.access_hash).catch(() => {})
  }
  return loaded
}

async function loadMessages(reset = true): Promise<boolean> {
  if (!selectedAccountId.value || !activeDialog.value) return false
  const { date_from, date_to } = resolveTimeBounds()
  if (date_from !== null && date_to !== null && date_from > date_to) {
    toast('开始时间不能晚于结束时间', 'error')
    return false
  }
  if (reset) {
    loadingMessages.value = true
    loadingOlder.value = false
    messageError.value = ''
    activePinnedIdx.value = 0
    showJumpToBottom.value = false
    unreadBelowCount.value = 0
  } else {
    if (!hasMore.value || !oldestId.value || loadingOlder.value || loadingMessages.value) return false
    loadingOlder.value = true
  }

  const reqSeq = ++messagesLoadSeq
  const reqAccountId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const prevHeight = scrollBox.value?.scrollHeight ?? 0

  try {
    const page = await api.listAccountMessages(reqAccountId, {
      dialog_id: reqDialogId,
      access_hash: activeDialog.value.access_hash,
      limit: 50,
      offset_id: reset ? 0 : (oldestId.value ?? 0),
      q: msgQuery.value,
      date_from,
      date_to,
    })

    if (
      isUnmounted ||
      reqSeq !== messagesLoadSeq ||
      selectedAccountId.value !== reqAccountId ||
      activeDialog.value?.dialog_id !== reqDialogId
    ) {
      return false
    }

    if (reset) {
      messages.value = page.messages
      oldestId.value = page.oldest_id
      hasMore.value = page.has_more
      await scrollToBottom()
    } else {
      const existingIds = new Set(messages.value.map((m) => m.id))
      const older = page.messages.filter((m) => !existingIds.has(m.id))
      messages.value = [...older, ...messages.value]
      oldestId.value = page.oldest_id ?? oldestId.value
      hasMore.value = page.has_more
      await nextTick()
      if (scrollBox.value) {
        scrollBox.value.scrollTop = scrollBox.value.scrollHeight - prevHeight
      }
    }
    return true
  } catch (e: any) {
    if (
      isUnmounted ||
      reqSeq !== messagesLoadSeq ||
      selectedAccountId.value !== reqAccountId ||
      activeDialog.value?.dialog_id !== reqDialogId
    ) {
      return false
    }
    const errMsg = e.message || '读取历史消息失败'
    if (reset) {
      messageError.value = errMsg
    }
    toast(errMsg, 'error')
    return false
  } finally {
    if (reqSeq === messagesLoadSeq) {
      loadingMessages.value = false
      loadingOlder.value = false
    }
  }
}

function resetMessageFilters() {
  const presetChanged = timePreset.value !== 'all'
  msgQuery.value = ''
  timePreset.value = 'all'
  customFrom.value = ''
  customTo.value = ''
  // 当 timePreset 从非 all 切回 all 时，watch(timePreset) 会自动触发一次 loadMessages(true)，避免重复 RPC
  if (!presetChanged) {
    void loadMessages(true)
  }
}

const exportingMessages = ref(false)

async function exportCurrent(format: 'txt' | 'json') {
  if (exportingMessages.value || !selectedAccountId.value || !activeDialog.value) return
  const { date_from, date_to } = resolveTimeBounds()
  if (date_from !== null && date_to !== null && date_from > date_to) {
    return toast('开始时间不能晚于结束时间', 'error')
  }
  const url = api.buildExportMessagesUrl(selectedAccountId.value, {
    dialog_id: activeDialog.value.dialog_id,
    access_hash: activeDialog.value.access_hash,
    format,
    limit: 1000,
    q: msgQuery.value,
    date_from,
    date_to,
    title: activeDialog.value.title,
  })
  exportingMessages.value = true
  try {
    const safeTitle = (activeDialog.value.title || `dialog-${activeDialog.value.dialog_id}`)
      .replace(/[\\/:*?"<>|]/g, '_')
      .slice(0, 40)
    const res = await downloadAuthenticatedFile(url, `${safeTitle}.${format}`)
    toast(`已导出聊天记录 ${res.filename}`, 'success')
  } catch (e: any) {
    toast(e.message || '导出聊天记录失败', 'error')
  } finally {
    exportingMessages.value = false
  }
}

/** 处理底部回复输入栏发送成功事件：追加消息气泡、更新对话预览并滚动到底部。 */
async function onComposerSent(payload: {
  message: ChatMessageItem
  previewText: string
  autoClaimed?: DialogNoteRecord | null
  crmAdvanced?: boolean
}) {
  if (!messages.value.some((m) => m.id === payload.message.id)) {
    messages.value.push(payload.message)
    if (!hasActiveMsgFilter.value && messages.value.length > MAX_LIVE_MESSAGES) {
      messages.value = messages.value.slice(-MAX_LIVE_MESSAGES)
      oldestId.value = messages.value[0]?.id ?? oldestId.value
      hasMore.value = true
    }
  }
  if (activeDialog.value) {
    activeDialog.value.last_message_text = payload.previewText
    activeDialog.value.last_message_time = payload.message.date
    activeDialog.value.last_message_ts = payload.message.date_ts
  }
  if (payload.autoClaimed) {
    notesLoadSeq += 1
    dialogNotesMap.value[`${payload.autoClaimed.account_id}:${payload.autoClaimed.dialog_id}`] =
      payload.autoClaimed
  }
  if (payload.crmAdvanced && activeDialog.value && isPrivateCustomerDialog.value) {
    loadActiveLead(activeDialog.value.dialog_id)
  }
  await scrollToBottom()
}

function findMessageSnippet(id: number): string {
  const found = messages.value.find((m) => m.id === id)
  if (!found) return `消息 #${id}`
  const body = found.text || found.media_label || ''
  return `${found.outgoing ? '我' : found.sender_name}: ${body.slice(0, 50)}`
}

/** 支持按 Escape 关闭当前编辑消息框、表情表态弹层或取消引用回复（自动让位于 ConfirmDialog / Lightbox / ForwardModal 等上层弹层）。 */
useEscapeKey(
  () =>
    Boolean(
      !lightbox.value &&
        !forwardingMsg.value &&
        (editingMsg.value || reactPickerMsgId.value !== null || replyTarget.value),
    ),
  () => {
    if (editingMsg.value) {
      if (!editingMsgBusy.value) editingMsg.value = null
    } else if (reactPickerMsgId.value !== null) {
      reactPickerMsgId.value = null
    } else if (replyTarget.value) {
      replyTarget.value = null
    }
  },
)

let suppressNextAccountReset = false
const activeAccountLabel = computed(() => {
  const acc = store.accounts.find((a) => a.id === selectedAccountId.value)
  return acc ? accountLabel(acc) : ''
})

// 消息实时翻译结果缓存（切对话自动清空）
const translatedMap = ref<Record<number, string>>({})
const translatingMsgIds = ref<Set<number>>(new Set())
const translateEnabled = computed(() => Boolean(store.settings?.translate_enabled))

// AI 对话摘要与客户意向评级状态（切对话自动清空）
const aiSummary = ref<InboxSummaryResult | null>(null)
const summarizingDialog = ref(false)
let aiSummarySeq = 0
let resolveSeq = 0

watch(
  () => `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}`,
  () => {
    translatedMap.value = {}
    translatingMsgIds.value = new Set()
    reactingMsgIds.value = new Set()
    pinningMsgIds.value = new Set()
    aiSummarySeq += 1
    aiSummary.value = null
    summarizingDialog.value = false
  },
)

async function runAiSummary() {
  if (
    !activeDialog.value ||
    !selectedAccountId.value ||
    summarizingDialog.value ||
    loadingMessages.value ||
    messages.value.length === 0
  ) {
    return
  }
  const reqSeq = ++aiSummarySeq
  const reqKey = `${selectedAccountId.value}:${activeDialog.value.dialog_id}`
  summarizingDialog.value = true
  try {
    const recent = messages.value
      .filter((m) => m.text?.trim())
      .slice(-20)
      .map((m) => ({ outgoing: m.outgoing, text: m.text }))
    const res = await api.summarizeInboxDialog({
      account_id: selectedAccountId.value,
      dialog_id: activeDialog.value.dialog_id,
      access_hash: activeDialog.value.access_hash,
      sender_name: activeDialog.value.title,
      recent_messages: recent,
    })
    if (
      !isUnmounted &&
      reqSeq === aiSummarySeq &&
      `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey
    ) {
      aiSummary.value = res
    }
  } catch (e: any) {
    if (
      !isUnmounted &&
      reqSeq === aiSummarySeq &&
      `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey
    ) {
      toast(e.message || 'AI 对话摘要生成失败', 'error')
    }
  } finally {
    if (
      reqSeq === aiSummarySeq &&
      `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey
    ) {
      summarizingDialog.value = false
    }
  }
}

async function translateMessage(msg: ChatMessageItem) {
  if (!msg.text?.trim() || translatingMsgIds.value.has(msg.id) || deletingMsgId.value === msg.id) return
  const reqKey = `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}`
  setMsgBusyFlag(translatingMsgIds, msg.id, true)
  try {
    const res = await api.translateInboxText(
      msg.text,
      store.settings?.translate_default_target || 'zh-CN',
    )
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      translatedMap.value = { ...translatedMap.value, [msg.id]: res.translated }
    }
  } catch (e: any) {
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      toast(e.message || '翻译失败', 'error')
    }
  } finally {
    if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      setMsgBusyFlag(translatingMsgIds, msg.id, false)
    }
  }
}

/** 从「全号聚合收件箱」点击某条对话：无缝切换至归属账号并在右侧打开该对话准备回复。 */
async function openInboxItem(item: UnifiedInboxItem) {
  const summary: DialogSummary = {
    dialog_id: item.dialog_id,
    access_hash: item.access_hash,
    dialog_type: item.dialog_type,
    peer_kind: item.peer_kind,
    title: item.title,
    username: item.username,
    phone: '',
    is_bot: item.dialog_type === 'bot',
    is_official: item.is_official,
    is_self: false,
    unread_count: item.unread_count,
    pinned: false,
    archived: false,
    can_send: item.can_send,
    last_message_id: item.last_message_id,
    last_message_text: item.last_message_text,
    last_message_time: item.last_message_time,
    last_message_ts: item.last_message_ts,
  }
  if (selectedAccountId.value !== item.account_id) {
    suppressNextAccountReset = true
    selectedAccountId.value = item.account_id
    store.historyAccountId = item.account_id
  }
  const loaded = await openDialog(summary)
  if (loaded) {
    item.unread_count = 0
  }
}

watch(selectedAccountId, (nextId) => {
  // 无论是否由聚合收件箱触发切号，均先失效旧账号的单号对话列表缓存与在途拉取
  dialogsLoadSeq += 1
  loadingDialogs.value = false
  dialogs.value = []
  dialogCounts.value = { all: 0, private: 0, group: 0, channel: 0, bot: 0 }
  loadedDialogsAccountId = ''
  dialogError.value = ''
  if (suppressNextAccountReset) {
    suppressNextAccountReset = false
    if (nextId) {
      store.historyAccountId = nextId
      // 聚合收件箱模式下不抢发 300 条单号对话拉取，切回单号会话时再按需加载
      if (sidebarMode.value === 'single') {
        loadDialogs(false)
      }
    }
    return
  }
  messagesLoadSeq += 1
  resolveSeq += 1
  loadingMessages.value = false
  loadingOlder.value = false
  activeDialog.value = null
  messages.value = []
  oldestId.value = null
  hasMore.value = false
  messageError.value = ''
  activePinnedIdx.value = 0
  showJumpToBottom.value = false
  unreadBelowCount.value = 0
  replyTarget.value = null
  editingMsg.value = null
  editingMsgText.value = ''
  forwardingMsg.value = null
  lightbox.value = null
  reactPickerMsgId.value = null
  highlightedMsgId.value = null
  imageLoaded.value = {}
  imageError.value = {}
  imageRetry.value = {}
  if (nextId) {
    store.historyAccountId = nextId
    if (sidebarMode.value === 'single') {
      loadDialogs(false)
    }
  }
})

/** 监听账号列表变化：剔除已被删除/失权的选中账号，或在首次同步完成后自动选中默认账号。 */
watch(
  () => store.accounts,
  (list) => {
    if (selectedAccountId.value && !list.some((a) => a.id === selectedAccountId.value)) {
      if (store.historyAccountId === selectedAccountId.value) {
        store.historyAccountId = ''
      }
      selectedAccountId.value = ''
    }
    if (sidebarMode.value === 'single' && !selectedAccountId.value && list.length > 0) {
      const preferred =
        store.historyAccountId && list.some((a) => a.id === store.historyAccountId)
          ? store.historyAccountId
          : (list.find((a) => a.status === '可用') || list[0]).id
      selectedAccountId.value = preferred
    }
  },
)

/** 当侧边栏由「聚合收件箱」切回「单号会话」时，按需懒加载当前选中账号的完整对话列表。 */
watch(sidebarMode, (mode) => {
  if (mode !== 'single') return
  if (!selectedAccountId.value && store.accounts.length > 0) {
    const preferred =
      store.historyAccountId && store.accounts.some((a) => a.id === store.historyAccountId)
        ? store.historyAccountId
        : (store.accounts.find((a) => a.status === '可用') || store.accounts[0]).id
    selectedAccountId.value = preferred
    return
  }
  if (selectedAccountId.value && loadedDialogsAccountId !== selectedAccountId.value && !loadingDialogs.value) {
    loadDialogs(false)
  }
})

/** 监听来自 ⌘K 命令面板或账号列表跳转的外部账号切换指令（停留在聊天页时也能立即切号）。 */
watch(
  () => store.historyAccountId,
  (nextId) => {
    if (!nextId) {
      if (selectedAccountId.value && !store.accounts.some((a) => a.id === selectedAccountId.value)) {
        selectedAccountId.value = ''
      }
      return
    }
    if (nextId !== selectedAccountId.value && store.accounts.some((a) => a.id === nextId)) {
      if (sidebarMode.value !== 'single') {
        sidebarMode.value = 'single'
      }
      selectedAccountId.value = nextId
    }
  },
)

/** 消费来自线索 CRM「去私聊」的外部 @username 直开对话指令。 */
async function consumeResolveUsername() {
  const uname = store.historyResolveUsername.trim()
  if (!uname) return
  store.historyResolveUsername = ''
  sidebarMode.value = 'single'
  let accId = selectedAccountId.value
  if (!accId || !store.accounts.some((a) => a.id === accId)) {
    const preferred =
      (store.historyAccountId && store.accounts.find((a) => a.id === store.historyAccountId)) ||
      store.accounts.find((a) => a.status === '可用') ||
      store.accounts[0]
    if (!preferred) {
      toast('暂无可用账号发起私聊', 'error')
      return
    }
    accId = preferred.id
    selectedAccountId.value = accId
  }
  // 等待 watch(selectedAccountId) 完成异步微任务 flush，防止其在请求在途时自增 resolveSeq 误取消本次私聊直达
  await nextTick()
  if (isUnmounted || selectedAccountId.value !== accId) return
  const reqSeq = ++resolveSeq
  try {
    const res = await api.resolveAccountDialog(accId, uname)
    if (isUnmounted || reqSeq !== resolveSeq || selectedAccountId.value !== accId) return
    await onDialogResolved(res.dialog)
    toast(`已打开与 ${res.dialog.title} 的私聊对话`, 'success')
  } catch (e: any) {
    if (isUnmounted || reqSeq !== resolveSeq || selectedAccountId.value !== accId) return
    toast(e.message || `解析 @${uname} 发起对话失败`, 'error')
  }
}

/** 监听来自 ⌘K 命令面板的直达聚合收件箱指令（已在收件箱页停留时立即刷新一次）。 */
watch(
  () => store.historyResolveUsername,
  (val) => {
    if (val && val.trim()) {
      void consumeResolveUsername()
    }
  },
)

watch(
  () => store.historyOpenInbox,
  (flag) => {
    if (!flag) return
    store.historyOpenInbox = false
    if (sidebarMode.value === 'inbox') {
      inboxTriggerSeq.value += 1
    } else {
      sidebarMode.value = 'inbox'
    }
  },
)

watch(timePreset, (val) => {
  if (val !== 'custom' && activeDialog.value) {
    loadMessages(true)
  }
})

function onInboxKeydown(e: KeyboardEvent) {
  if (
    e.defaultPrevented ||
    store.confirmDialog ||
    lightbox.value ||
    forwardingMsg.value ||
    editingMsg.value
  ) {
    return
  }
  if (e.altKey && !e.ctrlKey && !e.metaKey && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
    if (sidebarRef.value?.stepDialog(e.key === 'ArrowDown' ? 1 : -1)) {
      e.preventDefault()
    }
  }
}

async function copyHeaderMeta(value: string, label: string) {
  if (!value) return
  try {
    await navigator.clipboard.writeText(value)
    toast(`已复制${label}：${value}`, 'success')
  } catch {
    toast(`复制${label}失败，请手动选中复制`, 'error')
  }
}

onMounted(() => {
  window.addEventListener('keydown', onInboxKeydown)
  pollTimer = setInterval(pollNewMessages, 6000)
  loadDialogNotes()
  loadInboxAgents()
  // 仅在「单号会话」模式下初始化选中账号并拉取对话；若经由 ⌘K 直达聚合收件箱则跳过多余的单号 RPC
  if (sidebarMode.value === 'single') {
    if (store.historyAccountId && store.accounts.some((a) => a.id === store.historyAccountId)) {
      selectedAccountId.value = store.historyAccountId
    } else if (store.accounts.length > 0) {
      const valid = store.accounts.find((a) => a.status === '可用')
      selectedAccountId.value = (valid || store.accounts[0]).id
    }
  }
  if (store.historyResolveUsername.trim()) {
    void consumeResolveUsername()
  }
})

onBeforeUnmount(() => {
  isUnmounted = true
  window.removeEventListener('keydown', onInboxKeydown)
  if (pollTimer) {
    clearInterval(pollTimer)
    pollTimer = null
  }
  if (highlightTimer) {
    clearTimeout(highlightTimer)
    highlightTimer = null
  }
})
</script>

<template>
  <div
    class="grid min-h-[580px] grid-cols-1 gap-3.5 lg:grid-cols-12"
    :class="
      store.isDefaultPassword && !store.defaultPasswordBannerDismissed
        ? 'lg:h-[calc(100dvh-132px)]'
        : 'lg:h-[calc(100dvh-80px)]'
    "
  >
    <!-- 左侧对话列表侧边栏（含单号会话 & 全号聚合收件箱） -->
    <DialogListSidebar
      ref="sidebarRef"
      v-model:selected-account-id="selectedAccountId"
      v-model:sidebar-mode="sidebarMode"
      :inbox-trigger-seq="inboxTriggerSeq"
      :dialogs="dialogs"
      :dialog-counts="dialogCounts"
      :active-dialog-id="activeDialog?.dialog_id ?? null"
      :dialog-notes-map="dialogNotesMap"
      :loading="loadingDialogs"
      :error="dialogError"
      @refresh="loadDialogs(true)"
      @select-dialog="openDialog"
      @select-inbox-item="openInboxItem"
      @dialog-resolved="onDialogResolved"
      @notes-updated="onNotesUpdated"
    />

    <!-- Right Column: Recessed Chat Window + Inline Images + Collapsible Search + Composer -->
    <section class="card flex min-h-[540px] flex-col overflow-hidden lg:col-span-8 lg:h-full">
      <!-- Clean Empty State -->
      <div
        v-if="!activeDialog"
        class="flex flex-1 flex-col items-center justify-center bg-[var(--chat-canvas)] p-8 text-center"
      >
        <div class="flex h-12 w-12 items-center justify-center rounded-[6px] bg-[var(--surface)] text-[var(--ink)]">
          <MessageSquare class="h-5 w-5" />
        </div>
        <h3 class="mt-4 text-[15px] font-semibold text-[var(--ink)]">选择一个对话开始阅读与回复</h3>
        <p class="mt-1.5 max-w-md text-xs leading-relaxed text-[var(--muted)]">
          支持按「私聊 / 群聊 / 频道 / 官方 777000」快速筛选，使用 <kbd class="mono rounded border border-[var(--line-subtle)] bg-[var(--surface)] px-1 py-0.5 text-[10.5px]">Alt+↑/↓</kbd> 快速切换上下条会话，以及剪贴板粘贴发图、AI 拟稿与 <kbd class="mono rounded border border-[var(--line-subtle)] bg-[var(--surface)] px-1 py-0.5 text-[10.5px]">/</kbd> 快捷话术。
        </p>
      </div>

      <template v-else>
        <!-- Crisp Compact Conversation Header -->
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-4 py-3">
          <div class="flex min-w-0 items-center gap-3">
            <div
              class="flex h-9 w-9 shrink-0 items-center justify-center rounded-[6px] text-[12px] font-bold"
              :class="dialogAvatarClass(activeDialog)"
            >
              <Shield v-if="activeDialog.is_official" class="h-4 w-4" />
              <Bookmark v-else-if="activeDialog.is_self" class="h-4 w-4" />
              <span v-else>{{ initialsOf(activeDialog.title) }}</span>
            </div>
            <div class="min-w-0">
              <div class="flex flex-wrap items-center gap-2">
                <h3 class="truncate text-[14.5px] font-bold tracking-[-0.015em] text-[var(--ink)]">
                  {{ activeDialog.title }}
                </h3>
                <span class="badge badge-gray">{{ dialogTypeLabel(activeDialog) }}</span>
                <span v-if="activeAccountLabel" class="badge badge-blue mono">
                  回信账号: {{ activeAccountLabel }}
                </span>
              </div>
              <div class="mt-0.5 flex flex-wrap items-center gap-1.5 text-[11.5px] text-[var(--muted)]">
                <button
                  v-if="activeDialog.username"
                  type="button"
                  class="mono cursor-pointer rounded px-1 py-0 transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                  title="点击复制 @用户名"
                  @click="copyHeaderMeta(`@${activeDialog.username}`, '用户名')"
                >
                  @{{ activeDialog.username }}
                </button>
                <span v-if="activeDialog.username">·</span>
                <button
                  type="button"
                  class="mono cursor-pointer rounded px-1 py-0 transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                  title="点击复制数字 ID"
                  @click="copyHeaderMeta(String(activeDialog.dialog_id), '对话 ID')"
                >
                  ID {{ activeDialog.dialog_id }}
                </button>
                <template v-if="activeDialog.phone">
                  <span>·</span>
                  <button
                    type="button"
                    class="mono cursor-pointer rounded px-1 py-0 transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                    title="点击复制手机号"
                    @click="copyHeaderMeta(activeDialog.phone, '手机号')"
                  >
                    {{ activeDialog.phone }}
                  </button>
                </template>
                <span class="tabular-nums">· {{ messages.length }} 条消息</span>
                <span
                  v-if="activeDialogNote?.follow_up_at"
                  class="inline-flex items-center gap-1 rounded-[4px] px-1.5 py-0.5 text-[10.5px] font-semibold tabular-nums"
                  :class="
                    isFollowUpOverdue(activeDialogNote.follow_up_at)
                      ? 'bg-rose-600 text-white'
                      : 'bg-violet-500/15 text-violet-700 dark:text-violet-300'
                  "
                >
                  <Clock class="h-2.5 w-2.5" />
                  {{
                    isFollowUpOverdue(activeDialogNote.follow_up_at)
                      ? `回访已到期 (${activeDialogNote.follow_up_at})`
                      : `回访 ${activeDialogNote.follow_up_at}`
                  }}
                </span>
              </div>
            </div>
          </div>

          <div class="flex shrink-0 flex-wrap items-center gap-1.5">
            <button
              class="btn btn-xs"
              :class="
                activeDialogNote?.assignee
                  ? '!bg-[#dcf2e7] !text-[#0a6b48] dark:!bg-emerald-500/20 dark:!text-emerald-200'
                  : ''
              "
              :disabled="isCrmNoteBusy"
              :title="
                activeDialogNote?.assignee
                  ? `当前跟进客服：${activeDialogNote.assignee}（点击切换认领）`
                  : '认领此对话，提示其他客服正在跟进（发送回复时也会自动认领）'
              "
              @click="toggleClaimDialog"
            >
              <UserCheck class="h-3 w-3" />
              {{ activeDialogNote?.assignee ? `跟进:${activeDialogNote.assignee}` : '认领' }}
            </button>
            <AppSelect
              v-if="inboxAgents.length > 1"
              :model-value="activeAssigneeOptionValue"
              :options="handoffAgentOptions"
              placeholder="转派…"
              size="xs"
              fit
              align="right"
              :menu-min-width="156"
              :disabled="isCrmNoteBusy"
              title="将当前对话转派给其他团队客服跟进"
              @update:model-value="assignDialogToAgent"
            />
            <button
              class="btn btn-xs"
              :class="aiSummary ? '!bg-violet-100 !text-violet-700 dark:!bg-violet-500/20 dark:!text-violet-200' : ''"
              :disabled="summarizingDialog || loadingMessages || messages.length === 0"
              title="使用大模型提炼本段聊天核心摘要、客户意向等级与建议下一步动作（支持一键写入 CRM）"
              @click="runAiSummary"
            >
              <Sparkles class="h-3 w-3 text-violet-500" :class="{ 'animate-spin': summarizingDialog }" />
              {{ summarizingDialog ? '提炼中…' : 'AI 摘要' }}
            </button>
            <button
              class="btn btn-xs"
              :class="showCrmBar || activeDialogNote?.note ? '!bg-[var(--accent-soft)] !text-[var(--accent)]' : ''"
              title="展开客户备注与线索快捷建档/拉黑工具条"
              @click="showCrmBar = !showCrmBar"
            >
              <Database class="h-3 w-3" />
              CRM
            </button>
            <button
              class="btn btn-xs"
              :class="livePoll ? '!bg-[#dcf2e7] !text-[#0a6b48] dark:!bg-emerald-500/20 dark:!text-emerald-200' : ''"
              title="开启后每 6 秒自动增量拉取新消息"
              @click="livePoll = !livePoll"
            >
              <Radio class="h-3 w-3" :class="{ 'animate-pulse': livePoll }" />
              {{ livePoll ? '实时' : '手动' }}
            </button>
            <button
              class="btn btn-xs"
              :class="
                showFilterBar || hasActiveMsgFilter
                  ? '!bg-[var(--accent)] !text-[var(--accent-ink)]'
                  : ''
              "
              @click="showFilterBar = !showFilterBar"
            >
              <Filter class="h-3 w-3" />
              搜索 / 筛选
            </button>
            <button class="btn btn-xs" :disabled="loadingMessages" title="刷新消息" @click="loadMessages(true)">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingMessages }" />
              刷新
            </button>
            <button class="btn btn-xs" :disabled="exportingMessages" title="导出 TXT 聊天记录" @click="exportCurrent('txt')">
              <Download class="h-3 w-3" />
              TXT
            </button>
            <button class="btn btn-xs" :disabled="exportingMessages" title="导出 JSON 聊天记录" @click="exportCurrent('json')">
              <Download class="h-3 w-3" />
              JSON
            </button>
          </div>
        </div>

        <!-- 私聊客户 CRM 档案直显条 + AI 摘要卡片 + 协同备注与定时回访栏 -->
        <DialogCrmPanel
          :account-id="selectedAccountId"
          :dialog="activeDialog"
          :dialog-note="activeDialogNote"
          :active-lead="activeLead"
          :blacklisted="activeLeadBlacklisted"
          :loading-active-lead="loadingActiveLead"
          :is-private-customer="isPrivateCustomerDialog"
          :show-crm-bar="showCrmBar"
          :ai-summary="aiSummary"
          :external-note-saving="crmSaving"
          @note-saved="onCrmNoteSaved"
          @note-cleared="onCrmNoteCleared"
          @note-saving="(v) => (crmPanelSaving = v)"
          @lead-updated="activeLead = $event"
          @blacklisted-changed="activeLeadBlacklisted = $event"
          @open-in-crm="openActiveLeadInCrm"
          @reload-lead="loadActiveLead"
          @dismiss-ai-summary="aiSummary = null"
        />

        <!-- Collapsible Search & Time Range Filter Drawer -->
        <div
          v-if="showFilterBar || hasActiveMsgFilter"
          class="space-y-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-2.5"
        >
          <div class="flex flex-wrap items-center gap-2">
            <div class="relative min-w-[200px] flex-1">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                v-model="msgQuery"
                class="input !bg-[var(--surface)] !py-1.5 !pl-8 !pr-7 !text-xs"
                placeholder="搜索该对话服务端历史关键词（回车查询）…"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); loadMessages(true) } }"
              />
              <button
                v-if="msgQuery"
                type="button"
                class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
                title="清除搜索词"
                @click="msgQuery = ''; loadMessages(true)"
              >
                <X class="h-3.5 w-3.5" />
              </button>
            </div>
            <div class="flex items-center gap-1 rounded-[6px] bg-[var(--surface)] p-0.5">
              <button
                v-for="opt in [
                  { k: 'all', l: '全部' },
                  { k: '24h', l: '24小时' },
                  { k: '7d', l: '7天' },
                  { k: '30d', l: '30天' },
                  { k: 'custom', l: '自定义' },
                ]"
                :key="opt.k"
                type="button"
                class="cursor-pointer rounded-[4px] px-2 py-1 text-[11.5px] font-medium transition-colors"
                :class="
                  timePreset === opt.k
                    ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                    : 'text-[var(--muted)] hover:text-[var(--ink)]'
                "
                @click="timePreset = opt.k as TimePreset"
              >
                {{ opt.l }}
              </button>
            </div>
            <button class="btn btn-primary btn-xs" :disabled="loadingMessages" @click="loadMessages(true)">
              查询
            </button>
            <button v-if="hasActiveMsgFilter" class="btn btn-ghost btn-xs" @click="resetMessageFilters">
              重置
            </button>
          </div>

          <div v-if="timePreset === 'custom'" class="flex flex-wrap items-center gap-2 text-xs">
            <span class="text-[var(--muted)]">时间范围</span>
            <input v-model="customFrom" type="datetime-local" class="input !w-auto !bg-[var(--surface)] !py-1 !text-xs" />
            <span class="text-[var(--muted)]">至</span>
            <input v-model="customTo" type="datetime-local" class="input !w-auto !bg-[var(--surface)] !py-1 !text-xs" />
            <button class="btn btn-primary btn-xs" @click="loadMessages(true)">应用范围</button>
          </div>
        </div>

        <!-- 置顶消息快速定位条（类似 Telegram 原生顶部置顶栏，点击循环定位至置顶消息） -->
        <button
          v-if="activePinnedMsg"
          type="button"
          class="flex w-full cursor-pointer items-center justify-between gap-2.5 border-b border-[var(--line-subtle)] bg-[var(--surface)] px-4 py-2 text-left text-xs transition hover:bg-[var(--surface-hover)]"
          title="点击定位至置顶消息（多条置顶时依次循环切换）"
          @click="cycleAndJumpPinned"
        >
          <div class="flex min-w-0 items-center gap-2">
            <Pin class="h-3.5 w-3.5 shrink-0 text-amber-600" />
            <div class="min-w-0">
              <div class="flex items-center gap-1.5 text-[11px] font-semibold text-amber-700 dark:text-amber-400">
                <span>置顶消息</span>
                <span v-if="pinnedMessages.length > 1" class="tabular-nums opacity-80">
                  {{ (activePinnedIdx % pinnedMessages.length) + 1 }} / {{ pinnedMessages.length }}
                </span>
              </div>
              <div class="truncate text-xs text-[var(--ink-secondary)]">
                {{ activePinnedMsg.text || activePinnedMsg.media_label || `消息 #${activePinnedMsg.id}` }}
              </div>
            </div>
          </div>
          <span class="shrink-0 text-[11px] text-[var(--muted)]">点击定位</span>
        </button>

        <!-- Recessed Chat Canvas with Date Dividers, Grouped Avatars, Real Images & Floating Jump-to-Latest -->
        <div class="relative flex-1 overflow-hidden">
          <div
            ref="scrollBox"
            class="h-full overflow-y-auto bg-[var(--chat-canvas)] px-4 py-4 sm:px-6"
            @scroll="onChatScroll"
          >
          <div v-if="hasMore && !loadingMessages" class="mb-4 flex justify-center">
            <button
              class="btn btn-xs !bg-[var(--surface)]"
              :disabled="loadingOlder"
              @click="loadMessages(false)"
            >
              <ChevronUp class="h-3.5 w-3.5" />
              {{ loadingOlder ? '加载更早消息中…' : '加载更早的历史消息' }}
            </button>
          </div>

          <div v-if="loadingMessages" class="space-y-3 py-4">
            <div class="flex items-end gap-2.5">
              <div class="h-7 w-7 animate-pulse rounded-[6px] bg-[var(--surface)]"></div>
              <div class="h-16 w-64 animate-pulse rounded-[6px] bg-[var(--surface)]"></div>
            </div>
            <div class="flex justify-end">
              <div class="h-14 w-56 animate-pulse rounded-[6px] bg-[var(--surface)]"></div>
            </div>
            <div class="flex items-end gap-2.5">
              <div class="h-7 w-7 animate-pulse rounded-[6px] bg-[var(--surface)]"></div>
              <div class="h-28 w-72 animate-pulse rounded-[6px] bg-[var(--surface)]"></div>
            </div>
          </div>

          <div
            v-else-if="messageError"
            class="mx-auto max-w-md rounded-[6px] bg-[#fae2e4] p-4 text-center text-xs text-[#b4222f] dark:bg-rose-500/15 dark:text-rose-200"
          >
            {{ messageError }}
          </div>

          <div
            v-else-if="messages.length === 0"
            class="flex flex-col items-center justify-center gap-2 py-16 text-center text-xs text-[var(--muted)]"
          >
            <span>当前筛选条件下没有消息记录</span>
            <button v-if="hasActiveMsgFilter" type="button" class="btn btn-xs" @click="resetMessageFilters">
              重置筛选
            </button>
          </div>

          <div v-else class="mx-auto max-w-4xl">
            <template v-for="entry in groupedMessages" :key="entry.msg.id">
              <!-- Centered Date Divider -->
              <div v-if="entry.dateDivider" class="my-4 flex justify-center">
                <span class="rounded-[4px] bg-[var(--surface)] px-2.5 py-0.5 text-[11px] font-medium text-[var(--muted)]">
                  {{ entry.dateDivider }}
                </span>
              </div>

              <!-- Message Row -->
              <div
                :id="`chat-msg-${entry.msg.id}`"
                class="group flex items-end gap-2 rounded-[6px] transition-all"
                :class="[
                  entry.msg.outgoing ? 'justify-end' : 'justify-start',
                  entry.isFirstInGroup ? 'mt-3' : 'mt-1',
                  highlightedMsgId === entry.msg.id ? 'ring-2 ring-[var(--accent)] ring-offset-2 ring-offset-[var(--chat-canvas)]' : '',
                ]"
              >
                <!-- Incoming Sender Monogram Avatar (only on first message in turn, spacer otherwise) -->
                <template v-if="!entry.msg.outgoing">
                  <div
                    v-if="entry.showSender"
                    class="mb-0.5 flex h-7 w-7 shrink-0 items-center justify-center rounded-[5px] text-[10.5px] font-bold"
                    :class="
                      entry.msg.sender_id === 777000
                        ? 'bg-[#0b0c0e] text-white dark:bg-[#2a3142]'
                        : avatarTone(entry.msg.sender_id || entry.msg.id)
                    "
                    :title="entry.msg.sender_name"
                  >
                    {{ initialsOf(entry.msg.sender_name) }}
                  </div>
                  <div v-else class="w-7 shrink-0"></div>
                </template>

                <!-- Hover Actions (Left of outgoing bubble) -->
                <div
                  v-if="entry.msg.outgoing"
                  class="mb-1 flex shrink-0 items-center gap-0.5 opacity-0 transition-opacity group-hover:opacity-100"
                >
                  <button
                    v-if="entry.msg.text && translateEnabled"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)] disabled:opacity-45"
                    :disabled="translatingMsgIds.has(entry.msg.id) || deletingMsgId === entry.msg.id"
                    title="翻译该条消息"
                    @click="translateMessage(entry.msg)"
                  >
                    <Languages
                      class="h-3 w-3"
                      :class="translatingMsgIds.has(entry.msg.id) ? 'animate-pulse text-[var(--accent)]' : ''"
                    />
                  </button>
                  <button
                    v-if="entry.msg.text"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]"
                    title="复制文字"
                    @click="copyText(entry.msg.text)"
                  >
                    <Copy class="h-3 w-3" />
                  </button>
                  <button
                    v-if="entry.msg.text && activeDialog.can_send"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)] disabled:opacity-45"
                    :disabled="deletingMsgId === entry.msg.id"
                    title="编辑已发消息"
                    @click="openEditOwnMessage(entry.msg)"
                  >
                    <Pencil class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)] disabled:opacity-45"
                    :disabled="deletingMsgId === entry.msg.id"
                    title="发送 Emoji 表态"
                    @click="reactPickerMsgId = reactPickerMsgId === entry.msg.id ? null : entry.msg.id"
                  >
                    <SmilePlus class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)] disabled:opacity-45"
                    :disabled="pinningMsgIds.has(entry.msg.id) || deletingMsgId === entry.msg.id"
                    :title="entry.msg.pinned ? '取消置顶消息' : '静默置顶消息'"
                    @click="togglePinMessage(entry.msg)"
                  >
                    <PinOff v-if="entry.msg.pinned" class="h-3 w-3 text-amber-600 dark:text-amber-400" />
                    <Pin v-else class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)] disabled:opacity-45"
                    :disabled="deletingMsgId === entry.msg.id"
                    title="转发至其他对话"
                    @click="forwardingMsg = entry.msg"
                  >
                    <Forward class="h-3 w-3" />
                  </button>
                  <button
                    v-if="activeDialog.can_send"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)] disabled:opacity-45"
                    :disabled="deletingMsgId === entry.msg.id"
                    title="引用回复"
                    @click="replyTarget = entry.msg"
                  >
                    <CornerUpLeft class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-rose-500 hover:bg-rose-50 hover:text-rose-700 disabled:opacity-45 dark:text-rose-400 dark:hover:bg-rose-500/15 dark:hover:text-rose-300"
                    :disabled="deletingMsgId !== null"
                    title="撤回 / 删除此消息"
                    @click="deleteOwnMessage(entry.msg)"
                  >
                    <Trash2 class="h-3 w-3" />
                  </button>
                </div>

                <!-- Message Bubble -->
                <div
                  class="max-w-[78%] overflow-hidden rounded-[6px]"
                  :class="
                    entry.msg.outgoing
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'bg-[var(--chat-bubble-in)] text-[var(--ink)]'
                  "
                >
                  <!-- Sender Name Line (incoming group/channel/contact header) -->
                  <div
                    v-if="entry.showSender"
                    class="flex items-center gap-1.5 px-3.5 pt-2.5 text-[11.5px]"
                  >
                    <span class="font-semibold text-[var(--ink)]">{{ entry.msg.sender_name }}</span>
                    <span v-if="entry.msg.sender_username" class="mono text-[11px] text-[var(--muted)]">
                      @{{ entry.msg.sender_username }}
                    </span>
                  </div>

                  <!-- Forwarded Header -->
                  <div
                    v-if="entry.msg.forwarded_from"
                    class="px-3.5 pt-2 text-[11px] font-medium"
                    :class="entry.msg.outgoing ? 'text-[var(--accent-ink)]/80' : 'text-[var(--accent)]'"
                  >
                    转发自 {{ entry.msg.forwarded_from }}
                  </div>

                  <!-- Quoted Reply Snippet (clickable jump-to-original) -->
                  <button
                    v-if="entry.msg.reply_to_id"
                    type="button"
                    class="mx-3 mt-2 block w-[calc(100%-24px)] cursor-pointer border-l-2 pl-2 text-left text-[11.5px] hover:opacity-80"
                    :class="
                      entry.msg.outgoing
                        ? 'border-[var(--accent-ink)]/50 text-[var(--accent-ink)]/85'
                        : 'border-[var(--accent)] text-[var(--muted)]'
                    "
                    title="点击定位原消息"
                    @click="jumpToMessage(entry.msg.reply_to_id)"
                  >
                    {{ findMessageSnippet(entry.msg.reply_to_id) }}
                  </button>

                  <!-- REAL INLINE IMAGE / STATIC STICKER -->
                  <div
                    v-if="entry.msg.has_image_preview"
                    class="p-1.5"
                    :class="{ 'pt-2': entry.showSender || entry.msg.reply_to_id }"
                  >
                    <div
                      v-if="!imageError[entry.msg.id]"
                      class="group/img relative overflow-hidden rounded-[4px]"
                      :class="
                        entry.msg.media_type === 'sticker'
                          ? 'bg-transparent'
                          : 'min-h-[120px] min-w-[180px] bg-black/5 dark:bg-white/5'
                      "
                    >
                      <div
                        v-if="!imageLoaded[entry.msg.id]"
                        class="flex h-40 w-60 animate-pulse items-center justify-center text-[11.5px] opacity-60"
                      >
                        加载图片中…
                      </div>
                      <img
                        :src="mediaUrl(entry.msg)"
                        :alt="entry.msg.media_label"
                        loading="lazy"
                        class="block cursor-zoom-in transition-opacity duration-200"
                        :class="[
                          entry.msg.media_type === 'sticker'
                            ? 'max-h-[168px] max-w-[168px] object-contain'
                            : 'max-h-[340px] max-w-[380px] w-full object-cover',
                          imageLoaded[entry.msg.id] ? 'opacity-100' : 'h-0 opacity-0',
                        ]"
                        @load="imageLoaded[entry.msg.id] = true"
                        @error="imageError[entry.msg.id] = true"
                        @click="openLightbox(entry.msg)"
                      />
                      <button
                        v-if="imageLoaded[entry.msg.id]"
                        type="button"
                        class="absolute right-2 top-2 inline-flex h-7 w-7 items-center justify-center rounded-[4px] bg-black/60 text-white opacity-0 transition group-hover/img:opacity-100"
                        title="点击查看大图"
                        @click="openLightbox(entry.msg)"
                      >
                        <ZoomIn class="h-3.5 w-3.5" />
                      </button>
                    </div>

                    <!-- Graceful retry fallback if media download timed out -->
                    <div
                      v-else
                      class="flex items-center justify-between gap-3 rounded-[4px] px-3 py-2 text-xs"
                      :class="entry.msg.outgoing ? 'bg-white/15 text-[var(--accent-ink)] dark:bg-black/15' : 'bg-[var(--surface-alt)] text-[var(--muted)]'"
                    >
                      <span>{{ entry.msg.media_label }}（加载失败）</span>
                      <button
                        type="button"
                        class="underline font-medium"
                        @click="retryImage(entry.msg.id)"
                      >
                        重试
                      </button>
                    </div>
                  </div>

                  <!-- INLINE VIDEO PLAYER -->
                  <div
                    v-else-if="entry.msg.has_video_preview"
                    class="p-1.5"
                    :class="{ 'pt-2': entry.showSender || entry.msg.reply_to_id }"
                  >
                    <video
                      :src="mediaUrl(entry.msg)"
                      controls
                      playsinline
                      preload="none"
                      class="max-h-[300px] max-w-[360px] rounded-[4px] bg-black"
                    ></video>
                  </div>

                  <!-- INLINE AUDIO / VOICE PLAYER -->
                  <div
                    v-else-if="entry.msg.has_audio_preview"
                    class="px-3 pt-2.5"
                  >
                    <audio
                      :src="mediaUrl(entry.msg)"
                      controls
                      preload="none"
                      class="h-9 max-w-[300px]"
                    ></audio>
                  </div>

                  <!-- Non-image Downloadable Attachment Card (document) -->
                  <div
                    v-else-if="entry.msg.has_downloadable_media && entry.msg.media_label"
                    class="px-3 pt-2.5"
                  >
                    <button
                      type="button"
                      :disabled="downloadingMsgId === entry.msg.id"
                      class="flex w-full cursor-pointer items-center justify-between gap-3 rounded-[4px] px-2.5 py-2 text-left text-xs transition disabled:cursor-wait disabled:opacity-60"
                      :class="
                        entry.msg.outgoing
                          ? 'bg-white/15 text-[var(--accent-ink)] hover:bg-white/25 dark:bg-black/15 dark:hover:bg-black/25'
                          : 'bg-[var(--surface-alt)] text-[var(--ink)] hover:bg-[var(--surface-hover)]'
                      "
                      @click="downloadAttachment(entry.msg)"
                    >
                      <span class="flex min-w-0 items-center gap-2">
                        <FileText class="h-4 w-4 shrink-0 opacity-75" />
                        <span class="truncate font-medium">
                          {{ downloadingMsgId === entry.msg.id ? '下载中…' : entry.msg.media_label }}
                        </span>
                      </span>
                      <Download class="h-3.5 w-3.5 shrink-0 opacity-80" />
                    </button>
                  </div>

                  <!-- Other non-downloadable media tags (poll / contact / geo / webpage) -->
                  <div
                    v-else-if="entry.msg.media_label"
                    class="px-3.5 pt-2"
                  >
                    <span
                      class="inline-block rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium"
                      :class="
                        entry.msg.outgoing
                          ? 'bg-white/15 text-[var(--accent-ink)] dark:bg-black/15'
                          : 'bg-[var(--surface-alt)] text-[var(--ink)]'
                      "
                    >
                      {{ entry.msg.media_label }}
                    </span>
                  </div>

                  <!-- Message Body + 777000 OTP Quick-Copy + Compact Bottom-Right Timestamp -->
                  <div class="px-3.5 pb-2 pt-1.5">
                    <div
                      v-if="extractOtpCode(entry.msg)"
                      class="mb-2 flex items-center justify-between gap-2 rounded-[5px] bg-[var(--ink-field)] px-3 py-1.5 text-xs text-[var(--ink-field-text)]"
                    >
                      <span class="flex items-center gap-1.5 font-semibold">
                        <KeyRound class="h-3.5 w-3.5" />
                        验证码 <span class="mono text-[14px] tracking-widest">{{ extractOtpCode(entry.msg) }}</span>
                      </span>
                      <button
                        type="button"
                        class="rounded-[4px] bg-white/15 px-2 py-0.5 text-[11px] font-medium hover:bg-white/25 dark:bg-black/10 dark:hover:bg-black/20"
                        @click="copyText(extractOtpCode(entry.msg)!)"
                      >
                        一键复制
                      </button>
                    </div>
                    <div
                      v-if="entry.msg.text"
                      class="whitespace-pre-wrap break-words text-[13.5px] leading-[1.55] select-text"
                    >
                      {{ entry.msg.text }}
                    </div>
                    <div
                      v-if="translatedMap[entry.msg.id]"
                      class="mt-1.5 rounded-[4px] border-l-2 px-2.5 py-1.5 text-[12.5px] leading-relaxed whitespace-pre-wrap break-words"
                      :class="
                        entry.msg.outgoing
                          ? 'border-[var(--accent-ink)]/50 bg-white/15 text-[var(--accent-ink)] dark:bg-black/15'
                          : 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--ink)]'
                      "
                    >
                      <div class="mb-0.5 flex items-center justify-between text-[10px] opacity-75">
                        <span>译文</span>
                        <button
                          type="button"
                          class="hover:underline"
                          @click="
                            () => {
                              const next = { ...translatedMap }
                              delete next[entry.msg.id]
                              translatedMap = next
                            }
                          "
                        >
                          收起
                        </button>
                      </div>
                      {{ translatedMap[entry.msg.id] }}
                    </div>
                    <div
                      class="mt-1 flex items-center justify-end gap-2 text-[10.5px]"
                      :class="entry.msg.outgoing ? 'text-[var(--accent-ink)]/75' : 'text-[var(--muted)]'"
                    >
                      <span
                        v-if="entry.msg.pinned"
                        class="inline-flex items-center gap-0.5 font-medium"
                        title="已置顶消息"
                      >
                        <Pin class="h-2.5 w-2.5" />
                        置顶
                      </span>
                      <span v-if="entry.msg.views" class="tabular-nums">{{ entry.msg.views }} 浏览</span>
                      <span v-if="entry.msg.edited">已编辑</span>
                      <span class="tabular-nums" :title="`${entry.msg.date} · #${entry.msg.id}`">
                        {{ msgClock(entry.msg.date) }}
                      </span>
                    </div>
                    <!-- 快速表态选择条（点击表情图标展开） -->
                    <div
                      v-if="reactPickerMsgId === entry.msg.id"
                      class="mt-1.5 flex flex-wrap items-center gap-1 rounded-[5px] px-1.5 py-1"
                      :class="entry.msg.outgoing ? 'bg-white/15 dark:bg-black/15' : 'bg-[var(--surface-alt)]'"
                    >
                      <button
                        v-for="em in QUICK_REACTIONS"
                        :key="em"
                        type="button"
                        class="rounded px-1.5 py-0.5 text-[13px] transition hover:scale-110 disabled:opacity-45"
                        :disabled="reactingMsgIds.has(entry.msg.id) || deletingMsgId === entry.msg.id"
                        :class="
                          entry.msg.reactions?.some((r) => r.emoji === em && r.chosen)
                            ? entry.msg.outgoing
                              ? 'bg-white/30 ring-1 ring-white/50 dark:bg-black/25 dark:ring-black/30'
                              : 'bg-[var(--accent-soft)] ring-1 ring-[var(--accent)]/40'
                            : entry.msg.outgoing
                              ? 'hover:bg-white/20 dark:hover:bg-black/20'
                              : 'hover:bg-[var(--surface-hover)]'
                        "
                        @click="reactToMessage(entry.msg, em)"
                      >
                        {{ em }}
                      </button>
                    </div>
                    <!-- 已有表态胶囊（点击直接切换自己的表态） -->
                    <div
                      v-if="entry.msg.reactions && entry.msg.reactions.length > 0"
                      class="mt-1.5 flex flex-wrap items-center gap-1"
                    >
                      <button
                        v-for="r in entry.msg.reactions"
                        :key="r.emoji"
                        type="button"
                        class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] tabular-nums transition disabled:opacity-45"
                        :disabled="reactingMsgIds.has(entry.msg.id) || deletingMsgId === entry.msg.id"
                        :class="
                          entry.msg.outgoing
                            ? r.chosen
                              ? 'bg-white text-emerald-700 font-semibold dark:bg-emerald-950/85 dark:text-emerald-200 dark:ring-1 dark:ring-emerald-400/50'
                              : 'bg-white/20 text-[var(--accent-ink)] hover:bg-white/30 dark:bg-black/15 dark:hover:bg-black/25'
                            : r.chosen
                              ? 'bg-[var(--accent-soft)] text-[var(--accent)] ring-1 ring-[var(--accent)]/40 font-semibold'
                              : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
                        "
                        :title="r.chosen ? '点击取消该表态' : '点击 +1 表态'"
                        @click="reactToMessage(entry.msg, r.emoji)"
                      >
                        <span>{{ r.emoji }}</span>
                        <span>{{ r.count }}</span>
                      </button>
                    </div>
                  </div>
                </div>

                <!-- Hover Actions (Right of incoming bubble) -->
                <div
                  v-if="!entry.msg.outgoing"
                  class="mb-1 flex shrink-0 items-center gap-0.5 opacity-0 transition-opacity group-hover:opacity-100"
                >
                  <button
                    v-if="activeDialog.can_send"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]"
                    title="引用回复"
                    @click="replyTarget = entry.msg"
                  >
                    <CornerUpLeft class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)]"
                    title="发送 Emoji 表态"
                    @click="reactPickerMsgId = reactPickerMsgId === entry.msg.id ? null : entry.msg.id"
                  >
                    <SmilePlus class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)] disabled:opacity-45"
                    :disabled="pinningMsgIds.has(entry.msg.id)"
                    :title="entry.msg.pinned ? '取消置顶消息' : '静默置顶消息'"
                    @click="togglePinMessage(entry.msg)"
                  >
                    <PinOff v-if="entry.msg.pinned" class="h-3 w-3 text-amber-600 dark:text-amber-400" />
                    <Pin v-else class="h-3 w-3" />
                  </button>
                  <button
                    v-if="entry.msg.text && translateEnabled"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)] disabled:opacity-45"
                    :disabled="translatingMsgIds.has(entry.msg.id)"
                    title="翻译该条消息"
                    @click="translateMessage(entry.msg)"
                  >
                    <Languages
                      class="h-3 w-3"
                      :class="translatingMsgIds.has(entry.msg.id) ? 'animate-pulse text-[var(--accent)]' : ''"
                    />
                  </button>
                  <button
                    v-if="entry.msg.text"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]"
                    title="复制文字"
                    @click="copyText(entry.msg.text)"
                  >
                    <Copy class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)]"
                    title="转发至其他对话"
                    @click="forwardingMsg = entry.msg"
                  >
                    <Forward class="h-3 w-3" />
                  </button>
                </div>
              </div>
            </template>
          </div>
          </div>

          <!-- 悬浮「回到底部 / 未读新消息」快捷跳转按钮 -->
          <button
            v-if="showJumpToBottom || unreadBelowCount > 0"
            type="button"
            class="absolute bottom-4 right-5 z-10 inline-flex cursor-pointer items-center gap-1.5 rounded-full border border-[var(--line-subtle)] bg-[var(--surface)] px-3 py-1.5 text-xs font-medium text-[var(--ink)] shadow-md transition hover:border-[var(--accent)] hover:text-[var(--accent)]"
            title="跳回最新消息"
            @click="scrollToBottom(true)"
          >
            <ArrowDown class="h-3.5 w-3.5" />
            <span v-if="unreadBelowCount > 0" class="tabular-nums text-[var(--accent)]">
              {{ unreadBelowCount }} 条新消息
            </span>
            <span v-else>回到底部</span>
          </button>
        </div>

        <!-- 底部回复与发图/文件输入栏 -->
        <ChatComposer
          :account-id="selectedAccountId"
          :dialog="activeDialog"
          :reply-target="replyTarget"
          :recent-messages="messages.slice(-8)"
          @clear-reply="replyTarget = null"
          @sent="onComposerSent"
        />
      </template>
    </section>

    <!-- 编辑自己已发消息弹窗 -->
    <div
      v-if="editingMsg"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!editingMsgBusy && (editingMsg = null)"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">编辑已发送消息 (#{{ editingMsg.id }})</h3>
        <textarea
          v-model="editingMsgText"
          rows="4"
          class="textarea text-xs"
          placeholder="输入修改后的消息文本…（Ctrl/⌘ + Enter 快速保存）"
          @keydown.ctrl.enter.prevent="(e) => { if (!e.isComposing && e.keyCode !== 229) submitEditOwnMessage() }"
          @keydown.meta.enter.prevent="(e) => { if (!e.isComposing && e.keyCode !== 229) submitEditOwnMessage() }"
        ></textarea>
        <div class="flex items-center justify-between text-[11px] tabular-nums">
          <span class="text-[var(--muted)]">Ctrl/⌘ + Enter 确认修改</span>
          <span
            :class="
              editingMsgText.trim().length > 4096
                ? 'font-semibold text-rose-600 dark:text-rose-400'
                : 'text-[var(--muted)]'
            "
          >
            {{ editingMsgText.trim().length }} / 4096
          </span>
        </div>
        <div class="flex justify-end gap-2">
          <button class="btn" :disabled="editingMsgBusy" @click="editingMsg = null">取消</button>
          <button
            class="btn btn-primary"
            :disabled="editingMsgBusy || !editingMsgText.trim() || editingMsgText.trim().length > 4096"
            @click="submitEditOwnMessage"
          >
            {{ editingMsgBusy ? '保存中…' : '确认修改' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 单条消息站内转发弹窗 -->
    <MessageForwardModal
      :open="Boolean(forwardingMsg)"
      :account-id="selectedAccountId"
      :account-label="activeAccountLabel || selectedAccountId"
      :from-dialog="activeDialog"
      :message="forwardingMsg"
      :cached-dialogs="loadedDialogsAccountId === selectedAccountId ? dialogs : []"
      @close="forwardingMsg = null"
    />

    <!-- 全屏图片灯箱预览 -->
    <MediaLightbox :item="lightbox" @close="lightbox = null" />
  </div>
</template>
