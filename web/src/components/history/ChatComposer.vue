<script setup lang="ts">
/**
 * 历史消息页底部回复输入栏组件。
 *
 * 支持：引用回复提示条、图片/文件选择、剪贴板 Ctrl+V 粘贴截图与文件、拖拽上传附件、
 * 快捷话术模板插入以及只读对话（如 777000 官方通知或无权限频道）提示。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import {
  BellOff,
  BookText,
  Clock,
  EyeOff,
  FileText,
  ImagePlus,
  Languages,
  Link2Off,
  Paperclip,
  Plus,
  Search,
  Send,
  Sparkles,
  Trash2,
  WandSparkles,
  X,
} from 'lucide-vue-next'
import {
  api,
  checkTelegramHtmlTagBalance,
  type AiPolishStyle,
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
      scheduled?: boolean
      autoClaimed?: DialogNoteRecord | null
      crmAdvanced?: boolean
    },
  ): void
}>()

const replyText = ref(getChatDraft(props.accountId, props.dialog.dialog_id))
const pendingImage = ref<File | null>(null)
const pendingImagePreview = ref('')
const pendingAsFile = ref(false)
const pendingSpoiler = ref(false)
const sendSilent = ref(false)
const sendNoWebpage = ref(false)
const sendParseMode = ref<'plain' | 'markdown' | 'html'>(loadSavedParseMode())

function loadSavedParseMode(): 'plain' | 'markdown' | 'html' {
  try {
    const v = localStorage.getItem('tg_chat_parse_mode')
    if (v === 'markdown' || v === 'html') return v
  } catch {
    // ignore storage errors
  }
  return 'plain'
}

function cycleParseMode() {
  const next: 'plain' | 'markdown' | 'html' =
    sendParseMode.value === 'plain'
      ? 'markdown'
      : sendParseMode.value === 'markdown'
        ? 'html'
        : 'plain'
  sendParseMode.value = next
  try {
    localStorage.setItem('tg_chat_parse_mode', next)
  } catch {
    // ignore storage errors
  }
}

/**
 * 插入快捷话术模板时，按当前对话上下文安全展开随机码（`{{rand4}}` / `{{rand6}}` / `{{rand8}}`）、
 * Spintax（`{你好|哈喽}`，兼容嵌套如 `{欢迎 {{name}}|您好 {{name}}}`）与常用变量
 * （`{{name}}` / `{{first_name}}` / `{first_name}` / `{{username}}` / `{{group_title}}` / `{{date}}` / `{{time}}`），
 * 先保护变量占位符再展开 Spintax，最后单遍替换变量，杜绝客户昵称含 `{`/`|` 触发二次注入。
 */
