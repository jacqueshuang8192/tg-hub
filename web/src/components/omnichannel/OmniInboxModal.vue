<script lang="ts">
import type { OmniChannelType } from '../../api/client'

export interface ChannelCatalogItem {
  type: OmniChannelType
  label: string
  short: string
  badgeClass: string
  desc: string
  category: 'social' | 'cn' | 'web'
}

export const OMNI_CHANNEL_CATALOG: ChannelCatalogItem[] = [
  {
    type: 'whatsapp',
    label: 'WhatsApp Business',
    short: 'WA',
    badgeClass: 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300 border-emerald-500/25',
    desc: 'Meta Cloud API 官方直连，支持图文/文档收发与 Webhook 验签',
    category: 'social',
  },
  {
    type: 'facebook',
    label: 'Facebook Messenger',
    short: 'FB',
    badgeClass: 'bg-blue-500/15 text-blue-700 dark:text-blue-300 border-blue-500/25',
    desc: 'Meta 主页私信接待与自动回复，自动过滤回声消息',
    category: 'social',
  },
  {
    type: 'instagram',
    label: 'Instagram Direct',
    short: 'IG',
    badgeClass: 'bg-pink-500/15 text-pink-700 dark:text-pink-300 border-pink-500/25',
    desc: 'Instagram 商业号私信 DM 统一进件与 AI 知识库答疑',
    category: 'social',
  },
  {
    type: 'line',
    label: 'LINE',
    short: 'LINE',
    badgeClass: 'bg-green-500/15 text-green-700 dark:text-green-300 border-green-500/25',
    desc: 'LINE Official Account Messaging API（HMAC-SHA256 验签）',
    category: 'social',
  },
  {
    type: 'tiktok',
    label: 'TikTok Business',
    short: 'TT',
    badgeClass: 'bg-slate-800/15 text-slate-800 dark:bg-white/15 dark:text-white border-slate-500/25',
    desc: 'TikTok 商业号私信会话与官方签名 Webhook 接收',
    category: 'social',
  },
  {
    type: 'twitter',
    label: 'X (Twitter) DM',
    short: 'X',
    badgeClass: 'bg-neutral-800/15 text-neutral-800 dark:bg-neutral-200/15 dark:text-neutral-200 border-neutral-500/25',
    desc: 'X API v2 私信收发，原生支持 GET crc_token 握手验证',
    category: 'social',
  },
  {
    type: 'wecom',
    label: '企业微信 / 微信客服',
    short: '企微',
    badgeClass: 'bg-sky-500/15 text-sky-700 dark:text-sky-300 border-sky-500/25',
    desc: '支持群机器人 Webhook 推送与官方自建应用/微信客服（原生 AES-256-CBC 加解密）',
    category: 'cn',
  },
  {
    type: 'qq_official',
    label: 'QQ 官方机器人',
    short: 'QQ官',
    badgeClass: 'bg-cyan-500/15 text-cyan-700 dark:text-cyan-300 border-cyan-500/25',
    desc: 'QQ 开放平台 Bot v2，支持单聊、群聊与频道消息',
    category: 'cn',
  },
  {
    type: 'qq_onebot',
    label: 'QQ OneBot v11',
    short: 'QQ',
    badgeClass: 'bg-indigo-500/15 text-indigo-700 dark:text-indigo-300 border-indigo-500/25',
    desc: '对接 NapCat / Lagrange / LLOneBot，支持私聊与 QQ 群双向托管',
    category: 'cn',
  },
  {
    type: 'web_widget',
    label: '官网在线客服组件',
    short: '官网',
    badgeClass: 'bg-teal-500/15 text-teal-700 dark:text-teal-300 border-teal-500/25',
    desc: 'Chatwoot 同款 Website Live Chat，复制一行 <script> 零依赖上线',
    category: 'web',
  },
  {
    type: 'custom_api',
    label: '自定义 API 通道',
    short: 'API',
    badgeClass: 'bg-amber-500/15 text-amber-700 dark:text-amber-300 border-amber-500/25',
    desc: 'Chatwoot Channel::Api 同款万能双向通道，桥接个人微信/公众号/飞书/App',
    category: 'web',
  },
]
</script>

