<script setup lang="ts">
/**
 * 持久化代理资产池管理弹窗组件。
 *
 * 支持批量导入/去重保存代理节点、全池并发连通测速、实时展示每个代理绑定的账号密度、
 * 按「最少绑号 + 最低延迟」均衡分配给已勾选账号，以及坏代理一键平滑故障迁移。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Activity, ArrowRightLeft, Check, ChevronDown, Copy, Download, FileSpreadsheet, Globe, MoreHorizontal, Pencil, Plus, Radar, RefreshCw, Search, ShieldAlert, Trash2, Upload, X } from 'lucide-vue-next'
import { api, type ProxyPoolItem, type ProxyType } from '../../api/client'
import { extractProxyEndpointKey, isProxyCommentOrBlank } from '../../api/formatters'
import { askConfirm, store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
  selectedAccountIds: string[]
  initialSearch?: string
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'filter-proxy', endpoint: string): void
}>()
useEscapeKey(
  () => props.open,
  () => {
    if (showToolbarMenu.value) {
      showToolbarMenu.value = false
      return
    }
    if (editingNoteId.value) {
      if (!savingNote.value) cancelEditNote()
      return
    }
    if (showImport.value) {
      if (!importing.value) showImport.value = false
      return
    }
    if (!isProxyModalBusy.value) emit('close')
  },
)

const loading = ref(false)
const testing = ref(false)
const probingExitIps = ref(false)
const exitIpMap = ref<Record<string, { ok: boolean; exit_ip: string | null; latency_ms: number; error: string }>>({})
const duplicateExitIpGroups = ref<{ exit_ip: string; count: number; proxy_ids: string[]; endpoints: string[] }[]>([])
const duplicateExitIpSet = computed(() => new Set(duplicateExitIpGroups.value.map((g) => g.exit_ip)))
const importing = ref(false)
const syncingFromAccounts = ref(false)
const replacing = ref(false)
const rebalancing = ref(false)
const pruning = ref(false)
const assigning = ref(false)
const deletingProxyId = ref<string | null>(null)
const selectedProxyIds = ref<string[]>([])
const batchNoteDraft = ref('')
const batchNoteBusy = ref(false)
const batchDeleteBusy = ref(false)
const showImport = ref(false)
const showToolbarMenu = ref(false)
const toolbarMenuRef = ref<HTMLElement | null>(null)
let loadProxySeq = 0
let isUnmounted = false

function onToolbarDocClick(e: MouseEvent) {
  if (!showToolbarMenu.value) return
  if (toolbarMenuRef.value && !toolbarMenuRef.value.contains(e.target as Node)) {
    showToolbarMenu.value = false
  }
}

onMounted(() => document.addEventListener('click', onToolbarDocClick))
onBeforeUnmount(() => {
  isUnmounted = true
  document.removeEventListener('click', onToolbarDocClick)
  loadProxySeq += 1
})

const proxies = ref<ProxyPoolItem[]>([])
const lastPatrol = ref<{
  checked_at: string
  total: number
  ok_count: number
  fail_count: number
  tripped_count: number
  migrated_accounts: number
  auto_failover: boolean
  failover_threshold: number
} | null>(null)
const patrolling = ref(false)
const summary = ref<{
  total: number
  ok: number
  failed: number
  untested: number
  untracked_account_proxies?: number
}>({ total: 0, ok: 0, failed: 0, untested: 0, untracked_account_proxies: 0 })
const importLines = ref('')
const importType = ref<ProxyType>('socks5')
const importNote = ref('')
const statusFilter = ref<'all' | 'ok' | 'failed' | 'untested' | 'unbound' | 'overloaded' | 'duplicate_ip'>('all')
const sortBy = ref<'default' | 'latency_asc' | 'bound_desc' | 'bound_asc' | 'failed_first'>('default')
const searchQuery = ref('')
const editingNoteId = ref<string | null>(null)
const editingNoteDraft = ref('')
const savingNote = ref(false)
const proxyFileInput = ref<HTMLInputElement | null>(null)
const isProxyModalBusy = computed(
  () =>
    testing.value ||
    patrolling.value ||
    probingExitIps.value ||
    importing.value ||
    syncingFromAccounts.value ||
    replacing.value ||
    rebalancing.value ||
    pruning.value ||
    assigning.value ||
    batchNoteBusy.value ||
    batchDeleteBusy.value ||
    savingNote.value ||
    Boolean(deletingProxyId.value),
)

const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)
const unboundCount = computed(() => proxies.value.filter((p) => p.bound_accounts === 0).length)
const overloadedCount = computed(() => proxies.value.filter((p) => p.bound_accounts >= 4).length)
const duplicateIpProxyIdSet = computed(() => {
  const ids = new Set<string>()
  for (const g of duplicateExitIpGroups.value) {
    for (const pid of g.proxy_ids || []) ids.add(pid)
  }
  return ids
})
const duplicateIpProxyCount = computed(() =>
  proxies.value.filter((p) => duplicateIpProxyIdSet.value.has(p.id)).length,
)
const duplicateIpRedundantPlan = computed(() => {
  const byId = new Map(proxies.value.map((p) => [p.id, p]))
  const redundantIds: string[] = []
  const keptIds: string[] = []
  let redundantBoundAccounts = 0
  for (const g of duplicateExitIpGroups.value) {
    const groupProxies = (g.proxy_ids || [])
      .map((id) => byId.get(id))
      .filter((p): p is ProxyPoolItem => Boolean(p))
    if (groupProxies.length < 2) continue
    // 优先保留健康可用、已绑号（减少不必要搬迁）且延迟最低的 1 条作为该出口 IP 唯一代表节点
    const sorted = [...groupProxies].sort((a, b) => {
      const sa = a.status === 'ok' ? 0 : a.status === 'untested' ? 1 : 2
      const sb = b.status === 'ok' ? 0 : b.status === 'untested' ? 1 : 2
      if (sa !== sb) return sa - sb
      if (a.bound_accounts !== b.bound_accounts) return b.bound_accounts - a.bound_accounts
      const la = a.latency_ms > 0 ? a.latency_ms : Number.MAX_SAFE_INTEGER
      const lb = b.latency_ms > 0 ? b.latency_ms : Number.MAX_SAFE_INTEGER
      return la - lb
    })
    keptIds.push(sorted[0].id)
    for (const extra of sorted.slice(1)) {
      redundantIds.push(extra.id)
      redundantBoundAccounts += extra.bound_accounts
    }
  }
  return { redundantIds, keptIds, redundantBoundAccounts }
})

const noteFilter = ref('')

const proxyBatchSummary = computed(() => {
  const map = new Map<
    string,
    {
      key: string
      label: string
      total: number
      ok: number
      failed: number
      untested: number
      boundAccounts: number
      failedBoundAccounts: number
    }
  >()
  for (const p of proxies.value) {
    const rawNote = (p.note || '').trim()
    const key = rawNote || '__untagged__'
    const label = rawNote || '未标批次'
    let row = map.get(key)
    if (!row) {
      row = {
        key,
        label,
        total: 0,
        ok: 0,
        failed: 0,
        untested: 0,
        boundAccounts: 0,
        failedBoundAccounts: 0,
      }
      map.set(key, row)
    }
    row.total += 1
    if (p.status === 'ok') row.ok += 1
    else if (p.status === 'failed') {
      row.failed += 1
      row.failedBoundAccounts += p.bound_accounts || 0
    } else {
      row.untested += 1
    }
    row.boundAccounts += p.bound_accounts || 0
  }
  return Array.from(map.values()).sort(
    (a, b) =>
      (b.failedBoundAccounts > 0 ? 1 : 0) - (a.failedBoundAccounts > 0 ? 1 : 0) ||
      b.failed - a.failed ||
      b.total - a.total ||
      a.label.localeCompare(b.label),
  )
})

const hasNamedProxyBatches = computed(() =>
  proxyBatchSummary.value.some((b) => b.key !== '__untagged__'),
)

const hasProxyFilters = computed(
  () =>
    Boolean(
      searchQuery.value.trim() ||
        statusFilter.value !== 'all' ||
        noteFilter.value ||
        sortBy.value !== 'default',
    ),
)

function resetProxyFilters() {
  searchQuery.value = ''
  statusFilter.value = 'all'
  noteFilter.value = ''
  sortBy.value = 'default'
}

const filteredProxies = computed(() => {
  const q = searchQuery.value.trim().toLowerCase()
  const list = proxies.value.filter((p) => {
    if (noteFilter.value) {
      const pKey = (p.note || '').trim() || '__untagged__'
      if (pKey !== noteFilter.value) return false
    }
    if (statusFilter.value === 'unbound') {
      if (p.bound_accounts !== 0) return false
    } else if (statusFilter.value === 'overloaded') {
      if (p.bound_accounts < 4) return false
    } else if (statusFilter.value === 'duplicate_ip') {
      if (!duplicateIpProxyIdSet.value.has(p.id)) return false
    } else if (statusFilter.value !== 'all' && p.status !== statusFilter.value) {
      return false
    }
    if (!q) return true
    return (
      p.endpoint.toLowerCase().includes(q) ||
      (p.note || '').toLowerCase().includes(q) ||
      (p.username || '').toLowerCase().includes(q) ||
      (p.last_error || '').toLowerCase().includes(q)
    )
  })
  if (sortBy.value === 'default') return list
  const statusRank = (st: ProxyPoolItem['status']) =>
    st === 'ok' ? 0 : st === 'untested' ? 1 : 2
  const failedRank = (st: ProxyPoolItem['status']) =>
    st === 'failed' ? 0 : st === 'untested' ? 1 : 2
  return [...list].sort((a, b) => {
    if (sortBy.value === 'latency_asc') {
      const sr = statusRank(a.status) - statusRank(b.status)
      if (sr !== 0) return sr
      const la = a.latency_ms > 0 ? a.latency_ms : Number.MAX_SAFE_INTEGER
      const lb = b.latency_ms > 0 ? b.latency_ms : Number.MAX_SAFE_INTEGER
      return la - lb || a.bound_accounts - b.bound_accounts
    }
    if (sortBy.value === 'bound_desc') {
      return b.bound_accounts - a.bound_accounts || a.endpoint.localeCompare(b.endpoint)
    }
    if (sortBy.value === 'bound_asc') {
      return a.bound_accounts - b.bound_accounts || statusRank(a.status) - statusRank(b.status)
    }
    return failedRank(a.status) - failedRank(b.status) || b.bound_accounts - a.bound_accounts
  })
})

const selectedProxyIdSet = computed(() => new Set(selectedProxyIds.value))
const visibleSelectedProxies = computed(() =>
  filteredProxies.value.filter((p) => selectedProxyIdSet.value.has(p.id)),
)
const allVisibleProxiesSelected = computed(
  () =>
    filteredProxies.value.length > 0 &&
    filteredProxies.value.every((p) => selectedProxyIdSet.value.has(p.id)),
)

function toggleSelectProxy(id: string) {
  if (selectedProxyIdSet.value.has(id)) {
    selectedProxyIds.value = selectedProxyIds.value.filter((x) => x !== id)
  } else {
    selectedProxyIds.value = [...selectedProxyIds.value, id]
  }
}

function toggleSelectAllVisibleProxies() {
  const visIds = filteredProxies.value.map((p) => p.id)
  if (visIds.length === 0) return
  if (allVisibleProxiesSelected.value) {
    const visSet = new Set(visIds)
    selectedProxyIds.value = selectedProxyIds.value.filter((id) => !visSet.has(id))
  } else {
    selectedProxyIds.value = Array.from(new Set([...selectedProxyIds.value, ...visIds]))
  }
}

async function batchApplyProxyNote() {
  if (isAccountScoped.value || batchNoteBusy.value) return
  const ids = visibleSelectedProxies.value.map((p) => p.id)
  if (ids.length === 0) return
  batchNoteBusy.value = true
  try {
    const res = await api.batchUpdateProxyNote(ids, batchNoteDraft.value.trim())
    if (isUnmounted) return
    if (props.open) {
      batchNoteDraft.value = ''
      await loadProxies()
    }
    toast(
      res.note
        ? `已批量更新 ${res.updated} 条代理备注为「${res.note}」`
        : `已批量清空 ${res.updated} 条代理备注`,
      'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量更新备注失败', 'error')
  } finally {
    if (!isUnmounted) batchNoteBusy.value = false
  }
}

async function batchDeleteSelectedProxies() {
  if (isAccountScoped.value || batchDeleteBusy.value) return
  const targets = visibleSelectedProxies.value
  if (targets.length === 0) return
  const boundCount = targets.filter((p) => p.bound_accounts > 0).length
  batchDeleteBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量删除 ${targets.length} 条代理节点`,
      message:
        boundCount > 0
          ? `当前勾选包含 ${boundCount} 条仍绑定着账号的代理节点。确认强制从代理资产池移除这 ${targets.length} 条节点？（建议对已失效节点先执行「迁移」）`
          : `确定从代理资产池永久删除已勾选的 ${targets.length} 条闲置代理节点？`,
      confirmText: `确认删除 (${targets.length})`,
      danger: true,
    })
    if (!ok || isUnmounted) return
    const ids = targets.map((p) => p.id)
    const res = await api.batchDeleteProxies(ids, false)
    if (isUnmounted) return
    const deletedSet = new Set(ids)
    selectedProxyIds.value = selectedProxyIds.value.filter((id) => !deletedSet.has(id))
    if (editingNoteId.value && deletedSet.has(editingNoteId.value)) cancelEditNote()
    if (props.open) await loadProxies()
    toast(`已批量删除 ${res.removed} 条代理节点`, res.removed > 0 ? 'success' : 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量删除代理节点失败', 'error')
  } finally {
    if (!isUnmounted) batchDeleteBusy.value = false
  }
}

function onLoadProxyFile(e: Event) {
  const input = e.target as HTMLInputElement
  if (importing.value) {
    input.value = ''
    return
  }
  const file = input.files?.[0]
  if (!file) return
  if (file.size > 2 * 1024 * 1024) {
    toast('代理清单文件请勿超过 2MB', 'error')
    input.value = ''
    return
  }
  const reader = new FileReader()
  reader.onload = () => {
    if (!props.open || importing.value) return
    const raw = String(reader.result || '')
    const lines = raw
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter((l) => l && !l.startsWith('#'))
    if (lines.length === 0) {
      toast('文件中未检测到有效代理行', 'info')
    } else {
      const merged = [importLines.value.trim(), ...lines].filter(Boolean).join('\n')
      importLines.value = merged
      toast(`已从「${file.name}」载入 ${lines.length} 行代理，可确认后入库`, 'success')
    }
    input.value = ''
  }
  reader.onerror = () => {
    toast('读取代理文件失败，请确认文件编码为 UTF-8', 'error')
    input.value = ''
  }
  reader.readAsText(file)
}

function startEditNote(p: ProxyPoolItem) {
  editingNoteId.value = p.id
  editingNoteDraft.value = p.note || ''
}

function cancelEditNote() {
  editingNoteId.value = null
  editingNoteDraft.value = ''
}

async function saveEditNote(p: ProxyPoolItem) {
  if (savingNote.value) return
  savingNote.value = true
  try {
    const res = await api.updateProxy(p.id, { note: editingNoteDraft.value.trim() })
    if (isUnmounted) return
    p.note = res.note
    if (editingNoteId.value === p.id) cancelEditNote()
    toast('已更新代理节点备注', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存备注失败', 'error')
  } finally {
    if (!isUnmounted) savingNote.value = false
  }
}

function safeCsvCell(raw: string | number | null | undefined): string {
  const s = String(raw ?? '')
  const neutralized = /^[=+\-@\t\r]/.test(s.replace(/^[^\S\t]+/u, '')) ? `'${s}` : s
  return `"${neutralized.replace(/"/g, '""')}"`
}

function exportProxiesCsv(customList?: ProxyPoolItem[]) {
  const list = customList && customList.length > 0 ? customList : filteredProxies.value
  if (list.length === 0) return toast('当前筛选范围内没有代理可导出', 'info')
  const header = ['节点地址', '协议', '认证用户', '状态', '延迟(ms)', '已绑账号数', '备注', '最近检测', '最近错误']
  const rows = list.map((p) => [
    p.endpoint,
    p.proxy_type,
    p.username || '',
    proxyStatusLabel(p.status),
    p.latency_ms > 0 ? p.latency_ms : '',
    p.bound_accounts,
    p.note || '',
    p.last_checked_at || '',
    p.last_error || '',
  ])
  const csv = '\uFEFF' + [header, ...rows].map((r) => r.map(safeCsvCell).join(',')).join('\n') + '\n'
  const blob = new Blob([csv], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-proxy-pool-${Date.now()}.csv`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${list.length} 条代理池对账 CSV（密码已脱敏）`, 'success')
}

watch(
  () => props.open,
  (val) => {
    editingNoteId.value = null
    editingNoteDraft.value = ''
    showToolbarMenu.value = false
    if (val) {
      showImport.value = false
      selectedProxyIds.value = []
      batchNoteDraft.value = ''
      resetProxyFilters()
      if (props.initialSearch?.trim()) {
        searchQuery.value = props.initialSearch.trim()
      }
      loadProxies()
    } else {
      loadProxySeq += 1
      loading.value = false
    }
  },
)

async function loadProxies() {
  const seq = ++loadProxySeq
  loading.value = true
  try {
    const res = await api.listProxies()
    if (!props.open || seq !== loadProxySeq) return
    proxies.value = res.proxies
    lastPatrol.value = res.last_patrol || null
    summary.value = res.summary
    const liveIds = new Set(res.proxies.map((p) => p.id))
    selectedProxyIds.value = selectedProxyIds.value.filter((id) => liveIds.has(id))
    if (editingNoteId.value && !liveIds.has(editingNoteId.value)) cancelEditNote()
    const prunedExitMap: typeof exitIpMap.value = {}
    for (const [pid, info] of Object.entries(exitIpMap.value)) {
      if (liveIds.has(pid)) prunedExitMap[pid] = info
    }
    exitIpMap.value = prunedExitMap
    if (duplicateExitIpGroups.value.length > 0) {
      const liveEndpointById = new Map(res.proxies.map((p) => [p.id, p.endpoint]))
      duplicateExitIpGroups.value = duplicateExitIpGroups.value
        .map((g) => {
          const keptIds = g.proxy_ids.filter((id) => liveIds.has(id))
          return {
            exit_ip: g.exit_ip,
            count: keptIds.length,
            proxy_ids: keptIds,
            endpoints: keptIds.map((id) => liveEndpointById.get(id) || id),
          }
        })
        .filter((g) => g.count >= 2)
    }
  } catch (e: any) {
    if (!isUnmounted && props.open && seq === loadProxySeq) toast(e?.message || '加载代理资产池失败', 'error')
  } finally {
    if (!isUnmounted && seq === loadProxySeq) loading.value = false
  }
}

/** 代理资产池批量导入实时预检：统计有效条数、已在池中重合数、重复行与格式异常行 */
const importLinesPreview = computed(() => {
  const existingKeys = new Set(
    proxies.value.map((p) => `${p.addr.trim().toLowerCase()}:${p.port}`),
  )
  const rawLines = importLines.value
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => !isProxyCommentOrBlank(l))
  const seen = new Set<string>()
  let unique = 0
  let duplicates = 0
  let invalid = 0
  let alreadyInPool = 0
  for (const line of rawLines) {
    const k = line.toLowerCase()
    if (seen.has(k)) {
      duplicates += 1
      continue
    }
    seen.add(k)
    const ep = extractProxyEndpointKey(line)
    if (!ep) {
      invalid += 1
    } else {
      unique += 1
      if (existingKeys.has(ep)) alreadyInPool += 1
    }
  }
  return { total: rawLines.length, unique, duplicates, invalid, alreadyInPool }
})

