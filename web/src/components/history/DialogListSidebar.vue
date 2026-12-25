<script setup lang="ts">
/**
 * 历史消息页左侧对话列表侧边栏组件。
 *
 * 支持双模式切换：
 * 1. 「单号会话」：选择单个账号、按 @用户名快速发起新私聊、五分类筛选（全部/私聊/群聊/频道/官方）、归档开关；
 * 2. 「全号聚合收件箱」：并发扫描多账号未读私聊与 777000 官方验证码，按时间倒序汇总，点击卡片即刻切号并打开回复窗口。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  ArrowRightLeft,
  ArrowUpDown,
  Bell,
  Bookmark,
  CheckCheck,
  CheckSquare,
  Clock,
  Copy,
  Folder,
  Inbox,
  KeyRound,
  Pin,
  RefreshCw,
  Search,
  Shield,
  Shuffle,
  UserCheck,
  UserPlus,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  isAccountUnavailable,
  type DialogFolderInfo,
  type DialogNoteRecord,
  type DialogSummary,
  type GlobalSearchHit,
  type UnifiedInboxItem,
} from '../../api/client'
import { askConfirm, store, toast } from '../../stores/app'
import { getChatDraft } from '../../composables/useChatDrafts'
import AppSelect from '../AppSelect.vue'
import InboxHandoverModal from './InboxHandoverModal.vue'
import {
  dialogAvatarClass,
  dialogTypeLabel,
  initialsOf,
  shortTime,
} from '../../utils/chatFormat'

type DialogFilter = 'all' | 'private' | 'group' | 'channel' | 'bot'
type SidebarMode = 'single' | 'inbox'

const props = defineProps<{
  selectedAccountId: string
  sidebarMode: SidebarMode
  inboxTriggerSeq: number
  dialogs: DialogSummary[]
  dialogCounts: { all: number; private: number; group: number; channel: number; bot: number }
  activeDialogId: number | null
  dialogNotesMap?: Record<string, DialogNoteRecord>
  loading: boolean
  error: string
}>()

const emit = defineEmits<{
  (e: 'update:selectedAccountId', id: string): void
  (e: 'update:sidebarMode', mode: SidebarMode): void
  (e: 'refresh'): void
  (e: 'select-dialog', dialog: DialogSummary): void
  (e: 'select-inbox-item', item: UnifiedInboxItem): void
  (e: 'dialog-resolved', dialog: DialogSummary): void
  (e: 'notes-updated', notes: DialogNoteRecord[]): void
  (e: 'dialogs-marked-read', dialogIds: number[]): void
  (e: 'inbox-item-marked-read', payload: { accountId: string; dialogId: number }): void
}>()

const dialogFilter = ref<DialogFilter>('all')
const dialogSearch = ref('')
const showArchived = ref(true)
const showNewChat = ref(false)
const newChatUsername = ref('')
const resolvingChat = ref(false)
const openingSavedMessages = ref(false)
const markingAllRead = ref(false)
const markingAllInboxRead = ref(false)
const markingOneKeys = ref<Set<string>>(new Set())

const savedDialogInList = computed(() => props.dialogs.find((d) => d.is_self) || null)
const isActiveSavedMessages = computed(() =>
  Boolean(savedDialogInList.value && props.activeDialogId === savedDialogInList.value.dialog_id),
)

const unreadCountInCurrentFilter = computed(() =>
  props.dialogs.filter(
    (d) =>
      d.unread_count > 0 &&
      (dialogFilter.value === 'all' || d.dialog_type === dialogFilter.value),
  ).length,
)

async function handleMarkAllReadInScope() {
  if (!props.selectedAccountId || markingAllRead.value) return
  const unreadCnt = unreadCountInCurrentFilter.value
  if (unreadCnt === 0) {
    return toast('当前分类下没有未读对话', 'info')
  }
  const scopeLabelMap: Record<DialogFilter, string> = {
    all: '全部会话',
    private: '私聊',
    group: '群聊',
    channel: '频道',
    bot: '官方 / Bot',
  }
  const scopeLabel = scopeLabelMap[dialogFilter.value]
  const ok = await askConfirm({
    title: `一键清空「${scopeLabel}」未读红点？`,
    message: `即将把当前账号「${scopeLabel}」中 ${unreadCnt} 个未读对话在 Telegram 服务端批量标记为已读（单批最多 100 条）。确认继续？`,
    confirmText: `全部标已读 (${Math.min(unreadCnt, 100)})`,
  })
  if (!ok) return
  markingAllRead.value = true
  try {
    const res = await api.markAllDialogsRead(props.selectedAccountId, {
      scope: dialogFilter.value,
      limit: 100,
    })
    if (res.marked_dialog_ids?.length) {
      emit('dialogs-marked-read', res.marked_dialog_ids)
    }
    toast(res.message || `已清理 ${res.marked_count} 个未读对话`, 'success')
  } catch (e: any) {
    toast(e?.message || '批量标记已读失败', 'error')
  } finally {
    markingAllRead.value = false
  }
}

// Telegram 原生聊天文件夹（Dialog Filters）筛选
const accountFolders = ref<DialogFolderInfo[]>([])
const canManageFolders = computed(() => store.role === 'admin' || store.role === 'operator')
const showFolderComposer = ref(false)
const savingFolder = ref(false)
const deletingFolderId = ref<number | null>(null)
const newFolderTitle = ref('')
const newFolderContacts = ref(true)
const newFolderNonContacts = ref(true)
const newFolderGroups = ref(false)
const newFolderBroadcasts = ref(false)
const newFolderBots = ref(false)
const newFolderExcludeRead = ref(false)
const newFolderExcludeMuted = ref(false)
const newFolderExcludeArchived = ref(true)

function applyFolderPreset(kind: 'unread_dm' | 'groups' | 'channels' | 'bots') {
  newFolderContacts.value = false
  newFolderNonContacts.value = false
  newFolderGroups.value = false
  newFolderBroadcasts.value = false
  newFolderBots.value = false
  newFolderExcludeRead.value = false
  newFolderExcludeMuted.value = false
  newFolderExcludeArchived.value = true
  if (kind === 'unread_dm') {
    newFolderTitle.value = '未读私聊'
    newFolderContacts.value = true
    newFolderNonContacts.value = true
    newFolderExcludeRead.value = true
  } else if (kind === 'groups') {
    newFolderTitle.value = '工作群组'
    newFolderGroups.value = true
  } else if (kind === 'channels') {
    newFolderTitle.value = '订阅频道'
    newFolderBroadcasts.value = true
  } else {
    newFolderTitle.value = '机器人'
    newFolderBots.value = true
  }
}

async function submitSaveDialogFolder() {
  const accId = props.selectedAccountId
  if (!accId || savingFolder.value) return
  const title = newFolderTitle.value.trim()
  if (!title || title.length > 12) return toast('请输入 1–12 字符的文件夹名称', 'error')
  if (
    !(
      newFolderContacts.value ||
      newFolderNonContacts.value ||
      newFolderGroups.value ||
      newFolderBroadcasts.value ||
      newFolderBots.value
    )
  ) {
    return toast('请至少勾选一种会话类型', 'error')
  }
  savingFolder.value = true
  try {
    const res = await api.saveAccountDialogFolder(accId, {
      title,
      contacts: newFolderContacts.value,
      non_contacts: newFolderNonContacts.value,
      groups: newFolderGroups.value,
      broadcasts: newFolderBroadcasts.value,
      bots: newFolderBots.value,
      exclude_muted: newFolderExcludeMuted.value,
      exclude_read: newFolderExcludeRead.value,
      exclude_archived: newFolderExcludeArchived.value,
    })
    accountFolders.value = res.folders || []
    showFolderComposer.value = false
    newFolderTitle.value = ''
    toast(res.message || `已创建原生文件夹「${title}」`, 'success')
  } catch (e: any) {
    toast(e?.message || '创建 Telegram 原生文件夹失败', 'error')
  } finally {
    savingFolder.value = false
  }
}

async function handleDeleteDialogFolder(folder: DialogFolderInfo) {
  const accId = props.selectedAccountId
  if (!accId || deletingFolderId.value !== null || folder.is_chatlist) return
  if (!window.confirm(`确定从该 Telegram 账号删除原生聊天文件夹「${folder.title}」？（仅删除分类文件夹，不删除聊天记录）`)) {
    return
  }
  deletingFolderId.value = folder.id
  try {
    const res = await api.deleteAccountDialogFolder(accId, folder.id)
    accountFolders.value = res.folders || []
    if (activeFolderId.value === folder.id) activeFolderId.value = null
    toast(res.message || `已移除文件夹「${folder.title}」`, 'success')
  } catch (e: any) {
    toast(e?.message || '删除文件夹失败', 'error')
  } finally {
    deletingFolderId.value = null
  }
}
const activeFolderId = ref<number | null>(null)
let foldersLoadSeq = 0

// 跨全号所有会话的 Telegram 服务端全文消息检索（messages.searchGlobal）
const globalSearchMode = ref(false)
const globalSearchLoading = ref(false)
const globalSearchHits = ref<GlobalSearchHit[]>([])
const globalSearchDoneQuery = ref('')
let globalSearchSeq = 0

async function runGlobalMessageSearch() {
  const accId = props.selectedAccountId
  const q = dialogSearch.value.trim()
  if (!accId) return
  if (!q) return toast('请输入要跨会话搜索的关键词', 'info')
  const seq = ++globalSearchSeq
  globalSearchLoading.value = true
  try {
    const scope: 'all' | 'private' | 'group' | 'channel' =
      dialogFilter.value === 'private' ||
      dialogFilter.value === 'group' ||
      dialogFilter.value === 'channel'
        ? dialogFilter.value
        : 'all'
    const res = await api.searchAccountMessagesGlobal(accId, { q, scope, limit: 40 })
    if (isUnmounted || seq !== globalSearchSeq || props.selectedAccountId !== accId) return
    globalSearchHits.value = res.hits || []
    globalSearchDoneQuery.value = res.query
  } catch (e: any) {
    if (!isUnmounted && seq === globalSearchSeq) {
      toast(e?.message || '全号历史消息检索失败', 'error')
    }
  } finally {
    if (seq === globalSearchSeq) globalSearchLoading.value = false
  }
}

function openGlobalSearchHit(hit: GlobalSearchHit) {
  const existing = props.dialogs.find((d) => d.dialog_id === hit.dialog_id)
  if (existing) {
    emit('select-dialog', existing)
    return
  }
  const synthetic: DialogSummary = {
    dialog_id: hit.dialog_id,
    access_hash: hit.access_hash,
    dialog_type: hit.dialog_type,
    peer_kind: hit.peer_kind,
    title: hit.dialog_title,
    username: hit.dialog_username,
    phone: '',
    is_bot: hit.dialog_type === 'bot',
    is_official: hit.dialog_id === 777000,
    is_self: false,
    unread_count: 0,
    pinned: false,
    archived: false,
    can_send: hit.dialog_type !== 'channel',
    last_message_id: hit.msg_id,
    last_message_text: hit.text,
    last_message_time: hit.date,
    last_message_ts: hit.date_ts,
  }
  emit('select-dialog', synthetic)
}

watch(
  () => props.selectedAccountId,
  () => {
    globalSearchSeq++
    globalSearchMode.value = false
    globalSearchLoading.value = false
    globalSearchHits.value = []
    globalSearchDoneQuery.value = ''
  },
)

async function loadAccountFolders(accountId: string) {
  const seq = ++foldersLoadSeq
  activeFolderId.value = null
  accountFolders.value = []
  if (!accountId) return
  try {
    const res = await api.listAccountDialogFolders(accountId)
    if (isUnmounted || seq !== foldersLoadSeq || props.selectedAccountId !== accountId) return
    accountFolders.value = res.folders || []
  } catch {
    if (!isUnmounted && seq === foldersLoadSeq) accountFolders.value = []
  }
}

watch(
  () => [props.selectedAccountId, props.sidebarMode] as const,
  ([accId, mode]) => {
    if (mode === 'single' && accId) {
      void loadAccountFolders(accId)
    } else if (!accId) {
      foldersLoadSeq++
      accountFolders.value = []
      activeFolderId.value = null
    }
  },
  { immediate: true },
)

function dialogMatchesFolder(d: DialogSummary, f: DialogFolderInfo): boolean {
  if (f.pinned_peer_ids.includes(d.dialog_id) || f.include_peer_ids.includes(d.dialog_id)) {
    return true
  }
  if (f.is_chatlist) return false
  if (f.exclude_peer_ids.includes(d.dialog_id)) return false
  if (f.exclude_archived && d.archived) return false
  if (f.exclude_read && d.unread_count <= 0) return false
  if (d.dialog_type === 'group' && f.groups) return true
  if (d.dialog_type === 'channel' && f.broadcasts) return true
  if (d.dialog_type === 'bot' && f.bots) return true
  if (d.dialog_type === 'private' && (f.contacts || f.non_contacts)) return true
  return false
}

const activeFolder = computed(
  () => accountFolders.value.find((f) => f.id === activeFolderId.value) || null,
)

const folderCounts = computed(() => {
  const m = new Map<number, number>()
  for (const f of accountFolders.value) {
    let cnt = 0
    for (const d of props.dialogs) {
      if (dialogMatchesFolder(d, f)) cnt += 1
    }
    m.set(f.id, cnt)
  }
  return m
})

// 全号聚合收件箱状态
const inboxItems = ref<UnifiedInboxItem[]>([])
const inboxLoading = ref(false)
const inboxError = ref('')
const inboxUnreadOnly = ref(false)
const inboxPrivateOnly = ref(true)
const inboxTagFilter = ref('')
const inboxClaimFilter = ref<'all' | 'unread' | 'unclaimed' | 'mine' | 'followup'>('all')
const inboxSortMode = ref<'newest' | 'sla_wait'>('newest')
const autoAssigning = ref(false)
const handoverOpen = ref(false)
const inboxBatchMode = ref(false)
const inboxSelectedKeys = ref<Set<string>>(new Set())
const inboxBatchBusy = ref(false)
const nowEpochSec = ref(Math.floor(Date.now() / 1000))
let slaTickTimer: ReturnType<typeof setInterval> | null = null
const inboxPollSecs = ref<number>(readStoredPollSecs())
const inboxAutoPoll = computed(() => inboxPollSecs.value > 0)
const inboxSoundEnabled = ref<boolean>(readStoredBool('tg_inbox_sound', false))
const inboxSearch = ref('')
const inboxScanned = ref(0)
const inboxEligibleTotal = ref(0)
const inboxFailed = ref<{ phone: string; error: string }[]>([])
const inboxTotalUnread = ref(0)
const inboxLoadedOnce = ref(false)
let inboxPollTimer: ReturnType<typeof setInterval> | null = null
let lastInboxSnapshotKeys = new Set<string>()
let sharedAudioCtx: AudioContext | null = null
const BASE_DOC_TITLE = 'TG-Hub · 电报运营控制台'

function readStoredBool(key: string, fallback: boolean): boolean {
  try {
    const v = localStorage.getItem(key)
    if (v === '1') return true
    if (v === '0') return false
    return fallback
  } catch {
    return fallback
  }
}

function readStoredPollSecs(): number {
  try {
    const raw = Number(localStorage.getItem('tg_inbox_poll_secs'))
    if ([0, 20, 30, 60].includes(raw)) return raw
    return 30
  } catch {
    return 30
  }
}

function syncDocumentTitleUnread(unread: number) {
  document.title = unread > 0 ? `(${unread > 99 ? '99+' : unread}) ${BASE_DOC_TITLE}` : BASE_DOC_TITLE
}

const availableAccountTags = computed(() => {
  const counts = new Map<string, number>()
  for (const a of store.accounts) {
    if (isAccountUnavailable(a.status)) continue
    for (const t of a.tags || []) {
      counts.set(t, (counts.get(t) || 0) + 1)
    }
  }
  return Array.from(counts.entries()).sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
})

/** 复用单一 AudioContext 播放清脆双音节提示音，防止反复创建上下文触发浏览器 6 实例上限。 */
function playSubtleChime() {
  try {
    const AudioCtx = window.AudioContext || (window as any).webkitAudioContext
    if (!AudioCtx) return
    if (!sharedAudioCtx || sharedAudioCtx.state === 'closed') {
      sharedAudioCtx = new AudioCtx()
    }
    if (sharedAudioCtx.state === 'suspended') {
      void sharedAudioCtx.resume().catch(() => {})
    }
    const ctx = sharedAudioCtx
    const now = ctx.currentTime
    // C6 (1046.5Hz) -> E6 (1318.5Hz) 轻柔双音叮咚
    const notes: [number, number, number][] = [
      [1046.5, now, 0.11],
      [1318.5, now + 0.095, 0.16],
    ]
    for (const [freq, start, dur] of notes) {
      const osc = ctx.createOscillator()
      const gain = ctx.createGain()
      osc.type = 'sine'
      osc.frequency.setValueAtTime(freq, start)
      gain.gain.setValueAtTime(0.001, start)
      gain.gain.linearRampToValueAtTime(0.055, start + 0.015)
      gain.gain.exponentialRampToValueAtTime(0.001, start + dur)
      osc.connect(gain)
      gain.connect(ctx.destination)
      osc.start(start)
      osc.stop(start + dur + 0.01)
    }
  } catch {
    // 忽略浏览器自动播放策略限制
  }
}

