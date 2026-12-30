<script setup lang="ts">
/**
 * Telegram 多 Bot 矩阵管理控制台视图。
 *
 * 支持：多 Bot 添加与批量导入、在线 getMe/Webhook/命令菜单/简介全量同步、在线修改 Bot 资料与命令、
 * HTTPS Webhook 绑定/释放、7×24 内置长轮询托管（自动收集订阅者/群聊 + 内联按钮菜单 + 规则与 AI 知识库回复）、
 * 单聊/频道精准推送、订阅者批量广播、订阅者与关联群组目录管理，以及一键设为系统告警 Bot。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  Activity,
  AppWindow,
  BarChart3,
  BellRing,
  Bot,
  CalendarClock,
  CheckCircle2,
  CheckSquare,
  ChevronDown,
  Copy,
  CopyPlus,
  Crosshair,
  Download,
  ExternalLink,
  FileUp,
  FlaskConical,
  Globe,
  ImagePlus,
  Languages,
  Link2,
  LogOut,
  Megaphone,
  MessageSquare,
  Play,
  Plus,
  QrCode,
  RefreshCw,
  Search,
  Send,
  Settings2,
  Shield,
  SlidersHorizontal,
  Sparkles,
  Square,
  Terminal,
  Trash2,
  Upload,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import {
  adjustQuizCorrectOnRemove,
  api,
  remapQuizCorrectOption,
  type BotActivityEvent,
  type BotAntispamEvalOutcome,
  type BotAutoReplyMatchType,
  type BotAutoReplyRule,
  type BotCampaignStat,
  type BotCommandItem,
  type BotCommandScope,
  type BotInlineArticle,
  type BotInlineButton,
  type BotInlineQueryPreviewItem,
  type BotAnalyticsSummary,
  type BotChatAdminItem,
  type BotChatRightsSnapshot,
  type BotDefaultAdminRights,
  type BotMatrixAnalyticsReport,
  type BotMenuButtonConfig,
  type BotRuleTestOutcome,
  type MatrixBotSubscriberHit,
  type MatrixBotSubscriberSearchResponse,
  type BotStarsLedgerSummary,
  type BotWebhookProbeResult,
  type GlobalBotActivityEvent,
  type PendingBotAutoDeleteItem,
  type BotSubscriberRecord,
  type ManagedBotView,
  type MatrixBroadcastBotReport,
  checkTelegramHtmlTagBalance,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import EntityAvatar from '../components/EntityAvatar.vue'
import BotChatInboxPanel from '../components/bots/BotChatInboxPanel.vue'
import { renderQrSvg } from '../utils/qrSvg'
import MessageTemplateBar from '../components/MessageTemplateBar.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshSchedules, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const bots = ref<ManagedBotView[]>([])
const summary = ref({ total: 0, online: 0, polling: 0, total_subscribers: 0 })
const loading = ref(false)
const syncingAll = ref(false)
const searchQuery = ref('')
const filterTag = ref('')
const botStatusFilter = ref<'all' | 'polling' | 'webhook' | 'error'>('all')
const sidebarBatchMode = ref(false)
const showMatrixOpsMenu = ref(false)
const showBlueprintMenu = ref(false)
const showSubToolsMenu = ref(false)
const showAddSubBar = ref(false)
const configSection = ref<'webhook' | 'commands' | 'menu' | 'rights'>('webhook')
const autoReplySection = ref<'rules' | 'ai_handoff' | 'group_guard' | 'growth_monetize' | 'sandbox'>('rules')
const showPersistentKeyboardEditor = ref(false)
const expandedRuleIds = ref<Set<string>>(new Set())
const openSubGovMenuChatId = ref<number | null>(null)
const subGovMenuPos = ref<{ top: number; right: number; openUp: boolean }>({
  top: 0,
  right: 24,
  openUp: false,
})
const eventDirectionFilter = ref<'all' | 'in' | 'out' | 'alerts' | 'business'>('all')
const selectedBotId = ref('')
const activeSubTab = ref<'profile' | 'config' | 'autoreply' | 'send' | 'subscribers' | 'chat_inbox' | 'events' | 'analytics'>('profile')
const botInboxUnreadTotal = ref(0)
const chatInboxAllUnreadTrigger = ref(0)
const chatInboxTargetChatId = ref<number | null>(null)
const chatInboxTargetChatTrigger = ref(0)

// 添加 / 批量导入弹窗
const addModalOpen = ref(false)
const addMode = ref<'single' | 'batch'>('single')
const newBotToken = ref('')
const newBotRemark = ref('')
const newBotTags = ref('')
const newBotPolling = ref(true)
const batchImportText = ref('')
const batchDefaultTags = ref('')
const batchPolling = ref(false)
const creatingBot = ref(false)
const batchImportErrors = ref<{ token_masked: string; error: string }[]>([])

const BOT_TOKEN_RE = /^\d{5,15}:[A-Za-z0-9_-]{20,}$/

/** 批量导入 Bot Token 实时格式预检（识别重复 Token、已在库 Bot ID 及格式错误行） */
const batchBotImportPreview = computed(() => {
  const existingUserIds = new Set(
    bots.value.map((b) => String(b.bot_user_id || '')).filter((s) => s && s !== '0'),
  )
  const seenTokens = new Set<string>()
  let validNew = 0
  let alreadyExists = 0
  let duplicates = 0
  let invalid = 0
  for (const raw of batchImportText.value.split(/\r?\n/)) {
    const line = raw.trim()
    if (!line || line.startsWith('#')) continue
    const token = line.split('|')[0]?.trim() || ''
    if (!BOT_TOKEN_RE.test(token)) {
      invalid += 1
      continue
    }
    if (seenTokens.has(token)) {
      duplicates += 1
      continue
    }
    seenTokens.add(token)
    const uid = token.split(':')[0] || ''
    if (uid && existingUserIds.has(uid)) {
      alreadyExists += 1
      continue
    }
    validNew += 1
  }
  return {
    validNew,
    alreadyExists,
    duplicates,
    invalid,
    totalNonEmpty: validNew + alreadyExists + duplicates + invalid,
  }
})

function cleanBatchBotImportText() {
  const existingUserIds = new Set(
    bots.value.map((b) => String(b.bot_user_id || '')).filter((s) => s && s !== '0'),
  )
  const seenTokens = new Set<string>()
  const kept: string[] = []
  for (const raw of batchImportText.value.split(/\r?\n/)) {
    const line = raw.trim()
    if (!line || line.startsWith('#')) continue
    const token = line.split('|')[0]?.trim() || ''
    if (!BOT_TOKEN_RE.test(token)) continue
    if (seenTokens.has(token)) continue
    seenTokens.add(token)
    const uid = token.split(':')[0] || ''
    if (uid && existingUserIds.has(uid)) continue
    kept.push(line)
  }
  batchImportText.value = kept.join('\n')
  toast(`已清洗去重并保留 ${kept.length} 条全新有效 Bot Token`, 'success')
}

// 当前 Bot 详情操作状态
const busyAction = ref('')
const syncingBotId = ref('')

// Tab 1: 资料与基础信息
const profName = ref('')
const profShortDesc = ref('')
const profDesc = ref('')
const metaRemark = ref('')
const metaTagsText = ref('')
const rotateToken = ref('')
const alertChatIdOverride = ref('')

// Tab 2: 命令菜单 & Webhook
const editCommands = ref<BotCommandItem[]>([])
const webhookUrlInput = ref('')
const webhookSecretInput = ref('')
const webhookMaxConn = ref(40)
const webhookDropPending = ref(false)
// Mini App / WebApp 菜单按钮
const menuBtnKind = ref<'default' | 'commands' | 'web_app'>('default')
const menuBtnText = ref('')
const menuBtnUrl = ref('')
const loadingMenuBtn = ref(false)

// 批量克隆配置弹窗
const cloneModalOpen = ref(false)
const cloneTargetIds = ref<Set<string>>(new Set())
const cloneCopyReplies = ref(true)
const cloneCopyAi = ref(true)
const cloneCopyCommands = ref(true)
const cloningConfig = ref(false)

// Tab 6: 实时消息流 & 内联快速回复 & 待定时撤回队列
const botEvents = ref<BotActivityEvent[]>([])
const pendingBotAutoDeletes = ref<PendingBotAutoDeleteItem[]>([])
const loadingEvents = ref(false)
const autoRefreshEvents = ref(true)
const quickReplyEventId = ref<string | null>(null)
const quickReplyText = ref('')
const sendingQuickReply = ref(false)
const botEventTranslations = ref<Record<string, string>>({})
const translatingBotEventId = ref<string | null>(null)
const editEventMsgId = ref<string | null>(null)
const editEventText = ref('')
const eventMsgActionBusy = ref('')
let eventsTimer: ReturnType<typeof setInterval> | null = null
let isUnmounted = false
let botsLoadSeq = 0
let eventsSeq = 0
let defaultRightsSeq = 0
let menuBtnSeq = 0
let profileLangSeq = 0
let cmdScopeSeq = 0
let botAnalyticsSeq = 0
let starsLedgerSeq = 0
let auditGroupsSeq = 0
let matrixSubSearchSeq = 0
let matrixAnalyticsSeq = 0
const clearingEvents = ref(false)
const removingSubChatId = ref<number | null>(null)

// 全矩阵多 Bot 聚合实时监控弹窗
const globalFeedOpen = ref(false)
const globalEvents = ref<GlobalBotActivityEvent[]>([])
const globalFeedCounts = ref({ inbound: 0, antispam: 0, join_request: 0, force_sub: 0 })
const globalFeedBotsCovered = ref(0)
const globalFeedLoading = ref(false)
const globalFeedKind = ref('all')
const globalFeedSearch = ref('')
const globalFeedAutoRefresh = ref(true)
const globalQuickReplyKey = ref<string | null>(null)
const globalQuickReplyText = ref('')
const globalQuickReplyBusy = ref(false)
let globalFeedSeq = 0

// 本地图片 / 文档附件上传（免图床直传 sendPhoto / sendDocument）
const localPhotoFile = ref<File | null>(null)
const localPhotoInput = ref<HTMLInputElement | null>(null)
const localDocFile = ref<File | null>(null)
const localDocInput = ref<HTMLInputElement | null>(null)
const sendProtectContent = ref(false)
const sendPinAfter = ref(false)
const sendHasSpoiler = ref(false)
const sendMessageEffectId = ref('')
const sendAutoDeleteMins = ref(0)
const sendKeyboardMode = ref<'none' | 'persistent' | 'remove'>('none')
const BOT_MESSAGE_EFFECT_OPTIONS = [
  { value: '', label: '无私聊动效' },
  { value: '5104841245755180586', label: '🔥 火焰动效' },
  { value: '5046509860389126442', label: '🎉 礼花动效' },
  { value: '5159385139981059251', label: '❤️ 爱心动效' },
  { value: '5107584321108051014', label: '👍 点赞动效' },
]
function botMessageEffectShortLabel(id?: string): string {
  const v = (id || '').trim()
  if (v === '5104841245755180586' || v === 'fire') return '🔥动效'
  if (v === '5046509860389126442' || v === 'confetti') return '🎉动效'
  if (v === '5159385139981059251' || v === 'hearts') return '❤️动效'
  if (v === '5107584321108051014' || v === 'thumbs_up') return '👍动效'
  return v ? '✨动效' : ''
}
const SEND_KEYBOARD_MODE_OPTIONS = [
  { value: 'none', label: '键盘保持不变' },
  { value: 'persistent', label: '推送/刷新常驻底部菜单' },
  { value: 'remove', label: '移除用户旧底部键盘' },
]
const matrixProtectContent = ref(false)
const matrixPinAfter = ref(false)
const matrixDedupAcrossBots = ref(true)
const matrixAutoDeleteMins = ref(0)

const BOT_AUTO_DELETE_OPTIONS = [
  { value: 0, label: '不自动撤回' },
  { value: 5, label: '5 分钟后自动撤回' },
  { value: 15, label: '15 分钟后自动撤回' },
  { value: 30, label: '30 分钟后自动撤回' },
  { value: 60, label: '1 小时后自动撤回' },
  { value: 360, label: '6 小时后自动撤回' },
  { value: 1440, label: '24 小时后自动撤回' },
]

// Tab 3: 自动回复规则 + AI 知识库兜底 + 入群申请漏斗 + 群欢迎 + Inline Mode 内联卡片 + 蓝图 JSON + 规则沙盒
const commandScope = ref<BotCommandScope>('default')
const commandLanguageCode = ref('')
const profileLanguageCode = ref('')
const loadingLocalizedProfile = ref(false)
const loadingScopedCommands = ref(false)
const BOT_LANGUAGE_OPTIONS = [
  { value: '', label: '全局默认语言' },
  { value: 'zh', label: '中文 (zh)' },
  { value: 'en', label: 'English (en)' },
  { value: 'ru', label: 'Русский (ru)' },
  { value: 'es', label: 'Español (es)' },
  { value: 'pt', label: 'Português (pt)' },
  { value: 'vi', label: 'Tiếng Việt (vi)' },
  { value: 'id', label: 'Indonesia (id)' },
  { value: 'ja', label: '日本語 (ja)' },
  { value: 'ko', label: '한국어 (ko)' },
  { value: 'ar', label: 'العربية (ar)' },
]
const editRules = ref<BotAutoReplyRule[]>([])
const editInlineArticles = ref<BotInlineArticle[]>([])
const aiFallbackEnabled = ref(false)
const aiPromptInput = ref('')
const kbCategoriesText = ref('')
const autoApproveJoinRequests = ref(false)
const joinRequestWelcomeText = ref('')
const joinRequestWelcomePhotoUrl = ref('')
const joinRequestWelcomeButtons = ref<BotInlineButton[][]>([])
const joinRequestAutoCrm = ref(false)
const groupWelcomeEnabled = ref(false)
const groupWelcomeText = ref('')
const groupWelcomePhotoUrl = ref('')
const groupWelcomeButtons = ref<BotInlineButton[][]>([])
const groupWelcomeAutoDeleteMins = ref(0)
const groupDeleteServiceMessages = ref(false)
const groupAntispamEnabled = ref(false)
const groupAntispamBlockLinks = ref(true)
const groupAntispamWhitelistText = ref('')
const groupAntispamBlockForwards = ref(false)
const groupAntispamKeywordsText = ref('')
const groupAntispamAction = ref<'delete' | 'delete_mute_1h' | 'delete_mute_24h' | 'delete_ban'>('delete')
const groupAntispamWarnText = ref('')
const groupAntispamWarnAutoDeleteMins = ref(0)
const groupAntifloodMaxMsgs = ref(0)
const groupCaptchaEnabled = ref(false)
const groupCaptchaTimeoutMins = ref(5)
const groupCaptchaPrompt = ref('')
const forceSubEnabled = ref(false)
const REACT_EMOJI_OPTIONS = [
  { value: '', label: '不贴反应' },
  { value: '👍', label: '👍 点赞' },
  { value: '🔥', label: '🔥 热门' },
  { value: '❤', label: '❤️ 爱心' },
  { value: '🎉', label: '🎉 庆祝' },
  { value: '👀', label: '👀 关注' },
  { value: '🤝', label: '🤝 合作' },
  { value: '💯', label: '💯 满分' },
  { value: '⚡', label: '⚡ 闪电' },
  { value: '🙏', label: '🙏 感谢' },
]
const forceSubChatId = ref('')
const forceSubInviteUrl = ref('')
const forceSubPrompt = ref('')
const starsFulfillmentText = ref('')
const starsFulfillmentButtons = ref<BotInlineButton[][]>([])
const starsAutoCrm = ref(true)
// 客户私聊实时抄送 / 人工客服转接群配置
const adminForwardMode = ref<'off' | 'unmatched' | 'all'>('off')
const adminForwardChatId = ref('')
const persistentKeyboardText = ref('')
const persistentKeyboardPlaceholder = ref('')
const channelAutoButtonsEnabled = ref(false)
const channelAutoButtons = ref<BotInlineButton[][]>([])
const channelAutoReactEmoji = ref('')
const CHANNEL_REACT_EMOJIS = ['', '🔥', '👍', '❤', '🎉', '💯', '⚡', '👏', '🤩']
const dutyActiveStart = ref('')
const dutyActiveEnd = ref('')
const offHoursReplyText = ref('')
const offHoursCooldownMins = ref(30)
function parseReplyKeyboardText(raw: string): string[][] {
  return raw
    .split(/\r?\n/)
    .map((line) =>
      line
        .split(/[|｜]/)
        .map((s) => s.trim().slice(0, 48))
        .filter(Boolean)
        .slice(0, 4),
    )
    .filter((row) => row.length > 0)
    .slice(0, 6)
}
function formatReplyKeyboardText(rows?: string[][]): string {
  return (rows || [])
    .filter((r) => Array.isArray(r) && r.length > 0)
    .map((r) => r.join(' | '))
    .join('\n')
}
const persistentKeyboardPreviewRows = computed(() =>
  parseReplyKeyboardText(persistentKeyboardText.value),
)
function applyPersistentKeyboardPreset(kind: 'sales' | 'support' | 'clear') {
  if (kind === 'clear') {
    persistentKeyboardText.value = ''
    persistentKeyboardPlaceholder.value = ''
    return
  }
  if (kind === 'sales') {
    persistentKeyboardText.value = '💰 套餐报价 | 📦 查询订单\n🎁 领取福利 | 📞 人工客服'
    persistentKeyboardPlaceholder.value = '点击下方按钮或直接发送问题…'
  } else {
    persistentKeyboardText.value = '📚 常见问题 | 🔗 官方频道\n🎫 人工工单 | ⭐ 会员权益'
    persistentKeyboardPlaceholder.value = '请选择服务项或直接留言…'
  }
}
const ADMIN_FORWARD_MODE_OPTIONS = [
  { value: 'off', label: '关闭人工转接抄送' },
  { value: 'unmatched', label: '仅未命中规则的真实咨询（推荐，过滤 /start 噪音）' },
  { value: 'all', label: '全部私聊来信实时抄送' },
]
const RULE_CHAT_SCOPE_OPTIONS = [
  { value: 'all', label: '全场景 (兜底限私聊)' },
  { value: 'private', label: '仅私聊 DM' },
  { value: 'group', label: '仅群聊/超级群' },
]
const blueprintImportInput = ref<HTMLInputElement | null>(null)
const sandboxMode = ref<'message' | 'callback' | 'inline' | 'antispam'>('message')
const sandboxChatType = ref<'private' | 'group'>('private')
const sandboxText = ref('/start')
const sandboxIsForwarded = ref(false)
const sandboxTesting = ref(false)
const sandboxOutcome = ref<BotRuleTestOutcome | null>(null)
const sandboxInlineResults = ref<BotInlineQueryPreviewItem[] | null>(null)
const sandboxAntispamResult = ref<BotAntispamEvalOutcome | null>(null)

const ANTISPAM_ACTION_OPTIONS = [
  { value: 'delete', label: '仅删除违规消息 (deleteMessage)' },
  { value: 'delete_mute_1h', label: '删帖 + 禁言 1 小时 (restrictChatMember)' },
  { value: 'delete_mute_24h', label: '删帖 + 禁言 24 小时 (restrictChatMember)' },
  { value: 'delete_ban', label: '删帖 + 永久封禁踢出 (banChatMember)' },
]

function parseAntispamKeywords(): string[] {
  return groupAntispamKeywordsText.value
    .split(/[\n,，;；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

function parseAntispamWhitelist(): string[] {
  return groupAntispamWhitelistText.value
    .split(/[\n,，;；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

// Tab 4: 消息推送 / 批量广播 / 原生投票测验
const sendMode = ref<'single' | 'broadcast' | 'album' | 'relay' | 'poll' | 'stars'>('single')
// 多图相册 (sendMediaGroup, 2-10张) 表单状态
const albumDeliverMode = ref<'single' | 'broadcast'>('single')
const albumSourceMode = ref<'local' | 'urls'>('local')
const albumLocalFiles = ref<File[]>([])
const albumPhotoUrlsText = ref('')
// 贴文无痕复制 / 保留来源转发 (copyMessage / forwardMessage) 表单状态
const relayDeliverMode = ref<'single' | 'broadcast'>('single')
const relayPostLink = ref('')
const relayDropAuthor = ref(true)
// 单 Bot 运营数据分析面板状态
const botAnalytics = ref<BotAnalyticsSummary | null>(null)
const loadingBotAnalytics = ref(false)
// 跨 Bot 全矩阵横向对比排行大屏弹窗状态
const matrixAnalyticsOpen = ref(false)
const matrixAnalytics = ref<BotMatrixAnalyticsReport | null>(null)
const loadingMatrixAnalytics = ref(false)
const matrixSortKey = ref<'active' | 'new_7d' | 'retention' | 'received'>('active')
// 群/频道实时管理权限体检缓存 (chat_id -> BotChatRightsSnapshot) & 管理员花名册缓存
const subChatRights = ref<Record<number, BotChatRightsSnapshot>>({})
const subChatAdmins = ref<Record<number, BotChatAdminItem[]>>({})
const expandedAdminsChatId = ref<number | null>(null)
// Tab 6 实时消息流 1 键给来信用户打标签状态
const quickTagEventId = ref<string | null>(null)
const quickTagInput = ref('')
const quickTagBusy = ref(false)
// Tab 5 群组/频道在线修改标题/简介行内编辑器状态
const editingGroupChatId = ref<number | null>(null)
const editGroupTitleText = ref('')
const editGroupDescText = ref('')
const savingGroupGov = ref(false)
// Tab 5 频道 Telegram Stars 包月付费订阅邀请链接状态 (createChatSubscriptionInviteLink)
const subInviteChatId = ref<number | null>(null)
const subInvitePrice = ref(250)
const subInviteName = ref('VIP月卡')
const subInviteBusy = ref(false)
const subInviteLinks = ref<Record<number, { link: string; price: number }>>({})
// Tab 5 泄露邀请链接即时作废状态 (revokeChatInviteLink)
const revokeInviteChatId = ref<number | null>(null)
const revokeInviteUrl = ref('')
const revokeInviteBusy = ref(false)
// Tab 5 论坛超级群话题管理状态 (createForumTopic / close / reopen / delete)
const forumTopicChatId = ref<number | null>(null)
const forumTopicName = ref('')
const forumTopicColor = ref<number>(0x6fb9f0)
const forumTopicManageId = ref('')
const forumTopicBusy = ref(false)
const createdForumTopics = ref<Record<number, { id: number; name: string; target: string }>>({})
const FORUM_TOPIC_COLORS = [
  { value: 0x6fb9f0, hex: '#6FB9F0', label: '天蓝' },
  { value: 0xffd67e, hex: '#FFD67E', label: '暖黄' },
  { value: 0xcb86db, hex: '#CB86DB', label: '紫罗兰' },
  { value: 0x8eee98, hex: '#8EEE98', label: '薄荷绿' },
  { value: 0xff93b2, hex: '#FF93B2', label: '樱花粉' },
  { value: 0xfb6f5f, hex: '#FB6F5F', label: '珊瑚红' },
]

function toggleForumTopicEditor(sub: BotSubscriberRecord) {
  if (forumTopicChatId.value === sub.chat_id) {
    forumTopicChatId.value = null
    return
  }
  forumTopicChatId.value = sub.chat_id
  forumTopicName.value = ''
  const prev = createdForumTopics.value[sub.chat_id]
  forumTopicManageId.value = prev ? String(prev.id) : ''
}

async function submitCreateForumTopic(sub: BotSubscriberRecord) {
  const bot = selectedBot.value
  const name = forumTopicName.value.trim()
  if (!bot || forumTopicBusy.value) return
  if (!name) return toast('请输入要新建的子话题名称（1–128 字）', 'error')
  const reqBotId = bot.id
  forumTopicBusy.value = true
  try {
    const res = await api.performBotChatAction(reqBotId, {
      chat_id: sub.chat_id,
      action: 'create_forum_topic',
      topic_name: name,
      icon_color: forumTopicColor.value,
    })
    if (isUnmounted) return
    const tid = res.result.forum_topic_id || 0
    const target = res.result.forum_target || (tid > 0 ? `${sub.chat_id}#${tid}` : '')
    if (tid > 0 && target) {
      if (selectedBotId.value === reqBotId) {
        createdForumTopics.value = {
          ...createdForumTopics.value,
          [sub.chat_id]: { id: tid, name, target },
        }
        forumTopicManageId.value = String(tid)
        forumTopicName.value = ''
      }
      await copyText(target, `新建话题目标 (${target})`)
    } else {
      toast(res.result.message || '已新建子话题', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '新建子话题失败（需开启论坛模式且 Bot 有管理话题权）', 'error')
  } finally {
    if (!isUnmounted) forumTopicBusy.value = false
  }
}

function clampBotInt(raw: unknown, fallback: number, min: number, max: number): number {
  const n = Number(raw)
  if (!Number.isFinite(n) || raw === '' || raw === null || raw === undefined) return fallback
  return Math.min(max, Math.max(min, Math.floor(n)))
}

function sanitizeBotRulesForSubmit(rules: BotAutoReplyRule[]): BotAutoReplyRule[] {
  return rules.map((r) => ({
    ...r,
    cooldown_secs: clampBotInt(r.cooldown_secs, 0, 0, 86400),
    auto_delete_after_mins: clampBotInt(r.auto_delete_after_mins, 0, 0, 1440),
  }))
}

async function submitManageForumTopic(
  sub: BotSubscriberRecord,
  action: 'close_forum_topic' | 'reopen_forum_topic' | 'delete_forum_topic',
) {
  const bot = selectedBot.value
  const tid = Math.floor(Number(forumTopicManageId.value) || 0)
  if (!bot || forumTopicBusy.value) return
  if (tid <= 0) return toast('请填写大于 0 的子话题 ID（message_thread_id）', 'error')
  const reqBotId = bot.id
  forumTopicBusy.value = true
  try {
    if (action === 'delete_forum_topic') {
      const ok = await askConfirm({
        title: `永久删除子话题 #${tid}？`,
        message: `确定调用 deleteForumTopic 永久删除「${sub.title}」中的子话题 #${tid} 及其全部历史消息？此操作不可恢复！`,
        confirmText: '确认永久删除',
        danger: true,
      })
      if (!ok || isUnmounted) return
    }
    const res = await api.performBotChatAction(reqBotId, {
      chat_id: sub.chat_id,
      action,
      message_thread_id: tid,
    })
    if (isUnmounted) return
    toast(res.result.message || '话题操作成功', 'success')
    if (
      action === 'delete_forum_topic' &&
      selectedBotId.value === reqBotId &&
      createdForumTopics.value[sub.chat_id]?.id === tid
    ) {
      const next = { ...createdForumTopics.value }
      delete next[sub.chat_id]
      createdForumTopics.value = next
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '子话题操作失败', 'error')
  } finally {
    if (!isUnmounted) forumTopicBusy.value = false
  }
}

function jumpToSendForumTarget(target: string) {
  sendMode.value = 'single'
  sendChatTarget.value = target
  activeSubTab.value = 'send'
}
// Tab 2 默认推荐管理员权限 (getMyDefaultAdministratorRights / setMyDefaultAdministratorRights)
const loadingDefaultRights = ref(false)
const savingDefaultRights = ref(false)
const defaultRightsForChannels = ref(false)
const defaultAdminRights = ref<BotDefaultAdminRights>({
  for_channels: false,
  is_anonymous: false,
  can_manage_chat: true,
  can_delete_messages: true,
  can_manage_video_chats: false,
  can_restrict_members: true,
  can_promote_members: false,
  can_change_info: false,
  can_invite_users: true,
  can_post_messages: true,
  can_edit_messages: true,
  can_pin_messages: true,
  can_manage_topics: false,
})
// 离线二维码弹窗（支持私聊深链、Stars 收款直链、Stars 频道订阅链接）
const qrModal = ref<{ title: string; url: string; svg: string } | null>(null)

function openLinkQrModal(title: string, url: string) {
  const clean = url.trim()
  if (!clean) return
  try {
    const svg = renderQrSvg(clean, 4)
    qrModal.value = { title, url: clean, svg }
  } catch (e: any) {
    toast(e?.message || '链接过长，无法生成本地二维码', 'error')
  }
}

function downloadQrSvg() {
  if (!qrModal.value) return
  const blob = new Blob([qrModal.value.svg], { type: 'image/svg+xml;charset=utf-8' })
  const href = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = href
  a.download = `asp-qr-${Date.now()}.svg`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(href), 1000)
  toast('已下载高清 SVG 二维码', 'success')
}

async function loadBotDefaultAdminRights(forChannels = defaultRightsForChannels.value) {
  const bot = selectedBot.value
  if (!bot) return
  const reqBotId = bot.id
  const seq = ++defaultRightsSeq
  defaultRightsForChannels.value = forChannels
  loadingDefaultRights.value = true
  try {
    const res = await api.getBotDefaultAdminRights(reqBotId, forChannels)
    if (
      seq !== defaultRightsSeq ||
      selectedBotId.value !== reqBotId ||
      defaultRightsForChannels.value !== forChannels
    ) {
      return
    }
    defaultAdminRights.value = { ...res.rights, for_channels: forChannels }
  } catch (e: any) {
    if (seq === defaultRightsSeq && selectedBotId.value === reqBotId) {
      toast(e?.message || '读取默认推荐管理权限失败', 'error')
    }
  } finally {
    if (seq === defaultRightsSeq) loadingDefaultRights.value = false
  }
}

function applyDefaultAdminRightsPreset(kind: 'group_guard' | 'channel_ops') {
  if (kind === 'group_guard') {
    defaultRightsForChannels.value = false
    defaultAdminRights.value = {
      for_channels: false,
      is_anonymous: false,
      can_manage_chat: true,
      can_delete_messages: true,
      can_manage_video_chats: false,
      can_restrict_members: true,
      can_promote_members: false,
      can_change_info: false,
      can_invite_users: true,
      can_post_messages: false,
      can_edit_messages: false,
      can_pin_messages: true,
      can_manage_topics: false,
    }
  } else {
    defaultRightsForChannels.value = true
    defaultAdminRights.value = {
      for_channels: true,
      is_anonymous: false,
      can_manage_chat: true,
      can_delete_messages: true,
      can_manage_video_chats: false,
      can_restrict_members: false,
      can_promote_members: false,
      can_change_info: true,
      can_invite_users: true,
      can_post_messages: true,
      can_edit_messages: true,
      can_pin_messages: false,
      can_manage_topics: false,
    }
  }
}

async function saveBotDefaultAdminRights() {
  const bot = selectedBot.value
  if (!bot || savingDefaultRights.value) return
  savingDefaultRights.value = true
  try {
    const res = await api.setBotDefaultAdminRights(bot.id, {
      ...defaultAdminRights.value,
      for_channels: defaultRightsForChannels.value,
    })
    defaultAdminRights.value = { ...res.rights, for_channels: defaultRightsForChannels.value }
    toast(res.message || '已同步推荐默认管理权限至 Telegram', 'success')
  } catch (e: any) {
    toast(e?.message || '同步推荐默认管理权限失败', 'error')
  } finally {
    savingDefaultRights.value = false
  }
}

function toggleRevokeInviteEditor(sub: BotSubscriberRecord) {
  if (revokeInviteChatId.value === sub.chat_id) {
    revokeInviteChatId.value = null
    return
  }
  revokeInviteChatId.value = sub.chat_id
  revokeInviteUrl.value = subInviteLinks.value[sub.chat_id]?.link || ''
}

async function submitRevokeInviteLink(sub: BotSubscriberRecord) {
  const bot = selectedBot.value
  const link = revokeInviteUrl.value.trim()
  if (!bot || revokeInviteBusy.value) return
  if (!link) return toast('请粘贴要作废的 Telegram 邀请链接', 'error')
  const reqBotId = bot.id
  revokeInviteBusy.value = true
  try {
    const res = await api.performBotChatAction(reqBotId, {
      chat_id: sub.chat_id,
      action: 'revoke_invite',
      invite_link: link,
    })
    if (isUnmounted) return
    if (selectedBotId.value === reqBotId) {
      if (subInviteLinks.value[sub.chat_id]?.link === link) {
        const next = { ...subInviteLinks.value }
        delete next[sub.chat_id]
        subInviteLinks.value = next
      }
      revokeInviteUrl.value = ''
      revokeInviteChatId.value = null
    }
    toast(res.result.message || '邀请链接已即时作废', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '作废邀请链接失败', 'error')
  } finally {
    if (!isUnmounted) revokeInviteBusy.value = false
  }
}
// Tab 6 实时消息流 1 键单人沉淀到 CRM
const quickCrmBusyEventId = ref('')
// Telegram Stars (XTR) 收款账单与实时账本状态
const starsDeliverMode = ref<'link' | 'send'>('link')
const starsTitle = ref('')
const starsDescription = ref('')
const starsPayload = ref('vip_30d')
const starsPriceLabel = ref('')
const starsAmount = ref(100)
const starsPhotoUrl = ref('')
const starsGeneratedLink = ref('')
const starsLedger = ref<BotStarsLedgerSummary | null>(null)
const loadingStarsLedger = ref(false)
const refundingStarTxId = ref('')
const sendChatTarget = ref('')
const broadcastScope = ref<'all' | 'private' | 'groups'>('all')
const broadcastCampaignFilter = ref('')
const broadcastTagFilter = ref('')
const broadcastSelectedChatIds = ref<number[]>([])
const selectedSubChatIds = ref<Set<number>>(new Set())
// 订阅者标签分群筛选、批量打标与行内标签/备注编辑状态
const subTagFilter = ref('')
const batchSubTagInput = ref('')
const batchSubTagBusy = ref(false)
const editingSubChatId = ref<number | null>(null)
const editSubTagsText = ref('')
const editSubNoteText = ref('')
const savingSubMeta = ref(false)
// 订阅者批量迁移导入状态
const subImportOpen = ref(false)
const subImportLines = ref('')
const subImportTagsText = ref('')
const subImportCampaign = ref('')
const subImportBusy = ref(false)
const subImportFileInput = ref<HTMLInputElement | null>(null)
const subImportReport = ref<{
  imported: number
  added: number
  updated: number
  skipped: number
  errors: string[]
} | null>(null)
// Webhook 连通与 Secret 验签在线自测结果
const webhookProbeBusy = ref(false)
const webhookProbeResult = ref<BotWebhookProbeResult | null>(null)
const broadcastDelayMs = ref(80)
const sendParseMode = ref<'html' | 'markdown' | 'plain'>('html')
const sendText = ref('')
const sendPhotoUrl = ref('')
const sendButtons = ref<BotInlineButton[][]>([])
const sendDisablePreview = ref(false)
const sendSilent = ref(false)
const broadcastResult = ref<{
  total: number
  sent: number
  failed: number
  blocked_newly: number
  failed_chat_ids?: number[]
  kind?: 'send' | 'poll' | 'album' | 'relay'
  errors: string[]
} | null>(null)

// 原生投票 / 测验表单状态
const pollDeliverMode = ref<'single' | 'broadcast'>('single')
const pollQuestion = ref('')
const pollOptions = ref<string[]>(['', ''])
const pollType = ref<'regular' | 'quiz'>('regular')
const pollIsAnonymous = ref(true)
const pollAllowsMultiple = ref(false)
const pollCorrectOptionIdx = ref(0)
const pollExplanation = ref('')
const pollProtectContent = ref(false)

// 跨 Bot 矩阵协同广播弹窗状态
const matrixModalOpen = ref(false)
const matrixSelectedBotIds = ref<Set<string>>(new Set())
const matrixScope = ref<'all' | 'private' | 'groups'>('all')
const matrixCampaignFilter = ref('')
const matrixTagFilter = ref('')
const matrixParseMode = ref<'html' | 'markdown' | 'plain'>('html')
const matrixPhotoUrl = ref('')
const matrixText = ref('')
const matrixButtons = ref<BotInlineButton[][]>([])
const matrixKeyboardMode = ref<'none' | 'persistent' | 'remove'>('none')
const matrixDelayMs = ref(80)
const matrixMaxPerBot = ref(200)
const matrixDisablePreview = ref(false)
const matrixSilent = ref(false)
const matrixHasSpoiler = ref(false)
const matrixMessageEffectId = ref('')
const matrixSending = ref(false)
const matrixReport = ref<{
  bots_targeted: number
  bots_with_targets: number
  total_targets: number
  sent: number
  failed: number
  blocked_newly: number
  dedup_skipped?: number
  per_bot: MatrixBroadcastBotReport[]
} | null>(null)

// 跨 Bot 全矩阵受众与群组检索弹窗状态
const matrixSubSearchOpen = ref(false)
const matrixSubSearchLoading = ref(false)
const matrixSubSearchQuery = ref('')
const matrixSubSearchType = ref<'all' | 'private' | 'group' | 'channel'>('all')
const matrixSubSearchStatus = ref<'all' | 'active' | 'blocked'>('all')
const matrixSubSearchTag = ref('')
const matrixSubSearchCampaign = ref('')
const matrixSubSearchResult = ref<MatrixBotSubscriberSearchResponse | null>(null)

async function openMatrixSubSearchModal() {
  matrixSubSearchOpen.value = true
  await runMatrixSubSearch()
}

async function runMatrixSubSearch() {
  const seq = ++matrixSubSearchSeq
  matrixSubSearchLoading.value = true
  try {
    const res = await api.searchMatrixBotSubscribers({
      q: matrixSubSearchQuery.value.trim() || undefined,
      chat_type: matrixSubSearchType.value,
      status: matrixSubSearchStatus.value,
      tag: matrixSubSearchTag.value.trim() || undefined,
      campaign: matrixSubSearchCampaign.value.trim() || undefined,
      limit: 300,
    })
    if (seq !== matrixSubSearchSeq) return
    matrixSubSearchResult.value = res
  } catch (e: any) {
    if (seq === matrixSubSearchSeq) {
      toast(e?.message || '全矩阵受众检索失败', 'error')
    }
  } finally {
    if (seq === matrixSubSearchSeq) matrixSubSearchLoading.value = false
  }
}

function exportMatrixSubSearchCsv() {
  const rows = matrixSubSearchResult.value?.items || []
  if (rows.length === 0) return toast('当前检索暂无命中结果可导出', 'info')
  const lines = [
    [
      'bot_name',
      'bot_username',
      'chat_id',
      'chat_type',
      'title',
      'username',
      'start_param',
      'tags',
      'note',
      'blocked',
      'first_seen_at',
      'last_seen_at',
    ].join(','),
    ...rows.map((r) =>
      [
        r.bot_name,
        r.bot_username ? `@${r.bot_username}` : '',
        r.chat_id,
        r.chat_type,
        r.title,
        r.username ? `@${r.username}` : '',
        r.start_param || '',
        (r.tags || []).join('|'),
        r.note || '',
        r.blocked ? 'yes' : 'no',
        r.first_seen_at,
        r.last_seen_at,
      ]
        .map(csvSafeCell)
        .join(','),
    ),
  ]
  downloadCsvFile(`tg-bot-matrix-audience-${rows.length}.csv`, lines)
  toast(`已导出 ${rows.length} 条跨 Bot 受众检索结果 CSV`, 'success')
}

function jumpFromMatrixSubHit(hit: MatrixBotSubscriberHit, mode: 'send' | 'subscribers') {
  selectedBotId.value = hit.bot_id
  matrixSubSearchOpen.value = false
  if (mode === 'send') {
    activeSubTab.value = 'send'
    sendMode.value = 'single'
    sendChatTarget.value = String(hit.chat_id)
  } else {
    activeSubTab.value = 'subscribers'
    subscriberSearch.value = String(hit.chat_id)
    void loadSubscribers(hit.bot_id)
  }
}

// 群组/频道实时人数缓存（chat_id -> member_count）
const subMemberCounts = ref<Record<number, number>>({})
const auditingBotGroups = ref(false)
const activeGroupSubsCount = computed(
  () => subscribers.value.filter((s) => s.chat_type !== 'private' && !s.blocked && s.chat_id < 0).length,
)

async function runAuditAllBotGroups() {
  const bot = selectedBot.value
  if (!bot || auditingBotGroups.value || activeGroupSubsCount.value === 0) return
  const reqBotId = bot.id
  const seq = ++auditGroupsSeq
  auditingBotGroups.value = true
  try {
    const res = await api.auditBotGroups(reqBotId)
    if (seq !== auditGroupsSeq || selectedBotId.value !== reqBotId) return
    const nextCounts = { ...subMemberCounts.value }
    const nextRights = { ...subChatRights.value }
    for (const item of res.items || []) {
      if (typeof item.member_count === 'number') {
        nextCounts[item.chat_id] = item.member_count
      }
      if (item.rights) {
        nextRights[item.chat_id] = item.rights
      }
    }
    subMemberCounts.value = nextCounts
    subChatRights.value = nextRights
    toast(
      `全群体检完成（${res.total} 群）：管理正常 ${res.admin_ok} · 非管理 ${res.non_admin}${res.removed_newly > 0 ? ` · 新标移出 ${res.removed_newly}` : ''} · 覆盖 ${res.total_members.toLocaleString()} 人`,
      res.removed_newly > 0 || res.non_admin > 0 ? 'info' : 'success',
    )
    await loadSubscribers(reqBotId)
  } catch (e: any) {
    if (seq === auditGroupsSeq && selectedBotId.value === reqBotId) {
      toast(e?.message || '全群批量体检失败', 'error')
    }
  } finally {
    if (seq === auditGroupsSeq) auditingBotGroups.value = false
  }
}
const chatActionBusyKey = ref('')
const syncingCrm = ref(false)

// 单 Bot Tab 4 一键存为定时广播计划（单次/每日）
const singleSchedOpen = ref(false)
const singleSchedName = ref('')
const singleSchedKind = ref<'daily' | 'once'>('daily')
const singleSchedDailyTime = ref('10:00')
const singleSchedRunAt = ref('')
const singleSchedSaving = ref(false)

// 将协同广播存为定时计划（单次/每日自动执行）
const matrixSaveAsSchedule = ref(false)
const matrixSchedName = ref('')
const matrixSchedKind = ref<'daily' | 'once'>('daily')
const matrixSchedDailyTime = ref('09:30')
const matrixSchedRunAt = ref('')
const matrixSavingSched = ref(false)

// Tab 5: 订阅者与关联群组 + Deep-Link 渠道归因统计
const subscribers = ref<BotSubscriberRecord[]>([])
const campaigns = ref<BotCampaignStat[]>([])
const campaignFilter = ref('')
const loadingSubscribers = ref(false)
const subscriberSearch = ref('')
const subscriberFilter = ref<'all' | 'private' | 'groups' | 'blocked'>('all')
const addSubChatInput = ref('')
const addingSub = ref(false)
let subLoadSeq = 0

// Deep-Link 推广链接与一键拉管直链生成器
const deepLinkCampaign = ref('kol_channel')

// 多 Bot 列表多选批量治理（批量打标 / 批量移除标签 / 批量删除）
const checkedBotIds = ref<Set<string>>(new Set())
const batchTagInput = ref('')
const batchGovBusy = ref(false)
const batchWebhookOpen = ref(false)
const batchWebhookMode = ref<'self_hosted' | 'delete'>('self_hosted')
const batchWebhookBaseUrl = ref('')
const batchWebhookMaxConn = ref(40)
const batchWebhookDropPending = ref(false)
const batchWebhookBusy = ref(false)
const batchWebhookResults = ref<
  { bot_id: string; bot_label: string; ok: boolean; webhook_url: string; message: string }[]
>([])
const handledJoinReqEvents = ref<Record<string, 'approved' | 'declined'>>({})
const joinReqActionBusyId = ref<string | null>(null)

function toggleCheckBot(id: string) {
  const next = new Set(checkedBotIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  checkedBotIds.value = next
}

function toggleCheckAllFilteredBots() {
  const visible = filteredBots.value.map((b) => b.id)
  const allChecked = visible.length > 0 && visible.every((id) => checkedBotIds.value.has(id))
  if (allChecked) {
    checkedBotIds.value = new Set()
  } else {
    checkedBotIds.value = new Set(visible)
  }
}

async function runBatchBotTags(mode: 'add' | 'remove') {
  const ids = Array.from(checkedBotIds.value)
  const tags = parseTagsCsv(batchTagInput.value)
  if (ids.length === 0 || batchGovBusy.value) return
  if (tags.length === 0) return toast('请输入要批量操作的标签（逗号分隔）', 'error')
  batchGovBusy.value = true
  try {
    const res = await api.batchUpdateBotTags({ bot_ids: ids, mode, tags })
    toast(
      `已对 ${res.updated} 个 Bot ${mode === 'add' ? '追加' : '移除'}标签 #${tags.join(' #')}`,
      'success',
    )
    batchTagInput.value = ''
    await loadBots(true)
  } catch (e: any) {
    toast(e?.message || '批量修改 Bot 标签失败', 'error')
  } finally {
    batchGovBusy.value = false
  }
}

function openBatchWebhookModal() {
  if (checkedBotIds.value.size === 0) return
  if (!batchWebhookBaseUrl.value.trim()) {
    const origin = typeof window !== 'undefined' ? window.location.origin : ''
    batchWebhookBaseUrl.value = origin.startsWith('https://') ? origin : 'https://'
  }
  batchWebhookResults.value = []
  batchWebhookOpen.value = true
}

async function submitBatchBotWebhook() {
  const ids = Array.from(checkedBotIds.value)
  if (ids.length === 0 || batchWebhookBusy.value) return
  const mode = batchWebhookMode.value
  const baseUrl = batchWebhookBaseUrl.value.trim()
  if (mode === 'self_hosted') {
    if (!baseUrl.toLowerCase().startsWith('https://') || baseUrl.length <= 8) {
      return toast('请填写有效的公网 https:// 面板域名', 'error')
    }
  }
  const maxConn = clampBotInt(batchWebhookMaxConn.value, 40, 1, 100)
  const dropPending = batchWebhookDropPending.value
  batchWebhookBusy.value = true
  try {
    const ok = await askConfirm({
      title:
        mode === 'self_hosted'
          ? `批量切换 ${ids.length} 个 Bot 为自托管 Webhook`
          : `批量清除 ${ids.length} 个 Bot 的 Webhook`,
      message:
        mode === 'self_hosted'
          ? `将为选中的 ${ids.length} 个 Bot 各自生成独立 48 位随机 Secret Token、调用 Telegram setWebhook 并自动停止本地长轮询。确认继续？`
          : `将对选中的 ${ids.length} 个 Bot 调用 Telegram deleteWebhook 清空当前 Webhook 绑定。确认继续？`,
      confirmText: '确认批量执行',
      danger: mode === 'delete',
    })
    if (!ok) return
    const res = await api.batchConfigureBotWebhook({
      bot_ids: ids,
      mode,
      base_url: mode === 'self_hosted' ? baseUrl : undefined,
      max_connections: mode === 'self_hosted' ? maxConn : undefined,
      drop_pending_updates: dropPending,
    })
    batchWebhookResults.value = res.results || []
    toast(
      `批量 Webhook 完成：成功 ${res.succeeded} / 失败 ${res.failed}`,
      res.failed === 0 ? 'success' : 'info',
    )
    await loadBots(true)
  } catch (e: any) {
    toast(e?.message || '批量配置 Bot Webhook 失败', 'error')
  } finally {
    batchWebhookBusy.value = false
  }
}

async function runJoinRequestDecision(
  botId: string,
  ev: { id: string; group_chat_id?: number; sender_user_id?: number; sender_name?: string },
  decision: 'approve_join_request' | 'decline_join_request',
) {
  const gcid = ev.group_chat_id || 0
  const uid = ev.sender_user_id || 0
  if (gcid >= 0 || uid <= 0 || joinReqActionBusyId.value) return
  joinReqActionBusyId.value = ev.id
  try {
    const res = await api.performBotChatAction(botId, {
      chat_id: gcid,
      action: decision,
      user_id: uid,
    })
    handledJoinReqEvents.value = {
      ...handledJoinReqEvents.value,
      [ev.id]: decision === 'approve_join_request' ? 'approved' : 'declined',
    }
    toast(res.result?.message || (decision === 'approve_join_request' ? '已批准入群申请' : '已拒绝入群申请'), 'success')
  } catch (e: any) {
    toast(e?.message || '处理入群申请失败', 'error')
  } finally {
    joinReqActionBusyId.value = null
  }
}

async function runBatchDeleteBots() {
  const ids = Array.from(checkedBotIds.value)
  if (ids.length === 0 || batchGovBusy.value) return
  batchGovBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${ids.length} 个托管 Bot`,
      message: `确定停止并删除选中的 ${ids.length} 个托管 Bot 及其订阅者列表？（不会注销 Telegram 端 Bot 本身）`,
      confirmText: `确认删除 ${ids.length} 个 Bot`,
      danger: true,
    })
    if (!ok) return
    const res = await api.batchDeleteBots(ids)
    checkedBotIds.value = new Set()
    const notes: string[] = []
    if ((res.cleaned_relay_presets || 0) > 0) notes.push(`解绑 ${res.cleaned_relay_presets} 条搬运预设`)
    if ((res.paused_schedules || 0) > 0) notes.push(`自动暂停 ${res.paused_schedules} 条无目标计划`)
    else if ((res.updated_schedules || 0) > 0) notes.push(`更新 ${res.updated_schedules} 条 Bot 计划`)
    toast(
      `已批量删除 ${res.deleted} 个托管 Bot${notes.length > 0 ? `（${notes.join('，')}）` : ''}`,
      'success',
    )
    if ((res.updated_schedules || 0) > 0) void refreshSchedules()
    await loadBots(false)
  } catch (e: any) {
    toast(e?.message || '批量删除 Bot 失败', 'error')
  } finally {
    batchGovBusy.value = false
  }
}

const cleanDeepLinkPayload = computed(() =>
  deepLinkCampaign.value
    .trim()
    .replace(/[^A-Za-z0-9_-]/g, '')
    .slice(0, 64),
)

const generatedDeepLinks = computed(() => {
  const un = selectedBot.value?.username?.trim()
  if (!un) return null
  const p = cleanDeepLinkPayload.value || 'promo'
  return {
    dm: `https://t.me/${un}?start=${p}`,
    groupAdmin: `https://t.me/${un}?startgroup=${p}&admin=post_messages+edit_messages+delete_messages+invite_users+pin_messages`,
    channelAdmin: `https://t.me/${un}?startchannel=true&admin=post_messages+edit_messages+delete_messages+invite_users`,
  }
})

const selectedBot = computed(() => bots.value.find((b) => b.id === selectedBotId.value) || null)

const allBotTags = computed(() => {
  const set = new Set<string>()
  for (const b of bots.value) {
    for (const t of b.tags || []) {
      if (t.trim()) set.add(t.trim())
    }
  }
  return Array.from(set).sort()
})

const filteredBots = computed(() => {
  const q = searchQuery.value.trim().toLowerCase()
  const tag = filterTag.value.trim().toLowerCase()
  return bots.value.filter((b) => {
    if (botStatusFilter.value === 'polling' && !b.polling_running) return false
    if (botStatusFilter.value === 'webhook' && !b.webhook_url) return false
    if (botStatusFilter.value === 'error' && b.status === '正常' && !b.last_error) return false
    if (tag && !(b.tags || []).some((t) => t.toLowerCase() === tag)) return false
    if (!q) return true
    return (
      b.name.toLowerCase().includes(q) ||
      b.username.toLowerCase().includes(q) ||
      b.remark.toLowerCase().includes(q) ||
      String(b.bot_user_id).includes(q) ||
      (b.tags || []).some((t) => t.toLowerCase().includes(q))
    )
  })
})

const botWebhookCount = computed(() => bots.value.filter((b) => Boolean(b.webhook_url)).length)
const botErrorCount = computed(
  () => bots.value.filter((b) => b.status !== '正常' || Boolean(b.last_error)).length,
)

function botStatusBadgeClass(status: string): string {
  if (status === '正常') return 'badge-green'
  if (status === '连接异常') return 'badge-amber'
  if (status === '待检测') return 'badge-gray'
  return 'badge-red'
}

const activeAutoReplyRulesCount = computed(() => editRules.value.filter((r) => r.enabled).length)
const aiHandoffActive = computed(
  () =>
    aiFallbackEnabled.value ||
    adminForwardMode.value !== 'off' ||
    Boolean(dutyActiveStart.value.trim() && dutyActiveEnd.value.trim() && offHoursReplyText.value.trim()),
)
const groupGuardActive = computed(
  () =>
    groupAntispamEnabled.value ||
    autoApproveJoinRequests.value ||
    groupWelcomeEnabled.value ||
    groupCaptchaEnabled.value ||
    channelAutoButtonsEnabled.value ||
    Boolean(channelAutoReactEmoji.value),
)
const growthMonetizeActive = computed(
  () =>
    forceSubEnabled.value ||
    Boolean(starsFulfillmentText.value.trim()) ||
    editInlineArticles.value.some((a) => a.enabled),
)

const filteredBotEvents = computed(() => {
  if (eventDirectionFilter.value === 'all') return botEvents.value
  if (eventDirectionFilter.value === 'in') {
    return botEvents.value.filter((ev) => ev.direction === 'in')
  }
  if (eventDirectionFilter.value === 'out') {
    return botEvents.value.filter((ev) => ev.direction === 'out')
  }
  if (eventDirectionFilter.value === 'business') {
    return botEvents.value.filter(
      (ev) =>
        ev.kind === 'business' ||
        ev.kind === 'business_owner' ||
        Boolean(ev.business_connection_id),
    )
  }
  return botEvents.value.filter((ev) =>
    ['antispam', 'force_sub', 'join_request', 'captcha', 'payment'].includes(ev.kind),
  )
})

function formatBotEventKindLabel(
  ev: Pick<BotActivityEvent, 'direction' | 'kind' | 'business_connection_id'>,
): string {
  if (ev.direction === 'out') {
    switch (ev.kind) {
      case 'antispam':
        return '防广告拦截'
      case 'force_sub':
        return '强关门禁'
      case 'ai_reply':
        return 'AI 回复'
      case 'manual':
        return '手动推送'
      case 'relay':
        return '频道搬运'
      case 'payment':
        return 'Stars 发货'
      case 'admin_reply':
        return '客服代回'
      case 'captcha':
        return '入群验证'
      case 'off_hours':
        return '离岗值守'
      case 'business_owner':
        return '号主手回'
      default:
        return '规则回复'
    }
  }
  switch (ev.kind) {
    case 'callback':
      return '按钮回调'
    case 'join_request':
      return '入群申请'
    case 'inline_query':
      return '内联查询'
    case 'force_sub':
      return '强关验证'
    case 'payment':
      return 'Stars 收款'
    case 'captcha':
      return '验证通过'
    case 'channel_post':
      return '频道新帖'
    case 'member':
      return '成员变更'
    case 'business':
      return '商业接入'
    default:
      return ev.business_connection_id ? '商业私聊' : '用户来信'
  }
}

function toggleRuleAdvanced(ruleId: string) {
  const next = new Set(expandedRuleIds.value)
  if (next.has(ruleId)) next.delete(ruleId)
  else next.add(ruleId)
  expandedRuleIds.value = next
}

function ruleAdvancedBadges(rule: BotAutoReplyRule): string[] {
  const tags: string[] = []
  if (rule.photo_url?.trim()) tags.push('配图')
  if (rule.auto_tag?.trim()) tags.push(`#${rule.auto_tag.trim()}`)
  if (rule.react_emoji?.trim()) tags.push(rule.react_emoji.trim())
  if (rule.chat_scope === 'private') tags.push('仅私聊')
  else if (rule.chat_scope === 'group') tags.push('仅群聊')
  if ((rule.cooldown_secs || 0) > 0) tags.push(`冷却 ${rule.cooldown_secs}s`)
  if (rule.reply_to_trigger) tags.push('引用触发')
  if ((rule.auto_delete_after_mins || 0) > 0) tags.push(`自毁 ${rule.auto_delete_after_mins}m`)
  if (rule.match_type === 'callback' && rule.edit_in_place) tags.push('原位菜单')
  if (rule.match_type === 'callback' && rule.callback_toast?.trim()) tags.push('Toast')
  if (rule.message_effect_id?.trim()) tags.push(botMessageEffectShortLabel(rule.message_effect_id))
  if (rule.reply_keyboard && rule.reply_keyboard.length > 0) {
    tags.push(`子键盘 ${rule.reply_keyboard.length}行`)
  }
  return tags
}

function toggleSubGovMenu(chatId: number, ev: MouseEvent) {
  if (openSubGovMenuChatId.value === chatId) {
    openSubGovMenuChatId.value = null
    return
  }
  const el = ev.currentTarget as HTMLElement | null
  if (el) {
    const rect = el.getBoundingClientRect()
    const spaceBelow = window.innerHeight - rect.bottom
    const openUp = spaceBelow < 360 && rect.top > 360
    subGovMenuPos.value = {
      top: openUp ? rect.top - 6 : rect.bottom + 6,
      right: Math.max(12, window.innerWidth - rect.right),
      openUp,
    }
  }
  openSubGovMenuChatId.value = chatId
}

function toggleSidebarBatchMode() {
  sidebarBatchMode.value = !sidebarBatchMode.value
  if (!sidebarBatchMode.value) {
    checkedBotIds.value = new Set()
  }
}

function selectConfigSection(sec: 'webhook' | 'commands' | 'menu' | 'rights') {
  configSection.value = sec
  if (sec === 'menu') {
    void loadBotMenuButton()
  } else if (sec === 'rights') {
    void loadBotDefaultAdminRights(defaultRightsForChannels.value)
  }
}

const subscriberAllTags = computed(() => {
  const counts = new Map<string, { tag: string; total: number; active: number }>()
  for (const s of subscribers.value) {
    for (const raw of s.tags || []) {
      const t = raw.trim()
      if (!t) continue
      const key = t.toLowerCase()
      const cur = counts.get(key) || { tag: t, total: 0, active: 0 }
      cur.total += 1
      if (!s.blocked) cur.active += 1
      counts.set(key, cur)
    }
  }
  return Array.from(counts.values()).sort((a, b) => b.active - a.active || a.tag.localeCompare(b.tag))
})

const filteredSubscribers = computed(() => {
  const q = subscriberSearch.value.trim().toLowerCase()
  const cf = campaignFilter.value.trim().toLowerCase()
  const tf = subTagFilter.value.trim().toLowerCase()
  return subscribers.value.filter((s) => {
    if (subscriberFilter.value === 'private' && s.chat_type !== 'private') return false
    if (subscriberFilter.value === 'groups' && s.chat_type === 'private') return false
    if (subscriberFilter.value === 'blocked' && !s.blocked) return false
    if (cf && (s.start_param || '').trim().toLowerCase() !== cf) return false
    if (tf && !(s.tags || []).some((t) => t.trim().toLowerCase() === tf)) return false
    if (!q) return true
    return (
      s.title.toLowerCase().includes(q) ||
      s.username.toLowerCase().includes(q) ||
      String(s.chat_id).includes(q) ||
      s.last_text.toLowerCase().includes(q) ||
      (s.start_param || '').toLowerCase().includes(q) ||
      (s.note || '').toLowerCase().includes(q) ||
      (s.tags || []).some((t) => t.toLowerCase().includes(q))
    )
  })
})

const subscriberQuickPickOptions = computed(() => {
  const opts: { value: string; label: string }[] = [{ value: '', label: '从已收录订阅者/群组快速选择…' }]
  for (const s of subscribers.value) {
    if (s.blocked) continue
    const kind = s.chat_type === 'private' ? '私聊' : s.chat_type === 'channel' ? '频道' : '群组'
    opts.push({
      value: String(s.chat_id),
      label: `[${kind}] ${s.title}${s.username ? ` (@${s.username})` : ''} · ${s.chat_id}`,
    })
  }
  return opts
})

const MATCH_TYPE_OPTIONS: { value: BotAutoReplyMatchType; label: string }[] = [
  { value: 'command', label: '斜杠命令 (如 /start)' },
  { value: 'callback', label: '内联按钮回调 (callback_data)' },
  { value: 'contains', label: '包含关键词 (| 分隔)' },
  { value: 'exact', label: '完全精确匹配' },
  { value: 'regex', label: '正则表达式' },
  { value: 'fallback', label: '未命中兜底回复' },
]

const PARSE_MODE_OPTIONS = [
  { value: 'html', label: 'HTML 富文本（推荐）' },
  { value: 'markdown', label: 'Markdown' },
  { value: 'plain', label: '纯文本' },
]

function parseTagsCsv(raw: string): string[] {
  return Array.from(
    new Set(
      raw
        .split(/[,，;\s]+/)
        .map((s) => s.trim().replace(/^#+/, '').trim())
        .filter(Boolean),
    ),
  )
}

function hydrateEditorFromBot(bot: ManagedBotView | null) {
  broadcastResult.value = null
  rotateToken.value = ''
  if (!bot) {
    profName.value = ''
    profShortDesc.value = ''
    profDesc.value = ''
    metaRemark.value = ''
    metaTagsText.value = ''
    editCommands.value = []
    commandScope.value = 'default'
    commandLanguageCode.value = ''
    profileLanguageCode.value = ''
    webhookUrlInput.value = ''
    webhookSecretInput.value = ''
    editRules.value = []
    botRuleSearch.value = ''
    botRuleFilter.value = 'all'
    editInlineArticles.value = []
    aiFallbackEnabled.value = false
    aiPromptInput.value = ''
    kbCategoriesText.value = ''
    autoApproveJoinRequests.value = false
    joinRequestWelcomeText.value = ''
    joinRequestWelcomePhotoUrl.value = ''
    joinRequestWelcomeButtons.value = []
    joinRequestAutoCrm.value = false
    groupWelcomeEnabled.value = false
    groupWelcomeText.value = ''
    groupWelcomePhotoUrl.value = ''
    groupWelcomeButtons.value = []
    groupWelcomeAutoDeleteMins.value = 0
    groupDeleteServiceMessages.value = false
    groupAntispamEnabled.value = false
    groupAntispamBlockLinks.value = true
    groupAntispamWhitelistText.value = ''
    groupAntispamBlockForwards.value = false
    groupAntispamKeywordsText.value = ''
    groupAntispamAction.value = 'delete'
    groupAntispamWarnText.value = ''
    groupAntispamWarnAutoDeleteMins.value = 0
    groupAntifloodMaxMsgs.value = 0
    groupCaptchaEnabled.value = false
    groupCaptchaTimeoutMins.value = 5
    groupCaptchaPrompt.value = ''
    forceSubEnabled.value = false
    forceSubChatId.value = ''
    forceSubInviteUrl.value = ''
    forceSubPrompt.value = ''
    starsFulfillmentText.value = ''
    starsFulfillmentButtons.value = []
    starsAutoCrm.value = true
    adminForwardMode.value = 'off'
    adminForwardChatId.value = ''
    persistentKeyboardText.value = ''
    persistentKeyboardPlaceholder.value = ''
    channelAutoButtonsEnabled.value = false
    channelAutoButtons.value = []
    channelAutoReactEmoji.value = ''
    dutyActiveStart.value = ''
    dutyActiveEnd.value = ''
    offHoursReplyText.value = ''
    offHoursCooldownMins.value = 30
    starsGeneratedLink.value = ''
    starsLedger.value = null
    sandboxOutcome.value = null
    sandboxInlineResults.value = null
    sandboxAntispamResult.value = null
    subscribers.value = []
    return
  }
  profName.value = bot.name || ''
  profShortDesc.value = bot.short_description || ''
  profDesc.value = bot.description || ''
  metaRemark.value = bot.remark || ''
  metaTagsText.value = (bot.tags || []).join(', ')
  commandScope.value = 'default'
  commandLanguageCode.value = ''
  profileLanguageCode.value = ''
  editCommands.value = (bot.commands || []).map((c) => ({ ...c }))
  webhookUrlInput.value = bot.webhook_url || ''
  webhookSecretInput.value = ''
  webhookProbeResult.value = null
  botRuleSearch.value = ''
  botRuleFilter.value = 'all'
  editRules.value = (bot.auto_replies || []).map((r) => ({
    ...r,
    photo_url: r.photo_url || '',
    auto_tag: r.auto_tag || '',
    react_emoji: r.react_emoji || '',
    inline_buttons: (r.inline_buttons || []).map((row) => row.map((btn) => ({ ...btn }))),
    reply_keyboard: (r.reply_keyboard || []).map((row) => [...row]),
    chat_scope: (['all', 'private', 'group'].includes(r.chat_scope || '') ? r.chat_scope : 'all') as 'all' | 'private' | 'group',
    cooldown_secs: Math.max(0, Math.min(86400, Number(r.cooldown_secs || 0))),
    reply_to_trigger: Boolean(r.reply_to_trigger),
    auto_delete_after_mins: Math.max(0, Math.min(60, Number(r.auto_delete_after_mins || 0))),
    edit_in_place: Boolean(r.edit_in_place),
    callback_toast: r.callback_toast || '',
    message_effect_id: r.message_effect_id || '',
  }))
  editInlineArticles.value = (bot.inline_articles || []).map((a) => ({
    ...a,
    inline_buttons: (a.inline_buttons || []).map((row) => row.map((btn) => ({ ...btn }))),
  }))
  aiFallbackEnabled.value = Boolean(bot.ai_fallback_enabled)
  aiPromptInput.value = bot.ai_prompt || ''
  kbCategoriesText.value = (bot.kb_categories || []).join(', ')
  autoApproveJoinRequests.value = Boolean(bot.auto_approve_join_requests)
  joinRequestWelcomeText.value = bot.join_request_welcome_text || ''
  joinRequestWelcomePhotoUrl.value = bot.join_request_welcome_photo_url || ''
  joinRequestWelcomeButtons.value = (bot.join_request_welcome_buttons || []).map((row) =>
    row.map((btn) => ({ ...btn })),
  )
  joinRequestAutoCrm.value = Boolean(bot.join_request_auto_crm)
  groupWelcomeEnabled.value = Boolean(bot.group_welcome_enabled)
  groupWelcomeText.value = bot.group_welcome_text || ''
  groupWelcomePhotoUrl.value = bot.group_welcome_photo_url || ''
  groupWelcomeButtons.value = (bot.group_welcome_buttons || []).map((row) =>
    row.map((btn) => ({ ...btn })),
  )
  groupWelcomeAutoDeleteMins.value = Math.min(60, Math.max(0, Number(bot.group_welcome_auto_delete_mins || 0)))
  groupDeleteServiceMessages.value = Boolean(bot.group_delete_service_messages)
  groupAntispamEnabled.value = Boolean(bot.group_antispam_enabled)
  groupAntispamBlockLinks.value = Boolean(bot.group_antispam_block_links)
  groupAntispamWhitelistText.value = (bot.group_antispam_whitelist_domains || []).join('\n')
  groupAntispamBlockForwards.value = Boolean(bot.group_antispam_block_forwards)
  groupAntispamKeywordsText.value = (bot.group_antispam_keywords || []).join('\n')
  groupAntispamAction.value = (
    ['delete', 'delete_mute_1h', 'delete_mute_24h', 'delete_ban'].includes(bot.group_antispam_action)
      ? bot.group_antispam_action
      : 'delete'
  ) as 'delete' | 'delete_mute_1h' | 'delete_mute_24h' | 'delete_ban'
  groupAntispamWarnText.value = bot.group_antispam_warn_text || ''
  groupAntispamWarnAutoDeleteMins.value = Math.min(60, Math.max(0, Number(bot.group_antispam_warn_auto_delete_mins || 0)))
  groupAntifloodMaxMsgs.value = Math.min(30, Math.max(0, Number(bot.group_antiflood_max_msgs || 0)))
  groupCaptchaEnabled.value = Boolean(bot.group_captcha_enabled)
  groupCaptchaTimeoutMins.value = Math.min(15, Math.max(1, Number(bot.group_captcha_timeout_mins || 5)))
  groupCaptchaPrompt.value = bot.group_captcha_prompt || ''
  forceSubEnabled.value = Boolean(bot.force_sub_enabled)
  forceSubChatId.value = bot.force_sub_chat_id || ''
  forceSubInviteUrl.value = bot.force_sub_invite_url || ''
  forceSubPrompt.value = bot.force_sub_prompt || ''
  starsFulfillmentText.value = bot.stars_fulfillment_text || ''
  starsFulfillmentButtons.value = (bot.stars_fulfillment_buttons || []).map((row) =>
    row.map((btn) => ({ ...btn })),
  )
  starsAutoCrm.value = Boolean(bot.stars_auto_crm)
  adminForwardMode.value = (
    ['off', 'unmatched', 'all'].includes(bot.admin_forward_mode || '')
      ? bot.admin_forward_mode
      : 'off'
  ) as 'off' | 'unmatched' | 'all'
  adminForwardChatId.value = bot.admin_forward_chat_id || ''
  persistentKeyboardText.value = formatReplyKeyboardText(bot.persistent_keyboard)
  persistentKeyboardPlaceholder.value = bot.persistent_keyboard_placeholder || ''
  channelAutoButtonsEnabled.value = Boolean(bot.channel_auto_buttons_enabled)
  channelAutoButtons.value = (bot.channel_auto_buttons || []).map((row) =>
    row.map((b) => ({
      text: b.text || '',
      url: b.url || '',
      callback_data: b.callback_data || '',
      web_app_url: b.web_app_url || '',
      copy_text: b.copy_text || '',
    })),
  )
  channelAutoReactEmoji.value = bot.channel_auto_react_emoji || ''
  dutyActiveStart.value = bot.duty_active_start || ''
  dutyActiveEnd.value = bot.duty_active_end || ''
  offHoursReplyText.value = bot.off_hours_reply_text || ''
  offHoursCooldownMins.value = Math.min(1440, Math.max(0, Number(bot.off_hours_cooldown_mins ?? 30)))
  showPersistentKeyboardEditor.value = Boolean(persistentKeyboardText.value.trim())
  expandedRuleIds.value = new Set()
  openSubGovMenuChatId.value = null
  showBlueprintMenu.value = false
  showSubToolsMenu.value = false
  starsGeneratedLink.value = ''
  starsLedger.value = null
  botAnalytics.value = null
  sandboxOutcome.value = null
  sandboxInlineResults.value = null
  sandboxAntispamResult.value = null
}

function replaceBotInList(updated: ManagedBotView) {
  const idx = bots.value.findIndex((b) => b.id === updated.id)
  if (idx >= 0) {
    bots.value[idx] = updated
  } else {
    bots.value.unshift(updated)
  }
  recomputeSummary()
  store.managedBots = [...bots.value]
}

function recomputeSummary() {
  summary.value = {
    total: bots.value.length,
    online: bots.value.filter((b) => b.status === '正常').length,
    polling: bots.value.filter((b) => b.polling_running).length,
    total_subscribers: bots.value.reduce((acc, b) => acc + (b.subscriber_count || 0), 0),
  }
}

async function loadBots(preserveSelection = true, rehydrateEditor = true) {
  const seq = ++botsLoadSeq
  loading.value = true
  try {
    const res = await api.listBots()
    if (seq !== botsLoadSeq) return
    bots.value = res.bots || []
    store.managedBots = [...bots.value]
    summary.value = res.summary || {
      total: bots.value.length,
      online: bots.value.filter((b) => b.status === '正常').length,
      polling: bots.value.filter((b) => b.polling_running).length,
      total_subscribers: bots.value.reduce((acc, b) => acc + (b.subscriber_count || 0), 0),
    }
    if (!preserveSelection || !bots.value.some((b) => b.id === selectedBotId.value)) {
      selectedBotId.value = bots.value[0]?.id || ''
    } else if (rehydrateEditor && selectedBot.value) {
      hydrateEditorFromBot(selectedBot.value)
    }
    consumeBotsPresetAction()
  } catch (e: any) {
    if (seq === botsLoadSeq) toast(e?.message || '加载 Bot 列表失败', 'error')
  } finally {
    if (seq === botsLoadSeq) loading.value = false
  }
}

async function loadSubscribers(botId: string) {
  if (!botId) {
    subscribers.value = []
    campaigns.value = []
    campaignFilter.value = ''
    subTagFilter.value = ''
    broadcastCampaignFilter.value = ''
    broadcastTagFilter.value = ''
    broadcastSelectedChatIds.value = []
    selectedSubChatIds.value = new Set()
    editingSubChatId.value = null
    return
  }
  const seq = ++subLoadSeq
  loadingSubscribers.value = true
  try {
    const res = await api.listBotSubscribers(botId)
    if (seq !== subLoadSeq || selectedBotId.value !== botId) return
    subscribers.value = res.subscribers || []
    campaigns.value = res.campaigns || []
    if (selectedSubChatIds.value.size > 0) {
      const activeIds = new Set(subscribers.value.filter((s) => !s.blocked).map((s) => s.chat_id))
      const pruned = new Set(Array.from(selectedSubChatIds.value).filter((cid) => activeIds.has(cid)))
      if (pruned.size !== selectedSubChatIds.value.size) {
        selectedSubChatIds.value = pruned
      }
    }
    if (
      campaignFilter.value &&
      !campaigns.value.some((c) => c.campaign.toLowerCase() === campaignFilter.value.toLowerCase())
    ) {
      campaignFilter.value = ''
    }
  } catch (e: any) {
    if (seq === subLoadSeq) toast(e?.message || '读取订阅者目录失败', 'error')
  } finally {
    if (seq === subLoadSeq) loadingSubscribers.value = false
  }
}

watch(
  selectedBotId,
  (id) => {
    subLoadSeq += 1
    eventsSeq += 1
    defaultRightsSeq += 1
    menuBtnSeq += 1
    profileLangSeq += 1
    cmdScopeSeq += 1
    botAnalyticsSeq += 1
    starsLedgerSeq += 1
    auditGroupsSeq += 1
    loadingSubscribers.value = false
    loadingEvents.value = false
    loadingDefaultRights.value = false
    loadingMenuBtn.value = false
    loadingLocalizedProfile.value = false
    loadingScopedCommands.value = false
    loadingBotAnalytics.value = false
    loadingStarsLedger.value = false
    auditingBotGroups.value = false
    hydrateEditorFromBot(selectedBot.value)
    localPhotoFile.value = null
    localDocFile.value = null
    albumLocalFiles.value = []
    quickReplyEventId.value = null
    quickReplyText.value = ''
    quickTagEventId.value = null
    quickTagInput.value = ''
    editEventMsgId.value = null
    editEventText.value = ''
    botEventTranslations.value = {}
    pendingBotAutoDeletes.value = []
    subMemberCounts.value = {}
    subChatRights.value = {}
    subChatAdmins.value = {}
    expandedAdminsChatId.value = null
    subInviteLinks.value = {}
    createdForumTopics.value = {}
    editingGroupChatId.value = null
    subInviteChatId.value = null
    revokeInviteChatId.value = null
    forumTopicChatId.value = null
    selectedSubChatIds.value = new Set()
    broadcastSelectedChatIds.value = []
    subImportReport.value = null
    if (id) {
      void loadSubscribers(id)
      void loadBotEvents(id, true)
      if (activeSubTab.value === 'analytics') {
        void loadBotAnalytics(id)
      } else if (activeSubTab.value === 'config' && configSection.value === 'menu') {
        void loadBotMenuButton()
      } else if (activeSubTab.value === 'config' && configSection.value === 'rights') {
        void loadBotDefaultAdminRights(defaultRightsForChannels.value)
      } else if (activeSubTab.value === 'send' && sendMode.value === 'stars') {
        void loadStarsLedger()
      }
    } else {
      subscribers.value = []
      botEvents.value = []
    }
  },
  { immediate: true },
)

function consumeBotsPresetAction() {
  const act = store.botsPresetAction
  if (!act) return
  store.botsPresetAction = null
  if (act.botId && bots.value.some((b) => b.id === act.botId)) {
    selectedBotId.value = act.botId
  }
  if (act.openChatInbox) {
    activeSubTab.value = 'chat_inbox'
    if (act.chatId && act.chatId > 0) {
      chatInboxTargetChatId.value = act.chatId
      chatInboxTargetChatTrigger.value += 1
    } else if (act.chatInboxAllUnread) {
      chatInboxAllUnreadTrigger.value += 1
    }
  }
  if (act.openGlobalFeed) {
    void openGlobalBotFeedModal()
  } else if (act.openMatrixAnalytics) {
    void openMatrixAnalyticsModal()
  } else if (act.openSubSearch) {
    void openMatrixSubSearchModal()
  }
}

watch(
  () => store.botsPresetAction,
  (act) => {
    if (act && bots.value.length > 0) {
      consumeBotsPresetAction()
    }
  },
)

onMounted(() => {
  void loadBots(false)
  eventsTimer = setInterval(() => {
    if (autoRefreshEvents.value && activeSubTab.value === 'events' && selectedBotId.value) {
      void loadBotEvents(selectedBotId.value, true)
    }
    if (globalFeedOpen.value && globalFeedAutoRefresh.value) {
      void loadGlobalBotEvents(true)
    }
  }, 5000)
})

onBeforeUnmount(() => {
  isUnmounted = true
  botsLoadSeq += 1
  subLoadSeq += 1
  eventsSeq += 1
  globalFeedSeq += 1
  defaultRightsSeq += 1
  menuBtnSeq += 1
  profileLangSeq += 1
  cmdScopeSeq += 1
  botAnalyticsSeq += 1
  starsLedgerSeq += 1
  auditGroupsSeq += 1
  matrixSubSearchSeq += 1
  matrixAnalyticsSeq += 1
  if (eventsTimer) {
    clearInterval(eventsTimer)
    eventsTimer = null
  }
})

useEscapeKey(
  () =>
    Boolean(qrModal.value) ||
    showMatrixOpsMenu.value ||
    showBlueprintMenu.value ||
    showSubToolsMenu.value ||
    openSubGovMenuChatId.value !== null ||
    (addModalOpen.value && !creatingBot.value) ||
    (cloneModalOpen.value && !cloningConfig.value) ||
    (matrixModalOpen.value && !matrixSending.value) ||
    (globalFeedOpen.value && !globalQuickReplyBusy.value) ||
    matrixAnalyticsOpen.value ||
    matrixSubSearchOpen.value,
  () => {
    if (qrModal.value) qrModal.value = null
    else if (openSubGovMenuChatId.value !== null) openSubGovMenuChatId.value = null
    else if (showMatrixOpsMenu.value) showMatrixOpsMenu.value = false
    else if (showBlueprintMenu.value) showBlueprintMenu.value = false
    else if (showSubToolsMenu.value) showSubToolsMenu.value = false
    else if (matrixSubSearchOpen.value) matrixSubSearchOpen.value = false
    else if (matrixAnalyticsOpen.value) matrixAnalyticsOpen.value = false
    else if (globalFeedOpen.value && !globalQuickReplyBusy.value) globalFeedOpen.value = false
    else if (matrixModalOpen.value && !matrixSending.value) matrixModalOpen.value = false
    else if (cloneModalOpen.value && !cloningConfig.value) cloneModalOpen.value = false
    else if (addModalOpen.value && !creatingBot.value) addModalOpen.value = false
  },
)

async function runBatchPolling(enabled: boolean) {
  if (busyAction.value || bots.value.length === 0) return
  const targetIds = filteredBots.value.map((b) => b.id)
  if (targetIds.length === 0) return toast('当前筛选下没有可操作的 Bot', 'info')
  busyAction.value = 'batch_poll'
  try {
    const ok = await askConfirm({
      title: enabled ? `一键启动 ${targetIds.length} 个 Bot 7×24 托管` : `一键停止 ${targetIds.length} 个 Bot 托管`,
      message: enabled
        ? `即将批量启动当前列表中的 ${targetIds.length} 个 Bot 长轮询引擎（已绑定 Webhook 的 Bot 将自动跳过以防冲突）。`
        : `即将批量停止当前列表中的 ${targetIds.length} 个 Bot 长轮询引擎。`,
      confirmText: enabled ? '全部启动' : '全部停止',
      danger: !enabled,
    })
    if (!ok) return
    const res = await api.batchToggleBotPolling({
      enabled,
      bot_ids: targetIds,
      drop_webhook: false,
    })
    await loadBots(true, false)
    toast(
      `${enabled ? '批量启动' : '批量停止'}完成：成功 ${res.updated_count} 个${res.skipped_webhook ? `，跳过已绑 Webhook ${res.skipped_webhook} 个` : ''}`,
      'success',
    )
  } catch (e: any) {
    toast(e?.message || '批量切换托管状态失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

function openCloneConfigModal() {
  if (!selectedBot.value) return
  const others = bots.value.filter((b) => b.id !== selectedBot.value?.id)
  if (others.length === 0) {
    return toast('请先至少添加 2 个 Bot 后再使用跨 Bot 配置克隆', 'info')
  }
  cloneTargetIds.value = new Set()
  cloneCopyReplies.value = true
  cloneCopyAi.value = true
  cloneCopyCommands.value = true
  cloneModalOpen.value = true
}

function toggleCloneTarget(id: string) {
  const next = new Set(cloneTargetIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  cloneTargetIds.value = next
}

async function submitCloneConfig() {
  const src = selectedBot.value
  if (!src || cloningConfig.value) return
  const ids = Array.from(cloneTargetIds.value)
  if (ids.length === 0) return toast('请至少勾选一个目标 Bot', 'error')
  cloningConfig.value = true
  try {
    const res = await api.cloneBotConfig(src.id, {
      target_bot_ids: ids,
      copy_auto_replies: cloneCopyReplies.value,
      copy_ai_config: cloneCopyAi.value,
      copy_commands: cloneCopyCommands.value,
    })
    cloneModalOpen.value = false
    await loadBots(true, false)
    toast(
      res.warnings?.length
        ? `${res.message}（部分命令同步告警：${res.warnings[0]}）`
        : res.message || `已克隆配置到 ${res.cloned_count} 个 Bot`,
      'success',
    )
  } catch (e: any) {
    toast(e?.message || '克隆配置失败', 'error')
  } finally {
    cloningConfig.value = false
  }
}

async function loadBotMenuButton() {
  const bot = selectedBot.value
  if (!bot) return
  const reqBotId = bot.id
  const seq = ++menuBtnSeq
  loadingMenuBtn.value = true
  try {
    const res = await api.getBotMenuButton(reqBotId)
    if (seq !== menuBtnSeq || selectedBotId.value !== reqBotId) return
    const mb = res.menu_button
    menuBtnKind.value =
      mb.kind === 'web_app' || mb.kind === 'commands' ? mb.kind : 'default'
    menuBtnText.value = mb.text || ''
    menuBtnUrl.value = mb.web_app_url || ''
  } catch (e: any) {
    if (seq === menuBtnSeq && selectedBotId.value === reqBotId) {
      toast(e?.message || '读取菜单按钮配置失败', 'error')
    }
  } finally {
    if (seq === menuBtnSeq) loadingMenuBtn.value = false
  }
}

async function saveBotMenuButton() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  busyAction.value = 'menu_btn'
  try {
    const payload: BotMenuButtonConfig = {
      kind: menuBtnKind.value,
      text: menuBtnKind.value === 'web_app' ? menuBtnText.value.trim() : '',
      web_app_url: menuBtnKind.value === 'web_app' ? menuBtnUrl.value.trim() : '',
    }
    const res = await api.setBotMenuButton(bot.id, payload)
    toast(res.message || '菜单按钮已更新', 'success')
  } catch (e: any) {
    toast(e?.message || '设置菜单按钮失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function loadBotEvents(botId: string, silent = false) {
  if (!botId) return
  const seq = ++eventsSeq
  if (!silent) loadingEvents.value = true
  try {
    const [evRes, delRes] = await Promise.all([
      api.listBotEvents(botId),
      api.listBotAutoDeletes(botId).catch(() => ({ total: 0, items: [] as PendingBotAutoDeleteItem[] })),
    ])
    if (seq !== eventsSeq || selectedBotId.value !== botId) return
    botEvents.value = evRes.events || []
    pendingBotAutoDeletes.value = delRes.items || []
  } catch (e: any) {
    if (!silent && seq === eventsSeq) toast(e?.message || '读取实时消息流失败', 'error')
  } finally {
    if (seq === eventsSeq) loadingEvents.value = false
  }
}

async function cancelPendingBotAutoDeleteItem(item?: PendingBotAutoDeleteItem) {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  busyAction.value = 'cancel_autodel'
  try {
    if (!item) {
      const ok = await askConfirm({
        title: `取消全部待定时撤回 (${pendingBotAutoDeletes.value.length} 条)`,
        message: `确定取消 @${bot.username || bot.name} 当前排队的全部定时自毁任务？已发送的消息将保留在群/频道中不再自动删除。`,
        confirmText: '全部取消',
      })
      if (!ok) return
    }
    const res = await api.cancelBotAutoDeletes(
      bot.id,
      item ? { chat_target: item.chat_target, message_id: item.message_id } : undefined,
    )
    toast(`已取消 ${res.removed} 条待定时撤回任务`, 'success')
    await loadBotEvents(bot.id, true)
  } catch (e: any) {
    toast(e?.message || '取消定时撤回失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

function formatRemainingCountdown(secs: number): string {
  if (secs <= 0) return '即将执行'
  const h = Math.floor(secs / 3600)
  const m = Math.floor((secs % 3600) / 60)
  const s = secs % 60
  if (h > 0) return `${h}h ${m}m`
  if (m > 0) return `${m}m ${s}s`
  return `${s}s`
}

async function openGlobalBotFeedModal() {
  globalFeedOpen.value = true
  await loadGlobalBotEvents(false)
}

const sortedMatrixRanking = computed(() => {
  const list = [...(matrixAnalytics.value?.ranking || [])]
  if (matrixSortKey.value === 'new_7d') {
    list.sort((a, b) => b.new_7d - a.new_7d || b.active_subscribers - a.active_subscribers)
  } else if (matrixSortKey.value === 'retention') {
    list.sort((a, b) => b.retention_pct - a.retention_pct || b.active_subscribers - a.active_subscribers)
  } else if (matrixSortKey.value === 'received') {
    list.sort((a, b) => b.total_received - a.total_received || b.total_sent - a.total_sent)
  } else {
    list.sort((a, b) => b.active_subscribers - a.active_subscribers || b.new_7d - a.new_7d)
  }
  return list
})

async function openMatrixAnalyticsModal() {
  matrixAnalyticsOpen.value = true
  await loadMatrixAnalytics()
}

async function loadMatrixAnalytics() {
  const seq = ++matrixAnalyticsSeq
  loadingMatrixAnalytics.value = true
  try {
    const res = await api.getBotMatrixAnalytics()
    if (seq !== matrixAnalyticsSeq) return
    matrixAnalytics.value = res.matrix
  } catch (e: any) {
    if (seq === matrixAnalyticsSeq) {
      toast(e?.message || '拉取全矩阵 Bot 运营排行失败', 'error')
    }
  } finally {
    if (seq === matrixAnalyticsSeq) loadingMatrixAnalytics.value = false
  }
}

function jumpToBotAnalyticsFromMatrix(botId: string) {
  const changed = selectedBotId.value !== botId
  activeSubTab.value = 'analytics'
  selectedBotId.value = botId
  matrixAnalyticsOpen.value = false
  if (!changed) {
    void loadBotAnalytics(botId)
  }
}

function jumpToBotChatFromMatrixOverlap(botId: string, chatId: number) {
  matrixAnalyticsOpen.value = false
  if (botId && bots.value.some((b) => b.id === botId)) {
    selectedBotId.value = botId
  }
  activeSubTab.value = 'chat_inbox'
  chatInboxTargetChatId.value = chatId
  chatInboxTargetChatTrigger.value += 1
}

async function submitQuickTagFromEvent(ev: BotActivityEvent) {
  const bot = selectedBot.value
  if (!bot || !ev.chat_id || quickTagBusy.value) return
  const tags = parseTagsCsv(quickTagInput.value)
  if (tags.length === 0) return toast('请输入要追加的分群标签', 'error')
  quickTagBusy.value = true
  try {
    const res = await api.batchUpdateBotSubscriberTags(bot.id, {
      chat_ids: [ev.chat_id],
      mode: 'add',
      tags,
    })
    toast(
      res.updated > 0
        ? `已为 ${ev.sender_name || ev.chat_id} 追加标签 ${tags.map((t) => `#${t}`).join(' ')}`
        : '该用户尚未入库或已拥有相同标签',
      'success',
    )
    quickTagEventId.value = null
    quickTagInput.value = ''
    void loadSubscribers(bot.id)
  } catch (e: any) {
    toast(e?.message || '快捷打标失败', 'error')
  } finally {
    quickTagBusy.value = false
  }
}

async function syncSingleEventUserToCrm(ev: BotActivityEvent) {
  const bot = selectedBot.value
  if (!bot || !ev.chat_id || ev.chat_id <= 0 || quickCrmBusyEventId.value) return
  quickCrmBusyEventId.value = ev.id
  try {
    const res = await api.syncBotSubscribersToCrm(bot.id, {
      chat_ids: [ev.chat_id],
      initial_status: 'replied',
    })
    toast(
      res.synced > 0
        ? `已将 ${ev.sender_name || ev.chat_id} 沉淀至 CRM 线索池（标签 #${res.tag}）`
        : '该用户尚未进入活跃私聊订阅目录或已拉黑',
      res.synced > 0 ? 'success' : 'info',
    )
  } catch (e: any) {
    toast(e?.message || '单人同步至 CRM 失败', 'error')
  } finally {
    quickCrmBusyEventId.value = ''
  }
}

function moveAutoReplyRule(index: number, delta: -1 | 1) {
  const target = index + delta
  if (target < 0 || target >= editRules.value.length) return
  const next = [...editRules.value]
  const [item] = next.splice(index, 1)
  next.splice(target, 0, item)
  editRules.value = next
}

function duplicateAutoReplyRule(index: number) {
  const src = editRules.value[index]
  if (!src) return
  const copy: BotAutoReplyRule = {
    ...src,
    id: `rule_${Date.now()}_${Math.random().toString(36).slice(2, 6)}`,
    pattern: src.pattern ? `${src.pattern}_copy` : src.pattern,
    inline_buttons: (src.inline_buttons || []).map((row) => row.map((b) => ({ ...b }))),
    reply_keyboard: (src.reply_keyboard || []).map((row) => [...row]),
    hit_count: 0,
  }
  const next = [...editRules.value]
  next.splice(index + 1, 0, copy)
  editRules.value = next
  toast('已复制规则，调整触发词或按钮后点击「保存全部规则」生效', 'info')
}

function openGroupGovEditor(sub: BotSubscriberRecord) {
  if (editingGroupChatId.value === sub.chat_id) {
    editingGroupChatId.value = null
    return
  }
  editingGroupChatId.value = sub.chat_id
  editGroupTitleText.value = sub.title || ''
  editGroupDescText.value = ''
}

function toggleSubInviteEditor(sub: BotSubscriberRecord) {
  if (subInviteChatId.value === sub.chat_id) {
    subInviteChatId.value = null
    return
  }
  subInviteChatId.value = sub.chat_id
  if (!subInvitePrice.value || subInvitePrice.value < 1) {
    subInvitePrice.value = 250
  }
}

async function submitCreateSubscriptionInvite(sub: BotSubscriberRecord) {
  const bot = selectedBot.value
  if (!bot || subInviteBusy.value) return
  const price = Math.floor(Number(subInvitePrice.value) || 0)
  if (price < 1 || price > 10000) {
    return toast('包月订阅 Stars 价格需在 1–10000 之间', 'error')
  }
  const reqBotId = bot.id
  subInviteBusy.value = true
  try {
    const res = await api.performBotChatAction(reqBotId, {
      chat_id: sub.chat_id,
      action: 'create_subscription_invite',
      invite_name: subInviteName.value.trim() || undefined,
      subscription_price: price,
      subscription_period: 2592000,
    })
    if (isUnmounted) return
    const link = res.result.invite_link || ''
    if (link) {
      if (selectedBotId.value === reqBotId) {
        subInviteLinks.value = { ...subInviteLinks.value, [sub.chat_id]: { link, price } }
      }
      await copyText(link, `包月 ${price} ⭐ 付费订阅邀请链接`)
    } else {
      toast(res.result.message || '已生成订阅邀请链接', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '生成 Stars 包月订阅邀请链接失败', 'error')
  } finally {
    if (!isUnmounted) subInviteBusy.value = false
  }
}

async function applyBotGroupPermissionsPreset(
  sub: BotSubscriberRecord,
  preset: 'mute_all' | 'text_only' | 'allow_all',
) {
  const bot = selectedBot.value
  if (!bot || savingGroupGov.value) return
  const labelMap = {
    mute_all: '全群禁言（仅管理员可发言）',
    text_only: '仅限纯文字（禁止媒体/贴纸/外链预览）',
    allow_all: '恢复全员自由发言与媒体权限',
  }
  savingGroupGov.value = true
  try {
    const ok = await askConfirm({
      title: `切换「${sub.title}」全群发言权限？`,
      message: `确定调用 setChatPermissions 将该群默认成员权限切换为「${labelMap[preset]}」？`,
      confirmText: '确认切换',
      danger: preset === 'mute_all',
    })
    if (!ok) return
    const res = await api.performBotChatAction(bot.id, {
      chat_id: sub.chat_id,
      action: 'set_permissions',
      permissions_preset: preset,
    })
    toast(res.result?.message || `已切换为${labelMap[preset]}`, 'success')
  } catch (e: any) {
    toast(e?.message || '切换全群发言权限失败（需 Bot 具备限制成员管理员权限）', 'error')
  } finally {
    savingGroupGov.value = false
  }
}

async function submitGroupGov(sub: BotSubscriberRecord, action: 'set_title' | 'set_description' | 'delete_photo') {
  const bot = selectedBot.value
  if (!bot || savingGroupGov.value) return
  if (action === 'set_title' && !editGroupTitleText.value.trim()) {
    return toast('请输入新的群组/频道名称（1–128 字）', 'error')
  }
  savingGroupGov.value = true
  try {
    if (action === 'delete_photo') {
      const ok = await askConfirm({
        title: `清除「${sub.title}」的头像？`,
        message: '确定调用 deleteChatPhoto 清除该群组/频道当前的头像？',
        confirmText: '确认清除',
        danger: true,
      })
      if (!ok) return
    }
    const res = await api.performBotChatAction(bot.id, {
      chat_id: sub.chat_id,
      action,
      title: action === 'set_title' ? editGroupTitleText.value.trim() : undefined,
      description: action === 'set_description' ? editGroupDescText.value.trim() : undefined,
    })
    toast(res.result?.message || '群组资料已更新', 'success')
    editingGroupChatId.value = null
    if (action === 'set_title') {
      await loadSubscribers(bot.id)
    }
  } catch (e: any) {
    toast(e?.message || '修改群组资料失败（需 Bot 具备修改群资料管理员权限）', 'error')
  } finally {
    savingGroupGov.value = false
  }
}

async function onUploadGroupPhoto(sub: BotSubscriberRecord, ev: Event) {
  const input = ev.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  const bot = selectedBot.value
  if (!bot || !file || savingGroupGov.value) return
  if (file.size > 10 * 1024 * 1024) {
    return toast('头像图片不能超过 10 MB', 'error')
  }
  savingGroupGov.value = true
  try {
    const res = await api.setBotChatPhoto(bot.id, sub.chat_id, file)
    toast(res.message || '群组/频道头像已更新', 'success')
  } catch (e: any) {
    toast(e?.message || '更换群组/频道头像失败（需 Bot 具备修改群资料管理员权限）', 'error')
  } finally {
    savingGroupGov.value = false
  }
}

async function loadGlobalBotEvents(silent = false) {
  const seq = ++globalFeedSeq
  if (!silent) globalFeedLoading.value = true
  try {
    const res = await api.listAllBotEvents({
      kind: globalFeedKind.value === 'all' ? undefined : globalFeedKind.value,
      q: globalFeedSearch.value.trim() || undefined,
      limit: 120,
    })
    if (seq !== globalFeedSeq) return
    globalEvents.value = res.events || []
    globalFeedCounts.value = res.counts || { inbound: 0, antispam: 0, join_request: 0, force_sub: 0 }
    globalFeedBotsCovered.value = res.bots_covered || 0
  } catch (e: any) {
    if (!silent && seq === globalFeedSeq) toast(e?.message || '加载全矩阵事件流失败', 'error')
  } finally {
    if (seq === globalFeedSeq) globalFeedLoading.value = false
  }
}

function buildBotEventReplyTarget(ev: { chat_id: number; thread_id?: number }): string {
  return ev.thread_id && ev.thread_id > 0 ? `${ev.chat_id}#${ev.thread_id}` : String(ev.chat_id)
}

async function translateBotEventText(ev: { id: string; text: string }) {
  if (!ev.text?.trim()) return
  if (botEventTranslations.value[ev.id]) {
    const next = { ...botEventTranslations.value }
    delete next[ev.id]
    botEventTranslations.value = next
    return
  }
  if (translatingBotEventId.value === ev.id) return
  translatingBotEventId.value = ev.id
  try {
    const res = await api.translateInboxText(ev.text, 'zh')
    botEventTranslations.value = {
      ...botEventTranslations.value,
      [ev.id]: res.translated,
    }
  } catch (e: any) {
    toast(e?.message || '翻译失败（请确认已在系统设置配置翻译或 AI 引擎）', 'error')
  } finally {
    if (translatingBotEventId.value === ev.id) translatingBotEventId.value = null
  }
}

async function submitGlobalQuickReply(ev: GlobalBotActivityEvent) {
  const txt = globalQuickReplyText.value.trim()
  if (!txt || !ev.chat_id || globalQuickReplyBusy.value) return
  globalQuickReplyBusy.value = true
  try {
    await api.sendBotMessage(ev.bot_id, {
      chat_id: buildBotEventReplyTarget(ev),
      text: txt,
      parse_mode: 'plain',
      reply_to_message_id: ev.message_id && ev.message_id > 0 ? ev.message_id : undefined,
      business_connection_id: ev.business_connection_id || undefined,
    })
    globalQuickReplyKey.value = null
    globalQuickReplyText.value = ''
    toast(`已通过 ${ev.bot_label} 直接回复该对话`, 'success')
    await loadGlobalBotEvents(true)
  } catch (e: any) {
    toast(e?.message || '快速回复失败', 'error')
  } finally {
    globalQuickReplyBusy.value = false
  }
}

async function runGlobalEventMemberModeration(
  ev: GlobalBotActivityEvent,
  action: 'mute_24h' | 'unmute_member' | 'ban_member',
) {
  const uid = ev.sender_user_id || 0
  if (!ev.chat_id || uid <= 0 || globalQuickReplyBusy.value) return
  const label =
    action === 'mute_24h'
      ? '禁言 24 小时'
      : action === 'unmute_member'
        ? '解除群内禁言'
        : '踢出并封禁'
  globalQuickReplyBusy.value = true
  try {
    const ok = await askConfirm({
      title: `全矩阵群管操作：${label}`,
      message: `确定由 ${ev.bot_label} 在群 ${ev.chat_id} 中对「${ev.sender_name || uid}」执行「${label}」？`,
      confirmText: `确认${label}`,
      danger: action === 'ban_member',
    })
    if (!ok) return
    const res = await api.performBotChatAction(ev.bot_id, {
      chat_id: ev.chat_id,
      action,
      user_id: uid,
    })
    toast(res.result?.message || `已执行${label}`, 'success')
  } catch (e: any) {
    toast(e?.message || `执行${label}失败`, 'error')
  } finally {
    globalQuickReplyBusy.value = false
  }
}

function jumpToBotFromGlobalFeed(botId: string) {
  selectedBotId.value = botId
  activeSubTab.value = 'events'
  globalFeedOpen.value = false
  void loadBotEvents(botId, false)
}

async function clearSelectedBotEvents() {
  const bot = selectedBot.value
  if (!bot || clearingEvents.value) return
  const reqBotId = bot.id
  clearingEvents.value = true
  try {
    await api.clearBotEvents(reqBotId)
    if (selectedBotId.value === reqBotId) {
      botEvents.value = []
    }
    toast('已清空当前 Bot 内存实时流水', 'info')
  } catch (e: any) {
    toast(e?.message || '清空失败', 'error')
  } finally {
    clearingEvents.value = false
  }
}

async function submitQuickReplyFromEvent(ev: BotActivityEvent) {
  const bot = selectedBot.value
  const text = quickReplyText.value.trim()
  if (!bot || !text || !ev.chat_id || sendingQuickReply.value) return
  const reqBotId = bot.id
  sendingQuickReply.value = true
  try {
    await api.sendBotMessage(reqBotId, {
      chat_id: buildBotEventReplyTarget(ev),
      text,
      parse_mode: 'plain',
      reply_to_message_id: ev.message_id && ev.message_id > 0 ? ev.message_id : undefined,
      business_connection_id: ev.business_connection_id || undefined,
    })
    if (selectedBotId.value === reqBotId) {
      quickReplyText.value = ''
      quickReplyEventId.value = null
      await loadBotEvents(reqBotId, true)
    }
    toast('已快速回复该消息', 'success')
  } catch (e: any) {
    toast(e?.message || '快速回复失败', 'error')
  } finally {
    sendingQuickReply.value = false
  }
}

function onSelectLocalPhoto(ev: Event) {
  const input = ev.target as HTMLInputElement
  const f = input.files?.[0] || null
  input.value = ''
  if (!f) return
  if (f.size > 10 * 1024 * 1024) return toast('上传图片不能超过 10 MB', 'error')
  localDocFile.value = null
  localPhotoFile.value = f
}

function onSelectLocalDoc(ev: Event) {
  const input = ev.target as HTMLInputElement
  const f = input.files?.[0] || null
  input.value = ''
  if (!f) return
  if (f.size > 25 * 1024 * 1024) return toast('上传文件附件不能超过 25 MB', 'error')
  localPhotoFile.value = null
  localDocFile.value = f
}

async function submitCreateOrImportBot() {
  if (creatingBot.value) return
  creatingBot.value = true
  batchImportErrors.value = []
  try {
    if (addMode.value === 'single') {
      const tok = newBotToken.value.trim()
      if (!tok) return toast('请粘贴从 @BotFather 获取的 Bot Token', 'error')
      const res = await api.createBot({
        token: tok,
        remark: newBotRemark.value.trim(),
        tags: parseTagsCsv(newBotTags.value),
        polling_enabled: newBotPolling.value,
      })
      replaceBotInList(res.bot)
      selectedBotId.value = res.bot.id
      newBotToken.value = ''
      newBotRemark.value = ''
      newBotTags.value = ''
      addModalOpen.value = false
      toast(`已验证并添加 Bot：@${res.bot.username || res.bot.name}`, 'success')
    } else {
      const raw = batchImportText.value.trim()
      if (!raw) return toast('请粘贴至少一行 Bot Token', 'error')
      const res = await api.batchImportBots({
        raw_text: raw,
        default_tags: parseTagsCsv(batchDefaultTags.value),
        polling_enabled: batchPolling.value,
      })
      batchImportErrors.value = res.errors || []
      await loadBots(true, false)
      if (res.added?.length) {
        selectedBotId.value = res.added[0].id
      }
      toast(
        `批量导入完成：成功 ${res.added_count} 个${res.skipped_count ? `，跳过重复 ${res.skipped_count}` : ''}${res.failed_count ? `，失败 ${res.failed_count}` : ''}`,
        res.added_count > 0 ? 'success' : 'info',
      )
      if (res.failed_count === 0) {
        batchImportText.value = ''
        addModalOpen.value = false
      }
    }
  } catch (e: any) {
    toast(e?.message || '添加 Bot 失败', 'error')
  } finally {
    creatingBot.value = false
  }
}

async function runSyncAllBots() {
  if (syncingAll.value || bots.value.length === 0) return
  syncingAll.value = true
  try {
    const res = await api.syncAllBots()
    await loadBots(true)
    toast(`全量体检完成：正常 ${res.ok_count} 个 / 异常 ${res.fail_count} 个`, 'success')
  } catch (e: any) {
    toast(e?.message || '全量体检失败', 'error')
  } finally {
    syncingAll.value = false
  }
}

async function runSyncSingleBot(bot: ManagedBotView) {
  if (syncingBotId.value) return
  syncingBotId.value = bot.id
  try {
    const res = await api.syncBot(bot.id)
    replaceBotInList(res.bot)
    if (selectedBotId.value === res.bot.id) hydrateEditorFromBot(res.bot)
    toast(`已刷新 @${res.bot.username || res.bot.name} 最新状态`, 'success')
  } catch (e: any) {
    toast(e?.message || '刷新 Bot 状态失败', 'error')
    await loadBots(true)
  } finally {
    syncingBotId.value = ''
  }
}

async function togglePollingForBot(bot: ManagedBotView, nextEnabled: boolean, dropWebhook = false) {
  if (busyAction.value) return
  busyAction.value = `poll:${bot.id}`
  try {
    if (nextEnabled && bot.webhook_url && !dropWebhook) {
      const ok = await askConfirm({
        title: '自动清除 Webhook 并启动长轮询？',
        message: `Bot @${bot.username || bot.name} 当前绑定了 Webhook (${bot.webhook_url})。启用内置 7×24 长轮询自动回复前需先清除 Webhook，是否自动清除并立即启动？`,
        confirmText: '清除 Webhook 并启动',
      })
      if (!ok) return
      dropWebhook = true
    }
    const res = await api.toggleBotPolling(bot.id, nextEnabled, dropWebhook)
    replaceBotInList(res.bot)
    if (selectedBotId.value === res.bot.id) hydrateEditorFromBot(res.bot)
    toast(res.message || (nextEnabled ? '已启动长轮询托管' : '已停止长轮询'), 'success')
  } catch (e: any) {
    toast(e?.message || '切换长轮询状态失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function switchProfileLanguage(lang: string) {
  const bot = selectedBot.value
  profileLanguageCode.value = lang
  const seq = ++profileLangSeq
  if (!bot) {
    loadingLocalizedProfile.value = false
    return
  }
  if (!lang) {
    loadingLocalizedProfile.value = false
    profName.value = bot.name || ''
    profShortDesc.value = bot.short_description || ''
    profDesc.value = bot.description || ''
    return
  }
  const reqBotId = bot.id
  loadingLocalizedProfile.value = true
  try {
    const res = await api.getBotProfile(reqBotId, lang)
    if (
      seq !== profileLangSeq ||
      selectedBotId.value !== reqBotId ||
      profileLanguageCode.value !== lang
    ) {
      return
    }
    profName.value = res.name || ''
    profShortDesc.value = res.short_description || ''
    profDesc.value = res.description || ''
  } catch (e: any) {
    if (seq === profileLangSeq && selectedBotId.value === reqBotId) {
      toast(e?.message || '读取该语种 Bot 资料失败', 'error')
    }
  } finally {
    if (seq === profileLangSeq) loadingLocalizedProfile.value = false
  }
}

async function saveBotProfileToTg() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  const lang = profileLanguageCode.value
  const payload: {
    name?: string
    short_description?: string
    description?: string
    language_code?: string
  } = {}
  if (lang) {
    payload.language_code = lang
    payload.name = profName.value.trim()
    payload.short_description = profShortDesc.value.trim()
    payload.description = profDesc.value.trim()
  } else {
    if (profName.value.trim() !== bot.name) payload.name = profName.value.trim()
    if (profShortDesc.value.trim() !== bot.short_description) {
      payload.short_description = profShortDesc.value.trim()
    }
    if (profDesc.value.trim() !== bot.description) payload.description = profDesc.value.trim()
    if (!payload.name && payload.short_description === undefined && payload.description === undefined) {
      return toast('资料内容未发生变化', 'info')
    }
  }
  busyAction.value = 'profile'
  try {
    const res = await api.updateBotProfile(bot.id, payload)
    replaceBotInList(res.bot)
    if (!lang && selectedBotId.value === res.bot.id) hydrateEditorFromBot(res.bot)
    toast(res.message || '已同步 Bot 在线资料', 'success')
  } catch (e: any) {
    toast(e?.message || '更新 Bot 在线资料失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function saveBotMeta() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  const parsedTags = parseTagsCsv(metaTagsText.value)
  if (metaTagsText.value.trim() && parsedTags.length === 0) {
    return toast('标签不能仅包含 # 或分隔符号；如需清空全部标签请直接留空', 'error')
  }
  busyAction.value = 'meta'
  try {
    const res = await api.updateBot(bot.id, {
      remark: metaRemark.value.trim(),
      tags: parsedTags,
      token: rotateToken.value.trim() || undefined,
    })
    if (isUnmounted) return
    replaceBotInList(res.bot)
    if (selectedBotId.value === res.bot.id) hydrateEditorFromBot(res.bot)
    toast('已保存 Bot 标签、备注与凭据配置', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存配置失败', 'error')
  } finally {
    if (!isUnmounted) busyAction.value = ''
  }
}

async function promoteAsAlertBot() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  const chatIdOverride = alertChatIdOverride.value.trim() || undefined
  busyAction.value = 'alert'
  try {
    const ok = await askConfirm({
      title: '设为全局系统告警 Bot',
      message: `确定将 @${bot.username || bot.name} 的 Token 设为 Asp 系统告警通知 Bot（用于推送账号掉线、任务完成与回访预警）？`,
      confirmText: '确认设为告警 Bot',
    })
    if (!ok) return
    const res = await api.setAlertBot(bot.id, chatIdOverride)
    toast(res.message || '已设为系统告警 Bot', 'success')
  } catch (e: any) {
    toast(e?.message || '设置系统告警 Bot 失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function removeSelectedBot() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  busyAction.value = 'delete'
  try {
    const ok = await askConfirm({
      title: `删除托管 Bot · @${bot.username || bot.name}`,
      message: '删除后将立即停止该 Bot 的长轮询托管并清除其已收集的订阅者与自动回复规则（不会注销 Telegram 上的 Bot 本身）。确定继续？',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok) return
    const res = await api.deleteBot(bot.id)
    bots.value = bots.value.filter((b) => b.id !== bot.id)
    recomputeSummary()
    store.managedBots = [...bots.value]
    selectedBotId.value = bots.value[0]?.id || ''
    const notes: string[] = []
    if ((res.cleaned_relay_presets || 0) > 0) notes.push(`解绑 ${res.cleaned_relay_presets} 条搬运预设`)
    if ((res.paused_schedules || 0) > 0) notes.push(`自动暂停 ${res.paused_schedules} 条无目标计划`)
    else if ((res.updated_schedules || 0) > 0) notes.push(`更新 ${res.updated_schedules} 条 Bot 计划`)
    toast(
      `已删除该 Bot 托管记录${notes.length > 0 ? `（${notes.join('，')}）` : ''}`,
      'success',
    )
    if ((res.updated_schedules || 0) > 0) void refreshSchedules()
  } catch (e: any) {
    toast(e?.message || '删除 Bot 失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

// 命令菜单操作
function addCommandRow() {
  if (editCommands.value.length >= 100) return
  editCommands.value.push({ command: '', description: '' })
}

function fillStarterCommands() {
  editCommands.value = [
    { command: 'start', description: '开始使用与主菜单' },
    { command: 'help', description: '查看使用帮助与常见问题' },
    { command: 'price', description: '查看产品报价与套餐方案' },
    { command: 'contact', description: '联系人工客服' },
  ]
}

async function switchCommandScope(scope: BotCommandScope, lang = commandLanguageCode.value) {
  const bot = selectedBot.value
  commandScope.value = scope
  commandLanguageCode.value = lang
  const seq = ++cmdScopeSeq
  if (!bot) {
    loadingScopedCommands.value = false
    return
  }
  const reqBotId = bot.id
  loadingScopedCommands.value = true
  try {
    const res = await api.getBotCommands(reqBotId, scope, lang)
    if (
      seq !== cmdScopeSeq ||
      selectedBotId.value !== reqBotId ||
      commandScope.value !== scope ||
      commandLanguageCode.value !== lang
    ) {
      return
    }
    editCommands.value = (res.commands || []).map((c) => ({ ...c }))
  } catch (e: any) {
    if (seq === cmdScopeSeq && selectedBotId.value === reqBotId) {
      toast(e?.message || '在线读取该作用域命令菜单失败', 'error')
    }
  } finally {
    if (seq === cmdScopeSeq) loadingScopedCommands.value = false
  }
}

async function saveBotCommands() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  busyAction.value = 'commands'
  try {
    const res = await api.setBotCommands(
      bot.id,
      editCommands.value,
      commandScope.value,
      commandLanguageCode.value,
    )
    replaceBotInList(res.bot)
    if (commandScope.value === 'default' && !commandLanguageCode.value) {
      editCommands.value = (res.bot.commands || []).map((c) => ({ ...c }))
    } else if (res.commands) {
      editCommands.value = res.commands.map((c) => ({ ...c }))
    }
    toast(res.message || '已同步命令菜单至 Telegram', 'success')
  } catch (e: any) {
    toast(e?.message || '同步命令菜单失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

function fillSelfHostedWebhookPreset() {
  const bot = selectedBot.value
  if (!bot) return
  const origin = window.location.origin
  webhookUrlInput.value = `${origin}/api/webhooks/telegram-bot/${encodeURIComponent(bot.id)}`
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-'
  const buf = new Uint8Array(36)
  crypto.getRandomValues(buf)
  webhookSecretInput.value = Array.from(buf, (b) => alphabet[b % alphabet.length]).join('')
  toast(
    origin.startsWith('https://')
      ? '已自动生成本系统自托管 Webhook 地址与 36 位随机密钥，点击「绑定 Webhook」即可启用零延迟推送！'
      : '已填入自托管路径与 36 位随机密钥；请将开头替换为您的公网 https:// 反代域名后再提交绑定',
    'info',
  )
}

async function submitSetWebhook() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  const url = webhookUrlInput.value.trim()
  if (!url) return toast('请输入 https:// Webhook 回调地址', 'error')
  busyAction.value = 'webhook'
  try {
    const res = await api.setBotWebhook(bot.id, {
      url,
      secret_token: webhookSecretInput.value.trim() || undefined,
      max_connections: clampBotInt(webhookMaxConn.value, 40, 1, 100),
      drop_pending_updates: webhookDropPending.value,
    })
    replaceBotInList(res.bot)
    if (selectedBotId.value === res.bot.id) hydrateEditorFromBot(res.bot)
    toast(res.message || 'Webhook 已绑定', 'success')
  } catch (e: any) {
    toast(e?.message || '绑定 Webhook 失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function submitDeleteWebhook() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  busyAction.value = 'webhook'
  try {
    const res = await api.deleteBotWebhook(bot.id, webhookDropPending.value)
    replaceBotInList(res.bot)
    if (selectedBotId.value === res.bot.id) hydrateEditorFromBot(res.bot)
    toast(res.message || '已清除 Webhook', 'success')
  } catch (e: any) {
    toast(e?.message || '清除 Webhook 失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function runTestBotWebhook() {
  const bot = selectedBot.value
  if (!bot || webhookProbeBusy.value) return
  const reqBotId = bot.id
  const candidateUrl = webhookUrlInput.value.trim() || bot.webhook_url || ''
  if (!candidateUrl) return toast('请先填入或绑定 HTTPS Webhook URL', 'error')
  webhookProbeBusy.value = true
  webhookProbeResult.value = null
  try {
    const res = await api.testBotWebhook(reqBotId, {
      url: candidateUrl,
      secret_token: webhookSecretInput.value.trim() || undefined,
    })
    if (selectedBotId.value !== reqBotId) return
    webhookProbeResult.value = res.probe
    toast(res.probe.message, res.probe.reachable ? 'success' : 'error')
  } catch (e: any) {
    if (selectedBotId.value === reqBotId) {
      toast(e?.message || '探测 Webhook 连通性失败', 'error')
    }
  } finally {
    webhookProbeBusy.value = false
  }
}

// 自动回复规则与内联键盘编辑器
function normalizeBotScope(raw?: string): 'all' | 'private' | 'group' {
  const v = (raw || '').trim().toLowerCase()
  if (v === 'private' || v === 'dm') return 'private'
  if (v === 'group' || v === 'groups' || v === 'supergroup') return 'group'
  return 'all'
}

function botScopesOverlap(a?: string, b?: string): boolean {
  const sa = normalizeBotScope(a)
  const sb = normalizeBotScope(b)
  return sa === 'all' || sb === 'all' || sa === sb
}

const botRuleDiagnostics = computed(() => {
  const enabledRules = editRules.value
    .map((r, index) => ({ rule: r, index }))
    .filter(({ rule }) => rule.enabled)

  // 1. 收集所有已启用内联按钮中配置了自定义 callback_data 的回调键（排除 __ 系统内置前缀）
  const handledCallbacks = new Set<string>()
  for (const { rule } of enabledRules) {
    if (rule.match_type === 'callback' && rule.pattern.trim()) {
      handledCallbacks.add(rule.pattern.trim())
    }
  }
  const orphanMap = new Map<string, { data: string; label: string; source: string }>()
  const collectButtonsFromRows = (rows: BotInlineButton[][] | undefined, sourceLabel: string) => {
    for (const row of rows || []) {
      for (const btn of row || []) {
        const text = (btn.text || '').trim()
        if (!text) continue
        if (btn.url?.trim() || btn.web_app_url?.trim() || btn.copy_text?.trim()) continue
        const cb = (btn.callback_data || '').trim()
        if (!cb || cb.startsWith('__')) continue
        if (!handledCallbacks.has(cb) && !orphanMap.has(cb)) {
          orphanMap.set(cb, { data: cb, label: text, source: sourceLabel })
        }
      }
    }
  }
  for (const { rule, index } of enabledRules) {
    collectButtonsFromRows(rule.inline_buttons, `规则 #${index + 1}`)
  }
  if (autoApproveJoinRequests.value && joinRequestWelcomeText.value.trim()) {
    collectButtonsFromRows(joinRequestWelcomeButtons.value, '入群申请欢迎卡')
  }
  if (groupWelcomeEnabled.value) {
    collectButtonsFromRows(groupWelcomeButtons.value, '群新成员欢迎卡')
  }
  if (channelAutoButtonsEnabled.value) {
    collectButtonsFromRows(channelAutoButtons.value, '频道新帖按钮')
  }
  if (starsFulfillmentText.value.trim()) {
    collectButtonsFromRows(starsFulfillmentButtons.value, 'Stars 自动发货卡')
  }
  for (const art of editInlineArticles.value) {
    if (art.enabled) {
      collectButtonsFromRows(art.inline_buttons, `内联卡片「${art.title || art.id}」`)
    }
  }
  const orphanCallbacks = Array.from(orphanMap.values())

  // 2. 检测静态 fallback 规则劫持私聊 AI 知识库兜底
  const privateFallbackIdx = enabledRules.find(
    ({ rule }) => rule.match_type === 'fallback' && normalizeBotScope(rule.chat_scope) !== 'group',
  )?.index
  const fallbackHijacksAi = aiFallbackEnabled.value && privateFallbackIdx !== undefined

  // 3. 检测顺序遮蔽与重复触发词（规则按从上到下优先命中）
  const shadowWarnings: string[] = []
  for (let i = 0; i < enabledRules.length; i++) {
    const upper = enabledRules[i]
    const upType = upper.rule.match_type
    const upPat = upper.rule.pattern.trim()
    if (!upPat && upType !== 'fallback') continue

    for (let j = i + 1; j < enabledRules.length; j++) {
      const lower = enabledRules[j]
      const loType = lower.rule.match_type
      const loPat = lower.rule.pattern.trim()
      if (!botScopesOverlap(upper.rule.chat_scope, lower.rule.chat_scope)) continue

      if (upType === 'callback' && loType === 'callback' && upPat === loPat) {
        shadowWarnings.push(`回调「${loPat}」在规则 #${upper.index + 1} 与 #${lower.index + 1} 中重复，后者永不触发`)
      } else if (
        upType === 'command' &&
        loType === 'command' &&
        upPat.replace(/^\//, '').toLowerCase() === loPat.replace(/^\//, '').toLowerCase()
      ) {
        shadowWarnings.push(`命令「${loPat}」在规则 #${upper.index + 1} 与 #${lower.index + 1} 中重复`)
      } else if (upType === 'exact' && loType === 'exact' && upPat.toLowerCase() === loPat.toLowerCase()) {
        shadowWarnings.push(`精确词「${loPat}」在规则 #${upper.index + 1} 与 #${lower.index + 1} 中重复`)
      } else if (upType === 'contains' && (loType === 'exact' || loType === 'contains') && loPat) {
        const upKws = upPat
          .split(/[|,，\n]/)
          .map((s) => s.trim().toLowerCase())
          .filter(Boolean)
        const loKws =
          loType === 'exact'
            ? [loPat.toLowerCase()]
            : loPat
                .split(/[|,，\n]/)
                .map((s) => s.trim().toLowerCase())
                .filter(Boolean)
        if (loKws.length > 0 && loKws.every((lk) => upKws.some((uk) => lk.includes(uk)))) {
          shadowWarnings.push(
            `规则 #${lower.index + 1}（${loPat}）被上方规则 #${upper.index + 1} 的包含词「${upPat}」完全遮蔽`,
          )
        }
      }
      if (shadowWarnings.length >= 6) break
    }
    if (shadowWarnings.length >= 6) break
  }

  return {
    orphanCallbacks,
    fallbackHijacksAi,
    privateFallbackRuleNum: privateFallbackIdx !== undefined ? privateFallbackIdx + 1 : null,
    shadowWarnings,
    hasIssues:
      orphanCallbacks.length > 0 || fallbackHijacksAi || shadowWarnings.length > 0,
  }
})

function createMissingCallbackRules() {
  const orphans = botRuleDiagnostics.value.orphanCallbacks
  if (orphans.length === 0) return
  const now = Date.now()
  for (let i = 0; i < orphans.length; i++) {
    const item = orphans[i]
    editRules.value.push({
      id: `rule_cb_${now}_${i}`,
      match_type: 'callback',
      pattern: item.data,
      reply_text: `<b>${item.label}</b>\n请在此填写点击「${item.label}」按钮后的回复内容…`,
      photo_url: '',
      auto_tag: '',
      react_emoji: '',
      parse_mode: 'html',
      inline_buttons: [],
      reply_keyboard: [],
      chat_scope: 'all',
      cooldown_secs: 0,
      reply_to_trigger: false,
      auto_delete_after_mins: 0,
      edit_in_place: false,
      callback_toast: '',
      message_effect_id: '',
      enabled: true,
      hit_count: 0,
    })
  }
  resetBotRuleFilters()
  toast(`已自动补齐 ${orphans.length} 条按钮回调（callback）规则草稿，填写文案后点击右上角保存即可生效`, 'success')
}

const botRuleImportInput = ref<HTMLInputElement | null>(null)
const botRuleSearch = ref('')
const botRuleFilter = ref<'all' | 'enabled' | 'disabled' | 'command' | 'callback' | 'zero_hits'>('all')

const botRuleZeroHitsCount = computed(() =>
  editRules.value.filter((r) => r.enabled && (r.hit_count || 0) === 0).length,
)
const botRuleCommandCount = computed(() =>
  editRules.value.filter((r) => r.match_type === 'command').length,
)
const botRuleCallbackCount = computed(() =>
  editRules.value.filter((r) => r.match_type === 'callback').length,
)
const isBotRulesFiltered = computed(
  () => Boolean(botRuleSearch.value.trim()) || botRuleFilter.value !== 'all',
)
const filteredEditRuleEntries = computed(() => {
  const q = botRuleSearch.value.trim().toLowerCase()
  const f = botRuleFilter.value
  const out: { rule: BotAutoReplyRule; ridx: number }[] = []
  for (let ridx = 0; ridx < editRules.value.length; ridx++) {
    const rule = editRules.value[ridx]
    if (f === 'enabled' && !rule.enabled) continue
    if (f === 'disabled' && rule.enabled) continue
    if (f === 'command' && rule.match_type !== 'command') continue
    if (f === 'callback' && rule.match_type !== 'callback') continue
    if (f === 'zero_hits' && (!rule.enabled || (rule.hit_count || 0) > 0)) continue
    if (q) {
      const hay = [
        rule.pattern || '',
        rule.reply_text || '',
        rule.auto_tag || '',
        rule.callback_toast || '',
        ...(rule.inline_buttons || [])
          .flat()
          .map((b) => `${b.text || ''} ${b.callback_data || ''} ${b.url || ''}`),
      ]
        .join(' ')
        .toLowerCase()
      if (!hay.includes(q)) continue
    }
    out.push({ rule, ridx })
  }
  return out
})

function resetBotRuleFilters() {
  botRuleSearch.value = ''
  botRuleFilter.value = 'all'
}

function pauseZeroHitBotRules() {
  let changed = 0
  for (const r of editRules.value) {
    if (r.enabled && (r.hit_count || 0) === 0) {
      r.enabled = false
      changed += 1
    }
  }
  if (changed > 0) {
    toast(`已暂停 ${changed} 条 0 命中自动回复规则草稿，点击右上角「保存全部规则」生效`, 'info')
  }
}

function exportBotRulesJson() {
  if (editRules.value.length === 0) return toast('当前 Bot 暂无可导出的自动回复规则', 'info')
  const bot = selectedBot.value
  const stamp = new Date().toISOString().slice(0, 10).replace(/-/g, '')
  const safeName = (bot?.username || bot?.name || 'bot').replace(/[^a-zA-Z0-9_-]/g, '_')
  const payload = {
    version: 1,
    exported_at: new Date().toISOString(),
    bot_name: bot?.name || '',
    bot_username: bot?.username || '',
    rules: editRules.value.map((r) => ({ ...r, hit_count: 0 })),
  }
  const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `bot-rules-${safeName}-${stamp}.json`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${editRules.value.length} 条 Bot 自动回复规则 JSON`, 'success')
}

async function onImportBotRulesFile(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (!f) return
  if (f.size > 1024 * 1024) return toast('规则 JSON 文件不能超过 1MB', 'error')
  try {
    const raw = await f.text()
    const parsed = JSON.parse(raw)
    const list = Array.isArray(parsed) ? parsed : Array.isArray(parsed?.rules) ? parsed.rules : null
    if (!list || list.length === 0) {
      return toast('未在 JSON 中找到有效的 rules 规则数组', 'error')
    }
    const validMatchTypes = new Set(['command', 'exact', 'contains', 'regex', 'callback', 'fallback'])
    let added = 0
    for (const item of list.slice(0, 100)) {
      if (!item || typeof item !== 'object') continue
      const mt = typeof item.match_type === 'string' && validMatchTypes.has(item.match_type) ? item.match_type : 'contains'
      const pat = typeof item.pattern === 'string' ? item.pattern.trim() : ''
      const reply = typeof item.reply_text === 'string' ? item.reply_text : ''
      if (mt !== 'fallback' && !pat) continue
      if (!reply.trim() && !(typeof item.photo_url === 'string' && item.photo_url.trim())) continue
      editRules.value.push({
        id: `rule_imp_${Date.now()}_${added}_${Math.random().toString(36).slice(2, 6)}`,
        match_type: mt as any,
        pattern: pat,
        reply_text: reply,
        photo_url: typeof item.photo_url === 'string' ? item.photo_url : '',
        auto_tag: typeof item.auto_tag === 'string' ? item.auto_tag : '',
        react_emoji: typeof item.react_emoji === 'string' ? item.react_emoji : '',
        parse_mode: item.parse_mode === 'markdown' || item.parse_mode === 'plain' ? item.parse_mode : 'html',
        inline_buttons: Array.isArray(item.inline_buttons) ? item.inline_buttons : [],
        reply_keyboard: Array.isArray(item.reply_keyboard) ? item.reply_keyboard : [],
        chat_scope: item.chat_scope === 'private' || item.chat_scope === 'group' ? item.chat_scope : 'all',
        cooldown_secs: Math.max(0, Math.min(86400, Number(item.cooldown_secs) || 0)),
        reply_to_trigger: Boolean(item.reply_to_trigger),
        auto_delete_after_mins: Math.max(0, Math.min(10080, Number(item.auto_delete_after_mins) || 0)),
        edit_in_place: Boolean(item.edit_in_place),
        callback_toast: typeof item.callback_toast === 'string' ? item.callback_toast : '',
        message_effect_id: typeof item.message_effect_id === 'string' ? item.message_effect_id : '',
        enabled: item.enabled !== false,
        hit_count: 0,
      })
      added += 1
    }
    if (added === 0) {
      return toast('JSON 中没有通过校验的有效规则条目', 'error')
    }
    resetBotRuleFilters()
    toast(`已导入 ${added} 条规则草稿，核对后请点击上方「保存配置」生效`, 'success')
  } catch (err: any) {
    toast(err?.message || '解析规则 JSON 失败，请确认文件格式', 'error')
  }
}

function toggleAllBotRulesEnabled(enable: boolean) {
  if (editRules.value.length === 0) return
  for (const r of editRules.value) r.enabled = enable
  toast(
    enable
      ? `已将全部 ${editRules.value.length} 条规则设为启用（点击保存生效）`
      : `已将全部 ${editRules.value.length} 条规则设为暂停（点击保存生效）`,
    'info',
  )
}

function addAutoReplyRule() {
  resetBotRuleFilters()
  editRules.value.push({
    id: `rule_${Date.now()}_${Math.random().toString(36).slice(2, 7)}`,
    match_type: 'command',
    pattern: '/start',
    reply_text: '你好 {first_name}！欢迎使用 {bot_name}，请点击下方按钮或直接留言咨询。',
    photo_url: '',
    auto_tag: '',
    react_emoji: '',
    parse_mode: 'html',
    inline_buttons: [],
    reply_keyboard: [],
    chat_scope: 'all',
    cooldown_secs: 0,
    reply_to_trigger: false,
    auto_delete_after_mins: 0,
    edit_in_place: false,
    callback_toast: '',
    message_effect_id: '',
    enabled: true,
    hit_count: 0,
  })
}

function addStarterMenuRules() {
  resetBotRuleFilters()
  editRules.value.push(
    {
      id: `rule_start_${Date.now()}`,
      match_type: 'command',
      pattern: '/start',
      reply_text: '<b>你好 {first_name} 👋</b>\n欢迎来到 <b>{bot_name}</b>！请选择您需要了解的内容：',
      parse_mode: 'html',
      inline_buttons: [
        [
          { text: '💎 产品报价', url: '', callback_data: 'menu_price' },
          { text: '💬 联系客服', url: 'https://t.me/telegram', callback_data: '' },
        ],
      ],
      message_effect_id: '5046509860389126442',
      enabled: true,
      hit_count: 0,
    },
    {
      id: `rule_cb_${Date.now() + 1}`,
      match_type: 'callback',
      pattern: 'menu_price',
      reply_text: '<b>💎 套餐报价说明</b>\n• 标准版：请按需填写\n• 企业版：支持多账号与专属支持\n\n如需开通请直接回复您的需求！',
      parse_mode: 'html',
      inline_buttons: [],
      edit_in_place: true,
      callback_toast: '✅ 已切换至套餐报价说明',
      enabled: true,
      hit_count: 0,
    },
  )
  toast('已追加 /start 欢迎菜单与按钮回调示例规则，点击「保存全部规则」生效', 'info')
}

function createDeepLinkWelcomeRule() {
  const payload = cleanDeepLinkPayload.value || 'promo'
  const pattern = `/start ${payload}`
  const existing = editRules.value.find(
    (r) => r.match_type === 'command' && r.pattern.trim().toLowerCase() === pattern.toLowerCase(),
  )
  activeSubTab.value = 'autoreply'
  autoReplySection.value = 'rules'
  resetBotRuleFilters()
  if (existing) {
    expandedRuleIds.value = new Set([...expandedRuleIds.value, existing.id])
    toast(`已存在渠道规则「${pattern}」，已为您定位到自动回复规则页`, 'info')
    return
  }
  const newId = `rule_dl_${Date.now()}_${Math.random().toString(36).slice(2, 6)}`
  editRules.value.push({
    id: newId,
    match_type: 'command',
    pattern,
    reply_text: `🎉 <b>欢迎 {first_name}！</b>\n您已通过专属渠道 <code>#{start_param}</code> 进入 <b>{bot_name}</b>，请领取您的专属福利：`,
    photo_url: '',
    auto_tag: payload.slice(0, 24),
    react_emoji: '',
    parse_mode: 'html',
    inline_buttons: [
      [
        {
          text: '📋 一键复制专属优惠码',
          url: '',
          callback_data: '',
          web_app_url: '',
          copy_text: 'VIP-{start_param}',
        },
      ],
    ],
    reply_keyboard: [],
    chat_scope: 'private',
    cooldown_secs: 0,
    reply_to_trigger: false,
    auto_delete_after_mins: 0,
    edit_in_place: false,
    callback_toast: '',
    message_effect_id: '5046509860389126442',
    enabled: true,
    hit_count: 0,
  })
  expandedRuleIds.value = new Set([...expandedRuleIds.value, newId])
  toast(`已生成深链渠道规则「${pattern}」（含自动打标与动态复制码），点击「保存全部规则」生效`, 'success')
}

type BotInlineBtnKind = 'url' | 'callback' | 'web_app' | 'copy_text'
const botBtnKindOverride = new WeakMap<BotInlineButton, BotInlineBtnKind>()
const botBtnUiTick = ref(0)
const BOT_INLINE_BTN_KIND_OPTIONS: { value: BotInlineBtnKind; label: string }[] = [
  { value: 'url', label: '外链 URL' },
  { value: 'callback', label: '回调触发' },
  { value: 'web_app', label: 'Mini App' },
  { value: 'copy_text', label: '一键复制' },
]

function botBtnKind(btn: BotInlineButton): BotInlineBtnKind {
  void botBtnUiTick.value
  if (btn.web_app_url?.trim()) return 'web_app'
  if (btn.copy_text?.trim()) return 'copy_text'
  if (btn.callback_data?.trim()) return 'callback'
  if (btn.url?.trim()) return 'url'
  return botBtnKindOverride.get(btn) || 'url'
}

function setBotBtnKind(btn: BotInlineButton, kind: BotInlineBtnKind) {
  const prevVal = botBtnValue(btn)
  btn.url = ''
  btn.callback_data = ''
  btn.web_app_url = ''
  btn.copy_text = ''
  botBtnKindOverride.set(btn, kind)
  if (kind === 'url' && /^https?:\/\/|^tg:\/\//i.test(prevVal)) btn.url = prevVal
  else if (kind === 'web_app' && /^https:\/\//i.test(prevVal)) btn.web_app_url = prevVal
  botBtnUiTick.value += 1
}

function botBtnValue(btn: BotInlineButton): string {
  const k = botBtnKind(btn)
  if (k === 'web_app') return btn.web_app_url || ''
  if (k === 'copy_text') return btn.copy_text || ''
  if (k === 'callback') return btn.callback_data || ''
  return btn.url || ''
}

function setBotBtnValue(btn: BotInlineButton, val: string) {
  const k = botBtnKind(btn)
  btn.url = ''
  btn.callback_data = ''
  btn.web_app_url = ''
  btn.copy_text = ''
  if (k === 'web_app') btn.web_app_url = val
  else if (k === 'copy_text') btn.copy_text = val
  else if (k === 'callback') btn.callback_data = val
  else btn.url = val
}

function botBtnPlaceholder(btn: BotInlineButton): string {
  const k = botBtnKind(btn)
  if (k === 'web_app') return 'Mini App 链接 https://...'
  if (k === 'copy_text') return '点击一键复制的文本（如优惠码 / 钱包地址）'
  if (k === 'callback') return '回调 ID（匹配 callback 自动回复规则）'
  return '跳转链接 https://... 或 tg://...'
}

function formatBotBtnBadge(btn: BotInlineButton): string {
  if (btn.web_app_url?.trim()) return `${btn.text} [App]`
  if (btn.copy_text?.trim()) return `${btn.text} [复制]`
  if (btn.url?.trim()) return `${btn.text} ↗`
  return `${btn.text} [${btn.callback_data}]`
}

function addButtonRowTo(rows: BotInlineButton[][]) {
  if (rows.length >= 8) return
  rows.push([{ text: '', url: '', callback_data: '', web_app_url: '', copy_text: '' }])
}

function addButtonToRow(row: BotInlineButton[]) {
  if (row.length >= 4) return
  row.push({ text: '', url: '', callback_data: '', web_app_url: '', copy_text: '' })
}

function addInlineArticle() {
  if (editInlineArticles.value.length >= 50) return
  editInlineArticles.value.push({
    id: `art_${Date.now()}_${editInlineArticles.value.length}`,
    title: '',
    description: '',
    keywords: '',
    message_text: '',
    parse_mode: 'html',
    thumb_url: '',
    inline_buttons: [],
    enabled: true,
  })
}

function fillSampleInlineArticle() {
  const uname = selectedBot.value?.username || 'your_bot'
  editInlineArticles.value.push({
    id: `art_sample_${Date.now()}`,
    title: '🎁 官方套餐与优惠卡片',
    description: '一键转发到任意群聊或私聊，附带直达官网按钮',
    keywords: '价格,报价,vip,套餐,price',
    message_text: `<b>🔥 限时官方方案</b>\n嗨 {first_name}，点击下方按钮查看实时套餐与自助开通！`,
    parse_mode: 'html',
    thumb_url: '',
    inline_buttons: [[{ text: '🚀 立即打开机器人', url: `https://t.me/${uname}`, callback_data: '' }]],
    enabled: true,
  })
}

async function saveAutoReplyConfig() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  busyAction.value = 'autoreply'
  try {
    const res = await api.updateBot(bot.id, {
      auto_replies: sanitizeBotRulesForSubmit(editRules.value),
      inline_articles: editInlineArticles.value,
      ai_fallback_enabled: aiFallbackEnabled.value,
      ai_prompt: aiPromptInput.value.trim(),
      kb_categories: parseTagsCsv(kbCategoriesText.value),
      auto_approve_join_requests: autoApproveJoinRequests.value,
      join_request_welcome_text: joinRequestWelcomeText.value.trim(),
      join_request_welcome_photo_url: joinRequestWelcomePhotoUrl.value.trim(),
      join_request_welcome_buttons: joinRequestWelcomeButtons.value,
      join_request_auto_crm: joinRequestAutoCrm.value,
      group_welcome_enabled: groupWelcomeEnabled.value,
      group_welcome_text: groupWelcomeText.value.trim(),
      group_welcome_photo_url: groupWelcomePhotoUrl.value.trim(),
      group_welcome_buttons: groupWelcomeButtons.value,
      group_welcome_auto_delete_mins: Math.min(60, Math.max(0, Math.floor(Number(groupWelcomeAutoDeleteMins.value) || 0))),
      group_delete_service_messages: groupDeleteServiceMessages.value,
      group_antispam_enabled: groupAntispamEnabled.value,
      group_antispam_block_links: groupAntispamBlockLinks.value,
      group_antispam_whitelist_domains: parseAntispamWhitelist(),
      group_antispam_block_forwards: groupAntispamBlockForwards.value,
      group_antispam_keywords: parseAntispamKeywords(),
      group_antispam_action: groupAntispamAction.value,
      group_antispam_warn_text: groupAntispamWarnText.value.trim(),
      group_antispam_warn_auto_delete_mins: Math.min(60, Math.max(0, Math.floor(Number(groupAntispamWarnAutoDeleteMins.value) || 0))),
      group_antiflood_max_msgs: Math.min(30, Math.max(0, Math.floor(Number(groupAntifloodMaxMsgs.value) || 0))),
      group_captcha_enabled: groupCaptchaEnabled.value,
      group_captcha_timeout_mins: Math.min(15, Math.max(1, Math.floor(Number(groupCaptchaTimeoutMins.value) || 5))),
      group_captcha_prompt: groupCaptchaPrompt.value.trim(),
      force_sub_enabled: forceSubEnabled.value,
      force_sub_chat_id: forceSubChatId.value.trim(),
      force_sub_invite_url: forceSubInviteUrl.value.trim(),
      force_sub_prompt: forceSubPrompt.value.trim(),
      stars_fulfillment_text: starsFulfillmentText.value.trim(),
      stars_fulfillment_buttons: starsFulfillmentButtons.value,
      stars_auto_crm: starsAutoCrm.value,
      admin_forward_mode: adminForwardMode.value,
      admin_forward_chat_id: adminForwardChatId.value.trim(),
      persistent_keyboard: parseReplyKeyboardText(persistentKeyboardText.value),
      persistent_keyboard_placeholder: persistentKeyboardPlaceholder.value.trim(),
      channel_auto_buttons_enabled: channelAutoButtonsEnabled.value,
      channel_auto_buttons: channelAutoButtons.value,
      channel_auto_react_emoji: channelAutoReactEmoji.value.trim(),
      duty_active_start: dutyActiveStart.value.trim(),
      duty_active_end: dutyActiveEnd.value.trim(),
      off_hours_reply_text: offHoursReplyText.value.trim(),
      off_hours_cooldown_mins: Math.min(1440, Math.max(0, Math.floor(Number(offHoursCooldownMins.value) || 0))),
    })
    replaceBotInList(res.bot)
    if (selectedBotId.value === res.bot.id) hydrateEditorFromBot(res.bot)
    toast(
      bot.polling_running
        ? '已保存全部自动化规则、入群漏斗与内联卡片并实时热生效'
        : '已保存自动化规则、欢迎漏斗与内联卡片（请记得开启「长轮询托管」使规则运行）',
      'success',
    )
  } catch (e: any) {
    toast(e?.message || '保存自动回复规则失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function runRuleSandboxTest() {
  const bot = selectedBot.value
  const input = sandboxText.value.trim()
  if (!bot || sandboxTesting.value) return
  if (sandboxMode.value !== 'inline' && sandboxMode.value !== 'antispam' && !input) return
  const reqBotId = bot.id
  sandboxTesting.value = true
  try {
    if (sandboxMode.value === 'antispam') {
      const res = await api.testBotRule(reqBotId, {
        text: input,
        is_antispam: true,
        is_forwarded: sandboxIsForwarded.value,
        antispam_enabled_override: groupAntispamEnabled.value,
        antispam_block_links_override: groupAntispamBlockLinks.value,
        antispam_whitelist_domains_override: parseAntispamWhitelist(),
        antispam_block_forwards_override: groupAntispamBlockForwards.value,
        antispam_keywords_override: parseAntispamKeywords(),
        antispam_action_override: groupAntispamAction.value,
        antispam_warn_text_override: groupAntispamWarnText.value.trim(),
      })
      if (selectedBotId.value !== reqBotId) return
      sandboxOutcome.value = null
      sandboxInlineResults.value = null
      sandboxAntispamResult.value = res.antispam_result || null
    } else if (sandboxMode.value === 'inline') {
      const res = await api.testBotRule(reqBotId, {
        text: input,
        is_inline_query: true,
        inline_articles_override: editInlineArticles.value,
      })
      if (selectedBotId.value !== reqBotId) return
      sandboxOutcome.value = null
      sandboxAntispamResult.value = null
      sandboxInlineResults.value = res.inline_results || []
    } else {
      const res = await api.testBotRule(reqBotId, {
        text: input,
        is_callback: sandboxMode.value === 'callback',
        chat_type: sandboxChatType.value,
        rules_override: sanitizeBotRulesForSubmit(editRules.value),
        ai_fallback_override: aiFallbackEnabled.value,
      })
      if (selectedBotId.value !== reqBotId) return
      sandboxInlineResults.value = null
      sandboxAntispamResult.value = null
      sandboxOutcome.value = res.result || null
    }
  } catch (e: any) {
    if (selectedBotId.value === reqBotId) {
      toast(e?.message || '模拟测试失败', 'error')
    }
  } finally {
    sandboxTesting.value = false
  }
}

// 自动化蓝图 JSON 导出 / 导入
function exportBotBlueprintJson() {
  const bot = selectedBot.value
  if (!bot) return
  const payload = {
    schema: 'tghub-bot-blueprint',
    version: 1,
    exported_at: new Date().toISOString(),
    source_bot: bot.username ? `@${bot.username}` : bot.name,
    commands: editCommands.value,
    auto_replies: editRules.value.map((r) => ({ ...r, hit_count: 0 })),
    inline_articles: editInlineArticles.value,
    ai_fallback_enabled: aiFallbackEnabled.value,
    ai_prompt: aiPromptInput.value,
    kb_categories: parseTagsCsv(kbCategoriesText.value),
    auto_approve_join_requests: autoApproveJoinRequests.value,
    join_request_welcome_text: joinRequestWelcomeText.value,
    join_request_welcome_photo_url: joinRequestWelcomePhotoUrl.value,
    join_request_welcome_buttons: joinRequestWelcomeButtons.value,
    join_request_auto_crm: joinRequestAutoCrm.value,
    group_welcome_enabled: groupWelcomeEnabled.value,
    group_welcome_text: groupWelcomeText.value,
    group_welcome_photo_url: groupWelcomePhotoUrl.value,
    group_welcome_buttons: groupWelcomeButtons.value,
    group_welcome_auto_delete_mins: clampBotInt(groupWelcomeAutoDeleteMins.value, 0, 0, 60),
    group_delete_service_messages: groupDeleteServiceMessages.value,
    group_antispam_enabled: groupAntispamEnabled.value,
    group_antispam_block_links: groupAntispamBlockLinks.value,
    group_antispam_whitelist_domains: parseAntispamWhitelist(),
    group_antispam_block_forwards: groupAntispamBlockForwards.value,
    group_antispam_keywords: parseAntispamKeywords(),
    group_antispam_action: groupAntispamAction.value,
    group_antispam_warn_text: groupAntispamWarnText.value,
    group_antispam_warn_auto_delete_mins: clampBotInt(groupAntispamWarnAutoDeleteMins.value, 0, 0, 60),
    group_antiflood_max_msgs: clampBotInt(groupAntifloodMaxMsgs.value, 0, 0, 30),
    group_captcha_enabled: groupCaptchaEnabled.value,
    group_captcha_timeout_mins: clampBotInt(groupCaptchaTimeoutMins.value, 5, 1, 15),
    group_captcha_prompt: groupCaptchaPrompt.value,
    force_sub_enabled: forceSubEnabled.value,
    force_sub_chat_id: forceSubChatId.value,
    force_sub_invite_url: forceSubInviteUrl.value,
    force_sub_prompt: forceSubPrompt.value,
    stars_fulfillment_text: starsFulfillmentText.value,
    stars_fulfillment_buttons: starsFulfillmentButtons.value,
    stars_auto_crm: starsAutoCrm.value,
    admin_forward_mode: adminForwardMode.value,
    admin_forward_chat_id: adminForwardChatId.value,
    persistent_keyboard: parseReplyKeyboardText(persistentKeyboardText.value),
    persistent_keyboard_placeholder: persistentKeyboardPlaceholder.value.trim(),
    channel_auto_buttons_enabled: channelAutoButtonsEnabled.value,
    channel_auto_buttons: channelAutoButtons.value,
    channel_auto_react_emoji: channelAutoReactEmoji.value.trim(),
    duty_active_start: dutyActiveStart.value.trim(),
    duty_active_end: dutyActiveEnd.value.trim(),
    off_hours_reply_text: offHoursReplyText.value.trim(),
    off_hours_cooldown_mins: Math.min(1440, Math.max(0, Math.floor(Number(offHoursCooldownMins.value) || 0))),
  }
  const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `asp-bot-blueprint-${bot.username || bot.id.slice(0, 8)}.json`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast('已导出 Bot 自动化蓝图 JSON（含命令、自动回复规则与 AI 设定）', 'success')
}

async function onImportBotBlueprintJson(ev: Event) {
  const input = ev.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (!f) return
  try {
    const raw = await f.text()
    const parsed = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object') {
      return toast('蓝图 JSON 格式无效', 'error')
    }
    let importedRules = 0
    if (Array.isArray(parsed.auto_replies)) {
      editRules.value = parsed.auto_replies.map((r: any, idx: number) => ({
        id: `imp_${Date.now()}_${idx}`,
        match_type: ['command', 'callback', 'contains', 'exact', 'regex', 'fallback'].includes(r?.match_type)
          ? r.match_type
          : 'contains',
        pattern: String(r?.pattern ?? ''),
        reply_text: String(r?.reply_text ?? ''),
        photo_url: String(r?.photo_url ?? ''),
        auto_tag: String(r?.auto_tag ?? ''),
        react_emoji: String(r?.react_emoji ?? ''),
        parse_mode: ['html', 'markdown', 'plain'].includes(r?.parse_mode) ? r.parse_mode : 'html',
        inline_buttons: Array.isArray(r?.inline_buttons) ? r.inline_buttons : [],
        reply_keyboard: Array.isArray(r?.reply_keyboard)
          ? r.reply_keyboard.map((row: any) => (Array.isArray(row) ? row.map(String) : []))
          : [],
        chat_scope: ['all', 'private', 'group'].includes(r?.chat_scope) ? r.chat_scope : 'all',
        cooldown_secs: Math.max(0, Math.min(86400, Math.floor(Number(r?.cooldown_secs || 0)))),
        reply_to_trigger: Boolean(r?.reply_to_trigger),
        auto_delete_after_mins: Math.max(0, Math.min(60, Math.floor(Number(r?.auto_delete_after_mins || 0)))),
        edit_in_place: Boolean(r?.edit_in_place),
        callback_toast: String(r?.callback_toast ?? ''),
        message_effect_id: String(r?.message_effect_id ?? ''),
        enabled: r?.enabled !== false,
        hit_count: 0,
      }))
      importedRules = editRules.value.length
    }
    if (typeof parsed.ai_fallback_enabled === 'boolean') {
      aiFallbackEnabled.value = parsed.ai_fallback_enabled
    }
    if (typeof parsed.ai_prompt === 'string') {
      aiPromptInput.value = parsed.ai_prompt
    }
    if (Array.isArray(parsed.kb_categories)) {
      kbCategoriesText.value = parsed.kb_categories.map(String).join(', ')
    }
    if (typeof parsed.auto_approve_join_requests === 'boolean') {
      autoApproveJoinRequests.value = parsed.auto_approve_join_requests
    }
    if (typeof parsed.join_request_welcome_text === 'string') {
      joinRequestWelcomeText.value = parsed.join_request_welcome_text
    }
    if (typeof parsed.join_request_welcome_photo_url === 'string') {
      joinRequestWelcomePhotoUrl.value = parsed.join_request_welcome_photo_url
    }
    if (Array.isArray(parsed.join_request_welcome_buttons)) {
      joinRequestWelcomeButtons.value = parsed.join_request_welcome_buttons
    }
    if (typeof parsed.join_request_auto_crm === 'boolean') {
      joinRequestAutoCrm.value = parsed.join_request_auto_crm
    }
    if (typeof parsed.group_welcome_enabled === 'boolean') {
      groupWelcomeEnabled.value = parsed.group_welcome_enabled
    }
    if (typeof parsed.group_welcome_text === 'string') {
      groupWelcomeText.value = parsed.group_welcome_text
    }
    if (typeof parsed.group_welcome_photo_url === 'string') {
      groupWelcomePhotoUrl.value = parsed.group_welcome_photo_url
    }
    if (typeof parsed.group_welcome_auto_delete_mins === 'number') {
      groupWelcomeAutoDeleteMins.value = Math.min(60, Math.max(0, Math.floor(parsed.group_welcome_auto_delete_mins)))
    }
    if (typeof parsed.group_delete_service_messages === 'boolean') {
      groupDeleteServiceMessages.value = parsed.group_delete_service_messages
    }
    if (Array.isArray(parsed.group_welcome_buttons)) {
      groupWelcomeButtons.value = parsed.group_welcome_buttons
    }
    if (Array.isArray(parsed.inline_articles)) {
      editInlineArticles.value = parsed.inline_articles.map((a: any, idx: number) => ({
        id: `art_imp_${Date.now()}_${idx}`,
        title: String(a?.title ?? ''),
        description: String(a?.description ?? ''),
        keywords: String(a?.keywords ?? ''),
        message_text: String(a?.message_text ?? ''),
        parse_mode: ['html', 'markdown', 'plain'].includes(a?.parse_mode) ? a.parse_mode : 'html',
        thumb_url: String(a?.thumb_url ?? ''),
        inline_buttons: Array.isArray(a?.inline_buttons) ? a.inline_buttons : [],
        enabled: a?.enabled !== false,
      }))
    }
    if (typeof parsed.group_antispam_enabled === 'boolean') {
      groupAntispamEnabled.value = parsed.group_antispam_enabled
    }
    if (typeof parsed.group_antispam_block_links === 'boolean') {
      groupAntispamBlockLinks.value = parsed.group_antispam_block_links
    }
    if (Array.isArray(parsed.group_antispam_whitelist_domains)) {
      groupAntispamWhitelistText.value = parsed.group_antispam_whitelist_domains.map(String).join('\n')
    }
    if (typeof parsed.group_antispam_block_forwards === 'boolean') {
      groupAntispamBlockForwards.value = parsed.group_antispam_block_forwards
    }
    if (Array.isArray(parsed.group_antispam_keywords)) {
      groupAntispamKeywordsText.value = parsed.group_antispam_keywords.map(String).join('\n')
    }
    if (
      typeof parsed.group_antispam_action === 'string' &&
      ['delete', 'delete_mute_1h', 'delete_mute_24h', 'delete_ban'].includes(parsed.group_antispam_action)
    ) {
      groupAntispamAction.value = parsed.group_antispam_action
    }
    if (typeof parsed.group_antispam_warn_text === 'string') {
      groupAntispamWarnText.value = parsed.group_antispam_warn_text
    }
    if (typeof parsed.group_antispam_warn_auto_delete_mins === 'number') {
      groupAntispamWarnAutoDeleteMins.value = Math.min(60, Math.max(0, Math.floor(parsed.group_antispam_warn_auto_delete_mins)))
    }
    if (typeof parsed.group_antiflood_max_msgs === 'number') {
      groupAntifloodMaxMsgs.value = Math.min(30, Math.max(0, Math.floor(parsed.group_antiflood_max_msgs)))
    }
    if (typeof parsed.group_captcha_enabled === 'boolean') {
      groupCaptchaEnabled.value = parsed.group_captcha_enabled
    }
    if (typeof parsed.group_captcha_timeout_mins === 'number') {
      groupCaptchaTimeoutMins.value = Math.min(15, Math.max(1, Math.floor(parsed.group_captcha_timeout_mins)))
    }
    if (typeof parsed.group_captcha_prompt === 'string') {
      groupCaptchaPrompt.value = parsed.group_captcha_prompt
    }
    if (typeof parsed.force_sub_enabled === 'boolean') {
      forceSubEnabled.value = parsed.force_sub_enabled
    }
    if (typeof parsed.force_sub_chat_id === 'string') {
      forceSubChatId.value = parsed.force_sub_chat_id
    }
    if (typeof parsed.force_sub_invite_url === 'string') {
      forceSubInviteUrl.value = parsed.force_sub_invite_url
    }
    if (typeof parsed.force_sub_prompt === 'string') {
      forceSubPrompt.value = parsed.force_sub_prompt
    }
    if (typeof parsed.stars_fulfillment_text === 'string') {
      starsFulfillmentText.value = parsed.stars_fulfillment_text
    }
    if (Array.isArray(parsed.stars_fulfillment_buttons)) {
      starsFulfillmentButtons.value = parsed.stars_fulfillment_buttons
    }
    if (typeof parsed.stars_auto_crm === 'boolean') {
      starsAutoCrm.value = parsed.stars_auto_crm
    }
    if (
      typeof parsed.admin_forward_mode === 'string' &&
      ['off', 'unmatched', 'all'].includes(parsed.admin_forward_mode)
    ) {
      adminForwardMode.value = parsed.admin_forward_mode
    }
    if (typeof parsed.admin_forward_chat_id === 'string') {
      adminForwardChatId.value = parsed.admin_forward_chat_id
    }
    if (Array.isArray(parsed.persistent_keyboard)) {
      persistentKeyboardText.value = formatReplyKeyboardText(parsed.persistent_keyboard)
    }
    if (typeof parsed.persistent_keyboard_placeholder === 'string') {
      persistentKeyboardPlaceholder.value = parsed.persistent_keyboard_placeholder
    }
    if (typeof parsed.channel_auto_buttons_enabled === 'boolean') {
      channelAutoButtonsEnabled.value = parsed.channel_auto_buttons_enabled
    }
    if (Array.isArray(parsed.channel_auto_buttons)) {
      channelAutoButtons.value = parsed.channel_auto_buttons
    }
    if (typeof parsed.channel_auto_react_emoji === 'string') {
      channelAutoReactEmoji.value = parsed.channel_auto_react_emoji
    }
    if (typeof parsed.duty_active_start === 'string') {
      dutyActiveStart.value = parsed.duty_active_start
    }
    if (typeof parsed.duty_active_end === 'string') {
      dutyActiveEnd.value = parsed.duty_active_end
    }
    if (typeof parsed.off_hours_reply_text === 'string') {
      offHoursReplyText.value = parsed.off_hours_reply_text
    }
    if (typeof parsed.off_hours_cooldown_mins === 'number') {
      offHoursCooldownMins.value = Math.min(1440, Math.max(0, Math.floor(parsed.off_hours_cooldown_mins)))
    }
    let importedCmds = 0
    if (Array.isArray(parsed.commands)) {
      editCommands.value = parsed.commands
        .filter((c: any) => c && typeof c.command === 'string')
        .map((c: any) => ({ command: String(c.command), description: String(c.description ?? '') }))
      importedCmds = editCommands.value.length
    }
    toast(
      `已载入蓝图：${importedRules} 条自动回复规则 / ${importedCmds} 条命令，请点击「保存全部规则」生效`,
      'success',
    )
  } catch (e: any) {
    toast(e?.message || '解析蓝图 JSON 失败', 'error')
  }
}

// 跨 Bot 矩阵协同广播弹窗
function openMatrixBroadcastModal() {
  if (bots.value.length === 0) return toast('请先添加至少一个 Telegram Bot', 'info')
  const withTargets = filteredBots.value.filter((b) => (b.active_subscriber_count || 0) > 0)
  matrixSelectedBotIds.value = new Set(
    (withTargets.length > 0 ? withTargets : filteredBots.value).map((b) => b.id),
  )
  matrixReport.value = null
  matrixModalOpen.value = true
}

const matrixSelectedStats = computed(() => {
  const cap = Math.max(1, Math.min(5000, Number(matrixMaxPerBot.value) || 200))
  let rawActive = 0
  let cappedActive = 0
  let zeroActiveCount = 0
  let abnormalCount = 0
  for (const b of bots.value) {
    if (!matrixSelectedBotIds.value.has(b.id)) continue
    const active = Math.max(0, Number(b.active_subscriber_count || 0))
    rawActive += active
    cappedActive += Math.min(active, cap)
    if (active === 0) zeroActiveCount += 1
    if (b.status !== '正常') abnormalCount += 1
  }
  return {
    selectedCount: matrixSelectedBotIds.value.size,
    rawActive,
    cappedActive,
    zeroActiveCount,
    abnormalCount,
  }
})

function selectHealthyActiveMatrixBots() {
  const eligible = bots.value.filter(
    (b) => b.status === '正常' && (b.active_subscriber_count || 0) > 0,
  )
  if (eligible.length === 0) {
    return toast('当前没有状态正常且拥有活跃受众的 Bot', 'info')
  }
  matrixSelectedBotIds.value = new Set(eligible.map((b) => b.id))
  toast(`已仅选 ${eligible.length} 个状态正常且有活跃受众的 Bot`, 'success')
}

function toggleMatrixBot(id: string) {
  const next = new Set(matrixSelectedBotIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  matrixSelectedBotIds.value = next
}

function selectMatrixBotsByTag(tag: string) {
  const t = tag.trim().toLowerCase()
  const matched = bots.value.filter((b) => (b.tags || []).some((x) => x.toLowerCase() === t))
  if (matched.length === 0) return
  const next = new Set(matrixSelectedBotIds.value)
  const allSelected = matched.every((b) => next.has(b.id))
  for (const b of matched) {
    if (allSelected) next.delete(b.id)
    else next.add(b.id)
  }
  matrixSelectedBotIds.value = next
}

async function submitMatrixBroadcast() {
  if (matrixSending.value) return
  const ids = Array.from(matrixSelectedBotIds.value)
  if (ids.length === 0) return toast('请至少勾选一个参与广播的 Bot', 'error')
  if (!matrixText.value.trim() && !matrixPhotoUrl.value.trim()) {
    return toast('请输入协同广播文案或配图 URL', 'error')
  }
  const delayMs = clampBotInt(matrixDelayMs.value, 80, 50, 5000)
  const maxPerBot = clampBotInt(matrixMaxPerBot.value, 200, 1, 5000)
  const autoDelMins = clampBotInt(matrixAutoDeleteMins.value, 0, 0, 1440)
  matrixSending.value = true
  try {
    const ok = await askConfirm({
      title: `确认启动 ${ids.length} 个 Bot 协同广播`,
      message: `即将向所选 ${ids.length} 个 Bot 下的活跃目标统一推送活动消息（每 Bot 最多 ${maxPerBot} 个目标，间隔 ${delayMs}ms）。确定执行？`,
      confirmText: `立即协同广播 (${ids.length} Bot)`,
    })
    if (!ok) return
    matrixReport.value = null
    const res = await api.matrixBroadcastBots({
      bot_ids: ids,
      scope: matrixScope.value,
      campaign_filter: matrixCampaignFilter.value.trim() || undefined,
      tag_filter: matrixTagFilter.value.trim() || undefined,
      text: matrixText.value,
      parse_mode: matrixParseMode.value,
      photo_url: matrixPhotoUrl.value.trim() || undefined,
      inline_buttons: matrixKeyboardMode.value === 'none' ? matrixButtons.value : [],
      keyboard_mode: matrixKeyboardMode.value !== 'none' ? matrixKeyboardMode.value : undefined,
      disable_web_page_preview: matrixDisablePreview.value,
      disable_notification: matrixSilent.value,
      protect_content: matrixProtectContent.value,
      has_spoiler: matrixPhotoUrl.value.trim() ? matrixHasSpoiler.value : false,
      message_effect_id: matrixMessageEffectId.value || undefined,
      pin_after_send: matrixPinAfter.value,
      auto_delete_after_mins: autoDelMins || undefined,
      delay_ms: delayMs,
      max_targets_per_bot: maxPerBot,
      dedup_across_bots: matrixDedupAcrossBots.value,
    })
    matrixReport.value = res
    toast(
      `多 Bot 协同广播完成：${res.bots_targeted} 个 Bot · 成功 ${res.sent} / 失败 ${res.failed}`,
      res.sent > 0 ? 'success' : 'error',
    )
    await loadBots(true, false)
    if (selectedBotId.value) void loadSubscribers(selectedBotId.value)
  } catch (e: any) {
    toast(e?.message || '跨 Bot 协同广播失败', 'error')
  } finally {
    matrixSending.value = false
  }
}

async function saveSingleBotBroadcastAsSchedule() {
  const bot = selectedBot.value
  if (!bot || singleSchedSaving.value) return
  if (localPhotoFile.value || localDocFile.value) {
    return toast('定时广播暂不支持本地临时文件，请改填公网 https:// 配图 URL', 'error')
  }
  if (!sendText.value.trim() && !sendPhotoUrl.value.trim()) {
    return toast('请输入广播文案或公网配图 URL', 'error')
  }
  if (singleSchedKind.value === 'daily' && !singleSchedDailyTime.value.trim()) {
    return toast('请选择每日执行时刻', 'error')
  }
  if (singleSchedKind.value === 'once') {
    if (!singleSchedRunAt.value.trim()) {
      return toast('请选择单次执行时间', 'error')
    }
    const ts = new Date(singleSchedRunAt.value).getTime()
    if (!Number.isFinite(ts) || ts <= Date.now()) {
      return toast('单次定时广播的执行时间必须晚于当前时间', 'error')
    }
  }
  const planName =
    singleSchedName.value.trim() ||
    `@${bot.username || bot.name} 定时广播${broadcastTagFilter.value ? ` (#${broadcastTagFilter.value})` : ''}`
  singleSchedSaving.value = true
  try {
    await api.saveSchedule({
      name: planName,
      job_type: 'bot_broadcast',
      schedule_kind: singleSchedKind.value,
      daily_time: singleSchedKind.value === 'daily' ? singleSchedDailyTime.value : '',
      run_at: singleSchedKind.value === 'once' ? singleSchedRunAt.value.replace('T', ' ') : '',
      enabled: true,
      payload: {
        bot_ids: [bot.id],
        bot_tags: [],
        scope: broadcastScope.value,
        campaign_filter: broadcastCampaignFilter.value.trim() || null,
        tag_filter: broadcastTagFilter.value.trim() || null,
        text: sendText.value,
        parse_mode: sendParseMode.value,
        photo_url: sendPhotoUrl.value.trim() || null,
        inline_buttons: sendKeyboardMode.value === 'none' ? sendButtons.value : [],
        keyboard_mode: sendKeyboardMode.value !== 'none' ? sendKeyboardMode.value : '',
        disable_web_page_preview: sendDisablePreview.value,
        disable_notification: sendSilent.value,
        protect_content: sendProtectContent.value,
        has_spoiler: sendPhotoUrl.value.trim() ? sendHasSpoiler.value : false,
        message_effect_id: sendMessageEffectId.value || null,
        pin_after_send: sendPinAfter.value,
        auto_delete_after_mins: clampBotInt(sendAutoDeleteMins.value, 0, 0, 1440) || null,
        delay_ms: clampBotInt(broadcastDelayMs.value, 80, 50, 5000),
        max_targets_per_bot: 5000,
      },
    })
    await refreshSchedules()
    singleSchedOpen.value = false
    singleSchedName.value = ''
    toast(`已创建定时广播计划「${planName}」（可在「任务与定时」随时编辑/试跑）`, 'success')
  } catch (e: any) {
    toast(e?.message || '保存定时广播计划失败', 'error')
  } finally {
    singleSchedSaving.value = false
  }
}

async function saveMatrixBroadcastAsSchedule() {
  if (matrixSavingSched.value) return
  const ids = Array.from(matrixSelectedBotIds.value)
  if (ids.length === 0) return toast('请至少勾选一个参与定时广播的 Bot', 'error')
  if (!matrixText.value.trim() && !matrixPhotoUrl.value.trim()) {
    return toast('请输入广播文案或配图 URL', 'error')
  }
  if (matrixSchedKind.value === 'daily' && !matrixSchedDailyTime.value.trim()) {
    return toast('请选择每日触发时刻', 'error')
  }
  if (matrixSchedKind.value === 'once') {
    if (!matrixSchedRunAt.value.trim()) {
      return toast('请选择单次执行时间', 'error')
    }
    const ts = new Date(matrixSchedRunAt.value).getTime()
    if (!Number.isFinite(ts) || ts <= Date.now()) {
      return toast('单次定时广播的执行时间必须晚于当前时间', 'error')
    }
  }
  const planName =
    matrixSchedName.value.trim() ||
    `多 Bot 定时广播 (${ids.length} Bot)`
  matrixSavingSched.value = true
  try {
    await api.saveSchedule({
      name: planName,
      job_type: 'bot_broadcast',
      schedule_kind: matrixSchedKind.value,
      daily_time: matrixSchedKind.value === 'daily' ? matrixSchedDailyTime.value : '',
      run_at: matrixSchedKind.value === 'once' ? matrixSchedRunAt.value.replace('T', ' ') : '',
      enabled: true,
      payload: {
        bot_ids: ids,
        bot_tags: [],
        scope: matrixScope.value,
        campaign_filter: matrixCampaignFilter.value.trim() || null,
        tag_filter: matrixTagFilter.value.trim() || null,
        text: matrixText.value,
        parse_mode: matrixParseMode.value,
        photo_url: matrixPhotoUrl.value.trim() || null,
        inline_buttons: matrixKeyboardMode.value === 'none' ? matrixButtons.value : [],
        keyboard_mode: matrixKeyboardMode.value !== 'none' ? matrixKeyboardMode.value : '',
        disable_web_page_preview: matrixDisablePreview.value,
        disable_notification: matrixSilent.value,
        protect_content: matrixProtectContent.value,
        has_spoiler: matrixPhotoUrl.value.trim() ? matrixHasSpoiler.value : false,
        message_effect_id: matrixMessageEffectId.value || null,
        pin_after_send: matrixPinAfter.value,
        auto_delete_after_mins: clampBotInt(matrixAutoDeleteMins.value, 0, 0, 1440) || null,
        delay_ms: clampBotInt(matrixDelayMs.value, 80, 50, 5000),
        max_targets_per_bot: clampBotInt(matrixMaxPerBot.value, 200, 1, 5000),
        dedup_across_bots: matrixDedupAcrossBots.value,
      },
    })
    await refreshSchedules()
    matrixSaveAsSchedule.value = false
    toast(`已创建定时 Bot 广播计划「${planName}」（可在任务中心 → 定时计划管理与试跑）`, 'success')
  } catch (e: any) {
    toast(e?.message || '创建定时 Bot 广播计划失败', 'error')
  } finally {
    matrixSavingSched.value = false
  }
}

async function syncSubscribersToCrm() {
  const bot = selectedBot.value
  if (!bot || syncingCrm.value) return
  const cf = campaignFilter.value.trim()
  const tf = subTagFilter.value.trim()
  const activePrivate = subscribers.value.filter(
    (s) =>
      s.chat_type === 'private' &&
      !s.blocked &&
      s.chat_id > 0 &&
      (!cf || (s.start_param || '').trim().toLowerCase() === cf.toLowerCase()) &&
      (!tf || (s.tags || []).some((t) => t.trim().toLowerCase() === tf.toLowerCase())),
  ).length
  if (activePrivate === 0) {
    return toast('当前筛选下暂无活跃私聊订阅者可同步到 CRM 线索池', 'info')
  }
  const defaultTag = tf
    ? tf.slice(0, 32)
    : cf
      ? `src_${cf}`.slice(0, 32)
      : `bot:${bot.username || bot.name}`.slice(0, 32)
  const filterDesc = [cf ? `渠道 #${cf}` : '', tf ? `分群 #${tf}` : ''].filter(Boolean).join(' · ')
  syncingCrm.value = true
  try {
    const ok = await askConfirm({
      title: `同步 ${activePrivate} 位私聊订阅者至 CRM 线索池`,
      message: `将把 @${bot.username || bot.name}${filterDesc ? `（${filterDesc}）` : ''} 的 ${activePrivate} 位活跃私聊订阅者一键沉淀到统一 CRM 线索池（自动打标签 #${defaultTag}、同步 Bot 标签/备注与渠道归因、初始阶段为「已回复」且不降级已有高意向线索）。确定同步？`,
      confirmText: `同步 ${activePrivate} 人到 CRM`,
    })
    if (!ok) return
    const res = await api.syncBotSubscribersToCrm(bot.id, {
      tag: defaultTag,
      initial_status: 'replied',
      campaign_filter: cf || undefined,
      tag_filter: tf || undefined,
    })
    toast(
      `已成功同步 ${res.synced} 位订阅者到 CRM 线索池（标签 #${res.tag}）`,
      'success',
    )
  } catch (e: any) {
    toast(e?.message || '同步到 CRM 线索池失败', 'error')
  } finally {
    syncingCrm.value = false
  }
}

// Bot 原生投票 / 测验推送
function addPollOption() {
  if (pollOptions.value.length >= 10) return
  pollOptions.value.push('')
}

function removePollOption(idx: number) {
  if (pollOptions.value.length <= 2) return
  pollOptions.value.splice(idx, 1)
  pollCorrectOptionIdx.value = adjustQuizCorrectOnRemove(
    pollCorrectOptionIdx.value,
    idx,
    pollOptions.value.length,
  )
}

async function submitSendPoll() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  const question = pollQuestion.value.trim()
  if (!question) return toast('请输入投票问题', 'error')
  if (question.length > 300) return toast('投票问题不能超过 300 个 UTF-16 字符单位', 'error')
  const { options: opts, correctIndex } = remapQuizCorrectOption(
    pollOptions.value,
    pollCorrectOptionIdx.value,
  )
  if (opts.length < 2) return toast('请至少填写 2 个有效选项', 'error')
  if (opts.some((o) => o.length > 100)) {
    return toast('单个投票选项不能超过 100 个 UTF-16 字符单位', 'error')
  }
  if (new Set(opts.map((o) => o.toLowerCase())).size !== opts.length) {
    return toast('投票选项不能重复，请修改后再发送', 'error')
  }
  if (pollType.value === 'quiz') {
    if (correctIndex === null) return toast('测验模式请选择一个非空的正确答案选项', 'error')
    if (pollExplanation.value.trim().length > 200) {
      return toast('测验答案解析不能超过 200 个 UTF-16 字符单位', 'error')
    }
  }
  if (pollDeliverMode.value === 'single' && !sendChatTarget.value.trim()) {
    return toast('请输入目标 Chat ID 或公开 @频道名', 'error')
  }
  const pollMode = pollDeliverMode.value
  busyAction.value = 'poll_send'
  try {
    if (pollMode === 'broadcast') {
      const ok = await askConfirm({
        title: `通过 @${bot.username || bot.name} 批量广播投票`,
        message: `即将向当前范围下的全部活跃目标群发投票「${question.slice(0, 40)}」，确定立即发起？`,
        confirmText: '立即广播投票',
      })
      if (!ok) return
    }
    broadcastResult.value = null
    const res = await api.sendBotPoll(bot.id, {
      mode: pollMode,
      chat_id: pollMode === 'single' ? sendChatTarget.value.trim() : undefined,
      scope: pollMode === 'broadcast' ? broadcastScope.value : undefined,
      campaign_filter:
        pollMode === 'broadcast' ? broadcastCampaignFilter.value.trim() || undefined : undefined,
      tag_filter:
        pollMode === 'broadcast' ? broadcastTagFilter.value.trim() || undefined : undefined,
      chat_ids:
        pollMode === 'broadcast' && broadcastSelectedChatIds.value.length > 0
          ? broadcastSelectedChatIds.value
          : undefined,
      delay_ms: clampBotInt(broadcastDelayMs.value, 100, 50, 5000),
      question,
      options: opts,
      is_anonymous: pollIsAnonymous.value,
      poll_type: pollType.value,
      allows_multiple_answers: pollType.value === 'regular' ? pollAllowsMultiple.value : false,
      correct_option_id: pollType.value === 'quiz' ? (correctIndex ?? 0) : undefined,
      explanation: pollType.value === 'quiz' ? pollExplanation.value.trim() : '',
      disable_notification: sendSilent.value,
      protect_content: pollProtectContent.value,
    })
    if (res.mode === 'broadcast') {
      broadcastResult.value = {
        total: res.total || 0,
        sent: res.sent || 0,
        failed: res.failed || 0,
        blocked_newly: res.blocked_newly || 0,
        failed_chat_ids: res.failed_chat_ids || [],
        kind: 'poll',
        errors: res.errors || [],
      }
      toast(`投票广播完成：成功 ${res.sent || 0} / 失败 ${res.failed || 0}`, (res.sent || 0) > 0 ? 'success' : 'error')
    } else {
      toast(`原生投票已发送成功（消息 #${res.message_id || 0}）`, 'success')
    }
    await Promise.all([loadBots(true, false), loadBotEvents(bot.id, true)])
  } catch (e: any) {
    toast(e?.message || '发起原生投票失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

// Bot 群组/频道管理动作（查人数 / 权检 / 清置顶 / 邀链接 / 刷新 / 退群）
async function runBotChatAction(
  sub: BotSubscriberRecord,
  action: 'member_count' | 'check_rights' | 'list_admins' | 'unpin_all' | 'create_invite' | 'leave' | 'refresh',
) {
  const bot = selectedBot.value
  if (!bot || chatActionBusyKey.value) return
  if (action === 'list_admins' && expandedAdminsChatId.value === sub.chat_id && subChatAdmins.value[sub.chat_id]) {
    expandedAdminsChatId.value = null
    return
  }
  const reqBotId = bot.id
  chatActionBusyKey.value = `${sub.chat_id}:${action}`
  try {
    if (action === 'leave') {
      const ok = await askConfirm({
        title: `让 Bot 退出「${sub.title}」？`,
        message: `确定让 @${bot.username || bot.name} 主动调用 leaveChat 退出该群组/频道（Chat ID: ${sub.chat_id}）？退出后将自动标记为已移出。`,
        confirmText: '确认退出',
        danger: true,
      })
      if (!ok || isUnmounted) return
    } else if (action === 'unpin_all') {
      const ok = await askConfirm({
        title: `清空「${sub.title}」全部置顶公告？`,
        message: `确定由 @${bot.username || bot.name} 调用 unpinAllChatMessages 清空该群组/频道中的全部历史置顶消息？`,
        confirmText: '清空全部置顶',
        danger: true,
      })
      if (!ok || isUnmounted) return
    }
    const res = await api.performBotChatAction(reqBotId, {
      chat_id: sub.chat_id,
      action,
    })
    if (isUnmounted) return
    const out = res.result
    if (selectedBotId.value === reqBotId) {
      if (typeof out.member_count === 'number') {
        subMemberCounts.value = { ...subMemberCounts.value, [sub.chat_id]: out.member_count }
      }
      if (out.rights) {
        subChatRights.value = { ...subChatRights.value, [sub.chat_id]: out.rights }
      }
      if (Array.isArray(out.admins)) {
        subChatAdmins.value = { ...subChatAdmins.value, [sub.chat_id]: out.admins }
        expandedAdminsChatId.value = sub.chat_id
      }
    }
    if (out.invite_link) {
      await copyText(out.invite_link, '群组邀请链接')
    } else {
      toast(out.message || '操作已完成', 'success')
    }
    if (action === 'leave' || action === 'refresh') {
      const reloads: Promise<unknown>[] = [loadBots(true, false)]
      if (selectedBotId.value === reqBotId) reloads.push(loadSubscribers(reqBotId))
      await Promise.all(reloads)
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '群组管理操作失败', 'error')
  } finally {
    if (!isUnmounted) chatActionBusyKey.value = ''
  }
}

// 推送 / 广播
async function submitSendOrBroadcast() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  if (!sendText.value.trim() && !sendPhotoUrl.value.trim() && !localPhotoFile.value && !localDocFile.value) {
    return toast('请输入消息正文、填写配图 URL 或上传本地图片/文件附件', 'error')
  }
  if (sendMode.value === 'single') {
    const target = sendChatTarget.value.trim()
    if (!target) return toast('请输入目标 Chat ID 或 @公开频道名', 'error')
    busyAction.value = 'send'
    try {
      if (localDocFile.value) {
        const res = await api.sendBotDocument(bot.id, localDocFile.value, {
          mode: 'single',
          chat_id: target,
          text: sendText.value,
          parse_mode: sendParseMode.value,
          inline_buttons: sendButtons.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          pin_after_send: sendPinAfter.value,
          auto_delete_after_mins: sendAutoDeleteMins.value || undefined,
        })
        toast(
          `本地附件已直传推送成功（消息 #${res.message_id || 0}${res.pinned ? '，已置顶' : ''}${sendAutoDeleteMins.value > 0 ? `，${sendAutoDeleteMins.value} 分钟后自动撤回` : ''}）`,
          'success',
        )
      } else if (localPhotoFile.value) {
        const res = await api.sendBotLocalPhoto(bot.id, localPhotoFile.value, {
          mode: 'single',
          chat_id: target,
          text: sendText.value,
          parse_mode: sendParseMode.value,
          inline_buttons: sendButtons.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          pin_after_send: sendPinAfter.value,
          has_spoiler: sendHasSpoiler.value,
          auto_delete_after_mins: sendAutoDeleteMins.value || undefined,
        })
        toast(
          `本地图片已直传推送成功（消息 #${res.message_id || 0}${res.pinned ? '，已置顶' : ''}${sendAutoDeleteMins.value > 0 ? `，${sendAutoDeleteMins.value} 分钟后自动撤回` : ''}）`,
          'success',
        )
      } else {
        const res = await api.sendBotMessage(bot.id, {
          chat_id: target,
          text: sendText.value,
          parse_mode: sendParseMode.value,
          photo_url: sendPhotoUrl.value.trim() || undefined,
          inline_buttons: sendButtons.value,
          keyboard_mode: sendKeyboardMode.value !== 'none' ? sendKeyboardMode.value : undefined,
          disable_web_page_preview: sendDisablePreview.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          pin_after_send: sendPinAfter.value,
          auto_delete_after_mins: sendAutoDeleteMins.value || undefined,
          has_spoiler: sendPhotoUrl.value.trim() ? sendHasSpoiler.value : undefined,
          message_effect_id: sendMessageEffectId.value || undefined,
        })
        toast(
          `消息已成功推送（消息 #${res.message_id}${res.pinned ? '，已置顶' : ''}${sendAutoDeleteMins.value > 0 ? `，${sendAutoDeleteMins.value} 分钟后自动撤回` : ''}）`,
          'success',
        )
      }
      await Promise.all([loadBots(true, false), loadBotEvents(bot.id, true)])
    } catch (e: any) {
      toast(e?.message || '推送消息失败', 'error')
    } finally {
      busyAction.value = ''
    }
  } else {
    const activeCnt = matchedBroadcastTargetCount.value
    if (activeCnt === 0) {
      return toast('当前范围/渠道筛选下暂无活跃订阅者或群组', 'error')
    }
    const cfParam = broadcastCampaignFilter.value.trim() || undefined
    const tfParam = broadcastTagFilter.value.trim() || undefined
    const cidsParam =
      broadcastSelectedChatIds.value.length > 0 ? broadcastSelectedChatIds.value : undefined
    const mediaLabel = localDocFile.value
      ? '本地文件附件（自动复用 Telegram file_id 加速）'
      : localPhotoFile.value
        ? '本地图文（自动复用 Telegram file_id 加速）'
        : '消息'
    const delayMs = clampBotInt(broadcastDelayMs.value, 80, 50, 5000)
    const autoDelMins = clampBotInt(sendAutoDeleteMins.value, 0, 0, 1440)
    busyAction.value = 'broadcast'
    try {
      const ok = await askConfirm({
        title: `确认通过 @${bot.username || bot.name} 广播推送`,
        message: `即将向 ${activeCnt} 个活跃目标批量推送${mediaLabel}（单条间隔 ${delayMs}ms），遇到拉黑用户将自动标记跳过。确定立即推送？`,
        confirmText: `立即广播 (${activeCnt})`,
      })
      if (!ok) return
      broadcastResult.value = null
      if (localDocFile.value) {
        const res = await api.sendBotDocument(bot.id, localDocFile.value, {
          mode: 'broadcast',
          scope: broadcastScope.value,
          campaign_filter: cfParam,
          tag_filter: tfParam,
          chat_ids: cidsParam,
          text: sendText.value,
          parse_mode: sendParseMode.value,
          inline_buttons: sendButtons.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          pin_after_send: sendPinAfter.value,
          auto_delete_after_mins: autoDelMins || undefined,
          delay_ms: clampBotInt(broadcastDelayMs.value, 100, 50, 5000),
        })
        broadcastResult.value = {
          total: res.total || activeCnt,
          sent: res.sent || 0,
          failed: res.failed || 0,
          blocked_newly: res.blocked_newly || 0,
          failed_chat_ids: res.failed_chat_ids || [],
          kind: 'send',
          errors: res.errors || [],
        }
        toast(
          `附件广播完成：成功 ${res.sent || 0} / 失败 ${res.failed || 0}${res.reused_file_id ? '（已复用 file_id）' : ''}`,
          (res.sent || 0) > 0 ? 'success' : 'error',
        )
      } else if (localPhotoFile.value) {
        const res = await api.sendBotLocalPhoto(bot.id, localPhotoFile.value, {
          mode: 'broadcast',
          scope: broadcastScope.value,
          campaign_filter: cfParam,
          tag_filter: tfParam,
          chat_ids: cidsParam,
          text: sendText.value,
          parse_mode: sendParseMode.value,
          inline_buttons: sendButtons.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          pin_after_send: sendPinAfter.value,
          has_spoiler: sendHasSpoiler.value,
          auto_delete_after_mins: autoDelMins || undefined,
          delay_ms: delayMs,
        })
        broadcastResult.value = {
          total: res.total || activeCnt,
          sent: res.sent || 0,
          failed: res.failed || 0,
          blocked_newly: res.blocked_newly || 0,
          failed_chat_ids: res.failed_chat_ids || [],
          kind: 'send',
          errors: res.errors || [],
        }
        toast(
          `本地图文广播完成：成功 ${res.sent || 0} / 失败 ${res.failed || 0}${res.reused_file_id ? '（已复用 file_id）' : ''}`,
          (res.sent || 0) > 0 ? 'success' : 'error',
        )
      } else {
        const res = await api.broadcastBot(bot.id, {
          scope: broadcastScope.value,
          campaign_filter: cfParam,
          tag_filter: tfParam,
          chat_ids: cidsParam,
          text: sendText.value,
          parse_mode: sendParseMode.value,
          photo_url: sendPhotoUrl.value.trim() || undefined,
          inline_buttons: sendButtons.value,
          keyboard_mode: sendKeyboardMode.value !== 'none' ? sendKeyboardMode.value : undefined,
          disable_web_page_preview: sendDisablePreview.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          pin_after_send: sendPinAfter.value,
          auto_delete_after_mins: autoDelMins || undefined,
          delay_ms: delayMs,
          has_spoiler: sendPhotoUrl.value.trim() ? sendHasSpoiler.value : undefined,
          message_effect_id: sendMessageEffectId.value || undefined,
        })
        broadcastResult.value = {
          ...res,
          failed_chat_ids: res.failed_chat_ids || [],
          kind: 'send',
        }
        toast(`广播完成：成功 ${res.sent} / 失败 ${res.failed}`, res.sent > 0 ? 'success' : 'error')
      }
      await Promise.all([loadBots(true, false), loadSubscribers(bot.id)])
    } catch (e: any) {
      toast(e?.message || '广播推送失败', 'error')
    } finally {
      busyAction.value = ''
    }
  }
}

// 订阅者与关联群组管理
async function submitAddSubscriber() {
  const bot = selectedBot.value
  if (!bot || addingSub.value) return
  const target = addSubChatInput.value.trim()
  if (!target) return toast('请输入 Chat ID（如 -1001234567890）或公开 @频道名', 'error')
  addingSub.value = true
  try {
    const res = await api.addBotSubscriber(bot.id, target)
    addSubChatInput.value = ''
    toast(`已验证并登记目标：${res.subscriber.title} (${res.subscriber.chat_id})`, 'success')
    await Promise.all([loadSubscribers(bot.id), loadBots(true, false)])
  } catch (e: any) {
    toast(e?.message || '登记目标失败（请确认该 Bot 已加入目标群/频道）', 'error')
  } finally {
    addingSub.value = false
  }
}

async function removeSubscriber(sub: BotSubscriberRecord) {
  const bot = selectedBot.value
  if (!bot || removingSubChatId.value !== null) return
  const reqBotId = bot.id
  removingSubChatId.value = sub.chat_id
  try {
    await api.deleteBotSubscriber(reqBotId, sub.chat_id)
    if (selectedBotId.value === reqBotId) {
      subscribers.value = subscribers.value.filter((s) => s.chat_id !== sub.chat_id)
      if (selectedSubChatIds.value.has(sub.chat_id)) {
        const nextSel = new Set(selectedSubChatIds.value)
        nextSel.delete(sub.chat_id)
        selectedSubChatIds.value = nextSel
      }
    }
    await loadBots(true, false)
    toast(`已移除目标 ${sub.title}`, 'info')
  } catch (e: any) {
    toast(e?.message || '移除失败', 'error')
  } finally {
    if (removingSubChatId.value === sub.chat_id) removingSubChatId.value = null
  }
}

function jumpToSendSubscriber(sub: BotSubscriberRecord) {
  sendMode.value = 'single'
  sendChatTarget.value = String(sub.chat_id)
  activeSubTab.value = 'send'
}

const pruningBlockedSubs = ref(false)
const blockedSubscribersCount = computed(() =>
  subscribers.value.filter((s) => s.blocked).length,
)

async function handlePruneBlockedSubscribers() {
  const bot = selectedBot.value
  const cnt = blockedSubscribersCount.value
  if (!bot || pruningBlockedSubs.value || cnt === 0) return
  pruningBlockedSubs.value = true
  try {
    const ok = await askConfirm({
      title: `一键清理 ${cnt} 条失效/拉黑订阅者？`,
      message: `确定从 @${bot.username || bot.name} 的订阅者目录中移除全部 ${cnt} 条已拉黑 (403) 或已移出群组的失效记录？清理后可瘦身数据并提高留存与广播统计精度。`,
      confirmText: `确认清理 (${cnt})`,
      danger: true,
    })
    if (!ok) return
    const res = await api.pruneBlockedBotSubscribers(bot.id, 'all')
    toast(res.message || `已清理 ${res.pruned_count} 条失效订阅者`, 'success')
    await Promise.all([loadSubscribers(bot.id), loadBots(true, false)])
  } catch (e: any) {
    toast(e?.message || '清理失效订阅者失败', 'error')
  } finally {
    pruningBlockedSubs.value = false
  }
}

function csvSafeCell(raw: unknown): string {
  let s = String(raw ?? '')
  const ts = s.trimStart()
  if (ts && ['=', '+', '-', '@', '\t', '\r'].includes(ts[0])) s = `'${s}`
  return `"${s.replace(/"/g, '""')}"`
}

function downloadCsvFile(filename: string, lines: string[]) {
  const blob = new Blob(['\uFEFF' + lines.join('\r\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

function exportSubscribersCsv() {
  const rows = filteredSubscribers.value
  if (rows.length === 0) return toast('当前筛选下没有可导出的订阅者', 'info')
  const lines = [
    ['chat_id', 'type', 'title', 'username', 'start_param', 'tags', 'note', 'blocked', 'last_text', 'first_seen_at', 'last_seen_at'].join(','),
    ...rows.map((s) =>
      [
        s.chat_id,
        s.chat_type,
        s.title,
        s.username ? `@${s.username}` : '',
        s.start_param || '',
        (s.tags || []).join('|'),
        s.note || '',
        s.blocked ? 'yes' : 'no',
        s.last_text,
        s.first_seen_at,
        s.last_seen_at,
      ]
        .map(csvSafeCell)
        .join(','),
    ),
  ]
  downloadCsvFile(`tg-bot-${selectedBot.value?.username || 'subscribers'}-${rows.length}.csv`, lines)
  toast(`已导出 ${rows.length} 条订阅者/目标 CSV`, 'success')
}

function exportBotEventsCsv() {
  const rows = filteredBotEvents.value
  if (rows.length === 0) return toast('当前筛选下没有可导出的实时事件', 'info')
  const lines = [
    [
      'created_at',
      'direction',
      'kind',
      'kind_label',
      'chat_type',
      'chat_id',
      'thread_id',
      'sender_name',
      'username',
      'business_connection_id',
      'text',
      'note',
    ].join(','),
    ...rows.map((ev) =>
      [
        ev.created_at,
        ev.direction,
        ev.kind,
        formatBotEventKindLabel(ev),
        ev.chat_type || '',
        ev.chat_id || '',
        ev.thread_id || '',
        ev.sender_name || '',
        ev.username ? `@${ev.username}` : '',
        ev.business_connection_id || '',
        ev.text || '',
        ev.note || '',
      ]
        .map(csvSafeCell)
        .join(','),
    ),
  ]
  downloadCsvFile(`tg-bot-events-${selectedBot.value?.username || 'bot'}-${rows.length}.csv`, lines)
  toast(`已导出 ${rows.length} 条 Bot 实时事件 CSV`, 'success')
}

function exportGlobalBotEventsCsv() {
  const rows = globalEvents.value
  if (rows.length === 0) return toast('当前全矩阵监控流下没有可导出的事件', 'info')
  const lines = [
    [
      'created_at',
      'bot_label',
      'bot_username',
      'direction',
      'kind',
      'kind_label',
      'chat_type',
      'chat_id',
      'thread_id',
      'sender_name',
      'username',
      'business_connection_id',
      'text',
      'note',
    ].join(','),
    ...rows.map((ev) =>
      [
        ev.created_at,
        ev.bot_label || ev.bot_id,
        ev.bot_username ? `@${ev.bot_username}` : '',
        ev.direction,
        ev.kind,
        formatBotEventKindLabel(ev),
        ev.chat_type || '',
        ev.chat_id || '',
        ev.thread_id || '',
        ev.sender_name || '',
        ev.username ? `@${ev.username}` : '',
        ev.business_connection_id || '',
        ev.text || '',
        ev.note || '',
      ]
        .map(csvSafeCell)
        .join(','),
    ),
  ]
  downloadCsvFile(`tg-bot-matrix-events-${rows.length}.csv`, lines)
  toast(`已导出 ${rows.length} 条全矩阵事件 CSV`, 'success')
}

function exportMatrixAnalyticsCsv() {
  const rows = sortedMatrixRanking.value
  if (rows.length === 0) return toast('暂无可导出的全矩阵排行数据', 'info')
  const lines = [
    [
      'bot_name',
      'username',
      'status',
      'mode',
      'tags',
      'total_subscribers',
      'active_subscribers',
      'blocked_subscribers',
      'retention_pct',
      'new_7d',
      'total_received',
      'total_sent',
      'total_rule_hits',
      'warning',
    ].join(','),
    ...rows.map((r) =>
      [
        r.name,
        r.username ? `@${r.username}` : '',
        r.status,
        r.mode,
        (r.tags || []).join('|'),
        r.total_subscribers,
        r.active_subscribers,
        r.blocked_subscribers,
        r.retention_pct,
        r.new_7d,
        r.total_received,
        r.total_sent,
        r.total_rule_hits,
        r.warning || '',
      ]
        .map(csvSafeCell)
        .join(','),
    ),
  ]
  downloadCsvFile(`tg-bot-matrix-analytics-${rows.length}bots.csv`, lines)
  toast(`已导出 ${rows.length} 个 Bot 矩阵运营排行 CSV`, 'success')
}

function exportSingleBotAnalyticsCsv() {
  const data = botAnalytics.value
  const bot = selectedBot.value
  if (!data || !bot) return toast('请先加载运营分析数据', 'info')
  const lines: string[] = [
    ['section', 'key', 'metric_1', 'metric_2', 'metric_3', 'metric_4'].join(','),
    ['summary', bot.username ? `@${bot.username}` : bot.name, `total=${data.total_subscribers}`, `active=${data.active_subscribers}`, `blocked=${data.blocked_subscribers}`, `retention=${data.retention_pct}%`]
      .map(csvSafeCell)
      .join(','),
    ['traffic', 'messages_and_rules', `received=${data.total_received}`, `sent=${data.total_sent}`, `rule_hits=${data.total_rule_hits}`, `tagged=${data.tagged_subscribers}`]
      .map(csvSafeCell)
      .join(','),
    ...data.daily_growth_14d.map((pt) =>
      ['daily_14d', pt.date, `new=${pt.new_subscribers}`, `private=${pt.new_private}`, `groups=${pt.new_groups}`, '']
        .map(csvSafeCell)
        .join(','),
    ),
    ...data.top_campaigns.map((c) =>
      ['campaign', c.campaign || '__direct__', `total=${c.total}`, `active=${c.active}`, `blocked=${c.blocked}`, `retention=${c.retention_pct}%`]
        .map(csvSafeCell)
        .join(','),
    ),
    ...data.top_tags.map((t) =>
      ['tag', t.tag, `total=${t.total}`, `active=${t.active}`, `share=${t.share_pct}%`, '']
        .map(csvSafeCell)
        .join(','),
    ),
    ...data.top_rules.map((r) =>
      ['rule', `${r.match_type}:${r.pattern}`, `hits=${r.hit_count}`, `share=${r.share_pct}%`, `auto_tag=${r.auto_tag || ''}`, r.enabled ? 'enabled' : 'disabled']
        .map(csvSafeCell)
        .join(','),
    ),
  ]
  downloadCsvFile(`tg-bot-analytics-${bot.username || bot.id}.csv`, lines)
  toast(`已导出 @${bot.username || bot.name} 运营增长漏斗报表 CSV`, 'success')
}

function resolveEventChatTarget(ev: BotActivityEvent): string {
  if (ev.chat_id) return String(ev.chat_id)
  if (ev.sender_name?.startsWith('@')) return ev.sender_name.trim()
  return ''
}

async function runEventMessageAction(ev: BotActivityEvent, action: 'edit' | 'delete' | 'pin' | 'unpin') {
  const bot = selectedBot.value
  const target = resolveEventChatTarget(ev)
  const mid = ev.message_id || 0
  if (!bot || !target || mid <= 0 || eventMsgActionBusy.value) return
  const newText = action === 'edit' ? editEventText.value.trim() : undefined
  if (action === 'edit' && !newText) return toast('新消息内容不能为空', 'error')
  eventMsgActionBusy.value = `${ev.id}:${action}`
  try {
    if (action === 'delete') {
      const ok = await askConfirm({
        title: `远程撤回消息 #${mid}`,
        message: `确定从目标聊天「${ev.sender_name || target}」立即删除 Bot 发出的消息 #${mid}？`,
        confirmText: '立即撤回',
        danger: true,
      })
      if (!ok) return
    }
    const res = await api.performBotMessageAction(bot.id, {
      chat_id: target,
      message_id: mid,
      action,
      text: newText,
      parse_mode: 'html',
    })
    toast(res.message || '消息管理操作成功', 'success')
    if (action === 'edit') {
      editEventMsgId.value = null
      editEventText.value = ''
    }
    await loadBotEvents(bot.id, true)
  } catch (e: any) {
    toast(e?.message || '执行消息管理失败', 'error')
  } finally {
    eventMsgActionBusy.value = ''
  }
}

async function runEventMemberModeration(
  ev: BotActivityEvent,
  action: 'mute_1h' | 'mute_24h' | 'unmute_member' | 'ban_member',
) {
  const bot = selectedBot.value
  const uid = ev.sender_user_id || 0
  if (!bot || !ev.chat_id || uid <= 0 || eventMsgActionBusy.value) return
  const label =
    action === 'mute_1h'
      ? '禁言 1 小时'
      : action === 'mute_24h'
        ? '禁言 24 小时'
        : action === 'unmute_member'
          ? '解除群内禁言'
          : '踢出并封禁'
  eventMsgActionBusy.value = `${ev.id}:${action}`
  try {
    const ok = await askConfirm({
      title: `确认群管操作：${label}`,
      message: `确定由 @${bot.username || bot.name} 在群 ${ev.chat_id} 中对「${ev.sender_name || uid}」(${ev.username ? `@${ev.username}` : `ID:${uid}`}) 执行「${label}」？（需 Bot 具备群管理员限制/封禁权限）`,
      confirmText: `确认${label}`,
      danger: action === 'ban_member',
    })
    if (!ok) return
    const res = await api.performBotChatAction(bot.id, {
      chat_id: ev.chat_id,
      action,
      user_id: uid,
    })
    toast(res.result?.message || `已执行${label}`, 'success')
  } catch (e: any) {
    toast(e?.message || `执行${label}失败`, 'error')
  } finally {
    eventMsgActionBusy.value = ''
  }
}

const parsedAlbumPhotoUrls = computed(() =>
  albumPhotoUrlsText.value
    .split(/\r?\n/)
    .map((u) => u.trim())
    .filter(Boolean),
)
const activeAlbumCount = computed(() =>
  albumSourceMode.value === 'local' ? albumLocalFiles.value.length : parsedAlbumPhotoUrls.value.length,
)

function onAlbumLocalFilesChange(ev: Event) {
  const input = ev.target as HTMLInputElement
  const picked = Array.from(input.files || [])
  input.value = ''
  if (picked.length === 0) return
  const prevLen = albumLocalFiles.value.length
  const merged = [...albumLocalFiles.value, ...picked].slice(0, 10)
  const totalMb = merged.reduce((s, f) => s + f.size, 0) / (1024 * 1024)
  if (totalMb > 25) {
    toast('相册图片合计体积不能超过 25 MB，请适当精简', 'error')
    return
  }
  albumLocalFiles.value = merged
  if (prevLen + picked.length > 10) {
    toast('Telegram 单组相册最多支持 10 张图片，已自动截断至前 10 张', 'info')
  }
}

const maxAnalyticsDailyGrowth = computed(() => {
  const pts = botAnalytics.value?.daily_growth_14d || []
  return Math.max(1, ...pts.map((p) => p.new_subscribers))
})

async function loadBotAnalytics(botId?: string) {
  const id = botId || selectedBotId.value
  if (!id) return
  const seq = ++botAnalyticsSeq
  loadingBotAnalytics.value = true
  try {
    const res = await api.getBotAnalytics(id)
    if (seq !== botAnalyticsSeq || selectedBotId.value !== id) return
    botAnalytics.value = res.analytics
  } catch (e: any) {
    if (seq === botAnalyticsSeq && selectedBotId.value === id) {
      toast(e?.message || '拉取 Bot 运营数据分析失败', 'error')
    }
  } finally {
    if (seq === botAnalyticsSeq) loadingBotAnalytics.value = false
  }
}

async function submitSendMediaGroup() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  const isLocal = albumSourceMode.value === 'local'
  const count = isLocal ? albumLocalFiles.value.length : parsedAlbumPhotoUrls.value.length
  if (count < 2 || count > 10) {
    return toast(
      isLocal
        ? '请选择 2 到 10 张本地 JPG/PNG/WebP 图片组成相册'
        : '请按每行一张填入 2 到 10 张公网 https:// 图片地址',
      'error',
    )
  }
  if (albumDeliverMode.value === 'single' && !sendChatTarget.value.trim()) {
    return toast('请输入目标 Chat ID 或公开 @频道名', 'error')
  }
  const deliverMode = albumDeliverMode.value
  const delayMs = clampBotInt(broadcastDelayMs.value, 120, 50, 5000)
  const autoDelMins = clampBotInt(sendAutoDeleteMins.value, 0, 0, 1440)
  if (deliverMode === 'broadcast' && matchedBroadcastTargetCount.value === 0) {
    return toast('当前范围/渠道/标签筛选下暂无活跃目标', 'error')
  }
  busyAction.value = 'album_send'
  try {
    if (deliverMode === 'broadcast') {
      const cnt = matchedBroadcastTargetCount.value
      const ok = await askConfirm({
        title: `通过 @${bot.username || bot.name} 广播 ${count} 图原生相册`,
        message: `即将向 ${cnt} 个活跃目标批量推送 ${count} 张${isLocal ? '本地直传' : '图'}组成的原生 Telegram 相册（首条完成后自动复用 file_id 加速）。确定执行？`,
        confirmText: `立即广播相册 (${cnt})`,
      })
      if (!ok) return
    }
    broadcastResult.value = null
    const res = isLocal
      ? await api.sendBotMediaGroupUpload(bot.id, albumLocalFiles.value, {
          mode: deliverMode,
          chat_id: deliverMode === 'single' ? sendChatTarget.value.trim() : undefined,
          scope: deliverMode === 'broadcast' ? broadcastScope.value : undefined,
          campaign_filter:
            deliverMode === 'broadcast'
              ? broadcastCampaignFilter.value.trim() || undefined
              : undefined,
          tag_filter:
            deliverMode === 'broadcast'
              ? broadcastTagFilter.value.trim() || undefined
              : undefined,
          chat_ids:
            deliverMode === 'broadcast' && broadcastSelectedChatIds.value.length > 0
              ? broadcastSelectedChatIds.value
              : undefined,
          caption: sendText.value,
          parse_mode: sendParseMode.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          has_spoiler: sendHasSpoiler.value,
          auto_delete_after_mins: autoDelMins || undefined,
          delay_ms: delayMs,
        })
      : await api.sendBotMediaGroup(bot.id, {
          mode: deliverMode,
          chat_id: deliverMode === 'single' ? sendChatTarget.value.trim() : undefined,
          scope: deliverMode === 'broadcast' ? broadcastScope.value : undefined,
          campaign_filter:
            deliverMode === 'broadcast'
              ? broadcastCampaignFilter.value.trim() || undefined
              : undefined,
          tag_filter:
            deliverMode === 'broadcast'
              ? broadcastTagFilter.value.trim() || undefined
              : undefined,
          chat_ids:
            deliverMode === 'broadcast' && broadcastSelectedChatIds.value.length > 0
              ? broadcastSelectedChatIds.value
              : undefined,
          photo_urls: parsedAlbumPhotoUrls.value,
          caption: sendText.value,
          parse_mode: sendParseMode.value,
          disable_notification: sendSilent.value,
          protect_content: sendProtectContent.value,
          has_spoiler: sendHasSpoiler.value,
          auto_delete_after_mins: autoDelMins || undefined,
          delay_ms: delayMs,
        })
    if (res.mode === 'broadcast') {
      broadcastResult.value = {
        total: res.total || 0,
        sent: res.sent || 0,
        failed: res.failed || 0,
        blocked_newly: res.blocked_newly || 0,
        failed_chat_ids: res.failed_chat_ids || [],
        kind: 'album',
        errors: res.errors || [],
      }
      toast(
        `多图相册广播完成：成功 ${res.sent || 0} / 失败 ${res.failed || 0}${res.reused_file_ids ? '（已复用 file_id）' : ''}`,
        (res.sent || 0) > 0 ? 'success' : 'error',
      )
    } else {
      toast(
        `原生 ${res.photo_count} 图相册已推送成功（首条消息 #${res.message_id || 0}）`,
        'success',
      )
    }
    await Promise.all([loadBots(true, false), loadBotEvents(bot.id, true)])
  } catch (e: any) {
    toast(e?.message || '推送多图相册失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function submitRelayBotPost() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  const link = relayPostLink.value.trim()
  if (!link) return toast('请粘贴要转推的 Telegram 频道或群组贴文链接（如 https://t.me/channel/123）', 'error')
  if (relayDeliverMode.value === 'single' && !sendChatTarget.value.trim()) {
    return toast('请输入目标 Chat ID 或公开 @频道名', 'error')
  }
  const deliverMode = relayDeliverMode.value
  const delayMs = clampBotInt(broadcastDelayMs.value, 80, 50, 5000)
  const autoDelMins = clampBotInt(sendAutoDeleteMins.value, 0, 0, 1440)
  if (deliverMode === 'broadcast' && matchedBroadcastTargetCount.value === 0) {
    return toast('当前范围/渠道/标签筛选下暂无活跃目标', 'error')
  }
  busyAction.value = 'relay_send'
  try {
    if (deliverMode === 'broadcast') {
      const cnt = matchedBroadcastTargetCount.value
      const ok = await askConfirm({
        title: `通过 @${bot.username || bot.name} 广播转推贴文`,
        message: `即将把贴文「${link}」以「${relayDropAuthor.value ? '无痕复制 copyMessage' : '保留频道来源 forwardMessage'}」方式批量推送给 ${cnt} 个活跃目标。确定执行？`,
        confirmText: `立即转推广播 (${cnt})`,
      })
      if (!ok) return
    }
    broadcastResult.value = null
    const res = await api.relayBotMessage(bot.id, {
      mode: deliverMode,
      chat_id: deliverMode === 'single' ? sendChatTarget.value.trim() : undefined,
      post_link: link,
      drop_author: relayDropAuthor.value,
      inline_buttons: relayDropAuthor.value ? sendButtons.value : undefined,
      scope: deliverMode === 'broadcast' ? broadcastScope.value : undefined,
      campaign_filter:
        deliverMode === 'broadcast' ? broadcastCampaignFilter.value.trim() || undefined : undefined,
      tag_filter:
        deliverMode === 'broadcast' ? broadcastTagFilter.value.trim() || undefined : undefined,
      chat_ids:
        deliverMode === 'broadcast' && broadcastSelectedChatIds.value.length > 0
          ? broadcastSelectedChatIds.value
          : undefined,
      disable_notification: sendSilent.value,
      protect_content: sendProtectContent.value,
      pin_after_send: sendPinAfter.value,
      auto_delete_after_mins: autoDelMins || undefined,
      delay_ms: delayMs,
    })
    if (res.mode === 'broadcast') {
      broadcastResult.value = {
        total: res.total || 0,
        sent: res.sent || 0,
        failed: res.failed || 0,
        blocked_newly: res.blocked_newly || 0,
        failed_chat_ids: res.failed_chat_ids || [],
        kind: 'relay',
        errors: res.errors || [],
      }
      toast(
        `贴文转推广播完成：成功 ${res.sent || 0} / 失败 ${res.failed || 0}`,
        (res.sent || 0) > 0 ? 'success' : 'error',
      )
    } else {
      toast(
        `贴文${relayDropAuthor.value ? '无痕复制' : '转发'}成功（消息 #${res.message_id || 0}${res.pinned ? '，已置顶' : ''}）`,
        'success',
      )
    }
    await Promise.all([loadBots(true, false), loadBotEvents(bot.id, true)])
  } catch (e: any) {
    toast(e?.message || '转推贴文失败（请确认 Bot 已加入来源频道/群组且具备访问权限）', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function retryFailedBroadcastTargets() {
  const r = broadcastResult.value
  const ids = r?.failed_chat_ids || []
  if (!ids.length || busyAction.value) return
  broadcastSelectedChatIds.value = [...ids]
  if (r?.kind === 'poll') {
    pollDeliverMode.value = 'broadcast'
    await submitSendPoll()
  } else if (r?.kind === 'album') {
    albumDeliverMode.value = 'broadcast'
    await submitSendMediaGroup()
  } else if (r?.kind === 'relay') {
    relayDeliverMode.value = 'broadcast'
    await submitRelayBotPost()
  } else {
    sendMode.value = 'broadcast'
    await submitSendOrBroadcast()
  }
}

async function submitStarsInvoice() {
  const bot = selectedBot.value
  if (!bot || busyAction.value) return
  if (!starsTitle.value.trim() || !starsDescription.value.trim()) {
    return toast('请填写 Stars 商品标题与商品说明', 'error')
  }
  const amount = Math.floor(Number(starsAmount.value) || 0)
  if (amount < 1 || amount > 100000) {
    return toast('Stars 金额需在 1–100000 之间', 'error')
  }
  if (starsDeliverMode.value === 'send' && !sendChatTarget.value.trim()) {
    return toast('直接发送 Stars 付款卡片时请填写目标 Chat ID 或 @频道名', 'error')
  }
  busyAction.value = 'stars_invoice'
  try {
    const res = await api.createOrSendBotStarsInvoice(bot.id, {
      mode: starsDeliverMode.value,
      chat_id: starsDeliverMode.value === 'send' ? sendChatTarget.value.trim() : undefined,
      title: starsTitle.value.trim(),
      description: starsDescription.value.trim(),
      payload: starsPayload.value.trim() || 'stars_order',
      price_label: starsPriceLabel.value.trim() || undefined,
      amount,
      photo_url: starsPhotoUrl.value.trim() || undefined,
      protect_content: sendProtectContent.value,
      disable_notification: sendSilent.value,
    })
    if (res.mode === 'link' && res.invoice_link) {
      starsGeneratedLink.value = res.invoice_link
      toast(res.message || '已生成 Telegram Stars 收款直链', 'success')
    } else {
      toast(res.message || `已发送 Stars 付款卡片 (#${res.message_id || 0})`, 'success')
      await Promise.all([loadBots(true, false), loadBotEvents(bot.id, true)])
    }
  } catch (e: any) {
    toast(e?.message || '操作 Telegram Stars 账单失败', 'error')
  } finally {
    busyAction.value = ''
  }
}

async function loadStarsLedger() {
  const bot = selectedBot.value
  if (!bot) return
  const reqBotId = bot.id
  const seq = ++starsLedgerSeq
  loadingStarsLedger.value = true
  try {
    const res = await api.listBotStarTransactions(reqBotId, 0, 50)
    if (seq !== starsLedgerSeq || selectedBotId.value !== reqBotId) return
    starsLedger.value = res.ledger
  } catch (e: any) {
    if (seq === starsLedgerSeq && selectedBotId.value === reqBotId) {
      toast(e?.message || '拉取 Telegram Stars 账单流水失败', 'error')
    }
  } finally {
    if (seq === starsLedgerSeq) loadingStarsLedger.value = false
  }
}

async function handleRefundStarTransaction(tx: {
  id: string
  amount: number
  user_id?: number
  peer_label: string
}) {
  const bot = selectedBot.value
  const uid = tx.user_id || 0
  if (!bot || uid <= 0 || !tx.id || refundingStarTxId.value) return
  refundingStarTxId.value = tx.id
  try {
    const ok = await askConfirm({
      title: `确认原路退还 ${tx.amount} Telegram Stars`,
      message: `确定由 @${bot.username || bot.name} 向买家「${tx.peer_label}」(UID: ${uid}) 退还订单 #${tx.id.slice(0, 18)}… 的全部 ${tx.amount} Stars？此操作不可撤销！`,
      confirmText: `确认退款 ${tx.amount} ⭐`,
      danger: true,
    })
    if (!ok) return
    const res = await api.refundBotStarPayment(bot.id, {
      user_id: uid,
      telegram_payment_charge_id: tx.id,
    })
    toast(res.message || 'Stars 退款成功', 'success')
    await loadStarsLedger()
  } catch (e: any) {
    toast(e?.message || 'Stars 退款失败', 'error')
  } finally {
    refundingStarTxId.value = ''
  }
}

const broadcastCampaignOptions = computed(() => {
  const directActive = subscribers.value.filter(
    (s) => !s.blocked && !(s.start_param || '').trim(),
  ).length
  const opts: { value: string; label: string }[] = [
    { value: '', label: '全部渠道来源（不限深链）' },
    { value: '__direct__', label: `仅自然流量 / 无深链 (${directActive})` },
  ]
  for (const c of campaigns.value) {
    opts.push({
      value: c.campaign,
      label: `#${c.campaign}（活跃 ${c.active} / 总 ${c.total}）`,
    })
  }
  return opts
})

const broadcastTagOptions = computed(() => {
  const opts: { value: string; label: string }[] = [
    { value: '', label: '全部标签人群（不限分群）' },
  ]
  for (const item of subscriberAllTags.value) {
    opts.push({
      value: item.tag,
      label: `#${item.tag}（活跃 ${item.active} / 总 ${item.total}）`,
    })
  }
  return opts
})

const matchedBroadcastTargetCount = computed(() => {
  const idSet =
    broadcastSelectedChatIds.value.length > 0 ? new Set(broadcastSelectedChatIds.value) : null
  const cf = broadcastCampaignFilter.value.trim()
  const tf = broadcastTagFilter.value.trim().toLowerCase()
  return subscribers.value.filter((s) => {
    if (s.blocked) return false
    if (idSet && !idSet.has(s.chat_id)) return false
    if (broadcastScope.value === 'private' && s.chat_type !== 'private') return false
    if (broadcastScope.value === 'groups' && s.chat_type === 'private') return false
    if (cf) {
      if (cf === '__direct__') {
        if ((s.start_param || '').trim()) return false
      } else if ((s.start_param || '').trim().toLowerCase() !== cf.toLowerCase()) {
        return false
      }
    }
    if (tf && !(s.tags || []).some((t) => t.trim().toLowerCase() === tf)) {
      return false
    }
    return true
  }).length
})

/** 单 Bot 发送/广播正文 Telegram UTF-16 长度上限校验（带图/附件 1024，纯文本 4096）及未填完整 CTA 按钮计数 */
const sendHasMediaAttachment = computed(() =>
  Boolean(localPhotoFile.value || localDocFile.value || sendPhotoUrl.value.trim()),
)
const sendTextUtf16Limit = computed(() => (sendHasMediaAttachment.value ? 1024 : 4096))
const sendTextUtf16Len = computed(() => sendText.value.length)
const sendTextOverLimit = computed(() => sendTextUtf16Len.value > sendTextUtf16Limit.value)
const sendIncompleteButtonsCount = computed(() => {
  let bad = 0
  for (const row of sendButtons.value) {
    for (const btn of row) {
      const hasText = Boolean(btn.text?.trim())
      const hasVal = Boolean(botBtnValue(btn).trim())
      if ((hasText && !hasVal) || (!hasText && hasVal)) bad += 1
    }
  }
  return bad
})
const broadcastEstimatedDurationLabel = computed(() => {
  const n = matchedBroadcastTargetCount.value
  if (n <= 0) return ''
  const delayMs = Math.min(5000, Math.max(50, Number(broadcastDelayMs.value) || 80))
  const totalSecs = Math.max(1, Math.round((n * (delayMs + 120)) / 1000))
  if (totalSecs < 60) return `预计约 ${totalSecs} 秒`
  if (totalSecs < 3600) return `预计约 ${(totalSecs / 60).toFixed(1)} 分钟`
  return `预计约 ${(totalSecs / 3600).toFixed(1)} 小时`
})

/** 多 Bot 矩阵协同广播正文 UTF-16 长度上限校验与未完善 CTA / 异常 Bot 预警 */
const matrixTextUtf16Limit = computed(() => (matrixPhotoUrl.value.trim() ? 1024 : 4096))
const matrixTextUtf16Len = computed(() => matrixText.value.length)
const matrixTextOverLimit = computed(() => matrixTextUtf16Len.value > matrixTextUtf16Limit.value)
const matrixIncompleteButtonsCount = computed(() => {
  let bad = 0
  for (const row of matrixButtons.value) {
    for (const btn of row) {
      const hasText = Boolean(btn.text?.trim())
      const hasVal = Boolean(botBtnValue(btn).trim())
      if ((hasText && !hasVal) || (!hasText && hasVal)) bad += 1
    }
  }
  return bad
})
const matrixSelectedAbnormalBotsCount = computed(() => {
  const sel = matrixSelectedBotIds.value
  return bots.value.filter((b) => sel.has(b.id) && b.status === 'Token异常').length
})
const matrixHtmlWarning = computed(() =>
  matrixParseMode.value === 'html' ? checkTelegramHtmlTagBalance(matrixText.value) : '',
)

function openSubMetaEditor(sub: BotSubscriberRecord) {
  if (editingSubChatId.value === sub.chat_id) {
    editingSubChatId.value = null
    return
  }
  editingSubChatId.value = sub.chat_id
  editSubTagsText.value = (sub.tags || []).join(', ')
  editSubNoteText.value = sub.note || ''
}

async function saveSubMeta(sub: BotSubscriberRecord) {
  const bot = selectedBot.value
  if (!bot || savingSubMeta.value) return
  const tags = parseTagsCsv(editSubTagsText.value)
  if (editSubTagsText.value.trim() && tags.length === 0) {
    return toast('标签不能仅包含 # 或分隔符号；如需清空全部标签请直接留空', 'error')
  }
  const reqBotId = bot.id
  savingSubMeta.value = true
  try {
    const res = await api.updateBotSubscriberMeta(reqBotId, sub.chat_id, {
      tags,
      note: editSubNoteText.value.trim(),
    })
    if (isUnmounted) return
    if (selectedBotId.value === reqBotId) {
      const idx = subscribers.value.findIndex((x) => x.chat_id === sub.chat_id)
      if (idx >= 0) subscribers.value[idx] = res.subscriber
      editingSubChatId.value = null
    }
    toast(`已更新 ${sub.title} 的分群标签与备注`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新订阅者标签失败', 'error')
  } finally {
    if (!isUnmounted) savingSubMeta.value = false
  }
}

async function runBatchSubTags(mode: 'add' | 'remove') {
  const bot = selectedBot.value
  if (!bot || batchSubTagBusy.value) return
  const chatIds = Array.from(selectedSubChatIds.value)
  if (chatIds.length === 0) return toast('请先勾选至少一个订阅者/群组', 'info')
  const tags = parseTagsCsv(batchSubTagInput.value)
  if (tags.length === 0) return toast('请输入要批量操作的标签（逗号分隔）', 'error')
  batchSubTagBusy.value = true
  try {
    const res = await api.batchUpdateBotSubscriberTags(bot.id, {
      chat_ids: chatIds,
      mode,
      tags,
    })
    toast(
      mode === 'add'
        ? `已为 ${res.updated} 位订阅者追加标签`
        : `已为 ${res.updated} 位订阅者移除标签`,
      'success',
    )
    batchSubTagInput.value = ''
    await loadSubscribers(bot.id)
  } catch (e: any) {
    toast(e?.message || '批量更新订阅者标签失败', 'error')
  } finally {
    batchSubTagBusy.value = false
  }
}

async function onSelectSubImportFile(ev: Event) {
  const input = ev.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (!f) return
  if (f.size > 4 * 1024 * 1024) {
    return toast('导入文件请控制在 4MB 以内（单批最多 2000 条）', 'error')
  }
  try {
    subImportLines.value = await f.text()
    toast(`已载入文件 ${f.name}，确认无误后点击「开始批量导入」`, 'info')
  } catch (e: any) {
    toast(e?.message || '读取导入文件失败', 'error')
  }
}

async function submitImportSubscribers() {
  const bot = selectedBot.value
  if (!bot || subImportBusy.value) return
  if (!subImportLines.value.trim()) {
    return toast('请粘贴订阅者 Chat ID 列表或选择导出的 CSV/TXT 文件', 'error')
  }
  subImportBusy.value = true
  subImportReport.value = null
  try {
    const res = await api.importBotSubscribers(bot.id, {
      lines: subImportLines.value,
      default_tags: parseTagsCsv(subImportTagsText.value),
      default_campaign: subImportCampaign.value.trim() || undefined,
    })
    subImportReport.value = {
      imported: res.imported,
      added: res.added,
      updated: res.updated,
      skipped: res.skipped,
      errors: res.errors || [],
    }
    toast(res.message, 'success')
    await Promise.all([loadSubscribers(bot.id), loadBots(true, false)])
  } catch (e: any) {
    toast(e?.message || '批量导入订阅者失败', 'error')
  } finally {
    subImportBusy.value = false
  }
}

function toggleSubSelection(chatId: number) {
  const next = new Set(selectedSubChatIds.value)
  if (next.has(chatId)) next.delete(chatId)
  else next.add(chatId)
  selectedSubChatIds.value = next
}

function toggleSelectAllFilteredSubs() {
  const activeIds = filteredSubscribers.value.filter((s) => !s.blocked).map((s) => s.chat_id)
  if (activeIds.length > 0 && activeIds.every((id) => selectedSubChatIds.value.has(id))) {
    selectedSubChatIds.value = new Set()
  } else {
    selectedSubChatIds.value = new Set(activeIds)
  }
}

function jumpToTargetedBroadcast(opts: { campaign?: string; tag?: string; chatIds?: number[] }) {
  broadcastCampaignFilter.value = opts.campaign || ''
  broadcastTagFilter.value = opts.tag || ''
  broadcastSelectedChatIds.value = opts.chatIds ? [...opts.chatIds] : []
  broadcastScope.value = opts.campaign ? 'private' : 'all'
  sendMode.value = 'broadcast'
  activeSubTab.value = 'send'
  toast(
    opts.chatIds?.length
      ? `已带入 ${opts.chatIds.length} 个勾选目标到广播台，可直接精准群发`
      : opts.tag
        ? `已锁定标签分群 #${opts.tag}，可直接面向该人群精准广播`
        : `已锁定渠道 #${opts.campaign}，可直接面向该渠道人群广播`,
    'info',
  )
}

function attachStarsLinkToSendButtons() {
  if (!starsGeneratedLink.value) return
  sendButtons.value.push([
    {
      text: `⭐ 立即支付 ${starsAmount.value} Stars`,
      url: starsGeneratedLink.value,
      callback_data: '',
    },
  ])
  sendMode.value = 'broadcast'
  toast('已将 Stars 收款直链一键添加为广播 CTA 按钮，可直接群发推广！', 'success')
}

function exportBotsMatrixCsv() {
  const rows = filteredBots.value
  if (rows.length === 0) return toast('当前筛选下没有可导出的 Bot 记录', 'info')
  const safeCell = (raw: unknown) => {
    const s = String(raw ?? '')
    const neutralized = /^[=+\-@\t\r]/.test(s) ? `'${s}` : s
    return `"${neutralized.replace(/"/g, '""')}"`
  }
  const hostingMode = (b: ManagedBotView) => {
    if (b.polling_running) return '7x24长轮询'
    if (b.webhook_url) {
      return b.has_webhook_secret && b.webhook_url.includes('/api/webhooks/telegram-bot/')
        ? '内置自托管Webhook'
        : '外部Webhook'
    }
    return '未托管'
  }
  const header = [
    'Bot ID',
    '用户名',
    '名称',
    '健康状态',
    '托管模式',
    '订阅总数',
    '活跃订阅',
    '累计收信',
    '累计发信',
    '自动回复规则数',
    '内联卡片数',
    '群防广告',
    '强关门禁',
    'Stars自动入CRM',
    '分组标签',
    '备注',
    '更新时间',
  ]
  const lines = [
    header.map(safeCell).join(','),
    ...rows.map((b) =>
      [
        b.id,
        b.username ? `@${b.username}` : '',
        b.name,
        b.status,
        hostingMode(b),
        b.subscriber_count,
        b.active_subscriber_count,
        b.total_received,
        b.total_sent,
        b.auto_replies?.length || 0,
        b.inline_articles?.length || 0,
        b.group_antispam_enabled ? '开启' : '关闭',
        b.force_sub_enabled ? `开启(${b.force_sub_chat_id})` : '关闭',
        b.stars_auto_crm ? '开启' : '关闭',
        (b.tags || []).join(' '),
        b.remark || '',
        b.updated_at || '',
      ]
        .map(safeCell)
        .join(','),
    ),
  ]
  const blob = new Blob(['\uFEFF' + lines.join('\r\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `asp-bots-matrix-${new Date().toISOString().slice(0, 10)}.csv`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已安全导出 ${rows.length} 个 Bot 资产台账 CSV（不含任何明文 Token/密钥）`, 'success')
}

async function copyText(val: string, label = '内容') {
  if (!val) return
  try {
    await navigator.clipboard.writeText(val)
    toast(`已复制${label}：${val}`, 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}
</script>

<template>
  <div class="space-y-4">
    <!-- 顶部控制台总览与核心动作栏 -->
    <div class="card px-5 py-4">
      <div class="flex flex-wrap items-center justify-between gap-3">
        <div class="min-w-0">
          <div class="flex flex-wrap items-center gap-2">
            <h2 class="text-[16px] font-semibold tracking-tight text-[var(--ink)]">Telegram 多 Bot 矩阵管理</h2>
            <span class="badge badge-blue tabular-nums">{{ summary.total }} 个 Bot</span>
            <span v-if="summary.polling > 0" class="badge badge-green tabular-nums">
              {{ summary.polling }} 运行中
            </span>
            <span v-if="botErrorCount > 0" class="badge badge-red tabular-nums">
              {{ botErrorCount }} 异常
            </span>
          </div>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            统一管理多 Bot 接入配置、7×24 自动化引擎、广播与 Stars 变现以及关联群组治理
          </p>
        </div>

        <!-- 精简核心动作区：主 CTA + 协同广播 + 收纳运维菜单 -->
        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            class="btn btn-primary btn-sm"
            @click="addModalOpen = true; batchImportErrors = []"
          >
            <Plus class="h-3.5 w-3.5" />
            添加 / 批量导入 Bot
          </button>
          <button
            type="button"
            class="btn btn-sm"
            :disabled="bots.length === 0"
            @click="openMatrixBroadcastModal"
          >
            <Megaphone class="h-3.5 w-3.5 text-[var(--accent)]" />
            多 Bot 协同广播
          </button>
          <div class="relative">
            <button
              type="button"
              class="btn btn-sm"
              @click.stop="showMatrixOpsMenu = !showMatrixOpsMenu"
            >
              <SlidersHorizontal class="h-3.5 w-3.5 text-[var(--muted)]" />
              <span>矩阵运维</span>
              <ChevronDown class="h-3.5 w-3.5 opacity-65" />
            </button>
            <div
              v-if="showMatrixOpsMenu"
              class="fixed inset-0 z-20"
              @click="showMatrixOpsMenu = false"
            ></div>
            <div
              v-if="showMatrixOpsMenu"
              class="absolute right-0 z-30 mt-1.5 w-56 overflow-hidden rounded-[10px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
            >
              <div class="px-2.5 py-1 text-[10.5px] font-medium text-[var(--muted)]">全局矩阵大屏</div>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="bots.length === 0"
                @click="showMatrixOpsMenu = false; openGlobalBotFeedModal()"
              >
                <Activity class="h-3.5 w-3.5 text-emerald-600" />
                <span>全矩阵实时监控大屏</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="bots.length === 0"
                @click="showMatrixOpsMenu = false; openMatrixAnalyticsModal()"
              >
                <BarChart3 class="h-3.5 w-3.5 text-sky-600" />
                <span>全矩阵运营排行分析</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="bots.length === 0"
                @click="showMatrixOpsMenu = false; openMatrixSubSearchModal()"
              >
                <Search class="h-3.5 w-3.5 text-indigo-600" />
                <span>跨 Bot 全局搜受众 / 群组</span>
              </button>

              <div class="my-1 border-t border-[var(--line-subtle)]"></div>
              <div class="px-2.5 py-1 text-[10.5px] font-medium text-[var(--muted)]">批量启停与体检</div>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="Boolean(busyAction) || bots.length === 0"
                @click="showMatrixOpsMenu = false; runBatchPolling(true)"
              >
                <Play class="h-3.5 w-3.5 text-emerald-600" />
                <span>全部启动 7×24 托管</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="Boolean(busyAction) || summary.polling === 0"
                @click="showMatrixOpsMenu = false; runBatchPolling(false)"
              >
                <Square class="h-3.5 w-3.5 text-rose-500" />
                <span>全部停止托管</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="syncingAll || bots.length === 0"
                @click="showMatrixOpsMenu = false; runSyncAllBots()"
              >
                <RefreshCw class="h-3.5 w-3.5 text-[var(--muted)]" :class="{ 'animate-spin': syncingAll }" />
                <span>{{ syncingAll ? '全量在线体检中…' : '全量在线体检' }}</span>
              </button>

              <div class="my-1 border-t border-[var(--line-subtle)]"></div>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="filteredBots.length === 0"
                @click="showMatrixOpsMenu = false; exportBotsMatrixCsv()"
              >
                <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                <span>导出矩阵运行台账 CSV</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="loading"
                @click="showMatrixOpsMenu = false; loadBots(true)"
              >
                <RefreshCw class="h-3.5 w-3.5 text-[var(--muted)]" :class="{ 'animate-spin': loading }" />
                <span>刷新 Bot 列表</span>
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- 紧凑 4 维核心指标 + 快捷全局视角入口 -->
      <div class="mt-3.5 flex flex-wrap items-center justify-between gap-3 border-t border-[var(--line-subtle)] pt-3">
        <div class="grid flex-1 grid-cols-2 gap-2.5 sm:grid-cols-4">
          <button
            type="button"
            class="surface-muted flex items-baseline justify-between px-3 py-2 text-left transition hover:border-[var(--line)]"
            @click="botStatusFilter = 'all'"
          >
            <span class="text-[11px] text-[var(--muted)]">托管总数</span>
            <span class="text-[15px] font-semibold tabular-nums text-[var(--ink)]">{{ summary.total }}</span>
          </button>
          <button
            type="button"
            class="surface-muted flex items-baseline justify-between px-3 py-2 text-left transition hover:border-[var(--line)]"
            @click="botStatusFilter = botStatusFilter === 'polling' ? 'all' : 'polling'"
          >
            <span class="text-[11px] text-[var(--muted)]">长轮询运行</span>
            <span class="text-[15px] font-semibold tabular-nums text-emerald-600 dark:text-emerald-400">
              {{ summary.polling }}
            </span>
          </button>
          <button
            type="button"
            class="surface-muted flex items-baseline justify-between px-3 py-2 text-left transition hover:border-[var(--line)]"
            @click="botStatusFilter = botStatusFilter === 'webhook' ? 'all' : 'webhook'"
          >
            <span class="text-[11px] text-[var(--muted)]">在线 / Webhook</span>
            <span class="text-[15px] font-semibold tabular-nums text-[var(--accent)]">
              {{ summary.online }}<span class="text-[11px] font-normal text-[var(--muted)]"> / {{ botWebhookCount }}</span>
            </span>
          </button>
          <button
            type="button"
            class="surface-muted flex items-baseline justify-between px-3 py-2 text-left transition hover:border-[var(--line)]"
            :disabled="bots.length === 0"
            title="点击跨全部 Bot 反查受众与群组"
            @click="openMatrixSubSearchModal"
          >
            <span class="text-[11px] text-[var(--muted)]">累计受众/群组</span>
            <span class="text-[15px] font-semibold tabular-nums text-[var(--ink)]">
              {{ summary.total_subscribers }}
            </span>
          </button>
        </div>

        <div class="flex shrink-0 items-center gap-1 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-1 text-[11.5px]">
          <button
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded-[6px] px-2.5 py-1 font-medium text-[var(--ink-secondary)] transition hover:bg-[var(--surface)] hover:text-[var(--ink)] disabled:opacity-45"
            :disabled="bots.length === 0"
            @click="openGlobalBotFeedModal"
          >
            <Activity class="h-3.5 w-3.5 text-emerald-600" />
            <span>实时监控</span>
          </button>
          <button
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded-[6px] px-2.5 py-1 font-medium text-[var(--ink-secondary)] transition hover:bg-[var(--surface)] hover:text-[var(--ink)] disabled:opacity-45"
            :disabled="bots.length === 0"
            @click="openMatrixAnalyticsModal"
          >
            <BarChart3 class="h-3.5 w-3.5 text-sky-600" />
            <span>排行分析</span>
          </button>
          <button
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded-[6px] px-2.5 py-1 font-medium text-[var(--ink-secondary)] transition hover:bg-[var(--surface)] hover:text-[var(--ink)] disabled:opacity-45"
            :disabled="bots.length === 0"
            @click="openMatrixSubSearchModal"
          >
            <Search class="h-3.5 w-3.5 text-indigo-600" />
            <span>搜受众</span>
          </button>
        </div>
      </div>
    </div>

    <!-- 主从双栏工作台（左侧紧凑 296px 导航轨 + 右侧宽敞详情工作区） -->
    <div class="grid grid-cols-1 gap-4 lg:grid-cols-[296px_minmax(0,1fr)]">
      <!-- 左侧：多 Bot 矩阵目录 -->
      <div class="card flex flex-col overflow-hidden">
        <div class="space-y-2 border-b border-[var(--line-subtle)] p-3">
          <div class="flex items-center gap-1.5">
            <div class="relative flex-1">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                v-model="searchQuery"
                class="input !py-1.5 !pl-8 !pr-7 text-xs"
                placeholder="搜名称 / @用户名 / 标签…"
              />
              <button
                v-if="searchQuery"
                type="button"
                class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
                @click="searchQuery = ''"
              >
                <X class="h-3.5 w-3.5" />
              </button>
            </div>
            <button
              v-if="filteredBots.length > 0"
              type="button"
              class="btn btn-xs shrink-0 !px-2 !py-1.5"
              :class="sidebarBatchMode ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
              title="开启或退出多选批量打标 / 批量 Webhook / 批量删除"
              @click="toggleSidebarBatchMode"
            >
              <CheckSquare class="h-3.5 w-3.5" />
              <span>{{ sidebarBatchMode ? '完成' : '批量' }}</span>
            </button>
          </div>

          <!-- 状态快捷筛选 -->
          <div class="flex flex-wrap items-center gap-1 text-[11px]">
            <button
              type="button"
              class="cursor-pointer rounded-full px-2 py-0.5 transition"
              :class="
                botStatusFilter === 'all'
                  ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                  : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="botStatusFilter = 'all'"
            >
              全部 {{ bots.length }}
            </button>
            <button
              type="button"
              class="cursor-pointer rounded-full px-2 py-0.5 transition"
              :class="
                botStatusFilter === 'polling'
                  ? 'bg-emerald-600 text-white'
                  : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="botStatusFilter = botStatusFilter === 'polling' ? 'all' : 'polling'"
            >
              长轮询 {{ summary.polling }}
            </button>
            <button
              v-if="botWebhookCount > 0"
              type="button"
              class="cursor-pointer rounded-full px-2 py-0.5 transition"
              :class="
                botStatusFilter === 'webhook'
                  ? 'bg-sky-600 text-white'
                  : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="botStatusFilter = botStatusFilter === 'webhook' ? 'all' : 'webhook'"
            >
              Webhook {{ botWebhookCount }}
            </button>
            <button
              v-if="botErrorCount > 0"
              type="button"
              class="cursor-pointer rounded-full px-2 py-0.5 transition"
              :class="
                botStatusFilter === 'error'
                  ? 'bg-rose-600 text-white'
                  : 'bg-rose-50 text-rose-700 hover:bg-rose-100 dark:bg-rose-500/15 dark:text-rose-300'
              "
              @click="botStatusFilter = botStatusFilter === 'error' ? 'all' : 'error'"
            >
              异常 {{ botErrorCount }}
            </button>
          </div>

          <div v-if="allBotTags.length > 0" class="flex flex-wrap items-center gap-1">
            <button
              v-for="t in allBotTags"
              :key="t"
              type="button"
              class="cursor-pointer rounded-full px-2 py-0.5 text-[10.5px] transition"
              :class="
                filterTag === t
                  ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                  : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="filterTag = filterTag === t ? '' : t"
            >
              #{{ t }}
            </button>
          </div>

          <!-- 批量治理上下文工具栏（仅在点击「批量」模式后展开） -->
          <div
            v-if="sidebarBatchMode && filteredBots.length > 0"
            class="space-y-1.5 rounded-[8px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/50 p-2 text-[11px]"
          >
            <div class="flex items-center justify-between gap-2">
              <label class="inline-flex cursor-pointer items-center gap-1.5 font-medium text-[var(--ink)]">
                <input
                  type="checkbox"
                  class="rounded"
                  :checked="filteredBots.length > 0 && filteredBots.every((b) => checkedBotIds.has(b.id))"
                  @change="toggleCheckAllFilteredBots"
                />
                <span>全选 ({{ checkedBotIds.size }}/{{ filteredBots.length }})</span>
              </label>
              <button
                v-if="checkedBotIds.size > 0"
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-[var(--ink)]"
                @click="checkedBotIds = new Set()"
              >
                清空
              </button>
            </div>
            <div v-if="checkedBotIds.size > 0" class="flex flex-wrap items-center gap-1">
              <input
                v-model="batchTagInput"
                class="input !h-6 !w-24 !bg-[var(--surface)] !py-0 text-[11px]"
                placeholder="标签名"
              />
              <button
                type="button"
                class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                :disabled="batchGovBusy"
                @click="runBatchBotTags('add')"
              >
                +打标
              </button>
              <button
                type="button"
                class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                :disabled="batchGovBusy"
                @click="runBatchBotTags('remove')"
              >
                -去标
              </button>
              <button
                type="button"
                class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                :disabled="batchGovBusy"
                title="对已选 Bot 批量一键配置或清除自托管 HTTPS Webhook"
                @click="openBatchWebhookModal"
              >
                批Webhook
              </button>
              <button
                type="button"
                class="btn btn-danger btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                :disabled="batchGovBusy"
                @click="runBatchDeleteBots"
              >
                批删
              </button>
            </div>
          </div>
        </div>

        <div class="max-h-[72vh] flex-1 divide-y divide-[var(--line-subtle)] overflow-y-auto">
          <div v-if="loading && bots.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
            正在加载托管 Bot 列表…
          </div>
          <div
            v-else-if="filteredBots.length === 0"
            class="flex flex-col items-center justify-center gap-2.5 px-4 py-12 text-center text-xs text-[var(--muted)]"
          >
            <EntityAvatar kind="bot" seed="empty-bot-sidebar" size="xl" shape="circle" class="shadow-sm" />
            <span>{{ bots.length === 0 ? '尚未添加任何 Telegram Bot' : '当前筛选下暂无匹配的 Bot' }}</span>
            <button
              v-if="bots.length === 0"
              type="button"
              class="btn btn-primary btn-xs mt-1"
              @click="addModalOpen = true"
            >
              立即添加第一个 Bot
            </button>
          </div>

          <div
            v-for="b in filteredBots"
            :key="b.id"
            class="cursor-pointer border-l-2 px-3 py-2.5 transition"
            :class="
              selectedBotId === b.id
                ? 'border-l-[var(--accent)] bg-[var(--accent-soft)]/70'
                : 'border-l-transparent hover:bg-[var(--surface-alt)]'
            "
            @click="selectedBotId = b.id"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-2">
                <input
                  v-if="sidebarBatchMode"
                  type="checkbox"
                  class="shrink-0 rounded"
                  :checked="checkedBotIds.has(b.id)"
                  @click.stop="toggleCheckBot(b.id)"
                />
                <EntityAvatar
                  kind="bot"
                  :seed="b.id || b.bot_user_id"
                  :alt="b.name || 'Bot'"
                  :title="b.last_error ? `${b.status}：${b.last_error}` : b.status"
                  size="sm"
                  :status-dot="
                    b.status === 'Token异常'
                      ? 'red'
                      : b.status === '连接异常' || b.last_error
                        ? 'amber'
                        : b.polling_running
                          ? 'green'
                          : b.webhook_url
                            ? 'blue'
                            : 'gray'
                  "
                  :pulse-dot="b.polling_running && b.status !== 'Token异常' && !b.last_error"
                />
                <span class="truncate text-[13px] font-semibold text-[var(--ink)]">
                  {{ b.name || '未命名 Bot' }}
                </span>
              </div>
              <button
                type="button"
                class="btn btn-xs shrink-0 !px-1.5 !py-0.5 !text-[10.5px]"
                :class="b.polling_running ? '!border-emerald-300/60 !bg-emerald-50 !text-emerald-800 dark:!border-emerald-500/30 dark:!bg-emerald-500/20 dark:!text-emerald-200' : ''"
                :disabled="Boolean(busyAction)"
                :title="b.polling_running ? '点击停止 7×24 长轮询' : '点击一键启动 7×24 长轮询'"
                @click.stop="togglePollingForBot(b, !b.polling_running)"
              >
                <Square v-if="b.polling_running" class="h-2.5 w-2.5" />
                <Play v-else class="h-2.5 w-2.5" />
                {{ b.polling_running ? '运行' : '启动' }}
              </button>
            </div>

            <div class="mt-1 flex items-center justify-between gap-2 pl-4 text-[11px] text-[var(--muted)]">
              <span v-if="b.username" class="mono truncate text-[var(--accent)]">@{{ b.username }}</span>
              <span v-else class="mono truncate">ID {{ b.bot_user_id }}</span>
              <span class="shrink-0 tabular-nums">{{ b.subscriber_count }} 目标 · {{ b.auto_replies?.length ?? 0 }} 规则</span>
            </div>

            <div
              v-if="b.webhook_url || b.ai_fallback_enabled || (b.tags && b.tags.length > 0)"
              class="mt-1.5 flex flex-wrap items-center gap-1 pl-4"
            >
              <span v-if="b.webhook_url" class="badge badge-blue !py-0 !text-[10px]">Webhook</span>
              <span v-if="b.ai_fallback_enabled" class="badge badge-green !py-0 !text-[10px]">AI</span>
              <span
                v-for="t in (b.tags || []).slice(0, 3)"
                :key="t"
                class="badge badge-gray !py-0 !text-[10px]"
              >
                #{{ t }}
              </span>
              <span v-if="(b.tags || []).length > 3" class="text-[10px] text-[var(--muted)]">
                +{{ (b.tags || []).length - 3 }}
              </span>
            </div>

            <p v-if="b.last_error" class="mt-1 truncate pl-4 text-[10.5px] text-rose-600 dark:text-rose-400">
              ⚠ {{ b.last_error }}
            </p>
          </div>
        </div>
      </div>

      <!-- 右侧：当前选中 Bot 详情工作台 -->
      <div class="card flex min-w-0 flex-col overflow-hidden">
        <div
          v-if="!selectedBot"
          class="flex flex-1 flex-col items-center justify-center gap-3 py-24 text-center text-xs text-[var(--muted)]"
        >
          <div class="flex items-center -space-x-2">
            <EntityAvatar kind="bot" seed="bot-showcase-1" size="xl" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
            <EntityAvatar kind="bot" seed="bot-showcase-2" size="xl" shape="circle" class="ring-2 ring-[var(--surface)] shadow-md" />
          </div>
          <span>请在左侧选择一个 Telegram Bot，或点击右上角添加 / 批量导入 Bot Token</span>
        </div>

        <template v-else>
          <!-- Bot 身份顶栏 -->
          <div class="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--line-subtle)] px-5 py-3.5">
            <div class="flex min-w-0 items-center gap-3">
              <EntityAvatar
                kind="bot"
                :seed="selectedBot.id || selectedBot.bot_user_id"
                :alt="selectedBot.name || 'Bot'"
                size="lg"
                :status-dot="selectedBot.polling_running ? 'green' : selectedBot.webhook_url ? 'blue' : 'gray'"
                :pulse-dot="selectedBot.polling_running"
              />
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-2">
                  <h3 class="truncate text-[15px] font-semibold text-[var(--ink)]">
                    {{ selectedBot.name || '未命名 Bot' }}
                  </h3>
                  <button
                    v-if="selectedBot.username"
                    type="button"
                    class="mono inline-flex cursor-pointer items-center gap-1 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[11.5px] text-[var(--accent)] hover:underline"
                    title="点击复制 @用户名"
                    @click="copyText(`@${selectedBot.username}`, 'Bot 用户名')"
                  >
                    @{{ selectedBot.username }}
                    <Copy class="h-2.5 w-2.5 opacity-70" />
                  </button>
                  <a
                    v-if="selectedBot.username"
                    :href="`https://t.me/${selectedBot.username}`"
                    target="_blank"
                    rel="noopener noreferrer"
                    class="inline-flex items-center gap-0.5 text-[11px] text-[var(--muted)] hover:text-[var(--ink)]"
                    title="在 Telegram 中打开"
                  >
                    <ExternalLink class="h-3 w-3" />
                  </a>
                  <span
                    class="badge !py-0.5 !text-[10.5px]"
                    :class="selectedBot.polling_running ? 'badge-green' : selectedBot.webhook_url ? 'badge-blue' : 'badge-gray'"
                  >
                    {{
                      selectedBot.polling_running
                        ? '7×24 长轮询托管中'
                        : selectedBot.webhook_url
                          ? 'Webhook 接入中'
                          : '待机未启动'
                    }}
                  </span>
                  <span
                    v-if="selectedBot.status && selectedBot.status !== '正常'"
                    class="badge !py-0.5 !text-[10.5px]"
                    :class="botStatusBadgeClass(selectedBot.status)"
                    :title="selectedBot.last_error || selectedBot.status"
                  >
                    {{ selectedBot.status }}
                  </span>
                </div>
                <div class="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11px] text-[var(--muted)]">
                  <span class="mono">ID {{ selectedBot.bot_user_id }}</span>
                  <span>·</span>
                  <span class="mono">{{ selectedBot.token_masked }}</span>
                  <span>·</span>
                  <span>{{ selectedBot.can_join_groups ? '可进群' : '禁进群' }}</span>
                  <span>·</span>
                  <span>{{ selectedBot.can_read_all_group_messages ? '可读全群' : '隐私模式' }}</span>
                </div>
              </div>
            </div>

            <div class="flex shrink-0 flex-wrap items-center gap-1.5">
              <button
                v-if="bots.length >= 2"
                type="button"
                class="btn btn-xs"
                title="将本 Bot 的自动回复、AI 知识库与斜杠命令一键克隆到其他多个 Bot"
                @click="openCloneConfigModal"
              >
                <CopyPlus class="h-3 w-3" />
                克隆
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="syncingBotId === selectedBot.id"
                @click="runSyncSingleBot(selectedBot)"
              >
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': syncingBotId === selectedBot.id }" />
                同步
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :class="selectedBot.polling_running ? 'btn-danger' : 'btn-primary'"
                :disabled="Boolean(busyAction)"
                @click="togglePollingForBot(selectedBot, !selectedBot.polling_running)"
              >
                <Square v-if="selectedBot.polling_running" class="h-3 w-3" />
                <Play v-else class="h-3 w-3" />
                {{ selectedBot.polling_running ? '停止托管' : '启动长轮询' }}
              </button>
            </div>
          </div>

          <div
            v-if="selectedBot.last_error"
            class="border-b border-rose-200 bg-rose-50 px-5 py-2 text-xs text-rose-700 dark:border-rose-500/20 dark:bg-rose-500/10 dark:text-rose-300"
          >
            最近异常：{{ selectedBot.last_error }}
          </div>

          <!-- 单行清爽下划线子标签导航（绝不折行拥挤） -->
          <div class="flex items-center gap-1 overflow-x-auto border-b border-[var(--line-subtle)] bg-[var(--surface)] px-5">
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'profile'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeSubTab = 'profile'"
            >
              <Settings2 class="h-3.5 w-3.5" />
              <span>资料与设置</span>
            </button>
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'config'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="
                activeSubTab = 'config';
                if (configSection === 'menu') loadBotMenuButton();
                else if (configSection === 'rights') loadBotDefaultAdminRights(defaultRightsForChannels)
              "
            >
              <Terminal class="h-3.5 w-3.5" />
              <span>接入与菜单</span>
            </button>
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'autoreply'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeSubTab = 'autoreply'"
            >
              <MessageSquare class="h-3.5 w-3.5" />
              <span>自动化引擎</span>
              <span class="rounded-full bg-[var(--surface-alt)] px-1.5 py-0 text-[10.5px] tabular-nums text-[var(--muted)]">
                {{ selectedBot.auto_replies?.length ?? 0 }}
              </span>
            </button>
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'send'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeSubTab = 'send'"
            >
              <Send class="h-3.5 w-3.5" />
              <span>推送与变现</span>
            </button>
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'subscribers'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeSubTab = 'subscribers'; loadSubscribers(selectedBot.id)"
            >
              <Users class="h-3.5 w-3.5" />
              <span>受众与群管</span>
              <span class="rounded-full bg-[var(--surface-alt)] px-1.5 py-0 text-[10.5px] tabular-nums text-[var(--muted)]">
                {{ selectedBot.subscriber_count }}
              </span>
            </button>
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'chat_inbox'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeSubTab = 'chat_inbox'"
            >
              <MessageSquare class="h-3.5 w-3.5" />
              <span>客服对话台</span>
              <span
                v-if="botInboxUnreadTotal > 0"
                class="rounded-full bg-amber-500 px-1.5 py-0 text-[10px] font-bold tabular-nums text-white"
              >
                {{ botInboxUnreadTotal }}
              </span>
            </button>
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'events'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeSubTab = 'events'; loadBotEvents(selectedBot.id)"
            >
              <Activity class="h-3.5 w-3.5" />
              <span>实时消息流</span>
              <span
                v-if="botEvents.length > 0"
                class="rounded-full bg-[var(--surface-alt)] px-1.5 py-0 text-[10.5px] tabular-nums text-[var(--muted)]"
              >
                {{ botEvents.length }}
              </span>
            </button>
            <button
              type="button"
              class="inline-flex shrink-0 cursor-pointer items-center gap-1.5 border-b-2 px-3 py-2.5 text-xs font-medium transition"
              :class="
                activeSubTab === 'analytics'
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="activeSubTab = 'analytics'; loadBotAnalytics(selectedBot.id)"
            >
              <BarChart3 class="h-3.5 w-3.5" />
              <span>运营分析</span>
            </button>
          </div>

          <!-- Tab 1: 在线资料与基础配置（清晰双栏 + 推广深链 + 独立危险操作区） -->
          <div v-if="activeSubTab === 'profile'" class="space-y-4 p-5 text-xs">
            <div class="grid grid-cols-1 gap-4 xl:grid-cols-12">
              <div class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4 xl:col-span-7">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div class="font-semibold text-[var(--ink)]">Telegram 在线资料（多语种本地化）</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      免进 @BotFather，按语言直接同步名称、简介与启动说明
                    </div>
                  </div>
                  <div class="flex flex-wrap items-center gap-1.5">
                    <div class="w-32" title="选择 ISO 639-1 语言版本">
                      <AppSelect
                        :model-value="profileLanguageCode"
                        :options="BOT_LANGUAGE_OPTIONS"
                        size="sm"
                        @update:model-value="(v) => switchProfileLanguage(String(v))"
                      />
                    </div>
                    <button
                      type="button"
                      class="btn btn-primary btn-xs"
                      :disabled="busyAction === 'profile' || loadingLocalizedProfile"
                      @click="saveBotProfileToTg"
                    >
                      {{
                        loadingLocalizedProfile
                          ? '读取中…'
                          : busyAction === 'profile'
                            ? '同步中…'
                            : '同步至 Telegram'
                      }}
                    </button>
                  </div>
                </div>
                <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">Bot 显示名称 (1–64 字)</label>
                    <input v-model="profName" maxlength="64" class="input text-xs" placeholder="如：官方客服助手" />
                  </div>
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">主页简介 About (≤120 字)</label>
                    <input v-model="profShortDesc" maxlength="120" class="input text-xs" placeholder="展示在资料卡的一句话简介" />
                  </div>
                  <div class="sm:col-span-2">
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">
                      启动欢迎说明 Description (≤512 字，用户点 Start 前可见)
                    </label>
                    <textarea
                      v-model="profDesc"
                      rows="3"
                      maxlength="512"
                      class="textarea text-xs"
                      placeholder="介绍这个 Bot 能做什么、服务时间或官网信息…"
                    ></textarea>
                  </div>
                </div>
              </div>

              <div class="flex flex-col justify-between space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4 xl:col-span-5">
                <div class="space-y-3">
                  <div class="flex items-center justify-between gap-2">
                    <div>
                      <div class="font-semibold text-[var(--ink)]">面板标签、备注与密钥轮换</div>
                      <div class="text-[11px] text-[var(--muted)]">仅保存于本后台，支持多租户按标签隔离</div>
                    </div>
                    <button
                      type="button"
                      class="btn btn-xs"
                      :disabled="busyAction === 'meta'"
                      @click="saveBotMeta"
                    >
                      {{ busyAction === 'meta' ? '保存中…' : '保存配置' }}
                    </button>
                  </div>
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">分组标签（逗号分隔）</label>
                    <input v-model="metaTagsText" class="input text-xs" placeholder="如：客服, 品牌A, 告警" />
                  </div>
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">运营备注</label>
                    <input v-model="metaRemark" maxlength="120" class="input text-xs" placeholder="记录用途、所属业务线等" />
                  </div>
                  <form @submit.prevent="saveBotMeta">
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">
                      轮换新 Bot Token（@BotFather /revoke 后填写）
                    </label>
                    <input
                      v-model="rotateToken"
                      type="password"
                      autocomplete="new-password"
                      class="input mono text-xs"
                      placeholder="留空保持不变（密钥严格脱敏保存）"
                    />
                  </form>
                </div>
                <div class="border-t border-[var(--line-subtle)] pt-2 text-[11px] text-[var(--muted)]">
                  创建时间：{{ selectedBot.created_at }}
                </div>
              </div>
            </div>

            <!-- Deep-Link 推广渠道深链 & 一键拉进群/频道管理员直链生成器 -->
            <div
              v-if="generatedDeepLinks"
              class="space-y-2.5 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-4"
            >
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
                    <Link2 class="h-3.5 w-3.5 text-[var(--accent)]" />
                    <span>Deep-Link 渠道推广深链与一键拉管直链</span>
                  </div>
                  <div class="mt-0.5 text-[11px] text-[var(--muted)]">
                    通过私聊深链进来的用户将自动记录首触渠道（<code class="mono">start_param</code>）并在「受众与群管」统计留存
                  </div>
                </div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="text-[11px] text-[var(--muted)]">渠道参数：</span>
                  <input
                    v-model="deepLinkCampaign"
                    maxlength="64"
                    class="input mono !w-36 !bg-[var(--surface)] !py-1 text-xs"
                    placeholder="kol_alice"
                  />
                  <button
                    type="button"
                    class="btn btn-xs !border-[var(--accent-ring)] !text-[var(--accent)]"
                    title="一键创建该渠道专属的 /start <渠道参数> 差异化欢迎规则（支持自动打标与动态优惠码）"
                    @click="createDeepLinkWelcomeRule"
                  >
                    <Plus class="h-3 w-3" />
                    创建渠道欢迎规则
                  </button>
                </div>
              </div>
              <div class="grid gap-2 md:grid-cols-3">
                <div class="space-y-1 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5">
                  <div class="flex items-center justify-between">
                    <span class="font-medium text-[var(--ink)]">私聊归因深链</span>
                    <div class="flex items-center gap-1">
                      <button
                        type="button"
                        class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                        title="生成离线高清 SVG 二维码"
                        @click="openLinkQrModal('私聊归因深链二维码', generatedDeepLinks.dm)"
                      >
                        <QrCode class="h-2.5 w-2.5" />
                        码
                      </button>
                      <button
                        type="button"
                        class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                        @click="copyText(generatedDeepLinks.dm, '私聊归因深链')"
                      >
                        <Copy class="h-2.5 w-2.5" />
                        复制
                      </button>
                    </div>
                  </div>
                  <div class="mono break-all text-[10.5px] text-[var(--accent)]">{{ generatedDeepLinks.dm }}</div>
                </div>
                <div class="space-y-1 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5">
                  <div class="flex items-center justify-between">
                    <span class="font-medium text-[var(--ink)]">拉进群并授管理</span>
                    <button
                      type="button"
                      class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                      @click="copyText(generatedDeepLinks.groupAdmin, '拉群授权直链')"
                    >
                      <Copy class="h-2.5 w-2.5" />
                      复制
                    </button>
                  </div>
                  <div class="mono break-all text-[10.5px] text-[var(--muted)]">{{ generatedDeepLinks.groupAdmin }}</div>
                </div>
                <div class="space-y-1 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5">
                  <div class="flex items-center justify-between">
                    <span class="font-medium text-[var(--ink)]">拉进频道发帖管理</span>
                    <button
                      type="button"
                      class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                      @click="copyText(generatedDeepLinks.channelAdmin, '拉频道发帖直链')"
                    >
                      <Copy class="h-2.5 w-2.5" />
                      复制
                    </button>
                  </div>
                  <div class="mono break-all text-[10.5px] text-[var(--muted)]">{{ generatedDeepLinks.channelAdmin }}</div>
                </div>
              </div>
            </div>

            <!-- 系统联动与危险操作区 -->
            <div class="flex flex-wrap items-center justify-between gap-3 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 px-4 py-3">
              <div v-if="store.role === 'admin'" class="flex flex-wrap items-center gap-2">
                <span class="font-medium text-[var(--ink-secondary)]">系统告警通知：</span>
                <input
                  v-model="alertChatIdOverride"
                  class="input mono !w-44 !bg-[var(--surface)] !py-1 text-xs"
                  placeholder="可选：接收告警 Chat ID"
                />
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="Boolean(busyAction)"
                  @click="promoteAsAlertBot"
                >
                  <BellRing class="h-3 w-3 text-amber-600" />
                  设为系统告警 Bot
                </button>
              </div>
              <div v-else class="text-[11px] text-[var(--muted)]">仅管理员可变更系统告警通知 Bot</div>
              <button
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="Boolean(busyAction)"
                @click="removeSelectedBot"
              >
                <Trash2 class="h-3 w-3" />
                删除此托管 Bot
              </button>
            </div>
          </div>

          <!-- Tab 2: 接入与菜单（4 模块聚焦切换：Webhook / 斜杠命令 / Mini App / 默认管理权限） -->
          <div v-else-if="activeSubTab === 'config'" class="space-y-4 p-5 text-xs">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="segmented flex-wrap">
                <button
                  type="button"
                  class="segmented-btn !py-1 !text-[11.5px]"
                  :class="configSection === 'webhook' ? 'segmented-btn-active' : ''"
                  @click="selectConfigSection('webhook')"
                >
                  <Globe class="mr-1 inline h-3.5 w-3.5" />
                  Webhook 接入
                  <span
                    v-if="selectedBot.webhook_url"
                    class="ml-1 inline-block h-1.5 w-1.5 rounded-full bg-emerald-500"
                  ></span>
                </button>
                <button
                  type="button"
                  class="segmented-btn !py-1 !text-[11.5px]"
                  :class="configSection === 'commands' ? 'segmented-btn-active' : ''"
                  @click="selectConfigSection('commands')"
                >
                  <Terminal class="mr-1 inline h-3.5 w-3.5" />
                  斜杠命令 ({{ editCommands.length }})
                </button>
                <button
                  type="button"
                  class="segmented-btn !py-1 !text-[11.5px]"
                  :class="configSection === 'menu' ? 'segmented-btn-active' : ''"
                  @click="selectConfigSection('menu')"
                >
                  <AppWindow class="mr-1 inline h-3.5 w-3.5" />
                  Mini App 菜单
                </button>
                <button
                  type="button"
                  class="segmented-btn !py-1 !text-[11.5px]"
                  :class="configSection === 'rights' ? 'segmented-btn-active' : ''"
                  @click="selectConfigSection('rights')"
                >
                  <Shield class="mr-1 inline h-3.5 w-3.5" />
                  默认管理权限
                </button>
              </div>
            </div>

            <!-- Webhook 管理 -->
            <div v-if="configSection === 'webhook'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <Globe class="h-4 w-4 text-[var(--accent)]" />
                  <div>
                    <div class="font-semibold text-[var(--ink)]">Webhook 回调管理与长轮询切换</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      Webhook 与内置长轮询互斥：外部系统对接可绑定 HTTPS Webhook，使用本后台自动回复请清除 Webhook 后启动长轮询
                    </div>
                  </div>
                </div>
                <span class="badge" :class="selectedBot.webhook_url ? 'badge-blue' : 'badge-gray'">
                  {{ selectedBot.webhook_url ? '已绑定 Webhook' : '未绑定 Webhook' }}
                </span>
              </div>

              <div
                v-if="selectedBot.webhook_url"
                class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-[11.5px]"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span
                      v-if="selectedBot.has_webhook_secret && selectedBot.webhook_url.includes('/api/webhooks/telegram-bot/')"
                      class="badge badge-green !py-0 !text-[10px]"
                    >
                      内置 Webhook 托管运行中
                    </span>
                    <span class="mono break-all text-[var(--ink)]">{{ selectedBot.webhook_url }}</span>
                  </div>
                  <span class="tabular-nums text-[var(--muted)]">
                    待处理队列：{{ selectedBot.webhook_pending_count }}
                  </span>
                </div>
                <div v-if="selectedBot.webhook_last_error" class="mt-1 text-rose-600 dark:text-rose-400">
                  最近回调错误：{{ selectedBot.webhook_last_error }}
                </div>
              </div>

              <div class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-dashed border-[var(--accent-ring)] bg-[var(--accent-soft)]/40 px-3 py-2 text-[11px]">
                <span class="text-[var(--ink-secondary)]">
                  公网 HTTPS 部署（1Panel / Nginx 反代）推荐切换<strong>自托管 Webhook 实时推送模式</strong>，零轮询连接开销、毫秒级响应全部自动回复与 Stars 结账
                </span>
                <button
                  type="button"
                  class="btn btn-xs shrink-0"
                  @click="fillSelfHostedWebhookPreset"
                >
                  一键填入本系统 Webhook + 随机密钥
                </button>
              </div>

              <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
                <div class="sm:col-span-2">
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">HTTPS Webhook URL</label>
                  <input
                    v-model="webhookUrlInput"
                    class="input mono text-xs"
                    placeholder="https://your-domain.com/telegram/webhook"
                  />
                </div>
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">Secret Token（可选）</label>
                  <input
                    v-model="webhookSecretInput"
                    class="input mono text-xs"
                    placeholder="用于校验 X-Telegram-Bot-Api-Secret-Token"
                  />
                </div>
              </div>
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-3">
                  <label class="inline-flex items-center gap-1.5 text-[11.5px] text-[var(--ink-secondary)]">
                    <span>最大并发</span>
                    <input
                      v-model.number="webhookMaxConn"
                      type="number"
                      min="1"
                      max="100"
                      class="input !w-16 !py-0.5 text-center tabular-nums text-xs"
                    />
                  </label>
                  <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px] text-[var(--ink-secondary)]">
                    <input v-model="webhookDropPending" type="checkbox" class="rounded" />
                    <span>丢弃积压未处理消息</span>
                  </label>
                </div>
                <div class="flex flex-wrap items-center gap-2">
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="webhookProbeBusy || (!webhookUrlInput.trim() && !selectedBot.webhook_url)"
                    title="向当前 HTTPS Webhook 地址发送无害探针并核验 X-Telegram-Bot-Api-Secret-Token 反代透传"
                    @click="runTestBotWebhook"
                  >
                    <Activity class="h-3 w-3" />
                    {{ webhookProbeBusy ? '探测中…' : '自测连通与验签' }}
                  </button>
                  <button
                    v-if="selectedBot.webhook_url"
                    type="button"
                    class="btn btn-danger btn-xs"
                    :disabled="busyAction === 'webhook'"
                    @click="submitDeleteWebhook"
                  >
                    清除 Webhook
                  </button>
                  <button
                    type="button"
                    class="btn btn-primary btn-xs"
                    :disabled="busyAction === 'webhook'"
                    @click="submitSetWebhook"
                  >
                    {{ busyAction === 'webhook' ? '提交中…' : '绑定 Webhook' }}
                  </button>
                </div>
              </div>
              <div
                v-if="webhookProbeResult"
                class="space-y-1 rounded-[6px] border px-3 py-2 text-[11.5px]"
                :class="
                  webhookProbeResult.reachable
                    ? 'border-emerald-300/70 bg-emerald-50/70 text-emerald-900 dark:border-emerald-500/30 dark:bg-emerald-500/10 dark:text-emerald-200'
                    : 'border-rose-300/70 bg-rose-50/70 text-rose-900 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-200'
                "
              >
                <div class="flex flex-wrap items-center justify-between gap-2 font-medium">
                  <span>{{ webhookProbeResult.message }}</span>
                  <span class="mono text-[10.5px] tabular-nums">
                    HTTP {{ webhookProbeResult.status_code }} · {{ webhookProbeResult.latency_ms }}ms
                    {{ webhookProbeResult.secret_verified ? ' · Secret 验签通过' : '' }}
                  </span>
                </div>
                <div v-if="webhookProbeResult.response_preview" class="mono truncate text-[10.5px] opacity-80">
                  响应预览：{{ webhookProbeResult.response_preview }}
                </div>
              </div>
            </div>

            <!-- 斜杠命令菜单编辑 -->
            <div v-else-if="configSection === 'commands'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div class="font-semibold text-[var(--ink)]">斜杠命令菜单（setMyCommands · 分作用域）</div>
                  <div class="text-[11px] text-[var(--muted)]">
                    可分别配置「默认全局 / 仅私聊 / 仅群聊 / 仅群管理员」四套独立斜杠命令菜单
                  </div>
                </div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <button type="button" class="btn btn-xs" @click="fillStarterCommands">
                    填充客服模板
                  </button>
                  <button type="button" class="btn btn-xs" @click="addCommandRow">
                    <Plus class="h-3 w-3" />
                    添加命令
                  </button>
                  <button
                    type="button"
                    class="btn btn-primary btn-xs"
                    :disabled="busyAction === 'commands' || loadingScopedCommands"
                    @click="saveBotCommands"
                  >
                    {{ busyAction === 'commands' ? '同步中…' : '同步当前作用域至 Telegram' }}
                  </button>
                </div>
              </div>

              <div class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] bg-[var(--surface-alt)] px-2.5 py-2">
                <div class="segmented">
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="commandScope === 'default' ? 'segmented-btn-active' : ''"
                    :disabled="loadingScopedCommands"
                    @click="switchCommandScope('default')"
                  >
                    默认全局
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="commandScope === 'all_private_chats' ? 'segmented-btn-active' : ''"
                    :disabled="loadingScopedCommands"
                    @click="switchCommandScope('all_private_chats')"
                  >
                    仅私聊
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="commandScope === 'all_group_chats' ? 'segmented-btn-active' : ''"
                    :disabled="loadingScopedCommands"
                    @click="switchCommandScope('all_group_chats')"
                  >
                    仅群聊
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="commandScope === 'all_chat_administrators' ? 'segmented-btn-active' : ''"
                    :disabled="loadingScopedCommands"
                    @click="switchCommandScope('all_chat_administrators')"
                  >
                    仅群管理员
                  </button>
                </div>
                <div class="flex items-center gap-2">
                  <div class="w-36" title="按用户客户端语言配置专属斜杠命令菜单 (language_code)">
                    <AppSelect
                      :model-value="commandLanguageCode"
                      :options="BOT_LANGUAGE_OPTIONS"
                      size="sm"
                      @update:model-value="(v) => switchCommandScope(commandScope, String(v))"
                    />
                  </div>
                  <span v-if="loadingScopedCommands" class="text-[11px] text-[var(--muted)]">
                    拉取中…
                  </span>
                </div>
              </div>

              <div v-if="editCommands.length === 0" class="py-5 text-center text-[11.5px] text-[var(--muted)]">
                当前未配置任何斜杠命令，点击「添加命令」或「填充客服模板」开始编辑（空列表同步可清空已有菜单）
              </div>
              <div v-else class="space-y-2">
                <div
                  v-for="(cmd, idx) in editCommands"
                  :key="idx"
                  class="flex flex-wrap items-center gap-2"
                >
                  <div class="relative w-36 shrink-0">
                    <span class="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 mono text-[var(--muted)]">/</span>
                    <input
                      v-model="cmd.command"
                      maxlength="32"
                      class="input mono !pl-6 !py-1 text-xs"
                      placeholder="start"
                    />
                  </div>
                  <input
                    v-model="cmd.description"
                    maxlength="256"
                    class="input min-w-[180px] flex-1 !py-1 text-xs"
                    placeholder="命令功能说明（如：开始使用与主菜单）"
                  />
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs text-rose-600"
                    @click="editCommands.splice(idx, 1)"
                  >
                    <Trash2 class="h-3.5 w-3.5" />
                  </button>
                </div>
              </div>
            </div>

            <!-- Telegram Mini App / WebApp 左下角菜单按钮 -->
            <div v-else-if="configSection === 'menu'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <AppWindow class="h-4 w-4 text-[var(--accent)]" />
                  <div>
                    <div class="font-semibold text-[var(--ink)]">聊天左下角菜单按钮 & Mini App（setChatMenuButton）</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      可将聊天框左下角按钮绑定为 Telegram Mini App (WebApp) 入口，或保持默认斜杠命令菜单
                    </div>
                  </div>
                </div>
                <div class="flex items-center gap-1.5">
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="loadingMenuBtn"
                    @click="loadBotMenuButton"
                  >
                    {{ loadingMenuBtn ? '读取中…' : '读取当前配置' }}
                  </button>
                  <button
                    type="button"
                    class="btn btn-primary btn-xs"
                    :disabled="busyAction === 'menu_btn'"
                    @click="saveBotMenuButton"
                  >
                    {{ busyAction === 'menu_btn' ? '保存中…' : '同步按钮至 Telegram' }}
                  </button>
                </div>
              </div>
              <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">按钮模式</label>
                  <AppSelect
                    v-model="menuBtnKind"
                    :options="[
                      { value: 'default', label: 'Telegram 默认' },
                      { value: 'commands', label: '斜杠命令菜单 (/)' },
                      { value: 'web_app', label: '启动 Mini App (WebApp)' },
                    ]"
                    size="sm"
                  />
                </div>
                <template v-if="menuBtnKind === 'web_app'">
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">按钮标题（1–64 字）</label>
                    <input v-model="menuBtnText" maxlength="64" class="input text-xs" placeholder="如：打开商城 / 启动应用" />
                  </div>
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">Mini App HTTPS 地址</label>
                    <input v-model="menuBtnUrl" class="input mono text-xs" placeholder="https://app.example.com" />
                  </div>
                </template>
              </div>
            </div>

            <!-- 默认推荐管理员权限（setMyDefaultAdministratorRights） -->
            <div v-else-if="configSection === 'rights'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <Shield class="h-4 w-4 text-emerald-600" />
                  <div>
                    <div class="font-semibold text-[var(--ink)]">入群 / 频道推荐默认管理员权限（setMyDefaultAdministratorRights）</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      当群主或频道主通过拉群/频道链接添加该 Bot 为管理员时，Telegram 将自动预勾选以下推荐权限项，减少漏勾权限导致防广告/发帖失败。
                    </div>
                  </div>
                </div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <button
                    type="button"
                    class="btn btn-xs"
                    :class="!defaultRightsForChannels ? 'border-[var(--accent)] text-[var(--accent)]' : ''"
                    @click="loadBotDefaultAdminRights(false)"
                  >
                    群组权限
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs"
                    :class="defaultRightsForChannels ? 'border-[var(--accent)] text-[var(--accent)]' : ''"
                    @click="loadBotDefaultAdminRights(true)"
                  >
                    频道权限
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs"
                    @click="applyDefaultAdminRightsPreset(defaultRightsForChannels ? 'channel_ops' : 'group_guard')"
                  >
                    套用推荐预设
                  </button>
                  <button
                    type="button"
                    class="btn btn-primary btn-xs"
                    :disabled="savingDefaultRights || loadingDefaultRights"
                    @click="saveBotDefaultAdminRights"
                  >
                    {{ savingDefaultRights ? '同步中…' : '同步权限至 Telegram' }}
                  </button>
                </div>
              </div>
              <div class="grid grid-cols-2 gap-2 sm:grid-cols-3 lg:grid-cols-4">
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]">
                  <input v-model="defaultAdminRights.can_manage_chat" type="checkbox" class="rounded" />
                  <span>管理聊天 (manage_chat)</span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]">
                  <input v-model="defaultAdminRights.can_delete_messages" type="checkbox" class="rounded" />
                  <span>删除消息 (防广告必备)</span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]">
                  <input v-model="defaultAdminRights.can_invite_users" type="checkbox" class="rounded" />
                  <span>邀请链接 / 入群审批</span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]">
                  <input v-model="defaultAdminRights.can_change_info" type="checkbox" class="rounded" />
                  <span>修改名称/简介</span>
                </label>
                <label
                  v-if="!defaultRightsForChannels"
                  class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]"
                >
                  <input v-model="defaultAdminRights.can_restrict_members" type="checkbox" class="rounded" />
                  <span>禁言/封禁成员 (验证门禁必备)</span>
                </label>
                <label
                  v-if="!defaultRightsForChannels"
                  class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]"
                >
                  <input v-model="defaultAdminRights.can_pin_messages" type="checkbox" class="rounded" />
                  <span>置顶/清置顶消息</span>
                </label>
                <label
                  v-if="!defaultRightsForChannels"
                  class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]"
                >
                  <input v-model="defaultAdminRights.can_manage_topics" type="checkbox" class="rounded" />
                  <span>管理话题论坛 (Forum)</span>
                </label>
                <label
                  v-if="defaultRightsForChannels"
                  class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]"
                >
                  <input v-model="defaultAdminRights.can_post_messages" type="checkbox" class="rounded" />
                  <span>频道发帖 (搬运/广播必备)</span>
                </label>
                <label
                  v-if="defaultRightsForChannels"
                  class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px]"
                >
                  <input v-model="defaultAdminRights.can_edit_messages" type="checkbox" class="rounded" />
                  <span>编辑频道帖文</span>
                </label>
              </div>
            </div>
          </div>

          <!-- Tab 3: 自动化引擎（5 大模块聚焦切换 + 顶部统一保存栏） -->
          <div v-else-if="activeSubTab === 'autoreply'" class="space-y-4 p-5 text-xs">
            <!-- 顶部统一命令栏 -->
            <div class="flex flex-wrap items-center justify-between gap-2.5 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-3">
              <div class="flex min-w-0 items-center gap-2.5">
                <span
                  class="h-2.5 w-2.5 shrink-0 rounded-full"
                  :class="selectedBot.polling_running || selectedBot.webhook_url ? 'bg-emerald-500' : 'bg-zinc-400'"
                ></span>
                <div class="min-w-0">
                  <div class="font-semibold text-[var(--ink)]">
                    {{
                      selectedBot.polling_running
                        ? '自动化引擎运行中（7×24 长轮询）'
                        : selectedBot.webhook_url
                          ? '自动化引擎运行中（Webhook 模式）'
                          : '自动化引擎未启动（保存后启动长轮询或 Webhook 即生效）'
                    }}
                  </div>
                  <div class="text-[11px] text-[var(--muted)]">
                    切换下方模块不会丢失未保存修改，编辑完成后点右侧「保存全部配置」一次提交；模板变量：<code class="mono">{first_name}</code> <code class="mono">{username}</code> <code class="mono">{bot_name}</code> <code class="mono">{date}</code> <code class="mono">{time}</code>
                  </div>
                </div>
              </div>
              <div class="flex shrink-0 flex-wrap items-center gap-1.5">
                <input
                  ref="blueprintImportInput"
                  type="file"
                  accept="application/json,.json"
                  class="hidden"
                  @change="onImportBotBlueprintJson"
                />
                <div class="relative">
                  <button
                    type="button"
                    class="btn btn-xs"
                    @click.stop="showBlueprintMenu = !showBlueprintMenu"
                  >
                    <Download class="h-3 w-3" />
                    <span>蓝图</span>
                    <ChevronDown class="h-3 w-3 opacity-65" />
                  </button>
                  <div
                    v-if="showBlueprintMenu"
                    class="fixed inset-0 z-20"
                    @click="showBlueprintMenu = false"
                  ></div>
                  <div
                    v-if="showBlueprintMenu"
                    class="absolute right-0 z-30 mt-1 w-44 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
                  >
                    <button
                      type="button"
                      class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                      @click="showBlueprintMenu = false; exportBotBlueprintJson()"
                    >
                      <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                      <span>导出配置蓝图 JSON</span>
                    </button>
                    <button
                      type="button"
                      class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                      @click="showBlueprintMenu = false; blueprintImportInput?.click()"
                    >
                      <Upload class="h-3.5 w-3.5 text-[var(--muted)]" />
                      <span>导入配置蓝图 JSON</span>
                    </button>
                  </div>
                </div>
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="busyAction === 'autoreply'"
                  @click="saveAutoReplyConfig"
                >
                  {{ busyAction === 'autoreply' ? '保存中…' : '保存全部配置' }}
                </button>
              </div>
            </div>

            <!-- 5 大自动化子模块导航（带实时启用指示灯，告别十屏纵向堆叠） -->
            <div class="segmented flex-wrap">
              <button
                type="button"
                class="segmented-btn !py-1 !text-[11.5px]"
                :class="autoReplySection === 'rules' ? 'segmented-btn-active' : ''"
                @click="autoReplySection = 'rules'"
              >
                <MessageSquare class="mr-1 inline h-3.5 w-3.5" />
                回复规则与键盘 ({{ activeAutoReplyRulesCount }}/{{ editRules.length }})
              </button>
              <button
                type="button"
                class="segmented-btn !py-1 !text-[11.5px]"
                :class="autoReplySection === 'ai_handoff' ? 'segmented-btn-active' : ''"
                @click="autoReplySection = 'ai_handoff'"
              >
                <Sparkles class="mr-1 inline h-3.5 w-3.5" />
                AI 与人工转接
                <span
                  v-if="aiHandoffActive"
                  class="ml-1 inline-block h-1.5 w-1.5 rounded-full bg-emerald-500"
                ></span>
              </button>
              <button
                type="button"
                class="segmented-btn !py-1 !text-[11.5px]"
                :class="autoReplySection === 'group_guard' ? 'segmented-btn-active' : ''"
                @click="autoReplySection = 'group_guard'"
              >
                <Shield class="mr-1 inline h-3.5 w-3.5" />
                群守卫与欢迎
                <span
                  v-if="groupGuardActive"
                  class="ml-1 inline-block h-1.5 w-1.5 rounded-full bg-emerald-500"
                ></span>
              </button>
              <button
                type="button"
                class="segmented-btn !py-1 !text-[11.5px]"
                :class="autoReplySection === 'growth_monetize' ? 'segmented-btn-active' : ''"
                @click="autoReplySection = 'growth_monetize'"
              >
                <Megaphone class="mr-1 inline h-3.5 w-3.5" />
                涨粉与变现
                <span
                  v-if="growthMonetizeActive"
                  class="ml-1 inline-block h-1.5 w-1.5 rounded-full bg-emerald-500"
                ></span>
              </button>
              <button
                type="button"
                class="segmented-btn !py-1 !text-[11.5px]"
                :class="autoReplySection === 'sandbox' ? 'segmented-btn-active' : ''"
                @click="autoReplySection = 'sandbox'"
              >
                <FlaskConical class="mr-1 inline h-3.5 w-3.5" />
                离线沙盒测试
              </button>
            </div>

            <div class="flex flex-col gap-4">
            <!-- AI + 企业知识库私聊兜底 -->
            <div v-if="autoReplySection === 'ai_handoff'" class="space-y-2.5 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <label class="flex cursor-pointer items-center justify-between gap-2">
                <span class="flex items-center gap-2">
                  <Sparkles class="h-4 w-4 text-[var(--accent)]" />
                  <span>
                    <span class="font-semibold text-[var(--ink)]">启用 AI 大模型 + 企业知识库私聊兜底回复</span>
                    <span class="block text-[11px] text-[var(--muted)]">
                      当私聊消息未命中下方任何静态规则时，自动带最近 6 轮多轮对话记忆调用 AI 引擎并检索企业 FAQ 知识库回答客户
                    </span>
                  </span>
                </span>
                <input v-model="aiFallbackEnabled" type="checkbox" class="h-4 w-4 rounded" />
              </label>
              <div v-if="aiFallbackEnabled" class="grid grid-cols-1 gap-2.5 pt-1 sm:grid-cols-2">
                <div>
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">限定知识库分类（逗号分隔，留空用全库）</label>
                  <input v-model="kbCategoriesText" class="input text-xs" placeholder="如：售后, 报价" />
                </div>
                <div>
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">专属人设 / 补充提示词（可选）</label>
                  <input v-model="aiPromptInput" class="input text-xs" placeholder="如：保持简短专业，引导用户点击官网链接" />
                </div>
              </div>
            </div>

            <!-- 客户私聊实时抄送 / 人工客服通知群转接（Admin Handoff） -->
            <div v-if="autoReplySection === 'ai_handoff'" class="space-y-2.5 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <BellRing class="h-4 w-4 text-sky-600" />
                  <div>
                    <div class="font-semibold text-[var(--ink)]">客户私聊实时抄送 / 客服通知群转接（Admin Handoff）</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      双向工单模式：客户来信（含无文字的付款截图/PDF/语音/名片原件）实时转发到你的 Telegram 客服群/个人号；客服直接<strong>引用回复 (Reply)</strong> 通知卡片或转发原件（支持文字/图片/PDF/语音），Bot 自动匿名代回原客户并贴 👍 确认送达！
                    </div>
                  </div>
                </div>
              </div>
              <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-12">
                <div class="sm:col-span-5">
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">触发转发策略</label>
                  <AppSelect v-model="adminForwardMode" :options="ADMIN_FORWARD_MODE_OPTIONS" size="sm" />
                </div>
                <div class="sm:col-span-4">
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                    目标管理员 / 客服通知群 Chat ID
                  </label>
                  <input
                    v-model="adminForwardChatId"
                    class="input mono !py-1 text-xs"
                    placeholder="-1001987654321、-1001987654321#话题ID 或 管理员数字ID"
                  />
                </div>
                <div class="sm:col-span-3">
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">或从已收录目标快选</label>
                  <AppSelect
                    :model-value="''"
                    :options="subscriberQuickPickOptions"
                    size="sm"
                    @update:model-value="(v) => { if (v) adminForwardChatId = String(v) }"
                  />
                </div>
              </div>
            </div>

            <!-- 工作时段与非工作时间自动值守回复 -->
            <div v-if="autoReplySection === 'ai_handoff'" class="space-y-2.5 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div class="font-semibold text-[var(--ink)]">人工值班时段 & 非工作时间自动值守回复</div>
                  <div class="text-[11px] text-[var(--muted)]">
                    超出工作时段（支持跨午夜，留空表示 7×24 值班）时，未命中静态规则的私聊优先发送离岗提示并按单用户冷却防刷屏；<code class="mono">/start</code> 与自助按钮菜单全天候不受影响。
                  </div>
                </div>
                <button
                  v-if="dutyActiveStart || dutyActiveEnd || offHoursReplyText"
                  type="button"
                  class="btn btn-ghost btn-xs text-rose-500"
                  @click="dutyActiveStart = ''; dutyActiveEnd = ''; offHoursReplyText = ''"
                >
                  重置为 7×24
                </button>
              </div>
              <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-12">
                <div class="sm:col-span-4">
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">工作开始时间 (HH:MM)</label>
                  <input v-model="dutyActiveStart" type="time" class="input mono !py-1 text-xs" />
                </div>
                <div class="sm:col-span-4">
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">工作结束时间 (HH:MM)</label>
                  <input v-model="dutyActiveEnd" type="time" class="input mono !py-1 text-xs" />
                </div>
                <div class="sm:col-span-4">
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">同用户冷却（分钟，0–1440）</label>
                  <input
                    v-model.number="offHoursCooldownMins"
                    type="number"
                    min="0"
                    max="1440"
                    class="input tabular-nums !py-1 text-xs"
                    placeholder="30"
                  />
                </div>
              </div>
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  非工作时段自动值守文案（HTML，支持 <code class="mono">{first_name}</code> / <code class="mono">{bot_name}</code> 与 <code class="mono">{您好|嗨}</code> Spintax）
                </label>
                <textarea
                  v-model="offHoursReplyText"
                  rows="2"
                  class="textarea text-xs"
                  placeholder="🌙 {您好|嗨} {first_name}，当前为非人工值班时段（工作时间 09:00–22:00），您的留言已登记，上班后优先回复您！"
                ></textarea>
              </div>
            </div>

            <!-- 底部常驻快捷键盘菜单（ReplyKeyboardMarkup，可折叠收纳） -->
            <div v-if="autoReplySection === 'rules'" class="space-y-2.5 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <button
                  type="button"
                  class="flex cursor-pointer items-center gap-2 text-left"
                  @click="showPersistentKeyboardEditor = !showPersistentKeyboardEditor"
                >
                  <ChevronDown
                    class="h-4 w-4 text-[var(--muted)] transition-transform"
                    :class="showPersistentKeyboardEditor ? '' : '-rotate-90'"
                  />
                  <div>
                    <div class="flex flex-wrap items-center gap-2 font-semibold text-[var(--ink)]">
                      <span>私聊底部常驻快捷键盘（ReplyKeyboardMarkup）</span>
                      <span
                        class="badge !py-0 !text-[10px]"
                        :class="persistentKeyboardPreviewRows.length > 0 ? 'badge-green' : 'badge-gray'"
                      >
                        {{ persistentKeyboardPreviewRows.length > 0 ? `已配 ${persistentKeyboardPreviewRows.length} 行` : '未配置' }}
                      </span>
                    </div>
                    <div class="text-[11px] text-[var(--muted)]">
                      固定在聊天输入框下方的常驻菜单栏，用户 <code class="mono">/start</code> 时自动挂载；每行一排，按钮用 <code class="mono">|</code> 分隔
                    </div>
                  </div>
                </button>
                <div v-if="showPersistentKeyboardEditor" class="flex flex-wrap items-center gap-1.5">
                  <button type="button" class="btn btn-xs" @click="applyPersistentKeyboardPreset('sales')">
                    套用电商销售菜单
                  </button>
                  <button type="button" class="btn btn-xs" @click="applyPersistentKeyboardPreset('support')">
                    套用客服引流菜单
                  </button>
                  <button
                    v-if="persistentKeyboardText.trim()"
                    type="button"
                    class="btn btn-ghost btn-xs text-rose-500"
                    @click="applyPersistentKeyboardPreset('clear')"
                  >
                    清空
                  </button>
                </div>
              </div>
              <div v-if="showPersistentKeyboardEditor" class="grid grid-cols-1 gap-2.5 lg:grid-cols-12">
                <div class="lg:col-span-7">
                  <textarea
                    v-model="persistentKeyboardText"
                    rows="3"
                    class="input w-full font-mono text-xs"
                    placeholder="每行一排，按钮间用 | 分隔，例如：&#10;💰 套餐报价 | 📦 查询订单&#10;🎁 领取福利 | 📞 人工客服"
                  ></textarea>
                  <div class="mt-1.5">
                    <input
                      v-model="persistentKeyboardPlaceholder"
                      maxlength="64"
                      class="input !py-1 text-xs"
                      placeholder="可选输入框占位提示语（input_field_placeholder，最多 64 字）"
                    />
                  </div>
                </div>
                <div class="rounded-[6px] bg-[var(--surface-alt)] p-2.5 lg:col-span-5">
                  <div class="mb-1.5 text-[10.5px] font-medium text-[var(--muted)]">
                    Telegram 底部键盘实时预览（{{ persistentKeyboardPreviewRows.length }} 行）
                  </div>
                  <div v-if="persistentKeyboardPreviewRows.length === 0" class="py-4 text-center text-[11px] text-[var(--muted)]">
                    留空则不挂载底部常驻菜单
                  </div>
                  <div v-else class="space-y-1.5">
                    <div
                      v-for="(row, rIdx) in persistentKeyboardPreviewRows"
                      :key="rIdx"
                      class="grid gap-1.5"
                      :style="{ gridTemplateColumns: `repeat(${row.length}, minmax(0, 1fr))` }"
                    >
                      <div
                        v-for="(label, cIdx) in row"
                        :key="cIdx"
                        class="truncate rounded-[6px] border border-[var(--line)] bg-[var(--surface)] px-2 py-1.5 text-center text-[11px] font-medium text-[var(--ink)] shadow-xs"
                      >
                        {{ label }}
                      </div>
                    </div>
                  </div>
                </div>
              </div>
            </div>

            <!-- 入群申请自动审批 + 免 /start 私聊欢迎漏斗 + 群新成员自动欢迎 -->
            <div v-if="autoReplySection === 'group_guard'" class="grid grid-cols-1 gap-4 lg:grid-cols-2">
              <div class="space-y-2.5 rounded-[8px] border border-[var(--line-subtle)] p-4">
                <div class="font-semibold text-[var(--ink)]">入群/频道申请自动审批漏斗（chat_join_request）</div>
                <p class="text-[11px] text-[var(--muted)]">
                  用户点击「需审批邀请链接」申请加群/频道时，Telegram 允许 Bot 无需 <code class="mono">/start</code> 立即主动私聊触达并放行！
                </p>
                <div class="flex flex-wrap items-center gap-4">
                  <label class="inline-flex cursor-pointer items-center gap-1.5 text-[var(--ink)]">
                    <input v-model="autoApproveJoinRequests" type="checkbox" class="rounded" />
                    <span>自动审批放行</span>
                  </label>
                  <label class="inline-flex cursor-pointer items-center gap-1.5 text-[var(--ink)]">
                    <input v-model="joinRequestAutoCrm" type="checkbox" class="rounded" />
                    <span>自动写入 CRM 线索池</span>
                  </label>
                </div>
                <div>
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                    自动私聊欢迎文案（HTML，支持 <code class="mono">{first_name}</code> / <code class="mono">{chat_title}</code>，留空不发）
                  </label>
                  <textarea
                    v-model="joinRequestWelcomeText"
                    rows="2"
                    class="textarea text-xs"
                    placeholder="欢迎 {first_name} 申请加入「{chat_title}」！点击下方领取新人福利…"
                  ></textarea>
                </div>
                <div>
                  <input
                    v-model="joinRequestWelcomePhotoUrl"
                    class="input mono !py-1 text-xs"
                    placeholder="可选私聊欢迎海报 HTTPS URL（发图文欢迎卡，留空发纯文本；配文 ≤1024 字）"
                  />
                </div>
                <div class="space-y-1">
                  <div class="flex items-center justify-between text-[11px] text-[var(--muted)]">
                    <span>私聊欢迎附带 CTA 按钮</span>
                    <button type="button" class="text-[var(--accent)] hover:underline" @click="addButtonRowTo(joinRequestWelcomeButtons)">
                      + 加一行按钮
                    </button>
                  </div>
                  <div v-for="(row, rIdx) in joinRequestWelcomeButtons" :key="rIdx" class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-1.5">
                    <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-12 gap-1">
                      <input v-model="btn.text" class="input col-span-3 !py-0.5 text-[11px]" placeholder="按钮文字" />
                      <select
                        :value="botBtnKind(btn)"
                        class="input col-span-3 !py-0.5 text-[11px]"
                        @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                      >
                        <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                          {{ opt.label }}
                        </option>
                      </select>
                      <input
                        :value="botBtnValue(btn)"
                        class="input mono col-span-5 !py-0.5 text-[11px]"
                        :placeholder="botBtnPlaceholder(btn)"
                        @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                      />
                      <button type="button" class="btn btn-ghost btn-xs col-span-1 text-rose-500" @click="row.splice(bIdx, 1)">
                        <X class="h-3 w-3" />
                      </button>
                    </div>
                  </div>
                </div>
              </div>

              <div class="space-y-2.5 rounded-[8px] border border-[var(--line-subtle)] p-4">
                <label class="flex cursor-pointer items-center justify-between gap-2">
                  <span>
                    <span class="font-semibold text-[var(--ink)]">群新成员入群自动欢迎卡片（new_chat_members）</span>
                    <span class="block text-[11px] text-[var(--muted)]">
                      真人成员加入 Bot 所在群组时自动发欢迎卡片（自动跳过机器人账号）
                    </span>
                  </span>
                  <input v-model="groupWelcomeEnabled" type="checkbox" class="h-4 w-4 rounded" />
                </label>
                <div>
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                    群内欢迎文案（HTML，支持 <code class="mono">{first_name}</code> / <code class="mono">{username}</code> / <code class="mono">{chat_title}</code>）
                  </label>
                  <textarea
                    v-model="groupWelcomeText"
                    rows="3"
                    class="textarea text-xs"
                    placeholder="🎉 欢迎 {first_name} 加入「{chat_title}」！请先查看置顶群规。"
                  ></textarea>
                </div>
                <div class="grid grid-cols-1 gap-2 sm:grid-cols-12">
                  <input
                    v-model="groupWelcomePhotoUrl"
                    class="input mono !py-1 text-xs sm:col-span-8"
                    placeholder="可选群欢迎海报 HTTPS URL（图文欢迎卡，留空发纯文本；配文 ≤1024 字）"
                  />
                  <label class="flex items-center gap-1.5 text-[11px] text-[var(--ink-secondary)] sm:col-span-4">
                    <span class="shrink-0">防刷屏自毁(分):</span>
                    <input
                      v-model.number="groupWelcomeAutoDeleteMins"
                      type="number"
                      min="0"
                      max="60"
                      class="input !py-1 text-center tabular-nums text-xs"
                      placeholder="0=不自毁"
                      title="0 表示保留；1–60 表示欢迎卡片发出指定分钟后持久化自动撤回清理群聊"
                    />
                  </label>
                </div>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px] text-[var(--ink-secondary)]">
                  <input v-model="groupDeleteServiceMessages" type="checkbox" class="rounded" />
                  <span>自动秒删群内「进群 / 退群 / 置顶」等蓝色系统服务消息（大群清屏防刷屏，需 Bot 删帖权）</span>
                </label>
                <div class="space-y-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2.5">
                  <div class="flex flex-wrap items-center justify-between gap-2">
                    <label class="inline-flex cursor-pointer items-center gap-1.5 font-medium text-[var(--ink)]">
                      <input v-model="groupCaptchaEnabled" type="checkbox" class="rounded" />
                      <span>🛡️ 开启进群真人点击验证门禁（防广告机器人进群即刷屏）</span>
                    </label>
                    <label class="inline-flex items-center gap-1 text-[11px] text-[var(--muted)]">
                      <span>验证卡自动清理</span>
                      <input
                        v-model.number="groupCaptchaTimeoutMins"
                        type="number"
                        min="1"
                        max="15"
                        class="input !h-6 w-14 !bg-[var(--surface)] !py-0 text-center tabular-nums text-[11px]"
                      />
                      <span>分钟</span>
                    </label>
                  </div>
                  <p class="text-[10.5px] text-[var(--muted)]">
                    需 Bot 拥有「封禁/限制成员」管理权限：新成员入群立即临时禁言，仅<strong>新成员本人</strong>点击验证按钮才解除发言限制并自动删除验证提示卡。
                  </p>
                  <textarea
                    v-if="groupCaptchaEnabled"
                    v-model="groupCaptchaPrompt"
                    rows="2"
                    class="input w-full !bg-[var(--surface)] text-[11px]"
                    placeholder="可选自定义提示文案（留空使用默认防机器人验证文案；支持 {first_name} / {chat_title} / {timeout_mins}）"
                  ></textarea>
                </div>
                <div class="space-y-1">
                  <div class="flex items-center justify-between text-[11px] text-[var(--muted)]">
                    <span>群欢迎卡片 CTA 按钮</span>
                    <button type="button" class="text-[var(--accent)] hover:underline" @click="addButtonRowTo(groupWelcomeButtons)">
                      + 加一行按钮
                    </button>
                  </div>
                  <div v-for="(row, rIdx) in groupWelcomeButtons" :key="rIdx" class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-1.5">
                    <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-12 gap-1">
                      <input v-model="btn.text" class="input col-span-3 !py-0.5 text-[11px]" placeholder="按钮文字" />
                      <select
                        :value="botBtnKind(btn)"
                        class="input col-span-3 !py-0.5 text-[11px]"
                        @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                      >
                        <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                          {{ opt.label }}
                        </option>
                      </select>
                      <input
                        :value="botBtnValue(btn)"
                        class="input mono col-span-5 !py-0.5 text-[11px]"
                        :placeholder="botBtnPlaceholder(btn)"
                        @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                      />
                      <button type="button" class="btn btn-ghost btn-xs col-span-1 text-rose-500" @click="row.splice(bIdx, 1)">
                        <X class="h-3 w-3" />
                      </button>
                    </div>
                  </div>
                </div>
              </div>
            </div>

            <!-- Inline Mode 全网内联卡片库（@bot 关键词 任意聊天随打随发） -->
            <div v-if="autoReplySection === 'growth_monetize'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div class="flex flex-wrap items-center gap-2 font-semibold text-[var(--ink)]">
                    <span>Inline Mode 全网内联卡片库（<code class="mono">@{{ selectedBot.username || 'bot' }} 关键词</code>）</span>
                    <span
                      class="badge !py-0 !text-[10.5px]"
                      :class="selectedBot.supports_inline_queries ? 'badge-green' : 'badge-amber'"
                    >
                      {{ selectedBot.supports_inline_queries ? '已开启 Inline Mode' : '未在 @BotFather 开启 /setinline' }}
                    </span>
                  </div>
                  <div class="mt-0.5 text-[11px] text-[var(--muted)]">
                    无需把 Bot 拉入对方群聊：用户在任意群/私聊输入框键入 <code class="mono">@{{ selectedBot.username || 'bot' }} 关键词</code> 即可弹出以下卡片一键转发（点击「保存全部规则」生效）
                  </div>
                </div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <button type="button" class="btn btn-xs" @click="fillSampleInlineArticle">
                    插入推广卡示例
                  </button>
                  <button type="button" class="btn btn-xs" @click="addInlineArticle">
                    <Plus class="h-3 w-3" />
                    新增内联卡片
                  </button>
                </div>
              </div>

              <div
                v-if="editInlineArticles.length === 0"
                class="rounded-[6px] border border-dashed border-[var(--line)] py-4 text-center text-[11.5px] text-[var(--muted)]"
              >
                暂未配置 Inline Mode 内联卡片，点击「插入推广卡示例」或「新增内联卡片」创建
              </div>
              <div v-else class="space-y-2.5">
                <div
                  v-for="(art, aIdx) in editInlineArticles"
                  :key="art.id"
                  class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3"
                >
                  <div class="flex flex-wrap items-center justify-between gap-2">
                    <label class="inline-flex cursor-pointer items-center gap-1.5 font-medium text-[var(--ink)]">
                      <input v-model="art.enabled" type="checkbox" class="rounded" />
                      <span>卡片 #{{ aIdx + 1 }}</span>
                    </label>
                    <div class="flex items-center gap-2">
                      <select
                        v-model="art.parse_mode"
                        class="input !w-24 !py-0.5 text-[11px]"
                      >
                        <option value="html">HTML</option>
                        <option value="markdown">Markdown</option>
                        <option value="plain">纯文本</option>
                      </select>
                      <button
                        type="button"
                        class="btn btn-ghost btn-xs text-rose-500"
                        @click="editInlineArticles.splice(aIdx, 1)"
                      >
                        <Trash2 class="h-3.5 w-3.5" />
                      </button>
                    </div>
                  </div>
                  <div class="grid gap-2 md:grid-cols-2">
                    <input
                      v-model="art.title"
                      maxlength="128"
                      class="input !bg-[var(--surface)] !py-1 text-xs"
                      placeholder="卡片标题（弹出列表主标题，必填）"
                    />
                    <input
                      v-model="art.keywords"
                      maxlength="256"
                      class="input !bg-[var(--surface)] !py-1 text-xs"
                      placeholder="触发关键词（逗号分隔，如：报价,vip,price；留空则空搜索展示）"
                    />
                    <input
                      v-model="art.description"
                      maxlength="256"
                      class="input !bg-[var(--surface)] !py-1 text-xs"
                      placeholder="卡片副标题简介（可选）"
                    />
                    <input
                      v-model="art.thumb_url"
                      class="input mono !bg-[var(--surface)] !py-1 text-xs"
                      placeholder="可选 https:// 缩略图链接"
                    />
                  </div>
                  <textarea
                    v-model="art.message_text"
                    rows="2"
                    class="textarea !bg-[var(--surface)] text-xs"
                    placeholder="用户点选卡片后发送至当前聊天的完整正文（支持 {first_name} / {username} / {bot_name}）"
                  ></textarea>
                  <div class="space-y-1">
                    <div class="flex items-center justify-between text-[11px] text-[var(--muted)]">
                      <span>卡片附带内联按钮（推荐配置 URL 推广链接）</span>
                      <button
                        type="button"
                        class="text-[var(--accent)] hover:underline"
                        @click="addButtonRowTo(art.inline_buttons)"
                      >
                        + 加一行按钮
                      </button>
                    </div>
                    <div
                      v-for="(row, rIdx) in art.inline_buttons"
                      :key="rIdx"
                      class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface)] p-1.5"
                    >
                      <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-12 gap-1">
                        <input v-model="btn.text" class="input col-span-3 !py-0.5 text-[11px]" placeholder="按钮文字" />
                        <select
                          :value="botBtnKind(btn)"
                          class="input col-span-3 !py-0.5 text-[11px]"
                          @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                        >
                          <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                            {{ opt.label }}
                          </option>
                        </select>
                        <input
                          :value="botBtnValue(btn)"
                          class="input mono col-span-5 !py-0.5 text-[11px]"
                          :placeholder="botBtnPlaceholder(btn)"
                          @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                        />
                        <button type="button" class="btn btn-ghost btn-xs col-span-1 text-rose-500" @click="row.splice(bIdx, 1)">
                          <X class="h-3 w-3" />
                        </button>
                      </div>
                    </div>
                  </div>
                </div>
              </div>
            </div>

            <!-- 私聊强制关注频道/群组门禁（Force-Subscribe 涨粉导流神器） -->
            <div v-if="autoReplySection === 'growth_monetize'" class="order-first space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <Megaphone class="h-4 w-4 text-[var(--accent)]" />
                  <div>
                    <div class="font-semibold text-[var(--ink)]">私聊强制关注官方频道/群组门禁（Force-Subscribe）</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      需先将本 Bot 设为目标频道/群管理员：未关注用户私聊将被自动引导关注并点击「✅ 我已关注，立即验证」解锁全部自动回复与 AI 客服
                    </div>
                  </div>
                </div>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
                  <input v-model="forceSubEnabled" type="checkbox" class="h-4 w-4 rounded" />
                  <span>{{ forceSubEnabled ? '强制关注已开启' : '未启用' }}</span>
                </label>
              </div>
              <div class="grid gap-3 md:grid-cols-2">
                <div>
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                    必关注目标频道 / 群组（<code class="mono">@channel</code> 或 <code class="mono">-100...</code>）
                  </label>
                  <input
                    v-model="forceSubChatId"
                    class="input mono !py-1 text-xs"
                    placeholder="@my_official_channel 或 -1001987654321"
                  />
                </div>
                <div>
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                    关注按钮跳转链接（公开频道留空自动推导，私有频道填 <code class="mono">https://t.me/+...</code>）
                  </label>
                  <input
                    v-model="forceSubInviteUrl"
                    class="input mono !py-1 text-xs"
                    placeholder="https://t.me/my_official_channel"
                  />
                </div>
              </div>
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  未关注引导文案（可选，HTML，支持 <code class="mono">{first_name}</code> / <code class="mono">{bot_name}</code>，留空使用内置模板）
                </label>
                <textarea
                  v-model="forceSubPrompt"
                  rows="2"
                  class="textarea text-xs"
                  placeholder="🔒 嗨 {first_name}，请先关注官方主频道，关注后点下方「我已关注，立即验证」即可免费领取福利！"
                ></textarea>
              </div>
            </div>

            <!-- Telegram Stars 付款成交自动发货与 CRM 转化闭环 -->
            <div v-if="autoReplySection === 'growth_monetize'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2">
                  <Sparkles class="h-4 w-4 text-amber-500" />
                  <div>
                    <div class="font-semibold text-[var(--ink)]">Telegram Stars 成交自动发货 & CRM 转化闭环</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      长轮询自动秒级放行 <code class="mono">pre_checkout_query</code>，付款成功后自动向买家私发卡密/进群链接、触发 <code class="mono">bot_payment</code> Webhook 并记入 CRM 已转化
                    </div>
                  </div>
                </div>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
                  <input v-model="starsAutoCrm" type="checkbox" class="h-4 w-4 rounded" />
                  <span>付款自动写入 CRM「已转化」</span>
                </label>
              </div>
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  付款成功自动发货文案（HTML，留空不发；支持 <code class="mono">{first_name}</code> / <code class="mono">{amount}</code> / <code class="mono">{currency}</code> / <code class="mono">{payload}</code> / <code class="mono">{charge_id}</code>）
                </label>
                <textarea
                  v-model="starsFulfillmentText"
                  rows="2"
                  class="textarea text-xs"
                  placeholder="🎉 感谢 {first_name} 支付 {amount} {currency}！订单号 {charge_id} 已确认，请点击下方按钮进入 VIP 专属频道："
                ></textarea>
              </div>
              <div class="space-y-1.5">
                <div class="flex items-center justify-between">
                  <span class="text-[11px] font-medium text-[var(--ink-secondary)]">自动发货附带按钮（支持 VIP 链接、Mini App 或一键复制 <code class="mono">{charge_id}</code> / <code class="mono">{payload}</code> 卡密）</span>
                  <button
                    type="button"
                    class="btn btn-xs"
                    @click="starsFulfillmentButtons.push([{ text: '进入 VIP 频道', url: 'https://t.me/+...', callback_data: '', web_app_url: '', copy_text: '' }])"
                  >
                    + 添加发货按钮行
                  </button>
                </div>
                <div
                  v-for="(row, rIdx) in starsFulfillmentButtons"
                  :key="rIdx"
                  class="space-y-1.5 rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2"
                >
                  <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-1 gap-1.5 sm:grid-cols-12">
                    <input v-model="btn.text" class="input !py-1 text-xs sm:col-span-3" placeholder="按钮文字（如 复制订单号）" />
                    <select
                      :value="botBtnKind(btn)"
                      class="input !py-1 text-xs sm:col-span-3"
                      @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                    >
                      <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                        {{ opt.label }}
                      </option>
                    </select>
                    <input
                      :value="botBtnValue(btn)"
                      class="input mono !py-1 text-xs sm:col-span-5"
                      :placeholder="botBtnKind(btn) === 'copy_text' ? '支持 {charge_id} / {payload} / 固定卡密' : botBtnPlaceholder(btn)"
                      @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                    />
                    <button
                      type="button"
                      class="btn btn-ghost btn-xs text-rose-500 sm:col-span-1"
                      @click="row.splice(bIdx, 1); if (row.length === 0) starsFulfillmentButtons.splice(rIdx, 1)"
                    >
                      <X class="h-3 w-3" />
                    </button>
                  </div>
                </div>
              </div>
            </div>

            <!-- 7×24 群防广告 / 违禁词自动清理守护引擎（自动豁免群主与管理员） -->
            <div v-if="autoReplySection === 'group_guard'" class="order-first space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <label class="flex cursor-pointer items-center gap-2">
                  <Shield class="h-4 w-4 text-rose-500" />
                  <span>
                    <span class="font-semibold text-[var(--ink)]">7×24 群防广告与违禁词自动守护（Group Anti-Spam）</span>
                    <span class="block text-[11px] text-[var(--muted)]">
                      将 Bot 设为群管理员（赋予删帖与封禁权限）后自动秒删群内广告、禁言或踢出广告号；自动豁免群主、群管与匿名官方频道帖
                    </span>
                  </span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
                  <input v-model="groupAntispamEnabled" type="checkbox" class="h-4 w-4 rounded" />
                  <span>{{ groupAntispamEnabled ? '守护已开启' : '未启用' }}</span>
                </label>
              </div>
              <div class="grid gap-3 md:grid-cols-2">
                <div class="space-y-2">
                  <div class="flex flex-wrap items-center gap-4">
                    <label
                      class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px] text-[var(--ink-secondary)]"
                      title="同步审计正文链接、隐藏超链接、引用链接、Inline Bot 按钮外链、发帖后二次编辑夹带广告（edited_message）及外部马甲频道（Send as Channel）广告帖；自动豁免群管与本群关联官频"
                    >
                      <input v-model="groupAntispamBlockLinks" type="checkbox" class="rounded" />
                      <span>拦截外链网址 (<code class="mono">http/t.me/按钮外链</code>) 与 <code class="mono">@引流</code></span>
                    </label>
                    <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px] text-[var(--ink-secondary)]">
                      <input v-model="groupAntispamBlockForwards" type="checkbox" class="rounded" />
                      <span>拦截群内转发帖</span>
                    </label>
                  </div>
                  <div class="grid grid-cols-1 gap-2 sm:grid-cols-12">
                    <div class="sm:col-span-7">
                      <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                        命中后的自动处置动作
                      </label>
                      <AppSelect v-model="groupAntispamAction" :options="ANTISPAM_ACTION_OPTIONS" size="sm" />
                    </div>
                    <div class="sm:col-span-5">
                      <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                        防炸群频控（10秒上限，0=关）
                      </label>
                      <input
                        v-model.number="groupAntifloodMaxMsgs"
                        type="number"
                        min="0"
                        max="30"
                        class="input !py-1 text-center tabular-nums text-xs"
                        placeholder="0=关闭 (建议 5)"
                        title="同一普通成员在 10 秒内连发超过该条数（2–30）将立即触发删帖与左侧处置动作（自动豁免群主与管理员）"
                      />
                    </div>
                  </div>
                  <div class="grid grid-cols-1 gap-2 sm:grid-cols-12">
                    <div class="sm:col-span-8">
                      <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                        可选群内警示文案（留空静默清理；支持 <code class="mono">{first_name}</code> / <code class="mono">{reason}</code>）
                      </label>
                      <input
                        v-model="groupAntispamWarnText"
                        class="input !py-1 text-xs"
                        placeholder="⚠️ {first_name} 的消息因「{reason}」已被自动清理，请勿发广告。"
                      />
                    </div>
                    <div class="sm:col-span-4">
                      <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                        警示语防刷屏自毁(分)
                      </label>
                      <input
                        v-model.number="groupAntispamWarnAutoDeleteMins"
                        type="number"
                        min="0"
                        max="60"
                        class="input !py-1 text-center tabular-nums text-xs"
                        placeholder="0=不自毁 (1-60)"
                        title="0 表示不撤回；1–60 表示群内警示语在指定分钟后持久化自动撤回"
                      />
                    </div>
                  </div>
                </div>
                <div class="space-y-2.5">
                  <div>
                    <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                      违禁词 / 广告词黑名单（每行或逗号分隔，最多 100 条，不区分大小写）
                    </label>
                    <textarea
                      v-model="groupAntispamKeywordsText"
                      rows="3"
                      class="textarea text-xs"
                      placeholder="博彩&#10;代发广告&#10;加我私聊领福利&#10;竞品品牌名"
                    ></textarea>
                  </div>
                  <div>
                    <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                      官方放行域名 / 频道白名单（开启拦截外链时自动豁免，每行或逗号分隔，最多 50 条）
                    </label>
                    <textarea
                      v-model="groupAntispamWhitelistText"
                      rows="2"
                      class="textarea mono text-xs"
                      placeholder="mybrand.com&#10;t.me/myofficial&#10;@myofficial"
                    ></textarea>
                    <p class="mt-0.5 text-[10.5px] text-[var(--muted)]">
                      严格按域/路径边界匹配并校验隐藏超链接目标（<code class="mono">text_link</code>），防仿冒域名与混发广告链接绕过。
                    </p>
                  </div>
                </div>
              </div>
            </div>

            <!-- 频道新帖自动化（channel_post）：自动挂载 CTA 内联按钮与互动表情反应 -->
            <div v-if="autoReplySection === 'group_guard'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div class="font-semibold text-[var(--ink)]">频道新帖自动化（channel_post）</div>
                  <p class="text-[11px] text-[var(--muted)]">
                    将 Bot 设为频道管理员（授予编辑消息权限）后，每发布新帖自动登记该频道、为无自定义按钮的贴文挂载下方官方 CTA 按钮，并自动贴上首赞互动表情。
                  </p>
                </div>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
                  <input v-model="channelAutoButtonsEnabled" type="checkbox" class="h-4 w-4 rounded" />
                  <span>开启自动挂载 CTA 按钮</span>
                </label>
              </div>
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="text-[11px] font-medium text-[var(--ink-secondary)]">新帖自动贴表情反应：</span>
                <button
                  v-for="em in CHANNEL_REACT_EMOJIS"
                  :key="em || 'none'"
                  type="button"
                  class="btn btn-xs"
                  :class="channelAutoReactEmoji === em ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
                  @click="channelAutoReactEmoji = em"
                >
                  {{ em || '关闭' }}
                </button>
              </div>
              <div v-if="channelAutoButtonsEnabled" class="space-y-1.5">
                <div class="flex items-center justify-between">
                  <span class="text-[11px] font-medium text-[var(--ink-secondary)]">频道新帖自动附带内联按钮（仅对无自定义按钮的新帖生效，不覆盖广播专用按钮）</span>
                  <button
                    type="button"
                    class="btn btn-xs"
                    @click="channelAutoButtons.push([{ text: '联系客服', url: 'https://t.me/...', callback_data: '' }])"
                  >
                    + 添加按钮行
                  </button>
                </div>
                <div
                  v-for="(row, rIdx) in channelAutoButtons"
                  :key="rIdx"
                  class="space-y-1.5 rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2"
                >
                  <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-1 gap-1.5 sm:grid-cols-12">
                    <input v-model="btn.text" class="input !py-1 text-xs sm:col-span-3" placeholder="按钮文字（如 联系客服）" />
                    <select
                      :value="botBtnKind(btn)"
                      class="input !py-1 text-xs sm:col-span-3"
                      @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                    >
                      <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                        {{ opt.label }}
                      </option>
                    </select>
                    <input
                      :value="botBtnValue(btn)"
                      class="input mono !py-1 text-xs sm:col-span-5"
                      :placeholder="botBtnPlaceholder(btn)"
                      @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                    />
                    <button
                      type="button"
                      class="btn btn-ghost btn-xs text-rose-500 sm:col-span-1"
                      @click="row.splice(bIdx, 1); if (row.length === 0) channelAutoButtons.splice(rIdx, 1)"
                    >
                      <Trash2 class="h-3.5 w-3.5" />
                    </button>
                  </div>
                </div>
              </div>
            </div>

            <!-- 离线规则命中沙盒模拟器 -->
            <div v-if="autoReplySection === 'sandbox'" class="space-y-3 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-4">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
                  <FlaskConical class="h-3.5 w-3.5 text-[var(--accent)]" />
                  <span>规则、内联查询与防广告沙盒模拟器（支持即时测试未保存草稿）</span>
                </div>
                <div class="segmented flex-wrap">
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="sandboxMode === 'message' ? 'segmented-btn-active' : ''"
                    @click="sandboxMode = 'message'"
                  >
                    用户消息
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="sandboxMode === 'callback' ? 'segmented-btn-active' : ''"
                    @click="sandboxMode = 'callback'"
                  >
                    按钮回调
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="sandboxMode === 'inline' ? 'segmented-btn-active' : ''"
                    @click="sandboxMode = 'inline'"
                  >
                    @bot 内联查询
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="sandboxMode === 'antispam' ? 'segmented-btn-active' : ''"
                    @click="sandboxMode = 'antispam'"
                  >
                    群防广告风控
                  </button>
                </div>
              </div>
              <div class="flex flex-wrap items-center gap-2">
                <input
                  v-model="sandboxText"
                  class="input mono min-w-[200px] flex-1 !bg-[var(--surface)] !py-1 text-xs"
                  :placeholder="
                    sandboxMode === 'callback'
                      ? '输入 callback_data，如：menu_price'
                      : sandboxMode === 'inline'
                        ? '输入 @bot 后的搜索词（可留空测试默认推荐卡片），如：报价'
                        : sandboxMode === 'antispam'
                          ? '输入测试群发言，如：加群 t.me/ad_group 领红包'
                          : '输入用户消息，如：/start 或 多少钱'
                  "
                  @keydown.enter.prevent="runRuleSandboxTest"
                />
                <label
                  v-if="sandboxMode === 'antispam'"
                  class="inline-flex cursor-pointer items-center gap-1 text-[11px] text-[var(--ink-secondary)]"
                >
                  <input v-model="sandboxIsForwarded" type="checkbox" class="rounded" />
                  <span>模拟转发帖</span>
                </label>
                <div
                  v-if="sandboxMode === 'message' || sandboxMode === 'callback'"
                  class="w-24 shrink-0"
                  title="切换模拟测试会话场景（用于验证规则仅私聊/仅群聊隔离及群聊兜底防刷屏护栏）"
                >
                  <AppSelect
                    v-model="sandboxChatType"
                    :options="[
                      { value: 'private', label: '私聊场景' },
                      { value: 'group', label: '群聊场景' },
                    ]"
                    size="xs"
                  />
                </div>
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="sandboxTesting || (sandboxMode !== 'inline' && sandboxMode !== 'antispam' && !sandboxText.trim())"
                  @click="runRuleSandboxTest"
                >
                  <FlaskConical class="h-3 w-3" />
                  {{ sandboxTesting ? '模拟中…' : '本地模拟测试' }}
                </button>
              </div>
              <div
                v-if="sandboxAntispamResult"
                class="space-y-1.5 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3 text-xs"
              >
                <div class="flex flex-wrap items-center gap-2">
                  <span
                    class="badge !py-0 !text-[10.5px]"
                    :class="sandboxAntispamResult.triggered ? 'badge-red' : 'badge-green'"
                  >
                    {{ sandboxAntispamResult.triggered ? '触发拦截' : '正常放行' }}
                  </span>
                  <span class="font-medium text-[var(--ink)]">{{ sandboxAntispamResult.reason }}</span>
                  <span v-if="sandboxAntispamResult.triggered" class="badge badge-amber !py-0 !text-[10.5px]">
                    动作：{{ sandboxAntispamResult.action_label }}
                  </span>
                </div>
                <div
                  v-if="sandboxAntispamResult.rendered_warning"
                  class="whitespace-pre-wrap rounded bg-[var(--surface-alt)] p-2 text-[11.5px] text-[var(--ink)]"
                >
                  群内警示预览：{{ sandboxAntispamResult.rendered_warning }}
                </div>
              </div>
              <div
                v-if="sandboxInlineResults !== null"
                class="space-y-1.5 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3 text-xs"
              >
                <div class="flex items-center justify-between gap-2">
                  <span class="badge badge-blue !py-0 !text-[10.5px]">
                    Inline 返回 {{ sandboxInlineResults.length }} 张卡片
                  </span>
                  <span class="text-[11px] text-[var(--muted)]">按关键词匹配相关性排序</span>
                </div>
                <div v-if="sandboxInlineResults.length === 0" class="py-2 text-[11.5px] text-[var(--muted)]">
                  未命中任何启用的内联卡片（可留空测试默认推荐或补充触发关键词）
                </div>
                <div v-else class="space-y-1.5">
                  <div
                    v-for="item in sandboxInlineResults"
                    :key="item.id"
                    class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2"
                  >
                    <div class="flex items-center justify-between gap-2">
                      <span class="font-semibold text-[var(--ink)]">{{ item.title }}</span>
                      <span class="mono text-[10px] text-[var(--muted)]">score {{ item.score }}</span>
                    </div>
                    <div v-if="item.description" class="text-[11px] text-[var(--muted)]">{{ item.description }}</div>
                    <div class="whitespace-pre-wrap rounded bg-[var(--surface)] p-1.5 text-[11.5px] text-[var(--ink)]">
                      {{ item.rendered_text }}
                    </div>
                    <div v-if="(item.inline_buttons?.length ?? 0) > 0" class="flex flex-wrap gap-1">
                      <template v-for="(row, rIdx) in (item.inline_buttons || [])" :key="rIdx">
                        <span
                          v-for="(btn, bIdx) in row"
                          :key="`${rIdx}_${bIdx}`"
                          class="badge badge-blue !py-0 !text-[10px]"
                        >
                          {{ formatBotBtnBadge(btn) }}
                        </span>
                      </template>
                    </div>
                  </div>
                </div>
              </div>
              <div
                v-if="sandboxOutcome"
                class="space-y-1.5 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3 text-xs"
              >
                <div class="flex flex-wrap items-center gap-2">
                  <span
                    class="badge !py-0 !text-[10.5px]"
                    :class="
                      sandboxOutcome.matched
                        ? 'badge-green'
                        : sandboxOutcome.would_trigger_ai_fallback
                          ? 'badge-blue'
                          : 'badge-gray'
                    "
                  >
                    {{
                      sandboxOutcome.matched
                        ? `命中规则 #${sandboxOutcome.rule_index}`
                        : sandboxOutcome.would_trigger_ai_fallback
                          ? '转交 AI + 知识库'
                          : '未命中'
                    }}
                  </span>
                  <span class="text-[11.5px] text-[var(--ink-secondary)]">{{ sandboxOutcome.note }}</span>
                </div>
                <div
                  v-if="sandboxOutcome.photo_url"
                  class="rounded border border-sky-200/70 bg-sky-50/70 px-2 py-1 text-[11px] text-sky-800 dark:border-sky-500/30 dark:bg-sky-500/10 dark:text-sky-300"
                >
                  🖼 附带图文配图：<span class="mono break-all">{{ sandboxOutcome.photo_url }}</span>
                </div>
                <div
                  v-if="sandboxOutcome.rendered_reply"
                  class="whitespace-pre-wrap rounded bg-[var(--surface-alt)] p-2 text-[12px] text-[var(--ink)]"
                >
                  {{ sandboxOutcome.rendered_reply }}
                </div>
                <div v-if="(sandboxOutcome.inline_buttons?.length ?? 0) > 0" class="flex flex-wrap gap-1 pt-0.5">
                  <template v-for="(row, rIdx) in (sandboxOutcome.inline_buttons || [])" :key="rIdx">
                    <span
                      v-for="(btn, bIdx) in row"
                      :key="`${rIdx}_${bIdx}`"
                      class="badge badge-blue !py-0.5 !text-[10.5px]"
                    >
                      {{ formatBotBtnBadge(btn) }}
                    </span>
                  </template>
                </div>
              </div>
            </div>

            <!-- 规则列表（在「回复规则与键盘」分区置顶展示） -->
            <div v-if="autoReplySection === 'rules'" class="order-first space-y-3">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <span class="font-semibold text-[var(--ink)]">自动回复规则列表（按从上到下优先命中）</span>
                  <span class="ml-2 text-[11px] text-[var(--muted)]">
                    共 {{ editRules.length }} 条 · 已启用 {{ activeAutoReplyRulesCount }} 条
                  </span>
                </div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <input
                    ref="botRuleImportInput"
                    type="file"
                    accept=".json,application/json"
                    class="hidden"
                    @change="onImportBotRulesFile"
                  />
                  <button
                    v-if="editRules.length > 0"
                    type="button"
                    class="btn btn-xs"
                    :title="activeAutoReplyRulesCount < editRules.length ? '一键启用全部规则' : '一键暂停全部规则'"
                    @click="toggleAllBotRulesEnabled(activeAutoReplyRulesCount < editRules.length)"
                  >
                    {{ activeAutoReplyRulesCount < editRules.length ? '全部启用' : '全部暂停' }}
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs"
                    title="从 JSON 规则模板文件导入规则（追加至当前草稿）"
                    @click="botRuleImportInput?.click()"
                  >
                    <Upload class="h-3 w-3" />
                    导入 JSON
                  </button>
                  <button
                    v-if="editRules.length > 0"
                    type="button"
                    class="btn btn-xs"
                    title="将当前 Bot 全部自动回复规则导出为可移植 JSON 文件"
                    @click="exportBotRulesJson"
                  >
                    <Download class="h-3 w-3" />
                    导出 JSON
                  </button>
                  <button type="button" class="btn btn-xs" @click="addStarterMenuRules">
                    填入 /start 菜单示例
                  </button>
                  <button type="button" class="btn btn-primary btn-xs" @click="addAutoReplyRule">
                    <Plus class="h-3 w-3" />
                    新增规则
                  </button>
                </div>
              </div>

              <!-- Bot 规则遮蔽、AI 兜底冲突与孤立按钮回调实时诊断条 -->
              <div
                v-if="botRuleDiagnostics.hasIssues"
                class="space-y-1.5 rounded-[8px] border border-amber-300/75 bg-amber-50/85 px-3.5 py-2.5 text-xs text-amber-950 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-100"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <span class="flex items-center gap-1.5 font-semibold">
                    <Shield class="h-3.5 w-3.5 text-amber-600 dark:text-amber-400" />
                    Bot 规则编排冲突与孤立按钮回调诊断
                  </span>
                  <button
                    v-if="botRuleDiagnostics.orphanCallbacks.length > 0"
                    type="button"
                    class="btn btn-primary btn-xs"
                    @click="createMissingCallbackRules"
                  >
                    <Plus class="h-3 w-3" />
                    一键补齐回调规则 ({{ botRuleDiagnostics.orphanCallbacks.length }})
                  </button>
                </div>
                <div v-if="botRuleDiagnostics.orphanCallbacks.length > 0" class="text-[11.5px] leading-relaxed">
                  • 检测到 <strong>{{ botRuleDiagnostics.orphanCallbacks.length }}</strong> 个内联按钮绑定了
                  <code class="mono">callback_data</code> 却缺少对应启用的「内联按钮回调」规则（用户点击将无响应）：
                  <span
                    v-for="oc in botRuleDiagnostics.orphanCallbacks"
                    :key="oc.data"
                    class="mono mr-1.5 inline-block rounded bg-amber-200/80 px-1.5 py-0 text-[11px] dark:bg-amber-500/25"
                    :title="`来自 ${oc.source} 的按钮「${oc.label}」`"
                  >
                    {{ oc.label }} → {{ oc.data }}
                  </span>
                </div>
                <div v-if="botRuleDiagnostics.fallbackHijacksAi" class="text-[11.5px] leading-relaxed">
                  • <strong>静态兜底遮蔽 AI 知识库</strong>：当前已开启「AI 大模型 + 企业知识库私聊兜底」，但规则 #{{ botRuleDiagnostics.privateFallbackRuleNum }} 同时启用了私聊生效的「未命中兜底回复 (fallback)」，导致所有未命中消息优先走静态兜底，AI 知识库永远不会被调用（建议停用该 fallback 规则或改为仅群聊）。
                </div>
                <div
                  v-for="(warn, wIdx) in botRuleDiagnostics.shadowWarnings"
                  :key="wIdx"
                  class="text-[11.5px] leading-relaxed"
                >
                  • {{ warn }}
                </div>
              </div>
            <div v-if="editRules.length === 0" class="rounded-[10px] border border-dashed border-[var(--line)] py-8 text-center text-[var(--muted)]">
              尚未配置自动回复规则，点击右上角「填入 /start 菜单示例」或「新增规则」快速创建
            </div>
            <div v-else class="space-y-3">
              <!-- Bot 自动回复规则搜索与状态/类型/0命中快筛条 -->
              <div class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/75 px-3 py-2 text-[11px]">
                <div class="relative min-w-[190px] flex-1 max-w-xs">
                  <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
                  <input
                    v-model="botRuleSearch"
                    class="input !py-1 !pl-8 !pr-7 text-xs"
                    placeholder="搜触发词 / 回复文案 / 按钮文字 / 标签…"
                  />
                  <button
                    v-if="botRuleSearch"
                    type="button"
                    class="absolute right-2 top-1/2 -translate-y-1/2 text-[var(--muted)] hover:text-[var(--ink)]"
                    @click="botRuleSearch = ''"
                  >
                    <X class="h-3 w-3" />
                  </button>
                </div>
                <div class="flex flex-wrap items-center gap-1">
                  <button
                    type="button"
                    class="rounded-full border px-2 py-0.5 transition"
                    :class="botRuleFilter === 'all' ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]' : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'"
                    @click="botRuleFilter = 'all'"
                  >
                    全部 ({{ editRules.length }})
                  </button>
                  <button
                    type="button"
                    class="rounded-full border px-2 py-0.5 transition"
                    :class="botRuleFilter === 'enabled' ? 'border-emerald-500/60 bg-emerald-500/12 font-semibold text-emerald-700 dark:text-emerald-300' : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'"
                    @click="botRuleFilter = 'enabled'"
                  >
                    已启用 ({{ activeAutoReplyRulesCount }})
                  </button>
                  <button
                    v-if="editRules.length > activeAutoReplyRulesCount"
                    type="button"
                    class="rounded-full border px-2 py-0.5 transition"
                    :class="botRuleFilter === 'disabled' ? 'border-slate-500/60 bg-slate-500/15 font-semibold text-[var(--ink)]' : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'"
                    @click="botRuleFilter = 'disabled'"
                  >
                    已暂停 ({{ editRules.length - activeAutoReplyRulesCount }})
                  </button>
                  <button
                    v-if="botRuleCommandCount > 0"
                    type="button"
                    class="rounded-full border px-2 py-0.5 transition"
                    :class="botRuleFilter === 'command' ? 'border-sky-500/60 bg-sky-500/12 font-semibold text-sky-700 dark:text-sky-300' : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'"
                    @click="botRuleFilter = 'command'"
                  >
                    命令 ({{ botRuleCommandCount }})
                  </button>
                  <button
                    v-if="botRuleCallbackCount > 0"
                    type="button"
                    class="rounded-full border px-2 py-0.5 transition"
                    :class="botRuleFilter === 'callback' ? 'border-violet-500/60 bg-violet-500/12 font-semibold text-violet-700 dark:text-violet-300' : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'"
                    @click="botRuleFilter = 'callback'"
                  >
                    回调 ({{ botRuleCallbackCount }})
                  </button>
                  <button
                    v-if="botRuleZeroHitsCount > 0"
                    type="button"
                    class="rounded-full border px-2 py-0.5 transition"
                    :class="botRuleFilter === 'zero_hits' ? 'border-amber-500/60 bg-amber-500/15 font-semibold text-amber-700 dark:text-amber-300' : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'"
                    title="已启用但累计命中为 0 的潜在僵尸规则"
                    @click="botRuleFilter = 'zero_hits'"
                  >
                    0命中 ({{ botRuleZeroHitsCount }})
                  </button>
                  <button
                    v-if="botRuleFilter === 'zero_hits' && botRuleZeroHitsCount > 0"
                    type="button"
                    class="btn btn-xs !py-0.5 !text-[10.5px] text-amber-700 dark:text-amber-300"
                    @click="pauseZeroHitBotRules"
                  >
                    一键暂停 0 命中 ({{ botRuleZeroHitsCount }})
                  </button>
                </div>
              </div>

              <div
                v-if="filteredEditRuleEntries.length === 0"
                class="flex flex-col items-center gap-2 rounded-[10px] border border-dashed border-[var(--line)] py-7 text-center text-xs text-[var(--muted)]"
              >
                <span>当前搜索/筛选条件下没有匹配的自动回复规则</span>
                <button type="button" class="btn btn-xs" @click="resetBotRuleFilters">
                  重置筛选条件
                </button>
              </div>
              <div
                v-for="{ rule, ridx } in filteredEditRuleEntries"
                :key="rule.id"
                class="space-y-2.5 rounded-[8px] border border-[var(--line-subtle)] p-3.5"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex flex-wrap items-center gap-2">
                    <label class="inline-flex cursor-pointer items-center gap-1.5 font-medium text-[var(--ink)]">
                      <input v-model="rule.enabled" type="checkbox" class="rounded" />
                      <span>规则 #{{ ridx + 1 }}</span>
                    </label>
                    <div class="w-48">
                      <AppSelect v-model="rule.match_type" :options="MATCH_TYPE_OPTIONS" size="sm" />
                    </div>
                    <input
                      v-if="rule.match_type !== 'fallback'"
                      v-model="rule.pattern"
                      class="input mono !w-52 !py-1 text-xs"
                      :placeholder="
                        rule.match_type === 'command'
                          ? '/start 或 /start vip 或 /start kol_*'
                          : rule.match_type === 'callback'
                            ? 'menu_price'
                            : '关键词1|关键词2'
                      "
                      :title="
                        rule.match_type === 'command'
                          ? '支持裸命令（/start）或带参深链分流（/start vip、/start kol_*、/start a|b），带参规则自动优先于裸 /start；正文中可用 {start_param} 与 {args}'
                          : undefined
                      "
                    />
                    <div class="w-36">
                      <AppSelect v-model="rule.parse_mode" :options="PARSE_MODE_OPTIONS" size="sm" />
                    </div>
                  </div>
                  <div class="flex items-center gap-1.5">
                    <span v-if="rule.hit_count > 0" class="badge badge-gray tabular-nums">
                      命中 {{ rule.hit_count }}
                    </span>
                    <button
                      type="button"
                      class="btn btn-ghost btn-xs !px-1.5"
                      :title="isBotRulesFiltered ? '筛选态已锁定排序，清空筛选后可调整优先级' : '上移匹配优先级（规则按从上到下优先命中）'"
                      :disabled="isBotRulesFiltered || ridx === 0"
                      @click="moveAutoReplyRule(ridx, -1)"
                    >
                      ↑
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost btn-xs !px-1.5"
                      :title="isBotRulesFiltered ? '筛选态已锁定排序，清空筛选后可调整优先级' : '下移匹配优先级'"
                      :disabled="isBotRulesFiltered || ridx === editRules.length - 1"
                      @click="moveAutoReplyRule(ridx, 1)"
                    >
                      ↓
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost btn-xs !px-1.5"
                      title="一键复制该规则（含内联按钮）"
                      @click="duplicateAutoReplyRule(ridx)"
                    >
                      <CopyPlus class="h-3.5 w-3.5" />
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost btn-xs text-rose-600"
                      @click="editRules.splice(ridx, 1)"
                    >
                      <Trash2 class="h-3.5 w-3.5" />
                    </button>
                  </div>
                </div>

                <textarea
                  v-model="rule.reply_text"
                  rows="3"
                  class="textarea text-xs"
                  placeholder="输入自动回复内容（HTML 模式支持 <b>加粗</b>、<a href='...'>链接</a>）…"
                ></textarea>

                <!-- 规则高级选项折叠条（展示已启用的配置徽标，默认折叠保持卡片清爽） -->
                <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/70">
                  <button
                    type="button"
                    class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3 py-1.5 text-left text-[11px]"
                    @click="toggleRuleAdvanced(rule.id)"
                  >
                    <div class="flex flex-wrap items-center gap-1.5">
                      <SlidersHorizontal class="h-3 w-3 text-[var(--muted)]" />
                      <span class="font-medium text-[var(--ink-secondary)]">高级选项（配图 / 打标 / 反应 / 作用域 / 冷却 / 自毁 / 子键盘）</span>
                      <span
                        v-for="b in ruleAdvancedBadges(rule)"
                        :key="b"
                        class="badge badge-blue !py-0 !text-[10px]"
                      >
                        {{ b }}
                      </span>
                    </div>
                    <ChevronDown
                      class="h-3.5 w-3.5 shrink-0 text-[var(--muted)] transition-transform"
                      :class="expandedRuleIds.has(rule.id) ? '' : '-rotate-90'"
                    />
                  </button>
                  <div
                    v-if="expandedRuleIds.has(rule.id)"
                    class="space-y-2.5 border-t border-[var(--line-subtle)] bg-[var(--surface)] p-3"
                  >
                    <div class="grid grid-cols-1 gap-2 sm:grid-cols-12">
                      <input
                        v-model="rule.photo_url"
                        class="input mono !py-1 text-xs sm:col-span-4"
                        placeholder="可选配图 HTTPS URL（留空纯文本）"
                      />
                      <input
                        v-model="rule.auto_tag"
                        maxlength="24"
                        class="input !py-1 text-xs sm:col-span-2"
                        placeholder="自动打标"
                      />
                      <div class="sm:col-span-2" title="命中时自动调用 setMessageReaction 给用户原消息贴 Emoji 表情反应">
                        <AppSelect v-model="rule.react_emoji" :options="REACT_EMOJI_OPTIONS" size="sm" />
                      </div>
                      <div class="sm:col-span-2" title="规则生效会话范围（fallback 兜底在全场景下自动仅限私聊，防止大群刷屏）">
                        <AppSelect v-model="rule.chat_scope" :options="RULE_CHAT_SCOPE_OPTIONS" size="sm" />
                      </div>
                      <input
                        v-model.number="rule.cooldown_secs"
                        type="number"
                        min="0"
                        max="86400"
                        class="input tabular-nums !py-1 text-center text-xs sm:col-span-2"
                        placeholder="冷却秒(0=不限)"
                        title="单会话同规则触发冷却时间（秒，0–86400；群聊关键词防连续刷屏）"
                      />
                    </div>
                    <div class="flex flex-wrap items-center gap-4 text-[11px] text-[var(--ink-secondary)]">
                      <label
                        class="inline-flex cursor-pointer items-center gap-1.5"
                        title="群聊或私聊命中普通消息时通过 Bot API reply_parameters 自动引用回复触发者原消息"
                      >
                        <input v-model="rule.reply_to_trigger" type="checkbox" class="rounded" />
                        <span>引用回复触发消息</span>
                      </label>
                      <label
                        class="inline-flex items-center gap-1.5"
                        title="自动回复发出后定时自毁撤回（0 = 永久保留，1–60 分钟持久化自动清理防群刷屏）"
                      >
                        <span class="text-[var(--muted)]">回复自毁(分):</span>
                        <input
                          v-model.number="rule.auto_delete_after_mins"
                          type="number"
                          min="0"
                          max="60"
                          class="input !w-16 !py-0.5 text-center tabular-nums text-[11px]"
                          placeholder="0"
                        />
                        <span class="text-[10.5px] text-[var(--muted)]">0=不删 · 1–60分</span>
                      </label>
                      <div
                        class="inline-flex items-center gap-1.5"
                        title="Telegram Bot API 7.4+ 私聊全屏动效（仅在私聊生效，群组与频道自动忽略）"
                      >
                        <span class="text-[var(--muted)]">私聊动效:</span>
                        <div class="w-32">
                          <AppSelect v-model="rule.message_effect_id" :options="BOT_MESSAGE_EFFECT_OPTIONS" size="sm" />
                        </div>
                      </div>
                    </div>
                    <!-- 按钮回调（callback）专属交互：原位编辑多级菜单 + 顶部 Toast 气泡 -->
                    <div
                      v-if="rule.match_type === 'callback'"
                      class="grid grid-cols-1 gap-2 rounded-[6px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/30 p-2 sm:grid-cols-12 sm:items-center"
                    >
                      <label
                        class="inline-flex cursor-pointer items-center gap-1.5 text-[11px] font-medium text-[var(--ink-secondary)] sm:col-span-5"
                        title="点击按钮时直接原位编辑原菜单消息文案与按钮（无新配图时生效），构建丝滑多级菜单，编辑失败自动降级补发新消息"
                      >
                        <input v-model="rule.edit_in_place" type="checkbox" class="rounded" />
                        <span>原位编辑原菜单消息（多级菜单不刷屏）</span>
                      </label>
                      <input
                        v-model="rule.callback_toast"
                        maxlength="200"
                        class="input !py-1 text-xs sm:col-span-7"
                        placeholder="可选：点击后顶部 Toast 反馈提示（≤200字，支持 {first_name} 与 Spintax）"
                      />
                    </div>
                    <!-- 可选：命中本规则时切换私聊底部子菜单键盘 -->
                    <div class="space-y-1">
                      <label class="block text-[10.5px] text-[var(--muted)]">
                        可选：私聊命中后切换底部快捷键盘子菜单（每行用 <code class="mono">|</code> 分隔，如 <code class="mono">🔥 套餐A | ⭐ 套餐B</code>）
                      </label>
                      <textarea
                        rows="2"
                        class="input w-full font-mono text-[11px]"
                        :value="formatReplyKeyboardText(rule.reply_keyboard)"
                        placeholder="留空保持用户当前底部键盘不变"
                        @change="(e) => { rule.reply_keyboard = parseReplyKeyboardText((e.target as HTMLTextAreaElement).value) }"
                      ></textarea>
                    </div>
                  </div>
                </div>

                <!-- 规则内联键盘按钮行 -->
                <div class="space-y-1.5 rounded-[6px] bg-[var(--surface-alt)] p-2.5">
                  <div class="flex items-center justify-between">
                    <span class="text-[11px] font-medium text-[var(--ink-secondary)]">
                      附带内联键盘按钮（支持外链 URL / 回调触发 / Mini App / 一键复制）
                    </span>
                    <button
                      type="button"
                      class="btn btn-xs !py-0.5 !text-[10.5px]"
                      @click="addButtonRowTo(rule.inline_buttons)"
                    >
                      + 添加一行按钮
                    </button>
                  </div>
                  <div
                    v-for="(row, rowIdx) in rule.inline_buttons"
                    :key="rowIdx"
                    class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface)] p-2"
                  >
                    <div class="flex items-center justify-between text-[10.5px] text-[var(--muted)]">
                      <span>第 {{ rowIdx + 1 }} 行</span>
                      <div class="flex items-center gap-1.5">
                        <button
                          type="button"
                          class="text-[var(--accent)] hover:underline"
                          @click="addButtonToRow(row)"
                        >
                          + 同行加按钮
                        </button>
                        <button
                          type="button"
                          class="text-rose-500 hover:underline"
                          @click="rule.inline_buttons.splice(rowIdx, 1)"
                        >
                          删行
                        </button>
                      </div>
                    </div>
                    <div
                      v-for="(btn, bIdx) in row"
                      :key="bIdx"
                      class="grid grid-cols-1 gap-1.5 sm:grid-cols-12"
                    >
                      <input
                        v-model="btn.text"
                        class="input !py-1 text-xs sm:col-span-3"
                        placeholder="按钮文字"
                      />
                      <select
                        :value="botBtnKind(btn)"
                        class="input !py-1 text-xs sm:col-span-3"
                        @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                      >
                        <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                          {{ opt.label }}
                        </option>
                      </select>
                      <input
                        :value="botBtnValue(btn)"
                        class="input mono !py-1 text-xs sm:col-span-5"
                        :placeholder="botBtnPlaceholder(btn)"
                        @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                      />
                      <button
                        type="button"
                        class="btn btn-ghost btn-xs text-rose-500 sm:col-span-1"
                        @click="row.splice(bIdx, 1)"
                      >
                        <X class="h-3 w-3" />
                      </button>
                    </div>
                  </div>
                </div>
              </div>
            </div>
            </div>
            </div>
          </div>

          <!-- Tab 4: 消息推送与变现 -->
          <div v-else-if="activeSubTab === 'send'" class="space-y-4 p-5 text-xs">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="segmented flex-wrap">
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11.5px]"
                  :class="sendMode === 'single' ? 'segmented-btn-active' : ''"
                  @click="sendMode = 'single'"
                >
                  <Send class="mr-1 inline h-3.5 w-3.5" />
                  单发推送
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11.5px]"
                  :class="sendMode === 'broadcast' ? 'segmented-btn-active' : ''"
                  @click="sendMode = 'broadcast'"
                >
                  <Megaphone class="mr-1 inline h-3.5 w-3.5" />
                  批量广播
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11.5px]"
                  :class="sendMode === 'album' ? 'segmented-btn-active' : ''"
                  @click="sendMode = 'album'"
                >
                  <ImagePlus class="mr-1 inline h-3.5 w-3.5" />
                  多图相册
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11.5px]"
                  :class="sendMode === 'poll' ? 'segmented-btn-active' : ''"
                  @click="sendMode = 'poll'"
                >
                  <BarChart3 class="mr-1 inline h-3.5 w-3.5" />
                  原生投票
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11.5px]"
                  :class="sendMode === 'relay' ? 'segmented-btn-active' : ''"
                  @click="sendMode = 'relay'"
                >
                  <ExternalLink class="mr-1 inline h-3.5 w-3.5" />
                  贴文转推
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11.5px]"
                  :class="sendMode === 'stars' ? 'segmented-btn-active' : ''"
                  @click="sendMode = 'stars'; if (!starsLedger) loadStarsLedger()"
                >
                  <Sparkles class="mr-1 inline h-3.5 w-3.5 text-amber-500" />
                  Stars 收款
                </button>
              </div>
              <div v-if="sendMode !== 'poll' && sendMode !== 'stars' && sendMode !== 'relay'" class="w-40">
                <AppSelect v-model="sendParseMode" :options="PARSE_MODE_OPTIONS" size="sm" />
              </div>
            </div>

            <!-- 原生投票 / 有奖测验表单 -->
            <template v-if="sendMode === 'poll'">
              <div class="grid grid-cols-1 gap-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 sm:grid-cols-2">
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">投递方式</label>
                  <AppSelect
                    v-model="pollDeliverMode"
                    :options="[
                      { value: 'single', label: '发给单个群组 / 频道 / 用户' },
                      { value: 'broadcast', label: '批量广播至活跃订阅者 / 群组' },
                    ]"
                    size="sm"
                  />
                </div>
                <div v-if="pollDeliverMode === 'single'">
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">目标 Chat ID / @频道名</label>
                  <input
                    v-model="sendChatTarget"
                    class="input mono text-xs"
                    placeholder="-1001234567890 或 @mychannel"
                  />
                </div>
                <div v-else>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">广播目标范围</label>
                  <AppSelect
                    v-model="broadcastScope"
                    :options="[
                      { value: 'all', label: `全部活跃目标 (${subscribers.filter((s) => !s.blocked).length})` },
                      { value: 'groups', label: `仅群组与频道 (${subscribers.filter((s) => !s.blocked && s.chat_type !== 'private').length})` },
                      { value: 'private', label: `仅私聊订阅者 (${subscribers.filter((s) => !s.blocked && s.chat_type === 'private').length})` },
                    ]"
                    size="sm"
                  />
                </div>
                <div v-if="pollDeliverMode === 'single'" class="sm:col-span-2">
                  <AppSelect
                    :model-value="''"
                    :options="subscriberQuickPickOptions"
                    size="sm"
                    @update:model-value="(v) => { if (v) sendChatTarget = String(v) }"
                  />
                </div>
              </div>

              <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                <div class="sm:col-span-2">
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">投票问题（1–300 字）</label>
                  <input
                    v-model="pollQuestion"
                    maxlength="300"
                    class="input text-xs"
                    placeholder="如：您最希望我们下期上线哪项功能？"
                  />
                </div>
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">投票类型</label>
                  <AppSelect
                    v-model="pollType"
                    :options="[
                      { value: 'regular', label: '普通投票 (Regular)' },
                      { value: 'quiz', label: '有奖测验 (Quiz 单选标准答案)' },
                    ]"
                    size="sm"
                  />
                </div>
              </div>

              <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] p-3.5">
                <div class="flex items-center justify-between">
                  <span class="font-medium text-[var(--ink-secondary)]">投票选项（2–10 项，每项 ≤100 字）</span>
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="pollOptions.length >= 10"
                    @click="addPollOption"
                  >
                    <Plus class="h-3 w-3" />
                    添加选项
                  </button>
                </div>
                <div
                  v-for="(_, oIdx) in pollOptions"
                  :key="oIdx"
                  class="flex items-center gap-2"
                >
                  <label
                    v-if="pollType === 'quiz'"
                    class="inline-flex shrink-0 cursor-pointer items-center gap-1 text-[11px] text-[var(--ink-secondary)]"
                    title="设为正确答案"
                  >
                    <input
                      v-model="pollCorrectOptionIdx"
                      type="radio"
                      name="bot-quiz-correct"
                      :value="oIdx"
                    />
                    <span>正解</span>
                  </label>
                  <span v-else class="w-5 shrink-0 text-center tabular-nums text-[11px] text-[var(--muted)]">
                    {{ oIdx + 1 }}.
                  </span>
                  <input
                    v-model="pollOptions[oIdx]"
                    maxlength="100"
                    class="input flex-1 !py-1 text-xs"
                    :placeholder="`选项 ${oIdx + 1}`"
                  />
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs text-rose-500"
                    :disabled="pollOptions.length <= 2"
                    @click="removePollOption(oIdx)"
                  >
                    <X class="h-3.5 w-3.5" />
                  </button>
                </div>
                <div v-if="pollType === 'quiz'" class="pt-1">
                  <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">答错/揭晓答案解析（可选，≤200 字）</label>
                  <input
                    v-model="pollExplanation"
                    maxlength="200"
                    class="input text-xs"
                    placeholder="答题后自动弹出的解析提示…"
                  />
                </div>
              </div>

              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-4 text-[11.5px] text-[var(--ink-secondary)]">
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="pollIsAnonymous" type="checkbox" class="rounded" />
                    <span>匿名投票</span>
                  </label>
                  <label v-if="pollType === 'regular'" class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="pollAllowsMultiple" type="checkbox" class="rounded" />
                    <span>允许多选</span>
                  </label>
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="pollProtectContent" type="checkbox" class="rounded" />
                    <span>禁止转发/保存</span>
                  </label>
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="sendSilent" type="checkbox" class="rounded" />
                    <span>静默推送</span>
                  </label>
                </div>
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  :disabled="busyAction === 'poll_send'"
                  @click="submitSendPoll"
                >
                  <BarChart3 class="h-3.5 w-3.5" />
                  {{
                    busyAction === 'poll_send'
                      ? '发起中…'
                      : pollDeliverMode === 'single'
                        ? '立即发起投票'
                        : '批量广播投票'
                  }}
                </button>
              </div>
            </template>

            <!-- Telegram Stars (XTR) 原生收款直链 / 账单推送 + 实时收入账本 -->
            <template v-else-if="sendMode === 'stars'">
              <div class="space-y-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-4">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div class="font-semibold text-[var(--ink)]">Telegram Stars (XTR) 原生收款生成器</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      免第三方支付接口直接通过 Telegram 官方 Stars 收费：生成可嵌入按钮/群发的收款直链，或直接向买家/频道发送原生付款卡片
                    </div>
                  </div>
                  <div class="w-52">
                    <AppSelect
                      v-model="starsDeliverMode"
                      :options="[
                        { value: 'link', label: '生成可分享直链 (t.me/$...)' },
                        { value: 'send', label: '直发付款卡片至指定聊天' },
                      ]"
                      size="sm"
                    />
                  </div>
                </div>

                <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">商品标题（≤32 字符）</label>
                    <input v-model="starsTitle" maxlength="32" class="input !bg-[var(--surface)] text-xs" placeholder="如：VIP 专属频道月卡" />
                  </div>
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">定价（Telegram Stars 颗数）</label>
                    <input v-model.number="starsAmount" type="number" min="1" max="100000" class="input !bg-[var(--surface)] tabular-nums text-xs" />
                  </div>
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">订单标识 payload（用于自动发货与 Webhook 区分）</label>
                    <input v-model="starsPayload" maxlength="100" class="input mono !bg-[var(--surface)] text-xs" placeholder="vip_30d" />
                  </div>
                </div>

                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">商品说明（≤255 字符）</label>
                  <textarea
                    v-model="starsDescription"
                    rows="2"
                    maxlength="255"
                    class="textarea !bg-[var(--surface)] text-xs"
                    placeholder="支付成功后系统将自动私发 VIP 专属频道邀请链接并开通 30 天权益…"
                  ></textarea>
                </div>

                <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div v-if="starsDeliverMode === 'send'">
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">目标 Chat ID / @频道名</label>
                    <input v-model="sendChatTarget" class="input mono !bg-[var(--surface)] text-xs" placeholder="123456789 或 -1001234567890" />
                  </div>
                  <div v-else>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">账单价格行标签（可选，默认复用标题）</label>
                    <input v-model="starsPriceLabel" maxlength="32" class="input !bg-[var(--surface)] text-xs" placeholder="如：30天会员费" />
                  </div>
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">商品封面图 HTTPS URL（可选）</label>
                    <input v-model="starsPhotoUrl" class="input mono !bg-[var(--surface)] text-xs" placeholder="https://example.com/vip-cover.jpg" />
                  </div>
                </div>

                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="text-[11px] text-[var(--muted)]">
                    提示：收款前请确保已在当前 Bot 开启「7×24 长轮询托管」，以便自动秒回 <code class="mono">pre_checkout_query</code> 并执行自动发货
                  </div>
                  <button
                    type="button"
                    class="btn btn-primary btn-sm"
                    :disabled="busyAction === 'stars_invoice'"
                    @click="submitStarsInvoice"
                  >
                    <Sparkles class="h-3.5 w-3.5" />
                    {{
                      busyAction === 'stars_invoice'
                        ? '处理中…'
                        : starsDeliverMode === 'link'
                          ? '生成 Stars 收款直链'
                          : '立即发送 Stars 付款卡片'
                    }}
                  </button>
                </div>

                <div
                  v-if="starsGeneratedLink"
                  class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-emerald-300/70 bg-emerald-50/70 p-2.5 dark:border-emerald-500/30 dark:bg-emerald-500/10"
                >
                  <div class="min-w-0 flex-1">
                    <div class="text-[11px] font-semibold text-emerald-800 dark:text-emerald-300">
                      ✅ 已生成官方 Telegram Stars 收款直链：
                    </div>
                    <div class="mono truncate text-xs text-[var(--ink)]">{{ starsGeneratedLink }}</div>
                  </div>
                  <div class="flex items-center gap-1.5">
                    <button
                      type="button"
                      class="btn btn-xs"
                      @click="openLinkQrModal('Telegram Stars 收款码', starsGeneratedLink)"
                    >
                      <QrCode class="h-3 w-3" />
                      收款码
                    </button>
                    <button
                      type="button"
                      class="btn btn-xs"
                      @click="copyText(starsGeneratedLink, 'Stars 收款直链')"
                    >
                      <Copy class="h-3 w-3" />
                      复制直链
                    </button>
                    <button
                      type="button"
                      class="btn btn-primary btn-xs"
                      @click="attachStarsLinkToSendButtons"
                    >
                      一键填入广播按钮
                    </button>
                  </div>
                </div>
              </div>

              <!-- 实时 Stars 收入账本 (getStarTransactions) -->
              <div class="space-y-3 rounded-[8px] border border-[var(--line-subtle)] p-4">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex flex-wrap items-center gap-2">
                    <span class="font-semibold text-[var(--ink)]">实时 Telegram Stars 收入流水账本</span>
                    <template v-if="starsLedger">
                      <span class="badge badge-green tabular-nums">净余额 {{ starsLedger.net_stars }} ⭐</span>
                      <span class="badge badge-blue tabular-nums">累计收款 {{ starsLedger.total_received_stars }} ⭐</span>
                      <span class="badge tabular-nums">{{ starsLedger.transaction_count }} 笔记录</span>
                    </template>
                  </div>
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="loadingStarsLedger"
                    @click="loadStarsLedger"
                  >
                    <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingStarsLedger }" />
                    刷新账单
                  </button>
                </div>

                <div v-if="!starsLedger" class="py-6 text-center text-[var(--muted)]">
                  点击右上角「刷新账单」实时同步该 Bot 的 Telegram Stars 收支流水
                </div>
                <div v-else-if="starsLedger.transactions.length === 0" class="py-6 text-center text-[var(--muted)]">
                  该 Bot 暂无 Telegram Stars 交易记录
                </div>
                <div v-else class="max-h-64 overflow-y-auto rounded-[6px] border border-[var(--line-subtle)]">
                  <table class="w-full text-left text-[11.5px]">
                    <thead class="sticky top-0 bg-[var(--surface-alt)] text-[var(--muted)]">
                      <tr>
                        <th class="px-3 py-2 font-medium">方向</th>
                        <th class="px-3 py-2 font-medium">Stars 金额</th>
                        <th class="px-3 py-2 font-medium">交易方</th>
                        <th class="px-3 py-2 font-medium">商品标识</th>
                        <th class="px-3 py-2 font-medium">时间</th>
                        <th class="px-3 py-2 text-right font-medium">操作</th>
                      </tr>
                    </thead>
                    <tbody class="divide-y divide-[var(--line-subtle)]">
                      <tr v-for="tx in starsLedger.transactions" :key="tx.id">
                        <td class="px-3 py-1.5">
                          <span class="badge !py-0 !text-[10px]" :class="tx.direction === 'in' ? 'badge-green' : 'badge-red'">
                            {{ tx.direction === 'in' ? '收款' : '支出/退' }}
                          </span>
                        </td>
                        <td class="px-3 py-1.5 font-semibold tabular-nums" :class="tx.direction === 'in' ? 'text-emerald-600 dark:text-emerald-400' : 'text-rose-600'">
                          {{ tx.direction === 'in' ? '+' : '-' }}{{ tx.amount }} ⭐
                        </td>
                        <td class="px-3 py-1.5 text-[var(--ink)]">
                          {{ tx.peer_label }}
                          <span v-if="tx.username" class="mono text-[10.5px] text-[var(--accent)]">@{{ tx.username }}</span>
                        </td>
                        <td class="mono px-3 py-1.5 text-[var(--muted)]">{{ tx.invoice_payload || '-' }}</td>
                        <td class="px-3 py-1.5 tabular-nums text-[var(--muted)]">{{ tx.date }}</td>
                        <td class="px-3 py-1.5 text-right">
                          <button
                            v-if="tx.direction === 'in' && (tx.user_id || 0) > 0 && tx.id"
                            type="button"
                            class="btn btn-xs text-rose-600 !px-1.5 !py-0.5 !text-[10.5px]"
                            :disabled="refundingStarTxId === tx.id"
                            title="通过官方 refundStarPayment 原路退还该笔 Stars 订单"
                            @click="handleRefundStarTransaction(tx)"
                          >
                            {{ refundingStarTxId === tx.id ? '退款中…' : '原路退款' }}
                          </button>
                          <span v-else class="text-[var(--muted)]">-</span>
                        </td>
                      </tr>
                    </tbody>
                  </table>
                </div>
              </div>
            </template>

            <!-- 多图相册 (sendMediaGroup, 2-10张图合并为一条相册推送/广播) -->
            <template v-else-if="sendMode === 'album'">
              <div class="space-y-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5">
                <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">投递方式</label>
                    <AppSelect
                      v-model="albumDeliverMode"
                      :options="[
                        { value: 'single', label: '发给单个群组 / 频道 / 用户' },
                        { value: 'broadcast', label: '批量广播至活跃订阅者 / 群组' },
                      ]"
                      size="sm"
                    />
                  </div>
                  <template v-if="albumDeliverMode === 'single'">
                    <div class="sm:col-span-2">
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">目标 Chat ID / @频道名</label>
                      <input
                        v-model="sendChatTarget"
                        class="input mono text-xs"
                        placeholder="-1001234567890 或 @mychannel"
                      />
                    </div>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">快速选择已收录目标</label>
                      <AppSelect
                        :model-value="''"
                        :options="subscriberQuickPickOptions"
                        size="sm"
                        @update:model-value="(v) => { if (v) sendChatTarget = String(v) }"
                      />
                    </div>
                  </template>
                  <template v-else>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">广播目标范围</label>
                      <AppSelect
                        v-model="broadcastScope"
                        :options="[
                          { value: 'all', label: `全部活跃 (${subscribers.filter((s) => !s.blocked).length})` },
                          { value: 'private', label: `仅私聊 (${subscribers.filter((s) => !s.blocked && s.chat_type === 'private').length})` },
                          { value: 'groups', label: `仅群/频道 (${subscribers.filter((s) => !s.blocked && s.chat_type !== 'private').length})` },
                        ]"
                        size="sm"
                      />
                    </div>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">深链渠道筛选</label>
                      <AppSelect v-model="broadcastCampaignFilter" :options="broadcastCampaignOptions" size="sm" />
                    </div>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">标签分群筛选</label>
                      <AppSelect v-model="broadcastTagFilter" :options="broadcastTagOptions" size="sm" />
                    </div>
                  </template>
                </div>
                <div v-if="albumDeliverMode === 'broadcast'" class="text-[11px] text-[var(--muted)] tabular-nums">
                  预计触达 <strong class="text-[var(--ink)]">{{ matchedBroadcastTargetCount }}</strong> 个活跃目标 · 首条发送成功后自动缓存整组 <code class="mono">file_id</code> 极速广播
                </div>
              </div>

              <div class="space-y-2">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="segmented">
                    <button
                      type="button"
                      class="segmented-btn !py-0.5 !text-[11px]"
                      :class="albumSourceMode === 'local' ? 'segmented-btn-active' : ''"
                      @click="albumSourceMode = 'local'"
                    >
                      本地多图直传 (免图床)
                    </button>
                    <button
                      type="button"
                      class="segmented-btn !py-0.5 !text-[11px]"
                      :class="albumSourceMode === 'urls' ? 'segmented-btn-active' : ''"
                      @click="albumSourceMode = 'urls'"
                    >
                      公网 HTTPS URL 列表
                    </button>
                  </div>
                  <span
                    class="badge !py-0 !text-[10.5px] tabular-nums"
                    :class="activeAlbumCount >= 2 && activeAlbumCount <= 10 ? 'badge-green' : 'badge-amber'"
                  >
                    已选 {{ activeAlbumCount }} / 10 张（需 2–10 张）
                  </span>
                </div>

                <div
                  v-if="albumSourceMode === 'local'"
                  class="space-y-2 rounded-[8px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)]/60 p-3"
                >
                  <div class="flex flex-wrap items-center justify-between gap-2">
                    <label class="btn btn-xs cursor-pointer">
                      <ImagePlus class="h-3.5 w-3.5 text-[var(--accent)]" />
                      <span>选择本地图片 (支持多选，单张 ≤10MB，总计 ≤25MB)</span>
                      <input
                        type="file"
                        multiple
                        accept="image/jpeg,image/png,image/webp"
                        class="hidden"
                        @change="onAlbumLocalFilesChange"
                      />
                    </label>
                    <button
                      v-if="albumLocalFiles.length > 0"
                      type="button"
                      class="btn btn-ghost btn-xs text-rose-600"
                      @click="albumLocalFiles = []"
                    >
                      清空已选
                    </button>
                  </div>
                  <div v-if="albumLocalFiles.length > 0" class="flex flex-wrap gap-1.5">
                    <span
                      v-for="(f, idx) in albumLocalFiles"
                      :key="`${f.name}_${idx}`"
                      class="inline-flex items-center gap-1.5 rounded border border-[var(--line-subtle)] bg-[var(--surface)] px-2 py-1 text-[11px]"
                    >
                      <span class="font-semibold text-[var(--accent)]">#{{ idx + 1 }}</span>
                      <span class="max-w-[160px] truncate text-[var(--ink)]">{{ f.name }}</span>
                      <span class="tabular-nums text-[var(--muted)]">{{ (f.size / 1024).toFixed(0) }}KB</span>
                      <button
                        type="button"
                        class="text-[var(--muted)] hover:text-rose-500"
                        @click="albumLocalFiles.splice(idx, 1)"
                      >
                        <X class="h-3 w-3" />
                      </button>
                    </span>
                  </div>
                  <div v-else class="text-[11px] text-[var(--muted)]">
                    无需外部图床：直接多选 2–10 张本地商品图/海报，系统自动以官方 <code class="mono">sendMediaGroup (attach://)</code> 合并发出，广播模式自动缓存 <code class="mono">file_id</code> 极速群发。
                  </div>
                </div>

                <textarea
                  v-else
                  v-model="albumPhotoUrlsText"
                  rows="4"
                  class="textarea mono text-xs"
                  placeholder="https://example.com/product-1.jpg&#10;https://example.com/product-2.jpg&#10;https://example.com/product-3.jpg"
                ></textarea>
              </div>

              <div class="space-y-1.5">
                <label class="block font-medium text-[var(--ink-secondary)]">
                  相册首图配文（可选，≤1024 字；广播支持 <code class="mono">{first_name}</code> / <code class="mono">{username}</code>）
                </label>
                <textarea
                  v-model="sendText"
                  rows="3"
                  class="textarea text-xs"
                  placeholder="输入附在相册首图上的产品介绍或活动说明…"
                ></textarea>
              </div>

              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-4 text-[11.5px] text-[var(--ink-secondary)]">
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="sendSilent" type="checkbox" class="rounded" />
                    <span>静默推送</span>
                  </label>
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="sendProtectContent" type="checkbox" class="rounded" />
                    <span>禁止转发/保存</span>
                  </label>
                  <label
                    class="inline-flex cursor-pointer items-center gap-1.5 text-amber-700 dark:text-amber-300"
                    title="为相册内所有图片开启 Telegram 原生剧透模糊遮罩（has_spoiler）"
                  >
                    <input v-model="sendHasSpoiler" type="checkbox" class="rounded" />
                    <span>相册剧透遮罩</span>
                  </label>
                  <div class="inline-flex items-center gap-1.5">
                    <span class="text-[var(--muted)]">整组自毁:</span>
                    <div class="w-40">
                      <AppSelect v-model="sendAutoDeleteMins" :options="BOT_AUTO_DELETE_OPTIONS" size="sm" />
                    </div>
                  </div>
                </div>
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  :disabled="busyAction === 'album_send' || activeAlbumCount < 2 || activeAlbumCount > 10"
                  @click="submitSendMediaGroup"
                >
                  <ImagePlus class="h-3.5 w-3.5" />
                  {{
                    busyAction === 'album_send'
                      ? '相册推送中…'
                      : albumDeliverMode === 'single'
                        ? `推送 ${activeAlbumCount} 图相册`
                        : `批量广播 ${activeAlbumCount} 图相册`
                  }}
                </button>
              </div>
            </template>

            <!-- 频道/群组贴文全介质无损转推 (copyMessage 无痕复制 / forwardMessage 导流转发) -->
            <template v-else-if="sendMode === 'relay'">
              <div class="space-y-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5">
                <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
                  <div>
                    <label class="mb-1 block font-medium text-[var(--ink-secondary)]">投递方式</label>
                    <AppSelect
                      v-model="relayDeliverMode"
                      :options="[
                        { value: 'single', label: '发给单个群组 / 频道 / 用户' },
                        { value: 'broadcast', label: '批量广播至活跃订阅者 / 群组' },
                      ]"
                      size="sm"
                    />
                  </div>
                  <template v-if="relayDeliverMode === 'single'">
                    <div class="sm:col-span-2">
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">目标 Chat ID / @频道名</label>
                      <input
                        v-model="sendChatTarget"
                        class="input mono text-xs"
                        placeholder="-1001234567890 或 @mychannel"
                      />
                    </div>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">快速选择已收录目标</label>
                      <AppSelect
                        :model-value="''"
                        :options="subscriberQuickPickOptions"
                        size="sm"
                        @update:model-value="(v) => { if (v) sendChatTarget = String(v) }"
                      />
                    </div>
                  </template>
                  <template v-else>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">广播目标范围</label>
                      <AppSelect
                        v-model="broadcastScope"
                        :options="[
                          { value: 'all', label: `全部活跃 (${subscribers.filter((s) => !s.blocked).length})` },
                          { value: 'private', label: `仅私聊 (${subscribers.filter((s) => !s.blocked && s.chat_type === 'private').length})` },
                          { value: 'groups', label: `仅群/频道 (${subscribers.filter((s) => !s.blocked && s.chat_type !== 'private').length})` },
                        ]"
                        size="sm"
                      />
                    </div>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">深链渠道筛选</label>
                      <AppSelect v-model="broadcastCampaignFilter" :options="broadcastCampaignOptions" size="sm" />
                    </div>
                    <div>
                      <label class="mb-1 block font-medium text-[var(--ink-secondary)]">标签分群筛选</label>
                      <AppSelect v-model="broadcastTagFilter" :options="broadcastTagOptions" size="sm" />
                    </div>
                  </template>
                </div>
                <div v-if="relayDeliverMode === 'broadcast'" class="text-[11px] text-[var(--muted)] tabular-nums">
                  预计触达 <strong class="text-[var(--ink)]">{{ matchedBroadcastTargetCount }}</strong> 个活跃目标 · 零文件重传开销，完整保留视频 / 动图 / 音频 / 贴纸与官方排版！
                </div>
              </div>

              <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                <div class="sm:col-span-2">
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">
                    源频道 / 群组贴文链接（Bot 须已在来源频道/群组内具备可见权限）
                  </label>
                  <input
                    v-model="relayPostLink"
                    class="input mono text-xs"
                    placeholder="https://t.me/my_official_channel/458 或 https://t.me/c/1987654321/458"
                  />
                </div>
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">转推策略</label>
                  <div class="segmented mt-0.5 w-full">
                    <button
                      type="button"
                      class="segmented-btn flex-1 !py-1 !text-[11px]"
                      :class="relayDropAuthor ? 'segmented-btn-active' : ''"
                      @click="relayDropAuthor = true"
                    >
                      无痕复制 (去来源)
                    </button>
                    <button
                      type="button"
                      class="segmented-btn flex-1 !py-1 !text-[11px]"
                      :class="!relayDropAuthor ? 'segmented-btn-active' : ''"
                      @click="relayDropAuthor = false"
                    >
                      保留来源转发
                    </button>
                  </div>
                </div>
              </div>

              <!-- 无痕复制支持附加全新转化 CTA 内联按钮 -->
              <div
                v-if="relayDropAuthor"
                class="space-y-1.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3"
              >
                <div class="flex items-center justify-between">
                  <span class="font-medium text-[var(--ink-secondary)]">无痕复制专属：替换/附加底部内联 CTA 按钮（可选）</span>
                  <button
                    type="button"
                    class="btn btn-xs !py-0.5 !text-[11px]"
                    @click="addButtonRowTo(sendButtons)"
                  >
                    + 添加一行按钮
                  </button>
                </div>
                <div
                  v-for="(row, rowIdx) in sendButtons"
                  :key="rowIdx"
                  class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface)] p-2"
                >
                  <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-1 gap-1.5 sm:grid-cols-12">
                    <input v-model="btn.text" class="input !py-1 text-xs sm:col-span-3" placeholder="按钮标题" />
                    <select
                      :value="botBtnKind(btn)"
                      class="input !py-1 text-xs sm:col-span-3"
                      @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                    >
                      <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                        {{ opt.label }}
                      </option>
                    </select>
                    <input
                      :value="botBtnValue(btn)"
                      class="input mono !py-1 text-xs sm:col-span-5"
                      :placeholder="botBtnPlaceholder(btn)"
                      @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                    />
                    <button type="button" class="btn btn-ghost btn-xs text-rose-500 sm:col-span-1" @click="row.splice(bIdx, 1); if (row.length === 0) sendButtons.splice(rowIdx, 1)">
                      <X class="h-3 w-3" />
                    </button>
                  </div>
                </div>
              </div>

              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-4 text-[11.5px] text-[var(--ink-secondary)]">
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="sendSilent" type="checkbox" class="rounded" />
                    <span>静默推送</span>
                  </label>
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="sendProtectContent" type="checkbox" class="rounded" />
                    <span>禁止转发/保存</span>
                  </label>
                  <label class="inline-flex cursor-pointer items-center gap-1.5">
                    <input v-model="sendPinAfter" type="checkbox" class="rounded" />
                    <span>群/频道发后自动置顶</span>
                  </label>
                  <div class="inline-flex items-center gap-1.5">
                    <span class="text-[var(--muted)]">发后自毁:</span>
                    <div class="w-40">
                      <AppSelect v-model="sendAutoDeleteMins" :options="BOT_AUTO_DELETE_OPTIONS" size="sm" />
                    </div>
                  </div>
                </div>
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  :disabled="busyAction === 'relay_send' || !relayPostLink.trim()"
                  @click="submitRelayBotPost"
                >
                  <ExternalLink class="h-3.5 w-3.5" />
                  {{
                    busyAction === 'relay_send'
                      ? '转推中…'
                      : relayDeliverMode === 'single'
                        ? relayDropAuthor
                          ? '无痕复制推送'
                          : '保留来源转发'
                        : relayDropAuthor
                          ? '批量无痕复制广播'
                          : '批量保留来源广播'
                  }}
                </button>
              </div>
            </template>

            <template v-else>

            <div v-if="sendMode === 'single'" class="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div>
                <label class="mb-1 block font-medium text-[var(--ink-secondary)]">
                  目标 Chat ID / @频道名（话题群支持追加 <code class="mono">#话题ID</code>）
                </label>
                <input
                  v-model="sendChatTarget"
                  class="input mono text-xs"
                  placeholder="如：123456789 / -1001234567890#42 / @mychannel"
                />
              </div>
              <div>
                <label class="mb-1 block font-medium text-[var(--ink-secondary)]">或从已收录目标快速填入</label>
                <AppSelect
                  :model-value="''"
                  :options="subscriberQuickPickOptions"
                  size="sm"
                  @update:model-value="(v) => { if (v) sendChatTarget = String(v) }"
                />
              </div>
            </div>

            <div v-else class="space-y-2.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5">
              <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">广播目标范围（自动跳过拉黑）</label>
                  <AppSelect
                    v-model="broadcastScope"
                    :options="[
                      { value: 'all', label: `全部活跃目标 (${subscribers.filter((s) => !s.blocked).length})` },
                      { value: 'private', label: `仅私聊订阅者 (${subscribers.filter((s) => !s.blocked && s.chat_type === 'private').length})` },
                      { value: 'groups', label: `仅群组与频道 (${subscribers.filter((s) => !s.blocked && s.chat_type !== 'private').length})` },
                    ]"
                    size="sm"
                  />
                </div>
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">深链渠道精准筛选（Deep-Link 分群）</label>
                  <AppSelect v-model="broadcastCampaignFilter" :options="broadcastCampaignOptions" size="sm" />
                </div>
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">订阅者标签分群（自动/手动标签）</label>
                  <AppSelect v-model="broadcastTagFilter" :options="broadcastTagOptions" size="sm" />
                </div>
                <div>
                  <label class="mb-1 block font-medium text-[var(--ink-secondary)]">单条推送间隔（毫秒，50–5000）</label>
                  <input
                    v-model.number="broadcastDelayMs"
                    type="number"
                    min="50"
                    max="5000"
                    class="input tabular-nums text-xs"
                  />
                </div>
              </div>
              <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--muted)]">
                <div class="flex flex-wrap items-center gap-x-2.5 gap-y-1 tabular-nums">
                  <span>
                    当前条件预计触达
                    <strong :class="matchedBroadcastTargetCount === 0 ? 'text-amber-600 dark:text-amber-400' : 'text-[var(--ink)]'">
                      {{ matchedBroadcastTargetCount }}
                    </strong>
                    个活跃目标
                  </span>
                  <span v-if="broadcastEstimatedDurationLabel" class="text-[var(--ink-secondary)]">
                    · {{ broadcastEstimatedDurationLabel }}
                  </span>
                  <span
                    v-if="matchedBroadcastTargetCount === 0"
                    class="font-medium text-amber-700 dark:text-amber-300"
                  >
                    · 暂无匹配活跃目标，请调整范围或筛选条件
                  </span>
                  <span
                    v-if="selectedBot?.status === 'Token异常'"
                    class="font-semibold text-rose-600 dark:text-rose-400"
                  >
                    · 当前 Bot Token 异常，建议先校验或更换 Token
                  </span>
                  <span
                    v-if="sendIncompleteButtonsCount > 0"
                    class="font-medium text-amber-700 dark:text-amber-300"
                  >
                    · {{ sendIncompleteButtonsCount }} 个 CTA 按钮缺少标题或跳转值
                  </span>
                </div>
                <span
                  v-if="broadcastSelectedChatIds.length > 0"
                  class="inline-flex items-center gap-1.5 rounded-full bg-[var(--accent-soft)] px-2.5 py-0.5 font-medium text-[var(--accent)]"
                >
                  <span>已锁定定向推送 {{ broadcastSelectedChatIds.length }} 个指定目标</span>
                  <button
                    type="button"
                    class="hover:text-rose-500"
                    title="清除定向白名单"
                    @click="broadcastSelectedChatIds = []"
                  >
                    <X class="h-3 w-3" />
                  </button>
                </span>
              </div>
            </div>

            <div class="space-y-2">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <label class="block font-medium text-[var(--ink-secondary)]">
                  可选媒体附件（直传本地图片 / PDF·视频·文件 ≤25MB 免图床，或填写公网图片 URL）
                </label>
                <div class="flex flex-wrap items-center gap-1.5">
                  <input
                    ref="localPhotoInput"
                    type="file"
                    accept="image/png,image/jpeg,image/webp,image/gif"
                    class="hidden"
                    @change="onSelectLocalPhoto"
                  />
                  <input
                    ref="localDocInput"
                    type="file"
                    class="hidden"
                    @change="onSelectLocalDoc"
                  />
                  <button
                    type="button"
                    class="btn btn-xs"
                    @click="localPhotoInput?.click()"
                  >
                    <ImagePlus class="h-3 w-3" />
                    {{ localPhotoFile ? '更换图片' : '本地图片' }}
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs"
                    @click="localDocInput?.click()"
                  >
                    <FileUp class="h-3 w-3" />
                    {{ localDocFile ? '更换附件' : 'PDF/视频/文件' }}
                  </button>
                  <button
                    v-if="localPhotoFile || localDocFile"
                    type="button"
                    class="btn btn-ghost btn-xs text-rose-600"
                    @click="localPhotoFile = null; localDocFile = null"
                  >
                    移除已选
                  </button>
                </div>
              </div>
              <div
                v-if="localDocFile"
                class="flex items-center justify-between rounded-[6px] border border-[var(--line-subtle)] bg-[var(--accent-soft)] px-3 py-1.5 text-[11.5px] text-[var(--ink)]"
              >
                <span class="truncate font-medium">
                  已选文件附件：{{ localDocFile.name }} ({{ Math.max(1, Math.round(localDocFile.size / 1024)) }} KB)
                </span>
                <span class="shrink-0 text-[10.5px] text-[var(--muted)]">sendDocument · 广播复用 file_id</span>
              </div>
              <div
                v-else-if="localPhotoFile"
                class="flex items-center justify-between rounded-[6px] border border-[var(--line-subtle)] bg-[var(--accent-soft)] px-3 py-1.5 text-[11.5px] text-[var(--ink)]"
              >
                <span class="truncate font-medium">
                  已选本地配图：{{ localPhotoFile.name }} ({{ Math.round(localPhotoFile.size / 1024) }} KB)
                </span>
                <span class="shrink-0 text-[10.5px] text-[var(--muted)]">广播时首条直传并复用 file_id</span>
              </div>
              <input
                v-else
                v-model="sendPhotoUrl"
                class="input mono text-xs"
                placeholder="https://example.com/banner.jpg（留空则发纯文本消息）"
              />
            </div>

            <div class="space-y-1.5">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <label class="block font-medium text-[var(--ink-secondary)]">
                  消息正文（支持 <code class="mono">{first_name}</code> / <code class="mono">{username}</code> 变量与 <code class="mono">{你好|哈喽}</code> Spintax 变体）
                </label>
                <span
                  v-if="sendTextUtf16Len > 0"
                  class="tabular-nums text-[11px]"
                  :class="
                    sendTextOverLimit
                      ? 'font-semibold text-rose-600 dark:text-rose-400'
                      : sendTextUtf16Len > sendTextUtf16Limit * 0.85
                        ? 'font-medium text-amber-600 dark:text-amber-400'
                        : 'text-[var(--muted)]'
                  "
                  :title="sendHasMediaAttachment ? '附带图片/文件时 Telegram 配文上限 1024 字符' : '纯文本消息 Telegram 上限 4096 字符'"
                >
                  {{ sendTextUtf16Len }} / {{ sendTextUtf16Limit }}
                  <span v-if="sendTextOverLimit">（超出{{ sendHasMediaAttachment ? '配文' : '消息' }}上限）</span>
                </span>
              </div>
              <MessageTemplateBar
                v-model="sendText"
                category="broadcast"
                :parse-mode="sendParseMode"
              />
              <textarea
                v-model="sendText"
                rows="5"
                class="textarea text-xs"
                placeholder="输入要推送的消息内容…"
              ></textarea>
            </div>

            <!-- 附加内联按钮 -->
            <div class="space-y-1.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
              <div class="flex items-center justify-between">
                <span class="font-medium text-[var(--ink-secondary)]">消息底部内联 CTA 按钮（可选）</span>
                <button
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[11px]"
                  @click="addButtonRowTo(sendButtons)"
                >
                  + 添加一行按钮
                </button>
              </div>
              <div
                v-for="(row, rowIdx) in sendButtons"
                :key="rowIdx"
                class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface)] p-2"
              >
                <div class="flex items-center justify-between text-[10.5px] text-[var(--muted)]">
                  <span>第 {{ rowIdx + 1 }} 行</span>
                  <div class="flex items-center gap-2">
                    <button type="button" class="text-[var(--accent)] hover:underline" @click="addButtonToRow(row)">
                      + 同行加按钮
                    </button>
                    <button type="button" class="text-rose-500 hover:underline" @click="sendButtons.splice(rowIdx, 1)">
                      删行
                    </button>
                  </div>
                </div>
                <div
                  v-for="(btn, bIdx) in row"
                  :key="bIdx"
                  class="grid grid-cols-1 gap-1.5 sm:grid-cols-12"
                >
                  <input v-model="btn.text" class="input !py-1 text-xs sm:col-span-3" placeholder="按钮标题" />
                  <select
                    :value="botBtnKind(btn)"
                    class="input !py-1 text-xs sm:col-span-3"
                    @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                  >
                    <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                      {{ opt.label }}
                    </option>
                  </select>
                  <input
                    :value="botBtnValue(btn)"
                    class="input mono !py-1 text-xs sm:col-span-5"
                    :placeholder="botBtnPlaceholder(btn)"
                    @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                  />
                  <button type="button" class="btn btn-ghost btn-xs text-rose-500 sm:col-span-1" @click="row.splice(bIdx, 1)">
                    <X class="h-3 w-3" />
                  </button>
                </div>
              </div>
            </div>

            <div class="flex flex-wrap items-center justify-between gap-3 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5">
              <div class="flex flex-wrap items-center gap-x-4 gap-y-2 text-[11.5px] text-[var(--ink-secondary)]">
                <label class="inline-flex cursor-pointer items-center gap-1.5">
                  <input v-model="sendDisablePreview" type="checkbox" class="rounded" />
                  <span>关闭链接预览</span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5">
                  <input v-model="sendSilent" type="checkbox" class="rounded" />
                  <span>静默推送</span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5">
                  <input v-model="sendProtectContent" type="checkbox" class="rounded" />
                  <span>禁止转发/保存</span>
                </label>
                <label
                  v-if="localPhotoFile || sendPhotoUrl.trim()"
                  class="inline-flex cursor-pointer items-center gap-1.5 text-amber-700 dark:text-amber-300"
                  title="为发送的图片添加 Telegram 原生剧透模糊遮罩（has_spoiler），用户点击后清晰查看"
                >
                  <input v-model="sendHasSpoiler" type="checkbox" class="rounded" />
                  <span>图片剧透遮罩</span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5">
                  <input v-model="sendPinAfter" type="checkbox" class="rounded" />
                  <span>群/频道发后自动置顶</span>
                </label>
                <div class="inline-flex items-center gap-1.5">
                  <span class="text-[var(--muted)]">发后自毁:</span>
                  <div class="w-40">
                    <AppSelect v-model="sendAutoDeleteMins" :options="BOT_AUTO_DELETE_OPTIONS" size="sm" />
                  </div>
                </div>
                <div
                  v-if="!localPhotoFile && !localDocFile"
                  class="inline-flex items-center gap-1.5"
                  title="仅文字或 URL 图文推送生效；Telegram 限制不可与内联按钮同时发送"
                >
                  <span class="text-[var(--muted)]">底部键盘:</span>
                  <div class="w-44">
                    <AppSelect v-model="sendKeyboardMode" :options="SEND_KEYBOARD_MODE_OPTIONS" size="sm" />
                  </div>
                </div>
                <div
                  v-if="!localPhotoFile && !localDocFile"
                  class="inline-flex items-center gap-1.5"
                  title="Telegram Bot API 7.4+ 私聊全屏动效（群组/频道目标自动忽略防止报错）"
                >
                  <span class="text-[var(--muted)]">私聊动效:</span>
                  <div class="w-32">
                    <AppSelect v-model="sendMessageEffectId" :options="BOT_MESSAGE_EFFECT_OPTIONS" size="sm" />
                  </div>
                </div>
              </div>
              <div class="flex flex-wrap items-center gap-2">
                <button
                  v-if="sendMode === 'broadcast'"
                  type="button"
                  class="btn btn-sm"
                  :class="singleSchedOpen ? 'border-[var(--accent)] text-[var(--accent)]' : ''"
                  @click="singleSchedOpen = !singleSchedOpen"
                >
                  <CalendarClock class="h-3.5 w-3.5" />
                  存为定时计划
                </button>
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  :disabled="busyAction === 'send' || busyAction === 'broadcast'"
                  @click="submitSendOrBroadcast"
                >
                  <Send class="h-3.5 w-3.5" />
                  {{
                    busyAction === 'send'
                      ? '发送中…'
                      : busyAction === 'broadcast'
                        ? '广播推送中…'
                        : sendMode === 'single'
                          ? '立即推送'
                          : '开始全量广播'
                  }}
                </button>
              </div>
            </div>
            <!-- 单 Bot 一键存为定时广播计划抽屉 -->
            <div
              v-if="sendMode === 'broadcast' && singleSchedOpen"
              class="space-y-2.5 rounded-[8px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/35 p-3.5 text-xs"
            >
              <div class="flex items-center justify-between">
                <span class="font-semibold text-[var(--ink)]">
                  将当前 @{{ selectedBot.username || selectedBot.name }} 广播配置存为无人值守定时计划
                </span>
                <button type="button" class="btn btn-ghost btn-xs" @click="singleSchedOpen = false">
                  <X class="h-3 w-3" />
                </button>
              </div>
              <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-4">
                <input
                  v-model="singleSchedName"
                  class="input !h-8 !bg-[var(--surface)] text-xs sm:col-span-2"
                  placeholder="计划名称（留空自动生成）"
                />
                <AppSelect
                  v-model="singleSchedKind"
                  :options="[
                    { value: 'daily', label: '每日定时循环' },
                    { value: 'once', label: '单次定时执行' },
                  ]"
                  size="sm"
                />
                <input
                  v-if="singleSchedKind === 'daily'"
                  v-model="singleSchedDailyTime"
                  type="time"
                  class="input mono !h-8 !bg-[var(--surface)] text-xs"
                />
                <input
                  v-else
                  v-model="singleSchedRunAt"
                  type="datetime-local"
                  class="input mono !h-8 !bg-[var(--surface)] text-xs"
                />
              </div>
              <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] text-[var(--muted)]">
                <span>自动继承当前的范围 / 深链渠道 / 标签分群 / 按钮 / 防转发 / 置顶 / 自毁参数</span>
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="singleSchedSaving"
                  @click="saveSingleBotBroadcastAsSchedule"
                >
                  {{ singleSchedSaving ? '保存中…' : '确认创建定时计划' }}
                </button>
              </div>
            </div>
            </template>

            <div
              v-if="broadcastResult"
              class="space-y-1.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-xs"
            >
              <div class="flex flex-wrap items-center justify-between gap-2 font-semibold text-[var(--ink)]">
                <div class="flex flex-wrap items-center gap-2">
                  <CheckCircle2 class="h-4 w-4 text-emerald-600" />
                  <span>
                    广播报告：总计 {{ broadcastResult.total }} · 成功 {{ broadcastResult.sent }} · 失败 {{ broadcastResult.failed }}
                    <template v-if="broadcastResult.blocked_newly > 0">
                      （自动标记拉黑 {{ broadcastResult.blocked_newly }}）
                    </template>
                  </span>
                </div>
                <button
                  v-if="broadcastResult.failed_chat_ids && broadcastResult.failed_chat_ids.length > 0"
                  type="button"
                  class="btn btn-xs !border-amber-500/40 !bg-amber-500/10 !text-amber-700 dark:!text-amber-300"
                  :disabled="Boolean(busyAction)"
                  title="仅针对非 403 拉黑的瞬时失败目标重新推送，绝不重复打扰已送达用户"
                  @click="retryFailedBroadcastTargets"
                >
                  <RefreshCw class="h-3 w-3" />
                  重试失败项 ({{ broadcastResult.failed_chat_ids.length }})
                </button>
              </div>
              <ul v-if="(broadcastResult.errors?.length || 0) > 0" class="list-disc space-y-0.5 pl-5 text-[11px] text-rose-600 dark:text-rose-400">
                <li v-for="(err, ei) in (broadcastResult.errors || [])" :key="ei">{{ err }}</li>
              </ul>
            </div>
          </div>

          <!-- Tab 5: 受众与群管（紧凑工具栏 + 按需登记抽屉 + 群治理收纳菜单） -->
          <div v-else-if="activeSubTab === 'subscribers'" class="flex flex-1 flex-col overflow-hidden text-xs">
            <div class="space-y-2.5 border-b border-[var(--line-subtle)] px-5 py-3">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-2">
                  <div class="relative w-52">
                    <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
                    <input
                      v-model="subscriberSearch"
                      class="input !py-1 !pl-8 text-xs"
                      placeholder="筛选名称 / @用户名 / Chat ID…"
                    />
                  </div>
                  <div class="segmented">
                    <button
                      type="button"
                      class="segmented-btn !py-0.5 !text-[11px]"
                      :class="subscriberFilter === 'all' ? 'segmented-btn-active' : ''"
                      @click="subscriberFilter = 'all'"
                    >
                      全部
                    </button>
                    <button
                      type="button"
                      class="segmented-btn !py-0.5 !text-[11px]"
                      :class="subscriberFilter === 'private' ? 'segmented-btn-active' : ''"
                      @click="subscriberFilter = 'private'"
                    >
                      私聊
                    </button>
                    <button
                      type="button"
                      class="segmented-btn !py-0.5 !text-[11px]"
                      :class="subscriberFilter === 'groups' ? 'segmented-btn-active' : ''"
                      @click="subscriberFilter = 'groups'"
                    >
                      群组/频道
                    </button>
                    <button
                      type="button"
                      class="segmented-btn !py-0.5 !text-[11px]"
                      :class="subscriberFilter === 'blocked' ? 'segmented-btn-active' : ''"
                      @click="subscriberFilter = 'blocked'"
                    >
                      已拉黑
                    </button>
                  </div>
                </div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <button
                    type="button"
                    class="btn btn-xs"
                    :class="showAddSubBar ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
                    @click="showAddSubBar = !showAddSubBar"
                  >
                    <UserPlus class="h-3 w-3" />
                    登记目标
                  </button>
                  <button
                    v-if="activeGroupSubsCount > 0"
                    type="button"
                    class="btn btn-xs"
                    :disabled="auditingBotGroups"
                    title="一键批量巡检当前 Bot 全部活跃关联群/频道（刷新群名、实时人数、6 项管理员权限位并自动标红已被移出群）"
                    @click="runAuditAllBotGroups"
                  >
                    <Shield class="h-3 w-3 text-emerald-600" />
                    {{ auditingBotGroups ? '体检中…' : `全群体检 (${activeGroupSubsCount})` }}
                  </button>
                  <div class="relative">
                    <button
                      type="button"
                      class="btn btn-xs"
                      @click.stop="showSubToolsMenu = !showSubToolsMenu"
                    >
                      <SlidersHorizontal class="h-3 w-3 text-[var(--muted)]" />
                      <span>更多工具</span>
                      <ChevronDown class="h-3 w-3 opacity-65" />
                    </button>
                    <div
                      v-if="showSubToolsMenu"
                      class="fixed inset-0 z-20"
                      @click="showSubToolsMenu = false"
                    ></div>
                    <div
                      v-if="showSubToolsMenu"
                      class="absolute right-0 z-30 mt-1 w-52 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
                    >
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                        @click="showSubToolsMenu = false; subImportOpen = !subImportOpen"
                      >
                        <Upload class="h-3.5 w-3.5 text-[var(--muted)]" />
                        <span>批量导入 / 迁移存量订阅者</span>
                      </button>
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                        :disabled="syncingCrm || subscribers.filter((s) => s.chat_type === 'private' && !s.blocked).length === 0"
                        @click="showSubToolsMenu = false; syncSubscribersToCrm()"
                      >
                        <Crosshair class="h-3.5 w-3.5 text-[var(--accent)]" />
                        <span>{{ syncingCrm ? '同步中…' : '同步活跃私聊至 CRM' }}</span>
                      </button>
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                        :disabled="filteredSubscribers.length === 0"
                        @click="showSubToolsMenu = false; exportSubscribersCsv()"
                      >
                        <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                        <span>导出当前列表 CSV</span>
                      </button>
                      <button
                        v-if="blockedSubscribersCount > 0"
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-500/10 disabled:opacity-45"
                        :disabled="pruningBlockedSubs"
                        @click="showSubToolsMenu = false; handlePruneBlockedSubscribers()"
                      >
                        <Trash2 class="h-3.5 w-3.5" />
                        <span>{{ pruningBlockedSubs ? '清理中…' : `清理失效目标 (${blockedSubscribersCount})` }}</span>
                      </button>
                      <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                      <button
                        type="button"
                        class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                        :disabled="loadingSubscribers"
                        @click="showSubToolsMenu = false; loadSubscribers(selectedBot.id)"
                      >
                        <RefreshCw class="h-3.5 w-3.5 text-[var(--muted)]" :class="{ 'animate-spin': loadingSubscribers }" />
                        <span>刷新受众列表</span>
                      </button>
                    </div>
                  </div>
                </div>
              </div>

              <!-- 按需展开的手动登记群组/频道/用户条 -->
              <div
                v-if="showAddSubBar"
                class="flex flex-wrap items-center gap-2 rounded-[8px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/35 p-2.5"
              >
                <input
                  v-model="addSubChatInput"
                  class="input mono min-w-[200px] flex-1 !bg-[var(--surface)] !py-1 text-xs"
                  placeholder="输入群组/频道/用户 Chat ID (-100...) 或 @公开频道名（通过 getChat 验证登记）"
                  @keydown.enter.prevent="submitAddSubscriber"
                />
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="addingSub"
                  @click="submitAddSubscriber"
                >
                  <UserPlus class="h-3 w-3" />
                  {{ addingSub ? '验证中…' : '验证并登记' }}
                </button>
                <button type="button" class="btn btn-ghost btn-xs" @click="showAddSubBar = false">
                  <X class="h-3 w-3" />
                </button>
              </div>
              <!-- 存量订阅者 CSV / TXT 批量迁移导入抽屉 -->
              <div
                v-if="subImportOpen"
                class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div class="font-semibold text-[var(--ink)]">批量导入 / 迁移存量订阅者（单批上限 2000 条）</div>
                    <div class="text-[11px] text-[var(--muted)]">
                      兼容纯数字 Chat ID、简易多列 <code class="mono">chat_id,名称,@用户名,标签1|标签2,备注</code> 以及本系统导出的完整 CSV（智能合并，不覆盖已有备注与标签）
                    </div>
                  </div>
                  <div class="flex items-center gap-1.5">
                    <input
                      ref="subImportFileInput"
                      type="file"
                      accept=".csv,.txt,text/csv,text/plain"
                      class="hidden"
                      @change="onSelectSubImportFile"
                    />
                    <button type="button" class="btn btn-xs" @click="subImportFileInput?.click()">
                      <FileUp class="h-3 w-3" />
                      选择 CSV / TXT
                    </button>
                    <button type="button" class="btn btn-ghost btn-xs" @click="subImportOpen = false">
                      <X class="h-3 w-3" />
                    </button>
                  </div>
                </div>
                <textarea
                  v-model="subImportLines"
                  rows="4"
                  class="textarea mono !bg-[var(--surface)] text-[11.5px]"
                  placeholder="123456789&#10;987654321, Alice, @alice_vip, VIP老客|已购, 老平台迁移&#10;-1001987654321, 官方公告群"
                ></textarea>
                <div class="flex flex-wrap items-center gap-2">
                  <input
                    v-model="subImportTagsText"
                    class="input !h-8 w-48 !bg-[var(--surface)] text-xs"
                    placeholder="默认追加标签（如：老客迁移）"
                  />
                  <input
                    v-model="subImportCampaign"
                    maxlength="64"
                    class="input mono !h-8 w-44 !bg-[var(--surface)] text-xs"
                    placeholder="默认渠道来源（可选）"
                  />
                  <button
                    type="button"
                    class="btn btn-primary btn-xs ml-auto"
                    :disabled="subImportBusy || !subImportLines.trim()"
                    @click="submitImportSubscribers"
                  >
                    {{ subImportBusy ? '导入中…' : '开始批量导入' }}
                  </button>
                </div>
                <div
                  v-if="subImportReport"
                  class="rounded border border-emerald-300/70 bg-emerald-50/70 px-2.5 py-1.5 text-[11px] text-emerald-900 dark:border-emerald-500/30 dark:bg-emerald-500/10 dark:text-emerald-200"
                >
                  导入完成：有效 {{ subImportReport.imported }} 条（新增 {{ subImportReport.added }} · 合并 {{ subImportReport.updated }} · 跳过 {{ subImportReport.skipped }}）
                  <ul v-if="(subImportReport.errors?.length || 0) > 0" class="mt-1 list-disc pl-4 text-rose-600 dark:text-rose-400">
                    <li v-for="(err, idx) in (subImportReport.errors || [])" :key="idx">{{ err }}</li>
                  </ul>
                </div>
              </div>
              <!-- Deep-Link 渠道归因转化与留存排行条 -->
              <div
                v-if="campaigns.length > 0"
                class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5"
              >
                <span class="text-[11px] font-medium text-[var(--ink-secondary)]">
                  深链渠道归因 ({{ campaigns.length }})：
                </span>
                <button
                  type="button"
                  class="rounded-full px-2 py-0.5 text-[11px] transition"
                  :class="
                    !campaignFilter
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="campaignFilter = ''"
                >
                  全部渠道
                </button>
                <button
                  v-for="c in campaigns.slice(0, 12)"
                  :key="c.campaign"
                  type="button"
                  class="rounded-full px-2 py-0.5 text-[11px] tabular-nums transition"
                  :class="
                    campaignFilter === c.campaign
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:text-[var(--ink)]'
                  "
                  :title="`总激活 ${c.total} 人 · 未拉黑留存 ${c.active} 人 (${c.retention_pct}%) · 最近活跃 ${c.last_seen_at}`"
                  @click="campaignFilter = campaignFilter === c.campaign ? '' : c.campaign"
                >
                  #{{ c.campaign }} · {{ c.total }}人 ({{ c.retention_pct }}%)
                </button>
                <button
                  v-if="campaignFilter"
                  type="button"
                  class="btn btn-primary btn-xs ml-auto !py-0.5 !text-[11px]"
                  @click="jumpToTargetedBroadcast({ campaign: campaignFilter })"
                >
                  <Megaphone class="h-3 w-3" />
                  向 #{{ campaignFilter }} 渠道群发
                </button>
              </div>
              <!-- 订阅者业务标签分群筛选条（自动回复打标 / Stars 付费标签 / 手动批标） -->
              <div
                v-if="subscriberAllTags.length > 0"
                class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5"
              >
                <span class="text-[11px] font-medium text-[var(--ink-secondary)]">
                  订阅者分群标签 ({{ subscriberAllTags.length }})：
                </span>
                <button
                  type="button"
                  class="rounded-full px-2 py-0.5 text-[11px] transition"
                  :class="
                    !subTagFilter
                      ? 'bg-emerald-600 text-white'
                      : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="subTagFilter = ''"
                >
                  全部标签
                </button>
                <button
                  v-for="item in subscriberAllTags.slice(0, 14)"
                  :key="item.tag"
                  type="button"
                  class="rounded-full px-2 py-0.5 text-[11px] tabular-nums transition"
                  :class="
                    subTagFilter.toLowerCase() === item.tag.toLowerCase()
                      ? 'bg-emerald-600 text-white'
                      : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:text-[var(--ink)]'
                  "
                  @click="subTagFilter = subTagFilter.toLowerCase() === item.tag.toLowerCase() ? '' : item.tag"
                >
                  #{{ item.tag }} · {{ item.active }}/{{ item.total }}
                </button>
                <button
                  v-if="subTagFilter"
                  type="button"
                  class="btn btn-primary btn-xs ml-auto !py-0.5 !text-[11px]"
                  @click="jumpToTargetedBroadcast({ tag: subTagFilter })"
                >
                  <Megaphone class="h-3 w-3" />
                  向 #{{ subTagFilter }} 分群广播
                </button>
              </div>
              <div
                v-if="selectedSubChatIds.size > 0"
                class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/50 px-3 py-1.5"
              >
                <span class="text-[11.5px] font-medium text-[var(--ink)]">
                  已勾选 <strong>{{ selectedSubChatIds.size }}</strong> 个活跃目标
                </span>
                <div class="flex flex-wrap items-center gap-1.5">
                  <input
                    v-model="batchSubTagInput"
                    class="input !h-7 w-40 !bg-[var(--surface)] !py-0.5 text-[11px]"
                    placeholder="批量标签（逗号分隔）"
                  />
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="batchSubTagBusy"
                    @click="runBatchSubTags('add')"
                  >
                    + 批量打标
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs text-rose-600"
                    :disabled="batchSubTagBusy"
                    @click="runBatchSubTags('remove')"
                  >
                    - 移标
                  </button>
                  <button
                    type="button"
                    class="btn btn-primary btn-xs"
                    @click="jumpToTargetedBroadcast({ chatIds: Array.from(selectedSubChatIds) })"
                  >
                    <Send class="h-3 w-3" />
                    向已选目标定向群发
                  </button>
                  <button type="button" class="btn btn-xs" @click="selectedSubChatIds = new Set()">
                    取消选择
                  </button>
                </div>
              </div>
            </div>

            <div class="table-wrap max-h-[55vh] flex-1 overflow-y-auto px-2 py-2">
              <div v-if="loadingSubscribers" class="py-10 text-center text-[var(--muted)]">
                正在读取订阅者与目标列表…
              </div>
              <table v-else class="data-table">
                <thead>
                  <tr>
                    <th class="w-8">
                      <input
                        type="checkbox"
                        class="rounded"
                        :checked="
                          filteredSubscribers.filter((s) => !s.blocked).length > 0 &&
                          filteredSubscribers
                            .filter((s) => !s.blocked)
                            .every((s) => selectedSubChatIds.has(s.chat_id))
                        "
                        @change="toggleSelectAllFilteredSubs"
                      />
                    </th>
                    <th>目标名称 / 用户名</th>
                    <th>类型</th>
                    <th>Chat ID</th>
                    <th>最近互动</th>
                    <th class="text-right">操作</th>
                  </tr>
                </thead>
                <tbody>
                  <tr v-if="filteredSubscribers.length === 0">
                    <td colspan="6" class="py-10 text-center text-[var(--muted)]">
                      暂无收录记录：开启「7×24 长轮询」后任何与 Bot 交互的用户/群组会自动收录，也可在上方手动登记群组或频道
                    </td>
                  </tr>
                  <tr v-for="s in filteredSubscribers" :key="s.chat_id">
                    <td>
                      <input
                        type="checkbox"
                        class="rounded"
                        :disabled="s.blocked"
                        :checked="selectedSubChatIds.has(s.chat_id)"
                        @change="toggleSubSelection(s.chat_id)"
                      />
                    </td>
                    <td>
                      <div class="flex flex-wrap items-center gap-1.5 font-medium text-[var(--ink)]">
                        <span>{{ s.title }}</span>
                        <span
                          v-if="typeof subMemberCounts[s.chat_id] === 'number'"
                          class="badge badge-blue !py-0 !text-[10px] tabular-nums"
                        >
                          {{ subMemberCounts[s.chat_id] }} 人
                        </span>
                        <span
                          v-if="subChatRights[s.chat_id]"
                          class="badge !py-0 !text-[10px]"
                          :class="subChatRights[s.chat_id].is_admin ? 'badge-green' : 'badge-amber'"
                          :title="`身份: ${subChatRights[s.chat_id].status} | 删帖:${subChatRights[s.chat_id].can_delete_messages ? '✓' : '✗'} 禁言:${subChatRights[s.chat_id].can_restrict_members ? '✓' : '✗'} 置顶:${subChatRights[s.chat_id].can_pin_messages ? '✓' : '✗'} 邀链:${subChatRights[s.chat_id].can_invite_users ? '✓' : '✗'} 发帖:${subChatRights[s.chat_id].can_post_messages ? '✓' : '✗'}`"
                        >
                          {{
                            subChatRights[s.chat_id].is_admin
                              ? `管理 · 删${subChatRights[s.chat_id].can_delete_messages ? '✓' : '✗'} 禁${subChatRights[s.chat_id].can_restrict_members ? '✓' : '✗'} 顶${subChatRights[s.chat_id].can_pin_messages ? '✓' : '✗'} 邀${subChatRights[s.chat_id].can_invite_users ? '✓' : '✗'}`
                              : `非管理(${subChatRights[s.chat_id].status})`
                          }}
                        </span>
                        <span
                          v-if="s.start_param"
                          class="badge badge-blue !py-0 !text-[10px]"
                          title="Deep-Link 首次激活渠道参数"
                        >
                          渠道:{{ s.start_param }}
                        </span>
                        <span
                          v-for="tag in (s.tags || [])"
                          :key="tag"
                          class="badge badge-green !py-0 !text-[10px]"
                        >
                          #{{ tag }}
                        </span>
                        <span v-if="s.blocked" class="badge badge-red !py-0 !text-[10px]">已拉黑/移出</span>
                      </div>
                      <div v-if="s.username" class="mono text-[11px] text-[var(--accent)]">@{{ s.username }}</div>
                      <div v-if="s.note" class="max-w-xs truncate text-[11px] text-amber-700 dark:text-amber-300">
                        备注：{{ s.note }}
                      </div>
                      <div v-if="s.last_text" class="max-w-xs truncate text-[11px] text-[var(--muted)]">
                        “{{ s.last_text }}”
                      </div>
                      <div
                        v-if="expandedAdminsChatId === s.chat_id && subChatAdmins[s.chat_id]"
                        class="mt-1.5 space-y-1.5 rounded border border-sky-500/35 bg-sky-500/5 p-2 text-[11px]"
                      >
                        <div class="flex items-center justify-between gap-2">
                          <span class="font-medium text-sky-700 dark:text-sky-300">
                            🛡️ 群/频道管理员安全花名册（{{ subChatAdmins[s.chat_id].length }} 人 ·
                            真人 {{ subChatAdmins[s.chat_id].filter((a) => !a.is_bot).length }} /
                            Bot {{ subChatAdmins[s.chat_id].filter((a) => a.is_bot).length }}）
                          </span>
                          <button
                            type="button"
                            class="btn btn-ghost btn-xs !px-1 !py-0"
                            @click="expandedAdminsChatId = null"
                          >
                            收起
                          </button>
                        </div>
                        <div class="max-h-44 space-y-1 overflow-y-auto pr-0.5">
                          <div
                            v-for="adm in subChatAdmins[s.chat_id]"
                            :key="adm.user_id"
                            class="flex flex-wrap items-center justify-between gap-1.5 rounded border border-[var(--line-subtle)] bg-[var(--surface)] px-2 py-1"
                          >
                            <div class="flex flex-wrap items-center gap-1.5">
                              <span
                                class="badge !py-0 !text-[10px]"
                                :class="
                                  adm.status === 'creator'
                                    ? 'badge-amber'
                                    : adm.is_bot
                                      ? 'badge-blue'
                                      : 'badge-green'
                                "
                              >
                                {{ adm.status === 'creator' ? '👑 群主' : adm.is_bot ? '🤖 Bot' : '管理' }}
                              </span>
                              <span class="font-medium text-[var(--ink)]">{{ adm.name }}</span>
                              <span
                                v-if="adm.custom_title"
                                class="rounded bg-[var(--surface-alt)] px-1 py-0 text-[10px] text-[var(--ink-secondary)]"
                              >
                                {{ adm.custom_title }}
                              </span>
                              <span v-if="adm.is_anonymous" class="badge badge-gray !py-0 !text-[10px]">匿名</span>
                              <button
                                type="button"
                                class="mono text-[10.5px] text-[var(--muted)] hover:text-[var(--accent)] hover:underline"
                                title="点击复制用户名或 User ID"
                                @click="copyText(adm.username ? `@${adm.username}` : String(adm.user_id), '管理员标识')"
                              >
                                {{ adm.username ? `@${adm.username}` : `#${adm.user_id}` }}
                              </button>
                            </div>
                            <div class="flex flex-wrap items-center gap-1 text-[10px]">
                              <span
                                v-if="adm.can_promote_members"
                                class="rounded bg-amber-500/15 px-1 text-amber-700 dark:text-amber-300"
                                title="高危权限：可提拔/撤销其他管理员"
                              >
                                提拔管理
                              </span>
                              <span v-if="adm.can_change_info" class="rounded bg-[var(--surface-alt)] px-1 text-[var(--muted)]">改资料</span>
                              <span v-if="adm.can_post_messages" class="rounded bg-[var(--surface-alt)] px-1 text-[var(--muted)]">发帖</span>
                              <span v-if="adm.can_restrict_members" class="rounded bg-[var(--surface-alt)] px-1 text-[var(--muted)]">踢/禁</span>
                              <span v-if="adm.can_delete_messages" class="rounded bg-[var(--surface-alt)] px-1 text-[var(--muted)]">删帖</span>
                            </div>
                          </div>
                        </div>
                      </div>
                      <div
                        v-if="editingGroupChatId === s.chat_id && s.chat_type !== 'private'"
                        class="mt-1.5 space-y-1.5 rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2"
                      >
                        <div class="flex items-center gap-1.5">
                          <input
                            v-model="editGroupTitleText"
                            maxlength="128"
                            class="input !h-7 flex-1 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="新群组/频道名称 (1-128字)"
                          />
                          <button
                            type="button"
                            class="btn btn-primary btn-xs shrink-0"
                            :disabled="savingGroupGov"
                            @click="submitGroupGov(s, 'set_title')"
                          >
                            改群名
                          </button>
                        </div>
                        <div class="flex items-center gap-1.5">
                          <input
                            v-model="editGroupDescText"
                            maxlength="255"
                            class="input !h-7 flex-1 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="新群组/频道简介 (0-255字，留空可清空简介)"
                          />
                          <button
                            type="button"
                            class="btn btn-xs shrink-0"
                            :disabled="savingGroupGov"
                            @click="submitGroupGov(s, 'set_description')"
                          >
                            改简介
                          </button>
                          <button
                            type="button"
                            class="btn btn-ghost btn-xs shrink-0"
                            @click="editingGroupChatId = null"
                          >
                            收起
                          </button>
                        </div>
                        <div class="flex flex-wrap items-center justify-between gap-1.5 border-t border-[var(--line-subtle)] pt-1.5">
                          <label class="btn btn-xs cursor-pointer">
                            <ImagePlus class="h-3 w-3" />
                            <span>{{ savingGroupGov ? '上传中…' : '上传更换群/频道头像 (自动正方形裁切)' }}</span>
                            <input
                              type="file"
                              accept="image/jpeg,image/png,image/webp"
                              class="hidden"
                              :disabled="savingGroupGov"
                              @change="(e) => onUploadGroupPhoto(s, e)"
                            />
                          </label>
                          <button
                            type="button"
                            class="btn btn-xs text-rose-600"
                            :disabled="savingGroupGov"
                            @click="submitGroupGov(s, 'delete_photo')"
                          >
                            清除头像
                          </button>
                        </div>
                        <div
                          v-if="s.chat_type !== 'channel'"
                          class="flex flex-wrap items-center justify-between gap-1.5 border-t border-[var(--line-subtle)] pt-1.5"
                        >
                          <span class="text-[10.5px] font-medium text-[var(--muted)]">
                            全群发言应急权限 (setChatPermissions):
                          </span>
                          <div class="flex flex-wrap items-center gap-1">
                            <button
                              type="button"
                              class="btn btn-xs !px-1.5 text-rose-600"
                              :disabled="savingGroupGov"
                              @click="applyBotGroupPermissionsPreset(s, 'mute_all')"
                            >
                              🔒 全群禁言
                            </button>
                            <button
                              type="button"
                              class="btn btn-xs !px-1.5 text-amber-700 dark:text-amber-300"
                              :disabled="savingGroupGov"
                              @click="applyBotGroupPermissionsPreset(s, 'text_only')"
                            >
                              💬 仅限纯文字
                            </button>
                            <button
                              type="button"
                              class="btn btn-xs !px-1.5 text-emerald-700 dark:text-emerald-300"
                              :disabled="savingGroupGov"
                              @click="applyBotGroupPermissionsPreset(s, 'allow_all')"
                            >
                              🔓 恢复自由发言
                            </button>
                          </div>
                        </div>
                      </div>
                      <div
                        v-if="subInviteChatId === s.chat_id"
                        class="mt-1.5 space-y-1.5 rounded border border-amber-500/40 bg-amber-500/5 p-2"
                      >
                        <div class="text-[10.5px] font-medium text-amber-700 dark:text-amber-300">
                          ⭐ Telegram Stars 包月付费订阅频道链接（每 30 天自动扣费续期，到期未续自动移出频道）
                        </div>
                        <div class="flex flex-wrap items-center gap-1.5">
                          <input
                            v-model.number="subInvitePrice"
                            type="number"
                            min="1"
                            max="10000"
                            class="input tabular-nums !h-7 w-28 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="价格 (1-10000)"
                          />
                          <span class="text-[10.5px] text-[var(--muted)]">⭐ / 30天</span>
                          <input
                            v-model="subInviteName"
                            maxlength="32"
                            class="input !h-7 min-w-[110px] flex-1 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="链接备注名（如 VIP月卡，≤32字）"
                          />
                          <button
                            type="button"
                            class="btn btn-primary btn-xs shrink-0"
                            :disabled="subInviteBusy"
                            @click="submitCreateSubscriptionInvite(s)"
                          >
                            {{ subInviteBusy ? '生成中…' : '生成并复制' }}
                          </button>
                          <button
                            type="button"
                            class="btn btn-ghost btn-xs shrink-0"
                            @click="subInviteChatId = null"
                          >
                            收起
                          </button>
                        </div>
                        <div
                          v-if="subInviteLinks[s.chat_id]"
                          class="flex items-center justify-between gap-2 rounded bg-[var(--surface)] px-2 py-1 text-[11px]"
                        >
                          <span class="mono truncate text-emerald-700 dark:text-emerald-300">
                            {{ subInviteLinks[s.chat_id].link }}（{{ subInviteLinks[s.chat_id].price }} ⭐/月）
                          </span>
                          <div class="flex shrink-0 items-center gap-1">
                            <button
                              type="button"
                              class="btn btn-xs"
                              @click="openLinkQrModal(`频道包月订阅二维码 (${subInviteLinks[s.chat_id].price} ⭐/月)`, subInviteLinks[s.chat_id].link)"
                            >
                              <QrCode class="h-3 w-3" />
                              二维码
                            </button>
                            <button
                              type="button"
                              class="btn btn-xs"
                              @click="copyText(subInviteLinks[s.chat_id].link, 'Stars 付费订阅链接')"
                            >
                              复制
                            </button>
                          </div>
                        </div>
                      </div>
                      <div
                        v-if="forumTopicChatId === s.chat_id"
                        class="mt-1.5 space-y-2 rounded border border-indigo-500/40 bg-indigo-500/5 p-2"
                      >
                        <div class="flex items-center justify-between gap-2 text-[10.5px] font-medium text-indigo-700 dark:text-indigo-300">
                          <span>🧵 论坛超级群子话题管理（createForumTopic / close / reopen / delete）</span>
                          <button type="button" class="btn btn-ghost btn-xs" @click="forumTopicChatId = null">收起</button>
                        </div>
                        <div class="flex flex-wrap items-center gap-1.5">
                          <input
                            v-model="forumTopicName"
                            maxlength="128"
                            class="input !h-7 min-w-[140px] flex-1 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="新子话题名称（如：📢 官方公告）"
                          />
                          <div class="flex items-center gap-1" title="选择 Telegram 官方话题图标颜色">
                            <button
                              v-for="c in FORUM_TOPIC_COLORS"
                              :key="c.value"
                              type="button"
                              class="h-4 w-4 cursor-pointer rounded-full border-2 transition-transform"
                              :style="{ backgroundColor: c.hex }"
                              :class="forumTopicColor === c.value ? 'scale-110 border-[var(--ink)]' : 'border-transparent'"
                              :title="c.label"
                              @click="forumTopicColor = c.value"
                            ></button>
                          </div>
                          <button
                            type="button"
                            class="btn btn-primary btn-xs shrink-0"
                            :disabled="forumTopicBusy"
                            @click="submitCreateForumTopic(s)"
                          >
                            {{ forumTopicBusy ? '处理中…' : '新建话题' }}
                          </button>
                        </div>
                        <div
                          v-if="createdForumTopics[s.chat_id]"
                          class="flex flex-wrap items-center justify-between gap-1.5 rounded bg-[var(--surface)] px-2 py-1 text-[11px]"
                        >
                          <span class="mono text-emerald-700 dark:text-emerald-300">
                            ✅ {{ createdForumTopics[s.chat_id].name }} → {{ createdForumTopics[s.chat_id].target }}
                          </span>
                          <div class="flex items-center gap-1">
                            <button
                              type="button"
                              class="btn btn-xs"
                              @click="copyText(createdForumTopics[s.chat_id].target, '话题目标标识')"
                            >
                              复制目标
                            </button>
                            <button
                              type="button"
                              class="btn btn-primary btn-xs"
                              @click="jumpToSendForumTarget(createdForumTopics[s.chat_id].target)"
                            >
                              直达推送
                            </button>
                          </div>
                        </div>
                        <div class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-1.5">
                          <input
                            v-model="forumTopicManageId"
                            type="number"
                            min="1"
                            class="input tabular-nums !h-7 w-28 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="话题 ID"
                          />
                          <button
                            type="button"
                            class="btn btn-xs"
                            :disabled="forumTopicBusy"
                            @click="submitManageForumTopic(s, 'close_forum_topic')"
                          >
                            关闭发言
                          </button>
                          <button
                            type="button"
                            class="btn btn-xs"
                            :disabled="forumTopicBusy"
                            @click="submitManageForumTopic(s, 'reopen_forum_topic')"
                          >
                            重开话题
                          </button>
                          <button
                            type="button"
                            class="btn btn-xs text-rose-600"
                            :disabled="forumTopicBusy"
                            @click="submitManageForumTopic(s, 'delete_forum_topic')"
                          >
                            删除话题
                          </button>
                        </div>
                      </div>
                      <div
                        v-if="revokeInviteChatId === s.chat_id"
                        class="mt-1.5 space-y-1.5 rounded border border-rose-500/40 bg-rose-500/5 p-2"
                      >
                        <div class="text-[10.5px] font-medium text-rose-700 dark:text-rose-300">
                          🚨 作废泄露/旧邀请链接（revokeChatInviteLink，作废后原链接立即失效）
                        </div>
                        <div class="flex flex-wrap items-center gap-1.5">
                          <input
                            v-model="revokeInviteUrl"
                            class="input mono !h-7 min-w-[200px] flex-1 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="粘贴要作废的链接，如 https://t.me/+abcdef..."
                          />
                          <button
                            type="button"
                            class="btn btn-xs shrink-0 border-rose-500/50 text-rose-600"
                            :disabled="revokeInviteBusy"
                            @click="submitRevokeInviteLink(s)"
                          >
                            {{ revokeInviteBusy ? '作废中…' : '立即作废' }}
                          </button>
                          <button
                            type="button"
                            class="btn btn-ghost btn-xs shrink-0"
                            @click="revokeInviteChatId = null"
                          >
                            取消
                          </button>
                        </div>
                      </div>
                      <div
                        v-if="editingSubChatId === s.chat_id"
                        class="mt-1.5 space-y-1.5 rounded border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2"
                      >
                        <input
                          v-model="editSubTagsText"
                          class="input !h-7 !bg-[var(--surface)] !py-0.5 text-[11px]"
                          placeholder="分群标签（逗号分隔，如 VIP询盘, Stars付费）"
                        />
                        <div class="flex items-center gap-1.5">
                          <input
                            v-model="editSubNoteText"
                            maxlength="300"
                            class="input !h-7 flex-1 !bg-[var(--surface)] !py-0.5 text-[11px]"
                            placeholder="客户备注（可选，最多 300 字）"
                            @keydown.enter.prevent="saveSubMeta(s)"
                          />
                          <button
                            type="button"
                            class="btn btn-primary btn-xs shrink-0"
                            :disabled="savingSubMeta"
                            @click="saveSubMeta(s)"
                          >
                            保存
                          </button>
                          <button
                            type="button"
                            class="btn btn-ghost btn-xs shrink-0"
                            @click="editingSubChatId = null"
                          >
                            取消
                          </button>
                        </div>
                      </div>
                    </td>
                    <td>
                      <span
                        class="badge"
                        :class="s.chat_type === 'private' ? 'badge-gray' : 'badge-blue'"
                      >
                        {{
                          s.chat_type === 'private'
                            ? '私聊'
                            : s.chat_type === 'channel'
                              ? '频道'
                              : '群组'
                        }}
                      </span>
                    </td>
                    <td>
                      <button
                        type="button"
                        class="mono text-[11.5px] text-[var(--ink-secondary)] hover:text-[var(--accent)] hover:underline"
                        title="点击复制 Chat ID"
                        @click="copyText(String(s.chat_id), 'Chat ID')"
                      >
                        {{ s.chat_id }}
                      </button>
                    </td>
                    <td class="tabular-nums text-[11px] text-[var(--muted)]">{{ s.last_seen_at }}</td>
                    <td class="text-right">
                      <div class="inline-flex items-center justify-end gap-1 whitespace-nowrap">
                        <button
                          type="button"
                          class="btn btn-xs"
                          :disabled="s.blocked"
                          @click="jumpToSendSubscriber(s)"
                        >
                          发消息
                        </button>
                        <button
                          type="button"
                          class="btn btn-xs"
                          title="编辑该目标的分群标签与客户备注"
                          @click="openSubMetaEditor(s)"
                        >
                          标签
                        </button>

                        <!-- 群组/频道统一收纳治理菜单（取代原先 13 个并排微按钮，彻底消除操作列拥挤） -->
                        <div v-if="s.chat_type !== 'private' && !s.blocked" class="relative">
                          <button
                            type="button"
                            class="btn btn-xs"
                            :class="openSubGovMenuChatId === s.chat_id ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
                            :disabled="Boolean(chatActionBusyKey)"
                            @click.stop="toggleSubGovMenu(s.chat_id, $event)"
                          >
                            <Shield class="h-3 w-3 text-emerald-600" />
                            <span>群治理</span>
                            <ChevronDown class="h-3 w-3 opacity-65" />
                          </button>
                          <div
                            v-if="openSubGovMenuChatId === s.chat_id"
                            class="fixed inset-0 z-30"
                            @click="openSubGovMenuChatId = null"
                          ></div>
                          <div
                            v-if="openSubGovMenuChatId === s.chat_id"
                            class="fixed z-40 w-52 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-left text-xs shadow-xl"
                            :style="{
                              top: `${subGovMenuPos.top}px`,
                              right: `${subGovMenuPos.right}px`,
                              transform: subGovMenuPos.openUp ? 'translateY(-100%)' : 'none',
                            }"
                          >
                            <div class="px-2 py-0.5 text-[10px] font-medium text-[var(--muted)]">体检与安全审计</div>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; runBotChatAction(s, 'member_count')"
                            >
                              <Users class="h-3.5 w-3.5 text-[var(--muted)]" />
                              <span>查询实时人数</span>
                            </button>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; runBotChatAction(s, 'check_rights')"
                            >
                              <Shield class="h-3.5 w-3.5 text-emerald-600" />
                              <span>核验管理员权限位</span>
                            </button>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; runBotChatAction(s, 'list_admins')"
                            >
                              <Users class="h-3.5 w-3.5 text-sky-600" />
                              <span>查看管理员安全花名册</span>
                            </button>

                            <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                            <div class="px-2 py-0.5 text-[10px] font-medium text-[var(--muted)]">邀请链接与变现</div>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; runBotChatAction(s, 'create_invite')"
                            >
                              <Link2 class="h-3.5 w-3.5 text-[var(--accent)]" />
                              <span>生成官方邀请链接</span>
                            </button>
                            <button
                              v-if="s.chat_type === 'channel'"
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-amber-700 hover:bg-amber-50 dark:text-amber-300 dark:hover:bg-amber-500/10"
                              @click="openSubGovMenuChatId = null; toggleSubInviteEditor(s)"
                            >
                              <Sparkles class="h-3.5 w-3.5" />
                              <span>⭐ 生成 Stars 包月订阅链</span>
                            </button>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; toggleRevokeInviteEditor(s)"
                            >
                              <X class="h-3.5 w-3.5 text-rose-500" />
                              <span>作废泄露邀请链接</span>
                            </button>

                            <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                            <div class="px-2 py-0.5 text-[10px] font-medium text-[var(--muted)]">群组与话题治理</div>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; openGroupGovEditor(s)"
                            >
                              <Settings2 class="h-3.5 w-3.5 text-[var(--muted)]" />
                              <span>改群名 / 简介 / 头像 / 禁言</span>
                            </button>
                            <button
                              v-if="s.chat_type !== 'channel'"
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; toggleForumTopicEditor(s)"
                            >
                              <MessageSquare class="h-3.5 w-3.5 text-indigo-600" />
                              <span>论坛超级群子话题管理</span>
                            </button>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                              @click="openSubGovMenuChatId = null; runBotChatAction(s, 'unpin_all')"
                            >
                              <Trash2 class="h-3.5 w-3.5 text-[var(--muted)]" />
                              <span>清空全部历史置顶</span>
                            </button>

                            <div class="my-1 border-t border-[var(--line-subtle)]"></div>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-amber-700 hover:bg-amber-50 dark:text-amber-300 dark:hover:bg-amber-500/10"
                              @click="openSubGovMenuChatId = null; runBotChatAction(s, 'leave')"
                            >
                              <LogOut class="h-3.5 w-3.5" />
                              <span>让 Bot 退出该群/频道</span>
                            </button>
                            <button
                              type="button"
                              class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2 py-1.5 text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-500/10"
                              @click="openSubGovMenuChatId = null; removeSubscriber(s)"
                            >
                              <Trash2 class="h-3.5 w-3.5" />
                              <span>从列表删除记录</span>
                            </button>
                          </div>
                        </div>

                        <button
                          v-else
                          type="button"
                          class="btn btn-ghost btn-xs text-rose-600"
                          title="从列表删除记录"
                          @click="removeSubscriber(s)"
                        >
                          <Trash2 class="h-3 w-3" />
                        </button>
                      </div>
                    </td>
                  </tr>
                </tbody>
              </table>
            </div>
          </div>

          <!-- Tab 6: 实时收信 / 回调 / 自动回复消息流 + 内联快速回复 -->
          <div v-else-if="activeSubTab === 'chat_inbox'" class="flex flex-1 flex-col overflow-hidden">
            <BotChatInboxPanel
              :bot-id="selectedBot.id"
              :bot-name="selectedBot.name"
              :all-unread-trigger="chatInboxAllUnreadTrigger"
              :target-chat-id="chatInboxTargetChatId"
              :target-chat-trigger="chatInboxTargetChatTrigger"
              @unread-change="(n) => (botInboxUnreadTotal = n)"
              @navigate="(tab) => emit('navigate', tab)"
            />
          </div>

          <div v-else-if="activeSubTab === 'events'" class="flex flex-1 flex-col overflow-hidden text-xs">
            <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3">
              <div class="flex flex-wrap items-center gap-2.5">
                <div class="segmented">
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="eventDirectionFilter === 'all' ? 'segmented-btn-active' : ''"
                    @click="eventDirectionFilter = 'all'"
                  >
                    全部 ({{ botEvents.length }})
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="eventDirectionFilter === 'in' ? 'segmented-btn-active' : ''"
                    @click="eventDirectionFilter = 'in'"
                  >
                    用户来信
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="eventDirectionFilter === 'out' ? 'segmented-btn-active' : ''"
                    @click="eventDirectionFilter = 'out'"
                  >
                    Bot 发出
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="eventDirectionFilter === 'alerts' ? 'segmented-btn-active' : ''"
                    @click="eventDirectionFilter = 'alerts'"
                  >
                    风控 / 入群 / 成交
                  </button>
                  <button
                    type="button"
                    class="segmented-btn !py-0.5 !text-[11px]"
                    :class="eventDirectionFilter === 'business' ? 'segmented-btn-active' : ''"
                    @click="eventDirectionFilter = 'business'"
                  >
                    商业号
                  </button>
                </div>
                <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11px] text-[var(--ink-secondary)]">
                  <input v-model="autoRefreshEvents" type="checkbox" class="rounded" />
                  <span>每 5 秒自动刷新</span>
                </label>
              </div>
              <div class="flex items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="filteredBotEvents.length === 0"
                  title="导出当前筛选结果（防 Excel 公式注入 UTF-8 CSV）"
                  @click="exportBotEventsCsv"
                >
                  <Download class="h-3 w-3" />
                  导出 CSV
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="loadingEvents"
                  @click="loadBotEvents(selectedBot.id)"
                >
                  <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingEvents }" />
                  刷新
                </button>
                <button
                  type="button"
                  class="btn btn-xs text-rose-600"
                  :disabled="botEvents.length === 0"
                  @click="clearSelectedBotEvents"
                >
                  清空
                </button>
              </div>
            </div>

            <div
              v-if="pendingBotAutoDeletes.length > 0"
              class="border-b border-amber-200/70 bg-amber-50/70 px-5 py-2.5 dark:border-amber-500/20 dark:bg-amber-500/10"
            >
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-2 font-medium text-amber-800 dark:text-amber-300">
                  <CalendarClock class="h-3.5 w-3.5" />
                  <span>待定时自毁队列（{{ pendingBotAutoDeletes.length }} 条 · 重启不丢失）</span>
                </div>
                <button
                  type="button"
                  class="btn btn-xs text-rose-600"
                  @click="cancelPendingBotAutoDeleteItem()"
                >
                  全部取消自毁
                </button>
              </div>
              <div class="mt-2 flex flex-wrap gap-1.5">
                <span
                  v-for="item in pendingBotAutoDeletes.slice(0, 12)"
                  :key="`${item.chat_target}_${item.message_id}`"
                  class="inline-flex items-center gap-1.5 rounded border border-amber-300/70 bg-[var(--surface)] px-2 py-0.5 text-[11px] text-[var(--ink)] dark:border-amber-500/30"
                >
                  <span class="mono">{{ item.chat_target }}</span>
                  <span class="mono text-[var(--muted)]">#{{ item.message_id }}</span>
                  <span class="tabular-nums text-amber-700 dark:text-amber-300">
                    ({{ formatRemainingCountdown(item.remaining_secs) }})
                  </span>
                  <button
                    type="button"
                    class="text-rose-500 hover:text-rose-700"
                    title="取消此消息的自动撤回"
                    @click="cancelPendingBotAutoDeleteItem(item)"
                  >
                    <X class="h-3 w-3" />
                  </button>
                </span>
                <span
                  v-if="pendingBotAutoDeletes.length > 12"
                  class="self-center text-[11px] text-[var(--muted)]"
                >
                  …另有 {{ pendingBotAutoDeletes.length - 12 }} 条
                </span>
              </div>
            </div>

            <div class="max-h-[58vh] flex-1 space-y-2 overflow-y-auto p-4">
              <div v-if="filteredBotEvents.length === 0" class="py-12 text-center text-[var(--muted)]">
                {{
                  botEvents.length === 0
                    ? '暂无实时交互记录：开启「7×24 长轮询」或 Webhook 后，用户发消息、点按钮或触发 AI 回复会实时出现在这里'
                    : '当前筛选分类下暂无事件记录'
                }}
              </div>
              <div
                v-for="ev in filteredBotEvents"
                :key="ev.id"
                class="rounded-[8px] border border-[var(--line-subtle)] p-3"
                :class="ev.direction === 'out' ? 'bg-[var(--accent-soft)]/50' : 'bg-[var(--surface-alt)]'"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span
                      class="badge !py-0 !text-[10px]"
                      :class="
                        ev.kind === 'antispam'
                          ? 'badge-red'
                          : ev.direction === 'out'
                            ? 'badge-blue'
                            : 'badge-green'
                      "
                    >
                      {{ formatBotEventKindLabel(ev) }}
                    </span>
                    <span
                      v-if="ev.business_connection_id && ev.kind !== 'business'"
                      class="badge badge-amber !px-1.5 !py-0 !text-[10px]"
                      title="来自 Telegram Business 商业号托管会话，快捷回复将自动以商业号身份发出"
                    >
                      Business
                    </span>
                    <span class="font-semibold text-[var(--ink)]">{{ ev.sender_name || `Chat ${ev.chat_id}` }}</span>
                    <span v-if="ev.username" class="mono text-[11px] text-[var(--accent)]">@{{ ev.username }}</span>
                    <span v-if="ev.chat_id" class="mono text-[10.5px] text-[var(--muted)]">#{{ ev.chat_id }}</span>
                    <span v-if="(ev.thread_id || 0) > 0" class="badge badge-blue !py-0 !text-[10px]">
                      话题 #{{ ev.thread_id }}
                    </span>
                    <span v-if="ev.note" class="text-[11px] text-[var(--muted)]">· {{ ev.note }}</span>
                  </div>
                  <div class="flex items-center gap-1.5">
                    <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ ev.created_at }}</span>
                    <template v-if="ev.direction === 'out' && (ev.message_id || 0) > 0 && resolveEventChatTarget(ev)">
                      <button
                        type="button"
                        class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                        title="原地修改这条已发消息的正文或图片/附件/相册配文（editMessageText，媒体消息自动回退 editMessageCaption）"
                        :disabled="Boolean(eventMsgActionBusy)"
                        @click="
                          editEventMsgId = editEventMsgId === ev.id ? null : ev.id;
                          editEventText = ev.text
                        "
                      >
                        改文案
                      </button>
                      <button
                        type="button"
                        class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                        title="在群/频道中置顶这条已发消息（pinChatMessage）"
                        :disabled="Boolean(eventMsgActionBusy)"
                        @click="runEventMessageAction(ev, 'pin')"
                      >
                        置顶
                      </button>
                      <button
                        type="button"
                        class="btn btn-danger btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                        title="从目标聊天立即撤回删除这条消息（deleteMessage）"
                        :disabled="Boolean(eventMsgActionBusy)"
                        @click="runEventMessageAction(ev, 'delete')"
                      >
                        撤回
                      </button>
                    </template>
                    <template
                      v-if="
                        ev.direction === 'in' &&
                        (ev.chat_type === 'group' || ev.chat_type === 'supergroup') &&
                        (ev.sender_user_id || 0) > 0 &&
                        ev.chat_id
                      "
                    >
                      <button
                        type="button"
                        class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-amber-700 dark:text-amber-300"
                        title="在当前群聊中将该发送者禁言 24 小时（restrictChatMember）"
                        :disabled="Boolean(eventMsgActionBusy)"
                        @click="runEventMemberModeration(ev, 'mute_24h')"
                      >
                        禁言24h
                      </button>
                      <button
                        type="button"
                        class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-emerald-700 dark:text-emerald-300"
                        title="解除该成员在当前群聊中的禁言/验证受限状态，恢复正常发言权限"
                        :disabled="Boolean(eventMsgActionBusy)"
                        @click="runEventMemberModeration(ev, 'unmute_member')"
                      >
                        解禁
                      </button>
                      <button
                        type="button"
                        class="btn btn-danger btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                        title="在当前群聊中将该发送者封禁踢出（banChatMember）"
                        :disabled="Boolean(eventMsgActionBusy)"
                        @click="runEventMemberModeration(ev, 'ban_member')"
                      >
                        踢出封禁
                      </button>
                    </template>
                    <template
                      v-if="
                        ev.kind === 'join_request' &&
                        (ev.group_chat_id || 0) < 0 &&
                        (ev.sender_user_id || 0) > 0 &&
                        ev.note !== '已自动审批通过'
                      "
                    >
                      <span
                        v-if="handledJoinReqEvents[ev.id] === 'approved'"
                        class="badge badge-green !py-0 !text-[10px]"
                      >
                        已人工通过
                      </span>
                      <span
                        v-else-if="handledJoinReqEvents[ev.id] === 'declined'"
                        class="badge badge-red !py-0 !text-[10px]"
                      >
                        已拒绝
                      </span>
                      <template v-else-if="selectedBot">
                        <button
                          type="button"
                          class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-emerald-700 dark:text-emerald-300"
                          :disabled="joinReqActionBusyId === ev.id"
                          title="批准该用户的入群/入频道申请（approveChatJoinRequest）"
                          @click="runJoinRequestDecision(selectedBot.id, ev, 'approve_join_request')"
                        >
                          批准入群
                        </button>
                        <button
                          type="button"
                          class="btn btn-danger btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                          :disabled="joinReqActionBusyId === ev.id"
                          title="拒绝该用户的入群/入频道申请（declineChatJoinRequest）"
                          @click="runJoinRequestDecision(selectedBot.id, ev, 'decline_join_request')"
                        >
                          拒绝
                        </button>
                      </template>
                    </template>
                    <button
                      v-if="ev.direction === 'in' && ev.chat_type === 'private' && ev.chat_id > 0"
                      type="button"
                      class="btn btn-xs !py-0.5 !text-[10.5px]"
                      :disabled="quickCrmBusyEventId === ev.id"
                      title="将这位高意向私聊用户一键沉淀入统一 CRM 线索池（保留标签与来信记录）"
                      @click="syncSingleEventUserToCrm(ev)"
                    >
                      {{ quickCrmBusyEventId === ev.id ? '写入中…' : '入 CRM' }}
                    </button>
                    <button
                      v-if="ev.direction === 'in' && ev.chat_id"
                      type="button"
                      class="btn btn-xs !py-0.5 !text-[10.5px]"
                      title="直接为该来信用户追加分群标签（如 VIP询盘）"
                      @click="quickTagEventId = quickTagEventId === ev.id ? null : ev.id; quickTagInput = ''"
                    >
                      +打标
                    </button>
                    <button
                      v-if="ev.direction === 'in' && (ev.text || '').trim()"
                      type="button"
                      class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                      :disabled="translatingBotEventId === ev.id"
                      :title="botEventTranslations[ev.id] ? '收起译文' : '一键翻译该条客户来信为中文'"
                      @click="translateBotEventText(ev)"
                    >
                      <Languages class="h-3 w-3" />
                      {{ translatingBotEventId === ev.id ? '译…' : botEventTranslations[ev.id] ? '收起' : '译' }}
                    </button>
                    <button
                      v-if="ev.direction === 'in' && ev.chat_id"
                      type="button"
                      class="btn btn-xs !py-0.5 !text-[10.5px]"
                      @click="quickReplyEventId = quickReplyEventId === ev.id ? null : ev.id; quickReplyText = ''"
                    >
                      直接回复
                    </button>
                  </div>
                </div>
                <div class="mt-1.5 whitespace-pre-wrap break-words text-[12.5px] text-[var(--ink)]">
                  {{ ev.text }}
                </div>
                <div
                  v-if="botEventTranslations[ev.id]"
                  class="mt-1.5 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-1.5 text-[11.5px] text-[var(--ink-secondary)]"
                >
                  <span class="mr-1.5 text-[10px] font-medium text-[var(--accent)]">译文</span>
                  <span class="whitespace-pre-wrap break-words">{{ botEventTranslations[ev.id] }}</span>
                </div>
                <div
                  v-if="editEventMsgId === ev.id && ev.direction === 'out' && (ev.message_id || 0) > 0"
                  class="mt-2 flex items-center gap-2 border-t border-[var(--line-subtle)] pt-2"
                >
                  <input
                    v-model="editEventText"
                    class="input flex-1 !bg-[var(--surface)] !py-1 text-xs"
                    placeholder="输入修改后的新文案（HTML），按 Enter 原地更新…"
                    @keydown.enter.prevent="runEventMessageAction(ev, 'edit')"
                  />
                  <button
                    type="button"
                    class="btn btn-primary btn-xs shrink-0"
                    :disabled="Boolean(eventMsgActionBusy) || !editEventText.trim()"
                    @click="runEventMessageAction(ev, 'edit')"
                  >
                    保存修改
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs shrink-0"
                    @click="editEventMsgId = null"
                  >
                    取消
                  </button>
                </div>
                <div
                  v-if="quickTagEventId === ev.id && ev.direction === 'in' && ev.chat_id"
                  class="mt-2 flex items-center gap-2 border-t border-[var(--line-subtle)] pt-2"
                >
                  <input
                    v-model="quickTagInput"
                    class="input flex-1 !bg-[var(--surface)] !py-1 text-xs"
                    placeholder="输入分群标签（逗号分隔，如 VIP询盘, 待跟进），按回车即时打标…"
                    @keydown.enter.prevent="submitQuickTagFromEvent(ev)"
                  />
                  <button
                    type="button"
                    class="btn btn-primary btn-xs shrink-0"
                    :disabled="quickTagBusy || !quickTagInput.trim()"
                    @click="submitQuickTagFromEvent(ev)"
                  >
                    {{ quickTagBusy ? '打标中…' : '保存标签' }}
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs shrink-0"
                    @click="quickTagEventId = null"
                  >
                    取消
                  </button>
                </div>
                <div
                  v-if="quickReplyEventId === ev.id && ev.direction === 'in'"
                  class="mt-2 space-y-1.5 border-t border-[var(--line-subtle)] pt-2"
                >
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span
                      v-if="(ev.message_id || 0) > 0"
                      class="badge badge-gray !py-0 !text-[10px]"
                      title="发送时将通过 Bot API reply_parameters 自动引用此条原消息"
                    >
                      引用消息 #{{ ev.message_id }}
                    </span>
                    <span v-if="(ev.thread_id || 0) > 0" class="badge badge-blue !py-0 !text-[10px]">
                      自动回发至话题 #{{ ev.thread_id }}
                    </span>
                    <template v-if="store.templates.length > 0">
                      <span class="text-[10.5px] text-[var(--muted)]">快捷话术:</span>
                      <button
                        v-for="tpl in store.templates.slice(0, 6)"
                        :key="tpl.id"
                        type="button"
                        class="rounded border border-[var(--line-subtle)] bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:border-[var(--accent)] hover:text-[var(--accent)]"
                        @click="quickReplyText = tpl.content"
                      >
                        {{ tpl.name }}
                      </button>
                    </template>
                  </div>
                  <div class="flex items-center gap-2">
                    <input
                      v-model="quickReplyText"
                      class="input flex-1 !bg-[var(--surface)] !py-1 text-xs"
                      placeholder="输入回复内容并回车发送…"
                      @keydown.enter.prevent="submitQuickReplyFromEvent(ev)"
                    />
                    <button
                      type="button"
                      class="btn btn-primary btn-xs shrink-0"
                      :disabled="sendingQuickReply || !quickReplyText.trim()"
                      @click="submitQuickReplyFromEvent(ev)"
                    >
                      {{ sendingQuickReply ? '发送中…' : '发送回复' }}
                    </button>
                  </div>
                </div>
              </div>
            </div>
          </div>

          <!-- Tab 7: 单 Bot 运营数据分析与增长漏斗 -->
          <div v-else class="space-y-4 p-5 text-xs">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div>
                <div class="font-semibold text-[var(--ink)]">
                  @{{ selectedBot.username || selectedBot.name }} 运营增长漏斗与分群表现
                </div>
                <div class="text-[11px] text-[var(--muted)]">
                  统计近 14 天每日新增订阅趋势、留存与拉黑健康度、自动回复规则命中排行及分群标签/深链转化分布
                </div>
              </div>
              <div class="flex items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="!botAnalytics"
                  @click="exportSingleBotAnalyticsCsv"
                >
                  <Download class="h-3 w-3" />
                  导出报表 CSV
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="loadingBotAnalytics"
                  @click="loadBotAnalytics(selectedBot.id)"
                >
                  <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingBotAnalytics }" />
                  刷新分析
                </button>
              </div>
            </div>

            <div v-if="loadingBotAnalytics && !botAnalytics" class="py-12 text-center text-[var(--muted)]">
              正在汇总运营数据…
            </div>
            <template v-else-if="botAnalytics">
              <!-- 4 维核心 KPI -->
              <div class="grid grid-cols-2 gap-3 lg:grid-cols-4">
                <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                  <div class="text-[11px] text-[var(--muted)]">活跃留存率</div>
                  <div class="mt-1 flex items-baseline gap-1.5">
                    <span
                      class="text-lg font-bold tabular-nums"
                      :class="botAnalytics.retention_pct >= 80 ? 'text-emerald-600 dark:text-emerald-400' : botAnalytics.retention_pct >= 50 ? 'text-amber-600' : 'text-rose-600'"
                    >
                      {{ botAnalytics.retention_pct }}%
                    </span>
                    <span class="text-[11px] text-[var(--muted)] tabular-nums">
                      活跃 {{ botAnalytics.active_subscribers }} / 拉黑 {{ botAnalytics.blocked_subscribers }}
                    </span>
                  </div>
                </div>
                <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                  <div class="text-[11px] text-[var(--muted)]">活跃人群结构</div>
                  <div class="mt-1 text-sm font-semibold text-[var(--ink)] tabular-nums">
                    私聊 {{ botAnalytics.private_active }} · 群 {{ botAnalytics.group_active }} · 频道 {{ botAnalytics.channel_active }}
                  </div>
                  <div class="mt-0.5 text-[10.5px] text-[var(--muted)] tabular-nums">
                    已打标签分群 {{ botAnalytics.tagged_subscribers }} 人
                  </div>
                </div>
                <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                  <div class="text-[11px] text-[var(--muted)]">累计收发互动</div>
                  <div class="mt-1 text-sm font-semibold text-[var(--ink)] tabular-nums">
                    收 {{ botAnalytics.total_received }} / 发 {{ botAnalytics.total_sent }}
                  </div>
                  <div class="mt-0.5 text-[10.5px] text-[var(--muted)]">
                    含长轮询 + 自托管 Webhook
                  </div>
                </div>
                <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                  <div class="text-[11px] text-[var(--muted)]">规则自动应答命中</div>
                  <div class="mt-1 text-lg font-bold text-[var(--accent)] tabular-nums">
                    {{ botAnalytics.total_rule_hits }}
                  </div>
                  <div class="text-[10.5px] text-[var(--muted)]">
                    当前配置 {{ selectedBot.auto_replies?.length ?? 0 }} 条规则
                  </div>
                </div>
              </div>

              <!-- 近 14 天每日新增柱状图 -->
              <div class="rounded-[8px] border border-[var(--line-subtle)] p-4">
                <div class="mb-3 flex items-center justify-between">
                  <span class="font-semibold text-[var(--ink)]">近 14 天每日新增订阅者趋势</span>
                  <span class="text-[11px] text-[var(--muted)] tabular-nums">
                    14 天合计新增 {{ (botAnalytics.daily_growth_14d || []).reduce((a, b) => a + b.new_subscribers, 0) }} 个目标
                  </span>
                </div>
                <div class="grid h-36 grid-cols-14 items-end gap-1.5 pt-4">
                  <div
                    v-for="pt in botAnalytics.daily_growth_14d"
                    :key="pt.date"
                    class="group flex h-full flex-col items-center justify-end gap-1"
                    :title="`${pt.date}：新增 ${pt.new_subscribers}（私聊 ${pt.new_private} / 群组频道 ${pt.new_groups}）`"
                  >
                    <span class="text-[10px] tabular-nums text-[var(--muted)] opacity-0 transition group-hover:opacity-100">
                      {{ pt.new_subscribers }}
                    </span>
                    <div
                      class="w-full rounded-t bg-[var(--accent)]/85 transition group-hover:bg-[var(--accent)]"
                      :style="{ height: `${pt.new_subscribers > 0 ? Math.max(10, Math.round((pt.new_subscribers / maxAnalyticsDailyGrowth) * 100)) : 4}%`, opacity: pt.new_subscribers > 0 ? 1 : 0.2 }"
                    ></div>
                    <span class="mono text-[9.5px] text-[var(--muted)]">{{ pt.date.slice(5) }}</span>
                  </div>
                </div>
              </div>

              <!-- 规则命中榜 + 标签分布 + Deep-Link 渠道三栏联动 -->
              <div class="grid grid-cols-1 gap-4 lg:grid-cols-3">
                <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] p-3.5">
                  <div class="font-semibold text-[var(--ink)]">自动回复规则命中 TOP 榜</div>
                  <div v-if="botAnalytics.top_rules.length === 0" class="py-6 text-center text-[var(--muted)]">
                    暂无自动回复规则
                  </div>
                  <div v-else class="space-y-2">
                    <div v-for="r in botAnalytics.top_rules" :key="r.id" class="space-y-1">
                      <div class="flex items-center justify-between gap-2 text-[11px]">
                        <span class="truncate font-medium text-[var(--ink)]">
                          <code class="mono">{{ r.pattern || (r.match_type === 'fallback' ? '兜底规则' : r.match_type) }}</code>
                          <span v-if="r.auto_tag" class="ml-1 text-emerald-600 dark:text-emerald-400">#{{ r.auto_tag }}</span>
                        </span>
                        <span class="shrink-0 tabular-nums text-[var(--muted)]">{{ r.hit_count }} ({{ r.share_pct }}%)</span>
                      </div>
                      <div class="h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface-alt)]">
                        <div class="h-full rounded-full bg-[var(--accent)]" :style="{ width: `${Math.max(r.hit_count > 0 ? 4 : 0, r.share_pct)}%` }"></div>
                      </div>
                    </div>
                  </div>
                </div>

                <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] p-3.5">
                  <div class="font-semibold text-[var(--ink)]">分群标签占比（点击一键定向群发）</div>
                  <div v-if="botAnalytics.top_tags.length === 0" class="py-6 text-center text-[var(--muted)]">
                    暂无订阅者标签（可配置规则自动打标或手动批标）
                  </div>
                  <div v-else class="space-y-2">
                    <button
                      v-for="t in botAnalytics.top_tags"
                      :key="t.tag"
                      type="button"
                      class="block w-full space-y-1 rounded p-1 text-left transition hover:bg-[var(--surface-alt)]"
                      @click="jumpToTargetedBroadcast({ tag: t.tag })"
                    >
                      <div class="flex items-center justify-between gap-2 text-[11px]">
                        <span class="font-medium text-emerald-700 dark:text-emerald-300">#{{ t.tag }}</span>
                        <span class="tabular-nums text-[var(--muted)]">活跃 {{ t.active }} / 总 {{ t.total }} ({{ t.share_pct }}%)</span>
                      </div>
                      <div class="h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface-alt)]">
                        <div class="h-full rounded-full bg-emerald-500" :style="{ width: `${Math.max(4, t.share_pct)}%` }"></div>
                      </div>
                    </button>
                  </div>
                </div>

                <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] p-3.5">
                  <div class="font-semibold text-[var(--ink)]">Deep-Link 渠道留存（点击定向群发）</div>
                  <div v-if="botAnalytics.top_campaigns.length === 0" class="py-6 text-center text-[var(--muted)]">
                    暂无带 <code class="mono">/start &lt;campaign&gt;</code> 参数的渠道用户
                  </div>
                  <div v-else class="space-y-2">
                    <button
                      v-for="c in botAnalytics.top_campaigns"
                      :key="c.campaign"
                      type="button"
                      class="block w-full space-y-1 rounded p-1 text-left transition hover:bg-[var(--surface-alt)]"
                      @click="jumpToTargetedBroadcast({ campaign: c.campaign })"
                    >
                      <div class="flex items-center justify-between gap-2 text-[11px]">
                        <span class="mono font-medium text-[var(--accent)]">#{{ c.campaign }}</span>
                        <span class="tabular-nums text-[var(--muted)]">留存 {{ c.active }}/{{ c.total }} ({{ c.retention_pct }}%)</span>
                      </div>
                      <div class="h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface-alt)]">
                        <div class="h-full rounded-full bg-sky-500" :style="{ width: `${Math.max(4, c.retention_pct)}%` }"></div>
                      </div>
                    </button>
                  </div>
                </div>
              </div>
            </template>
          </div>
        </template>
      </div>
    </div>

    <!-- 跨 Bot 矩阵协同广播弹窗 -->
    <div
      v-if="matrixModalOpen"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!matrixSending && (matrixModalOpen = false)"
    >
      <div class="modal-panel flex max-h-[88vh] w-full max-w-2xl flex-col overflow-hidden">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-6 py-4">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">多 Bot 矩阵协同广播</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              一次编辑富文本/配图与内联 CTA 按钮，一键向多个勾选 Bot 各自的活跃订阅者与群组协同投递
            </p>
          </div>
          <button type="button" class="btn btn-xs" :disabled="matrixSending" @click="matrixModalOpen = false">
            关闭
          </button>
        </div>

        <div class="flex-1 space-y-4 overflow-y-auto p-6 text-xs">
          <!-- 勾选参与协同广播的 Bot -->
          <div class="space-y-1.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="font-medium text-[var(--ink-secondary)]">
                勾选参与协同广播的 Bot（已选 {{ matrixSelectedBotIds.size }} / {{ bots.length }}）
              </span>
              <div class="flex items-center gap-3">
                <button
                  type="button"
                  class="text-[11px] text-emerald-700 hover:underline dark:text-emerald-400"
                  title="自动剔除状态异常或当前活跃受众为 0 的 Bot"
                  @click="selectHealthyActiveMatrixBots"
                >
                  仅选健康有受众 Bot
                </button>
                <button
                  type="button"
                  class="text-[11px] text-[var(--accent)] hover:underline"
                  @click="
                    matrixSelectedBotIds =
                      matrixSelectedBotIds.size === bots.length
                        ? new Set()
                        : new Set(bots.map((b) => b.id))
                  "
                >
                  全选 / 取消全选
                </button>
              </div>
            </div>
            <div v-if="allBotTags.length > 0" class="flex flex-wrap items-center gap-1.5 text-[11px]">
              <span class="text-[var(--muted)]">按分组标签快选：</span>
              <button
                v-for="t in allBotTags"
                :key="t"
                type="button"
                class="rounded-full border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:border-[var(--accent)] hover:text-[var(--accent)]"
                @click="selectMatrixBotsByTag(t)"
              >
                #{{ t }}
              </button>
            </div>
            <div class="grid max-h-40 grid-cols-1 gap-1.5 overflow-y-auto rounded-[6px] border border-[var(--line-subtle)] p-2 sm:grid-cols-2">
              <label
                v-for="b in bots"
                :key="b.id"
                class="flex cursor-pointer items-center justify-between rounded px-2 py-1.5 hover:bg-[var(--surface-alt)]"
              >
                <span class="flex min-w-0 items-center gap-2">
                  <input
                    type="checkbox"
                    class="rounded"
                    :checked="matrixSelectedBotIds.has(b.id)"
                    @change="toggleMatrixBot(b.id)"
                  />
                  <span class="truncate font-medium text-[var(--ink)]">{{ b.name }}</span>
                  <span v-if="b.username" class="mono shrink-0 text-[10.5px] text-[var(--accent)]">
                    @{{ b.username }}
                  </span>
                </span>
                <span class="badge badge-gray shrink-0 !py-0 !text-[10px] tabular-nums">
                  活跃 {{ b.active_subscriber_count }}
                </span>
              </label>
            </div>
            <!-- 协同广播受众覆盖预估与空受众/异常 Bot 自检条 -->
            <div
              v-if="matrixSelectedStats.selectedCount > 0"
              class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1.5 text-[11px]"
              :class="
                matrixSelectedStats.abnormalCount > 0 || matrixSelectedStats.cappedActive === 0
                  ? 'border-amber-300/75 bg-amber-50/80 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/10 dark:text-amber-200'
                  : 'border-[var(--line-subtle)] bg-[var(--surface-alt)]/75 text-[var(--ink-secondary)]'
              "
            >
              <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5">
                <span>
                  预估触达上限
                  <strong class="tabular-nums text-[var(--ink)]">{{ matrixSelectedStats.cappedActive }}</strong>
                  <template v-if="matrixSelectedStats.rawActive > matrixSelectedStats.cappedActive">
                    （总活跃 {{ matrixSelectedStats.rawActive }}，受单 Bot 上限截断）
                  </template>
                </span>
                <span v-if="matrixSelectedStats.zeroActiveCount > 0" class="text-amber-700 dark:text-amber-300">
                  · {{ matrixSelectedStats.zeroActiveCount }} 个已选 Bot 活跃受众为 0
                </span>
                <span v-if="matrixSelectedStats.abnormalCount > 0" class="font-medium text-rose-600 dark:text-rose-400">
                  · {{ matrixSelectedStats.abnormalCount }} 个状态异常（可能发信失败）
                </span>
                <span
                  v-if="matrixSelectedStats.selectedCount >= 2 && matrixDedupAcrossBots"
                  class="text-emerald-700 dark:text-emerald-300"
                >
                  · 已开启跨 Bot 去重
                </span>
              </div>
              <button
                v-if="matrixSelectedStats.selectedCount >= 2"
                type="button"
                class="inline-flex shrink-0 items-center gap-1 text-[11px] font-medium text-[var(--accent)] hover:underline"
                @click="matrixModalOpen = false; openMatrixAnalyticsModal()"
              >
                <BarChart3 class="h-3 w-3" />
                查看跨 Bot 受众重合率
              </button>
            </div>
          </div>

          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-4">
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">目标范围</label>
              <AppSelect
                v-model="matrixScope"
                :options="[
                  { value: 'all', label: '全部活跃目标' },
                  { value: 'private', label: '仅私聊用户' },
                  { value: 'groups', label: '仅群组/频道' },
                ]"
                size="sm"
              />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">排版格式</label>
              <AppSelect v-model="matrixParseMode" :options="PARSE_MODE_OPTIONS" size="sm" />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">单条间隔(ms)</label>
              <input v-model.number="matrixDelayMs" type="number" min="50" max="5000" class="input tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">单 Bot 上限 (1–5000)</label>
              <input v-model.number="matrixMaxPerBot" type="number" min="1" max="5000" class="input tabular-nums text-xs" />
            </div>
          </div>

          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">底部常驻快捷键盘控制（与内联按钮互斥）</label>
              <AppSelect
                v-model="matrixKeyboardMode"
                :options="[
                  { value: 'none', label: '不变更底部键盘（可用内联 CTA 按钮）' },
                  { value: 'persistent', label: '推送各 Bot 已配常驻键盘（跳过频道）' },
                  { value: 'remove', label: '移除用户旧底部键盘（跳过频道）' },
                ]"
                size="sm"
              />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">可选配图 URL（公网 http(s) 图片）</label>
              <input v-model="matrixPhotoUrl" class="input mono text-xs" placeholder="https://example.com/campaign.jpg" />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">
                深链渠道 / 分群标签筛选
              </label>
              <div class="grid grid-cols-2 gap-1.5">
                <input
                  v-model="matrixCampaignFilter"
                  maxlength="64"
                  class="input mono text-xs"
                  placeholder="渠道如 tiktok_vip"
                />
                <input
                  v-model="matrixTagFilter"
                  maxlength="24"
                  class="input text-xs"
                  placeholder="标签如 VIP询盘"
                />
              </div>
            </div>
          </div>

          <div>
            <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
              <label class="block font-medium text-[var(--ink-secondary)]">
                广播文案（支持 <code class="mono">{first_name}</code> / <code class="mono">{username}</code> / <code class="mono">{bot_name}</code>）
              </label>
              <div class="flex flex-wrap items-center gap-2 text-[11px] tabular-nums">
                <span
                  v-if="matrixSelectedAbnormalBotsCount > 0"
                  class="font-semibold text-rose-600 dark:text-rose-400"
                >
                  含 {{ matrixSelectedAbnormalBotsCount }} 个 Token 异常 Bot（将跳过）
                </span>
                <span
                  v-if="matrixIncompleteButtonsCount > 0"
                  class="font-medium text-amber-700 dark:text-amber-300"
                >
                  {{ matrixIncompleteButtonsCount }} 个 CTA 按钮未填全
                </span>
                <span
                  v-if="matrixTextUtf16Len > 0"
                  :class="
                    matrixTextOverLimit
                      ? 'font-semibold text-rose-600 dark:text-rose-400'
                      : matrixTextUtf16Len > matrixTextUtf16Limit * 0.85
                        ? 'font-medium text-amber-600 dark:text-amber-400'
                        : 'text-[var(--muted)]'
                  "
                >
                  {{ matrixTextUtf16Len }} / {{ matrixTextUtf16Limit }}
                  <span v-if="matrixTextOverLimit">（超限）</span>
                </span>
              </div>
            </div>
            <textarea
              v-model="matrixText"
              rows="4"
              class="textarea text-xs"
              placeholder="输入面向全矩阵多 Bot 用户的统一活动公告…"
            ></textarea>
            <div
              v-if="matrixHtmlWarning"
              class="mt-1.5 rounded-[5px] border border-rose-300/80 bg-rose-50/80 px-2.5 py-1 text-[11px] font-medium text-rose-700 dark:border-rose-500/35 dark:bg-rose-500/10 dark:text-rose-200"
            >
              ⚠ {{ matrixHtmlWarning }}
            </div>
          </div>

          <!-- 协同广播底部 CTA 按钮 -->
          <div class="space-y-1.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
            <div class="flex items-center justify-between">
              <span class="font-medium text-[var(--ink-secondary)]">底部内联 CTA 按钮（可选）</span>
              <button
                type="button"
                class="btn btn-xs !py-0.5 !text-[10.5px]"
                @click="addButtonRowTo(matrixButtons)"
              >
                + 添加一行按钮
              </button>
            </div>
            <div
              v-for="(row, rowIdx) in matrixButtons"
              :key="rowIdx"
              class="space-y-1 rounded border border-[var(--line-subtle)] bg-[var(--surface)] p-2"
            >
              <div class="flex items-center justify-between text-[10.5px] text-[var(--muted)]">
                <span>第 {{ rowIdx + 1 }} 行</span>
                <div class="flex items-center gap-2">
                  <button type="button" class="text-[var(--accent)] hover:underline" @click="addButtonToRow(row)">
                    + 同行加按钮
                  </button>
                  <button type="button" class="text-rose-500 hover:underline" @click="matrixButtons.splice(rowIdx, 1)">
                    删行
                  </button>
                </div>
              </div>
              <div v-for="(btn, bIdx) in row" :key="bIdx" class="grid grid-cols-1 gap-1.5 sm:grid-cols-12">
                <input v-model="btn.text" class="input !py-1 text-xs sm:col-span-3" placeholder="按钮文字" />
                <select
                  :value="botBtnKind(btn)"
                  class="input !py-1 text-xs sm:col-span-3"
                  @change="setBotBtnKind(btn, ($event.target as HTMLSelectElement).value as any)"
                >
                  <option v-for="opt in BOT_INLINE_BTN_KIND_OPTIONS" :key="opt.value" :value="opt.value">
                    {{ opt.label }}
                  </option>
                </select>
                <input
                  :value="botBtnValue(btn)"
                  class="input mono !py-1 text-xs sm:col-span-5"
                  :placeholder="botBtnPlaceholder(btn)"
                  @input="setBotBtnValue(btn, ($event.target as HTMLInputElement).value)"
                />
                <button type="button" class="btn btn-ghost btn-xs text-rose-500 sm:col-span-1" @click="row.splice(bIdx, 1)">
                  <X class="h-3 w-3" />
                </button>
              </div>
            </div>
          </div>

          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex flex-wrap items-center gap-4 text-[11.5px] text-[var(--ink-secondary)]">
              <label class="inline-flex cursor-pointer items-center gap-1.5">
                <input v-model="matrixDisablePreview" type="checkbox" class="rounded" />
                <span>关闭链接预览</span>
              </label>
              <label class="inline-flex cursor-pointer items-center gap-1.5">
                <input v-model="matrixSilent" type="checkbox" class="rounded" />
                <span>静默推送</span>
              </label>
              <label class="inline-flex cursor-pointer items-center gap-1.5">
                <input v-model="matrixProtectContent" type="checkbox" class="rounded" />
                <span>禁止转发/保存</span>
              </label>
              <label
                v-if="matrixPhotoUrl.trim()"
                class="inline-flex cursor-pointer items-center gap-1.5"
                title="以 Telegram 剧透遮罩发送配图，用户点击图片后才清晰显示"
              >
                <input v-model="matrixHasSpoiler" type="checkbox" class="rounded" />
                <span>剧透模糊配图</span>
              </label>
              <label class="inline-flex cursor-pointer items-center gap-1.5">
                <input v-model="matrixPinAfter" type="checkbox" class="rounded" />
                <span>群/频道自动置顶</span>
              </label>
              <label
                class="inline-flex cursor-pointer items-center gap-1.5 font-medium text-emerald-700 dark:text-emerald-300"
                title="同一用户/群聊被前置 Bot 成功触达后，后续 Bot 自动跳过防重复轰炸；若前置 Bot 403 被拉黑，则自动由其他健康 Bot 补发触达"
              >
                <input v-model="matrixDedupAcrossBots" type="checkbox" class="rounded" />
                <span>跨 Bot 受众去重（403 自动补发）</span>
              </label>
              <div class="inline-flex items-center gap-1.5">
                <span class="text-[var(--muted)]">发后自毁:</span>
                <div class="w-40">
                  <AppSelect v-model="matrixAutoDeleteMins" :options="BOT_AUTO_DELETE_OPTIONS" size="sm" />
                </div>
              </div>
              <div
                class="inline-flex items-center gap-1.5"
                title="Telegram Bot API 7.4+ 私聊全屏动效（群组/频道目标自动忽略防止报错）"
              >
                <span class="text-[var(--muted)]">私聊动效:</span>
                <div class="w-32">
                  <AppSelect v-model="matrixMessageEffectId" :options="BOT_MESSAGE_EFFECT_OPTIONS" size="sm" />
                </div>
              </div>
            </div>
            <label class="inline-flex cursor-pointer items-center gap-1.5 text-[11.5px] font-medium text-[var(--accent)]">
              <input v-model="matrixSaveAsSchedule" type="checkbox" class="rounded" />
              <CalendarClock class="h-3.5 w-3.5" />
              <span>同时配置为定时自动广播计划</span>
            </label>
          </div>

          <div
            v-if="matrixSaveAsSchedule"
            class="grid grid-cols-1 gap-2.5 rounded-[8px] border border-[var(--accent-ring)] bg-[var(--accent-soft)]/50 p-3 sm:grid-cols-3"
          >
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">计划名称</label>
              <input
                v-model="matrixSchedName"
                maxlength="70"
                class="input !bg-[var(--surface)] text-xs"
                placeholder="如：每日早间 VIP 播报"
              />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">触发周期</label>
              <AppSelect
                v-model="matrixSchedKind"
                :options="[
                  { value: 'daily', label: '每日定时自动广播' },
                  { value: 'once', label: '指定时间单次广播' },
                ]"
                size="sm"
              />
            </div>
            <div v-if="matrixSchedKind === 'daily'">
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">每日触发时刻 (HH:MM)</label>
              <input v-model="matrixSchedDailyTime" type="time" class="input !bg-[var(--surface)] text-xs" />
            </div>
            <div v-else>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">单次执行时间</label>
              <input v-model="matrixSchedRunAt" type="datetime-local" class="input !bg-[var(--surface)] text-xs" />
            </div>
          </div>

          <!-- 分 Bot 战报明细 -->
          <div
            v-if="matrixReport"
            class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5"
          >
            <div class="flex items-center gap-2 font-semibold text-[var(--ink)]">
              <CheckCircle2 class="h-4 w-4 text-emerald-600" />
              <span>
                协同广播战报：{{ matrixReport.bots_targeted }} 个 Bot · 目标 {{ matrixReport.total_targets }} · 成功 {{ matrixReport.sent }} · 失败 {{ matrixReport.failed }}
                <template v-if="(matrixReport.dedup_skipped || 0) > 0">
                  · 跨 Bot 去重跳过 {{ matrixReport.dedup_skipped }}
                </template>
                <template v-if="matrixReport.blocked_newly > 0">
                  （新标拉黑 {{ matrixReport.blocked_newly }}）
                </template>
              </span>
            </div>
            <div class="max-h-40 overflow-y-auto">
              <table class="data-table !text-[11px]">
                <thead>
                  <tr>
                    <th>Bot</th>
                    <th>目标</th>
                    <th>成功</th>
                    <th>失败</th>
                    <th>去重跳过</th>
                    <th>拉黑</th>
                  </tr>
                </thead>
                <tbody>
                  <tr v-for="row in matrixReport.per_bot" :key="row.bot_id">
                    <td class="font-medium text-[var(--ink)]">{{ row.bot_label }}</td>
                    <td class="tabular-nums">{{ row.total }}</td>
                    <td class="tabular-nums text-emerald-600">{{ row.sent }}</td>
                    <td class="tabular-nums text-rose-600">{{ row.failed }}</td>
                    <td class="tabular-nums text-sky-600">{{ row.dedup_skipped || 0 }}</td>
                    <td class="tabular-nums text-amber-600">{{ row.blocked_newly }}</td>
                  </tr>
                </tbody>
              </table>
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-end gap-2 border-t border-[var(--line-subtle)] px-6 py-3.5">
          <button type="button" class="btn btn-sm" :disabled="matrixSending || matrixSavingSched" @click="matrixModalOpen = false">
            关闭
          </button>
          <button
            v-if="matrixSaveAsSchedule"
            type="button"
            class="btn btn-sm"
            :disabled="matrixSavingSched || matrixSending || matrixSelectedBotIds.size === 0"
            @click="saveMatrixBroadcastAsSchedule"
          >
            <CalendarClock class="h-3.5 w-3.5 text-[var(--accent)]" />
            {{ matrixSavingSched ? '保存计划中…' : '存为定时广播计划' }}
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="matrixSending || matrixSavingSched || matrixSelectedBotIds.size === 0"
            @click="submitMatrixBroadcast"
          >
            <Megaphone class="h-3.5 w-3.5" />
            {{ matrixSending ? '协同推送中…' : `立即启动 ${matrixSelectedBotIds.size} Bot 协同广播` }}
          </button>
        </div>
      </div>
    </div>

    <!-- 跨 Bot 一键克隆配置弹窗 -->
    <div
      v-if="cloneModalOpen && selectedBot"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!cloningConfig && (cloneModalOpen = false)"
    >
      <div class="modal-panel w-full max-w-lg overflow-hidden">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-6 py-4">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">
              克隆配置 · 来源 @{{ selectedBot.username || selectedBot.name }}
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              一键将当前 Bot 的自动化规则、AI 知识库与斜杠命令同步复制到矩阵中其他多个 Bot
            </p>
          </div>
          <button type="button" class="btn btn-xs" :disabled="cloningConfig" @click="cloneModalOpen = false">
            关闭
          </button>
        </div>
        <div class="space-y-4 p-6 text-xs">
          <div class="space-y-1.5">
            <div class="font-medium text-[var(--ink-secondary)]">选择要克隆的配置项</div>
            <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
              <input v-model="cloneCopyReplies" type="checkbox" class="rounded" />
              <span>自动回复与内联菜单规则（当前 {{ selectedBot.auto_replies?.length ?? 0 }} 条，覆盖目标规则）</span>
            </label>
            <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
              <input v-model="cloneCopyAi" type="checkbox" class="rounded" />
              <span>AI + 企业知识库私聊兜底开关与提示词</span>
            </label>
            <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
              <input v-model="cloneCopyCommands" type="checkbox" class="rounded" />
              <span>斜杠命令菜单（{{ selectedBot.commands?.length ?? 0 }} 条，并实时调用 setMyCommands 同步至 Telegram）</span>
            </label>
          </div>
          <div class="space-y-1.5">
            <div class="flex items-center justify-between">
              <span class="font-medium text-[var(--ink-secondary)]">勾选目标 Bot</span>
              <button
                type="button"
                class="text-[11px] text-[var(--accent)] hover:underline"
                @click="
                  () => {
                    const others = bots.filter((b) => b.id !== selectedBot?.id)
                    cloneTargetIds =
                      cloneTargetIds.size === others.length
                        ? new Set()
                        : new Set(others.map((b) => b.id))
                  }
                "
              >
                全选 / 取消全选
              </button>
            </div>
            <div class="max-h-48 space-y-1 overflow-y-auto rounded-[6px] border border-[var(--line-subtle)] p-2">
              <label
                v-for="b in bots.filter((x) => x.id !== selectedBot?.id)"
                :key="b.id"
                class="flex cursor-pointer items-center justify-between rounded px-2 py-1.5 hover:bg-[var(--surface-alt)]"
              >
                <span class="flex items-center gap-2">
                  <input
                    type="checkbox"
                    class="rounded"
                    :checked="cloneTargetIds.has(b.id)"
                    @change="toggleCloneTarget(b.id)"
                  />
                  <span class="font-medium text-[var(--ink)]">{{ b.name }}</span>
                  <span v-if="b.username" class="mono text-[11px] text-[var(--accent)]">@{{ b.username }}</span>
                </span>
                <span class="badge !py-0 !text-[10px]" :class="botStatusBadgeClass(b.status)">
                  {{ b.status }}
                </span>
              </label>
            </div>
          </div>
        </div>
        <div class="flex items-center justify-end gap-2 border-t border-[var(--line-subtle)] px-6 py-3.5">
          <button type="button" class="btn btn-sm" :disabled="cloningConfig" @click="cloneModalOpen = false">
            取消
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="cloningConfig || cloneTargetIds.size === 0"
            @click="submitCloneConfig"
          >
            {{ cloningConfig ? '克隆同步中…' : `开始克隆至 ${cloneTargetIds.size} 个 Bot` }}
          </button>
        </div>
      </div>
    </div>

    <!-- 添加 / 批量导入 Bot 弹窗 -->
    <div
      v-if="addModalOpen"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!creatingBot && (addModalOpen = false)"
    >
      <div class="modal-panel w-full max-w-lg overflow-hidden">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-6 py-4">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">添加 / 批量导入 Telegram Bot</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              提交后自动调用官方 getMe / getWebhookInfo / getMyCommands 验证连通性并入库
            </p>
          </div>
          <button type="button" class="btn btn-xs" :disabled="creatingBot" @click="addModalOpen = false">
            关闭
          </button>
        </div>

        <div class="space-y-4 p-6 text-xs">
          <div class="segmented">
            <button
              type="button"
              class="segmented-btn"
              :class="addMode === 'single' ? 'segmented-btn-active' : ''"
              @click="addMode = 'single'"
            >
              单个添加
            </button>
            <button
              type="button"
              class="segmented-btn"
              :class="addMode === 'batch' ? 'segmented-btn-active' : ''"
              @click="addMode = 'batch'"
            >
              批量粘贴导入（最多 50 个）
            </button>
          </div>

          <template v-if="addMode === 'single'">
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">Bot Token（从 @BotFather 获取）</label>
              <input
                v-model="newBotToken"
                class="input mono text-xs"
                placeholder="123456789:AAHxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
              />
            </div>
            <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div>
                <label class="mb-1 block font-medium text-[var(--ink-secondary)]">运营备注（可选）</label>
                <input v-model="newBotRemark" maxlength="120" class="input text-xs" placeholder="如：官网客服 Bot" />
              </div>
              <div>
                <label class="mb-1 block font-medium text-[var(--ink-secondary)]">分组标签（逗号分隔）</label>
                <input v-model="newBotTags" class="input text-xs" placeholder="如：客服, 品牌A" />
              </div>
            </div>
            <label class="inline-flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
              <input v-model="newBotPolling" type="checkbox" class="rounded" />
              <span>验证通过后立即启动 7×24 长轮询托管（若已绑 Webhook 则自动跳过）</span>
            </label>
          </template>

          <template v-else>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">
                每行一条：支持 <code class="mono">token</code> 或 <code class="mono">token | 备注 | #标签1,#标签2</code>
              </label>
              <textarea
                v-model="batchImportText"
                rows="6"
                class="textarea mono text-xs"
                placeholder="123456789:AAH... | 客服主Bot | #客服,#品牌A&#10;987654321:BBG... | 通知Bot | #告警"
              ></textarea>
              <div
                v-if="batchBotImportPreview.totalNonEmpty > 0"
                class="mt-1.5 flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1.5 text-[11px] tabular-nums"
                :class="
                  batchBotImportPreview.invalid > 0
                    ? 'border-amber-300/75 bg-amber-50/80 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200'
                    : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
                "
              >
                <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5">
                  <span>
                    全新有效 <strong class="text-emerald-700 dark:text-emerald-300">{{ batchBotImportPreview.validNew }}</strong> 条
                  </span>
                  <span v-if="batchBotImportPreview.alreadyExists > 0" class="text-[var(--muted)]">
                    · 已在库 {{ batchBotImportPreview.alreadyExists }} 条
                  </span>
                  <span v-if="batchBotImportPreview.duplicates > 0" class="text-amber-700 dark:text-amber-300">
                    · 粘贴重复 {{ batchBotImportPreview.duplicates }} 条
                  </span>
                  <span v-if="batchBotImportPreview.invalid > 0" class="font-medium text-rose-600 dark:text-rose-400">
                    · 格式无效 {{ batchBotImportPreview.invalid }} 条
                  </span>
                </div>
                <button
                  v-if="batchBotImportPreview.invalid > 0 || batchBotImportPreview.duplicates > 0 || batchBotImportPreview.alreadyExists > 0"
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[10.5px]"
                  @click="cleanBatchBotImportText"
                >
                  一键清洗去重
                </button>
              </div>
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">默认追加标签（可选）</label>
              <input v-model="batchDefaultTags" class="input text-xs" placeholder="如：Bot矩阵" />
            </div>
            <label class="inline-flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
              <input v-model="batchPolling" type="checkbox" class="rounded" />
              <span>导入后自动为无 Webhook 的 Bot 启动 7×24 长轮询</span>
            </label>
            <div
              v-if="batchImportErrors.length > 0"
              class="max-h-32 space-y-1 overflow-y-auto rounded-[6px] bg-rose-50 p-2.5 text-[11px] text-rose-700 dark:bg-rose-500/10 dark:text-rose-300"
            >
              <div v-for="(err, idx) in batchImportErrors" :key="idx">
                <span class="mono">{{ err.token_masked }}</span>：{{ err.error }}
              </div>
            </div>
          </template>
        </div>

        <div class="flex items-center justify-end gap-2 border-t border-[var(--line-subtle)] px-6 py-3.5">
          <button type="button" class="btn btn-sm" :disabled="creatingBot" @click="addModalOpen = false">
            取消
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="creatingBot"
            @click="submitCreateOrImportBot"
          >
            {{ creatingBot ? '在线验证中…' : addMode === 'single' ? '验证并添加 Bot' : '开始批量验证导入' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 全矩阵多 Bot 统一实时监控大屏弹窗 -->
    <div
      v-if="globalFeedOpen"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!globalQuickReplyBusy && (globalFeedOpen = false)"
    >
      <div class="modal-panel flex max-h-[88vh] w-full max-w-4xl flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-4">
          <div>
            <div class="flex items-center gap-2">
              <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">全矩阵多 Bot 实时事件监控大屏</h3>
              <span class="badge badge-blue tabular-nums">覆盖 {{ globalFeedBotsCovered }} 个授权 Bot</span>
              <span v-if="globalFeedCounts.antispam > 0" class="badge badge-red tabular-nums">
                防广告拦截 {{ globalFeedCounts.antispam }}
              </span>
              <span v-if="globalFeedCounts.join_request > 0" class="badge badge-green tabular-nums">
                入群申请 {{ globalFeedCounts.join_request }}
              </span>
            </div>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              无需逐个切换 Bot：跨全矩阵实时汇总用户私信、按钮回调、入群审批、强关验证与群防广告日志，支持原地一键回复与群管处罚
            </p>
          </div>
          <button type="button" class="btn btn-xs" @click="globalFeedOpen = false">关闭</button>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-2.5 text-xs">
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-for="opt in [
                { k: 'all', l: '全部事件' },
                { k: 'message', l: '用户来信' },
                { k: 'callback', l: '按钮回调' },
                { k: 'business', l: '商业号' },
                { k: 'channel_post', l: '频道新帖' },
                { k: 'join_request', l: '入群申请' },
                { k: 'antispam', l: '防广告拦截' },
                { k: 'force_sub', l: '强关门禁' },
                { k: 'payment', l: 'Stars 收款' },
                { k: 'inline_query', l: '内联查询' },
                { k: 'off_hours', l: '离岗值守' },
                { k: 'ai_reply', l: 'AI 回复' },
              ]"
              :key="opt.k"
              type="button"
              class="btn btn-xs"
              :class="globalFeedKind === opt.k ? 'btn-primary' : ''"
              @click="globalFeedKind = opt.k; loadGlobalBotEvents(false)"
            >
              {{ opt.l }}
            </button>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <div class="relative w-44">
              <Search class="pointer-events-none absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                v-model="globalFeedSearch"
                class="input !py-1 !pl-7 text-xs"
                placeholder="搜用户/正文/ID…"
                @keydown.enter.prevent="loadGlobalBotEvents(false)"
              />
            </div>
            <label class="inline-flex cursor-pointer items-center gap-1 text-[11.5px] text-[var(--ink-secondary)]">
              <input v-model="globalFeedAutoRefresh" type="checkbox" class="rounded" />
              <span>5s 自动刷新</span>
            </label>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="globalEvents.length === 0"
              title="导出当前全矩阵实时事件（防 Excel 公式注入 UTF-8 CSV）"
              @click="exportGlobalBotEventsCsv"
            >
              <Download class="h-3 w-3" />
              导出 CSV
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="globalFeedLoading"
              @click="loadGlobalBotEvents(false)"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': globalFeedLoading }" />
              刷新
            </button>
          </div>
        </div>

        <div class="flex-1 space-y-2 overflow-y-auto p-5 text-xs">
          <div v-if="globalEvents.length === 0" class="py-12 text-center text-[var(--muted)]">
            当前筛选条件下暂无跨 Bot 实时事件（开启任意 Bot 的 7×24 长轮询后将实时汇入此流）
          </div>
          <div
            v-for="ev in globalEvents"
            :key="ev.id"
            class="rounded-[8px] border border-[var(--line-subtle)] p-3"
            :class="ev.direction === 'out' ? 'bg-[var(--accent-soft)]/40' : 'bg-[var(--surface-alt)]'"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="badge badge-blue cursor-pointer !py-0 !text-[10.5px] hover:opacity-80"
                  title="点击跳转到该 Bot 详情"
                  @click="jumpToBotFromGlobalFeed(ev.bot_id)"
                >
                  {{ ev.bot_username ? `@${ev.bot_username}` : ev.bot_label }}
                </button>
                <span
                  class="badge !py-0 !text-[10px]"
                  :class="
                    ev.kind === 'antispam'
                      ? 'badge-red'
                      : ev.direction === 'out'
                        ? 'badge-blue'
                        : 'badge-green'
                  "
                >
                  {{ formatBotEventKindLabel(ev) }}
                </span>
                <span
                  v-if="ev.business_connection_id && ev.kind !== 'business'"
                  class="badge badge-amber !px-1.5 !py-0 !text-[10px]"
                  title="来自 Telegram Business 商业号托管会话，快捷回复将自动以商业号身份发出"
                >
                  Business
                </span>
                <span class="font-semibold text-[var(--ink)]">{{ ev.sender_name || `Chat ${ev.chat_id}` }}</span>
                <span v-if="ev.username" class="mono text-[11px] text-[var(--accent)]">@{{ ev.username }}</span>
                <span v-if="ev.chat_id" class="mono text-[10.5px] text-[var(--muted)]">#{{ ev.chat_id }}</span>
                <span v-if="(ev.thread_id || 0) > 0" class="badge badge-blue !py-0 !text-[10px]">
                  话题 #{{ ev.thread_id }}
                </span>
                <span v-if="ev.note" class="text-[11px] text-[var(--muted)]">· {{ ev.note }}</span>
              </div>
              <div class="flex items-center gap-1.5">
                <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ ev.created_at }}</span>
                <template
                  v-if="
                    ev.direction === 'in' &&
                    (ev.chat_type === 'group' || ev.chat_type === 'supergroup') &&
                    (ev.sender_user_id || 0) > 0 &&
                    ev.chat_id
                  "
                >
                  <button
                    type="button"
                    class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-amber-700 dark:text-amber-300"
                    :disabled="globalQuickReplyBusy"
                    @click="runGlobalEventMemberModeration(ev, 'mute_24h')"
                  >
                    禁言24h
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-emerald-700 dark:text-emerald-300"
                    :disabled="globalQuickReplyBusy"
                    @click="runGlobalEventMemberModeration(ev, 'unmute_member')"
                  >
                    解禁
                  </button>
                  <button
                    type="button"
                    class="btn btn-danger btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                    :disabled="globalQuickReplyBusy"
                    @click="runGlobalEventMemberModeration(ev, 'ban_member')"
                  >
                    踢出封禁
                  </button>
                </template>
                <template
                  v-if="
                    ev.kind === 'join_request' &&
                    (ev.group_chat_id || 0) < 0 &&
                    (ev.sender_user_id || 0) > 0 &&
                    ev.note !== '已自动审批通过'
                  "
                >
                  <span
                    v-if="handledJoinReqEvents[ev.id] === 'approved'"
                    class="badge badge-green !py-0 !text-[10px]"
                  >
                    已人工通过
                  </span>
                  <span
                    v-else-if="handledJoinReqEvents[ev.id] === 'declined'"
                    class="badge badge-red !py-0 !text-[10px]"
                  >
                    已拒绝
                  </span>
                  <template v-else>
                    <button
                      type="button"
                      class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px] text-emerald-700 dark:text-emerald-300"
                      :disabled="joinReqActionBusyId === ev.id"
                      @click="runJoinRequestDecision(ev.bot_id, ev, 'approve_join_request')"
                    >
                      批准入群
                    </button>
                    <button
                      type="button"
                      class="btn btn-danger btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                      :disabled="joinReqActionBusyId === ev.id"
                      @click="runJoinRequestDecision(ev.bot_id, ev, 'decline_join_request')"
                    >
                      拒绝
                    </button>
                  </template>
                </template>
                <button
                  v-if="ev.direction === 'in' && (ev.text || '').trim()"
                  type="button"
                  class="btn btn-xs !px-1.5 !py-0.5 !text-[10.5px]"
                  :disabled="translatingBotEventId === ev.id"
                  :title="botEventTranslations[ev.id] ? '收起译文' : '一键翻译该条客户来信为中文'"
                  @click="translateBotEventText(ev)"
                >
                  <Languages class="h-3 w-3" />
                  {{ translatingBotEventId === ev.id ? '译…' : botEventTranslations[ev.id] ? '收起' : '译' }}
                </button>
                <button
                  v-if="ev.direction === 'in' && ev.chat_id"
                  type="button"
                  class="btn btn-xs !py-0.5 !text-[10.5px]"
                  @click="
                    globalQuickReplyKey = globalQuickReplyKey === ev.id ? null : ev.id;
                    globalQuickReplyText = ''
                  "
                >
                  直接回复
                </button>
              </div>
            </div>
            <div class="mt-1.5 whitespace-pre-wrap break-words text-[12.5px] text-[var(--ink)]">
              {{ ev.text }}
            </div>
            <div
              v-if="botEventTranslations[ev.id]"
              class="mt-1.5 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-1.5 text-[11.5px] text-[var(--ink-secondary)]"
            >
              <span class="mr-1.5 text-[10px] font-medium text-[var(--accent)]">译文</span>
              <span class="whitespace-pre-wrap break-words">{{ botEventTranslations[ev.id] }}</span>
            </div>
            <div
              v-if="globalQuickReplyKey === ev.id && ev.chat_id"
              class="mt-2 space-y-1.5 border-t border-[var(--line-subtle)] pt-2"
            >
              <div class="flex flex-wrap items-center gap-1.5">
                <span v-if="(ev.message_id || 0) > 0" class="badge badge-gray !py-0 !text-[10px]">
                  引用消息 #{{ ev.message_id }}
                </span>
                <span v-if="(ev.thread_id || 0) > 0" class="badge badge-blue !py-0 !text-[10px]">
                  自动回发至话题 #{{ ev.thread_id }}
                </span>
                <template v-if="store.templates.length > 0">
                  <span class="text-[10.5px] text-[var(--muted)]">快捷话术:</span>
                  <button
                    v-for="tpl in store.templates.slice(0, 6)"
                    :key="tpl.id"
                    type="button"
                    class="rounded border border-[var(--line-subtle)] bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:border-[var(--accent)] hover:text-[var(--accent)]"
                    @click="globalQuickReplyText = tpl.content"
                  >
                    {{ tpl.name }}
                  </button>
                </template>
              </div>
              <div class="flex items-center gap-2">
                <input
                  v-model="globalQuickReplyText"
                  class="input flex-1 !bg-[var(--surface)] !py-1 text-xs"
                  :placeholder="`以 ${ev.bot_label} 身份直接回复 ${ev.sender_name || ev.chat_id}…`"
                  @keydown.enter.prevent="submitGlobalQuickReply(ev)"
                />
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  :disabled="globalQuickReplyBusy || !globalQuickReplyText.trim()"
                  @click="submitGlobalQuickReply(ev)"
                >
                  发送
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- 全矩阵 Bot 运营对比排行大屏弹窗 -->
    <div
      v-if="matrixAnalyticsOpen"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
      @click.self="matrixAnalyticsOpen = false"
    >
      <div class="card flex max-h-[88vh] w-full max-w-5xl flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="flex items-center gap-2">
            <BarChart3 class="h-4 w-4 text-sky-600" />
            <div>
              <h3 class="text-sm font-semibold text-[var(--ink)]">全矩阵 Bot 运营对比排行与健康预警</h3>
              <p class="text-[11px] text-[var(--muted)]">
                横向对比全部托管 Bot 的活跃订阅盘、近 7 天新增、留存率、规则自动应答与高流失预警（点任意行直达单 Bot 分析）
              </p>
            </div>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="!matrixAnalytics || matrixAnalytics.ranking.length === 0"
              @click="exportMatrixAnalyticsCsv"
            >
              <Download class="h-3 w-3" />
              导出排行 CSV
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="loadingMatrixAnalytics"
              @click="loadMatrixAnalytics"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loadingMatrixAnalytics }" />
              刷新
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="matrixAnalyticsOpen = false">
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div class="flex-1 space-y-4 overflow-y-auto p-5 text-xs">
          <div v-if="loadingMatrixAnalytics && !matrixAnalytics" class="py-12 text-center text-[var(--muted)]">
            正在聚合全矩阵 Bot 运营数据…
          </div>
          <template v-else-if="matrixAnalytics">
            <div class="grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-6">
              <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                <div class="text-[11px] text-[var(--muted)]">活跃托管 Bot</div>
                <div class="mt-1 text-lg font-bold text-[var(--ink)] tabular-nums">
                  {{ matrixAnalytics.active_bots }} / {{ matrixAnalytics.total_bots }}
                </div>
              </div>
              <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                <div class="text-[11px] text-[var(--muted)]">矩阵累计活跃订阅</div>
                <div class="mt-1 text-lg font-bold text-emerald-600 dark:text-emerald-400 tabular-nums">
                  {{ matrixAnalytics.active_subscribers }}
                  <span class="text-[11px] font-normal text-[var(--muted)]">({{ matrixAnalytics.avg_retention_pct }}%)</span>
                </div>
              </div>
              <div
                class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3"
                title="跨授权 Bot 按 Chat ID 去重后的真实独立活跃客户数，衡量全矩阵真实触达规模"
              >
                <div class="text-[11px] text-[var(--muted)]">去重真实独立活跃</div>
                <div class="mt-1 text-lg font-bold text-indigo-600 dark:text-indigo-400 tabular-nums">
                  {{ matrixAnalytics.unique_active_subscribers ?? matrixAnalytics.active_subscribers }}
                  <span class="text-[11px] font-normal text-[var(--muted)]">/ {{ matrixAnalytics.unique_subscribers ?? matrixAnalytics.total_subscribers }}</span>
                </div>
              </div>
              <div
                class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3"
                title="同时订阅 ≥2 个 Bot 的重合用户数与重合占比；全矩阵群发时建议开启跨 Bot 去重避免重复触达"
              >
                <div class="text-[11px] text-[var(--muted)]">跨 Bot 重合客户</div>
                <div class="mt-1 text-lg font-bold text-amber-600 dark:text-amber-400 tabular-nums">
                  {{ matrixAnalytics.overlapping_subscribers ?? 0 }}
                  <span class="text-[11px] font-normal text-[var(--muted)]">({{ matrixAnalytics.overlap_rate_pct ?? 0 }}%)</span>
                </div>
              </div>
              <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                <div class="text-[11px] text-[var(--muted)]">近 7 天矩阵新增</div>
                <div class="mt-1 text-lg font-bold text-[var(--accent)] tabular-nums">
                  +{{ matrixAnalytics.new_7d_total }}
                </div>
              </div>
              <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
                <div class="text-[11px] text-[var(--muted)]">高流失预警 Bot</div>
                <div
                  class="mt-1 text-lg font-bold tabular-nums"
                  :class="matrixAnalytics.high_churn_bots > 0 ? 'text-rose-600' : 'text-emerald-600'"
                >
                  {{ matrixAnalytics.high_churn_bots }}
                </div>
              </div>
            </div>

            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="font-semibold text-[var(--ink)]">矩阵排行榜（共 {{ sortedMatrixRanking.length }} 个 Bot）</span>
              <div class="segmented">
                <button type="button" class="segmented-btn !py-0.5 !text-[11px]" :class="matrixSortKey === 'active' ? 'segmented-btn-active' : ''" @click="matrixSortKey = 'active'">
                  按活跃订阅
                </button>
                <button type="button" class="segmented-btn !py-0.5 !text-[11px]" :class="matrixSortKey === 'new_7d' ? 'segmented-btn-active' : ''" @click="matrixSortKey = 'new_7d'">
                  按 7 日新增
                </button>
                <button type="button" class="segmented-btn !py-0.5 !text-[11px]" :class="matrixSortKey === 'retention' ? 'segmented-btn-active' : ''" @click="matrixSortKey = 'retention'">
                  按留存率
                </button>
                <button type="button" class="segmented-btn !py-0.5 !text-[11px]" :class="matrixSortKey === 'received' ? 'segmented-btn-active' : ''" @click="matrixSortKey = 'received'">
                  按收信互动
                </button>
              </div>
            </div>

            <div class="table-wrap overflow-x-auto">
              <table class="data-table">
                <thead>
                  <tr>
                    <th>Bot</th>
                    <th>运行模式</th>
                    <th class="text-right">活跃 / 总数</th>
                    <th class="text-right">留存率</th>
                    <th class="text-right">7 日新增</th>
                    <th class="text-right">收 / 发 / 规则命中</th>
                    <th>健康预警</th>
                  </tr>
                </thead>
                <tbody>
                  <tr
                    v-for="row in sortedMatrixRanking"
                    :key="row.bot_id"
                    class="cursor-pointer hover:bg-[var(--surface-alt)]"
                    @click="jumpToBotAnalyticsFromMatrix(row.bot_id)"
                  >
                    <td>
                      <div class="font-medium text-[var(--ink)]">{{ row.name }}</div>
                      <div class="mono text-[10.5px] text-[var(--accent)]">@{{ row.username || '-' }}</div>
                    </td>
                    <td>
                      <span
                        class="badge !py-0 !text-[10.5px]"
                        :class="row.mode === 'polling' ? 'badge-green' : row.mode === 'webhook' ? 'badge-blue' : 'badge-gray'"
                      >
                        {{ row.mode === 'polling' ? '长轮询' : row.mode === 'webhook' ? 'Webhook' : '待机' }}
                      </span>
                    </td>
                    <td class="text-right tabular-nums">
                      <strong class="text-[var(--ink)]">{{ row.active_subscribers }}</strong>
                      <span class="text-[var(--muted)]"> / {{ row.total_subscribers }}</span>
                    </td>
                    <td class="text-right tabular-nums font-medium" :class="row.retention_pct >= 80 ? 'text-emerald-600' : row.retention_pct >= 50 ? 'text-amber-600' : 'text-rose-600'">
                      {{ row.retention_pct }}%
                    </td>
                    <td class="text-right tabular-nums text-[var(--accent)]">+{{ row.new_7d }}</td>
                    <td class="text-right tabular-nums text-[var(--muted)]">
                      {{ row.total_received }} / {{ row.total_sent }} / {{ row.total_rule_hits }}
                    </td>
                    <td>
                      <span v-if="row.warning" class="badge badge-red !py-0 !text-[10.5px]">{{ row.warning }}</span>
                      <span v-else class="badge badge-green !py-0 !text-[10.5px]">健康</span>
                    </td>
                  </tr>
                </tbody>
              </table>
            </div>

            <!-- 跨多 Bot 高粘性重合 VIP 客户榜 -->
            <div
              v-if="matrixAnalytics.top_overlapping_customers && matrixAnalytics.top_overlapping_customers.length > 0"
              class="space-y-2 pt-1"
            >
              <div class="flex items-center justify-between gap-2">
                <span class="font-semibold text-[var(--ink)]">
                  跨多 Bot 高粘性重合活跃客户（Top {{ matrixAnalytics.top_overlapping_customers.length }}）
                </span>
                <span class="text-[11px] text-[var(--muted)]">
                  同时活跃于多个 Bot 的核心用户 · 点击直达双向客服对话
                </span>
              </div>
              <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
                <button
                  v-for="cust in matrixAnalytics.top_overlapping_customers"
                  :key="cust.chat_id"
                  type="button"
                  class="flex cursor-pointer items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-left transition hover:border-[var(--accent)] hover:bg-[var(--surface-hover)]"
                  @click="jumpToBotChatFromMatrixOverlap(cust.bot_ids[0] || '', cust.chat_id)"
                >
                  <div class="min-w-0">
                    <div class="flex items-center gap-1.5">
                      <span class="truncate font-semibold text-[var(--ink)]">{{ cust.title }}</span>
                      <span v-if="cust.username" class="mono truncate text-[10.5px] text-[var(--accent)]">
                        @{{ cust.username }}
                      </span>
                    </div>
                    <div class="mt-0.5 flex flex-wrap items-center gap-1 text-[10.5px] text-[var(--muted)]">
                      <span
                        v-for="bn in cust.bot_names.slice(0, 3)"
                        :key="bn"
                        class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10px]"
                      >
                        {{ bn }}
                      </span>
                      <span v-if="cust.bot_names.length > 3">+{{ cust.bot_names.length - 3 }}</span>
                    </div>
                  </div>
                  <div class="shrink-0 text-right">
                    <span class="badge badge-amber !py-0 !text-[10.5px] tabular-nums">
                      {{ cust.bot_count }} 个 Bot
                    </span>
                    <div v-if="cust.last_seen_at" class="mt-0.5 text-[10px] tabular-nums text-[var(--muted)]">
                      {{ cust.last_seen_at.slice(5, 16) }}
                    </div>
                  </div>
                </button>
              </div>
            </div>
          </template>
        </div>
      </div>
    </div>

    <!-- 跨 Bot 全矩阵订阅者与群组受众全局检索弹窗 -->
    <div
      v-if="matrixSubSearchOpen"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
      @click.self="matrixSubSearchOpen = false"
    >
      <div class="card flex max-h-[88vh] w-full max-w-5xl flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="flex items-center gap-2">
            <Search class="h-4 w-4 text-indigo-600" />
            <div>
              <h3 class="text-sm font-semibold text-[var(--ink)]">全矩阵跨 Bot 订阅者与群组检索中心</h3>
              <p class="text-[11px] text-[var(--muted)]">
                跨全部已授权 Bot 反查客户 @用户名 / Chat ID / 分群标签 / 推广深链，自动计算跨 Bot 去重独立受众并支持一键导出或直达私发
              </p>
            </div>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="!matrixSubSearchResult || !(matrixSubSearchResult.items?.length)"
              @click="exportMatrixSubSearchCsv"
            >
              <Download class="h-3 w-3" />
              导出命中 CSV
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="matrixSubSearchOpen = false">
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div class="space-y-3 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 px-5 py-3 text-xs">
          <div class="grid grid-cols-2 gap-2 sm:grid-cols-12">
            <input
              v-model="matrixSubSearchQuery"
              class="input !h-8 !bg-[var(--surface)] text-xs sm:col-span-4"
              placeholder="搜 @用户名 / Chat ID / 昵称 / 备注 / Bot 名…"
              @keydown.enter.prevent="runMatrixSubSearch"
            />
            <div class="sm:col-span-2">
              <AppSelect
                v-model="matrixSubSearchType"
                :options="[
                  { value: 'all', label: '全部类型' },
                  { value: 'private', label: '仅私聊' },
                  { value: 'group', label: '仅群组' },
                  { value: 'channel', label: '仅频道' },
                ]"
                size="sm"
              />
            </div>
            <div class="sm:col-span-2">
              <AppSelect
                v-model="matrixSubSearchStatus"
                :options="[
                  { value: 'all', label: '全部状态' },
                  { value: 'active', label: '仅活跃' },
                  { value: 'blocked', label: '仅拉黑/移出' },
                ]"
                size="sm"
              />
            </div>
            <input
              v-model="matrixSubSearchTag"
              maxlength="24"
              class="input !h-8 !bg-[var(--surface)] text-xs sm:col-span-2"
              placeholder="标签如 Stars付费"
              @keydown.enter.prevent="runMatrixSubSearch"
            />
            <div class="flex items-center gap-1.5 sm:col-span-2">
              <input
                v-model="matrixSubSearchCampaign"
                maxlength="64"
                class="input mono !h-8 min-w-0 flex-1 !bg-[var(--surface)] text-xs"
                placeholder="渠道"
                @keydown.enter.prevent="runMatrixSubSearch"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs shrink-0 !h-8"
                :disabled="matrixSubSearchLoading"
                @click="runMatrixSubSearch"
              >
                {{ matrixSubSearchLoading ? '检索…' : '检索' }}
              </button>
            </div>
          </div>

          <div
            v-if="matrixSubSearchResult"
            class="flex flex-wrap items-center gap-3 text-[11px] text-[var(--muted)]"
          >
            <span>
              共命中 <strong class="tabular-nums text-[var(--ink)]">{{ matrixSubSearchResult.total_matched }}</strong> 条记录
            </span>
            <span>
              跨 Bot 去重独立目标 <strong class="tabular-nums text-indigo-600 dark:text-indigo-400">{{ matrixSubSearchResult.unique_chats }}</strong>
            </span>
            <span>
              涉及 <strong class="tabular-nums text-[var(--ink)]">{{ matrixSubSearchResult.bots_matched }}</strong> 个 Bot
            </span>
            <span>
              活跃 <strong class="tabular-nums text-emerald-600">{{ matrixSubSearchResult.active_matched }}</strong> ·
              失效 <strong class="tabular-nums text-rose-600">{{ matrixSubSearchResult.blocked_matched }}</strong>
            </span>
            <span v-if="matrixSubSearchResult.total_matched > matrixSubSearchResult.returned">
              （当前展示最新 {{ matrixSubSearchResult.returned }} 条）
            </span>
          </div>
        </div>

        <div class="flex-1 overflow-y-auto p-4 text-xs">
          <div v-if="matrixSubSearchLoading && !matrixSubSearchResult" class="py-12 text-center text-[var(--muted)]">
            正在检索全矩阵受众目录…
          </div>
          <div
            v-else-if="!matrixSubSearchResult || !(matrixSubSearchResult.items?.length)"
            class="py-12 text-center text-[var(--muted)]"
          >
            当前筛选条件下暂无匹配的订阅者或群组
          </div>
          <div v-else class="overflow-x-auto rounded-[8px] border border-[var(--line-subtle)]">
            <table class="w-full text-left text-xs">
              <thead class="border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[11px] text-[var(--muted)]">
                <tr>
                  <th class="px-3 py-2 font-medium">所属 Bot</th>
                  <th class="px-3 py-2 font-medium">受众 / 群组</th>
                  <th class="px-3 py-2 font-medium">渠道与分群标签</th>
                  <th class="px-3 py-2 font-medium">状态与活跃</th>
                  <th class="px-3 py-2 text-right font-medium">操作</th>
                </tr>
              </thead>
              <tbody class="divide-y divide-[var(--line-subtle)]">
                <tr
                  v-for="hit in matrixSubSearchResult.items"
                  :key="`${hit.bot_id}_${hit.chat_id}`"
                  class="hover:bg-[var(--surface-alt)]/50"
                >
                  <td class="px-3 py-2 align-top">
                    <div class="font-medium text-[var(--ink)]">{{ hit.bot_name }}</div>
                    <div v-if="hit.bot_username" class="mono text-[10.5px] text-[var(--muted)]">@{{ hit.bot_username }}</div>
                  </td>
                  <td class="px-3 py-2 align-top">
                    <div class="flex items-center gap-1.5">
                      <span class="badge !py-0 !text-[10px]">{{ hit.chat_type }}</span>
                      <span class="font-medium text-[var(--ink)]">{{ hit.title }}</span>
                    </div>
                    <div class="mono mt-0.5 text-[10.5px] text-[var(--muted)]">
                      {{ hit.chat_id }}
                      <span v-if="hit.username"> · @{{ hit.username }}</span>
                    </div>
                    <div v-if="hit.note" class="mt-0.5 text-[10.5px] text-[var(--ink-secondary)]">
                      📝 {{ hit.note }}
                    </div>
                  </td>
                  <td class="px-3 py-2 align-top">
                    <div class="flex flex-wrap gap-1">
                      <span v-if="hit.start_param" class="badge badge-indigo !py-0 !text-[10px] mono">
                        #{{ hit.start_param }}
                      </span>
                      <span
                        v-for="tg in hit.tags || []"
                        :key="tg"
                        class="badge !py-0 !text-[10px]"
                      >
                        {{ tg }}
                      </span>
                      <span v-if="!hit.start_param && !(hit.tags || []).length" class="text-[10.5px] text-[var(--muted)]">—</span>
                    </div>
                  </td>
                  <td class="px-3 py-2 align-top">
                    <span
                      class="badge !py-0 !text-[10px]"
                      :class="hit.blocked ? 'badge-red' : 'badge-green'"
                    >
                      {{ hit.blocked ? '拉黑/失效' : '活跃' }}
                    </span>
                    <div class="mt-0.5 text-[10.5px] tabular-nums text-[var(--muted)]">
                      {{ hit.last_seen_at }}
                    </div>
                  </td>
                  <td class="px-3 py-2 text-right align-top">
                    <div class="flex justify-end gap-1">
                      <button
                        type="button"
                        class="btn btn-xs"
                        :disabled="hit.blocked"
                        @click="jumpFromMatrixSubHit(hit, 'send')"
                      >
                        发消息
                      </button>
                      <button
                        type="button"
                        class="btn btn-xs"
                        @click="jumpFromMatrixSubHit(hit, 'subscribers')"
                      >
                        看目录
                      </button>
                    </div>
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
        </div>
      </div>
    </div>

    <!-- 批量配置/清除 Bot Webhook 弹窗 -->
    <div
      v-if="batchWebhookOpen"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-xs"
      @click.self="!batchWebhookBusy && (batchWebhookOpen = false)"
    >
      <div class="w-full max-w-lg space-y-3.5 rounded-[12px] border border-[var(--line)] bg-[var(--surface)] p-5 text-xs shadow-xl">
        <div class="flex items-center justify-between gap-2">
          <div class="flex items-center gap-2 text-sm font-semibold text-[var(--ink)]">
            <Globe class="h-4 w-4 text-[var(--accent)]" />
            <span>批量配置 Webhook（已勾选 {{ checkedBotIds.size }} 个 Bot）</span>
          </div>
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            :disabled="batchWebhookBusy"
            @click="batchWebhookOpen = false"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="grid grid-cols-2 gap-2">
          <button
            type="button"
            class="rounded-[7px] border px-3 py-2 text-left transition"
            :class="
              batchWebhookMode === 'self_hosted'
                ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--ink)]'
                : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--muted)]'
            "
            @click="batchWebhookMode = 'self_hosted'"
          >
            <div class="font-semibold">一键切换自托管 HTTPS</div>
            <div class="mt-0.5 text-[11px] opacity-80">每 Bot 自动生成 48 位独立随机 Secret 并停轮询</div>
          </button>
          <button
            type="button"
            class="rounded-[7px] border px-3 py-2 text-left transition"
            :class="
              batchWebhookMode === 'delete'
                ? 'border-rose-400 bg-rose-50/70 text-rose-900 dark:border-rose-500/50 dark:bg-rose-500/10 dark:text-rose-200'
                : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--muted)]'
            "
            @click="batchWebhookMode = 'delete'"
          >
            <div class="font-semibold">批量清除 Webhook</div>
            <div class="mt-0.5 text-[11px] opacity-80">调用 deleteWebhook 释放外部/旧域名绑定</div>
          </button>
        </div>

        <div v-if="batchWebhookMode === 'self_hosted'" class="space-y-2.5">
          <div>
            <label class="mb-1 block font-medium text-[var(--ink-secondary)]">公网 HTTPS 面板访问域名</label>
            <input
              v-model="batchWebhookBaseUrl"
              class="input mono text-xs"
              placeholder="https://panel.your-domain.com"
            />
            <div class="mt-1 text-[11px] text-[var(--muted)]">
              系统将为每个 Bot 自动拼接 <span class="mono">/api/webhooks/telegram-bot/{bot_id}</span> 并配置独立验签密钥
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-4">
            <label class="inline-flex items-center gap-1.5 text-[var(--ink-secondary)]">
              <span>最大并发</span>
              <input
                v-model.number="batchWebhookMaxConn"
                type="number"
                min="1"
                max="100"
                class="input !w-16 !py-0.5 text-center tabular-nums text-xs"
              />
            </label>
            <label class="inline-flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
              <input v-model="batchWebhookDropPending" type="checkbox" class="rounded" />
              <span>丢弃积压未处理消息</span>
            </label>
          </div>
        </div>
        <div v-else class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-[11.5px] text-[var(--ink-secondary)]">
          <label class="inline-flex cursor-pointer items-center gap-1.5">
            <input v-model="batchWebhookDropPending" type="checkbox" class="rounded" />
            <span>清除 Webhook 时一并丢弃 Telegram 队列中积压的未处理更新</span>
          </label>
        </div>

        <div
          v-if="batchWebhookResults.length > 0"
          class="max-h-44 space-y-1 overflow-y-auto rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2.5 text-[11px]"
        >
          <div
            v-for="r in batchWebhookResults"
            :key="r.bot_id"
            class="flex items-center justify-between gap-2"
          >
            <span class="truncate font-medium text-[var(--ink)]">{{ r.bot_label }}</span>
            <span
              class="shrink-0"
              :class="r.ok ? 'text-emerald-600 dark:text-emerald-400' : 'text-rose-600 dark:text-rose-400'"
            >
              {{ r.ok ? '✓ 成功' : `✗ ${r.message}` }}
            </span>
          </div>
        </div>

        <div class="flex items-center justify-end gap-2 border-t border-[var(--line-subtle)] pt-3">
          <button
            type="button"
            class="btn btn-sm"
            :disabled="batchWebhookBusy"
            @click="batchWebhookOpen = false"
          >
            关闭
          </button>
          <button
            type="button"
            class="btn btn-sm"
            :class="batchWebhookMode === 'delete' ? 'btn-danger' : 'btn-primary'"
            :disabled="batchWebhookBusy"
            @click="submitBatchBotWebhook"
          >
            {{
              batchWebhookBusy
                ? '批量执行中…'
                : batchWebhookMode === 'self_hosted'
                  ? `批量切换 ${checkedBotIds.size} 个 Bot`
                  : `批量清除 ${checkedBotIds.size} 个 Bot`
            }}
          </button>
        </div>
      </div>
    </div>

    <!-- 离线高清二维码弹窗（私聊归因深链 / Stars 收款码 / Stars 包月订阅码） -->
    <div
      v-if="qrModal"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-xs"
      @click.self="qrModal = null"
    >
      <div class="w-full max-w-sm space-y-3 rounded-[12px] border border-[var(--line)] bg-[var(--surface)] p-5 shadow-xl">
        <div class="flex items-center justify-between gap-2">
          <div class="flex items-center gap-2 font-semibold text-[var(--ink)]">
            <QrCode class="h-4 w-4 text-[var(--accent)]" />
            <span>{{ qrModal.title }}</span>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" @click="qrModal = null">
            <X class="h-4 w-4" />
          </button>
        </div>
        <div
          class="mx-auto flex h-56 w-56 items-center justify-center overflow-hidden rounded-[10px] border border-[var(--line-subtle)] bg-white p-2 shadow-inner"
          v-html="qrModal.svg"
        ></div>
        <div class="mono break-all rounded-[6px] bg-[var(--surface-alt)] px-2.5 py-1.5 text-[11px] text-[var(--ink-secondary)]">
          {{ qrModal.url }}
        </div>
        <div class="flex items-center justify-end gap-2">
          <button type="button" class="btn btn-sm" @click="copyText(qrModal.url, qrModal.title)">
            <Copy class="h-3.5 w-3.5" />
            复制链接
          </button>
          <button type="button" class="btn btn-primary btn-sm" @click="downloadQrSvg">
            <Download class="h-3.5 w-3.5" />
            下载 SVG 二维码
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
