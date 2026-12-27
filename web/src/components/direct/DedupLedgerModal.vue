<script setup lang="ts">
/**
 * 私信去重账本与黑名单管理弹窗。
 *
 * 支持按用户 ID / 状态检索防重记录、导出 CSV、手动粘贴或从 TXT/CSV 文件批量载入黑名单（支持 @用户名自动解析），以及逐条移除记录。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { Ban, Copy, Download, ExternalLink, Search, Trash2, Upload, X } from 'lucide-vue-next'
import { api, downloadAuthenticatedFile, extractTelegramUsername, type DedupEntry } from '../../api/client'
import { askConfirm, refreshDashboard, store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'open-in-crm', query: string): void
}>()
const isMutating = computed(
  () =>
    blacklistBusy.value ||
    batchRemoving.value ||
    removingUserId.value !== null ||
    blacklistingUserId.value !== null,
)
useEscapeKey(
  () => props.open && !isMutating.value,
  () => emit('close'),
)

const dedupSearch = ref('')
const dedupStatusFilter = ref<'all' | 'sent' | 'blacklist'>('all')
const dedupEntries = ref<DedupEntry[]>([])
const dedupLoading = ref(false)
const blacklistInput = ref('')
const blacklistBusy = ref(false)

/** 黑名单粘贴框实时格式与去重预检（区分纯数字 User ID、@用户名/链接与重复条目） */
const blacklistInputPreview = computed(() => {
  const raw = blacklistInput.value.trim()
  if (!raw) return { directIds: 0, usernames: 0, duplicates: 0, invalid: 0, totalUnique: 0 }
  const seen = new Set<string>()
  let directIds = 0
  let usernames = 0
  let duplicates = 0
  let invalid = 0
  for (const part of raw.split(/[\r\n,\t;；\s]+/)) {
    const tok = part.trim()
    if (!tok) continue
    if (/^\d{5,15}$/.test(tok)) {
      const k = `id:${tok}`
      if (seen.has(k)) duplicates += 1
      else {
        seen.add(k)
        directIds += 1
      }
      continue
    }
    const u = extractTelegramUsername(tok)
    if (u) {
      const k = `u:${u.toLowerCase()}`
      if (seen.has(k)) duplicates += 1
      else {
        seen.add(k)
        usernames += 1
      }
    } else {
      invalid += 1
    }
  }
  return {
    directIds,
    usernames,
    duplicates,
    invalid,
    totalUnique: directIds + usernames,
  }
})

function cleanBlacklistInput() {
  const seen = new Set<string>()
  const kept: string[] = []
  for (const part of blacklistInput.value.split(/[\r\n,\t;；\s]+/)) {
    const tok = part.trim()
    if (!tok) continue
    if (/^\d{5,15}$/.test(tok)) {
      const k = `id:${tok}`
      if (!seen.has(k)) {
        seen.add(k)
        kept.push(tok)
      }
      continue
    }
    const u = extractTelegramUsername(tok)
    if (u) {
      const k = `u:${u.toLowerCase()}`
      if (!seen.has(k)) {
        seen.add(k)
        kept.push(`@${u}`)
      }
    }
  }
  blacklistInput.value = kept.join(' ')
  toast(`已清洗去重并保留 ${kept.length} 条有效黑名单目标`, 'success')
}
const removingUserId = ref<number | null>(null)
const blacklistingUserId = ref<number | null>(null)
const selectedUserIds = ref<number[]>([])
const batchRemoving = ref(false)
const exportingCsv = ref(false)
let dedupLoadSeq = 0
let isUnmounted = false
let activeBlacklistReader: FileReader | null = null

onBeforeUnmount(() => {
  isUnmounted = true
  dedupLoadSeq += 1
  if (activeBlacklistReader) {
    try {
      activeBlacklistReader.abort()
    } catch {
      // ignore
    }
    activeBlacklistReader = null
  }
})

const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)