<script setup lang="ts">
/**
 * 全渠道社媒收件箱创建与编辑弹窗（参考 Chatwoot Add Inbox 向导）。
 *
 * 按所选社媒/通讯平台动态展示对应官方凭据字段，并统一配置欢迎语、工作时段、
 * 自动分派策略、AI 知识库兜底与 RBAC 多租户分组标签。
 */
import { computed, ref, watch } from 'vue'
import { Bot, Clock, Globe, KeyRound, MessageCircle, Shield, Sparkles, X } from 'lucide-vue-next'
import { api, type OmniChannelType, type OmniInboxView } from '../../api/client'
import { useEscapeKey } from '../../composables/useEscapeKey'
import { store, toast } from '../../stores/app'

const props = defineProps<{
  open: boolean
  editingInbox: OmniInboxView | null
  initialChannel?: OmniChannelType
}>()

const emit = defineEmits<{
  close: []
  saved: [inbox: OmniInboxView, generatedToken?: string]
}>()

useEscapeKey(
  () => props.open,
  () => emit('close'),
)

const saving = ref(false)
const channelType = ref<OmniChannelType>('whatsapp')
const name = ref('')
const enabled = ref(true)
const tagsText = ref('')
const greetingEnabled = ref(false)
const greetingMessage = ref('')
const workingHoursEnabled = ref(false)
const workingHoursStart = ref('09:00')
const workingHoursEnd = ref('18:00')
const outOfOfficeMessage = ref('')
const autoAssignMode = ref<'none' | 'round_robin' | 'specific'>('none')
const autoAssignAgent = ref('')
const aiAutoReplyEnabled = ref(false)
const aiPrompt = ref('')
const kbCategoriesText = ref('')
const aiCooldownSecs = ref(15)

// Platform config fields
const phoneNumberId = ref('')
const pageId = ref('')
const igAccountId = ref('')
const businessId = ref('')
const accountId = ref('')
const accessToken = ref('')
const appSecret = ref('')
const verifyToken = ref('')
const corpId = ref('')
const agentId = ref('')
const encodingAesKey = ref('')
const openKfid = ref('')
const webhookUrl = ref('')
const apiBase = ref('')
const widgetAccentColor = ref('#0d8a72')
const widgetTitle = ref('Asp 在线客服')
const widgetWelcomeText = ref('您好！有任何问题欢迎随时留言，我们与 AI 顾问将第一时间回复。')
const widgetAllowedOriginsText = ref('')
const sandbox = ref(false)

const isEditing = computed(() => Boolean(props.editingInbox))
const activeChannelMeta = computed(
  () => OMNI_CHANNEL_CATALOG.find((c) => c.type === channelType.value) || OMNI_CHANNEL_CATALOG[0],
)

