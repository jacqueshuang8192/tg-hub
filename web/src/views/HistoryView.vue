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
  CheckCheck,
  CheckCircle2,
  CheckSquare,
  ChevronDown,
  ChevronUp,
  Clock,
  Copy,
  CornerUpLeft,
  Database,
  Download,
  FileText,
  Filter,
  Flame,
  Forward,
  KeyRound,
  Languages,
  Link2,
  Megaphone,
  MessageSquare,
  Pencil,
  Pin,
  PinOff,
  Radio,
  RefreshCw,
  Search,
  Send,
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
  adjustQuizCorrectOnRemove,
  api,
  checkTelegramHtmlTagBalance,
  remapQuizCorrectOption,
  type BroadcastPollConfig,
  type ChatMessageItem,
  type CustomerCrossTouchpoints,
  type DialogMediaCounts,
  type DialogNoteRecord,
  type DialogSummary,
  type InboxAgentInfo,
  type InboxSummaryResult,
  type LeadPoolEntry,
  type LeadTimelineEvent,
  type PostCommentItem,
  type PostCommentsThread,
  type ScheduledMessageItem,
  type UnifiedInboxItem,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import EntityAvatar from '../components/EntityAvatar.vue'
import ChatComposer from '../components/history/ChatComposer.vue'
import DialogCrmPanel from '../components/history/DialogCrmPanel.vue'
import DialogListSidebar from '../components/history/DialogListSidebar.vue'
import MediaLightbox, { type LightboxPayload } from '../components/history/MediaLightbox.vue'
import MessageForwardModal from '../components/history/MessageForwardModal.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, store, toast } from '../stores/app'
import { resolveDialogAvatarKind } from '../utils/avatarAssets'
import {
  dialogTypeLabel,
  extractOtpCode as extractOtpFromMsg,
  formatDayDivider,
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

const sidebarRef = ref<{
  stepDialog: (delta: -1 | 1) => boolean
  stepNextUnread?: () => boolean
  remainingUnreadCount?: number
  syncInboxItemUnread?: (
    accountId: string,
    dialogId: number,
    unreadCount: number,
    lastMessageId?: number,
    pending?: boolean,
    recordGrace?: boolean,
  ) => void
  syncInboxItemArchived?: (accountId: string, dialogId: number, archived: boolean) => void
  syncInboxItemPreview?: (
    accountId: string,
    dialogId: number,
    preview: { lastMessageId?: number; text?: string; time?: string; ts?: number },
  ) => void
} | null>(null)
const remainingUnreadCount = computed(() => Number(sidebarRef.value?.remainingUnreadCount || 0))

function jumpToNextUnreadDialog() {
  if (!sidebarRef.value?.stepNextUnread?.()) {
    toast('当前筛选列表已无更多未读对话', 'info')
  }
}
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
const scheduledMessages = ref<ScheduledMessageItem[]>([])
const loadingScheduled = ref(false)
const showScheduledDrawer = ref(false)
const deletingScheduledId = ref<number | null>(null)
let scheduledLoadSeq = 0

async function loadScheduledMessages(silent = true) {
  if (!selectedAccountId.value || !activeDialog.value || !activeDialog.value.can_send) {
    scheduledMessages.value = []
    showScheduledDrawer.value = false
    return
  }
  const reqSeq = ++scheduledLoadSeq
  const reqAcc = selectedAccountId.value
  const reqDid = activeDialog.value.dialog_id
  loadingScheduled.value = true
  try {
    const res = await api.listScheduledMessages(reqAcc, reqDid, activeDialog.value.access_hash)
    if (
      !isUnmounted &&
      reqSeq === scheduledLoadSeq &&
      selectedAccountId.value === reqAcc &&
      activeDialog.value?.dialog_id === reqDid
    ) {
      scheduledMessages.value = res.messages || []
      if (scheduledMessages.value.length === 0) {
        showScheduledDrawer.value = false
      }
    }
  } catch (e: any) {
    if (!silent && !isUnmounted && reqSeq === scheduledLoadSeq) {
      toast(e?.message || '读取定时发送队列失败', 'error')
    }
  } finally {
    if (reqSeq === scheduledLoadSeq) {
      loadingScheduled.value = false
    }
  }
}

const sendingScheduledId = ref<number | null>(null)
const dialogActionMenuOpen = ref(false)
const dialogActionBusy = ref(false)

// 群组/频道直发 Telegram 原生投票弹窗
const showPollModal = ref(false)
const chatPollQuestion = ref('')
const chatPollOptions = ref<string[]>(['', ''])
const chatPollPublic = ref(false)
const chatPollMultiple = ref(false)
const chatPollQuiz = ref(false)
const chatPollCorrect = ref(0)
const chatPollSolution = ref('')
const sendingChatPoll = ref(false)
const votingPollMsgId = ref<number | null>(null)
const pollMultiDraft = ref<Record<number, string[]>>({})

function toggleMultiPollDraft(msgId: number, optionB64: string) {
  const cur = pollMultiDraft.value[msgId] ? [...pollMultiDraft.value[msgId]] : []
  const idx = cur.indexOf(optionB64)
  if (idx >= 0) cur.splice(idx, 1)
  else cur.push(optionB64)
  pollMultiDraft.value = { ...pollMultiDraft.value, [msgId]: cur }
}

async function submitPollVote(msg: ChatMessageItem, options: string[]) {
  if (!selectedAccountId.value || !activeDialog.value || votingPollMsgId.value !== null) return
  const dlg = activeDialog.value
  const reqAccId = selectedAccountId.value
  votingPollMsgId.value = msg.id
  try {
    const res = await api.votePollMessage(reqAccId, {
      dialog_id: dlg.dialog_id,
      access_hash: dlg.access_hash,
      msg_id: msg.id,
      options,
    })
    if (isUnmounted) return
    if (selectedAccountId.value === reqAccId && activeDialog.value?.dialog_id === dlg.dialog_id) {
      if (res.poll) {
        const liveMsg = messages.value.find((m) => m.id === msg.id) || msg
        liveMsg.poll = res.poll
      }
      const nextDraft = { ...pollMultiDraft.value }
      delete nextDraft[msg.id]
      pollMultiDraft.value = nextDraft
    }
    toast(options.length === 0 ? '已撤销投票' : '投票已提交', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '投票提交失败', 'error')
  } finally {
    if (votingPollMsgId.value === msg.id) votingPollMsgId.value = null
  }
}

function pollHasVoted(msg: ChatMessageItem): boolean {
  return Boolean(msg.poll?.options.some((o) => o.chosen))
}

function pollOptionPct(voters: number, total: number): number {
  if (!total || total <= 0) return 0
  return Math.min(100, Math.round((voters * 100) / total))
}
const moderatingMsgId = ref<number | null>(null)
const modMenuMsgId = ref<number | null>(null)

// 多选批量删除/转发消息 & 清空全部置顶
const multiSelectMsgs = ref(false)
const selectedMsgIds = ref<Set<number>>(new Set())
const batchForwardIds = ref<number[]>([])
const batchDeletingMsgs = ref(false)
const unpinningAll = ref(false)

function openBatchForwardModal() {
  const ids = Array.from(selectedMsgIds.value)
  if (ids.length === 0) return toast('请先勾选需要转发的消息', 'info')
  if (ids.length > 100) return toast('单次批量转发最多支持 100 条消息', 'error')
  forwardingMsg.value = null
  batchForwardIds.value = ids.sort((a, b) => a - b)
}

/** 生成当前群组/频道消息的 Telegram 帖子链接（支持公开 `@username` 与私有超级群 `t.me/c/...`）。 */
function buildMessagePostLink(msgId: number): string {
  const dlg = activeDialog.value
  if (!dlg || msgId <= 0) return ''
  if (dlg.dialog_type !== 'group' && dlg.dialog_type !== 'channel') return ''
  if (dlg.username) {
    return `https://t.me/${dlg.username.replace(/^@+/, '')}/${msgId}`
  }
  if (dlg.peer_kind === 'channel') {
    const s = String(dlg.dialog_id)
    if (s.startsWith('-100') && s.length > 4) {
      return `https://t.me/c/${s.slice(4)}/${msgId}`
    }
  }
  return ''
}

function handoffMessageToBroadcast(msgId: number) {
  const url = buildMessagePostLink(msgId)
  if (!url) return toast('当前对话不支持生成帖子链接', 'info')
  store.broadcastForwardDraftLink = url
  emit('navigate', 'broadcast')
}

function handoffMessageToEngage(msgId: number) {
  const url = buildMessagePostLink(msgId)
  if (!url) return toast('当前对话不支持生成帖子链接', 'info')
  store.warmupEngageDraftLink = url
  store.warmupOpenTab = 'engage'
  emit('navigate', 'warmup')
}

function toggleSelectMsg(id: number) {
  const next = new Set(selectedMsgIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedMsgIds.value = next
}

function toggleSelectAllLoadedMsgs() {
  if (selectedMsgIds.value.size === messages.value.length && messages.value.length > 0) {
    selectedMsgIds.value = new Set()
  } else {
    selectedMsgIds.value = new Set(messages.value.slice(-100).map((m) => m.id))
  }
}

async function runBatchDeleteSelectedMsgs() {
  if (!selectedAccountId.value || !activeDialog.value || batchDeletingMsgs.value) return
  const ids = Array.from(selectedMsgIds.value)
  if (ids.length === 0) return toast('请先勾选需要删除的消息', 'info')
  if (ids.length > 100) return toast('单次批量删除最多支持 100 条消息', 'error')
  const dlg = activeDialog.value
  const reqAccId = selectedAccountId.value
  batchDeletingMsgs.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${ids.length} 条聊天消息`,
      message: `确定从「${dlg.title}」一次性删除已选中的 ${ids.length} 条消息？删除后无法恢复。`,
      confirmText: `确认删除 (${ids.length})`,
      danger: true,
    })
    if (!ok || isUnmounted) return
    if (selectedAccountId.value !== reqAccId || activeDialog.value?.dialog_id !== dlg.dialog_id) return
    const res = await api.batchDeleteAccountMessages(reqAccId, {
      dialog_id: dlg.dialog_id,
      access_hash: dlg.access_hash,
      msg_ids: ids,
    })
    if (isUnmounted) return
    if (selectedAccountId.value === reqAccId && activeDialog.value?.dialog_id === dlg.dialog_id) {
      const removed = new Set(res.msg_ids || ids)
      messages.value = messages.value.filter((m) => !removed.has(m.id))
      selectedMsgIds.value = new Set()
      multiSelectMsgs.value = false
    }
    toast(`已一次性批量删除 ${res.deleted} 条消息`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除消息失败', 'error')
  } finally {
    batchDeletingMsgs.value = false
  }
}

async function runUnpinAllMessages() {
  dialogActionMenuOpen.value = false
  if (!selectedAccountId.value || !activeDialog.value || unpinningAll.value) return
  const dlg = activeDialog.value
  const reqAccId = selectedAccountId.value
  unpinningAll.value = true
  try {
    const ok = await askConfirm({
      title: '清空当前对话全部置顶',
      message: `确定取消「${dlg.title}」中的全部置顶消息？（群组内需管理员权限）`,
      confirmText: '确认清空置顶',
      danger: true,
    })
    if (!ok || isUnmounted) return
    if (selectedAccountId.value !== reqAccId || activeDialog.value?.dialog_id !== dlg.dialog_id) return
    await api.unpinAllAccountMessages(reqAccId, {
      dialog_id: dlg.dialog_id,
      access_hash: dlg.access_hash,
    })
    if (isUnmounted) return
    if (selectedAccountId.value === reqAccId && activeDialog.value?.dialog_id === dlg.dialog_id) {
      for (const m of messages.value) m.pinned = false
    }
    toast('已清空该对话全部置顶消息', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空全部置顶失败', 'error')
  } finally {
    unpinningAll.value = false
  }
}

async function moderateMessageSender(
  msg: ChatMessageItem,
  action: 'mute_24h' | 'mute_forever' | 'ban',
  alsoDeleteMsg = false,
) {
  modMenuMsgId.value = null
  if (!selectedAccountId.value || !activeDialog.value || moderatingMsgId.value !== null) return
  if (!msg.sender_id || msg.sender_id <= 0 || msg.sender_id === 777000) return
  const dlg = activeDialog.value
  const reqAccId = selectedAccountId.value
  const label =
    action === 'ban'
      ? alsoDeleteMsg
        ? '永久封禁踢出并删除该消息'
        : '永久封禁并踢出本群'
      : action === 'mute_forever'
        ? '永久禁言'
        : '禁言 24 小时'
  moderatingMsgId.value = msg.id
  try {
    const ok = await askConfirm({
      title: `超级群管理 · ${label}`,
      message: `确定在「${dlg.title}」对成员「${msg.sender_name}${msg.sender_username ? ` (@${msg.sender_username})` : ''}」执行「${label}」？（需要当前账号具备群主或管理员权限）`,
      confirmText: action === 'ban' ? '确认封禁' : '确认禁言',
      danger: action === 'ban' || action === 'mute_forever',
    })
    if (!ok || isUnmounted) return
    if (selectedAccountId.value !== reqAccId || activeDialog.value?.dialog_id !== dlg.dialog_id) return
    const res = await api.moderateGroupMember(reqAccId, dlg.dialog_id, {
      access_hash: dlg.access_hash,
      user_id: msg.sender_id,
      username: msg.sender_username || '',
      msg_id: msg.id,
      action,
    })
    let deletedNote = ''
    if (alsoDeleteMsg) {
      try {
        await api.deleteAccountMessage(reqAccId, msg.id, dlg.dialog_id, dlg.access_hash)
        if (
          !isUnmounted &&
          selectedAccountId.value === reqAccId &&
          activeDialog.value?.dialog_id === dlg.dialog_id
        ) {
          messages.value = messages.value.filter((m) => m.id !== msg.id)
        }
        deletedNote = '，并已删除该条广告消息'
      } catch {
        deletedNote = '（删消息失败，请确认具备删消息权限）'
      }
    }
    if (!isUnmounted) toast(`已执行：${res.label}${deletedNote}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '群管操作失败（请确认当前账号拥有管理员权限）', 'error')
  } finally {
    if (moderatingMsgId.value === msg.id) moderatingMsgId.value = null
  }
}

