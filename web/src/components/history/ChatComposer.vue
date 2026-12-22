<script setup lang="ts">
/**
 * 历史消息页底部回复输入栏组件。
 *
 * 支持：引用回复提示条、图片/文件选择、剪贴板 Ctrl+V 粘贴截图与文件、拖拽上传附件、
 * 快捷话术模板插入以及只读对话（如 777000 官方通知或无权限频道）提示。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import {
  BookText,
  FileText,
  ImagePlus,
  Languages,
  Paperclip,
  Plus,
  Search,
  Send,
  Sparkles,
  Trash2,
  X,
} from 'lucide-vue-next'
import {
  api,
  type ChatMessageItem,
  type DialogNoteRecord,
  type DialogSummary,
  type MessageTemplate,
} from '../../api/client'
import { refreshTemplates, askConfirm, store, toast } from '../../stores/app'
import { clearChatDraft, getChatDraft, setChatDraft } from '../../composables/useChatDrafts'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  accountId: string
  dialog: DialogSummary
  replyTarget: ChatMessageItem | null
  recentMessages?: ChatMessageItem[]
}>()

const emit = defineEmits<{
  (e: 'clear-reply'): void
  (
    e: 'sent',
    payload: {
      message: ChatMessageItem
      previewText: string
      autoClaimed?: DialogNoteRecord | null
      crmAdvanced?: boolean
    },
  ): void
}>()

const replyText = ref(getChatDraft(props.accountId, props.dialog.dialog_id))
const pendingImage = ref<File | null>(null)
const pendingImagePreview = ref('')
const pendingAsFile = ref(false)
const fileInputRef = ref<HTMLInputElement | null>(null)
const docInputRef = ref<HTMLInputElement | null>(null)
const showQuickTemplates = ref(false)
const quickTplSearch = ref('')
const showAddQuickTpl = ref(false)
const newQuickTplName = ref('')
const newQuickTplContent = ref('')
const savingQuickTpl = ref(false)
const deletingQuickTplId = ref<string | null>(null)

const filteredQuickTemplates = computed(() => {
  const q = quickTplSearch.value.trim().toLowerCase()
  if (!q) return store.templates
  return store.templates.filter(
    (t) => t.name.toLowerCase().includes(q) || t.content.toLowerCase().includes(q),
  )
})

function canDeleteTemplate(tpl: MessageTemplate): boolean {
  return store.role !== 'support' || tpl.category === 'direct'
}

async function createQuickTemplate() {
  if (savingQuickTpl.value) return
  const name = newQuickTplName.value.trim()
  const content = newQuickTplContent.value.trim()
  if (!name || !content) return toast('请填写快捷话术名称与内容', 'error')
  savingQuickTpl.value = true
  try {
    await api.saveTemplate({ name, category: 'direct', content })
    await refreshTemplates()
    newQuickTplName.value = ''
    newQuickTplContent.value = ''
    showAddQuickTpl.value = false
    toast(`快捷话术「/${name}」已保存`, 'success')
  } catch (e: any) {
    toast(e.message || '保存快捷话术失败', 'error')
  } finally {
    savingQuickTpl.value = false
  }
}

async function removeQuickTemplate(tpl: MessageTemplate) {
  if (deletingQuickTplId.value) return
  const ok = await askConfirm({
    title: '删除团队快捷话术',
    message: `确定永久删除快捷话术「/${tpl.name}」？删除后将从全部群发与私信模板列表中移除。`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  deletingQuickTplId.value = tpl.id
  try {
    await api.deleteTemplate(tpl.id)
    await refreshTemplates()
    toast(`已删除话术「${tpl.name}」`, 'info')
  } catch (e: any) {
    toast(e.message || '删除快捷话术失败', 'error')
  } finally {
    deletingQuickTplId.value = null
  }
}
const sending = ref(false)
const dragOver = ref(false)
/** Telegram UTF-16 计长限制：带图片/文件附件时配文限 1024，纯文本限 4096。 */
const replyUtf16Limit = computed(() => (pendingImage.value ? 1024 : 4096))
const replyUtf16Len = computed(() => replyText.value.trim().length)
const replyOverLimit = computed(() => replyUtf16Len.value > replyUtf16Limit.value)
const showReplyCounter = computed(
  () => replyUtf16Len.value > (pendingImage.value ? 700 : 3200) || replyOverLimit.value,
)
const translateTargetLang = ref('en')
const translatingDraft = ref(false)
const translateEnabled = computed(() => Boolean(store.settings?.translate_enabled))
const aiDraftEnabled = computed(
  () =>
    Boolean(store.settings?.translate_enabled) &&
    store.settings?.translate_provider !== 'deepl',
)
const aiDrafting = ref(false)
const selectedAiRuleId = ref('')
const aiPromptRules = computed(() =>
  store.autoReplyRules.filter((r) => Boolean(r.ai_prompt?.trim() || r.reply_text?.trim())),
)

