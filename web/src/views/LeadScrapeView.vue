<script setup lang="ts">
/**
 * 群成员 / 活跃发言者多群线索采集与轻量 CRM 线索池视图。
 *
 * 支持同读取号一次多群合并采集跨群去重，按活跃度、Premium 会员、@用户名与去重库过滤；
 * 本地线索池支持完整转化漏斗（未触达 → 已触达 → 已回复 → 已转化）统计、批量打标改状态、
 * 备注跟进，以及按需跳过防重库一键带入「指定名单私发」。
 */
import { computed, onMounted, ref } from 'vue'
import {
  CalendarClock,
  Clock,
  Crosshair,
  Database,
  Download,
  FileSpreadsheet,
  FolderOpen,
  MessageSquare,
  Pencil,
  RefreshCw,
  RotateCcw,
  Search,
  Send,
  ShieldBan,
  Sparkles,
  Trash2,
  Upload,
  UserPlus,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  type BroadcastTarget,
  type LeadCrmStatus,
  type LeadFunnelStats,
  type LeadPoolEntry,
  type ScrapedLead,
  type ScrapeStats,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import MessageTemplateBar from '../components/MessageTemplateBar.vue'
import TargetPickerModal from '../components/TargetPickerModal.vue'
import { askConfirm, refreshSchedules, store, toast } from '../stores/app'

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

// ---- 本地持久化线索池 + CRM 漏斗状态 ----
const poolLoading = ref(false)
const poolEntries = ref<LeadPoolEntry[]>([])
const poolTotal = ref(0)
const funnel = ref<LeadFunnelStats>({
  total: 0,
  new_count: 0,
  contacted: 0,
  replied: 0,
  converted: 0,
  ignored: 0,
  reply_rate_pct: 0,
  conversion_rate_pct: 0,
})
const poolStatusFilter = ref<'all' | LeadCrmStatus>('all')
const poolTagFilter = ref('')
const poolSearch = ref('')
const poolExcludeDedup = ref(false)
const poolSilentHours = ref<number>(0)
const poolMaxFollowups = ref<number>(-1)
const selectedPoolIds = ref<Set<number>>(new Set())
const batchStatus = ref<'' | LeadCrmStatus>('')
const batchTag = ref('')
const batchBusy = ref(false)
const knownPoolTags = ref<{ tag: string; count: number }[]>([])
const editingNoteLead = ref<LeadPoolEntry | null>(null)
const editingNoteDraft = ref('')
const editingTagDraft = ref('')

// 外部客户名单批量导入弹窗状态
const showImportModal = ref(false)
const importText = ref('')
const importAccountId = ref('')
const importTag = ref('外部导入')
const importNote = ref('')
const importingLeads = ref(false)
const importFailedList = ref<string[]>([])
const healthyAccounts = computed(() => store.accounts.filter((a) => a.status !== '登录失效'))

// 定时自动追单计划弹窗状态（lead_followup）
const showFollowupSched = ref(false)
const fuName = ref('每日沉默线索自动追单')
const fuKind = ref<'daily' | 'once'>('daily')
const fuDailyTime = ref('10:30')
const fuRunAt = ref('')
const fuJitter = ref(15)
const fuWeekdays = ref<number[]>([])
const fuSilentHours = ref(48)
const fuMaxFollowups = ref(1)
const fuTagFilter = ref('')
const fuMaxLeads = ref(80)
const fuAccountTags = ref<Set<string>>(new Set())
const fuDailyLimit = ref(20)
const fuInterval = ref(20)
const fuIntervalMax = ref<number | string>(40)
const fuParseMode = ref<'plain' | 'markdown' | 'html'>('plain')
const fuText = ref('')
const fuSimulateTyping = ref(true)
const fuStandbyTag = ref('')
const fuSaving = ref(false)

const WEEKDAY_LABELS: Record<number, string> = { 1: '一', 2: '二', 3: '三', 4: '四', 5: '五', 6: '六', 7: '日' }
const availableAccountTags = computed(() => {
  const s = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) s.add(t)
  }
  return Array.from(s).sort()
})

function openFollowupSchedModal() {
  fuTagFilter.value = poolTagFilter.value.trim()
  fuSilentHours.value = poolSilentHours.value > 0 ? poolSilentHours.value : 48
  fuMaxFollowups.value = poolMaxFollowups.value >= 0 ? poolMaxFollowups.value : 1
  if (!fuRunAt.value) {
    const next = new Date(Date.now() + 30 * 60000)
    const pad = (n: number) => String(n).padStart(2, '0')
    fuRunAt.value = `${next.getFullYear()}-${pad(next.getMonth() + 1)}-${pad(next.getDate())}T${pad(next.getHours())}:${pad(next.getMinutes())}`
  }
  showFollowupSched.value = true
}

function toggleFuWeekday(d: number) {
  const idx = fuWeekdays.value.indexOf(d)
  if (idx >= 0) fuWeekdays.value.splice(idx, 1)
  else fuWeekdays.value.push(d)
  fuWeekdays.value.sort((a, b) => a - b)
}

function toggleFuAccountTag(tag: string) {
  const next = new Set(fuAccountTags.value)
  if (next.has(tag)) next.delete(tag)
  else next.add(tag)
  fuAccountTags.value = next
}

