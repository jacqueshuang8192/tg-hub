<script setup lang="ts">
/**
 * 私信去重账本与黑名单管理弹窗。
 *
 * 支持按用户 ID / 状态检索防重记录、导出 CSV、手动粘贴或从 TXT/CSV 文件批量载入黑名单（支持 @用户名自动解析），以及逐条移除记录。
 */
import { computed, ref, watch } from 'vue'
import { Ban, Copy, Download, Search, Upload, X } from 'lucide-vue-next'
import { api, type DedupEntry } from '../../api/client'
import { askConfirm, refreshDashboard, store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{ (e: 'close'): void }>()
useEscapeKey(
  () => props.open,
  () => emit('close'),
)

const dedupSearch = ref('')
const dedupStatusFilter = ref<'all' | 'sent' | 'blacklist'>('all')
const dedupEntries = ref<DedupEntry[]>([])
const dedupLoading = ref(false)
const blacklistInput = ref('')
const blacklistBusy = ref(false)
const removingUserId = ref<number | null>(null)
let dedupLoadSeq = 0

const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)

const visibleDedupEntries = computed(() => {
  if (dedupStatusFilter.value === 'all') return dedupEntries.value
  return dedupEntries.value.filter((e) => e.status === dedupStatusFilter.value)
})

const hasActiveDedupFilter = computed(
  () => Boolean(dedupSearch.value.trim()) || dedupStatusFilter.value !== 'all',
)

async function loadDedupList() {
  const seq = ++dedupLoadSeq
  dedupLoading.value = true
  try {
    const res = await api.dedupList(dedupSearch.value.trim(), 200, dedupStatusFilter.value)
    if (seq !== dedupLoadSeq) return
    dedupEntries.value = res.entries
  } catch (e: any) {
    if (seq === dedupLoadSeq) toast(e.message || '读取去重账本失败', 'error')
  } finally {
    if (seq === dedupLoadSeq) dedupLoading.value = false
  }
}

function resetDedupFilters() {
  dedupSearch.value = ''
  dedupStatusFilter.value = 'all'
  void loadDedupList()
}

async function copyDedupUserId(uid: number) {
  try {
    await navigator.clipboard.writeText(String(uid))
    toast(`已复制用户 ID ${uid}`, 'success')
  } catch {
    toast('复制失败，请手动选中复制', 'error')
  }
}

function selectDedupStatusFilter(next: 'all' | 'sent' | 'blacklist') {
  if (dedupStatusFilter.value === next) return
  dedupStatusFilter.value = next
  void loadDedupList()
}

watch(
  () => props.open,
  (val) => {
    if (val) void loadDedupList()
  },
)

function onLoadBlacklistFile(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  if (!f) return
  if (f.size > 2 * 1024 * 1024) {
    input.value = ''
    return toast('黑名单文件不能超过 2 MB，请分批导入', 'error')
  }
  const reader = new FileReader()
  reader.onload = () => {
    const content = typeof reader.result === 'string' ? reader.result : ''
    blacklistInput.value = blacklistInput.value.trim()
      ? `${blacklistInput.value.trim()}\n${content}`
      : content
    toast(`已载入黑名单文件 ${f.name}，点击「加入黑名单」确认导入`, 'info')
  }
  reader.readAsText(f)
  input.value = ''
}

async function addBlacklist() {
  if (blacklistBusy.value) return
  if (!blacklistInput.value.trim()) return toast('请输入要拉黑屏蔽的用户数字 ID 或 @用户名', 'error')
  blacklistBusy.value = true
  try {
    const res = await api.dedupAddBlacklist(blacklistInput.value)
    blacklistInput.value = ''
    await Promise.all([loadDedupList(), refreshDashboard()])
    const resolvedNote =
      res.resolved_usernames && res.resolved_usernames > 0
        ? `（含自动解析 @用户名 ${res.resolved_usernames} 个）`
        : ''
    const failedNote =
      res.failed_usernames && res.failed_usernames.length > 0
        ? `；未能解析：${res.failed_usernames.slice(0, 5).join(', ')}`
        : ''
    toast(
      `已加入 ${res.added} 条黑名单用户${resolvedNote}${failedNote}`,
      res.failed_usernames && res.failed_usernames.length > 0 ? 'info' : 'success',
    )
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    blacklistBusy.value = false
  }
}

async function removeDedupItem(entry: DedupEntry) {
  if (removingUserId.value !== null) return
  if (entry.status === 'blacklist') {
    const ok = await askConfirm({
      title: '移出全局黑名单',
      message: `确定将用户 ${entry.user_id} 移出全局黑名单？移出后后续私信任务可能重新触达该用户。`,
      confirmText: '确认移出',
      danger: true,
    })
    if (!ok) return
  }
  removingUserId.value = entry.user_id
  try {
    await api.dedupRemove(entry.user_id)
    dedupEntries.value = dedupEntries.value.filter((e) => e.user_id !== entry.user_id)
    await refreshDashboard()
    toast(`已移除记录 ${entry.user_id}`, 'info')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    removingUserId.value = null
  }
}

