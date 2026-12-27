<script setup lang="ts">
/**
 * 私聊关键词自动回复工作台视图。
 *
 * 上半部分左栏管理自动回复规则库（支持优先级排序、包含/正则/兜底欢迎语模式、排除词、Spintax 话术、
 * 配图复用、单用户冷却时间与命中推送告警），右栏启动多账号后台私聊自动回复监听任务；
 * 下半部分实时展示运行中与历史自动回复任务。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  AlertTriangle,
  Bell,
  BookOpen,
  Bot,
  ChevronDown,
  Copy,
  Download,
  FileUp,
  ImagePlus,
  MessageSquare,
  Pencil,
  Play,
  Plus,
  Power,
  RefreshCw,
  RotateCcw,
  Search,
  Sparkles,
  Square,
  Tag,
  Trash2,
  Upload,
  UserCheck,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  buildStandbyTagOptions,
  canResumeTask,
  countStandbyReserveAccounts,
  isAccountUnavailable,
  isTaskRunning,
  matchesAccountQuery,
  statusBadgeClass,
  type AutoReplyRule,
  type AutoReplyUnmatchedEntry,
  type BroadcastTarget,
  type ForumTopicInfo,
  type InboxAgentInfo,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import MessageTemplateBar from '../components/MessageTemplateBar.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import AutoReplyKbSection from '../components/autoreply/AutoReplyKbSection.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshAutoReplyRules, store, toast } from '../stores/app'

const initialArTab = store.autoReplyOpenTab || 'rules'
if (store.autoReplyOpenTab) store.autoReplyOpenTab = ''
const activeTab = ref<'rules' | 'kb'>(initialArTab)

watch(
  () => store.autoReplyOpenTab,
  (tab) => {
    if (!tab) return
    activeTab.value = tab
    store.autoReplyOpenTab = ''
  },
)

watch(activeTab, (tab) => {
  if (tab !== 'rules') {
    rulesMenuOpen.value = false
    showGroupPicker.value = false
  } else {
    api
      .listKb()
      .then((entries) => {
        if (isUnmounted) return
        enabledKbCount.value = entries.filter((k) => k.enabled).length
        const cats = new Set<string>()
        for (const k of entries) {
          const c = (k.category || '').trim()
          if (c) cats.add(c)
        }
        kbAvailableCategories.value = Array.from(cats).sort()
      })
      .catch(() => {})
  }
})

// 规则编辑器状态
const editingId = ref<string | null>(null)
const ruleEditorOpen = ref(false)
const ruleAdvancedOpen = ref(false)
const taskAdvancedOpen = ref(false)
const ruleName = ref('')
const rulePriority = ref(10)
const ruleMatchMode = ref<'contains' | 'regex' | 'any'>('contains')
const ruleKeywordsText = ref('')
const ruleExcludeText = ref('')
const ruleReplyText = ref('')
const ruleParseMode = ref<'plain' | 'markdown' | 'html'>('plain')
const ruleImagePath = ref<string | null>(null)
const ruleImagePreview = ref<string>('')
const ruleFilePath = ref<string | null>(null)
const ruleFileName = ref<string>('')
const ruleNoWebpage = ref(false)
const ruleCooldown = ref(60)
const ruleNotifyOnHit = ref(false)
const ruleAiEnabled = ref(false)
const ruleAiPrompt = ref('')
const ruleAutoLeadTag = ref('')
const ruleAutoLeadStatus = ref<'' | 'contacted' | 'replied' | 'converted'>('')
const ruleAutoAssignTo = ref('')
const ruleScene = ref<'all' | 'dm' | 'group'>('all')
const ruleAccountTags = ref<string[]>([])
const ruleKbCategories = ref<string[]>([])
const ruleEnabled = ref(true)
const inboxAgents = ref<InboxAgentInfo[]>([])
const kbAvailableCategories = ref<string[]>([])
const uploadingImg = ref(false)
const uploadingMedia = ref(false)
const savingRule = ref(false)

const knownAccountTags = computed(() => {
  if (store.role !== 'admin' && store.allowedTags.length > 0) {
    return [...store.allowedTags].sort()
  }
  const set = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      const clean = t.trim()
      if (clean) set.add(clean)
    }
  }
  return Array.from(set).sort()
})

function toggleRuleAccountTag(tag: string) {
  const idx = ruleAccountTags.value.findIndex((t) => t.toLowerCase() === tag.toLowerCase())
  if (idx >= 0) ruleAccountTags.value = ruleAccountTags.value.filter((_, i) => i !== idx)
  else ruleAccountTags.value = [...ruleAccountTags.value, tag]
}

function toggleRuleKbCategory(cat: string) {
  const idx = ruleKbCategories.value.findIndex((c) => c.toLowerCase() === cat.toLowerCase())
  if (idx >= 0) ruleKbCategories.value = ruleKbCategories.value.filter((_, i) => i !== idx)
  else ruleKbCategories.value = [...ruleKbCategories.value, cat]
}

/** 自动回复正文 UTF-16 实时计长：附带配图/文件时 Telegram 配文上限 1024，纯文本上限 4096。 */
const ruleHasAttachment = computed(() => Boolean(ruleImagePath.value || ruleFilePath.value))
const ruleReplyUtf16Limit = computed(() => (ruleHasAttachment.value ? 1024 : 4096))
const ruleReplyUtf16Len = computed(() => ruleReplyText.value.trim().length)
const ruleReplyCounterClass = computed(() => {
  if (ruleReplyUtf16Len.value > ruleReplyUtf16Limit.value) {
    return 'font-semibold text-rose-600 dark:text-rose-400'
  }
  if (ruleReplyUtf16Len.value > ruleReplyUtf16Limit.value * 0.88) {
    return 'font-medium text-amber-600 dark:text-amber-400'
  }
  return 'text-[var(--muted)]'
})

const agentAssignOptions = computed(() => {
  const opts = [
    { value: '', label: '不自动派单' },
    { value: '__round_robin__', label: '均衡轮询派单 (Round-Robin)' },
    ...inboxAgents.value.map((a) => ({
      value: a.username,
      label: `指定坐席 · @${a.username} (${a.role_label}${a.allowed_tags?.length ? ` · #${a.allowed_tags.join(' #')}` : ''})`,
    })),
  ]
  const cur = ruleAutoAssignTo.value.trim()
  if (cur && cur !== '__round_robin__' && !opts.some((o) => o.value === cur)) {
    opts.push({ value: cur, label: `历史指定坐席 · @${cur}（已停用/未加载）` })
  }
  return opts
})

// AI 企业知识库页签徽标计数（主体 CRUD 与模拟器已拆分至 AutoReplyKbSection 组件）
const enabledKbCount = ref(0)

// 规则列表排序、筛选、JSON 导入导出与命中统计清零
const ruleSortMode = ref<'priority' | 'hits'>('priority')
const ruleStatusFilter = ref<'all' | 'enabled' | 'disabled' | 'ai' | 'conflict' | 'zero_hits'>('all')

const zeroHitEnabledRules = computed(() =>
  store.autoReplyRules.filter((r) => r.enabled && (r.hit_count || 0) === 0),
)
const manageableZeroHitEnabledIds = computed(() =>
  zeroHitEnabledRules.value.filter((r) => canManageRule(r)).map((r) => r.id),
)
const ruleSearchQuery = ref('')
const rulesMenuOpen = ref(false)
const rulesMenuRef = ref<HTMLElement | null>(null)
const listenAccountSearch = ref('')

// 未命中私信盲区雷达状态
const unmatchedOpen = ref(false)
const unmatchedLoading = ref(false)
const unmatchedClearing = ref(false)
const unmatchedItems = ref<AutoReplyUnmatchedEntry[]>([])
const unmatchedTotalHits = ref(0)
const kbDraftNormKey = ref('')
const kbAnswerDraft = ref('')
const savingKbFromRadar = ref(false)
const draftingKbAiNormKey = ref('')

async function draftKbAnswerWithAi(item: AutoReplyUnmatchedEntry) {
  if (draftingKbAiNormKey.value) return
  const q = (item.sample_text || '').trim()
  if (!q) return
  draftingKbAiNormKey.value = item.norm_key
  try {
    const res = await api.testKb({
      query: q,
      with_ai: true,
      rule_prompt:
        '请根据现有企业知识库上下文，针对客户这个高频问题拟定一段专业、准确、通用的标准 FAQ 解答（1-3 句话，不带特定客户称呼，便于直接存入企业知识库复用）。',
    })
    if (isUnmounted) return
    if (res.ai_reply?.trim()) {
      kbDraftNormKey.value = item.norm_key
      kbAnswerDraft.value = res.ai_reply.trim()
      toast('AI 已结合现有知识库生成 FAQ 标准解答草稿，确认后点击入库即可', 'success')
    } else {
      toast('AI 未返回有效草稿，请先检查系统设置中的 AI 接口配置', 'error')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || 'AI 拟定 FAQ 解答失败', 'error')
  } finally {
    if (!isUnmounted) draftingKbAiNormKey.value = ''
  }
}

async function loadUnmatchedRadar(silent = false) {
  if (!silent) unmatchedLoading.value = true
  try {
    const res = await api.listAutoReplyUnmatched()
    if (isUnmounted) return
    unmatchedItems.value = Array.isArray(res.items) ? res.items : []
    unmatchedTotalHits.value = res.total_hits || 0
  } catch (e: any) {
    if (!silent && !isUnmounted) toast(e?.message || '加载未命中盲区记录失败', 'error')
  } finally {
    if (!silent && !isUnmounted) unmatchedLoading.value = false
  }
}

function openUnmatchedRadar() {
  unmatchedOpen.value = true
  void loadUnmatchedRadar(false)
}

