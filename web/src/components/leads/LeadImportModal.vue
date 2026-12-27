<script setup lang="ts">
/**
 * 外部客户名单批量导入 CRM 线索池弹窗（支持 @username 在线解析补全 ID、纯数字 ID 与 TXT/CSV 载入）。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { Upload } from 'lucide-vue-next'
import {
  accountLabel,
  api,
  extractTelegramUsername,
  isAccountUnavailable,
  type LeadCrmStatus,
  type LeadFunnelStats,
} from '../../api/client'
import { store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'imported', payload: { funnel?: LeadFunnelStats; total: number }): void
}>()
useEscapeKey(
  () => props.open && !importingLeads.value,
  () => emit('close'),
)

const importText = ref('')
const importAccountId = ref('')
const importTag = ref('外部导入')
const importNote = ref('')
const importStatus = ref<LeadCrmStatus>('new')
const importingLeads = ref(false)
const importFailedList = ref<string[]>([])
const healthyAccounts = computed(() => store.accounts.filter((a) => !isAccountUnavailable(a.status)))

/** 实时解析粘贴/载入的外部客户名单：识别标准 CSV 模式、纯数字 ID、待 RPC 解析的 @用户名及重复行，提前预警 >50 个 @用户名上限 */
const importPreview = computed(() => {
  const raw = importText.value.trim()
  if (!raw) {
    return {
      isCsv: false,
      csvRows: 0,
      directIds: 0,
      usernames: 0,
      duplicates: 0,
      invalid: 0,
      totalUnique: 0,
    }
  }
  const lines = raw
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)
  const firstLower = (lines[0] || '').replace(/^\uFEFF/, '').toLowerCase()
  const isCsv =
    firstLower.includes(',') &&
    (firstLower.includes('user_id') || firstLower.includes('userid'))
  if (isCsv) {
    return {
      isCsv: true,
      csvRows: Math.max(0, lines.length - 1),
      directIds: 0,
      usernames: 0,
      duplicates: 0,
      invalid: 0,
      totalUnique: Math.max(0, lines.length - 1),
    }
  }
  const seen = new Set<string>()
  let directIds = 0
  let usernames = 0
  let duplicates = 0
  let invalid = 0
  for (const line of lines) {
    for (const part of line.split(/[,\t;；\s]+/)) {
      const tok = part.trim()
      if (!tok) continue
      if (/^\d{5,15}$/.test(tok)) {
        const key = `id:${tok}`
        if (seen.has(key)) duplicates += 1
        else {
          seen.add(key)
          directIds += 1
        }
        continue
      }
      const u = extractTelegramUsername(tok)
      if (u) {
        const key = `u:${u.toLowerCase()}`
        if (seen.has(key)) duplicates += 1
        else {
          seen.add(key)
          usernames += 1
        }
      } else {
        invalid += 1
      }
    }
  }
  return {
    isCsv: false,
    csvRows: 0,
    directIds,
    usernames,
    duplicates,
    invalid,
    totalUnique: directIds + usernames,
  }
})

function cleanAndDedupImportText() {
  if (importPreview.value.isCsv || !importText.value.trim()) return
  const seen = new Set<string>()
  const cleaned: string[] = []
  for (const line of importText.value.split(/\r?\n/)) {
    for (const part of line.split(/[,\t;；\s]+/)) {
      const tok = part.trim()
      if (!tok) continue
      if (/^\d{5,15}$/.test(tok)) {
        const key = `id:${tok}`
        if (!seen.has(key)) {
          seen.add(key)
          cleaned.push(tok)
        }
        continue
      }
      const u = extractTelegramUsername(tok)
      if (u) {
        const key = `u:${u.toLowerCase()}`
        if (!seen.has(key)) {
          seen.add(key)
          cleaned.push(`@${u}`)
        }
      }
    }
  }
  importText.value = cleaned.join('\n')
  toast(`已清洗去重并保留 ${cleaned.length} 条有效目标`, 'success')
}
let isUnmounted = false
const activeReaders = new Set<FileReader>()

onBeforeUnmount(() => {
  isUnmounted = true
  for (const r of activeReaders) {
    try {
      r.abort()
    } catch {
      /* ignore */
    }
  }
  activeReaders.clear()
})