function resetFromProps() {
  const ed = props.editingInbox
  if (ed) {
    channelType.value = ed.channel_type
    name.value = ed.name
    enabled.value = ed.enabled
    tagsText.value = (ed.tags || []).join(', ')
    greetingEnabled.value = ed.greeting_enabled
    greetingMessage.value = ed.greeting_message || ''
    workingHoursEnabled.value = ed.working_hours_enabled
    workingHoursStart.value = ed.working_hours_start || '09:00'
    workingHoursEnd.value = ed.working_hours_end || '18:00'
    outOfOfficeMessage.value = ed.out_of_office_message || ''
    autoAssignMode.value = (ed.auto_assign_mode as 'none' | 'round_robin' | 'specific') || 'none'
    autoAssignAgent.value = ed.auto_assign_agent || ''
    aiAutoReplyEnabled.value = ed.ai_auto_reply_enabled
    aiPrompt.value = ed.ai_prompt || ''
    kbCategoriesText.value = (ed.kb_categories || []).join(', ')
    aiCooldownSecs.value = ed.ai_cooldown_secs ?? 15

    phoneNumberId.value = ed.config.phone_number_id || ''
    pageId.value = ed.config.page_id || ''
    igAccountId.value = ed.config.ig_account_id || ''
    businessId.value = ed.config.business_id || ''
    accountId.value = ed.config.account_id || ''
    accessToken.value = ''
    appSecret.value = ''
    verifyToken.value = ''
    corpId.value = ed.config.corp_id || ''
    agentId.value = ed.config.agent_id || ''
    encodingAesKey.value = ''
    openKfid.value = ed.config.open_kfid || ''
    webhookUrl.value = ed.config.webhook_url || ''
    apiBase.value = ed.config.api_base || ''
    widgetAccentColor.value = ed.config.widget_accent_color || '#0d8a72'
    widgetTitle.value = ed.config.widget_title || ed.name || 'Asp 在线客服'
    widgetWelcomeText.value = ed.config.widget_welcome_text || ''
    widgetAllowedOriginsText.value = (ed.config.widget_allowed_origins || []).join('\n')
    sandbox.value = Boolean(ed.config.sandbox)
  } else {
    channelType.value = props.initialChannel || 'whatsapp'
    const meta = OMNI_CHANNEL_CATALOG.find((c) => c.type === channelType.value)
    name.value = meta ? `${meta.label} 渠道` : '新建社媒渠道'
    enabled.value = true
    tagsText.value = store.allowedTags.length > 0 ? store.allowedTags[0] : ''
    greetingEnabled.value = channelType.value === 'web_widget'
    greetingMessage.value = '您好！欢迎联系我们，请问有什么可以帮您？'
    workingHoursEnabled.value = false
    workingHoursStart.value = '09:00'
    workingHoursEnd.value = '18:00'
    outOfOfficeMessage.value = '当前非人工客服值守时段，我们已收到您的留言，上线后将第一时间处理。'
    autoAssignMode.value = 'round_robin'
    autoAssignAgent.value = ''
    aiAutoReplyEnabled.value = false
    aiPrompt.value = ''
    kbCategoriesText.value = ''
    aiCooldownSecs.value = 15

    phoneNumberId.value = ''
    pageId.value = ''
    igAccountId.value = ''
    businessId.value = ''
    accountId.value = ''
    accessToken.value = ''
    appSecret.value = ''
    verifyToken.value = ''
    corpId.value = ''
    agentId.value = ''
    encodingAesKey.value = ''
    openKfid.value = ''
    webhookUrl.value = ''
    apiBase.value = channelType.value === 'qq_onebot' ? 'http://127.0.0.1:3000' : ''
    widgetAccentColor.value = '#0d8a72'
    widgetTitle.value = 'Asp 在线客服'
    widgetWelcomeText.value = '您好！有任何问题欢迎随时留言，我们与 AI 顾问将第一时间回复。'
    widgetAllowedOriginsText.value = ''
    sandbox.value = false
  }
}

watch(
  () => [props.open, props.editingInbox, props.initialChannel],
  () => {
    if (props.open) resetFromProps()
  },
  { immediate: true },
)

function pickChannel(t: OmniChannelType) {
  if (isEditing.value) return
  channelType.value = t
  const meta = OMNI_CHANNEL_CATALOG.find((c) => c.type === t)
  if (meta && (!name.value.trim() || name.value.endsWith('渠道'))) {
    name.value = `${meta.label} 渠道`
  }
  if (t === 'qq_onebot' && !apiBase.value.trim()) {
    apiBase.value = 'http://127.0.0.1:3000'
  }
}

