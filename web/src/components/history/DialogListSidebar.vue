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
  Bell,
  Bookmark,
  Copy,
  Inbox,
  KeyRound,
  Pin,
  RefreshCw,
  Search,
  Shield,
  UserCheck,
  UserPlus,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  type DialogNoteRecord,
  type DialogSummary,
  type UnifiedInboxItem,
} from '../../api/client'
import { store, toast } from '../../stores/app'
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
}>()

const dialogFilter = ref<DialogFilter>('all')
const dialogSearch = ref('')
const showArchived = ref(true)
const showNewChat = ref(false)
const newChatUsername = ref('')
const resolvingChat = ref(false)

// 全号聚合收件箱状态
const inboxItems = ref<UnifiedInboxItem[]>([])
const inboxLoading = ref(false)
const inboxError = ref('')
const inboxUnreadOnly = ref(false)
const inboxPrivateOnly = ref(true)
const inboxTagFilter = ref('')
const inboxClaimFilter = ref<'all' | 'unread' | 'unclaimed' | 'mine'>('all')
const inboxAutoPoll = ref(true)
const inboxSoundEnabled = ref(false)
const inboxSearch = ref('')
const inboxScanned = ref(0)
const inboxEligibleTotal = ref(0)
const inboxFailed = ref<{ phone: string; error: string }[]>([])
const inboxTotalUnread = ref(0)
const inboxLoadedOnce = ref(false)
let inboxPollTimer: ReturnType<typeof setInterval> | null = null
let lastInboxSnapshotKeys = new Set<string>()

const availableAccountTags = computed(() => {
  const counts = new Map<string, number>()
  for (const a of store.accounts) {
    if (a.status === '登录失效') continue
    for (const t of a.tags || []) {
      counts.set(t, (counts.get(t) || 0) + 1)
    }
  }
  return Array.from(counts.entries()).sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
})

function playSubtleChime() {
  try {
    const AudioCtx = window.AudioContext || (window as any).webkitAudioContext
    if (!AudioCtx) return
    const ctx = new AudioCtx()
    const osc = ctx.createOscillator()
    const gain = ctx.createGain()
    osc.type = 'sine'
    osc.frequency.setValueAtTime(880, ctx.currentTime)
    gain.gain.setValueAtTime(0.06, ctx.currentTime)
    gain.gain.exponentialRampToValueAtTime(0.001, ctx.currentTime + 0.18)
    osc.connect(gain)
    gain.connect(ctx.destination)
    osc.start()
    osc.stop(ctx.currentTime + 0.19)
  } catch {
    // ignore audio policy failures
  }
}

