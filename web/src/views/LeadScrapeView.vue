<script setup lang="ts">
/**
 * 群成员 / 活跃发言者线索采集视图。
 *
 * 支持从任意已加入群组采集可见成员或近期活跃发言者，按「仅保留有 @用户名 / 排除机器人 / 排除管理员 / 排除防重库」过滤，
 * 并支持本地搜索预览、导出 CSV/TXT 以及一键带入「指定名单私发」视图。
 */
import { computed, ref } from 'vue'
import {
  Crosshair,
  Download,
  FileSpreadsheet,
  FolderOpen,
  Search,
  Send,
} from 'lucide-vue-next'
import {
  api,
  type BroadcastTarget,
  type ScrapedLead,
  type ScrapeStats,
} from '../api/client'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import { store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const pickerOpen = ref(false)
const pickedGroup = ref<BroadcastTarget | null>(null)
const source = ref<'members' | 'active_senders'>('active_senders')
const limit = ref(200)
const requireUsername = ref(true)
const excludeBots = ref(true)
const excludeAdmins = ref(true)
const excludeDedup = ref(true)

const scraping = ref(false)
const resultGroupTitle = ref('')
const leads = ref<ScrapedLead[]>([])
const stats = ref<ScrapeStats | null>(null)
const search = ref('')

const filteredLeads = computed(() => {
  const q = search.value.trim().toLowerCase()
  if (!q) return leads.value
  return leads.value.filter(
    (l) =>
      l.username.toLowerCase().includes(q) ||
      l.name.toLowerCase().includes(q) ||
      String(l.user_id).includes(q) ||
      l.phone.includes(q),
  )
})

function onPickGroup(list: BroadcastTarget[]) {
  pickedGroup.value = list[0] || null
}

async function runScrape() {
  if (!pickedGroup.value) return toast('请先选择读取账号与目标群组', 'error')
  scraping.value = true
  try {
    const res = await api.scrapeLeads({
      account_id: pickedGroup.value.account_id,
      group_id: pickedGroup.value.group_id,
      source: source.value,
      limit: Number(limit.value) || 200,
      require_username: requireUsername.value,
      exclude_bots: excludeBots.value,
      exclude_admins: excludeAdmins.value,
      exclude_dedup: excludeDedup.value,
    })
    resultGroupTitle.value = res.group_title
    leads.value = res.leads
    stats.value = res.stats
    toast(`采集完成：从「${res.group_title}」筛选保留 ${res.leads.length} 条高质量线索`, 'success')
  } catch (e: any) {
    toast(e.message || '线索采集失败', 'error')
  } finally {
    scraping.value = false
  }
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
    ['user_id', 'username', 'name', 'phone', 'is_admin', 'source'].join(','),
    ...filteredLeads.value.map((l) =>
      [
        l.user_id,
        esc(l.username || ''),
        esc(l.name),
        esc(l.phone),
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
</script>

<template>
  <div class="space-y-2">
    <!-- 采集参数面板 -->
    <div class="card space-y-4 p-5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">群成员与活跃发言者线索采集</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          支持读取可见群成员（尊重群隐藏成员设置）或从近期消息提取活跃发言者，过滤机器人/管理员/防重老用户后导出或一键定向私发。
        </p>
      </div>

      <div class="grid grid-cols-1 gap-3 md:grid-cols-12">
        <div class="md:col-span-5">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">读取账号与目标群组</label>
          <button class="btn w-full justify-between" @click="pickerOpen = true">
            <span class="flex min-w-0 items-center gap-1.5 truncate">
              <FolderOpen class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
              <span class="truncate" :class="pickedGroup ? 'text-[var(--ink)]' : 'text-[var(--muted)]'">
                {{
                  pickedGroup
                    ? `${pickedGroup.account_label} · ${pickedGroup.group_title}`
                    : '点击选择账号与目标群组…'
                }}
              </span>
            </span>
            <span class="shrink-0 text-xs font-medium text-[var(--accent)]">选择</span>
          </button>
        </div>

        <div class="md:col-span-4">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">采集模式</label>
          <div class="segmented w-full">
            <button
              type="button"
              class="segmented-btn flex-1"
              :class="{ 'segmented-btn-active': source === 'active_senders' }"
              @click="source = 'active_senders'"
            >
              近期活跃发言者
            </button>
            <button
              type="button"
              class="segmented-btn flex-1"
              :class="{ 'segmented-btn-active': source === 'members' }"
              @click="source = 'members'"
            >
              可见群成员列表
            </button>
          </div>
        </div>

        <div class="md:col-span-3">
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">目标上限（10–1000）</label>
          <input v-model.number="limit" type="number" min="10" max="1000" class="input tabular-nums" />
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-3 rounded-[6px] bg-[var(--surface-alt)] px-4 py-3 text-xs">
        <div class="flex flex-wrap items-center gap-4 text-[var(--ink-secondary)]">
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="requireUsername" type="checkbox" />
            <span>仅保留有 @用户名（推荐，方便跨号私发）</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="excludeBots" type="checkbox" />
            <span>排除机器人</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="excludeAdmins" type="checkbox" />
            <span>排除群管理员</span>
          </label>
          <label class="flex cursor-pointer items-center gap-1.5">
            <input v-model="excludeDedup" type="checkbox" />
            <span>排除去重库已发用户</span>
          </label>
        </div>

        <button class="btn btn-primary shrink-0" :disabled="scraping || !pickedGroup" @click="runScrape">
          <Crosshair class="h-3.5 w-3.5" :class="{ 'animate-spin': scraping }" />
          {{ scraping ? '正在采集中…' : '开始采集线索' }}
        </button>
      </div>
    </div>

    <!-- 采集结果表格 -->
    <div class="card overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2.5 border-b border-[var(--line-subtle)] px-5 py-3.5">
        <div class="flex flex-wrap items-center gap-2">
          <h3 class="text-[14px] font-semibold text-[var(--ink)]">
            采集结果
            <span v-if="resultGroupTitle" class="font-normal text-[var(--muted)]"> · {{ resultGroupTitle }}</span>
          </h3>
          <template v-if="stats">
            <span class="badge badge-blue tabular-nums">保留 {{ stats.kept }}</span>
            <span class="badge badge-gray tabular-nums">扫描 {{ stats.scanned }}</span>
            <span v-if="stats.filtered_dedup > 0" class="badge badge-amber tabular-nums">
              已防重过滤 {{ stats.filtered_dedup }}
            </span>
            <span v-if="stats.filtered_no_username > 0" class="badge badge-gray tabular-nums">
              无用户名 {{ stats.filtered_no_username }}
            </span>
          </template>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <div class="relative">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input v-model="search" class="input !w-48 !py-1 !pl-8 !text-xs" placeholder="过滤姓名 / @用户名…" />
          </div>
          <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="exportTxt">
            <Download class="h-3 w-3" />
            导出 TXT
          </button>
          <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="exportCsv">
            <FileSpreadsheet class="h-3 w-3" />
            导出 CSV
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
              <th>来源</th>
              <th>身份</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="filteredLeads.length === 0">
              <td colspan="5" class="py-12 text-center text-xs text-[var(--muted)]">
                {{ leads.length === 0 ? '选择群组后点击「开始采集线索」' : '没有匹配当前搜索词的线索' }}
              </td>
            </tr>
            <tr v-for="l in filteredLeads" :key="l.user_id">
              <td class="mono text-xs text-[var(--muted)]">{{ l.user_id }}</td>
              <td class="mono text-xs font-semibold text-[var(--accent)]">
                {{ l.username ? `@${l.username}` : '—' }}
              </td>
              <td class="text-xs font-medium text-[var(--ink)]">{{ l.name || '—' }}</td>
              <td>
                <span class="badge badge-gray">
                  {{ l.source === 'active_sender' ? '活跃发言' : '群成员' }}
                </span>
              </td>
              <td>
                <span v-if="l.is_admin" class="badge badge-amber">管理员</span>
                <span v-else class="text-xs text-[var(--muted)]">普通成员</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <TargetPickerModal
      :open="pickerOpen"
      title="选择用于线索采集的读取账号与群组"
      :single="true"
      :groups-only="true"
      :initial-targets="pickedGroup ? [pickedGroup] : []"
      @close="pickerOpen = false"
      @confirm="onPickGroup"
    />
  </div>
</template>