function noteForDialog(accountId: string, dialogId: number): DialogNoteRecord | undefined {
  return props.dialogNotesMap?.[`${accountId}:${dialogId}`]
}

function parseFollowUpEpoch(raw?: string): number | null {
  const s = (raw || '').trim()
  if (!s) return null
  const normalized = s.includes('T') ? s : s.replace(' ', 'T')
  const ms = Date.parse(normalized)
  return Number.isNaN(ms) ? null : Math.floor(ms / 1000)
}

function isFollowUpDue(raw?: string): boolean {
  const ts = parseFollowUpEpoch(raw)
  return ts !== null && ts <= nowEpochSec.value
}

function shortFollowUpLabel(raw?: string): string {
  const s = (raw || '').trim().replace('T', ' ')
  return s.length >= 16 ? s.slice(5, 16) : s
}

function slaWaitInfo(item: UnifiedInboxItem): {
  mins: number
  label: string
  level: 'critical' | 'warn' | 'none'
} {
  if (item.unread_count <= 0 || item.last_message_ts <= 0 || item.is_official) {
    return { mins: 0, label: '', level: 'none' }
  }
  const mins = Math.max(0, Math.floor((nowEpochSec.value - item.last_message_ts) / 60))
  const label =
    mins >= 120
      ? `${Math.floor(mins / 60)}h+`
      : mins >= 60
        ? `${Math.floor(mins / 60)}h${mins % 60}m`
        : `${mins}m`
  const level = mins >= 30 ? 'critical' : mins >= 10 ? 'warn' : 'none'
  return { mins, label, level }
}

const dialogFilterTabs = computed<{ key: DialogFilter; label: string; count: number }[]>(() => [
  { key: 'all', label: '全部', count: props.dialogCounts.all },
  { key: 'private', label: '私聊', count: props.dialogCounts.private },
  { key: 'group', label: '群聊', count: props.dialogCounts.group },
  { key: 'channel', label: '频道', count: props.dialogCounts.channel },
  { key: 'bot', label: '官方', count: props.dialogCounts.bot },
])