async function generateAiDraft() {
  if (aiDrafting.value || !props.accountId) return
  const reqAccountId = props.accountId
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${reqAccountId}:${reqDialogId}`
  aiDrafting.value = true
  try {
    const recent = (props.recentMessages || [])
      .filter((m) => Boolean(m.text?.trim()))
      .slice(-8)
      .map((m) => ({ outgoing: m.outgoing, text: m.text }))
    const res = await api.aiDraftInboxReply({
      account_id: reqAccountId,
      dialog_id: reqDialogId,
      access_hash: props.dialog.access_hash,
      sender_name: props.dialog.title,
      rule_id: selectedAiRuleId.value || null,
      recent_messages: recent,
    })
    // 防快速切换对话时旧请求的 AI 拟稿覆盖新对话输入框（仅落盘至原对话草稿，不污染当前输入框）
    if (`${props.accountId}:${props.dialog.dialog_id}` !== reqKey) {
      setChatDraft(reqAccountId, reqDialogId, res.draft)
      return
    }
    replyText.value = res.draft
    const kbNote =
      res.matched_kb_titles && res.matched_kb_titles.length > 0
        ? `（已结合知识库：${res.matched_kb_titles.slice(0, 3).join(' / ')}）`
        : ''
    toast(`AI 已根据最近对话起草回复${kbNote}，请审阅微调后按 Enter 发送`, 'success')
  } catch (e: any) {
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      toast(e.message || 'AI 拟稿失败', 'error')
    }
  } finally {
    aiDrafting.value = false
  }
}

async function translateDraftText() {
  const raw = replyText.value.trim()
  if (!raw || translatingDraft.value) return
  const reqKey = `${props.accountId}:${props.dialog.dialog_id}`
  const targetLang = translateTargetLang.value
  translatingDraft.value = true
  try {
    const res = await api.translateInboxText(raw, targetLang)
    if (`${props.accountId}:${props.dialog.dialog_id}` !== reqKey) return
    replyText.value = res.translated
    toast(`已译为 ${targetLang}，确认无误后按 Enter 发送`, 'success')
  } catch (e: any) {
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      toast(e.message || '翻译失败', 'error')
    }
  } finally {
    translatingDraft.value = false
  }
}

/** 切换对话或账号时自动恢复新对话未发草稿，同时重置待发送附件；搭配 `flush: 'sync'` 杜绝微任务延迟误写回旧/新草稿。 */
let syncingDraft = false
watch(
  () => `${props.accountId}:${props.dialog.dialog_id}`,
  (_next, _prev) => {
    syncingDraft = true
    try {
      replyText.value = getChatDraft(props.accountId, props.dialog.dialog_id)
      showQuickTemplates.value = false
      clearPendingAttachment()
    } finally {
      syncingDraft = false
    }
  },
)

watch(
  replyText,
  (val) => {
    if (syncingDraft) return
    setChatDraft(props.accountId, props.dialog.dialog_id, val)
  },
  { flush: 'sync' },
)

/** 单附件最大允许体积（与后端 25 MB 限制保持一致，提前在客户端即时拦截超大文件）。 */
const MAX_ATTACHMENT_BYTES = 25 * 1024 * 1024

function setPendingAttachment(file: File, asFile = false) {
  if (sending.value) return
  if (file.size > MAX_ATTACHMENT_BYTES) {
    toast('附件体积超过 25 MB 上限，请压缩后再发送', 'error')
    if (fileInputRef.value) fileInputRef.value.value = ''
    if (docInputRef.value) docInputRef.value.value = ''
    return
  }
  clearPendingAttachment()
  pendingImage.value = file
  pendingAsFile.value = asFile || !file.type.startsWith('image/')
  if (!pendingAsFile.value && file.type.startsWith('image/')) {
    pendingImagePreview.value = URL.createObjectURL(file)
  }
}

function clearPendingAttachment() {
  if (pendingImagePreview.value) {
    URL.revokeObjectURL(pendingImagePreview.value)
  }
  pendingImage.value = null
  pendingImagePreview.value = ''
  pendingAsFile.value = false
  if (fileInputRef.value) fileInputRef.value.value = ''
  if (docInputRef.value) docInputRef.value.value = ''
}

function onPickImage(e: Event) {
  const file = (e.target as HTMLInputElement).files?.[0]
  if (file) setPendingAttachment(file, false)
}

function onPickDocument(e: Event) {
  const file = (e.target as HTMLInputElement).files?.[0]
  if (file) setPendingAttachment(file, true)
}

function onComposerPaste(e: ClipboardEvent) {
  if (sending.value) return
  const items = e.clipboardData?.items
  if (items) {
    for (const item of Array.from(items)) {
      if (item.type.startsWith('image/')) {
        const f = item.getAsFile()
        if (f) {
          e.preventDefault()
          setPendingAttachment(f, false)
          toast('已从剪贴板粘贴图片，按 Enter 或点击发送', 'info')
          return
        }
      }
    }
  }
  const files = e.clipboardData?.files
  if (files && files.length > 0) {
    const f = files[0]
    e.preventDefault()
    setPendingAttachment(f, !f.type.startsWith('image/'))
    toast(
      f.type.startsWith('image/') ? '已粘贴图片，按 Enter 或点击发送' : `已粘贴附件 ${f.name}`,
      'info',
    )
  }
}

function onComposerDrop(e: DragEvent) {
  dragOver.value = false
  if (!props.dialog.can_send || sending.value) return
  const f = e.dataTransfer?.files?.[0]
  if (!f) return
  setPendingAttachment(f, !f.type.startsWith('image/'))
  toast(f.type.startsWith('image/') ? '已拖入待发送图片' : `已拖入附件 ${f.name}`, 'info')
}

async function sendReply() {
  // 防止发送中连按 Enter 触发重复发送
  if (!props.accountId || sending.value) return
  const body = replyText.value.trim()
  if (!body && !pendingImage.value) return
  if (replyOverLimit.value) {
    return toast(
      `${pendingImage.value ? '附件配文' : '消息正文'}长度 (${replyUtf16Len.value}) 超过 Telegram 上限 (${replyUtf16Limit.value} UTF-16 字符单位)，请精简后再发送`,
      'error',
    )
  }

  const reqAccountId = props.accountId
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${reqAccountId}:${reqDialogId}`
  sending.value = true
  try {
    let sentMsg: ChatMessageItem
    let autoClaimed: DialogNoteRecord | null = null
    let crmAdvanced = false
    const wasAsFile = pendingAsFile.value
    if (pendingImage.value) {
      const fd = new FormData()
      fd.append('dialog_id', String(reqDialogId))
      if (props.dialog.access_hash !== null && props.dialog.access_hash !== undefined) {
        fd.append('access_hash', String(props.dialog.access_hash))
      }
      if (props.replyTarget) {
        fd.append('reply_to_id', String(props.replyTarget.id))
      }
      if (wasAsFile) {
        fd.append('as_file', '1')
      }
      fd.append('text', body)
      fd.append('dialog_title', props.dialog.title)
      fd.append('file', pendingImage.value, pendingImage.value.name || 'attachment.bin')
      const res = await api.sendAccountMedia(reqAccountId, fd)
      sentMsg = res.message
      autoClaimed = res.auto_claimed ?? null
      crmAdvanced = Boolean(res.crm_advanced)
    } else {
      const res = await api.sendAccountReply(reqAccountId, {
        dialog_id: reqDialogId,
        access_hash: props.dialog.access_hash,
        text: body,
        reply_to_id: props.replyTarget?.id ?? null,
        dialog_title: props.dialog.title,
      })
      sentMsg = res.message
      autoClaimed = res.auto_claimed ?? null
      crmAdvanced = Boolean(res.crm_advanced)
    }

    const previewText = body ? body.slice(0, 120) : wasAsFile ? '[文件]' : '[图片]'
    clearChatDraft(reqAccountId, reqDialogId)
    if (`${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      replyText.value = ''
      clearPendingAttachment()
      emit('clear-reply')
      emit('sent', { message: sentMsg, previewText, autoClaimed, crmAdvanced })
    }
  } catch (e: any) {
    toast(e.message || '发送失败', 'error')
  } finally {
    sending.value = false
  }
}

// `/` 斜杠快捷话术命令面板（输入 `/` 即刻筛选常用模板并支持方向键/回车插入）
const slashActiveIdx = ref(0)
const slashQuery = computed<string | null>(() => {
  if (!replyText.value.startsWith('/')) return null
  if (replyText.value.includes('\n')) return null
  return replyText.value.slice(1).trim().toLowerCase()
})
const slashMatches = computed(() => {
  if (slashQuery.value === null) return []
  const q = slashQuery.value
  const list = store.templates.filter(
    (t) =>
      !q ||
      t.name.toLowerCase().includes(q) ||
      t.content.toLowerCase().includes(q),
  )
  return list.slice(0, 8)
})
const showSlashMenu = computed(() => slashQuery.value !== null && slashMatches.value.length > 0)

watch(slashMatches, () => {
  slashActiveIdx.value = 0
})

function pickSlashTemplate(content: string) {
  replyText.value = content
  slashActiveIdx.value = 0
}

function onComposerKeydown(e: KeyboardEvent) {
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
  if (e.key === 'Enter' && !e.shiftKey) {
    e.preventDefault()
    sendReply()
  }
}

onBeforeUnmount(() => {
  clearPendingAttachment()
})
</script>

<template>
  <div
    class="border-t border-[var(--line-subtle)] bg-[var(--surface)] p-3 transition-colors"
    :class="dragOver ? 'ring-2 ring-inset ring-[var(--accent)] bg-[var(--accent-soft)]' : ''"
    @dragover.prevent="dragOver = true"
    @dragleave.self="dragOver = false"
    @drop.prevent="onComposerDrop"
  >
    <!-- 引用回复条 -->
    <div
      v-if="replyTarget"
      class="mb-2 flex items-center justify-between gap-2 rounded-[5px] bg-[var(--accent-soft)] px-3 py-1.5 text-xs text-[var(--accent)]"
    >
      <span class="truncate">
        引用回复 #{{ replyTarget.id }} · {{ replyTarget.outgoing ? '我' : replyTarget.sender_name }}：
        {{ (replyTarget.text || replyTarget.media_label).slice(0, 60) }}
      </span>
      <button type="button" class="shrink-0 hover:opacity-75" @click="emit('clear-reply')">
        <X class="h-3.5 w-3.5" />
      </button>
    </div>

    <!-- 待发送图片 / 文件附件预览 -->
    <div
      v-if="pendingImage"
      class="mb-2 flex items-center justify-between gap-3 rounded-[5px] bg-[var(--surface-alt)] px-3 py-2 text-xs"
    >
      <div class="flex min-w-0 items-center gap-2.5">
        <img
          v-if="pendingImagePreview"
          :src="pendingImagePreview"
          alt="待发送图片预览"
          class="h-11 w-11 shrink-0 rounded-[4px] object-cover"
        />
        <div
          v-else
          class="flex h-11 w-11 shrink-0 items-center justify-center rounded-[4px] bg-[var(--surface)] text-[var(--ink)]"
        >
          <FileText class="h-5 w-5" />
        </div>
        <div class="min-w-0">
          <div class="truncate font-medium text-[var(--ink)]">{{ pendingImage.name || '剪贴板图片.png' }}</div>
          <div class="tabular-nums text-[11px] text-[var(--muted)]">
            {{ Math.max(1, Math.round(pendingImage.size / 1024)) }} KB ·
            {{ pendingAsFile ? '作为文件附件发送' : '作为图片发送' }}（可附加文字配文）
          </div>
        </div>
      </div>
      <button
        type="button"
        class="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-[4px] text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)] disabled:opacity-40"
        :disabled="sending"
        title="移除附件"
        @click="clearPendingAttachment"
      >
        <X class="h-3.5 w-3.5" />
      </button>
    </div>

    <!-- `/` 斜杠快捷话术浮动面板 -->
    <div
      v-if="showSlashMenu"
      class="mb-2 max-h-48 overflow-y-auto rounded-[8px] border border-[var(--accent-ring)] bg-[var(--surface)] p-1.5 shadow-lg"
    >
      <div class="mb-1 flex items-center justify-between px-2 text-[10.5px] font-medium text-[var(--muted)]">
        <span>快捷话术命令（↑↓ 选择 · Enter / Tab 填入 · Esc 取消）</span>
        <span class="tabular-nums">{{ slashMatches.length }} 条</span>
      </div>
      <button
        v-for="(tpl, idx) in slashMatches"
        :key="tpl.id"
        type="button"
        class="flex w-full cursor-pointer items-baseline justify-between gap-3 rounded-[6px] px-2.5 py-1.5 text-left text-xs transition"
        :class="
          idx === slashActiveIdx
            ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
            : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
        "
        @mousedown.prevent="pickSlashTemplate(tpl.content)"
      >
        <span class="shrink-0 font-semibold">/{{ tpl.name }}</span>
        <span class="truncate text-[11px] text-[var(--muted)]">{{ tpl.content }}</span>
      </button>
    </div>

    <!-- 快捷话术模板弹出面板 -->
    <div
      v-if="showQuickTemplates"
      class="mb-2 max-h-60 space-y-2 overflow-y-auto rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2.5"
    >
      <div class="flex items-center justify-between px-0.5 text-[11px] font-semibold text-[var(--muted)]">
        <span>快捷话术模板（点击填入，输入框键入 / 亦可速查）</span>
        <div class="flex items-center gap-2">
          <button
            type="button"
            class="inline-flex cursor-pointer items-center gap-0.5 font-medium text-[var(--accent)] hover:underline"
            @click="showAddQuickTpl = !showAddQuickTpl"
          >
            <Plus class="h-3 w-3" />
            {{ showAddQuickTpl ? '收起新建' : '新增快捷话术' }}
          </button>
          <button type="button" @click="showQuickTemplates = false"><X class="h-3 w-3" /></button>
        </div>
      </div>
      <div
        v-if="showAddQuickTpl"
        class="space-y-1.5 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2 text-xs"
      >
        <input
          v-model="newQuickTplName"
          maxlength="120"
          class="input !py-1 !text-xs"
          placeholder="话术简名（如：付款方式 / 售后说明，支持 / 匹配）"
          @keydown.escape.stop="(e) => { if (!e.isComposing && !savingQuickTpl) showAddQuickTpl = false }"
        />
        <textarea
          v-model="newQuickTplContent"
          rows="2"
          maxlength="8192"
          class="textarea !py-1.5 !text-xs"
          placeholder="输入完整客服快捷回复正文…"
          @keydown.escape.stop="(e) => { if (!e.isComposing && !savingQuickTpl) showAddQuickTpl = false }"
        ></textarea>
        <div class="flex justify-end gap-1.5">
          <button type="button" class="btn btn-xs" :disabled="savingQuickTpl" @click="showAddQuickTpl = false">取消</button>
          <button
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="savingQuickTpl || !newQuickTplName.trim() || !newQuickTplContent.trim()"
            @click="createQuickTemplate"
          >
            {{ savingQuickTpl ? '保存中…' : '保存私聊话术' }}
          </button>
        </div>
      </div>
      <div v-if="store.templates.length === 0" class="px-1 py-2 text-xs text-[var(--muted)]">
        暂无已保存模板，可点击右上角「新增快捷话术」立即创建。
      </div>
      <template v-else>
        <div v-if="store.templates.length > 4" class="relative">
          <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
          <input
            v-model="quickTplSearch"
            class="input !h-7 !bg-[var(--surface)] !py-0.5 !pl-7 !pr-7 !text-xs"
            placeholder="搜索快捷话术名称或正文…"
          />
          <button
            v-if="quickTplSearch"
            type="button"
            class="absolute right-1.5 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
            title="清除搜索词"
            @click="quickTplSearch = ''"
          >
            <X class="h-3 w-3" />
          </button>
        </div>
        <div v-if="filteredQuickTemplates.length === 0" class="px-1 py-1.5 text-xs text-[var(--muted)]">
          未找到匹配的快捷话术
        </div>
        <div v-else class="flex flex-wrap gap-1.5">
          <div
            v-for="tpl in filteredQuickTemplates"
            :key="tpl.id"
            class="inline-flex items-center overflow-hidden rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)]"
          >
            <button
              type="button"
              class="cursor-pointer px-2 py-1 text-[11.5px] font-medium text-[var(--ink)] hover:bg-[var(--surface-hover)]"
              :title="tpl.content"
              @click="
                () => {
                  replyText = replyText ? `${replyText}\n${tpl.content}` : tpl.content
                  showQuickTemplates = false
                }
              "
            >
              /{{ tpl.name }}
            </button>
            <button
              v-if="canDeleteTemplate(tpl)"
              type="button"
              class="cursor-pointer border-l border-[var(--line-subtle)] px-1.5 py-1 text-[var(--muted)] hover:bg-rose-500/10 hover:text-rose-600 disabled:opacity-40 dark:hover:text-rose-400"
              :disabled="deletingQuickTplId === tpl.id"
              title="删除该快捷话术"
              @click.stop="removeQuickTemplate(tpl)"
            >
              <Trash2 class="h-2.5 w-2.5" />
            </button>
          </div>
        </div>
      </template>
    </div>

    <div
      v-if="!dialog.can_send"
      class="rounded-[5px] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs text-[var(--muted)]"
    >
      当前对话为只读通知（如 777000 官方通知或无发布权限的广播频道），仅支持查看图片/消息与导出历史。
    </div>

    <div v-else class="flex items-end gap-1.5">
      <input
        ref="fileInputRef"
        type="file"
        accept="image/*"
        class="hidden"
        @change="onPickImage"
      />
      <input ref="docInputRef" type="file" class="hidden" @change="onPickDocument" />
      <button
        type="button"
        class="btn h-10 w-10 shrink-0 !p-0"
        :disabled="sending"
        title="选择图片发送（也支持直接粘贴截图）"
        @click="fileInputRef?.click()"
      >
        <ImagePlus class="h-4 w-4" />
      </button>
      <button
        type="button"
        class="btn h-10 w-10 shrink-0 !p-0"
        :disabled="sending"
        title="发送文件附件（最大 25 MB）"
        @click="docInputRef?.click()"
      >
        <Paperclip class="h-4 w-4" />
      </button>
      <button
        type="button"
        class="btn h-10 w-10 shrink-0 !p-0"
        :class="showQuickTemplates ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
        title="插入常用话术模板"
        @click="showQuickTemplates = !showQuickTemplates"
      >
        <BookText class="h-4 w-4" />
      </button>
      <div
        v-if="aiDraftEnabled"
        class="flex h-10 shrink-0 items-center overflow-hidden rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]"
        title="根据当前聊天上下文与知识库规则，让 AI 起草一条人工审阅回复"
      >
        <AppSelect
          v-if="aiPromptRules.length > 0"
          v-model="selectedAiRuleId"
          :options="[
            { value: '', label: '默认人设' },
            ...aiPromptRules.map((r) => ({ value: r.id, label: r.name })),
          ]"
          size="inline"
          fit
          align="right"
          :menu-min-width="156"
          class="max-w-[116px]"
          title="选择套用的自动回复知识库人设"
        />
        <button
          type="button"
          class="inline-flex h-full items-center gap-1 px-2.5 text-[11.5px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)] disabled:opacity-40"
          :class="aiPromptRules.length > 0 ? 'border-l border-[var(--line-subtle)]' : ''"
          :disabled="aiDrafting"
          @click="generateAiDraft"
        >
          <Sparkles class="h-3.5 w-3.5" :class="aiDrafting ? 'animate-spin' : ''" />
          <span class="hidden sm:inline">{{ aiDrafting ? '拟稿中…' : 'AI 拟稿' }}</span>
        </button>
      </div>
      <div
        v-if="translateEnabled"
        class="flex h-10 shrink-0 items-center overflow-hidden rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]"
        title="将输入框文案一键翻译成目标语言"
      >
        <AppSelect
          v-model="translateTargetLang"
          :options="[
            { value: 'en', label: 'EN', hint: 'English' },
            { value: 'ru', label: 'RU', hint: 'Русский' },
            { value: 'es', label: 'ES', hint: 'Español' },
            { value: 'ja', label: 'JA', hint: '日本語' },
            { value: 'ko', label: 'KO', hint: '한국어' },
            { value: 'vi', label: 'VI', hint: 'Tiếng Việt' },
            { value: 'th', label: 'TH', hint: 'ไทย' },
            { value: 'id', label: 'ID', hint: 'Bahasa Indonesia' },
            { value: 'zh-TW', label: '繁', hint: '繁體中文' },
            { value: 'zh-CN', label: '简', hint: '简体中文' },
          ]"
          size="inline"
          fit
          align="right"
          :searchable="false"
          :menu-min-width="136"
        />
        <button
          type="button"
          class="inline-flex h-full items-center justify-center border-l border-[var(--line-subtle)] px-2 text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--accent)] disabled:opacity-40"
          :disabled="translatingDraft || !replyText.trim()"
          title="将输入内容翻译为左侧所选语种"
          @click="translateDraftText"
        >
          <Languages class="h-3.5 w-3.5" :class="translatingDraft ? 'animate-pulse text-[var(--accent)]' : ''" />
        </button>
      </div>
      <textarea
        v-model="replyText"
        rows="1"
        class="textarea min-h-[40px] max-h-28 flex-1 resize-none py-2.5 leading-snug"
        :placeholder="
          pendingImage
            ? '输入附件配文（可选，Enter 发送）…'
            : '输入回复内容，输入 / 唤出快捷话术，支持 Ctrl+V 粘贴截图…（Enter 发送，Shift+Enter 换行）'
        "
        @keydown="onComposerKeydown"
        @paste="onComposerPaste"
      ></textarea>
      <button
        class="btn btn-accent h-10 shrink-0 px-4"
        :disabled="sending || replyOverLimit || (!replyText.trim() && !pendingImage)"
        @click="sendReply"
      >
        <Send class="h-3.5 w-3.5" />
        <span>{{ sending ? '发送中…' : '发送' }}</span>
      </button>
    </div>
    <div
      v-if="dialog.can_send && showReplyCounter"
      class="mt-1 flex items-center justify-end gap-2 text-[11px] tabular-nums"
      :class="replyOverLimit ? 'font-semibold text-rose-600 dark:text-rose-400' : 'text-amber-600 dark:text-amber-400'"
    >
      <span v-if="replyOverLimit">
        已超出 Telegram {{ pendingImage ? '附件配文' : '单条消息' }}上限（{{ replyUtf16Limit }} UTF-16 单位）
      </span>
      <span>{{ replyUtf16Len }} / {{ replyUtf16Limit }}</span>
    </div>
  </div>
</template>