async function runGroupPermissionPreset(preset: 'lockdown' | 'text_only' | 'open') {
  dialogActionMenuOpen.value = false
  if (!selectedAccountId.value || !activeDialog.value || dialogActionBusy.value) return
  const dlg = activeDialog.value
  const reqAccId = selectedAccountId.value
  const labelMap: Record<typeof preset, string> = {
    lockdown: '全群禁言（防刷屏锁定）',
    text_only: '仅限纯文字（禁发媒体与外链）',
    open: '恢复全群自由发言',
  }
  dialogActionBusy.value = true
  try {
    const ok = await askConfirm({
      title: `群全员权限 · ${labelMap[preset]}`,
      message: `确定将群「${dlg.title}」的全员默认权限切换为「${labelMap[preset]}」？（需要当前账号为群主或管理员）`,
      confirmText: '确认切换',
      danger: preset === 'lockdown',
    })
    if (!ok) return
    const res = await api.setGroupPermissions(reqAccId, dlg.dialog_id, {
      access_hash: dlg.access_hash,
      preset,
    })
    toast(`已执行：${res.label}`, 'success')
  } catch (e: any) {
    toast(e?.message || '修改群全员权限失败（请确认管理员权限）', 'error')
  } finally {
    dialogActionBusy.value = false
  }
}

function openChatPollModal() {
  chatPollQuestion.value = ''
  chatPollOptions.value = ['', '']
  chatPollPublic.value = false
  chatPollMultiple.value = false
  chatPollQuiz.value = false
  chatPollCorrect.value = 0
  chatPollSolution.value = ''
  showPollModal.value = true
}

function addChatPollOption() {
  if (chatPollOptions.value.length < 10) chatPollOptions.value.push('')
}

function removeChatPollOption(idx: number) {
  if (chatPollOptions.value.length <= 2) return
  chatPollOptions.value.splice(idx, 1)
  chatPollCorrect.value = adjustQuizCorrectOnRemove(
    chatPollCorrect.value,
    idx,
    chatPollOptions.value.length,
  )
}

watch(chatPollQuiz, (q) => {
  if (q) chatPollMultiple.value = false
})

async function submitChatPoll() {
  if (!selectedAccountId.value || !activeDialog.value || sendingChatPoll.value) return
  const q = chatPollQuestion.value.trim()
  if (!q) return toast('请填写投票问题标题', 'error')
  if (q.length > 255) return toast('投票问题长度不能超过 255 个 UTF-16 字符单位', 'error')
  const { options: cleanOpts, correctIndex } = remapQuizCorrectOption(
    chatPollOptions.value,
    chatPollCorrect.value,
  )
  if (cleanOpts.length < 2) return toast('请至少填写 2 个非空选项', 'error')
  if (cleanOpts.length > 10) return toast('Telegram 原生投票最多支持 10 个选项', 'error')
  if (cleanOpts.some((o) => o.length > 100)) {
    return toast('单个投票选项不能超过 100 个 UTF-16 字符单位', 'error')
  }
  if (new Set(cleanOpts.map((o) => o.toLowerCase())).size !== cleanOpts.length) {
    return toast('投票选项不能重复', 'error')
  }
  if (chatPollQuiz.value) {
    if (correctIndex === null) return toast('知识问答模式请选择一个非空的正确答案选项', 'error')
    if (chatPollSolution.value.trim().length > 200) {
      return toast('知识问答解析说明不能超过 200 个 UTF-16 字符单位', 'error')
    }
  }
  const reqAcc = selectedAccountId.value
  const dlg = activeDialog.value
  sendingChatPoll.value = true
  try {
    const poll: BroadcastPollConfig = {
      question: q,
      options: cleanOpts,
      public_voters: dlg.dialog_type === 'channel' ? false : chatPollPublic.value,
      multiple_choice: chatPollQuiz.value ? false : chatPollMultiple.value,
      quiz: chatPollQuiz.value,
      correct_option: chatPollQuiz.value ? correctIndex : null,
      solution: chatPollQuiz.value ? chatPollSolution.value.trim() : '',
    }
    await api.sendChatPoll(reqAcc, {
      dialog_id: dlg.dialog_id,
      access_hash: dlg.access_hash,
      poll,
      is_broadcast: dlg.dialog_type === 'channel',
      dialog_title: dlg.title,
    })
    showPollModal.value = false
    toast('已发送 Telegram 原生投票', 'success')
    if (selectedAccountId.value === reqAcc && activeDialog.value?.dialog_id === dlg.dialog_id) {
      void loadMessages(true)
    }
  } catch (e: any) {
    toast(e?.message || '发送原生投票失败', 'error')
  } finally {
    sendingChatPoll.value = false
  }
}

async function runDialogNativeAction(
  action:
    | 'archive'
    | 'unarchive'
    | 'mute'
    | 'unmute'
    | 'pin'
    | 'unpin'
    | 'mark_unread'
    | 'mark_read'
    | 'clear_mentions_reactions'
    | 'block'
    | 'unblock'
    | 'ttl_off'
    | 'ttl_1d'
    | 'ttl_7d'
    | 'ttl_30d',
) {
  if (!selectedAccountId.value || !activeDialog.value || dialogActionBusy.value) return
  dialogActionMenuOpen.value = false
  const dlg = activeDialog.value
  const reqAcc = selectedAccountId.value
  dialogActionBusy.value = true
  try {
    if (action === 'block') {
      const ok = await askConfirm({
        title: 'Telegram 原生拉黑用户',
        message: `确定在 Telegram 原生层拉黑「${dlg.title}」？拉黑后对方将无法再向本账号发送消息或看到在线状态（可随时在此菜单解除拉黑）。`,
        confirmText: '确认原生拉黑',
        danger: true,
      })
      if (!ok) return
    }
    const latestMsgId =
      action === 'mark_read'
        ? messages.value.reduce((mx, m) => (m.id > mx ? m.id : mx), dlg.last_message_id || 0)
        : undefined
    const prevUnread = dlg.unread_count || 0
    if (action === 'mark_read') {
      sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, 0, latestMsgId, true)
    } else if (action === 'mark_unread') {
      sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, Math.max(1, prevUnread || 1), undefined, true)
    }
    const res = await api.performDialogAction(reqAcc, {
      dialog_id: dlg.dialog_id,
      access_hash: dlg.access_hash,
      action,
      dialog_title: dlg.title,
      max_id: latestMsgId && latestMsgId > 0 ? latestMsgId : undefined,
    })
    if (isUnmounted) return
    if (selectedAccountId.value === reqAcc) {
      if (activeDialog.value?.dialog_id === dlg.dialog_id) {
        if (action === 'archive') activeDialog.value.archived = true
        else if (action === 'unarchive') activeDialog.value.archived = false
        else if (action === 'pin') activeDialog.value.pinned = true
        else if (action === 'unpin') activeDialog.value.pinned = false
        else if (action === 'mark_unread') {
          activeDialog.value.unread_count = Math.max(1, activeDialog.value.unread_count || 0)
        } else if (action === 'mark_read') activeDialog.value.unread_count = 0
      }
      const inList = dialogs.value.find((d) => d.dialog_id === dlg.dialog_id)
      if (inList) {
        if (action === 'archive') inList.archived = true
        else if (action === 'unarchive') inList.archived = false
        else if (action === 'pin') inList.pinned = true
        else if (action === 'unpin') inList.pinned = false
        else if (action === 'mark_unread') {
          inList.unread_count = Math.max(1, inList.unread_count || 0)
        } else if (action === 'mark_read') inList.unread_count = 0
      }
    }
    if (action === 'mark_read') {
      sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, 0, latestMsgId, false)
    } else if (action === 'mark_unread') {
      sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, Math.max(1, prevUnread || 1), undefined, false)
    } else if (action === 'archive' || action === 'unarchive') {
      sidebarRef.value?.syncInboxItemArchived?.(reqAcc, dlg.dialog_id, action === 'archive')
    }
    toast(`已执行：${res.label}`, 'success')
  } catch (e: any) {
    if (action === 'mark_read' || action === 'mark_unread') {
      sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, dlg.unread_count || 0, undefined, false, false)
    }
    toast(e?.message || '执行对话操作失败', 'error')
  } finally {
    dialogActionBusy.value = false
  }
}

async function cancelScheduledMessage(item: ScheduledMessageItem) {
  if (
    !selectedAccountId.value ||
    !activeDialog.value ||
    deletingScheduledId.value !== null ||
    sendingScheduledId.value !== null
  ) {
    return
  }
  const reqAcc = selectedAccountId.value
  const reqDid = activeDialog.value.dialog_id
  const reqHash = activeDialog.value.access_hash
  deletingScheduledId.value = item.id
  try {
    await api.deleteScheduledMessage(reqAcc, item.id, reqDid, reqHash)
    if (selectedAccountId.value === reqAcc && activeDialog.value?.dialog_id === reqDid) {
      scheduledMessages.value = scheduledMessages.value.filter((x) => x.id !== item.id)
      if (scheduledMessages.value.length === 0) showScheduledDrawer.value = false
    }
    toast('已取消该条 Telegram 定时消息', 'success')
  } catch (e: any) {
    toast(e?.message || '取消定时消息失败', 'error')
  } finally {
    if (deletingScheduledId.value === item.id) deletingScheduledId.value = null
  }
}

async function sendScheduledNow(item: ScheduledMessageItem) {
  if (
    !selectedAccountId.value ||
    !activeDialog.value ||
    sendingScheduledId.value !== null ||
    deletingScheduledId.value !== null
  ) {
    return
  }
  const reqAcc = selectedAccountId.value
  const reqDid = activeDialog.value.dialog_id
  const reqHash = activeDialog.value.access_hash
  sendingScheduledId.value = item.id
  try {
    await api.sendScheduledMessageNow(reqAcc, item.id, reqDid, reqHash)
    if (selectedAccountId.value === reqAcc && activeDialog.value?.dialog_id === reqDid) {
      scheduledMessages.value = scheduledMessages.value.filter((x) => x.id !== item.id)
      if (scheduledMessages.value.length === 0) showScheduledDrawer.value = false
      void loadMessages(true)
    }
    toast('已立即发出该条定时消息', 'success')
  } catch (e: any) {
    toast(e?.message || '立即发送定时消息失败', 'error')
  } finally {
    if (sendingScheduledId.value === item.id) sendingScheduledId.value = null
  }
}

// 可折叠搜索与时间区间筛选
const showFilterBar = ref(false)
const msgQuery = ref('')
const msgSearchInputRef = ref<HTMLInputElement | null>(null)
const activeSearchMatchCursor = ref(0)

const matchedSearchMsgIds = computed<number[]>(() => {
  const q = msgQuery.value.trim().toLowerCase()
  if (!q) return []
  const ids: number[] = []
  for (const m of messages.value) {
    if (m.text && m.text.toLowerCase().includes(q)) {
      ids.push(m.id)
    }
  }
  return ids
})

watch(matchedSearchMsgIds, () => {
  activeSearchMatchCursor.value = 0
})

function splitSearchHighlight(text: string, rawQuery: string): { text: string; hit: boolean }[] {
  const q = rawQuery.trim()
  if (!q || !text) return [{ text, hit: false }]
  const lowerText = text.toLowerCase()
  const lowerQ = q.toLowerCase()
  const qLen = q.length
  const parts: { text: string; hit: boolean }[] = []
  let pos = 0
  let hits = 0
  while (pos < text.length && hits < 80) {
    const idx = lowerText.indexOf(lowerQ, pos)
    if (idx < 0) break
    if (idx > pos) parts.push({ text: text.slice(pos, idx), hit: false })
    parts.push({ text: text.slice(idx, idx + qLen), hit: true })
    pos = idx + qLen
    hits += 1
  }
  if (pos < text.length) parts.push({ text: text.slice(pos), hit: false })
  return parts.length > 0 ? parts : [{ text, hit: false }]
}

function stepSearchMatch(delta: -1 | 1) {
  const ids = matchedSearchMsgIds.value
  if (ids.length === 0) return
  const next = (activeSearchMatchCursor.value + delta + ids.length) % ids.length
  activeSearchMatchCursor.value = next
  jumpToMessage(ids[next])
}
const mediaFilter = ref<'all' | 'photo_video' | 'document' | 'url' | 'voice' | 'poll' | 'pinned'>('all')
const MEDIA_FILTER_OPTIONS: { k: 'all' | 'photo_video' | 'document' | 'url' | 'voice' | 'poll' | 'pinned'; l: string }[] = [
  { k: 'all', l: '全部消息' },
  { k: 'photo_video', l: '图片 / 视频' },
  { k: 'document', l: '文件 / 文档' },
  { k: 'url', l: '外链链接' },
  { k: 'voice', l: '语音消息' },
  { k: 'poll', l: '投票问答' },
  { k: 'pinned', l: '置顶消息' },
]
const dialogMediaCounts = ref<DialogMediaCounts | null>(null)
let mediaCountsLoadSeq = 0

function getMediaFilterCount(k: 'all' | 'photo_video' | 'document' | 'url' | 'voice' | 'poll' | 'pinned'): number | null {
  if (k === 'all' || !dialogMediaCounts.value) return null
  return dialogMediaCounts.value[k] ?? 0
}

