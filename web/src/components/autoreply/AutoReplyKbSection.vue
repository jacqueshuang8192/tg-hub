<script setup lang="ts">
/**
 * AI 企业知识库 / FAQ 管理与检索模拟器子视图。
 *
 * 支持知识条目 CRUD、常驻核心背景标记、JSON/Markdown 批量导入、JSON 导出以及
 * 在线关键词召回 + 大模型模拟最终回复测试；变更后自动同步最新启用条目数给父级页签徽标。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import {
  AlertTriangle,
  ArrowRightLeft,
  BookOpen,
  Copy,
  Download,
  FileUp,
  Pencil,
  Plus,
  Power,
  Search,
  Sparkles,
  Tag,
  Trash2,
  Upload,
  X,
} from 'lucide-vue-next'
import { api, type KnowledgeBaseEntry } from '../../api/client'
import { useEscapeKey } from '../../composables/useEscapeKey'
import { askConfirm, refreshAutoReplyRules, store, toast } from '../../stores/app'

const emit = defineEmits<{ (e: 'update:enabled-count', count: number): void }>()

const kbEntries = ref<KnowledgeBaseEntry[]>([])
const kbLoading = ref(false)
let kbLoadSeq = 0
const kbEditingId = ref<string | null>(null)
const kbTitle = ref('')
const kbCategory = ref('产品与定价')
const kbPriority = ref(10)
const kbKeywordsText = ref('')
const kbContent = ref('')
const kbAlwaysInclude = ref(false)
const kbEnabled = ref(true)
const kbSaving = ref(false)
const kbBusyId = ref('')
const kbBatchToggling = ref(false)
const kbBatchDeleting = ref(false)
const selectedKbIds = ref<string[]>([])
const kbSearch = ref('')
const kbStatusFilter = ref<'all' | 'enabled' | 'always' | 'disabled' | 'dead' | 'conflict' | 'duplicate'>('all')
const kbCategoryFilter = ref('')
const canEditKb = computed(
  () => store.role === 'admin' || (store.role === 'operator' && store.allowedTags.length === 0),
)

// 知识库分类治理弹窗状态
const showKbCatModal = ref(false)
const kbCatAction = ref<'rename' | 'delete'>('rename')
const kbCatSource = ref('')
const kbCatTarget = ref('')
const kbCatBusy = ref(false)

// 知识库批量导入弹窗状态
const showKbImportModal = ref(false)
const kbImportText = ref('')
const kbImportCategory = ref('产品与定价')
const kbImporting = ref(false)
const kbAiExtracting = ref(false)
const kbImportFileInput = ref<HTMLInputElement | null>(null)
const isKbMutationBusy = computed(
  () =>
    kbSaving.value ||
    Boolean(kbBusyId.value) ||
    kbBatchToggling.value ||
    kbBatchDeleting.value ||
    kbCatBusy.value ||
    kbImporting.value ||
    kbAiExtracting.value,
)
useEscapeKey(
  () => showKbImportModal.value || showKbCatModal.value,
  () => {
    if (showKbCatModal.value && !kbCatBusy.value) showKbCatModal.value = false
    else if (showKbImportModal.value && !kbImporting.value && !kbAiExtracting.value) {
      showKbImportModal.value = false
    }
  },
)

// 知识库在线匹配模拟器状态
const kbTestQuery = ref('')
const kbTestCategories = ref<string[]>([])
const kbTestWithAi = ref(false)
const kbTestPrompt = ref('')
const kbTesting = ref(false)
let kbTestSeq = 0
let isUnmounted = false
const kbTestResult = ref<{
  matched: KnowledgeBaseEntry[]
  context: string
  ai_reply: string | null
} | null>(null)

onBeforeUnmount(() => {
  isUnmounted = true
  kbLoadSeq += 1
  kbTestSeq += 1
})

function toggleKbTestCategory(cat: string) {
  if (kbTestCategories.value.includes(cat)) {
    kbTestCategories.value = kbTestCategories.value.filter((c) => c !== cat)
  } else {
    kbTestCategories.value = [...kbTestCategories.value, cat]
  }
}

const enabledKbCount = computed(() => kbEntries.value.filter((k) => k.enabled).length)

/**
 * 知识库召回健康体检：
 * 1) `deadEntryIds`：已启用、非常驻核心背景、但未配置任何检索关键词的「孤岛死条目」（永远无法被客户提问召回）；
 * 2) `conflictKwsById`：多条启用中的非常驻条目复用了完全相同的归一化检索词，易导致口径混答或挤占 6 条召回槽位。
 */
const kbRecallHealth = computed(() => {
  const deadEntryIds = new Set<string>()
  const kwOwners = new Map<string, { display: string; ids: string[] }>()
  for (const k of kbEntries.value) {
    if (!k.enabled || k.always_include) continue
    const cleanKws = (k.keywords || []).map((s) => s.trim()).filter(Boolean)
    if (cleanKws.length === 0) {
      deadEntryIds.add(k.id)
      continue
    }
    const seenInSelf = new Set<string>()
    for (const kw of cleanKws) {
      const norm = kw.toLowerCase()
      if (!seenInSelf.add(norm)) continue
      const bucket = kwOwners.get(norm)
      if (bucket) bucket.ids.push(k.id)
      else kwOwners.set(norm, { display: kw, ids: [k.id] })
    }
  }
  const conflictKwsById = new Map<string, string[]>()
  for (const { display, ids } of kwOwners.values()) {
    if (ids.length < 2) continue
    for (const id of ids) {
      const arr = conflictKwsById.get(id)
      if (arr) arr.push(display)
      else conflictKwsById.set(id, [display])
    }
  }
  // 3) 重复标题或雷同正文检测（防止多人从客服对话反复「存FAQ」导致重复条目稀释召回质量）
  const titleOwners = new Map<string, { id: string; title: string }[]>()
  const contentOwners = new Map<string, { id: string; title: string }[]>()
  for (const k of kbEntries.value) {
    if (!k.enabled) continue
    const normTitle = (k.title || '').trim().replace(/\s+/g, ' ').toLowerCase()
    if (normTitle.length >= 2) {
      const arr = titleOwners.get(normTitle) || []
      arr.push({ id: k.id, title: k.title })
      titleOwners.set(normTitle, arr)
    }
    const normBody = (k.content || '')
      .replace(/[\s\p{P}\p{S}]+/gu, '')
      .toLowerCase()
      .slice(0, 120)
    if (normBody.length >= 20) {
      const arr = contentOwners.get(normBody) || []
      arr.push({ id: k.id, title: k.title })
      contentOwners.set(normBody, arr)
    }
  }
  const duplicateReasonById = new Map<string, string>()
  for (const group of titleOwners.values()) {
    if (group.length < 2) continue
    for (const item of group) {
      const peer = group.find((x) => x.id !== item.id)
      if (peer) duplicateReasonById.set(item.id, `与「${peer.title}」标题重复`)
    }
  }
  for (const group of contentOwners.values()) {
    if (group.length < 2) continue
    for (const item of group) {
      if (duplicateReasonById.has(item.id)) continue
      const peer = group.find((x) => x.id !== item.id)
      if (peer) duplicateReasonById.set(item.id, `与「${peer.title}」正文高度雷同`)
    }
  }
  return {
    deadEntryIds,
    deadCount: deadEntryIds.size,
    conflictKwsById,
    conflictCount: conflictKwsById.size,
    duplicateReasonById,
    duplicateCount: duplicateReasonById.size,
  }
})