function noteForDialog(accountId: string, dialogId: number): DialogNoteRecord | undefined {
  return props.dialogNotesMap?.[`${accountId}:${dialogId}`]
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
  return props.dialogs.filter((d) => {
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
  const me = store.username || ''
  for (const item of inboxItems.value) {
    if (item.unread_count > 0 || item.otp_code) unread += 1
    const assignee = noteForDialog(item.account_id, item.dialog_id)?.assignee || ''
    if (!assignee) unclaimed += 1
    else if (me && assignee === me) mine += 1
  }
  return { all: inboxItems.value.length, unread, unclaimed, mine }
})

const filteredInbox = computed(() => {
  const q = inboxSearch.value.trim().toLowerCase()
  const me = store.username || ''
  return inboxItems.value.filter((item) => {
    const assignee = noteForDialog(item.account_id, item.dialog_id)?.assignee || ''
    if (inboxClaimFilter.value === 'unread' && item.unread_count === 0 && !item.otp_code) {
      return false
    }
    if (inboxClaimFilter.value === 'unclaimed' && assignee) return false
    if (inboxClaimFilter.value === 'mine' && (!me || assignee !== me)) return false
    if (!q) return true
    return (
      item.title.toLowerCase().includes(q) ||
      item.username.toLowerCase().includes(q) ||
      item.account_phone.toLowerCase().includes(q) ||
      item.account_label.toLowerCase().includes(q) ||
      item.last_message_text.toLowerCase().includes(q) ||
      assignee.toLowerCase().includes(q) ||
      (item.otp_code && item.otp_code.includes(q))
    )
  })
})

let inboxPendingReload = false

async function loadUnifiedInbox(silent = false) {
  if (store.accounts.length === 0) return
  if (inboxLoading.value) {
    if (!silent) inboxPendingReload = true
    return
  }
  inboxLoading.value = true
  if (!silent) inboxError.value = ''
  try {
    const res = await api.unifiedInbox({
      unread_only: inboxUnreadOnly.value,
      private_only: inboxPrivateOnly.value,
      tag: inboxTagFilter.value || undefined,
      limit_per_account: 40,
    })
    const prevLoaded = inboxLoadedOnce.value
    const nextKeys = new Set<string>()
    let hasFreshSignal = false
    for (const item of res.items) {
      if (item.unread_count > 0 || item.otp_code) {
        const sig = `${item.account_id}:${item.dialog_id}:${item.last_message_id}`
        nextKeys.add(sig)
        if (prevLoaded && !lastInboxSnapshotKeys.has(sig)) {
          hasFreshSignal = true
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

    if (silent && hasFreshSignal && inboxSoundEnabled.value) {
      playSubtleChime()
      if ('Notification' in window && Notification.permission === 'granted') {
        new Notification('TG 聚合收件箱收到新私聊/验证码', {
          body: `当前共有 ${res.total_unread} 条未读消息`,
        })
      }
    }
  } catch (e: any) {
    if (!silent) {
      inboxError.value = e.message || '加载全号聚合收件箱失败'
      toast(inboxError.value, 'error')
    }
  } finally {
    inboxLoading.value = false
    if (inboxPendingReload && props.sidebarMode === 'inbox') {
      inboxPendingReload = false
      void loadUnifiedInbox(false)
    }
  }
}

function toggleSoundAlert() {
  inboxSoundEnabled.value = !inboxSoundEnabled.value
  if (inboxSoundEnabled.value && 'Notification' in window && Notification.permission === 'default') {
    Notification.requestPermission().catch(() => {})
  }
  if (inboxSoundEnabled.value) playSubtleChime()
}

// 初始挂载若直接进入聚合模式则仅拉取一次，并挂载 30 秒静默自动轮询定时器
onMounted(() => {
  if (props.sidebarMode === 'inbox' && !inboxLoadedOnce.value) {
    loadUnifiedInbox(false)
  }
  inboxPollTimer = setInterval(() => {
    if (
      props.sidebarMode === 'inbox' &&
      inboxAutoPoll.value &&
      !document.hidden &&
      !inboxLoading.value
    ) {
      void loadUnifiedInbox(true)
    }
  }, 30000)
})

onBeforeUnmount(() => {
  if (inboxPollTimer) {
    clearInterval(inboxPollTimer)
    inboxPollTimer = null
  }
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
  () => props.inboxTriggerSeq,
  (seq) => {
    if (seq > 0 && props.sidebarMode === 'inbox') {
      loadUnifiedInbox(false)
    }
  },
)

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
  if (!props.selectedAccountId) return
  const u = newChatUsername.value.trim()
  if (!u) return toast('请输入目标 @用户名', 'error')
  resolvingChat.value = true
  try {
    const res = await api.resolveAccountDialog(props.selectedAccountId, u)
    newChatUsername.value = ''
    showNewChat.value = false
    emit('dialog-resolved', res.dialog)
    toast(`已打开与 ${res.dialog.title} 的对话`, 'success')
  } catch (e: any) {
    toast(e.message || '查找用户失败', 'error')
  } finally {
    resolvingChat.value = false
  }
}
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
              class="tabular-nums rounded-[4px] bg-[var(--accent)] px-1.5 py-0.5 text-[10px] font-semibold leading-none text-white"
            >
              {{ inboxTotalUnread > 99 ? '99+' : inboxTotalUnread }}
            </span>
          </span>
        </button>
      </div>

      <!-- 模式 A：单号会话头部控件 -->
      <template v-if="props.sidebarMode === 'single'">
        <div class="flex items-center gap-1.5">
          <select
            :value="selectedAccountId"
            class="select flex-1 !py-1.5 !text-[12.5px]"
            @change="emit('update:selectedAccountId', ($event.target as HTMLSelectElement).value)"
          >
            <option value="">请选择要查看的 Telegram 账号…</option>
            <option v-for="a in store.accounts" :key="a.id" :value="a.id">
              {{ accountLabel(a) }} ({{ a.status }})
            </option>
          </select>
          <button
            class="btn btn-sm shrink-0 !px-2.5"
            :class="showNewChat ? '!bg-[var(--accent)] !text-white' : ''"
            :disabled="!selectedAccountId"
            title="按 @用户名 发起新私聊"
            @click="showNewChat = !showNewChat"
          >
            <UserPlus class="h-3.5 w-3.5" />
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
            placeholder="输入 @用户名 或 t.me/xxx 回车打开…"
            @keyup.enter="startNewChatByUsername"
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

        <div class="flex items-center gap-2">
          <div class="relative flex-1">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="dialogSearch"
              class="input !py-1.5 !pl-8 !text-xs"
              placeholder="搜索对话名 / @用户名 / ID…"
            />
          </div>
          <button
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
            <label
              class="flex cursor-pointer items-center gap-1 text-[var(--ink-secondary)]"
              title="开启后每 30 秒静默刷新收件箱"
            >
              <input v-model="inboxAutoPoll" type="checkbox" />
              <span>30s自动</span>
            </label>
          </div>
          <div class="flex items-center gap-1">
            <button
              type="button"
              class="btn btn-xs"
              :class="inboxSoundEnabled ? '!bg-amber-100 !text-amber-800 dark:!bg-amber-500/20 dark:!text-amber-200' : ''"
              title="开启/关闭新未读消息提示音与桌面通知"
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
          <select
            v-if="availableAccountTags.length > 0"
            v-model="inboxTagFilter"
            class="select !w-32 shrink-0 !py-1.5 !text-xs"
            title="按账号标签筛选收件箱扫描范围（号池超过 48 号时建议按标签分组值守）"
          >
            <option value="">全部账号组</option>
            <option v-for="[tg, cnt] in availableAccountTags" :key="tg" :value="tg">
              #{{ tg }} ({{ cnt }})
            </option>
            <option value="__untagged__">未分组账号</option>
          </select>
          <div class="relative flex-1">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="inboxSearch"
              class="input !py-1.5 !pl-8 !text-xs"
              placeholder="搜索客户名 / 手机号 / 验证码 / 跟进人…"
            />
          </div>
        </div>

        <!-- 多客服协作快捷过滤 Tab：全部 / 未读 / 待认领 / 我认领 -->
        <div class="grid grid-cols-4 gap-1 rounded-[6px] bg-[var(--surface-alt)] p-1">
          <button
            v-for="tab in [
              { k: 'all', l: '全部', c: inboxClaimCounts.all },
              { k: 'unread', l: '未读', c: inboxClaimCounts.unread },
              { k: 'unclaimed', l: '待认领', c: inboxClaimCounts.unclaimed },
              { k: 'mine', l: '我认领', c: inboxClaimCounts.mine },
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
      <div v-if="store.accounts.length === 0" class="p-8 text-center text-xs text-[var(--muted)]">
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
              ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
              : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
          "
          @click="emit('select-dialog', d)"
        >
          <div
            class="flex h-9 w-9 shrink-0 items-center justify-center rounded-[6px] text-[12px] font-bold tracking-tight"
            :class="
              activeDialogId === d.dialog_id
                ? 'bg-white/15 text-current'
                : dialogAvatarClass(d)
            "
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
              <div class="flex min-w-0 items-center gap-1 text-[12px] opacity-65">
                <span class="shrink-0 text-[11px] font-medium">{{ dialogTypeLabel(d) }}</span>
                <span v-if="d.archived" class="shrink-0 text-[11px]">· 归档</span>
                <span v-if="d.last_message_text" class="truncate">· {{ d.last_message_text }}</span>
              </div>
              <span
                v-if="d.unread_count > 0"
                class="tabular-nums shrink-0 rounded-[4px] bg-[var(--accent)] px-1.5 py-0.5 text-[10.5px] font-semibold leading-none text-white"
              >
                {{ d.unread_count > 999 ? '999+' : d.unread_count }}
              </span>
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
            selectedAccountId === item.account_id && activeDialogId === item.dialog_id
              ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
              : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
          "
          @click="emit('select-inbox-item', item)"
        >
          <div
            class="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] text-[11px] font-bold"
            :class="
              selectedAccountId === item.account_id && activeDialogId === item.dialog_id
                ? 'bg-white/15 text-current'
                : item.is_official
                  ? 'bg-[#0b0c0e] text-white'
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

            <div class="mt-0.5 flex items-center gap-1.5 text-[10.5px] opacity-75">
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
                v-if="item.unread_count > 0"
                class="tabular-nums ml-auto shrink-0 rounded-[4px] bg-[var(--accent)] px-1.5 py-0.5 text-[10px] font-semibold leading-none text-white"
              >
                {{ item.unread_count }}
              </span>
            </div>

            <div class="mt-1 truncate text-[12px] opacity-70">
              {{ item.last_message_text || '（媒体消息）' }}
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
  </section>
</template>
