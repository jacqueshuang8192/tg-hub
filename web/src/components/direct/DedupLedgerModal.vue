<script setup lang="ts">
/**
 * 私信去重账本与黑名单管理弹窗。
 *
 * 支持按用户 ID / 状态检索防重记录、导出 CSV、手动粘贴或从 TXT/CSV 文件批量载入黑名单（支持 @用户名自动解析），以及逐条移除记录。
 */
import { ref, watch } from 'vue'
import { Ban, Download, Search, Upload } from 'lucide-vue-next'
import { api, type DedupEntry } from '../../api/client'
import { refreshDashboard, store, toast } from '../../stores/app'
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
const dedupEntries = ref<DedupEntry[]>([])
const dedupLoading = ref(false)
const blacklistInput = ref('')
const blacklistBusy = ref(false)

async function loadDedupList() {
  dedupLoading.value = true
  try {
    const res = await api.dedupList(dedupSearch.value, 200)
    dedupEntries.value = res.entries
  } catch (e: any) {
    toast(e.message || '读取去重账本失败', 'error')
  } finally {
    dedupLoading.value = false
  }
}

watch(
  () => props.open,
  (val) => {
    if (val) void loadDedupList()
  },
)

function onLoadBlacklistFile(e: Event) {
  const f = (e.target as HTMLInputElement).files?.[0]
  if (!f) return
  const reader = new FileReader()
  reader.onload = () => {
    const content = typeof reader.result === 'string' ? reader.result : ''
    blacklistInput.value = blacklistInput.value.trim()
      ? `${blacklistInput.value.trim()}\n${content}`
      : content
    toast(`已载入黑名单文件 ${f.name}，点击「加入黑名单」确认导入`, 'info')
  }
  reader.readAsText(f)
  ;(e.target as HTMLInputElement).value = ''
}

async function addBlacklist() {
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

async function removeDedupItem(uid: number) {
  try {
    await api.dedupRemove(uid)
    dedupEntries.value = dedupEntries.value.filter((e) => e.user_id !== uid)
    await refreshDashboard()
    toast(`已移除记录 ${uid}`, 'info')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

function exportDedupCsv() {
  window.open('/api/direct/dedup/export', '_blank', 'noopener,noreferrer')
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
            导出 CSV
          </button>
          <button class="btn btn-xs" @click="emit('close')">关闭</button>
        </div>
      </div>

      <div class="space-y-3 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3">
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative flex-1 min-w-[200px]">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="dedupSearch"
              class="input !bg-[var(--surface)] !pl-8 !text-xs"
              placeholder="按用户 ID 或状态（sent / blacklist）搜索…"
              @keyup.enter="loadDedupList"
            />
          </div>
          <button class="btn btn-xs" @click="loadDedupList">查询</button>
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
            <tr v-if="dedupEntries.length === 0">
              <td colspan="5" class="py-10 text-center text-xs text-[var(--muted)]">暂无匹配记录</td>
            </tr>
            <tr v-for="e in dedupEntries" :key="e.user_id">
              <td class="mono text-xs font-semibold text-[var(--ink)]">{{ e.user_id }}</td>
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
              <td class="mono text-xs text-[var(--muted)]">{{ e.sender_id || '—' }}</td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ e.updated }}</td>
              <td class="text-right">
                <button class="btn btn-ghost btn-xs" @click="removeDedupItem(e.user_id)">移除</button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>