const filteredDialogs = computed(() => {
  const q = dialogSearch.value.trim().toLowerCase()
  const folder = activeFolder.value
  return props.dialogs.filter((d) => {
    if (folder && !dialogMatchesFolder(d, folder)) return false
    if (!showArchived.value && d.archived) return false
    if (dialogFilter.value !== 'all' && d.dialog_type !== dialogFilter.value) return false
    if (!q) return true
    return (
      d.title.toLowerCase().includes(q) ||
      d.username.toLowerCase().includes(q) ||
      d.phone.toLowerCase().includes(q) ||
      String(d.dialog_id).includes(q) ||
      d.last_message_text.toLowerCase().includes(q)
    )
  })
})

const inboxClaimCounts = computed(() => {
  let unread = 0
  let unclaimed = 0
  let mine = 0
  let followup = 0
  let slaCritical = 0
  const meLower = (store.username || '').trim().toLowerCase()
  for (const item of inboxItems.value) {
    if (item.unread_count > 0 || item.otp_code) unread += 1
    const dn = noteForDialog(item.account_id, item.dialog_id)
    const assignee = (dn?.assignee || '').trim()
    if (!assignee) unclaimed += 1
    else if (meLower && assignee.toLowerCase() === meLower) mine += 1
    if (dn?.follow_up_at?.trim()) followup += 1
    if (slaWaitInfo(item).level === 'critical') slaCritical += 1
  }
  return { all: inboxItems.value.length, unread, unclaimed, mine, followup, slaCritical }
})

const filteredInbox = computed(() => {
  const q = inboxSearch.value.trim().toLowerCase()
  const meLower = (store.username || '').trim().toLowerCase()
  const list = inboxItems.value.filter((item) => {
    const dn = noteForDialog(item.account_id, item.dialog_id)
    const assignee = (dn?.assignee || '').trim()
    if (inboxClaimFilter.value === 'unread' && item.unread_count === 0 && !item.otp_code) {
      return false
    }
    if (inboxClaimFilter.value === 'unclaimed' && assignee) return false
    if (inboxClaimFilter.value === 'mine' && (!meLower || assignee.toLowerCase() !== meLower)) return false
    if (inboxClaimFilter.value === 'followup' && !dn?.follow_up_at?.trim()) return false
    if (!q) return true
    return (
      item.title.toLowerCase().includes(q) ||
      item.username.toLowerCase().includes(q) ||
      String(item.dialog_id).includes(q) ||
      item.account_phone.toLowerCase().includes(q) ||
      item.account_label.toLowerCase().includes(q) ||
      item.last_message_text.toLowerCase().includes(q) ||
      assignee.toLowerCase().includes(q) ||
      (dn?.note || '').toLowerCase().includes(q) ||
      (item.otp_code && item.otp_code.includes(q))
    )
  })
  if (inboxSortMode.value === 'sla_wait') {
    return [...list].sort((a, b) => {
      const dnA = noteForDialog(a.account_id, a.dialog_id)
      const dnB = noteForDialog(b.account_id, b.dialog_id)
      const dueA = isFollowUpDue(dnA?.follow_up_at) ? 1 : 0
      const dueB = isFollowUpDue(dnB?.follow_up_at) ? 1 : 0
      if (dueA !== dueB) return dueB - dueA
      const unreadA = a.unread_count > 0 && !a.is_official ? 1 : 0
      const unreadB = b.unread_count > 0 && !b.is_official ? 1 : 0
      if (unreadA !== unreadB) return unreadB - unreadA
      if (unreadA === 1) {
        // 未读客户按等待最久（last_message_ts 越小）优先置顶
        return (a.last_message_ts || 0) - (b.last_message_ts || 0)
      }
      return (b.last_message_ts || 0) - (a.last_message_ts || 0)
    })
  }
  return list
})

const filteredUnclaimedCount = computed(
  () =>
    filteredInbox.value.filter((it) => !noteForDialog(it.account_id, it.dialog_id)?.assignee).length,
)

function inboxItemKey(it: UnifiedInboxItem): string {
  return `${it.account_id}:${it.dialog_id}`
}

const visibleSelectedInboxItems = computed(() =>
  filteredInbox.value.filter((it) => inboxSelectedKeys.value.has(inboxItemKey(it))),
)
const allVisibleInboxSelected = computed(
  () =>
    filteredInbox.value.length > 0 &&
    filteredInbox.value.every((it) => inboxSelectedKeys.value.has(inboxItemKey(it))),
)

function toggleInboxBatchMode() {
  inboxBatchMode.value = !inboxBatchMode.value
  if (!inboxBatchMode.value) {
    inboxSelectedKeys.value = new Set()
  }
}

function toggleInboxSelect(it: UnifiedInboxItem) {
  const key = inboxItemKey(it)
  const next = new Set(inboxSelectedKeys.value)
  if (next.has(key)) next.delete(key)
  else next.add(key)
  inboxSelectedKeys.value = next
}

function toggleSelectAllVisibleInbox() {
  const next = new Set(inboxSelectedKeys.value)
  if (allVisibleInboxSelected.value) {
    for (const it of filteredInbox.value) next.delete(inboxItemKey(it))
  } else {
    for (const it of filteredInbox.value.slice(0, 50)) next.add(inboxItemKey(it))
  }
  inboxSelectedKeys.value = next
}

const filteredUnreadInboxItems = computed(() =>
  filteredInbox.value.filter((it) => it.unread_count > 0),
)

function syncInboxItemUnread(accountId: string, dialogId: number, nextUnread: number) {
  const safeNext = Math.max(0, Math.floor(Number(nextUnread) || 0))
  let delta = 0
  for (const it of inboxItems.value) {
    if (it.account_id === accountId && it.dialog_id === dialogId) {
      delta += safeNext - (it.unread_count || 0)
      it.unread_count = safeNext
    }
  }
  if (delta !== 0) {
    inboxTotalUnread.value = Math.max(0, inboxTotalUnread.value + delta)
    syncDocumentTitleUnread(inboxTotalUnread.value)
  }
}

async function markSingleInboxItemRead(item: UnifiedInboxItem, e: MouseEvent) {
  e.stopPropagation()
  if (item.unread_count <= 0) return
  const key = inboxItemKey(item)
  if (markingOneKeys.value.has(key)) return
  const nextBusy = new Set(markingOneKeys.value)
  nextBusy.add(key)
  markingOneKeys.value = nextBusy
  try {
    await api.markDialogRead(item.account_id, item.dialog_id, item.access_hash)
    syncInboxItemUnread(item.account_id, item.dialog_id, 0)
    emit('inbox-item-marked-read', { accountId: item.account_id, dialogId: item.dialog_id })
    toast(`已将「${item.title}」标为已读`, 'success')
  } catch (err: any) {
    toast(err?.message || '标记已读失败', 'error')
  } finally {
    const done = new Set(markingOneKeys.value)
    done.delete(key)
    markingOneKeys.value = done
  }
}

async function markSingleDialogRead(d: DialogSummary, e: MouseEvent) {
  e.stopPropagation()
  if (!props.selectedAccountId || d.unread_count <= 0) return
  const reqAcc = props.selectedAccountId
  const key = `${reqAcc}:${d.dialog_id}`
  if (markingOneKeys.value.has(key)) return
  const nextBusy = new Set(markingOneKeys.value)
  nextBusy.add(key)
  markingOneKeys.value = nextBusy
  try {
    await api.markDialogRead(reqAcc, d.dialog_id, d.access_hash)
    syncInboxItemUnread(reqAcc, d.dialog_id, 0)
    emit('dialogs-marked-read', [d.dialog_id])
    toast(`已将「${d.title}」标为已读`, 'success')
  } catch (err: any) {
    toast(err?.message || '标记已读失败', 'error')
  } finally {
    const done = new Set(markingOneKeys.value)
    done.delete(key)
    markingOneKeys.value = done
  }
}

async function markAllVisibleInboxRead() {
  if (markingAllInboxRead.value || inboxBatchBusy.value) return
  const unreadTargets = filteredUnreadInboxItems.value.slice(0, 50)
  if (unreadTargets.length === 0) return toast('当前列表没有未读对话', 'info')
  const totalUnreadRows = filteredUnreadInboxItems.value.length
  const ok = await askConfirm({
    title: '一键将聚合收件箱未读标为已读',
    message: `即将把当前列表中 ${unreadTargets.length} 条未读对话${totalUnreadRows > 50 ? `（共 ${totalUnreadRows} 条，单批最多处理 50 条）` : ''}在 Telegram 服务端标记为已读。确认继续？`,
    confirmText: `确认标已读 (${unreadTargets.length})`,
  })
  if (!ok) return
  markingAllInboxRead.value = true
  try {
    const res = await api.batchInboxAction({
      action: 'mark_read',
      items: unreadTargets.map((it) => ({
        account_id: it.account_id,
        dialog_id: it.dialog_id,
        access_hash: it.access_hash,
      })),
    })
    if (res.succeeded_items?.length) {
      for (const done of res.succeeded_items) {
        syncInboxItemUnread(done.account_id, done.dialog_id, 0)
        emit('inbox-item-marked-read', { accountId: done.account_id, dialogId: done.dialog_id })
      }
    }
    toast(
      `已标记 ${res.succeeded} 条对话为已读${res.failed > 0 ? `（失败 ${res.failed} 条）` : ''}`,
      res.failed > 0 ? 'info' : 'success',
    )
  } catch (err: any) {
    toast(err?.message || '批量标记已读失败', 'error')
  } finally {
    markingAllInboxRead.value = false
  }
}

