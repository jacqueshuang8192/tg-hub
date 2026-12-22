<script setup lang="ts">
/**
 * 群组资产库（Group Directory）：跨账号聚合全部已加群缓存与历史发送成功率，
 * 支持查看多号同群重合覆盖、自定义群业务标签/备注、以及防撞车一键带入批量群发或线索采集。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  ArrowRightLeft,
  BookmarkPlus,
  ChevronDown,
  Copy,
  Crosshair,
  Download,
  FolderKanban,
  LogOut,
  Pencil,
  RefreshCw,
  Scissors,
  Search,
  Send,
  Tag,
  Trash2,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import {
  api,
  isAccountUnavailable,
  type BroadcastTarget,
  type GroupCoverageAccount,
  type GroupDirectoryEntry,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshPresets, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const moreActionsOpen = ref(false)
const moreActionsRef = ref<HTMLElement | null>(null)

useEscapeKey(
  () =>
    Boolean(
      moreActionsOpen.value ||
        showTagManageModal.value ||
        showSavePresetModal.value ||
        inspectEntry.value ||
        editingEntry.value,
    ),
  () => {
    if (moreActionsOpen.value) moreActionsOpen.value = false
    else if (showTagManageModal.value && !manageTagBusy.value) showTagManageModal.value = false
    else if (showSavePresetModal.value && !savingPreset.value) showSavePresetModal.value = false
    else if (inspectEntry.value) inspectEntry.value = null
    else if (editingEntry.value && !savingMeta.value) editingEntry.value = null
  },
)

function onDocumentPointerDown(ev: MouseEvent) {
  if (!moreActionsOpen.value) return
  const el = moreActionsRef.value
  if (el && ev.target instanceof Node && !el.contains(ev.target)) {
    moreActionsOpen.value = false
  }
}

onBeforeUnmount(() => {
  document.removeEventListener('mousedown', onDocumentPointerDown)
  if (accountsReloadTimer) {
    clearTimeout(accountsReloadTimer)
    accountsReloadTimer = null
  }
})

const loading = ref(false)
let loadDirSeq = 0
let accountsReloadTimer: ReturnType<typeof setTimeout> | null = null
const refreshingAll = ref(false)
const entries = ref<GroupDirectoryEntry[]>([])
const summary = ref({
  total_groups: 0,
  postable_groups: 0,
  overlapping_groups: 0,
  low_health_groups: 0,
  tagged_groups: 0,
})

/** 将 SSE 实时推送的 store.accounts 存活与状态叠加到缓存条目上，避免已删/新冻结账号滞留。 */
const liveEntries = computed<GroupDirectoryEntry[]>(() => {
  const accList = store.accounts
  if (accList.length === 0 && !store.authenticated) return entries.value
  const accMap = new Map(accList.map((a) => [a.id, a]))
  const out: GroupDirectoryEntry[] = []
  for (const e of entries.value) {
    const cov: GroupCoverageAccount[] = []
    for (const c of e.covered_accounts) {
      const live = accMap.get(c.account_id)
      if (!live) continue
      cov.push(live.status === c.status ? c : { ...c, status: live.status })
    }
    if (cov.length === 0) continue
    const canPostAny = cov.some((c) => c.can_post && !isAccountUnavailable(c.status))
    out.push({ ...e, covered_accounts: cov, can_post_any: canPostAny })
  }
  return out
})

const liveInspectEntry = computed<GroupDirectoryEntry | null>(() => {
  if (!inspectEntry.value) return null
  return liveEntries.value.find((e) => e.group_id === inspectEntry.value?.group_id) || null
})

/** 与下方 filtered 筛选口径严格一致的实时汇总 KPI，避免 SSE 掉号/删号后卡片数字与列表行矛盾。 */
const liveSummary = computed(() => {
  const list = liveEntries.value
  let postable = 0
  let overlapping = 0
  let lowHealth = 0
  let tagged = 0
  for (const e of list) {
    if (e.can_post_any) postable += 1
    if (e.covered_accounts.length >= 2) overlapping += 1
    if (e.sent_ok + e.sent_fail >= 2 && (e.success_rate_pct ?? 100) < 60) lowHealth += 1
    if ((e.tags || []).length > 0) tagged += 1
  }
  return {
    total_groups: list.length,
    postable_groups: postable,
    overlapping_groups: overlapping,
    low_health_groups: lowHealth,
    tagged_groups: tagged,
  }
})

const search = ref('')
const scopeFilter = ref<
  'all' | 'postable' | 'overlap' | 'groups' | 'channels' | 'low_health' | 'tagged' | 'untagged'
>('all')
const sortBy = ref<'coverage' | 'members' | 'sent' | 'rate'>('coverage')
const tagFilter = ref('')
const page = ref(1)
const pageSize = ref(20)
const selectedIds = ref<Set<number>>(new Set())

// 批量打标与退群治理
const batchTagsText = ref('')
const batchTagMode = ref<'add' | 'set' | 'remove'>('add')
const batchBusy = ref(false)
const leavingBusy = ref(false)

// 单群标注编辑弹窗
const editingEntry = ref<GroupDirectoryEntry | null>(null)
const editTagsDraft = ref('')
const editNoteDraft = ref('')
const savingMeta = ref(false)

// 覆盖账号展开弹窗
const inspectEntry = ref<GroupDirectoryEntry | null>(null)

// 一键存为可复用群发目标预设弹窗
const showSavePresetModal = ref(false)
const presetNameDraft = ref('')
const savingPreset = ref(false)
const presetPreviewTargets = ref<BroadcastTarget[]>([])
const presetSkippedNoPost = ref(0)
const presetAccountCount = ref(0)
const presetMaxPerAccount = ref(0)

// 全库群组标签治理弹窗（改名 / 合并 / 移除）
const showTagManageModal = ref(false)
const manageFromTag = ref('')
const manageToTag = ref('')
const manageTagBusy = ref(false)
const tagMutationBusy = computed(
  () => batchBusy.value || savingMeta.value || manageTagBusy.value || refreshingAll.value,
)

