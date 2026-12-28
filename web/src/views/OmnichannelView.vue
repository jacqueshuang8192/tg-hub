<script setup lang="ts">
/**
 * 全渠道社媒与统一收件箱工作台（参考 Chatwoot 全渠道设计）。
 *
 * 三大清爽分栏视图：
 * 1. 「统一收件箱」：Chatwoot 经典三栏（渠道/状态筛选会话流 + 对外回复/内部私密备注双模聊天栏 + 跨渠道客户档案与自定义属性）；
 * 2. 「社媒渠道接入」：11 大社媒与通讯渠道向导（WhatsApp/Messenger/Instagram/LINE/TikTok/X/企微/QQ/官网小组件/Custom API），一键复制回调 URL / 嵌入脚本、在线连通自检、沙盒模拟来信与广播；
 * 3. 「联系人与快捷宏」：Chatwoot 多动作一键客服宏（Macros）编排与跨渠道联系人查重合并（Contact Merge）。
 */
import { computed, nextTick, onMounted, ref, watch } from 'vue'
import {
  Activity,
  Bot,
  CheckCircle2,
  Clock,
  Copy,
  Edit3,
  FlaskConical,
  GitMerge,
  Globe,
  Languages,
  Lock,
  Megaphone,
  MessageSquare,
  Plus,
  RefreshCw,
  Search,
  Send,
  Sparkles,
  Star,
  Tag,
  Trash2,
  UserCheck,
  Users,
  Wand2,
  Zap,
} from 'lucide-vue-next'
import {
  api,
  type OmniChannelType,
  type OmniContact,
  type OmniContactInbox,
  type OmniConversation,
  type OmniConversationRow,
  type OmniConversationsSummary,
  type OmniInboxView,
  type OmniMacro,
  type OmniMacroAction,
  type OmniMessage,
} from '../api/client'
import OmniInboxModal, { OMNI_CHANNEL_CATALOG } from '../components/omnichannel/OmniInboxModal.vue'
import { askConfirm, store, toast } from '../stores/app'

const emit = defineEmits<{
  navigate: [tab: string]
}>()

const activeSubTab = ref<'inbox' | 'channels' | 'crm_macros'>('inbox')

// ======================== Inboxes & Modals ========================

const inboxes = ref<OmniInboxView[]>([])
const loadingInboxes = ref(false)
const inboxModalOpen = ref(false)
const editingInbox = ref<OmniInboxView | null>(null)
const initialChannel = ref<OmniChannelType>('whatsapp')
const testingInboxId = ref('')
const latestGeneratedToken = ref<{ inboxName: string; token: string } | null>(null)

// Simulate inbound modal
const simModalInbox = ref<OmniInboxView | null>(null)
const simSourceId = ref('')
const simSenderName = ref('')
const simPhone = ref('')
const simContent = ref('你好，请问你们的套餐怎么收费，支持企业对接吗？')
const simBusy = ref(false)

// Broadcast modal
const bcModalInbox = ref<OmniInboxView | null>(null)
const bcContent = ref('')
const bcTargetsText = ref('')
const bcBusy = ref(false)

// ======================== Conversations & Three-Pane Inbox ========================

const conversations = ref<OmniConversationRow[]>([])
const summary = ref<OmniConversationsSummary>({
  total_unread: 0,
  open_count: 0,
  pending_count: 0,
  snoozed_count: 0,
  resolved_count: 0,
  mine_count: 0,
  unassigned_count: 0,
})
const loadingConvs = ref(false)
const filterChannel = ref('all')
const filterStatus = ref<'open' | 'pending' | 'snoozed' | 'resolved' | 'all'>('open')
const filterScope = ref<'all' | 'mine' | 'unassigned'>('all')
const searchQuery = ref('')

const activeConvId = ref('')
const activeConv = ref<OmniConversation | null>(null)
const activeInbox = ref<OmniInboxView | null>(null)
const activeContact = ref<OmniContact | null>(null)
const activeContactInboxes = ref<OmniContactInbox[]>([])
const messages = ref<OmniMessage[]>([])
const loadingMessages = ref(false)
const chatScrollRef = ref<HTMLElement | null>(null)

// Composer (Chatwoot Reply vs Private Note)
const composerMode = ref<'reply' | 'note'>('reply')
const composerText = ref('')
const composerAttachUrl = ref('')
const showAttachInput = ref(false)
const sendingMessage = ref(false)
const aiDrafting = ref(false)
const translatedMap = ref<Record<string, string>>({})
const translatingMsgId = ref('')

// Right pane quick edits
const newConvLabel = ref('')
const customSnoozeAt = ref('')
const showSnoozeMenu = ref(false)
const contactDraft = ref({
  name: '',
  phone: '',
  email: '',
  company: '',
  crm_status: 'new',
  note: '',
  tagsText: '',
  attrs: [] as { key: string; value: string }[],
})
const savingContact = ref(false)

// ======================== Contacts & Macros ========================

const allContacts = ref<{ contact: OmniContact; contact_inboxes: OmniContactInbox[] }[]>([])
const contactSearch = ref('')
const mergeBaseId = ref('')
const mergeSourceId = ref('')
const mergingContacts = ref(false)

const macros = ref<OmniMacro[]>([])
const macroDraft = ref<{
  id: string
  name: string
  description: string
  visibility: 'global' | 'personal'
  actions: OmniMacroAction[]
}>({
  id: '',
  name: '',
  description: '',
  visibility: 'global',
  actions: [{ kind: 'send_message', value: '' }],
})
const savingMacro = ref(false)
const runningMacroId = ref('')

const canManageChannels = computed(() => store.role === 'admin' || store.role === 'operator')
const apiOrigin = computed(() =>
  typeof window !== 'undefined' && window.location?.origin
    ? window.location.origin
    : 'http://127.0.0.1:8080',
)

const agentOptions = computed(() => {
  const set = new Set<string>()
  if (store.username) set.add(store.username)
  for (const u of store.panelUsers) {
    if (u.enabled && u.role !== 'viewer') set.add(u.username)
  }
  return Array.from(set)
})

function channelMeta(t: OmniChannelType | string) {
  return (
    OMNI_CHANNEL_CATALOG.find((c) => c.type === t) || {
      type: 'custom_api' as OmniChannelType,
      label: String(t),
      short: String(t).slice(0, 4).toUpperCase(),
      badgeClass: 'bg-slate-500/15 text-slate-600 border-slate-500/20',
      desc: '',
      category: 'web' as const,
    }
  )
}

function priorityBadge(p: string) {
  switch (p) {
    case 'urgent':
      return { label: '紧急', cls: 'bg-rose-500/15 text-rose-700 dark:text-rose-300' }
    case 'high':
      return { label: '高优', cls: 'bg-amber-500/15 text-amber-700 dark:text-amber-300' }
    case 'medium':
      return { label: '普通', cls: 'bg-sky-500/15 text-sky-700 dark:text-sky-300' }
    case 'low':
      return { label: '低优', cls: 'bg-slate-500/15 text-slate-600 dark:text-slate-300' }
    default:
      return { label: '无优先级', cls: 'bg-[var(--surface-alt)] text-[var(--muted)]' }
  }
}

function fullWebhookUrl(inbox: OmniInboxView): string {
  return `${apiOrigin.value}${inbox.webhook_path}`
}

function widgetEmbedSnippet(inbox: OmniInboxView): string {
  return `<script src="${apiOrigin.value}${inbox.webhook_path}" async><\/script>`
}