async function runInboxBatchAction(action: 'mark_read' | 'claim' | 'resolve') {
  if (inboxBatchBusy.value) return
  const targets = visibleSelectedInboxItems.value.slice(0, 50)
  if (targets.length === 0) return toast('请先勾选要批量处理的对话', 'info')
  inboxBatchBusy.value = true
  try {
    const res = await api.batchInboxAction({
      action,
      items: targets.map((it) => ({
        account_id: it.account_id,
        dialog_id: it.dialog_id,
        access_hash: it.access_hash,
      })),
    })
    if (res.updated_notes?.length) {
      emit('notes-updated', res.updated_notes)
    }
    if (action === 'mark_read' && res.succeeded_items?.length) {
      for (const done of res.succeeded_items) {
        syncInboxItemUnread(done.account_id, done.dialog_id, 0)
        emit('inbox-item-marked-read', { accountId: done.account_id, dialogId: done.dialog_id })
      }
    }
    const actionLabel =
      action === 'mark_read' ? '标记已读' : action === 'claim' ? '认领给我' : '标记已解决'
    toast(
      `已批量${actionLabel} ${res.succeeded} 条对话${res.failed > 0 ? `（失败 ${res.failed} 条）` : ''}`,
      res.failed > 0 ? 'info' : 'success',
    )
    inboxSelectedKeys.value = new Set()
    inboxBatchMode.value = false
  } catch (e: any) {
    toast(e.message || '批量处理收件箱失败', 'error')
  } finally {
    inboxBatchBusy.value = false
  }
}

async function runRoundRobinAutoAssign() {
  if (autoAssigning.value) return
  const targets = filteredInbox.value
    .filter((it) => !noteForDialog(it.account_id, it.dialog_id)?.assignee)
    .slice(0, 200)
    .map((it) => ({ account_id: it.account_id, dialog_id: it.dialog_id }))
  if (targets.length === 0) {
    toast('当前列表下没有待认领对话可派单', 'info')
    return
  }
  autoAssigning.value = true
  try {
    const res = await api.autoAssignInbox({ items: targets })
    if (res.updated_notes?.length) {
      emit('notes-updated', res.updated_notes)
    }
    const detail = Object.entries(res.breakdown || {})
      .map(([agent, cnt]) => `@${agent}×${cnt}`)
      .join('、')
    toast(
      res.assigned > 0
        ? `已均衡派发 ${res.assigned} 条待认领对话${detail ? `（${detail}）` : ''}`
        : '所有对话已被认领，无需派单',
      'success',
    )
  } catch (e: any) {
    toast(e.message || '一键均衡派单失败', 'error')
  } finally {
    autoAssigning.value = false
  }
}

let inboxPendingReload = false
let inboxReqGen = 0
let isUnmounted = false

async function loadUnifiedInbox(silent = false) {
  if (isUnmounted) return
  if (store.accounts.length === 0) {
    inboxItems.value = []
    inboxScanned.value = 0
    inboxEligibleTotal.value = 0
    inboxFailed.value = []
    inboxTotalUnread.value = 0
    syncDocumentTitleUnread(0)
    return
  }
  if (inboxLoading.value) {
    if (!silent) {
      inboxReqGen += 1
      inboxPendingReload = true
    }
    return
  }
  const gen = ++inboxReqGen
  inboxLoading.value = true
  if (!silent) inboxError.value = ''
  try {
    const res = await api.unifiedInbox({
      unread_only: inboxUnreadOnly.value,
      private_only: inboxPrivateOnly.value,
      tag: inboxTagFilter.value || undefined,
      limit_per_account: 40,
    })
    if (isUnmounted || gen !== inboxReqGen) return
    const prevLoaded = inboxLoadedOnce.value
    const nextKeys = new Set<string>()
    const freshItems: UnifiedInboxItem[] = []
    for (const item of res.items) {
      if (item.unread_count > 0 || item.otp_code) {
        const sig = `${item.account_id}:${item.dialog_id}:${item.last_message_id}`
        nextKeys.add(sig)
        if (prevLoaded && !lastInboxSnapshotKeys.has(sig)) {
          freshItems.push(item)
        }
      }
    }
    lastInboxSnapshotKeys = nextKeys

    inboxItems.value = res.items
    inboxScanned.value = res.scanned_accounts
    inboxEligibleTotal.value = res.total_eligible_accounts ?? res.scanned_accounts
    inboxFailed.value = res.failed_accounts
    inboxTotalUnread.value = res.total_unread
    inboxLoadedOnce.value = true
    syncDocumentTitleUnread(res.total_unread)

    if (silent && freshItems.length > 0 && inboxSoundEnabled.value) {
      playSubtleChime()
      if ('Notification' in window && Notification.permission === 'granted') {
        const first = freshItems[0]
        const title = first.otp_code
          ? `收到验证码 ${first.otp_code} · ${first.account_label}`
          : `新消息 · ${first.title}`
        const body = first.otp_code
          ? `来自 777000 官方通知（共 ${res.total_unread} 条未读）`
          : `${first.account_label}：${(first.last_message_text || '新媒体消息').slice(0, 72)}${
              freshItems.length > 1 ? `（另有 ${freshItems.length - 1} 条新会话）` : ''
            }`
        try {
          const notif = new Notification(title, { body, tag: 'tg-hub-inbox-alert' })
          notif.onclick = () => {
            window.focus()
            notif.close()
          }
        } catch {
          // ignore notification error
        }
      }
    }
  } catch (e: any) {
    if (!isUnmounted && !silent && gen === inboxReqGen) {
      inboxError.value = e.message || '加载全号聚合收件箱失败'
      toast(inboxError.value, 'error')
    }
  } finally {
    inboxLoading.value = false
    if (!isUnmounted && inboxPendingReload && props.sidebarMode === 'inbox') {
      inboxPendingReload = false
      void loadUnifiedInbox(false)
    }
  }
}

function toggleSoundAlert() {
  inboxSoundEnabled.value = !inboxSoundEnabled.value
  try {
    localStorage.setItem('tg_inbox_sound', inboxSoundEnabled.value ? '1' : '0')
  } catch {
    // ignore
  }
  if (inboxSoundEnabled.value && 'Notification' in window && Notification.permission === 'default') {
    Notification.requestPermission().catch(() => {})
  }
  if (inboxSoundEnabled.value) {
    playSubtleChime()
    toast('已开启新消息提示音与后台桌面弹窗提醒', 'info')
  } else {
    toast('已静音新消息提醒', 'info')
  }
}

function restartInboxPollTimer() {
  if (inboxPollTimer) {
    clearInterval(inboxPollTimer)
    inboxPollTimer = null
  }
  if (inboxPollSecs.value <= 0) return
  inboxPollTimer = setInterval(() => {
    // 允许切到后台标签页时持续巡检，这样桌面弹窗通知才能真正及时弹出
    if (props.sidebarMode === 'inbox' && inboxAutoPoll.value && !inboxLoading.value) {
      void loadUnifiedInbox(true)
    }
  }, inboxPollSecs.value * 1000)
}

watch(inboxPollSecs, (secs) => {
  try {
    localStorage.setItem('tg_inbox_poll_secs', String(secs))
  } catch {
    // ignore
  }
  restartInboxPollTimer()
})

// 初始挂载若直接进入聚合模式则仅拉取一次，并启动可配置周期的静默自动巡检定时器
onMounted(() => {
  if (store.historyOpenFollowUp) {
    inboxClaimFilter.value = 'followup'
    inboxSortMode.value = 'sla_wait'
    store.historyOpenFollowUp = false
  }
  if (props.sidebarMode === 'inbox' && !inboxLoadedOnce.value) {
    loadUnifiedInbox(false)
  }
  restartInboxPollTimer()
  slaTickTimer = setInterval(() => {
    nowEpochSec.value = Math.floor(Date.now() / 1000)
  }, 30_000)
})

onBeforeUnmount(() => {
  isUnmounted = true
  inboxPendingReload = false
  if (inboxPollTimer) {
    clearInterval(inboxPollTimer)
    inboxPollTimer = null
  }
  if (slaTickTimer) {
    clearInterval(slaTickTimer)
    slaTickTimer = null
  }
  if (sharedAudioCtx && sharedAudioCtx.state !== 'closed') {
    void sharedAudioCtx.close().catch(() => {})
  }
  sharedAudioCtx = null
  syncDocumentTitleUnread(0)
})

watch(
  () => props.sidebarMode,
  (mode) => {
    if (mode === 'inbox' && !inboxLoadedOnce.value) {
      loadUnifiedInbox(false)
    }
  },
)

watch(
  () => store.historyOpenFollowUp,
  (flag) => {
    if (!flag) return
    inboxClaimFilter.value = 'followup'
    inboxSortMode.value = 'sla_wait'
    store.historyOpenFollowUp = false
  },
)

watch(
  () => props.inboxTriggerSeq,
  (seq) => {
    if (seq > 0 && props.sidebarMode === 'inbox') {
      loadUnifiedInbox(false)
    }
  },
)

watch(
  () => store.accounts,
  (list) => {
    if (inboxItems.value.length === 0) return
    const validIds = new Set(list.map((a) => a.id))
    const pruned = inboxItems.value.filter((item) => validIds.has(item.account_id))
    if (pruned.length !== inboxItems.value.length) {
      inboxItems.value = pruned
      const nextUnread = pruned.reduce((sum, it) => sum + (it.unread_count || 0), 0)
      inboxTotalUnread.value = nextUnread
      if (props.sidebarMode === 'inbox') {
        syncDocumentTitleUnread(nextUnread)
      }
    }
  },
)

watch(availableAccountTags, (tags) => {
  if (
    inboxTagFilter.value &&
    inboxTagFilter.value !== '__untagged__' &&
    !tags.some(([tg]) => tg === inboxTagFilter.value)
  ) {
    inboxTagFilter.value = ''
  }
})

watch([inboxUnreadOnly, inboxPrivateOnly, inboxTagFilter], () => {
  if (props.sidebarMode === 'inbox') {
    loadUnifiedInbox(false)
  }
})