async function submitFollowupSchedule() {
  if (!fuName.value.trim()) return toast('请填写追单计划名称', 'error')
  if (!fuText.value.trim()) return toast('请填写沉默追单唤醒话术', 'error')
  fuSaving.value = true
  try {
    const maxIntervalVal =
      fuIntervalMax.value === '' || fuIntervalMax.value === null
        ? null
        : Number(fuIntervalMax.value)
    await api.saveSchedule({
      name: fuName.value.trim(),
      job_type: 'lead_followup',
      schedule_kind: fuKind.value,
      daily_time: fuKind.value === 'daily' ? fuDailyTime.value : '',
      run_at: fuKind.value === 'once' ? fuRunAt.value.replace('T', ' ') : '',
      enabled: true,
      payload: {
        silent_hours: Math.max(1, Number(fuSilentHours.value) || 48),
        max_followups: Math.max(0, Number(fuMaxFollowups.value) || 0),
        tag_filter: fuTagFilter.value.trim(),
        max_leads_per_run: Math.max(1, Math.min(1000, Number(fuMaxLeads.value) || 80)),
        sender_account_ids: [],
        account_tags: Array.from(fuAccountTags.value),
        daily_limit_per_account: Math.max(0, Number(fuDailyLimit.value) || 0),
        content: {
          kind: 'text',
          text: fuText.value.trim(),
          link: '',
          parse_mode: fuParseMode.value,
          no_webpage: false,
          silent: false,
        },
        alt_texts: [],
        interval: Math.max(1, Number(fuInterval.value) || 20),
        interval_max: maxIntervalVal && maxIntervalVal > 0 ? maxIntervalVal : null,
        simulate_typing: fuSimulateTyping.value,
        standby_tag: fuStandbyTag.value,
        jitter_minutes: fuKind.value === 'daily' ? Math.max(0, Math.min(180, Number(fuJitter.value) || 0)) : 0,
        weekdays: fuKind.value === 'daily' ? [...fuWeekdays.value] : [],
      },
    })
    await refreshSchedules()
    showFollowupSched.value = false
    toast('全自动定时沉默追单计划已创建，可在「任务恢复与定时」随时启停或试跑', 'success')
  } catch (e: any) {
    toast(e.message || '保存追单计划失败', 'error')
  } finally {
    fuSaving.value = false
  }
}

function openImportModal() {
  importFailedList.value = []
  if (!importAccountId.value && healthyAccounts.value.length > 0) {
    importAccountId.value = healthyAccounts.value[0].id
  }
  showImportModal.value = true
}

function onLoadImportFile(e: Event) {
  const f = (e.target as HTMLInputElement).files?.[0]
  if (!f) return
  const reader = new FileReader()
  reader.onload = () => {
    const content = typeof reader.result === 'string' ? reader.result : ''
    importText.value = importText.value.trim() ? `${importText.value.trim()}\n${content}` : content
    toast(`已载入文件 ${f.name}`, 'info')
  }
  reader.readAsText(f)
  ;(e.target as HTMLInputElement).value = ''
}

async function submitImportLeads() {
  if (importingLeads.value) return
  if (!importText.value.trim()) return toast('请粘贴或上传包含 @用户名 / 用户 ID 的外部名单', 'error')
  importingLeads.value = true
  importFailedList.value = []
  try {
    const res = await api.importLeadPool({
      text: importText.value,
      account_id: importAccountId.value || undefined,
      tag: importTag.value.trim(),
      note: importNote.value.trim(),
    })
    if (res.funnel) funnel.value = res.funnel
    poolTotal.value = res.total
    importFailedList.value = res.failed_usernames || []
    toast(
      `外部名单入池完成：成功 ${res.imported} 条（解析 @用户名 ${res.resolved_usernames}，直接 ID ${res.direct_ids}${
        res.failed_usernames.length > 0 ? `，失败 ${res.failed_usernames.length}` : ''
      }）`,
      res.imported > 0 ? 'success' : 'info',
    )
    await loadLeadPool(true)
    if (res.failed_usernames.length === 0) {
      importText.value = ''
      showImportModal.value = false
    }
  } catch (e: any) {
    toast(e.message || '导入外部线索失败', 'error')
  } finally {
    importingLeads.value = false
  }
}

const CRM_STATUS_OPTIONS: { value: LeadCrmStatus; label: string; badge: string }[] = [
  { value: 'new', label: '未触达', badge: 'badge-gray' },
  { value: 'contacted', label: '已私信', badge: 'badge-blue' },
  { value: 'replied', label: '已回复', badge: 'badge-amber' },
  { value: 'converted', label: '已转化', badge: 'badge-green' },
  { value: 'ignored', label: '无效/跳过', badge: 'badge-red' },
]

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

const selectedPoolEntries = computed(() =>
  poolEntries.value.filter((e) => selectedPoolIds.value.has(e.user_id)),
)

