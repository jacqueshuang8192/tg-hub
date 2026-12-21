<script setup lang="ts">
/**
 * 操作流水日志视图：支持按手机号、状态、日期区间与关键字组合查询，并提供 CSV / JSON 导出与清空。
 */
import { computed, onMounted, ref, watch } from 'vue'
import { Download, FileSpreadsheet, RefreshCw, Search, Trash2, X } from 'lucide-vue-next'
import { api, statusBadgeClass } from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import { askConfirm, store, toast } from '../stores/app'

const search = ref('')
const phoneFilter = ref('')
const stateFilter = ref('')
const operatorFilter = ref('')
const quickPreset = ref<'all' | 'errors' | 'mine' | 'audit'>('all')
const dateFrom = ref('')
const dateTo = ref('')
const page = ref(1)
const pageSize = ref(20)
const reloading = ref(false)
const clearing = ref(false)
let logLoadSeq = 0

const distinctPhones = computed(() => {
  const s = new Set<string>()
  for (const l of store.logs) {
    if (l.phone) s.add(l.phone)
  }
  return Array.from(s)
})

const distinctOperators = computed(() => {
  const s = new Set<string>()
  for (const l of store.logs) {
    if (l.operator?.trim()) s.add(l.operator.trim())
  }
  return Array.from(s).sort()
})