function cleanImportProxyLines() {
  const seen = new Set<string>()
  const kept: string[] = []
  for (const raw of importLines.value.split(/\r?\n/)) {
    const line = raw.trim()
    if (isProxyCommentOrBlank(line)) continue
    if (!extractProxyEndpointKey(line)) continue
    const k = line.toLowerCase()
    if (seen.has(k)) continue
    seen.add(k)
    kept.push(line)
  }
  importLines.value = kept.join('\n')
  toast(`已清洗去重并保留 ${kept.length} 条有效代理配置`, 'success')
}

async function doImport() {
  if (importing.value) return
  if (!importLines.value.trim()) return toast('请粘贴至少一条代理地址', 'error')
  importing.value = true
  try {
    const res = await api.importProxies({
      proxy_lines: importLines.value,
      default_proxy_type: importType.value,
      note: importNote.value.trim(),
    })
    if (isUnmounted) return
    const updatedText = res.updated && res.updated > 0 ? `，更新密码 ${res.updated} 条` : ''
    const syncedText =
      res.synced_accounts && res.synced_accounts > 0
        ? `（同步刷新已绑账号 ${res.synced_accounts} 个）`
        : ''
    toast(
      `代理池导入完成：新增 ${res.added} 条${updatedText}${syncedText}，跳过重复 ${res.skipped} 条`,
      'success',
    )
    if (props.open) {
      importLines.value = ''
      importNote.value = ''
      showImport.value = false
      await loadProxies()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导入失败', 'error')
  } finally {
    if (!isUnmounted) importing.value = false
  }
}

async function syncFromAccounts() {
  if (syncingFromAccounts.value) return
  syncingFromAccounts.value = true
  try {
    const res = await api.syncProxiesFromAccounts()
    if (isUnmounted) return
    if (res.added === 0 && res.updated === 0) {
      toast('所有账号绑定的独立代理均已纳入代理资产池', 'info')
    } else {
      const updText = res.updated > 0 ? `，同步刷新密码 ${res.updated} 条` : ''
      toast(`已从账号反向纳管 ${res.added} 条代理入池${updText}（当前共 ${res.total} 条）`, 'success')
      if (props.open) await loadProxies()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '从账号反向纳管代理失败', 'error')
  } finally {
    if (!isUnmounted) syncingFromAccounts.value = false
  }
}

async function testAll(ids: string[] = []) {
  if (testing.value || isAccountScoped.value) return
  testing.value = true
  try {
    const res = await api.testProxies(ids)
    if (isUnmounted) return
    toast(`测速完成：可用 ${res.ok_count} 条，失效 ${res.fail_count} 条`, res.fail_count > 0 ? 'info' : 'success')
    if (props.open) await loadProxies()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '代理测速失败', 'error')
  } finally {
    if (!isUnmounted) testing.value = false
  }
}

