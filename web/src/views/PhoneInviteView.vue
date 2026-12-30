<script setup lang="ts">
/**
 * 筛号与拉群工作台：
 * - Tab 1（批量手机号转 TG UID）：多号轮询 contacts.importContacts 国际手机号筛号、E.164 清洗预检、
 *   实时结果表、CSV / 纯 UID 导出、一键入 CRM 与一键带入批量拉群 / 名单私发；
 * - Tab 2（批量拉人进群·全格式多群升级版）：原生支持 @username / t.me / +国际手机号 / TG UID
 *   （含带 access_hash 交接令牌）、多群自动轮询分流、临时通讯录自动清理与隐私拦截降级私信救单。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  ArrowRight,
  CheckCircle2,
  Copy,
  Database,
  Download,
  FileSpreadsheet,
  Phone,
  Play,
  RefreshCw,
  RotateCcw,
  Search,
  Send,
  ShieldCheck,
  Sparkles,
  Square,
  Upload,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  buildStandbyTagOptions,
  canResumeTask,
  canRetryFailedTask,
  countStandbyReserveAccounts,
  downloadAuthenticatedFile,
  isAccountRestricted,
  isAccountUnavailable,
  isTaskRunning,
  matchesAccountQuery,
  statusBadgeClass,
  type GroupDirectoryEntry,
  type InviteTargetsPrecheckResult,
  type PhoneResolvePrecheckResult,
  type PhoneResolveResultRecord,
  type PhoneResolveResultsResponse,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import EntityAvatar from '../components/EntityAvatar.vue'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import { askConfirm, store, toast } from '../stores/app'

const emit = defineEmits<{
  (e: 'navigate', tab: string): void
}>()

let isUnmounted = false
let resultsReloadTimer: ReturnType<typeof setTimeout> | null = null

const activeTab = ref<'resolve' | 'invite'>(
  store.phoneInviteOpenTab === 'invite' || (!store.phoneInviteOpenTab && store.inviteGroupDraftTargets)
    ? 'invite'
    : 'resolve',
)

// ==================== 共享账号池 / 群资产 ====================

const healthyAccounts = computed(() =>
  store.accounts.filter((a) => a.status === '可用' && !isAccountRestricted(a.status === '可用' ? a.restriction_status : '')),
)

const standbyTagOptions = computed(() =>
  buildStandbyTagOptions(store.accounts, store.role, store.allowedTags, '不启用热备池'),
)

// ==================== Tab 1: 批量手机号转 TG UID ====================

const resolveTaskName = ref('')
const resolveSelectedIds = ref<Set<string>>(new Set())
const resolveAccountSearch = ref('')
const resolvePhonesRaw = ref('')
const resolveDefaultCc = ref('+86')
const resolveBatchSize = ref<number>(15)
const resolveInterval = ref<number>(12)
const resolveIntervalMax = ref<number | ''>(25)
const resolveDailyLimit = ref<number>(100)
const resolveLookupMode = ref<'import_contacts' | 'resolve_phone'>('import_contacts')
const resolveCleanupContacts = ref(true)
const resolveResetSaved = ref(true)
const resolveAutoSaveLeads = ref(false)
const resolveLeadTag = ref('手机号筛号')
const resolveStandbyTag = ref('')
const precheckingPhones = ref(false)
const phonePrecheck = ref<PhoneResolvePrecheckResult | null>(null)
const startingResolve = ref(false)

const countryCodePresets = [
  { label: '不补区号', value: '' },
  { label: '+86 中国', value: '+86' },
  { label: '+852 香港', value: '+852' },
  { label: '+1 美加', value: '+1' },
  { label: '+44 英国', value: '+44' },
  { label: '+65 新加坡', value: '+65' },
  { label: '+81 日本', value: '+81' },
  { label: '+60 马来', value: '+60' },
]

const filteredResolveAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, resolveAccountSearch.value)),
)

const resolveStandbyReserveCount = computed(() =>
  countStandbyReserveAccounts(store.accounts, resolveStandbyTag.value, resolveSelectedIds.value),
)

function toggleResolveAccount(id: string) {
  const next = new Set(resolveSelectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  resolveSelectedIds.value = next
}

function selectHealthyResolveAccounts() {
  const ids = healthyAccounts.value.map((a) => a.id)
  if (ids.length === 0) {
    const avail = store.accounts.filter((a) => !isAccountUnavailable(a.status)).map((a) => a.id)
    resolveSelectedIds.value = new Set(avail)
    return
  }
  resolveSelectedIds.value = new Set(ids)
}

function parseRawLines(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean)
}

/**
 * 解析标准及国内常见变体 vCard (.vcf) 通讯录文件，自动提取去重后的 E.164 国际手机号：
 * - 兼容 RFC 6350 折行、多 TEL 行与完整国际号；
 * - 兼容导出工具常见的 `TEL;CELL:+86` 仅存区号、真实手机号存放在 `FN:` / `N:` 的格式；
 * - 兼容无 `TEL` 行但 `FN:` 为 10–15 位纯数字国际号（如英国 `447...`）的名片。
 */
function extractPhonesFromVcf(raw: string, defaultCc: string): string[] {
  const unfolded = raw.replace(/\r?\n[ \t]/g, '')
  const cards = unfolded.split(/BEGIN:VCARD/i).slice(1)
  const fallbackCcDigits = (defaultCc || '').replace(/\D/g, '')
  const seen = new Set<string>()
  const out: string[] = []

  const pushClean = (candidate: string) => {
    const clean = candidate.trim()
    if (!/^\+[1-9]\d{6,14}$/.test(clean)) return
    if (!seen.has(clean)) {
      seen.add(clean)
      out.push(clean)
    }
  }

  for (const card of cards) {
    const lines = card
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean)
    const fn = (lines.find((l) => /^FN[:;]/i.test(l)) || '').replace(/^FN[^:]*:/i, '').trim()
    const n = (lines.find((l) => /^N[:;]/i.test(l)) || '')
      .replace(/^N[^:]*:/i, '')
      .split(';')
      .join('')
      .trim()
    const tels = lines
      .filter((l) => /^TEL[:;]/i.test(l))
      .map((l) => l.replace(/^TEL[^:]*:/i, '').trim())

    if (tels.length === 0) {
      if (/^\+?\d{10,15}$/.test(fn)) {
        const d = fn.replace(/\D/g, '')
        pushClean(`+${d}`)
      }
      continue
    }

    for (const t of tels) {
      const td = t.replace(/\D/g, '')
      if (td.length >= 7) {
        if (t.startsWith('+')) {
          pushClean(`+${td}`)
        } else if (td.startsWith('00') && td.length >= 9) {
          pushClean(`+${td.slice(2)}`)
        } else if (fallbackCcDigits) {
          const local =
            td.startsWith(fallbackCcDigits) && td.length >= fallbackCcDigits.length + 7
              ? td
              : `${fallbackCcDigits}${td.replace(/^0+/, '')}`
          pushClean(`+${local}`)
        } else {
          pushClean(`+${td}`)
        }
      } else if (/^\+?\d{1,4}$/.test(t)) {
        const cc = t.startsWith('+') ? t : `+${t}`
        const local = (fn || n).replace(/\D/g, '').replace(/^0+/, '')
        if (local.length >= 6) pushClean(`${cc}${local}`)
      }
    }
  }
  return out
}

function isVcfFile(file: File, content: string): boolean {
  return /\.vcf$/i.test(file.name) || /BEGIN:VCARD/i.test(content.slice(0, 512))
}

function onLoadPhoneFile(ev: Event) {
  const input = ev.target as HTMLInputElement
  const file = input.files?.[0]
  if (!file) return
  if (file.size > 10 * 1024 * 1024) {
    toast('文件大小不能超过 10MB', 'error')
    input.value = ''
    return
  }
  const reader = new FileReader()
  reader.onload = () => {
    const content = typeof reader.result === 'string' ? reader.result : ''
    if (content.trim()) {
      if (isVcfFile(file, content)) {
        const extracted = extractPhonesFromVcf(content, resolveDefaultCc.value || '+86')
        if (extracted.length === 0) {
          toast('未在该 VCF 通讯录文件中解析到有效手机号', 'error')
        } else {
          const joined = extracted.join('\n')
          resolvePhonesRaw.value = resolvePhonesRaw.value.trim()
            ? `${resolvePhonesRaw.value.trim()}\n${joined}`
            : joined
          phonePrecheck.value = null
          toast(`已从 VCF 通讯录自动提取 ${extracted.length} 个去重国际手机号`, 'success')
        }
      } else {
        resolvePhonesRaw.value = resolvePhonesRaw.value.trim()
          ? `${resolvePhonesRaw.value.trim()}\n${content.trim()}`
          : content.trim()
        phonePrecheck.value = null
        toast(`已载入 ${parseRawLines(content).length} 行手机号`, 'success')
      }
    }
    input.value = ''
  }
  reader.readAsText(file, 'utf-8')
}

async function runPhonePrecheck() {
  const lines = parseRawLines(resolvePhonesRaw.value)
  if (lines.length === 0) {
    toast('请先粘贴或导入待检测的手机号列表', 'info')
    return
  }
  precheckingPhones.value = true
  try {
    phonePrecheck.value = await api.precheckPhoneResolve({
      phones: lines,
      default_country_code: resolveDefaultCc.value.trim(),
    })
  } catch (e: any) {
    toast(e?.message || '手机号预检失败', 'error')
  } finally {
    if (!isUnmounted) precheckingPhones.value = false
  }
}

function applyCleanedPhones() {
  if (!phonePrecheck.value) return
  resolvePhonesRaw.value = phonePrecheck.value.clean_phones.join('\n')
  toast(`已替换为 ${phonePrecheck.value.clean_phones.length} 个规范 E.164 手机号`, 'success')
}

function applyFreshPhones() {
  if (!phonePrecheck.value) return
  const fresh = phonePrecheck.value.fresh_phones || phonePrecheck.value.clean_phones
  resolvePhonesRaw.value = fresh.join('\n')
  toast(`已剔除历史已筛、已入 CRM 及黑名单号码，仅保留 ${fresh.length} 个全新待筛号`, 'success')
}

