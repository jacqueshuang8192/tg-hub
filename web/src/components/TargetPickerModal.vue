<script setup lang="ts">
/**
 * 跨账号群组目标选择器弹窗：支持按账号批量刷新已加群、搜索筛选及目标预设方案保存/载入。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import {
  Bookmark,
  Check,
  Download,
  Layers,
  Pencil,
  Plus,
  RefreshCw,
  Save,
  Search,
  Tag,
  Trash2,
  Upload,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  isAccountTempRestricted,
  isAccountUnavailable,
  type BroadcastTarget,
  type JoinedGroupInfo,
  type TargetPreset,
} from '../api/client'
import { askConfirm, refreshPresets, store, toast } from '../stores/app'
import { useEscapeKey } from '../composables/useEscapeKey'
import AppSelect from './AppSelect.vue'

const props = defineProps<{
  open: boolean
  title?: string
  single?: boolean
  groupsOnly?: boolean
  initialTargets?: BroadcastTarget[]
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'confirm', targets: BroadcastTarget[]): void
}>()

useEscapeKey(
  () => props.open,
  () => {
    if (editingPresetId.value) {
      if (!renamingPreset.value) editingPresetId.value = ''
      return
    }
    if (showPresets.value) {
      if (!isPresetMutationBusy.value) showPresets.value = false
      return
    }
    if (!isPresetMutationBusy.value) emit('close')
  },
)

const activeAccountId = ref('')
const accountTagFilter = ref('')
const availableAccountTags = computed(() => {
  const set = new Set<string>()
  for (const acc of store.accounts) {
    for (const t of acc.tags || []) {
      const clean = t.trim()
      if (clean) set.add(clean)
    }
  }
  return Array.from(set).sort()
})
const filteredAccounts = computed(() => {
  const tag = accountTagFilter.value.trim().toLowerCase()
  if (!tag) return store.accounts
  return store.accounts.filter((a) => (a.tags || []).some((t) => t.trim().toLowerCase() === tag))
})
const selectedCountByAccount = computed(() => {
  const counts = new Map<string, number>()
  for (const t of Object.values(selectedMap.value)) {
    counts.set(t.account_id, (counts.get(t.account_id) || 0) + 1)
  }
  return counts
})
const accountOptions = computed(() =>
  filteredAccounts.value.map((acc) => {
    const cnt = selectedCountByAccount.value.get(acc.id) || 0
    return {
      value: acc.id,
      label:
        cnt > 0
          ? `${accountLabel(acc)} (${acc.status} · 已选 ${cnt})`
          : `${accountLabel(acc)} (${acc.status})`,
    }
  }),
)
const groupsByAccount = ref<
  Record<
    string,
    {
      fetched_at: string
      complete: boolean
      note: string
      groups: JoinedGroupInfo[]
      write_blocks?: Record<string, string>
    }
  >
>({})
const loadingAccount = ref(false)
const loadingCached = ref(false)
const batchRefreshing = ref(false)
const search = ref('')
const onlyPostable = ref(false)
const hideArchived = ref(false)
const minMembers = ref<number | string>('')
const selectedMap = ref<Record<string, BroadcastTarget>>({})

// Target presets state
const showPresets = ref(false)
const activePresetId = ref('')
const presetName = ref('')
const savingPreset = ref(false)
const deletingPresetId = ref<string | null>(null)
const selectedPresetIds = ref<string[]>([])
const batchDeletingPresets = ref(false)
const importingPresets = ref(false)
const presetImportInput = ref<HTMLInputElement | null>(null)
const editingPresetId = ref('')
const editingPresetName = ref('')
const renamingPreset = ref(false)
const isPresetMutationBusy = computed(
  () =>
    savingPreset.value ||
    renamingPreset.value ||
    batchDeletingPresets.value ||
    importingPresets.value ||
    Boolean(deletingPresetId.value),
)
let isUnmounted = false
let loadCachedSeq = 0
let skipNextAccountWatch = false

onBeforeUnmount(() => {
  isUnmounted = true
  loadCachedSeq += 1
  loadSeqByAccount.clear()
})

/** 统一目标唯一键（包含可选论坛子话题 ID，避免同群多子话题在打开弹窗或套用预设时互相覆盖丢失）。 */
function targetKey(aid: string, gid: number, topicId?: number | null): string {
  return topicId && topicId > 0 ? `${aid}:${gid}:t${topicId}` : `${aid}:${gid}`
}

function togglePresetChecked(id: string) {
  if (selectedPresetIds.value.includes(id)) {
    selectedPresetIds.value = selectedPresetIds.value.filter((x) => x !== id)
  } else {
    selectedPresetIds.value = [...selectedPresetIds.value, id]
  }
}

watch(
  () => props.open,
  async (val) => {
    if (!val) return
    search.value = ''
    onlyPostable.value = false
    hideArchived.value = false
    minMembers.value = ''
    accountTagFilter.value = ''
    showPresets.value = false
    editingPresetId.value = ''
    activePresetId.value = ''
    presetName.value = ''
    selectedPresetIds.value = []
    const nextMap: Record<string, BroadcastTarget> = {}
    for (const t of props.initialTargets || []) {
      nextMap[targetKey(t.account_id, t.group_id, t.topic_id)] = { ...t }
    }
    selectedMap.value = nextMap
    // 若当前选中账号为空或已被删除，则自动回退至首个可用账号，避免触发 404
    const prevAid = activeAccountId.value
    if (
      store.accounts.length > 0 &&
      (!activeAccountId.value || !store.accounts.some((a) => a.id === activeAccountId.value))
    ) {
      skipNextAccountWatch = true
      activeAccountId.value = store.accounts[0].id
    } else if (store.accounts.length === 0) {
      activeAccountId.value = ''
    }
    if (activeAccountId.value && (activeAccountId.value === prevAid || skipNextAccountWatch)) {
      await loadCached(activeAccountId.value)
    }
  },
)