async function copyText(val: string, label: string) {
  try {
    await navigator.clipboard.writeText(val)
    toast(`已复制${label}`, 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

// ======================== Data Loaders ========================

async function loadInboxes() {
  loadingInboxes.value = true
  try {
    const res = await api.listOmniInboxes()
    inboxes.value = res.inboxes || []
    store.omniInboxes = inboxes.value
    store.omniUnreadCount = Number(res.total_unread || 0)
  } catch (e: any) {
    toast(e?.message || '加载社媒渠道失败', 'error')
  } finally {
    loadingInboxes.value = false
  }
}

async function loadConversations(silent = false) {
  if (!silent) loadingConvs.value = true
  try {
    const res = await api.listOmniConversations({
      channel_type: filterChannel.value,
      status: filterStatus.value,
      assignee_scope: filterScope.value,
      search: searchQuery.value.trim(),
    })
    conversations.value = res.conversations || []
    summary.value = res.summary || summary.value
    store.omniUnreadCount = Number(summary.value.total_unread || 0)
    if (
      activeConvId.value &&
      !conversations.value.some((c) => c.id === activeConvId.value) &&
      filterStatus.value === 'all'
    ) {
      activeConvId.value = conversations.value[0]?.id || ''
    } else if (!activeConvId.value && conversations.value.length > 0) {
      await selectConversation(conversations.value[0].id)
    }
  } catch (e: any) {
    if (!silent) toast(e?.message || '加载全渠道会话失败', 'error')
  } finally {
    if (!silent) loadingConvs.value = false
  }
}

async function selectConversation(id: string, markRead = true) {
  activeConvId.value = id
  loadingMessages.value = true
  try {
    const res = await api.getOmniConversationMessages(id)
    activeConv.value = res.conversation
    activeInbox.value = res.inbox
    activeContact.value = res.contact
    activeContactInboxes.value = res.contact_inboxes || []
    messages.value = res.messages || []
    syncContactDraft(res.contact)
    if (markRead && res.conversation.unread_count > 0) {
      await api.updateOmniConversation(id, { mark_read: true }).catch(() => {})
      res.conversation.unread_count = 0
      const row = conversations.value.find((c) => c.id === id)
      if (row) row.unread_count = 0
      await loadInboxes()
    }
    await nextTick()
    if (chatScrollRef.value) {
      chatScrollRef.value.scrollTop = chatScrollRef.value.scrollHeight
    }
  } catch (e: any) {
    toast(e?.message || '加载会话消息失败', 'error')
  } finally {
    loadingMessages.value = false
  }
}

function syncContactDraft(c: OmniContact | null) {
  if (!c) return
  contactDraft.value = {
    name: c.name || '',
    phone: c.phone || '',
    email: c.email || '',
    company: c.company || '',
    crm_status: c.crm_status || 'new',
    note: c.note || '',
    tagsText: (c.tags || []).join(', '),
    attrs: Object.entries(c.custom_attributes || {}).map(([key, value]) => ({ key, value })),
  }
}

async function loadMacros() {
  try {
    const res = await api.listOmniMacros()
    macros.value = res.macros || []
  } catch {
    // ignore
  }
}

async function loadContacts() {
  try {
    const res = await api.listOmniContacts(contactSearch.value.trim())
    allContacts.value = res.contacts || []
  } catch (e: any) {
    toast(e?.message || '加载全渠道联系人失败', 'error')
  }
}

async function refreshEverything() {
  await Promise.all([loadInboxes(), loadConversations(false), loadMacros(), loadContacts()])
  if (activeConvId.value) {
    await selectConversation(activeConvId.value, false)
  }
}

// ======================== Channel Actions ========================

function openCreateInbox(ch: OmniChannelType = 'whatsapp') {
  editingInbox.value = null
  initialChannel.value = ch
  inboxModalOpen.value = true
}

function openEditInbox(inbox: OmniInboxView) {
  editingInbox.value = inbox
  inboxModalOpen.value = true
}

async function onInboxSaved(inbox: OmniInboxView, generatedToken?: string) {
  if (generatedToken) {
    latestGeneratedToken.value = { inboxName: inbox.name, token: generatedToken }
  }
  await loadInboxes()
}

async function handleTestInbox(inbox: OmniInboxView) {
  if (testingInboxId.value) return
  testingInboxId.value = inbox.id
  try {
    const res = await api.testOmniInbox(inbox.id)
    toast(res.message, res.ok ? 'success' : 'error')
    await loadInboxes()
  } catch (e: any) {
    toast(e?.message || '连通检测失败', 'error')
  } finally {
    testingInboxId.value = ''
  }
}

async function handleDeleteInbox(inbox: OmniInboxView) {
  const ok = await askConfirm({
    title: '删除社媒渠道收件箱',
    message: `确定删除「${inbox.name}」（${inbox.channel_label}）？归属该渠道的历史会话与聊天记录将一并清理。`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteOmniInbox(inbox.id)
    toast('已删除社媒渠道', 'success')
    if (activeInbox.value?.id === inbox.id) {
      activeConvId.value = ''
      activeConv.value = null
    }
    await refreshEverything()
  } catch (e: any) {
    toast(e?.message || '删除失败', 'error')
  }
}

function openSimulateModal(inbox: OmniInboxView) {
  simModalInbox.value = inbox
  simSourceId.value = `demo_${inbox.channel_type}_001`
  simSenderName.value = `${channelMeta(inbox.channel_type).short} 体验客户`
  simPhone.value = ''
  simContent.value = '你好，请问支持多渠道统一接待和 AI 知识库自动回复吗？'
}

async function submitSimulate() {
  const inbox = simModalInbox.value
  if (!inbox || simBusy.value) return
  if (!simContent.value.trim()) return toast('请输入模拟来信内容', 'error')
  simBusy.value = true
  try {
    const res = await api.simulateOmniInbound(inbox.id, {
      source_id: simSourceId.value.trim(),
      sender_name: simSenderName.value.trim(),
      phone: simPhone.value.trim(),
      content: simContent.value.trim(),
    })
    toast('已注入模拟客户来信，正在切入收件箱查看', 'success')
    simModalInbox.value = null
    activeSubTab.value = 'inbox'
    filterStatus.value = 'open'
    filterChannel.value = 'all'
    await Promise.all([loadInboxes(), loadConversations(false)])
    if (res.conversation_id) {
      await selectConversation(res.conversation_id, false)
    }
  } catch (e: any) {
    toast(e?.message || '模拟来信失败', 'error')
  } finally {
    simBusy.value = false
  }
}

function openBroadcastModal(inbox: OmniInboxView) {
  bcModalInbox.value = inbox
  bcContent.value = ''
  bcTargetsText.value = ''
}

async function submitBroadcast() {
  const inbox = bcModalInbox.value
  if (!inbox || bcBusy.value) return
  if (!bcContent.value.trim()) return toast('请输入推送正文', 'error')
  bcBusy.value = true
  try {
    const source_ids = bcTargetsText.value
      .split(/[\r\n,，]+/)
      .map((s) => s.trim())
      .filter(Boolean)
    const res = await api.broadcastOmniInbox(inbox.id, {
      content: bcContent.value.trim(),
      source_ids,
    })
    toast(
      `推送完成：成功 ${res.succeeded} / 失败 ${res.failed}${res.errors?.[0] ? `（${res.errors[0]}）` : ''}`,
      res.failed === 0 ? 'success' : 'info',
    )
    bcModalInbox.value = null
    await loadInboxes()
  } catch (e: any) {
    toast(e?.message || '跨渠道推送失败', 'error')
  } finally {
    bcBusy.value = false
  }
}

// ======================== Conversation & Message Actions ========================

async function handleSendComposer() {
  if (!activeConv.value || sendingMessage.value) return
  const text = composerText.value.trim()
  const attUrl = composerAttachUrl.value.trim()
  if (!text && !attUrl) return
  sendingMessage.value = true
  try {
    const attachments = attUrl
      ? [
          {
            kind: /\.(png|jpe?g|webp|gif)(\?|$)/i.test(attUrl) ? 'image' : 'file',
            url: attUrl,
            name: attUrl.split('/').pop()?.split('?')[0] || 'attachment',
            mime_type: '',
          },
        ]
      : []
    const res = await api.sendOmniMessage(activeConv.value.id, {
      content: text || '[附件]',
      private_note: composerMode.value === 'note',
      attachments,
    })
    composerText.value = ''
    composerAttachUrl.value = ''
    showAttachInput.value = false
    if (res.error) {
      toast(`消息已记录，但外部平台投递失败：${res.error}`, 'error')
    } else if (composerMode.value === 'note') {
      toast('已保存内部私密备注（仅团队可见）', 'success')
    }
    await selectConversation(activeConv.value.id, false)
    await loadConversations(true)
  } catch (e: any) {
    toast(e?.message || '发送失败', 'error')
  } finally {
    sendingMessage.value = false
  }
}

async function handleAiDraft() {
  if (!activeConv.value || aiDrafting.value) return
  aiDrafting.value = true
  try {
    const res = await api.omniAiDraft(activeConv.value.id, composerText.value.trim())
    composerMode.value = 'reply'
    composerText.value = res.draft
    toast(`AI 已生成回复草稿（命中 ${res.kb_matched} 条企业知识库）`, 'success')
  } catch (e: any) {
    toast(e?.message || 'AI 拟稿失败，请检查系统设置中的 AI 大模型配置', 'error')
  } finally {
    aiDrafting.value = false
  }
}

async function handleTranslateMsg(msg: OmniMessage) {
  if (!activeConv.value || translatingMsgId.value) return
  translatingMsgId.value = msg.id
  try {
    const res = await api.omniTranslate(activeConv.value.id, msg.content, 'zh-CN')
    translatedMap.value[msg.id] = res.translated
  } catch (e: any) {
    toast(e?.message || '翻译失败', 'error')
  } finally {
    translatingMsgId.value = ''
  }
}

async function patchConversation(payload: Parameters<typeof api.updateOmniConversation>[1], msg?: string) {
  if (!activeConv.value) return
  try {
    await api.updateOmniConversation(activeConv.value.id, payload)
    if (msg) toast(msg, 'success')
    await selectConversation(activeConv.value.id, false)
    await loadConversations(true)
  } catch (e: any) {
    toast(e?.message || '更新会话失败', 'error')
  }
}

function formatLocalMinute(d: Date): string {
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}

async function snoozePreset(kind: '1h' | 'tomorrow' | 'next_week' | 'custom') {
  let target = ''
  const now = new Date()
  if (kind === '1h') {
    target = formatLocalMinute(new Date(now.getTime() + 60 * 60 * 1000))
  } else if (kind === 'tomorrow') {
    const d = new Date(now)
    d.setDate(d.getDate() + 1)
    d.setHours(9, 0, 0, 0)
    target = formatLocalMinute(d)
  } else if (kind === 'next_week') {
    const d = new Date(now)
    const diff = (8 - d.getDay()) % 7 || 7
    d.setDate(d.getDate() + diff)
    d.setHours(9, 0, 0, 0)
    target = formatLocalMinute(d)
  } else {
    target = customSnoozeAt.value.replace('T', ' ').slice(0, 16)
  }
  if (!target) return toast('请选择唤醒时间', 'error')
  showSnoozeMenu.value = false
  await patchConversation({ status: 'snoozed', snooze_until: target }, `已延后至 ${target} 自动唤醒`)
}

async function addConversationLabel() {
  if (!activeConv.value) return
  const clean = newConvLabel.value.trim().replace(/^#/, '')
  if (!clean) return
  const next = Array.from(new Set([...(activeConv.value.labels || []), clean]))
  newConvLabel.value = ''
  await patchConversation({ labels: next })
}

async function removeConversationLabel(lbl: string) {
  if (!activeConv.value) return
  const next = (activeConv.value.labels || []).filter((x) => x !== lbl)
  await patchConversation({ labels: next })
}

async function handleSaveContact() {
  if (!activeContact.value || savingContact.value) return
  savingContact.value = true
  try {
    const custom_attributes: Record<string, string> = {}
    for (const pair of contactDraft.value.attrs) {
      if (pair.key.trim() && pair.value.trim()) {
        custom_attributes[pair.key.trim()] = pair.value.trim()
      }
    }
    const res = await api.updateOmniContact(activeContact.value.id, {
      name: contactDraft.value.name.trim(),
      phone: contactDraft.value.phone.trim(),
      email: contactDraft.value.email.trim(),
      company: contactDraft.value.company.trim(),
      crm_status: contactDraft.value.crm_status,
      note: contactDraft.value.note.trim(),
      tags: contactDraft.value.tagsText
        .split(/[,，]+/)
        .map((s) => s.trim())
        .filter(Boolean),
      custom_attributes,
    })
    activeContact.value = res.contact
    toast('已保存客户跨渠道档案与自定义属性', 'success')
    await loadConversations(true)
  } catch (e: any) {
    toast(e?.message || '保存联系人失败', 'error')
  } finally {
    savingContact.value = false
  }
}

async function handleRunMacro(macroId: string) {
  if (!activeConv.value || !macroId || runningMacroId.value) return
  runningMacroId.value = macroId
  try {
    const res = await api.runOmniMacro(activeConv.value.id, macroId)
    toast(`已一键执行快捷宏（共 ${res.executed_steps} 步动作）`, 'success')
    await selectConversation(activeConv.value.id, false)
    await loadConversations(true)
  } catch (e: any) {
    toast(e?.message || '执行客服宏失败', 'error')
  } finally {
    runningMacroId.value = ''
  }
}

// ======================== Macros & Contact Merge ========================

function applyStarterMacroPreset(preset: 'vip' | 'resolve' | 'followup') {
  if (preset === 'vip') {
    macroDraft.value = {
      id: '',
      name: '高意向 VIP 升级跟进',
      description: '发送专属对接欢迎语 + 打标 VIP + 设为高优先级 + 推进 CRM 为已回复',
      visibility: canManageChannels.value ? 'global' : 'personal',
      actions: [
        { kind: 'send_message', value: '您好！已为您升级专属 VIP 客户顾问，正在为您优先处理需求。' },
        { kind: 'add_label', value: 'VIP' },
        { kind: 'set_priority', value: 'high' },
        { kind: 'set_crm_status', value: 'replied' },
        { kind: 'add_private_note', value: '客户意向较高，请重点跟进报价转化。' },
      ],
    }
  } else if (preset === 'resolve') {
    macroDraft.value = {
      id: '',
      name: '已解决礼貌结单',
      description: '发送结单满意度引导语并自动标记为已解决',
      visibility: canManageChannels.value ? 'global' : 'personal',
      actions: [
        { kind: 'send_message', value: '感谢您的咨询！如后续有任何问题欢迎随时再联系我们，祝您愉快！' },
        { kind: 'set_status', value: 'resolved' },
      ],
    }
  } else {
    macroDraft.value = {
      id: '',
      name: '暂未回复 · 延后 24 小时跟进',
      description: '写入内部备注并将本会话延后 1440 分钟自动重新打开',
      visibility: canManageChannels.value ? 'global' : 'personal',
      actions: [
        { kind: 'add_private_note', value: '已发送方案，等待客户确认，24 小时后自动唤醒二次跟进。' },
        { kind: 'snooze_mins', value: '1440' },
      ],
    }
  }
}

async function handleSaveMacro() {
  if (savingMacro.value) return
  if (!macroDraft.value.name.trim()) return toast('请填写客服宏名称', 'error')
  const validActions = macroDraft.value.actions.filter((a) => a.kind && a.value.trim())
  if (validActions.length === 0) return toast('请至少填写一个有效动作', 'error')
  savingMacro.value = true
  try {
    await api.saveOmniMacro({
      id: macroDraft.value.id || undefined,
      name: macroDraft.value.name.trim(),
      description: macroDraft.value.description.trim(),
      visibility: macroDraft.value.visibility,
      actions: validActions,
    })
    toast('已保存客服宏', 'success')
    macroDraft.value = {
      id: '',
      name: '',
      description: '',
      visibility: canManageChannels.value ? 'global' : 'personal',
      actions: [{ kind: 'send_message', value: '' }],
    }
    await loadMacros()
  } catch (e: any) {
    toast(e?.message || '保存客服宏失败', 'error')
  } finally {
    savingMacro.value = false
  }
}

async function handleDeleteMacro(m: OmniMacro) {
  const ok = await askConfirm({
    title: '删除客服宏',
    message: `确定删除客服宏「${m.name}」？`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteOmniMacro(m.id)
    toast('已删除客服宏', 'success')
    await loadMacros()
  } catch (e: any) {
    toast(e?.message || '删除客服宏失败', 'error')
  }
}

async function handleMergeContacts() {
  if (!mergeBaseId.value || !mergeSourceId.value || mergingContacts.value) return
  if (mergeBaseId.value === mergeSourceId.value) return toast('主联系人与被合并联系人不能相同', 'error')
  const ok = await askConfirm({
    title: '合并跨渠道重复联系人',
    message: '合并后，来源联系人的全部社媒身份（ContactInbox）、历史会话、标签与自定义属性将无损并入主联系人，且不可撤销。确认继续？',
    confirmText: '确认合并',
  })
  if (!ok) return
  mergingContacts.value = true
  try {
    await api.mergeOmniContacts(mergeBaseId.value, mergeSourceId.value)
    toast('已完成跨渠道联系人合并', 'success')
    mergeBaseId.value = ''
    mergeSourceId.value = ''
    await refreshEverything()
  } catch (e: any) {
    toast(e?.message || '联系人合并失败', 'error')
  } finally {
    mergingContacts.value = false
  }
}

function macroActionLabel(kind: string): string {
  const map: Record<string, string> = {
    send_message: '发送回复',
    add_private_note: '内部备注',
    add_label: '加标签',
    remove_label: '删标签',
    set_status: '改状态',
    set_priority: '改优先级',
    assign_agent: '指派坐席',
    snooze_mins: '延后(分)',
    set_crm_status: '改CRM',
  }
  return map[kind] || kind
}

watch([filterChannel, filterStatus, filterScope], () => {
  loadConversations(false)
})

watch(
  () => store.omniEventSeq,
  () => {
    loadInboxes()
    loadConversations(true)
    if (activeConvId.value) {
      selectConversation(activeConvId.value, false)
    }
  },
)

onMounted(() => {
  refreshEverything()
})
</script>

<template>
  <div class="space-y-4">
    <!-- 顶部清爽导航条 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 p-4">
      <div class="flex flex-wrap items-center gap-3">
        <div class="segmented">
          <button
            type="button"
            class="segmented-btn inline-flex items-center gap-1.5"
            :class="{ 'segmented-btn-active': activeSubTab === 'inbox' }"
            @click="activeSubTab = 'inbox'"
          >
            <MessageSquare class="h-3.5 w-3.5" />
            统一收件箱
            <span
              v-if="summary.total_unread > 0"
              class="rounded-full bg-[var(--accent)] px-1.5 py-0.2 text-[10px] font-bold text-[var(--accent-ink)]"
            >
              {{ summary.total_unread }}
            </span>
          </button>
          <button
            type="button"
            class="segmented-btn inline-flex items-center gap-1.5"
            :class="{ 'segmented-btn-active': activeSubTab === 'channels' }"
            @click="activeSubTab = 'channels'"
          >
            <Globe class="h-3.5 w-3.5" />
            社媒渠道接入
            <span class="mono text-[11px] opacity-75">({{ inboxes.length }})</span>
          </button>
          <button
            type="button"
            class="segmented-btn inline-flex items-center gap-1.5"
            :class="{ 'segmented-btn-active': activeSubTab === 'crm_macros' }"
            @click="activeSubTab = 'crm_macros'; loadContacts()"
          >
            <Zap class="h-3.5 w-3.5" />
            联系人与快捷宏
          </button>
        </div>

        <div class="hidden items-center gap-2 text-xs text-[var(--muted)] xl:flex">
          <span class="badge">待处理 {{ summary.open_count }}</span>
          <span class="badge">延后 {{ summary.snoozed_count }}</span>
          <span class="badge">未认领 {{ summary.unassigned_count }}</span>
        </div>
      </div>

      <div class="flex items-center gap-2">
        <button
          v-if="store.role !== 'support'"
          type="button"
          class="btn btn-sm"
          title="前往已有的 Telegram 多 Bot 矩阵管理"
          @click="emit('navigate', 'bots')"
        >
          <Bot class="h-3.5 w-3.5 text-[var(--accent)]" />
          TG Bot 矩阵
        </button>
        <button type="button" class="btn btn-sm" :disabled="loadingConvs || loadingInboxes" @click="refreshEverything">
          <RefreshCw class="h-3.5 w-3.5" :class="loadingConvs ? 'animate-spin' : ''" />
          刷新
        </button>
        <button
          v-if="canManageChannels"
          type="button"
          class="btn btn-primary btn-sm"
          @click="openCreateInbox('whatsapp')"
        >
          <Plus class="h-3.5 w-3.5" />
          接入社媒渠道
        </button>
      </div>
    </div>

    <!-- 新建收件箱后一次性 Verify Token 提示条 -->
    <div
      v-if="latestGeneratedToken"
      class="flex flex-wrap items-center justify-between gap-2 rounded-[12px] border border-emerald-500/30 bg-emerald-500/10 px-4 py-2.5 text-xs text-emerald-900 dark:text-emerald-200"
    >
      <div class="flex flex-wrap items-center gap-2">
        <CheckCircle2 class="h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
        <span>
          渠道「<strong>{{ latestGeneratedToken.inboxName }}</strong>」已生成自动 Verify / 入站令牌：
          <code class="mono rounded bg-black/10 px-1.5 py-0.5 font-semibold">{{ latestGeneratedToken.token }}</code>
        </span>
      </div>
      <div class="flex items-center gap-1.5">
        <button
          type="button"
          class="btn btn-xs"
          @click="copyText(latestGeneratedToken.token, '校验令牌')"
        >
          <Copy class="h-3 w-3" />
          复制令牌
        </button>
        <button type="button" class="btn btn-xs" @click="latestGeneratedToken = null">知道了</button>
      </div>
    </div>

    <!-- ==================== TAB 1: Chatwoot 三栏统一收件箱 ==================== -->
    <div
      v-if="activeSubTab === 'inbox'"
      class="grid grid-cols-1 gap-3 lg:grid-cols-12"
      style="min-height: calc(100dvh - 190px)"
    >
      <!-- 左栏：渠道/状态/归属筛选 + 会话列表 -->
      <div class="card flex flex-col overflow-hidden lg:col-span-3">
        <div class="space-y-2.5 border-b border-[var(--line-subtle)] p-3">
          <div class="relative">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="searchQuery"
              class="input !py-1.5 !pl-8 text-xs"
              placeholder="搜索客户名、ID、手机、内容…"
              @keyup.enter="loadConversations(false)"
            />
          </div>

          <div class="flex flex-wrap gap-1">
            <button
              v-for="st in [
                { k: 'open', l: `待处理 ${summary.open_count}` },
                { k: 'pending', l: `等待 ${summary.pending_count}` },
                { k: 'snoozed', l: `延后 ${summary.snoozed_count}` },
                { k: 'resolved', l: `已解决` },
                { k: 'all', l: '全部' },
              ]"
              :key="st.k"
              type="button"
              class="rounded-md px-2 py-1 text-[11px] font-medium transition"
              :class="
                filterStatus === st.k
                  ? 'bg-[var(--accent-soft)] text-[var(--accent)] font-semibold'
                  : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="filterStatus = st.k as any"
            >
              {{ st.l }}
            </button>
          </div>

          <div class="flex items-center justify-between gap-1.5 text-[11px]">
            <div class="flex gap-1">
              <button
                v-for="sc in [
                  { k: 'all', l: '全部' },
                  { k: 'mine', l: `我的(${summary.mine_count})` },
                  { k: 'unassigned', l: `未认领(${summary.unassigned_count})` },
                ]"
                :key="sc.k"
                type="button"
                class="rounded px-1.5 py-0.5 transition"
                :class="
                  filterScope === sc.k
                    ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)] font-semibold'
                    : 'text-[var(--muted)] hover:bg-[var(--surface-alt)]'
                "
                @click="filterScope = sc.k as any"
              >
                {{ sc.l }}
              </button>
            </div>
            <select
              v-model="filterChannel"
              class="rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-1.5 py-0.5 text-[11px] text-[var(--ink)] outline-none"
            >
              <option value="all">全部渠道</option>
              <option v-for="ch in OMNI_CHANNEL_CATALOG" :key="ch.type" :value="ch.type">
                {{ ch.label }}
              </option>
            </select>
          </div>
        </div>

        <div class="flex-1 divide-y divide-[var(--line-subtle)] overflow-y-auto">
          <div v-if="conversations.length === 0" class="flex flex-col items-center justify-center p-8 text-center">
            <Globe class="h-8 w-8 text-[var(--muted)]/40" />
            <p class="mt-2 text-xs font-medium text-[var(--ink)]">暂无匹配的全渠道会话</p>
            <p class="mt-1 text-[11.5px] text-[var(--muted)]">
              {{
                inboxes.length === 0
                  ? '请先点击右上角「接入社媒渠道」配置 WhatsApp / 企微 / QQ / 官网组件等通道。'
                  : '可在「社媒渠道接入」页点击「模拟来信」立即体验完整三栏接待闭环。'
              }}
            </p>
            <button
              v-if="inboxes.length === 0 && canManageChannels"
              type="button"
              class="btn btn-primary btn-xs mt-3"
              @click="activeSubTab = 'channels'"
            >
              前往接入社媒渠道
            </button>
          </div>

          <button
            v-for="row in conversations"
            :key="row.id"
            type="button"
            class="flex w-full flex-col gap-1.5 p-3 text-left transition hover:bg-[var(--surface-alt)]"
            :class="activeConvId === row.id ? 'bg-[var(--accent-soft)]/70' : ''"
            @click="selectConversation(row.id)"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1.5">
                <span
                  class="shrink-0 rounded border px-1 py-0.2 text-[9.5px] font-bold"
                  :class="channelMeta(row.channel_type).badgeClass"
                >
                  {{ channelMeta(row.channel_type).short }}
                </span>
                <span class="truncate text-xs font-semibold text-[var(--ink)]">
                  {{ row.contact_name }}
                </span>
              </div>
              <span class="mono shrink-0 text-[10px] text-[var(--muted)]">
                {{ (row.last_message_at || '').slice(5, 16) }}
              </span>
            </div>

            <div class="flex items-center justify-between gap-2">
              <p class="truncate text-[11.5px] text-[var(--muted)]">
                {{ row.last_message_preview || '（无文本预览）' }}
              </p>
              <span
                v-if="row.unread_count > 0"
                class="mono shrink-0 rounded-full bg-[var(--accent)] px-1.5 py-0.2 text-[10px] font-bold text-[var(--accent-ink)]"
              >
                {{ row.unread_count }}
              </span>
            </div>

            <div class="flex flex-wrap items-center gap-1 text-[10px]">
              <span class="rounded bg-[var(--surface-alt)] px-1.5 py-0.2 text-[var(--muted)]">
                {{ row.inbox_name }}
              </span>
              <span
                v-if="row.priority !== 'none'"
                class="rounded px-1.5 py-0.2 font-medium"
                :class="priorityBadge(row.priority).cls"
              >
                {{ priorityBadge(row.priority).label }}
              </span>
              <span
                v-if="row.assignee"
                class="rounded bg-sky-500/10 px-1.5 py-0.2 text-sky-700 dark:text-sky-300"
              >
                @{{ row.assignee }}
              </span>
              <span
                v-if="row.status === 'snoozed' && row.snooze_until"
                class="rounded bg-amber-500/15 px-1.5 py-0.2 text-amber-700 dark:text-amber-300"
              >
                ⏰ {{ row.snooze_until.slice(5, 16) }}
              </span>
            </div>
          </button>
        </div>
      </div>

      <!-- 中栏：实时会话流 + Chatwoot 对外回复 / 内部私密备注双模编辑器 -->
      <div class="card flex flex-col overflow-hidden lg:col-span-6">
        <template v-if="activeConv && activeInbox">
          <!-- 会话顶栏 -->
          <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-4 py-3">
            <div class="min-w-0">
              <div class="flex items-center gap-2">
                <span
                  class="rounded border px-1.5 py-0.5 text-[10px] font-bold"
                  :class="channelMeta(activeConv.channel_type).badgeClass"
                >
                  {{ activeInbox.channel_label }}
                </span>
                <h3 class="truncate text-sm font-bold text-[var(--ink)]">
                  {{ activeContact?.name || activeConv.source_id }}
                </h3>
                <span class="mono hidden truncate text-[11px] text-[var(--muted)] sm:inline">
                  {{ activeConv.source_id }}
                </span>
              </div>
              <div class="mt-0.5 text-[11px] text-[var(--muted)]">
                渠道：{{ activeInbox.name }} · 状态：{{ activeConv.status }}
                <span v-if="activeConv.first_reply_at"> · 首响：{{ activeConv.first_reply_at.slice(11, 16) }}</span>
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-1.5">
              <!-- 一键执行 Chatwoot 快捷宏 -->
              <select
                v-if="macros.length > 0"
                class="rounded-lg border border-[var(--line)] bg-[var(--surface-alt)] px-2 py-1 text-xs text-[var(--ink)] outline-none"
                :disabled="Boolean(runningMacroId)"
                @change="
                  (e: any) => {
                    if (e.target.value) {
                      handleRunMacro(e.target.value)
                      e.target.value = ''
                    }
                  }
                "
              >
                <option value="">⚡ 执行快捷宏…</option>
                <option v-for="m in macros" :key="m.id" :value="m.id">
                  {{ m.name }}（{{ m.actions.length }}步）
                </option>
              </select>

              <!-- 延后唤醒下拉 -->
              <div class="relative">
                <button
                  type="button"
                  class="btn btn-xs"
                  title="延后会话（到期由调度器自动重开）"
                  @click="showSnoozeMenu = !showSnoozeMenu"
                >
                  <Clock class="h-3 w-3" />
                  延后
                </button>
                <div
                  v-if="showSnoozeMenu"
                  class="absolute right-0 top-full z-30 mt-1 w-56 rounded-[12px] border border-[var(--line)] bg-[var(--surface)] p-2.5 shadow-[var(--shadow-float)] space-y-1.5"
                >
                  <button type="button" class="btn btn-xs w-full justify-start" @click="snoozePreset('1h')">
                    1 小时后自动唤醒
                  </button>
                  <button type="button" class="btn btn-xs w-full justify-start" @click="snoozePreset('tomorrow')">
                    明天 09:00 自动唤醒
                  </button>
                  <button type="button" class="btn btn-xs w-full justify-start" @click="snoozePreset('next_week')">
                    下周一 09:00 自动唤醒
                  </button>
                  <div class="flex items-center gap-1 border-t border-[var(--line-subtle)] pt-1.5">
                    <input v-model="customSnoozeAt" type="datetime-local" class="input !py-1 text-[11px]" />
                    <button type="button" class="btn btn-primary btn-xs shrink-0" @click="snoozePreset('custom')">
                      定
                    </button>
                  </div>
                </div>
              </div>

              <button
                type="button"
                class="btn btn-xs"
                :class="activeConv.status === 'resolved' ? '' : 'btn-primary'"
                @click="
                  patchConversation(
                    { status: activeConv.status === 'resolved' ? 'open' : 'resolved' },
                    activeConv.status === 'resolved' ? '已重新打开会话' : '已标记会话为已解决',
                  )
                "
              >
                <CheckCircle2 class="h-3 w-3" />
                {{ activeConv.status === 'resolved' ? '重新打开' : '标记解决' }}
              </button>
            </div>
          </div>

          <!-- 消息时间线 -->
          <div
            ref="chatScrollRef"
            class="flex-1 space-y-3 overflow-y-auto bg-[var(--chat-canvas)] p-4"
          >
            <div v-if="loadingMessages" class="py-12 text-center text-xs text-[var(--muted)]">
              正在加载会话消息…
            </div>
            <template v-else>
              <div v-for="m in messages" :key="m.id">
                <!-- 系统审计动态 -->
                <div v-if="m.message_type === 'activity'" class="flex justify-center">
                  <span class="inline-flex items-center gap-1 rounded-full bg-black/5 px-3 py-0.5 text-[11px] text-[var(--muted)] dark:bg-white/8">
                    <Activity class="h-3 w-3" />
                    {{ m.content }} · {{ (m.created_at || '').slice(11, 16) }}
                  </span>
                </div>

                <!-- Chatwoot 内部私密备注（琥珀色高亮，客户绝不可见） -->
                <div
                  v-else-if="m.message_type === 'private_note'"
                  class="mx-auto max-w-[88%] rounded-[12px] border border-amber-500/35 bg-amber-500/12 px-3.5 py-2.5 text-xs text-amber-950 dark:text-amber-100"
                >
                  <div class="mb-1 flex items-center justify-between gap-2 text-[10.5px] font-semibold text-amber-800 dark:text-amber-300">
                    <span class="inline-flex items-center gap-1">
                      <Lock class="h-3 w-3" />
                      内部私密备注（客户不可见）· {{ m.sender_name }}
                    </span>
                    <span class="mono opacity-75">{{ (m.created_at || '').slice(5, 16) }}</span>
                  </div>
                  <p class="whitespace-pre-wrap break-words leading-relaxed">{{ m.content }}</p>
                </div>

                <!-- 客户来信 / 坐席与 AI 回复 -->
                <div
                  v-else
                  class="flex flex-col"
                  :class="m.message_type === 'outgoing' ? 'items-end' : 'items-start'"
                >
                  <div
                    class="max-w-[82%] rounded-[14px] px-3.5 py-2.5 text-[13px] leading-relaxed shadow-xs"
                    :class="
                      m.message_type === 'outgoing'
                        ? 'rounded-br-[4px] bg-[var(--accent)] text-[var(--accent-ink)]'
                        : 'rounded-bl-[4px] border border-[var(--line-subtle)] bg-[var(--chat-bubble-in)] text-[var(--ink)]'
                    "
                  >
                    <p class="whitespace-pre-wrap break-words">{{ m.content }}</p>
                    <div
                      v-if="m.attachments?.length"
                      class="mt-1.5 space-y-1 border-t border-current/15 pt-1.5 text-[11px]"
                    >
                      <a
                        v-for="(att, ai) in m.attachments"
                        :key="ai"
                        :href="att.url"
                        target="_blank"
                        rel="noopener noreferrer"
                        class="block underline opacity-90"
                      >
                        📎 {{ att.name || att.kind }}
                      </a>
                    </div>
                    <div
                      v-if="translatedMap[m.id]"
                      class="mt-1.5 border-t border-[var(--line-subtle)] pt-1.5 text-[12px] text-[var(--accent)]"
                    >
                      译文：{{ translatedMap[m.id] }}
                    </div>
                  </div>
                  <div class="mt-1 flex items-center gap-2 text-[10.5px] text-[var(--muted)]">
                    <span>
                      {{ m.sender_type === 'bot' ? '🤖 ' : '' }}{{ m.sender_name || (m.message_type === 'outgoing' ? '客服' : '客户') }}
                    </span>
                    <span class="mono">{{ (m.created_at || '').slice(5, 16) }}</span>
                    <span
                      v-if="m.message_type === 'outgoing' && m.delivery_status === 'failed'"
                      class="font-semibold text-rose-500"
                      :title="m.error_message"
                    >
                      投递失败：{{ m.error_message || '请检查凭据' }}
                    </span>
                    <button
                      v-if="m.message_type === 'incoming'"
                      type="button"
                      class="inline-flex items-center gap-0.5 text-[var(--muted)] hover:text-[var(--accent)]"
                      :disabled="translatingMsgId === m.id"
                      @click="handleTranslateMsg(m)"
                    >
                      <Languages class="h-3 w-3" />
                      {{ translatingMsgId === m.id ? '翻译中…' : '译文' }}
                    </button>
                  </div>
                </div>
              </div>
            </template>
          </div>

          <!-- Chatwoot 双模输入栏：回复客户 vs 内部私密备注 -->
          <div
            class="border-t p-3 transition-colors"
            :class="
              composerMode === 'note'
                ? 'border-amber-500/35 bg-amber-500/8'
                : 'border-[var(--line-subtle)] bg-[var(--surface)]'
            "
          >
            <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
              <div class="flex items-center gap-1">
                <button
                  type="button"
                  class="rounded-md px-2.5 py-1 text-xs font-semibold transition"
                  :class="
                    composerMode === 'reply'
                      ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                      : 'text-[var(--muted)] hover:bg-[var(--surface-alt)]'
                  "
                  @click="composerMode = 'reply'"
                >
                  回复客户
                </button>
                <button
                  type="button"
                  class="inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-semibold transition"
                  :class="
                    composerMode === 'note'
                      ? 'bg-amber-500/20 text-amber-800 dark:text-amber-200'
                      : 'text-[var(--muted)] hover:bg-[var(--surface-alt)]'
                  "
                  @click="composerMode = 'note'"
                >
                  <Lock class="h-3 w-3" />
                  内部私密备注
                </button>
              </div>

              <div class="flex flex-wrap items-center gap-1.5">
                <select
                  v-if="store.templates.length > 0"
                  class="max-w-[140px] rounded-md border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2 py-1 text-[11px] text-[var(--ink)] outline-none"
                  @change="
                    (e: any) => {
                      const tpl = store.templates.find((t) => t.id === e.target.value)
                      if (tpl) composerText = composerText ? `${composerText}\n${tpl.text}` : tpl.text
                      e.target.value = ''
                    }
                  "
                >
                  <option value="">插入快捷话术…</option>
                  <option v-for="t in store.templates" :key="t.id" :value="t.id">
                    {{ t.name }}
                  </option>
                </select>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="aiDrafting"
                  @click="handleAiDraft"
                >
                  <Wand2 class="h-3 w-3 text-[var(--accent)]" />
                  {{ aiDrafting ? 'AI 拟稿中…' : 'AI 知识库拟稿' }}
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  @click="showAttachInput = !showAttachInput"
                >
                  附件链接
                </button>
              </div>
            </div>

            <input
              v-if="showAttachInput"
              v-model="composerAttachUrl"
              class="input mono mb-2 !py-1.5 text-xs"
              placeholder="可选：填写公网 HTTPS 图片或文档链接（WhatsApp / Messenger / LINE 自动作为媒体发送）"
            />

            <div class="flex items-end gap-2">
              <textarea
                v-model="composerText"
                rows="2"
                class="input flex-1 resize-none text-xs"
                :placeholder="
                  composerMode === 'note'
                    ? '输入仅团队内部可见的协作备注（不会发给外部客户）… ⌘/Ctrl+Enter 提交'
                    : `回复给 ${activeContact?.name || activeConv.source_id}（${activeInbox.channel_label}）… ⌘/Ctrl+Enter 发送`
                "
                @keydown.meta.enter.prevent="handleSendComposer"
                @keydown.ctrl.enter.prevent="handleSendComposer"
              ></textarea>
              <button
                type="button"
                class="btn shrink-0"
                :class="
                  composerMode === 'note'
                    ? 'border-amber-500/40 bg-amber-500 text-white hover:bg-amber-600'
                    : 'btn-primary'
                "
                :disabled="sendingMessage || (!composerText.trim() && !composerAttachUrl.trim())"
                @click="handleSendComposer"
              >
                <Lock v-if="composerMode === 'note'" class="h-3.5 w-3.5" />
                <Send v-else class="h-3.5 w-3.5" />
                {{ sendingMessage ? '发送中…' : composerMode === 'note' ? '记备注' : '发送' }}
              </button>
            </div>
          </div>
        </template>

        <div v-else class="flex flex-1 flex-col items-center justify-center p-10 text-center">
          <MessageSquare class="h-10 w-10 text-[var(--muted)]/35" />
          <p class="mt-3 text-sm font-semibold text-[var(--ink)]">选择左侧全渠道会话开始接待</p>
          <p class="mt-1 max-w-sm text-xs text-[var(--muted)]">
            支持 WhatsApp、Messenger、Instagram、LINE、TikTok、X、企业微信、QQ 与官网组件消息统一进件、内部私密协作与 AI 知识库拟稿。
          </p>
        </div>
      </div>

      <!-- 右栏：会话属性 + 跨渠道统一客户档案 + 自定义属性 -->
      <div class="card flex flex-col overflow-y-auto p-3.5 lg:col-span-3">
        <template v-if="activeConv && activeContact">
          <!-- 会话分配与优先级 -->
          <div class="space-y-2.5 border-b border-[var(--line-subtle)] pb-3.5">
            <div class="text-xs font-bold text-[var(--ink)]">会话调度属性</div>
            <div class="grid grid-cols-2 gap-2 text-xs">
              <div>
                <label class="mb-1 block text-[11px] text-[var(--muted)]">归属坐席</label>
                <select
                  :value="activeConv.assignee"
                  class="input !py-1.5 text-xs"
                  @change="(e: any) => patchConversation({ assignee: e.target.value }, '已更新会话归属')"
                >
                  <option value="">未认领</option>
                  <option v-for="ag in agentOptions" :key="ag" :value="ag">@{{ ag }}</option>
                </select>
              </div>
              <div>
                <label class="mb-1 block text-[11px] text-[var(--muted)]">优先级</label>
                <select
                  :value="activeConv.priority"
                  class="input !py-1.5 text-xs"
                  @change="(e: any) => patchConversation({ priority: e.target.value })"
                >
                  <option value="none">无</option>
                  <option value="low">低</option>
                  <option value="medium">普通</option>
                  <option value="high">高</option>
                  <option value="urgent">紧急</option>
                </select>
              </div>
            </div>

            <!-- 会话标签 -->
            <div>
              <div class="mb-1 flex items-center justify-between text-[11px] text-[var(--muted)]">
                <span>会话标签</span>
              </div>
              <div class="flex flex-wrap gap-1">
                <span
                  v-for="lbl in activeConv.labels"
                  :key="lbl"
                  class="inline-flex items-center gap-1 rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[10.5px] font-medium text-[var(--accent)]"
                >
                  #{{ lbl }}
                  <button type="button" class="opacity-70 hover:opacity-100" @click="removeConversationLabel(lbl)">
                    ×
                  </button>
                </span>
              </div>
              <div class="mt-1.5 flex gap-1">
                <input
                  v-model="newConvLabel"
                  class="input !py-1 text-xs"
                  placeholder="添加标签按回车…"
                  @keyup.enter="addConversationLabel"
                />
                <button type="button" class="btn btn-xs" @click="addConversationLabel">
                  <Tag class="h-3 w-3" />
                </button>
              </div>
            </div>

            <!-- CSAT 满意度评分 -->
            <div class="flex items-center justify-between pt-1">
              <span class="text-[11px] text-[var(--muted)]">满意度 CSAT</span>
              <div class="flex items-center gap-0.5">
                <button
                  v-for="n in 5"
                  :key="n"
                  type="button"
                  class="p-0.5 transition hover:scale-110"
                  @click="patchConversation({ csat_rating: n }, `已记录 ${n} 星满意度`)"
                >
                  <Star
                    class="h-3.5 w-3.5"
                    :class="
                      (activeConv.csat_rating || 0) >= n
                        ? 'fill-amber-400 text-amber-400'
                        : 'text-[var(--muted)]/40'
                    "
                  />
                </button>
              </div>
            </div>
          </div>

          <!-- 跨渠道绑定身份（ContactInboxes） -->
          <div class="space-y-1.5 border-b border-[var(--line-subtle)] py-3.5">
            <div class="flex items-center justify-between">
              <span class="text-xs font-bold text-[var(--ink)]">
                已关联社媒身份 ({{ activeContactInboxes.length }})
              </span>
              <button
                type="button"
                class="text-[11px] text-[var(--accent)] hover:underline"
                @click="activeSubTab = 'crm_macros'; mergeBaseId = activeContact.id; loadContacts()"
              >
                合并重复号
              </button>
            </div>
            <div
              v-for="ci in activeContactInboxes"
              :key="ci.id"
              class="flex items-center justify-between gap-2 rounded-lg bg-[var(--surface-alt)] px-2.5 py-1.5 text-[11px]"
            >
              <span
                class="rounded border px-1 py-0.2 text-[9.5px] font-bold"
                :class="channelMeta(ci.channel_type).badgeClass"
              >
                {{ channelMeta(ci.channel_type).short }}
              </span>
              <span class="mono min-w-0 flex-1 truncate text-[var(--ink)]">{{ ci.source_id }}</span>
            </div>
          </div>

          <!-- 统一客户 CRM 档案与自定义属性 -->
          <div class="space-y-2.5 pt-3.5 text-xs">
            <div class="flex items-center justify-between">
              <span class="font-bold text-[var(--ink)]">客户统一档案 (CRM)</span>
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="savingContact"
                @click="handleSaveContact"
              >
                {{ savingContact ? '保存中…' : '保存档案' }}
              </button>
            </div>
            <input v-model="contactDraft.name" class="input !py-1.5 text-xs" placeholder="客户姓名" />
            <div class="grid grid-cols-2 gap-1.5">
              <input v-model="contactDraft.phone" class="input !py-1.5 text-xs" placeholder="手机号" />
              <input v-model="contactDraft.email" class="input !py-1.5 text-xs" placeholder="邮箱" />
            </div>
            <div class="grid grid-cols-2 gap-1.5">
              <input v-model="contactDraft.company" class="input !py-1.5 text-xs" placeholder="公司 / 品牌" />
              <select v-model="contactDraft.crm_status" class="input !py-1.5 text-xs">
                <option value="new">新线索</option>
                <option value="contacted">已触达</option>
                <option value="replied">已回复</option>
                <option value="converted">已转化</option>
                <option value="ignored">忽略</option>
              </select>
            </div>
            <input v-model="contactDraft.tagsText" class="input !py-1.5 text-xs" placeholder="客户标签（逗号分隔）" />
            <textarea
              v-model="contactDraft.note"
              rows="2"
              class="input text-xs"
              placeholder="长期客户画像备注…"
            ></textarea>

            <!-- Chatwoot Custom Attributes -->
            <div class="space-y-1.5 pt-1">
              <div class="flex items-center justify-between text-[11px] text-[var(--muted)]">
                <span>自定义属性（Custom Attributes）</span>
                <button
                  type="button"
                  class="text-[var(--accent)] hover:underline"
                  @click="contactDraft.attrs.push({ key: '', value: '' })"
                >
                  + 新增字段
                </button>
              </div>
              <div
                v-for="(pair, idx) in contactDraft.attrs"
                :key="idx"
                class="flex items-center gap-1"
              >
                <input v-model="pair.key" class="input !py-1 text-[11px]" placeholder="键(如订单号)" />
                <input v-model="pair.value" class="input !py-1 text-[11px]" placeholder="值" />
                <button
                  type="button"
                  class="text-[var(--muted)] hover:text-rose-500"
                  @click="contactDraft.attrs.splice(idx, 1)"
                >
                  ×
                </button>
              </div>
            </div>
          </div>
        </template>
        <div v-else class="flex flex-1 flex-col items-center justify-center text-center text-xs text-[var(--muted)]">
          <UserCheck class="h-7 w-7 opacity-35" />
          <p class="mt-2">选中会话后可查看并编辑客户跨渠道档案</p>
        </div>
      </div>
    </div>

    <!-- ==================== TAB 2: 社媒渠道接入中心（Chatwoot Channel Catalog） ==================== -->
    <div v-else-if="activeSubTab === 'channels'" class="space-y-4">
      <!-- 11 大社媒/通讯渠道目录 -->
      <div class="card p-4">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="text-sm font-bold text-[var(--ink)]">支持的社媒与全渠道接入矩阵</h3>
            <p class="text-xs text-[var(--muted)]">
              参考 Chatwoot 全渠道设计，覆盖海外主流社媒、国内企业微信/QQ、官网在线组件与自定义万能 API 通道；点击卡片即可一键接入。
            </p>
          </div>
        </div>
        <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
          <button
            v-for="ch in OMNI_CHANNEL_CATALOG"
            :key="ch.type"
            type="button"
            class="group flex flex-col justify-between rounded-[12px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-left transition hover:border-[var(--accent)] hover:bg-[var(--surface)]"
            :disabled="!canManageChannels"
            @click="canManageChannels && openCreateInbox(ch.type)"
          >
            <div>
              <div class="flex items-center justify-between gap-2">
                <span class="rounded-md border px-2 py-0.5 text-[10.5px] font-bold" :class="ch.badgeClass">
                  {{ ch.short }}
                </span>
                <span class="text-[11px] font-medium text-[var(--muted)] group-hover:text-[var(--accent)]">
                  {{
                    inboxes.filter((i) => i.channel_type === ch.type).length > 0
                      ? `已接入 ${inboxes.filter((i) => i.channel_type === ch.type).length}`
                      : '+ 接入'
                  }}
                </span>
              </div>
              <div class="mt-2 text-[13px] font-bold text-[var(--ink)]">{{ ch.label }}</div>
              <p class="mt-1 text-[11.5px] leading-relaxed text-[var(--muted)]">{{ ch.desc }}</p>
            </div>
          </button>
        </div>
      </div>

      <!-- 已接入的收件箱列表 -->
      <div class="card p-4">
        <div class="mb-3 flex items-center justify-between">
          <h3 class="text-sm font-bold text-[var(--ink)]">已接入的渠道收件箱 ({{ inboxes.length }})</h3>
          <span class="text-xs text-[var(--muted)]">所有 Webhook 路径已支持 HTTPS 签名验证与幂等防重</span>
        </div>

        <div v-if="inboxes.length === 0" class="rounded-[12px] border border-dashed border-[var(--line)] p-8 text-center text-xs text-[var(--muted)]">
          尚未接入任何外部社媒渠道。点击上方任意平台卡片即可创建（推荐先试「官网在线客服组件」或「自定义 API 通道」，零第三方审核即时体验）。
        </div>

        <div v-else class="grid grid-cols-1 gap-3 lg:grid-cols-2">
          <div
            v-for="ib in inboxes"
            :key="ib.id"
            class="flex flex-col justify-between gap-3 rounded-[13px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-4"
          >
            <div class="space-y-2">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <span class="rounded-md border px-2 py-0.5 text-[10.5px] font-bold" :class="channelMeta(ib.channel_type).badgeClass">
                    {{ channelMeta(ib.channel_type).short }}
                  </span>
                  <span class="text-sm font-bold text-[var(--ink)]">{{ ib.name }}</span>
                  <span
                    class="rounded-full px-2 py-0.5 text-[10px] font-semibold"
                    :class="
                      !ib.enabled
                        ? 'bg-slate-500/15 text-slate-500'
                        : ib.status === '异常'
                          ? 'bg-rose-500/15 text-rose-600 dark:text-rose-300'
                          : 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'
                    "
                  >
                    {{ !ib.enabled ? '已停用' : ib.status }}
                  </span>
                </div>
                <div class="mono text-[11px] text-[var(--muted)]">
                  收 {{ ib.total_received }} / 发 {{ ib.total_sent }} · 活跃 {{ ib.open_conversations }}
                </div>
              </div>

              <div class="flex flex-wrap gap-1.5 text-[10.5px]">
                <span v-if="ib.ai_auto_reply_enabled" class="badge badge-blue">🤖 AI 知识库自动回复</span>
                <span v-if="ib.greeting_enabled" class="badge">👋 自动欢迎语</span>
                <span v-if="ib.working_hours_enabled" class="badge">
                  ⏰ 值守 {{ ib.working_hours_start }}–{{ ib.working_hours_end }}
                </span>
                <span v-if="ib.auto_assign_mode !== 'none'" class="badge">
                  🎯 {{ ib.auto_assign_mode === 'round_robin' ? '自动轮询派单' : `指派 @${ib.auto_assign_agent}` }}
                </span>
                <span v-for="t in ib.tags" :key="t" class="badge">#{{ t }}</span>
              </div>

              <!-- Webhook URL 或 官网小组件嵌入脚本 -->
              <div class="rounded-lg border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-2">
                <div class="mb-1 flex items-center justify-between text-[10.5px] text-[var(--muted)]">
                  <span>{{ ib.channel_type === 'web_widget' ? '官网 <script> 嵌入代码' : 'Webhook 回调地址（GET 握手 + POST 入站）' }}</span>
                  <button
                    type="button"
                    class="inline-flex items-center gap-1 text-[var(--accent)] hover:underline"
                    @click="
                      copyText(
                        ib.channel_type === 'web_widget' ? widgetEmbedSnippet(ib) : fullWebhookUrl(ib),
                        ib.channel_type === 'web_widget' ? '官网嵌入代码' : 'Webhook 回调地址',
                      )
                    "
                  >
                    <Copy class="h-3 w-3" />
                    复制
                  </button>
                </div>
                <code class="mono block break-all text-[11px] text-[var(--ink)]">
                  {{ ib.channel_type === 'web_widget' ? widgetEmbedSnippet(ib) : fullWebhookUrl(ib) }}
                </code>
              </div>

              <p v-if="ib.last_error" class="text-[11px] text-rose-600 dark:text-rose-300">
                最近异常：{{ ib.last_error }}
              </p>
            </div>

            <div class="flex flex-wrap items-center justify-end gap-1.5 border-t border-[var(--line-subtle)] pt-2.5">
              <button type="button" class="btn btn-xs" @click="openSimulateModal(ib)">
                <FlaskConical class="h-3 w-3 text-[var(--accent)]" />
                模拟来信
              </button>
              <button
                v-if="canManageChannels"
                type="button"
                class="btn btn-xs"
                :disabled="testingInboxId === ib.id"
                @click="handleTestInbox(ib)"
              >
                <Sparkles class="h-3 w-3" />
                {{ testingInboxId === ib.id ? '检测中…' : '连通自检' }}
              </button>
              <button
                v-if="canManageChannels && ib.channel_type !== 'web_widget'"
                type="button"
                class="btn btn-xs"
                @click="openBroadcastModal(ib)"
              >
                <Megaphone class="h-3 w-3" />
                推送广播
              </button>
              <button v-if="canManageChannels" type="button" class="btn btn-xs" @click="openEditInbox(ib)">
                <Edit3 class="h-3 w-3" />
                编辑
              </button>
              <button v-if="canManageChannels" type="button" class="btn btn-danger btn-xs" @click="handleDeleteInbox(ib)">
                <Trash2 class="h-3 w-3" />
                删除
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- ==================== TAB 3: Chatwoot 客服宏与跨渠道联系人 ==================== -->
    <div v-else class="grid grid-cols-1 gap-4 lg:grid-cols-12">
      <!-- 左侧：Chatwoot 一键多动作客服宏（Macros） -->
      <div class="card space-y-4 p-4 lg:col-span-6">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="flex items-center gap-1.5 text-sm font-bold text-[var(--ink)]">
              <Zap class="h-4 w-4 text-[var(--accent)]" />
              一键多动作客服宏（Chatwoot Macros）
            </h3>
            <p class="text-xs text-[var(--muted)]">
              把“发话术 + 记内部备注 + 打标签 + 改优先级/状态 + 派单/延后”编排成一个按钮，在收件箱一键执行。
            </p>
          </div>
          <div class="flex flex-wrap gap-1">
            <button type="button" class="btn btn-xs" @click="applyStarterMacroPreset('vip')">模板：VIP升级</button>
            <button type="button" class="btn btn-xs" @click="applyStarterMacroPreset('resolve')">模板：礼貌结单</button>
            <button type="button" class="btn btn-xs" @click="applyStarterMacroPreset('followup')">模板：24h延后</button>
          </div>
        </div>

        <!-- 宏编辑器 -->
        <div class="surface-muted space-y-2.5 p-3.5 text-xs">
          <div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
            <input v-model="macroDraft.name" class="input !bg-[var(--surface)] sm:col-span-2" placeholder="快捷宏名称（如：高意向 VIP 升级）" />
            <select v-model="macroDraft.visibility" class="input !bg-[var(--surface)]">
              <option v-if="canManageChannels" value="global">全局团队可用</option>
              <option value="personal">仅自己可见</option>
            </select>
          </div>
          <input v-model="macroDraft.description" class="input !bg-[var(--surface)]" placeholder="用途说明（可选）" />

          <div class="space-y-1.5">
            <div class="flex items-center justify-between text-[11px] font-medium text-[var(--ink-secondary)]">
              <span>执行动作序列（按顺序原子执行）</span>
              <button
                type="button"
                class="text-[var(--accent)] hover:underline"
                @click="macroDraft.actions.push({ kind: 'add_label', value: '' })"
              >
                + 增加一步
              </button>
            </div>
            <div
              v-for="(act, idx) in macroDraft.actions"
              :key="idx"
              class="flex items-center gap-1.5"
            >
              <select v-model="act.kind" class="input w-36 shrink-0 !bg-[var(--surface)] !py-1.5 text-xs">
                <option value="send_message">发送对外回复</option>
                <option value="add_private_note">添加内部备注</option>
                <option value="add_label">添加会话标签</option>
                <option value="remove_label">移除会话标签</option>
                <option value="set_status">设置会话状态</option>
                <option value="set_priority">设置优先级</option>
                <option value="assign_agent">指派坐席(self/名)</option>
                <option value="snooze_mins">延后唤醒(分钟)</option>
                <option value="set_crm_status">更新CRM阶段</option>
              </select>
              <input
                v-model="act.value"
                class="input flex-1 !bg-[var(--surface)] !py-1.5 text-xs"
                placeholder="动作参数值（如话术文本 / VIP / high / resolved / 1440）"
              />
              <button
                v-if="macroDraft.actions.length > 1"
                type="button"
                class="text-[var(--muted)] hover:text-rose-500"
                @click="macroDraft.actions.splice(idx, 1)"
              >
                ×
              </button>
            </div>
          </div>

          <div class="flex justify-end">
            <button type="button" class="btn btn-primary btn-xs" :disabled="savingMacro" @click="handleSaveMacro">
              {{ savingMacro ? '保存中…' : '保存客服宏' }}
            </button>
          </div>
        </div>

        <!-- 已有客服宏列表 -->
        <div class="space-y-2">
          <div v-if="macros.length === 0" class="py-4 text-center text-xs text-[var(--muted)]">
            暂无客服宏，可点击右上角模板一键生成。
          </div>
          <div
            v-for="m in macros"
            :key="m.id"
            class="flex items-start justify-between gap-2 rounded-[11px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3"
          >
            <div class="min-w-0 space-y-1">
              <div class="flex items-center gap-2">
                <span class="text-xs font-bold text-[var(--ink)]">{{ m.name }}</span>
                <span class="badge !py-0 !text-[10px]">{{ m.visibility === 'global' ? '全局' : '个人' }}</span>
              </div>
              <p v-if="m.description" class="text-[11px] text-[var(--muted)]">{{ m.description }}</p>
              <div class="flex flex-wrap gap-1">
                <span
                  v-for="(a, ai) in m.actions"
                  :key="ai"
                  class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10px] text-[var(--ink-secondary)]"
                >
                  {{ macroActionLabel(a.kind) }}: {{ a.value.slice(0, 24) }}
                </span>
              </div>
            </div>
            <button type="button" class="btn btn-danger btn-xs shrink-0" @click="handleDeleteMacro(m)">
              <Trash2 class="h-3 w-3" />
            </button>
          </div>
        </div>
      </div>

      <!-- 右侧：全渠道统一联系人名录与跨渠道合并（Contact Merge） -->
      <div class="card space-y-4 p-4 lg:col-span-6">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="flex items-center gap-1.5 text-sm font-bold text-[var(--ink)]">
              <Users class="h-4 w-4 text-[var(--accent)]" />
              全渠道统一联系人名录 ({{ allContacts.length }})
            </h3>
            <p class="text-xs text-[var(--muted)]">
              同一客户在 WhatsApp、Instagram、企微、QQ 或官网的不同身份可一键合并归档。
            </p>
          </div>
          <div class="flex items-center gap-1.5">
            <input
              v-model="contactSearch"
              class="input !w-44 !py-1 text-xs"
              placeholder="搜索姓名/手机/ID…"
              @keyup.enter="loadContacts"
            />
            <button type="button" class="btn btn-xs" @click="loadContacts">查</button>
          </div>
        </div>

        <!-- 合并工具条 -->
        <div class="surface-muted space-y-2 p-3 text-xs">
          <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
            <GitMerge class="h-3.5 w-3.5 text-[var(--accent)]" />
            跨渠道重复联系人合并（Contact Merge）
          </div>
          <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
            <select v-model="mergeBaseId" class="input !bg-[var(--surface)] !py-1.5 text-xs">
              <option value="">选择保留的主联系人…</option>
              <option v-for="row in allContacts" :key="row.contact.id" :value="row.contact.id">
                {{ row.contact.name }} ({{ row.contact_inboxes.length }}渠道)
              </option>
            </select>
            <select v-model="mergeSourceId" class="input !bg-[var(--surface)] !py-1.5 text-xs">
              <option value="">选择要并入的重复联系人…</option>
              <option
                v-for="row in allContacts.filter((r) => r.contact.id !== mergeBaseId)"
                :key="row.contact.id"
                :value="row.contact.id"
              >
                {{ row.contact.name }} ({{ row.contact_inboxes.length }}渠道)
              </option>
            </select>
          </div>
          <div class="flex justify-end">
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="!mergeBaseId || !mergeSourceId || mergingContacts"
              @click="handleMergeContacts"
            >
              <GitMerge class="h-3 w-3" />
              {{ mergingContacts ? '合并中…' : '执行跨渠道合并' }}
            </button>
          </div>
        </div>

        <div class="max-h-[460px] divide-y divide-[var(--line-subtle)] overflow-y-auto">
          <div v-if="allContacts.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
            暂无全渠道联系人档案
          </div>
          <div
            v-for="row in allContacts"
            :key="row.contact.id"
            class="flex items-start justify-between gap-2 py-2.5 text-xs"
          >
            <div class="min-w-0 space-y-1">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="font-bold text-[var(--ink)]">{{ row.contact.name }}</span>
                <span class="badge !py-0 !text-[10px]">{{ row.contact.crm_status }}</span>
                <span v-if="row.contact.phone" class="mono text-[11px] text-[var(--muted)]">{{ row.contact.phone }}</span>
                <span v-if="row.contact.email" class="mono text-[11px] text-[var(--muted)]">{{ row.contact.email }}</span>
              </div>
              <div class="flex flex-wrap gap-1">
                <span
                  v-for="ci in row.contact_inboxes"
                  :key="ci.id"
                  class="inline-flex items-center gap-1 rounded border px-1.5 py-0.2 text-[10px]"
                  :class="channelMeta(ci.channel_type).badgeClass"
                >
                  {{ channelMeta(ci.channel_type).short }} · {{ ci.source_id }}
                </span>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- 新建/编辑渠道弹窗 -->
    <OmniInboxModal
      :open="inboxModalOpen"
      :editing-inbox="editingInbox"
      :initial-channel="initialChannel"
      @close="inboxModalOpen = false"
      @saved="onInboxSaved"
    />

    <!-- 模拟客户来信沙盒弹窗 -->
    <div
      v-if="simModalInbox"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="simModalInbox = null"
    >
      <div class="modal-panel w-full max-w-md space-y-4 p-5">
        <div>
          <h3 class="text-sm font-bold text-[var(--ink)]">
            沙盒模拟客户来信 · {{ simModalInbox.name }}
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            直接向「{{ simModalInbox.channel_label }}」注入一条入站消息，用于联调自动欢迎语、AI 知识库、自动派单与三栏收件箱。
          </p>
        </div>
        <div class="space-y-2.5 text-xs">
          <div class="grid grid-cols-2 gap-2">
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">模拟外部 source_id</label>
              <input v-model="simSourceId" class="input mono" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">客户昵称</label>
              <input v-model="simSenderName" class="input" />
            </div>
          </div>
          <div>
            <label class="mb-1 block text-[11px] text-[var(--muted)]">手机号（可选，同手机号将自动跨渠道归并）</label>
            <input v-model="simPhone" class="input mono" placeholder="+8613800138000" />
          </div>
          <div>
            <label class="mb-1 block text-[11px] text-[var(--muted)]">客户咨询内容</label>
            <textarea v-model="simContent" rows="3" class="input"></textarea>
          </div>
        </div>
        <div class="flex justify-end gap-2">
          <button type="button" class="btn btn-sm" @click="simModalInbox = null">取消</button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="simBusy" @click="submitSimulate">
            {{ simBusy ? '注入中…' : '立即模拟入站' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 跨渠道推送广播弹窗 -->
    <div
      v-if="bcModalInbox"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="bcModalInbox = null"
    >
      <div class="modal-panel w-full max-w-md space-y-4 p-5">
        <div>
          <h3 class="text-sm font-bold text-[var(--ink)]">
            跨渠道推送广播 · {{ bcModalInbox.name }}
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            {{
              bcModalInbox.channel_type === 'wecom' && bcModalInbox.config.webhook_url
                ? '已配置企微群机器人 Webhook，留空目标将直接向该企业微信群推送。'
                : '留空目标将自动推送给该渠道已沉淀的历史联系人（最多 100 条），也可手动每行填写一个外部 ID。'
            }}
          </p>
        </div>
        <div class="space-y-2.5 text-xs">
          <div>
            <label class="mb-1 block text-[11px] text-[var(--muted)]">推送正文</label>
            <textarea v-model="bcContent" rows="4" class="input" placeholder="输入通知或营销文案…"></textarea>
          </div>
          <div>
            <label class="mb-1 block text-[11px] text-[var(--muted)]">指定目标 source_id（可选，每行一个）</label>
            <textarea
              v-model="bcTargetsText"
              rows="2"
              class="input mono"
              placeholder="如 WhatsApp 手机号 / QQ group:123456 / 企微 userid"
            ></textarea>
          </div>
        </div>
        <div class="flex justify-end gap-2">
          <button type="button" class="btn btn-sm" @click="bcModalInbox = null">取消</button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="bcBusy" @click="submitBroadcast">
            {{ bcBusy ? '推送中…' : '立即推送' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