async function loadDialogMediaCounts(targetAccountId: string, d: DialogSummary) {
  const seq = ++mediaCountsLoadSeq
  try {
    const res = await api.getAccountDialogMediaCounts(targetAccountId, d.dialog_id, d.access_hash)
    if (
      isUnmounted ||
      seq !== mediaCountsLoadSeq ||
      selectedAccountId.value !== targetAccountId ||
      activeDialog.value?.dialog_id !== d.dialog_id
    ) {
      return
    }
    dialogMediaCounts.value = res.counts
  } catch {
    // 媒体计数属于增强展示信息，失败静默忽略以免干扰主聊天流
  }
}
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
const activeLeadIntentScore = ref(0)
const activeLeadTimelineCount = ref(0)
const activeLeadRecentTimeline = ref<LeadTimelineEvent[]>([])
const activeLeadCrossTouchpoints = ref<CustomerCrossTouchpoints | null>(null)
const activeLeadBlacklisted = ref(false)
const loadingActiveLead = ref(false)
const showCrmBar = ref(false)
const crmSaving = ref(false)
const crmPanelSaving = ref(false)
const isCrmNoteBusy = computed(() => crmSaving.value || crmPanelSaving.value)
const editingMsg = ref<ChatMessageItem | null>(null)
const editingMsgText = ref('')
const editingMsgParseMode = ref<'plain' | 'markdown' | 'html'>('plain')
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
  activeLeadIntentScore.value = 0
  activeLeadTimelineCount.value = 0
  activeLeadRecentTimeline.value = []
  activeLeadCrossTouchpoints.value = null
  activeLeadBlacklisted.value = false
  if (!userId || userId <= 0) {
    loadingActiveLead.value = false
    return
  }
  loadingActiveLead.value = true
  try {
    const res = await api.getInboxLead(userId, selectedAccountId.value || undefined)
    if (!isUnmounted && reqSeq === leadLoadSeq && activeDialog.value?.dialog_id === userId) {
      activeLead.value = res.lead || null
      activeLeadIntentScore.value = res.intent_score ?? res.lead?.intent_score ?? 0
      activeLeadTimelineCount.value = res.timeline_count ?? res.lead?.timeline_count ?? 0
      activeLeadRecentTimeline.value = Array.isArray(res.recent_timeline) ? res.recent_timeline : []
      activeLeadCrossTouchpoints.value = res.cross_touchpoints || null
      activeLeadBlacklisted.value = Boolean(res.blacklisted)
    }
  } catch {
    if (!isUnmounted && reqSeq === leadLoadSeq && activeDialog.value?.dialog_id === userId) {
      activeLead.value = null
      activeLeadIntentScore.value = 0
      activeLeadTimelineCount.value = 0
      activeLeadRecentTimeline.value = []
      activeLeadCrossTouchpoints.value = null
      activeLeadBlacklisted.value = false
    }
  } finally {
    if (!isUnmounted && reqSeq === leadLoadSeq) {
      loadingActiveLead.value = false
    }
  }
}

function handoffActiveCustomerToRoleInviter() {
  if (!activeDialog.value || store.role === 'support') return
  const uname = (activeDialog.value.username || activeLead.value?.username || '')
    .trim()
    .replace(/^@+/, '')
  const phoneRaw = (activeLead.value?.phone || '').trim()
  const target = uname
    ? `@${uname}`
    : phoneRaw
      ? phoneRaw.startsWith('+')
        ? phoneRaw
        : `+${phoneRaw}`
      : activeDialog.value.dialog_id > 0
        ? String(activeDialog.value.dialog_id)
        : ''
  if (!target) {
    toast('当前会话不是可拉入的个人客户目标', 'info')
    return
  }
  store.rolesDraftInvite = {
    targets: [target],
    leadTag: activeLead.value?.tag || '',
  }
  emit('navigate', 'roles')
}

async function jumpToOtherAccountDialog(payload: {
  accountId: string
  dialogId: number
  username?: string
}) {
  const { accountId, dialogId } = payload
  if (!accountId || !store.accounts.some((a) => a.id === accountId)) {
    toast('目标账号当前不可访问或已被移除', 'error')
    return
  }
  const fallbackUsername = (
    payload.username ||
    activeDialog.value?.username ||
    activeLead.value?.username ||
    ''
  )
    .trim()
    .replace(/^@+/, '')
  sidebarMode.value = 'single'
  if (selectedAccountId.value !== accountId) {
    suppressNextAccountReset = true
    selectedAccountId.value = accountId
    store.historyAccountId = accountId
  }
  await loadDialogs(false)
  if (isUnmounted || selectedAccountId.value !== accountId) return
  const matched = dialogs.value.find((d) => d.dialog_id === dialogId)
  if (matched) {
    await openDialog(matched)
    return
  }
  if (fallbackUsername) {
    try {
      const res = await api.resolveAccountDialog(accountId, fallbackUsername)
      if (!isUnmounted && selectedAccountId.value === accountId) {
        await onDialogResolved(res.dialog)
        return
      }
    } catch {
      // fall through to notice
    }
  }
  toast('已切换至该账号会话列表，暂未在最近会话中找到该客户，可在上方搜索直开', 'info')
}

function jumpToBotInboxThread(payload: { botId: string; chatId: number }) {
  store.botsPresetAction = {
    botId: payload.botId,
    chatId: payload.chatId,
    openChatInbox: true,
  }
  emit('navigate', 'bots')
}

async function consumeHistoryJumpTarget() {
  const target = store.historyJumpTarget
  if (!target) return
  store.historyJumpTarget = null
  await jumpToOtherAccountDialog(target)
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

function onDialogsMarkedRead(dialogIds: number[]) {
  const idSet = new Set(dialogIds)
  for (const d of dialogs.value) {
    if (idSet.has(d.dialog_id)) {
      d.unread_count = 0
    }
  }
  if (activeDialog.value && idSet.has(activeDialog.value.dialog_id)) {
    activeDialog.value.unread_count = 0
  }
}

function onDialogsMarkedUnread(dialogIds: number[]) {
  const idSet = new Set(dialogIds)
  for (const d of dialogs.value) {
    if (idSet.has(d.dialog_id)) {
      d.unread_count = Math.max(1, d.unread_count || 0)
    }
  }
  if (activeDialog.value && idSet.has(activeDialog.value.dialog_id)) {
    activeDialog.value.unread_count = Math.max(1, activeDialog.value.unread_count || 0)
  }
}

function onInboxItemMarkedRead(payload: { accountId: string; dialogId: number }) {
  if (selectedAccountId.value === payload.accountId) {
    const inList = dialogs.value.find((d) => d.dialog_id === payload.dialogId)
    if (inList) inList.unread_count = 0
    if (activeDialog.value && activeDialog.value.dialog_id === payload.dialogId) {
      activeDialog.value.unread_count = 0
    }
  }
}

function onInboxItemMarkedUnread(payload: { accountId: string; dialogId: number }) {
  if (selectedAccountId.value === payload.accountId) {
    const inList = dialogs.value.find((d) => d.dialog_id === payload.dialogId)
    if (inList) inList.unread_count = Math.max(1, inList.unread_count || 0)
    if (activeDialog.value && activeDialog.value.dialog_id === payload.dialogId) {
      activeDialog.value.unread_count = Math.max(1, activeDialog.value.unread_count || 0)
    }
  }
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
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const cur = activeDialogNote.value
  crmSaving.value = true
  try {
    const saved = await api.saveInboxNote({
      account_id: reqAccId,
      dialog_id: reqDialogId,
      assignee: targetAssignee,
      note: cur?.note || '',
      status: targetAssignee ? 'following' : 'open',
      follow_up_at: cur?.follow_up_at || undefined,
    })
    if (isUnmounted) return
    notesLoadSeq += 1
    dialogNotesMap.value[`${saved.account_id}:${saved.dialog_id}`] = saved
    toast(
      targetAssignee
        ? `已将对话转派给「${saved.assignee}」跟进`
        : '已取消认领，对话恢复为待认领',
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '转派失败', 'error')
  } finally {
    crmSaving.value = false
  }
}

async function toggleClaimDialog() {
  if (!selectedAccountId.value || !activeDialog.value || isCrmNoteBusy.value) return
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const cur = activeDialogNote.value
  const meLower = (store.username || '').trim().toLowerCase()
  const alreadyMine =
    Boolean(meLower) &&
    Boolean(cur?.assignee) &&
    (cur?.assignee || '').trim().toLowerCase() === meLower
  crmSaving.value = true
  try {
    const saved = await api.saveInboxNote({
      account_id: reqAccId,
      dialog_id: reqDialogId,
      assignee: alreadyMine ? '' : '__self__',
      note: cur?.note || '',
      status: alreadyMine ? 'open' : 'following',
      follow_up_at: cur?.follow_up_at || undefined,
    })
    if (isUnmounted) return
    notesLoadSeq += 1
    dialogNotesMap.value[`${saved.account_id}:${saved.dialog_id}`] = saved
    toast(alreadyMine ? '已取消认领该对话' : `已认领该对话（跟进人：${saved.assignee}）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '操作失败', 'error')
  } finally {
    crmSaving.value = false
  }
}

async function toggleResolveDialog(andNextUnread = false) {
  if (!selectedAccountId.value || !activeDialog.value || isCrmNoteBusy.value) return
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const reqAccessHash = activeDialog.value.access_hash
  const reqLastMsgId = activeDialog.value.last_message_id
  const hadUnread = (activeDialog.value.unread_count || 0) > 0
  const cur = activeDialogNote.value
  const isResolved = cur?.status === 'resolved'
  const nextStatus = isResolved ? 'following' : 'resolved'
  crmSaving.value = true
  try {
    const saved = await api.saveInboxNote({
      account_id: reqAccId,
      dialog_id: reqDialogId,
      assignee: cur?.assignee || '__self__',
      note: cur?.note || '',
      status: nextStatus,
      // 办结会话时自动解除未触发的回访闹钟，避免已结单客户继续刷出超时回访告警
      follow_up_at: nextStatus === 'resolved' ? '' : (cur?.follow_up_at || undefined),
    })
    if (isUnmounted) return
    notesLoadSeq += 1
    dialogNotesMap.value[`${saved.account_id}:${saved.dialog_id}`] = saved
    if (nextStatus === 'resolved' && hadUnread) {
      if (selectedAccountId.value === reqAccId && activeDialog.value?.dialog_id === reqDialogId) {
        activeDialog.value.unread_count = 0
        const inList = dialogs.value.find((x) => x.dialog_id === reqDialogId)
        if (inList) inList.unread_count = 0
      }
      sidebarRef.value?.syncInboxItemUnread?.(reqAccId, reqDialogId, 0, reqLastMsgId, false)
      void api.markDialogRead(reqAccId, reqDialogId, reqAccessHash, reqLastMsgId).catch(() => {})
    }
    if (andNextUnread && nextStatus === 'resolved') {
      const moved = sidebarRef.value?.stepNextUnread?.()
      toast(
        moved ? '已办结当前会话并自动切至下一条未读对话' : '已办结当前会话（当前列表已无更多未读对话）',
        'success',
      )
    } else {
      toast(
        nextStatus === 'resolved' ? '已将该对话标记为「已办结」（换班交接与到期回访将自动跳过）' : '已重新开启该对话跟进状态',
        'success',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新办结状态失败', 'error')
  } finally {
    crmSaving.value = false
  }
}

function openEditOwnMessage(m: ChatMessageItem) {
  if (deletingMsgId.value === m.id) return
  editingMsg.value = m
  editingMsgText.value = m.text || ''
  editingMsgParseMode.value = 'plain'
}

const editingMsgHtmlWarning = computed(() =>
  editingMsgParseMode.value === 'html' ? checkTelegramHtmlTagBalance(editingMsgText.value) : '',
)

async function submitEditOwnMessage() {
  if (editingMsgBusy.value) return
  if (!selectedAccountId.value || !activeDialog.value || !editingMsg.value) return
  const trimmed = editingMsgText.value.trim()
  if (!trimmed) return toast('消息内容不能为空', 'error')
  if (trimmed.length > 4096) {
    return toast(`编辑后的消息长度 (${trimmed.length}) 超过 Telegram 上限 (4096 UTF-16 字符单位)`, 'error')
  }
  if (editingMsgHtmlWarning.value) {
    return toast(`HTML 排版存在异常（${editingMsgHtmlWarning.value}），请修正或切换纯文本`, 'error')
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
      parse_mode: editingMsgParseMode.value,
    })
    if (!isUnmounted && selectedAccountId.value === reqAccId && activeDialog.value?.dialog_id === reqDialogId) {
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
    if (!isUnmounted) toast('消息已修改', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '编辑消息失败', 'error')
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
    if (found.dialog_type === 'private') dialogCounts.value.private += 1
    else if (found.dialog_type === 'group') dialogCounts.value.group += 1
    else if (found.dialog_type === 'channel') dialogCounts.value.channel += 1
    else if (found.dialog_type === 'bot') dialogCounts.value.bot += 1
    await openDialog(found)
  }
}

async function deleteOwnMessage(m: ChatMessageItem) {
  if (!selectedAccountId.value || !activeDialog.value || deletingMsgId.value !== null) return
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const reqHash = activeDialog.value.access_hash
  deletingMsgId.value = m.id
  try {
    const ok = await askConfirm({
      title: '撤回 / 删除此消息',
      message: `确定从 Telegram 删除消息 #${m.id}？删除后无法恢复。`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    if (selectedAccountId.value !== reqAccId || activeDialog.value?.dialog_id !== reqDialogId) return
    await api.deleteAccountMessage(reqAccId, m.id, reqDialogId, reqHash)
    if (isUnmounted) return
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
    if (!isUnmounted) toast(e?.message || '删除消息失败', 'error')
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
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      const liveMsg = messages.value.find((x) => x.id === m.id) || m
      liveMsg.reactions = prev
      toast(e?.message || '发送表态失败', 'error')
    }
  } finally {
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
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
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      toast(e?.message || (wantUnpin ? '取消置顶失败' : '置顶消息失败（可能无管理员权限）'), 'error')
    }
  } finally {
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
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
        void runAutoTranslateForMessages(fresh)
        const latest = fresh[fresh.length - 1]
        const previewText = latest.text ? latest.text.slice(0, 120) : latest.media_label || ''
        activeDialog.value.last_message_id = Math.max(
          activeDialog.value.last_message_id || 0,
          latest.id,
        )
        const pollAccessHash = activeDialog.value.access_hash
        const prevUnread = activeDialog.value.unread_count || 0
        const freshIncomingCount = fresh.filter((m) => !m.outgoing).length
        activeDialog.value.last_message_text = previewText
        activeDialog.value.last_message_time = latest.date
        activeDialog.value.last_message_ts = latest.date_ts
        activeDialog.value.unread_count = 0
        const inList = dialogs.value.find((x) => x.dialog_id === pollDialogId)
        if (inList) {
          inList.last_message_id = Math.max(inList.last_message_id || 0, latest.id)
          inList.last_message_text = previewText
          inList.last_message_time = latest.date
          inList.last_message_ts = latest.date_ts
          inList.unread_count = 0
        }
        sidebarRef.value?.syncInboxItemPreview?.(pollAccountId, pollDialogId, {
          lastMessageId: latest.id,
          text: previewText,
          time: latest.date,
          ts: latest.date_ts,
        })
        if (wasNearBottom) {
          await scrollToBottom()
        } else {
          unreadBelowCount.value += fresh.length
          showJumpToBottom.value = true
        }
        if (freshIncomingCount > 0 || prevUnread > 0) {
          sidebarRef.value?.syncInboxItemUnread?.(pollAccountId, pollDialogId, 0, latest.id, true)
          api
            .markDialogRead(pollAccountId, pollDialogId, pollAccessHash, latest.id)
            .then(() => {
              sidebarRef.value?.syncInboxItemUnread?.(
                pollAccountId,
                pollDialogId,
                0,
                latest.id,
                false,
              )
            })
            .catch(() => {
              const fallbackUnread = Math.max(prevUnread, freshIncomingCount)
              if (selectedAccountId.value === pollAccountId) {
                if (activeDialog.value?.dialog_id === pollDialogId) {
                  activeDialog.value.unread_count = fallbackUnread
                }
                const liveInList = dialogs.value.find((x) => x.dialog_id === pollDialogId)
                if (liveInList) liveInList.unread_count = fallbackUnread
              }
              sidebarRef.value?.syncInboxItemUnread?.(
                pollAccountId,
                pollDialogId,
                fallbackUnread,
                undefined,
                false,
                false,
              )
            })
        }
      }
    }
  } catch {
    // quiet background poll
  } finally {
    pollingInFlight = false
  }
}