async function copyOtp(code: string, e: MouseEvent) {
  e.stopPropagation()
  try {
    await navigator.clipboard.writeText(code)
    toast(`验证码 ${code} 已复制`, 'success')
  } catch {
    toast('复制失败，请手动选中', 'error')
  }
}

/** 通过 @用户名或 t.me 链接解析目标对话并通知父组件直接打开。 */
async function startNewChatByUsername() {
  const reqAccId = props.selectedAccountId
  if (!reqAccId || resolvingChat.value) return
  const u = newChatUsername.value.trim()
  if (!u) return toast('请输入目标 @用户名、t.me 链接、+国际手机号或 me（收藏夹）', 'error')
  resolvingChat.value = true
  try {
    const res = await api.resolveAccountDialog(reqAccId, u)
    if (isUnmounted || props.selectedAccountId !== reqAccId) return
    newChatUsername.value = ''
    showNewChat.value = false
    emit('dialog-resolved', res.dialog)
    toast(`已打开与 ${res.dialog.title} 的对话`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e.message || '查找用户失败', 'error')
  } finally {
    resolvingChat.value = false
  }
}

/** 一键直达当前选中账号的 Telegram「收藏夹 (Saved Messages)」云端备忘录。 */
async function openSavedMessages() {
  const reqAccId = props.selectedAccountId
  if (!reqAccId || openingSavedMessages.value) return
  if (savedDialogInList.value) {
    emit('select-dialog', savedDialogInList.value)
    return
  }
  openingSavedMessages.value = true
  try {
    const res = await api.resolveAccountDialog(reqAccId, 'me')
    if (isUnmounted || props.selectedAccountId !== reqAccId) return
    emit('dialog-resolved', res.dialog)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '打开收藏夹失败', 'error')
  } finally {
    openingSavedMessages.value = false
  }
}

/** 供父级收件箱键盘快捷键（Alt+↑ / Alt+↓）在当前筛选对话列表中快速切换上下条对话。 */
function stepDialog(delta: -1 | 1): boolean {
  if (props.sidebarMode === 'inbox') {
    const list = filteredInbox.value
    if (list.length === 0) return false
    const idx = list.findIndex(
      (it) => it.account_id === props.selectedAccountId && it.dialog_id === props.activeDialogId,
    )
    const nextIdx =
      idx < 0
        ? delta > 0
          ? 0
          : list.length - 1
        : (idx + delta + list.length) % list.length
    emit('select-inbox-item', list[nextIdx])
    return true
  }
  const list = filteredDialogs.value
  if (list.length === 0) return false
  const idx = list.findIndex((d) => d.dialog_id === props.activeDialogId)
  const nextIdx =
    idx < 0
      ? delta > 0
        ? 0
        : list.length - 1
      : (idx + delta + list.length) % list.length
  emit('select-dialog', list[nextIdx])
  return true
}

defineExpose({ stepDialog, syncInboxItemUnread })
</script>

