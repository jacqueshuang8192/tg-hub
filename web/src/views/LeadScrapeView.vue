<script setup lang="ts">
/**
 * 群成员 / 活跃发言者多群线索采集与轻量 CRM 线索池视图。
 *
 * 支持同读取号一次多群合并采集跨群去重，按活跃度、Premium 会员、@用户名与去重库过滤；
 * 本地线索池支持完整转化漏斗（未触达 → 已触达 → 已回复 → 已转化）统计、批量打标改状态、
 * 备注跟进，以及按需跳过防重库一键带入「指定名单私发」。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  ArrowRightLeft,
  CalendarClock,
  ChevronDown,
  Clock,
  Copy,
  Crosshair,
  Database,
  Download,
  FileSpreadsheet,
  FolderOpen,
  History,
  MessageSquare,
  Pencil,
  RefreshCw,
  RotateCcw,
  Search,
  Send,
  ShieldBan,
  ShieldCheck,
  Sparkles,
  Tag,
  Trash2,
  Upload,
  UserCheck,
  UserPlus,
  X,
} from 'lucide-vue-next'
import {
  api,
  downloadAuthenticatedFile,
  isAccountUnavailable,
  type BroadcastTarget,
  type LeadCrmStatus,
  type LeadFunnelStats,
  type LeadPoolEntry,
  type LeadTimelineEvent,
  type ScrapedLead,
  type ScrapeStats,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import EntityAvatar from '../components/EntityAvatar.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import LeadFollowupScheduleModal from '../components/leads/LeadFollowupScheduleModal.vue'
import LeadImportModal from '../components/leads/LeadImportModal.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import {
  askConfirm,
  refreshAccountRoles,
  refreshAutoReplyRules,
  refreshSchedules,
  store,
  toast,
} from '../stores/app'
import { timelineEventMeta } from '../utils/chatFormat'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const activeTab = ref<'scrape' | 'pool'>('scrape')

// ---- 实时多群采集状态 ----
const pickerOpen = ref(false)
const pickedGroups = ref<BroadcastTarget[]>([])
const source = ref<'members' | 'active_senders'>('active_senders')
const limit = ref(200)
const requireUsername = ref(true)
const excludeBots = ref(true)
const excludeAdmins = ref(true)
const excludeDedup = ref(true)
const activityFilter = ref<'all' | 'online_or_recently' | 'within_week' | 'within_month'>('all')
const premiumOnly = ref(false)
const saveToPool = ref(true)
const poolTag = ref('')

const scraping = ref(false)
const savingPool = ref(false)
const resultGroupTitle = ref('')
const resultGroupErrors = ref<string[]>([])
const leads = ref<ScrapedLead[]>([])
const stats = ref<ScrapeStats | null>(null)
const search = ref('')
const scrapePage = ref(1)
const scrapePageSize = ref(50)

// ---- 本地持久化线索池 + CRM 漏斗状态 ----
const poolLoading = ref(false)
const poolEntries = ref<LeadPoolEntry[]>([])
const poolTotal = ref(0)
const funnel = ref<LeadFunnelStats>({
  total: 0,
  new_count: 0,
  contacted: 0,
  replied: 0,
  converted: 0,
  ignored: 0,
  reply_rate_pct: 0,
  conversion_rate_pct: 0,
})
const poolStatusFilter = ref<'all' | LeadCrmStatus>('all')
const poolTagFilter = ref('')
const poolSearch = ref('')
const poolExcludeDedup = ref(false)
const poolPremiumOnly = ref(false)
const poolRequireUsername = ref(false)
const poolHighIntentOnly = ref(false)
const poolSilentHours = ref<number>(0)
const poolMaxFollowups = ref<number>(-1)
const selectedPoolIds = ref<Set<number>>(new Set())
const batchStatus = ref<'' | LeadCrmStatus>('')
const batchTag = ref('')
const batchNote = ref('')
const batchNoteMode = ref<'append' | 'replace'>('append')
const batchBusy = ref(false)
const savingNote = ref(false)
const clearingPool = ref(false)
const exportingPoolCsv = ref(false)
const poolActionsMenuOpen = ref(false)
const poolActionsMenuRef = ref<HTMLElement | null>(null)
const removingLeadId = ref<number | null>(null)
const poolPage = ref(1)
const poolPageSize = ref(20)
const poolSort = ref<'updated_desc' | 'score_desc' | 'contacted_desc' | 'activity_desc' | 'followups_desc' | 'premium_first'>('updated_desc')
const POOL_SORT_OPTIONS = [
  { value: 'updated_desc', label: '最近更新' },
  { value: 'score_desc', label: '意向分最高' },
  { value: 'contacted_desc', label: '最近触达' },
  { value: 'activity_desc', label: '活跃度优先' },
  { value: 'followups_desc', label: '追单最多' },
  { value: 'premium_first', label: '大会员优先' },
]
const knownPoolTags = ref<{ tag: string; count: number }[]>([])
const editingNoteLead = ref<LeadPoolEntry | null>(null)
const editingNoteDraft = ref('')
const editingTagDraft = ref('')
// CRM 线索跟进时间线弹窗
const timelineLead = ref<LeadPoolEntry | null>(null)
const timelineEvents = ref<LeadTimelineEvent[]>([])
const timelineScore = ref<number>(0)
const timelineLoading = ref(false)
const timelineNewDetail = ref('')
const timelineSyncNote = ref(true)
const timelineSubmitting = ref(false)
let timelineReqSeq = 0
// CRM 线索全库标签治理弹窗（改名 / 合并 / 移除 + 自动回复/定时追单联动同步）
const showLeadTagModal = ref(false)
const manageLeadFromTag = ref('')
const manageLeadToTag = ref('')
const manageLeadSyncRefs = ref(true)
const manageLeadTagBusy = ref(false)
let isUnmounted = false
let poolLoadSeq = 0
let funnelSeq = 0
const confirmedStatusByUid = new Map<number, LeadCrmStatus>()
const canClearPool = computed(() => store.role === 'admin' || store.allowedTags.length === 0)
const showMaxFollowups = computed(
  () => poolSilentHours.value > 0 || poolStatusFilter.value === 'contacted',
)

useEscapeKey(
  () => Boolean(showLeadTagModal.value || editingNoteLead.value || timelineLead.value || poolActionsMenuOpen.value),
  () => {
    if (poolActionsMenuOpen.value) poolActionsMenuOpen.value = false
    else if (timelineLead.value && !timelineSubmitting.value) timelineLead.value = null
    else if (showLeadTagModal.value && !manageLeadTagBusy.value) showLeadTagModal.value = false
    else if (editingNoteLead.value && !savingNote.value) editingNoteLead.value = null
  },
)

function onDocumentPointerDown(ev: MouseEvent) {
  if (!poolActionsMenuOpen.value) return
  const el = poolActionsMenuRef.value
  if (el && ev.target instanceof Node && !el.contains(ev.target)) {
    poolActionsMenuOpen.value = false
  }
}

onBeforeUnmount(() => {
  isUnmounted = true
  poolLoadSeq += 1
  funnelSeq += 1
  document.removeEventListener('mousedown', onDocumentPointerDown)
})

/** 若读取账号被删除，自动清理待采集群组中的对应条目。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    if (pickedGroups.value.length === 0) return
    const valid = new Set(accs.map((a) => a.id))
    const next = pickedGroups.value.filter((g) => valid.has(g.account_id))
    if (next.length !== pickedGroups.value.length) pickedGroups.value = next
  },
)

// 外部客户名单批量导入 & 定时自动追单弹窗显隐状态（主体逻辑已拆分至 leads/ 子组件）
const showImportModal = ref(false)
const showFollowupSched = ref(false)

function openFollowupSchedModal() {
  showFollowupSched.value = true
}

// ---- CRM 线索库智能体检与一键去重/冷线索治理弹窗 ----
const showHygieneModal = ref(false)
const hygieneBusy = ref(false)
const hygieneMergeDups = ref(true)
const hygieneSyncBl = ref(true)
const hygieneArchiveCold = ref(false)
const hygieneMinFollowups = ref(3)
const hygieneStaleDays = ref(30)
const hygieneReport = ref<{
  total_scanned: number
  duplicate_groups_count: number
  duplicate_extra_rows: number
  duplicate_samples: {
    username: string
    winner_id: number
    winner_status: string
    loser_ids: number[]
    count: number
  }[]
  blacklisted_unsynced_count: number
  exhausted_cold_count: number
  merged_rows: number
  synced_blacklisted: number
  archived_exhausted: number
  total_after: number
} | null>(null)

async function scanLeadPoolHygiene() {
  if (hygieneBusy.value) return
  hygieneBusy.value = true
  try {
    const res = await api.runLeadPoolHygiene({
      dry_run: true,
      merge_duplicates: true,
      sync_blacklisted: true,
      archive_exhausted: true,
      exhausted_min_followups: Math.max(1, Math.min(20, Number(hygieneMinFollowups.value) || 3)),
      exhausted_stale_days: Math.max(1, Math.min(365, Number(hygieneStaleDays.value) || 30)),
    })
    if (!isUnmounted) hygieneReport.value = res
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '扫描线索库健康状态失败', 'error')
  } finally {
    if (!isUnmounted) hygieneBusy.value = false
  }
}

function openHygieneModal() {
  showHygieneModal.value = true
  void scanLeadPoolHygiene()
}

async function applyLeadPoolHygiene() {
  if (hygieneBusy.value) return
  if (!hygieneMergeDups.value && !hygieneSyncBl.value && !hygieneArchiveCold.value) {
    return toast('请至少勾选一项要执行的治理操作', 'info')
  }
  hygieneBusy.value = true
  try {
    const res = await api.runLeadPoolHygiene({
      dry_run: false,
      merge_duplicates: hygieneMergeDups.value,
      sync_blacklisted: hygieneSyncBl.value,
      archive_exhausted: hygieneArchiveCold.value,
      exhausted_min_followups: Math.max(1, Math.min(20, Number(hygieneMinFollowups.value) || 3)),
      exhausted_stale_days: Math.max(1, Math.min(365, Number(hygieneStaleDays.value) || 30)),
    })
    if (isUnmounted) return
    hygieneReport.value = res
    toast(
      `线索库治理完成：合并重复 ${res.merged_rows} 条 · 对齐黑名单 ${res.synced_blacklisted} 条 · 归档冷线索 ${res.archived_exhausted} 条`,
      'success',
    )
    await loadLeadPool(false)
    await scanLeadPoolHygiene()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '执行线索库治理失败', 'error')
  } finally {
    if (!isUnmounted) hygieneBusy.value = false
  }
}

function openImportModal() {
  showImportModal.value = true
}

function onLeadsImported(payload: { funnel?: LeadFunnelStats; total: number }) {
  if (payload.funnel) {
    ++funnelSeq
    funnel.value = payload.funnel
  }
  poolTotal.value = payload.total
  void loadLeadPool(true)
}

const CRM_STATUS_OPTIONS: { value: LeadCrmStatus; label: string; badge: string }[] = [
  { value: 'new', label: '未触达', badge: 'badge-gray' },
  { value: 'contacted', label: '已私信', badge: 'badge-blue' },
  { value: 'replied', label: '已回复', badge: 'badge-amber' },
  { value: 'converted', label: '已转化', badge: 'badge-green' },
  { value: 'ignored', label: '无效/跳过', badge: 'badge-red' },
]

const filteredLeads = computed(() => {
  const q = search.value.trim().toLowerCase()
  if (!q) return leads.value
  return leads.value.filter(
    (l) =>
      l.username.toLowerCase().includes(q) ||
      l.name.toLowerCase().includes(q) ||
      String(l.user_id).includes(q) ||
      l.phone.includes(q) ||
      (l.source_group || '').toLowerCase().includes(q),
  )
})
const scrapeTotalPages = computed(() =>
  Math.max(1, Math.ceil(filteredLeads.value.length / scrapePageSize.value)),
)
watch([search, () => leads.value.length], () => {
  scrapePage.value = 1
})
watch(scrapeTotalPages, (tp) => {
  if (scrapePage.value > tp) scrapePage.value = tp
})
const scrapePageRows = computed(() => {
  const start = (scrapePage.value - 1) * scrapePageSize.value
  return filteredLeads.value.slice(start, start + scrapePageSize.value)
})

const otherMergeLeadTags = computed(() =>
  knownPoolTags.value.filter(
    (item) => item.tag.toLowerCase() !== manageLeadFromTag.value.toLowerCase(),
  ),
)

/** CRM 线索标签跨模块实时引用预览（自动回复入池标签 / 定时沉默追单筛选 / 拉群角色筛选与自动打标），避免改名或清空误伤自动化链路。 */
const leadTagRefPreviewMap = computed(() => {
  const map = new Map<string, { rules: string[]; schedules: string[]; roles: string[] }>()
  const ensure = (raw?: string) => {
    const clean = (raw || '').trim().replace(/^#+/, '').trim().toLowerCase()
    if (!clean) return null
    let rec = map.get(clean)
    if (!rec) {
      rec = { rules: [], schedules: [], roles: [] }
      map.set(clean, rec)
    }
    return rec
  }
  for (const r of store.autoReplyRules) {
    const rec = ensure(r.auto_lead_tag)
    if (rec) rec.rules.push(r.name || r.id)
  }
  for (const j of store.schedules) {
    if (j.job_type !== 'lead_followup') continue
    const rec = ensure(typeof j.payload?.tag_filter === 'string' ? j.payload.tag_filter : '')
    if (rec) rec.schedules.push(j.name || j.id)
  }
  for (const role of store.accountRoles) {
    const label = role.name || role.id
    const recFilter = ensure(role.invite_lead_tag)
    if (recFilter && !recFilter.roles.includes(label)) recFilter.roles.push(label)
    const recMark = ensure(role.invite_mark_lead_tag)
    if (recMark && !recMark.roles.includes(label)) recMark.roles.push(label)
  }
  return map
})

function leadTagRefs(tag: string) {
  return leadTagRefPreviewMap.value.get(tag.trim().replace(/^#+/, '').trim().toLowerCase()) || null
}

function openLeadTagManager() {
  manageLeadFromTag.value = poolTagFilter.value.trim() || knownPoolTags.value[0]?.tag || ''
  manageLeadToTag.value = ''
  manageLeadSyncRefs.value = true
  showLeadTagModal.value = true
}

function selectLeadTagToRename(tag: string) {
  manageLeadFromTag.value = tag
  manageLeadToTag.value = tag
}

async function submitRenameLeadTag() {
  const from = manageLeadFromTag.value.trim().replace(/^#+/, '').trim()
  const to = manageLeadToTag.value.trim().replace(/^#+/, '').trim()
  if (!from) return toast('请先选择需要改名或合并的原线索标签', 'error')
  if (!to) return toast('请输入改名或合并后的目标线索标签', 'error')
  if (from === to) return toast('目标线索标签与原标签相同，无需修改', 'error')
  if (manageLeadTagBusy.value) return
  manageLeadTagBusy.value = true
  try {
    const res = await api.manageLeadTag({
      action: 'rename',
      from_tag: from,
      to_tag: to,
      sync_references: manageLeadSyncRefs.value,
    })
    if (isUnmounted) return
    knownPoolTags.value = res.tag_counts
    if (poolTagFilter.value.trim().toLowerCase() === res.from_tag.toLowerCase()) {
      poolTagFilter.value = res.to_tag
    }
    const extras: string[] = []
    if (res.updated_rules > 0) extras.push(`${res.updated_rules} 条自动回复规则`)
    if (res.updated_schedules > 0) extras.push(`${res.updated_schedules} 条定时追单计划`)
    if ((res.updated_roles || 0) > 0) extras.push(`${res.updated_roles} 套拉群账号角色`)
    const extraText = extras.length > 0 ? `，同步更新 ${extras.join('、')}` : ''
    toast(
      `已将线索标签 #${res.from_tag} 改名/合并为 #${res.to_tag}（更新 ${res.updated_leads} 条线索${extraText}）`,
      'success',
    )
    manageLeadFromTag.value = ''
    manageLeadToTag.value = ''
    const postRefresh: Promise<unknown>[] = [loadLeadPool(true)]
    if (res.updated_rules > 0) postRefresh.push(refreshAutoReplyRules().catch(() => {}))
    if (res.updated_schedules > 0) postRefresh.push(refreshSchedules().catch(() => {}))
    if ((res.updated_roles || 0) > 0) postRefresh.push(refreshAccountRoles().catch(() => {}))
    await Promise.all(postRefresh)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '线索标签改名/合并失败', 'error')
  } finally {
    if (!isUnmounted) manageLeadTagBusy.value = false
  }
}

async function submitDeleteLeadTag(tag: string, count: number) {
  if (manageLeadTagBusy.value) return
  manageLeadTagBusy.value = true
  try {
    const refs = leadTagRefs(tag)
    const refParts: string[] = []
    if (refs?.rules.length) refParts.push(`${refs.rules.length} 条自动回复规则`)
    if (refs?.schedules.length) refParts.push(`${refs.schedules.length} 条定时追单计划`)
    if (refs?.roles.length) refParts.push(`${refs.roles.length} 套拉群账号角色`)
    const refWarn =
      refParts.length > 0
        ? `\n⚠️ 当前仍有 ${refParts.join('、')} 正在引用此标签，清空不会改动上述配置，请随后核查或改用「改名 / 合并」。`
        : '\n本操作不会自动改动自动回复规则、定时追单或角色配置。'
    const ok = await askConfirm({
      title: `全库清空线索标签 #${tag}`,
      message: `将清除全库 ${count} 条线索上的标签 #${tag}（线索记录、状态与跟进备注不受影响）。${refWarn}\n确认继续？`,
      confirmText: '确认全库清空',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.manageLeadTag({
      action: 'delete',
      from_tag: tag,
      sync_references: false,
    })
    if (isUnmounted) return
    knownPoolTags.value = res.tag_counts
    if (poolTagFilter.value.trim().toLowerCase() === res.from_tag.toLowerCase()) {
      poolTagFilter.value = ''
    }
    const warns: string[] = []
    if (res.remaining_rule_refs > 0) warns.push(`${res.remaining_rule_refs} 条自动回复规则`)
    if (res.remaining_schedule_refs > 0) warns.push(`${res.remaining_schedule_refs} 条定时追单计划`)
    if ((res.remaining_role_refs || 0) > 0) warns.push(`${res.remaining_role_refs} 套拉群账号角色`)
    const warnText = warns.length > 0 ? `（另有 ${warns.join('、')} 仍引用此标签，请按需核查）` : ''
    toast(`已从 ${res.updated_leads} 条线索移除标签 #${res.from_tag}${warnText}`, 'success')
    if (manageLeadFromTag.value.toLowerCase() === tag.toLowerCase()) {
      manageLeadFromTag.value = ''
      manageLeadToTag.value = ''
    }
    await loadLeadPool(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空线索标签失败', 'error')
  } finally {
    if (!isUnmounted) manageLeadTagBusy.value = false
  }
}

function activityRank(label?: string): number {
  if (label === '在线' || label === '刚发言') return 5
  if (label === '近期活跃') return 4
  if (label === '一周内') return 3
  if (label === '一月内') return 2
  return 1
}

const highIntentPendingCount = computed(
  () =>
    poolEntries.value.filter(
      (e) => (e.intent_score ?? 0) >= 60 && e.status !== 'converted' && e.status !== 'ignored',
    ).length,
)

function onToggleHighIntentOnly() {
  if (poolHighIntentOnly.value) {
    poolSort.value = 'score_desc'
  }
  poolPage.value = 1
}

const sortedPoolEntries = computed(() => {
  const list = poolHighIntentOnly.value
    ? poolEntries.value.filter(
        (e) => (e.intent_score ?? 0) >= 60 && e.status !== 'converted' && e.status !== 'ignored',
      )
    : [...poolEntries.value]
  switch (poolSort.value) {
    case 'score_desc':
      return list.sort((a, b) => (b.intent_score ?? 0) - (a.intent_score ?? 0) || (b.updated_at || '').localeCompare(a.updated_at || ''))
    case 'contacted_desc':
      return list.sort((a, b) => (b.last_contacted_at || '').localeCompare(a.last_contacted_at || '') || (b.updated_at || '').localeCompare(a.updated_at || ''))
    case 'activity_desc':
      return list.sort((a, b) => activityRank(b.last_seen_label) - activityRank(a.last_seen_label) || (b.updated_at || '').localeCompare(a.updated_at || ''))
    case 'followups_desc':
      return list.sort((a, b) => (b.follow_up_count ?? 0) - (a.follow_up_count ?? 0) || (b.last_contacted_at || '').localeCompare(a.last_contacted_at || ''))
    case 'premium_first':
      return list.sort((a, b) => Number(Boolean(b.is_premium)) - Number(Boolean(a.is_premium)) || activityRank(b.last_seen_label) - activityRank(a.last_seen_label))
    default:
      return list
  }
})

const selectedPoolEntries = computed(() =>
  sortedPoolEntries.value.filter((e) => selectedPoolIds.value.has(e.user_id)),
)

const poolTotalPages = computed(() =>
  Math.max(1, Math.ceil(sortedPoolEntries.value.length / poolPageSize.value)),
)
watch(poolTotalPages, (tp) => {
  if (poolPage.value > tp) poolPage.value = tp
})
const poolPageRows = computed(() => {
  const start = (poolPage.value - 1) * poolPageSize.value
  return sortedPoolEntries.value.slice(start, start + poolPageSize.value)
})

async function copyLeadHandle(handle: string) {
  try {
    await navigator.clipboard.writeText(handle)
    toast(`已复制 ${handle}`, 'info')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

const hasActivePoolFilters = computed(
  () =>
    Boolean(
      poolTagFilter.value.trim() ||
        poolSearch.value.trim() ||
        poolStatusFilter.value !== 'all' ||
        poolSilentHours.value > 0 ||
        (showMaxFollowups.value && poolMaxFollowups.value >= 0) ||
        poolExcludeDedup.value ||
        poolPremiumOnly.value ||
        poolRequireUsername.value ||
        poolHighIntentOnly.value,
    ),
)

function resetPoolFilters() {
  poolTagFilter.value = ''
  poolSearch.value = ''
  poolStatusFilter.value = 'all'
  poolSilentHours.value = 0
  poolMaxFollowups.value = -1
  poolExcludeDedup.value = false
  poolPremiumOnly.value = false
  poolRequireUsername.value = false
  poolHighIntentOnly.value = false
  poolPage.value = 1
  loadLeadPool(false)
}

function consumeLeadsPresetFilter(): boolean {
  const preset = store.leadsPresetFilter
  if (!preset) return false
  store.leadsPresetFilter = null
  if (preset.tab) activeTab.value = preset.tab
  poolStatusFilter.value = preset.status ?? 'all'
  poolSearch.value = preset.search ?? ''
  poolTagFilter.value = preset.tag ?? ''
  poolSilentHours.value = 0
  poolMaxFollowups.value = -1
  poolExcludeDedup.value = false
  poolPremiumOnly.value = false
  poolRequireUsername.value = false
  poolHighIntentOnly.value = false
  poolPage.value = 1
  loadLeadPool(false)
  return true
}

onMounted(() => {
  document.addEventListener('mousedown', onDocumentPointerDown)
  if (store.leadScrapeDraftGroups.length > 0) {
    pickedGroups.value = [...store.leadScrapeDraftGroups]
    store.leadScrapeDraftGroups = []
    activeTab.value = 'scrape'
  }
  if (!consumeLeadsPresetFilter()) {
    loadLeadPool(true)
  }
})

watch(
  () => store.leadsPresetFilter,
  (val) => {
    if (val) consumeLeadsPresetFilter()
  },
)

watch(
  () => store.leadScrapeDraftGroups.length,
  (len) => {
    if (len > 0) {
      pickedGroups.value = [...store.leadScrapeDraftGroups]
      store.leadScrapeDraftGroups = []
      activeTab.value = 'scrape'
    }
  },
)

function onPickGroups(list: BroadcastTarget[]) {
  if (list.length === 0) {
    pickedGroups.value = []
    return
  }
  const primaryAcc = list[0].account_id
  const sameAcc = list.filter((g) => g.account_id === primaryAcc)
  if (sameAcc.length < list.length) {
    toast('多群合并采集需使用同一读取账号，已自动保留首账号下的所选群组', 'info')
  }
  pickedGroups.value = sameAcc.slice(0, 20)
}

function cleanSingleLeadTag(raw: string): { ok: true; value: string } | { ok: false } {
  const trimmed = raw.trim()
  const cleaned = trimmed.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  if (trimmed && !cleaned) return { ok: false }
  return { ok: true, value: cleaned }
}

async function runScrape() {
  if (scraping.value) return
  if (pickedGroups.value.length === 0) return toast('请先选择读取账号与至少一个目标群组', 'error')
  const checkedTag = cleanSingleLeadTag(poolTag.value)
  if (saveToPool.value && !checkedTag.ok) {
    return toast('入池分组标签格式无效（请勿仅包含 # 或控制字符；不打标签请留空）', 'error')
  }
  scraping.value = true
  resultGroupErrors.value = []
  try {
    const res = await api.scrapeLeads({
      account_id: pickedGroups.value[0].account_id,
      group_ids: pickedGroups.value.map((g) => g.group_id),
      source: source.value,
      limit: Math.max(10, Math.min(1000, Math.floor(Number(limit.value) || 200))),
      require_username: requireUsername.value,
      exclude_bots: excludeBots.value,
      exclude_admins: excludeAdmins.value,
      exclude_dedup: excludeDedup.value,
      activity_filter: activityFilter.value,
      premium_only: premiumOnly.value,
      save_to_pool: saveToPool.value,
      pool_tag: checkedTag.ok ? checkedTag.value : '',
    })
    if (isUnmounted) return
    resultGroupTitle.value = res.group_title
    resultGroupErrors.value = res.group_errors || []
    leads.value = res.leads
    stats.value = res.stats
    const poolMsg =
      res.saved_to_pool && res.saved_to_pool > 0 ? `，已入池 ${res.saved_to_pool} 条` : ''
    toast(`采集完成：从「${res.group_title}」保留 ${res.leads.length} 条高质量线索${poolMsg}`, 'success')
    if (res.saved_to_pool && res.saved_to_pool > 0) {
      loadLeadPool(true)
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '线索采集失败', 'error')
  } finally {
    if (!isUnmounted) scraping.value = false
  }
}

async function manualSaveToPool() {
  if (savingPool.value) return
  if (filteredLeads.value.length === 0) return toast('当前没有可存入的线索', 'info')
  const checkedTag = cleanSingleLeadTag(poolTag.value)
  if (!checkedTag.ok) {
    return toast('入池分组标签格式无效（请勿仅包含 # 或控制字符；不打标签请留空）', 'error')
  }
  savingPool.value = true
  try {
    const res = await api.saveLeadPool(filteredLeads.value, checkedTag.value)
    if (isUnmounted) return
    poolTotal.value = res.total
    if (res.funnel) funnel.value = res.funnel
    toast(`已保存 ${res.saved} 条线索到本地线索池（池中总计 ${res.total} 条）`, 'success')
    if (activeTab.value === 'pool') {
      await loadLeadPool(false)
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存线索池失败', 'error')
  } finally {
    if (!isUnmounted) savingPool.value = false
  }
}

const SILENT_HOURS_OPTIONS = [
  { value: 0, label: '全部触达状态' },
  { value: 24, label: '沉默 > 24h 未回复' },
  { value: 48, label: '沉默 > 48h 未回复' },
  { value: 72, label: '沉默 > 72h 未回复' },
  { value: 168, label: '沉默 > 7 天未回复' },
]

const MAX_FOLLOWUP_OPTIONS = [
  { value: -1, label: '不限追单次数' },
  { value: 0, label: '仅未追单（0次）' },
  { value: 1, label: '已追单 ≤ 1 次' },
  { value: 2, label: '已追单 ≤ 2 次' },
]

function onSilentHoursChange(hours: number) {
  const wasSilent = poolSilentHours.value > 0
  poolSilentHours.value = hours
  if (hours > 0) {
    poolStatusFilter.value = 'contacted'
    poolExcludeDedup.value = false
  } else if (wasSilent) {
    poolStatusFilter.value = 'all'
    poolMaxFollowups.value = -1
  }
  loadLeadPool(false)
}

function selectFunnelStatus(status: 'all' | LeadCrmStatus) {
  poolStatusFilter.value = status
  if (status !== 'contacted') {
    poolSilentHours.value = 0
    poolMaxFollowups.value = -1
  }
  loadLeadPool(false)
}

async function loadLeadPool(silent = false) {
  const checkedFilterTag = cleanSingleLeadTag(poolTagFilter.value)
  if (!checkedFilterTag.ok) {
    if (!silent) toast('筛选标签格式无效（请勿仅包含 # 或控制字符；查看全部请清空）', 'error')
    return
  }
  const reqSeq = ++poolLoadSeq
  const fSeq = ++funnelSeq
  poolLoading.value = true
  try {
    const res = await api.listLeadPool({
      tag: checkedFilterTag.value || undefined,
      status: poolStatusFilter.value,
      q: poolSearch.value.trim() || undefined,
      exclude_dedup: poolExcludeDedup.value,
      silent_hours: poolSilentHours.value > 0 ? poolSilentHours.value : undefined,
      max_followups:
        showMaxFollowups.value && poolMaxFollowups.value >= 0 ? poolMaxFollowups.value : undefined,
      premium_only: poolPremiumOnly.value || undefined,
      require_username: poolRequireUsername.value || undefined,
      limit: 500,
    })
    if (isUnmounted || reqSeq !== poolLoadSeq) return
    poolEntries.value = res.entries
    for (const entry of res.entries) {
      confirmedStatusByUid.set(entry.user_id, entry.status)
    }
    poolPage.value = 1
    poolTotal.value = res.total
    if (res.funnel && fSeq === funnelSeq) funnel.value = res.funnel
    // 优先使用服务端全库聚合的标签分布统计（不因分页 500 条或单标签筛选而失真）
    if (Array.isArray(res.tag_counts)) {
      knownPoolTags.value = res.tag_counts
    } else if (!poolTagFilter.value.trim()) {
      const m = new Map<string, number>()
      for (const e of res.entries) {
        const t = (e.tag || '').trim()
        if (t) m.set(t, (m.get(t) || 0) + 1)
      }
      knownPoolTags.value = Array.from(m.entries())
        .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
        .map(([tag, count]) => ({ tag, count }))
    }
    const visibleSet = new Set(res.entries.map((e) => e.user_id))
    selectedPoolIds.value = new Set(
      Array.from(selectedPoolIds.value).filter((id) => visibleSet.has(id)),
    )
  } catch (e: any) {
    if (isUnmounted || reqSeq !== poolLoadSeq) return
    if (!silent) toast(e?.message || '读取本地线索池失败', 'error')
  } finally {
    if (!isUnmounted && reqSeq === poolLoadSeq) {
      poolLoading.value = false
    }
  }
}

function switchTab(tab: 'scrape' | 'pool') {
  activeTab.value = tab
  if (tab === 'pool') {
    loadLeadPool(false)
  }
}

function togglePoolRow(uid: number) {
  const next = new Set(selectedPoolIds.value)
  if (next.has(uid)) next.delete(uid)
  else next.add(uid)
  selectedPoolIds.value = next
}

const allPoolPageSelected = computed(
  () => poolPageRows.value.length > 0 && poolPageRows.value.every((e) => selectedPoolIds.value.has(e.user_id)),
)

function toggleCurrentPoolPage() {
  const next = new Set(selectedPoolIds.value)
  if (allPoolPageSelected.value) {
    for (const e of poolPageRows.value) next.delete(e.user_id)
  } else {
    for (const e of poolPageRows.value) next.add(e.user_id)
  }
  selectedPoolIds.value = next
}

function selectAllPoolEntries() {
  const next = new Set(selectedPoolIds.value)
  for (const e of sortedPoolEntries.value) next.add(e.user_id)
  selectedPoolIds.value = next
}

function quickFilterPoolSearch(val: string) {
  const clean = val.trim()
  if (!clean) return
  poolSearch.value = poolSearch.value.trim() === clean ? '' : clean
  loadLeadPool(false)
}

const statusUpdateSeq = new Map<number, number>()

async function updateLeadStatus(e: LeadPoolEntry, nextStatus: LeadCrmStatus) {
  const confirmed = confirmedStatusByUid.get(e.user_id) ?? e.status
  const seq = (statusUpdateSeq.get(e.user_id) || 0) + 1
  statusUpdateSeq.set(e.user_id, seq)
  const fSeq = ++funnelSeq
  e.status = nextStatus
  try {
    const res = await api.updateLeadPoolItem(e.user_id, { status: nextStatus })
    if (statusUpdateSeq.get(e.user_id) === seq) {
      confirmedStatusByUid.set(e.user_id, nextStatus)
    }
    if (fSeq === funnelSeq && res.funnel) funnel.value = res.funnel
  } catch (err: any) {
    if (!isUnmounted && statusUpdateSeq.get(e.user_id) === seq) {
      e.status = confirmed
      toast(err?.message || '更新线索状态失败', 'error')
    }
  }
}

function openChatWithLead(e: LeadPoolEntry) {
  const uname = (e.username || '').trim().replace(/^@/, '')
  if (!uname) return toast('该线索无 @用户名，无法直接解析对话', 'info')
  const acc =
    store.accounts.find((a) => a.status === '可用') ||
    store.accounts.find((a) => !isAccountUnavailable(a.status)) ||
    store.accounts[0]
  if (!acc) return toast('请先导入至少一个可用账号后再发起私聊', 'error')
  store.historyOpenInbox = false
  store.historyAccountId = acc.id
  store.historyResolveUsername = uname
  emit('navigate', 'history')
}

function intentScoreBadgeClass(score?: number): string {
  const s = score ?? 0
  if (s >= 75) return 'badge-green'
  if (s >= 50) return 'badge-blue'
  if (s >= 30) return 'badge-amber'
  return 'badge-gray'
}

async function openLeadTimeline(e: LeadPoolEntry) {
  timelineLead.value = e
  timelineEvents.value = []
  timelineScore.value = e.intent_score ?? 0
  timelineNewDetail.value = ''
  const seq = ++timelineReqSeq
  timelineLoading.value = true
  try {
    const res = await api.listLeadTimeline(e.user_id)
    if (isUnmounted || seq !== timelineReqSeq) return
    timelineEvents.value = res.events || []
    timelineScore.value = res.intent_score ?? (e.intent_score ?? 0)
  } catch (err: any) {
    if (!isUnmounted && seq === timelineReqSeq) {
      toast(err?.message || '加载线索跟进时间线失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === timelineReqSeq) timelineLoading.value = false
  }
}

async function submitLeadTimelineNote() {
  const target = timelineLead.value
  if (!target || timelineSubmitting.value) return
  const detail = timelineNewDetail.value.trim()
  if (!detail) return toast('请输入跟进记录内容', 'error')
  timelineSubmitting.value = true
  try {
    const res = await api.addLeadTimelineNote(target.user_id, {
      detail,
      title: '人工跟进记录',
      sync_note: timelineSyncNote.value,
    })
    if (isUnmounted) return
    timelineNewDetail.value = ''
    timelineEvents.value = [res.event, ...timelineEvents.value]
    if (timelineSyncNote.value) {
      target.note = detail
    }
    target.timeline_count = (target.timeline_count ?? 0) + 1
    toast('已追加跟进记录到客户时间线', 'success')
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '追加时间线记录失败', 'error')
  } finally {
    if (!isUnmounted) timelineSubmitting.value = false
  }
}

function handoffPoolToRoleInviter() {
  const sourceList =
    selectedPoolIds.value.size > 0
      ? sortedPoolEntries.value.filter((e) => selectedPoolIds.value.has(e.user_id))
      : sortedPoolEntries.value
  const handles = sourceList
    .map((e) => {
      const u = (e.username || '').trim().replace(/^@/, '')
      if (u) return `@${u}`
      const p = (e.phone || '').trim()
      if (p) return p.startsWith('+') ? p : `+${p}`
      return e.user_id > 0 ? String(e.user_id) : ''
    })
    .filter(Boolean)
  const uniqueHandles = Array.from(new Set(handles)).slice(0, 500)
  const tag = poolTagFilter.value.trim().replace(/^#/, '')
  if (uniqueHandles.length === 0 && !tag) {
    return toast('当前选中/筛选的线索中暂无可拉入目标（@用户名 / +手机号 / TG UID）', 'info')
  }
  store.rolesDraftInvite = {
    targets: uniqueHandles,
    leadTag: tag || undefined,
  }
  emit('navigate', 'roles')
}

function handoffSingleLeadToRoleInviter(e: LeadPoolEntry) {
  const uname = (e.username || '').trim().replace(/^@/, '')
  const phone = (e.phone || '').trim()
  const target = uname
    ? `@${uname}`
    : phone
      ? phone.startsWith('+')
        ? phone
        : `+${phone}`
      : e.user_id > 0
        ? String(e.user_id)
        : ''
  if (!target) {
    return toast('该线索缺少有效 @用户名、手机号或 TG UID', 'info')
  }
  timelineLead.value = null
  store.rolesDraftInvite = {
    targets: [target],
    leadTag: e.tag?.trim().replace(/^#/, '') || undefined,
  }
  emit('navigate', 'roles')
}

function openNoteEditor(e: LeadPoolEntry) {
  editingNoteLead.value = e
  editingNoteDraft.value = e.note || ''
  editingTagDraft.value = e.tag || ''
}

async function saveNoteEditor() {
  const target = editingNoteLead.value
  if (!target || savingNote.value) return
  const checkedTag = cleanSingleLeadTag(editingTagDraft.value)
  if (!checkedTag.ok) {
    return toast('线索标签格式无效（请勿仅包含 # 或控制字符；如需清空标签请留空）', 'error')
  }
  savingNote.value = true
  const cleanTag = checkedTag.value
  const cleanNote = editingNoteDraft.value.trim()
  const prevTag = (target.tag || '').trim()
  const fSeq = ++funnelSeq
  try {
    const res = await api.updateLeadPoolItem(target.user_id, {
      tag: cleanTag,
      note: cleanNote,
    })
    if (isUnmounted) return
    target.tag = cleanTag
    target.note = cleanNote
    if (fSeq === funnelSeq && res.funnel) funnel.value = res.funnel
    if (editingNoteLead.value?.user_id === target.user_id) {
      editingNoteLead.value = null
    }
    toast('线索标签与跟进备注已更新', 'success')
    if (cleanTag !== prevTag) {
      void loadLeadPool(true)
    }
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '保存备注失败', 'error')
  } finally {
    if (!isUnmounted) savingNote.value = false
  }
}

async function applyBatchCrm() {
  if (batchBusy.value || clearingPool.value || removingLeadId.value !== null) return
  const ids = Array.from(selectedPoolIds.value)
  if (ids.length === 0) return toast('请先勾选要批量处理的线索', 'error')
  const checkedBatchTag = cleanSingleLeadTag(batchTag.value)
  if (!checkedBatchTag.ok) {
    return toast('批量分组标签格式无效（请勿仅包含 # 或控制字符；不改标签请留空）', 'error')
  }
  const cleanBatchTag = checkedBatchTag.value
  const cleanBatchNote = batchNote.value.trim()
  if (!batchStatus.value && !cleanBatchTag && !cleanBatchNote) {
    return toast('请选择批量修改的状态，或输入分组标签 / 批量跟进备注', 'error')
  }
  batchBusy.value = true
  const fSeq = ++funnelSeq
  try {
    const res = await api.batchUpdateLeadPool({
      user_ids: ids,
      status: batchStatus.value || undefined,
      tag: cleanBatchTag || undefined,
      note: cleanBatchNote || undefined,
      note_mode: cleanBatchNote ? batchNoteMode.value : undefined,
    })
    if (isUnmounted) return
    if (fSeq === funnelSeq && res.funnel) funnel.value = res.funnel
    toast(`已批量更新 ${res.updated} 条线索`, 'success')
    batchStatus.value = ''
    batchTag.value = ''
    batchNote.value = ''
    await loadLeadPool(true)
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '批量更新失败', 'error')
  } finally {
    if (!isUnmounted) batchBusy.value = false
  }
}

/** 仅导出当前勾选的线索子集为 UTF-8 BOM CSV（含公式注入防护）。 */
function exportSelectedPoolCsv() {
  const picked = poolEntries.value.filter((e) => selectedPoolIds.value.has(e.user_id))
  if (picked.length === 0) {
    return toast('当前筛选视图中没有已勾选的可导出线索', 'info')
  }
  const esc = (raw: unknown) => {
    let s = String(raw ?? '')
    const trimmedStart = s.trimStart()
    if (trimmedStart && ['=', '+', '-', '@', '\t', '\r'].includes(trimmedStart[0])) {
      s = `'${s}`
    }
    return `"${s.replace(/"/g, '""')}"`
  }
  const header = [
    'user_id',
    'username',
    'name',
    'phone',
    'status',
    'tag',
    'source_group',
    'follow_up_count',
    'last_variant',
    'last_contacted_at',
    'note',
    'updated_at',
    'intent_score',
    'timeline_count',
  ]
  const rows = [
    header.join(','),
    ...picked.map((e) =>
      [
        e.user_id,
        e.username ? `@${e.username}` : '',
        e.name,
        e.phone,
        e.status,
        e.tag,
        e.source_group,
        e.follow_up_count || 0,
        e.last_variant || '',
        e.last_contacted_at || '',
        e.note || '',
        e.updated_at || '',
        e.intent_score ?? 0,
        e.timeline_count ?? 0,
      ]
        .map(esc)
        .join(','),
    ),
  ]
  const blob = new Blob(['\uFEFF' + rows.join('\r\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `crm-selected-leads-${picked.length}.csv`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${picked.length} 条已选线索 CSV`, 'success')
}

async function batchBlacklistSelected() {
  if (batchBusy.value || clearingPool.value || removingLeadId.value !== null) return
  const ids = Array.from(selectedPoolIds.value)
  if (ids.length === 0) return toast('请先勾选需要拉黑的线索', 'error')
  batchBusy.value = true
  try {
    const ok = await askConfirm({
      title: '批量加入全局防重黑名单',
      message: `将选中的 ${ids.length} 位客户写入全局防重黑名单（此后私发、监控及自动追单均永久跳过），并同步将 CRM 状态标为「无效/跳过」。确认执行？`,
      confirmText: '确认批量拉黑',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const fSeq = ++funnelSeq
    const bl = await api.dedupAddBlacklist(ids.join('\n'))
    if (isUnmounted) return
    const upd = await api.batchUpdateLeadPool({ user_ids: ids, status: 'ignored' })
    if (isUnmounted) return
    if (fSeq === funnelSeq && upd.funnel) funnel.value = upd.funnel
    selectedPoolIds.value = new Set()
    await loadLeadPool(true)
    if (!isUnmounted) {
      toast(`已拉黑 ${bl.added} 位客户并更新 ${upd.updated} 条 CRM 状态为「无效/跳过」`, 'success')
    }
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '批量拉黑失败', 'error')
  } finally {
    if (!isUnmounted) batchBusy.value = false
  }
}

async function batchDeleteSelected() {
  if (!canClearPool.value || batchBusy.value || clearingPool.value || removingLeadId.value !== null) return
  const ids = Array.from(selectedPoolIds.value)
  if (ids.length === 0) return toast('请先勾选需要移除的线索', 'error')
  batchBusy.value = true
  try {
    const ok = await askConfirm({
      title: '批量移除已选线索',
      message: `确定从本地 CRM 线索池永久移除选中的 ${ids.length} 条记录？不会影响全局防重库历史记录。`,
      confirmText: '确认移除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.deleteLeadPool(ids)
    if (isUnmounted) return
    poolTotal.value = res.total
    selectedPoolIds.value = new Set()
    if (editingNoteLead.value && ids.includes(editingNoteLead.value.user_id)) {
      editingNoteLead.value = null
    }
    await loadLeadPool(true)
    if (!isUnmounted) toast(`已批量移除 ${res.removed} 条线索`, 'success')
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '批量移除失败', 'error')
  } finally {
    if (!isUnmounted) batchBusy.value = false
  }
}

function clickPoolTagChip(tag: string) {
  poolTagFilter.value = poolTagFilter.value.trim() === tag ? '' : tag
  loadLeadPool(false)
}

async function removePoolLead(uid: number) {
  if (!canClearPool.value || removingLeadId.value !== null || batchBusy.value || clearingPool.value) return
  removingLeadId.value = uid
  try {
    const res = await api.deleteLeadPool([uid])
    if (isUnmounted) return
    poolEntries.value = poolEntries.value.filter((x) => x.user_id !== uid)
    confirmedStatusByUid.delete(uid)
    poolTotal.value = res.total
    const next = new Set(selectedPoolIds.value)
    next.delete(uid)
    selectedPoolIds.value = next
    if (editingNoteLead.value?.user_id === uid) {
      editingNoteLead.value = null
    }
    await loadLeadPool(true)
    if (!isUnmounted) toast(`已从线索池移除 ${uid}`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除失败', 'error')
  } finally {
    if (removingLeadId.value === uid) removingLeadId.value = null
  }
}

async function clearPool() {
  if (!canClearPool.value || clearingPool.value || batchBusy.value || removingLeadId.value !== null) return
  clearingPool.value = true
  try {
    const ok = await askConfirm({
      title: '清空本地持久化线索池',
      message: `当前本地线索池共保存 ${poolTotal.value} 条线索记录。清空后不可恢复，是否继续？`,
      confirmText: '确认清空线索池',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.clearLeadPool()
    if (isUnmounted) return
    ++poolLoadSeq
    ++funnelSeq
    poolLoading.value = false
    poolEntries.value = []
    confirmedStatusByUid.clear()
    selectedPoolIds.value = new Set()
    editingNoteLead.value = null
    knownPoolTags.value = []
    poolTagFilter.value = ''
    poolTotal.value = 0
    funnel.value = {
      total: 0,
      new_count: 0,
      contacted: 0,
      replied: 0,
      converted: 0,
      ignored: 0,
      reply_rate_pct: 0,
      conversion_rate_pct: 0,
    }
    toast(`已清空 ${res.cleared} 条线索记录`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空失败', 'error')
  } finally {
    if (!isUnmounted) clearingPool.value = false
  }
}

async function exportPoolCsv() {
  if (exportingPoolCsv.value) return
  const checkedFilterTag = cleanSingleLeadTag(poolTagFilter.value)
  if (!checkedFilterTag.ok) {
    return toast('筛选标签格式无效（请勿仅包含 # 或控制字符；导出全部请清空）', 'error')
  }
  const url = api.buildLeadPoolExportUrl({
    tag: checkedFilterTag.value || undefined,
    status: poolStatusFilter.value,
    q: poolSearch.value.trim() || undefined,
    exclude_dedup: poolExcludeDedup.value || undefined,
    silent_hours: poolSilentHours.value > 0 ? poolSilentHours.value : undefined,
    max_followups:
      showMaxFollowups.value && poolMaxFollowups.value >= 0 ? poolMaxFollowups.value : undefined,
    premium_only: poolPremiumOnly.value || undefined,
    require_username: poolRequireUsername.value || undefined,
  })
  exportingPoolCsv.value = true
  try {
    const meta = await downloadAuthenticatedFile(url, 'lead-pool.csv')
    if (isUnmounted) return
    const count = meta.exportedCount ?? meta.totalCount
    if (meta.truncated) {
      toast(
        `已导出前 ${count ?? 50000} 条线索 CSV（已达单次导出上限，请按标签或状态缩小范围分批导出）`,
        'info',
      )
    } else {
      toast(count !== null ? `已导出 ${count} 条线索 CSV` : '已开始下载线索 CSV', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导出线索 CSV 失败', 'error')
  } finally {
    if (!isUnmounted) exportingPoolCsv.value = false
  }
}

function sendPoolToDirectList(followup = false) {
  const rawSrc = selectedPoolEntries.value.length > 0 ? selectedPoolEntries.value : sortedPoolEntries.value
  if (rawSrc.length === 0) return toast('当前没有可带入的线索', 'info')
  const src = followup
    ? rawSrc.filter((l) => l.status !== 'replied' && l.status !== 'converted' && l.status !== 'ignored')
    : rawSrc
  if (src.length === 0) {
    return toast('所选线索均已回复、已转化或已标记无效，无需二次追单', 'info')
  }
  const lines = src.map((l) => {
    const u = (l.username || '').trim().replace(/^@/, '')
    if (u) return `@${u}`
    const p = (l.phone || '').trim()
    if (p) return p.startsWith('+') ? p : `+${p}`
    return String(l.user_id)
  })
  store.directListDraftTargets = lines.join('\n')
  store.directListDraftFollowup = followup
  toast(
    followup
      ? `已带入 ${lines.length} 条沉默线索至「指定名单私发」（已自动开启受控二次追单模式）`
      : `已带入 ${lines.length} 条${selectedPoolEntries.value.length > 0 ? '已勾选' : '当前筛选'}线索到「指定名单私发」`,
    'success',
  )
  emit('navigate', 'direct_list')
}

function downloadBlob(content: string, filename: string, mime: string) {
  const blob = new Blob([content], { type: mime })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

function exportCsv() {
  if (filteredLeads.value.length === 0) return toast('没有可导出的线索', 'info')
  const esc = (v: string) => {
    const raw = String(v ?? '')
    const trimmed = raw.replace(/^[ \u00a0]+/, '')
    const needsGuard =
      /^[=@\t\r\n]/.test(trimmed) || (/^[+-]/.test(trimmed) && !/^[+-]\d*$/.test(trimmed))
    const safe = needsGuard ? `'${raw}` : raw
    return `"${safe.replace(/"/g, '""')}"`
  }
  const rows = [
    ['user_id', 'username', 'name', 'phone', 'source_group', 'activity', 'premium', 'is_admin', 'source'].join(','),
    ...filteredLeads.value.map((l) =>
      [
        l.user_id,
        esc(l.username || ''),
        esc(l.name),
        esc(l.phone),
        esc(l.source_group || ''),
        esc(l.last_seen_label || ''),
        l.is_premium ? 'yes' : 'no',
        l.is_admin ? 'yes' : 'no',
        l.source,
      ].join(','),
    ),
  ]
  downloadBlob('\uFEFF' + rows.join('\n'), `tg-leads-${Date.now()}.csv`, 'text/csv;charset=utf-8')
}

function exportTxt() {
  if (filteredLeads.value.length === 0) return toast('没有可导出的线索', 'info')
  const lines = filteredLeads.value.map((l) => {
    const u = (l.username || '').trim().replace(/^@/, '')
    if (u) return `@${u}`
    const p = (l.phone || '').trim()
    if (p) return p.startsWith('+') ? p : `+${p}`
    return String(l.user_id)
  })
  downloadBlob(lines.join('\n'), `tg-leads-${Date.now()}.txt`, 'text/plain;charset=utf-8')
}

async function copyScrapeUsernames() {
  const handles = filteredLeads.value
    .map((l) => (l.username ? `@${l.username}` : ''))
    .filter(Boolean)
  if (handles.length === 0) {
    return toast('当前筛选结果中没有带 @用户名的线索', 'info')
  }
  try {
    await navigator.clipboard.writeText(handles.join('\n'))
    toast(`已复制 ${handles.length} 个 @用户名到剪贴板`, 'success')
  } catch {
    toast('复制失败，请手动导出 TXT', 'error')
  }
}

function sendPoolToInviteGroup() {
  const src = selectedPoolEntries.value.length > 0 ? selectedPoolEntries.value : sortedPoolEntries.value
  const lines = src
    .map((l) => {
      if (l.username?.trim()) return `@${l.username.trim().replace(/^@+/, '')}`
      if (l.phone?.trim()) return l.phone.trim().startsWith('+') ? l.phone.trim() : `+${l.phone.trim()}`
      return l.user_id ? String(l.user_id) : ''
    })
    .filter(Boolean)
  if (lines.length === 0) {
    return toast('所选线索中没有可带入的 @用户名、手机号或 TG UID', 'info')
  }
  store.inviteGroupDraftTargets = lines.join('\n')
  store.phoneInviteOpenTab = 'invite'
  toast(`已带入 ${lines.length} 条目标至「筛号与拉群 → 批量拉人进群」`, 'success')
  emit('navigate', 'phone_invite')
}

function sendScrapeToInviteGroup() {
  const lines = filteredLeads.value
    .map((l) => {
      if (l.username?.trim()) return `@${l.username.trim().replace(/^@+/, '')}`
      if (l.phone?.trim()) return l.phone.trim().startsWith('+') ? l.phone.trim() : `+${l.phone.trim()}`
      return l.user_id ? String(l.user_id) : ''
    })
    .filter(Boolean)
  if (lines.length === 0) {
    return toast('当前采集结果中没有可带入拉群的目标', 'info')
  }
  store.inviteGroupDraftTargets = lines.join('\n')
  store.phoneInviteOpenTab = 'invite'
  toast(`已带入 ${lines.length} 条目标至「筛号与拉群 → 批量拉人进群」`, 'success')
  emit('navigate', 'phone_invite')
}

function sendToDirectList() {
  if (filteredLeads.value.length === 0) return toast('当前没有可带入的线索', 'info')
  const lines = filteredLeads.value.map((l) => {
    const u = (l.username || '').trim().replace(/^@/, '')
    if (u) return `@${u}`
    const p = (l.phone || '').trim()
    if (p) return p.startsWith('+') ? p : `+${p}`
    return String(l.user_id)
  })
  store.directListDraftTargets = lines.join('\n')
  store.directListDraftFollowup = false
  toast(`已带入 ${lines.length} 条目标到「指定名单私发」`, 'success')
  emit('navigate', 'direct_list')
}

function activityBadgeClass(label?: string): string {
  if (label === '在线' || label === '刚发言' || label === '近期活跃') return 'badge-green'
  if (label === '一周内') return 'badge-blue'
  if (label === '一月内') return 'badge-amber'
  return 'badge-gray'
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- 顶部分段切换：实时采集 vs 本地 CRM 线索池 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-5 py-3.5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">多群线索采集与 CRM 转化线索池</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          支持多群合并去重采集与活跃度/会员过滤；私信发出自动标「已私信」、客户回复自动标「已回复」，量化引流回复率与成单转化。
        </p>
      </div>
      <div class="segmented">
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'scrape' }"
          @click="switchTab('scrape')"
        >
          <Crosshair class="mr-1 inline h-3.5 w-3.5" />
          实时多群采集
        </button>
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'pool' }"
          @click="switchTab('pool')"
        >
          <Database class="mr-1 inline h-3.5 w-3.5" />
          CRM 线索池
          <span class="badge badge-blue ml-1.5 tabular-nums">{{ poolTotal }}</span>
        </button>
      </div>
    </div>

    <!-- Tab 1: 实时采集 -->
    <template v-if="activeTab === 'scrape'">
      <div class="card space-y-4 p-5">
        <div class="grid grid-cols-1 gap-3 md:grid-cols-12">
          <div class="md:col-span-5">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
              读取账号与目标群组（支持多选同号群组合并去重）
            </label>
            <button class="btn w-full justify-between" @click="pickerOpen = true">
              <span class="flex min-w-0 items-center gap-1.5 truncate">
                <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
                <span class="truncate" :class="pickedGroups.length ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                  {{
                    pickedGroups.length === 0
                      ? '点击选择账号与群组（最多 20 群）…'
                      : pickedGroups.length === 1
                        ? `${pickedGroups[0].account_label} · ${pickedGroups[0].group_title}`
                        : `${pickedGroups[0].account_label} · 已选 ${pickedGroups.length} 个群组`
                  }}
                </span>
              </span>
              <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
            </button>
          </div>

          <div class="md:col-span-3">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">采集模式</label>
            <div class="segmented w-full">
              <button
                type="button"
                class="segmented-btn flex-1"
                :class="{ 'segmented-btn-active': source === 'active_senders' }"
                @click="source = 'active_senders'"
              >
                活跃发言者
              </button>
              <button
                type="button"
                class="segmented-btn flex-1"
                :class="{ 'segmented-btn-active': source === 'members' }"
                @click="source = 'members'"
              >
                可见群成员
              </button>
            </div>
          </div>

          <div class="md:col-span-2">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">活跃度筛选</label>
            <AppSelect
              v-model="activityFilter"
              :options="[
                { value: 'all', label: '全部活跃度' },
                { value: 'online_or_recently', label: '仅在线 / 近期活跃' },
                { value: 'within_week', label: '一周内活跃' },
                { value: 'within_month', label: '一月内活跃' },
              ]"
            />
          </div>

          <div class="md:col-span-2">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">单群上限（10–1000）</label>
            <input v-model.number="limit" type="number" min="10" max="1000" class="input tabular-nums" />
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-3 rounded-[6px] bg-[var(--surface-alt)] px-4 py-3 text-xs">
          <div class="flex flex-wrap items-center gap-x-4 gap-y-2 text-[var(--ink-secondary)]">
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="requireUsername" type="checkbox" />
              <span>仅保留有 @用户名</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="premiumOnly" type="checkbox" />
              <span>仅限 Premium 会员</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="excludeBots" type="checkbox" />
              <span>排除机器人</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="excludeAdmins" type="checkbox" />
              <span>排除管理员</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="excludeDedup" type="checkbox" />
              <span>排除去重库已发</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="saveToPool" type="checkbox" />
              <span>自动入本地线索池</span>
            </label>
            <input
              v-model="poolTag"
              class="input !w-32 !bg-[var(--surface)] !py-1 !text-xs"
              placeholder="分组标签（选填）"
              title="入池时附加的分组标签，如：币圈高活 / 欧美电商"
            />
          </div>

          <button class="btn btn-primary shrink-0" :disabled="scraping || pickedGroups.length === 0" @click="runScrape">
            <Crosshair class="h-3.5 w-3.5" :class="{ 'animate-spin': scraping }" />
            {{ scraping ? '正在采集中…' : '开始采集线索' }}
          </button>
        </div>

        <div
          v-if="resultGroupErrors.length > 0"
          class="rounded-[6px] border border-amber-300/60 bg-amber-50/70 px-3.5 py-2 text-xs text-amber-800 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200"
        >
          部分群组采集失败：{{ resultGroupErrors.join('；') }}
        </div>
      </div>

      <!-- 采集结果表格 -->
      <div class="card overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2.5 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-[14px] font-semibold text-[var(--ink)]">
              本次采集结果
              <span v-if="resultGroupTitle" class="font-normal text-[var(--muted)]"> · {{ resultGroupTitle }}</span>
            </h3>
            <template v-if="stats">
              <span class="badge badge-blue tabular-nums">保留 {{ stats.kept }}</span>
              <span class="badge badge-gray tabular-nums">扫描 {{ stats.scanned }}</span>
              <span v-if="stats.filtered_dedup > 0" class="badge badge-amber tabular-nums">
                防重过滤 {{ stats.filtered_dedup }}
              </span>
              <span v-if="(stats.filtered_inactive || 0) > 0" class="badge badge-gray tabular-nums">
                低活过滤 {{ stats.filtered_inactive }}
              </span>
              <span v-if="(stats.filtered_non_premium || 0) > 0" class="badge badge-gray tabular-nums">
                非会员过滤 {{ stats.filtered_non_premium }}
              </span>
              <span v-if="stats.filtered_no_username > 0" class="badge badge-gray tabular-nums">
                无用户名 {{ stats.filtered_no_username }}
              </span>
            </template>
          </div>

          <div class="flex flex-wrap items-center gap-2">
            <div class="relative">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input v-model="search" class="input !w-44 !py-1 !pl-8 !pr-7 !text-xs" placeholder="过滤姓名 / @用户名…" />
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
            <button
              class="btn btn-xs"
              :disabled="filteredLeads.length === 0 || savingPool"
              @click="manualSaveToPool"
            >
              <Database class="h-3 w-3" />
              {{ savingPool ? '入池中…' : '存入线索池' }}
            </button>
            <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="copyScrapeUsernames">
              <Copy class="h-3 w-3" />
              复制 @用户名
            </button>
            <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="exportTxt">
              <Download class="h-3 w-3" />
              TXT
            </button>
            <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="exportCsv">
              <FileSpreadsheet class="h-3 w-3" />
              CSV
            </button>
            <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="sendScrapeToInviteGroup">
              <UserPlus class="h-3 w-3" />
              带入拉人进群
            </button>
            <button class="btn btn-accent btn-xs" :disabled="filteredLeads.length === 0" @click="sendToDirectList">
              <Send class="h-3 w-3" />
              一键带入名单私发 ({{ filteredLeads.length }})
            </button>
          </div>
        </div>

        <div class="table-wrap max-h-[520px] overflow-y-auto">
          <table class="data-table">
            <thead>
              <tr>
                <th>用户 ID</th>
                <th>@用户名</th>
                <th>昵称</th>
                <th>来源群组</th>
                <th>活跃度</th>
                <th>属性</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="filteredLeads.length === 0">
                <td colspan="6" class="py-12 text-center text-xs text-[var(--muted)]">
                  {{ leads.length === 0 ? '选择群组后点击「开始采集线索」' : '没有匹配当前搜索词的线索' }}
                </td>
              </tr>
              <tr v-for="l in scrapePageRows" :key="l.user_id">
                <td class="mono text-xs text-[var(--muted)]">{{ l.user_id }}</td>
                <td class="mono text-xs font-semibold text-[var(--accent)]">
                  <button
                    v-if="l.username"
                    type="button"
                    class="inline-flex cursor-pointer items-center gap-1 hover:underline"
                    :title="`点击复制 @${l.username}`"
                    @click="copyLeadHandle(`@${l.username}`)"
                  >
                    <span>@{{ l.username }}</span>
                    <Copy class="h-3 w-3 opacity-60" />
                  </button>
                  <span v-else>—</span>
                </td>
                <td class="text-xs font-medium text-[var(--ink)]">{{ l.name || '—' }}</td>
                <td class="max-w-[180px] truncate text-xs text-[var(--muted)]">{{ l.source_group || '—' }}</td>
                <td>
                  <span class="badge" :class="activityBadgeClass(l.last_seen_label)">
                    {{ l.last_seen_label || '未知' }}
                  </span>
                </td>
                <td>
                  <div class="flex flex-wrap items-center gap-1">
                    <span v-if="l.is_premium" class="badge badge-blue">
                      <Sparkles class="mr-0.5 inline h-2.5 w-2.5" />Premium
                    </span>
                    <span class="badge badge-gray">
                      {{ l.source === 'active_sender' ? '活跃发言' : '群成员' }}
                    </span>
                    <span v-if="l.is_admin" class="badge badge-amber">管理员</span>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <div
          v-if="filteredLeads.length > 0"
          class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3 text-xs text-[var(--muted)]"
        >
          <div class="flex items-center gap-2.5">
            <span class="tabular-nums">
              第 {{ scrapePage }} / {{ scrapeTotalPages }} 页 · 采集结果 {{ filteredLeads.length }} 条
            </span>
            <AppSelect
              v-model="scrapePageSize"
              :options="[
                { value: 50, label: '50 条/页' },
                { value: 100, label: '100 条/页' },
                { value: 200, label: '200 条/页' },
              ]"
              size="xs"
              fit
              align="right"
              tabular
              @change="scrapePage = 1"
            />
          </div>
          <div class="flex gap-2">
            <button class="btn btn-xs" :disabled="scrapePage <= 1" @click="scrapePage--">上一页</button>
            <button class="btn btn-xs" :disabled="scrapePage >= scrapeTotalPages" @click="scrapePage++">下一页</button>
          </div>
        </div>
      </div>
    </template>

    <!-- Tab 2: 本地 CRM 转化线索池 -->
    <template v-else>
      <!-- CRM 转化漏斗 KPI 条 -->
      <div class="grid grid-cols-2 gap-2 sm:grid-cols-3 lg:grid-cols-6">
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'all' && poolSilentHours === 0 ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('all')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">线索池总量</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-[var(--ink)]">{{ funnel.total }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'new' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('new')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">未触达 (New)</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-slate-700 dark:text-slate-200">{{ funnel.new_count }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'contacted' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('contacted')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">已私信 (Contacted)</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-[var(--accent)]">{{ funnel.contacted }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'replied' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('replied')"
        >
          <div class="flex items-center justify-between text-[11.5px] text-[var(--muted)]">
            <span>已回复</span>
            <span class="tabular-nums font-semibold text-amber-600 dark:text-amber-400">
              回复率 {{ funnel.reply_rate_pct }}%
            </span>
          </div>
          <div class="mt-1 tabular-nums text-xl font-bold text-amber-600 dark:text-amber-400">{{ funnel.replied }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'converted' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('converted')"
        >
          <div class="flex items-center justify-between text-[11.5px] text-[var(--muted)]">
            <span>已转化</span>
            <span class="tabular-nums font-semibold text-emerald-700 dark:text-emerald-400">
              转化率 {{ funnel.conversion_rate_pct }}%
            </span>
          </div>
          <div class="mt-1 tabular-nums text-xl font-bold text-emerald-700 dark:text-emerald-400">{{ funnel.converted }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'ignored' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('ignored')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">无效 / 拉黑</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-rose-600 dark:text-rose-400">{{ funnel.ignored }}</div>
        </button>
      </div>

      <div class="card overflow-hidden">
        <div class="space-y-2.5 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <!-- 第一行：核心搜索筛选 + 主行动与更多操作下拉 -->
          <div class="flex flex-wrap items-center justify-between gap-2.5">
            <div class="flex flex-wrap items-center gap-2">
              <div class="relative">
                <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
                <input
                  v-model="poolSearch"
                  class="input !w-52 !py-1 !pl-8 !pr-7 !text-xs"
                  placeholder="搜 @用户名 / 来源群 / 变体 / 备注…"
                  @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); loadLeadPool(false) } }"
                />
                <button
                  v-if="poolSearch"
                  type="button"
                  class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
                  title="清除搜索词"
                  @click="poolSearch = ''; loadLeadPool(false)"
                >
                  <X class="h-3.5 w-3.5" />
                </button>
              </div>
              <div class="relative">
                <input
                  v-model="poolTagFilter"
                  class="input !w-32 !py-1 !pr-7 !text-xs"
                  placeholder="标签筛选…"
                  @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); loadLeadPool(false) } }"
                />
                <button
                  v-if="poolTagFilter"
                  type="button"
                  class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
                  title="清除标签筛选"
                  @click="poolTagFilter = ''; loadLeadPool(false)"
                >
                  <X class="h-3.5 w-3.5" />
                </button>
              </div>
              <AppSelect
                :model-value="poolSilentHours"
                :options="SILENT_HOURS_OPTIONS"
                size="xs"
                fit
                :menu-min-width="168"
                @update:model-value="onSilentHoursChange($event)"
              />
              <AppSelect
                v-if="poolSilentHours > 0 || poolStatusFilter === 'contacted'"
                v-model="poolMaxFollowups"
                :options="MAX_FOLLOWUP_OPTIONS"
                size="xs"
                fit
                :menu-min-width="148"
                @update:model-value="loadLeadPool(false)"
              />
              <AppSelect
                v-model="poolSort"
                :options="POOL_SORT_OPTIONS"
                size="xs"
                fit
                :menu-min-width="126"
                @change="poolPage = 1"
              />
              <button class="btn btn-xs" :disabled="poolLoading" @click="loadLeadPool(false)">
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': poolLoading }" />
                查询
              </button>
              <button v-if="hasActivePoolFilters" class="btn btn-ghost btn-xs" @click="resetPoolFilters">
                重置筛选
              </button>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <button
                v-if="poolSilentHours > 0 || poolStatusFilter === 'contacted'"
                class="btn btn-primary btn-xs"
                :disabled="poolEntries.length === 0"
                title="带入指定名单私发并自动开启「受控二次追单模式」（放行沉默未回复客户，严格拦截黑名单与已回复/已转化客户）"
                @click="sendPoolToDirectList(true)"
              >
                <RotateCcw class="h-3 w-3" />
                {{
                  selectedPoolIds.size > 0
                    ? `一键二次追单 (${selectedPoolIds.size})`
                    : `一键二次追单 (${poolEntries.length})`
                }}
              </button>
              <button class="btn btn-accent btn-xs" :disabled="poolEntries.length === 0" @click="sendPoolToDirectList(false)">
                <Send class="h-3 w-3" />
                {{
                  selectedPoolIds.size > 0
                    ? `带入已选去私发 (${selectedPoolIds.size})`
                    : `带入名单私发 (${poolEntries.length})`
                }}
              </button>
              <div ref="poolActionsMenuRef" class="relative">
                <button
                  type="button"
                  class="btn btn-xs"
                  :aria-expanded="poolActionsMenuOpen"
                  @click="poolActionsMenuOpen = !poolActionsMenuOpen"
                >
                  <span>更多操作</span>
                  <ChevronDown
                    class="h-3 w-3 opacity-70 transition-transform"
                    :class="poolActionsMenuOpen ? 'rotate-180' : ''"
                  />
                </button>
                <div
                  v-if="poolActionsMenuOpen"
                  class="absolute right-0 top-full z-30 mt-1.5 w-48 rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1 shadow-lg"
                >
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)]"
                    @click="poolActionsMenuOpen = false; openFollowupSchedModal()"
                  >
                    <CalendarClock class="h-3.5 w-3.5 text-[var(--accent)]" />
                    <span>定时自动追单计划</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="poolEntries.length === 0"
                    @click="poolActionsMenuOpen = false; sendPoolToInviteGroup()"
                  >
                    <UserPlus class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>带入批量拉人进群</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="poolEntries.length === 0"
                    @click="poolActionsMenuOpen = false; handoffPoolToRoleInviter()"
                  >
                    <UserCheck class="h-3.5 w-3.5 text-blue-500" />
                    <span>转交「拉群专员」角色</span>
                  </button>
                  <div class="my-1 border-t border-[var(--line-subtle)]" />
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)]"
                    @click="poolActionsMenuOpen = false; openImportModal()"
                  >
                    <Upload class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>导入外部客户名单</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="poolTotal === 0 || exportingPoolCsv"
                    @click="poolActionsMenuOpen = false; exportPoolCsv()"
                  >
                    <FileSpreadsheet class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>{{ exportingPoolCsv ? '导出 CSV 中…' : '导出当前筛选 CSV' }}</span>
                  </button>
                  <template v-if="canClearPool">
                    <div class="my-1 border-t border-[var(--line-subtle)]" />
                    <button
                      type="button"
                      class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                      :disabled="poolTotal === 0"
                      @click="poolActionsMenuOpen = false; openHygieneModal()"
                    >
                      <ShieldCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                      <span>库体检 / 去重与冷线索治理</span>
                    </button>
                    <button
                      type="button"
                      class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-rose-600 transition hover:bg-rose-500/10 disabled:cursor-not-allowed disabled:opacity-45 dark:text-rose-400"
                      :disabled="poolTotal === 0 || clearingPool"
                      @click="poolActionsMenuOpen = false; clearPool()"
                    >
                      <Trash2 class="h-3.5 w-3.5" />
                      <span>清空本地线索池</span>
                    </button>
                  </template>
                </div>
              </div>
            </div>
          </div>

          <!-- 第二行：快捷布尔过滤 + 结果计数与全选 -->
          <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-2 text-xs">
            <div class="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-[var(--ink-secondary)]">
              <label class="flex cursor-pointer items-center gap-1.5">
                <input v-model="poolExcludeDedup" type="checkbox" :disabled="poolSilentHours > 0" @change="loadLeadPool(false)" />
                <span>跳过防重库已发</span>
              </label>
              <label class="flex cursor-pointer items-center gap-1.5" title="仅筛选 Telegram Premium 大会员线索">
                <input v-model="poolPremiumOnly" type="checkbox" @change="loadLeadPool(false)" />
                <span>仅大会员</span>
              </label>
              <label class="flex cursor-pointer items-center gap-1.5" title="仅筛选带公开 @username 的线索，便于名单私发或拉人进群">
                <input v-model="poolRequireUsername" type="checkbox" @change="loadLeadPool(false)" />
                <span>仅有 @用户名</span>
              </label>
              <label
                class="flex cursor-pointer items-center gap-1.5 font-medium text-emerald-700 dark:text-emerald-300"
                title="一键聚焦意向分 ≥ 60 且尚未成交/忽略的高潜力待转化客户，自动按意向分降序排列"
              >
                <input v-model="poolHighIntentOnly" type="checkbox" @change="onToggleHighIntentOnly" />
                <span>高意向待转化 ≥60分 ({{ highIntentPendingCount }})</span>
              </label>
            </div>
            <div class="flex flex-wrap items-center gap-3">
              <button
                v-if="sortedPoolEntries.length > poolPageRows.length && selectedPoolEntries.length < sortedPoolEntries.length"
                type="button"
                class="cursor-pointer text-xs font-medium text-[var(--accent)] hover:underline"
                @click="selectAllPoolEntries"
              >
                全选结果 ({{ sortedPoolEntries.length }})
              </button>
              <span class="text-xs text-[var(--muted)] tabular-nums">
                展示 {{ sortedPoolEntries.length }} / 总计 {{ poolTotal }} 条
              </span>
            </div>
          </div>

          <!-- 沉默线索筛选提示条 -->
          <div
            v-if="poolSilentHours > 0"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-amber-300/60 bg-amber-50/75 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200"
          >
            <span class="flex items-center gap-1.5">
              <Clock class="h-3.5 w-3.5 shrink-0" />
              当前筛选：已私信且超过 <strong>{{ poolSilentHours }} 小时</strong>仍未回复的沉默线索（已自动排除黑名单），点击「一键二次追单」即可定向唤醒。
            </span>
            <button
              type="button"
              class="text-xs font-medium underline hover:opacity-80"
              @click="onSilentHoursChange(0)"
            >
              退出沉默筛选
            </button>
          </div>

          <!-- 分组标签快捷筛选芯片栏 -->
          <div
            v-if="knownPoolTags.length > 0"
            class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5 text-xs"
          >
            <span class="mr-0.5 text-[11.5px] font-medium text-[var(--muted)]">线索标签：</span>
            <button
              type="button"
              class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
              :class="
                poolTagFilter.trim() === ''
                  ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                  : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
              "
              @click="clickPoolTagChip('')"
            >
              全部
            </button>
            <button
              v-for="item in knownPoolTags.slice(0, 14)"
              :key="item.tag"
              type="button"
              class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
              :class="
                poolTagFilter.trim() === item.tag
                  ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                  : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
              "
              @click="clickPoolTagChip(item.tag)"
            >
              #{{ item.tag }}
              <span class="tabular-nums opacity-75">({{ item.count }})</span>
            </button>
            <button
              v-if="canClearPool"
              type="button"
              class="ml-auto inline-flex cursor-pointer items-center gap-1 rounded-[4px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--muted)] transition hover:border-[var(--accent)] hover:text-[var(--accent)]"
              title="跨全库重命名、合并重复线索标签或清空过期线索标签，可选同步自动回复与定时追单"
              @click="openLeadTagManager"
            >
              <Tag class="h-3 w-3" />
              管理标签
            </button>
          </div>

          <!-- 勾选批量操作栏 -->
          <div
            v-if="selectedPoolIds.size > 0"
            class="flex flex-wrap items-center gap-2 rounded-[6px] bg-[var(--accent-soft)] px-3 py-2 text-xs"
          >
            <span class="font-semibold text-[var(--accent)] tabular-nums">已选 {{ selectedPoolIds.size }} 条：</span>
            <AppSelect
              v-model="batchStatus"
              :options="[{ value: '', label: '不改状态…' }, ...CRM_STATUS_OPTIONS]"
              size="xs"
              surface="card"
              fit
            />
            <input
              v-model="batchTag"
              class="input !w-32 !bg-[var(--surface)] !py-1 !text-xs"
              placeholder="批量改标签"
            />
            <div class="flex items-center gap-1">
              <AppSelect
                v-model="batchNoteMode"
                :options="[
                  { value: 'append', label: '追加备注' },
                  { value: 'replace', label: '覆盖备注' },
                ]"
                size="xs"
                surface="card"
                fit
              />
              <input
                v-model="batchNote"
                class="input !w-44 !bg-[var(--surface)] !py-1 !text-xs"
                placeholder="批量跟进备注（选填）"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); applyBatchCrm() } }"
              />
            </div>
            <button class="btn btn-primary btn-xs" :disabled="batchBusy" @click="applyBatchCrm">
              {{ batchBusy ? '更新中…' : '批量应用' }}
            </button>
            <button
              class="btn btn-xs"
              :disabled="batchBusy"
              title="将当前已勾选的线索子集直接导出为 CSV（UTF-8 BOM）"
              @click="exportSelectedPoolCsv"
            >
              <Download class="h-3 w-3" />
              导出已选
            </button>
            <button
              class="btn btn-xs"
              :disabled="batchBusy"
              title="将已选线索写入全局防重黑名单并标为无效/跳过"
              @click="batchBlacklistSelected"
            >
              <ShieldBan class="h-3 w-3 text-amber-600 dark:text-amber-400" />
              批量拉黑
            </button>
            <button
              v-if="canClearPool"
              class="btn btn-danger btn-xs"
              :disabled="batchBusy || clearingPool || removingLeadId !== null"
              title="从本地 CRM 线索池批量移除已勾选记录"
              @click="batchDeleteSelected"
            >
              <Trash2 class="h-3 w-3" />
              批量移除
            </button>
            <button class="btn btn-ghost btn-xs ml-auto" :disabled="batchBusy" @click="selectedPoolIds = new Set()">取消勾选</button>
          </div>
        </div>

        <div class="table-wrap max-h-[540px] overflow-y-auto">
          <div v-if="poolLoading" class="py-12 text-center text-xs text-[var(--muted)]">加载本地线索池中…</div>
          <table v-else class="data-table">
            <thead>
              <tr>
                <th class="w-9">
                  <input
                    type="checkbox"
                    :checked="allPoolPageSelected"
                    title="全选/取消当前页"
                    @change="toggleCurrentPoolPage"
                  />
                </th>
                <th>客户（@用户名 / 昵称）</th>
                <th>跟进状态</th>
                <th>来源 / 活跃</th>
                <th>标签与备注</th>
                <th>更新时间</th>
                <th class="w-24 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="poolEntries.length === 0">
                <td colspan="7" class="py-12 text-center text-xs text-[var(--muted)]">
                  当前筛选条件下暂无线索记录。
                </td>
              </tr>
              <tr v-for="e in poolPageRows" :key="e.user_id">
                <td>
                  <input
                    type="checkbox"
                    :checked="selectedPoolIds.has(e.user_id)"
                    @change="togglePoolRow(e.user_id)"
                  />
                </td>
                <td>
                  <div class="flex items-center gap-2.5">
                    <EntityAvatar
                      kind="user"
                      :seed="e.user_id"
                      :alt="e.name || e.username || String(e.user_id)"
                      size="sm"
                      shape="circle"
                    />
                    <div class="min-w-0">
                      <div class="flex items-center gap-1.5">
                        <span class="text-xs font-semibold text-[var(--ink)]">{{ e.name || '未命名' }}</span>
                        <span v-if="e.is_premium" class="badge badge-blue">Premium</span>
                      </div>
                      <div class="mono mt-0.5 flex items-center gap-1 text-[11px] text-[var(--muted)]">
                        <button
                          v-if="e.username"
                          type="button"
                          class="inline-flex cursor-pointer items-center gap-0.5 text-[var(--accent)] hover:underline"
                          :title="`点击复制 @${e.username}`"
                          @click="copyLeadHandle(`@${e.username}`)"
                        >
                          <span>@{{ e.username }}</span>
                          <Copy class="h-2.5 w-2.5 opacity-65" />
                        </button>
                        <span v-if="e.username">·</span>
                        <span>ID {{ e.user_id }}</span>
                      </div>
                    </div>
                  </div>
                </td>
                <td>
                  <div class="flex flex-col items-start gap-1">
                    <AppSelect
                      :model-value="e.status"
                      :options="CRM_STATUS_OPTIONS"
                      size="xs"
                      fit
                      @update:model-value="updateLeadStatus(e, $event)"
                    />
                    <span
                      v-if="(e.follow_up_count ?? 0) > 0"
                      class="badge badge-amber !px-1.5 !py-0 !text-[10px] tabular-nums"
                    >
                      已追单 {{ e.follow_up_count }} 次
                    </span>
                    <span
                      v-if="e.last_variant"
                      class="badge !bg-violet-500/12 !text-violet-700 dark:!text-violet-300 !px-1.5 !py-0 !text-[10px] max-w-[140px] truncate"
                      :title="`最近触达话术变体：${e.last_variant}`"
                    >
                      {{ e.last_variant }}
                    </span>
                  </div>
                </td>
                <td>
                  <button
                    v-if="e.source_group"
                    type="button"
                    class="block max-w-[160px] cursor-pointer truncate text-left text-xs text-[var(--ink-secondary)] transition hover:text-[var(--accent)] hover:underline"
                    :title="`点击筛选来源群「${e.source_group}」`"
                    @click="quickFilterPoolSearch(e.source_group)"
                  >
                    {{ e.source_group }}
                  </button>
                  <div v-else class="text-xs text-[var(--muted)]">—</div>
                  <div class="mt-0.5 flex flex-wrap items-center gap-1">
                    <span class="badge" :class="activityBadgeClass(e.last_seen_label)">
                      {{ e.last_seen_label || '未知' }}
                    </span>
                    <span
                      v-if="e.intent_score !== undefined"
                      class="badge tabular-nums"
                      :class="intentScoreBadgeClass(e.intent_score)"
                      :title="`综合意向度评分 ${e.intent_score}/100（基于状态、活跃度、会员与 ${e.timeline_count ?? 0} 条互动轨迹）`"
                    >
                      意向 {{ e.intent_score }}
                    </span>
                  </div>
                </td>
                <td class="max-w-[220px]">
                  <div class="flex flex-wrap items-center gap-1">
                    <button
                      v-if="e.tag"
                      type="button"
                      class="badge badge-amber cursor-pointer transition hover:opacity-80"
                      :title="`点击筛选标签 #${e.tag}`"
                      @click="clickPoolTagChip(e.tag)"
                    >
                      #{{ e.tag }}
                    </button>
                    <span v-if="e.note" class="truncate text-xs text-[var(--ink-secondary)]" :title="e.note">
                      {{ e.note }}
                    </span>
                    <span v-if="!e.tag && !e.note" class="text-xs text-[var(--muted)]">—</span>
                  </div>
                </td>
                <td class="tabular-nums text-xs text-[var(--muted)]">
                  <div>{{ e.updated_at }}</div>
                  <div v-if="e.last_contacted_at" class="mt-0.5 text-[10.5px] text-[var(--accent)]">
                    触达 {{ e.last_contacted_at }}
                  </div>
                </td>
                <td class="text-right">
                  <div class="inline-flex items-center gap-1">
                    <button
                      v-if="e.username"
                      class="btn btn-xs"
                      :title="`携带 @${e.username} 直达聊天窗发起 1 对 1 私聊`"
                      @click="openChatWithLead(e)"
                    >
                      <MessageSquare class="h-3 w-3" />
                    </button>
                    <button class="btn btn-xs" title="查看客户全周期跟进时间线" @click="openLeadTimeline(e)">
                      <History class="h-3 w-3 text-[var(--accent)]" />
                      <span v-if="(e.timeline_count ?? 0) > 0" class="tabular-nums text-[10px]">{{ e.timeline_count }}</span>
                    </button>
                    <button class="btn btn-xs" title="编辑标签与跟进备注" @click="openNoteEditor(e)">
                      <Pencil class="h-3 w-3" />
                    </button>
                    <button
                      v-if="canClearPool"
                      class="btn btn-ghost btn-xs"
                      :disabled="removingLeadId !== null || batchBusy || clearingPool"
                      @click="removePoolLead(e.user_id)"
                    >
                      移除
                    </button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <div
          v-if="poolEntries.length > 0"
          class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3 text-xs text-[var(--muted)]"
        >
          <div class="flex items-center gap-2.5">
            <span class="tabular-nums">第 {{ poolPage }} / {{ poolTotalPages }} 页 · 当前结果 {{ poolEntries.length }} 条</span>
            <AppSelect
              v-model="poolPageSize"
              :options="[
                { value: 20, label: '20 条/页' },
                { value: 50, label: '50 条/页' },
                { value: 100, label: '100 条/页' },
              ]"
              size="xs"
              fit
              align="right"
              tabular
              @change="poolPage = 1"
            />
          </div>
          <div class="flex gap-2">
            <button class="btn btn-xs" :disabled="poolPage <= 1" @click="poolPage--">上一页</button>
            <button class="btn btn-xs" :disabled="poolPage >= poolTotalPages" @click="poolPage++">下一页</button>
          </div>
        </div>
      </div>
    </template>

    <!-- 定时自动追单计划弹窗 & 外部客户名单批量导入弹窗 -->
    <LeadFollowupScheduleModal
      :open="showFollowupSched"
      :initial-tag="poolTagFilter"
      :initial-silent-hours="poolSilentHours"
      :initial-max-followups="showMaxFollowups ? poolMaxFollowups : -1"
      @close="showFollowupSched = false"
    />
    <LeadImportModal
      :open="showImportModal"
      @close="showImportModal = false"
      @imported="onLeadsImported"
    />

    <!-- CRM 客户全周期跟进时间线弹窗 -->
    <div
      v-if="timelineLead"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!timelineSubmitting && (timelineLead = null)"
    >
      <div class="modal-panel flex max-h-[84vh] w-full max-w-xl flex-col overflow-hidden">
        <div class="flex items-start justify-between gap-3 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="min-w-0">
            <div class="flex flex-wrap items-center gap-2">
              <h3 class="truncate text-[15px] font-semibold text-[var(--ink)]">
                客户跟进时间线 · {{ timelineLead.name || timelineLead.user_id }}
              </h3>
              <span class="badge tabular-nums" :class="intentScoreBadgeClass(timelineScore)">
                意向分 {{ timelineScore }} / 100
              </span>
            </div>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              {{ timelineLead.username ? `@${timelineLead.username} · ` : '' }}来源：{{ timelineLead.source_group || timelineLead.source || '手动录入' }}
            </p>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" @click="timelineLead = null">
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="flex-1 space-y-3 overflow-y-auto px-5 py-4 text-xs">
          <!-- 追加人工跟进记录表单 -->
          <div class="space-y-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-3">
            <textarea
              v-model="timelineNewDetail"
              rows="2"
              class="input w-full text-xs"
              placeholder="记录本次沟通进展、客户需求或下一步跟进计划…"
            ></textarea>
            <div class="flex flex-wrap items-center justify-between gap-2">
              <label class="flex cursor-pointer items-center gap-1.5 text-[11.5px] text-[var(--ink-secondary)]">
                <input v-model="timelineSyncNote" type="checkbox" />
                <span>同步更新为客户主备注</span>
              </label>
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="timelineSubmitting || !timelineNewDetail.trim()"
                @click="submitLeadTimelineNote"
              >
                {{ timelineSubmitting ? '写入中…' : '追加跟进记录' }}
              </button>
            </div>
          </div>

          <div v-if="timelineLoading" class="py-10 text-center text-[var(--muted)]">
            正在加载客户历史轨迹…
          </div>
          <div
            v-else-if="timelineEvents.length === 0"
            class="rounded-[9px] border border-dashed border-[var(--line)] py-8 text-center text-[var(--muted)]"
          >
            暂无历史跟进轨迹；后续的私信触达、追单、自动回复、Bot 交互、拉群入群与人工备注均会自动沉淀于此。
          </div>
          <div v-else class="space-y-2 border-l-2 border-[var(--line)] pl-3.5">
            <div
              v-for="ev in timelineEvents"
              :key="ev.id"
              class="relative rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5"
            >
              <span
                class="absolute -left-[21px] top-3 h-2.5 w-2.5 rounded-full border-2 border-[var(--surface)]"
                :class="timelineEventMeta(ev.event_type).dotClass"
              ></span>
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span
                    class="rounded px-1.5 py-0.5 text-[10px] font-semibold"
                    :class="timelineEventMeta(ev.event_type).badgeClass"
                  >
                    {{ timelineEventMeta(ev.event_type).label }}
                  </span>
                  <span class="font-semibold text-[var(--ink)]">{{ ev.title }}</span>
                </div>
                <span class="tabular-nums text-[10.5px] text-[var(--muted)]">{{ ev.created_at }}</span>
              </div>
              <p v-if="ev.detail" class="mt-1 whitespace-pre-wrap text-[11.5px] leading-relaxed text-[var(--ink-secondary)]">
                {{ ev.detail }}
              </p>
              <div v-if="ev.actor" class="mt-1 text-[10.5px] text-[var(--muted)]">
                执行方：{{ ev.actor }}
              </div>
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3 text-xs">
          <div class="flex flex-wrap items-center gap-2">
            <span class="text-[11px] text-[var(--muted)]">跟进阶段</span>
            <AppSelect
              :model-value="timelineLead.status"
              :options="CRM_STATUS_OPTIONS.map((o) => ({ value: o.value, label: o.label }))"
              size="xs"
              surface="card"
              fit
              :menu-min-width="110"
              @update:model-value="(val) => updateLeadStatus(timelineLead!, val as LeadCrmStatus)"
            />
            <button
              v-if="timelineLead.username"
              type="button"
              class="btn btn-xs"
              title="直接跳转聊天收件箱向该客户发起私聊"
              @click="
                () => {
                  const target = timelineLead!
                  timelineLead = null
                  openChatWithLead(target)
                }
              "
            >
              <MessageSquare class="h-3 w-3" />
              去私聊
            </button>
            <button
              v-if="timelineLead.username"
              type="button"
              class="btn btn-xs"
              title="一键将该客户 @用户名 转交给账号角色矩阵 · 拉群专员"
              @click="handoffSingleLeadToRoleInviter(timelineLead!)"
            >
              <UserPlus class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
              转交拉群
            </button>
          </div>
          <button type="button" class="btn btn-sm" @click="timelineLead = null">关闭</button>
        </div>
      </div>
    </div>

    <!-- 编辑单个线索标签与备注弹窗 -->
    <div
      v-if="editingNoteLead"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!savingNote && (editingNoteLead = null)"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">
          编辑线索跟进备注 · {{ editingNoteLead.name || editingNoteLead.user_id }}
        </h3>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">分组标签</label>
          <input v-model="editingTagDraft" class="input" placeholder="如：高意向 / VIP / 已报价" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">客户跟进备注</label>
          <textarea
            v-model="editingNoteDraft"
            rows="3"
            class="textarea text-xs"
            placeholder="记录客户需求、报价情况或下次跟进时间…"
          ></textarea>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" :disabled="savingNote" @click="editingNoteLead = null">取消</button>
          <button class="btn btn-primary" :disabled="savingNote" @click="saveNoteEditor">
            {{ savingNote ? '保存中…' : '保存' }}
          </button>
        </div>
      </div>
    </div>

    <!-- CRM 线索标签全局治理弹窗（改名 / 合并 / 移除 + 联动自动回复/定时追单） -->
    <div
      v-if="showLeadTagModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!manageLeadTagBusy && (showLeadTagModal = false)"
    >
      <div class="modal-panel w-full max-w-lg space-y-4 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">线索标签治理（改名 / 合并 / 清空）</h3>
            <p class="mt-1 text-xs text-[var(--muted)]">
              跨全库（不限当前页 500 条）一键重命名、合并重复线索标签或清空过期活动标签；改名时支持同步更新自动回复入池标签与定时追单筛选。
            </p>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" :disabled="manageLeadTagBusy" @click="showLeadTagModal = false">
            <X class="h-4 w-4" />
          </button>
        </div>

        <div
          v-if="knownPoolTags.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] px-4 py-6 text-center text-xs text-[var(--muted)]"
        >
          当前 CRM 线索池暂无已使用的分组标签。
        </div>

        <template v-else>
          <div class="max-h-56 divide-y divide-[var(--line-subtle)] overflow-y-auto rounded-[6px] border border-[var(--line-subtle)]">
            <div
              v-for="item in knownPoolTags"
              :key="item.tag"
              class="flex items-center justify-between gap-2 px-3 py-2 text-xs transition-colors"
              :class="
                manageLeadFromTag === item.tag ? 'bg-[var(--accent-soft)]' : 'hover:bg-[var(--surface-hover)]'
              "
            >
              <div class="flex min-w-0 flex-wrap items-center gap-1.5">
                <span class="truncate font-medium text-[var(--ink)]">#{{ item.tag }}</span>
                <span class="badge badge-gray shrink-0 tabular-nums">{{ item.count }} 条</span>
                <span
                  v-if="leadTagRefs(item.tag)?.rules.length"
                  class="rounded bg-indigo-500/12 px-1.5 py-0.5 text-[10px] font-semibold text-indigo-700 dark:text-indigo-300"
                  :title="`自动回复入池引用：${leadTagRefs(item.tag)!.rules.join('、')}`"
                >
                  自回 {{ leadTagRefs(item.tag)!.rules.length }}
                </span>
                <span
                  v-if="leadTagRefs(item.tag)?.schedules.length"
                  class="rounded bg-amber-500/12 px-1.5 py-0.5 text-[10px] font-semibold text-amber-800 dark:text-amber-300"
                  :title="`定时沉默追单筛选：${leadTagRefs(item.tag)!.schedules.join('、')}`"
                >
                  追单 {{ leadTagRefs(item.tag)!.schedules.length }}
                </span>
                <span
                  v-if="leadTagRefs(item.tag)?.roles.length"
                  class="rounded bg-emerald-500/12 px-1.5 py-0.5 text-[10px] font-semibold text-emerald-700 dark:text-emerald-300"
                  :title="`拉群角色筛选/打标：${leadTagRefs(item.tag)!.roles.join('、')}`"
                >
                  拉群角色 {{ leadTagRefs(item.tag)!.roles.length }}
                </span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="manageLeadTagBusy"
                  @click="selectLeadTagToRename(item.tag)"
                >
                  <Pencil class="h-3 w-3" />
                  改名 / 合并
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-rose-700 hover:bg-rose-500/10 dark:text-rose-300"
                  :disabled="manageLeadTagBusy"
                  title="从全库线索中清空此标签（保留线索记录本身）"
                  @click="submitDeleteLeadTag(item.tag, item.count)"
                >
                  <Trash2 class="h-3 w-3" />
                  清空
                </button>
              </div>
            </div>
          </div>

          <div
            v-if="manageLeadFromTag"
            class="space-y-3 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5"
          >
            <div class="flex items-center justify-between gap-2 text-xs">
              <span class="inline-flex items-center gap-1.5 font-semibold text-[var(--ink)]">
                <ArrowRightLeft class="h-3.5 w-3.5 text-[var(--accent)]" />
                重命名或合并线索标签：<code>#{{ manageLeadFromTag }}</code>
              </span>
              <button
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-[var(--ink)]"
                @click="manageLeadFromTag = ''; manageLeadToTag = ''"
              >
                取消选中
              </button>
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
                目标线索标签（输入已有标签名将自动归并）
              </label>
              <input
                v-model="manageLeadToTag"
                class="input"
                maxlength="40"
                placeholder="例如：高意向官网"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitRenameLeadTag() } }"
              />
            </div>
            <div v-if="otherMergeLeadTags.length > 0" class="space-y-1">
              <div class="text-[11px] text-[var(--muted)]">快速合并到已有线索标签：</div>
              <div class="flex flex-wrap gap-1.5">
                <button
                  v-for="item in otherMergeLeadTags.slice(0, 12)"
                  :key="`lmerge-${item.tag}`"
                  type="button"
                  class="cursor-pointer rounded-[4px] bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                  @click="manageLeadToTag = item.tag"
                >
                  → #{{ item.tag }}
                </button>
              </div>
            </div>
            <label class="flex cursor-pointer items-center gap-2 text-[11.5px] text-[var(--ink-secondary)]">
              <input v-model="manageLeadSyncRefs" type="checkbox" />
              <span>同步更新自动回复入池标签、定时沉默追单筛选及拉群角色标签引用</span>
            </label>
            <div class="flex justify-end gap-2">
              <button
                type="button"
                class="btn btn-sm"
                :disabled="manageLeadTagBusy"
                @click="manageLeadFromTag = ''; manageLeadToTag = ''"
              >
                重置
              </button>
              <button
                type="button"
                class="btn btn-primary btn-sm"
                :disabled="
                  manageLeadTagBusy ||
                  !manageLeadToTag.trim().replace(/^#+/, '').trim() ||
                  manageLeadToTag.trim().replace(/^#+/, '').trim() === manageLeadFromTag
                "
                @click="submitRenameLeadTag"
              >
                {{ manageLeadTagBusy ? '处理中…' : '确认改名 / 合并' }}
              </button>
            </div>
          </div>
        </template>

        <div class="flex justify-end">
          <button type="button" class="btn btn-sm" :disabled="manageLeadTagBusy" @click="showLeadTagModal = false">关闭</button>
        </div>
      </div>
    </div>

    <!-- CRM 线索库智能体检与一键治理弹窗 -->
    <div
      v-if="showHygieneModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!hygieneBusy && (showHygieneModal = false)"
    >
      <div class="modal-panel max-h-[88dvh] w-full max-w-xl space-y-4 overflow-y-auto p-6">
        <div class="flex items-start justify-between gap-3">
          <div>
            <h3 class="flex items-center gap-1.5 text-[15.5px] font-semibold text-[var(--ink)]">
              <ShieldCheck class="h-4.5 w-4.5 text-emerald-600 dark:text-emerald-400" />
              CRM 线索库智能体检与去重治理
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              自动检测同 @用户名重复建档、全局黑名单未对齐状态及高追沉默冷线索；先预览体检结果再确认执行，保留最高阶段与完整时间轴。
            </p>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" :disabled="hygieneBusy" @click="showHygieneModal = false">
            <X class="h-4 w-4" />
          </button>
        </div>

        <div class="grid grid-cols-2 gap-3 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-3 text-xs">
          <div>
            <label class="mb-1 block text-[11px] text-[var(--muted)]">冷线索判定：已追单 ≥ 次</label>
            <input v-model.number="hygieneMinFollowups" type="number" min="1" max="20" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
          </div>
          <div class="flex items-end gap-2">
            <div class="flex-1">
              <label class="mb-1 block text-[11px] text-[var(--muted)]">且沉默未回 ≥ 天</label>
              <input v-model.number="hygieneStaleDays" type="number" min="1" max="365" class="input !h-8 !bg-[var(--surface)] tabular-nums text-xs" />
            </div>
            <button type="button" class="btn btn-xs h-8 shrink-0" :disabled="hygieneBusy" @click="scanLeadPoolHygiene">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': hygieneBusy }" />
              重扫
            </button>
          </div>
        </div>

        <div v-if="hygieneBusy && !hygieneReport" class="py-8 text-center text-xs text-[var(--muted)]">
          正在全面扫描线索库…
        </div>
        <div v-else-if="hygieneReport" class="space-y-3 text-xs">
          <div class="grid grid-cols-3 gap-2">
            <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 p-2.5">
              <div class="text-[11px] text-[var(--muted)]">重复 @用户名</div>
              <div class="mt-1 text-base font-bold tabular-nums" :class="hygieneReport.duplicate_extra_rows > 0 ? 'text-amber-600 dark:text-amber-300' : 'text-emerald-600 dark:text-emerald-400'">
                {{ hygieneReport.duplicate_groups_count }} 组 / {{ hygieneReport.duplicate_extra_rows }} 冗余
              </div>
            </div>
            <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 p-2.5">
              <div class="text-[11px] text-[var(--muted)]">黑名单未对齐</div>
              <div class="mt-1 text-base font-bold tabular-nums" :class="hygieneReport.blacklisted_unsynced_count > 0 ? 'text-rose-600 dark:text-rose-400' : 'text-emerald-600 dark:text-emerald-400'">
                {{ hygieneReport.blacklisted_unsynced_count }} 条
              </div>
            </div>
            <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 p-2.5">
              <div class="text-[11px] text-[var(--muted)]">高追沉默冷线索</div>
              <div class="mt-1 text-base font-bold tabular-nums text-[var(--ink)]">
                {{ hygieneReport.exhausted_cold_count }} 条
              </div>
            </div>
          </div>

          <div
            v-if="hygieneReport.duplicate_samples.length > 0"
            class="max-h-36 space-y-1 overflow-y-auto rounded-[8px] border border-amber-500/25 bg-amber-500/6 p-2.5 text-[11px]"
          >
            <div class="font-medium text-amber-800 dark:text-amber-200">
              重复 @用户名抽样预览（保留主记录并迁移其余重复项备注与时间轴）：
            </div>
            <div
              v-for="s in hygieneReport.duplicate_samples"
              :key="s.username"
              class="flex items-center justify-between gap-2 text-[var(--ink-secondary)]"
            >
              <span class="mono font-medium text-[var(--ink)]">@{{ s.username }} ({{ s.count }}条)</span>
              <span class="tabular-nums text-[var(--muted)]">保留 ID {{ s.winner_id }} · 合并 {{ s.loser_ids.join(', ') }}</span>
            </div>
          </div>

          <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] p-3">
            <label class="flex cursor-pointer items-center justify-between gap-2">
              <span class="flex items-center gap-2 text-[var(--ink)]">
                <input v-model="hygieneMergeDups" type="checkbox" />
                <span>合并重复 @用户名线索（保留更高阶段与完整时间轴）</span>
              </span>
              <span class="badge badge-amber tabular-nums">{{ hygieneReport.duplicate_extra_rows }}</span>
            </label>
            <label class="flex cursor-pointer items-center justify-between gap-2">
              <span class="flex items-center gap-2 text-[var(--ink)]">
                <input v-model="hygieneSyncBl" type="checkbox" />
                <span>将全局私信黑名单用户对齐为「已忽略」</span>
              </span>
              <span class="badge badge-red tabular-nums">{{ hygieneReport.blacklisted_unsynced_count }}</span>
            </label>
            <label class="flex cursor-pointer items-center justify-between gap-2">
              <span class="flex items-center gap-2 text-[var(--ink)]">
                <input v-model="hygieneArchiveCold" type="checkbox" />
                <span>归档高追沉默冷线索为「已忽略」（净化漏斗转化率）</span>
              </span>
              <span class="badge badge-gray tabular-nums">{{ hygieneReport.exhausted_cold_count }}</span>
            </label>
          </div>
        </div>

        <div class="flex items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-3">
          <span v-if="hygieneReport" class="text-[11px] tabular-nums text-[var(--muted)]">
            已扫描 {{ hygieneReport.total_scanned }} 条线索
          </span>
          <div class="flex items-center gap-2">
            <button type="button" class="btn btn-sm" :disabled="hygieneBusy" @click="showHygieneModal = false">
              关闭
            </button>
            <button
              type="button"
              class="btn btn-primary btn-sm"
              :disabled="
                hygieneBusy ||
                !hygieneReport ||
                ((!hygieneMergeDups || hygieneReport.duplicate_extra_rows === 0) &&
                  (!hygieneSyncBl || hygieneReport.blacklisted_unsynced_count === 0) &&
                  (!hygieneArchiveCold || hygieneReport.exhausted_cold_count === 0))
              "
              @click="applyLeadPoolHygiene"
            >
              {{ hygieneBusy ? '治理中…' : '执行所选治理' }}
            </button>
          </div>
        </div>
      </div>
    </div>

    <TargetPickerModal
      :open="pickerOpen"
      title="选择用于线索采集的读取账号与群组（支持多选同号群组）"
      :single="false"
      :groups-only="true"
      :initial-targets="pickedGroups"
      @close="pickerOpen = false"
      @confirm="onPickGroups"
    />
  </div>
</template>