onMounted(() => {
  if (store.leadScrapeDraftGroups.length > 0) {
    pickedGroups.value = [...store.leadScrapeDraftGroups]
    store.leadScrapeDraftGroups = []
    activeTab.value = 'scrape'
  }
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
    if (res.funnel) funnel.value = res.funnel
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

const SILENT_HOURS_OPTIONS = [
  { value: 0, label: '全部触达状态' },
  { value: 24, label: '沉默 > 24h 未回复' },
  { value: 48, label: '沉默 > 48h 未回复' },
  { value: 72, label: '沉默 > 72h 未回复' },
  { value: 168, label: '沉默 > 7 天未回复' },
]

const MAX_FOLLOWUP_OPTIONS = [
  { value: -1, label: '不限追单次数' },
  { value: 0, label: '仅未追单（0次）' },
  { value: 1, label: '已追单 ≤ 1 次' },
  { value: 2, label: '已追单 ≤ 2 次' },
]

function onSilentHoursChange(hours: number) {
  const wasSilent = poolSilentHours.value > 0
  poolSilentHours.value = hours
  if (hours > 0) {
    poolStatusFilter.value = 'contacted'
    poolExcludeDedup.value = false
  } else if (wasSilent) {
    poolStatusFilter.value = 'all'
    poolMaxFollowups.value = -1
  }
  loadLeadPool(false)
}

function selectFunnelStatus(status: 'all' | LeadCrmStatus) {
  poolStatusFilter.value = status
  if (status !== 'contacted') {
    poolSilentHours.value = 0
  }
  loadLeadPool(false)
}

async function loadLeadPool(silent = false) {
  poolLoading.value = true
  try {
    const res = await api.listLeadPool({
      tag: poolTagFilter.value.trim() || undefined,
      status: poolStatusFilter.value,
      q: poolSearch.value.trim() || undefined,
      exclude_dedup: poolExcludeDedup.value,
      silent_hours: poolSilentHours.value > 0 ? poolSilentHours.value : undefined,
      max_followups: poolMaxFollowups.value >= 0 ? poolMaxFollowups.value : undefined,
      limit: 500,
    })
    poolEntries.value = res.entries
    poolTotal.value = res.total
    if (res.funnel) funnel.value = res.funnel
    // 当未按标签筛选时更新标签分布统计，避免点击某个标签芯片后其它标签芯片消失
    if (!poolTagFilter.value.trim()) {
      const m = new Map<string, number>()
      for (const e of res.entries) {
        const t = (e.tag || '').trim()
        if (t) m.set(t, (m.get(t) || 0) + 1)
      }
      knownPoolTags.value = Array.from(m.entries())
        .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
        .map(([tag, count]) => ({ tag, count }))
    }
    const visibleSet = new Set(res.entries.map((e) => e.user_id))
    selectedPoolIds.value = new Set(
      Array.from(selectedPoolIds.value).filter((id) => visibleSet.has(id)),
    )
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

function togglePoolRow(uid: number) {
  const next = new Set(selectedPoolIds.value)
  if (next.has(uid)) next.delete(uid)
  else next.add(uid)
  selectedPoolIds.value = next
}

function toggleAllPoolRows() {
  if (selectedPoolIds.value.size === poolEntries.value.length && poolEntries.value.length > 0) {
    selectedPoolIds.value = new Set()
  } else {
    selectedPoolIds.value = new Set(poolEntries.value.map((e) => e.user_id))
  }
}

async function updateLeadStatus(e: LeadPoolEntry, nextStatus: LeadCrmStatus) {
  const prev = e.status
  e.status = nextStatus
  try {
    const res = await api.updateLeadPoolItem(e.user_id, { status: nextStatus })
    if (res.funnel) funnel.value = res.funnel
  } catch (err: any) {
    e.status = prev
    toast(err.message || '更新线索状态失败', 'error')
  }
}

function openChatWithLead(e: LeadPoolEntry) {
  const uname = (e.username || '').trim().replace(/^@/, '')
  if (!uname) return toast('该线索无 @用户名，无法直接解析对话', 'info')
  const acc =
    store.accounts.find((a) => a.status === '可用') ||
    store.accounts.find((a) => a.status !== '登录失效') ||
    store.accounts[0]
  if (!acc) return toast('请先导入至少一个可用账号后再发起私聊', 'error')
  store.historyOpenInbox = false
  store.historyAccountId = acc.id
  store.historyResolveUsername = uname
  emit('navigate', 'history')
}

function openNoteEditor(e: LeadPoolEntry) {
  editingNoteLead.value = e
  editingNoteDraft.value = e.note || ''
  editingTagDraft.value = e.tag || ''
}

async function saveNoteEditor() {
  if (!editingNoteLead.value) return
  try {
    const res = await api.updateLeadPoolItem(editingNoteLead.value.user_id, {
      tag: editingTagDraft.value.trim(),
      note: editingNoteDraft.value.trim(),
    })
    editingNoteLead.value.tag = editingTagDraft.value.trim()
    editingNoteLead.value.note = editingNoteDraft.value.trim()
    if (res.funnel) funnel.value = res.funnel
    editingNoteLead.value = null
    toast('线索标签与跟进备注已更新', 'success')
  } catch (err: any) {
    toast(err.message || '保存备注失败', 'error')
  }
}

async function applyBatchCrm() {
  const ids = Array.from(selectedPoolIds.value)
  if (ids.length === 0) return toast('请先勾选要批量处理的线索', 'error')
  if (!batchStatus.value && !batchTag.value.trim()) {
    return toast('请选择批量修改的状态或输入新的分组标签', 'error')
  }
  batchBusy.value = true
  try {
    const res = await api.batchUpdateLeadPool({
      user_ids: ids,
      status: batchStatus.value || undefined,
      tag: batchTag.value.trim() ? batchTag.value.trim() : undefined,
    })
    if (res.funnel) funnel.value = res.funnel
    toast(`已批量更新 ${res.updated} 条线索`, 'success')
    batchStatus.value = ''
    batchTag.value = ''
    await loadLeadPool(true)
  } catch (err: any) {
    toast(err.message || '批量更新失败', 'error')
  } finally {
    batchBusy.value = false
  }
}

async function batchBlacklistSelected() {
  const ids = Array.from(selectedPoolIds.value)
  if (ids.length === 0) return toast('请先勾选需要拉黑的线索', 'error')
  const ok = await askConfirm({
    title: '批量加入全局防重黑名单',
    message: `将选中的 ${ids.length} 位客户写入全局防重黑名单（此后私发、监控及自动追单均永久跳过），并同步将 CRM 状态标为「无效/跳过」。确认执行？`,
    confirmText: '确认批量拉黑',
    danger: true,
  })
  if (!ok) return
  batchBusy.value = true
  try {
    const bl = await api.dedupAddBlacklist(ids.join('\n'))
    const upd = await api.batchUpdateLeadPool({ user_ids: ids, status: 'ignored' })
    if (upd.funnel) funnel.value = upd.funnel
    selectedPoolIds.value = new Set()
    await loadLeadPool(true)
    toast(`已拉黑 ${bl.added} 位客户并更新 ${upd.updated} 条 CRM 状态为「无效/跳过」`, 'success')
  } catch (err: any) {
    toast(err.message || '批量拉黑失败', 'error')
  } finally {
    batchBusy.value = false
  }
}

async function batchDeleteSelected() {
  const ids = Array.from(selectedPoolIds.value)
  if (ids.length === 0) return toast('请先勾选需要移除的线索', 'error')
  const ok = await askConfirm({
    title: '批量移除已选线索',
    message: `确定从本地 CRM 线索池永久移除选中的 ${ids.length} 条记录？不会影响全局防重库历史记录。`,
    confirmText: '确认移除',
    danger: true,
  })
  if (!ok) return
  batchBusy.value = true
  try {
    const res = await api.deleteLeadPool(ids)
    poolTotal.value = res.total
    selectedPoolIds.value = new Set()
    await loadLeadPool(true)
    toast(`已批量移除 ${res.removed} 条线索`, 'success')
  } catch (err: any) {
    toast(err.message || '批量移除失败', 'error')
  } finally {
    batchBusy.value = false
  }
}

function clickPoolTagChip(tag: string) {
  poolTagFilter.value = poolTagFilter.value.trim() === tag ? '' : tag
  loadLeadPool(false)
}

async function removePoolLead(uid: number) {
  try {
    const res = await api.deleteLeadPool([uid])
    poolEntries.value = poolEntries.value.filter((x) => x.user_id !== uid)
    poolTotal.value = res.total
    const next = new Set(selectedPoolIds.value)
    next.delete(uid)
    selectedPoolIds.value = next
    await loadLeadPool(true)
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
    selectedPoolIds.value = new Set()
    poolTotal.value = 0
    funnel.value = {
      total: 0,
      new_count: 0,
      contacted: 0,
      replied: 0,
      converted: 0,
      ignored: 0,
      reply_rate_pct: 0,
      conversion_rate_pct: 0,
    }
    toast(`已清空 ${res.cleared} 条线索记录`, 'success')
  } catch (e: any) {
    toast(e.message || '清空失败', 'error')
  }
}

function exportPoolCsv() {
  const url = api.buildLeadPoolExportUrl({
    tag: poolTagFilter.value.trim() || undefined,
    status: poolStatusFilter.value,
    q: poolSearch.value.trim() || undefined,
  })
  window.open(url, '_blank', 'noopener,noreferrer')
}

function sendPoolToDirectList(followup = false) {
  const rawSrc = selectedPoolEntries.value.length > 0 ? selectedPoolEntries.value : poolEntries.value
  if (rawSrc.length === 0) return toast('当前没有可带入的线索', 'info')
  const src = followup
    ? rawSrc.filter((l) => l.status !== 'replied' && l.status !== 'converted' && l.status !== 'ignored')
    : rawSrc
  if (src.length === 0) {
    return toast('所选线索均已回复、已转化或已标记无效，无需二次追单', 'info')
  }
  const lines = src.map((l) => (l.username ? `@${l.username}` : String(l.user_id)))
  store.directListDraftTargets = lines.join('\n')
  store.directListDraftFollowup = followup
  toast(
    followup
      ? `已带入 ${lines.length} 条沉默线索至「指定名单私发」（已自动开启受控二次追单模式）`
      : `已带入 ${lines.length} 条${selectedPoolEntries.value.length > 0 ? '已勾选' : '当前筛选'}线索到「指定名单私发」`,
    'success',
  )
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

function sendPoolToInviteGroup() {
  const src = selectedPoolEntries.value.length > 0 ? selectedPoolEntries.value : poolEntries.value
  const lines = src
    .map((l) => (l.username ? `@${l.username}` : ''))
    .filter(Boolean)
  if (lines.length === 0) {
    return toast('所选线索中无 @用户名（批量拉人进群需目标具备 @用户名）', 'info')
  }
  store.inviteGroupDraftTargets = lines.join('\n')
  toast(`已带入 ${lines.length} 个 @用户名至「批量加群 → 批量拉人进群」`, 'success')
  emit('navigate', 'join')
}

function sendScrapeToInviteGroup() {
  const lines = filteredLeads.value
    .map((l) => (l.username ? `@${l.username}` : ''))
    .filter(Boolean)
  if (lines.length === 0) {
    return toast('当前采集结果中没有带 @用户名的目标', 'info')
  }
  store.inviteGroupDraftTargets = lines.join('\n')
  toast(`已带入 ${lines.length} 个 @用户名至「批量加群 → 批量拉人进群」`, 'success')
  emit('navigate', 'join')
}

function sendToDirectList() {
  if (filteredLeads.value.length === 0) return toast('当前没有可带入的线索', 'info')
  const lines = filteredLeads.value.map((l) => (l.username ? `@${l.username}` : String(l.user_id)))
  store.directListDraftTargets = lines.join('\n')
  store.directListDraftFollowup = false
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
  <div class="space-y-3.5">
    <!-- 顶部分段切换：实时采集 vs 本地 CRM 线索池 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-5 py-3.5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">多群线索采集与 CRM 转化线索池</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          支持多群合并去重采集与活跃度/会员过滤；私信发出自动标「已私信」、客户回复自动标「已回复」，量化引流回复率与成单转化。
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
          CRM 线索池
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
            <AppSelect
              v-model="activityFilter"
              :options="[
                { value: 'all', label: '全部活跃度' },
                { value: 'online_or_recently', label: '仅在线 / 近期活跃' },
                { value: 'within_week', label: '一周内活跃' },
                { value: 'within_month', label: '一月内活跃' },
              ]"
            />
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
            <button class="btn btn-xs" :disabled="filteredLeads.length === 0" @click="sendScrapeToInviteGroup">
              <UserPlus class="h-3 w-3" />
              带入拉人进群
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

    <!-- Tab 2: 本地 CRM 转化线索池 -->
    <template v-else>
      <!-- CRM 转化漏斗 KPI 条 -->
      <div class="grid grid-cols-2 gap-2 sm:grid-cols-3 lg:grid-cols-6">
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'all' && poolSilentHours === 0 ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('all')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">线索池总量</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-[var(--ink)]">{{ funnel.total }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'new' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('new')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">未触达 (New)</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-slate-700 dark:text-slate-200">{{ funnel.new_count }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'contacted' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('contacted')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">已私信 (Contacted)</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-[var(--accent)]">{{ funnel.contacted }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'replied' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('replied')"
        >
          <div class="flex items-center justify-between text-[11.5px] text-[var(--muted)]">
            <span>已回复</span>
            <span class="tabular-nums font-semibold text-amber-600 dark:text-amber-400">
              回复率 {{ funnel.reply_rate_pct }}%
            </span>
          </div>
          <div class="mt-1 tabular-nums text-xl font-bold text-amber-600 dark:text-amber-400">{{ funnel.replied }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'converted' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('converted')"
        >
          <div class="flex items-center justify-between text-[11.5px] text-[var(--muted)]">
            <span>已转化</span>
            <span class="tabular-nums font-semibold text-emerald-700 dark:text-emerald-400">
              转化率 {{ funnel.conversion_rate_pct }}%
            </span>
          </div>
          <div class="mt-1 tabular-nums text-xl font-bold text-emerald-700 dark:text-emerald-400">{{ funnel.converted }}</div>
        </button>
        <button
          type="button"
          class="card cursor-pointer p-3.5 text-left transition hover:border-[var(--accent)]"
          :class="poolStatusFilter === 'ignored' ? 'ring-1 ring-[var(--accent)]' : ''"
          @click="selectFunnelStatus('ignored')"
        >
          <div class="text-[11.5px] text-[var(--muted)]">无效 / 拉黑</div>
          <div class="mt-1 tabular-nums text-xl font-bold text-rose-600 dark:text-rose-400">{{ funnel.ignored }}</div>
        </button>
      </div>

      <div class="card overflow-hidden">
        <div class="space-y-2.5 border-b border-[var(--line-subtle)] px-5 py-3.5">
          <div class="flex flex-wrap items-center justify-between gap-2.5">
            <div class="flex flex-wrap items-center gap-2">
              <input
                v-model="poolTagFilter"
                class="input !w-32 !py-1 !text-xs"
                placeholder="标签筛选…"
                @keyup.enter="loadLeadPool(false)"
              />
              <div class="relative">
                <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
                <input
                  v-model="poolSearch"
                  class="input !w-48 !py-1 !pl-8 !text-xs"
                  placeholder="搜 @用户名 / 昵称 / 备注…"
                  @keyup.enter="loadLeadPool(false)"
                />
              </div>
              <AppSelect
                :model-value="poolSilentHours"
                :options="SILENT_HOURS_OPTIONS"
                size="xs"
                fit
                :menu-min-width="168"
                @update:model-value="onSilentHoursChange($event)"
              />
              <AppSelect
                v-if="poolSilentHours > 0 || poolStatusFilter === 'contacted'"
                v-model="poolMaxFollowups"
                :options="MAX_FOLLOWUP_OPTIONS"
                size="xs"
                fit
                :menu-min-width="148"
                @update:model-value="loadLeadPool(false)"
              />
              <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--ink-secondary)]">
                <input v-model="poolExcludeDedup" type="checkbox" :disabled="poolSilentHours > 0" @change="loadLeadPool(false)" />
                <span>跳过防重库已发</span>
              </label>
              <button class="btn btn-xs" :disabled="poolLoading" @click="loadLeadPool(false)">
                <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': poolLoading }" />
                查询
              </button>
              <span class="text-xs text-[var(--muted)] tabular-nums">
                展示 {{ poolEntries.length }} / 总计 {{ poolTotal }} 条
              </span>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <button class="btn btn-xs" @click="openFollowupSchedModal" title="创建每日全自动沉默线索追单计划">
                <CalendarClock class="h-3 w-3 text-[var(--accent)]" />
                定时自动追单
              </button>
              <button class="btn btn-xs" :disabled="poolEntries.length === 0" @click="sendPoolToInviteGroup">
                <UserPlus class="h-3 w-3" />
                带入拉人进群
              </button>
              <button class="btn btn-xs" @click="openImportModal">
                <Upload class="h-3 w-3" />
                导入外部名单
              </button>
              <button class="btn btn-xs" :disabled="poolTotal === 0" @click="exportPoolCsv">
                <FileSpreadsheet class="h-3 w-3" />
                导出 CSV
              </button>
              <button
                v-if="poolSilentHours > 0 || poolStatusFilter === 'contacted'"
                class="btn btn-primary btn-xs"
                :disabled="poolEntries.length === 0"
                title="带入指定名单私发并自动开启「受控二次追单模式」（放行沉默未回复客户，严格拦截黑名单与已回复/已转化客户）"
                @click="sendPoolToDirectList(true)"
              >
                <RotateCcw class="h-3 w-3" />
                {{
                  selectedPoolIds.size > 0
                    ? `一键二次追单 (${selectedPoolIds.size})`
                    : `一键二次追单 (${poolEntries.length})`
                }}
              </button>
              <button class="btn btn-accent btn-xs" :disabled="poolEntries.length === 0" @click="sendPoolToDirectList(false)">
                <Send class="h-3 w-3" />
                {{
                  selectedPoolIds.size > 0
                    ? `带入已选去私发 (${selectedPoolIds.size})`
                    : `全部带入名单私发 (${poolEntries.length})`
                }}
              </button>
              <button class="btn btn-danger btn-xs" :disabled="poolTotal === 0" @click="clearPool">
                <Trash2 class="h-3 w-3" />
                清空
              </button>
            </div>
          </div>

          <!-- 沉默线索筛选提示条 -->
          <div
            v-if="poolSilentHours > 0"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-amber-300/60 bg-amber-50/75 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200"
          >
            <span class="flex items-center gap-1.5">
              <Clock class="h-3.5 w-3.5 shrink-0" />
              当前筛选：已私信且超过 <strong>{{ poolSilentHours }} 小时</strong>仍未回复的沉默线索（已自动排除黑名单），点击「一键二次追单」即可定向唤醒。
            </span>
            <button
              type="button"
              class="text-xs font-medium underline hover:opacity-80"
              @click="onSilentHoursChange(0)"
            >
              退出沉默筛选
            </button>
          </div>

          <!-- 分组标签快捷筛选芯片栏 -->
          <div
            v-if="knownPoolTags.length > 0"
            class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5 text-xs"
          >
            <span class="mr-0.5 text-[11.5px] font-medium text-[var(--muted)]">线索标签：</span>
            <button
              type="button"
              class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
              :class="
                poolTagFilter.trim() === ''
                  ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                  : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
              "
              @click="clickPoolTagChip('')"
            >
              全部
            </button>
            <button
              v-for="item in knownPoolTags.slice(0, 14)"
              :key="item.tag"
              type="button"
              class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
              :class="
                poolTagFilter.trim() === item.tag
                  ? 'bg-[var(--accent)] text-white'
                  : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
              "
              @click="clickPoolTagChip(item.tag)"
            >
              #{{ item.tag }}
              <span class="tabular-nums opacity-75">({{ item.count }})</span>
            </button>
          </div>

          <!-- 勾选批量操作栏 -->
          <div
            v-if="selectedPoolIds.size > 0"
            class="flex flex-wrap items-center gap-2 rounded-[6px] bg-[var(--accent-soft)] px-3 py-2 text-xs"
          >
            <span class="font-semibold text-[var(--accent)] tabular-nums">已选 {{ selectedPoolIds.size }} 条：</span>
            <AppSelect
              v-model="batchStatus"
              :options="[{ value: '', label: '不改状态…' }, ...CRM_STATUS_OPTIONS]"
              size="xs"
              surface="card"
              fit
            />
            <input
              v-model="batchTag"
              class="input !w-36 !bg-[var(--surface)] !py-1 !text-xs"
              placeholder="批量改标签（选填）"
            />
            <button class="btn btn-primary btn-xs" :disabled="batchBusy" @click="applyBatchCrm">
              {{ batchBusy ? '更新中…' : '批量应用' }}
            </button>
            <button
              class="btn btn-xs"
              :disabled="batchBusy"
              title="将已选线索写入全局防重黑名单并标为无效/跳过"
              @click="batchBlacklistSelected"
            >
              <ShieldBan class="h-3 w-3 text-amber-600" />
              批量拉黑
            </button>
            <button
              class="btn btn-danger btn-xs"
              :disabled="batchBusy"
              title="从本地 CRM 线索池批量移除已勾选记录"
              @click="batchDeleteSelected"
            >
              <Trash2 class="h-3 w-3" />
              批量移除
            </button>
            <button class="btn btn-ghost btn-xs ml-auto" @click="selectedPoolIds = new Set()">取消勾选</button>
          </div>
        </div>

        <div class="table-wrap max-h-[540px] overflow-y-auto">
          <div v-if="poolLoading" class="py-12 text-center text-xs text-[var(--muted)]">加载本地线索池中…</div>
          <table v-else class="data-table">
            <thead>
              <tr>
                <th class="w-9">
                  <input
                    type="checkbox"
                    :checked="poolEntries.length > 0 && selectedPoolIds.size === poolEntries.length"
                    @change="toggleAllPoolRows"
                  />
                </th>
                <th>客户（@用户名 / 昵称）</th>
                <th>跟进状态</th>
                <th>来源 / 活跃</th>
                <th>标签与备注</th>
                <th>更新时间</th>
                <th class="w-24 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="poolEntries.length === 0">
                <td colspan="7" class="py-12 text-center text-xs text-[var(--muted)]">
                  当前筛选条件下暂无线索记录。
                </td>
              </tr>
              <tr v-for="e in poolEntries" :key="e.user_id">
                <td>
                  <input
                    type="checkbox"
                    :checked="selectedPoolIds.has(e.user_id)"
                    @change="togglePoolRow(e.user_id)"
                  />
                </td>
                <td>
                  <div class="flex items-center gap-1.5">
                    <span class="text-xs font-semibold text-[var(--ink)]">{{ e.name || '未命名' }}</span>
                    <span v-if="e.is_premium" class="badge badge-blue">Premium</span>
                  </div>
                  <div class="mono mt-0.5 text-[11px] text-[var(--muted)]">
                    <span v-if="e.username" class="text-[var(--accent)]">@{{ e.username }} · </span>
                    ID {{ e.user_id }}
                  </div>
                </td>
                <td>
                  <div class="flex flex-col items-start gap-1">
                    <AppSelect
                      :model-value="e.status"
                      :options="CRM_STATUS_OPTIONS"
                      size="xs"
                      fit
                      @update:model-value="updateLeadStatus(e, $event)"
                    />
                    <span
                      v-if="(e.follow_up_count ?? 0) > 0"
                      class="badge badge-amber !px-1.5 !py-0 !text-[10px] tabular-nums"
                    >
                      已追单 {{ e.follow_up_count }} 次
                    </span>
                    <span
                      v-if="e.last_variant"
                      class="badge !bg-violet-500/12 !text-violet-700 dark:!text-violet-300 !px-1.5 !py-0 !text-[10px] max-w-[140px] truncate"
                      :title="`最近触达话术变体：${e.last_variant}`"
                    >
                      {{ e.last_variant }}
                    </span>
                  </div>
                </td>
                <td>
                  <div class="max-w-[160px] truncate text-xs text-[var(--ink-secondary)]">
                    {{ e.source_group || '—' }}
                  </div>
                  <span class="badge mt-0.5" :class="activityBadgeClass(e.last_seen_label)">
                    {{ e.last_seen_label || '未知' }}
                  </span>
                </td>
                <td class="max-w-[220px]">
                  <div class="flex flex-wrap items-center gap-1">
                    <span v-if="e.tag" class="badge badge-amber">#{{ e.tag }}</span>
                    <span v-if="e.note" class="truncate text-xs text-[var(--ink-secondary)]" :title="e.note">
                      {{ e.note }}
                    </span>
                    <span v-if="!e.tag && !e.note" class="text-xs text-[var(--muted)]">—</span>
                  </div>
                </td>
                <td class="tabular-nums text-xs text-[var(--muted)]">
                  <div>{{ e.updated_at }}</div>
                  <div v-if="e.last_contacted_at" class="mt-0.5 text-[10.5px] text-[var(--accent)]">
                    触达 {{ e.last_contacted_at }}
                  </div>
                </td>
                <td class="text-right">
                  <div class="inline-flex items-center gap-1">
                    <button
                      v-if="e.username"
                      class="btn btn-xs"
                      :title="`携带 @${e.username} 直达聊天窗发起 1 对 1 私聊`"
                      @click="openChatWithLead(e)"
                    >
                      <MessageSquare class="h-3 w-3" />
                    </button>
                    <button class="btn btn-xs" title="编辑标签与跟进备注" @click="openNoteEditor(e)">
                      <Pencil class="h-3 w-3" />
                    </button>
                    <button class="btn btn-ghost btn-xs" @click="removePoolLead(e.user_id)">移除</button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>

    <!-- 定时自动追单计划弹窗（CRM 沉默线索无人值守唤醒） -->
    <div
      v-if="showFollowupSched"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="showFollowupSched = false"
    >
      <div class="modal-panel max-h-[90dvh] w-full max-w-xl space-y-3.5 overflow-y-auto p-6">
        <div>
          <h3 class="flex items-center gap-1.5 text-[15.5px] font-semibold text-[var(--ink)]">
            <CalendarClock class="h-4.5 w-4.5 text-[var(--accent)]" />
            新建 CRM 沉默线索定时自动追单计划
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">
            到期自动查询「已私信且沉默超阈值」客户并轮询健康号发起二次唤醒，强制排除黑名单及已回复/已转化客户，并自动累计追单次数。
          </p>
        </div>

        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">计划名称</label>
            <input v-model="fuName" class="input text-xs" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">触发方式</label>
            <AppSelect
              v-model="fuKind"
              :options="[
                { value: 'daily', label: '每日定时执行' },
                { value: 'once', label: '单次定时执行' },
              ]"
            />
          </div>
        </div>

        <div v-if="fuKind === 'daily'" class="space-y-2">
          <div class="grid grid-cols-2 gap-3">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每日执行时刻</label>
              <input v-model="fuDailyTime" type="time" class="input tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机抖动（±分）</label>
              <input v-model.number="fuJitter" type="number" min="0" max="180" class="input tabular-nums text-xs" />
            </div>
          </div>
          <div class="flex flex-wrap items-center gap-1.5 text-xs">
            <span class="text-[var(--muted)]">执行星期（不选=每天）：</span>
            <button
              v-for="d in [1, 2, 3, 4, 5, 6, 7]"
              :key="d"
              type="button"
              class="btn btn-xs !px-2"
              :class="fuWeekdays.includes(d) ? '!bg-[var(--ink-field)] !text-[var(--ink-field-text)]' : ''"
              @click="toggleFuWeekday(d)"
            >
              周{{ WEEKDAY_LABELS[d] }}
            </button>
          </div>
        </div>
        <div v-else>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次执行时间</label>
          <input v-model="fuRunAt" type="datetime-local" class="input tabular-nums text-xs" />
        </div>

        <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">沉默阈值</label>
            <AppSelect
              v-model="fuSilentHours"
              :options="[
                { value: 24, label: '> 24 小时' },
                { value: 48, label: '> 48 小时' },
                { value: 72, label: '> 72 小时' },
                { value: 168, label: '> 7 天' },
              ]"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">允许已追次数</label>
            <AppSelect
              v-model="fuMaxFollowups"
              :options="[
                { value: 0, label: '仅 0 次（首追）' },
                { value: 1, label: '≤ 1 次' },
                { value: 2, label: '≤ 2 次' },
                { value: 3, label: '≤ 3 次' },
              ]"
            />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">线索标签筛选</label>
            <input v-model="fuTagFilter" class="input text-xs" placeholder="留空不限标签" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次上限人数</label>
            <input v-model.number="fuMaxLeads" type="number" min="1" max="1000" class="input tabular-nums text-xs" />
          </div>
        </div>

        <div class="grid grid-cols-3 gap-2.5">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单号日上限(0=全局)</label>
            <input v-model.number="fuDailyLimit" type="number" min="0" max="1000" class="input tabular-nums text-xs" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">间隔下限(秒)</label>
            <input v-model.number="fuInterval" type="number" min="1" max="3600" class="input tabular-nums text-xs" />
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机上限(秒)</label>
            <input v-model="fuIntervalMax" type="number" min="1" max="3600" class="input tabular-nums text-xs" placeholder="40" />
          </div>
        </div>

        <div v-if="availableAccountTags.length > 0" class="space-y-1">
          <label class="block text-xs font-medium text-[var(--ink-secondary)]">
            按账号标签动态匹配发送号池（不选=自动轮询全部健康账号）
          </label>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="tg in availableAccountTags"
              :key="tg"
              type="button"
              class="btn btn-xs"
              :class="fuAccountTags.has(tg) ? '!bg-[var(--accent)] !text-white' : ''"
              @click="toggleFuAccountTag(tg)"
            >
              #{{ tg }}
            </button>
          </div>
        </div>

        <div class="space-y-1.5">
          <div class="flex items-center justify-between">
            <label class="text-xs font-medium text-[var(--ink-secondary)]">
              二次唤醒追单话术（支持 Spintax 与 <code v-pre>{{name}}</code> / <code v-pre>{{username}}</code>）
            </label>
            <AppSelect
              v-model="fuParseMode"
              :options="[
                { value: 'plain', label: '纯文本' },
                { value: 'markdown', label: 'Markdown' },
                { value: 'html', label: 'HTML' },
              ]"
              size="xs"
              fit
              align="right"
            />
          </div>
          <MessageTemplateBar v-model="fuText" category="direct" />
          <textarea
            v-model="fuText"
            rows="3"
            class="textarea text-xs"
            placeholder="{您好|Hi} {{name}}，上次发您的方案不知道有没有机会看？本周有专属优惠，有需要随时回复我~"
          ></textarea>
        </div>

        <div class="flex flex-wrap items-center justify-between gap-2 text-xs">
          <label class="flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
            <input v-model="fuSimulateTyping" type="checkbox" />
            <span>发送前模拟「正在输入」提升拟真度</span>
          </label>
          <AppSelect
            v-if="availableAccountTags.length > 0"
            v-model="fuStandbyTag"
            :options="[
              { value: '', label: '热备替补池：不启用' },
              ...availableAccountTags.map((tg) => ({ value: tg, label: `热备池 #${tg}` })),
            ]"
            size="xs"
            fit
            align="right"
            :menu-min-width="160"
            title="发送号触发掉线或 PEER_FLOOD 时自动从该标签拉起健康备用号接管追单"
          />
        </div>

        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" @click="showFollowupSched = false">取消</button>
          <button class="btn btn-primary" :disabled="fuSaving" @click="submitFollowupSchedule">
            <CalendarClock class="h-3.5 w-3.5" />
            {{ fuSaving ? '保存中…' : '创建定时追单计划' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 外部客户名单批量导入弹窗 -->
    <div
      v-if="showImportModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="showImportModal = false"
    >
      <div class="modal-panel w-full max-w-lg space-y-3.5 p-6">
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">批量导入外部客户名单至 CRM 线索池</h3>
          <label class="btn btn-xs cursor-pointer">
            <Upload class="h-3 w-3" />
            载入 TXT / CSV
            <input type="file" accept=".txt,.csv,text/plain,text/csv" class="hidden" @change="onLoadImportFile" />
          </label>
        </div>
        <p class="text-xs text-[var(--muted)]">
          支持粘贴多行 <code>@username</code>、<code>https://t.me/xxx</code>、纯数字 <code>user_id</code> 或导出 CSV 内容；若包含 @用户名将通过所选健康号在线解析补全真实 ID 与昵称（单次上限 50 个用户名，已转化老客户进度绝不被覆盖）。
        </p>
        <textarea
          v-model="importText"
          rows="5"
          class="textarea mono text-xs"
          placeholder="@alice_trade&#10;https://t.me/bob_vip&#10;123456789"
        ></textarea>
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
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">统一来源标签</label>
            <input v-model="importTag" class="input text-xs" placeholder="如：投放表单 / 老客户回归" />
          </div>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">统一跟进备注（选填）</label>
          <input v-model="importNote" class="input text-xs" placeholder="例如：12月广告投放线索" />
        </div>
        <div
          v-if="importFailedList.length > 0"
          class="max-h-28 overflow-y-auto rounded-[6px] bg-rose-50 px-3 py-2 text-[11.5px] text-rose-700 dark:bg-rose-500/15 dark:text-rose-200"
        >
          <div class="font-semibold">未能解析的条目（{{ importFailedList.length }}）：</div>
          <div v-for="f in importFailedList" :key="f" class="mono">{{ f }}</div>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" @click="showImportModal = false">关闭</button>
          <button class="btn btn-primary" :disabled="importingLeads" @click="submitImportLeads">
            <Upload class="h-3.5 w-3.5" />
            {{ importingLeads ? '解析导入中…' : '确认解析并入池' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 编辑单个线索标签与备注弹窗 -->
    <div
      v-if="editingNoteLead"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="editingNoteLead = null"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">
          编辑线索跟进备注 · {{ editingNoteLead.name || editingNoteLead.user_id }}
        </h3>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">分组标签</label>
          <input v-model="editingTagDraft" class="input" placeholder="如：高意向 / VIP / 已报价" />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">客户跟进备注</label>
          <textarea
            v-model="editingNoteDraft"
            rows="3"
            class="textarea text-xs"
            placeholder="记录客户需求、报价情况或下次跟进时间…"
          ></textarea>
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" @click="editingNoteLead = null">取消</button>
          <button class="btn btn-primary" @click="saveNoteEditor">保存</button>
        </div>
      </div>
    </div>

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