const visibleDedupEntries = computed(() => {
  if (dedupStatusFilter.value === 'all') return dedupEntries.value
  return dedupEntries.value.filter((e) => e.status === dedupStatusFilter.value)
})

const selectedIdSet = computed(() => new Set(selectedUserIds.value))
const visibleSelectedEntries = computed(() =>
  visibleDedupEntries.value.filter((e) => selectedIdSet.value.has(e.user_id)),
)
const visibleSelectedSentEntries = computed(() =>
  visibleSelectedEntries.value.filter((e) => e.status !== 'blacklist'),
)
const allVisibleSelected = computed(
  () =>
    visibleDedupEntries.value.length > 0 &&
    visibleDedupEntries.value.every((e) => selectedIdSet.value.has(e.user_id)),
)

function toggleSelectRow(uid: number) {
  if (selectedIdSet.value.has(uid)) {
    selectedUserIds.value = selectedUserIds.value.filter((id) => id !== uid)
  } else {
    selectedUserIds.value = [...selectedUserIds.value, uid]
  }
}

function toggleSelectAllVisible() {
  const visIds = visibleDedupEntries.value.map((e) => e.user_id)
  if (visIds.length === 0) return
  if (allVisibleSelected.value) {
    const visSet = new Set(visIds)
    selectedUserIds.value = selectedUserIds.value.filter((id) => !visSet.has(id))
  } else {
    selectedUserIds.value = Array.from(new Set([...selectedUserIds.value, ...visIds]))
  }
}

const hasActiveDedupFilter = computed(
  () => Boolean(dedupSearch.value.trim()) || dedupStatusFilter.value !== 'all',
)

