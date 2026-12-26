<script setup lang="ts">
/**
 * 托管 Bot 持久化双向客服对话台（跨重启留存消息，支持单 Bot / 全矩阵切换、未读标已读、快捷话术、AI 拟稿与 CRM 入池）。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  BookText,
  CheckCheck,
  Download,
  ExternalLink,
  History,
  Image as ImageIcon,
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
  WandSparkles,
  X,
} from 'lucide-vue-next'
import {
  api,
  type AiPolishStyle,
  type BotChatMessageRecord,
  type BotChatThreadSummary,
  type BotSubscriberRecord,
  type LeadCrmStatus,
  type LeadPoolEntry,
} from '../../api/client'
import AppSelect from '../AppSelect.vue'
import { askConfirm, refreshDashboard, store, toast } from '../../stores/app'

const props = defineProps<{
  botId: string
  botName?: string
  allUnreadTrigger?: number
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
const chatScrollEl = ref<HTMLElement | null>(null)

const replyText = ref('')
const replyPhotoUrl = ref('')
const replyToMsg = ref<BotChatMessageRecord | null>(null)
const fileUploadInput = ref<HTMLInputElement | null>(null)
const uploadingAttachment = ref(false)
const showPhotoInput = ref(false)
const showTplMenu = ref(false)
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
    `# TG-Hub Bot 客服对话导出`,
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
  if (!cleanUname) return toast('该客户尚未设置公开 @用户名，暂时无法直接拉入群组', 'info')
  store.rolesDraftInvite = {
    targets: [`@${cleanUname}`],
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

const canUseAi = computed(() =>
  Boolean(store.settings?.translate_enabled && store.settings?.translate_api_key_set),
)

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
  activeThread.value = t
  replyToMsg.value = null
  showRecentTimeline.value = false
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
  sending.value = true
  try {
    const res = await api.replyBotInbox(t.bot_id, t.chat_id, {
      text: txt,
      parse_mode: 'html',
      reply_to_message_id: replyToMsg.value?.tg_message_id || undefined,
      photo_url: photo || undefined,
    })
    if (isUnmounted) return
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

async function onUploadLocalAttachment(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  const t = activeThread.value
  if (!f || !t || uploadingAttachment.value || sending.value) return
  const isImage = /^image\/(jpeg|png|webp|gif)$/i.test(f.type)
  if (isImage && f.size > 20 * 1024 * 1024) {
    return toast('本地图片大小不能超过 20MB', 'error')
  }
  if (!isImage && f.size > 45 * 1024 * 1024) {
    return toast('本地文档附件大小不能超过 45MB', 'error')
  }
  uploadingAttachment.value = true
  try {
    const caption = replyText.value.trim() || undefined
    if (isImage) {
      await api.sendBotLocalPhoto(t.bot_id, f, {
        mode: 'single',
        chat_id: String(t.chat_id),
        text: caption,
        parse_mode: 'html',
      })
    } else {
      await api.sendBotDocument(t.bot_id, f, {
        mode: 'single',
        chat_id: String(t.chat_id),
        text: caption,
        parse_mode: 'html',
      })
    }
    if (isUnmounted) return
    replyText.value = ''
    replyToMsg.value = null
    t.unread_count = 0
    toast(`已发送${isImage ? '图片' : '文件'}「${f.name}」`, 'success')
    await loadMessages(true)
    void loadThreads(true)
    void refreshDashboard(store.dashboardDays, true)
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '发送本地附件失败', 'error')
  } finally {
    if (!isUnmounted) uploadingAttachment.value = false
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

function insertTemplate(text: string) {
  const t = activeThread.value
  const hydrated = text
    .replace(/\{\{name\}\}|\{first_name\}/g, t?.chat_title || '朋友')
    .replace(/\{\{username\}\}|\{username\}/g, t?.username ? `@${t.username}` : '')
  replyText.value = replyText.value ? `${replyText.value}\n${hydrated}` : hydrated
  showTplMenu.value = false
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
})

onBeforeUnmount(() => {
  isUnmounted = true
  if (pollTimer) {
    clearInterval(pollTimer)
    pollTimer = null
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
      </div>

      <div class="flex-1 divide-y divide-[var(--line-subtle)] overflow-y-auto">
        <div
          v-if="loadingThreads && threads.length === 0"
          class="py-12 text-center text-[var(--muted)]"
        >
          正在加载持久化对话会话…
        </div>
        <div
          v-else-if="threads.length === 0"
          class="px-4 py-12 text-center text-[var(--muted)]"
        >
          <MessageSquare class="mx-auto mb-2 h-6 w-6 opacity-40" />
          <div>暂无持久化 Bot 客服会话</div>
          <div class="mt-1 text-[11px]">开启长轮询或 Webhook 后，所有客户互动将跨重启永久留存</div>
        </div>
        <button
          v-for="t in threads"
          :key="`${t.bot_id}_${t.chat_id}`"
          type="button"
          class="flex w-full cursor-pointer flex-col gap-1 px-3 py-2.5 text-left transition hover:bg-[var(--surface-hover)]/65"
          :class="
            activeThread && activeThread.bot_id === t.bot_id && activeThread.chat_id === t.chat_id
              ? 'bg-[var(--accent-soft)]'
              : ''
          "
          @click="selectThread(t)"
        >
          <div class="flex items-center justify-between gap-2">
            <div class="flex min-w-0 items-center gap-1.5">
              <span class="truncate font-semibold text-[var(--ink)]">{{ t.chat_title }}</span>
              <span v-if="t.username" class="truncate text-[10.5px] text-[var(--accent)]">@{{ t.username }}</span>
            </div>
            <span
              v-if="t.unread_count > 0"
              class="shrink-0 rounded-full bg-amber-500 px-1.5 py-0.5 text-[10px] font-bold tabular-nums text-white"
            >
              {{ t.unread_count }}
            </span>
            <span v-else-if="t.last_at" class="shrink-0 tabular-nums text-[10px] text-[var(--muted)]">
              {{ t.last_at.slice(5, 16) }}
            </span>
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
        <MessageSquare class="mb-2 h-8 w-8 opacity-35" />
        <div class="text-sm font-medium text-[var(--ink)]">选择一个客户会话开始双向对话</div>
        <p class="mt-1 max-w-sm text-xs">
          支持跨重启持久化查看客户与 Bot 的全部历史记录、手动标已读、一键 AI 拟稿及直录 CRM 线索池。
        </p>
      </div>

      <template v-else>
        <!-- 对话顶栏 -->
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface)] px-4 py-2.5">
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
              v-if="activeThread.chat_id > 0 && activeThread.username && store.role !== 'support'"
              type="button"
              class="btn btn-xs"
              title="将该高意向客户一键转交「账号角色矩阵 · 拉群专员」邀入核心群"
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

              <div
                v-if="showTplMenu"
                class="absolute bottom-8 left-0 z-30 max-h-56 w-72 overflow-y-auto rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1.5 shadow-xl"
              >
                <div v-if="store.templates.length === 0" class="px-2 py-3 text-center text-[11px] text-[var(--muted)]">
                  暂无快捷话术模板
                </div>
                <button
                  v-for="tpl in store.templates.slice(0, 20)"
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
            <span class="text-[10.5px] text-[var(--muted)]">Ctrl/⌘ + Enter 快速发送</span>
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

          <div class="flex items-end gap-2">
            <textarea
              v-model="replyText"
              rows="2"
              class="input flex-1 resize-none text-xs"
              placeholder="输入回复消息（支持 HTML 标签如 <b>加粗</b>）…"
              @keydown.ctrl.enter.prevent="sendReply"
              @keydown.meta.enter.prevent="sendReply"
            ></textarea>
            <button
              type="button"
              class="btn btn-primary h-10 shrink-0 px-4"
              :disabled="sending || (!replyText.trim() && !replyPhotoUrl.trim())"
              @click="sendReply"
            >
              <Send class="h-3.5 w-3.5" />
              {{ sending ? '发送中' : '发送' }}
            </button>
          </div>
        </div>
      </template>
    </div>
  </div>
</template>