async function startPhoneResolve() {
  const ids = Array.from(resolveSelectedIds.value)
  if (ids.length === 0) return toast('请至少选择一个健康的查号账号', 'error')
  const lines = parseRawLines(resolvePhonesRaw.value)
  if (lines.length === 0) return toast('请粘贴或导入至少一个国际手机号', 'error')

  const baseIv = Math.max(2, Math.min(3600, Math.floor(Number(resolveInterval.value) || 12)))
  const maxIv =
    resolveIntervalMax.value === '' || resolveIntervalMax.value === null
      ? null
      : Math.max(baseIv, Math.min(3600, Math.floor(Number(resolveIntervalMax.value) || baseIv)))
  const isDirectResolve = resolveLookupMode.value === 'resolve_phone'
  const batchSz = isDirectResolve
    ? 1
    : Math.max(1, Math.min(50, Math.floor(Number(resolveBatchSize.value) || 15)))
  const dailyLim = Math.max(0, Math.min(5000, Math.floor(Number(resolveDailyLimit.value) || 0)))

  const ok = await askConfirm({
    title: isDirectResolve ? '确认启动单号直查 TG UID 任务' : '确认启动批量手机号转 TG UID 任务',
    message: `查号轮询池：${ids.length} 个账号 · 模式：${isDirectResolve ? 'contacts.resolvePhone（逐条直查，零通讯录写入）' : 'contacts.importContacts（批量同步通讯录）'}\n待解析行数：${lines.length} 行（后端自动 E.164 去重）\n单批查号数：${batchSz} 条 · 间隔 ${baseIv}${maxIv ? `–${maxIv}` : ''} 秒\n单号上限：${dailyLim > 0 ? `${dailyLim} 条` : '不限'}${isDirectResolve ? '' : ` · 通讯录清痕：${resolveCleanupContacts.value ? (resolveResetSaved.value ? '删联系人 + 云端 resetSaved' : '仅删本批联系人') : '保留联系人'}`}`,
    confirmText: '开始筛号',
  })
  if (!ok || isUnmounted) return

  startingResolve.value = true
  try {
    const task = await api.startPhoneResolveTask({
      name: resolveTaskName.value.trim() || undefined,
      account_ids: ids,
      phones: lines,
      default_country_code: resolveDefaultCc.value.trim(),
      batch_size: batchSz,
      interval: baseIv,
      interval_max: maxIv,
      daily_limit_per_account: dailyLim,
      lookup_mode: resolveLookupMode.value,
      cleanup_contacts: resolveCleanupContacts.value,
      reset_saved_contacts: resolveResetSaved.value,
      auto_save_leads: resolveAutoSaveLeads.value,
      lead_tag: resolveLeadTag.value.trim() || '手机号筛号',
      standby_tag: resolveStandbyTag.value,
    })
    if (isUnmounted) return
    resolveTaskName.value = ''
    selectedResolveTaskId.value = task.id
    toast(`已启动筛号任务「${task.name}」`, 'success')
    await loadResolveResults(task.id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动手机号筛号任务失败', 'error')
  } finally {
    if (!isUnmounted) startingResolve.value = false
  }
}

// ---------- Tab 1 右侧：筛号任务与结构化结果表 ----------

const resolveTasks = computed(() =>
  store.tasks
    .filter((t) => t.kind === 'phone_resolve')
    .slice()
    .sort((a, b) => (b.created_at || '').localeCompare(a.created_at || '')),
)

const selectedResolveTaskId = ref('')
const selectedResolveTask = computed(
  () => resolveTasks.value.find((t) => t.id === selectedResolveTaskId.value) || null,
)
const resolveResultsResp = ref<PhoneResolveResultsResponse | null>(null)
const loadingResults = ref(false)
const resultsFilter = ref<
  'all' | 'matched' | 'with_username' | 'uid_only' | 'popular' | 'not_found' | 'failed'
>('all')
const resultsSearch = ref('')
const savingLeads = ref(false)
const saveLeadsTag = ref('手机号筛号')
const taskActionBusy = ref(false)

const resolveTaskSelectOptions = computed(() => {
  if (resolveTasks.value.length === 0) {
    return [{ value: '__ALL__', label: '📚 全部历史筛号库（跨任务去重）' }]
  }
  return [
    { value: '__ALL__', label: '📚 全部历史筛号库（跨任务去重搜索）' },
    ...resolveTasks.value.slice(0, 30).map((t) => ({
      value: t.id,
      label: `${t.name} · ${t.status} (${t.succeeded}/${t.total})`,
    })),
  ]
})

async function loadResolveResults(taskId?: string) {
  const tid = taskId || selectedResolveTaskId.value
  if (!tid) {
    resolveResultsResp.value = null
    return
  }
  loadingResults.value = true
  try {
    const res =
      tid === '__ALL__'
        ? await api.searchPhoneResolveDirectory()
        : await api.getPhoneResolveResults(tid)
    if (!isUnmounted && selectedResolveTaskId.value === tid) {
      resolveResultsResp.value = res
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '加载筛号明细失败', 'error')
  } finally {
    if (!isUnmounted) loadingResults.value = false
  }
}

const filteredResolveRows = computed<PhoneResolveResultRecord[]>(() => {
  const rows = resolveResultsResp.value?.results || []
  const q = resultsSearch.value.trim().toLowerCase()
  return rows.filter((r) => {
    if (resultsFilter.value === 'matched' && r.status !== 'matched') return false
    if (resultsFilter.value === 'with_username' && !(r.status === 'matched' && r.username.trim())) {
      return false
    }
    if (resultsFilter.value === 'uid_only' && !(r.status === 'matched' && !r.username.trim())) {
      return false
    }
    if (
      resultsFilter.value === 'popular' &&
      !(r.status === 'not_found' && (r.popular_importers || 0) > 0)
    ) {
      return false
    }
    if (resultsFilter.value === 'not_found' && r.status !== 'not_found') return false
    if (resultsFilter.value === 'failed' && r.status !== 'failed') return false
    if (!q) return true
    return (
      r.phone.toLowerCase().includes(q) ||
      String(r.user_id || '').includes(q) ||
      r.username.toLowerCase().includes(q) ||
      r.name.toLowerCase().includes(q) ||
      r.resolved_by_account_label.toLowerCase().includes(q)
    )
  })
})

const matchedRowsInResults = computed(() =>
  (resolveResultsResp.value?.results || []).filter((r) => r.status === 'matched' && r.user_id),
)

const failedRowsInResults = computed(() =>
  (resolveResultsResp.value?.results || []).filter((r) => r.status === 'failed'),
)

const popularNotFoundRowsInResults = computed(() =>
  (resolveResultsResp.value?.results || []).filter(
    (r) => r.status === 'not_found' && (r.popular_importers || 0) > 0,
  ),
)

function requeueFailedPhones() {
  const phones = Array.from(new Set(failedRowsInResults.value.map((r) => r.phone).filter(Boolean)))
  if (phones.length === 0) return toast('当前任务没有需要重筛的失败号码', 'info')
  resolvePhonesRaw.value = phones.join('\n')
  phonePrecheck.value = null
  toast(`已将 ${phones.length} 个失败号码回填至筛号输入框，可切换健康账号后重新发起`, 'success')
}

function requeuePopularWithDirectResolve() {
  const phones = Array.from(
    new Set(popularNotFoundRowsInResults.value.map((r) => r.phone).filter(Boolean)),
  )
  if (phones.length === 0) return toast('当前任务暂无圈内活跃未命中号码', 'info')
  resolvePhonesRaw.value = phones.join('\n')
  resolveLookupMode.value = 'resolve_phone'
  phonePrecheck.value = null
  toast(
    `已将 ${phones.length} 个圈内活跃号码回填并切换为 contacts.resolvePhone 单号直查模式进行复检`,
    'success',
  )
}

async function copyTextSafe(text: string, okMsg: string) {
  if (!text.trim()) return toast('没有可复制的内容', 'info')
  try {
    await navigator.clipboard.writeText(text)
    toast(okMsg, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

function copyAllMatchedUids() {
  const uids = filteredResolveRows.value
    .filter((r) => r.status === 'matched' && r.user_id)
    .map((r) => String(r.user_id))
  if (uids.length === 0) return toast('当前筛选视图中没有已匹配的 TG UID', 'info')
  copyTextSafe(uids.join('\n'), `已复制 ${uids.length} 条 TG UID 到剪贴板`)
}

async function downloadResolveExport(format: 'csv' | 'uids') {
  if (!selectedResolveTaskId.value) return
  const today = new Date().toISOString().slice(0, 10)
  const isAll = selectedResolveTaskId.value === '__ALL__'
  const url = api.exportPhoneResolveUrl(
    selectedResolveTaskId.value,
    format,
    resultsFilter.value,
    resultsSearch.value.trim(),
  )
  const filename =
    format === 'uids'
      ? isAll
        ? `asp-tg-uids-directory-${today}.txt`
        : `asp-tg-uids-${today}.txt`
      : isAll
        ? `asp-phone-directory-${today}.csv`
        : `asp-phone-resolve-${today}.csv`
  try {
    await downloadAuthenticatedFile(url, filename)
    toast(
      `已导出${isAll ? '全部历史去重档案的' : ''} ${format === 'uids' ? '纯 TG UID 列表 (.txt)' : '筛号完整结果 (.csv)'}`,
      'success',
    )
  } catch (e: any) {
    toast(e?.message || '导出筛号结果失败', 'error')
  }
}

async function saveResultsToCrm() {
  if (!selectedResolveTaskId.value) return
  const matched = matchedRowsInResults.value
  if (matched.length === 0) return toast('当前任务暂无已注册匹配结果可入池', 'info')
  savingLeads.value = true
  try {
    const res = await api.savePhoneResolveToLeads(selectedResolveTaskId.value, {
      tag: saveLeadsTag.value.trim() || '手机号筛号',
    })
    toast(`已将 ${res.saved} 条匹配用户写入 CRM 线索池（#${res.tag}）`, 'success')
  } catch (e: any) {
    toast(e?.message || '写入 CRM 失败', 'error')
  } finally {
    if (!isUnmounted) savingLeads.value = false
  }
}

/** 一键将当前筛号结果（优先使用 @username，否则携带 uid:...:ah:...:acc:... 精准交接令牌）带入「批量拉人进群」工作台 */
function handoffMatchedToInvite() {
  const sourceRows = filteredResolveRows.value.filter((r) => r.status === 'matched' && r.user_id)
  const rows = sourceRows.length > 0 ? sourceRows : matchedRowsInResults.value
  if (rows.length === 0) return toast('当前没有已匹配的 TG 用户可带入拉群', 'info')

  const tokens: string[] = []
  const resolverAccountIds = new Set<string>()
  let uidTokenCount = 0
  for (const r of rows) {
    if (r.resolved_by_account_id) resolverAccountIds.add(r.resolved_by_account_id)
    if (r.username && r.username.trim()) {
      tokens.push(`@${r.username.trim().replace(/^@+/, '')}`)
    } else if (r.user_id) {
      uidTokenCount += 1
      let tok = `uid:${r.user_id}`
      if (r.access_hash) tok += `:ah:${r.access_hash}`
      if (r.resolved_by_account_id) tok += `:acc:${r.resolved_by_account_id}`
      tokens.push(tok)
    }
  }

  inviteTargetsRaw.value = tokens.join('\n')
  invitePrecheck.value = null
  const validIds = new Set(store.accounts.map((a) => a.id))
  const matchedIds = Array.from(resolverAccountIds).filter((id) => validIds.has(id))
  if (matchedIds.length > 0) {
    inviteSelectedIds.value = new Set(matchedIds)
  }
  activeTab.value = 'invite'
  toast(
    `已带入 ${tokens.length} 位目标至批量拉群（含 ${uidTokenCount} 条纯 UID 令牌，并同步勾选 ${matchedIds.length} 个筛号账号）`,
    'success',
  )
}

function handoffMatchedToDirectList() {
  const sourceRows = filteredResolveRows.value.filter((r) => r.status === 'matched' && r.user_id)
  const rows = sourceRows.length > 0 ? sourceRows : matchedRowsInResults.value
  if (rows.length === 0) return toast('当前没有已匹配的 TG 用户可带入名单私发', 'info')
  const lines = rows.map((r) => {
    if (r.username.trim()) return `@${r.username.trim().replace(/^@+/, '')}`
    if (r.user_id && r.access_hash) return `uid:${r.user_id}:ah:${r.access_hash}`
    if (r.phone.trim()) return r.phone.trim()
    return String(r.user_id)
  })
  const resolverIds = Array.from(
    new Set(rows.map((r) => r.resolved_by_account_id).filter(Boolean)),
  )
  store.directListDraftTargets = lines.join('\n')
  store.directListDraftAccountIds = resolverIds
  store.directListDraftFollowup = false
  emit('navigate', 'direct_list')
  toast(
    `已带入 ${lines.length} 位匹配用户至「名单私发」（无用户名者已保留 access_hash 直发令牌）`,
    'success',
  )
}

async function runTaskControl(action: 'stop' | 'resume' | 'retry', taskId: string) {
  taskActionBusy.value = true
  try {
    if (action === 'stop') {
      await api.stopTask(taskId)
      toast('已发送停止指令', 'info')
    } else if (action === 'resume') {
      await api.resumeTask(taskId)
      toast('任务已从断点恢复执行', 'success')
    } else {
      const t = await api.retryFailedTask(taskId)
      toast(`已发起失败项重跑任务（${t.total} 条）`, 'success')
      if (t.kind === 'phone_resolve') {
        selectedResolveTaskId.value = t.id
        await loadResolveResults(t.id)
      }
    }
  } catch (e: any) {
    toast(e?.message || '操作失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}

// ==================== Tab 2: 批量拉人进群（全格式 + 多群轮询） ====================

const inviteTaskName = ref('')
const inviteSelectedIds = ref<Set<string>>(new Set())
const inviteAccountSearch = ref('')
const inviteGroupLinksRaw = ref('')
const inviteTargetsRaw = ref('')
const inviteInterval = ref<number>(20)
const inviteIntervalMax = ref<number | ''>(45)
const inviteDailyLimit = ref<number>(20)
const inviteStandbyTag = ref('')
const inviteCleanupContacts = ref(true)
const inviteFallbackDmText = ref('')
const startingInvite = ref(false)
const precheckingInvite = ref(false)
const invitePrecheck = ref<InviteTargetsPrecheckResult | null>(null)

// 群组资产库快选
const dirGroups = ref<GroupDirectoryEntry[]>([])
const dirGroupSearch = ref('')
const loadingDirGroups = ref(false)

// 从 CRM 线索池提取
const showCrmPull = ref(false)
const crmPullTag = ref('')
const crmPullStatus = ref('all')
const crmPullRequireUsername = ref(false)
const crmPullLimit = ref(200)
const pullingCrm = ref(false)

const filteredInviteAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, inviteAccountSearch.value)),
)

const inviteStandbyReserveCount = computed(() =>
  countStandbyReserveAccounts(store.accounts, inviteStandbyTag.value, inviteSelectedIds.value),
)

const filteredDirGroups = computed(() => {
  const q = dirGroupSearch.value.trim().toLowerCase()
  return dirGroups.value
    .filter((g) => !g.is_broadcast)
    .filter((g) => {
      if (!q) return true
      return (
        g.title.toLowerCase().includes(q) ||
        g.username.toLowerCase().includes(q) ||
        String(g.group_id).includes(q)
      )
    })
    .slice(0, 40)
})

const parsedInviteGroupLines = computed(() => parseRawLines(inviteGroupLinksRaw.value))

const inviteTasks = computed(() =>
  store.tasks
    .filter((t) => t.kind === 'invite_group')
    .slice()
    .sort((a, b) => (b.created_at || '').localeCompare(a.created_at || '')),
)

function toggleInviteAccount(id: string) {
  const next = new Set(inviteSelectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  inviteSelectedIds.value = next
}

function selectHealthyInviteAccounts() {
  const ids = healthyAccounts.value.map((a) => a.id)
  if (ids.length === 0) {
    inviteSelectedIds.value = new Set(
      store.accounts.filter((a) => !isAccountUnavailable(a.status)).map((a) => a.id),
    )
    return
  }
  inviteSelectedIds.value = new Set(ids)
}

function appendDirGroup(g: GroupDirectoryEntry) {
  const token = g.username?.trim()
    ? `@${g.username.trim().replace(/^@+/, '')}`
    : String(g.group_id)
  const existing = parseRawLines(inviteGroupLinksRaw.value)
  if (!existing.some((x) => x.toLowerCase() === token.toLowerCase())) {
    inviteGroupLinksRaw.value = existing.length > 0 ? `${existing.join('\n')}\n${token}` : token
  }
  // 顺便提示已在该群内的健康号，方便一键选中
  if (inviteSelectedIds.value.size === 0 && g.covered_accounts?.length) {
    const valid = new Set(store.accounts.filter((a) => !isAccountUnavailable(a.status)).map((a) => a.id))
    const members = g.covered_accounts.map((c) => c.account_id).filter((id) => valid.has(id))
    if (members.length > 0) {
      inviteSelectedIds.value = new Set(members)
      toast(`已加入目标群「${g.title}」，并自动勾选群内 ${members.length} 个账号`, 'success')
      return
    }
  }
  toast(`已添加目标群「${g.title}」（${token}）`, 'success')
}

async function loadDirectoryGroups() {
  loadingDirGroups.value = true
  try {
    const res = await api.listGroupDirectory()
    if (!isUnmounted) {
      dirGroups.value = res.entries || []
    }
  } catch {
    // 资产库为空时静默降级
  } finally {
    if (!isUnmounted) loadingDirGroups.value = false
  }
}

function onLoadInviteFile(ev: Event) {
  const input = ev.target as HTMLInputElement
  const file = input.files?.[0]
  if (!file) return
  if (file.size > 10 * 1024 * 1024) {
    toast('文件大小不能超过 10MB', 'error')
    input.value = ''
    return
  }
  const reader = new FileReader()
  reader.onload = () => {
    const content = typeof reader.result === 'string' ? reader.result : ''
    if (content.trim()) {
      if (isVcfFile(file, content)) {
        const extracted = extractPhonesFromVcf(content, resolveDefaultCc.value || '+86')
        if (extracted.length === 0) {
          toast('未在该 VCF 文件中解析到有效手机号', 'error')
        } else {
          const joined = extracted.join('\n')
          inviteTargetsRaw.value = inviteTargetsRaw.value.trim()
            ? `${inviteTargetsRaw.value.trim()}\n${joined}`
            : joined
          invitePrecheck.value = null
          toast(`已从 VCF 通讯录提取 ${extracted.length} 个国际手机号作为拉群目标`, 'success')
        }
      } else {
        inviteTargetsRaw.value = inviteTargetsRaw.value.trim()
          ? `${inviteTargetsRaw.value.trim()}\n${content.trim()}`
          : content.trim()
        invitePrecheck.value = null
        toast(`已载入 ${parseRawLines(content).length} 行拉群目标`, 'success')
      }
    }
    input.value = ''
  }
  reader.readAsText(file, 'utf-8')
}

async function runInvitePrecheck() {
  const lines = parseRawLines(inviteTargetsRaw.value)
  if (lines.length === 0) return toast('请先粘贴或导入待拉入目标名单', 'info')
  precheckingInvite.value = true
  try {
    invitePrecheck.value = await api.precheckInviteTargets({ targets: lines })
  } catch (e: any) {
    toast(e?.message || '拉群名单预检失败', 'error')
  } finally {
    if (!isUnmounted) precheckingInvite.value = false
  }
}

function applyCleanedInviteTargets() {
  if (!invitePrecheck.value) return
  inviteTargetsRaw.value = invitePrecheck.value.clean_targets.join('\n')
  toast(`已清洗保留 ${invitePrecheck.value.clean_targets.length} 条去重目标`, 'success')
}

function applySafeInviteTargets() {
  if (!invitePrecheck.value) return
  const safe = invitePrecheck.value.clean_targets_safe || invitePrecheck.value.clean_targets
  inviteTargetsRaw.value = safe.join('\n')
  toast(`已剔除全局黑名单与 CRM 已忽略目标，保留 ${safe.length} 条安全待拉目标`, 'success')
}

async function pullFromCrmPool() {
  pullingCrm.value = true
  try {
    const res = await api.listLeadPool({
      tag: crmPullTag.value.trim() || undefined,
      status: crmPullStatus.value === 'all' ? undefined : crmPullStatus.value,
      require_username: crmPullRequireUsername.value || undefined,
      limit: Math.max(10, Math.min(2000, Math.floor(Number(crmPullLimit.value) || 200))),
    })
    const entries = res.entries || []
    if (entries.length === 0) {
      toast('当前筛选条件下没有匹配的 CRM 线索', 'info')
      return
    }
    const pulled: string[] = []
    for (const l of entries) {
      if (l.username?.trim()) {
        pulled.push(`@${l.username.trim().replace(/^@+/, '')}`)
      } else if (l.phone?.trim()) {
        pulled.push(l.phone.trim().startsWith('+') ? l.phone.trim() : `+${l.phone.trim()}`)
      } else if (l.user_id) {
        pulled.push(String(l.user_id))
      }
    }
    inviteTargetsRaw.value = inviteTargetsRaw.value.trim()
      ? `${inviteTargetsRaw.value.trim()}\n${pulled.join('\n')}`
      : pulled.join('\n')
    invitePrecheck.value = null
    showCrmPull.value = false
    toast(`已从 CRM 线索池提取 ${pulled.length} 位客户（支持 @用户名 / +手机号 / UID）`, 'success')
  } catch (e: any) {
    toast(e?.message || '提取 CRM 线索失败', 'error')
  } finally {
    if (!isUnmounted) pullingCrm.value = false
  }
}

async function startBatchInvite() {
  const ids = Array.from(inviteSelectedIds.value)
  if (ids.length === 0) return toast('请至少选择一个已在目标群内的健康拉人账号', 'error')
  const groups = parsedInviteGroupLines.value
  if (groups.length === 0) return toast('请至少填写一个目标群组的 @用户名、链接或数字群 ID', 'error')
  const targets = parseRawLines(inviteTargetsRaw.value)
  if (targets.length === 0) {
    return toast('请粘贴至少一个待拉入目标（支持 @username / t.me / +国际手机号 / TG UID）', 'error')
  }
  const baseIv = Math.max(2, Math.min(3600, Math.floor(Number(inviteInterval.value) || 20)))
  const maxIv =
    inviteIntervalMax.value === '' || inviteIntervalMax.value === null
      ? null
      : Math.max(baseIv, Math.min(3600, Math.floor(Number(inviteIntervalMax.value) || baseIv)))
  const dailyLim = Math.max(0, Math.min(1000, Math.floor(Number(inviteDailyLimit.value) || 0)))

  const ok = await askConfirm({
    title: '确认启动批量拉人进群任务',
    message: `拉人号池：${ids.length} 个账号\n目标群组：${groups.length > 1 ? `${groups[0]} 等 ${groups.length} 个群（自动轮询分流）` : groups[0]}\n待拉入目标：${targets.length} 行（原生支持 @用户名 / +手机号 / TG UID）\n间隔：${baseIv}${maxIv ? `–${maxIv}` : ''} 秒 · 单号上限：${dailyLim > 0 ? `${dailyLim} 人` : '沿用全局护栏'}${inviteFallbackDmText.value.trim() ? '\n隐私拦截救单：已开启自动降级私信邀请' : ''}`,
    confirmText: '开始批量拉群',
  })
  if (!ok || isUnmounted) return

  startingInvite.value = true
  try {
    const task = await api.startInviteTask({
      name: inviteTaskName.value.trim() || undefined,
      account_ids: ids,
      group_link: groups[0],
      group_links: groups,
      targets,
      interval: baseIv,
      interval_max: maxIv,
      daily_limit_per_account: dailyLim,
      standby_tag: inviteStandbyTag.value,
      cleanup_imported_contacts: inviteCleanupContacts.value,
      fallback_dm_text: inviteFallbackDmText.value.trim(),
    })
    if (isUnmounted) return
    inviteTaskName.value = ''
    toast(`批量拉群任务「${task.name}」已启动`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动批量拉群任务失败', 'error')
  } finally {
    if (!isUnmounted) startingInvite.value = false
  }
}

// ==================== 生命周期与跨页交接 ====================

function consumeStoreHandoffs() {
  if (store.taskEditLoad) {
    const load = store.taskEditLoad
    const cfg = (load.config || {}) as Record<string, any>
    const validIds = new Set(store.accounts.map((a) => a.id))
    if (load.kind === 'phone_resolve') {
      store.taskEditLoad = null
      activeTab.value = 'resolve'
      resolveTaskName.value = load.name ? `${load.name} (复刻)` : ''
      if (Array.isArray(cfg.account_ids)) {
        resolveSelectedIds.value = new Set(
          cfg.account_ids.map(String).filter((id: string) => validIds.has(id)),
        )
      }
      if (Array.isArray(cfg.phones)) {
        resolvePhonesRaw.value = cfg.phones.map(String).join('\n')
      }
      if (typeof cfg.default_country_code === 'string') {
        resolveDefaultCc.value = cfg.default_country_code
      }
      if (Number(cfg.batch_size) > 0) resolveBatchSize.value = Number(cfg.batch_size)
      if (Number(cfg.interval) > 0) resolveInterval.value = Number(cfg.interval)
      resolveIntervalMax.value =
        cfg.interval_max !== undefined && cfg.interval_max !== null && Number(cfg.interval_max) > 0
          ? Number(cfg.interval_max)
          : ''
      if (cfg.daily_limit_per_account !== undefined) {
        resolveDailyLimit.value = Number(cfg.daily_limit_per_account) || 0
      }
      resolveLookupMode.value =
        cfg.lookup_mode === 'resolve_phone' ? 'resolve_phone' : 'import_contacts'
      if (typeof cfg.cleanup_contacts === 'boolean') {
        resolveCleanupContacts.value = cfg.cleanup_contacts
      }
      if (typeof cfg.reset_saved_contacts === 'boolean') {
        resolveResetSaved.value = cfg.reset_saved_contacts
      }
      if (typeof cfg.auto_save_leads === 'boolean') {
        resolveAutoSaveLeads.value = cfg.auto_save_leads
      }
      if (typeof cfg.lead_tag === 'string') resolveLeadTag.value = cfg.lead_tag
      if (typeof cfg.standby_tag === 'string') resolveStandbyTag.value = cfg.standby_tag
      phonePrecheck.value = null
      toast('已将历史筛号任务配置回填至编辑器，修改后可直接发起新任务', 'info')
    } else if (load.kind === 'invite_group') {
      store.taskEditLoad = null
      activeTab.value = 'invite'
      inviteTaskName.value = load.name ? `${load.name} (复刻)` : ''
      if (Array.isArray(cfg.account_ids)) {
        inviteSelectedIds.value = new Set(
          cfg.account_ids.map(String).filter((id: string) => validIds.has(id)),
        )
      }
      const gl: string[] =
        Array.isArray(cfg.group_links) && cfg.group_links.length > 0
          ? cfg.group_links.map(String)
          : cfg.group_link
            ? [String(cfg.group_link)]
            : []
      if (gl.length > 0) inviteGroupLinksRaw.value = gl.join('\n')
      if (Array.isArray(cfg.targets)) {
        inviteTargetsRaw.value = cfg.targets.map(String).join('\n')
      }
      if (Number(cfg.interval) > 0) inviteInterval.value = Number(cfg.interval)
      inviteIntervalMax.value =
        cfg.interval_max !== undefined && cfg.interval_max !== null && Number(cfg.interval_max) > 0
          ? Number(cfg.interval_max)
          : ''
      if (cfg.daily_limit_per_account !== undefined) {
        inviteDailyLimit.value = Number(cfg.daily_limit_per_account) || 0
      }
      if (typeof cfg.standby_tag === 'string') inviteStandbyTag.value = cfg.standby_tag
      if (typeof cfg.cleanup_imported_contacts === 'boolean') {
        inviteCleanupContacts.value = cfg.cleanup_imported_contacts
      }
      if (typeof cfg.fallback_dm_text === 'string') {
        inviteFallbackDmText.value = cfg.fallback_dm_text
      }
      invitePrecheck.value = null
      toast('已将历史批量拉群任务配置回填至编辑器，修改后可直接发起新任务', 'info')
    }
  }
  if (store.phoneResolveDraftPhones) {
    resolvePhonesRaw.value = store.phoneResolveDraftPhones
    store.phoneResolveDraftPhones = ''
    phonePrecheck.value = null
    activeTab.value = 'resolve'
  }
  if (store.phoneInviteOpenTab) {
    activeTab.value = store.phoneInviteOpenTab
    store.phoneInviteOpenTab = ''
  }
  if (store.phoneInviteTaskId) {
    selectedResolveTaskId.value = store.phoneInviteTaskId
    store.phoneInviteTaskId = ''
    loadResolveResults(selectedResolveTaskId.value)
  }
  if (store.phoneResolveDraftAccountIds.length > 0) {
    const valid = new Set(store.accounts.map((a) => a.id))
    const picked = store.phoneResolveDraftAccountIds.filter((id) => valid.has(id))
    if (picked.length > 0) resolveSelectedIds.value = new Set(picked)
    store.phoneResolveDraftAccountIds = []
  }
  if (store.inviteGroupDraftTargets) {
    inviteTargetsRaw.value = store.inviteGroupDraftTargets
    store.inviteGroupDraftTargets = ''
    invitePrecheck.value = null
    activeTab.value = 'invite'
  }
  if (store.inviteGroupDraftGroups) {
    inviteGroupLinksRaw.value = store.inviteGroupDraftGroups
    store.inviteGroupDraftGroups = ''
    activeTab.value = 'invite'
  }
  if (store.inviteGroupDraftAccountIds.length > 0) {
    const valid = new Set(store.accounts.map((a) => a.id))
    const picked = store.inviteGroupDraftAccountIds.filter((id) => valid.has(id))
    if (picked.length > 0) inviteSelectedIds.value = new Set(picked)
    store.inviteGroupDraftAccountIds = []
  }
}

watch(selectedResolveTaskId, (tid) => {
  if (tid) loadResolveResults(tid)
  else resolveResultsResp.value = null
})

// 当正在查看的筛号任务实时推进（SSE 推送 processed/status 变化）时防抖刷新结果表
watch(
  () => [
    selectedResolveTask.value?.processed,
    selectedResolveTask.value?.status,
    selectedResolveTask.value?.succeeded,
  ],
  () => {
    if (!selectedResolveTaskId.value) return
    if (resultsReloadTimer) clearTimeout(resultsReloadTimer)
    resultsReloadTimer = setTimeout(() => {
      if (!isUnmounted && selectedResolveTaskId.value) {
        loadResolveResults(selectedResolveTaskId.value)
      }
    }, 800)
  },
)

watch(
  () => [
    store.phoneInviteOpenTab,
    store.phoneInviteTaskId,
    store.phoneResolveDraftPhones,
    store.phoneResolveDraftAccountIds.length,
    store.inviteGroupDraftTargets,
    store.inviteGroupDraftGroups,
    store.inviteGroupDraftAccountIds.length,
    store.taskEditLoad,
  ],
  () => consumeStoreHandoffs(),
)

onMounted(() => {
  consumeStoreHandoffs()
  if (!selectedResolveTaskId.value && resolveTasks.value.length > 0) {
    selectedResolveTaskId.value = resolveTasks.value[0].id
  }
  loadDirectoryGroups()
})

onBeforeUnmount(() => {
  isUnmounted = true
  if (resultsReloadTimer) clearTimeout(resultsReloadTimer)
})
</script>

<template>
  <div class="space-y-4">
    <!-- 顶部切换条 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-4 py-3">
      <div class="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="inline-flex items-center gap-1.5 rounded-[7px] px-3.5 py-2 text-xs font-semibold transition-colors"
          :class="
            activeTab === 'resolve'
              ? 'bg-[var(--accent)] text-white shadow-xs'
              : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]'
          "
          @click="activeTab = 'resolve'"
        >
          <Phone class="h-3.5 w-3.5" />
          批量手机号转 TG UID
          <span
            v-if="resolveTasks.some((t) => isTaskRunning(t.status))"
            class="ml-1 inline-block h-1.5 w-1.5 animate-pulse rounded-full bg-emerald-300"
          />
        </button>
        <button
          type="button"
          class="inline-flex items-center gap-1.5 rounded-[7px] px-3.5 py-2 text-xs font-semibold transition-colors"
          :class="
            activeTab === 'invite'
              ? 'bg-[var(--accent)] text-white shadow-xs'
              : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]'
          "
          @click="activeTab = 'invite'"
        >
          <UserPlus class="h-3.5 w-3.5" />
          批量拉人进群（全格式多群）
          <span
            v-if="inviteTasks.some((t) => isTaskRunning(t.status))"
            class="ml-1 inline-block h-1.5 w-1.5 animate-pulse rounded-full bg-emerald-300"
          />
        </button>
      </div>
      <div class="flex flex-wrap items-center gap-2 text-[11.5px] text-[var(--muted)]">
        <span class="badge badge-gray">闭环工作流</span>
        <span>手机号批量筛号 → 提取 TG UID / 用户名 → 一键带入多群拉人或入 CRM</span>
      </div>
    </div>

    <!-- ==================== TAB 1: 批量手机号转 TG UID ==================== -->
    <div v-if="activeTab === 'resolve'" class="grid grid-cols-1 gap-4 xl:grid-cols-12">
      <!-- 左侧 5 列：筛号配置与发起 -->
      <div class="space-y-3.5 xl:col-span-5">
        <!-- 查号轮询号池 -->
        <div class="card p-4">
          <div class="flex items-center justify-between gap-2">
            <div>
              <h3 class="text-[14px] font-semibold text-[var(--ink)]">
                查号账号轮询池
                <span class="ml-1 tabular-nums text-xs font-normal text-[var(--muted)]">
                  （已选 {{ resolveSelectedIds.size }} / {{ store.accounts.length }}）
                </span>
              </h3>
              <p class="mt-0.5 text-[11.5px] text-[var(--muted)]">
                多账号轮流分摊 <code class="mono">contacts.importContacts</code> 查号配额，降低单号频控。
              </p>
            </div>
            <div class="flex shrink-0 gap-1.5">
              <button type="button" class="btn btn-xs" @click="selectHealthyResolveAccounts">
                全选健康号
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-xs"
                @click="resolveSelectedIds = new Set()"
              >
                清空
              </button>
            </div>
          </div>

          <div class="mt-2.5">
            <AccountTagQuickSelect
              v-model:search="resolveAccountSearch"
              show-search
              @select-ids="(ids) => (resolveSelectedIds = new Set(ids))"
            />
          </div>

          <div class="mt-2.5 max-h-52 space-y-1 overflow-y-auto pr-1">
            <div
              v-if="store.accounts.length === 0"
              class="py-8 text-center text-xs text-[var(--muted)]"
            >
              请先在「账号管理」导入 Telegram 账号
            </div>
            <label
              v-for="a in filteredResolveAccounts"
              :key="a.id"
              class="flex cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-xs transition-colors"
              :class="
                resolveSelectedIds.has(a.id)
                  ? 'bg-[var(--accent-soft)]'
                  : 'bg-[var(--surface-alt)] hover:bg-[var(--surface-hover)]'
              "
            >
              <div class="flex min-w-0 items-center gap-2">
                <input
                  type="checkbox"
                  :checked="resolveSelectedIds.has(a.id)"
                  @change="toggleResolveAccount(a.id)"
                />
                <span class="truncate font-medium text-[var(--ink)]">{{ accountLabel(a) }}</span>
              </div>
              <span class="badge shrink-0" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
            </label>
          </div>
        </div>

        <!-- 手机号输入与参数 -->
        <div class="card space-y-3 p-4">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <h3 class="text-[14px] font-semibold text-[var(--ink)]">国际手机号名单</h3>
            <div class="flex items-center gap-1.5">
              <label class="btn btn-xs cursor-pointer">
                <Upload class="h-3 w-3" />
                载入 TXT/CSV/VCF
                <input
                  type="file"
                  accept=".txt,.csv,.vcf,text/plain,text/csv,text/vcard,text/x-vcard"
                  class="hidden"
                  @change="onLoadPhoneFile"
                />
              </label>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="precheckingPhones"
                @click="runPhonePrecheck"
              >
                <ShieldCheck class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                {{ precheckingPhones ? '清洗中…' : '离线预检清洗' }}
              </button>
            </div>
          </div>

          <!-- 默认区号快选 -->
          <div class="space-y-1.5">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="text-[11.5px] font-medium text-[var(--ink-secondary)]">
                无 <code class="mono">+</code> 前缀时默认补齐国家区号
              </span>
              <input
                v-model="resolveDefaultCc"
                class="input mono !h-7 !w-24 text-center text-xs"
                placeholder="+86"
              />
            </div>
            <div class="flex flex-wrap gap-1">
              <button
                v-for="cc in countryCodePresets"
                :key="cc.label"
                type="button"
                class="rounded-full border px-2 py-0.5 text-[11px] transition-colors"
                :class="
                  resolveDefaultCc === cc.value
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-medium text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
                "
                @click="resolveDefaultCc = cc.value"
              >
                {{ cc.label }}
              </button>
            </div>
          </div>

          <textarea
            v-model="resolvePhonesRaw"
            rows="6"
            class="input mono w-full resize-y text-xs leading-relaxed"
            placeholder="每行一个手机号，支持带 + 国际格式、00 开头、横杠空格或 CSV 粘贴：&#10;+8613800138000&#10;139-0013-9000&#10;+1 415 555 2671"
            @input="phonePrecheck = null"
          />

          <!-- 离线预检摘要 -->
          <div
            v-if="phonePrecheck"
            class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="badge badge-green tabular-nums">
                  有效去重 {{ phonePrecheck.valid_unique }}
                </span>
                <span v-if="phonePrecheck.duplicate_count > 0" class="badge badge-gray tabular-nums">
                  重复 {{ phonePrecheck.duplicate_count }}
                </span>
                <span v-if="phonePrecheck.invalid_count > 0" class="badge badge-amber tabular-nums">
                  无效 {{ phonePrecheck.invalid_count }}
                </span>
                <span
                  v-if="(phonePrecheck.already_resolved_count || 0) > 0"
                  class="badge badge-blue tabular-nums"
                  title="这些号码已在近期筛号任务中检测过"
                >
                  历史已筛 {{ phonePrecheck.already_resolved_count }}
                </span>
                <span
                  v-if="(phonePrecheck.already_in_crm_count || 0) > 0"
                  class="badge badge-blue tabular-nums"
                  title="这些号码已沉淀在本地 CRM 线索池"
                >
                  已入 CRM {{ phonePrecheck.already_in_crm_count }}
                </span>
                <span
                  v-if="(phonePrecheck.blacklisted_count || 0) > 0"
                  class="badge badge-red tabular-nums"
                  title="关联 TG UID 已在全局防重黑名单中"
                >
                  黑名单 {{ phonePrecheck.blacklisted_count }}
                </span>
              </div>
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  v-if="
                    phonePrecheck.fresh_phones &&
                    phonePrecheck.fresh_phones.length < phonePrecheck.valid_unique
                  "
                  type="button"
                  class="btn btn-xs text-emerald-700 dark:text-emerald-300"
                  title="剔除历史已筛、已入 CRM 及黑名单号码，省去重复查号配额"
                  @click="applyFreshPhones"
                >
                  仅保留未筛新号 ({{ phonePrecheck.fresh_phones.length }})
                </button>
                <button
                  v-if="phonePrecheck.valid_unique > 0"
                  type="button"
                  class="btn btn-xs text-[var(--accent)]"
                  @click="applyCleanedPhones"
                >
                  回填规范 E.164
                </button>
              </div>
            </div>
            <div v-if="phonePrecheck.invalid_samples.length > 0" class="space-y-0.5 text-[11px] text-amber-700 dark:text-amber-300">
              <div v-for="(s, idx) in phonePrecheck.invalid_samples.slice(0, 5)" :key="idx">
                · <span class="mono">{{ s.raw }}</span>（{{ s.reason }}）
              </div>
            </div>
          </div>

          <!-- 查号接口模式切换 -->
          <div class="space-y-1.5">
            <div class="flex items-center justify-between gap-2">
              <span class="text-[11px] font-medium text-[var(--muted)]">MTProto 查号接口模式</span>
              <span class="text-[10.5px] text-[var(--muted)]">
                {{ resolveLookupMode === 'resolve_phone' ? '零通讯录写入 · 单号直查' : '批量高效 · 支持圈内热度' }}
              </span>
            </div>
            <div class="grid grid-cols-2 gap-1.5">
              <button
                type="button"
                class="rounded-[7px] border px-2.5 py-1.5 text-left text-xs transition-colors"
                :class="
                  resolveLookupMode === 'import_contacts'
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:text-[var(--ink)]'
                "
                @click="resolveLookupMode = 'import_contacts'"
              >
                <div>批量同步通讯录（推荐）</div>
                <div class="mt-0.5 text-[10px] font-normal opacity-75">importContacts · 多条并发</div>
              </button>
              <button
                type="button"
                class="rounded-[7px] border px-2.5 py-1.5 text-left text-xs transition-colors"
                :class="
                  resolveLookupMode === 'resolve_phone'
                    ? 'border-[var(--accent)] bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                    : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:text-[var(--ink)]'
                "
                @click="resolveLookupMode = 'resolve_phone'"
              >
                <div>单号直查（零写入）</div>
                <div class="mt-0.5 text-[10px] font-normal opacity-75">resolvePhone · 适合小批量</div>
              </button>
            </div>
          </div>

          <!-- 策略与风控参数 -->
          <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">
                {{ resolveLookupMode === 'resolve_phone' ? '单批固定 1 条' : '单批查号 (1–50)' }}
              </label>
              <input
                v-model.number="resolveBatchSize"
                type="number"
                min="1"
                max="50"
                :disabled="resolveLookupMode === 'resolve_phone'"
                class="input mono text-xs disabled:opacity-50"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">批间隔最小(秒)</label>
              <input v-model.number="resolveInterval" type="number" min="2" max="3600" class="input mono text-xs" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">批间隔最大(秒)</label>
              <input v-model="resolveIntervalMax" type="number" min="0" max="3600" class="input mono text-xs" placeholder="固定" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">单号上限(0不限)</label>
              <input v-model.number="resolveDailyLimit" type="number" min="0" max="5000" class="input mono text-xs" />
            </div>
          </div>

          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">任务名称（选填）</label>
              <input v-model="resolveTaskName" class="input text-xs" placeholder="留空自动命名" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">
                热备替补池
                <span
                  v-if="resolveStandbyTag"
                  class="tabular-nums"
                  :class="resolveStandbyReserveCount.depleted ? 'text-amber-600 dark:text-amber-400' : 'text-[var(--accent)]'"
                >
                  （可用 {{ resolveStandbyReserveCount.unassignedHealthy }} 号）
                </span>
              </label>
              <AppSelect v-model="resolveStandbyTag" :options="standbyTagOptions" size="sm" />
            </div>
          </div>

          <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs">
            <template v-if="resolveLookupMode === 'import_contacts'">
              <label class="flex cursor-pointer items-start gap-2">
                <input v-model="resolveCleanupContacts" type="checkbox" class="mt-0.5" />
                <span>
                  <span class="font-medium text-[var(--ink)]">每批查完自动清理临时通讯录（deleteContacts + deleteByPhones）</span>
                  <span class="block text-[11px] text-[var(--muted)]">
                    同时删掉已匹配联系人和本批上传号码；若马上用同一批查号账号拉纯 UID 进群，可先取消勾选。
                  </span>
                </span>
              </label>
              <label
                v-if="resolveCleanupContacts"
                class="flex cursor-pointer items-start gap-2 pl-5"
              >
                <input v-model="resolveResetSaved" type="checkbox" class="mt-0.5" />
                <span>
                  <span class="font-medium text-[var(--ink)]">任务结束执行云端 resetSaved 彻底清痕（推荐）</span>
                  <span class="block text-[11px] text-[var(--muted)]">
                    清空 Telegram 云端未注册通讯录残留队列，显著降低长期查号触发 retry_contacts 频控的概率。
                  </span>
                </span>
              </label>
            </template>
            <div v-else class="text-[11px] text-[var(--muted)]">
              当前为 <code class="mono">contacts.resolvePhone</code> 直查模式：不会写入账号通讯录，建议保持较长间隔（≥ 15s）并配合多号轮询。
            </div>
            <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
              <label class="flex cursor-pointer items-center gap-2">
                <input v-model="resolveAutoSaveLeads" type="checkbox" />
                <span class="font-medium text-[var(--ink)]">查到匹配用户自动写入 CRM 线索池</span>
              </label>
              <input
                v-if="resolveAutoSaveLeads"
                v-model="resolveLeadTag"
                class="input !h-7 !w-32 text-xs"
                placeholder="线索标签"
              />
            </div>
          </div>

          <button
            type="button"
            class="btn btn-primary w-full justify-center py-2.5"
            :disabled="startingResolve"
            @click="startPhoneResolve"
          >
            <Play class="h-3.5 w-3.5 fill-current" />
            {{ startingResolve ? '正在启动筛号任务…' : '启动批量手机号转 TG UID' }}
          </button>
        </div>
      </div>

      <!-- 右侧 7 列：实时结果工作台 -->
      <div class="card flex min-w-0 flex-col p-4 xl:col-span-7">
        <!-- 任务选择与实时状态头 -->
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] pb-3">
          <div class="flex min-w-0 flex-1 flex-wrap items-center gap-2">
            <h3 class="shrink-0 text-[14px] font-semibold text-[var(--ink)]">筛号结果工作台</h3>
            <AppSelect
              v-model="selectedResolveTaskId"
              :options="resolveTaskSelectOptions"
              size="xs"
              class="min-w-[220px] flex-1"
            />
          </div>
          <div v-if="selectedResolveTask" class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="isTaskRunning(selectedResolveTask.status)"
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="taskActionBusy"
              @click="runTaskControl('stop', selectedResolveTask.id)"
            >
              <Square class="h-3 w-3 fill-current" />
              停止
            </button>
            <button
              v-else-if="canResumeTask(selectedResolveTask)"
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="taskActionBusy"
              @click="runTaskControl('resume', selectedResolveTask.id)"
            >
              <Play class="h-3 w-3 fill-current" />
              继续
            </button>
            <button
              v-if="canRetryFailedTask(selectedResolveTask)"
              type="button"
              class="btn btn-xs"
              :disabled="taskActionBusy"
              @click="runTaskControl('retry', selectedResolveTask.id)"
            >
              <RotateCcw class="h-3 w-3 text-amber-600 dark:text-amber-400" />
              重跑失败
            </button>
            <button
              type="button"
              class="btn btn-xs"
              @click="store.detailTaskId = selectedResolveTask.id"
            >
              日志明细
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="loadingResults"
              @click="loadResolveResults()"
            >
              <RefreshCw class="h-3 w-3" :class="loadingResults ? 'animate-spin' : ''" />
            </button>
          </div>
        </div>

        <!-- 运行进度条 -->
        <div
          v-if="selectedResolveTask"
          class="mt-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-2">
              <span class="badge" :class="statusBadgeClass(selectedResolveTask.status)">
                {{ selectedResolveTask.status }}
              </span>
              <span class="text-[var(--ink-secondary)]">{{ selectedResolveTask.summary || '等待处理…' }}</span>
            </div>
            <span class="mono text-[11px] text-[var(--muted)]">
              {{ selectedResolveTask.processed }} / {{ selectedResolveTask.total }}
              <template v-if="selectedResolveTask.countdown"> · {{ selectedResolveTask.countdown }}</template>
            </span>
          </div>
          <div class="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-[var(--line-subtle)]">
            <div
              class="h-full rounded-full bg-[var(--accent)] transition-all duration-300"
              :style="{
                width: `${selectedResolveTask.total > 0 ? Math.min(100, Math.round((selectedResolveTask.processed / selectedResolveTask.total) * 100)) : 0}%`,
              }"
            />
          </div>
        </div>

        <!-- 指标汇总卡 -->
        <div
          v-if="resolveResultsResp"
          class="mt-3 grid grid-cols-3 gap-2 sm:grid-cols-6"
        >
          <div class="rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
            <div class="text-[10.5px] text-[var(--muted)]">已查总计</div>
            <div class="mt-0.5 text-base font-bold tabular-nums text-[var(--ink)]">
              {{ resolveResultsResp.summary.total }}
            </div>
          </div>
          <div class="rounded-[7px] border border-emerald-500/25 bg-emerald-500/8 px-2.5 py-2">
            <div class="text-[10.5px] text-emerald-700 dark:text-emerald-300">已注册匹配</div>
            <div class="mt-0.5 text-base font-bold tabular-nums text-emerald-700 dark:text-emerald-300">
              {{ resolveResultsResp.summary.matched }}
            </div>
          </div>
          <div class="rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
            <div class="text-[10.5px] text-[var(--muted)]">含 @用户名</div>
            <div class="mt-0.5 text-base font-bold tabular-nums text-[var(--accent)]">
              {{ resolveResultsResp.summary.with_username }}
            </div>
          </div>
          <div class="rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
            <div class="text-[10.5px] text-[var(--muted)]">仅纯 UID</div>
            <div class="mt-0.5 text-base font-bold tabular-nums text-indigo-600 dark:text-indigo-400">
              {{ resolveResultsResp.summary.uid_only }}
            </div>
          </div>
          <div class="rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
            <div class="text-[10.5px] text-[var(--muted)]">未注册/隐藏</div>
            <div class="mt-0.5 text-base font-bold tabular-nums text-[var(--muted)]">
              {{ resolveResultsResp.summary.not_found }}
            </div>
          </div>
          <div class="rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
            <div class="text-[10.5px] text-[var(--muted)]">频控失败</div>
            <div class="mt-0.5 text-base font-bold tabular-nums text-amber-600 dark:text-amber-400">
              {{ resolveResultsResp.summary.failed }}
            </div>
          </div>
        </div>

        <!-- 联动操作栏 -->
        <div
          v-if="selectedResolveTaskId"
          class="mt-3 flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2"
        >
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="matchedRowsInResults.length === 0"
              @click="handoffMatchedToInvite"
            >
              <UserPlus class="h-3 w-3" />
              一键带入批量拉群
              <ArrowRight class="h-3 w-3" />
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="matchedRowsInResults.length === 0"
              @click="handoffMatchedToDirectList"
            >
              <Send class="h-3 w-3" />
              带入名单私发
            </button>
            <div class="inline-flex items-center gap-1">
              <input
                v-model="saveLeadsTag"
                class="input !h-7 !w-24 text-[11px]"
                placeholder="CRM标签"
              />
              <button
                type="button"
                class="btn btn-xs"
                :disabled="savingLeads || matchedRowsInResults.length === 0"
                @click="saveResultsToCrm"
              >
                <Database class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                {{ savingLeads ? '入池中…' : '写入 CRM' }}
              </button>
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="failedRowsInResults.length > 0"
              type="button"
              class="btn btn-xs text-rose-700 dark:text-rose-300"
              title="将本次因网络/限流失败的号码一键回填左侧重新筛号"
              @click="requeueFailedPhones"
            >
              <RotateCcw class="h-3 w-3" />
              重筛失败号 ({{ failedRowsInResults.length }})
            </button>
            <button
              v-if="popularNotFoundRowsInResults.length > 0"
              type="button"
              class="btn btn-xs text-amber-700 dark:text-amber-300"
              title="将通讯录未返回但被多位 TG 用户存过的号码切换为 contacts.resolvePhone 直查复检"
              @click="requeuePopularWithDirectResolve"
            >
              <Sparkles class="h-3 w-3" />
              直查复检圈内号 ({{ popularNotFoundRowsInResults.length }})
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="matchedRowsInResults.length === 0"
              @click="copyAllMatchedUids"
            >
              <Copy class="h-3 w-3" />
              复制 UID
            </button>
            <button
              type="button"
              class="btn btn-xs"
              @click="downloadResolveExport('csv')"
            >
              <FileSpreadsheet class="h-3 w-3" />
              导出 CSV
            </button>
            <button
              type="button"
              class="btn btn-xs"
              @click="downloadResolveExport('uids')"
            >
              <Download class="h-3 w-3" />
              纯 UID (.txt)
            </button>
          </div>
        </div>

        <!-- 筛选与搜索 -->
        <div class="mt-3 flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-1">
            <button
              v-for="tab in [
                { key: 'all', label: '全部' },
                { key: 'matched', label: '已匹配' },
                { key: 'with_username', label: '有 @用户名' },
                { key: 'uid_only', label: '仅纯 UID' },
                {
                  key: 'popular',
                  label: `圈内活跃${(resolveResultsResp?.summary.popular_not_found || 0) > 0 ? ` (${resolveResultsResp?.summary.popular_not_found})` : ''}`,
                },
                { key: 'not_found', label: '未注册/隐藏' },
                { key: 'failed', label: '失败' },
              ]"
              :key="tab.key"
              type="button"
              class="rounded-full px-2.5 py-1 text-[11px] font-medium transition-colors"
              :class="
                resultsFilter === tab.key
                  ? 'bg-[var(--accent)] text-white'
                  : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="resultsFilter = tab.key as any"
            >
              {{ tab.label }}
            </button>
          </div>
          <div class="relative w-48">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="resultsSearch"
              class="input !h-7 !pl-8 !pr-6 text-xs"
              placeholder="搜手机号 / UID / 用户名…"
            />
            <button
              v-if="resultsSearch"
              type="button"
              class="absolute right-1.5 top-1/2 -translate-y-1/2 text-[var(--muted)] hover:text-[var(--ink)]"
              @click="resultsSearch = ''"
            >
              <X class="h-3 w-3" />
            </button>
          </div>
        </div>

        <!-- 结果表格 -->
        <div class="mt-3 min-h-[340px] flex-1 overflow-auto rounded-[8px] border border-[var(--line-subtle)]">
          <div
            v-if="!selectedResolveTaskId"
            class="flex h-full min-h-[320px] flex-col items-center justify-center gap-2.5 p-8 text-center text-xs text-[var(--muted)]"
          >
            <div class="flex items-center -space-x-2">
              <EntityAvatar kind="user" seed="pr-empty-1" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
              <EntityAvatar kind="official" size="xl" shape="circle" class="z-10 ring-2 ring-[var(--surface)] shadow-md" />
              <EntityAvatar kind="group" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
            </div>
            <p class="mt-1 font-medium text-[var(--ink-secondary)]">尚未选择筛号任务</p>
            <p>在左侧粘贴国际手机号（或直接上传 .vcf 通讯录）并启动任务，匹配到的 TG UID、用户名与活跃度将实时显示在这里。</p>
          </div>
          <div
            v-else-if="filteredResolveRows.length === 0"
            class="flex h-full min-h-[320px] items-center justify-center p-8 text-xs text-[var(--muted)]"
          >
            {{ loadingResults ? '正在加载筛号结果…' : '当前筛选条件下暂无记录' }}
          </div>
          <table v-else class="w-full border-collapse text-left text-xs">
            <thead class="sticky top-0 z-10 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[11px] text-[var(--muted)]">
              <tr>
                <th class="px-3 py-2 font-medium">国际手机号</th>
                <th class="px-3 py-2 font-medium">TG UID</th>
                <th class="px-3 py-2 font-medium">@用户名 / 昵称</th>
                <th class="px-3 py-2 font-medium">活跃度</th>
                <th class="px-3 py-2 font-medium">状态</th>
                <th class="px-3 py-2 font-medium">查号账号</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-[var(--line-subtle)]">
              <tr
                v-for="r in filteredResolveRows.slice(0, 500)"
                :key="r.phone"
                class="hover:bg-[var(--surface-hover)]"
              >
                <td class="mono whitespace-nowrap px-3 py-2 font-medium text-[var(--ink)]">
                  {{ r.phone }}
                </td>
                <td class="mono whitespace-nowrap px-3 py-2">
                  <button
                    v-if="r.user_id"
                    type="button"
                    class="inline-flex items-center gap-1 rounded bg-[var(--surface-alt)] px-1.5 py-0.5 font-semibold text-[var(--accent)] hover:underline"
                    title="点击复制 TG UID"
                    @click="copyTextSafe(String(r.user_id), `已复制 UID ${r.user_id}`)"
                  >
                    {{ r.user_id }}
                    <Copy class="h-2.5 w-2.5 opacity-60" />
                  </button>
                  <span v-else class="text-[var(--muted)]">-</span>
                </td>
                <td class="max-w-[220px] truncate px-3 py-2">
                  <div class="flex items-center gap-2">
                    <EntityAvatar
                      v-if="r.status === 'matched'"
                      kind="user"
                      :seed="r.user_id || r.phone"
                      :alt="r.name || r.username || r.phone"
                      size="xs"
                      shape="circle"
                    />
                    <div class="min-w-0 flex-1">
                      <div class="flex items-center gap-1.5">
                        <span v-if="r.username" class="mono font-medium text-[var(--ink)]">@{{ r.username }}</span>
                        <span v-else-if="r.status === 'matched'" class="text-[11px] text-indigo-600 dark:text-indigo-400">
                          无用户名（纯 UID）
                        </span>
                        <span v-else class="text-[var(--muted)]">-</span>
                        <span v-if="r.is_premium" class="badge badge-blue !px-1.5 !py-0 text-[10px]">Premium</span>
                      </div>
                      <div v-if="r.name" class="truncate text-[11px] text-[var(--muted)]">{{ r.name }}</div>
                    </div>
                  </div>
                </td>
                <td class="whitespace-nowrap px-3 py-2 text-[11px] text-[var(--ink-secondary)]">
                  {{ r.last_seen_label || '-' }}
                </td>
                <td class="whitespace-nowrap px-3 py-2">
                  <div class="flex flex-wrap items-center gap-1">
                    <span
                      class="badge"
                      :class="
                        r.status === 'matched'
                          ? 'badge-green'
                          : r.status === 'not_found'
                            ? 'badge-gray'
                            : 'badge-amber'
                      "
                      :title="r.note"
                    >
                      {{
                        r.status === 'matched'
                          ? '已注册'
                          : r.status === 'not_found'
                            ? '未注册/隐藏'
                            : '频控失败'
                      }}
                    </span>
                    <span
                      v-if="(r.popular_importers || 0) > 0"
                      class="badge badge-blue !px-1.5 !py-0 text-[10px] tabular-nums"
                      :title="`该号码被 ${r.popular_importers} 位 Telegram 用户的通讯录保存过`"
                    >
                      被 {{ r.popular_importers }} 人存过
                    </span>
                  </div>
                </td>
                <td class="max-w-[140px] truncate px-3 py-2 text-[11px] text-[var(--muted)]">
                  {{ r.resolved_by_account_label || '-' }}
                </td>
              </tr>
            </tbody>
          </table>
          <div
            v-if="filteredResolveRows.length > 500"
            class="border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-center text-[11px] text-[var(--muted)]"
          >
            表格仅预览前 500 条（共 {{ filteredResolveRows.length }} 条），导出 CSV / 纯 UID 或一键带入拉群将包含全部数据。
          </div>
        </div>
      </div>
    </div>

    <!-- ==================== TAB 2: 批量拉人进群（全格式多群升级版） ==================== -->
    <div v-else class="space-y-4">
      <div class="grid grid-cols-1 gap-4 xl:grid-cols-12">
        <!-- 左侧 5 列：拉人号池 + 多群轮询目标 -->
        <div class="space-y-3.5 xl:col-span-5">
          <!-- 拉人号池 -->
          <div class="card p-4">
            <div class="flex items-center justify-between gap-2">
              <div>
                <h3 class="text-[14px] font-semibold text-[var(--ink)]">
                  拉人账号轮询池
                  <span class="ml-1 tabular-nums text-xs font-normal text-[var(--muted)]">
                    （已选 {{ inviteSelectedIds.size }} / {{ store.accounts.length }}）
                  </span>
                </h3>
                <p class="mt-0.5 text-[11.5px] text-[var(--muted)]">
                  操作号须已加入目标群并具备拉人权限；遇 PEER_FLOOD 自动隔离并切换热备池。
                </p>
              </div>
              <div class="flex shrink-0 gap-1.5">
                <button type="button" class="btn btn-xs" @click="selectHealthyInviteAccounts">
                  全选健康号
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs"
                  @click="inviteSelectedIds = new Set()"
                >
                  清空
                </button>
              </div>
            </div>

            <div class="mt-2.5">
              <AccountTagQuickSelect
                v-model:search="inviteAccountSearch"
                show-search
                @select-ids="(ids) => (inviteSelectedIds = new Set(ids))"
              />
            </div>

            <div class="mt-2.5 max-h-52 space-y-1 overflow-y-auto pr-1">
              <div
                v-if="store.accounts.length === 0"
                class="py-8 text-center text-xs text-[var(--muted)]"
              >
                请先在「账号管理」导入账号
              </div>
              <label
                v-for="a in filteredInviteAccounts"
                :key="a.id"
                class="flex cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-xs transition-colors"
                :class="
                  inviteSelectedIds.has(a.id)
                    ? 'bg-[var(--accent-soft)]'
                    : 'bg-[var(--surface-alt)] hover:bg-[var(--surface-hover)]'
                "
              >
                <div class="flex min-w-0 items-center gap-2">
                  <input
                    type="checkbox"
                    :checked="inviteSelectedIds.has(a.id)"
                    @change="toggleInviteAccount(a.id)"
                  />
                  <span class="truncate font-medium text-[var(--ink)]">{{ accountLabel(a) }}</span>
                </div>
                <span class="badge shrink-0" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
              </label>
            </div>
          </div>

          <!-- 多目标群轮询配置 -->
          <div class="card space-y-2.5 p-4">
            <div class="flex items-center justify-between gap-2">
              <div>
                <h3 class="text-[14px] font-semibold text-[var(--ink)]">
                  目标群组（支持多群轮询分流）
                </h3>
                <p class="mt-0.5 text-[11.5px] text-[var(--muted)]">
                  填 1 个群为定向拉群；每行填多个群（最多 20 个）则自动轮询分流拉入，分散单群风控压力。
                </p>
              </div>
              <span class="badge badge-blue tabular-nums">{{ parsedInviteGroupLines.length }} 个群</span>
            </div>

            <textarea
              v-model="inviteGroupLinksRaw"
              rows="3"
              class="input mono w-full resize-y text-xs leading-relaxed"
              placeholder="每行一个目标群（@群用户名、https://t.me/xxx、t.me/c/123456 或数字群 ID）：&#10;@my_vip_group_1&#10;@my_vip_group_2"
            />

            <!-- 从群组资产库一键点选 -->
            <div v-if="dirGroups.length > 0" class="space-y-1.5 pt-1">
              <div class="flex items-center justify-between gap-2">
                <span class="text-[11px] font-medium text-[var(--muted)]">从群组资产库快选点击追加</span>
                <input
                  v-model="dirGroupSearch"
                  class="input !h-6 !w-36 text-[11px]"
                  placeholder="过滤群名…"
                />
              </div>
              <div class="flex max-h-28 flex-wrap gap-1.5 overflow-y-auto">
                <button
                  v-for="g in filteredDirGroups"
                  :key="g.group_id"
                  type="button"
                  class="inline-flex max-w-[200px] items-center gap-1 truncate rounded-full border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1 text-[11px] text-[var(--ink-secondary)] transition hover:border-[var(--accent)] hover:text-[var(--accent)]"
                  :title="`${g.title}（群内覆盖 ${g.covered_accounts.length} 号）`"
                  @click="appendDirGroup(g)"
                >
                  <Users class="h-3 w-3 shrink-0 opacity-60" />
                  <span class="truncate">{{ g.title }}</span>
                  <span class="shrink-0 text-[10px] opacity-60">({{ g.covered_accounts.length }})</span>
                </button>
              </div>
            </div>
            <div v-else-if="loadingDirGroups" class="text-[11px] text-[var(--muted)]">
              正在读取群组资产库…
            </div>
          </div>
        </div>

        <!-- 右侧 7 列：混合目标名单与防风控参数 -->
        <div class="card space-y-3.5 p-4 xl:col-span-7">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div>
              <h3 class="text-[14px] font-semibold text-[var(--ink)]">待拉入混合目标名单</h3>
              <p class="mt-0.5 text-[11.5px] text-[var(--muted)]">
                每行一条，同时兼容 <code class="mono">@username</code>、<code class="mono">t.me/xxx</code>、<code class="mono">+国际手机号</code>、<code class="mono">TG UID</code> 及筛号交接令牌（<code class="mono">uid:...:ah:...</code>）。
              </p>
            </div>
            <div class="flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                class="btn btn-xs"
                :class="showCrmPull ? '!border-[var(--accent)] !text-[var(--accent)]' : ''"
                @click="showCrmPull = !showCrmPull"
              >
                <Database class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                从 CRM 提取
              </button>
              <label class="btn btn-xs cursor-pointer">
                <Upload class="h-3 w-3" />
                载入 TXT/CSV/VCF
                <input
                  type="file"
                  accept=".txt,.csv,.vcf,text/plain,text/csv,text/vcard,text/x-vcard"
                  class="hidden"
                  @change="onLoadInviteFile"
                />
              </label>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="precheckingInvite"
                @click="runInvitePrecheck"
              >
                <ShieldCheck class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                {{ precheckingInvite ? '检测中…' : '离线格式预检' }}
              </button>
            </div>
          </div>

          <!-- CRM 提取展开条 -->
          <div
            v-if="showCrmPull"
            class="flex flex-wrap items-end gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs"
          >
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">CRM 标签（留空不限）</label>
              <input v-model="crmPullTag" class="input !h-7 !w-32 text-xs" placeholder="如：手机号筛号" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">跟进阶段</label>
              <AppSelect
                v-model="crmPullStatus"
                size="xs"
                :options="[
                  { value: 'all', label: '全部阶段' },
                  { value: 'new', label: '新采集' },
                  { value: 'contacted', label: '已触达' },
                  { value: 'replied', label: '已回复' },
                  { value: 'converted', label: '已转化' },
                ]"
              />
            </div>
            <div>
              <label class="mb-1 block text-[11px] text-[var(--muted)]">提取上限</label>
              <input v-model.number="crmPullLimit" type="number" min="10" max="2000" class="input mono !h-7 !w-20 text-xs" />
            </div>
            <label class="flex cursor-pointer items-center gap-1.5 pb-1">
              <input v-model="crmPullRequireUsername" type="checkbox" />
              <span>仅含 @用户名</span>
            </label>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="pullingCrm"
              @click="pullFromCrmPool"
            >
              {{ pullingCrm ? '提取中…' : '确认追加' }}
            </button>
          </div>

          <textarea
            v-model="inviteTargetsRaw"
            rows="7"
            class="input mono w-full resize-y text-xs leading-relaxed"
            placeholder="支持混合格式，每行一条：&#10;@alice&#10;https://t.me/bob&#10;+8613800138000&#10;123456789&#10;uid:123456789:ah:-99887766:acc:acc_01"
            @input="invitePrecheck = null"
          />

          <!-- 格式预检芯片条 -->
          <div
            v-if="invitePrecheck"
            class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="badge badge-green tabular-nums">
                  有效去重 {{ invitePrecheck.valid_unique }}
                </span>
                <span v-if="invitePrecheck.usernames > 0" class="badge badge-blue tabular-nums">
                  @用户名 {{ invitePrecheck.usernames }}
                </span>
                <span v-if="invitePrecheck.phones > 0" class="badge badge-blue tabular-nums">
                  +手机号 {{ invitePrecheck.phones }}
                </span>
                <span v-if="invitePrecheck.uids > 0" class="badge badge-blue tabular-nums">
                  TG UID {{ invitePrecheck.uids }}（含 Hash {{ invitePrecheck.uids_with_hash }}）
                </span>
                <span v-if="invitePrecheck.duplicates > 0" class="badge badge-gray tabular-nums">
                  重复 {{ invitePrecheck.duplicates }}
                </span>
                <span v-if="invitePrecheck.invalid_count > 0" class="badge badge-amber tabular-nums">
                  无效 {{ invitePrecheck.invalid_count }}
                </span>
                <span
                  v-if="(invitePrecheck.already_in_crm_count || 0) > 0"
                  class="badge badge-blue tabular-nums"
                  title="命中本地 CRM 线索池客户，拉群成功后将自动回写跟进时间线"
                >
                  命中 CRM {{ invitePrecheck.already_in_crm_count }}
                </span>
                <span
                  v-if="(invitePrecheck.ignored_crm_count || 0) > 0"
                  class="badge badge-amber tabular-nums"
                  title="在 CRM 中已标记为「已忽略」的目标"
                >
                  CRM 已忽略 {{ invitePrecheck.ignored_crm_count }}
                </span>
                <span
                  v-if="(invitePrecheck.blacklisted_count || 0) > 0"
                  class="badge badge-red tabular-nums"
                  title="命中全局防重黑名单，建议一键剔除"
                >
                  全局黑名单 {{ invitePrecheck.blacklisted_count }}
                </span>
              </div>
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  v-if="
                    invitePrecheck.clean_targets_safe &&
                    invitePrecheck.clean_targets_safe.length < invitePrecheck.valid_unique
                  "
                  type="button"
                  class="btn btn-xs text-emerald-700 dark:text-emerald-300"
                  @click="applySafeInviteTargets"
                >
                  剔除黑名单/忽略 ({{ invitePrecheck.clean_targets_safe.length }})
                </button>
                <button
                  v-if="invitePrecheck.valid_unique > 0"
                  type="button"
                  class="btn btn-xs text-[var(--accent)]"
                  @click="applyCleanedInviteTargets"
                >
                  回填去重名单
                </button>
              </div>
            </div>
            <div
              v-if="invitePrecheck.invalid_samples.length > 0"
              class="space-y-0.5 text-[11px] text-amber-700 dark:text-amber-300"
            >
              <div v-for="(s, idx) in invitePrecheck.invalid_samples.slice(0, 5)" :key="idx">
                · <span class="mono">{{ s.raw }}</span>（{{ s.reason }}）
              </div>
            </div>
          </div>

          <!-- 频率、限额与热备 -->
          <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">基础间隔(秒)</label>
              <input v-model.number="inviteInterval" type="number" min="2" max="3600" class="input mono text-xs" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">随机上限(秒)</label>
              <input v-model="inviteIntervalMax" type="number" min="0" max="3600" class="input mono text-xs" placeholder="固定" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">单号上限(人)</label>
              <input v-model.number="inviteDailyLimit" type="number" min="0" max="1000" class="input mono text-xs" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">
                热备池
                <span
                  v-if="inviteStandbyTag"
                  class="tabular-nums"
                  :class="inviteStandbyReserveCount.depleted ? 'text-amber-600 dark:text-amber-400' : 'text-[var(--accent)]'"
                >
                  ({{ inviteStandbyReserveCount.unassignedHealthy }})
                </span>
              </label>
              <AppSelect v-model="inviteStandbyTag" :options="standbyTagOptions" size="sm" />
            </div>
          </div>

          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">任务名称（选填）</label>
              <input v-model="inviteTaskName" class="input text-xs" placeholder="留空自动生成" />
            </div>
            <div class="flex items-end pb-1.5">
              <label class="flex cursor-pointer items-center gap-2 text-xs">
                <input v-model="inviteCleanupContacts" type="checkbox" />
                <span class="font-medium text-[var(--ink)]">手机号临时导入拉群后自动清理通讯录</span>
              </label>
            </div>
          </div>

          <!-- 隐私拦截降级私信 -->
          <div class="space-y-1.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3">
            <div class="flex items-center justify-between gap-2">
              <label class="flex items-center gap-1.5 text-xs font-medium text-[var(--ink)]">
                <Sparkles class="h-3.5 w-3.5 text-amber-500" />
                隐私限制降级私信邀请（选填，支持 Spintax）
              </label>
              <span class="text-[11px] text-[var(--muted)]">遇 USER_PRIVACY_RESTRICTED 自动补发私信</span>
            </div>
            <textarea
              v-model="inviteFallbackDmText"
              rows="2"
              class="input w-full resize-y text-xs"
              placeholder="留空则不补发私信（自动遵循全局黑名单）；支持 {{group}} / {{group_url}} 与 {A|B} Spintax，例：{你好|Hi}，欢迎点击加入交流群：{{group_url}}"
            />
          </div>

          <button
            type="button"
            class="btn btn-primary w-full justify-center py-2.5"
            :disabled="startingInvite"
            @click="startBatchInvite"
          >
            <UserPlus class="h-3.5 w-3.5" />
            {{ startingInvite ? '正在启动拉群任务…' : '启动批量拉人进群任务' }}
          </button>
        </div>
      </div>

      <!-- 近期批量拉人进群任务实时列表 -->
      <div class="card p-4">
        <div class="flex items-center justify-between gap-2 border-b border-[var(--line-subtle)] pb-2.5">
          <h3 class="text-[14px] font-semibold text-[var(--ink)]">
            近期批量拉人进群任务
            <span class="ml-1 tabular-nums text-xs font-normal text-[var(--muted)]">
              （{{ inviteTasks.length }}）
            </span>
          </h3>
          <span class="text-[11px] text-[var(--muted)]">点击「详情」可查看逐人成功/隐私跳过明细并一键救单</span>
        </div>

        <div
          v-if="inviteTasks.length === 0"
          class="py-8 text-center text-xs text-[var(--muted)]"
        >
          暂无批量拉人进群任务记录
        </div>
        <div v-else class="mt-3 grid grid-cols-1 gap-2.5 md:grid-cols-2">
          <div
            v-for="t in inviteTasks.slice(0, 12)"
            :key="t.id"
            class="flex flex-col justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3 text-xs"
          >
            <div class="flex items-start justify-between gap-2">
              <div class="min-w-0">
                <div class="flex items-center gap-1.5">
                  <span class="truncate font-semibold text-[var(--ink)]">{{ t.name }}</span>
                  <span class="badge shrink-0" :class="statusBadgeClass(t.status)">{{ t.status }}</span>
                </div>
                <p class="mt-1 line-clamp-1 text-[11px] text-[var(--muted)]">{{ t.summary || '等待执行…' }}</p>
              </div>
              <span class="mono shrink-0 text-[11px] text-[var(--muted)]">
                {{ t.succeeded }}成功 / {{ t.skipped }}跳过 / {{ t.failed }}失败
              </span>
            </div>

            <div class="h-1.5 w-full overflow-hidden rounded-full bg-[var(--line-subtle)]">
              <div
                class="h-full rounded-full bg-[var(--accent)] transition-all"
                :style="{
                  width: `${t.total > 0 ? Math.min(100, Math.round((t.processed / t.total) * 100)) : 0}%`,
                }"
              />
            </div>

            <div class="flex flex-wrap items-center justify-between gap-2">
              <span class="text-[11px] text-[var(--muted)]">
                {{ t.updated_at }}
                <template v-if="t.countdown"> · <span class="text-amber-600 dark:text-amber-400">{{ t.countdown }}</span></template>
              </span>
              <div class="flex items-center gap-1.5">
                <button
                  v-if="isTaskRunning(t.status)"
                  type="button"
                  class="btn btn-danger btn-xs"
                  :disabled="taskActionBusy"
                  @click="runTaskControl('stop', t.id)"
                >
                  停止
                </button>
                <button
                  v-else-if="canResumeTask(t)"
                  type="button"
                  class="btn btn-xs"
                  :disabled="taskActionBusy"
                  @click="runTaskControl('resume', t.id)"
                >
                  恢复
                </button>
                <button
                  v-if="canRetryFailedTask(t)"
                  type="button"
                  class="btn btn-xs"
                  :disabled="taskActionBusy"
                  @click="runTaskControl('retry', t.id)"
                >
                  重跑失败
                </button>
                <button
                  type="button"
                  class="btn btn-xs"
                  @click="store.detailTaskId = t.id"
                >
                  <CheckCircle2 class="h-3 w-3 text-[var(--accent)]" />
                  详情
                </button>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
