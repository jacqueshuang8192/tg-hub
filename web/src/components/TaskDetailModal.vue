<script setup lang="ts">
/**
 * 任务实时进度明细弹窗：通过 SSE 订阅逐条子项状态、支持在线改名、按状态筛选、停止/恢复/克隆及过滤导出 CSV。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { AlertTriangle, Check, ClipboardCopy, Copy, FileSpreadsheet, Pencil, Play, RefreshCw, RotateCcw, Search, Square, X } from 'lucide-vue-next'
import { api, statusBadgeClass, taskKindName, type TaskItemRecord } from '../api/client'
import { useEscapeKey } from '../composables/useEscapeKey'
import { onTaskItemEvent, store, toast } from '../stores/app'
import AppSelect from './AppSelect.vue'

const items = ref<TaskItemRecord[]>([])
const loading = ref(false)
const query = ref('')
const stateFilter = ref('全部')
const page = ref(1)
const pageSize = 15

// Inline task rename state
const editingName = ref(false)
const nameDraft = ref('')
const savingName = ref(false)

const task = computed(() => store.tasks.find((t) => t.id === store.detailTaskId) || null)

useEscapeKey(
  () => Boolean(store.detailTaskId),
  () => {
    if (editingName.value) {
      editingName.value = false
    } else {
      store.detailTaskId = null
    }
  },
)
/** 资源级 RBAC：仅客服（support）角色只允许启停/重命名「私聊自动回复」任务，其他任务仅只读查看明细。 */
const canMutateTask = computed(
  () => Boolean(task.value) && (store.role !== 'support' || task.value?.kind === 'auto_reply'),
)

async function loadItems(id: string) {
  loading.value = true
  try {
    const [latestTask, res] = await Promise.all([
      api.getTask(id).catch(() => null),
      api.getTaskItems(id),
    ])
    // 防止快速切换不同任务时旧请求的慢响应覆盖当前任务明细
    if (store.detailTaskId !== id) return
    if (latestTask) {
      const idx = store.tasks.findIndex((t) => t.id === latestTask.id)
      if (idx >= 0) store.tasks[idx] = latestTask
    }
    items.value = res
    page.value = 1
  } catch (e: any) {
    if (store.detailTaskId === id) {
      toast(e.message || '加载明细失败', 'error')
    }
  } finally {
    if (store.detailTaskId === id) {
      loading.value = false
    }
  }
}

watch(
  () => store.detailTaskId,
  (id) => {
    query.value = ''
    stateFilter.value = '全部'
    editingName.value = false
    if (id) loadItems(id)
    else items.value = []
  },
  { immediate: true },
)

function startRename() {
  if (!task.value) return
  nameDraft.value = task.value.name
  editingName.value = true
}

async function saveRename() {
  if (!task.value) return
  const next = nameDraft.value.trim()
  if (!next) return toast('任务名称不能为空', 'error')
  savingName.value = true
  try {
    await api.renameTask(task.value.id, next)
    editingName.value = false
    toast('任务名称已更新', 'success')
  } catch (e: any) {
    toast(e.message || '重命名失败', 'error')
  } finally {
    savingName.value = false
  }
}