watch(
  () => props.open,
  (val) => {
    if (!val) return
    importFailedList.value = []
    if (healthyAccounts.value.length === 0) {
      importAccountId.value = ''
    } else if (
      !importAccountId.value ||
      !healthyAccounts.value.some((a) => a.id === importAccountId.value)
    ) {
      importAccountId.value = healthyAccounts.value[0].id
    }
  },
)

function onLoadImportFile(e: Event) {
  const input = e.target as HTMLInputElement
  if (importingLeads.value) {
    input.value = ''
    return
  }
  const f = input.files?.[0]
  if (!f) return
  if (f.size > 2 * 1024 * 1024) {
    toast('名单文件请勿超过 2 MB，请分批导入', 'error')
    input.value = ''
    return
  }
  const reader = new FileReader()
  activeReaders.add(reader)
  reader.onload = () => {
    activeReaders.delete(reader)
    if (isUnmounted || importingLeads.value) return
    const content = typeof reader.result === 'string' ? reader.result : ''
    importText.value = importText.value.trim() ? `${importText.value.trim()}\n${content}` : content
    toast(`已载入文件 ${f.name}`, 'info')
  }
  reader.onerror = () => {
    activeReaders.delete(reader)
    if (!isUnmounted) toast('读取名单文件失败，请确认文件编码为 UTF-8', 'error')
  }
  reader.onabort = () => {
    activeReaders.delete(reader)
  }
  reader.readAsText(f)
  input.value = ''
}