function hydrateTemplateForDialog(raw: string): string {
  const randAlphabet = 'abcdefghjkmnpqrstuvwxyz23456789'
  const genRand = (width: number) => {
    let out = ''
    for (let i = 0; i < width; i++) {
      out += randAlphabet[Math.floor(Math.random() * randAlphabet.length)]
    }
    return out
  }
  const now = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  const dateStr = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`
  const timeStr = `${pad(now.getHours())}:${pad(now.getMinutes())}`
  const nameVal = (props.dialog.title || '').trim() || '朋友'
  const unameRaw = (props.dialog.username || '').trim().replace(/^@/, '')
  const unameVal = unameRaw ? `@${unameRaw}` : nameVal
  const vars: Record<string, string> = {
    name: nameVal,
    first_name: nameVal,
    username: unameVal,
    group_title: nameVal,
    group: nameVal,
    chat_title: nameVal,
    date: dateStr,
    time: timeStr,
  }

  // 1. 先展开 {{rand4}} / {{rand6}} / {{rand8}}（与后端 render_spintax 对齐）
  let work = raw
    .replace(/\{\{rand4\}\}/g, () => genRand(4))
    .replace(/\{\{rand6\}\}/g, () => genRand(6))
    .replace(/\{\{rand8\}\}/g, () => genRand(8))

  // 2. 用私用区哨兵临时保护已知变量占位符，使 `{欢迎 {{name}}|您好 {{name}}}` 能正确展开 Spintax 且客户名不会注入语法
  const savedKeys: string[] = []
  work = work.replace(/\{\{([a-z_]+)\}\}|\{([a-z_]+)\}/g, (match, k1?: string, k2?: string) => {
    const key = k1 || k2 || ''
    if (!Object.prototype.hasOwnProperty.call(vars, key)) return match
    const idx = savedKeys.length
    savedKeys.push(key)
    return `\uE000${idx}\uE001`
  })

  // 3. 由内向外迭代展开 Spintax `{a|b|c}`（最多 128 次防异常输入死循环）
  for (let i = 0; i < 128; i++) {
    const next = work.replace(/\{([^{}\r\n]+\|[^{}\r\n]+)\}/g, (_m, inner: string) => {
      const parts = inner.split('|')
      return parts[Math.floor(Math.random() * parts.length)] ?? ''
    })
    if (next === work) break
    work = next
  }

  // 4. 单遍回填受保护变量（不再二次扫描客户名内容）
  return work.replace(/\uE000(\d+)\uE001/g, (_m, idxStr: string) => {
    const key = savedKeys[Number(idxStr)]
    return key ? vars[key] : ''
  })
}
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
    if (isUnmounted) return
    await refreshTemplates()
    if (isUnmounted) return
    newQuickTplName.value = ''
    newQuickTplContent.value = ''
    showAddQuickTpl.value = false
    toast(`快捷话术「/${name}」已保存`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存快捷话术失败', 'error')
  } finally {
    if (!isUnmounted) savingQuickTpl.value = false
  }
}

async function removeQuickTemplate(tpl: MessageTemplate) {
  if (deletingQuickTplId.value) return
  deletingQuickTplId.value = tpl.id
  try {
    const ok = await askConfirm({
      title: '删除团队快捷话术',
      message: `确定永久删除快捷话术「/${tpl.name}」？删除后将从全部群发与私信模板列表中移除。`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTemplate(tpl.id)
    if (isUnmounted) return
    await refreshTemplates()
    toast(`已删除话术「${tpl.name}」`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除快捷话术失败', 'error')
  } finally {
    if (!isUnmounted) deletingQuickTplId.value = null
  }
}
const sending = ref(false)
const dragOver = ref(false)
const showScheduleBar = ref(false)
const scheduleLocal = ref('')

function formatLocalDatetime(dt: Date): string {
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${dt.getFullYear()}-${pad(dt.getMonth() + 1)}-${pad(dt.getDate())}T${pad(dt.getHours())}:${pad(dt.getMinutes())}`
}

function applySchedulePreset(kind: '30m' | '2h' | 'tomorrow9') {
  const now = new Date()
  if (kind === '30m') {
    scheduleLocal.value = formatLocalDatetime(new Date(now.getTime() + 30 * 60000))
  } else if (kind === '2h') {
    scheduleLocal.value = formatLocalDatetime(new Date(now.getTime() + 120 * 60000))
  } else {
    const tmr = new Date(now)
    tmr.setDate(tmr.getDate() + 1)
    tmr.setHours(9, 0, 0, 0)
    scheduleLocal.value = formatLocalDatetime(tmr)
  }
  showScheduleBar.value = true
}

function toggleScheduleBar() {
  showScheduleBar.value = !showScheduleBar.value
  if (showScheduleBar.value && !scheduleLocal.value) {
    applySchedulePreset('30m')
  }
}

function clearSchedule() {
  scheduleLocal.value = ''
  showScheduleBar.value = false
}

const scheduledEpochSec = computed<number | null>(() => {
  const raw = scheduleLocal.value.trim()
  if (!raw) return null
  const ms = new Date(raw).getTime()
  if (!Number.isFinite(ms)) return null
  return Math.floor(ms / 1000)
})
/** Telegram UTF-16 计长限制：带图片/文件附件时配文限 1024，纯文本限 4096。 */
const replyUtf16Limit = computed(() => (pendingImage.value ? 1024 : 4096))
const replyUtf16Len = computed(() => replyText.value.trim().length)
const replyOverLimit = computed(() => replyUtf16Len.value > replyUtf16Limit.value)
const replyHtmlWarning = computed(() =>
  sendParseMode.value === 'html' ? checkTelegramHtmlTagBalance(replyText.value) : '',
)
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
let isUnmounted = false
let aiDraftSeq = 0
let translateSeq = 0
let polishSeq = 0

const polishingDraft = ref(false)
const showPolishMenu = ref(false)
const AI_POLISH_OPTIONS: { key: AiPolishStyle; label: string; desc: string }[] = [
  { key: 'professional', label: '商务得体', desc: '礼貌专业、条理清晰' },
  { key: 'persuasive', label: '高转化促单', desc: '突出价值与行动引导' },
  { key: 'concise', label: '精简干练', desc: '1-2 句真人即时口语' },
  { key: 'polite_decline', label: '礼貌婉拒', desc: '温和拒绝并留体面台阶' },
]