function convertUnmatchedToRule(item: AutoReplyUnmatchedEntry) {
  resetRuleForm(true)
  activeTab.value = 'rules'
  ruleEditorOpen.value = true
  ruleScene.value = 'dm'
  ruleMatchMode.value = 'contains'
  const sample = (item.sample_text || '').trim()
  ruleName.value = `盲区补全：${sample.slice(0, 24)}`
  ruleKeywordsText.value = sample.slice(0, 80)
  unmatchedOpen.value = false
  toast('已将客户未命中问题带入规则编辑器，请填写回复话术并保存', 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

function startQuickKbFromUnmatched(item: AutoReplyUnmatchedEntry) {
  if (kbDraftNormKey.value === item.norm_key) {
    kbDraftNormKey.value = ''
    kbAnswerDraft.value = ''
    return
  }
  kbDraftNormKey.value = item.norm_key
  kbAnswerDraft.value = ''
}

async function saveQuickKbFromUnmatched(item: AutoReplyUnmatchedEntry) {
  if (savingKbFromRadar.value) return
  const answer = kbAnswerDraft.value.trim()
  if (!answer) return toast('请先输入该盲区问题的标准 FAQ 解答内容', 'error')
  savingKbFromRadar.value = true
  try {
    const sample = (item.sample_text || '').trim()
    await api.saveKb({
      title: sample.slice(0, 80) || '客户高频提问',
      category: '盲区补全',
      keywords: [sample.slice(0, 40)].filter(Boolean),
      content: answer,
      enabled: true,
      priority: 10,
    })
    await api.clearAutoReplyUnmatched(item.norm_key).catch(() => {})
    if (isUnmounted) return
    enabledKbCount.value += 1
    if (!kbAvailableCategories.value.includes('盲区补全')) {
      kbAvailableCategories.value = [...kbAvailableCategories.value, '盲区补全'].sort()
    }
    kbDraftNormKey.value = ''
    kbAnswerDraft.value = ''
    unmatchedItems.value = unmatchedItems.value.filter((x) => x.norm_key !== item.norm_key)
    toast('已存入 AI 企业知识库并从盲区列表归档', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '存入知识库失败', 'error')
  } finally {
    if (!isUnmounted) savingKbFromRadar.value = false
  }
}

async function dismissUnmatchedItem(normKey: string) {
  try {
    await api.clearAutoReplyUnmatched(normKey)
    if (isUnmounted) return
    unmatchedItems.value = unmatchedItems.value.filter((x) => x.norm_key !== normKey)
    unmatchedTotalHits.value = unmatchedItems.value.reduce((acc, x) => acc + (x.hit_count || 0), 0)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除未命中记录失败', 'error')
  }
}

async function clearAllUnmatched() {
  if (unmatchedClearing.value || unmatchedItems.value.length === 0) return
  unmatchedClearing.value = true
  try {
    const ok = await askConfirm({
      title: '清空全部未命中盲区提问',
      message: `确定清空当前 ${unmatchedItems.value.length} 类未命中客户提问记录？`,
      confirmText: '确认清空',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.clearAutoReplyUnmatched()
    if (isUnmounted) return
    unmatchedItems.value = []
    unmatchedTotalHits.value = 0
    toast('已清空未命中盲区记录', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空失败', 'error')
  } finally {
    if (!isUnmounted) unmatchedClearing.value = false
  }
}

useEscapeKey(
  () => rulesMenuOpen.value || unmatchedOpen.value,
  () => {
    if (unmatchedOpen.value) unmatchedOpen.value = false
    else rulesMenuOpen.value = false
  },
)

function onDocumentPointerDown(ev: MouseEvent) {
  if (!rulesMenuOpen.value) return
  const el = rulesMenuRef.value
  if (el && ev.target instanceof Node && !el.contains(ev.target)) {
    rulesMenuOpen.value = false
  }
}

let isUnmounted = false
let ruleFormGen = 0
let ruleTestSeq = 0

onBeforeUnmount(() => {
  isUnmounted = true
  ruleFormGen += 1
  ruleTestSeq += 1
  document.removeEventListener('mousedown', onDocumentPointerDown)
})
const filteredListenAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, listenAccountSearch.value)),
)
const resettingRuleStats = ref(false)
const importingRules = ref(false)
const batchTogglingRules = ref(false)
const batchDeletingRules = ref(false)
const checkedRuleIds = ref<string[]>([])
const togglingRuleId = ref('')
const deletingRuleId = ref('')
const taskActionBusyId = ref('')
const rulesImportInput = ref<HTMLInputElement | null>(null)
const isRuleMutationBusy = computed(
  () =>
    savingRule.value ||
    Boolean(togglingRuleId.value) ||
    Boolean(deletingRuleId.value) ||
    batchTogglingRules.value ||
    batchDeletingRules.value ||
    importingRules.value ||
    resettingRuleStats.value,
)

function consumeAutoReplyPresetSearch() {
  const q = store.autoReplyPresetSearch
  if (!q) return
  store.autoReplyPresetSearch = ''
  activeTab.value = 'rules'
  ruleSearchQuery.value = q
  ruleStatusFilter.value = 'all'
}

watch(
  () => store.autoReplyPresetSearch,
  (val) => {
    if (val) consumeAutoReplyPresetSearch()
  },
)
const totalRuleHits = computed(() =>
  store.autoReplyRules.reduce((sum, r) => sum + (r.hit_count || 0), 0),
)

function rulesOverlapScope(a: AutoReplyRule, b: AutoReplyRule): boolean {
  const sa = a.scene || 'all'
  const sb = b.scene || 'all'
  if (sa !== 'all' && sb !== 'all' && sa !== sb) return false
  const ta = (a.account_tags || []).map((t) => t.trim().replace(/^#+/, '').toLowerCase()).filter(Boolean)
  const tb = (b.account_tags || []).map((t) => t.trim().replace(/^#+/, '').toLowerCase()).filter(Boolean)
  if (ta.length === 0 || tb.length === 0) return true
  const setA = new Set(ta)
  return tb.some((t) => setA.has(t))
}

/**
 * 自动回复规则优先级遮蔽与重词冲突体检：
 * 1) `shadowedByCatchAll`：启用中的 `any`（兜底全匹配）规则优先级比某条关键词/正则规则更高或相同且排在前面（同场景/账号标签交集下会 100% 截胡）；
 * 2) `dupKeywordsById`：两条启用中的 `contains` 规则在重叠作用域内共享完全相同的归一化关键词。
 */
const ruleConflictDiagnostics = computed(() => {
  const enabledOrdered = [...store.autoReplyRules]
    .filter((r) => r.enabled)
    .sort((a, b) => a.priority - b.priority)
  const catchAlls = enabledOrdered.filter(
    (r) => r.match_mode === 'any' && (!r.exclude_keywords || r.exclude_keywords.length === 0),
  )
  const shadowedByCatchAll = new Map<string, string>()
  for (let i = 0; i < enabledOrdered.length; i++) {
    const r = enabledOrdered[i]
    for (const ca of catchAlls) {
      if (ca.id === r.id) continue
      const caIdx = enabledOrdered.findIndex((x) => x.id === ca.id)
      if (caIdx < i && ca.priority <= r.priority && rulesOverlapScope(ca, r)) {
        shadowedByCatchAll.set(r.id, ca.name)
        break
      }
    }
  }
  const dupKeywordsById = new Map<string, string[]>()
  const containsRules = enabledOrdered.filter((r) => r.match_mode === 'contains')
  for (let i = 0; i < containsRules.length; i++) {
    for (let j = i + 1; j < containsRules.length; j++) {
      const a = containsRules[i]
      const b = containsRules[j]
      if (!rulesOverlapScope(a, b)) continue
      const setA = new Map<string, string>()
      for (const kw of a.keywords || []) {
        const clean = kw.trim()
        if (clean) setA.set(clean.toLowerCase(), clean)
      }
      for (const kw of b.keywords || []) {
        const norm = kw.trim().toLowerCase()
        const disp = setA.get(norm)
        if (!disp) continue
        for (const id of [a.id, b.id]) {
          const arr = dupKeywordsById.get(id) || []
          if (!arr.includes(disp)) arr.push(disp)
          dupKeywordsById.set(id, arr)
        }
      }
    }
  }
  const conflictIds = new Set<string>([
    ...shadowedByCatchAll.keys(),
    ...dupKeywordsById.keys(),
  ])
  return {
    shadowedByCatchAll,
    dupKeywordsById,
    conflictIds,
    totalConflicts: conflictIds.size,
  }
})

const sortedAutoReplyRules = computed(() => {
  const q = ruleSearchQuery.value.trim().toLowerCase()
  const filtered = store.autoReplyRules.filter((r) => {
    if (ruleStatusFilter.value === 'enabled' && !r.enabled) return false
    if (ruleStatusFilter.value === 'disabled' && r.enabled) return false
    if (ruleStatusFilter.value === 'ai' && !r.ai_enabled) return false
    if (ruleStatusFilter.value === 'conflict' && !ruleConflictDiagnostics.value.conflictIds.has(r.id)) {
      return false
    }
    if (ruleStatusFilter.value === 'zero_hits' && (!r.enabled || (r.hit_count || 0) > 0)) {
      return false
    }
    if (!q) return true
    return (
      r.name.toLowerCase().includes(q) ||
      r.reply_text.toLowerCase().includes(q) ||
      (r.ai_prompt || '').toLowerCase().includes(q) ||
      r.keywords.some((k) => k.toLowerCase().includes(q)) ||
      (r.auto_lead_tag || '').toLowerCase().includes(q) ||
      (r.account_tags || []).some((t) => t.toLowerCase().includes(q)) ||
      (r.kb_categories || []).some((c) => c.toLowerCase().includes(q))
    )
  })
  if (ruleSortMode.value === 'hits') {
    return filtered.sort((a, b) => (b.hit_count || 0) - (a.hit_count || 0) || a.priority - b.priority)
  }
  return filtered.sort((a, b) => a.priority - b.priority)
})

const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)
const allowedTagSet = computed(
  () => new Set(store.allowedTags.map((t) => t.trim().replace(/^#+/, '').toLowerCase()).filter(Boolean)),
)
function canManageRule(r: AutoReplyRule): boolean {
  if (!isAccountScoped.value) return true
  const tags = (r.account_tags || []).map((t) => t.trim().replace(/^#+/, '').toLowerCase()).filter(Boolean)
  return tags.length > 0 && tags.every((t) => allowedTagSet.value.has(t))
}

const manageableVisibleRules = computed(() =>
  sortedAutoReplyRules.value.filter((r) => canManageRule(r)),
)
const enabledVisibleRules = computed(() => manageableVisibleRules.value.filter((r) => r.enabled))
const disabledVisibleRules = computed(() => manageableVisibleRules.value.filter((r) => !r.enabled))
const checkedRuleIdSet = computed(() => new Set(checkedRuleIds.value))
const visibleCheckedRules = computed(() =>
  manageableVisibleRules.value.filter((r) => checkedRuleIdSet.value.has(r.id)),
)
const allVisibleRulesChecked = computed(
  () =>
    manageableVisibleRules.value.length > 0 &&
    manageableVisibleRules.value.every((r) => checkedRuleIdSet.value.has(r.id)),
)
const hasRuleFilters = computed(
  () => Boolean(ruleSearchQuery.value.trim() || ruleStatusFilter.value !== 'all'),
)

function toggleCheckedRule(id: string) {
  if (checkedRuleIdSet.value.has(id)) {
    checkedRuleIds.value = checkedRuleIds.value.filter((x) => x !== id)
  } else {
    checkedRuleIds.value = [...checkedRuleIds.value, id]
  }
}

function toggleAllVisibleCheckedRules() {
  const visIds = manageableVisibleRules.value.map((r) => r.id)
  if (visIds.length === 0) return
  if (allVisibleRulesChecked.value) {
    const visSet = new Set(visIds)
    checkedRuleIds.value = checkedRuleIds.value.filter((id) => !visSet.has(id))
  } else {
    checkedRuleIds.value = Array.from(new Set([...checkedRuleIds.value, ...visIds]))
  }
}

async function pauseAllZeroHitRules() {
  if (isRuleMutationBusy.value) return
  const ids = manageableZeroHitEnabledIds.value
  if (ids.length === 0) return toast('当前没有可暂停的 0 命中启用规则', 'info')
  const ok = await askConfirm({
    title: `批量暂停 ${ids.length} 条 0 命中启用规则`,
    message: `这 ${ids.length} 条规则目前处于启用状态但累计命中为 0 次。暂停后可减少冗余匹配与优先级干扰，随时可重新启用。确认暂停？`,
    confirmText: `确认暂停 (${ids.length})`,
  })
  if (!ok || isUnmounted) return
  batchTogglingRules.value = true
  try {
    const res = await api.batchToggleAutoReplyRules(false, ids)
    if (isUnmounted) return
    await refreshAutoReplyRules()
    if (ruleStatusFilter.value === 'zero_hits') ruleStatusFilter.value = 'all'
    toast(`已暂停 ${res.updated} 条 0 命中闲置规则`, res.updated > 0 ? 'success' : 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量暂停 0 命中规则失败', 'error')
  } finally {
    if (!isUnmounted) batchTogglingRules.value = false
  }
}

async function batchToggleCheckedRules(enable: boolean) {
  if (isRuleMutationBusy.value) return
  const ids = visibleCheckedRules.value
    .filter((r) => r.enabled !== enable)
    .map((r) => r.id)
  if (ids.length === 0) {
    return toast(enable ? '所选规则均已处于启用状态' : '所选规则均已处于停用状态', 'info')
  }
  batchTogglingRules.value = true
  try {
    const res = await api.batchToggleAutoReplyRules(enable, ids)
    if (isUnmounted) return
    await refreshAutoReplyRules()
    if (!isUnmounted) {
      toast(
        `已${enable ? '启用' : '停用'} ${res.updated} 条所选自动回复规则`,
        res.updated > 0 ? 'success' : 'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量切换规则状态失败', 'error')
  } finally {
    if (!isUnmounted) batchTogglingRules.value = false
  }
}

async function batchDeleteCheckedRules() {
  if (isRuleMutationBusy.value) return
  const targets = visibleCheckedRules.value
  if (targets.length === 0) return
  const ids = targets.map((r) => r.id)
  batchDeletingRules.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${ids.length} 条自动回复规则`,
      message: `确定永久删除已勾选的 ${ids.length} 条自动回复规则及其命中统计？运行中的监听任务将自动热更新。`,
      confirmText: `确认删除 (${ids.length})`,
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchDeleteAutoReplyRules(ids)
    if (isUnmounted) return
    if (editingId.value && ids.includes(editingId.value)) resetRuleForm(true)
    const delSet = new Set(ids)
    checkedRuleIds.value = checkedRuleIds.value.filter((id) => !delSet.has(id))
    await refreshAutoReplyRules()
    if (!isUnmounted) {
      toast(`已批量删除 ${res.deleted} 条自动回复规则`, res.deleted > 0 ? 'success' : 'info')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除规则失败', 'error')
  } finally {
    if (!isUnmounted) batchDeletingRules.value = false
  }
}

function resetRuleFilters() {
  ruleSearchQuery.value = ''
  ruleStatusFilter.value = 'all'
}

async function batchToggleVisibleRules(enable: boolean) {
  if (isRuleMutationBusy.value) return
  const targets = enable ? disabledVisibleRules.value : enabledVisibleRules.value
  if (targets.length === 0) return
  const targetIds = targets.map((r) => r.id)
  const scopedFilter = hasRuleFilters.value || isAccountScoped.value
  batchTogglingRules.value = true
  try {
    const ok = await askConfirm({
      title: enable ? `批量启用 ${targetIds.length} 条自动回复规则` : `批量停用 ${targetIds.length} 条自动回复规则`,
      message: enable
        ? `确定立即启用当前${hasRuleFilters.value ? '筛选范围内的' : '全部已停用的'} ${targetIds.length} 条规则？运行中的自动回复任务将即时热加载生效。`
        : `确定立即停用当前${hasRuleFilters.value ? '筛选范围内的' : '全部启用中的'} ${targetIds.length} 条规则？（适用于活动切换、话术修改或维护止停，可随时一键恢复）`,
      confirmText: enable ? '确认全部启用' : '确认全部停用',
      danger: !enable,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchToggleAutoReplyRules(enable, scopedFilter ? targetIds : [])
    if (isUnmounted) return
    await refreshAutoReplyRules()
    if (!isUnmounted) {
      toast(
        `已${enable ? '启用' : '停用'} ${res.updated} 条自动回复规则`,
        res.updated > 0 ? 'success' : 'info',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量切换规则状态失败', 'error')
  } finally {
    if (!isUnmounted) batchTogglingRules.value = false
  }
}

function exportRulesJson() {
  if (store.autoReplyRules.length === 0) return toast('当前没有可导出的自动回复规则', 'info')
  const payload = store.autoReplyRules.map((r) => ({
    name: r.name,
    enabled: r.enabled,
    priority: r.priority,
    match_mode: r.match_mode,
    keywords: r.keywords,
    exclude_keywords: r.exclude_keywords,
    reply_text: r.reply_text,
    parse_mode: r.parse_mode || 'plain',
    no_webpage: r.no_webpage,
    notify_on_hit: r.notify_on_hit,
    cooldown_minutes: r.cooldown_minutes,
    ai_enabled: r.ai_enabled,
    ai_prompt: r.ai_prompt || '',
    auto_lead_tag: r.auto_lead_tag || '',
    auto_lead_status: r.auto_lead_status || '',
    auto_assign_to: r.auto_assign_to || '',
    scene: r.scene || 'all',
    account_tags: Array.isArray(r.account_tags) ? r.account_tags : [],
    kb_categories: Array.isArray(r.kb_categories) ? r.kb_categories : [],
  }))
  const blob = new Blob([JSON.stringify(payload, null, 2) + '\n'], {
    type: 'application/json;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-autoreply-rules-${Date.now()}.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${payload.length} 条自动回复规则 JSON（不含本地附件路径）`, 'success')
}

async function onImportRulesJson(e: Event) {
  const input = e.target as HTMLInputElement
  if (isRuleMutationBusy.value) {
    input.value = ''
    return
  }
  const file = input.files?.[0]
  if (!file) return
  if (file.size > 1024 * 1024) {
    toast('规则 JSON 文件请勿超过 1MB', 'error')
    input.value = ''
    return
  }
  importingRules.value = true
  try {
    const parsed = JSON.parse(await file.text())
    if (!Array.isArray(parsed)) {
      throw new Error('JSON 根节点必须是规则数组 [{ name, match_mode, keywords, reply_text, ... }]')
    }
    if (inboxAgents.value.length === 0) {
      try {
        const res = await api.listInboxAgents()
        if (!isUnmounted && Array.isArray(res?.agents)) {
          inboxAgents.value = res.agents
        }
      } catch {
        // 若坐席接口暂时不可达，则跳过客户端剥离，交由后端校验
      }
    }
    const items = parsed.slice(0, 50)
    const truncated = Math.max(0, parsed.length - 50)
    const validAgentLowers = new Set(
      inboxAgents.value.map((a) => a.username.trim().toLowerCase()).filter(Boolean),
    )
    const canValidateAgents = validAgentLowers.size > 0
    let imported = 0
    let skipped = 0
    let failed = 0
    let firstErr = ''
    let strippedForeignAssign = 0
    for (const row of items) {
      if (isUnmounted) break
      const name = String(row?.name ?? '').trim()
      const match_mode: 'contains' | 'regex' | 'any' =
        row?.match_mode === 'regex' || row?.match_mode === 'any' ? row.match_mode : 'contains'
      const keywords =
        match_mode === 'any'
          ? []
          : Array.isArray(row?.keywords)
            ? row.keywords.map((s: unknown) => String(s ?? '').trim()).filter(Boolean)
            : []
      const exclude_keywords = Array.isArray(row?.exclude_keywords)
        ? row.exclude_keywords.map((s: unknown) => String(s ?? '').trim()).filter(Boolean)
        : []
      const reply_text = String(row?.reply_text ?? '').trim()
      const ai_enabled = Boolean(row?.ai_enabled)
      if (!name || (!ai_enabled && !reply_text) || (match_mode !== 'any' && keywords.length === 0)) {
        skipped++
        continue
      }
      const parse_mode: 'plain' | 'markdown' | 'html' =
        row?.parse_mode === 'markdown' || row?.parse_mode === 'html' ? row.parse_mode : 'plain'
      let autoAssign = String(row?.auto_assign_to ?? '').trim()
      if (
        canValidateAgents &&
        autoAssign &&
        autoAssign !== '__round_robin__' &&
        !validAgentLowers.has(autoAssign.replace(/^@+/, '').toLowerCase())
      ) {
        autoAssign = ''
        strippedForeignAssign++
      }
      try {
        const hasPri = row?.priority !== undefined && row?.priority !== null && String(row.priority).trim() !== ''
        const rawPri = hasPri ? Number(row.priority) : 10
        const clampedPri = Number.isFinite(rawPri) ? Math.min(999, Math.max(1, Math.floor(rawPri))) : 10
        const hasCool =
          row?.cooldown_minutes !== undefined &&
          row?.cooldown_minutes !== null &&
          String(row.cooldown_minutes).trim() !== ''
        const rawCool = hasCool ? Number(row.cooldown_minutes) : 60
        const clampedCool = Number.isFinite(rawCool) ? Math.min(10080, Math.max(0, Math.floor(rawCool))) : 60
        await api.saveAutoReplyRule({
          name,
          enabled: row?.enabled !== false,
          priority: clampedPri,
          match_mode,
          keywords,
          exclude_keywords,
          reply_text,
          parse_mode,
          no_webpage: Boolean(row?.no_webpage),
          notify_on_hit: Boolean(row?.notify_on_hit),
          cooldown_minutes: clampedCool,
          ai_enabled,
          ai_prompt: String(row?.ai_prompt ?? '').trim(),
          auto_lead_tag: String(row?.auto_lead_tag ?? '').trim(),
          auto_lead_status: String(row?.auto_lead_status ?? '').trim(),
          auto_assign_to: autoAssign,
          scene:
            row?.scene === 'dm' || row?.scene === 'group' ? row.scene : 'all',
          account_tags: Array.isArray(row?.account_tags)
            ? row.account_tags.map((s: unknown) => String(s ?? '').trim()).filter(Boolean)
            : [],
          kb_categories: Array.isArray(row?.kb_categories)
            ? row.kb_categories.map((s: unknown) => String(s ?? '').trim()).filter(Boolean)
            : [],
        })
        imported++
      } catch (rowErr: any) {
        failed++
        if (!firstErr) firstErr = rowErr?.message || '服务端校验未通过'
      }
    }
    if (imported > 0) {
      await refreshAutoReplyRules()
    }
    if (!isUnmounted) {
      const notes: string[] = []
      if (skipped > 0) notes.push(`跳过无效 ${skipped} 条`)
      if (failed > 0) notes.push(`失败 ${failed} 条${firstErr ? `：${firstErr}` : ''}`)
      if (strippedForeignAssign > 0) notes.push(`已剥离 ${strippedForeignAssign} 条跨实例无效坐席指派`)
      if (truncated > 0) notes.push(`超出单次 50 条上限已截断 ${truncated} 条`)
      const suffix = notes.length > 0 ? `（${notes.join('；')}）` : ''
      toast(
        `已导入 ${imported} 条自动回复规则${suffix}`,
        imported > 0 ? 'success' : failed > 0 ? 'error' : 'info',
      )
    }
  } catch (err: any) {
    if (!isUnmounted) toast(err?.message || '导入自动回复规则 JSON 失败', 'error')
  } finally {
    if (!isUnmounted) importingRules.value = false
    input.value = ''
  }
}

async function resetRuleHitStats(rule?: AutoReplyRule) {
  if (isRuleMutationBusy.value) return
  if (!rule && isAccountScoped.value) return
  resettingRuleStats.value = true
  try {
    const ok = await askConfirm({
      title: rule ? `清零规则「${rule.name}」命中统计` : '清零全部规则命中统计',
      message: rule
        ? `确定将规则「${rule.name}」的历史命中次数清零？不会影响规则本身。`
        : '确定清零所有自动回复规则的累计命中统计，重新开始新周期效果对比？',
      confirmText: '确认清零',
    })
    if (!ok || isUnmounted) return
    await api.resetAutoReplyRuleStats(rule?.id)
    if (isUnmounted) return
    await refreshAutoReplyRules()
    if (!isUnmounted) {
      toast(rule ? `已清零规则「${rule.name}」命中统计` : '已清零全部规则命中统计', 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清零统计失败', 'error')
  } finally {
    if (!isUnmounted) resettingRuleStats.value = false
  }
}

// 规则在线命中试测器状态
const ruleTestText = ref('')
const ruleTestScene = ref<'dm' | 'group'>('dm')
const ruleTestAccountTag = ref('')
const ruleTesting = ref(false)
const ruleTestResult = ref<{
  matched: boolean
  scene: 'dm' | 'group'
  checked_rules: number
  skipped_any_in_group: boolean
  skipped_by_scope?: number
  rule: AutoReplyRule | null
  matched_keyword: string
  rendered_preview: string
  kb_titles: string[]
  crm_actions: string[]
} | null>(null)

async function runRuleTest() {
  if (!ruleTestText.value.trim() || ruleTesting.value) return
  const reqSeq = ++ruleTestSeq
  ruleTesting.value = true
  try {
    const res = await api.testAutoReplyRules({
      text: ruleTestText.value.trim(),
      scene: ruleTestScene.value,
      rule_ids: Array.from(selectedRuleIds.value),
      account_tags: ruleTestAccountTag.value ? [ruleTestAccountTag.value] : [],
    })
    if (!isUnmounted && reqSeq === ruleTestSeq) {
      ruleTestResult.value = res
    }
  } catch (e: any) {
    if (!isUnmounted && reqSeq === ruleTestSeq) {
      toast(e?.message || '规则命中试测失败', 'error')
    }
  } finally {
    if (reqSeq === ruleTestSeq) {
      ruleTesting.value = false
    }
  }
}

watch([ruleTestScene, ruleTestAccountTag, () => Array.from(selectedRuleIds.value).sort().join(',')], () => {
  ruleTestSeq += 1
  ruleTesting.value = false
  ruleTestResult.value = null
})

// 启动自动回复监听任务表单
const taskName = ref('')
const selectedAccountIds = ref<Set<string>>(new Set())

function consumePreselectedAutoReplyAccounts() {
  const handoff = store.preselectedAccounts
  if (!handoff || handoff.target !== 'auto_reply') return
  store.preselectedAccounts = null
  const valid = new Set(store.accounts.map((a) => a.id))
  const picked = handoff.ids.filter((id) => valid.has(id))
  if (picked.length > 0) {
    selectedAccountIds.value = new Set(picked)
    activeTab.value = 'rules'
    toast(`已从账号管理带入 ${picked.length} 个监听账号`, 'success')
  }
}
consumePreselectedAutoReplyAccounts()
watch(
  () => store.preselectedAccounts,
  () => consumePreselectedAutoReplyAccounts(),
)
const selectedRuleIds = ref<Set<string>>(new Set())
const pollInterval = ref(10)
const replyDelayMin = ref(2)
const replyDelayMax = ref<number | string>(6)
const skipBots = ref(true)
const autoSaveLead = ref(true)
const autoLeadTag = ref('主动咨询')
const dutyStart = ref('')
const dutyEnd = ref('')
const offHoursReplyText = ref('')
const offHoursCooldownMins = ref(60)
const simulateTyping = ref(true)
const standbyTag = ref('')
const groupTargets = ref<BroadcastTarget[]>([])
const showGroupPicker = ref(false)
const showArTopicEditor = ref(false)
const arTopicsCache = ref<Record<string, { is_forum: boolean; topics: ForumTopicInfo[] }>>({})
const loadingArTopicKey = ref('')
const startingTask = ref(false)

function arTopicKey(g: BroadcastTarget): string {
  return `${g.account_id}:${g.group_id}`
}

async function fetchArTopicsForGroup(g: BroadcastTarget) {
  const key = arTopicKey(g)
  if (loadingArTopicKey.value === key) return
  loadingArTopicKey.value = key
  try {
    const res = await api.listForumTopics(g.account_id, g.group_id, {
      access_hash: g.access_hash,
      limit: 100,
    })
    if (isUnmounted) return
    arTopicsCache.value = {
      ...arTopicsCache.value,
      [key]: { is_forum: res.is_forum, topics: res.topics || [] },
    }
    if (!res.is_forum) {
      toast(`「${g.group_title}」不是话题超级群（无需指定子话题）`, 'info')
    } else if (res.topics.length === 0) {
      toast(`「${g.group_title}」未读取到可用子话题`, 'info')
    } else {
      toast(`已读取「${g.group_title}」${res.topics.length} 个子话题`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '读取群子话题失败', 'error')
  } finally {
    if (!isUnmounted && loadingArTopicKey.value === key) loadingArTopicKey.value = ''
  }
}

function arTopicOptionsFor(g: BroadcastTarget) {
  const entry = arTopicsCache.value[arTopicKey(g)]
  if (!entry || !entry.is_forum) return []
  return [
    { value: '', label: '全部话题（整群）' },
    ...entry.topics.map((tp) => ({
      value: String(tp.id),
      label: `${tp.pinned ? '📌 ' : ''}${tp.closed ? '🔒 ' : ''}#${tp.id} ${tp.title}`,
    })),
  ]
}

function removeGroupTargetAt(idx: number) {
  groupTargets.value.splice(idx, 1)
}

function onConfirmGroupTargets(targets: BroadcastTarget[]) {
  groupTargets.value = targets
  // 自动同步勾选群聊所属账号，便于直观感知监听账号数
  const next = new Set(selectedAccountIds.value)
  for (const t of targets) {
    if (t.account_id) next.add(t.account_id)
  }
  selectedAccountIds.value = next
  showGroupPicker.value = false
}

const standbyTagOptions = computed(() =>
  buildStandbyTagOptions(store.accounts, store.role, store.allowedTags, '不启用热备接管'),
)
const autoReplyStandbyReserve = computed(() =>
  countStandbyReserveAccounts(store.accounts, standbyTag.value, [
    ...selectedAccountIds.value,
    ...groupTargets.value.map((g) => g.account_id),
  ]),
)

watch(standbyTagOptions, (opts) => {
  if (standbyTag.value && !opts.some((o) => o.value === standbyTag.value)) {
    standbyTag.value = ''
  }
})

const autoReplyTasks = computed(() => store.tasks.filter((t) => t.kind === 'auto_reply'))
const enabledRuleCount = computed(() => store.autoReplyRules.filter((r) => r.enabled).length)
const effectiveListenAccountCount = computed(() => {
  const ids = new Set(selectedAccountIds.value)
  for (const g of groupTargets.value) {
    if (g.account_id) ids.add(g.account_id)
  }
  return ids.size
})

// 自动剔除已删除账号或规则的陈旧勾选项
watch(
  () => store.accounts,
  (list) => {
    const valid = new Set(list.map((a) => a.id))
    if (selectedAccountIds.value.size > 0) {
      const next = new Set(Array.from(selectedAccountIds.value).filter((id) => valid.has(id)))
      if (next.size !== selectedAccountIds.value.size) selectedAccountIds.value = next
    }
    if (groupTargets.value.length > 0) {
      const nextGroups = groupTargets.value.filter((g) => valid.has(g.account_id))
      if (nextGroups.length !== groupTargets.value.length) groupTargets.value = nextGroups
    }
  },
)

watch(
  () => store.autoReplyRules,
  (list) => {
    ruleTestSeq += 1
    ruleTesting.value = false
    ruleTestResult.value = null
    const valid = new Set(list.map((r) => r.id))
    if (selectedRuleIds.value.size > 0) {
      const next = new Set(Array.from(selectedRuleIds.value).filter((id) => valid.has(id)))
      if (next.size !== selectedRuleIds.value.size) selectedRuleIds.value = next
    }
    if (checkedRuleIds.value.length > 0) {
      const nextChecked = checkedRuleIds.value.filter((id) => valid.has(id))
      if (nextChecked.length !== checkedRuleIds.value.length) checkedRuleIds.value = nextChecked
    }
    // 列表启停或外部删除变更后同步正在编辑规则的状态，防止保存表单时误覆盖刚切换的启停态或提交已删除的旧 ID
    if (editingId.value) {
      const latest = list.find((r) => r.id === editingId.value)
      if (latest) {
        ruleEnabled.value = latest.enabled
      } else if (!savingRule.value) {
        editingId.value = null
        toast('正在编辑的规则已被移除，当前表单已自动转为新建模式', 'info')
      }
    }
  },
)

function consumeAutoReplyUnmatchedTrigger() {
  if (!store.autoReplyOpenUnmatched) return
  store.autoReplyOpenUnmatched = false
  openUnmatchedRadar()
}

watch(
  () => store.autoReplyOpenUnmatched,
  (val) => {
    if (val) consumeAutoReplyUnmatchedTrigger()
  },
)

onMounted(() => {
  document.addEventListener('mousedown', onDocumentPointerDown)
  consumeAutoReplyPresetSearch()
  refreshAutoReplyRules()
  if (store.autoReplyOpenUnmatched) {
    consumeAutoReplyUnmatchedTrigger()
  } else {
    void loadUnmatchedRadar(true)
  }
  api
    .listKb()
    .then((entries) => {
      if (isUnmounted) return
      enabledKbCount.value = entries.filter((k) => k.enabled).length
      const cats = new Set<string>()
      for (const k of entries) {
        const c = (k.category || '').trim()
        if (c) cats.add(c)
      }
      kbAvailableCategories.value = Array.from(cats).sort()
    })
    .catch(() => {})
  api
    .listInboxAgents()
    .then((res) => {
      if (isUnmounted) return
      inboxAgents.value = Array.isArray(res?.agents) ? res.agents : []
      const rawAssign = ruleAutoAssignTo.value.trim()
      if (rawAssign && rawAssign !== '__round_robin__') {
        const matched = inboxAgents.value.find(
          (a) => a.username.trim().toLowerCase() === rawAssign.toLowerCase(),
        )
        if (matched) ruleAutoAssignTo.value = matched.username
      }
    })
    .catch(() => {})
})

function resetRuleForm(force = false) {
  if (!force && (savingRule.value || uploadingImg.value || uploadingMedia.value)) return
  ruleFormGen += 1
  editingId.value = null
  ruleName.value = ''
  rulePriority.value = 10
  ruleMatchMode.value = 'contains'
  ruleKeywordsText.value = ''
  ruleExcludeText.value = ''
  ruleReplyText.value = ''
  ruleParseMode.value = 'plain'
  ruleImagePath.value = null
  ruleImagePreview.value = ''
  ruleFilePath.value = null
  ruleFileName.value = ''
  ruleNoWebpage.value = false
  ruleCooldown.value = 60
  ruleNotifyOnHit.value = false
  ruleAiEnabled.value = false
  ruleAiPrompt.value = ''
  ruleAutoLeadTag.value = ''
  ruleAutoLeadStatus.value = ''
  ruleAutoAssignTo.value = ''
  ruleScene.value = 'all'
  ruleAccountTags.value = isAccountScoped.value ? [...store.allowedTags] : []
  ruleKbCategories.value = []
  ruleEnabled.value = true
  ruleEditorOpen.value = false
  ruleAdvancedOpen.value = false
}

function loadRuleForEdit(r: AutoReplyRule) {
  if (isRuleMutationBusy.value || uploadingImg.value || uploadingMedia.value) return
  ruleFormGen += 1
  ruleEditorOpen.value = true
  ruleAdvancedOpen.value = Boolean(
    r.scene !== 'all' ||
      (r.account_tags && r.account_tags.length > 0) ||
      r.auto_lead_tag ||
      r.auto_lead_status ||
      r.auto_assign_to,
  )
  editingId.value = r.id
  ruleName.value = r.name
  rulePriority.value = r.priority
  ruleMatchMode.value = r.match_mode
  ruleKeywordsText.value = (r.keywords || []).join('\n')
  ruleExcludeText.value = (r.exclude_keywords || []).join('\n')
  ruleReplyText.value = r.reply_text
  ruleParseMode.value =
    r.parse_mode === 'markdown' || r.parse_mode === 'html' ? r.parse_mode : 'plain'
  ruleImagePath.value = r.image_path || null
  ruleImagePreview.value = ''
  ruleFilePath.value = r.file_path || null
  ruleFileName.value = r.file_path ? r.file_path.split('/').pop() || '已附文件' : ''
  ruleNoWebpage.value = !!r.no_webpage
  ruleCooldown.value = r.cooldown_minutes
  ruleNotifyOnHit.value = r.notify_on_hit
  ruleAiEnabled.value = !!r.ai_enabled
  ruleAiPrompt.value = r.ai_prompt || ''
  ruleAutoLeadTag.value = r.auto_lead_tag || ''
  ruleAutoLeadStatus.value =
    r.auto_lead_status === 'contacted' ||
    r.auto_lead_status === 'replied' ||
    r.auto_lead_status === 'converted'
      ? r.auto_lead_status
      : ''
  const rawAssign = (r.auto_assign_to || '').trim()
  if (!rawAssign || rawAssign === '__round_robin__') {
    ruleAutoAssignTo.value = rawAssign
  } else {
    const matchedAgent = inboxAgents.value.find(
      (a) => a.username.trim().toLowerCase() === rawAssign.toLowerCase(),
    )
    ruleAutoAssignTo.value = matchedAgent ? matchedAgent.username : rawAssign
  }
  ruleScene.value = r.scene === 'dm' || r.scene === 'group' ? r.scene : 'all'
  ruleAccountTags.value = Array.isArray(r.account_tags) ? [...r.account_tags] : []
  ruleKbCategories.value = Array.isArray(r.kb_categories) ? [...r.kb_categories] : []
  ruleEnabled.value = r.enabled
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

/** 一键复刻既有自动回复规则的全部配置到新建表单（方便多语种/多产品线快速复制微调）。 */
function cloneRule(r: AutoReplyRule) {
  if (isRuleMutationBusy.value || uploadingImg.value || uploadingMedia.value) return
  loadRuleForEdit(r)
  editingId.value = null
  ruleEnabled.value = true
  ruleName.value = `${r.name} (副本)`.slice(0, 80)
  if (isAccountScoped.value) {
    const scopedTags = (r.account_tags || []).filter((t) =>
      allowedTagSet.value.has(t.trim().replace(/^#+/, '').toLowerCase()),
    )
    ruleAccountTags.value = scopedTags.length > 0 ? scopedTags : [...store.allowedTags]
  }
  toast(`已载入规则「${r.name}」的完整副本，微调后点击保存即可新建`, 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

async function onUploadRuleMedia(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  if (!f || uploadingMedia.value || uploadingImg.value || savingRule.value) {
    input.value = ''
    return
  }
  if (f.size > 25 * 1024 * 1024) {
    toast('视频或文档附件大小不能超过 25MB', 'error')
    input.value = ''
    return
  }
  const gen = ruleFormGen
  uploadingMedia.value = true
  try {
    const fd = new FormData()
    fd.append('file', f, f.name)
    const res = await api.uploadBroadcastMedia(fd)
    if (isUnmounted || gen !== ruleFormGen) return
    const replacedImg = Boolean(ruleImagePath.value)
    ruleImagePath.value = null
    ruleImagePreview.value = ''
    ruleFilePath.value = res.path
    ruleFileName.value = res.filename || f.name
    toast(
      replacedImg
        ? `规则附件「${ruleFileName.value}」上传成功（已自动替换原配图，单条规则仅支持配图或视频/PDF 二选一）`
        : `规则附件「${ruleFileName.value}」上传成功`,
      'success',
    )
  } catch (err: any) {
    if (!isUnmounted && gen === ruleFormGen) {
      toast(err?.message || '附件上传失败', 'error')
    }
  } finally {
    uploadingMedia.value = false
    input.value = ''
  }
}

async function onUploadRuleImage(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  if (!f || uploadingImg.value || uploadingMedia.value || savingRule.value) {
    input.value = ''
    return
  }
  if (f.size > 20 * 1024 * 1024) {
    toast('配图大小不能超过 20MB', 'error')
    input.value = ''
    return
  }
  const gen = ruleFormGen
  uploadingImg.value = true
  try {
    const fd = new FormData()
    fd.append('file', f, f.name)
    const res = await api.uploadBroadcastImage(fd)
    if (isUnmounted || gen !== ruleFormGen) return
    const replacedFile = Boolean(ruleFilePath.value)
    ruleFilePath.value = null
    ruleFileName.value = ''
    ruleImagePath.value = res.path
    ruleImagePreview.value = res.preview_data_url
    toast(
      replacedFile
        ? '规则配图上传成功（已自动替换原视频/PDF 附件，单条规则仅支持二选一）'
        : '规则配图上传成功',
      'success',
    )
  } catch (err: any) {
    if (!isUnmounted && gen === ruleFormGen) {
      toast(err?.message || '图片上传失败', 'error')
    }
  } finally {
    uploadingImg.value = false
    input.value = ''
  }
}

async function submitRule() {
  if (isRuleMutationBusy.value || uploadingImg.value || uploadingMedia.value) return
  if (!ruleName.value.trim()) return toast('请填写规则名称', 'error')
  const keywords =
    ruleMatchMode.value === 'any'
      ? []
      : ruleKeywordsText.value
          .split('\n')
          .map((s) => s.trim())
          .filter(Boolean)
  const exclude_keywords = ruleExcludeText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  if (ruleMatchMode.value !== 'any' && keywords.length === 0) {
    return toast('非兜底模式请至少填写一个触发关键词', 'error')
  }
  if (
    !ruleAiEnabled.value &&
    !ruleReplyText.value.trim() &&
    !ruleImagePath.value &&
    !ruleFilePath.value
  ) {
    return toast('请填写回复文案、上传配图或附件（或开启 AI 智能回复）', 'error')
  }
  if (ruleReplyText.value.trim().length > ruleReplyUtf16Limit.value) {
    return toast(
      `回复文案长度 (${ruleReplyText.value.trim().length}) 超过 Telegram 上限（${ruleReplyUtf16Limit.value} UTF-16），请精简后再保存`,
      'error',
    )
  }
  const rawPriority = rulePriority.value as number | string
  const parsedPriority =
    rawPriority === '' || rawPriority === null || rawPriority === undefined
      ? 10
      : Number(rawPriority)
  const effectivePriority =
    Number.isFinite(parsedPriority)
      ? Math.min(999, Math.max(1, Math.floor(parsedPriority)))
      : 10
  const rawCooldown = ruleCooldown.value as number | string
  const parsedCooldown =
    rawCooldown === '' || rawCooldown === null || rawCooldown === undefined
      ? 60
      : Number(rawCooldown)
  if (!Number.isFinite(parsedCooldown) || parsedCooldown < 0 || parsedCooldown > 10080) {
    return toast('冷却时间需在 0–10080 分钟之间', 'error')
  }
  if (ruleScene.value === 'group' && ruleMatchMode.value === 'any') {
    return toast('「仅群答疑」场景不支持任意兜底欢迎语模式，请改用包含或正则关键词模式', 'error')
  }
  const cleanLeadTag = ruleAutoLeadTag.value.trim().replace(/^#+/, '').trim()
  if (ruleAutoLeadTag.value.trim() && !cleanLeadTag) {
    return toast('自动线索标签不能仅包含 # 符号', 'error')
  }
  const effectiveCooldown = Math.floor(parsedCooldown)
  const wasEditing = Boolean(editingId.value)
  savingRule.value = true
  try {
    await api.saveAutoReplyRule({
      id: editingId.value || undefined,
      name: ruleName.value.trim(),
      enabled: ruleEnabled.value,
      priority: effectivePriority,
      match_mode: ruleMatchMode.value,
      keywords,
      exclude_keywords,
      reply_text: ruleReplyText.value.trim(),
      parse_mode: ruleParseMode.value,
      image_path: ruleImagePath.value,
      file_path: ruleFilePath.value,
      no_webpage: ruleNoWebpage.value,
      notify_on_hit: ruleNotifyOnHit.value,
      cooldown_minutes: effectiveCooldown,
      ai_enabled: ruleAiEnabled.value,
      ai_prompt: ruleAiPrompt.value.trim(),
      auto_lead_tag: cleanLeadTag,
      auto_lead_status: ruleAutoLeadStatus.value,
      auto_assign_to: ruleAutoAssignTo.value,
      scene: ruleScene.value,
      account_tags: ruleAccountTags.value,
      kb_categories: ruleKbCategories.value,
    })
    if (isUnmounted) return
    toast(wasEditing ? '自动回复规则已更新（运行中任务自动热加载）' : '自动回复规则已创建', 'success')
    resetRuleForm(true)
    await refreshAutoReplyRules()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存规则失败', 'error')
  } finally {
    if (!isUnmounted) savingRule.value = false
  }
}

async function toggleRule(r: AutoReplyRule) {
  if (isRuleMutationBusy.value) return
  togglingRuleId.value = r.id
  try {
    await api.toggleAutoReplyRule(r.id, !r.enabled)
    if (isUnmounted) return
    await refreshAutoReplyRules()
    if (!isUnmounted) toast(`规则「${r.name}」已${!r.enabled ? '启用' : '停用'}`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换失败', 'error')
  } finally {
    if (!isUnmounted) togglingRuleId.value = ''
  }
}

async function removeRule(r: AutoReplyRule) {
  if (isRuleMutationBusy.value) return
  deletingRuleId.value = r.id
  try {
    const ok = await askConfirm({
      title: `删除规则「${r.name}」`,
      message: '删除后运行中的自动回复任务将不再匹配此规则。确认删除？',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteAutoReplyRule(r.id)
    if (isUnmounted) return
    if (editingId.value === r.id) resetRuleForm(true)
    checkedRuleIds.value = checkedRuleIds.value.filter((id) => id !== r.id)
    if (selectedRuleIds.value.has(r.id)) {
      const next = new Set(selectedRuleIds.value)
      next.delete(r.id)
      selectedRuleIds.value = next
    }
    await refreshAutoReplyRules()
    if (!isUnmounted) toast('规则已删除', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除失败', 'error')
  } finally {
    if (!isUnmounted) deletingRuleId.value = ''
  }
}

function toggleAccount(id: string) {
  const next = new Set(selectedAccountIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedAccountIds.value = next
}

function toggleRuleScope(id: string) {
  const next = new Set(selectedRuleIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedRuleIds.value = next
}

async function startWatcherTask() {
  if (startingTask.value) return
  const idSet = new Set(selectedAccountIds.value)
  for (const g of groupTargets.value) {
    if (g.account_id) idSet.add(g.account_id)
  }
  const ids = Array.from(idSet)
  if (ids.length === 0) return toast('请至少选择一个监听账号或附加答疑群组', 'error')
  if (enabledRuleCount.value === 0) return toast('请先创建并启用至少一条自动回复规则', 'error')
  if (Boolean(dutyStart.value.trim()) !== Boolean(dutyEnd.value.trim())) {
    return toast('请同时填写值守时段的开始与结束时间，或两者都留空表示 7×24 全天值守', 'error')
  }
  const pollSecs = Math.floor(Number(pollInterval.value) || 0)
  if (!Number.isFinite(pollSecs) || pollSecs < 5 || pollSecs > 300) {
    return toast('轮询周期需在 5–300 秒之间', 'error')
  }
  const rawMinDelay = replyDelayMin.value as number | string
  const parsedMinDelay =
    rawMinDelay === '' || rawMinDelay === null || rawMinDelay === undefined
      ? 0
      : Number(rawMinDelay)
  if (!Number.isFinite(parsedMinDelay) || parsedMinDelay < 0 || parsedMinDelay > 60) {
    return toast('回复延迟下限需在 0–60 秒之间', 'error')
  }
  const minDelay = Math.floor(parsedMinDelay)
  const rawMaxDelayStr = String(replyDelayMax.value ?? '').trim()
  let maxDelay: number | null = null
  if (rawMaxDelayStr !== '') {
    const parsedMax = Number(rawMaxDelayStr)
    if (!Number.isFinite(parsedMax) || parsedMax < 0 || parsedMax > 120) {
      return toast('回复延迟上限需在 0–120 秒之间（或留空）', 'error')
    }
    const flooredMax = Math.floor(parsedMax)
    if (flooredMax < minDelay) {
      return toast('回复延迟上限不能小于延迟下限', 'error')
    }
    maxDelay = flooredMax > 0 ? flooredMax : null
  }
  const scopedRuleIds = Array.from(selectedRuleIds.value).filter((rid) =>
    store.autoReplyRules.some((r) => r.id === rid),
  )
  if (scopedRuleIds.length > 0) {
    const anyEnabled = store.autoReplyRules.some(
      (r) => scopedRuleIds.includes(r.id) && r.enabled,
    )
    if (!anyEnabled) {
      return toast('当前指定的规则均处于停用状态，请至少启用其中一条或清空指定范围', 'error')
    }
  }
  const cleanTaskLeadTag = autoLeadTag.value.trim().replace(/^#+/, '').trim()
  if (autoSaveLead.value && autoLeadTag.value.trim() && !cleanTaskLeadTag) {
    return toast('自动入库线索标签不能仅包含 # 符号', 'error')
  }
  startingTask.value = true
  try {
    const task = await api.startAutoReplyTask({
      name: taskName.value.trim() || undefined,
      account_ids: ids,
      rule_ids: scopedRuleIds,
      poll_interval_secs: pollSecs,
      reply_delay_secs: minDelay,
      reply_delay_max: maxDelay,
      skip_bots: skipBots.value,
      auto_save_lead: autoSaveLead.value,
      lead_tag: cleanTaskLeadTag,
      active_start: dutyStart.value.trim() || null,
      active_end: dutyEnd.value.trim() || null,
      off_hours_reply_text:
        dutyStart.value.trim() && dutyEnd.value.trim() ? offHoursReplyText.value.trim() : '',
      off_hours_cooldown_mins: Math.min(
        1440,
        Math.max(0, Math.floor(Number(offHoursCooldownMins.value) || 0)),
      ),
      simulate_typing: simulateTyping.value,
      standby_tag: standbyTag.value,
      group_targets: groupTargets.value.map((g) => ({
        ...g,
        topic_id: g.topic_id && Number(g.topic_id) > 0 ? Math.floor(Number(g.topic_id)) : null,
      })),
    })
    if (isUnmounted) return
    toast(
      groupTargets.value.length > 0
        ? `已启动私聊 + ${groupTargets.value.length} 群自动答疑监听（${ids.length} 个账号）`
        : `已启动私聊自动回复监听（${ids.length} 个账号）`,
      'success',
    )
    taskName.value = ''
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动失败', 'error')
  } finally {
    if (!isUnmounted) startingTask.value = false
  }
}

async function stopAutoReplyTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    await api.stopTask(id)
    if (!isUnmounted) toast('已发送停止指令', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function resumeAutoReplyTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    await api.resumeTask(id)
    if (!isUnmounted) toast('已恢复自动回复监听任务', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

async function deleteAutoReplyTask(id: string) {
  if (taskActionBusyId.value) return
  taskActionBusyId.value = id
  try {
    const ok = await askConfirm({
      title: '删除自动回复任务记录',
      message: '确定删除此自动回复任务记录？不影响已保存的自动回复规则。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
    if (!isUnmounted) toast('任务记录已删除', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusyId.value = ''
  }
}

function matchModeLabel(m: string): string {
  if (m === 'regex') return '正则匹配'
  if (m === 'any') return '任意兜底欢迎语'
  return '关键词包含'
}

function crmStatusLabel(st?: string): string {
  if (st === 'converted') return '已成交'
  if (st === 'replied') return '已回复'
  if (st === 'contacted') return '已触达'
  return ''
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- 顶部分段切换：自动回复规则与监听 vs AI 企业知识库 (FAQ) -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-5 py-3.5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">7×24 智能自动回复与 AI 企业知识库</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          支持关键词 / 正则 / AI 拟人自动应答与视频/PDF 附件回复；右侧「AI 企业知识库」实时共享注入 7×24 自动回复与收件箱 AI 草稿。
        </p>
      </div>
      <div class="flex flex-wrap items-center gap-2">
        <button
          type="button"
          class="btn btn-sm"
          title="查看私聊监听中未命中任何规则的高频客户真问题，支持一键转建规则或存入 AI 知识库"
          @click="openUnmatchedRadar"
        >
          <AlertTriangle
            class="h-3.5 w-3.5"
            :class="unmatchedItems.length > 0 ? 'text-amber-500' : 'text-[var(--muted)]'"
          />
          未命中盲区雷达
          <span
            v-if="unmatchedItems.length > 0"
            class="badge badge-amber ml-0.5 tabular-nums"
          >
            {{ unmatchedItems.length }}
          </span>
        </button>
        <div class="segmented">
          <button
            type="button"
            class="segmented-btn"
            :class="{ 'segmented-btn-active': activeTab === 'rules' }"
            @click="activeTab = 'rules'"
          >
            <Bot class="mr-1 inline h-3.5 w-3.5" />
            自动回复规则
            <span class="badge badge-blue ml-1.5 tabular-nums">{{ enabledRuleCount }}</span>
          </button>
          <button
            type="button"
            class="segmented-btn"
            :class="{ 'segmented-btn-active': activeTab === 'kb' }"
            @click="activeTab = 'kb'"
          >
            <BookOpen class="mr-1 inline h-3.5 w-3.5" />
            AI 企业知识库 (FAQ)
            <span class="badge badge-green ml-1.5 tabular-nums">{{ enabledKbCount }}</span>
          </button>
        </div>
      </div>
    </div>

    <template v-if="activeTab === 'rules'">
    <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
      <!-- 左 7 列：自动回复规则编辑与列表 -->
      <div class="space-y-3.5 xl:col-span-7">
        <!-- 规则编辑表单（有存量规则时默认折叠，聚焦规则列表；点「+ 新建规则」或「编辑」即展开） -->
        <div class="card space-y-3.5 p-5">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-2">
              <Bot class="h-4.5 w-4.5 text-[var(--accent)]" />
              <div>
                <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
                  {{ editingId ? '编辑自动回复规则' : '自动回复规则编辑器' }}
                </h3>
                <p
                  v-if="!ruleEditorOpen && !editingId && store.autoReplyRules.length > 0"
                  class="text-[11.5px] text-[var(--muted)]"
                >
                  点击右侧按钮新建关键词、正则或 AI 兜底规则，或在下方列表点击任意规则进行修改
                </p>
              </div>
            </div>
            <div class="flex items-center gap-1.5">
              <button
                v-if="editingId"
                type="button"
                class="btn btn-xs"
                :disabled="savingRule || uploadingImg || uploadingMedia"
                @click="resetRuleForm()"
              >
                取消编辑
              </button>
              <button
                v-else-if="store.autoReplyRules.length > 0"
                type="button"
                class="btn btn-xs"
                :class="ruleEditorOpen ? '' : 'btn-primary'"
                @click="ruleEditorOpen = !ruleEditorOpen"
              >
                <Plus v-if="!ruleEditorOpen" class="h-3 w-3" />
                {{ ruleEditorOpen ? '收起表单' : '新建规则' }}
              </button>
            </div>
          </div>

          <template v-if="ruleEditorOpen || editingId || store.autoReplyRules.length === 0">
          <div class="grid grid-cols-1 gap-3 sm:grid-cols-12">
            <div class="sm:col-span-5">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">规则名称</label>
              <input v-model="ruleName" maxlength="80" class="input" placeholder="例如：报价咨询自动回复" />
            </div>
            <div class="sm:col-span-4">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">匹配方式</label>
              <AppSelect
                v-model="ruleMatchMode"
                :options="[
                  { value: 'contains', label: '关键词包含（不区分大小写）' },
                  { value: 'regex', label: '正则表达式（Regex）' },
                  { value: 'any', label: '任意私聊兜底欢迎语' },
                ]"
              />
            </div>
            <div class="sm:col-span-3">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">优先级（小优先）</label>
              <input v-model.number="rulePriority" type="number" min="1" max="999" class="input tabular-nums" />
            </div>
          </div>

          <!-- 可折叠高级策略（场景隔离 / 账号标签范围 / CRM 坐席联动） -->
          <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55">
            <button
              type="button"
              class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3 py-2 text-left text-xs"
              @click="ruleAdvancedOpen = !ruleAdvancedOpen"
            >
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="font-medium text-[var(--ink)]">场景隔离、账号标签与 CRM 自动联动（选填）</span>
                <span v-if="ruleScene !== 'all'" class="badge badge-blue !py-0 !text-[10px]">
                  {{ ruleScene === 'dm' ? '仅私聊' : '仅群聊' }}
                </span>
                <span v-if="ruleAccountTags.length > 0" class="badge badge-blue !py-0 !text-[10px]">
                  限 {{ ruleAccountTags.length }} 标签
                </span>
                <span v-if="ruleAutoLeadTag.trim()" class="badge badge-green !py-0 !text-[10px]">
                  CRM:#{{ ruleAutoLeadTag.trim() }}
                </span>
                <span v-if="ruleAutoAssignTo" class="badge badge-amber !py-0 !text-[10px]">
                  自动派单
                </span>
              </div>
              <ChevronDown
                class="h-3.5 w-3.5 shrink-0 text-[var(--muted)] transition-transform"
                :class="ruleAdvancedOpen ? '' : '-rotate-90'"
              />
            </button>
            <div v-if="ruleAdvancedOpen" class="space-y-3 border-t border-[var(--line-subtle)] bg-[var(--surface)] p-3">
          <!-- 多品牌/多语种隔离：生效场景 + 账号标签范围 -->
          <div class="grid grid-cols-1 gap-3 sm:grid-cols-12">
            <div class="sm:col-span-4">
              <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">生效场景</label>
              <AppSelect
                v-model="ruleScene"
                size="sm"
                :options="[
                  { value: 'all', label: '全部（私聊 + 群答疑）' },
                  { value: 'dm', label: '仅私聊（DM）' },
                  { value: 'group', label: '仅群聊答疑' },
                ]"
              />
            </div>
            <div class="sm:col-span-8">
              <div class="mb-1 flex items-center justify-between gap-2">
                <label class="block text-[11px] font-medium text-[var(--ink-secondary)]">
                  限定账号分组标签（留空=全号生效，勾选实现多品牌/多语种隔离）
                </label>
                <button
                  v-if="ruleAccountTags.length > 0"
                  type="button"
                  class="text-[11px] text-[var(--muted)] hover:text-[var(--ink)]"
                  @click="ruleAccountTags = []"
                >
                  清空（恢复全号）
                </button>
              </div>
              <div v-if="knownAccountTags.length > 0" class="flex flex-wrap gap-1.5">
                <button
                  v-for="tg in knownAccountTags"
                  :key="tg"
                  type="button"
                  class="rounded-full border px-2.5 py-0.5 text-[11px] font-medium transition"
                  :class="
                    ruleAccountTags.some((x) => x.toLowerCase() === tg.toLowerCase())
                      ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]'
                      : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
                  "
                  @click="toggleRuleAccountTag(tg)"
                >
                  #{{ tg }}
                </button>
              </div>
              <p v-else class="text-[11px] text-[var(--muted)]">
                暂无账号分组标签，可先在「账号管理」为不同业务线打标后在此限定生效范围。
              </p>
            </div>
          </div>
          <!-- 命中后 CRM 与坐席自动联动 -->
          <div class="border-t border-[var(--line-subtle)] pt-3 space-y-2">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
                <UserCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                <span>命中后 CRM 与坐席自动联动</span>
              </span>
              <span class="text-[11px] text-[var(--muted)]">
                回复成功后自动写入线索标签、推进阶段并派发给指定或负载最轻客服
              </span>
            </div>
            <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  自动 CRM 打标
                </label>
                <input
                  v-model="ruleAutoLeadTag"
                  maxlength="40"
                  class="input text-xs"
                  placeholder="例如：高意向 / 待报价"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  推进线索阶段（不降级已成交）
                </label>
                <AppSelect
                  v-model="ruleAutoLeadStatus"
                  :options="[
                    { value: '', label: '保持不变' },
                    { value: 'contacted', label: '推进为：已触达' },
                    { value: 'replied', label: '推进为：已回复' },
                    { value: 'converted', label: '推进为：已成交' },
                  ]"
                  size="sm"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  自动认领/指派坐席
                </label>
                <AppSelect
                  v-model="ruleAutoAssignTo"
                  :options="agentAssignOptions"
                  size="sm"
                />
              </div>
            </div>
          </div>
            </div>
          </div>

          <div class="grid grid-cols-1 gap-3" :class="ruleMatchMode !== 'any' ? 'sm:grid-cols-2' : ''">
            <div v-if="ruleMatchMode !== 'any'">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                触发关键词（每行一个）
              </label>
              <textarea
                v-model="ruleKeywordsText"
                rows="4"
                class="textarea mono text-xs"
                :placeholder="ruleMatchMode === 'regex' ? '多少钱|怎么(买|付|开户)' : '价格\n报价\n怎么买\n客服'"
              ></textarea>
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
                排除词（可选，每行一个{{ ruleMatchMode === 'any' ? '，命中时跳过兜底回复' : '' }}）
              </label>
              <textarea
                v-model="ruleExcludeText"
                :rows="ruleMatchMode === 'any' ? 2 : 4"
                class="textarea text-xs"
                placeholder="广告&#10;推广"
              ></textarea>
            </div>
          </div>

          <div class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/70 p-3 space-y-2">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <label class="flex cursor-pointer items-center gap-2 text-xs font-medium text-[var(--ink)]">
                <input v-model="ruleAiEnabled" type="checkbox" />
                <Sparkles class="h-3.5 w-3.5 text-violet-500" />
                <span>启用 AI 拟人智能回复（读取最近 6 条对话上下文）</span>
              </label>
              <span class="text-[11px] text-[var(--muted)]">
                自动检索「AI 企业知识库」中匹配 FAQ 注入上下文；超时/故障自动降级为下方静态话术
              </span>
            </div>
            <div v-if="ruleAiEnabled" class="space-y-2.5">
              <div>
                <label class="mb-1 block text-[11px] font-medium text-[var(--ink-secondary)]">
                  AI 角色设定与业务知识库提示词（System Prompt，留空使用默认专业客服人设）
                </label>
                <textarea
                  v-model="ruleAiPrompt"
                  rows="3"
                  maxlength="4000"
                  class="textarea text-xs"
                  placeholder="例如：你是 XX 品牌海外客服专员，语气友好简短（不超过 2 句话），使用客户相同的语言回复。套餐：基础版 29U/月，专业版 79U/月；如需人工开通请引导客户留下邮箱。"
                ></textarea>
              </div>
              <div v-if="kbAvailableCategories.length > 0">
                <div class="mb-1 flex items-center justify-between gap-2">
                  <label class="block text-[11px] font-medium text-[var(--ink-secondary)]">
                    限定检索的 AI 知识库分类（留空=检索全部启用分类，多产品线可防串库报价）
                  </label>
                  <button
                    v-if="ruleKbCategories.length > 0"
                    type="button"
                    class="text-[11px] text-[var(--muted)] hover:text-[var(--ink)]"
                    @click="ruleKbCategories = []"
                  >
                    清空（全库检索）
                  </button>
                </div>
                <div class="flex flex-wrap gap-1.5">
                  <button
                    v-for="cat in kbAvailableCategories"
                    :key="cat"
                    type="button"
                    class="rounded-full border px-2.5 py-0.5 text-[11px] font-medium transition"
                    :class="
                      ruleKbCategories.some((x) => x.toLowerCase() === cat.toLowerCase())
                        ? 'border-violet-500/60 bg-violet-500/15 text-violet-700 dark:text-violet-300'
                        : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--muted)] hover:text-[var(--ink)]'
                    "
                    @click="toggleRuleKbCategory(cat)"
                  >
                    {{ cat }}
                  </button>
                </div>
              </div>
            </div>
          </div>

          <div class="space-y-1.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <label class="block text-xs font-medium text-[var(--ink-secondary)]">
                {{ ruleAiEnabled ? 'AI 故障兜底话术（强烈建议填写，支持 Spintax 与变量）' : '自动回复内容' }}（支持 <code>{你好|您好}</code> 与
                <code v-pre>{{name}}</code> / <code v-pre>{{username}}</code> / <code v-pre>{{keyword}}</code>）
              </label>
              <AppSelect
                v-model="ruleParseMode"
                :options="[
                  { value: 'plain', label: '纯文本' },
                  { value: 'markdown', label: 'Markdown' },
                  { value: 'html', label: 'HTML' },
                ]"
                size="xs"
                fit
                align="right"
              />
            </div>
            <MessageTemplateBar v-model="ruleReplyText" category="direct" :parse-mode="ruleParseMode" />
            <textarea
              v-model="ruleReplyText"
              rows="3"
              class="textarea"
              placeholder="{您好|你好} {{name}}，收到您的咨询！最新价格表与开通说明如下…"
            ></textarea>
            <div class="flex flex-wrap items-center justify-between gap-2 text-[11px] tabular-nums">
              <span class="text-[var(--muted)]">
                {{
                  ruleHasAttachment
                    ? '附带配图或视频/PDF 时配文上限 1024 UTF-16 单位（含 Spintax 时按渲染后长度计量）'
                    : '纯文本回复上限 4096 UTF-16 单位（单条规则配图与视频/PDF 附件二选一）'
                }}
              </span>
              <span :class="ruleReplyCounterClass">
                {{ ruleReplyUtf16Len }} / {{ ruleReplyUtf16Limit }}
              </span>
            </div>
          </div>

          <div class="flex flex-wrap items-center gap-3">
            <div v-if="ruleImagePath" class="flex items-center gap-2 rounded-[6px] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs">
              <img v-if="ruleImagePreview" :src="ruleImagePreview" alt="配图" class="h-8 w-8 rounded object-cover" />
              <span class="mono max-w-[180px] truncate text-[11px] text-[var(--ink)]">已附配图</span>
              <button
                type="button"
                class="text-rose-500 hover:text-rose-700 dark:text-rose-400 dark:hover:text-rose-300"
                @click="
                  () => {
                    ruleImagePath = null
                    ruleImagePreview = ''
                  }
                "
              >
                <X class="h-3.5 w-3.5" />
              </button>
            </div>
            <label class="btn btn-xs cursor-pointer" :class="{ 'pointer-events-none opacity-50': uploadingImg || uploadingMedia }">
              <ImagePlus class="h-3.5 w-3.5" />
              {{ uploadingImg ? '上传中…' : ruleImagePath ? '更换配图' : '附加配图' }}
              <input type="file" accept="image/*" class="hidden" :disabled="uploadingImg || uploadingMedia" @change="onUploadRuleImage" />
            </label>

            <div v-if="ruleFilePath" class="flex items-center gap-1.5 rounded-[6px] bg-[var(--surface-alt)] px-2.5 py-1.5 text-xs">
              <FileUp class="h-3.5 w-3.5 text-[var(--accent)]" />
              <span class="mono max-w-[160px] truncate text-[11px] text-[var(--ink)]">{{ ruleFileName || '已附文件' }}</span>
              <button
                type="button"
                class="text-rose-500 hover:text-rose-700 dark:text-rose-400 dark:hover:text-rose-300"
                @click="
                  () => {
                    ruleFilePath = null
                    ruleFileName = ''
                  }
                "
              >
                <X class="h-3.5 w-3.5" />
              </button>
            </div>
            <label
              class="btn btn-xs cursor-pointer"
              :class="{ 'pointer-events-none opacity-50': uploadingImg || uploadingMedia }"
              title="附加视频（内联播放）或 PDF/报价单等文档，上限 25MB"
            >
              <FileUp class="h-3.5 w-3.5" />
              {{ uploadingMedia ? '上传中…' : ruleFilePath ? '更换视频/PDF' : '附加视频/PDF' }}
              <input
                type="file"
                accept="video/*,audio/*,.pdf,.zip,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.txt"
                class="hidden"
                :disabled="uploadingImg || uploadingMedia"
                @change="onUploadRuleMedia"
              />
            </label>

            <div class="flex items-center gap-1.5 text-xs">
              <span class="text-[var(--muted)]">冷却(分)</span>
              <input
                v-model.number="ruleCooldown"
                type="number"
                min="0"
                max="10080"
                class="input !w-20 !py-1 tabular-nums text-xs"
                title="同一客户触发后冷却分钟数，防止循环回复"
              />
            </div>

            <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
              <input v-model="ruleNoWebpage" type="checkbox" />
              <span>关闭链接预览</span>
            </label>

            <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
              <input v-model="ruleNotifyOnHit" type="checkbox" />
              <Bell class="h-3.5 w-3.5 text-amber-500" />
              <span>命中推送告警</span>
            </label>

            <button
              type="button"
              class="btn btn-primary btn-sm ml-auto"
              :disabled="isRuleMutationBusy || uploadingImg || uploadingMedia"
              @click="submitRule"
            >
              <Plus class="h-3.5 w-3.5" />
              {{ savingRule ? '保存中…' : editingId ? '保存修改' : '添加规则' }}
            </button>
          </div>
          </template>
        </div>

        <!-- 已有规则列表 -->
        <div class="card space-y-3 p-5">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <h3 class="text-[14px] font-semibold text-[var(--ink)]">
              规则列表
              <span class="tabular-nums text-xs font-normal text-[var(--muted)]">
                (启用 {{ enabledRuleCount }} / 共 {{ store.autoReplyRules.length }} 条 · 累计命中 {{ totalRuleHits }} 次)
              </span>
            </h3>
            <div class="flex flex-wrap items-center gap-1.5">
              <input
                ref="rulesImportInput"
                type="file"
                accept=".json,application/json"
                class="hidden"
                @change="onImportRulesJson"
              />
              <div v-if="store.autoReplyRules.length > 0" class="segmented">
                <button
                  type="button"
                  class="segmented-btn !px-2 !py-0.5 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleSortMode === 'priority' }"
                  @click="ruleSortMode = 'priority'"
                >
                  按优先级
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2 !py-0.5 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleSortMode === 'hits' }"
                  @click="ruleSortMode = 'hits'"
                >
                  按命中排行
                </button>
              </div>
              <div ref="rulesMenuRef" class="relative">
                <button
                  type="button"
                  class="btn btn-xs"
                  :aria-expanded="rulesMenuOpen"
                  @click="rulesMenuOpen = !rulesMenuOpen"
                >
                  <span>管理</span>
                  <ChevronDown
                    class="h-3 w-3 opacity-70 transition-transform"
                    :class="rulesMenuOpen ? 'rotate-180' : ''"
                  />
                </button>
                <div
                  v-if="rulesMenuOpen"
                  class="absolute right-0 top-full z-30 mt-1.5 w-48 rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1 shadow-lg"
                >
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="isRuleMutationBusy"
                    @click="rulesMenuOpen = false; rulesImportInput?.click()"
                  >
                    <Upload class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>{{ importingRules ? '导入中…' : '导入规则 JSON' }}</span>
                  </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="store.autoReplyRules.length === 0"
                    @click="rulesMenuOpen = false; exportRulesJson()"
                  >
                    <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>导出全部规则 JSON</span>
                  </button>
                  <template v-if="enabledVisibleRules.length > 0 || disabledVisibleRules.length > 0">
                    <div class="my-1 border-t border-[var(--line-subtle)]" />
                    <button
                      v-if="disabledVisibleRules.length > 0"
                      type="button"
                      class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                      :disabled="isRuleMutationBusy"
                      @click="rulesMenuOpen = false; batchToggleVisibleRules(true)"
                    >
                      <span class="flex items-center gap-2">
                        <Power class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                        <span>全部启用</span>
                      </span>
                      <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ disabledVisibleRules.length }}</span>
                    </button>
                    <button
                      v-if="enabledVisibleRules.length > 0"
                      type="button"
                      class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                      :disabled="isRuleMutationBusy"
                      @click="rulesMenuOpen = false; batchToggleVisibleRules(false)"
                    >
                      <span class="flex items-center gap-2">
                        <Power class="h-3.5 w-3.5 text-amber-600 dark:text-amber-400" />
                        <span>全部停用</span>
                      </span>
                      <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ enabledVisibleRules.length }}</span>
                    </button>
                  </template>
                  <template v-if="totalRuleHits > 0 && !isAccountScoped">
                    <div class="my-1 border-t border-[var(--line-subtle)]" />
                    <button
                      type="button"
                      class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                      :disabled="isRuleMutationBusy"
                      @click="rulesMenuOpen = false; resetRuleHitStats()"
                    >
                      <RotateCcw class="h-3.5 w-3.5 text-[var(--muted)]" />
                      <span>清零命中统计</span>
                    </button>
                  </template>
                </div>
              </div>
            </div>
          </div>

          <!-- 规则优先级遮蔽与重词冲突警示条（无异常时零噪音隐藏） -->
          <div
            v-if="ruleConflictDiagnostics.totalConflicts > 0"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-xs text-amber-900 dark:text-amber-200"
          >
            <div class="flex flex-wrap items-center gap-2">
              <AlertTriangle class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
              <span>
                规则体检：发现 <strong>{{ ruleConflictDiagnostics.totalConflicts }}</strong> 条启用规则存在
                <template v-if="ruleConflictDiagnostics.shadowedByCatchAll.size > 0">
                  兜底越位截胡（{{ ruleConflictDiagnostics.shadowedByCatchAll.size }} 条永远不会触发）
                </template>
                <template
                  v-if="
                    ruleConflictDiagnostics.shadowedByCatchAll.size > 0 &&
                    ruleConflictDiagnostics.dupKeywordsById.size > 0
                  "
                >
                  与
                </template>
                <template v-if="ruleConflictDiagnostics.dupKeywordsById.size > 0">
                  跨规则同词抢答
                </template>
              </span>
            </div>
            <button
              type="button"
              class="btn btn-xs"
              @click="ruleStatusFilter = ruleStatusFilter === 'conflict' ? 'all' : 'conflict'"
            >
              {{ ruleStatusFilter === 'conflict' ? '显示全部规则' : `仅看冲突 (${ruleConflictDiagnostics.totalConflicts})` }}
            </button>
          </div>

          <!-- 规则检索与状态筛选栏 -->
          <div
            v-if="store.autoReplyRules.length > 0"
            class="flex flex-wrap items-center justify-between gap-2 text-xs"
          >
            <div class="segmented">
              <button
                v-for="tab in [
                  { k: 'all', l: '全部' },
                  { k: 'enabled', l: '已启用' },
                  { k: 'disabled', l: '已停用' },
                  { k: 'ai', l: '含 AI' },
                  ...(ruleConflictDiagnostics.totalConflicts > 0
                    ? [{ k: 'conflict', l: `冲突 (${ruleConflictDiagnostics.totalConflicts})` }]
                    : []),
                  ...(zeroHitEnabledRules.length > 0
                    ? [{ k: 'zero_hits', l: `0命中 (${zeroHitEnabledRules.length})` }]
                    : []),
                ]"
                :key="tab.k"
                type="button"
                class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
                :class="{ 'segmented-btn-active': ruleStatusFilter === tab.k }"
                @click="ruleStatusFilter = tab.k as any"
              >
                {{ tab.l }}
              </button>
            </div>
            <div class="flex items-center gap-1.5">
              <div class="relative w-56 max-w-full">
                <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
                <input
                  v-model="ruleSearchQuery"
                  class="input !py-1 !pl-8 !pr-7 !text-xs"
                  placeholder="筛选规则名 / 关键词 / 话术…"
                />
                <button
                  v-if="ruleSearchQuery"
                  type="button"
                  class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
                  title="清除搜索词"
                  @click="ruleSearchQuery = ''"
                >
                  <X class="h-3.5 w-3.5" />
                </button>
              </div>
              <button
                v-if="ruleStatusFilter === 'zero_hits' && manageableZeroHitEnabledIds.length > 0"
                type="button"
                class="btn btn-xs text-amber-700 dark:text-amber-300"
                :disabled="isRuleMutationBusy"
                title="一键暂停当前全部已启用但累计命中为 0 的沉睡规则，减少匹配噪声"
                @click="pauseAllZeroHitRules"
              >
                一键暂停 0 命中 ({{ manageableZeroHitEnabledIds.length }})
              </button>
              <button v-if="hasRuleFilters" type="button" class="btn btn-ghost btn-xs" @click="resetRuleFilters">
                重置
              </button>
            </div>
          </div>

          <!-- 规则命中在线模拟器（验证正则/关键词优先级、排除词与群聊防刷屏护栏） -->
          <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs">
            <div class="flex flex-wrap items-center gap-2">
              <div class="segmented shrink-0">
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleTestScene === 'dm' }"
                  @click="ruleTestScene = 'dm'"
                >
                  私聊模拟
                </button>
                <button
                  type="button"
                  class="segmented-btn !px-2.5 !py-1 !text-[11px]"
                  :class="{ 'segmented-btn-active': ruleTestScene === 'group' }"
                  @click="ruleTestScene = 'group'"
                >
                  群聊答疑模拟
                </button>
              </div>
              <AppSelect
                v-if="knownAccountTags.length > 0"
                v-model="ruleTestAccountTag"
                size="xs"
                fit
                :options="[
                  { value: '', label: '全部账号标签' },
                  ...knownAccountTags.map((t) => ({ value: t, label: `#${t}` })),
                ]"
              />
              <input
                v-model="ruleTestText"
                maxlength="8192"
                class="input flex-1 !bg-[var(--surface)] !py-1 !text-xs"
                placeholder="输入模拟客户消息，即时验算哪条规则命中及 Spintax 渲染效果…"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); runRuleTest() } }"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs shrink-0"
                :disabled="ruleTesting || !ruleTestText.trim()"
                @click="runRuleTest"
              >
                <Search class="h-3 w-3" />
                {{ ruleTesting ? '验算中…' : '模拟匹配' }}
              </button>
            </div>
            <div
              v-if="ruleTestResult"
              class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] p-2.5 text-[11.5px]"
            >
              <template v-if="ruleTestResult.matched && ruleTestResult.rule">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="badge badge-green">命中 P{{ ruleTestResult.rule.priority }}「{{ ruleTestResult.rule.name }}」</span>
                  <span v-if="ruleTestResult.matched_keyword" class="badge badge-blue mono">
                    词: {{ ruleTestResult.matched_keyword }}
                  </span>
                  <span v-if="ruleTestResult.rule.ai_enabled" class="badge bg-violet-100 text-violet-700 dark:bg-violet-950/60 dark:text-violet-300">
                    将调用 AI 生成回复
                  </span>
                  <span
                    v-for="act in ruleTestResult.crm_actions"
                    :key="act"
                    class="badge badge-amber"
                  >
                    {{ act }}
                  </span>
                </div>
                <div v-if="ruleTestResult.kb_titles.length > 0" class="mt-1.5 text-[11px] text-[var(--muted)]">
                  召回知识库：{{ ruleTestResult.kb_titles.join(' / ') }}
                </div>
                <div v-if="ruleTestResult.rendered_preview" class="mt-1.5 whitespace-pre-wrap rounded bg-[var(--surface-alt)] px-2.5 py-1.5 text-[var(--ink)]">
                  {{ ruleTestResult.rendered_preview }}
                </div>
              </template>
              <div v-else class="text-[var(--muted)]">
                未命中任何启用规则（已检查 {{ ruleTestResult.checked_rules }} 条{{
                  ruleTestResult.skipped_any_in_group
                    ? '；群聊模式已自动跳过兜底欢迎语规则防刷屏'
                    : ''
                }}{{
                  ruleTestResult.skipped_by_scope
                    ? `；另有 ${ruleTestResult.skipped_by_scope} 条因场景或账号分组标签范围跳过`
                    : ''
                }}）。
              </div>
            </div>
          </div>

          <!-- 规则多选批量操作条 -->
          <div
            v-if="sortedAutoReplyRules.length > 0"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-1.5 text-xs"
          >
            <label class="flex cursor-pointer items-center gap-1.5 text-[11px] font-medium text-[var(--ink)]">
              <input
                type="checkbox"
                :checked="allVisibleRulesChecked"
                @change="toggleAllVisibleCheckedRules"
              />
              <span>
                {{
                  visibleCheckedRules.length > 0
                    ? `已勾选 ${visibleCheckedRules.length} / ${sortedAutoReplyRules.length} 条`
                    : `全选当前列表 (${sortedAutoReplyRules.length})`
                }}
              </span>
            </label>
            <div v-if="visibleCheckedRules.length > 0" class="flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                class="btn btn-xs"
                :disabled="isRuleMutationBusy"
                @click="batchToggleCheckedRules(true)"
              >
                <Power class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                批量启用
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="isRuleMutationBusy"
                @click="batchToggleCheckedRules(false)"
              >
                <Power class="h-3 w-3 text-amber-600 dark:text-amber-400" />
                批量停用
              </button>
              <button
                v-if="!isAccountScoped"
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="isRuleMutationBusy"
                @click="batchDeleteCheckedRules"
              >
                <Trash2 class="h-3 w-3" />
                {{ batchDeletingRules ? '删除中…' : `批量删除 (${visibleCheckedRules.length})` }}
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-xs"
                :disabled="isRuleMutationBusy"
                @click="checkedRuleIds = []"
              >
                取消勾选
              </button>
            </div>
          </div>

          <div
            v-if="store.autoReplyRules.length === 0"
            class="rounded-[6px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
          >
            尚未创建自动回复规则，请在上方添加关键词回复、兜底欢迎语，或点击右上角「导入 JSON」快速载入规则包。
          </div>

          <div
            v-else-if="sortedAutoReplyRules.length === 0"
            class="flex flex-col items-center justify-center gap-2 rounded-[6px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
          >
            <span>当前筛选条件下没有匹配的自动回复规则。</span>
            <button v-if="hasRuleFilters" type="button" class="btn btn-xs" @click="resetRuleFilters">
              重置筛选
            </button>
          </div>

          <div v-else class="space-y-2">
            <div
              v-for="r in sortedAutoReplyRules"
              :key="r.id"
              class="rounded-[6px] bg-[var(--surface-alt)] p-3.5 text-xs transition"
              :class="[
                !r.enabled ? 'opacity-60' : '',
                editingId === r.id ? 'ring-1 ring-[var(--accent)]' : '',
              ]"
            >
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-1.5">
                  <input
                    type="checkbox"
                    :checked="checkedRuleIdSet.has(r.id)"
                    :disabled="!canManageRule(r)"
                    :title="canManageRule(r) ? '勾选规则用于批量启停或删除' : '全局或跨分组共享规则仅限管理员操作'"
                    @change="toggleCheckedRule(r.id)"
                  />
                  <span class="badge badge-gray mono">P{{ r.priority }}</span>
                  <span class="font-semibold text-[var(--ink)]">{{ r.name }}</span>
                  <span
                    v-if="ruleConflictDiagnostics.shadowedByCatchAll.has(r.id)"
                    class="badge badge-red"
                    :title="`优先级数字不小于兜底全匹配规则「${ruleConflictDiagnostics.shadowedByCatchAll.get(r.id)}」，客户消息会被兜底规则提前截胡，请调小本规则优先级或调大兜底规则优先级（如 P999）`"
                  >
                    被兜底「{{ ruleConflictDiagnostics.shadowedByCatchAll.get(r.id) }}」遮蔽
                  </span>
                  <span
                    v-else-if="ruleConflictDiagnostics.dupKeywordsById.has(r.id)"
                    class="badge badge-amber"
                    :title="`与同作用域内其他启用规则存在重复关键词：${ruleConflictDiagnostics.dupKeywordsById.get(r.id)?.join('、')}`"
                  >
                    重词：{{ ruleConflictDiagnostics.dupKeywordsById.get(r.id)?.slice(0, 2).join('、') }}
                  </span>
                  <span
                    v-if="!canManageRule(r)"
                    class="badge badge-gray"
                    title="全局规则或跨分组共享规则对当前账号仅只读生效，可点击右侧「复制」派生本组规则"
                  >
                    {{ (r.account_tags || []).length === 0 ? '全局只读' : '共享只读' }}
                  </span>
                  <span class="badge badge-blue">{{ matchModeLabel(r.match_mode) }}</span>
                  <span v-if="r.scene === 'dm'" class="badge badge-gray">仅私聊</span>
                  <span v-else-if="r.scene === 'group'" class="badge badge-amber">仅群答疑</span>
                  <span
                    v-for="tg in r.account_tags || []"
                    :key="`at-${tg}`"
                    class="badge badge-blue"
                    title="仅对携带该分组标签的监听账号生效"
                  >
                    #{{ tg }}
                  </span>
                  <span v-if="r.ai_enabled" class="badge bg-violet-100 text-violet-700 dark:bg-violet-950/60 dark:text-violet-300">
                    <Sparkles class="mr-0.5 inline h-3 w-3" />AI 智能
                  </span>
                  <span
                    v-if="r.ai_enabled && (r.kb_categories || []).length > 0"
                    class="badge bg-violet-50 text-violet-700 dark:bg-violet-950/40 dark:text-violet-300"
                    :title="`AI 仅检索知识库分类：${(r.kb_categories || []).join('、')}`"
                  >
                    库:{{ (r.kb_categories || []).slice(0, 2).join('/') }}{{ (r.kb_categories || []).length > 2 ? `+${(r.kb_categories || []).length - 2}` : '' }}
                  </span>
                  <span v-if="r.parse_mode && r.parse_mode !== 'plain'" class="badge badge-gray uppercase">
                    {{ r.parse_mode }}
                  </span>
                  <span v-if="r.image_path" class="badge badge-blue">含配图</span>
                  <span v-if="r.file_path" class="badge badge-blue">视频/文件附件</span>
                  <span v-if="r.no_webpage" class="badge badge-gray">无链接预览</span>
                  <span v-if="r.notify_on_hit" class="badge badge-amber">命中告警</span>
                  <span v-if="r.auto_lead_tag" class="badge badge-green">
                    <Tag class="mr-0.5 inline h-2.5 w-2.5" />{{ r.auto_lead_tag }}
                  </span>
                  <span v-if="r.auto_lead_status" class="badge badge-blue">
                    阶段→{{ crmStatusLabel(r.auto_lead_status) }}
                  </span>
                  <span v-if="r.auto_assign_to" class="badge badge-amber">
                    <UserCheck class="mr-0.5 inline h-2.5 w-2.5" />{{
                      r.auto_assign_to === '__round_robin__' ? '轮询均衡派单' : `派单 @${r.auto_assign_to}`
                    }}
                  </span>
                  <span class="text-[11px] text-[var(--muted)]">冷却 {{ r.cooldown_minutes }} 分钟</span>
                  <span
                    class="badge tabular-nums"
                    :class="(r.hit_count || 0) > 0 ? 'badge-green' : 'badge-gray'"
                    :title="
                      r.last_hit_at
                        ? `累计命中 ${r.hit_count || 0} 次（AI ${r.ai_hit_count || 0} / 群聊 ${r.group_hit_count || 0}）· 最近：${r.last_hit_at}`
                        : '尚未命中过客户消息'
                    "
                  >
                    命中 {{ r.hit_count || 0 }} 次<template v-if="(r.ai_hit_count || 0) > 0"> · AI {{ r.ai_hit_count }}</template><template v-if="(r.group_hit_count || 0) > 0"> · 群 {{ r.group_hit_count }}</template>
                  </span>
                </div>
                <div class="flex items-center gap-1">
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="isRuleMutationBusy || !canManageRule(r)"
                    :title="canManageRule(r) ? '切换规则启停状态' : '全局或跨分组共享规则仅限管理员启停'"
                    :class="r.enabled ? '!bg-[#dcf2e7] !text-[#0a6b48] dark:!bg-emerald-500/20 dark:!text-emerald-200' : ''"
                    @click="toggleRule(r)"
                  >
                    <Power class="h-3 w-3" />
                    {{ r.enabled ? '已启用' : '已停用' }}
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="isRuleMutationBusy || uploadingImg || uploadingMedia || !canManageRule(r)"
                    :title="canManageRule(r) ? '编辑规则' : '全局或跨分组共享规则仅限管理员编辑，可点击右侧复制'"
                    @click="loadRuleForEdit(r)"
                  >
                    <Pencil class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="isRuleMutationBusy || uploadingImg || uploadingMedia"
                    title="复制为新规则副本"
                    @click="cloneRule(r)"
                  >
                    <Copy class="h-3 w-3" />
                  </button>
                  <button
                    v-if="!isAccountScoped"
                    type="button"
                    class="btn btn-danger btn-xs"
                    :disabled="isRuleMutationBusy"
                    title="删除规则"
                    @click="removeRule(r)"
                  >
                    <Trash2 class="h-3 w-3" />
                  </button>
                </div>
              </div>
              <div v-if="r.keywords.length > 0" class="mt-2 flex flex-wrap gap-1">
                <span
                  v-for="kw in r.keywords"
                  :key="kw"
                  class="mono rounded-[4px] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]"
                >
                  {{ kw }}
                </span>
              </div>
              <p class="mt-2 line-clamp-2 text-[var(--ink-secondary)]">
                <template v-if="r.ai_enabled">
                  <span class="font-medium text-violet-600 dark:text-violet-300">[AI 提示词]</span>
                  {{ r.ai_prompt || '默认拟人客服人设' }}
                  <span v-if="r.reply_text" class="text-[var(--muted)]"> · 兜底：{{ r.reply_text }}</span>
                </template>
                <template v-else>
                  {{ r.reply_text || (r.file_path ? '（仅发送视频/文件附件）' : '（仅发送配图）') }}
                </template>
              </p>
            </div>
          </div>
        </div>
      </div>

      <!-- 右 5 列：启动私聊自动回复监听 -->
      <div class="card h-fit space-y-4 p-5 xl:col-span-5">
        <div>
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">启动多账号私聊自动回复</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            启动后仅针对启动之后新收到的私聊消息生效（不回溯历史旧消息），支持热更新上方规则与随机模拟真人输入延迟。
          </p>
        </div>

        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（选填）</label>
          <input v-model="taskName" maxlength="80" class="input" placeholder="留空自动生成，如：白班客服自动回复" />
        </div>

        <div class="space-y-2">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              监听账号（已选 {{ selectedAccountIds.size }} 个）
            </label>
            <div class="flex items-center gap-2">
              <button
                type="button"
                class="text-xs text-[var(--accent)] hover:underline"
                @click="selectedAccountIds = new Set(filteredListenAccounts.filter((a) => !isAccountUnavailable(a.status)).map((a) => a.id))"
              >
                全选可用
              </button>
              <button
                v-if="selectedAccountIds.size > 0"
                type="button"
                class="text-xs text-[var(--muted)] hover:underline"
                @click="selectedAccountIds = new Set()"
              >
                清空
              </button>
            </div>
          </div>
          <AccountTagQuickSelect
            v-model:search="listenAccountSearch"
            show-search
            @select-ids="(ids) => (selectedAccountIds = new Set(ids))"
          />
          <div class="flex max-h-44 flex-wrap gap-1.5 overflow-y-auto rounded-[6px] bg-[var(--surface-alt)] p-2.5">
            <span v-if="store.accounts.length === 0" class="text-xs text-[var(--muted)]">
              暂无可用账号，请先前往「账号管理」导入协议号
            </span>
            <span v-else-if="filteredListenAccounts.length === 0" class="text-xs text-[var(--muted)]">
              未找到匹配「{{ listenAccountSearch }}」的账号
            </span>
            <button
              v-for="a in filteredListenAccounts"
              :key="a.id"
              type="button"
              class="btn btn-xs"
              :class="[
                selectedAccountIds.has(a.id)
                  ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                  : '!bg-[var(--surface)]',
                isAccountUnavailable(a.status) ? 'opacity-50' : '',
              ]"
              :title="isAccountUnavailable(a.status) ? `状态：${a.status}` : undefined"
              @click="toggleAccount(a.id)"
            >
              {{ accountLabel(a) }}
            </button>
          </div>
        </div>

        <!-- 可折叠：高级监听参数（群聊答疑 / 指定规则范围 / 轮询与延迟节奏） -->
        <div class="rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55">
          <button
            type="button"
            class="flex w-full cursor-pointer flex-wrap items-center justify-between gap-2 px-3 py-2 text-left text-xs"
            @click="taskAdvancedOpen = !taskAdvancedOpen"
          >
            <div class="flex flex-wrap items-center gap-1.5">
              <span class="font-medium text-[var(--ink)]">群聊答疑、规则范围与轮询节奏</span>
              <span v-if="groupTargets.length > 0" class="badge badge-blue !py-0 !text-[10px]">
                {{ groupTargets.length }} 个答疑群
              </span>
              <span v-if="selectedRuleIds.size > 0" class="badge badge-amber !py-0 !text-[10px]">
                限定 {{ selectedRuleIds.size }} 条规则
              </span>
              <span class="text-[11px] tabular-nums text-[var(--muted)]">
                每 {{ pollInterval }}s 轮询
              </span>
            </div>
            <ChevronDown
              class="h-3.5 w-3.5 shrink-0 text-[var(--muted)] transition-transform"
              :class="taskAdvancedOpen ? '' : '-rotate-90'"
            />
          </button>
          <div v-if="taskAdvancedOpen" class="space-y-3 border-t border-[var(--line-subtle)] bg-[var(--surface)] p-3">
        <!-- 附加群聊关键词 / AI 知识库自动答疑（选填） -->
        <div v-if="store.role !== 'support'" class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <label class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
              <MessageSquare class="h-3.5 w-3.5 text-[var(--accent)]" />
              <span>附加群聊关键词 / AI 答疑</span>
              <span class="font-normal text-[var(--muted)]">（已选 {{ groupTargets.length }} 群）</span>
            </label>
            <div class="flex items-center gap-1.5">
              <button
                v-if="groupTargets.length > 0"
                type="button"
                class="text-[11px] font-medium text-[var(--accent)] hover:underline"
                @click="showArTopicEditor = !showArTopicEditor"
              >
                {{ showArTopicEditor ? '收起子话题' : 'Forum 子话题' }}
              </button>
              <button
                v-if="groupTargets.length > 0"
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-rose-600 dark:hover:text-rose-400"
                @click="groupTargets = []"
              >
                清空
              </button>
              <button
                type="button"
                class="btn btn-xs !bg-[var(--surface)]"
                @click="showGroupPicker = true"
              >
                <Plus class="h-3 w-3" />
                选择答疑群组
              </button>
            </div>
          </div>
          <div v-if="groupTargets.length > 0" class="flex max-h-24 flex-wrap gap-1.5 overflow-y-auto">
            <span
              v-for="(g, idx) in groupTargets"
              :key="`${g.account_id}:${g.group_id}:${g.topic_id || 0}:${idx}`"
              class="inline-flex items-center gap-1 rounded-[4px] bg-[var(--surface)] px-2 py-0.5 text-[11px] text-[var(--ink)]"
            >
              <span class="max-w-[140px] truncate font-medium">
                {{ g.group_title }}{{ g.topic_id ? ` #${g.topic_id}` : '' }}
              </span>
              <span class="text-[10px] text-[var(--muted)]">({{ g.account_label }})</span>
              <button
                type="button"
                class="ml-0.5 text-[var(--muted)] hover:text-rose-600 dark:hover:text-rose-400"
                @click="removeGroupTargetAt(idx)"
              >
                <X class="h-3 w-3" />
              </button>
            </span>
          </div>
          <div
            v-if="showArTopicEditor && groupTargets.length > 0"
            class="max-h-44 space-y-1.5 overflow-y-auto border-t border-[var(--line-subtle)] pt-2"
          >
            <div
              v-for="(g, idx) in groupTargets"
              :key="`art-${g.account_id}-${g.group_id}-${idx}`"
              class="flex flex-wrap items-center justify-between gap-1.5 rounded bg-[var(--surface)] px-2.5 py-1.5 text-xs"
            >
              <span class="min-w-0 flex-1 truncate text-[var(--ink)]">
                {{ g.group_title || g.group_id }}
              </span>
              <div class="flex shrink-0 items-center gap-1.5">
                <AppSelect
                  v-if="arTopicsCache[arTopicKey(g)]?.is_forum && arTopicsCache[arTopicKey(g)].topics.length > 0"
                  :model-value="g.topic_id && Number(g.topic_id) > 0 ? String(Math.floor(Number(g.topic_id))) : ''"
                  :options="arTopicOptionsFor(g)"
                  size="xs"
                  fit
                  :menu-min-width="180"
                  @update:model-value="(val) => { g.topic_id = val ? Number(val) : null }"
                />
                <span
                  v-else-if="arTopicsCache[arTopicKey(g)] && !arTopicsCache[arTopicKey(g)].is_forum"
                  class="text-[10.5px] text-[var(--muted)]"
                >
                  普通群
                </span>
                <input
                  v-else
                  v-model.number="g.topic_id"
                  type="number"
                  min="1"
                  class="input tabular-nums !w-20 !py-0.5 !text-xs"
                  placeholder="全部话题"
                />
                <button
                  type="button"
                  class="btn btn-xs !px-2 !py-0.5 !text-[10.5px]"
                  :disabled="loadingArTopicKey === arTopicKey(g)"
                  @click="fetchArTopicsForGroup(g)"
                >
                  {{ loadingArTopicKey === arTopicKey(g) ? '读取中…' : '读取话题' }}
                </button>
              </div>
            </div>
          </div>
          <p class="text-[11px] leading-relaxed text-[var(--muted)]">
            选填：留空则仅监听私聊。群聊场景自动跳过「兜底欢迎语」规则以防刷屏，仅在群成员触发关键词/正则时引用回复，并共享企业知识库 AI 与单群独立冷却。
          </p>
        </div>

        <div class="space-y-2">
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              生效规则范围
              <span class="font-normal text-[var(--muted)]">
                （{{ selectedRuleIds.size === 0 ? '全部已启用规则' : `仅绑定 ${selectedRuleIds.size} 条` }}）
              </span>
            </label>
            <button
              v-if="selectedRuleIds.size > 0"
              type="button"
              class="text-xs text-[var(--accent)] hover:underline"
              @click="selectedRuleIds = new Set()"
            >
              重置为全部规则
            </button>
          </div>
          <div
            v-if="store.autoReplyRules.length > 0"
            class="flex max-h-28 flex-wrap gap-1.5 overflow-y-auto rounded-[6px] bg-[var(--surface-alt)] p-2.5"
          >
            <button
              v-for="r in store.autoReplyRules"
              :key="r.id"
              type="button"
              class="btn btn-xs"
              :class="[
                selectedRuleIds.has(r.id)
                  ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]'
                  : '!bg-[var(--surface)]',
                !r.enabled ? 'opacity-55' : '',
              ]"
              :title="r.enabled ? '点击指定/取消仅对该任务生效' : '该规则当前已停用'"
              @click="toggleRuleScope(r.id)"
            >
              P{{ r.priority }} · {{ r.name }}
            </button>
          </div>
          <p class="text-[11px] text-[var(--muted)]">
            不勾选时默认匹配所有已启用规则；勾选指定规则可实现不同客服号按语种或产品线隔离回复，且冷却记录持久化跨重启生效。
          </p>
        </div>

        <div class="grid grid-cols-3 gap-2.5">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">轮询周期(秒)</label>
            <input v-model.number="pollInterval" type="number" min="5" max="300" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">回复延迟下限</label>
            <input v-model.number="replyDelayMin" type="number" min="0" max="60" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">延迟上限(秒)</label>
            <input v-model="replyDelayMax" type="number" min="0" max="120" class="input tabular-nums" placeholder="选填" />
          </div>
        </div>

        <div class="grid grid-cols-2 gap-2.5">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              值守时段开始（留空 7×24）
            </label>
            <input v-model="dutyStart" type="time" class="input text-xs" title="例如 22:00 表示仅夜间自动值守" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              值守时段结束（支持跨午夜）
            </label>
            <input v-model="dutyEnd" type="time" class="input text-xs" title="例如 08:30" />
          </div>
        </div>

        <div
          v-if="dutyStart.trim() && dutyEnd.trim()"
          class="space-y-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2.5"
        >
          <div class="flex items-center justify-between gap-2">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              非值守时段离岗自动回复（可选，支持 Spintax 与 <code class="mono">&#123;&#123;name&#125;&#125;</code>）
            </label>
            <label class="inline-flex items-center gap-1 text-[11px] text-[var(--muted)]">
              <span>冷却</span>
              <input
                v-model.number="offHoursCooldownMins"
                type="number"
                min="0"
                max="1440"
                class="input tabular-nums !w-16 !px-1.5 !py-0.5 text-xs"
              />
              <span>分</span>
            </label>
          </div>
          <textarea
            v-model="offHoursReplyText"
            rows="2"
            class="textarea !bg-[var(--surface)] text-xs"
            placeholder="留空则非值守时段静默；填写后在非值守时间自动回复客户（例如：{您好|嗨} {{name}}，当前为非值守时段，上班后第一时间联系您！）"
          ></textarea>
        </div>
          </div>
        </div>

        <div class="space-y-1.5 rounded-[6px] bg-[var(--surface-alt)] p-3 text-xs">
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="skipBots" type="checkbox" />
            <span>自动忽略机器人与 Telegram 777000 官方通知号</span>
          </label>
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="simulateTyping" type="checkbox" />
            <span>回复前发送「正在输入」状态提升拟真度</span>
          </label>
          <div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
            <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
              <input v-model="autoSaveLead" type="checkbox" />
              <span>陌生客户主动私聊自动录入线索池</span>
            </label>
            <input
              v-if="autoSaveLead"
              v-model="autoLeadTag"
              maxlength="40"
              class="input !h-7 !w-28 !bg-[var(--surface)] !text-xs"
              placeholder="主动咨询"
            />
          </div>
        </div>

        <div>
          <label class="mb-1 flex flex-wrap items-center justify-between gap-1 text-xs font-medium text-[var(--ink-secondary)]">
            <span>7×24 异常掉号热备替补标签池（选填）</span>
            <span
              v-if="autoReplyStandbyReserve.tag"
              class="badge !px-1.5 !py-0 !text-[10px] tabular-nums"
              :class="autoReplyStandbyReserve.depleted ? 'badge-red' : 'badge-green'"
            >
              {{
                autoReplyStandbyReserve.depleted
                  ? '0 可替补（已枯竭）'
                  : `余 ${autoReplyStandbyReserve.unassignedHealthy} 号可替补`
              }}
            </span>
          </label>
          <AppSelect
            v-model="standbyTag"
            :options="standbyTagOptions"
            size="sm"
            title="监听号发生封号/受限/掉线隔离时，自动从该标签拉起未用健康号无缝接管并推送告警"
          />
        </div>

        <button
          type="button"
          class="btn btn-accent w-full justify-center"
          :disabled="startingTask || (selectedAccountIds.size === 0 && groupTargets.length === 0) || enabledRuleCount === 0"
          @click="startWatcherTask"
        >
          <Play class="h-3.5 w-3.5" />
          {{
            startingTask
              ? '正在启动…'
              : groupTargets.length > 0
                ? `启动私聊 + ${groupTargets.length} 群自动答疑 (${effectiveListenAccountCount} 号)`
                : `启动自动回复监听 (${effectiveListenAccountCount} 号)`
          }}
        </button>
      </div>
    </div>

    <!-- 自动回复任务表 -->
    <div class="card overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          自动回复运行任务 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ autoReplyTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>成功 / 失败</th>
              <th>摘要</th>
              <th class="w-56 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="autoReplyTasks.length === 0">
              <td colspan="5" class="py-8 text-center text-xs text-[var(--muted)]">暂无自动回复任务</td>
            </tr>
            <tr v-for="t in autoReplyTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs">
                <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                <span class="font-semibold text-rose-600 dark:text-rose-400">{{ t.failed }}</span>
              </td>
              <td class="text-xs text-[var(--muted)]">{{ t.summary }}</td>
              <td class="text-right">
                <div class="inline-flex items-center gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button
                    v-if="isTaskRunning(t.status)"
                    class="btn btn-danger btn-xs"
                    :disabled="Boolean(taskActionBusyId)"
                    @click="stopAutoReplyTask(t.id)"
                  >
                    <Square class="h-3 w-3" />
                    停止
                  </button>
                  <button
                    v-else-if="canResumeTask(t)"
                    class="btn btn-primary btn-xs"
                    :disabled="Boolean(taskActionBusyId)"
                    @click="resumeAutoReplyTask(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    恢复
                  </button>
                  <button
                    v-if="!isTaskRunning(t.status)"
                    class="btn btn-ghost btn-xs"
                    :disabled="Boolean(taskActionBusyId)"
                    @click="deleteAutoReplyTask(t.id)"
                  >
                    删除
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
    </template>

    <!-- Tab 2: AI 企业知识库 (FAQ) -->
    <AutoReplyKbSection
      v-else
      @update:enabled-count="(n) => (enabledKbCount = n)"
    />

    <TargetPickerModal
      :open="showGroupPicker"
      title="选择附加自动答疑的群组（仅限群聊，支持多号）"
      groups-only
      :initial-targets="groupTargets"
      @close="showGroupPicker = false"
      @confirm="onConfirmGroupTargets"
    />

    <!-- 未命中私信盲区雷达弹窗 -->
    <div
      v-if="unmatchedOpen"
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-xs"
      @click.self="unmatchedOpen = false"
    >
      <div class="card flex max-h-[84vh] w-full max-w-3xl flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div>
            <h4 class="text-sm font-semibold text-[var(--ink)]">
              未命中私信盲区雷达（{{ unmatchedItems.length }} 类高频问题 · 累计 {{ unmatchedTotalHits }} 次未命中）
            </h4>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              自动归并 7×24 私聊监听中未命中任何规则的真实客户提问（已过滤纯符号/单字噪音），可一键转建回复规则或补入知识库。
            </p>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="unmatchedLoading"
              @click="loadUnmatchedRadar(false)"
            >
              <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': unmatchedLoading }" />
              刷新
            </button>
            <button
              v-if="unmatchedItems.length > 0"
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="unmatchedClearing"
              @click="clearAllUnmatched"
            >
              <Trash2 class="h-3.5 w-3.5" />
              清空全部
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="unmatchedOpen = false">
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div class="flex-1 divide-y divide-[var(--line-subtle)] overflow-y-auto px-5 py-2">
          <div v-if="unmatchedLoading && unmatchedItems.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
            正在分析未命中盲区提问…
          </div>
          <div v-else-if="unmatchedItems.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
            当前暂无未命中规则的私信盲区问题，规则覆盖率表现良好。
          </div>
          <div
            v-for="item in unmatchedItems"
            :key="item.norm_key"
            class="space-y-2 py-3 text-xs"
          >
            <div class="flex flex-wrap items-start justify-between gap-3">
              <div class="min-w-0 flex-1 space-y-1">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="badge badge-amber tabular-nums">未命中 {{ item.hit_count }} 次</span>
                  <span v-if="item.last_account_label" class="badge badge-gray">
                    接待号: {{ item.last_account_label }}
                  </span>
                  <span v-if="item.last_sender" class="text-[11px] text-[var(--muted)]">
                    最近提问人: {{ item.last_sender }}
                  </span>
                  <span class="tabular-nums text-[11px] text-[var(--muted)]">
                    · {{ item.last_seen_at }}
                  </span>
                </div>
                <p class="whitespace-pre-wrap break-words font-medium text-[var(--ink)]">
                  {{ item.sample_text }}
                </p>
              </div>
              <div class="flex shrink-0 flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-primary btn-xs"
                  @click="convertUnmatchedToRule(item)"
                >
                  <Plus class="h-3 w-3" />
                  转建回复规则
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  @click="startQuickKbFromUnmatched(item)"
                >
                  <BookOpen class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                  {{ kbDraftNormKey === item.norm_key ? '收起' : '存入知识库' }}
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-[var(--muted)]"
                  title="忽略并移除此条记录"
                  @click="dismissUnmatchedItem(item.norm_key)"
                >
                  忽略
                </button>
              </div>
            </div>

            <div
              v-if="kbDraftNormKey === item.norm_key"
              class="space-y-2 rounded-[7px] bg-[var(--surface-alt)] p-2.5"
            >
              <textarea
                v-model="kbAnswerDraft"
                rows="2"
                maxlength="1200"
                class="textarea w-full !bg-[var(--surface)] text-xs"
                placeholder="输入该问题的标准解答（保存后将实时赋能 AI 自动回复与收件箱 AI 拟稿），或点击下方「AI 拟答」自动生成…"
              ></textarea>
              <div class="flex flex-wrap items-center justify-between gap-2">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="Boolean(draftingKbAiNormKey) || savingKbFromRadar"
                  title="结合现有企业知识库上下文，由 AI 大模型自动拟定一段标准 FAQ 解答草稿"
                  @click="draftKbAnswerWithAi(item)"
                >
                  <Sparkles
                    class="h-3 w-3 text-violet-500"
                    :class="{ 'animate-spin': draftingKbAiNormKey === item.norm_key }"
                  />
                  {{ draftingKbAiNormKey === item.norm_key ? 'AI 拟答中…' : 'AI 结合知识库拟答' }}
                </button>
                <button
                  type="button"
                  class="btn btn-primary btn-xs shrink-0"
                  :disabled="savingKbFromRadar || !kbAnswerDraft.trim()"
                  @click="saveQuickKbFromUnmatched(item)"
                >
                  {{ savingKbFromRadar ? '入库中…' : '确认存入知识库' }}
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