const hasActiveMsgFilter = computed(
  () => Boolean(msgQuery.value.trim()) || timePreset.value !== 'all' || mediaFilter.value !== 'all',
)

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
    if (isUnmounted || reqSeq !== dialogsLoadSeq || selectedAccountId.value !== reqAccId) return
    dialogs.value = res.dialogs
    dialogCounts.value = res.counts
    loadedDialogsAccountId = reqAccId
    if (activeDialog.value) {
      const updated = res.dialogs.find((d) => d.dialog_id === activeDialog.value?.dialog_id)
      if (updated) activeDialog.value = updated
    }
  } catch (e: any) {
    if (isUnmounted || reqSeq !== dialogsLoadSeq || selectedAccountId.value !== reqAccId) return
    dialogError.value = e?.message || '读取对话列表失败'
    toast(dialogError.value, 'error')
  } finally {
    if (reqSeq === dialogsLoadSeq) {
      loadingDialogs.value = false
    }
  }
}

// 频道帖子评论区查看与直接回复抽屉状态
const commentsModalMsg = ref<ChatMessageItem | null>(null)
const commentsThread = ref<PostCommentsThread | null>(null)
const loadingComments = ref(false)
const commentsError = ref('')
const commentInput = ref('')
const commentReplyTo = ref<PostCommentItem | null>(null)
const sendingComment = ref(false)
let commentsLoadSeq = 0

async function openPostComments(msg: ChatMessageItem) {
  if (!activeDialog.value || !selectedAccountId.value) return
  const reqSeq = ++commentsLoadSeq
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  commentsModalMsg.value = msg
  commentsThread.value = null
  commentsError.value = ''
  commentInput.value = ''
  commentReplyTo.value = null
  loadingComments.value = true
  try {
    const res = await api.getPostComments(reqAccId, {
      dialog_id: reqDialogId,
      msg_id: msg.id,
      access_hash: activeDialog.value.access_hash,
      limit: 60,
    })
    if (
      isUnmounted ||
      reqSeq !== commentsLoadSeq ||
      selectedAccountId.value !== reqAccId ||
      activeDialog.value?.dialog_id !== reqDialogId ||
      commentsModalMsg.value?.id !== msg.id
    ) {
      return
    }
    commentsThread.value = res.thread
    if (res.thread && res.thread.total_count > (msg.replies_count || 0)) {
      msg.replies_count = res.thread.total_count
    }
  } catch (e: any) {
    if (
      !isUnmounted &&
      reqSeq === commentsLoadSeq &&
      commentsModalMsg.value?.id === msg.id
    ) {
      commentsError.value = e?.message || '读取帖子评论区失败'
    }
  } finally {
    if (reqSeq === commentsLoadSeq) {
      loadingComments.value = false
    }
  }
}

async function submitPostComment() {
  const msg = commentsModalMsg.value
  const text = commentInput.value.trim()
  if (!msg || !activeDialog.value || !selectedAccountId.value || !text || sendingComment.value) return
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  sendingComment.value = true
  try {
    const res = await api.sendPostComment(reqAccId, {
      dialog_id: reqDialogId,
      access_hash: activeDialog.value.access_hash,
      msg_id: msg.id,
      text,
      reply_to_comment_id: commentReplyTo.value?.id ?? null,
    })
    if (
      !isUnmounted &&
      selectedAccountId.value === reqAccId &&
      activeDialog.value?.dialog_id === reqDialogId &&
      commentsModalMsg.value?.id === msg.id
    ) {
      if (commentsThread.value) {
        commentsThread.value.comments.push(res.comment)
        commentsThread.value.total_count += 1
      }
      msg.replies_count = (msg.replies_count || 0) + 1
      commentInput.value = ''
      commentReplyTo.value = null
    }
    toast('评论已发布至讨论区', 'success')
  } catch (e: any) {
    toast(e?.message || '发表评论失败', 'error')
  } finally {
    sendingComment.value = false
  }
}

async function dmCommentAuthor(username: string) {
  const reqAccId = selectedAccountId.value
  if (!reqAccId || !username) return
  try {
    const res = await api.resolveAccountDialog(
      reqAccId,
      `@${username.replace(/^@+/, '')}`,
    )
    if (isUnmounted || selectedAccountId.value !== reqAccId) return
    commentsLoadSeq += 1
    commentsModalMsg.value = null
    await openDialog(res.dialog)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '发起私聊失败', 'error')
  }
}

async function openDialog(d: DialogSummary): Promise<boolean> {
  const targetAccountId = selectedAccountId.value
  messagesLoadSeq += 1
  commentsLoadSeq += 1
  commentsModalMsg.value = null
  commentsThread.value = null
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
  mediaFilter.value = 'all'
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
  scheduledMessages.value = []
  showScheduledDrawer.value = false
  scheduledLoadSeq += 1
  dialogMediaCounts.value = null
  mediaCountsLoadSeq += 1
  const loaded = await loadMessages(true)
  if (isUnmounted) return loaded
  if (loaded && selectedAccountId.value === targetAccountId && activeDialog.value?.dialog_id === d.dialog_id) {
    void loadDialogMediaCounts(targetAccountId, d)
  }
  if (loaded && d.can_send && selectedAccountId.value === targetAccountId && activeDialog.value?.dialog_id === d.dialog_id) {
    void loadScheduledMessages(true)
  }
  // 仅当消息真正拉取成功且用户仍停留在当前对话时才标记已读，避免拉取失败或快速切换时误消未读红点
  if (
    loaded &&
    d.unread_count > 0 &&
    targetAccountId &&
    selectedAccountId.value === targetAccountId &&
    activeDialog.value?.dialog_id === d.dialog_id
  ) {
    const prevUnread = d.unread_count
    const latestMsgId = messages.value.reduce((mx, m) => (m.id > mx ? m.id : mx), d.last_message_id || 0)
    d.unread_count = 0
    const inList = dialogs.value.find((x) => x.dialog_id === d.dialog_id)
    if (inList) inList.unread_count = 0
    sidebarRef.value?.syncInboxItemUnread?.(targetAccountId, d.dialog_id, 0, latestMsgId, true)
    api
      .markDialogRead(targetAccountId, d.dialog_id, d.access_hash, latestMsgId)
      .then(() => {
        sidebarRef.value?.syncInboxItemUnread?.(targetAccountId, d.dialog_id, 0, latestMsgId, false)
      })
      .catch(() => {
        // 标记已读 RPC 失败时恢复未读数，避免前端假清零
        if (selectedAccountId.value === targetAccountId) {
          if (activeDialog.value?.dialog_id === d.dialog_id) {
            activeDialog.value.unread_count = prevUnread
          }
          const liveInList = dialogs.value.find((x) => x.dialog_id === d.dialog_id)
          if (liveInList) liveInList.unread_count = prevUnread
        }
        sidebarRef.value?.syncInboxItemUnread?.(targetAccountId, d.dialog_id, prevUnread, undefined, false, false)
      })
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
      media_filter: mediaFilter.value !== 'all' ? mediaFilter.value : undefined,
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
      void runAutoTranslateForMessages(page.messages)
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
      void runAutoTranslateForMessages(older)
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
    const errMsg = e?.message || '读取历史消息失败'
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

function selectMediaFilter(
  next: 'all' | 'photo_video' | 'document' | 'url' | 'voice' | 'poll' | 'pinned',
) {
  if (mediaFilter.value === next) return
  mediaFilter.value = next
  void loadMessages(true)
}

function resetMessageFilters() {
  const presetChanged = timePreset.value !== 'all'
  msgQuery.value = ''
  mediaFilter.value = 'all'
  timePreset.value = 'all'
  customFrom.value = ''
  customTo.value = ''
  // 当 timePreset 从非 all 切回 all 时，watch(timePreset) 会自动触发一次 loadMessages(true)，避免重复 RPC
  if (!presetChanged) {
    void loadMessages(true)
  }
}

const exportingMessages = ref(false)

async function exportCurrent(format: 'txt' | 'md' | 'csv' | 'json') {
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
    media_filter: mediaFilter.value !== 'all' ? mediaFilter.value : undefined,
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
    if (!isUnmounted) toast(`已导出聊天记录 ${res.filename}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导出聊天记录失败', 'error')
  } finally {
    exportingMessages.value = false
  }
}

/** 处理底部回复输入栏发送成功事件：追加消息气泡、更新对话预览并滚动到底部。 */
async function onComposerSent(payload: {
  message: ChatMessageItem
  previewText: string
  scheduled?: boolean
  autoClaimed?: DialogNoteRecord | null
  crmAdvanced?: boolean
}) {
  if (!payload.scheduled) {
    if (!messages.value.some((m) => m.id === payload.message.id)) {
      messages.value.push(payload.message)
      if (!hasActiveMsgFilter.value && messages.value.length > MAX_LIVE_MESSAGES) {
        messages.value = messages.value.slice(-MAX_LIVE_MESSAGES)
        oldestId.value = messages.value[0]?.id ?? oldestId.value
        hasMore.value = true
      }
    }
    if (activeDialog.value) {
      const dlg = activeDialog.value
      const reqAcc = selectedAccountId.value
      const nextLastId = Math.max(dlg.last_message_id || 0, payload.message.id || 0)
      dlg.last_message_id = nextLastId
      dlg.last_message_text = payload.previewText
      dlg.last_message_time = payload.message.date
      dlg.last_message_ts = payload.message.date_ts
      const inList = dialogs.value.find((x) => x.dialog_id === dlg.dialog_id)
      if (inList) {
        inList.last_message_id = Math.max(inList.last_message_id || 0, nextLastId)
        inList.last_message_text = payload.previewText
        inList.last_message_time = payload.message.date
        inList.last_message_ts = payload.message.date_ts
      }
      if (reqAcc) {
        sidebarRef.value?.syncInboxItemPreview?.(reqAcc, dlg.dialog_id, {
          lastMessageId: nextLastId,
          text: payload.previewText,
          time: payload.message.date,
          ts: payload.message.date_ts,
        })
        if (dlg.unread_count > 0) {
          const prevUnread = dlg.unread_count
          dlg.unread_count = 0
          if (inList) inList.unread_count = 0
          sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, 0, nextLastId, true)
          api
            .markDialogRead(reqAcc, dlg.dialog_id, dlg.access_hash, nextLastId)
            .then(() => {
              sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, 0, nextLastId, false)
            })
            .catch(() => {
              if (selectedAccountId.value === reqAcc) {
                if (activeDialog.value?.dialog_id === dlg.dialog_id) {
                  activeDialog.value.unread_count = prevUnread
                }
                const liveInList = dialogs.value.find((x) => x.dialog_id === dlg.dialog_id)
                if (liveInList) liveInList.unread_count = prevUnread
              }
              sidebarRef.value?.syncInboxItemUnread?.(reqAcc, dlg.dialog_id, prevUnread, undefined, false, false)
            })
        }
      }
    }
  }
  if (payload.autoClaimed) {
    notesLoadSeq += 1
    dialogNotesMap.value[`${payload.autoClaimed.account_id}:${payload.autoClaimed.dialog_id}`] =
      payload.autoClaimed
  }
  if (payload.crmAdvanced && activeDialog.value && isPrivateCustomerDialog.value) {
    loadActiveLead(activeDialog.value.dialog_id)
  }
  if (payload.scheduled) {
    void loadScheduledMessages(true)
    showScheduledDrawer.value = true
  } else {
    await scrollToBottom()
  }
}

function findMessageSnippet(id: number): string {
  const found = messages.value.find((m) => m.id === id)
  if (!found) return `消息 #${id}`
  const body = found.text || found.media_label || ''
  return `${found.outgoing ? '我' : found.sender_name}: ${body.slice(0, 50)}`
}

const canSaveKbFaq = computed(
  () => store.role === 'admin' || (store.role === 'operator' && store.allowedTags.length === 0),
)
const kbModalOpen = ref(false)
const kbSaving = ref(false)
const kbTitle = ref('')
const kbCategory = ref('客服实战沉淀')
const kbKeywordsText = ref('')
const kbContent = ref('')

function openSaveHistoryReplyToKb(msg: ChatMessageItem) {
  if (!canSaveKbFaq.value) return
  const answer = (msg.text || '').trim()
  if (answer.length < 4) return
  const idx = messages.value.findIndex((x) => x.id === msg.id)
  let prevQ = ''
  if (idx > 0) {
    for (let i = idx - 1; i >= 0; i--) {
      if (!messages.value[i].outgoing && (messages.value[i].text || '').trim()) {
        prevQ = messages.value[i].text.trim()
        break
      }
    }
  }
  const cleanQ = prevQ.replace(/\s+/g, ' ').slice(0, 60)
  kbTitle.value = cleanQ || `常见问题：${answer.replace(/\s+/g, ' ').slice(0, 24)}`
  kbCategory.value = '客服实战沉淀'
  const kwTokens = cleanQ
    .split(/[\s,，。？！?!、；;:：/]+/)
    .map((s) => s.trim())
    .filter((s) => s.length >= 2)
    .slice(0, 5)
  kbKeywordsText.value = Array.from(new Set(kwTokens)).join(', ')
  kbContent.value = answer
  kbModalOpen.value = true
}

async function submitHistoryReplyToKb() {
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
      category: kbCategory.value.trim() || '客服实战沉淀',
      keywords,
      content,
      enabled: true,
    })
    if (isUnmounted) return
    kbModalOpen.value = false
    toast('已将此问答沉淀至 AI 企业知识库，自动回复与 AI 拟稿将自动复用', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '沉淀至 AI 知识库失败', 'error')
  } finally {
    if (!isUnmounted) kbSaving.value = false
  }
}