watch(accountTagFilter, () => {
  const pool = filteredAccounts.value
  if (pool.length === 0) {
    activeAccountId.value = ''
    return
  }
  if (!pool.some((a) => a.id === activeAccountId.value)) {
    activeAccountId.value = pool[0].id
  }
})

watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    const validIds = new Set(accs.map((a) => a.id))
    let mapChanged = false
    const nextMap: Record<string, BroadcastTarget> = {}
    for (const [k, t] of Object.entries(selectedMap.value)) {
      if (validIds.has(t.account_id)) nextMap[k] = t
      else mapChanged = true
    }
    if (mapChanged) selectedMap.value = nextMap
    if (activeAccountId.value && !validIds.has(activeAccountId.value)) {
      activeAccountId.value = filteredAccounts.value[0]?.id || ''
    }
  },
)

watch(
  () => store.presets,
  (list) => {
    const valid = new Set(list.map((p) => p.id))
    if (selectedPresetIds.value.some((id) => !valid.has(id))) {
      selectedPresetIds.value = selectedPresetIds.value.filter((id) => valid.has(id))
    }
    if (activePresetId.value && !valid.has(activePresetId.value)) {
      activePresetId.value = ''
    }
    if (editingPresetId.value && !valid.has(editingPresetId.value)) {
      editingPresetId.value = ''
    }
  },
)

watch(activeAccountId, async (aid) => {
  if (skipNextAccountWatch) {
    skipNextAccountWatch = false
    return
  }
  if (props.open && aid) await loadCached(aid)
})

const loadSeqByAccount = new Map<string, number>()

function bumpAccountLoadSeq(aid: string): number {
  const next = (loadSeqByAccount.get(aid) || 0) + 1
  loadSeqByAccount.set(aid, next)
  return next
}

async function loadCached(aid: string) {
  const seq = bumpAccountLoadSeq(aid)
  const globalSeq = ++loadCachedSeq
  loadingCached.value = true
  try {
    const res = await api.getJoinedGroups(aid)
    if (isUnmounted || !props.open || loadSeqByAccount.get(aid) !== seq) return
    groupsByAccount.value[aid] = res
  } catch (e: any) {
    if (!isUnmounted && props.open && loadSeqByAccount.get(aid) === seq && activeAccountId.value === aid) {
      toast(e?.message || '读取群组缓存失败', 'error')
    }
  } finally {
    if (!isUnmounted && globalSeq === loadCachedSeq) loadingCached.value = false
  }
}

async function refreshLive() {
  if (loadingAccount.value) return
  // 仅递增目标账号自身的缓存序列号，避免刷新账号 A 时误杀或冻结切换后账号 B 的 loadCached 状态
  const targetAccountId = activeAccountId.value
  if (!targetAccountId) return
  bumpAccountLoadSeq(targetAccountId)
  if (activeAccountId.value === targetAccountId) {
    ++loadCachedSeq
    loadingCached.value = false
  }
  loadingAccount.value = true
  try {
    const res = await api.refreshJoinedGroups(targetAccountId)
    if (isUnmounted) return
    bumpAccountLoadSeq(targetAccountId)
    groupsByAccount.value[targetAccountId] = res
    if (activeAccountId.value === targetAccountId) {
      ++loadCachedSeq
      loadingCached.value = false
    }
    if (props.open) toast(`读取完成，共 ${res.groups.length} 个群组/频道`, 'success')
  } catch (e: any) {
    if (!isUnmounted && props.open) toast(e?.message || '读取失败', 'error')
  } finally {
    if (!isUnmounted) loadingAccount.value = false
  }
}

async function refreshAllAccounts() {
  if (batchRefreshing.value) return
  const validIds = filteredAccounts.value
    .filter((a) => !isAccountUnavailable(a.status))
    .map((a) => a.id)
  if (validIds.length === 0) {
    return toast(
      accountTagFilter.value
        ? `分组 #${accountTagFilter.value} 下暂无可刷新的健康账号`
        : '当前没有可刷新的账号',
      'error',
    )
  }
  batchRefreshing.value = true
  try {
    const res = await api.batchRefreshGroups(validIds)
    if (isUnmounted) return
    let okCount = 0
    for (const r of res.results) {
      if (r.ok) {
        okCount += 1
        bumpAccountLoadSeq(r.account_id)
        groupsByAccount.value[r.account_id] = {
          fetched_at: r.fetched_at || '',
          complete: Boolean(r.complete),
          note: r.note,
          groups: r.groups,
          write_blocks: r.write_blocks || {},
        }
        if (activeAccountId.value === r.account_id) {
          ++loadCachedSeq
          loadingCached.value = false
        }
      }
    }
    if (props.open) toast(`批量刷新完成：成功 ${okCount} / ${res.results.length} 个账号`, 'success')
  } catch (e: any) {
    if (!isUnmounted && props.open) toast(e?.message || '批量刷新失败', 'error')
  } finally {
    if (!isUnmounted) batchRefreshing.value = false
  }
}