function exportDedupCsv() {
  const qs = new URLSearchParams()
  const q = dedupSearch.value.trim()
  if (q) qs.set('q', q)
  if (dedupStatusFilter.value !== 'all') qs.set('status', dedupStatusFilter.value)
  const suffix = qs.toString() ? `?${qs.toString()}` : ''
  window.open(`/api/direct/dedup/export${suffix}`, '_blank', 'noopener,noreferrer')
}
</script>

<template>
  <div
    v-if="open"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="emit('close')"
  >
    <div class="modal-panel flex max-h-[88dvh] w-full max-w-3xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-4">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">私信去重账本与黑名单管理</h3>
          <p class="tabular-nums mt-0.5 text-xs text-[var(--muted)]">
            总记录 {{ store.dedup.total }} 条（已发送 {{ store.dedup.sent }} / 黑名单或待确认 {{ store.dedup.pending }}）
          </p>
        </div>
        <div class="flex items-center gap-2">
          <button class="btn btn-primary btn-xs" @click="exportDedupCsv">
            <Download class="h-3 w-3" />
            {{ hasActiveDedupFilter ? '导出筛选 CSV' : '导出 CSV' }}
          </button>
          <button class="btn btn-xs" @click="emit('close')">关闭</button>
        </div>
      </div>

      <div class="space-y-3 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3">
        <div class="flex flex-wrap items-center gap-2">
          <div class="flex items-center gap-1 rounded-[6px] bg-[var(--surface)] p-0.5">
            <button
              v-for="tab in [
                { k: 'all', l: '全部' },
                { k: 'sent', l: '已发送' },
                { k: 'blacklist', l: '黑名单' },
              ]"
              :key="tab.k"
              type="button"
              class="cursor-pointer rounded-[4px] px-2.5 py-1 text-[11px] font-medium transition-colors"
              :class="
                dedupStatusFilter === tab.k
                  ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                  : 'text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="selectDedupStatusFilter(tab.k as any)"
            >
              {{ tab.l }}
            </button>
          </div>
          <div class="relative flex-1 min-w-[200px]">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="dedupSearch"
              class="input !bg-[var(--surface)] !pl-8 !pr-7 !text-xs"
              placeholder="按用户 ID 或发送者 ID 搜索（支持叠加状态筛选）…"
              @keyup.enter="loadDedupList"
            />
            <button
              v-if="dedupSearch"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="dedupSearch = ''; loadDedupList()"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <button class="btn btn-xs" :disabled="dedupLoading" @click="loadDedupList">查询</button>
          <button v-if="hasActiveDedupFilter" type="button" class="btn btn-ghost btn-xs" @click="resetDedupFilters">
            重置
          </button>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <input
            v-model="blacklistInput"
            class="input flex-1 !bg-[var(--surface)] !text-xs mono"
            placeholder="批量导入黑名单：支持数字 User ID 或 @用户名 / t.me/username（空格或逗号分隔）"
          />
          <label class="btn btn-xs cursor-pointer" title="从本地 TXT 或 CSV 文件载入黑名单">
            <Upload class="h-3 w-3" />
            载入文件
            <input type="file" accept=".txt,.csv,text/plain,text/csv" class="hidden" @change="onLoadBlacklistFile" />
          </label>
          <button class="btn btn-xs" :disabled="blacklistBusy" @click="addBlacklist">
            <Ban class="h-3 w-3" />
            加入黑名单
          </button>
        </div>
      </div>

      <div class="table-wrap flex-1 overflow-y-auto px-2 py-2">
        <div v-if="dedupLoading" class="py-10 text-center text-xs text-[var(--muted)]">加载去重记录中…</div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th>目标用户 ID</th>
              <th>状态</th>
              <th>发送账号 ID</th>
              <th>更新时间</th>
              <th class="w-20 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="visibleDedupEntries.length === 0">
              <td colspan="5" class="py-10 text-center text-xs text-[var(--muted)]">暂无匹配记录</td>
            </tr>
            <tr v-for="e in visibleDedupEntries" :key="e.user_id">
              <td class="mono text-xs font-semibold text-[var(--ink)]">
                <button
                  type="button"
                  class="inline-flex cursor-pointer items-center gap-1 hover:text-[var(--accent)]"
                  title="点击复制用户 ID"
                  @click="copyDedupUserId(e.user_id)"
                >
                  <span>{{ e.user_id }}</span>
                  <Copy class="h-3 w-3 opacity-50" />
                </button>
              </td>
              <td>
                <span
                  class="badge"
                  :class="
                    e.status === 'sent'
                      ? 'badge-green'
                      : e.status === 'blacklist'
                        ? 'badge-red'
                        : 'badge-amber'
                  "
                >
                  {{ e.status === 'sent' ? '已发送' : e.status === 'blacklist' ? '黑名单' : e.status }}
                </span>
              </td>
              <td class="mono text-xs text-[var(--muted)]">
                {{ e.sender_id > 0 ? e.sender_id : e.status === 'blacklist' ? '手动/系统拉黑' : '—' }}
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ e.updated }}</td>
              <td class="text-right">
                <button
                  v-if="!isAccountScoped"
                  class="btn btn-ghost btn-xs"
                  :disabled="removingUserId === e.user_id"
                  @click="removeDedupItem(e)"
                >
                  移除
                </button>
                <span v-else class="text-[11px] text-[var(--muted)]">只读</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>