const otherMergeGroupTags = computed(() => {
  const fromLower = manageFromTag.value.trim().replace(/^#+/, '').trim().toLowerCase()
  return allTagsWithCounts.value.filter((t) => t.tag.toLowerCase() !== fromLower)
})

function openGroupTagManager() {
  manageFromTag.value = tagFilter.value || allTagsWithCounts.value[0]?.tag || ''
  manageToTag.value = ''
  showTagManageModal.value = true
}

function selectGroupTagToRename(tag: string) {
  manageFromTag.value = tag
  manageToTag.value = tag
}

async function submitRenameGroupTag() {
  const from = manageFromTag.value.trim().replace(/^#+/, '').trim()
  const to = manageToTag.value.trim().replace(/^#+/, '').trim()
  if (!from) return toast('请先选择需要改名或合并的原群组标签', 'error')
  if (!to) return toast('请输入改名或合并后的目标群组标签', 'error')
  if (from === to) return toast('目标标签与原标签相同，无需修改', 'error')
  if (tagMutationBusy.value) return
  manageTagBusy.value = true
  try {
    const res = await api.manageGroupTag({ action: 'rename', from_tag: from, to_tag: to })
    if (tagFilter.value && tagFilter.value.toLowerCase() === res.from_tag.toLowerCase()) {
      tagFilter.value = res.to_tag
    }
    toast(
      `已将群标签 #${res.from_tag} 改名/合并为 #${res.to_tag}（更新 ${res.updated_groups} 个群组）`,
      'success',
    )
    manageFromTag.value = ''
    manageToTag.value = ''
    await loadDirectory(true)
  } catch (e: any) {
    toast(e.message || '群组标签改名/合并失败', 'error')
  } finally {
    manageTagBusy.value = false
  }
}

async function submitDeleteGroupTag(tag: string, count: number) {
  if (tagMutationBusy.value) return
  manageTagBusy.value = true
  try {
    const ok = await askConfirm({
      title: `全库移除群组标签 #${tag}`,
      message: `将从当前可见的 ${count} 个群组标注中移除标签 #${tag}（群备注与其他标签不受影响）。确认继续？`,
      confirmText: '确认全库移除',
      danger: true,
    })
    if (!ok) return
    const res = await api.manageGroupTag({ action: 'delete', from_tag: tag })
    if (tagFilter.value && tagFilter.value.toLowerCase() === res.from_tag.toLowerCase()) {
      tagFilter.value = ''
    }
    toast(`已从 ${res.updated_groups} 个群组移除标签 #${res.from_tag}`, 'success')
    if (manageFromTag.value.toLowerCase() === tag.toLowerCase()) {
      manageFromTag.value = ''
      manageToTag.value = ''
    }
    await loadDirectory(true)
  } catch (e: any) {
    toast(e.message || '移除群组标签失败', 'error')
  } finally {
    manageTagBusy.value = false
  }
}

function buildAntiCollisionTargets(): {
  targets: BroadcastTarget[]
  skippedNoPost: number
  accountCount: number
  maxPerAccount: number
} {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const targets: BroadcastTarget[] = []
  const accLoad = new Map<string, number>()
  let skippedNoPost = 0
  // 优先分配仅 1 个健康可发言账号覆盖的独占群，再分配多号重合群，使各账号负载尽可能均匀防单号过载触发限流
  const eligibleCount = (e: GroupDirectoryEntry) =>
    e.covered_accounts.filter((c) => c.can_post && !isAccountUnavailable(c.status)).length
  const ordered = [...src].sort((a, b) => eligibleCount(a) - eligibleCount(b))
  for (const e of ordered) {
    const best = pickBalancedAccount(e, true, accLoad)
    if (!best) {
      skippedNoPost += 1
      continue
    }
    accLoad.set(best.account_id, (accLoad.get(best.account_id) || 0) + 1)
    targets.push({
      account_id: best.account_id,
      account_label: best.account_label,
      group_id: e.group_id,
      group_title: e.title,
      group_type: e.group_type,
      access_hash: best.access_hash,
      peer_kind: e.peer_kind,
    })
  }
  const loads = Array.from(accLoad.values())
  return {
    targets,
    skippedNoPost,
    accountCount: loads.length,
    maxPerAccount: loads.length > 0 ? Math.max(...loads) : 0,
  }
}

function openSavePresetModal() {
  if (refreshingAll.value) return toast('正在同步账号群缓存，请稍候完成后再保存预设', 'info')
  const { targets, skippedNoPost, accountCount, maxPerAccount } = buildAntiCollisionTargets()
  if (targets.length === 0) {
    return toast('所选群组均无具备发言权限的健康账号，无法保存为群发预设', 'info')
  }
  presetPreviewTargets.value = targets
  presetSkippedNoPost.value = skippedNoPost
  presetAccountCount.value = accountCount
  presetMaxPerAccount.value = maxPerAccount
  presetNameDraft.value = tagFilter.value
    ? `#${tagFilter.value} 防撞车群发组 (${targets.length} 群)`
    : `群资产防撞车预设 (${targets.length} 群)`
  showSavePresetModal.value = true
}

async function confirmSavePreset() {
  const name = presetNameDraft.value.trim()
  if (!name) return toast('请填写预设方案名称', 'error')
  if (presetPreviewTargets.value.length === 0 || savingPreset.value || refreshingAll.value) return
  savingPreset.value = true
  try {
    await api.savePreset({ name, targets: presetPreviewTargets.value })
    await refreshPresets()
    showSavePresetModal.value = false
    toast(`已保存群发目标预设「${name}」（${presetPreviewTargets.value.length} 个防撞车群目标）`, 'success')
  } catch (e: any) {
    toast(e.message || '保存群发预设失败', 'error')
  } finally {
    savingPreset.value = false
  }
}

async function loadDirectory(silent = false) {
  const seq = ++loadDirSeq
  loading.value = true
  try {
    const res = await api.listGroupDirectory()
    if (seq !== loadDirSeq) return
    entries.value = res.entries
    summary.value = res.summary
    const valid = new Set(res.entries.map((e) => e.group_id))
    selectedIds.value = new Set(Array.from(selectedIds.value).filter((id) => valid.has(id)))
    if (inspectEntry.value) {
      inspectEntry.value = res.entries.find((e) => e.group_id === inspectEntry.value?.group_id) || null
    }
    if (
      res.entries.length > 0 &&
      tagFilter.value &&
      !res.entries.some((e) => (e.tags || []).includes(tagFilter.value))
    ) {
      tagFilter.value = ''
    }
  } catch (e: any) {
    if (seq === loadDirSeq && !silent) toast(e.message || '加载群组资产库失败', 'error')
  } finally {
    if (seq === loadDirSeq) loading.value = false
  }
}

function consumePresetFilter() {
  const preset = store.groupDirPresetFilter
  if (!preset) return
  store.groupDirPresetFilter = null
  search.value = preset.search ?? ''
  scopeFilter.value = preset.scope ?? 'all'
  tagFilter.value = preset.tag ?? ''
  page.value = 1
}

function resetFilters() {
  search.value = ''
  scopeFilter.value = 'all'
  tagFilter.value = ''
  sortBy.value = 'coverage'
  page.value = 1
}

function jumpToAccount(phone: string) {
  if (!phone) return
  inspectEntry.value = null
  store.accountsPresetFilter = { search: phone }
  emit('navigate', 'accounts')
}

onMounted(() => {
  document.addEventListener('mousedown', onDocumentPointerDown)
  consumePresetFilter()
  loadDirectory(true)
})

watch(
  () => store.groupDirPresetFilter,
  (val) => {
    if (val) consumePresetFilter()
  },
)

/** 监听账号集合变化（SSE 删除/新增账号），自动修剪预设弹窗目标并防抖静默刷新目录。 */
watch(
  () => store.accounts.map((a) => a.id).join(','),
  (nextIds, prevIds) => {
    if (prevIds === undefined || nextIds === prevIds) return
    const validIds = new Set(store.accounts.map((a) => a.id))
    if (presetPreviewTargets.value.length > 0) {
      const nextTargets = presetPreviewTargets.value.filter((t) => validIds.has(t.account_id))
      if (nextTargets.length !== presetPreviewTargets.value.length) {
        presetPreviewTargets.value = nextTargets
        if (nextTargets.length === 0) showSavePresetModal.value = false
      }
    }
    if (accountsReloadTimer) clearTimeout(accountsReloadTimer)
    accountsReloadTimer = setTimeout(() => {
      accountsReloadTimer = null
      void loadDirectory(true)
    }, 350)
  },
)

async function syncAllAccountCaches() {
  if (refreshingAll.value || tagMutationBusy.value || leavingBusy.value || savingPreset.value) return
  if (store.accounts.length === 0) return toast('请先导入 Telegram 账号', 'info')
  refreshingAll.value = true
  try {
    const res = await api.batchRefreshGroups([])
    const okCount = res.results.filter((r) => r.ok).length
    const skipHint =
      res.skipped_unavailable && res.skipped_unavailable > 0
        ? `（自动跳过 ${res.skipped_unavailable} 个失效/冻结号）`
        : ''
    toast(`已同步 ${okCount} / ${res.results.length} 个账号的已加群缓存${skipHint}`, 'success')
    await loadDirectory(true)
  } catch (e: any) {
    toast(e.message || '同步已加群缓存失败', 'error')
  } finally {
    refreshingAll.value = false
  }
}

const allTagsWithCounts = computed(() => {
  const m = new Map<string, number>()
  for (const e of liveEntries.value) {
    for (const t of e.tags || []) {
      m.set(t, (m.get(t) || 0) + 1)
    }
  }
  return Array.from(m.entries())
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([tag, count]) => ({ tag, count }))
})

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  const list = liveEntries.value.filter((e) => {
    if (scopeFilter.value === 'postable' && !e.can_post_any) return false
    if (scopeFilter.value === 'overlap' && e.covered_accounts.length < 2) return false
    if (scopeFilter.value === 'groups' && e.is_broadcast) return false
    if (scopeFilter.value === 'channels' && !e.is_broadcast) return false
    if (
      scopeFilter.value === 'low_health' &&
      !(e.sent_ok + e.sent_fail >= 2 && (e.success_rate_pct ?? 100) < 60)
    ) {
      return false
    }
    if (scopeFilter.value === 'tagged' && (e.tags || []).length === 0) return false
    if (scopeFilter.value === 'untagged' && (e.tags || []).length > 0) return false
    if (tagFilter.value && !(e.tags || []).includes(tagFilter.value)) return false
    if (!q) return true
    return (
      e.title.toLowerCase().includes(q) ||
      e.username.toLowerCase().includes(q) ||
      String(e.group_id).includes(q) ||
      e.note.toLowerCase().includes(q) ||
      (e.tags || []).some((t) => t.toLowerCase().includes(q))
    )
  })
  return [...list].sort((a, b) => {
    if (sortBy.value === 'members') {
      return (b.participants_count || 0) - (a.participants_count || 0)
    }
    if (sortBy.value === 'sent') {
      return b.sent_ok + b.sent_fail - (a.sent_ok + a.sent_fail)
    }
    if (sortBy.value === 'rate') {
      return (b.success_rate_pct ?? -1) - (a.success_rate_pct ?? -1)
    }
    return b.covered_accounts.length - a.covered_accounts.length
  })
})

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / pageSize.value)))
watch([search, scopeFilter, tagFilter, sortBy], () => {
  page.value = 1
})
watch(totalPages, (tp) => {
  if (page.value > tp) page.value = tp
})
const pageRows = computed(() => {
  const start = (page.value - 1) * pageSize.value
  return filtered.value.slice(start, start + pageSize.value)
})

