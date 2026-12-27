<script setup lang="ts">
/**
 * 单条聊天消息站内跨会话转发弹窗。
 *
 * 允许客服将当前对话中的任意一条消息（文本/图片/视频/文件）直接转发至
 * 同一账号下的另一对话（如内部核对群、主管私聊或收藏夹），支持无痕去来源与静默发送。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { Bookmark, Forward, RefreshCw, Search, Shield, X } from 'lucide-vue-next'
import { api, type ChatMessageItem, type DialogSummary } from '../../api/client'
import { toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import { dialogAvatarClass, dialogTypeLabel, initialsOf } from '../../utils/chatFormat'

const props = defineProps<{
  open: boolean
  accountId: string
  accountLabel: string
  fromDialog: DialogSummary | null
  message: ChatMessageItem | null
  batchMsgIds?: number[]
  cachedDialogs: DialogSummary[]
}>()

const emit = defineEmits<{ (e: 'close'): void; (e: 'forwarded'): void }>()

const effectiveBatchIds = computed(() =>
  (props.batchMsgIds || []).filter((id) => Number.isFinite(id) && id > 0),
)
const isBatchMode = computed(() => effectiveBatchIds.value.length > 0)
const hasForwardTarget = computed(() => isBatchMode.value || Boolean(props.message))

const search = ref('')
const dialogTypeFilter = ref<'all' | 'private' | 'groups'>('all')
const dropAuthor = ref(false)
const silent = ref(false)
const loadingDialogs = ref(false)
const forwardingId = ref<number | null>(null)
const localDialogs = ref<DialogSummary[]>([])
let loadDialogSeq = 0
let isUnmounted = false

onBeforeUnmount(() => {
  isUnmounted = true
  loadDialogSeq += 1
})

useEscapeKey(
  () => props.open && hasForwardTarget.value && forwardingId.value === null,
  () => emit('close'),
)

async function ensureDialogsLoaded(forceLive = false) {
  const seq = ++loadDialogSeq
  const reqAccId = props.accountId
  if (!reqAccId) {
    localDialogs.value = []
    return
  }
  if (!forceLive && props.cachedDialogs.length > 0) {
    localDialogs.value = props.cachedDialogs
    loadingDialogs.value = false
    return
  }
  if (!forceLive) localDialogs.value = []
  loadingDialogs.value = true
  try {
    const res = await api.listAccountDialogs(reqAccId, { limit: 150 })
    if (isUnmounted || !props.open || seq !== loadDialogSeq || props.accountId !== reqAccId) return
    localDialogs.value = res.dialogs || []
    if (forceLive) toast(`已刷新该账号 ${localDialogs.value.length} 个最近对话`, 'success')
  } catch (e: any) {
    if (!isUnmounted && props.open && seq === loadDialogSeq) {
      toast(e?.message || '加载目标对话列表失败', 'error')
    }
  } finally {
    if (seq === loadDialogSeq) loadingDialogs.value = false
  }
}

watch(
  () => props.open,
  (val) => {
    if (!val) {
      loadDialogSeq += 1
      loadingDialogs.value = false
      return
    }
    search.value = ''
    dialogTypeFilter.value = 'all'
    dropAuthor.value = false
    silent.value = false
    forwardingId.value = null
    void ensureDialogsLoaded(false)
  },
)

const sendableDialogs = computed(() =>
  localDialogs.value.filter((d) => d.can_send && d.dialog_id !== 777000),
)

const forwardFilterCounts = computed(() => {
  let priv = 0
  let groups = 0
  for (const d of sendableDialogs.value) {
    if (d.dialog_type === 'user' || d.dialog_type === 'bot' || d.is_self) priv += 1
    else groups += 1
  }
  return { all: sendableDialogs.value.length, priv, groups }
})

const candidateDialogs = computed(() => {
  const q = search.value.trim().toLowerCase()
  const list = sendableDialogs.value
    .filter((d) => {
      if (dialogTypeFilter.value === 'private') {
        return d.dialog_type === 'user' || d.dialog_type === 'bot' || d.is_self
      }
      if (dialogTypeFilter.value === 'groups') {
        return d.dialog_type !== 'user' && d.dialog_type !== 'bot' && !d.is_self
      }
      return true
    })
    .filter((d) => {
      if (!q) return true
      return (
        d.title.toLowerCase().includes(q) ||
        (d.username || '').toLowerCase().includes(q) ||
        String(d.dialog_id).includes(q)
      )
    })
  // 无搜索词时优先将「收藏夹」置顶便于客服快速留档
  if (!q) {
    return [...list].sort((a, b) => Number(Boolean(b.is_self)) - Number(Boolean(a.is_self)))
  }
  return list
})

const messagePreview = computed(() => {
  if (isBatchMode.value) {
    return `已选中 ${effectiveBatchIds.value.length} 条消息（将按对话原顺序一次性合并转发，支持无痕去来源）`
  }
  if (!props.message) return ''
  const parts: string[] = []
  if (props.message.media_label) parts.push(props.message.media_label)
  if (props.message.text?.trim()) parts.push(props.message.text.trim())
  return parts.join(' · ') || `消息 #${props.message.id}`
})

async function forwardTo(target: DialogSummary) {
  if (forwardingId.value !== null || !props.fromDialog || !hasForwardTarget.value) return
  forwardingId.value = target.dialog_id
  try {
    await api.forwardAccountMessage(props.accountId, {
      from_dialog_id: props.fromDialog.dialog_id,
      from_access_hash: props.fromDialog.access_hash,
      ...(isBatchMode.value
        ? { msg_ids: effectiveBatchIds.value }
        : { msg_id: props.message!.id }),
      to_dialog_id: target.dialog_id,
      to_access_hash: target.access_hash,
      drop_author: dropAuthor.value,
      silent: silent.value,
      to_title: target.title,
    })
    if (isUnmounted) return
    toast(
      isBatchMode.value
        ? `已将 ${effectiveBatchIds.value.length} 条消息批量转发至「${target.title}」`
        : `已将消息转发至「${target.title}」`,
      'success',
    )
    emit('forwarded')
    emit('close')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '转发消息失败', 'error')
  } finally {
    if (!isUnmounted) forwardingId.value = null
  }
}
</script>

<template>
  <div v-if="open && hasForwardTarget" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="forwardingId === null && emit('close')">
    <div class="modal-panel flex max-h-[84vh] w-full max-w-lg flex-col overflow-hidden p-5">
      <div class="flex items-start justify-between gap-3">
        <div class="min-w-0">
          <h3 class="flex items-center gap-2 text-[15px] font-semibold text-[var(--ink)]">
            <Forward class="h-4 w-4 text-[var(--accent)]" />
            <span>{{ isBatchMode ? `批量转发 ${effectiveBatchIds.length} 条消息` : '转发消息至其他对话' }}</span>
          </h3>
          <p class="mt-0.5 truncate text-xs text-[var(--muted)]">
            账号 {{ accountLabel }} · 来源：{{ fromDialog?.title || '-' }}{{ isBatchMode ? `（共 ${effectiveBatchIds.length} 条）` : ` (#${message?.id})` }}
          </p>
        </div>
        <button type="button" class="btn btn-ghost btn-xs !px-1.5" :disabled="forwardingId !== null" @click="emit('close')">
          <X class="h-4 w-4" />
        </button>
      </div>

      <!-- 原消息预览 -->
      <div class="mt-3 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs text-[var(--ink-secondary)]">
        <p class="line-clamp-2 break-words">{{ messagePreview }}</p>
      </div>

      <!-- 转发选项与搜索 -->
      <div class="mt-3 space-y-2.5">
        <div class="flex flex-wrap items-center gap-4 text-xs text-[var(--ink-secondary)]">
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="dropAuthor" type="checkbox" :disabled="forwardingId !== null" />
            <span>无痕转发（隐藏原发送者）</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="silent" type="checkbox" :disabled="forwardingId !== null" />
            <span>静默发送（无提示音）</span>
          </label>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn !px-2 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': dialogTypeFilter === 'all' }"
              @click="dialogTypeFilter = 'all'"
            >
              全部 ({{ forwardFilterCounts.all }})
            </button>
            <button
              type="button"
              class="segmented-btn !px-2 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': dialogTypeFilter === 'private' }"
              @click="dialogTypeFilter = 'private'"
            >
              私聊/收藏 ({{ forwardFilterCounts.priv }})
            </button>
            <button
              type="button"
              class="segmented-btn !px-2 !py-0.5 !text-[11px]"
              :class="{ 'segmented-btn-active': dialogTypeFilter === 'groups' }"
              @click="dialogTypeFilter = 'groups'"
            >
              群组/频道 ({{ forwardFilterCounts.groups }})
            </button>
          </div>
          <button
            type="button"
            class="btn btn-xs !py-0.5 !text-[11px]"
            :disabled="loadingDialogs || forwardingId !== null"
            title="从 Telegram 在线拉取该账号最近 150 个完整对话（避免聚合未读模式下列表不全）"
            @click="ensureDialogsLoaded(true)"
          >
            <RefreshCw class="h-3 w-3" :class="loadingDialogs ? 'animate-spin' : ''" />
            {{ loadingDialogs ? '刷新中…' : '刷新完整列表' }}
          </button>
        </div>

        <div class="relative">
          <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
          <input
            v-model="search"
            class="input !py-1.5 !pl-8 !pr-7 !text-xs"
            placeholder="搜索目标群组 / 联系人 / 收藏夹 / @用户名…"
          />
          <button
            v-if="search"
            type="button"
            class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
            title="清除搜索词"
            @click="search = ''"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </div>
      </div>

      <!-- 可发送目标对话列表 -->
      <div class="mt-3 flex-1 overflow-y-auto rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-1.5">
        <div v-if="loadingDialogs" class="flex items-center justify-center gap-2 py-10 text-xs text-[var(--muted)]">
          <RefreshCw class="h-3.5 w-3.5 animate-spin" />
          正在加载该账号的可发送对话列表…
        </div>
        <div v-else-if="candidateDialogs.length === 0" class="py-10 text-center text-xs text-[var(--muted)]">
          未找到可发送的目标对话
        </div>
        <button
          v-for="d in candidateDialogs"
          :key="d.dialog_id"
          type="button"
          class="flex w-full cursor-pointer items-center justify-between gap-2.5 rounded-[5px] px-2.5 py-2 text-left transition-colors hover:bg-[var(--surface-hover)] disabled:opacity-50"
          :disabled="forwardingId !== null"
          @click="forwardTo(d)"
        >
          <div class="flex min-w-0 items-center gap-2.5">
            <div
              class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[5px] text-[11px] font-bold"
              :class="dialogAvatarClass(d)"
            >
              <Bookmark v-if="d.is_self" class="h-3.5 w-3.5" />
              <Shield v-else-if="d.is_official" class="h-3.5 w-3.5" />
              <span v-else>{{ initialsOf(d.title) }}</span>
            </div>
            <div class="min-w-0">
              <div class="flex items-center gap-1.5">
                <span class="truncate text-xs font-medium text-[var(--ink)]">{{ d.title }}</span>
                <span class="shrink-0 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10px] text-[var(--muted)]">
                  {{ d.is_self ? '收藏夹' : dialogTypeLabel(d.dialog_type) }}
                </span>
              </div>
              <p class="mono truncate text-[10.5px] text-[var(--muted)]">
                {{ d.username ? `@${d.username}` : `ID: ${d.dialog_id}` }}
              </p>
            </div>
          </div>
          <span class="btn btn-xs shrink-0">
            <Forward class="h-3 w-3" />
            {{ forwardingId === d.dialog_id ? '转发中…' : '转发' }}
          </span>
        </button>
      </div>
    </div>
  </div>
</template>