async function promoteDeadKbEntriesToAlwaysInclude() {
  if (!canEditKb.value || isKbMutationBusy.value) return
  const targets = kbEntries.value.filter((k) => kbRecallHealth.value.deadEntryIds.has(k.id))
  if (targets.length === 0) return
  const ok = await askConfirm({
    title: `将 ${targets.length} 条无词条目转为常驻背景`,
    message: `这 ${targets.length} 条已启用知识未填写触发关键词。转为「常驻核心背景」后，每次 AI 回复都会携带它们（若条目较多建议仅挑选核心背景，其余补充关键词）。确认转换？`,
    confirmText: '确认转为常驻',
  })
  if (!ok || isUnmounted) return
  kbSaving.value = true
  try {
    let updated = 0
    for (const entry of targets) {
      await api.saveKb({
        id: entry.id,
        title: entry.title,
        category: entry.category,
        keywords: entry.keywords,
        content: entry.content,
        always_include: true,
        enabled: entry.enabled,
        priority: entry.priority,
      })
      updated += 1
    }
    if (isUnmounted) return
    if (kbStatusFilter.value === 'dead') kbStatusFilter.value = 'all'
    await loadKbEntries(true)
    toast(`已将 ${updated} 条无关键词条目设为常驻核心背景`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量转换失败', 'error')
  } finally {
    if (!isUnmounted) kbSaving.value = false
  }
}

const kbCategoriesWithCounts = computed(() => {
  const m = new Map<string, number>()
  for (const k of kbEntries.value) {
    const c = (k.category || '').trim()
    if (c) m.set(c, (m.get(c) || 0) + 1)
  }
  return Array.from(m.entries())
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([category, count]) => ({ category, count }))
})

const filteredKbEntries = computed(() => {
  const q = kbSearch.value.trim().toLowerCase()
  return kbEntries.value.filter((k) => {
    if (kbStatusFilter.value === 'enabled' && !k.enabled) return false
    if (kbStatusFilter.value === 'disabled' && k.enabled) return false
    if (kbStatusFilter.value === 'always' && !k.always_include) return false
    if (kbStatusFilter.value === 'dead' && !kbRecallHealth.value.deadEntryIds.has(k.id)) return false
    if (kbStatusFilter.value === 'conflict' && !kbRecallHealth.value.conflictKwsById.has(k.id)) return false
    if (kbStatusFilter.value === 'duplicate' && !kbRecallHealth.value.duplicateReasonById.has(k.id)) return false
    if (kbCategoryFilter.value && (k.category || '').trim() !== kbCategoryFilter.value) return false
    if (!q) return true
    return (
      k.title.toLowerCase().includes(q) ||
      (k.category || '').toLowerCase().includes(q) ||
      k.content.toLowerCase().includes(q) ||
      (k.keywords || []).some((kw) => kw.toLowerCase().includes(q))
    )
  })
})

const enabledVisibleKb = computed(() => filteredKbEntries.value.filter((k) => k.enabled))
const disabledVisibleKb = computed(() => filteredKbEntries.value.filter((k) => !k.enabled))
const selectedKbIdSet = computed(() => new Set(selectedKbIds.value))
const visibleSelectedKbEntries = computed(() =>
  filteredKbEntries.value.filter((k) => selectedKbIdSet.value.has(k.id)),
)
const allVisibleKbSelected = computed(
  () =>
    filteredKbEntries.value.length > 0 &&
    filteredKbEntries.value.every((k) => selectedKbIdSet.value.has(k.id)),
)
const hasKbFilters = computed(
  () => Boolean(kbSearch.value.trim() || kbStatusFilter.value !== 'all' || kbCategoryFilter.value),
)

function toggleSelectKb(id: string) {
  if (selectedKbIdSet.value.has(id)) {
    selectedKbIds.value = selectedKbIds.value.filter((x) => x !== id)
  } else {
    selectedKbIds.value = [...selectedKbIds.value, id]
  }
}

function toggleSelectAllVisibleKb() {
  const visIds = filteredKbEntries.value.map((k) => k.id)
  if (visIds.length === 0) return
  if (allVisibleKbSelected.value) {
    const visSet = new Set(visIds)
    selectedKbIds.value = selectedKbIds.value.filter((x) => !visSet.has(x))
  } else {
    selectedKbIds.value = Array.from(new Set([...selectedKbIds.value, ...visIds]))
  }
}

async function batchToggleSelectedKb(enable: boolean) {
  if (!canEditKb.value || isKbMutationBusy.value) return
  const ids = visibleSelectedKbEntries.value
    .filter((k) => k.enabled !== enable)
    .map((k) => k.id)
  if (ids.length === 0) {
    return toast(enable ? '所选条目均已处于启用状态' : '所选条目均已处于停用状态', 'info')
  }
  kbBatchToggling.value = true
  try {
    const res = await api.batchToggleKb(enable, ids)
    if (isUnmounted) return
    await loadKbEntries(true)
    toast(
      `已${enable ? '启用' : '停用'} ${res.updated} 条所选知识库条目`,
      res.updated > 0 ? 'success' : 'info',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量切换状态失败', 'error')
  } finally {
    if (!isUnmounted) kbBatchToggling.value = false
  }
}

async function batchDeleteSelectedKb() {
  if (!canEditKb.value || isKbMutationBusy.value) return
  const targets = visibleSelectedKbEntries.value
  if (targets.length === 0) return
  kbBatchDeleting.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${targets.length} 条知识库条目`,
      message: `确定永久删除已勾选的 ${targets.length} 条企业知识库条目？删除后 AI 自动回复与统一收件箱草稿将不再引用这些知识。`,
      confirmText: `确认删除 (${targets.length})`,
      danger: true,
    })
    if (!ok || isUnmounted) return
    const ids = targets.map((k) => k.id)
    const res = await api.batchDeleteKb(ids)
    if (isUnmounted) return
    if (kbEditingId.value && ids.includes(kbEditingId.value)) resetKbForm()
    selectedKbIds.value = selectedKbIds.value.filter((id) => !ids.includes(id))
    await loadKbEntries(true)
    toast(`已批量删除 ${res.deleted} 条知识库条目`, res.deleted > 0 ? 'success' : 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除知识库失败', 'error')
  } finally {
    if (!isUnmounted) kbBatchDeleting.value = false
  }
}

/** 知识库分类治理跨模块实时引用预览（哪些自动回复规则 / 托管 Bot 绑定了该分类白名单） */
const kbCatSourceRefs = computed(() => {
  const src = kbCatSource.value.trim().toLowerCase()
  if (!src) return { rules: [] as string[], bots: [] as string[] }
  const rules: string[] = []
  for (const r of store.autoReplyRules) {
    if ((r.kb_categories || []).some((c) => c.trim().toLowerCase() === src)) {
      rules.push(r.name || r.id)
    }
  }
  const bots: string[] = []
  for (const b of store.managedBots) {
    if ((b.kb_categories || []).some((c) => c.trim().toLowerCase() === src)) {
      bots.push(b.username ? `@${b.username}` : b.name)
    }
  }
  return { rules, bots }
})

/** 批量导入文本实时预检（识别 JSON 数组/包装对象与 Markdown ## FAQ 分段条数，提前提示语法异常） */
const kbImportPreview = computed(() => {
  const raw = kbImportText.value.trim().replace(/^\uFEFF/, '').trim()
  if (!raw) return null
  let candidate = raw
  if (candidate.startsWith('```')) {
    const lines = candidate.split(/\r?\n/)
    const first = (lines[0] || '').trim().toLowerCase()
    const last = (lines[lines.length - 1] || '').trim()
    if ((first === '```' || first === '```json') && last === '```') {
      candidate = lines.slice(1, -1).join('\n').trim()
    }
  }
  if (candidate.startsWith('[') || candidate.startsWith('{')) {
    try {
      const parsed = JSON.parse(candidate)
      const arr = Array.isArray(parsed)
        ? parsed
        : parsed && typeof parsed === 'object'
          ? parsed.entries || parsed.items || parsed.kb || parsed.data
          : null
      if (!Array.isArray(arr)) {
        return { mode: 'json' as const, count: 0, error: 'JSON 对象需包含 entries / items / kb 数组字段' }
      }
      const valid = arr.filter(
        (x: any) => x && typeof x.title === 'string' && x.title.trim() && typeof x.content === 'string' && x.content.trim(),
      ).length
      return { mode: 'json' as const, count: Math.min(200, valid), total: arr.length, error: '' }
    } catch (e: any) {
      return { mode: 'json' as const, count: 0, error: `JSON 语法错误：${e?.message || '请检查括号与逗号'}` }
    }
  }
  let inFence = false
  let curHasTitle = false
  let curBodyLen = 0
  let count = 0
  const flush = () => {
    if (curHasTitle && curBodyLen > 0) count += 1
    curHasTitle = false
    curBodyLen = 0
  }
  for (const line of raw.split(/\r?\n/)) {
    const l = line.trim()
    if (l.startsWith('```')) {
      inFence = !inFence
      if (curHasTitle) curBodyLen += 1
      continue
    }
    if (!inFence && /^#{1,3}\s+\S/.test(l)) {
      flush()
      curHasTitle = true
      continue
    }
    if (!curHasTitle) continue
    if (!inFence && /^(?:分类|关键词|category|keywords)[:：]/i.test(l)) continue
    if (l) curBodyLen += l.length
  }
  flush()
  return { mode: 'markdown' as const, count: Math.min(200, count), error: count === 0 ? '未检测到 `## 标题` + 正文段落' : '' }
})