async function submit() {
  if (saving.value) return
  const cleanName = name.value.trim()
  if (!cleanName) return toast('请填写渠道收件箱名称', 'error')

  const payload: Record<string, unknown> = {
    name: cleanName,
    channel_type: channelType.value,
    enabled: enabled.value,
    tags: tagsText.value
      .split(/[,，\s]+/)
      .map((s) => s.trim())
      .filter(Boolean),
    greeting_enabled: greetingEnabled.value,
    greeting_message: greetingMessage.value.trim(),
    working_hours_enabled: workingHoursEnabled.value,
    working_hours_start: workingHoursStart.value.trim(),
    working_hours_end: workingHoursEnd.value.trim(),
    out_of_office_message: outOfOfficeMessage.value.trim(),
    auto_assign_mode: autoAssignMode.value,
    auto_assign_agent: autoAssignAgent.value.trim(),
    ai_auto_reply_enabled: aiAutoReplyEnabled.value,
    ai_prompt: aiPrompt.value.trim(),
    kb_categories: kbCategoriesText.value
      .split(/[,，]+/)
      .map((s) => s.trim())
      .filter(Boolean),
    ai_cooldown_secs: Math.max(0, Math.min(3600, Number(aiCooldownSecs.value) || 0)),
    phone_number_id: phoneNumberId.value.trim(),
    page_id: pageId.value.trim(),
    ig_account_id: igAccountId.value.trim(),
    business_id: businessId.value.trim(),
    account_id: accountId.value.trim(),
    corp_id: corpId.value.trim(),
    agent_id: agentId.value.trim(),
    open_kfid: openKfid.value.trim(),
    webhook_url: webhookUrl.value.trim(),
    api_base: apiBase.value.trim(),
    widget_accent_color: widgetAccentColor.value.trim(),
    widget_title: widgetTitle.value.trim(),
    widget_welcome_text: widgetWelcomeText.value.trim(),
    widget_allowed_origins: widgetAllowedOriginsText.value
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean),
    sandbox: sandbox.value,
  }

  // 编辑模式下仅在用户输入新值时提交敏感密钥，避免误清空已有加密凭据
  if (!isEditing.value || accessToken.value.trim()) {
    payload.access_token = accessToken.value.trim()
  }
  if (!isEditing.value || appSecret.value.trim()) {
    payload.app_secret = appSecret.value.trim()
  }
  if (!isEditing.value || verifyToken.value.trim()) {
    payload.verify_token = verifyToken.value.trim()
  }
  if (!isEditing.value || encodingAesKey.value.trim()) {
    payload.encoding_aes_key = encodingAesKey.value.trim()
  }

  saving.value = true
  try {
    if (props.editingInbox) {
      const res = await api.updateOmniInbox(props.editingInbox.id, payload)
      toast(`已更新渠道「${res.inbox.name}」`, 'success')
      emit('saved', res.inbox)
    } else {
      const res = await api.createOmniInbox(payload)
      toast(`已接入渠道「${res.inbox.name}」`, 'success')
      emit('saved', res.inbox, res.generated_verify_token)
    }
    emit('close')
  } catch (e: any) {
    toast(e?.message || '保存社媒渠道配置失败', 'error')
  } finally {
    saving.value = false
  }
}
</script>

