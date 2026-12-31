<script setup lang="ts">
/**
 * 账号角色矩阵视图（拉群专员 / 气氛活跃员 / 每日信息收集员）。
 *
 * 为 Telegram 账号分配清晰职责、绑定负责群组与人设风格，支持一键立即执行与每日多时段自动排班，
 * 并为每日信息收集员提供不发群的试抓与 AI 日报预览能力。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  AlertTriangle,
  BarChart3,
  CheckCircle2,
  Clock,
  Copy,
  CopyPlus,
  Download,
  ExternalLink,
  Eye,
  FileCheck2,
  Flame,
  Globe,
  History,
  Image as ImageIcon,
  MessageSquare,
  Newspaper,
  Pencil,
  Play,
  Plus,
  Power,
  Radio,
  RefreshCw,
  RotateCcw,
  Rss,
  Search,
  Send,
  ShieldAlert,
  SlidersHorizontal,
  Sparkles,
  Trash2,
  TrendingUp,
  Upload,
  UserCheck,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  accountRoleTypeMeta,
  api,
  checkTelegramHtmlTagBalance,
  countStandbyReserveAccounts,
  isAccountUnavailable,
  isTaskRunning,
  statusBadgeClass,
  type AccountRecord,
  type AccountRoleProfile,
  type AccountRoleType,
  type BroadcastTarget,
  type RoleDigestDraft,
  type RoleDigestPreviewResult,
  type RoleEngagePreviewResult,
  type RoleIntelSearchResponse,
  type RoleIntelSummarizeResponse,
  type RoleScheduleTimelineResponse,
  type RoleTimelineSlot,
  type RoleSourceHealthRecord,
  type SaveAccountRolePayload,
  type TaskRecord,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import EntityAvatar from '../components/EntityAvatar.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import { resolveRoleAvatarKind } from '../utils/avatarAssets'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshAccountRoles, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

let isUnmounted = false

const refreshing = ref(false)
const roleTypeFilter = ref<'all' | AccountRoleType>('all')
const statusFilter = ref<'all' | 'scheduled' | 'degraded' | 'disabled'>('all')
const search = ref('')
const busyRoleId = ref<string | null>(null)
const batchBusy = ref(false)
const crmLeadTags = ref<{ tag: string; count: number }[]>([])
let crmTagsLoaded = false

// Create / Edit Role Modal
const showEditor = ref(false)
const saving = ref(false)
const showTargetPicker = ref(false)
const accPickerSearch = ref('')
const accPickerTag = ref('')

interface RoleFormState {
  id: string
  name: string
  role_type: AccountRoleType
  enabled: boolean
  account_ids: string[]
  persona_prompt: string
  target_groups: BroadcastTarget[]
  remark: string
  standby_tag: string
  schedule_enabled: boolean
  schedule_time: string
  schedule_weekdays: number[]
  schedule_jitter_mins: number
  active_start: string
  active_end: string
  // Inviter
  invite_group_link: string
  invite_targets_text: string
  invite_lead_tag: string
  invite_lead_statuses: string[]
  invite_skip_already_invited: boolean
  invite_mark_lead_tag: string
  invite_multi_group_mode: 'round_robin' | 'spread' | 'first'
  invite_daily_limit: number
  invite_interval_secs: number
  invite_standby_tag: string
  invite_fallback_dm_text: string
  // Engager
  engage_use_ai: boolean
  engage_reply_to_recent: boolean
  engage_persona_pool_text: string
  engage_duo_mode: boolean
  engage_skip_if_self_last_n: number
  engage_skip_if_recent_busy_mins: number
  engage_min_silent_mins: number
  engage_scripts_text: string
  engage_reaction_emojis_text: string
  engage_reaction_probability: number
  engage_messages_per_run: number
  engage_interval_min: number
  engage_interval_max: number
  engage_context_messages: number
  // Collector
  collector_rss_text: string
  collector_web_text: string
  collector_tg_text: string
  collector_hotlist_platforms: string[]
  collector_hotlist_api_url: string
  collector_search_queries_text: string
  collector_search_engine: 'google_news' | 'bing_news' | 'tavily' | 'serper'
  collector_search_api_key: string
  collector_report_mode: 'incremental' | 'current' | 'daily'
  collector_filter_method: 'keyword' | 'ai' | 'hybrid'
  collector_ai_interests: string
  collector_ai_min_score: number
  collector_keyword_rules: string
  collector_display_mode: 'keyword' | 'platform'
  collector_show_new_section: boolean
  collector_standalone_platforms: string[]
  collector_standalone_top_n: number
  collector_keywords_text: string
  collector_exclude_keywords_text: string
  collector_rank_threshold: number
  collector_weight_rank: number
  collector_weight_frequency: number
  collector_weight_hotness: number
  collector_lookback_hours: number
  collector_max_items: number
  collector_use_ai: boolean
  collector_ai_analysis_mode: 'digest' | 'sentiment' | 'trend' | 'translate_zh'
  collector_digest_prompt: string
  collector_header_title: string
  collector_cover_image_url: string
  collector_parse_mode: 'html' | 'markdown' | 'plain'
  collector_silent: boolean
  collector_no_webpage: boolean
  collector_pin_after_send: boolean
  collector_review_mode: boolean
  collector_notify_webhook: boolean
  collector_notify_bot_id: string
  collector_notify_omni_inbox_ids: string[]
  collector_followup_role_id: string
  collector_followup_delay_secs: number
  collector_review_timeout_mins: number
  collector_review_timeout_action: 'publish' | 'discard'
}

function makeDefaultForm(roleType: AccountRoleType = 'engager'): RoleFormState {
  const isCollector = roleType === 'collector'
  const isInviter = roleType === 'inviter'
  return {
    id: '',
    name: isInviter
      ? '拉群专员 · 增长引流组'
      : isCollector
        ? '每日资讯收集员 · 行业早报'
        : '气氛活跃员 · 社区暖群组',
    role_type: roleType,
    enabled: true,
    account_ids: [],
    persona_prompt: isInviter
      ? '负责将潜在目标客户合规分批拉入核心交流群，注重频率与账号安全保护。'
      : isCollector
        ? '你是一位专业克制的行业资讯编辑，擅长从多源信息中筛选高价值动态并整理成条理清晰的中文日报。'
        : '你是一位热情友善、懂行且接地气的老群友，发言简短自然像真人聊天，偶尔抛话题带动讨论，绝不机械推销。',
    target_groups: [],
    remark: '',
    standby_tag: '',
    schedule_enabled: false,
    schedule_time: isCollector ? '09:00' : isInviter ? '10:00' : '10:00,15:00,21:00',
    schedule_weekdays: [],
    schedule_jitter_mins: isCollector ? 0 : 10,
    active_start: isCollector ? '' : '09:00',
    active_end: isCollector ? '' : '22:30',
    invite_group_link: '',
    invite_targets_text: '',
    invite_lead_tag: '',
    invite_lead_statuses: ['new', 'contacted', 'replied'],
    invite_skip_already_invited: true,
    invite_mark_lead_tag: '',
    invite_multi_group_mode: 'round_robin',
    invite_daily_limit: 12,
    invite_interval_secs: 45,
    invite_standby_tag: '',
    invite_fallback_dm_text: '',
    engage_use_ai: true,
    engage_reply_to_recent: true,
    engage_persona_pool_text: '',
    engage_duo_mode: false,
    engage_skip_if_self_last_n: 2,
    engage_skip_if_recent_busy_mins: 0,
    engage_min_silent_mins: 0,
    engage_scripts_text:
      '{大家早安|早上好呀|上午好}，今天{群里|各位}有什么新动态吗？\n刚看到讨论挺热闹的，我也来{围观|冒泡|学习}一下\n这个思路挺有意思的，{赞同|支持|确实如此} 👍',
    engage_reaction_emojis_text: '👍 🔥 ❤️ 🎉 👏 😂',
    engage_reaction_probability: 45,
    engage_messages_per_run: 2,
    engage_interval_min: 18,
    engage_interval_max: 60,
    engage_context_messages: 10,
    collector_rss_text: '',
    collector_web_text: '',
    collector_tg_text: '',
    collector_hotlist_platforms: [],
    collector_hotlist_api_url: '',
    collector_search_queries_text: '',
    collector_search_engine: 'google_news',
    collector_search_api_key: '',
    collector_report_mode: 'incremental',
    collector_filter_method: 'keyword',
    collector_ai_interests: '',
    collector_ai_min_score: 0.65,
    collector_keyword_rules: '',
    collector_display_mode: 'keyword',
    collector_show_new_section: true,
    collector_standalone_platforms: [],
    collector_standalone_top_n: 3,
    collector_keywords_text: '',
    collector_exclude_keywords_text: '广告, 推广, 抽奖, Giveaway',
    collector_rank_threshold: 5,
    collector_weight_rank: 0.6,
    collector_weight_frequency: 0.3,
    collector_weight_hotness: 0.1,
    collector_lookback_hours: 24,
    collector_max_items: 12,
    collector_use_ai: true,
    collector_ai_analysis_mode: 'digest',
    collector_digest_prompt: '',
    collector_header_title: '📰 每日精选资讯 · {{date}}',
    collector_cover_image_url: '',
    collector_parse_mode: 'html',
    collector_silent: false,
    collector_no_webpage: true,
    collector_pin_after_send: false,
    collector_review_mode: false,
    collector_notify_webhook: false,
    collector_notify_bot_id: '',
    collector_notify_omni_inbox_ids: [],
    collector_followup_role_id: '',
    collector_followup_delay_secs: 180,
    collector_review_timeout_mins: 0,
    collector_review_timeout_action: 'publish',
  }
}

const showCollectorAdvanced = ref(false)

const FALLBACK_HOTLIST_CATALOG = [
  { id: 'weibo', label: '微博热搜', category: '中文热榜' },
  { id: 'zhihu', label: '知乎热榜', category: '中文热榜' },
  { id: 'baidu', label: '百度热搜', category: '中文热榜' },
  { id: 'toutiao', label: '今日头条', category: '中文热榜' },
  { id: 'bilibili-hot-search', label: 'B站热搜', category: '中文热榜' },
  { id: 'douyin', label: '抖音热点', category: '中文热榜' },
  { id: 'thepaper', label: '澎湃热榜', category: '中文热榜' },
  { id: 'wallstreetcn-hot', label: '华尔街见闻', category: '科技财经' },
  { id: 'cls-hot', label: '财联社热门', category: '科技财经' },
  { id: '36kr', label: '36氪热榜', category: '科技财经' },
  { id: 'ithome', label: 'IT之家', category: '科技财经' },
  { id: 'juejin', label: '稀土掘金', category: '科技财经' },
  { id: 'v2ex-share', label: 'V2EX 热门', category: '海外极客' },
  { id: 'hackernews', label: 'Hacker News', category: '海外极客' },
  { id: 'github-trending-today', label: 'GitHub Trending', category: '海外极客' },
  { id: 'producthunt', label: 'Product Hunt', category: '海外极客' },
]

const hotlistCatalog = computed(() =>
  store.roleHotlistCatalog.length > 0 ? store.roleHotlistCatalog : FALLBACK_HOTLIST_CATALOG,
)

const hotlistGroupedCategories = computed(() => {
  const order: string[] = []
  const byCat = new Map<string, { id: string; label: string; category: string }[]>()
  for (const item of hotlistCatalog.value) {
    if (!byCat.has(item.category)) {
      order.push(item.category)
      byCat.set(item.category, [])
    }
    byCat.get(item.category)!.push(item)
  }
  return order.map((category) => ({ category, items: byCat.get(category) || [] }))
})

const omniNotifyOptions = computed(() => store.roleOmniNotifyInboxes || [])

function toggleHotlistPlatform(pid: string) {
  const idx = form.value.collector_hotlist_platforms.indexOf(pid)
  if (idx >= 0) form.value.collector_hotlist_platforms.splice(idx, 1)
  else if (form.value.collector_hotlist_platforms.length < 16) {
    form.value.collector_hotlist_platforms.push(pid)
  } else {
    toast('单角色最多同时勾选 16 个热榜平台', 'info')
  }
}

function applyHotlistPack(category: string | 'clear') {
  if (category === 'clear') {
    form.value.collector_hotlist_platforms = []
    return
  }
  const ids = hotlistCatalog.value.filter((x) => x.category === category).map((x) => x.id)
  form.value.collector_hotlist_platforms = Array.from(
    new Set([...form.value.collector_hotlist_platforms, ...ids]),
  ).slice(0, 16)
}

function toggleStandalonePlatform(pid: string) {
  const idx = form.value.collector_standalone_platforms.indexOf(pid)
  if (idx >= 0) form.value.collector_standalone_platforms.splice(idx, 1)
  else if (form.value.collector_standalone_platforms.length < 3) {
    form.value.collector_standalone_platforms.push(pid)
  } else {
    toast('独立大盘风向标最多选择 3 个热榜平台，防止刷屏', 'info')
  }
}

function toggleOmniNotifyInbox(id: string) {
  const idx = form.value.collector_notify_omni_inbox_ids.indexOf(id)
  if (idx >= 0) form.value.collector_notify_omni_inbox_ids.splice(idx, 1)
  else if (form.value.collector_notify_omni_inbox_ids.length < 10) {
    form.value.collector_notify_omni_inbox_ids.push(id)
  } else {
    toast('单角色最多绑定 10 个同步推送全渠道收件箱', 'info')
  }
}

function applyWeightPreset(preset: 'balanced' | 'breaking' | 'resonance') {
  if (preset === 'breaking') {
    form.value.collector_weight_rank = 0.7
    form.value.collector_weight_frequency = 0.2
    form.value.collector_weight_hotness = 0.1
  } else if (preset === 'resonance') {
    form.value.collector_weight_rank = 0.3
    form.value.collector_weight_frequency = 0.5
    form.value.collector_weight_hotness = 0.2
  } else {
    form.value.collector_weight_rank = 0.6
    form.value.collector_weight_frequency = 0.3
    form.value.collector_weight_hotness = 0.1
  }
}

function applyKeywordRuleTemplate(tpl: 'ai' | 'finance' | 'ecom') {
  if (tpl === 'ai') {
    form.value.collector_keyword_rules =
      '!抽奖\n!招聘\n\n[AI 与大模型]\nAI\n大模型\nOpenAI\nClaude\nGemini\nDeepSeek\n@6\n\n[开源与开发]\nRust\nGitHub\n开源\n+发布\n@4'
  } else if (tpl === 'finance') {
    form.value.collector_keyword_rules =
      '!广告\n!软文\n\n[宏观与市场]\n美联储\n降息\nCPI\n财报\n港股\n美股\n@5\n\n[加密与 Web3]\nBTC\nETH\nUSDT\n稳定币\nETF\n@5'
  } else {
    form.value.collector_keyword_rules =
      '!抽奖\n!代购广告\n\n[跨境与出海]\nTikTok\nShop\n亚马逊\n独立站\n出海\n跨境\n@6\n\n[社媒与增长]\nWhatsApp\nTelegram\n投放\n转化\n@4'
  }
  toast('已填充 TrendRadar 主题规则模板，可按业务词库自由增删', 'success')
}

function collectorReportModeLabel(mode?: string): string {
  if (mode === 'daily') return '当日汇总'
  if (mode === 'current') return '当前热榜'
  return '增量快讯'
}

function collectorAiModeLabel(mode?: string): string {
  if (mode === 'sentiment') return '舆情利好/利空'
  if (mode === 'trend') return '趋势共振'
  if (mode === 'translate_zh') return '外文精译'
  return '标准早报'
}

function collectorFilterMethodLabel(method?: string): string {
  if (method === 'ai') return 'AI语义筛选'
  if (method === 'hybrid') return '词法+AI精评'
  return '静态词法'
}

// 30 日历史情报归档检索 & 话题生命周期趋势 & AI 专题周报弹窗
const showIntelModal = ref(false)
const intelLoading = ref(false)
const intelQuery = ref('')
const intelRoleId = ref('')
const intelSourceKind = ref('all')
const intelTopicGroup = ref('all')
const intelDays = ref<7 | 14 | 30>(14)
const intelData = ref<RoleIntelSearchResponse | null>(null)
const intelSummarizing = ref(false)
const intelReport = ref<RoleIntelSummarizeResponse | null>(null)
const intelSaveDraftRoleId = ref('')

const collectorRolesList = computed(() =>
  store.accountRoles.filter((r) => r.role_type === 'collector'),
)

const intelMaxBucketCount = computed(() => {
  const series = intelData.value?.trend?.daily_series || []
  return Math.max(1, ...series.map((d) => d.count))
})

function intelLifecycleBadgeClass(lc?: string): string {
  if (lc === '爆发上升' || lc === '突发新热点') return 'badge-red'
  if (lc === '持续发酵' || lc === '高热趋稳') return 'badge-amber'
  if (lc === '热度回落') return 'badge-blue'
  return 'badge-gray'
}

async function openIntelModal(presetRoleId = '') {
  intelRoleId.value = presetRoleId
  intelReport.value = null
  showIntelModal.value = true
  await loadIntelArchive()
}

async function loadIntelArchive() {
  intelLoading.value = true
  try {
    const res = await api.searchRoleIntel({
      q: intelQuery.value,
      role_id: intelRoleId.value,
      source_kind: intelSourceKind.value,
      topic_group: intelTopicGroup.value,
      days: intelDays.value,
      limit: 150,
    })
    if (!isUnmounted) intelData.value = res
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '检索历史情报归档库失败', 'error')
  } finally {
    if (!isUnmounted) intelLoading.value = false
  }
}

async function runIntelSummarize() {
  if (intelSummarizing.value) return
  intelSummarizing.value = true
  try {
    const res = await api.summarizeRoleIntel({
      q: intelQuery.value.trim(),
      role_id: intelRoleId.value,
      source_kind: intelSourceKind.value === 'all' ? '' : intelSourceKind.value,
      topic_group: intelTopicGroup.value === 'all' ? '' : intelTopicGroup.value,
      days: intelDays.value,
      parse_mode: 'plain',
      save_as_draft_role_id: intelSaveDraftRoleId.value,
    })
    if (isUnmounted) return
    intelReport.value = res
    if (res.saved_draft_id) {
      await refreshAccountRoles()
      toast('专题周报已生成并存入对应收集员待审草稿箱', 'success')
    } else {
      toast(res.used_ai ? 'AI 专题情报周报已生成' : '已按结构化模板生成专题汇总', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '生成专题情报周报失败', 'error')
  } finally {
    if (!isUnmounted) intelSummarizing.value = false
  }
}

async function copyIntelReportText() {
  const txt = intelReport.value?.report_text || ''
  if (!txt) return
  try {
    await navigator.clipboard.writeText(txt)
    toast('专题周报正文已复制到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动选中文本复制', 'error')
  }
}

const form = ref<RoleFormState>(makeDefaultForm('engager'))

function roleStandbyReserve(r: AccountRoleProfile, tagRaw: string) {
  return countStandbyReserveAccounts(store.accounts, tagRaw, r.account_ids || [])
}

const formInviteStandbyReserve = computed(() =>
  countStandbyReserveAccounts(store.accounts, form.value.invite_standby_tag, form.value.account_ids || []),
)

const formGeneralStandbyReserve = computed(() =>
  countStandbyReserveAccounts(store.accounts, form.value.standby_tag, form.value.account_ids || []),
)

// Digest Preview Modal (Collector)
const previewRole = ref<AccountRoleProfile | null>(null)
const previewLoading = ref(false)
const previewError = ref('')
const previewData = ref<RoleDigestPreviewResult | null>(null)
const previewTab = ref<'digest' | 'items'>('digest')
const clearingSeen = ref(false)
let previewReqSeq = 0

// Engage AI Tone Preview Modal (Engager)
const engagePreviewRole = ref<AccountRoleProfile | null>(null)
const engagePreviewGroup = ref('')
const engagePreviewSamplesText = ref(
  '老陈：今天市场波动挺大的，大家都在关注什么方向？\n阿杰：我也在观望，看看晚点有没有新消息出来',
)
const engagePreviewLoading = ref(false)
const engagePreviewError = ref('')
const engagePreviewData = ref<RoleEngagePreviewResult | null>(null)
let engagePreviewReqSeq = 0

const engagePreviewScenarios = [
  {
    label: '行业讨论',
    lines: '老陈：今天市场波动挺大的，大家都在关注什么方向？\n阿杰：我也在观望，看看晚点有没有新消息出来',
  },
  {
    label: '新人提问',
    lines: '小雨：刚进群，请问平时大家都是用什么工具整理资料的呀？\n管理员：欢迎新人，群置顶有入门清单',
  },
  {
    label: '早安闲聊',
    lines: '大周：各位早安！新的一周开始了\n林琳：早呀，今天群里挺热闹',
  },
]

const collectorSourcePresets = [
  {
    label: '+ 科技 / AI 动态',
    rss: ['https://hnrss.org/frontpage', 'https://techcrunch.com/feed/'],
    keywords: ['AI', 'LLM', 'OpenAI', 'Cloud', 'Rust'],
  },
  {
    label: '+ 开源与开发者',
    rss: ['https://github.blog/feed/', 'https://blog.cloudflare.com/rss/'],
    keywords: ['release', 'open source', 'security', 'performance'],
  },
  {
    label: '+ Telegram 官方动态',
    tg: ['@telegram', '@durov'],
    keywords: [],
  },
]

// Pending Digest Drafts Review Modal
const showDraftsModal = ref(false)
const activeDraft = ref<RoleDigestDraft | null>(null)
const draftEditText = ref('')
const draftActionBusy = ref(false)
const draftStatusFilter = ref<'all' | 'pending'>('all')

// Source Health Detail Modal
const healthModalRole = ref<AccountRoleProfile | null>(null)
const pruningHealthSources = ref(false)
const healthModalRecords = computed(() =>
  healthModalRole.value ? store.roleSourceHealthMap[healthModalRole.value.id] || [] : [],
)
const healthModalFaultyKeys = computed(() =>
  healthModalRecords.value
    .filter((r) => r.consecutive_failures >= 2)
    .map((r) => r.source_key),
)

// Portable Role JSON Export / Import
const importExportBusy = ref(false)
const importFileInput = ref<HTMLInputElement | null>(null)

const weekdayOptions = [
  { value: 1, label: '一' },
  { value: 2, label: '二' },
  { value: 3, label: '三' },
  { value: 4, label: '四' },
  { value: 5, label: '五' },
  { value: 6, label: '六' },
  { value: 7, label: '日' },
]

function toggleWeekdayInForm(day: number) {
  const idx = form.value.schedule_weekdays.indexOf(day)
  if (idx >= 0) form.value.schedule_weekdays.splice(idx, 1)
  else form.value.schedule_weekdays.push(day)
}

function formatWeekdaysSummary(days?: number[]): string {
  const unique = Array.from(
    new Set((days || []).filter((d) => Number.isInteger(d) && d >= 1 && d <= 7)),
  ).sort((a, b) => a - b)
  if (unique.length === 0 || unique.length >= 7) return '每日'
  const key = unique.join(',')
  if (key === '1,2,3,4,5') return '工作日'
  if (key === '6,7') return '周末'
  const labels = '一二三四五六日'
  return `周${unique.map((d) => labels[d - 1]).join('')}`
}

function openSourceHealthModal(r: AccountRoleProfile) {
  healthModalRole.value = r
}

function editRoleFromHealthModal() {
  const r = healthModalRole.value
  healthModalRole.value = null
  if (r) openEditModal(r)
}

async function pruneSourcesFromHealthModal(keysToRemove: string[]) {
  const r = healthModalRole.value
  if (!r || pruningHealthSources.value || keysToRemove.length === 0) return
  const dropSet = new Set(keysToRemove.map((k) => k.trim().toLowerCase()).filter(Boolean))
  const nextRss = (r.collector_rss_urls || []).filter((u) => !dropSet.has(u.trim().toLowerCase()))
  const nextWeb = (r.collector_web_urls || []).filter((u) => !dropSet.has(u.trim().toLowerCase()))
  const nextTg = (r.collector_tg_channels || []).filter((u) => !dropSet.has(u.trim().toLowerCase()))
  const nextHotlist = (r.collector_hotlist_platforms || []).filter(
    (u) => !dropSet.has(u.trim().toLowerCase()),
  )
  const nextStandalone = (r.collector_standalone_platforms || []).filter(
    (u) => !dropSet.has(u.trim().toLowerCase()),
  )
  const nextSearch = (r.collector_search_queries || []).filter(
    (u) => !dropSet.has(u.trim().toLowerCase()),
  )
  if (
    nextRss.length +
      nextWeb.length +
      nextTg.length +
      nextHotlist.length +
      nextStandalone.length +
      nextSearch.length ===
    0
  ) {
    return toast('剔除后该收集员将无任何剩余信息源，请点击「去编辑信息源」替换为新源后再保存', 'error')
  }
  const removedCount =
    (r.collector_rss_urls?.length || 0) +
    (r.collector_web_urls?.length || 0) +
    (r.collector_tg_channels?.length || 0) +
    (r.collector_hotlist_platforms?.length || 0) +
    (r.collector_standalone_platforms?.length || 0) +
    (r.collector_search_queries?.length || 0) -
    (nextRss.length +
      nextWeb.length +
      nextTg.length +
      nextHotlist.length +
      nextStandalone.length +
      nextSearch.length)
  if (removedCount <= 0) {
    return toast('该异常源已不在当前角色配置中', 'info')
  }
  const ok = await askConfirm({
    title: '剔除异常采集信息源',
    message: `确定从收集员「${r.name}」中移除这 ${removedCount} 个异常源并同步清除其历史报错预警？`,
    confirmText: `确认剔除 (${removedCount})`,
    danger: true,
  })
  if (!ok || isUnmounted) return
  pruningHealthSources.value = true
  try {
    await api.saveAccountRole({
      id: r.id,
      name: r.name,
      role_type: r.role_type,
      enabled: r.enabled,
      account_ids: r.account_ids,
      persona_prompt: r.persona_prompt,
      target_groups: r.target_groups,
      remark: r.remark,
      standby_tag: r.standby_tag,
      schedule_enabled: r.schedule_enabled,
      schedule_time: r.schedule_time,
      schedule_weekdays: r.schedule_weekdays,
      schedule_jitter_mins: r.schedule_jitter_mins,
      active_start: r.active_start,
      active_end: r.active_end,
      collector_rss_urls: nextRss,
      collector_web_urls: nextWeb,
      collector_tg_channels: nextTg,
      collector_hotlist_platforms: nextHotlist,
      collector_hotlist_api_url: r.collector_hotlist_api_url,
      collector_search_queries: nextSearch,
      collector_search_engine: r.collector_search_engine,
      collector_search_api_key: r.collector_search_api_key,
      collector_report_mode: r.collector_report_mode,
      collector_filter_method: r.collector_filter_method,
      collector_ai_interests: r.collector_ai_interests,
      collector_ai_min_score: r.collector_ai_min_score,
      collector_keyword_rules: r.collector_keyword_rules,
      collector_display_mode: r.collector_display_mode,
      collector_show_new_section: r.collector_show_new_section,
      collector_standalone_platforms: nextStandalone,
      collector_standalone_top_n: r.collector_standalone_top_n,
      collector_keywords: r.collector_keywords,
      collector_exclude_keywords: r.collector_exclude_keywords,
      collector_rank_threshold: r.collector_rank_threshold,
      collector_weight_rank: r.collector_weight_rank,
      collector_weight_frequency: r.collector_weight_frequency,
      collector_weight_hotness: r.collector_weight_hotness,
      collector_lookback_hours: r.collector_lookback_hours,
      collector_max_items: r.collector_max_items,
      collector_use_ai: r.collector_use_ai,
      collector_ai_analysis_mode: r.collector_ai_analysis_mode,
      collector_digest_prompt: r.collector_digest_prompt,
      collector_header_title: r.collector_header_title,
      collector_cover_image_url: r.collector_cover_image_url,
      collector_parse_mode: r.collector_parse_mode,
      collector_silent: r.collector_silent,
      collector_no_webpage: r.collector_no_webpage,
      collector_pin_after_send: r.collector_pin_after_send,
      collector_review_mode: r.collector_review_mode,
      collector_notify_webhook: r.collector_notify_webhook,
      collector_notify_bot_id: r.collector_notify_bot_id,
      collector_notify_omni_inbox_ids: r.collector_notify_omni_inbox_ids,
      collector_followup_role_id: r.collector_followup_role_id,
      collector_followup_delay_secs: r.collector_followup_delay_secs,
      collector_review_timeout_mins: r.collector_review_timeout_mins,
      collector_review_timeout_action: r.collector_review_timeout_action,
    })
    if (isUnmounted) return
    await refreshAccountRoles()
    const fresh = store.accountRoles.find((x) => x.id === r.id) || null
    healthModalRole.value = fresh
    toast(`已从「${r.name}」剔除 ${removedCount} 个异常信息源`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '剔除异常源失败', 'error')
  } finally {
    if (!isUnmounted) pruningHealthSources.value = false
  }
}

async function exportRolesJson() {
  if (importExportBusy.value) return
  importExportBusy.value = true
  try {
    const res = await api.exportAccountRoles()
    if (isUnmounted) return
    const blob = new Blob([JSON.stringify(res, null, 2)], { type: 'application/json;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    const day = new Date().toISOString().slice(0, 10)
    a.href = url
    a.download = `tg-account-roles-${day}.json`
    document.body.appendChild(a)
    a.click()
    a.remove()
    URL.revokeObjectURL(url)
    toast(`已导出 ${res.count} 套账号角色配置`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导出角色配置失败', 'error')
  } finally {
    if (!isUnmounted) importExportBusy.value = false
  }
}

function triggerImportRoles() {
  if (importExportBusy.value) return
  importFileInput.value?.click()
}

async function onImportRolesFileSelected(ev: Event) {
  const input = ev.target as HTMLInputElement | null
  const file = input?.files?.[0]
  if (input) input.value = ''
  if (!file || importExportBusy.value) return
  importExportBusy.value = true
  try {
    const rawText = await file.text()
    const parsed = JSON.parse(rawText)
    const roles: SaveAccountRolePayload[] = Array.isArray(parsed)
      ? parsed
      : Array.isArray(parsed?.roles)
        ? parsed.roles
        : []
    if (roles.length === 0) {
      return toast('JSON 文件中未找到可导入的角色配置数组（roles）', 'error')
    }
    const healthyAcc = store.accounts.find((a) => !isAccountUnavailable(a.status)) || store.accounts[0]
    const fallbackIds = healthyAcc ? [healthyAcc.id] : []
    const res = await api.importAccountRoles(roles, fallbackIds)
    if (isUnmounted) return
    await refreshAccountRoles()
    if (res.imported > 0) {
      const skipNote = res.skipped > 0 ? `，跳过 ${res.skipped} 套` : ''
      toast(`已导入 ${res.imported} 套账号角色（定时已默认暂停）${skipNote}`, 'success')
    } else {
      const reason = res.errors?.[0] ? `：${res.errors[0]}` : ''
      toast(`未能导入任何角色方案${reason}`, 'error')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '解析或导入角色 JSON 失败', 'error')
  } finally {
    if (!isUnmounted) importExportBusy.value = false
  }
}

const pendingDrafts = computed(() =>
  (store.roleDigestDrafts || []).filter((d) => d.status === 'pending'),
)
const processedDraftsCount = computed(() =>
  (store.roleDigestDrafts || []).filter((d) => d.status !== 'pending').length,
)
const filteredDrafts = computed(() =>
  draftStatusFilter.value === 'pending'
    ? pendingDrafts.value
    : store.roleDigestDrafts || [],
)
const draftEditUtf16Len = computed(() => draftEditText.value.trim().length)
const draftEstimatedChunks = computed(() =>
  Math.max(1, Math.ceil(Math.max(1, draftEditUtf16Len.value) / 3900)),
)
const draftEditHtmlWarning = computed(() => {
  const pm = (activeDraft.value?.parse_mode || '').toLowerCase()
  return pm === 'html' ? checkTelegramHtmlTagBalance(draftEditText.value) : ''
})

const crmLeadStatusChoices = [
  { value: 'new', label: '新线索' },
  { value: 'contacted', label: '已触达' },
  { value: 'replied', label: '已回复' },
  { value: 'converted', label: '已转化' },
]

const botNotifyOptions = computed(() => [
  { value: '', label: '不联动托管 Bot（仅发目标群）' },
  ...(store.managedBots || []).map((b) => ({
    value: b.id,
    label: `${b.name}${b.username ? ` (@${b.username})` : ''} · ${b.active_subscriber_count ?? 0} 活跃订阅`,
  })),
])

const engagerChainOptions = computed(() => [
  { value: '', label: '不联动气氛活跃员（仅发早报）' },
  ...(store.accountRoles || [])
    .filter((r) => r.role_type === 'engager' && r.id !== form.value.id)
    .map((r) => ({
      value: r.id,
      label: `${r.name}${r.enabled ? '' : '（已停用）'} · ${r.account_ids.length}号`,
    })),
])

function failingSourcesForRole(roleId: string): RoleSourceHealthRecord[] {
  return (store.roleSourceHealthMap[roleId] || []).filter((s) => s.consecutive_failures >= 2)
}

function toggleLeadStatusInForm(st: string) {
  const idx = form.value.invite_lead_statuses.indexOf(st)
  if (idx >= 0) form.value.invite_lead_statuses.splice(idx, 1)
  else form.value.invite_lead_statuses.push(st)
}

function fillDefaultSubPersonas() {
  form.value.engage_persona_pool_text = [
    '刚入群不久的好奇新人，喜欢围绕大家讨论的细节提简短实在的问题，语气真诚谦逊',
    '行业干货老手，习惯用一两句简洁实战心得补充观点，不啰嗦不说教',
    '热心捧哏老群友，擅长自然附和、顺着聊两句生活化感受带动气氛',
  ].join('\n')
}

function openDraftsReview(draft?: RoleDigestDraft) {
  const target = draft || pendingDrafts.value[0] || store.roleDigestDrafts[0] || null
  activeDraft.value = target
  draftEditText.value = target?.digest_text || ''
  showDraftsModal.value = true
}

function selectDraftInModal(d: RoleDigestDraft) {
  activeDraft.value = d
  draftEditText.value = d.digest_text || ''
}

async function publishActiveDraft() {
  const d = activeDraft.value
  if (!d || draftActionBusy.value) return
  if (!draftEditText.value.trim()) return toast('日报正文不能为空', 'error')
  draftActionBusy.value = true
  try {
    const res = await api.publishRoleDigestDraft(d.id, draftEditText.value)
    if (isUnmounted) return
    await refreshAccountRoles()
    const nextPending = pendingDrafts.value.find((x) => x.id !== d.id) || pendingDrafts.value[0] || null
    if (nextPending) {
      activeDraft.value = nextPending
      draftEditText.value = nextPending.digest_text || ''
      toast(`已启动发布任务「${res.task.name}」，已自动切至下一份待审草稿`, 'success')
    } else {
      showDraftsModal.value = false
      activeDraft.value = null
      toast(`已批准草稿并启动发布任务：${res.task.name}`, 'success')
      store.detailTaskId = res.task.id
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '发布日报草稿失败', 'error')
  } finally {
    if (!isUnmounted) draftActionBusy.value = false
  }
}

async function copyActiveDraftText() {
  const txt = draftEditText.value.trim()
  if (!txt) return
  try {
    await navigator.clipboard.writeText(txt)
    toast('已复制当前日报草稿正文', 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

function reuseActiveDraftInBroadcast() {
  const d = activeDraft.value
  const txt = (draftEditText.value || d?.digest_text || '').trim()
  if (!d || !txt) return toast('当前日报草稿正文为空，无法带入群发', 'info')
  store.broadcastDraftText = txt
  store.broadcastDraftParseMode =
    d.parse_mode === 'html' || d.parse_mode === 'markdown' ? d.parse_mode : 'plain'
  if (Array.isArray(d.target_groups) && d.target_groups.length > 0) {
    store.broadcastDraftTargets = d.target_groups.map((t) => ({ ...t }))
  }
  showDraftsModal.value = false
  emit('navigate', 'broadcast')
}

async function clearProcessedDrafts() {
  if (draftActionBusy.value || processedDraftsCount.value === 0) return
  const ok = await askConfirm({
    title: '清理已处理历史草稿',
    message: `确定清理全部 ${processedDraftsCount.value} 份已发布/已丢弃的历史日报草稿？（所有「待审」草稿将完整保留）`,
    confirmText: `确认清理 (${processedDraftsCount.value})`,
  })
  if (!ok || isUnmounted) return
  draftActionBusy.value = true
  try {
    const res = await api.clearProcessedRoleDigestDrafts()
    if (isUnmounted) return
    await refreshAccountRoles()
    if (activeDraft.value && activeDraft.value.status !== 'pending') {
      const next = pendingDrafts.value[0] || store.roleDigestDrafts[0] || null
      activeDraft.value = next
      draftEditText.value = next?.digest_text || ''
    }
    toast(`已清理 ${res.cleared} 份历史日报草稿`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清理历史草稿失败', 'error')
  } finally {
    if (!isUnmounted) draftActionBusy.value = false
  }
}

async function discardActiveDraft() {
  const d = activeDraft.value
  if (!d || draftActionBusy.value) return
  const ok = await askConfirm({
    title: '丢弃待审日报草稿',
    message: `确定删除角色「${d.role_name}」的这份日报草稿？删除后不会发送到任何群组。`,
    confirmText: '确认丢弃',
    danger: true,
  })
  if (!ok || isUnmounted) return
  draftActionBusy.value = true
  try {
    await api.deleteRoleDigestDraft(d.id)
    if (isUnmounted) return
    await refreshAccountRoles()
    const next = pendingDrafts.value[0] || null
    activeDraft.value = next
    draftEditText.value = next?.digest_text || ''
    if (!next) showDraftsModal.value = false
    toast('已丢弃该份日报草稿', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '丢弃草稿失败', 'error')
  } finally {
    if (!isUnmounted) draftActionBusy.value = false
  }
}

async function clearDigestSeenOnCard(r: AccountRoleProfile) {
  if (busyRoleId.value) return
  const cnt = store.roleDigestSeenCounts[r.id] || 0
  const ok = await askConfirm({
    title: '清空资讯去重指纹账本',
    message: `确定清空「${r.name}」近 7 天记录的 ${cnt} 篇已发布资讯去重指纹？清空后再次运行或预览将允许重新抓取并整理近期已发过的条目。`,
    confirmText: '确认清空',
  })
  if (!ok || isUnmounted) return
  busyRoleId.value = r.id
  try {
    const res = await api.clearRoleDigestSeen(r.id)
    if (isUnmounted) return
    await refreshAccountRoles()
    toast(`已清空 ${res.cleared} 条资讯去重指纹记录`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空资讯去重记录失败', 'error')
  } finally {
    if (!isUnmounted) busyRoleId.value = null
  }
}

/** 计算待审草稿的超时兜底提示（如「12-27 10:30 自动发布」），无兜底策略时返回空串。 */
function draftAutoDeadline(d: RoleDigestDraft): string {
  if (d.status !== 'pending' || d.auto_action_at) return ''
  const role = store.accountRoles.find((r) => r.id === d.role_id)
  const mins = role?.collector_review_mode ? role.collector_review_timeout_mins || 0 : 0
  if (!role || mins <= 0) return ''
  const created = new Date(d.created_at.replace(' ', 'T'))
  if (Number.isNaN(created.getTime())) return ''
  const deadline = new Date(created.getTime() + mins * 60_000)
  const pad = (n: number) => String(n).padStart(2, '0')
  const label = `${pad(deadline.getMonth() + 1)}-${pad(deadline.getDate())} ${pad(deadline.getHours())}:${pad(deadline.getMinutes())}`
  const verb = role.collector_review_timeout_action === 'discard' ? '自动作废' : '自动发布'
  return deadline.getTime() <= Date.now() ? `已到期，等待调度${verb}` : `${label} 前未审将${verb}`
}