function openKbCatModal(presetCategory?: string) {
  const firstCat = presetCategory || kbCategoryFilter.value || kbCategoriesWithCounts.value[0]?.category || ''
  kbCatAction.value = 'rename'
  kbCatSource.value = firstCat
  kbCatTarget.value = ''
  showKbCatModal.value = true
  if (store.role !== 'support' && store.managedBots.length === 0) {
    api
      .listBots()
      .then((res) => {
        if (!isUnmounted && res?.bots) store.managedBots = res.bots
      })
      .catch(() => {})
  }
}

async function submitKbCatManage() {
  if (!canEditKb.value || isKbMutationBusy.value) return
  const from = kbCatSource.value.trim()
  if (!from) return toast('请先选择要操作的原分类', 'error')
  const to = kbCatTarget.value.trim()
  if (kbCatAction.value === 'rename') {
    if (!to) return toast('请输入改名或合并后的目标分类名称', 'error')
    if (to === from) return toast('目标分类与原分类相同，无需修改', 'error')
  }
  kbCatBusy.value = true
  try {
    if (kbCatAction.value !== 'rename') {
      const ok = await askConfirm({
        title: `清空知识库分类「${from}」`,
        message: `确定清空该分类下所有条目的分类标签？知识条目的标题、关键词与正文将被完整保留。`,
        confirmText: '确认清空分类',
        danger: true,
      })
      if (!ok || isUnmounted) return
    }
    const res = await api.manageKbCategory({
      action: kbCatAction.value,
      from_category: from,
      to_category: kbCatAction.value === 'rename' ? to : '',
    })
    if (isUnmounted) return
    if (kbCategoryFilter.value && kbCategoryFilter.value.toLowerCase() === from.toLowerCase()) {
      kbCategoryFilter.value = kbCatAction.value === 'rename' ? res.to_category : ''
    }
    if (kbTestCategories.value.length > 0) {
      const nextCats: string[] = []
      const seenLower = new Set<string>()
      for (const c of kbTestCategories.value) {
        const mapped =
          c.toLowerCase() === from.toLowerCase()
            ? kbCatAction.value === 'rename'
              ? res.to_category
              : ''
            : c
        if (mapped && !seenLower.has(mapped.toLowerCase())) {
          seenLower.add(mapped.toLowerCase())
          nextCats.push(mapped)
        }
      }
      kbTestCategories.value = nextCats
    }
    showKbCatModal.value = false
    const updatedRules = res.updated_rules || 0
    const updatedBots = res.updated_bots || 0
    const postLoads: Promise<unknown>[] = [loadKbEntries(true)]
    if (updatedRules > 0) postLoads.push(refreshAutoReplyRules().catch(() => {}))
    if (updatedBots > 0 && store.role !== 'support') {
      postLoads.push(
        api
          .listBots()
          .then((r) => {
            if (!isUnmounted) store.managedBots = r.bots || []
          })
          .catch(() => {}),
      )
    }
    await Promise.all(postLoads)
    if (isUnmounted) return
    const linkedParts: string[] = []
    if (updatedRules > 0) linkedParts.push(`${updatedRules} 条自动回复规则`)
    if (updatedBots > 0) linkedParts.push(`${updatedBots} 个 Bot`)
    const linkedSuffix = linkedParts.length > 0 ? `，同步更新 ${linkedParts.join('、')}` : ''
    toast(
      kbCatAction.value === 'rename'
        ? `已将「${res.from_category}」统一为「${res.to_category}」（更新 ${res.updated} 条条目${linkedSuffix}）`
        : `已清空 ${res.updated} 条条目的分类「${res.from_category}」${linkedSuffix ? `（${linkedSuffix.slice(1)}）` : ''}`,
      res.updated > 0 || updatedRules > 0 || updatedBots > 0 ? 'success' : 'info',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '知识库分类治理失败', 'error')
  } finally {
    if (!isUnmounted) kbCatBusy.value = false
  }
}

function resetKbFilters() {
  kbSearch.value = ''
  kbStatusFilter.value = 'all'
  kbCategoryFilter.value = ''
}