/** 支持按 Escape 逐层关闭原生投票弹窗、知识库沉淀弹窗、评论区抽屉、编辑消息框、操作菜单/表情表态弹层或取消引用回复（自动让位于 ConfirmDialog / Lightbox / ForwardModal 等上层弹层）。 */
useEscapeKey(
  () =>
    Boolean(
      !lightbox.value &&
        !forwardingMsg.value &&
        batchForwardIds.value.length === 0 &&
        (kbModalOpen.value ||
          showPollModal.value ||
          commentsModalMsg.value ||
          editingMsg.value ||
          dialogActionMenuOpen.value ||
          modMenuMsgId.value !== null ||
          reactPickerMsgId.value !== null ||
          replyTarget.value),
    ),
  () => {
    if (kbModalOpen.value) {
      if (!kbSaving.value) kbModalOpen.value = false
    } else if (showPollModal.value) {
      if (!sendingChatPoll.value) showPollModal.value = false
    } else if (commentsModalMsg.value) {
      if (!sendingComment.value) commentsModalMsg.value = null
    } else if (editingMsg.value) {
      if (!editingMsgBusy.value) editingMsg.value = null
    } else if (dialogActionMenuOpen.value) {
      dialogActionMenuOpen.value = false
    } else if (modMenuMsgId.value !== null) {
      modMenuMsgId.value = null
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

// 消息实时翻译结果缓存（切对话清空当前视图映射，并保留有界跨切对话内存缓存防重复调用接口）
const translatedMap = ref<Record<number, string>>({})
const translatingMsgIds = ref<Set<number>>(new Set())
const translateEnabled = computed(() => Boolean(store.settings?.translate_enabled))
const autoTranslateIncoming = ref<boolean>(
  (() => {
    try {
      return localStorage.getItem('tg_inbox_auto_translate') === '1'
    } catch {
      return false
    }
  })(),
)
const translationCache = new Map<string, string>()

function cacheTranslation(key: string, translated: string) {
  if (translationCache.size >= 2000) {
    const firstKey = translationCache.keys().next().value
    if (firstKey !== undefined) translationCache.delete(firstKey)
  }
  translationCache.set(key, translated)
}

function shouldAutoTranslateText(text: string, targetLang: string): boolean {
  const trimmed = text.trim()
  if (trimmed.length < 2) return false
  // 跳过纯数字/符号/链接，节省翻译额度
  if (!/[A-Za-z\u00C0-\u024F\u0400-\u04FF\u3040-\u30FF\uAC00-\uD7AF\u0E00-\u0E7F\u0600-\u06FF\u4E00-\u9FFF]/.test(trimmed)) {
    return false
  }
  if (targetLang.toLowerCase().startsWith('zh')) {
    const cjk = (trimmed.match(/[\u4E00-\u9FFF]/g) || []).length
    const foreign = (trimmed.match(/[A-Za-z\u0400-\u04FF\u3040-\u30FF\uAC00-\uD7AF\u0E00-\u0E7F\u0600-\u06FF]/g) || []).length
    if (cjk >= 2 && cjk >= foreign) return false
  }
  return true
}

function toggleAutoTranslateIncoming() {
  autoTranslateIncoming.value = !autoTranslateIncoming.value
  try {
    localStorage.setItem('tg_inbox_auto_translate', autoTranslateIncoming.value ? '1' : '0')
  } catch {
    // ignore storage errors
  }
  if (autoTranslateIncoming.value) {
    toast('已开启来信自动翻译（仅翻译外语来信并缓存结果）', 'info')
    void runAutoTranslateForMessages(messages.value)
  } else {
    toast('已关闭来信自动翻译', 'info')
  }
}

async function runAutoTranslateForMessages(list: ChatMessageItem[]) {
  if (
    isUnmounted ||
    !autoTranslateIncoming.value ||
    !translateEnabled.value ||
    !selectedAccountId.value ||
    !activeDialog.value ||
    list.length === 0
  ) {
    return
  }
  const reqAccId = selectedAccountId.value
  const reqDialogId = activeDialog.value.dialog_id
  const reqKey = `${reqAccId}:${reqDialogId}`
  const targetLang = store.settings?.translate_default_target || 'zh-CN'

  // 先同步命中本地缓存
  const pending: ChatMessageItem[] = []
  const cachedPatch: Record<number, string> = {}
  for (const m of list) {
    if (m.outgoing || !m.text?.trim()) continue
    if (translatedMap.value[m.id] || translatingMsgIds.value.has(m.id)) continue
    const ckey = `${reqKey}:${m.id}:${targetLang}`
    const hit = translationCache.get(ckey)
    if (hit) {
      cachedPatch[m.id] = hit
      continue
    }
    if (shouldAutoTranslateText(m.text, targetLang)) {
      pending.push(m)
    }
  }
  if (Object.keys(cachedPatch).length > 0 && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
    translatedMap.value = { ...translatedMap.value, ...cachedPatch }
  }
  if (pending.length === 0) return

  // 仅自动翻译最新 12 条未译外语来信，限制并发 2 路避免打满翻译配额
  const queue = pending.slice(-12)
  let cursor = 0
  const worker = async () => {
    while (cursor < queue.length) {
      if (isUnmounted || !autoTranslateIncoming.value) return
      if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` !== reqKey) return
      const msg = queue[cursor++]
      if (!msg || translatedMap.value[msg.id] || translatingMsgIds.value.has(msg.id)) continue
      setMsgBusyFlag(translatingMsgIds, msg.id, true)
      try {
        const res = await api.translateInboxText(msg.text, targetLang)
        const ckey = `${reqKey}:${msg.id}:${targetLang}`
        cacheTranslation(ckey, res.translated)
        if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
          translatedMap.value = { ...translatedMap.value, [msg.id]: res.translated }
        }
      } catch {
        // 静默跳过单条自动翻译失败，不弹刷屏错误
      } finally {
        if (`${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
          setMsgBusyFlag(translatingMsgIds, msg.id, false)
        }
      }
    }
  }
  await Promise.all([worker(), worker()])
}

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
    modMenuMsgId.value = null
    multiSelectMsgs.value = false
    selectedMsgIds.value = new Set()
    batchForwardIds.value = []
    pollMultiDraft.value = {}
    votingPollMsgId.value = null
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
      toast(e?.message || 'AI 对话摘要生成失败', 'error')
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
  const targetLang = store.settings?.translate_default_target || 'zh-CN'
  const ckey = `${reqKey}:${msg.id}:${targetLang}`
  const cached = translationCache.get(ckey)
  if (cached) {
    translatedMap.value = { ...translatedMap.value, [msg.id]: cached }
    return
  }
  setMsgBusyFlag(translatingMsgIds, msg.id, true)
  try {
    const res = await api.translateInboxText(msg.text, targetLang)
    cacheTranslation(ckey, res.translated)
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      translatedMap.value = { ...translatedMap.value, [msg.id]: res.translated }
    }
  } catch (e: any) {
    if (!isUnmounted && `${selectedAccountId.value}:${activeDialog.value?.dialog_id ?? ''}` === reqKey) {
      toast(e?.message || '翻译失败', 'error')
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
    archived: Boolean(item.archived),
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
  await openDialog(summary)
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
  mediaCountsLoadSeq += 1
  commentsLoadSeq += 1
  commentsModalMsg.value = null
  commentsThread.value = null
  dialogMediaCounts.value = null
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
  mediaFilter.value = 'all'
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
    toast(e?.message || `解析 @${uname} 发起对话失败`, 'error')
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
  () => store.historyJumpTarget,
  (val) => {
    if (val) {
      void consumeHistoryJumpTarget()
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
  } else if (e.altKey && !e.ctrlKey && !e.metaKey && e.key.toLowerCase() === 'n') {
    e.preventDefault()
    jumpToNextUnreadDialog()
  } else if (e.altKey && !e.ctrlKey && !e.metaKey && e.key.toLowerCase() === 'r' && activeDialog.value) {
    e.preventDefault()
    void toggleResolveDialog(remainingUnreadCount.value > 0 && activeDialogNote.value?.status !== 'resolved')
  } else if (e.altKey && !e.ctrlKey && !e.metaKey && e.key.toLowerCase() === 'f' && activeDialog.value) {
    e.preventDefault()
    showFilterBar.value = true
    nextTick(() => msgSearchInputRef.value?.focus())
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
  if (store.historyJumpTarget) {
    void consumeHistoryJumpTarget()
  } else if (store.historyResolveUsername.trim()) {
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
      @dialogs-marked-read="onDialogsMarkedRead"
      @dialogs-marked-unread="onDialogsMarkedUnread"
      @inbox-item-marked-read="onInboxItemMarkedRead"
      @inbox-item-marked-unread="onInboxItemMarkedUnread"
    />

    <!-- Right Column: Recessed Chat Window + Inline Images + Collapsible Search + Composer -->
    <section class="card flex min-h-[540px] flex-col overflow-hidden lg:col-span-8 lg:h-full">
      <!-- Clean Empty State with Studio Avatar Constellation -->
      <div
        v-if="!activeDialog"
        class="flex flex-1 flex-col items-center justify-center bg-[var(--chat-canvas)] p-8 text-center"
      >
        <div class="flex items-center -space-x-2.5">
          <EntityAvatar kind="user" seed="inbox-preview-a" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
          <EntityAvatar kind="official" size="xl" shape="circle" class="z-10 ring-2 ring-[var(--surface)] shadow-md" />
          <EntityAvatar kind="group" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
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
            <EntityAvatar
              :kind="resolveDialogAvatarKind(activeDialog)"
              :seed="activeDialog.dialog_id"
              :alt="activeDialog.title"
              size="md"
            />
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

          <!-- 精简会话操作栏：保留 5 个高频操作，其余工具统一收纳至「更多 ▾」菜单 -->
          <div class="flex shrink-0 flex-wrap items-center gap-1.5">
            <button
              v-if="activeDialog.unread_count > 0"
              type="button"
              class="btn btn-xs !border-[var(--accent-ring)] !bg-[var(--accent-soft)] !text-[var(--accent)]"
              :disabled="dialogActionBusy"
              title="手动在 Telegram 服务端将当前对话标记为已读"
              @click="runDialogNativeAction('mark_read')"
            >
              <CheckCheck class="h-3 w-3" />
              标为已读
            </button>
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
            <button
              type="button"
              class="btn btn-xs"
              :class="
                activeDialogNote?.status === 'resolved'
                  ? '!border-emerald-400/60 !bg-emerald-50 !text-emerald-800 dark:!border-emerald-500/35 dark:!bg-emerald-500/20 dark:!text-emerald-200'
                  : ''
              "
              :disabled="isCrmNoteBusy"
              :title="
                activeDialogNote?.status === 'resolved'
                  ? '当前会话已办结（换班交接默认跳过，点击重新开启跟进；快捷键 Alt+R）'
                  : '将当前对话标为「已办结」并同步清除已读/回访闹钟（快捷键 Alt+R）'
              "
              @click="toggleResolveDialog(false)"
            >
              <CheckCircle2 class="h-3 w-3" />
              {{ activeDialogNote?.status === 'resolved' ? '已办结' : '办结' }}
            </button>
            <button
              v-if="remainingUnreadCount > 0 && activeDialogNote?.status !== 'resolved'"
              type="button"
              class="btn btn-xs !border-emerald-400/60 !bg-emerald-50/80 !text-emerald-800 dark:!border-emerald-500/35 dark:!bg-emerald-500/15 dark:!text-emerald-200"
              :disabled="isCrmNoteBusy"
              title="一键将当前会话标为已办结（同步标已读）并立即跳转到下一条未读对话（快捷键 Alt+R）"
              @click="toggleResolveDialog(true)"
            >
              <CheckCheck class="h-3 w-3" />
              <span class="tabular-nums">办结下一条</span>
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
              :class="showCrmBar || activeDialogNote?.note ? '!bg-[var(--accent-soft)] !text-[var(--accent)]' : ''"
              title="展开客户备注与线索快捷建档/拉黑工具条"
              @click="showCrmBar = !showCrmBar"
            >
              <Database class="h-3 w-3" />
              CRM
            </button>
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
              v-if="activeDialog.can_send && scheduledMessages.length > 0"
              class="btn btn-xs !bg-amber-100 !text-amber-800 dark:!bg-amber-500/20 dark:!text-amber-200"
              title="查看或取消当前对话挂在 Telegram 服务端的待发定时消息"
              @click="showScheduledDrawer = !showScheduledDrawer"
            >
              <Clock class="h-3 w-3" />
              <span class="tabular-nums">定时 ({{ scheduledMessages.length }})</span>
            </button>
            <button
              v-if="remainingUnreadCount > 0"
              type="button"
              class="btn btn-xs !border-[var(--accent-ring)] !bg-[var(--accent-soft)] !text-[var(--accent)]"
              title="一键切到下一条未读对话（快捷键 Alt+N）"
              @click="jumpToNextUnreadDialog"
            >
              <span class="h-1.5 w-1.5 rounded-full bg-[var(--accent)]"></span>
              <span class="tabular-nums">下一未读 ({{ remainingUnreadCount }})</span>
            </button>
            <button
              class="btn btn-xs"
              :class="
                showFilterBar || hasActiveMsgFilter
                  ? '!bg-[var(--accent)] !text-[var(--accent-ink)]'
                  : ''
              "
              title="搜索当前对话消息（快捷键 Alt+F）"
              @click="showFilterBar = !showFilterBar"
            >
              <Filter class="h-3 w-3" />
              搜索
            </button>
            <button class="btn btn-xs !px-2" :disabled="loadingMessages" title="刷新当前对话消息" @click="loadMessages(true)">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingMessages }" />
            </button>
            <div class="relative">
              <button
                type="button"
                class="btn btn-xs"
                :class="
                  multiSelectMsgs || autoTranslateIncoming
                    ? 'border-[var(--accent)] text-[var(--accent)]'
                    : ''
                "
                :disabled="dialogActionBusy"
                title="展开会话工具（投票/自动翻译/实时轮询/多选/导出）与 Telegram 原生管理操作"
                @click.stop="dialogActionMenuOpen = !dialogActionMenuOpen"
              >
                <span>{{ dialogActionBusy ? '处理中…' : '更多' }}</span>
                <ChevronDown class="h-3 w-3 opacity-70" />
              </button>
              <div
                v-if="dialogActionMenuOpen"
                class="fixed inset-0 z-20"
                @click="dialogActionMenuOpen = false"
              ></div>
              <div
                v-if="dialogActionMenuOpen"
                class="absolute right-0 z-30 mt-1 max-h-[75vh] w-52 overflow-y-auto rounded-[10px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-xl"
              >
                <div class="px-2.5 py-1 text-[10px] font-medium text-[var(--muted)]">会话工具与导出</div>
                <button
                  v-if="activeDialog.can_send && (activeDialog.dialog_type === 'group' || activeDialog.dialog_type === 'channel')"
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="dialogActionMenuOpen = false; openChatPollModal()"
                >
                  <span class="inline-flex items-center gap-1.5">
                    <Sparkles class="h-3.5 w-3.5 text-[var(--accent)]" />
                    发起原生投票 / 问答
                  </span>
                </button>
                <button
                  v-if="translateEnabled"
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="dialogActionMenuOpen = false; toggleAutoTranslateIncoming()"
                >
                  <span class="inline-flex items-center gap-1.5">
                    <Languages class="h-3.5 w-3.5 text-[var(--muted)]" />
                    外语来信自动译文
                  </span>
                  <span class="badge !py-0 !text-[10px]" :class="autoTranslateIncoming ? 'badge-green' : 'badge-gray'">
                    {{ autoTranslateIncoming ? '开' : '关' }}
                  </span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="dialogActionMenuOpen = false; livePoll = !livePoll"
                >
                  <span class="inline-flex items-center gap-1.5">
                    <Radio class="h-3.5 w-3.5 text-emerald-600" />
                    6 秒实时自动拉新
                  </span>
                  <span class="badge !py-0 !text-[10px]" :class="livePoll ? 'badge-green' : 'badge-gray'">
                    {{ livePoll ? '开' : '关' }}
                  </span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                  :disabled="messages.length === 0"
                  @click="dialogActionMenuOpen = false; multiSelectMsgs = !multiSelectMsgs; selectedMsgIds = new Set()"
                >
                  <span class="inline-flex items-center gap-1.5">
                    <CheckSquare class="h-3.5 w-3.5 text-[var(--muted)]" />
                    {{ multiSelectMsgs ? '退出消息多选模式' : '消息多选删/转发' }}
                  </span>
                </button>
                <div class="grid grid-cols-2 gap-1 px-1.5 py-1">
                  <button
                    type="button"
                    class="btn btn-xs justify-center"
                    :disabled="exportingMessages"
                    @click="dialogActionMenuOpen = false; exportCurrent('txt')"
                  >
                    <Download class="h-3 w-3" />
                    导出 TXT
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs justify-center"
                    :disabled="exportingMessages"
                    @click="dialogActionMenuOpen = false; exportCurrent('md')"
                  >
                    <Download class="h-3 w-3" />
                    导出 MD
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs justify-center"
                    :disabled="exportingMessages"
                    @click="dialogActionMenuOpen = false; exportCurrent('csv')"
                  >
                    <Download class="h-3 w-3" />
                    导出 CSV
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs justify-center"
                    :disabled="exportingMessages"
                    @click="dialogActionMenuOpen = false; exportCurrent('json')"
                  >
                    <Download class="h-3 w-3" />
                    导出 JSON
                  </button>
                </div>

                <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                <div class="px-2.5 py-1 text-[10px] font-medium text-[var(--muted)]">Telegram 原生操作</div>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="runDialogNativeAction(activeDialog.pinned ? 'unpin' : 'pin')"
                >
                  <span>{{ activeDialog.pinned ? '取消置顶对话' : '置顶此对话' }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="runDialogNativeAction(activeDialog.unread_count > 0 ? 'mark_read' : 'mark_unread')"
                >
                  <span>{{ activeDialog.unread_count > 0 ? '标记为已读' : '标记为未读' }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="runDialogNativeAction('clear_mentions_reactions')"
                >
                  <span>清空 @提及 / ❤反应红点</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="runDialogNativeAction(activeDialog.archived ? 'unarchive' : 'archive')"
                >
                  <span>{{ activeDialog.archived ? '移出归档' : '归档此对话' }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="runDialogNativeAction('mute')"
                >
                  <span>静音通知</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="runDialogNativeAction('unmute')"
                >
                  <span>取消静音</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  :disabled="unpinningAll"
                  @click="runUnpinAllMessages"
                >
                  <span>清空全部置顶消息</span>
                </button>
                <div
                  v-if="!activeDialog.is_official && activeDialog.dialog_id !== 777000"
                  class="my-1 border-t border-[var(--line-subtle)] px-2 pt-1.5 pb-1"
                >
                  <div class="mb-1 text-[10.5px] font-medium text-[var(--muted)]">
                    消息定时自毁（Auto-Delete）
                  </div>
                  <div class="grid grid-cols-4 gap-1">
                    <button
                      type="button"
                      class="rounded-[4px] border border-[var(--line)] bg-[var(--surface-alt)] px-1.5 py-1 text-center text-[11px] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]"
                      @click="runDialogNativeAction('ttl_off')"
                    >
                      关闭
                    </button>
                    <button
                      type="button"
                      class="rounded-[4px] border border-[var(--line)] bg-[var(--surface-alt)] px-1.5 py-1 text-center text-[11px] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]"
                      @click="runDialogNativeAction('ttl_1d')"
                    >
                      1 天
                    </button>
                    <button
                      type="button"
                      class="rounded-[4px] border border-[var(--line)] bg-[var(--surface-alt)] px-1.5 py-1 text-center text-[11px] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]"
                      @click="runDialogNativeAction('ttl_7d')"
                    >
                      7 天
                    </button>
                    <button
                      type="button"
                      class="rounded-[4px] border border-[var(--line)] bg-[var(--surface-alt)] px-1.5 py-1 text-center text-[11px] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]"
                      @click="runDialogNativeAction('ttl_30d')"
                    >
                      30 天
                    </button>
                  </div>
                </div>
                <template v-if="store.role !== 'support' && activeDialog.dialog_type === 'group'">
                  <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-500/10"
                    @click="runGroupPermissionPreset('lockdown')"
                  >
                    <span>全群禁言（防刷屏）</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-amber-700 hover:bg-amber-50 dark:text-amber-300 dark:hover:bg-amber-500/10"
                    @click="runGroupPermissionPreset('text_only')"
                  >
                    <span>仅限纯文字发言</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-emerald-700 hover:bg-emerald-50 dark:text-emerald-300 dark:hover:bg-emerald-500/10"
                    @click="runGroupPermissionPreset('open')"
                  >
                    <span>恢复全群自由发言</span>
                  </button>
                </template>
                <template v-if="activeDialog.dialog_type === 'private' && !activeDialog.is_official && activeDialog.dialog_id !== 777000">
                  <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-500/10"
                    @click="runDialogNativeAction('block')"
                  >
                    <span>Telegram 原生拉黑</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                    @click="runDialogNativeAction('unblock')"
                  >
                    <span>解除原生拉黑</span>
                  </button>
                </template>
              </div>
            </div>
          </div>
        </div>

        <!-- 私聊客户 CRM 档案直显条 + AI 摘要卡片 + 协同备注与定时回访栏 -->
        <DialogCrmPanel
          :account-id="selectedAccountId"
          :dialog="activeDialog"
          :dialog-note="activeDialogNote"
          :active-lead="activeLead"
          :intent-score="activeLeadIntentScore"
          :timeline-count="activeLeadTimelineCount"
          :recent-timeline="activeLeadRecentTimeline"
          :cross-touchpoints="activeLeadCrossTouchpoints"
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
          @timeline-updated="(p) => { activeLeadIntentScore = p.intentScore; activeLeadTimelineCount = p.timelineCount; activeLeadRecentTimeline = p.recentTimeline }"
          @handoff-role-inviter="handoffActiveCustomerToRoleInviter"
          @jump-account="jumpToOtherAccountDialog"
          @jump-bot="jumpToBotInboxThread"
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
                ref="msgSearchInputRef"
                v-model="msgQuery"
                class="input !bg-[var(--surface)] !py-1.5 !pl-8 !pr-7 !text-xs"
                placeholder="搜索该对话服务端历史关键词（回车查询，当前页自动高亮命中词）…"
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
            <div
              v-if="msgQuery.trim() && matchedSearchMsgIds.length > 0"
              class="inline-flex items-center gap-1 rounded-[6px] border border-amber-300/70 bg-amber-50/80 px-2 py-1 text-[11px] text-amber-800 dark:border-amber-500/35 dark:bg-amber-500/15 dark:text-amber-200"
            >
              <span class="tabular-nums font-medium">
                命中 {{ activeSearchMatchCursor + 1 }}/{{ matchedSearchMsgIds.length }}
              </span>
              <button
                type="button"
                class="rounded p-0.5 hover:bg-amber-200/60 dark:hover:bg-amber-500/25"
                title="上一条命中消息"
                @click="stepSearchMatch(-1)"
              >
                <ChevronUp class="h-3 w-3" />
              </button>
              <button
                type="button"
                class="rounded p-0.5 hover:bg-amber-200/60 dark:hover:bg-amber-500/25"
                title="下一条命中消息"
                @click="stepSearchMatch(1)"
              >
                <ChevronDown class="h-3 w-3" />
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

          <!-- Telegram 原生共享媒体库分类服务端直筛 (InputMessagesFilter*) -->
          <div class="flex flex-wrap items-center gap-1.5 text-[11px]">
            <span class="text-[var(--muted)]">共享媒体直筛：</span>
            <button
              v-for="opt in MEDIA_FILTER_OPTIONS"
              :key="opt.k"
              type="button"
              class="cursor-pointer rounded-full px-2.5 py-0.5 font-medium transition-colors"
              :class="
                mediaFilter === opt.k
                  ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                  : 'bg-[var(--surface)] text-[var(--ink-secondary)] hover:text-[var(--ink)]'
              "
              @click="selectMediaFilter(opt.k)"
            >
              <span>{{ opt.l }}</span>
              <span
                v-if="(getMediaFilterCount(opt.k) ?? 0) > 0"
                class="ml-1 inline-block rounded-full px-1.5 text-[10px] tabular-nums"
                :class="
                  mediaFilter === opt.k
                    ? 'bg-white/20 text-[var(--accent-ink)]'
                    : 'bg-[var(--surface-alt)] text-[var(--muted)]'
                "
              >
                {{ getMediaFilterCount(opt.k) }}
              </span>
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

        <!-- 消息多选批量删除工具条 -->
        <div
          v-if="multiSelectMsgs"
          class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--accent-soft)] px-4 py-2 text-xs"
        >
          <div class="flex items-center gap-2 font-medium text-[var(--ink)]">
            <span class="tabular-nums">已勾选 {{ selectedMsgIds.size }} 条消息</span>
            <button type="button" class="btn btn-xs" @click="toggleSelectAllLoadedMsgs">
              {{ selectedMsgIds.size === messages.length && messages.length > 0 ? '取消全选' : '全选当前 (≤100)' }}
            </button>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="batchDeletingMsgs || selectedMsgIds.size === 0"
              @click="openBatchForwardModal"
            >
              <Forward class="h-3 w-3" />
              批量转发 ({{ selectedMsgIds.size }})
            </button>
            <button
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="batchDeletingMsgs || selectedMsgIds.size === 0"
              @click="runBatchDeleteSelectedMsgs"
            >
              <Trash2 class="h-3 w-3" />
              {{ batchDeletingMsgs ? '删除中…' : `批量删除 (${selectedMsgIds.size})` }}
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="batchDeletingMsgs"
              @click="multiSelectMsgs = false; selectedMsgIds = new Set()"
            >
              取消
            </button>
          </div>
        </div>

        <!-- 置顶消息快速定位条（类似 Telegram 原生顶部置顶栏，点击循环定位至置顶消息 + 一键清空全部置顶） -->
        <div
          v-if="activePinnedMsg"
          class="flex w-full items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface)] px-4 py-2 text-xs"
        >
          <button
            type="button"
            class="flex min-w-0 flex-1 cursor-pointer items-center gap-2 text-left transition hover:opacity-80"
            title="点击定位至置顶消息（多条置顶时依次循环切换）"
            @click="cycleAndJumpPinned"
          >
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
          </button>
          <button
            type="button"
            class="btn btn-ghost btn-xs shrink-0 text-[11px] text-[var(--muted)] hover:text-rose-600"
            :disabled="unpinningAll"
            title="清空当前对话中的全部置顶消息"
            @click="runUnpinAllMessages"
          >
            {{ unpinningAll ? '清空中…' : '全部取消置顶' }}
          </button>
        </div>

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
                  multiSelectMsgs && selectedMsgIds.has(entry.msg.id) ? 'bg-[var(--accent-soft)] px-1.5 py-0.5' : '',
                ]"
                @click="multiSelectMsgs && toggleSelectMsg(entry.msg.id)"
              >
                <input
                  v-if="multiSelectMsgs"
                  type="checkbox"
                  class="mb-2 shrink-0 cursor-pointer"
                  :checked="selectedMsgIds.has(entry.msg.id)"
                  @click.stop="toggleSelectMsg(entry.msg.id)"
                />
                <!-- Incoming Sender Studio Avatar (only on first message in turn, spacer otherwise) -->
                <template v-if="!entry.msg.outgoing">
                  <EntityAvatar
                    v-if="entry.showSender"
                    :kind="entry.msg.sender_id === 777000 ? 'official' : 'user'"
                    :seed="entry.msg.sender_id || entry.msg.sender_name || entry.msg.id"
                    :alt="entry.msg.sender_name"
                    :title="entry.msg.sender_name"
                    size="sm"
                    class="mb-0.5"
                  />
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
                    v-if="buildMessagePostLink(entry.msg.id)"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]"
                    title="复制帖子链接 (t.me/...)"
                    @click="copyText(buildMessagePostLink(entry.msg.id))"
                  >
                    <Link2 class="h-3 w-3" />
                  </button>
                  <button
                    v-if="store.role !== 'support' && buildMessagePostLink(entry.msg.id)"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)]"
                    title="一键设为「批量转发群发」源帖"
                    @click="handoffMessageToBroadcast(entry.msg.id)"
                  >
                    <Megaphone class="h-3 w-3" />
                  </button>
                  <button
                    v-if="store.role !== 'support' && buildMessagePostLink(entry.msg.id)"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-amber-600 hover:bg-amber-50 dark:text-amber-400 dark:hover:bg-amber-500/15"
                    title="一键带入「帖子氛围组」点赞/刷浏览/评论"
                    @click="handoffMessageToEngage(entry.msg.id)"
                  >
                    <Flame class="h-3 w-3" />
                  </button>
                  <button
                    v-if="canSaveKbFaq && (entry.msg.text || '').trim().length >= 4"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-violet-600 hover:bg-violet-50 dark:text-violet-400 dark:hover:bg-violet-500/15"
                    title="将上条客户提问与本条回复一键沉淀为 AI 企业知识库 FAQ"
                    @click="openSaveHistoryReplyToKb(entry.msg)"
                  >
                    <Bookmark class="h-3 w-3" />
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

                  <!-- Interactive Native Telegram Poll / Quiz Card -->
                  <div
                    v-else-if="entry.msg.poll"
                    class="px-3.5 pt-2.5 pb-1"
                  >
                    <div
                      class="min-w-[240px] max-w-[340px] space-y-2 rounded-[6px] p-2.5 text-xs"
                      :class="
                        entry.msg.outgoing
                          ? 'bg-white/15 text-[var(--accent-ink)] dark:bg-black/20'
                          : 'border border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink)]'
                      "
                    >
                      <div class="flex items-start justify-between gap-2">
                        <div class="font-semibold leading-snug">{{ entry.msg.poll.question }}</div>
                        <span
                          class="shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium"
                          :class="
                            entry.msg.outgoing
                              ? 'bg-white/20 text-[var(--accent-ink)]'
                              : 'bg-[var(--surface)] text-[var(--muted)]'
                          "
                        >
                          {{
                            entry.msg.poll.closed
                              ? '已截止'
                              : entry.msg.poll.quiz
                                ? '问答'
                                : entry.msg.poll.multiple_choice
                                  ? '多选投票'
                                  : '投票'
                          }}
                        </span>
                      </div>
                      <div class="space-y-1.5">
                        <button
                          v-for="opt in entry.msg.poll.options"
                          :key="opt.option_b64"
                          type="button"
                          :disabled="
                            votingPollMsgId === entry.msg.id ||
                            entry.msg.poll.closed ||
                            (pollHasVoted(entry.msg) && !entry.msg.poll.multiple_choice)
                          "
                          class="relative block w-full overflow-hidden rounded-[5px] border px-2.5 py-1.5 text-left transition disabled:cursor-default"
                          :class="[
                            opt.correct
                              ? 'border-emerald-500/70 bg-emerald-500/15'
                              : opt.chosen || pollMultiDraft[entry.msg.id]?.includes(opt.option_b64)
                                ? entry.msg.outgoing
                                  ? 'border-white/70 bg-white/25'
                                  : 'border-[var(--accent)] bg-[var(--accent-soft)]'
                                : entry.msg.outgoing
                                  ? 'border-white/20 hover:bg-white/10'
                                  : 'border-[var(--line)] bg-[var(--surface)] hover:bg-[var(--surface-hover)]',
                          ]"
                          @click.stop="
                            entry.msg.poll.multiple_choice && !pollHasVoted(entry.msg)
                              ? toggleMultiPollDraft(entry.msg.id, opt.option_b64)
                              : !pollHasVoted(entry.msg) && !entry.msg.poll.closed
                                ? submitPollVote(entry.msg, [opt.option_b64])
                                : undefined
                          "
                        >
                          <div
                            v-if="pollHasVoted(entry.msg) || entry.msg.poll.closed || entry.msg.poll.total_voters > 0"
                            class="pointer-events-none absolute inset-y-0 left-0 transition-all duration-300"
                            :class="
                              opt.correct
                                ? 'bg-emerald-500/20'
                                : entry.msg.outgoing
                                  ? 'bg-white/15'
                                  : 'bg-[var(--accent)]/12'
                            "
                            :style="{ width: `${pollOptionPct(opt.voters, entry.msg.poll.total_voters)}%` }"
                          ></div>
                          <div class="relative flex items-center justify-between gap-2">
                            <span class="flex min-w-0 items-center gap-1.5">
                              <span v-if="opt.chosen" class="font-bold">✓</span>
                              <span
                                v-else-if="entry.msg.poll.multiple_choice && !pollHasVoted(entry.msg)"
                                class="inline-block h-3 w-3 shrink-0 rounded border"
                                :class="
                                  pollMultiDraft[entry.msg.id]?.includes(opt.option_b64)
                                    ? 'border-current bg-current opacity-80'
                                    : 'border-current opacity-40'
                                "
                              ></span>
                              <span class="break-words">{{ opt.text }}</span>
                            </span>
                            <span
                              v-if="pollHasVoted(entry.msg) || entry.msg.poll.closed || opt.voters > 0"
                              class="shrink-0 text-[10.5px] font-medium tabular-nums opacity-85"
                            >
                              {{ pollOptionPct(opt.voters, entry.msg.poll.total_voters) }}% ({{ opt.voters }})
                            </span>
                          </div>
                        </button>
                      </div>
                      <div
                        v-if="entry.msg.poll.solution"
                        class="rounded-[4px] px-2 py-1 text-[11px] leading-snug"
                        :class="
                          entry.msg.outgoing
                            ? 'bg-white/15 text-[var(--accent-ink)]'
                            : 'bg-emerald-50 text-emerald-800 dark:bg-emerald-500/15 dark:text-emerald-200'
                        "
                      >
                        解析：{{ entry.msg.poll.solution }}
                      </div>
                      <div class="flex items-center justify-between gap-2 text-[10.5px] opacity-80">
                        <span class="tabular-nums">
                          共 {{ entry.msg.poll.total_voters }} 人参与{{ entry.msg.poll.public_voters ? ' · 公开投票' : ' · 匿名' }}
                        </span>
                        <button
                          v-if="
                            entry.msg.poll.multiple_choice &&
                            !pollHasVoted(entry.msg) &&
                            !entry.msg.poll.closed &&
                            (pollMultiDraft[entry.msg.id]?.length || 0) > 0
                          "
                          type="button"
                          class="rounded px-2 py-0.5 font-semibold underline hover:opacity-100"
                          :disabled="votingPollMsgId === entry.msg.id"
                          @click.stop="submitPollVote(entry.msg, pollMultiDraft[entry.msg.id] || [])"
                        >
                          {{ votingPollMsgId === entry.msg.id ? '提交中…' : `提交投票 (${pollMultiDraft[entry.msg.id]?.length})` }}
                        </button>
                        <button
                          v-else-if="pollHasVoted(entry.msg) && !entry.msg.poll.quiz && !entry.msg.poll.closed"
                          type="button"
                          class="underline hover:opacity-100"
                          :disabled="votingPollMsgId === entry.msg.id"
                          @click.stop="submitPollVote(entry.msg, [])"
                        >
                          {{ votingPollMsgId === entry.msg.id ? '处理中…' : '撤销投票' }}
                        </button>
                      </div>
                    </div>
                  </div>

                  <!-- Other non-downloadable media tags (contact / geo / webpage) -->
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
                      <template v-if="msgQuery.trim()">
                        <template v-for="(seg, sIdx) in splitSearchHighlight(entry.msg.text, msgQuery)" :key="sIdx">
                          <mark
                            v-if="seg.hit"
                            class="rounded-[3px] px-0.5 font-medium"
                            :class="
                              entry.msg.outgoing
                                ? 'bg-amber-300 text-slate-950'
                                : 'bg-amber-200/90 text-slate-950 dark:bg-amber-400/35 dark:text-amber-100'
                            "
                          >{{ seg.text }}</mark>
                          <template v-else>{{ seg.text }}</template>
                        </template>
                      </template>
                      <template v-else>{{ entry.msg.text }}</template>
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
                    <!-- 频道帖子评论区快捷直达按钮（messages.getDiscussionMessage / getReplies） -->
                    <div
                      v-if="
                        entry.msg.has_comments ||
                        (entry.msg.replies_count && entry.msg.replies_count > 0) ||
                        activeDialog.dialog_type === 'channel'
                      "
                      class="mt-1.5 border-t pt-1.5"
                      :class="entry.msg.outgoing ? 'border-white/20' : 'border-[var(--line-subtle)]'"
                    >
                      <button
                        type="button"
                        class="inline-flex items-center gap-1 text-[11.5px] font-medium transition hover:underline"
                        :class="entry.msg.outgoing ? 'text-[var(--accent-ink)]' : 'text-[var(--accent)]'"
                        @click="openPostComments(entry.msg)"
                      >
                        <MessageSquare class="h-3 w-3" />
                        <span>
                          {{
                            entry.msg.replies_count && entry.msg.replies_count > 0
                              ? `查看/回复评论 (${entry.msg.replies_count})`
                              : '查看/回复帖子评论区'
                          }}
                        </span>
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
                  <button
                    v-if="buildMessagePostLink(entry.msg.id)"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]"
                    title="复制帖子链接 (t.me/...)"
                    @click="copyText(buildMessagePostLink(entry.msg.id))"
                  >
                    <Link2 class="h-3 w-3" />
                  </button>
                  <button
                    v-if="store.role !== 'support' && buildMessagePostLink(entry.msg.id)"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--accent)]"
                    title="一键设为「批量转发群发」源帖"
                    @click="handoffMessageToBroadcast(entry.msg.id)"
                  >
                    <Megaphone class="h-3 w-3" />
                  </button>
                  <button
                    v-if="store.role !== 'support' && buildMessagePostLink(entry.msg.id)"
                    type="button"
                    class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-amber-600 hover:bg-amber-50 dark:text-amber-400 dark:hover:bg-amber-500/15"
                    title="一键带入「帖子氛围组」点赞/刷浏览/评论"
                    @click="handoffMessageToEngage(entry.msg.id)"
                  >
                    <Flame class="h-3 w-3" />
                  </button>
                  <!-- 超级群广告治理菜单：禁言 24h / 永久禁言 / 封禁踢出 / 封禁并删消息 -->
                  <div
                    v-if="
                      store.role !== 'support' &&
                      activeDialog.dialog_type === 'group' &&
                      entry.msg.sender_id &&
                      entry.msg.sender_id !== 777000
                    "
                    class="relative"
                  >
                    <button
                      type="button"
                      class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] bg-[var(--surface)] text-amber-600 hover:bg-amber-50 hover:text-amber-700 disabled:opacity-45 dark:text-amber-400 dark:hover:bg-amber-500/15"
                      :disabled="moderatingMsgId !== null"
                      title="超级群管：禁言 / 封禁踢出该发言者（需管理员权限）"
                      @click.stop="modMenuMsgId = modMenuMsgId === entry.msg.id ? null : entry.msg.id"
                    >
                      <Shield class="h-3 w-3" />
                    </button>
                    <div
                      v-if="modMenuMsgId === entry.msg.id"
                      class="fixed inset-0 z-20"
                      @click="modMenuMsgId = null"
                    ></div>
                    <div
                      v-if="modMenuMsgId === entry.msg.id"
                      class="absolute bottom-7 left-0 z-30 w-44 overflow-hidden rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
                    >
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center rounded-[5px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                        @click="moderateMessageSender(entry.msg, 'mute_24h', false)"
                      >
                        禁言 24 小时
                      </button>
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center rounded-[5px] px-2.5 py-1.5 text-left text-amber-700 hover:bg-amber-50 dark:text-amber-300 dark:hover:bg-amber-500/10"
                        @click="moderateMessageSender(entry.msg, 'mute_forever', false)"
                      >
                        永久禁言
                      </button>
                      <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center rounded-[5px] px-2.5 py-1.5 text-left text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-500/10"
                        @click="moderateMessageSender(entry.msg, 'ban', false)"
                      >
                        永久封禁踢出
                      </button>
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center rounded-[5px] px-2.5 py-1.5 text-left font-medium text-rose-700 hover:bg-rose-50 dark:text-rose-300 dark:hover:bg-rose-500/10"
                        @click="moderateMessageSender(entry.msg, 'ban', true)"
                      >
                        封禁踢出并删此消息
                      </button>
                    </div>
                  </div>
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

        <!-- Telegram 原生待发定时消息队列抽屉 -->
        <div
          v-if="showScheduledDrawer && scheduledMessages.length > 0"
          class="border-t border-amber-300/70 bg-amber-50/75 px-4 py-2.5 text-xs dark:border-amber-500/35 dark:bg-amber-500/10"
        >
          <div class="mb-1.5 flex items-center justify-between gap-2">
            <span class="flex items-center gap-1.5 font-semibold text-amber-900 dark:text-amber-100">
              <Clock class="h-3.5 w-3.5 text-amber-600 dark:text-amber-300" />
              Telegram 服务端待发定时队列（{{ scheduledMessages.length }} 条）
            </span>
            <div class="flex items-center gap-1.5">
              <button
                type="button"
                class="btn btn-ghost btn-xs"
                :disabled="loadingScheduled"
                @click="loadScheduledMessages(false)"
              >
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingScheduled }" />
                刷新
              </button>
              <button type="button" class="btn btn-ghost btn-xs" @click="showScheduledDrawer = false">
                收起
              </button>
            </div>
          </div>
          <div class="max-h-36 space-y-1 overflow-y-auto">
            <div
              v-for="sm in scheduledMessages"
              :key="sm.id"
              class="flex items-center justify-between gap-2 rounded-[5px] border border-amber-200/80 bg-[var(--surface)] px-2.5 py-1.5 dark:border-amber-500/25"
            >
              <div class="min-w-0 flex-1">
                <div class="flex items-center gap-2 text-[11px]">
                  <span class="mono font-semibold text-amber-700 dark:text-amber-300 tabular-nums">
                    ⏰ {{ sm.date }}
                  </span>
                  <span v-if="sm.media_label" class="badge badge-gray !py-0 !text-[10px]">
                    {{ sm.media_label }}
                  </span>
                </div>
                <div class="mt-0.5 truncate text-[11.5px] text-[var(--ink)]">
                  {{ sm.text || sm.media_label || '（媒体消息）' }}
                </div>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="sendingScheduledId === sm.id || deletingScheduledId === sm.id"
                  title="跳过等待，立即将此条定时消息发给对方"
                  @click="sendScheduledNow(sm)"
                >
                  <Send class="h-3 w-3" />
                  {{ sendingScheduledId === sm.id ? '发送中…' : '立即发送' }}
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-xs"
                  :disabled="deletingScheduledId === sm.id || sendingScheduledId === sm.id"
                  title="取消并删除该条待发定时消息"
                  @click="cancelScheduledMessage(sm)"
                >
                  <Trash2 class="h-3 w-3" />
                  {{ deletingScheduledId === sm.id ? '取消中…' : '撤回定时' }}
                </button>
              </div>
            </div>
          </div>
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
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[15px] font-semibold text-[var(--ink)]">编辑已发送消息 (#{{ editingMsg.id }})</h3>
          <select
            v-model="editingMsgParseMode"
            class="input !w-auto !py-1 text-[11px]"
            :disabled="editingMsgBusy"
            title="选择编辑后正文的富文本解析格式"
          >
            <option value="plain">纯文本</option>
            <option value="markdown">Markdown</option>
            <option value="html">HTML</option>
          </select>
        </div>
        <textarea
          v-model="editingMsgText"
          rows="4"
          class="textarea text-xs"
          placeholder="输入修改后的消息文本…（Ctrl/⌘ + Enter 快速保存）"
          @keydown.ctrl.enter.prevent="(e) => { if (!e.isComposing && e.keyCode !== 229) submitEditOwnMessage() }"
          @keydown.meta.enter.prevent="(e) => { if (!e.isComposing && e.keyCode !== 229) submitEditOwnMessage() }"
        ></textarea>
        <div
          v-if="editingMsgHtmlWarning"
          class="flex items-center justify-between gap-2 rounded-lg border border-amber-300/70 bg-amber-50/90 px-2.5 py-1.5 text-[11px] text-amber-800 dark:border-amber-700/60 dark:bg-amber-950/35 dark:text-amber-300"
        >
          <span>HTML 排版提示：{{ editingMsgHtmlWarning }}</span>
          <button
            type="button"
            class="shrink-0 font-medium underline hover:opacity-80"
            @click="editingMsgParseMode = 'plain'"
          >
            改用纯文本
          </button>
        </div>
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
            :disabled="editingMsgBusy || !editingMsgText.trim() || editingMsgText.trim().length > 4096 || Boolean(editingMsgHtmlWarning)"
            @click="submitEditOwnMessage"
          >
            {{ editingMsgBusy ? '保存中…' : '确认修改' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 单条或批量多选消息站内转发弹窗 -->
    <MessageForwardModal
      :open="Boolean(forwardingMsg) || batchForwardIds.length > 0"
      :account-id="selectedAccountId"
      :account-label="activeAccountLabel || selectedAccountId"
      :from-dialog="activeDialog"
      :message="forwardingMsg"
      :batch-msg-ids="batchForwardIds"
      :cached-dialogs="loadedDialogsAccountId === selectedAccountId ? dialogs : []"
      @forwarded="multiSelectMsgs = false; selectedMsgIds = new Set(); batchForwardIds = []"
      @close="forwardingMsg = null; batchForwardIds = []"
    />

    <!-- 频道帖子评论区抽屉弹窗（查看讨论区留言 + 直接评论回复 + 一键私聊评论者） -->
    <div
      v-if="commentsModalMsg && activeDialog"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!sendingComment && (commentsModalMsg = null)"
    >
      <div class="modal-panel flex max-h-[82vh] w-full max-w-xl flex-col overflow-hidden">
        <div class="flex items-start justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="min-w-0">
            <h3 class="flex items-center gap-1.5 text-[14.5px] font-semibold text-[var(--ink)]">
              <MessageSquare class="h-4 w-4 text-[var(--accent)]" />
              <span>频道帖子评论区 · #{{ commentsModalMsg.id }}</span>
              <span v-if="commentsThread" class="badge badge-blue !py-0 !text-[10.5px] tabular-nums">
                {{ commentsThread.total_count }} 条
              </span>
            </h3>
            <p class="mt-0.5 truncate text-xs text-[var(--muted)]">
              {{ commentsThread?.discussion_title ? `关联讨论群：${commentsThread.discussion_title}` : activeDialog.title }}
              <template v-if="commentsModalMsg.text"> · “{{ commentsModalMsg.text.slice(0, 60) }}”</template>
            </p>
          </div>
          <button
            type="button"
            class="btn btn-ghost btn-xs shrink-0"
            @click="commentsModalMsg = null"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="flex-1 space-y-2.5 overflow-y-auto px-5 py-3.5 text-xs">
          <div v-if="loadingComments" class="py-10 text-center text-[var(--muted)]">
            正在实时拉取帖子评论讨论区…
          </div>
          <div
            v-else-if="commentsError"
            class="rounded-[6px] border border-rose-200 bg-rose-50 px-3.5 py-3 text-rose-700 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-300"
          >
            {{ commentsError }}
          </div>
          <div
            v-else-if="!commentsThread || commentsThread.comments.length === 0"
            class="py-10 text-center text-[var(--muted)]"
          >
            该帖子下暂无评论，可在下方抢先发一条评论互动
          </div>
          <template v-else>
            <div
              v-for="c in commentsThread.comments"
              :key="c.id"
              class="rounded-[8px] border border-[var(--line-subtle)] p-3"
              :class="c.outgoing ? 'bg-[var(--accent-soft)]/50' : 'bg-[var(--surface-alt)]'"
            >
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="font-semibold text-[var(--ink)]">{{ c.sender_name }}</span>
                  <span v-if="c.sender_username" class="mono text-[11px] text-[var(--accent)]">@{{ c.sender_username }}</span>
                  <span v-if="c.outgoing" class="badge badge-blue !py-0 !text-[10px]">我</span>
                </div>
                <div class="flex items-center gap-1.5">
                  <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ c.date }}</span>
                  <button
                    type="button"
                    class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                    @click="commentReplyTo = c"
                  >
                    回复
                  </button>
                  <button
                    v-if="c.sender_username && !c.outgoing"
                    type="button"
                    class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-[var(--accent)]"
                    title="直接切换至与该评论用户的 1 对 1 私聊"
                    @click="dmCommentAuthor(c.sender_username)"
                  >
                    私聊TA
                  </button>
                </div>
              </div>
              <div v-if="c.media_label" class="mt-1 text-[11px] text-[var(--muted)]">[{{ c.media_label }}]</div>
              <div class="mt-1 whitespace-pre-wrap break-words text-[12.5px] text-[var(--ink)]">
                {{ c.text || '(非文本媒体评论)' }}
              </div>
            </div>
          </template>
        </div>

        <div
          v-if="!commentsError && !loadingComments"
          class="space-y-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3"
        >
          <div
            v-if="commentReplyTo"
            class="flex items-center justify-between gap-2 rounded bg-[var(--surface)] px-2.5 py-1 text-[11px] text-[var(--ink-secondary)]"
          >
            <span class="truncate">正在回复 {{ commentReplyTo.sender_name }}：{{ commentReplyTo.text.slice(0, 50) }}</span>
            <button type="button" class="text-[var(--muted)] hover:text-[var(--ink)]" @click="commentReplyTo = null">
              <X class="h-3 w-3" />
            </button>
          </div>
          <div class="flex items-center gap-2">
            <input
              v-model="commentInput"
              class="input flex-1 !bg-[var(--surface)] !py-1.5 text-xs"
              placeholder="输入评论内容，按 Enter 直接发送至该帖评论区…"
              @keydown.enter.prevent="submitPostComment"
            />
            <button
              type="button"
              class="btn btn-primary btn-xs shrink-0"
              :disabled="sendingComment || !commentInput.trim()"
              @click="submitPostComment"
            >
              <Send class="h-3 w-3" />
              {{ sendingComment ? '发送中…' : '发评论' }}
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- 群组/频道原生投票发送弹窗 -->
    <div
      v-if="showPollModal && activeDialog"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!sendingChatPoll && (showPollModal = false)"
    >
      <div class="modal-panel w-full max-w-lg space-y-3.5 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">发起 Telegram 原生投票</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">目标：{{ activeDialog.title }}</p>
          </div>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="sendingChatPoll"
            @click="showPollModal = false"
          >
            <X class="h-4 w-4" />
          </button>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">投票问题（最多 255 字）</label>
          <input v-model="chatPollQuestion" maxlength="255" class="input" placeholder="输入投票问题…" />
        </div>
        <div class="space-y-1.5">
          <div class="flex items-center justify-between text-xs">
            <span class="font-medium text-[var(--ink-secondary)]">
              选项（2–10 项{{ chatPollQuiz ? '，勾选正确答案' : '' }}）
            </span>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="chatPollOptions.length >= 10"
              @click="addChatPollOption"
            >
              + 添加选项 ({{ chatPollOptions.length }}/10)
            </button>
          </div>
          <div v-for="(_opt, idx) in chatPollOptions" :key="idx" class="flex items-center gap-2">
            <input
              v-if="chatPollQuiz"
              type="radio"
              name="chat_poll_correct"
              :checked="chatPollCorrect === idx"
              @change="chatPollCorrect = idx"
            />
            <span class="mono w-5 text-center text-[11px] text-[var(--muted)]">{{ idx + 1 }}.</span>
            <input
              v-model="chatPollOptions[idx]"
              maxlength="100"
              class="input flex-1 !py-1.5 text-xs"
              :placeholder="`选项 ${idx + 1}`"
            />
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="chatPollOptions.length <= 2"
              @click="removeChatPollOption(idx)"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
        </div>
        <div class="flex flex-wrap items-center gap-3.5 text-xs text-[var(--ink-secondary)]">
          <label v-if="activeDialog.dialog_type !== 'channel'" class="flex cursor-pointer items-center gap-1.5">
            <input v-model="chatPollPublic" type="checkbox" />
            <span>公开投票人</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5" :class="chatPollQuiz ? 'opacity-50' : ''">
            <input v-model="chatPollMultiple" type="checkbox" :disabled="chatPollQuiz" />
            <span>允许多选</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5 font-medium text-[var(--accent)]">
            <input v-model="chatPollQuiz" type="checkbox" />
            <span>知识问答（Quiz）</span>
          </label>
        </div>
        <div v-if="chatPollQuiz">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">答案解析（选填，最多 200 字）</label>
          <input v-model="chatPollSolution" maxlength="200" class="input text-xs" placeholder="答题后显示的解析提示…" />
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button type="button" class="btn btn-sm" :disabled="sendingChatPoll" @click="showPollModal = false">
            取消
          </button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="sendingChatPoll" @click="submitChatPoll">
            <Send class="h-3.5 w-3.5" />
            {{ sendingChatPoll ? '发送中…' : '立即发起投票' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 一键沉淀实战回复至 AI 企业知识库弹窗 -->
    <div
      v-if="kbModalOpen"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
      @click.self="!kbSaving && (kbModalOpen = false)"
    >
      <div class="w-full max-w-lg space-y-3 rounded-[12px] border border-[var(--line)] bg-[var(--surface)] p-5 text-xs shadow-2xl">
        <div class="flex items-center justify-between">
          <div class="flex items-center gap-1.5 text-sm font-semibold text-[var(--ink)]">
            <Bookmark class="h-4 w-4 text-violet-600 dark:text-violet-400" />
            <span>沉淀实战问答至 AI 企业知识库</span>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" :disabled="kbSaving" @click="kbModalOpen = false">
            <X class="h-3.5 w-3.5" />
          </button>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">FAQ 标题 / 典型客户提问</label>
          <input v-model="kbTitle" maxlength="120" class="input text-xs" placeholder="例如：支持哪些付款方式及开票流程？" />
        </div>
        <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">知识库分类</label>
            <input v-model="kbCategory" maxlength="40" class="input text-xs" placeholder="客服实战沉淀" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">检索关键词（逗号分隔）</label>
            <input v-model="kbKeywordsText" class="input text-xs" placeholder="付款, 报价, 售后" />
          </div>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">标准解答正文</label>
          <textarea v-model="kbContent" rows="5" class="textarea text-xs" placeholder="供自动回复与 AI 拟稿复用的标准解答…"></textarea>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button type="button" class="btn btn-sm" :disabled="kbSaving" @click="kbModalOpen = false">取消</button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="kbSaving" @click="submitHistoryReplyToKb">
            <Sparkles class="h-3.5 w-3.5" />
            {{ kbSaving ? '保存中…' : '存入 AI 知识库' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 全屏图片灯箱预览 -->
    <MediaLightbox :item="lightbox" @close="lightbox = null" />
  </div>
</template>
