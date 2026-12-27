<script setup lang="ts">
/**
 * 操作流水日志视图：支持按手机号、状态、日期区间与关键字组合查询，并提供 CSV / JSON 导出与清空。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { ArrowUpRight, ChevronDown, Copy, Download, FileSpreadsheet, RefreshCw, Search, Trash2, X } from 'lucide-vue-next'
import { api, downloadAuthenticatedFile, statusBadgeClass } from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

function jumpToAccountFromLog(phone: string) {
  const clean = (phone || '').trim()
  if (!clean || clean === '-' || store.role === 'support') return
  store.accountsPresetFilter = { search: clean }
  emit('navigate', 'accounts')
}

const search = ref('')
const phoneFilter = ref('')
const stateFilter = ref('')
const operatorFilter = ref('')
const quickPreset = ref<'all' | 'errors' | 'mine' | 'audit' | 'bot' | 'roles' | 'nurture' | 'self_heal'>('all')
const dateFrom = ref('')
const dateTo = ref('')
const page = ref(1)
const pageSize = ref(20)
const reloading = ref(false)
const clearing = ref(false)
const exporting = ref<'csv' | 'json' | null>(null)
const showLogExportMenu = ref(false)
let logLoadSeq = 0
let isUnmounted = false

useEscapeKey(
  () => showLogExportMenu.value,
  () => {
    showLogExportMenu.value = false
  },
)

onBeforeUnmount(() => {
  isUnmounted = true
  logLoadSeq += 1
})

const serverRows = ref<typeof store.logs | null>(null)
const failureCategoryFilter = ref('')
const activeLogRows = computed(() => serverRows.value ?? store.logs)

const hasSystemLogs = computed(() =>
  activeLogRows.value.some((l) => !l.phone || l.phone.trim() === '-'),
)

const distinctPhones = computed(() => {
  const s = new Set<string>()
  for (const l of activeLogRows.value) {
    const p = (l.phone || '').trim()
    if (p && p !== '-') s.add(p)
  }
  if (phoneFilter.value && phoneFilter.value !== '-') s.add(phoneFilter.value)
  return Array.from(s)
})

const phoneFilterOptions = computed(() => [
  { value: '', label: '全部账号' },
  ...(hasSystemLogs.value || phoneFilter.value === '-' ? [{ value: '-', label: '系统 / 全局操作' }] : []),
  ...distinctPhones.value.map((p) => ({ value: p, label: p })),
])

const distinctOperators = computed(() => {
  const byLower = new Map<string, string>()
  for (const l of activeLogRows.value) {
    const op = (l.operator || '').trim()
    if (!op) continue
    const lower = op.toLowerCase()
    if (!byLower.has(lower)) byLower.set(lower, op)
  }
  if (operatorFilter.value.trim()) {
    const sel = operatorFilter.value.trim()
    const lower = sel.toLowerCase()
    if (!byLower.has(lower)) byLower.set(lower, sel)
  }
  return Array.from(byLower.values()).sort((a, b) => a.localeCompare(b))
})

const ERROR_STATES = new Set([
  '失败',
  '结果未知',
  '双向受限',
  '永久受限',
  '受限',
  '限时受限',
  '登录失效',
  '疑似冻结',
  '连接失败',
  '检测失败',
  '连接超时',
])
const AUDIT_OP_KEYWORDS = ['登录', '改密', '备份', '恢复', '删除', '清空', '导出', '子账号', 'API', '加固', '设置', '迁移', 'Bot', 'Webhook']

const hasServerFilters = computed(() =>
  Boolean(
    search.value.trim() ||
      phoneFilter.value ||
      stateFilter.value ||
      operatorFilter.value ||
      quickPreset.value !== 'all' ||
      dateFrom.value ||
      dateTo.value,
  ),
)

const baseFiltered = computed(() => {
  const q = search.value.trim().toLowerCase()
  const me = (store.username || '').trim().toLowerCase()
  return activeLogRows.value.filter((l) => {
    if (quickPreset.value === 'errors' && !ERROR_STATES.has(l.state)) return false
    if (quickPreset.value === 'mine' && (!me || (l.operator || '').trim().toLowerCase() !== me)) {
      return false
    }
    if (
      quickPreset.value === 'audit' &&
      !l.operator &&
      !AUDIT_OP_KEYWORDS.some((kw) => (l.op || '').toLowerCase().includes(kw.toLowerCase()))
    ) {
      return false
    }
    if (quickPreset.value === 'bot' && !/(bot|webhook)/i.test(l.op)) {
      return false
    }
    if (quickPreset.value === 'roles' && !/(角色|信息收集|早报联动|拉群|简报草稿|禁言跳过)/i.test(l.op)) {
      return false
    }
    if (quickPreset.value === 'nurture' && !/(养号|孵化|毕业|氛围组)/i.test(l.op)) {
      return false
    }
    if (
      quickPreset.value === 'self_heal' &&
      !/(自愈|熔断|故障迁移|故障切换|热备|治理|禁言跳过|清理.*失效|自动接管|坏代理自动切换|代理过载均衡|自动解限)/i.test(l.op)
    ) {
      return false
    }
    if (phoneFilter.value === '-') {
      const lp = (l.phone || '').trim()
      if (lp && lp !== '-') return false
    } else if (phoneFilter.value && l.phone !== phoneFilter.value) {
      return false
    }
    if (stateFilter.value && l.state !== stateFilter.value) return false
    if (
      operatorFilter.value &&
      (l.operator || '').trim().toLowerCase() !== operatorFilter.value.trim().toLowerCase()
    ) {
      return false
    }
    if (dateFrom.value && l.time.slice(0, 10) < dateFrom.value) return false
    if (dateTo.value && l.time.slice(0, 10) > dateTo.value) return false
    if (!q) return true
    return (
      l.phone.toLowerCase().includes(q) ||
      l.op.toLowerCase().includes(q) ||
      l.state.toLowerCase().includes(q) ||
      l.note.toLowerCase().includes(q) ||
      (l.operator || '').toLowerCase().includes(q)
    )
  })
})

const filtered = computed(() => {
  if (!failureCategoryFilter.value) return baseFiltered.value
  return baseFiltered.value.filter(
    (l) =>
      ERROR_STATES.has(l.state) &&
      normalizeLogFailureReason(l.note, l.state).label === failureCategoryFilter.value,
  )
})

const filteredSummary = computed(() => {
  let ok = 0
  let fail = 0
  let skip = 0
  for (const l of filtered.value) {
    if (l.state === '成功' || l.state === '正常') ok += 1
    else if (ERROR_STATES.has(l.state)) fail += 1
    else skip += 1
  }
  return { ok, fail, skip }
})

function normalizeLogFailureReason(note: string, state: string): { label: string; query: string } {
  const raw = (note || '').trim()
  if (!raw) return { label: state || '未知异常', query: state || '' }
  if (/SLOWMODE_WAIT[_\s]?\d+|慢速模式/i.test(raw)) {
    return { label: 'SLOWMODE_WAIT 慢速模式', query: '慢速' }
  }
  if (/PEER_FLOOD|反垃圾限制/i.test(raw) || ['双向受限', '永久受限', '受限', '限时受限'].includes(state)) {
    return { label: 'PEER_FLOOD 陌生人风控', query: '反垃圾' }
  }
  if (/FLOOD_WAIT[_\s]?\d+|平台限流|频控限流/i.test(raw)) {
    return { label: 'FLOOD_WAIT 频控限流', query: '限流' }
  }
  if (/USER_PRIVACY_RESTRICTED|隐私设置|禁止被陌生人/i.test(raw)) {
    return { label: 'USER_PRIVACY_RESTRICTED 隐私拦截', query: '隐私' }
  }
  const authHit = raw.match(/AUTH_KEY_UNREGISTERED|SESSION_REVOKED|USER_DEACTIVATED/i)
  if (authHit || /登录已失效|登录失效|登录已被撤销|密钥被多处同时使用|账号已被停用|封禁/i.test(raw)) {
    return { label: '会话失效 / 账号被封', query: authHit ? authHit[0] : '失效' }
  }
  if (/FROZEN_METHOD_INVALID|FROZEN_PARTICIPANT_MISSING|疑似冻结|冻结限制|已冻结/i.test(raw)) {
    return { label: '账号疑似受限 / 冻结', query: '冻结' }
  }
  if (/CHAT_WRITE_FORBIDDEN|CHAT_SEND_PLAIN_FORBIDDEN|CHAT_RESTRICTED|禁言|不允许当前账号发送|禁止发送纯文字|无发言权/i.test(raw)) {
    return { label: '群组禁言 / 无发言权限', query: '禁言' }
  }
  if (/超时|timeout|timed out/i.test(raw)) return { label: '网络 / 代理连接超时', query: '超时' }
  const label = raw.length > 30 ? `${raw.slice(0, 30)}…` : raw
  const query = raw.length > 22 ? raw.slice(0, 22) : raw
  return { label, query }
}

const failureBreakdown = computed(() => {
  const counts = new Map<string, { label: string; query: string; count: number }>()
  for (const l of baseFiltered.value) {
    if (!ERROR_STATES.has(l.state)) continue
    const norm = normalizeLogFailureReason(l.note, l.state)
    const hit = counts.get(norm.label)
    if (hit) hit.count += 1
    else counts.set(norm.label, { ...norm, count: 1 })
  }
  return Array.from(counts.values())
    .sort((a, b) => b.count - a.count || a.label.localeCompare(b.label))
    .slice(0, 6)
})

const failureCategoryRemediation = computed(() => {
  if (store.role === 'support') return null
  const cat = failureCategoryFilter.value
  if (!cat) return null
  if (cat.includes('群组禁言')) {
    return {
      label: '排查禁言群 / 解禁或退群 →',
      run: () => {
        store.groupDirPresetFilter = { scope: 'write_blocked' }
        emit('navigate', 'group_directory')
      },
    }
  }
  if (cat.includes('代理连接超时')) {
    return {
      label: '打开代理池测速与热迁移 →',
      run: () => {
        store.accountsPresetFilter = { openProxyPool: true }
        emit('navigate', 'accounts')
      },
    }
  }
  if (cat.includes('PEER_FLOOD') || cat.includes('陌生人风控')) {
    return {
      label: '查看受限号并一键申诉 →',
      run: () => {
        store.accountsPresetFilter = { status: 'restricted' }
        emit('navigate', 'accounts')
      },
    }
  }
  if (cat.includes('会话失效') || cat.includes('冻结')) {
    return {
      label: '排查失效 / 冻结账号 →',
      run: () => {
        store.accountsPresetFilter = { status: 'invalid' }
        emit('navigate', 'accounts')
      },
    }
  }
  return null
})

function localDateYmd(offsetDays = 0): string {
  const d = new Date()
  d.setDate(d.getDate() + offsetDays)
  const y = d.getFullYear()
  const m = String(d.getMonth() + 1).padStart(2, '0')
  const day = String(d.getDate()).padStart(2, '0')
  return `${y}-${m}-${day}`
}

const activeDatePreset = computed<'today' | '7d' | '30d' | ''>(() => {
  const today = localDateYmd(0)
  if (!dateFrom.value || dateTo.value !== today) return ''
  if (dateFrom.value === today) return 'today'
  if (dateFrom.value === localDateYmd(-6)) return '7d'
  if (dateFrom.value === localDateYmd(-29)) return '30d'
  return ''
})

function applyDatePreset(preset: 'today' | '7d' | '30d') {
  if (activeDatePreset.value === preset) {
    dateFrom.value = ''
    dateTo.value = ''
    page.value = 1
    void reload()
    return
  }
  dateTo.value = localDateYmd(0)
  dateFrom.value =
    preset === 'today' ? localDateYmd(0) : preset === '7d' ? localDateYmd(-6) : localDateYmd(-29)
  page.value = 1
  void reload()
}

function toggleFailureCategory(label: string) {
  const clean = label.trim()
  if (!clean) return
  failureCategoryFilter.value = failureCategoryFilter.value === clean ? '' : clean
  page.value = 1
}

async function copyLogDetail(l: { time: string; phone: string; op: string; state: string; note: string; operator?: string }) {
  const who = l.phone && l.phone !== '-' ? l.phone : '系统'
  const actor = l.operator ? ` (@${l.operator})` : ''
  const line = `[${l.time}] [${who}] ${l.op}${actor} · ${l.state}${l.note ? ` — ${l.note}` : ''}`
  try {
    await navigator.clipboard.writeText(line)
    toast('已复制日志明细到剪贴板', 'info')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

function clearServerSnapshot() {
  if (serverRows.value !== null) serverRows.value = null
  ++logLoadSeq
  reloading.value = false
}

function setQuickPreset(preset: 'all' | 'errors' | 'mine' | 'audit' | 'bot' | 'roles' | 'nurture' | 'self_heal') {
  quickPreset.value = preset
  if (preset === 'mine') {
    operatorFilter.value = ''
  }
  page.value = 1
  if (serverRows.value !== null) {
    if (dateFrom.value || dateTo.value) {
      void reload()
    } else {
      clearServerSnapshot()
    }
  }
}

function onOperatorSelectChange() {
  if (
    quickPreset.value === 'mine' &&
    operatorFilter.value &&
    operatorFilter.value.trim().toLowerCase() !== (store.username || '').trim().toLowerCase()
  ) {
    quickPreset.value = 'all'
  }
  if (serverRows.value !== null && !dateFrom.value && !dateTo.value) {
    clearServerSnapshot()
  }
  page.value = 1
}

function onLocalDimensionSelectChange() {
  if (serverRows.value !== null && !dateFrom.value && !dateTo.value) {
    clearServerSnapshot()
  }
  page.value = 1
}

function clearSearchInput() {
  search.value = ''
  if (serverRows.value !== null && !dateFrom.value && !dateTo.value) {
    clearServerSnapshot()
  }
  page.value = 1
}

function toggleSearchKeyword(kw: string) {
  const clean = (kw || '').trim()
  if (!clean) return
  const same = search.value.trim() === clean
  search.value = same ? '' : clean
  if (same && serverRows.value !== null && !dateFrom.value && !dateTo.value) {
    clearServerSnapshot()
  }
  page.value = 1
}

function togglePhoneFilter(phone: string) {
  if (!phone) return
  const same = phoneFilter.value === phone
  phoneFilter.value = same ? '' : phone
  if (same && serverRows.value !== null && !dateFrom.value && !dateTo.value) {
    clearServerSnapshot()
  }
  page.value = 1
}

function toggleOperatorFilter(op: string) {
  const clean = (op || '').trim()
  if (!clean) return
  const same = operatorFilter.value.trim().toLowerCase() === clean.toLowerCase()
  operatorFilter.value = same ? '' : clean
  if (
    !same &&
    quickPreset.value === 'mine' &&
    clean.toLowerCase() !== (store.username || '').trim().toLowerCase()
  ) {
    quickPreset.value = 'all'
  }
  if (same && serverRows.value !== null && !dateFrom.value && !dateTo.value) {
    clearServerSnapshot()
  }
  page.value = 1
}

function consumeLogsPresetFilter() {
  const preset = store.logsPresetFilter
  if (!preset) return
  store.logsPresetFilter = null
  clearServerSnapshot()
  search.value = preset.search ?? ''
  phoneFilter.value = preset.phone ?? ''
  stateFilter.value = ''
  operatorFilter.value = preset.operator ?? ''
  quickPreset.value = preset.quickPreset ?? 'all'
  dateFrom.value = ''
  dateTo.value = ''
  failureCategoryFilter.value = ''
  page.value = 1
  if (preset.autoQuery) {
    void reload()
  }
}

onMounted(() => {
  consumeLogsPresetFilter()
})

watch(
  () => store.logsPresetFilter,
  (val) => {
    if (val) consumeLogsPresetFilter()
  },
)

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / pageSize.value)))
// 筛选或清空日志后自动回退越界页码，避免停留在空白页
watch(totalPages, (tp) => {
  if (page.value > tp) page.value = tp
})
const pageRows = computed(() => {
  const start = (page.value - 1) * pageSize.value
  return filtered.value.slice(start, start + pageSize.value)
})

function buildExportQuery(): string {
  const qs = new URLSearchParams()
  if (phoneFilter.value) qs.set('phone', phoneFilter.value)
  if (stateFilter.value) qs.set('state', stateFilter.value)
  const effectiveOp = operatorFilter.value || (quickPreset.value === 'mine' ? store.username || '' : '')
  if (effectiveOp) qs.set('operator', effectiveOp)
  if (
    quickPreset.value === 'errors' ||
    quickPreset.value === 'audit' ||
    quickPreset.value === 'bot' ||
    quickPreset.value === 'roles' ||
    quickPreset.value === 'nurture' ||
    quickPreset.value === 'self_heal'
  ) {
    qs.set('preset', quickPreset.value)
  }
  if (dateFrom.value) qs.set('date_from', dateFrom.value)
  if (dateTo.value) qs.set('date_to', dateTo.value)
  if (search.value.trim()) qs.set('q', search.value.trim())
  const s = qs.toString()
  return s ? `?${s}` : ''
}

async function reload() {
  if (dateFrom.value && dateTo.value && dateFrom.value > dateTo.value) {
    return toast('开始日期不能晚于结束日期', 'error')
  }
  const seq = ++logLoadSeq
  reloading.value = true
  try {
    const effectiveOp = operatorFilter.value || (quickPreset.value === 'mine' ? store.username || '' : '')
    const effectivePreset =
      quickPreset.value === 'errors' ||
      quickPreset.value === 'audit' ||
      quickPreset.value === 'bot' ||
      quickPreset.value === 'roles' ||
      quickPreset.value === 'nurture'
        ? quickPreset.value
        : undefined
    const rows = await api.listLogs(1500, {
      phone: phoneFilter.value || undefined,
      state: stateFilter.value || undefined,
      operator: effectiveOp || undefined,
      preset: effectivePreset,
      date_from: dateFrom.value || undefined,
      date_to: dateTo.value || undefined,
      q: search.value.trim() || undefined,
    })
    if (isUnmounted || seq !== logLoadSeq) return
    if (hasServerFilters.value) {
      serverRows.value = rows
    } else {
      serverRows.value = null
      store.logs = rows
    }
    page.value = 1
    toast(`已从服务端查询 ${rows.length} 条记录`, 'info')
  } catch (e: any) {
    if (!isUnmounted && seq === logLoadSeq) toast(e?.message || '查询服务端日志失败', 'error')
  } finally {
    if (!isUnmounted && seq === logLoadSeq) reloading.value = false
  }
}

async function resetFilters() {
  search.value = ''
  phoneFilter.value = ''
  stateFilter.value = ''
  operatorFilter.value = ''
  quickPreset.value = 'all'
  dateFrom.value = ''
  dateTo.value = ''
  failureCategoryFilter.value = ''
  serverRows.value = null
  page.value = 1
  const seq = ++logLoadSeq
  reloading.value = true
  try {
    const rows = await api.listLogs(400)
    if (isUnmounted || seq !== logLoadSeq) return
    store.logs = rows
  } catch (e: any) {
    if (!isUnmounted && seq === logLoadSeq) toast(e?.message || '重置加载日志失败', 'error')
  } finally {
    if (!isUnmounted && seq === logLoadSeq) reloading.value = false
  }
}

async function clearLogs() {
  if (clearing.value) return
  clearing.value = true
  try {
    const ok = await askConfirm({
      title: '清除全部历史记录',
      message: '清空全部本地操作日志？清除后无法恢复（不影响私信去重账本与任务断点）。',
      confirmText: '确认清除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.clearLogs()
    if (isUnmounted) return
    ++logLoadSeq
    reloading.value = false
    serverRows.value = null
    failureCategoryFilter.value = ''
    store.logs = []
    page.value = 1
    toast('历史记录已清除', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清除历史记录失败', 'error')
  } finally {
    if (!isUnmounted) clearing.value = false
  }
}

async function exportJson() {
  if (exporting.value) return
  if (dateFrom.value && dateTo.value && dateFrom.value > dateTo.value) {
    return toast('开始日期不能晚于结束日期', 'error')
  }
  exporting.value = 'json'
  try {
    const meta = await downloadAuthenticatedFile(
      `/api/logs/export${buildExportQuery()}`,
      'task-logs.json',
    )
    if (meta.truncated) {
      toast(
        `已导出最新 ${meta.totalCount ?? 50000} 条日志（已达单次导出上限，请缩小日期或筛选范围分批导出）`,
        'info',
      )
    } else {
      toast(
        meta.totalCount !== null ? `已导出 ${meta.totalCount} 条 JSON 日志` : '已开始下载 JSON 日志',
        'success',
      )
    }
  } catch (e: any) {
    toast(e?.message || '导出 JSON 日志失败', 'error')
  } finally {
    exporting.value = null
  }
}

async function exportCsv() {
  if (exporting.value) return
  if (dateFrom.value && dateTo.value && dateFrom.value > dateTo.value) {
    return toast('开始日期不能晚于结束日期', 'error')
  }
  exporting.value = 'csv'
  try {
    const meta = await downloadAuthenticatedFile(
      `/api/logs/export-csv${buildExportQuery()}`,
      'task-logs.csv',
    )
    if (meta.truncated) {
      toast(
        `已导出最新 ${meta.totalCount ?? 50000} 条 CSV 日志（已达单次导出上限，请缩小日期或筛选范围分批导出）`,
        'info',
      )
    } else {
      toast(
        meta.totalCount !== null ? `已导出 ${meta.totalCount} 条 CSV 日志` : '已开始下载 CSV 日志',
        'success',
      )
    }
  } catch (e: any) {
    toast(e?.message || '导出 CSV 日志失败', 'error')
  } finally {
    exporting.value = null
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <div class="card space-y-3 p-4">
      <!-- 第一行：搜索输入 + 核心导出与清理动作 -->
      <div class="flex flex-wrap items-center justify-between gap-2.5">
        <div class="relative min-w-[240px] flex-1 sm:max-w-sm">
          <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
          <input
            v-model="search"
            class="input !pl-8 !pr-7"
            placeholder="搜手机号 / 操作 / 操作人 / 详情…"
            @input="page = 1"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); reload() } }"
          />
          <button
            v-if="search"
            type="button"
            class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
            title="清除搜索词"
            @click="clearSearchInput"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <span class="badge badge-gray tabular-nums">共 {{ filtered.length }} 条</span>
          <button
            class="btn btn-sm"
            :disabled="reloading"
            title="按当前筛选条件从数据库查询更早历史日志（最多 1500 条）"
            @click="reload"
          >
            <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': reloading }" />
            {{ hasServerFilters ? '检索服务端' : '刷新' }}
          </button>
          <div class="relative">
            <button
              type="button"
              class="btn btn-primary btn-sm"
              :disabled="Boolean(exporting)"
              @click.stop="showLogExportMenu = !showLogExportMenu"
            >
              <Download class="h-3.5 w-3.5" />
              <span>{{ exporting ? '导出中…' : '导出日志' }}</span>
              <ChevronDown class="h-3.5 w-3.5 opacity-75" />
            </button>
            <div v-if="showLogExportMenu" class="fixed inset-0 z-20" @click="showLogExportMenu = false"></div>
            <div
              v-if="showLogExportMenu"
              class="absolute right-0 z-30 mt-1.5 w-44 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
            >
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="showLogExportMenu = false; exportCsv()"
              >
                <FileSpreadsheet class="h-3.5 w-3.5 text-emerald-600" />
                <span>导出 Excel CSV</span>
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="showLogExportMenu = false; exportJson()"
              >
                <Download class="h-3.5 w-3.5 text-[var(--muted)]" />
                <span>导出原始 JSON</span>
              </button>
            </div>
          </div>
          <button
            v-if="store.role === 'admin'"
            class="btn btn-danger btn-sm"
            :disabled="clearing || (!hasServerFilters && store.logs.length === 0)"
            @click="clearLogs"
          >
            <Trash2 class="h-3.5 w-3.5" />
            {{ clearing ? '清除中…' : '清除' }}
          </button>
        </div>
      </div>

      <!-- 第二行：维度筛选与日期区间 -->
      <div class="flex flex-wrap items-center gap-2 border-t border-[var(--line-subtle)] pt-2.5">
        <AppSelect
          v-model="phoneFilter"
          :options="phoneFilterOptions"
          size="xs"
          fit
          @change="onLocalDimensionSelectChange"
        />
        <AppSelect
          v-model="stateFilter"
          :options="[
            { value: '', label: '全部状态' },
            { value: '成功', label: '成功' },
            { value: '失败', label: '失败' },
            { value: '跳过', label: '跳过' },
            { value: '结果未知', label: '结果未知' },
            { value: '正常', label: '正常' },
            { value: '双向受限', label: '双向受限' },
            { value: '永久受限', label: '永久受限' },
            { value: '限时受限', label: '限时受限' },
            { value: '受限', label: '受限' },
            { value: '登录失效', label: '登录失效' },
            { value: '疑似冻结', label: '疑似冻结' },
          ]"
          size="xs"
          fit
          @change="onLocalDimensionSelectChange"
        />
        <AppSelect
          v-if="distinctOperators.length > 0 || Boolean(operatorFilter)"
          v-model="operatorFilter"
          :options="[
            { value: '', label: '全部操作人' },
            ...distinctOperators.map((op) => ({ value: op, label: `@${op}` })),
          ]"
          size="xs"
          fit
          @change="onOperatorSelectChange"
        />
        <div class="flex flex-wrap items-center gap-1.5">
          <input v-model="dateFrom" type="date" class="input !w-auto !py-1 !text-xs" title="开始日期" @change="page = 1" />
          <span class="text-xs text-[var(--muted)]">~</span>
          <input v-model="dateTo" type="date" class="input !w-auto !py-1 !text-xs" title="结束日期" @change="page = 1" />
        </div>
        <div class="inline-flex items-center gap-1">
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2 py-1 text-[11px] font-medium transition-colors"
            :class="
              activeDatePreset === 'today'
                ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            title="快速检索今天的全部服务端日志"
            @click="applyDatePreset('today')"
          >
            今天
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2 py-1 text-[11px] font-medium transition-colors"
            :class="
              activeDatePreset === '7d'
                ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            title="快速检索近 7 天服务端日志"
            @click="applyDatePreset('7d')"
          >
            近 7 天
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2 py-1 text-[11px] font-medium transition-colors"
            :class="
              activeDatePreset === '30d'
                ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            title="快速检索近 30 天服务端日志"
            @click="applyDatePreset('30d')"
          >
            近 30 天
          </button>
        </div>
        <button
          v-if="search || phoneFilter || stateFilter || operatorFilter || quickPreset !== 'all' || dateFrom || dateTo || failureCategoryFilter || serverRows !== null"
          class="btn btn-ghost btn-xs ml-auto"
          @click="resetFilters"
        >
          重置筛选
        </button>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-2.5 text-xs">
        <div class="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'all'
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="setQuickPreset('all')"
          >
            全部流水
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'errors'
                ? 'bg-rose-600 text-white'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="setQuickPreset('errors')"
          >
            仅看失败 / 异常
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'mine'
                ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="setQuickPreset('mine')"
          >
            我的操作
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'audit'
                ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="setQuickPreset('audit')"
          >
            安全与管理审计
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'bot'
                ? 'bg-indigo-600 text-white'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="setQuickPreset('bot')"
          >
            Bot 矩阵流水
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'roles'
                ? 'bg-violet-600 text-white'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="setQuickPreset('roles')"
          >
            账号角色流水
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'nurture'
                ? 'bg-emerald-600 text-white'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            @click="setQuickPreset('nurture')"
          >
            养号孵化流水
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-[4px] px-2.5 py-0.5 text-[11.5px] font-medium transition-colors"
            :class="
              quickPreset === 'self_heal'
                ? 'bg-amber-600 text-white'
                : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
            "
            title="聚焦代理自动热迁移自愈、定时计划连败熔断、热备接管与 CRM 线索治理等自动化运维流水"
            @click="setQuickPreset('self_heal')"
          >
            自愈与熔断
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-2.5 tabular-nums text-[11.5px] text-[var(--muted)]">
          <span>成功 <strong class="text-emerald-700 dark:text-emerald-400">{{ filteredSummary.ok }}</strong></span>
          <span>失败/异常 <strong class="text-rose-600 dark:text-rose-400">{{ filteredSummary.fail }}</strong></span>
          <span>其他/跳过 <strong class="text-[var(--ink)]">{{ filteredSummary.skip }}</strong></span>
        </div>
      </div>

      <!-- Top 异常原因归因条（点击即过滤对应故障流水） -->
      <div
        v-if="failureBreakdown.length > 0"
        class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5 text-xs"
      >
        <span class="mr-0.5 text-[11.5px] font-medium text-rose-700 dark:text-rose-300">Top 异常归因：</span>
        <button
          v-for="item in failureBreakdown"
          :key="item.label"
          type="button"
          class="cursor-pointer rounded-[4px] border px-2 py-0.5 text-[11px] font-medium transition-colors"
          :class="
            failureCategoryFilter === item.label
              ? 'border-rose-500 bg-rose-600 text-white'
              : 'border-rose-300/60 bg-rose-500/10 text-rose-700 hover:bg-rose-500/20 dark:border-rose-500/30 dark:text-rose-300'
          "
          :title="`点击筛选归类为「${item.label}」的全部异常日志`"
          @click="toggleFailureCategory(item.label)"
        >
          {{ item.label }}
          <span class="ml-1 tabular-nums opacity-80">×{{ item.count }}</span>
        </button>
        <button
          v-if="failureCategoryRemediation"
          type="button"
          class="btn btn-xs ml-auto !border-rose-300/80 !text-rose-700 dark:!border-rose-500/40 dark:!text-rose-300"
          @click="failureCategoryRemediation.run()"
        >
          <ArrowUpRight class="h-3 w-3" />
          {{ failureCategoryRemediation.label }}
        </button>
      </div>
    </div>

    <div class="card overflow-hidden">
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th class="w-44">时间</th>
              <th class="w-40">账号</th>
              <th class="w-44">操作类型</th>
              <th class="w-28">状态</th>
              <th>详细结果</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="pageRows.length === 0">
              <td colspan="5" class="py-12 text-center text-xs text-[var(--muted)]">暂无匹配的任务执行记录</td>
            </tr>
            <tr v-for="l in pageRows" :key="l.id">
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ l.time }}</td>
              <td class="mono text-xs font-medium text-[var(--ink)]">
                <div v-if="l.phone && l.phone.trim() !== '-'" class="group/ph inline-flex items-center gap-1">
                  <button
                    type="button"
                    class="cursor-pointer rounded px-1 py-0.5 text-left transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                    :class="phoneFilter === l.phone ? 'bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
                    :title="phoneFilter === l.phone ? '点击取消按该账号筛选' : '点击仅查看该账号的日志'"
                    @click="togglePhoneFilter(l.phone)"
                  >
                    {{ l.phone }}
                  </button>
                  <button
                    v-if="store.role !== 'support'"
                    type="button"
                    class="cursor-pointer rounded p-0.5 text-[var(--muted)] opacity-0 transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)] group-hover/ph:opacity-100"
                    title="跳转至账号列表定位并排查该账号"
                    @click="jumpToAccountFromLog(l.phone)"
                  >
                    <ArrowUpRight class="h-3 w-3" />
                  </button>
                </div>
                <button
                  v-else
                  type="button"
                  class="cursor-pointer rounded-[4px] px-1.5 py-0.5 font-sans text-[11px] font-medium transition"
                  :class="
                    phoneFilter === '-'
                      ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                      : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]'
                  "
                  :title="phoneFilter === '-' ? '点击取消仅看系统日志' : '点击仅查看系统 / 全局操作日志'"
                  @click="togglePhoneFilter('-')"
                >
                  系统
                </button>
              </td>
              <td class="text-[var(--ink-secondary)]">
                <button
                  type="button"
                  class="cursor-pointer text-left transition hover:text-[var(--accent)] hover:underline"
                  :title="`点击按操作「${l.op}」快速筛选`"
                  @click="toggleSearchKeyword(l.op)"
                >
                  {{ l.op }}
                </button>
                <button
                  v-if="l.operator"
                  type="button"
                  class="ml-1.5 cursor-pointer rounded-[4px] px-1.5 py-0.5 text-[10.5px] font-medium transition hover:text-[var(--accent)]"
                  :class="
                    operatorFilter.trim().toLowerCase() === l.operator.trim().toLowerCase()
                      ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                      : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:bg-[var(--surface-hover)]'
                  "
                  :title="
                    operatorFilter.trim().toLowerCase() === l.operator.trim().toLowerCase()
                      ? '点击取消按该操作人筛选'
                      : `点击仅查看 @${l.operator} 的操作`
                  "
                  @click="toggleOperatorFilter(l.operator)"
                >
                  @{{ l.operator }}
                </button>
              </td>
              <td><span class="badge" :class="statusBadgeClass(l.state)">{{ l.state }}</span></td>
              <td class="text-xs text-[var(--ink-secondary)]">
                <div class="group flex items-start justify-between gap-2">
                  <span class="break-all">{{ l.note }}</span>
                  <button
                    type="button"
                    class="shrink-0 cursor-pointer rounded p-1 text-[var(--muted)] opacity-60 transition hover:bg-[var(--surface-hover)] hover:text-[var(--ink)] group-hover:opacity-100"
                    title="复制该条日志明细"
                    @click="copyLogDetail(l)"
                  >
                    <Copy class="h-3 w-3" />
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3 text-xs text-[var(--muted)]">
        <div class="flex items-center gap-2.5">
          <span class="tabular-nums">第 {{ page }} / {{ totalPages }} 页</span>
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
  </div>
</template>