async function batchToggleVisibleKb(enable: boolean) {
  if (!canEditKb.value || isKbMutationBusy.value) return
  const targets = enable ? disabledVisibleKb.value : enabledVisibleKb.value
  if (targets.length === 0) return
  kbBatchToggling.value = true
  try {
    const ok = await askConfirm({
      title: enable ? `批量启用 ${targets.length} 条知识库条目` : `批量停用 ${targets.length} 条知识库条目`,
      message: enable
        ? `确定立即启用当前${hasKbFilters.value ? '筛选范围内的' : '全部已停用的'} ${targets.length} 条企业知识库条目？AI 自动回复与收件箱草稿将即时召回生效。`
        : `确定立即停用当前${hasKbFilters.value ? '筛选范围内的' : '全部启用中的'} ${targets.length} 条企业知识库条目？（适用于活动下线或口径修订期间，可随时一键恢复）`,
      confirmText: enable ? '确认全部启用' : '确认全部停用',
      danger: !enable,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchToggleKb(
      enable,
      hasKbFilters.value ? targets.map((k) => k.id) : [],
    )
    if (isUnmounted) return
    await loadKbEntries(true)
    toast(
      `已${enable ? '启用' : '停用'} ${res.updated} 条知识库条目`,
      res.updated > 0 ? 'success' : 'info',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量切换知识库状态失败', 'error')
  } finally {
    if (!isUnmounted) kbBatchToggling.value = false
  }
}

async function loadKbEntries(silent = false) {
  const seq = ++kbLoadSeq
  kbLoading.value = true
  try {
    const list = await api.listKb()
    if (isUnmounted || seq !== kbLoadSeq) return
    kbEntries.value = list
    const liveIds = new Set(list.map((k) => k.id))
    selectedKbIds.value = selectedKbIds.value.filter((id) => liveIds.has(id))
    if (kbEditingId.value && !liveIds.has(kbEditingId.value)) {
      kbEditingId.value = null
    }
    if (
      kbCategoryFilter.value &&
      !list.some((k) => (k.category || '').trim() === kbCategoryFilter.value)
    ) {
      kbCategoryFilter.value = ''
    }
    if (kbTestCategories.value.length > 0) {
      const liveCats = new Set(list.map((k) => (k.category || '').trim()).filter(Boolean))
      const pruned = kbTestCategories.value.filter((c) => liveCats.has(c))
      if (pruned.length !== kbTestCategories.value.length) {
        kbTestCategories.value = pruned
      }
    }
    emit('update:enabled-count', enabledKbCount.value)
  } catch (e: any) {
    if (!isUnmounted && seq === kbLoadSeq && !silent) toast(e?.message || '加载知识库失败', 'error')
  } finally {
    if (!isUnmounted && seq === kbLoadSeq) kbLoading.value = false
  }
}

onMounted(() => {
  loadKbEntries(true)
})

function resetKbForm() {
  kbEditingId.value = null
  kbTitle.value = ''
  kbCategory.value = '产品与定价'
  kbPriority.value = 10
  kbKeywordsText.value = ''
  kbContent.value = ''
  kbAlwaysInclude.value = false
  kbEnabled.value = true
}

function editKbEntry(entry: KnowledgeBaseEntry) {
  kbEditingId.value = entry.id
  kbTitle.value = entry.title
  kbCategory.value = entry.category || ''
  kbPriority.value = entry.priority
  kbKeywordsText.value = (entry.keywords || []).join('\n')
  kbContent.value = entry.content
  kbAlwaysInclude.value = !!entry.always_include
  kbEnabled.value = entry.enabled
}

function cloneKbEntry(entry: KnowledgeBaseEntry) {
  editKbEntry(entry)
  kbEditingId.value = null
  kbTitle.value = `${entry.title} (副本)`.slice(0, 120)
  toast(`已载入知识条目「${entry.title}」的副本，微调后点击添加即可保存`, 'info')
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

async function onLoadKbImportFile(e: Event) {
  const input = e.target as HTMLInputElement
  if (kbImporting.value || kbAiExtracting.value) {
    input.value = ''
    return
  }
  const file = input.files?.[0]
  if (!file) return
  if (file.size > 2 * 1024 * 1024) {
    toast('知识库导入文件请勿超过 2MB', 'error')
    input.value = ''
    return
  }
  try {
    kbImportText.value = await file.text()
    toast(`已载入文件「${file.name}」，核对后点击确认批量导入`, 'info')
  } catch {
    toast('读取导入文件失败', 'error')
  } finally {
    input.value = ''
  }
}

async function submitKbEntry() {
  if (isKbMutationBusy.value) return
  if (!kbTitle.value.trim()) return toast('请填写知识条目标题', 'error')
  if (!kbContent.value.trim()) return toast('请填写标准业务口径或 FAQ 答案内容', 'error')
  const keywords = kbKeywordsText.value
    .split(/[\n,，]+/)
    .map((s) => s.trim())
    .filter(Boolean)
  const rawKbPriority = kbPriority.value as number | string
  const parsedKbPriority =
    rawKbPriority === '' || rawKbPriority === null || rawKbPriority === undefined
      ? 10
      : Number(rawKbPriority)
  const effectiveKbPriority =
    Number.isFinite(parsedKbPriority) && parsedKbPriority >= 1
      ? Math.min(999, Math.floor(parsedKbPriority))
      : 10
  kbSaving.value = true
  const wasEditing = Boolean(kbEditingId.value)
  try {
    await api.saveKb({
      id: kbEditingId.value || undefined,
      title: kbTitle.value.trim(),
      category: kbCategory.value.trim(),
      keywords,
      content: kbContent.value.trim(),
      always_include: kbAlwaysInclude.value,
      enabled: kbEnabled.value,
      priority: effectiveKbPriority,
    })
    if (isUnmounted) return
    toast(wasEditing ? '知识条目已更新（AI 自动回复与收件箱实时生效）' : '知识条目已添加', 'success')
    resetKbForm()
    await loadKbEntries(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存知识条目失败', 'error')
  } finally {
    if (!isUnmounted) kbSaving.value = false
  }
}

async function toggleKbEntry(entry: KnowledgeBaseEntry) {
  if (isKbMutationBusy.value) return
  kbBusyId.value = entry.id
  try {
    await api.saveKb({
      id: entry.id,
      title: entry.title,
      category: entry.category,
      keywords: entry.keywords,
      content: entry.content,
      always_include: entry.always_include,
      enabled: !entry.enabled,
      priority: entry.priority,
    })
    if (isUnmounted) return
    await loadKbEntries(true)
    toast(`知识条目「${entry.title}」已${!entry.enabled ? '启用' : '停用'}`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换失败', 'error')
  } finally {
    if (!isUnmounted) kbBusyId.value = ''
  }
}

async function removeKbEntry(entry: KnowledgeBaseEntry) {
  if (isKbMutationBusy.value) return
  kbBusyId.value = entry.id
  try {
    const ok = await askConfirm({
      title: `删除知识条目「${entry.title}」`,
      message: '删除后 AI 自动回复与统一收件箱 AI 草稿将不再引用该条知识。确认删除？',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteKb(entry.id)
    if (isUnmounted) return
    selectedKbIds.value = selectedKbIds.value.filter((id) => id !== entry.id)
    if (kbEditingId.value === entry.id) resetKbForm()
    await loadKbEntries(true)
    toast('知识条目已删除', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除失败', 'error')
  } finally {
    if (!isUnmounted) kbBusyId.value = ''
  }
}

async function submitKbBulkImport() {
  if (!kbImportText.value.trim() || isKbMutationBusy.value) return
  kbImporting.value = true
  try {
    const res = await api.importKb({
      raw_text: kbImportText.value,
      default_category: kbImportCategory.value.trim(),
    })
    if (isUnmounted) return
    toast(`已批量导入 ${res.imported} 条企业知识库条目`, 'success')
    kbImportText.value = ''
    showKbImportModal.value = false
    await loadKbEntries(true)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量导入知识库失败', 'error')
  } finally {
    if (!isUnmounted) kbImporting.value = false
  }
}

async function runAiExtractKbFromRawDoc() {
  if (kbAiExtracting.value || kbImporting.value) return
  const raw = kbImportText.value.trim()
  if (raw.length < 15) {
    return toast('请先在下方文本框粘贴产品说明、报价表或业务资料（至少 15 字）', 'info')
  }
  kbAiExtracting.value = true
  try {
    const res = await api.aiExtractKb({
      raw_text: raw,
      default_category: kbImportCategory.value.trim(),
      max_count: 10,
    })
    if (isUnmounted) return
    kbImportText.value = JSON.stringify(res.items, null, 2)
    toast(`AI 已拆解提炼 ${res.count} 条结构化 FAQ，核对无误后点击「确认批量导入」即可入库`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || 'AI 拆解文档失败', 'error')
  } finally {
    if (!isUnmounted) kbAiExtracting.value = false
  }
}

function exportKbJson() {
  if (kbEntries.value.length === 0) return toast('当前没有可导出的知识库条目', 'info')
  const payload = kbEntries.value.map((k) => ({
    title: k.title,
    category: k.category,
    keywords: k.keywords,
    content: k.content,
    always_include: k.always_include,
    enabled: k.enabled,
    priority: k.priority,
  }))
  const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-hub-kb-${new Date().toISOString().slice(0, 10).replace(/-/g, '')}.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${payload.length} 条知识库 JSON`, 'success')
}

async function runKbTest() {
  if (kbTesting.value) return
  if (!kbTestQuery.value.trim()) return toast('请输入模拟客户提问内容', 'error')
  const seq = ++kbTestSeq
  kbTesting.value = true
  try {
    const res = await api.testKb({
      query: kbTestQuery.value.trim(),
      with_ai: kbTestWithAi.value,
      rule_prompt: kbTestPrompt.value.trim() || undefined,
      categories: kbTestCategories.value.length > 0 ? kbTestCategories.value : undefined,
    })
    if (!isUnmounted && seq === kbTestSeq) kbTestResult.value = res
  } catch (e: any) {
    if (!isUnmounted && seq === kbTestSeq) toast(e?.message || '模拟匹配失败', 'error')
  } finally {
    if (!isUnmounted && seq === kbTestSeq) kbTesting.value = false
  }
}
</script>

<template>
  <div>
    <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
      <!-- 左 7 列：知识库条目管理 -->
      <div class="space-y-3.5 xl:col-span-7">
        <div v-if="canEditKb" class="card space-y-3.5 p-5">
          <div class="flex items-center justify-between gap-2">
            <div class="flex items-center gap-2">
              <BookOpen class="h-4.5 w-4.5 text-[var(--accent)]" />
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
                {{ kbEditingId ? '编辑企业知识条目' : '新增企业知识库 / FAQ 条目' }}
              </h3>
            </div>
            <button v-if="kbEditingId" type="button" class="btn btn-xs" @click="resetKbForm">
              取消编辑
            </button>
          </div>

          <div class="grid grid-cols-1 gap-3 sm:grid-cols-12">
            <div class="sm:col-span-5">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">知识标题</label>
              <input v-model="kbTitle" class="input" placeholder="例如：2026 套餐价格与支付方式" />
            </div>
            <div class="sm:col-span-4">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">分类标签</label>
              <input v-model="kbCategory" class="input" placeholder="如：产品与定价 / 售后 / 品牌口径" />
            </div>
            <div class="sm:col-span-3">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">优先级（小优先）</label>
              <input v-model.number="kbPriority" type="number" min="1" max="999" class="input tabular-nums" />
            </div>
          </div>

          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              命中检索关键词（每行或逗号分隔，客户消息含任一词即召回该知识）
            </label>
            <textarea
              v-model="kbKeywordsText"
              rows="2"
              class="textarea mono text-xs"
              placeholder="价格, 报价, 套餐, USDT, 多少钱, price, pricing"
            ></textarea>
          </div>

          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              标准业务口径 / FAQ 知识正文（自动注入大模型 System Prompt，严防 AI 编造价格与政策）
            </label>
            <textarea
              v-model="kbContent"
              rows="4"
              class="textarea text-xs"
              placeholder="基础版 29U/月（最多 10 号），专业版 79U/月（不限账号 + AI 客服）；仅支持 USDT-TRC20 与支付宝，下单后 5 分钟内人工开通。"
            ></textarea>
          </div>

          <div class="flex flex-wrap items-center justify-between gap-3">
            <div class="flex flex-wrap items-center gap-4 text-xs">
              <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink)]">
                <input v-model="kbAlwaysInclude" type="checkbox" />
                <span>常驻核心背景（每次 AI 回复均强制携带）</span>
              </label>
              <label class="flex cursor-pointer items-center gap-1.5 text-[var(--ink-secondary)]">
                <input v-model="kbEnabled" type="checkbox" />
                <span>启用</span>
              </label>
            </div>
            <button type="button" class="btn btn-primary btn-sm" :disabled="isKbMutationBusy" @click="submitKbEntry">
              <Plus class="h-3.5 w-3.5" />
              {{ kbSaving ? '保存中…' : kbEditingId ? '保存知识条目' : '添加知识条目' }}
            </button>
          </div>
        </div>

        <div class="card space-y-3 p-5">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <h3 class="text-[14px] font-semibold text-[var(--ink)]">
              已收录知识库条目
              <span class="tabular-nums text-xs font-normal text-[var(--muted)]">
                （启用 {{ enabledKbCount }} / 共 {{ kbEntries.length }} 条）
              </span>
            </h3>
            <div class="flex flex-wrap items-center gap-1.5">
              <span v-if="!canEditKb" class="badge badge-gray">只读查阅 · 全局知识库维护需全局运营/管理员</span>
              <button
                v-if="canEditKb && enabledVisibleKb.length > 0"
                type="button"
                class="btn btn-xs"
                :disabled="isKbMutationBusy"
                title="一键停用当前筛选范围内的全部启用知识条目"
                @click="batchToggleVisibleKb(false)"
              >
                <Power class="h-3 w-3 text-amber-600 dark:text-amber-400" />
                全部停用 ({{ enabledVisibleKb.length }})
              </button>
              <button
                v-if="canEditKb && disabledVisibleKb.length > 0"
                type="button"
                class="btn btn-xs"
                :disabled="isKbMutationBusy"
                title="一键启用当前筛选范围内的全部停用知识条目"
                @click="batchToggleVisibleKb(true)"
              >
                <Power class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                全部启用 ({{ disabledVisibleKb.length }})
              </button>
              <button
                v-if="canEditKb"
                type="button"
                class="btn btn-xs"
                :disabled="isKbMutationBusy"
                @click="showKbImportModal = true"
              >
                <Upload class="h-3 w-3" />
                批量导入 (JSON/MD)
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="kbEntries.length === 0"
                @click="exportKbJson"
              >
                <Download class="h-3 w-3" />
                导出 JSON
              </button>
            </div>
          </div>
          <!-- 知识库召回健康体检警示条（无异常时零噪音隐藏） -->
          <div
            v-if="kbRecallHealth.deadCount > 0 || kbRecallHealth.conflictCount > 0 || kbRecallHealth.duplicateCount > 0"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-xs text-amber-900 dark:text-amber-200"
          >
            <div class="flex flex-wrap items-center gap-2">
              <AlertTriangle class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
              <span class="font-medium">知识库召回体检：</span>
              <button
                v-if="kbRecallHealth.deadCount > 0"
                type="button"
                class="cursor-pointer rounded bg-rose-500/15 px-2 py-0.5 text-[11px] font-semibold text-rose-700 hover:bg-rose-500/25 dark:text-rose-200"
                @click="kbStatusFilter = kbStatusFilter === 'dead' ? 'all' : 'dead'"
              >
                {{ kbRecallHealth.deadCount }} 条无检索词（无法被召回）
              </button>
              <button
                v-if="kbRecallHealth.conflictCount > 0"
                type="button"
                class="cursor-pointer rounded bg-amber-500/20 px-2 py-0.5 text-[11px] font-semibold hover:bg-amber-500/30"
                @click="kbStatusFilter = kbStatusFilter === 'conflict' ? 'all' : 'conflict'"
              >
                {{ kbRecallHealth.conflictCount }} 条存在跨条目重词冲突
              </button>
              <button
                v-if="kbRecallHealth.duplicateCount > 0"
                type="button"
                class="cursor-pointer rounded bg-violet-500/20 px-2 py-0.5 text-[11px] font-semibold text-violet-800 hover:bg-violet-500/30 dark:text-violet-200"
                @click="kbStatusFilter = kbStatusFilter === 'duplicate' ? 'all' : 'duplicate'"
              >
                {{ kbRecallHealth.duplicateCount }} 条疑似重复 FAQ
              </button>
            </div>
            <button
              v-if="canEditKb && kbRecallHealth.deadCount > 0"
              type="button"
              class="btn btn-xs"
              :disabled="isKbMutationBusy"
              title="将无关键词的启用条目一键转为「常驻核心背景」"
              @click="promoteDeadKbEntriesToAlwaysInclude"
            >
              一键设为常驻 ({{ kbRecallHealth.deadCount }})
            </button>
          </div>

          <!-- 知识库搜索、状态分段与分类筛选栏 -->
          <div v-if="kbEntries.length > 0" class="space-y-2 text-xs">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="segmented">
                <button
                  v-for="tab in [
                    { k: 'all', l: '全部' },
                    { k: 'enabled', l: '已启用' },
                    { k: 'always', l: '常驻必带' },
                    { k: 'disabled', l: '已停用' },
                    ...(kbRecallHealth.deadCount > 0 ? [{ k: 'dead', l: `无词 (${kbRecallHealth.deadCount})` }] : []),
                    ...(kbRecallHealth.conflictCount > 0 ? [{ k: 'conflict', l: `重词 (${kbRecallHealth.conflictCount})` }] : []),
                    ...(kbRecallHealth.duplicateCount > 0 ? [{ k: 'duplicate', l: `重复 (${kbRecallHealth.duplicateCount})` }] : []),
                  ]"
                  :key="tab.k"
                  type="button"
                  class="segmented-btn !px-2.5 !py-0.5 !text-[11px]"
                  :class="{ 'segmented-btn-active': kbStatusFilter === tab.k }"
                  @click="kbStatusFilter = tab.k as any"
                >
                  {{ tab.l }}
                </button>
              </div>
              <div class="flex items-center gap-1.5">
                <div class="relative w-56 max-w-full">
                  <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
                  <input
                    v-model="kbSearch"
                    class="input !py-1 !pl-8 !pr-7 !text-xs"
                    placeholder="搜标题 / 分类 / 关键词 / 正文…"
                  />
                  <button
                    v-if="kbSearch"
                    type="button"
                    class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
                    title="清除搜索词"
                    @click="kbSearch = ''"
                  >
                    <X class="h-3.5 w-3.5" />
                  </button>
                </div>
                <button v-if="hasKbFilters" type="button" class="btn btn-ghost btn-xs" @click="resetKbFilters">
                  重置
                </button>
              </div>
            </div>
            <div v-if="kbCategoriesWithCounts.length > 0" class="flex flex-wrap items-center gap-1.5">
              <span class="text-[11px] font-medium text-[var(--muted)]">分类：</span>
              <button
                type="button"
                class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11px] font-medium transition-colors"
                :class="
                  kbCategoryFilter === ''
                    ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                    : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
                "
                @click="kbCategoryFilter = ''"
              >
                全部
              </button>
              <button
                v-for="c in kbCategoriesWithCounts"
                :key="c.category"
                type="button"
                class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11px] font-medium transition-colors"
                :class="
                  kbCategoryFilter === c.category
                    ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                    : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
                "
                @click="kbCategoryFilter = kbCategoryFilter === c.category ? '' : c.category"
              >
                {{ c.category }} <span class="tabular-nums opacity-75">({{ c.count }})</span>
              </button>
              <button
                v-if="canEditKb"
                type="button"
                class="btn btn-ghost btn-xs !px-1.5 !py-0.5 text-[11px]"
                title="批量重命名、合并或清空知识库分类"
                @click="openKbCatModal()"
              >
                <Tag class="h-3 w-3" />
                管理分类
              </button>
            </div>
            <div
              v-if="canEditKb && filteredKbEntries.length > 0"
              class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-1.5"
            >
              <label class="flex cursor-pointer items-center gap-1.5 text-[11px] font-medium text-[var(--ink)]">
                <input
                  type="checkbox"
                  :checked="allVisibleKbSelected"
                  @change="toggleSelectAllVisibleKb"
                />
                <span>
                  {{
                    visibleSelectedKbEntries.length > 0
                      ? `已勾选 ${visibleSelectedKbEntries.length} / ${filteredKbEntries.length} 条`
                      : `全选当前列表 (${filteredKbEntries.length})`
                  }}
                </span>
              </label>
              <div v-if="visibleSelectedKbEntries.length > 0" class="flex flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="isKbMutationBusy"
                  @click="batchToggleSelectedKb(true)"
                >
                  <Power class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                  批量启用
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="isKbMutationBusy"
                  @click="batchToggleSelectedKb(false)"
                >
                  <Power class="h-3 w-3 text-amber-600 dark:text-amber-400" />
                  批量停用
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-xs"
                  :disabled="isKbMutationBusy"
                  @click="batchDeleteSelectedKb"
                >
                  <Trash2 class="h-3 w-3" />
                  {{ kbBatchDeleting ? '删除中…' : `批量删除 (${visibleSelectedKbEntries.length})` }}
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs"
                  :disabled="isKbMutationBusy"
                  @click="selectedKbIds = []"
                >
                  取消勾选
                </button>
              </div>
            </div>
          </div>

          <div v-if="kbLoading" class="py-8 text-center text-xs text-[var(--muted)]">加载知识库中…</div>
          <div
            v-else-if="kbEntries.length === 0"
            class="rounded-[6px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
          >
            暂无企业知识库条目。建议添加产品报价、付款方式、售后政策与品牌人设，所有 AI 客服将共享准确口径。
          </div>
          <div
            v-else-if="filteredKbEntries.length === 0"
            class="rounded-[6px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
          >
            当前筛选条件下没有匹配的知识库条目。
          </div>
          <div v-else class="space-y-2">
            <div
              v-for="k in filteredKbEntries"
              :key="k.id"
              class="rounded-[6px] bg-[var(--surface-alt)] p-3.5 text-xs"
              :class="!k.enabled ? 'opacity-60' : ''"
            >
              <div class="flex flex-wrap items-center justify-between gap-2">
                <div class="flex flex-wrap items-center gap-1.5">
                  <input
                    v-if="canEditKb"
                    type="checkbox"
                    :checked="selectedKbIdSet.has(k.id)"
                    title="勾选条目用于批量操作"
                    @change="toggleSelectKb(k.id)"
                  />
                  <span class="badge badge-gray mono">P{{ k.priority }}</span>
                  <span class="font-semibold text-[var(--ink)]">{{ k.title }}</span>
                  <span v-if="k.category" class="badge badge-blue">{{ k.category }}</span>
                  <span v-if="k.always_include" class="badge badge-amber">常驻必带</span>
                  <span
                    v-if="kbRecallHealth.deadEntryIds.has(k.id)"
                    class="badge badge-red"
                    title="该条目已启用但未配置任何检索关键词且非常驻，客户提问永远不会命中它"
                  >
                    无检索词 · 无法召回
                  </span>
                  <span
                    v-if="kbRecallHealth.conflictKwsById.has(k.id)"
                    class="badge badge-amber"
                    :title="`与其他启用条目共用了相同关键词：${kbRecallHealth.conflictKwsById.get(k.id)?.join('、')}`"
                  >
                    重词：{{ kbRecallHealth.conflictKwsById.get(k.id)?.slice(0, 2).join('、') }}
                  </span>
                  <span
                    v-if="kbRecallHealth.duplicateReasonById.has(k.id)"
                    class="badge badge-purple"
                    :title="kbRecallHealth.duplicateReasonById.get(k.id)"
                  >
                    疑似重复
                  </span>
                </div>
                <div v-if="canEditKb" class="flex items-center gap-1">
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="isKbMutationBusy"
                    :class="k.enabled ? '!bg-[#dcf2e7] !text-[#0a6b48] dark:!bg-emerald-500/20 dark:!text-emerald-200' : ''"
                    @click="toggleKbEntry(k)"
                  >
                    <Power class="h-3 w-3" />
                    {{ k.enabled ? '已启用' : '已停用' }}
                  </button>
                  <button type="button" class="btn btn-xs" :disabled="isKbMutationBusy" title="编辑条目" @click="editKbEntry(k)">
                    <Pencil class="h-3 w-3" />
                  </button>
                  <button type="button" class="btn btn-xs" :disabled="isKbMutationBusy" title="复制为新条目副本" @click="cloneKbEntry(k)">
                    <Copy class="h-3 w-3" />
                  </button>
                  <button type="button" class="btn btn-danger btn-xs" :disabled="isKbMutationBusy" title="删除条目" @click="removeKbEntry(k)">
                    <Trash2 class="h-3 w-3" />
                  </button>
                </div>
                <span v-else class="badge" :class="k.enabled ? 'badge-green' : 'badge-gray'">
                  {{ k.enabled ? '已启用' : '已停用' }}
                </span>
              </div>
              <div v-if="k.keywords.length > 0" class="mt-2 flex flex-wrap gap-1">
                <span
                  v-for="kw in k.keywords"
                  :key="kw"
                  class="mono rounded-[4px] bg-[var(--surface)] px-1.5 py-0.5 text-[11px] text-[var(--ink)]"
                >
                  {{ kw }}
                </span>
              </div>
              <p class="mt-2 whitespace-pre-wrap text-[var(--ink-secondary)]">{{ k.content }}</p>
            </div>
          </div>
        </div>
      </div>

      <!-- 右 5 列：知识库检索与 AI 话术在线模拟器 -->
      <div class="card h-fit space-y-3.5 p-5 xl:col-span-5">
        <div>
          <h3 class="flex items-center gap-1.5 text-[14.5px] font-semibold text-[var(--ink)]">
            <Search class="h-4 w-4 text-[var(--accent)]" />
            知识库检索与 AI 回复在线模拟器
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            输入客户典型提问，立即预览系统会命中哪些 FAQ 知识条目及拼装后的知识上下文，可选调用大模型模拟最终回复。
          </p>
        </div>

        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">模拟客户提问</label>
          <textarea
            v-model="kbTestQuery"
            rows="3"
            class="textarea text-xs"
            placeholder="例如：你们专业版套餐多少钱？支持 USDT 付款吗？"
          ></textarea>
        </div>

        <div v-if="kbCategoriesWithCounts.length > 0" class="space-y-1.5">
          <div class="flex items-center justify-between text-xs">
            <span class="font-medium text-[var(--ink-secondary)]">
              模拟限定知识库分类（留空=全库，验证 Bot / 规则分库隔离效果）
            </span>
            <button
              v-if="kbTestCategories.length > 0"
              type="button"
              class="text-[11px] text-[var(--accent)] hover:underline"
              @click="kbTestCategories = []"
            >
              清空筛选
            </button>
          </div>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="item in kbCategoriesWithCounts"
              :key="item.category"
              type="button"
              class="btn btn-xs"
              :class="kbTestCategories.includes(item.category) ? 'btn-primary' : ''"
              @click="toggleKbTestCategory(item.category)"
            >
              {{ item.category }} ({{ item.count }})
            </button>
          </div>
        </div>

        <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink)]">
          <input v-model="kbTestWithAi" type="checkbox" />
          <Sparkles class="h-3.5 w-3.5 text-violet-500" />
          <span>同时调用大模型生成最终模拟回复（需先在系统设置配置 AI Key）</span>
        </label>

        <div v-if="kbTestWithAi">
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
            附加人设提示词（选填）
          </label>
          <input
            v-model="kbTestPrompt"
            class="input text-xs"
            placeholder="留空使用默认专业客服人设"
          />
        </div>

        <button
          type="button"
          class="btn btn-primary w-full justify-center"
          :disabled="kbTesting || !kbTestQuery.trim()"
          @click="runKbTest"
        >
          <Search class="h-3.5 w-3.5" />
          {{ kbTesting ? '检索模拟中…' : '执行知识库命中测试' }}
        </button>

        <div v-if="kbTestResult" class="space-y-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5 text-xs">
          <div class="flex items-center justify-between">
            <span class="font-semibold text-[var(--ink)]">
              命中知识条目（{{ kbTestResult.matched.length }} 条）
            </span>
            <span class="badge badge-blue">最多召回 6 条</span>
          </div>
          <div v-if="kbTestResult.matched.length === 0" class="text-[var(--muted)]">
            未命中任何启用中的知识条目（请检查关键词覆盖或勾选「常驻核心背景」）。
          </div>
          <div v-else class="flex flex-wrap gap-1.5">
            <span v-for="m in kbTestResult.matched" :key="m.id" class="badge badge-green">
              {{ m.title }}
            </span>
          </div>
          <div v-if="kbTestResult.context" class="space-y-1">
            <div class="text-[11px] font-medium text-[var(--muted)]">实际注入大模型的知识上下文：</div>
            <pre class="max-h-48 overflow-y-auto whitespace-pre-wrap rounded bg-[var(--surface)] p-2.5 text-[11px] text-[var(--ink-secondary)]">{{ kbTestResult.context }}</pre>
          </div>
          <div v-if="kbTestResult.ai_reply" class="space-y-1 border-t border-[var(--line-subtle)] pt-2.5">
            <div class="flex items-center gap-1 text-[11px] font-semibold text-violet-600 dark:text-violet-300">
              <Sparkles class="h-3 w-3" />
              AI 模拟最终回复：
            </div>
            <div class="whitespace-pre-wrap rounded bg-[var(--surface)] p-2.5 text-xs text-[var(--ink)]">
              {{ kbTestResult.ai_reply }}
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- AI 知识库分类治理弹窗（重命名 / 合并 / 清空分类） -->
    <div
      v-if="showKbCatModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!kbCatBusy && (showKbCatModal = false)"
    >
      <div class="modal-panel w-full max-w-lg space-y-4 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">知识库分类治理</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              批量重命名、合并重复分类或清空过期分类（不删除条目正文与关键词）。
            </p>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" :disabled="kbCatBusy" @click="showKbCatModal = false">
            <X class="h-3.5 w-3.5" />
          </button>
        </div>

        <div class="segmented w-fit">
          <button
            type="button"
            class="segmented-btn !px-3 !py-1 !text-xs"
            :class="{ 'segmented-btn-active': kbCatAction === 'rename' }"
            :disabled="kbCatBusy"
            @click="kbCatAction = 'rename'"
          >
            <ArrowRightLeft class="mr-1 inline h-3 w-3" />
            改名 / 合并
          </button>
          <button
            type="button"
            class="segmented-btn !px-3 !py-1 !text-xs"
            :class="{ 'segmented-btn-active': kbCatAction === 'delete' }"
            :disabled="kbCatBusy"
            @click="kbCatAction = 'delete'"
          >
            <Trash2 class="mr-1 inline h-3 w-3" />
            清空分类
          </button>
        </div>

        <div class="space-y-1.5">
          <label class="block text-xs font-medium text-[var(--ink-secondary)]">选择原知识库分类</label>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="c in kbCategoriesWithCounts"
              :key="c.category"
              type="button"
              class="cursor-pointer rounded-[4px] px-2.5 py-1 text-xs font-medium transition-colors disabled:opacity-50"
              :class="
                kbCatSource === c.category
                  ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                  : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
              "
              :disabled="kbCatBusy"
              @click="kbCatSource = c.category"
            >
              {{ c.category }} <span class="tabular-nums opacity-75">({{ c.count }})</span>
            </button>
          </div>
          <div
            v-if="kbCatSource && (kbCatSourceRefs.rules.length > 0 || kbCatSourceRefs.bots.length > 0)"
            class="flex flex-wrap items-center gap-1.5 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1.5 text-[11px] text-[var(--ink-secondary)]"
          >
            <span>联动引用（操作将自动同步更新）：</span>
            <span
              v-if="kbCatSourceRefs.rules.length > 0"
              class="rounded bg-indigo-500/12 px-1.5 py-0.5 text-[10.5px] font-semibold text-indigo-700 dark:text-indigo-300"
              :title="`自动回复规则：${kbCatSourceRefs.rules.join('、')}`"
            >
              自回规则 {{ kbCatSourceRefs.rules.length }}
            </span>
            <span
              v-if="kbCatSourceRefs.bots.length > 0"
              class="rounded bg-emerald-500/12 px-1.5 py-0.5 text-[10.5px] font-semibold text-emerald-700 dark:text-emerald-300"
              :title="`托管 Bot：${kbCatSourceRefs.bots.join('、')}`"
            >
              托管 Bot {{ kbCatSourceRefs.bots.length }}
            </span>
          </div>
        </div>

        <div v-if="kbCatAction === 'rename'" class="space-y-2">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              目标分类名称（填写已有分类可一键合并）
            </label>
            <input
              v-model="kbCatTarget"
              class="input text-xs"
              maxlength="40"
              placeholder="输入新的统一分类名称"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitKbCatManage() } }"
            />
          </div>
          <div
            v-if="kbCategoriesWithCounts.filter((c) => c.category !== kbCatSource).length > 0"
            class="flex flex-wrap items-center gap-1.5 text-[11px]"
          >
            <span class="text-[var(--muted)]">快速合并到：</span>
            <button
              v-for="c in kbCategoriesWithCounts.filter((x) => x.category !== kbCatSource)"
              :key="c.category"
              type="button"
              class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)] disabled:opacity-50"
              :disabled="kbCatBusy"
              @click="kbCatTarget = c.category"
            >
              → {{ c.category }}
            </button>
          </div>
        </div>

        <div
          v-else
          class="rounded-[6px] border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-700 dark:text-amber-300"
        >
          仅清空所选分类下条目的分类字段，知识标题、检索关键词与正文内容不会被删除。
        </div>

        <div class="flex justify-end gap-2">
          <button type="button" class="btn" :disabled="kbCatBusy" @click="showKbCatModal = false">取消</button>
          <button
            type="button"
            class="btn"
            :class="kbCatAction === 'delete' ? 'btn-danger' : 'btn-primary'"
            :disabled="kbCatBusy || !kbCatSource.trim() || (kbCatAction === 'rename' && !kbCatTarget.trim())"
            @click="submitKbCatManage"
          >
            {{ kbCatBusy ? '处理中…' : kbCatAction === 'delete' ? '确认清空分类' : '确认改名 / 合并' }}
          </button>
        </div>
      </div>
    </div>

    <!-- AI 知识库批量导入弹窗（支持 JSON 数组与 Markdown ## 分段 FAQ） -->
    <div
      v-if="showKbImportModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!kbImporting && !kbAiExtracting && (showKbImportModal = false)"
    >
      <div class="modal-panel w-full max-w-xl space-y-4 p-6">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">批量导入企业知识库 / FAQ</h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            支持粘贴本系统导出的 JSON 数组，或直接粘贴 Markdown FAQ 文档（用 <code>## 标题</code> 分段，可选首行写 <code>关键词：价格, USDT</code>）。
          </p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">默认分类标签（Markdown 或 JSON 未指定时使用）</label>
          <input v-model="kbImportCategory" class="input text-xs" placeholder="如：产品与定价" />
        </div>
        <div>
          <div class="mb-1 flex items-center justify-between gap-2">
            <label class="block text-xs font-medium text-[var(--ink-secondary)]">知识库内容（JSON 或 Markdown）</label>
            <input
              ref="kbImportFileInput"
              type="file"
              accept=".json,.md,.markdown,.txt,application/json,text/markdown,text/plain"
              class="hidden"
              @change="onLoadKbImportFile"
            />
            <div class="flex items-center gap-1.5">
              <button
                type="button"
                class="btn btn-xs text-[var(--accent)]"
                :disabled="kbImporting || kbAiExtracting || kbImportText.trim().length < 15"
                title="粘贴任意原始产品文档/价格表/SOP，让大模型自动拆解为结构化 FAQ JSON 供审阅导入"
                @click="runAiExtractKbFromRawDoc"
              >
                <Sparkles class="h-3 w-3" :class="{ 'animate-spin': kbAiExtracting }" />
                {{ kbAiExtracting ? 'AI 拆解中…' : 'AI 智能拆解原文为 FAQ' }}
              </button>
              <button type="button" class="btn btn-xs" :disabled="kbImporting || kbAiExtracting" @click="kbImportFileInput?.click()">
                <FileUp class="h-3 w-3" />
                从本地文件载入
              </button>
            </div>
          </div>
          <textarea
            v-model="kbImportText"
            rows="9"
            class="textarea mono text-xs"
            placeholder="## 套餐价格&#10;关键词：价格, 报价, 多少钱, USDT&#10;基础版 29U/月，专业版 79U/月，支持 USDT-TRC20。&#10;&#10;## 售后与退款&#10;关键词：退款, 售后&#10;开通前支持随时全额退款，7×24 在线技术协助。"
          ></textarea>
          <div
            v-if="kbImportPreview"
            class="mt-1.5 flex flex-wrap items-center justify-between gap-2 rounded-[5px] border px-2.5 py-1.5 text-[11px] tabular-nums"
            :class="
              kbImportPreview.error
                ? 'border-amber-300/75 bg-amber-50/80 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/10 dark:text-amber-200'
                : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
            "
          >
            <span v-if="kbImportPreview.error">⚠ {{ kbImportPreview.error }}</span>
            <span v-else>
              已识别 <strong>{{ kbImportPreview.mode === 'json' ? 'JSON' : 'Markdown FAQ' }}</strong>
              · 预计导入 <strong class="text-emerald-700 dark:text-emerald-300">{{ kbImportPreview.count }}</strong> 条有效知识条目
              <span v-if="kbImportPreview.count >= 200" class="text-amber-700 dark:text-amber-300">（单次上限 200 条）</span>
            </span>
          </div>
        </div>
        <div class="flex justify-end gap-2">
          <button type="button" class="btn" :disabled="kbImporting || kbAiExtracting" @click="showKbImportModal = false">取消</button>
          <button
            type="button"
            class="btn btn-primary"
            :disabled="kbImporting || kbAiExtracting || !kbImportText.trim()"
            @click="submitKbBulkImport"
          >
            <Upload class="h-3.5 w-3.5" />
            {{ kbImporting ? '导入中…' : '确认批量导入' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