async function probeExitIps(ids: string[] = []) {
  if (probingExitIps.value || isAccountScoped.value) return
  if (ids.length > 50) {
    return toast('单次出口 IP 探测最多支持 50 条代理节点，请分批勾选排查', 'error')
  }
  probingExitIps.value = true
  try {
    const res = await api.probeProxyExitIps(ids)
    if (isUnmounted) return
    const nextMap = { ...exitIpMap.value }
    for (const row of res.results || []) {
      nextMap[row.id] = {
        ok: row.ok,
        exit_ip: row.exit_ip,
        latency_ms: row.latency_ms,
        error: row.error,
      }
    }
    exitIpMap.value = nextMap
    duplicateExitIpGroups.value = res.duplicate_groups || []
    if (res.duplicate_ip_count > 0) {
      toast(
        `探测完成（成功 ${res.succeeded}/${res.probed}）：发现 ${res.duplicate_ip_count} 组不同代理共用相同出口 IP，请尽快隔离排查！`,
        'error',
      )
    } else {
      toast(
        `探测完成：成功识别 ${res.succeeded}/${res.probed} 条代理真实出口 IP，未发现撞 IP 碰撞`,
        res.failed > 0 ? 'info' : 'success',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '探测代理出口 IP 失败', 'error')
  } finally {
    if (!isUnmounted) probingExitIps.value = false
  }
}

async function copyProxyEndpoint(endpoint: string) {
  try {
    await navigator.clipboard.writeText(endpoint)
    toast(`已复制代理节点地址 ${endpoint}`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

async function assignSelectedAccounts(scopedProxyIds?: string[]) {
  if (assigning.value) return
  if (props.selectedAccountIds.length === 0) {
    return toast('请先在账号列表中勾选要分配代理的账号', 'error')
  }
  assigning.value = true
  try {
    const res = await api.assignProxiesFromPool(
      props.selectedAccountIds,
      true,
      scopedProxyIds && scopedProxyIds.length > 0 ? scopedProxyIds : undefined,
    )
    if (isUnmounted) return
    toast(
      scopedProxyIds && scopedProxyIds.length > 0
        ? `已从所选 ${scopedProxyIds.length} 条代理节点中按最低负载均衡分配给 ${res.updated} 个账号`
        : `已按最少绑号 + 低延迟策略为 ${res.updated} 个账号分配健康代理`,
      'success',
    )
    if (props.open) await loadProxies()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '分配失败', 'error')
  } finally {
    if (!isUnmounted) assigning.value = false
  }
}

async function replaceFailed(deadProxyId?: string) {
  if (replacing.value) return
  replacing.value = true
  try {
    const ok = await askConfirm({
      title: deadProxyId ? '替换该代理上的全部绑定账号' : '坏代理一键故障迁移',
      message: deadProxyId
        ? '将该代理节点绑定的所有账号自动平滑迁移至池中负载最轻的健康代理，并立即断开旧连接。确认执行？'
        : '自动找出所有绑定在失效（failed）代理节点上的账号，并迁移至池中负载最轻的健康备用代理。确认执行？',
      confirmText: '立即切换',
    })
    if (!ok || isUnmounted) return
    const res = await api.replaceFailedProxies(deadProxyId)
    if (isUnmounted) return
    if (res.replaced === 0) {
      toast('没有发现绑定在失效代理上的账号需要迁移', 'info')
    } else {
      const sameBatchCnt = (res.details || []).filter((d: any) => d?.same_batch).length
      const batchHint = sameBatchCnt > 0 ? `（其中 ${sameBatchCnt} 个保留原地区/批次节点）` : ''
      toast(`已平滑迁移 ${res.replaced} 个受影响账号至健康备用代理${batchHint}`, 'success')
      if (props.open) await loadProxies()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '切换失败', 'error')
  } finally {
    if (!isUnmounted) replacing.value = false
  }
}

async function isolateDuplicateExitIpAccounts() {
  if (replacing.value) return
  const plan = duplicateIpRedundantPlan.value
  if (plan.redundantIds.length === 0) {
    return toast('当前未检测到需要隔离的撞 IP 冗余代理节点', 'info')
  }
  if (plan.redundantBoundAccounts === 0) {
    statusFilter.value = 'duplicate_ip'
    return toast('冗余撞 IP 节点上暂无绑定账号，已为您筛选出所有撞 IP 节点以便批量清理', 'info')
  }
  replacing.value = true
  try {
    const ok = await askConfirm({
      title: '一键分流冗余撞 IP 绑定账号',
      message: `每组相同真实公网出口 IP 仅保留 1 条主节点，将其余 ${plan.redundantIds.length} 条冗余撞 IP 节点上的 ${plan.redundantBoundAccounts} 个绑定账号自动分流至其他独立出口的健康代理（并严格避开同出口保留节点）。确认执行？`,
      confirmText: `立即隔离分流 (${plan.redundantBoundAccounts} 号)`,
    })
    if (!ok || isUnmounted) return
    const res = await api.migrateProxiesBatch(plan.redundantIds, plan.keptIds)
    if (isUnmounted) return
    if (res.replaced === 0) {
      toast('当前没有可迁移的活跃绑定账号', 'info')
    } else {
      const sameBatchCnt = (res.details || []).filter((d: any) => d?.same_batch).length
      const batchHint = sameBatchCnt > 0 ? `（${sameBatchCnt} 个优先同批次）` : ''
      toast(`已将 ${res.replaced} 个账号从冗余撞 IP 节点平滑隔离至独立健康代理${batchHint}`, 'success')
      if (props.open) await loadProxies()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '分流冗余撞 IP 账号失败', 'error')
  } finally {
    if (!isUnmounted) replacing.value = false
  }
}

async function batchMigrateSelectedProxies() {
  if (replacing.value) return
  const targets = visibleSelectedProxies.value.filter((p) => p.bound_accounts > 0)
  if (targets.length === 0) {
    return toast('当前勾选的代理节点上没有绑定账号需要迁移', 'info')
  }
  const boundSum = targets.reduce((acc, p) => acc + p.bound_accounts, 0)
  replacing.value = true
  try {
    const ok = await askConfirm({
      title: `批量迁出 ${targets.length} 条节点上的绑定账号`,
      message: `将所选 ${targets.length} 条代理节点绑定的 ${boundSum} 个账号平滑迁移至池内其他未勾选的健康代理，并断开旧连接。确认执行？`,
      confirmText: `确认迁移 (${boundSum} 号)`,
    })
    if (!ok || isUnmounted) return
    const res = await api.migrateProxiesBatch(targets.map((p) => p.id))
    if (isUnmounted) return
    if (res.replaced === 0) {
      toast('所选节点上没有活跃账号需要迁移', 'info')
    } else {
      const sameBatchCnt = (res.details || []).filter((d: any) => d?.same_batch).length
      const batchHint = sameBatchCnt > 0 ? `（其中 ${sameBatchCnt} 个保留原地区/批次节点）` : ''
      toast(`已批量迁移 ${res.replaced} 个账号至其他健康代理${batchHint}`, 'success')
      if (props.open) await loadProxies()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量迁移绑定账号失败', 'error')
  } finally {
    if (!isUnmounted) replacing.value = false
  }
}

async function rebalanceOverloaded() {
  if (rebalancing.value) return
  rebalancing.value = true
  try {
    const ok = await askConfirm({
      title: '代理过载一键均衡分流',
      message: `当前有 ${overloadedCount.value} 个代理节点绑定账号达到高密度（≥4 号/IP）。\n系统将把超额账号自动迁移至池内仍有余量（≤3 号/IP）的健康空闲代理并立即断开旧连接，严禁产生新的过载节点。确认执行？`,
      confirmText: '立即分流',
    })
    if (!ok || isUnmounted) return
    const res = await api.rebalanceOverloadedProxies(3)
    if (isUnmounted) return
    if (res.rebalanced === 0) {
      toast(
        res.remaining_overloaded > 0
          ? `未执行分流：健康代理池已无 ≤${res.max_per_proxy} 号的空闲余量，请先导入并测速新的代理节点`
          : '当前所有代理节点均未超出安全密度上限',
        'info',
      )
    } else {
      const remNote =
        res.remaining_overloaded > 0
          ? `（池余量不足，仍有 ${res.remaining_overloaded} 个节点超载，建议补充健康代理）`
          : '（所有超载节点已降至安全密度）'
      toast(`已将 ${res.rebalanced} 个超载账号分流至空闲健康代理${remNote}`, 'success')
      if (props.open) await loadProxies()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '代理过载均衡分流失败', 'error')
  } finally {
    if (!isUnmounted) rebalancing.value = false
  }
}

async function pruneFailed() {
  if (pruning.value) return
  pruning.value = true
  try {
    const ok = await askConfirm({
      title: '清理未绑号的失效代理',
      message: '将永久删除所有状态为「已失效」且当前未绑定任何账号的代理节点（仍在绑号中的失效代理会受保护保留，建议先执行故障迁移）。确认清理？',
      confirmText: '确认清理',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.pruneFailedProxies()
    if (isUnmounted) return
    if (res.removed === 0) {
      toast(
        res.skipped_bound > 0
          ? `未删除节点：${res.skipped_bound} 条失效代理仍绑定着账号，请先点击「坏代理一键故障迁移」`
          : '没有可清理的闲置失效代理',
        'info',
      )
    } else {
      toast(
        `已清理 ${res.removed} 条闲置失效代理${res.skipped_bound > 0 ? `（保留 ${res.skipped_bound} 条仍绑号节点）` : ''}`,
        'success',
      )
      if (props.open) await loadProxies()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清理失败', 'error')
  } finally {
    if (!isUnmounted) pruning.value = false
  }
}

function exportHealthyProxies() {
  const okList = proxies.value.filter((p) => p.status === 'ok')
  if (okList.length === 0) return toast('当前没有测速健康的代理节点可导出', 'info')
  const lines = okList.map((p) => p.endpoint)
  const blob = new Blob([lines.join('\n') + '\n'], { type: 'text/plain;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-healthy-proxies-${Date.now()}.txt`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${okList.length} 条健康代理节点清单（密码已脱敏）`, 'success')
}

async function removeProxy(p: ProxyPoolItem) {
  if (deletingProxyId.value) return
  deletingProxyId.value = p.id
  try {
    const ok = await askConfirm({
      title: '删除代理节点',
      message:
        p.bound_accounts > 0
          ? `代理 ${p.endpoint} 当前仍绑定了 ${p.bound_accounts} 个账号（建议先点击「迁移」再删除）。确定仍要从代理池移除该节点？`
          : `确定从代理资产池永久删除代理 ${p.endpoint}？`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteProxy(p.id)
    if (isUnmounted) return
    proxies.value = proxies.value.filter((x) => x.id !== p.id)
    selectedProxyIds.value = selectedProxyIds.value.filter((id) => id !== p.id)
    if (editingNoteId.value === p.id) cancelEditNote()
    if (props.open) await loadProxies()
    toast(`已移除代理 ${p.endpoint}`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除失败', 'error')
  } finally {
    if (!isUnmounted) deletingProxyId.value = null
  }
}

async function patrolAndAutoHeal() {
  if (patrolling.value || summary.value.total === 0) return
  patrolling.value = true
  try {
    const res = await api.patrolProxiesNow({ auto_failover: true, failover_threshold: 1 })
    if (!props.open || isUnmounted) return
    await loadProxies()
    const mig = res.migrated_accounts > 0 ? `，已自动迁移 ${res.migrated_accounts} 个账号` : ''
    toast(
      `巡检自愈完成：健康 ${res.ok_count} / 失效 ${res.fail_count}${mig}`,
      res.migrated_accounts > 0 ? 'success' : 'info',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '代理池巡检自愈失败', 'error')
  } finally {
    if (!isUnmounted) patrolling.value = false
  }
}

function proxyStatusBadge(st: ProxyPoolItem['status']): string {
  if (st === 'ok') return 'badge-green'
  if (st === 'failed') return 'badge-red'
  return 'badge-gray'
}

function proxyStatusLabel(st: ProxyPoolItem['status']): string {
  if (st === 'ok') return '健康可用'
  if (st === 'failed') return '已失效'
  return '未测速'
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!isProxyModalBusy && emit('close')">
    <div class="modal-panel flex max-h-[90dvh] w-full max-w-4xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-4">
        <div class="flex items-center gap-2.5">
          <div class="flex h-8 w-8 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <Globe class="h-4 w-4" />
          </div>
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">持久化代理资产池与故障切换</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)] tabular-nums">
              共 {{ summary.total }} 条 · 健康 {{ summary.ok }} · 失效 {{ summary.failed }} · 未测速 {{ summary.untested }}
              <template v-if="lastPatrol?.checked_at">
                · 最近巡检 {{ lastPatrol.checked_at.slice(5, 16) }}
                <span v-if="lastPatrol.migrated_accounts > 0" class="text-emerald-600 dark:text-emerald-400">
                  (自愈迁出 {{ lastPatrol.migrated_accounts }} 号)
                </span>
              </template>
            </p>
          </div>
        </div>
        <button class="btn btn-ghost btn-sm" :disabled="isProxyModalBusy" @click="emit('close')">
          <X class="h-4 w-4" />
        </button>
      </div>

      <!-- 工具栏（精简主操作 + 更多操作分组菜单，告别按钮墙） -->
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3">
        <div class="flex flex-wrap items-center gap-2">
          <button
            v-if="!isAccountScoped"
            class="btn btn-primary btn-xs"
            :disabled="importing"
            @click="showImport = !showImport"
          >
            <Plus class="h-3.5 w-3.5" />
            {{ showImport ? '收起导入框' : '批量导入代理' }}
          </button>
          <button v-if="!isAccountScoped" class="btn btn-xs" :disabled="testing || patrolling || summary.total === 0" @click="testAll()">
            <Activity class="h-3.5 w-3.5" :class="{ 'animate-pulse': testing }" />
            {{ testing ? '全池测速中…' : '全池并发测速' }}
          </button>
          <button
            v-if="!isAccountScoped && summary.total > 0"
            class="btn btn-xs"
            :disabled="patrolling || testing"
            title="立即全池健康探测并对失效代理自动执行同批次优先的坏代理热切换自愈"
            @click="patrolAndAutoHeal"
          >
            <RefreshCw class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" :class="{ 'animate-spin': patrolling }" />
            {{ patrolling ? '巡检自愈中…' : '一键巡检+自愈' }}
          </button>
          <button
            v-if="!isAccountScoped"
            class="btn btn-xs"
            :disabled="probingExitIps || summary.total === 0"
            title="经各代理请求公网出口 IP，自动排查不同代理端口实际共用同一出口 IP 的连坐风险（默认探测前 50 条非失效节点，或先勾选指定节点）"
            @click="probeExitIps()"
          >
            <Radar class="h-3.5 w-3.5" :class="{ 'animate-spin': probingExitIps }" />
            {{ probingExitIps ? '探测出口 IP 中…' : '探测出口 IP / 查撞 IP' }}
          </button>
          <button
            v-if="summary.failed > 0"
            class="btn btn-danger btn-xs"
            :disabled="replacing"
            @click="replaceFailed()"
          >
            <ArrowRightLeft class="h-3.5 w-3.5" />
            {{ replacing ? '迁移中…' : `坏代理一键故障迁移 (${summary.failed})` }}
          </button>
          <div ref="toolbarMenuRef" class="relative">
            <button
              type="button"
              class="btn btn-xs"
              :aria-expanded="showToolbarMenu"
              @click.stop="showToolbarMenu = !showToolbarMenu"
            >
              <MoreHorizontal class="h-3.5 w-3.5" />
              <span>更多操作</span>
              <span
                v-if="(summary.untracked_account_proxies || 0) > 0 || overloadedCount > 0"
                class="ml-0.5 inline-flex h-1.5 w-1.5 rounded-full bg-[var(--accent)]"
              />
              <ChevronDown
                class="h-3 w-3 transition-transform"
                :class="showToolbarMenu ? 'rotate-180' : ''"
              />
            </button>
            <div
              v-if="showToolbarMenu"
              class="absolute left-0 top-full z-40 mt-1.5 w-60 rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1.5 text-xs shadow-xl"
            >
              <div class="px-2.5 py-1 text-[10.5px] font-medium text-[var(--muted)]">节点调度与测速</div>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[5px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-hover)] disabled:cursor-not-allowed disabled:opacity-45"
                :disabled="assigning || selectedAccountIds.length === 0 || summary.total === 0"
                title="按最少绑号 + 最低延迟均衡分配健康代理给当前列表已勾选的账号"
                @click="showToolbarMenu = false; assignSelectedAccounts()"
              >
                <span class="flex items-center gap-2">
                  <ArrowRightLeft class="h-3.5 w-3.5 text-[var(--accent)]" />
                  <span>{{ assigning ? '分配中…' : '均衡分配给已选账号' }}</span>
                </span>
                <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ selectedAccountIds.length }}</span>
              </button>
              <button
                v-if="overloadedCount > 0"
                type="button"
                class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[5px] px-2.5 py-1.5 text-left text-amber-700 hover:bg-[var(--surface-hover)] disabled:opacity-45 dark:text-amber-300"
                :disabled="rebalancing"
                title="将高密度（≥4 号/IP）代理节点上的超额账号平滑分流至健康空闲代理（降至 ≤3 号/IP）"
                @click="showToolbarMenu = false; rebalanceOverloaded()"
              >
                <span class="flex items-center gap-2">
                  <ArrowRightLeft class="h-3.5 w-3.5" />
                  <span>{{ rebalancing ? '分流中…' : '均衡分流过载节点' }}</span>
                </span>
                <span class="tabular-nums text-[11px]">{{ overloadedCount }}</span>
              </button>
              <button
                v-if="!isAccountScoped && filteredProxies.length > 0 && filteredProxies.length < proxies.length"
                type="button"
                class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[5px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-hover)] disabled:opacity-45"
                :disabled="testing"
                @click="showToolbarMenu = false; testAll(filteredProxies.map((p) => p.id))"
              >
                <span class="flex items-center gap-2">
                  <Activity class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>测速当前筛选结果</span>
                </span>
                <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ filteredProxies.length }}</span>
              </button>

              <template v-if="!isAccountScoped">
                <div class="my-1 border-t border-[var(--line-subtle)]" />
                <div class="px-2.5 py-1 text-[10.5px] font-medium text-[var(--muted)]">纳管与维护</div>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[5px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-hover)] disabled:opacity-45"
                  :disabled="syncingFromAccounts"
                  title="自动扫描已绑定独立代理的账号，将尚未入池的代理一键纳管进代理资产池"
                  @click="showToolbarMenu = false; syncFromAccounts()"
                >
                  <span class="flex items-center gap-2">
                    <Upload class="h-3.5 w-3.5 text-[var(--accent)]" />
                    <span>{{ syncingFromAccounts ? '纳管中…' : '从账号反向纳管' }}</span>
                  </span>
                  <span
                    v-if="(summary.untracked_account_proxies || 0) > 0"
                    class="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--accent)] tabular-nums"
                  >
                    +{{ summary.untracked_account_proxies }}
                  </span>
                </button>
                <button
                  v-if="summary.failed > 0"
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[5px] px-2.5 py-1.5 text-left text-rose-600 hover:bg-rose-500/10 disabled:opacity-45 dark:text-rose-400"
                  :disabled="pruning"
                  title="批量删除状态为已失效且当前未绑任何账号的闲置代理"
                  @click="showToolbarMenu = false; pruneFailed()"
                >
                  <span class="flex items-center gap-2">
                    <Trash2 class="h-3.5 w-3.5" />
                    <span>{{ pruning ? '清理中…' : '清理闲置失效节点' }}</span>
                  </span>
                </button>
              </template>

              <template v-if="summary.total > 0">
                <div class="my-1 border-t border-[var(--line-subtle)]" />
                <div class="px-2.5 py-1 text-[10.5px] font-medium text-[var(--muted)]">资产导出（密码脱敏）</div>
                <button
                  v-if="summary.ok > 0"
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[5px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-hover)]"
                  @click="showToolbarMenu = false; exportHealthyProxies()"
                >
                  <span class="flex items-center gap-2">
                    <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>导出健康节点 TXT</span>
                  </span>
                  <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ summary.ok }}</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[5px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-hover)]"
                  @click="showToolbarMenu = false; exportProxiesCsv()"
                >
                  <span class="flex items-center gap-2">
                    <FileSpreadsheet class="h-3.5 w-3.5 text-[var(--muted)]" />
                    <span>导出当前筛选 CSV</span>
                  </span>
                  <span class="tabular-nums text-[11px] text-[var(--muted)]">{{ filteredProxies.length }}</span>
                </button>
              </template>
            </div>
          </div>
        </div>
        <button class="btn btn-xs" :disabled="loading" @click="loadProxies">
          <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loading }" />
          刷新
        </button>
      </div>

      <!-- 检索与状态筛选栏 -->
      <div
        v-if="summary.total > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface)] px-6 py-2 text-xs"
      >
        <div class="flex flex-wrap items-center gap-1 rounded-[6px] bg-[var(--surface-alt)] p-0.5">
          <button
            v-for="tab in [
              { k: 'all', l: `全部 (${summary.total})` },
              { k: 'ok', l: `健康 (${summary.ok})` },
              { k: 'failed', l: `失效 (${summary.failed})` },
              { k: 'untested', l: `未测 (${summary.untested})` },
              { k: 'unbound', l: `闲置 (${unboundCount})` },
              ...(overloadedCount > 0 ? [{ k: 'overloaded', l: `高密度≥4 (${overloadedCount})` }] : []),
              ...(duplicateIpProxyCount > 0 ? [{ k: 'duplicate_ip', l: `撞IP (${duplicateIpProxyCount})` }] : []),
            ]"
            :key="tab.k"
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-1 text-[11px] font-medium transition-colors"
            :class="
              statusFilter === tab.k
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'text-[var(--muted)] hover:text-[var(--ink)]'
            "
            @click="statusFilter = tab.k as any"
          >
            {{ tab.l }}
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <AppSelect
            v-model="sortBy"
            :options="[
              { value: 'default', label: '默认排序' },
              { value: 'latency_asc', label: '延迟最低优先' },
              { value: 'bound_desc', label: '绑号最多优先' },
              { value: 'bound_asc', label: '绑号最少优先' },
              { value: 'failed_first', label: '异常失效优先' },
            ]"
            size="xs"
            fit
          />
          <div class="relative w-56 max-w-full">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="searchQuery"
              class="input !py-1 !pl-8 !pr-7 !text-xs"
              placeholder="搜索 IP / 端口 / 备注 / 用户…"
            />
            <button
              v-if="searchQuery"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="searchQuery = ''"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <button v-if="hasProxyFilters" type="button" class="btn btn-ghost btn-xs" @click="resetProxyFilters">
            重置
          </button>
        </div>
      </div>

      <!-- 按供应商/地区批次备注聚合的健康概览条 -->
      <div
        v-if="hasNamedProxyBatches && proxyBatchSummary.length > 0"
        class="flex flex-wrap items-center gap-1.5 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 px-6 py-2 text-[11px]"
      >
        <span class="shrink-0 font-medium text-[var(--muted)]">供应商 / 批次健康：</span>
        <button
          v-for="b in proxyBatchSummary.slice(0, 12)"
          :key="b.key"
          type="button"
          class="inline-flex cursor-pointer items-center gap-1 rounded-full border px-2 py-0.5 tabular-nums transition"
          :class="
            noteFilter === b.key
              ? 'border-[var(--accent)] bg-[var(--accent)] text-[var(--accent-ink)]'
              : b.failedBoundAccounts > 0
                ? 'border-rose-300 bg-rose-50/90 text-rose-700 hover:border-rose-400 dark:border-rose-500/40 dark:bg-rose-500/15 dark:text-rose-300'
                : b.failed > 0
                  ? 'border-amber-300 bg-amber-50/90 text-amber-800 hover:border-amber-400 dark:border-amber-500/40 dark:bg-amber-500/15 dark:text-amber-300'
                  : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink-secondary)] hover:border-[var(--accent)]'
          "
          :title="`${b.label}：可用 ${b.ok} / 失效 ${b.failed} / 未测 ${b.untested} · 已绑 ${b.boundAccounts} 号${b.failedBoundAccounts > 0 ? `（其中 ${b.failedBoundAccounts} 号绑在失效节点！）` : ''} · 点击按此批次筛选`"
          @click="noteFilter = noteFilter === b.key ? '' : b.key"
        >
          <span class="max-w-[110px] truncate font-medium">{{ b.label }}</span>
          <span class="opacity-85">{{ b.ok }}/{{ b.total }}</span>
          <span v-if="b.boundAccounts > 0" class="opacity-75">·{{ b.boundAccounts }}号</span>
        </button>
        <button
          v-if="noteFilter"
          type="button"
          class="ml-auto cursor-pointer text-[11px] text-[var(--accent)] hover:underline"
          @click="noteFilter = ''"
        >
          显示全部批次
        </button>
      </div>

      <!-- 折叠导入抽屉 -->
      <div
        v-if="showImport && !isAccountScoped"
        class="space-y-2.5 border-b border-[var(--line-subtle)] bg-[var(--accent-soft)]/40 px-6 py-3.5 text-xs"
      >
        <div class="flex flex-wrap items-center justify-between gap-2">
          <span class="font-medium text-[var(--ink)]">
            每行一条代理（支持 <code class="mono">socks5://user:pass@ip:port</code> / <code class="mono">ip:port:user:pass</code> / <code class="mono">ip:port</code>）
          </span>
          <div class="flex flex-wrap items-center gap-2">
            <input
              ref="proxyFileInput"
              type="file"
              accept=".txt,.csv,text/plain,text/csv"
              class="hidden"
              @change="onLoadProxyFile"
            />
            <button
              type="button"
              class="btn btn-xs"
              :disabled="importing"
              title="从本地 TXT/CSV 文件批量载入代理节点清单"
              @click="proxyFileInput?.click()"
            >
              <Upload class="h-3 w-3" />
              载入 TXT/CSV
            </button>
            <input v-model="importNote" class="input !w-36 !bg-[var(--surface)] !py-1 !text-xs" placeholder="批次备注/地区…" />
            <AppSelect
              v-model="importType"
              :options="[
                { value: 'socks5', label: '默认 SOCKS5' },
                { value: 'http', label: '默认 HTTP' },
              ]"
              size="xs"
              surface="card"
              fit
            />
          </div>
        </div>
        <textarea
          v-model="importLines"
          rows="4"
          class="textarea mono !bg-[var(--surface)] text-xs"
          placeholder="socks5://user:pass@1.2.3.4:1080&#10;5.6.7.8:1080:user:pass"
        ></textarea>
        <div
          v-if="importLinesPreview.total > 0"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1.5 text-[11px] tabular-nums"
          :class="
            importLinesPreview.invalid > 0
              ? 'border-amber-300/75 bg-amber-50/85 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200'
              : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink-secondary)]'
          "
        >
          <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5">
            <span>有效代理 <strong>{{ importLinesPreview.unique }}</strong> 条</span>
            <span v-if="importLinesPreview.alreadyInPool > 0" class="text-[var(--muted)]">
              · 已在池中 {{ importLinesPreview.alreadyInPool }}（同节点自动更新鉴权或跳过）
            </span>
            <span v-if="importLinesPreview.duplicates > 0" class="text-amber-700 dark:text-amber-300">
              · 重复 {{ importLinesPreview.duplicates }}
            </span>
            <span v-if="importLinesPreview.invalid > 0" class="font-medium text-rose-600 dark:text-rose-400">
              · 格式异常 {{ importLinesPreview.invalid }}
            </span>
          </div>
          <button
            v-if="importLinesPreview.duplicates > 0 || importLinesPreview.invalid > 0"
            type="button"
            class="btn btn-xs !py-0.5 !text-[10.5px]"
            :disabled="importing"
            @click="cleanImportProxyLines"
          >
            一键清洗去重
          </button>
        </div>
        <div class="flex justify-end gap-2">
          <button class="btn btn-xs" :disabled="importing" @click="showImport = false">取消</button>
          <button class="btn btn-primary btn-xs" :disabled="importing" @click="doImport">
            {{ importing ? '入库中…' : '解析并入库' }}
          </button>
        </div>
      </div>

      <!-- 代理多选批量操作栏 -->
      <div
        v-if="visibleSelectedProxies.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--accent-soft)]/35 px-6 py-2 text-xs"
      >
        <div class="flex flex-wrap items-center gap-2">
          <span class="font-medium text-[var(--ink)]">
            已勾选 <strong class="tabular-nums">{{ visibleSelectedProxies.length }}</strong> 条节点
          </span>
          <button
            type="button"
            class="btn btn-primary btn-xs"
            :disabled="assigning || selectedAccountIds.length === 0"
            title="仅从当前勾选的代理节点（如某地区/某供应商子集）中按最少绑号均衡分配给账号列表已选账号"
            @click="assignSelectedAccounts(visibleSelectedProxies.map((p) => p.id))"
          >
            <ArrowRightLeft class="h-3 w-3" />
            {{
              assigning
                ? '分配中…'
                : `仅分此 ${visibleSelectedProxies.length} 节点 → ${selectedAccountIds.length} 号`
            }}
          </button>
          <button
            v-if="!isAccountScoped"
            type="button"
            class="btn btn-xs"
            :disabled="testing"
            @click="testAll(visibleSelectedProxies.map((p) => p.id))"
          >
            <Activity class="h-3 w-3" />
            批量测速 ({{ visibleSelectedProxies.length }})
          </button>
          <button
            v-if="!isAccountScoped"
            type="button"
            class="btn btn-xs"
            :disabled="probingExitIps || visibleSelectedProxies.length > 50"
            title="探测勾选代理的真实公网出口 IP 并检测撞 IP（单次最多 50 条）"
            @click="probeExitIps(visibleSelectedProxies.map((p) => p.id))"
          >
            <Radar class="h-3 w-3" :class="{ 'animate-spin': probingExitIps }" />
            查出口 IP ({{ visibleSelectedProxies.length }})
          </button>
          <button
            v-if="visibleSelectedProxies.some((p) => p.bound_accounts > 0)"
            type="button"
            class="btn btn-xs"
            :disabled="replacing"
            title="将已勾选节点上的全部绑定账号平滑迁出至池中其他健康代理（便于下架/删除该批代理）"
            @click="batchMigrateSelectedProxies"
          >
            <ArrowRightLeft class="h-3 w-3" />
            {{ replacing ? '迁移中…' : '批量迁出绑号' }}
          </button>
          <button
            type="button"
            class="btn btn-xs"
            title="仅导出当前勾选的代理节点 CSV 台账"
            @click="exportProxiesCsv(visibleSelectedProxies)"
          >
            <FileSpreadsheet class="h-3 w-3" />
            导出选中
          </button>
          <template v-if="!isAccountScoped">
            <div class="flex items-center gap-1">
              <input
                v-model="batchNoteDraft"
                maxlength="160"
                class="input !h-7 !w-44 !bg-[var(--surface)] !py-0.5 !text-xs"
                placeholder="统一备注（留空可清空）…"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); batchApplyProxyNote() } }"
              />
              <button
                type="button"
                class="btn btn-xs"
                :disabled="batchNoteBusy"
                @click="batchApplyProxyNote"
              >
                {{ batchNoteBusy ? '应用中…' : '批量改备注' }}
              </button>
            </div>
            <button
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="batchDeleteBusy"
              @click="batchDeleteSelectedProxies"
            >
              <Trash2 class="h-3 w-3" />
              {{ batchDeleteBusy ? '删除中…' : `批量删除 (${visibleSelectedProxies.length})` }}
            </button>
          </template>
        </div>
        <button
          type="button"
          class="btn btn-ghost btn-xs"
          :disabled="batchNoteBusy || batchDeleteBusy"
          @click="selectedProxyIds = []"
        >
          取消勾选
        </button>
      </div>

      <!-- 撞 IP 风险告警横幅 -->
      <div
        v-if="duplicateExitIpGroups.length > 0"
        class="space-y-1 border-b border-amber-300/70 bg-amber-50/85 px-6 py-2.5 text-xs text-amber-950 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-100"
      >
        <div class="flex flex-wrap items-center justify-between gap-2 font-semibold">
          <span class="flex items-center gap-1.5">
            <ShieldAlert class="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
            检测到 {{ duplicateExitIpGroups.length }} 组不同代理端口共用相同真实公网出口 IP（建议隔离冗余节点避免连坐封号）
          </span>
          <div class="flex flex-wrap items-center gap-2">
            <button
              type="button"
              class="btn btn-xs !border-amber-400/70 !bg-white/80 !text-amber-950 dark:!border-amber-400/40 dark:!bg-amber-950/40 dark:!text-amber-100"
              @click="statusFilter = statusFilter === 'duplicate_ip' ? 'all' : 'duplicate_ip'"
            >
              {{ statusFilter === 'duplicate_ip' ? '显示全部节点' : `筛选撞 IP 节点 (${duplicateIpProxyCount})` }}
            </button>
            <button
              v-if="duplicateIpRedundantPlan.redundantBoundAccounts > 0"
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="replacing"
              title="每组相同出口 IP 保留 1 条主节点，将其余冗余节点绑定的账号一键分流至其他独立出口健康代理"
              @click="isolateDuplicateExitIpAccounts"
            >
              <ArrowRightLeft class="h-3 w-3" />
              {{
                replacing
                  ? '隔离分流中…'
                  : `一键分流冗余撞 IP 绑号 (${duplicateIpRedundantPlan.redundantBoundAccounts} 号)`
              }}
            </button>
            <button
              type="button"
              class="text-[11px] underline opacity-80"
              @click="
                if (statusFilter === 'duplicate_ip') statusFilter = 'all';
                duplicateExitIpGroups = []
              "
            >
              收起提示
            </button>
          </div>
        </div>
        <div class="flex flex-wrap gap-1.5 pt-0.5">
          <span
            v-for="g in duplicateExitIpGroups"
            :key="g.exit_ip"
            class="mono inline-flex items-center gap-1 rounded bg-amber-200/80 px-2 py-0.5 text-[11px] text-amber-950 dark:bg-amber-500/25 dark:text-amber-100"
            :title="g.endpoints.join('\n')"
          >
            出口 {{ g.exit_ip }} ×{{ g.count }} 节点
          </span>
        </div>
      </div>

      <!-- 代理列表表格 -->
      <div class="table-wrap flex-1 overflow-y-auto px-2 py-2">
        <div v-if="loading && proxies.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
          加载代理池中…
        </div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th class="w-9">
                <input
                  type="checkbox"
                  :checked="allVisibleProxiesSelected"
                  :disabled="filteredProxies.length === 0"
                  title="全选/取消全选当前列表"
                  @change="toggleSelectAllVisibleProxies"
                />
              </th>
              <th>代理节点</th>
              <th>状态 / 延迟</th>
              <th>已绑账号数</th>
              <th>备注 / 最近检测</th>
              <th class="w-40 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="filteredProxies.length === 0">
              <td colspan="6" class="py-12 text-center text-xs text-[var(--muted)]">
                {{ proxies.length === 0 ? '暂无保存的代理资产，点击左上角「批量导入代理」建立可复用代理库。' : '当前筛选条件下没有匹配的代理节点。' }}
              </td>
            </tr>
            <tr v-for="p in filteredProxies" :key="p.id">
              <td>
                <input
                  type="checkbox"
                  :checked="selectedProxyIdSet.has(p.id)"
                  @change="toggleSelectProxy(p.id)"
                />
              </td>
              <td>
                <div class="group/ep flex items-center gap-1.5">
                  <span class="mono text-xs font-semibold text-[var(--ink)]">{{ p.endpoint }}</span>
                  <button
                    type="button"
                    class="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--muted)] opacity-55 transition hover:bg-[var(--surface-hover)] hover:text-[var(--ink)] group-hover/ep:opacity-100"
                    title="复制节点地址（密码已脱敏）"
                    @click="copyProxyEndpoint(p.endpoint)"
                  >
                    <Copy class="h-3 w-3" />
                  </button>
                </div>
                <div class="mt-0.5 flex flex-wrap items-center gap-1.5 text-[11px] text-[var(--muted)]">
                  <span>{{ p.has_auth ? `认证用户: ${p.username || '已设账密'}` : '无账密认证' }}</span>
                  <span
                    v-if="exitIpMap[p.id]?.ok && exitIpMap[p.id]?.exit_ip"
                    class="mono rounded px-1.5 py-0 text-[10.5px] font-medium"
                    :class="
                      duplicateExitIpSet.has(exitIpMap[p.id].exit_ip || '')
                        ? 'bg-amber-500/20 text-amber-800 dark:text-amber-200'
                        : 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'
                    "
                    :title="
                      duplicateExitIpSet.has(exitIpMap[p.id].exit_ip || '')
                        ? '警告：此真实公网出口 IP 与其他代理节点重合'
                        : `经代理实测真实公网出口 IP（${exitIpMap[p.id].latency_ms}ms）`
                    "
                  >
                    {{ duplicateExitIpSet.has(exitIpMap[p.id].exit_ip || '') ? '⚠ 撞IP ' : '出口 ' }}{{ exitIpMap[p.id].exit_ip }}
                  </span>
                  <span
                    v-else-if="exitIpMap[p.id] && !exitIpMap[p.id].ok"
                    class="text-[10.5px] text-rose-600 dark:text-rose-400"
                    :title="exitIpMap[p.id].error"
                  >
                    出口探测失败
                  </span>
                </div>
              </td>
              <td>
                <div class="flex items-center gap-1.5">
                  <span class="badge" :class="proxyStatusBadge(p.status)">{{ proxyStatusLabel(p.status) }}</span>
                  <span v-if="p.status === 'ok' && p.latency_ms > 0" class="mono tabular-nums text-[11px] text-[var(--muted)]">
                    {{ p.latency_ms }}ms
                  </span>
                </div>
                <div v-if="p.last_error" class="mt-0.5 max-w-[200px] truncate text-[11px] text-rose-600 dark:text-rose-400" :title="p.last_error">
                  {{ p.last_error }}
                </div>
              </td>
              <td>
                <button
                  v-if="p.bound_accounts > 0"
                  type="button"
                  class="badge cursor-pointer tabular-nums transition hover:opacity-80 disabled:cursor-not-allowed disabled:opacity-50"
                  :class="p.bound_accounts >= 4 ? 'badge-amber' : 'badge-blue'"
                  :disabled="isProxyModalBusy"
                  :title="`点击在账号列表中筛选绑定在 ${p.endpoint} 上的 ${p.bound_accounts} 个账号`"
                  @click="emit('filter-proxy', p.endpoint)"
                >
                  {{ p.bound_accounts }} 号
                </button>
                <span v-else class="badge badge-gray tabular-nums">0 号</span>
              </td>
              <td class="text-xs text-[var(--muted)]">
                <div v-if="editingNoteId === p.id" class="flex items-center gap-1">
                  <input
                    v-model="editingNoteDraft"
                    class="input !w-40 !py-0.5 !text-xs"
                    placeholder="供应商 / 地区 / 到期日…"
                    @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); saveEditNote(p) } }"
                    @keydown.escape.stop="(e) => { if (!e.isComposing && !savingNote) cancelEditNote() }"
                  />
                  <button
                    type="button"
                    class="btn btn-primary btn-xs !px-1.5"
                    :disabled="savingNote"
                    title="保存备注"
                    @click="saveEditNote(p)"
                  >
                    <Check class="h-3 w-3" />
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs !px-1.5"
                    :disabled="savingNote"
                    title="取消"
                    @click="cancelEditNote"
                  >
                    <X class="h-3 w-3" />
                  </button>
                </div>
                <div v-else class="group/note flex items-center gap-1.5">
                  <span v-if="p.note" class="text-[var(--ink-secondary)]">{{ p.note }}</span>
                  <span v-else class="text-[11px] opacity-55">无备注</span>
                  <button
                    v-if="!isAccountScoped"
                    type="button"
                    class="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--muted)] opacity-60 transition hover:bg-[var(--surface-hover)] hover:text-[var(--ink)] group-hover/note:opacity-100"
                    title="编辑节点备注（供应商/地区/到期日）"
                    @click="startEditNote(p)"
                  >
                    <Pencil class="h-3 w-3" />
                  </button>
                </div>
                <div class="mt-0.5 tabular-nums text-[11px]">{{ p.last_checked_at || '尚未测速' }}</div>
              </td>
              <td class="text-right">
                <div class="inline-flex items-center gap-1">
                  <button
                    v-if="p.bound_accounts > 0"
                    class="btn btn-xs"
                    title="将此节点绑定的账号全部平滑迁移至其他健康代理"
                    :disabled="replacing"
                    @click="replaceFailed(p.id)"
                  >
                    迁移
                  </button>
                  <button v-if="!isAccountScoped" class="btn btn-xs" :disabled="testing" @click="testAll([p.id])">测速</button>
                  <button
                    v-if="!isAccountScoped"
                    class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
                    :disabled="deletingProxyId === p.id"
                    title="从代理池删除此节点"
                    @click="removeProxy(p)"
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
  </div>
</template>