<template>
  <div
    v-if="open"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="emit('close')"
  >
    <div class="modal-panel max-h-[90dvh] w-full max-w-3xl overflow-y-auto p-6">
      <div class="flex items-start justify-between gap-3 border-b border-[var(--line-subtle)] pb-4">
        <div>
          <h3 class="flex items-center gap-2 text-[16px] font-bold text-[var(--ink)]">
            <Globe class="h-4.5 w-4.5 text-[var(--accent)]" />
            {{ isEditing ? `编辑渠道 · ${editingInbox?.name}` : '接入新的社媒 / 通讯渠道' }}
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            参考 Chatwoot Inbox 架构：所有接入渠道共享统一三栏收件箱、AI 知识库、联系人合并与快捷宏。
          </p>
        </div>
        <button
          type="button"
          class="inline-flex h-8 w-8 items-center justify-center rounded-lg text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]"
          @click="emit('close')"
        >
          <X class="h-4 w-4" />
        </button>
      </div>

      <form class="mt-5 space-y-5" @submit.prevent="submit">
        <!-- 1. 渠道平台选择器（新建时可选） -->
        <div v-if="!isEditing" class="space-y-2">
          <div class="text-xs font-semibold text-[var(--ink-secondary)]">1. 选择社媒 / 通讯平台</div>
          <div class="grid grid-cols-2 gap-2 sm:grid-cols-3 lg:grid-cols-4">
            <button
              v-for="ch in OMNI_CHANNEL_CATALOG"
              :key="ch.type"
              type="button"
              class="flex flex-col items-start gap-1 rounded-[11px] border p-2.5 text-left transition"
              :class="
                channelType === ch.type
                  ? 'border-[var(--accent)] bg-[var(--accent-soft)] ring-1 ring-[var(--accent-ring)]'
                  : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] hover:border-[var(--line)]'
              "
              @click="pickChannel(ch.type)"
            >
              <span
                class="rounded-md border px-1.5 py-0.5 text-[10px] font-bold"
                :class="ch.badgeClass"
              >
                {{ ch.short }}
              </span>
              <span class="text-xs font-semibold text-[var(--ink)]">{{ ch.label }}</span>
            </button>
          </div>
          <p class="text-[11.5px] text-[var(--muted)]">{{ activeChannelMeta.desc }}</p>
        </div>

        <!-- 2. 基础信息 -->
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-12">
          <div class="sm:col-span-6">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              收件箱显示名称 <span class="text-rose-500">*</span>
            </label>
            <input v-model="name" class="input" placeholder="如：海外 WhatsApp 售后号 / 企微客服总台" required />
          </div>
          <div class="sm:col-span-4">
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              RBAC 分组标签（逗号分隔）
            </label>
            <input v-model="tagsText" class="input" placeholder="如：出海组, VIP客服" />
          </div>
          <div class="flex items-end sm:col-span-2">
            <label class="flex h-[38px] w-full cursor-pointer items-center justify-center gap-2 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 text-xs font-medium text-[var(--ink)]">
              <input v-model="enabled" type="checkbox" class="accent-[var(--accent)]" />
              启用通道
            </label>
          </div>
        </div>

        <!-- 3. 平台专属连接凭据 -->
        <div class="surface-muted space-y-3 p-4">
          <div class="flex items-center gap-1.5 text-xs font-semibold text-[var(--ink)]">
            <KeyRound class="h-3.5 w-3.5 text-[var(--accent)]" />
            平台凭据与回调配置（{{ activeChannelMeta.label }}）
          </div>

          <!-- WhatsApp -->
          <div v-if="channelType === 'whatsapp'" class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Phone Number ID</label>
              <input v-model="phoneNumberId" class="input mono !bg-[var(--surface)]" placeholder="Meta 后台数字 ID" />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                Permanent Access Token
                <span v-if="editingInbox?.config.has_access_token" class="text-emerald-600">（已配置）</span>
              </label>
              <input
                v-model="accessToken"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_access_token ? '留空保持原 Token 不变' : 'EAAG...'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                App Secret（X-Hub-Signature-256 验签）
                <span v-if="editingInbox?.config.has_app_secret" class="text-emerald-600">（已配置）</span>
              </label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : '可选，建议填写防伪造'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                Webhook Verify Token（留空自动生成）
              </label>
              <input
                v-model="verifyToken"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.verify_token_hint || '留空将自动生成安全令牌'"
              />
            </div>
          </div>

          <!-- Facebook / Instagram -->
          <div
            v-else-if="channelType === 'facebook' || channelType === 'instagram'"
            class="grid grid-cols-1 gap-3 sm:grid-cols-2"
          >
            <div v-if="channelType === 'facebook'">
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Facebook Page ID</label>
              <input v-model="pageId" class="input mono !bg-[var(--surface)]" placeholder="公共主页 ID" />
            </div>
            <div v-else>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Instagram Account ID（可选）</label>
              <input v-model="igAccountId" class="input mono !bg-[var(--surface)]" placeholder="留空默认走 graph.instagram.com/me" />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                Access Token
                <span v-if="editingInbox?.config.has_access_token" class="text-emerald-600">（已配置）</span>
              </label>
              <input
                v-model="accessToken"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_access_token ? '留空保持不变' : '输入 Page / IG Token'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">App Secret（Webhook 验签）</label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : 'Meta App Secret'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Webhook Verify Token</label>
              <input
                v-model="verifyToken"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.verify_token_hint || '留空自动生成'"
              />
            </div>
          </div>

          <!-- LINE -->
          <div v-else-if="channelType === 'line'" class="grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Channel ID</label>
              <input v-model="accountId" class="input mono !bg-[var(--surface)]" placeholder="LINE Channel ID" />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Channel Secret（验签）</label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : 'LINE Channel Secret'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Channel Access Token</label>
              <input
                v-model="accessToken"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_access_token ? '留空保持不变' : '长期访问令牌'"
              />
            </div>
          </div>

          <!-- TikTok -->
          <div v-else-if="channelType === 'tiktok'" class="grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Business ID</label>
              <input v-model="businessId" class="input mono !bg-[var(--surface)]" placeholder="TikTok Business ID" />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Access Token</label>
              <input
                v-model="accessToken"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_access_token ? '留空保持不变' : 'Access-Token'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Client Secret（验签）</label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : 'Webhook 签名密钥'"
              />
            </div>
          </div>

          <!-- X / Twitter -->
          <div v-else-if="channelType === 'twitter'" class="grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">自身 X User ID（防回声）</label>
              <input v-model="accountId" class="input mono !bg-[var(--surface)]" placeholder="数字 User ID" />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">OAuth 2.0 Access Token</label>
              <input
                v-model="accessToken"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_access_token ? '留空保持不变' : '含 dm.write 权限'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Consumer Secret（CRC 校验）</label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : '用于 GET crc_token 握手'"
              />
            </div>
          </div>

          <!-- 企业微信 / 微信客服 -->
          <div v-else-if="channelType === 'wecom'" class="space-y-3">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                模式 A（轻量推送）：企微群机器人 Webhook URL（可选，填此项可直接群推送）
              </label>
              <input
                v-model="webhookUrl"
                class="input mono !bg-[var(--surface)]"
                placeholder="https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=..."
              />
            </div>
            <div class="grid grid-cols-1 gap-3 border-t border-[var(--line-subtle)] pt-3 sm:grid-cols-3">
              <div>
                <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">CorpID（企业 ID）</label>
                <input v-model="corpId" class="input mono !bg-[var(--surface)]" placeholder="ww..." />
              </div>
              <div>
                <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">AgentID（应用 ID）</label>
                <input v-model="agentId" class="input mono !bg-[var(--surface)]" placeholder="1000002" />
              </div>
              <div>
                <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">微信客服 open_kfid（可选）</label>
                <input v-model="openKfid" class="input mono !bg-[var(--surface)]" placeholder="填后直连外部个人微信" />
              </div>
              <div>
                <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                  应用 / 客服 Secret
                  <span v-if="editingInbox?.config.has_access_token" class="text-emerald-600">（已配置）</span>
                </label>
                <input
                  v-model="accessToken"
                  type="password"
                  autocomplete="off"
                  class="input mono !bg-[var(--surface)]"
                  :placeholder="editingInbox?.config.has_access_token ? '留空保持不变' : 'CorpSecret'"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">回调 Token（SHA1 验签）</label>
                <input
                  v-model="verifyToken"
                  class="input mono !bg-[var(--surface)]"
                  :placeholder="editingInbox?.config.verify_token_hint || '企微接收消息 Token'"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                  EncodingAESKey（43位）
                  <span v-if="editingInbox?.config.has_encoding_aes_key" class="text-emerald-600">（已配置）</span>
                </label>
                <input
                  v-model="encodingAesKey"
                  type="password"
                  autocomplete="off"
                  class="input mono !bg-[var(--surface)]"
                  :placeholder="editingInbox?.config.has_encoding_aes_key ? '留空保持不变' : '原生 AES-256-CBC 解密'"
                />
              </div>
            </div>
          </div>

          <!-- QQ 官方机器人 -->
          <div v-else-if="channelType === 'qq_official'" class="grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">QQ 开放平台 AppID</label>
              <input v-model="agentId" class="input mono !bg-[var(--surface)]" placeholder="1020..." />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">ClientSecret</label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : '机器人密钥'"
              />
            </div>
            <div class="flex items-end">
              <label class="flex h-[38px] w-full cursor-pointer items-center gap-2 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface)] px-3 text-xs">
                <input v-model="sandbox" type="checkbox" class="accent-[var(--accent)]" />
                沙箱测试环境（Sandbox）
              </label>
            </div>
          </div>

          <!-- QQ OneBot v11 -->
          <div v-else-if="channelType === 'qq_onebot'" class="grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">OneBot HTTP API 地址</label>
              <input
                v-model="apiBase"
                class="input mono !bg-[var(--surface)]"
                placeholder="http://127.0.0.1:3000"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">Access Token（可选）</label>
              <input
                v-model="accessToken"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_access_token ? '留空保持不变' : 'Bearer 鉴权令牌'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">上报 Secret（X-Signature SHA1）</label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : '可选，与 NapCat 上报一致'"
              />
            </div>
          </div>

          <!-- 官网在线客服组件 -->
          <div v-else-if="channelType === 'web_widget'" class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">气泡窗口标题</label>
              <input v-model="widgetTitle" class="input !bg-[var(--surface)]" placeholder="Asp 在线客服" />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">品牌主色（Hex）</label>
              <div class="flex items-center gap-2">
                <input v-model="widgetAccentColor" type="color" class="h-9 w-11 cursor-pointer rounded border border-[var(--line)] bg-transparent p-0.5" />
                <input v-model="widgetAccentColor" class="input mono !bg-[var(--surface)]" placeholder="#0d8a72" />
              </div>
            </div>
            <div class="sm:col-span-2">
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">访客首屏欢迎提示语</label>
              <input v-model="widgetWelcomeText" class="input !bg-[var(--surface)]" />
            </div>
            <div class="sm:col-span-2">
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                允许嵌入的网站域名白名单（每行一个完整 Origin，如 https://shop.example.com；留空不限制）
              </label>
              <textarea
                v-model="widgetAllowedOriginsText"
                rows="2"
                class="input mono !bg-[var(--surface)]"
                placeholder="https://www.example.com"
              ></textarea>
            </div>
          </div>

          <!-- Custom API -->
          <div v-else class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div class="sm:col-span-2">
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">
                出站回复 Webhook URL（坐席或 AI 回复时将携带 source_id 推送到此地址，留空则纯本地入列）
              </label>
              <input
                v-model="webhookUrl"
                class="input mono !bg-[var(--surface)]"
                placeholder="https://bridge.example.com/chatwoot-callback"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">入站鉴权 Token（X-Inbox-Token / Bearer）</label>
              <input
                v-model="verifyToken"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.verify_token_hint || '留空自动生成'"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] text-[var(--ink-secondary)]">出站 HMAC-SHA256 签名密钥（可选）</label>
              <input
                v-model="appSecret"
                type="password"
                autocomplete="off"
                class="input mono !bg-[var(--surface)]"
                :placeholder="editingInbox?.config.has_app_secret ? '留空保持不变' : '附带 X-Asp-Signature-256'"
              />
            </div>
          </div>
        </div>

        <!-- 4. Chatwoot 风格收件箱自动化（欢迎语 / 工作时段 / 自动派单 / AI 知识库） -->
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div class="rounded-[12px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3.5 space-y-2.5">
            <label class="flex cursor-pointer items-center gap-2 text-xs font-semibold text-[var(--ink)]">
              <input v-model="greetingEnabled" type="checkbox" class="accent-[var(--accent)]" />
              <MessageCircle class="h-3.5 w-3.5 text-[var(--accent)]" />
              新会话首触自动欢迎语
            </label>
            <textarea
              v-if="greetingEnabled"
              v-model="greetingMessage"
              rows="2"
              class="input text-xs"
              placeholder="首次收到新客户咨询时自动发送欢迎语（支持 {{name}} / {{channel}} / {A|B} Spintax）…"
            ></textarea>

            <label class="flex cursor-pointer items-center gap-2 pt-1 text-xs font-semibold text-[var(--ink)]">
              <input v-model="workingHoursEnabled" type="checkbox" class="accent-[var(--accent)]" />
              <Clock class="h-3.5 w-3.5 text-amber-500" />
              工作时段与非工作时段离岗回复
            </label>
            <div v-if="workingHoursEnabled" class="space-y-2">
              <div class="flex items-center gap-2 text-xs">
                <input v-model="workingHoursStart" type="time" class="input !py-1.5" />
                <span class="text-[var(--muted)]">至</span>
                <input v-model="workingHoursEnd" type="time" class="input !py-1.5" />
              </div>
              <textarea
                v-model="outOfOfficeMessage"
                rows="2"
                class="input text-xs"
                placeholder="非值守时段自动回复（同样支持 {{name}} / {{channel}} / {A|B} Spintax）…"
              ></textarea>
            </div>
          </div>

          <div class="rounded-[12px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3.5 space-y-2.5">
            <div class="flex items-center gap-1.5 text-xs font-semibold text-[var(--ink)]">
              <Shield class="h-3.5 w-3.5 text-[var(--accent)]" />
              新会话自动分派策略
            </div>
            <div class="grid grid-cols-3 gap-1.5">
              <button
                v-for="opt in [
                  { k: 'none', l: '手动认领' },
                  { k: 'round_robin', l: '均衡轮询' },
                  { k: 'specific', l: '指定坐席' },
                ]"
                :key="opt.k"
                type="button"
                class="rounded-lg border px-2 py-1.5 text-xs font-medium transition"
                :class="
                  autoAssignMode === opt.k
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
                "
                @click="autoAssignMode = opt.k as 'none' | 'round_robin' | 'specific'"
              >
                {{ opt.l }}
              </button>
            </div>
            <input
              v-if="autoAssignMode === 'specific'"
              v-model="autoAssignAgent"
              class="input text-xs"
              placeholder="输入后台坐席用户名（如 admin / alice）"
            />

            <label class="flex cursor-pointer items-center gap-2 pt-1 text-xs font-semibold text-[var(--ink)]">
              <input v-model="aiAutoReplyEnabled" type="checkbox" class="accent-[var(--accent)]" />
              <Bot class="h-3.5 w-3.5 text-[var(--accent)]" />
              启用 AI + 企业知识库自动客服
            </label>
            <div v-if="aiAutoReplyEnabled" class="space-y-2">
              <div class="grid grid-cols-2 gap-2">
                <input
                  v-model="kbCategoriesText"
                  class="input text-xs"
                  placeholder="知识库分类（留空全部）"
                />
                <input
                  v-model.number="aiCooldownSecs"
                  type="number"
                  min="0"
                  max="3600"
                  class="input text-xs"
                  placeholder="冷却秒数(15)"
                />
              </div>
              <textarea
                v-model="aiPrompt"
                rows="2"
                class="input text-xs"
                placeholder="可选专属角色人设与回复要求（自动注入匹配的知识库 FAQ）"
              ></textarea>
            </div>
          </div>
        </div>

        <div class="flex items-center justify-end gap-2 border-t border-[var(--line-subtle)] pt-4">
          <button type="button" class="btn" @click="emit('close')">取消</button>
          <button type="submit" class="btn btn-primary" :disabled="saving">
            <Sparkles class="h-3.5 w-3.5" />
            {{ saving ? '保存中…' : isEditing ? '保存配置' : '创建并生成回调地址' }}
          </button>
        </div>
      </form>
    </div>
  </div>
</template>