function handoffMissingGroupsToJoin(r: AccountRoleProfile) {
  const gaps = store.roleMembershipGaps[r.id] || []
  if (gaps.length === 0) return
  const missingAccIds = Array.from(new Set(gaps.map((g) => g.account_id)))
  const publicLinks = Array.from(
    new Set(
      gaps
        .map((g) => (g.username || '').trim().replace(/^@+/, ''))
        .filter(Boolean)
        .map((u) => `https://t.me/${u}`),
    ),
  )
  const privateTitles = Array.from(
    new Set(
      gaps
        .filter((g) => !(g.username || '').trim())
        .map((g) => g.group_title || String(g.group_id)),
    ),
  )
  store.preselectedAccounts = { target: 'join', ids: missingAccIds }
  store.joinOpenTab = 'join'
  if (publicLinks.length > 0) {
    store.joinGroupsDraftLinks = publicLinks.join('\n')
  }
  if (privateTitles.length > 0 && publicLinks.length === 0) {
    toast(
      `已带入 ${missingAccIds.length} 个缺群账号；缺失群组为私有群（${privateTitles.slice(0, 3).join('、')}），请粘贴邀请链接后加群`,
      'info',
    )
  } else if (privateTitles.length > 0) {
    toast(
      `已带入 ${missingAccIds.length} 个账号与 ${publicLinks.length} 条公开群链接（另有 ${privateTitles.length} 个私有群需手动补邀请链接）`,
      'info',
    )
  } else {
    toast(`已带入 ${missingAccIds.length} 个缺群账号与 ${publicLinks.length} 条目标群链接至批量加群`, 'success')
  }
  emit('navigate', 'join')
}

async function clearWriteBlocksOnCard(r: AccountRoleProfile) {
  if (busyRoleId.value) return
  const rows = store.roleEngageWriteBlocks[r.id] || []
  const preview = rows
    .slice(0, 6)
    .map((b) => `· ${b.account_label} @ ${b.group_title || b.group_id}（${b.blocked_at}）：${b.reason}`)
    .join('\n')
  const more = rows.length > 6 ? `\n…等共 ${rows.length} 条` : ''
  const ok = await askConfirm({
    title: '解除禁言跳过记录',
    message: `以下「账号 × 群」组合近 7 天发言被拒（禁言 / 封禁 / 无权限），活跃员正自动跳过：\n${preview}${more}\n\n确认已在群内解禁后再解除，否则下次运行会再次失败并重新记入。`,
    confirmText: '确认解除',
  })
  if (!ok || isUnmounted) return
  busyRoleId.value = r.id
  try {
    const res = await api.clearRoleWriteBlocks(r.id)
    if (isUnmounted) return
    await refreshAccountRoles()
    toast(`已解除 ${res.cleared} 条禁言跳过记录`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '解除禁言记录失败', 'error')
  } finally {
    if (!isUnmounted) busyRoleId.value = null
  }
}

async function clearEngageMemoryOnCard(r: AccountRoleProfile) {
  if (busyRoleId.value) return
  const cnt = store.roleEngageMemoryCounts[r.id] || 0
  const ok = await askConfirm({
    title: '清空活跃发言防复读记忆',
    message: `确定清空「${r.name}」近 5 天在各目标群记录的 ${cnt} 条发言指纹？清空后话术池与 AI 将不再规避这些近期说过的句子，可能出现同群复读。`,
    confirmText: '确认清空',
  })
  if (!ok || isUnmounted) return
  busyRoleId.value = r.id
  try {
    const res = await api.clearRoleEngageMemory(r.id)
    if (isUnmounted) return
    await refreshAccountRoles()
    toast(`已清空 ${res.cleared} 条发言防复读记忆`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空发言记忆失败', 'error')
  } finally {
    if (!isUnmounted) busyRoleId.value = null
  }
}

async function clearInviteLedger(r: AccountRoleProfile) {
  if (busyRoleId.value) return
  const cnt = store.roleInviteLedgerCounts[r.id] || 0
  const ok = await askConfirm({
    title: '清空拉群去重账本',
    message: `确定清空「${r.name}」近 30 天记录的 ${cnt} 条已邀请/隐私拒绝去重名单？清空后再次运行将重新尝试名单中的用户。`,
    confirmText: '确认清空',
  })
  if (!ok || isUnmounted) return
  busyRoleId.value = r.id
  try {
    const res = await api.clearRoleInviteLedger(r.id)
    if (isUnmounted) return
    await refreshAccountRoles()
    toast(`已清空 ${res.cleared} 条拉群去重记录`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空拉群去重记录失败', 'error')
  } finally {
    if (!isUnmounted) busyRoleId.value = null
  }
}

useEscapeKey(
  () =>
    Boolean(
      (showEditor.value && !showTargetPicker.value) ||
        previewRole.value ||
        engagePreviewRole.value ||
        showDraftsModal.value ||
        showIntelModal.value ||
        healthModalRole.value,
    ),
  () => {
    if (healthModalRole.value) {
      healthModalRole.value = null
    } else if (showIntelModal.value && !intelSummarizing.value) {
      showIntelModal.value = false
    } else if (showDraftsModal.value && !draftActionBusy.value) {
      showDraftsModal.value = false
    } else if (engagePreviewRole.value && !engagePreviewLoading.value) {
      closeEngagePreview()
    } else if (previewRole.value && !previewLoading.value && !clearingSeen.value) {
      closePreviewModal()
    } else if (showEditor.value && !showTargetPicker.value && !saving.value) {
      showEditor.value = false
    }
  },
)

const accountById = computed(() => {
  const m = new Map<string, AccountRecord>()
  for (const a of store.accounts) m.set(a.id, a)
  return m
})

const allAccountTags = computed(() => {
  const s = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      const clean = t.trim()
      if (clean) s.add(clean)
    }
  }
  return Array.from(s).sort()
})

const pickerAccounts = computed(() => {
  const q = accPickerSearch.value.trim().toLowerCase()
  const tag = accPickerTag.value.trim().toLowerCase()
  return store.accounts.filter((a) => {
    if (tag && !(a.tags || []).some((t) => t.trim().toLowerCase() === tag)) return false
    if (!q) return true
    return (
      a.phone.toLowerCase().includes(q) ||
      a.name.toLowerCase().includes(q) ||
      a.username.toLowerCase().includes(q) ||
      a.remark.toLowerCase().includes(q)
    )
  })
})

const runningTaskByRoleId = computed(() => {
  const m = new Map<string, TaskRecord>()
  for (const t of store.tasks) {
    if (!isTaskRunning(t.status)) continue
    const rid = typeof t.config?.role_id === 'string' ? t.config.role_id : ''
    if (rid && !m.has(rid)) m.set(rid, t)
  }
  return m
})

const latestTaskByRoleId = computed(() => {
  const m = new Map<string, TaskRecord>()
  for (const t of store.tasks) {
    const rid = typeof t.config?.role_id === 'string' ? t.config.role_id : ''
    if (!rid) continue
    const prev = m.get(rid)
    if (!prev || (t.created_at || '') > (prev.created_at || '')) {
      m.set(rid, t)
    }
  }
  return m
})

function isRoleCurrentlyRunning(roleId: string): boolean {
  return runningTaskByRoleId.value.has(roleId) || store.runningRoleIds.includes(roleId)
}

const kpi = computed(() => {
  const roles = store.accountRoles
  let inviter = 0
  let engager = 0
  let collector = 0
  let scheduled = 0
  for (const r of roles) {
    if (r.role_type === 'inviter') inviter++
    else if (r.role_type === 'engager') engager++
    else if (r.role_type === 'collector') collector++
    if (r.enabled && r.schedule_enabled) scheduled++
  }
  return { total: roles.length, inviter, engager, collector, scheduled }
})

function isRoleDegraded(r: AccountRoleProfile): boolean {
  if (!r.enabled) return false
  const hasHealthyAcc = r.account_ids.some((aid) => {
    const acc = accountById.value.get(aid)
    return Boolean(acc && !isAccountUnavailable(acc.status))
  })
  if (!hasHealthyAcc) return true
  if (r.target_groups.length === 0 && !(r.role_type === 'inviter' && r.invite_group_link.trim())) {
    return true
  }
  if (r.role_type === 'collector' && failingSourcesForRole(r.id).length > 0) {
    return true
  }
  if (r.role_type === 'engager' && (store.roleEngageWriteBlocks[r.id] || []).length > 0) {
    return true
  }
  return false
}

const degradedRolesCount = computed(() =>
  store.accountRoles.filter((r) => isRoleDegraded(r)).length,
)

const filteredRoles = computed(() => {
  const q = search.value.trim().toLowerCase()
  return store.accountRoles.filter((r) => {
    if (roleTypeFilter.value !== 'all' && r.role_type !== roleTypeFilter.value) return false
    if (statusFilter.value === 'scheduled' && !(r.enabled && r.schedule_enabled)) return false
    if (statusFilter.value === 'degraded' && !isRoleDegraded(r)) return false
    if (statusFilter.value === 'disabled' && r.enabled) return false
    if (!q) return true
    if (r.name.toLowerCase().includes(q)) return true
    if (r.remark.toLowerCase().includes(q)) return true
    if (r.persona_prompt.toLowerCase().includes(q)) return true
    if (r.invite_group_link.toLowerCase().includes(q)) return true
    if (r.target_groups.some((g) => g.group_title.toLowerCase().includes(q))) return true
    if (
      r.account_ids.some((aid) => {
        const acc = accountById.value.get(aid)
        if (!acc) return false
        return (
          acc.phone.toLowerCase().includes(q) ||
          acc.remark.toLowerCase().includes(q) ||
          acc.name.toLowerCase().includes(q)
        )
      })
    ) {
      return true
    }
    return false
  })
})

const hasGlobalAiConfigured = computed(() =>
  Boolean(store.settings?.translate_api_key_set && store.settings?.translate_base_url?.trim()),
)

const roleTypeOptions: {
  value: AccountRoleType
  title: string
  subtitle: string
  badge: string
}[] = [
  {
    value: 'inviter',
    title: '拉群专员',
    subtitle: '按 @名单或 CRM 线索标签把目标用户分批拉入指定群组',
    badge: '增长拉新',
  },
  {
    value: 'engager',
    title: '气氛活跃员',
    subtitle: 'AI 上下文拟人接话 + 话术池 + Emoji 表态多号错峰暖群',
    badge: '社群暖场',
  },
  {
    value: 'collector',
    title: '每日信息收集员',
    subtitle: '聚合 RSS / 网页 / TG 频道资讯，AI 编排日报定时发群',
    badge: '情报简报',
  },
]

const personaPresets = computed(() => {
  if (form.value.role_type === 'inviter') {
    return [
      {
        label: '稳健拉新专员',
        text: '负责将高意向潜在客户稳健拉入核心交流群，严格遵守每日限额与冷却间隔。',
      },
      {
        label: '老客社群邀约',
        text: '面向已建档的 CRM 活跃线索定期拉群汇总，保持稳定转化节奏。',
      },
    ]
  }
  if (form.value.role_type === 'collector') {
    return [
      {
        label: '行业早报主编',
        text: '你是一位专业克制的行业资讯主编，提炼关键事实、标注信息来源并按板块清晰排版，杜绝标题党。',
      },
      {
        label: '跨境 / Web3 情报员',
        text: '聚焦核心政策、市场异动、工具更新与重大公告，用简明中文要点汇总高价值一手动态。',
      },
      {
        label: '轻松社群早茶播报',
        text: '语气轻松友好像社区管家，用 3-5 分钟能读完的精华要点整理今日热门资讯，并在末尾抛一个互动小问题。',
      },
    ]
  }
  return [
    {
      label: '热情老群友',
      text: '你是一位热情友善、懂行且接地气的老群友，发言简短自然（15-45字），顺着大家聊的话题顺口接话，绝不机械推销。',
    },
    {
      label: '好奇提问者',
      text: '你是一位爱交流的群成员，擅长针对大家刚聊的话题提出自然的小问题或分享体验感受，激发其他人参与讨论。',
    },
    {
      label: '专业干货达人',
      text: '你是一位经验丰富的业内人士，语气平易近人，擅长用一两句实用见解回应群友疑问，营造高质量讨论氛围。',
    },
  ]
})

function splitLines(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean)
}