async function polishDraftText(style: AiPolishStyle) {
  const raw = replyText.value.trim()
  if (!raw || polishingDraft.value) return
  const seq = ++polishSeq
  const reqKey = `${props.accountId}:${props.dialog.dialog_id}`
  showPolishMenu.value = false
  polishingDraft.value = true
  try {
    const res = await api.aiPolishInboxDraft(raw, style)
    if (isUnmounted || seq !== polishSeq || `${props.accountId}:${props.dialog.dialog_id}` !== reqKey) {
      return
    }
    if (res.polished) {
      replyText.value = res.polished
      toast('已完成 AI 语气润色（金额/链接/变量已原样保护），确认后按 Enter 发送', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted && seq === polishSeq && `${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      toast(e?.message || 'AI 润色失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === polishSeq) polishingDraft.value = false
  }
}

async function generateAiDraft() {
  if (!props.accountId) return
  const seq = ++aiDraftSeq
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
    if (isUnmounted || seq !== aiDraftSeq || `${props.accountId}:${props.dialog.dialog_id}` !== reqKey) {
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
    if (!isUnmounted && seq === aiDraftSeq && `${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      toast(e?.message || 'AI 拟稿失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === aiDraftSeq) aiDrafting.value = false
  }
}

async function translateDraftText() {
  const raw = replyText.value.trim()
  if (!raw) return
  const seq = ++translateSeq
  const reqKey = `${props.accountId}:${props.dialog.dialog_id}`
  const targetLang = translateTargetLang.value
  translatingDraft.value = true
  try {
    const res = await api.translateInboxText(raw, targetLang)
    if (isUnmounted || seq !== translateSeq || `${props.accountId}:${props.dialog.dialog_id}` !== reqKey) return
    replyText.value = res.translated
    toast(`已译为 ${targetLang}，确认无误后按 Enter 发送`, 'success')
  } catch (e: any) {
    if (!isUnmounted && seq === translateSeq && `${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      toast(e?.message || '翻译失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === translateSeq) translatingDraft.value = false
  }
}

/** 切换对话或账号时自动恢复新对话未发草稿，同时重置待发送附件与在途 AI/翻译态；搭配 `flush: 'sync'` 杜绝微任务延迟误写回旧/新草稿。 */
let syncingDraft = false
watch(
  () => `${props.accountId}:${props.dialog.dialog_id}`,
  (_next, _prev) => {
    aiDraftSeq += 1
    translateSeq += 1
    polishSeq += 1
    aiDrafting.value = false
    translatingDraft.value = false
    polishingDraft.value = false
    showPolishMenu.value = false
    syncingDraft = true
    try {
      replyText.value = getChatDraft(props.accountId, props.dialog.dialog_id)
      showQuickTemplates.value = false
      showScheduleBar.value = false
      scheduleLocal.value = ''
      sendSilent.value = false
      sendNoWebpage.value = false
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
  pendingSpoiler.value = false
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

  const schedSec = scheduledEpochSec.value
  if (schedSec !== null) {
    const nowSec = Math.floor(Date.now() / 1000)
    if (schedSec < nowSec + 60) {
      return toast('定时发送时间需至少晚于当前时刻 1 分钟', 'error')
    }
    if (schedSec > nowSec + 365 * 86400) {
      return toast('Telegram 原生定时发送最远支持未来 365 天之内', 'error')
    }
  }

  const reqAccountId = props.accountId
  const reqDialogId = props.dialog.dialog_id
  const reqKey = `${reqAccountId}:${reqDialogId}`
  const schedLabel = scheduleLocal.value.replace('T', ' ')
  sending.value = true
  try {
    let sentMsg: ChatMessageItem
    let isScheduled = false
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
      if (schedSec !== null) {
        fd.append('schedule_date', String(schedSec))
      }
      if (wasAsFile) {
        fd.append('as_file', '1')
      }
      if (sendSilent.value) {
        fd.append('silent', '1')
      }
      if (!wasAsFile && pendingSpoiler.value) {
        fd.append('spoiler', '1')
      }
      if (sendParseMode.value !== 'plain') {
        fd.append('parse_mode', sendParseMode.value)
      }
      fd.append('text', body)
      fd.append('dialog_title', props.dialog.title)
      fd.append('file', pendingImage.value, pendingImage.value.name || 'attachment.bin')
      const res = await api.sendAccountMedia(reqAccountId, fd)
      sentMsg = res.message
      isScheduled = Boolean(res.scheduled)
      autoClaimed = res.auto_claimed ?? null
      crmAdvanced = Boolean(res.crm_advanced)
    } else {
      const res = await api.sendAccountReply(reqAccountId, {
        dialog_id: reqDialogId,
        access_hash: props.dialog.access_hash,
        text: body,
        reply_to_id: props.replyTarget?.id ?? null,
        dialog_title: props.dialog.title,
        schedule_date: schedSec,
        silent: sendSilent.value,
        no_webpage: sendNoWebpage.value,
        parse_mode: sendParseMode.value,
      })
      sentMsg = res.message
      isScheduled = Boolean(res.scheduled)
      autoClaimed = res.auto_claimed ?? null
      crmAdvanced = Boolean(res.crm_advanced)
    }

    const previewText = body ? body.slice(0, 120) : wasAsFile ? '[文件]' : '[图片]'
    clearChatDraft(reqAccountId, reqDialogId)
    if (!isUnmounted && `${props.accountId}:${props.dialog.dialog_id}` === reqKey) {
      replyText.value = ''
      scheduleLocal.value = ''
      showScheduleBar.value = false
      clearPendingAttachment()
      emit('clear-reply')
      emit('sent', { message: sentMsg, previewText, scheduled: isScheduled, autoClaimed, crmAdvanced })
      if (isScheduled) {
        toast(`已加入 Telegram 原生定时发送队列（预计 ${schedLabel} 自动发出）`, 'success')
      }
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '发送失败', 'error')
  } finally {
    if (!isUnmounted) sending.value = false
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
  replyText.value = hydrateTemplateForDialog(content)
  slashActiveIdx.value = 0
}

function appendQuickTemplate(content: string) {
  const hydrated = hydrateTemplateForDialog(content)
  replyText.value = replyText.value ? `${replyText.value}\n${hydrated}` : hydrated
  showQuickTemplates.value = false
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
  isUnmounted = true
  aiDraftSeq += 1
  translateSeq += 1
  polishSeq += 1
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
    <!-- Telegram 原生定时发送选择栏 -->
    <div
      v-if="showScheduleBar && dialog.can_send"
      class="mb-2 flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-amber-300/70 bg-amber-50/75 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/10 dark:text-amber-100"
    >
      <div class="flex flex-wrap items-center gap-1.5">
        <Clock class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-300" />
        <span class="font-semibold">Telegram 原生定时发送：</span>
        <input
          v-model="scheduleLocal"
          type="datetime-local"
          class="input !h-7 !w-auto !bg-[var(--surface)] !px-2 !py-0.5 !text-xs tabular-nums"
        />
        <button type="button" class="btn btn-xs" @click="applySchedulePreset('30m')">+30分钟</button>
        <button type="button" class="btn btn-xs" @click="applySchedulePreset('2h')">+2小时</button>
        <button type="button" class="btn btn-xs" @click="applySchedulePreset('tomorrow9')">明早 09:00</button>
      </div>
      <button type="button" class="btn btn-ghost btn-xs" @click="clearSchedule">
        <X class="h-3 w-3" />
        取消定时
      </button>
    </div>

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
          <div class="flex flex-wrap items-center gap-2 tabular-nums text-[11px] text-[var(--muted)]">
            <span>
              {{ Math.max(1, Math.round(pendingImage.size / 1024)) }} KB ·
              {{ pendingAsFile ? '作为文件附件发送' : '作为图片发送' }}（可附加文字配文）
            </span>
            <label
              v-if="!pendingAsFile && pendingImagePreview"
              class="inline-flex cursor-pointer items-center gap-1 rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--ink-secondary)]"
              title="开启后图片将以 Telegram 原生模糊剧透遮罩发送，接收方点击后才清晰显示"
            >
              <input v-model="pendingSpoiler" type="checkbox" class="rounded" />
              <EyeOff class="h-3 w-3 text-indigo-500" />
              <span>剧透遮罩</span>
            </label>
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
              @click="appendQuickTemplate(tpl.content)"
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
      v-if="dialog.can_send && sendParseMode !== 'plain'"
      class="mb-1.5 flex flex-wrap items-center justify-between gap-2 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1 text-[11px] text-[var(--muted)]"
    >
      <span v-if="sendParseMode === 'markdown'">
        <strong class="text-[var(--accent)]">Markdown 富文本模式</strong>：支持
        <code class="mono">**粗体**</code> <code class="mono">*斜体*</code> <code class="mono">`代码`</code>
        <code class="mono">[链接](https://...)</code>
      </span>
      <span v-else>
        <strong class="text-[var(--accent)]">HTML 富文本模式</strong>：支持
        <code class="mono">&lt;b&gt;粗体&lt;/b&gt;</code> <code class="mono">&lt;i&gt;斜体&lt;/i&gt;</code>
        <code class="mono">&lt;code&gt;代码&lt;/code&gt;</code> <code class="mono">&lt;tg-spoiler&gt;防剧透&lt;/tg-spoiler&gt;</code>
      </span>
      <button type="button" class="text-[10.5px] text-[var(--accent)] hover:underline" @click="sendParseMode = 'plain'">
        切回纯文本
      </button>
    </div>
    <div
      v-if="replyHtmlWarning"
      class="rounded-[5px] border border-rose-300/80 bg-rose-50/80 px-2.5 py-1 text-[11px] font-medium text-rose-700 dark:border-rose-500/35 dark:bg-rose-500/10 dark:text-rose-200"
    >
      ⚠ {{ replyHtmlWarning }}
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
      <button
        type="button"
        class="btn h-10 w-10 shrink-0 !p-0"
        :class="scheduledEpochSec !== null || showScheduleBar ? '!bg-amber-500 !text-white' : ''"
        :disabled="sending"
        title="Telegram 原生定时发送（文字与附件均支持服务端到点自动投递）"
        @click="toggleScheduleBar"
      >
        <Clock class="h-4 w-4" />
      </button>
      <button
        type="button"
        class="btn h-10 w-10 shrink-0 !p-0"
        :class="sendSilent ? '!bg-indigo-600 !text-white' : ''"
        :disabled="sending"
        :title="sendSilent ? '已开启静默无声发送（对方不响提示音）' : '开启静默无声发送（深夜通知/频道静默推送不打扰对方）'"
        @click="sendSilent = !sendSilent"
      >
        <BellOff class="h-4 w-4" />
      </button>
      <button
        type="button"
        class="btn h-10 shrink-0 px-2 text-[11px] font-semibold"
        :class="sendParseMode !== 'plain' ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
        :disabled="sending"
        :title="
          sendParseMode === 'plain'
            ? '当前：纯文本模式（点击切换 Markdown / HTML 富文本发送，同时支持图片/附件配文）'
            : `当前：${sendParseMode.toUpperCase()} 富文本模式（点击循环切换格式）`
        "
        @click="cycleParseMode"
      >
        {{ sendParseMode === 'plain' ? '纯' : sendParseMode === 'markdown' ? 'MD' : 'HTML' }}
      </button>
      <button
        v-if="!pendingImage"
        type="button"
        class="btn h-10 w-10 shrink-0 !p-0"
        :class="sendNoWebpage ? '!bg-slate-700 !text-white dark:!bg-slate-600' : ''"
        :disabled="sending"
        :title="sendNoWebpage ? '已关闭消息内网址的网页预览卡片' : '发送链接时关闭 Telegram 网页预览卡片（no_webpage）'"
        @click="sendNoWebpage = !sendNoWebpage"
      >
        <Link2Off class="h-4 w-4" />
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
      <div v-if="aiDraftEnabled" class="relative shrink-0">
        <button
          type="button"
          class="btn h-10 px-2.5 text-[11.5px]"
          :disabled="polishingDraft || !replyText.trim()"
          title="将输入框已手打的简略草稿一键 AI 润色为商务得体 / 促单 / 精简 / 礼貌婉拒语气"
          @click="showPolishMenu = !showPolishMenu"
        >
          <WandSparkles class="h-3.5 w-3.5 text-violet-500" :class="polishingDraft ? 'animate-pulse' : ''" />
          <span class="hidden sm:inline">{{ polishingDraft ? '润色中…' : '润色' }}</span>
        </button>
        <div
          v-if="showPolishMenu"
          class="absolute bottom-11 right-0 z-30 w-52 rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1.5 shadow-xl"
        >
          <button
            v-for="opt in AI_POLISH_OPTIONS"
            :key="opt.key"
            type="button"
            class="flex w-full cursor-pointer flex-col rounded-[6px] px-2.5 py-1.5 text-left hover:bg-[var(--surface-alt)]"
            @click="polishDraftText(opt.key)"
          >
            <span class="text-xs font-semibold text-[var(--ink)]">{{ opt.label }}</span>
            <span class="text-[10.5px] text-[var(--muted)]">{{ opt.desc }}</span>
          </button>
        </div>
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
        class="btn h-10 shrink-0 px-4"
        :class="scheduledEpochSec !== null ? '!bg-amber-600 !text-white hover:!bg-amber-700' : 'btn-accent'"
        :disabled="sending || replyOverLimit || (!replyText.trim() && !pendingImage)"
        @click="sendReply"
      >
        <Clock v-if="scheduledEpochSec !== null" class="h-3.5 w-3.5" />
        <Send v-else class="h-3.5 w-3.5" />
        <span>{{ sending ? '发送中…' : scheduledEpochSec !== null ? '定时发送' : '发送' }}</span>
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