const ERROR_STATES = new Set([
  '失败',
  '结果未知',
  '双向受限',
  '永久受限',
  '登录失效',
  '疑似冻结',
  '连接失败',
  '检测失败',
  '连接超时',
])
const AUDIT_OP_KEYWORDS = ['登录', '改密', '备份', '恢复', '删除', '清空', '导出', '子账号', 'API', '加固', '设置', '迁移']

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

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  const me = (store.username || '').trim().toLowerCase()
  return store.logs.filter((l) => {
    if (quickPreset.value === 'errors' && !ERROR_STATES.has(l.state)) return false
    if (quickPreset.value === 'mine' && (!me || (l.operator || '').trim().toLowerCase() !== me)) {
      return false
    }
    if (
      quickPreset.value === 'audit' &&
      !l.operator &&
      !AUDIT_OP_KEYWORDS.some((kw) => l.op.includes(kw))
    ) {
      return false
    }
    if (phoneFilter.value && l.phone !== phoneFilter.value) return false
    if (stateFilter.value && l.state !== stateFilter.value) return false
    if (operatorFilter.value && (l.operator || '').trim() !== operatorFilter.value) return false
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

function setQuickPreset(preset: 'all' | 'errors' | 'mine' | 'audit') {
  quickPreset.value = preset
  page.value = 1
}

function togglePhoneFilter(phone: string) {
  if (!phone) return
  phoneFilter.value = phoneFilter.value === phone ? '' : phone
  page.value = 1
}

function toggleOperatorFilter(op: string) {
  const clean = (op || '').trim()
  if (!clean) return
  operatorFilter.value = operatorFilter.value === clean ? '' : clean
  page.value = 1
}

function consumeLogsPresetFilter() {
  const preset = store.logsPresetFilter
  if (!preset) return
  store.logsPresetFilter = null
  search.value = preset.search ?? ''
  phoneFilter.value = preset.phone ?? ''
  stateFilter.value = ''
  operatorFilter.value = preset.operator ?? ''
  quickPreset.value = preset.quickPreset ?? 'all'
  dateFrom.value = ''
  dateTo.value = ''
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
  if (quickPreset.value === 'errors' || quickPreset.value === 'audit') {
    qs.set('preset', quickPreset.value)
  }
  if (dateFrom.value) qs.set('date_from', dateFrom.value)
  if (dateTo.value) qs.set('date_to', dateTo.value)
  if (search.value.trim()) qs.set('q', search.value.trim())
  const s = qs.toString()
  return s ? `?${s}` : ''
}

async function reload() {
  if (reloading.value) return
  if (dateFrom.value && dateTo.value && dateFrom.value > dateTo.value) {
    return toast('开始日期不能晚于结束日期', 'error')
  }
  const seq = ++logLoadSeq
  reloading.value = true
  try {
    const effectiveOp = operatorFilter.value || (quickPreset.value === 'mine' ? store.username || '' : '')
    const effectivePreset =
      quickPreset.value === 'errors' || quickPreset.value === 'audit' ? quickPreset.value : undefined
    const rows = await api.listLogs(1500, {
      phone: phoneFilter.value || undefined,
      state: stateFilter.value || undefined,
      operator: effectiveOp || undefined,
      preset: effectivePreset,
      date_from: dateFrom.value || undefined,
      date_to: dateTo.value || undefined,
      q: search.value.trim() || undefined,
    })
    if (seq !== logLoadSeq) return
    store.logs = rows
    page.value = 1
    toast(`已从服务端查询 ${store.logs.length} 条记录`, 'info')
  } catch (e: any) {
    if (seq === logLoadSeq) toast(e.message || '查询服务端日志失败', 'error')
  } finally {
    if (seq === logLoadSeq) reloading.value = false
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
  page.value = 1
  const seq = ++logLoadSeq
  reloading.value = true
  try {
    const rows = await api.listLogs(400)
    if (seq !== logLoadSeq) return
    store.logs = rows
  } catch (e: any) {
    if (seq === logLoadSeq) toast(e.message || '重置加载日志失败', 'error')
  } finally {
    if (seq === logLoadSeq) reloading.value = false
  }
}

async function clearLogs() {
  if (clearing.value) return
  const ok = await askConfirm({
    title: '清除全部历史记录',
    message: '清空全部本地操作日志？清除后无法恢复（不影响私信去重账本与任务断点）。',
    confirmText: '确认清除',
    danger: true,
  })
  if (!ok) return
  clearing.value = true
  try {
    await api.clearLogs()
    store.logs = []
    page.value = 1
    toast('历史记录已清除', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    clearing.value = false
  }
}

function exportJson() {
  if (dateFrom.value && dateTo.value && dateFrom.value > dateTo.value) {
    return toast('开始日期不能晚于结束日期', 'error')
  }
  window.open(`/api/logs/export${buildExportQuery()}`, '_blank', 'noopener,noreferrer')
}

function exportCsv() {
  if (dateFrom.value && dateTo.value && dateFrom.value > dateTo.value) {
    return toast('开始日期不能晚于结束日期', 'error')
  }
  window.open(`/api/logs/export-csv${buildExportQuery()}`, '_blank', 'noopener,noreferrer')
}
</script>

<template>
  <div class="space-y-3.5">
    <div class="card space-y-3 p-4">
      <div class="flex flex-wrap items-center justify-between gap-2.5">
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative w-64">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="search"
              class="input !pl-8 !pr-7"
              placeholder="搜手机号 / 操作 / 操作人 / 详情…"
              @input="page = 1"
            />
            <button
              v-if="search"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="search = ''; page = 1"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <AppSelect
            v-model="phoneFilter"
            :options="[
              { value: '', label: '全部账号' },
              ...distinctPhones.map((p) => ({ value: p, label: p })),
            ]"
            fit
            @change="page = 1"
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
              { value: '登录失效', label: '登录失效' },
              { value: '疑似冻结', label: '疑似冻结' },
            ]"
            fit
            @change="page = 1"
          />
          <AppSelect
            v-if="distinctOperators.length > 0"
            v-model="operatorFilter"
            :options="[
              { value: '', label: '全部操作人' },
              ...distinctOperators.map((op) => ({ value: op, label: `@${op}` })),
            ]"
            fit
            @change="page = 1"
          />
          <input v-model="dateFrom" type="date" class="input !w-auto !text-xs" title="开始日期" @change="page = 1" />
          <span class="text-xs text-[var(--muted)]">~</span>
          <input v-model="dateTo" type="date" class="input !w-auto !text-xs" title="结束日期" @change="page = 1" />
          <button
            v-if="search || phoneFilter || stateFilter || operatorFilter || quickPreset !== 'all' || dateFrom || dateTo"
            class="btn btn-ghost btn-xs"
            @click="resetFilters"
          >
            重置
          </button>
          <span class="badge badge-gray tabular-nums">共 {{ filtered.length }} 条</span>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <button
            class="btn btn-sm"
            :disabled="reloading"
            title="按当前筛选条件从数据库查询更早历史日志（最多 1500 条）"
            @click="reload"
          >
            <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': reloading }" />
            {{ hasServerFilters ? '检索服务端' : '刷新' }}
          </button>
          <button class="btn btn-primary btn-sm" title="按当前筛选（含异常/审计快捷视图）导出 Excel 可直接打开的 CSV" @click="exportCsv">
            <FileSpreadsheet class="h-3.5 w-3.5" />
            导出 CSV
          </button>
          <button class="btn btn-sm" @click="exportJson">
            <Download class="h-3.5 w-3.5" />
            JSON
          </button>
          <button
            v-if="store.role === 'admin'"
            class="btn btn-danger btn-sm"
            :disabled="clearing || store.logs.length === 0"
            @click="clearLogs"
          >
            <Trash2 class="h-3.5 w-3.5" />
            {{ clearing ? '清除中…' : '清除记录' }}
          </button>
        </div>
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
                ? 'bg-[var(--accent)] text-white'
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
        </div>
        <div class="flex flex-wrap items-center gap-2.5 tabular-nums text-[11.5px] text-[var(--muted)]">
          <span>成功 <strong class="text-emerald-700 dark:text-emerald-400">{{ filteredSummary.ok }}</strong></span>
          <span>失败/异常 <strong class="text-rose-600 dark:text-rose-400">{{ filteredSummary.fail }}</strong></span>
          <span>其他/跳过 <strong class="text-[var(--ink)]">{{ filteredSummary.skip }}</strong></span>
        </div>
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
                <button
                  v-if="l.phone"
                  type="button"
                  class="cursor-pointer rounded px-1 py-0.5 text-left transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                  :class="phoneFilter === l.phone ? 'bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
                  :title="phoneFilter === l.phone ? '点击取消按该账号筛选' : '点击仅查看该账号的日志'"
                  @click="togglePhoneFilter(l.phone)"
                >
                  {{ l.phone }}
                </button>
                <span v-else class="text-[var(--muted)]">—</span>
              </td>
              <td class="text-[var(--ink-secondary)]">
                <span>{{ l.op }}</span>
                <button
                  v-if="l.operator"
                  type="button"
                  class="ml-1.5 cursor-pointer rounded-[4px] px-1.5 py-0.5 text-[10.5px] font-medium transition hover:text-[var(--accent)]"
                  :class="
                    operatorFilter === l.operator.trim()
                      ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                      : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:bg-[var(--surface-hover)]'
                  "
                  :title="operatorFilter === l.operator.trim() ? '点击取消按该操作人筛选' : `点击仅查看 @${l.operator} 的操作`"
                  @click="toggleOperatorFilter(l.operator)"
                >
                  @{{ l.operator }}
                </button>
              </td>
              <td><span class="badge" :class="statusBadgeClass(l.state)">{{ l.state }}</span></td>
              <td class="break-all text-xs text-[var(--ink-secondary)]">{{ l.note }}</td>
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