function splitTokens(text: string): string[] {
  return text
    .split(/[\s,，、;；\r\n]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

function ensureCrmLeadTagsLoaded() {
  if (crmTagsLoaded) return
  crmTagsLoaded = true
  api
    .listLeadPool({ limit: 1 })
    .then((res) => {
      if (!isUnmounted && Array.isArray(res?.tag_counts)) {
        crmLeadTags.value = res.tag_counts
      }
    })
    .catch(() => {
      crmTagsLoaded = false
    })
}

const generatingAiScripts = ref(false)

async function generateAiEngageScripts() {
  if (generatingAiScripts.value) return
  if (!hasGlobalAiConfigured.value) {
    return toast('请先在系统设置中配置全局 OpenAI 兼容 AI 大模型接口', 'info')
  }
  generatingAiScripts.value = true
  try {
    const existing = splitLines(form.value.engage_scripts_text)
    const res = await api.generateRoleEngageScripts({
      persona: (form.value.persona_prompt || '').trim(),
      existing_scripts: existing,
      count: 8,
    })
    if (isUnmounted) return
    const merged = [...existing, ...(res.scripts || [])]
    form.value.engage_scripts_text = merged.join('\n')
    toast(`AI 已按人设扩写 ${res.scripts?.length || 0} 条不重复暖群话术并追加至话术池`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || 'AI 扩写暖群话术失败', 'error')
  } finally {
    if (!isUnmounted) generatingAiScripts.value = false
  }
}

function dedupEngageScriptsText() {
  const lines = splitLines(form.value.engage_scripts_text)
  const seen = new Set<string>()
  const unique: string[] = []
  for (const l of lines) {
    const k = l.trim().toLowerCase()
    if (!k || seen.has(k)) continue
    seen.add(k)
    unique.push(l.trim())
  }
  const removed = lines.length - unique.length
  form.value.engage_scripts_text = unique.join('\n')
  toast(removed > 0 ? `已清洗去重 ${removed} 条重复话术（保留 ${unique.length} 条）` : `话术池共 ${unique.length} 条，无重复`, 'info')
}

const engageTemplatePickId = ref('')
const engageTemplateOptions = computed(() => [
  { value: '', label: '从话术库导入…' },
  ...store.templates.map((t) => ({
    value: t.id,
    label: `${t.name} (${t.content.split(/\r?\n/).filter((l) => l.trim()).length}行)`,
  })),
])

function importEngageScriptsFromTemplate(tplId: string) {
  engageTemplatePickId.value = ''
  if (!tplId) return
  const tpl = store.templates.find((t) => t.id === tplId)
  if (!tpl) return
  const incoming = tpl.content
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean)
  if (incoming.length === 0) return toast('所选话术模板内容为空', 'info')
  const existing = splitLines(form.value.engage_scripts_text)
  const seen = new Set(existing.map((s) => s.trim().toLowerCase()))
  let added = 0
  for (const line of incoming) {
    const k = line.toLowerCase()
    if (seen.has(k)) continue
    seen.add(k)
    existing.push(line)
    added += 1
  }
  form.value.engage_scripts_text = existing.join('\n')
  toast(
    added > 0
      ? `已从话术模板「${tpl.name}」导入 ${added} 条暖群话术（累计 ${existing.length} 条）`
      : `模板「${tpl.name}」内容已全部存在于当前话术池`,
    added > 0 ? 'success' : 'info',
  )
}

const importingRelaySources = ref(false)

async function importTgSourcesFromRelayPresets() {
  if (importingRelaySources.value) return
  importingRelaySources.value = true
  try {
    const presets = await api.listRelayPresets()
    if (isUnmounted) return
    const existing = splitLines(form.value.collector_tg_text)
    const seen = new Set(existing.map((s) => s.trim().toLowerCase()))
    let added = 0
    for (const p of presets || []) {
      for (const s of p.sources || []) {
        const token = String(s.group_id || '').trim()
        if (!token || token === '0') continue
        const key = token.toLowerCase()
        if (seen.has(key)) continue
        seen.add(key)
        existing.push(token)
        added += 1
      }
    }
    if (added > 0) {
      form.value.collector_tg_text = existing.join('\n')
      toast(`已从已保存的频道搬运预设导入 ${added} 个 Telegram 监听源`, 'success')
    } else {
      toast('未在频道搬运预设中发现新的可导入源频道', 'info')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '读取频道搬运预设失败', 'error')
  } finally {
    if (!isUnmounted) importingRelaySources.value = false
  }
}

const collectorSourceDiagnostics = computed(() => {
  const checkUrls = (raw: string) => {
    const lines = splitLines(raw)
    const seen = new Set<string>()
    let dups = 0
    let invalid = 0
    for (const l of lines) {
      const k = l.toLowerCase()
      if (seen.has(k)) dups += 1
      else seen.add(k)
      if (!/^https?:\/\/\S+/i.test(l)) invalid += 1
    }
    return { dups, invalid }
  }
  const rss = checkUrls(form.value.collector_rss_text)
  const web = checkUrls(form.value.collector_web_text)
  const tgLines = splitLines(form.value.collector_tg_text)
  const tgSeen = new Set<string>()
  let tgDups = 0
  for (const l of tgLines) {
    const k = l.toLowerCase()
    if (tgSeen.has(k)) tgDups += 1
    else tgSeen.add(k)
  }
  return {
    invalidUrls: rss.invalid + web.invalid,
    dupCount: rss.dups + web.dups + tgDups,
  }
})

function cleanCollectorSources() {
  const dedupUrls = (raw: string, requireHttp: boolean) => {
    const seen = new Set<string>()
    const out: string[] = []
    for (const l of splitLines(raw)) {
      if (requireHttp && !/^https?:\/\/\S+/i.test(l)) continue
      const k = l.toLowerCase()
      if (seen.has(k)) continue
      seen.add(k)
      out.push(l)
    }
    return out.join('\n')
  }
  const before =
    splitLines(form.value.collector_rss_text).length +
    splitLines(form.value.collector_web_text).length +
    splitLines(form.value.collector_tg_text).length
  form.value.collector_rss_text = dedupUrls(form.value.collector_rss_text, true)
  form.value.collector_web_text = dedupUrls(form.value.collector_web_text, true)
  form.value.collector_tg_text = dedupUrls(form.value.collector_tg_text, false)
  const after =
    splitLines(form.value.collector_rss_text).length +
    splitLines(form.value.collector_web_text).length +
    splitLines(form.value.collector_tg_text).length
  toast(`已完成信息源清洗去重（移除 ${Math.max(0, before - after)} 条无效或重复项）`, 'success')
}

function applyCollectorPreset(preset: { rss?: string[]; tg?: string[]; keywords?: string[] }) {
  if (preset.rss?.length) {
    const existing = splitLines(form.value.collector_rss_text)
    const merged = [...new Set([...existing, ...preset.rss])]
    form.value.collector_rss_text = merged.join('\n')
  }
  if (preset.tg?.length) {
    const existing = splitLines(form.value.collector_tg_text)
    const merged = [...new Set([...existing, ...preset.tg])]
    form.value.collector_tg_text = merged.join('\n')
  }
  if (preset.keywords?.length && !form.value.collector_keywords_text.trim()) {
    form.value.collector_keywords_text = preset.keywords.join(', ')
  }
}

function openCreateModal(roleType: AccountRoleType = 'engager', presetAccountIds?: string[]) {
  const next = makeDefaultForm(roleType)
  if (presetAccountIds && presetAccountIds.length > 0) {
    next.account_ids = [...new Set(presetAccountIds)]
  }
  form.value = next
  accPickerSearch.value = ''
  accPickerTag.value = ''
  ensureCrmLeadTagsLoaded()
  showEditor.value = true
}

function openCloneModal(r: AccountRoleProfile) {
  openEditModal(r)
  form.value.id = ''
  form.value.name = `${r.name.slice(0, 56)} (副本)`
  form.value.schedule_enabled = false
}

function openEditModal(r: AccountRoleProfile) {
  ensureCrmLeadTagsLoaded()
  const rt: AccountRoleType =
    r.role_type === 'inviter' || r.role_type === 'collector' ? r.role_type : 'engager'
  const pm =
    r.collector_parse_mode === 'markdown' || r.collector_parse_mode === 'plain'
      ? r.collector_parse_mode
      : 'html'
  form.value = {
    id: r.id,
    name: r.name,
    role_type: rt,
    enabled: r.enabled,
    account_ids: [...(r.account_ids || [])],
    persona_prompt: r.persona_prompt || '',
    target_groups: (r.target_groups || []).map((t) => ({ ...t })),
    remark: r.remark || '',
    standby_tag: r.standby_tag || '',
    schedule_enabled: Boolean(r.schedule_enabled),
    schedule_time: r.schedule_time || '',
    schedule_weekdays: [...(r.schedule_weekdays || [])],
    schedule_jitter_mins: r.schedule_jitter_mins || 0,
    active_start: r.active_start || '',
    active_end: r.active_end || '',
    invite_group_link: r.invite_group_link || '',
    invite_targets_text: (r.invite_targets || []).join('\n'),
    invite_lead_tag: r.invite_lead_tag || '',
    invite_lead_statuses: [...(r.invite_lead_statuses || [])],
    invite_skip_already_invited: r.invite_skip_already_invited ?? true,
    invite_mark_lead_tag: r.invite_mark_lead_tag || '',
    invite_multi_group_mode:
      r.invite_multi_group_mode === 'first'
        ? 'first'
        : r.invite_multi_group_mode === 'spread'
          ? 'spread'
          : 'round_robin',
    invite_daily_limit: r.invite_daily_limit || 12,
    invite_interval_secs: r.invite_interval_secs || 45,
    invite_standby_tag: r.invite_standby_tag || '',
    invite_fallback_dm_text: r.invite_fallback_dm_text || '',
    engage_use_ai: r.engage_use_ai ?? true,
    engage_reply_to_recent: r.engage_reply_to_recent ?? true,
    engage_persona_pool_text: (r.engage_persona_pool || []).join('\n'),
    engage_duo_mode: Boolean(r.engage_duo_mode),
    engage_skip_if_self_last_n: r.engage_skip_if_self_last_n ?? 2,
    engage_skip_if_recent_busy_mins: r.engage_skip_if_recent_busy_mins || 0,
    engage_min_silent_mins: r.engage_min_silent_mins || 0,
    engage_scripts_text: (r.engage_scripts || []).join('\n'),
    engage_reaction_emojis_text: (r.engage_reaction_emojis || []).join(' '),
    engage_reaction_probability: r.engage_reaction_probability ?? 45,
    engage_messages_per_run: r.engage_messages_per_run || 2,
    engage_interval_min: r.engage_interval_min || 18,
    engage_interval_max: r.engage_interval_max || 60,
    engage_context_messages: r.engage_context_messages || 10,
    collector_rss_text: (r.collector_rss_urls || []).join('\n'),
    collector_web_text: (r.collector_web_urls || []).join('\n'),
    collector_tg_text: (r.collector_tg_channels || []).join('\n'),
    collector_hotlist_platforms: [...(r.collector_hotlist_platforms || [])],
    collector_hotlist_api_url: r.collector_hotlist_api_url || '',
    collector_search_queries_text: (r.collector_search_queries || []).join('\n'),
    collector_search_engine:
      r.collector_search_engine === 'bing_news'
        ? 'bing_news'
        : r.collector_search_engine === 'tavily'
          ? 'tavily'
          : r.collector_search_engine === 'serper'
            ? 'serper'
            : 'google_news',
    collector_search_api_key: r.collector_search_api_key || '',
    collector_report_mode:
      r.collector_report_mode === 'daily'
        ? 'daily'
        : r.collector_report_mode === 'current'
          ? 'current'
          : 'incremental',
    collector_filter_method:
      r.collector_filter_method === 'ai'
        ? 'ai'
        : r.collector_filter_method === 'hybrid'
          ? 'hybrid'
          : 'keyword',
    collector_ai_interests: r.collector_ai_interests || '',
    collector_ai_min_score: r.collector_ai_min_score ?? 0.65,
    collector_keyword_rules: r.collector_keyword_rules || '',
    collector_display_mode: r.collector_display_mode === 'platform' ? 'platform' : 'keyword',
    collector_show_new_section: r.collector_show_new_section ?? true,
    collector_standalone_platforms: [...(r.collector_standalone_platforms || [])],
    collector_standalone_top_n: r.collector_standalone_top_n || 3,
    collector_keywords_text: (r.collector_keywords || []).join(', '),
    collector_exclude_keywords_text: (r.collector_exclude_keywords || []).join(', '),
    collector_rank_threshold: r.collector_rank_threshold || 5,
    collector_weight_rank: r.collector_weight_rank ?? 0.6,
    collector_weight_frequency: r.collector_weight_frequency ?? 0.3,
    collector_weight_hotness: r.collector_weight_hotness ?? 0.1,
    collector_lookback_hours: r.collector_lookback_hours || 24,
    collector_max_items: r.collector_max_items || 12,
    collector_use_ai: r.collector_use_ai ?? true,
    collector_ai_analysis_mode:
      r.collector_ai_analysis_mode === 'sentiment'
        ? 'sentiment'
        : r.collector_ai_analysis_mode === 'trend'
          ? 'trend'
          : r.collector_ai_analysis_mode === 'translate_zh'
            ? 'translate_zh'
            : 'digest',
    collector_digest_prompt: r.collector_digest_prompt || '',
    collector_header_title: r.collector_header_title || '',
    collector_cover_image_url: r.collector_cover_image_url || '',
    collector_parse_mode: pm,
    collector_silent: Boolean(r.collector_silent),
    collector_no_webpage: r.collector_no_webpage ?? true,
    collector_pin_after_send: Boolean(r.collector_pin_after_send),
    collector_review_mode: Boolean(r.collector_review_mode),
    collector_notify_webhook: Boolean(r.collector_notify_webhook),
    collector_notify_bot_id: r.collector_notify_bot_id || '',
    collector_notify_omni_inbox_ids: [...(r.collector_notify_omni_inbox_ids || [])],
    collector_followup_role_id: r.collector_followup_role_id || '',
    collector_followup_delay_secs: r.collector_followup_delay_secs || 180,
    collector_review_timeout_mins: r.collector_review_timeout_mins || 0,
    collector_review_timeout_action: r.collector_review_timeout_action === 'discard' ? 'discard' : 'publish',
  }
  accPickerSearch.value = ''
  accPickerTag.value = ''
  showEditor.value = true
}

function selectRoleTypeInForm(nextType: AccountRoleType) {
  if (form.value.role_type === nextType) return
  const wasNew = !form.value.id
  form.value.role_type = nextType
  if (wasNew) {
    const defaults = makeDefaultForm(nextType)
    if (
      !form.value.name.trim() ||
      form.value.name.startsWith('拉群专员 ·') ||
      form.value.name.startsWith('气氛活跃员 ·') ||
      form.value.name.startsWith('每日资讯收集员 ·')
    ) {
      form.value.name = defaults.name
    }
    if (!form.value.schedule_time.trim()) {
      form.value.schedule_time = defaults.schedule_time
    }
  }
}

function toggleFormAccount(accountId: string) {
  const idx = form.value.account_ids.indexOf(accountId)
  if (idx >= 0) form.value.account_ids.splice(idx, 1)
  else form.value.account_ids.push(accountId)
}

function selectAllHealthyPickerAccounts() {
  const ids = pickerAccounts.value
    .filter((a) => !isAccountUnavailable(a.status))
    .map((a) => a.id)
  if (ids.length === 0) return toast('当前筛选下没有可用账号', 'info')
  form.value.account_ids = [...new Set([...form.value.account_ids, ...ids])]
}

function clearFormAccounts() {
  form.value.account_ids = []
}

function onTargetPickerConfirm(targets: BroadcastTarget[]) {
  form.value.target_groups = targets.map((t) => ({ ...t }))
  showTargetPicker.value = false
}

function removeTargetGroup(idx: number) {
  form.value.target_groups.splice(idx, 1)
}

// ---- 未来 24 小时排班时间轴（死槽位 / 撞车预警） ----
const showTimeline = ref(false)
const timelineLoading = ref(false)
const timelineData = ref<RoleScheduleTimelineResponse | null>(null)

const timelineStateMeta: Record<string, { label: string; dot: string; chip: string }> = {
  done: { label: '已执行', dot: 'bg-emerald-500', chip: 'bg-emerald-500/12 text-emerald-700 dark:text-emerald-300' },
  due: { label: '触发中', dot: 'bg-blue-500 animate-pulse', chip: 'bg-blue-500/12 text-blue-700 dark:text-blue-300' },
  pending: { label: '待执行', dot: 'bg-[var(--accent)]', chip: 'bg-[var(--accent-soft)] text-[var(--accent)]' },
  missed: { label: '已过未跑', dot: 'bg-amber-500', chip: 'bg-amber-500/12 text-amber-700 dark:text-amber-300' },
  blocked: { label: '时段外不触发', dot: 'bg-rose-500', chip: 'bg-rose-500/12 text-rose-700 dark:text-rose-300' },
}

const timelineSummaryKeys = ['done', 'pending', 'missed', 'blocked'] as const

async function loadTimeline() {
  if (timelineLoading.value) return
  timelineLoading.value = true
  try {
    const res = await api.getRoleScheduleTimeline()
    if (!isUnmounted) timelineData.value = res
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '加载排班时间轴失败', 'error')
  } finally {
    if (!isUnmounted) timelineLoading.value = false
  }
}

function toggleTimeline() {
  showTimeline.value = !showTimeline.value
  if (showTimeline.value) void loadTimeline()
}

const timelineToday = computed(() => (timelineData.value?.now || '').slice(0, 10))
const timelineNowPct = computed(() => {
  const hm = (timelineData.value?.now || '').slice(11, 16)
  const [h, m] = hm.split(':').map((x) => Number(x))
  if (!Number.isFinite(h) || !Number.isFinite(m)) return 0
  return ((h * 60 + m) / 1440) * 100
})

function hmToPct(hm: string): number {
  const [h, m] = hm.split(':').map((x) => Number(x))
  if (!Number.isFinite(h) || !Number.isFinite(m)) return 0
  return Math.min(100, Math.max(0, ((h * 60 + m) / 1440) * 100))
}

const timelineLanes = computed(() => {
  const today = timelineToday.value
  const lanes = new Map<string, { roleId: string; name: string; roleType: string; slots: RoleTimelineSlot[] }>()
  for (const s of timelineData.value?.slots || []) {
    if (s.date !== today) continue
    let lane = lanes.get(s.role_id)
    if (!lane) {
      lane = { roleId: s.role_id, name: s.role_name, roleType: s.role_type, slots: [] }
      lanes.set(s.role_id, lane)
    }
    lane.slots.push(s)
  }
  return [...lanes.values()]
})

const timelineUpcoming = computed(() => {
  const roleItems = (timelineData.value?.slots || [])
    .filter((s) => s.state === 'pending' || s.state === 'due')
    .map((s) => ({
      key: `${s.role_id}_${s.date}_${s.slot_hm}`,
      isJob: false,
      id: s.role_id,
      name: s.role_name,
      hm: s.eff_hm,
      tomorrow: s.date !== timelineToday.value,
      offset: s.offset_mins,
    }))
  const jobItems = (timelineData.value?.schedule_jobs || []).map((j) => ({
    key: `job_${j.id}`,
    isJob: true,
    id: j.id,
    name: j.name,
    hm: j.next_run_at.slice(11, 16),
    tomorrow: j.next_run_at.slice(0, 10) !== timelineToday.value,
    offset: j.offset_mins,
  }))
  return [...roleItems, ...jobItems].sort((a, b) => a.offset - b.offset).slice(0, 30)
})

function openScheduleJob(name: string) {
  store.tasksOpenSection = 'schedules'
  store.tasksSchedSearch = name
  emit('navigate', 'tasks')
}

function openCollisionTarget(id: string, name: string) {
  if (id.startsWith('job:')) {
    openScheduleJob(name.replace(/^定时计划「/, '').replace(/」$/, ''))
  } else {
    editRoleById(id)
  }
}

const timelineBlocked = computed(() => {
  const seen = new Set<string>()
  return (timelineData.value?.slots || []).filter((s) => {
    if (s.state !== 'blocked') return false
    const k = `${s.role_id}|${s.slot_hm}`
    if (seen.has(k)) return false
    seen.add(k)
    return true
  })
})

function formatOffset(mins: number): string {
  if (mins <= 0) return '现在'
  if (mins < 60) return `${mins} 分钟后`
  const h = Math.floor(mins / 60)
  const m = mins % 60
  return m ? `${h} 小时 ${m} 分后` : `${h} 小时后`
}

function editRoleById(roleId: string) {
  const r = store.accountRoles.find((x) => x.id === roleId)
  if (r) openEditModal(r)
  else toast('该角色已不存在或无权查看', 'error')
}

async function handleRefresh() {
  if (refreshing.value) return
  refreshing.value = true
  try {
    await refreshAccountRoles()
    if (showTimeline.value) void loadTimeline()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '刷新账号角色列表失败', 'error')
  } finally {
    if (!isUnmounted) refreshing.value = false
  }
}