async function loadDedupList() {
  if (isAccountScoped.value) {
    dedupEntries.value = []
    dedupLoading.value = false
    return
  }
  const seq = ++dedupLoadSeq
  dedupLoading.value = true
  try {
    const res = await api.dedupList(dedupSearch.value.trim(), 200, dedupStatusFilter.value)
    if (isUnmounted || !props.open || seq !== dedupLoadSeq) return
    dedupEntries.value = res.entries
    const liveIds = new Set(res.entries.map((e) => e.user_id))
    selectedUserIds.value = selectedUserIds.value.filter((id) => liveIds.has(id))
  } catch (e: any) {
    if (!isUnmounted && props.open && seq === dedupLoadSeq) {
      toast(e?.message || '读取去重账本失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === dedupLoadSeq) dedupLoading.value = false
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
    if (val) {
      dedupSearch.value = ''
      dedupStatusFilter.value = 'all'
      selectedUserIds.value = []
      void loadDedupList()
    } else {
      dedupLoadSeq += 1
      dedupLoading.value = false
      if (activeBlacklistReader) {
        try {
          activeBlacklistReader.abort()
        } catch {
          // ignore
        }
        activeBlacklistReader = null
      }
    }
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
  if (activeBlacklistReader) {
    try {
      activeBlacklistReader.abort()
    } catch {
      // ignore
    }
  }
  const reader = new FileReader()
  activeBlacklistReader = reader
  reader.onload = () => {
    if (activeBlacklistReader === reader) activeBlacklistReader = null
    if (isUnmounted || !props.open) return
    const content = typeof reader.result === 'string' ? reader.result : ''
    blacklistInput.value = blacklistInput.value.trim()
      ? `${blacklistInput.value.trim()}\n${content}`
      : content
    toast(`已载入黑名单文件 ${f.name}，点击「加入黑名单」确认导入`, 'info')
  }
  reader.onerror = () => {
    if (activeBlacklistReader === reader) activeBlacklistReader = null
    if (!isUnmounted && props.open) {
      toast('读取黑名单文件失败，请确认文件编码为 UTF-8', 'error')
    }
  }
  reader.onabort = () => {
    if (activeBlacklistReader === reader) activeBlacklistReader = null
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
    if (isUnmounted) return
    blacklistInput.value = ''
    await Promise.all([
      isAccountScoped.value ? Promise.resolve() : loadDedupList(),
      refreshDashboard(),
    ])
    if (isUnmounted) return
    const resolvedNote =
      res.resolved_usernames && res.resolved_usernames > 0
        ? `（含自动解析 @用户名 ${res.resolved_usernames} 个）`
        : ''
    const failedNote =
      res.failed_usernames && res.failed_usernames.length > 0
        ? `；未能解析：${res.failed_usernames.slice(0, 5).join(', ')}`
        : ''
    const crmNote =
      res.crm_ignored && res.crm_ignored > 0
        ? `（同步标记 CRM 已忽略 ${res.crm_ignored} 条）`
        : ''
    toast(
      `已加入 ${res.added} 条黑名单用户${resolvedNote}${crmNote}${failedNote}`,
      res.failed_usernames && res.failed_usernames.length > 0 ? 'info' : 'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '加入黑名单失败', 'error')
  } finally {
    if (!isUnmounted) blacklistBusy.value = false
  }
}

async function convertSentToBlacklist(entry: DedupEntry) {
  if (isAccountScoped.value || isMutating.value || entry.status === 'blacklist') return
  blacklistingUserId.value = entry.user_id
  try {
    const label = entry.username ? `@${entry.username} (${entry.user_id})` : String(entry.user_id)
    const ok = await askConfirm({
      title: '转为全局黑名单',
      message: `确定将已触达用户 ${label} 转为全局私信黑名单？后续私信与追单将永久跳过，且若存在于 CRM 线索池会同步标记为「已忽略」。`,
      confirmText: '确认拉黑',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.dedupAddBlacklist(String(entry.user_id))
    if (isUnmounted) return
    await Promise.all([loadDedupList(), refreshDashboard()])
    if (!isUnmounted) {
      toast(
        `已将 ${label} 转为全局黑名单${res.crm_ignored ? '（CRM 线索已同步忽略）' : ''}`,
        'success',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '转为黑名单失败', 'error')
  } finally {
    if (!isUnmounted) blacklistingUserId.value = null
  }
}

async function batchBlacklistSelectedDedup() {
  if (isAccountScoped.value || isMutating.value) return
  const targets = [...visibleSelectedSentEntries.value]
  if (targets.length === 0) return
  blacklistBusy.value = true
  try {
    const ok = await askConfirm({
      title: `批量将 ${targets.length} 条记录转为黑名单`,
      message: `确定将已勾选的 ${targets.length} 个用户转为全局私信黑名单？后续私信、沉默追单与 CRM 拉新均会永久跳过他们。`,
      confirmText: `确认批量拉黑 (${targets.length})`,
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.dedupAddBlacklist(targets.map((e) => e.user_id).join(' '))
    if (isUnmounted) return
    selectedUserIds.value = []
    await Promise.all([loadDedupList(), refreshDashboard()])
    if (!isUnmounted) {
      toast(
        `已批量将 ${res.added} 条记录转为全局黑名单${res.crm_ignored ? `（同步忽略 CRM 线索 ${res.crm_ignored} 条）` : ''}`,
        'success',
      )
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量转黑名单失败', 'error')
  } finally {
    if (!isUnmounted) blacklistBusy.value = false
  }
}

async function removeDedupItem(entry: DedupEntry) {
  if (isAccountScoped.value || removingUserId.value !== null || batchRemoving.value) return
  removingUserId.value = entry.user_id
  try {
    if (entry.status === 'blacklist') {
      const ok = await askConfirm({
        title: '移出全局黑名单',
        message: `确定将用户 ${entry.user_id} 移出全局黑名单？移出后后续私信任务可能重新触达该用户。`,
        confirmText: '确认移出',
        danger: true,
      })
      if (!ok) return
    }
    await api.dedupRemove(entry.user_id)
    if (isUnmounted) return
    dedupEntries.value = dedupEntries.value.filter((e) => e.user_id !== entry.user_id)
    selectedUserIds.value = selectedUserIds.value.filter((id) => id !== entry.user_id)
    await refreshDashboard()
    if (!isUnmounted) toast(`已移除记录 ${entry.user_id}`, 'info')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除去重记录失败', 'error')
  } finally {
    if (!isUnmounted) removingUserId.value = null
  }
}

async function batchRemoveSelectedDedup() {
  if (isAccountScoped.value || batchRemoving.value || removingUserId.value !== null) return
  const targets = [...visibleSelectedEntries.value]
  if (targets.length === 0) return
  const blacklistCount = targets.filter((e) => e.status === 'blacklist').length
  batchRemoving.value = true
  try {
    const ok = await askConfirm({
      title: `批量移出 ${targets.length} 条防重/黑名单记录`,
      message:
        blacklistCount > 0
          ? `当前勾选包含 ${blacklistCount} 条全局黑名单记录。移出后后续私信任务可能重新触达这些用户，确认批量移出？`
          : `确定将已勾选的 ${targets.length} 条去重记录从账本中移除？移出后这些用户可被后续私信任务重新触达。`,
      confirmText: `确认移出 (${targets.length})`,
      danger: true,
    })
    if (!ok) return
    const ids = targets.map((e) => e.user_id)
    const res = await api.dedupBatchRemove(ids)
    if (isUnmounted) return
    const removedSet = new Set(ids)
    dedupEntries.value = dedupEntries.value.filter((e) => !removedSet.has(e.user_id))
    selectedUserIds.value = selectedUserIds.value.filter((id) => !removedSet.has(id))
    await refreshDashboard()
    if (!isUnmounted) {
      toast(`已批量移出 ${res.removed} 条防重/黑名单记录`, res.removed > 0 ? 'success' : 'info')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量移出失败', 'error')
  } finally {
    if (!isUnmounted) batchRemoving.value = false
  }
}

async function exportDedupCsv() {
  if (exportingCsv.value) return
  const qs = new URLSearchParams()
  const q = dedupSearch.value.trim()
  if (q) qs.set('q', q)
  if (dedupStatusFilter.value !== 'all') qs.set('status', dedupStatusFilter.value)
  const suffix = qs.toString() ? `?${qs.toString()}` : ''
  exportingCsv.value = true
  try {
    const meta = await downloadAuthenticatedFile(
      `/api/direct/dedup/export${suffix}`,
      'dedup-recipients.csv',
    )
    const count = meta.exportedCount ?? meta.totalCount
    if (meta.truncated) {
      toast(
        `已导出前 ${count ?? 50000} 条防重记录（数据超出单次 50,000 条导出上限，请按状态或关键词缩小范围分批导出）`,
        'info',
      )
    } else {
      toast(count !== null ? `已导出 ${count} 条防重记录 CSV` : '已开始下载防重记录 CSV', 'success')
    }
  } catch (e: any) {
    toast(e?.message || '导出防重 CSV 失败', 'error')
  } finally {
    exportingCsv.value = false
  }
}
</script>

<template>
  <div
    v-if="open"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!isMutating && emit('close')"
  >
    <div class="modal-panel flex max-h-[88dvh] w-full max-w-3xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-4">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
            {{ isAccountScoped ? '私信黑名单批量添加' : '私信去重账本与黑名单管理' }}
          </h3>
          <p v-if="!isAccountScoped" class="tabular-nums mt-0.5 text-xs text-[var(--muted)]">
            总记录 {{ store.dedup.total }} 条（已发送 {{ store.dedup.sent }} / 黑名单或待确认 {{ store.dedup.pending }}）
          </p>
          <p v-else class="mt-0.5 text-xs text-[var(--muted)]">
            标签隔离模式下可批量追加私信黑名单；跨分组的全局触达明细与导出仅对全局运营员/管理员开放。
          </p>
        </div>
        <div class="flex items-center gap-2">
          <button v-if="!isAccountScoped" class="btn btn-primary btn-xs" :disabled="exportingCsv" @click="exportDedupCsv">
            <Download class="h-3 w-3" />
            {{ exportingCsv ? '导出中…' : hasActiveDedupFilter ? '导出筛选 CSV' : '导出 CSV' }}
          </button>
          <button class="btn btn-xs" :disabled="isMutating" @click="emit('close')">关闭</button>
        </div>
      </div>

      <div class="space-y-3 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-3">
        <div v-if="!isAccountScoped" class="flex flex-wrap items-center gap-2">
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
              placeholder="按用户 ID、@用户名、客户昵称或发送者 ID 搜索…"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); loadDedupList() } }"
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
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); addBlacklist() } }"
          />
          <label
            class="btn btn-xs"
            :class="blacklistBusy ? 'pointer-events-none opacity-50' : 'cursor-pointer'"
            title="从本地 TXT 或 CSV 文件载入黑名单"
          >
            <Upload class="h-3 w-3" />
            载入文件
            <input
              type="file"
              accept=".txt,.csv,text/plain,text/csv"
              class="hidden"
              :disabled="blacklistBusy"
              @change="onLoadBlacklistFile"
            />
          </label>
          <button class="btn btn-xs" :disabled="blacklistBusy" @click="addBlacklist">
            <Ban class="h-3 w-3" />
            {{ blacklistBusy ? '加入中…' : '加入黑名单' }}
          </button>
        </div>
        <div
          v-if="blacklistInput.trim()"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1 text-[11px] tabular-nums"
          :class="
            blacklistInputPreview.usernames > 50 || blacklistInputPreview.invalid > 0
              ? 'border-amber-300/75 bg-amber-50/80 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200'
              : 'border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink-secondary)]'
          "
        >
          <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5">
            <span>有效去重 <strong>{{ blacklistInputPreview.totalUnique }}</strong> 条</span>
            <span v-if="blacklistInputPreview.directIds > 0">· 纯 ID {{ blacklistInputPreview.directIds }}</span>
            <span v-if="blacklistInputPreview.usernames > 0">· @用户名 {{ blacklistInputPreview.usernames }}</span>
            <span v-if="blacklistInputPreview.duplicates > 0" class="text-[var(--muted)]">
              · 重复 {{ blacklistInputPreview.duplicates }}
            </span>
            <span v-if="blacklistInputPreview.invalid > 0" class="text-amber-700 dark:text-amber-300">
              · 无法识别 {{ blacklistInputPreview.invalid }}
            </span>
            <span v-if="blacklistInputPreview.usernames > 50" class="font-medium text-rose-600 dark:text-rose-400">
              · 超出单次 50 个 @用户名在线解析上限，建议分批加入
            </span>
          </div>
          <button
            v-if="blacklistInputPreview.duplicates > 0 || blacklistInputPreview.invalid > 0"
            type="button"
            class="btn btn-xs !py-0.5 !text-[10.5px]"
            @click="cleanBlacklistInput"
          >
            一键清洗去重
          </button>
        </div>
        <div
          v-if="!isAccountScoped && visibleSelectedEntries.length > 0"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface)] px-3 py-2 text-xs"
        >
          <span class="font-medium text-[var(--ink)]">
            已勾选 <strong class="tabular-nums">{{ visibleSelectedEntries.length }}</strong> 条记录
          </span>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="visibleSelectedSentEntries.length > 0"
              type="button"
              class="btn btn-xs"
              :disabled="isMutating"
              @click="batchBlacklistSelectedDedup"
            >
              <Ban class="h-3 w-3 text-rose-600 dark:text-rose-400" />
              批量转黑名单 ({{ visibleSelectedSentEntries.length }})
            </button>
            <button
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="isMutating"
              @click="batchRemoveSelectedDedup"
            >
              <Trash2 class="h-3 w-3" />
              {{ batchRemoving ? '移出中…' : `批量移出 (${visibleSelectedEntries.length})` }}
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="batchRemoving"
              @click="selectedUserIds = []"
            >
              取消勾选
            </button>
          </div>
        </div>
      </div>

      <div v-if="isAccountScoped" class="px-6 py-6 text-xs leading-relaxed text-[var(--muted)]">
        当前子账号处于账号标签分组隔离模式（限 {{ store.allowedTags.map((t) => `#${t}`).join('、') }}）。为保护其他业务组客户隐私，全局防重明细浏览、导出及移出操作已自动隔离；您在上方加入的黑名单将立即在后续全部私信与监控任务中生效。
      </div>
      <div v-else class="table-wrap flex-1 overflow-y-auto px-2 py-2">
        <div v-if="dedupLoading" class="py-10 text-center text-xs text-[var(--muted)]">加载去重记录中…</div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th v-if="!isAccountScoped" class="w-9">
                <input
                  type="checkbox"
                  :checked="allVisibleSelected"
                  :disabled="visibleDedupEntries.length === 0"
                  title="全选/取消全选当前列表"
                  @change="toggleSelectAllVisible"
                />
              </th>
              <th>目标客户 / User ID</th>
              <th>状态</th>
              <th>发送账号 ID</th>
              <th>更新时间</th>
              <th class="w-36 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="visibleDedupEntries.length === 0">
              <td :colspan="isAccountScoped ? 5 : 6" class="py-10 text-center text-xs text-[var(--muted)]">暂无匹配记录</td>
            </tr>
            <tr v-for="e in visibleDedupEntries" :key="e.user_id">
              <td v-if="!isAccountScoped">
                <input
                  type="checkbox"
                  :checked="selectedIdSet.has(e.user_id)"
                  @change="toggleSelectRow(e.user_id)"
                />
              </td>
              <td class="text-xs">
                <div class="flex flex-wrap items-center gap-1.5">
                  <button
                    type="button"
                    class="mono inline-flex cursor-pointer items-center gap-1 font-semibold text-[var(--ink)] hover:text-[var(--accent)]"
                    title="点击复制用户 ID"
                    @click="copyDedupUserId(e.user_id)"
                  >
                    <span>{{ e.user_id }}</span>
                    <Copy class="h-3 w-3 opacity-50" />
                  </button>
                  <span v-if="e.username" class="mono text-[11px] text-[var(--accent)]">@{{ e.username }}</span>
                  <span v-if="e.name" class="truncate text-[11px] text-[var(--ink-secondary)]">{{ e.name }}</span>
                  <span v-if="e.crm_tag" class="badge badge-blue !py-0 !text-[10px]">#{{ e.crm_tag }}</span>
                  <button
                    v-if="store.role !== 'support' && (e.crm_status || e.crm_tag || e.username)"
                    type="button"
                    class="inline-flex cursor-pointer items-center gap-0.5 rounded bg-[var(--surface-alt)] px-1.5 py-0 text-[10px] font-medium text-[var(--accent)] hover:opacity-85"
                    title="跳转至线索 CRM 查看该客户完整档案"
                    @click="emit('open-in-crm', e.username ? `@${e.username}` : String(e.user_id))"
                  >
                    <span>CRM</span>
                    <ExternalLink class="h-2.5 w-2.5" />
                  </button>
                </div>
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
              <td class="whitespace-nowrap text-right">
                <div v-if="!isAccountScoped" class="inline-flex items-center justify-end gap-1">
                  <button
                    v-if="e.status !== 'blacklist'"
                    type="button"
                    class="btn btn-ghost btn-xs text-rose-600 hover:text-rose-700 dark:text-rose-400"
                    :disabled="isMutating"
                    title="将该用户一键转为全局私信黑名单并同步忽略 CRM 线索"
                    @click="convertSentToBlacklist(e)"
                  >
                    拉黑
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs"
                    :disabled="isMutating"
                    @click="removeDedupItem(e)"
                  >
                    移除
                  </button>
                </div>
                <span v-else class="text-[11px] text-[var(--muted)]">只读</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>