async function submitImportLeads() {
  if (importingLeads.value) return
  if (!importText.value.trim()) return toast('请粘贴或上传包含 @用户名 / 用户 ID 的外部名单', 'error')
  const rawTag = importTag.value.trim()
  const cleanTag = rawTag.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  if (rawTag && !cleanTag) {
    return toast('默认来源标签无效（请勿仅包含 # 或控制字符；不打标签请留空）', 'error')
  }
  importingLeads.value = true
  importFailedList.value = []
  try {
    const res = await api.importLeadPool({
      text: importText.value,
      account_id: importAccountId.value || undefined,
      tag: cleanTag,
      note: importNote.value.trim(),
      status: importStatus.value,
    })
    if (isUnmounted) return
    importFailedList.value = res.failed_usernames || []
    toast(
      `外部名单入池完成：成功 ${res.imported} 条（解析 @用户名 ${res.resolved_usernames}，直接 ID ${res.direct_ids}${
        res.failed_usernames.length > 0 ? `，失败 ${res.failed_usernames.length}` : ''
      }）`,
      res.imported > 0 ? 'success' : 'info',
    )
    emit('imported', { funnel: res.funnel, total: res.total })
    if (res.failed_usernames.length === 0) {
      importText.value = ''
      emit('close')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导入外部线索失败', 'error')
  } finally {
    if (!isUnmounted) importingLeads.value = false
  }
}
</script>

<template>
  <div
    v-if="open"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!importingLeads && emit('close')"
  >
    <div class="modal-panel w-full max-w-lg space-y-3.5 p-6">
      <div class="flex items-center justify-between gap-2">
        <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">批量导入外部客户名单至 CRM 线索池</h3>
        <label
          class="btn btn-xs"
          :class="importingLeads ? 'pointer-events-none opacity-50' : 'cursor-pointer'"
        >
          <Upload class="h-3 w-3" />
          载入 TXT / CSV
          <input
            type="file"
            accept=".txt,.csv,text/plain,text/csv"
            class="hidden"
            :disabled="importingLeads"
            @change="onLoadImportFile"
          />
        </label>
      </div>
      <p class="text-xs text-[var(--muted)]">
        支持粘贴多行 <code>@username</code>、<code>https://t.me/xxx</code>、纯数字 <code>user_id</code> 或系统导出的 <code>lead-pool.csv</code>；带 <code>user_id</code> 列的 CSV 将直接免 RPC 无损导入并自动保留逐行用户名/姓名/手机号/标签/阶段/备注/来源群/会员标记（上限 5000 条），纯 @用户名将在线解析补全 ID 并自动跳过机器人/注销号（单次上限 50 个，已有高阶段转化进度绝不倒退）。
      </p>
      <textarea
        v-model="importText"
        rows="5"
        class="textarea mono text-xs"
        placeholder="@alice_trade&#10;https://t.me/bob_vip&#10;123456789"
      ></textarea>
      <div
        v-if="importText.trim()"
        class="flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1.5 text-[11px]"
        :class="
          importPreview.usernames > 50 || importPreview.invalid > 0
            ? 'border-amber-300/75 bg-amber-50/80 text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/10 dark:text-amber-200'
            : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
        "
      >
        <div class="flex flex-wrap items-center gap-x-2.5 gap-y-0.5 tabular-nums">
          <template v-if="importPreview.isCsv">
            <span class="font-medium text-emerald-700 dark:text-emerald-300">
              已识别标准 CSV（免 RPC 极速入池 · 约 {{ importPreview.csvRows }} 行）
            </span>
            <span v-if="importPreview.csvRows > 5000" class="font-medium text-amber-700 dark:text-amber-300">
              · 超过单次 5000 行上限，请分批导入
            </span>
          </template>
          <template v-else>
            <span>有效去重 <strong>{{ importPreview.totalUnique }}</strong> 条</span>
            <span v-if="importPreview.directIds > 0">· 纯 ID {{ importPreview.directIds }}</span>
            <span v-if="importPreview.usernames > 0">· @用户名 {{ importPreview.usernames }}</span>
            <span v-if="importPreview.duplicates > 0" class="text-[var(--muted)]">
              · 重复 {{ importPreview.duplicates }}
            </span>
            <span v-if="importPreview.invalid > 0" class="text-amber-700 dark:text-amber-300">
              · 无法识别 {{ importPreview.invalid }}
            </span>
            <span v-if="importPreview.usernames > 50" class="font-medium text-rose-600 dark:text-rose-400">
              · 超出单次 50 个 @用户名在线解析上限（建议分批）
            </span>
          </template>
        </div>
        <button
          v-if="!importPreview.isCsv && (importPreview.duplicates > 0 || importPreview.invalid > 0)"
          type="button"
          class="btn btn-xs !py-0.5 !text-[10.5px]"
          @click="cleanAndDedupImportText"
        >
          一键清洗去重
        </button>
      </div>
      <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">解析探测账号（仅解析 @用户名时使用）</label>
          <AppSelect
            v-model="importAccountId"
            :options="[
              { value: '', label: '自动选用首个健康号' },
              ...healthyAccounts.map((a) => ({ value: a.id, label: accountLabel(a) })),
            ]"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">默认跟进阶段（CSV 含 status 列时优先原行）</label>
          <AppSelect
            v-model="importStatus"
            :options="[
              { value: 'new', label: '新线索 (new)' },
              { value: 'contacted', label: '已触达 (contacted)' },
              { value: 'replied', label: '已回复 (replied)' },
              { value: 'converted', label: '已转化 (converted)' },
              { value: 'ignored', label: '已忽略 (ignored)' },
            ]"
          />
        </div>
      </div>
      <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">默认来源标签（CSV 含 tag 列时优先原行）</label>
          <input v-model="importTag" class="input text-xs" placeholder="如：投放表单 / 老客户回归" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">默认跟进备注（CSV 含 note 列时优先原行）</label>
          <input v-model="importNote" class="input text-xs" placeholder="例如：12月广告投放线索" />
        </div>
      </div>
      <div
        v-if="importFailedList.length > 0"
        class="max-h-28 overflow-y-auto rounded-[6px] bg-rose-50 px-3 py-2 text-[11.5px] text-rose-700 dark:bg-rose-500/15 dark:text-rose-200"
      >
        <div class="font-semibold">未能解析的条目（{{ importFailedList.length }}）：</div>
        <div v-for="f in importFailedList" :key="f" class="mono">{{ f }}</div>
      </div>
      <div class="flex justify-end gap-2 pt-1">
        <button class="btn" :disabled="importingLeads" @click="emit('close')">关闭</button>
        <button class="btn btn-primary" :disabled="importingLeads" @click="submitImportLeads">
          <Upload class="h-3.5 w-3.5" />
          {{ importingLeads ? '解析导入中…' : '确认解析并入池' }}
        </button>
      </div>
    </div>
  </div>
</template>