<template>
  <section class="card flex min-h-[420px] flex-col overflow-hidden lg:col-span-4 lg:h-full">
    <div class="space-y-2.5 border-b border-[var(--line-subtle)] p-3.5">
      <!-- 模式切换：单号完整会话 vs 全号聚合收件箱 -->
      <div class="segmented w-full">
        <button
          type="button"
          class="segmented-btn flex-1 whitespace-nowrap !py-1.5 !text-xs"
          :class="{ 'segmented-btn-active': props.sidebarMode === 'single' }"
          @click="emit('update:sidebarMode', 'single')"
        >
          单号会话
        </button>
        <button
          type="button"
          class="segmented-btn flex-1 whitespace-nowrap !py-1.5 !text-xs"
          :class="{ 'segmented-btn-active': props.sidebarMode === 'inbox' }"
          @click="emit('update:sidebarMode', 'inbox')"
        >
          <span class="inline-flex items-center justify-center gap-1 whitespace-nowrap">
            <Inbox class="h-3.5 w-3.5 shrink-0" />
            聚合收件箱
            <span
              v-if="inboxTotalUnread > 0"
              class="tabular-nums rounded-[4px] bg-[var(--accent)] px-1.5 py-0.5 text-[10px] font-semibold leading-none text-[var(--accent-ink)]"
            >
              {{ inboxTotalUnread > 99 ? '99+' : inboxTotalUnread }}
            </span>
          </span>
        </button>
      </div>

      <!-- 模式 A：单号会话头部控件 -->
      <template v-if="props.sidebarMode === 'single'">
        <div class="flex items-center gap-1.5">
          <AppSelect
            :model-value="selectedAccountId"
            :options="store.accounts.map((a) => ({ value: a.id, label: `${accountLabel(a)} (${a.status})` }))"
            placeholder="选择 Telegram 账号…"
            empty-text="暂无已接入账号，请先在账号管理中导入或登录"
            size="sm"
            class="min-w-0 flex-1"
            @update:model-value="emit('update:selectedAccountId', $event)"
          />
          <button
            class="btn btn-sm shrink-0 !px-2.5"
            :class="showNewChat ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
            :disabled="!selectedAccountId"
            title="按 @用户名、+国际手机号或 me（收藏夹）发起新会话"
            @click="showNewChat = !showNewChat"
          >
            <UserPlus class="h-3.5 w-3.5" />
          </button>
          <button
            class="btn btn-sm shrink-0 !px-2.5"
            :class="isActiveSavedMessages ? '!bg-amber-100 !text-amber-800 dark:!bg-amber-500/20 dark:!text-amber-200' : ''"
            :disabled="!selectedAccountId || openingSavedMessages"
            title="一键打开当前账号的 Telegram 收藏夹 (Saved Messages) 云端备忘录"
            @click="openSavedMessages"
          >
            <Bookmark class="h-3.5 w-3.5" :class="{ 'animate-pulse': openingSavedMessages }" />
          </button>
          <button
            class="btn btn-sm shrink-0 !px-2.5"
            :disabled="!selectedAccountId || loading || markingAllRead || unreadCountInCurrentFilter === 0"
            :title="
              unreadCountInCurrentFilter > 0
                ? `一键将当前分类下 ${unreadCountInCurrentFilter} 个未读对话标为已读`
                : '当前分类暂无未读对话'
            "
            @click="handleMarkAllReadInScope"
          >
            <CheckCheck class="h-3.5 w-3.5" :class="{ 'animate-pulse text-[var(--accent)]': markingAllRead }" />
          </button>
          <button
            class="btn btn-sm shrink-0 !px-2.5"
            :disabled="!selectedAccountId || loading"
            title="刷新对话列表"
            @click="emit('refresh')"
          >
            <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': loading }" />
          </button>
        </div>

        <div v-if="showNewChat" class="flex items-center gap-1.5 rounded-[6px] bg-[var(--accent-soft)] p-1.5">
          <input
            v-model="newChatUsername"
            class="input flex-1 !bg-[var(--surface)] !py-1 !text-xs mono"
            placeholder="输入 @用户名 / +86138... / me(收藏夹) 回车直达…"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); startNewChatByUsername() } }"
            @keydown.escape.stop="(e) => { if (!e.isComposing && !resolvingChat) showNewChat = false }"
          />
          <button
            type="button"
            class="btn btn-accent btn-xs shrink-0"
            :disabled="resolvingChat"
            @click="startNewChatByUsername"
          >
            {{ resolvingChat ? '查找中…' : '直达' }}
          </button>
        </div>

        <div class="grid grid-cols-5 gap-1 rounded-[6px] bg-[var(--surface-alt)] p-1">
          <button
            v-for="tab in dialogFilterTabs"
            :key="tab.key"
            type="button"
            class="flex cursor-pointer flex-col items-center justify-center rounded-[4px] py-1 text-center transition-colors"
            :class="
              dialogFilter === tab.key
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]'
            "
            @click="dialogFilter = tab.key"
          >
            <span class="text-[11.5px] font-semibold leading-tight">{{ tab.label }}</span>
            <span class="tabular-nums mt-0.5 text-[10px] leading-none opacity-75">{{ tab.count }}</span>
          </button>
        </div>

        <!-- Telegram 原生聊天文件夹分组快捷筛选与新建/删除管理 -->
        <div
          v-if="accountFolders.length > 0 || (canManageFolders && props.selectedAccountId)"
          class="space-y-1.5"
        >
          <div class="flex items-center gap-1 overflow-x-auto pb-0.5 text-[11px]">
            <button
              v-if="accountFolders.length > 0"
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1 rounded-full border px-2 py-0.5 font-medium transition"
              :class="
                activeFolderId === null
                  ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]'
                  : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeFolderId = null"
            >
              <Folder class="h-3 w-3" />
              <span>全部</span>
            </button>
            <div
              v-for="f in accountFolders"
              :key="f.id"
              class="inline-flex shrink-0 items-center rounded-full border transition"
              :class="
                activeFolderId === f.id
                  ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]'
                  : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-[var(--line)] hover:text-[var(--ink)]'
              "
            >
              <button
                type="button"
                class="inline-flex cursor-pointer items-center gap-1 px-2 py-0.5 font-medium"
                :title="f.is_chatlist ? `共享文件夹：${f.title}` : `Telegram 原生文件夹：${f.title}`"
                @click="activeFolderId = activeFolderId === f.id ? null : f.id"
              >
                <span v-if="f.emoticon">{{ f.emoticon }}</span>
                <span>{{ f.title }}</span>
                <span class="tabular-nums opacity-70">{{ folderCounts.get(f.id) || 0 }}</span>
              </button>
              <button
                v-if="canManageFolders && !f.is_chatlist"
                type="button"
                class="pr-1.5 text-[var(--muted)] hover:text-rose-500"
                :disabled="deletingFolderId === f.id"
                title="从 Telegram 删除此文件夹"
                @click.stop="handleDeleteDialogFolder(f)"
              >
                <X class="h-2.5 w-2.5" />
              </button>
            </div>
            <button
              v-if="canManageFolders && props.selectedAccountId"
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-0.5 rounded-full border border-dashed border-[var(--line)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--muted)] hover:border-[var(--accent)] hover:text-[var(--accent)]"
              title="在 Telegram 服务端新建原生聊天分组文件夹 (messages.updateDialogFilter)"
              @click="showFolderComposer = !showFolderComposer"
            >
              <span>{{ showFolderComposer ? '收起' : '+ 文件夹' }}</span>
            </button>
          </div>

          <div
            v-if="showFolderComposer && canManageFolders"
            class="space-y-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2 text-[11px]"
          >
            <div class="flex flex-wrap items-center gap-1">
              <span class="text-[10px] text-[var(--muted)]">快捷预设:</span>
              <button type="button" class="btn btn-xs !px-1.5 !py-0 !text-[10px]" @click="applyFolderPreset('unread_dm')">未读私聊</button>
              <button type="button" class="btn btn-xs !px-1.5 !py-0 !text-[10px]" @click="applyFolderPreset('groups')">工作群组</button>
              <button type="button" class="btn btn-xs !px-1.5 !py-0 !text-[10px]" @click="applyFolderPreset('channels')">订阅频道</button>
              <button type="button" class="btn btn-xs !px-1.5 !py-0 !text-[10px]" @click="applyFolderPreset('bots')">机器人</button>
            </div>
            <input
              v-model="newFolderTitle"
              maxlength="12"
              class="input !bg-[var(--surface)] !py-1 text-xs"
              placeholder="文件夹名（≤12字，如：未读私聊）"
            />
            <div class="flex flex-wrap gap-x-2.5 gap-y-1 text-[10.5px] text-[var(--ink-secondary)]">
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderContacts" type="checkbox" class="rounded" />联系人</label>
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderNonContacts" type="checkbox" class="rounded" />陌生私聊</label>
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderGroups" type="checkbox" class="rounded" />群组</label>
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderBroadcasts" type="checkbox" class="rounded" />频道</label>
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderBots" type="checkbox" class="rounded" />Bot</label>
            </div>
            <div class="flex flex-wrap gap-x-2.5 gap-y-1 border-t border-[var(--line-subtle)] pt-1 text-[10.5px] text-[var(--muted)]">
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderExcludeRead" type="checkbox" class="rounded" />仅未读</label>
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderExcludeMuted" type="checkbox" class="rounded" />排除静音</label>
              <label class="inline-flex cursor-pointer items-center gap-1"><input v-model="newFolderExcludeArchived" type="checkbox" class="rounded" />排除归档</label>
            </div>
            <div class="flex justify-end gap-1.5">
              <button type="button" class="btn btn-xs" @click="showFolderComposer = false">取消</button>
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="savingFolder"
                @click="submitSaveDialogFolder"
              >
                {{ savingFolder ? '同步中…' : '同步新建' }}
              </button>
            </div>
          </div>
        </div>

        <div class="flex items-center gap-1.5">
          <div class="relative flex-1">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="dialogSearch"
              class="input !py-1.5 !pl-8 !pr-7 !text-xs"
              :placeholder="
                globalSearchMode
                  ? '输入全号聊天关键词，回车直查服务端…'
                  : '搜索对话名 / @用户名 / ID…'
              "
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229 && globalSearchMode) { e.preventDefault(); runGlobalMessageSearch() } }"
            />
            <button
              v-if="dialogSearch"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="dialogSearch = ''; globalSearchHits = []; globalSearchDoneQuery = ''"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <button
            v-if="globalSearchMode"
            type="button"
            class="btn btn-primary btn-xs shrink-0"
            :disabled="globalSearchLoading || !dialogSearch.trim()"
            @click="runGlobalMessageSearch"
          >
            {{ globalSearchLoading ? '搜索中…' : '搜全号' }}
          </button>
          <button
            type="button"
            class="btn btn-xs shrink-0"
            :class="globalSearchMode ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
            title="开启后直接调用 Telegram 服务端全局全文检索该账号所有历史聊天消息（messages.searchGlobal）"
            @click="globalSearchMode = !globalSearchMode"
          >
            全文搜
          </button>
          <button
            v-if="!globalSearchMode"
            type="button"
            class="btn btn-xs shrink-0"
            :class="showArchived ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]' : ''"
            title="切换是否显示已归档对话"
            @click="showArchived = !showArchived"
          >
            含归档
          </button>
        </div>
      </template>

      <!-- 模式 B：全号聚合收件箱头部控件 -->
      <template v-else>
        <div class="flex flex-wrap items-center justify-between gap-2 text-xs">
          <div class="flex flex-wrap items-center gap-2.5">
            <label class="flex cursor-pointer items-center gap-1 text-[var(--ink-secondary)]">
              <input v-model="inboxUnreadOnly" type="checkbox" />
              <span>仅未读/验证码</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1 text-[var(--ink-secondary)]">
              <input v-model="inboxPrivateOnly" type="checkbox" />
              <span>仅私聊</span>
            </label>
          </div>
          <div class="flex items-center gap-1.5">
            <AppSelect
              v-model="inboxPollSecs"
              :options="[
                { value: 20, label: '20s 巡检' },
                { value: 30, label: '30s 巡检' },
                { value: 60, label: '60s 巡检' },
                { value: 0, label: '手动刷新' },
              ]"
              size="xs"
              fit
              align="right"
              :menu-min-width="112"
              tabular
              title="聚合收件箱后台自动巡检频率（切后台标签页同样生效，配合提醒音实时弹窗）"
            />
            <button
              type="button"
              class="btn btn-xs"
              :class="inboxSoundEnabled ? '!bg-amber-100 !text-amber-800 dark:!bg-amber-500/20 dark:!text-amber-200' : ''"
              :title="inboxSoundEnabled ? '已开启新消息提示音与桌面通知（点击静音）' : '点击开启新消息提示音与桌面通知'"
              @click="toggleSoundAlert"
            >
              <Bell class="h-3 w-3" />
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="inboxLoading"
              @click="loadUnifiedInbox(false)"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': inboxLoading }" />
              {{ inboxLoading ? '扫描中…' : '刷新' }}
            </button>
          </div>
        </div>

        <div class="flex items-center gap-1.5">
          <AppSelect
            v-if="availableAccountTags.length > 0"
            v-model="inboxTagFilter"
            :options="[
              { value: '', label: '全部账号组' },
              ...availableAccountTags.map(([tg, cnt]) => ({ value: tg, label: `#${tg} (${cnt})` })),
              { value: '__untagged__', label: '未分组账号' },
            ]"
            size="sm"
            class="!w-32 shrink-0"
            title="按账号标签筛选收件箱扫描范围（号池超过 48 号时建议按标签分组值守）"
          />
          <div class="relative flex-1">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="inboxSearch"
              class="input !py-1.5 !pl-8 !pr-7 !text-xs"
              placeholder="搜索客户名 / ID / 手机号 / 验证码 / 跟进人…"
            />
            <button
              v-if="inboxSearch"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="inboxSearch = ''"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
        </div>

        <!-- 多客服协作快捷过滤 Tab：全部 / 未读 / 待认领 / 我认领 / 待回访 -->
        <div class="grid grid-cols-5 gap-1 rounded-[6px] bg-[var(--surface-alt)] p-1">
          <button
            v-for="tab in [
              { k: 'all', l: '全部', c: inboxClaimCounts.all },
              { k: 'unread', l: '未读', c: inboxClaimCounts.unread },
              { k: 'unclaimed', l: '待认领', c: inboxClaimCounts.unclaimed },
              { k: 'mine', l: '我认领', c: inboxClaimCounts.mine },
              { k: 'followup', l: '待回访', c: inboxClaimCounts.followup },
            ]"
            :key="tab.k"
            type="button"
            class="flex cursor-pointer flex-col items-center justify-center rounded-[4px] py-1 text-center transition-colors"
            :class="
              inboxClaimFilter === tab.k
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]'
            "
            @click="inboxClaimFilter = tab.k as any"
          >
            <span class="text-[11px] font-semibold leading-tight">{{ tab.l }}</span>
            <span class="tabular-nums mt-0.5 text-[10px] leading-none opacity-75">{{ tab.c }}</span>
          </button>
        </div>

        <!-- SLA 等待排序切换 & 一键均衡轮询派单 -->
        <div class="flex flex-wrap items-center justify-between gap-1.5">
          <button
            type="button"
            class="btn btn-xs"
            :class="
              inboxSortMode === 'sla_wait'
                ? '!bg-amber-100 !text-amber-800 dark:!bg-amber-500/20 dark:!text-amber-200'
                : ''
            "
            title="开启后将回访到期及等待最久的未读客户自动置顶（SLA 超时优先响应）"
            @click="inboxSortMode = inboxSortMode === 'sla_wait' ? 'newest' : 'sla_wait'"
          >
            <ArrowUpDown class="h-3 w-3" />
            {{ inboxSortMode === 'sla_wait' ? '等待最久优先' : '最新消息排序' }}
            <span
              v-if="inboxClaimCounts.slaCritical > 0"
              class="ml-0.5 rounded-[3px] bg-rose-600 px-1 py-0 text-[9.5px] font-semibold text-white tabular-nums"
            >
              {{ inboxClaimCounts.slaCritical }} 超时
            </span>
          </button>
          <div class="flex items-center gap-1">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="autoAssigning || filteredUnclaimedCount === 0"
              title="将当前列表中的未认领会话按最轻负载自动均衡派发给团队活跃客服"
              @click="runRoundRobinAutoAssign"
            >
              <Shuffle class="h-3 w-3" />
              {{ autoAssigning ? '派单中…' : `均衡派单 (${filteredUnclaimedCount})` }}
            </button>
            <button
              type="button"
              class="btn btn-xs"
              title="客服两班倒一键换班交接或批量标已解决"
              @click="handoverOpen = true"
            >
              <ArrowRightLeft class="h-3 w-3" />
              换班交接
            </button>
            <button
              v-if="filteredUnreadInboxItems.length > 0"
              type="button"
              class="btn btn-xs"
              :disabled="markingAllInboxRead || inboxBatchBusy"
              :title="`一键将当前列表中最多 50 条未读对话在 Telegram 服务端标为已读（当前共 ${filteredUnreadInboxItems.length} 条未读）`"
              @click="markAllVisibleInboxRead"
            >
              <CheckCheck class="h-3 w-3 text-[var(--accent)]" :class="{ 'animate-pulse': markingAllInboxRead }" />
              {{ markingAllInboxRead ? '处理中…' : `全标已读 (${Math.min(filteredUnreadInboxItems.length, 50)})` }}
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :class="inboxBatchMode ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
              title="开启多选模式，支持批量标已读、批量认领或批量标已解决（单次最多 50 条）"
              @click="toggleInboxBatchMode"
            >
              <CheckSquare class="h-3 w-3" />
              {{ inboxBatchMode ? '退出批量' : '批量' }}
            </button>
          </div>
        </div>

        <!-- 收件箱批量操作条 -->
        <div
          v-if="inboxBatchMode"
          class="flex flex-wrap items-center justify-between gap-1.5 rounded-[6px] border border-[var(--accent-ring)] bg-[var(--accent-soft)] px-2.5 py-1.5 text-[11px]"
        >
          <div class="flex items-center gap-2">
            <label class="flex cursor-pointer items-center gap-1 font-medium text-[var(--accent)]">
              <input
                type="checkbox"
                :checked="allVisibleInboxSelected"
                :disabled="filteredInbox.length === 0 || inboxBatchBusy"
                @change="toggleSelectAllVisibleInbox"
              />
              <span class="tabular-nums">已选 {{ visibleSelectedInboxItems.length }}</span>
            </label>
          </div>
          <div class="flex flex-wrap items-center gap-1">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="inboxBatchBusy || visibleSelectedInboxItems.length === 0"
              @click="runInboxBatchAction('mark_read')"
            >
              <CheckCheck class="h-3 w-3" />
              标已读
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="inboxBatchBusy || visibleSelectedInboxItems.length === 0"
              @click="runInboxBatchAction('claim')"
            >
              <UserCheck class="h-3 w-3" />
              认领给我
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="inboxBatchBusy || visibleSelectedInboxItems.length === 0"
              @click="runInboxBatchAction('resolve')"
            >
              标已解决
            </button>
          </div>
        </div>

        <div v-if="inboxLoadedOnce" class="flex items-center justify-between text-[11px] text-[var(--muted)]">
          <span class="tabular-nums">
            已扫 {{ inboxScanned }}<template v-if="inboxEligibleTotal > inboxScanned">/{{ inboxEligibleTotal }}</template> 号 · 汇总 {{ filteredInbox.length }} 条
          </span>
          <span
            v-if="inboxFailed.length > 0"
            class="text-amber-600 dark:text-amber-400"
            :title="inboxFailed.map((f) => `${f.phone}: ${f.error}`).join('\n')"
          >
            {{ inboxFailed.length }} 号连接失败
          </span>
        </div>
      </template>
    </div>

    <!-- 列表正文：单号模式 -->
    <div v-if="props.sidebarMode === 'single'" class="flex-1 overflow-y-auto p-1.5">
      <!-- 全号历史消息全文检索结果视图 -->
      <template v-if="globalSearchMode">
        <div v-if="globalSearchLoading" class="p-8 text-center text-xs text-[var(--muted)]">
          正在检索该账号全部历史聊天消息…
        </div>
        <div v-else-if="!globalSearchDoneQuery" class="p-8 text-center text-xs text-[var(--muted)]">
          在上方输入任意关键词（如钱包地址、产品名、单号），按回车跨全号私聊/群聊/频道直搜历史消息。
        </div>
        <div v-else-if="globalSearchHits.length === 0" class="p-8 text-center text-xs text-[var(--muted)]">
          未检索到包含「{{ globalSearchDoneQuery }}」的聊天记录
        </div>
        <div v-else class="space-y-1">
          <div class="flex items-center justify-between px-2 py-1 text-[11px] text-[var(--muted)]">
            <span>「{{ globalSearchDoneQuery }}」命中 {{ globalSearchHits.length }} 条消息</span>
            <button type="button" class="hover:text-[var(--ink)]" @click="globalSearchMode = false">返回会话列表</button>
          </div>
          <button
            v-for="hit in globalSearchHits"
            :key="`${hit.dialog_id}-${hit.msg_id}`"
            type="button"
            class="flex w-full cursor-pointer flex-col gap-1 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-2 text-left transition hover:border-[var(--accent)] hover:bg-[var(--surface-alt)]"
            @click="openGlobalSearchHit(hit)"
          >
            <div class="flex items-center justify-between gap-2 text-xs">
              <span class="truncate font-semibold text-[var(--ink)]">{{ hit.dialog_title }}</span>
              <span class="shrink-0 tabular-nums text-[10.5px] text-[var(--muted)]">{{ shortTime(hit.date) }}</span>
            </div>
            <div class="flex items-center gap-1.5 text-[11px] text-[var(--muted)]">
              <span class="badge badge-gray !py-0 !text-[9.5px]">{{ hit.dialog_type }}</span>
              <span class="truncate font-medium text-[var(--ink-secondary)]">{{ hit.sender_name }}</span>
              <span class="mono opacity-70">#{{ hit.msg_id }}</span>
            </div>
            <p class="line-clamp-2 break-words text-[11.5px] leading-snug text-[var(--ink-secondary)]">
              {{ hit.text || '（非纯文字媒体消息）' }}
            </p>
          </button>
        </div>
      </template>

      <div v-else-if="store.accounts.length === 0" class="p-8 text-center text-xs text-[var(--muted)]">
        暂无已接入账号，请先在「账号管理」导入协议号或登录主号。
      </div>
      <div v-else-if="loading && dialogs.length === 0" class="space-y-1.5 p-1">
        <div v-for="i in 7" :key="i" class="flex items-center gap-3 rounded-[6px] p-2.5">
          <div class="h-9 w-9 shrink-0 animate-pulse rounded-[6px] bg-[var(--surface-alt)]"></div>
          <div class="flex-1 space-y-1.5">
            <div class="h-3.5 w-2/3 animate-pulse rounded bg-[var(--surface-alt)]"></div>
            <div class="h-3 w-4/5 animate-pulse rounded bg-[var(--surface-alt)]"></div>
          </div>
        </div>
      </div>
      <div
        v-else-if="error && dialogs.length === 0"
        class="m-2 rounded-[6px] bg-[#fae2e4] p-4 text-xs text-[#b4222f] dark:bg-rose-500/15 dark:text-rose-200"
      >
        {{ error }}
      </div>
      <div v-else-if="filteredDialogs.length === 0" class="p-10 text-center text-xs text-[var(--muted)]">
        当前筛选条件下没有匹配的对话
      </div>

      <div v-else class="space-y-0.5">
        <button
          v-for="d in filteredDialogs"
          :key="d.dialog_id"
          type="button"
          class="flex w-full cursor-pointer items-center gap-3 rounded-[6px] px-2.5 py-2.5 text-left transition-colors"
          :class="
            activeDialogId === d.dialog_id
              ? 'bg-[var(--accent-soft)] text-[var(--ink)] ring-1 ring-inset ring-[var(--accent-ring)]'
              : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
          "
          @click="emit('select-dialog', d)"
        >
          <div
            class="flex h-9 w-9 shrink-0 items-center justify-center rounded-[6px] text-[12px] font-bold tracking-tight"
            :class="dialogAvatarClass(d)"
          >
            <Shield v-if="d.is_official" class="h-4 w-4" />
            <Bookmark v-else-if="d.is_self" class="h-4 w-4" />
            <span v-else>{{ initialsOf(d.title) }}</span>
          </div>

          <div class="min-w-0 flex-1">
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1.5">
                <span class="truncate text-[13px] font-semibold">{{ d.title }}</span>
                <Pin v-if="d.pinned" class="h-3 w-3 shrink-0 opacity-55" />
              </div>
              <span class="tabular-nums shrink-0 text-[11px] opacity-60">
                {{ shortTime(d.last_message_time) }}
              </span>
            </div>

            <div class="mt-0.5 flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1 text-[12px] opacity-75">
                <template v-if="getChatDraft(selectedAccountId, d.dialog_id)">
                  <span class="shrink-0 font-semibold text-rose-500">[草稿]</span>
                  <span class="truncate">{{ getChatDraft(selectedAccountId, d.dialog_id) }}</span>
                </template>
                <template v-else>
                  <span class="shrink-0 text-[11px] font-medium opacity-85">{{ dialogTypeLabel(d) }}</span>
                  <span v-if="d.archived" class="shrink-0 text-[11px] opacity-85">· 归档</span>
                  <span v-if="d.last_message_text" class="truncate opacity-85">· {{ d.last_message_text }}</span>
                </template>
              </div>
              <span
                v-if="noteForDialog(selectedAccountId, d.dialog_id)?.follow_up_at"
                class="tabular-nums shrink-0 rounded-[4px] px-1.5 py-0.5 text-[10px] font-semibold leading-none"
                :class="
                  isFollowUpDue(noteForDialog(selectedAccountId, d.dialog_id)?.follow_up_at)
                    ? 'bg-rose-600 text-white'
                    : 'bg-violet-500/15 text-violet-700 dark:text-violet-300'
                "
                :title="`回访提醒：${noteForDialog(selectedAccountId, d.dialog_id)?.follow_up_at}`"
              >
                <Clock class="mr-0.5 inline h-2.5 w-2.5" />{{
                  isFollowUpDue(noteForDialog(selectedAccountId, d.dialog_id)?.follow_up_at)
                    ? '回访到期'
                    : shortFollowUpLabel(noteForDialog(selectedAccountId, d.dialog_id)?.follow_up_at)
                }}
              </span>
              <div v-if="d.unread_count > 0" class="flex shrink-0 items-center gap-1">
                <span
                  class="tabular-nums rounded-[4px] bg-[var(--accent)] px-1.5 py-0.5 text-[10.5px] font-semibold leading-none text-[var(--accent-ink)]"
                >
                  {{ d.unread_count > 999 ? '999+' : d.unread_count }}
                </span>
                <span
                  role="button"
                  tabindex="0"
                  class="inline-flex h-5 items-center justify-center rounded-[4px] border border-[var(--line-subtle)] bg-[var(--surface)] px-1 text-[10px] text-[var(--muted)] transition hover:border-[var(--accent)] hover:text-[var(--accent)]"
                  :class="markingOneKeys.has(`${selectedAccountId}:${d.dialog_id}`) ? 'pointer-events-none opacity-50' : ''"
                  title="手动标记此对话为已读（不打开消息窗口）"
                  @click.stop="markSingleDialogRead(d, $event)"
                  @keydown.enter.stop.prevent="markSingleDialogRead(d, $event as any)"
                >
                  <CheckCheck class="h-3 w-3" :class="{ 'animate-pulse': markingOneKeys.has(`${selectedAccountId}:${d.dialog_id}`) }" />
                </span>
              </div>
            </div>
          </div>
        </button>
      </div>
    </div>

    <!-- 列表正文：全号聚合收件箱模式 -->
    <div v-else class="flex-1 overflow-y-auto p-1.5">
      <div v-if="store.accounts.length === 0" class="p-8 text-center text-xs text-[var(--muted)]">
        暂无已接入账号。
      </div>
      <div v-else-if="inboxLoading && inboxItems.length === 0" class="space-y-1.5 p-1">
        <div v-for="i in 6" :key="i" class="flex items-center gap-3 rounded-[6px] p-2.5">
          <div class="h-9 w-9 shrink-0 animate-pulse rounded-[6px] bg-[var(--surface-alt)]"></div>
          <div class="flex-1 space-y-1.5">
            <div class="h-3.5 w-2/3 animate-pulse rounded bg-[var(--surface-alt)]"></div>
            <div class="h-3 w-4/5 animate-pulse rounded bg-[var(--surface-alt)]"></div>
          </div>
        </div>
      </div>
      <div
        v-else-if="inboxError && inboxItems.length === 0"
        class="m-2 rounded-[6px] bg-[#fae2e4] p-4 text-xs text-[#b4222f] dark:bg-rose-500/15 dark:text-rose-200"
      >
        {{ inboxError }}
      </div>
      <div v-else-if="filteredInbox.length === 0" class="p-10 text-center text-xs text-[var(--muted)]">
        {{ inboxUnreadOnly ? '全部账号均无未读私聊或新验证码' : '暂无聚合对话记录' }}
      </div>

      <div v-else class="space-y-0.5">
        <button
          v-for="item in filteredInbox"
          :key="`${item.account_id}-${item.dialog_id}`"
          type="button"
          class="flex w-full cursor-pointer items-start gap-2.5 rounded-[6px] px-2.5 py-2.5 text-left transition-colors"
          :class="
            inboxBatchMode && inboxSelectedKeys.has(inboxItemKey(item))
              ? 'bg-[var(--accent-soft)] text-[var(--ink)] ring-1 ring-inset ring-[var(--accent-ring)]'
              : selectedAccountId === item.account_id && activeDialogId === item.dialog_id
                ? 'bg-[var(--accent-soft)] text-[var(--ink)] ring-1 ring-inset ring-[var(--accent-ring)]'
                : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
          "
          @click="inboxBatchMode ? toggleInboxSelect(item) : emit('select-inbox-item', item)"
        >
          <input
            v-if="inboxBatchMode"
            type="checkbox"
            class="mt-2 shrink-0"
            :checked="inboxSelectedKeys.has(inboxItemKey(item))"
            @click.stop="toggleInboxSelect(item)"
          />
          <div
            class="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] text-[11px] font-bold"
            :class="
              item.is_official
                ? 'bg-[#0b0c0e] text-white dark:bg-[#2a3142]'
                : 'bg-[var(--surface-alt)] text-[var(--ink)]'
            "
          >
            <Shield v-if="item.is_official" class="h-3.5 w-3.5" />
            <span v-else>{{ initialsOf(item.title) }}</span>
          </div>

          <div class="min-w-0 flex-1">
            <div class="flex items-center justify-between gap-2">
              <span class="truncate text-[13px] font-semibold">{{ item.title }}</span>
              <span class="tabular-nums shrink-0 text-[10.5px] opacity-60">
                {{ shortTime(item.last_message_time) }}
              </span>
            </div>

            <div class="mt-0.5 flex flex-wrap items-center gap-1 text-[10.5px] opacity-85">
              <span class="mono truncate rounded-[3px] bg-black/8 px-1.5 py-0.5 dark:bg-white/10">
                {{ item.account_label }}
              </span>
              <span
                v-if="noteForDialog(item.account_id, item.dialog_id)?.assignee"
                class="inline-flex shrink-0 items-center gap-0.5 rounded-[3px] bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-medium text-emerald-700 dark:text-emerald-300"
              >
                <UserCheck class="h-2.5 w-2.5" />
                {{ noteForDialog(item.account_id, item.dialog_id)?.assignee }}
              </span>
              <span
                v-if="slaWaitInfo(item).level !== 'none'"
                class="inline-flex shrink-0 items-center gap-0.5 rounded-[3px] px-1.5 py-0.5 text-[10px] font-semibold tabular-nums"
                :class="
                  slaWaitInfo(item).level === 'critical'
                    ? 'animate-pulse bg-rose-600 text-white'
                    : 'bg-amber-500/20 text-amber-800 dark:text-amber-200'
                "
                :title="`客户未读消息已等待 ${slaWaitInfo(item).mins} 分钟`"
              >
                <Clock class="h-2.5 w-2.5" />
                等 {{ slaWaitInfo(item).label }}
              </span>
              <span
                v-if="noteForDialog(item.account_id, item.dialog_id)?.follow_up_at"
                class="inline-flex shrink-0 items-center gap-0.5 rounded-[3px] px-1.5 py-0.5 text-[10px] font-semibold tabular-nums"
                :class="
                  isFollowUpDue(noteForDialog(item.account_id, item.dialog_id)?.follow_up_at)
                    ? 'bg-rose-600 text-white'
                    : 'bg-violet-500/15 text-violet-700 dark:text-violet-300'
                "
                :title="`回访提醒：${noteForDialog(item.account_id, item.dialog_id)?.follow_up_at}`"
              >
                <Clock class="h-2.5 w-2.5" />
                {{
                  isFollowUpDue(noteForDialog(item.account_id, item.dialog_id)?.follow_up_at)
                    ? '回访到期'
                    : shortFollowUpLabel(noteForDialog(item.account_id, item.dialog_id)?.follow_up_at)
                }}
              </span>
              <div v-if="item.unread_count > 0" class="ml-auto flex shrink-0 items-center gap-1">
                <span
                  class="tabular-nums rounded-[4px] bg-[var(--accent)] px-1.5 py-0.5 text-[10px] font-semibold leading-none text-[var(--accent-ink)]"
                >
                  {{ item.unread_count }}
                </span>
                <span
                  role="button"
                  tabindex="0"
                  class="inline-flex items-center gap-0.5 rounded-[4px] border border-[var(--line-subtle)] bg-[var(--surface)] px-1.5 py-0.5 text-[10px] font-medium leading-none text-[var(--ink-secondary)] transition hover:border-[var(--accent)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                  :class="markingOneKeys.has(inboxItemKey(item)) ? 'pointer-events-none opacity-50' : ''"
                  title="手动将此未读对话标记为已读"
                  @click.stop="markSingleInboxItemRead(item, $event)"
                  @keydown.enter.stop.prevent="markSingleInboxItemRead(item, $event as any)"
                >
                  <CheckCheck class="h-2.5 w-2.5" :class="{ 'animate-pulse': markingOneKeys.has(inboxItemKey(item)) }" />
                  <span>{{ markingOneKeys.has(inboxItemKey(item)) ? '…' : '已读' }}</span>
                </span>
              </div>
            </div>

            <div class="mt-1 truncate text-[12px] opacity-80">
              <template v-if="getChatDraft(item.account_id, item.dialog_id)">
                <span class="mr-1 font-semibold text-rose-500">[草稿]</span>{{ getChatDraft(item.account_id, item.dialog_id) }}
              </template>
              <template v-else>
                {{ item.last_message_text || '（媒体消息）' }}
              </template>
            </div>

            <div v-if="item.otp_code" class="mt-1.5 flex items-center gap-1.5">
              <span
                class="inline-flex items-center gap-1 rounded-[4px] bg-[#dcf2e7] px-2 py-0.5 text-[11px] font-semibold text-[#0a6b48] dark:bg-emerald-500/20 dark:text-emerald-200"
                @click="copyOtp(item.otp_code, $event)"
              >
                <KeyRound class="h-3 w-3" />
                验证码 <span class="mono">{{ item.otp_code }}</span>
                <Copy class="ml-0.5 h-3 w-3" />
              </span>
            </div>
          </div>
        </button>
      </div>
    </div>

    <InboxHandoverModal
      :open="handoverOpen"
      :dialog-notes-map="props.dialogNotesMap"
      @close="handoverOpen = false"
      @notes-updated="emit('notes-updated', $event)"
    />
  </section>
</template>