async function submitRoleForm() {
  if (saving.value) return
  const f = form.value
  const name = f.name.trim()
  if (!name) return toast('请填写角色方案名称', 'error')
  if (f.account_ids.length === 0) return toast('请至少绑定 1 个 Telegram 执行账号', 'error')

  const inviteTargets = f.invite_targets_text
    .split(/\r?\n/)
    .flatMap((line) => {
      const trimmed = line.trim()
      if (!trimmed) return []
      // 国际手机号内部可能带空格/横杠（如 +86 138 0013 8000），按整行保留
      if (/^(\+|00|tel:|phone:)/i.test(trimmed)) return [trimmed]
      return trimmed.split(/[\s,，;；]+/).filter(Boolean)
    })
  const rssUrls = splitLines(f.collector_rss_text)
  const webUrls = splitLines(f.collector_web_text)
  const tgChannels = splitLines(f.collector_tg_text)
  const searchQueries = splitLines(f.collector_search_queries_text)

  if (f.role_type === 'inviter') {
    if (!f.invite_group_link.trim() && f.target_groups.length === 0) {
      return toast('拉群专员请选择目标群组或填写目标群链接', 'error')
    }
    if (inviteTargets.length === 0 && !f.invite_lead_tag.trim()) {
      return toast('请填写至少 1 个待拉目标（@用户名 / +手机号 / TG UID），或指定一个 CRM 线索标签', 'error')
    }
  } else if (f.role_type === 'engager') {
    if (f.target_groups.length === 0) {
      return toast('气氛活跃员请至少选择 1 个负责暖场的群组', 'error')
    }
  } else if (f.role_type === 'collector') {
    if (f.target_groups.length === 0) {
      return toast('每日信息收集员请至少选择 1 个发布日报的目标群或频道', 'error')
    }
    if (
      rssUrls.length === 0 &&
      webUrls.length === 0 &&
      tgChannels.length === 0 &&
      f.collector_hotlist_platforms.length === 0 &&
      searchQueries.length === 0 &&
      f.collector_standalone_platforms.length === 0
    ) {
      return toast('请至少配置 1 个信息来源（全网热榜 / 主动联网搜索 / RSS / 网页 / Telegram 源频道）', 'error')
    }
    if (
      searchQueries.length > 0 &&
      (f.collector_search_engine === 'tavily' || f.collector_search_engine === 'serper') &&
      !f.collector_search_api_key.trim()
    ) {
      return toast('使用 Tavily / Serper 联网搜索时请填写 API Key（免 Key 可改用 Google/Bing 新闻）', 'error')
    }
    if (
      (f.collector_filter_method === 'ai' || f.collector_filter_method === 'hybrid') &&
      !f.collector_ai_interests.trim()
    ) {
      return toast('启用 AI 语义筛选或混合筛选时，请填写自然语言「AI 兴趣画像」', 'error')
    }
  }

  if (f.schedule_enabled && !f.schedule_time.trim()) {
    return toast('开启每日定时执行时，请填写执行时间（如 09:00）', 'error')
  }
  if (Boolean(f.active_start.trim()) !== Boolean(f.active_end.trim())) {
    return toast('活跃时段需同时填写开始和结束时间（均留空表示全天生效）', 'error')
  }
  const safeEngageMin = Math.max(3, Number(f.engage_interval_min) || 18)
  const safeEngageMax = Math.max(3, Number(f.engage_interval_max) || 60)
  if (f.role_type === 'engager' && safeEngageMax < safeEngageMin) {
    return toast('暖群发言随机间隔上限不能小于下限', 'error')
  }

  const payload: SaveAccountRolePayload = {
    id: f.id || undefined,
    name,
    role_type: f.role_type,
    enabled: f.enabled,
    account_ids: [...f.account_ids],
    persona_prompt: f.persona_prompt.trim(),
    target_groups: f.target_groups.map((t) => ({ ...t })),
    remark: f.remark.trim(),
    standby_tag: f.standby_tag.trim(),
    schedule_enabled: f.schedule_enabled,
    schedule_time: f.schedule_time.trim(),
    schedule_weekdays: Array.from(new Set(f.schedule_weekdays)).sort((a, b) => a - b),
    schedule_jitter_mins: Math.max(0, Math.min(60, Number(f.schedule_jitter_mins) || 0)),
    active_start: f.active_start.trim(),
    active_end: f.active_end.trim(),
    invite_group_link: f.invite_group_link.trim(),
    invite_targets: inviteTargets,
    invite_lead_tag: f.invite_lead_tag.trim(),
    invite_lead_statuses: [...f.invite_lead_statuses],
    invite_skip_already_invited: f.invite_skip_already_invited,
    invite_mark_lead_tag: f.invite_mark_lead_tag.trim(),
    invite_multi_group_mode: f.invite_multi_group_mode,
    invite_daily_limit: Number(f.invite_daily_limit) || 12,
    invite_interval_secs: Number(f.invite_interval_secs) || 45,
    invite_standby_tag: f.invite_standby_tag.trim(),
    invite_fallback_dm_text: f.invite_fallback_dm_text.trim(),
    engage_use_ai: f.engage_use_ai,
    engage_reply_to_recent: f.engage_reply_to_recent,
    engage_persona_pool: splitLines(f.engage_persona_pool_text),
    engage_duo_mode: f.engage_duo_mode,
    engage_skip_if_self_last_n: Math.max(0, Math.min(10, Number(f.engage_skip_if_self_last_n) || 0)),
    engage_skip_if_recent_busy_mins: Math.max(0, Math.min(1440, Number(f.engage_skip_if_recent_busy_mins) || 0)),
    engage_min_silent_mins: Math.max(0, Math.min(10080, Number(f.engage_min_silent_mins) || 0)),
    engage_scripts: splitLines(f.engage_scripts_text),
    engage_reaction_emojis: splitTokens(f.engage_reaction_emojis_text),
    engage_reaction_probability: Math.max(0, Math.min(100, Number(f.engage_reaction_probability) || 0)),
    engage_messages_per_run: Math.max(1, Math.min(20, Number(f.engage_messages_per_run) || 2)),
    engage_interval_min: Math.max(5, Number(f.engage_interval_min) || 18),
    engage_interval_max: Math.max(5, Number(f.engage_interval_max) || 60),
    engage_context_messages: Math.max(1, Math.min(30, Number(f.engage_context_messages) || 10)),
    collector_rss_urls: rssUrls,
    collector_web_urls: webUrls,
    collector_tg_channels: tgChannels,
    collector_hotlist_platforms: [...f.collector_hotlist_platforms],
    collector_hotlist_api_url: f.collector_hotlist_api_url.trim(),
    collector_search_queries: searchQueries,
    collector_search_engine: f.collector_search_engine,
    collector_search_api_key: f.collector_search_api_key.trim(),
    collector_report_mode: f.collector_report_mode,
    collector_filter_method: f.collector_filter_method,
    collector_ai_interests: f.collector_ai_interests.trim(),
    collector_ai_min_score: Math.max(0, Math.min(1, Number(f.collector_ai_min_score) || 0.65)),
    collector_keyword_rules: f.collector_keyword_rules.trim(),
    collector_display_mode: f.collector_display_mode,
    collector_show_new_section: f.collector_show_new_section,
    collector_standalone_platforms: [...f.collector_standalone_platforms],
    collector_standalone_top_n: Math.max(1, Math.min(10, Math.round(Number(f.collector_standalone_top_n) || 3))),
    collector_keywords: splitTokens(f.collector_keywords_text),
    collector_exclude_keywords: splitTokens(f.collector_exclude_keywords_text),
    collector_rank_threshold: Math.max(1, Math.min(50, Math.round(Number(f.collector_rank_threshold) || 5))),
    collector_weight_rank: Math.max(0, Math.min(10, Number(f.collector_weight_rank) || 0)),
    collector_weight_frequency: Math.max(0, Math.min(10, Number(f.collector_weight_frequency) || 0)),
    collector_weight_hotness: Math.max(0, Math.min(10, Number(f.collector_weight_hotness) || 0)),
    collector_lookback_hours: Math.max(1, Math.min(168, Number(f.collector_lookback_hours) || 24)),
    collector_max_items: Math.max(1, Math.min(50, Number(f.collector_max_items) || 12)),
    collector_use_ai: f.collector_use_ai,
    collector_ai_analysis_mode: f.collector_ai_analysis_mode,
    collector_digest_prompt: f.collector_digest_prompt.trim(),
    collector_header_title: f.collector_header_title.trim(),
    collector_cover_image_url: f.collector_cover_image_url.trim(),
    collector_parse_mode: f.collector_parse_mode,
    collector_silent: f.collector_silent,
    collector_no_webpage: f.collector_no_webpage,
    collector_pin_after_send: f.collector_pin_after_send,
    collector_review_mode: f.collector_review_mode,
    collector_notify_webhook: f.collector_notify_webhook,
    collector_notify_bot_id: f.collector_notify_bot_id.trim(),
    collector_notify_omni_inbox_ids: [...f.collector_notify_omni_inbox_ids],
    collector_followup_role_id: f.collector_followup_role_id.trim(),
    collector_followup_delay_secs: Math.max(30, Math.min(1800, Number(f.collector_followup_delay_secs) || 180)),
    collector_review_timeout_mins: f.collector_review_mode
      ? Math.max(0, Math.min(2880, Math.round(Number(f.collector_review_timeout_mins) || 0)))
      : 0,
    collector_review_timeout_action: f.collector_review_timeout_action,
  }

  saving.value = true
  try {
    await api.saveAccountRole(payload)
    if (isUnmounted) return
    showEditor.value = false
    await refreshAccountRoles()
    toast(f.id ? `已更新角色「${name}」` : `已创建角色「${name}」`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存账号角色方案失败', 'error')
  } finally {
    if (!isUnmounted) saving.value = false
  }
}

async function toggleRoleFlag(
  r: AccountRoleProfile,
  field: 'enabled' | 'schedule_enabled',
) {
  if (busyRoleId.value) return
  busyRoleId.value = r.id
  try {
    const nextVal = !r[field]
    await api.toggleAccountRole(r.id, { [field]: nextVal })
    if (isUnmounted) return
    await refreshAccountRoles()
    if (field === 'enabled') {
      toast(`角色「${r.name}」已${nextVal ? '启用' : '停用'}`, 'info')
    } else {
      toast(`角色「${r.name}」每日定时已${nextVal ? '开启' : '暂停'}`, 'info')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换角色状态失败', 'error')
  } finally {
    if (!isUnmounted) busyRoleId.value = null
  }
}

async function runRoleNow(r: AccountRoleProfile) {
  if (busyRoleId.value) return
  busyRoleId.value = r.id
  try {
    const res = await api.runAccountRole(r.id)
    if (isUnmounted) return
    await refreshAccountRoles()
    toast(`已启动角色任务：${res.task.name}`, 'success')
    store.detailTaskId = res.task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动角色任务失败', 'error')
  } finally {
    if (!isUnmounted) busyRoleId.value = null
  }
}

async function deleteRole(r: AccountRoleProfile) {
  if (busyRoleId.value) return
  const ok = await askConfirm({
    title: '删除账号角色方案',
    message: `确定永久删除角色「${r.name}」（${accountRoleTypeMeta(r.role_type).label}）？该操作不会删除所绑定的 Telegram 账号本身。`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok || isUnmounted) return
  busyRoleId.value = r.id
  try {
    await api.deleteAccountRole(r.id)
    if (isUnmounted) return
    await refreshAccountRoles()
    toast(`已删除角色「${r.name}」`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除角色方案失败', 'error')
  } finally {
    if (!isUnmounted) busyRoleId.value = null
  }
}

async function openDigestPreview(r: AccountRoleProfile) {
  previewRole.value = r
  previewTab.value = 'digest'
  previewError.value = ''
  previewData.value = null
  const seq = ++previewReqSeq
  previewLoading.value = true
  try {
    const res = await api.previewRoleDigest(r.id)
    if (isUnmounted || seq !== previewReqSeq) return
    previewData.value = res
  } catch (e: any) {
    if (isUnmounted || seq !== previewReqSeq) return
    previewError.value = e?.message || '抓取信息源或生成日报预览失败'
  } finally {
    if (!isUnmounted && seq === previewReqSeq) previewLoading.value = false
  }
}

function closePreviewModal() {
  previewReqSeq += 1
  previewLoading.value = false
  previewRole.value = null
  previewData.value = null
  previewError.value = ''
}

async function copyDigestText() {
  const txt = previewData.value?.digest_text
  if (!txt) return
  try {
    await navigator.clipboard.writeText(txt)
    toast('已复制日报预览正文到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

async function runPreviewedRoleNow() {
  const r = previewRole.value
  if (!r) return
  closePreviewModal()
  await runRoleNow(r)
}

async function clearPreviewSeenHistory() {
  const r = previewRole.value
  if (!r || clearingSeen.value) return
  clearingSeen.value = true
  try {
    const res = await api.clearRoleDigestSeen(r.id)
    if (isUnmounted) return
    toast(`已清空 ${res.cleared} 条历史去重记录，正在重新预览…`, 'success')
    await openDigestPreview(r)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空去重记录失败', 'error')
  } finally {
    if (!isUnmounted) clearingSeen.value = false
  }
}

function openEngagePreview(r: AccountRoleProfile) {
  engagePreviewRole.value = r
  engagePreviewGroup.value = r.target_groups[0]?.group_title || '核心交流群'
  engagePreviewError.value = ''
  engagePreviewData.value = null
  void runEngagePreview()
}

async function runEngagePreview() {
  const r = engagePreviewRole.value
  if (!r) return
  const seq = ++engagePreviewReqSeq
  engagePreviewLoading.value = true
  engagePreviewError.value = ''
  try {
    const res = await api.previewRoleEngage(r.id, {
      group_title: engagePreviewGroup.value.trim(),
      sample_messages: splitLines(engagePreviewSamplesText.value),
    })
    if (isUnmounted || seq !== engagePreviewReqSeq) return
    engagePreviewData.value = res
  } catch (e: any) {
    if (isUnmounted || seq !== engagePreviewReqSeq) return
    engagePreviewError.value = e?.message || '生成活跃发言试听预览失败'
  } finally {
    if (!isUnmounted && seq === engagePreviewReqSeq) engagePreviewLoading.value = false
  }
}

function closeEngagePreview() {
  engagePreviewReqSeq += 1
  engagePreviewLoading.value = false
  engagePreviewRole.value = null
  engagePreviewData.value = null
  engagePreviewError.value = ''
}

async function batchToggleVisibleSchedules(enable: boolean) {
  if (batchBusy.value) return
  const targets = filteredRoles.value.filter((r) => r.schedule_enabled !== enable)
  if (targets.length === 0) {
    return toast(enable ? '当前列表中的角色定时均已开启' : '当前列表中没有处于开启状态的定时角色', 'info')
  }
  const ok = await askConfirm({
    title: enable ? '批量开启角色每日定时' : '批量暂停角色每日定时',
    message: `确定对当前筛选中的 ${targets.length} 个角色方案${enable ? '开启' : '暂停'}每日定时自动执行？（未配置定时时间的方案将自动跳过）`,
    confirmText: enable ? '批量开启' : '批量暂停',
  })
  if (!ok || isUnmounted) return
  batchBusy.value = true
  try {
    const res = await api.batchToggleAccountRoles({
      ids: targets.map((r) => r.id),
      schedule_enabled: enable,
    })
    if (isUnmounted) return
    await refreshAccountRoles()
    const skipNote = res.skipped_no_schedule > 0 ? `（跳过 ${res.skipped_no_schedule} 个未配置时间）` : ''
    toast(`已${enable ? '开启' : '暂停'} ${res.updated} 个角色的每日定时${skipNote}`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量切换定时状态失败', 'error')
  } finally {
    if (!isUnmounted) batchBusy.value = false
  }
}

function sourceKindLabel(kind: string): string {
  if (kind === 'rss') return 'RSS'
  if (kind === 'web') return '网页'
  if (kind === 'telegram') return 'TG 频道'
  if (kind === 'hotlist') return '全网热榜'
  if (kind === 'search') return '联网搜索'
  return kind || '来源'
}

function consumeDraftAccounts() {
  if (store.rolesDraftAccountIds.length > 0) {
    const ids = [...store.rolesDraftAccountIds]
    store.rolesDraftAccountIds = []
    openCreateModal('engager', ids)
  }
}

function consumeDraftInvite() {
  const payload = store.rolesDraftInvite
  if (!payload) return
  store.rolesDraftInvite = null
  const healthyIds = store.accounts
    .filter((a) => !isAccountUnavailable(a.status))
    .slice(0, 2)
    .map((a) => a.id)
  openCreateModal('inviter', healthyIds)
  if (payload.targets.length > 0) {
    form.value.invite_targets_text = payload.targets.join('\n')
  }
  if (payload.leadTag) {
    form.value.invite_lead_tag = payload.leadTag
  }
  toast(`已从 CRM 带入 ${payload.targets.length} 条高意向目标，请选择目标群组后保存`, 'info')
}

function consumeDraftTargetGroups() {
  const payload = store.rolesDraftTargetGroups
  if (!payload) return
  store.rolesDraftTargetGroups = null
  const uniqueAccIds = Array.from(
    new Set(payload.targets.map((t) => t.account_id).filter(Boolean)),
  )
  openCreateModal(payload.roleType, uniqueAccIds)
  form.value.target_groups = payload.targets.map((t) => ({ ...t }))
  const roleLabel =
    payload.roleType === 'inviter'
      ? '拉群专员'
      : payload.roleType === 'engager'
        ? '气氛活跃员'
        : '每日信息收集员'
  toast(
    `已从群组资产库带入 ${payload.targets.length} 个防撞车目标群与 ${uniqueAccIds.length} 个执行账号（${roleLabel}）`,
    'success',
  )
}

async function consumeOpenDraftsIntent() {
  if (!store.rolesOpenDrafts) return
  store.rolesOpenDrafts = false
  try {
    await refreshAccountRoles()
  } catch {
    // ignore
  }
  if (!isUnmounted) openDraftsReview()
}

function consumeRolesPresetSearch() {
  const q = store.rolesPresetSearch.trim()
  if (!q) return
  store.rolesPresetSearch = ''
  roleTypeFilter.value = 'all'
  statusFilter.value = 'all'
  search.value = q
}

function consumeRolesPresetStatus() {
  const st = store.rolesPresetStatus
  if (!st) return
  store.rolesPresetStatus = ''
  roleTypeFilter.value = 'all'
  search.value = ''
  statusFilter.value = st
}

function jumpToRoleLogs() {
  store.logsPresetFilter = { quickPreset: 'roles', autoQuery: true }
  emit('navigate', 'logs')
}

/** 近 7 日跨模块禁言/拒发账本索引 (`account_id:group_id` -> 拒发原因)，在角色编辑器中透视禁言目标群。 */
const writeBlockedTargetMap = ref<Map<string, string>>(new Map())

function loadRoleWriteBlockMap() {
  api
    .listGroupDirectory()
    .then((res) => {
      if (isUnmounted) return
      const m = new Map<string, string>()
      for (const e of res.entries || []) {
        for (const c of e.covered_accounts || []) {
          if (c.write_blocked_reason) {
            m.set(`${c.account_id}:${e.group_id}`, c.write_blocked_reason)
          }
        }
      }
      writeBlockedTargetMap.value = m
    })
    .catch(() => {})
}

function roleFormTargetWriteBlockReason(g: BroadcastTarget): string {
  if (g.account_id) {
    const direct = writeBlockedTargetMap.value.get(`${g.account_id}:${g.group_id}`)
    if (direct) return direct
  }
  const bound = form.value.account_ids || []
  if (bound.length > 0 && bound.every((aid) => writeBlockedTargetMap.value.has(`${aid}:${g.group_id}`))) {
    return writeBlockedTargetMap.value.get(`${bound[0]}:${g.group_id}`) || '全号近7日禁言'
  }
  return ''
}

const writeBlockedFormTargetGroups = computed(() =>
  (form.value.target_groups || []).filter((g) => Boolean(roleFormTargetWriteBlockReason(g))),
)

function removeWriteBlockedFormTargetGroups() {
  const before = form.value.target_groups.length
  form.value.target_groups = form.value.target_groups.filter(
    (g) => !roleFormTargetWriteBlockReason(g),
  )
  const removed = before - form.value.target_groups.length
  if (removed > 0) {
    toast(`已一键剔除 ${removed} 个命中近 7 日禁言账本的目标群`, 'success')
  }
}

function jumpToWriteBlockedDirectory() {
  store.groupDirPresetFilter = { scope: 'write_blocked' }
  showEditor.value = false
  emit('navigate', 'group_directory')
}

watch(showEditor, (open) => {
  if (open) loadRoleWriteBlockMap()
})

onMounted(() => {
  loadRoleWriteBlockMap()
  refreshAccountRoles()
    .then(() => {
      if (!isUnmounted && store.rolesOpenDrafts) void consumeOpenDraftsIntent()
    })
    .catch(() => {})
  consumeDraftAccounts()
  consumeDraftInvite()
  consumeDraftTargetGroups()
  consumeRolesPresetSearch()
  consumeRolesPresetStatus()
})

watch(
  () => store.rolesDraftAccountIds.length,
  (len) => {
    if (len > 0) consumeDraftAccounts()
  },
)

watch(
  () => store.rolesDraftInvite,
  (v) => {
    if (v) consumeDraftInvite()
  },
)

watch(
  () => store.rolesDraftTargetGroups,
  (v) => {
    if (v) consumeDraftTargetGroups()
  },
)

watch(
  () => store.rolesOpenDrafts,
  (v) => {
    if (v) void consumeOpenDraftsIntent()
  },
)

watch(
  () => store.rolesPresetSearch,
  (v) => {
    if (v) consumeRolesPresetSearch()
  },
)

watch(
  () => store.rolesPresetStatus,
  (v) => {
    if (v) consumeRolesPresetStatus()
  },
)

onBeforeUnmount(() => {
  isUnmounted = true
  previewReqSeq += 1
  engagePreviewReqSeq += 1
})
</script>

<template>
  <div class="space-y-4">
    <!-- 顶部 KPI 概览 + 主操作栏 -->
    <div class="card p-4">
      <div class="flex flex-wrap items-start justify-between gap-3">
        <div>
          <div class="flex flex-wrap items-center gap-2">
            <h2 class="text-[15.5px] font-semibold text-[var(--ink)]">账号角色矩阵</h2>
            <span class="badge badge-blue tabular-nums">{{ kpi.total }} 套方案</span>
            <span v-if="kpi.scheduled > 0" class="badge badge-green tabular-nums">
              {{ kpi.scheduled }} 套定时值守中
            </span>
            <span
              v-if="store.roleAnalytics7d && store.roleAnalytics7d.total_runs > 0"
              class="badge badge-gray tabular-nums"
              :title="`近 7 日共执行 ${store.roleAnalytics7d.total_runs} 次，成功 ${store.roleAnalytics7d.total_succeeded} / 失败 ${store.roleAnalytics7d.total_failed}`"
            >
              近7日 {{ store.roleAnalytics7d.total_runs }}次 · 成功率 {{ store.roleAnalytics7d.success_rate_pct }}%
            </span>
          </div>
          <p class="mt-1 text-xs text-[var(--muted)]">
            按业务分工为不同 Telegram 账号配置专属角色：拉群专员负责引流建群、气氛活跃员负责多号错峰暖群、信息收集员负责每日抓取整理并发布群简报。
          </p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            v-if="pendingDrafts.length > 0"
            type="button"
            class="btn btn-sm border-amber-500/40 bg-amber-500/12 text-amber-800 hover:bg-amber-500/20 dark:text-amber-200"
            @click="openDraftsReview()"
          >
            <FileCheck2 class="h-3.5 w-3.5" />
            待审日报草稿 ({{ pendingDrafts.length }})
          </button>
          <input
            ref="importFileInput"
            type="file"
            accept=".json,application/json"
            class="hidden"
            @change="onImportRolesFileSelected"
          />
          <button
            v-if="store.accountRoles.length > 0"
            type="button"
            class="btn btn-sm"
            :disabled="importExportBusy"
            title="导出全部账号角色配置为可移植 JSON 文件"
            @click="exportRolesJson"
          >
            <Download class="h-3.5 w-3.5" />
            导出 JSON
          </button>
          <button
            type="button"
            class="btn btn-sm"
            :disabled="importExportBusy"
            title="从导出的角色 JSON 文件批量导入角色方案（导入后默认暂停定时）"
            @click="triggerImportRoles"
          >
            <Upload class="h-3.5 w-3.5" />
            导入 JSON
          </button>
          <button
            type="button"
            class="btn btn-sm"
            title="检索近 30 日历史情报归档、查看话题生命周期走势图并一键生成 AI 专题周报"
            @click="openIntelModal()"
          >
            <BarChart3 class="h-3.5 w-3.5 text-indigo-500" />
            情报库 &amp; 趋势
          </button>
          <button
            v-if="kpi.scheduled > 0"
            type="button"
            class="btn btn-sm"
            :class="showTimeline ? 'border-[var(--accent)] text-[var(--accent)]' : ''"
            title="查看未来 24 小时全部定时角色的实际触发时刻、时段外死槽位与共享账号撞车风险"
            @click="toggleTimeline"
          >
            <Clock class="h-3.5 w-3.5" />
            排班时间轴
          </button>
          <button
            type="button"
            class="btn btn-sm"
            title="直达审计日志并筛选账号角色、早报收集与接力暖群流水"
            @click="jumpToRoleLogs"
          >
            <History class="h-3.5 w-3.5" />
            角色流水
          </button>
          <button type="button" class="btn btn-sm" :disabled="refreshing" @click="handleRefresh">
            <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': refreshing }" />
            刷新状态
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            @click="openCreateModal(roleTypeFilter === 'all' ? 'engager' : roleTypeFilter)"
          >
            <Plus class="h-3.5 w-3.5" />
            新建账号角色
          </button>
        </div>
      </div>

      <!-- 账号职责冲突风控预警条 -->
      <div
        v-if="store.roleConflicts.length > 0"
        class="mt-3 flex flex-wrap items-start justify-between gap-2 rounded-[9px] border border-amber-500/35 bg-amber-500/10 px-3.5 py-2.5 text-xs text-amber-900 dark:text-amber-200"
      >
        <div class="space-y-1">
          <div class="flex items-center gap-1.5 font-semibold">
            <ShieldAlert class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
            检测到 {{ store.roleConflicts.length }} 个账号存在角色职责冲突 / 高负载风险：
          </div>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="c in store.roleConflicts.slice(0, 6)"
              :key="c.account_id"
              type="button"
              class="cursor-pointer rounded bg-amber-500/18 px-2 py-0.5 text-[11px] font-medium hover:bg-amber-500/28"
              :title="`${c.reason}（涉及：${c.role_names.join('、')}），点击筛选涉及角色`"
              @click="search = c.account_label.split(' ')[0]"
            >
              {{ c.account_label }} · {{ c.severity === 'high' ? '拉群+活跃混用' : `${c.role_names.length}角色重负` }}
            </button>
          </div>
        </div>
      </div>

      <!-- 未来 24 小时排班时间轴 -->
      <div
        v-if="showTimeline"
        class="mt-3 rounded-[10px] border border-[var(--line)] bg-[var(--surface-alt)]/45 p-3.5"
      >
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-1.5 text-sm font-semibold text-[var(--ink)]">
            <Clock class="h-4 w-4 text-[var(--accent)]" />
            今日排班时间轴
            <span v-if="timelineData" class="text-[11px] font-normal text-[var(--muted)]">（含随机抖动后的实际触发时刻 · 截至 {{ timelineData.now }}）</span>
          </div>
          <div class="flex items-center gap-1.5">
            <template v-if="timelineData">
              <span
                v-for="k in timelineSummaryKeys"
                :key="k"
                class="rounded px-1.5 py-0.5 text-[11px] tabular-nums"
                :class="timelineStateMeta[k].chip"
              >
                {{ timelineStateMeta[k].label }} {{ timelineData.summary[k] }}
              </span>
              <span
                class="rounded px-1.5 py-0.5 text-[11px] tabular-nums"
                :class="timelineData.summary.collisions > 0 ? 'bg-rose-500/12 text-rose-700 dark:text-rose-300' : 'bg-[var(--surface)] text-[var(--muted)]'"
              >
                撞车 {{ timelineData.summary.collisions }}
              </span>
            </template>
            <button type="button" class="btn btn-xs" title="刷新时间轴" :disabled="timelineLoading" @click="loadTimeline">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': timelineLoading }" />
            </button>
            <button type="button" class="btn btn-xs" title="收起" @click="showTimeline = false">
              <X class="h-3 w-3" />
            </button>
          </div>
        </div>

        <div v-if="timelineLoading && !timelineData" class="py-6 text-center text-xs text-[var(--muted)]">加载中…</div>
        <div v-else-if="timelineData && timelineData.slots.length === 0" class="py-6 text-center text-xs text-[var(--muted)]">
          未来 24 小时内没有启用的定时角色排班
        </div>
        <template v-else-if="timelineData">
          <div class="mt-3 space-y-1.5">
            <div class="relative ml-28 h-4 text-[10px] tabular-nums text-[var(--muted)]">
              <span v-for="h in [0, 6, 12, 18, 24]" :key="h" class="absolute -translate-x-1/2" :style="{ left: `${(h / 24) * 100}%` }">{{ String(h).padStart(2, '0') }}:00</span>
            </div>
            <div v-for="lane in timelineLanes" :key="lane.roleId" class="flex items-center gap-2">
              <button
                type="button"
                class="w-26 shrink-0 cursor-pointer truncate text-left text-xs text-[var(--ink-secondary)] hover:text-[var(--accent)]"
                :title="`${lane.name}（点击编辑排班）`"
                @click="editRoleById(lane.roleId)"
              >
                {{ lane.name }}
              </button>
              <div class="relative h-5 flex-1 rounded bg-[var(--surface)]">
                <div class="absolute inset-y-0 w-px bg-rose-500/70" :style="{ left: `${timelineNowPct}%` }" />
                <span
                  v-for="s in lane.slots"
                  :key="`${s.role_id}_${s.date}_${s.slot_hm}`"
                  class="absolute top-1/2 h-2.5 w-2.5 -translate-x-1/2 -translate-y-1/2 rounded-full ring-2 ring-[var(--surface)]"
                  :class="timelineStateMeta[s.state]?.dot"
                  :style="{ left: `${hmToPct(s.eff_hm)}%` }"
                  :title="`${s.slot_hm}${s.report_mode_override ? `@${s.report_mode_override}` : ''}${s.ai_analysis_mode_override ? `:${s.ai_analysis_mode_override}` : ''} → 实际 ${s.eff_hm} · ${timelineStateMeta[s.state]?.label}`"
                />
              </div>
            </div>
          </div>

          <div class="mt-3 grid gap-3 lg:grid-cols-3">
            <div class="rounded-[8px] bg-[var(--surface)] p-2.5">
              <div class="text-[11px] font-medium text-[var(--muted)]">接下来 24 小时</div>
              <ul v-if="timelineUpcoming.length" class="mt-1.5 max-h-44 space-y-1 overflow-y-auto text-xs">
                <li v-for="s in timelineUpcoming" :key="s.key" class="flex items-center justify-between gap-2">
                  <button
                    type="button"
                    class="min-w-0 cursor-pointer truncate text-left hover:text-[var(--accent)]"
                    :title="s.isJob ? '定时计划（点击前往任务中心查看）' : '账号角色（点击编辑排班）'"
                    @click="s.isJob ? openScheduleJob(s.name) : editRoleById(s.id)"
                  >
                    <span class="tabular-nums text-[var(--ink)]">{{ s.tomorrow ? '明 ' : '' }}{{ s.hm }}</span>
                    <span v-if="s.isJob" class="ml-1.5 rounded bg-blue-500/12 px-1 text-[10px] text-blue-700 dark:text-blue-300">计划</span>
                    <span class="ml-1.5 text-[var(--ink-secondary)]">{{ s.name }}</span>
                  </button>
                  <span class="shrink-0 tabular-nums text-[var(--muted)]">{{ formatOffset(s.offset) }}</span>
                </li>
              </ul>
              <p v-else class="mt-1.5 text-xs text-[var(--muted)]">暂无待执行排班</p>
            </div>

            <div class="rounded-[8px] bg-[var(--surface)] p-2.5">
              <div class="text-[11px] font-medium text-[var(--muted)]">共享账号撞车（10 分钟内 · 含定时计划）</div>
              <ul v-if="timelineData.collisions.length" class="mt-1.5 max-h-44 space-y-1.5 overflow-y-auto text-xs">
                <li
                  v-for="(c, ci) in timelineData.collisions"
                  :key="ci"
                  class="rounded bg-rose-500/8 px-2 py-1 text-rose-800 dark:text-rose-200"
                >
                  <div class="tabular-nums">
                    {{ c.eff_hm_a }}「{{ c.role_a_name }}」↔ {{ c.eff_hm_b }}「{{ c.role_b_name }}」
                  </div>
                  <div class="truncate text-[11px] opacity-80" :title="c.shared_account_labels.join('、')">
                    共用 {{ c.shared_account_labels.length }} 号：{{ c.shared_account_labels.join('、') }}
                  </div>
                  <button type="button" class="mt-0.5 cursor-pointer text-[11px] underline" @click="openCollisionTarget(c.role_b_id, c.role_b_name)">错开{{ c.role_b_id.startsWith('job:') ? c.role_b_name : `「${c.role_b_name}」` }}时段</button>
                </li>
              </ul>
              <p v-else class="mt-1.5 text-xs text-emerald-600 dark:text-emerald-400">未发现共享账号的近距离排班冲突</p>
            </div>

            <div class="rounded-[8px] bg-[var(--surface)] p-2.5">
              <div class="text-[11px] font-medium text-[var(--muted)]">活跃时段外死槽位</div>
              <ul v-if="timelineBlocked.length" class="mt-1.5 max-h-44 space-y-1 overflow-y-auto text-xs">
                <li v-for="s in timelineBlocked" :key="`${s.role_id}_${s.slot_hm}`" class="flex items-center justify-between gap-2">
                  <span class="min-w-0 truncate text-rose-700 dark:text-rose-300">
                    <span class="tabular-nums">{{ s.slot_hm }}</span> · {{ s.role_name }}
                  </span>
                  <button type="button" class="btn btn-xs shrink-0" @click="editRoleById(s.role_id)">
                    <Pencil class="h-3 w-3" /> 修正
                  </button>
                </li>
              </ul>
              <p v-else class="mt-1.5 text-xs text-emerald-600 dark:text-emerald-400">全部定时时段都在活跃窗口内</p>
            </div>
          </div>
        </template>
      </div>

      <!-- 4 卡角色分布 KPI（点击即筛选） -->
      <div class="mt-4 grid grid-cols-2 gap-2.5 lg:grid-cols-4">
        <button
          type="button"
          class="cursor-pointer rounded-[10px] border p-3 text-left transition"
          :class="
            roleTypeFilter === 'all'
              ? 'border-[var(--accent)] bg-[var(--accent-soft)]'
              : 'border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 hover:border-[var(--line)]'
          "
          @click="roleTypeFilter = 'all'"
        >
          <div class="flex items-center justify-between text-xs text-[var(--muted)]">
            <span>全部角色方案</span>
            <UserCheck class="h-3.5 w-3.5 text-[var(--accent)]" />
          </div>
          <div class="mt-1.5 flex items-baseline gap-2">
            <span class="text-xl font-bold tabular-nums text-[var(--ink)]">{{ kpi.total }}</span>
            <span class="text-[11px] text-[var(--muted)]">定时 {{ kpi.scheduled }}</span>
          </div>
        </button>

        <button
          type="button"
          class="cursor-pointer rounded-[10px] border p-3 text-left transition"
          :class="
            roleTypeFilter === 'inviter'
              ? 'border-blue-500/60 bg-blue-500/10'
              : 'border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 hover:border-[var(--line)]'
          "
          @click="roleTypeFilter = roleTypeFilter === 'inviter' ? 'all' : 'inviter'"
        >
          <div class="flex items-center justify-between text-xs text-[var(--muted)]">
            <span>拉群专员</span>
            <UserPlus class="h-3.5 w-3.5 text-blue-500" />
          </div>
          <div class="mt-1.5 flex items-baseline gap-2">
            <span class="text-xl font-bold tabular-nums text-[var(--ink)]">{{ kpi.inviter }}</span>
            <span class="text-[11px] text-[var(--muted)]">名单 / CRM 拉新</span>
          </div>
        </button>

        <button
          type="button"
          class="cursor-pointer rounded-[10px] border p-3 text-left transition"
          :class="
            roleTypeFilter === 'engager'
              ? 'border-amber-500/60 bg-amber-500/10'
              : 'border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 hover:border-[var(--line)]'
          "
          @click="roleTypeFilter = roleTypeFilter === 'engager' ? 'all' : 'engager'"
        >
          <div class="flex items-center justify-between text-xs text-[var(--muted)]">
            <span>气氛活跃员</span>
            <Sparkles class="h-3.5 w-3.5 text-amber-500" />
          </div>
          <div class="mt-1.5 flex items-baseline gap-2">
            <span class="text-xl font-bold tabular-nums text-[var(--ink)]">{{ kpi.engager }}</span>
            <span class="text-[11px] text-[var(--muted)]">AI 拟人 / 表态暖群</span>
          </div>
        </button>

        <button
          type="button"
          class="cursor-pointer rounded-[10px] border p-3 text-left transition"
          :class="
            roleTypeFilter === 'collector'
              ? 'border-emerald-500/60 bg-emerald-500/10'
              : 'border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 hover:border-[var(--line)]'
          "
          @click="roleTypeFilter = roleTypeFilter === 'collector' ? 'all' : 'collector'"
        >
          <div class="flex items-center justify-between text-xs text-[var(--muted)]">
            <span>每日信息收集员</span>
            <Newspaper class="h-3.5 w-3.5 text-emerald-500" />
          </div>
          <div class="mt-1.5 flex items-baseline gap-2">
            <span class="text-xl font-bold tabular-nums text-[var(--ink)]">{{ kpi.collector }}</span>
            <span class="text-[11px] text-[var(--muted)]">RSS / 网页 / 频道日报</span>
          </div>
        </button>
      </div>

      <!-- 搜索与过滤条 -->
      <div class="mt-3.5 flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-3">
        <div class="flex flex-wrap items-center gap-1.5">
          <button
            v-for="tab in [
              { key: 'all', label: '全部' },
              { key: 'inviter', label: '拉群专员' },
              { key: 'engager', label: '气氛活跃员' },
              { key: 'collector', label: '每日信息收集员' },
            ]"
            :key="tab.key"
            type="button"
            class="cursor-pointer rounded-[6px] px-2.5 py-1 text-xs font-medium transition"
            :class="
              roleTypeFilter === tab.key
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="roleTypeFilter = tab.key as any"
          >
            {{ tab.label }}
          </button>
          <AppSelect
            v-model="statusFilter"
            :options="[
              { value: 'all', label: '全部运行态' },
              { value: 'scheduled', label: '仅定时值守中' },
              { value: 'degraded', label: `需关注 / 异常 (${degradedRolesCount})` },
              { value: 'disabled', label: '已停用方案' },
            ]"
            size="xs"
            fit
            :menu-min-width="156"
          />
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <div v-if="filteredRoles.length > 0" class="flex items-center gap-1">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="batchBusy"
              title="批量开启当前列表中已设时间槽角色的每日定时"
              @click="batchToggleVisibleSchedules(true)"
            >
              <Clock class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
              批量启定时
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="batchBusy"
              title="批量暂停当前列表角色的每日定时"
              @click="batchToggleVisibleSchedules(false)"
            >
              批量停定时
            </button>
          </div>
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="search"
              class="input !w-60 !pl-8 !pr-7"
              placeholder="搜索角色名 / 账号 / 负责群组…"
            />
            <button
              v-if="search"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              @click="search = ''"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- 空状态：三大角色快速引导模板 -->
    <div v-if="store.accountRoles.length === 0" class="card p-6">
      <div class="mx-auto max-w-3xl text-center">
        <div class="flex items-center justify-center -space-x-2">
          <EntityAvatar kind="role_inviter" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
          <EntityAvatar kind="role_engager" size="xl" shape="circle" class="z-10 ring-2 ring-[var(--surface)] shadow-md" />
          <EntityAvatar kind="role_collector" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
        </div>
        <h3 class="mt-3 text-[15px] font-semibold text-[var(--ink)]">尚未配置任何账号角色方案</h3>
        <p class="mt-1 text-xs leading-relaxed text-[var(--muted)]">
          选择下方任意一种角色模板，即可快速为你的 Telegram 账号分配职责、绑定负责群组，并按需开启每日自动执行。
        </p>
      </div>

      <div class="mt-5 grid grid-cols-1 gap-3 md:grid-cols-3">
        <div class="flex flex-col justify-between rounded-[12px] border border-[var(--line)] bg-[var(--surface-alt)]/50 p-4">
          <div>
            <div class="flex items-center gap-2.5">
              <EntityAvatar kind="role_inviter" alt="拉群专员" size="lg" />
              <div>
                <div class="text-sm font-semibold text-[var(--ink)]">拉群专员</div>
                <div class="text-[11px] text-[var(--muted)]">自动引流建群</div>
              </div>
            </div>
            <p class="mt-2.5 text-xs leading-relaxed text-[var(--ink-secondary)]">
              指定目标群与待拉 @名单（或直接动态拉取 CRM 线索池指定标签），自动控制单号日拉人上限、安全冷却间隔与替补接管。
            </p>
          </div>
          <button type="button" class="btn btn-sm mt-4 w-full justify-center" @click="openCreateModal('inviter')">
            <Plus class="h-3.5 w-3.5" />
            创建拉群专员
          </button>
        </div>

        <div class="flex flex-col justify-between rounded-[12px] border border-[var(--line)] bg-[var(--surface-alt)]/50 p-4">
          <div>
            <div class="flex items-center gap-2.5">
              <EntityAvatar kind="role_engager" alt="气氛活跃员" size="lg" />
              <div>
                <div class="text-sm font-semibold text-[var(--ink)]">气氛活跃员</div>
                <div class="text-[11px] text-[var(--muted)]">AI 拟人暖群 + 表态互动</div>
              </div>
            </div>
            <p class="mt-2.5 text-xs leading-relaxed text-[var(--ink-secondary)]">
              绑定多个氛围账号负责指定群组，自动读取最近聊天上下文由 AI 顺势拟人接话，支持备用话术池、随机 Emoji 点赞表态与多时段错峰活跃。
            </p>
          </div>
          <button type="button" class="btn btn-sm mt-4 w-full justify-center" @click="openCreateModal('engager')">
            <Plus class="h-3.5 w-3.5" />
            创建气氛活跃员
          </button>
        </div>

        <div class="flex flex-col justify-between rounded-[12px] border border-[var(--line)] bg-[var(--surface-alt)]/50 p-4">
          <div>
            <div class="flex items-center gap-2.5">
              <EntityAvatar kind="role_collector" alt="每日信息收集员" size="lg" />
              <div>
                <div class="text-sm font-semibold text-[var(--ink)]">每日信息收集员</div>
                <div class="text-[11px] text-[var(--muted)]">多源抓取 + AI 日报发群</div>
              </div>
            </div>
            <p class="mt-2.5 text-xs leading-relaxed text-[var(--ink-secondary)]">
              每日自动采集 RSS/Atom 订阅、网页资讯与 Telegram 源频道最新动态，按关键词过滤去重并由 AI 整理成结构化简报，支持先预览再定时发群。
            </p>
          </div>
          <button type="button" class="btn btn-sm mt-4 w-full justify-center" @click="openCreateModal('collector')">
            <Plus class="h-3.5 w-3.5" />
            创建信息收集员
          </button>
        </div>
      </div>
    </div>

    <!-- 无筛选结果 -->
    <div v-else-if="filteredRoles.length === 0" class="card px-6 py-12 text-center text-xs text-[var(--muted)]">
      <span>当前筛选条件下暂无匹配的账号角色方案</span>
      <button
        type="button"
        class="ml-2 cursor-pointer font-medium text-[var(--accent)] hover:underline"
        @click="roleTypeFilter = 'all'; statusFilter = 'all'; search = ''"
      >
        重置筛选
      </button>
    </div>

    <!-- 角色卡片网格 -->
    <div v-else class="grid grid-cols-1 gap-3.5 xl:grid-cols-2">
      <div
        v-for="r in filteredRoles"
        :key="r.id"
        class="card flex flex-col justify-between p-4 transition"
        :class="!r.enabled ? 'opacity-75' : ''"
      >
        <div class="space-y-3">
          <!-- 卡片头部：角色类型、名称、状态 -->
          <div class="flex items-start justify-between gap-2.5">
            <EntityAvatar
              :kind="resolveRoleAvatarKind(r.role_type)"
              :seed="r.id"
              :alt="r.name"
              size="md"
              :status-dot="r.enabled ? (runningTaskByRoleId.get(r.id) || isRoleCurrentlyRunning(r.id) ? 'blue' : 'green') : 'gray'"
              :pulse-dot="Boolean(runningTaskByRoleId.get(r.id) || isRoleCurrentlyRunning(r.id))"
              class="mt-0.5"
            />
            <div class="min-w-0 flex-1">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="badge" :class="accountRoleTypeMeta(r.role_type).badgeClass">
                  <UserPlus v-if="r.role_type === 'inviter'" class="mr-0.5 h-3 w-3" />
                  <Sparkles v-else-if="r.role_type === 'engager'" class="mr-0.5 h-3 w-3" />
                  <Newspaper v-else class="mr-0.5 h-3 w-3" />
                  {{ accountRoleTypeMeta(r.role_type).label }}
                </span>
                <h3 class="truncate text-[14.5px] font-semibold text-[var(--ink)]">{{ r.name }}</h3>
                <button
                  v-if="runningTaskByRoleId.get(r.id)"
                  type="button"
                  class="badge badge-blue cursor-pointer animate-pulse"
                  title="点击查看实时任务执行明细"
                  @click="store.detailTaskId = runningTaskByRoleId.get(r.id)!.id"
                >
                  运行中 · 查看明细
                </button>
                <span v-else-if="isRoleCurrentlyRunning(r.id)" class="badge badge-blue animate-pulse">
                  运行中
                </span>
                <span v-if="!r.enabled" class="badge badge-gray">已停用</span>
              </div>
              <p
                v-if="r.persona_prompt || r.remark"
                class="mt-1.5 line-clamp-2 text-xs leading-relaxed text-[var(--muted)]"
                :title="r.persona_prompt || r.remark"
              >
                {{ r.persona_prompt || r.remark }}
              </p>
            </div>

            <div class="flex shrink-0 items-center gap-1">
              <button
                type="button"
                class="btn btn-ghost btn-xs"
                :disabled="busyRoleId === r.id"
                :title="r.enabled ? '停用该角色方案' : '启用该角色方案'"
                @click="toggleRoleFlag(r, 'enabled')"
              >
                <Power class="h-3.5 w-3.5" :class="r.enabled ? 'text-emerald-600 dark:text-emerald-400' : 'text-[var(--muted)]'" />
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-xs"
                title="复制一份角色配置用于其他群组或账号"
                @click="openCloneModal(r)"
              >
                <CopyPlus class="h-3.5 w-3.5" />
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-xs"
                title="编辑角色配置"
                @click="openEditModal(r)"
              >
                <Pencil class="h-3.5 w-3.5" />
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-xs text-rose-600 hover:text-rose-700 dark:text-rose-400"
                :disabled="busyRoleId === r.id"
                title="删除角色方案"
                @click="deleteRole(r)"
              >
                <Trash2 class="h-3.5 w-3.5" />
              </button>
            </div>
          </div>

          <!-- 结构化资产绑定区（账号 + 目标群 + 专属参数摘要） -->
          <div class="space-y-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-3 text-xs">
            <!-- 绑定执行账号 -->
            <div class="flex flex-wrap items-center gap-1.5">
              <span class="inline-flex shrink-0 items-center gap-1 text-[11px] font-medium text-[var(--muted)]">
                <Users class="h-3 w-3" />
                执行账号 ({{ r.account_ids.length }})：
              </span>
              <span
                v-if="r.account_ids.length === 0"
                class="text-[11px] text-amber-600 dark:text-amber-400"
              >
                未绑定账号
              </span>
              <span
                v-for="aid in r.account_ids.slice(0, 4)"
                :key="aid"
                class="inline-flex items-center gap-1 rounded-[5px] border border-[var(--line)] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]"
              >
                <span
                  class="h-1.5 w-1.5 rounded-full"
                  :class="
                    accountById.get(aid) && !isAccountUnavailable(accountById.get(aid)!.status)
                      ? 'bg-emerald-500'
                      : 'bg-rose-500'
                  "
                ></span>
                <span class="max-w-[140px] truncate">
                  {{ accountById.get(aid) ? accountLabel(accountById.get(aid)!) : aid.slice(0, 8) }}
                </span>
              </span>
              <span
                v-if="r.account_ids.length > 4"
                class="rounded-[5px] bg-[var(--surface-hover)] px-1.5 py-0.5 text-[11px] text-[var(--muted)]"
              >
                +{{ r.account_ids.length - 4 }}
              </span>
            </div>

            <!-- 绑定负责群组 -->
            <div class="flex flex-wrap items-center gap-1.5">
              <span class="inline-flex shrink-0 items-center gap-1 text-[11px] font-medium text-[var(--muted)]">
                <MessageSquare class="h-3 w-3" />
                负责群组 ({{ r.target_groups.length }})：
              </span>
              <span
                v-if="r.target_groups.length === 0 && r.invite_group_link"
                class="mono rounded-[5px] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--accent)]"
              >
                {{ r.invite_group_link }}
              </span>
              <span
                v-else-if="r.target_groups.length === 0"
                class="text-[11px] text-[var(--muted)]"
              >
                暂未绑定
              </span>
              <span
                v-for="(g, gi) in r.target_groups.slice(0, 3)"
                :key="`${g.account_id}_${g.group_id}_${g.topic_id || 0}_${gi}`"
                class="inline-flex max-w-[190px] items-center gap-1 truncate rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink-secondary)]"
                :title="g.group_title"
              >
                <span class="truncate">{{ g.group_title }}</span>
                <span v-if="g.topic_id" class="shrink-0 text-[10px] text-[var(--accent)]">#{{ g.topic_id }}</span>
              </span>
              <span
                v-if="r.target_groups.length > 3"
                class="rounded-[5px] bg-[var(--surface-hover)] px-1.5 py-0.5 text-[11px] text-[var(--muted)]"
              >
                +{{ r.target_groups.length - 3 }}
              </span>
              <button
                v-if="(store.roleMembershipGaps[r.id] || []).length > 0"
                type="button"
                class="inline-flex cursor-pointer items-center gap-1 rounded-[5px] bg-amber-500/15 px-1.5 py-0.5 text-[10.5px] font-medium text-amber-800 transition hover:bg-amber-500/25 dark:text-amber-200"
                :title="(store.roleMembershipGaps[r.id] || []).slice(0, 8).map((g) => `${g.account_label} 未加「${g.group_title || g.group_id}」${g.username ? ` (@${g.username})` : ' (私有群)'}`).join('\n') + '\n\n点击一键带入批量加群补齐'"
                @click="handoffMissingGroupsToJoin(r)"
              >
                <AlertTriangle class="h-2.5 w-2.5" />
                缺群 {{ store.roleMembershipGaps[r.id]!.length }} 处 · 一键补加
              </button>
            </div>

            <!-- 角色专属关键参数摘要 -->
            <div class="flex flex-wrap items-center gap-1.5 pt-0.5 text-[11px] text-[var(--ink-secondary)]">
              <template v-if="r.role_type === 'inviter'">
                <span class="rounded bg-[var(--surface)] px-1.5 py-0.5">
                  固定名单 {{ r.invite_targets.length }} 人
                </span>
                <span v-if="r.invite_lead_tag" class="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[var(--accent)]">
                  CRM 标签 #{{ r.invite_lead_tag }}
                </span>
                <span v-if="r.target_groups.length > 1" class="rounded bg-blue-500/12 px-1.5 py-0.5 text-blue-700 dark:text-blue-300">
                  {{
                    r.invite_multi_group_mode === 'first'
                      ? '固定首群'
                      : r.invite_multi_group_mode === 'spread'
                        ? `多群均分 (${r.target_groups.length}群)`
                        : `多群轮换 (${r.target_groups.length}群)`
                  }}
                </span>
                <span class="rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums">
                  单号日限 {{ r.invite_daily_limit }} · 间隔 {{ r.invite_interval_secs }}s
                </span>
                <span v-if="r.invite_mark_lead_tag" class="rounded bg-emerald-500/12 px-1.5 py-0.5 text-emerald-700 dark:text-emerald-300">
                  成单打标 #{{ r.invite_mark_lead_tag }}
                </span>
                <span v-if="(store.roleInviteLedgerCounts[r.id] || 0) > 0" class="rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums text-[var(--muted)]">
                  30日防重拉 {{ store.roleInviteLedgerCounts[r.id] }} 人
                </span>
                <span
                  v-if="r.invite_standby_tag"
                  class="rounded px-1.5 py-0.5 tabular-nums"
                  :class="
                    roleStandbyReserve(r, r.invite_standby_tag).depleted
                      ? 'bg-rose-500/15 font-medium text-rose-700 dark:text-rose-300'
                      : 'bg-[var(--surface)]'
                  "
                  :title="
                    roleStandbyReserve(r, r.invite_standby_tag).depleted
                      ? '该热备标签下已无未占用的健康号，账号限流时无法自动接管'
                      : `除角色内主号外，热备池仍有 ${roleStandbyReserve(r, r.invite_standby_tag).unassignedHealthy} 个可用健康号待命`
                  "
                >
                  热备 #{{ r.invite_standby_tag }} · {{
                    roleStandbyReserve(r, r.invite_standby_tag).depleted
                      ? '已枯竭'
                      : `余 ${roleStandbyReserve(r, r.invite_standby_tag).unassignedHealthy}`
                  }}
                </span>
              </template>

              <template v-else-if="r.role_type === 'engager'">
                <span class="rounded px-1.5 py-0.5" :class="r.engage_use_ai ? 'bg-amber-500/15 text-amber-700 dark:text-amber-300' : 'bg-[var(--surface)]'">
                  {{ r.engage_use_ai ? 'AI 上下文拟人' : '纯话术池模式' }}
                </span>
                <span v-if="(r.engage_persona_pool || []).length > 0" class="rounded bg-purple-500/12 px-1.5 py-0.5 text-purple-700 dark:text-purple-300">
                  {{ r.engage_persona_pool!.length }} 套差异子人设
                </span>
                <span v-if="r.engage_duo_mode" class="rounded bg-blue-500/12 px-1.5 py-0.5 text-blue-700 dark:text-blue-300">
                  双簧协同
                </span>
                <span v-if="(r.engage_skip_if_self_last_n || 0) > 0" class="rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums">
                  防自嗨 ≥{{ r.engage_skip_if_self_last_n }}条
                </span>
                <span v-if="(r.engage_skip_if_recent_busy_mins || 0) > 0" class="rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums">
                  热聊让位 {{ r.engage_skip_if_recent_busy_mins }}m
                </span>
                <span v-if="(r.engage_min_silent_mins || 0) > 0" class="rounded bg-indigo-500/12 px-1.5 py-0.5 tabular-nums text-indigo-700 dark:text-indigo-300">
                  沉默破冰 ≥{{ r.engage_min_silent_mins }}m
                </span>
                <span class="rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums">
                  表态 {{ r.engage_reaction_probability }}% · 每轮 {{ r.engage_messages_per_run }} 条
                </span>
                <button
                  v-if="(store.roleEngageWriteBlocks[r.id] || []).length > 0"
                  type="button"
                  class="inline-flex cursor-pointer items-center gap-1 rounded bg-rose-500/15 px-1.5 py-0.5 font-medium text-rose-700 transition hover:bg-rose-500/25 disabled:cursor-not-allowed disabled:opacity-60 dark:text-rose-300"
                  :disabled="busyRoleId === r.id"
                  :title="(store.roleEngageWriteBlocks[r.id] || []).map((b) => `${b.account_label} @ ${b.group_title}：${b.reason}`).join('\n')"
                  @click="clearWriteBlocksOnCard(r)"
                >
                  <ShieldAlert class="h-3 w-3" />
                  {{ store.roleEngageWriteBlocks[r.id]!.length }} 处禁言跳过
                </button>
                <button
                  v-if="(store.roleEngageMemoryCounts[r.id] || 0) > 0"
                  type="button"
                  class="inline-flex cursor-pointer items-center gap-1 rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums text-[var(--muted)] transition hover:text-[var(--text)] disabled:cursor-not-allowed disabled:opacity-60"
                  :disabled="busyRoleId === r.id"
                  title="近 5 天各目标群已发过的发言会被自动规避（话术池优先挑新句、AI 复读自动拦截）。点击清空记忆"
                  @click="clearEngageMemoryOnCard(r)"
                >
                  5日防复读 {{ store.roleEngageMemoryCounts[r.id] }} 句
                  <RotateCcw class="h-2.5 w-2.5" />
                </button>
                <span
                  v-if="r.standby_tag"
                  class="rounded px-1.5 py-0.5 tabular-nums"
                  :class="
                    roleStandbyReserve(r, r.standby_tag).depleted
                      ? 'bg-rose-500/15 font-medium text-rose-700 dark:text-rose-300'
                      : 'bg-[var(--surface)]'
                  "
                  :title="
                    roleStandbyReserve(r, r.standby_tag).depleted
                      ? '该热备标签下已无未占用的健康号，掉号时无法自动接管'
                      : `除角色内主号外，热备池仍有 ${roleStandbyReserve(r, r.standby_tag).unassignedHealthy} 个可用健康号待命`
                  "
                >
                  热备 #{{ r.standby_tag }} · {{
                    roleStandbyReserve(r, r.standby_tag).depleted
                      ? '已枯竭'
                      : `余 ${roleStandbyReserve(r, r.standby_tag).unassignedHealthy}`
                  }}
                </span>
              </template>

              <template v-else>
                <span
                  v-if="(r.collector_hotlist_platforms || []).length > 0"
                  class="inline-flex items-center gap-1 rounded bg-rose-500/12 px-1.5 py-0.5 font-medium text-rose-700 tabular-nums dark:text-rose-300"
                >
                  <Flame class="h-3 w-3" />
                  热榜 {{ r.collector_hotlist_platforms!.length }} 站
                </span>
                <span
                  v-if="(r.collector_search_queries || []).length > 0"
                  class="inline-flex items-center gap-1 rounded bg-sky-500/12 px-1.5 py-0.5 font-medium text-sky-700 tabular-nums dark:text-sky-300"
                >
                  <Search class="h-3 w-3" />
                  联网搜索 {{ r.collector_search_queries!.length }} 词
                </span>
                <span v-if="r.collector_rss_urls.length > 0" class="inline-flex items-center gap-1 rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums">
                  <Rss class="h-3 w-3 text-orange-500" />
                  RSS {{ r.collector_rss_urls.length }}
                </span>
                <span v-if="r.collector_web_urls.length > 0" class="inline-flex items-center gap-1 rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums">
                  <Globe class="h-3 w-3 text-blue-500" />
                  网页 {{ r.collector_web_urls.length }}
                </span>
                <span v-if="r.collector_tg_channels.length > 0" class="inline-flex items-center gap-1 rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums">
                  <Radio class="h-3 w-3 text-emerald-500" />
                  TG 源 {{ r.collector_tg_channels.length }}
                </span>
                <span class="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[var(--accent)]">
                  {{ collectorReportModeLabel(r.collector_report_mode) }}
                </span>
                <span
                  v-if="r.collector_filter_method === 'ai' || r.collector_filter_method === 'hybrid'"
                  class="inline-flex items-center gap-1 rounded bg-violet-500/12 px-1.5 py-0.5 font-medium text-violet-700 dark:text-violet-300"
                >
                  <Sparkles class="h-3 w-3" />
                  {{ collectorFilterMethodLabel(r.collector_filter_method) }}
                </span>
                <span
                  v-if="(r.collector_standalone_platforms || []).length > 0"
                  class="rounded bg-teal-500/12 px-1.5 py-0.5 text-teal-700 tabular-nums dark:text-teal-300"
                >
                  大盘风向标 {{ r.collector_standalone_platforms!.length }} 站
                </span>
                <span class="rounded px-1.5 py-0.5" :class="r.collector_use_ai ? 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300' : 'bg-[var(--surface)]'">
                  {{ r.collector_use_ai ? `AI · ${collectorAiModeLabel(r.collector_ai_analysis_mode)}` : '模板直出' }}
                </span>
                <span
                  v-if="(r.collector_notify_omni_inbox_ids || []).length > 0"
                  class="rounded bg-indigo-500/12 px-1.5 py-0.5 text-indigo-700 tabular-nums dark:text-indigo-300"
                >
                  全渠道同步 {{ r.collector_notify_omni_inbox_ids!.length }}
                </span>
                <span v-if="r.collector_cover_image_url" class="inline-flex items-center gap-1 rounded bg-purple-500/12 px-1.5 py-0.5 text-purple-700 dark:text-purple-300">
                  <ImageIcon class="h-3 w-3" />
                  封面头图
                </span>
                <span v-if="r.collector_followup_role_id" class="rounded bg-amber-500/15 px-1.5 py-0.5 text-amber-700 dark:text-amber-300">
                  早报联动暖群
                </span>
                <span
                  v-if="r.standby_tag"
                  class="rounded px-1.5 py-0.5 tabular-nums"
                  :class="
                    roleStandbyReserve(r, r.standby_tag).depleted
                      ? 'bg-rose-500/15 font-medium text-rose-700 dark:text-rose-300'
                      : 'bg-[var(--surface)]'
                  "
                  :title="
                    roleStandbyReserve(r, r.standby_tag).depleted
                      ? '该热备标签下已无未占用的健康号，掉号时无法自动接管'
                      : `除角色内主号外，热备池仍有 ${roleStandbyReserve(r, r.standby_tag).unassignedHealthy} 个可用健康号待命`
                  "
                >
                  热备 #{{ r.standby_tag }} · {{
                    roleStandbyReserve(r, r.standby_tag).depleted
                      ? '已枯竭'
                      : `余 ${roleStandbyReserve(r, r.standby_tag).unassignedHealthy}`
                  }}
                </span>
                <span v-if="r.collector_review_mode" class="rounded bg-amber-500/15 px-1.5 py-0.5 text-amber-700 dark:text-amber-300">
                  先审后发<template v-if="(r.collector_review_timeout_mins || 0) > 0"> · 超时 {{ r.collector_review_timeout_mins }}m {{ r.collector_review_timeout_action === 'discard' ? '丢弃' : '自动发' }}</template>
                </span>
                <span v-if="r.collector_notify_webhook || r.collector_notify_bot_id" class="rounded bg-blue-500/12 px-1.5 py-0.5 text-blue-700 dark:text-blue-300">
                  多渠道同步
                </span>
                <span v-if="(r.collector_exclude_keywords || []).length > 0" class="rounded bg-[var(--surface)] px-1.5 py-0.5">
                  屏蔽 {{ r.collector_exclude_keywords!.length }} 词
                </span>
                <span
                  v-if="(store.roleDigestSeenCounts[r.id] || 0) > 0"
                  class="rounded bg-[var(--surface)] px-1.5 py-0.5 tabular-nums text-[var(--muted)]"
                >
                  7日防重 {{ store.roleDigestSeenCounts[r.id] }} 篇
                </span>
                <button
                  v-if="failingSourcesForRole(r.id).length > 0"
                  type="button"
                  class="inline-flex cursor-pointer items-center gap-1 rounded bg-rose-500/15 px-1.5 py-0.5 font-medium text-rose-700 transition hover:bg-rose-500/25 dark:text-rose-300"
                  title="点击查看各信息源连续失败详情与报错原因"
                  @click="openSourceHealthModal(r)"
                >
                  <AlertTriangle class="h-3 w-3" />
                  {{ failingSourcesForRole(r.id).length }} 个异常源 · 排查
                </button>
                <button
                  v-else-if="(store.roleSourceHealthMap[r.id] || []).length > 0"
                  type="button"
                  class="inline-flex cursor-pointer items-center gap-1 rounded bg-emerald-500/12 px-1.5 py-0.5 text-emerald-700 transition hover:bg-emerald-500/22 dark:text-emerald-300"
                  title="点击查看各信息源最近抓取健康状态"
                  @click="openSourceHealthModal(r)"
                >
                  <CheckCircle2 class="h-3 w-3" />
                  源健康 ({{ (store.roleSourceHealthMap[r.id] || []).length }})
                </button>
              </template>
            </div>
          </div>

          <!-- 定时与历史状态条 -->
          <div class="flex flex-wrap items-center justify-between gap-2 text-[11.5px] text-[var(--muted)]">
            <div class="flex flex-wrap items-center gap-2">
              <span
                class="inline-flex items-center gap-1 rounded-[5px] px-1.5 py-0.5 font-medium"
                :class="
                  r.enabled && r.schedule_enabled && r.schedule_time
                    ? 'bg-emerald-500/12 text-emerald-700 dark:text-emerald-300'
                    : 'bg-[var(--surface-alt)] text-[var(--muted)]'
                "
              >
                <Clock class="h-3 w-3" />
                {{
                  r.schedule_enabled && r.schedule_time
                    ? `${formatWeekdaysSummary(r.schedule_weekdays)} ${r.schedule_time}`
                    : r.schedule_time
                      ? `定时已暂停 (${formatWeekdaysSummary(r.schedule_weekdays)} ${r.schedule_time})`
                      : '仅手动执行'
                }}
              </span>
              <span v-if="(r.schedule_jitter_mins || 0) > 0" class="tabular-nums text-[11px]">
                ±{{ r.schedule_jitter_mins }}m抖动
              </span>
              <span v-if="r.active_start && r.active_end" class="tabular-nums">
                活跃窗口 {{ r.active_start }}–{{ r.active_end }}
              </span>
            </div>
            <div class="flex flex-wrap items-center gap-2 tabular-nums">
              <span
                v-if="store.roleAnalytics7d?.per_role?.[r.id]"
                class="rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)]"
              >
                7日 成功{{ store.roleAnalytics7d.per_role[r.id].succeeded_7d }}/失败{{ store.roleAnalytics7d.per_role[r.id].failed_7d }}
              </span>
              <span v-if="r.last_run_at">
                上次 {{ r.last_run_at.slice(5, 16) }} · {{ r.last_status || '已运行' }} · 累计 {{ r.total_runs }} 次
              </span>
              <span v-else>尚未执行</span>
              <button
                v-if="latestTaskByRoleId.get(r.id)"
                type="button"
                class="inline-flex cursor-pointer items-center gap-1 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[11px] font-medium text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                title="打开该角色最近一次执行任务的逐条明细"
                @click="store.detailTaskId = latestTaskByRoleId.get(r.id)!.id"
              >
                <History class="h-3 w-3" />
                最近明细 ({{ latestTaskByRoleId.get(r.id)!.succeeded }}/{{ latestTaskByRoleId.get(r.id)!.total }})
              </button>
            </div>
          </div>
        </div>

        <!-- 底部操作按钮条 -->
        <div class="mt-3.5 flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-3">
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="busyRoleId === r.id || isRoleCurrentlyRunning(r.id) || r.account_ids.length === 0"
              @click="runRoleNow(r)"
            >
              <Play class="h-3 w-3" />
              {{ isRoleCurrentlyRunning(r.id) ? '执行中…' : '立即运行' }}
            </button>
            <button
              v-if="r.role_type === 'inviter' && (store.roleInviteLedgerCounts[r.id] || 0) > 0"
              type="button"
              class="btn btn-xs"
              :disabled="busyRoleId === r.id"
              title="清空该拉群专员 30 天内记录的已邀请/隐私拒绝去重名单"
              @click="clearInviteLedger(r)"
            >
              <RotateCcw class="h-3 w-3" />
              清空已拉 ({{ store.roleInviteLedgerCounts[r.id] }})
            </button>
            <button
              v-if="r.role_type === 'engager'"
              type="button"
              class="btn btn-xs"
              :disabled="busyRoleId === r.id"
              title="不连接 Telegram、不发群，试听当前人设的 AI 接话与话术渲染效果"
              @click="openEngagePreview(r)"
            >
              <Sparkles class="h-3 w-3 text-amber-500" />
              试听发言
            </button>
            <button
              v-if="r.role_type === 'collector'"
              type="button"
              class="btn btn-xs"
              :disabled="busyRoleId === r.id"
              title="试抓已配置的信息源并生成日报预览，不实际发群"
              @click="openDigestPreview(r)"
            >
              <Eye class="h-3 w-3 text-[var(--accent)]" />
              预览日报
            </button>
            <button
              v-if="r.role_type === 'collector' && (store.roleDigestSeenCounts[r.id] || 0) > 0"
              type="button"
              class="btn btn-xs"
              :disabled="busyRoleId === r.id"
              title="清空该收集员近 7 天已发资讯去重指纹，便于重新整理重发"
              @click="clearDigestSeenOnCard(r)"
            >
              <RotateCcw class="h-3 w-3" />
              清空去重 ({{ store.roleDigestSeenCounts[r.id] }})
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="busyRoleId === r.id"
              @click="toggleRoleFlag(r, 'schedule_enabled')"
            >
              <Clock class="h-3 w-3" />
              {{ r.schedule_enabled ? '暂停定时' : '开启定时' }}
            </button>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" @click="openEditModal(r)">
            配置详情
          </button>
        </div>
      </div>
    </div>

    <!-- 新建 / 编辑账号角色弹窗 -->
    <div
      v-if="showEditor"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-3 backdrop-blur-[2px] sm:p-5"
      @click.self="!saving && !showTargetPicker && (showEditor = false)"
    >
      <div class="flex max-h-[90vh] w-full max-w-4xl flex-col overflow-hidden rounded-[14px] border border-[var(--line)] bg-[var(--surface)] shadow-2xl">
        <!-- 弹窗头 -->
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">
              {{ form.id ? '编辑账号角色方案' : '新建账号角色方案' }}
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              配置角色分工、执行账号、负责群组与自动调度规则
            </p>
          </div>
          <button
            type="button"
            class="rounded-md p-1.5 text-[var(--muted)] transition hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]"
            :disabled="saving"
            @click="showEditor = false"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <!-- 弹窗滚动体 -->
        <div class="flex-1 space-y-5 overflow-y-auto px-5 py-4">
          <!-- 1. 角色类型与基础信息 -->
          <section class="space-y-3">
            <div class="text-xs font-semibold uppercase tracking-wide text-[var(--muted)]">
              1. 角色定位与名称
            </div>
            <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
              <button
                v-for="opt in roleTypeOptions"
                :key="opt.value"
                type="button"
                class="cursor-pointer rounded-[10px] border p-3 text-left transition"
                :class="
                  form.role_type === opt.value
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)]'
                    : 'border-[var(--line)] bg-[var(--surface-alt)]/50 hover:border-[var(--accent-ring)]'
                "
                @click="selectRoleTypeInForm(opt.value)"
              >
                <div class="flex items-center justify-between gap-2">
                  <span class="text-xs font-semibold text-[var(--ink)]">{{ opt.title }}</span>
                  <span class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10px] font-medium text-[var(--accent)]">
                    {{ opt.badge }}
                  </span>
                </div>
                <p class="mt-1 text-[11px] leading-relaxed text-[var(--muted)]">{{ opt.subtitle }}</p>
              </button>
            </div>

            <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
              <div class="sm:col-span-2">
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                  角色方案名称 <span class="text-rose-500">*</span>
                </label>
                <input
                  v-model="form.name"
                  class="input w-full"
                  maxlength="64"
                  placeholder="例如：海外社区暖群活跃组 / 行业早报收集员"
                />
              </div>
              <div>
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">方案状态</label>
                <label class="flex h-[38px] cursor-pointer items-center gap-2 rounded-[8px] border border-[var(--line)] bg-[var(--surface-alt)]/50 px-3 text-xs text-[var(--ink)]">
                  <input v-model="form.enabled" type="checkbox" />
                  <span>启用该角色方案</span>
                </label>
              </div>
            </div>

            <div>
              <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
                <label class="text-xs font-medium text-[var(--ink-secondary)]">
                  人设风格 / 角色提示词（AI 发言或编排简报时自动注入）
                </label>
                <div class="flex flex-wrap items-center gap-1">
                  <button
                    v-for="p in personaPresets"
                    :key="p.label"
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[11px] text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                    @click="form.persona_prompt = p.text"
                  >
                    + {{ p.label }}
                  </button>
                </div>
              </div>
              <textarea
                v-model="form.persona_prompt"
                rows="2"
                class="input w-full"
                placeholder="描述该角色的说话语气、专业视角或注意事项…"
              ></textarea>
            </div>
          </section>

          <!-- 2. 绑定执行账号 -->
          <section class="space-y-2.5 border-t border-[var(--line-subtle)] pt-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="text-xs font-semibold uppercase tracking-wide text-[var(--muted)]">
                2. 绑定执行账号（已选 {{ form.account_ids.length }} 个）
              </div>
              <div class="flex flex-wrap items-center gap-1.5">
                <button type="button" class="btn btn-xs" @click="selectAllHealthyPickerAccounts">
                  全选当前可用号
                </button>
                <button
                  v-if="form.account_ids.length > 0"
                  type="button"
                  class="btn btn-ghost btn-xs"
                  @click="clearFormAccounts"
                >
                  清空已选
                </button>
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <div class="relative flex-1 min-w-[200px]">
                <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
                <input
                  v-model="accPickerSearch"
                  class="input !h-8 w-full !pl-8 text-xs"
                  placeholder="筛选手机号 / 姓名 / 备注…"
                />
              </div>
              <div v-if="allAccountTags.length > 0" class="flex flex-wrap items-center gap-1">
                <button
                  type="button"
                  class="cursor-pointer rounded px-2 py-0.5 text-[11px]"
                  :class="
                    accPickerTag === ''
                      ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                      : 'bg-[var(--surface-alt)] text-[var(--muted)]'
                  "
                  @click="accPickerTag = ''"
                >
                  全部标签
                </button>
                <button
                  v-for="tg in allAccountTags.slice(0, 8)"
                  :key="tg"
                  type="button"
                  class="cursor-pointer rounded px-2 py-0.5 text-[11px]"
                  :class="
                    accPickerTag === tg
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
                  "
                  @click="accPickerTag = accPickerTag === tg ? '' : tg"
                >
                  #{{ tg }}
                </button>
              </div>
            </div>

            <div class="max-h-44 overflow-y-auto rounded-[9px] border border-[var(--line)] bg-[var(--surface-alt)]/35 p-2">
              <div v-if="pickerAccounts.length === 0" class="py-6 text-center text-xs text-[var(--muted)]">
                暂无可选 Telegram 账号，请先在「账号管理」接入账号
              </div>
              <div v-else class="grid grid-cols-1 gap-1.5 sm:grid-cols-2">
                <label
                  v-for="a in pickerAccounts"
                  :key="a.id"
                  class="flex cursor-pointer items-center justify-between gap-2 rounded-[7px] border px-2.5 py-1.5 text-xs transition"
                  :class="
                    form.account_ids.includes(a.id)
                      ? 'border-[var(--accent)] bg-[var(--accent-soft)]'
                      : 'border-transparent bg-[var(--surface)] hover:border-[var(--line)]'
                  "
                >
                  <div class="flex min-w-0 items-center gap-2">
                    <input
                      type="checkbox"
                      :checked="form.account_ids.includes(a.id)"
                      @change="toggleFormAccount(a.id)"
                    />
                    <div class="min-w-0">
                      <div class="truncate font-medium text-[var(--ink)]">{{ accountLabel(a) }}</div>
                      <div class="flex flex-wrap items-center gap-1 text-[10.5px] text-[var(--muted)]">
                        <span>{{ a.name || a.username || '未设昵称' }}</span>
                        <span
                          v-for="badge in (store.accountRolesMap[a.id] || []).slice(0, 2)"
                          :key="badge.id"
                          class="rounded bg-[var(--surface-alt)] px-1 text-[10px] text-[var(--accent)]"
                        >
                          {{ accountRoleTypeMeta(badge.role_type).shortLabel }}
                        </span>
                      </div>
                    </div>
                  </div>
                  <span class="badge shrink-0" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
                </label>
              </div>
            </div>
          </section>

          <!-- 3. 绑定负责群组 / 频道 -->
          <section class="space-y-2.5 border-t border-[var(--line-subtle)] pt-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="text-xs font-semibold uppercase tracking-wide text-[var(--muted)]">
                3. {{
                  form.role_type === 'collector'
                    ? '日报发布目标群组 / 频道'
                    : form.role_type === 'inviter'
                      ? '拉人目标群组'
                      : '负责活跃的目标群组'
                }}
                （已选 {{ form.target_groups.length }} 个）
              </div>
              <div class="flex items-center gap-1.5">
                <button type="button" class="btn btn-xs" @click="showTargetPicker = true">
                  <Plus class="h-3 w-3" />
                  选择目标群组
                </button>
                <button
                  v-if="form.target_groups.length > 0"
                  type="button"
                  class="btn btn-ghost btn-xs"
                  @click="form.target_groups = []"
                >
                  清空
                </button>
              </div>
            </div>

            <div
              v-if="form.target_groups.length > 0"
              class="space-y-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/40 p-2.5"
            >
              <div
                v-if="writeBlockedFormTargetGroups.length > 0 && form.role_type !== 'inviter'"
                class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-rose-300/75 bg-rose-50/85 px-2.5 py-1.5 text-[11px] text-rose-800 dark:border-rose-500/35 dark:bg-rose-500/12 dark:text-rose-200"
              >
                <span>
                  检测到 <strong>{{ writeBlockedFormTargetGroups.length }}</strong> 个目标群的发布账号命中近 7 日禁言/拒发账本，执行时会自动跳过或改由同角色其他健康号补位。
                </span>
                <div class="flex items-center gap-1.5">
                  <button
                    type="button"
                    class="btn btn-xs !border-rose-300 !text-rose-700 dark:!border-rose-500/40 dark:!text-rose-300"
                    @click="removeWriteBlockedFormTargetGroups"
                  >
                    一键剔除禁言目标 ({{ writeBlockedFormTargetGroups.length }})
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs"
                    @click="jumpToWriteBlockedDirectory"
                  >
                    排查禁言群 →
                  </button>
                </div>
              </div>
              <div class="flex flex-wrap gap-1.5">
              <span
                v-for="(g, idx) in form.target_groups"
                :key="`${g.account_id}_${g.group_id}_${g.topic_id || 0}_${idx}`"
                class="inline-flex items-center gap-1.5 rounded-[6px] border px-2 py-1 text-xs"
                :class="
                  form.role_type !== 'inviter' && roleFormTargetWriteBlockReason(g)
                    ? 'border-rose-300/80 bg-rose-50/70 text-rose-800 dark:border-rose-500/40 dark:bg-rose-500/10 dark:text-rose-200'
                    : 'border-[var(--line)] bg-[var(--surface)] text-[var(--ink)]'
                "
                :title="
                  form.role_type !== 'inviter' && roleFormTargetWriteBlockReason(g)
                    ? `近7日禁言/拒发：${roleFormTargetWriteBlockReason(g)}`
                    : undefined
                "
              >
                <span class="max-w-[200px] truncate font-medium">{{ g.group_title }}</span>
                <span v-if="g.topic_id" class="text-[10.5px] text-[var(--accent)]">话题 #{{ g.topic_id }}</span>
                <span class="text-[10.5px] text-[var(--muted)]">· {{ g.account_label }}</span>
                <span
                  v-if="form.role_type !== 'inviter' && roleFormTargetWriteBlockReason(g)"
                  class="rounded bg-rose-500/15 px-1 text-[10px] font-semibold text-rose-700 dark:text-rose-300"
                >
                  禁言
                </span>
                <button
                  type="button"
                  class="rounded p-0.5 text-[var(--muted)] hover:text-rose-500"
                  @click="removeTargetGroup(idx)"
                >
                  <X class="h-3 w-3" />
                </button>
              </span>
              </div>
            </div>
            <div v-else class="rounded-[9px] border border-dashed border-[var(--line)] px-3 py-3 text-center text-xs text-[var(--muted)]">
              暂未选择群组，请点击上方「选择目标群组」从账号已加群中勾选（支持话题超级群）
            </div>
          </section>

          <!-- 4. 角色专属业务配置 -->
          <section class="space-y-3 border-t border-[var(--line-subtle)] pt-4">
            <div class="text-xs font-semibold uppercase tracking-wide text-[var(--muted)]">
              4. {{ accountRoleTypeMeta(form.role_type).label }}专属策略
            </div>

            <!-- 4A. 拉群专员 -->
            <template v-if="form.role_type === 'inviter'">
              <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    目标群公开链接 / @用户名（可选，留空优先用已选群组）
                  </label>
                  <input
                    v-model="form.invite_group_link"
                    class="input w-full"
                    placeholder="例如：https://t.me/yourgroup 或 @yourgroup"
                  />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    动态拉取 CRM 线索池标签（可选，执行时自动读取该标签下的线索）
                  </label>
                  <input
                    v-model="form.invite_lead_tag"
                    class="input w-full"
                    placeholder="例如：高意向客户 / 待拉群"
                  />
                  <div v-if="crmLeadTags.length > 0" class="mt-1 flex flex-wrap gap-1">
                    <button
                      v-for="lt in crmLeadTags.slice(0, 6)"
                      :key="lt.tag"
                      type="button"
                      class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                      @click="form.invite_lead_tag = lt.tag"
                    >
                      #{{ lt.tag }} ({{ lt.count }})
                    </button>
                  </div>
                </div>
              </div>

              <div>
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                  固定待拉目标名单（每行一条，支持 @用户名 / t.me / +国际手机号 / TG UID，可与 CRM 线索标签叠加去重）
                </label>
                <textarea
                  v-model="form.invite_targets_text"
                  rows="3"
                  class="input mono w-full text-xs"
                  placeholder="@alice&#10;+8613800138000&#10;123456789"
                ></textarea>
              </div>

              <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单号每日拉人上限 (1–50)</label>
                  <input v-model.number="form.invite_daily_limit" type="number" min="1" max="50" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每次拉人安全间隔 (秒)</label>
                  <input v-model.number="form.invite_interval_secs" type="number" min="5" max="600" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 flex flex-wrap items-center justify-between gap-1 text-xs font-medium text-[var(--ink-secondary)]">
                    <span>热备替补账号标签（可选）</span>
                    <span
                      v-if="formInviteStandbyReserve.tag"
                      class="badge !px-1.5 !py-0 !text-[10px] tabular-nums"
                      :class="formInviteStandbyReserve.depleted ? 'badge-red' : 'badge-green'"
                    >
                      {{
                        formInviteStandbyReserve.depleted
                          ? '0 可替补（已枯竭）'
                          : `余 ${formInviteStandbyReserve.unassignedHealthy} 号可替补`
                      }}
                    </span>
                  </label>
                  <input
                    v-model="form.invite_standby_tag"
                    class="input w-full"
                    placeholder="账号限流时自动接管"
                  />
                  <div v-if="allAccountTags.length > 0" class="mt-1 flex flex-wrap gap-1">
                    <button
                      v-for="tg in allAccountTags.slice(0, 5)"
                      :key="tg"
                      type="button"
                      class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]"
                      @click="form.invite_standby_tag = tg"
                    >
                      #{{ tg }}
                    </button>
                  </div>
                </div>
              </div>
              <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">多目标群拉人策略</label>
                  <AppSelect
                    v-model="form.invite_multi_group_mode"
                    :options="[
                      { value: 'round_robin', label: '每次轮换 1 个目标群（推荐）' },
                      { value: 'spread', label: '单轮多群均分（一次分散拉入全部已选群）' },
                      { value: 'first', label: '仅固定拉入第 1 个目标群' },
                    ]"
                  />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">拉群成功后回写 CRM 标签（可选）</label>
                  <input
                    v-model="form.invite_mark_lead_tag"
                    class="input w-full"
                    placeholder="例如：已进群（自动推进线索状态）"
                  />
                </div>
                <div class="flex items-end">
                  <label class="flex h-[38px] w-full cursor-pointer items-center gap-2 rounded-[8px] border border-[var(--line)] bg-[var(--surface-alt)]/50 px-3 text-xs text-[var(--ink)]">
                    <input v-model="form.invite_skip_already_invited" type="checkbox" />
                    <span>30日自动跳过已拉/隐私拒绝名单</span>
                  </label>
                </div>
              </div>

              <div class="flex flex-wrap items-center gap-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-3 py-2 text-xs">
                <span class="text-[var(--muted)]">仅拉取以下 CRM 线索状态（全不选则排除已忽略）：</span>
                <label
                  v-for="st in crmLeadStatusChoices"
                  :key="st.value"
                  class="flex cursor-pointer items-center gap-1 rounded bg-[var(--surface)] px-2 py-0.5 text-[11.5px] text-[var(--ink)]"
                >
                  <input
                    type="checkbox"
                    :checked="form.invite_lead_statuses.includes(st.value)"
                    @change="toggleLeadStatusInForm(st.value)"
                  />
                  <span>{{ st.label }}</span>
                </label>
              </div>
              <div>
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                  隐私拦截自动降级私信邀请语（可选，支持 <code class="mono">{A|B}</code> Spintax）
                </label>
                <textarea
                  v-model="form.invite_fallback_dm_text"
                  rows="2"
                  class="input w-full text-xs"
                  placeholder="留空则不降级（自动遵循全局黑名单）；支持 {{group}} / {{group_url}} 与 {A|B} Spintax，例：{你好|Hi}，诚邀加入核心群：{{group_url}}"
                ></textarea>
              </div>
            </template>

            <!-- 4B. 气氛活跃员 -->
            <template v-else-if="form.role_type === 'engager'">
              <div class="flex flex-wrap items-center gap-4 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/50 px-3.5 py-2.5 text-xs">
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.engage_use_ai" type="checkbox" />
                  <span class="font-medium">启用 AI 读取群近期聊天上下文拟人接话</span>
                </label>
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.engage_reply_to_recent" type="checkbox" />
                  <span>优先引用回复群友最近一条发言</span>
                </label>
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.engage_duo_mode" type="checkbox" />
                  <span class="font-medium text-blue-600 dark:text-blue-400">双簧协同模式（多号自然接梗互动）</span>
                </label>
              </div>

              <div>
                <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
                  <label class="text-xs font-medium text-[var(--ink-secondary)]">
                    多号差异化子人设池（每行一个，不同账号按序号轮换口吻，避免矩阵同质化）
                  </label>
                  <button
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[11px] text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                    @click="fillDefaultSubPersonas"
                  >
                    + 填充 3 种经典群友子人设
                  </button>
                </div>
                <textarea
                  v-model="form.engage_persona_pool_text"
                  rows="2"
                  class="input w-full text-xs"
                  placeholder="第1号：爱提问的好奇新人&#10;第2号：简短干货老手&#10;第3号：轻松附和的捧哏群友"
                ></textarea>
              </div>

              <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    防自嗨护栏：最近 N 条全为本矩阵号发言则跳过（0=关闭）
                  </label>
                  <input v-model.number="form.engage_skip_if_self_last_n" type="number" min="0" max="10" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    群热度自适应：近 X 分钟群友热聊 ≥5 条则让位（0=关闭）
                  </label>
                  <input v-model.number="form.engage_skip_if_recent_busy_mins" type="number" min="0" max="1440" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    沉默群精准破冰：仅群沉寂超 X 分钟才活跃（0=不限）
                  </label>
                  <input v-model.number="form.engage_min_silent_mins" type="number" min="0" max="10080" class="input w-full" />
                </div>
              </div>

              <div
                v-if="form.engage_use_ai && !hasGlobalAiConfigured"
                class="flex items-center justify-between gap-2 rounded-[8px] border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-800 dark:text-amber-200"
              >
                <span class="flex items-center gap-1.5">
                  <AlertTriangle class="h-3.5 w-3.5 shrink-0" />
                  当前尚未配置全局 AI 大模型密钥，运行时将自动回退至下方备用话术池。
                </span>
                <button
                  type="button"
                  class="shrink-0 font-semibold underline"
                  @click="showEditor = false; store.settingsOpenTab = 'ai_notify'; emit('navigate', 'settings')"
                >
                  去配置 AI
                </button>
              </div>

              <div>
                <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
                  <label class="text-xs font-medium text-[var(--ink-secondary)]">
                    暖群备用话术 / 话题池（每行一条，支持 Spintax <code class="mono">&#123;早安|早上好&#125;</code> 与变量 <code class="mono">&#123;&#123;name&#125;&#125;</code> / <code class="mono">&#123;&#123;group&#125;&#125;</code>）
                  </label>
                  <div class="flex flex-wrap items-center gap-1.5">
                    <AppSelect
                      v-if="store.templates.length > 0"
                      :model-value="engageTemplatePickId"
                      :options="engageTemplateOptions"
                      size="xs"
                      fit
                      @update:model-value="importEngageScriptsFromTemplate(String($event || ''))"
                    />
                    <button
                      type="button"
                      class="btn btn-xs"
                      :disabled="generatingAiScripts || !hasGlobalAiConfigured"
                      title="结合上方人设提示词，由 AI 批量生成 8 条不与现有话术重复的拟人暖群短句"
                      @click="generateAiEngageScripts"
                    >
                      <Sparkles class="h-3 w-3 text-violet-600 dark:text-violet-400" />
                      {{ generatingAiScripts ? 'AI 扩写中…' : 'AI 扩写 8 条' }}
                    </button>
                    <button
                      v-if="splitLines(form.engage_scripts_text).length > 1"
                      type="button"
                      class="btn btn-ghost btn-xs"
                      title="清理空白与重复的话术行"
                      @click="dedupEngageScriptsText"
                    >
                      去重整理
                    </button>
                  </div>
                </div>
                <textarea
                  v-model="form.engage_scripts_text"
                  rows="3"
                  class="input w-full text-xs"
                  placeholder="{大家早安|上午好}，今天有什么新讨论吗？"
                ></textarea>
              </div>

              <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    随机点赞表态 Emoji 池（空格分隔）
                  </label>
                  <input
                    v-model="form.engage_reaction_emojis_text"
                    class="input w-full"
                    placeholder="👍 🔥 ❤️ 🎉 👏 😂"
                  />
                </div>
                <div>
                  <label class="mb-1 flex items-center justify-between text-xs font-medium text-[var(--ink-secondary)]">
                    <span>随机 Emoji 表态概率</span>
                    <span class="tabular-nums font-semibold text-[var(--accent)]">{{ form.engage_reaction_probability }}%</span>
                  </label>
                  <input
                    v-model.number="form.engage_reaction_probability"
                    type="range"
                    min="0"
                    max="100"
                    class="mt-2 w-full accent-[var(--accent)]"
                  />
                </div>
              </div>

              <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单轮每群发言数</label>
                  <input v-model.number="form.engage_messages_per_run" type="number" min="1" max="20" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">读取上下文条数</label>
                  <input v-model.number="form.engage_context_messages" type="number" min="1" max="30" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">最小错峰间隔 (秒)</label>
                  <input v-model.number="form.engage_interval_min" type="number" min="5" max="600" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">最大错峰间隔 (秒)</label>
                  <input v-model.number="form.engage_interval_max" type="number" min="5" max="600" class="input w-full" />
                </div>
              </div>
            </template>

            <!-- 4C. 每日信息收集员（融合 TrendRadar 热榜聚合 / 主题词法 / 三维权重排序 / 三模式推送 / AI 舆情研判 / 全渠道联动） -->
            <template v-else>
              <!-- 全网热榜源勾选卡（TrendRadar / NewsNow 协议） -->
              <div class="space-y-2.5 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 p-3">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex items-center gap-1.5 text-xs font-semibold text-[var(--ink)]">
                    <Flame class="h-3.5 w-3.5 text-rose-500" />
                    <span>全网热榜源一键勾选（已选 {{ form.collector_hotlist_platforms.length }}/16）</span>
                  </div>
                  <div class="flex flex-wrap items-center gap-1.5">
                    <button
                      type="button"
                      class="cursor-pointer rounded bg-[var(--surface)] px-2 py-0.5 text-[11px] text-[var(--accent)] ring-1 ring-[var(--line)] hover:bg-[var(--accent-soft)]"
                      @click="applyHotlistPack('中文热榜')"
                    >
                      + 中文热榜
                    </button>
                    <button
                      type="button"
                      class="cursor-pointer rounded bg-[var(--surface)] px-2 py-0.5 text-[11px] text-[var(--accent)] ring-1 ring-[var(--line)] hover:bg-[var(--accent-soft)]"
                      @click="applyHotlistPack('科技财经')"
                    >
                      + 科技财经
                    </button>
                    <button
                      type="button"
                      class="cursor-pointer rounded bg-[var(--surface)] px-2 py-0.5 text-[11px] text-[var(--accent)] ring-1 ring-[var(--line)] hover:bg-[var(--accent-soft)]"
                      @click="applyHotlistPack('海外极客')"
                    >
                      + 海外极客
                    </button>
                    <button
                      v-if="form.collector_hotlist_platforms.length > 0"
                      type="button"
                      class="cursor-pointer rounded px-1.5 py-0.5 text-[11px] text-[var(--muted)] hover:text-rose-600"
                      @click="applyHotlistPack('clear')"
                    >
                      清空
                    </button>
                  </div>
                </div>
                <div class="space-y-1.5">
                  <div
                    v-for="cat in hotlistGroupedCategories"
                    :key="cat.category"
                    class="flex flex-wrap items-center gap-1.5"
                  >
                    <span class="w-14 shrink-0 text-[10.5px] font-medium text-[var(--muted)]">{{ cat.category }}</span>
                    <button
                      v-for="p in cat.items"
                      :key="p.id"
                      type="button"
                      class="cursor-pointer rounded-full px-2.5 py-0.5 text-[11px] font-medium transition"
                      :class="
                        form.collector_hotlist_platforms.includes(p.id)
                          ? 'bg-rose-500 text-white shadow-xs'
                          : 'border border-[var(--line)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-rose-400/60 hover:text-[var(--ink)]'
                      "
                      @click="toggleHotlistPlatform(p.id)"
                    >
                      {{ p.label }}
                    </button>
                  </div>
                </div>
              </div>

              <div class="flex flex-wrap items-center justify-between gap-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-3 py-2 text-xs">
                <span class="text-[var(--muted)]">快速追加常用 RSS / TG 信息源模板：</span>
                <div class="flex flex-wrap items-center gap-1.5">
                  <button
                    v-for="preset in collectorSourcePresets"
                    :key="preset.label"
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--accent)] ring-1 ring-[var(--line)] hover:bg-[var(--accent-soft)]"
                    @click="applyCollectorPreset(preset)"
                  >
                    {{ preset.label }}
                  </button>
                  <button
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-emerald-700 ring-1 ring-emerald-500/35 hover:bg-emerald-500/10 dark:text-emerald-300"
                    :disabled="importingRelaySources"
                    title="从已保存的 7×24 频道搬运预设中一键提取源频道 ID 到本收集员"
                    @click="importTgSourcesFromRelayPresets"
                  >
                    {{ importingRelaySources ? '导入中…' : '+ 导入搬运预设源频道' }}
                  </button>
                  <button
                    v-if="collectorSourceDiagnostics.invalidUrls > 0 || collectorSourceDiagnostics.dupCount > 0"
                    type="button"
                    class="cursor-pointer rounded bg-amber-500/15 px-2 py-0.5 text-[11px] font-semibold text-amber-800 hover:bg-amber-500/25 dark:text-amber-200"
                    @click="cleanCollectorSources"
                  >
                    清洗去重 ({{ collectorSourceDiagnostics.invalidUrls > 0 ? `无效URL ${collectorSourceDiagnostics.invalidUrls}` : '' }}{{ collectorSourceDiagnostics.invalidUrls > 0 && collectorSourceDiagnostics.dupCount > 0 ? ' · ' : '' }}{{ collectorSourceDiagnostics.dupCount > 0 ? `重复 ${collectorSourceDiagnostics.dupCount}` : '' }})
                  </button>
                </div>
              </div>
              <div class="grid grid-cols-1 gap-3 lg:grid-cols-3">
                <div>
                  <label class="mb-1 flex items-center gap-1 text-xs font-medium text-[var(--ink-secondary)]">
                    <Rss class="h-3.5 w-3.5 text-orange-500" />
                    RSS / Atom 订阅源（每行一个 URL）
                  </label>
                  <textarea
                    v-model="form.collector_rss_text"
                    rows="3"
                    class="input mono w-full text-xs"
                    placeholder="https://example.com/feed.xml&#10;https://news.ycombinator.com/rss"
                  ></textarea>
                </div>
                <div>
                  <label class="mb-1 flex items-center gap-1 text-xs font-medium text-[var(--ink-secondary)]">
                    <Globe class="h-3.5 w-3.5 text-blue-500" />
                    公网网页资讯链接（每行一个 URL）
                  </label>
                  <textarea
                    v-model="form.collector_web_text"
                    rows="3"
                    class="input mono w-full text-xs"
                    placeholder="https://example.com/latest-news"
                  ></textarea>
                </div>
                <div>
                  <label class="mb-1 flex items-center gap-1 text-xs font-medium text-[var(--ink-secondary)]">
                    <Radio class="h-3.5 w-3.5 text-emerald-500" />
                    Telegram 源频道 / 已加群（每行一个）
                  </label>
                  <textarea
                    v-model="form.collector_tg_text"
                    rows="3"
                    class="input mono w-full text-xs"
                    placeholder="@durov&#10;https://t.me/telegram"
                  ></textarea>
                </div>
              </div>

              <!-- 主动定时联网搜索源（Google News / Bing News 免 Key，或 Tavily / Serper API） -->
              <div class="space-y-2 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 p-3">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex items-center gap-1.5 text-xs font-semibold text-[var(--ink)]">
                    <Search class="h-3.5 w-3.5 text-sky-500" />
                    <span>主动定时联网搜索（突破热榜/RSS 局限，按垂直主题自动全网检索）</span>
                  </div>
                  <span class="text-[11px] text-[var(--muted)]">每行 1 个检索词，最多 12 个</span>
                </div>
                <div class="grid grid-cols-1 gap-2.5 lg:grid-cols-3">
                  <div class="lg:col-span-2">
                    <textarea
                      v-model="form.collector_search_queries_text"
                      rows="2"
                      class="input !bg-[var(--surface)] w-full text-xs"
                      placeholder="例如（每行一个搜索主题）：&#10;OpenAI 新模型发布&#10;Telegram Bot 生态更新"
                    ></textarea>
                  </div>
                  <div class="space-y-2">
                    <div>
                      <label class="mb-1 block text-[11px] text-[var(--muted)]">联网搜索引擎</label>
                      <AppSelect
                        v-model="form.collector_search_engine"
                        :options="[
                          { value: 'google_news', label: 'Google News RSS（免 Key）' },
                          { value: 'bing_news', label: 'Bing News RSS（免 Key）' },
                          { value: 'tavily', label: 'Tavily AI News API（需 Key）' },
                          { value: 'serper', label: 'Serper Google News API（需 Key）' },
                        ]"
                      />
                    </div>
                    <div v-if="form.collector_search_engine === 'tavily' || form.collector_search_engine === 'serper'">
                      <label class="mb-1 block text-[11px] text-[var(--muted)]">搜索引擎 API Key（已保存将自动脱敏）</label>
                      <input
                        v-model="form.collector_search_api_key"
                        type="password"
                        autocomplete="off"
                        class="input mono !bg-[var(--surface)] w-full text-xs"
                        placeholder="tvly-... 或 Serper API Key"
                      />
                    </div>
                  </div>
                </div>
              </div>

              <!-- 推送模式 + AI 研判风格 + 回溯/条数 -->
              <div class="grid grid-cols-1 gap-3 sm:grid-cols-4">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    监控推送模式（TrendRadar）
                  </label>
                  <AppSelect
                    v-model="form.collector_report_mode"
                    :options="[
                      { value: 'incremental', label: '增量监控（仅推新增 🆕，零新增静默）' },
                      { value: 'current', label: '当前热榜（实时在榜热点快照）' },
                      { value: 'daily', label: '当日汇总（全天累计热点总览日报）' },
                    ]"
                  />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    AI 深度研判风格
                  </label>
                  <AppSelect
                    v-model="form.collector_ai_analysis_mode"
                    :options="[
                      { value: 'digest', label: '标准早报精选（分栏+要点）' },
                      { value: 'sentiment', label: '舆情情绪研判（🟢利好/🔴利空/⚪中性）' },
                      { value: 'trend', label: '趋势脉络与跨源共振洞察' },
                      { value: 'translate_zh', label: '外文热榜/RSS 精译简体中文' },
                    ]"
                  />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">回溯时长 (小时)</label>
                  <input v-model.number="form.collector_lookback_hours" type="number" min="1" max="168" class="input w-full" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">最多保留条数 (1–50)</label>
                  <input v-model.number="form.collector_max_items" type="number" min="1" max="50" class="input w-full" />
                </div>
              </div>

              <!-- TrendRadar 高级主题词法规则 + AI 自然语言语义兴趣筛选 -->
              <div class="space-y-2.5 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 p-3">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex items-center gap-2">
                    <span class="text-xs font-semibold text-[var(--ink)]">智能筛选引擎</span>
                    <div class="inline-flex rounded-[7px] border border-[var(--line)] bg-[var(--surface)] p-0.5 text-[11px]">
                      <button
                        type="button"
                        class="cursor-pointer rounded-[5px] px-2 py-0.5 font-medium transition"
                        :class="form.collector_filter_method === 'keyword' ? 'bg-[var(--accent)] text-white' : 'text-[var(--muted)] hover:text-[var(--ink)]'"
                        @click="form.collector_filter_method = 'keyword'"
                      >
                        静态词法
                      </button>
                      <button
                        type="button"
                        class="cursor-pointer rounded-[5px] px-2 py-0.5 font-medium transition"
                        :class="form.collector_filter_method === 'hybrid' ? 'bg-violet-600 text-white' : 'text-[var(--muted)] hover:text-[var(--ink)]'"
                        @click="form.collector_filter_method = 'hybrid'"
                      >
                        词法+AI精评
                      </button>
                      <button
                        type="button"
                        class="cursor-pointer rounded-[5px] px-2 py-0.5 font-medium transition"
                        :class="form.collector_filter_method === 'ai' ? 'bg-violet-600 text-white' : 'text-[var(--muted)] hover:text-[var(--ink)]'"
                        @click="form.collector_filter_method = 'ai'"
                      >
                        纯AI语义筛选
                      </button>
                    </div>
                  </div>
                  <div class="flex flex-wrap items-center gap-1">
                    <button type="button" class="cursor-pointer rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)] ring-1 ring-[var(--line)] hover:bg-[var(--accent-soft)]" @click="applyKeywordRuleTemplate('ai')">模板：AI 科技</button>
                    <button type="button" class="cursor-pointer rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)] ring-1 ring-[var(--line)] hover:bg-[var(--accent-soft)]" @click="applyKeywordRuleTemplate('finance')">模板：财经币圈</button>
                    <button type="button" class="cursor-pointer rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)] ring-1 ring-[var(--line)] hover:bg-[var(--accent-soft)]" @click="applyKeywordRuleTemplate('ecom')">模板：跨境出海</button>
                  </div>
                </div>

                <!-- AI 语义兴趣画像（仅 ai / hybrid 模式展开） -->
                <div
                  v-if="form.collector_filter_method === 'ai' || form.collector_filter_method === 'hybrid'"
                  class="space-y-2 rounded-[8px] border border-violet-500/30 bg-violet-500/6 p-2.5"
                >
                  <div class="flex flex-wrap items-center justify-between gap-2">
                    <label class="inline-flex items-center gap-1 text-xs font-medium text-violet-800 dark:text-violet-200">
                      <Sparkles class="h-3.5 w-3.5" />
                      AI 自然语言兴趣画像（用大白话写清你真正想看和想过滤的内容）
                    </label>
                    <div class="flex items-center gap-1.5 text-[11px]">
                      <span class="text-[var(--muted)]">最低相关度</span>
                      <input
                        v-model.number="form.collector_ai_min_score"
                        type="number"
                        step="0.05"
                        min="0"
                        max="1"
                        class="input !bg-[var(--surface)] w-16 py-0.5 text-center text-xs tabular-nums"
                      />
                      <button type="button" class="cursor-pointer rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)] hover:text-violet-600" @click="form.collector_ai_min_score = 0.55">宽松</button>
                      <button type="button" class="cursor-pointer rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-violet-600" @click="form.collector_ai_min_score = 0.65">标准</button>
                      <button type="button" class="cursor-pointer rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)] hover:text-violet-600" @click="form.collector_ai_min_score = 0.8">精选</button>
                    </div>
                  </div>
                  <textarea
                    v-model="form.collector_ai_interests"
                    rows="3"
                    class="input !bg-[var(--surface)] w-full text-xs"
                    placeholder="例如：重点关注大模型新品发布、开源项目重大更新、跨境支付政策变化与 AI 基础设施融资；自动过滤明星八卦、软文推广、标题党和水文。"
                  ></textarea>
                </div>

                <div>
                  <label class="mb-1 block text-[11px] text-[var(--muted)]">
                    TrendRadar <code class="mono">frequency_words.txt</code> 兼容规则（支持 <code class="mono">[GLOBAL_FILTER]</code> · <code class="mono">[主题]</code> · <code class="mono">+必选</code> · <code class="mono">!排除</code> · <code class="mono">/正则/ =&gt; 别名</code> · <code class="mono">@上限</code>）
                  </label>
                  <textarea
                    v-model="form.collector_keyword_rules"
                    rows="4"
                    class="input mono w-full !bg-[var(--surface)] text-xs"
                    placeholder="[GLOBAL_FILTER]&#10;抽奖&#10;招聘&#10;&#10;[AI 大模型]&#10;/openai|claude|deepseek/ => 头部大模型&#10;+发布&#10;@5"
                  ></textarea>
                </div>
                <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  <div>
                    <label class="mb-1 block text-[11px] text-[var(--muted)]">简单正向关键词（可选，逗号分隔，与上方规则并集生效）</label>
                    <input
                      v-model="form.collector_keywords_text"
                      class="input !bg-[var(--surface)] w-full text-xs"
                      placeholder="AI, 融资, 更新（均留空则全量收录）"
                    />
                  </div>
                  <div>
                    <label class="mb-1 block text-[11px] text-[var(--muted)]">全局排除黑名单关键词（命中即剔除）</label>
                    <input
                      v-model="form.collector_exclude_keywords_text"
                      class="input !bg-[var(--surface)] w-full text-xs"
                      placeholder="广告, 招聘, 抽奖, Giveaway"
                    />
                  </div>
                </div>
              </div>

              <!-- 排序权重、双展示维度、独立大盘风向标与自建热榜 API（可折叠保持清爽） -->
              <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/30 px-3 py-2">
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between text-xs font-medium text-[var(--ink-secondary)] hover:text-[var(--ink)]"
                  @click="showCollectorAdvanced = !showCollectorAdvanced"
                >
                  <span class="inline-flex items-center gap-1.5">
                    <SlidersHorizontal class="h-3.5 w-3.5 text-[var(--accent)]" />
                    展示维度、全网大盘风向标、三维热度权重与自建 NewsNow 接口
                  </span>
                  <span class="text-[11px] text-[var(--muted)]">
                    {{ form.collector_display_mode === 'platform' ? '按平台分栏' : '按主题分栏' }} · 大盘 {{ form.collector_standalone_platforms.length }} 站 · 权重 {{ form.collector_weight_rank }}/{{ form.collector_weight_frequency }}/{{ form.collector_weight_hotness }} · {{ showCollectorAdvanced ? '收起' : '展开微调' }}
                  </span>
                </button>
                <div v-if="showCollectorAdvanced" class="mt-3 space-y-3 border-t border-[var(--line-subtle)] pt-3 text-xs">
                  <!-- 双展示维度与新增专区 -->
                  <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    <div>
                      <label class="mb-1 block text-[11px] text-[var(--muted)]">简报主分组展示维度</label>
                      <AppSelect
                        v-model="form.collector_display_mode"
                        :options="[
                          { value: 'keyword', label: '📌 按主题关键词分栏（默认）' },
                          { value: 'platform', label: '📡 按来源平台分栏（微博/知乎/HN…）' },
                        ]"
                      />
                    </div>
                    <div class="flex items-end pb-1">
                      <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink)]">
                        <input v-model="form.collector_show_new_section" type="checkbox" />
                        <span>混合新旧热点时，置顶独立展示「🆕 本轮新增热点」专区</span>
                      </label>
                    </div>
                  </div>

                  <!-- 独立大盘风向标专区（不受任何关键词/AI 过滤，最多 3 站） -->
                  <div class="space-y-1.5 rounded-[8px] border border-teal-500/25 bg-teal-500/5 p-2.5">
                    <div class="flex flex-wrap items-center justify-between gap-2">
                      <span class="text-[11.5px] font-medium text-teal-800 dark:text-teal-200">
                        🌍 独立「全网大盘风向标」防信息茧房（不受关键词/AI 过滤，最多选 3 站 · 已选 {{ form.collector_standalone_platforms.length }}/3）
                      </span>
                      <div class="flex items-center gap-1.5 text-[11px]">
                        <span class="text-[var(--muted)]">每站取前</span>
                        <input
                          v-model.number="form.collector_standalone_top_n"
                          type="number"
                          min="1"
                          max="10"
                          class="input !bg-[var(--surface)] w-14 py-0.5 text-center text-xs tabular-nums"
                        />
                        <span class="text-[var(--muted)]">条</span>
                      </div>
                    </div>
                    <div class="flex flex-wrap gap-1.5">
                      <button
                        v-for="p in hotlistCatalog"
                        :key="`st_${p.id}`"
                        type="button"
                        class="cursor-pointer rounded-full px-2 py-0.5 text-[10.5px] font-medium transition"
                        :class="
                          form.collector_standalone_platforms.includes(p.id)
                            ? 'bg-teal-600 text-white shadow-xs'
                            : 'border border-[var(--line)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-teal-400/60'
                        "
                        @click="toggleStandalonePlatform(p.id)"
                      >
                        {{ p.label }}
                      </button>
                    </div>
                  </div>

                  <div class="flex flex-wrap items-center justify-between gap-2">
                    <span class="text-[11px] text-[var(--muted)]">一键应用排序偏好档位：</span>
                    <div class="flex flex-wrap gap-1.5">
                      <button type="button" class="btn btn-xs" @click="applyWeightPreset('balanced')">均衡热榜 (0.6/0.3/0.1)</button>
                      <button type="button" class="btn btn-xs" @click="applyWeightPreset('breaking')">抢先高位 (0.7/0.2/0.1)</button>
                      <button type="button" class="btn btn-xs" @click="applyWeightPreset('resonance')">多源共振 (0.3/0.5/0.2)</button>
                    </div>
                  </div>
                  <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
                    <div>
                      <label class="mb-1 block text-[11px] text-[var(--muted)]">🔥 高位高亮阈值 (Top N)</label>
                      <input v-model.number="form.collector_rank_threshold" type="number" min="1" max="50" class="input !bg-[var(--surface)] w-full text-xs" />
                    </div>
                    <div>
                      <label class="mb-1 block text-[11px] text-[var(--muted)]">排名权重 (rank)</label>
                      <input v-model.number="form.collector_weight_rank" type="number" step="0.1" min="0" max="10" class="input !bg-[var(--surface)] w-full text-xs" />
                    </div>
                    <div>
                      <label class="mb-1 block text-[11px] text-[var(--muted)]">频次/跨源权重 (freq)</label>
                      <input v-model.number="form.collector_weight_frequency" type="number" step="0.1" min="0" max="10" class="input !bg-[var(--surface)] w-full text-xs" />
                    </div>
                    <div>
                      <label class="mb-1 block text-[11px] text-[var(--muted)]">热度/时效权重 (hot)</label>
                      <input v-model.number="form.collector_weight_hotness" type="number" step="0.1" min="0" max="10" class="input !bg-[var(--surface)] w-full text-xs" />
                    </div>
                  </div>
                  <div>
                    <label class="mb-1 block text-[11px] text-[var(--muted)]">
                      自定义 NewsNow 兼容热榜 API 地址（可选，留空使用内置默认公共源；支持 <code class="mono">{id}</code> 占位符）
                    </label>
                    <input
                      v-model="form.collector_hotlist_api_url"
                      class="input mono !bg-[var(--surface)] w-full text-xs"
                      placeholder="https://your-newsnow.example.com/api/s"
                    />
                  </div>
                </div>
              </div>

              <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                <div class="sm:col-span-2">
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    日报标题模板（支持 <code class="mono">&#123;&#123;date&#125;&#125;</code> 自动替换今日日期）
                  </label>
                  <input
                    v-model="form.collector_header_title"
                    class="input w-full"
                    placeholder="📰 每日精选资讯 · {{date}}"
                  />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">消息格式</label>
                  <AppSelect
                    v-model="form.collector_parse_mode"
                    :options="[
                      { value: 'html', label: 'HTML 富文本（推荐）' },
                      { value: 'markdown', label: 'Markdown' },
                      { value: 'plain', label: '纯文本' },
                    ]"
                  />
                </div>
              </div>

              <div>
                <label class="mb-1 flex items-center gap-1 text-xs font-medium text-[var(--ink-secondary)]">
                  <ImageIcon class="h-3.5 w-3.5 text-purple-500" />
                  每日简报封面头图 URL（可选，公网 HTTPS 图片；长文将自动带封面分条发送不断行）
                </label>
                <input
                  v-model="form.collector_cover_image_url"
                  class="input mono w-full text-xs"
                  placeholder="https://example.com/daily-brief-banner.jpg"
                />
              </div>

              <div class="flex flex-wrap items-center gap-4 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/50 px-3.5 py-2.5 text-xs">
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.collector_use_ai" type="checkbox" />
                  <span class="font-medium">使用 AI 自动去重提炼每日简报（未配 AI 时自动降级结构化模板）</span>
                </label>
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.collector_no_webpage" type="checkbox" />
                  <span>禁用链接预览</span>
                </label>
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.collector_silent" type="checkbox" />
                  <span>静默推送</span>
                </label>
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.collector_pin_after_send" type="checkbox" />
                  <span>发群后尝试置顶</span>
                </label>
                <label class="flex cursor-pointer items-center gap-2 text-amber-700 dark:text-amber-300">
                  <input v-model="form.collector_review_mode" type="checkbox" />
                  <span class="font-medium">先审后发（进入待审草稿箱确认后再群发）</span>
                </label>
                <label class="flex cursor-pointer items-center gap-2 text-[var(--ink)]">
                  <input v-model="form.collector_notify_webhook" type="checkbox" />
                  <span>同步推送业务 Webhook</span>
                </label>
              </div>

              <div
                v-if="form.collector_review_mode"
                class="flex flex-wrap items-center gap-2 rounded-[8px] border border-amber-500/25 bg-amber-500/6 px-3 py-2 text-xs text-[var(--ink-secondary)]"
              >
                <span class="font-medium text-amber-700 dark:text-amber-300">审核超时兜底：</span>
                <span>草稿生成后</span>
                <input
                  v-model.number="form.collector_review_timeout_mins"
                  type="number"
                  min="0"
                  max="2880"
                  class="input w-20 text-xs"
                />
                <span>分钟仍无人审核则自动</span>
                <AppSelect
                  v-model="form.collector_review_timeout_action"
                  :options="[
                    { value: 'publish', label: '按原稿发布' },
                    { value: 'discard', label: '丢弃作废' },
                  ]"
                />
                <span class="text-[11px] text-[var(--muted)]">（0 = 一直等待人工；同角色生成新草稿时旧的待审草稿会自动作废，避免重复播报）</span>
              </div>

              <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div v-if="form.collector_use_ai">
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    自定义 AI 日报编排要求（可选）
                  </label>
                  <textarea
                    v-model="form.collector_digest_prompt"
                    rows="2"
                    class="input w-full text-xs"
                    placeholder="例如：按「重磅动态 / 行业工具 / 市场参考」三个板块分类，每条不超过 40 字…"
                  ></textarea>
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                    同步转发给托管 Telegram Bot 订阅者（可选）
                  </label>
                  <AppSelect
                    v-model="form.collector_notify_bot_id"
                    :options="botNotifyOptions"
                  />
                  <p class="mt-1 text-[11px] text-[var(--muted)]">
                    日报成功发群后，自动通过所选托管 Bot 向最多 200 位活跃订阅者同步推送一份。
                  </p>
                </div>
                <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div>
                    <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                      早报发布后自动接力暖群（跨角色联动，可选）
                    </label>
                    <AppSelect
                      v-model="form.collector_followup_role_id"
                      :options="engagerChainOptions"
                    />
                  </div>
                  <div>
                    <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                      接力暖群延迟（秒，30–1800）
                    </label>
                    <input
                      v-model.number="form.collector_followup_delay_secs"
                      type="number"
                      min="30"
                      max="1800"
                      class="input w-full"
                    />
                  </div>
                </div>
              </div>

              <!-- 同步分发至全渠道社媒收件箱（企微群机器人 / QQ / WhatsApp / LINE / Custom API） -->
              <div class="space-y-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 p-3 text-xs">
                <div class="flex items-center justify-between gap-2">
                  <span class="font-medium text-[var(--ink-secondary)]">
                    同步分发至全渠道社媒收件箱（企微群 / QQ / WhatsApp / LINE 等，已选 {{ form.collector_notify_omni_inbox_ids.length }}）
                  </span>
                  <span class="text-[11px] text-[var(--muted)]">HTML 标签将自动转为清晰纯文本推送</span>
                </div>
                <div v-if="omniNotifyOptions.length === 0" class="text-[11px] text-[var(--muted)]">
                  尚未在「全渠道社媒中心」接入可用的推送收件箱（如企业微信群机器人、QQ 群或自定义 API 通道）。
                </div>
                <div v-else class="flex flex-wrap gap-1.5">
                  <button
                    v-for="ib in omniNotifyOptions"
                    :key="ib.id"
                    type="button"
                    class="cursor-pointer rounded-full px-2.5 py-1 text-[11px] font-medium transition"
                    :class="
                      form.collector_notify_omni_inbox_ids.includes(ib.id)
                        ? 'bg-indigo-600 text-white shadow-xs'
                        : 'border border-[var(--line)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-indigo-400/60 hover:text-[var(--ink)]'
                    "
                    @click="toggleOmniNotifyInbox(ib.id)"
                  >
                    {{ ib.name }} · {{ ib.channel_label }}
                  </button>
                </div>
              </div>
            </template>
          </section>

          <!-- 5. 每日定时自动排班 -->
          <section class="space-y-3 border-t border-[var(--line-subtle)] pt-4">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="text-xs font-semibold uppercase tracking-wide text-[var(--muted)]">
                5. 每日自动排班与备注
              </div>
              <label class="flex cursor-pointer items-center gap-2 text-xs font-medium text-[var(--ink)]">
                <input v-model="form.schedule_enabled" type="checkbox" />
                <span>开启每日定时自动执行</span>
              </label>
            </div>

            <div class="grid grid-cols-1 gap-3 sm:grid-cols-4">
              <div class="sm:col-span-2">
                <div class="mb-1 flex items-center justify-between">
                  <label class="text-xs font-medium text-[var(--ink-secondary)]">每日触发时间（支持多时段逗号分隔）</label>
                </div>
                <input
                  v-model="form.schedule_time"
                  class="input mono w-full"
                  placeholder="09:00 或 10:00,15:00,21:00"
                />
                <div class="mt-1 flex flex-wrap gap-1">
                  <button
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                    @click="form.schedule_time = '09:00'"
                  >
                    早报 09:00
                  </button>
                  <button
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                    @click="form.schedule_time = '10:00,15:00,21:00'"
                  >
                    三餐活跃
                  </button>
                  <button
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                    @click="form.schedule_time = '09:00,20:00'"
                  >
                    早晚双更
                  </button>
                  <button
                    v-if="form.role_type === 'collector'"
                    type="button"
                    class="cursor-pointer rounded bg-indigo-500/12 px-1.5 py-0.5 text-[10.5px] font-medium text-indigo-700 hover:bg-indigo-500/20 dark:text-indigo-300"
                    title="早报当日汇总 + 盘中增量监控 + 晚间舆情复盘（TrendRadar 分时段策略）"
                    @click="form.schedule_time = '08:30@daily,12:00@incremental,16:00@incremental,21:00@daily:sentiment'"
                  >
                    🎯 分时段早中晚
                  </button>
                </div>
                <p v-if="form.role_type === 'collector'" class="mt-1 text-[10.5px] text-[var(--muted)]">
                  支持分时段策略覆盖：<code class="mono">HH:MM@模式:AI风格</code>（如 <code class="mono">08:30@daily,12:00@incremental,21:00@daily:sentiment</code>）
                </p>
              </div>
              <div>
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机抖动 (±分钟, 0–60)</label>
                <input v-model.number="form.schedule_jitter_mins" type="number" min="0" max="60" class="input w-full" />
                <div class="mt-1 flex gap-1">
                  <button type="button" class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)]" @click="form.schedule_jitter_mins = 0">准点</button>
                  <button type="button" class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)]" @click="form.schedule_jitter_mins = 10">±10m</button>
                  <button type="button" class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--accent)]" @click="form.schedule_jitter_mins = 20">±20m</button>
                </div>
              </div>
              <div class="grid grid-cols-2 gap-1.5">
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">窗口起</label>
                  <input v-model="form.active_start" class="input mono w-full" placeholder="09:00" />
                </div>
                <div>
                  <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">窗口止</label>
                  <input v-model="form.active_end" class="input mono w-full" placeholder="22:30" />
                </div>
              </div>
            </div>

            <div class="flex flex-wrap items-center justify-between gap-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-3 py-2 text-xs">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="font-medium text-[var(--ink-secondary)]">执行星期：</span>
                <button
                  type="button"
                  class="cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium transition"
                  :class="
                    form.schedule_weekdays.length === 0
                      ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                      : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="form.schedule_weekdays = []"
                >
                  每日
                </button>
                <button
                  type="button"
                  class="cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium transition"
                  :class="
                    formatWeekdaysSummary(form.schedule_weekdays) === '工作日'
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="form.schedule_weekdays = [1, 2, 3, 4, 5]"
                >
                  仅工作日
                </button>
                <button
                  type="button"
                  class="cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium transition"
                  :class="
                    formatWeekdaysSummary(form.schedule_weekdays) === '周末'
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="form.schedule_weekdays = [6, 7]"
                >
                  仅周末
                </button>
              </div>
              <div class="flex flex-wrap items-center gap-1">
                <button
                  v-for="wd in weekdayOptions"
                  :key="wd.value"
                  type="button"
                  class="flex h-6 w-7 cursor-pointer items-center justify-center rounded text-[11px] font-medium transition"
                  :class="
                    form.schedule_weekdays.includes(wd.value)
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'border border-[var(--line)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-[var(--accent-ring)]'
                  "
                  @click="toggleWeekdayInForm(wd.value)"
                >
                  {{ wd.label }}
                </button>
              </div>
            </div>

            <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div>
                <label class="mb-1 flex flex-wrap items-center justify-between gap-1 text-xs font-medium text-[var(--ink-secondary)]">
                  <span>通用热备替补账号标签（主号掉线/受限时自动拉健康号接管，可选）</span>
                  <span
                    v-if="formGeneralStandbyReserve.tag"
                    class="badge !px-1.5 !py-0 !text-[10px] tabular-nums"
                    :class="formGeneralStandbyReserve.depleted ? 'badge-red' : 'badge-green'"
                  >
                    {{
                      formGeneralStandbyReserve.depleted
                        ? '0 可替补（已枯竭）'
                        : `余 ${formGeneralStandbyReserve.unassignedHealthy} 号可替补`
                    }}
                  </span>
                </label>
                <input
                  v-model="form.standby_tag"
                  class="input w-full"
                  placeholder="例如：备用池 / 已转正"
                />
                <div v-if="allAccountTags.length > 0" class="mt-1 flex flex-wrap gap-1">
                  <button
                    v-for="tg in allAccountTags.slice(0, 5)"
                    :key="tg"
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]"
                    @click="form.standby_tag = tg"
                  >
                    #{{ tg }}
                  </button>
                </div>
              </div>
              <div>
                <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">内部备注（可选）</label>
                <input v-model="form.remark" class="input w-full" placeholder="记录适用项目、负责人或排班说明…" />
              </div>
            </div>
          </section>
        </div>

        <!-- 弹窗底栏 -->
        <div class="flex items-center justify-end gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3">
          <button type="button" class="btn btn-sm" :disabled="saving" @click="showEditor = false">
            取消
          </button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="saving" @click="submitRoleForm">
            <CheckCircle2 class="h-3.5 w-3.5" />
            {{ saving ? '保存中…' : form.id ? '保存修改' : '创建角色方案' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 群组目标选择器弹窗 -->
    <TargetPickerModal
      :open="showTargetPicker"
      :title="form.role_type === 'collector' ? '选择日报发布目标群组 / 频道' : '选择角色负责的目标群组'"
      :groups-only="form.role_type !== 'collector'"
      :initial-targets="form.target_groups"
      @close="showTargetPicker = false"
      @confirm="onTargetPickerConfirm"
    />

    <!-- 每日信息收集员：试抓 & 日报预览弹窗 -->
    <div
      v-if="previewRole"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-3 backdrop-blur-[2px] sm:p-5"
      @click.self="!previewLoading && closePreviewModal()"
    >
      <div class="flex max-h-[88vh] w-full max-w-3xl flex-col overflow-hidden rounded-[14px] border border-[var(--line)] bg-[var(--surface)] shadow-2xl">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">
              每日简报试抓预览 · {{ previewRole.name }}
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              仅实时抓取信息源并生成排版预览，不会向任何群组发送消息
            </p>
          </div>
          <button
            type="button"
            class="rounded-md p-1.5 text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]"
            @click="closePreviewModal"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="flex-1 space-y-3.5 overflow-y-auto px-5 py-4">
          <div v-if="previewLoading" class="flex flex-col items-center justify-center py-14 text-xs text-[var(--muted)]">
            <RefreshCw class="h-6 w-6 animate-spin text-[var(--accent)]" />
            <div class="mt-3 font-medium text-[var(--ink)]">正在抓取 RSS / 网页 / Telegram 源频道并编排简报…</div>
            <div class="mt-1">通常耗时 3–15 秒，请稍候</div>
          </div>

          <div
            v-else-if="previewError"
            class="rounded-[10px] border border-rose-500/30 bg-rose-500/10 p-4 text-xs text-rose-700 dark:text-rose-300"
          >
            {{ previewError }}
          </div>

          <template v-else-if="previewData">
            <!-- 状态汇总栏 -->
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <span v-if="previewData.report_mode" class="badge badge-blue">
                  {{ collectorReportModeLabel(previewData.report_mode) }}
                </span>
                <span class="badge badge-blue tabular-nums">筛选 {{ previewData.item_count }} 条</span>
                <span
                  v-if="previewData.new_item_count !== undefined"
                  class="badge badge-green tabular-nums"
                >
                  🆕 新增 {{ previewData.new_item_count }} 条
                </span>
                <span
                  v-if="(previewData.already_sent_count || 0) > 0"
                  class="badge badge-amber tabular-nums"
                  title="近 7 日已发群的重复条目在增量模式下会自动跳过"
                >
                  7日已发 {{ previewData.already_sent_count }} 条
                </span>
                <span class="badge" :class="previewData.used_ai ? 'badge-green' : 'badge-amber'">
                  {{ previewData.used_ai ? `AI · ${collectorAiModeLabel(previewData.ai_analysis_mode)}` : '结构化模板兜底' }}
                </span>
                <span v-if="previewData.ai_note" class="text-[11px] text-amber-600 dark:text-amber-300">
                  {{ previewData.ai_note }}
                </span>
              </div>
              <div class="flex items-center gap-1 rounded-[7px] bg-[var(--surface-alt)] p-0.5 text-xs">
                <button
                  type="button"
                  class="cursor-pointer rounded-[5px] px-2.5 py-1 font-medium transition"
                  :class="previewTab === 'digest' ? 'bg-[var(--surface)] text-[var(--ink)] shadow-xs' : 'text-[var(--muted)]'"
                  @click="previewTab = 'digest'"
                >
                  最终发群正文
                </button>
                <button
                  type="button"
                  class="cursor-pointer rounded-[5px] px-2.5 py-1 font-medium transition"
                  :class="previewTab === 'items' ? 'bg-[var(--surface)] text-[var(--ink)] shadow-xs' : 'text-[var(--muted)]'"
                  @click="previewTab = 'items'"
                >
                  原始条目 ({{ previewData.items.length }})
                </button>
              </div>
            </div>

            <!-- 抓取告警 -->
            <div
              v-if="previewData.warnings.length > 0"
              class="space-y-1 rounded-[9px] border border-amber-500/30 bg-amber-500/10 p-3 text-xs text-amber-800 dark:text-amber-200"
            >
              <div class="flex items-center gap-1.5 font-semibold">
                <AlertTriangle class="h-3.5 w-3.5 shrink-0" />
                部分信息源抓取提示 ({{ previewData.warnings.length }})
              </div>
              <ul class="list-disc space-y-0.5 pl-4 text-[11.5px]">
                <li v-for="(w, wi) in previewData.warnings" :key="wi">{{ w }}</li>
              </ul>
            </div>

            <!-- Tab 1: 最终发群正文 -->
            <div v-if="previewTab === 'digest'">
              <div
                v-if="!previewData.digest_text"
                class="rounded-[10px] border border-dashed border-[var(--line)] py-10 text-center text-xs text-[var(--muted)]"
              >
                当前回溯时间窗与关键词条件下未采集到符合条件的新资讯
              </div>
              <pre
                v-else
                class="max-h-[45vh] overflow-y-auto whitespace-pre-wrap break-words rounded-[10px] border border-[var(--line)] bg-[var(--surface-alt)]/60 p-4 font-sans text-[12.5px] leading-relaxed text-[var(--ink)]"
              >{{ previewData.digest_text }}</pre>
            </div>

            <!-- Tab 2: 原始条目列表 -->
            <div v-else class="space-y-2">
              <div
                v-if="previewData.items.length === 0"
                class="rounded-[10px] border border-dashed border-[var(--line)] py-10 text-center text-xs text-[var(--muted)]"
              >
                暂无原始采集条目
              </div>
              <div
                v-for="(it, idx) in previewData.items"
                :key="idx"
                class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 p-3 text-xs"
              >
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span
                      v-if="it.rank"
                      class="badge tabular-nums"
                      :class="it.is_top_rank ? 'badge-red' : 'badge-gray'"
                    >
                      {{ it.is_top_rank ? `🔥#${it.rank}` : `#${it.rank}` }}
                    </span>
                    <span
                      v-if="it.rank_delta != null && it.rank_delta !== 0"
                      class="badge tabular-nums"
                      :class="it.rank_delta > 0 ? 'badge-green' : 'badge-gray'"
                    >
                      {{ it.rank_delta >= 5 ? `🚀↑${it.rank_delta}` : it.rank_delta > 0 ? `📈↑${it.rank_delta}` : `📉↓${Math.abs(it.rank_delta)}` }}
                    </span>
                    <span v-if="it.is_new" class="badge badge-green">🆕 新增</span>
                    <span v-if="(it.appearances || 0) >= 2" class="badge badge-gray tabular-nums">
                      在榜×{{ it.appearances }}
                    </span>
                    <span v-if="it.ai_relevance_score != null" class="badge badge-blue tabular-nums">
                      AI {{ it.ai_relevance_score.toFixed(2) }}
                    </span>
                    <span v-if="it.topic_group" class="badge badge-blue">{{ it.topic_group }}</span>
                    <span class="badge badge-gray">{{ sourceKindLabel(it.source_kind) }}</span>
                    <span class="font-medium text-[var(--muted)]">{{ it.source_label }}</span>
                    <span
                      v-if="(it.cross_source_count || 0) >= 2"
                      class="badge badge-amber tabular-nums"
                    >
                      多源×{{ it.cross_source_count }}
                    </span>
                    <span
                      v-if="(it.hot_score || 0) > 0"
                      class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] font-medium tabular-nums text-[var(--muted)]"
                    >
                      热度 {{ it.hot_score?.toFixed(1) }}
                    </span>
                    <span v-if="it.hot_value" class="text-[10.5px] text-rose-600 dark:text-rose-300">
                      {{ it.hot_value }}
                    </span>
                    <span
                      v-if="(previewData.already_sent_indices || []).includes(idx)"
                      class="badge badge-amber"
                    >
                      近7日已发
                    </span>
                  </div>
                  <span v-if="it.published_at" class="tabular-nums text-[11px] text-[var(--muted)]">
                    {{ it.published_at }}
                  </span>
                </div>
                <div class="mt-1.5 font-semibold text-[var(--ink)]">{{ it.title }}</div>
                <p v-if="it.ai_reason" class="mt-0.5 text-[11px] text-violet-700 dark:text-violet-300">
                  ✨ AI 筛选理由：{{ it.ai_reason }}
                </p>
                <p v-if="it.summary" class="mt-1 line-clamp-2 text-[11.5px] leading-relaxed text-[var(--ink-secondary)]">
                  {{ it.summary }}
                </p>
                <a
                  v-if="it.url"
                  :href="it.url"
                  target="_blank"
                  rel="noopener noreferrer"
                  class="mt-1.5 inline-flex items-center gap-1 text-[11px] text-[var(--accent)] hover:underline"
                >
                  <ExternalLink class="h-3 w-3" />
                  <span class="max-w-md truncate">{{ it.url }}</span>
                </a>
              </div>

              <!-- 底部独立全网大盘风向标（不受过滤） -->
              <div
                v-if="(previewData.standalone_items || []).length > 0"
                class="mt-3 rounded-[9px] border border-teal-500/30 bg-teal-500/6 p-3 text-xs"
              >
                <div class="mb-2 flex items-center justify-between font-semibold text-teal-800 dark:text-teal-200">
                  <span>🌍 全网大盘风向标（不受过滤 · {{ previewData.standalone_items!.length }} 条）</span>
                </div>
                <ul class="space-y-1.5">
                  <li
                    v-for="(st, sidx) in previewData.standalone_items"
                    :key="`st_prev_${sidx}`"
                    class="flex flex-wrap items-center gap-1.5 text-[11.5px]"
                  >
                    <span class="badge badge-gray shrink-0">{{ st.source_label }}</span>
                    <span v-if="st.rank" class="font-semibold tabular-nums text-teal-700 dark:text-teal-300">#{{ st.rank }}</span>
                    <a
                      v-if="st.url"
                      :href="st.url"
                      target="_blank"
                      rel="noopener noreferrer"
                      class="text-[var(--ink)] hover:text-[var(--accent)] hover:underline"
                    >
                      {{ st.title }}
                    </a>
                    <span v-else class="text-[var(--ink)]">{{ st.title }}</span>
                  </li>
                </ul>
              </div>
            </div>
          </template>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3">
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="previewData?.digest_text"
              type="button"
              class="btn btn-xs"
              @click="copyDigestText"
            >
              <Copy class="h-3 w-3" />
              复制正文
            </button>
            <button
              v-if="(previewData?.seen_history_count || 0) > 0"
              type="button"
              class="btn btn-xs"
              :disabled="clearingSeen || previewLoading"
              title="清空近 7 日已发群资讯的跨运行去重记录，允许重新发布"
              @click="clearPreviewSeenHistory"
            >
              <RotateCcw class="h-3 w-3" />
              {{ clearingSeen ? '清空中…' : `清空去重历史 (${previewData?.seen_history_count})` }}
            </button>
          </div>
          <div class="flex items-center gap-2">
            <button type="button" class="btn btn-sm" @click="closePreviewModal">关闭</button>
            <button
              v-if="previewData?.digest_text && previewRole"
              type="button"
              class="btn btn-primary btn-sm"
              @click="runPreviewedRoleNow"
            >
              <Play class="h-3.5 w-3.5" />
              立即采集并发群
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- 气氛活跃员：AI 拟人语气试听预览弹窗 -->
    <div
      v-if="engagePreviewRole"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-3 backdrop-blur-[2px] sm:p-5"
      @click.self="!engagePreviewLoading && closeEngagePreview()"
    >
      <div class="flex max-h-[86vh] w-full max-w-2xl flex-col overflow-hidden rounded-[14px] border border-[var(--line)] bg-[var(--surface)] shadow-2xl">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">
              气氛活跃员发言试听 · {{ engagePreviewRole.name }}
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              不连接账号、不向任何群发消息，仅模拟近期聊天上下文验证人设风格与话术效果
            </p>
          </div>
          <button
            type="button"
            class="rounded-md p-1.5 text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]"
            @click="closeEngagePreview"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="flex-1 space-y-3.5 overflow-y-auto px-5 py-4 text-xs">
          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">模拟群名称</label>
              <input v-model="engagePreviewGroup" class="input w-full" placeholder="核心交流群" />
            </div>
            <div>
              <label class="mb-1 block font-medium text-[var(--ink-secondary)]">快捷场景预设</label>
              <div class="flex flex-wrap gap-1.5 pt-1">
                <button
                  v-for="sc in engagePreviewScenarios"
                  :key="sc.label"
                  type="button"
                  class="cursor-pointer rounded bg-[var(--surface-alt)] px-2 py-1 text-[11px] font-medium text-[var(--accent)] hover:bg-[var(--surface-hover)]"
                  @click="engagePreviewSamplesText = sc.lines; runEngagePreview()"
                >
                  {{ sc.label }}
                </button>
              </div>
            </div>
          </div>

          <div>
            <label class="mb-1 block font-medium text-[var(--ink-secondary)]">
              模拟最近群聊记录（每行一条，格式「昵称：发言内容」）
            </label>
            <textarea
              v-model="engagePreviewSamplesText"
              rows="3"
              class="input w-full text-xs"
              placeholder="老陈：今天行情怎么看？"
            ></textarea>
          </div>

          <div v-if="engagePreviewLoading" class="flex items-center justify-center gap-2 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/50 py-8 text-[var(--muted)]">
            <RefreshCw class="h-4 w-4 animate-spin text-[var(--accent)]" />
            <span>正在生成模拟接话预览…</span>
          </div>

          <div
            v-else-if="engagePreviewError"
            class="rounded-[10px] border border-rose-500/30 bg-rose-500/10 p-3 text-rose-700 dark:text-rose-300"
          >
            {{ engagePreviewError }}
          </div>

          <div v-else-if="engagePreviewData" class="space-y-3">
            <div class="rounded-[10px] border border-[var(--line)] bg-[var(--surface-alt)]/55 p-3.5">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex items-center gap-1.5">
                  <span class="badge" :class="engagePreviewData.used_ai ? 'badge-green' : 'badge-amber'">
                    {{ engagePreviewData.used_ai ? 'AI 拟人接话输出' : '话术池兜底输出' }}
                  </span>
                  <span v-if="engagePreviewData.sample_emoji" class="badge badge-blue">
                    模拟表态 {{ engagePreviewData.sample_emoji }}
                  </span>
                </div>
                <span v-if="engagePreviewData.ai_note" class="text-[11px] text-amber-600 dark:text-amber-300">
                  {{ engagePreviewData.ai_note }}
                </span>
              </div>
              <div class="mt-2.5 whitespace-pre-wrap rounded-[8px] bg-[var(--surface)] p-3 text-[13px] leading-relaxed text-[var(--ink)]">
                {{ engagePreviewData.reply_text || '（未生成发言，请开启 AI 引擎或填写至少一条备用话术）' }}
              </div>
            </div>

            <div
              v-if="engagePreviewData.used_ai && engagePreviewData.fallback_sample"
              class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 p-3"
            >
              <div class="text-[11px] font-medium text-[var(--muted)]">Spintax 备用话术池随机抽样预览：</div>
              <div class="mt-1 text-xs text-[var(--ink-secondary)]">{{ engagePreviewData.fallback_sample }}</div>
            </div>

            <div
              v-if="(engagePreviewData.group_pool_status || []).length > 0"
              class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 p-3"
            >
              <div class="flex items-center justify-between gap-2 text-[11px] font-medium text-[var(--muted)]">
                <span>各目标群近 5 日防复读余量</span>
                <span class="tabular-nums">话术池共 {{ engagePreviewData.script_pool_total || 0 }} 句</span>
              </div>
              <ul class="mt-1.5 max-h-40 space-y-1 overflow-y-auto text-xs">
                <li
                  v-for="g in engagePreviewData.group_pool_status"
                  :key="g.group_id"
                  class="flex items-center justify-between gap-2 rounded-[6px] bg-[var(--surface)] px-2 py-1"
                >
                  <span class="min-w-0 truncate text-[var(--ink-secondary)]">{{ g.group_title || g.group_id }}</span>
                  <span class="shrink-0 tabular-nums text-[var(--muted)]">
                    已说 {{ g.memory_lines }} 句 ·
                    <span
                      :class="(engagePreviewData.script_pool_total || 0) > 0 && g.fresh_scripts === 0
                        ? 'font-medium text-rose-600 dark:text-rose-300'
                        : (engagePreviewData.script_pool_total || 0) > 0 && g.fresh_scripts <= 2
                          ? 'font-medium text-amber-600 dark:text-amber-300'
                          : ''"
                    >
                      新鲜话术 {{ g.fresh_scripts }} 句
                    </span>
                  </span>
                </li>
              </ul>
              <p
                v-if="(engagePreviewData.script_pool_total || 0) > 0 && engagePreviewData.group_pool_status!.some((g) => g.fresh_scripts === 0)"
                class="mt-1.5 text-[11px] text-rose-600 dark:text-rose-300"
              >
                部分群话术池已在近 5 日全部用过，未开 AI 时将被迫复读，建议补充更多话术或开启 AI 拟人。
              </p>
            </div>
          </div>
        </div>

        <div class="flex items-center justify-end gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3">
          <button type="button" class="btn btn-sm" @click="closeEngagePreview">关闭</button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="engagePreviewLoading"
            @click="runEngagePreview"
          >
            <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': engagePreviewLoading }" />
            再生成一条
          </button>
        </div>
      </div>
    </div>

    <!-- 每日信息收集员：待审核日报草稿箱弹窗 -->
    <div
      v-if="showDraftsModal"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-3 backdrop-blur-[2px] sm:p-5"
      @click.self="!draftActionBusy && (showDraftsModal = false)"
    >
      <div class="flex max-h-[88vh] w-full max-w-4xl flex-col overflow-hidden rounded-[14px] border border-[var(--line)] bg-[var(--surface)] shadow-2xl">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">
              每日简报待审草稿箱（{{ pendingDrafts.length }} 份待审）
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              支持在线审校与微调正文，确认无误后一键推送到全部绑定目标群及联动渠道
            </p>
          </div>
          <button
            type="button"
            class="rounded-md p-1.5 text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]"
            :disabled="draftActionBusy"
            @click="showDraftsModal = false"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="grid flex-1 grid-cols-1 overflow-hidden md:grid-cols-3">
          <!-- 左侧草稿列表 -->
          <div class="max-h-56 space-y-2 overflow-y-auto border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/40 p-3 md:max-h-none md:border-r md:border-b-0">
            <div class="flex items-center justify-between gap-1.5">
              <div class="inline-flex rounded-[6px] bg-[var(--surface)] p-0.5 text-[11px]">
                <button
                  type="button"
                  class="cursor-pointer rounded-[4px] px-2 py-0.5 font-medium transition"
                  :class="
                    draftStatusFilter === 'all'
                      ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                      : 'text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="draftStatusFilter = 'all'"
                >
                  全部 ({{ store.roleDigestDrafts.length }})
                </button>
                <button
                  type="button"
                  class="cursor-pointer rounded-[4px] px-2 py-0.5 font-medium transition"
                  :class="
                    draftStatusFilter === 'pending'
                      ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                      : 'text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="draftStatusFilter = 'pending'"
                >
                  待审 ({{ pendingDrafts.length }})
                </button>
              </div>
              <button
                v-if="processedDraftsCount > 0"
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-rose-600 dark:hover:text-rose-400"
                :disabled="draftActionBusy"
                title="一键清理已发布或已丢弃的历史草稿，仅保留待审草稿"
                @click="clearProcessedDrafts"
              >
                清历史 ({{ processedDraftsCount }})
              </button>
            </div>
            <div v-if="filteredDrafts.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
              {{ draftStatusFilter === 'pending' ? '当前无待审日报草稿' : '暂无日报草稿' }}
            </div>
            <button
              v-for="d in filteredDrafts"
              :key="d.id"
              type="button"
              class="w-full cursor-pointer rounded-[8px] border p-2.5 text-left text-xs transition"
              :class="
                activeDraft?.id === d.id
                  ? 'border-[var(--accent)] bg-[var(--accent-soft)]'
                  : 'border-transparent bg-[var(--surface)] hover:border-[var(--line)]'
              "
              @click="selectDraftInModal(d)"
            >
              <div class="flex items-center justify-between gap-1.5">
                <span class="truncate font-semibold text-[var(--ink)]">{{ d.role_name }}</span>
                <span
                  class="badge shrink-0"
                  :class="d.status === 'pending' ? 'badge-amber' : d.status === 'published' ? 'badge-green' : 'badge-gray'"
                >
                  {{ d.status === 'pending' ? '待审' : d.status === 'published' ? '已发' : '已弃' }}
                </span>
              </div>
              <div class="mt-1 flex items-center justify-between text-[10.5px] text-[var(--muted)] tabular-nums">
                <span>{{ d.item_count }} 条 · {{ d.target_groups.length }} 群</span>
                <span>{{ d.created_at.slice(5, 16) }}</span>
              </div>
              <div v-if="draftAutoDeadline(d)" class="mt-0.5 truncate text-[10.5px] text-amber-600 dark:text-amber-300">
                {{ draftAutoDeadline(d) }}
              </div>
            </button>
          </div>

          <!-- 右侧审核编辑区 -->
          <div class="flex flex-1 flex-col space-y-3 overflow-y-auto p-4 md:col-span-2">
            <div v-if="!activeDraft" class="py-12 text-center text-xs text-[var(--muted)]">
              请从左侧选择一份日报草稿进行审核
            </div>
            <template v-else>
              <div class="flex flex-wrap items-center gap-1.5 text-xs">
                <span class="badge badge-blue">{{ activeDraft.role_name }}</span>
                <span class="badge badge-gray tabular-nums">{{ activeDraft.item_count }} 条资讯</span>
                <span class="badge" :class="activeDraft.used_ai ? 'badge-green' : 'badge-amber'">
                  {{ activeDraft.used_ai ? 'AI 整理' : '模板生成' }}
                </span>
                <span class="badge badge-gray">{{ activeDraft.parse_mode.toUpperCase() }}</span>
                <span class="text-[11px] text-[var(--muted)]">
                  发布至 {{ activeDraft.target_groups.length }} 个群组
                </span>
                <span
                  v-if="draftAutoDeadline(activeDraft)"
                  class="badge badge-amber"
                  title="该角色开启了审核超时兜底，到点仍未处理将由系统自动执行"
                >
                  {{ draftAutoDeadline(activeDraft) }}
                </span>
              </div>

              <div
                v-if="activeDraft.warnings.length > 0"
                class="rounded-[8px] border border-amber-500/30 bg-amber-500/10 p-2.5 text-[11.5px] text-amber-800 dark:text-amber-200"
              >
                采集提示：{{ activeDraft.warnings.slice(0, 3).join('；') }}
              </div>

              <div class="flex-1">
                <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
                  <label class="block text-xs font-medium text-[var(--ink-secondary)]">
                    可在线微调待发正文（审核通过后将严格按此正文群发）
                  </label>
                  <div class="flex items-center gap-2 text-[11px] text-[var(--muted)] tabular-nums">
                    <span :class="draftEditUtf16Len > 16000 ? 'font-semibold text-rose-600 dark:text-rose-400' : ''">
                      {{ draftEditUtf16Len }} / 16000 字{{
                        draftEstimatedChunks > 1 ? ` · 自动拆分为 ${draftEstimatedChunks} 条连发` : ''
                      }}
                    </span>
                    <button
                      v-if="draftEditText.trim()"
                      type="button"
                      class="btn btn-xs !py-0"
                      @click="copyActiveDraftText"
                    >
                      <Copy class="h-3 w-3" />
                      复制
                    </button>
                  </div>
                </div>
                <textarea
                  v-model="draftEditText"
                  rows="13"
                  class="input w-full font-sans text-[12.5px] leading-relaxed"
                  :readonly="activeDraft.status !== 'pending'"
                ></textarea>
                <div
                  v-if="draftEditHtmlWarning"
                  class="mt-1.5 rounded-[6px] border border-rose-300/80 bg-rose-50/80 px-2.5 py-1.5 text-[11.5px] font-medium text-rose-700 dark:border-rose-500/35 dark:bg-rose-500/10 dark:text-rose-200"
                >
                  ⚠ {{ draftEditHtmlWarning }}
                </div>
              </div>
            </template>
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3">
          <button
            v-if="activeDraft"
            type="button"
            class="btn btn-danger btn-xs"
            :disabled="draftActionBusy"
            @click="discardActiveDraft"
          >
            <Trash2 class="h-3 w-3" />
            丢弃草稿
          </button>
          <span v-else></span>
          <div class="flex flex-wrap items-center gap-2">
            <button
              v-if="activeDraft && (draftEditText.trim() || activeDraft.digest_text.trim())"
              type="button"
              class="btn btn-sm"
              :disabled="draftActionBusy"
              title="将这份简报正文、排版格式与目标群一键带入「批量群发」进行二次跨群分发"
              @click="reuseActiveDraftInBroadcast"
            >
              <CopyPlus class="h-3.5 w-3.5 text-[var(--accent)]" />
              复用至批量群发
            </button>
            <button type="button" class="btn btn-sm" :disabled="draftActionBusy" @click="showDraftsModal = false">
              关闭
            </button>
            <button
              v-if="activeDraft && activeDraft.status === 'pending'"
              type="button"
              class="btn btn-primary btn-sm"
              :disabled="draftActionBusy"
              @click="publishActiveDraft"
            >
              <Send class="h-3.5 w-3.5" />
              {{ draftActionBusy ? '提交发布中…' : '批准并发布到群' }}
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- 每日信息收集员：信息源健康诊断弹窗 -->
    <div
      v-if="healthModalRole"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-3 backdrop-blur-[2px] sm:p-5"
      @click.self="healthModalRole = null"
    >
      <div class="flex max-h-[84vh] w-full max-w-2xl flex-col overflow-hidden rounded-[14px] border border-[var(--line)] bg-[var(--surface)] shadow-2xl">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">
              信息源健康诊断 · {{ healthModalRole.name }}
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              展示该收集员最近各 RSS / 网页 / TG 源频道的抓取结果与连续报错明细
            </p>
          </div>
          <button
            type="button"
            class="rounded-md p-1.5 text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]"
            @click="healthModalRole = null"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="flex-1 space-y-2.5 overflow-y-auto px-5 py-4 text-xs">
          <div
            v-if="healthModalRecords.length === 0"
            class="rounded-[10px] border border-dashed border-[var(--line)] py-10 text-center text-[var(--muted)]"
          >
            尚无源抓取记录，请先执行一次「预览日报」或「立即运行」
          </div>
          <div
            v-for="rec in healthModalRecords"
            :key="`${rec.source_kind}_${rec.source_key}`"
            class="rounded-[10px] border p-3"
            :class="
              rec.consecutive_failures >= 2
                ? 'border-rose-500/35 bg-rose-500/8'
                : rec.consecutive_failures === 1
                  ? 'border-amber-500/35 bg-amber-500/8'
                  : 'border-[var(--line-subtle)] bg-[var(--surface-alt)]/45'
            "
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1.5">
                <span class="badge badge-gray shrink-0">{{ sourceKindLabel(rec.source_kind) }}</span>
                <span class="mono truncate font-medium text-[var(--ink)]" :title="rec.source_key">
                  {{ rec.source_key }}
                </span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <span
                  class="badge"
                  :class="
                    rec.consecutive_failures >= 2
                      ? 'badge-red'
                      : rec.consecutive_failures === 1
                        ? 'badge-amber'
                        : 'badge-green'
                  "
                >
                  {{
                    rec.consecutive_failures >= 2
                      ? `连续失败 ${rec.consecutive_failures} 次`
                      : rec.consecutive_failures === 1
                        ? '最近 1 次失败'
                        : '抓取正常'
                  }}
                </span>
                <button
                  v-if="rec.consecutive_failures >= 1"
                  type="button"
                  class="btn btn-xs text-rose-600 hover:bg-rose-500/10 dark:text-rose-300"
                  :disabled="pruningHealthSources"
                  title="从当前收集员角色中直接移除该异常信息源"
                  @click="pruneSourcesFromHealthModal([rec.source_key])"
                >
                  剔除此源
                </button>
              </div>
            </div>
            <div class="mt-2 flex flex-wrap items-center gap-3 text-[11px] text-[var(--muted)] tabular-nums">
              <span>最近条数：{{ rec.last_item_count }} 条</span>
              <span v-if="rec.last_ok_at">最近成功：{{ rec.last_ok_at }}</span>
              <span v-if="rec.last_error_at">最近失败：{{ rec.last_error_at }}</span>
            </div>
            <div
              v-if="rec.last_error"
              class="mt-2 rounded-[7px] bg-rose-500/12 px-2.5 py-1.5 text-[11.5px] leading-relaxed text-rose-800 dark:text-rose-200"
            >
              报错原因：{{ rec.last_error }}
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3">
          <div>
            <button
              v-if="healthModalFaultyKeys.length > 0"
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="pruningHealthSources"
              title="从该收集员方案中一键移除所有连续失败 ≥2 次的信息源并同步清除报错预警"
              @click="pruneSourcesFromHealthModal(healthModalFaultyKeys)"
            >
              <Trash2 class="h-3 w-3" />
              {{
                pruningHealthSources
                  ? '剔除中…'
                  : `一键剔除连续失败源 (${healthModalFaultyKeys.length})`
              }}
            </button>
          </div>
          <div class="flex items-center gap-2">
            <button type="button" class="btn btn-sm" @click="healthModalRole = null">关闭</button>
            <button type="button" class="btn btn-primary btn-sm" @click="editRoleFromHealthModal">
              <Pencil class="h-3.5 w-3.5" />
              去编辑信息源
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- 30 日历史情报归档库 · 话题趋势走势图 & AI 专题周报弹窗 -->
    <div
      v-if="showIntelModal"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
      @click.self="!intelSummarizing && (showIntelModal = false)"
    >
      <div class="flex max-h-[90vh] w-full max-w-4xl flex-col overflow-hidden rounded-[14px] border border-[var(--line)] bg-[var(--surface)] shadow-2xl">
        <div class="flex items-center justify-between gap-3 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="flex items-center gap-2.5">
            <BarChart3 class="h-4.5 w-4.5 text-indigo-500" />
            <div>
              <h3 class="text-sm font-semibold text-[var(--ink)]">历史情报归档库 · 话题生命周期走势 &amp; AI 专题周报</h3>
              <p class="text-[11px] text-[var(--muted)]">自动留存收集员近 30 日高热情报，支持全文检索、趋势研判与一键生成专题报告</p>
            </div>
          </div>
          <button
            type="button"
            class="cursor-pointer rounded-md p-1 text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]"
            :disabled="intelSummarizing"
            @click="showIntelModal = false"
          >
            <X class="h-4 w-4" />
          </button>
        </div>

        <!-- 检索与筛选栏 -->
        <div class="flex flex-wrap items-center gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3">
          <div class="relative min-w-[180px] flex-1">
            <Search class="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="intelQuery"
              class="input !bg-[var(--surface)] w-full pl-8 text-xs"
              placeholder="输入话题关键词（如 DeepSeek / BTC / 降息）回车检索…"
              @keyup.enter="loadIntelArchive"
            />
          </div>
          <select
            v-model="intelRoleId"
            class="input !bg-[var(--surface)] w-36 text-xs"
            @change="loadIntelArchive"
          >
            <option value="">全部收集员</option>
            <option v-for="cr in collectorRolesList" :key="cr.id" :value="cr.id">{{ cr.name }}</option>
          </select>
          <select
            v-model="intelSourceKind"
            class="input !bg-[var(--surface)] w-28 text-xs"
            @change="loadIntelArchive"
          >
            <option value="all">全部来源</option>
            <option value="hotlist">全网热榜</option>
            <option value="search">联网搜索</option>
            <option value="rss">RSS</option>
            <option value="web">网页</option>
            <option value="telegram">TG 频道</option>
          </select>
          <div class="inline-flex rounded-[7px] border border-[var(--line)] bg-[var(--surface)] p-0.5 text-[11px]">
            <button
              v-for="d in ([7, 14, 30] as const)"
              :key="d"
              type="button"
              class="cursor-pointer rounded-[5px] px-2 py-0.5 font-medium transition"
              :class="intelDays === d ? 'bg-[var(--accent)] text-white' : 'text-[var(--muted)] hover:text-[var(--ink)]'"
              @click="intelDays = d; loadIntelArchive()"
            >
              近{{ d }}天
            </button>
          </div>
          <button type="button" class="btn btn-primary btn-xs" :disabled="intelLoading" @click="loadIntelArchive">
            <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': intelLoading }" />
            查询
          </button>
        </div>

        <div class="flex-1 space-y-4 overflow-y-auto px-5 py-4">
          <!-- 话题生命周期走势图卡 -->
          <div
            v-if="intelData?.trend"
            class="rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 p-3.5"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-2 text-xs">
                <TrendingUp class="h-4 w-4 text-indigo-500" />
                <span class="font-semibold text-[var(--ink)]">话题生命周期趋势</span>
                <span class="badge" :class="intelLifecycleBadgeClass(intelData.trend.lifecycle)">
                  {{ intelData.trend.lifecycle }}
                </span>
                <span class="text-[var(--muted)] tabular-nums">
                  共 {{ intelData.trend.total_entries }} 条 · 活跃 {{ intelData.trend.active_days }}/{{ intelData.trend.days }} 天
                </span>
                <span v-if="intelData.trend.best_rank" class="badge badge-red tabular-nums">
                  最高登顶 #{{ intelData.trend.best_rank }}
                </span>
              </div>
              <div v-if="intelData.trend.top_platforms.length > 0" class="flex flex-wrap items-center gap-1 text-[10.5px]">
                <span
                  v-for="p in intelData.trend.top_platforms.slice(0, 4)"
                  :key="p.label"
                  class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[var(--ink-secondary)] ring-1 ring-[var(--line-subtle)] tabular-nums"
                >
                  {{ p.label }} ×{{ p.count }}
                </span>
              </div>
            </div>
            <p class="mt-1.5 text-[11.5px] text-[var(--ink-secondary)]">{{ intelData.trend.summary_text }}</p>

            <!-- 按日热度柱状图 -->
            <div
              v-if="intelData.trend.daily_series.length > 0"
              class="mt-3 flex h-24 items-end gap-1 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 pt-3 pb-2"
            >
              <div
                v-for="b in intelData.trend.daily_series"
                :key="b.date"
                class="group flex h-full flex-1 flex-col items-center justify-end gap-1"
                :title="`${b.date} · ${b.count} 条${b.best_rank ? ` · 最高榜 #${b.best_rank}` : ''}${b.avg_score > 0 ? ` · 均分 ${b.avg_score}` : ''}`"
              >
                <div
                  class="w-full max-w-[22px] rounded-t transition-all"
                  :class="b.count > 0 ? 'bg-indigo-500/80 group-hover:bg-indigo-500' : 'bg-[var(--line-subtle)]'"
                  :style="{ height: b.count > 0 ? `${Math.max(12, Math.round((b.count / intelMaxBucketCount) * 100))}%` : '3px' }"
                />
                <span class="hidden text-[9px] tabular-nums text-[var(--muted)] sm:block">
                  {{ intelData.trend.daily_series.length <= 14 ? b.short_date : b.short_date.slice(3) }}
                </span>
              </div>
            </div>
          </div>

          <!-- 一键生成 AI 专题情报周报操作条 -->
          <div class="flex flex-wrap items-center justify-between gap-2 rounded-[10px] border border-indigo-500/25 bg-indigo-500/6 px-3.5 py-2.5 text-xs">
            <div class="flex flex-wrap items-center gap-2">
              <Sparkles class="h-4 w-4 text-indigo-500" />
              <span class="font-medium text-[var(--ink)]">一键基于当前检索结果生成跨天 AI 专题周报</span>
            </div>
            <div class="flex flex-wrap items-center gap-2">
              <select
                v-model="intelSaveDraftRoleId"
                class="input !bg-[var(--surface)] w-44 text-xs"
                title="可选：生成后同步存入该收集员的待审草稿箱，方便直接审发到群"
              >
                <option value="">仅弹窗预览（不存草稿箱）</option>
                <option v-for="cr in collectorRolesList" :key="`sv_${cr.id}`" :value="cr.id">
                  同步存入：{{ cr.name }}
                </option>
              </select>
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="intelSummarizing || !intelData || intelData.entries.length === 0"
                @click="runIntelSummarize"
              >
                <Sparkles class="h-3 w-3" />
                {{ intelSummarizing ? 'AI 汇总中…' : '✨ AI 生成专题周报' }}
              </button>
            </div>
          </div>

          <!-- 生成的专题周报展示 -->
          <div
            v-if="intelReport"
            class="space-y-2 rounded-[10px] border border-indigo-500/35 bg-[var(--surface-alt)]/55 p-3.5"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex items-center gap-2 text-xs font-semibold text-[var(--ink)]">
                <span>📝 跨天专题情报报告（基于 {{ intelReport.source_count }} 条归档）</span>
                <span class="badge" :class="intelReport.used_ai ? 'badge-green' : 'badge-gray'">
                  {{ intelReport.used_ai ? 'AI 深度提炼' : '结构化模板' }}
                </span>
                <span v-if="intelReport.saved_draft_id" class="badge badge-amber">已存入待审草稿箱</span>
              </div>
              <button type="button" class="btn btn-xs" @click="copyIntelReportText">
                <Copy class="h-3 w-3" />
                复制全文
              </button>
            </div>
            <p v-if="intelReport.ai_note" class="text-[11px] text-amber-700 dark:text-amber-300">
              {{ intelReport.ai_note }}
            </p>
            <pre class="max-h-60 overflow-y-auto whitespace-pre-wrap break-words rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3 font-sans text-xs leading-relaxed text-[var(--ink)]">{{ intelReport.report_text }}</pre>
          </div>

          <!-- 归档情报明细列表 -->
          <div v-if="intelLoading && !intelData" class="py-10 text-center text-xs text-[var(--muted)]">
            正在检索历史情报归档库…
          </div>
          <div
            v-else-if="!intelData || intelData.entries.length === 0"
            class="rounded-[10px] border border-dashed border-[var(--line)] py-10 text-center text-xs text-[var(--muted)]"
          >
            当前筛选条件下暂无历史情报归档（每次运行每日信息收集员后会自动归档留存近 30 天高热动态）
          </div>
          <div v-else class="space-y-2">
            <div
              v-for="e in intelData.entries"
              :key="e.id"
              class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/35 p-3 text-xs"
            >
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="rounded bg-[var(--surface)] px-1.5 py-0.5 text-[10.5px] font-medium tabular-nums text-[var(--muted)]">{{ e.date }}</span>
                  <span v-if="e.best_rank" class="badge badge-red tabular-nums">🔥#{{ e.best_rank }}</span>
                  <span
                    v-if="e.rank_delta != null && e.rank_delta !== 0"
                    class="badge tabular-nums"
                    :class="e.rank_delta > 0 ? 'badge-green' : 'badge-gray'"
                  >
                    {{ e.rank_delta >= 5 ? `🚀↑${e.rank_delta}` : e.rank_delta > 0 ? `📈↑${e.rank_delta}` : `📉↓${Math.abs(e.rank_delta)}` }}
                  </span>
                  <span v-if="e.topic_group" class="badge badge-blue">{{ e.topic_group }}</span>
                  <span class="badge badge-gray">{{ sourceKindLabel(e.source_kind) }}</span>
                  <span class="font-medium text-[var(--muted)]">{{ e.source_label }}</span>
                  <span v-if="(e.appearances || 0) >= 2" class="text-[10.5px] text-[var(--muted)] tabular-nums">在榜×{{ e.appearances }}</span>
                  <span v-if="e.ai_relevance_score != null" class="badge badge-blue tabular-nums">AI {{ e.ai_relevance_score.toFixed(2) }}</span>
                  <span v-if="(e.hot_score || 0) > 0" class="text-[10.5px] text-[var(--muted)] tabular-nums">分 {{ e.hot_score?.toFixed(1) }}</span>
                </div>
                <span class="text-[10.5px] text-[var(--muted)]">{{ e.role_name }}</span>
              </div>
              <div class="mt-1.5 font-semibold text-[var(--ink)]">
                <a
                  v-if="e.url"
                  :href="e.url"
                  target="_blank"
                  rel="noopener noreferrer"
                  class="hover:text-[var(--accent)] hover:underline"
                >
                  {{ e.title }}
                </a>
                <span v-else>{{ e.title }}</span>
              </div>
              <p v-if="e.summary" class="mt-1 line-clamp-2 text-[11px] leading-relaxed text-[var(--ink-secondary)]">
                {{ e.summary }}
              </p>
            </div>
          </div>
        </div>

        <div class="flex items-center justify-between border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3 text-xs text-[var(--muted)]">
          <span>留存周期：近 30 天（按角色多租户权限自动隔离）</span>
          <button type="button" class="btn btn-sm" :disabled="intelSummarizing" @click="showIntelModal = false">关闭</button>
        </div>
      </div>
    </div>
  </div>
</template>