const hasActiveFilters = computed(
  () => Boolean(search.value.trim() || scopeFilter.value !== 'all' || tagFilter.value || sortBy.value !== 'coverage'),
)

const selectedEntries = computed(() =>
  filtered.value.filter((e) => selectedIds.value.has(e.group_id)),
)

const overlapCandidates = computed(() => {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  return src.filter((e) => e.covered_accounts.length >= 2)
})

function toggleRow(gid: number) {
  const next = new Set(selectedIds.value)
  if (next.has(gid)) next.delete(gid)
  else next.add(gid)
  selectedIds.value = next
}

const allPageSelected = computed(
  () => pageRows.value.length > 0 && pageRows.value.every((e) => selectedIds.value.has(e.group_id)),
)

function toggleCurrentPage() {
  const next = new Set(selectedIds.value)
  if (allPageSelected.value) {
    for (const e of pageRows.value) next.delete(e.group_id)
  } else {
    for (const e of pageRows.value) next.add(e.group_id)
  }
  selectedIds.value = next
}

function selectAllFiltered() {
  const next = new Set(selectedIds.value)
  for (const e of filtered.value) next.add(e.group_id)
  selectedIds.value = next
}

function parseTags(raw: string): string[] {
  return raw
    .split(/[\n,，;；\s]+/)
    .map((s) => s.trim().replace(/^#+/, '').trim())
    .filter(Boolean)
}

function openMetaEditor(e: GroupDirectoryEntry) {
  editingEntry.value = e
  editTagsDraft.value = (e.tags || []).join(', ')
  editNoteDraft.value = e.note || ''
}

async function saveMetaEditor() {
  const target = editingEntry.value
  if (!target || tagMutationBusy.value) return
  savingMeta.value = true
  try {
    const ann = await api.saveGroupMeta(target.group_id, {
      tags: parseTags(editTagsDraft.value),
      note: editNoteDraft.value.trim(),
    })
    target.tags = ann.tags
    target.note = ann.note
    if (editingEntry.value?.group_id === target.group_id) {
      editingEntry.value = null
    }
    await loadDirectory(true)
    toast('群组标签与备注已保存', 'success')
  } catch (e: any) {
    toast(e.message || '保存群组标注失败', 'error')
  } finally {
    savingMeta.value = false
  }
}

async function applyBatchTags() {
  if (tagMutationBusy.value) return
  const ids = selectedEntries.value.map((e) => e.group_id)
  if (ids.length === 0) return toast('请先勾选需要打标的群组', 'error')
  const tags = parseTags(batchTagsText.value)
  if (batchTagMode.value !== 'set' && tags.length === 0) {
    return toast('请输入至少一个标签名称', 'error')
  }
  batchBusy.value = true
  try {
    if (batchTagMode.value === 'set' && tags.length === 0) {
      const ok = await askConfirm({
        title: '确认清空所选群组业务标签',
        message: `当前标签输入为空，使用「覆盖标签」模式将清空已勾选的 ${ids.length} 个群组的全部业务标签（群备注保留）。确认执行？`,
        confirmText: '确认清空标签',
        danger: true,
      })
      if (!ok) return
    }
    const res = await api.batchUpdateGroupTags({
      group_ids: ids,
      mode: batchTagMode.value,
      tags,
    })
    toast(`已更新 ${res.updated} 个群组的标签`, 'success')
    batchTagsText.value = ''
    await loadDirectory(true)
  } catch (e: any) {
    toast(e.message || '批量更新群标签失败', 'error')
  } finally {
    batchBusy.value = false
  }
}

/** 挑选覆盖某群的最健康且当前已分配群数最少的账号（优先「可用」+ 可发言），防跨号撞车与单号过载。 */
function pickBalancedAccount(
  entry: GroupDirectoryEntry,
  requirePost: boolean,
  accLoad: Map<string, number>,
): GroupCoverageAccount | null {
  const candidates = requirePost
    ? entry.covered_accounts.filter((c) => c.can_post && !isAccountUnavailable(c.status))
    : entry.covered_accounts
  if (candidates.length === 0) return null
  const rank = (c: GroupCoverageAccount) =>
    c.status === '可用' ? 0 : !isAccountUnavailable(c.status) ? 1 : 2
  let best = candidates[0]
  let bestRank = rank(best)
  let bestLoad = accLoad.get(best.account_id) || 0
  for (let i = 1; i < candidates.length; i++) {
    const cur = candidates[i]
    const r = rank(cur)
    const l = accLoad.get(cur.account_id) || 0
    if (r < bestRank || (r === bestRank && l < bestLoad)) {
      best = cur
      bestRank = r
      bestLoad = l
    }
  }
  return best
}

function sendSelectedToBroadcast() {
  const { targets, skippedNoPost, accountCount, maxPerAccount } = buildAntiCollisionTargets()
  if (targets.length === 0) {
    return toast('所选群组均无具备发言权限的健康账号', 'info')
  }
  store.broadcastDraftTargets = targets
  toast(
    `已按「防撞车 + 均衡分摊」带入 ${targets.length} 个可发目标至批量群发（分摊至 ${accountCount} 个号，单号最多 ${maxPerAccount} 群${
      skippedNoPost > 0 ? `，跳过只读/禁言/无健康号群 ${skippedNoPost} 个` : ''
    }）`,
    'success',
  )
  emit('navigate', 'broadcast')
}

function sendSelectedToScrape() {
  const src = (selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value).filter(
    (e) => !e.is_broadcast,
  )
  if (src.length === 0) {
    return toast('所选条目中没有可采集成员的群聊（频道不支持采集普通成员）', 'info')
  }
  // 统计覆盖最多所选群组的同一读取账号，便于多群合并去重采集
  const accCounts = new Map<string, number>()
  for (const e of src) {
    for (const c of e.covered_accounts) {
      if (isAccountUnavailable(c.status)) continue
      accCounts.set(c.account_id, (accCounts.get(c.account_id) || 0) + 1)
    }
  }
  const bestAccId = Array.from(accCounts.entries()).sort((a, b) => b[1] - a[1])[0]?.[0]
  if (!bestAccId) return toast('没有可用的读取账号覆盖这些群组', 'info')

  const picked: BroadcastTarget[] = []
  for (const e of src) {
    const cov = e.covered_accounts.find((c) => c.account_id === bestAccId)
    if (!cov) continue
    picked.push({
      account_id: cov.account_id,
      account_label: cov.account_label,
      group_id: e.group_id,
      group_title: e.title,
      group_type: e.group_type,
      access_hash: cov.access_hash,
      peer_kind: e.peer_kind,
    })
    if (picked.length >= 20) break
  }
  store.leadScrapeDraftGroups = picked
  toast(`已带入 ${picked.length} 个群聊至「线索 CRM」多群合并采集`, 'success')
  emit('navigate', 'leads')
}

const publicLinksInScope = computed(() => {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const links: string[] = []
  const seen = new Set<string>()
  for (const e of src) {
    const uname = (e.username || '').trim().replace(/^@/, '')
    if (!uname) continue
    const key = uname.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    links.push(`https://t.me/${uname}`)
  }
  return links
})

async function copyPublicLinks() {
  const links = publicLinksInScope.value
  if (links.length === 0) {
    return toast('当前范围内没有带公开 @username 的群组或频道', 'info')
  }
  const text = links.join('\n')
  try {
    await navigator.clipboard.writeText(text)
    toast(`已复制 ${links.length} 条公开群/频道链接`, 'success')
  } catch {
    const ta = document.createElement('textarea')
    ta.value = text
    ta.style.position = 'fixed'
    ta.style.opacity = '0'
    document.body.appendChild(ta)
    ta.select()
    const ok = document.execCommand('copy')
    document.body.removeChild(ta)
    if (ok) toast(`已复制 ${links.length} 条公开群/频道链接`, 'success')
    else toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

function sendSelectedToJoinGroups() {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  const links: string[] = []
  const seen = new Set<string>()
  let skippedPrivate = 0
  for (const e of src) {
    const uname = (e.username || '').trim().replace(/^@/, '')
    if (!uname) {
      skippedPrivate += 1
      continue
    }
    const key = uname.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    links.push(`https://t.me/${uname}`)
  }
  if (links.length === 0) {
    return toast('所选群组均无公开 @username（私有群无法生成直加链接，请在批量加群使用「从主号同步」或私有邀请链）', 'info')
  }
  store.joinGroupsDraftLinks = links.join('\n')
  toast(
    `已提取 ${links.length} 条公开群链接至「批量加群」${
      skippedPrivate > 0 ? `（跳过无 @username 私有群 ${skippedPrivate} 个）` : ''
    }`,
    'success',
  )
  emit('navigate', 'join')
}

function rateBadgeClass(e: GroupDirectoryEntry): string {
  if (e.success_rate_pct === null || e.success_rate_pct === undefined) return 'badge-gray'
  if (e.success_rate_pct >= 80) return 'badge-green'
  if (e.success_rate_pct >= 60) return 'badge-amber'
  return 'badge-red'
}

async function copySingleGroupLink(username: string) {
  const clean = username.trim().replace(/^@/, '')
  if (!clean) return
  const link = `https://t.me/${clean}`
  try {
    await navigator.clipboard.writeText(link)
    toast(`已复制公开群链接 ${link}`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

async function copyGroupId(groupId: number) {
  const txt = String(groupId)
  try {
    await navigator.clipboard.writeText(txt)
    toast(`已复制群组 ID：${txt}`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

/** 选择重合群精简时的最佳保留账号（优先群主保护，其次按健康度 + 当前保留群数最少均衡保留，防单号垄断）。 */
function pickKeeperAccount(
  entry: GroupDirectoryEntry,
  keeperLoad: Map<string, number>,
): GroupCoverageAccount | null {
  const list = entry.covered_accounts
  if (list.length === 0) return null
  const tier = (c: GroupCoverageAccount) => {
    // 失效/冻结号（即便为群主）永远不能作为唯一保留号，否则会把唯一健康号退群导致永久失联
    if (isAccountUnavailable(c.status)) return 5
    if (c.is_creator) return 0
    if (c.can_post && c.status === '可用') return 1
    if (c.status === '可用') return 2
    if (c.can_post) return 3
    return 4
  }
  let best = list[0]
  let bestTier = tier(best)
  let bestLoad = keeperLoad.get(best.account_id) || 0
  for (let i = 1; i < list.length; i++) {
    const cur = list[i]
    const t = tier(cur)
    const l = keeperLoad.get(cur.account_id) || 0
    if (t < bestTier || (t === bestTier && l < bestLoad)) {
      best = cur
      bestTier = t
      bestLoad = l
    }
  }
  return best
}

function toLeaveTarget(entry: GroupDirectoryEntry, cov: GroupCoverageAccount): BroadcastTarget {
  return {
    account_id: cov.account_id,
    account_label: cov.account_label,
    group_id: entry.group_id,
    group_title: entry.title,
    group_type: entry.group_type,
    access_hash: cov.access_hash,
    peer_kind: entry.peer_kind,
  }
}

/** 一键批量退出当前勾选群组的全部非群主覆盖账号（保护群主与跳过失效号）。 */
async function leaveSelectedGroups() {
  if (leavingBusy.value || refreshingAll.value || selectedEntries.value.length === 0) return
  const targets: BroadcastTarget[] = []
  let skippedCreators = 0
  let skippedInvalid = 0
  for (const e of selectedEntries.value) {
    for (const c of e.covered_accounts) {
      if (c.is_creator) {
        skippedCreators += 1
        continue
      }
      if (isAccountUnavailable(c.status)) {
        skippedInvalid += 1
        continue
      }
      targets.push(toLeaveTarget(e, c))
    }
  }
  if (targets.length === 0) {
    toast(
      skippedCreators > 0
        ? `所选群组仅包含群主自建身份（已自动保护跳过 ${skippedCreators} 个），无可退目标`
        : '所选群组没有可执行的在线覆盖账号',
      'info',
    )
    return
  }
  const selectedGroupCount = selectedEntries.value.length
  leavingBusy.value = true
  try {
    const ok = await askConfirm({
      title: '确认批量退出所选群组',
      message: `将启动后台退群任务，退出已选 ${selectedGroupCount} 个群组下的 ${targets.length} 条账号成员关系（随机间隔 4–10 秒）。${
        skippedCreators > 0 ? `已自动保护跳过 ${skippedCreators} 条群主身份；` : ''
      }${skippedInvalid > 0 ? `跳过 ${skippedInvalid} 条失效号缓存。` : ''}确认继续？`,
      confirmText: '启动批量退群',
      danger: true,
    })
    if (!ok) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveTargets = targets.filter((t) => aliveIds.has(t.account_id))
    if (liveTargets.length === 0) {
      toast('所选账号均已被移除，批量退群已取消', 'info')
      return
    }
    const task = await api.startLeaveTask({
      name: `群资产批量退群 (${selectedGroupCount} 群 / ${liveTargets.length} 条)`,
      targets: liveTargets,
      interval: 4,
      interval_max: 10,
    })
    store.detailTaskId = task.id
    toast(`已启动批量退群任务（共 ${liveTargets.length} 条成员关系）`, 'success')
  } catch (e: any) {
    toast(e.message || '启动批量退群失败', 'error')
  } finally {
    leavingBusy.value = false
  }
}

/** 多号重合群一键精简：每个重合群仅保留 1 个最佳健康号，其余冗余非群主账号自动退群。 */
async function dedupOverlappingGroups() {
  if (leavingBusy.value || refreshingAll.value) return
  const overlaps = overlapCandidates.value
  if (overlaps.length === 0) {
    toast('当前范围内没有 2 个及以上账号重合覆盖的群组', 'info')
    return
  }
  const targets: BroadcastTarget[] = []
  let keptCount = 0
  let skippedCreators = 0
  let skippedInvalid = 0
  let affectedGroups = 0
  const keeperLoad = new Map<string, number>()
  for (const e of overlaps) {
    const keeper = pickKeeperAccount(e, keeperLoad)
    if (!keeper) continue
    keeperLoad.set(keeper.account_id, (keeperLoad.get(keeper.account_id) || 0) + 1)
    keptCount += 1
    let groupAdded = 0
    for (const c of e.covered_accounts) {
      if (c.account_id === keeper.account_id) continue
      if (c.is_creator) {
        skippedCreators += 1
        continue
      }
      if (isAccountUnavailable(c.status)) {
        skippedInvalid += 1
        continue
      }
      targets.push(toLeaveTarget(e, c))
      groupAdded += 1
    }
    if (groupAdded > 0) affectedGroups += 1
  }
  if (targets.length === 0) {
    toast('当前重合群均已仅剩群主或失效号，无需精简', 'info')
    return
  }
  leavingBusy.value = true
  try {
    const ok = await askConfirm({
      title: '多号重合群精简（每群保留 1 健康号）',
      message: `共扫描 ${overlaps.length} 个重合群：将为每群保留 1 个最健康可发账号（共保留 ${keptCount} 个），并让 ${affectedGroups} 个群中多余的 ${targets.length} 条重复覆盖关系执行退群（间隔 4–10 秒）。${
        skippedCreators > 0 ? `已自动保护 ${skippedCreators} 条群主关系；` : ''
      }${skippedInvalid > 0 ? `跳过 ${skippedInvalid} 条失效号。` : ''}确认执行？`,
      confirmText: '启动重合群精简',
      danger: true,
    })
    if (!ok) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveTargets = targets.filter((t) => aliveIds.has(t.account_id))
    if (liveTargets.length === 0) {
      toast('待精简账号均已被移除，重合群精简已取消', 'info')
      return
    }
    const task = await api.startLeaveTask({
      name: `重合群精简 (${affectedGroups} 群留 1 号，退 ${liveTargets.length} 冗余)`,
      targets: liveTargets,
      interval: 4,
      interval_max: 10,
    })
    store.detailTaskId = task.id
    toast(`已启动重合群精简任务，将自动退出 ${liveTargets.length} 条冗余覆盖`, 'success')
  } catch (e: any) {
    toast(e.message || '启动重合群精简失败', 'error')
  } finally {
    leavingBusy.value = false
  }
}

/** 导出当前筛选（或勾选）的群组资产为 UTF-8 BOM CSV（内置 Excel 公式注入防护）。 */
function exportDirectoryCsv() {
  const src = selectedEntries.value.length > 0 ? selectedEntries.value : filtered.value
  if (src.length === 0) return toast('当前没有可导出的群组资产', 'info')
  const safeCell = (val: unknown): string => {
    const raw = val == null ? '' : String(val)
    const trimmed = raw.replace(/^[ \u00a0]+/, '')
    const needsGuard =
      /^[=@\t\r\n]/.test(trimmed) || (/^[+-]/.test(trimmed) && !/^[+-]\d*$/.test(trimmed))
    const s = needsGuard ? `'${raw}` : raw
    return `"${s.replace(/"/g, '""')}"`
  }
  const header = [
    '群ID',
    '群名称',
    '类型',
    '用户名',
    '链接',
    '成员数',
    '覆盖号数',
    '覆盖账号明细',
    '允许发言',
    '历史成功',
    '历史失败',
    '成功率(%)',
    '业务标签',
    '备注',
  ]
  const rows = src.map((e) => [
    e.group_id,
    e.title,
    e.group_type,
    e.username ? `@${e.username}` : '',
    e.link,
    e.participants_count ?? '',
    e.covered_accounts.length,
    e.covered_accounts
      .map((c) => `${c.account_label}(${c.status}${c.is_creator ? ',群主' : ''}${c.can_post ? ',可发' : ',只读'})`)
      .join(' | '),
    e.can_post_any ? '是' : '否',
    e.sent_ok,
    e.sent_fail,
    e.success_rate_pct ?? '',
    (e.tags || []).join(','),
    e.note || '',
  ])
  const csv =
    '\uFEFF' + [header.map(safeCell).join(','), ...rows.map((r) => r.map(safeCell).join(','))].join('\r\n')
  const blob = new Blob([csv], { type: 'text/csv;charset=utf-8;' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  const stamp = new Date().toISOString().slice(0, 10).replace(/-/g, '')
  a.href = url
  a.download = `group-directory-${stamp}.csv`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${src.length} 条群组资产 CSV`, 'success')
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- 顶部 KPI 概览卡 -->
    <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-3 lg:grid-cols-5">
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'all' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'all'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">去重群资产总数</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-[var(--ink)]">{{ liveSummary.total_groups }}</div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'postable' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'postable'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">允许发言 (Can Post)</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-emerald-700 dark:text-emerald-400">
          {{ liveSummary.postable_groups }}
        </div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'overlap' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'overlap'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">多号重合群 (≥2 号)</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-[var(--accent)]">{{ liveSummary.overlapping_groups }}</div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'low_health' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = 'low_health'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">低成功率预警 (&lt;60%)</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-rose-600 dark:text-rose-400">
          {{ liveSummary.low_health_groups }}
        </div>
      </button>
      <button
        type="button"
        class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
        :class="scopeFilter === 'tagged' ? 'ring-1 ring-[var(--accent)]' : ''"
        @click="scopeFilter = scopeFilter === 'tagged' ? 'all' : 'tagged'"
      >
        <div class="text-[11.5px] text-[var(--muted)]">已打业务标签</div>
        <div class="mt-1 tabular-nums text-xl font-bold text-[var(--ink)]">{{ liveSummary.tagged_groups }}</div>
      </button>
    </div>

    <!-- 主工具栏 + 表格 -->
    <div class="card overflow-hidden">
      <div class="space-y-3 border-b border-[var(--line-subtle)] px-5 py-4">
        <div class="flex flex-wrap items-center justify-between gap-2.5">
          <div class="flex items-center gap-2">
            <FolderKanban class="h-4 w-4 text-[var(--accent)]" />
            <div>
              <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">跨账号群组资产库</h3>
              <p class="text-xs text-[var(--muted)]">
                基于全部受权账号的已加群缓存与历史群发日志聚合，自动识别多号重合群与低成功率死群，支持按群标签防撞车一键建群发。
              </p>
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <button
              class="btn btn-xs"
              :disabled="refreshingAll || tagMutationBusy || leavingBusy || savingPreset || store.accounts.length === 0"
              title="并发刷新全部账号的已加群缓存并重新聚合群组资产库"
              @click="syncAllAccountCaches"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': refreshingAll }" />
              {{ refreshingAll ? '同步中…' : '全号同步群缓存' }}
            </button>
            <button
              class="btn btn-primary btn-xs"
              :disabled="filtered.length === 0"
              title="为每个所选群组自动分配 1 个最健康可发账号带入「批量群发」，并自动开启跨号同群防撞车"
              @click="sendSelectedToBroadcast"
            >
              <Send class="h-3 w-3" />
              {{
                selectedEntries.length > 0
                  ? `防撞车带入群发 (${selectedEntries.length})`
                  : `防撞车带入群发 (${filtered.length})`
              }}
            </button>
            <div ref="moreActionsRef" class="relative">
              <button
                type="button"
                class="btn btn-xs"
                :aria-expanded="moreActionsOpen"
                @click="moreActionsOpen = !moreActionsOpen"
              >
                <span>更多操作</span>
                <ChevronDown
                  class="h-3 w-3 opacity-70 transition-transform"
                  :class="moreActionsOpen ? 'rotate-180' : ''"
                />
              </button>
              <div
                v-if="moreActionsOpen"
                class="absolute right-0 top-full z-30 mt-1.5 w-52 rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1 shadow-lg"
              >
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="filtered.length === 0"
                  title="提取所选或当前筛选公开群的 t.me 链接一键带入「批量加群」，快速让新号镜像同步老号群矩阵"
                  @click="moreActionsOpen = false; sendSelectedToJoinGroups()"
                >
                  <UserPlus class="h-3.5 w-3.5 text-[var(--accent)]" />
                  <span>{{ selectedEntries.length > 0 ? `新号同步加群 (${selectedEntries.length})` : '带入批量加群' }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="filtered.length === 0"
                  @click="moreActionsOpen = false; sendSelectedToScrape()"
                >
                  <Crosshair class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>{{ selectedEntries.length > 0 ? `带入线索采集 (${selectedEntries.length})` : '带入线索采集' }}</span>
                </button>
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="filtered.length === 0 || refreshingAll"
                    title="按「每群 1 健康可发号防撞车」保存为可复用群发目标预设，供批量群发或定时群发一键调用"
                    @click="moreActionsOpen = false; openSavePresetModal()"
                  >
                    <BookmarkPlus class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>存为群发目标预设</span>
                  </button>
                  <div class="my-1 border-t border-[var(--line-subtle)]" />
                  <button
                    type="button"
                    class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                    :disabled="leavingBusy || refreshingAll || overlapCandidates.length === 0"
                  title="对多号重合群仅保留 1 个最健康可发账号，其余冗余非群主账号自动退群防撞车"
                  @click="moreActionsOpen = false; dedupOverlappingGroups()"
                >
                  <span class="flex items-center gap-2">
                    <Scissors class="h-3.5 w-3.5 text-amber-500" />
                    <span>重合群精简</span>
                  </span>
                  <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ overlapCandidates.length }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="publicLinksInScope.length === 0"
                  title="复制所选或当前筛选公开群/频道的去重 t.me 链接到剪贴板"
                  @click="moreActionsOpen = false; copyPublicLinks()"
                >
                  <span class="flex items-center gap-2">
                    <Copy class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>复制公开链接</span>
                  </span>
                  <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ publicLinksInScope.length }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-xs text-[var(--ink)] transition hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                  :disabled="filtered.length === 0"
                  title="导出当前筛选或勾选的群组资产为 Excel 友好 CSV"
                  @click="moreActionsOpen = false; exportDirectoryCsv()"
                >
                  <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>{{ selectedEntries.length > 0 ? `导出选中 CSV (${selectedEntries.length})` : '导出全部筛选 CSV' }}</span>
                </button>
              </div>
            </div>
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-2">
            <div class="relative">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                v-model="search"
                class="input !w-56 !py-1 !pl-8 !pr-7 !text-xs"
                placeholder="搜群名称 / @用户名 / ID / 备注…"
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
            <AppSelect
              v-model="scopeFilter"
              :options="[
                { value: 'all', label: '全部群组/频道' },
                { value: 'postable', label: '仅可发言' },
                { value: 'overlap', label: '多号重合 (≥2号)' },
                { value: 'groups', label: '仅群聊' },
                { value: 'channels', label: '仅频道' },
                { value: 'low_health', label: '低成功率 (<60%)' },
                { value: 'tagged', label: '已打业务标签' },
                { value: 'untagged', label: '尚未打标' },
              ]"
              size="xs"
              fit
            />
            <AppSelect
              v-model="sortBy"
              :options="[
                { value: 'coverage', label: '按覆盖号数排序' },
                { value: 'members', label: '按成员人数排序' },
                { value: 'sent', label: '按历史发送量排序' },
                { value: 'rate', label: '按发送成功率排序' },
              ]"
              size="xs"
              fit
            />
            <button class="btn btn-xs" :disabled="loading" @click="loadDirectory(false)">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loading }" />
              刷新
            </button>
            <button v-if="hasActiveFilters" class="btn btn-ghost btn-xs" @click="resetFilters">
              重置筛选
            </button>
          </div>
          <div class="flex items-center gap-2 text-xs text-[var(--muted)]">
            <button
              v-if="filtered.length > pageRows.length && selectedEntries.length < filtered.length"
              type="button"
              class="cursor-pointer font-medium text-[var(--accent)] hover:underline"
              @click="selectAllFiltered"
            >
              全选筛选结果 ({{ filtered.length }})
            </button>
            <span class="tabular-nums">
              展示 {{ filtered.length }} / {{ liveEntries.length }} 个群资产
            </span>
          </div>
        </div>

        <!-- 群业务标签快捷芯片 -->
        <div
          v-if="allTagsWithCounts.length > 0"
          class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5 text-xs"
        >
          <span class="text-[11.5px] font-medium text-[var(--muted)]">群标签：</span>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              tagFilter === ''
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="tagFilter = ''"
          >
            全部
          </button>
          <button
            v-for="t in allTagsWithCounts"
            :key="t.tag"
            type="button"
            class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              tagFilter === t.tag
                ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="tagFilter = tagFilter === t.tag ? '' : t.tag"
          >
            #{{ t.tag }} <span class="tabular-nums opacity-75">({{ t.count }})</span>
          </button>
          <button
            type="button"
            class="ml-auto inline-flex cursor-pointer items-center gap-1 rounded-[4px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--muted)] transition hover:border-[var(--accent)] hover:text-[var(--accent)]"
            title="跨页重命名、合并重复群标签或全库移除过期群标签"
            @click="openGroupTagManager"
          >
            <Tag class="h-3 w-3" />
            管理标签
          </button>
        </div>

        <!-- 多选批量打标栏 -->
        <div
          v-if="selectedEntries.length > 0"
          class="flex flex-wrap items-center gap-2 rounded-[6px] bg-[var(--accent-soft)] px-3 py-2 text-xs"
        >
          <span class="font-semibold text-[var(--accent)] tabular-nums">
            已选 {{ selectedEntries.length }} 个群<template v-if="selectedIds.size > selectedEntries.length">（另有 {{ selectedIds.size - selectedEntries.length }} 个在筛选外）</template>：
          </span>
          <AppSelect
            v-model="batchTagMode"
            :options="[
              { value: 'add', label: '追加标签' },
              { value: 'set', label: '覆盖标签' },
              { value: 'remove', label: '移除标签' },
            ]"
            size="xs"
            surface="card"
            fit
          />
          <input
            v-model="batchTagsText"
            class="input !w-48 !bg-[var(--surface)] !py-1 !text-xs"
            placeholder="输入标签，逗号分隔（如：币圈高活）"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); applyBatchTags() } }"
          />
          <button class="btn btn-primary btn-xs" :disabled="tagMutationBusy" @click="applyBatchTags">
            <Tag class="h-3 w-3" />
            {{ batchBusy ? '更新中…' : '应用群标签' }}
          </button>
          <button
            class="btn btn-danger btn-xs"
            :disabled="leavingBusy || refreshingAll"
            title="批量退出所选群组的全部非群主覆盖账号（群主身份自动跳过保护）"
            @click="leaveSelectedGroups"
          >
            <LogOut class="h-3 w-3" />
            {{ leavingBusy ? '启动中…' : '一键退选定群' }}
          </button>
          <button class="btn btn-ghost btn-xs ml-auto" @click="selectedIds = new Set()">取消勾选</button>
        </div>
      </div>

      <div class="table-wrap max-h-[560px] overflow-y-auto">
        <div v-if="loading && entries.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
          正在聚合全站群组资产…
        </div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th class="w-9">
                <input
                  type="checkbox"
                  :checked="allPageSelected"
                  title="全选/取消当前页"
                  @change="toggleCurrentPage"
                />
              </th>
              <th>群组 / 频道</th>
              <th>规模与权限</th>
              <th>覆盖账号</th>
              <th>历史群发健康度</th>
              <th>业务标签与备注</th>
              <th class="w-24 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="filtered.length === 0">
              <td colspan="7" class="py-14 text-center text-xs text-[var(--muted)]">
                <div class="flex flex-col items-center justify-center gap-2">
                  <span>
                    {{
                      liveEntries.length === 0
                        ? '暂无已缓存的群组资产，请先在账号管理或点击右上角「全号同步群缓存」拉取各账号已加群列表。'
                        : '当前筛选条件下没有匹配的群组资产。'
                    }}
                  </span>
                  <button
                    v-if="liveEntries.length > 0 && hasActiveFilters"
                    type="button"
                    class="btn btn-xs"
                    @click="resetFilters"
                  >
                    重置筛选
                  </button>
                </div>
              </td>
            </tr>
            <tr v-for="e in pageRows" :key="e.group_id">
              <td>
                <input
                  type="checkbox"
                  :checked="selectedIds.has(e.group_id)"
                  @change="toggleRow(e.group_id)"
                />
              </td>
              <td>
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="text-xs font-semibold text-[var(--ink)]">{{ e.title }}</span>
                  <span class="badge badge-gray !text-[10.5px]">{{ e.group_type }}</span>
                </div>
                <div class="mono mt-0.5 flex flex-wrap items-center gap-1 text-[11px] text-[var(--muted)]">
                  <template v-if="e.username">
                    <span class="text-[var(--accent)]">@{{ e.username }}</span>
                    <button
                      type="button"
                      class="inline-flex h-4 w-4 items-center justify-center rounded text-[var(--muted)] transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                      :title="`复制公开链接 https://t.me/${e.username}`"
                      @click="copySingleGroupLink(e.username)"
                    >
                      <Copy class="h-2.5 w-2.5" />
                    </button>
                    <span>·</span>
                  </template>
                  <button
                    type="button"
                    class="cursor-pointer rounded px-0.5 transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                    :title="`点击复制群组 ID：${e.group_id}`"
                    @click="copyGroupId(e.group_id)"
                  >
                    ID {{ e.group_id }}
                  </button>
                </div>
              </td>
              <td>
                <div class="tabular-nums text-xs font-medium text-[var(--ink)]">
                  {{ e.participants_count != null ? `${e.participants_count.toLocaleString()} 人` : '人数未知' }}
                </div>
                <span
                  class="badge mt-0.5 !text-[10.5px]"
                  :class="e.can_post_any ? 'badge-green' : 'badge-gray'"
                >
                  {{ e.can_post_any ? '允许发言' : '只读/禁言' }}
                </span>
              </td>
              <td>
                <button
                  type="button"
                  class="badge cursor-pointer tabular-nums transition hover:opacity-80"
                  :class="e.covered_accounts.length >= 2 ? 'badge-blue' : 'badge-gray'"
                  title="点击查看覆盖该群的全部账号明细"
                  @click="inspectEntry = e"
                >
                  <Users class="mr-1 inline h-3 w-3" />
                  {{ e.covered_accounts.length }} 个号
                </button>
              </td>
              <td class="tabular-nums text-xs">
                <template v-if="e.sent_ok + e.sent_fail > 0">
                  <div class="flex items-center gap-1.5">
                    <span class="badge" :class="rateBadgeClass(e)">
                      {{ e.success_rate_pct }}%
                    </span>
                    <span class="text-[11px] text-[var(--muted)]">
                      {{ e.sent_ok }}成 / {{ e.sent_fail }}败
                    </span>
                  </div>
                </template>
                <span v-else class="text-[11.5px] text-[var(--muted)]">暂无发送记录</span>
              </td>
              <td class="max-w-[240px]">
                <div class="flex flex-wrap items-center gap-1">
                  <button
                    v-for="tg in e.tags"
                    :key="tg"
                    type="button"
                    class="badge badge-amber cursor-pointer !text-[10.5px] transition hover:opacity-80"
                    :title="`点击按群标签 #${tg} 筛选`"
                    @click="tagFilter = tagFilter === tg ? '' : tg"
                  >
                    #{{ tg }}
                  </button>
                  <span v-if="e.note" class="truncate text-xs text-[var(--ink-secondary)]" :title="e.note">
                    {{ e.note }}
                  </span>
                  <span v-if="e.tags.length === 0 && !e.note" class="text-xs text-[var(--muted)]">—</span>
                </div>
              </td>
              <td class="text-right">
                <button class="btn btn-xs" title="编辑群业务标签与备注" @click="openMetaEditor(e)">
                  <Pencil class="h-3 w-3" />
                  标注
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <div
        v-if="filtered.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3 text-xs text-[var(--muted)]"
      >
        <div class="flex items-center gap-2.5">
          <span class="tabular-nums">第 {{ page }} / {{ totalPages }} 页 · 共 {{ filtered.length }} 项</span>
          <AppSelect
            v-model="pageSize"
            :options="[
              { value: 20, label: '20 条/页' },
              { value: 50, label: '50 条/页' },
              { value: 100, label: '100 条/页' },
            ]"
            size="xs"
            fit
            align="right"
            tabular
            @change="page = 1"
          />
        </div>
        <div class="flex gap-2">
          <button class="btn btn-xs" :disabled="page <= 1" @click="page--">上一页</button>
          <button class="btn btn-xs" :disabled="page >= totalPages" @click="page++">下一页</button>
        </div>
      </div>
    </div>

    <!-- 单群标签与备注编辑弹窗 -->
    <div
      v-if="editingEntry"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!savingMeta && (editingEntry = null)"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">编辑群组资产标注</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">{{ editingEntry.title }} (ID {{ editingEntry.group_id }})</p>
          </div>
          <button class="btn btn-ghost btn-xs" :disabled="savingMeta" @click="editingEntry = null">
            <X class="h-4 w-4" />
          </button>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">业务标签（逗号或空格分隔）</label>
          <input
            v-model="editTagsDraft"
            class="input text-xs"
            placeholder="例如：币圈高活, 欧美大群, 严格限流"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">群规则 / 投放备注</label>
          <textarea
            v-model="editNoteDraft"
            rows="3"
            class="textarea text-xs"
            placeholder="例如：禁发外链，每天早晚各发一次即可…"
          ></textarea>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn btn-sm" :disabled="savingMeta" @click="editingEntry = null">取消</button>
          <button class="btn btn-primary btn-sm" :disabled="tagMutationBusy" @click="saveMetaEditor">
            {{ savingMeta ? '保存中…' : '保存标注' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 覆盖账号明细弹窗 -->
    <div
      v-if="liveInspectEntry"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="inspectEntry = null"
    >
      <div class="modal-panel w-full max-w-lg space-y-3 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15px] font-semibold text-[var(--ink)]">
              覆盖「{{ liveInspectEntry.title }}」的账号列表 ({{ liveInspectEntry.covered_accounts.length }})
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              多号同群时建议在批量群发开启「跨号同群防撞车」，或在批量退群移除冗余覆盖号。
            </p>
          </div>
          <button class="btn btn-ghost btn-xs" @click="inspectEntry = null">
            <X class="h-4 w-4" />
          </button>
        </div>
        <div class="max-h-72 space-y-1.5 overflow-y-auto">
          <div
            v-for="c in liveInspectEntry.covered_accounts"
            :key="c.account_id"
            class="flex items-center justify-between rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs"
          >
            <div>
              <span class="font-medium text-[var(--ink)]">{{ c.account_label }}</span>
              <button
                v-if="c.phone"
                type="button"
                class="mono ml-2 cursor-pointer text-[11px] text-[var(--muted)] transition hover:text-[var(--accent)] hover:underline"
                title="点击前往账号管理定位该账号"
                @click="jumpToAccount(c.phone)"
              >
                {{ c.phone }}
              </button>
            </div>
            <div class="flex items-center gap-1.5">
              <span class="badge" :class="c.status === '可用' ? 'badge-green' : 'badge-gray'">
                {{ c.status }}
              </span>
              <span class="badge" :class="c.can_post ? 'badge-blue' : 'badge-gray'">
                {{ c.can_post ? '可发言' : '只读' }}
              </span>
              <span v-if="c.is_creator" class="badge badge-amber">群主</span>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- 存为防撞车群发预设弹窗 -->
    <div
      v-if="showSavePresetModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!savingPreset && (showSavePresetModal = false)"
    >
      <div class="modal-panel w-full max-w-md space-y-4 p-6">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">保存为可复用群发目标预设</h3>
          <p class="mt-1 text-xs text-[var(--muted)]">
            已按「每群分配 1 个最健康可发账号 + 均衡分摊防过载」生成
            <strong class="tabular-nums text-[var(--ink)]">{{ presetPreviewTargets.length }}</strong> 个目标（分摊给
            <strong class="tabular-nums text-[var(--ink)]">{{ presetAccountCount }}</strong> 个号，单号最多
            <strong class="tabular-nums text-[var(--ink)]">{{ presetMaxPerAccount }}</strong> 群{{
              presetSkippedNoPost > 0 ? `，自动跳过只读/禁言群 ${presetSkippedNoPost} 个` : ''
            }}），保存后可在「批量群发 → 目标预设」随时一键载入。
          </p>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">预设方案名称</label>
          <input
            v-model="presetNameDraft"
            class="input"
            placeholder="例如：北美币圈高活群组"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); confirmSavePreset() } }"
          />
        </div>
        <div class="flex justify-end gap-2">
          <button type="button" class="btn btn-sm" :disabled="savingPreset" @click="showSavePresetModal = false">取消</button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="savingPreset || !presetNameDraft.trim()"
            @click="confirmSavePreset"
          >
            <BookmarkPlus class="h-3.5 w-3.5" />
            {{ savingPreset ? '保存中…' : '确认保存预设' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 群组资产标签全局治理弹窗（改名 / 合并 / 移除） -->
    <div
      v-if="showTagManageModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!manageTagBusy && (showTagManageModal = false)"
    >
      <div class="modal-panel w-full max-w-lg space-y-4 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">群组标签治理（改名 / 合并 / 移除）</h3>
            <p class="mt-1 text-xs text-[var(--muted)]">
              跨页一键重命名、合并重复群标签或移除过期活动标签，保留各群备注及其他既有标签。
            </p>
          </div>
          <button type="button" class="btn btn-ghost btn-xs" :disabled="manageTagBusy" @click="showTagManageModal = false">
            <X class="h-4 w-4" />
          </button>
        </div>

        <div
          v-if="allTagsWithCounts.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] px-4 py-6 text-center text-xs text-[var(--muted)]"
        >
          当前暂无已使用的群组业务标签。
        </div>

        <template v-else>
          <div class="max-h-56 divide-y divide-[var(--line-subtle)] overflow-y-auto rounded-[6px] border border-[var(--line-subtle)]">
            <div
              v-for="item in allTagsWithCounts"
              :key="item.tag"
              class="flex items-center justify-between gap-2 px-3 py-2 text-xs transition-colors"
              :class="
                manageFromTag === item.tag ? 'bg-[var(--accent-soft)]' : 'hover:bg-[var(--surface-hover)]'
              "
            >
              <div class="flex min-w-0 items-center gap-2">
                <span class="truncate font-medium text-[var(--ink)]">#{{ item.tag }}</span>
                <span class="badge badge-gray shrink-0 tabular-nums">{{ item.count }} 群</span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="tagMutationBusy"
                  @click="selectGroupTagToRename(item.tag)"
                >
                  <Pencil class="h-3 w-3" />
                  改名 / 合并
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-rose-700 hover:bg-rose-500/10 dark:text-rose-300"
                  :disabled="tagMutationBusy"
                  title="从当前可见全部群组中移除此标签"
                  @click="submitDeleteGroupTag(item.tag, item.count)"
                >
                  <Trash2 class="h-3 w-3" />
                  移除
                </button>
              </div>
            </div>
          </div>

          <div
            v-if="manageFromTag"
            class="space-y-3 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5"
          >
            <div class="flex items-center justify-between gap-2 text-xs">
              <span class="inline-flex items-center gap-1.5 font-semibold text-[var(--ink)]">
                <ArrowRightLeft class="h-3.5 w-3.5 text-[var(--accent)]" />
                重命名或合并群标签：<code>#{{ manageFromTag }}</code>
              </span>
              <button
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-[var(--ink)]"
                @click="manageFromTag = ''; manageToTag = ''"
              >
                取消选中
              </button>
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
                目标群标签名（输入已有群标签名将自动合并去重）
              </label>
              <input
                v-model="manageToTag"
                class="input"
                maxlength="24"
                placeholder="例如：北美币圈高活"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitRenameGroupTag() } }"
              />
            </div>
            <div v-if="otherMergeGroupTags.length > 0" class="space-y-1">
              <div class="text-[11px] text-[var(--muted)]">快速合并到已有群标签：</div>
              <div class="flex flex-wrap gap-1.5">
                <button
                  v-for="item in otherMergeGroupTags.slice(0, 12)"
                  :key="`gmerge-${item.tag}`"
                  type="button"
                  class="cursor-pointer rounded-[4px] bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                  @click="manageToTag = item.tag"
                >
                  → #{{ item.tag }}
                </button>
              </div>
            </div>
            <div class="flex justify-end gap-2">
              <button
                type="button"
                class="btn btn-sm"
                :disabled="manageTagBusy"
                @click="manageFromTag = ''; manageToTag = ''"
              >
                重置
              </button>
              <button
                type="button"
                class="btn btn-primary btn-sm"
                :disabled="
                  tagMutationBusy ||
                  !manageToTag.trim().replace(/^#+/, '').trim() ||
                  manageToTag.trim().replace(/^#+/, '').trim() === manageFromTag
                "
                @click="submitRenameGroupTag"
              >
                {{ manageTagBusy ? '处理中…' : '确认改名 / 合并' }}
              </button>
            </div>
          </div>
        </template>

        <div class="flex justify-end">
          <button type="button" class="btn btn-sm" :disabled="manageTagBusy" @click="showTagManageModal = false">关闭</button>
        </div>
      </div>
    </div>
  </div>
</template>