async function saveCurrentPreset(overwriteActive = false) {
  if (isPresetMutationBusy.value) return
  if (selectedList.value.length === 0) return toast('请先勾选至少一个目标', 'error')
  const name = presetName.value.trim()
  if (!name) return toast('请填写目标组方案名称', 'error')
  const wasOverwrite = Boolean(overwriteActive && activePresetId.value)
  savingPreset.value = true
  try {
    const saved = await api.savePreset({
      id: wasOverwrite ? activePresetId.value : undefined,
      name,
      targets: selectedList.value,
    })
    await refreshPresets()
    if (isUnmounted) return
    activePresetId.value = saved.id
    presetName.value = saved.name
    toast(
      wasOverwrite
        ? `目标组方案「${saved.name}」已覆盖更新`
        : `目标组方案「${saved.name}」已保存`,
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存方案失败', 'error')
  } finally {
    if (!isUnmounted) savingPreset.value = false
  }
}

function startRenamePreset(p: TargetPreset) {
  if (isPresetMutationBusy.value) return
  editingPresetId.value = p.id
  editingPresetName.value = p.name
}

async function submitRenamePreset(p: TargetPreset) {
  if (isPresetMutationBusy.value) return
  const nextName = editingPresetName.value.trim()
  if (!nextName) return toast('方案名称不能为空', 'error')
  if (nextName === p.name) {
    editingPresetId.value = ''
    return
  }
  renamingPreset.value = true
  try {
    await api.savePreset({ id: p.id, name: nextName, targets: p.targets })
    await refreshPresets()
    if (isUnmounted) return
    if (activePresetId.value === p.id) presetName.value = nextName
    editingPresetId.value = ''
    toast(`方案已重命名为「${nextName}」`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重命名方案失败', 'error')
  } finally {
    if (!isUnmounted) renamingPreset.value = false
  }
}

function applyPreset(preset: TargetPreset, merge = false) {
  const validAccIds = new Set(store.accounts.map((a) => a.id))
  const nextMap: Record<string, BroadcastTarget> = merge ? { ...selectedMap.value } : {}
  let added = 0
  let skippedMissingAcc = 0
  let skippedChannels = 0
  for (const t of preset.targets) {
    if (!validAccIds.has(t.account_id)) {
      skippedMissingAcc += 1
      continue
    }
    if (props.groupsOnly && t.group_type === '频道') {
      skippedChannels += 1
      continue
    }
    const k = targetKey(t.account_id, t.group_id, t.topic_id)
    if (!nextMap[k]) added += 1
    nextMap[k] = { ...t }
  }
  selectedMap.value = nextMap
  if (!merge) {
    activePresetId.value = preset.id
    presetName.value = preset.name
    showPresets.value = false
  }
  const extraNotes: string[] = []
  if (skippedMissingAcc > 0) extraNotes.push(`跳过已移除账号 ${skippedMissingAcc} 条`)
  if (skippedChannels > 0) extraNotes.push(`过滤频道 ${skippedChannels} 条`)
  const suffix = extraNotes.length > 0 ? `（${extraNotes.join('，')}）` : ''
  toast(
    merge
      ? `已叠加方案「${preset.name}」（新增 ${added} 个目标，累计 ${Object.keys(nextMap).length} 个）${suffix}`
      : `已载入方案「${preset.name}」（共 ${Object.keys(nextMap).length} 个目标）${suffix}`,
    'success',
  )
}

async function batchDeleteCheckedPresets() {
  if (isPresetMutationBusy.value || selectedPresetIds.value.length === 0) return
  const validIds = selectedPresetIds.value.filter((id) => store.presets.some((p) => p.id === id))
  if (validIds.length === 0) {
    selectedPresetIds.value = []
    return
  }
  batchDeletingPresets.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${validIds.length} 个目标组方案`,
      message: `确认永久删除已勾选的 ${validIds.length} 个目标组方案？删除后无法恢复。`,
      confirmText: `确认删除 (${validIds.length})`,
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.batchDeletePresets(validIds)
    if (isUnmounted) return
    if (activePresetId.value && validIds.includes(activePresetId.value)) {
      activePresetId.value = ''
      presetName.value = ''
    }
    if (editingPresetId.value && validIds.includes(editingPresetId.value)) {
      editingPresetId.value = ''
    }
    selectedPresetIds.value = []
    await refreshPresets()
    if (!isUnmounted) toast(`已批量删除 ${res.deleted} 个目标组方案`, res.deleted > 0 ? 'success' : 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除方案失败', 'error')
  } finally {
    if (!isUnmounted) batchDeletingPresets.value = false
  }
}

function exportPresetsJson() {
  if (store.presets.length === 0) return toast('当前暂无可导出的目标组方案', 'info')
  const payload = store.presets.map((p) => ({
    name: p.name,
    targets: p.targets,
  }))
  const blob = new Blob([JSON.stringify(payload, null, 2) + '\n'], {
    type: 'application/json;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-target-presets-${Date.now()}.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${payload.length} 个目标组方案 JSON`, 'success')
}

async function onImportPresetsJson(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  if (!file || isPresetMutationBusy.value) {
    input.value = ''
    return
  }
  if (file.size > 2 * 1024 * 1024) {
    toast('方案 JSON 文件请勿超过 2MB', 'error')
    input.value = ''
    return
  }
  importingPresets.value = true
  let imported = 0
  try {
    const parsed = JSON.parse(await file.text())
    if (!Array.isArray(parsed)) {
      throw new Error('JSON 根节点必须是目标组方案数组 [{ name, targets }]')
    }
    const validAccIds = new Set(store.accounts.map((a) => a.id))
    let skipped = 0
    for (const row of parsed.slice(0, 50)) {
      const name = String(row?.name ?? '').trim()
      const rawTargets = Array.isArray(row?.targets) ? row.targets : []
      const cleanTargets = rawTargets.filter(
        (t: any) =>
          t &&
          typeof t.account_id === 'string' &&
          validAccIds.has(t.account_id) &&
          typeof t.group_id === 'number' &&
          Number.isFinite(t.group_id) &&
          t.group_id !== 0,
      )
      if (!name || cleanTargets.length === 0) {
        skipped += 1
        continue
      }
      await api.savePreset({ name, targets: cleanTargets })
      imported += 1
    }
    await refreshPresets()
    if (!isUnmounted) {
      toast(
        `已导入 ${imported} 个目标组方案${skipped > 0 ? `（跳过无效或无本地账号方案 ${skipped} 个）` : ''}`,
        imported > 0 ? 'success' : 'info',
      )
    }
  } catch (err: any) {
    if (imported > 0) await refreshPresets().catch(() => {})
    if (!isUnmounted) toast(err?.message || '导入目标组方案 JSON 失败', 'error')
  } finally {
    if (!isUnmounted) importingPresets.value = false
    input.value = ''
  }
}

async function removePreset(preset: TargetPreset) {
  if (isPresetMutationBusy.value) return
  deletingPresetId.value = preset.id
  try {
    const ok = await askConfirm({
      title: `删除常用目标组方案「${preset.name}」`,
      message: `确认删除包含 ${preset.targets.length} 个目标的方案「${preset.name}」？删除后无法恢复。`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deletePreset(preset.id)
    if (isUnmounted) return
    selectedPresetIds.value = selectedPresetIds.value.filter((id) => id !== preset.id)
    if (activePresetId.value === preset.id) {
      activePresetId.value = ''
      presetName.value = ''
    }
    if (editingPresetId.value === preset.id) editingPresetId.value = ''
    await refreshPresets()
    if (!isUnmounted) toast('方案已删除', 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除方案失败', 'error')
  } finally {
    if (!isUnmounted) deletingPresetId.value = null
  }
}

const currentMeta = computed(() => groupsByAccount.value[activeAccountId.value] || null)

function writeBlockReason(aid: string, gid: number): string {
  return groupsByAccount.value[aid]?.write_blocks?.[String(gid)] || ''
}

const currentWriteBlockedCount = computed(() => {
  const list = currentMeta.value?.groups || []
  const aid = activeAccountId.value
  if (!aid) return 0
  return list.filter((g) => Boolean(writeBlockReason(aid, g.id))).length
})

const visibleGroups = computed(() => {
  const list = currentMeta.value?.groups || []
  const aid = activeAccountId.value
  const q = search.value.trim().toLowerCase()
  const minM = Number(minMembers.value) || 0
  return list.filter((g) => {
    if (props.groupsOnly && g.is_broadcast) return false
    if (onlyPostable.value && (!g.can_post || Boolean(writeBlockReason(aid, g.id)))) return false
    if (hideArchived.value && g.archived) return false
    if (minM > 0 && (g.participants_count ?? 0) < minM) return false
    if (!q) return true
    return (
      g.title.toLowerCase().includes(q) ||
      String(g.id).includes(q) ||
      g.link.toLowerCase().includes(q)
    )
  })
})

function groupEntryKeys(aid: string, gid: number): string[] {
  const exact = `${aid}:${gid}`
  const topicPrefix = `${aid}:${gid}:t`
  return Object.keys(selectedMap.value).filter((k) => k === exact || k.startsWith(topicPrefix))
}

function isChecked(gid: number) {
  return groupEntryKeys(activeAccountId.value, gid).length > 0
}

function topicIdsForGroup(gid: number): number[] {
  return groupEntryKeys(activeAccountId.value, gid)
    .map((k) => selectedMap.value[k]?.topic_id)
    .filter((id): id is number => typeof id === 'number' && id > 0)
}

function toggleGroup(g: JoinedGroupInfo) {
  const aid = activeAccountId.value
  const acc = store.accounts.find((a) => a.id === aid)
  if (!acc) return
  const k = targetKey(aid, g.id)
  if (props.single) {
    selectedMap.value = {
      [k]: {
        account_id: aid,
        account_label: accountLabel(acc),
        group_id: g.id,
        group_title: g.title,
        group_type: g.group_type,
        access_hash: g.access_hash,
        peer_kind: g.peer_kind,
      },
    }
    return
  }
  const existingKeys = groupEntryKeys(aid, g.id)
  if (existingKeys.length > 0) {
    for (const ek of existingKeys) delete selectedMap.value[ek]
  } else {
    selectedMap.value[k] = {
      account_id: aid,
      account_label: accountLabel(acc),
      group_id: g.id,
      group_title: g.title,
      group_type: g.group_type,
      access_hash: g.access_hash,
      peer_kind: g.peer_kind,
    }
  }
}

function selectAllVisible() {
  const aid = activeAccountId.value
  const acc = store.accounts.find((a) => a.id === aid)
  if (!acc) return
  for (const g of visibleGroups.value) {
    // 若该群已带论坛子话题或已勾选，保留原目标不覆盖
    if (groupEntryKeys(aid, g.id).length > 0) continue
    selectedMap.value[targetKey(aid, g.id)] = {
      account_id: aid,
      account_label: accountLabel(acc),
      group_id: g.id,
      group_title: g.title,
      group_type: g.group_type,
      access_hash: g.access_hash,
      peer_kind: g.peer_kind,
    }
  }
}

function clearCurrentAccount() {
  const prefix = `${activeAccountId.value}:`
  for (const k of Object.keys(selectedMap.value)) {
    if (k.startsWith(prefix)) delete selectedMap.value[k]
  }
}

/** 评估账号健康优先级（可用且未受限优先，登录失效最低），用于跨号去重分配。 */
function accountHealthScore(aid: string): number {
  const acc = store.accounts.find((a) => a.id === aid)
  if (!acc) return 0
  if (isAccountUnavailable(acc.status)) return 1
  if (acc.restriction_status === '永久受限') return 2
  if (isAccountTempRestricted(acc.restriction_status)) return 3
  if (acc.status === '可用') return 5
  return 4
}

/**
 * 跨账号按群去重 + 负载均衡分配：
 * 对当前已选目标（或当已选为空时对已拉取缓存的全部健康账号符合筛选条件的群组）按 `group_id` 分组，
 * 每个唯一群组仅分配给 1 个健康度最高且当前负载最轻的账号，避免多号同时轰炸同一群被批量踢出。
 */
async function dedupAndBalanceTargets() {
  let pool: BroadcastTarget[] = Object.values(selectedMap.value)
  let fromAllLoaded = false
  if (pool.length === 0) {
    fromAllLoaded = true
    // 自动预热本地数据库已有的各健康账号群组缓存（零 Telegram 网络请求），无需手动逐个点击账号或跑重型在线刷新
    const healthyAccs = filteredAccounts.value.filter((a) => !isAccountUnavailable(a.status))
    const uncached = healthyAccs.filter((a) => !groupsByAccount.value[a.id])
    if (uncached.length > 0) {
      await Promise.all(
        uncached.map(async (acc) => {
          try {
            const res = await api.getJoinedGroups(acc.id)
            if (!isUnmounted && props.open) {
              groupsByAccount.value[acc.id] = res
            }
          } catch {
            // ignore single cache miss
          }
        }),
      )
      if (isUnmounted || !props.open) return
    }
    const q = search.value.trim().toLowerCase()
    const minM = Number(minMembers.value) || 0
    for (const acc of healthyAccs) {
      const meta = groupsByAccount.value[acc.id]
      if (!meta?.groups?.length) continue
      for (const g of meta.groups) {
        if (props.groupsOnly && g.is_broadcast) continue
        if (onlyPostable.value && (!g.can_post || Boolean(writeBlockReason(acc.id, g.id)))) continue
        if (hideArchived.value && g.archived) continue
        if (minM > 0 && (g.participants_count ?? 0) < minM) continue
        if (
          q &&
          !g.title.toLowerCase().includes(q) &&
          !String(g.id).includes(q) &&
          !g.link.toLowerCase().includes(q)
        ) {
          continue
        }
        pool.push({
          account_id: acc.id,
          account_label: accountLabel(acc),
          group_id: g.id,
          group_title: g.title,
          group_type: g.group_type,
          access_hash: g.access_hash,
          peer_kind: g.peer_kind,
        })
      }
    }
  }
  if (pool.length === 0) {
    return toast('请先勾选目标，或先点击「批量刷新全部账号」加载群组后再执行跨号去重分配', 'info')
  }

  // 对手动预选的跨账号目标补齐本地数据库缓存（零 Telegram 网络请求），确保禁言台账 writeBlockReason 完整命中
  if (!fromAllLoaded) {
    const poolAids = Array.from(new Set(pool.map((t) => t.account_id))).filter(
      (aid) => aid && !groupsByAccount.value[aid],
    )
    if (poolAids.length > 0) {
      await Promise.all(
        poolAids.map(async (aid) => {
          try {
            const res = await api.getJoinedGroups(aid)
            if (!isUnmounted && props.open) {
              groupsByAccount.value[aid] = res
            }
          } catch {
            // ignore single cache miss
          }
        }),
      )
      if (isUnmounted || !props.open) return
    }
  }

  // 按 (group_id, topic_id) 分组，保留同群不同论坛子话题
  const byGroup = new Map<string, BroadcastTarget[]>()
  for (const t of pool) {
    const gk = `${t.group_id}:${t.topic_id && t.topic_id > 0 ? t.topic_id : 0}`
    const arr = byGroup.get(gk)
    if (arr) arr.push(t)
    else byGroup.set(gk, [t])
  }

  // 先分配候选账号最少的群（唯一归属的群先占位），再将共享群均衡分配给负载最轻的健康号
  const orderedGroups = Array.from(byGroup.entries()).sort((a, b) => a[1].length - b[1].length)
  const loadByAccount = new Map<string, number>()
  const nextMap: Record<string, BroadcastTarget> = {}
  for (const [, candidates] of orderedGroups) {
    candidates.sort((a, b) => {
      const wa = writeBlockReason(a.account_id, a.group_id) ? 1 : 0
      const wb = writeBlockReason(b.account_id, b.group_id) ? 1 : 0
      if (wa !== wb) return wa - wb
      const ha = accountHealthScore(a.account_id)
      const hb = accountHealthScore(b.account_id)
      if (hb !== ha) return hb - ha
      const la = loadByAccount.get(a.account_id) || 0
      const lb = loadByAccount.get(b.account_id) || 0
      return la - lb
    })
    const chosen = candidates[0]
    nextMap[targetKey(chosen.account_id, chosen.group_id, chosen.topic_id)] = chosen
    loadByAccount.set(chosen.account_id, (loadByAccount.get(chosen.account_id) || 0) + 1)
  }

  const afterCount = Object.keys(nextMap).length
  const removed = pool.length - afterCount
  selectedMap.value = nextMap
  if (fromAllLoaded) {
    toast(
      `已跨号智能去重全选：${afterCount} 个唯一群组均衡分配给 ${loadByAccount.size} 个账号（去重 ${removed} 条同群）`,
      'success',
    )
  } else if (removed > 0) {
    toast(
      `已按群去重负载均衡：移除 ${removed} 条重复同群，保留 ${afterCount} 个唯一群组分配至 ${loadByAccount.size} 个账号`,
      'success',
    )
  } else {
    toast(`当前已选 ${afterCount} 个目标均无跨号重复群组`, 'info')
  }
}

const selectedList = computed(() => Object.values(selectedMap.value))
const selectedAccountsCount = computed(() => new Set(selectedList.value.map((x) => x.account_id)).size)
const duplicateGroupCount = computed(() => {
  const uniq = new Set(
    selectedList.value.map((x) => `${x.group_id}:${x.topic_id && x.topic_id > 0 ? x.topic_id : 0}`),
  )
  return Math.max(0, selectedList.value.length - uniq.size)
})

const hasActiveFilters = computed(
  () => Boolean(search.value.trim()) || onlyPostable.value || hideArchived.value || Number(minMembers.value) > 0,
)

function resetFilters() {
  search.value = ''
  onlyPostable.value = false
  hideArchived.value = false
  minMembers.value = ''
}

function confirm() {
  emit('confirm', selectedList.value)
  emit('close')
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!isPresetMutationBusy && emit('close')">
    <div class="modal-panel flex max-h-[90dvh] w-full max-w-5xl flex-col overflow-hidden">
      <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-6 py-4">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
            {{ title || '选择账号与已加入群组 / 频道' }}
          </h3>
          <p class="tabular-nums mt-0.5 text-xs text-[var(--muted)]">
            {{
              single
                ? '单选模式：请选择一个账号下的一个目标群组'
                : `已选 ${selectedAccountsCount} 个账号、${selectedList.length} 个目标`
            }}
          </p>
        </div>
        <div class="flex items-center gap-2">
          <button
            v-if="!single"
            class="btn btn-sm"
            :class="showPresets ? '!bg-[var(--accent)] !text-[var(--accent-ink)]' : ''"
            @click="showPresets = !showPresets"
          >
            <Bookmark class="h-3.5 w-3.5" />
            常用目标组 ({{ store.presets.length }})
          </button>
          <button class="btn btn-ghost btn-sm" :disabled="isPresetMutationBusy" @click="!isPresetMutationBusy && emit('close')">
            <X class="h-4 w-4" />
          </button>
        </div>
      </div>

      <!-- Target Presets Drawer -->
      <div
        v-if="!single && showPresets"
        class="space-y-2.5 border-b border-[var(--line-subtle)] bg-[var(--accent-soft)]/50 px-6 py-3"
      >
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-2">
            <input
              v-model="presetName"
              class="input !w-60 !bg-[var(--surface)] !py-1.5 !text-xs"
              placeholder="输入方案名称，保存当前已选目标…"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); saveCurrentPreset(Boolean(activePresetId)) } }"
            />
            <button
              v-if="activePresetId"
              class="btn btn-primary btn-xs"
              :disabled="isPresetMutationBusy || selectedList.length === 0"
              title="用当前勾选目标原地覆盖更新已载入的方案"
              @click="saveCurrentPreset(true)"
            >
              <Save class="h-3 w-3" />
              覆盖更新 ({{ selectedList.length }})
            </button>
            <button
              class="btn btn-xs"
              :class="!activePresetId ? 'btn-primary' : ''"
              :disabled="isPresetMutationBusy || selectedList.length === 0"
              @click="saveCurrentPreset(false)"
            >
              <Save class="h-3 w-3" />
              {{ activePresetId ? '另存为新方案' : `保存当前 ${selectedList.length} 个目标` }}
            </button>
          </div>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="selectedPresetIds.length > 0"
              type="button"
              class="btn btn-xs !border-rose-300 !bg-rose-50 !text-rose-700 dark:!border-rose-500/40 dark:!bg-rose-500/15 dark:!text-rose-200"
              :disabled="isPresetMutationBusy"
              @click="batchDeleteCheckedPresets"
            >
              <Trash2 class="h-3 w-3" />
              {{ batchDeletingPresets ? '删除中…' : `批量删除 (${selectedPresetIds.length})` }}
            </button>
            <button
              v-if="store.presets.length > 0"
              type="button"
              class="btn btn-xs"
              title="导出全部目标组方案为 JSON 备份"
              @click="exportPresetsJson"
            >
              <Download class="h-3 w-3" />
              导出 JSON
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="isPresetMutationBusy"
              title="从 JSON 导入目标组方案（自动过滤缺失账号）"
              @click="presetImportInput?.click()"
            >
              <Upload class="h-3 w-3" />
              {{ importingPresets ? '导入中…' : '导入 JSON' }}
            </button>
            <input
              ref="presetImportInput"
              type="file"
              accept=".json,application/json"
              class="hidden"
              @change="onImportPresetsJson"
            />
          </div>
        </div>
        <div v-if="store.presets.length === 0" class="text-xs text-[var(--muted)]">
          暂无已保存的常用目标组方案。勾选好群组后可一键保存，下次直接覆盖载入或叠加合并。
        </div>
        <div v-else class="flex flex-wrap gap-1.5">
          <div
            v-for="p in store.presets"
            :key="p.id"
            class="inline-flex items-center gap-1 rounded-[6px] border px-2.5 py-1 text-xs"
            :class="
              activePresetId === p.id
                ? 'border-[var(--accent)] bg-[var(--surface)]'
                : 'border-[var(--line-subtle)] bg-[var(--surface)]'
            "
          >
            <template v-if="editingPresetId === p.id">
              <input
                v-model="editingPresetName"
                maxlength="80"
                class="input !h-6 !w-36 !py-0 !text-xs"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitRenamePreset(p) } }"
                @keydown.escape.stop="(e) => { if (!e.isComposing && !renamingPreset) editingPresetId = '' }"
              />
              <button
                type="button"
                class="text-emerald-600 hover:opacity-80 disabled:opacity-40 dark:text-emerald-400"
                :disabled="renamingPreset"
                title="保存重命名"
                @click="submitRenamePreset(p)"
              >
                <Check class="h-3 w-3" />
              </button>
              <button
                type="button"
                class="text-[var(--muted)] hover:text-[var(--ink)] disabled:opacity-40"
                :disabled="renamingPreset"
                title="取消"
                @click="editingPresetId = ''"
              >
                <X class="h-3 w-3" />
              </button>
            </template>
            <template v-else>
              <input
                v-if="store.presets.length >= 2"
                type="checkbox"
                class="mr-0.5 cursor-pointer"
                :checked="selectedPresetIds.includes(p.id)"
                :disabled="isPresetMutationBusy"
                title="勾选用于批量删除"
                @change="togglePresetChecked(p.id)"
              />
              <button
                type="button"
                class="font-medium text-[var(--ink)] hover:text-[var(--accent)] disabled:opacity-50"
                :disabled="isPresetMutationBusy"
                title="点击覆盖载入该目标组方案"
                @click="applyPreset(p, false)"
              >
                {{ p.name }} <span class="tabular-nums text-[11px] text-[var(--muted)]">({{ p.targets.length }})</span>
              </button>
              <button
                type="button"
                class="ml-0.5 rounded p-0.5 text-[var(--muted)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)] disabled:opacity-40"
                :disabled="isPresetMutationBusy"
                title="叠加合并到当前已选目标（不清空既有勾选）"
                @click="applyPreset(p, true)"
              >
                <Plus class="h-3 w-3" />
              </button>
              <button
                type="button"
                class="text-[var(--muted)] hover:text-[var(--ink)] disabled:opacity-40"
                :disabled="isPresetMutationBusy"
                title="重命名方案"
                @click="startRenamePreset(p)"
              >
                <Pencil class="h-3 w-3" />
              </button>
              <button
                type="button"
                class="text-[var(--muted)] hover:text-rose-600 disabled:opacity-40 dark:hover:text-rose-400"
                :disabled="isPresetMutationBusy"
                title="删除方案"
                @click="removePreset(p)"
              >
                <Trash2 class="h-3 w-3" />
              </button>
            </template>
          </div>
        </div>
      </div>

      <!-- Controls + Account Tag Quick Filter + Batch Refresh + Filters -->
      <div class="space-y-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3">
        <div v-if="availableAccountTags.length > 0" class="flex flex-wrap items-center gap-1.5 text-[11.5px]">
          <span class="inline-flex items-center gap-1 text-[var(--muted)]">
            <Tag class="h-3 w-3" />
            账号分组：
          </span>
          <button
            type="button"
            class="rounded-full border px-2 py-0.5 font-medium transition-colors"
            :class="
              !accountTagFilter
                ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]'
                : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-[var(--line)]'
            "
            @click="accountTagFilter = ''"
          >
            全部 ({{ store.accounts.length }})
          </button>
          <button
            v-for="tag in availableAccountTags"
            :key="tag"
            type="button"
            class="rounded-full border px-2 py-0.5 font-medium transition-colors"
            :class="
              accountTagFilter === tag
                ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]'
                : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-[var(--line)]'
            "
            @click="accountTagFilter = accountTagFilter === tag ? '' : tag"
          >
            #{{ tag }}
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <AppSelect
            v-model="activeAccountId"
            :options="accountOptions"
            placeholder="选择账号…"
            empty-text="暂无可用账号"
            class="!w-64"
          />
          <button class="btn btn-primary btn-sm" :disabled="loadingAccount || !activeAccountId" @click="refreshLive">
            <RefreshCw class="h-3.5 w-3.5" :class="loadingAccount ? 'animate-spin' : ''" />
            {{ loadingAccount ? '正在拉取…' : '刷新当前号' }}
          </button>
          <button
            v-if="!single && filteredAccounts.length > 1"
            class="btn btn-sm"
            :disabled="batchRefreshing"
            :title="accountTagFilter ? `并发刷新 #${accountTagFilter} 分组下全部可用账号的已加群` : '并发刷新全部可用账号的已加入群组'"
            @click="refreshAllAccounts"
          >
            <Layers class="h-3.5 w-3.5" :class="batchRefreshing ? 'animate-pulse' : ''" />
            {{
              batchRefreshing
                ? '批量刷新中…'
                : accountTagFilter
                  ? `刷新 #${accountTagFilter} 全部号`
                  : '批量刷新全部账号'
            }}
          </button>
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input v-model="search" class="input !w-52 !pl-8 !pr-7" placeholder="搜索群名 / ID / 链接…" />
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
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2 text-xs">
          <div class="flex flex-wrap items-center gap-3 text-[var(--ink-secondary)]">
            <label class="flex cursor-pointer items-center gap-1.5">
              <input type="checkbox" v-model="onlyPostable" />
              <span>仅可发言</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input type="checkbox" v-model="hideArchived" />
              <span>排除已归档</span>
            </label>
            <label class="flex items-center gap-1.5">
              <span>人数 ≥</span>
              <input
                v-model="minMembers"
                type="number"
                min="0"
                class="input tabular-nums !w-20 !py-1 !text-xs"
                placeholder="0"
              />
            </label>
            <button
              v-if="hasActiveFilters"
              type="button"
              class="btn btn-ghost btn-xs"
              @click="resetFilters"
            >
              清空筛选
            </button>
          </div>
          <div v-if="!single" class="flex flex-wrap items-center gap-1.5">
            <button
              class="btn btn-xs"
              :class="duplicateGroupCount > 0 ? '!border-amber-400 !bg-amber-50 !text-amber-800 dark:!bg-amber-500/15 dark:!text-amber-200' : ''"
              title="同一群组仅保留 1 个最健康且当前负载最轻的账号发送；未勾选时自动跨已加载账号去重全选"
              @click="dedupAndBalanceTargets"
            >
              {{
                selectedList.length === 0
                  ? '跨号去重智能全选'
                  : duplicateGroupCount > 0
                    ? `按群去重均衡 (重复 ${duplicateGroupCount})`
                    : '按群去重均衡'
              }}
            </button>
            <button class="btn btn-xs" @click="selectAllVisible">全选当前筛选 ({{ visibleGroups.length }})</button>
            <button class="btn btn-xs" @click="clearCurrentAccount">清空当前账号</button>
            <button class="btn btn-ghost btn-xs" @click="selectedMap = {}">全部清空</button>
          </div>
        </div>
      </div>

      <div v-if="currentMeta" class="px-6 py-2 text-xs text-[var(--muted)]">
        <span v-if="currentMeta.fetched_at" class="tabular-nums">上次读取：{{ currentMeta.fetched_at }} · </span>
        <span>{{ currentMeta.note }}（符合条件 {{ visibleGroups.length }} 个）</span>
        <span
          v-if="currentWriteBlockedCount > 0"
          class="ml-2 rounded bg-rose-500/15 px-1.5 py-0.5 text-[11px] font-medium text-rose-700 dark:text-rose-300"
          title="近 7 日该账号曾在这些群遭遇禁言/拒发，勾选「仅可发言」将自动排除；跨号智能分配也会自动优先选择未被禁言的其他账号"
        >
          近7日禁言 {{ currentWriteBlockedCount }} 群
        </span>
      </div>

      <div class="table-wrap flex-1 overflow-y-auto px-2 pb-2">
        <div v-if="loadingCached && !currentMeta" class="py-12 text-center text-xs text-[var(--muted)]">
          正在加载缓存群组列表…
        </div>
        <div v-else-if="visibleGroups.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
          {{
            (currentMeta?.groups?.length || 0) > 0 && hasActiveFilters
              ? '当前筛选条件下没有匹配的群组，可点击「清空筛选」查看全部'
              : '暂无可选群组，请点击上方“刷新当前号”或“批量刷新全部账号”'
          }}
        </div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th class="w-11">选</th>
              <th>名称</th>
              <th>类型</th>
              <th>身份</th>
              <th>人数</th>
              <th>归档</th>
              <th>链接 / ID</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="g in visibleGroups"
              :key="g.id"
              class="cursor-pointer"
              :class="isChecked(g.id) ? 'bg-[var(--accent-soft)]/70' : ''"
              @click="toggleGroup(g)"
            >
              <td>
                <input
                  :type="single ? 'radio' : 'checkbox'"
                  :checked="isChecked(g.id)"
                  @click.stop="toggleGroup(g)"
                />
              </td>
              <td class="font-medium text-[var(--ink)]">
                {{ g.title }}
                <span v-if="!g.can_post" class="badge badge-amber ml-1.5">只读</span>
                <span
                  v-if="writeBlockReason(activeAccountId, g.id)"
                  class="badge badge-red ml-1.5"
                  :title="`近 7 日发言曾被拦截（${writeBlockReason(activeAccountId, g.id)}），建议改用其他健康账号或先至群组资产库解除`"
                >
                  近7日禁言
                </span>
                <span
                  v-for="tid in topicIdsForGroup(g.id)"
                  :key="tid"
                  class="badge badge-blue ml-1 mono"
                >
                  #T{{ tid }}
                </span>
              </td>
              <td>
                <span class="badge" :class="g.is_broadcast ? 'badge-blue' : 'badge-gray'">
                  {{ g.group_type }}
                </span>
              </td>
              <td>{{ g.role }}</td>
              <td class="tabular-nums">{{ g.participants_count ?? '—' }}</td>
              <td>{{ g.archived ? '是' : '否' }}</td>
              <td class="text-xs text-[var(--muted)]">
                <div>{{ g.link || '私有（无公开链接）' }}</div>
                <div class="mono text-[11px] opacity-80">{{ g.id }}</div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <div class="flex items-center justify-between border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3">
        <span class="text-xs text-[var(--muted)]">跨账号切换自动保留已勾选目标，支持保存常用目标组方案</span>
        <div class="flex gap-2">
          <button class="btn" :disabled="isPresetMutationBusy" @click="!isPresetMutationBusy && emit('close')">取消</button>
          <button class="btn btn-primary" :disabled="selectedList.length === 0 || isPresetMutationBusy" @click="confirm">
            确定选择（{{ selectedList.length }}）
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
