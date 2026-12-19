<script setup lang="ts">
/**
 * 群成员 / 活跃发言者线索采集与本地持久化线索池视图。
 *
 * 支持同读取号一次勾选多个群组合并采集并跨群去重，按活跃度（在线/近期/一周内/一月内）、
 * Telegram Premium 会员、有 @用户名、排除机器人/管理员/防重库等条件精准筛选；
 * 支持一键直存本地持久化线索池（打标签沉淀、跨群检索、导出 CSV/TXT、一键带入指定名单私发）。
 */
import { computed, onMounted, ref } from 'vue'
import {
  Crosshair,
  Database,
  Download,
  FileSpreadsheet,
  FolderOpen,
  RefreshCw,
  Search,
  Send,
  Sparkles,
  Trash2,
} from 'lucide-vue-next'
import {
  api,
  type BroadcastTarget,
  type LeadPoolEntry,
  type ScrapedLead,
  type ScrapeStats,
} from '../api/client'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import { askConfirm, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const activeTab = ref<'scrape' | 'pool'>('scrape')

// ---- 实时多群采集状态 ----
const pickerOpen = ref(false)
const pickedGroups = ref<BroadcastTarget[]>([])
const source = ref<'members' | 'active_senders'>('active_senders')
const limit = ref(200)
const requireUsername = ref(true)
const excludeBots = ref(true)
const excludeAdmins = ref(true)
const excludeDedup = ref(true)
const activityFilter = ref<'all' | 'online_or_recently' | 'within_week' | 'within_month'>('all')
const premiumOnly = ref(false)
const saveToPool = ref(true)
const poolTag = ref('')

const scraping = ref(false)
const savingPool = ref(false)
const resultGroupTitle = ref('')
const resultGroupErrors = ref<string[]>([])
const leads = ref<ScrapedLead[]>([])
const stats = ref<ScrapeStats | null>(null)
const search = ref('')

// ---- 本地持久化线索池状态 ----
const poolLoading = ref(false)
const poolEntries = ref<LeadPoolEntry[]>([])
const poolTotal = ref(0)
const poolTagFilter = ref('')
const poolSearch = ref('')

const filteredLeads = computed(() => {
  const q = search.value.trim().toLowerCase()
  if (!q) return leads.value
  return leads.value.filter(
    (l) =>
      l.username.toLowerCase().includes(q) ||
      l.name.toLowerCase().includes(q) ||
      String(l.user_id).includes(q) ||
      l.phone.includes(q) ||
      (l.source_group || '').toLowerCase().includes(q),
  )
})

onMounted(() => {
  loadLeadPool(true)
})

function onPickGroups(list: BroadcastTarget[]) {
  if (list.length === 0) {
    pickedGroups.value = []
    return
  }
  const primaryAcc = list[0].account_id
  const sameAcc = list.filter((g) => g.account_id === primaryAcc)
  if (sameAcc.length < list.length) {
    toast('多群合并采集需使用同一读取账号，已自动保留首账号下的所选群组', 'info')
  }
  pickedGroups.value = sameAcc.slice(0, 20)
}

async function runScrape() {
  if (pickedGroups.value.length === 0) return toast('请先选择读取账号与至少一个目标群组', 'error')
  scraping.value = true
  resultGroupErrors.value = []
  try {
    const res = await api.scrapeLeads({
      account_id: pickedGroups.value[0].account_id,
      group_ids: pickedGroups.value.map((g) => g.group_id),
      source: source.value,
      limit: Number(limit.value) || 200,
      require_username: requireUsername.value,
      exclude_bots: excludeBots.value,
      exclude_admins: excludeAdmins.value,
      exclude_dedup: excludeDedup.value,
      activity_filter: activityFilter.value,
      premium_only: premiumOnly.value,
      save_to_pool: saveToPool.value,
      pool_tag: poolTag.value.trim(),
    })
    resultGroupTitle.value = res.group_title
    resultGroupErrors.value = res.group_errors || []
    leads.value = res.leads
    stats.value = res.stats
    const poolMsg =
      res.saved_to_pool && res.saved_to_pool > 0 ? `，已入池 ${res.saved_to_pool} 条` : ''
    toast(`采集完成：从「${res.group_title}」保留 ${res.leads.length} 条高质量线索${poolMsg}`, 'success')
    if (res.saved_to_pool && res.saved_to_pool > 0) {
      loadLeadPool(true)
    }
  } catch (e: any) {
    toast(e.message || '线索采集失败', 'error')
  } finally {
    scraping.value = false
  }
}

async function manualSaveToPool() {
  if (filteredLeads.value.length === 0) return toast('当前没有可存入的线索', 'info')
  savingPool.value = true
  try {
    const res = await api.saveLeadPool(filteredLeads.value, poolTag.value.trim())
    poolTotal.value = res.total
    toast(`已保存 ${res.saved} 条线索到本地线索池（池中总计 ${res.total} 条）`, 'success')
    if (activeTab.value === 'pool') {
      await loadLeadPool(false)
    }
  } catch (e: any) {
    toast(e.message || '保存线索池失败', 'error')
  } finally {
    savingPool.value = false
  }
}

async function loadLeadPool(silent = false) {
  poolLoading.value = true
  try {
    const res = await api.listLeadPool({
      tag: poolTagFilter.value.trim() || undefined,
      q: poolSearch.value.trim() || undefined,
      limit: 500,
    })
    poolEntries.value = res.entries
    poolTotal.value = res.total
  } catch (e: any) {
    if (!silent) toast(e.message || '读取本地线索池失败', 'error')
  } finally {
    poolLoading.value = false
  }
}

function switchTab(tab: 'scrape' | 'pool') {
  activeTab.value = tab
  if (tab === 'pool') {
    loadLeadPool(false)
  }
}

async function removePoolLead(uid: number) {
  try {
    const res = await api.deleteLeadPool([uid])
    poolEntries.value = poolEntries.value.filter((x) => x.user_id !== uid)
    poolTotal.value = res.total
    toast(`已从线索池移除 ${uid}`, 'info')
  } catch (e: any) {
    toast(e.message || '移除失败', 'error')
  }
}

async function clearPool() {
  const ok = await askConfirm({
    title: '清空本地持久化线索池',
    message: `当前本地线索池共保存 ${poolTotal.value} 条线索记录。清空后不可恢复，是否继续？`,
    confirmText: '确认清空线索池',
    danger: true,
  })
  if (!ok) return
  try {
    const res = await api.clearLeadPool()
    poolEntries.value = []
    poolTotal.value = 0
    toast(`已清空 ${res.cleared} 条线索记录`, 'success')
  } catch (e: any) {
    toast(e.message || '清空失败', 'error')
  }
}

function exportPoolCsv() {
  const url = api.buildLeadPoolExportUrl({
    tag: poolTagFilter.value.trim() || undefined,
    q: poolSearch.value.trim() || undefined,
  })
  window.open(url, '_blank', 'noopener,noreferrer')
}

function sendPoolToDirectList() {
  if (poolEntries.value.length === 0) return toast('当前筛选条件下没有可带入的线索', 'info')
  const lines = poolEntries.value.map((l) => (l.username ? `@${l.username}` : String(l.user_id)))
  store.directListDraftTargets = lines.join('\n')
  toast(`已从线索池带入 ${lines.length} 条目标到「指定名单私发」`, 'success')
  emit('navigate', 'direct_list')
}

function downloadBlob(content: string, filename: string, mime: string) {
  const blob = new Blob([content], { type: mime })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

function exportCsv() {
  if (filteredLeads.value.length === 0) return toast('没有可导出的线索', 'info')
  // 中和外部不可信字段开头的公式触发字符（= + - @ \t \r），防止 Excel / WPS CSV 公式注入（DDE）
  const esc = (v: string) => {
    const raw = String(v ?? '')
    const safe = /^[=+\-@\t\r]/.test(raw) ? `'${raw}` : raw
    return `"${safe.replace(/"/g, '""')}"`
  }
  const rows = [
    ['user_id', 'username', 'name', 'phone', 'source_group', 'activity', 'premium', 'is_admin', 'source'].join(','),
    ...filteredLeads.value.map((l) =>
      [
        l.user_id,
        esc(l.username || ''),
        esc(l.name),
        esc(l.phone),
        esc(l.source_group || ''),
        esc(l.last_seen_label || ''),
        l.is_premium ? 'yes' : 'no',
        l.is_admin ? 'yes' : 'no',
        l.source,
      ].join(','),
    ),
  ]
  downloadBlob('\uFEFF' + rows.join('\n'), `tg-leads-${Date.now()}.csv`, 'text/csv;charset=utf-8')
}

function exportTxt() {
  if (filteredLeads.value.length === 0) return toast('没有可导出的线索', 'info')
  const lines = filteredLeads.value.map((l) => (l.username ? `@${l.username}` : String(l.user_id)))
  downloadBlob(lines.join('\n'), `tg-leads-${Date.now()}.txt`, 'text/plain;charset=utf-8')
}

function sendToDirectList() {
  if (filteredLeads.value.length === 0) return toast('当前没有可带入的线索', 'info')
  const lines = filteredLeads.value.map((l) => (l.username ? `@${l.username}` : String(l.user_id)))
  store.directListDraftTargets = lines.join('\n')
  toast(`已带入 ${lines.length} 条目标到「指定名单私发」`, 'success')
  emit('navigate', 'direct_list')
}

function activityBadgeClass(label?: string): string {
  if (label === '在线' || label === '近期活跃') return 'badge-green'
  if (label === '一周内') return 'badge-blue'
  if (label === '一月内') return 'badge-amber'
  return 'badge-gray'
}
</script>

<template>
  <div class="space-y-2">
    <!-- 顶部分段切换：实时采集 vs 本地线索池 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-5 py-3.5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">多群线索采集与本地持久化线索池</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          支持一次多群合并采集跨群去重，按活跃度与 Premium 会员精准过滤，沉淀到本地线索池随时按标签检索与定向私发。
        </p>
      </div>
      <div class="segmented">
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'scrape' }"
          @click="switchTab('scrape')"
        >
          <Crosshair class="mr-1 inline h-3.5 w-3.5" />
          实时多群采集
        </button>
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'pool' }"
          @click="switchTab('pool')"
        >
          <Database class="mr-1 inline h-3.5 w-3.5" />
          本地线索池
          <span class="badge badge-blue ml-1.5 tabular-nums">{{ poolTotal }}</span>
        </button>
      </div>
    </div>

    <!-- Tab 1: 实时采集 -->
    <template v-if="activeTab === 'scrape'">
      <div class="card space-y-4 p-5">
        <div class="grid grid-cols-1 gap-3 md:grid-cols-12">
          <div class="md:col-span-5">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
              读取账号与目标群组（支持多选同号群组合并去重）
            </label>
            <button class="btn w-full justify-between" @click="pickerOpen = true">
              <span class="flex min-w-0 items-center gap-1.5 truncate">
                <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
                <span class="truncate" :class="pickedGroups.length ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                  {{
                    pickedGroups.length === 0
                      ? '点击选择账号与群组（最多 20 群）…'
                      : pickedGroups.length === 1
                        ? `${pickedGroups[0].account_label} · ${pickedGroups[0].group_title}`
                        : `${pickedGroups[0].account_label} · 已选 ${pickedGroups.length} 个群组`
                  }}
                </span>
              </span>
              <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
            </button>
          </div>

          <div class="md:col-span-3">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">采集模式</label>
            <div class="segmented w-full">
              <button
                type="button"
                class="segmented-btn flex-1"
                :class="{ 'segmented-btn-active': source === 'active_senders' }"
                @click="source = 'active_senders'"
              >
                活跃发言者
              </button>
              <button
                type="button"
                class="segmented-btn flex-1"
                :class="{ 'segmented-btn-active': source === 'members' }"
                @click="source = 'members'"
              >
                可见群成员
              </button>
            </div>
          </div>

          <div class="md:col-span-2">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">活跃度筛选</label>
            <select v-model="activityFilter" class="select">
              <option value="all">全部活跃度</option>
              <option value="online_or_recently">仅在线 / 近期活跃</option>
              <option value="within_week">一周内活跃</option>
              <option value="within_month">一月内活跃</option>
            </select>
          </div>

          <div class="md:col-span-2">
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">单群上限（10–1000）</label>
            <input v-model.number="limit" type="number" min="10" max="1000" class="input tabular-nums" />
          </div>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-3 rounded-[6px] bg-[var(--surface-alt)] px-4 py-3 text-xs">
          <div class="flex flex-wrap items-center gap-x-4 gap-y-2 text-[var(--ink-secondary)]">
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="requireUsername" type="checkbox" />
              <span>仅保留有 @用户名</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="premiumOnly" type="checkbox" />
              <span>仅限 Premium 会员</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="excludeBots" type="checkbox" />
              <span>排除机器人</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="excludeAdmins" type="checkbox" />
              <span>排除管理员</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="excludeDedup" type="checkbox" />
              <span>排除去重库已发</span>
            </label>
            <label class="flex cursor-pointer items-center gap-1.5">
              <input v-model="saveToPool" type="checkbox" />
              <span>自动入本地线索池</span>
            </label>
            <input
              v-model="poolTag"
              class="input !w-32 !bg-[var(--surface)] !py-1 !text-xs"
              placeholder="分组标签（选填）"
              title="入池时附加的分组标签，如：币圈高活 / 欧美电商"
            />
          </div>

          <button class="btn btn-primary shrink-0" :disabled="scraping || pickedGroups.length === 0" @click="runScrape">
            <Crosshair class="h-3.5 w-3.5" :class="{ 'animate-spin': scraping }" />
            {{ scraping ? '正在采集中…' : '开始采集线索' }}
          </button>
        </div>

        <div
          v-if="resultGroupErrors.length > 0"
          class="rounded-[6px] border border-amber-300/60 bg-amber-50/70 px-3.5 py-2 text-xs text-amber-800 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200"
        >
          部分群组采集失败：{{ resultGroupErrors.join('；') }}
        </div>
      </div>

      <!-- 采集结果表格 -->
      <div class="card overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2.5 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-[14px] font-semibold text-[var(--ink)]">
              本次采集结果
              <span v-if="resultGroupTitle" class="font-normal text-[var(--muted)]"> · {{ resultGroupTitle }}</span>
            </h3>
            <template v-if="stats">
              <span class="badge badge-blue tabular-nums">保留 {{ stats.kept }}</span>
              <span class="badge badge-gray tabular-nums">扫描 {{ stats.scanned }}</span>
              <span v-if="stats.filtered_dedup > 0" class="badge badge-amber tabular-nums">
                防重过滤 {{ stats.filtered_dedup }}
              </span>
              <span v-if="(stats.filtered_inactive || 0) > 0" class="badge badge-gray tabular-nums">
                低活过滤 {{ stats.filtered_inactive }}
              </span>
              <span v-if="(stats.filtered_non_premium || 0) > 0" class="badge badge-gray tabular-nums">
                非会员过滤 {{ stats.filtered_non_premium }}
              </span>
              <span v-if="stats.filtered_no_username > 0" class="badge badge-gray tabular-nums">
                无用户名 {{ stats.filtered_no_username }}
              </span>
            </template>
          </div>

          <div class="flex flex-wrap items-center gap-2">
            <div class="relative">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input v-model="search" class="input !w-44 !py-1 !pl-8 !text-xs" placeholder="过滤姓名 / @用户名…" />
            </div>
            <button
              class="btn btn-xs"
              :disabled="filteredLeads.length === 0 || savingPool"
              @click="manualSaveToPool"
            >
              <Database class="h-3 w-3" />
              {{ savingPool ? '入池中…' : '存入线索池' }}
            </button>
            <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="exportTxt">
              <Download class="h-3 w-3" />
              TXT
            </button>
            <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="exportCsv">
              <FileSpreadsheet class="h-3 w-3" />
              CSV
            </button>
            <button class="btn btn-accent btn-xs" :disabled="filteredLeads.length === 0" @click="sendToDirectList">
              <Send class="h-3 w-3" />
              一键带入名单私发 ({{ filteredLeads.length }})
            </button>
          </div>
        </div>

        <div class="table-wrap max-h-[520px] overflow-y-auto">
          <table class="data-table">
            <thead>
              <tr>
                <th>用户 ID</th>
                <th>@用户名</th>
                <th>昵称</th>
                <th>来源群组</th>
                <th>活跃度</th>
                <th>属性</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="filteredLeads.length === 0">
                <td colspan="6" class="py-12 text-center text-xs text-[var(--muted)]">
                  {{ leads.length === 0 ? '选择群组后点击「开始采集线索」' : '没有匹配当前搜索词的线索' }}
                </td>
              </tr>
              <tr v-for="l in filteredLeads" :key="l.user_id">
                <td class="mono text-xs text-[var(--muted)]">{{ l.user_id }}</td>
                <td class="mono text-xs font-semibold text-[var(--accent)]">
                  {{ l.username ? `@${l.username}` : '—' }}
                </td>
                <td class="text-xs font-medium text-[var(--ink)]">{{ l.name || '—' }}</td>
                <td class="max-w-[180px] truncate text-xs text-[var(--muted)]">{{ l.source_group || '—' }}</td>
                <td>
                  <span class="badge" :class="activityBadgeClass(l.last_seen_label)">
                    {{ l.last_seen_label || '未知' }}
                  </span>
                </td>
                <td>
                  <div class="flex flex-wrap items-center gap-1">
                    <span v-if="l.is_premium" class="badge badge-blue">
                      <Sparkles class="mr-0.5 inline h-2.5 w-2.5" />Premium
                    </span>
                    <span class="badge badge-gray">
                      {{ l.source === 'active_sender' ? '活跃发言' : '群成员' }}
                    </span>
                    <span v-if="l.is_admin" class="badge badge-amber">管理员</span>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>

    <!-- Tab 2: 本地持久化线索池 -->
    <template v-else>
      <div class="card overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2.5 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="flex flex-wrap items-center gap-2">
            <input
              v-model="poolTagFilter"
              class="input !w-36 !py-1 !text-xs"
              placeholder="按标签精确筛选…"
              @keyup.enter="loadLeadPool(false)"
            />
            <div class="relative">
              <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
              <input
                v-model="poolSearch"
                class="input !w-52 !py-1 !pl-8 !text-xs"
                placeholder="搜 @用户名 / 昵称 / 来源群…"
                @keyup.enter="loadLeadPool(false)"
              />
            </div>
            <button class="btn btn-xs" :disabled="poolLoading" @click="loadLeadPool(false)">
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': poolLoading }" />
              查询
            </button>
            <span class="text-xs text-[var(--muted)] tabular-nums">
              展示 {{ poolEntries.length }} / 总计 {{ poolTotal }} 条
            </span>
          </div>

          <div class="flex flex-wrap items-center gap-2">
            <button class="btn btn-xs" :disabled="poolTotal === 0" @click="exportPoolCsv">
              <FileSpreadsheet class="h-3 w-3" />
              导出 CSV
            </button>
            <button class="btn btn-accent btn-xs" :disabled="poolEntries.length === 0" @click="sendPoolToDirectList">
              <Send class="h-3 w-3" />
              一键带入名单私发 ({{ poolEntries.length }})
            </button>
            <button class="btn btn-danger btn-xs" :disabled="poolTotal === 0" @click="clearPool">
              <Trash2 class="h-3 w-3" />
              清空线索池
            </button>
          </div>
        </div>

        <div class="table-wrap max-h-[560px] overflow-y-auto">
          <div v-if="poolLoading" class="py-12 text-center text-xs text-[var(--muted)]">加载本地线索池中…</div>
          <table v-else class="data-table">
            <thead>
              <tr>
                <th>用户 ID</th>
                <th>@用户名</th>
                <th>昵称</th>
                <th>来源群组</th>
                <th>活跃度 / 会员</th>
                <th>标签</th>
                <th>更新时间</th>
                <th class="w-16 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="poolEntries.length === 0">
                <td colspan="8" class="py-12 text-center text-xs text-[var(--muted)]">
                  本地线索池暂无匹配记录，可在「实时多群采集」勾选自动入池或点击「存入线索池」。
                </td>
              </tr>
              <tr v-for="e in poolEntries" :key="e.user_id">
                <td class="mono text-xs text-[var(--muted)]">{{ e.user_id }}</td>
                <td class="mono text-xs font-semibold text-[var(--accent)]">
                  {{ e.username ? `@${e.username}` : '—' }}
                </td>
                <td class="text-xs font-medium text-[var(--ink)]">{{ e.name || '—' }}</td>
                <td class="max-w-[160px] truncate text-xs text-[var(--muted)]">{{ e.source_group || '—' }}</td>
                <td>
                  <div class="flex flex-wrap items-center gap-1">
                    <span class="badge" :class="activityBadgeClass(e.last_seen_label)">
                      {{ e.last_seen_label || '未知' }}
                    </span>
                    <span v-if="e.is_premium" class="badge badge-blue">Premium</span>
                  </div>
                </td>
                <td>
                  <span v-if="e.tag" class="badge badge-amber">{{ e.tag }}</span>
                  <span v-else class="text-xs text-[var(--muted)]">—</span>
                </td>
                <td class="tabular-nums text-xs text-[var(--muted)]">{{ e.updated_at }}</td>
                <td class="text-right">
                  <button class="btn btn-ghost btn-xs" @click="removePoolLead(e.user_id)">移除</button>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>

    <TargetPickerModal
      :open="pickerOpen"
      title="选择用于线索采集的读取账号与群组（支持多选同号群组）"
      :single="false"
      :groups-only="true"
      :initial-targets="pickedGroups"
      @close="pickerOpen = false"
      @confirm="onPickGroups"
    />
  </div>
</template>