function csvCell(v: unknown): string {
  const raw = String(v ?? '')
  const trimmed = raw.replace(/^ +/, '')
  let guarded = raw
  if (/^[=@\t\r]/.test(trimmed) || (/^[+-]/.test(trimmed) && !/^[+-]\d*$/.test(trimmed))) {
    guarded = `'${raw}`
  }
  return /[",\r\n]/.test(guarded) ? `"${guarded.replace(/"/g, '""')}"` : guarded
}

function exportFilteredCsv() {
  if (!task.value || filtered.value.length === 0) return toast('当前筛选下没有可导出的明细', 'info')
  const lines = ['\uFEFF序号,账号,目标/项目,状态,结果说明,更新时间']
  for (const it of filtered.value) {
    lines.push(
      [it.seq, it.account_label, it.target_label, it.state, it.note, it.updated_at]
        .map(csvCell)
        .join(','),
    )
  }
  const blob = new Blob([lines.join('\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  const safeName = task.value.name.replace(/[\\/:*?"<>|]/g, '_').slice(0, 40)
  a.href = url
  a.download = `${safeName || 'task'}-items.csv`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

const unsub = onTaskItemEvent((it) => {
  if (it.task_id !== store.detailTaskId) return
  const idx = items.value.findIndex((x) => x.item_key === it.item_key)
  if (idx >= 0) items.value[idx] = it
  else items.value.push(it)
})
onBeforeUnmount(unsub)

const filtered = computed(() => {
  const q = query.value.trim().toLowerCase()
  return items.value.filter((it) => {
    if (stateFilter.value !== '全部' && it.state !== stateFilter.value) return false
    if (!q) return true
    return (
      it.account_label.toLowerCase().includes(q) ||
      it.target_label.toLowerCase().includes(q) ||
      it.state.toLowerCase().includes(q) ||
      it.note.toLowerCase().includes(q)
    )
  })
})

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / pageSize)))
const pageItems = computed(() => {
  const start = (page.value - 1) * pageSize
  return filtered.value.slice(start, start + pageSize)
})

const distinctStates = computed(() => {
  const s = new Set<string>(['全部'])
  items.value.forEach((it) => {
    if (it.state) s.add(it.state)
  })
  return Array.from(s)
})

const failedItems = computed(() =>
  items.value.filter((it) => it.state === '失败' || it.state === '结果未知'),
)

const failureBreakdown = computed(() => {
  const counts = new Map<string, number>()
  for (const it of failedItems.value) {
    const raw = (it.note || '未知原因').trim()
    // 归一化带秒数/动态数字后缀的报错（如 FLOOD_WAIT_35 / SLOWMODE_WAIT_120），便于汇总归因
    const norm = raw
      .replace(/\b(FLOOD_WAIT|SLOWMODE_WAIT)_\d+\b/gi, '$1')
      .split(/\r?\n/)[0]
      .trim()
      .slice(0, 42) || '未知原因'
    counts.set(norm, (counts.get(norm) || 0) + 1)
  }
  return Array.from(counts.entries())
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .slice(0, 5)
    .map(([reason, count]) => ({ reason, count }))
})

function filterByFailureReason(reason: string) {
  if (query.value === reason && stateFilter.value === '失败') {
    query.value = ''
    stateFilter.value = '全部'
  } else {
    query.value = reason
    if (distinctStates.value.includes('失败')) {
      stateFilter.value = '失败'
    }
  }
  page.value = 1
}

async function copyFailedTargets() {
  const unique = Array.from(
    new Set(
      failedItems.value
        .map((it) => it.target_label.trim())
        .filter((s) => s && s !== '-'),
    ),
  )
  if (unique.length === 0) return toast('当前没有可复制的失败目标', 'info')
  try {
    await navigator.clipboard.writeText(unique.join('\n'))
    toast(`已复制 ${unique.length} 条去重失败目标到剪贴板，可直接粘贴重跑或拉黑`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

const isRunning = computed(() => task.value && ['执行中', '正在停止'].includes(task.value.status))
const canRetryFailed = computed(
  () =>
    canMutateTask.value &&
    !isRunning.value &&
    Boolean(task.value) &&
    (task.value?.failed ?? 0) > 0 &&
    !['auto_reply', 'direct_watch', 'direct_keyword', 'channel_relay'].includes(task.value!.kind),
)

async function stop() {
  if (!task.value) return
  try {
    await api.stopTask(task.value.id)
    toast('已发送停止指令，等待当前请求结束', 'info')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

async function resume() {
  if (!task.value) return
  try {
    await api.resumeTask(task.value.id)
    toast('任务已恢复执行（自动跳过已完成与结果未知项）', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

async function cloneCurrent() {
  if (!task.value) return
  try {
    const next = await api.cloneTask(task.value.id)
    toast('已复刻当前任务配置并启动新任务', 'success')
    store.detailTaskId = next.id
  } catch (e: any) {
    toast(e.message || '克隆任务失败', 'error')
  }
}

async function retryFailedCurrent() {
  if (!task.value) return
  try {
    const next = await api.retryFailedTask(task.value.id)
    toast('已启动「仅重跑失败项」任务', 'success')
    store.detailTaskId = next.id
  } catch (e: any) {
    toast(e.message || '重跑失败项失败', 'error')
  }
}
</script>

<template>
  <div
    v-if="store.detailTaskId && task"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="store.detailTaskId = null"
  >
    <div class="modal-panel flex max-h-[88dvh] w-full max-w-5xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--line-subtle)] px-6 py-4">
        <div class="min-w-0 flex-1">
          <div class="flex flex-wrap items-center gap-2">
            <template v-if="editingName">
              <input
                v-model="nameDraft"
                class="input !h-8 !w-64 text-sm"
                maxlength="80"
                @keyup.enter="saveRename"
                @keydown.escape.stop="editingName = false"
              />
              <button class="btn btn-primary btn-xs" :disabled="savingName" @click="saveRename">
                <Check class="h-3 w-3" />
                保存
              </button>
              <button class="btn btn-xs" @click="editingName = false">取消</button>
            </template>
            <template v-else>
              <h3 class="truncate text-[15.5px] font-semibold text-[var(--ink)]">{{ task.name }}</h3>
              <button
                v-if="canMutateTask"
                class="btn btn-ghost btn-xs !px-1.5"
                title="重命名任务"
                @click="startRename"
              >
                <Pencil class="h-3 w-3" />
              </button>
            </template>
            <span class="badge badge-gray">{{ taskKindName(task.kind) }}</span>
            <span class="badge" :class="statusBadgeClass(task.status)">{{ task.status }}</span>
          </div>
          <p class="mt-1 text-xs text-[var(--muted)]">
            {{ task.summary || '—' }}
            <span v-if="task.countdown" class="tabular-nums ml-2 font-medium text-[var(--accent)]">
              · {{ task.countdown }}
            </span>
          </p>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            v-if="canRetryFailed"
            class="btn btn-sm"
            title="仅针对明确失败的目标项创建重跑任务（自动跳过已完成与结果未知项）"
            @click="retryFailedCurrent"
          >
            <RotateCcw class="h-3.5 w-3.5 text-amber-600 dark:text-amber-400" />
            仅重跑失败
          </button>
          <button
            v-if="canMutateTask && store.role !== 'support'"
            class="btn btn-sm"
            title="复用当前任务全部参数启动一次新任务"
            @click="cloneCurrent"
          >
            <Copy class="h-3.5 w-3.5" />
            克隆配置
          </button>
          <button v-if="canMutateTask && isRunning" class="btn btn-danger btn-sm" @click="stop">
            <Square class="h-3 w-3 fill-current" />
            停止任务
          </button>
          <button v-else-if="canMutateTask && task.status !== '已完成'" class="btn btn-primary btn-sm" @click="resume">
            <Play class="h-3 w-3 fill-current" />
            继续 / 恢复
          </button>
          <button class="btn btn-sm" @click="loadItems(task.id)">
            <RefreshCw class="h-3.5 w-3.5" />
          </button>
          <button class="btn btn-ghost btn-sm" @click="store.detailTaskId = null">
            <X class="h-4 w-4" />
          </button>
        </div>
      </div>

      <div
        v-if="task.stats && Object.keys(task.stats).length > 0 && task.stats.phase"
        class="tabular-nums flex flex-wrap gap-5 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-2.5 text-xs text-[var(--ink-secondary)]"
      >
        <span>阶段：<strong class="text-[var(--ink)]">{{ task.stats.phase }}</strong></span>
        <span>已扫描：<strong class="text-[var(--ink)]">{{ task.stats.scanned ?? 0 }}</strong></span>
        <span>已过滤：<strong class="text-[var(--ink)]">{{ task.stats.filtered ?? 0 }}</strong></span>
        <span>已去重：<strong class="text-[var(--ink)]">{{ task.stats.duplicate ?? 0 }}</strong></span>
        <span>机器人：<strong class="text-[var(--ink)]">{{ task.stats.bots ?? 0 }}</strong></span>
        <span v-if="task.kind === 'direct_keyword'">
          命中：<strong class="text-emerald-600 dark:text-emerald-400">{{ task.stats.matched ?? 0 }}</strong> · 未命中：<strong>{{ task.stats.unmatched ?? 0 }}</strong>
        </span>
      </div>

      <!-- 失败原因归因分布条（点击任意原因胶囊一键过滤明细） -->
      <div
        v-if="failureBreakdown.length > 0"
        class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-rose-50/60 px-6 py-2 text-xs dark:bg-rose-950/25"
      >
        <div class="flex flex-wrap items-center gap-1.5">
          <span class="inline-flex items-center gap-1 font-medium text-rose-700 dark:text-rose-300">
            <AlertTriangle class="h-3.5 w-3.5" />
            失败原因归因 Top {{ failureBreakdown.length }}：
          </span>
          <button
            v-for="item in failureBreakdown"
            :key="item.reason"
            type="button"
            class="inline-flex cursor-pointer items-center gap-1 rounded-[5px] border px-2 py-0.5 text-[11px] transition"
            :class="
              query === item.reason
                ? 'border-rose-500 bg-rose-600 text-white'
                : 'border-rose-200 bg-[var(--surface)] text-rose-700 hover:border-rose-400 dark:border-rose-800/60 dark:text-rose-300'
            "
            title="点击按此失败原因过滤下方明细"
            @click="filterByFailureReason(item.reason)"
          >
            <span class="max-w-[200px] truncate">{{ item.reason }}</span>
            <span class="tabular-nums font-semibold">×{{ item.count }}</span>
          </button>
        </div>
        <button
          type="button"
          class="btn btn-xs shrink-0"
          title="复制所有失败/未知项的去重目标列表到剪贴板"
          @click="copyFailedTargets"
        >
          <ClipboardCopy class="h-3 w-3" />
          复制失败目标 ({{ failedItems.length }})
        </button>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-3">
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="query"
              class="input !w-64 !pl-8"
              placeholder="搜索账号、目标、状态或说明…"
              @input="page = 1"
            />
          </div>
          <AppSelect
            v-model="stateFilter"
            :options="distinctStates.map((s) => ({ value: s, label: s }))"
            class="!w-36"
            @change="page = 1"
          />
          <button
            class="btn btn-xs"
            :disabled="filtered.length === 0"
            title="按当前筛选条件导出 Excel 可直接打开的 CSV 明细"
            @click="exportFilteredCsv"
          >
            <FileSpreadsheet class="h-3.5 w-3.5" />
            导出明细 CSV
          </button>
        </div>
        <div class="tabular-nums text-xs text-[var(--muted)]">
          成功 <strong class="text-emerald-600 dark:text-emerald-400">{{ task.succeeded }}</strong> · 跳过/待审
          <strong class="text-amber-600 dark:text-amber-400">{{ task.skipped }}</strong> · 失败/未知
          <strong class="text-rose-600 dark:text-rose-400">{{ task.failed }}</strong> · 明细共 {{ filtered.length }} 条
        </div>
      </div>

      <div class="table-wrap flex-1 overflow-y-auto px-2 pb-2">
        <div v-if="loading" class="py-14 text-center text-xs text-[var(--muted)]">正在加载任务明细…</div>
        <div v-else-if="pageItems.length === 0" class="py-14 text-center text-xs text-[var(--muted)]">暂无明细记录</div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th class="w-14">#</th>
              <th>账号</th>
              <th>目标 / 项目</th>
              <th class="w-28">状态</th>
              <th>结果说明</th>
              <th class="w-40">更新时间</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="it in pageItems" :key="it.item_key">
              <td class="tabular-nums text-[var(--muted)]">{{ it.seq }}</td>
              <td class="font-medium text-[var(--ink)]">{{ it.account_label }}</td>
              <td class="text-[var(--ink-secondary)]">{{ it.target_label }}</td>
              <td>
                <span class="badge" :class="statusBadgeClass(it.state)">{{ it.state }}</span>
              </td>
              <td class="max-w-md break-all text-xs text-[var(--ink-secondary)]">{{ it.note }}</td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ it.updated_at }}</td>
            </tr>
          </tbody>
        </table>
      </div>

      <div class="flex items-center justify-between border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3 text-xs text-[var(--muted)]">
        <span class="tabular-nums">第 {{ page }} / {{ totalPages }} 页 · 每页 {{ pageSize }} 条</span>
        <div class="flex gap-1.5">
          <button class="btn btn-xs" :disabled="page <= 1" @click="page--">上一页</button>
          <button class="btn btn-xs" :disabled="page >= totalPages" @click="page++">下一页</button>
        </div>
      </div>
    </div>
  </div>
</template>
