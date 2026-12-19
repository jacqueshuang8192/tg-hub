<script setup lang="ts">
/**
 * 操作流水日志视图：支持按手机号、状态、日期区间与关键字组合查询，并提供 CSV / JSON 导出与清空。
 */
import { computed, ref, watch } from 'vue'
import { Download, FileSpreadsheet, RefreshCw, Search, Trash2 } from 'lucide-vue-next'
import { api, statusBadgeClass } from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import { askConfirm, store, toast } from '../stores/app'

const search = ref('')
const phoneFilter = ref('')
const stateFilter = ref('')
const dateFrom = ref('')
const dateTo = ref('')
const page = ref(1)
const pageSize = ref(20)
const reloading = ref(false)

const distinctPhones = computed(() => {
  const s = new Set<string>()
  for (const l of store.logs) {
    if (l.phone) s.add(l.phone)
  }
  return Array.from(s)
})

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  return store.logs.filter((l) => {
    if (phoneFilter.value && l.phone !== phoneFilter.value) return false
    if (stateFilter.value && l.state !== stateFilter.value) return false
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
  if (dateFrom.value) qs.set('date_from', dateFrom.value)
  if (dateTo.value) qs.set('date_to', dateTo.value)
  if (search.value.trim()) qs.set('q', search.value.trim())
  const s = qs.toString()
  return s ? `?${s}` : ''
}

async function reload() {
  reloading.value = true
  try {
    store.logs = await api.listLogs(1500, {
      phone: phoneFilter.value || undefined,
      state: stateFilter.value || undefined,
      date_from: dateFrom.value || undefined,
      date_to: dateTo.value || undefined,
      q: search.value.trim() || undefined,
    })
    page.value = 1
    toast(`已从服务端查询 ${store.logs.length} 条记录`, 'info')
  } catch (e: any) {
    toast(e.message || '查询服务端日志失败', 'error')
  } finally {
    reloading.value = false
  }
}

async function resetFilters() {
  search.value = ''
  phoneFilter.value = ''
  stateFilter.value = ''
  dateFrom.value = ''
  dateTo.value = ''
  page.value = 1
  reloading.value = true
  try {
    store.logs = await api.listLogs(400)
  } catch (e: any) {
    toast(e.message || '重置加载日志失败', 'error')
  } finally {
    reloading.value = false
  }
}

async function clearLogs() {
  const ok = await askConfirm({
    title: '清除全部历史记录',
    message: '清空全部本地操作日志？清除后无法恢复（不影响私信去重账本与任务断点）。',
    confirmText: '确认清除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.clearLogs()
    store.logs = []
    page.value = 1
    toast('历史记录已清除', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

function exportJson() {
  window.open(`/api/logs/export${buildExportQuery()}`, '_blank', 'noopener,noreferrer')
}

function exportCsv() {
  window.open(`/api/logs/export-csv${buildExportQuery()}`, '_blank', 'noopener,noreferrer')
}
</script>

<template>
  <div class="space-y-3.5">
    <div class="card space-y-3 p-4">
      <div class="flex flex-wrap items-center justify-between gap-2.5">
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative w-64">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-slate-400" />
            <input
              v-model="search"
              class="input !pl-8"
              placeholder="搜索手机号 / 操作类型 / 操作人 / 详情…"
              @input="page = 1"
            />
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
            ]"
            fit
            @change="page = 1"
          />
          <input v-model="dateFrom" type="date" class="input !w-auto !text-xs" title="开始日期" @change="page = 1" />
          <span class="text-xs text-slate-400">~</span>
          <input v-model="dateTo" type="date" class="input !w-auto !text-xs" title="结束日期" @change="page = 1" />
          <button
            v-if="search || phoneFilter || stateFilter || dateFrom || dateTo"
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
            {{ search || phoneFilter || stateFilter || dateFrom || dateTo ? '检索服务端' : '刷新' }}
          </button>
          <button class="btn btn-primary btn-sm" title="按当前筛选导出 Excel 可直接打开的 CSV" @click="exportCsv">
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
            :disabled="store.logs.length === 0"
            @click="clearLogs"
          >
            <Trash2 class="h-3.5 w-3.5" />
            清除记录
          </button>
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
              <td colspan="5" class="py-12 text-center text-xs text-slate-400">暂无匹配的任务执行记录</td>
            </tr>
            <tr v-for="l in pageRows" :key="l.id">
              <td class="tabular-nums text-xs text-slate-400">{{ l.time }}</td>
              <td class="mono text-xs font-medium text-slate-800">{{ l.phone }}</td>
              <td class="text-slate-700">
                <span>{{ l.op }}</span>
                <span
                  v-if="l.operator"
                  class="ml-1.5 rounded-[4px] bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--muted)]"
                  title="审计操作人"
                >
                  @{{ l.operator }}
                </span>
              </td>
              <td><span class="badge" :class="statusBadgeClass(l.state)">{{ l.state }}</span></td>
              <td class="break-all text-xs text-slate-600">{{ l.note }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-3 text-xs text-slate-500">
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
